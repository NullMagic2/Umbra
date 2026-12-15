//! Module: hex_toolkit.progress_bar
//! Purpose: Own GTK-derived determinate/activity progress and rendering geometry.
//! Created: 2026-10-05
//! Architecture: WidgetState supplies ownership and property notification. Caller nanosecond
//! clocks or widget ticks drive activity; a weak WidgetClass measures and paints from CSS,
//! shaped text and vector fills.
//! Provenance: GTK 3.24.52 gtkprogressbar.c (Peter Mattis, Spencer Kimball, Josh MacDonald, GTK
//! team, LGPL-2.0-or-later); tracker arithmetic from gtkprogresstracker.c (Matthew Watson/Endless
//! Mobile, LGPL-2.1-or-later). Independent Rust translation. Native CSS/Pango font discovery,
//! locale translation, full CSS gadgets and native presentation are out of scope.

#![deny(unsafe_code)]

use crate::box_layout::{BOX_PADDING_EDGES, BoxMeasurement, BoxOrientation};
use crate::color::{ProfiledColor, RgbProfile};
use crate::geometry::{GeometryError, PixelRect};
use crate::layout::{LayoutError, MAX_PIXEL_COUNT, RequestedSize};
use crate::signal::HandlerId;
use crate::style_context::{StyleCapture, StyleChild, StyleContextError};
use crate::surface::RgbaPixel;
use crate::vector_render::VectorClippedPaintFill;
use crate::widget::{WidgetClass, WidgetClassError, WidgetError, WidgetState, WidgetTickId};
use crate::widget_layout::{WidgetAxisSize, WidgetLayoutAxis, WidgetLayoutDirection};
use crate::widget_object::WidgetObject;
use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::{Rc, Weak};

/// GTK's default fraction moved between pulses once cadence is established.
pub const DEFAULT_PROGRESS_BAR_PULSE_STEP: f64 = 0.1;
/// GTK's activity block divisor, independent of the stored pulse step.
pub const PROGRESS_BAR_ACTIVITY_BLOCKS: u32 = 5;
/// Explicit nanoseconds per source tracker iteration (one second).
pub const PROGRESS_BAR_TRACKER_DURATION_NS: u64 = 1_000_000_000;
/// Source cadence timeout: movement is skipped after three pulse intervals.
pub const PROGRESS_BAR_PULSE_TIMEOUT_INTERVALS: u32 = 3;
/// Legacy horizontal trough width when no caller CSS minimum replaces it.
pub const PROGRESS_BAR_LEGACY_HORIZONTAL_WIDTH: u32 = 150;
/// Legacy horizontal trough/progress height without caller CSS.
pub const PROGRESS_BAR_LEGACY_HORIZONTAL_HEIGHT: u32 = 6;
/// Legacy vertical trough/progress width without caller CSS.
pub const PROGRESS_BAR_LEGACY_VERTICAL_WIDTH: u32 = 7;
/// Legacy vertical trough height without caller CSS.
pub const PROGRESS_BAR_LEGACY_VERTICAL_HEIGHT: u32 = 80;
const PROGRESS_BAR_PERCENT_MULTIPLIER: f64 = 100.0;
const PROGRESS_BAR_NS_PER_US: u64 = 1000;
const PROGRESS_BAR_ELLIPSIS_CHARACTERS: u32 = 3;

/// Stored source text policy. Actual shaped text elision belongs to a renderer;
/// setting this property does not silently truncate the retained UTF-8 text.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ProgressBarEllipsize {
    #[default]
    None,
    Start,
    Middle,
    End,
}

/// Current activity travel, independent of later orientation/direction setters.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProgressBarActivityDirection {
    Forward,
    Backward,
}

/// Activity tracker state; zero pulse timestamps are startup/timeout sentinels.
/// The first frame only anchors iterations; negative pulse steps can leave [0,1].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ProgressBarActivity {
    pub position: f64,
    pub direction: ProgressBarActivityDirection,
    pub previous_pulse_ns: u64,
    pub latest_pulse_ns: u64,
    pub last_frame_ns: Option<u64>,
    pub iteration: f64,
    pub last_iteration: f64,
}

/// Progress state used for measurement and geometry. None text selects an automatic
/// percentage; Some("") keeps an empty area. Direction is the widget's current direction.
#[derive(Clone, Debug, PartialEq)]
pub struct ProgressBarSnapshot {
    pub text: Option<String>,
    pub show_text: bool,
    pub fraction: f64,
    pub pulse_step: f64,
    pub orientation: BoxOrientation,
    pub inverted: bool,
    pub direction: WidgetLayoutDirection,
    pub ellipsize: ProgressBarEllipsize,
    pub activity: Option<ProgressBarActivity>,
}

impl ProgressBarSnapshot {
    /// Effective determinate growth and activity-entry direction. Existing activity
    /// motion is not reversed when direction/inversion changes after entry.
    pub fn effective_inverted(&self) -> bool {
        self.inverted
            ^ (self.orientation == BoxOrientation::Horizontal
                && self.direction == WidgetLayoutDirection::RightToLeft)
    }

    /// Display label: None suppresses text, Some("") keeps an empty area. Automatic labels
    /// use Rust decimal formatting and GTK's hair-space; locale translation is not consumed.
    pub fn display_text(&self) -> Option<String> {
        self.show_text.then(|| {
            self.text.clone().unwrap_or_else(|| {
                format!(
                    "{:.0}\u{200a}%",
                    self.fraction * PROGRESS_BAR_PERCENT_MULTIPLIER
                )
            })
        })
    }

    /// Source CSS endpoint classes for the trough and progress nodes.
    pub fn style_flags(&self) -> ProgressBarStyleFlags {
        let mut flags = ProgressBarStyleFlags {
            pulse: self.activity.is_some(),
            empty: false,
            full: false,
            touches_left: false,
            touches_right: false,
            touches_top: false,
            touches_bottom: false,
        };
        let (start, end) = if let Some(activity) = self.activity {
            (activity.position <= 0.0, activity.position >= 1.0)
        } else {
            flags.empty = self.fraction <= 0.0;
            flags.full = self.fraction >= 1.0;
            (
                !self.effective_inverted() || flags.full,
                self.effective_inverted() || flags.full,
            )
        };
        match self.orientation {
            BoxOrientation::Horizontal => {
                flags.touches_left = start;
                flags.touches_right = end;
            }
            BoxOrientation::Vertical => {
                flags.touches_top = start;
                flags.touches_bottom = end;
            }
        }
        flags
    }

    /// Source request combination after caller styling and measurement; native fonts and base
    /// margins are ignored. Shaped ellipsis minima must come from the caller.
    pub fn measure(
        &self,
        metrics: ProgressBarLayoutMetrics,
    ) -> Result<BoxMeasurement, ProgressBarError> {
        let zero = RequestedSize::new(0, 0)?;
        let text = if self.show_text {
            metrics.text
        } else {
            BoxMeasurement {
                horizontal: zero,
                vertical: zero,
            }
        };
        let horizontal = combine_requests(
            metrics.trough.horizontal,
            text.horizontal,
            self.orientation == BoxOrientation::Vertical,
        )?;
        let vertical = combine_requests(
            metrics.trough.vertical,
            text.vertical,
            self.orientation == BoxOrientation::Horizontal,
        )?;
        Ok(BoxMeasurement {
            horizontal,
            vertical,
        })
    }

    /// Derive trough/progress/text rectangles from state and caller metrics; trough anchors
    /// bottom/right. Rectangles may exceed bounds (caller clips); undersized requests error.
    pub fn geometry(
        &self,
        bounds: PixelRect,
        metrics: ProgressBarLayoutMetrics,
    ) -> Result<ProgressBarGeometry, ProgressBarError> {
        for size in [
            bounds.width(),
            bounds.height(),
            metrics.progress_minimum_width,
            metrics.progress_minimum_height,
        ] {
            validate_size(size)?;
        }
        let measured = self.measure(metrics)?;
        if bounds.width() < measured.horizontal.minimum()
            || bounds.height() < measured.vertical.minimum()
        {
            return Err(ProgressBarError::BelowMinimum);
        }
        let horizontal = self.orientation == BoxOrientation::Horizontal;
        let (bar_width, bar_height) = if horizontal {
            (bounds.width(), metrics.trough.vertical.minimum())
        } else {
            (metrics.trough.horizontal.minimum(), bounds.height())
        };
        let trough = offset_rectangle(
            bounds,
            i64::from(bounds.width()) - i64::from(bar_width),
            i64::from(bounds.height()) - i64::from(bar_height),
            bar_width,
            bar_height,
        )?;
        let width = i64::from(metrics.progress_minimum_width);
        let height = i64::from(metrics.progress_minimum_height);
        let trough_width = i64::from(trough.width());
        let trough_height = i64::from(trough.height());
        let edges = i64::from(BOX_PADDING_EDGES);
        // Main-axis extent and offset; the cross axis centers the progress node.
        let (extent, main_offset) = {
            let (minimum, available) = if horizontal {
                (width, trough_width)
            } else {
                (height, trough_height)
            };
            if self.activity.is_some() {
                let extent =
                    minimum + (available - minimum) / i64::from(PROGRESS_BAR_ACTIVITY_BLOCKS);
                (extent, 0)
            } else {
                let extent =
                    truncated_value(minimum as f64 + (available - minimum) as f64 * self.fraction)?;
                let offset = if self.effective_inverted() {
                    available - extent
                } else {
                    0
                };
                (extent, offset)
            }
        };
        let (x, y, progress_width, progress_height) = if horizontal {
            (
                main_offset,
                (trough_height - height) / edges,
                extent,
                height,
            )
        } else {
            ((trough_width - width) / edges, main_offset, width, extent)
        };
        let mut progress_x = trough
            .x()
            .checked_add(x)
            .ok_or(ProgressBarError::ArithmeticOverflow)?;
        let mut progress_y = trough
            .y()
            .checked_add(y)
            .ok_or(ProgressBarError::ArithmeticOverflow)?;
        if let Some(activity) = self.activity {
            if horizontal {
                progress_x = activity_coordinate(
                    trough.x(),
                    activity.position,
                    trough_width - progress_width,
                )?;
            } else {
                progress_y = activity_coordinate(
                    trough.y(),
                    activity.position,
                    trough_height - progress_height,
                )?;
            }
        }
        let progress = PixelRect::new(
            progress_x,
            progress_y,
            narrow_extent(progress_width)?,
            narrow_extent(progress_height)?,
        )?;
        let text = if self.show_text {
            let text_width = metrics
                .text
                .horizontal
                .natural()
                .clamp(metrics.text.horizontal.minimum(), bounds.width());
            let text_height = metrics.text.vertical.minimum();
            let free_width = i64::from(bounds.width()) - i64::from(text_width);
            let (x, y) = if horizontal {
                (free_width / edges, 0)
            } else {
                (
                    free_width,
                    (i64::from(bounds.height()) - i64::from(text_height)) / edges,
                )
            };
            Some(offset_rectangle(bounds, x, y, text_width, text_height)?)
        } else {
            None
        };
        Ok(ProgressBarGeometry {
            bounds,
            trough,
            progress,
            text,
            flags: self.style_flags(),
            ellipsize: self.ellipsize,
        })
    }
}

/// Endpoint classes; empty/full apply only in determinate mode. Touches fields describe
/// physical edges.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProgressBarStyleFlags {
    pub pulse: bool,
    pub empty: bool,
    pub full: bool,
    pub touches_left: bool,
    pub touches_right: bool,
    pub touches_top: bool,
    pub touches_bottom: bool,
}

/// Caller-styled logical requests before base adjustment; text includes caller-resolved ellipsis.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProgressBarLayoutMetrics {
    pub trough: BoxMeasurement,
    pub text: BoxMeasurement,
    pub progress_minimum_width: u32,
    pub progress_minimum_height: u32,
}

impl ProgressBarLayoutMetrics {
    /// Legacy source fallback geometry without CSS/font measurement. Text requests
    /// are zero until supplied by the caller; this is not a native default theme.
    pub fn legacy(orientation: BoxOrientation) -> Self {
        let (width, height, progress_width, progress_height) = match orientation {
            BoxOrientation::Horizontal => (
                PROGRESS_BAR_LEGACY_HORIZONTAL_WIDTH,
                PROGRESS_BAR_LEGACY_HORIZONTAL_HEIGHT,
                0,
                PROGRESS_BAR_LEGACY_HORIZONTAL_HEIGHT,
            ),
            BoxOrientation::Vertical => (
                PROGRESS_BAR_LEGACY_VERTICAL_WIDTH,
                PROGRESS_BAR_LEGACY_VERTICAL_HEIGHT,
                PROGRESS_BAR_LEGACY_VERTICAL_WIDTH,
                0,
            ),
        };
        let zero = RequestedSize::new(0, 0).expect("zero static request is valid");
        Self {
            trough: BoxMeasurement {
                horizontal: RequestedSize::new(width, width)
                    .expect("GTK legacy width fits the signed domain"),
                vertical: RequestedSize::new(height, height)
                    .expect("GTK legacy height fits the signed domain"),
            },
            text: BoxMeasurement {
                horizontal: zero,
                vertical: zero,
            },
            progress_minimum_width: progress_width,
            progress_minimum_height: progress_height,
        }
    }
}

/// Logical rectangles from caller bounds; progress may exceed bounds.
/// None text suppresses its area; the painter consumes the ellipsize mode.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProgressBarGeometry {
    pub bounds: PixelRect,
    pub trough: PixelRect,
    pub progress: PixelRect,
    pub text: Option<PixelRect>,
    pub flags: ProgressBarStyleFlags,
    pub ellipsize: ProgressBarEllipsize,
}

/// Property identity shared by typed setters and the local notify signal; variant order
/// matches PROGRESS_NOTIFY_DETAILS.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProgressBarProperty {
    Fraction,
    PulseStep,
    Text,
    ShowText,
    Ellipsize,
    Orientation,
    Inverted,
}

const PROGRESS_PROPERTIES: [ProgressBarProperty; 7] = [
    ProgressBarProperty::Fraction,
    ProgressBarProperty::PulseStep,
    ProgressBarProperty::Text,
    ProgressBarProperty::ShowText,
    ProgressBarProperty::Ellipsize,
    ProgressBarProperty::Orientation,
    ProgressBarProperty::Inverted,
];

const PROGRESS_NOTIFY_DETAILS: [&str; PROGRESS_PROPERTIES.len()] = [
    "fraction",
    "pulse-step",
    "text",
    "show-text",
    "ellipsize",
    "orientation",
    "inverted",
];

impl ProgressBarProperty {
    const fn name(self) -> &'static str {
        PROGRESS_NOTIFY_DETAILS[self as usize]
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum ProgressBarValue {
    Fraction(f64),
    PulseStep(f64),
    Text(Option<String>),
    ShowText(bool),
    Ellipsize(ProgressBarEllipsize),
    Orientation(BoxOrientation),
    Inverted(bool),
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProgressBarPropertyNotification {
    pub property: ProgressBarProperty,
    pub value: ProgressBarValue,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProgressBarError {
    Widget(WidgetError),
    NonFinite,
    /// Finite direct-setter steps overflow the derived activity displacement.
    NonFiniteActivity,
    TimeWentBackwards,
    Clock(crate::frame_pacing::GdkFrameClockError),
    /// Embedded NUL has no equivalent complete C-string label.
    EmbeddedNul,
    /// Owner allocation is below the source-combined supplied request minimum.
    BelowMinimum,
    /// Logical size/intermediate or float-to-signed coordinate is unsupported.
    ArithmeticOverflow,
    Request(LayoutError),
    Geometry(GeometryError),
    InvalidPropertyValue(ProgressBarProperty),
}

impl From<WidgetError> for ProgressBarError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<LayoutError> for ProgressBarError {
    fn from(error: LayoutError) -> Self {
        Self::Request(error)
    }
}

impl From<GeometryError> for ProgressBarError {
    fn from(error: GeometryError) -> Self {
        Self::Geometry(error)
    }
}

impl fmt::Display for ProgressBarError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "progress bar error: {self:?}")
    }
}

impl std::error::Error for ProgressBarError {}

/// Failures of the default class's measurement and painting; missing services and
/// unsupported CSS stay explicit instead of producing a zero request or omitted text.
#[derive(Clone, Debug)]
pub enum ProgressBarClassError {
    Widget(WidgetError),
    MissingServices,
    MissingFontMap,
    MissingFont,
    Unsupported(&'static str),
    Stage {
        stage: &'static str,
        message: String,
    },
    Capacity,
}

impl fmt::Display for ProgressBarClassError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "progress class: {self:?}")
    }
}

impl std::error::Error for ProgressBarClassError {}

impl From<WidgetError> for ProgressBarClassError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

fn progress_class_stage(stage: &'static str, error: impl fmt::Debug) -> ProgressBarClassError {
    ProgressBarClassError::Stage {
        stage,
        message: format!("{error:?}"),
    }
}

struct Inner {
    widget: WidgetState,
    state: RefCell<ProgressBarSnapshot>,
    tick: Cell<Option<WidgetTickId>>,
    class_error: RefCell<Option<ProgressBarClassError>>,
    style_context: crate::style_context::StyleContext,
    text_style: RefCell<Option<ProgressTextStyle>>,
}

/// The named "text" CSS child, present while show-text is set. Its last font signature
/// decides whether a style change resizes or only redraws, as GTK's text-size check does.
struct ProgressTextStyle {
    child: StyleChild,
    handler: HandlerId,
    signature: RefCell<Option<ProgressTextSignature>>,
}

#[derive(Clone, PartialEq)]
struct ProgressTextSignature {
    font: Option<crate::text_attributes::TextFontDescription>,
    child_font_size: f64,
}

impl Drop for ProgressTextStyle {
    fn drop(&mut self) {
        self.child.disconnect_changed(self.handler);
        self.child.detach();
    }
}

/// Shared base identity for owning containers; downgraded handles avoid callback cycles.
#[derive(Clone)]
pub struct ProgressBar {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakProgressBar {
    inner: Weak<Inner>,
}

impl WeakProgressBar {
    pub fn upgrade(&self) -> Option<ProgressBar> {
        self.inner.upgrade().map(|inner| ProgressBar { inner })
    }
}

impl Default for ProgressBar {
    fn default() -> Self {
        Self::new()
    }
}

impl WidgetObject for ProgressBar {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }
}

impl ProgressBar {
    /// Source defaults: hidden/sensitive, horizontal/LTR, fraction0, pulse_step0.1,
    /// no text/show-text/ellipsize/inversion/activity. No physical clock is read.
    pub fn new() -> Self {
        let progress = Self {
            inner: Rc::new_cyclic(|weak| {
                let widget = WidgetState::with_builtin_class(
                    Rc::new(ProgressBarWidgetClass(weak.clone())),
                    "GtkProgressBar",
                    "progressbar",
                );
                let style_context = widget.get_style_context().expect("fresh progress context");
                Inner {
                    widget,
                    state: RefCell::new(ProgressBarSnapshot {
                        text: None,
                        show_text: false,
                        fraction: 0.0,
                        pulse_step: DEFAULT_PROGRESS_BAR_PULSE_STEP,
                        orientation: BoxOrientation::Horizontal,
                        inverted: false,
                        direction: WidgetLayoutDirection::LeftToRight,
                        ellipsize: ProgressBarEllipsize::None,
                        activity: None,
                    }),
                    tick: Cell::new(None),
                    class_error: RefCell::new(None),
                    style_context,
                    text_style: RefCell::new(None),
                }
            }),
        };
        let weak = progress.downgrade();
        progress
            .widget()
            .set_owned_body_capture(move || {
                weak.upgrade().map(crate::widget_object::OwnedWidget::new)
            })
            .expect("fresh progress body capture");
        progress
            .inner
            .style_context
            .add_class("horizontal")
            .expect("fresh progress orientation class");
        progress
    }

    pub fn widget(&self) -> WidgetState {
        self.inner.widget.clone()
    }

    pub fn downgrade(&self) -> WeakProgressBar {
        WeakProgressBar {
            inner: Rc::downgrade(&self.inner),
        }
    }

    /// Current state with the widget's current text direction.
    pub fn snapshot(&self) -> ProgressBarSnapshot {
        let mut snapshot = self.inner.state.borrow().clone();
        snapshot.direction = self.widget().direction();
        snapshot
    }

    pub fn fraction(&self) -> f64 {
        self.inner.state.borrow().fraction
    }

    pub fn pulse_step(&self) -> f64 {
        self.inner.state.borrow().pulse_step
    }

    pub fn inverted(&self) -> bool {
        self.inner.state.borrow().inverted
    }

    pub fn show_text(&self) -> bool {
        self.inner.state.borrow().show_text
    }

    pub fn ellipsize(&self) -> ProgressBarEllipsize {
        self.inner.state.borrow().ellipsize
    }

    pub fn text(&self) -> Option<String> {
        self.inner.state.borrow().text.clone()
    }

    pub fn orientation(&self) -> BoxOrientation {
        self.inner.state.borrow().orientation
    }

    /// Live tick eligibility; a destroyed widget keeps its activity state but stops ticking.
    pub fn is_activity_mode(&self) -> bool {
        !self.inner.widget.is_destroyed() && self.inner.state.borrow().activity.is_some()
    }

    fn notify(&self, property: ProgressBarProperty) {
        self.widget().notify_property(property.name());
    }

    /// Clamp a finite fraction and leave activity mode; always allocates and notifies.
    pub fn set_fraction(&self, fraction: f64) -> Result<(), ProgressBarError> {
        // Terminal destroy: a destroyed bar keeps its last state.
        self.widget().ensure_live()?;
        if !fraction.is_finite() {
            return Err(ProgressBarError::NonFinite);
        }
        let leaving_activity = {
            let mut state = self.inner.state.borrow_mut();
            state.fraction = fraction.clamp(0.0, 1.0);
            state.activity.take().is_some()
        };
        if leaving_activity {
            if let Some(tick) = self.inner.tick.take() {
                self.widget().remove_tick_callback(tick);
            }
            self.widget().queue_resize()?;
        }
        self.widget().queue_allocate()?;
        self.notify(ProgressBarProperty::Fraction);
        Ok(())
    }

    /// Direct GTK setter: any finite step is kept unclamped (useful range [0,1]); notifies even
    /// for identical values. Never touches ticks or layout.
    pub fn set_pulse_step(&self, step: f64) -> Result<(), ProgressBarError> {
        // Terminal destroy: a destroyed bar keeps its last state.
        self.widget().ensure_live()?;
        if !step.is_finite() {
            return Err(ProgressBarError::NonFinite);
        }
        self.inner.state.borrow_mut().pulse_step = step;
        self.notify(ProgressBarProperty::PulseStep);
        Ok(())
    }

    /// Replace the label; None and Some("") stay distinct. Resizes, then notifies.
    pub fn set_text(&self, text: Option<&str>) -> Result<(), ProgressBarError> {
        // Terminal destroy: a destroyed bar keeps its last state.
        self.widget().ensure_live()?;
        if self.inner.state.borrow().text.as_deref() == text {
            return Ok(());
        }
        if text.is_some_and(|text| text.contains('\0')) {
            return Err(ProgressBarError::EmbeddedNul);
        }
        self.inner.state.borrow_mut().text = text.map(str::to_owned);
        self.widget().queue_resize()?;
        self.notify(ProgressBarProperty::Text);
        Ok(())
    }

    /// Create or detach the named text style node, then resize and notify. A style node
    /// failure is kept for take_class_error and does not stop the change.
    pub fn set_show_text(&self, show: bool) -> Result<(), ProgressBarError> {
        // Terminal destroy: a destroyed bar keeps its last state.
        self.widget().ensure_live()?;
        if self.inner.state.borrow().show_text == show {
            return Ok(());
        }
        self.inner.state.borrow_mut().show_text = show;
        let style = if show {
            self.new_text_style()
                .map_err(|error| self.record_class_error(progress_class_stage("text style", error)))
                .ok()
        } else {
            None
        };
        drop(self.inner.text_style.replace(style));
        self.widget().queue_resize()?;
        self.notify(ProgressBarProperty::ShowText);
        Ok(())
    }

    fn new_text_style(&self) -> Result<ProgressTextStyle, StyleContextError> {
        let flags = self.style_flags()?;
        let child = self.inner.style_context.named_child("text", &[], flags)?;
        let weak = self.downgrade();
        let handler = child.connect_changed(move |_| {
            if let Some(owner) = weak.upgrade() {
                owner.text_style_changed();
            }
        });
        let signature = self.text_style_signature(&child).ok();
        Ok(ProgressTextStyle {
            child,
            handler,
            signature: RefCell::new(signature),
        })
    }

    fn style_flags(&self) -> Result<crate::widget_path::WidgetPathState, StyleContextError> {
        crate::widget_path::WidgetPathState::from_bits(self.widget().get_state_flags().bits())
            .map_err(StyleContextError::Path)
    }

    fn text_style_signature(
        &self,
        child: &StyleChild,
    ) -> Result<ProgressTextSignature, StyleContextError> {
        Ok(ProgressTextSignature {
            font: self
                .inner
                .style_context
                .get_font_for_render(self.style_flags()?)?,
            child_font_size: child.capture()?.computed().font_size,
        })
    }

    // Resize when the font signature changed or is unknown; otherwise only redraw.
    fn text_style_changed(&self) {
        let affects_size = {
            let styles = self.inner.text_style.borrow();
            let Some(style) = styles.as_ref() else {
                return;
            };
            let signature = self.text_style_signature(&style.child).ok();
            let previous = style.signature.replace(signature.clone());
            signature.is_none() || previous != signature
        };
        let _ = if affects_size {
            self.widget().queue_resize()
        } else {
            self.widget().queue_draw()
        };
    }

    /// Notifies before resizing, matching the source setter order.
    pub fn set_ellipsize(&self, ellipsize: ProgressBarEllipsize) -> Result<(), ProgressBarError> {
        // Terminal destroy: a destroyed bar keeps its last state.
        self.widget().ensure_live()?;
        if self.ellipsize() == ellipsize {
            return Ok(());
        }
        self.inner.state.borrow_mut().ellipsize = ellipsize;
        self.notify(ProgressBarProperty::Ellipsize);
        self.widget().queue_resize()?;
        Ok(())
    }

    /// Store orientation and swap the orientation style class without resetting activity.
    pub fn set_orientation(&self, orientation: BoxOrientation) -> Result<(), ProgressBarError> {
        // Terminal destroy: a destroyed bar keeps its last state.
        self.widget().ensure_live()?;
        if self.orientation() == orientation {
            return Ok(());
        }
        self.inner.state.borrow_mut().orientation = orientation;
        let (old, new) = match orientation {
            BoxOrientation::Horizontal => ("vertical", "horizontal"),
            BoxOrientation::Vertical => ("horizontal", "vertical"),
        };
        let context = &self.inner.style_context;
        context.remove_class(old);
        if let Err(error) = context.add_class(new) {
            self.record_class_error(progress_class_stage("orientation class", error));
            return Err(WidgetError::HierarchyUnavailable.into());
        }
        self.widget().queue_resize()?;
        self.notify(ProgressBarProperty::Orientation);
        Ok(())
    }

    /// Store inversion without changing existing activity position or direction.
    pub fn set_inverted(&self, inverted: bool) -> Result<(), ProgressBarError> {
        // Terminal destroy: a destroyed bar keeps its last state.
        self.widget().ensure_live()?;
        if self.inverted() == inverted {
            return Ok(());
        }
        self.inner.state.borrow_mut().inverted = inverted;
        self.widget().queue_resize()?;
        self.notify(ProgressBarProperty::Inverted);
        Ok(())
    }

    /// Bind the Widget direction; it affects determinate fill and the next activity entry,
    /// not an existing trajectory.
    pub fn set_direction(&self, direction: WidgetLayoutDirection) -> Result<(), ProgressBarError> {
        // Terminal destroy: a destroyed bar keeps its last state.
        self.widget().ensure_live()?;
        if self.widget().direction() == direction {
            return Ok(());
        }
        self.widget().set_direction(Some(direction))?;
        self.widget().queue_allocate()?;
        self.widget().queue_draw()?;
        Ok(())
    }

    /// Enter activity (registering its tick and resizing), then record the pulse time.
    /// A backwards time fails after entry; the activity mode stays entered.
    pub fn pulse(&self, now_ns: u64) -> Result<(), ProgressBarError> {
        // Terminal destroy: a destroyed bar keeps its last state.
        self.widget().ensure_live()?;
        if self.inner.state.borrow().activity.is_none() {
            let inverted = self.snapshot().effective_inverted();
            self.inner.state.borrow_mut().activity = Some(ProgressBarActivity {
                position: if inverted { 1.0 } else { 0.0 },
                direction: if inverted {
                    ProgressBarActivityDirection::Backward
                } else {
                    ProgressBarActivityDirection::Forward
                },
                previous_pulse_ns: 0,
                latest_pulse_ns: 0,
                last_frame_ns: None,
                iteration: 0.0,
                last_iteration: 0.0,
            });
            self.start_activity_tick()?;
            self.widget().queue_resize()?;
        }
        let mut state = self.inner.state.borrow_mut();
        let Some(activity) = state.activity.as_mut() else {
            return Ok(());
        };
        if now_ns < activity.latest_pulse_ns {
            return Err(ProgressBarError::TimeWentBackwards);
        }
        if activity.latest_pulse_ns != now_ns {
            activity.previous_pulse_ns = activity.latest_pulse_ns;
            activity.latest_pulse_ns = now_ns;
        }
        Ok(())
    }

    /// Pulse with the attached frame clock's current monotonic time.
    pub fn pulse_now(&self) -> Result<(), ProgressBarError> {
        let clock = self
            .widget()
            .attached_frame_clock()
            .ok_or(WidgetError::HierarchyUnavailable)?;
        let time = clock
            .observe_monotonic_time()
            .map_err(ProgressBarError::Clock)?;
        self.pulse(microseconds_to_ns(time)?)
    }

    /// Advance the activity tracker to a frame time; backwards frames add no delta and a
    /// pulse cadence older than three intervals stops movement until the next pulse.
    pub fn advance_frame(&self, now_ns: u64) -> Result<(), ProgressBarError> {
        let mut state = self.inner.state.borrow().clone();
        let pulse_step = state.pulse_step;
        let Some(activity) = state.activity.as_mut() else {
            return Ok(());
        };
        if activity.previous_pulse_ns == 0 && activity.latest_pulse_ns == 0 {
            return Ok(());
        }
        match activity.last_frame_ns.filter(|previous| *previous != 0) {
            Some(previous) if now_ns >= previous => {
                activity.iteration +=
                    (now_ns - previous) as f64 / PROGRESS_BAR_TRACKER_DURATION_NS as f64;
                activity.last_frame_ns = Some(now_ns);
            }
            None => activity.last_frame_ns = Some(now_ns),
            Some(_) => {}
        }
        let pulse_iterations = (activity.latest_pulse_ns - activity.previous_pulse_ns) as f64
            / PROGRESS_BAR_TRACKER_DURATION_NS as f64;
        let current_iterations = (i128::from(now_ns) - i128::from(activity.previous_pulse_ns))
            as f64
            / PROGRESS_BAR_TRACKER_DURATION_NS as f64;
        let displacement = pulse_step * (activity.iteration - activity.last_iteration)
            / pulse_iterations.max(current_iterations);
        activity.last_iteration = activity.iteration;
        let expired =
            current_iterations > f64::from(PROGRESS_BAR_PULSE_TIMEOUT_INTERVALS) * pulse_iterations;
        if expired {
            activity.previous_pulse_ns = 0;
        } else {
            if !displacement.is_finite() {
                return Err(ProgressBarError::NonFiniteActivity);
            }
            match activity.direction {
                ProgressBarActivityDirection::Forward => {
                    activity.position += displacement;
                    if activity.position > 1.0 {
                        activity.position = 1.0;
                        activity.direction = ProgressBarActivityDirection::Backward;
                    }
                }
                ProgressBarActivityDirection::Backward => {
                    activity.position -= displacement;
                    if activity.position <= 0.0 {
                        activity.position = 0.0;
                        activity.direction = ProgressBarActivityDirection::Forward;
                    }
                }
            }
            if !activity.position.is_finite() {
                return Err(ProgressBarError::NonFiniteActivity);
            }
        }
        *self.inner.state.borrow_mut() = state;
        if !expired {
            self.widget().queue_allocate()?;
            self.widget().queue_draw()?;
        }
        Ok(())
    }

    // The tick advances activity from the frame clock and retires itself when activity ends
    // or the tick was replaced; advance errors leave the state unchanged for that frame.
    fn start_activity_tick(&self) -> Result<(), ProgressBarError> {
        if self.inner.tick.get().is_some() {
            return Ok(());
        }
        let weak = self.downgrade();
        let registration = Rc::new(Cell::new(None));
        let own_registration = registration.clone();
        let tick = self.widget().add_tick_callback(move |event| {
            let Some(progress) = weak.upgrade() else {
                return false;
            };
            let Some(own_tick) = own_registration.get() else {
                return true;
            };
            if progress.inner.tick.get() != Some(own_tick) {
                return false;
            }
            if !progress.is_activity_mode() {
                progress.inner.tick.set(None);
                return false;
            }
            if let Ok(time) = event
                .clock
                .get_frame_time()
                .map_err(ProgressBarError::Clock)
            {
                let _ = microseconds_to_ns(time).and_then(|time| progress.advance_frame(time));
            }
            progress.inner.tick.get() == Some(own_tick) && progress.is_activity_mode()
        })?;
        registration.set(Some(tick));
        self.inner.tick.set(Some(tick));
        Ok(())
    }

    pub fn property(&self, property: ProgressBarProperty) -> ProgressBarValue {
        match property {
            ProgressBarProperty::Fraction => ProgressBarValue::Fraction(self.fraction()),
            ProgressBarProperty::PulseStep => ProgressBarValue::PulseStep(self.pulse_step()),
            ProgressBarProperty::Text => ProgressBarValue::Text(self.text()),
            ProgressBarProperty::ShowText => ProgressBarValue::ShowText(self.show_text()),
            ProgressBarProperty::Ellipsize => ProgressBarValue::Ellipsize(self.ellipsize()),
            ProgressBarProperty::Orientation => ProgressBarValue::Orientation(self.orientation()),
            ProgressBarProperty::Inverted => ProgressBarValue::Inverted(self.inverted()),
        }
    }

    /// GObject-style property assignment under a notify freeze. Fraction and pulse-step must
    /// lie in [0,1]; text also gets the implicit property notify, deduplicated by the freeze.
    pub fn set_property(&self, value: ProgressBarValue) -> Result<(), ProgressBarError> {
        let _freeze = self.widget().freeze_property_notify();
        let unit = |value: f64, property| {
            if !value.is_finite() {
                Err(ProgressBarError::NonFinite)
            } else if !(0.0..=1.0).contains(&value) {
                Err(ProgressBarError::InvalidPropertyValue(property))
            } else {
                Ok(value)
            }
        };
        match value {
            ProgressBarValue::Fraction(value) => {
                self.set_fraction(unit(value, ProgressBarProperty::Fraction)?)
            }
            ProgressBarValue::PulseStep(value) => {
                self.set_pulse_step(unit(value, ProgressBarProperty::PulseStep)?)
            }
            ProgressBarValue::Text(value) => {
                self.set_text(value.as_deref())?;
                self.notify(ProgressBarProperty::Text);
                Ok(())
            }
            ProgressBarValue::ShowText(value) => self.set_show_text(value),
            ProgressBarValue::Ellipsize(value) => self.set_ellipsize(value),
            ProgressBarValue::Orientation(value) => self.set_orientation(value),
            ProgressBarValue::Inverted(value) => self.set_inverted(value),
        }
    }

    /// Deliver progress property notifications with the value read at delivery time.
    pub fn connect_property_notify(
        &self,
        callback: impl Fn(&ProgressBarPropertyNotification) + 'static,
    ) -> HandlerId {
        let weak = self.downgrade();
        self.widget()
            .connect_notify_details(&PROGRESS_NOTIFY_DETAILS, move |event| {
                let Some(progress) = weak.upgrade() else {
                    return;
                };
                let Some(index) = PROGRESS_NOTIFY_DETAILS
                    .iter()
                    .position(|n| *n == event.name)
                else {
                    return;
                };
                let property = PROGRESS_PROPERTIES[index];
                callback(&ProgressBarPropertyNotification {
                    property,
                    value: progress.property(property),
                });
            })
    }

    pub fn disconnect_property_notify(&self, handler: HandlerId) -> bool {
        self.widget().disconnect_notify(handler)
    }

    pub fn take_class_error(&self) -> Option<ProgressBarClassError> {
        self.inner.class_error.borrow_mut().take()
    }

    fn record_class_error(&self, error: ProgressBarClassError) {
        self.inner.class_error.replace(Some(error));
    }
}

fn microseconds_to_ns(time: i64) -> Result<u64, ProgressBarError> {
    u64::try_from(time)
        .ok()
        .and_then(|time| time.checked_mul(PROGRESS_BAR_NS_PER_US))
        .ok_or(ProgressBarError::ArithmeticOverflow)
}

fn validate_size(size: u32) -> Result<(), ProgressBarError> {
    if size > MAX_PIXEL_COUNT {
        Err(ProgressBarError::ArithmeticOverflow)
    } else {
        Ok(())
    }
}

fn combine_requests(
    first: RequestedSize,
    second: RequestedSize,
    sum: bool,
) -> Result<RequestedSize, ProgressBarError> {
    let (minimum, natural) = if sum {
        (
            first.minimum().checked_add(second.minimum()),
            first.natural().checked_add(second.natural()),
        )
    } else {
        (
            Some(first.minimum().max(second.minimum())),
            Some(first.natural().max(second.natural())),
        )
    };
    Ok(RequestedSize::new(
        minimum.ok_or(ProgressBarError::ArithmeticOverflow)?,
        natural.ok_or(ProgressBarError::ArithmeticOverflow)?,
    )?)
}

fn narrow_extent(value: i64) -> Result<u32, ProgressBarError> {
    let value = u32::try_from(value).map_err(|_| ProgressBarError::ArithmeticOverflow)?;
    validate_size(value)?;
    Ok(value)
}

fn truncated_value(value: f64) -> Result<i64, ProgressBarError> {
    // i64::MAX rounds up to the excluded 2^63 boundary as f64. Preserve the
    // strict upper comparison before converting instead of saturating silently.
    if !value.is_finite() || value < i64::MIN as f64 || value >= i64::MAX as f64 {
        return Err(ProgressBarError::ArithmeticOverflow);
    }
    Ok(value.trunc() as i64)
}

fn activity_coordinate(origin: i64, position: f64, extent: i64) -> Result<i64, ProgressBarError> {
    // GTK converts the whole origin+fraction expression to a signed coordinate; truncating the
    // offset first differs at negative origins. Avoid rounding large integer origins through f64.
    let offset = position * extent as f64;
    let coordinate = origin
        .checked_add(truncated_value(offset)?)
        .ok_or(ProgressBarError::ArithmeticOverflow)?;
    let adjust = if coordinate < 0 && offset.fract() > 0.0 {
        1
    } else if coordinate > 0 && offset.fract() < 0.0 {
        -1
    } else {
        0
    };
    coordinate
        .checked_add(adjust)
        .ok_or(ProgressBarError::ArithmeticOverflow)
}

fn offset_rectangle(
    parent: PixelRect,
    x: i64,
    y: i64,
    width: u32,
    height: u32,
) -> Result<PixelRect, ProgressBarError> {
    Ok(PixelRect::new(
        parent
            .x()
            .checked_add(x)
            .ok_or(ProgressBarError::ArithmeticOverflow)?,
        parent
            .y()
            .checked_add(y)
            .ok_or(ProgressBarError::ArithmeticOverflow)?,
        width,
        height,
    )?)
}

struct ProgressText {
    services: Rc<crate::widget::LabelRenderServices>,
    font: std::sync::Arc<crate::font::Font>,
    size: f64,
    direction: crate::text_run::TextShapeDirection,
}

struct ProgressBarWidgetClass(Weak<Inner>);

impl ProgressBarWidgetClass {
    // Build a capture from the live owner and run one class operation; failures are kept
    // for take_class_error.
    fn run<T>(
        &self,
        operation: impl FnOnce(&ProgressBarClassCapture) -> Result<T, ProgressBarClassError>,
    ) -> Option<T> {
        let owner = ProgressBar {
            inner: self.0.upgrade()?,
        };
        let result = ProgressBarClassCapture::new(owner.clone()).and_then(|c| operation(&c));
        result.map_err(|error| owner.record_class_error(error)).ok()
    }

    fn measure(&self, axis: WidgetLayoutAxis) -> WidgetAxisSize {
        self.run(|capture| capture.measure(axis))
            .unwrap_or(WidgetAxisSize {
                minimum: -1,
                natural: -1,
            })
    }
}

impl WidgetClass for ProgressBarWidgetClass {
    fn get_preferred_width(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal)
    }

    fn get_preferred_height(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical)
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        rectangle: crate::geometry::GdkRectangle,
        _baseline: i32,
    ) -> Result<(), WidgetClassError> {
        self.run(|capture| capture.geometry(rectangle))
            .ok_or(WidgetClassError::InvalidRequest)?;
        widget.set_allocation(rectangle)
    }

    fn draw(&self, draw: &crate::widget::WidgetDraw) -> bool {
        self.run(|capture| capture.draw(draw));
        false
    }
}

/// Styles and metrics resolved for one measure, allocate or draw pass.
struct ProgressBarClassCapture {
    owner: ProgressBar,
    source: ProgressBarSnapshot,
    root: StyleCapture,
    trough: StyleCapture,
    progress: StyleCapture,
    text_style: Option<StyleCapture>,
    text: Option<ProgressText>,
    metrics: ProgressBarLayoutMetrics,
    insets: [u32; 4],
}

impl ProgressBarClassCapture {
    fn new(owner: ProgressBar) -> Result<Self, ProgressBarClassError> {
        let source = owner.snapshot();
        let widget = owner.widget();
        widget
            .ensure_computed_style()
            .map_err(|error| progress_class_stage("style admission", error))?;
        let context = &owner.inner.style_context;
        let node_flags = source.style_flags();
        let classes = |list: &[(bool, &'static str)]| -> Vec<&'static str> {
            list.iter()
                .filter_map(|(present, class)| present.then_some(*class))
                .collect()
        };
        let trough_classes = classes(&[(node_flags.empty, "empty"), (node_flags.full, "full")]);
        let progress_classes = classes(&[
            (node_flags.pulse, "pulse"),
            (node_flags.touches_left, "left"),
            (node_flags.touches_right, "right"),
            (node_flags.touches_top, "top"),
            (node_flags.touches_bottom, "bottom"),
        ]);
        let root = context
            .capture()
            .map_err(|error| progress_class_stage("root style", error))?;
        let flags = context.get_state();
        let trough = context
            .capture()
            .and_then(|style| style.child("trough", &trough_classes, flags))
            .map_err(|error| progress_class_stage("trough style", error))?;
        let progress = context
            .capture()
            .and_then(|style| style.child("trough", &trough_classes, flags))
            .and_then(|style| style.child("progress", &progress_classes, flags))
            .map_err(|error| progress_class_stage("progress style", error))?;
        let text_style = if source.show_text {
            let styles = owner.inner.text_style.borrow();
            let child = styles.as_ref().ok_or(ProgressBarClassError::Unsupported(
                "missing text style node",
            ))?;
            Some(
                child
                    .child
                    .capture()
                    .map_err(|error| progress_class_stage("text style", error))?,
            )
        } else {
            None
        };
        let root_css = root.computed();
        let insets = progress_insets(root_css.clone())?;
        for style in [&trough, &progress].into_iter().chain(text_style.iter()) {
            if progress_insets(style.computed())? != [0; 4] {
                return Err(ProgressBarClassError::Unsupported("child gadget insets"));
            }
        }
        let mut metrics = ProgressBarLayoutMetrics::legacy(source.orientation);
        let trough_css = trough.computed();
        let progress_css = progress.computed();
        let positive_or = |value: u32, fallback: u32| if value > 0 { value } else { fallback };
        let trough_width = positive_or(
            trough_css.minimum_width,
            metrics.trough.horizontal.minimum(),
        );
        let trough_height =
            positive_or(trough_css.minimum_height, metrics.trough.vertical.minimum());
        metrics.trough = progress_measurement(trough_width, trough_width, trough_height)?;
        metrics.progress_minimum_width =
            positive_or(progress_css.minimum_width, metrics.progress_minimum_width);
        metrics.progress_minimum_height =
            positive_or(progress_css.minimum_height, metrics.progress_minimum_height);
        let text = match text_style.as_ref() {
            Some(style) => {
                let (text, measurement) =
                    measure_text(&widget, context, &source, style, root_css.font_size)?;
                metrics.text = measurement;
                Some(text)
            }
            None => None,
        };
        Ok(Self {
            owner,
            source,
            root,
            trough,
            progress,
            text_style,
            text,
            metrics,
            insets,
        })
    }

    fn measure(&self, axis: WidgetLayoutAxis) -> Result<WidgetAxisSize, ProgressBarClassError> {
        let measured = self
            .source
            .measure(self.metrics)
            .map_err(|error| progress_class_stage("request", error))?;
        let css = self.root.computed();
        let (request, first, last, minimum) = match axis {
            WidgetLayoutAxis::Horizontal => (
                measured.horizontal,
                self.insets[0],
                self.insets[2],
                css.minimum_width,
            ),
            WidgetLayoutAxis::Vertical => (
                measured.vertical,
                self.insets[1],
                self.insets[3],
                css.minimum_height,
            ),
        };
        let extent = |value: u32| {
            value
                .max(minimum)
                .checked_add(first)
                .and_then(|value| value.checked_add(last))
                .and_then(|value| i32::try_from(value).ok())
                .ok_or(ProgressBarClassError::Capacity)
        };
        Ok(WidgetAxisSize {
            minimum: extent(request.minimum())?,
            natural: extent(request.natural())?,
        })
    }

    fn geometry(
        &self,
        allocation: crate::geometry::GdkRectangle,
    ) -> Result<ProgressBarGeometry, ProgressBarClassError> {
        let bounds = progress_inset_rectangle(allocation_bounds(allocation)?, self.insets)?;
        self.source
            .geometry(bounds, self.metrics)
            .map_err(|error| progress_class_stage("geometry", error))
    }

    fn draw(&self, draw: &crate::widget::WidgetDraw) -> Result<(), ProgressBarClassError> {
        let allocation = self.owner.widget().allocation();
        let geometry = self.geometry(allocation)?;
        let bounds = allocation_bounds(allocation)?;
        let Some(clip) = draw.context.clip.intersection(bounds) else {
            return Ok(());
        };
        if !self.owner.widget().is_effectively_visible() {
            return Ok(());
        }
        for style in [&self.root, &self.trough, &self.progress]
            .into_iter()
            .chain(self.text_style.iter())
        {
            style
                .computed()
                .check_uniform_border_paint()
                .map_err(|error| progress_class_stage("gadget border colors", error))?;
        }
        let flatten = self
            .text
            .as_ref()
            .map_or_else(crate::vector_path::FlattenOptions::default, |text| {
                text.services.flatten
            });
        let fill = |rectangle, color, stage| {
            crate::widget_paint::rectangle_fill(rectangle, color, flatten)
                .map(|fill| crate::vector_render::VectorClippedFill { fill, clip: None }.into())
                .map_err(|error| progress_class_stage(stage, error))
        };
        // GTK's gadget background: the color in its clip box, then the image layers.
        let background = |style: &StyleCapture,
                          border_box: PixelRect,
                          clip: Option<PixelRect>,
                          stage: &'static str|
         -> Result<Vec<VectorClippedPaintFill>, ProgressBarClassError> {
            if border_box.is_empty() {
                return Ok(Vec::new());
            }
            let css = style.computed();
            if !css.border_radii.is_right_angled() {
                return crate::scale::ScalePainter::rounded_fills(
                    &css,
                    border_box,
                    clip.unwrap_or(border_box),
                    0,
                )
                .map_err(|error| progress_class_stage(stage, error));
            }
            let clip = clip
                .map(crate::vector_render::VectorClipRect::from_rect)
                .transpose()
                .map_err(|error| progress_class_stage(stage, error))?;
            style
                .computed()
                .background_fills(border_box, clip)
                .map_err(|error| progress_class_stage(stage, error))
        };
        let root = self.root.computed();
        let root_bounds = root
            .margin
            .inner_box(bounds)
            .map_err(|_| ProgressBarClassError::Capacity)?;
        let mut fills = background(&self.root, root_bounds, None, "root background")?;
        let progress_shown = geometry
            .progress
            .intersection(geometry.trough)
            .is_some_and(|rectangle| !rectangle.is_empty());
        let border = root.border_width;
        if border > root_bounds.width() / BOX_PADDING_EDGES
            || border > root_bounds.height() / BOX_PADDING_EDGES
        {
            return Err(ProgressBarClassError::Unsupported("undersized root border"));
        }
        let side_height = root_bounds.height() - border * BOX_PADDING_EDGES;
        let inner_y = root_bounds.y() + i64::from(border);
        for (x, y, width, height) in [
            (
                root_bounds.x(),
                root_bounds.y(),
                root_bounds.width(),
                border,
            ),
            (
                root_bounds.x(),
                root_bounds.bottom() - i64::from(border),
                root_bounds.width(),
                border,
            ),
            (root_bounds.x(), inner_y, border, side_height),
            (
                root_bounds.right() - i64::from(border),
                inner_y,
                border,
                side_height,
            ),
        ] {
            if width > 0 && height > 0 {
                let rectangle = PixelRect::new(x, y, width, height)
                    .map_err(|error| progress_class_stage("root border bounds", error))?;
                fills.push(fill(rectangle, root.border, "root border")?);
            }
        }
        if let (Some(text), Some(text_style)) = (&self.text, &self.text_style) {
            let trough = self.trough.computed();
            let progress = self.progress.computed();
            let mut normal = crate::widget_paint::WidgetPaintPalette {
                background: trough.background,
                border: trough.border,
                text: text_style.computed().color,
            };
            let mut active = crate::widget_paint::WidgetPaintPalette {
                background: progress.background,
                ..normal
            };
            // Background images paint with their gadget colors under the text, which then
            // draws over transparent palette backgrounds.
            if trough.background_image.is_some()
                || progress.background_image.is_some()
                || !trough.border_radii.is_right_angled()
                || !progress.border_radii.is_right_angled()
            {
                fills.extend(background(
                    &self.trough,
                    geometry.trough,
                    None,
                    "trough background",
                )?);
                if progress_shown {
                    fills.extend(background(
                        &self.progress,
                        geometry.progress,
                        Some(geometry.trough),
                        "progress background",
                    )?);
                }
                let transparent =
                    ProfiledColor::from_pixel(RgbaPixel::TRANSPARENT, RgbProfile::Srgb);
                normal.background = transparent;
                active.background = transparent;
            }
            let style = crate::widget_paint::WidgetPaintStyle {
                normal,
                disabled: normal,
                active,
                active_disabled: active,
                border_width: 0,
                padding: Default::default(),
                font_size: text.size,
                horizontal: crate::widget_paint::WidgetPaintAlignment::Start,
                vertical: crate::widget_paint::WidgetPaintAlignment::Start,
                missing_glyphs: text.services.missing_glyphs,
                kerning: crate::text_run::TextKerningPolicy::Disabled,
            };
            let paint = crate::widget_paint::WidgetPaintSnapshot::capture_progress_bar(
                &self.owner,
                geometry.bounds,
                self.metrics,
            )
            .map_err(|error| progress_class_stage("paint capture", error))?
            .paint_shaped(
                text.font.clone(),
                style,
                flatten,
                text.direction,
                &text.services.shaping,
            )
            .map_err(|error| progress_class_stage("text paint", error))?;
            for (index, fill) in paint.fills().iter().enumerate() {
                fills.push(
                    crate::vector_render::VectorClippedFill {
                        fill: fill.clone(),
                        clip: paint
                            .clips()
                            .and_then(|clips| clips.get(index))
                            .copied()
                            .flatten(),
                    }
                    .into(),
                );
            }
        } else {
            fills.extend(background(
                &self.trough,
                geometry.trough,
                None,
                "trough background",
            )?);
            if progress_shown {
                fills.extend(background(
                    &self.progress,
                    geometry.progress,
                    Some(geometry.trough),
                    "progress background",
                )?);
            }
        }
        let mut context = draw.context.clone();
        context.clip = clip;
        context
            .paint_vector_paints(&fills)
            .map_err(|error| progress_class_stage("vector paint", error))
    }
}

// Shape the label with the widget's services and font map; the ellipsized minimum is three
// approximate characters (matching explicit metrics, else measured from the font, as GtkLabel).
fn measure_text(
    widget: &WidgetState,
    context: &crate::style_context::StyleContext,
    source: &ProgressBarSnapshot,
    style: &StyleCapture,
    root_font_size: f64,
) -> Result<(ProgressText, BoxMeasurement), ProgressBarClassError> {
    let services = widget
        .effective_label_render_services()?
        .ok_or(ProgressBarClassError::MissingServices)?;
    let map = widget
        .effective_font_map()?
        .ok_or(ProgressBarClassError::MissingFontMap)?;
    let description = context
        .get_font_for_render(context.get_state())
        .map_err(|error| progress_class_stage("font description", error))?
        .ok_or(ProgressBarClassError::MissingFont)?;
    let font = map
        .resolve(&description)
        .map_err(|error| progress_class_stage("font catalog", error))?
        .font();
    let root_size =
        f64::from(description.size) / f64::from(crate::text_attributes::TEXT_FONT_SCALE);
    let css = style.computed();
    let size = if css.font_size != root_font_size {
        css.font_size
    } else {
        root_size
    };
    if !description.absolute_size || !size.is_finite() || size <= 0.0 {
        return Err(ProgressBarClassError::Unsupported(
            "unresolved logical font size",
        ));
    }
    let label = source.display_text().unwrap_or_default();
    let direction = progress_text_direction(&label, source.direction)?;
    let origin = crate::vector_path::PathPoint::new(0.0, 0.0)
        .map_err(|error| progress_class_stage("text origin", error))?;
    let mut options = crate::text_layout::ShapedTextLayoutOptions::new(
        origin,
        f64::from(MAX_PIXEL_COUNT),
        size,
        direction,
    );
    options.missing_glyphs = services.missing_glyphs;
    let layout = crate::text_layout::ShapedTextLayout::from_text(
        font.clone(),
        &label,
        options,
        &services.shaping,
    )
    .map_err(|error| progress_class_stage("text measurement", error))?;
    let natural = progress_pixels(
        layout
            .lines()
            .iter()
            .map(|line| line.width())
            .fold(0.0, f64::max),
    )?;
    let height = progress_pixels(layout.height())?;
    let minimum = if source.ellipsize == ProgressBarEllipsize::None {
        natural
    } else {
        let explicit = services.width_metrics.as_ref().filter(|widths| {
            std::sync::Arc::ptr_eq(&widths.font, &font) && widths.font_size == size
        });
        let metrics = match explicit {
            Some(widths) => widths.metrics,
            None => crate::widget::LabelWidthMetrics::from_font(
                font.clone(),
                size,
                &services.shaping,
                services.missing_glyphs,
            )
            .map_err(|error| progress_class_stage("font width metrics", error))?,
        };
        let width = metrics.approximate_character_width;
        if !width.is_finite() || width < 0.0 {
            return Err(ProgressBarClassError::Capacity);
        }
        progress_pixels(width.round())?
            .checked_mul(PROGRESS_BAR_ELLIPSIS_CHARACTERS)
            .ok_or(ProgressBarClassError::Capacity)?
    };
    let measurement = progress_measurement(
        minimum.max(css.minimum_width),
        natural.max(minimum).max(css.minimum_width),
        height.max(css.minimum_height),
    )?;
    Ok((
        ProgressText {
            services,
            font,
            size,
            direction,
        },
        measurement,
    ))
}

fn allocation_bounds(
    allocation: crate::geometry::GdkRectangle,
) -> Result<PixelRect, ProgressBarClassError> {
    PixelRect::new(
        i64::from(allocation.x),
        i64::from(allocation.y),
        u32::try_from(allocation.width).map_err(|_| ProgressBarClassError::Capacity)?,
        u32::try_from(allocation.height).map_err(|_| ProgressBarClassError::Capacity)?,
    )
    .map_err(|error| progress_class_stage("allocation bounds", error))
}

fn progress_inset_rectangle(
    bounds: PixelRect,
    insets: [u32; 4],
) -> Result<PixelRect, ProgressBarClassError> {
    let width = bounds
        .width()
        .checked_sub(insets[0])
        .and_then(|value| value.checked_sub(insets[2]))
        .ok_or(ProgressBarClassError::Capacity)?;
    let height = bounds
        .height()
        .checked_sub(insets[1])
        .and_then(|value| value.checked_sub(insets[3]))
        .ok_or(ProgressBarClassError::Capacity)?;
    PixelRect::new(
        bounds.x() + i64::from(insets[0]),
        bounds.y() + i64::from(insets[1]),
        width,
        height,
    )
    .map_err(|error| progress_class_stage("inset bounds", error))
}

fn progress_pixels(value: f64) -> Result<u32, ProgressBarClassError> {
    if !value.is_finite() || value < 0.0 || value > f64::from(MAX_PIXEL_COUNT) {
        return Err(ProgressBarClassError::Capacity);
    }
    Ok(value.ceil() as u32)
}

fn progress_measurement(
    minimum: u32,
    natural: u32,
    height: u32,
) -> Result<BoxMeasurement, ProgressBarClassError> {
    Ok(BoxMeasurement {
        horizontal: RequestedSize::new(minimum, natural)
            .map_err(|error| progress_class_stage("horizontal metrics", error))?,
        vertical: RequestedSize::new(height, height)
            .map_err(|error| progress_class_stage("vertical metrics", error))?,
    })
}

// Left, top, right and bottom content insets from padding, margin and border.
fn progress_insets(css: crate::css::CssComputedStyle) -> Result<[u32; 4], ProgressBarClassError> {
    let sides = [
        (css.padding.left, css.margin.left),
        (css.padding.top, css.margin.top),
        (css.padding.right, css.margin.right),
        (css.padding.bottom, css.margin.bottom),
    ];
    let mut insets = [0; 4];
    for (inset, (padding, margin)) in insets.iter_mut().zip(sides) {
        let total = i64::from(padding) + i64::from(margin) + i64::from(css.border_width);
        *inset = u32::try_from(total.max(0)).map_err(|_| ProgressBarClassError::Capacity)?;
    }
    Ok(insets)
}

// Single-direction labels only: the first strong character (or the widget direction) sets the
// paragraph direction and mixed visual runs are refused.
fn progress_text_direction(
    text: &str,
    fallback: WidgetLayoutDirection,
) -> Result<crate::text_run::TextShapeDirection, ProgressBarClassError> {
    use crate::text_bidi::TextBidiDirection;
    if text
        .chars()
        .any(|character| character.is_control() || matches!(character, '\u{2028}' | '\u{2029}'))
    {
        return Err(ProgressBarClassError::Unsupported(
            "progress paragraph controls",
        ));
    }
    let fallback = match fallback {
        WidgetLayoutDirection::LeftToRight => TextBidiDirection::LeftToRight,
        WidgetLayoutDirection::RightToLeft => TextBidiDirection::RightToLeft,
    };
    let direction = text
        .chars()
        .find_map(|character| crate::text_bidi::bidi_class(character).strong_direction())
        .unwrap_or(fallback);
    let paragraph = crate::text_bidi::TextBidiParagraph::resolve(text, Some(direction))
        .map_err(|error| progress_class_stage("text direction", error))?;
    let expected = match direction {
        TextBidiDirection::LeftToRight => 0,
        TextBidiDirection::RightToLeft => 1,
    };
    if paragraph
        .shaping_levels()
        .iter()
        .any(|level| *level != expected)
    {
        return Err(ProgressBarClassError::Unsupported(
            "mixed visual progress text",
        ));
    }
    Ok(match direction {
        TextBidiDirection::LeftToRight => crate::text_run::TextShapeDirection::LeftToRight,
        TextBidiDirection::RightToLeft => crate::text_run::TextShapeDirection::RightToLeft,
    })
}
