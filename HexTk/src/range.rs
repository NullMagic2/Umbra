//! Module: hex_toolkit::range
//! Purpose: Connect explicit numeric range movement and direction policy to Adjustment.
//! Created: 2026-10-05
//! Architecture: Adjustment supplies numeric state; weak forwarding publishes Range policy and
//! actions. Class actions, notifications, drag leases and Widget tick autoscroll share one
//! change-value pipeline.
//! Behavioral provenance: GTK 3.24.52 gtk/gtkrange.c and gtkrange.h, GTK Team, LGPL-2.0-or-later;
//! independently written Rust follows the reviewed scroll action mapping and inversion rules.
//! Native gestures, clock discovery, nested CSS gadgets and accessibility remain external.

use crate::adjustment::{
    Adjustment, AdjustmentAnimationError, AdjustmentError, AdjustmentSnapshot,
};
use crate::box_layout::BoxOrientation;
use crate::geometry::PixelRect;
use crate::signal::{HandledSignal, HandlerId, Signal};
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

pub trait RangeClass {
    fn get_range_border(
        &self,
        _range: &RangeModel,
        default: RangeBorder,
    ) -> Result<RangeBorder, RangeError> {
        Ok(default)
    }

    fn get_range_size_request(
        &self,
        _range: &RangeModel,
        _orientation: BoxOrientation,
        default: crate::layout::RequestedSize,
    ) -> Result<crate::layout::RequestedSize, RangeError> {
        Ok(default)
    }

    fn adjust_bounds(&self, _range: &RangeModel, _value: f64) {}

    /// Returns true when handled, which skips the after handlers.
    fn change_value(
        &self,
        range: &RangeModel,
        request: &RangeValueRequest,
    ) -> Result<bool, RangeError> {
        range.change_value_default(request.action, request.value)?;
        Ok(false)
    }

    fn move_slider(&self, range: &RangeModel, action: RangeAction) -> Result<(), RangeError> {
        range.move_slider_default(action)
    }

    fn value_changed(&self, _range: &RangeModel, _snapshot: &RangeSnapshot) {}
}

pub(crate) trait RangeStopSource {
    fn target(&self, before: f64, requested: f64) -> Result<f64, RangeError>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RangeProperty {
    Adjustment,
    FillLevel,
    Inverted,
    LowerStepperSensitivity,
    RestrictToFillLevel,
    RoundDigits,
    ShowFillLevel,
    UpperStepperSensitivity,
}

impl RangeProperty {
    /// The GObject property name its widget notify carries.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Adjustment => "adjustment",
            Self::FillLevel => "fill-level",
            Self::Inverted => "inverted",
            Self::LowerStepperSensitivity => "lower-stepper-sensitivity",
            Self::RestrictToFillLevel => "restrict-to-fill-level",
            Self::RoundDigits => "round-digits",
            Self::ShowFillLevel => "show-fill-level",
            Self::UpperStepperSensitivity => "upper-stepper-sensitivity",
        }
    }
}

#[derive(Clone)]
pub enum RangePropertyValue {
    Adjustment(Option<Adjustment>),
    Float(f64),
    Bool(bool),
    I32(i32),
    Sensitivity(RangeSensitivity),
}

#[derive(Clone)]
pub struct RangePropertyNotification {
    pub property: RangeProperty,
    pub value: RangePropertyValue,
}

pub const DEFAULT_RANGE_MIN_SLIDER_SIZE: i32 = 1;
pub const RANGE_NO_ROUNDING: i32 = -1;
const RANGE_DECIMAL_BASE: f64 = 10.0;
const RANGE_ROUNDING_OFFSET: f64 = 0.5;

#[derive(Clone, Debug)]
pub struct RangeStyleFailure(pub Rc<crate::widget::WidgetStyleError>);

impl PartialEq for RangeStyleFailure {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for RangeStyleFailure {}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RangeStyleError {
    Widget(crate::widget::WidgetError),
    Style(RangeStyleFailure),
    Context(crate::style_context::StyleContextError),
    Stale,
}

impl std::fmt::Display for RangeStyleError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "range style: {self:?}")
    }
}

impl std::error::Error for RangeStyleError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(error) => Some(error),
            Self::Style(error) => Some(error.0.as_ref()),
            Self::Context(error) => Some(error),
            Self::Stale => None,
        }
    }
}

impl From<crate::widget::WidgetStyleError> for RangeStyleError {
    fn from(error: crate::widget::WidgetStyleError) -> Self {
        match error {
            crate::widget::WidgetStyleError::Widget(error) => Self::Widget(error),
            crate::widget::WidgetStyleError::Context(error) => Self::Context(error),
            crate::widget::WidgetStyleError::Stale => Self::Stale,
            error => Self::Style(RangeStyleFailure(Rc::new(error))),
        }
    }
}

pub(crate) struct RangeOrientationStyle(crate::widget::WidgetOrientationStyle);

impl RangeOrientationStyle {
    pub(crate) fn new() -> Self {
        Self(crate::widget::WidgetOrientationStyle::new())
    }

    pub(crate) fn synchronize(
        &self,
        widget: &crate::widget::WidgetState,
        range: &RangeModel,
        orientation: BoxOrientation,
    ) -> Result<(), RangeStyleError> {
        self.0
            .synchronize(widget, orientation, || {
                range.get_orientation() == orientation
            })
            .map_err(RangeStyleError::from)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RangeSensitivity {
    #[default]
    Auto,
    On,
    Off,
}

impl RangeSensitivity {
    pub(crate) fn resolve(self, automatic: bool) -> bool {
        match self {
            Self::Auto => automatic,
            Self::On => true,
            Self::Off => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RangeValueRequest {
    pub action: RangeAction,
    pub value: f64,
}

/// Explicit text direction used only for a horizontal flippable range.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RangeTextDirection {
    /// Left-to-right text direction; no additional direction inversion.
    LeftToRight,
    /// Right-to-left text direction; horizontal flippable ranges are flipped.
    RightToLeft,
}

/// Explicit numeric action with no implicit key or pointer binding. Logical backward/forward and
/// start/end ignore inversion; directional left/up and right/down consult effective inversion.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RangeAction {
    None,
    Jump,
    /// Subtract the signed step increment.
    StepBackward,
    /// Add the signed step increment.
    StepForward,
    /// Subtract the signed page increment.
    PageBackward,
    /// Add the signed page increment.
    PageForward,
    Start,
    /// Select the page-adjusted upper bound, collapsed to lower for oversized pages.
    End,
    /// Directional step toward the left, subject to effective inversion.
    StepLeft,
    /// Directional step toward the right, subject to effective inversion.
    StepRight,
    StepUp,
    StepDown,
    /// Directional page toward the left, subject to effective inversion.
    PageLeft,
    /// Directional page toward the right, subject to effective inversion.
    PageRight,
    PageUp,
    PageDown,
}

/// Owned numeric and direction readout, without a native slider geometry.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RangeSnapshot {
    pub fill_level: f64,
    pub show_fill_level: bool,
    pub restrict_to_fill_level: bool,
    pub round_digits: i32,
    pub lower_sensitivity: RangeSensitivity,
    pub upper_sensitivity: RangeSensitivity,
    pub min_slider_size: i32,
    pub slider_size_fixed: bool,
    /// Current Adjustment properties, possibly out of range after property-only changes.
    pub adjustment: AdjustmentSnapshot,
    /// Existing shared axis type; no box layout or native orientation is performed.
    pub orientation: BoxOrientation,
    /// Explicit inversion flag independent of text direction.
    pub inverted: bool,
    /// Whether horizontal right-to-left direction additionally flips the range.
    pub flippable: bool,
    /// Explicit local text direction; there is no inherited widget direction.
    pub text_direction: RangeTextDirection,
    /// Resolved inversion applied only to directional actions.
    pub effective_inverted: bool,
}

/// A typed model observation; no response, input event or native notify is emitted.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RangeChange {
    /// The attached adjustment emitted changed; identical configure calls also forward.
    AdjustmentChanged(RangeSnapshot),
    AdjustmentReplaced(RangeSnapshot),
    /// Orientation, inversion, flippability or explicit text direction changed.
    PolicyChanged(RangeSnapshot),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RangeError {
    GeometryUnavailable,
    /// The autoscroll session was replaced or its widget destroyed.
    ObsoleteGeometry,
    InvalidRoundDigits,
    InteractionActive,
    Widget(crate::widget::WidgetError),
    InvalidSliderSize,
    InvalidPropertyValue,
    Animation(AdjustmentAnimationError),
    /// The Adjustment rejected an input before mutating its state.
    Adjustment(AdjustmentError),
    /// Signed step/page arithmetic produced a nonfinite requested value.
    ArithmeticOverflow,
}

impl From<AdjustmentError> for RangeError {
    fn from(error: AdjustmentError) -> Self {
        Self::Adjustment(error)
    }
}

impl From<AdjustmentAnimationError> for RangeError {
    fn from(error: AdjustmentAnimationError) -> Self {
        Self::Animation(error)
    }
}

impl From<crate::widget::WidgetError> for RangeError {
    fn from(error: crate::widget::WidgetError) -> Self {
        Self::Widget(error)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RangeEmissionKind {
    ChangeValue,
    MoveSlider,
}

// Pops the stop flag pushed for one running emission, including on early error returns.
struct RangeEmissionScope<'a> {
    stack: &'a RefCell<Vec<(RangeEmissionKind, Rc<Cell<bool>>)>>,
    stopped: Rc<Cell<bool>>,
}

impl Drop for RangeEmissionScope<'_> {
    fn drop(&mut self) {
        self.stack.borrow_mut().pop();
    }
}

struct State {
    fill_level: f64,
    show_fill_level: bool,
    restrict_to_fill_level: bool,
    round_digits: i32,
    lower_sensitivity: RangeSensitivity,
    upper_sensitivity: RangeSensitivity,
    min_slider_size: i32,
    slider_size_fixed: bool,
    adjustment: Adjustment,
    changed_handler: Option<HandlerId>,
    value_handler: Option<HandlerId>,
    orientation: BoxOrientation,
    inverted: bool,
    flippable: bool,
    text_direction: RangeTextDirection,
}

impl State {
    fn snapshot(&self, adjustment: AdjustmentSnapshot) -> RangeSnapshot {
        let rtl_flip = self.orientation == BoxOrientation::Horizontal
            && self.flippable
            && self.text_direction == RangeTextDirection::RightToLeft;
        RangeSnapshot {
            fill_level: self.fill_level,
            show_fill_level: self.show_fill_level,
            restrict_to_fill_level: self.restrict_to_fill_level,
            round_digits: self.round_digits,
            lower_sensitivity: self.lower_sensitivity,
            upper_sensitivity: self.upper_sensitivity,
            min_slider_size: self.min_slider_size,
            slider_size_fixed: self.slider_size_fixed,
            adjustment,
            orientation: self.orientation,
            inverted: self.inverted,
            flippable: self.flippable,
            text_direction: self.text_direction,
            effective_inverted: self.inverted ^ rtl_flip,
        }
    }
}

struct RangeGeometry {
    range: PixelRect,
    slider: PixelRect,
    orientation: BoxOrientation,
}

struct Inner {
    geometry_owner: RefCell<Option<crate::widget::WeakWidgetState>>,
    geometry: RefCell<Option<RangeGeometry>>,
    class: RefCell<Option<Rc<dyn RangeClass>>>,
    stop_source: RefCell<Option<Rc<dyn RangeStopSource>>>,
    property_notify: Signal<RangePropertyNotification>,
    adjust_bounds: Signal<f64>,
    change_value: HandledSignal<RangeValueRequest>,
    change_value_after: HandledSignal<RangeValueRequest>,
    move_slider: Signal<RangeAction>,
    move_slider_after: Signal<RangeAction>,
    emissions: RefCell<Vec<(RangeEmissionKind, Rc<Cell<bool>>)>>,
    drag_input: Cell<Option<crate::identity::OwnerId>>,
    // Set when the bound Scale or Scrollbar is destroyed: the range refuses every write.
    retired: Cell<bool>,
    autoscroll: RefCell<Option<Rc<RangeAutoscrollState>>>,
    state: RefCell<State>,
    changed: Signal<RangeChange>,
    value_changed: Signal<RangeSnapshot>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(state) = self.autoscroll.get_mut().take() {
            state.end();
        }
        let state = self.state.get_mut();
        if let Some(handler) = state.changed_handler.take() {
            state.adjustment.disconnect_changed(handler);
        }
        if let Some(handler) = state.value_handler.take() {
            state.adjustment.disconnect_value_changed(handler);
        }
    }
}

// Capture clones share one exact drag admission; ending an old capture cannot clear a newer one.
pub(crate) struct RangeDragLease {
    inner: Weak<Inner>,
    identity: crate::identity::OwnerId,
}

impl RangeDragLease {
    pub(crate) fn end(&self) {
        if let Some(inner) = self.inner.upgrade() {
            if inner.drag_input.get() == Some(self.identity) {
                inner.drag_input.set(None);
            }
        }
    }
}

impl Drop for RangeDragLease {
    fn drop(&mut self) {
        self.end();
    }
}

const RANGE_AUTOSCROLL_FACTOR: f64 = 20.0;
const RANGE_AUTOSCROLL_ACCELERATION_START: f64 = 20.0;
const RANGE_AUTOSCROLL_ACCELERATION_SPAN: f64 = 200.0;
const RANGE_AUTOSCROLL_ACCELERATION_UNIT: f64 = 100.0;

struct RangeAutoscrollState {
    range: Weak<Inner>,
    widget: crate::widget::WeakWidgetState,
    mode: RangeAction,
    cross_offset: Cell<f64>,
    tick: Cell<Option<crate::widget::WidgetTickId>>,
}

impl RangeAutoscrollState {
    fn current(&self) -> bool {
        self.widget
            .upgrade()
            .is_some_and(|widget| !widget.is_destroyed())
            && self.range.upgrade().is_some_and(|range| {
                range
                    .autoscroll
                    .borrow()
                    .as_ref()
                    .is_some_and(|state| std::ptr::eq(state.as_ref(), self))
            })
    }

    fn end(&self) {
        if let Some(range) = self.range.upgrade() {
            let retired = {
                let mut slot = range.autoscroll.borrow_mut();
                let current = slot
                    .as_ref()
                    .is_some_and(|state| std::ptr::eq(state.as_ref(), self));
                if current { slot.take() } else { None }
            };
            drop(retired);
        }
        if let (Some(tick), Some(widget)) = (self.tick.take(), self.widget.upgrade()) {
            widget.remove_tick_callback(tick);
        }
    }

    fn advance(&self) -> bool {
        let Some(inner) = self.range.upgrade().filter(|_| self.current()) else {
            return false;
        };
        let range = RangeModel { inner };
        let numbers = range.adjustment().snapshot();
        let step = numbers.step_increment;
        let page = numbers.page_increment;
        let increment = match self.mode {
            RangeAction::StepForward => step,
            RangeAction::StepBackward => -step,
            RangeAction::PageForward => page,
            RangeAction::PageBackward => -page,
            RangeAction::Start | RangeAction::End => {
                let distance = (self.cross_offset.get().abs()
                    - RANGE_AUTOSCROLL_ACCELERATION_START)
                    .clamp(0.0, RANGE_AUTOSCROLL_ACCELERATION_SPAN);
                let factor = distance / RANGE_AUTOSCROLL_ACCELERATION_UNIT;
                let increment = (1.0 - factor) * step + factor * page;
                if self.mode == RangeAction::End {
                    increment
                } else {
                    -increment
                }
            }
            _ => {
                self.end();
                return false;
            }
        } / RANGE_AUTOSCROLL_FACTOR;
        if range
            .change_value(RangeAction::Jump, numbers.value + increment)
            .is_err()
        {
            self.end();
            return false;
        }
        self.current()
    }
}

impl Drop for RangeAutoscrollState {
    fn drop(&mut self) {
        self.end();
    }
}

/// Owns one Widget tick registration; dropping or stopping an old session never cancels its
/// replacement. Offsets are logical cross-axis drag distances.
pub struct RangeAutoscroll(Rc<RangeAutoscrollState>);

impl RangeAutoscroll {
    pub fn stop(&self) {
        self.0.end();
    }

    pub fn is_active(&self) -> bool {
        self.0.current()
    }

    pub fn set_cross_offset(&self, offset: f64) -> Result<(), RangeError> {
        if !offset.is_finite() {
            return Err(RangeError::ArithmeticOverflow);
        }
        if !self.0.current() {
            return Err(RangeError::ObsoleteGeometry);
        }
        self.0.cross_offset.set(offset);
        Ok(())
    }
}

impl Drop for RangeAutoscroll {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Shared policy owning one Adjustment; weak forwarding disconnects on replacement/last drop
/// (capture WeakRangeModel). Commits precede callbacks.
#[derive(Clone)]
pub struct RangeModel {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakRangeModel {
    inner: Weak<Inner>,
}

impl WeakRangeModel {
    pub fn upgrade(&self) -> Option<RangeModel> {
        self.inner.upgrade().map(|inner| RangeModel { inner })
    }
}

impl RangeModel {
    /// Attach an existing Adjustment with uninverted, nonflippable, LTR policy.
    /// No native input bindings or initial value-change observations are emitted.
    pub fn new(adjustment: Adjustment, orientation: BoxOrientation) -> Self {
        let model = Self {
            inner: Rc::new(Inner {
                geometry_owner: RefCell::new(None),
                geometry: RefCell::new(None),
                class: RefCell::new(None),
                stop_source: RefCell::new(None),
                property_notify: Signal::new(),
                state: RefCell::new(State {
                    fill_level: f64::MAX,
                    show_fill_level: false,
                    restrict_to_fill_level: true,
                    round_digits: RANGE_NO_ROUNDING,
                    lower_sensitivity: RangeSensitivity::Auto,
                    upper_sensitivity: RangeSensitivity::Auto,
                    min_slider_size: DEFAULT_RANGE_MIN_SLIDER_SIZE,
                    slider_size_fixed: false,
                    adjustment,
                    changed_handler: None,
                    value_handler: None,
                    orientation,
                    inverted: false,
                    flippable: false,
                    text_direction: RangeTextDirection::LeftToRight,
                }),
                changed: Signal::new(),
                adjust_bounds: Signal::new(),
                change_value: HandledSignal::new(),
                change_value_after: HandledSignal::new(),
                move_slider: Signal::new(),
                move_slider_after: Signal::new(),
                emissions: RefCell::new(Vec::new()),
                drag_input: Cell::new(None),
                retired: Cell::new(false),
                autoscroll: RefCell::new(None),
                value_changed: Signal::new(),
            }),
        };
        model.attach_handlers();
        model
    }

    fn attach_handlers(&self) {
        let adjustment = self.adjustment();
        let weak = Rc::downgrade(&self.inner);
        let changed_handler = adjustment.connect_changed(move |snapshot| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let payload = RangeChange::AdjustmentChanged(inner.state.borrow().snapshot(*snapshot));
            inner.changed.emit(&payload);
        });
        let weak = Rc::downgrade(&self.inner);
        let value_handler = adjustment.connect_value_changed(move |snapshot| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let payload = inner.state.borrow().snapshot(*snapshot);
            inner.value_changed.emit(&payload);
            let class = inner.class.borrow().clone();
            if let Some(class) = class {
                class.value_changed(&RangeModel { inner }, &payload);
            }
        });
        let mut state = self.inner.state.borrow_mut();
        state.changed_handler = Some(changed_handler);
        state.value_handler = Some(value_handler);
    }

    /// Return an owned shared source handle; callers may mutate it independently.
    pub fn adjustment(&self) -> Adjustment {
        self.inner.state.borrow().adjustment.clone()
    }

    /// Attach a source, disconnect the previous one and emit a replacement event; the current
    /// source is a no-op.
    pub fn set_adjustment(&self, adjustment: Adjustment) {
        if self.is_retired() || self.adjustment().same_owner(&adjustment) {
            return;
        }
        let (old, changed_handler, value_handler) = {
            let mut state = self.inner.state.borrow_mut();
            let old = std::mem::replace(&mut state.adjustment, adjustment);
            (
                old,
                state.changed_handler.take(),
                state.value_handler.take(),
            )
        };
        self.attach_handlers();
        if let Some(handler) = changed_handler {
            old.disconnect_changed(handler);
        }
        if let Some(handler) = value_handler {
            old.disconnect_value_changed(handler);
        }
        drop(old);
        self.notify_property(RangeProperty::Adjustment);
        self.inner
            .changed
            .emit(&RangeChange::AdjustmentReplaced(self.snapshot()));
    }

    pub fn set_optional_adjustment(
        &self,
        adjustment: Option<Adjustment>,
    ) -> Result<(), RangeError> {
        self.ensure_live()?;
        let adjustment = match adjustment {
            Some(adjustment) => adjustment,
            None => Adjustment::new(0.0, 0.0, 0.0, 0.0, 0.0, 0.0)?,
        };
        self.set_adjustment(adjustment);
        Ok(())
    }

    /// Return current policy and numeric properties without retaining a borrow.
    pub fn snapshot(&self) -> RangeSnapshot {
        let state = self.inner.state.borrow();
        state.snapshot(state.adjustment.snapshot())
    }

    pub fn downgrade(&self) -> WeakRangeModel {
        WeakRangeModel {
            inner: Rc::downgrade(&self.inner),
        }
    }

    /// Return the current numeric readout, including property-only out-of-range values.
    pub fn get_value(&self) -> f64 {
        self.adjustment().get_value()
    }

    fn fill_limited(&self, value: f64, lower: f64) -> f64 {
        let state = self.inner.state.borrow();
        if state.restrict_to_fill_level {
            value.min(state.fill_level.max(lower))
        } else {
            value
        }
    }

    /// Apply fill restriction and Adjustment bounds without action rounding.
    pub fn set_value(&self, value: f64) -> Result<(), RangeError> {
        self.ensure_live()?;
        if !value.is_finite() {
            return Err(AdjustmentError::NonFinite.into());
        }
        let adjustment = self.adjustment();
        let value = self.fill_limited(value, adjustment.snapshot().lower);
        Ok(adjustment.set_value(value)?)
    }

    /// Configure numeric bounds and clamp current value, retaining increments and page size.
    pub fn set_range(&self, lower: f64, upper: f64) -> Result<(), RangeError> {
        self.ensure_live()?;
        // gtk_range_set_range guards min <= max and changes nothing otherwise.
        if lower > upper {
            return Err(RangeError::InvalidPropertyValue);
        }
        let adjustment = self.adjustment();
        let state = adjustment.snapshot();
        let value = self.fill_limited(state.value, state.lower);
        Ok(adjustment.configure(
            value,
            lower,
            upper,
            state.step_increment,
            state.page_increment,
            state.page_size,
        )?)
    }

    /// Configure signed step/page increments; this also reclamps an out-of-range value.
    pub fn set_increments(&self, step: f64, page: f64) -> Result<(), RangeError> {
        self.ensure_live()?;
        let adjustment = self.adjustment();
        let state = adjustment.snapshot();
        Ok(adjustment.configure(
            state.value,
            state.lower,
            state.upper,
            step,
            page,
            state.page_size,
        )?)
    }

    pub fn get_orientation(&self) -> BoxOrientation {
        self.inner.state.borrow().orientation
    }

    pub fn get_fill_level(&self) -> f64 {
        self.inner.state.borrow().fill_level
    }

    pub fn get_show_fill_level(&self) -> bool {
        self.inner.state.borrow().show_fill_level
    }

    pub fn get_restrict_to_fill_level(&self) -> bool {
        self.inner.state.borrow().restrict_to_fill_level
    }

    pub fn get_round_digits(&self) -> i32 {
        self.inner.state.borrow().round_digits
    }

    pub fn get_lower_stepper_sensitivity(&self) -> RangeSensitivity {
        self.inner.state.borrow().lower_sensitivity
    }

    pub fn get_upper_stepper_sensitivity(&self) -> RangeSensitivity {
        self.inner.state.borrow().upper_sensitivity
    }

    pub fn get_min_slider_size(&self) -> i32 {
        self.inner.state.borrow().min_slider_size
    }

    pub fn get_slider_size_fixed(&self) -> bool {
        self.inner.state.borrow().slider_size_fixed
    }

    /// Return explicit inversion before horizontal RTL flipping.
    pub fn get_inverted(&self) -> bool {
        self.inner.state.borrow().inverted
    }

    /// Return whether horizontal RTL direction flips effective inversion.
    pub fn get_flippable(&self) -> bool {
        self.inner.state.borrow().flippable
    }

    pub fn get_text_direction(&self) -> RangeTextDirection {
        self.inner.state.borrow().text_direction
    }

    pub fn set_fill_level(&self, value: f64) -> Result<(), RangeError> {
        self.ensure_live()?;
        if !value.is_finite() {
            return Err(AdjustmentError::NonFinite.into());
        }
        let changed = self.set_policy(|state| &mut state.fill_level, value);
        if changed && self.get_restrict_to_fill_level() {
            self.set_value(self.get_value())?;
        }
        Ok(())
    }

    pub fn set_restrict_to_fill_level(&self, restrict: bool) -> Result<(), RangeError> {
        self.ensure_live()?;
        if self.set_policy(|state| &mut state.restrict_to_fill_level, restrict) {
            self.set_value(self.get_value())?;
        }
        Ok(())
    }

    pub fn set_show_fill_level(&self, show: bool) {
        self.set_policy(|state| &mut state.show_fill_level, show);
    }

    pub fn set_round_digits(&self, digits: i32) -> Result<(), RangeError> {
        self.ensure_live()?;
        if digits < RANGE_NO_ROUNDING {
            return Err(RangeError::InvalidRoundDigits);
        }
        self.set_policy(|state| &mut state.round_digits, digits);
        Ok(())
    }

    pub fn set_min_slider_size(&self, size: i32) -> Result<(), RangeError> {
        self.ensure_live()?;
        if size <= 0 {
            return Err(RangeError::InvalidSliderSize);
        }
        self.set_policy(|state| &mut state.min_slider_size, size);
        Ok(())
    }

    pub fn set_slider_size_fixed(&self, fixed: bool) {
        self.set_policy(|state| &mut state.slider_size_fixed, fixed);
    }

    pub fn set_lower_stepper_sensitivity(&self, sensitivity: RangeSensitivity) {
        self.set_policy(|state| &mut state.lower_sensitivity, sensitivity);
    }

    pub fn set_upper_stepper_sensitivity(&self, sensitivity: RangeSensitivity) {
        self.set_policy(|state| &mut state.upper_sensitivity, sensitivity);
    }

    /// Change axis and emit policy-changed only if different. Numeric value is retained.
    pub fn set_orientation(&self, orientation: BoxOrientation) {
        self.set_policy(|state| &mut state.orientation, orientation);
    }

    /// Change explicit inversion without changing numeric value; equal writes are ignored.
    pub fn set_inverted(&self, inverted: bool) {
        self.set_policy(|state| &mut state.inverted, inverted);
    }

    /// Change horizontal RTL flippability without changing numeric value.
    pub fn set_flippable(&self, flippable: bool) {
        self.set_policy(|state| &mut state.flippable, flippable);
    }

    /// Change local text direction. Vertical ranges retain explicit inversion only.
    pub fn set_text_direction(&self, direction: RangeTextDirection) {
        self.set_policy(|state| &mut state.text_direction, direction);
    }

    // Stores one policy field; on change notifies the matching property and emits PolicyChanged.
    fn set_policy<T: PartialEq>(&self, field: impl FnOnce(&mut State) -> &mut T, value: T) -> bool {
        if self.is_retired() {
            return false;
        }
        let before = self.snapshot();
        {
            let mut state = self.inner.state.borrow_mut();
            let slot = field(&mut state);
            if *slot == value {
                return false;
            }
            *slot = value;
        }
        let after = self.snapshot();
        let properties = [
            (
                RangeProperty::FillLevel,
                before.fill_level != after.fill_level,
            ),
            (RangeProperty::Inverted, before.inverted != after.inverted),
            (
                RangeProperty::LowerStepperSensitivity,
                before.lower_sensitivity != after.lower_sensitivity,
            ),
            (
                RangeProperty::RestrictToFillLevel,
                before.restrict_to_fill_level != after.restrict_to_fill_level,
            ),
            (
                RangeProperty::RoundDigits,
                before.round_digits != after.round_digits,
            ),
            (
                RangeProperty::ShowFillLevel,
                before.show_fill_level != after.show_fill_level,
            ),
            (
                RangeProperty::UpperStepperSensitivity,
                before.upper_sensitivity != after.upper_sensitivity,
            ),
        ];
        for (property, changed) in properties {
            if changed {
                self.notify_property(property);
            }
        }
        self.inner
            .changed
            .emit(&RangeChange::PolicyChanged(self.snapshot()));
        true
    }

    fn emission_scope(&self, kind: RangeEmissionKind) -> RangeEmissionScope<'_> {
        let stopped = Rc::new(Cell::new(false));
        self.inner
            .emissions
            .borrow_mut()
            .push((kind, stopped.clone()));
        RangeEmissionScope {
            stack: &self.inner.emissions,
            stopped,
        }
    }

    /// Stops the innermost running emission of kind, like g_signal_stop_emission.
    pub fn stop_emission(&self, kind: RangeEmissionKind) -> bool {
        let stack = self.inner.emissions.borrow();
        let Some((_, stopped)) = stack.iter().rev().find(|(active, _)| *active == kind) else {
            return false;
        };
        stopped.set(true);
        true
    }

    pub fn set_emission_handler_blocked(
        &self,
        kind: RangeEmissionKind,
        handler: HandlerId,
        blocked: bool,
    ) -> bool {
        match kind {
            RangeEmissionKind::ChangeValue => {
                self.inner.change_value.set_blocked(handler, blocked)
                    || self.inner.change_value_after.set_blocked(handler, blocked)
            }
            RangeEmissionKind::MoveSlider => {
                self.inner.move_slider.set_blocked(handler, blocked)
                    || self.inner.move_slider_after.set_blocked(handler, blocked)
            }
        }
    }

    // Boolean handled accumulator over a fixed handler snapshot; true when handled or stopped.
    fn emit_change_value(
        signal: &HandledSignal<RangeValueRequest>,
        request: &RangeValueRequest,
        ids: &[HandlerId],
        stopped: &Cell<bool>,
    ) -> bool {
        let mut handled = false;
        signal.emit_in(
            request,
            ids,
            |_, result| {
                handled = result;
                result
            },
            || stopped.get(),
        );
        handled || stopped.get()
    }

    /// Handled callbacks precede the class default, then after handlers run unless handled.
    /// Direct set_value bypasses rounding and cancels animation.
    pub fn change_value(&self, action: RangeAction, value: f64) -> Result<(), RangeError> {
        self.ensure_live()?;
        if !value.is_finite() {
            return Err(AdjustmentError::NonFinite.into());
        }
        let scope = self.emission_scope(RangeEmissionKind::ChangeValue);
        let normal = self.inner.change_value.snapshot_ids();
        let after = self.inner.change_value_after.snapshot_ids();
        let request = RangeValueRequest { action, value };
        if Self::emit_change_value(&self.inner.change_value, &request, &normal, &scope.stopped) {
            return Ok(());
        }
        let class = self.inner.class.borrow().clone();
        let handled = match class {
            Some(class) => class.change_value(self, &request)?,
            None => {
                self.change_value_default(action, value)?;
                false
            }
        };
        if !scope.stopped.get() && !handled {
            Self::emit_change_value(
                &self.inner.change_value_after,
                &request,
                &after,
                &scope.stopped,
            );
        }
        Ok(())
    }

    pub fn change_value_default(&self, _action: RangeAction, value: f64) -> Result<(), RangeError> {
        self.ensure_live()?;
        if !value.is_finite() {
            return Err(AdjustmentError::NonFinite.into());
        }
        self.inner.adjust_bounds.emit(&value);
        let class = self.inner.class.borrow().clone();
        if let Some(class) = class {
            class.adjust_bounds(self, value);
        }
        let snapshot = self.snapshot();
        let numbers = snapshot.adjustment;
        let maximum = (numbers.upper - numbers.page_size).max(numbers.lower);
        let mut target = self.fill_limited(value, numbers.lower);
        target = target.min(maximum).max(numbers.lower);
        if snapshot.round_digits >= 0 {
            let factor =
                (0..snapshot.round_digits).fold(1.0, |factor, _| factor * RANGE_DECIMAL_BASE);
            let rounded = (target * factor + RANGE_ROUNDING_OFFSET).floor() / factor;
            if rounded.is_nan() {
                return Err(RangeError::ArithmeticOverflow);
            }
            target = rounded.min(maximum).max(numbers.lower);
        }
        let autoscrolling = self
            .inner
            .autoscroll
            .borrow()
            .clone()
            .is_some_and(|state| state.tick.get().is_some() && state.current());
        if self.inner.drag_input.get().is_some() || autoscrolling {
            self.adjustment().set_value(target)?;
        } else {
            self.adjustment().animate_to_value(target)?;
        }
        Ok(())
    }

    pub fn start_autoscroll(
        &self,
        mode: RangeAction,
        cross_offset: f64,
    ) -> Result<RangeAutoscroll, RangeError> {
        if !matches!(
            mode,
            RangeAction::StepForward
                | RangeAction::StepBackward
                | RangeAction::PageForward
                | RangeAction::PageBackward
                | RangeAction::Start
                | RangeAction::End
        ) {
            return Err(RangeError::InvalidPropertyValue);
        }
        if !cross_offset.is_finite() {
            return Err(RangeError::ArithmeticOverflow);
        }
        let widget = self
            .geometry_owner()
            .ok_or(RangeError::GeometryUnavailable)?;
        widget.ensure_live()?;
        self.stop_autoscroll();
        let state = Rc::new(RangeAutoscrollState {
            range: Rc::downgrade(&self.inner),
            widget: widget.downgrade(),
            mode,
            cross_offset: Cell::new(cross_offset),
            tick: Cell::new(None),
        });
        *self.inner.autoscroll.borrow_mut() = Some(state.clone());
        let weak = Rc::downgrade(&state);
        let tick =
            widget.add_tick_callback(move |_| weak.upgrade().is_some_and(|state| state.advance()));
        match tick {
            Ok(tick) => state.tick.set(Some(tick)),
            Err(error) => {
                state.end();
                return Err(error.into());
            }
        }
        Ok(RangeAutoscroll(state))
    }

    pub fn stop_autoscroll(&self) {
        let retired = self.inner.autoscroll.take();
        if let Some(state) = retired {
            state.end();
        }
    }

    pub(crate) fn begin_drag_input(&self) -> Result<Rc<RangeDragLease>, RangeError> {
        if self.inner.drag_input.get().is_some() {
            return Err(RangeError::InteractionActive);
        }
        let identity = crate::identity::OwnerId::new();
        self.inner.drag_input.set(Some(identity));
        Ok(Rc::new(RangeDragLease {
            inner: Rc::downgrade(&self.inner),
            identity,
        }))
    }

    pub fn connect_adjust_bounds(&self, callback: impl Fn(&f64) + 'static) -> HandlerId {
        self.inner.adjust_bounds.connect(callback)
    }

    pub fn disconnect_adjust_bounds(&self, handler: HandlerId) -> bool {
        self.inner.adjust_bounds.disconnect(handler)
    }

    pub fn connect_change_value(
        &self,
        callback: impl Fn(&RangeValueRequest) -> bool + 'static,
    ) -> HandlerId {
        self.inner.change_value.connect(callback)
    }

    pub fn connect_change_value_after(
        &self,
        callback: impl Fn(&RangeValueRequest) -> bool + 'static,
    ) -> HandlerId {
        self.inner.change_value_after.connect(callback)
    }

    pub fn disconnect_change_value(&self, handler: HandlerId) -> bool {
        self.inner.change_value.disconnect(handler)
            || self.inner.change_value_after.disconnect(handler)
    }

    pub fn connect_move_slider(&self, callback: impl Fn(&RangeAction) + 'static) -> HandlerId {
        self.inner.move_slider.connect(callback)
    }

    pub fn connect_move_slider_after(
        &self,
        callback: impl Fn(&RangeAction) + 'static,
    ) -> HandlerId {
        self.inner.move_slider_after.connect(callback)
    }

    pub fn disconnect_move_slider(&self, handler: HandlerId) -> bool {
        self.inner.move_slider.disconnect(handler)
            || self.inner.move_slider_after.disconnect(handler)
    }

    // The source action rings the owning Widget's bell only when its final value
    // did not move. None/Jump do not scroll or emit change-value.
    pub fn move_slider_default(&self, action: RangeAction) -> Result<(), RangeError> {
        if !self.apply(action)? {
            if let Some(owner) = self.geometry_owner() {
                let _ = owner.request_error_bell();
            }
        }
        Ok(())
    }

    pub(crate) fn canonical_scroll_action(&self, action: RangeAction) -> RangeAction {
        let inverted = self.snapshot().effective_inverted;
        match action {
            RangeAction::StepLeft | RangeAction::StepUp => {
                if inverted {
                    RangeAction::StepForward
                } else {
                    RangeAction::StepBackward
                }
            }
            RangeAction::StepRight | RangeAction::StepDown => {
                if inverted {
                    RangeAction::StepBackward
                } else {
                    RangeAction::StepForward
                }
            }
            RangeAction::PageLeft | RangeAction::PageUp => {
                if inverted {
                    RangeAction::PageForward
                } else {
                    RangeAction::PageBackward
                }
            }
            RangeAction::PageRight | RangeAction::PageDown => {
                if inverted {
                    RangeAction::PageBackward
                } else {
                    RangeAction::PageForward
                }
            }
            action => action,
        }
    }

    /// Emits move-slider: ordinary handlers, the class default, then after handlers.
    pub fn move_slider(&self, action: RangeAction) -> Result<(), RangeError> {
        self.ensure_live()?;
        let scope = self.emission_scope(RangeEmissionKind::MoveSlider);
        let normal = self.inner.move_slider.snapshot_ids();
        let after = self.inner.move_slider_after.snapshot_ids();
        let stopped = || scope.stopped.get();
        self.inner
            .move_slider
            .emit_in(&action, &normal, |_, ()| false, stopped);
        if stopped() {
            return Ok(());
        }
        let class = self.inner.class.borrow().clone();
        match class {
            Some(class) => class.move_slider(self, action)?,
            None => self.move_slider_default(action)?,
        }
        if !stopped() {
            self.inner
                .move_slider_after
                .emit_in(&action, &after, |_, ()| false, stopped);
        }
        Ok(())
    }

    /// Apply one step/page/start/end action to the attached source; inversion affects only
    /// directional variants. Callbacks precede clamping and rounding; true when the value moved.
    pub fn apply(&self, action: RangeAction) -> Result<bool, RangeError> {
        self.ensure_live()?;
        if matches!(action, RangeAction::None | RangeAction::Jump) {
            return Ok(false);
        }
        let snapshot = self.snapshot();
        let numeric = snapshot.adjustment;
        let backward = match action {
            RangeAction::StepBackward | RangeAction::PageBackward => true,
            RangeAction::StepForward | RangeAction::PageForward => false,
            RangeAction::StepLeft
            | RangeAction::StepUp
            | RangeAction::PageLeft
            | RangeAction::PageUp => !snapshot.effective_inverted,
            RangeAction::StepRight
            | RangeAction::StepDown
            | RangeAction::PageRight
            | RangeAction::PageDown => snapshot.effective_inverted,
            RangeAction::Start | RangeAction::End | RangeAction::None | RangeAction::Jump => false,
        };
        let target = match action {
            RangeAction::None | RangeAction::Jump => numeric.value,
            RangeAction::Start => numeric.lower,
            RangeAction::End => numeric.upper - numeric.page_size,
            _ => {
                let increment = match action {
                    RangeAction::PageBackward
                    | RangeAction::PageForward
                    | RangeAction::PageLeft
                    | RangeAction::PageRight
                    | RangeAction::PageUp
                    | RangeAction::PageDown => numeric.page_increment,
                    _ => numeric.step_increment,
                };
                if backward {
                    numeric.value - increment
                } else {
                    numeric.value + increment
                }
            }
        };
        self.apply_requested(action, target)
    }

    fn apply_requested(&self, action: RangeAction, target: f64) -> Result<bool, RangeError> {
        let before = self.get_value();
        let signal_action = self.canonical_scroll_action(action);
        let stop_source = self.inner.stop_source.borrow().clone();
        let target = match stop_source {
            Some(source) if !matches!(action, RangeAction::Start | RangeAction::End) => {
                source.target(before, target)?
            }
            _ => target,
        };
        if !target.is_finite() {
            return Err(RangeError::ArithmeticOverflow);
        }
        self.change_value(signal_action, target)?;
        Ok(self.get_value() != before)
    }

    /// Observe current-source numeric changes, source replacement and policy changes.
    pub fn connect_changed(&self, callback: impl Fn(&RangeChange) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, id: HandlerId) -> bool {
        self.inner.changed.disconnect(id)
    }

    /// Observe current-source value emissions, including explicit manual emissions.
    pub fn connect_value_changed(&self, callback: impl Fn(&RangeSnapshot) + 'static) -> HandlerId {
        self.inner.value_changed.connect(callback)
    }

    pub fn disconnect_value_changed(&self, id: HandlerId) -> bool {
        self.inner.value_changed.disconnect(id)
    }

    pub(crate) fn bind_stop_source(&self, source: Rc<dyn RangeStopSource>) {
        self.inner.stop_source.replace(Some(source));
    }

    pub fn set_class(&self, class: Option<Rc<dyn RangeClass>>) {
        self.inner.geometry.borrow_mut().take();
        self.inner.class.replace(class);
        if let Some(owner) = self.geometry_owner() {
            let _ = owner.queue_resize();
        }
    }

    pub fn property(&self, property: RangeProperty) -> RangePropertyValue {
        match property {
            RangeProperty::Adjustment => RangePropertyValue::Adjustment(Some(self.adjustment())),
            RangeProperty::FillLevel => RangePropertyValue::Float(self.get_fill_level()),
            RangeProperty::Inverted => RangePropertyValue::Bool(self.get_inverted()),
            RangeProperty::LowerStepperSensitivity => {
                RangePropertyValue::Sensitivity(self.get_lower_stepper_sensitivity())
            }
            RangeProperty::RestrictToFillLevel => {
                RangePropertyValue::Bool(self.get_restrict_to_fill_level())
            }
            RangeProperty::RoundDigits => RangePropertyValue::I32(self.get_round_digits()),
            RangeProperty::ShowFillLevel => RangePropertyValue::Bool(self.get_show_fill_level()),
            RangeProperty::UpperStepperSensitivity => {
                RangePropertyValue::Sensitivity(self.get_upper_stepper_sensitivity())
            }
        }
    }

    pub fn set_property(
        &self,
        property: RangeProperty,
        value: RangePropertyValue,
    ) -> Result<(), RangeError> {
        self.ensure_live()?;
        // GObject freezes the owner's notify for one property write.
        let _freeze = self
            .geometry_owner()
            .and_then(|owner| owner.freeze_property_notify());
        match (property, value) {
            // "adjustment" has no explicit-notify flag: every accepted write notifies.
            (RangeProperty::Adjustment, RangePropertyValue::Adjustment(value)) => {
                let before = self.adjustment();
                self.set_optional_adjustment(value)?;
                if self.adjustment().same_owner(&before) {
                    self.notify_property(RangeProperty::Adjustment);
                }
            }
            (RangeProperty::FillLevel, RangePropertyValue::Float(value)) => {
                self.set_fill_level(value)?;
            }
            (RangeProperty::Inverted, RangePropertyValue::Bool(value)) => {
                self.set_inverted(value);
            }
            (RangeProperty::LowerStepperSensitivity, RangePropertyValue::Sensitivity(value)) => {
                self.set_lower_stepper_sensitivity(value);
            }
            (RangeProperty::RestrictToFillLevel, RangePropertyValue::Bool(value)) => {
                self.set_restrict_to_fill_level(value)?;
            }
            (RangeProperty::RoundDigits, RangePropertyValue::I32(value)) => {
                self.set_round_digits(value)?;
            }
            (RangeProperty::ShowFillLevel, RangePropertyValue::Bool(value)) => {
                self.set_show_fill_level(value);
            }
            (RangeProperty::UpperStepperSensitivity, RangePropertyValue::Sensitivity(value)) => {
                self.set_upper_stepper_sensitivity(value);
            }
            _ => return Err(RangeError::InvalidPropertyValue),
        }
        Ok(())
    }

    // notify::<name> on the bound Scale or Scrollbar widget, then the typed observers.
    fn notify_property(&self, property: RangeProperty) {
        if let Some(owner) = self.geometry_owner() {
            owner.notify_property(property.name());
        }
        self.inner.property_notify.emit(&RangePropertyNotification {
            property,
            value: self.property(property),
        });
    }

    pub fn connect_property_notify(
        &self,
        function: impl Fn(&RangePropertyNotification) + 'static,
    ) -> HandlerId {
        self.inner.property_notify.connect(function)
    }

    pub fn disconnect_property_notify(&self, handler: HandlerId) -> bool {
        self.inner.property_notify.disconnect(handler)
    }
}

impl RangeSnapshot {
    /// Fill fraction spans the whole trough using page-adjusted bounds; integer truncation precedes
    /// inversion. Caller CSS has resolved the trough content box.
    pub fn fill_geometry(
        &self,
        trough: crate::geometry::PixelRect,
    ) -> Result<Option<crate::geometry::PixelRect>, RangeError> {
        if !self.show_fill_level {
            return Ok(None);
        }
        let minimum = self.adjustment.lower;
        let maximum = self.adjustment.upper - self.adjustment.page_size;
        let usable = maximum - minimum;
        if !maximum.is_finite() || !usable.is_finite() {
            return Err(RangeError::ArithmeticOverflow);
        }
        if usable == 0.0 {
            return Ok(None);
        }
        let level = if self.fill_level > maximum {
            maximum
        } else if self.fill_level < minimum {
            minimum
        } else {
            self.fill_level
        };
        let fraction = (level - minimum) / usable;
        if !fraction.is_finite() || !(0.0..=1.0).contains(&fraction) {
            return Err(RangeError::ArithmeticOverflow);
        }
        let horizontal = self.orientation == BoxOrientation::Horizontal;
        let extent = if horizontal {
            trough.width()
        } else {
            trough.height()
        };
        let filled = (f64::from(extent) * fraction).trunc() as u32;
        let offset = if self.effective_inverted {
            extent - filled
        } else {
            0
        };
        let geometry = if horizontal {
            crate::geometry::PixelRect::new(
                trough.x() + i64::from(offset),
                trough.y(),
                filled,
                trough.height(),
            )
        } else {
            crate::geometry::PixelRect::new(
                trough.x(),
                trough.y() + i64::from(offset),
                trough.width(),
                filled,
            )
        };
        geometry
            .map(Some)
            .map_err(|_| RangeError::ArithmeticOverflow)
    }
}

/// Signed logical border supplied by a real Range subclass. Negative borders are
/// retained; final request arithmetic and caller allocations must remain valid.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RangeBorder {
    pub left: i32,
    pub right: i32,
    pub top: i32,
    pub bottom: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RangeContentsAllocation {
    pub contents: crate::geometry::PixelRect,
    pub border: RangeBorder,
}

impl RangeModel {
    fn is_retired(&self) -> bool {
        self.inner.retired.get()
    }

    fn ensure_live(&self) -> Result<(), RangeError> {
        if self.is_retired() {
            return Err(crate::widget::WidgetError::Destroyed.into());
        }
        Ok(())
    }

    // gtk_range_destroy: the destroyed range releases its adjustment's handlers and dispose
    // destroys its own; it keeps its last state and refuses later writes (terminal destroy).
    fn retire(&self) {
        self.inner.retired.set(true);
        self.stop_autoscroll();
        let (adjustment, changed, value) = {
            let mut state = self.inner.state.borrow_mut();
            (
                state.adjustment.clone(),
                state.changed_handler.take(),
                state.value_handler.take(),
            )
        };
        if let Some(handler) = changed {
            adjustment.disconnect_changed(handler);
        }
        if let Some(handler) = value {
            adjustment.disconnect_value_changed(handler);
        }
        self.inner.property_notify.disconnect_all();
        self.inner.adjust_bounds.disconnect_all();
        self.inner.change_value.disconnect_all();
        self.inner.change_value_after.disconnect_all();
        self.inner.move_slider.disconnect_all();
        self.inner.move_slider_after.disconnect_all();
        self.inner.changed.disconnect_all();
        self.inner.value_changed.disconnect_all();
    }

    fn geometry_owner(&self) -> Option<crate::widget::WidgetState> {
        self.inner
            .geometry_owner
            .borrow()
            .as_ref()
            .and_then(|owner| owner.upgrade())
    }

    pub(crate) fn bind_geometry_owner(
        &self,
        owner: &crate::widget::WidgetState,
    ) -> Result<(), RangeError> {
        owner
            .ensure_live()
            .map_err(|_| RangeError::GeometryUnavailable)?;
        if self
            .geometry_owner()
            .is_some_and(|current| !current.shares_state_with(owner))
        {
            return Err(RangeError::GeometryUnavailable);
        }
        *self.inner.geometry_owner.borrow_mut() = Some(owner.downgrade());
        let weak = self.downgrade();
        owner.connect_changed(move |change| {
            if let (crate::widget::WidgetChange::Destroyed, Some(range)) = (change, weak.upgrade())
            {
                range.retire();
            }
        })?;
        Ok(())
    }

    pub fn range_border(&self, default: RangeBorder) -> Result<RangeBorder, RangeError> {
        let class = self.inner.class.borrow().clone();
        match class {
            Some(class) => class.get_range_border(self, default),
            None => Ok(default),
        }
    }

    pub fn range_size_request(
        &self,
        orientation: BoxOrientation,
        default: crate::layout::RequestedSize,
    ) -> Result<crate::layout::RequestedSize, RangeError> {
        let class = self.inner.class.borrow().clone();
        match class {
            Some(class) => class.get_range_size_request(self, orientation, default),
            None => Ok(default),
        }
    }

    pub fn measure_geometry(
        &self,
        contents: crate::box_layout::BoxMeasurement,
        default_border: RangeBorder,
        orientation: BoxOrientation,
        subclass: crate::layout::RequestedSize,
    ) -> Result<crate::layout::RequestedSize, RangeError> {
        let border = self.range_border(default_border)?;
        let (contents, extra) = match orientation {
            BoxOrientation::Horizontal => (
                contents.horizontal,
                i64::from(border.left) + i64::from(border.right),
            ),
            BoxOrientation::Vertical => (
                contents.vertical,
                i64::from(border.top) + i64::from(border.bottom),
            ),
        };
        let extent = |value: u32| {
            u32::try_from(i64::from(value) + extra).map_err(|_| RangeError::ArithmeticOverflow)
        };
        let minimum = extent(contents.minimum())?;
        let natural = extent(contents.natural())?;
        let extra = self.range_size_request(orientation, subclass)?;
        crate::layout::RequestedSize::new(
            minimum.max(extra.minimum()),
            natural.max(extra.natural()),
        )
        .map_err(|_| RangeError::ArithmeticOverflow)
    }

    /// Records the last allocated range and slider rectangles; a class change clears them.
    pub(crate) fn record_geometry(&self, range: PixelRect, slider: PixelRect) {
        *self.inner.geometry.borrow_mut() = Some(RangeGeometry {
            range,
            slider,
            orientation: self.get_orientation(),
        });
    }

    pub fn get_range_rect(&self) -> Result<PixelRect, RangeError> {
        let geometry = self.inner.geometry.borrow();
        let geometry = geometry.as_ref().ok_or(RangeError::GeometryUnavailable)?;
        Ok(geometry.range)
    }

    pub fn get_slider_range(&self) -> Result<(i64, i64), RangeError> {
        let geometry = self.inner.geometry.borrow();
        let geometry = geometry.as_ref().ok_or(RangeError::GeometryUnavailable)?;
        Ok(match geometry.orientation {
            BoxOrientation::Horizontal => (geometry.slider.x(), geometry.slider.right()),
            BoxOrientation::Vertical => (geometry.slider.y(), geometry.slider.bottom()),
        })
    }

    pub fn allocate_contents(
        &self,
        allocation: crate::geometry::PixelRect,
        minimum: crate::box_layout::BoxMeasurement,
        default: RangeBorder,
    ) -> Result<RangeContentsAllocation, RangeError> {
        let border = self.range_border(default)?;

        let mut left = i64::from(border.left);
        let mut right = i64::from(border.right);
        let mut top = i64::from(border.top);
        let mut bottom = i64::from(border.bottom);
        let mut width = i64::from(minimum.horizontal.minimum());
        let mut height = i64::from(minimum.vertical.minimum());
        let horizontal_border = self.get_orientation() == BoxOrientation::Vertical;
        let extra = i64::from(allocation.width()) - left - right - width;
        if extra > 0 {
            if horizontal_border {
                left += extra / 2;
                right += extra / 2 + extra % 2;
            } else {
                width += extra;
            }
        }
        let shortage = width - i64::from(allocation.width());
        if shortage > 0 {
            width = i64::from(allocation.width());
            left = 0;
            right = 0;
        } else {
            let shortage = width + left + right - i64::from(allocation.width());
            if shortage > 0 {
                left -= shortage / 2;
                right -= shortage / 2 + shortage % 2;
            }
        }
        let extra = i64::from(allocation.height()) - top - bottom - height;
        if extra > 0 {
            if horizontal_border {
                height += extra;
            } else {
                top += extra / 2;
                bottom += extra / 2 + extra % 2;
            }
        }
        let shortage = height - i64::from(allocation.height());
        if shortage > 0 {
            height = i64::from(allocation.height());
            top = 0;
            bottom = 0;
        } else {
            let shortage = height + top + bottom - i64::from(allocation.height());
            if shortage > 0 {
                top -= shortage / 2;
                bottom -= shortage / 2 + shortage % 2;
            }
        }
        let x = allocation
            .x()
            .checked_add(left)
            .ok_or(RangeError::ArithmeticOverflow)?;
        let y = allocation
            .y()
            .checked_add(top)
            .ok_or(RangeError::ArithmeticOverflow)?;
        let contents = crate::geometry::PixelRect::new(
            x,
            y,
            u32::try_from(width).map_err(|_| RangeError::ArithmeticOverflow)?,
            u32::try_from(height).map_err(|_| RangeError::ArithmeticOverflow)?,
        )
        .map_err(|_| RangeError::ArithmeticOverflow)?;
        let part = |value| i32::try_from(value).map_err(|_| RangeError::ArithmeticOverflow);
        Ok(RangeContentsAllocation {
            contents,
            border: RangeBorder {
                left: part(left)?,
                right: part(right)?,
                top: part(top)?,
                bottom: part(bottom)?,
            },
        })
    }
}
