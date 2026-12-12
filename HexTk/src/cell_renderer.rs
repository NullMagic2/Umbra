//! Module: hex_toolkit::cell_renderer
//! Purpose: Own reusable cell classes, contextual measurement, clipped paint and editing.
//! Created: 2026-10-25
//! Architecture: CellRenderer is deliberately not a Widget. Explicit host/font/style
//! contexts feed one ordered solid/gradient paint stream; Entry owns text editing and shared paint
//! primitives render check/radio cells. TreeView hosting, native themes and Pango are separate.
//! Behavioral contracts follow GTK 3.24 cell renderer sources (GTK contributors,
//! LGPL-2.0-or-later); class dispatch and ownership are independently implemented.

use crate::color::{GdkRgba, ProfiledColor, RgbProfile};
use crate::column_store::{ColumnIter, ColumnModel, ColumnValue};
use crate::entry::Entry;
use crate::font::Font;
use crate::gdk_values::GdkColor;
use crate::geometry::PixelRect;
use crate::identity::OwnerId;
use crate::signal::{HandlerId, Signal};
use crate::text_attributes::FONT_DESCRIPTION_PROPERTIES as CELL_TEXT_FONT_FIELDS;
use crate::text_attributes::{
    TextAttributeFontProvider, TextAttributeKey, TextAttributeWrap, TextAttributesValues,
    TextDecorationMetrics, TextFontDescription, TextFontDescriptionValue, TextJustification,
    TextTagStyle, TextTagValue, TextUnderline,
};
use crate::text_bidi::{TextBidiDirection, layout_base_direction};
use crate::text_boundaries::{TextCursorMap, TextLineBreak, TextLineBreakMap};
use crate::text_layout::{
    ShapedTextLayout, ShapedTextLayoutOptions, TextEllipsisOptions, TextEllipsizeMode, TextLayout,
    TextLayoutOptions, TextLineAlignment, TextWrapMode,
};
use crate::text_run::{
    HEX_BOX_DIGIT_BOTTOM_PADS, HEX_BOX_DIGIT_LEFT_PADS, HEX_BOX_DIGITS, HEX_BOX_FRAME_INSET_PADS,
    HEX_BOX_FRAME_LEFT_PADS, HEX_BOX_FRAME_TOP_PADS, HEX_BOX_HINT_EPSILON, HEX_BOX_LOGICAL_PADS,
    HEX_BOX_MINI_SIZE_DIVISOR, HEX_BOX_MONOSPACE_FAMILY, HEX_BOX_PAD_DIVISOR, HEX_BOX_ROWS,
    HEX_BOX_SINGLE_ROW_MINI_SIZE, TextShapeDirection,
};
use crate::vector_path::{FlattenOptions, PathBuilder, PathCommand, PathFillRule, PathPoint};
use crate::vector_render::{VectorClipRect, VectorClippedPaintFill, VectorFill, VectorPaintFill};
use crate::widget::WidgetState;
use crate::widget_layout::WidgetLayoutDirection;
use crate::widget_paint::{
    WidgetIndicatorKind, WidgetIndicatorMetrics, WidgetPaintSnapshot, WidgetPaintStyle,
};
use crate::widget_path::WidgetPathState;
use std::cell::{Cell, RefCell};
use std::fmt;
use std::ops::Range;
use std::rc::{Rc, Weak};
use std::sync::Arc;

const DEFAULT_CELL_ALIGNMENT: f32 = 0.5;
const DEFAULT_CELL_PADDING: u16 = 2;
const DEFAULT_CELL_EDIT_WIDTH: i32 = 5;
const DEFAULT_CELL_INDICATOR_SIZE: u32 = 16;
const CELL_STYLE_CLASS: &str = "cell";
const ELLIPSIS_MINIMUM_CHARACTERS: i32 = 3;
const CELL_APPROXIMATE_WIDTH_SAMPLE: &str = "The quick brown fox jumps over the lazy dog.";
const POINTS_PER_INCH: f64 = 72.0;
const DEFAULT_LOGICAL_DPI: f64 = 96.0;
const CELL_PLACEHOLDER_COLOR_NAME: &str = "placeholder_text_color";
const DEFAULT_CELL_PLACEHOLDER_CHANNEL: f64 = 0.5;
const CELL_PARAGRAPH_SEPARATORS: [char; 4] = ['\r', '\n', '\u{2028}', '\u{2029}'];
const CELL_ELLIPSIS: &str = "\u{2026}";
// Pango's default tab stops are eight space widths apart.
const CELL_TAB_SPACES: f64 = 8.0;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CellRendererId(OwnerId);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CellRendererMode {
    #[default]
    Inert,
    Activatable,
    Editable,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CellRequestMode {
    #[default]
    HeightForWidth,
    WidthForHeight,
    ConstantSize,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CellRendererFlags(u32);

impl CellRendererFlags {
    pub const SELECTED: Self = Self(1 << 0);
    pub const PRELIT: Self = Self(1 << 1);
    pub const INSENSITIVE: Self = Self(1 << 2);
    pub const SORTED: Self = Self(1 << 3);
    pub const FOCUSED: Self = Self(1 << 4);
    pub const EXPANDABLE: Self = Self(1 << 5);
    pub const EXPANDED: Self = Self(1 << 6);

    pub fn from_bits(bits: u32) -> Result<Self, CellRendererError> {
        if bits & !Self::all().0 != 0 {
            return Err(CellRendererError::InvalidValue);
        }
        Ok(Self(bits))
    }

    pub const fn all() -> Self {
        Self(
            Self::SELECTED.0
                | Self::PRELIT.0
                | Self::INSENSITIVE.0
                | Self::SORTED.0
                | Self::FOCUSED.0
                | Self::EXPANDABLE.0
                | Self::EXPANDED.0,
        )
    }

    pub const fn bits(self) -> u32 {
        self.0
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

#[derive(Clone)]
pub enum CellResource {
    Model(Option<ColumnModel>),
    Adjustment(Option<crate::adjustment::Adjustment>),
    Pixels(Option<Arc<crate::image::ImagePixels>>),
    Gicon(Option<Arc<crate::image::ImageGicon>>),
    Surface(Option<Arc<crate::surface::CpuSurface>>),
}

impl fmt::Debug for CellResource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Model(_) => "CellResource::Model",
            Self::Adjustment(_) => "CellResource::Adjustment",
            Self::Pixels(_) => "CellResource::Pixels",
            Self::Gicon(_) => "CellResource::Gicon",
            Self::Surface(_) => "CellResource::Surface",
        })
    }
}

fn cell_option_same<T>(a: &Option<T>, b: &Option<T>, same: impl FnOnce(&T, &T) -> bool) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => same(a, b),
        _ => false,
    }
}

impl PartialEq for CellResource {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Model(a), Self::Model(b)) => cell_option_same(a, b, ColumnModel::same_model),
            (Self::Adjustment(a), Self::Adjustment(b)) => {
                cell_option_same(a, b, crate::adjustment::Adjustment::same_owner)
            }
            (Self::Pixels(a), Self::Pixels(b)) => cell_option_same(a, b, Arc::ptr_eq),
            (Self::Gicon(a), Self::Gicon(b)) => cell_option_same(a, b, |a, b| a == b),
            (Self::Surface(a), Self::Surface(b)) => cell_option_same(a, b, Arc::ptr_eq),
            _ => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum CellValue {
    Resource(CellResource),
    TextStyle(TextTagValue),
    TextRuns(Option<Rc<Vec<crate::text_markup::TextMarkupRun>>>),
    FontDescription(Option<TextFontDescriptionValue>),
    Bool(bool),
    I32(i32),
    U32(u32),
    F32(f32),
    F64(f64),
    String(Option<String>),
    Rgba(Option<GdkRgba>),
    Color(Option<GdkColor>),
    Mode(CellRendererMode),
}

/// Base renderer properties; revision increases on every committed property change so hosts
/// can invalidate cached geometry.
#[derive(Clone, Debug, PartialEq)]
pub struct CellRendererSnapshot {
    pub id: CellRendererId,
    pub revision: u64,
    pub xalign: f32,
    pub yalign: f32,
    pub xpad: u16,
    pub ypad: u16,
    pub width: i32,
    pub height: i32,
    pub visible: bool,
    pub sensitive: bool,
    pub mode: CellRendererMode,
    pub is_expander: bool,
    pub is_expanded: bool,
    pub editing: bool,
    pub background: GdkRgba,
    pub background_set: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CellRequisition {
    pub minimum: u32,
    pub natural: u32,
}

impl CellRequisition {
    pub const fn fixed(value: u32) -> Self {
        Self {
            minimum: value,
            natural: value,
        }
    }

    fn validate(self) -> Result<Self, CellRendererError> {
        if self.minimum > self.natural || self.natural > i32::MAX as u32 {
            return Err(CellRendererError::InvalidMetrics);
        }
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CellDimensions {
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CellPreferredSize {
    pub minimum: CellDimensions,
    pub natural: CellDimensions,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CellSize {
    pub x_offset: i32,
    pub y_offset: i32,
    pub width: u32,
    pub height: u32,
}

/// Host state is captured explicitly; the renderer never opens a window or picks a font.
/// Pixel coordinates are logical; inputs stay authoritative until the next measure or paint.
#[derive(Clone)]
pub struct CellRenderContext {
    pub widget: WidgetState,
    pub state: WidgetPathState,
    pub has_focus: bool,
    pub direction: WidgetLayoutDirection,
    pub font: Arc<Font>,
    pub style: WidgetPaintStyle,
    pub flatten: FlattenOptions,
    pub indicator: WidgetIndicatorMetrics,
}

impl CellRenderContext {
    /// The widget's own host: CSS font and state palettes with its inherited font map and text
    /// services, as GTK cells draw with the owner's style; missing services are errors.
    pub fn for_widget(widget: &WidgetState) -> Result<Self, CellRendererError> {
        let missing = |what: &str| CellRendererError::Unsupported(format!("missing {what}"));
        let services = widget
            .effective_label_render_services()
            .map_err(debug_source)?
            .ok_or_else(|| missing("label render services"))?;
        let map = widget
            .effective_font_map()
            .map_err(debug_source)?
            .ok_or_else(|| missing("font map"))?;
        let state = WidgetPathState::from_bits(widget.get_state_flags().bits()).map_err(source)?;
        let style = widget.get_style_context().map_err(debug_source)?;
        let (description, capture) = style.font_and_capture(state, true).map_err(debug_source)?;
        let description = description.ok_or_else(|| missing("font description"))?;
        let size = f64::from(description.size) / f64::from(crate::text_attributes::TEXT_FONT_SCALE);
        let font = map.resolve(&description).map_err(debug_source)?.font();
        let palette = |flags: WidgetPathState| {
            let computed = capture
                .computed_for_state_classes(flags, &[], &[])
                .map_err(debug_source)?;
            Ok::<_, CellRendererError>(crate::widget_paint::WidgetPaintPalette {
                background: computed.background,
                border: computed.border,
                text: computed.color,
            })
        };
        let insensitive = WidgetPathState::INSENSITIVE;
        let selected = WidgetPathState::SELECTED;
        Ok(Self {
            widget: widget.clone(),
            state,
            has_focus: widget.has_focus(),
            direction: widget.direction(),
            font,
            style: WidgetPaintStyle {
                normal: palette(state)?,
                disabled: palette(state.union(insensitive))?,
                active: palette(state.union(selected))?,
                active_disabled: palette(state.union(selected).union(insensitive))?,
                border_width: 0,
                padding: Default::default(),
                font_size: size,
                horizontal: crate::widget_paint::WidgetPaintAlignment::Start,
                vertical: crate::widget_paint::WidgetPaintAlignment::Start,
                missing_glyphs: services.missing_glyphs,
                kerning: crate::text_run::TextKerningPolicy::Disabled,
            },
            flatten: services.flatten,
            indicator: Default::default(),
        })
    }
}

/// Ordered worker-safe solids and gradients share one clipped job stream feeding Widget drawing
/// and drag snapshots; appending a CellPaint keeps its paint order and explicit empty clips.
#[derive(Clone, Debug, Default)]
pub struct CellPaint {
    pub clipped_fills: Vec<VectorClippedPaintFill>,
}

impl CellPaint {
    pub fn from_fills(fills: Vec<VectorFill>) -> Self {
        Self {
            clipped_fills: fills
                .into_iter()
                .map(|fill| fill.unclipped().into())
                .collect(),
        }
    }

    pub fn from_paints(fills: Vec<VectorPaintFill>) -> Self {
        Self {
            clipped_fills: fills.into_iter().map(VectorPaintFill::unclipped).collect(),
        }
    }

    fn clipped(mut self, clip: VectorClipRect) -> Self {
        for fill in &mut self.clipped_fills {
            fill.clip = Some(
                fill.clip
                    .map_or(clip, |previous| previous.intersection(clip)),
            );
        }
        self
    }
}

#[derive(Debug)]
pub enum CellRendererError {
    InvalidValue,
    InvalidMetrics,
    UnknownProperty(String),
    ReadOnlyProperty(String),
    Unsupported(String),
    Source(String),
    Keymap(Rc<crate::gdk_keymap::GdkKeymapError>),
}

impl fmt::Display for CellRendererError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cell renderer operation failed: {self:?}")
    }
}

impl std::error::Error for CellRendererError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Keymap(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

fn source(error: impl fmt::Display) -> CellRendererError {
    CellRendererError::Source(error.to_string())
}

fn debug_source(error: impl fmt::Debug) -> CellRendererError {
    CellRendererError::Source(format!("{error:?}"))
}

fn combo_error(error: crate::combo_box::ColumnComboError) -> CellRendererError {
    CellRendererError::Source(format!("{error:?}"))
}

/// Property notification batch: names are deduplicated, most recent first.
#[derive(Clone)]
pub struct CellPropertyChange {
    pub renderer: CellRenderer,
    pub properties: Vec<&'static str>,
}

/// The event that triggered activation or editing, when there is one, reaches the class hook
/// unchanged, as GTK passes its GdkEvent through.
#[derive(Clone)]
pub struct CellActivation {
    pub event: Option<crate::gdk_event::GdkEvent>,
    pub path: String,
    pub background_area: PixelRect,
    pub cell_area: PixelRect,
    pub flags: CellRendererFlags,
}

#[derive(Clone)]
pub struct CellEditingStarted {
    pub editor: CellEditable,
    pub path: String,
}

/// Typed vfunc table. Contextual requests default to legacy size; fixed dimensions override class
/// requests. Hooks run without renderer borrows and may mutate it reentrantly.
pub trait CellRendererClass {
    fn get_request_mode(&self, _renderer: &CellRenderer) -> CellRequestMode {
        CellRequestMode::HeightForWidth
    }

    fn get_size(
        &self,
        _renderer: &CellRenderer,
        _context: &CellRenderContext,
    ) -> Result<CellDimensions, CellRendererError> {
        Ok(CellDimensions::default())
    }

    fn get_preferred_width(
        &self,
        renderer: &CellRenderer,
        context: &CellRenderContext,
    ) -> Result<CellRequisition, CellRendererError> {
        Ok(CellRequisition::fixed(
            self.get_size(renderer, context)?.width,
        ))
    }

    fn get_preferred_height(
        &self,
        renderer: &CellRenderer,
        context: &CellRenderContext,
    ) -> Result<CellRequisition, CellRendererError> {
        Ok(CellRequisition::fixed(
            self.get_size(renderer, context)?.height,
        ))
    }

    fn get_preferred_height_for_width(
        &self,
        renderer: &CellRenderer,
        context: &CellRenderContext,
        _width: u32,
    ) -> Result<CellRequisition, CellRendererError> {
        self.get_preferred_height(renderer, context)
    }

    fn get_preferred_width_for_height(
        &self,
        renderer: &CellRenderer,
        context: &CellRenderContext,
        _height: u32,
    ) -> Result<CellRequisition, CellRendererError> {
        self.get_preferred_width(renderer, context)
    }

    fn get_aligned_area(
        &self,
        renderer: &CellRenderer,
        context: &CellRenderContext,
        _flags: CellRendererFlags,
        area: PixelRect,
    ) -> Result<PixelRect, CellRendererError> {
        renderer.default_aligned_area(context, area)
    }

    fn render(
        &self,
        renderer: &CellRenderer,
        context: &CellRenderContext,
        activation: &CellActivation,
    ) -> Result<CellPaint, CellRendererError>;

    fn activate(
        &self,
        _renderer: &CellRenderer,
        _context: &CellRenderContext,
        _activation: &CellActivation,
    ) -> Result<bool, CellRendererError> {
        Ok(false)
    }

    fn start_editing(
        &self,
        _renderer: &CellRenderer,
        _context: &CellRenderContext,
        _activation: &CellActivation,
    ) -> Result<Option<CellEditable>, CellRendererError> {
        Ok(None)
    }

    fn editing_started(&self, _renderer: &CellRenderer, _event: &CellEditingStarted) {}

    fn editing_canceled(&self, _renderer: &CellRenderer) {}

    fn edited(&self, _renderer: &CellRenderer, _event: CellEdited) {}

    // Property dispatch freezes the setter's notification requests, then appends the canonical
    // automatic name; None keeps explicit changed-only policy.
    fn automatic_property_notify(&self, _name: &str) -> Option<&'static str> {
        None
    }

    fn get_property(&self, _name: &str) -> Result<Option<CellValue>, CellRendererError> {
        Ok(None)
    }

    fn set_property(
        &self,
        _renderer: &CellRenderer,
        _name: &str,
        _value: CellValue,
    ) -> Result<Option<Vec<&'static str>>, CellRendererError> {
        Ok(None)
    }
}

#[derive(Default)]
struct CellNotificationQueue {
    depth: usize,
    properties: Vec<&'static str>,
}

/// Defers property notifications until the outermost freeze finishes or drops, like
/// g_object_freeze_notify; queued names are emitted once in one CellPropertyChange.
pub(crate) struct CellNotificationFreeze {
    renderer: CellRenderer,
    active: bool,
}

impl CellNotificationFreeze {
    pub(crate) fn finish(&mut self) {
        if !std::mem::replace(&mut self.active, false) {
            return;
        }
        let properties = {
            let mut queue = self.renderer.inner.notifications.borrow_mut();
            queue.depth -= 1;
            if queue.depth != 0 {
                return;
            }
            std::mem::take(&mut queue.properties)
        };
        self.renderer.emit_changed(properties);
    }
}

impl Drop for CellNotificationFreeze {
    fn drop(&mut self) {
        self.finish();
    }
}

struct RendererClassTypeInner {
    implementation: Rc<dyn CellRendererClass>,
    accessible: RefCell<crate::accessibility::CellAccessibleType>,
}

#[derive(Clone)]
pub struct CellRendererClassType(Rc<RendererClassTypeInner>);

impl CellRendererClassType {
    pub fn new(implementation: Rc<dyn CellRendererClass>) -> Self {
        Self(Rc::new(RendererClassTypeInner {
            implementation,
            accessible: RefCell::new(crate::accessibility::CellAccessibleType::renderer()),
        }))
    }

    pub fn same_class(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    pub fn accessible_type(&self) -> crate::accessibility::CellAccessibleType {
        self.0.accessible.borrow().clone()
    }

    pub fn set_accessible_type(&self, accessible: &crate::accessibility::CellAccessibleType) {
        let retired = self.0.accessible.replace(accessible.clone());
        drop(retired);
    }
}

// editor holds the active editing widget until stop_editing; session names the most recently
// started editor so completion callbacks from an older editor are ignored.
struct RendererInner {
    state: RefCell<CellRendererSnapshot>,
    class: Rc<dyn CellRendererClass>,
    class_type: CellRendererClassType,
    changed: Signal<CellPropertyChange>,
    notify: crate::signal::NotifySignal,
    notifications: RefCell<CellNotificationQueue>,
    editing_started: Signal<CellEditingStarted>,
    editing_canceled: Signal<()>,
    editor: RefCell<Option<CellEditable>>,
    session: RefCell<Weak<EditableInner>>,
}

#[derive(Clone)]
pub struct CellRenderer {
    inner: Rc<RendererInner>,
}

impl CellRenderer {
    pub fn new(class: Rc<dyn CellRendererClass>) -> Self {
        Self::new_for_class(&CellRendererClassType::new(class))
    }

    pub fn new_for_class(class_type: &CellRendererClassType) -> Self {
        Self {
            inner: Rc::new(RendererInner {
                state: RefCell::new(CellRendererSnapshot {
                    id: CellRendererId(OwnerId::new()),
                    revision: 0,
                    xalign: DEFAULT_CELL_ALIGNMENT,
                    yalign: DEFAULT_CELL_ALIGNMENT,
                    xpad: 0,
                    ypad: 0,
                    width: -1,
                    height: -1,
                    visible: true,
                    sensitive: true,
                    mode: CellRendererMode::Inert,
                    is_expander: false,
                    is_expanded: false,
                    editing: false,
                    background: GdkRgba::new(0.0, 0.0, 0.0, 0.0),
                    background_set: false,
                }),
                class: class_type.0.implementation.clone(),
                class_type: class_type.clone(),
                changed: Signal::new(),
                notify: crate::signal::NotifySignal::new(),
                notifications: RefCell::new(CellNotificationQueue::default()),
                editing_started: Signal::new(),
                editing_canceled: Signal::new(),
                editor: RefCell::new(None),
                session: RefCell::new(Weak::new()),
            }),
        }
    }

    pub fn class_type(&self) -> CellRendererClassType {
        self.inner.class_type.clone()
    }

    pub fn id(&self) -> CellRendererId {
        self.inner.state.borrow().id
    }

    pub fn snapshot(&self) -> CellRendererSnapshot {
        self.inner.state.borrow().clone()
    }

    pub fn connect_changed(&self, callback: impl Fn(&CellPropertyChange) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, id: HandlerId) -> bool {
        self.inner.changed.disconnect(id)
    }

    /// GObject "notify" (optionally "notify::detail"): one emission per committed property,
    /// before the typed changed signal; a notification freeze delivers newest first on thaw.
    pub fn connect_notify(
        &self,
        detail: Option<&str>,
        callback: impl Fn(&crate::signal::PropertyNotify) + 'static,
    ) -> HandlerId {
        self.inner.notify.connect(detail, callback)
    }

    pub fn disconnect_notify(&self, id: HandlerId) -> bool {
        self.inner.notify.disconnect(id)
    }

    pub fn connect_editing_started(
        &self,
        callback: impl Fn(&CellEditingStarted) + 'static,
    ) -> HandlerId {
        self.inner.editing_started.connect(callback)
    }

    pub fn disconnect_editing_started(&self, id: HandlerId) -> bool {
        self.inner.editing_started.disconnect(id)
    }

    pub fn connect_editing_canceled(&self, callback: impl Fn(&()) + 'static) -> HandlerId {
        self.inner.editing_canceled.connect(callback)
    }

    pub fn disconnect_editing_canceled(&self, id: HandlerId) -> bool {
        self.inner.editing_canceled.disconnect(id)
    }

    // Edits a copy of the base state; the returned names are committed and notified in one
    // freeze, newest first, as GTK's setters freeze around their notifies.
    fn mutate(
        &self,
        edit: impl FnOnce(&mut CellRendererSnapshot) -> Result<Vec<&'static str>, CellRendererError>,
    ) -> Result<(), CellRendererError> {
        let properties = {
            let mut state = self.inner.state.borrow_mut();
            let mut next = state.clone();
            let properties = edit(&mut next)?;
            if properties.is_empty() {
                return Ok(());
            }
            *state = next;
            properties
        };
        let _frozen = self.freeze_notifications();
        self.notify(properties);
        Ok(())
    }

    pub(crate) fn freeze_notifications(&self) -> CellNotificationFreeze {
        self.inner.notifications.borrow_mut().depth += 1;
        CellNotificationFreeze {
            renderer: self.clone(),
            active: true,
        }
    }

    fn notify(&self, properties: Vec<&'static str>) {
        if properties.is_empty() {
            return;
        }
        {
            let mut state = self.inner.state.borrow_mut();
            state.revision = state.revision.wrapping_add(1);
        }
        {
            let mut queue = self.inner.notifications.borrow_mut();
            if queue.depth != 0 {
                for property in properties {
                    if !queue.properties.contains(&property) {
                        queue.properties.insert(0, property);
                    }
                }
                return;
            }
        }
        self.emit_changed(properties);
    }

    fn emit_changed(&self, properties: Vec<&'static str>) {
        for property in &properties {
            self.inner.notify.emit(property);
        }
        if !properties.is_empty() {
            self.inner.changed.emit(&CellPropertyChange {
                renderer: self.clone(),
                properties,
            });
        }
    }

    // True while editor belongs to this renderer's most recent editing session.
    fn is_session(&self, editor: &CellEditable) -> bool {
        self.inner
            .session
            .borrow()
            .ptr_eq(&Rc::downgrade(&editor.inner))
    }

    pub fn get_alignment(&self) -> (f32, f32) {
        let state = self.inner.state.borrow();
        (state.xalign, state.yalign)
    }

    pub fn set_alignment(&self, x: f32, y: f32) -> Result<(), CellRendererError> {
        if !(0.0..=1.0).contains(&x) || !(0.0..=1.0).contains(&y) {
            return Err(CellRendererError::InvalidValue);
        }
        self.mutate(|state| {
            let mut properties = Vec::new();
            if state.xalign != x {
                state.xalign = x;
                properties.push("xalign");
            }
            if state.yalign != y {
                state.yalign = y;
                properties.push("yalign");
            }
            Ok(properties)
        })
    }

    pub fn get_fixed_size(&self) -> (i32, i32) {
        let state = self.inner.state.borrow();
        (state.width, state.height)
    }

    pub fn set_fixed_size(&self, width: i32, height: i32) -> Result<(), CellRendererError> {
        if width < -1 || height < -1 {
            return Err(CellRendererError::InvalidValue);
        }
        self.mutate(|state| {
            let mut properties = Vec::new();
            if state.width != width {
                state.width = width;
                properties.push("width");
            }
            if state.height != height {
                state.height = height;
                properties.push("height");
            }
            Ok(properties)
        })
    }

    pub fn get_padding(&self) -> (u16, u16) {
        let state = self.inner.state.borrow();
        (state.xpad, state.ypad)
    }

    /// Matches GTK's nonnegative direct setter and its stored unsigned-short pads.
    pub fn set_padding(&self, x: i32, y: i32) -> Result<(), CellRendererError> {
        if x < 0 || y < 0 {
            return Err(CellRendererError::InvalidValue);
        }
        self.mutate(|state| {
            let mut properties = Vec::new();
            if i32::from(state.xpad) != x {
                state.xpad = x as u16;
                properties.push("xpad");
            }
            if i32::from(state.ypad) != y {
                state.ypad = y as u16;
                properties.push("ypad");
            }
            Ok(properties)
        })
    }

    pub fn get_visible(&self) -> bool {
        self.inner.state.borrow().visible
    }

    pub fn set_visible(&self, value: bool) -> Result<(), CellRendererError> {
        self.set_property("visible", CellValue::Bool(value))
    }

    pub fn get_sensitive(&self) -> bool {
        self.inner.state.borrow().sensitive
    }

    pub fn set_sensitive(&self, value: bool) -> Result<(), CellRendererError> {
        self.set_property("sensitive", CellValue::Bool(value))
    }

    pub fn is_activatable(&self) -> bool {
        let state = self.inner.state.borrow();
        state.visible && state.mode != CellRendererMode::Inert
    }

    pub fn get_state(
        &self,
        context: &CellRenderContext,
        flags: CellRendererFlags,
    ) -> WidgetPathState {
        Self::state_for_host(context, flags, self.get_sensitive())
    }

    pub(crate) fn host_state(
        context: &CellRenderContext,
        flags: CellRendererFlags,
    ) -> WidgetPathState {
        Self::state_for_host(context, flags, true)
    }

    fn state_for_host(
        context: &CellRenderContext,
        flags: CellRendererFlags,
        sensitive: bool,
    ) -> WidgetPathState {
        let clear = WidgetPathState::FOCUSED.bits()
            | WidgetPathState::PRELIGHT.bits()
            | WidgetPathState::SELECTED.bits()
            | WidgetPathState::DROP_ACTIVE.bits();
        let mut state = context.state.bits() & !clear;
        let insensitive = !context.widget.is_effectively_sensitive()
            || !sensitive
            || flags.contains(CellRendererFlags::INSENSITIVE)
            || context.state.contains(WidgetPathState::INSENSITIVE);
        if insensitive {
            state |= WidgetPathState::INSENSITIVE.bits();
        } else {
            if context.has_focus && flags.contains(CellRendererFlags::FOCUSED) {
                state |= WidgetPathState::FOCUSED.bits();
            }
            if flags.contains(CellRendererFlags::PRELIT) {
                state |= WidgetPathState::PRELIGHT.bits();
            }
        }
        if flags.contains(CellRendererFlags::SELECTED) {
            state |= WidgetPathState::SELECTED.bits();
        }
        WidgetPathState::from_bits(state).expect("preserved validated widget state")
    }

    pub fn get_request_mode(&self) -> CellRequestMode {
        self.inner.class.get_request_mode(self)
    }

    pub fn get_preferred_width(
        &self,
        context: &CellRenderContext,
    ) -> Result<CellRequisition, CellRendererError> {
        let width = self.get_fixed_size().0;
        if width >= 0 {
            return Ok(CellRequisition::fixed(width as u32));
        }
        self.inner
            .class
            .get_preferred_width(self, context)?
            .validate()
    }

    pub fn get_preferred_height(
        &self,
        context: &CellRenderContext,
    ) -> Result<CellRequisition, CellRendererError> {
        let height = self.get_fixed_size().1;
        if height >= 0 {
            return Ok(CellRequisition::fixed(height as u32));
        }
        self.inner
            .class
            .get_preferred_height(self, context)?
            .validate()
    }

    pub fn get_preferred_height_for_width(
        &self,
        context: &CellRenderContext,
        width: u32,
    ) -> Result<CellRequisition, CellRendererError> {
        let height = self.get_fixed_size().1;
        if height >= 0 {
            return Ok(CellRequisition::fixed(height as u32));
        }
        self.inner
            .class
            .get_preferred_height_for_width(self, context, width)?
            .validate()
    }

    pub fn get_preferred_width_for_height(
        &self,
        context: &CellRenderContext,
        height: u32,
    ) -> Result<CellRequisition, CellRendererError> {
        let width = self.get_fixed_size().0;
        if width >= 0 {
            return Ok(CellRequisition::fixed(width as u32));
        }
        self.inner
            .class
            .get_preferred_width_for_height(self, context, height)?
            .validate()
    }

    pub fn get_preferred_size(
        &self,
        context: &CellRenderContext,
    ) -> Result<CellPreferredSize, CellRendererError> {
        if self.get_request_mode() == CellRequestMode::HeightForWidth {
            let width = self.get_preferred_width(context)?;
            let minimum_height = self
                .get_preferred_height_for_width(context, width.minimum)?
                .minimum;
            let natural_height = self
                .get_preferred_height_for_width(context, width.natural)?
                .natural;
            Ok(CellPreferredSize {
                minimum: CellDimensions {
                    width: width.minimum,
                    height: minimum_height,
                },
                natural: CellDimensions {
                    width: width.natural,
                    height: natural_height,
                },
            })
        } else {
            let height = self.get_preferred_height(context)?;
            let minimum_width = self
                .get_preferred_width_for_height(context, height.minimum)?
                .minimum;
            let natural_width = self
                .get_preferred_width_for_height(context, height.natural)?
                .natural;
            Ok(CellPreferredSize {
                minimum: CellDimensions {
                    width: minimum_width,
                    height: height.minimum,
                },
                natural: CellDimensions {
                    width: natural_width,
                    height: height.natural,
                },
            })
        }
    }

    pub fn get_size(
        &self,
        context: &CellRenderContext,
        area: Option<PixelRect>,
    ) -> Result<CellSize, CellRendererError> {
        // gtk_cell_renderer_get_size asks get_preferred_size for the minimum only.
        let size = if self.get_request_mode() == CellRequestMode::HeightForWidth {
            let width = self.get_preferred_width(context)?.minimum;
            CellDimensions {
                width,
                height: self.get_preferred_height_for_width(context, width)?.minimum,
            }
        } else {
            let height = self.get_preferred_height(context)?.minimum;
            CellDimensions {
                width: self
                    .get_preferred_width_for_height(context, height)?
                    .minimum,
                height,
            }
        };
        let (x_offset, y_offset) = area.map_or((0, 0), |area| {
            offsets(&self.snapshot(), context.direction, area, size)
        });
        Ok(CellSize {
            x_offset,
            y_offset,
            width: size.width,
            height: size.height,
        })
    }

    pub fn get_aligned_area(
        &self,
        context: &CellRenderContext,
        flags: CellRendererFlags,
        area: PixelRect,
    ) -> Result<PixelRect, CellRendererError> {
        let result = self
            .inner
            .class
            .get_aligned_area(self, context, flags, area)?;
        if result.x() < area.x()
            || result.y() < area.y()
            || result.right() > area.right()
            || result.bottom() > area.bottom()
        {
            return Err(CellRendererError::InvalidMetrics);
        }
        Ok(result)
    }

    fn default_aligned_area(
        &self,
        context: &CellRenderContext,
        area: PixelRect,
    ) -> Result<PixelRect, CellRendererError> {
        let size = if self.get_request_mode() == CellRequestMode::HeightForWidth {
            let width = area.width().min(self.get_preferred_width(context)?.natural);
            CellDimensions {
                width,
                height: area
                    .height()
                    .min(self.get_preferred_height_for_width(context, width)?.natural),
            }
        } else {
            // GTK 3.24's width-for-height default uses allocation width here.
            let height = area
                .width()
                .min(self.get_preferred_height(context)?.natural);
            CellDimensions {
                width: area.width().min(
                    self.get_preferred_width_for_height(context, height)?
                        .natural,
                ),
                height,
            }
        };
        let (x, y) = offsets(&self.snapshot(), context.direction, area, size);
        PixelRect::new(
            area.x() + i64::from(x),
            area.y() + i64::from(y),
            size.width,
            size.height,
        )
        .map_err(source)
    }

    pub fn render(
        &self,
        context: &CellRenderContext,
        background: PixelRect,
        cell: PixelRect,
        flags: CellRendererFlags,
    ) -> Result<CellPaint, CellRendererError> {
        let snapshot = self.snapshot();
        let clip = VectorClipRect::from_rect(background).map_err(source)?;
        let request = CellActivation {
            event: None,
            path: String::new(),
            background_area: background,
            cell_area: cell,
            flags,
        };
        let mut render_context = context.clone();
        render_context.state = self.get_state(context, flags);
        // GTK renders inside a saved widget style context carrying the cell class and the
        // renderer state; the save and its restore are silent.
        let style = context.widget.get_style_context().map_err(source)?;
        style.save();
        let rendered = style
            .add_class(CELL_STYLE_CLASS)
            .map_err(source)
            .and_then(|()| {
                style.set_state_flags(render_context.state);
                self.inner.class.render(self, &render_context, &request)
            });
        let restored = style.restore().map_err(source);
        let body = rendered?.clipped(clip);
        restored?;
        let mut result = CellPaint::default();
        if snapshot.background_set
            && !flags.contains(CellRendererFlags::SELECTED)
            && !background.is_empty()
        {
            result.clipped_fills.push(
                (rectangle_fill(
                    background,
                    snapshot
                        .background
                        .to_profiled(RgbProfile::Srgb)
                        .map_err(source)?,
                    context.flatten,
                )?
                .with_clip(clip))
                .into(),
            );
        }
        result.clipped_fills.extend(body.clipped_fills);
        Ok(result)
    }

    pub fn activate(
        &self,
        context: &CellRenderContext,
        activation: &CellActivation,
    ) -> Result<bool, CellRendererError> {
        if self.snapshot().mode != CellRendererMode::Activatable {
            return Ok(false);
        }
        self.inner.class.activate(self, context, activation)
    }

    /// Starts an editor from an Editable renderer: it gets the "cell" style class and becomes
    /// the session before editing-started; editing is then set without notification, as in GTK.
    pub fn start_editing(
        &self,
        context: &CellRenderContext,
        activation: &CellActivation,
    ) -> Result<Option<CellEditable>, CellRendererError> {
        if self.snapshot().mode != CellRendererMode::Editable {
            return Ok(None);
        }
        let Some(editor) = self.inner.class.start_editing(self, context, activation)? else {
            return Ok(None);
        };
        if editor.inner.completed.get()
            || editor.inner.removed.get()
            || editor.widget().is_destroyed()
            || editor.inner.renderer.borrow().is_some()
        {
            return Err(CellRendererError::InvalidValue);
        }
        editor
            .widget()
            .get_style_context()
            .map_err(source)?
            .add_class(CELL_STYLE_CLASS)
            .map_err(source)?;
        *editor.inner.renderer.borrow_mut() = Some(Rc::downgrade(&self.inner));
        self.inner.session.replace(Rc::downgrade(&editor.inner));
        let previous = self.inner.editor.replace(Some(editor.clone()));
        drop(previous);
        let event = CellEditingStarted {
            editor: editor.clone(),
            path: activation.path.clone(),
        };
        let handlers = self.inner.editing_started.snapshot_ids();
        self.inner.class.editing_started(self, &event);
        self.inner
            .editing_started
            .emit_in(&event, &handlers, |_, ()| false, || false);
        self.inner.state.borrow_mut().editing = true;
        Ok(Some(editor))
    }

    pub fn stop_editing(&self, canceled: bool) {
        let was_editing = std::mem::replace(&mut self.inner.state.borrow_mut().editing, false);
        if !was_editing {
            return;
        }
        let previous = self.inner.editor.borrow_mut().take();
        drop(previous);
        if canceled {
            self.inner.class.editing_canceled(self);
            self.inner.editing_canceled.emit(&());
        }
    }

    pub fn get_property(&self, name: &str) -> Result<CellValue, CellRendererError> {
        let state = self.snapshot();
        Ok(match name {
            "xalign" => CellValue::F32(state.xalign),
            "yalign" => CellValue::F32(state.yalign),
            "xpad" => CellValue::U32(u32::from(state.xpad)),
            "ypad" => CellValue::U32(u32::from(state.ypad)),
            "width" => CellValue::I32(state.width),
            "height" => CellValue::I32(state.height),
            "visible" => CellValue::Bool(state.visible),
            "sensitive" => CellValue::Bool(state.sensitive),
            "mode" => CellValue::Mode(state.mode),
            "is-expander" => CellValue::Bool(state.is_expander),
            "is-expanded" => CellValue::Bool(state.is_expanded),
            "editing" => CellValue::Bool(state.editing),
            "cell-background-set" => CellValue::Bool(state.background_set),
            "cell-background-rgba" => CellValue::Rgba(Some(state.background)),
            "cell-background-gdk" => CellValue::Color(Some(rgba_color(state.background))),
            "cell-background" => {
                return Err(CellRendererError::ReadOnlyProperty(
                    "write-only cell-background".to_owned(),
                ));
            }
            _ => self
                .inner
                .class
                .get_property(name)?
                .ok_or_else(|| CellRendererError::UnknownProperty(name.to_owned()))?,
        })
    }

    // Converts a model column value to the property's declared type, like GValue transforms.
    fn model_property_value(
        &self,
        name: &str,
        value: &CellValue,
    ) -> Result<CellValue, CellRendererError> {
        if matches!(
            name,
            "cell-background" | "foreground" | "background" | "markup"
        ) {
            return if matches!(value, CellValue::String(_)) {
                Ok(value.clone())
            } else {
                Err(CellRendererError::Unsupported(
                    "model value requires text conversion".to_owned(),
                ))
            };
        }
        let expected = self.get_property(name)?;
        if std::mem::discriminant(&expected) == std::mem::discriminant(value) {
            return Ok(value.clone());
        }
        let number = match value {
            CellValue::Bool(value) => f64::from(u8::from(*value)),
            CellValue::I32(value) => f64::from(*value),
            CellValue::U32(value) => f64::from(*value),
            CellValue::F32(value) => f64::from(*value),
            CellValue::F64(value) => *value,
            _ => return Ok(value.clone()),
        };
        if !number.is_finite() {
            return Err(CellRendererError::InvalidValue);
        }
        Ok(match expected {
            CellValue::Bool(_) => CellValue::Bool(number != 0.0),
            CellValue::I32(_) if number >= f64::from(i32::MIN) && number <= f64::from(i32::MAX) => {
                CellValue::I32(number as i32)
            }
            CellValue::U32(_) if number >= 0.0 && number <= f64::from(u32::MAX) => {
                CellValue::U32(number as u32)
            }
            CellValue::F32(_)
                if number >= -f64::from(f32::MAX) && number <= f64::from(f32::MAX) =>
            {
                CellValue::F32(number as f32)
            }
            CellValue::F64(_) => CellValue::F64(number),
            CellValue::Mode(_) => match number {
                value if value == CellRendererMode::Inert as u32 as f64 => {
                    CellValue::Mode(CellRendererMode::Inert)
                }
                value if value == CellRendererMode::Activatable as u32 as f64 => {
                    CellValue::Mode(CellRendererMode::Activatable)
                }
                value if value == CellRendererMode::Editable as u32 as f64 => {
                    CellValue::Mode(CellRendererMode::Editable)
                }
                _ => return Err(CellRendererError::InvalidValue),
            },
            CellValue::I32(_) | CellValue::U32(_) | CellValue::F32(_) => {
                return Err(CellRendererError::InvalidValue);
            }
            _ => value.clone(),
        })
    }

    pub fn set_property(&self, name: &str, value: CellValue) -> Result<(), CellRendererError> {
        // g_object_set_property freezes notify: the batch thaws newest first.
        let _frozen = self.freeze_notifications();
        match (name, value) {
            ("xalign", CellValue::F32(value)) => self.set_alignment(value, self.get_alignment().1),
            ("yalign", CellValue::F32(value)) => self.set_alignment(self.get_alignment().0, value),
            (name @ ("xpad" | "ypad"), CellValue::U32(value)) => {
                let value = u16::try_from(value).map_err(|_| CellRendererError::InvalidValue)?;
                self.mutate(|state| {
                    Ok(if name == "xpad" {
                        update(&mut state.xpad, value, "xpad")
                    } else {
                        update(&mut state.ypad, value, "ypad")
                    })
                })
            }
            ("width", CellValue::I32(value)) => self.set_fixed_size(value, self.get_fixed_size().1),
            ("height", CellValue::I32(value)) => {
                self.set_fixed_size(self.get_fixed_size().0, value)
            }
            ("editing", _) => Err(CellRendererError::ReadOnlyProperty(name.to_owned())),
            ("cell-background", CellValue::String(value)) => self.set_background(
                value
                    .as_deref()
                    .map(GdkRgba::parse)
                    .transpose()
                    .map_err(source)?,
                None,
            ),
            ("cell-background-rgba", CellValue::Rgba(value)) => self.set_background(value, None),
            ("cell-background-gdk", CellValue::Color(value)) => {
                self.set_background(value.map(color_rgba), Some("cell-background-gdk"))
            }
            ("mode", CellValue::Mode(value)) => {
                self.mutate(|state| Ok(update(&mut state.mode, value, "mode")))
            }
            (
                name @ ("visible"
                | "sensitive"
                | "is-expander"
                | "is-expanded"
                | "cell-background-set"),
                CellValue::Bool(value),
            ) => self.mutate(|state| {
                Ok(match name {
                    "visible" => update(&mut state.visible, value, "visible"),
                    "sensitive" => update(&mut state.sensitive, value, "sensitive"),
                    "is-expander" => update(&mut state.is_expander, value, "is-expander"),
                    "is-expanded" => update(&mut state.is_expanded, value, "is-expanded"),
                    _ => update(&mut state.background_set, value, "cell-background-set"),
                })
            }),
            // Class properties notify after the class's own requests, all in one freeze batch.
            (name, value) => {
                let automatic = self.inner.class.automatic_property_notify(name);
                let _frozen = self.freeze_notifications();
                let Some(mut properties) = self.inner.class.set_property(self, name, value)? else {
                    return Err(CellRendererError::UnknownProperty(name.to_owned()));
                };
                properties.extend(automatic);
                self.notify(properties);
                Ok(())
            }
        }
    }

    fn set_background(
        &self,
        value: Option<GdkRgba>,
        requested: Option<&'static str>,
    ) -> Result<(), CellRendererError> {
        self.mutate(|state| {
            let mut properties = Vec::new();
            if state.background_set != value.is_some() {
                state.background_set = value.is_some();
                properties.push("cell-background-set");
            }
            if let Some(value) = value {
                state.background = value;
            }
            properties.push("cell-background-rgba");
            if let Some(requested) = requested {
                properties.push(requested);
            }
            Ok(properties)
        })
    }
}

fn offsets(
    state: &CellRendererSnapshot,
    direction: WidgetLayoutDirection,
    area: PixelRect,
    size: CellDimensions,
) -> (i32, i32) {
    let xalign = if direction == WidgetLayoutDirection::RightToLeft {
        1.0 - f64::from(state.xalign)
    } else {
        f64::from(state.xalign)
    };
    let x = (xalign * (f64::from(area.width()) - f64::from(size.width)))
        .max(0.0)
        .min(f64::from(i32::MAX)) as i32;
    let y = (f64::from(state.yalign) * (f64::from(area.height()) - f64::from(size.height)))
        .max(0.0)
        .min(f64::from(i32::MAX)) as i32;
    (x, y)
}

// Stores value and returns the property name to notify when it changed.
fn update<T: PartialEq>(field: &mut T, value: T, property: &'static str) -> Vec<&'static str> {
    if *field == value {
        Vec::new()
    } else {
        *field = value;
        vec![property]
    }
}

fn color_rgba(color: GdkColor) -> GdkRgba {
    let scale = f64::from(u16::MAX);
    GdkRgba::new(
        f64::from(color.red) / scale,
        f64::from(color.green) / scale,
        f64::from(color.blue) / scale,
        1.0,
    )
}

fn rgba_color(color: GdkRgba) -> GdkColor {
    GdkColor {
        pixel: 0,
        red: (color.red * f64::from(u16::MAX)) as u16,
        green: (color.green * f64::from(u16::MAX)) as u16,
        blue: (color.blue * f64::from(u16::MAX)) as u16,
    }
}

fn rectangle_fill(
    rect: PixelRect,
    color: ProfiledColor,
    flatten: FlattenOptions,
) -> Result<VectorFill, CellRendererError> {
    let mut path = PathBuilder::new();
    for command in [
        PathCommand::Move(PathPoint::new(rect.x() as f64, rect.y() as f64).map_err(source)?),
        PathCommand::Line(PathPoint::new(rect.right() as f64, rect.y() as f64).map_err(source)?),
        PathCommand::Line(
            PathPoint::new(rect.right() as f64, rect.bottom() as f64).map_err(source)?,
        ),
        PathCommand::Line(PathPoint::new(rect.x() as f64, rect.bottom() as f64).map_err(source)?),
        PathCommand::Close,
    ] {
        path.push(command).map_err(source)?;
    }
    Ok(VectorFill {
        path: Arc::new(path.snapshot().flatten(flatten).map_err(source)?),
        color,
        rule: PathFillRule::NonZero,
    })
}

enum CellEditorControl {
    Entry,
    Combo(crate::combo_box::ComboBox),
    Spin(crate::spin_button::SpinButton),
}

// renderer is set when a renderer starts editing with this editor; completion stops that
// renderer's editing only while this editor is still its session.
struct EditableInner {
    entry: Entry,
    body: crate::widget_object::OwnedWidget,
    control: CellEditorControl,
    path: String,
    canceled: Cell<bool>,
    completed: Cell<bool>,
    removed: Cell<bool>,
    renderer: RefCell<Option<Weak<RendererInner>>>,
    done: Signal<CellEditable>,
    remove: Signal<CellEditable>,
}

/// An actual Entry editor with explicit completion/removal; host focus, Escape and popup policies
/// call these methods, with no hidden timer or loop. Completion is terminal per session.
#[derive(Clone)]
pub struct CellEditable {
    inner: Rc<EditableInner>,
}

impl CellEditable {
    pub fn new(entry: Entry, path: &str) -> Self {
        let body = crate::widget_object::OwnedWidget::new(entry.clone());
        Self::with_control(entry, body, CellEditorControl::Entry, path)
    }

    fn with_control(
        entry: Entry,
        body: crate::widget_object::OwnedWidget,
        control: CellEditorControl,
        path: &str,
    ) -> Self {
        Self {
            inner: Rc::new(EditableInner {
                entry,
                body,
                control,
                path: path.to_owned(),
                canceled: Cell::new(false),
                completed: Cell::new(false),
                removed: Cell::new(false),
                renderer: RefCell::new(None),
                done: Signal::new(),
                remove: Signal::new(),
            }),
        }
    }

    // gtk_entry_start_editing (and the combo's) connects the activate and key-press handlers
    // on every call, so an unstarted editor ignores both and a second start doubles activate.
    fn listen(&self) {
        let weak = Rc::downgrade(&self.inner);
        self.inner.entry.connect_activate(move |_| {
            if let Some(inner) = weak.upgrade() {
                let editor = CellEditable { inner };
                editor.editing_done();
                editor.remove_widget();
            }
        });
        let weak = Rc::downgrade(&self.inner);
        let _ = self.inner.entry.widget().connect_specific_event(
            crate::widget::WidgetEventKind::KeyPress,
            move |event| {
                let Some(inner) = weak.upgrade() else {
                    return false;
                };
                CellEditable { inner }.key_press(event.event.get_keyval())
            },
        );
    }

    // gtk_cell_editable_key_press_event of GtkEntry: Escape cancels and finishes, Up and Down
    // finish a plain entry editor (spin and combo editors keep those keys for themselves).
    fn key_press(&self, keyval: Option<u32>) -> bool {
        let finishing = match keyval {
            Some(CELL_KEY_ESCAPE) => {
                // GtkEntry sets its editing_canceled field directly here, without a notify.
                self.inner.canceled.set(true);
                true
            }
            Some(CELL_KEY_UP | CELL_KEY_DOWN) => {
                matches!(self.inner.control, CellEditorControl::Entry)
            }
            _ => false,
        };
        if finishing {
            self.editing_done();
            self.remove_widget();
        }
        finishing
    }

    pub fn entry(&self) -> Entry {
        self.inner.entry.clone()
    }

    pub fn widget(&self) -> WidgetState {
        self.inner.body.widget_state()
    }

    pub fn object(&self) -> crate::widget_object::OwnedWidget {
        self.inner.body.clone()
    }

    pub fn combo_box(&self) -> Option<crate::combo_box::ComboBox> {
        match &self.inner.control {
            CellEditorControl::Combo(combo) => Some(combo.clone()),
            _ => None,
        }
    }

    pub fn spin_button(&self) -> Option<crate::spin_button::SpinButton> {
        match &self.inner.control {
            CellEditorControl::Spin(spin) => Some(spin.clone()),
            _ => None,
        }
    }

    pub fn path(&self) -> &str {
        &self.inner.path
    }

    pub fn editing_canceled(&self) -> bool {
        self.inner.canceled.get()
    }

    /// The editing-canceled property write: notifies on a change only, as GtkEntry's setter.
    pub fn set_editing_canceled(&self, canceled: bool) {
        if self.inner.canceled.replace(canceled) != canceled {
            self.widget().notify_property("editing-canceled");
        }
    }

    pub fn start_editing(&self) -> Result<(), CellRendererError> {
        self.start_editing_with_event(None)
    }

    /// Entry editors select their whole text; the triggering event is not needed.
    pub fn start_editing_with_event(
        &self,
        _event: Option<&crate::gdk_event::GdkEvent>,
    ) -> Result<(), CellRendererError> {
        if self.widget().is_destroyed() {
            return Err(CellRendererError::InvalidValue);
        }
        self.listen();
        self.inner.entry.editable().select_region_signed(0, -1);
        Ok(())
    }

    /// Every call stops the owning renderer's editing, as GTK's editing-done handler does; a
    /// destroyed editor stops it as canceled, keeps its field and, handlers gone, emits nothing.
    pub fn editing_done(&self) {
        self.inner.completed.set(true);
        let destroyed = self.widget().is_destroyed();
        let renderer = self.inner.renderer.borrow().clone();
        if let Some(renderer) = renderer.and_then(|renderer| renderer.upgrade()) {
            CellRenderer { inner: renderer }.stop_editing(self.inner.canceled.get() || destroyed);
        }
        if !destroyed {
            self.inner.done.emit(self);
        }
    }

    pub fn remove_widget(&self) {
        self.inner.removed.set(true);
        if !self.widget().is_destroyed() {
            self.inner.remove.emit(self);
        }
    }

    pub fn connect_editing_done(&self, callback: impl Fn(&CellEditable) + 'static) -> HandlerId {
        self.inner.done.connect(callback)
    }

    pub fn disconnect_editing_done(&self, id: HandlerId) -> bool {
        self.inner.done.disconnect(id)
    }

    pub fn connect_remove_widget(&self, callback: impl Fn(&CellEditable) + 'static) -> HandlerId {
        self.inner.remove.connect(callback)
    }

    pub fn disconnect_remove_widget(&self, id: HandlerId) -> bool {
        self.inner.remove.disconnect(id)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CellToggleSnapshot {
    pub active: bool,
    pub activatable: bool,
    pub inconsistent: bool,
    pub radio: bool,
    pub indicator_size: u32,
}

#[derive(Clone, Debug)]
pub struct CellToggled {
    pub path: String,
}

pub trait CellToggleClass {
    fn toggled(&self, _renderer: &CellRenderer, _event: &CellToggled) {}
}

struct ToggleClass {
    state: RefCell<CellToggleSnapshot>,
    toggled: Signal<CellToggled>,
    subclass: RefCell<Option<Rc<dyn CellToggleClass>>>,
}

#[derive(Clone)]
pub struct CellRendererToggle {
    renderer: CellRenderer,
    class: Rc<ToggleClass>,
}

impl Default for CellRendererToggle {
    fn default() -> Self {
        Self::new()
    }
}

impl CellRendererToggle {
    pub fn new() -> Self {
        let class = Rc::new(ToggleClass {
            state: RefCell::new(CellToggleSnapshot {
                active: false,
                activatable: true,
                inconsistent: false,
                radio: false,
                indicator_size: 0,
            }),
            toggled: Signal::new(),
            subclass: RefCell::new(None),
        });
        let renderer = CellRenderer::new(class.clone());
        {
            let mut state = renderer.inner.state.borrow_mut();
            state.mode = CellRendererMode::Activatable;
            state.xpad = DEFAULT_CELL_PADDING;
            state.ypad = DEFAULT_CELL_PADDING;
        }
        Self { renderer, class }
    }

    pub fn renderer(&self) -> CellRenderer {
        self.renderer.clone()
    }

    pub fn snapshot(&self) -> CellToggleSnapshot {
        *self.class.state.borrow()
    }

    pub fn get_active(&self) -> bool {
        self.class.state.borrow().active
    }

    pub fn get_activatable(&self) -> bool {
        self.class.state.borrow().activatable
    }

    pub fn get_radio(&self) -> bool {
        self.class.state.borrow().radio
    }

    pub fn set_active(&self, value: bool) -> Result<(), CellRendererError> {
        self.renderer.set_property("active", CellValue::Bool(value))
    }

    pub fn set_activatable(&self, value: bool) -> Result<(), CellRendererError> {
        self.renderer
            .set_property("activatable", CellValue::Bool(value))
    }

    /// gtk_cell_renderer_toggle_set_radio stores the flag without a notify (the property
    /// write notifies).
    pub fn set_radio(&self, value: bool) -> Result<(), CellRendererError> {
        self.class.state.borrow_mut().radio = value;
        Ok(())
    }

    pub fn connect_toggled(&self, callback: impl Fn(&CellToggled) + 'static) -> HandlerId {
        self.class.toggled.connect(callback)
    }

    pub fn connect_toggled_after(&self, callback: impl Fn(&CellToggled) + 'static) -> HandlerId {
        self.class.toggled.connect_after(callback)
    }

    pub fn disconnect_toggled(&self, id: HandlerId) -> bool {
        self.class.toggled.disconnect(id)
    }

    pub fn set_class(&self, class: Option<Rc<dyn CellToggleClass>>) {
        let previous = self.class.subclass.replace(class);
        drop(previous);
    }
}

impl ToggleClass {
    // Captures the check or radio CSS node of the host style context in the given state.
    fn style(
        &self,
        context: &CellRenderContext,
        flags: Option<WidgetPathState>,
    ) -> Result<crate::style_context::StyleCapture, CellRendererError> {
        let radio = self.state.borrow().radio;
        let style = context.widget.get_style_context().map_err(source)?;
        style
            .capture_named(
                if radio { "radio" } else { "check" },
                flags.unwrap_or_else(|| style.get_state()),
            )
            .map_err(source)
    }

    fn dimensions(
        &self,
        base: &CellRendererSnapshot,
        capture: &crate::style_context::StyleCapture,
    ) -> Result<CellDimensions, CellRendererError> {
        let indicator_size = self.state.borrow().indicator_size;
        let css = capture.computed();
        let (width, height) = if indicator_size == 0 {
            (
                if css.minimum_width == 0 {
                    DEFAULT_CELL_INDICATOR_SIZE
                } else {
                    css.minimum_width
                },
                if css.minimum_height == 0 {
                    DEFAULT_CELL_INDICATOR_SIZE
                } else {
                    css.minimum_height
                },
            )
        } else {
            (indicator_size, indicator_size)
        };
        let width = u64::from(width)
            + u64::from(base.xpad) * 2
            + u64::from(css.padding.left)
            + u64::from(css.padding.right)
            + u64::from(css.border_width) * 2;
        let height = u64::from(height)
            + u64::from(base.ypad) * 2
            + u64::from(css.padding.top)
            + u64::from(css.padding.bottom)
            + u64::from(css.border_width) * 2;
        if width > i32::MAX as u64 || height > i32::MAX as u64 {
            return Err(CellRendererError::InvalidMetrics);
        }
        Ok(CellDimensions {
            width: width as u32,
            height: height as u32,
        })
    }
}

impl CellRendererClass for ToggleClass {
    fn get_size(
        &self,
        renderer: &CellRenderer,
        context: &CellRenderContext,
    ) -> Result<CellDimensions, CellRendererError> {
        self.dimensions(&renderer.snapshot(), &self.style(context, None)?)
    }

    fn render(
        &self,
        renderer: &CellRenderer,
        context: &CellRenderContext,
        activation: &CellActivation,
    ) -> Result<CellPaint, CellRendererError> {
        if activation.cell_area.is_empty() {
            return Ok(CellPaint::default());
        }
        let snapshot = *self.state.borrow();
        let base = renderer.snapshot();
        let size = self.dimensions(&base, &self.style(context, None)?)?;
        let width = size.width.saturating_sub(u32::from(base.xpad) * 2);
        let height = size.height.saturating_sub(u32::from(base.ypad) * 2);
        if width == 0 || height == 0 {
            return Ok(CellPaint::default());
        }
        let (x, y) = offsets(&base, context.direction, activation.cell_area, size);
        let bounds = PixelRect::new(
            cell_offset_origin(activation.cell_area.x(), i64::from(x), base.xpad)?,
            cell_offset_origin(activation.cell_area.y(), i64::from(y), base.ypad)?,
            width,
            height,
        )
        .map_err(source)?;
        let mut flags = renderer.get_state(context, activation.flags).bits()
            & !(WidgetPathState::CHECKED.bits() | WidgetPathState::INCONSISTENT.bits());
        if !snapshot.activatable {
            flags |= WidgetPathState::INSENSITIVE.bits();
        }
        // GTK shows inconsistent instead of checked when both are set.
        if snapshot.inconsistent {
            flags |= WidgetPathState::INCONSISTENT.bits();
        } else if snapshot.active {
            flags |= WidgetPathState::CHECKED.bits();
        }
        let paint = self.style(
            context,
            Some(WidgetPathState::from_bits(flags).map_err(source)?),
        )?;
        let style = paint.paint_style(context.style).map_err(source)?;
        let fills = crate::widget_paint::paint_cell_indicator(
            bounds,
            crate::widget_paint::CellIndicatorPaint {
                kind: if snapshot.radio {
                    WidgetIndicatorKind::Radio
                } else {
                    WidgetIndicatorKind::Check
                },
                active: snapshot.active,
                inconsistent: snapshot.inconsistent,
                metrics: context.indicator,
            },
            style,
            context.flatten,
        )
        .map_err(source)?;
        Ok(CellPaint::from_fills(fills)
            .clipped(VectorClipRect::from_rect(activation.cell_area).map_err(source)?))
    }

    fn activate(
        &self,
        renderer: &CellRenderer,
        _context: &CellRenderContext,
        activation: &CellActivation,
    ) -> Result<bool, CellRendererError> {
        if !self.state.borrow().activatable {
            return Ok(false);
        }
        let event = CellToggled {
            path: activation.path.clone(),
        };
        self.toggled.emit(&event);
        let subclass = self.subclass.borrow().clone();
        if let Some(subclass) = subclass {
            subclass.toggled(renderer, &event);
        }
        // The model owns the next active value; activation emits only the path.
        Ok(true)
    }

    fn get_property(&self, name: &str) -> Result<Option<CellValue>, CellRendererError> {
        let state = self.state.borrow();
        Ok(match name {
            "active" => Some(CellValue::Bool(state.active)),
            "activatable" => Some(CellValue::Bool(state.activatable)),
            "radio" => Some(CellValue::Bool(state.radio)),
            "inconsistent" => Some(CellValue::Bool(state.inconsistent)),
            "indicator-size" => Some(CellValue::I32(state.indicator_size as i32)),
            _ => None,
        })
    }

    fn set_property(
        &self,
        _renderer: &CellRenderer,
        name: &str,
        value: CellValue,
    ) -> Result<Option<Vec<&'static str>>, CellRendererError> {
        let state = &mut *self.state.borrow_mut();
        Ok(Some(match (name, value) {
            ("active", CellValue::Bool(value)) => update(&mut state.active, value, "active"),
            ("activatable", CellValue::Bool(value)) => {
                update(&mut state.activatable, value, "activatable")
            }
            ("radio", CellValue::Bool(value)) => update(&mut state.radio, value, "radio"),
            ("inconsistent", CellValue::Bool(value)) => {
                update(&mut state.inconsistent, value, "inconsistent")
            }
            ("indicator-size", CellValue::I32(value)) if value >= 0 => {
                update(&mut state.indicator_size, value as u32, "indicator-size")
            }
            ("active" | "activatable" | "radio" | "inconsistent" | "indicator-size", _) => {
                return Err(CellRendererError::InvalidValue);
            }
            _ => return Ok(None),
        }))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CellTextSnapshot {
    pub rich_style: TextTagStyle,
    pub text: Option<String>,
    pub attributes: Option<Rc<Vec<crate::text_markup::TextMarkupRun>>>,
    pub markup_set: bool,
    pub editable: bool,
    pub editable_set: bool,
    pub placeholder_text: Option<String>,
    pub foreground: GdkRgba,
    pub foreground_set: bool,
    pub background: GdkRgba,
    pub background_set: bool,
    pub font_size_points: Option<f64>,
    pub scale: f64,
    pub scale_set: bool,
    pub rise: i32,
    pub rise_set: bool,
    pub ellipsize: TextEllipsizeMode,
    pub ellipsize_set: bool,
    pub alignment: TextLineAlignment,
    pub align_set: bool,
    pub wrap_mode: TextWrapMode,
    pub wrap_width: i32,
    pub width_chars: i32,
    pub max_width_chars: i32,
    pub single_paragraph_mode: bool,
    pub fixed_height_rows: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct CellEdited {
    pub path: String,
    pub new_text: String,
}

pub trait CellTextClass {
    fn edited(&self, _renderer: &CellRenderer, _event: &CellEdited) {}
}

#[derive(Clone)]
struct CellFixedHeightSource {
    font: Arc<Font>,
    description: TextFontDescriptionValue,
    points: Option<f64>,
    context_size: f64,
    scale: f64,
    padding: (u16, u16),
    rows: u32,
}

// The fixed height is recomputed only when one of these inputs changes; services changes
// clear the cache.
impl CellFixedHeightSource {
    fn same_source(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.font, &other.font)
            && self.description == other.description
            && self.points == other.points
            && self.context_size == other.context_size
            && self.scale == other.scale
            && self.padding == other.padding
            && self.rows == other.rows
    }
}

struct TextClass {
    state: RefCell<CellTextSnapshot>,
    services: RefCell<Option<CellTextServices>>,
    fixed_height_source: RefCell<Option<CellFixedHeightSource>>,
    edited: Signal<CellEdited>,
    subclass: RefCell<Option<Rc<dyn CellTextClass>>>,
}

#[derive(Clone)]
pub struct CellRendererText {
    renderer: CellRenderer,
    class: Rc<TextClass>,
}

impl Default for CellRendererText {
    fn default() -> Self {
        Self::new()
    }
}

impl CellRendererText {
    pub fn new() -> Self {
        let class = Rc::new(TextClass {
            state: RefCell::new(CellTextSnapshot {
                rich_style: TextTagStyle::default(),
                text: None,
                attributes: None,
                markup_set: false,
                editable: false,
                editable_set: false,
                placeholder_text: None,
                foreground: GdkRgba::new(0.0, 0.0, 0.0, 0.0),
                foreground_set: false,
                background: GdkRgba::new(0.0, 0.0, 0.0, 0.0),
                background_set: false,
                font_size_points: None,
                scale: 1.0,
                scale_set: false,
                rise: 0,
                rise_set: false,
                ellipsize: TextEllipsizeMode::None,
                ellipsize_set: false,
                alignment: TextLineAlignment::Start,
                align_set: false,
                wrap_mode: TextWrapMode::Character,
                wrap_width: -1,
                width_chars: -1,
                max_width_chars: -1,
                single_paragraph_mode: false,
                fixed_height_rows: None,
            }),
            services: RefCell::new(None),
            fixed_height_source: RefCell::new(None),
            edited: Signal::new(),
            subclass: RefCell::new(None),
        });
        let renderer = CellRenderer::new(class.clone());
        apply_text_cell_defaults(&renderer);
        Self { renderer, class }
    }

    pub fn renderer(&self) -> CellRenderer {
        self.renderer.clone()
    }

    pub fn snapshot(&self) -> CellTextSnapshot {
        self.class.state.borrow().clone()
    }

    pub fn set_text_services(&self, services: Option<CellTextServices>) {
        let retired = self.class.services.replace(services);
        drop(retired);
        self.class.fixed_height_source.replace(None);
        self.renderer.notify(vec!["font-desc", "language"]);
    }

    pub fn set_markup(&self, value: Option<&str>) -> Result<(), CellRendererError> {
        self.renderer
            .set_property("markup", CellValue::String(value.map(str::to_owned)))
    }

    pub fn set_attributes(
        &self,
        attributes: Option<Rc<Vec<crate::text_markup::TextMarkupRun>>>,
    ) -> Result<(), CellRendererError> {
        self.renderer
            .set_property("attributes", CellValue::TextRuns(attributes))
    }

    pub fn set_text(&self, value: Option<&str>) -> Result<(), CellRendererError> {
        self.renderer
            .set_property("text", CellValue::String(value.map(str::to_owned)))
    }

    pub fn set_editable(&self, value: bool) -> Result<(), CellRendererError> {
        self.renderer
            .set_property("editable", CellValue::Bool(value))
    }

    pub fn connect_edited(&self, callback: impl Fn(&CellEdited) + 'static) -> HandlerId {
        self.class.edited.connect(callback)
    }

    pub fn connect_edited_after(&self, callback: impl Fn(&CellEdited) + 'static) -> HandlerId {
        self.class.edited.connect_after(callback)
    }

    pub fn disconnect_edited(&self, id: HandlerId) -> bool {
        self.class.edited.disconnect(id)
    }

    pub fn set_class(&self, class: Option<Rc<dyn CellTextClass>>) {
        let previous = self.class.subclass.replace(class);
        drop(previous);
    }

    /// Font rows resolve at measurement time and refresh when renderer font,
    /// scale or padding changes. Explicit fixed dimensions still own allocation.
    pub fn set_fixed_height_from_font(&self, rows: i32) -> Result<(), CellRendererError> {
        self.class.fixed_height_source.replace(None);
        if rows == -1 {
            self.class.state.borrow_mut().fixed_height_rows = None;
            self.renderer
                .set_fixed_size(self.renderer.get_fixed_size().0, -1)?;
        } else if rows > 0 {
            self.class.state.borrow_mut().fixed_height_rows = Some(rows as u32);
        } else {
            return Err(CellRendererError::InvalidValue);
        }
        Ok(())
    }
}

// Text renderer instance defaults, also applied by the Combo and Spin text subclasses.
fn apply_text_cell_defaults(renderer: &CellRenderer) {
    let mut state = renderer.inner.state.borrow_mut();
    state.xalign = 0.0;
    state.xpad = DEFAULT_CELL_PADDING;
    state.ypad = DEFAULT_CELL_PADDING;
}

fn cell_font_size(
    state: &CellTextSnapshot,
    context: &CellRenderContext,
) -> Result<f64, CellRendererError> {
    cell_font_size_at_dpi(state, context, DEFAULT_LOGICAL_DPI)
}

fn cell_font_size_at_dpi(
    state: &CellTextSnapshot,
    context: &CellRenderContext,
    dpi: f64,
) -> Result<f64, CellRendererError> {
    let points = if state.rich_style.is_set(TextAttributeKey::Size) {
        let configured = state.font_size_points.unwrap_or(0.0);
        if state
            .rich_style
            .values
            .font
            .as_ref()
            .is_some_and(|font| font.absolute_size)
        {
            configured
        } else {
            configured * dpi / POINTS_PER_INCH
        }
    } else {
        context.style.font_size
    };
    let size = points * if state.scale_set { state.scale } else { 1.0 };
    if !size.is_finite() || size < 0.0 {
        return Err(CellRendererError::InvalidMetrics);
    }
    Ok(size)
}

const PANGO_SCALE: f64 = 1024.0;
const MAX_CELL_LAYOUT_WIDTH: f64 = 1.0e9;

fn cell_shows_placeholder(state: &CellTextSnapshot) -> bool {
    state.editable
        && state.placeholder_text.is_some()
        && state.text.as_deref().is_none_or(str::is_empty)
}

fn cell_placeholder_color(context: &CellRenderContext) -> Result<ProfiledColor, CellRendererError> {
    let color = context
        .widget
        .get_style_context()
        .map_err(source)?
        .lookup_color(CELL_PLACEHOLDER_COLOR_NAME)
        .map_err(source)?
        .unwrap_or(
            GdkRgba::new(
                DEFAULT_CELL_PLACEHOLDER_CHANNEL,
                DEFAULT_CELL_PLACEHOLDER_CHANNEL,
                DEFAULT_CELL_PLACEHOLDER_CHANNEL,
                1.0,
            )
            .to_profiled(RgbProfile::Srgb)
            .map_err(source)?,
        );
    // Pango's foreground/alpha attributes use rounded sixteen-bit channels.
    let unit = f64::from(u16::MAX);
    let quantize = |value: f64| (value * unit).round().clamp(0.0, unit) / unit;
    ProfiledColor::new(
        color.channels().map(quantize),
        quantize(color.alpha()),
        RgbProfile::Srgb,
    )
    .map_err(source)
}

fn cell_text_layout(
    state: &CellTextSnapshot,
    context: &CellRenderContext,
    width: Option<f64>,
    placeholder: bool,
) -> Result<TextLayout, CellRendererError> {
    let text = if placeholder {
        state.placeholder_text.as_deref().unwrap_or("")
    } else {
        state.text.as_deref().unwrap_or("")
    };
    let mut options = TextLayoutOptions::new(
        PathPoint::new(0.0, 0.0).map_err(source)?,
        width.unwrap_or(MAX_CELL_LAYOUT_WIDTH),
        cell_font_size(state, context)?,
    );
    options.missing_glyphs = context.style.missing_glyphs;
    options.kerning = context.style.kerning;
    options.alignment = if state.align_set {
        state.alignment
    } else {
        TextLineAlignment::Start
    };
    if width.is_some() {
        options.wrap = cell_wrap_mode(state);
    }
    // Pango never refuses an overwide word or cluster: the line overflows and painting clips.
    if width.is_some() && state.ellipsize_set && state.ellipsize != TextEllipsizeMode::None {
        TextLayout::from_text_ellipsized_clipped(
            context.font.clone(),
            text,
            options,
            TextEllipsisOptions {
                mode: state.ellipsize,
                maximum_lines_per_paragraph: Some(1),
            },
        )
        .map_err(source)
    } else {
        TextLayout::from_text_clipped(context.font.clone(), text, options).map_err(source)
    }
}

// Plain text the cell font lacks shapes through the widget's text context when its font map
// falls back per character, as Pango draws such characters with another font.
fn needs_glyph_fallback(
    context: &CellRenderContext,
    text: &str,
) -> Result<bool, CellRendererError> {
    let lacking = text
        .chars()
        .any(|character| matches!(context.font.glyph_for_char(character), Ok(None)));
    if !lacking {
        return Ok(false);
    }
    let map = context.widget.effective_font_map().map_err(debug_source)?;
    Ok(map.is_some_and(|map| map.glyph_fallback().is_some()))
}

// A width-limited cell layout wraps with wrap-mode when wrap-width is set and by character
// otherwise, as GTK's layout does once a Pango width is applied.
fn cell_wrap_mode(state: &CellTextSnapshot) -> TextWrapMode {
    if state.wrap_width >= 0 {
        state.wrap_mode
    } else {
        TextWrapMode::Character
    }
}

fn text_width(layout: &CellTextLayout) -> f64 {
    match layout {
        CellTextLayout::Empty => 0.0,
        CellTextLayout::Composed { width, .. } | CellTextLayout::Frame { width, .. } => *width,
        CellTextLayout::Scalar(layout) => layout
            .lines()
            .iter()
            .map(|line| line.run().advance())
            .fold(0.0, f64::max),
        CellTextLayout::Shaped { layout, .. } => layout
            .lines()
            .iter()
            .map(|line| line.width())
            .fold(0.0, f64::max),
    }
}

fn checked_extent(value: f64) -> Result<u32, CellRendererError> {
    if !value.is_finite() || value < 0.0 || value.ceil() > f64::from(i32::MAX) {
        return Err(CellRendererError::InvalidMetrics);
    }
    Ok(value.ceil() as u32)
}

impl TextClass {
    fn resolve_fixed_height(
        &self,
        renderer: &CellRenderer,
        context: &CellRenderContext,
    ) -> Result<(), CellRendererError> {
        let state = self.state.borrow().clone();
        let Some(rows) = state.fixed_height_rows else {
            return Ok(());
        };
        let source = CellFixedHeightSource {
            font: context.font.clone(),
            description: state.rich_style.font_description_value(),
            points: state.font_size_points,
            context_size: context.style.font_size,
            scale: if state.scale_set { state.scale } else { 1.0 },
            padding: renderer.get_padding(),
            rows,
        };
        if self
            .fixed_height_source
            .borrow()
            .as_ref()
            .is_some_and(|old| old.same_source(&source))
        {
            return Ok(());
        }
        let mut sample = state.clone();
        sample.text = Some("M".to_owned());
        sample.attributes = None;
        sample.wrap_width = -1;
        sample.ellipsize_set = false;
        // GTK rounds the font's ascent plus descent to whole pixels once per row.
        let row_height = self.layout(&sample, context, None, false)?.height().round();
        let height = checked_extent(
            row_height * f64::from(rows) + f64::from(renderer.get_padding().1) * 2.0,
        )?;
        renderer.set_fixed_size(renderer.get_fixed_size().0, height as i32)?;
        self.fixed_height_source.replace(Some(source));
        Ok(())
    }
}

impl CellRendererClass for TextClass {
    fn edited(&self, renderer: &CellRenderer, event: CellEdited) {
        let subclass = self.subclass.borrow().clone();
        self.edited.emit(&event);
        if let Some(subclass) = subclass {
            subclass.edited(renderer, &event);
        }
    }

    fn get_preferred_width(
        &self,
        renderer: &CellRenderer,
        context: &CellRenderContext,
    ) -> Result<CellRequisition, CellRendererError> {
        self.resolve_fixed_height(renderer, context)?;
        let state = self.state.borrow().clone();
        let text = self.layout(&state, context, None, cell_shows_placeholder(&state))?;
        let full = text_width(&text).ceil();
        // Pango's approximate character width averages its language sample string; the cell
        // uses that width rounded to whole pixels, as PANGO_PIXELS does.
        let mut sample = state.clone();
        sample.text = Some(CELL_APPROXIMATE_WIDTH_SAMPLE.to_owned());
        sample.attributes = None;
        let sample_width = text_width(&self.layout(&sample, context, None, false)?);
        let char_width =
            (sample_width / CELL_APPROXIMATE_WIDTH_SAMPLE.chars().count() as f64).round();
        let padding = f64::from(renderer.get_padding().0) * 2.0;
        let ellipsis = state.ellipsize_set && state.ellipsize != TextEllipsizeMode::None;
        let minimum = if ellipsis || state.width_chars > 0 {
            full.min(
                char_width
                    * f64::from(state.width_chars.max(if ellipsis {
                        ELLIPSIS_MINIMUM_CHARACTERS
                    } else {
                        0
                    })),
            )
        } else if state.wrap_width >= 0 {
            full.min(f64::from(state.wrap_width))
        } else {
            full
        };
        let mut minimum = minimum;
        let mut natural = full;
        if state.width_chars > 0 {
            natural = natural.max(char_width * f64::from(state.width_chars));
        }
        if state.max_width_chars > 0 {
            let maximum = char_width * f64::from(state.max_width_chars);
            minimum = minimum.min(maximum);
            natural = natural.min(maximum);
        }
        let minimum = checked_extent(minimum + padding)?;
        Ok(CellRequisition {
            minimum,
            natural: checked_extent(natural + padding)?.max(minimum),
        })
    }

    fn get_preferred_height(
        &self,
        renderer: &CellRenderer,
        context: &CellRenderContext,
    ) -> Result<CellRequisition, CellRendererError> {
        // GTK measures the height for the renderer's minimum width.
        let minimum = self.get_preferred_width(renderer, context)?.minimum;
        self.get_preferred_height_for_width(renderer, context, minimum)
    }

    fn get_preferred_height_for_width(
        &self,
        renderer: &CellRenderer,
        context: &CellRenderContext,
        width: u32,
    ) -> Result<CellRequisition, CellRendererError> {
        self.resolve_fixed_height(renderer, context)?;
        let fixed = renderer.get_fixed_size().1;
        if fixed >= 0 {
            return Ok(CellRequisition::fixed(fixed as u32));
        }
        let state = self.state.borrow().clone();
        let (xpad, ypad) = renderer.get_padding();
        let width = f64::from(width.saturating_sub(u32::from(xpad) * 2));
        Ok(CellRequisition::fixed(checked_extent(
            self.layout(&state, context, Some(width), cell_shows_placeholder(&state))?
                .height()
                + f64::from(ypad) * 2.0,
        )?))
    }

    fn render(
        &self,
        renderer: &CellRenderer,
        context: &CellRenderContext,
        activation: &CellActivation,
    ) -> Result<CellPaint, CellRendererError> {
        let state = self.state.borrow().clone();
        let base = renderer.snapshot();
        let width = activation
            .cell_area
            .width()
            .saturating_sub(u32::from(base.xpad) * 2);
        if width == 0 || activation.cell_area.height() == 0 {
            return Ok(CellPaint::default());
        }
        let placeholder = cell_shows_placeholder(&state);
        // With wrap-width set GTK wraps at the smaller of the cell's text width and the unwrapped
        // text width; an ellipsized layout is narrowed to the space right of the offset.
        let unwrapped = self.layout(&state, context, None, placeholder)?;
        let measured = if state.wrap_width >= 0 {
            let wrap_width = f64::from(width).min(text_width(&unwrapped));
            self.layout(&state, context, Some(wrap_width), placeholder)?
        } else {
            unwrapped
        };
        let cell_height = activation
            .cell_area
            .height()
            .saturating_sub(u32::from(base.ypad) * 2);
        let content = CellDimensions {
            width: checked_extent(text_width(&measured))?.min(width),
            height: checked_extent(measured.height())?.min(cell_height),
        };
        let size = CellDimensions {
            width: content.width.saturating_add(u32::from(base.xpad) * 2),
            height: content.height.saturating_add(u32::from(base.ypad) * 2),
        };
        let (x, y) = offsets(&base, context.direction, activation.cell_area, size);
        let layout = if state.ellipsize_set && state.ellipsize != TextEllipsizeMode::None {
            let available = f64::from(width.saturating_sub(x.max(0) as u32));
            self.layout(&state, context, Some(available), placeholder)?
        } else {
            measured
        };
        // GTK subtracts the logical extents' x from the offset, so lines align inside the widest
        // line, including one that overflows the wrap width.
        let alignment_width = text_width(&layout);
        let layout = layout
            .positioned(
                PathPoint::new(
                    activation.cell_area.x() as f64 + f64::from(x) + f64::from(base.xpad),
                    activation.cell_area.y() as f64 + f64::from(y) + f64::from(base.ypad),
                )
                .map_err(source)?,
                alignment_width,
                if state.align_set {
                    state.alignment
                } else if context.direction == WidgetLayoutDirection::RightToLeft {
                    TextLineAlignment::End
                } else {
                    TextLineAlignment::Start
                },
            )
            .map_err(source)?;
        let disabled = renderer
            .get_state(context, activation.flags)
            .contains(WidgetPathState::INSENSITIVE);
        let color = if placeholder {
            cell_placeholder_color(context)?
        } else if state.foreground_set && !activation.flags.contains(CellRendererFlags::SELECTED) {
            state
                .foreground
                .to_profiled(RgbProfile::Srgb)
                .map_err(source)?
        } else if disabled {
            context.style.disabled.text
        } else if activation.flags.contains(CellRendererFlags::SELECTED) {
            context.style.active.text
        } else {
            context.style.normal.text
        };
        let mut result = CellPaint::default();
        if state.background_set
            && !activation.flags.contains(CellRendererFlags::SELECTED)
            && !activation.background_area.is_empty()
        {
            result.clipped_fills.push(
                (rectangle_fill(
                    activation.background_area,
                    state
                        .background
                        .to_profiled(RgbProfile::Srgb)
                        .map_err(source)?,
                    context.flatten,
                )?
                .with_clip(VectorClipRect::from_rect(activation.background_area).map_err(source)?))
                .into(),
            );
        }
        let foreground = CellPaint::from_fills(
            layout
                .vector_fills(
                    context.flatten,
                    color,
                    placeholder
                        || state.foreground_set
                            && !activation.flags.contains(CellRendererFlags::SELECTED),
                )
                .map_err(source)?,
        )
        .clipped(VectorClipRect::from_rect(activation.cell_area).map_err(source)?);
        result.clipped_fills.extend(foreground.clipped_fills);
        Ok(result)
    }

    fn start_editing(
        &self,
        renderer: &CellRenderer,
        _context: &CellRenderContext,
        activation: &CellActivation,
    ) -> Result<Option<CellEditable>, CellRendererError> {
        let state = self.state.borrow().clone();
        if !state.editable {
            return Ok(None);
        }
        let entry = Entry::new(state.text.as_deref().unwrap_or("")).map_err(source)?;
        entry.set_has_frame(false);
        entry
            .set_alignment(renderer.get_alignment().0)
            .map_err(source)?;
        entry.set_width_chars(DEFAULT_CELL_EDIT_WIDTH);
        entry.editable().select_region_signed(0, -1);
        entry.widget().set_visible(true).map_err(source)?;
        let editor = CellEditable::new(entry, &activation.path);
        connect_cell_text_completion(&editor, renderer);
        Ok(Some(editor))
    }

    fn automatic_property_notify(&self, name: &str) -> Option<&'static str> {
        // GTK3's ellipsize setter only notifies ellipsize-set. Its other explicit
        // policy properties notify their own names only when the value changes.
        match name {
            // GObject notifies only readable properties by itself.
            "markup" | "foreground" | "background" => None,
            "alignment"
            | "ellipsize"
            | "width-chars"
            | "max-width-chars"
            | "wrap-mode"
            | "wrap-width"
            | "single-paragraph-mode" => None,
            _ => cell_text_property_name(name),
        }
    }

    fn get_property(&self, name: &str) -> Result<Option<CellValue>, CellRendererError> {
        let state = self.state.borrow();
        if name == "font-desc" {
            return Ok(Some(CellValue::FontDescription(Some(
                state.rich_style.font_description_value(),
            ))));
        }
        if name == "font" {
            return Ok(Some(CellValue::String(Some(
                state
                    .rich_style
                    .font_description_value()
                    .to_description_string(),
            ))));
        }
        if cell_rich_property(name).is_some() {
            return Ok(Some(cell_rich_result(
                state.rich_style.get_property(name).map_err(source)?,
            )));
        }
        Ok(match name {
            "text" => Some(CellValue::String(state.text.clone())),
            "attributes" => Some(CellValue::TextRuns(state.attributes.clone())),
            "placeholder-text" => Some(CellValue::String(state.placeholder_text.clone())),
            "editable" => Some(CellValue::Bool(state.editable)),
            "editable-set" => Some(CellValue::Bool(state.editable_set)),
            "foreground-rgba" => Some(CellValue::Rgba(Some(state.foreground))),
            "foreground-gdk" => Some(CellValue::Color(Some(rgba_color(state.foreground)))),
            "foreground-set" => Some(CellValue::Bool(state.foreground_set)),
            "background-rgba" => Some(CellValue::Rgba(Some(state.background))),
            "background-gdk" => Some(CellValue::Color(Some(rgba_color(state.background)))),
            "background-set" => Some(CellValue::Bool(state.background_set)),
            "size" => Some(CellValue::I32(
                (state.font_size_points.unwrap_or(0.0) * PANGO_SCALE) as i32,
            )),
            "size-points" => Some(CellValue::F64(state.font_size_points.unwrap_or(0.0))),
            "size-set" => Some(CellValue::Bool(
                state.rich_style.is_set(TextAttributeKey::Size),
            )),
            "scale" => Some(CellValue::F64(state.scale)),
            "scale-set" => Some(CellValue::Bool(state.scale_set)),
            "rise" => Some(CellValue::I32(state.rise)),
            "rise-set" => Some(CellValue::Bool(state.rise_set)),
            "alignment" => Some(CellValue::I32(match state.alignment {
                TextLineAlignment::Start => 0,
                TextLineAlignment::Center => 1,
                TextLineAlignment::End => 2,
            })),
            "align-set" => Some(CellValue::Bool(state.align_set)),
            "ellipsize" => Some(CellValue::I32(match state.ellipsize {
                TextEllipsizeMode::None => 0,
                TextEllipsizeMode::Start => 1,
                TextEllipsizeMode::Middle => 2,
                TextEllipsizeMode::End => 3,
            })),
            "ellipsize-set" => Some(CellValue::Bool(state.ellipsize_set)),
            "width-chars" => Some(CellValue::I32(state.width_chars)),
            "max-width-chars" => Some(CellValue::I32(state.max_width_chars)),
            "wrap-width" => Some(CellValue::I32(state.wrap_width)),
            "wrap-mode" => Some(CellValue::I32(match state.wrap_mode {
                TextWrapMode::Word => 0,
                TextWrapMode::Character => 1,
                TextWrapMode::WordCharacter => 2,
                TextWrapMode::None => 1,
            })),
            "single-paragraph-mode" => Some(CellValue::Bool(state.single_paragraph_mode)),
            _ => None,
        })
    }

    fn set_property(
        &self,
        renderer: &CellRenderer,
        name: &str,
        value: CellValue,
    ) -> Result<Option<Vec<&'static str>>, CellRendererError> {
        let previous = self.state.borrow().clone();
        if let Some((key, _, _)) = cell_rich_property(name) {
            let mut next = previous.clone();
            let mut value = cell_rich_value(name, value)?;
            if name == "language" {
                if let TextTagValue::Text(language) = &mut value {
                    if let Some(language) = language {
                        *language = cell_language_tag(language);
                    }
                }
            }
            next.rich_style.set_property(name, value).map_err(source)?;
            if name.ends_with("-set")
                && matches!(
                    key,
                    TextAttributeKey::Family
                        | TextAttributeKey::Style
                        | TextAttributeKey::Variant
                        | TextAttributeKey::Weight
                        | TextAttributeKey::Stretch
                )
            {
                let enabled = next.rich_style.is_set(key);
                let font = next
                    .rich_style
                    .values
                    .font
                    .get_or_insert_with(Default::default);
                if !enabled {
                    let defaults = TextFontDescription::default();
                    match key {
                        TextAttributeKey::Family => font.family = defaults.family,
                        TextAttributeKey::Style => font.style = defaults.style,
                        TextAttributeKey::Variant => font.variant = defaults.variant,
                        TextAttributeKey::Weight => font.weight = defaults.weight,
                        TextAttributeKey::Stretch => font.stretch = defaults.stretch,
                        _ => {}
                    }
                } else if key == TextAttributeKey::Family && font.family.is_none() {
                    font.family = Some("sans".to_owned());
                }
            }
            let properties = cell_text_notification_requests(name, &previous, &next);
            self.state.replace(next);
            return Ok(Some(properties));
        }
        if matches!(name, "font" | "font-desc") {
            let description = match (name, value) {
                ("font", CellValue::String(value)) => value
                    .as_deref()
                    .map(TextFontDescriptionValue::from_string)
                    .transpose()
                    .map_err(source)?,
                ("font-desc", CellValue::FontDescription(value)) => value,
                ("font-desc", CellValue::TextStyle(TextTagValue::FontDescription(value))) => value,
                ("font-desc", CellValue::TextStyle(TextTagValue::Font(value))) => value
                    .map(TextFontDescriptionValue::from_description)
                    .transpose()
                    .map_err(source)?,
                _ => return Err(CellRendererError::InvalidValue),
            };
            let mut next = previous.clone();
            next.rich_style
                .set_font_description_value(description.as_ref())
                .map_err(source)?;
            next.font_size_points = next
                .rich_style
                .values
                .font
                .as_ref()
                .map(|font| f64::from(font.size) / PANGO_SCALE);
            let properties = cell_text_notification_requests(name, &previous, &next);
            let recalculate_fixed_height = next.fixed_height_rows.is_some();
            self.state.replace(next);
            if recalculate_fixed_height {
                self.fixed_height_source.replace(None);
            }
            return Ok(Some(properties));
        }
        let mut next = previous.clone();
        match (name, value) {
            ("text", CellValue::String(value)) => {
                next.text = value.as_deref().map(str::to_owned);
                if next.markup_set {
                    next.attributes = None;
                    next.markup_set = false;
                }
            }
            ("markup", CellValue::String(value)) => {
                let markup = value
                    .as_deref()
                    .map(crate::text_markup::TextMarkup::parse)
                    .transpose()
                    .map_err(source)?;
                next.text = markup.as_ref().map(|markup| markup.text().to_owned());
                next.attributes = markup
                    .as_ref()
                    .map(|markup| Rc::new(markup.runs().to_vec()));
                next.markup_set = true;
            }
            ("attributes", CellValue::TextRuns(value)) => {
                if value
                    .as_ref()
                    .is_some_and(|runs| runs.iter().any(|run| run.bytes.start > run.bytes.end))
                {
                    return Err(CellRendererError::InvalidValue);
                }
                next.attributes = value;
            }
            ("placeholder-text", CellValue::String(value)) => {
                next.placeholder_text = value.as_deref().map(str::to_owned);
            }
            ("editable", CellValue::Bool(value)) => {
                next.editable = value;
                next.editable_set = true;
            }
            ("editable-set", CellValue::Bool(value)) => {
                next.editable_set = value;
            }
            (
                name @ ("foreground" | "foreground-rgba" | "foreground-gdk" | "background"
                | "background-rgba" | "background-gdk"),
                value,
            ) => {
                let color = match value {
                    CellValue::String(value) if !name.contains('-') => value
                        .map(|value| GdkRgba::parse(&value))
                        .transpose()
                        .map_err(source)?,
                    CellValue::Rgba(value) if name.ends_with("-rgba") => {
                        if let Some(value) = value {
                            value.to_profiled(RgbProfile::Srgb).map_err(source)?;
                        }
                        value
                    }
                    CellValue::Color(value) if name.ends_with("-gdk") => value.map(color_rgba),
                    _ => return Err(CellRendererError::InvalidValue),
                };
                let (rgba, set) = if name.starts_with("foreground") {
                    (&mut next.foreground, &mut next.foreground_set)
                } else {
                    (&mut next.background, &mut next.background_set)
                };
                *set = color.is_some();
                if let Some(color) = color {
                    *rgba = color;
                }
            }
            ("foreground-set", CellValue::Bool(value)) => {
                next.foreground_set = value;
            }
            ("background-set", CellValue::Bool(value)) => {
                next.background_set = value;
            }
            ("size-points", CellValue::F64(value))
                if value.is_finite()
                    && value >= 0.0
                    && value * PANGO_SCALE <= f64::from(i32::MAX) =>
            {
                set_cell_font_size(&mut next, (value * PANGO_SCALE) as i32)?;
            }
            ("size", CellValue::I32(value)) if value >= 0 => {
                set_cell_font_size(&mut next, value)?;
            }
            ("size-set", CellValue::Bool(value)) => {
                if value && next.font_size_points.unwrap_or(0.0) <= 0.0 {
                    const DEFAULT_ENABLED_CELL_FONT_POINTS: i32 = 10;
                    set_cell_font_size(
                        &mut next,
                        DEFAULT_ENABLED_CELL_FONT_POINTS * crate::text_attributes::TEXT_FONT_SCALE,
                    )?;
                }
                let font = next
                    .rich_style
                    .values
                    .font
                    .get_or_insert_with(Default::default);
                font.absolute_size = false;
                if !value {
                    next.font_size_points = None;
                    font.size = 0;
                }
                next.rich_style.set_enabled(TextAttributeKey::Size, value);
            }
            ("scale", CellValue::F64(value)) if value.is_finite() && value >= 0.0 => {
                next.scale = value;
                next.scale_set = true;
            }
            ("scale-set", CellValue::Bool(value)) => {
                next.scale_set = value;
            }
            ("rise", CellValue::I32(value)) => {
                next.rise = value;
                next.rise_set = true;
            }
            ("rise-set", CellValue::Bool(value)) => {
                next.rise_set = value;
            }
            ("alignment", CellValue::I32(value @ 0..=2)) => {
                next.alignment = match value {
                    1 => TextLineAlignment::Center,
                    2 => TextLineAlignment::End,
                    _ => TextLineAlignment::Start,
                };
                next.align_set = true;
            }
            ("align-set", CellValue::Bool(value)) => {
                next.align_set = value;
            }
            ("ellipsize", CellValue::I32(value @ 0..=3)) => {
                next.ellipsize = match value {
                    1 => TextEllipsizeMode::Start,
                    2 => TextEllipsizeMode::Middle,
                    3 => TextEllipsizeMode::End,
                    _ => TextEllipsizeMode::None,
                };
                next.ellipsize_set = true;
            }
            ("ellipsize-set", CellValue::Bool(value)) => {
                next.ellipsize_set = value;
            }
            ("width-chars", CellValue::I32(value)) if value >= -1 => {
                next.width_chars = value;
            }
            ("max-width-chars", CellValue::I32(value)) if value >= -1 => {
                next.max_width_chars = value;
            }
            ("wrap-width", CellValue::I32(value)) if value >= -1 => {
                next.wrap_width = value;
            }
            ("wrap-mode", CellValue::I32(value @ 0..=2)) => {
                next.wrap_mode = match value {
                    0 => TextWrapMode::Word,
                    2 => TextWrapMode::WordCharacter,
                    _ => TextWrapMode::Character,
                };
            }
            ("single-paragraph-mode", CellValue::Bool(value)) => {
                next.single_paragraph_mode = value;
            }
            (
                "attributes" | "markup" | "font" | "font-desc" | "family" | "family-set"
                | "language" | "language-set" | "stretch" | "stretch-set" | "style" | "style-set"
                | "variant" | "variant-set" | "weight" | "weight-set" | "strikethrough"
                | "strikethrough-set" | "underline" | "underline-set",
                _,
            ) => {
                return Err(CellRendererError::Unsupported(
                    "Pango font/attribute/decorated text property".to_owned(),
                ));
            }
            _ => return Ok(None),
        }
        let properties = cell_text_notification_requests(name, &previous, &next);
        let editable = (name == "editable").then_some(next.editable);
        *self.state.borrow_mut() = next;
        if let Some(editable) = editable {
            renderer.set_property(
                "mode",
                CellValue::Mode(if editable {
                    CellRendererMode::Editable
                } else {
                    CellRendererMode::Inert
                }),
            )?;
        }
        Ok(Some(properties))
    }
}

// Stores a relative font size in Pango units, enabling the size attribute.
fn set_cell_font_size(state: &mut CellTextSnapshot, size: i32) -> Result<(), CellRendererError> {
    state.font_size_points = Some(f64::from(size) / PANGO_SCALE);
    state
        .rich_style
        .set_property("size", TextTagValue::I32(size))
        .map_err(source)?;
    if let Some(font) = state.rich_style.values.font.as_mut() {
        font.absolute_size = false;
    }
    Ok(())
}

// Text renderer properties outside the rich font/decoration attributes.
const CELL_TEXT_PROPERTIES: [&str; 32] = [
    "text",
    "markup",
    "attributes",
    "placeholder-text",
    "editable",
    "editable-set",
    "foreground",
    "foreground-gdk",
    "foreground-rgba",
    "foreground-set",
    "background",
    "background-gdk",
    "background-rgba",
    "background-set",
    "font",
    "font-desc",
    "size",
    "size-points",
    "size-set",
    "scale",
    "scale-set",
    "rise",
    "rise-set",
    "alignment",
    "align-set",
    "ellipsize",
    "ellipsize-set",
    "width-chars",
    "max-width-chars",
    "wrap-width",
    "wrap-mode",
    "single-paragraph-mode",
];

fn cell_text_property_name(name: &str) -> Option<&'static str> {
    if let Some((_, property, flag)) = cell_rich_property(name) {
        return Some(if name.ends_with("-set") {
            flag
        } else {
            property
        });
    }
    CELL_TEXT_PROPERTIES
        .into_iter()
        .find(|property| *property == name)
}

// Source requests in chronological order: auto-notify is appended, then the shared freeze queue
// deduplicates and reverses once. A surrounding model-data freeze keeps the same order.
fn cell_text_notification_requests(
    name: &str,
    previous: &CellTextSnapshot,
    next: &CellTextSnapshot,
) -> Vec<&'static str> {
    let mut requests = Vec::new();
    let old_font = previous.rich_style.font_description_value();
    let new_font = next.rich_style.font_description_value();
    let append_field = |requests: &mut Vec<&'static str>, key, property| {
        requests.push(property);
        if key == TextAttributeKey::Size {
            requests.push("size-points");
        }
    };
    match name {
        "font" | "font-desc" => {
            requests.extend(["font-desc", "font"]);
            for (key, property, _) in CELL_TEXT_FONT_FIELDS {
                if old_font.is_set(key) || new_font.is_set(key) {
                    append_field(&mut requests, key, property);
                }
            }
            for (key, _, flag) in CELL_TEXT_FONT_FIELDS {
                if old_font.is_set(key) != new_font.is_set(key) {
                    requests.push(flag);
                }
            }
        }
        "family" | "style" | "variant" | "weight" | "stretch" | "size" | "size-points" => {
            if matches!(name, "size" | "size-points") {
                requests.push(cell_text_property_name(name).expect("font size property"));
            }
            // Pinned GTK uses the intersection here, unlike bulk-description XOR.
            for (key, _, flag) in CELL_TEXT_FONT_FIELDS {
                if old_font.is_set(key) && new_font.is_set(key) {
                    requests.push(flag);
                }
            }
            requests.extend(["font-desc", "font"]);
        }
        "family-set" | "style-set" | "variant-set" | "weight-set" | "stretch-set" | "size-set" => {
            for (key, property, flag) in CELL_TEXT_FONT_FIELDS {
                if flag == name && new_font.is_set(key) {
                    // set_font_desc_fields reports only a defaulted family or size.
                    let font = previous.rich_style.values.font.as_ref();
                    let defaulted = match key {
                        TextAttributeKey::Family => font.is_none_or(|font| font.family.is_none()),
                        TextAttributeKey::Size => font.is_none_or(|font| font.size <= 0),
                        _ => false,
                    };
                    if defaulted {
                        append_field(&mut requests, key, property);
                    }
                }
            }
        }
        "foreground" | "foreground-gdk" | "foreground-rgba" => {
            if previous.foreground_set != next.foreground_set {
                requests.push("foreground-set");
            }
            if name == "foreground" {
                requests.push("foreground-gdk");
            }
        }
        "background" | "background-gdk" | "background-rgba" => {
            if previous.background_set != next.background_set {
                requests.push("background-set");
            }
            if name == "background" {
                requests.push("background-gdk");
            }
        }
        "editable" => requests.push("editable-set"),
        "scale" => requests.push("scale-set"),
        "rise" => requests.push("rise-set"),
        "language" => requests.push("language-set"),
        "strikethrough" => requests.push("strikethrough-set"),
        "underline" => requests.push("underline-set"),
        "ellipsize" => requests.push("ellipsize-set"),
        "width-chars" if previous.width_chars != next.width_chars => requests.push("width-chars"),
        "max-width-chars" if previous.max_width_chars != next.max_width_chars => {
            requests.push("max-width-chars");
        }
        "wrap-mode" if previous.wrap_mode != next.wrap_mode => requests.push("wrap-mode"),
        "wrap-width" if previous.wrap_width != next.wrap_width => requests.push("wrap-width"),
        "single-paragraph-mode" if previous.single_paragraph_mode != next.single_paragraph_mode => {
            requests.push("single-paragraph-mode");
        }
        "alignment" => {
            if previous.alignment != next.alignment {
                requests.push("alignment");
            }
            requests.push("align-set");
        }
        _ => {}
    }
    requests
}

#[derive(Clone)]
pub struct CellPacking {
    pub renderer: CellRenderer,
    pub expand: bool,
    pub pack_end: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CellAttribute {
    pub property: String,
    pub column: usize,
}

pub type CellDataFunc = Rc<dyn Fn(&CellLayout, &CellRenderer, &ColumnModel, &ColumnIter)>;

#[derive(Clone)]
struct LayoutEntry {
    packing: CellPacking,
    attributes: Vec<CellAttribute>,
    data: Option<CellDataFunc>,
}

// revision increases on every packing, attribute or data-function change so areas can
// invalidate cached geometry.
struct LayoutState {
    area: Option<crate::cell_area::WeakCellArea>,
    revision: u64,
    entries: Vec<LayoutEntry>,
}

/// Ordered renderer packing with per-renderer attribute mappings and data functions, as in
/// GtkCellLayout. Packing changes notify the bound CellArea.
#[derive(Clone)]
pub struct CellLayout {
    state: Rc<RefCell<LayoutState>>,
}

impl Default for CellLayout {
    fn default() -> Self {
        Self::new()
    }
}

impl CellLayout {
    pub fn new() -> Self {
        Self {
            state: Rc::new(RefCell::new(LayoutState {
                area: None,
                revision: 0,
                entries: Vec::new(),
            })),
        }
    }

    pub(crate) fn shares_layout_with(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.state, &other.state)
    }

    pub fn get_area(&self) -> Option<crate::cell_area::CellArea> {
        self.state
            .borrow()
            .area
            .as_ref()
            .and_then(crate::cell_area::WeakCellArea::upgrade)
    }

    pub(crate) fn bind_area(
        &self,
        area: crate::cell_area::WeakCellArea,
    ) -> Result<(), CellRendererError> {
        if self.get_area().is_some() {
            return Err(CellRendererError::InvalidValue);
        }
        self.state.borrow_mut().area = Some(area);
        Ok(())
    }

    pub(crate) fn remove_renderer(&self, renderer: &CellRenderer) -> Result<(), CellRendererError> {
        let retired = {
            let mut state = self.state.borrow_mut();
            let index = state
                .entries
                .iter()
                .position(|entry| entry.packing.renderer.id() == renderer.id())
                .ok_or(CellRendererError::InvalidValue)?;
            state.revision = state.revision.wrapping_add(1);
            state.entries.remove(index)
        };
        drop(retired);
        self.area_layout_changed()
    }

    pub(crate) fn set_renderer_packing(
        &self,
        renderer: &CellRenderer,
        expand: bool,
        pack_end: bool,
    ) -> Result<(), CellRendererError> {
        self.edit_entry(renderer, |entry| {
            entry.packing.expand = expand;
            entry.packing.pack_end = pack_end;
        })?;
        self.area_layout_changed()
    }

    fn area_layout_changed(&self) -> Result<(), CellRendererError> {
        if let Some(area) = self.get_area() {
            area.layout_changed().map_err(source)?;
        }
        Ok(())
    }

    pub fn get_cells(&self) -> Vec<CellRenderer> {
        self.state
            .borrow()
            .entries
            .iter()
            .map(|entry| entry.packing.renderer.clone())
            .collect()
    }

    pub fn pack_start(
        &self,
        renderer: &CellRenderer,
        expand: bool,
    ) -> Result<(), CellRendererError> {
        self.pack(renderer, expand, false)
    }

    pub fn pack_end(&self, renderer: &CellRenderer, expand: bool) -> Result<(), CellRendererError> {
        self.pack(renderer, expand, true)
    }

    fn pack(
        &self,
        renderer: &CellRenderer,
        expand: bool,
        pack_end: bool,
    ) -> Result<(), CellRendererError> {
        let mut state = self.state.borrow_mut();
        if state
            .entries
            .iter()
            .any(|entry| entry.packing.renderer.id() == renderer.id())
        {
            return Err(CellRendererError::InvalidValue);
        }
        state.revision = state.revision.wrapping_add(1);
        state.entries.push(LayoutEntry {
            packing: CellPacking {
                renderer: renderer.clone(),
                expand,
                pack_end,
            },
            attributes: Vec::new(),
            data: None,
        });
        drop(state);
        self.area_layout_changed()
    }

    pub fn clear(&self) -> Result<(), CellRendererError> {
        let previous = {
            let mut state = self.state.borrow_mut();
            if state.entries.is_empty() {
                return Ok(());
            }
            state.revision = state.revision.wrapping_add(1);
            std::mem::take(&mut state.entries)
        };
        drop(previous);
        self.area_layout_changed()
    }

    pub fn reorder(
        &self,
        renderer: &CellRenderer,
        position: usize,
    ) -> Result<(), CellRendererError> {
        let mut state = self.state.borrow_mut();
        let old = state
            .entries
            .iter()
            .position(|entry| entry.packing.renderer.id() == renderer.id())
            .ok_or(CellRendererError::InvalidValue)?;
        // g_list_insert past the end appends: the cell moves last.
        let position = position.min(state.entries.len() - 1);
        if position == old {
            return Ok(());
        }
        state.revision = state.revision.wrapping_add(1);
        let entry = state.entries.remove(old);
        state.entries.insert(position, entry);
        drop(state);
        self.area_layout_changed()
    }

    pub fn add_attribute(
        &self,
        renderer: &CellRenderer,
        property: &str,
        column: usize,
    ) -> Result<(), CellRendererError> {
        validate_attribute(renderer, property)?;
        self.edit_entry(renderer, |entry| {
            entry.attributes.push(CellAttribute {
                property: property.to_owned(),
                column,
            });
        })
    }

    pub fn clear_attributes(&self, renderer: &CellRenderer) -> Result<(), CellRendererError> {
        self.edit_entry(renderer, |entry| entry.attributes.clear())
    }

    pub fn set_attributes(
        &self,
        renderer: &CellRenderer,
        attributes: &[CellAttribute],
    ) -> Result<(), CellRendererError> {
        for attribute in attributes {
            validate_attribute(renderer, &attribute.property)?;
        }
        self.edit_entry(renderer, |entry| entry.attributes = attributes.to_vec())
    }

    pub fn set_cell_data_func(
        &self,
        renderer: &CellRenderer,
        callback: Option<CellDataFunc>,
    ) -> Result<(), CellRendererError> {
        let mut previous = None;
        self.edit_entry(renderer, |entry| {
            previous = std::mem::replace(&mut entry.data, callback)
        })?;
        drop(previous);
        Ok(())
    }

    pub fn revision(&self) -> u64 {
        self.state.borrow().revision
    }

    pub fn entries(&self) -> Vec<CellPacking> {
        self.state
            .borrow()
            .entries
            .iter()
            .map(|entry| entry.packing.clone())
            .collect()
    }

    pub fn attributes(
        &self,
        renderer: &CellRenderer,
    ) -> Result<Vec<CellAttribute>, CellRendererError> {
        Ok(self
            .state
            .borrow()
            .entries
            .iter()
            .find(|entry| entry.packing.renderer.id() == renderer.id())
            .ok_or(CellRendererError::InvalidValue)?
            .attributes
            .clone())
    }

    fn edit_entry(
        &self,
        renderer: &CellRenderer,
        edit: impl FnOnce(&mut LayoutEntry),
    ) -> Result<(), CellRendererError> {
        let mut state = self.state.borrow_mut();
        let entry = state
            .entries
            .iter_mut()
            .find(|entry| entry.packing.renderer.id() == renderer.id())
            .ok_or(CellRendererError::InvalidValue)?;
        edit(entry);
        state.revision = state.revision.wrapping_add(1);
        Ok(())
    }

    /// Row values are captured before any renderer changes, then applied in packing order with
    /// each renderer's notifications batched; data callbacks run last per cell.
    pub fn apply_attributes(
        &self,
        model: &ColumnModel,
        iter: &ColumnIter,
        is_expander: bool,
        is_expanded: bool,
    ) -> Result<(), CellRendererError> {
        let entries = self.state.borrow().entries.clone();
        let mut rows = Vec::with_capacity(entries.len());
        for entry in &entries {
            let mut row = Vec::with_capacity(entry.attributes.len());
            for attribute in &entry.attributes {
                let raw = model.get_value(iter, attribute.column).map_err(source)?;
                let value = column_value(raw.clone())?;
                row.push((attribute.property.as_str(), value, raw));
            }
            rows.push(row);
        }
        for (entry, row) in entries.iter().zip(rows) {
            let renderer = &entry.packing.renderer;
            let _frozen = renderer.freeze_notifications();
            renderer.set_property("is-expander", CellValue::Bool(is_expander))?;
            renderer.set_property("is-expanded", CellValue::Bool(is_expanded))?;
            for (property, value, raw) in row {
                // g_object_set_property transforms a number or boolean column for a string
                // property with GLib's value transforms ("7", "TRUE").
                let value = match (&value, renderer.get_property(property)) {
                    (CellValue::String(_), _) => value,
                    (_, Ok(CellValue::String(_))) => model
                        .transform_to_string(&raw)
                        .map_or(value, CellValue::String),
                    _ => value,
                };
                let value = renderer.model_property_value(property, &value)?;
                renderer.set_property(property, value)?;
            }
            if let Some(callback) = &entry.data {
                callback(self, renderer, model, iter);
            }
        }
        Ok(())
    }
}

fn validate_attribute(renderer: &CellRenderer, property: &str) -> Result<(), CellRendererError> {
    if property.is_empty() || property == "editing" {
        return Err(CellRendererError::InvalidValue);
    }
    if matches!(
        property,
        "cell-background" | "foreground" | "background" | "markup"
    ) {
        return Ok(());
    }
    renderer.get_property(property)?;
    Ok(())
}

fn column_value(value: ColumnValue) -> Result<CellValue, CellRendererError> {
    Ok(match value {
        ColumnValue::Bool(value) => CellValue::Bool(value),
        ColumnValue::I32(value) => CellValue::I32(value),
        ColumnValue::U32(value) => CellValue::U32(value),
        ColumnValue::I8(value) => CellValue::I32(i32::from(value)),
        ColumnValue::U8(value) => CellValue::U32(u32::from(value)),
        ColumnValue::F32(value) => CellValue::F32(value),
        ColumnValue::F64(value) => CellValue::F64(value),
        ColumnValue::String(value) => CellValue::String(value),
        ColumnValue::Enumeration { value, .. } => CellValue::I32(value),
        ColumnValue::Boxed {
            value: Some(value), ..
        } => {
            if let Some(value) = value.downcast_ref::<GdkRgba>() {
                CellValue::Rgba(Some(*value))
            } else if let Some(value) = value.downcast_ref::<GdkColor>() {
                CellValue::Color(Some(*value))
            } else if let Some(value) = value.downcast_ref::<TextFontDescriptionValue>() {
                CellValue::FontDescription(Some(value.clone()))
            } else if let Some(value) = value.downcast_ref::<TextFontDescription>() {
                CellValue::TextStyle(TextTagValue::Font(Some(value.clone())))
            } else if let Some(value) = value.downcast_ref::<CellValue>() {
                value.clone()
            } else if let Some(value) = value.downcast_ref::<Arc<crate::image::ImagePixels>>() {
                CellValue::Resource(CellResource::Pixels(Some(value.clone())))
            } else {
                return Err(CellRendererError::Unsupported(
                    "boxed cell model attribute".to_owned(),
                ));
            }
        }
        ColumnValue::Object { type_, value }
            if type_ == Some(std::any::TypeId::of::<Arc<crate::image::ImageGicon>>())
                || value.as_ref().is_some_and(|value| {
                    value
                        .downcast_ref::<Arc<crate::image::ImageGicon>>()
                        .is_some()
                }) =>
        {
            let icon = value
                .as_ref()
                .map(|value| {
                    value
                        .downcast_ref::<Arc<crate::image::ImageGicon>>()
                        .cloned()
                        .ok_or_else(|| {
                            CellRendererError::Unsupported(
                                "non-icon object cell attribute".to_owned(),
                            )
                        })
                })
                .transpose()?;
            CellValue::Resource(CellResource::Gicon(icon))
        }
        ColumnValue::Object { value, .. } => {
            let pixels = value
                .as_ref()
                .map(|value| {
                    value
                        .downcast_ref::<Arc<crate::image::ImagePixels>>()
                        .cloned()
                        .ok_or_else(|| {
                            CellRendererError::Unsupported(
                                "non-pixel object cell attribute".to_owned(),
                            )
                        })
                })
                .transpose()?;
            CellValue::Resource(CellResource::Pixels(pixels))
        }
        ColumnValue::Boxed { type_, value: None }
            if type_ == std::any::TypeId::of::<TextFontDescriptionValue>() =>
        {
            CellValue::FontDescription(None)
        }
        ColumnValue::Boxed { type_, value: None }
            if type_ == std::any::TypeId::of::<TextFontDescription>() =>
        {
            CellValue::TextStyle(TextTagValue::Font(None))
        }
        ColumnValue::Boxed { type_, value: None }
            if type_ == std::any::TypeId::of::<Arc<crate::image::ImagePixels>>() =>
        {
            CellValue::Resource(CellResource::Pixels(None))
        }
        _ => {
            return Err(CellRendererError::Unsupported(
                "cell model value conversion".to_owned(),
            ));
        }
    })
}

const CELL_PERCENT_MAX: i32 = 100;
const CELL_PROGRESS_ACTIVITY_DIVISOR: i64 = 5;
const CELL_PROGRESS_ACTIVITY_CYCLE: i64 = 24;
const CELL_PROGRESS_ACTIVITY_HALF: i64 = 12;
const CELL_PROGRESS_ACTIVITY_TRAVEL: i64 = 15;
const CELL_PROGRESS_MIN_ACTIVITY_WIDTH: i64 = 2;
const CELL_SPINNER_CYCLE_STEPS: u64 = 12;

#[derive(Clone, Debug, PartialEq)]
pub struct CellProgressSnapshot {
    pub value: i32,
    pub pulse: i32,
    pub text: Option<String>,
    pub label: Option<String>,
    pub text_xalign: f32,
    pub text_yalign: f32,
    pub inverted: bool,
    pub orientation: crate::box_layout::BoxOrientation,
}

struct ProgressClass(RefCell<CellProgressSnapshot>);

#[derive(Clone)]
pub struct CellRendererProgress {
    renderer: CellRenderer,
    class: Rc<ProgressClass>,
}

impl Default for CellRendererProgress {
    fn default() -> Self {
        Self::new()
    }
}

impl CellRendererProgress {
    pub fn new() -> Self {
        let class = Rc::new(ProgressClass(RefCell::new(CellProgressSnapshot {
            value: 0,
            pulse: -1,
            text: None,
            label: None,
            text_xalign: DEFAULT_CELL_ALIGNMENT,
            text_yalign: DEFAULT_CELL_ALIGNMENT,
            inverted: false,
            orientation: crate::box_layout::BoxOrientation::Horizontal,
        })));
        let renderer = CellRenderer::new(class.clone());
        Self { renderer, class }
    }

    pub fn renderer(&self) -> CellRenderer {
        self.renderer.clone()
    }

    pub fn snapshot(&self) -> CellProgressSnapshot {
        self.class.0.borrow().clone()
    }
}

fn cell_progress_percentage(value: i32) -> String {
    format!("{value}\u{200a}%")
}

fn progress_label(state: &mut CellProgressSnapshot) {
    state.label = state
        .text
        .clone()
        .or_else(|| (state.pulse < 0).then(|| cell_progress_percentage(state.value)));
}

fn cell_plain_text(
    text: &str,
    xalign: f32,
    yalign: f32,
) -> Result<CellRendererText, CellRendererError> {
    let text_cell = CellRendererText::new();
    text_cell.set_text(Some(text))?;
    text_cell.renderer.set_padding(0, 0)?;
    text_cell.renderer.set_alignment(xalign, yalign)?;
    Ok(text_cell)
}

fn cell_offset_origin(origin: i64, offset: i64, padding: u16) -> Result<i64, CellRendererError> {
    origin
        .checked_add(offset)
        .and_then(|value| value.checked_add(i64::from(padding)))
        .ok_or(CellRendererError::InvalidMetrics)
}

fn cell_content_bounds(
    renderer: &CellRenderer,
    area: PixelRect,
) -> Result<PixelRect, CellRendererError> {
    let (xpad, ypad) = renderer.get_padding();
    PixelRect::new(
        area.x()
            .checked_add(i64::from(xpad))
            .ok_or(CellRendererError::InvalidMetrics)?,
        area.y()
            .checked_add(i64::from(ypad))
            .ok_or(CellRendererError::InvalidMetrics)?,
        area.width().saturating_sub(u32::from(xpad) * 2),
        area.height().saturating_sub(u32::from(ypad) * 2),
    )
    .map_err(source)
}

impl CellRendererClass for ProgressClass {
    fn automatic_property_notify(&self, name: &str) -> Option<&'static str> {
        match name {
            "text" => Some("text"),
            "text-xalign" => Some("text-xalign"),
            "text-yalign" => Some("text-yalign"),
            _ => None,
        }
    }

    fn get_size(
        &self,
        renderer: &CellRenderer,
        context: &CellRenderContext,
    ) -> Result<CellDimensions, CellRendererError> {
        let state = self.0.borrow().clone();
        let label = cell_plain_text(
            state.label.as_deref().unwrap_or(""),
            state.text_xalign,
            state.text_yalign,
        )?;
        let mut request = label.class.get_preferred_width(&label.renderer, context)?;
        let mut height = label.class.get_preferred_height(&label.renderer, context)?;
        let minimum = cell_plain_text(
            &cell_progress_percentage(CELL_PERCENT_MAX),
            state.text_xalign,
            state.text_yalign,
        )?;
        request.natural = request.natural.max(
            minimum
                .class
                .get_preferred_width(&minimum.renderer, context)?
                .natural,
        );
        height.natural = height.natural.max(
            minimum
                .class
                .get_preferred_height(&minimum.renderer, context)?
                .natural,
        );
        let (xpad, ypad) = renderer.get_padding();
        Ok(CellDimensions {
            width: request
                .natural
                .checked_add(u32::from(xpad) * 2)
                .ok_or(CellRendererError::InvalidMetrics)?,
            height: height
                .natural
                .checked_add(u32::from(ypad) * 2)
                .ok_or(CellRendererError::InvalidMetrics)?,
        })
    }

    fn render(
        &self,
        renderer: &CellRenderer,
        context: &CellRenderContext,
        activation: &CellActivation,
    ) -> Result<CellPaint, CellRendererError> {
        let state = self.0.borrow().clone();
        let area = cell_content_bounds(renderer, activation.cell_area)?;
        if area.is_empty() {
            return Ok(CellPaint::default());
        }
        let sensitive = !context.state.contains(WidgetPathState::INSENSITIVE);
        let normal = if sensitive {
            context.style.normal
        } else {
            context.style.disabled
        };
        let active = if sensitive {
            context.style.active
        } else {
            context.style.active_disabled
        };
        let mut paint = CellPaint::from_fills(vec![rectangle_fill(
            area,
            normal.background,
            context.flatten,
        )?]);
        let horizontal = state.orientation == crate::box_layout::BoxOrientation::Horizontal;
        let full = i64::from(if horizontal {
            area.width()
        } else {
            area.height()
        });
        let reversed = if horizontal {
            state.inverted ^ (context.direction == WidgetLayoutDirection::RightToLeft)
        } else {
            state.inverted
        };
        let size = match state.pulse {
            -1 => full * i64::from(state.value) / i64::from(CELL_PERCENT_MAX),
            0 => 0,
            i32::MAX => full,
            _ => (full / CELL_PROGRESS_ACTIVITY_DIVISOR).max(CELL_PROGRESS_MIN_ACTIVITY_WIDTH),
        };
        let position = if state.pulse <= 0 || state.pulse == i32::MAX {
            if reversed { full - size } else { 0 }
        } else {
            let offset = (i64::from(state.pulse)
                + if reversed {
                    CELL_PROGRESS_ACTIVITY_HALF
                } else {
                    0
                })
                % CELL_PROGRESS_ACTIVITY_CYCLE;
            let offset = if offset > CELL_PROGRESS_ACTIVITY_HALF {
                CELL_PROGRESS_ACTIVITY_CYCLE - offset
            } else {
                offset
            };
            full * offset / CELL_PROGRESS_ACTIVITY_TRAVEL
        };
        let bar = if horizontal {
            PixelRect::new(
                area.x()
                    .checked_add(position)
                    .ok_or(CellRendererError::InvalidMetrics)?,
                area.y(),
                size as u32,
                area.height(),
            )
        } else {
            PixelRect::new(
                area.x(),
                area.y()
                    .checked_add(position)
                    .ok_or(CellRendererError::InvalidMetrics)?,
                area.width(),
                size as u32,
            )
        }
        .map_err(source)?;
        if !bar.is_empty() {
            paint.clipped_fills.push(
                (rectangle_fill(bar, active.background, context.flatten)?
                    .with_clip(VectorClipRect::from_rect(area).map_err(source)?))
                .into(),
            );
        }
        if let Some(label) = state.label.as_deref() {
            let label = cell_plain_text(label, state.text_xalign, state.text_yalign)?;
            let request = CellActivation {
                event: activation.event.clone(),
                path: activation.path.clone(),
                background_area: area,
                cell_area: area,
                flags: activation.flags,
            };
            let mut style = context.clone();
            style.style.normal.text = normal.text;
            style.style.disabled.text = normal.text;
            style.style.active.text = normal.text;
            style.style.active_disabled.text = normal.text;
            let text = label.class.render(&label.renderer, &style, &request)?;
            if let Some(bar_clip) = bar.intersection(area) {
                let ordinary = if horizontal {
                    [
                        PixelRect::new(
                            area.x(),
                            area.y(),
                            (bar_clip.x() - area.x()) as u32,
                            area.height(),
                        ),
                        PixelRect::new(
                            bar_clip.right(),
                            area.y(),
                            (area.right() - bar_clip.right()) as u32,
                            area.height(),
                        ),
                    ]
                } else {
                    [
                        PixelRect::new(
                            area.x(),
                            area.y(),
                            area.width(),
                            (bar_clip.y() - area.y()) as u32,
                        ),
                        PixelRect::new(
                            area.x(),
                            bar_clip.bottom(),
                            area.width(),
                            (area.bottom() - bar_clip.bottom()) as u32,
                        ),
                    ]
                };
                for clip in ordinary {
                    let clip = clip.map_err(source)?;
                    if !clip.is_empty() {
                        let clip = VectorClipRect::from_rect(clip).map_err(source)?;
                        paint
                            .clipped_fills
                            .extend(text.clone().clipped(clip).clipped_fills);
                    }
                }
                let bar_clip = VectorClipRect::from_rect(bar_clip).map_err(source)?;
                let mut active_style = style.clone();
                active_style.style.normal.text = active.text;
                active_style.style.disabled.text = active.text;
                active_style.style.active.text = active.text;
                active_style.style.active_disabled.text = active.text;
                let active_text = label
                    .class
                    .render(&label.renderer, &active_style, &request)?;
                paint
                    .clipped_fills
                    .extend(active_text.clipped(bar_clip).clipped_fills);
            } else {
                paint.clipped_fills.extend(text.clipped_fills);
            }
        }
        Ok(paint.clipped(VectorClipRect::from_rect(area).map_err(source)?))
    }

    fn get_property(&self, name: &str) -> Result<Option<CellValue>, CellRendererError> {
        let state = self.0.borrow();
        Ok(match name {
            "value" => Some(CellValue::I32(state.value)),
            "pulse" => Some(CellValue::I32(state.pulse)),
            "text" => Some(CellValue::String(state.text.clone())),
            "text-xalign" => Some(CellValue::F32(state.text_xalign)),
            "text-yalign" => Some(CellValue::F32(state.text_yalign)),
            "inverted" => Some(CellValue::Bool(state.inverted)),
            "orientation" => Some(CellValue::I32(
                if state.orientation == crate::box_layout::BoxOrientation::Horizontal {
                    0
                } else {
                    1
                },
            )),
            _ => None,
        })
    }

    fn set_property(
        &self,
        _renderer: &CellRenderer,
        name: &str,
        value: CellValue,
    ) -> Result<Option<Vec<&'static str>>, CellRendererError> {
        let state = &mut *self.0.borrow_mut();
        let properties = match (name, value) {
            ("value", CellValue::I32(value)) if (0..=CELL_PERCENT_MAX).contains(&value) => {
                update(&mut state.value, value, "value")
            }
            ("pulse", CellValue::I32(value)) if value >= -1 => {
                update(&mut state.pulse, value, "pulse")
            }
            ("text", CellValue::String(value)) => {
                state.text = value;
                vec!["text"]
            }
            ("text-xalign", CellValue::F32(value))
                if value.is_finite() && (0.0..=1.0).contains(&value) =>
            {
                state.text_xalign = value;
                vec!["text-xalign"]
            }
            ("text-yalign", CellValue::F32(value))
                if value.is_finite() && (0.0..=1.0).contains(&value) =>
            {
                state.text_yalign = value;
                vec!["text-yalign"]
            }
            ("inverted", CellValue::Bool(value)) => update(&mut state.inverted, value, "inverted"),
            ("orientation", CellValue::I32(value @ 0..=1)) => {
                let value = if value == 0 {
                    crate::box_layout::BoxOrientation::Horizontal
                } else {
                    crate::box_layout::BoxOrientation::Vertical
                };
                update(&mut state.orientation, value, "orientation")
            }
            (
                "value" | "pulse" | "text" | "text-xalign" | "text-yalign" | "inverted"
                | "orientation",
                _,
            ) => return Err(CellRendererError::InvalidValue),
            _ => return Ok(None),
        };
        progress_label(state);
        Ok(Some(properties))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CellSpinnerSnapshot {
    pub active: bool,
    pub pulse: u32,
    pub size: crate::icon_set::IconSize,
}

struct SpinnerCellClass {
    state: Cell<CellSpinnerSnapshot>,
    sizes: crate::icon_set::IconSizes,
}

#[derive(Clone)]
pub struct CellRendererSpinner {
    renderer: CellRenderer,
    class: Rc<SpinnerCellClass>,
}

impl Default for CellRendererSpinner {
    fn default() -> Self {
        Self::new()
    }
}

impl CellRendererSpinner {
    pub fn new() -> Self {
        let class = Rc::new(SpinnerCellClass {
            state: Cell::new(CellSpinnerSnapshot {
                active: false,
                pulse: 0,
                size: crate::icon_set::IconSize::MENU,
            }),
            sizes: crate::icon_set::IconSizes::new(),
        });
        Self {
            renderer: CellRenderer::new(class.clone()),
            class,
        }
    }

    pub fn renderer(&self) -> CellRenderer {
        self.renderer.clone()
    }

    pub fn snapshot(&self) -> CellSpinnerSnapshot {
        self.class.state.get()
    }

    pub fn icon_sizes(&self) -> crate::icon_set::IconSizes {
        self.class.sizes.clone()
    }
}

impl CellRendererClass for SpinnerCellClass {
    fn get_size(
        &self,
        renderer: &CellRenderer,
        _context: &CellRenderContext,
    ) -> Result<CellDimensions, CellRendererError> {
        let (width, height) = self
            .sizes
            .lookup(self.state.get().size)
            .ok_or(CellRendererError::InvalidMetrics)?;
        let (xpad, ypad) = renderer.get_padding();
        Ok(CellDimensions {
            width: width.max(0) as u32 + u32::from(xpad) * 2,
            height: height.max(0) as u32 + u32::from(ypad) * 2,
        })
    }

    fn render(
        &self,
        renderer: &CellRenderer,
        context: &CellRenderContext,
        activation: &CellActivation,
    ) -> Result<CellPaint, CellRendererError> {
        let state = self.state.get();
        if !state.active {
            return Ok(CellPaint::default());
        }
        let size = self.get_size(renderer, context)?;
        let (x, y) = offsets(
            &renderer.snapshot(),
            context.direction,
            activation.cell_area,
            size,
        );
        let (xpad, ypad) = renderer.get_padding();
        let bounds = PixelRect::new(
            cell_offset_origin(activation.cell_area.x(), i64::from(x), xpad)?,
            cell_offset_origin(activation.cell_area.y(), i64::from(y), ypad)?,
            size.width.saturating_sub(u32::from(xpad) * 2),
            size.height.saturating_sub(u32::from(ypad) * 2),
        )
        .map_err(source)?;
        let spinner = crate::spinner::Spinner::new();
        spinner.widget().set_visible(true).map_err(source)?;
        spinner.start().map_err(source)?;
        let identity = spinner
            .animation_id()
            .ok_or(CellRendererError::InvalidMetrics)?;
        let phase = u64::from(state.pulse) % CELL_SPINNER_CYCLE_STEPS;
        spinner.advance_frame(identity, 0).map_err(source)?;
        spinner
            .advance_frame(
                identity,
                phase * crate::spinner::DEFAULT_SPINNER_PERIOD_NS / CELL_SPINNER_CYCLE_STEPS,
            )
            .map_err(source)?;
        let geometry = spinner
            .allocate(bounds, crate::spinner::SpinnerLayoutMetrics::unstyled())
            .map_err(source)?;
        let color = if context.state.contains(WidgetPathState::INSENSITIVE) {
            context.style.disabled.text
        } else {
            context.style.normal.text
        };
        let fills = geometry
            .primitives(context.flatten)
            .map_err(source)?
            .into_iter()
            .map(|primitive| {
                Ok(VectorFill {
                    path: primitive.path,
                    color: ProfiledColor::new(
                        color.channels(),
                        color.alpha() * primitive.opacity,
                        color.profile(),
                    )
                    .map_err(source)?,
                    rule: PathFillRule::NonZero,
                })
            })
            .collect::<Result<Vec<_>, CellRendererError>>()?;
        Ok(CellPaint::from_fills(fills))
    }

    fn get_property(&self, name: &str) -> Result<Option<CellValue>, CellRendererError> {
        let state = self.state.get();
        Ok(match name {
            "active" => Some(CellValue::Bool(state.active)),
            "pulse" => Some(CellValue::U32(state.pulse)),
            "size" => Some(CellValue::I32(state.size.0)),
            _ => None,
        })
    }

    fn set_property(
        &self,
        _renderer: &CellRenderer,
        name: &str,
        value: CellValue,
    ) -> Result<Option<Vec<&'static str>>, CellRendererError> {
        let mut state = self.state.get();
        let properties = match (name, value) {
            ("active", CellValue::Bool(value)) => update(&mut state.active, value, "active"),
            ("pulse", CellValue::U32(value)) => update(&mut state.pulse, value, "pulse"),
            ("size", CellValue::I32(value)) if value >= 0 => {
                update(&mut state.size, crate::icon_set::IconSize(value), "size")
            }
            ("active" | "pulse" | "size", _) => return Err(CellRendererError::InvalidValue),
            _ => return Ok(None),
        };
        self.state.set(state);
        Ok(Some(properties))
    }
}

// Accel, combo and spin renderers measure, draw and report edits through their text renderer.
macro_rules! text_cell_delegates {
    () => {
        fn get_preferred_width(
            &self,
            renderer: &CellRenderer,
            context: &CellRenderContext,
        ) -> Result<CellRequisition, CellRendererError> {
            self.text.class.get_preferred_width(renderer, context)
        }

        fn get_preferred_height(
            &self,
            renderer: &CellRenderer,
            context: &CellRenderContext,
        ) -> Result<CellRequisition, CellRendererError> {
            self.text.class.get_preferred_height(renderer, context)
        }

        fn get_preferred_height_for_width(
            &self,
            renderer: &CellRenderer,
            context: &CellRenderContext,
            width: u32,
        ) -> Result<CellRequisition, CellRendererError> {
            self.text
                .class
                .get_preferred_height_for_width(renderer, context, width)
        }

        fn render(
            &self,
            renderer: &CellRenderer,
            context: &CellRenderContext,
            activation: &CellActivation,
        ) -> Result<CellPaint, CellRendererError> {
            self.text.class.render(renderer, context, activation)
        }

        fn edited(&self, renderer: &CellRenderer, event: CellEdited) {
            self.text.class.edited(renderer, event)
        }
    };
}

const CELL_KEY_ESCAPE: u32 = 0xff1b;
const CELL_KEY_UP: u32 = 0xff52;
const CELL_KEY_DOWN: u32 = 0xff54;
const CELL_KEY_BACKSPACE: u32 = 0xff08;
const CELL_FIRST_MODIFIER_KEY: u32 = 0xffe1;
const CELL_LAST_MODIFIER_KEY: u32 = 0xffee;
const CELL_ACCEL_DECLARED_MODIFIER_BITS: u32 = i32::MAX as u32;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CellAccelMode {
    #[default]
    Gtk,
    Other,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CellAccelSnapshot {
    pub keyval: u32,
    pub modifiers: u32,
    pub keycode: u32,
    pub mode: CellAccelMode,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CellAccelEdited {
    pub path: String,
    pub keyval: u32,
    pub modifiers: u32,
    pub keycode: u32,
}

pub trait CellAccelClass {
    fn accel_edited(&self, _renderer: &CellRenderer, _event: &CellAccelEdited) {}

    fn accel_cleared(&self, _renderer: &CellRenderer, _path: &str) {}
}

struct AccelClass {
    state: Cell<CellAccelSnapshot>,
    text: CellRendererText,
    edited: Signal<CellAccelEdited>,
    cleared: Signal<String>,
    subclass: RefCell<Option<Rc<dyn CellAccelClass>>>,
    weak: Weak<AccelClass>,
    keymap_environment: RefCell<Option<crate::gdk_desktop::GdkNativeDisplayManager>>,
}

#[derive(Clone)]
pub struct CellRendererAccel {
    renderer: CellRenderer,
    class: Rc<AccelClass>,
}

impl Default for CellRendererAccel {
    fn default() -> Self {
        Self::new()
    }
}

impl CellRendererAccel {
    pub fn new() -> Self {
        let class = Rc::new_cyclic(|weak| AccelClass {
            state: Cell::new(CellAccelSnapshot::default()),
            text: CellRendererText::new(),
            edited: Signal::new(),
            cleared: Signal::new(),
            subclass: RefCell::new(None),
            weak: weak.clone(),
            keymap_environment: RefCell::new(None),
        });
        class
            .text
            .set_text(Some("Disabled"))
            .expect("built-in accelerator caption");
        let renderer = CellRenderer::new(class.clone());
        apply_text_cell_defaults(&renderer);
        Self { renderer, class }
    }

    pub fn renderer(&self) -> CellRenderer {
        self.renderer.clone()
    }

    pub fn snapshot(&self) -> CellAccelSnapshot {
        self.class.state.get()
    }

    // Other-mode captions consult the environment's current default keymap on
    // each changed key/modifier/code write. Rebinding alone preserves the caption.
    pub fn set_keymap_environment(
        &self,
        environment: Option<&crate::gdk_desktop::GdkNativeDisplayManager>,
    ) {
        let retired = self.class.keymap_environment.replace(environment.cloned());
        drop(retired);
    }

    pub fn set_class(&self, class: Option<Rc<dyn CellAccelClass>>) {
        let old = self.class.subclass.replace(class);
        drop(old);
    }

    pub fn connect_accel_edited(&self, callback: impl Fn(&CellAccelEdited) + 'static) -> HandlerId {
        self.class.edited.connect(callback)
    }

    pub fn connect_accel_cleared(&self, callback: impl Fn(&String) + 'static) -> HandlerId {
        self.class.cleared.connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.class.edited.disconnect(handler) || self.class.cleared.disconnect(handler)
    }
}

impl AccelClass {
    fn label(&self, state: CellAccelSnapshot) -> Result<String, CellRendererError> {
        if state.keyval == 0 && state.keycode == 0 {
            return Ok("Disabled".to_owned());
        }
        let key = crate::accelerator::AcceleratorKey {
            keyval: state.keyval,
            modifiers: state.modifiers,
        };
        if state.mode == CellAccelMode::Gtk && !crate::accelerator::accelerator_valid(key) {
            return Ok("Invalid".to_owned());
        }
        if state.mode == CellAccelMode::Gtk {
            return Ok(crate::accelerator::accelerator_get_label(key));
        }
        let environment = self.keymap_environment.borrow().clone();
        let display = environment
            .as_ref()
            .and_then(|environment| environment.get_default_display())
            .ok_or_else(|| {
                CellRendererError::Keymap(Rc::new(
                    crate::gdk_keymap::GdkKeymapError::NoDefaultDisplay,
                ))
            })?;
        let keymap = display
            .get_prepared_keymap()
            .map_err(CellRendererError::Keymap)?
            .ok_or_else(|| {
                CellRendererError::Unsupported("default keymap has not been prepared".to_owned())
            })?;
        Ok(crate::accelerator::accelerator_get_label_with_keycode(
            key,
            state.keycode,
            &keymap,
        ))
    }

    // Grabs one accelerator: modifier-only keys wait, unmodified Escape cancels, unmodified
    // Backspace clears, invalid GTK accelerators are ignored. Keys are consumed while editing.
    fn capture(
        &self,
        renderer: &CellRenderer,
        editor: &CellEditable,
        key: &crate::event_controller::ControllerKeyEvent,
    ) -> bool {
        if editor.inner.completed.get() || editor.inner.removed.get() {
            return false;
        }
        if !renderer.is_session(editor)
            || (CELL_FIRST_MODIFIER_KEY..=CELL_LAST_MODIFIER_KEY).contains(&key.keyval)
        {
            return true;
        }
        let state = self.state.get();
        let modifiers =
            key.state & crate::accelerator::AcceleratorPolicy::default().get_default_mod_mask();
        let cancel = modifiers == 0 && key.keyval == CELL_KEY_ESCAPE;
        let clear = modifiers == 0 && key.keyval == CELL_KEY_BACKSPACE;
        if !cancel
            && !clear
            && state.mode == CellAccelMode::Gtk
            && !crate::accelerator::accelerator_valid(crate::accelerator::AcceleratorKey {
                keyval: key.keyval,
                modifiers,
            })
        {
            return true;
        }
        let class = self.subclass.borrow().clone();
        let event = CellAccelEdited {
            path: editor.path().to_owned(),
            keyval: key.keyval,
            modifiers,
            keycode: u32::from(key.keycode),
        };
        // GtkCellEditableEventBox stores editing_canceled directly, without a notify.
        editor.inner.canceled.set(cancel);
        editor.editing_done();
        editor.remove_widget();
        if clear {
            self.cleared.emit(&event.path);
            if let Some(class) = &class {
                class.accel_cleared(renderer, &event.path);
            }
        } else if !cancel {
            self.edited.emit(&event);
            if let Some(class) = &class {
                class.accel_edited(renderer, &event);
            }
        }
        true
    }
}

impl CellRendererClass for AccelClass {
    fn automatic_property_notify(&self, name: &str) -> Option<&'static str> {
        self.text.class.automatic_property_notify(name)
    }

    text_cell_delegates!();

    fn start_editing(
        &self,
        renderer: &CellRenderer,
        _context: &CellRenderContext,
        activation: &CellActivation,
    ) -> Result<Option<CellEditable>, CellRendererError> {
        if !self.text.snapshot().editable {
            return Ok(None);
        }
        let editor = CellEditable::new(
            Entry::new("New accelerator…").map_err(source)?,
            &activation.path,
        );
        editor.entry().set_has_frame(false);
        editor.entry().widget().set_visible(true).map_err(source)?;
        // GtkCellEditableEventBox takes every key first; window key events reach the focus
        // widget in the target phase only (never capture, as in GTK 3): the controller runs there.
        let controller = crate::event_controller::EventControllerKey::new(&editor.entry().widget())
            .map_err(source)?;
        controller
            .controller()
            .set_propagation_phase(crate::event_controller::PropagationPhase::Target)
            .map_err(source)?;
        let weak = self.weak.clone();
        let editor_weak = Rc::downgrade(&editor.inner);
        let renderer_weak = Rc::downgrade(&renderer.inner);
        controller.connect_key_pressed(move |event| {
            let (Some(class), Some(editor), Some(renderer)) = (
                weak.upgrade(),
                editor_weak.upgrade(),
                renderer_weak.upgrade(),
            ) else {
                return false;
            };
            class.capture(
                &CellRenderer { inner: renderer },
                &CellEditable { inner: editor },
                event,
            )
        });
        Ok(Some(editor))
    }

    fn get_property(&self, name: &str) -> Result<Option<CellValue>, CellRendererError> {
        let state = self.state.get();
        Ok(match name {
            "accel-key" => Some(CellValue::U32(state.keyval)),
            "accel-mods" => Some(CellValue::U32(state.modifiers)),
            "keycode" => Some(CellValue::U32(state.keycode)),
            "accel-mode" => Some(CellValue::I32(if state.mode == CellAccelMode::Gtk {
                0
            } else {
                1
            })),
            _ => return self.text.class.get_property(name),
        })
    }

    fn set_property(
        &self,
        renderer: &CellRenderer,
        name: &str,
        value: CellValue,
    ) -> Result<Option<Vec<&'static str>>, CellRendererError> {
        let mut state = self.state.get();
        let property = match (name, value) {
            ("accel-key", CellValue::U32(value)) if value <= i32::MAX as u32 => {
                state.keyval = value;
                "accel-key"
            }
            ("keycode", CellValue::U32(value)) if value <= i32::MAX as u32 => {
                state.keycode = value;
                "keycode"
            }
            ("accel-mods", CellValue::U32(value))
                if value & !CELL_ACCEL_DECLARED_MODIFIER_BITS == 0 =>
            {
                state.modifiers = value;
                "accel-mods"
            }
            ("accel-mode", CellValue::I32(value @ 0..=1)) => {
                state.mode = if value == 0 {
                    CellAccelMode::Gtk
                } else {
                    CellAccelMode::Other
                };
                "accel-mode"
            }
            ("accel-key" | "keycode" | "accel-mods" | "accel-mode", _) => {
                return Err(CellRendererError::InvalidValue);
            }
            (name, value) => return self.text.class.set_property(renderer, name, value),
        };
        if self.state.get() == state {
            return Ok(Some(Vec::new()));
        }
        let mut notifications = vec![property];
        if property != "accel-mode" {
            let text_requests = self
                .text
                .class
                .set_property(
                    renderer,
                    "text",
                    CellValue::String(Some(self.label(state)?)),
                )?
                .ok_or_else(|| CellRendererError::UnknownProperty("text".to_owned()))?;
            notifications.extend(text_requests);
            notifications.push("text");
        }
        self.state.set(state);
        Ok(Some(notifications))
    }
}

#[derive(Clone)]
pub struct CellComboChanged {
    pub path: String,
    pub iter: ColumnIter,
}

struct ComboCellClass {
    text: CellRendererText,
    model: RefCell<Option<ColumnModel>>,
    text_column: Cell<i32>,
    has_entry: Cell<bool>,
    changed: Signal<CellComboChanged>,
    weak: Weak<ComboCellClass>,
}

#[derive(Clone)]
pub struct CellRendererCombo {
    renderer: CellRenderer,
    class: Rc<ComboCellClass>,
}

impl Default for CellRendererCombo {
    fn default() -> Self {
        Self::new()
    }
}

impl CellRendererCombo {
    pub fn new() -> Self {
        let class = Rc::new_cyclic(|weak| ComboCellClass {
            text: CellRendererText::new(),
            model: RefCell::new(None),
            text_column: Cell::new(-1),
            has_entry: Cell::new(true),
            changed: Signal::new(),
            weak: weak.clone(),
        });
        let renderer = CellRenderer::new(class.clone());
        apply_text_cell_defaults(&renderer);
        Self { renderer, class }
    }

    pub fn renderer(&self) -> CellRenderer {
        self.renderer.clone()
    }

    pub fn connect_changed(&self, callback: impl Fn(&CellComboChanged) + 'static) -> HandlerId {
        self.class.changed.connect(callback)
    }

    pub fn connect_edited(&self, callback: impl Fn(&CellEdited) + 'static) -> HandlerId {
        self.class.text.connect_edited(callback)
    }

    pub fn connect_edited_after(&self, callback: impl Fn(&CellEdited) + 'static) -> HandlerId {
        self.class.text.connect_edited_after(callback)
    }

    pub fn disconnect(&self, id: HandlerId) -> bool {
        self.class.changed.disconnect(id) || self.class.text.disconnect_edited(id)
    }
}

// gtk_tree_model_foreach's preorder walk for the first row whose text column holds text.
fn combo_find_text(
    model: &ColumnModel,
    column: usize,
    text: &str,
) -> Result<Option<ColumnIter>, crate::column_store::ColumnStoreError> {
    let mut pending = Vec::new();
    let mut iter = ColumnIter::invalid();
    let mut more = model.iter_children(&mut iter, None)?;
    loop {
        while more {
            if let ColumnValue::String(Some(value)) = model.get_value(&iter, column)? {
                if value == text {
                    return Ok(Some(iter));
                }
            }
            let mut child = ColumnIter::invalid();
            if model.iter_children(&mut child, Some(&iter))? {
                pending.push(iter);
                iter = child;
                continue;
            }
            more = model.iter_next(&mut iter)?;
        }
        let Some(parent) = pending.pop() else {
            return Ok(None);
        };
        iter = parent;
        more = model.iter_next(&mut iter)?;
    }
}

// gtk_cell_renderer_text_editing_done: every uncanceled editing-done of an editor the
// renderer started emits edited with that editor's path, even after a newer session began.
fn connect_cell_text_completion(editor: &CellEditable, renderer: &CellRenderer) {
    let weak = Rc::downgrade(&renderer.inner);
    editor.connect_editing_done(move |editor| {
        if editor.editing_canceled() {
            return;
        }
        let Some(renderer) = weak.upgrade().map(|inner| CellRenderer { inner }) else {
            return;
        };
        if editor
            .spin_button()
            .is_some_and(|spin| spin.update().is_err())
        {
            editor.set_editing_canceled(true);
            return;
        }
        if let Ok(text) = editor.entry().get_text() {
            renderer.inner.class.edited(
                &renderer,
                CellEdited {
                    path: editor.path().to_owned(),
                    new_text: text,
                },
            );
        }
    });
}

impl CellRendererClass for ComboCellClass {
    fn automatic_property_notify(&self, name: &str) -> Option<&'static str> {
        if name == "model" {
            Some("model")
        } else {
            self.text.class.automatic_property_notify(name)
        }
    }

    text_cell_delegates!();

    fn start_editing(
        &self,
        renderer: &CellRenderer,
        _context: &CellRenderContext,
        activation: &CellActivation,
    ) -> Result<Option<CellEditable>, CellRendererError> {
        if !self.text.snapshot().editable {
            return Ok(None);
        }
        let Some(model) = self.model.borrow().clone() else {
            return Ok(None);
        };
        let column = self.text_column.get();
        if column < 0 {
            return Ok(None);
        }
        if model.get_column_type(column as usize).map_err(source)?
            != crate::column_store::ColumnType::String
        {
            return Err(CellRendererError::InvalidValue);
        }
        let combo = if self.has_entry.get() {
            crate::combo_box::ComboBox::new_with_model_and_entry(model.clone())
        } else {
            crate::combo_box::ComboBox::new_with_model(model.clone())
        }
        .map_err(combo_error)?;
        combo
            .set_entry_text_column(Some(column as usize))
            .map_err(combo_error)?;
        let text = self.text.snapshot().text.unwrap_or_default();
        let entry = match combo.entry() {
            Some(entry) => entry,
            None => Entry::new(&text).map_err(source)?,
        };
        entry.set_text(&text).map_err(source)?;
        entry.set_has_frame(false);
        // A plain combo starts on the first row (preorder) showing the cell's text, set before
        // the changed handler is connected, as gtk_cell_renderer_combo_start_editing does.
        if combo.entry().is_none() {
            if let Some(iter) = combo_find_text(&model, column as usize, &text).map_err(source)? {
                combo.set_active_iter(Some(iter)).map_err(combo_error)?;
            }
        }
        let object = crate::widget_object::OwnedWidget::new(combo.clone());
        let editor = CellEditable::with_control(
            entry,
            object,
            CellEditorControl::Combo(combo.clone()),
            &activation.path,
        );
        let weak = self.weak.clone();
        let editor_weak = Rc::downgrade(&editor.inner);
        combo.connect_changed(move |combo| {
            let (Some(class), Some(inner)) = (weak.upgrade(), editor_weak.upgrade()) else {
                return;
            };
            let editor = CellEditable { inner };
            if editor.inner.completed.get() || editor.editing_canceled() {
                return;
            }
            let active = combo.get_active_iter();
            // An entry combo already shows its own text; a plain combo copies the active row.
            if let (None, Some(model), Some(iter)) = (combo.entry(), combo.get_model(), active) {
                if let Ok(ColumnValue::String(text)) = model.get_value(&iter, column as usize) {
                    let _ = editor.entry().set_text(text.as_deref().unwrap_or(""));
                }
            }
            if editor.inner.completed.get()
                || editor.inner.removed.get()
                || editor.editing_canceled()
            {
                return;
            }
            if let Some(iter) = active {
                class.changed.emit(&CellComboChanged {
                    path: editor.path().to_owned(),
                    iter,
                });
            }
        });
        connect_cell_text_completion(&editor, renderer);
        editor.widget().set_visible(true).map_err(source)?;
        if let Some(entry) = combo.entry() {
            entry.widget().set_visible(true).map_err(source)?;
        }
        Ok(Some(editor))
    }

    fn get_property(&self, name: &str) -> Result<Option<CellValue>, CellRendererError> {
        Ok(match name {
            "model" => Some(CellValue::Resource(CellResource::Model(
                self.model.borrow().clone(),
            ))),
            "has-entry" => Some(CellValue::Bool(self.has_entry.get())),
            "text-column" => Some(CellValue::I32(self.text_column.get())),
            _ => return self.text.class.get_property(name),
        })
    }

    fn set_property(
        &self,
        renderer: &CellRenderer,
        name: &str,
        value: CellValue,
    ) -> Result<Option<Vec<&'static str>>, CellRendererError> {
        match (name, value) {
            ("model", CellValue::Resource(CellResource::Model(model))) => {
                if cell_option_same(&self.model.borrow(), &model, ColumnModel::same_model) {
                    return Ok(Some(Vec::new()));
                }
                let old = self.model.replace(model);
                drop(old);
                Ok(Some(vec!["model"]))
            }
            ("has-entry", CellValue::Bool(value)) => {
                Ok(Some(if self.has_entry.replace(value) == value {
                    Vec::new()
                } else {
                    vec!["has-entry"]
                }))
            }
            ("text-column", CellValue::I32(value)) if value >= -1 => {
                Ok(Some(if self.text_column.replace(value) == value {
                    Vec::new()
                } else {
                    vec!["text-column"]
                }))
            }
            ("model" | "has-entry" | "text-column", _) => Err(CellRendererError::InvalidValue),
            (name, value) => self.text.class.set_property(renderer, name, value),
        }
    }
}

struct SpinCellClass {
    text: CellRendererText,
    adjustment: RefCell<Option<crate::adjustment::Adjustment>>,
    climb_rate: Cell<f64>,
    digits: Cell<u32>,
}

#[derive(Clone)]
pub struct CellRendererSpin {
    renderer: CellRenderer,
    class: Rc<SpinCellClass>,
}

impl Default for CellRendererSpin {
    fn default() -> Self {
        Self::new()
    }
}

impl CellRendererSpin {
    pub fn new() -> Self {
        let class = Rc::new(SpinCellClass {
            text: CellRendererText::new(),
            adjustment: RefCell::new(None),
            climb_rate: Cell::new(0.0),
            digits: Cell::new(0),
        });
        let renderer = CellRenderer::new(class.clone());
        apply_text_cell_defaults(&renderer);
        Self { renderer, class }
    }

    pub fn renderer(&self) -> CellRenderer {
        self.renderer.clone()
    }

    pub fn connect_edited(&self, callback: impl Fn(&CellEdited) + 'static) -> HandlerId {
        self.class.text.connect_edited(callback)
    }

    pub fn connect_edited_after(&self, callback: impl Fn(&CellEdited) + 'static) -> HandlerId {
        self.class.text.connect_edited_after(callback)
    }

    pub fn disconnect_edited(&self, id: HandlerId) -> bool {
        self.class.text.disconnect_edited(id)
    }
}

impl CellRendererClass for SpinCellClass {
    fn automatic_property_notify(&self, name: &str) -> Option<&'static str> {
        match name {
            "adjustment" => Some("adjustment"),
            "climb-rate" => Some("climb-rate"),
            _ => self.text.class.automatic_property_notify(name),
        }
    }

    text_cell_delegates!();

    fn start_editing(
        &self,
        renderer: &CellRenderer,
        _context: &CellRenderContext,
        activation: &CellActivation,
    ) -> Result<Option<CellEditable>, CellRendererError> {
        if !self.text.snapshot().editable {
            return Ok(None);
        }
        let Some(adjustment) = self.adjustment.borrow().clone() else {
            return Ok(None);
        };
        let spin = crate::spin_button::SpinButton::new(
            Some(adjustment),
            self.climb_rate.get(),
            self.digits.get(),
        )
        .map_err(source)?;
        let text = self.text.snapshot().text.unwrap_or_default();
        let value = text
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite())
            .unwrap_or(0.0);
        spin.set_value(value).map_err(source)?;
        spin.entry().set_has_frame(false);
        spin.widget().set_visible(true).map_err(source)?;
        let editor = CellEditable::with_control(
            spin.entry(),
            crate::widget_object::OwnedWidget::new(spin.clone()),
            CellEditorControl::Spin(spin),
            &activation.path,
        );
        connect_cell_text_completion(&editor, renderer);
        Ok(Some(editor))
    }

    fn get_property(&self, name: &str) -> Result<Option<CellValue>, CellRendererError> {
        Ok(match name {
            "adjustment" => Some(CellValue::Resource(CellResource::Adjustment(
                self.adjustment.borrow().clone(),
            ))),
            "climb-rate" => Some(CellValue::F64(self.climb_rate.get())),
            "digits" => Some(CellValue::U32(self.digits.get())),
            _ => return self.text.class.get_property(name),
        })
    }

    fn set_property(
        &self,
        renderer: &CellRenderer,
        name: &str,
        value: CellValue,
    ) -> Result<Option<Vec<&'static str>>, CellRendererError> {
        match (name, value) {
            ("adjustment", CellValue::Resource(CellResource::Adjustment(value))) => {
                if cell_option_same(
                    &self.adjustment.borrow(),
                    &value,
                    crate::adjustment::Adjustment::same_owner,
                ) {
                    return Ok(Some(Vec::new()));
                }
                let old = self.adjustment.replace(value);
                drop(old);
                Ok(Some(vec!["adjustment"]))
            }
            ("climb-rate", CellValue::F64(value)) if value.is_finite() && value >= 0.0 => {
                self.climb_rate.set(value);
                Ok(Some(vec!["climb-rate"]))
            }
            ("digits", CellValue::U32(value))
                if value <= crate::spin_button::MAX_SPIN_BUTTON_DIGITS =>
            {
                Ok(Some(if self.digits.replace(value) == value {
                    Vec::new()
                } else {
                    vec!["digits"]
                }))
            }
            ("adjustment" | "climb-rate" | "digits", _) => Err(CellRendererError::InvalidValue),
            (name, value) => self.text.class.set_property(renderer, name, value),
        }
    }
}

#[derive(Clone, Debug)]
pub enum CellPixbufSource {
    Empty,
    Pixels(Arc<crate::image::ImagePixels>),
    IconName(String),
    Gicon(Arc<crate::image::ImageGicon>),
    Stock(String),
    Surface(Arc<crate::surface::CpuSurface>),
}

impl CellPixbufSource {
    fn property_name(&self) -> Option<&'static str> {
        match self {
            Self::Empty => None,
            Self::Pixels(_) => Some("pixbuf"),
            Self::IconName(_) => Some("icon-name"),
            Self::Gicon(_) => Some("gicon"),
            Self::Stock(_) => Some("stock-id"),
            Self::Surface(_) => Some("surface"),
        }
    }
}

// Every pixbuf renderer property notifies on each write, as GTK's pixbuf setters do.
const CELL_PIXBUF_PROPERTIES: [&str; 10] = [
    "pixbuf",
    "pixbuf-expander-open",
    "pixbuf-expander-closed",
    "icon-name",
    "stock-id",
    "gicon",
    "surface",
    "stock-size",
    "stock-detail",
    "follow-state",
];

#[derive(Clone, Debug)]
pub struct CellPixbufSnapshot {
    pub source: CellPixbufSource,
    pub expander_open: Option<Arc<crate::image::ImagePixels>>,
    pub expander_closed: Option<Arc<crate::image::ImagePixels>>,
    pub stock_size: u32,
    pub stock_detail: Option<String>,
    pub follow_state: bool,
}

struct PixbufCellClass {
    state: RefCell<CellPixbufSnapshot>,
    provider: RefCell<Option<Rc<dyn crate::image::ImageIconProvider>>>,
    factories: RefCell<Option<crate::icon_set::IconFactories>>,
}

#[derive(Clone)]
pub struct CellRendererPixbuf {
    renderer: CellRenderer,
    class: Rc<PixbufCellClass>,
}

impl Default for CellRendererPixbuf {
    fn default() -> Self {
        Self::new()
    }
}

impl CellRendererPixbuf {
    pub fn new() -> Self {
        let class = Rc::new(PixbufCellClass {
            state: RefCell::new(CellPixbufSnapshot {
                source: CellPixbufSource::Empty,
                expander_open: None,
                expander_closed: None,
                stock_size: crate::icon_set::IconSize::MENU.0 as u32,
                stock_detail: None,
                follow_state: true,
            }),
            provider: RefCell::new(None),
            factories: RefCell::new(None),
        });
        Self {
            renderer: CellRenderer::new(class.clone()),
            class,
        }
    }

    pub fn renderer(&self) -> CellRenderer {
        self.renderer.clone()
    }

    pub fn snapshot(&self) -> CellPixbufSnapshot {
        self.class.state.borrow().clone()
    }

    pub fn set_icon_provider(&self, provider: Option<Rc<dyn crate::image::ImageIconProvider>>) {
        let retired = self.class.provider.replace(provider);
        self.renderer.notify(vec!["icon-name", "gicon", "stock-id"]);
        drop(retired);
    }

    pub fn set_icon_factories(&self, factories: Option<&crate::icon_set::IconFactories>) {
        self.class.factories.replace(factories.cloned());
        self.renderer.notify(vec!["stock-id"]);
    }

    pub fn icon_factories(&self) -> Option<crate::icon_set::IconFactories> {
        self.class.factories.borrow().clone()
    }
}

impl PixbufCellClass {
    fn image(
        &self,
        renderer: &CellRenderer,
        context: &CellRenderContext,
        use_expander: bool,
    ) -> Result<crate::image::Image, CellRendererError> {
        let state = self.state.borrow().clone();
        let base = renderer.snapshot();
        let expander = if use_expander && base.is_expander {
            if base.is_expanded {
                state.expander_open.clone()
            } else {
                state.expander_closed.clone()
            }
        } else {
            None
        };
        let image = crate::image::Image::new();
        image
            .widget()
            .set_direction(Some(context.direction))
            .map_err(source)?;
        image
            .widget()
            .set_sensitive(
                !context.state.contains(WidgetPathState::INSENSITIVE)
                    && context.widget.is_effectively_sensitive()
                    && base.sensitive,
            )
            .map_err(source)?;
        image.set_use_fallback(true).map_err(source)?;
        let explicit = self.factories.borrow().clone();
        let factories = match explicit {
            Some(factories) => factories,
            None => context
                .widget
                .get_style_context()
                .map_err(source)?
                .icon_factories(),
        };
        image.set_icon_factories(&factories).map_err(source)?;
        image
            .set_icon_provider(self.provider.borrow().clone())
            .map_err(source)?;
        if let Some(pixels) = expander {
            image.set_from_pixels(Some(pixels)).map_err(source)?;
        } else {
            let size = crate::icon_set::IconSize(
                i32::try_from(state.stock_size).map_err(|_| CellRendererError::InvalidValue)?,
            );
            match &state.source {
                CellPixbufSource::Empty => {}
                CellPixbufSource::Pixels(pixels) => {
                    image
                        .set_from_pixels(Some(pixels.clone()))
                        .map_err(source)?;
                }
                CellPixbufSource::IconName(name) => {
                    image.set_from_icon_name(Some(name), size).map_err(source)?;
                }
                CellPixbufSource::Gicon(icon) => {
                    image
                        .set_from_gicon(Some(icon.clone()), size)
                        .map_err(source)?;
                }
                CellPixbufSource::Stock(stock) => {
                    image.set_from_stock(Some(stock), size).map_err(source)?;
                }
                CellPixbufSource::Surface(surface) => {
                    image
                        .set_from_pixels(Some(Arc::new(crate::image::ImagePixels::new(
                            crate::surface::CpuSurface::from_pixels(
                                surface.dimensions(),
                                surface.pixels().to_vec(),
                            )
                            .map_err(source)?,
                            RgbProfile::Srgb,
                        ))))
                        .map_err(source)?;
                }
            }
        }
        image
            .set_alignment(
                crate::image::ImageAlign::Start,
                crate::image::ImageAlign::Start,
            )
            .map_err(source)?;
        image.widget().set_visible(true).map_err(source)?;
        Ok(image)
    }
}

impl CellRendererClass for PixbufCellClass {
    fn automatic_property_notify(&self, name: &str) -> Option<&'static str> {
        CELL_PIXBUF_PROPERTIES
            .into_iter()
            .find(|property| *property == name)
    }

    fn get_size(
        &self,
        renderer: &CellRenderer,
        context: &CellRenderContext,
    ) -> Result<CellDimensions, CellRendererError> {
        let image = self.image(renderer, context, false)?;
        let request = image.snapshot().measure().map_err(source)?;
        let state = self.state.borrow();
        let mut width = request.horizontal.natural();
        let mut height = request.vertical.natural();
        for pixels in [&state.expander_open, &state.expander_closed]
            .into_iter()
            .flatten()
        {
            width = width.max(pixels.dimensions().width());
            height = height.max(pixels.dimensions().height());
        }
        let (xpad, ypad) = renderer.get_padding();
        Ok(CellDimensions {
            width: width
                .checked_add(u32::from(xpad) * 2)
                .ok_or(CellRendererError::InvalidMetrics)?,
            height: height
                .checked_add(u32::from(ypad) * 2)
                .ok_or(CellRendererError::InvalidMetrics)?,
        })
    }

    fn render(
        &self,
        renderer: &CellRenderer,
        context: &CellRenderContext,
        activation: &CellActivation,
    ) -> Result<CellPaint, CellRendererError> {
        let size = self.get_size(renderer, context)?;
        let image = self.image(renderer, context, true)?;
        let request = image.snapshot().measure().map_err(source)?;
        let width = request.horizontal.natural();
        let height = request.vertical.natural();
        if width == 0 || height == 0 {
            return Ok(CellPaint::default());
        }
        let (xpad, ypad) = renderer.get_padding();
        let (x, y) = offsets(
            &renderer.snapshot(),
            context.direction,
            activation.cell_area,
            size,
        );
        let bounds = PixelRect::new(
            cell_offset_origin(activation.cell_area.x(), i64::from(x), xpad)?,
            cell_offset_origin(activation.cell_area.y(), i64::from(y), ypad)?,
            width,
            height,
        )
        .map_err(source)?;
        let paint = WidgetPaintSnapshot::capture_image(&image, bounds)
            .map_err(source)?
            .paint_image_clipped(activation.cell_area, context.flatten)
            .map_err(source)?;
        let fills = paint
            .fills()
            .iter()
            .enumerate()
            .map(|(index, fill)| VectorClippedPaintFill {
                fill: fill.clone().into(),
                clip: paint
                    .clips()
                    .and_then(|clips| clips.get(index))
                    .copied()
                    .flatten(),
            })
            .collect();
        Ok(CellPaint {
            clipped_fills: fills,
        })
    }

    fn get_property(&self, name: &str) -> Result<Option<CellValue>, CellRendererError> {
        let state = self.state.borrow();
        Ok(match name {
            "pixbuf" => Some(CellValue::Resource(CellResource::Pixels(
                match &state.source {
                    CellPixbufSource::Pixels(pixels) => Some(pixels.clone()),
                    _ => None,
                },
            ))),
            "pixbuf-expander-open" => Some(CellValue::Resource(CellResource::Pixels(
                state.expander_open.clone(),
            ))),
            "pixbuf-expander-closed" => Some(CellValue::Resource(CellResource::Pixels(
                state.expander_closed.clone(),
            ))),
            "icon-name" => Some(CellValue::String(match &state.source {
                CellPixbufSource::IconName(name) => Some(name.clone()),
                _ => None,
            })),
            "stock-id" => Some(CellValue::String(match &state.source {
                CellPixbufSource::Stock(name) => Some(name.clone()),
                _ => None,
            })),
            "gicon" => Some(CellValue::Resource(CellResource::Gicon(
                match &state.source {
                    CellPixbufSource::Gicon(icon) => Some(icon.clone()),
                    _ => None,
                },
            ))),
            "surface" => Some(CellValue::Resource(CellResource::Surface(
                match &state.source {
                    CellPixbufSource::Surface(surface) => Some(surface.clone()),
                    _ => None,
                },
            ))),
            "stock-size" => Some(CellValue::U32(state.stock_size)),
            "stock-detail" => Some(CellValue::String(state.stock_detail.clone())),
            "follow-state" => Some(CellValue::Bool(state.follow_state)),
            _ => None,
        })
    }

    fn set_property(
        &self,
        _renderer: &CellRenderer,
        name: &str,
        value: CellValue,
    ) -> Result<Option<Vec<&'static str>>, CellRendererError> {
        let mut state = self.state.borrow_mut();
        let old_storage = state.source.property_name();
        let property = match (name, value) {
            ("pixbuf", CellValue::Resource(CellResource::Pixels(pixels))) => {
                state.source = pixels.map_or(CellPixbufSource::Empty, CellPixbufSource::Pixels);
                "pixbuf"
            }
            ("pixbuf-expander-open", CellValue::Resource(CellResource::Pixels(pixels))) => {
                state.expander_open = pixels;
                "pixbuf-expander-open"
            }
            ("pixbuf-expander-closed", CellValue::Resource(CellResource::Pixels(pixels))) => {
                state.expander_closed = pixels;
                "pixbuf-expander-closed"
            }
            ("icon-name", CellValue::String(name)) => {
                state.source = name.map_or(CellPixbufSource::Empty, CellPixbufSource::IconName);
                "icon-name"
            }
            ("stock-id", CellValue::String(name)) => {
                state.source = name.map_or(CellPixbufSource::Empty, CellPixbufSource::Stock);
                "stock-id"
            }
            ("gicon", CellValue::Resource(CellResource::Gicon(icon))) => {
                state.source = icon.map_or(CellPixbufSource::Empty, CellPixbufSource::Gicon);
                "gicon"
            }
            ("surface", CellValue::Resource(CellResource::Surface(surface))) => {
                state.source = surface.map_or(CellPixbufSource::Empty, CellPixbufSource::Surface);
                "surface"
            }
            ("stock-size", CellValue::U32(size)) => {
                state.stock_size = size;
                "stock-size"
            }
            ("stock-detail", CellValue::String(detail)) => {
                state.stock_detail = detail;
                "stock-detail"
            }
            ("follow-state", CellValue::Bool(value)) => {
                state.follow_state = value;
                "follow-state"
            }
            (name, _) if CELL_PIXBUF_PROPERTIES.contains(&name) => {
                return Err(CellRendererError::InvalidValue);
            }
            _ => return Ok(None),
        };
        let mut notifications = Vec::new();
        if matches!(
            property,
            "pixbuf" | "stock-id" | "icon-name" | "gicon" | "surface"
        ) && old_storage != state.source.property_name()
        {
            if let Some(old) = old_storage.filter(|old| *old != property) {
                notifications.push(old);
            }
        }
        notifications.push(property);
        Ok(Some(notifications))
    }
}

#[derive(Clone)]
pub struct CellTextServices {
    provider: Rc<dyn TextAttributeFontProvider>,
    script: [u8; 4],
    dpi: f64,
    decorations: Option<TextDecorationMetrics>,
    base_description: Option<TextFontDescription>,
}

impl CellTextServices {
    /// The owning widget's text context, as GTK cells shape with the widget's Pango context:
    /// fonts resolve in its effective FontMap from its CSS font, with its services' script.
    pub fn for_widget(widget: &WidgetState) -> Result<Self, CellRendererError> {
        let missing = |what: &str| CellRendererError::Unsupported(format!("missing {what}"));
        let services = widget
            .effective_label_render_services()
            .map_err(debug_source)?
            .ok_or_else(|| missing("label render services"))?;
        let map = widget
            .effective_font_map()
            .map_err(debug_source)?
            .ok_or_else(|| missing("font map"))?;
        let style = widget.get_style_context().map_err(debug_source)?;
        let base = style
            .get_font_for_render(style.get_state())
            .map_err(debug_source)?
            .ok_or_else(|| missing("font description"))?;
        let size = f64::from(base.size) / f64::from(crate::text_attributes::TEXT_FONT_SCALE);
        let decorations = TextDecorationMetrics::pango_fallback(size).map_err(source)?;
        let provider = crate::font_chooser::FontMapTextProvider {
            map,
            base: base.clone(),
        };
        Self::new(
            Rc::new(provider),
            services.shaping.script,
            DEFAULT_LOGICAL_DPI,
            Some(decorations),
        )?
        .with_base_description(Some(base))
    }

    pub fn new(
        provider: Rc<dyn TextAttributeFontProvider>,
        script: [u8; 4],
        dpi: f64,
        decorations: Option<TextDecorationMetrics>,
    ) -> Result<Self, CellRendererError> {
        if !dpi.is_finite()
            || dpi <= 0.0
            || script
                .iter()
                .any(|byte| !byte.is_ascii_graphic() && *byte != b' ')
        {
            return Err(CellRendererError::InvalidValue);
        }
        if let Some(metrics) = decorations {
            TextDecorationMetrics::new(
                metrics.underline_top,
                metrics.underline_thickness,
                metrics.strikethrough_top,
                metrics.strikethrough_thickness,
            )
            .map_err(source)?;
        }
        Ok(Self {
            provider,
            script,
            dpi,
            decorations,
            base_description: None,
        })
    }

    pub fn with_base_description(
        mut self,
        description: Option<TextFontDescription>,
    ) -> Result<Self, CellRendererError> {
        let mut validated = TextTagStyle::default();
        validated
            .set_property("font-desc", TextTagValue::Font(description.clone()))
            .map_err(source)?;
        self.base_description = description;
        Ok(self)
    }
}

struct CellTextFragment {
    layout: CellTextLayout,
    x: f64,
    y: f64,
}

struct CellComposedLine {
    fragments: Vec<CellTextFragment>,
    width: f64,
}

// Composed lines hold fragments relative to the layout origin; a frame is the stroked
// rectangle path of an unknown-glyph box.
enum CellTextLayout {
    Empty,
    Composed {
        lines: Vec<CellComposedLine>,
        width: f64,
        height: f64,
    },
    Frame {
        origin: PathPoint,
        width: f64,
        height: f64,
        line_width: f64,
    },
    Scalar(TextLayout),
    Shaped {
        layout: ShapedTextLayout,
        values: TextAttributesValues,
        decorations: Option<TextDecorationMetrics>,
    },
}

impl CellTextLayout {
    fn height(&self) -> f64 {
        match self {
            Self::Empty => 0.0,
            Self::Composed { height, .. } | Self::Frame { height, .. } => *height,
            Self::Scalar(layout) => layout.height(),
            Self::Shaped { layout, .. } => layout.height(),
        }
    }

    fn positioned(
        self,
        origin: PathPoint,
        width: f64,
        alignment: TextLineAlignment,
    ) -> Result<Self, CellRendererError> {
        Ok(match self {
            Self::Empty => Self::Empty,
            Self::Composed {
                lines,
                width: content_width,
                height,
            } => {
                let mut placed = Vec::with_capacity(lines.len());
                for line in lines {
                    let offset = match alignment {
                        TextLineAlignment::Start => 0.0,
                        TextLineAlignment::Center => (width - line.width) / 2.0,
                        TextLineAlignment::End => width - line.width,
                    };
                    let mut fragments = Vec::with_capacity(line.fragments.len());
                    for fragment in line.fragments {
                        let fragment_width = text_width(&fragment.layout);
                        fragments.push(CellTextFragment {
                            layout: fragment.layout.positioned(
                                PathPoint::new(
                                    origin.x() + offset + fragment.x,
                                    origin.y() + fragment.y,
                                )
                                .map_err(source)?,
                                fragment_width,
                                TextLineAlignment::Start,
                            )?,
                            x: fragment.x,
                            y: fragment.y,
                        });
                    }
                    placed.push(CellComposedLine {
                        fragments,
                        width: line.width,
                    });
                }
                Self::Composed {
                    lines: placed,
                    width: content_width,
                    height,
                }
            }
            Self::Frame {
                width,
                height,
                line_width,
                ..
            } => Self::Frame {
                origin,
                width,
                height,
                line_width,
            },
            Self::Scalar(layout) => Self::Scalar(
                layout
                    .positioned_with_line_alignment(origin, width, alignment)
                    .map_err(source)?,
            ),
            Self::Shaped {
                layout,
                values,
                decorations,
            } => Self::Shaped {
                layout: layout
                    .positioned_with_line_alignment(origin, width, alignment)
                    .map_err(source)?,
                values,
                decorations,
            },
        })
    }

    fn vector_fills(
        &self,
        flatten: FlattenOptions,
        color: ProfiledColor,
        override_foreground: bool,
    ) -> Result<Vec<VectorFill>, CellRendererError> {
        match self {
            Self::Empty => Ok(Vec::new()),
            Self::Composed { lines, .. } => {
                let mut fills = Vec::new();
                for fragment in lines.iter().flat_map(|line| &line.fragments) {
                    fills.extend(fragment.layout.vector_fills(
                        flatten,
                        color,
                        override_foreground,
                    )?);
                }
                Ok(fills)
            }
            Self::Frame {
                origin,
                width,
                height,
                line_width,
            } => {
                // A mitered stroke centred on the rectangle: outer minus inner, even-odd.
                let half = line_width / 2.0;
                let mut path = PathBuilder::new();
                for [left, top, right, bottom] in [
                    [-half, -half, width + half, height + half],
                    [half, half, width - half, height - half],
                ] {
                    if right <= left || bottom <= top {
                        continue;
                    }
                    let point = |x: f64, y: f64| PathPoint::new(origin.x() + x, origin.y() + y);
                    for command in [
                        PathCommand::Move(point(left, top).map_err(source)?),
                        PathCommand::Line(point(right, top).map_err(source)?),
                        PathCommand::Line(point(right, bottom).map_err(source)?),
                        PathCommand::Line(point(left, bottom).map_err(source)?),
                        PathCommand::Close,
                    ] {
                        path.push(command).map_err(source)?;
                    }
                }
                Ok(vec![VectorFill {
                    path: Arc::new(path.snapshot().flatten(flatten).map_err(source)?),
                    color,
                    rule: PathFillRule::EvenOdd,
                }])
            }
            Self::Scalar(layout) => layout.vector_fills(flatten, color).map_err(source),
            Self::Shaped {
                layout,
                values,
                decorations,
            } => {
                let mut values = values.clone();
                if override_foreground {
                    values.foreground = None;
                }
                let color = values.foreground.unwrap_or(color);
                if values.underline == TextUnderline::None
                    && !values.strikethrough
                    && !values.draw_background
                {
                    return layout.vector_fills(flatten, color).map_err(source);
                }
                let metrics = decorations.ok_or_else(|| {
                    CellRendererError::Unsupported(
                        "explicit cell text decoration metrics required".to_owned(),
                    )
                })?;
                if matches!(
                    values.underline,
                    TextUnderline::Error | TextUnderline::ErrorLine
                ) {
                    let mut plain = values.clone();
                    plain.underline = TextUnderline::None;
                    let mut fills = plain
                        .paragraph_fills(layout, flatten, color, metrics)
                        .map_err(source)?;
                    for line in layout.lines() {
                        if line.width() <= 0.0 {
                            continue;
                        }
                        let baseline = line.run().options().baseline;
                        let [first, _] = line.pen_span();
                        fills.push(cell_error_underline(
                            baseline.x() + first,
                            baseline.y() + metrics.underline_top,
                            line.width(),
                            metrics.underline_thickness,
                            color,
                            flatten,
                        )?);
                    }
                    Ok(fills)
                } else {
                    values
                        .paragraph_fills(layout, flatten, color, metrics)
                        .map_err(source)
                }
            }
        }
    }
}

fn cell_rich_property(name: &str) -> Option<(TextAttributeKey, &'static str, &'static str)> {
    Some(match name {
        "family" | "family-set" => (TextAttributeKey::Family, "family", "family-set"),
        "style" | "style-set" => (TextAttributeKey::Style, "style", "style-set"),
        "variant" | "variant-set" => (TextAttributeKey::Variant, "variant", "variant-set"),
        "weight" | "weight-set" => (TextAttributeKey::Weight, "weight", "weight-set"),
        "stretch" | "stretch-set" => (TextAttributeKey::Stretch, "stretch", "stretch-set"),
        "language" | "language-set" => (TextAttributeKey::Language, "language", "language-set"),
        "underline" | "underline-set" => {
            (TextAttributeKey::Underline, "underline", "underline-set")
        }
        "strikethrough" | "strikethrough-set" => (
            TextAttributeKey::Strikethrough,
            "strikethrough",
            "strikethrough-set",
        ),
        _ => return None,
    })
}

fn cell_language_tag(value: &str) -> String {
    value
        .bytes()
        .take_while(|byte| byte.is_ascii_alphanumeric() || matches!(*byte, b'-' | b'_' | b'@'))
        .map(|byte| {
            if matches!(byte, b'_' | b'@') {
                '-'
            } else {
                char::from(byte.to_ascii_lowercase())
            }
        })
        .collect()
}

fn cell_rich_result(value: TextTagValue) -> CellValue {
    match value {
        TextTagValue::Bool(value) => CellValue::Bool(value),
        TextTagValue::I32(value) => CellValue::I32(value),
        TextTagValue::F64(value) => CellValue::F64(value),
        TextTagValue::Text(value) => CellValue::String(value),
        value => CellValue::TextStyle(value),
    }
}

fn cell_rich_value(name: &str, value: CellValue) -> Result<TextTagValue, CellRendererError> {
    use crate::text_attributes::{TextFontStretch, TextFontStyle, TextFontVariant};
    match (name, value) {
        ("style", CellValue::I32(value @ 0..=2)) => Ok(TextTagValue::Style(match value {
            1 => TextFontStyle::Oblique,
            2 => TextFontStyle::Italic,
            _ => TextFontStyle::Normal,
        })),
        ("variant", CellValue::I32(value @ 0..=6)) => Ok(TextTagValue::Variant(match value {
            1 => TextFontVariant::SmallCaps,
            2 => TextFontVariant::AllSmallCaps,
            3 => TextFontVariant::PetiteCaps,
            4 => TextFontVariant::AllPetiteCaps,
            5 => TextFontVariant::Unicase,
            6 => TextFontVariant::TitleCaps,
            _ => TextFontVariant::Normal,
        })),
        ("stretch", CellValue::I32(value @ 0..=8)) => Ok(TextTagValue::Stretch(match value {
            0 => TextFontStretch::UltraCondensed,
            1 => TextFontStretch::ExtraCondensed,
            2 => TextFontStretch::Condensed,
            3 => TextFontStretch::SemiCondensed,
            5 => TextFontStretch::SemiExpanded,
            6 => TextFontStretch::Expanded,
            7 => TextFontStretch::ExtraExpanded,
            8 => TextFontStretch::UltraExpanded,
            _ => TextFontStretch::Normal,
        })),
        ("underline", CellValue::I32(value @ 0..=7)) => Ok(TextTagValue::Underline(match value {
            1 => TextUnderline::Single,
            2 => TextUnderline::Double,
            3 => TextUnderline::Low,
            4 => TextUnderline::Error,
            5 => TextUnderline::SingleLine,
            6 => TextUnderline::DoubleLine,
            7 => TextUnderline::ErrorLine,
            _ => TextUnderline::None,
        })),
        (_, CellValue::TextStyle(value)) => Ok(value),
        (_, CellValue::Bool(value)) => Ok(TextTagValue::Bool(value)),
        (_, CellValue::I32(value)) => Ok(TextTagValue::I32(value)),
        (_, CellValue::String(value)) => Ok(TextTagValue::Text(value)),
        _ => Err(CellRendererError::InvalidValue),
    }
}

struct CellFontRecording<'a> {
    provider: &'a dyn TextAttributeFontProvider,
    resolved: RefCell<Option<Arc<Font>>>,
}

impl TextAttributeFontProvider for CellFontRecording<'_> {
    fn font(
        &self,
        description: Option<&TextFontDescription>,
        language: Option<&str>,
        fallback: bool,
    ) -> Result<Arc<Font>, crate::text_attributes::TextAttributeError> {
        let font = self.provider.font(description, language, fallback)?;
        self.resolved.replace(Some(font.clone()));
        Ok(font)
    }

    fn glyph_fallback(&self) -> Option<crate::text_run::TextFontFallback> {
        self.provider.glyph_fallback()
    }
}

impl TextClass {
    fn layout(
        &self,
        state: &CellTextSnapshot,
        context: &CellRenderContext,
        width: Option<f64>,
        placeholder: bool,
    ) -> Result<CellTextLayout, CellRendererError> {
        let displayed = if placeholder {
            state.placeholder_text.as_deref().unwrap_or("")
        } else {
            state.text.as_deref().unwrap_or("")
        };
        if state
            .attributes
            .as_ref()
            .is_some_and(|runs| !runs.is_empty())
            || state.single_paragraph_mode && displayed.contains(CELL_PARAGRAPH_SEPARATORS)
            || displayed.contains(crate::text_run::is_boxed_control)
        {
            return self.layout_composed(state, context, width, displayed);
        }
        let services = self.services.borrow().clone();
        let dpi = services
            .as_ref()
            .map_or(DEFAULT_LOGICAL_DPI, |services| services.dpi);
        if cell_font_size_at_dpi(state, context, dpi)? == 0.0 {
            return Ok(CellTextLayout::Empty);
        }
        let services = match services {
            Some(services) => services,
            None if [
                TextAttributeKey::Family,
                TextAttributeKey::Style,
                TextAttributeKey::Variant,
                TextAttributeKey::Weight,
                TextAttributeKey::Stretch,
                TextAttributeKey::Language,
                TextAttributeKey::FontGravity,
                TextAttributeKey::FontVariations,
                TextAttributeKey::FontDescriptionFeatures,
                TextAttributeKey::Underline,
                TextAttributeKey::Strikethrough,
            ]
            .iter()
            .any(|key| state.rich_style.is_set(*key))
                || needs_glyph_fallback(context, displayed)? =>
            {
                CellTextServices::for_widget(&context.widget)?
            }
            None => {
                return cell_text_layout(state, context, width, placeholder)
                    .map(CellTextLayout::Scalar);
            }
        };
        let style = &state.rich_style;
        let configured = style.values.font.clone().unwrap_or_default();
        let mut font = services.base_description.clone().unwrap_or_default();
        font.size = 0;
        if style.is_set(TextAttributeKey::Family) {
            font.family = configured.family.clone();
        }
        if style.is_set(TextAttributeKey::Style) {
            font.style = configured.style;
        }
        if style.is_set(TextAttributeKey::Variant) {
            font.variant = configured.variant;
        }
        if style.is_set(TextAttributeKey::Weight) {
            font.weight = configured.weight;
        }
        if style.is_set(TextAttributeKey::Stretch) {
            font.stretch = configured.stretch;
        }
        if style.is_set(TextAttributeKey::FontGravity) {
            font.gravity = configured.gravity;
        }
        if style.is_set(TextAttributeKey::FontVariations) {
            font.variations = configured.variations.clone();
        }
        if style.is_set(TextAttributeKey::FontDescriptionFeatures) {
            font.features = configured.features.clone();
        }
        let has_font = [
            TextAttributeKey::Family,
            TextAttributeKey::Style,
            TextAttributeKey::Variant,
            TextAttributeKey::Weight,
            TextAttributeKey::Stretch,
            TextAttributeKey::FontGravity,
            TextAttributeKey::FontVariations,
            TextAttributeKey::FontDescriptionFeatures,
        ]
        .iter()
        .any(|key| style.is_set(*key));
        let mut values = TextAttributesValues {
            font: has_font.then_some(font),
            ..TextAttributesValues::default()
        };
        if style.is_set(TextAttributeKey::Language) {
            values.language = style.values.language.clone();
        }
        if style.is_set(TextAttributeKey::Underline) {
            values.underline = style.values.underline;
        }
        if style.is_set(TextAttributeKey::Strikethrough) {
            values.strikethrough = style.values.strikethrough;
        }
        values.justification = if state.align_set {
            match state.alignment {
                TextLineAlignment::Start => TextJustification::Left,
                TextLineAlignment::Center => TextJustification::Center,
                TextLineAlignment::End => TextJustification::Right,
            }
        } else {
            TextJustification::Left
        };
        if width.is_some() {
            values.wrap_mode = match cell_wrap_mode(state) {
                TextWrapMode::None => TextAttributeWrap::None,
                TextWrapMode::Character => TextAttributeWrap::Character,
                TextWrapMode::Word => TextAttributeWrap::Word,
                TextWrapMode::WordCharacter => TextAttributeWrap::WordCharacter,
            };
        }
        let text = if placeholder {
            state.placeholder_text.as_deref().unwrap_or("")
        } else {
            state.text.as_deref().unwrap_or("")
        };
        let direction = if context.direction == WidgetLayoutDirection::RightToLeft {
            crate::text_run::TextShapeDirection::RightToLeft
        } else {
            crate::text_run::TextShapeDirection::LeftToRight
        };
        let mut options = ShapedTextLayoutOptions::new(
            PathPoint::new(0.0, 0.0).map_err(source)?,
            width.unwrap_or(MAX_CELL_LAYOUT_WIDTH),
            cell_font_size_at_dpi(state, context, services.dpi)?,
            direction,
        );
        options.missing_glyphs = context.style.missing_glyphs;
        let recorder = CellFontRecording {
            provider: &*services.provider,
            resolved: RefCell::new(None),
        };
        let layout = values
            .shape_paragraph_with_raster(
                &text,
                &recorder,
                options,
                services.script,
                services.dpi,
                context.widget.font_raster_options(),
            )
            .map_err(source)?;
        let layout =
            if width.is_some() && state.ellipsize_set && state.ellipsize != TextEllipsizeMode::None
            {
                let font = recorder
                    .resolved
                    .borrow_mut()
                    .take()
                    .ok_or(CellRendererError::InvalidMetrics)?;
                ShapedTextLayout::from_text_ellipsized_clipped(
                    font,
                    &text,
                    layout.options(),
                    layout.shaping_configuration(),
                    TextEllipsisOptions {
                        mode: state.ellipsize,
                        maximum_lines_per_paragraph: Some(1),
                    },
                )
                .map_err(source)?
            } else {
                layout
            };
        Ok(CellTextLayout::Shaped {
            layout,
            values,
            decorations: services.decorations,
        })
    }
}

fn cell_error_underline(
    x: f64,
    y: f64,
    width: f64,
    thickness: f64,
    color: ProfiledColor,
    flatten: FlattenOptions,
) -> Result<VectorFill, CellRendererError> {
    const WAVE_STEP_THICKNESS: f64 = 2.0;
    const WAVE_AMPLITUDE_THICKNESS: f64 = 2.0;
    let step = thickness * WAVE_STEP_THICKNESS;
    let count = (width / step).ceil().max(1.0);
    if !count.is_finite() {
        return Err(CellRendererError::InvalidMetrics);
    }
    let count = count as usize;
    let mut path = PathBuilder::new();
    for index in 0..=count {
        let point = PathPoint::new(
            x + (index as f64 * step).min(width),
            y + if index % 2 == 0 {
                0.0
            } else {
                thickness * WAVE_AMPLITUDE_THICKNESS
            },
        )
        .map_err(source)?;
        path.push(if index == 0 {
            PathCommand::Move(point)
        } else {
            PathCommand::Line(point)
        })
        .map_err(source)?;
    }
    for index in (0..=count).rev() {
        let point = PathPoint::new(
            x + (index as f64 * step).min(width),
            y + thickness
                + if index % 2 == 0 {
                    0.0
                } else {
                    thickness * WAVE_AMPLITUDE_THICKNESS
                },
        )
        .map_err(source)?;
        path.push(PathCommand::Line(point)).map_err(source)?;
    }
    path.push(PathCommand::Close).map_err(source)?;
    Ok(VectorFill {
        path: Arc::new(path.snapshot().flatten(flatten).map_err(source)?),
        color,
        rule: PathFillRule::NonZero,
    })
}

// A shaped piece of a composed cell line at the origin: advance, and the ascent and descent
// (positive, rise included) it adds to its line.
struct CellComposedPiece {
    layout: CellTextLayout,
    width: f64,
    ascent: f64,
    descent: f64,
}

// Pango's unknown-glyph box geometry (pangocairo hex box info with hinted metrics), derived
// from one font's ascent/descent and the ink extents of the mini font's hex digits.
#[derive(Clone, Copy)]
struct CellHexBox {
    mini_size: f64,
    rows: usize,
    digit_width: f64,
    digit_height: f64,
    pad: f64,
    line_width: f64,
    box_height: f64,
    box_descent: f64,
}

#[derive(Clone)]
enum CellItemKind {
    Text(usize),
    Tab,
    Box(char),
}

#[derive(Clone)]
struct CellItem {
    bytes: Range<usize>,
    kind: CellItemKind,
}

// Logical content of one displayed line: source bytes or an ellipsis styled like a byte.
#[derive(Clone)]
enum CellLinePart {
    Source(Range<usize>),
    Ellipsis(usize),
}

enum CellPlaced {
    Piece(CellComposedPiece),
    Advance(f64),
    Box(char, CellComposedPiece),
}

fn cell_hint(value: f64) -> f64 {
    (value - HEX_BOX_HINT_EPSILON).ceil()
}

fn cell_trailing_space(text: &str) -> usize {
    text.chars()
        .rev()
        .take_while(|character| {
            character.is_whitespace() && !CELL_PARAGRAPH_SEPARATORS.contains(character)
        })
        .map(char::len_utf8)
        .sum()
}

// Hard lines of a multi-paragraph layout: CR, LF, CRLF, U+2028 and U+2029 end a line and are
// not displayed; text ending in a separator keeps a final empty line, as in Pango.
fn cell_hard_lines(text: &str) -> Vec<Range<usize>> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut characters = text.char_indices().peekable();
    while let Some((index, character)) = characters.next() {
        if !CELL_PARAGRAPH_SEPARATORS.contains(&character) {
            continue;
        }
        lines.push(start..index);
        start = index + character.len_utf8();
        if character == '\r' && characters.peek().is_some_and(|(_, next)| *next == '\n') {
            characters.next();
            start += 1;
        }
    }
    lines.push(start..text.len());
    lines
}

fn cell_ink_extent(
    layout: &CellTextLayout,
    context: &CellRenderContext,
) -> Result<(f64, f64), CellRendererError> {
    let fills = layout.vector_fills(context.flatten, context.style.normal.text, false)?;
    Ok(fills
        .iter()
        .filter_map(|fill| fill.path.bounds())
        .reduce(|first, second| first.union(second))
        .map_or((0.0, 0.0), |bounds| {
            (
                bounds.maximum().x() - bounds.minimum().x(),
                bounds.maximum().y() - bounds.minimum().y(),
            )
        }))
}

// Lays out attributed runs, or separators and controls drawn as unknown-glyph boxes; a width
// wraps at wrap-mode break opportunities, or ellipsizes each paragraph to one line.
struct CellComposer<'a> {
    class: &'a TextClass,
    state: &'a CellTextSnapshot,
    context: &'a CellRenderContext,
    text: &'a str,
    runs: &'a [(Range<usize>, Option<Rc<TextTagStyle>>)],
    direction: TextShapeDirection,
    tab_width: Cell<Option<f64>>,
    hex_box: Cell<Option<CellHexBox>>,
}

impl CellComposer<'_> {
    fn run_at(&self, byte: usize) -> usize {
        self.runs
            .partition_point(|(bytes, _)| bytes.end <= byte)
            .min(self.runs.len().saturating_sub(1))
    }

    fn shape(&self, text: &str, run: usize) -> Result<CellComposedPiece, CellRendererError> {
        let style = self.runs.get(run).and_then(|(_, style)| style.as_ref());
        self.class
            .shape_piece(self.state, self.context, text, style, self.direction)
    }

    fn items(&self, bytes: Range<usize>) -> Vec<CellItem> {
        let mut items: Vec<CellItem> = Vec::new();
        for (offset, character) in self.text[bytes.clone()].char_indices() {
            let start = bytes.start + offset;
            let end = start + character.len_utf8();
            let kind = if character == '\t' {
                CellItemKind::Tab
            } else if self.state.single_paragraph_mode
                && CELL_PARAGRAPH_SEPARATORS.contains(&character)
                || crate::text_run::is_boxed_control(character)
            {
                CellItemKind::Box(character)
            } else {
                CellItemKind::Text(self.run_at(start))
            };
            if let (Some(last), CellItemKind::Text(run)) = (items.last_mut(), &kind) {
                if matches!(last.kind, CellItemKind::Text(previous) if previous == *run) {
                    last.bytes.end = end;
                    continue;
                }
            }
            items.push(CellItem {
                bytes: start..end,
                kind,
            });
        }
        items
    }

    fn tab_advance(&self, x: f64) -> Result<f64, CellRendererError> {
        let width = match self.tab_width.get() {
            Some(width) => width,
            None => {
                let width = self.shape(" ", 0)?.width * CELL_TAB_SPACES;
                self.tab_width.set(Some(width));
                width
            }
        };
        if width <= 0.0 {
            return Ok(0.0);
        }
        Ok(((x / width).floor() + 1.0) * width - x)
    }

    fn hex_box(&self) -> Result<CellHexBox, CellRendererError> {
        if let Some(info) = self.hex_box.get() {
            return Ok(info);
        }
        let services = self.class.services.borrow().clone();
        let dpi = services
            .as_ref()
            .map_or(DEFAULT_LOGICAL_DPI, |services| services.dpi);
        let size = cell_font_size_at_dpi(self.state, self.context, dpi)?;
        let font = self.shape(" ", 0)?;
        let mut mini_size = cell_hint(size / HEX_BOX_MINI_SIZE_DIVISOR);
        let mut rows = HEX_BOX_ROWS;
        if mini_size < HEX_BOX_SINGLE_ROW_MINI_SIZE {
            rows = 1;
            mini_size = (size - 1.0).max(0.0).min(HEX_BOX_SINGLE_ROW_MINI_SIZE);
        }
        let (mut digit_width, mut digit_height) = (0.0_f64, 0.0_f64);
        for digit in HEX_BOX_DIGITS.chars() {
            let (layout, _) = self.mini_digit(digit, mini_size)?;
            let (width, height) = cell_ink_extent(&layout, self.context)?;
            digit_width = digit_width.max(width);
            digit_height = digit_height.max(height);
        }
        let height = font.ascent + font.descent;
        let pad = cell_hint((height / HEX_BOX_PAD_DIVISOR).min(mini_size));
        let (digit_width, digit_height) = (cell_hint(digit_width), cell_hint(digit_height));
        let box_height = 3.0 * pad + rows as f64 * (pad + digit_height);
        let box_descent = if rows == 1 || box_height <= font.ascent {
            2.0 * pad
        } else if box_height <= height - 2.0 * pad {
            2.0 * pad + box_height - font.ascent
        } else {
            font.descent * box_height / height
        };
        let info = CellHexBox {
            mini_size,
            rows,
            digit_width,
            digit_height,
            pad,
            line_width: pad,
            box_height,
            box_descent,
        };
        self.hex_box.set(Some(info));
        Ok(info)
    }

    // One hex digit in Pango's monospace mini font, with its ascent above the baseline.
    fn mini_digit(
        &self,
        digit: char,
        size: f64,
    ) -> Result<(CellTextLayout, f64), CellRendererError> {
        let origin = PathPoint::new(0.0, 0.0).map_err(source)?;
        let text = digit.to_string();
        let services = self.class.services.borrow().clone();
        let Some(services) = services else {
            let mut options = TextLayoutOptions::new(origin, MAX_CELL_LAYOUT_WIDTH, size);
            options.missing_glyphs = self.context.style.missing_glyphs;
            let layout =
                TextLayout::from_text(self.context.font.clone(), &text, options).map_err(source)?;
            let ascent = layout
                .lines()
                .first()
                .map_or(0.0, |line| line.run().line_metrics().ascent);
            return Ok((CellTextLayout::Scalar(layout), ascent));
        };
        let values = TextAttributesValues {
            font: Some(TextFontDescription {
                family: Some(HEX_BOX_MONOSPACE_FAMILY.to_owned()),
                size: 0,
                ..TextFontDescription::default()
            }),
            ..TextAttributesValues::default()
        };
        let mut options = ShapedTextLayoutOptions::new(
            origin,
            MAX_CELL_LAYOUT_WIDTH,
            size,
            TextShapeDirection::LeftToRight,
        );
        options.missing_glyphs = self.context.style.missing_glyphs;
        let layout = values
            .shape_paragraph_with_raster(
                &text,
                &*services.provider,
                options,
                services.script,
                services.dpi,
                self.context.widget.font_raster_options(),
            )
            .map_err(source)?;
        let ascent = layout.line_metrics().ascent;
        Ok((
            CellTextLayout::Shaped {
                layout,
                values,
                decorations: services.decorations,
            },
            ascent,
        ))
    }

    fn box_width(&self, character: char) -> Result<f64, CellRendererError> {
        let info = self.hex_box()?;
        let (_, _, columns) = crate::text_run::hex_box_label(character, info.rows);
        Ok(HEX_BOX_LOGICAL_PADS * info.pad + columns as f64 * (info.digit_width + info.pad))
    }

    fn measure(&self, bytes: Range<usize>, x: f64) -> Result<f64, CellRendererError> {
        let mut width = 0.0;
        for item in self.items(bytes) {
            width += match item.kind {
                CellItemKind::Text(run) => self.shape(&self.text[item.bytes], run)?.width,
                CellItemKind::Tab => self.tab_advance(x + width)?,
                CellItemKind::Box(character) => self.box_width(character)?,
            };
        }
        Ok(width)
    }

    // Cursor positions of a line, as absolute byte offsets including both ends.
    fn clusters(&self, line: &Range<usize>) -> Result<Vec<usize>, CellRendererError> {
        let text = &self.text[line.clone()];
        let map = TextCursorMap::new(text, text.chars().count()).map_err(source)?;
        let mut clusters: Vec<usize> = map
            .boundaries()
            .iter()
            .map(|boundary| line.start + boundary.byte_offset)
            .collect();
        clusters.extend([line.start, line.end]);
        clusters.sort_unstable();
        clusters.dedup();
        Ok(clusters)
    }

    // Greedy Pango-style breaking: a unit moves to the next line when its text, without its
    // trailing spaces, overflows; word-char mode breaks an overlong word at clusters.
    fn break_line(
        &self,
        line: Range<usize>,
        limit: f64,
        mode: TextWrapMode,
    ) -> Result<Vec<Range<usize>>, CellRendererError> {
        if mode == TextWrapMode::None || self.measure(line.clone(), 0.0)? <= limit {
            return Ok(vec![line]);
        }
        let clusters = self.clusters(&line)?;
        let candidates = if mode == TextWrapMode::Character {
            clusters.clone()
        } else {
            let text = &self.text[line.clone()];
            let map = TextLineBreakMap::new(text, text.chars().count()).map_err(source)?;
            let mut candidates: Vec<usize> = map
                .boundaries()
                .iter()
                .filter(|boundary| boundary.opportunity != TextLineBreak::Prohibited)
                .map(|boundary| line.start + boundary.position.byte_offset)
                .collect();
            candidates.extend([line.start, line.end]);
            candidates.sort_unstable();
            candidates.dedup();
            candidates
        };
        let mut lines = Vec::new();
        let mut start = line.start;
        let mut x = 0.0;
        for pair in candidates.windows(2) {
            let (unit_start, unit_end) = (pair[0], pair[1]);
            let body_end = unit_end - cell_trailing_space(&self.text[unit_start..unit_end]);
            let mut body = self.measure(unit_start..body_end, x)?;
            if start < unit_start && x + body > limit {
                lines.push(start..unit_start);
                start = unit_start;
                x = 0.0;
                body = self.measure(unit_start..body_end, x)?;
            }
            if start == unit_start && body > limit && mode == TextWrapMode::WordCharacter {
                let inner: Vec<usize> = clusters
                    .iter()
                    .copied()
                    .filter(|offset| (unit_start..=body_end).contains(offset))
                    .collect();
                for cluster in inner.windows(2) {
                    let mut width = self.measure(cluster[0]..cluster[1], x)?;
                    if start < cluster[0] && x + width > limit {
                        lines.push(start..cluster[0]);
                        start = cluster[0];
                        x = 0.0;
                        width = self.measure(cluster[0]..cluster[1], x)?;
                    }
                    x += width;
                }
            } else {
                x += body;
            }
            x += self.measure(body_end..unit_end, x)?;
        }
        lines.push(start..line.end);
        Ok(lines)
    }

    // Pango ellipsizes whole clusters; the middle gap grows toward the side nearer the centre
    // of the line, and the ellipsis takes the style of the first omitted byte.
    fn ellipsize_line(
        &self,
        line: Range<usize>,
        limit: f64,
        mode: TextEllipsizeMode,
    ) -> Result<Vec<CellLinePart>, CellRendererError> {
        let full = self.measure(line.clone(), 0.0)?;
        if mode == TextEllipsizeMode::None || full <= limit {
            return Ok(vec![CellLinePart::Source(line)]);
        }
        let clusters = self.clusters(&line)?;
        let count = clusters.len() - 1;
        let mut prefix = vec![0.0];
        for pair in clusters.windows(2) {
            let width = self.measure(pair[0]..pair[1], 0.0)?;
            prefix.push(prefix[prefix.len() - 1] + width);
        }
        let mut ellipsis_widths: Vec<Option<f64>> = vec![None; self.runs.len().max(1)];
        let mut ellipsis = |index: usize| -> Result<f64, CellRendererError> {
            let run = self.run_at(clusters[index]);
            if let Some(width) = ellipsis_widths[run] {
                return Ok(width);
            }
            let width = self.shape(CELL_ELLIPSIS, run)?.width;
            ellipsis_widths[run] = Some(width);
            Ok(width)
        };
        let total = prefix[count];
        let (keep_start, keep_end) = match mode {
            TextEllipsizeMode::Start => {
                let mut start = count;
                for index in 1..=count {
                    if ellipsis(0)? + total - prefix[index] <= limit {
                        start = index;
                        break;
                    }
                }
                (0, start)
            }
            TextEllipsizeMode::Middle => {
                let centre = total / 2.0;
                let mut gap_start = prefix
                    .partition_point(|width| *width <= centre)
                    .saturating_sub(1)
                    .min(count - 1);
                let mut gap_end = gap_start + 1;
                while prefix[gap_start] + ellipsis(gap_start)? + total - prefix[gap_end] > limit
                    && (gap_start > 0 || gap_end < count)
                {
                    if gap_start > 0
                        && (gap_end == count
                            || centre - prefix[gap_start] < prefix[gap_end] - centre)
                    {
                        gap_start -= 1;
                    } else {
                        gap_end += 1;
                    }
                }
                (gap_start, gap_end)
            }
            _ => {
                let mut end = 0;
                for index in (0..count).rev() {
                    if prefix[index] + ellipsis(index)? <= limit {
                        end = index;
                        break;
                    }
                }
                (end, count)
            }
        };
        let mut parts = Vec::new();
        if keep_start > 0 {
            parts.push(CellLinePart::Source(clusters[0]..clusters[keep_start]));
        }
        parts.push(CellLinePart::Ellipsis(clusters[keep_start]));
        if keep_end < count {
            parts.push(CellLinePart::Source(clusters[keep_end]..clusters[count]));
        }
        Ok(parts)
    }

    // Places one line's pieces at top (visual order reversed for a right-to-left paragraph)
    // and returns the line with its height.
    fn build_line(
        &self,
        parts: &[CellLinePart],
        top: f64,
        right_to_left: bool,
    ) -> Result<(CellComposedLine, f64), CellRendererError> {
        let mut placed = Vec::new();
        let mut x = 0.0;
        let mut first_byte = None;
        for part in parts {
            match part {
                CellLinePart::Source(bytes) => {
                    first_byte.get_or_insert(bytes.start);
                    for item in self.items(bytes.clone()) {
                        let entry = match item.kind {
                            CellItemKind::Text(run) => {
                                CellPlaced::Piece(self.shape(&self.text[item.bytes], run)?)
                            }
                            CellItemKind::Tab => CellPlaced::Advance(self.tab_advance(x)?),
                            CellItemKind::Box(character) => {
                                let mut font = self.shape(" ", self.run_at(item.bytes.start))?;
                                font.width = self.box_width(character)?;
                                CellPlaced::Box(character, font)
                            }
                        };
                        x += match &entry {
                            CellPlaced::Piece(piece) | CellPlaced::Box(_, piece) => piece.width,
                            CellPlaced::Advance(width) => *width,
                        };
                        placed.push(entry);
                    }
                }
                CellLinePart::Ellipsis(byte) => {
                    first_byte.get_or_insert(*byte);
                    let piece = self.shape(CELL_ELLIPSIS, self.run_at(*byte))?;
                    x += piece.width;
                    placed.push(CellPlaced::Piece(piece));
                }
            }
        }
        if right_to_left {
            placed.reverse();
        }
        let (mut ascent, mut descent) = (0.0_f64, 0.0_f64);
        for entry in &placed {
            if let CellPlaced::Piece(piece) | CellPlaced::Box(_, piece) = entry {
                ascent = ascent.max(piece.ascent);
                descent = descent.max(piece.descent);
            }
        }
        if !placed
            .iter()
            .any(|entry| matches!(entry, CellPlaced::Piece(_) | CellPlaced::Box(..)))
        {
            let font = self.shape(" ", self.run_at(first_byte.unwrap_or(0)))?;
            ascent = font.ascent;
            descent = font.descent;
        }
        let mut fragments = Vec::new();
        let mut pen = 0.0;
        for entry in placed {
            match entry {
                CellPlaced::Piece(piece) => {
                    fragments.push(CellTextFragment {
                        layout: piece.layout,
                        x: pen,
                        y: top + ascent - piece.ascent,
                    });
                    pen += piece.width;
                }
                CellPlaced::Advance(width) => pen += width,
                CellPlaced::Box(character, piece) => {
                    self.push_box(&mut fragments, character, pen, top + ascent, piece.width)?;
                    pen += piece.width;
                }
            }
        }
        Ok((
            CellComposedLine {
                fragments,
                width: pen,
            },
            ascent + descent,
        ))
    }

    // Draws an unknown-glyph box as pangocairo does: a frame inset by pads, then the label's
    // mini-font characters in rows that end two pads above the box bottom.
    fn push_box(
        &self,
        fragments: &mut Vec<CellTextFragment>,
        character: char,
        x: f64,
        baseline: f64,
        width: f64,
    ) -> Result<(), CellRendererError> {
        let info = self.hex_box()?;
        let (label, rows, columns) = crate::text_run::hex_box_label(character, info.rows);
        fragments.push(CellTextFragment {
            layout: CellTextLayout::Frame {
                origin: PathPoint::new(0.0, 0.0).map_err(source)?,
                width: width - HEX_BOX_FRAME_INSET_PADS * info.pad,
                height: info.box_height - info.pad,
                line_width: info.line_width,
            },
            x: x + HEX_BOX_FRAME_LEFT_PADS * info.pad,
            y: baseline + info.box_descent - info.box_height + HEX_BOX_FRAME_TOP_PADS * info.pad,
        });
        let digits_x = x + HEX_BOX_DIGIT_LEFT_PADS * info.pad;
        let digits_y = baseline + info.box_descent - HEX_BOX_DIGIT_BOTTOM_PADS * info.pad;
        for (index, digit) in label.chars().enumerate() {
            let (row, column) = (index / columns, index % columns);
            let (layout, ascent) = self.mini_digit(digit, info.mini_size)?;
            fragments.push(CellTextFragment {
                layout,
                x: digits_x + column as f64 * (info.digit_width + info.pad),
                y: digits_y - (rows - 1 - row) as f64 * (info.digit_height + info.pad) - ascent,
            });
        }
        Ok(())
    }

    fn layout(&self, width: Option<f64>) -> Result<CellTextLayout, CellRendererError> {
        let hard_lines = if self.state.single_paragraph_mode {
            vec![0..self.text.len()]
        } else {
            cell_hard_lines(self.text)
        };
        let ellipsize = (self.state.ellipsize_set
            && self.state.ellipsize != TextEllipsizeMode::None)
            .then_some(self.state.ellipsize);
        let fallback = self.context.direction == WidgetLayoutDirection::RightToLeft;
        let mut lines = Vec::new();
        let mut top = 0.0;
        for hard_line in hard_lines {
            let right_to_left = layout_base_direction(&self.text[hard_line.clone()])
                .map_or(fallback, |direction| {
                    direction == TextBidiDirection::RightToLeft
                });
            let displayed = match (width, ellipsize) {
                (Some(limit), Some(mode)) => vec![self.ellipsize_line(hard_line, limit, mode)?],
                (Some(limit), None) => self
                    .break_line(hard_line, limit, cell_wrap_mode(self.state))?
                    .into_iter()
                    .map(|line| vec![CellLinePart::Source(line)])
                    .collect(),
                (None, _) => vec![vec![CellLinePart::Source(hard_line)]],
            };
            for parts in displayed {
                let (line, height) = self.build_line(&parts, top, right_to_left)?;
                top += height;
                lines.push(line);
            }
        }
        let width = lines.iter().map(|line| line.width).fold(0.0, f64::max);
        checked_extent(width)?;
        checked_extent(top)?;
        Ok(CellTextLayout::Composed {
            lines,
            width,
            height: top,
        })
    }
}

impl TextClass {
    // Attributed cell runs, or the whole text as one plain run in single-paragraph mode.
    fn layout_composed(
        &self,
        state: &CellTextSnapshot,
        context: &CellRenderContext,
        width: Option<f64>,
        text: &str,
    ) -> Result<CellTextLayout, CellRendererError> {
        let mut runs: Vec<(Range<usize>, Option<Rc<TextTagStyle>>)> = Vec::new();
        match state.attributes.as_ref().filter(|runs| !runs.is_empty()) {
            None => runs.push((0..text.len(), None)),
            Some(attributes) => {
                let plain = Rc::new(TextTagStyle::default());
                let mut position = 0;
                for run in attributes.iter() {
                    if run.bytes.start < position
                        || run.bytes.end > text.len()
                        || !text.is_char_boundary(run.bytes.start)
                        || !text.is_char_boundary(run.bytes.end)
                    {
                        return Err(CellRendererError::InvalidValue);
                    }
                    if position < run.bytes.start {
                        runs.push((position..run.bytes.start, Some(plain.clone())));
                    }
                    if !run.bytes.is_empty() {
                        runs.push((run.bytes.clone(), Some(run.style.clone())));
                    }
                    position = run.bytes.end;
                }
                if position < text.len() || runs.is_empty() {
                    runs.push((position..text.len(), Some(plain)));
                }
            }
        }
        let direction = if layout_base_direction(text).map_or(
            context.direction == WidgetLayoutDirection::RightToLeft,
            |direction| direction == TextBidiDirection::RightToLeft,
        ) {
            TextShapeDirection::RightToLeft
        } else {
            TextShapeDirection::LeftToRight
        };
        CellComposer {
            class: self,
            state,
            context,
            text,
            runs: &runs,
            direction,
            tab_width: Cell::new(None),
            hex_box: Cell::new(None),
        }
        .layout(width)
    }

    // Shapes one run of composed text on a single unbounded line: plain text through the
    // cell's own layout, attributed text with the run style under the renderer's overrides.
    fn shape_piece(
        &self,
        state: &CellTextSnapshot,
        context: &CellRenderContext,
        text: &str,
        style: Option<&Rc<TextTagStyle>>,
        direction: TextShapeDirection,
    ) -> Result<CellComposedPiece, CellRendererError> {
        let Some(style) = style else {
            let mut plain = state.clone();
            plain.text = Some(text.to_owned());
            plain.attributes = None;
            plain.single_paragraph_mode = false;
            plain.ellipsize_set = false;
            let layout = self.layout(&plain, context, None, false)?;
            let metrics = match &layout {
                CellTextLayout::Scalar(layout) => {
                    layout.lines().first().map(|line| line.run().line_metrics())
                }
                CellTextLayout::Shaped { layout, .. } => Some(layout.line_metrics()),
                _ => None,
            };
            return Ok(CellComposedPiece {
                width: text_width(&layout),
                ascent: metrics.map_or(0.0, |metrics| metrics.ascent),
                descent: metrics.map_or(0.0, |metrics| -metrics.descent),
                layout,
            });
        };
        let services = self.services.borrow().clone();
        let services = match services {
            Some(services) => services,
            None => CellTextServices::for_widget(&context.widget)?,
        };
        let mut font = services.base_description.clone();
        if let Some(font) = &mut font {
            font.size = 0;
        }
        let base = TextAttributesValues {
            font,
            ..TextAttributesValues::default()
        };
        let overrides = Rc::new(state.rich_style.clone());
        let mut values =
            crate::text_attributes::resolve_text_attributes(&base, &[style.clone(), overrides])
                .map_err(source)?;
        if state.scale_set && state.scale != 1.0 {
            values.font_scale = state.scale;
        }
        let rise = if state.rise_set {
            0.0
        } else {
            f64::from(values.rise) / PANGO_SCALE
        };
        values.rise = 0;
        let mut options = ShapedTextLayoutOptions::new(
            PathPoint::new(0.0, 0.0).map_err(source)?,
            MAX_CELL_LAYOUT_WIDTH,
            context.style.font_size,
            direction,
        );
        options.missing_glyphs = context.style.missing_glyphs;
        if (style.is_set(TextAttributeKey::Size) || state.rich_style.is_set(TextAttributeKey::Size))
            && values.font.as_ref().is_some_and(|font| font.size == 0)
        {
            options.font_size = 0.0;
        }
        let layout = values
            .shape_paragraph_with_raster(
                text,
                &*services.provider,
                options,
                services.script,
                services.dpi,
                context.widget.font_raster_options(),
            )
            .map_err(source)?;
        if layout.lines().len() != 1 {
            return Err(CellRendererError::InvalidMetrics);
        }
        let metrics = layout.line_metrics();
        let width = layout.lines().first().map_or(0.0, |line| line.width());
        checked_extent(width)?;
        Ok(CellComposedPiece {
            layout: CellTextLayout::Shaped {
                layout,
                values,
                decorations: services.decorations,
            },
            width,
            ascent: metrics.ascent + rise,
            descent: -metrics.descent - rise,
        })
    }
}
