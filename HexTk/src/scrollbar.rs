//! Module: hex_toolkit.scrollbar
//! Purpose: Own concrete scrollbar numeric policy, thumb geometry and local input.
//! Created: 2026-10-06
//! Architecture: WidgetState supplies eligibility and RangeModel numeric sources. The widget
//! measures, draws and hit-tests its own CSS gadget tree (native input is RangeInput); caller
//! rectangles still drive the weak local input adapter whose drags hold Range drag leases.
//! Provenance: GTK 3.24.52 gtkscrollbar.c and gtkrange.c, GTK team, Peter Mattis, Spencer
//! Kimball, Josh MacDonald and Red Hat, LGPL-2.0-or-later; independently translated Rust.

use crate::adjustment::{Adjustment, AdjustmentError};
use crate::box_layout::{BoxMeasurement, BoxOrientation};
use crate::css::CssComputedStyle;
use crate::geometry::{GeometryError, PixelRect};
use crate::layout::{MAX_PIXEL_COUNT, RequestedSize};
use crate::range::{
    RangeAction, RangeBorder, RangeChange, RangeDragLease, RangeError, RangeModel, RangeSnapshot,
    RangeTextDirection,
};
use crate::range_input::RangeLocation;
use crate::css_paint::{CssBoxPainter, CssGadget, StylePaintError};
use crate::signal::{HandlerId, Signal};
use crate::widget::{WidgetError, WidgetState};
use crate::widget_layout::WidgetAxisSize;
use crate::widget_object::WidgetObject;
use crate::widget_path::WidgetPathState;
use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::{Rc, Weak};

/// Source maximum number of optional A/B/C/D stepper regions.
pub const SCROLLBAR_STEPPER_COUNT: usize = 4;
const WARP_AVERAGE_DIVISOR: f64 = 2.0;
const CENTER_DIVISOR: i64 = 2;
/// GtkBuiltinIcon's stepper size when the button node sets no CSS min-width or min-height.
const STEPPER_DEFAULT_SIZE: u32 = 12;
// CSS node names and classes of GTK's range gadget tree (gtkrange.c).
const CONTENTS_NODE: &str = "contents";
const TROUGH_NODE: &str = "trough";
const SLIDER_NODE: &str = "slider";
const FILL_NODE: &str = "fill";
const STEPPER_NODE: &str = "button";
const BACKWARD_STEPPER_CLASS: &str = "up";
const FORWARD_STEPPER_CLASS: &str = "down";
const FILL_TOP_CLASS: &str = "top";
const FILL_BOTTOM_CLASS: &str = "bottom";

/// GtkBuiltinIcon arrow angles of the steppers, in radians from up.
const STEPPER_ARROW_UP: f64 = 0.0;
const STEPPER_ARROW_RIGHT: f64 = std::f64::consts::FRAC_PI_2;
const STEPPER_ARROW_DOWN: f64 = std::f64::consts::PI;
const STEPPER_ARROW_LEFT: f64 = 3.0 * std::f64::consts::FRAC_PI_2;

/// Shared normalized command vocabulary, without native keycode interpretation.
pub type ScrollbarInputKey = ScaleInputKey;

/// Explicit caller choice between one trough page and source-centered warp/drag.
pub type ScrollbarTroughAction = ScaleTroughAction;

/// Source stepper slots in allocation/hit priority order A, B, C, D.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScrollbarStepper {
    BackwardLeading,
    ForwardLeading,
    BackwardTrailing,
    ForwardTrailing,
}

impl ScrollbarStepper {
    fn index(self) -> usize {
        self as usize
    }

    fn backward(self) -> bool {
        matches!(self, Self::BackwardLeading | Self::BackwardTrailing)
    }
}

const STEPPERS: [ScrollbarStepper; SCROLLBAR_STEPPER_COUNT] = [
    ScrollbarStepper::BackwardLeading,
    ScrollbarStepper::ForwardLeading,
    ScrollbarStepper::BackwardTrailing,
    ScrollbarStepper::ForwardTrailing,
];

/// Source style flags. Defaults retain A/D and omit B/C; callers may resolve a
/// theme differently. Deprecated min-slider-length is not consumed by GTK3.24.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScrollbarSteppers {
    pub backward_leading: bool,
    pub forward_leading: bool,
    pub backward_trailing: bool,
    pub forward_trailing: bool,
}

impl Default for ScrollbarSteppers {
    fn default() -> Self {
        Self {
            backward_leading: true,
            forward_leading: false,
            backward_trailing: false,
            forward_trailing: true,
        }
    }
}

impl ScrollbarSteppers {
    /// Whether the source slot requires a supplied styled rectangle.
    pub fn contains(self, stepper: ScrollbarStepper) -> bool {
        match stepper {
            ScrollbarStepper::BackwardLeading => self.backward_leading,
            ScrollbarStepper::ForwardLeading => self.forward_leading,
            ScrollbarStepper::BackwardTrailing => self.backward_trailing,
            ScrollbarStepper::ForwardTrailing => self.forward_trailing,
        }
    }
}

/// Endpoint policy, independent of base sensitivity: Auto follows the numeric
/// endpoint; On/Off unconditionally enable/disable that stepper direction.
pub use crate::range::RangeSensitivity as ScrollbarSensitivity;

/// Layout input: shared numeric/direction readout plus scrollbar style policy.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollbarSnapshot {
    pub range: RangeSnapshot,
    /// Use the minimum slider length instead of proportional page size.
    pub fixed_slider_length: bool,
    pub steppers: ScrollbarSteppers,
    pub lower_sensitivity: ScrollbarSensitivity,
    pub upper_sensitivity: ScrollbarSensitivity,
}

/// Styled gadget boxes in one caller coordinate system: contents holds trough and steppers;
/// optional slots must match the stepper flags, and stepper boxes are hit regions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScrollbarLayoutInput {
    pub widget: PixelRect,
    pub contents_margin: PixelRect,
    pub trough: PixelRect,
    pub steppers: [Option<PixelRect>; SCROLLBAR_STEPPER_COUNT],
}

/// Styled minimum slider requests; GTK's scrollbar ignores natural slider requests.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScrollbarLayoutMetrics {
    pub slider: BoxMeasurement,
}

/// Slot geometry and endpoint-enabled state, before ancestor eligibility.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScrollbarStepperGeometry {
    pub stepper: ScrollbarStepper,
    pub bounds: PixelRect,
    pub sensitive: bool,
}

/// Paint/input geometry in caller coordinates. Oversized requests may extend the thumb past
/// the trough; callers must clip.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScrollbarGeometry {
    pub orientation: BoxOrientation,
    pub widget: PixelRect,
    pub trough: PixelRect,
    pub thumb: PixelRect,
    pub fill_level: Option<PixelRect>,
    pub steppers: [Option<ScrollbarStepperGeometry>; SCROLLBAR_STEPPER_COUNT],
}

impl ScrollbarSnapshot {
    /// Compute proportional/minimum/fixed thumb length and integer position; local origins
    /// reproduce C truncation.
    pub fn geometry(
        self,
        input: ScrollbarLayoutInput,
        metrics: ScrollbarLayoutMetrics,
    ) -> Result<ScrollbarGeometry, ScrollbarError> {
        validate_boxes(self, input)?;
        let numeric = self.range.adjustment;
        let total = finite(numeric.upper - numeric.lower)?;
        let usable = finite(total - numeric.page_size)?;
        let horizontal = self.range.orientation == BoxOrientation::Horizontal;
        let (length, cross, minimum, slider_cross, start, cross_start) = if horizontal {
            (
                input.trough.width(),
                input.trough.height(),
                metrics.slider.horizontal.minimum(),
                metrics.slider.vertical.minimum(),
                local(input.trough.x(), input.widget.x())?,
                local(input.trough.y(), input.widget.y())?,
            )
        } else {
            (
                input.trough.height(),
                input.trough.width(),
                metrics.slider.vertical.minimum(),
                metrics.slider.horizontal.minimum(),
                local(input.trough.y(), input.widget.y())?,
                local(input.trough.x(), input.widget.x())?,
            )
        };
        let proportional = if total == 0.0 {
            f64::from(minimum)
        } else {
            finite(f64::from(length) * finite(numeric.page_size / total)?)?
        };
        let proportional = bounded_integer(proportional, 0, i64::from(i32::MAX))? as u32;
        let thumb_length = if self.fixed_slider_length {
            minimum
        } else {
            proportional.max(minimum)
        }
        .min(length);
        let distance = if usable == 0.0 {
            0.0
        } else {
            let fraction = finite(finite(numeric.value - numeric.lower)? / usable)?;
            finite(f64::from(length - thumb_length) * fraction)?
        };
        let end = add(start, i64::from(length))?;
        // GTK truncates the complete local integer-origin-plus-double expression,
        // then clamps to trough start/end, then mirrors the full thumb rectangle.
        let truncated = finite(start as f64 + distance)?;
        let mut position =
            bounded_integer(truncated, i64::from(i32::MIN), i64::from(i32::MAX))?.clamp(start, end);
        if self.range.effective_inverted {
            position = end
                .checked_sub(position - start)
                .and_then(|value| value.checked_sub(i64::from(thumb_length)))
                .ok_or(ScrollbarError::ArithmeticOverflow)?;
        }
        // C divides two integers before floor: a negative odd cross difference
        // truncates toward zero. Preserve this instead of floating floor division.
        let centered = (i64::from(cross) - i64::from(slider_cross)) / CENTER_DIVISOR;
        let cross_position = add(cross_start, centered)?;
        let thumb = if horizontal {
            PixelRect::new(
                add(input.widget.x(), position)?,
                add(input.widget.y(), cross_position)?,
                thumb_length,
                slider_cross,
            )?
        } else {
            PixelRect::new(
                add(input.widget.x(), cross_position)?,
                add(input.widget.y(), position)?,
                slider_cross,
                thumb_length,
            )?
        };
        let lower = self
            .lower_sensitivity
            .resolve(numeric.value > numeric.lower);
        let upper = self
            .upper_sensitivity
            .resolve(numeric.value < finite(numeric.upper - numeric.page_size)?);
        let mut steppers = [None; SCROLLBAR_STEPPER_COUNT];
        for stepper in STEPPERS {
            if let Some(bounds) = input.steppers[stepper.index()] {
                // GTK quirk: update_stepper_state uses explicit inversion,
                // range_get_scroll_for_grab resolved; kept for flippable ranges.
                let toward_lower = stepper.backward() != self.range.inverted;
                steppers[stepper.index()] = Some(ScrollbarStepperGeometry {
                    stepper,
                    bounds,
                    sensitive: if toward_lower { lower } else { upper },
                });
            }
        }
        Ok(ScrollbarGeometry {
            orientation: self.range.orientation,
            widget: input.widget,
            trough: input.trough,
            thumb,
            fill_level: self.range.fill_geometry(input.trough)?,
            steppers,
        })
    }
}

/// Reason delivered by the changed signal; no native property notify is implied.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScrollbarChangeKind {
    /// Adjustment parameter emission, including unchanged configure.
    Parameters,
    Value,
    /// The Adjustment was replaced.
    Source,
    /// Orientation, inversion, flippability or resolved direction changed.
    RangePolicy,
    StylePolicy,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScrollbarError {
    Widget(WidgetError),
    /// Orientation CSS classes could not be applied.
    Style,
    Adjustment(AdjustmentError),
    Range(RangeError),
    Geometry(GeometryError),
    ArithmeticOverflow,
    /// Resolved boxes exceed bounds or optional stepper flags do not match.
    InvalidBoxes,
    InvalidMetrics,
    /// The weak scrollbar owner was dropped.
    TargetDropped,
    /// No input frame is installed.
    MissingFrame,
    /// A primary press attempted to replace a current drag.
    CaptureAlreadyActive,
    /// The scrollbar or an ancestor was reparented (even back) or destroyed since the frame was
    /// installed; the frame and any drag were dropped and fresh geometry must be installed.
    StaleFrame(crate::widget_object::WidgetAncestryError),
}

impl fmt::Display for ScrollbarError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "scrollbar error: {self:?}")
    }
}

impl std::error::Error for ScrollbarError {}

impl From<WidgetError> for ScrollbarError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<AdjustmentError> for ScrollbarError {
    fn from(error: AdjustmentError) -> Self {
        Self::Adjustment(error)
    }
}

impl From<RangeError> for ScrollbarError {
    fn from(error: RangeError) -> Self {
        Self::Range(error)
    }
}

impl From<GeometryError> for ScrollbarError {
    fn from(error: GeometryError) -> Self {
        Self::Geometry(error)
    }
}

struct Inner {
    orientation_style: crate::range::RangeOrientationStyle,
    layout_metrics: Cell<Option<BoxMeasurement>>,
    widget: WidgetState,
    range: RangeModel,
    steppers: Cell<ScrollbarSteppers>,
    changed: Signal<ScrollbarChangeKind>,
    value_changed: Signal<f64>,
    input: RefCell<Option<crate::range_input::RangeInput>>,
}

/// Shared scrollbar identity/source/policy. Raw Adjustment bypasses eligibility; use
/// WeakScrollbar in self-callbacks. No native class/device is opened.
#[derive(Clone)]
pub struct Scrollbar {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakScrollbar {
    inner: Weak<Inner>,
}

impl WeakScrollbar {
    pub fn upgrade(&self) -> Option<Scrollbar> {
        self.inner.upgrade().map(|inner| Scrollbar { inner })
    }
}

impl WidgetObject for Scrollbar {
    fn value_interfaces(&self) -> crate::widget_object::WidgetValueInterfaces {
        crate::widget_object::WidgetValueInterfaces {
            slider: Some(self.adjustment()),
            ..Default::default()
        }
    }

    fn widget_state(&self) -> WidgetState {
        self.widget()
    }
}

impl Scrollbar {
    /// Create hidden/sensitive state with source uninverted/nonflippable direction,
    /// variable thumb length, A/D steppers and automatic endpoint sensitivity.
    pub fn new(
        orientation: BoxOrientation,
        adjustment: Option<Adjustment>,
    ) -> Result<Self, ScrollbarError> {
        Self::construct(orientation, adjustment, "GtkScrollbar")
    }

    pub fn horizontal(adjustment: Option<Adjustment>) -> Result<Self, ScrollbarError> {
        Self::construct(BoxOrientation::Horizontal, adjustment, "GtkHScrollbar")
    }

    pub fn vertical(adjustment: Option<Adjustment>) -> Result<Self, ScrollbarError> {
        Self::construct(BoxOrientation::Vertical, adjustment, "GtkVScrollbar")
    }

    fn construct(
        orientation: BoxOrientation,
        adjustment: Option<Adjustment>,
        nominal: &'static str,
    ) -> Result<Self, ScrollbarError> {
        let adjustment = match adjustment {
            Some(source) => source,
            None => zero_adjustment()?,
        };
        let scrollbar = Self {
            inner: Rc::new_cyclic(|weak| Inner {
                orientation_style: crate::range::RangeOrientationStyle::new(),
                layout_metrics: Cell::new(None),
                widget: WidgetState::with_builtin_class(
                    Rc::new(ScrollbarWidgetClass(weak.clone())),
                    nominal,
                    "scrollbar",
                ),
                range: RangeModel::new(adjustment, orientation),
                steppers: Cell::new(ScrollbarSteppers::default()),
                changed: Signal::new(),
                value_changed: Signal::new(),
                input: RefCell::new(None),
            }),
        };
        let input = crate::range_input::RangeInput::new(
            &scrollbar.widget(),
            Box::new(ScrollbarInputTarget(scrollbar.downgrade())),
        )
        .map_err(|_| ScrollbarError::InvalidMetrics)?;
        scrollbar.inner.input.replace(Some(input));
        scrollbar
            .inner
            .range
            .bind_geometry_owner(&scrollbar.widget())?;
        scrollbar.synchronize_orientation_style()?;
        let weak = scrollbar.downgrade();
        scrollbar.inner.range.connect_changed(move |change| {
            let kind = match change {
                RangeChange::AdjustmentChanged(_) => ScrollbarChangeKind::Parameters,
                RangeChange::AdjustmentReplaced(_) => ScrollbarChangeKind::Source,
                RangeChange::PolicyChanged(_) => ScrollbarChangeKind::RangePolicy,
            };
            if let Some(scrollbar) = weak.upgrade() {
                // A failed CSS class update keeps the previous orientation classes.
                let _ = scrollbar.synchronize_orientation_style();
                scrollbar.emit_changed(kind);
            }
        });
        let weak = scrollbar.downgrade();
        scrollbar.inner.range.connect_value_changed(move |range| {
            if let Some(scrollbar) = weak.upgrade() {
                scrollbar.emit_changed(ScrollbarChangeKind::Value);
                scrollbar.inner.value_changed.emit(&range.adjustment.value);
            }
        });
        Ok(scrollbar)
    }

    pub fn widget(&self) -> WidgetState {
        self.inner.widget.clone()
    }

    fn input(&self) -> Option<crate::range_input::RangeInput> {
        self.inner.input.borrow().clone()
    }

    /// GtkRange pointer state: mouse and grab locations, zoom, slider and trough states.
    pub fn input_state(&self) -> Option<crate::range_input::RangeInputSnapshot> {
        self.input().map(|input| input.snapshot())
    }

    /// Widget-local CSS gadget boxes with the slider at a value: the contents box holds steppers
    /// A, B, the expanding trough, then C, D along the axis at their minimum sizes.
    pub(crate) fn input_layout(
        &self,
        value: f64,
    ) -> Result<crate::range_input::RangeInputLayout, ScrollbarError> {
        let boxes = self.gadget_boxes(value)?;
        let styles = &boxes.styles;
        let border = |style: &CssComputedStyle, margin_box: PixelRect| {
            style
                .margin
                .inner_box(margin_box)
                .map_err(ScrollbarError::Geometry)
        };
        let mut steppers = [None; crate::range_input::RANGE_STEPPER_SLOTS];
        let mut present = styles.steppers.iter();
        for stepper in STEPPERS {
            if let Some(rect) = boxes.steppers[stepper.index()] {
                let style = present.next().ok_or(ScrollbarError::InvalidBoxes)?;
                let sensitive = boxes.geometry.steppers[stepper.index()]
                    .is_none_or(|stepper| stepper.sensitive);
                steppers[stepper.index()] = Some(crate::range_input::RangeInputStepper {
                    bounds: border(style, rect)?,
                    backward: stepper.backward(),
                    sensitive,
                });
            }
        }
        Ok(crate::range_input::RangeInputLayout {
            bounds: boxes.local,
            trough: border(&styles.trough, boxes.trough)?,
            trough_content: boxes.trough_content,
            slider: Some(boxes.geometry.thumb),
            slider_border: Some(border(&styles.slider, boxes.geometry.thumb)?),
            steppers,
        })
    }

    /// The widget-local margin boxes of the contents, trough, steppers and (in the geometry)
    /// slider and fill level, with the styles they were measured with.
    fn gadget_boxes(&self, value: f64) -> Result<Box<ScrollbarBoxes>, ScrollbarError> {
        let allocation = self.widget().allocation();
        let local = PixelRect::new(
            0,
            0,
            u32::try_from(allocation.width).unwrap_or(0),
            u32::try_from(allocation.height).unwrap_or(0),
        )?;
        let styles = ScrollbarStyles::resolve(self)?;
        let mut snapshot = self.snapshot();
        snapshot.range.adjustment.value = finite(value)?;
        let orientation = snapshot.range.orientation;
        let content = |style: &CssComputedStyle, margin_box: PixelRect| {
            crate::css_paint::css_gadget_insets(style.clone())
                .map_err(|_| ScrollbarError::Style)?
                .inner_box(margin_box)
                .map_err(ScrollbarError::Geometry)
        };
        let extent = |axis| {
            let size = styles.contents_extent(orientation, axis)?;
            RequestedSize::new(size, size).map_err(|_| ScrollbarError::ArithmeticOverflow)
        };
        let measured = BoxMeasurement {
            horizontal: extent(BoxOrientation::Horizontal)?,
            vertical: extent(BoxOrientation::Vertical)?,
        };
        let contents = self
            .inner
            .range
            .allocate_contents(
                content(&styles.root, local)?,
                measured,
                RangeBorder::default(),
            )?
            .contents;
        let inner = content(&styles.contents, contents)?;
        let along = |start: i64, length: i64| -> Result<PixelRect, ScrollbarError> {
            let length =
                u32::try_from(length.max(0)).map_err(|_| ScrollbarError::ArithmeticOverflow)?;
            Ok(match orientation {
                BoxOrientation::Horizontal => {
                    PixelRect::new(start, inner.y(), length, inner.height())?
                }
                BoxOrientation::Vertical => {
                    PixelRect::new(inner.x(), start, inner.width(), length)?
                }
            })
        };
        let mut sizes = [None; SCROLLBAR_STEPPER_COUNT];
        let present = STEPPERS
            .into_iter()
            .filter(|stepper| snapshot.steppers.contains(*stepper));
        for (stepper, style) in present.zip(&styles.steppers) {
            let size = gadget_extent(style, orientation, stepper_content(style, orientation))?;
            sizes[stepper.index()] = Some(i64::from(size));
        }
        let mut start = main_start(inner, orientation);
        let mut end = add(start, i64::from(main_length(inner, orientation)))?;
        let mut steppers = [None; SCROLLBAR_STEPPER_COUNT];
        for stepper in [
            ScrollbarStepper::BackwardLeading,
            ScrollbarStepper::ForwardLeading,
        ] {
            if let Some(size) = sizes[stepper.index()] {
                steppers[stepper.index()] = Some(along(start, size)?);
                start = add(start, size)?;
            }
        }
        // Trailing steppers end the box in C, D order.
        for stepper in [
            ScrollbarStepper::ForwardTrailing,
            ScrollbarStepper::BackwardTrailing,
        ] {
            if let Some(size) = sizes[stepper.index()] {
                end = sub(end, size)?;
                steppers[stepper.index()] = Some(along(end, size)?);
            }
        }
        let trough = along(start, sub(end, start)?)?;
        let trough_content = content(&styles.trough, trough)?;
        let slider_extent = |axis| {
            let size = gadget_extent(&styles.slider, axis, 0)?;
            RequestedSize::new(size, size).map_err(|_| ScrollbarError::ArithmeticOverflow)
        };
        let metrics = ScrollbarLayoutMetrics {
            slider: BoxMeasurement {
                horizontal: slider_extent(BoxOrientation::Horizontal)?,
                vertical: slider_extent(BoxOrientation::Vertical)?,
            },
        };
        let input = ScrollbarLayoutInput {
            widget: local,
            contents_margin: contents,
            trough: trough_content,
            steppers,
        };
        let geometry = snapshot.geometry(input, metrics)?;
        Ok(Box::new(ScrollbarBoxes {
            local,
            contents,
            trough,
            trough_content,
            steppers,
            geometry,
            styles,
        }))
    }

    /// gtk_scrollbar_draw/gtk_range_render: node, contents, trough, fill, focus ring, slider,
    /// then steppers A-D with builtin arrows, each gadget in its own state.
    fn draw(&self, draw: &crate::widget::WidgetDraw) -> Result<(), ScrollbarDrawError> {
        let allocation = draw.widget.allocation();
        if allocation.width <= 0 || allocation.height <= 0 {
            return Ok(());
        }
        // Only the rectangles stay: styles are large and nested draws run on small stacks.
        let (local, contents, trough, geometry, steppers) = {
            let boxes = self.gadget_boxes(self.inner.range.get_value())?;
            (
                boxes.local,
                boxes.contents,
                boxes.trough,
                boxes.geometry,
                boxes.steppers,
            )
        };
        let widget = self.widget();
        let input = self.input();
        let flags = |location| {
            let state = match &input {
                Some(input) => input.gadget_state(location),
                None => widget.get_state_flags(),
            };
            WidgetPathState::from_bits(state.bits()).map_err(|_| ScrollbarError::Style)
        };
        let contents_node = (CONTENTS_NODE, &[][..], flags(RangeLocation::None)?);
        let trough_flags = flags(RangeLocation::Trough)?;
        let trough_node = (TROUGH_NODE, &[][..], trough_flags);
        let mut pass = Box::new(ScrollbarDrawPass {
            context: widget
                .get_style_context()
                .map_err(|_| ScrollbarError::Style)?,
            painter: CssBoxPainter::new(
                draw.context.clip,
                crate::vector_path::FlattenOptions::default(),
            )?,
            draw,
            origin: (i64::from(allocation.x), i64::from(allocation.y)),
        });
        pass.node(&[], local, ScrollbarNodeInk::Box)?;
        pass.node(&[contents_node], contents, ScrollbarNodeInk::Box)?;
        let focus = widget.has_visible_focus().map_err(ScrollbarError::Widget)?;
        pass.node(&[contents_node, trough_node], trough, ScrollbarNodeInk::Box)?;
        let snapshot = self.snapshot();
        if let Some(fill) = geometry.fill_level {
            let class = if snapshot.range.effective_inverted {
                FILL_BOTTOM_CLASS
            } else {
                FILL_TOP_CLASS
            };
            let node = (FILL_NODE, &[class][..], trough_flags);
            pass.node(
                &[contents_node, trough_node, node],
                fill,
                ScrollbarNodeInk::Box,
            )?;
        }
        if focus {
            pass.node(
                &[contents_node, trough_node],
                trough,
                ScrollbarNodeInk::Focus,
            )?;
        }
        let slider = (SLIDER_NODE, &[][..], flags(RangeLocation::Slider)?);
        let thumb = geometry.thumb;
        pass.node(
            &[contents_node, trough_node, slider],
            thumb,
            ScrollbarNodeInk::Box,
        )?;
        let horizontal = snapshot.range.orientation == BoxOrientation::Horizontal;
        for stepper in STEPPERS {
            let Some(rect) = steppers[stepper.index()] else {
                continue;
            };
            let class = if stepper.backward() {
                BACKWARD_STEPPER_CLASS
            } else {
                FORWARD_STEPPER_CLASS
            };
            let state = flags(RangeLocation::Stepper(stepper.index()))?;
            let angle = match (horizontal, stepper.backward()) {
                (true, true) => STEPPER_ARROW_LEFT,
                (true, false) => STEPPER_ARROW_RIGHT,
                (false, true) => STEPPER_ARROW_UP,
                (false, false) => STEPPER_ARROW_DOWN,
            };
            let node = (STEPPER_NODE, &[class][..], state);
            pass.node(&[contents_node, node], rect, ScrollbarNodeInk::Arrow(angle))?;
        }
        pass.painter.finish(&draw.context)?;
        Ok(())
    }

    fn synchronize_orientation_style(&self) -> Result<(), ScrollbarError> {
        let orientation = self.inner.range.snapshot().orientation;
        self.inner
            .orientation_style
            .synchronize(&self.widget(), &self.inner.range, orientation)
            .map_err(|_| ScrollbarError::Style)
    }

    pub fn range(&self) -> RangeModel {
        self.inner.range.clone()
    }

    pub fn adjustment(&self) -> Adjustment {
        self.inner.range.adjustment()
    }

    pub fn downgrade(&self) -> WeakScrollbar {
        WeakScrollbar {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn snapshot(&self) -> ScrollbarSnapshot {
        let range = self.inner.range.snapshot();
        ScrollbarSnapshot {
            range,
            fixed_slider_length: range.slider_size_fixed,
            steppers: self.inner.steppers.get(),
            lower_sensitivity: range.lower_sensitivity,
            upper_sensitivity: range.upper_sensitivity,
        }
    }

    /// Emit the change and queue a redraw or, when the adjustment itself or the range policy
    /// was replaced, a resize. The slider is placed while drawing, so a new value or range
    /// leaves the size request alone, as in GTK. Queueing on a destroyed widget is a harmless
    /// no-op.
    fn emit_changed(&self, kind: ScrollbarChangeKind) {
        self.inner.changed.emit(&kind);
        let _ = if matches!(
            kind,
            ScrollbarChangeKind::Value | ScrollbarChangeKind::Parameters
        ) {
            self.inner.widget.queue_draw()
        } else {
            self.inner.widget.queue_resize()
        };
    }

    /// Store explicit theme-resolved minimum-only thumb sizing.
    pub fn set_fixed_slider_length(&self, fixed: bool) {
        self.inner.range.set_slider_size_fixed(fixed);
    }

    /// Store A/B/C/D visibility; geometry requires exactly these optional rectangles.
    pub fn set_steppers(&self, steppers: ScrollbarSteppers) {
        if self.inner.steppers.replace(steppers) != steppers {
            self.emit_changed(ScrollbarChangeKind::StylePolicy);
        }
    }

    /// Store independent numeric-endpoint sensitivity policies.
    pub fn set_sensitivity(&self, lower: ScrollbarSensitivity, upper: ScrollbarSensitivity) {
        self.inner.range.set_lower_stepper_sensitivity(lower);
        self.inner.range.set_upper_stepper_sensitivity(upper);
    }

    /// Attach a source; None creates zero state. Same-source attachment remains explicit.
    pub fn set_adjustment(&self, adjustment: Option<Adjustment>) -> Result<(), ScrollbarError> {
        let adjustment = match adjustment {
            Some(source) => source,
            None => zero_adjustment()?,
        };
        self.inner.range.set_adjustment(adjustment);
        Ok(())
    }

    pub fn set_orientation(&self, orientation: BoxOrientation) {
        self.inner.range.set_orientation(orientation);
    }

    pub fn set_inverted(&self, inverted: bool) {
        self.inner.range.set_inverted(inverted);
    }

    /// Opt into horizontal RTL flipping; source Scrollbar defaults false.
    pub fn set_flippable(&self, flippable: bool) {
        self.inner.range.set_flippable(flippable);
    }

    /// Supply resolved direction; no inherited native direction is queried.
    pub fn set_text_direction(&self, direction: RangeTextDirection) {
        self.inner.range.set_text_direction(direction);
    }

    /// Programmatic clamped raw write; base eligibility is intentionally not required.
    pub fn set_value(&self, value: f64) -> Result<(), ScrollbarError> {
        self.inner.range.set_value(value)?;
        Ok(())
    }

    /// User write requiring an interactive widget.
    pub fn user_set_value(&self, value: f64) -> Result<(), ScrollbarError> {
        self.inner.widget.ensure_interactive()?;
        self.set_value(value)
    }

    /// Value input through the change-value signal chain.
    pub fn input_value(&self, value: f64) -> Result<(), ScrollbarError> {
        self.inner.range.change_value(RangeAction::Jump, value)?;
        Ok(())
    }

    pub fn user_input_value(&self, value: f64) -> Result<(), ScrollbarError> {
        self.widget().ensure_interactive()?;
        self.input_value(value)
    }

    /// User numeric action; signed increments/inversion come from Range.
    pub fn user_apply(&self, action: RangeAction) -> Result<(), ScrollbarError> {
        self.inner.widget.ensure_interactive()?;
        self.inner.range.apply(action)?;
        Ok(())
    }

    pub fn connect_changed(&self, callback: impl Fn(&ScrollbarChangeKind) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, id: HandlerId) -> bool {
        self.inner.changed.disconnect(id)
    }

    /// Observe the new value after each value emission.
    pub fn connect_value_changed(&self, callback: impl Fn(&f64) + 'static) -> HandlerId {
        self.inner.value_changed.connect(callback)
    }

    pub fn connect_value_changed_after(&self, callback: impl Fn(&f64) + 'static) -> HandlerId {
        self.inner.value_changed.connect_after(callback)
    }

    pub fn disconnect_value_changed(&self, id: HandlerId) -> bool {
        self.inner.value_changed.disconnect(id)
    }

    /// Store contents used by widget size requests after checking both axes measure.
    pub fn set_layout_metrics(&self, contents: BoxMeasurement) -> Result<(), ScrollbarError> {
        self.measure_axis(contents, BoxOrientation::Horizontal)?;
        self.measure_axis(contents, BoxOrientation::Vertical)?;
        self.inner.layout_metrics.set(Some(contents));
        self.widget().queue_resize()?;
        Ok(())
    }

    pub fn measure_axis(
        &self,
        contents: BoxMeasurement,
        orientation: BoxOrientation,
    ) -> Result<RequestedSize, ScrollbarError> {
        let empty = RequestedSize::new(0, 0).map_err(|_| ScrollbarError::ArithmeticOverflow)?;
        let border = RangeBorder::default();
        Ok(self
            .inner
            .range
            .measure_geometry(contents, border, orientation, empty)?)
    }

    /// Compute geometry, check the contents box against stored layout metrics and record the
    /// thumb in the Range.
    pub(crate) fn capture_geometry(
        &self,
        snapshot: ScrollbarSnapshot,
        input: ScrollbarLayoutInput,
        metrics: ScrollbarLayoutMetrics,
    ) -> Result<ScrollbarGeometry, ScrollbarError> {
        let border = RangeBorder::default();
        if let Some(contents) = self.inner.layout_metrics.get() {
            let allocation = self
                .inner
                .range
                .allocate_contents(input.widget, contents, border)?;
            if allocation.contents != input.contents_margin {
                return Err(ScrollbarError::InvalidBoxes);
            }
        } else if self.inner.range.range_border(border)? != border {
            return Err(ScrollbarError::InvalidMetrics);
        }
        let geometry = snapshot.geometry(input, metrics)?;
        self.inner
            .range
            .record_geometry(input.contents_margin, geometry.thumb);
        Ok(geometry)
    }
}

/// Cause of one dispatched numeric operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScrollbarInputApplicationKind {
    Drag,
    Warp,
    /// One page toward the trough click's numeric coordinate.
    TroughPage,
    Stepper(ScrollbarStepper),
    Keyboard,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScrollbarInputOutcome {
    Ignored,
    /// Thumb press started a drag without a numeric commit.
    Captured,
    /// The drag ended without another numeric move.
    Released,
    /// Escape or keyboard movement ended the drag; committed values stay.
    Cancelled,
    Applied(ScrollbarInputApplicationKind),
}

/// Drag grab offset from the thumb start; the lease marks the Range as dragging.
struct Capture {
    offset: i64,
    _drag: Rc<RangeDragLease>,
}

struct InputState {
    frame: Option<(ScrollbarLayoutInput, ScrollbarLayoutMetrics)>,
    capture: Option<Capture>,
    focus: bool,
    ancestry: Option<crate::widget_object::WidgetAncestryGuard>,
}

/// Weak local input adapter over the caller rectangles used for painting; geometry is recomputed
/// from current scrollbar state for every event. Clones share focus, frame and drag.
#[derive(Clone)]
pub struct ScrollbarInputAdapter {
    target: WeakScrollbar,
    state: Rc<RefCell<InputState>>,
}

impl ScrollbarInputAdapter {
    /// Create an unfocused adapter without retaining its concrete target.
    pub fn new(target: &Scrollbar) -> Self {
        Self {
            target: target.downgrade(),
            state: Rc::new(RefCell::new(InputState {
                frame: None,
                capture: None,
                focus: false,
                ancestry: None,
            })),
        }
    }

    pub fn is_capturing(&self) -> bool {
        self.state.borrow().capture.is_some()
    }

    /// Set explicit local focus. Losing focus ends any drag.
    pub fn set_focus(&self, focus: bool) {
        let mut state = self.state.borrow_mut();
        state.focus = focus;
        if !focus {
            state.capture = None;
        }
    }

    /// End the current drag without rolling back values; false when none was active.
    pub fn cancel_capture(&self) -> bool {
        self.state.borrow_mut().capture.take().is_some()
    }

    /// Remove the frame and end any drag.
    pub fn clear_frame(&self) {
        let mut state = self.state.borrow_mut();
        state.frame = None;
        state.capture = None;
        state.ancestry = None;
    }

    /// Install painted layout boxes and return their geometry. A drag survives only when the
    /// boxes and slider metrics are unchanged.
    pub fn install_frame(
        &self,
        input: ScrollbarLayoutInput,
        metrics: ScrollbarLayoutMetrics,
    ) -> Result<ScrollbarGeometry, ScrollbarError> {
        let target = self.target.upgrade().ok_or(ScrollbarError::TargetDropped)?;
        target.widget().ensure_interactive()?;
        let geometry = target.capture_geometry(target.snapshot(), input, metrics)?;
        let ancestry = crate::widget_object::WidgetAncestryGuard::capture(&target.widget())
            .map_err(ScrollbarError::StaleFrame)?;
        let mut state = self.state.borrow_mut();
        let current = state
            .ancestry
            .as_ref()
            .is_some_and(|guard| guard.check_current().is_ok());
        if state.frame != Some((input, metrics)) || !current {
            state.capture = None;
        }
        state.frame = Some((input, metrics));
        state.ancestry = Some(ancestry);
        Ok(geometry)
    }

    // An installed frame is usable only while its scrollbar keeps the captured ancestry.
    fn current_frame(
        &self,
    ) -> Result<(ScrollbarLayoutInput, ScrollbarLayoutMetrics), ScrollbarError> {
        let mut state = self.state.borrow_mut();
        let frame = state.frame.ok_or(ScrollbarError::MissingFrame)?;
        let checked = state.ancestry.as_ref().map(|guard| guard.check_current());
        if let Some(Err(error)) = checked {
            state.frame = None;
            state.capture = None;
            state.ancestry = None;
            return Err(ScrollbarError::StaleFrame(error));
        }
        Ok(frame)
    }

    fn view(&self) -> Result<(Scrollbar, ScrollbarSnapshot, ScrollbarGeometry), ScrollbarError> {
        let target = self.target.upgrade().ok_or(ScrollbarError::TargetDropped)?;
        target.widget().ensure_interactive()?;
        let (input, metrics) = self.current_frame()?;
        let snapshot = target.snapshot();
        let geometry = snapshot.geometry(input, metrics)?;
        Ok((target, snapshot, geometry))
    }

    fn begin_capture(&self, target: &Scrollbar, offset: i64) -> Result<(), ScrollbarError> {
        let drag = target.range().begin_drag_input()?;
        self.state.borrow_mut().capture = Some(Capture {
            offset,
            _drag: drag,
        });
        Ok(())
    }

    pub fn press_with_settings(
        &self,
        x: i64,
        y: i64,
        source: crate::gdk_device::GdkInputSource,
        button: u32,
        shift_pressed: bool,
    ) -> Result<ScrollbarInputOutcome, ScrollbarError> {
        let target = self.target.upgrade().ok_or(ScrollbarError::TargetDropped)?;
        let action =
            ScrollbarTroughAction::from_settings(&target.widget(), source, button, shift_pressed);
        match action {
            Some(action) => self.primary_press(x, y, action),
            None => Ok(ScrollbarInputOutcome::Ignored),
        }
    }

    /// Primary press hit-tests steppers, then thumb, then trough. Steppers/pages act once; warp
    /// averages low/high and starts a slider drag; timer repetition is external.
    pub fn primary_press(
        &self,
        x: i64,
        y: i64,
        trough: ScrollbarTroughAction,
    ) -> Result<ScrollbarInputOutcome, ScrollbarError> {
        if self.is_capturing() {
            return Err(ScrollbarError::CaptureAlreadyActive);
        }
        let (target, snapshot, geometry) = self.view()?;
        if !contains(geometry.widget, x, y) {
            return Ok(ScrollbarInputOutcome::Ignored);
        }
        for stepper in geometry.steppers.into_iter().flatten() {
            if contains(stepper.bounds, x, y) {
                if !stepper.sensitive {
                    return Ok(ScrollbarInputOutcome::Ignored);
                }
                let action = if stepper.stepper.backward() != snapshot.range.effective_inverted {
                    RangeAction::StepBackward
                } else {
                    RangeAction::StepForward
                };
                target.user_apply(action)?;
                let kind = ScrollbarInputApplicationKind::Stepper(stepper.stepper);
                return Ok(ScrollbarInputOutcome::Applied(kind));
            }
        }
        let point = main_point(geometry, x, y);
        if contains(geometry.thumb, x, y) {
            let offset = sub(point, main_start(geometry.thumb, geometry.orientation))?;
            self.begin_capture(&target, offset)?;
            return Ok(ScrollbarInputOutcome::Captured);
        }
        if !contains(geometry.trough, x, y) {
            return Ok(ScrollbarInputOutcome::Ignored);
        }
        if trough == ScrollbarTroughAction::Page {
            let click = coordinate_value(snapshot, geometry, point)?;
            let action = if click > snapshot.range.adjustment.value {
                RangeAction::PageForward
            } else {
                RangeAction::PageBackward
            };
            target.user_apply(action)?;
            let kind = ScrollbarInputApplicationKind::TroughPage;
            return Ok(ScrollbarInputOutcome::Applied(kind));
        }
        let length = main_length(geometry.thumb, geometry.orientation);
        let high = coordinate_value(snapshot, geometry, point)?;
        let low = coordinate_value(snapshot, geometry, sub(point, i64::from(length))?)?;
        let mut hypothetical = snapshot;
        hypothetical.range.adjustment.value = finite(finite(low + high)? / WARP_AVERAGE_DIVISOR)?;
        let (input, metrics) = self.current_frame()?;
        let thumb = hypothetical.geometry(input, metrics)?.thumb;
        // update_initial_slider_position floors the local origin to zero before
        // establishing the grab offset. The same logical anchor drives initial warp.
        let widget_start = main_start(geometry.widget, geometry.orientation);
        let local_thumb = sub(main_start(thumb, geometry.orientation), widget_start)?;
        let anchor = add(widget_start, local_thumb.max(0))?;
        let requested = coordinate_value(snapshot, geometry, anchor)?;
        self.begin_capture(&target, sub(point, anchor)?)?;
        if let Err(error) = target.user_input_value(requested) {
            self.cancel_capture();
            return Err(error);
        }
        Ok(ScrollbarInputOutcome::Applied(
            ScrollbarInputApplicationKind::Warp,
        ))
    }

    /// Move a drag, retaining its grab offset outside widget bounds. Values clamp through
    /// the Adjustment.
    pub fn pointer_motion(&self, x: i64, y: i64) -> Result<ScrollbarInputOutcome, ScrollbarError> {
        let Some(offset) = self
            .state
            .borrow()
            .capture
            .as_ref()
            .map(|capture| capture.offset)
        else {
            return Ok(ScrollbarInputOutcome::Ignored);
        };
        let (target, snapshot, geometry) = self.view()?;
        let point = sub(main_point(geometry, x, y), offset)?;
        target.user_input_value(coordinate_value(snapshot, geometry, point)?)?;
        Ok(ScrollbarInputOutcome::Applied(
            ScrollbarInputApplicationKind::Drag,
        ))
    }

    /// Release the current drag without another numeric move.
    pub fn primary_release(&self) -> ScrollbarInputOutcome {
        if self.cancel_capture() {
            ScrollbarInputOutcome::Released
        } else {
            ScrollbarInputOutcome::Ignored
        }
    }

    /// Normalize explicit focused commands (not GtkScrollbar native bindings); arrows, pages,
    /// Home/End reuse RangeAction through move-slider; keyboard movement ends a drag.
    pub fn key(
        &self,
        key: ScrollbarInputKey,
        control: bool,
    ) -> Result<ScrollbarInputOutcome, ScrollbarError> {
        if key == ScrollbarInputKey::Escape {
            return Ok(if self.cancel_capture() {
                ScrollbarInputOutcome::Cancelled
            } else {
                ScrollbarInputOutcome::Ignored
            });
        }
        let action = key_action(key, control).filter(|_| self.state.borrow().focus);
        let Some(action) = action else {
            return Ok(ScrollbarInputOutcome::Ignored);
        };
        let (target, _, _) = self.view()?;
        self.cancel_capture();
        target.range().move_slider(action)?;
        Ok(ScrollbarInputOutcome::Applied(
            ScrollbarInputApplicationKind::Keyboard,
        ))
    }
}

fn zero_adjustment() -> Result<Adjustment, ScrollbarError> {
    Ok(Adjustment::new(0.0, 0.0, 0.0, 0.0, 0.0, 0.0)?)
}

fn finite(value: f64) -> Result<f64, ScrollbarError> {
    if value.is_finite() {
        Ok(value)
    } else {
        Err(ScrollbarError::ArithmeticOverflow)
    }
}

fn add(origin: i64, offset: i64) -> Result<i64, ScrollbarError> {
    origin
        .checked_add(offset)
        .ok_or(ScrollbarError::ArithmeticOverflow)
}

fn sub(value: i64, offset: i64) -> Result<i64, ScrollbarError> {
    value
        .checked_sub(offset)
        .ok_or(ScrollbarError::ArithmeticOverflow)
}

/// Widget-local coordinate in GTK's signed int domain.
fn local(coordinate: i64, origin: i64) -> Result<i64, ScrollbarError> {
    let value = sub(coordinate, origin)?;
    i32::try_from(value)
        .map(i64::from)
        .map_err(|_| ScrollbarError::ArithmeticOverflow)
}

fn bounded_integer(value: f64, minimum: i64, maximum: i64) -> Result<i64, ScrollbarError> {
    if !value.is_finite() || value < minimum as f64 || value > maximum as f64 {
        return Err(ScrollbarError::ArithmeticOverflow);
    }
    Ok(value as i64)
}

fn contains(bounds: PixelRect, x: i64, y: i64) -> bool {
    x >= bounds.x() && x < bounds.right() && y >= bounds.y() && y < bounds.bottom()
}

fn contains_rect(bounds: PixelRect, child: PixelRect) -> bool {
    child.x() >= bounds.x()
        && child.y() >= bounds.y()
        && child.right() <= bounds.right()
        && child.bottom() <= bounds.bottom()
}

fn validate_boxes(
    snapshot: ScrollbarSnapshot,
    input: ScrollbarLayoutInput,
) -> Result<(), ScrollbarError> {
    if input.widget.width() > MAX_PIXEL_COUNT
        || input.widget.height() > MAX_PIXEL_COUNT
        || !contains_rect(input.widget, input.contents_margin)
        || !contains_rect(input.contents_margin, input.trough)
    {
        return Err(ScrollbarError::InvalidBoxes);
    }
    for stepper in STEPPERS {
        let region = input.steppers[stepper.index()];
        if region.is_some() != snapshot.steppers.contains(stepper)
            || region.is_some_and(|region| !contains_rect(input.contents_margin, region))
        {
            return Err(ScrollbarError::InvalidBoxes);
        }
    }
    Ok(())
}

fn main_start(bounds: PixelRect, orientation: BoxOrientation) -> i64 {
    match orientation {
        BoxOrientation::Horizontal => bounds.x(),
        BoxOrientation::Vertical => bounds.y(),
    }
}

fn main_length(bounds: PixelRect, orientation: BoxOrientation) -> u32 {
    match orientation {
        BoxOrientation::Horizontal => bounds.width(),
        BoxOrientation::Vertical => bounds.height(),
    }
}

fn main_point(geometry: ScrollbarGeometry, x: i64, y: i64) -> i64 {
    match geometry.orientation {
        BoxOrientation::Horizontal => x,
        BoxOrientation::Vertical => y,
    }
}

/// GTK trough-minus-thumb pointer mapping onto the page-adjusted numeric interval.
fn coordinate_value(
    snapshot: ScrollbarSnapshot,
    geometry: ScrollbarGeometry,
    coordinate: i64,
) -> Result<f64, ScrollbarError> {
    let widget_start = main_start(geometry.widget, geometry.orientation);
    let coordinate = local(coordinate, widget_start)?;
    let start = local(
        main_start(geometry.trough, geometry.orientation),
        widget_start,
    )?;
    let trough = main_length(geometry.trough, geometry.orientation);
    let thumb = main_length(geometry.thumb, geometry.orientation);
    let mut fraction = if trough == thumb {
        1.0
    } else {
        (coordinate - start).max(0) as f64 / f64::from(trough - thumb)
    };
    if snapshot.range.effective_inverted {
        fraction = 1.0 - fraction;
    }
    let numeric = snapshot.range.adjustment;
    let span = finite(numeric.upper - numeric.lower - numeric.page_size)?;
    finite(numeric.lower + finite(fraction * span)?)
}

type ScrollbarNode<'a> = (&'a str, &'a [&'a str], WidgetPathState);

/// What one gadget node paints: its CSS box, its focus outline, or its box and a builtin arrow
/// turned by an angle from up.
#[derive(Clone, Copy)]
enum ScrollbarNodeInk {
    Box,
    Focus,
    Arrow(f64),
}

/// One scrollbar draw: the style context, the painter and the allocation origin; each node is
/// captured and painted in its own frame so computed styles never pile up on the stack.
struct ScrollbarDrawPass<'a> {
    context: crate::style_context::StyleContext,
    painter: CssBoxPainter,
    draw: &'a crate::widget::WidgetDraw,
    origin: (i64, i64),
}

impl ScrollbarDrawPass<'_> {
    #[inline(never)]
    fn node(
        &mut self,
        path: &[ScrollbarNode<'_>],
        local: PixelRect,
        ink: ScrollbarNodeInk,
    ) -> Result<(), ScrollbarDrawError> {
        let mut capture = self.context.capture().map_err(|_| ScrollbarError::Style)?;
        for (name, classes, state) in path {
            capture = capture
                .child(name, classes, *state)
                .map_err(|_| ScrollbarError::Style)?;
        }
        let gadget = CssGadget::new(capture.computed())?;
        let margin_box = local.translated(self.origin.0, self.origin.1)?;
        if let ScrollbarNodeInk::Focus = ink {
            self.painter.outline(&gadget, margin_box)?;
            return Ok(());
        }
        self.painter.gadget(&gadget, margin_box)?;
        let ScrollbarNodeInk::Arrow(angle) = ink else {
            return Ok(());
        };
        let content = gadget.content(margin_box)?;
        if content.is_empty() {
            return Ok(());
        }
        let clip = crate::vector_render::VectorClipRect::from_rect(self.draw.context.clip)
            .map_err(|_| ScrollbarError::InvalidBoxes)?;
        let request = crate::css_paint::CssIconPaintRequest {
            bounds: crate::geometry::LogicalRect {
                x: content.x() as f64,
                y: content.y() as f64,
                width: f64::from(content.width()),
                height: f64::from(content.height()),
            },
            clip: Some(clip),
            device_scale: self.draw.context.device_scale(),
            flatten: crate::vector_path::FlattenOptions::default(),
            image_resources: None,
            image_decode_options: crate::png::PngDecodeOptions {
                unmarked_profile: Some(crate::color::RgbProfile::Srgb),
                ..crate::png::PngDecodeOptions::default()
            },
        };
        let ink = request
            .paint_arrow_indicator(&capture, angle)
            .map_err(ScrollbarDrawError::Paint)?;
        self.painter.extend(ink.clipped_fills);
        Ok(())
    }
}

/// Widget-local margin boxes of one layout pass and the styles that measured them.
struct ScrollbarBoxes {
    local: PixelRect,
    contents: PixelRect,
    trough: PixelRect,
    trough_content: PixelRect,
    steppers: [Option<PixelRect>; SCROLLBAR_STEPPER_COUNT],
    geometry: ScrollbarGeometry,
    styles: ScrollbarStyles,
}

/// Why a scrollbar draw failed: its layout or a CSS box/icon paint error.
#[derive(Debug)]
enum ScrollbarDrawError {
    Layout(ScrollbarError),
    Paint(StylePaintError),
}

impl fmt::Display for ScrollbarDrawError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Layout(error) => write!(formatter, "scrollbar layout: {error:?}"),
            Self::Paint(error) => write!(formatter, "scrollbar paint: {error:?}"),
        }
    }
}

impl std::error::Error for ScrollbarDrawError {}

impl From<ScrollbarError> for ScrollbarDrawError {
    fn from(error: ScrollbarError) -> Self {
        Self::Layout(error)
    }
}

impl From<GeometryError> for ScrollbarDrawError {
    fn from(error: GeometryError) -> Self {
        Self::Layout(error.into())
    }
}

impl From<StylePaintError> for ScrollbarDrawError {
    fn from(error: StylePaintError) -> Self {
        Self::Paint(error)
    }
}

/// Computed styles of the scrollbar node and its range gadget tree: contents box, trough,
/// slider, optional fill level and the visible steppers in A, B, C, D order.
struct ScrollbarStyles {
    root: CssComputedStyle,
    contents: CssComputedStyle,
    trough: CssComputedStyle,
    slider: CssComputedStyle,
    fill: Option<CssComputedStyle>,
    steppers: Vec<CssComputedStyle>,
}

impl ScrollbarStyles {
    fn resolve(scrollbar: &Scrollbar) -> Result<Self, ScrollbarError> {
        let widget = scrollbar.widget();
        let context = widget
            .get_style_context()
            .map_err(|_| ScrollbarError::Style)?;
        let flags = WidgetPathState::from_bits(widget.get_state_flags().bits())
            .map_err(|_| ScrollbarError::Style)?;
        // Resolve each node of the range once, sharing its actual parent.
        let root = context.capture().map_err(|_| ScrollbarError::Style)?;
        let child = |parent: &crate::style_context::StyleCapture, name: &str, classes: &[&str]| {
            parent
                .clone()
                .child(name, classes, flags)
                .map_err(|_| ScrollbarError::Style)
        };
        let contents = child(&root, CONTENTS_NODE, &[])?;
        let trough = child(&contents, TROUGH_NODE, &[])?;
        let snapshot = scrollbar.snapshot();
        let fill_class = if snapshot.range.effective_inverted {
            FILL_BOTTOM_CLASS
        } else {
            FILL_TOP_CLASS
        };
        let fill = match snapshot.range.show_fill_level {
            true => Some(child(&trough, FILL_NODE, &[fill_class])?.computed()),
            false => None,
        };
        let mut steppers = Vec::with_capacity(SCROLLBAR_STEPPER_COUNT);
        for stepper in STEPPERS {
            if snapshot.steppers.contains(stepper) {
                let class = if stepper.backward() {
                    BACKWARD_STEPPER_CLASS
                } else {
                    FORWARD_STEPPER_CLASS
                };
                steppers.push(child(&contents, STEPPER_NODE, &[class])?.computed());
            }
        }
        Ok(Self {
            root: root.computed(),
            contents: contents.computed(),
            trough: trough.computed(),
            slider: child(&trough, SLIDER_NODE, &[])?.computed(),
            fill,
            steppers,
        })
    }

    /// gtk_range_measure_trough inside the contents box gadget: steppers and trough add up along
    /// the scrollbar axis and take the largest request across it.
    fn contents_extent(
        &self,
        orientation: BoxOrientation,
        axis: BoxOrientation,
    ) -> Result<u32, ScrollbarError> {
        let mut trough_content = gadget_extent(&self.slider, axis, 0)?;
        if let Some(fill) = &self.fill {
            trough_content = trough_content.max(gadget_extent(fill, axis, 0)?);
        }
        let mut children = gadget_extent(&self.trough, axis, trough_content)?;
        for stepper in &self.steppers {
            let request = gadget_extent(stepper, axis, stepper_content(stepper, axis))?;
            children = if axis == orientation {
                children
                    .checked_add(request)
                    .ok_or(ScrollbarError::ArithmeticOverflow)?
            } else {
                children.max(request)
            };
        }
        gadget_extent(&self.contents, axis, children)
    }

    /// gtk_range_measure plus the scrollbar node box: contents, range border and class request,
    /// raised to the node's CSS minimum and grown by its margin, border and padding.
    fn measure(
        &self,
        scrollbar: &Scrollbar,
        axis: BoxOrientation,
    ) -> Result<RequestedSize, ScrollbarError> {
        let orientation = scrollbar.inner.range.get_orientation();
        let extent = |axis| {
            let size = self.contents_extent(orientation, axis)?;
            RequestedSize::new(size, size).map_err(|_| ScrollbarError::ArithmeticOverflow)
        };
        let contents = BoxMeasurement {
            horizontal: extent(BoxOrientation::Horizontal)?,
            vertical: extent(BoxOrientation::Vertical)?,
        };
        let range = scrollbar.measure_axis(contents, axis)?;
        RequestedSize::new(
            gadget_extent(&self.root, axis, range.minimum())?,
            gadget_extent(&self.root, axis, range.natural())?,
        )
        .map_err(|_| ScrollbarError::ArithmeticOverflow)
    }
}

/// GtkBuiltinIcon requests nothing itself once CSS sets a minimum size.
fn stepper_content(style: &CssComputedStyle, axis: BoxOrientation) -> u32 {
    if css_minimum(style, axis) > 0 {
        0
    } else {
        STEPPER_DEFAULT_SIZE
    }
}

fn css_minimum(style: &CssComputedStyle, axis: BoxOrientation) -> u32 {
    match axis {
        BoxOrientation::Horizontal => style.minimum_width,
        BoxOrientation::Vertical => style.minimum_height,
    }
}

/// gtk_css_gadget_get_preferred_size on one axis: the content raised to the CSS minimum size,
/// plus the signed margin, border and padding; negative margins never shrink below zero.
fn gadget_extent(
    style: &CssComputedStyle,
    axis: BoxOrientation,
    content: u32,
) -> Result<u32, ScrollbarError> {
    let insets =
        crate::css_paint::css_gadget_insets(style.clone()).map_err(|_| ScrollbarError::Style)?;
    let extra = match axis {
        BoxOrientation::Horizontal => insets.horizontal(),
        BoxOrientation::Vertical => insets.vertical(),
    };
    let total = i64::from(content.max(css_minimum(style, axis))) + extra;
    u32::try_from(total.max(0))
        .ok()
        .filter(|size| *size <= MAX_PIXEL_COUNT)
        .ok_or(ScrollbarError::ArithmeticOverflow)
}

// GtkRange pointer input over the scrollbar's own CSS gadget boxes.
struct ScrollbarInputTarget(WeakScrollbar);

impl crate::range_input::RangeInputTarget for ScrollbarInputTarget {
    fn range(&self) -> Option<RangeModel> {
        self.0.upgrade().map(|scrollbar| scrollbar.range())
    }

    fn kind(&self) -> crate::range_input::RangeInputKind {
        crate::range_input::RangeInputKind::Scrollbar
    }

    fn layout(&self, value: f64) -> Result<crate::range_input::RangeInputLayout, RangeError> {
        let scrollbar = self.0.upgrade().ok_or(RangeError::GeometryUnavailable)?;
        scrollbar
            .input_layout(value)
            .map_err(|_| RangeError::GeometryUnavailable)
    }
}

struct ScrollbarWidgetClass(Weak<Inner>);

impl ScrollbarWidgetClass {
    fn input(&self) -> Option<crate::range_input::RangeInput> {
        self.0
            .upgrade()
            .and_then(|inner| inner.input.borrow().clone())
    }

    /// Stored layout metrics when set, else the CSS gadget tree; -1 reports a failed layout.
    fn measure(&self, orientation: BoxOrientation) -> WidgetAxisSize {
        let Some(inner) = self.0.upgrade() else {
            return WidgetAxisSize {
                minimum: 0,
                natural: 0,
            };
        };
        let scrollbar = Scrollbar { inner };
        let request = match scrollbar.inner.layout_metrics.get() {
            Some(contents) => scrollbar.measure_axis(contents, orientation),
            None => ScrollbarStyles::resolve(&scrollbar)
                .and_then(|styles| styles.measure(&scrollbar, orientation)),
        };
        match request {
            Ok(request) => WidgetAxisSize {
                minimum: request.minimum() as i32,
                natural: request.natural() as i32,
            },
            Err(_) => WidgetAxisSize {
                minimum: -1,
                natural: -1,
            },
        }
    }
}

impl crate::widget::WidgetClass for ScrollbarWidgetClass {
    fn can_draw_directly(&self) -> bool {
        true
    }
    fn get_preferred_width(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(BoxOrientation::Horizontal)
    }

    fn get_preferred_height(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(BoxOrientation::Vertical)
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: crate::geometry::GdkRectangle,
        _baseline: i32,
    ) -> Result<(), crate::widget::WidgetClassError> {
        widget.size_allocate_default(allocation)?;
        if let Some(input) = self.input() {
            input
                .allocate(allocation)
                .map_err(|error| crate::widget::WidgetClassError::Native(Box::new(error)))?;
        }
        Ok(())
    }

    fn realize(&self, widget: &WidgetState) -> Result<(), crate::widget::WidgetNativeError> {
        match self.input() {
            Some(input) => input.realize(widget),
            None => widget.realize_default(),
        }
    }

    fn map<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        let input = self.input();
        Box::pin(async move {
            match input {
                Some(input) => input.map(widget).await,
                None => widget.map_default().await,
            }
        })
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        let input = self.input();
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
        let input = self.input();
        Box::pin(async move {
            match input {
                Some(input) => input.unrealize(widget).await,
                None => widget.unrealize_default().await,
            }
        })
    }

    fn event(&self, event: &crate::widget::WidgetEvent) -> bool {
        self.input().is_some_and(|input| input.event(event))
    }

    fn scroll_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        self.input().is_some_and(|input| input.scroll_event(event))
    }

    fn state_flags_changed(&self, change: &crate::widget::WidgetStateFlagsChange) {
        if let Some(input) = self.input() {
            input.state_flags_changed(change);
        }
    }

    /// gtk_scrollbar_draw; the scrollbar draws no children.
    fn draw_checked(
        &self,
        draw: &crate::widget::WidgetDraw,
    ) -> Result<bool, crate::widget::WidgetClassError> {
        let Some(inner) = self.0.upgrade() else {
            return Ok(false);
        };
        Scrollbar { inner }
            .draw(draw)
            .map_err(|error| crate::widget::WidgetClassError::Drawing(Box::new(error)))?;
        Ok(false)
    }

    /// gtk_range_key_press before the default key handling (bindings).
    fn key_press_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        self.input().is_some_and(|input| input.key_press(event))
            || event.widget.key_event_default(event)
    }

    fn grab_notify(&self, _widget: &WidgetState, was_shadowed: bool) {
        if let Some(input) = self.input() {
            input.grab_notify(was_shadowed);
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScaleTroughAction {
    Warp,
    Page,
}

impl ScaleTroughAction {
    pub fn from_settings(
        widget: &crate::widget::WidgetState,
        source: crate::gdk_device::GdkInputSource,
        button: u32,
        shift_pressed: bool,
    ) -> Option<Self> {
        let primary_warps = widget.setting_boolean(
            crate::settings::PRIMARY_BUTTON_WARPS_SLIDER_SETTING,
            crate::settings::DEFAULT_PRIMARY_BUTTON_WARPS_SLIDER,
        );
        let warp = if source == crate::gdk_device::GdkInputSource::Touchscreen {
            true
        } else if button == crate::gdk_event::GDK_BUTTON_PRIMARY {
            primary_warps != shift_pressed
        } else if button == crate::gdk_event::GDK_BUTTON_MIDDLE {
            !primary_warps
        } else {
            return None;
        };
        Some(if warp { Self::Warp } else { Self::Page })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScaleInputKey {
    Left,
    Right,
    Up,
    Down,
    PageUp,
    PageDown,
    Plus,
    Minus,
    Home,
    End,
    Escape,
}

fn key_action(key: ScaleInputKey, control: bool) -> Option<RangeAction> {
    Some(match (key, control) {
        (ScaleInputKey::Left, false) => RangeAction::StepLeft,
        (ScaleInputKey::Left, true) => RangeAction::PageLeft,
        (ScaleInputKey::Right, false) => RangeAction::StepRight,
        (ScaleInputKey::Right, true) => RangeAction::PageRight,
        (ScaleInputKey::Up, false) => RangeAction::StepUp,
        (ScaleInputKey::Up, true) => RangeAction::PageUp,
        (ScaleInputKey::Down, false) => RangeAction::StepDown,
        (ScaleInputKey::Down, true) => RangeAction::PageDown,
        (ScaleInputKey::PageUp, false) => RangeAction::PageUp,
        (ScaleInputKey::PageUp, true) => RangeAction::PageLeft,
        (ScaleInputKey::PageDown, false) => RangeAction::PageDown,
        (ScaleInputKey::PageDown, true) => RangeAction::PageRight,
        (ScaleInputKey::Plus, false) => RangeAction::StepForward,
        (ScaleInputKey::Plus, true) => RangeAction::PageForward,
        (ScaleInputKey::Minus, false) => RangeAction::StepBackward,
        (ScaleInputKey::Minus, true) => RangeAction::PageBackward,
        (ScaleInputKey::Home, false) => RangeAction::Start,
        (ScaleInputKey::End, false) => RangeAction::End,
        _ => return None,
    })
}
