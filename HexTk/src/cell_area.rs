//! Module: hex_toolkit::cell_area
//! Purpose: Own reusable renderer areas, row-size contexts, focus, editing and cell views.
//! Created: 2026-10-25
//! Architecture: CellLayout owns renderers; CellArea implements the GTK Box area with contextual
//! geometry, model data, ordered clipped paint and Entry edit sessions. Contexts hold their area
//! strongly, reverse links are weak. Explicit host/font/style inputs; no native TreeView/CSS state.
//! Behavioral provenance: GTK 3.24.52 gtkcellarea.c, gtkcellareabox.c,
//! gtkcellareacontext.c and gtkcellview.c, GTK contributors, LGPL-2.0-or-later.

use crate::box_layout::BoxOrientation;
use crate::cell_renderer::{
    CellActivation, CellAttribute, CellEditable, CellLayout, CellPaint, CellRenderContext,
    CellRenderer, CellRendererError, CellRendererFlags, CellRendererId, CellRendererMode,
    CellRendererPixbuf, CellRendererText, CellRequestMode, CellRequisition,
};
use crate::color::{GdkRgba, ProfiledColor, RgbProfile};
use crate::column_store::{
    ColumnEnumType, ColumnIter, ColumnModel, ColumnSignalKind, ColumnStoreError, ColumnType,
    ColumnValue,
};
use crate::gdk_event::{GdkEvent, GdkEventType};
use crate::gdk_values::GdkColor;
use crate::geometry::PixelRect;
use crate::identity::OwnerId;
use crate::layout::{RequestedSize, distribute_natural_allocation};
use crate::signal::{HandlerId, Signal};
use crate::tree_path::TreePath;
use crate::vector_path::{PathBuilder, PathCommand, PathFillRule, PathPoint};
use crate::vector_render::{VectorClipRect, VectorFill};
use crate::widget::{WidgetError, WidgetState};
use crate::widget_layout::WidgetLayoutDirection;
use crate::widget_object::WidgetObject;
use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::{Rc, Weak};
use std::sync::Arc;

const PRIMARY_BUTTON: u32 = 1;
const KEY_ESCAPE: u32 = 0xff1b;

#[derive(Debug)]
pub enum CellAreaError {
    InvalidValue,
    ForeignRenderer,
    ForeignContext,
    DuplicateAttribute,
    UnknownProperty,
    /// The class or one of its ancestors already has a cell property of that name.
    DuplicateProperty,
    NotWritable,
    NotReadable,
    EditorNotAdopted,
    ModelMissing,
    Unsupported(&'static str),
    Renderer(CellRendererError),
    Widget(WidgetError),
    Model(ColumnStoreError),
    Source(String),
}

impl fmt::Display for CellAreaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cell area operation failed: {self:?}")
    }
}

impl std::error::Error for CellAreaError {}

impl From<CellRendererError> for CellAreaError {
    fn from(error: CellRendererError) -> Self {
        Self::Renderer(error)
    }
}

impl From<WidgetError> for CellAreaError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<ColumnStoreError> for CellAreaError {
    fn from(error: ColumnStoreError) -> Self {
        Self::Model(error)
    }
}

fn failure(error: impl fmt::Debug) -> CellAreaError {
    CellAreaError::Source(format!("{error:?}"))
}

// Area-based controls share this admission path with callers retaining the
// earlier CellLayout API. A supplied area is retained with its exact identity.
pub struct CellAreaSource {
    area: Option<CellArea>,
    layout: Option<CellLayout>,
}

impl From<CellArea> for CellAreaSource {
    fn from(area: CellArea) -> Self {
        Self {
            area: Some(area),
            layout: None,
        }
    }
}

impl From<&CellArea> for CellAreaSource {
    fn from(area: &CellArea) -> Self {
        area.clone().into()
    }
}

impl From<Option<CellArea>> for CellAreaSource {
    fn from(area: Option<CellArea>) -> Self {
        Self { area, layout: None }
    }
}

impl From<CellLayout> for CellAreaSource {
    fn from(layout: CellLayout) -> Self {
        Self {
            area: None,
            layout: Some(layout),
        }
    }
}

impl From<&CellLayout> for CellAreaSource {
    fn from(layout: &CellLayout) -> Self {
        layout.clone().into()
    }
}

impl CellAreaSource {
    pub fn resolve(self) -> Result<CellArea, CellAreaError> {
        if let Some(area) = self.area {
            return Ok(area);
        }
        let layout = self.layout.unwrap_or_default();
        let area = match layout.get_area() {
            Some(area) => area,
            None => CellAreaBox::with_layout(layout.clone())?.area(),
        };
        if !area.layout().shares_layout_with(&layout) {
            return Err(CellAreaError::InvalidValue);
        }
        Ok(area)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CellFocusDirection {
    TabForward,
    TabBackward,
    Up,
    Down,
    Left,
    Right,
}

/// Events the area handles; every other event kind is Other and is not handled.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CellAreaEvent {
    ButtonPress { x: i64, y: i64, button: u32 },
    KeyPress { keyval: u32 },
    Other,
}

// Single primary-style presses keep their truncated window coordinates, as in the C cast.
impl From<&GdkEvent> for CellAreaEvent {
    fn from(event: &GdkEvent) -> Self {
        match event.get_event_type() {
            GdkEventType::KeyPress => event
                .get_keyval()
                .map_or(Self::Other, |keyval| Self::KeyPress { keyval }),
            GdkEventType::ButtonPress => match (event.get_coords(), event.get_button()) {
                (Some(point), Some(button)) => Self::ButtonPress {
                    x: point.x as i64,
                    y: point.y as i64,
                    button,
                },
                _ => Self::Other,
            },
            _ => Self::Other,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CellPackType {
    Start,
    End,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CellPackingProperty {
    Expand,
    Align,
    FixedSize,
    PackType,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CellPackingValue {
    Bool(bool),
    PackType(CellPackType),
}

/// Box child property by canonical or underscore name.
fn packing_property(name: &str) -> Result<CellPackingProperty, CellAreaError> {
    Ok(match name.replace('_', "-").as_str() {
        "expand" => CellPackingProperty::Expand,
        "align" => CellPackingProperty::Align,
        "fixed-size" => CellPackingProperty::FixedSize,
        "pack-type" => CellPackingProperty::PackType,
        _ => return Err(CellAreaError::UnknownProperty),
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CellAreaPacking {
    pub expand: bool,
    pub align: bool,
    pub fixed_size: bool,
    pub pack_type: CellPackType,
}

impl Default for CellAreaPacking {
    fn default() -> Self {
        Self {
            expand: false,
            align: false,
            fixed_size: true,
            pack_type: CellPackType::Start,
        }
    }
}

/// GtkCellAreaBox's cell property IDs and names, in its install order.
const BOX_CELL_PROPERTIES: [(u32, &str, CellPackingProperty); 4] = [
    (1, "expand", CellPackingProperty::Expand),
    (2, "align", CellPackingProperty::Align),
    (3, "fixed-size", CellPackingProperty::FixedSize),
    (4, "pack-type", CellPackingProperty::PackType),
];
const PACK_TYPE_ENUM: &str = "GtkPackType";
const PACK_START_VALUE: i32 = 0;
const PACK_END_VALUE: i32 = 1;

/// GParamSpec flags of a cell property.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CellPropertyFlags {
    pub readable: bool,
    pub writable: bool,
    pub construct: bool,
    pub construct_only: bool,
}

impl CellPropertyFlags {
    pub const READ_WRITE: Self = Self {
        readable: true,
        writable: true,
        construct: false,
        construct_only: false,
    };
    pub const READ_ONLY: Self = Self {
        writable: false,
        ..Self::READ_WRITE
    };
    pub const WRITE_ONLY: Self = Self {
        readable: false,
        ..Self::READ_WRITE
    };
}

struct CellPropertySpecInner {
    name: String,
    value_type: ColumnType,
    default_value: ColumnValue,
    flags: CellPropertyFlags,
    installation: Cell<Option<(OwnerId, u32)>>,
}

/// A cell property description (GParamSpec). One installation claims it; it then keeps that
/// owner class and nonzero ID.
#[derive(Clone)]
pub struct CellPropertySpec(Rc<CellPropertySpecInner>);

/// GParamSpec naming: an ASCII letter, then letters, digits, '-' or '_' (canonical '-').
fn cell_property_name(name: &str) -> Option<String> {
    let mut bytes = name.bytes();
    let valid = bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic())
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'));
    valid.then(|| name.replace('_', "-"))
}

impl fmt::Debug for CellPropertySpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CellPropertySpec")
            .field("name", &self.0.name)
            .field("flags", &self.0.flags)
            .field("id", &self.property_id())
            .finish_non_exhaustive()
    }
}

impl CellPropertySpec {
    pub fn new(
        name: &str,
        value_type: ColumnType,
        default_value: ColumnValue,
        flags: CellPropertyFlags,
    ) -> Result<Self, CellAreaError> {
        let name = cell_property_name(name).ok_or(CellAreaError::InvalidValue)?;
        if !value_type.accepts(&default_value) {
            return Err(CellAreaError::InvalidValue);
        }
        Ok(Self(Rc::new(CellPropertySpecInner {
            name,
            value_type,
            default_value,
            flags,
            installation: Cell::new(None),
        })))
    }

    pub fn name(&self) -> &str {
        &self.0.name
    }

    pub fn value_type(&self) -> &ColumnType {
        &self.0.value_type
    }

    pub fn default_value(&self) -> ColumnValue {
        self.0.default_value.clone()
    }

    pub fn flags(&self) -> CellPropertyFlags {
        self.0.flags
    }

    /// The ID it was installed with; None before installation.
    pub fn property_id(&self) -> Option<u32> {
        self.0.installation.get().map(|(_, id)| id)
    }
}

/// A class's get_cell_property: area, renderer, the installed ID and the specification.
pub type CellPropertyGetter = Rc<
    dyn Fn(&CellArea, &CellRenderer, u32, &CellPropertySpec) -> Result<ColumnValue, CellAreaError>,
>;
/// A class's set_cell_property; the value already has the specification's type.
pub type CellPropertySetter = Rc<
    dyn Fn(
        &CellArea,
        &CellRenderer,
        u32,
        &CellPropertySpec,
        &ColumnValue,
    ) -> Result<(), CellAreaError>,
>;

struct CellAreaClassInner {
    identity: OwnerId,
    parent: Option<CellAreaClass>,
    box_area: bool,
    getter: Option<CellPropertyGetter>,
    setter: Option<CellPropertySetter>,
    properties: RefCell<Vec<CellPropertySpec>>,
}

/// An explicit GtkCellAreaClass cell-property registry: install order is kept per class and a
/// lookup walks the parents, as GTK's cell property pool does. Equality is identity.
#[derive(Clone)]
pub struct CellAreaClass(Rc<CellAreaClassInner>);

impl PartialEq for CellAreaClass {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for CellAreaClass {}

impl fmt::Debug for CellAreaClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CellAreaClass")
            .field("properties", &self.0.properties.borrow().len())
            .finish_non_exhaustive()
    }
}

impl CellAreaClass {
    fn with_parts(
        parent: Option<&Self>,
        box_area: bool,
        getter: Option<CellPropertyGetter>,
        setter: Option<CellPropertySetter>,
    ) -> Self {
        Self(Rc::new(CellAreaClassInner {
            identity: OwnerId::new(),
            parent: parent.cloned(),
            box_area: box_area || parent.is_some_and(Self::is_box),
            getter: getter.or_else(|| parent.and_then(|parent| parent.0.getter.clone())),
            setter: setter.or_else(|| parent.and_then(|parent| parent.0.setter.clone())),
            properties: RefCell::new(Vec::new()),
        }))
    }

    /// GtkCellArea's class: no cell property handlers and no cell properties.
    pub fn new_base() -> Self {
        Self::with_parts(None, false, None, None)
    }

    /// GtkCellAreaBox's class over a new base class: its handlers serve expand, align,
    /// fixed-size and pack-type (IDs 1 to 4) and refuse every other ID.
    pub fn new_box() -> Self {
        let getter: CellPropertyGetter = Rc::new(|area, renderer, id, spec| {
            let (_, _, property) = box_cell_property(id)?;
            Ok(match area.cell_get_property(renderer, property)? {
                CellPackingValue::Bool(value) => ColumnValue::Bool(value),
                CellPackingValue::PackType(pack) => ColumnValue::Enumeration {
                    type_: pack_type_enum(spec)?,
                    value: match pack {
                        CellPackType::Start => PACK_START_VALUE,
                        CellPackType::End => PACK_END_VALUE,
                    },
                },
            })
        });
        let setter: CellPropertySetter = Rc::new(|area, renderer, id, _spec, value| {
            let (_, _, property) = box_cell_property(id)?;
            let value = match value {
                ColumnValue::Bool(value) => CellPackingValue::Bool(*value),
                ColumnValue::Enumeration {
                    value: PACK_START_VALUE,
                    ..
                } => CellPackingValue::PackType(CellPackType::Start),
                ColumnValue::Enumeration {
                    value: PACK_END_VALUE,
                    ..
                } => CellPackingValue::PackType(CellPackType::End),
                _ => return Err(CellAreaError::InvalidValue),
            };
            area.cell_set_property(renderer, property, value)
        });
        let class = Self::with_parts(Some(&Self::new_base()), true, Some(getter), Some(setter));
        let pack_type = ColumnEnumType::new(
            PACK_TYPE_ENUM,
            &[
                (PACK_START_VALUE, "GTK_PACK_START"),
                (PACK_END_VALUE, "GTK_PACK_END"),
            ],
        )
        .expect("fixed pack type names");
        let defaults = CellAreaPacking::default();
        for (id, name, property) in BOX_CELL_PROPERTIES {
            let (value_type, default) = match property {
                CellPackingProperty::Expand => {
                    (ColumnType::Bool, ColumnValue::Bool(defaults.expand))
                }
                CellPackingProperty::Align => (ColumnType::Bool, ColumnValue::Bool(defaults.align)),
                CellPackingProperty::FixedSize => {
                    (ColumnType::Bool, ColumnValue::Bool(defaults.fixed_size))
                }
                CellPackingProperty::PackType => (
                    ColumnType::Enumeration(pack_type.clone()),
                    ColumnValue::Enumeration {
                        type_: pack_type.clone(),
                        value: PACK_START_VALUE,
                    },
                ),
            };
            let spec =
                CellPropertySpec::new(name, value_type, default, CellPropertyFlags::READ_WRITE)
                    .expect("fixed box cell property");
            class
                .install_cell_property(id, &spec)
                .expect("fresh box class");
        }
        class
    }

    /// A subclass; a missing handler is inherited, as a GObject class starts from a copy of its
    /// parent's.
    pub fn new_subclass(
        parent: &Self,
        getter: Option<CellPropertyGetter>,
        setter: Option<CellPropertySetter>,
    ) -> Self {
        Self::with_parts(Some(parent), false, getter, setter)
    }

    pub fn parent(&self) -> Option<Self> {
        self.0.parent.clone()
    }

    /// Whether this is a GtkCellAreaBox class or one of its subclasses.
    pub fn is_box(&self) -> bool {
        self.0.box_area
    }

    fn ancestry(&self) -> impl Iterator<Item = Self> {
        std::iter::successors(Some(self.clone()), |class| class.0.parent.clone())
    }

    /// gtk_cell_area_class_install_cell_property: refuses ID 0, construct flags, a claimed
    /// specification, a missing handler for its access, and a name the class already finds.
    pub fn install_cell_property(
        &self,
        id: u32,
        spec: &CellPropertySpec,
    ) -> Result<(), CellAreaError> {
        let flags = spec.flags();
        if flags.writable && self.0.setter.is_none()
            || flags.readable && self.0.getter.is_none()
            || id == 0
            || spec.0.installation.get().is_some()
            || flags.construct
            || flags.construct_only
        {
            return Err(CellAreaError::InvalidValue);
        }
        if self.find_cell_property(spec.name()).is_some() {
            return Err(CellAreaError::DuplicateProperty);
        }
        spec.0.installation.set(Some((self.0.identity, id)));
        self.0.properties.borrow_mut().push(spec.clone());
        Ok(())
    }

    /// The nearest class's property of that name ('_' and '-' are the same).
    pub fn find_cell_property(&self, name: &str) -> Option<CellPropertySpec> {
        let name = cell_property_name(name)?;
        self.ancestry().find_map(|class| {
            class
                .0
                .properties
                .borrow()
                .iter()
                .find(|spec| spec.name() == name)
                .cloned()
        })
    }

    /// Every property the class finds: the root class's first, each class in install order.
    pub fn list_cell_properties(&self) -> Vec<CellPropertySpec> {
        let classes: Vec<Self> = self.ancestry().collect();
        classes
            .iter()
            .rev()
            .flat_map(|class| class.0.properties.borrow().clone())
            .collect()
    }

    // The installing class (it holds the handlers that serve the property) and the ID.
    fn owner_of(&self, spec: &CellPropertySpec) -> Option<(Self, u32)> {
        let (owner, id) = spec.0.installation.get()?;
        self.ancestry()
            .find(|class| class.0.identity == owner)
            .map(|class| (class, id))
    }
}

fn box_cell_property(id: u32) -> Result<(u32, &'static str, CellPackingProperty), CellAreaError> {
    BOX_CELL_PROPERTIES
        .into_iter()
        .find(|(candidate, _, _)| *candidate == id)
        .ok_or(CellAreaError::UnknownProperty)
}

fn pack_type_enum(spec: &CellPropertySpec) -> Result<ColumnEnumType, CellAreaError> {
    match spec.value_type() {
        ColumnType::Enumeration(type_) => Ok(type_.clone()),
        _ => Err(CellAreaError::InvalidValue),
    }
}

#[derive(Clone)]
pub struct CellAreaAllocation {
    pub renderer: CellRenderer,
    pub cell: PixelRect,
    pub background: PixelRect,
}

#[derive(Clone)]
pub struct CellAreaFocusChange {
    pub renderer: Option<CellRenderer>,
    pub path: Option<String>,
}

/// apply-attributes payload; stop_emission skips the remaining handlers.
#[derive(Clone)]
pub struct CellAreaApply {
    pub model: ColumnModel,
    pub iter: ColumnIter,
    pub is_expander: bool,
    pub is_expanded: bool,
    pub path: String,
    stopped: Rc<Cell<bool>>,
}

impl CellAreaApply {
    pub fn stop_emission(&self) {
        self.stopped.set(true);
    }
}

// Add-editable publishes the nullable current focus cell, which can differ
// from the edited renderer. Removal keeps its actual edited-renderer identity.
#[derive(Clone)]
pub struct CellAreaAddEditable {
    pub renderer: Option<CellRenderer>,
    pub editor: CellEditable,
    pub cell: PixelRect,
    pub path: Option<String>,
}

#[derive(Clone)]
pub struct CellAreaEditableChange {
    pub renderer: CellRenderer,
    pub editor: CellEditable,
    pub cell: PixelRect,
    pub path: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CellAreaProperty {
    FocusCell,
    EditedCell,
    EditWidget,
    Spacing,
    Orientation,
}

impl CellAreaProperty {
    /// The GObject property name its notify carries.
    pub fn name(self) -> &'static str {
        match self {
            Self::FocusCell => "focus-cell",
            Self::EditedCell => "edited-cell",
            Self::EditWidget => "edit-widget",
            Self::Spacing => "spacing",
            Self::Orientation => "orientation",
        }
    }
}

#[derive(Clone)]
pub struct CellAreaChange {
    pub properties: Vec<CellAreaProperty>,
}

struct FocusSiblings {
    renderer: CellRenderer,
    siblings: Vec<CellRenderer>,
}

struct AreaEdit {
    renderer: CellRenderer,
    editor: CellEditable,
    cell: PixelRect,
    path: Option<String>,
    removed: HandlerId,
}

impl AreaEdit {
    fn change(&self) -> CellAreaEditableChange {
        CellAreaEditableChange {
            renderer: self.renderer.clone(),
            editor: self.editor.clone(),
            cell: self.cell,
            path: self.path.clone(),
        }
    }
}

struct AreaState {
    orientation: BoxOrientation,
    spacing: i32,
    packing: Vec<(CellRendererId, CellAreaPacking)>,
    focus: Option<CellRenderer>,
    last_focus: Option<CellRendererId>,
    siblings: Vec<FocusSiblings>,
    current_path: Option<String>,
    editing: Option<AreaEdit>,
    edited_cell: Option<CellRenderer>,
    contexts: Vec<Weak<ContextInner>>,
    /// GtkCellAreaBox's per-group visible flags: set by apply_attributes from the renderers'
    /// visibility, cleared when the groups are rebuilt (keyed by each group's renderers).
    group_flags: Vec<(Vec<CellRendererId>, bool)>,
}

struct AreaInner {
    layout: CellLayout,
    state: RefCell<AreaState>,
    changed: Signal<CellAreaChange>,
    notify: crate::signal::NotifySignal,
    focus_changed: Signal<CellAreaFocusChange>,
    apply: Signal<CellAreaApply>,
    apply_after: Signal<CellAreaApply>,
    add_editable: Signal<CellAreaAddEditable>,
    add_editable_after: Signal<CellAreaAddEditable>,
    add_editable_emissions: RefCell<Vec<Rc<Cell<bool>>>>,
    remove_editable: Signal<CellAreaEditableChange>,
    rtl: Cell<bool>,
    /// Created on first use (a box class of its own) unless the area was made with one.
    class: RefCell<Option<CellAreaClass>>,
}

impl Drop for AreaInner {
    fn drop(&mut self) {
        if let Some(edit) = self.state.get_mut().editing.take() {
            edit.editor.disconnect_remove_widget(edit.removed);
            edit.editor.set_editing_canceled(true);
            edit.renderer.stop_editing(true);
        }
    }
}

/// Shared area handle; equality is identity.
#[derive(Clone)]
pub struct CellArea(Rc<AreaInner>);

impl PartialEq for CellArea {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for CellArea {}

#[derive(Clone)]
pub struct WeakCellArea(Weak<AreaInner>);

impl WeakCellArea {
    pub fn upgrade(&self) -> Option<CellArea> {
        self.0.upgrade().map(CellArea)
    }
}

impl fmt::Debug for CellArea {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CellArea")
            .field("cells", &self.0.layout.entries().len())
            .finish_non_exhaustive()
    }
}

impl CellArea {
    fn with_layout(layout: CellLayout) -> Result<Self, CellAreaError> {
        let area = Self(Rc::new(AreaInner {
            layout,
            state: RefCell::new(AreaState {
                orientation: BoxOrientation::Horizontal,
                spacing: 0,
                packing: Vec::new(),
                focus: None,
                last_focus: None,
                siblings: Vec::new(),
                current_path: None,
                editing: None,
                edited_cell: None,
                contexts: Vec::new(),
                group_flags: Vec::new(),
            }),
            changed: Signal::new(),
            notify: crate::signal::NotifySignal::new(),
            focus_changed: Signal::new(),
            apply: Signal::new(),
            apply_after: Signal::new(),
            add_editable: Signal::new(),
            add_editable_after: Signal::new(),
            add_editable_emissions: RefCell::new(Vec::new()),
            remove_editable: Signal::new(),
            rtl: Cell::new(false),
            class: RefCell::new(None),
        }));
        area.0.layout.bind_area(area.downgrade())?;
        Ok(area)
    }

    pub fn downgrade(&self) -> WeakCellArea {
        WeakCellArea(Rc::downgrade(&self.0))
    }

    pub fn layout(&self) -> CellLayout {
        self.0.layout.clone()
    }

    pub fn orientation(&self) -> BoxOrientation {
        self.0.state.borrow().orientation
    }

    pub fn get_spacing(&self) -> i32 {
        self.0.state.borrow().spacing
    }

    pub fn set_orientation(&self, value: BoxOrientation) {
        if self.orientation() != value {
            self.0.state.borrow_mut().orientation = value;
            self.reset_contexts();
            self.notify(CellAreaProperty::Orientation);
        }
    }

    pub fn set_spacing(&self, value: i32) {
        if self.get_spacing() != value {
            self.0.state.borrow_mut().spacing = value;
            self.reset_contexts();
            self.notify(CellAreaProperty::Spacing);
        }
    }

    pub fn add(&self, renderer: &CellRenderer) -> Result<(), CellAreaError> {
        self.pack(renderer, CellAreaPacking::default())
    }

    /// CellLayout packing: expand and side come from the call; align off, fixed size on.
    pub fn layout_pack_start(
        &self,
        renderer: &CellRenderer,
        expand: bool,
    ) -> Result<(), CellAreaError> {
        self.pack_layout_cell(renderer, expand, CellPackType::Start)
    }

    pub fn layout_pack_end(
        &self,
        renderer: &CellRenderer,
        expand: bool,
    ) -> Result<(), CellAreaError> {
        self.pack_layout_cell(renderer, expand, CellPackType::End)
    }

    fn pack_layout_cell(
        &self,
        renderer: &CellRenderer,
        expand: bool,
        pack_type: CellPackType,
    ) -> Result<(), CellAreaError> {
        self.pack(
            renderer,
            CellAreaPacking {
                expand,
                pack_type,
                ..CellAreaPacking::default()
            },
        )
    }

    /// Record the area packing, then admit the renderer to the layout; a refused admission
    /// drops the provisional packing record.
    fn pack(&self, renderer: &CellRenderer, packing: CellAreaPacking) -> Result<(), CellAreaError> {
        let id = renderer.id();
        if self.has_renderer(renderer)
            || self
                .0
                .state
                .borrow()
                .packing
                .iter()
                .any(|entry| entry.0 == id)
        {
            return Err(CellAreaError::InvalidValue);
        }
        self.0.state.borrow_mut().packing.push((id, packing));
        let result = if packing.pack_type == CellPackType::End {
            self.0.layout.pack_end(renderer, packing.expand)
        } else {
            self.0.layout.pack_start(renderer, packing.expand)
        };
        if result.is_err() && !self.has_renderer(renderer) {
            self.0
                .state
                .borrow_mut()
                .packing
                .retain(|entry| entry.0 != id);
        }
        Ok(result?)
    }

    /// Called by the layout after any structural change: forget state of removed renderers,
    /// cancel their edit, clear their focus, then reset all contexts.
    pub(crate) fn layout_changed(&self) -> Result<(), CellAreaError> {
        let current: Vec<CellRendererId> = self
            .0
            .layout
            .entries()
            .iter()
            .map(|entry| entry.renderer.id())
            .collect();
        let removed = |id: CellRendererId| !current.contains(&id);
        let (removed_focus, removed_edit) = {
            let mut state = self.0.state.borrow_mut();
            state.packing.retain(|entry| !removed(entry.0));
            if state.last_focus.is_some_and(removed) {
                state.last_focus = None;
            }
            for group in &mut state.siblings {
                group.siblings.retain(|cell| !removed(cell.id()));
            }
            state.siblings.retain(|group| !removed(group.renderer.id()));
            (
                state
                    .focus
                    .as_ref()
                    .is_some_and(|focus| removed(focus.id())),
                state
                    .editing
                    .as_ref()
                    .is_some_and(|edit| removed(edit.renderer.id())),
            )
        };
        if removed_edit {
            self.stop_editing(true)?;
        }
        if removed_focus {
            self.set_focus_cell(None);
        }
        self.reset_contexts();
        Ok(())
    }

    pub fn add_with_properties(
        &self,
        renderer: &CellRenderer,
        values: &[(CellPackingProperty, CellPackingValue)],
    ) -> Result<(), CellAreaError> {
        let mut packing = CellAreaPacking::default();
        for (property, value) in values {
            assign_packing(&mut packing, *property, *value)?;
        }
        self.pack(renderer, packing)
    }

    pub fn remove(&self, renderer: &CellRenderer) -> Result<(), CellAreaError> {
        if !self.has_renderer(renderer) {
            return Err(CellAreaError::ForeignRenderer);
        }
        self.0.layout.remove_renderer(renderer)?;
        Ok(())
    }

    pub fn has_renderer(&self, renderer: &CellRenderer) -> bool {
        self.0
            .layout
            .entries()
            .iter()
            .any(|entry| entry.renderer.id() == renderer.id())
    }

    /// Visit owned renderers in layout order until the callback returns true.
    pub fn foreach(&self, mut callback: impl FnMut(&CellRenderer) -> bool) {
        for cell in self.0.layout.get_cells() {
            if self.has_renderer(&cell) && callback(&cell) {
                break;
            }
        }
    }

    pub fn attribute_connect(
        &self,
        renderer: &CellRenderer,
        property: &str,
        column: usize,
    ) -> Result<(), CellAreaError> {
        if property.is_empty() {
            return Err(CellAreaError::InvalidValue);
        }
        let mut attributes = self.0.layout.attributes(renderer)?;
        if attributes
            .iter()
            .any(|attribute| attribute.property == property)
        {
            return Err(CellAreaError::DuplicateAttribute);
        }
        attributes.insert(
            0,
            CellAttribute {
                property: property.to_owned(),
                column,
            },
        );
        self.0.layout.set_attributes(renderer, &attributes)?;
        Ok(())
    }

    pub fn attribute_disconnect(
        &self,
        renderer: &CellRenderer,
        property: &str,
    ) -> Result<(), CellAreaError> {
        let mut attributes = self.0.layout.attributes(renderer)?;
        attributes.retain(|attribute| attribute.property != property);
        self.0.layout.set_attributes(renderer, &attributes)?;
        Ok(())
    }

    pub fn attribute_get_column(
        &self,
        renderer: &CellRenderer,
        property: &str,
    ) -> Result<Option<usize>, CellAreaError> {
        Ok(self
            .0
            .layout
            .attributes(renderer)?
            .iter()
            .find(|attribute| attribute.property == property)
            .map(|attribute| attribute.column))
    }

    /// The area's cell-property class (GTK_CELL_AREA_GET_CLASS).
    pub fn get_class(&self) -> CellAreaClass {
        self.0
            .class
            .borrow_mut()
            .get_or_insert_with(CellAreaClass::new_box)
            .clone()
    }

    // The specification the area's class finds and the handlers of the class that installed it.
    fn class_property(
        &self,
        name: &str,
    ) -> Result<(CellPropertySpec, CellAreaClass, u32), CellAreaError> {
        let class = self.get_class();
        let spec = class
            .find_cell_property(name)
            .ok_or(CellAreaError::UnknownProperty)?;
        let (owner, id) = class
            .owner_of(&spec)
            .ok_or(CellAreaError::UnknownProperty)?;
        Ok((spec, owner, id))
    }

    /// gtk_cell_area_cell_get_property through the area's class registry; the installing
    /// class's getter answers, whether or not the area holds the renderer.
    pub fn cell_get_property_value(
        &self,
        renderer: &CellRenderer,
        name: &str,
    ) -> Result<ColumnValue, CellAreaError> {
        let (spec, owner, id) = self.class_property(name)?;
        let getter = owner.0.getter.as_ref();
        let getter = getter
            .filter(|_| spec.flags().readable)
            .ok_or(CellAreaError::NotReadable)?;
        let value = getter(self, renderer, id, &spec)?;
        if !spec.value_type().accepts(&value) {
            return Err(CellAreaError::InvalidValue);
        }
        Ok(value)
    }

    /// gtk_cell_area_cell_set_property through the area's class registry: a value of another
    /// type is refused before the installing class's setter runs.
    pub fn cell_set_property_value(
        &self,
        renderer: &CellRenderer,
        name: &str,
        value: &ColumnValue,
    ) -> Result<(), CellAreaError> {
        let (spec, owner, id) = self.class_property(name)?;
        let setter = owner.0.setter.as_ref();
        let setter = setter
            .filter(|_| spec.flags().writable)
            .ok_or(CellAreaError::NotWritable)?;
        if !spec.value_type().accepts(value) {
            return Err(CellAreaError::InvalidValue);
        }
        setter(self, renderer, id, &spec, value)
    }

    pub fn cell_get_property_named(
        &self,
        renderer: &CellRenderer,
        name: &str,
    ) -> Result<CellPackingValue, CellAreaError> {
        self.cell_get_property(renderer, packing_property(name)?)
    }

    pub fn cell_set_property_named(
        &self,
        renderer: &CellRenderer,
        name: &str,
        value: CellPackingValue,
    ) -> Result<(), CellAreaError> {
        self.cell_set_property(renderer, packing_property(name)?, value)
    }

    pub fn cell_get_property(
        &self,
        renderer: &CellRenderer,
        property: CellPackingProperty,
    ) -> Result<CellPackingValue, CellAreaError> {
        let packing = self.packing(renderer)?;
        Ok(match property {
            CellPackingProperty::Expand => CellPackingValue::Bool(packing.expand),
            CellPackingProperty::Align => CellPackingValue::Bool(packing.align),
            CellPackingProperty::FixedSize => CellPackingValue::Bool(packing.fixed_size),
            CellPackingProperty::PackType => CellPackingValue::PackType(packing.pack_type),
        })
    }

    /// Store align/fixed-size here and expand/pack type in the layout, which resets contexts.
    pub fn cell_set_property(
        &self,
        renderer: &CellRenderer,
        property: CellPackingProperty,
        value: CellPackingValue,
    ) -> Result<(), CellAreaError> {
        let previous = self.packing(renderer)?;
        let mut packing = previous;
        assign_packing(&mut packing, property, value)?;
        if packing == previous {
            return Ok(());
        }
        {
            let mut state = self.0.state.borrow_mut();
            let id = renderer.id();
            match state.packing.iter_mut().find(|entry| entry.0 == id) {
                Some(stored) => stored.1 = packing,
                None => state.packing.push((id, packing)),
            }
        }
        self.0.layout.set_renderer_packing(
            renderer,
            packing.expand,
            packing.pack_type == CellPackType::End,
        )?;
        Ok(())
    }

    pub fn cell_get(
        &self,
        renderer: &CellRenderer,
        properties: &[CellPackingProperty],
    ) -> Result<Vec<CellPackingValue>, CellAreaError> {
        properties
            .iter()
            .map(|property| self.cell_get_property(renderer, *property))
            .collect()
    }

    pub fn cell_set(
        &self,
        renderer: &CellRenderer,
        properties: &[(CellPackingProperty, CellPackingValue)],
    ) -> Result<(), CellAreaError> {
        for (property, value) in properties {
            self.cell_set_property(renderer, *property, *value)?;
        }
        Ok(())
    }

    /// Packing of an owned renderer: expand and pack type come from the layout entry.
    fn packing(&self, renderer: &CellRenderer) -> Result<CellAreaPacking, CellAreaError> {
        let entry = self
            .0
            .layout
            .entries()
            .into_iter()
            .find(|entry| entry.renderer.id() == renderer.id())
            .ok_or(CellAreaError::ForeignRenderer)?;
        let stored = self
            .0
            .state
            .borrow()
            .packing
            .iter()
            .find(|stored| stored.0 == renderer.id())
            .map(|stored| stored.1)
            .unwrap_or_default();
        Ok(CellAreaPacking {
            expand: entry.expand,
            pack_type: if entry.pack_end {
                CellPackType::End
            } else {
                CellPackType::Start
            },
            ..stored
        })
    }

    /// Apply the layout attributes first, then ordinary and after handlers fixed at emission
    /// start, all with the original model/iterator/path; stop_emission skips the rest.
    pub fn apply_attributes(
        &self,
        model: &ColumnModel,
        iter: &ColumnIter,
        is_expander: bool,
        is_expanded: bool,
    ) -> Result<(), CellAreaError> {
        let request = CellAreaApply {
            model: model.clone(),
            iter: *iter,
            is_expander,
            is_expanded,
            path: model.get_string_from_iter(iter)?,
            stopped: Rc::new(Cell::new(false)),
        };
        let ordinary = self.0.apply.snapshot_ids();
        let after = self.0.apply_after.snapshot_ids();
        let result = self
            .0
            .layout
            .apply_attributes(model, iter, is_expander, is_expanded);
        if result.is_ok() {
            self.0.state.borrow_mut().current_path = Some(request.path.clone());
            self.flag_visible_groups()?;
        }
        for (signal, ids) in [(&self.0.apply, ordinary), (&self.0.apply_after, after)] {
            if !request.stopped.get() {
                signal.emit_in(&request, &ids, |_, ()| request.stopped.get(), || false);
            }
        }
        result?;
        Ok(())
    }

    pub fn get_current_path_string(&self) -> Option<String> {
        self.0.state.borrow().current_path.clone()
    }

    pub fn get_focus_cell(&self) -> Option<CellRenderer> {
        self.0.state.borrow().focus.clone()
    }

    /// Notify focus-cell only on change; focus-changed is emitted on every call.
    pub fn set_focus_cell(&self, renderer: Option<&CellRenderer>) {
        let changed =
            self.get_focus_cell().as_ref().map(CellRenderer::id) != renderer.map(CellRenderer::id);
        if changed {
            let retired = {
                let mut state = self.0.state.borrow_mut();
                if let Some(renderer) = renderer {
                    state.last_focus = Some(renderer.id());
                }
                std::mem::replace(&mut state.focus, renderer.cloned())
            };
            drop(retired);
            self.notify(CellAreaProperty::FocusCell);
        }
        self.0.focus_changed.emit(&CellAreaFocusChange {
            renderer: self.get_focus_cell(),
            path: self.get_current_path_string(),
        });
    }

    pub fn add_focus_sibling(
        &self,
        renderer: &CellRenderer,
        sibling: &CellRenderer,
    ) -> Result<(), CellAreaError> {
        if renderer.id() == sibling.id()
            || !self.has_renderer(renderer)
            || !self.has_renderer(sibling)
            || self.is_focus_sibling(renderer, sibling)
        {
            return Err(CellAreaError::InvalidValue);
        }
        let mut state = self.0.state.borrow_mut();
        if let Some(group) = state
            .siblings
            .iter_mut()
            .find(|group| group.renderer.id() == renderer.id())
        {
            group.siblings.push(sibling.clone());
        } else {
            state.siblings.push(FocusSiblings {
                renderer: renderer.clone(),
                siblings: vec![sibling.clone()],
            });
        }
        Ok(())
    }

    pub fn remove_focus_sibling(
        &self,
        renderer: &CellRenderer,
        sibling: &CellRenderer,
    ) -> Result<(), CellAreaError> {
        let removed = {
            let mut state = self.0.state.borrow_mut();
            let group = state
                .siblings
                .iter_mut()
                .find(|group| group.renderer.id() == renderer.id())
                .ok_or(CellAreaError::InvalidValue)?;
            let position = group
                .siblings
                .iter()
                .position(|cell| cell.id() == sibling.id())
                .ok_or(CellAreaError::InvalidValue)?;
            group.siblings.remove(position)
        };
        drop(removed);
        Ok(())
    }

    pub fn is_focus_sibling(&self, renderer: &CellRenderer, sibling: &CellRenderer) -> bool {
        self.0
            .state
            .borrow()
            .siblings
            .iter()
            .find(|group| group.renderer.id() == renderer.id())
            .is_some_and(|group| group.siblings.iter().any(|cell| cell.id() == sibling.id()))
    }

    pub fn get_focus_siblings(&self, renderer: &CellRenderer) -> Vec<CellRenderer> {
        self.0
            .state
            .borrow()
            .siblings
            .iter()
            .find(|group| group.renderer.id() == renderer.id())
            .map_or_else(Vec::new, |group| group.siblings.clone())
    }

    pub fn get_focus_from_sibling(&self, renderer: &CellRenderer) -> Option<CellRenderer> {
        // The upstream search keeps the last packed matching focus group when
        // a sibling was explicitly attached to more than one renderer.
        self.0
            .layout
            .get_cells()
            .into_iter()
            .filter(|cell| self.is_focus_sibling(cell, renderer))
            .last()
    }

    pub fn is_activatable(&self) -> bool {
        self.0
            .layout
            .get_cells()
            .iter()
            .any(CellRenderer::is_activatable)
    }

    /// Port of the Box focus handler: cycle through focusable cells that are not focus siblings.
    pub fn focus(&self, direction: CellFocusDirection) -> Result<bool, CellAreaError> {
        let current = self.get_focus_cell();
        if current.is_some() && !self.is_activatable() {
            self.set_focus_cell(None);
            return Ok(false);
        }
        let last = self.0.state.borrow().last_focus;
        let horizontal = self.orientation() == BoxOrientation::Horizontal;
        let rtl = self.0.rtl.get();
        enum Cycle {
            None,
            Next,
            Previous,
            Last,
        }
        let forward = |reversed: bool| {
            if reversed {
                Cycle::Previous
            } else {
                Cycle::Next
            }
        };
        let cycle = match direction {
            CellFocusDirection::TabForward => forward(rtl),
            CellFocusDirection::TabBackward => forward(!rtl),
            CellFocusDirection::Up if !horizontal || last.is_none() => Cycle::Previous,
            CellFocusDirection::Down if !horizontal || last.is_none() => Cycle::Next,
            CellFocusDirection::Left if horizontal || last.is_none() => forward(!rtl),
            CellFocusDirection::Right if horizontal || last.is_none() => forward(rtl),
            _ if current.is_none() => Cycle::Last,
            _ => Cycle::None,
        };
        let mut cells: Vec<_> = self
            .ordered_cells()?
            .into_iter()
            .map(|(cell, _)| cell)
            .collect();
        let next = match cycle {
            Cycle::Last => cells.into_iter().find(|cell| Some(cell.id()) == last),
            Cycle::None => None,
            cycle => {
                if matches!(cycle, Cycle::Previous) {
                    cells.reverse();
                }
                let mut found = current.is_none();
                let mut next = None;
                for cell in cells {
                    if current
                        .as_ref()
                        .is_some_and(|current| current.id() == cell.id())
                    {
                        found = true;
                    } else if found && self.get_focus_from_sibling(&cell).is_none() {
                        // GtkCellAreaBox takes the next non-sibling cell, inert or hidden too
                        // (only a focused area without activatable cells gives up, above).
                        next = Some(cell);
                        break;
                    }
                }
                next
            }
        };
        self.set_focus_cell(next.as_ref());
        Ok(next.is_some())
    }

    pub fn create_context(&self) -> CellAreaContext {
        CellAreaContext::new(self)
    }

    pub fn copy_context(
        &self,
        context: &CellAreaContext,
    ) -> Result<CellAreaContext, CellAreaError> {
        self.validate_context(context)?;
        let copy = CellAreaContext::new(self);
        *copy.0.groups.borrow_mut() = context.0.groups.borrow().clone();
        Ok(copy)
    }

    fn validate_context(&self, context: &CellAreaContext) -> Result<(), CellAreaError> {
        if context.0.area == *self {
            Ok(())
        } else {
            Err(CellAreaError::ForeignContext)
        }
    }

    pub(crate) fn reset_contexts(&self) {
        let contexts: Vec<_> = self
            .0
            .state
            .borrow()
            .contexts
            .iter()
            .filter_map(Weak::upgrade)
            .map(CellAreaContext)
            .collect();
        for context in contexts {
            context.reset();
        }
    }

    pub fn get_request_mode(&self) -> CellRequestMode {
        if self.orientation() == BoxOrientation::Horizontal {
            CellRequestMode::HeightForWidth
        } else {
            CellRequestMode::WidthForHeight
        }
    }

    pub fn get_preferred_width(
        &self,
        context: &CellAreaContext,
        host: &CellRenderContext,
    ) -> Result<CellRequisition, CellAreaError> {
        self.measure(context, host, BoxOrientation::Horizontal, None)
    }

    pub fn get_preferred_height(
        &self,
        context: &CellAreaContext,
        host: &CellRenderContext,
    ) -> Result<CellRequisition, CellAreaError> {
        self.measure(context, host, BoxOrientation::Vertical, None)
    }

    pub fn get_preferred_height_for_width(
        &self,
        context: &CellAreaContext,
        host: &CellRenderContext,
        width: u32,
    ) -> Result<CellRequisition, CellAreaError> {
        self.measure(context, host, BoxOrientation::Vertical, Some(width))
    }

    pub fn get_preferred_width_for_height(
        &self,
        context: &CellAreaContext,
        host: &CellRenderContext,
        height: u32,
    ) -> Result<CellRequisition, CellAreaError> {
        self.measure(context, host, BoxOrientation::Horizontal, Some(height))
    }

    /// Shrink by the host padding; padding wider than the rectangle splits it in half.
    pub fn inner_cell_area(
        &self,
        host: &CellRenderContext,
        rect: PixelRect,
    ) -> Result<PixelRect, CellAreaError> {
        let padding = host.style.padding;
        let (left, right) = clipped_insets(padding.left, padding.right, rect.width());
        let (top, bottom) = clipped_insets(padding.top, padding.bottom, rect.height());
        PixelRect::new(
            rect.x() + i64::from(left),
            rect.y() + i64::from(top),
            rect.width() - left - right,
            rect.height() - top - bottom,
        )
        .map_err(failure)
    }

    pub fn request_renderer(
        &self,
        renderer: &CellRenderer,
        orientation: BoxOrientation,
        host: &CellRenderContext,
        for_size: Option<u32>,
    ) -> Result<CellRequisition, CellAreaError> {
        let padding = host.style.padding;
        let extra = match orientation {
            BoxOrientation::Horizontal => u64::from(padding.left) + u64::from(padding.right),
            BoxOrientation::Vertical => u64::from(padding.top) + u64::from(padding.bottom),
        };
        // GTK3 subtracts the requested-axis padding even from the opposite-axis
        // constraint; preserve that source quirk rather than silently changing it.
        let for_size = for_size.map(|size| u64::from(size).saturating_sub(extra) as u32);
        let result = match (orientation, for_size) {
            (BoxOrientation::Horizontal, None) => renderer.get_preferred_width(host)?,
            (BoxOrientation::Vertical, None) => renderer.get_preferred_height(host)?,
            (BoxOrientation::Horizontal, Some(size)) => {
                renderer.get_preferred_width_for_height(host, size)?
            }
            (BoxOrientation::Vertical, Some(size)) => {
                renderer.get_preferred_height_for_width(host, size)?
            }
        };
        checked_request(
            u64::from(result.minimum) + extra,
            u64::from(result.natural) + extra,
        )
    }

    // GObject notify of the property, then the typed changed signal.
    fn notify(&self, property: CellAreaProperty) {
        self.0.notify.emit(property.name());
        self.0.changed.emit(&CellAreaChange {
            properties: vec![property],
        });
    }

    /// GObject "notify" (optionally "notify::detail") of the area's own properties.
    pub fn connect_notify(
        &self,
        detail: Option<&str>,
        callback: impl Fn(&crate::signal::PropertyNotify) + 'static,
    ) -> HandlerId {
        self.0.notify.connect(detail, callback)
    }

    pub fn disconnect_notify(&self, id: HandlerId) -> bool {
        self.0.notify.disconnect(id)
    }

    pub fn connect_changed(&self, callback: impl Fn(&CellAreaChange) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, id: HandlerId) -> bool {
        self.0.changed.disconnect(id)
    }

    pub fn connect_focus_changed(
        &self,
        callback: impl Fn(&CellAreaFocusChange) + 'static,
    ) -> HandlerId {
        self.0.focus_changed.connect(callback)
    }

    pub fn disconnect_focus_changed(&self, id: HandlerId) -> bool {
        self.0.focus_changed.disconnect(id)
    }

    pub fn connect_apply_attributes(
        &self,
        callback: impl Fn(&CellAreaApply) + 'static,
    ) -> HandlerId {
        self.0.apply.connect(callback)
    }

    pub fn connect_apply_attributes_after(
        &self,
        callback: impl Fn(&CellAreaApply) + 'static,
    ) -> HandlerId {
        self.0.apply_after.connect(callback)
    }

    pub fn disconnect_apply_attributes(&self, id: HandlerId) -> bool {
        self.0.apply.disconnect(id) || self.0.apply_after.disconnect(id)
    }

    pub fn connect_add_editable(
        &self,
        callback: impl Fn(&CellAreaAddEditable) + 'static,
    ) -> HandlerId {
        self.0.add_editable.connect(callback)
    }

    pub fn connect_add_editable_after(
        &self,
        callback: impl Fn(&CellAreaAddEditable) + 'static,
    ) -> HandlerId {
        self.0.add_editable_after.connect(callback)
    }

    pub fn disconnect_add_editable(&self, id: HandlerId) -> bool {
        self.0.add_editable.disconnect(id) || self.0.add_editable_after.disconnect(id)
    }

    /// Stop the innermost running add-editable emission; false when none is running.
    pub fn stop_add_editable_emission(&self) -> bool {
        let emissions = self.0.add_editable_emissions.borrow();
        if let Some(stopped) = emissions.last() {
            stopped.set(true);
            true
        } else {
            false
        }
    }

    fn emit_add_editable(&self, event: &CellAreaAddEditable) {
        let ordinary = self.0.add_editable.snapshot_ids();
        let after = self.0.add_editable_after.snapshot_ids();
        let stopped = Rc::new(Cell::new(false));
        self.0
            .add_editable_emissions
            .borrow_mut()
            .push(stopped.clone());
        for (signal, ids) in [
            (&self.0.add_editable, ordinary),
            (&self.0.add_editable_after, after),
        ] {
            if !stopped.get() {
                signal.emit_in(event, &ids, |_, ()| stopped.get(), || false);
            }
        }
        self.0
            .add_editable_emissions
            .borrow_mut()
            .retain(|entry| !Rc::ptr_eq(entry, &stopped));
    }

    pub fn connect_remove_editable(
        &self,
        callback: impl Fn(&CellAreaEditableChange) + 'static,
    ) -> HandlerId {
        self.0.remove_editable.connect(callback)
    }

    pub fn disconnect_remove_editable(&self, id: HandlerId) -> bool {
        self.0.remove_editable.disconnect(id)
    }
}

fn assign_packing(
    packing: &mut CellAreaPacking,
    property: CellPackingProperty,
    value: CellPackingValue,
) -> Result<(), CellAreaError> {
    match (property, value) {
        (CellPackingProperty::Expand, CellPackingValue::Bool(value)) => packing.expand = value,
        (CellPackingProperty::Align, CellPackingValue::Bool(value)) => packing.align = value,
        (CellPackingProperty::FixedSize, CellPackingValue::Bool(value)) => {
            packing.fixed_size = value
        }
        (CellPackingProperty::PackType, CellPackingValue::PackType(value)) => {
            packing.pack_type = value
        }
        _ => return Err(CellAreaError::InvalidValue),
    }
    Ok(())
}

fn checked_request(minimum: u64, natural: u64) -> Result<CellRequisition, CellAreaError> {
    if minimum > natural || natural > i32::MAX as u64 {
        return Err(CellAreaError::InvalidValue);
    }
    Ok(CellRequisition {
        minimum: minimum as u32,
        natural: natural as u32,
    })
}

fn checked_signed_request(minimum: i64, natural: i64) -> Result<CellRequisition, CellAreaError> {
    checked_request(minimum.max(0) as u64, natural.max(minimum).max(0) as u64)
}

fn clipped_insets(first: u32, last: u32, extent: u32) -> (u32, u32) {
    if u64::from(first) + u64::from(last) > u64::from(extent) {
        (extent / 2, extent.div_ceil(2))
    } else {
        (first, last)
    }
}

/// Row-size context state: pushed request maxima and the last allocation.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CellAreaContextSnapshot {
    pub minimum_width: i32,
    pub natural_width: i32,
    pub minimum_height: i32,
    pub natural_height: i32,
    pub allocation_width: i32,
    pub allocation_height: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CellContextProperty {
    MinimumWidth,
    NaturalWidth,
    MinimumHeight,
    NaturalHeight,
}

#[derive(Clone, Debug)]
pub struct CellAreaContextChange {
    pub before: CellAreaContextSnapshot,
    pub after: CellAreaContextSnapshot,
    pub properties: Vec<CellContextProperty>,
}

struct BoxCellGroup {
    cells: Vec<(CellRenderer, CellAreaPacking)>,
    aligned: bool,
    expand_cells: usize,
    /// GTK's group->visible: what the last apply_attributes saw, false for new groups.
    flagged: bool,
}

impl BoxCellGroup {
    fn visible(&self) -> bool {
        self.flagged
    }

    fn renderers_visible(&self) -> bool {
        self.cells.iter().any(|(cell, _)| cell.get_visible())
    }

    fn signature(&self) -> Vec<CellRendererId> {
        self.cells.iter().map(|(cell, _)| cell.id()).collect()
    }
}

/// Per-group request maxima for one axis and optional opposing size.
#[derive(Clone)]
struct GroupCache {
    axis: BoxOrientation,
    for_size: Option<u32>,
    requests: Vec<CellRequisition>,
}

struct ContextInner {
    area: CellArea,
    state: Cell<CellAreaContextSnapshot>,
    groups: RefCell<Vec<GroupCache>>,
    changed: Signal<CellAreaContextChange>,
}

/// Shared context handle; equality is identity.
#[derive(Clone)]
pub struct CellAreaContext(Rc<ContextInner>);

impl PartialEq for CellAreaContext {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for CellAreaContext {}

impl fmt::Debug for CellAreaContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CellAreaContext")
            .field("state", &self.snapshot())
            .finish_non_exhaustive()
    }
}

impl CellAreaContext {
    pub fn new(area: &CellArea) -> Self {
        let context = Self(Rc::new(ContextInner {
            area: area.clone(),
            state: Cell::new(CellAreaContextSnapshot::default()),
            groups: RefCell::new(Vec::new()),
            changed: Signal::new(),
        }));
        let mut state = area.0.state.borrow_mut();
        state.contexts.retain(|context| context.strong_count() != 0);
        state.contexts.push(Rc::downgrade(&context.0));
        context
    }

    pub fn get_area(&self) -> CellArea {
        self.0.area.clone()
    }

    pub fn snapshot(&self) -> CellAreaContextSnapshot {
        self.0.state.get()
    }

    pub fn get_preferred_width(&self) -> (i32, i32) {
        let state = self.snapshot();
        (state.minimum_width, state.natural_width)
    }

    pub fn get_preferred_height(&self) -> (i32, i32) {
        let state = self.snapshot();
        (state.minimum_height, state.natural_height)
    }

    pub fn get_allocation(&self) -> (i32, i32) {
        let state = self.snapshot();
        (state.allocation_width, state.allocation_height)
    }

    /// Height summed from the group requests cached for this width.
    pub fn get_preferred_height_for_width(
        &self,
        width: u32,
    ) -> Result<CellRequisition, CellAreaError> {
        self.group_sum(BoxOrientation::Vertical, Some(width))
    }

    pub fn get_preferred_width_for_height(
        &self,
        height: u32,
    ) -> Result<CellRequisition, CellAreaError> {
        self.group_sum(BoxOrientation::Horizontal, Some(height))
    }

    pub fn allocate(&self, width: i32, height: i32) {
        let mut state = self.snapshot();
        state.allocation_width = width;
        state.allocation_height = height;
        self.0.state.set(state);
    }

    /// Clear requests, allocation and group caches, notifying changed request values.
    pub fn reset(&self) {
        let before = self.snapshot();
        self.0.state.set(CellAreaContextSnapshot::default());
        self.0.groups.borrow_mut().clear();
        self.emit_change(before);
    }

    // GTK's push and reset freeze notify: the changed names thaw newest first.
    fn emit_change(&self, before: CellAreaContextSnapshot) {
        let after = self.snapshot();
        let properties: Vec<_> = [
            (
                before.minimum_width != after.minimum_width,
                CellContextProperty::MinimumWidth,
            ),
            (
                before.natural_width != after.natural_width,
                CellContextProperty::NaturalWidth,
            ),
            (
                before.minimum_height != after.minimum_height,
                CellContextProperty::MinimumHeight,
            ),
            (
                before.natural_height != after.natural_height,
                CellContextProperty::NaturalHeight,
            ),
        ]
        .into_iter()
        .rev()
        .filter_map(|(changed, property)| changed.then_some(property))
        .collect();
        if !properties.is_empty() {
            self.0.changed.emit(&CellAreaContextChange {
                before,
                after,
                properties,
            });
        }
    }

    pub fn push_preferred_width(&self, minimum: i32, natural: i32) {
        self.push(BoxOrientation::Horizontal, minimum, natural)
    }

    pub fn push_preferred_height(&self, minimum: i32, natural: i32) {
        self.push(BoxOrientation::Vertical, minimum, natural)
    }

    /// Grow the pushed request maxima for one axis.
    fn push(&self, axis: BoxOrientation, minimum: i32, natural: i32) {
        let before = self.snapshot();
        let mut after = before;
        match axis {
            BoxOrientation::Horizontal => {
                after.minimum_width = after.minimum_width.max(minimum);
                after.natural_width = after.natural_width.max(natural);
            }
            BoxOrientation::Vertical => {
                after.minimum_height = after.minimum_height.max(minimum);
                after.natural_height = after.natural_height.max(natural);
            }
        }
        self.0.state.set(after);
        self.emit_change(before);
    }

    /// Cached group requests for the exact constraint, else the unconstrained cache, else zero.
    fn group_requests(
        &self,
        axis: BoxOrientation,
        for_size: Option<u32>,
        groups: &[BoxCellGroup],
    ) -> Vec<CellRequisition> {
        let caches = self.0.groups.borrow();
        let cached = caches
            .iter()
            .find(|entry| entry.axis == axis && entry.for_size == for_size)
            .or_else(|| {
                caches
                    .iter()
                    .find(|entry| entry.axis == axis && entry.for_size.is_none())
            })
            .filter(|entry| entry.requests.len() == groups.len());
        match cached {
            Some(entry) => entry.requests.clone(),
            None => vec![CellRequisition::default(); groups.len()],
        }
    }

    fn group_sum(
        &self,
        axis: BoxOrientation,
        for_size: Option<u32>,
    ) -> Result<CellRequisition, CellAreaError> {
        let groups = self.0.area.cell_groups()?;
        let requests = self.group_requests(axis, for_size, &groups);
        sum_groups(
            &groups,
            &requests,
            axis == self.0.area.orientation(),
            self.0.area.get_spacing(),
        )
    }

    /// Grow one group's cached request; unconstrained growth pushes the summed request.
    fn record_group(
        &self,
        axis: BoxOrientation,
        for_size: Option<u32>,
        groups: &[BoxCellGroup],
        index: usize,
        request: CellRequisition,
    ) -> Result<(), CellAreaError> {
        let grew = {
            let mut caches = self.0.groups.borrow_mut();
            let slot = match caches
                .iter()
                .position(|entry| entry.axis == axis && entry.for_size == for_size)
            {
                Some(slot) => slot,
                None => {
                    caches.push(GroupCache {
                        axis,
                        for_size,
                        requests: vec![CellRequisition::default(); groups.len()],
                    });
                    caches.len() - 1
                }
            };
            let requests = &mut caches[slot].requests;
            requests.resize(groups.len(), CellRequisition::default());
            let previous = requests[index];
            requests[index] = CellRequisition {
                minimum: previous.minimum.max(request.minimum),
                natural: previous.natural.max(request.natural),
            };
            previous != requests[index]
        };
        if for_size.is_none() && grew {
            let summed = self.group_sum(axis, None)?;
            self.push(axis, summed.minimum as i32, summed.natural as i32);
        }
        Ok(())
    }

    /// Groups with a nonzero natural request that are visible or not after the last aligned one.
    fn selected_groups(
        &self,
        axis: BoxOrientation,
        for_size: Option<u32>,
        groups: &[BoxCellGroup],
    ) -> Vec<(usize, CellRequisition)> {
        let last_aligned = last_visible_aligned(groups);
        self.group_requests(axis, for_size, groups)
            .into_iter()
            .enumerate()
            .filter(|(index, request)| {
                request.natural != 0 && (*index <= last_aligned || groups[*index].visible())
            })
            .collect()
    }

    pub fn connect_changed(
        &self,
        callback: impl Fn(&CellAreaContextChange) + 'static,
    ) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, id: HandlerId) -> bool {
        self.0.changed.disconnect(id)
    }
}

#[derive(Clone)]
pub struct CellAreaBox(CellArea);

impl CellAreaBox {
    pub fn new() -> Result<Self, CellAreaError> {
        Self::with_layout(CellLayout::new())
    }

    pub fn with_layout(layout: CellLayout) -> Result<Self, CellAreaError> {
        Ok(Self(CellArea::with_layout(layout)?))
    }

    /// A box area of an explicit class shared with other areas; the class must be a box class.
    pub fn new_with_class(class: &CellAreaClass) -> Result<Self, CellAreaError> {
        if !class.is_box() {
            return Err(CellAreaError::InvalidValue);
        }
        let area = Self::new()?;
        area.0.0.class.replace(Some(class.clone()));
        Ok(area)
    }

    pub fn area(&self) -> CellArea {
        self.0.clone()
    }

    pub fn get_spacing(&self) -> i32 {
        self.0.get_spacing()
    }

    pub fn set_spacing(&self, spacing: i32) {
        self.0.set_spacing(spacing)
    }

    pub fn pack_start(
        &self,
        renderer: &CellRenderer,
        expand: bool,
        align: bool,
        fixed: bool,
    ) -> Result<(), CellAreaError> {
        self.pack(renderer, expand, align, fixed, CellPackType::Start)
    }

    pub fn pack_end(
        &self,
        renderer: &CellRenderer,
        expand: bool,
        align: bool,
        fixed: bool,
    ) -> Result<(), CellAreaError> {
        self.pack(renderer, expand, align, fixed, CellPackType::End)
    }

    fn pack(
        &self,
        renderer: &CellRenderer,
        expand: bool,
        align: bool,
        fixed_size: bool,
        pack_type: CellPackType,
    ) -> Result<(), CellAreaError> {
        self.0.pack(
            renderer,
            CellAreaPacking {
                expand,
                align,
                fixed_size,
                pack_type,
            },
        )
    }
}

/// One renderer's main-axis span before conversion to a rectangle.
struct AxisAllocation {
    renderer: CellRenderer,
    position: i64,
    size: u32,
}

type CellRequest = (CellRenderer, CellAreaPacking, CellRequisition);

impl CellArea {
    /// Start-packed cells in order, then end-packed cells in reverse order.
    fn ordered_cells(&self) -> Result<Vec<(CellRenderer, CellAreaPacking)>, CellAreaError> {
        let mut start = Vec::new();
        let mut end = Vec::new();
        for entry in self.0.layout.entries() {
            let packing = self.packing(&entry.renderer)?;
            if packing.pack_type == CellPackType::End {
                end.push((entry.renderer, packing));
            } else {
                start.push((entry.renderer, packing));
            }
        }
        end.reverse();
        start.extend(end);
        Ok(start)
    }

    // Group boundaries, floating cells and cached fixed/aligned spans follow GTK3 Box context.
    // Packing changes reset caches; row visibility selects spans, keeping prior size maxima.
    fn cell_groups(&self) -> Result<Vec<BoxCellGroup>, CellAreaError> {
        let mut groups: Vec<BoxCellGroup> = Vec::new();
        let mut previous_fixed = false;
        for (renderer, packing) in self.ordered_cells()? {
            let group = match groups.last_mut() {
                Some(group) if !packing.align && !packing.fixed_size && !previous_fixed => group,
                _ => {
                    groups.push(BoxCellGroup {
                        cells: Vec::new(),
                        aligned: false,
                        expand_cells: 0,
                        flagged: false,
                    });
                    groups.last_mut().expect("group just pushed")
                }
            };
            group.aligned |= packing.align;
            group.expand_cells += usize::from(packing.expand);
            group.cells.push((renderer, packing));
            previous_fixed = packing.fixed_size;
        }
        let mut state = self.0.state.borrow_mut();
        let same = state.group_flags.len() == groups.len()
            && state
                .group_flags
                .iter()
                .zip(&groups)
                .all(|((ids, _), group)| *ids == group.signature());
        if same {
            for (group, (_, flagged)) in groups.iter_mut().zip(&state.group_flags) {
                group.flagged = *flagged;
            }
        } else {
            state.group_flags = groups
                .iter()
                .map(|group| (group.signature(), false))
                .collect();
        }
        Ok(groups)
    }

    /// gtk_cell_area_box_apply_attributes: each group's visible flag follows its renderers.
    fn flag_visible_groups(&self) -> Result<(), CellAreaError> {
        let groups = self.cell_groups()?;
        self.0.state.borrow_mut().group_flags = groups
            .iter()
            .map(|group| (group.signature(), group.renderers_visible()))
            .collect();
        Ok(())
    }

    /// Main-axis requests of the visible cells.
    fn current_requests(
        &self,
        cells: &[(CellRenderer, CellAreaPacking)],
        host: &CellRenderContext,
        cross_size: Option<u32>,
    ) -> Result<Vec<CellRequest>, CellAreaError> {
        let mut requests = Vec::new();
        for (renderer, packing) in cells {
            if renderer.get_visible() {
                let request =
                    self.request_renderer(renderer, self.orientation(), host, cross_size)?;
                requests.push((renderer.clone(), *packing, request));
            }
        }
        Ok(requests)
    }

    fn measure(
        &self,
        context: &CellAreaContext,
        host: &CellRenderContext,
        axis: BoxOrientation,
        for_size: Option<u32>,
    ) -> Result<CellRequisition, CellAreaError> {
        self.validate_context(context)?;
        self.0.rtl.set(
            self.orientation() == BoxOrientation::Horizontal
                && host.direction == WidgetLayoutDirection::RightToLeft,
        );
        let groups = self.cell_groups()?;
        let main = self.orientation();
        let spacing = self.get_spacing();
        let mut total = CellRequisition::default();
        if axis == main || for_size.is_none() {
            for (index, group) in groups.iter().enumerate() {
                let mut group_request = CellRequisition::default();
                for (renderer, _) in &group.cells {
                    if !renderer.get_visible() {
                        continue;
                    }
                    let request = self.request_renderer(renderer, axis, host, for_size)?;
                    accumulate_request(&mut total, request, axis == main, spacing)?;
                    accumulate_request(&mut group_request, request, axis == main, spacing)?;
                }
                context.record_group(axis, for_size, &groups, index, group_request)?;
            }
            return Ok(total);
        }
        // Opposing-axis request: distribute the constraint over the cached main-axis groups.
        let size = for_size.expect("constrained opposing request");
        let selected = context.selected_groups(main, None, &groups);
        let sizes = distribute_requests(
            &selected
                .iter()
                .map(|(index, request)| (*request, groups[*index].expand_cells != 0))
                .collect::<Vec<_>>(),
            i64::from(size),
            spacing,
            expand_groups(&groups),
        )?;
        for ((index, _), size) in selected.into_iter().zip(sizes) {
            let group = &groups[index];
            let request = if group.cells.len() == 1 {
                self.request_renderer(&group.cells[0].0, axis, host, Some(size))?
            } else {
                let cells = self.current_requests(&group.cells, host, None)?;
                let sizes = allocate_main(&cells, i64::from(size), spacing, group.expand_cells)?;
                let mut request = CellRequisition::default();
                for ((renderer, _, _), size) in cells.iter().zip(sizes) {
                    let next = self.request_renderer(renderer, axis, host, Some(size))?;
                    accumulate_request(&mut request, next, false, spacing)?;
                }
                request
            };
            accumulate_request(&mut total, request, false, spacing)?;
            context.record_group(axis, for_size, &groups, index, request)?;
        }
        Ok(total)
    }

    /// Main-axis spans: without a context allocation every visible cell shares the extent;
    /// otherwise cached group sizes place aligned groups, then cells within each group.
    fn axis_allocations(
        &self,
        context: &CellAreaContext,
        host: &CellRenderContext,
        extent: u32,
        cross_size: u32,
    ) -> Result<Vec<AxisAllocation>, CellAreaError> {
        let groups = self.cell_groups()?;
        let allocation = context.get_allocation();
        let (allocated_extent, allocated_cross) = match self.orientation() {
            BoxOrientation::Horizontal => allocation,
            BoxOrientation::Vertical => (allocation.1, allocation.0),
        };
        let spacing = self.get_spacing();
        let mut cells = Vec::new();
        let mut place = |requests: Vec<CellRequest>, sizes: Vec<u32>, position: &mut i64| {
            for ((renderer, _, _), size) in requests.into_iter().zip(sizes) {
                cells.push(AxisAllocation {
                    renderer,
                    position: *position,
                    size,
                });
                *position = advance(*position, size, spacing)?;
            }
            Ok::<_, CellAreaError>(())
        };
        if allocated_extent <= 0 {
            let requests = self.current_requests(&self.ordered_cells()?, host, Some(cross_size))?;
            let expand = requests
                .iter()
                .filter(|(_, packing, _)| packing.expand)
                .count();
            let sizes = allocate_main(&requests, i64::from(extent), spacing, expand)?;
            place(requests, sizes, &mut 0)?;
        } else {
            let selected = context.selected_groups(
                self.orientation(),
                u32::try_from(allocated_cross).ok(),
                &groups,
            );
            let sizes = distribute_requests(
                &selected
                    .iter()
                    .map(|(index, request)| (*request, groups[*index].expand_cells != 0))
                    .collect::<Vec<_>>(),
                i64::from(allocated_extent),
                spacing,
                expand_groups(&groups),
            )?;
            // Group start positions: aligned groups start where all prior groups end, others
            // follow only the visible groups.
            let mut spans = Vec::new();
            let mut position = 0_i64;
            let mut visible_position = 0_i64;
            for ((index, _), size) in selected.into_iter().zip(sizes) {
                let group = &groups[index];
                if group.aligned {
                    visible_position = position;
                }
                spans.push((group, visible_position, size));
                position = advance(position, size, spacing)?;
                if group.visible() {
                    visible_position = advance(visible_position, size, spacing)?;
                }
            }
            let mut position = 0_i64;
            for (group, start, size) in spans {
                if let [(renderer, packing)] = group.cells.as_slice() {
                    if !renderer.get_visible() {
                        continue;
                    }
                    if packing.align {
                        position = start;
                    }
                    let size = if packing.fixed_size {
                        size
                    } else {
                        let request = self.request_renderer(
                            renderer,
                            self.orientation(),
                            host,
                            Some(cross_size),
                        )?;
                        request.natural.min(size)
                    };
                    let request = (renderer.clone(), *packing, CellRequisition::default());
                    place(vec![request], vec![size], &mut position)?;
                    continue;
                }
                let requests = self.current_requests(&group.cells, host, Some(cross_size))?;
                if requests.is_empty() {
                    continue;
                }
                let available = if group.aligned {
                    position = start;
                    i64::from(size)
                } else {
                    i64::from(size)
                        .checked_add(start - position)
                        .ok_or(CellAreaError::InvalidValue)?
                };
                let expand = requests
                    .iter()
                    .filter(|(_, packing, _)| packing.expand)
                    .count();
                let sizes = allocate_main(&requests, available, spacing, expand)?;
                place(requests, sizes, &mut position)?;
            }
        }
        if self.orientation() == BoxOrientation::Horizontal
            && host.direction == WidgetLayoutDirection::RightToLeft
        {
            for cell in &mut cells {
                cell.position = i64::from(extent)
                    .checked_sub(cell.position)
                    .and_then(|value| value.checked_sub(i64::from(cell.size)))
                    .ok_or(CellAreaError::InvalidValue)?;
            }
        }
        Ok(cells)
    }

    /// Box allocation: cell rectangles clipped to bounds, the last cell filling the remainder,
    /// and backgrounds extended to the row background at the outer edges.
    pub fn allocate(
        &self,
        context: &CellAreaContext,
        host: &CellRenderContext,
        bounds: PixelRect,
        background: PixelRect,
    ) -> Result<Vec<CellAreaAllocation>, CellAreaError> {
        self.validate_context(context)?;
        let main = self.orientation();
        let rtl = main == BoxOrientation::Horizontal
            && host.direction == WidgetLayoutDirection::RightToLeft;
        self.0.rtl.set(rtl);
        if bounds.width() > i32::MAX as u32 || bounds.height() > i32::MAX as u32 {
            return Err(CellAreaError::InvalidValue);
        }
        let (extent, cross_size) = match main {
            BoxOrientation::Horizontal => (bounds.width(), bounds.height()),
            BoxOrientation::Vertical => (bounds.height(), bounds.width()),
        };
        let cells = self.axis_allocations(context, host, extent, cross_size)?;
        let count = cells.len();
        let mut allocations = Vec::new();
        for (index, raw) in cells.into_iter().enumerate() {
            let offset = |origin: i64| {
                origin
                    .checked_add(raw.position)
                    .ok_or(CellAreaError::InvalidValue)
            };
            let cell = match main {
                BoxOrientation::Horizontal => {
                    PixelRect::new(offset(bounds.x())?, bounds.y(), raw.size, bounds.height())
                }
                BoxOrientation::Vertical => {
                    PixelRect::new(bounds.x(), offset(bounds.y())?, bounds.width(), raw.size)
                }
            }
            .map_err(failure)?;
            if cell.x() > bounds.right() || cell.right() < bounds.x() || cell.y() > bounds.bottom()
            {
                break;
            }
            let last = index + 1 == count;
            let cell = if last && rtl {
                rect_from_edges(bounds.x(), cell.y(), cell.right(), cell.bottom())?
            } else if last {
                rect_from_edges(cell.x(), cell.y(), bounds.right(), bounds.bottom())?
            } else {
                rect_from_edges(
                    cell.x(),
                    cell.y(),
                    cell.right().min(bounds.right()),
                    cell.bottom().min(bounds.bottom()),
                )?
            };
            allocations.push(CellAreaAllocation {
                renderer: raw.renderer,
                cell,
                background: box_cell_background(
                    main,
                    rtl,
                    index == 0,
                    last,
                    cell,
                    bounds,
                    background,
                )?,
            });
        }
        Ok(allocations)
    }

    /// Visit allocated cells in order until the callback returns true.

    pub fn foreach_alloc(
        &self,
        context: &CellAreaContext,
        host: &CellRenderContext,
        bounds: PixelRect,
        background: PixelRect,
        mut callback: impl FnMut(&CellAreaAllocation) -> bool,
    ) -> Result<(), CellAreaError> {
        for cell in &self.allocate(context, host, bounds, background)? {
            if callback(cell) {
                break;
            }
        }
        Ok(())
    }

    pub fn get_cell_allocation(
        &self,
        context: &CellAreaContext,
        host: &CellRenderContext,
        renderer: &CellRenderer,
        bounds: PixelRect,
    ) -> Result<Option<PixelRect>, CellAreaError> {
        // GTK answers an empty allocation for a renderer the area does not hold, without a
        // warning: no allocation is found.
        let mut found = None;
        self.foreach_alloc(context, host, bounds, bounds, |cell| {
            if cell.renderer.id() == renderer.id() {
                found = Some(cell.cell);
            }
            found.is_some()
        })?;
        Ok(found)
    }

    pub fn get_cell_at_position(
        &self,
        context: &CellAreaContext,
        host: &CellRenderContext,
        bounds: PixelRect,
        x: i64,
        y: i64,
    ) -> Result<Option<CellAreaAllocation>, CellAreaError> {
        if x < bounds.x() || x > bounds.right() || y < bounds.y() || y > bounds.bottom() {
            return Err(CellAreaError::InvalidValue);
        }
        let mut found = None;
        self.foreach_alloc(context, host, bounds, bounds, |cell| {
            let rect = cell.cell;
            if x >= rect.x() && x < rect.right() && y >= rect.y() && y < rect.bottom() {
                found = Some(cell.clone());
            }
            found.is_some()
        })?;
        Ok(found)
    }

    pub fn render(
        &self,
        context: &CellAreaContext,
        host: &CellRenderContext,
        bounds: PixelRect,
        background: PixelRect,
        flags: CellRendererFlags,
        draw_focus: bool,
    ) -> Result<CellPaint, CellAreaError> {
        // render_cell: every cell gets the caller's flags; the outline covers the focus cell and
        // its siblings (all cells of an inert area) unless an editor is active.
        let style_context = if draw_focus {
            Some(host.widget.get_style_context().map_err(failure)?)
        } else {
            None
        };
        let paint_focus =
            draw_focus && host.widget.has_visible_focus()? && self.get_edited_cell().is_none();
        let focused = flags.contains(CellRendererFlags::FOCUSED);
        let focus_all = focused && draw_focus && !self.is_activatable();
        let focus = if focused { self.get_focus_cell() } else { None };
        let mut cells = Vec::new();
        self.foreach_alloc(context, host, bounds, background, |cell| {
            cells.push(cell.clone());
            false
        })?;
        let mut paint = CellPaint::default();
        let mut focus_bounds: Option<PixelRect> = None;
        for cell in &cells {
            if !self.has_renderer(&cell.renderer) {
                return Err(CellAreaError::ForeignRenderer);
            }
            let inner = self.inner_cell_area(host, cell.cell)?;
            let included = focus_all
                || focus.as_ref().is_some_and(|focus| {
                    focus.id() == cell.renderer.id() || self.is_focus_sibling(focus, &cell.renderer)
                });
            if included {
                let aligned = cell.renderer.get_aligned_area(host, flags, inner)?;
                focus_bounds = Some(match focus_bounds {
                    Some(previous) => rect_from_edges(
                        previous.x().min(aligned.x()),
                        previous.y().min(aligned.y()),
                        previous.right().max(aligned.right()),
                        previous.bottom().max(aligned.bottom()),
                    )?,
                    None => aligned,
                });
            }
            let next = cell.renderer.render(host, cell.background, inner, flags)?;
            paint.clipped_fills.extend(next.clipped_fills);
        }
        if let Some(bounds) = focus_bounds.filter(|bounds| paint_focus && !bounds.is_empty()) {
            let state = CellRenderer::host_state(host, flags);
            let style = match style_context.as_ref() {
                Some(ctx) => ctx.computed_for_state(state).map_err(failure)?,
                None => host
                    .widget
                    .get_style_context()
                    .map_err(failure)?
                    .computed_for_state(state)
                    .map_err(failure)?,
            };
            let clip = VectorClipRect::from_rect(background).map_err(failure)?;
            let mut painter =
                crate::css_paint::CssBoxPainter::with_clip_rect(clip, crate::vector_path::FlattenOptions::default());
            painter.paint_outline(&style, bounds).map_err(failure)?;
            paint.clipped_fills.extend(painter.into_fills());
        }
        Ok(paint)
    }
}

fn advance(position: i64, size: u32, spacing: i32) -> Result<i64, CellAreaError> {
    position
        .checked_add(i64::from(size))
        .and_then(|value| value.checked_add(i64::from(spacing)))
        .ok_or(CellAreaError::InvalidValue)
}

fn expand_groups(groups: &[BoxCellGroup]) -> usize {
    groups
        .iter()
        .filter(|group| group.expand_cells != 0)
        .count()
}

fn last_visible_aligned(groups: &[BoxCellGroup]) -> usize {
    groups
        .iter()
        .rposition(|group| group.aligned && group.visible())
        .unwrap_or(0)
}

/// Sum along the main axis (with spacing after the first nonzero minimum) or take maxima.
fn accumulate_request(
    total: &mut CellRequisition,
    request: CellRequisition,
    sum: bool,
    spacing: i32,
) -> Result<(), CellAreaError> {
    if sum {
        let spacing = if total.minimum > 0 {
            i64::from(spacing)
        } else {
            0
        };
        *total = checked_signed_request(
            i64::from(total.minimum) + spacing + i64::from(request.minimum),
            i64::from(total.natural) + spacing + i64::from(request.natural),
        )?;
    } else {
        total.minimum = total.minimum.max(request.minimum);
        total.natural = total.natural.max(request.natural);
    }
    Ok(())
}

fn sum_groups(
    groups: &[BoxCellGroup],
    requests: &[CellRequisition],
    main: bool,
    spacing: i32,
) -> Result<CellRequisition, CellAreaError> {
    let last = last_visible_aligned(groups);
    let mut total = CellRequisition::default();
    for (index, request) in requests.iter().enumerate() {
        if main {
            if index > last && !groups[index].visible() {
                continue;
            }
            let gap = if total.minimum > 0 && request.natural > 0 {
                i64::from(spacing)
            } else {
                0
            };
            total = checked_signed_request(
                i64::from(total.minimum) + gap + i64::from(request.minimum),
                i64::from(total.natural) + gap + i64::from(request.natural),
            )?;
        } else {
            total.minimum = total.minimum.max(request.minimum);
            total.natural = total.natural.max(request.natural);
        }
    }
    Ok(total)
}

/// Give each cell its minimum, distribute natural growth, then split the rest among expanders.
fn distribute_requests(
    cells: &[(CellRequisition, bool)],
    extent: i64,
    spacing: i32,
    expand_count: usize,
) -> Result<Vec<u32>, CellAreaError> {
    let gaps = i64::from(spacing) * cells.len().saturating_sub(1) as i64;
    let total = cells
        .iter()
        .map(|(request, _)| i64::from(request.minimum))
        .sum::<i64>()
        + gaps;
    let extra = extent.saturating_sub(total).max(0);
    let mut requests = cells
        .iter()
        .map(|(request, _)| RequestedSize::new(request.minimum, request.natural).map_err(failure))
        .collect::<Result<Vec<_>, _>>()?;
    let remaining =
        distribute_natural_allocation(u32::try_from(extra).map_err(failure)?, &mut requests)
            .map_err(failure)?;
    let divisor = u32::try_from(expand_count).map_err(failure)?;
    let (share, mut remainder) = if divisor == 0 {
        (0, 0)
    } else {
        (remaining / divisor, remaining % divisor)
    };
    let mut sizes = Vec::new();
    for ((_, expands), request) in cells.iter().zip(requests) {
        let extra = if *expands {
            let bonus = u32::from(remainder != 0);
            remainder -= bonus;
            share + bonus
        } else {
            0
        };
        let size = request
            .minimum()
            .checked_add(extra)
            .filter(|size| *size <= i32::MAX as u32)
            .ok_or(CellAreaError::InvalidValue)?;
        sizes.push(size);
    }
    Ok(sizes)
}

fn allocate_main(
    cells: &[CellRequest],
    extent: i64,
    spacing: i32,
    expand_count: usize,
) -> Result<Vec<u32>, CellAreaError> {
    let requests: Vec<_> = cells
        .iter()
        .map(|(_, packing, request)| (*request, packing.expand))
        .collect();
    distribute_requests(&requests, extent, spacing, expand_count)
}

fn rect_from_edges(x: i64, y: i64, right: i64, bottom: i64) -> Result<PixelRect, CellAreaError> {
    let width = u32::try_from(right - x).map_err(failure)?;
    let height = u32::try_from(bottom - y).map_err(failure)?;
    PixelRect::new(x, y, width, height).map_err(failure)
}

fn box_cell_background(
    main: BoxOrientation,
    rtl: bool,
    first: bool,
    last: bool,
    cell: PixelRect,
    bounds: PixelRect,
    background: PixelRect,
) -> Result<PixelRect, CellAreaError> {
    let (mut x, mut y, mut right, mut bottom) = (cell.x(), cell.y(), cell.right(), cell.bottom());
    if main == BoxOrientation::Horizontal {
        if first {
            if rtl {
                let width = i64::from(cell.width()) + i64::from(background.width())
                    - i64::from(bounds.width());
                x = background.right() - width;
                right = background.right();
            } else {
                x = background.x();
            }
        }
        if last {
            if rtl {
                let width = right - x;
                x = background.x();
                right = x + width;
            } else {
                right = background.right();
            }
        }
        y = background.y();
        bottom = background.bottom();
    } else {
        if first {
            y = background.y();
        }
        if last {
            bottom = background.bottom();
        }
        x = background.x();
        right = background.right();
    }
    rect_from_edges(x, y, right, bottom)
}

impl CellArea {
    /// Activate the focus cell, or without focus the first visible eligible cell.
    pub fn activate(
        &self,
        context: &CellAreaContext,
        host: &CellRenderContext,
        bounds: PixelRect,
        flags: CellRendererFlags,
        edit_only: bool,
    ) -> Result<bool, CellAreaError> {
        let eligible = |renderer: &CellRenderer| {
            let state = renderer.snapshot();
            state.visible
                && if edit_only {
                    state.mode == CellRendererMode::Editable
                } else {
                    state.mode != CellRendererMode::Inert
                }
        };
        let renderer = match self.get_focus_cell() {
            Some(focus) => eligible(&focus).then_some(focus),
            None => self.0.layout.get_cells().into_iter().find(eligible),
        };
        let Some(renderer) = renderer else {
            return Ok(false);
        };
        let Some(cell) = self.get_cell_allocation(context, host, &renderer, bounds)? else {
            return Ok(false);
        };
        self.activate_cell(host, &renderer, None, cell, flags)
    }

    /// Port of gtk_cell_area_activate_cell: the editor is offered through add-editable; an
    /// editor left without a container parent clears the edit state and is reported.
    pub fn activate_cell(
        &self,
        host: &CellRenderContext,
        renderer: &CellRenderer,
        event: Option<&GdkEvent>,
        cell: PixelRect,
        flags: CellRendererFlags,
    ) -> Result<bool, CellAreaError> {
        if !self.has_renderer(renderer) {
            return Err(CellAreaError::ForeignRenderer);
        }
        if !renderer.get_sensitive() {
            return Ok(false);
        }
        let path = self.get_current_path_string().unwrap_or_default();
        match renderer.snapshot().mode {
            CellRendererMode::Inert => Ok(false),
            CellRendererMode::Activatable => Ok(renderer.activate(
                host,
                &CellActivation {
                    event: event.cloned(),
                    path,
                    background_area: cell,
                    cell_area: cell,
                    flags,
                },
            )?),
            CellRendererMode::Editable => {
                let inner = self.inner_cell_area(host, cell)?;
                let Some(editor) = renderer.start_editing(
                    host,
                    &CellActivation {
                        event: event.cloned(),
                        path,
                        background_area: inner,
                        cell_area: inner,
                        flags,
                    },
                )?
                else {
                    return Ok(false);
                };
                let previous = self
                    .0
                    .state
                    .borrow_mut()
                    .edited_cell
                    .replace(renderer.clone());
                if previous.is_none_or(|previous| previous.id() != renderer.id()) {
                    self.notify(CellAreaProperty::EditedCell);
                }
                let weak = self.downgrade();
                let removed = editor.connect_remove_widget(move |_| {
                    if let Some(area) = weak.upgrade() {
                        area.finish_editor();
                    }
                });
                let path = self.get_current_path_string();
                let retired = self.0.state.borrow_mut().editing.replace(AreaEdit {
                    renderer: renderer.clone(),
                    editor: editor.clone(),
                    cell,
                    path: path.clone(),
                    removed,
                });
                if let Some(retired) = retired {
                    retired.editor.disconnect_remove_widget(retired.removed);
                }
                self.notify(CellAreaProperty::EditWidget);
                self.emit_add_editable(&CellAreaAddEditable {
                    renderer: self.get_focus_cell(),
                    editor: editor.clone(),
                    cell,
                    path,
                });
                if !editor.widget().has_container_parent() {
                    self.clear_editor();
                    return Err(CellAreaError::EditorNotAdopted);
                }
                if let Err(error) = editor.start_editing() {
                    self.stop_editing(true)?;
                    return Err(error.into());
                }
                editor.widget().grab_focus()?;
                Ok(true)
            }
        }
    }

    /// Clear the edited cell and edit widget, notifying each that was set.
    fn clear_editor(&self) {
        let renderer = self.0.state.borrow_mut().edited_cell.take();
        if renderer.is_some() {
            self.notify(CellAreaProperty::EditedCell);
        }
        let edit = self.0.state.borrow_mut().editing.take();
        if let Some(edit) = edit {
            edit.editor.disconnect_remove_widget(edit.removed);
            self.notify(CellAreaProperty::EditWidget);
        }
    }

    // Natural editor removal exposes the still-current pair during remove-editable;
    // explicit stop clears the pair before its removal event.
    fn finish_editor(&self) {
        let change = self.0.state.borrow().editing.as_ref().map(AreaEdit::change);
        if let Some(change) = change {
            self.0.remove_editable.emit(&change);
            self.clear_editor();
        }
    }

    pub fn stop_editing(&self, canceled: bool) -> Result<(), CellAreaError> {
        if self.get_edited_cell().is_none() {
            return Ok(());
        }
        let change = self.0.state.borrow().editing.as_ref().map(AreaEdit::change);
        let Some(change) = change else {
            self.clear_editor();
            return Ok(());
        };
        change.renderer.stop_editing(canceled);
        if !canceled {
            change.editor.editing_done();
        }
        self.clear_editor();
        self.0.remove_editable.emit(&change);
        Ok(())
    }

    pub fn get_edited_cell(&self) -> Option<CellRenderer> {
        self.0.state.borrow().edited_cell.clone()
    }

    pub fn get_edit_widget(&self) -> Option<CellEditable> {
        self.0
            .state
            .borrow()
            .editing
            .as_ref()
            .map(|edit| edit.editor.clone())
    }

    /// Escape cancels a focused edit; a primary press focuses (via siblings) and activates.
    pub fn event(
        &self,
        context: &CellAreaContext,
        host: &CellRenderContext,
        event: &GdkEvent,
        bounds: PixelRect,
        flags: CellRendererFlags,
    ) -> Result<bool, CellAreaError> {
        match CellAreaEvent::from(event) {
            CellAreaEvent::KeyPress { keyval }
                if keyval == KEY_ESCAPE
                    && flags.contains(CellRendererFlags::FOCUSED)
                    && self.get_edited_cell().is_some() =>
            {
                self.stop_editing(true)?;
                Ok(true)
            }
            CellAreaEvent::ButtonPress { x, y, button } if button == PRIMARY_BUTTON => {
                if x < bounds.x() || x > bounds.right() || y < bounds.y() || y > bounds.bottom() {
                    return Ok(false);
                }
                let Some(found) = self.get_cell_at_position(context, host, bounds, x, y)? else {
                    return Ok(false);
                };
                let renderer = self
                    .get_focus_from_sibling(&found.renderer)
                    .unwrap_or_else(|| found.renderer.clone());
                if self.get_edited_cell().is_some() {
                    self.stop_editing(true)?;
                    self.set_focus_cell(Some(&renderer));
                    return Ok(true);
                }
                let cell = if renderer.id() == found.renderer.id() {
                    found.cell
                } else {
                    self.get_cell_allocation(context, host, &renderer, bounds)?
                        .ok_or(CellAreaError::ForeignRenderer)?
                };
                self.set_focus_cell(Some(&renderer));
                self.activate_cell(host, &renderer, Some(event), cell, flags)
            }
            _ => Ok(false),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CellViewProperty {
    Model,
    DisplayedRow,
    Background,
    BackgroundSet,
    DrawSensitive,
    FitModel,
    Content,
}

#[derive(Clone, Debug)]
pub struct CellViewChange {
    pub properties: Vec<CellViewProperty>,
}

#[derive(Clone)]
pub enum CellViewValue {
    Bool(bool),
    String(Option<String>),
    Color(Option<GdkColor>),
    Rgba(Option<GdkRgba>),
    Model(Option<ColumnModel>),
    Area(CellArea),
    Context(CellAreaContext),
}

/// Model binding; dropping it disconnects the row-change handlers.
struct ViewModel {
    model: ColumnModel,
    handlers: Vec<(ColumnSignalKind, HandlerId)>,
}

impl Drop for ViewModel {
    fn drop(&mut self) {
        for (kind, id) in self.handlers.drain(..) {
            self.model.disconnect(kind, id);
        }
    }
}

struct ViewState {
    model: Option<ViewModel>,
    displayed: Option<ColumnIter>,
    background: GdkRgba,
    background_set: bool,
    draw_sensitive: bool,
    fit_model: bool,
}

struct ViewInner {
    widget: WidgetState,
    measuring: Cell<usize>,
    context_handler: Cell<Option<HandlerId>>,
    area: CellArea,
    context: CellAreaContext,
    state: RefCell<ViewState>,
    changed: Signal<CellViewChange>,
    render_context: RefCell<Option<Rc<CellRenderContext>>>,
    widget_error: RefCell<Option<CellAreaError>>,
}

impl Drop for ViewInner {
    fn drop(&mut self) {
        if let Some(handler) = self.context_handler.take() {
            self.context.disconnect_changed(handler);
        }
    }
}

/// While held, context size changes do not queue a resize of the view.
pub(crate) struct ViewMeasureScope<'a>(&'a Cell<usize>);

impl Drop for ViewMeasureScope<'_> {
    fn drop(&mut self) {
        self.0.set(self.0.get() - 1);
    }
}

#[derive(Clone)]
pub struct CellView(Rc<ViewInner>);

impl WidgetObject for CellView {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }
}

// Widget class callbacks cannot return cell errors; failures are kept for take_widget_error.
struct CellViewWidgetClass(Weak<ViewInner>);

impl CellViewWidgetClass {
    fn request(&self, axis: BoxOrientation, for_size: i32) -> crate::widget_layout::WidgetAxisSize {
        let unknown = crate::widget_layout::WidgetAxisSize {
            minimum: -1,
            natural: -1,
        };
        let Some(view) = self.0.upgrade().map(CellView) else {
            return unknown;
        };
        let result = (|| {
            if for_size < -1 {
                return Err(CellAreaError::InvalidValue);
            }
            let host = view.render_context()?;
            let size = view.request_axis(&host, axis, u32::try_from(for_size).ok())?;
            Ok(crate::widget_layout::WidgetAxisSize {
                minimum: i32::try_from(size.minimum).map_err(failure)?,
                natural: i32::try_from(size.natural).map_err(failure)?,
            })
        })();
        result.unwrap_or_else(|error| {
            view.0.widget_error.replace(Some(error));
            unknown
        })
    }
}

impl crate::widget::WidgetClass for CellViewWidgetClass {
    fn get_request_mode(&self, _: &WidgetState) -> crate::widget_layout::WidgetRequestMode {
        use crate::widget_layout::WidgetRequestMode;
        match self.0.upgrade().map(|view| view.area.get_request_mode()) {
            Some(CellRequestMode::HeightForWidth) => WidgetRequestMode::HeightForWidth,
            Some(CellRequestMode::WidthForHeight) => WidgetRequestMode::WidthForHeight,
            _ => WidgetRequestMode::ConstantSize,
        }
    }

    fn get_preferred_width(&self, _: &WidgetState) -> crate::widget_layout::WidgetAxisSize {
        self.request(BoxOrientation::Horizontal, -1)
    }

    fn get_preferred_height(&self, _: &WidgetState) -> crate::widget_layout::WidgetAxisSize {
        self.request(BoxOrientation::Vertical, -1)
    }

    fn get_preferred_width_for_height(
        &self,
        _: &WidgetState,
        height: i32,
    ) -> crate::widget_layout::WidgetAxisSize {
        self.request(BoxOrientation::Horizontal, height)
    }

    fn get_preferred_height_for_width(
        &self,
        _: &WidgetState,
        width: i32,
    ) -> crate::widget_layout::WidgetAxisSize {
        self.request(BoxOrientation::Vertical, width)
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: crate::geometry::GdkRectangle,
        _: i32,
    ) -> Result<(), crate::widget::WidgetClassError> {
        use crate::widget::WidgetClassError;
        let view = self
            .0
            .upgrade()
            .map(CellView)
            .ok_or(WidgetClassError::StaleOperation)?;
        widget.set_allocation(allocation)?;
        let bounds = gdk_bounds(allocation).map_err(|_| WidgetClassError::InvalidRequest)?;
        if let Err(error) = view.allocate_context(bounds) {
            view.0.widget_error.replace(Some(error));
            return Err(WidgetClassError::InvalidRequest);
        }
        Ok(())
    }

    fn draw(&self, draw: &crate::widget::WidgetDraw) -> bool {
        let Some(view) = self.0.upgrade().map(CellView) else {
            return false;
        };
        match view.draw_body(draw) {
            Ok(()) => true,
            Err(error) => {
                view.0.widget_error.replace(Some(error));
                false
            }
        }
    }
}

fn gdk_bounds(allocation: crate::geometry::GdkRectangle) -> Result<PixelRect, CellAreaError> {
    PixelRect::new(
        i64::from(allocation.x),
        i64::from(allocation.y),
        u32::try_from(allocation.width).map_err(failure)?,
        u32::try_from(allocation.height).map_err(failure)?,
    )
    .map_err(failure)
}

impl CellView {
    // Hold one scope per body when measuring several bodies sharing this context, avoiding
    // redundant sibling resize requests; the caller owns the resulting allocation.
    pub(crate) fn begin_measurement(&self) -> ViewMeasureScope<'_> {
        self.0.measuring.set(self.0.measuring.get() + 1);
        ViewMeasureScope(&self.0.measuring)
    }

    pub fn set_render_context(
        &self,
        context: Option<CellRenderContext>,
    ) -> Result<(), CellAreaError> {
        let retired = self.0.render_context.replace(context.map(Rc::new));
        drop(retired);
        self.widget().queue_resize()?;
        self.widget().queue_draw()?;
        Ok(())
    }

    /// The explicit host when one is set, otherwise the view's own style and inherited text
    /// services, as GtkCellView renders with its widget context.
    fn render_context(&self) -> Result<Rc<CellRenderContext>, CellAreaError> {
        if let Some(host) = self.0.render_context.borrow().clone() {
            return Ok(host);
        }
        CellRenderContext::for_widget(&self.widget())
            .map(Rc::new)
            .map_err(CellAreaError::Renderer)
    }

    pub fn take_widget_error(&self) -> Option<CellAreaError> {
        self.0.widget_error.borrow_mut().take()
    }

    fn draw_body(&self, draw: &crate::widget::WidgetDraw) -> Result<(), CellAreaError> {
        let host = self.render_context()?;
        let bounds = gdk_bounds(self.widget().allocation())?;
        let paint = self.render(&host, bounds)?;
        draw.context
            .paint_vector_paints(&paint.clipped_fills)
            .map_err(failure)?;
        Ok(())
    }

    /// A view over a fresh Box area and its own context.
    pub fn new() -> Result<Self, CellAreaError> {
        let area = CellAreaBox::new()?.area();
        Self::new_with_context(&area, None)
    }

    /// Without a context one is created from the area; a supplied context must belong to it.
    pub fn new_with_context<'a>(
        area: &CellArea,
        context: impl Into<Option<&'a CellAreaContext>>,
    ) -> Result<Self, CellAreaError> {
        let context = match context.into() {
            Some(context) => context.clone(),
            None => area.create_context(),
        };
        let context = &context;
        area.validate_context(context)?;
        let view = Self(Rc::new_cyclic(|weak| ViewInner {
            widget: WidgetState::with_builtin_class(
                Rc::new(CellViewWidgetClass(weak.clone())),
                "GtkCellView",
                "cellview",
            ),
            measuring: Cell::new(0),
            context_handler: Cell::new(None),
            area: area.clone(),
            context: context.clone(),
            state: RefCell::new(ViewState {
                model: None,
                displayed: None,
                background: GdkRgba::new(0.0, 0.0, 0.0, 0.0),
                background_set: false,
                draw_sensitive: false,
                fit_model: false,
            }),
            changed: Signal::new(),
            render_context: RefCell::new(None),
            widget_error: RefCell::new(None),
        }));
        let weak = Rc::downgrade(&view.0);
        view.widget().set_owned_body_capture(move || {
            weak.upgrade()
                .map(|inner| crate::widget_object::OwnedWidget::new(CellView(inner)))
        })?;
        let weak = Rc::downgrade(&view.0);
        let handler = context.connect_changed(move |_| {
            if let Some(view) = weak.upgrade() {
                if view.measuring.get() == 0 && !view.widget.is_destroyed() {
                    let _ = view.widget.queue_resize();
                }
            }
        });
        view.0.context_handler.set(Some(handler));
        Ok(view)
    }

    // The text, markup and pixbuf views pack one expanding renderer, then set its value
    // and queue a resize and redraw; they bind no model.
    pub fn new_with_text(text: &str) -> Result<Self, CellAreaError> {
        let view = Self::new()?;
        let renderer = CellRendererText::new();
        view.area().layout_pack_start(&renderer.renderer(), true)?;
        renderer.set_text(Some(text))?;
        view.queue_value_change()?;
        Ok(view)
    }

    pub fn new_with_markup(markup: &str) -> Result<Self, CellAreaError> {
        Self::new_with_markup_services(markup, None)
    }

    pub fn new_with_markup_services(
        markup: &str,
        services: Option<crate::cell_renderer::CellTextServices>,
    ) -> Result<Self, CellAreaError> {
        let view = Self::new()?;
        let renderer = CellRendererText::new();
        renderer.set_text_services(services);
        view.area().layout_pack_start(&renderer.renderer(), true)?;
        renderer.set_markup(Some(markup))?;
        view.queue_value_change()?;
        Ok(view)
    }

    pub fn new_with_pixbuf(
        pixels: Option<std::sync::Arc<crate::image::ImagePixels>>,
    ) -> Result<Self, CellAreaError> {
        let view = Self::new()?;
        let renderer = CellRendererPixbuf::new().renderer();
        view.area().layout_pack_start(&renderer, true)?;
        renderer.set_property(
            "pixbuf",
            crate::cell_renderer::CellValue::Resource(crate::cell_renderer::CellResource::Pixels(
                pixels,
            )),
        )?;
        view.queue_value_change()?;
        Ok(view)
    }

    fn queue_value_change(&self) -> Result<(), CellAreaError> {
        self.widget().queue_resize()?;
        self.widget().queue_draw()?;
        Ok(())
    }

    pub fn widget(&self) -> WidgetState {
        self.0.widget.clone()
    }

    pub fn area(&self) -> CellArea {
        self.0.area.clone()
    }

    pub fn context(&self) -> CellAreaContext {
        self.0.context.clone()
    }

    pub fn get_model(&self) -> Option<ColumnModel> {
        self.0
            .state
            .borrow()
            .model
            .as_ref()
            .map(|binding| binding.model.clone())
    }

    // Terminal destroy: a destroyed view refuses every write and keeps its last state.
    fn writable(&self) -> Result<(), CellAreaError> {
        if self.widget().is_destroyed() {
            return Err(CellAreaError::Widget(WidgetError::Destroyed));
        }
        Ok(())
    }

    /// Bind a model whose row changes reset the context; clears the displayed row. Like
    /// gtk_cell_view_set_model, it notifies no GObject property.
    pub fn set_model(&self, model: Option<&ColumnModel>) -> Result<(), CellAreaError> {
        self.writable()?;
        let mut binding = model.map(|model| ViewModel {
            model: model.clone(),
            handlers: Vec::new(),
        });
        if let Some(binding) = &mut binding {
            for kind in [
                ColumnSignalKind::RowChanged,
                ColumnSignalKind::RowDeleted,
                ColumnSignalKind::RowHasChildToggled,
                ColumnSignalKind::RowInserted,
                ColumnSignalKind::RowsReordered,
            ] {
                let weak = Rc::downgrade(&self.0);
                let id = binding.model.connect(kind, move |_| {
                    if let Some(inner) = weak.upgrade() {
                        let _ = CellView(inner).model_changed();
                    }
                });
                binding.handlers.push((kind, id));
            }
        }
        let retired = {
            let mut state = self.0.state.borrow_mut();
            state.displayed = None;
            std::mem::replace(&mut state.model, binding)
        };
        drop(retired);
        self.context().reset();
        self.notify_view(vec![
            CellViewProperty::Model,
            CellViewProperty::DisplayedRow,
        ])
    }

    fn model_changed(&self) -> Result<(), CellAreaError> {
        self.context().reset();
        self.notify_view(vec![CellViewProperty::Content])
    }

    pub fn get_displayed_row(&self) -> Result<Option<TreePath>, CellAreaError> {
        let iter = self.0.state.borrow().displayed;
        match (self.get_model(), iter) {
            (Some(model), Some(iter)) if model.iter_is_valid(&iter) => {
                Ok(Some(model.get_path(&iter)?))
            }
            _ => Ok(None),
        }
    }

    pub fn set_displayed_row(&self, path: Option<&TreePath>) -> Result<(), CellAreaError> {
        self.writable()?;
        let model = self.get_model().ok_or(CellAreaError::ModelMissing)?;
        let iter = match path {
            Some(path) => model_iter(&model, path)?,
            None => None,
        };
        self.0.state.borrow_mut().displayed = iter;
        self.notify_view(vec![CellViewProperty::DisplayedRow])
    }

    pub fn get_draw_sensitive(&self) -> bool {
        self.0.state.borrow().draw_sensitive
    }

    pub fn set_draw_sensitive(&self, value: bool) -> Result<(), CellAreaError> {
        self.writable()?;
        if self.get_draw_sensitive() == value {
            return Ok(());
        }
        self.0.state.borrow_mut().draw_sensitive = value;
        self.widget().notify_property("draw-sensitive");
        self.notify_view(vec![CellViewProperty::DrawSensitive])
    }

    pub fn get_fit_model(&self) -> bool {
        self.0.state.borrow().fit_model
    }

    pub fn set_fit_model(&self, value: bool) -> Result<(), CellAreaError> {
        self.writable()?;
        if self.get_fit_model() == value {
            return Ok(());
        }
        self.0.state.borrow_mut().fit_model = value;
        self.widget().notify_property("fit-model");
        self.context().reset();
        self.notify_view(vec![CellViewProperty::FitModel])
    }

    pub fn set_background_color(&self, color: Option<GdkColor>) -> Result<(), CellAreaError> {
        self.set_background(
            &[],
            color.map(|color| {
                let scale = f64::from(u16::MAX);
                GdkRgba::new(
                    f64::from(color.red) / scale,
                    f64::from(color.green) / scale,
                    f64::from(color.blue) / scale,
                    1.0,
                )
            }),
        )
    }

    pub fn set_background_rgba(&self, color: Option<GdkRgba>) -> Result<(), CellAreaError> {
        self.set_background(&[], color)
    }

    // The setters notify only a changed background-set; property writes first notify their
    // names (given newest first, as GObject's freeze thaws them).
    fn set_background(
        &self,
        written: &[&'static str],
        color: Option<GdkRgba>,
    ) -> Result<(), CellAreaError> {
        self.writable()?;
        let changed = {
            let mut state = self.0.state.borrow_mut();
            let changed = state.background_set != color.is_some();
            state.background_set = color.is_some();
            if let Some(color) = color {
                state.background = color;
            }
            changed
        };
        let widget = self.widget();
        for name in written {
            widget.notify_property(name);
        }
        if changed {
            widget.notify_property("background-set");
        }
        self.notify_view(vec![
            CellViewProperty::Background,
            CellViewProperty::BackgroundSet,
        ])
    }

    /// Apply one row's attributes; draw-sensitive then forces every renderer sensitive.
    fn apply_row(&self, model: &ColumnModel, iter: &ColumnIter) -> Result<(), CellAreaError> {
        self.area().apply_attributes(model, iter, false, false)?;
        if self.get_draw_sensitive() {
            for renderer in self.area().layout().get_cells() {
                renderer.set_sensitive(true)?;
            }
        }
        Ok(())
    }

    fn host(&self, source: &CellRenderContext) -> CellRenderContext {
        let mut host = source.clone();
        host.widget = self.widget();
        host
    }

    /// The displayed row when it is still valid in the bound model.
    fn displayed_iter(&self, model: &ColumnModel) -> Option<ColumnIter> {
        self.0
            .state
            .borrow()
            .displayed
            .filter(|iter| model.iter_is_valid(iter))
    }

    pub fn preferred_width(
        &self,
        host: &CellRenderContext,
    ) -> Result<CellRequisition, CellAreaError> {
        self.request_axis(host, BoxOrientation::Horizontal, None)
    }

    pub fn preferred_height(
        &self,
        host: &CellRenderContext,
    ) -> Result<CellRequisition, CellAreaError> {
        self.request_axis(host, BoxOrientation::Vertical, None)
    }

    pub fn preferred_width_for_height(
        &self,
        host: &CellRenderContext,
        height: u32,
    ) -> Result<CellRequisition, CellAreaError> {
        self.request_axis(host, BoxOrientation::Horizontal, Some(height))
    }

    pub fn preferred_height_for_width(
        &self,
        host: &CellRenderContext,
        width: u32,
    ) -> Result<CellRequisition, CellAreaError> {
        self.request_axis(host, BoxOrientation::Vertical, Some(width))
    }

    /// Measure the displayed row, or with fit-model every model row in depth-first order;
    /// unconstrained fit-model requests report the accumulated context request.
    fn request_axis(
        &self,
        host: &CellRenderContext,
        axis: BoxOrientation,
        for_size: Option<u32>,
    ) -> Result<CellRequisition, CellAreaError> {
        let _measuring = self.begin_measurement();
        self.widget().ensure_computed_style().map_err(failure)?;
        let host = self.host(host);
        let area = self.area();
        let context = self.context();
        let measure = || match (axis, for_size) {
            (BoxOrientation::Horizontal, None) => area.get_preferred_width(&context, &host),
            (BoxOrientation::Vertical, None) => area.get_preferred_height(&context, &host),
            (BoxOrientation::Horizontal, Some(height)) => {
                area.get_preferred_width_for_height(&context, &host, height)
            }
            (BoxOrientation::Vertical, Some(width)) => {
                area.get_preferred_height_for_width(&context, &host, width)
            }
        };
        let model = self.get_model();
        if !self.get_fit_model() {
            if let Some(model) = &model {
                if let Some(iter) = self.displayed_iter(model) {
                    self.apply_row(model, &iter)?;
                }
            }
            return measure();
        }
        let mut request = CellRequisition::default();
        if let Some(model) = &model {
            let mut stack = Vec::new();
            let mut first = ColumnIter::invalid();
            if model.get_iter_first(&mut first)? {
                stack.push(first);
            }
            while let Some(iter) = stack.pop() {
                self.apply_row(model, &iter)?;
                let next = measure()?;
                request.minimum = request.minimum.max(next.minimum);
                request.natural = request.natural.max(next.natural);
                let mut sibling = iter;
                if model.iter_next(&mut sibling)? {
                    stack.push(sibling);
                }
                let mut child = ColumnIter::invalid();
                if model.iter_children(&mut child, Some(&iter))? {
                    stack.push(child);
                }
            }
        }
        if for_size.is_none() {
            let (minimum, natural) = match axis {
                BoxOrientation::Horizontal => context.get_preferred_width(),
                BoxOrientation::Vertical => context.get_preferred_height(),
            };
            request = checked_request(minimum.max(0) as u64, natural.max(0) as u64)?;
        }
        Ok(request)
    }

    /// Preferred width, then preferred height for the minimum width.
    pub fn measure(
        &self,
        host: &CellRenderContext,
    ) -> Result<(CellRequisition, CellRequisition), CellAreaError> {
        let width = self.preferred_width(host)?;
        let height = self.preferred_height_for_width(host, width.minimum)?;
        Ok((width, height))
    }

    /// Widget minimum width, then minimum height for it, with the row temporarily displayed
    /// and host installed; the Widget request path applies visibility, margins and its cache.
    pub fn get_size_of_row(
        &self,
        host: &CellRenderContext,
        path: &TreePath,
    ) -> Result<(u32, u32), CellAreaError> {
        let displayed = match self.get_model() {
            Some(model) => model_iter(&model, path)?,
            None => None,
        };
        let previous = std::mem::replace(&mut self.0.state.borrow_mut().displayed, displayed);
        let previous_host = self.0.render_context.replace(Some(Rc::new(host.clone())));
        let previous_error = self.0.widget_error.take();
        let widget = self.widget();
        let measured = widget.get_preferred_width().and_then(|width| {
            let height = widget.get_preferred_height_for_width(width.minimum)?;
            Ok((width.minimum, height.minimum))
        });
        let class_error = self.0.widget_error.replace(previous_error);
        drop(self.0.render_context.replace(previous_host));
        self.0.state.borrow_mut().displayed = previous;
        if let Some(error) = class_error {
            return Err(error);
        }
        let (width, height) = measured.map_err(failure)?;
        Ok((
            u32::try_from(width).map_err(failure)?,
            u32::try_from(height).map_err(failure)?,
        ))
    }

    /// Allocate the context: fit-model always, otherwise only a changed main-axis extent.
    pub fn allocate_context(&self, bounds: PixelRect) -> Result<(), CellAreaError> {
        let width = i32::try_from(bounds.width()).map_err(failure)?;
        let height = i32::try_from(bounds.height()).map_err(failure)?;
        let context = self.context();
        let allocated = context.get_allocation();
        if self.get_fit_model() {
            context.allocate(width, height);
        } else {
            match self.area().orientation() {
                BoxOrientation::Horizontal if allocated.0 != width => context.allocate(width, -1),
                BoxOrientation::Vertical if allocated.1 != height => context.allocate(-1, height),
                _ => {}
            }
        }
        Ok(())
    }

    /// Paint the optional background, then the displayed row through the area.
    pub fn render(
        &self,
        source: &CellRenderContext,
        bounds: PixelRect,
    ) -> Result<CellPaint, CellAreaError> {
        let host = self.host(source);
        let (background_set, background) = {
            let state = self.0.state.borrow();
            (state.background_set, state.background)
        };
        let mut paint = CellPaint::default();
        if background_set && !bounds.is_empty() {
            let color = background.to_profiled(RgbProfile::Srgb).map_err(failure)?;
            let clip = VectorClipRect::from_rect(bounds).map_err(failure)?;
            paint.clipped_fills.push(
                view_background(bounds, color, &host)?
                    .with_clip(clip)
                    .into(),
            );
        }
        if let Some(model) = self.get_model() {
            let Some(iter) = self.displayed_iter(&model) else {
                return Ok(paint);
            };
            self.apply_row(&model, &iter)?;
        }
        let flags = if source
            .state
            .contains(crate::widget_path::WidgetPathState::PRELIGHT)
        {
            CellRendererFlags::PRELIT
        } else {
            CellRendererFlags::default()
        };
        self.allocate_context(bounds)?;
        let next = self
            .area()
            .render(&self.context(), &host, bounds, bounds, flags, false)?;
        paint.clipped_fills.extend(next.clipped_fills);
        Ok(paint)
    }

    pub fn get_property(&self, name: &str) -> Result<CellViewValue, CellAreaError> {
        let state = self.0.state.borrow();
        let channel = |value: f64| (value * f64::from(u16::MAX)) as u16;
        Ok(match name {
            "background-rgba" => CellViewValue::Rgba(Some(state.background)),
            "background-gdk" => CellViewValue::Color(Some(GdkColor {
                pixel: 0,
                red: channel(state.background.red),
                green: channel(state.background.green),
                blue: channel(state.background.blue),
            })),
            "background-set" => CellViewValue::Bool(state.background_set),
            "draw-sensitive" => CellViewValue::Bool(state.draw_sensitive),
            "fit-model" => CellViewValue::Bool(state.fit_model),
            "model" => {
                CellViewValue::Model(state.model.as_ref().map(|binding| binding.model.clone()))
            }
            "cell-area" => CellViewValue::Area(self.area()),
            "cell-area-context" => CellViewValue::Context(self.context()),
            _ => return Err(CellAreaError::InvalidValue),
        })
    }

    pub fn set_property(&self, name: &str, value: CellViewValue) -> Result<(), CellAreaError> {
        match (name, value) {
            ("background", CellViewValue::String(value)) => self.set_background(
                &["background-gdk", "background-rgba"],
                value
                    .as_deref()
                    .map(GdkRgba::parse)
                    .transpose()
                    .map_err(failure)?,
            ),
            ("background-rgba", CellViewValue::Rgba(value)) => {
                self.set_background(&["background-rgba"], value)
            }
            ("background-gdk", CellViewValue::Color(value)) => self.set_background(
                &["background-gdk"],
                value.map(|color| {
                    let scale = f64::from(u16::MAX);
                    GdkRgba::new(
                        f64::from(color.red) / scale,
                        f64::from(color.green) / scale,
                        f64::from(color.blue) / scale,
                        1.0,
                    )
                }),
            ),
            // No explicit notify: GObject notifies background-set on every write.
            ("background-set", CellViewValue::Bool(value)) => {
                self.writable()?;
                let changed = self.0.state.borrow().background_set != value;
                self.0.state.borrow_mut().background_set = value;
                self.widget().notify_property("background-set");
                if !changed {
                    return Ok(());
                }
                self.notify_view(vec![CellViewProperty::BackgroundSet])
            }
            ("draw-sensitive", CellViewValue::Bool(value)) => self.set_draw_sensitive(value),
            ("fit-model", CellViewValue::Bool(value)) => self.set_fit_model(value),
            ("model", CellViewValue::Model(value)) => self.set_model(value.as_ref()),
            ("cell-area" | "cell-area-context", _) => Err(CellAreaError::Unsupported(
                "construct-only cell view area/context",
            )),
            _ => Err(CellAreaError::InvalidValue),
        }
    }

    /// Queue resize and redraw, emit changed, then report a failed queue.
    fn notify_view(&self, properties: Vec<CellViewProperty>) -> Result<(), CellAreaError> {
        let widget = self.widget();
        let queued = widget.queue_resize().and_then(|()| widget.queue_draw());
        self.0.changed.emit(&CellViewChange { properties });
        Ok(queued?)
    }

    pub fn connect_changed(&self, callback: impl Fn(&CellViewChange) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, id: HandlerId) -> bool {
        self.0.changed.disconnect(id)
    }
}

fn model_iter(model: &ColumnModel, path: &TreePath) -> Result<Option<ColumnIter>, CellAreaError> {
    let mut iter = ColumnIter::invalid();
    Ok(model.get_iter(&mut iter, path)?.then_some(iter))
}

fn view_background(
    bounds: PixelRect,
    color: ProfiledColor,
    host: &CellRenderContext,
) -> Result<VectorFill, CellAreaError> {
    let corners = [
        (bounds.x(), bounds.y()),
        (bounds.right(), bounds.y()),
        (bounds.right(), bounds.bottom()),
        (bounds.x(), bounds.bottom()),
    ];
    let mut path = PathBuilder::new();
    for (index, (x, y)) in corners.into_iter().enumerate() {
        let point = PathPoint::new(x as f64, y as f64).map_err(failure)?;
        let command = if index == 0 {
            PathCommand::Move(point)
        } else {
            PathCommand::Line(point)
        };
        path.push(command).map_err(failure)?;
    }
    path.push(PathCommand::Close).map_err(failure)?;
    let path = path.snapshot().flatten(host.flatten).map_err(failure)?;
    Ok(VectorFill {
        path: Arc::new(path),
        color,
        rule: PathFillRule::NonZero,
    })
}
