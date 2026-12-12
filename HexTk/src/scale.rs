//! Module: hex_toolkit::scale
//! Purpose: Own a concrete numeric Scale and GTK-derived value/mark geometry.
//! Created: 2026-10-05
//! Architecture: WidgetState supplies identity, RangeModel numeric policy; this body owns
//! rounding/marks/formatting, CSS gadget measure/allocation/paint of its own node tree, value and
//! markup mark layouts, and geometry from caller metrics. No native bindings; i32::MAX bounds.
//! Provenance: GTK 3.24.52 gtk/gtkscale.c and gtk/gtkrange.c, Peter Mattis, Spencer Kimball,
//! Josh MacDonald and GTK Team, LGPL-2.0-or-later. Independently translated into safe Rust;
//! no upstream C is retained.

use crate::adjustment::{Adjustment, AdjustmentError};
use crate::box_layout::{BoxMeasurement, BoxOrientation};
use crate::css::CssComputedStyle;
use crate::geometry::{GdkRectangle, GeometryError, PixelRect};
use crate::identity::OwnerId;
use crate::layout::{LayoutError, RequestedSize};
use crate::range::{
    RangeAction, RangeChange, RangeError, RangeModel, RangeSnapshot, RangeStyleError,
    RangeTextDirection,
};
use crate::signal::{HandlerId, Signal};
use crate::style_context::StyleContext;
use crate::text_attributes::{
    TEXT_FONT_SCALE, TextAttributeKey, TextAttributesValues, TextFontDescription,
};
use crate::text_layout::{
    ItemizedTextLayout, ItemizedTextLineOptions, ItemizedTextSpan, ShapedTextLayout,
    ShapedTextLayoutOptions, ShapedTextWrapMode,
};
use crate::text_markup::TextMarkup;
use crate::text_run::TextShapeDirection;
use crate::vector_path::{FlattenOptions, PathBuilder, PathCommand, PathFillRule, PathPoint};
use crate::vector_render::{VectorClipRect, VectorClippedPaintFill, VectorPaint, VectorPaintFill};
use crate::widget::{
    LabelRenderServices, WidgetChange, WidgetClassError, WidgetError, WidgetState,
};
use crate::widget_layout::{WidgetAxisSize, WidgetLayoutDirection};
use crate::widget_paint::WidgetPaintPadding;
use crate::widget_path::WidgetPathState;
use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::{Rc, Weak};
use std::sync::Arc;

/// Overridable class slots. Ordinary format-value handlers precede format_value; layout
/// offsets are an active query.
pub trait ScaleClass {
    fn format_value(&self, _scale: &Scale, _value: f64) -> Option<String> {
        None
    }

    fn get_layout_offsets(&self, scale: &Scale) -> ScaleLayoutOffsets {
        scale.get_layout_offsets_default()
    }

    /// GtkScaleClass draw_value: GTK 3.24 declares it (NULL) and never calls it, nor does
    /// HexTk; an override may chain here, which does nothing.
    fn draw_value(&self, _scale: &Scale) {}
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScaleProperty {
    Digits,
    DrawValue,
    HasOrigin,
    ValuePosition,
}

impl ScaleProperty {
    /// The GObject property name its widget notify carries.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Digits => "digits",
            Self::DrawValue => "draw-value",
            Self::HasOrigin => "has-origin",
            Self::ValuePosition => "value-pos",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScalePropertyValue {
    I32(i32),
    Bool(bool),
    Position(ScalePosition),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScalePropertyNotification {
    pub property: ScaleProperty,
    pub value: ScalePropertyValue,
}

/// Source fixed-point precision ceiling; setters clamp rather than reject.
pub const MAX_SCALE_DIGITS: i32 = 64;
/// Source value/rounding default for the general constructor.
pub const DEFAULT_SCALE_DIGITS: i32 = 1;
/// Negative precision disables input rounding; default text then uses six digits.
pub const SCALE_NO_ROUNDING: i32 = -1;
/// Source convenience constructor caps inferred precision at five places.
pub const SCALE_RANGE_CONSTRUCTOR_MAX_DIGITS: i32 = 5;
/// Source convenience page increment is ten times the signed step.
pub const SCALE_PAGE_MULTIPLIER: f64 = 10.0;
/// Source mark-label minimum separation along the scale axis.
pub const SCALE_MARK_SEPARATION: u32 = 4;

const DEFAULT_FIXED_POINT_DIGITS: usize = 6;
const NEGATIVE_ZERO_BUFFER_CAPACITY: usize = 8;
const DECIMAL_BASE: f64 = 10.0;
const ROUNDING_HALF: f64 = 0.5;
const MAX_METRIC_EXTENT: u32 = i32::MAX as u32;

/// Logical position matching GTK's four value positions. Left/Top mark requests
/// normalize to Before; Right/Bottom requests normalize to After on either axis.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScalePosition {
    Left,
    Right,
    Top,
    Bottom,
}

/// Source-normalized mark side: above/below horizontally, left/right vertically.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScaleMarkSide {
    Before,
    After,
}

/// Opaque nonreused mark identity, exact to its concrete Scale owner.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct ScaleMarkId {
    owner: OwnerId,
    sequence: u64,
}

/// Literal mark. Values outside current bounds remain stored, as in GTK's add_mark; None and
/// empty labels remain distinct.
#[derive(Clone, Debug, PartialEq)]
pub struct ScaleMark {
    pub id: ScaleMarkId,
    pub value: f64,
    pub side: ScaleMarkSide,
    pub label: Option<String>,
}

/// Owned layout input: shared numeric/direction readout plus Scale policy and marks sorted
/// by current inversion. digits is in [-1,64]; -1 formats with six places.
#[derive(Clone, Debug, PartialEq)]
pub struct ScaleSnapshot {
    pub range: RangeSnapshot,
    pub digits: i32,
    pub round_digits: i32,
    pub draw_value: bool,
    pub has_origin: bool,
    pub value_position: ScalePosition,
    pub marks: Vec<ScaleMark>,
}

impl ScaleSnapshot {
    /// Default ASCII fixed-point value label, without a custom formatting provider.
    pub fn default_value_text(&self) -> Option<String> {
        self.draw_value
            .then(|| default_format(self.range.adjustment.value, self.digits))
    }

    /// Source clamp-then-round filter for explicit Scale input; raw set_value and Adjustment
    /// writes bypass it.
    pub fn filtered_value(&self, requested: f64) -> Result<f64, ScaleError> {
        if !requested.is_finite() {
            return Err(ScaleError::NonFinite);
        }
        let numeric = self.range.adjustment;
        let upper = (numeric.upper - numeric.page_size).max(numeric.lower);
        let mut value = requested.clamp(numeric.lower, upper);
        if self.round_digits >= 0 {
            let power = DECIMAL_BASE.powi(self.round_digits);
            value = ((value * power + ROUNDING_HALF).floor() / power).clamp(numeric.lower, upper);
        }
        finite(value)
    }

    /// Plan one RangeAction with strict mark crossing before clamp/round.
    pub fn action_value(&self, action: RangeAction) -> Result<f64, ScaleError> {
        if matches!(action, RangeAction::None | RangeAction::Jump) {
            return Ok(self.range.adjustment.value);
        }
        self.filtered_value(self.action_request(action)?)
    }

    /// Unfiltered action target; the first crossed mark in stored order wins and Start/End
    /// do not apply stop marks.
    pub fn action_request(&self, action: RangeAction) -> Result<f64, ScaleError> {
        let numeric = self.range.adjustment;
        let backward = match action {
            RangeAction::StepBackward | RangeAction::PageBackward => true,
            RangeAction::StepLeft
            | RangeAction::StepUp
            | RangeAction::PageLeft
            | RangeAction::PageUp => !self.range.effective_inverted,
            RangeAction::StepRight
            | RangeAction::StepDown
            | RangeAction::PageRight
            | RangeAction::PageDown => self.range.effective_inverted,
            _ => false,
        };
        let page = matches!(
            action,
            RangeAction::PageBackward
                | RangeAction::PageForward
                | RangeAction::PageLeft
                | RangeAction::PageRight
                | RangeAction::PageUp
                | RangeAction::PageDown
        );
        let mut requested = match action {
            RangeAction::None | RangeAction::Jump => return Ok(numeric.value),
            RangeAction::Start => return Ok(numeric.lower),
            RangeAction::End => return Ok(numeric.upper - numeric.page_size),
            _ => {
                let step = if page {
                    numeric.page_increment
                } else {
                    numeric.step_increment
                };
                finite(if backward {
                    numeric.value - step
                } else {
                    numeric.value + step
                })?
            }
        };
        for mark in &self.marks {
            if (numeric.value < mark.value && mark.value < requested)
                || (numeric.value > mark.value && mark.value > requested)
            {
                requested = mark.value;
                break;
            }
        }
        Ok(requested)
    }

    /// Scale border and mark-axis measurement around caller-resolved range contents.
    /// Value size should be the maximum formatted lower/upper request; no fonts are queried.
    pub fn measure(
        &self,
        contents: BoxMeasurement,
        metrics: &ScaleLayoutMetrics,
    ) -> Result<BoxMeasurement, ScaleError> {
        let resolved = resolve_metrics(self, metrics)?;
        let border = borders(
            self,
            metrics.value,
            resolved.before_cross,
            resolved.after_cross,
        )?;
        let horizontal_border = u64::from(border.left) + u64::from(border.right);
        let vertical_border = u64::from(border.top) + u64::from(border.bottom);
        let value = if self.draw_value {
            metrics.value
        } else {
            ScaleSize::default()
        };
        let mark_main = resolved.before_main.max(resolved.after_main);
        let horizontal = self.range.orientation == BoxOrientation::Horizontal;
        let marks_width = if horizontal { mark_main } else { 0 };
        let marks_height = if horizontal { 0 } else { mark_main };
        let axis = |request: RequestedSize, border: u64, value: u32, marks: u32| {
            let grow = |extent: u32| {
                Ok::<u32, ScaleError>(
                    checked_extent(u64::from(extent) + border)?
                        .max(value)
                        .max(marks),
                )
            };
            Ok::<RequestedSize, ScaleError>(RequestedSize::new(
                grow(request.minimum())?,
                grow(request.natural())?,
            )?)
        };
        Ok(BoxMeasurement {
            horizontal: axis(
                contents.horizontal,
                horizontal_border,
                value.width,
                marks_width,
            )?,
            vertical: axis(
                contents.vertical,
                vertical_border,
                value.height,
                marks_height,
            )?,
        })
    }

    /// Compute slider/value/highlight/mark geometry from resolved boxes. Integer truncation
    /// precedes checked global translation; clipping is caller-owned; no callbacks.
    pub fn geometry(
        &self,
        input: ScaleLayoutInput,
        metrics: &ScaleLayoutMetrics,
    ) -> Result<ScaleGeometry, ScaleError> {
        let resolved = resolve_metrics(self, metrics)?;
        validate_boxes(input)?;
        let orientation = self.range.orientation;
        let raw_slider = slider_rect(self, input, metrics.slider, self.range.adjustment.value)?;
        let slider =
            (self.range.adjustment.lower != self.range.adjustment.upper).then_some(raw_slider);
        let value_label = if self.draw_value {
            Some(value_rect(
                self,
                input.range_margin,
                raw_slider,
                metrics.value,
            )?)
        } else {
            None
        };
        let highlight = if self.has_origin {
            Some(highlight_rect(
                self,
                input.trough_content,
                raw_slider,
                metrics.highlight_minimum_length,
            )?)
        } else {
            None
        };
        let mut stops = Vec::with_capacity(self.marks.len());
        for mark in &self.marks {
            let slider = slider_rect(self, input, metrics.slider, mark.value)?;
            let half = i64::from(main_size(slider_size(slider), orientation) / 2);
            stops.push(overflow(
                main_origin(slider, orientation).checked_add(half),
            )?);
        }
        let mut minimum_before = main_origin(input.widget_bounds, orientation);
        let mut minimum_after = minimum_before;
        let mut mark_bands = [None, None];
        for (index, side) in [ScaleMarkSide::Before, ScaleMarkSide::After]
            .into_iter()
            .enumerate()
        {
            if self.marks.iter().any(|mark| mark.side == side) {
                let before = side == ScaleMarkSide::Before;
                let cross = if before {
                    resolved.before_cross
                } else {
                    resolved.after_cross
                };
                mark_bands[index] = Some(mark_band(
                    orientation,
                    input.contents_margin,
                    before,
                    cross,
                )?);
            }
        }
        let mut marks = Vec::with_capacity(self.marks.len());
        for (index, mark) in self.marks.iter().enumerate() {
            let metric = resolved.ordered[index];
            let before = mark.side == ScaleMarkSide::Before;
            let next = self
                .marks
                .iter()
                .enumerate()
                .skip(index + 1)
                .find(|(_, candidate)| candidate.side == mark.side)
                .map(|(next, _)| stops[next])
                .unwrap_or(main_end(input.widget_bounds, orientation));
            let maximum = overflow(next.checked_sub(i64::from(metrics.mark_separation)))?;
            let minimum = if before {
                minimum_before
            } else {
                minimum_after
            };
            let size = main_size(metric.minimum, orientation);
            let mut start = overflow(stops[index].checked_sub(i64::from(size / 2)))?.max(minimum);
            if overflow(start.checked_add(i64::from(size)))? > maximum {
                start = overflow(maximum.checked_sub(i64::from(size)))?;
            }
            // This absolute-zero clamp is present in GTK, even for a negative
            // widget origin; it can produce an allocation outside the parent.
            start = start.max(0);
            let following = overflow(
                start
                    .checked_add(i64::from(size))
                    .and_then(|end| end.checked_add(i64::from(metrics.mark_separation))),
            )?;
            if before {
                minimum_before = following;
            } else {
                minimum_after = following;
            }
            let (side_index, insets) = if before {
                (0, metrics.marks_insets[0])
            } else {
                (1, metrics.marks_insets[1])
            };
            let band = mark_bands[side_index].ok_or(ScaleError::InvalidMetrics)?;
            // Marks are allocated across the container's content box, as in GTK.
            let band = inset_rect(band, insets)?;
            let bounds = if orientation == BoxOrientation::Horizontal {
                PixelRect::new(start, band.y(), size, band.height())?
            } else {
                PixelRect::new(band.x(), start, band.width(), size)?
            };
            let content = inset_rect(bounds, metric.insets)?;
            let indicator =
                indicator_rect(orientation, content, stops[index], before, metric.indicator)?;
            let label = if mark.label.is_some() {
                Some(mark_label_rect(orientation, content, indicator, before)?)
            } else {
                None
            };
            marks.push(ScaleMarkGeometry {
                id: mark.id,
                stop_position: stops[index],
                bounds,
                indicator,
                label,
            });
        }
        Ok(ScaleGeometry {
            widget_bounds: input.widget_bounds,
            trough: input.trough_content,
            fill_level: self.range.fill_geometry(input.trough_content)?,
            slider,
            highlight,
            value_label,
            marks,
            mark_bands,
        })
    }
}

/// Already styled logical extents, each bounded by i32::MAX.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ScaleSize {
    pub width: u32,
    pub height: u32,
}

/// Caller-resolved GTK gadget boxes, each contained in the previous: the range margin places the
/// value label, the contents margin anchors mark bands and the trough drives slider travel.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScaleLayoutInput {
    pub widget_bounds: PixelRect,
    pub range_margin: PixelRect,
    pub contents_margin: PixelRect,
    pub trough_content: PixelRect,
}

/// Styled request of one exact mark: the whole gadget minimum including the caller-resolved
/// label, the indicator minimum used for tick geometry and the mark gadget's own CSS extents.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScaleMarkMetrics {
    pub id: ScaleMarkId,
    pub minimum: ScaleSize,
    pub indicator: ScaleSize,
    pub insets: WidgetPaintPadding,
}

/// Gadget requests: slider, value label (max of formatted bounds), highlight minimum length,
/// one metric per mark in any order and the before/after marks container CSS extents.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScaleLayoutMetrics {
    pub slider: ScaleSize,
    pub value: ScaleSize,
    pub highlight_minimum_length: u32,
    pub mark_separation: u32,
    pub marks: Vec<ScaleMarkMetrics>,
    pub marks_insets: [WidgetPaintPadding; 2],
}

/// Geometry of one mark; stop_position is the numeric stop center and bounds is the source
/// label-spacing allocation, which can overlap or exceed parent bounds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScaleMarkGeometry {
    pub id: ScaleMarkId,
    pub stop_position: i64,
    pub bounds: PixelRect,
    pub indicator: PixelRect,
    pub label: Option<PixelRect>,
}

/// Paint geometry; the slider is hidden for an equal lower/upper interval. mark_bands are the
/// before/after marks container margin boxes, present when that side has marks.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScaleGeometry {
    pub widget_bounds: PixelRect,
    pub trough: PixelRect,
    pub fill_level: Option<PixelRect>,
    pub slider: Option<PixelRect>,
    pub highlight: Option<PixelRect>,
    pub value_label: Option<PixelRect>,
    pub marks: Vec<ScaleMarkGeometry>,
    pub mark_bands: [Option<PixelRect>; 2],
}

/// Origin of the last allocated value content box (GTK's value gadget content allocation) in
/// allocation coordinates; zero when the value is not drawn.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ScaleLayoutOffsets {
    pub x: i64,
    pub y: i64,
}

/// Layout input plus the formatted current value; absent when draw-value is disabled.
#[derive(Clone, Debug, PartialEq)]
pub struct ScalePresentationSnapshot {
    pub snapshot: ScaleSnapshot,
    pub value_text: Option<String>,
}

/// Committed local change classification; not a GTK property/virtual signal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScaleChangeKind {
    Policy,
    Marks,
    /// Current shared range bounds, increments, direction or attachment changed.
    RangeChanged,
    ValueChanged,
    Formatter,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ScaleError {
    Widget(WidgetError),
    Style(RangeStyleError),
    Adjustment(AdjustmentError),
    Range(RangeError),
    Geometry(GeometryError),
    Request(LayoutError),
    NonFinite,
    /// Convenience constructor minimum is not strictly below maximum.
    InvalidRange,
    ZeroStep,
    ForeignOrUnknownMark,
    /// The metric mark identity set differs from the snapshot marks.
    MetricsMismatch,
    InvalidMetrics,
    /// Resolved gadget boxes do not form the required containment chain.
    InvalidBoxes,
    InvalidProperty,
    ArithmeticOverflow,
    /// Text render services or a font map are not attached to the widget hierarchy.
    MissingServices(&'static str),
    /// A style, text or paint stage of self-measurement, allocation or drawing failed.
    Render {
        stage: &'static str,
        detail: String,
    },
}

impl fmt::Display for ScaleError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "scale error: {self:?}")
    }
}

impl std::error::Error for ScaleError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(error) => Some(error),
            Self::Style(error) => Some(error),
            Self::Adjustment(error) => Some(error),
            _ => None,
        }
    }
}

impl From<WidgetError> for ScaleError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<AdjustmentError> for ScaleError {
    fn from(error: AdjustmentError) -> Self {
        Self::Adjustment(error)
    }
}

impl From<RangeError> for ScaleError {
    fn from(error: RangeError) -> Self {
        Self::Range(error)
    }
}

impl From<RangeStyleError> for ScaleError {
    fn from(error: RangeStyleError) -> Self {
        Self::Style(error)
    }
}

impl From<GeometryError> for ScaleError {
    fn from(error: GeometryError) -> Self {
        Self::Geometry(error)
    }
}

impl From<LayoutError> for ScaleError {
    fn from(error: LayoutError) -> Self {
        Self::Request(error)
    }
}

type Formatter = Rc<dyn Fn(f64) -> Option<String>>;

struct State {
    digits: i32,
    draw_value: bool,
    has_origin: bool,
    value_position: ScalePosition,
    marks: Vec<ScaleMark>,
    next_mark: u64,
}

struct Inner {
    owner: OwnerId,
    widget: WidgetState,
    range: RangeModel,
    orientation_style: crate::range::RangeOrientationStyle,
    state: RefCell<State>,
    value_layout_offsets: Cell<ScaleLayoutOffsets>,
    render_error: RefCell<Option<ScaleError>>,
    class: RefCell<Option<Rc<dyn ScaleClass>>>,
    formatter: RefCell<Option<Formatter>>,
    format_value: Signal<f64, Option<String>>,
    format_after: Signal<f64, Option<String>>,
    format_stops: RefCell<Vec<Rc<Cell<bool>>>>,
    changed: Signal<ScaleChangeKind>,
    value_changed: Signal<f64>,
    property_notify: Signal<ScalePropertyNotification>,
    input: RefCell<Option<crate::range_input::RangeInput>>,
}

/// Shared Scale identity/policy; use WeakScale in self-referencing callbacks. Raw range() and
/// adjustment() access bypasses eligibility, mark stops and input rounding.
#[derive(Clone)]
pub struct Scale {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakScale {
    inner: Weak<Inner>,
}

impl WeakScale {
    pub fn upgrade(&self) -> Option<Scale> {
        self.inner.upgrade().map(|inner| Scale { inner })
    }
}

// Marks remain owned by Scale while Range consumes them independently of its
// replaceable action class. This preserves stop marks for inherited class defaults.
struct ScaleStopSource(WeakScale);

impl crate::range::RangeStopSource for ScaleStopSource {
    fn target(&self, before: f64, requested: f64) -> Result<f64, RangeError> {
        let scale = self.0.upgrade().ok_or(RangeError::GeometryUnavailable)?;
        let crossed = scale.marks().into_iter().find(|mark| {
            (before < mark.value && mark.value < requested)
                || (before > mark.value && mark.value > requested)
        });
        Ok(crossed.map_or(requested, |mark| mark.value))
    }
}

// GtkRange pointer input sees the Scale's gadget boxes and snaps drags to its marks.
struct ScaleInputTarget(WeakScale);

impl crate::range_input::RangeInputTarget for ScaleInputTarget {
    fn range(&self) -> Option<RangeModel> {
        self.0.upgrade().map(|scale| scale.range())
    }

    fn kind(&self) -> crate::range_input::RangeInputKind {
        crate::range_input::RangeInputKind::Scale
    }

    fn layout(&self, value: f64) -> Result<crate::range_input::RangeInputLayout, RangeError> {
        let scale = self.0.upgrade().ok_or(RangeError::GeometryUnavailable)?;
        scale
            .input_layout(value)
            .map_err(|_| RangeError::GeometryUnavailable)
    }

    fn snap_values(&self) -> Vec<f64> {
        self.0.upgrade().map_or_else(Vec::new, |scale| {
            scale.marks().into_iter().map(|mark| mark.value).collect()
        })
    }
}

// Format emissions nest; each owns the top stop flag until it returns.
struct FormatFrame<'a>(&'a RefCell<Vec<Rc<Cell<bool>>>>);

impl Drop for FormatFrame<'_> {
    fn drop(&mut self) {
        self.0.borrow_mut().pop();
    }
}

impl Scale {
    /// Construct hidden, sensitive state; None supplies a zero Adjustment. Defaults: caller axis,
    /// digits 1, draw-value/origin true, value Top, flippable, uninverted LTR, no marks.
    pub fn new(
        orientation: BoxOrientation,
        adjustment: Option<Adjustment>,
    ) -> Result<Self, ScaleError> {
        Self::construct(orientation, adjustment, "GtkScale")
    }

    pub fn horizontal(adjustment: Option<Adjustment>) -> Result<Self, ScaleError> {
        Self::construct(BoxOrientation::Horizontal, adjustment, "GtkHScale")
    }

    pub fn vertical(adjustment: Option<Adjustment>) -> Result<Self, ScaleError> {
        Self::construct(BoxOrientation::Vertical, adjustment, "GtkVScale")
    }

    fn construct(
        orientation: BoxOrientation,
        adjustment: Option<Adjustment>,
        nominal: &'static str,
    ) -> Result<Self, ScaleError> {
        let adjustment = match adjustment {
            Some(adjustment) => adjustment,
            None => Adjustment::new(0.0, 0.0, 0.0, 0.0, 0.0, 0.0)?,
        };
        let range = RangeModel::new(adjustment, orientation);
        range.set_flippable(true);
        range.set_slider_size_fixed(true);
        range.set_round_digits(DEFAULT_SCALE_DIGITS)?;
        let scale = Self {
            inner: Rc::new_cyclic(|weak| Inner {
                owner: OwnerId::new(),
                widget: WidgetState::with_builtin_class(
                    Rc::new(ScaleWidgetClass(weak.clone())),
                    nominal,
                    "scale",
                ),
                range,
                orientation_style: crate::range::RangeOrientationStyle::new(),
                state: RefCell::new(State {
                    digits: DEFAULT_SCALE_DIGITS,
                    draw_value: true,
                    has_origin: true,
                    value_position: ScalePosition::Top,
                    marks: Vec::new(),
                    next_mark: 0,
                }),
                value_layout_offsets: Cell::new(ScaleLayoutOffsets::default()),
                render_error: RefCell::new(None),
                class: RefCell::new(None),
                formatter: RefCell::new(None),
                format_value: Signal::new(),
                format_after: Signal::new(),
                format_stops: RefCell::new(Vec::new()),
                changed: Signal::new(),
                value_changed: Signal::new(),
                property_notify: Signal::new(),
                input: RefCell::new(None),
            }),
        };
        let input = crate::range_input::RangeInput::new(
            &scale.widget(),
            Box::new(ScaleInputTarget(scale.downgrade())),
        )
        .map_err(|error| render_failure("range input", error))?;
        scale.inner.input.replace(Some(input));
        scale.widget().set_can_focus(true)?;
        scale.synchronize_orientation_style()?;
        scale.range().bind_geometry_owner(&scale.widget())?;
        // Dispose destroys the scale's own handlers and its formatter, whose captures may hold
        // the scale; the destroyed scale keeps its last state and formats with its digits.
        let weak = scale.downgrade();
        scale.widget().connect_changed(move |change| {
            if let (WidgetChange::Destroyed, Some(scale)) = (change, weak.upgrade()) {
                drop(scale.inner.formatter.replace(None));
                scale.inner.format_value.disconnect_all();
                scale.inner.format_after.disconnect_all();
                scale.inner.changed.disconnect_all();
                scale.inner.value_changed.disconnect_all();
                scale.inner.property_notify.disconnect_all();
            }
        })?;
        scale
            .range()
            .bind_stop_source(Rc::new(ScaleStopSource(scale.downgrade())));
        let weak = scale.downgrade();
        scale.range().connect_changed(move |_: &RangeChange| {
            if let Some(scale) = weak.upgrade() {
                scale.forward_range();
            }
        });
        let weak = scale.downgrade();
        scale.range().connect_value_changed(move |range| {
            if let Some(scale) = weak.upgrade() {
                scale.inner.changed.emit(&ScaleChangeKind::ValueChanged);
                scale.inner.value_changed.emit(&range.adjustment.value);
                // The slider, highlight and value move: GTK queues a new allocation.
                let _ = scale.widget().queue_allocate();
            }
        });
        Ok(scale)
    }

    /// Source convenience constructor requires minimum<maximum and a nonzero
    /// finite signed step, page=10*step and inferred digits capped at five.
    pub fn with_range(
        orientation: BoxOrientation,
        minimum: f64,
        maximum: f64,
        step: f64,
    ) -> Result<Self, ScaleError> {
        Self::construct_with_range(orientation, minimum, maximum, step, "GtkScale")
    }

    pub fn horizontal_with_range(
        minimum: f64,
        maximum: f64,
        step: f64,
    ) -> Result<Self, ScaleError> {
        let horizontal = BoxOrientation::Horizontal;
        Self::construct_with_range(horizontal, minimum, maximum, step, "GtkHScale")
    }

    pub fn vertical_with_range(minimum: f64, maximum: f64, step: f64) -> Result<Self, ScaleError> {
        let vertical = BoxOrientation::Vertical;
        Self::construct_with_range(vertical, minimum, maximum, step, "GtkVScale")
    }

    fn construct_with_range(
        orientation: BoxOrientation,
        minimum: f64,
        maximum: f64,
        step: f64,
        nominal: &'static str,
    ) -> Result<Self, ScaleError> {
        if !minimum.is_finite() || !maximum.is_finite() || !step.is_finite() {
            return Err(ScaleError::NonFinite);
        }
        if minimum >= maximum {
            return Err(ScaleError::InvalidRange);
        }
        if step == 0.0 {
            return Err(ScaleError::ZeroStep);
        }
        let page = finite(step * SCALE_PAGE_MULTIPLIER)?;
        let digits = if step.abs() >= 1.0 {
            0
        } else {
            let places = -step.abs().log10().floor();
            places.min(f64::from(SCALE_RANGE_CONSTRUCTOR_MAX_DIGITS)) as i32
        };
        let adjustment = Adjustment::new(minimum, minimum, maximum, step, page, 0.0)?;
        let scale = Self::construct(orientation, Some(adjustment), nominal)?;
        scale.inner.state.borrow_mut().digits = digits;
        scale.inner.range.set_round_digits(digits)?;
        Ok(scale)
    }

    pub fn widget(&self) -> WidgetState {
        self.inner.widget.clone()
    }

    pub fn range(&self) -> RangeModel {
        self.inner.range.clone()
    }

    pub fn adjustment(&self) -> Adjustment {
        self.inner.range.adjustment()
    }

    pub fn downgrade(&self) -> WeakScale {
        WeakScale {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn snapshot(&self) -> ScaleSnapshot {
        let state = self.inner.state.borrow();
        let range = self.inner.range.snapshot();
        let mut marks = state.marks.clone();
        sort_marks(&mut marks, range.inverted);
        ScaleSnapshot {
            range,
            digits: state.digits,
            round_digits: range.round_digits,
            draw_value: state.draw_value,
            has_origin: state.has_origin,
            value_position: state.value_position,
            marks,
        }
    }

    pub fn digits(&self) -> i32 {
        self.inner.state.borrow().digits
    }

    pub fn draw_value(&self) -> bool {
        self.inner.state.borrow().draw_value
    }

    pub fn has_origin(&self) -> bool {
        self.inner.state.borrow().has_origin
    }

    pub fn value_position(&self) -> ScalePosition {
        self.inner.state.borrow().value_position
    }

    pub fn round_digits(&self) -> i32 {
        self.inner.range.get_round_digits()
    }

    /// Return the raw shared numeric value, including unrounded application writes.
    pub fn value(&self) -> f64 {
        self.inner.range.get_value()
    }

    pub fn marks(&self) -> Vec<ScaleMark> {
        self.snapshot().marks
    }

    /// Queue a resize or redraw; queueing on a destroyed widget is a harmless no-op.
    fn refresh(&self, resize: bool) {
        let _ = if resize {
            self.widget().queue_resize()
        } else {
            self.widget().queue_draw()
        };
    }

    fn synchronize_orientation_style(&self) -> Result<(), ScaleError> {
        let orientation = self.inner.range.snapshot().orientation;
        self.inner
            .orientation_style
            .synchronize(&self.widget(), &self.range(), orientation)?;
        Ok(())
    }

    fn forward_range(&self) {
        // A failed CSS class update keeps the previous orientation classes.
        let _ = self.synchronize_orientation_style();
        self.inner.changed.emit(&ScaleChangeKind::RangeChanged);
        self.refresh(true);
    }

    fn policy_changed(&self, property: ScaleProperty, resize: bool) {
        self.inner.changed.emit(&ScaleChangeKind::Policy);
        self.widget().notify_property(property.name());
        let notification = ScalePropertyNotification {
            property,
            value: self.property(property),
        };
        self.inner.property_notify.emit(&notification);
        self.refresh(resize);
    }

    /// Clamp precision to [-1,64]; update input rounding only while drawing the value.
    pub fn set_digits(&self, digits: i32) -> Result<(), ScaleError> {
        self.widget().ensure_live()?;
        let digits = digits.clamp(SCALE_NO_ROUNDING, MAX_SCALE_DIGITS);
        if self.digits() == digits {
            return Ok(());
        }
        self.inner.state.borrow_mut().digits = digits;
        if self.draw_value() {
            self.inner.range.set_round_digits(digits)?;
        }
        self.policy_changed(ScaleProperty::Digits, true);
        Ok(())
    }

    /// Toggle the value label and synchronize enabled/disabled input rounding.
    pub fn set_draw_value(&self, draw: bool) -> Result<(), ScaleError> {
        self.widget().ensure_live()?;
        if self.draw_value() == draw {
            return Ok(());
        }
        self.inner.state.borrow_mut().draw_value = draw;
        self.inner
            .value_layout_offsets
            .set(ScaleLayoutOffsets::default());
        let round = if draw {
            self.digits()
        } else {
            SCALE_NO_ROUNDING
        };
        self.inner.range.set_round_digits(round)?;
        self.policy_changed(ScaleProperty::DrawValue, true);
        Ok(())
    }

    /// Set whether geometry includes the logical-minimum origin highlight; the highlight gadget
    /// joins or leaves the trough request, so this resizes.
    pub fn set_has_origin(&self, origin: bool) {
        if !self.widget().is_destroyed() && self.has_origin() != origin {
            self.inner.state.borrow_mut().has_origin = origin;
            self.policy_changed(ScaleProperty::HasOrigin, true);
        }
    }

    pub fn set_value_position(&self, position: ScalePosition) {
        if !self.widget().is_destroyed() && self.value_position() != position {
            self.inner.state.borrow_mut().value_position = position;
            self.policy_changed(ScaleProperty::ValuePosition, true);
        }
    }

    /// Range round policy clamped to [-1,64]; GtkRange's unbounded precision is not ported.
    pub fn set_round_digits(&self, digits: i32) -> Result<(), ScaleError> {
        self.widget().ensure_live()?;
        let digits = digits.clamp(SCALE_NO_ROUNDING, MAX_SCALE_DIGITS);
        if self.round_digits() != digits {
            self.inner.range.set_round_digits(digits)?;
            self.inner.changed.emit(&ScaleChangeKind::Policy);
        }
        Ok(())
    }

    pub fn set_orientation(&self, orientation: BoxOrientation) {
        self.inner.range.set_orientation(orientation);
    }

    /// Set explicit inversion; mark sorting follows this flag independently of RTL.
    pub fn set_inverted(&self, inverted: bool) {
        self.inner.range.set_inverted(inverted);
    }

    /// Set shared direction; horizontal RTL affects effective slider inversion.
    pub fn set_text_direction(&self, direction: RangeTextDirection) {
        self.inner.range.set_text_direction(direction);
    }

    pub fn set_adjustment(&self, adjustment: Adjustment) {
        self.inner.range.set_adjustment(adjustment);
    }

    /// Application assignment uses Range/Adjustment clamping and does not enforce input
    /// precision or marks, matching gtk_range_set_value.
    pub fn set_value(&self, value: f64) -> Result<(), ScaleError> {
        self.inner.range.set_value(value)?;
        Ok(())
    }

    /// Explicit Scale input: clamp/round through change-value, then the Adjustment policy.
    pub fn input_value(&self, requested: f64) -> Result<(), ScaleError> {
        self.change_input(RangeAction::Jump, requested)
    }

    pub(crate) fn change_input(
        &self,
        action: RangeAction,
        requested: f64,
    ) -> Result<(), ScaleError> {
        self.inner.range.change_value(action, requested)?;
        Ok(())
    }

    /// User numeric input additionally requires effective ancestor visibility/sensitivity.
    pub fn user_input_value(&self, requested: f64) -> Result<(), ScaleError> {
        self.widget().ensure_interactive()?;
        self.input_value(requested)
    }

    /// Explicit source-derived action including marks and rounding, without native
    /// key/scroll bindings or a physical animation frame.
    pub fn apply(&self, action: RangeAction) -> Result<(), ScaleError> {
        if matches!(action, RangeAction::None | RangeAction::Jump) {
            return Ok(());
        }
        let requested = self.snapshot().action_request(action)?;
        self.change_input(self.range().canonical_scroll_action(action), requested)
    }

    pub fn move_slider(&self, action: RangeAction) -> Result<(), ScaleError> {
        self.range().move_slider(action)?;
        Ok(())
    }

    pub fn user_apply(&self, action: RangeAction) -> Result<(), ScaleError> {
        self.widget().ensure_interactive()?;
        self.apply(action)
    }

    pub fn set_bounds(&self, lower: f64, upper: f64) -> Result<(), ScaleError> {
        self.inner.range.set_range(lower, upper)?;
        Ok(())
    }

    pub fn set_increments(&self, step: f64, page: f64) -> Result<(), ScaleError> {
        self.inner.range.set_increments(step, page)?;
        Ok(())
    }

    /// Add a finite mark (duplicates and out-of-bounds values kept, equal values first) whose
    /// label is Pango markup for its label gadget; invalid markup lays out empty. Resizes.
    pub fn add_mark(
        &self,
        value: f64,
        position: ScalePosition,
        label: Option<&str>,
    ) -> Result<ScaleMarkId, ScaleError> {
        self.widget().ensure_live()?;
        if !value.is_finite() {
            return Err(ScaleError::NonFinite);
        }
        let inverted = self.inner.range.snapshot().inverted;
        let id = {
            let mut state = self.inner.state.borrow_mut();
            state.next_mark += 1;
            let id = ScaleMarkId {
                owner: self.inner.owner,
                sequence: state.next_mark,
            };
            sort_marks(&mut state.marks, inverted);
            let index = state.marks.partition_point(|mark| {
                if inverted {
                    mark.value > value
                } else {
                    mark.value < value
                }
            });
            let side = if matches!(position, ScalePosition::Left | ScalePosition::Top) {
                ScaleMarkSide::Before
            } else {
                ScaleMarkSide::After
            };
            let label = label.map(str::to_owned);
            let mark = ScaleMark {
                id,
                value,
                side,
                label,
            };
            state.marks.insert(index, mark);
            id
        };
        self.marks_changed();
        Ok(id)
    }

    pub fn remove_mark(&self, id: ScaleMarkId) -> Result<(), ScaleError> {
        self.widget().ensure_live()?;
        {
            let mut state = self.inner.state.borrow_mut();
            let index = state
                .marks
                .iter()
                .position(|mark| mark.id == id)
                .ok_or(ScaleError::ForeignOrUnknownMark)?;
            state.marks.remove(index);
        }
        self.marks_changed();
        Ok(())
    }

    /// Source clear always requests resize; the change signal fires only when nonempty.
    pub fn clear_marks(&self) {
        if self.widget().is_destroyed() {
            return;
        }
        let removed = std::mem::take(&mut self.inner.state.borrow_mut().marks);
        if removed.is_empty() {
            self.update_mark_classes();
            self.refresh(true);
        } else {
            self.marks_changed();
        }
    }

    fn marks_changed(&self) {
        self.update_mark_classes();
        self.inner.changed.emit(&ScaleChangeKind::Marks);
        self.refresh(true);
    }

    /// GTK tags the scale node with marks-before/marks-after (and the legacy has-marks classes)
    /// while a marks container exists on that side; a failed class update keeps old classes.
    fn update_mark_classes(&self) {
        let (before, after) = {
            let state = self.inner.state.borrow();
            let has = |side| state.marks.iter().any(|mark| mark.side == side);
            (has(ScaleMarkSide::Before), has(ScaleMarkSide::After))
        };
        let Ok(context) = self.widget().get_style_context() else {
            return;
        };
        for (present, classes) in [
            (before, [MARKS_BEFORE_CLASS, HAS_MARKS_ABOVE_CLASS]),
            (after, [MARKS_AFTER_CLASS, HAS_MARKS_BELOW_CLASS]),
        ] {
            for class in classes {
                if present {
                    let _ = context.add_class(class);
                } else {
                    context.remove_class(class);
                }
            }
        }
    }

    /// Compatibility class-phase override: ordinary signal handlers precede it;
    /// None continues with after-handlers, then the numeric default.
    pub fn set_formatter(&self, formatter: impl Fn(f64) -> Option<String> + 'static) {
        self.replace_formatter(Some(Rc::new(formatter)));
    }

    pub fn clear_formatter(&self) {
        self.replace_formatter(None);
    }

    fn replace_formatter(&self, formatter: Option<Formatter>) {
        let previous = self.inner.formatter.replace(formatter);
        drop(previous);
        self.inner.changed.emit(&ScaleChangeKind::Formatter);
        self.refresh(true);
    }

    /// Formatted value text, falling back to fixed-point digits when no phase answers.
    pub fn format_value(&self, value: f64) -> String {
        self.emit_format_value(value)
            .unwrap_or_else(|| default_format(value, self.digits()))
    }

    /// Emit format-value: handlers, then the formatter or class, then after-handlers. The first
    /// Some result, including empty text, wins; None when every phase declined or was stopped.
    pub fn emit_format_value(&self, value: f64) -> Option<String> {
        let stopped = Rc::new(Cell::new(false));
        self.inner.format_stops.borrow_mut().push(stopped.clone());
        let _frame = FormatFrame(&self.inner.format_stops);
        let ordinary = self.inner.format_value.snapshot_ids();
        let after = self.inner.format_after.snapshot_ids();
        let mut result = None;
        let mut accept = |_, text: Option<String>| {
            result = text;
            result.is_some()
        };
        self.inner
            .format_value
            .emit_in(&value, &ordinary, &mut accept, || stopped.get());
        if result.is_none() && !stopped.get() {
            let formatter = self.inner.formatter.borrow().clone();
            let class = self.inner.class.borrow().clone();
            result = match (formatter, class) {
                (Some(formatter), _) => formatter(value),
                (None, Some(class)) => class.format_value(self, value),
                (None, None) => None,
            };
        }
        if result.is_none() && !stopped.get() {
            let mut accept = |_, text: Option<String>| {
                result = text;
                result.is_some()
            };
            self.inner
                .format_after
                .emit_in(&value, &after, &mut accept, || stopped.get());
        }
        result
    }

    /// Stop the innermost format-value emission; false when none is running.
    pub fn stop_format_value_emission(&self) -> bool {
        let stops = self.inner.format_stops.borrow();
        stops.last().map(|stopped| stopped.set(true)).is_some()
    }

    pub fn presentation_snapshot(&self) -> Result<ScalePresentationSnapshot, ScaleError> {
        self.widget().ensure_live()?;
        let snapshot = self.snapshot();
        let value_text = snapshot
            .draw_value
            .then(|| self.format_value(snapshot.range.adjustment.value));
        Ok(ScalePresentationSnapshot {
            snapshot,
            value_text,
        })
    }

    pub fn connect_changed(&self, callback: impl Fn(&ScaleChangeKind) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.inner.changed.disconnect(handler)
    }

    /// Observe the new value after each value-changed emission.
    pub fn connect_value_changed(&self, callback: impl Fn(&f64) + 'static) -> HandlerId {
        self.inner.value_changed.connect(callback)
    }

    pub fn connect_value_changed_after(&self, callback: impl Fn(&f64) + 'static) -> HandlerId {
        self.inner.value_changed.connect_after(callback)
    }

    pub fn disconnect_value_changed(&self, handler: HandlerId) -> bool {
        self.inner.value_changed.disconnect(handler)
    }

    /// gtk_scale_get_layout_offsets: the class get_layout_offsets slot, whose default reports
    /// the value content box origin of the last allocation or paint.
    pub fn get_layout_offsets(&self) -> ScaleLayoutOffsets {
        let class = self.inner.class.borrow().clone();
        match class {
            Some(class) => class.get_layout_offsets(self),
            None => self.get_layout_offsets_default(),
        }
    }

    /// gtk_scale_get_layout: the painted value layout (format-value text, widget font, line box
    /// at the origin); None while the value is not drawn. Needs hierarchy text services.
    pub fn get_layout(&self) -> Result<Option<ShapedTextLayout>, ScaleError> {
        if !self.draw_value() {
            return Ok(None);
        }
        let widget = self.widget();
        let context = widget.get_style_context().map_err(RangeStyleError::from)?;
        let flags = WidgetPathState::from_bits(widget.get_state_flags().bits())
            .map_err(|error| render_failure("state flags", error))?;
        let text = ScaleText::resolve(&widget, &context, flags)?;
        self.value_layout(&text).map(Some)
    }

    fn value_layout(&self, text: &ScaleText) -> Result<ShapedTextLayout, ScaleError> {
        text.value_layout(&self.format_value(self.value()))
    }

    /// Publish one self allocation: the Range keeps the contents and slider boxes and the
    /// value content origin becomes the default layout offsets.
    fn record_frame(&self, frame: &ScaleFrame) {
        self.range().record_geometry(frame.contents, frame.slider);
        let offsets = frame
            .value
            .map_or_else(ScaleLayoutOffsets::default, |value| ScaleLayoutOffsets {
                x: value.content.x(),
                y: value.content.y(),
            });
        self.inner.value_layout_offsets.set(offsets);
    }

    /// Widget-local gadget boxes of the allocation with the slider at a value: border boxes for
    /// hit tests, trough content and slider margin boxes for GTK's coordinate mapping.
    pub(crate) fn input_layout(
        &self,
        value: f64,
    ) -> Result<crate::range_input::RangeInputLayout, ScaleError> {
        let allocation = self.widget().allocation();
        let local = PixelRect::new(
            0,
            0,
            u32::try_from(allocation.width).unwrap_or(0),
            u32::try_from(allocation.height).unwrap_or(0),
        )?;
        let mut renderer = ScaleRenderer::new(self)?;
        renderer.snapshot.range.adjustment.value = finite(value)?;
        let frame = renderer.allocate(local)?;
        let trough = renderer.trough.style.margin.inner_box(frame.trough)?;
        let slider_border = renderer.slider.style.margin.inner_box(frame.slider)?;
        Ok(crate::range_input::RangeInputLayout {
            bounds: local,
            trough,
            trough_content: frame.geometry.trough,
            slider: frame.geometry.slider,
            slider_border: frame.geometry.slider.map(|_| slider_border),
            steppers: [None; crate::range_input::RANGE_STEPPER_SLOTS],
        })
    }

    /// GtkRange pointer state: mouse and grab locations, zoom, slider and trough states.
    pub fn input_state(&self) -> Option<crate::range_input::RangeInputSnapshot> {
        self.input().map(|input| input.snapshot())
    }

    fn input(&self) -> Option<crate::range_input::RangeInput> {
        self.inner.input.borrow().clone()
    }

    /// Last self measure, allocation or draw failure.
    pub fn take_render_error(&self) -> Option<ScaleError> {
        self.inner.render_error.borrow_mut().take()
    }

    pub fn get_layout_offsets_default(&self) -> ScaleLayoutOffsets {
        if self.draw_value() {
            self.inner.value_layout_offsets.get()
        } else {
            ScaleLayoutOffsets::default()
        }
    }

    pub fn set_class(&self, class: Option<Rc<dyn ScaleClass>>) {
        let retired = self.inner.class.replace(class);
        drop(retired);
    }

    pub fn connect_format_value(
        &self,
        function: impl Fn(f64) -> Option<String> + 'static,
    ) -> HandlerId {
        self.inner
            .format_value
            .connect(move |value| function(*value))
    }

    pub fn connect_format_value_after(
        &self,
        function: impl Fn(f64) -> Option<String> + 'static,
    ) -> HandlerId {
        self.inner
            .format_after
            .connect(move |value| function(*value))
    }

    pub fn disconnect_format_value(&self, handler: HandlerId) -> bool {
        self.inner.format_value.disconnect(handler) || self.inner.format_after.disconnect(handler)
    }

    pub fn set_format_value_handler_blocked(&self, handler: HandlerId, blocked: bool) -> bool {
        self.inner.format_value.set_blocked(handler, blocked)
            || self.inner.format_after.set_blocked(handler, blocked)
    }

    pub fn property(&self, property: ScaleProperty) -> ScalePropertyValue {
        match property {
            ScaleProperty::Digits => ScalePropertyValue::I32(self.digits()),
            ScaleProperty::DrawValue => ScalePropertyValue::Bool(self.draw_value()),
            ScaleProperty::HasOrigin => ScalePropertyValue::Bool(self.has_origin()),
            ScaleProperty::ValuePosition => ScalePropertyValue::Position(self.value_position()),
        }
    }

    pub fn set_property(
        &self,
        property: ScaleProperty,
        value: ScalePropertyValue,
    ) -> Result<(), ScaleError> {
        // GObject freezes notify for one property write and emits the queue newest first.
        let _freeze = self.widget().freeze_property_notify();
        match (property, value) {
            (ScaleProperty::Digits, ScalePropertyValue::I32(value)) => self.set_digits(value),
            (ScaleProperty::DrawValue, ScalePropertyValue::Bool(value)) => {
                self.set_draw_value(value)
            }
            (ScaleProperty::HasOrigin, ScalePropertyValue::Bool(value)) => {
                self.set_has_origin(value);
                Ok(())
            }
            (ScaleProperty::ValuePosition, ScalePropertyValue::Position(value)) => {
                self.set_value_position(value);
                Ok(())
            }
            _ => Err(ScaleError::InvalidProperty),
        }
    }

    pub fn connect_property_notify(
        &self,
        function: impl Fn(&ScalePropertyNotification) + 'static,
    ) -> HandlerId {
        self.inner.property_notify.connect(function)
    }

    pub fn disconnect_property_notify(&self, handler: HandlerId) -> bool {
        self.inner.property_notify.disconnect(handler)
    }

    pub fn measure_axis(
        &self,
        contents: BoxMeasurement,
        metrics: &ScaleLayoutMetrics,
        orientation: BoxOrientation,
    ) -> Result<RequestedSize, ScaleError> {
        let snapshot = self.snapshot();
        let border = range_border(&snapshot, metrics)?;
        let value = if snapshot.draw_value {
            main_size(metrics.value, orientation)
        } else {
            0
        };
        let subclass = RequestedSize::new(value, value)?;
        Ok(self
            .range()
            .measure_geometry(contents, border, orientation, subclass)?)
    }

    /// Compute painted geometry from caller boxes and metrics and record the slider in the
    /// Range and the value-label origin in this Scale. A class-overridden range border refuses.
    pub(crate) fn capture_geometry(
        &self,
        snapshot: &ScaleSnapshot,
        input: ScaleLayoutInput,
        metrics: &ScaleLayoutMetrics,
    ) -> Result<ScaleGeometry, ScaleError> {
        let border = range_border(snapshot, metrics)?;
        if self.range().range_border(border)? != border {
            return Err(ScaleError::InvalidMetrics);
        }
        let geometry = snapshot.geometry(input, metrics)?;
        let value = snapshot.range.adjustment.value;
        let slider = slider_rect(snapshot, input, metrics.slider, value)?;
        self.range().record_geometry(input.contents_margin, slider);
        let offsets = geometry
            .value_label
            .map_or_else(ScaleLayoutOffsets::default, |bounds| ScaleLayoutOffsets {
                x: bounds.x(),
                y: bounds.y(),
            });
        self.inner.value_layout_offsets.set(offsets);
        Ok(geometry)
    }
}

struct ScaleWidgetClass(Weak<Inner>);

impl ScaleWidgetClass {
    fn scale(&self) -> Option<Scale> {
        self.0.upgrade().map(|inner| Scale { inner })
    }

    /// Self-styled request; -1 reports a failed measurement, kept for take_render_error.
    fn measure(&self, orientation: BoxOrientation) -> WidgetAxisSize {
        let unmeasured = WidgetAxisSize {
            minimum: -1,
            natural: -1,
        };
        let Some(scale) = self.scale() else {
            return unmeasured;
        };
        let request = ScaleRenderer::new(&scale).and_then(|renderer| renderer.measure(orientation));
        match request {
            // checked_extent bounds both values by i32::MAX.
            Ok(request) => WidgetAxisSize {
                minimum: request.minimum() as i32,
                natural: request.natural() as i32,
            },
            Err(error) => {
                scale.inner.render_error.replace(Some(error));
                unmeasured
            }
        }
    }
}

impl crate::widget::WidgetClass for ScaleWidgetClass {
    fn get_preferred_width(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(BoxOrientation::Horizontal)
    }

    fn get_preferred_height(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(BoxOrientation::Vertical)
    }

    /// gtk_scale_size_allocate: the range, contents, trough and slider boxes, then the marks
    /// containers and the value; the clip grows over marks and value outside the allocation.
    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: GdkRectangle,
        _baseline: i32,
    ) -> Result<(), WidgetClassError> {
        let scale = self.scale().ok_or(WidgetClassError::StaleOperation)?;
        widget.size_allocate_default(allocation)?;
        if let Some(input) = scale.input() {
            input
                .allocate(allocation)
                .map_err(|error| WidgetClassError::Native(Box::new(error)))?;
        }
        let frame = gdk_pixel_rect(allocation)
            .and_then(|bounds| ScaleRenderer::new(&scale)?.allocate(bounds))
            .and_then(|frame| {
                scale.record_frame(&frame);
                frame.clip()
            });
        match frame {
            Ok(clip) => widget.set_clip(clip),
            Err(error) => {
                scale.inner.render_error.replace(Some(error));
                Ok(())
            }
        }
    }

    fn realize(&self, widget: &WidgetState) -> Result<(), crate::widget::WidgetNativeError> {
        match self.scale().and_then(|scale| scale.input()) {
            Some(input) => input.realize(widget),
            None => widget.realize_default(),
        }
    }

    fn map<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        let input = self.scale().and_then(|scale| scale.input());
        Box::pin(async move {
            match input {
                Some(input) => input.map(widget).await,
                None => widget.map_default().await,
            }
        })
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        let input = self.scale().and_then(|scale| scale.input());
        Box::pin(async move {
            match input {
                Some(input) => input.unmap(widget).await,
                None => widget.unmap_default().await,
            }
        })
    }

    fn unrealize<'a>(
        &'a self,
        widget: &'a WidgetState,
    ) -> crate::widget::WidgetNativeClassFuture<'a> {
        let input = self.scale().and_then(|scale| scale.input());
        Box::pin(async move {
            match input {
                Some(input) => input.unrealize(widget).await,
                None => widget.unrealize_default().await,
            }
        })
    }

    fn event(&self, event: &crate::widget::WidgetEvent) -> bool {
        self.scale()
            .and_then(|scale| scale.input())
            .is_some_and(|input| input.event(event))
    }

    fn scroll_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        match self.scale().and_then(|scale| scale.input()) {
            Some(input) => input.scroll_event(event),
            None => false,
        }
    }

    fn state_flags_changed(&self, change: &crate::widget::WidgetStateFlagsChange) {
        if let Some(input) = self.scale().and_then(|scale| scale.input()) {
            input.state_flags_changed(change);
        }
    }

    /// gtk_range_key_press before the default key handling (bindings).
    fn key_press_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        self.scale()
            .and_then(|scale| scale.input())
            .is_some_and(|input| input.key_press(event))
            || event.widget.key_event_default(event)
    }

    fn grab_notify(&self, _widget: &WidgetState, was_shadowed: bool) {
        if let Some(input) = self.scale().and_then(|scale| scale.input()) {
            input.grab_notify(was_shadowed);
        }
    }

    /// gtk_scale_draw over the current allocation; missing text services draw nothing and are
    /// kept for take_render_error.
    fn draw_checked(&self, draw: &crate::widget::WidgetDraw) -> Result<bool, WidgetClassError> {
        let scale = self.scale().ok_or(WidgetClassError::StaleOperation)?;
        let allocation = draw.widget.allocation();
        if allocation.width <= 0 || allocation.height <= 0 {
            return Ok(false);
        }
        let result = gdk_pixel_rect(allocation).and_then(|bounds| {
            let renderer = ScaleRenderer::new(&scale)?;
            let frame = renderer.allocate(bounds)?;
            scale.record_frame(&frame);
            renderer.draw(&frame, draw)
        });
        match result {
            Ok(()) => Ok(false),
            Err(error @ ScaleError::MissingServices(_)) => {
                scale.inner.render_error.replace(Some(error));
                Ok(false)
            }
            Err(error) => Err(WidgetClassError::Drawing(Box::new(error))),
        }
    }
}

// CSS node names and classes of GTK's Scale gadget tree (gtkscale.c/gtkrange.c).
const CONTENTS_NODE: &str = "contents";
const TROUGH_NODE: &str = "trough";
const SLIDER_NODE: &str = "slider";
const HIGHLIGHT_NODE: &str = "highlight";
const FILL_NODE: &str = "fill";
const VALUE_NODE: &str = "value";
const MARKS_NODE: &str = "marks";
const MARK_NODE: &str = "mark";
const INDICATOR_NODE: &str = "indicator";
const LABEL_NODE: &str = "label";
const TOP_CLASS: &str = "top";
const BOTTOM_CLASS: &str = "bottom";
const MARKS_BEFORE_CLASS: &str = "marks-before";
const MARKS_AFTER_CLASS: &str = "marks-after";
const HAS_MARKS_ABOVE_CLASS: &str = "scale-has-marks-above";
const HAS_MARKS_BELOW_CLASS: &str = "scale-has-marks-below";
/// gtk_render_line strokes a one-pixel butt-capped line through half-pixel centers.
const INDICATOR_LINE_WIDTH: f64 = 1.0;
const HALF_PIXEL: f64 = 0.5;
const HALF_DIVISOR: i64 = 2;
/// Cubic Bezier control distance approximating a quarter ellipse.
const QUARTER_ARC_KAPPA: f64 = 0.552_284_749_830_793_6;
const BOX_SIDE_COUNT: usize = 4;

type NodePath<'a> = (&'a str, &'a [&'a str]);

fn render_failure(stage: &'static str, error: impl fmt::Debug) -> ScaleError {
    ScaleError::Render {
        stage,
        detail: format!("{error:?}"),
    }
}

fn gdk_pixel_rect(rect: GdkRectangle) -> Result<PixelRect, ScaleError> {
    let extent = |value: i32| u32::try_from(value).map_err(|_| ScaleError::InvalidBoxes);
    Ok(PixelRect::new(
        i64::from(rect.x),
        i64::from(rect.y),
        extent(rect.width)?,
        extent(rect.height)?,
    )?)
}

fn pixel_gdk_rect(rect: PixelRect) -> Result<GdkRectangle, ScaleError> {
    let narrow = |value: i64| i32::try_from(value).map_err(|_| ScaleError::ArithmeticOverflow);
    Ok(GdkRectangle {
        x: narrow(rect.x())?,
        y: narrow(rect.y())?,
        width: narrow(i64::from(rect.width()))?,
        height: narrow(i64::from(rect.height()))?,
    })
}

/// Pango-style logical pixel extent of a fractional layout size.
fn layout_extent(value: f64) -> Result<u32, ScaleError> {
    let value = value.ceil();
    if value.is_finite() && value >= 0.0 && value <= f64::from(MAX_METRIC_EXTENT) {
        Ok(value as u32)
    } else {
        Err(ScaleError::ArithmeticOverflow)
    }
}

/// One CSS gadget: computed style plus signed margin + border + padding extents (negative
/// margins shrink the request as in GTK); nonnegative per-side insets feed layout metrics.
#[derive(Clone)]
pub(crate) struct ScaleGadget {
    style: CssComputedStyle,
    insets: WidgetPaintPadding,
    signed: crate::css::CssInsets,
}

impl ScaleGadget {
    pub(crate) fn new(style: CssComputedStyle) -> Result<Self, ScaleError> {
        let signed = crate::legacy_style::css_gadget_insets(style.clone())
            .map_err(|error| render_failure("gadget extents", error))?;
        let side = |value: i32| value.max(0).unsigned_abs();
        let insets = WidgetPaintPadding {
            left: side(signed.left),
            top: side(signed.top),
            right: side(signed.right),
            bottom: side(signed.bottom),
        };
        Ok(Self {
            style,
            insets,
            signed,
        })
    }

    /// gtk_css_gadget_get_preferred_size: the content request raised to the CSS minimum size,
    /// plus margin, border and padding.
    fn preferred(&self, content: ScaleSize) -> Result<ScaleSize, ScaleError> {
        let width = content.width.max(self.style.minimum_width);
        let height = content.height.max(self.style.minimum_height);
        let extent = |size: u32, extra: i64| (i64::from(size) + extra).max(0).unsigned_abs();
        Ok(ScaleSize {
            width: checked_extent(extent(width, self.signed.horizontal()))?,
            height: checked_extent(extent(height, self.signed.vertical()))?,
        })
    }

    pub(crate) fn content(&self, margin_box: PixelRect) -> Result<PixelRect, ScaleError> {
        Ok(self.signed.inner_box(margin_box)?)
    }

    /// Painted border widths, top/right/bottom/left: the extents less margin and padding.
    fn border_widths(&self) -> [u32; BOX_SIDE_COUNT] {
        let style = &self.style;
        let side = |inset: i32, margin: i32, padding: u32| {
            (i64::from(inset) - i64::from(margin) - i64::from(padding))
                .clamp(0, i64::from(u32::MAX)) as u32
        };
        [
            side(self.signed.top, style.margin.top, style.padding.top),
            side(self.signed.right, style.margin.right, style.padding.right),
            side(
                self.signed.bottom,
                style.margin.bottom,
                style.padding.bottom,
            ),
            side(self.signed.left, style.margin.left, style.padding.left),
        ]
    }
}

/// Per-side marks container, mark, indicator and label gadgets.
#[derive(Clone)]
struct ScaleMarkStyles {
    marks: ScaleGadget,
    mark: ScaleGadget,
    indicator: ScaleGadget,
    label: ScaleGadget,
}

/// One mark label laid out from Pango markup, with the foreground of each attribute span.
struct ScaleMarkText {
    layout: ItemizedTextLayout,
    colors: Vec<Option<crate::color::ProfiledColor>>,
}

impl ScaleMarkText {
    fn size(&self) -> Result<ScaleSize, ScaleError> {
        Ok(ScaleSize {
            width: layout_extent(self.layout.width())?,
            height: layout_extent(self.layout.height())?,
        })
    }
}

/// The widget font resolved through its style context, font map and text render services,
/// as gtk_widget_create_pango_layout uses for the value and mark layouts.
struct ScaleText {
    services: Rc<LabelRenderServices>,
    font_map: crate::font_chooser::FontMap,
    font: Arc<crate::font::Font>,
    description: TextFontDescription,
    size: f64,
    direction: TextShapeDirection,
}

impl ScaleText {
    fn resolve(
        widget: &WidgetState,
        context: &StyleContext,
        flags: WidgetPathState,
    ) -> Result<Self, ScaleError> {
        let services = widget
            .effective_label_render_services()?
            .ok_or(ScaleError::MissingServices("text render services"))?;
        let font_map = widget
            .effective_font_map()?
            .ok_or(ScaleError::MissingServices("font map"))?;
        let description = context
            .get_font_for_render(flags)
            .map_err(|error| render_failure("font description", error))?
            .ok_or(ScaleError::MissingServices("font description"))?;
        let size = f64::from(description.size) / f64::from(TEXT_FONT_SCALE);
        if !description.absolute_size || !size.is_finite() || size <= 0.0 {
            return Err(render_failure("font size", "unresolved logical size"));
        }
        let font = font_map
            .resolve(&description)
            .map_err(|error| render_failure("font face", error))?
            .font();
        let direction = match widget.direction() {
            WidgetLayoutDirection::RightToLeft => TextShapeDirection::RightToLeft,
            _ => TextShapeDirection::LeftToRight,
        };
        Ok(Self {
            services,
            font_map,
            font,
            description,
            size,
            direction,
        })
    }

    /// Unwrapped plain value text with its top-left line box at the origin.
    fn value_layout(&self, text: &str) -> Result<ShapedTextLayout, ScaleError> {
        let origin = PathPoint::new(0.0, 0.0).map_err(|error| render_failure("origin", error))?;
        let mut options = ShapedTextLayoutOptions::new(
            origin,
            f64::from(crate::layout::MAX_PIXEL_COUNT),
            self.size,
            self.direction,
        );
        options.missing_glyphs = self.services.missing_glyphs;
        ShapedTextLayout::from_text_clipped(
            self.font.clone(),
            text,
            options,
            &self.services.shaping,
        )
        .map_err(|error| render_failure("value layout", error))
    }

    /// pango_layout_set_markup for a mark label at origin: text split at attribute edges into
    /// itemized spans (font, size, shaping, rise) with their foreground colors.
    fn mark_text(&self, markup: &str, origin: PathPoint) -> Result<ScaleMarkText, ScaleError> {
        let parsed = TextMarkup::parse(markup).ok();
        let (text, runs) = parsed
            .as_ref()
            .map_or(("", &[][..]), |markup| (markup.text(), markup.runs()));
        let mut cuts = vec![0, text.len()];
        for run in runs {
            cuts.extend([
                run.bytes.start.min(text.len()),
                run.bytes.end.min(text.len()),
            ]);
        }
        cuts.sort_unstable();
        cuts.dedup();
        let base = TextAttributesValues {
            font: Some(self.description.clone()),
            ..TextAttributesValues::default()
        };
        let mut spans = Vec::new();
        let mut colors = Vec::new();
        for pair in cuts.windows(2) {
            let bytes = pair[0]..pair[1];
            let active: Vec<_> = runs
                .iter()
                .filter(|run| run.bytes.start <= bytes.start && run.bytes.end >= bytes.end)
                .map(|run| run.style.clone())
                .collect();
            let values = crate::text_attributes::resolve_text_attributes(&base, &active)
                .map_err(|error| render_failure("mark attributes", error))?;
            let size_set = active
                .iter()
                .any(|style| style.is_set(TextAttributeKey::Size));
            let font_size =
                crate::widget_paint::label_paint_font_size(self.size, &values, size_set)
                    .map_err(|error| render_failure("mark font size", error))?;
            spans.push(ItemizedTextSpan {
                bytes,
                description: values
                    .font
                    .clone()
                    .unwrap_or_else(|| self.description.clone()),
                font_size,
                configuration: values.shaping_configuration(&self.services.shaping),
                rise: f64::from(values.rise) / f64::from(TEXT_FONT_SCALE),
            });
            colors.push(values.foreground);
        }
        if text.is_empty() {
            spans.clear();
            colors.clear();
        }
        let mut options = ItemizedTextLineOptions::new(origin, self.size);
        options.missing_glyphs = self.services.missing_glyphs;
        let layout = ItemizedTextLayout::from_attributed_text(
            &self.font_map,
            &self.description,
            text,
            &spans,
            options,
            0.0,
            ShapedTextWrapMode::None,
            None,
            &self.services.shaping,
        )
        .map_err(|error| render_failure("mark layout", error))?;
        Ok(ScaleMarkText { layout, colors })
    }
}

fn shaped_size(layout: &ShapedTextLayout) -> Result<ScaleSize, ScaleError> {
    let width = layout
        .lines()
        .iter()
        .map(|line| line.width())
        .fold(0.0, f64::max);
    Ok(ScaleSize {
        width: layout_extent(width)?,
        height: layout_extent(layout.height())?,
    })
}

/// gtk_scale_measure_mark: indicator and label share the larger extent along the scale axis
/// and stack across it.
fn stack_mark(
    axis: BoxOrientation,
    indicator: ScaleSize,
    label: ScaleSize,
) -> Result<ScaleSize, ScaleError> {
    let sum = |left: u32, right: u32| checked_extent(u64::from(left) + u64::from(right));
    Ok(match axis {
        BoxOrientation::Horizontal => ScaleSize {
            width: indicator.width.max(label.width),
            height: sum(indicator.height, label.height)?,
        },
        BoxOrientation::Vertical => ScaleSize {
            width: sum(indicator.width, label.width)?,
            height: indicator.height.max(label.height),
        },
    })
}

#[derive(Clone, Copy)]
struct ScaleValueBox {
    margin: PixelRect,
    content: PixelRect,
}

/// One allocation of the Scale gadget tree in allocation coordinates.
struct ScaleFrame {
    allocation: PixelRect,
    contents: PixelRect,
    trough: PixelRect,
    slider: PixelRect,
    value: Option<ScaleValueBox>,
    geometry: ScaleGeometry,
}

impl ScaleFrame {
    /// The widget clip: allocation united with mark and value allocations.
    fn clip(&self) -> Result<GdkRectangle, ScaleError> {
        let mut clip = pixel_gdk_rect(self.allocation)?;
        let marks = self.geometry.marks.iter().map(|mark| mark.bounds);
        let bands = self.geometry.mark_bands.iter().flatten().copied();
        let value = self.value.map(|value| value.margin);
        for rect in marks.chain(bands).chain(value) {
            clip = clip
                .union(&pixel_gdk_rect(rect)?)
                .map_err(ScaleError::Geometry)?;
        }
        Ok(clip)
    }
}

/// Styles, text and metrics resolved for one measure, allocation or draw pass.
struct ScaleRenderer {
    scale: Scale,
    widget: WidgetState,
    snapshot: ScaleSnapshot,
    text: ScaleText,
    root: ScaleGadget,
    contents: ScaleGadget,
    trough: ScaleGadget,
    slider: ScaleGadget,
    highlight: Option<ScaleGadget>,
    fill: Option<ScaleGadget>,
    value: Option<ScaleGadget>,
    sides: [Option<ScaleMarkStyles>; 2],
    contents_request: ScaleSize,
    metrics: ScaleLayoutMetrics,
}

impl ScaleRenderer {
    fn new(scale: &Scale) -> Result<Self, ScaleError> {
        let widget = scale.widget();
        let context = widget.get_style_context().map_err(RangeStyleError::from)?;
        let flags = WidgetPathState::from_bits(widget.get_state_flags().bits())
            .map_err(|error| render_failure("state flags", error))?;
        let text = ScaleText::resolve(&widget, &context, flags)?;
        let snapshot = scale.snapshot();
        let gadget = |path: &[NodePath<'_>]| -> Result<ScaleGadget, ScaleError> {
            let mut capture = context
                .capture()
                .map_err(|error| render_failure("style capture", error))?;
            for (name, classes) in path {
                capture = capture
                    .child(name, classes, flags)
                    .map_err(|error| render_failure("gadget style", error))?;
            }
            ScaleGadget::new(capture.computed())
        };
        // gtk_range_update_highlight_position/fill_position: top unless inverted.
        let origin_class = if snapshot.range.effective_inverted {
            BOTTOM_CLASS
        } else {
            TOP_CLASS
        };
        // gtk_range update_trough_state/update_slider_state: contents without prelight and
        // active, the trough, highlight, fill and slider with their own pointer states.
        let input = scale.input();
        let node_flags = |location| -> Result<WidgetPathState, ScaleError> {
            let state = match &input {
                Some(input) => input.gadget_state(location),
                None => widget.get_state_flags(),
            };
            WidgetPathState::from_bits(state.bits())
                .map_err(|error| render_failure("state flags", error))
        };
        let contents_flags = node_flags(crate::range_input::RangeLocation::None)?;
        let trough_flags = node_flags(crate::range_input::RangeLocation::Trough)?;
        let slider_flags = node_flags(crate::range_input::RangeLocation::Slider)?;
        let range_gadget = |child: Option<(NodePath<'_>, WidgetPathState)>,
                            trough: bool|
         -> Result<ScaleGadget, ScaleError> {
            let failure = |error| render_failure("gadget style", error);
            let mut capture = context
                .capture()
                .map_err(|error| render_failure("style capture", error))?
                .child(CONTENTS_NODE, &[], contents_flags)
                .map_err(failure)?;
            if trough {
                capture = capture
                    .child(TROUGH_NODE, &[], trough_flags)
                    .map_err(failure)?;
            }
            if let Some(((name, classes), flags)) = child {
                capture = capture.child(name, classes, flags).map_err(failure)?;
            }
            ScaleGadget::new(capture.computed())
        };
        let trough_child = |name: &str, classes: &[&str], flags| {
            range_gadget(Some(((name, classes), flags)), true)
        };
        let root = gadget(&[])?;
        let contents = range_gadget(None, false)?;
        let trough = range_gadget(None, true)?;
        let slider = trough_child(SLIDER_NODE, &[], slider_flags)?;
        let highlight = match snapshot.has_origin {
            true => Some(trough_child(HIGHLIGHT_NODE, &[origin_class], trough_flags)?),
            false => None,
        };
        let fill = match snapshot.range.show_fill_level {
            true => Some(trough_child(FILL_NODE, &[origin_class], trough_flags)?),
            false => None,
        };
        let value = match snapshot.draw_value {
            true => Some(gadget(&[(VALUE_NODE, &[])])?),
            false => None,
        };
        let mut sides = [None, None];
        for (index, (side, class)) in [
            (ScaleMarkSide::Before, TOP_CLASS),
            (ScaleMarkSide::After, BOTTOM_CLASS),
        ]
        .into_iter()
        .enumerate()
        {
            if !snapshot.marks.iter().any(|mark| mark.side == side) {
                continue;
            }
            let marks: NodePath<'_> = (MARKS_NODE, &[class]);
            let mark: NodePath<'_> = (MARK_NODE, &[]);
            sides[index] = Some(ScaleMarkStyles {
                marks: gadget(&[marks])?,
                mark: gadget(&[marks, mark])?,
                indicator: gadget(&[marks, mark, (INDICATOR_NODE, &[])])?,
                label: gadget(&[marks, mark, (LABEL_NODE, &[])])?,
            });
        }
        let mut renderer = Self {
            scale: scale.clone(),
            widget,
            snapshot,
            text,
            root,
            contents,
            trough,
            slider,
            highlight,
            fill,
            value,
            sides,
            contents_request: ScaleSize::default(),
            metrics: ScaleLayoutMetrics {
                slider: ScaleSize::default(),
                value: ScaleSize::default(),
                highlight_minimum_length: 0,
                mark_separation: SCALE_MARK_SEPARATION,
                marks: Vec::new(),
                marks_insets: [WidgetPaintPadding::default(); 2],
            },
        };
        renderer.resolve_requests()?;
        Ok(renderer)
    }

    fn side_styles(&self, side: ScaleMarkSide) -> Result<ScaleMarkStyles, ScaleError> {
        let index = usize::from(side == ScaleMarkSide::After);
        self.sides[index].clone().ok_or(ScaleError::InvalidMetrics)
    }

    /// Slider, highlight and fill size the trough, which sizes contents; the value is the larger
    /// formatted bound (gtk_scale_get_value_size); each mark stacks indicator and label.
    fn resolve_requests(&mut self) -> Result<(), ScaleError> {
        let orientation = self.snapshot.range.orientation;
        let empty = ScaleSize::default();
        let slider = self.slider.preferred(empty)?;
        let mut trough_content = slider;
        let mut highlight_minimum_length = 0;
        for gadget in [&self.highlight, &self.fill].into_iter().flatten() {
            let size = gadget.preferred(empty)?;
            trough_content.width = trough_content.width.max(size.width);
            trough_content.height = trough_content.height.max(size.height);
        }
        if let Some(highlight) = &self.highlight {
            highlight_minimum_length = main_size(highlight.preferred(empty)?, orientation);
        }
        let trough = self.trough.preferred(trough_content)?;
        self.contents_request = self.contents.preferred(trough)?;
        let value = match &self.value {
            Some(gadget) => {
                let numeric = self.snapshot.range.adjustment;
                let mut size = ScaleSize::default();
                for bound in [numeric.lower, numeric.upper] {
                    let text = self.scale.format_value(bound);
                    let bound = shaped_size(&self.text.value_layout(&text)?)?;
                    size.width = size.width.max(bound.width);
                    size.height = size.height.max(bound.height);
                }
                gadget.preferred(size)?
            }
            None => empty,
        };
        let origin = PathPoint::new(0.0, 0.0).map_err(|error| render_failure("origin", error))?;
        let mut marks = Vec::with_capacity(self.snapshot.marks.len());
        for mark in &self.snapshot.marks {
            let styles = self.side_styles(mark.side)?;
            let indicator = styles.indicator.preferred(empty)?;
            let content = match &mark.label {
                Some(markup) => {
                    let label = self.text.mark_text(markup, origin)?.size()?;
                    stack_mark(orientation, indicator, styles.label.preferred(label)?)?
                }
                None => indicator,
            };
            marks.push(ScaleMarkMetrics {
                id: mark.id,
                minimum: styles.mark.preferred(content)?,
                indicator,
                insets: styles.mark.insets,
            });
        }
        let insets = |index: usize| {
            self.sides[index]
                .as_ref()
                .map_or_else(WidgetPaintPadding::default, |styles| styles.marks.insets)
        };
        self.metrics = ScaleLayoutMetrics {
            slider,
            value,
            highlight_minimum_length,
            mark_separation: SCALE_MARK_SEPARATION,
            marks,
            marks_insets: [insets(0), insets(1)],
        };
        Ok(())
    }

    fn contents_measurement(&self) -> Result<BoxMeasurement, ScaleError> {
        let size = self.contents_request;
        Ok(BoxMeasurement {
            horizontal: RequestedSize::new(size.width, size.width)?,
            vertical: RequestedSize::new(size.height, size.height)?,
        })
    }

    /// gtk_range_measure inside the scale node's CSS box, then gtk_scale_get_preferred_width or
    /// height: along the scale axis the larger marks container also bounds the request.
    fn measure(&self, orientation: BoxOrientation) -> Result<RequestedSize, ScaleError> {
        let border = range_border(&self.snapshot, &self.metrics)?;
        let value = match self.value {
            Some(_) => main_size(self.metrics.value, orientation),
            None => 0,
        };
        let range = self.scale.range().measure_geometry(
            self.contents_measurement()?,
            border,
            orientation,
            RequestedSize::new(value, value)?,
        )?;
        let style = &self.root.style;
        let css_minimum = ScaleSize {
            width: style.minimum_width,
            height: style.minimum_height,
        };
        let css_minimum = main_size(css_minimum, orientation);
        let (extra, _) = padding_axes(self.root.insets, orientation);
        let grow = |request: u32| checked_extent(u64::from(request.max(css_minimum)) + extra);
        let mut minimum = grow(range.minimum())?;
        let mut natural = grow(range.natural())?;
        if orientation == self.snapshot.range.orientation {
            let resolved = resolve_metrics(&self.snapshot, &self.metrics)?;
            let marks = resolved.before_main.max(resolved.after_main);
            minimum = minimum.max(marks);
            natural = natural.max(marks);
        }
        Ok(RequestedSize::new(minimum, natural)?)
    }

    /// gtk_range_allocate and gtk_scale_size_allocate over one allocation: the scale node's
    /// content box receives the bordered contents box, whose content is the trough.
    fn allocate(&self, allocation: PixelRect) -> Result<ScaleFrame, ScaleError> {
        let border = range_border(&self.snapshot, &self.metrics)?;
        let range_content = self.root.content(allocation)?;
        let contents = self
            .scale
            .range()
            .allocate_contents(range_content, self.contents_measurement()?, border)?
            .contents;
        let trough = self.contents.content(contents)?;
        let input = ScaleLayoutInput {
            widget_bounds: allocation,
            range_margin: allocation,
            contents_margin: contents,
            trough_content: self.trough.content(trough)?,
        };
        let mut geometry = self.snapshot.geometry(input, &self.metrics)?;
        let numeric = self.snapshot.range.adjustment.value;
        let slider = slider_rect(&self.snapshot, input, self.metrics.slider, numeric)?;
        let value = match &self.value {
            Some(gadget) => {
                // gtk_scale_allocate_value centers on the slider's border box.
                let slider_border = self.slider.style.margin.inner_box(slider)?;
                let margin = value_rect(
                    &self.snapshot,
                    allocation,
                    slider_border,
                    self.metrics.value,
                )?;
                Some(ScaleValueBox {
                    margin,
                    content: gadget.content(margin)?,
                })
            }
            None => None,
        };
        geometry.value_label = value.map(|value| value.margin);
        Ok(ScaleFrame {
            allocation,
            contents,
            trough,
            slider,
            value,
            geometry,
        })
    }

    /// gtk_scale_draw: marks containers, then the range (scale node, contents, trough with fill
    /// and highlight, trough focus, slider), then the value gadget and its layout.
    fn draw(&self, frame: &ScaleFrame, draw: &crate::widget::WidgetDraw) -> Result<(), ScaleError> {
        let clip = VectorClipRect::from_rect(draw.context.clip)
            .map_err(|error| render_failure("clip", error))?;
        let mut painter = ScalePainter {
            clip,
            flatten: self.text.services.flatten,
            fills: Vec::new(),
        };
        let orientation = self.snapshot.range.orientation;
        for (index, band) in frame.geometry.mark_bands.iter().enumerate() {
            let (Some(band), Some(styles)) = (band, &self.sides[index]) else {
                continue;
            };
            painter.gadget(&styles.marks, *band)?;
            let marks = self.snapshot.marks.iter().zip(&frame.geometry.marks);
            for (mark, geometry) in marks {
                if usize::from(mark.side == ScaleMarkSide::After) != index {
                    continue;
                }
                painter.gadget(&styles.mark, geometry.bounds)?;
                painter.gadget(&styles.indicator, geometry.indicator)?;
                painter.indicator(&styles.indicator, geometry.indicator, orientation)?;
                if let (Some(markup), Some(bounds)) = (&mark.label, geometry.label) {
                    painter.gadget(&styles.label, bounds)?;
                    let content = styles.label.content(bounds)?;
                    let origin = PathPoint::new(content.x() as f64, content.y() as f64)
                        .map_err(|error| render_failure("label origin", error))?;
                    let text = self.text.mark_text(markup, origin)?;
                    painter.mark_text(&text, styles.label.style.color)?;
                }
            }
        }
        painter.gadget(&self.root, frame.allocation)?;
        painter.gadget(&self.contents, frame.contents)?;
        painter.gadget(&self.trough, frame.trough)?;
        if let (Some(fill), Some(bounds)) = (&self.fill, frame.geometry.fill_level) {
            painter.gadget(fill, bounds)?;
        }
        if let (Some(highlight), Some(bounds)) = (&self.highlight, frame.geometry.highlight) {
            painter.gadget(highlight, bounds)?;
        }
        if self.widget.has_visible_focus()? {
            painter.outline(&self.trough, frame.trough)?;
        }
        if frame.geometry.slider.is_some() {
            painter.gadget(&self.slider, frame.slider)?;
        }
        if let (Some(gadget), Some(value)) = (&self.value, frame.value) {
            painter.gadget(gadget, value.margin)?;
            let layout = self.scale.value_layout(&self.text)?;
            painter.value_text(layout, value.content, gadget.style.color)?;
        }
        draw.context
            .paint_vector_paints(&painter.fills)
            .map_err(|error| render_failure("paint", error))
    }
}

/// A border box with resolved elliptical corner radii (top-left, top-right, bottom-right,
/// bottom-left), scaled down as CSS requires when adjacent radii exceed a side.
#[derive(Clone, Copy)]
struct RoundedBox {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    radii: [[f64; 2]; BOX_SIDE_COUNT],
}

impl RoundedBox {
    fn new(rect: PixelRect, radii: crate::css::CssBorderRadii) -> Self {
        let width = f64::from(rect.width());
        let height = f64::from(rect.height());
        let corner = |radius: crate::css::CssCornerRadius| {
            [
                radius.x.resolve(width).max(0.0),
                radius.y.resolve(height).max(0.0),
            ]
        };
        let mut corners = [
            corner(radii.top_left),
            corner(radii.top_right),
            corner(radii.bottom_right),
            corner(radii.bottom_left),
        ];
        let mut factor: f64 = 1.0;
        for (sum, extent) in [
            (corners[0][0] + corners[1][0], width),
            (corners[3][0] + corners[2][0], width),
            (corners[0][1] + corners[3][1], height),
            (corners[1][1] + corners[2][1], height),
        ] {
            if sum > extent {
                factor = factor.min(extent / sum);
            }
        }
        for corner in &mut corners {
            corner[0] *= factor;
            corner[1] *= factor;
        }
        Self {
            x: rect.x() as f64,
            y: rect.y() as f64,
            width,
            height,
            radii: corners,
        }
    }

    /// Inner edge after top/right/bottom/left border widths; radii shrink by the adjacent side.
    fn inset(self, [top, right, bottom, left]: [u32; BOX_SIDE_COUNT]) -> Self {
        let [top, right, bottom, left] = [top, right, bottom, left].map(f64::from);
        let shrink = |[x, y]: [f64; 2], horizontal: f64, vertical: f64| {
            [(x - horizontal).max(0.0), (y - vertical).max(0.0)]
        };
        Self {
            x: self.x + left,
            y: self.y + top,
            width: (self.width - left - right).max(0.0),
            height: (self.height - top - bottom).max(0.0),
            radii: [
                shrink(self.radii[0], left, top),
                shrink(self.radii[1], right, top),
                shrink(self.radii[2], right, bottom),
                shrink(self.radii[3], left, bottom),
            ],
        }
    }

    /// Clockwise closed contour with one cubic quarter arc per rounded corner.
    fn append(self, path: &mut Vec<(f64, f64, PathCorner)>) {
        let (left, top) = (self.x, self.y);
        let (right, bottom) = (self.x + self.width, self.y + self.height);
        let [tl, tr, br, bl] = self.radii;
        path.push((left + tl[0], top, PathCorner::Start));
        path.push((right - tr[0], top, PathCorner::Line));
        path.push((right, top + tr[1], PathCorner::Arc(right, top)));
        path.push((right, bottom - br[1], PathCorner::Line));
        path.push((right - br[0], bottom, PathCorner::Arc(right, bottom)));
        path.push((left + bl[0], bottom, PathCorner::Line));
        path.push((left, bottom - bl[1], PathCorner::Arc(left, bottom)));
        path.push((left, top + tl[1], PathCorner::Line));
        path.push((left + tl[0], top, PathCorner::Arc(left, top)));
    }
}

/// How a contour point is reached: a new subpath, a line, or a quarter arc around a corner.
#[derive(Clone, Copy)]
enum PathCorner {
    Start,
    Line,
    Arc(f64, f64),
}

/// Collects clipped vector paints in painter order for one draw (Scale and Scrollbar).
pub(crate) struct ScalePainter {
    clip: VectorClipRect,
    flatten: FlattenOptions,
    fills: Vec<VectorClippedPaintFill>,
}

impl ScalePainter {
    pub(crate) fn new(clip: PixelRect, flatten: FlattenOptions) -> Result<Self, ScaleError> {
        Ok(Self {
            clip: VectorClipRect::from_rect(clip).map_err(|error| render_failure("clip", error))?,
            flatten,
            fills: Vec::new(),
        })
    }

    /// Already clipped fills, such as builtin-icon ink, in painter order.
    pub(crate) fn extend(&mut self, fills: Vec<VectorClippedPaintFill>) {
        self.fills.extend(fills);
    }

    pub(crate) fn finish(
        self,
        context: &crate::widget::WidgetDrawContext,
    ) -> Result<(), ScaleError> {
        context
            .paint_vector_paints(&self.fills)
            .map_err(|error| render_failure("paint", error))
    }

    fn push(
        &mut self,
        contour: &[(f64, f64, PathCorner)],
        paint: VectorPaint,
        rule: PathFillRule,
    ) -> Result<(), ScaleError> {
        let point = |x: f64, y: f64| {
            PathPoint::new(x, y).map_err(|error| render_failure("path point", error))
        };
        let mut builder = PathBuilder::new();
        let mut previous = (0.0, 0.0);
        for &(x, y, corner) in contour {
            let command = match corner {
                PathCorner::Start => {
                    if !builder.commands().is_empty() {
                        builder
                            .push(PathCommand::Close)
                            .map_err(|error| render_failure("path", error))?;
                    }
                    PathCommand::Move(point(x, y)?)
                }
                PathCorner::Line => PathCommand::Line(point(x, y)?),
                PathCorner::Arc(corner_x, corner_y) => PathCommand::Cubic {
                    control_one: point(
                        previous.0 + (corner_x - previous.0) * QUARTER_ARC_KAPPA,
                        previous.1 + (corner_y - previous.1) * QUARTER_ARC_KAPPA,
                    )?,
                    control_two: point(
                        x + (corner_x - x) * QUARTER_ARC_KAPPA,
                        y + (corner_y - y) * QUARTER_ARC_KAPPA,
                    )?,
                    end: point(x, y)?,
                },
            };
            builder
                .push(command)
                .map_err(|error| render_failure("path", error))?;
            previous = (x, y);
        }
        builder
            .push(PathCommand::Close)
            .map_err(|error| render_failure("path", error))?;
        let path = builder
            .snapshot()
            .flatten(self.flatten)
            .map_err(|error| render_failure("flatten", error))?;
        let fill = VectorPaintFill {
            path: Arc::new(path),
            paint,
            rule,
        };
        self.fills.push(fill.with_clip(self.clip));
        Ok(())
    }

    fn rectangle(x: f64, y: f64, width: f64, height: f64) -> Vec<(f64, f64, PathCorner)> {
        vec![
            (x, y, PathCorner::Start),
            (x + width, y, PathCorner::Line),
            (x + width, y + height, PathCorner::Line),
            (x, y + height, PathCorner::Line),
        ]
    }

    /// CSS gadget box: background color/gradient in the rounded border box, then the border;
    /// square boxes miter per-side colors, rounded ones use the top color. No box shadows.
    pub(crate) fn gadget(
        &mut self,
        gadget: &ScaleGadget,
        margin_box: PixelRect,
    ) -> Result<(), ScaleError> {
        let style = &gadget.style;
        let border_box = style.margin.inner_box(margin_box)?;
        self.paint_box(style, border_box, gadget.border_widths())
    }

    /// Use the same resolved CSS curves for native controls and scale gadgets.
    pub(crate) fn rounded_fills(
        style: &CssComputedStyle,
        bounds: PixelRect,
        clip: PixelRect,
        border: u32,
    ) -> Result<Vec<VectorClippedPaintFill>, ScaleError> {
        let mut painter = Self::new(clip, FlattenOptions::default())?;
        let border = border.min(bounds.width() / 2).min(bounds.height() / 2);
        painter.paint_box(style, bounds, [border; BOX_SIDE_COUNT])?;
        Ok(painter.fills)
    }

    fn paint_box(
        &mut self,
        style: &CssComputedStyle,
        border_box: PixelRect,
        widths: [u32; BOX_SIDE_COUNT],
    ) -> Result<(), ScaleError> {
        if border_box.is_empty() {
            return Ok(());
        }
        let outer = RoundedBox::new(border_box, style.border_radii);
        let mut contour = Vec::new();
        outer.append(&mut contour);
        if style.background.to_pixel().alpha != 0 {
            let paint = VectorPaint::Solid(style.background);
            self.push(&contour, paint, PathFillRule::NonZero)?;
        }
        let area = crate::geometry::LogicalRect {
            x: border_box.x() as f64,
            y: border_box.y() as f64,
            width: f64::from(border_box.width()),
            height: f64::from(border_box.height()),
        };
        let layers = style
            .background_image_layers(area)
            .map_err(|error| render_failure("background image", error))?;
        for ink in layers {
            let layer_clip = crate::css_image::css_ink_clip(&ink)
                .map_err(|error| render_failure("background image", error))?;
            let clip = self.clip;
            self.clip = clip.intersection(layer_clip);
            let pushed = self.push(&contour, ink.paint, PathFillRule::NonZero);
            self.clip = clip;
            pushed?;
        }
        if widths.iter().all(|width| *width == 0) {
            return Ok(());
        }
        let inner = outer.inset(widths);
        if !style.border_radii.is_right_angled() {
            inner.append(&mut contour);
            let paint = VectorPaint::Solid(style.border);
            return self.push(&contour, paint, PathFillRule::EvenOdd);
        }
        let outer_corners = [
            (outer.x, outer.y),
            (outer.x + outer.width, outer.y),
            (outer.x + outer.width, outer.y + outer.height),
            (outer.x, outer.y + outer.height),
        ];
        let inner_corners = [
            (inner.x, inner.y),
            (inner.x + inner.width, inner.y),
            (inner.x + inner.width, inner.y + inner.height),
            (inner.x, inner.y + inner.height),
        ];
        for (side, color) in style.border_colors().into_iter().enumerate() {
            if widths[side] == 0 {
                continue;
            }
            let next = (side + 1) % BOX_SIDE_COUNT;
            let quad = [
                (
                    outer_corners[side].0,
                    outer_corners[side].1,
                    PathCorner::Start,
                ),
                (
                    outer_corners[next].0,
                    outer_corners[next].1,
                    PathCorner::Line,
                ),
                (
                    inner_corners[next].0,
                    inner_corners[next].1,
                    PathCorner::Line,
                ),
                (
                    inner_corners[side].0,
                    inner_corners[side].1,
                    PathCorner::Line,
                ),
            ];
            self.push(&quad, VectorPaint::Solid(color), PathFillRule::NonZero)?;
        }
        Ok(())
    }

    /// Focus outline around a gadget's border box, offset by outline-offset.
    pub(crate) fn outline(
        &mut self,
        gadget: &ScaleGadget,
        margin_box: PixelRect,
    ) -> Result<(), ScaleError> {
        let outline = gadget.style.outline;
        let border_box = gadget.style.margin.inner_box(margin_box)?;
        let hidden = matches!(
            outline.style,
            crate::css::CssBorderStyle::None | crate::css::CssBorderStyle::Hidden
        );
        if hidden || !outline.width.is_finite() || outline.width <= 0.0 || border_box.is_empty() {
            return Ok(());
        }
        let grow = |distance: f64| {
            (
                border_box.x() as f64 - distance,
                border_box.y() as f64 - distance,
                f64::from(border_box.width()) + 2.0 * distance,
                f64::from(border_box.height()) + 2.0 * distance,
            )
        };
        let (x, y, width, height) = grow(outline.offset + outline.width);
        let mut contour = Self::rectangle(x, y, width, height);
        let (x, y, width, height) = grow(outline.offset);
        if width > 0.0 && height > 0.0 {
            contour.extend(Self::rectangle(x, y, width, height));
        }
        self.push(
            &contour,
            VectorPaint::Solid(outline.color),
            PathFillRule::EvenOdd,
        )
    }

    /// gtk_scale_render_mark_indicator: gtk_render_line through the content box center, across
    /// the scale axis, in the indicator color.
    fn indicator(
        &mut self,
        gadget: &ScaleGadget,
        margin_box: PixelRect,
        axis: BoxOrientation,
    ) -> Result<(), ScaleError> {
        let content = gadget.content(margin_box)?;
        let (x, y) = (content.x(), content.y());
        let (width, height) = (i64::from(content.width()), i64::from(content.height()));
        let line = match axis {
            BoxOrientation::Horizontal => Self::rectangle(
                (x + width / HALF_DIVISOR) as f64,
                y as f64 + HALF_PIXEL,
                INDICATOR_LINE_WIDTH,
                height as f64,
            ),
            BoxOrientation::Vertical => Self::rectangle(
                x as f64 + HALF_PIXEL,
                (y + height / HALF_DIVISOR) as f64,
                width as f64,
                INDICATOR_LINE_WIDTH,
            ),
        };
        if width == 0 || height == 0 {
            return Ok(());
        }
        let paint = VectorPaint::Solid(gadget.style.color);
        self.push(&line, paint, PathFillRule::NonZero)
    }

    fn glyphs(&mut self, fills: Vec<crate::vector_render::VectorFill>) {
        for fill in fills {
            let fill = VectorPaintFill::from(fill);
            self.fills.push(fill.with_clip(self.clip));
        }
    }

    /// gtk_render_layout of the value layout at its content box origin.
    fn value_text(
        &mut self,
        layout: ShapedTextLayout,
        content: PixelRect,
        color: crate::color::ProfiledColor,
    ) -> Result<(), ScaleError> {
        let origin = PathPoint::new(content.x() as f64, content.y() as f64)
            .map_err(|error| render_failure("value origin", error))?;
        let layout = layout
            .positioned(origin)
            .map_err(|error| render_failure("value layout", error))?;
        for line in layout.lines() {
            let fills = line
                .run()
                .vector_fills(self.flatten, color)
                .map_err(|error| render_failure("value glyphs", error))?;
            self.glyphs(fills);
        }
        Ok(())
    }

    /// gtk_render_layout of a mark label; attribute foregrounds override the label color.
    fn mark_text(
        &mut self,
        text: &ScaleMarkText,
        color: crate::color::ProfiledColor,
    ) -> Result<(), ScaleError> {
        for line in text.layout.lines() {
            for part in line.body.parts() {
                let color = part
                    .span
                    .and_then(|span| text.colors.get(span).copied().flatten())
                    .unwrap_or(color);
                let fills = part
                    .run
                    .vector_fills(self.flatten, color)
                    .map_err(|error| render_failure("mark glyphs", error))?;
                self.glyphs(fills);
            }
        }
        Ok(())
    }
}

fn finite(value: f64) -> Result<f64, ScaleError> {
    if value.is_finite() {
        Ok(value)
    } else {
        Err(ScaleError::ArithmeticOverflow)
    }
}

fn overflow(value: Option<i64>) -> Result<i64, ScaleError> {
    value.ok_or(ScaleError::ArithmeticOverflow)
}

fn default_format(value: f64, digits: i32) -> String {
    if value.is_nan() {
        return if value.is_sign_negative() {
            "-nan"
        } else {
            "nan"
        }
        .to_owned();
    }
    if value.is_infinite() {
        return if value.is_sign_negative() {
            "-inf"
        } else {
            "inf"
        }
        .to_owned();
    }
    let precision = usize::try_from(digits).unwrap_or(DEFAULT_FIXED_POINT_DIGITS);
    let mut text = format!("{value:.precision$}");
    // GTK formats into a small buffer and strips the sign from a rounded negative zero.
    if text.starts_with('-')
        && text.len() < NEGATIVE_ZERO_BUFFER_CAPACITY
        && text.parse::<f64>() == Ok(0.0)
    {
        text.remove(0);
    }
    text
}

fn sort_marks(marks: &mut [ScaleMark], inverted: bool) {
    marks.sort_by(|left, right| {
        let ordering = left.value.total_cmp(&right.value);
        if inverted {
            ordering.reverse()
        } else {
            ordering
        }
    });
}

fn checked_extent(value: u64) -> Result<u32, ScaleError> {
    u32::try_from(value)
        .ok()
        .filter(|value| *value <= MAX_METRIC_EXTENT)
        .ok_or(ScaleError::ArithmeticOverflow)
}

fn validate_size(size: ScaleSize) -> Result<(), ScaleError> {
    if size.width > MAX_METRIC_EXTENT || size.height > MAX_METRIC_EXTENT {
        Err(ScaleError::InvalidMetrics)
    } else {
        Ok(())
    }
}

fn slider_size(rect: PixelRect) -> ScaleSize {
    ScaleSize {
        width: rect.width(),
        height: rect.height(),
    }
}

fn main_size(size: ScaleSize, axis: BoxOrientation) -> u32 {
    match axis {
        BoxOrientation::Horizontal => size.width,
        BoxOrientation::Vertical => size.height,
    }
}

fn cross_size(size: ScaleSize, axis: BoxOrientation) -> u32 {
    match axis {
        BoxOrientation::Horizontal => size.height,
        BoxOrientation::Vertical => size.width,
    }
}

fn main_origin(rect: PixelRect, axis: BoxOrientation) -> i64 {
    match axis {
        BoxOrientation::Horizontal => rect.x(),
        BoxOrientation::Vertical => rect.y(),
    }
}

fn main_end(rect: PixelRect, axis: BoxOrientation) -> i64 {
    match axis {
        BoxOrientation::Horizontal => rect.right(),
        BoxOrientation::Vertical => rect.bottom(),
    }
}

/// Mark metrics in snapshot mark order with per-side main-axis sums and cross maxima.
struct ResolvedMetrics<'a> {
    ordered: Vec<&'a ScaleMarkMetrics>,
    before_main: u32,
    after_main: u32,
    before_cross: u32,
    after_cross: u32,
}

fn resolve_metrics<'a>(
    snapshot: &ScaleSnapshot,
    metrics: &'a ScaleLayoutMetrics,
) -> Result<ResolvedMetrics<'a>, ScaleError> {
    if metrics.marks.len() != snapshot.marks.len() {
        return Err(ScaleError::MetricsMismatch);
    }
    validate_size(metrics.slider)?;
    validate_size(metrics.value)?;
    if metrics.highlight_minimum_length > MAX_METRIC_EXTENT
        || metrics.mark_separation > MAX_METRIC_EXTENT
    {
        return Err(ScaleError::InvalidMetrics);
    }
    let mut resolved = ResolvedMetrics {
        ordered: Vec::with_capacity(snapshot.marks.len()),
        before_main: 0,
        after_main: 0,
        before_cross: 0,
        after_cross: 0,
    };
    let orientation = snapshot.range.orientation;
    for mark in &snapshot.marks {
        let mut found = metrics.marks.iter().filter(|metric| metric.id == mark.id);
        let metric = found.next().ok_or(ScaleError::MetricsMismatch)?;
        if found.next().is_some() {
            return Err(ScaleError::MetricsMismatch);
        }
        validate_size(metric.minimum)?;
        if metric.minimum.width < metric.indicator.width
            || metric.minimum.height < metric.indicator.height
        {
            return Err(ScaleError::InvalidMetrics);
        }
        let (sum, cross) = if mark.side == ScaleMarkSide::Before {
            (&mut resolved.before_main, &mut resolved.before_cross)
        } else {
            (&mut resolved.after_main, &mut resolved.after_cross)
        };
        *sum = checked_extent(u64::from(*sum) + u64::from(main_size(metric.minimum, orientation)))?;
        *cross = (*cross).max(cross_size(metric.minimum, orientation));
        resolved.ordered.push(metric);
    }
    // A marks container exists only for a side with marks; its CSS extents wrap the sum/max.
    for (side, insets) in [ScaleMarkSide::Before, ScaleMarkSide::After]
        .into_iter()
        .zip(metrics.marks_insets)
    {
        if !snapshot.marks.iter().any(|mark| mark.side == side) {
            continue;
        }
        let (sum, cross) = if side == ScaleMarkSide::Before {
            (&mut resolved.before_main, &mut resolved.before_cross)
        } else {
            (&mut resolved.after_main, &mut resolved.after_cross)
        };
        let (main_extra, cross_extra) = padding_axes(insets, orientation);
        *sum = checked_extent(u64::from(*sum) + main_extra)?;
        *cross = checked_extent(u64::from(*cross) + cross_extra)?;
    }
    Ok(resolved)
}

/// Main-axis and cross-axis sums of one set of insets.
fn padding_axes(insets: WidgetPaintPadding, axis: BoxOrientation) -> (u64, u64) {
    let horizontal = u64::from(insets.left) + u64::from(insets.right);
    let vertical = u64::from(insets.top) + u64::from(insets.bottom);
    match axis {
        BoxOrientation::Horizontal => (horizontal, vertical),
        BoxOrientation::Vertical => (vertical, horizontal),
    }
}

/// Shrink a margin box by insets; GTK keeps the origin shift and collapses a negative extent.
fn inset_rect(rect: PixelRect, insets: WidgetPaintPadding) -> Result<PixelRect, ScaleError> {
    let width = rect
        .width()
        .saturating_sub(insets.left.saturating_add(insets.right));
    let height = rect
        .height()
        .saturating_sub(insets.top.saturating_add(insets.bottom));
    Ok(PixelRect::new(
        overflow(rect.x().checked_add(i64::from(insets.left)))?,
        overflow(rect.y().checked_add(i64::from(insets.top)))?,
        width,
        height,
    )?)
}

#[derive(Default)]
struct Borders {
    left: u32,
    right: u32,
    top: u32,
    bottom: u32,
}

fn borders(
    snapshot: &ScaleSnapshot,
    value: ScaleSize,
    before: u32,
    after: u32,
) -> Result<Borders, ScaleError> {
    let mut borders = Borders::default();
    if snapshot.draw_value {
        match snapshot.value_position {
            ScalePosition::Left => borders.left = value.width,
            ScalePosition::Right => borders.right = value.width,
            ScalePosition::Top => borders.top = value.height,
            ScalePosition::Bottom => borders.bottom = value.height,
        }
    }
    let (leading, trailing) = if snapshot.range.orientation == BoxOrientation::Horizontal {
        (&mut borders.top, &mut borders.bottom)
    } else {
        (&mut borders.left, &mut borders.right)
    };
    *leading = checked_extent(u64::from(*leading) + u64::from(before))?;
    *trailing = checked_extent(u64::from(*trailing) + u64::from(after))?;
    Ok(borders)
}

/// The Scale subclass range border passed to RangeModel geometry queries.
fn range_border(
    snapshot: &ScaleSnapshot,
    metrics: &ScaleLayoutMetrics,
) -> Result<crate::range::RangeBorder, ScaleError> {
    let resolved = resolve_metrics(snapshot, metrics)?;
    let border = borders(
        snapshot,
        metrics.value,
        resolved.before_cross,
        resolved.after_cross,
    )?;
    // checked_extent bounds every border component by i32::MAX.
    Ok(crate::range::RangeBorder {
        left: border.left as i32,
        right: border.right as i32,
        top: border.top as i32,
        bottom: border.bottom as i32,
    })
}

fn contains(outer: PixelRect, inner: PixelRect) -> bool {
    inner.x() >= outer.x()
        && inner.y() >= outer.y()
        && inner.right() <= outer.right()
        && inner.bottom() <= outer.bottom()
}

fn validate_boxes(input: ScaleLayoutInput) -> Result<(), ScaleError> {
    if !contains(input.widget_bounds, input.range_margin)
        || !contains(input.range_margin, input.contents_margin)
        || !contains(input.contents_margin, input.trough_content)
    {
        return Err(ScaleError::InvalidBoxes);
    }
    validate_size(slider_size(input.widget_bounds))
}

fn slider_rect(
    snapshot: &ScaleSnapshot,
    input: ScaleLayoutInput,
    size: ScaleSize,
    value: f64,
) -> Result<PixelRect, ScaleError> {
    let orientation = snapshot.range.orientation;
    let trough = input.trough_content;
    let widget_origin = main_origin(input.widget_bounds, orientation);
    let local = overflow(main_origin(trough, orientation).checked_sub(widget_origin))?;
    let length = main_size(slider_size(trough), orientation);
    let requested_length = main_size(size, orientation);
    let slider_length = requested_length.min(length);
    let half = i64::from(requested_length / 2);
    let lower = overflow(local.checked_sub(half))?;
    let upper = overflow(
        local
            .checked_add(i64::from(length))
            .and_then(|end| end.checked_add(half)),
    )?;
    let numeric = snapshot.range.adjustment;
    let denominator = numeric.upper - numeric.lower - numeric.page_size;
    let mut position = lower;
    if denominator != 0.0 {
        let ratio = finite((value - numeric.lower) / denominator)?;
        let travel = (upper - lower - i64::from(slider_length)) as f64;
        let position_float = finite(lower as f64 + travel * ratio)?;
        if position_float < i64::MIN as f64 || position_float >= i64::MAX as f64 {
            return Err(ScaleError::ArithmeticOverflow);
        }
        position = position_float.trunc() as i64;
    }
    position = position.min(upper).max(lower);
    if snapshot.range.effective_inverted {
        let offset = position
            .checked_sub(lower)
            .and_then(|offset| offset.checked_add(i64::from(slider_length)));
        position = overflow(upper.checked_sub(overflow(offset)?))?;
    }
    position = overflow(position.checked_add(widget_origin))?;
    if orientation == BoxOrientation::Horizontal {
        let center = (i64::from(trough.height()) - i64::from(size.height)) / 2;
        let cross = overflow(trough.y().checked_add(center))?;
        Ok(PixelRect::new(position, cross, slider_length, size.height)?)
    } else {
        let center = (i64::from(trough.width()) - i64::from(size.width)) / 2;
        let cross = overflow(trough.x().checked_add(center))?;
        Ok(PixelRect::new(cross, position, size.width, slider_length)?)
    }
}

/// GTK's CLAMP: the upper bound wins when the bounds cross.
fn source_clamp(value: i64, lower: i64, upper: i64) -> i64 {
    if value > upper {
        upper
    } else if value < lower {
        lower
    } else {
        value
    }
}

fn value_rect(
    snapshot: &ScaleSnapshot,
    range: PixelRect,
    slider: PixelRect,
    size: ScaleSize,
) -> Result<PixelRect, ScaleError> {
    let center = |origin: i64, outer: u32, inner: u32| {
        overflow(origin.checked_add((i64::from(outer) - i64::from(inner)) / 2))
    };
    let centered_x = center(range.x(), range.width(), size.width)?;
    let centered_y = center(range.y(), range.height(), size.height)?;
    let maximum_x = overflow(range.right().checked_sub(i64::from(size.width)))?;
    let maximum_y = overflow(range.bottom().checked_sub(i64::from(size.height)))?;
    let slider_x = source_clamp(
        center(slider.x(), slider.width(), size.width)?,
        range.x(),
        maximum_x,
    );
    let slider_y = source_clamp(
        center(slider.y(), slider.height(), size.height)?,
        range.y(),
        maximum_y,
    );
    let (x, y) = if snapshot.range.orientation == BoxOrientation::Horizontal {
        match snapshot.value_position {
            ScalePosition::Left => (range.x(), centered_y),
            ScalePosition::Right => (maximum_x, centered_y),
            ScalePosition::Top => (slider_x, range.y()),
            ScalePosition::Bottom => (slider_x, maximum_y),
        }
    } else {
        match snapshot.value_position {
            ScalePosition::Left => (range.x(), slider_y),
            ScalePosition::Right => (maximum_x, slider_y),
            ScalePosition::Top => (centered_x, range.y()),
            ScalePosition::Bottom => (centered_x, maximum_y),
        }
    };
    Ok(PixelRect::new(x, y, size.width, size.height)?)
}

fn highlight_rect(
    snapshot: &ScaleSnapshot,
    trough: PixelRect,
    slider: PixelRect,
    minimum: u32,
) -> Result<PixelRect, ScaleError> {
    let orientation = snapshot.range.orientation;
    let half = i64::from(main_size(slider_size(slider), orientation) / 2);
    let center = overflow(main_origin(slider, orientation).checked_add(half))?;
    let origin = main_origin(trough, orientation);
    let end = main_end(trough, orientation);
    let inverted = snapshot.range.effective_inverted;
    let raw = overflow(if inverted {
        end.checked_sub(center)
    } else {
        center.checked_sub(origin)
    })?;
    let length =
        u32::try_from(raw.max(i64::from(minimum))).map_err(|_| ScaleError::ArithmeticOverflow)?;
    let start = if inverted {
        overflow(end.checked_sub(i64::from(length)))?
    } else {
        origin
    };
    Ok(if orientation == BoxOrientation::Horizontal {
        PixelRect::new(start, trough.y(), length, trough.height())?
    } else {
        PixelRect::new(trough.x(), start, trough.width(), length)?
    })
}

fn mark_band(
    axis: BoxOrientation,
    contents: PixelRect,
    before: bool,
    cross: u32,
) -> Result<PixelRect, ScaleError> {
    Ok(if axis == BoxOrientation::Horizontal {
        let y = if before {
            overflow(contents.y().checked_sub(i64::from(cross)))?
        } else {
            contents.bottom()
        };
        PixelRect::new(contents.x(), y, contents.width(), cross)?
    } else {
        let x = if before {
            overflow(contents.x().checked_sub(i64::from(cross)))?
        } else {
            contents.right()
        };
        PixelRect::new(x, contents.y(), cross, contents.height())?
    })
}

fn indicator_rect(
    axis: BoxOrientation,
    bounds: PixelRect,
    stop: i64,
    before: bool,
    size: ScaleSize,
) -> Result<PixelRect, ScaleError> {
    let (x, y) = if axis == BoxOrientation::Horizontal {
        let y = if before {
            overflow(bounds.bottom().checked_sub(i64::from(size.height)))?
        } else {
            bounds.y()
        };
        (overflow(stop.checked_sub(i64::from(size.width / 2)))?, y)
    } else {
        let x = if before {
            overflow(bounds.right().checked_sub(i64::from(size.width)))?
        } else {
            bounds.x()
        };
        (x, overflow(stop.checked_sub(i64::from(size.height / 2)))?)
    };
    Ok(PixelRect::new(x, y, size.width, size.height)?)
}

fn mark_label_rect(
    axis: BoxOrientation,
    bounds: PixelRect,
    indicator: PixelRect,
    before: bool,
) -> Result<PixelRect, ScaleError> {
    Ok(if axis == BoxOrientation::Horizontal {
        let y = if before {
            bounds.y()
        } else {
            indicator.bottom()
        };
        let height = bounds.height().saturating_sub(indicator.height());
        PixelRect::new(bounds.x(), y, bounds.width(), height)?
    } else {
        let x = if before {
            bounds.x()
        } else {
            indicator.right()
        };
        let width = bounds.width().saturating_sub(indicator.width());
        PixelRect::new(x, bounds.y(), width, bounds.height())?
    })
}
