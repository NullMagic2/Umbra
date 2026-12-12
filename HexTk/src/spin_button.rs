//! Module: hex_toolkit::spin_button
//! Purpose: Own a concrete numeric entry with GTK-derived spin, panel and update rules.
//! Created: 2026-10-05
//! Architecture: Entry supplies editing/base state and Adjustment owns numeric bounds; this body
//! owns formatting/filter policy, the +/- panel gadgets (CSS button nodes, input-only windows,
//! timer repeat, keys, scroll) through a chained Entry widget class, and numeric text width.
//! Conversion uses the Rust decimal/hex prefix reader and the construction-time numeric locale.
//! Unicode data uses reference/Unicode-License.txt; Unicode, Inc. All rights reserved.
//! Provenance: GTK 3.24.52 gtkspinbutton.c, Lars Hamann, Stefan Jeske and GTK Team,
//! LGPL-2.0-or-later; independent Rust translation.

use crate::adjustment::{Adjustment, AdjustmentError, AdjustmentSnapshot};
use crate::box_layout::BoxOrientation;
use crate::context::{RuntimeTimer, WeakRuntimeTimingService};
use crate::editable::{EditableClass, EditableError, EditableModel, EditableSnapshot};
use crate::entry::{Entry, EntryError};
use crate::gdk_event::{GdkEvent, GdkEventMask, GdkScrollDirection};
use crate::gdk_window::{GdkWindow, GdkWindowError};
use crate::geometry::{GdkRectangle, PixelRect};
use crate::range::RangeAction;
use crate::signal::{HandledSignal, HandlerId, Signal};
use crate::widget::{
    WidgetAccelRequest, WidgetAccessibleError, WidgetChange, WidgetChildNotification, WidgetClass,
    WidgetClassError, WidgetDragDataReceived, WidgetDragDataRequest, WidgetDragDestinationEvent,
    WidgetDragFailure, WidgetDragLeave, WidgetDragSourceEvent, WidgetDraw, WidgetError,
    WidgetEvent, WidgetFocusRequest, WidgetHelpRequest, WidgetLegacyState, WidgetNativeClassFuture,
    WidgetNativeError, WidgetParentEvent, WidgetSelectionGet, WidgetSelectionReceived, WidgetState,
    WidgetStateFlagsChange, WidgetTooltipError, WidgetTooltipQuery,
};
use crate::widget_layout::{
    WidgetAxisSize, WidgetBaselines, WidgetLayoutAxis, WidgetLayoutDirection, WidgetLayoutError,
};
use crate::widget_path::WidgetPathState;
use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::{Rc, Weak};

/// Source tolerance used for direct value assignment and endpoint wrapping.
pub const SPIN_BUTTON_EPSILON: f64 = 1e-10;
/// GTK's maximum digits property value.
pub const MAX_SPIN_BUTTON_DIGITS: u32 = 20;
/// Source convenience constructor's page-to-step multiplier.
pub const SPIN_BUTTON_PAGE_MULTIPLIER: f64 = 10.0;
/// Source temporary negative-zero string capacity, including its terminator.
pub const SPIN_BUTTON_NEGATIVE_ZERO_CAPACITY: usize = 8;
const SPIN_BUTTON_ACCELERATION_CALLS: u32 = 5;
/// GTK MIN_SPIN_BUTTON_WIDTH: smallest numeric text width, in logical pixels.
pub const MIN_SPIN_BUTTON_WIDTH: u32 = 30;
/// Bounds are clamped to this magnitude before their formatted width is measured.
const SPIN_TEXT_WIDTH_VALUE_LIMIT: f64 = 1e7;
/// GTK TIMEOUT_INITIAL and TIMEOUT_REPEAT for a held panel, in milliseconds.
const SPIN_TIMEOUT_INITIAL_MS: u64 = 500;
const SPIN_TIMEOUT_REPEAT_MS: u64 = 50;
const SPIN_PANEL_NODE: &str = "button";
const SPIN_PRIMARY_BUTTON: u32 = 1;
const SPIN_MIDDLE_BUTTON: u32 = 2;
const SPIN_SECONDARY_BUTTON: u32 = 3;
/// gtk_spin_button_init event mask; realize adds key releases.
const SPIN_BUTTON_EVENTS: GdkEventMask = GdkEventMask::BUTTON_PRESS
    .union(GdkEventMask::BUTTON_RELEASE)
    .union(GdkEventMask::POINTER_MOTION)
    .union(GdkEventMask::LEAVE_NOTIFY)
    .union(GdkEventMask::ENTER_NOTIFY)
    .union(GdkEventMask::SCROLL);
const SPIN_PANEL_EVENTS: GdkEventMask = GdkEventMask::BUTTON_PRESS
    .union(GdkEventMask::BUTTON_RELEASE)
    .union(GdkEventMask::LEAVE_NOTIFY)
    .union(GdkEventMask::ENTER_NOTIFY)
    .union(GdkEventMask::POINTER_MOTION);
/// Halving divisor for centering an extent.
const SPIN_CENTER_DIVISOR: u32 = 2;
/// gtk_spin_button swipe_gesture_update: vertical velocity divisor per spin step.
const SPIN_SWIPE_VELOCITY_DIVISOR: f64 = 20.0;
/// Unallocated panel windows are created at this placeholder extent.
const SPIN_PENDING_PANEL_EXTENT: i32 = 1;
const SPIN_BINDING_MODIFIERS: u32 = crate::accelerator::ACCEL_SHIFT
    | crate::accelerator::ACCEL_CONTROL
    | crate::accelerator::ACCEL_ALT
    | crate::accelerator::ACCEL_MOD4
    | crate::accelerator::ACCEL_SUPER
    | crate::accelerator::ACCEL_HYPER
    | crate::accelerator::ACCEL_META;
/// GtkSpinButton class bindings: key name, exact modifiers and the change-value scroll.
const SPIN_KEY_BINDINGS: [(&str, u32, RangeAction); 10] = [
    ("Up", 0, RangeAction::StepUp),
    ("KP_Up", 0, RangeAction::StepUp),
    ("Down", 0, RangeAction::StepDown),
    ("KP_Down", 0, RangeAction::StepDown),
    ("Page_Up", 0, RangeAction::PageUp),
    ("Page_Down", 0, RangeAction::PageDown),
    ("End", crate::accelerator::ACCEL_CONTROL, RangeAction::End),
    (
        "Home",
        crate::accelerator::ACCEL_CONTROL,
        RangeAction::Start,
    ),
    (
        "Page_Up",
        crate::accelerator::ACCEL_CONTROL,
        RangeAction::End,
    ),
    (
        "Page_Down",
        crate::accelerator::ACCEL_CONTROL,
        RangeAction::Start,
    ),
];

/// Stepper gadgets "button.down" (list-remove-symbolic) and "button.up" (list-add-symbolic).
/// Order: horizontal LTR text, down, up; RTL down, up, text; vertical up, text, down.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SpinButtonPanel {
    Down,
    Up,
}

impl SpinButtonPanel {
    pub const ALL: [Self; 2] = [Self::Down, Self::Up];

    fn index(self) -> usize {
        self as usize
    }

    fn style_class(self) -> &'static str {
        match self {
            Self::Down => "down",
            Self::Up => "up",
        }
    }

    fn icon_name(self) -> &'static str {
        match self {
            Self::Down => "list-remove-symbolic",
            Self::Up => "list-add-symbolic",
        }
    }

    fn sign(self) -> f64 {
        match self {
            Self::Down => -1.0,
            Self::Up => 1.0,
        }
    }
}

/// Owns the resolved decimal separator for conversion/formatting, keeping GTK's first-byte
/// conventions only for insertion filtering; clones share immutable text, no libc state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SpinButtonNumericLocale {
    decimal: u8,
    decimal_point: Rc<str>,
    positive: u8,
    negative: u8,
}

impl SpinButtonNumericLocale {
    pub fn new(decimal_point: &str, positive_sign: &str, negative_sign: &str) -> Self {
        let first = |sign: &str, default| {
            sign.as_bytes()
                .first()
                .copied()
                .filter(|byte| *byte != 0)
                .unwrap_or(default)
        };
        let mut positive = first(positive_sign, b'+');
        if cfg!(target_os = "windows") && positive.is_ascii_digit() {
            positive = b'+';
        }
        Self {
            decimal: decimal_point.as_bytes().first().copied().unwrap_or(0),
            decimal_point: Rc::from(decimal_point),
            positive,
            negative: first(negative_sign, b'-'),
        }
    }

    pub fn decimal_point(&self) -> &str {
        &self.decimal_point
    }

    /// The process numeric locale as localeconv reports it, with GTK's fallback signs; an
    /// unavailable or unusable locale service keeps the C locale.
    pub fn current() -> Self {
        let Ok(decimal) = crate::localization::runtime_decimal_point() else {
            return Self::default();
        };
        if decimal.is_whitespace()
            || decimal.is_alphanumeric()
            || matches!(decimal, '\0' | '+' | '-')
        {
            return Self::default();
        }
        Self::new(&decimal.to_string(), "+", "-")
    }
}

impl Default for SpinButtonNumericLocale {
    fn default() -> Self {
        Self::new(".", "+", "-")
    }
}

/// Text-to-value commit policy, independent of editable/user interaction state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SpinButtonUpdatePolicy {
    /// Use the parsed prefix despite an invalid suffix, then apply numeric bounds.
    Always,
    /// Restore numeric output when parsing fails or the value lies outside bounds.
    IfValid,
}

/// Programmatic spin directions: step actions use the signed step increment unless
/// overridden, page actions the page increment; Home/End move only beyond epsilon.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SpinType {
    StepForward,
    StepBackward,
    PageForward,
    PageBackward,
    Home,
    End,
    UserDefined,
}

/// Current numeric, editable and policy state, as passed to hooks and observers.
#[derive(Clone, Debug, PartialEq)]
pub struct SpinButtonSnapshot {
    /// Shared numeric state, including any property-only out-of-range value.
    pub adjustment: AdjustmentSnapshot,
    pub editable: EditableSnapshot,
    /// Fixed-point decimal places, at most MAX_SPIN_BUTTON_DIGITS.
    pub digits: u32,
    /// Finite repeat acceleration used by held panels and repeated change-value keys.
    pub climb_rate: f64,
    pub update_policy: SpinButtonUpdatePolicy,
    pub numeric: bool,
    pub wrap: bool,
    /// Snap to the signed step lattice, with ties toward its higher tick index.
    pub snap_to_ticks: bool,
}

/// Reason carried by the changed signal, distinct from GTK property notification.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SpinButtonChangeKind {
    Policy,
    Configured,
    /// The current Adjustment emitted changed without necessarily changing value.
    AdjustmentChanged,
    ValueChanged,
    /// Editable text, selection, limit or read-only policy committed.
    EditableChanged,
    HooksChanged,
    Destroyed,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SpinButtonInputQuery {
    pub snapshot: SpinButtonSnapshot,
}

/// Typed input result; Always applies its supplied prefix despite invalid suffixes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SpinButtonInput {
    Unhandled,
    Value(f64),
    /// Reject under IfValid; under Always use this explicitly supplied prefix.
    Invalid(f64),
}

#[derive(Clone, Debug, PartialEq)]
pub struct SpinButtonOutputQuery {
    pub snapshot: SpinButtonSnapshot,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SpinButtonOutput {
    Unhandled,
    /// Replace entry text with caller-owned formatting; embedded NUL is rejected.
    Text(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SpinButtonError {
    Widget(WidgetError),
    /// Adjustment finite/bounds/page policy rejected the supplied configuration.
    Adjustment(AdjustmentError),
    Entry(EntryError),
    /// NaN or a nonfinite configuration/arithmetic result cannot enter numeric state.
    NonFinite,
    InvalidNumericLocale,
    TooManyDigits,
    /// Convenience constructor requires a nonzero step.
    ZeroStep,
    /// Numeric arithmetic or integer conversion exceeded the finite/i32 domain.
    ArithmeticOverflow,
    /// Source numeric insertion checks rejected the proposed user edit.
    NumericTextRejected,
    InvalidProperty,
    /// Panel or numeric-width style, font, icon or paint resolution failed.
    PanelRender,
    /// A panel input-only window could not be created, placed or destroyed.
    PanelNative,
    /// The touch swipe gesture could not be installed.
    Gesture,
}

impl fmt::Display for SpinButtonError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "spin button error: {self:?}")
    }
}

impl std::error::Error for SpinButtonError {}

impl From<WidgetError> for SpinButtonError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<AdjustmentError> for SpinButtonError {
    fn from(error: AdjustmentError) -> Self {
        Self::Adjustment(error)
    }
}

impl From<EntryError> for SpinButtonError {
    fn from(error: EntryError) -> Self {
        Self::Entry(error)
    }
}

impl From<EditableError> for SpinButtonError {
    fn from(error: EditableError) -> Self {
        Self::Entry(EntryError::Editable(error))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SpinButtonProperty {
    Adjustment,
    ClimbRate,
    Digits,
    Numeric,
    SnapToTicks,
    UpdatePolicy,
    Value,
    Wrap,
    Orientation,
}

const SPIN_PROPERTY_NAMES: [&str; 9] = [
    "adjustment",
    "climb-rate",
    "digits",
    "numeric",
    "snap-to-ticks",
    "update-policy",
    "value",
    "wrap",
    "orientation",
];

impl SpinButtonProperty {
    const ALL: [Self; 9] = [
        Self::Adjustment,
        Self::ClimbRate,
        Self::Digits,
        Self::Numeric,
        Self::SnapToTicks,
        Self::UpdatePolicy,
        Self::Value,
        Self::Wrap,
        Self::Orientation,
    ];

    fn name(self) -> &'static str {
        SPIN_PROPERTY_NAMES[self as usize]
    }

    fn from_name(name: &str) -> Option<Self> {
        let index = SPIN_PROPERTY_NAMES
            .iter()
            .position(|known| *known == name)?;
        Some(Self::ALL[index])
    }
}

#[derive(Clone)]
pub enum SpinButtonPropertyValue {
    Adjustment(Adjustment),
    ClimbRate(f64),
    Digits(u32),
    Numeric(bool),
    SnapToTicks(bool),
    UpdatePolicy(SpinButtonUpdatePolicy),
    Value(f64),
    Wrap(bool),
    Orientation(BoxOrientation),
}

#[derive(Clone, Debug, PartialEq)]
pub struct SpinButtonPropertyNotification {
    pub property: SpinButtonProperty,
    pub source: SpinButtonSnapshot,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SpinButtonChangeValue {
    pub action: RangeAction,
    pub source: SpinButtonSnapshot,
}

/// Input is last-return-wins and output stops at the first handled result; a class override can
/// leave either slot absent. change_value_default owns repeat acceleration.
pub trait SpinButtonClass {
    fn input(&self, _spin: &SpinButton, _query: &SpinButtonInputQuery) -> Option<SpinButtonInput> {
        None
    }

    fn output(&self, _spin: &SpinButton, _query: &SpinButtonOutputQuery) -> SpinButtonOutput {
        SpinButtonOutput::Unhandled
    }

    fn value_changed(&self, _spin: &SpinButton, _source: &SpinButtonSnapshot) {}

    fn wrapped(&self, _spin: &SpinButton, _source: &SpinButtonSnapshot) {}

    fn change_value(
        &self,
        spin: &SpinButton,
        event: &SpinButtonChangeValue,
    ) -> Result<(), SpinButtonError> {
        spin.change_value_default(event.action)
    }
}

struct DefaultSpinClass;

impl SpinButtonClass for DefaultSpinClass {}

struct SpinInputEmission {
    query: SpinButtonInputQuery,
    result: Cell<SpinButtonInput>,
}

struct SpinOutputEmission {
    query: SpinButtonOutputQuery,
    result: RefCell<SpinButtonOutput>,
}

type InputHook = Rc<dyn Fn(&SpinButtonInputQuery) -> SpinButtonInput>;

type OutputHook = Rc<dyn Fn(&SpinButtonOutputQuery) -> SpinButtonOutput>;

struct State {
    adjustment: Adjustment,
    source_handlers: Option<(HandlerId, HandlerId)>,
    digits: u32,
    climb_rate: f64,
    update_policy: SpinButtonUpdatePolicy,
    numeric: bool,
    wrap: bool,
    snap_to_ticks: bool,
}

impl State {
    fn disconnect_source(&mut self) {
        if let Some((changed, value)) = self.source_handlers.take() {
            self.adjustment.disconnect_changed(changed);
            self.adjustment.disconnect_value_changed(value);
        }
    }
}

struct Inner {
    entry: Entry,
    state: RefCell<State>,
    changed: Signal<SpinButtonChangeKind>,
    value_changed: Signal<SpinButtonSnapshot>,
    wrapped: Signal<SpinButtonSnapshot>,
    class: RefCell<Option<Rc<dyn SpinButtonClass>>>,
    input_signal: Signal<SpinInputEmission>,
    output_signal: HandledSignal<SpinOutputEmission>,
    change_value_signal: Signal<SpinButtonChangeValue>,
    timer_step: Cell<f64>,
    timer_calls: Cell<u32>,
    input: RefCell<Option<InputHook>>,
    output: RefCell<Option<OutputHook>>,
    numeric_locale: RefCell<SpinButtonNumericLocale>,
    editable_handler: Cell<Option<HandlerId>>,
    base_handler: Cell<Option<HandlerId>>,
    orientation: Cell<BoxOrientation>,
    orientation_style: crate::widget::WidgetOrientationStyle,
    panels: SpinPanels,
}

/// GtkSpinButtonPrivate panel state: last margin boxes (allocation coordinates), input-only
/// windows, hover/press panels, pressed button, repeat timer and the last class failure.
#[derive(Default)]
struct SpinPanels {
    outer: Cell<[Option<GdkRectangle>; 2]>,
    windows: RefCell<Vec<(SpinButtonPanel, GdkWindow)>>,
    in_child: Cell<Option<SpinButtonPanel>>,
    click_child: Cell<Option<SpinButtonPanel>>,
    button: Cell<u32>,
    need_timer: Cell<bool>,
    timer: RefCell<Option<RuntimeTimer>>,
    icons: RefCell<[Option<SpinPanelIcon>; 2]>,
    swipe: RefCell<Option<crate::gesture::Gesture>>,
    error: Cell<Option<SpinButtonError>>,
}

/// Loaded panel icon, reused while the panel color and icon effect are unchanged.
struct SpinPanelIcon {
    color: crate::color::ProfiledColor,
    effect: crate::css::CssIconEffect,
    pixels: std::sync::Arc<crate::image::ImagePixels>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.state.get_mut().disconnect_source();
        if let Some(handler) = self.editable_handler.take() {
            self.entry.editable().disconnect_change(handler);
        }
        if let Some(handler) = self.base_handler.take() {
            self.entry.widget().disconnect_changed(handler);
        }
    }
}

/// Shared Entry/numeric policy; callbacks and hooks run outside borrows (capture self weakly).
/// Raw Entry access bypasses the numeric filters.
#[derive(Clone)]
pub struct SpinButton {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakSpinButton {
    inner: Weak<Inner>,
}

impl WeakSpinButton {
    pub fn upgrade(&self) -> Option<SpinButton> {
        self.inner.upgrade().map(|inner| SpinButton { inner })
    }
}

/// Entry class overrides: activation updates editable numeric text before the inherited
/// default; the text area excludes the panels; the unset-width minimum is the bounds width.
struct SpinEntryClass(WeakSpinButton);

impl crate::entry::EntryClass for SpinEntryClass {
    fn activate(&self, entry: &Entry, _event: &crate::entry::EntryActivation) -> bool {
        if let Some(spin) = self.0.upgrade() {
            if entry.editable().get_editable() {
                let _ = spin.update();
            }
        }
        false
    }

    fn get_text_area_size(&self, entry: &Entry) -> Result<GdkRectangle, EntryError> {
        let content = entry.get_text_area_size_default()?;
        let Some(spin) = self.0.upgrade() else {
            return Ok(content);
        };
        if !spin.widget().is_visible() {
            return Ok(content);
        }
        match spin.panel_layout(content) {
            Ok((text, _)) => Ok(text),
            Err(error) => {
                spin.keep_class_error(error);
                Ok(content)
            }
        }
    }

    fn text_minimum_width(&self, _entry: &Entry) -> Option<u32> {
        let spin = self.0.upgrade()?;
        Some(spin.numeric_text_width().unwrap_or_else(|error| {
            spin.keep_class_error(error);
            MIN_SPIN_BUTTON_WIDTH
        }))
    }
}

impl SpinButton {
    /// Construct a hidden sensitive concrete numeric entry. None supplies GTK's
    /// all-zero Adjustment. Finite signed climb rates are retained; digits <=20.
    pub fn new(
        adjustment: Option<Adjustment>,
        climb_rate: f64,
        digits: u32,
    ) -> Result<Self, SpinButtonError> {
        validate_configuration(climb_rate, digits)?;
        let adjustment = match adjustment {
            Some(adjustment) => adjustment,
            None => zero_adjustment()?,
        };
        let numeric = adjustment.snapshot();
        let locale = SpinButtonNumericLocale::current();
        let link: Rc<std::cell::OnceCell<WeakSpinButton>> = Rc::new(std::cell::OnceCell::new());
        let class_link = link.clone();
        let entry = Entry::with_class_wrapper(
            &format_value(numeric.value, digits, &locale),
            move |parent| {
                Rc::new(SpinWidgetClass {
                    parent,
                    spin: class_link,
                })
            },
        )?;
        entry
            .widget()
            .set_constructed_type("GtkSpinButton", "spinbutton");
        let spin = Self {
            inner: Rc::new(Inner {
                entry,
                state: RefCell::new(State {
                    adjustment,
                    source_handlers: None,
                    digits,
                    climb_rate,
                    update_policy: SpinButtonUpdatePolicy::Always,
                    numeric: false,
                    wrap: false,
                    snap_to_ticks: false,
                }),
                changed: Signal::new(),
                value_changed: Signal::new(),
                wrapped: Signal::new(),
                class: RefCell::new(None),
                input_signal: Signal::new(),
                output_signal: HandledSignal::new(),
                change_value_signal: Signal::new(),
                timer_step: Cell::new(numeric.step_increment),
                timer_calls: Cell::new(0),
                input: RefCell::new(None),
                output: RefCell::new(None),
                editable_handler: Cell::new(None),
                numeric_locale: RefCell::new(locale),
                base_handler: Cell::new(None),
                orientation: Cell::new(BoxOrientation::Horizontal),
                orientation_style: crate::widget::WidgetOrientationStyle::new(),
                panels: SpinPanels::default(),
            }),
        };
        let _ = link.set(spin.downgrade());
        spin.attach_source();
        let weak = spin.downgrade();
        let handler = spin.entry().editable().connect_change(move |_| {
            if let Some(spin) = weak.upgrade() {
                if !spin.widget().is_destroyed() {
                    spin.inner
                        .changed
                        .emit(&SpinButtonChangeKind::EditableChanged);
                    // Panel insensitivity follows the editable flag.
                    let _ = spin.widget().queue_draw();
                }
            }
        });
        spin.inner.editable_handler.set(Some(handler));
        let weak = spin.downgrade();
        let handler = spin.widget().connect_changed(move |change| {
            if let (WidgetChange::Destroyed, Some(spin)) = (change, weak.upgrade()) {
                spin.record_destruction();
            }
        })?;
        spin.inner.base_handler.set(Some(handler));
        let weak = spin.downgrade();
        spin.widget().set_owned_body_capture(move || {
            weak.upgrade().map(crate::widget_object::OwnedWidget::new)
        })?;
        spin.entry()
            .set_class(Some(Rc::new(SpinEntryClass(spin.downgrade()))));
        let model = spin.entry().editable();
        model.set_class(Some(Rc::new(SpinEditableClass {
            parent: model.class(),
            spin: spin.downgrade(),
        })));
        let widget = spin.widget();
        widget
            .set_events(widget.get_events().union(SPIN_BUTTON_EVENTS))
            .map_err(|_| SpinButtonError::PanelNative)?;
        spin.synchronize_orientation_style();
        spin.install_swipe()?;
        Ok(spin)
    }

    /// Source convenience policy: initial minimum, page=10*step, logarithmic
    /// precision capped at 20, climb rate=step, numeric=true. Overflow rejects.
    pub fn with_range(minimum: f64, maximum: f64, step: f64) -> Result<Self, SpinButtonError> {
        if !step.is_finite() {
            return Err(SpinButtonError::NonFinite);
        }
        if step == 0.0 {
            return Err(SpinButtonError::ZeroStep);
        }
        let page = finite(step * SPIN_BUTTON_PAGE_MULTIPLIER)?;
        let digits = if step.abs() >= 1.0 {
            0
        } else {
            (-step.abs().log10().floor()).min(f64::from(MAX_SPIN_BUTTON_DIGITS)) as u32
        };
        let spin = Self::new(
            Some(Adjustment::new(minimum, minimum, maximum, step, page, 0.0)?),
            step,
            digits,
        )?;
        spin.set_numeric(true)?;
        Ok(spin)
    }

    pub fn widget(&self) -> WidgetState {
        self.inner.entry.widget()
    }

    /// Shared Entry body; raw application editing and direct Entry activation do
    /// not apply SpinButton's numeric filter. Use spin methods for those.
    pub fn entry(&self) -> Entry {
        self.inner.entry.clone()
    }

    pub fn adjustment(&self) -> Adjustment {
        self.inner.state.borrow().adjustment.clone()
    }

    pub fn downgrade(&self) -> WeakSpinButton {
        WeakSpinButton {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn snapshot(&self) -> SpinButtonSnapshot {
        let state = self.inner.state.borrow();
        SpinButtonSnapshot {
            adjustment: state.adjustment.snapshot(),
            editable: self.inner.entry.editable().snapshot(),
            digits: state.digits,
            climb_rate: state.climb_rate,
            update_policy: state.update_policy,
            numeric: state.numeric,
            wrap: state.wrap,
            snap_to_ticks: state.snap_to_ticks,
        }
    }

    pub fn value(&self) -> f64 {
        self.adjustment().get_value()
    }

    /// Source nearest integer, with ties toward positive infinity; out-of-i32 errors.
    pub fn value_as_int(&self) -> Result<i32, SpinButtonError> {
        let value = nearest_higher_tie(self.value());
        if value < f64::from(i32::MIN) || value > f64::from(i32::MAX) {
            return Err(SpinButtonError::ArithmeticOverflow);
        }
        Ok(value as i32)
    }

    pub fn digits(&self) -> u32 {
        self.inner.state.borrow().digits
    }

    pub fn climb_rate(&self) -> f64 {
        self.inner.state.borrow().climb_rate
    }

    /// Signed step and page increments from the current numeric source.
    pub fn increments(&self) -> (f64, f64) {
        let state = self.adjustment().snapshot();
        (state.step_increment, state.page_increment)
    }

    /// Literal numeric lower and upper bounds, independent of page size.
    pub fn range(&self) -> (f64, f64) {
        let state = self.adjustment().snapshot();
        (state.lower, state.upper)
    }

    pub fn update_policy(&self) -> SpinButtonUpdatePolicy {
        self.inner.state.borrow().update_policy
    }

    pub fn numeric(&self) -> bool {
        self.inner.state.borrow().numeric
    }

    pub fn wrap(&self) -> bool {
        self.inner.state.borrow().wrap
    }

    pub fn snap_to_ticks(&self) -> bool {
        self.inner.state.borrow().snap_to_ticks
    }

    pub fn set_class(&self, class: Option<Rc<dyn SpinButtonClass>>) -> Result<(), SpinButtonError> {
        self.live()?;
        let retired = self.inner.class.replace(class);
        drop(retired);
        Ok(())
    }

    fn class(&self) -> Rc<dyn SpinButtonClass> {
        self.inner
            .class
            .borrow()
            .clone()
            .unwrap_or_else(|| Rc::new(DefaultSpinClass))
    }

    pub fn property(&self, property: SpinButtonProperty) -> SpinButtonPropertyValue {
        use SpinButtonPropertyValue as V;
        match property {
            SpinButtonProperty::Adjustment => V::Adjustment(self.adjustment()),
            SpinButtonProperty::ClimbRate => V::ClimbRate(self.climb_rate()),
            SpinButtonProperty::Digits => V::Digits(self.digits()),
            SpinButtonProperty::Numeric => V::Numeric(self.numeric()),
            SpinButtonProperty::SnapToTicks => V::SnapToTicks(self.snap_to_ticks()),
            SpinButtonProperty::UpdatePolicy => V::UpdatePolicy(self.update_policy()),
            SpinButtonProperty::Value => V::Value(self.value()),
            SpinButtonProperty::Wrap => V::Wrap(self.wrap()),
            SpinButtonProperty::Orientation => V::Orientation(self.orientation()),
        }
    }

    /// One notify freeze per write, as g_object_set_property holds.
    pub fn set_property(&self, value: SpinButtonPropertyValue) -> Result<(), SpinButtonError> {
        use SpinButtonPropertyValue as V;
        let _freeze = self.widget().freeze_notify();
        match value {
            // The adjustment property lacks explicit-notify: every write notifies it.
            V::Adjustment(value) => {
                self.set_adjustment(Some(value))?;
                self.notify(SpinButtonProperty::Adjustment);
                Ok(())
            }
            V::ClimbRate(value) if value >= 0.0 => self.configure(None, value, self.digits()),
            V::ClimbRate(_) => Err(SpinButtonError::InvalidProperty),
            V::Digits(value) => self.configure(None, self.climb_rate(), value),
            V::Numeric(value) => self.set_numeric(value),
            V::SnapToTicks(value) => self.set_snap_to_ticks(value),
            V::UpdatePolicy(value) => self.set_update_policy(value),
            V::Value(value) => self.set_value(value),
            V::Wrap(value) => self.set_wrap(value),
            V::Orientation(value) => self.set_orientation(value),
        }
    }

    fn notify(&self, property: SpinButtonProperty) {
        self.widget().notify_property(property.name());
    }

    fn emit_changed(&self, kind: SpinButtonChangeKind) {
        self.inner.changed.emit(&kind);
    }

    pub fn connect_property_notify(
        &self,
        callback: impl Fn(&SpinButtonPropertyNotification) + 'static,
    ) -> HandlerId {
        let weak = self.downgrade();
        self.widget()
            .connect_notify_details(&SPIN_PROPERTY_NAMES, move |event| {
                let (Some(owner), Some(property)) =
                    (weak.upgrade(), SpinButtonProperty::from_name(event.name))
                else {
                    return;
                };
                callback(&SpinButtonPropertyNotification {
                    property,
                    source: owner.snapshot(),
                });
            })
    }

    pub fn disconnect_property_notify(&self, handler: HandlerId) -> bool {
        self.widget().disconnect_notify(handler)
    }

    pub fn connect_input(
        &self,
        callback: impl Fn(&SpinButtonInputQuery) -> SpinButtonInput + 'static,
    ) -> HandlerId {
        self.inner
            .input_signal
            .connect(move |event| event.result.set(callback(&event.query)))
    }

    pub fn disconnect_input(&self, handler: HandlerId) -> bool {
        self.inner.input_signal.disconnect(handler)
    }

    pub fn connect_output(
        &self,
        callback: impl Fn(&SpinButtonOutputQuery) -> SpinButtonOutput + 'static,
    ) -> HandlerId {
        self.inner.output_signal.connect(move |event| {
            let result = callback(&event.query);
            let handled = !matches!(result, SpinButtonOutput::Unhandled);
            *event.result.borrow_mut() = result;
            handled
        })
    }

    pub fn disconnect_output(&self, handler: HandlerId) -> bool {
        self.inner.output_signal.disconnect(handler)
    }

    pub fn connect_change_value(
        &self,
        callback: impl Fn(&SpinButtonChangeValue) + 'static,
    ) -> HandlerId {
        self.inner.change_value_signal.connect(callback)
    }

    pub fn disconnect_change_value(&self, handler: HandlerId) -> bool {
        self.inner.change_value_signal.disconnect(handler)
    }

    pub fn change_value(&self, action: RangeAction) -> Result<(), SpinButtonError> {
        self.live()?;
        let event = SpinButtonChangeValue {
            action,
            source: self.snapshot(),
        };
        self.inner.change_value_signal.emit(&event);
        self.class().change_value(self, &event)
    }

    pub fn reset_key_repeat(&self) -> Result<(), SpinButtonError> {
        self.live()?;
        self.inner
            .timer_step
            .set(self.adjustment().snapshot().step_increment);
        self.inner.timer_calls.set(0);
        Ok(())
    }

    /// Commits pending text, applies the action, then every fifth repeated step grows the
    /// step by the climb rate until it reaches the page increment.
    pub fn change_value_default(&self, action: RangeAction) -> Result<(), SpinButtonError> {
        self.live()?;
        self.require_editable()?;
        self.update()?;
        self.live()?;
        self.require_editable()?;
        let step = self.inner.timer_step.get();
        let (direction, increment, accelerate) = match action {
            RangeAction::None | RangeAction::Jump => return Ok(()),
            RangeAction::StepBackward | RangeAction::StepDown | RangeAction::StepLeft => {
                (SpinType::UserDefined, -step, true)
            }
            RangeAction::StepForward | RangeAction::StepUp | RangeAction::StepRight => {
                (SpinType::UserDefined, step, true)
            }
            RangeAction::PageBackward | RangeAction::PageDown | RangeAction::PageLeft => {
                (SpinType::PageBackward, 0.0, false)
            }
            RangeAction::PageForward | RangeAction::PageUp | RangeAction::PageRight => {
                (SpinType::PageForward, 0.0, false)
            }
            RangeAction::Start => (SpinType::Home, 0.0, false),
            RangeAction::End => (SpinType::End, 0.0, false),
        };
        self.spin(direction, increment)?;
        let page = self.adjustment().snapshot().page_increment;
        if accelerate && self.climb_rate() > 0.0 && step < page {
            if self.inner.timer_calls.get() < SPIN_BUTTON_ACCELERATION_CALLS {
                self.inner.timer_calls.set(self.inner.timer_calls.get() + 1);
            } else {
                self.inner.timer_calls.set(0);
                self.inner.timer_step.set(finite(step + self.climb_rate())?);
            }
        }
        self.live()?;
        self.update()
    }

    fn live(&self) -> Result<(), SpinButtonError> {
        if self.widget().is_destroyed() {
            return Err(WidgetError::Destroyed.into());
        }
        Ok(())
    }

    fn require_editable(&self) -> Result<(), SpinButtonError> {
        if self.entry().editable().get_editable() {
            Ok(())
        } else {
            Err(EditableError::ReadOnly.into())
        }
    }

    fn attach_source(&self) {
        let adjustment = self.adjustment();
        let weak = self.downgrade();
        let changed = adjustment.connect_changed(move |snapshot| {
            if let Some(spin) = weak.upgrade() {
                spin.source_changed(snapshot);
            }
        });
        let weak = self.downgrade();
        let value = adjustment.connect_value_changed(move |_| {
            if let Some(spin) = weak.upgrade() {
                if spin.live().is_ok() {
                    let _ = spin.refresh_value();
                }
            }
        });
        self.inner.state.borrow_mut().source_handlers = Some((changed, value));
    }

    fn source_changed(&self, snapshot: &AdjustmentSnapshot) {
        if self.live().is_err() {
            return;
        }
        self.inner.timer_step.set(snapshot.step_increment);
        self.emit_changed(SpinButtonChangeKind::AdjustmentChanged);
        let _ = self.widget().queue_resize();
    }

    fn record_destruction(&self) {
        self.stop_spinning();
        self.inner.state.borrow_mut().disconnect_source();
        if let Some(handler) = self.inner.editable_handler.take() {
            self.entry().editable().disconnect_change(handler);
        }
        drop(self.inner.input.replace(None));
        drop(self.inner.output.replace(None));
        self.emit_changed(SpinButtonChangeKind::Destroyed);
    }

    /// Configures under the Widget notification freeze; after thaw the value/output refresh
    /// reads current state. None keeps the source; excess precision and nonfinite rates reject.
    pub fn configure(
        &self,
        adjustment: Option<Adjustment>,
        climb_rate: f64,
        digits: u32,
    ) -> Result<(), SpinButtonError> {
        self.live()?;
        validate_configuration(climb_rate, digits)?;
        let replacement =
            adjustment.filter(|adjustment| !adjustment.same_owner(&self.adjustment()));
        let freeze = self.widget().freeze_notify();
        let (old_digits, old_climb) = (self.digits(), self.climb_rate());
        let retired = {
            let mut state = self.inner.state.borrow_mut();
            state.climb_rate = climb_rate;
            state.digits = digits;
            replacement.map(|adjustment| {
                state.disconnect_source();
                std::mem::replace(&mut state.adjustment, adjustment)
            })
        };
        let replaced = retired.is_some();
        drop(retired);
        if replaced {
            self.attach_source();
            self.inner
                .timer_step
                .set(self.adjustment().snapshot().step_increment);
        }
        self.emit_changed(SpinButtonChangeKind::Configured);
        // Setter order; the shared freeze batch delivers climb, digits, adjustment.
        for (changed, property) in [
            (replaced, SpinButtonProperty::Adjustment),
            (old_digits != digits, SpinButtonProperty::Digits),
            (old_climb != climb_rate, SpinButtonProperty::ClimbRate),
        ] {
            if changed {
                self.notify(property);
            }
        }
        drop(freeze);
        if replaced {
            self.widget().queue_resize()?;
        }
        self.live()?;
        self.refresh_value()
    }

    /// Replace source; None installs a new all-zero Adjustment, matching GTK.
    /// Passing the same owner keeps its attachment while refreshing output.
    pub fn set_adjustment(&self, adjustment: Option<Adjustment>) -> Result<(), SpinButtonError> {
        let adjustment = match adjustment {
            Some(adjustment) => adjustment,
            None => zero_adjustment()?,
        };
        self.configure(Some(adjustment), self.climb_rate(), self.digits())
    }

    /// A real change refreshes output and value callbacks; equal digits are a no-op. Unlike the
    /// constructor and the property, gtk_spin_button_set_digits takes any count.
    pub fn set_digits(&self, digits: u32) -> Result<(), SpinButtonError> {
        self.live()?;
        if self.digits() == digits {
            return Ok(());
        }
        self.inner.state.borrow_mut().digits = digits;
        let refreshed = self.refresh_value();
        let _ = self.widget().queue_resize();
        // The source's digits notify comes after the value refresh.
        self.emit_changed(SpinButtonChangeKind::Policy);
        self.notify(SpinButtonProperty::Digits);
        refreshed
    }

    /// Configure signed increments through Adjustment, preserving its page size.
    pub fn set_increments(&self, step: f64, page: f64) -> Result<(), SpinButtonError> {
        self.live()?;
        let source = self.adjustment();
        let current = source.snapshot();
        source.configure(
            current.value,
            current.lower,
            current.upper,
            step,
            page,
            current.page_size,
        )?;
        Ok(())
    }

    /// Configure range and clamp value through the source's page-adjusted rules. Crossed bounds
    /// are kept, as GTK's CLAMP and gtk_adjustment_configure keep them.
    pub fn set_range(&self, minimum: f64, maximum: f64) -> Result<(), SpinButtonError> {
        self.live()?;
        if !minimum.is_finite() || !maximum.is_finite() {
            return Err(SpinButtonError::NonFinite);
        }
        let source = self.adjustment();
        let current = source.snapshot();
        // GLib's CLAMP tests the upper bound first.
        let value = if current.value > maximum {
            maximum
        } else if current.value < minimum {
            minimum
        } else {
            current.value
        };
        source.configure(
            value,
            minimum,
            maximum,
            current.step_increment,
            current.page_increment,
            current.page_size,
        )?;
        Ok(())
    }

    /// Source epsilon rule: appreciably different values go through Adjustment;
    /// close/equal values refresh text without emitting value-changed themselves.
    pub fn set_value(&self, value: f64) -> Result<(), SpinButtonError> {
        self.live()?;
        if !value.is_finite() {
            return Err(SpinButtonError::NonFinite);
        }
        if (value - self.value()).abs() > SPIN_BUTTON_EPSILON {
            self.adjustment().set_value(value)?;
            Ok(())
        } else {
            self.output_current()
        }
    }

    // Shared body of the update-policy and wrap setters.
    fn set_flag(
        &self,
        property: SpinButtonProperty,
        edit: impl FnOnce(&mut State) -> bool,
    ) -> Result<(), SpinButtonError> {
        self.live()?;
        if !edit(&mut self.inner.state.borrow_mut()) {
            return Ok(());
        }
        self.emit_changed(SpinButtonChangeKind::Policy);
        self.notify(property);
        Ok(())
    }

    pub fn set_update_policy(&self, policy: SpinButtonUpdatePolicy) -> Result<(), SpinButtonError> {
        self.set_flag(SpinButtonProperty::UpdatePolicy, |state| {
            std::mem::replace(&mut state.update_policy, policy) != policy
        })
    }

    /// Store endpoint wrapping policy, which also releases the panels at the bounds.
    pub fn set_wrap(&self, wrap: bool) -> Result<(), SpinButtonError> {
        self.set_flag(SpinButtonProperty::Wrap, |state| {
            std::mem::replace(&mut state.wrap, wrap) != wrap
        })?;
        // Wrapping changes whether a panel at a bound is insensitive.
        Ok(self.widget().queue_draw()?)
    }

    /// Numeric mode forces left-to-right direction, as GTK does.
    pub fn set_numeric(&self, numeric: bool) -> Result<(), SpinButtonError> {
        self.live()?;
        if std::mem::replace(&mut self.inner.state.borrow_mut().numeric, numeric) == numeric {
            return Ok(());
        }
        let direction = if numeric {
            let ltr = crate::widget_layout::WidgetLayoutDirection::LeftToRight;
            self.widget().set_direction(Some(ltr))
        } else {
            Ok(())
        };
        self.emit_changed(SpinButtonChangeKind::Policy);
        self.notify(SpinButtonProperty::Numeric);
        Ok(direction?)
    }

    pub fn numeric_locale(&self) -> SpinButtonNumericLocale {
        self.inner.numeric_locale.borrow().clone()
    }

    pub fn set_numeric_locale(
        &self,
        locale: SpinButtonNumericLocale,
    ) -> Result<(), SpinButtonError> {
        self.live()?;
        if locale.decimal_point.is_empty()
            || locale.decimal_point.chars().any(|character| {
                character.is_whitespace()
                    || character.is_ascii_alphanumeric()
                    || matches!(character, '\0' | '+' | '-')
            })
        {
            return Err(SpinButtonError::InvalidNumericLocale);
        }
        self.inner.numeric_locale.replace(locale);
        Ok(())
    }

    /// Enable snapping and update current text when editable, as GTK does.
    pub fn set_snap_to_ticks(&self, snap: bool) -> Result<(), SpinButtonError> {
        self.live()?;
        if std::mem::replace(&mut self.inner.state.borrow_mut().snap_to_ticks, snap) == snap {
            return Ok(());
        }
        let updated = if snap && self.entry().editable().get_editable() {
            self.update()
        } else {
            Ok(())
        };
        self.emit_changed(SpinButtonChangeKind::Policy);
        self.notify(SpinButtonProperty::SnapToTicks);
        updated
    }

    /// Replace the single typed input hook. This is not GTK's multi-handler integer
    /// accumulator protocol.
    pub fn set_input_hook(
        &self,
        hook: impl Fn(&SpinButtonInputQuery) -> SpinButtonInput + 'static,
    ) -> Result<(), SpinButtonError> {
        self.replace_input(Some(Rc::new(hook)))
    }

    pub fn clear_input_hook(&self) -> Result<(), SpinButtonError> {
        self.replace_input(None)
    }

    fn replace_input(&self, hook: Option<InputHook>) -> Result<(), SpinButtonError> {
        self.live()?;
        drop(self.inner.input.replace(hook));
        self.emit_changed(SpinButtonChangeKind::HooksChanged);
        Ok(())
    }

    /// Replace the single typed output hook; it returns owned text rather than mutating
    /// the spin entry during formatting.
    pub fn set_output_hook(
        &self,
        hook: impl Fn(&SpinButtonOutputQuery) -> SpinButtonOutput + 'static,
    ) -> Result<(), SpinButtonError> {
        self.replace_output(Some(Rc::new(hook)))
    }

    pub fn clear_output_hook(&self) -> Result<(), SpinButtonError> {
        self.replace_output(None)
    }

    fn replace_output(&self, hook: Option<OutputHook>) -> Result<(), SpinButtonError> {
        self.live()?;
        drop(self.inner.output.replace(hook));
        self.emit_changed(SpinButtonChangeKind::HooksChanged);
        Ok(())
    }

    // Output handlers, then the class, then the hook; unhandled output uses default formatting.
    fn output_current(&self) -> Result<(), SpinButtonError> {
        self.live()?;
        let snapshot = self.snapshot();
        let query = SpinButtonOutputQuery {
            snapshot: snapshot.clone(),
        };
        let event = SpinOutputEmission {
            query: query.clone(),
            result: RefCell::new(SpinButtonOutput::Unhandled),
        };
        self.inner.output_signal.emit_handled(&event);
        let mut result = event.result.into_inner();
        if result == SpinButtonOutput::Unhandled {
            result = self.class().output(self, &query);
        }
        if result == SpinButtonOutput::Unhandled {
            let hook = self.inner.output.borrow().clone();
            if let Some(hook) = hook {
                result = hook(&query);
            }
        }
        let text = match result {
            SpinButtonOutput::Unhandled => format_value(
                snapshot.adjustment.value,
                snapshot.digits,
                &self.numeric_locale(),
            ),
            SpinButtonOutput::Text(text) => text,
        };
        // gtk_spin_button_default_output replaces differing text with gtk_entry_set_text.
        if text != snapshot.editable.text {
            self.entry().set_text(&text)?;
        }
        Ok(())
    }

    fn refresh_value(&self) -> Result<(), SpinButtonError> {
        self.output_current()?;
        self.live()?;
        self.emit_changed(SpinButtonChangeKind::ValueChanged);
        let snapshot = self.snapshot();
        self.inner.value_changed.emit(&snapshot);
        self.class().value_changed(self, &snapshot);
        let queued = self.widget().queue_draw();
        self.notify(SpinButtonProperty::Value);
        Ok(queued?)
    }

    /// Parses pending text through handlers, class and hook, then applies Always/IfValid, bounds
    /// and optional snapping; empty text or a lone minus means zero; infinities clamp first.
    pub fn update(&self) -> Result<(), SpinButtonError> {
        self.live()?;
        let snapshot = self.snapshot();
        let event = SpinInputEmission {
            query: SpinButtonInputQuery {
                snapshot: snapshot.clone(),
            },
            result: Cell::new(SpinButtonInput::Unhandled),
        };
        self.inner.input_signal.emit(&event);
        let mut input = event.result.get();
        if let Some(value) = self.class().input(self, &event.query) {
            input = value;
        }
        if input == SpinButtonInput::Unhandled {
            let hook = self.inner.input.borrow().clone();
            if let Some(hook) = hook {
                input = hook(&event.query);
            }
        }
        let (mut value, valid) = match input {
            SpinButtonInput::Unhandled => {
                parse_input(&snapshot.editable.text, &self.numeric_locale())?
            }
            SpinButtonInput::Value(value) => (value, true),
            SpinButtonInput::Invalid(value) => (value, false),
        };
        self.widget().queue_draw()?;
        let numeric = snapshot.adjustment;
        if snapshot.update_policy == SpinButtonUpdatePolicy::IfValid
            && (!valid || value < numeric.lower || value > numeric.upper)
        {
            return self.refresh_value();
        }
        if snapshot.update_policy == SpinButtonUpdatePolicy::Always {
            // Update compares lower first; generic spin clamping compares upper
            // first. The distinction is observable with crossed raw bounds.
            value = if value < numeric.lower {
                numeric.lower
            } else if value > numeric.upper {
                numeric.upper
            } else {
                value
            };
        }
        if snapshot.snap_to_ticks {
            if numeric.step_increment == 0.0 {
                return Ok(());
            }
            let ticks = (value - numeric.lower) / numeric.step_increment;
            value = numeric.lower + nearest_higher_tie(ticks) * numeric.step_increment;
        }
        // Do not preclamp a finite snapped value: its raw epsilon comparison selects between an
        // Adjustment write and output refresh; overflow forces the write, NaN is output-only.
        if value.is_nan() {
            self.output_current()
        } else if value.is_infinite() {
            let target = finite(numeric.clamped_value(value))?;
            Ok(self.adjustment().set_value(target)?)
        } else {
            self.set_value(value)
        }
    }

    /// GTK spin arithmetic: overshoot first clamps to the endpoint and wrapping occurs only within
    /// epsilon of it. This application method can mutate a hidden or read-only spin button.
    pub fn spin(&self, mut direction: SpinType, mut increment: f64) -> Result<(), SpinButtonError> {
        self.live()?;
        if !increment.is_finite() {
            return Err(SpinButtonError::NonFinite);
        }
        let snapshot = self.snapshot();
        let numeric = snapshot.adjustment;
        if increment != 0.0
            && increment != numeric.step_increment
            && matches!(direction, SpinType::StepForward | SpinType::StepBackward)
        {
            if direction == SpinType::StepBackward && increment > 0.0 {
                increment = -increment;
            }
            direction = SpinType::UserDefined;
        }
        let increment = match direction {
            SpinType::StepForward => numeric.step_increment,
            SpinType::StepBackward => -numeric.step_increment,
            SpinType::PageForward => numeric.page_increment,
            SpinType::PageBackward => -numeric.page_increment,
            SpinType::Home => -(numeric.value - numeric.lower),
            SpinType::End => numeric.upper - numeric.value,
            SpinType::UserDefined => increment,
        };
        let unchanged = match direction {
            SpinType::Home => -increment <= SPIN_BUTTON_EPSILON,
            SpinType::End => increment <= SPIN_BUTTON_EPSILON,
            _ => increment == 0.0,
        };
        if unchanged {
            return Ok(());
        }
        let mut value = numeric.value + increment;
        let mut wrapped = false;
        if increment > 0.0 {
            if snapshot.wrap && (numeric.value - numeric.upper).abs() < SPIN_BUTTON_EPSILON {
                value = numeric.lower;
                wrapped = true;
            } else {
                value = value.min(numeric.upper);
            }
        } else if snapshot.wrap && (numeric.value - numeric.lower).abs() < SPIN_BUTTON_EPSILON {
            value = numeric.upper;
            wrapped = true;
        } else {
            value = value.max(numeric.lower);
        }
        value = finite(value)?;
        if (value - numeric.value).abs() > SPIN_BUTTON_EPSILON {
            self.adjustment().set_value(value)?;
        }
        if wrapped {
            self.live()?;
            let current = self.snapshot();
            self.inner.wrapped.emit(&current);
            self.class().wrapped(self, &current);
        }
        Ok(())
    }

    /// Selection replacement applies the source byte-level insertion checks to the remaining text,
    /// then commits through Entry; this is atomic, unlike GTK's delete/insert protocol.
    pub fn replace_selection(&self, text: &str) -> Result<(), SpinButtonError> {
        self.live()?;
        self.widget().ensure_interactive()?;
        self.require_editable()?;
        if self.numeric() {
            let editable = self.entry().editable().snapshot();
            let selection = editable.selection_bounds();
            let prefix: String = editable.text.chars().take(selection.start).collect();
            let suffix: String = editable.text.chars().skip(selection.end).collect();
            let remaining = format!("{prefix}{suffix}");
            if !valid_numeric_insert(
                &remaining,
                text,
                selection.start,
                self.digits(),
                &self.numeric_locale(),
            ) {
                return Err(SpinButtonError::NumericTextRejected);
            }
        }
        Ok(self.entry().replace_selection(text)?)
    }

    /// Enabled user spin commits pending text first, then applies the action using current
    /// policy; no error bell is sounded.
    pub fn user_spin(&self, direction: SpinType, increment: f64) -> Result<(), SpinButtonError> {
        self.live()?;
        self.widget().ensure_interactive()?;
        self.require_editable()?;
        self.update()?;
        self.live()?;
        self.widget().ensure_interactive()?;
        self.require_editable()?;
        self.spin(direction, increment)
    }

    /// Emits Entry activation once; the Spin class updates after normal handlers and before the
    /// inherited Entry default.
    pub fn activate(&self) -> Result<(), SpinButtonError> {
        self.live()?;
        Ok(self.entry().activate()?)
    }

    pub fn connect_changed(&self, callback: impl Fn(&SpinButtonChangeKind) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.inner.changed.disconnect(handler)
    }

    /// Source-style value refreshes, including configure/digits restoration.
    pub fn connect_value_changed(
        &self,
        callback: impl Fn(&SpinButtonSnapshot) + 'static,
    ) -> HandlerId {
        self.inner.value_changed.connect(callback)
    }

    pub fn connect_value_changed_after(
        &self,
        callback: impl Fn(&SpinButtonSnapshot) + 'static,
    ) -> HandlerId {
        self.inner.value_changed.connect_after(callback)
    }

    pub fn disconnect_value_changed(&self, handler: HandlerId) -> bool {
        self.inner.value_changed.disconnect(handler)
    }

    pub fn connect_wrapped(&self, callback: impl Fn(&SpinButtonSnapshot) + 'static) -> HandlerId {
        self.inner.wrapped.connect(callback)
    }

    pub fn disconnect_wrapped(&self, handler: HandlerId) -> bool {
        self.inner.wrapped.disconnect(handler)
    }
}

impl SpinButton {
    pub fn orientation(&self) -> BoxOrientation {
        self.inner.orientation.get()
    }

    /// gtk_spin_button_set_orientation: orientation classes, a default alignment swap (0 to 0.5
    /// when vertical, 0.5 to 0 when horizontal), panel reordering, notify and resize.
    pub fn set_orientation(&self, orientation: BoxOrientation) -> Result<(), SpinButtonError> {
        self.live()?;
        if self.inner.orientation.replace(orientation) == orientation {
            return Ok(());
        }
        self.synchronize_orientation_style();
        let entry = self.entry();
        let alignment = entry.alignment();
        match orientation {
            BoxOrientation::Vertical if alignment == 0.0 => entry.set_alignment(0.5)?,
            BoxOrientation::Horizontal if alignment == 0.5 => entry.set_alignment(0.0)?,
            _ => {}
        }
        self.notify(SpinButtonProperty::Orientation);
        Ok(self.widget().queue_resize()?)
    }

    /// gtk_spin_button_init swipe: a touch-only capture-phase swipe that claims sequences not
    /// starting on a panel and focuses; updates spin by minus the vertical velocity over 20.
    fn install_swipe(&self) -> Result<(), SpinButtonError> {
        use crate::gesture::EventSequenceState;
        let failed = |_| SpinButtonError::Gesture;
        let swipe = crate::gesture::GestureSwipe::new(&self.widget()).map_err(failed)?;
        swipe.set_touch_only(true);
        swipe
            .controller()
            .set_propagation_phase(crate::event_controller::PropagationPhase::Capture)
            .map_err(failed)?;
        let (weak, gesture) = (self.downgrade(), swipe.downgrade());
        swipe.connect_begin(move |_| {
            let (Some(spin), Some(gesture)) = (weak.upgrade(), gesture.upgrade()) else {
                return;
            };
            let current = gesture.get_current_sequence();
            let on_panel = gesture
                .get_last_event(current)
                .and_then(|event| spin.event_point(&event))
                .is_some_and(|(_, _, panel)| panel.is_some());
            if on_panel {
                let _ = gesture.set_state(EventSequenceState::Denied);
            }
            let _ = gesture.set_state(EventSequenceState::Claimed);
            let widget = spin.widget();
            spin.keep(widget.grab_focus().map(drop).map_err(Into::into));
        });
        let (weak, gesture) = (self.downgrade(), swipe.downgrade());
        swipe.connect_update(move |_| {
            let (Some(spin), Some(gesture)) = (weak.upgrade(), gesture.upgrade()) else {
                return;
            };
            if let Some(velocity) = gesture.get_velocity() {
                let increment = -velocity.y / SPIN_SWIPE_VELOCITY_DIVISOR;
                spin.keep(spin.spin(SpinType::UserDefined, increment));
            }
        });
        self.inner.panels.swipe.replace(Some(swipe.gesture()));
        Ok(())
    }

    fn synchronize_orientation_style(&self) {
        let orientation = self.orientation();
        let result = self
            .inner
            .orientation_style
            .synchronize(&self.widget(), orientation, || {
                self.orientation() == orientation
            });
        if result.is_err() {
            self.keep_class_error(SpinButtonError::PanelRender);
        }
    }

    /// Last panel or numeric-width failure from the widget class.
    pub fn take_class_error(&self) -> Option<SpinButtonError> {
        self.inner.panels.error.take()
    }

    fn keep_class_error(&self, error: SpinButtonError) {
        self.inner.panels.error.set(Some(error));
    }

    /// Border box of a panel from the last allocation, in allocation coordinates.
    pub fn panel_allocation(&self, panel: SpinButtonPanel) -> Option<GdkRectangle> {
        let outer = self.inner.panels.outer.get()[panel.index()]?;
        let style = self.panel_style(panel).ok()?;
        Some(style.margin.inner_rectangle(outer))
    }

    /// The panel being pressed, as GTK's click_child.
    pub fn pressed_panel(&self) -> Option<SpinButtonPanel> {
        self.inner.panels.click_child.get()
    }

    /// The panel under the pointer, as GTK's in_child.
    pub fn hovered_panel(&self) -> Option<SpinButtonPanel> {
        self.inner.panels.in_child.get()
    }

    /// gtk_spin_button_panel_at_limit: a nonwrapping panel whose effective direction (swapped
    /// for a negative step) is within epsilon of its bound.
    pub fn panel_at_limit(&self, panel: SpinButtonPanel) -> bool {
        if self.wrap() {
            return false;
        }
        let numeric = self.adjustment().snapshot();
        let effective = match (numeric.step_increment > 0.0, panel) {
            (true, panel) => panel,
            (false, SpinButtonPanel::Up) => SpinButtonPanel::Down,
            (false, SpinButtonPanel::Down) => SpinButtonPanel::Up,
        };
        match effective {
            SpinButtonPanel::Up => numeric.upper - numeric.value <= SPIN_BUTTON_EPSILON,
            SpinButtonPanel::Down => numeric.value - numeric.lower <= SPIN_BUTTON_EPSILON,
        }
    }

    /// gtk_spin_button_panel_get_state: widget flags minus hover/active, insensitive at a limit,
    /// read-only or insensitive; else active while pressed, prelight while hovered unpressed.
    pub fn panel_state(&self, panel: SpinButtonPanel) -> WidgetPathState {
        let hover = WidgetPathState::ACTIVE.bits()
            | WidgetPathState::PRELIGHT.bits()
            | WidgetPathState::DROP_ACTIVE.bits();
        let mut bits = self.widget().get_state_flags().bits() & !hover;
        let panels = &self.inner.panels;
        if bits & WidgetPathState::INSENSITIVE.bits() != 0
            || self.panel_at_limit(panel)
            || !self.entry().editable().get_editable()
        {
            bits |= WidgetPathState::INSENSITIVE.bits();
        } else if panels.click_child.get() == Some(panel) {
            bits |= WidgetPathState::ACTIVE.bits();
        } else if panels.in_child.get() == Some(panel) && panels.click_child.get().is_none() {
            bits |= WidgetPathState::PRELIGHT.bits();
        }
        WidgetPathState::from_bits(bits).unwrap_or(WidgetPathState::NORMAL)
    }

    fn panel_style(
        &self,
        panel: SpinButtonPanel,
    ) -> Result<crate::css::CssComputedStyle, SpinButtonError> {
        let context = self
            .entry()
            .editable_style_context()
            .map_err(|_| SpinButtonError::PanelRender)?;
        let capture = context
            .capture()
            .and_then(|capture| {
                capture.child(
                    SPIN_PANEL_NODE,
                    &[panel.style_class()],
                    self.panel_state(panel),
                )
            })
            .map_err(|_| SpinButtonError::PanelRender)?;
        Ok(capture.computed())
    }

    /// Icon helper request of a panel: the menu icon size, raised to the CSS minimum, plus
    /// margin, border and padding; returns width and height.
    fn panel_size(&self, panel: SpinButtonPanel) -> Result<[i64; 2], SpinButtonError> {
        let css = self.panel_style(panel)?;
        let (width, height) = crate::icon_set::IconSizes::new()
            .lookup(crate::icon_set::IconSize::MENU)
            .ok_or(SpinButtonError::PanelRender)?;
        let [left, top, right, bottom] = box_insets(&css);
        Ok([
            i64::from(width).max(i64::from(css.minimum_width)) + left + right,
            i64::from(height).max(i64::from(css.minimum_height)) + top + bottom,
        ])
    }

    fn widget_insets(&self) -> Result<[i64; 4], SpinButtonError> {
        let capture = self
            .entry()
            .editable_style_context()
            .and_then(|context| context.capture().map_err(|_| EntryError::Style))
            .map_err(|_| SpinButtonError::PanelRender)?;
        Ok(box_insets(&capture.computed()))
    }

    /// Box gadget allocation inside the content box: the text box expands, panels keep their
    /// requests and fill the cross axis. Returns the text box and the panel margin boxes.
    fn panel_layout(
        &self,
        content: GdkRectangle,
    ) -> Result<(GdkRectangle, [GdkRectangle; 2]), SpinButtonError> {
        let down = self.panel_size(SpinButtonPanel::Down)?;
        let up = self.panel_size(SpinButtonPanel::Up)?;
        let (x, y) = (i64::from(content.x), i64::from(content.y));
        let (width, height) = (i64::from(content.width), i64::from(content.height));
        let rect =
            |x: i64, y: i64, width: i64, height: i64| -> Result<GdkRectangle, SpinButtonError> {
                Ok(GdkRectangle {
                    x: spin_pixel(x)?,
                    y: spin_pixel(y)?,
                    width: spin_pixel(width.max(0))?,
                    height: spin_pixel(height.max(0))?,
                })
            };
        let rtl = self.widget().direction() == WidgetLayoutDirection::RightToLeft;
        match self.orientation() {
            BoxOrientation::Horizontal => {
                let panels = down[0] + up[0];
                let text_width = width - panels;
                let (text_x, down_x) = if rtl {
                    (x + panels, x)
                } else {
                    (x, x + text_width.max(0))
                };
                Ok((
                    rect(text_x, y, text_width, height)?,
                    [
                        rect(down_x, y, down[0], height)?,
                        rect(down_x + down[0], y, up[0], height)?,
                    ],
                ))
            }
            BoxOrientation::Vertical => {
                let text_height = height - up[1] - down[1];
                Ok((
                    rect(x, y + up[1], width, text_height)?,
                    [
                        rect(x, y + up[1] + text_height.max(0), width, down[1])?,
                        rect(x, y, width, up[1])?,
                    ],
                ))
            }
        }
    }

    /// gtk_spin_button_get_text_width: the widest of MIN_SPIN_BUTTON_WIDTH and the formatted
    /// lower and upper bounds (clamped to 1e7) shaped in the Entry font.
    pub fn numeric_text_width(&self) -> Result<u32, SpinButtonError> {
        let widget = self.widget();
        let services = widget
            .effective_text_render_services()?
            .ok_or(SpinButtonError::PanelRender)?;
        let map = widget
            .effective_font_map()?
            .ok_or(SpinButtonError::PanelRender)?;
        let context = self.entry().editable_style_context()?;
        let description = context
            .get_font_for_render(context.get_state())
            .map_err(render_failure)?
            .ok_or(SpinButtonError::PanelRender)?;
        let size = f64::from(description.size) / f64::from(crate::text_attributes::TEXT_FONT_SCALE);
        if !description.absolute_size || !size.is_finite() || size <= 0.0 {
            return Err(SpinButtonError::PanelRender);
        }
        let font = map.resolve(&description).map_err(render_failure)?.font();
        let origin = crate::vector_path::PathPoint::new(0.0, 0.0).map_err(render_failure)?;
        let (lower, upper) = self.range();
        let digits = self.digits();
        let locale = self.numeric_locale();
        let mut width = MIN_SPIN_BUTTON_WIDTH;
        for value in [upper, lower] {
            let clamped = value.clamp(-SPIN_TEXT_WIDTH_VALUE_LIMIT, SPIN_TEXT_WIDTH_VALUE_LIMIT);
            let text = format_value(clamped, digits, &locale);
            let mut options = crate::text_layout::ShapedTextLayoutOptions::new(
                origin,
                f64::from(crate::layout::MAX_PIXEL_COUNT),
                size,
                crate::text_run::TextShapeDirection::LeftToRight,
            );
            options.missing_glyphs = services.missing_glyphs;
            let layout = crate::text_layout::ShapedTextLayout::from_text(
                font.clone(),
                &text,
                options,
                &services.shaping,
            )
            .map_err(render_failure)?;
            let measured = layout
                .lines()
                .iter()
                .map(|line| line.width())
                .fold(0.0, f64::max)
                .ceil();
            if !measured.is_finite() || measured > f64::from(crate::layout::MAX_PIXEL_COUNT) {
                return Err(SpinButtonError::ArithmeticOverflow);
            }
            width = width.max(measured as u32);
        }
        Ok(width)
    }

    /// Box gadget request: panels add along the orientation and bound the request across it
    /// (with widget insets); baselines move below the up panel or center in a taller row.
    fn measure(
        &self,
        axis: WidgetLayoutAxis,
        entry: (WidgetAxisSize, WidgetBaselines),
    ) -> Result<(WidgetAxisSize, WidgetBaselines), SpinButtonError> {
        let (size, baselines) = entry;
        if size.minimum < 0 || size.natural < 0 {
            return Ok(entry);
        }
        let down = self.panel_size(SpinButtonPanel::Down)?;
        let up = self.panel_size(SpinButtonPanel::Up)?;
        let (index, along) = match (axis, self.orientation()) {
            (WidgetLayoutAxis::Horizontal, orientation) => {
                (0, orientation == BoxOrientation::Horizontal)
            }
            (WidgetLayoutAxis::Vertical, orientation) => {
                (1, orientation == BoxOrientation::Vertical)
            }
        };
        let (minimum, natural) = (i64::from(size.minimum), i64::from(size.natural));
        let (minimum, natural, shifts) = if along {
            let extent = down[index] + up[index];
            (minimum + extent, natural + extent, [up[1], up[1]])
        } else {
            let [left, top, right, bottom] = self.widget_insets()?;
            let insets = if index == 0 {
                left + right
            } else {
                top + bottom
            };
            let panels = down[index].max(up[index]) + insets;
            let (grown_minimum, grown_natural) = (minimum.max(panels), natural.max(panels));
            let half = i64::from(SPIN_CENTER_DIVISOR);
            (
                grown_minimum,
                grown_natural,
                [
                    (grown_minimum - minimum) / half,
                    (grown_natural - natural) / half,
                ],
            )
        };
        let moved = |baseline: i32, shift: i64| -> Result<i32, SpinButtonError> {
            if baseline < 0 {
                Ok(baseline)
            } else {
                spin_pixel(i64::from(baseline) + shift)
            }
        };
        Ok((
            WidgetAxisSize {
                minimum: spin_pixel(minimum)?,
                natural: spin_pixel(natural)?,
            },
            WidgetBaselines {
                minimum: moved(baselines.minimum, shifts[0])?,
                natural: moved(baselines.natural, shifts[1])?,
            },
        ))
    }

    /// Store panel boxes after the Entry allocation and move realized panel windows.
    fn allocate_panels(&self) -> Result<(), SpinButtonError> {
        let widget = self.widget();
        if !widget.is_visible() {
            return Ok(());
        }
        let content = self.entry().get_text_area_size_default()?;
        let (_, panels) = self.panel_layout(content)?;
        let allocation = widget.allocation();
        let mut outer = [None; 2];
        for panel in SpinButtonPanel::ALL {
            let mut rect = panels[panel.index()];
            rect.x = spin_pixel(i64::from(rect.x) + i64::from(allocation.x))?;
            rect.y = spin_pixel(i64::from(rect.y) + i64::from(allocation.y))?;
            outer[panel.index()] = Some(rect);
        }
        self.inner.panels.outer.set(outer);
        let windows = self.inner.panels.windows.borrow().clone();
        for (panel, window) in windows {
            let border = self.panel_border_box(panel)?;
            move_panel_window(&window, border).map_err(|_| SpinButtonError::PanelNative)?;
        }
        Ok(())
    }

    fn panel_border_box(&self, panel: SpinButtonPanel) -> Result<GdkRectangle, SpinButtonError> {
        Ok(self.panel_allocation(panel).unwrap_or(GdkRectangle {
            x: 0,
            y: 0,
            width: SPIN_PENDING_PANEL_EXTENT,
            height: SPIN_PENDING_PANEL_EXTENT,
        }))
    }

    /// gtk_spin_button_realize: one input-only child window per panel border box, registered
    /// with the widget, then the output signal refreshes the text.
    fn realize_panels(&self) -> Result<(), SpinButtonError> {
        if !self.inner.panels.windows.borrow().is_empty() {
            return Ok(());
        }
        let widget = self.widget();
        for panel in SpinButtonPanel::ALL {
            let border = self.panel_border_box(panel)?;
            let window =
                create_panel_window(&widget, border).map_err(|_| SpinButtonError::PanelNative)?;
            self.inner.panels.windows.borrow_mut().push((panel, window));
        }
        self.output_current()?;
        Ok(widget.queue_resize()?)
    }

    fn panel_windows(&self) -> Vec<GdkWindow> {
        let windows = self.inner.panels.windows.borrow();
        windows.iter().map(|(_, window)| window.clone()).collect()
    }

    /// The realized input-only window of one panel, as _gtk_spin_button_get_panels.
    pub(crate) fn panel_window(&self, panel: SpinButtonPanel) -> Option<GdkWindow> {
        let windows = self.inner.panels.windows.borrow();
        windows
            .iter()
            .find(|(kind, _)| *kind == panel)
            .map(|(_, window)| window.clone())
    }

    /// Parent-window event point and the receiving panel window; panel windows report local
    /// points, other windows parent-window points, windowless events allocation points.
    fn event_point(&self, event: &GdkEvent) -> Option<(i64, i64, Option<SpinButtonPanel>)> {
        let point = event.get_coords()?;
        if !point.x.is_finite() || !point.y.is_finite() {
            return None;
        }
        let (x, y) = (point.x.floor() as i64, point.y.floor() as i64);
        let allocation = self.widget().allocation();
        let Some(source) = event.get_native_window_owner() else {
            return Some((
                x + i64::from(allocation.x),
                y + i64::from(allocation.y),
                None,
            ));
        };
        let windows = self.inner.panels.windows.borrow().clone();
        for (panel, window) in windows {
            if window.shares_object_with(&source) {
                let border = self.panel_allocation(panel)?;
                return Some((
                    x + i64::from(border.x),
                    y + i64::from(border.y),
                    Some(panel),
                ));
            }
        }
        Some((x, y, None))
    }

    fn panel_at(&self, x: i64, y: i64) -> Option<SpinButtonPanel> {
        SpinButtonPanel::ALL.into_iter().find(|panel| {
            self.panel_allocation(*panel).is_some_and(|border| {
                let (left, top) = (i64::from(border.x), i64::from(border.y));
                (left..left + i64::from(border.width)).contains(&x)
                    && (top..top + i64::from(border.height)).contains(&y)
            })
        })
    }

    fn event_panel(&self, event: &GdkEvent) -> Option<SpinButtonPanel> {
        let (x, y, window) = self.event_point(event)?;
        window.or_else(|| self.panel_at(x, y))
    }

    fn redraw(&self) {
        if let Err(error) = self.widget().queue_draw() {
            self.keep_class_error(error.into());
        }
    }

    fn keep(&self, result: Result<(), SpinButtonError>) {
        if let Err(error) = result {
            self.keep_class_error(error);
        }
    }

    /// gtk_spin_button_button_press: a panel press focuses, commits the text and then steps
    /// (primary), pages (middle) or arms the release jump (others); None chains to Entry.
    fn panel_press(&self, event: &GdkEvent) -> Option<bool> {
        if self.inner.panels.button.get() != 0 {
            return Some(false);
        }
        let panel = self.event_panel(event)?;
        let widget = self.widget();
        if !widget.has_focus() {
            self.keep(widget.grab_focus().map(drop).map_err(Into::into));
        }
        let button = event.get_button().unwrap_or(0);
        self.inner.panels.button.set(button);
        if self.entry().editable().get_editable() {
            self.keep(self.update());
            let numeric = self.adjustment().snapshot();
            match button {
                SPIN_PRIMARY_BUTTON => self.start_spinning(panel, numeric.step_increment),
                SPIN_MIDDLE_BUTTON => self.start_spinning(panel, numeric.page_increment),
                _ => self.inner.panels.click_child.set(Some(panel)),
            }
        }
        self.redraw();
        Some(true)
    }

    fn start_spinning(&self, panel: SpinButtonPanel, step: f64) {
        let panels = &self.inner.panels;
        panels.click_child.set(Some(panel));
        if panels.timer.borrow().is_none() {
            self.inner.timer_step.set(step);
            panels.need_timer.set(true);
            self.arm_timer(SPIN_TIMEOUT_INITIAL_MS);
        }
        self.keep(self.spin(SpinType::UserDefined, panel.sign() * step));
        self.redraw();
    }

    fn arm_timer(&self, milliseconds: u64) {
        let service: Option<WeakRuntimeTimingService> = self
            .widget()
            .timer_event_runtime()
            .ok()
            .flatten()
            .and_then(|runtime| runtime.timing_service());
        let Some(timing) = service.and_then(|service| service.upgrade()) else {
            return;
        };
        let weak = self.downgrade();
        let timer = timing.timeout_full(
            crate::context::DEFAULT_TIMEOUT_PRIORITY,
            milliseconds,
            move || {
                if let Some(spin) = weak.upgrade() {
                    spin.timer_fired();
                }
            },
        );
        self.inner.panels.timer.replace(timer.ok());
    }

    /// gtk_spin_button_timer: repeat the held panel's step; the first firing switches to the
    /// repeat interval, later ones apply the climb-rate acceleration.
    fn timer_fired(&self) {
        let fired = self.inner.panels.timer.take();
        drop(fired);
        let Some(panel) = self.inner.panels.click_child.get() else {
            return;
        };
        let step = self.inner.timer_step.get();
        self.keep(self.spin(SpinType::UserDefined, panel.sign() * step));
        if self.inner.panels.click_child.get().is_none() {
            return;
        }
        if !self.inner.panels.need_timer.replace(false) {
            let page = self.adjustment().snapshot().page_increment;
            if self.climb_rate() > 0.0 && step < page {
                let calls = self.inner.timer_calls.get();
                if calls < SPIN_BUTTON_ACCELERATION_CALLS {
                    self.inner.timer_calls.set(calls + 1);
                } else {
                    self.inner.timer_calls.set(0);
                    self.inner.timer_step.set(step + self.climb_rate());
                }
            }
        }
        if self.inner.panels.timer.borrow().is_none() {
            self.arm_timer(SPIN_TIMEOUT_REPEAT_MS);
        }
    }

    /// gtk_spin_button_stop_spinning; true when a repeat timer was running.
    fn stop_spinning(&self) -> bool {
        let panels = &self.inner.panels;
        let retired = panels.timer.take();
        let did_spin = retired.is_some();
        drop(retired);
        panels.need_timer.set(false);
        panels.button.set(0);
        self.inner
            .timer_step
            .set(self.adjustment().snapshot().step_increment);
        self.inner.timer_calls.set(0);
        panels.click_child.set(None);
        did_spin
    }

    /// gtk_spin_button_button_release: the pressing button stops spinning; a secondary
    /// release on the pressed panel jumps to its bound. None chains to Entry.
    fn panel_release(&self, event: &GdkEvent) -> Option<bool> {
        let button = event.get_button()?;
        if button == 0 || button != self.inner.panels.button.get() {
            return None;
        }
        let click_child = self.inner.panels.click_child.get();
        self.stop_spinning();
        if button == SPIN_SECONDARY_BUTTON && click_child.is_some() {
            if self.event_panel(event) == click_child {
                let numeric = self.adjustment().snapshot();
                let (diff, sign) = match click_child {
                    Some(SpinButtonPanel::Down) => (numeric.value - numeric.lower, -1.0),
                    _ => (numeric.upper - numeric.value, 1.0),
                };
                if diff > SPIN_BUTTON_EPSILON {
                    self.keep(self.spin(SpinType::UserDefined, sign * diff));
                }
            }
        }
        self.redraw();
        Some(true)
    }

    /// gtk_spin_button_motion_notify: swallowed while a button is held, tracked over a panel,
    /// consumed by a recognized swipe; elsewhere hover clears and Entry handles it.
    fn panel_motion(&self, event: &GdkEvent) -> Option<bool> {
        if self.inner.panels.button.get() != 0 {
            return Some(false);
        }
        match self.event_panel(event) {
            Some(panel) => {
                self.inner.panels.in_child.set(Some(panel));
                self.redraw();
                Some(false)
            }
            None => {
                if self.inner.panels.in_child.take().is_some() {
                    self.redraw();
                }
                let swiping = self
                    .inner
                    .panels
                    .swipe
                    .borrow()
                    .as_ref()
                    .map(|swipe| swipe.is_recognized());
                swiping.filter(|recognized| *recognized)
            }
        }
    }

    fn panel_crossing(&self, event: &GdkEvent, entered: bool) {
        let panel = if entered {
            self.event_panel(event)
        } else {
            None
        };
        if self.inner.panels.in_child.replace(panel) != panel {
            self.redraw();
        }
    }

    /// gtk_spin_button_scroll: vertical wheel steps grab focus and spin by the step.
    fn panel_scroll(&self, event: &GdkEvent) -> Option<bool> {
        let sign = match event.get_scroll_direction()? {
            GdkScrollDirection::Up => 1.0,
            GdkScrollDirection::Down => -1.0,
            _ => return None,
        };
        let widget = self.widget();
        if !widget.has_focus() {
            self.keep(widget.grab_focus().map(drop).map_err(Into::into));
        }
        let step = self.adjustment().snapshot().step_increment;
        self.keep(self.spin(SpinType::UserDefined, sign * step));
        Some(true)
    }

    /// The matching class binding and whether GtkEntry binds the same key (Control+Home/End).
    fn key_binding(&self, event: &GdkEvent) -> Option<(RangeAction, bool)> {
        let keyval = event.get_keyval()?;
        let modifiers = event.get_state().unwrap_or(0) & SPIN_BINDING_MODIFIERS;
        SPIN_KEY_BINDINGS
            .iter()
            .find(|(name, required, _)| {
                crate::keysym::keyval_from_name(name) == keyval && *required == modifiers
            })
            .map(|(name, _, action)| (*action, matches!(*name, "Home" | "End")))
    }

    /// Run a bound change-value; a read-only refusal is GTK's error bell and is not kept.
    fn activate_binding(&self, action: RangeAction) {
        match self.change_value(action) {
            Ok(()) | Err(SpinButtonError::Entry(EntryError::Editable(EditableError::ReadOnly))) => {
            }
            Err(error) => self.keep_class_error(error),
        }
    }

    /// Draw each allocated panel: its CSS gadget box, then the symbolic icon colored and
    /// effected for the panel state, centered in the content box.
    fn paint_panels(&self, draw: &WidgetDraw) -> Result<(), SpinButtonError> {
        let outer = self.inner.panels.outer.get();
        for panel in SpinButtonPanel::ALL {
            let Some(outer) = outer[panel.index()] else {
                continue;
            };
            let css = self.panel_style(panel)?;
            paint_css_gadget_box(&draw.context, outer, &css)?;
            let border_box = css.margin.inner_rectangle(outer);
            let content = inset(
                inset(border_box, uniform_padding(css.border_width)),
                css.padding,
            );
            let (Some(area), Some(content)) = (pixel_rect(border_box), pixel_rect(content)) else {
                continue;
            };
            let mut context = draw.context.clone();
            context.clip = match context.clip.intersection(area) {
                Some(clip) => clip,
                None => continue,
            };
            let Some(pixels) = self.panel_icon(panel, &css) else {
                continue;
            };
            context
                .paint_image(&crate::image::ImageSnapshot::from_pixels(pixels), content)
                .map_err(render_failure)?;
        }
        Ok(())
    }

    /// Theme lookup of the panel icon through the Entry icon provider or the containing
    /// window's icon theme, recolored with the panel color; no provider draws no icon.
    fn panel_icon(
        &self,
        panel: SpinButtonPanel,
        css: &crate::css::CssComputedStyle,
    ) -> Option<std::sync::Arc<crate::image::ImagePixels>> {
        if let Some(icon) = &self.inner.panels.icons.borrow()[panel.index()] {
            if icon.color == css.color && icon.effect == css.icon_effect {
                return Some(icon.pixels.clone());
            }
        }
        let provider = self.entry().icon_provider().or_else(|| {
            let window = self.widget().containing_window().ok().flatten()?;
            let theme: Rc<dyn crate::image::ImageIconProvider> =
                Rc::new(window.environment().icon_theme());
            Some(theme)
        })?;
        let (width, height) =
            crate::icon_set::IconSizes::new().lookup(crate::icon_set::IconSize::MENU)?;
        let request = crate::image::ImageIconRequest {
            icon: crate::image::ImageIcon::Name(std::sync::Arc::from(panel.icon_name())),
            semantic_size: crate::icon_set::IconSize::MENU,
            width: u32::try_from(width).ok()?,
            height: u32::try_from(height).ok()?,
            use_fallback: true,
            force_size: false,
            symbolic: Some(crate::icon_theme::IconSymbolicColors {
                foreground: css.color,
                success: None,
                warning: None,
                error: None,
            }),
        };
        let pixels = match provider.load(&request) {
            Ok(Some(pixels)) => pixels,
            Ok(None) => return None,
            Err(_) => {
                self.keep_class_error(SpinButtonError::PanelRender);
                return None;
            }
        };
        let pixels = match crate::icon_set::apply_icon_effect(pixels, css.icon_effect) {
            Ok(pixels) => pixels,
            Err(_) => {
                self.keep_class_error(SpinButtonError::PanelRender);
                return None;
            }
        };
        self.inner.panels.icons.borrow_mut()[panel.index()] = Some(SpinPanelIcon {
            color: css.color,
            effect: css.icon_effect,
            pixels: pixels.clone(),
        });
        Some(pixels)
    }
}

/// GtkSpinButton class chained to the Entry class: panel gadgets join measurement, allocation,
/// drawing, realization and pointer/key/scroll input; every other slot forwards to Entry.
struct SpinWidgetClass {
    parent: Rc<dyn WidgetClass>,
    spin: Rc<std::cell::OnceCell<WeakSpinButton>>,
}

impl SpinWidgetClass {
    fn spin(&self) -> Option<SpinButton> {
        self.spin.get().and_then(WeakSpinButton::upgrade)
    }

    fn measured(
        &self,
        axis: WidgetLayoutAxis,
        entry: (WidgetAxisSize, WidgetBaselines),
    ) -> (WidgetAxisSize, WidgetBaselines) {
        let Some(spin) = self.spin() else {
            return entry;
        };
        spin.measure(axis, entry).unwrap_or_else(|error| {
            spin.keep_class_error(error);
            entry
        })
    }

    fn width(&self, entry: WidgetAxisSize) -> WidgetAxisSize {
        self.measured(WidgetLayoutAxis::Horizontal, (entry, NO_SPIN_BASELINES))
            .0
    }

    /// Entry width available beside horizontal panels when a full width is offered.
    fn entry_width(&self, width: i32) -> i32 {
        let Some(spin) = self.spin() else {
            return width;
        };
        if width < 0 || spin.orientation() == BoxOrientation::Vertical {
            return width;
        }
        let panels = SpinButtonPanel::ALL
            .into_iter()
            .map(|panel| spin.panel_size(panel).map(|size| size[0]))
            .sum::<Result<i64, _>>()
            .unwrap_or(0);
        i32::try_from((i64::from(width) - panels).max(0)).unwrap_or(width)
    }
}

const NO_SPIN_BASELINES: WidgetBaselines = WidgetBaselines {
    minimum: crate::widget_layout::NO_WIDGET_BASELINE,
    natural: crate::widget_layout::NO_WIDGET_BASELINE,
};

impl WidgetClass for SpinWidgetClass {
    fn realize(&self, widget: &WidgetState) -> Result<(), WidgetNativeError> {
        let _ = widget.set_events(widget.get_events().union(GdkEventMask::KEY_RELEASE));
        self.parent.realize(widget)?;
        if let Some(spin) = self.spin() {
            if let Err(error) = spin.realize_panels() {
                spin.keep_class_error(error);
            }
        }
        Ok(())
    }

    fn map<'a>(&'a self, widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let first = self.parent.map(widget).await?;
            if let Some(spin) = self.spin() {
                for window in spin.panel_windows() {
                    window.show().await?;
                }
            }
            Ok(first)
        })
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let mut first = None;
            if let Some(spin) = self.spin() {
                spin.stop_spinning();
                for window in spin.panel_windows() {
                    first = first.or(Some(window.hide().await?));
                }
            }
            Ok(first.or(self.parent.unmap(widget).await?))
        })
    }

    fn unrealize<'a>(&'a self, widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let mut first = None;
            if let Some(spin) = self.spin() {
                let retired = std::mem::take(&mut *spin.inner.panels.windows.borrow_mut());
                spin.inner.panels.in_child.set(None);
                for (_, window) in retired {
                    if widget.owns_registered_window(&window) {
                        widget.unregister_window(&window)?;
                    }
                    first = first.or(window.destroy().await?);
                }
            }
            Ok(first.or(self.parent.unrealize(widget).await?))
        })
    }

    fn get_preferred_width(&self, widget: &WidgetState) -> WidgetAxisSize {
        self.width(self.parent.get_preferred_width(widget))
    }

    fn get_preferred_height(&self, widget: &WidgetState) -> WidgetAxisSize {
        self.get_preferred_height_and_baseline_for_width(widget, -1)
            .0
    }

    fn get_preferred_width_for_height(&self, widget: &WidgetState, height: i32) -> WidgetAxisSize {
        self.width(self.parent.get_preferred_width_for_height(widget, height))
    }

    fn get_preferred_height_for_width(&self, widget: &WidgetState, width: i32) -> WidgetAxisSize {
        self.get_preferred_height_and_baseline_for_width(widget, width)
            .0
    }

    fn get_preferred_height_and_baseline_for_width(
        &self,
        widget: &WidgetState,
        width: i32,
    ) -> (WidgetAxisSize, WidgetBaselines) {
        let entry = self
            .parent
            .get_preferred_height_and_baseline_for_width(widget, self.entry_width(width));
        self.measured(WidgetLayoutAxis::Vertical, entry)
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: GdkRectangle,
        baseline: i32,
    ) -> Result<(), WidgetClassError> {
        let Some(spin) = self.spin() else {
            return self.parent.size_allocate(widget, allocation, baseline);
        };
        // A vertical stack places the text below the up panel.
        let baseline = match spin.orientation() {
            BoxOrientation::Vertical if baseline >= 0 => spin
                .panel_size(SpinButtonPanel::Up)
                .ok()
                .and_then(|size| i32::try_from(i64::from(baseline) - size[1]).ok())
                .unwrap_or(baseline),
            _ => baseline,
        };
        self.parent.size_allocate(widget, allocation, baseline)?;
        if let Err(error) = spin.allocate_panels() {
            spin.keep_class_error(error);
        }
        Ok(())
    }

    fn draw_checked(&self, draw: &WidgetDraw) -> Result<bool, WidgetClassError> {
        let handled = self.parent.draw_checked(draw)?;
        if let Some(spin) = self.spin() {
            if let Err(error) = spin.paint_panels(draw) {
                spin.keep_class_error(error);
            }
        }
        Ok(handled)
    }

    fn style_updated(&self, widget: &WidgetState) {
        if let Some(spin) = self.spin() {
            *spin.inner.panels.icons.borrow_mut() = [None, None];
        }
        self.parent.style_updated(widget)
    }

    fn button_press_event(&self, event: &WidgetEvent) -> bool {
        match self.spin().and_then(|spin| spin.panel_press(&event.event)) {
            Some(handled) => handled,
            None => self.parent.button_press_event(event),
        }
    }

    fn button_release_event(&self, event: &WidgetEvent) -> bool {
        match self
            .spin()
            .and_then(|spin| spin.panel_release(&event.event))
        {
            Some(handled) => handled,
            None => self.parent.button_release_event(event),
        }
    }

    fn motion_notify_event(&self, event: &WidgetEvent) -> bool {
        match self.spin().and_then(|spin| spin.panel_motion(&event.event)) {
            Some(handled) => handled,
            None => self.parent.motion_notify_event(event),
        }
    }

    fn enter_notify_event(&self, event: &WidgetEvent) -> bool {
        if let Some(spin) = self.spin() {
            spin.panel_crossing(&event.event, true);
        }
        self.parent.enter_notify_event(event)
    }

    fn leave_notify_event(&self, event: &WidgetEvent) -> bool {
        if let Some(spin) = self.spin() {
            spin.panel_crossing(&event.event, false);
        }
        self.parent.leave_notify_event(event)
    }

    fn scroll_event(&self, event: &WidgetEvent) -> bool {
        match self.spin().and_then(|spin| spin.panel_scroll(&event.event)) {
            Some(handled) => handled,
            None => self.parent.scroll_event(event),
        }
    }

    /// Class bindings run after the Entry key path (completion, input method, Entry bindings)
    /// declines the key, except Control+Home/End, where the subclass binding wins.
    fn key_press_event(&self, event: &WidgetEvent) -> bool {
        let Some(spin) = self.spin() else {
            return self.parent.key_press_event(event);
        };
        let Some((action, overrides_entry)) = spin.key_binding(&event.event) else {
            return self.parent.key_press_event(event);
        };
        if !overrides_entry && self.parent.key_press_event(event) {
            return true;
        }
        if event.widget.is_destroyed() {
            return false;
        }
        spin.activate_binding(action);
        true
    }

    /// gtk_spin_button_key_release: the end of a key repeat run resets the acceleration.
    fn key_release_event(&self, event: &WidgetEvent) -> bool {
        match self.spin() {
            Some(spin) => {
                let _ = spin.reset_key_repeat();
                true
            }
            None => self.parent.key_release_event(event),
        }
    }

    fn focus_out_event(&self, event: &WidgetEvent) -> bool {
        if let Some(spin) = self.spin() {
            if spin.entry().editable().get_editable() {
                spin.keep(spin.update());
            }
        }
        self.parent.focus_out_event(event)
    }

    fn grab_notify(&self, widget: &WidgetState, was_shadowed: bool) {
        self.parent.grab_notify(widget, was_shadowed);
        if let (false, Some(spin)) = (was_shadowed, self.spin()) {
            if spin.stop_spinning() {
                spin.redraw();
            }
        }
    }

    fn state_flags_changed(&self, change: &WidgetStateFlagsChange) {
        self.parent.state_flags_changed(change);
        if let (false, Some(spin)) = (change.widget.is_sensitive(), self.spin()) {
            spin.stop_spinning();
            spin.redraw();
        }
    }

    fn parent_set(&self, event: &WidgetParentEvent) {
        self.parent.parent_set(event)
    }

    fn hierarchy_changed(&self, event: &WidgetParentEvent) {
        self.parent.hierarchy_changed(event)
    }

    fn screen_changed(&self, event: &WidgetParentEvent) {
        self.parent.screen_changed(event)
    }

    fn composited_changed(&self, widget: &WidgetState) -> Result<(), WidgetNativeError> {
        self.parent.composited_changed(widget)
    }

    fn get_accessible(
        &self,
        widget: &WidgetState,
    ) -> Result<crate::accessibility::Accessible, WidgetAccessibleError> {
        self.parent.get_accessible(widget)
    }

    fn drag_begin(&self, event: &WidgetDragSourceEvent) {
        self.parent.drag_begin(event)
    }

    fn drag_end(&self, event: &WidgetDragSourceEvent) {
        self.parent.drag_end(event)
    }

    fn drag_data_delete(&self, event: &WidgetDragSourceEvent) {
        self.parent.drag_data_delete(event)
    }

    fn drag_data_get(&self, request: &WidgetDragDataRequest) {
        self.parent.drag_data_get(request)
    }

    fn drag_motion(&self, event: &WidgetDragDestinationEvent) -> bool {
        self.parent.drag_motion(event)
    }

    fn drag_drop(&self, event: &WidgetDragDestinationEvent) -> bool {
        self.parent.drag_drop(event)
    }

    fn drag_failed(&self, event: &WidgetDragFailure) -> bool {
        self.parent.drag_failed(event)
    }

    fn drag_leave(&self, event: &WidgetDragLeave) {
        self.parent.drag_leave(event)
    }

    fn drag_data_received(&self, event: &WidgetDragDataReceived) {
        self.parent.drag_data_received(event)
    }

    fn selection_get(&self, request: &WidgetSelectionGet) {
        self.parent.selection_get(request)
    }

    fn selection_received(&self, event: &WidgetSelectionReceived) {
        self.parent.selection_received(event)
    }

    fn style_set(&self, widget: &WidgetState, previous: Option<&crate::legacy_style::LegacyStyle>) {
        self.parent.style_set(widget, previous)
    }

    fn compute_expand(
        &self,
        widget: &WidgetState,
        horizontal: &mut bool,
        vertical: &mut bool,
    ) -> Result<(), WidgetClassError> {
        self.parent.compute_expand(widget, horizontal, vertical)
    }

    fn focus(&self, request: &WidgetFocusRequest) -> Result<bool, WidgetError> {
        self.parent.focus(request)
    }

    fn move_focus(&self, request: &WidgetFocusRequest) -> Result<(), WidgetError> {
        self.parent.move_focus(request)
    }

    fn keynav_failed(&self, request: &WidgetFocusRequest) -> Result<bool, WidgetError> {
        self.parent.keynav_failed(request)
    }

    fn popup_menu(&self, widget: &WidgetState) -> Result<bool, WidgetError> {
        self.parent.popup_menu(widget)
    }

    fn can_activate_accel(&self, request: &WidgetAccelRequest) -> Result<bool, WidgetError> {
        self.parent.can_activate_accel(request)
    }

    fn draw(&self, draw: &WidgetDraw) -> bool {
        self.parent.draw(draw)
    }

    fn state_changed(&self, widget: &WidgetState, previous: WidgetLegacyState) {
        self.parent.state_changed(widget, previous)
    }

    fn mnemonic_activate(
        &self,
        widget: &WidgetState,
        group_cycling: bool,
    ) -> Result<bool, WidgetError> {
        self.parent.mnemonic_activate(widget, group_cycling)
    }

    fn show_help(&self, request: &WidgetHelpRequest) -> Result<bool, WidgetTooltipError> {
        self.parent.show_help(request)
    }

    fn query_tooltip(&self, query: &WidgetTooltipQuery) -> Result<bool, WidgetTooltipError> {
        self.parent.query_tooltip(query)
    }

    fn child_notify(&self, notification: &WidgetChildNotification) {
        self.parent.child_notify(notification)
    }

    fn dispatch_child_properties_changed(
        &self,
        widget: &WidgetState,
        properties: &[Rc<str>],
    ) -> Result<(), WidgetError> {
        self.parent
            .dispatch_child_properties_changed(widget, properties)
    }

    fn show(&self, widget: &WidgetState) -> Result<(), WidgetError> {
        self.parent.show(widget)
    }

    fn show_all(&self, widget: &WidgetState) -> Result<bool, WidgetError> {
        self.parent.show_all(widget)
    }

    fn hide(&self, widget: &WidgetState) -> Result<(), WidgetError> {
        self.parent.hide(widget)
    }

    fn destroy(&self, widget: &WidgetState) {
        self.parent.destroy(widget)
    }

    /// GObject dispose disconnects every handler, so the spin signals die with the widget.
    fn retire_signal_handlers(&self, widget: &WidgetState) {
        if let Some(spin) = self.spin() {
            let inner = &spin.inner;
            inner.value_changed.disconnect_all();
            inner.wrapped.disconnect_all();
            inner.input_signal.disconnect_all();
            inner.output_signal.disconnect_all();
            inner.change_value_signal.disconnect_all();
        }
        self.parent.retire_signal_handlers(widget)
    }

    fn grab_focus(&self, widget: &WidgetState) -> Result<bool, WidgetError> {
        self.parent.grab_focus(widget)
    }

    fn direction_changed(
        &self,
        widget: &WidgetState,
        previous: crate::widget_layout::WidgetLayoutDirection,
    ) {
        self.parent.direction_changed(widget, previous)
    }

    fn event(&self, event: &WidgetEvent) -> bool {
        self.parent.event(event)
    }

    fn touch_event(&self, event: &WidgetEvent) -> bool {
        self.parent.touch_event(event)
    }

    fn delete_event(&self, event: &WidgetEvent) -> bool {
        self.parent.delete_event(event)
    }

    fn destroy_event(&self, event: &WidgetEvent) -> bool {
        self.parent.destroy_event(event)
    }

    fn focus_in_event(&self, event: &WidgetEvent) -> bool {
        self.parent.focus_in_event(event)
    }

    fn configure_event(&self, event: &WidgetEvent) -> bool {
        self.parent.configure_event(event)
    }

    fn map_event(&self, event: &WidgetEvent) -> bool {
        self.parent.map_event(event)
    }

    fn unmap_event(&self, event: &WidgetEvent) -> bool {
        self.parent.unmap_event(event)
    }

    fn window_state_event(&self, event: &WidgetEvent) -> bool {
        self.parent.window_state_event(event)
    }

    fn property_notify_event(&self, event: &WidgetEvent) -> bool {
        self.parent.property_notify_event(event)
    }

    fn selection_clear_event(&self, event: &WidgetEvent) -> bool {
        self.parent.selection_clear_event(event)
    }

    fn selection_request_event(&self, event: &WidgetEvent) -> bool {
        self.parent.selection_request_event(event)
    }

    fn selection_notify_event(&self, event: &WidgetEvent) -> bool {
        self.parent.selection_notify_event(event)
    }

    fn proximity_in_event(&self, event: &WidgetEvent) -> bool {
        self.parent.proximity_in_event(event)
    }

    fn proximity_out_event(&self, event: &WidgetEvent) -> bool {
        self.parent.proximity_out_event(event)
    }

    fn visibility_notify_event(&self, event: &WidgetEvent) -> bool {
        self.parent.visibility_notify_event(event)
    }

    fn grab_broken_event(&self, event: &WidgetEvent) -> bool {
        self.parent.grab_broken_event(event)
    }

    fn damage_event(&self, event: &WidgetEvent) -> bool {
        self.parent.damage_event(event)
    }

    fn get_request_mode(&self, widget: &WidgetState) -> crate::widget_layout::WidgetRequestMode {
        self.parent.get_request_mode(widget)
    }

    fn has_baseline_support(&self, widget: &WidgetState) -> bool {
        self.parent.has_baseline_support(widget)
    }

    fn adjust_size_request(
        &self,
        widget: &WidgetState,
        axis: WidgetLayoutAxis,
        request: crate::widget_layout::WidgetAxisSize,
    ) -> Result<crate::widget_layout::WidgetAxisSize, WidgetLayoutError> {
        self.parent.adjust_size_request(widget, axis, request)
    }

    fn adjust_size_allocation(
        &self,
        widget: &WidgetState,
        axis: WidgetLayoutAxis,
        allocation: crate::widget_layout::WidgetAxisAllocation,
    ) -> Result<crate::widget_layout::WidgetAxisAllocation, WidgetLayoutError> {
        self.parent.adjust_size_allocation(widget, axis, allocation)
    }

    fn adjust_baseline_request(
        &self,
        widget: &WidgetState,
        baselines: crate::widget_layout::WidgetBaselines,
    ) -> Result<crate::widget_layout::WidgetBaselines, WidgetLayoutError> {
        self.parent.adjust_baseline_request(widget, baselines)
    }

    fn adjust_baseline_allocation(
        &self,
        widget: &WidgetState,
        baseline: i32,
    ) -> Result<i32, WidgetLayoutError> {
        self.parent.adjust_baseline_allocation(widget, baseline)
    }
}

/// Plain CSS gadget box inside the margin box outer: background color and linear gradient,
/// then each border side with its rounded width and color; radii and shadows are not drawn.
pub(crate) fn paint_css_gadget_box(
    context: &crate::widget::WidgetDrawContext,
    outer: GdkRectangle,
    css: &crate::css::CssComputedStyle,
) -> Result<(), SpinButtonError> {
    use crate::vector_render::{VectorClipRect, VectorClippedPaintFill, VectorPaint};
    let Some(area) = pixel_rect(css.margin.inner_rectangle(outer)) else {
        return Ok(());
    };
    let Some(clip) = context.clip.intersection(area) else {
        return Ok(());
    };
    let clip = VectorClipRect::from_rect(clip).map_err(render_failure)?;
    let flatten = crate::vector_path::FlattenOptions::default();
    let mut paints = css
        .background_fills(area, Some(clip))
        .map_err(render_failure)?;
    let mut add = |rect: PixelRect, paint: VectorPaint| -> Result<(), SpinButtonError> {
        let fill = crate::widget_paint::rectangle_fill(rect, css.background, flatten)
            .map_err(render_failure)?;
        let mut fill = crate::vector_render::VectorPaintFill::from(fill);
        fill.paint = paint;
        paints.push(VectorClippedPaintFill {
            fill,
            clip: Some(clip),
        });
        Ok(())
    };
    let side = |width: f64, limit: u32| -> u32 {
        if width.is_finite() && width > 0.0 {
            (width.round().min(f64::from(limit))) as u32
        } else {
            0
        }
    };
    let widths = &css.border_widths;
    let top = side(widths.top, area.height());
    let bottom = side(widths.bottom, area.height() - top);
    let left = side(widths.left, area.width());
    let right = side(widths.right, area.width() - left);
    let middle = area.height() - top - bottom;
    for (x, y, width, height, color) in [
        (area.x(), area.y(), area.width(), top, css.border),
        (
            area.x(),
            area.bottom() - i64::from(bottom),
            area.width(),
            bottom,
            css.border_bottom,
        ),
        (
            area.x(),
            area.y() + i64::from(top),
            left,
            middle,
            css.border_left,
        ),
        (
            area.right() - i64::from(right),
            area.y() + i64::from(top),
            right,
            middle,
            css.border_right,
        ),
    ] {
        if width > 0 && height > 0 {
            let rect = PixelRect::new(x, y, width, height).map_err(render_failure)?;
            add(rect, VectorPaint::Solid(color))?;
        }
    }
    context.paint_vector_paints(&paints).map_err(render_failure)
}

fn render_failure<E>(_error: E) -> SpinButtonError {
    SpinButtonError::PanelRender
}

fn spin_pixel(value: i64) -> Result<i32, SpinButtonError> {
    i32::try_from(value).map_err(|_| SpinButtonError::ArithmeticOverflow)
}

/// Left, top, right and bottom margin plus border plus padding.
fn box_insets(css: &crate::css::CssComputedStyle) -> [i64; 4] {
    let border = i64::from(css.border_width);
    [
        i64::from(css.margin.left) + border + i64::from(css.padding.left),
        i64::from(css.margin.top) + border + i64::from(css.padding.top),
        i64::from(css.margin.right) + border + i64::from(css.padding.right),
        i64::from(css.margin.bottom) + border + i64::from(css.padding.bottom),
    ]
}

fn uniform_padding(width: u32) -> crate::widget_paint::WidgetPaintPadding {
    crate::widget_paint::WidgetPaintPadding {
        left: width,
        top: width,
        right: width,
        bottom: width,
    }
}

/// Shrink a rectangle by per-side insets, clamping the extent at zero.
fn inset(rect: GdkRectangle, sides: crate::widget_paint::WidgetPaintPadding) -> GdkRectangle {
    let clamp = |value: i64| i32::try_from(value).unwrap_or(i32::MAX);
    let width = i64::from(rect.width) - i64::from(sides.left) - i64::from(sides.right);
    let height = i64::from(rect.height) - i64::from(sides.top) - i64::from(sides.bottom);
    GdkRectangle {
        x: clamp(i64::from(rect.x) + i64::from(sides.left)),
        y: clamp(i64::from(rect.y) + i64::from(sides.top)),
        width: clamp(width.max(0)),
        height: clamp(height.max(0)),
    }
}

fn pixel_rect(rect: GdkRectangle) -> Option<PixelRect> {
    let width = u32::try_from(rect.width).ok().filter(|width| *width > 0)?;
    let height = u32::try_from(rect.height)
        .ok()
        .filter(|height| *height > 0)?;
    PixelRect::new(rect.x.into(), rect.y.into(), width, height).ok()
}

fn create_panel_window(
    widget: &WidgetState,
    geometry: GdkRectangle,
) -> Result<GdkWindow, WidgetNativeError> {
    let parent = widget
        .get_parent_window()?
        .ok_or(WidgetNativeError::MissingWindow)?;
    let events = widget.get_events().union(SPIN_PANEL_EVENTS);
    let backend = parent.native_display();
    let created = backend
        .worker()
        .wait_native(backend.create_child_logical(&parent, geometry, events, true))
        .map_err(GdkWindowError::Worker)??;
    widget.register_window(created.window.clone())?;
    Ok(created.window)
}

fn move_panel_window(window: &GdkWindow, geometry: GdkRectangle) -> Result<(), WidgetNativeError> {
    window
        .native_display()
        .worker()
        .wait_native(window.move_resize(
            f64::from(geometry.x),
            f64::from(geometry.y),
            f64::from(geometry.width),
            f64::from(geometry.height),
        ))
        .map_err(GdkWindowError::Worker)??;
    Ok(())
}

fn validate_configuration(climb_rate: f64, digits: u32) -> Result<(), SpinButtonError> {
    if !climb_rate.is_finite() {
        return Err(SpinButtonError::NonFinite);
    }
    if digits > MAX_SPIN_BUTTON_DIGITS {
        return Err(SpinButtonError::TooManyDigits);
    }
    Ok(())
}

fn zero_adjustment() -> Result<Adjustment, SpinButtonError> {
    Ok(Adjustment::new(0.0, 0.0, 0.0, 0.0, 0.0, 0.0)?)
}

fn finite(value: f64) -> Result<f64, SpinButtonError> {
    if value.is_finite() {
        Ok(value)
    } else {
        Err(SpinButtonError::ArithmeticOverflow)
    }
}

fn nearest_higher_tie(value: f64) -> f64 {
    if value - value.floor() < value.ceil() - value {
        value.floor()
    } else {
        value.ceil()
    }
}

fn format_value(value: f64, digits: u32, locale: &SpinButtonNumericLocale) -> String {
    let mut text =
        crate::color::ascii_fixed_to_string(value, digits as usize, locale.decimal_point());
    // Preserve GTK's eight-byte temporary-buffer quirk: negative zero loses
    // its sign only when the complete formatted string fits that buffer.
    if text.starts_with('-') && text.len() < SPIN_BUTTON_NEGATIVE_ZERO_CAPACITY {
        let negative_zero =
            crate::color::ascii_fixed_to_string(-0.0, digits as usize, locale.decimal_point());
        if text == negative_zero {
            text.remove(0);
        }
    }
    text
}

/// GtkSpinButton's GtkEditable insert_text override: a numeric button silently drops insertions
/// failing the source character checks; everything else chains to the Entry's implementation.
struct SpinEditableClass {
    parent: Rc<dyn EditableClass>,
    spin: WeakSpinButton,
}

impl EditableClass for SpinEditableClass {
    fn insert_text(
        &self,
        model: &EditableModel,
        position: usize,
        text: &str,
    ) -> Result<usize, EditableError> {
        if let Some(spin) = self.spin.upgrade().filter(SpinButton::numeric) {
            let existing = model.text();
            let position = position.min(existing.chars().count());
            let locale = spin.numeric_locale();
            if !valid_numeric_insert(&existing, text, position, spin.digits(), &locale) {
                return Ok(position);
            }
        }
        self.parent.insert_text(model, position, text)
    }

    fn delete_text(
        &self,
        model: &EditableModel,
        start: usize,
        end: Option<usize>,
    ) -> Result<(), EditableError> {
        self.parent.delete_text(model, start, end)
    }

    fn set_position(&self, model: &EditableModel, position: Option<usize>) {
        self.parent.set_position(model, position);
    }

    fn set_selection_bounds(&self, model: &EditableModel, start: usize, end: Option<usize>) {
        self.parent.set_selection_bounds(model, start, end);
    }

    fn set_selection_bounds_signed(&self, model: &EditableModel, start: i32, end: i32) {
        self.parent.set_selection_bounds_signed(model, start, end);
    }

    fn set_editable(&self, model: &EditableModel, editable: bool) {
        self.parent.set_editable(model, editable);
    }
}

fn valid_numeric_insert(
    existing: &str,
    inserted: &str,
    position: usize,
    digits: u32,
    locale: &SpinButtonNumericLocale,
) -> bool {
    let length = existing.chars().count();
    let prefix = &existing.as_bytes()[..length];
    let mut sign = prefix
        .iter()
        .any(|byte| *byte == locale.negative || *byte == locale.positive);
    if sign && position == 0 {
        return false;
    }
    let mut dot = prefix.iter().position(|byte| *byte == locale.decimal);
    if let Some(dot) = dot {
        if position > dot
            && i64::from(digits) - length as i64 + dot as i64 - inserted.len() as i64 + 1 < 0
        {
            return false;
        }
    }
    for (index, byte) in inserted.bytes().enumerate() {
        if byte == locale.negative || byte == locale.positive {
            if sign || position != 0 || index != 0 {
                return false;
            }
            sign = true;
        } else if byte == locale.decimal {
            if digits == 0
                || dot.is_some()
                || inserted.len() - 1 - index + length - position > digits as usize
            {
                return false;
            }
            dot = Some(position + index);
        } else if !byte.is_ascii_digit() {
            return false;
        }
    }
    true
}

const SPIN_DECIMAL_RADIX: u32 = 10;

// Unicode16.0.0 Nd blocks, one zero codepoint for each ten-digit sequence.
// Derived from the pinned UnicodeData file; see the module license reference.
const SPIN_UNICODE_DECIMAL_ZEROES: [u32; 76] = [
    0x30, 0x660, 0x6f0, 0x7c0, 0x966, 0x9e6, 0xa66, 0xae6, 0xb66, 0xbe6, 0xc66, 0xce6, 0xd66,
    0xde6, 0xe50, 0xed0, 0xf20, 0x1040, 0x1090, 0x17e0, 0x1810, 0x1946, 0x19d0, 0x1a80, 0x1a90,
    0x1b50, 0x1bb0, 0x1c40, 0x1c50, 0xa620, 0xa8d0, 0xa900, 0xa9d0, 0xa9f0, 0xaa50, 0xabf0, 0xff10,
    0x104a0, 0x10d30, 0x10d40, 0x11066, 0x110f0, 0x11136, 0x111d0, 0x112f0, 0x11450, 0x114d0,
    0x11650, 0x116c0, 0x116d0, 0x116da, 0x11730, 0x118e0, 0x11950, 0x11bf0, 0x11c50, 0x11d50,
    0x11da0, 0x11f50, 0x16130, 0x16a60, 0x16ac0, 0x16b50, 0x16d70, 0x1ccf0, 0x1d7ce, 0x1d7d8,
    0x1d7e2, 0x1d7ec, 0x1d7f6, 0x1e140, 0x1e2f0, 0x1e4f0, 0x1e5f1, 0x1e950, 0x1fbf0,
];

fn unicode_decimal_digit(character: char) -> Option<u32> {
    let scalar = u32::from(character);
    let index = SPIN_UNICODE_DECIMAL_ZEROES
        .partition_point(|zero| *zero <= scalar)
        .checked_sub(1)?;
    let digit = scalar - SPIN_UNICODE_DECIMAL_ZEROES[index];
    (digit < SPIN_DECIMAL_RADIX).then_some(digit)
}

// GLib keeps whichever locale/C conversion advances farther, preferring the locale on a tie.
// The fallback accepts whole Nd integers; checked accumulation refuses signed overflow.
fn parse_input(
    text: &str,
    locale: &SpinButtonNumericLocale,
) -> Result<(f64, bool), SpinButtonError> {
    let mut converted = crate::color::ascii_double_prefix(text).unwrap_or((0.0, 0));
    let separator = locale.decimal_point();
    if separator != "." {
        if let Some(position) = text.find(separator) {
            let normalized = format!(
                "{}.{}",
                &text[..position],
                &text[position + separator.len()..]
            );
            if let Some((value, consumed)) = crate::color::ascii_double_prefix(&normalized) {
                let original_end = if consumed > position {
                    consumed + separator.len() - 1
                } else {
                    consumed
                };
                if original_end >= converted.1 {
                    converted = (value, original_end);
                }
            }
        }
    }
    if converted.1 == text.len() {
        return Ok((converted.0, true));
    }
    let mut integer = 0_i64;
    let mut negative = false;
    for (index, character) in text.chars().enumerate() {
        if index == 0 && character == '-' {
            negative = true;
            continue;
        }
        let Some(digit) = unicode_decimal_digit(character) else {
            return Ok((converted.0, false));
        };
        integer = integer
            .checked_mul(i64::from(SPIN_DECIMAL_RADIX))
            .and_then(|value| value.checked_add(i64::from(digit)))
            .ok_or(SpinButtonError::ArithmeticOverflow)?;
    }
    Ok(((if negative { -integer } else { integer }) as f64, true))
}
