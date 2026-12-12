//! Module: hex_toolkit.level_bar
//! Purpose: Own finite source-derived levels/offsets and actual block geometry.
//! Created: 2026-10-06
//! Architecture: WidgetState/Signal own the concrete body and typed callbacks; a weak
//! WidgetClass measures, allocates and paints the trough and block CSS sub-nodes the widget
//! style context resolves, and caller-resolved requests remain available as rectangle paths.
//! GTK3.24.52 gtklevelbar.c, Cosimo Cecchi and GTK contributors, LGPL-2.0-or-later,
//! informs this independent translation.

use crate::box_layout::{BoxMeasurement, BoxOrientation};
use crate::container::{CssBoxExtents, draw_css_style_box};
use crate::css::{CssComputedStyle, CssNode, CssSiblingPosition};
use crate::geometry::{GdkRectangle, GeometryError, PixelRect};
use crate::layout::{LayoutError, RequestedSize};
use crate::signal::{HandlerId, Signal};
use crate::vector_path::{
    FlattenOptions, FlattenedPath, PathBuilder, PathCommand, PathError, PathPoint,
};
use crate::widget::{
    WidgetChange, WidgetClass, WidgetClassError, WidgetDraw, WidgetError, WidgetState,
};
use crate::widget_layout::{WidgetAxisSize, WidgetLayoutAxis, WidgetLayoutDirection};
use crate::widget_object::WidgetObject;
use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::{Rc, Weak};
use std::sync::Arc;

/// Upstream default low offset name.
pub const LEVEL_BAR_OFFSET_LOW: &str = "low";
/// Upstream default high offset name.
pub const LEVEL_BAR_OFFSET_HIGH: &str = "high";
/// Upstream default full offset name.
pub const LEVEL_BAR_OFFSET_FULL: &str = "full";
/// Upstream default low threshold.
pub const LEVEL_BAR_DEFAULT_LOW: f64 = 0.25;
/// Upstream default high threshold.
pub const LEVEL_BAR_DEFAULT_HIGH: f64 = 0.75;
/// Upstream default full threshold and maximum.
pub const LEVEL_BAR_DEFAULT_FULL: f64 = 1.0;
const CONTINUOUS_NODE_COUNT: usize = 2;
const TROUGH_NODE: &str = "trough";
const BLOCK_NODE: &str = "block";
const FILLED_CLASS: &str = "filled";
const EMPTY_CLASS: &str = "empty";

/// Upstream display mode, independent of native CSS node creation.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LevelBarMode {
    #[default]
    Continuous,
    Discrete,
}

/// Owned offset list entry. Equal thresholds insert newest first, matching the
/// source sorted-list comparator; None names are distinct from empty names.
#[derive(Clone, Debug, PartialEq)]
pub struct LevelBarOffset {
    pub name: Option<Arc<str>>,
    /// Exact finite threshold, possibly outside bounds after a minimum change.
    pub value: f64,
}

/// Committed property cause, emitted after the state change. Bound-triggered value changes
/// precede the bound change.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LevelBarChange {
    Value,
    /// Minimum change, without offset clamping.
    Minimum,
    /// Maximum change, including silent offset clamping.
    Maximum,
    Mode,
    Orientation,
    Inverted,
    Direction,
    OffsetSet(Option<Arc<str>>),
    OffsetRemoved(Option<Arc<str>>),
}

impl LevelBarChange {
    /// The GObject property a change notifies; direction and offsets are not properties.
    pub fn property_name(&self) -> Option<&'static str> {
        match self {
            Self::Value => Some("value"),
            Self::Minimum => Some("min-value"),
            Self::Maximum => Some("max-value"),
            Self::Mode => Some("mode"),
            Self::Orientation => Some("orientation"),
            Self::Inverted => Some("inverted"),
            Self::Direction | Self::OffsetSet(_) | Self::OffsetRemoved(_) => None,
        }
    }
}

/// Source add_offset_value signal payload; removal and bound clamping do not emit it.
#[derive(Clone, Debug)]
pub struct LevelBarOffsetChange {
    pub name: Option<Arc<str>>,
    pub previous: Option<f64>,
    pub value: f64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LevelBarError {
    Widget(WidgetError),
    /// Finite numeric value required.
    NonFinite,
    NegativeBound,
    /// Continuous fill leaves the signed C domain.
    NumericDomain,
    /// New offset must lie in the literal current inclusive interval.
    OffsetOutsideInterval,
    /// Detailed offset observers need a nonempty name.
    InvalidOffsetName,
    /// Unknown property name or mismatched value type.
    InvalidProperty,
    /// Caller block metrics do not name every physical node exactly once.
    InvalidMetrics,
    /// Zero continuous interval or nonfinite fraction is undefined for allocation.
    UndefinedFill,
    /// The trough or block CSS nodes could not be resolved from the widget style context.
    Style,
    /// Signed extent or rectangle-offset arithmetic overflowed.
    ArithmeticOverflow,
    Layout(LayoutError),
    Geometry(GeometryError),
    Path(PathError),
    /// A guarded geometry no longer describes this bar: another bar, a committed change since
    /// the capture (also a reverted one), reparenting, destruction or drop.
    Stale(crate::widget_object::WidgetAncestryError),
}

impl From<WidgetError> for LevelBarError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<LayoutError> for LevelBarError {
    fn from(error: LayoutError) -> Self {
        Self::Layout(error)
    }
}

impl From<GeometryError> for LevelBarError {
    fn from(error: GeometryError) -> Self {
        Self::Geometry(error)
    }
}

impl From<PathError> for LevelBarError {
    fn from(error: PathError) -> Self {
        Self::Path(error)
    }
}

impl fmt::Display for LevelBarError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "level bar rejected: {self:?}")
    }
}

impl std::error::Error for LevelBarError {}

fn finite(value: f64) -> Result<(), LevelBarError> {
    if value.is_finite() {
        Ok(())
    } else {
        Err(LevelBarError::NonFinite)
    }
}

fn bound(value: f64) -> Result<(), LevelBarError> {
    finite(value)?;
    if value < 0.0 {
        Err(LevelBarError::NegativeBound)
    } else {
        Ok(())
    }
}

// C rounds into gint; Rust float casts saturate instead of invoking undefined behavior.
fn rounded(value: f64) -> i64 {
    i64::from(value.round() as i32)
}

fn ensure_offset(offsets: &mut Vec<LevelBarOffset>, name: Option<Arc<str>>, value: f64) {
    if let Some(index) = offsets
        .iter()
        .position(|offset| offset.name.as_deref() == name.as_deref())
    {
        offsets.remove(index);
    }
    let position = offsets.partition_point(|offset| offset.value < value);
    offsets.insert(position, LevelBarOffset { name, value });
}

#[derive(Clone)]
struct State {
    value: f64,
    minimum: f64,
    maximum: f64,
    mode: LevelBarMode,
    orientation: BoxOrientation,
    inverted: bool,
    direction: WidgetLayoutDirection,
    offsets: Vec<LevelBarOffset>,
}

impl State {
    fn effective_inverted(&self) -> bool {
        self.inverted
            ^ (self.orientation == BoxOrientation::Horizontal
                && self.direction == WidgetLayoutDirection::RightToLeft)
    }

    // Nullable names do not stop the source search; empty names do.
    fn value_class(&self) -> Option<Arc<str>> {
        self.offsets.iter().enumerate().find_map(|(index, offset)| {
            let selected = self.value <= offset.value
                && (index == 0 || self.offsets[index - 1].value < self.value);
            if selected { offset.name.clone() } else { None }
        })
    }

    fn num_blocks(&self) -> usize {
        match self.mode {
            LevelBarMode::Continuous => 1,
            LevelBarMode::Discrete => {
                (rounded(self.maximum) - rounded(self.minimum)).max(1) as usize
            }
        }
    }

    fn num_nodes(&self) -> usize {
        match self.mode {
            LevelBarMode::Continuous => CONTINUOUS_NODE_COUNT,
            LevelBarMode::Discrete => self.num_blocks(),
        }
    }

    // gtk_level_bar_update_level_style_classes: filled nodes count from the inverted end.
    fn node_filled(&self, index: usize) -> bool {
        let (count, filled) = (self.num_nodes(), self.num_filled());
        if self.effective_inverted() {
            index >= count - filled
        } else {
            index < filled
        }
    }

    fn num_filled(&self) -> usize {
        match self.mode {
            LevelBarMode::Continuous => 1,
            LevelBarMode::Discrete => ((rounded(self.value) - rounded(self.minimum)).max(0)
                as usize)
                .min(self.num_blocks()),
        }
    }
}

#[derive(Clone, Copy)]
enum Invalidate {
    Draw,
    Allocate,
    Resize,
}

struct Inner {
    widget: WidgetState,
    state: RefCell<State>,
    changed: Signal<LevelBarChange>,
    offset_changed: Signal<LevelBarOffsetChange>,
    class_error: RefCell<Option<LevelBarError>>,
    /// Advances on every committed state write.
    revision: Cell<u64>,
}

/// Concrete windowless Rust body; programmatic values need no input eligibility.
/// Capture WeakLevelBar in callbacks to avoid retaining a cycle through its signals.
#[derive(Clone)]
pub struct LevelBar {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakLevelBar {
    inner: Weak<Inner>,
}

impl WeakLevelBar {
    pub fn upgrade(&self) -> Option<LevelBar> {
        self.inner.upgrade().map(|inner| LevelBar { inner })
    }
}

impl Default for LevelBar {
    fn default() -> Self {
        Self::new()
    }
}

impl WidgetObject for LevelBar {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LevelBarPropertyValue {
    Number(f64),
    Mode(LevelBarMode),
    Boolean(bool),
}

impl LevelBar {
    /// gtk_level_bar_new: hidden, sensitive, continuous 0..1 with the low/high/full offsets, a
    /// levelbar node with horizontal and continuous classes, and the widget's text direction.
    pub fn new() -> Self {
        let offset = |name, value| LevelBarOffset {
            name: Some(Arc::from(name)),
            value,
        };
        let bar = Self {
            inner: Rc::new_cyclic(|weak| {
                let widget = WidgetState::with_builtin_class(
                    Rc::new(LevelBarWidgetClass(weak.clone())),
                    "GtkLevelBar",
                    "levelbar",
                );
                let direction = widget.direction();
                Inner {
                    widget,
                    state: RefCell::new(State {
                        value: 0.0,
                        minimum: 0.0,
                        maximum: LEVEL_BAR_DEFAULT_FULL,
                        mode: LevelBarMode::Continuous,
                        orientation: BoxOrientation::Horizontal,
                        inverted: false,
                        direction,
                        offsets: vec![
                            offset(LEVEL_BAR_OFFSET_LOW, LEVEL_BAR_DEFAULT_LOW),
                            offset(LEVEL_BAR_OFFSET_HIGH, LEVEL_BAR_DEFAULT_HIGH),
                            offset(LEVEL_BAR_OFFSET_FULL, LEVEL_BAR_DEFAULT_FULL),
                        ],
                    }),
                    changed: Signal::new(),
                    offset_changed: Signal::new(),
                    class_error: RefCell::new(None),
                    revision: Cell::new(0),
                }
            }),
        };
        let weak = bar.downgrade();
        bar.widget()
            .set_owned_body_capture(move || {
                weak.upgrade().map(crate::widget_object::OwnedWidget::new)
            })
            .expect("fresh level bar body capture");
        // Dispose destroys the offset-changed handlers, even those pending in an emission.
        let weak = bar.downgrade();
        bar.widget()
            .connect_changed(move |change| {
                if let (WidgetChange::Destroyed, Some(bar)) = (change, weak.upgrade()) {
                    bar.inner.offset_changed.disconnect_all();
                }
            })
            .expect("fresh level bar is live");
        bar.sync_node_classes()
            .expect("fresh level bar node classes");
        bar.widget()
            .style_class()
            .set_accessible_role(crate::accessibility::AccessibleRole::LEVEL_BAR);
        bar
    }

    // The widget node carries the orientation and mode classes GtkOrientable and
    // update_mode_style_classes set.
    fn sync_node_classes(&self) -> Result<(), LevelBarError> {
        let context = self
            .widget()
            .get_style_context()
            .map_err(|_| LevelBarError::Style)?;
        let (orientation, mode) = (self.orientation(), self.mode());
        let (add, remove) = match orientation {
            BoxOrientation::Horizontal => ("horizontal", "vertical"),
            BoxOrientation::Vertical => ("vertical", "horizontal"),
        };
        context.remove_class(remove);
        context.add_class(add).map_err(|_| LevelBarError::Style)?;
        let (add, remove) = match mode {
            LevelBarMode::Continuous => ("continuous", "discrete"),
            LevelBarMode::Discrete => ("discrete", "continuous"),
        };
        context.remove_class(remove);
        context.add_class(add).map_err(|_| LevelBarError::Style)
    }

    /// The last measure or allocation failure of the widget class, cleared on read.
    pub fn take_class_error(&self) -> Option<LevelBarError> {
        self.inner.class_error.borrow_mut().take()
    }

    /// Source construction order applies minimum then maximum; crossing bounds is
    /// retained rather than sorted, and default offsets clamp only on maximum change.
    pub fn new_for_interval(minimum: f64, maximum: f64) -> Result<Self, LevelBarError> {
        bound(minimum)?;
        bound(maximum)?;
        let bar = Self::new();
        bar.set_min_value(minimum)?;
        bar.set_max_value(maximum)?;
        Ok(bar)
    }

    pub fn widget(&self) -> WidgetState {
        self.inner.widget.clone()
    }

    pub fn downgrade(&self) -> WeakLevelBar {
        WeakLevelBar {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn value(&self) -> f64 {
        self.inner.state.borrow().value
    }

    pub fn min_value(&self) -> f64 {
        self.inner.state.borrow().minimum
    }

    pub fn max_value(&self) -> f64 {
        self.inner.state.borrow().maximum
    }

    pub fn mode(&self) -> LevelBarMode {
        self.inner.state.borrow().mode
    }

    pub fn orientation(&self) -> BoxOrientation {
        self.inner.state.borrow().orientation
    }

    pub fn inverted(&self) -> bool {
        self.inner.state.borrow().inverted
    }

    pub fn direction(&self) -> WidgetLayoutDirection {
        self.inner.state.borrow().direction
    }

    /// Sorted offset list in source order.
    pub fn offsets(&self) -> Vec<LevelBarOffset> {
        self.inner.state.borrow().offsets.clone()
    }

    /// Exact source threshold lookup; None queries the anonymous name.
    pub fn get_offset_value(&self, name: Option<&str>) -> Option<f64> {
        self.inner
            .state
            .borrow()
            .offsets
            .iter()
            .find(|offset| offset.name.as_deref() == name)
            .map(|offset| offset.value)
    }

    pub fn mode_class(&self) -> &'static str {
        match self.mode() {
            LevelBarMode::Continuous => "continuous",
            LevelBarMode::Discrete => "discrete",
        }
    }

    /// Horizontal RTL reverses stored inversion; vertical direction does not.
    pub fn effective_inverted(&self) -> bool {
        self.inner.state.borrow().effective_inverted()
    }

    /// Source threshold class selection, including None above the last threshold.
    pub fn value_class(&self) -> Option<Arc<str>> {
        self.inner.state.borrow().value_class()
    }

    /// Continuous uses one logical block; discrete uses max(1,round(max)-round(min)).
    pub fn num_blocks(&self) -> usize {
        self.inner.state.borrow().num_blocks()
    }

    /// Physical gadget node count; continuous has both empty and filled nodes.
    pub fn num_nodes(&self) -> usize {
        self.inner.state.borrow().num_nodes()
    }

    // Queue invalidation first, so a destroyed body refuses before any state change.
    fn update(
        &self,
        invalidate: Invalidate,
        changes: &[LevelBarChange],
        apply: impl FnOnce(&mut State),
    ) -> Result<(), LevelBarError> {
        let widget = self.widget();
        // Terminal destroy: every write path commits here, so a destroyed bar refuses them all.
        widget.ensure_live()?;
        match invalidate {
            Invalidate::Resize => widget.queue_resize()?,
            Invalidate::Allocate => widget.queue_allocate()?,
            Invalidate::Draw => {}
        }
        widget.queue_draw()?;
        apply(&mut self.inner.state.borrow_mut());
        let revision = &self.inner.revision;
        revision.set(revision.get().wrapping_add(1));
        for change in changes {
            if let Some(name) = change.property_name() {
                widget.notify_property(name);
            }
            self.inner.changed.emit(change);
        }
        Ok(())
    }

    /// Assign any finite value without interval clamping, matching the direct source method.
    pub fn set_value(&self, value: f64) -> Result<(), LevelBarError> {
        finite(value)?;
        if self.value() == value {
            return Ok(());
        }
        self.update(Invalidate::Allocate, &[LevelBarChange::Value], |state| {
            state.value = value;
        })
    }

    /// Raise value only when below the new minimum; offsets do not clamp. Value change
    /// precedes Minimum; any actual bound change requests remeasurement.
    pub fn set_min_value(&self, value: f64) -> Result<(), LevelBarError> {
        bound(value)?;
        let state = self.inner.state.borrow().clone();
        if state.minimum == value {
            return Ok(());
        }
        let raise = state.value < value;
        let changes: &[LevelBarChange] = if raise {
            &[LevelBarChange::Value, LevelBarChange::Minimum]
        } else {
            &[LevelBarChange::Minimum]
        };
        self.update(Invalidate::Resize, changes, |state| {
            state.minimum = value;
            if raise {
                state.value = value;
            }
        })
    }

    /// Lower value only when above maximum, then clamp old offsets in source order without
    /// offset-changed emission. Requests remeasurement as in set_min_value.
    pub fn set_max_value(&self, value: f64) -> Result<(), LevelBarError> {
        bound(value)?;
        let state = self.inner.state.borrow().clone();
        if state.maximum == value {
            return Ok(());
        }
        let lower = state.value > value;
        let mut offsets = state.offsets.clone();
        for offset in &state.offsets {
            let adjusted = if offset.value < state.minimum {
                state.minimum
            } else {
                offset.value.min(value)
            };
            if adjusted != offset.value {
                ensure_offset(&mut offsets, offset.name.clone(), adjusted);
            }
        }
        let changes: &[LevelBarChange] = if lower {
            &[LevelBarChange::Value, LevelBarChange::Maximum]
        } else {
            &[LevelBarChange::Maximum]
        };
        self.update(Invalidate::Resize, changes, |state| {
            state.maximum = value;
            if lower {
                state.value = value;
            }
            state.offsets = offsets;
        })
    }

    pub fn set_mode(&self, mode: LevelBarMode) -> Result<(), LevelBarError> {
        if self.mode() == mode {
            return Ok(());
        }
        self.update(Invalidate::Resize, &[LevelBarChange::Mode], |state| {
            state.mode = mode;
        })?;
        self.sync_node_classes()
    }

    /// Change physical axis, requesting source remeasurement.
    pub fn set_orientation(&self, orientation: BoxOrientation) -> Result<(), LevelBarError> {
        if self.orientation() == orientation {
            return Ok(());
        }
        self.update(
            Invalidate::Resize,
            &[LevelBarChange::Orientation],
            |state| {
                state.orientation = orientation;
            },
        )?;
        self.sync_node_classes()
    }

    /// Change stored inversion; horizontal RTL remains independently resolved.
    pub fn set_inverted(&self, inverted: bool) -> Result<(), LevelBarError> {
        if self.inverted() == inverted {
            return Ok(());
        }
        self.update(Invalidate::Resize, &[LevelBarChange::Inverted], |state| {
            state.inverted = inverted;
        })
    }

    /// Resolve explicit direction and recompute physical filled-node roles.
    pub fn set_direction(&self, direction: WidgetLayoutDirection) -> Result<(), LevelBarError> {
        if self.direction() == direction {
            return Ok(());
        }
        self.update(
            Invalidate::Allocate,
            &[LevelBarChange::Direction],
            |state| {
                state.direction = direction;
            },
        )
    }

    /// Add/replace an exact nullable name only inside the current inclusive bounds.
    /// Unchanged thresholds emit nothing; equal values place the newest entry first.
    pub fn add_offset_value(&self, name: Option<&str>, value: f64) -> Result<(), LevelBarError> {
        finite(value)?;
        if value < self.min_value() || value > self.max_value() {
            return Err(LevelBarError::OffsetOutsideInterval);
        }
        let previous = self.get_offset_value(name);
        if previous == Some(value) {
            return Ok(());
        }
        let name: Option<Arc<str>> = name.map(Arc::from);
        self.update(
            Invalidate::Draw,
            &[LevelBarChange::OffsetSet(name.clone())],
            |state| ensure_offset(&mut state.offsets, name.clone(), value),
        )?;
        self.inner.offset_changed.emit(&LevelBarOffsetChange {
            name,
            previous,
            value,
        });
        Ok(())
    }

    /// Remove an exact name without source offset-changed emission. Missing names are no-ops.
    pub fn remove_offset_value(&self, name: Option<&str>) -> Result<(), LevelBarError> {
        let Some(index) = self
            .inner
            .state
            .borrow()
            .offsets
            .iter()
            .position(|offset| offset.name.as_deref() == name)
        else {
            return Ok(());
        };
        let removed = name.map(Arc::from);
        self.update(
            Invalidate::Draw,
            &[LevelBarChange::OffsetRemoved(removed)],
            |state| {
                state.offsets.remove(index);
            },
        )
    }

    /// Observe typed committed changes outside state borrows.
    pub fn connect_changed(&self, callback: impl Fn(&LevelBarChange) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.inner.changed.disconnect(handler)
    }

    /// Observe actual add/replace source offset events; use weak owner captures.
    pub fn connect_offset_changed(
        &self,
        callback: impl Fn(&LevelBarOffsetChange) + 'static,
    ) -> HandlerId {
        self.inner.offset_changed.connect(callback)
    }

    /// Observe one nonempty offset detail, matched by the event name.
    pub fn connect_offset_changed_for(
        &self,
        name: &str,
        callback: impl Fn(&LevelBarOffsetChange) + 'static,
    ) -> Result<HandlerId, LevelBarError> {
        if name.is_empty() {
            return Err(LevelBarError::InvalidOffsetName);
        }
        let name: Arc<str> = Arc::from(name);
        Ok(self.connect_offset_changed(move |change| {
            if change.name.as_deref() == Some(&*name) {
                callback(change);
            }
        }))
    }

    pub fn disconnect_offset_changed(&self, handler: HandlerId) -> bool {
        self.inner.offset_changed.disconnect(handler)
    }

    pub fn property(&self, name: &str) -> Option<LevelBarPropertyValue> {
        use LevelBarPropertyValue as V;
        Some(match name {
            "value" => V::Number(self.value()),
            "min-value" => V::Number(self.min_value()),
            "max-value" => V::Number(self.max_value()),
            "mode" => V::Mode(self.mode()),
            "inverted" => V::Boolean(self.inverted()),
            _ => return None,
        })
    }

    pub fn set_property(
        &self,
        name: &str,
        value: LevelBarPropertyValue,
    ) -> Result<(), LevelBarError> {
        use LevelBarPropertyValue as V;
        let _freeze = self.widget().freeze_property_notify();
        match (name, value) {
            ("value", V::Number(value)) => {
                bound(value)?;
                self.set_value(value)
            }
            ("min-value", V::Number(value)) => self.set_min_value(value),
            ("max-value", V::Number(value)) => self.set_max_value(value),
            ("mode", V::Mode(value)) => self.set_mode(value),
            ("inverted", V::Boolean(value)) => self.set_inverted(value),
            _ => Err(LevelBarError::InvalidProperty),
        }
    }
}

/// Resolved nonnegative trough border/padding, excluding outer widget margins.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LevelBarInsets {
    pub left: u32,
    pub right: u32,
    pub top: u32,
    pub bottom: u32,
}

impl LevelBarInsets {
    fn sums(self) -> (u64, u64) {
        (
            u64::from(self.left) + u64::from(self.right),
            u64::from(self.top) + u64::from(self.bottom),
        )
    }
}

/// Complete caller-resolved minimum request of one physical block gadget.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LevelBarBlockMetrics {
    /// Horizontal minimum, including this block's CSS exclusions.
    pub minimum_width: u32,
    /// Vertical minimum, including this block's CSS exclusions.
    pub minimum_height: u32,
}

/// Physical-node requests. The caller resolves CSS; legacy GTK min-block-width/height
/// defaults are deliberately not substituted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LevelBarLayoutMetrics {
    /// Physical-node order; exactly num_nodes entries are required.
    pub blocks: Vec<LevelBarBlockMetrics>,
    pub insets: LevelBarInsets,
    /// Resolved trough content minimum width.
    pub minimum_width: u32,
    /// Resolved trough content minimum height.
    pub minimum_height: u32,
}

impl LevelBarLayoutMetrics {
    /// Zero CSS requests/insets for the bar's current node count.
    pub fn unstyled(bar: &LevelBar) -> Self {
        Self {
            blocks: vec![LevelBarBlockMetrics::default(); bar.num_nodes()],
            insets: LevelBarInsets::default(),
            minimum_width: 0,
            minimum_height: 0,
        }
    }

    fn largest_block(&self, state: &State) -> Result<LevelBarBlockMetrics, LevelBarError> {
        if self.blocks.len() != state.num_nodes() {
            return Err(LevelBarError::InvalidMetrics);
        }
        Ok(self
            .blocks
            .iter()
            .fold(LevelBarBlockMetrics::default(), |maximum, block| {
                LevelBarBlockMetrics {
                    minimum_width: maximum.minimum_width.max(block.minimum_width),
                    minimum_height: maximum.minimum_height.max(block.minimum_height),
                }
            }))
    }
}

fn pixels(value: u64) -> Result<u32, LevelBarError> {
    u32::try_from(value).map_err(|_| LevelBarError::ArithmeticOverflow)
}

/// Physical gadget allocation; minima can extend beyond the trough when space
/// is insufficient. Filled role/class are assigned without reordering nodes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LevelBarBlockAllocation {
    pub node_index: usize,
    /// Actual source-derived allocation before caller clipping.
    pub bounds: PixelRect,
    pub filled: bool,
    /// Selected value threshold class on filled nodes only.
    pub value_class: Option<Arc<str>>,
}

/// Worker-owned block geometry; no source handles cross workers. Clipping is caller-owned;
/// resolved rectangles only, not native CSS gadget drawing or clip propagation.
#[derive(Clone, Debug)]
pub struct LevelBarGeometry {
    /// Root gadget bounds, usable as an intrinsic painter clip.
    pub bounds: PixelRect,
    /// Trough content available after resolved insets.
    pub trough: PixelRect,
    pub blocks: Vec<LevelBarBlockAllocation>,
    /// Physical node count, including an unallocated zero-value fill node.
    pub node_count: usize,
    pub drawable: bool,
}

/// Actual rectangle fill path with source role/class and physical node identity.
#[derive(Clone)]
pub struct LevelBarPrimitive {
    pub node_index: usize,
    pub filled: bool,
    pub value_class: Option<Arc<str>>,
    pub path: Arc<FlattenedPath>,
}

fn rectangle_path(
    bounds: PixelRect,
    flatten: FlattenOptions,
) -> Result<FlattenedPath, LevelBarError> {
    let (x, y) = (bounds.x() as f64, bounds.y() as f64);
    let (right, bottom) = (bounds.right() as f64, bounds.bottom() as f64);
    let mut builder = PathBuilder::new();
    builder.push(PathCommand::Move(PathPoint::new(x, y)?))?;
    builder.push(PathCommand::Line(PathPoint::new(right, y)?))?;
    builder.push(PathCommand::Line(PathPoint::new(right, bottom)?))?;
    builder.push(PathCommand::Line(PathPoint::new(x, bottom)?))?;
    builder.push(PathCommand::Close)?;
    Ok(builder.snapshot().flatten(flatten)?)
}

impl LevelBarGeometry {
    /// Prepare rectangle fills in source paint order; hidden and zero-area nodes emit
    /// nothing. Clipping, palette and rounded corners are separate.
    pub fn primitives(
        &self,
        flatten: FlattenOptions,
    ) -> Result<Vec<LevelBarPrimitive>, LevelBarError> {
        if !self.drawable || self.bounds.is_empty() {
            return Ok(Vec::new());
        }
        flatten.validate()?;
        self.blocks
            .iter()
            .filter(|block| !block.bounds.is_empty())
            .map(|block| {
                Ok(LevelBarPrimitive {
                    node_index: block.node_index,
                    filled: block.filled,
                    value_class: block.value_class.clone(),
                    path: Arc::new(rectangle_path(block.bounds, flatten)?),
                })
            })
            .collect()
    }
}

impl LevelBar {
    /// Source-derived block minimum aggregation before outer WidgetState base
    /// adjustments. Complete resolved CSS block requests are caller-provided.
    pub fn measure(
        &self,
        metrics: &LevelBarLayoutMetrics,
    ) -> Result<BoxMeasurement, LevelBarError> {
        let state = self.inner.state.borrow();
        let minimum = metrics.largest_block(&state)?;
        let count = state.num_blocks() as u64;
        let (width, height) = (
            u64::from(minimum.minimum_width),
            u64::from(minimum.minimum_height),
        );
        let (horizontal, vertical) = match state.orientation {
            BoxOrientation::Horizontal => (width * count, height),
            BoxOrientation::Vertical => (width, height * count),
        };
        let (horizontal_inset, vertical_inset) = metrics.insets.sums();
        let horizontal =
            pixels(horizontal.max(u64::from(metrics.minimum_width)) + horizontal_inset)?;
        let vertical = pixels(vertical.max(u64::from(metrics.minimum_height)) + vertical_inset)?;
        Ok(BoxMeasurement {
            horizontal: RequestedSize::new(horizontal, horizontal)?,
            vertical: RequestedSize::new(vertical, vertical)?,
        })
    }

    /// Advances on every committed value, interval, mode, orientation or offset write.
    pub fn revision(&self) -> u64 {
        self.inner.revision.get()
    }

    /// allocate retained with this bar's revision and guarded ancestry.
    pub fn capture_geometry(
        &self,
        bounds: PixelRect,
        metrics: &LevelBarLayoutMetrics,
    ) -> Result<crate::widget_object::WidgetCapture<LevelBarGeometry>, LevelBarError> {
        let geometry = self.allocate(bounds, metrics)?;
        let weak = self.downgrade();
        Ok(
            crate::widget_object::WidgetCapture::new(&self.widget(), std::iter::empty(), geometry)
                .map_err(LevelBarError::Stale)?
                .with_revision(move || weak.upgrade().map(|bar| bar.revision())),
        )
    }

    /// Rectangle primitives of a captured geometry, handed off only while it is current.
    pub fn current_primitives(
        &self,
        capture: &crate::widget_object::WidgetCapture<LevelBarGeometry>,
        flatten: FlattenOptions,
    ) -> Result<Vec<LevelBarPrimitive>, LevelBarError> {
        capture
            .current(&self.widget())
            .map_err(LevelBarError::Stale)?
            .primitives(flatten)
    }

    /// Allocate physical nodes from trough content. Discrete division leaves trailing pixels
    /// unused; zero value suppresses fill; insets wider than the bounds leave empty content.
    pub fn allocate(
        &self,
        bounds: PixelRect,
        metrics: &LevelBarLayoutMetrics,
    ) -> Result<LevelBarGeometry, LevelBarError> {
        self.measure(metrics)?;
        let state = self.inner.state.borrow().clone();
        let maximum = metrics.largest_block(&state)?;
        let (horizontal, vertical) = metrics.insets.sums();
        let content = |extent: u32, inset: u64| u64::from(extent).saturating_sub(inset) as u32;
        let width = content(bounds.width(), horizontal);
        let height = content(bounds.height(), vertical);
        let offset = |origin: i64, distance: i64| {
            origin
                .checked_add(distance)
                .ok_or(LevelBarError::ArithmeticOverflow)
        };
        let x = offset(bounds.x(), i64::from(metrics.insets.left))?;
        let y = offset(bounds.y(), i64::from(metrics.insets.top))?;
        let trough = PixelRect::new(x, y, width, height)?;
        let horizontal_axis = state.orientation == BoxOrientation::Horizontal;
        let inverted = state.effective_inverted();
        let value_class = state.value_class();
        let mut blocks = Vec::with_capacity(state.num_nodes());
        match state.mode {
            LevelBarMode::Continuous => {
                blocks.push(LevelBarBlockAllocation {
                    node_index: if inverted { 0 } else { 1 },
                    bounds: trough,
                    filled: false,
                    value_class: None,
                });
                if state.value != 0.0 {
                    let fraction = (state.value - state.minimum) / (state.maximum - state.minimum);
                    if !fraction.is_finite() {
                        return Err(LevelBarError::UndefinedFill);
                    }
                    let filled_index = if inverted { 1 } else { 0 };
                    let block = metrics.blocks[filled_index];
                    let (full, minimum) = if horizontal_axis {
                        (width, block.minimum_width)
                    } else {
                        (height, block.minimum_height)
                    };
                    let scaled = (f64::from(full) * fraction).floor();
                    if scaled < f64::from(i32::MIN) || scaled > f64::from(i32::MAX) {
                        return Err(LevelBarError::NumericDomain);
                    }
                    let main = (scaled as i32).max(minimum as i32) as u32;
                    let shift = if inverted {
                        i64::from(full) - i64::from(main)
                    } else {
                        0
                    };
                    let filled = if horizontal_axis {
                        PixelRect::new(offset(x, shift)?, y, main, height)?
                    } else {
                        PixelRect::new(x, offset(y, shift)?, width, main)?
                    };
                    blocks.push(LevelBarBlockAllocation {
                        node_index: filled_index,
                        bounds: filled,
                        filled: true,
                        value_class,
                    });
                }
            }
            LevelBarMode::Discrete => {
                let count = state.num_blocks();
                let filled = state.num_filled();
                let (block_width, block_height) = if horizontal_axis {
                    (maximum.minimum_width.max(width / count as u32), height)
                } else {
                    (width, maximum.minimum_height.max(height / count as u32))
                };
                for node_index in 0..count {
                    let rect = if horizontal_axis {
                        let distance = i64::from(block_width) * node_index as i64;
                        PixelRect::new(offset(x, distance)?, y, block_width, block_height)?
                    } else {
                        let distance = i64::from(block_height) * node_index as i64;
                        PixelRect::new(x, offset(y, distance)?, block_width, block_height)?
                    };
                    let is_filled = if inverted {
                        node_index >= count - filled
                    } else {
                        node_index < filled
                    };
                    blocks.push(LevelBarBlockAllocation {
                        node_index,
                        bounds: rect,
                        filled: is_filled,
                        value_class: if is_filled { value_class.clone() } else { None },
                    });
                }
            }
        }
        Ok(LevelBarGeometry {
            bounds,
            trough,
            blocks,
            node_count: state.num_nodes(),
            drawable: self.widget().is_effectively_visible(),
        })
    }
}

/// Styles of the trough node and of every physical block node below it, resolved from the
/// widget style context with GTK's filled/empty and threshold classes and sibling positions.
struct LevelBarStyles {
    trough: CssComputedStyle,
    blocks: Vec<CssComputedStyle>,
}

impl LevelBar {
    fn node_styles(&self) -> Result<LevelBarStyles, LevelBarError> {
        let widget = self.widget();
        widget
            .ensure_computed_style()
            .map_err(|_| LevelBarError::Style)?;
        let context = widget
            .get_style_context()
            .map_err(|_| LevelBarError::Style)?;
        let flags = context.get_state();
        let style = |_| LevelBarError::Style;
        let trough = context
            .capture()
            .and_then(|capture| capture.child(TROUGH_NODE, &[], flags))
            .map_err(style)?
            .computed();
        let state = self.inner.state.borrow().clone();
        let value_class = state.value_class();
        let classes: Vec<Vec<&str>> = (0..state.num_nodes())
            .map(|index| {
                if state.node_filled(index) {
                    let mut classes = vec![FILLED_CLASS];
                    classes.extend(value_class.as_deref());
                    classes
                } else {
                    vec![EMPTY_CLASS]
                }
            })
            .collect();
        let nodes = classes
            .iter()
            .map(|classes| CssNode::new(BLOCK_NODE, None, classes, flags.css_state()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| LevelBarError::Style)?;
        let count = u32::try_from(nodes.len()).map_err(|_| LevelBarError::Style)?;
        let mut blocks = Vec::with_capacity(nodes.len());
        for (index, classes) in classes.iter().enumerate() {
            let position =
                CssSiblingPosition::new(index as u32, count).map_err(|_| LevelBarError::Style)?;
            let block = context
                .capture()
                .and_then(|capture| capture.child(TROUGH_NODE, &[], flags))
                .and_then(|capture| capture.child(BLOCK_NODE, classes, flags))
                .and_then(|capture| capture.with_siblings(&nodes, position, flags))
                .map_err(style)?;
            blocks.push(block.computed());
        }
        Ok(LevelBarStyles { trough, blocks })
    }

    // Block gadgets have no content: their request is the CSS minimum plus their box; the
    // trough box becomes the insets around the block content.
    fn css_metrics(&self, styles: &LevelBarStyles) -> Result<LevelBarLayoutMetrics, LevelBarError> {
        let extents = |style: &CssComputedStyle| {
            CssBoxExtents::of_style(style).map_err(|_| LevelBarError::Style)
        };
        let unsigned = |value: i32| u32::try_from(value).map_err(|_| LevelBarError::Style);
        let mut blocks = Vec::with_capacity(styles.blocks.len());
        for style in &styles.blocks {
            let box_ = extents(style)?;
            let width = box_
                .request(
                    WidgetLayoutAxis::Horizontal,
                    WidgetAxisSize {
                        minimum: 0,
                        natural: 0,
                    },
                )
                .map_err(|_| LevelBarError::ArithmeticOverflow)?;
            let height = box_
                .request(
                    WidgetLayoutAxis::Vertical,
                    WidgetAxisSize {
                        minimum: 0,
                        natural: 0,
                    },
                )
                .map_err(|_| LevelBarError::ArithmeticOverflow)?;
            blocks.push(LevelBarBlockMetrics {
                minimum_width: unsigned(width.minimum)?,
                minimum_height: unsigned(height.minimum)?,
            });
        }
        let trough = extents(&styles.trough)?;
        Ok(LevelBarLayoutMetrics {
            blocks,
            insets: LevelBarInsets {
                left: unsigned(trough.left)?,
                right: unsigned(trough.right)?,
                top: unsigned(trough.top)?,
                bottom: unsigned(trough.bottom)?,
            },
            minimum_width: unsigned(trough.min_width)?,
            minimum_height: unsigned(trough.min_height)?,
        })
    }

    fn class_geometry(
        &self,
        allocation: GdkRectangle,
    ) -> Result<(LevelBarStyles, LevelBarGeometry), LevelBarError> {
        let styles = self.node_styles()?;
        let metrics = self.css_metrics(&styles)?;
        let bounds = PixelRect::new(
            i64::from(allocation.x),
            i64::from(allocation.y),
            allocation.width.max(0) as u32,
            allocation.height.max(0) as u32,
        )?;
        let geometry = self.allocate(bounds, &metrics)?;
        Ok((styles, geometry))
    }

    fn record_class_error(&self, error: LevelBarError) {
        self.inner.class_error.replace(Some(error));
    }
}

fn rectangle(bounds: PixelRect) -> Result<GdkRectangle, LevelBarError> {
    let narrow = |value: i64| i32::try_from(value).map_err(|_| LevelBarError::ArithmeticOverflow);
    Ok(GdkRectangle {
        x: narrow(bounds.x())?,
        y: narrow(bounds.y())?,
        width: narrow(i64::from(bounds.width()))?,
        height: narrow(i64::from(bounds.height()))?,
    })
}

/// GtkLevelBar class: the trough gadget request and allocation, then the trough box and the
/// blocks in GTK paint order; the widget's own node box is not part of the request.
struct LevelBarWidgetClass(Weak<Inner>);

impl LevelBarWidgetClass {
    fn owner(&self) -> Option<LevelBar> {
        self.0.upgrade().map(|inner| LevelBar { inner })
    }

    fn measure(&self, axis: WidgetLayoutAxis) -> WidgetAxisSize {
        let unmeasured = WidgetAxisSize {
            minimum: 0,
            natural: 0,
        };
        let Some(bar) = self.owner() else {
            return unmeasured;
        };
        let measured = bar
            .node_styles()
            .and_then(|styles| bar.css_metrics(&styles))
            .and_then(|metrics| bar.measure(&metrics));
        match measured {
            Ok(measured) => {
                let size = match axis {
                    WidgetLayoutAxis::Horizontal => measured.horizontal,
                    WidgetLayoutAxis::Vertical => measured.vertical,
                };
                WidgetAxisSize {
                    minimum: i32::try_from(size.minimum()).unwrap_or(i32::MAX),
                    natural: i32::try_from(size.natural()).unwrap_or(i32::MAX),
                }
            }
            Err(error) => {
                bar.record_class_error(error);
                unmeasured
            }
        }
    }
}

impl WidgetClass for LevelBarWidgetClass {
    fn get_preferred_width(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal)
    }

    fn get_preferred_height(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical)
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: GdkRectangle,
        _baseline: i32,
    ) -> Result<(), WidgetClassError> {
        let bar = self.owner().ok_or(WidgetClassError::StaleOperation)?;
        widget.set_allocation(allocation)?;
        if let Err(error) = bar.class_geometry(allocation) {
            bar.record_class_error(error);
            return Err(WidgetClassError::InvalidRequest);
        }
        Ok(())
    }

    fn direction_changed(&self, widget: &WidgetState, _previous: WidgetLayoutDirection) {
        if let Some(bar) = self.owner() {
            if let Err(error) = bar.set_direction(widget.direction()) {
                bar.record_class_error(error);
            }
        }
        let _ = widget.queue_resize();
    }

    fn draw_checked(&self, draw: &WidgetDraw) -> Result<bool, WidgetClassError> {
        let bar = self.owner().ok_or(WidgetClassError::StaleOperation)?;
        let allocation = draw.widget.allocation();
        let (styles, geometry) = bar
            .class_geometry(allocation)
            .map_err(|error| WidgetClassError::Drawing(Box::new(error)))?;
        draw_css_style_box(styles.trough, &draw.context, allocation)?;
        for block in &geometry.blocks {
            let style = styles
                .blocks
                .get(block.node_index)
                .ok_or(WidgetClassError::InvalidRequest)?;
            let bounds = rectangle(block.bounds)
                .map_err(|error| WidgetClassError::Drawing(Box::new(error)))?;
            draw_css_style_box(style.clone(), &draw.context, bounds)?;
        }
        Ok(false)
    }
}
