//! Module: hex_toolkit::calendar
//! Purpose: Own a Gregorian calendar widget, its GTK layout, painting, input and arrow windows.
//! Created: 2026-10-07
//! Architecture: A windowless WidgetClass measures with shaped text and CSS paddings, paints
//! through style render requests, and owns input-only main and arrow windows plus the arrow
//! repeat timer. GTK3.24.52 gtkcalendar.c, GTK contributors, LGPL-2.0-or-later, informs the
//! independent Rust translation. new() selects today's local date with the LC_TIME week start
//! and names from local_time; dates drag as %x text and drops parse with g_date_set_parse.
//! Years 1..9999 are supported; digits and the year use the C locale.

use crate::cell_renderer::CellRenderContext;
use crate::context::{RuntimeTimer, WeakRuntimeTimingService};
use crate::gdk_drag::{GdkDragAction, GdkDragActions};
use crate::gdk_event::{GdkEvent, GdkEventMask, GdkEventType, GdkScrollDirection};
use crate::gdk_window::{GdkWindow, GdkWindowError};
use crate::geometry::{GdkRectangle, GeometryError, PixelRect};
use crate::legacy_style::{StylePrimitive, StyleRenderRequest};
use crate::local_time::{CivilDate, LocaleTime, local_date_now};
use crate::localization::{GTK_COMPAT_TRANSLATION_DOMAIN, TranslationContext};
use crate::signal::{HandlerId, Signal};
use crate::style_context::StyleContext;
use crate::text_layout::{ShapedTextLayout, ShapedTextLayoutOptions, ShapedTextWrapMode};
use crate::vector_path::PathPoint;
use crate::vector_render::{VectorClipRect, VectorClippedPaintFill};
use crate::widget::{
    LabelRenderServices, WidgetChange, WidgetClass, WidgetClassError, WidgetDragDataContext,
    WidgetDragDataReceived, WidgetDragDataRequest, WidgetDragDefaults, WidgetDragDestinationEvent,
    WidgetDragLeave, WidgetError, WidgetNativeError, WidgetState,
};
use crate::widget_layout::{WidgetAxisSize, WidgetLayoutDirection, WidgetRequestMode};
use crate::widget_object::WidgetObject;
use crate::widget_path::WidgetPathState;
use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::{Rc, Weak};
use std::sync::Arc;

pub const CALENDAR_COLUMNS: usize = 7;
pub const CALENDAR_ROWS: usize = 6;
pub const CALENDAR_CELLS: usize = CALENDAR_ROWS * CALENDAR_COLUMNS;
pub const MAX_CALENDAR_YEAR: u32 = 9999;
/// GTK detail-width-chars and detail-height-rows property range.
pub const MAX_CALENDAR_DETAIL_PROPERTY: i32 = 127;

const CALENDAR_NOTIFY_DETAILS: [&str; 10] = [
    "year",
    "month",
    "day",
    "detail-width-chars",
    "detail-height-rows",
    "show-heading",
    "show-day-names",
    "no-month-change",
    "show-week-numbers",
    "show-details",
];
const MONTHS_PER_YEAR: u32 = 12;
const MAX_DAY: u32 = 31;
const MONTH_LENGTHS: [u32; MONTHS_PER_YEAR as usize] =
    [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];

/// Known GTK display bits. SHOW_DETAILS does not render detail markup.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CalendarDisplayOptions(u32);

impl CalendarDisplayOptions {
    pub const SHOW_HEADING: Self = Self(1 << 0);
    pub const SHOW_DAY_NAMES: Self = Self(1 << 1);
    pub const NO_MONTH_CHANGE: Self = Self(1 << 2);
    pub const SHOW_WEEK_NUMBERS: Self = Self(1 << 3);
    pub const SHOW_DETAILS: Self = Self(1 << 5);
    pub const KNOWN_BITS: u32 = Self::SHOW_HEADING.0
        | Self::SHOW_DAY_NAMES.0
        | Self::NO_MONTH_CHANGE.0
        | Self::SHOW_WEEK_NUMBERS.0
        | Self::SHOW_DETAILS.0;

    /// Validate the complete supplied mask without ignoring unknown bits.
    pub fn from_bits(bits: u32) -> Result<Self, CalendarError> {
        if bits & !Self::KNOWN_BITS != 0 {
            return Err(CalendarError::UnknownDisplayBits(bits));
        }
        Ok(Self(bits))
    }

    pub const fn bits(self) -> u32 {
        self.0
    }

    /// The direct source setter retains unknown flag bits.
    pub const fn from_bits_retain(bits: u32) -> Self {
        Self(bits)
    }

    pub const fn contains(self, options: Self) -> bool {
        self.0 & options.0 == options.0
    }
}

impl Default for CalendarDisplayOptions {
    fn default() -> Self {
        Self(Self::SHOW_HEADING.0 | Self::SHOW_DAY_NAMES.0 | Self::SHOW_DETAILS.0)
    }
}

/// Month is zero-based. Day 0 means unselected; 1..31 is retained even if that
/// day does not exist in the displayed month, matching source select_day/month.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CalendarDate {
    pub year: u32,
    pub month: u32,
    pub day: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CalendarMonthRelation {
    Previous,
    Current,
    Next,
}

/// Numeric cell; adjacent cells are month-relative.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CalendarDayCell {
    pub day: u32,
    pub relation: CalendarMonthRelation,
    pub selected: bool,
    pub marked: bool,
}

/// Calendar state: week start Sunday=0..Saturday=6; marks persist across months.
/// Focus is a row-major cell, never native focus; detail sizes are signed, zero unrestricted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CalendarSnapshot {
    pub date: CalendarDate,
    pub week_start: u32,
    pub display: CalendarDisplayOptions,
    pub marks: u32,
    pub detail_width_chars: i32,
    pub detail_height_rows: i32,
    pub focus_cell: Option<usize>,
    pub cells: [CalendarDayCell; CALENDAR_CELLS],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CalendarChangeKind {
    Month,
    Day,
    Marks,
    Display,
    DetailWidth,
    DetailHeight,
    FocusCell,
}

/// Committed state change delivered to connect_changed observers.
#[derive(Clone, Debug)]
pub struct CalendarChange {
    pub kind: CalendarChangeKind,
    pub before: CalendarSnapshot,
    pub after: CalendarSnapshot,
}

/// GTK calendar signals. MonthChanged and DaySelected fire even for unchanged selections.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CalendarEventKind {
    MonthChanged,
    DaySelected,
    DaySelectedDoubleClick,
    PreviousMonth,
    NextMonth,
    PreviousYear,
    NextYear,
}

#[derive(Clone, Debug)]
pub struct CalendarEvent {
    pub kind: CalendarEventKind,
}

/// Month actions honor NO_MONTH_CHANGE; year actions mirror the source helpers, which do not.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CalendarNavigation {
    PreviousMonth,
    NextMonth,
    PreviousYear,
    NextYear,
}

/// Normalized GTK calendar keys. Control arrows move months/years without RTL reversal;
/// plain arrows reverse in RTL; Space selects the focused day.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CalendarKeyAction {
    Left,
    Right,
    Up,
    Down,
    Space,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CalendarError {
    YearOutOfRange(u32),
    MonthOutOfRange(u32),
    DayOutOfRange(u32),
    WeekStartOutOfRange(u32),
    UnknownDisplayBits(u32),
    InvalidProperty(String),
    InvalidGeometry,
    InvalidCell,
    Widget(WidgetError),
    Geometry(GeometryError),
    /// Style, font, shaping or paint service failure while measuring or drawing.
    Render(String),
    /// Native input window failure while realizing or reconfiguring arrows.
    Native(String),
    /// Drag site setup, drag begin or drop status failure.
    Drag(String),
    /// Dropped text that g_date_set_parse does not accept as a date.
    InvalidDropData,
    /// Provider detail text contains NUL.
    DetailContainsNul,
    /// Provider detail text exceeds MAX_CALENDAR_DETAIL_BYTES.
    DetailTooLong(usize),
    /// A detail query started while another one of this calendar was running.
    RecursiveDetailQuery,
    /// A detail frame was used with another calendar.
    ForeignDetailFrame,
    /// The calendar state, detail size, provider or ancestry changed since the frame.
    StaleDetailFrame,
}

/// Largest provider detail text, in UTF-8 bytes; longer text is refused, never truncated.
pub const MAX_CALENDAR_DETAIL_BYTES: usize = 16 * 1024;

impl fmt::Display for CalendarError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "calendar refused: {self:?}")
    }
}

impl std::error::Error for CalendarError {}

impl From<WidgetError> for CalendarError {
    fn from(value: WidgetError) -> Self {
        Self::Widget(value)
    }
}

impl From<GeometryError> for CalendarError {
    fn from(value: GeometryError) -> Self {
        Self::Geometry(value)
    }
}

/// GtkCalendarDetailFunc: markup for a resolved Gregorian date, or None for no detail.
pub type CalendarDetailFunc = dyn Fn(&Calendar, CalendarDate) -> Option<String>;

/// A captured detail frame: the calendar (weakly), its state and detail size revision, the
/// provider identity and the guarded ancestry. Queries refuse another calendar or any change.
pub struct CalendarDetailFrame {
    calendar: Weak<Inner>,
    state: CalendarSnapshot,
    size_revision: u64,
    provider: Option<Weak<CalendarDetailFunc>>,
    guard: crate::widget_object::WidgetAncestryGuard,
}

/// One frame query: the cell date, the returned detail (kept even if the calendar changed or
/// died in the callback) and whether the frame was still current afterwards.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CalendarDetailReport {
    pub date: CalendarDate,
    pub detail: Option<String>,
    pub current_after: Result<(), CalendarError>,
}

impl CalendarDetailFrame {
    pub fn state(&self) -> &CalendarSnapshot {
        &self.state
    }

    /// Admit the query only for the captured calendar while the frame is current, then run
    /// the provider once and check currentness again.
    pub fn query(
        &self,
        calendar: &Calendar,
        index: usize,
    ) -> Result<CalendarDetailReport, CalendarError> {
        self.current(calendar)?;
        let cell = *self
            .state
            .cells
            .get(index)
            .ok_or(CalendarError::InvalidCell)?;
        let date = detail_date(self.state.date, cell)?;
        let provider = self.provider.as_ref().and_then(Weak::upgrade);
        let detail = match provider {
            Some(func) => calendar.run_detail(&func, date)?,
            None => None,
        };
        Ok(CalendarDetailReport {
            date,
            detail,
            current_after: self.current(calendar),
        })
    }

    fn current(&self, calendar: &Calendar) -> Result<(), CalendarError> {
        let owner = self
            .calendar
            .upgrade()
            .ok_or(CalendarError::StaleDetailFrame)?;
        if !Rc::ptr_eq(&owner, &calendar.inner) {
            return Err(CalendarError::ForeignDetailFrame);
        }
        calendar.widget().ensure_live()?;
        let provider = calendar.inner.detail.borrow().clone();
        let same_provider = match (&self.provider, provider) {
            (None, None) => true,
            (Some(captured), Some(current)) => captured
                .upgrade()
                .is_some_and(|captured| Rc::ptr_eq(&captured, &current)),
            _ => false,
        };
        if !same_provider
            || calendar.snapshot() != self.state
            || calendar.detail_size_revision() != self.size_revision
            || self.guard.check(&calendar.widget()).is_err()
        {
            return Err(CalendarError::StaleDetailFrame);
        }
        Ok(())
    }
}

pub trait CalendarClass {
    fn day_selected(&self, _calendar: &Calendar) {}

    fn day_selected_double_click(&self, _calendar: &Calendar) {}

    fn month_changed(&self, _calendar: &Calendar) {}

    fn next_month(&self, _calendar: &Calendar) {}

    fn next_year(&self, _calendar: &Calendar) {}

    fn prev_month(&self, _calendar: &Calendar) {}

    fn prev_year(&self, _calendar: &Calendar) {}
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CalendarPropertyValue {
    Number(i32),
    Bool(bool),
}

#[derive(Clone, Debug)]
pub struct CalendarPropertyNotification {
    pub name: &'static str,
    pub value: CalendarPropertyValue,
}

struct Inner {
    widget: WidgetState,
    state: RefCell<CalendarSnapshot>,
    changed: Signal<CalendarChange>,
    events: Signal<CalendarEvent>,
    class: RefCell<Option<Rc<dyn CalendarClass>>>,
    destroy_handler: Cell<Option<HandlerId>>,
    detail: RefCell<Option<Rc<CalendarDetailFunc>>>,
    layout: Cell<Option<CalendarLayout>>,
    main_window: RefCell<Option<GdkWindow>>,
    arrow_windows: RefCell<Vec<GdkWindow>>,
    arrow_prelight: Cell<u8>,
    click_child: Cell<Option<usize>>,
    timer: RefCell<Option<RuntimeTimer>>,
    detail_overflow: Cell<u64>,
    detail_query_active: Cell<bool>,
    detail_size_revision: Cell<u64>,
    class_error: RefCell<Option<CalendarError>>,
    locale: LocaleTime,
    formats: CalendarFormats,
    drag_start: Cell<Option<(f64, f64)>>,
    drag_highlight: Cell<bool>,
    status_pending: Cell<Option<GdkDragAction>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(handler) = self.destroy_handler.take() {
            self.widget.disconnect_changed(handler);
        }
    }
}

/// Owning leaf widget. Clone shares state; callbacks should capture a WeakCalendar.
#[derive(Clone)]
pub struct Calendar {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakCalendar {
    inner: Weak<Inner>,
}

impl WeakCalendar {
    pub fn upgrade(&self) -> Option<Calendar> {
        self.inner.upgrade().map(|inner| Calendar { inner })
    }
}

impl WidgetObject for Calendar {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }
}

fn display_flag(name: &str) -> Option<(&'static str, CalendarDisplayOptions)> {
    Some(match name {
        "show-heading" => ("show-heading", CalendarDisplayOptions::SHOW_HEADING),
        "show-day-names" => ("show-day-names", CalendarDisplayOptions::SHOW_DAY_NAMES),
        "no-month-change" => ("no-month-change", CalendarDisplayOptions::NO_MONTH_CHANGE),
        "show-week-numbers" => (
            "show-week-numbers",
            CalendarDisplayOptions::SHOW_WEEK_NUMBERS,
        ),
        "show-details" => ("show-details", CalendarDisplayOptions::SHOW_DETAILS),
        _ => return None,
    })
}

fn state_property(state: &CalendarSnapshot, name: &str) -> Option<CalendarPropertyValue> {
    Some(match name {
        "year" => CalendarPropertyValue::Number(state.date.year as i32),
        "month" => CalendarPropertyValue::Number(state.date.month as i32),
        "day" => CalendarPropertyValue::Number(state.date.day as i32),
        "detail-width-chars" => CalendarPropertyValue::Number(state.detail_width_chars),
        "detail-height-rows" => CalendarPropertyValue::Number(state.detail_height_rows),
        name => CalendarPropertyValue::Bool(state.display.contains(display_flag(name)?.1)),
    })
}

impl Calendar {
    /// gtk_calendar_new: today's local date selected (g_date_time_new_now_local) and the
    /// week start and names of the LC_TIME that setlocale(LC_ALL, "") would install.
    pub fn new() -> Result<Self, CalendarError> {
        let locale = LocaleTime::from_environment();
        let today = local_date_now();
        let year = u32::try_from(today.year)
            .ok()
            .filter(|year| (1..=MAX_CALENDAR_YEAR).contains(year))
            .ok_or(CalendarError::YearOutOfRange(
                u32::try_from(today.year).unwrap_or(0),
            ))?;
        let date = CalendarDate {
            year,
            month: today.month - 1,
            day: today.day,
        };
        let week_start = locale.week_start();
        Self::construct(date, week_start, locale)
    }

    /// Construct from explicit selectors and week start; names and date text still follow the
    /// environment LC_TIME. Day 0 and impossible month/day stay source selectors.
    pub fn with_date(date: CalendarDate, week_start: u32) -> Result<Self, CalendarError> {
        Self::construct(date, week_start, LocaleTime::from_environment())
    }

    // gtk_calendar_init after the date and week start are chosen: a windowless focusable view
    // that is a COPY text drag destination; drags start from day presses.
    fn construct(
        date: CalendarDate,
        week_start: u32,
        locale: LocaleTime,
    ) -> Result<Self, CalendarError> {
        validate_date(date)?;
        if week_start >= CALENDAR_COLUMNS as u32 {
            return Err(CalendarError::WeekStartOutOfRange(week_start));
        }
        let state = CalendarSnapshot {
            date,
            week_start,
            display: CalendarDisplayOptions::default(),
            marks: 0,
            detail_width_chars: 0,
            detail_height_rows: 0,
            focus_cell: None,
            cells: compute_cells(date, week_start, 0),
        };
        let this = Self {
            inner: Rc::new_cyclic(|weak| Inner {
                widget: WidgetState::with_builtin_class(
                    Rc::new(CalendarWidgetClass(weak.clone())),
                    "GtkCalendar",
                    "calendar",
                ),
                state: RefCell::new(state),
                changed: Signal::new(),
                events: Signal::new(),
                class: RefCell::new(None),
                destroy_handler: Cell::new(None),
                detail: RefCell::new(None),
                layout: Cell::new(None),
                main_window: RefCell::new(None),
                arrow_windows: RefCell::new(Vec::new()),
                arrow_prelight: Cell::new(0),
                click_child: Cell::new(None),
                timer: RefCell::new(None),
                detail_overflow: Cell::new(0),
                detail_query_active: Cell::new(false),
                detail_size_revision: Cell::new(0),
                class_error: RefCell::new(None),
                locale,
                formats: CalendarFormats::translated(),
                drag_start: Cell::new(None),
                drag_highlight: Cell::new(false),
                status_pending: Cell::new(None),
            }),
        };
        // GTK init: windowless, focusable and styled as a view.
        let widget = this.widget();
        widget
            .set_has_window(false)
            .map_err(|error| CalendarError::Native(format!("{error:?}")))?;
        widget.set_can_focus(true)?;
        widget
            .get_style_context()
            .map_err(render_error)?
            .add_class(CALENDAR_VIEW_CLASS)
            .map_err(render_error)?;
        widget
            .drag_dest_set(
                WidgetDragDefaults::new(0).map_err(drag_error)?,
                None,
                GdkDragActions::new([GdkDragAction::Copy]),
            )
            .map_err(drag_error)?;
        widget
            .drag_dest_add_text_targets(None)
            .map_err(drag_error)?;
        let body = this.downgrade();
        widget.set_owned_body_capture(move || {
            body.upgrade().map(crate::widget_object::OwnedWidget::new)
        })?;
        // Destroy releases the detail closure, which may hold the calendar strongly.
        let weak = this.downgrade();
        let handler = this.inner.widget.connect_changed(move |change| {
            if matches!(change, WidgetChange::Destroyed) {
                if let Some(this) = weak.upgrade() {
                    let retired = this.inner.detail.take();
                    drop(retired);
                    this.stop_spinning();
                    // Dispose destroys the handlers, even those pending in an emission.
                    this.inner.events.disconnect_all();
                    this.inner.changed.disconnect_all();
                }
            }
        })?;
        this.inner.destroy_handler.set(Some(handler));
        Ok(this)
    }

    pub fn set_class(&self, class: Option<Rc<dyn CalendarClass>>) {
        let retired = self.inner.class.replace(class);
        drop(retired);
    }

    pub fn property(&self, name: &str) -> Option<CalendarPropertyValue> {
        state_property(&self.inner.state.borrow(), name)
    }

    /// GObject-style property assignment; notifications are frozen until it returns.
    pub fn set_property(
        &self,
        name: &str,
        value: CalendarPropertyValue,
    ) -> Result<(), CalendarError> {
        let _freeze = self.widget().freeze_property_notify();
        let invalid = || CalendarError::InvalidProperty(name.to_owned());
        let detail_range = 0..=MAX_CALENDAR_DETAIL_PROPERTY;
        match (name, value) {
            ("year", CalendarPropertyValue::Number(year)) if year > 0 => {
                self.select_month(self.date().month, year as u32)
            }
            ("month", CalendarPropertyValue::Number(month)) if month >= 0 => {
                self.select_month(month as u32, self.date().year)
            }
            ("day", CalendarPropertyValue::Number(day)) if day >= 0 => self.select_day(day as u32),
            ("detail-width-chars", CalendarPropertyValue::Number(value))
                if detail_range.contains(&value) =>
            {
                self.set_detail_width_chars(value)
            }
            ("detail-height-rows", CalendarPropertyValue::Number(value))
                if detail_range.contains(&value) =>
            {
                self.set_detail_height_rows(value)
            }
            (name, CalendarPropertyValue::Bool(value)) => {
                let (name, flag) = display_flag(name).ok_or_else(invalid)?;
                let flags = self.display_options();
                let bits = if value {
                    flags.bits() | flag.bits()
                } else {
                    flags.bits() & !flag.bits()
                };
                self.set_display_options(CalendarDisplayOptions::from_bits_retain(bits))?;
                // The property setter notifies its own name, including show-details,
                // which the direct display-options setter omits.
                if flags.contains(flag) != value {
                    self.widget().notify_property(name);
                }
                Ok(())
            }
            _ => Err(invalid()),
        }
    }

    pub fn connect_property_notify(
        &self,
        callback: impl Fn(&CalendarPropertyNotification) + 'static,
    ) -> HandlerId {
        let weak = self.downgrade();
        self.widget()
            .connect_notify_details(&CALENDAR_NOTIFY_DETAILS, move |event| {
                let Some(calendar) = weak.upgrade() else {
                    return;
                };
                if let Some(value) = calendar.property(event.name) {
                    callback(&CalendarPropertyNotification {
                        name: event.name,
                        value,
                    });
                }
            })
    }

    pub fn disconnect_property_notify(&self, id: HandlerId) -> bool {
        self.widget().disconnect_notify(id)
    }

    pub fn widget(&self) -> WidgetState {
        self.inner.widget.clone()
    }

    pub fn downgrade(&self) -> WeakCalendar {
        WeakCalendar {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn snapshot(&self) -> CalendarSnapshot {
        self.inner.state.borrow().clone()
    }

    pub fn date(&self) -> CalendarDate {
        self.inner.state.borrow().date
    }

    pub fn focus_cell(&self) -> Option<usize> {
        self.inner.state.borrow().focus_cell
    }

    pub fn display_options(&self) -> CalendarDisplayOptions {
        self.inner.state.borrow().display
    }

    pub fn detail_width_chars(&self) -> i32 {
        self.inner.state.borrow().detail_width_chars
    }

    pub fn detail_height_rows(&self) -> i32 {
        self.inner.state.borrow().detail_height_rows
    }

    /// Install or clear the detail function; the replaced closure is dropped first. A destroyed
    /// calendar (which released its function) refuses before retaining a new one.
    pub fn set_detail_func(
        &self,
        func: Option<Box<CalendarDetailFunc>>,
    ) -> Result<(), CalendarError> {
        self.widget().ensure_live()?;
        let retired = self.inner.detail.take();
        drop(retired);
        let installed = func.is_some();
        *self.inner.detail.borrow_mut() = func.map(Rc::from);
        self.widget().set_has_tooltip(installed)?;
        self.widget().queue_resize()?;
        Ok(())
    }

    /// Run the detail function for one cell (even without SHOW_DETAILS); years outside 1..9999,
    /// nesting, NUL and text over 16 KiB refuse. Some("") stays distinct; markup stays raw.
    pub fn query_detail(&self, index: usize) -> Result<Option<String>, CalendarError> {
        let state = self.snapshot();
        let cell = *state.cells.get(index).ok_or(CalendarError::InvalidCell)?;
        let date = detail_date(state.date, cell)?;
        let func = self.inner.detail.borrow().clone();
        let Some(func) = func else {
            return Ok(None);
        };
        self.run_detail(&func, date)
    }

    fn run_detail(
        &self,
        func: &Rc<CalendarDetailFunc>,
        date: CalendarDate,
    ) -> Result<Option<String>, CalendarError> {
        if self.inner.detail_query_active.replace(true) {
            return Err(CalendarError::RecursiveDetailQuery);
        }
        let detail = func(self, date);
        self.inner.detail_query_active.set(false);
        match detail {
            Some(text) if text.contains('\0') => Err(CalendarError::DetailContainsNul),
            Some(text) if text.len() > MAX_CALENDAR_DETAIL_BYTES => {
                Err(CalendarError::DetailTooLong(text.len()))
            }
            detail => Ok(detail),
        }
    }

    /// Advances whenever detail-width-chars or detail-height-rows changes; frames captured
    /// before become stale.
    pub fn detail_size_revision(&self) -> u64 {
        self.inner.detail_size_revision.get()
    }

    /// Capture the state, detail size revision, provider and ancestry a later detail query
    /// must still find.
    pub fn capture_detail_frame(&self) -> Result<CalendarDetailFrame, CalendarError> {
        let guard = crate::widget_object::WidgetAncestryGuard::capture(&self.widget())
            .map_err(|_| CalendarError::Widget(WidgetError::Destroyed))?;
        Ok(CalendarDetailFrame {
            calendar: Rc::downgrade(&self.inner),
            state: self.snapshot(),
            size_revision: self.detail_size_revision(),
            provider: self.inner.detail.borrow().as_ref().map(Rc::downgrade),
            guard,
        })
    }

    /// Invalid day numbers are unmarked, matching source getter behavior.
    pub fn day_is_marked(&self, day: u32) -> bool {
        (1..=MAX_DAY).contains(&day) && self.inner.state.borrow().marks & (1 << (day - 1)) != 0
    }

    pub fn connect_changed(&self, callback: impl Fn(&CalendarChange) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.inner.changed.disconnect(handler)
    }

    /// Register source month/day/navigation signals; class handlers run first.
    pub fn connect_event(&self, callback: impl Fn(&CalendarEvent) + 'static) -> HandlerId {
        self.inner.events.connect(callback)
    }

    pub fn disconnect_event(&self, handler: HandlerId) -> bool {
        self.inner.events.disconnect(handler)
    }

    /// Retain selected_day without clamping. An unchanged assignment still emits
    /// MonthChanged. Programmatic selection ignores NO_MONTH_CHANGE.
    pub fn select_month(&self, month: u32, year: u32) -> Result<(), CalendarError> {
        self.widget().ensure_live()?;
        validate_date(CalendarDate {
            year,
            month,
            day: 0,
        })?;
        let mut next = self.snapshot();
        next.date.month = month;
        next.date.year = year;
        self.commit(next, CalendarChangeKind::Month)?;
        self.event(CalendarEventKind::MonthChanged);
        Ok(())
    }

    /// Day 0 clears selection; 1..31 is retained without month-length clamping.
    /// An unchanged assignment still emits DaySelected.
    pub fn select_day(&self, day: u32) -> Result<(), CalendarError> {
        self.widget().ensure_live()?;
        if day > MAX_DAY {
            return Err(CalendarError::DayOutOfRange(day));
        }
        let mut next = self.snapshot();
        next.date.day = day;
        self.commit(next, CalendarChangeKind::Day)?;
        self.event(CalendarEventKind::DaySelected);
        Ok(())
    }

    /// Retain raw flags; a realized widget queues a resize when known options change.
    pub fn set_display_options(
        &self,
        display: CalendarDisplayOptions,
    ) -> Result<(), CalendarError> {
        let mut next = self.snapshot();
        next.display = display;
        self.commit(next, CalendarChangeKind::Display)
    }

    /// Direct setters retain signed values; property admission is limited to 0..127.
    /// A changed value notifies before queuing a resize.
    pub fn set_detail_width_chars(&self, chars: i32) -> Result<(), CalendarError> {
        let mut next = self.snapshot();
        next.detail_width_chars = chars;
        self.commit(next, CalendarChangeKind::DetailWidth)
    }

    pub fn set_detail_height_rows(&self, rows: i32) -> Result<(), CalendarError> {
        let mut next = self.snapshot();
        next.detail_height_rows = rows;
        self.commit(next, CalendarChangeKind::DetailHeight)
    }

    /// Mark 1..31. Invalid or already marked numbers are no-ops.
    pub fn mark_day(&self, day: u32) -> Result<(), CalendarError> {
        self.mark(day, true)
    }

    /// Unmark 1..31. Invalid or already unmarked numbers are no-ops.
    pub fn unmark_day(&self, day: u32) -> Result<(), CalendarError> {
        self.mark(day, false)
    }

    pub fn clear_marks(&self) -> Result<(), CalendarError> {
        let mut next = self.snapshot();
        next.marks = 0;
        self.commit(next, CalendarChangeKind::Marks)
    }

    /// Explicit internal navigation, admitted only for an interactive widget.
    pub fn navigate(&self, action: CalendarNavigation) -> Result<(), CalendarError> {
        self.inner.widget.ensure_interactive()?;
        self.navigation(action)
    }

    /// Commit a changed state: queue redraw/resize, notify changed properties, then emit changed.
    fn commit(
        &self,
        next: CalendarSnapshot,
        kind: CalendarChangeKind,
    ) -> Result<(), CalendarError> {
        self.commit_notifying(next, kind, true)
    }

    // GTK's month and year navigation helpers change the date without notifying month or
    // year; a false notify commits that way.
    fn commit_notifying(
        &self,
        mut next: CalendarSnapshot,
        kind: CalendarChangeKind,
        notify: bool,
    ) -> Result<(), CalendarError> {
        // Terminal destroy: every state write commits here.
        self.widget().ensure_live()?;
        next.cells = compute_cells(next.date, next.week_start, next.marks);
        let before = self.snapshot();
        if before == next {
            return Ok(());
        }
        let widget = self.widget();
        let freeze = matches!(
            kind,
            CalendarChangeKind::Month | CalendarChangeKind::Display
        )
        .then(|| widget.freeze_notify());
        *self.inner.state.borrow_mut() = next.clone();
        let properties: &[&'static str] = match kind {
            CalendarChangeKind::Month => &["month", "year"],
            CalendarChangeKind::Day => &["day"],
            CalendarChangeKind::Display => &[
                "show-heading",
                "show-day-names",
                "no-month-change",
                "show-week-numbers",
            ],
            CalendarChangeKind::DetailWidth => &["detail-width-chars"],
            CalendarChangeKind::DetailHeight => &["detail-height-rows"],
            CalendarChangeKind::Marks | CalendarChangeKind::FocusCell => &[],
        };
        let detail_size = matches!(
            kind,
            CalendarChangeKind::DetailWidth | CalendarChangeKind::DetailHeight
        );
        match kind {
            _ if detail_size => {}
            CalendarChangeKind::Display => {
                let known = (before.display.bits() ^ next.display.bits())
                    & CalendarDisplayOptions::KNOWN_BITS;
                if widget.get_realized() {
                    self.sync_arrow_windows()?;
                    if known != 0 {
                        widget.queue_resize()?;
                    }
                }
            }
            CalendarChangeKind::Day | CalendarChangeKind::Marks | CalendarChangeKind::FocusCell => {
                widget.queue_draw()?
            }
            _ => {
                widget.queue_resize()?;
                widget.queue_draw()?;
            }
        }
        for &name in properties.iter().filter(|_| notify) {
            if state_property(&before, name) != state_property(&next, name) {
                widget.notify_property(name);
            }
        }
        drop(freeze);
        if detail_size {
            let revision = &self.inner.detail_size_revision;
            revision.set(revision.get().wrapping_add(1));
        }
        self.inner.changed.emit(&CalendarChange {
            kind,
            before,
            after: next,
        });
        if detail_size {
            widget.queue_resize_no_redraw()?;
        }
        Ok(())
    }

    /// Run the class handler, then connected handlers.
    fn event(&self, kind: CalendarEventKind) {
        let class = self.inner.class.borrow().clone();
        if let Some(class) = class {
            match kind {
                CalendarEventKind::DaySelected => class.day_selected(self),
                CalendarEventKind::DaySelectedDoubleClick => class.day_selected_double_click(self),
                CalendarEventKind::MonthChanged => class.month_changed(self),
                CalendarEventKind::NextMonth => class.next_month(self),
                CalendarEventKind::NextYear => class.next_year(self),
                CalendarEventKind::PreviousMonth => class.prev_month(self),
                CalendarEventKind::PreviousYear => class.prev_year(self),
            }
        }
        self.inner.events.emit(&CalendarEvent { kind });
    }

    fn mark(&self, day: u32, marked: bool) -> Result<(), CalendarError> {
        if !(1..=MAX_DAY).contains(&day) {
            return Ok(());
        }
        let mut next = self.snapshot();
        if marked {
            next.marks |= 1 << (day - 1);
        } else {
            next.marks &= !(1 << (day - 1));
        }
        self.commit(next, CalendarChangeKind::Marks)
    }

    /// Port of calendar_set_month_prev/next and year helpers: move, emit the directional
    /// signal and MonthChanged, then reselect the day clamped to the month length.
    fn navigation(&self, action: CalendarNavigation) -> Result<(), CalendarError> {
        self.navigate_month(action, true)
    }

    // calendar_set_month_prev/next and the year helpers: no month or year notify; select
    // reselects the clamped day (key Space selects its own cell instead).
    fn navigate_month(
        &self,
        action: CalendarNavigation,
        select: bool,
    ) -> Result<(), CalendarError> {
        let mut next = self.snapshot();
        let month_action = matches!(
            action,
            CalendarNavigation::PreviousMonth | CalendarNavigation::NextMonth
        );
        if month_action
            && next
                .display
                .contains(CalendarDisplayOptions::NO_MONTH_CHANGE)
        {
            return Ok(());
        }
        let (date, kind) = match action {
            CalendarNavigation::PreviousMonth => (
                step_month(next.date, false),
                CalendarEventKind::PreviousMonth,
            ),
            CalendarNavigation::NextMonth => {
                (step_month(next.date, true), CalendarEventKind::NextMonth)
            }
            CalendarNavigation::PreviousYear => (
                CalendarDate {
                    year: next.date.year - 1,
                    ..next.date
                },
                CalendarEventKind::PreviousYear,
            ),
            CalendarNavigation::NextYear => (
                CalendarDate {
                    year: next.date.year + 1,
                    ..next.date
                },
                CalendarEventKind::NextYear,
            ),
        };
        validate_date(date)?;
        next.date = date;
        // The source previous-month helper measures the new month before emitting.
        let previous_month_length = days_in_month(date.year, date.month);
        self.commit_notifying(next, CalendarChangeKind::Month, false)?;
        self.event(kind);
        self.event(CalendarEventKind::MonthChanged);
        if !select {
            return Ok(());
        }
        let current = self.date();
        let length = if action == CalendarNavigation::PreviousMonth {
            previous_month_length
        } else {
            days_in_month(current.year, current.month)
        };
        self.select_day(current.day.min(length))
    }

    /// Resolve source day rectangles from caller metrics (ports GTK column/row rectangle
    /// helpers). Metrics for hidden heading, day names or week numbers are ignored.
    pub fn grid_geometry(
        &self,
        bounds: PixelRect,
        metrics: CalendarGridMetrics,
        rtl: bool,
    ) -> Result<CalendarGeometry, CalendarError> {
        let display = self.display_options();
        let shown = |flag, value: u32| {
            if display.contains(flag) {
                u64::from(value)
            } else {
                0
            }
        };
        let week_width = shown(
            CalendarDisplayOptions::SHOW_WEEK_NUMBERS,
            metrics.week_width,
        );
        let left = if rtl {
            0
        } else {
            week_width + u64::from(metrics.padding_left) + u64::from(metrics.inner_border)
        } + shown(
            CalendarDisplayOptions::SHOW_WEEK_NUMBERS,
            metrics.x_separator,
        );
        let top = shown(CalendarDisplayOptions::SHOW_HEADING, metrics.header_height)
            + shown(
                CalendarDisplayOptions::SHOW_DAY_NAMES,
                metrics.day_names_height,
            )
            + u64::from(metrics.padding_top)
            + u64::from(metrics.inner_border);
        let right = left + u64::from(metrics.day_width) * CALENDAR_COLUMNS as u64;
        let bottom = top + u64::from(metrics.row_height) * CALENDAR_ROWS as u64;
        if metrics.day_width == 0
            || metrics.row_height == 0
            || right > u64::from(bounds.width())
            || bottom > u64::from(bounds.height())
            || i32::try_from(bounds.x()).is_err()
            || i32::try_from(bounds.y()).is_err()
            || i32::try_from(bounds.right()).is_err()
            || i32::try_from(bounds.bottom()).is_err()
        {
            return Err(CalendarError::InvalidGeometry);
        }
        let mut cells = [PixelRect::new(bounds.x(), bounds.y(), 0, 0)?; CALENDAR_CELLS];
        for (index, rect) in cells.iter_mut().enumerate() {
            let column = index % CALENDAR_COLUMNS;
            let column = if rtl {
                CALENDAR_COLUMNS - 1 - column
            } else {
                column
            };
            let row = index / CALENDAR_COLUMNS;
            let x = bounds.x() + left as i64 + column as i64 * i64::from(metrics.day_width);
            let y = bounds.y() + top as i64 + row as i64 * i64::from(metrics.row_height);
            *rect = PixelRect::new(x, y, metrics.day_width, metrics.row_height)?;
        }
        Ok(CalendarGeometry {
            bounds,
            metrics,
            rtl,
            cells,
        })
    }

    /// Caller-resolved press of a cell: adjacent-month presses navigate, then select the
    /// original day number. A double click emits only for current-month cells.
    pub fn press_cell(&self, index: usize, double_click: bool) -> Result<(), CalendarError> {
        self.inner.widget.ensure_interactive()?;
        let cell = self.cell(index)?;
        if self.ignores_cell_press(index) {
            return Ok(());
        }
        if double_click {
            if cell.relation == CalendarMonthRelation::Current {
                self.event(CalendarEventKind::DaySelectedDoubleClick);
            }
            return Ok(());
        }
        self.select_and_focus_cell(cell)
    }

    // GTK ignores a press on an adjacent-month cell, focus included, under NO_MONTH_CHANGE.
    fn ignores_cell_press(&self, index: usize) -> bool {
        self.cell(index).is_ok_and(|cell| {
            cell.relation != CalendarMonthRelation::Current
                && self
                    .display_options()
                    .contains(CalendarDisplayOptions::NO_MONTH_CHANGE)
        })
    }

    /// Caller-routed GTK key press. Plain arrows clamp at the grid edge; returns whether the
    /// key was handled, which arrows always are and Space is only with a focused cell.
    pub fn key_action(
        &self,
        action: CalendarKeyAction,
        control: bool,
        direction: WidgetLayoutDirection,
    ) -> Result<bool, CalendarError> {
        self.inner.widget.ensure_interactive()?;
        self.routed_key(action, control, direction)
    }

    // gtk_calendar_key_press: a delivered key needs a live widget only; GTK navigates a hidden
    // (realized) calendar too.
    fn routed_key(
        &self,
        action: CalendarKeyAction,
        control: bool,
        direction: WidgetLayoutDirection,
    ) -> Result<bool, CalendarError> {
        let focus = self.focus_cell();
        if action == CalendarKeyAction::Space {
            let Some(index) = focus else {
                return Ok(false);
            };
            self.select_and_focus_cell(self.cell(index)?)?;
        } else if control {
            self.navigation(match action {
                CalendarKeyAction::Left => CalendarNavigation::PreviousMonth,
                CalendarKeyAction::Right => CalendarNavigation::NextMonth,
                CalendarKeyAction::Up => CalendarNavigation::PreviousYear,
                _ => CalendarNavigation::NextYear,
            })?;
        } else {
            let mut next = self.snapshot();
            next.focus_cell = Some(move_focus_cell(focus, action, direction));
            self.commit(next, CalendarChangeKind::FocusCell)?;
        }
        Ok(true)
    }

    fn cell(&self, index: usize) -> Result<CalendarDayCell, CalendarError> {
        self.inner
            .state
            .borrow()
            .cells
            .get(index)
            .copied()
            .ok_or(CalendarError::InvalidCell)
    }

    /// Port of calendar_select_and_focus_day after navigating to the cell's month.
    fn select_and_focus_cell(&self, cell: CalendarDayCell) -> Result<(), CalendarError> {
        match cell.relation {
            CalendarMonthRelation::Previous => {
                self.navigate_month(CalendarNavigation::PreviousMonth, false)?
            }
            CalendarMonthRelation::Next => {
                self.navigate_month(CalendarNavigation::NextMonth, false)?
            }
            CalendarMonthRelation::Current => {}
        }
        let mut next = self.snapshot();
        if let Some(index) = next.cells.iter().position(|candidate| {
            candidate.relation == CalendarMonthRelation::Current && candidate.day == cell.day
        }) {
            next.focus_cell = Some(index);
        }
        self.commit(next, CalendarChangeKind::FocusCell)?;
        self.select_day(cell.day)
    }
}

fn validate_date(date: CalendarDate) -> Result<(), CalendarError> {
    if !(1..=MAX_CALENDAR_YEAR).contains(&date.year) {
        return Err(CalendarError::YearOutOfRange(date.year));
    }
    if date.month >= MONTHS_PER_YEAR {
        return Err(CalendarError::MonthOutOfRange(date.month));
    }
    if date.day > MAX_DAY {
        return Err(CalendarError::DayOutOfRange(date.day));
    }
    Ok(())
}

fn leap(year: u32) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

fn days_in_month(year: u32, month: u32) -> u32 {
    MONTH_LENGTHS[month as usize] + u32::from(month == 1 && leap(year))
}

/// Move one month from a valid date; year 0 or 10000 is left for validate_date to refuse.
fn step_month(mut date: CalendarDate, forward: bool) -> CalendarDate {
    match (forward, date.month) {
        (false, 0) => {
            date.month = MONTHS_PER_YEAR - 1;
            date.year -= 1;
        }
        (false, _) => date.month -= 1,
        (true, month) if month == MONTHS_PER_YEAR - 1 => {
            date.month = 0;
            date.year += 1;
        }
        (true, _) => date.month += 1,
    }
    date
}

fn first_weekday(year: u32, month: u32) -> u32 {
    let previous = year - 1;
    let mut days = previous * 365 + previous / 4 - previous / 100 + previous / 400;
    for index in 0..month {
        days += days_in_month(year, index);
    }
    (days + 1) % CALENDAR_COLUMNS as u32
}

fn compute_cells(
    date: CalendarDate,
    week_start: u32,
    marks: u32,
) -> [CalendarDayCell; CALENDAR_CELLS] {
    let columns = CALENDAR_COLUMNS as u32;
    let mut first = (first_weekday(date.year, date.month) + columns - week_start) % columns;
    if first == 0 {
        first = columns;
    }
    let previous_length = if date.month == 0 {
        MAX_DAY
    } else {
        days_in_month(date.year, date.month - 1)
    };
    let length = days_in_month(date.year, date.month);
    std::array::from_fn(|index| {
        let offset = index as u32;
        let (day, relation) = if offset < first {
            (
                previous_length - first + offset + 1,
                CalendarMonthRelation::Previous,
            )
        } else if offset < first + length {
            (offset - first + 1, CalendarMonthRelation::Current)
        } else {
            (offset - first - length + 1, CalendarMonthRelation::Next)
        };
        let current = relation == CalendarMonthRelation::Current;
        CalendarDayCell {
            day,
            relation,
            selected: current && day == date.day,
            marked: current && marks & (1 << (day - 1)) != 0,
        }
    })
}

/// Caller-resolved font/style metrics in logical integer pixels, before fractional scale.
/// day_width/row_height are GTK private metrics, not derived from allocation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CalendarGridMetrics {
    pub day_width: u32,
    pub row_height: u32,
    pub header_height: u32,
    pub day_names_height: u32,
    pub week_width: u32,
    pub padding_left: u32,
    pub padding_top: u32,
    pub inner_border: u32,
    pub x_separator: u32,
}

/// Day geometry: cells stay logical row-major while rectangle columns reverse for RTL.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CalendarGeometry {
    pub bounds: PixelRect,
    pub metrics: CalendarGridMetrics,
    pub rtl: bool,
    pub cells: [PixelRect; CALENDAR_CELLS],
}

impl CalendarGeometry {
    /// Half-open day hit; gaps/headings are excluded. Returns a row-major index.
    pub fn cell_at(&self, x: i64, y: i64) -> Option<usize> {
        self.cells.iter().position(|rect| {
            x >= rect.x() && x < rect.right() && y >= rect.y() && y < rect.bottom()
        })
    }
}

fn move_focus_cell(
    focus: Option<usize>,
    action: CalendarKeyAction,
    direction: WidgetLayoutDirection,
) -> usize {
    let backwards =
        (action == CalendarKeyAction::Left) != (direction == WidgetLayoutDirection::RightToLeft);
    let last = CALENDAR_CELLS - 1;
    match (focus, action) {
        (None, CalendarKeyAction::Left | CalendarKeyAction::Right) => {
            if backwards {
                last
            } else {
                0
            }
        }
        (None, CalendarKeyAction::Up) => last,
        (None, _) => 0,
        (Some(index), CalendarKeyAction::Left | CalendarKeyAction::Right) => {
            if backwards {
                index.saturating_sub(1)
            } else {
                (index + 1).min(last)
            }
        }
        (Some(index), CalendarKeyAction::Up) if index >= CALENDAR_COLUMNS => {
            index - CALENDAR_COLUMNS
        }
        (Some(index), CalendarKeyAction::Down) if index < CALENDAR_CELLS - CALENDAR_COLUMNS => {
            index + CALENDAR_COLUMNS
        }
        (Some(index), _) => index,
    }
}

fn detail_date(date: CalendarDate, cell: CalendarDayCell) -> Result<CalendarDate, CalendarError> {
    let mut date = match cell.relation {
        CalendarMonthRelation::Previous => step_month(date, false),
        CalendarMonthRelation::Next => step_month(date, true),
        CalendarMonthRelation::Current => date,
    };
    date.day = cell.day;
    validate_date(date)?;
    Ok(date)
}

const CALENDAR_VIEW_CLASS: &str = "view";
const CALENDAR_HEADER_CLASS: &str = "header";
const CALENDAR_BUTTON_CLASS: &str = "button";
const CALENDAR_HIGHLIGHT_CLASS: &str = "highlight";
const CALENDAR_DAY_NUMBER_CLASS: &str = "day-number";
const CALENDAR_DAY_NAME_CLASS: &str = "day-name";
const CALENDAR_WEEK_NUMBER_CLASS: &str = "week-number";
/// GtkCalendar style properties and their GTK defaults, registered with the class metadata.
pub(crate) const CALENDAR_INNER_BORDER_PROPERTY: &str = "inner-border";
pub(crate) const CALENDAR_VERTICAL_SEPARATION_PROPERTY: &str = "vertical-separation";
pub(crate) const CALENDAR_HORIZONTAL_SEPARATION_PROPERTY: &str = "horizontal-separation";
pub(crate) const DEFAULT_CALENDAR_INNER_BORDER: i32 = 4;
pub(crate) const DEFAULT_CALENDAR_SEPARATION: i32 = 4;

/// GTK "year measurement template" and the 0, 11, .., 88 digit samples.
const CALENDAR_YEAR_TEMPLATE: &str = "2000";
const CALENDAR_YEAR_TEMPLATE_CONTEXT: &str = "year measurement template";
const CALENDAR_YEAR_FORMAT_CONTEXT: &str = "calendar year format";
const CALENDAR_YEAR_FORMAT: &str = "%Y";
const CALENDAR_DAY_DIGITS_CONTEXT: &str = "calendar:day:digits";
const CALENDAR_WEEK_DIGITS_CONTEXT: &str = "calendar:week:digits";
const CALENDAR_DIGITS_FORMAT: &str = "%d";
const CALENDAR_MONTH_YEAR_ORDER: &str = "calendar:MY";
const CALENDAR_YEAR_MONTH_ORDER: &str = "calendar:YM";
const CALENDAR_DIGIT_SAMPLES: i64 = 9;
const CALENDAR_DIGIT_SAMPLE_STEP: i64 = 11;
const CALENDAR_LABEL_EXTRA_WIDTH: i64 = 8;
const CALENDAR_ARROW_WIDTH: i64 = 10;
const CALENDAR_HEADER_INSET: i64 = 3;
const CALENDAR_HEADER_GAP_COUNT: i64 = 3;
const CALENDAR_ARROW_HEIGHT_TRIM: i64 = 7;
const CALENDAR_ARROW_COUNT: usize = 4;
const CALENDAR_ARROW_GLYPH_SIZE: i64 = 8;
/// GTK arrow order: year left, year right, month left, month right.
const CALENDAR_ARROW_ACTIONS: [CalendarNavigation; CALENDAR_ARROW_COUNT] = [
    CalendarNavigation::PreviousYear,
    CalendarNavigation::NextYear,
    CalendarNavigation::PreviousMonth,
    CalendarNavigation::NextMonth,
];
const CALENDAR_HALF: i64 = 2;
/// Pango small markup scale used for detail text.
const CALENDAR_DETAIL_FONT_SCALE: f64 = 1.0 / 1.2;
const CALENDAR_DETAIL_WIDTH_SAMPLE: &str = "m";
const CALENDAR_DETAIL_RULE_INSET: i64 = 2;
const CALENDAR_DETAIL_RULE_GAP: i64 = 2;
const CALENDAR_DETAIL_RULE_WIDTH: i64 = 1;
const CALENDAR_BOLD_OFFSET: i64 = 1;
const CALENDAR_TIMEOUT_INITIAL_MS: u64 = 500;
const CALENDAR_TIMEOUT_REPEAT_MS: u64 = 50;
const CALENDAR_SCROLL_DELAY_FACTOR: u64 = 5;
const CALENDAR_PRIMARY_BUTTON: u32 = 1;
const ISO_THURSDAY: u32 = 4;
const ISO_SUNDAY: u32 = 7;
const BASE_WEEKS_PER_YEAR: u32 = 52;
const DAYS_PER_COMMON_YEAR: i64 = 365;
const LEAP_CYCLE: i64 = 4;
const CENTURY: i64 = 100;
const GREGORIAN_CYCLE: i64 = 400;
const CALENDAR_MAIN_EVENTS: GdkEventMask = GdkEventMask::SCROLL
    .union(GdkEventMask::BUTTON_PRESS)
    .union(GdkEventMask::BUTTON_RELEASE)
    .union(GdkEventMask::POINTER_MOTION)
    .union(GdkEventMask::LEAVE_NOTIFY);
const CALENDAR_ARROW_EVENTS: GdkEventMask = GdkEventMask::BUTTON_PRESS
    .union(GdkEventMask::BUTTON_RELEASE)
    .union(GdkEventMask::ENTER_NOTIFY)
    .union(GdkEventMask::LEAVE_NOTIFY);

/// The gtk30 translations gtk_calendar_init and its size request read: header order, the year
/// measurement template and strftime format, and the printf formats of day and week numbers.
struct CalendarFormats {
    year_before: bool,
    year_template: String,
    year_format: String,
    day_digits: String,
    week_digits: String,
}

impl CalendarFormats {
    fn translated() -> Self {
        let translations = TranslationContext::new();
        let domain = Some(GTK_COMPAT_TRANSLATION_DOMAIN);
        let with_context = |context: &str, message: &str| {
            translations
                .translate_with_context(domain, context, message)
                .unwrap_or_else(|_| message.to_owned())
        };
        let order = translations
            .translate(domain, CALENDAR_MONTH_YEAR_ORDER)
            .unwrap_or_else(|_| CALENDAR_MONTH_YEAR_ORDER.to_owned());
        Self {
            year_before: order == CALENDAR_YEAR_MONTH_ORDER,
            year_template: with_context(CALENDAR_YEAR_TEMPLATE_CONTEXT, CALENDAR_YEAR_TEMPLATE),
            year_format: with_context(CALENDAR_YEAR_FORMAT_CONTEXT, CALENDAR_YEAR_FORMAT),
            day_digits: with_context(CALENDAR_DAY_DIGITS_CONTEXT, CALENDAR_DIGITS_FORMAT),
            week_digits: with_context(CALENDAR_WEEK_DIGITS_CONTEXT, CALENDAR_DIGITS_FORMAT),
        }
    }
}

// g_snprintf of one integer through a translated %d format: flags, width and literal text are
// honoured; the glibc I flag (locale outdigits) prints ASCII digits.
fn format_number(format: &str, value: i64) -> String {
    let mut output = String::new();
    let mut chars = format.chars().peekable();
    while let Some(character) = chars.next() {
        if character != '%' {
            output.push(character);
            continue;
        }
        if chars.next_if_eq(&'%').is_some() {
            output.push('%');
            continue;
        }
        let (mut left, mut zero, mut sign) = (false, false, None);
        while let Some(flag) =
            chars.next_if(|flag| matches!(flag, '-' | '0' | '+' | ' ' | 'I' | '\''))
        {
            match flag {
                '-' => left = true,
                '0' => zero = true,
                '+' => sign = Some('+'),
                ' ' if sign.is_none() => sign = Some(' '),
                _ => {}
            }
        }
        let mut width = 0usize;
        while let Some(digit) = chars.next_if(char::is_ascii_digit) {
            width = width * 10 + digit.to_digit(10).unwrap_or(0) as usize;
        }
        if chars
            .next_if(|conversion| matches!(conversion, 'd' | 'i' | 'u'))
            .is_none()
        {
            output.push('%');
            continue;
        }
        let mut number = value.unsigned_abs().to_string();
        if value < 0 {
            number.insert(0, '-');
        } else if let Some(sign) = sign {
            number.insert(0, sign);
        }
        let padding = width.saturating_sub(number.chars().count());
        if left {
            output.push_str(&number);
            output.extend(std::iter::repeat_n(' ', padding));
        } else if zero {
            let digits_at = usize::from(!number.starts_with(|c: char| c.is_ascii_digit()));
            output.push_str(&number[..digits_at]);
            output.extend(std::iter::repeat_n('0', padding));
            output.push_str(&number[digits_at..]);
        } else {
            output.extend(std::iter::repeat_n(' ', padding));
            output.push_str(&number);
        }
    }
    output
}

fn drag_error(error: impl fmt::Debug) -> CalendarError {
    CalendarError::Drag(format!("{error:?}"))
}

fn render_error(error: impl fmt::Debug) -> CalendarError {
    CalendarError::Render(format!("{error:?}"))
}

fn native_error(error: impl fmt::Debug) -> CalendarError {
    CalendarError::Native(format!("{error:?}"))
}

fn logical_pixels(value: f64) -> Result<i64, CalendarError> {
    if value.is_finite() && value.abs() <= f64::from(crate::layout::MAX_PIXEL_COUNT) {
        Ok(value as i64)
    } else {
        Err(CalendarError::InvalidGeometry)
    }
}

fn path_state(widget: &WidgetState) -> WidgetPathState {
    WidgetPathState::from_bits(widget.get_state_flags().bits()).unwrap_or_default()
}

fn with_state(base: WidgetPathState, flag: WidgetPathState, set: bool) -> WidgetPathState {
    let bits = if set {
        base.bits() | flag.bits()
    } else {
        base.bits() & !flag.bits()
    };
    WidgetPathState::from_bits(bits).unwrap_or(base)
}

// Run a body against the context with temporary classes; save/restore keep it silent.
fn styled<T>(
    style: &StyleContext,
    classes: &[&str],
    body: impl FnOnce() -> Result<T, CalendarError>,
) -> Result<T, CalendarError> {
    style.save();
    let result = classes
        .iter()
        .try_for_each(|class| style.add_class(class).map_err(render_error))
        .and_then(|()| body());
    let restored = style.restore().map_err(render_error);
    let value = result?;
    restored?;
    Ok(value)
}

fn component_padding(
    style: &StyleContext,
    state: WidgetPathState,
    class: &str,
) -> Result<CalendarInsets, CalendarError> {
    let classes: &[&str] = if class.is_empty() { &[] } else { &[class] };
    styled(style, classes, || {
        style
            .get_padding(state)
            .map(CalendarInsets::from)
            .map_err(render_error)
    })
}

/// Plain detail text: markup is parsed and its attributes are not applied.
fn detail_text(markup: &str) -> String {
    crate::text_markup::TextMarkup::parse(markup)
        .map(crate::text_markup::TextMarkup::into_text)
        .unwrap_or_else(|_| markup.to_owned())
}

fn leap_year(year: i64) -> bool {
    year % LEAP_CYCLE == 0 && (year % CENTURY != 0 || year % GREGORIAN_CYCLE == 0)
}

fn month_length(year: i64, month: u32) -> i64 {
    i64::from(MONTH_LENGTHS[month as usize]) + i64::from(month == 1 && leap_year(year))
}

// Days from January 1 of the given proleptic year to the date, zero-based.
fn ordinal_day(year: i64, month: u32, day: u32) -> i64 {
    (0..month)
        .map(|index| month_length(year, index))
        .sum::<i64>()
        + i64::from(day)
        - 1
}

/// ISO weekday, Monday 1 through Sunday 7, for any proleptic Gregorian year.
fn iso_weekday(year: i64, month: u32, day: u32) -> u32 {
    let previous = year - 1;
    let days = previous * DAYS_PER_COMMON_YEAR + previous.div_euclid(LEAP_CYCLE)
        - previous.div_euclid(CENTURY)
        + previous.div_euclid(GREGORIAN_CYCLE)
        + ordinal_day(year, month, day);
    let sunday_zero = (days + 1).rem_euclid(CALENDAR_COLUMNS as i64) as u32;
    if sunday_zero == 0 {
        ISO_SUNDAY
    } else {
        sunday_zero
    }
}

fn weeks_in_year(year: i64) -> u32 {
    let long = iso_weekday(year, 0, 1) == ISO_THURSDAY
        || iso_weekday(year, MONTHS_PER_YEAR - 1, MAX_DAY) == ISO_THURSDAY;
    BASE_WEEKS_PER_YEAR + u32::from(long)
}

/// GTK week_of_year: week zero belongs to the previous year's last week.
fn calendar_week_number(date: CalendarDate) -> u32 {
    let year = i64::from(date.year);
    let first = i64::from(iso_weekday(year, 0, 1)) - 1;
    let week = (ordinal_day(year, date.month, date.day) + first) / CALENDAR_COLUMNS as i64
        + i64::from(first < i64::from(ISO_THURSDAY));
    if week == 0 {
        weeks_in_year(year - 1)
    } else {
        week as u32
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct CalendarInsets {
    left: i64,
    right: i64,
    top: i64,
    bottom: i64,
}

impl From<crate::widget_layout::Border> for CalendarInsets {
    fn from(border: crate::widget_layout::Border) -> Self {
        Self {
            left: border.left.into(),
            right: border.right.into(),
            top: border.top.into(),
            bottom: border.bottom.into(),
        }
    }
}

/// Allocation-relative logical rectangle.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct CalendarRect {
    x: i64,
    y: i64,
    width: i64,
    height: i64,
}

impl CalendarRect {
    fn contains(self, x: i64, y: i64) -> bool {
        x >= self.x && x < self.x + self.width && y >= self.y && y < self.y + self.height
    }

    fn gdk(self, origin: GdkRectangle) -> GdkRectangle {
        let clamp = |value: i64| value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        GdkRectangle {
            x: clamp(i64::from(origin.x) + self.x),
            y: clamp(i64::from(origin.y) + self.y),
            width: clamp(self.width.max(1)),
            height: clamp(self.height.max(1)),
        }
    }
}

/// gtk_calendar_size_request private metrics in logical pixels. Day digit extents use ink
/// relative to the layout top; day-name extents use the line's logical ascent and descent.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct CalendarRequest {
    padding: CalendarInsets,
    day_padding: CalendarInsets,
    day_name_padding: CalendarInsets,
    week_padding: CalendarInsets,
    inner_border: i64,
    xsep: i64,
    ysep: i64,
    max_month_width: i64,
    max_year_width: i64,
    header_h: i64,
    day_name_h: i64,
    main_h: i64,
    min_day_width: i64,
    max_day_char_descent: i64,
    max_week_char_width: i64,
    width: i64,
    height: i64,
}

/// Request metrics plus the allocation-derived day and week column widths.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct CalendarLayout {
    request: CalendarRequest,
    day_width: i64,
    week_width: i64,
    width: i64,
    height: i64,
}

impl CalendarLayout {
    fn row_height(&self, display: CalendarDisplayOptions) -> i64 {
        let margin = if display.contains(CalendarDisplayOptions::SHOW_DAY_NAMES) {
            self.request.ysep
        } else {
            0
        };
        (self.request.main_h - margin) / CALENDAR_ROWS as i64
    }

    // GTK top_y_for_row anchors the rows above the bottom edge, inset by top padding.
    fn top_y_for_row(&self, display: CalendarDisplayOptions, row: usize) -> i64 {
        let request = &self.request;
        self.height
            - request.padding.top
            - request.inner_border
            - (CALENDAR_ROWS - row) as i64 * self.row_height(display)
    }

    // GTK left_x_for_column: RTL mirrors the column and drops the week column and padding.
    fn left_x_for_column(&self, display: CalendarDisplayOptions, column: usize, rtl: bool) -> i64 {
        let request = &self.request;
        let (column, week) = if rtl {
            (CALENDAR_COLUMNS - 1 - column, 0)
        } else {
            (
                column,
                self.week_width + request.padding.left + request.inner_border,
            )
        };
        let separator = if display.contains(CalendarDisplayOptions::SHOW_WEEK_NUMBERS) {
            request.xsep
        } else {
            0
        };
        week + separator + self.day_width * column as i64
    }

    fn day_rect(&self, display: CalendarDisplayOptions, rtl: bool, index: usize) -> CalendarRect {
        CalendarRect {
            x: self.left_x_for_column(display, index % CALENDAR_COLUMNS, rtl),
            y: self.top_y_for_row(display, index / CALENDAR_COLUMNS),
            width: self.day_width,
            height: self.row_height(display),
        }
    }

    fn cell_at(&self, display: CalendarDisplayOptions, rtl: bool, x: i64, y: i64) -> Option<usize> {
        let height = self.row_height(display);
        let row = (0..CALENDAR_ROWS).find(|row| {
            let top = self.top_y_for_row(display, *row);
            y >= top && y < top + height
        })?;
        let column = (0..CALENDAR_COLUMNS).find(|column| {
            let left = self.left_x_for_column(display, *column, rtl);
            x >= left && x < left + self.day_width
        })?;
        Some(row * CALENDAR_COLUMNS + column)
    }

    // GTK calendar_arrow_rectangle for a header with the year on the left or right.
    fn arrow_rect(&self, year_left: bool, arrow: usize) -> CalendarRect {
        let request = &self.request;
        let inner = self.width - request.padding.left - request.padding.right;
        let wide = |label: i64| inner - (CALENDAR_HEADER_INSET + 2 * CALENDAR_ARROW_WIDTH + label);
        let far = inner - CALENDAR_HEADER_INSET - CALENDAR_ARROW_WIDTH;
        let x = match (arrow, year_left) {
            (0, true) | (2, false) => CALENDAR_HEADER_INSET,
            (0, false) => wide(request.max_year_width),
            (1, true) => CALENDAR_ARROW_WIDTH + request.max_year_width,
            (2, true) => wide(request.max_month_width),
            (3, false) => CALENDAR_ARROW_WIDTH + request.max_month_width,
            _ => far,
        };
        CalendarRect {
            x: x + request.padding.left,
            y: CALENDAR_HEADER_INSET + request.padding.top,
            width: CALENDAR_ARROW_WIDTH,
            height: request.header_h - CALENDAR_ARROW_HEIGHT_TRIM,
        }
    }

    fn main_rect(&self) -> CalendarRect {
        let request = &self.request;
        let left = request.padding.left + request.inner_border;
        CalendarRect {
            x: left,
            y: request.header_h + request.day_name_h + request.padding.top + request.inner_border,
            width: self.width - left - request.padding.right - request.inner_border,
            height: request.main_h,
        }
    }
}

/// Logical extents of a shaped layout built at the origin; ink is relative to the layout top.
#[derive(Clone, Copy, Debug)]
struct CalendarTextExtents {
    width: i64,
    height: i64,
    stride: i64,
    ink_top: i64,
    ink_bottom: i64,
    ascent: i64,
    descent: i64,
}

/// The widget font resolved through its style context, font map and label services.
struct CalendarText {
    services: Rc<LabelRenderServices>,
    font: Arc<crate::font::Font>,
    size: f64,
}

impl CalendarText {
    fn resolve(
        widget: &WidgetState,
        style: &StyleContext,
        state: WidgetPathState,
    ) -> Result<Self, CalendarError> {
        let missing = |what: &str| CalendarError::Render(format!("missing {what}"));
        let services = widget
            .effective_label_render_services()?
            .ok_or_else(|| missing("label render services"))?;
        let map = widget
            .effective_font_map()?
            .ok_or_else(|| missing("font map"))?;
        let description = style
            .get_font_for_render(state)
            .map_err(render_error)?
            .ok_or_else(|| missing("font description"))?;
        let size = f64::from(description.size) / f64::from(crate::text_attributes::TEXT_FONT_SCALE);
        if !description.absolute_size || !size.is_finite() || size <= 0.0 {
            return Err(missing("absolute font size"));
        }
        let font = map.resolve(&description).map_err(render_error)?.font();
        Ok(Self {
            services,
            font,
            size,
        })
    }

    fn shaped(
        &self,
        text: &str,
        size: f64,
        wrap_width: Option<i64>,
    ) -> Result<(ShapedTextLayout, CalendarTextExtents), CalendarError> {
        let origin = PathPoint::new(0.0, 0.0).map_err(render_error)?;
        let width = wrap_width.map_or(f64::from(crate::layout::MAX_PIXEL_COUNT), |width| {
            width.max(0) as f64
        });
        let mut options = ShapedTextLayoutOptions::new(
            origin,
            width,
            size,
            crate::text_run::TextShapeDirection::LeftToRight,
        );
        options.missing_glyphs = self.services.missing_glyphs;
        if wrap_width.is_some() {
            options.wrap = ShapedTextWrapMode::WordCluster;
        }
        let layout = ShapedTextLayout::from_text_clipped(
            self.font.clone(),
            text,
            options,
            &self.services.shaping,
        )
        .map_err(render_error)?;
        let mut ink: Option<crate::vector_path::PathBounds> = None;
        for line in layout.lines() {
            if let Some(bounds) = line.run().ink_bounds().map_err(render_error)? {
                ink = Some(ink.map_or(bounds, |ink| ink.union(bounds)));
            }
        }
        let width = layout
            .lines()
            .iter()
            .map(|line| line.width())
            .fold(0.0, f64::max);
        let metrics = layout.line_metrics();
        let extents = CalendarTextExtents {
            width: logical_pixels(width.ceil())?,
            height: logical_pixels(layout.height().ceil())?,
            stride: logical_pixels(layout.baseline_stride().ceil())?,
            ink_top: logical_pixels(ink.map_or(0.0, |ink| ink.minimum().y().floor()))?,
            ink_bottom: logical_pixels(ink.map_or(0.0, |ink| ink.maximum().y().ceil()))?,
            ascent: logical_pixels(metrics.ascent.ceil())?,
            descent: logical_pixels((-metrics.descent).ceil())?,
        };
        Ok((layout, extents))
    }
}

/// One draw pass: CSS primitives render through the live context and text uses its color.
struct CalendarPaint<'a> {
    style: StyleContext,
    host: CellRenderContext,
    clip: VectorClipRect,
    origin: GdkRectangle,
    text: &'a CalendarText,
    fills: Vec<VectorClippedPaintFill>,
}

impl CalendarPaint<'_> {
    fn pixel_rect(&self, rect: CalendarRect) -> Result<PixelRect, CalendarError> {
        let size = |value: i64| u32::try_from(value).map_err(|_| CalendarError::InvalidGeometry);
        Ok(PixelRect::new(
            i64::from(self.origin.x) + rect.x,
            i64::from(self.origin.y) + rect.y,
            size(rect.width)?,
            size(rect.height)?,
        )?)
    }

    fn css(
        &mut self,
        primitive: StylePrimitive,
        rect: CalendarRect,
        state: WidgetPathState,
        angle: f64,
    ) -> Result<(), CalendarError> {
        if rect.width <= 0 || rect.height <= 0 {
            return Ok(());
        }
        let mut request = StyleRenderRequest::new(self.host.clone(), self.pixel_rect(rect)?);
        request.context.state = state;
        request.clip = Some(self.clip);
        request.angle = angle;
        let paint = request
            .paint_default(primitive, Some(&self.style))
            .map_err(render_error)?;
        self.fills.extend(paint.clipped_fills);
        Ok(())
    }

    fn color(&self, state: WidgetPathState) -> Result<crate::color::ProfiledColor, CalendarError> {
        Ok(self
            .style
            .computed_for_state(state)
            .map_err(render_error)?
            .color)
    }

    fn place(
        &mut self,
        layout: ShapedTextLayout,
        x: i64,
        y: i64,
        state: WidgetPathState,
        max_lines: Option<usize>,
    ) -> Result<(), CalendarError> {
        let color = self.color(state)?;
        let origin = PathPoint::new(
            (i64::from(self.origin.x) + x) as f64,
            (i64::from(self.origin.y) + y) as f64,
        )
        .map_err(render_error)?;
        let layout = layout.positioned(origin).map_err(render_error)?;
        let lines = max_lines.unwrap_or(layout.lines().len());
        for line in layout.lines().iter().take(lines) {
            let fills = line
                .run()
                .vector_fills(self.text.services.flatten, color)
                .map_err(render_error)?;
            self.fills.extend(
                fills
                    .into_iter()
                    .map(|fill| fill.with_clip(self.clip).into()),
            );
        }
        Ok(())
    }

    fn rule(&mut self, rect: CalendarRect, state: WidgetPathState) -> Result<(), CalendarError> {
        if rect.width <= 0 || rect.height <= 0 {
            return Ok(());
        }
        let color = self.color(state)?;
        let fill = crate::widget_paint::rectangle_fill(
            self.pixel_rect(rect)?,
            color,
            self.text.services.flatten,
        )
        .map_err(render_error)?;
        self.fills.push(fill.with_clip(self.clip).into());
        Ok(())
    }
}

fn create_input_window(
    widget: &WidgetState,
    geometry: GdkRectangle,
    events: GdkEventMask,
) -> Result<GdkWindow, WidgetNativeError> {
    let parent = widget
        .get_parent_window()?
        .ok_or(WidgetNativeError::MissingWindow)?;
    let events = widget.get_events().union(events);
    let backend = parent.native_display();
    let created = backend
        .worker()
        .wait_native(backend.create_child_logical(&parent, geometry, events, true))
        .map_err(GdkWindowError::Worker)??;
    widget.register_window(created.window.clone())?;
    Ok(created.window)
}

fn destroy_window_now(widget: &WidgetState, window: &GdkWindow) -> Result<(), WidgetNativeError> {
    if widget.owns_registered_window(window) {
        widget.unregister_window(window)?;
    }
    window
        .native_display()
        .worker()
        .wait_native(window.destroy())
        .map_err(GdkWindowError::Worker)??;
    Ok(())
}

fn show_window_now(window: &GdkWindow) -> Result<(), WidgetNativeError> {
    window
        .native_display()
        .worker()
        .wait_native(window.show())
        .map_err(GdkWindowError::Worker)??;
    Ok(())
}

fn move_window(window: &GdkWindow, geometry: GdkRectangle) -> Result<(), WidgetNativeError> {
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

impl Calendar {
    /// Take the latest failure retained from class measurement, drawing or input handling.
    pub fn take_class_error(&self) -> Option<CalendarError> {
        self.inner.class_error.borrow_mut().take()
    }

    fn retain(&self, result: Result<(), CalendarError>) {
        if let Err(error) = result {
            self.inner.class_error.replace(Some(error));
        }
    }

    /// Whether the GTK arrow windows exist: a shown heading that allows month changes.
    pub fn arrows_active(&self) -> bool {
        let display = self.display_options();
        display.contains(CalendarDisplayOptions::SHOW_HEADING)
            && !display.contains(CalendarDisplayOptions::NO_MONTH_CHANGE)
    }

    /// The input-only window over the day grid while realized.
    pub fn main_window(&self) -> Option<GdkWindow> {
        self.inner.main_window.borrow().clone()
    }

    /// Input-only arrow windows in GTK order while realized and arrows_active.
    pub fn arrow_windows(&self) -> Vec<GdkWindow> {
        self.inner.arrow_windows.borrow().clone()
    }

    /// Arrow currently repeating its action from a held primary button.
    pub fn spinning_arrow(&self) -> Option<CalendarNavigation> {
        self.inner
            .timer
            .borrow()
            .as_ref()
            .and(self.inner.click_child.get())
            .map(|arrow| CALENDAR_ARROW_ACTIONS[arrow])
    }

    fn style_number(&self, name: &str) -> Result<i64, CalendarError> {
        match self
            .widget()
            .style_get_property(name)
            .map_err(render_error)?
        {
            crate::style_values::StyleValue::Number(value)
                if value.is_finite() && value.abs() <= f64::from(i32::MAX) =>
            {
                Ok(value as i64)
            }
            value => Err(render_error(value)),
        }
    }

    /// Port of gtk_calendar_size_request over the widget font and CSS component paddings.
    fn measure_request(&self) -> Result<CalendarRequest, CalendarError> {
        let widget = self.widget();
        let style = widget.get_style_context().map_err(render_error)?;
        let state = path_state(&widget);
        let padding = component_padding(&style, state, "")?;
        let day_padding = component_padding(&style, state, CALENDAR_DAY_NUMBER_CLASS)?;
        let day_name_padding = component_padding(&style, state, CALENDAR_DAY_NAME_CLASS)?;
        let week_padding = component_padding(&style, state, CALENDAR_WEEK_NUMBER_CLASS)?;
        let inner_border = self.style_number(CALENDAR_INNER_BORDER_PROPERTY)?;
        let ysep = self.style_number(CALENDAR_VERTICAL_SEPARATION_PROPERTY)?;
        let xsep = self.style_number(CALENDAR_HORIZONTAL_SEPARATION_PROPERTY)?;
        let text = CalendarText::resolve(&widget, &style, state)?;
        let snapshot = self.snapshot();
        let display = snapshot.display;
        let (mut max_month_width, mut max_year_width, mut max_header_height) = (0, 0, 0);
        if display.contains(CalendarDisplayOptions::SHOW_HEADING) {
            for name in &self.inner.locale.standalone_months {
                let (_, extents) = text.shaped(name, text.size, None)?;
                max_month_width = max_month_width.max(extents.width + CALENDAR_LABEL_EXTRA_WIDTH);
                max_header_height = max_header_height.max(extents.height);
            }
            let template = &self.inner.formats.year_template;
            let (_, extents) = text.shaped(template, text.size, None)?;
            max_year_width = extents.width + CALENDAR_LABEL_EXTRA_WIDTH;
            max_header_height = max_header_height.max(extents.height);
        }
        let arrows = if display.contains(CalendarDisplayOptions::NO_MONTH_CHANGE) {
            0
        } else {
            CALENDAR_ARROW_COUNT as i64 * CALENDAR_ARROW_WIDTH
        };
        let header_width = max_month_width
            + max_year_width
            + arrows
            + CALENDAR_HEADER_GAP_COUNT * CALENDAR_HEADER_INSET;
        let (mut min_day_width, mut day_ascent, mut day_descent) = (0, 0, 0);
        for sample in 0..CALENDAR_DIGIT_SAMPLES {
            let value = sample * CALENDAR_DIGIT_SAMPLE_STEP;
            let digits = format_number(&self.inner.formats.day_digits, value);
            let (_, extents) = text.shaped(&digits, text.size, None)?;
            min_day_width = min_day_width.max(extents.width);
            day_ascent = day_ascent.max(-extents.ink_top);
            day_descent = day_descent.max(extents.ink_bottom);
        }
        let (mut label_ascent, mut label_descent) = (0, 0);
        if display.contains(CalendarDisplayOptions::SHOW_DAY_NAMES) {
            for name in &self.inner.locale.abbreviated_days {
                let (_, extents) = text.shaped(name, text.size, None)?;
                min_day_width = min_day_width.max(extents.width);
                label_ascent = label_ascent.max(extents.ascent);
                label_descent = label_descent.max(extents.descent);
            }
        }
        let mut max_week_char_width = 0;
        if display.contains(CalendarDisplayOptions::SHOW_WEEK_NUMBERS) {
            for sample in 0..CALENDAR_DIGIT_SAMPLES {
                let value = sample * CALENDAR_DIGIT_SAMPLE_STEP;
                let digits = format_number(&self.inner.formats.week_digits, value);
                let (_, extents) = text.shaped(&digits, text.size, None)?;
                max_week_char_width = max_week_char_width.max(extents.width / CALENDAR_HALF);
            }
        }
        let mut max_detail_height = 0;
        let has_detail = self.inner.detail.borrow().is_some();
        if has_detail && display.contains(CalendarDisplayOptions::SHOW_DETAILS) {
            let small = text.size * CALENDAR_DETAIL_FONT_SCALE;
            let chars = i64::from(
                snapshot
                    .detail_width_chars
                    .clamp(0, MAX_CALENDAR_DETAIL_PROPERTY),
            );
            let rows = i64::from(
                snapshot
                    .detail_height_rows
                    .clamp(0, MAX_CALENDAR_DETAIL_PROPERTY),
            );
            if chars != 0 || rows != 0 {
                let sample = CALENDAR_DETAIL_WIDTH_SAMPLE.repeat(chars as usize);
                let (_, extents) = text.shaped(&sample, small, None)?;
                if chars != 0 {
                    min_day_width = min_day_width.max(extents.width);
                }
                if rows != 0 {
                    let height = extents.height + (rows - 1) * extents.stride;
                    max_detail_height = max_detail_height.max(height);
                }
            }
            if chars == 0 || rows == 0 {
                for index in 0..CALENDAR_CELLS {
                    let Some(detail) = self.query_detail(index).ok().flatten() else {
                        continue;
                    };
                    let wrap = (chars != 0).then_some(min_day_width);
                    let (_, extents) = text.shaped(&detail_text(&detail), small, wrap)?;
                    if chars == 0 {
                        min_day_width = min_day_width.max(extents.width);
                    }
                    if rows == 0 {
                        max_detail_height = max_detail_height.max(extents.height);
                    }
                }
            }
        }
        let week_extra = if max_week_char_width > 0 {
            max_week_char_width * CALENDAR_HALF
                + week_padding.left
                + week_padding.right
                + xsep * CALENDAR_HALF
        } else {
            0
        };
        let main_width = CALENDAR_COLUMNS as i64
            * (min_day_width + day_padding.left + day_padding.right)
            + week_extra;
        let width = header_width.max(main_width + inner_border * CALENDAR_HALF)
            + padding.left
            + padding.right;
        let header_h = if display.contains(CalendarDisplayOptions::SHOW_HEADING) {
            max_header_height + ysep * CALENDAR_HALF
        } else {
            0
        };
        let (day_name_h, calendar_margin) =
            if display.contains(CalendarDisplayOptions::SHOW_DAY_NAMES) {
                (
                    label_ascent + label_descent + day_name_padding.top + day_name_padding.bottom,
                    ysep,
                )
            } else {
                (0, 0)
            };
        let main_h = calendar_margin
            + CALENDAR_ROWS as i64
                * (day_ascent
                    + day_descent
                    + max_detail_height
                    + day_padding.top
                    + day_padding.bottom);
        let height = header_h
            + day_name_h
            + main_h
            + padding.top
            + padding.bottom
            + inner_border * CALENDAR_HALF;
        Ok(CalendarRequest {
            padding,
            day_padding,
            day_name_padding,
            week_padding,
            inner_border,
            xsep,
            ysep,
            max_month_width,
            max_year_width,
            header_h,
            day_name_h,
            main_h,
            min_day_width,
            max_day_char_descent: day_descent,
            max_week_char_width,
            width,
            height,
        })
    }

    /// Port of gtk_calendar_size_allocate's day and week column widths.
    fn allocate_layout(&self, width: i64, height: i64) -> Result<CalendarLayout, CalendarError> {
        let request = self.measure_request()?;
        let available = width
            - request.inner_border * CALENDAR_HALF
            - request.padding.left
            - request.padding.right;
        let columns = CALENDAR_COLUMNS as i64;
        let (day_width, week_width) = if self
            .display_options()
            .contains(CalendarDisplayOptions::SHOW_WEEK_NUMBERS)
        {
            let usable = available - request.xsep * CALENDAR_HALF;
            let divisor =
                columns * request.min_day_width + request.max_week_char_width * CALENDAR_HALF;
            let day = if divisor > 0 {
                request.min_day_width * usable / divisor
            } else {
                0
            };
            (day, usable - day * columns + request.xsep)
        } else {
            (available / columns, 0)
        };
        Ok(CalendarLayout {
            request,
            day_width: day_width.max(0),
            week_width: week_width.max(0),
            width,
            height,
        })
    }

    fn window_geometries(&self) -> (GdkRectangle, Vec<GdkRectangle>) {
        let allocation = self.widget().allocation();
        let rtl = self.widget().direction() == WidgetLayoutDirection::RightToLeft;
        let pending = CalendarRect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
        let layout = self.inner.layout.get();
        let main = layout.map_or(
            CalendarRect {
                width: allocation.width.into(),
                height: allocation.height.into(),
                ..pending
            },
            |layout| layout.main_rect(),
        );
        let arrows = if self.arrows_active() {
            (0..CALENDAR_ARROW_COUNT)
                .map(|arrow| {
                    layout
                        .map_or(pending, |layout| {
                            layout.arrow_rect(self.year_left(rtl), arrow)
                        })
                        .gdk(allocation)
                })
                .collect()
        } else {
            Vec::new()
        };
        (main.gdk(allocation), arrows)
    }

    fn realize_windows(&self) -> Result<(), WidgetNativeError> {
        let (main, _) = self.window_geometries();
        let window = create_input_window(&self.widget(), main, CALENDAR_MAIN_EVENTS)?;
        self.inner.main_window.replace(Some(window));
        self.realize_arrows()
    }

    // GTK calendar_realize_arrows: one input-only window per arrow rectangle.
    fn realize_arrows(&self) -> Result<(), WidgetNativeError> {
        if !self.arrows_active() || !self.inner.arrow_windows.borrow().is_empty() {
            return Ok(());
        }
        let widget = self.widget();
        let (_, arrows) = self.window_geometries();
        for geometry in arrows {
            let window = create_input_window(&widget, geometry, CALENDAR_ARROW_EVENTS)?;
            self.inner.arrow_windows.borrow_mut().push(window);
        }
        self.inner.arrow_prelight.set(0);
        Ok(())
    }

    /// Display changes on a realized widget create, map or destroy the arrow windows.
    fn sync_arrow_windows(&self) -> Result<(), CalendarError> {
        let widget = self.widget();
        if self.arrows_active() {
            if self.inner.arrow_windows.borrow().is_empty() {
                self.realize_arrows().map_err(native_error)?;
                if widget.get_mapped() {
                    for window in self.arrow_windows() {
                        show_window_now(&window).map_err(native_error)?;
                    }
                }
            }
            return Ok(());
        }
        self.stop_spinning();
        let retired = std::mem::take(&mut *self.inner.arrow_windows.borrow_mut());
        self.inner.arrow_prelight.set(0);
        for window in retired {
            destroy_window_now(&widget, &window).map_err(native_error)?;
        }
        Ok(())
    }

    fn configure_windows(&self) -> Result<(), WidgetNativeError> {
        let (main, arrows) = self.window_geometries();
        if let Some(window) = self.main_window() {
            move_window(&window, main)?;
        }
        for (window, geometry) in self.arrow_windows().iter().zip(arrows) {
            move_window(window, geometry)?;
        }
        Ok(())
    }

    // Translate event coordinates from the main window, an arrow window or the parent window
    // into allocation-relative coordinates; events without a native owner are already relative.
    fn event_point(&self, event: &GdkEvent) -> Option<(i64, i64, Option<usize>)> {
        let point = event.get_coords()?;
        let (x, y) = (
            logical_pixels(point.x.floor()).ok()?,
            logical_pixels(point.y.floor()).ok()?,
        );
        let Some(source) = event.get_native_window_owner() else {
            return Some((x, y, None));
        };
        let same = |window: &GdkWindow| window.shares_object_with(&source);
        let allocation = self.widget().allocation();
        let layout = self.inner.layout.get();
        let rtl = self.widget().direction() == WidgetLayoutDirection::RightToLeft;
        if self.main_window().is_some_and(|window| same(&window)) {
            let main = layout?.main_rect();
            return Some((x + main.x, y + main.y, None));
        }
        if let Some(arrow) = self.arrow_windows().iter().position(same) {
            let rect = layout?.arrow_rect(self.year_left(rtl), arrow);
            return Some((x + rect.x, y + rect.y, Some(arrow)));
        }
        Some((
            x - i64::from(allocation.x),
            y - i64::from(allocation.y),
            None,
        ))
    }

    fn arrow_at(&self, x: i64, y: i64) -> Option<usize> {
        if !self.arrows_active() {
            return None;
        }
        let layout = self.inner.layout.get()?;
        let rtl = self.widget().direction() == WidgetLayoutDirection::RightToLeft;
        let year_left = self.year_left(rtl);
        (0..CALENDAR_ARROW_COUNT).find(|arrow| layout.arrow_rect(year_left, *arrow).contains(x, y))
    }

    fn arrow_action(&self, arrow: usize) {
        self.retain(self.navigation(CALENDAR_ARROW_ACTIONS[arrow]));
    }

    // GTK calendar_start_spinning: the initial delay, then repeats at the scroll delay.
    fn start_spinning(&self, arrow: usize) {
        self.inner.click_child.set(Some(arrow));
        if self.inner.timer.borrow().is_some() {
            return;
        }
        let service = self
            .widget()
            .timer_event_runtime()
            .ok()
            .flatten()
            .and_then(|runtime| runtime.timing_service());
        if let Some(service) = service {
            self.arm_timer(service, CALENDAR_TIMEOUT_INITIAL_MS);
        }
    }

    fn arm_timer(&self, service: WeakRuntimeTimingService, milliseconds: u64) {
        let Some(timing) = service.upgrade() else {
            return;
        };
        let weak = self.downgrade();
        let timer = timing.timeout_full(
            crate::context::DEFAULT_IDLE_PRIORITY,
            milliseconds,
            move || {
                if let Some(calendar) = weak.upgrade() {
                    calendar.timer_fired(&service);
                }
            },
        );
        self.inner.timer.replace(timer.ok());
    }

    fn timer_fired(&self, service: &WeakRuntimeTimingService) {
        let fired = self.inner.timer.take();
        drop(fired);
        let Some(arrow) = self.inner.click_child.get() else {
            return;
        };
        self.arrow_action(arrow);
        if self.inner.click_child.get().is_some() && self.inner.timer.borrow().is_none() {
            self.arm_timer(
                service.clone(),
                CALENDAR_TIMEOUT_REPEAT_MS * CALENDAR_SCROLL_DELAY_FACTOR,
            );
        }
    }

    fn stop_spinning(&self) {
        self.inner.click_child.set(None);
        let retired = self.inner.timer.take();
        drop(retired);
    }

    fn set_arrow_prelight(&self, arrow: usize, prelight: bool) {
        let bit = 1 << arrow;
        let current = self.inner.arrow_prelight.get();
        let next = if prelight {
            current | bit
        } else {
            current & !bit
        };
        if next != current {
            self.inner.arrow_prelight.set(next);
            self.retain(self.widget().queue_draw().map_err(CalendarError::from));
        }
    }

    // gtk_calendar_button_press: day presses first, then focus, then arrow actions.
    fn button_press(&self, event: &GdkEvent) -> bool {
        let widget = self.widget();
        let Some((x, y, window_arrow)) = self.event_point(event) else {
            return false;
        };
        let arrow = window_arrow.or_else(|| self.arrow_at(x, y));
        if arrow.is_none() {
            let display = self.display_options();
            let rtl = widget.direction() == WidgetLayoutDirection::RightToLeft;
            let cell = self
                .inner
                .layout
                .get()
                .and_then(|layout| layout.cell_at(display, rtl, x, y));
            if let Some(index) = cell {
                if self.ignores_cell_press(index) {
                    return false;
                }
                let result = self.main_button_press(index, event);
                self.retain(result);
            }
        }
        if !widget.has_focus() && !widget.is_destroyed() {
            self.retain(widget.grab_focus().map(drop).map_err(CalendarError::from));
        }
        let Some(arrow) = arrow else {
            return false;
        };
        if event.get_event_type() == GdkEventType::ButtonPress {
            if event.get_button() == Some(CALENDAR_PRIMARY_BUTTON) {
                self.start_spinning(arrow);
            }
            self.arrow_action(arrow);
        }
        true
    }

    // calendar_main_button_press: adjacent months navigate, then focus, then a primary press arms
    // a drag at the event coordinates before the day is selected; a double press disarms it.
    fn main_button_press(&self, index: usize, event: &GdkEvent) -> Result<(), CalendarError> {
        let cell = self.cell(index)?;
        match event.get_event_type() {
            GdkEventType::ButtonPress => {
                match cell.relation {
                    CalendarMonthRelation::Previous => {
                        self.navigation(CalendarNavigation::PreviousMonth)?
                    }
                    CalendarMonthRelation::Next => {
                        self.navigation(CalendarNavigation::NextMonth)?
                    }
                    CalendarMonthRelation::Current => {}
                }
                let widget = self.widget();
                if !widget.has_focus() {
                    widget.grab_focus()?;
                }
                if event.get_button() == Some(CALENDAR_PRIMARY_BUTTON) {
                    let start = event.get_coords().map(|point| (point.x, point.y));
                    self.inner.drag_start.set(start);
                }
                self.select_and_focus_cell(CalendarDayCell {
                    relation: CalendarMonthRelation::Current,
                    ..cell
                })
            }
            GdkEventType::DoubleButtonPress => {
                self.inner.drag_start.set(None);
                self.press_cell(index, true)
            }
            _ => Ok(()),
        }
    }

    fn scroll(&self, event: &GdkEvent) -> bool {
        let action = match event.get_scroll_direction() {
            Some(GdkScrollDirection::Up) => CalendarNavigation::PreviousMonth,
            Some(GdkScrollDirection::Down) => CalendarNavigation::NextMonth,
            _ => return false,
        };
        let widget = self.widget();
        if !widget.has_focus() {
            self.retain(widget.grab_focus().map(drop).map_err(CalendarError::from));
        }
        self.retain(self.navigation(action));
        true
    }

    fn crossing(&self, event: &GdkEvent, entered: bool) {
        let Some((x, y, window_arrow)) = self.event_point(event) else {
            return;
        };
        match (window_arrow, event.get_native_window_owner().is_some()) {
            (Some(arrow), _) => self.set_arrow_prelight(arrow, entered),
            (None, false) => {
                for arrow in 0..CALENDAR_ARROW_COUNT {
                    self.set_arrow_prelight(arrow, entered && self.arrow_at(x, y) == Some(arrow));
                }
            }
            (None, true) => {}
        }
    }

    fn key_press(&self, event: &GdkEvent) -> Option<bool> {
        let name = event.get_keyval().and_then(crate::keysym::keyval_name)?;
        let action = match name.as_str() {
            "Left" | "KP_Left" => CalendarKeyAction::Left,
            "Right" | "KP_Right" => CalendarKeyAction::Right,
            "Up" | "KP_Up" => CalendarKeyAction::Up,
            "Down" | "KP_Down" => CalendarKeyAction::Down,
            "space" | "KP_Space" => CalendarKeyAction::Space,
            _ => return None,
        };
        let control = event.get_state().unwrap_or(0) & crate::accelerator::ACCEL_CONTROL != 0;
        let routed = self
            .inner
            .widget
            .ensure_live()
            .map_err(CalendarError::from)
            .and_then(|()| self.routed_key(action, control, self.widget().direction()));
        match routed {
            Ok(handled) => Some(handled),
            Err(error) => {
                self.inner.class_error.replace(Some(error));
                Some(true)
            }
        }
    }

    fn tooltip(
        &self,
        query: &crate::widget::WidgetTooltipQuery,
    ) -> Result<bool, crate::widget::WidgetTooltipError> {
        let display = self.display_options();
        let rtl = self.widget().direction() == WidgetLayoutDirection::RightToLeft;
        let layout = self.inner.layout.get();
        let has_detail = self.inner.detail.borrow().is_some();
        let cell = layout
            .filter(|_| has_detail)
            .and_then(|layout| layout.cell_at(display, rtl, query.x.into(), query.y.into()));
        if let (Some(layout), Some(index)) = (layout, cell) {
            let overflow = self.inner.detail_overflow.get() & (1 << index) != 0;
            let detail = self.query_detail(index).ok().flatten();
            if let Some(detail) = detail
                .filter(|_| overflow || !display.contains(CalendarDisplayOptions::SHOW_DETAILS))
            {
                let origin = GdkRectangle {
                    x: 0,
                    y: 0,
                    width: 0,
                    height: 0,
                };
                let area = layout.day_rect(display, rtl, index).gdk(origin);
                use crate::widget::WidgetTooltipError as E;
                query.tooltip.set_tip_area(Some(area)).map_err(E::Content)?;
                query
                    .tooltip
                    .set_markup(Some(&detail))
                    .map_err(E::Content)?;
                return Ok(true);
            }
        }
        query.widget.query_tooltip_default(query)
    }

    /// gtk_calendar_draw: view background and frame, days, heading, arrows, names, weeks.
    fn paint(&self, draw: &crate::widget::WidgetDraw) -> Result<(), CalendarError> {
        let Some(layout) = self.inner.layout.get() else {
            return Ok(());
        };
        let widget = self.widget();
        let allocation = widget.allocation();
        if allocation.width <= 0 || allocation.height <= 0 {
            return Ok(());
        }
        let style = widget.get_style_context().map_err(render_error)?;
        let base = path_state(&widget);
        let text = CalendarText::resolve(&widget, &style, base)?;
        let bounds = PixelRect::new(
            allocation.x.into(),
            allocation.y.into(),
            allocation.width as u32,
            allocation.height as u32,
        )?;
        let computed = style.computed_for_state(base).map_err(render_error)?;
        let palette = crate::widget_paint::WidgetPaintPalette {
            background: computed.background,
            border: computed.border,
            text: computed.color,
        };
        let host = CellRenderContext {
            widget: widget.clone(),
            state: base,
            has_focus: widget.has_focus(),
            direction: widget.direction(),
            font: text.font.clone(),
            style: crate::widget_paint::WidgetPaintStyle {
                normal: palette,
                disabled: palette,
                active: palette,
                active_disabled: palette,
                border_width: 0,
                padding: Default::default(),
                font_size: text.size,
                horizontal: crate::widget_paint::WidgetPaintAlignment::Start,
                vertical: crate::widget_paint::WidgetPaintAlignment::Start,
                missing_glyphs: text.services.missing_glyphs,
                kerning: crate::text_run::TextKerningPolicy::Disabled,
            },
            flatten: text.services.flatten,
            indicator: Default::default(),
        };
        let mut paint = CalendarPaint {
            style: style.clone(),
            host,
            clip: VectorClipRect::from_rect(bounds).map_err(render_error)?,
            origin: allocation,
            text: &text,
            fills: Vec::new(),
        };
        let whole = CalendarRect {
            x: 0,
            y: 0,
            width: layout.width,
            height: layout.height,
        };
        paint.css(StylePrimitive::Background, whole, base, 0.0)?;
        paint.css(StylePrimitive::Frame, whole, base, 0.0)?;
        let display = self.display_options();
        let rtl = widget.direction() == WidgetLayoutDirection::RightToLeft;
        self.paint_main(&mut paint, &layout, base, rtl)?;
        if display.contains(CalendarDisplayOptions::SHOW_HEADING) {
            self.paint_header(&mut paint, &layout, base, rtl)?;
            if self.arrows_active() {
                for arrow in 0..CALENDAR_ARROW_COUNT {
                    self.paint_arrow(&mut paint, &layout, base, rtl, arrow)?;
                }
            }
        }
        if display.contains(CalendarDisplayOptions::SHOW_DAY_NAMES) {
            self.paint_day_names(&mut paint, &layout, base, rtl)?;
        }
        if display.contains(CalendarDisplayOptions::SHOW_WEEK_NUMBERS) {
            self.paint_week_numbers(&mut paint, &layout, base, rtl)?;
        }
        draw.context
            .paint_vector_paints(&paint.fills)
            .map_err(render_error)
    }

    fn paint_header(
        &self,
        paint: &mut CalendarPaint<'_>,
        layout: &CalendarLayout,
        base: WidgetPathState,
        rtl: bool,
    ) -> Result<(), CalendarError> {
        let style = paint.style.clone();
        styled(&style, &[CALENDAR_HEADER_CLASS], || {
            let request = &layout.request;
            let header_width = layout.width - request.padding.left - request.padding.right;
            let rect = CalendarRect {
                x: request.padding.left,
                y: request.padding.top,
                width: header_width,
                height: request.header_h,
            };
            paint.css(StylePrimitive::Background, rect, base, 0.0)?;
            paint.css(StylePrimitive::Frame, rect, base, 0.0)?;
            let arrow = if self
                .display_options()
                .contains(CalendarDisplayOptions::NO_MONTH_CHANGE)
            {
                0
            } else {
                CALENDAR_ARROW_WIDTH
            };
            let date = self.date();
            let year_left = self.year_left(rtl);
            let year_text = self.inner.locale.format_date(
                &self.inner.formats.year_format,
                CivilDate {
                    year: date.year.into(),
                    month: 1,
                    day: 1,
                },
            );
            let (year, extents) = paint.text.shaped(&year_text, paint.text.size, None)?;
            let slack = (request.max_year_width - extents.width) / CALENDAR_HALF;
            let x = if year_left {
                CALENDAR_HEADER_INSET + arrow + slack
            } else {
                header_width - (CALENDAR_HEADER_INSET + arrow + request.max_year_width - slack)
            };
            let y = (request.header_h - extents.height) / CALENDAR_HALF;
            paint.place(year, rect.x + x, rect.y + y, base, None)?;
            let name = &self.inner.locale.standalone_months[date.month as usize];
            let (month, extents) = paint.text.shaped(name, paint.text.size, None)?;
            let slack = (request.max_month_width - extents.width) / CALENDAR_HALF;
            let x = if year_left {
                header_width - (CALENDAR_HEADER_INSET + arrow + request.max_month_width - slack)
            } else {
                CALENDAR_HEADER_INSET + arrow + slack
            };
            let y = (request.header_h - extents.height) / CALENDAR_HALF;
            paint.place(month, rect.x + x, rect.y + y, base, None)
        })
    }

    fn paint_arrow(
        &self,
        paint: &mut CalendarPaint<'_>,
        layout: &CalendarLayout,
        base: WidgetPathState,
        rtl: bool,
        arrow: usize,
    ) -> Result<(), CalendarError> {
        let rect = layout.arrow_rect(self.year_left(rtl), arrow);
        let prelight = self.inner.arrow_prelight.get() & (1 << arrow) != 0;
        let state = with_state(base, WidgetPathState::PRELIGHT, prelight);
        let style = paint.style.clone();
        styled(&style, &[CALENDAR_BUTTON_CLASS], || {
            paint.css(StylePrimitive::Background, rect, state, 0.0)?;
            let glyph = CalendarRect {
                x: rect.x + (rect.width - CALENDAR_ARROW_GLYPH_SIZE) / CALENDAR_HALF,
                y: rect.y + (rect.height - CALENDAR_ARROW_GLYPH_SIZE) / CALENDAR_HALF,
                width: CALENDAR_ARROW_GLYPH_SIZE,
                height: CALENDAR_ARROW_GLYPH_SIZE,
            };
            let backwards = matches!(
                CALENDAR_ARROW_ACTIONS[arrow],
                CalendarNavigation::PreviousYear | CalendarNavigation::PreviousMonth
            );
            let angle = if backwards {
                3.0 * std::f64::consts::FRAC_PI_2
            } else {
                std::f64::consts::FRAC_PI_2
            };
            paint.css(StylePrimitive::AngleArrow, glyph, state, angle)
        })
    }

    fn paint_day_names(
        &self,
        paint: &mut CalendarPaint<'_>,
        layout: &CalendarLayout,
        base: WidgetPathState,
        rtl: bool,
    ) -> Result<(), CalendarError> {
        let style = paint.style.clone();
        let week_start = self.snapshot().week_start as usize;
        let numbers = self
            .display_options()
            .contains(CalendarDisplayOptions::SHOW_WEEK_NUMBERS);
        styled(&style, &[CALENDAR_HIGHLIGHT_CLASS], || {
            let request = &layout.request;
            let x = request.padding.left + request.inner_border;
            let y = request.header_h + request.padding.top + request.inner_border;
            let width = layout.width
                - request.inner_border * CALENDAR_HALF
                - request.padding.left
                - request.padding.right;
            let names = CalendarRect {
                x,
                y,
                width,
                height: request.day_name_h,
            };
            paint.css(StylePrimitive::Background, names, base, 0.0)?;
            if numbers {
                let corner = CalendarRect {
                    x,
                    y: y + request.day_name_h - request.ysep,
                    width: layout.week_width - request.ysep,
                    height: request.ysep,
                };
                paint.css(StylePrimitive::Background, corner, base, 0.0)?;
            }
            for column in 0..CALENDAR_COLUMNS {
                let day = if rtl {
                    CALENDAR_COLUMNS - 1 - column
                } else {
                    column
                };
                let name =
                    &self.inner.locale.abbreviated_days[(day + week_start) % CALENDAR_COLUMNS];
                let (text, extents) = paint.text.shaped(name, paint.text.size, None)?;
                let lead = match (rtl, layout.week_width) {
                    (true, _) => 0,
                    (false, 0) => 0,
                    (false, week) => week + request.xsep,
                };
                let left = x
                    + lead
                    + layout.day_width * column as i64
                    + (layout.day_width - extents.width) / CALENDAR_HALF;
                paint.place(text, left, y + request.day_name_padding.top, base, None)?;
            }
            Ok(())
        })
    }

    fn paint_week_numbers(
        &self,
        paint: &mut CalendarPaint<'_>,
        layout: &CalendarLayout,
        base: WidgetPathState,
        rtl: bool,
    ) -> Result<(), CalendarError> {
        let style = paint.style.clone();
        let snapshot = self.snapshot();
        let display = snapshot.display;
        styled(&style, &[CALENDAR_HIGHLIGHT_CLASS], || {
            let request = &layout.request;
            let x = if rtl {
                layout.width - layout.week_width - request.padding.right - request.inner_border
            } else {
                request.padding.left + request.inner_border
            };
            let column = CalendarRect {
                x,
                y: request.header_h
                    + request.day_name_h
                    + request.padding.top
                    + request.inner_border,
                width: layout.week_width,
                height: request.main_h,
            };
            paint.css(StylePrimitive::Background, column, base, 0.0)?;
            let row_height = layout.row_height(display);
            for row in 0..CALENDAR_ROWS {
                let cell = snapshot.cells[row * CALENDAR_COLUMNS + CALENDAR_COLUMNS - 1];
                let Ok(date) = detail_date(snapshot.date, cell) else {
                    continue;
                };
                let week = i64::from(calendar_week_number(date));
                let label = format_number(&self.inner.formats.week_digits, week);
                let (text, extents) = paint.text.shaped(&label, paint.text.size, None)?;
                let top = layout.top_y_for_row(display, row)
                    + (row_height - extents.height) / CALENDAR_HALF;
                let left = x + layout.week_width
                    - extents.width
                    - request.xsep
                    - request.week_padding.right;
                paint.place(text, left, top, base, None)?;
            }
            Ok(())
        })
    }

    fn paint_main(
        &self,
        paint: &mut CalendarPaint<'_>,
        layout: &CalendarLayout,
        base: WidgetPathState,
        rtl: bool,
    ) -> Result<(), CalendarError> {
        let day = CalendarDayPaint {
            snapshot: self.snapshot(),
            base,
            rtl,
            focus: self.widget().has_visible_focus()?,
        };
        let mut overflow = 0_u64;
        for (index, cell) in day.snapshot.cells.iter().enumerate() {
            if self.paint_day(paint, layout, &day, index, *cell)? {
                overflow |= 1 << index;
            }
        }
        self.inner.detail_overflow.set(overflow);
        Ok(())
    }

    /// calendar_paint_day; returns whether detail text overflowed its rows or the cell width.
    fn paint_day(
        &self,
        paint: &mut CalendarPaint<'_>,
        layout: &CalendarLayout,
        day: &CalendarDayPaint,
        index: usize,
        cell: CalendarDayCell,
    ) -> Result<bool, CalendarError> {
        let (snapshot, base, rtl, focus) = (&day.snapshot, day.base, day.rtl, day.focus);
        let display = snapshot.display;
        let rect = layout.day_rect(display, rtl, index);
        let mut state = base;
        for flag in [
            WidgetPathState::INCONSISTENT,
            WidgetPathState::ACTIVE,
            WidgetPathState::SELECTED,
            WidgetPathState::DROP_ACTIVE,
        ] {
            state = with_state(state, flag, false);
        }
        let current = cell.relation == CalendarMonthRelation::Current;
        if !current {
            state = with_state(state, WidgetPathState::INCONSISTENT, true);
        } else {
            state = with_state(state, WidgetPathState::ACTIVE, cell.marked);
            if cell.selected {
                state = with_state(state, WidgetPathState::SELECTED, true);
                paint.css(StylePrimitive::Background, rect, state, 0.0)?;
            }
        }
        let show_details = display.contains(CalendarDisplayOptions::SHOW_DETAILS);
        let detail = self.query_detail(index).ok().flatten();
        let digits = format_number(&self.inner.formats.day_digits, cell.day.into());
        let (number, extents) = paint.text.shaped(&digits, paint.text.size, None)?;
        let x = rect.x + (rect.width - extents.width) / CALENDAR_HALF;
        let mut y = rect.y;
        if current && (cell.marked || (detail.is_some() && !show_details)) {
            let (bold, _) = paint.text.shaped(&digits, paint.text.size, None)?;
            paint.place(bold, x - CALENDAR_BOLD_OFFSET, y, state, None)?;
        }
        paint.place(number, x, y, state, None)?;
        y += layout.request.max_day_char_descent;
        let mut overflow = false;
        if self.inner.detail.borrow().is_some() && show_details {
            let rule = CalendarRect {
                x: rect.x + CALENDAR_DETAIL_RULE_INSET,
                y,
                width: rect.width - CALENDAR_DETAIL_RULE_INSET * CALENDAR_HALF,
                height: CALENDAR_DETAIL_RULE_WIDTH,
            };
            paint.rule(rule, state)?;
            y += CALENDAR_DETAIL_RULE_GAP;
        }
        if let Some(detail) = detail.filter(|_| show_details) {
            let small = paint.text.size * CALENDAR_DETAIL_FONT_SCALE;
            let wrap = (snapshot.detail_width_chars > 0).then_some(layout.request.min_day_width);
            let (text, extents) = paint.text.shaped(&detail_text(&detail), small, wrap)?;
            let rows = usize::try_from(snapshot.detail_height_rows)
                .ok()
                .filter(|rows| *rows > 0);
            overflow =
                rows.is_some_and(|rows| text.lines().len() > rows) || extents.width > rect.width;
            let left = rect.x + (rect.width - extents.width) / CALENDAR_HALF;
            paint.place(text, left, y, state, rows)?;
        }
        if focus && snapshot.focus_cell == Some(index) {
            paint.css(StylePrimitive::Focus, rect, state, 0.0)?;
        }
        Ok(overflow)
    }
}

impl Calendar {
    // gtk_calendar_motion_notify: past the drag threshold from the armed press, a COPY drag of
    // the text targets begins with button 1 at the press coordinates and the press is disarmed.
    fn motion(&self, event: &GdkEvent) {
        let (Some((start_x, start_y)), Some(point)) =
            (self.inner.drag_start.get(), event.get_coords())
        else {
            return;
        };
        let (start_x, start_y) = (start_x as i32, start_y as i32);
        let widget = self.widget();
        match widget.drag_check_threshold(start_x, start_y, point.x as i32, point.y as i32) {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => return self.retain(Err(error.into())),
        }
        self.inner.drag_start.set(None);
        let mut targets = crate::selection_data::SelectionTargetList::new();
        if let Err(error) = targets.add_text_targets(0, None) {
            return self.retain(Err(drag_error(error)));
        }
        let targets = crate::selection_data::SharedTargetList::new(&targets.to_table());
        let event = event.clone();
        let weak = self.downgrade();
        self.spawn_drag_task(async move {
            let Some(calendar) = weak.upgrade() else {
                return Ok(());
            };
            calendar
                .widget()
                .drag_begin_with_coordinates(
                    Some(&targets),
                    GdkDragActions::new([GdkDragAction::Copy]),
                    CALENDAR_PRIMARY_BUTTON,
                    Some(&event),
                    start_x,
                    start_y,
                )
                .await
                .map(drop)
                .map_err(drag_error)
        });
    }

    // gtk_calendar_init's calendar:YM translation puts the year first; RTL mirrors the header.
    fn year_left(&self, rtl: bool) -> bool {
        self.inner.formats.year_before != rtl
    }

    // Runs a drag stage on the widget's event runtime; failures are retained as class errors.
    fn spawn_drag_task(
        &self,
        task: impl std::future::Future<Output = Result<(), CalendarError>> + 'static,
    ) {
        let Ok(Some(runtime)) = self.widget().current_event_runtime() else {
            return;
        };
        let weak = self.downgrade();
        runtime.context().spawn_local(async move {
            let result = task.await;
            if let Some(calendar) = weak.upgrade() {
                calendar.retain(result);
            }
        });
    }

    // gtk_calendar_drag_data_get: the selected date as g_date_strftime %x text.
    fn drag_data_get(&self, request: &WidgetDragDataRequest) -> Result<(), CalendarError> {
        let date = self.date();
        let date = CivilDate {
            year: date.year.into(),
            month: date.month + 1,
            day: date.day,
        };
        if !date.is_valid() {
            return Ok(());
        }
        let text = self.inner.locale.format_date("%x", date);
        let mut data = request.data().map_err(drag_error)?;
        data.set_text(&text).map_err(drag_error)?;
        request.set_data(data).map_err(drag_error)
    }

    // gtk_calendar_drag_motion: highlight once, then remember the suggested action for the
    // status reply when a text target and a suggested action exist.
    fn drag_motion(&self, event: &WidgetDragDestinationEvent) -> Result<(), CalendarError> {
        let widget = self.widget();
        if !self.inner.drag_highlight.replace(true) {
            widget.drag_highlight()?;
        }
        let target = widget
            .drag_dest_find_target(&event.context, None)
            .map_err(drag_error)?;
        let suggested = event.context.get_suggested_action();
        self.inner.status_pending.set(target.and(suggested));
        Ok(())
    }

    fn drag_leave(&self) -> Result<(), CalendarError> {
        self.inner.drag_highlight.set(false);
        self.widget()
            .drag_unhighlight()
            .map_err(CalendarError::from)
    }

    // gtk_calendar_drag_drop: accepted when a text target matches. The drop data then arrives
    // as drop data, never as a pending motion status reply.
    fn drag_drop(&self, event: &WidgetDragDestinationEvent) -> bool {
        self.inner.status_pending.set(None);
        self.widget()
            .drag_dest_find_target(&event.context, None)
            .is_ok_and(|target| target.is_some())
    }

    // gtk_calendar_drag_data_received: a pending status reply accepts only parseable dates;
    // drop data finishes the drop, then selects the month (when allowed) and day frozen.
    fn drag_data_received(&self, event: &WidgetDragDataReceived) -> Result<(), CalendarError> {
        let text = event.data().ok().and_then(|data| data.text().ok());
        let parsed = text
            .as_deref()
            .and_then(|text| self.inner.locale.parse_date(text));
        let drop = match &event.event.context {
            WidgetDragDataContext::Destination(drop) => Some(drop.clone()),
            WidgetDragDataContext::Source(_) => None,
        };
        let time = event.event.time;
        if let Some(action) = self.inner.status_pending.take() {
            if let Some(drop) = drop {
                let action = parsed.map(|_| action);
                self.spawn_drag_task(async move {
                    drop.drag_status(action, time).await.map_err(drag_error)
                });
            }
            return Ok(());
        }
        let date = parsed.and_then(|date| {
            Some(CalendarDate {
                year: u32::try_from(date.year).ok()?,
                month: date.month - 1,
                day: date.day,
            })
        });
        if let Some(drop) = drop {
            let success = date.is_some();
            self.spawn_drag_task(async move {
                drop.drop_finish(success, time).await.map_err(drag_error)
            });
        }
        let date = date.ok_or(CalendarError::InvalidDropData)?;
        let _freeze = self.widget().freeze_property_notify();
        let display = self.display_options();
        if !display.contains(CalendarDisplayOptions::NO_MONTH_CHANGE)
            && display.contains(CalendarDisplayOptions::SHOW_HEADING)
        {
            self.select_month(date.month, date.year)?;
        }
        self.select_day(date.day)
    }
}

// The widget default for pointer events without an attached button: bubble controllers.
fn bubble_controllers(event: &crate::widget::WidgetEvent) -> bool {
    event.widget.dispatch_event_controllers(
        &event.event,
        crate::event_controller::PropagationPhase::Bubble,
    )
}

/// Per-pass day painting inputs shared by all 42 cells.
struct CalendarDayPaint {
    snapshot: CalendarSnapshot,
    base: WidgetPathState,
    rtl: bool,
    focus: bool,
}

struct CalendarWidgetClass(Weak<Inner>);

impl CalendarWidgetClass {
    fn calendar(&self) -> Option<Calendar> {
        self.0.upgrade().map(|inner| Calendar { inner })
    }

    fn measure(&self, horizontal: bool) -> WidgetAxisSize {
        let Some(calendar) = self.calendar() else {
            return WidgetAxisSize {
                minimum: 0,
                natural: 0,
            };
        };
        match calendar.measure_request() {
            Ok(request) => {
                let size = if horizontal {
                    request.width
                } else {
                    request.height
                };
                let size = size.clamp(0, i64::from(i32::MAX)) as i32;
                WidgetAxisSize {
                    minimum: size,
                    natural: size,
                }
            }
            Err(error) => {
                calendar.inner.class_error.replace(Some(error));
                WidgetAxisSize {
                    minimum: -1,
                    natural: -1,
                }
            }
        }
    }
}

impl WidgetClass for CalendarWidgetClass {
    fn realize(&self, widget: &WidgetState) -> Result<(), WidgetNativeError> {
        widget.realize_default()?;
        match self.calendar() {
            Some(calendar) => calendar.realize_windows(),
            None => Ok(()),
        }
    }

    fn map<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let first = widget.map_default().await?;
            if let Some(calendar) = self.calendar() {
                for window in calendar
                    .main_window()
                    .into_iter()
                    .chain(calendar.arrow_windows())
                {
                    window.show().await?;
                }
            }
            Ok(first)
        })
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let mut first = None;
            if let Some(calendar) = self.calendar() {
                calendar.stop_spinning();
                for window in calendar
                    .arrow_windows()
                    .into_iter()
                    .chain(calendar.main_window())
                {
                    first = first.or(Some(window.hide().await?));
                }
            }
            Ok(first.or(widget.unmap_default().await?))
        })
    }

    fn unrealize<'a>(
        &'a self,
        widget: &'a WidgetState,
    ) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let mut first = None;
            if let Some(calendar) = self.calendar() {
                let mut retired = std::mem::take(&mut *calendar.inner.arrow_windows.borrow_mut());
                retired.extend(calendar.inner.main_window.take());
                calendar.inner.arrow_prelight.set(0);
                for window in retired {
                    if widget.owns_registered_window(&window) {
                        widget.unregister_window(&window)?;
                    }
                    first = first.or(window.destroy().await?);
                }
            }
            Ok(first.or(widget.unrealize_default().await?))
        })
    }

    fn get_request_mode(&self, _widget: &WidgetState) -> WidgetRequestMode {
        WidgetRequestMode::ConstantSize
    }

    fn get_preferred_width(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(true)
    }

    fn get_preferred_height(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(false)
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: GdkRectangle,
        _baseline: i32,
    ) -> Result<(), WidgetClassError> {
        widget.set_allocation(allocation)?;
        widget.set_clip(allocation)?;
        let Some(calendar) = self.calendar() else {
            return Ok(());
        };
        let layout = calendar
            .allocate_layout(allocation.width.into(), allocation.height.into())
            .map_err(|error| WidgetClassError::Drawing(Box::new(error)))?;
        calendar.inner.layout.set(Some(layout));
        if widget.get_realized() {
            calendar
                .configure_windows()
                .map_err(|error| WidgetClassError::Native(Box::new(error)))?;
        }
        Ok(())
    }

    fn draw_checked(&self, draw: &crate::widget::WidgetDraw) -> Result<bool, WidgetClassError> {
        if let Some(calendar) = self.calendar() {
            calendar
                .paint(draw)
                .map_err(|error| WidgetClassError::Drawing(Box::new(error)))?;
        }
        Ok(false)
    }

    fn button_press_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        let handled = self
            .calendar()
            .is_some_and(|calendar| calendar.button_press(&event.event));
        handled || (!event.widget.is_destroyed() && bubble_controllers(event))
    }

    fn button_release_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        if let Some(calendar) = self.calendar() {
            if event.event.get_button() == Some(CALENDAR_PRIMARY_BUTTON) {
                calendar.stop_spinning();
                calendar.inner.drag_start.set(None);
            }
        }
        true
    }

    fn motion_notify_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        if let Some(calendar) = self.calendar() {
            calendar.motion(&event.event);
        }
        true
    }

    fn drag_data_get(&self, request: &WidgetDragDataRequest) {
        if let Some(calendar) = self.calendar() {
            calendar.retain(calendar.drag_data_get(request));
        }
    }

    fn drag_motion(&self, event: &WidgetDragDestinationEvent) -> bool {
        if let Some(calendar) = self.calendar() {
            calendar.retain(calendar.drag_motion(event));
        }
        true
    }

    fn drag_leave(&self, _event: &WidgetDragLeave) {
        if let Some(calendar) = self.calendar() {
            calendar.retain(calendar.drag_leave());
        }
    }

    fn drag_drop(&self, event: &WidgetDragDestinationEvent) -> bool {
        self.calendar()
            .is_some_and(|calendar| calendar.drag_drop(event))
    }

    fn drag_data_received(&self, event: &WidgetDragDataReceived) {
        if let Some(calendar) = self.calendar() {
            calendar.retain(calendar.drag_data_received(event));
        }
    }

    fn enter_notify_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        if let Some(calendar) = self.calendar() {
            calendar.crossing(&event.event, true);
        }
        bubble_controllers(event)
    }

    fn leave_notify_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        if let Some(calendar) = self.calendar() {
            calendar.crossing(&event.event, false);
        }
        bubble_controllers(event)
    }

    fn scroll_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        let handled = self
            .calendar()
            .is_some_and(|calendar| calendar.scroll(&event.event));
        handled || (!event.widget.is_destroyed() && bubble_controllers(event))
    }

    fn key_press_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        match self
            .calendar()
            .and_then(|calendar| calendar.key_press(&event.event))
        {
            Some(true) => true,
            _ => !event.widget.is_destroyed() && event.widget.key_event_default(event),
        }
    }

    fn focus_out_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        if let Some(calendar) = self.calendar() {
            calendar.stop_spinning();
        }
        let _ = event.widget.queue_draw();
        false
    }

    fn grab_notify(&self, _widget: &WidgetState, was_shadowed: bool) {
        if !was_shadowed {
            if let Some(calendar) = self.calendar() {
                calendar.stop_spinning();
            }
        }
    }

    fn state_flags_changed(&self, change: &crate::widget::WidgetStateFlagsChange) {
        if !change.widget.is_sensitive() {
            if let Some(calendar) = self.calendar() {
                calendar.stop_spinning();
            }
        }
    }

    fn query_tooltip(
        &self,
        query: &crate::widget::WidgetTooltipQuery,
    ) -> Result<bool, crate::widget::WidgetTooltipError> {
        match self.calendar() {
            Some(calendar) => calendar.tooltip(query),
            None => query.widget.query_tooltip_default(query),
        }
    }
}
