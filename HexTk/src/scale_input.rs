//! Module: hex_toolkit::scale_input
//! Purpose: Map explicit local pointer/key events into a concrete Scale.
//! Created: 2026-10-06
//! Architecture: A weak Scale adapter keeps the caller's painted layout boxes and recomputes
//! geometry from current Scale state for every event; Scale owns numeric policy. Coordinates are
//! logical integers; drags keep their initial grab offset. Mapping follows GTK's
//! trough-minus-slider formula. No native focus, grab, timer, autoscroll or touch dispatch.
//! Provenance: GTK 3.24.52 gtkrange.c/gtkscale.c (GTK Team, Peter Mattis, Spencer Kimball, Josh
//! MacDonald, LGPL-2.0-or-later); independent Rust.

use crate::box_layout::BoxOrientation;
use crate::geometry::PixelRect;
use crate::range::{RangeAction, RangeDragLease};
use crate::scale::{
    Scale, ScaleError, ScaleGeometry, ScaleLayoutInput, ScaleLayoutMetrics, ScaleSnapshot,
    WeakScale,
};
use crate::widget::WidgetError;
use std::cell::RefCell;
use std::fmt;
use std::rc::Rc;

/// Source snap requires the current value to be within three coordinate units.
pub const SCALE_INPUT_MARK_APPROACH_LENGTH: f64 = 3.0;
/// Source near-current mark hysteresis holds through twelve coordinate units.
pub const SCALE_INPUT_MARK_SNAP_LENGTH: f64 = 12.0;
const WARP_AVERAGE_DIVISOR: f64 = 2.0;

/// Trough policy, explicit or selected from the owning Widget's settings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScaleTroughAction {
    /// Warp using GTK's low/high coordinate average and begin a slider drag.
    Warp,
    /// Perform one logical page toward the clicked numeric value, without capture.
    Page,
}

impl ScaleTroughAction {
    /// Resolve one press from current settings: Shift reverses the primary action, middle selects
    /// its opposite, and touchscreen presses warp. Other mouse buttons are not accepted here.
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

/// Normalized keys; native keycodes, repeat and keypad aliases are external. With Control,
/// PageUp/PageDown map to page left/right as in GTK's binding table; Escape ends a drag.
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

/// Cause of one dispatched numeric operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScaleInputApplicationKind {
    PointerWarp,
    PointerDrag,
    /// One page toward a trough press.
    TroughPage,
    Keyboard,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScaleInputOutcome {
    Ignored,
    /// Slider press started a drag without changing the value.
    Captured,
    /// Primary release ended the drag without another move.
    Released,
    /// Escape or keyboard movement ended the drag; committed values stay.
    Cancelled,
    Applied(ScaleInputApplicationKind),
}

/// Rejections before numeric dispatch, or the Scale's own failure.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ScaleInputError {
    Scale(ScaleError),
    Widget(WidgetError),
    TargetDropped,
    /// No layout frame is installed.
    MissingFrame,
    /// A primary press attempted to replace an existing drag.
    CaptureAlreadyActive,
    ArithmeticOverflow,
}

impl fmt::Display for ScaleInputError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "scale input error: {self:?}")
    }
}

impl std::error::Error for ScaleInputError {}

impl From<ScaleError> for ScaleInputError {
    fn from(error: ScaleError) -> Self {
        Self::Scale(error)
    }
}

impl From<WidgetError> for ScaleInputError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

struct Frame {
    input: ScaleLayoutInput,
    metrics: ScaleLayoutMetrics,
}

/// Drag anchor in widget-local main-axis units; the lease marks the Range as dragging.
struct Capture {
    initial_position: f64,
    initial_pointer: f64,
    _drag: Rc<RangeDragLease>,
}

struct State {
    frame: Option<Rc<Frame>>,
    capture: Option<Capture>,
    focused: bool,
}

/// Current Scale state seen through the installed frame.
struct View {
    snapshot: ScaleSnapshot,
    geometry: ScaleGeometry,
    frame: Rc<Frame>,
}

/// Weak local input adapter; clones share frame, focus and drag. Callbacks run outside borrows.
#[derive(Clone)]
pub struct ScaleInputAdapter {
    scale: WeakScale,
    state: Rc<RefCell<State>>,
}

impl ScaleInputAdapter {
    /// Bind weakly to one Scale. No frame, focus or native work starts.
    pub fn new(scale: &Scale) -> Self {
        Self {
            scale: scale.downgrade(),
            state: Rc::new(RefCell::new(State {
                frame: None,
                capture: None,
                focused: false,
            })),
        }
    }

    fn scale(&self) -> Result<Scale, ScaleInputError> {
        self.scale.upgrade().ok_or(ScaleInputError::TargetDropped)
    }

    /// Install painted layout boxes and return their geometry. A drag survives only when the
    /// track boxes and slider request are unchanged.
    pub fn install_frame(
        &self,
        input: ScaleLayoutInput,
        metrics: ScaleLayoutMetrics,
    ) -> Result<ScaleGeometry, ScaleInputError> {
        let scale = self.scale()?;
        let geometry = scale.capture_geometry(&scale.snapshot(), input, &metrics)?;
        let mut state = self.state.borrow_mut();
        let same_track = state
            .frame
            .as_ref()
            .is_some_and(|old| old.input == input && old.metrics.slider == metrics.slider);
        if !same_track {
            state.capture = None;
        }
        state.frame = Some(Rc::new(Frame { input, metrics }));
        Ok(geometry)
    }

    /// Clear the frame and focus and end any drag.
    pub fn clear_frame(&self) {
        let mut state = self.state.borrow_mut();
        state.frame = None;
        state.capture = None;
        state.focused = false;
    }

    pub fn is_capturing(&self) -> bool {
        self.state.borrow().capture.is_some()
    }

    pub fn is_focused(&self) -> bool {
        self.state.borrow().focused
    }

    /// Set application-owned local focus; losing focus ends any drag.
    pub fn set_focused(&self, focused: bool) {
        let mut state = self.state.borrow_mut();
        state.focused = focused;
        if !focused {
            state.capture = None;
        }
    }

    /// End the current drag without undoing committed values; false when none was active.
    pub fn cancel_capture(&self) -> bool {
        self.state.borrow_mut().capture.take().is_some()
    }

    fn view(&self, scale: &Scale) -> Result<View, ScaleInputError> {
        scale.widget().ensure_interactive()?;
        let frame = self
            .state
            .borrow()
            .frame
            .clone()
            .ok_or(ScaleInputError::MissingFrame)?;
        let snapshot = scale.snapshot();
        let geometry = snapshot.geometry(frame.input, &frame.metrics)?;
        Ok(View {
            snapshot,
            geometry,
            frame,
        })
    }

    fn begin_capture(
        &self,
        scale: &Scale,
        pointer: f64,
        position: f64,
    ) -> Result<(), ScaleInputError> {
        let drag = scale
            .range()
            .begin_drag_input()
            .map_err(ScaleError::Range)?;
        let mut state = self.state.borrow_mut();
        state.focused = true;
        state.capture = Some(Capture {
            initial_position: position.max(0.0),
            initial_pointer: pointer,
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
    ) -> Result<ScaleInputOutcome, ScaleInputError> {
        let scale = self.scale()?;
        let action =
            ScaleTroughAction::from_settings(&scale.widget(), source, button, shift_pressed);
        match action {
            Some(action) => self.primary_press(x, y, action),
            None => Ok(ScaleInputOutcome::Ignored),
        }
    }

    /// Route a primary press: slider hits capture without a write, trough warps capture and
    /// update, page presses update once. Outside hits are ignored.
    pub fn primary_press(
        &self,
        x: i64,
        y: i64,
        trough_action: ScaleTroughAction,
    ) -> Result<ScaleInputOutcome, ScaleInputError> {
        if self.is_capturing() {
            return Err(ScaleInputError::CaptureAlreadyActive);
        }
        let scale = self.scale()?;
        let view = self.view(&scale)?;
        let Some(slider) = view.geometry.slider else {
            return Ok(ScaleInputOutcome::Ignored);
        };
        if !contains(view.geometry.widget_bounds, x, y) {
            return Ok(ScaleInputOutcome::Ignored);
        }
        let pointer = view.local(x, y)?;
        if contains(slider, x, y) {
            self.begin_capture(&scale, pointer, view.local_main(slider)?)?;
            return Ok(ScaleInputOutcome::Captured);
        }
        if !contains(view.geometry.trough, x, y) {
            return Ok(ScaleInputOutcome::Ignored);
        }
        if trough_action == ScaleTroughAction::Page {
            let clicked = view.coordinate_value(pointer)?;
            let action = if clicked > view.snapshot.range.adjustment.value {
                RangeAction::PageForward
            } else {
                RangeAction::PageBackward
            };
            let requested = view.snapshot.action_request(action)?;
            self.state.borrow_mut().focused = true;
            return self.dispatch(
                &scale,
                ScaleInputApplicationKind::TroughPage,
                action,
                requested,
            );
        }
        let length = view.slider_length().unwrap_or(0);
        let high = view.coordinate_value(pointer)?;
        let low = view.coordinate_value(pointer - f64::from(length))?;
        let warped = finite((low + high) / WARP_AVERAGE_DIVISOR)?;
        // GTK computes the hypothetical slider for the warp before initializing
        // its drag anchor; reuse Scale geometry instead of duplicating its rounding.
        let mut hypothetical = view.snapshot.clone();
        hypothetical.range.adjustment.value = warped;
        let warped_geometry = hypothetical.geometry(view.frame.input, &view.frame.metrics)?;
        let warped_slider = warped_geometry.slider.unwrap_or(slider);
        let position = view.local_main(warped_slider)?.max(0.0);
        let requested = view.drag_value(position)?;
        self.begin_capture(&scale, pointer, position)?;
        let kind = ScaleInputApplicationKind::PointerWarp;
        let result = self.dispatch(&scale, kind, RangeAction::Jump, requested);
        if result.is_err() {
            self.cancel_capture();
        }
        result
    }

    /// Move a live drag keeping its grab offset; coordinates may leave the widget.
    pub fn pointer_move(&self, x: i64, y: i64) -> Result<ScaleInputOutcome, ScaleInputError> {
        let anchor = self
            .state
            .borrow()
            .capture
            .as_ref()
            .map(|capture| (capture.initial_position, capture.initial_pointer));
        let Some((initial_position, initial_pointer)) = anchor else {
            return Ok(ScaleInputOutcome::Ignored);
        };
        let scale = self.scale()?;
        let view = self.view(&scale)?;
        let position = finite(initial_position + (view.local(x, y)? - initial_pointer))?;
        let requested = view.drag_value(position)?;
        let kind = ScaleInputApplicationKind::PointerDrag;
        self.dispatch(&scale, kind, RangeAction::Jump, requested)
    }

    /// End the current drag; release performs no final numeric move, matching GTK.
    pub fn primary_release(&self) -> ScaleInputOutcome {
        if self.cancel_capture() {
            ScaleInputOutcome::Released
        } else {
            ScaleInputOutcome::Ignored
        }
    }

    /// Apply one source binding to local focus. Keyboard movement ends a pointer drag first,
    /// since this adapter supplies no simultaneous gesture/key arbitration.
    pub fn key(
        &self,
        key: ScaleInputKey,
        control: bool,
    ) -> Result<ScaleInputOutcome, ScaleInputError> {
        if key == ScaleInputKey::Escape {
            return Ok(if self.cancel_capture() {
                ScaleInputOutcome::Cancelled
            } else {
                ScaleInputOutcome::Ignored
            });
        }
        let action = key_action(key, control).filter(|_| self.is_focused());
        let Some(action) = action else {
            return Ok(ScaleInputOutcome::Ignored);
        };
        let scale = self.scale()?;
        let requested = self.view(&scale)?.snapshot.action_request(action)?;
        self.cancel_capture();
        self.dispatch(
            &scale,
            ScaleInputApplicationKind::Keyboard,
            action,
            requested,
        )
    }

    /// Handlers receive the planned target; the Range default owns the only clamp/round pass.
    fn dispatch(
        &self,
        scale: &Scale,
        kind: ScaleInputApplicationKind,
        action: RangeAction,
        requested: f64,
    ) -> Result<ScaleInputOutcome, ScaleInputError> {
        scale.widget().ensure_interactive()?;
        if kind == ScaleInputApplicationKind::Keyboard {
            scale.move_slider(action)?;
        } else {
            scale.change_input(action, finite(requested)?)?;
        }
        Ok(ScaleInputOutcome::Applied(kind))
    }
}

impl View {
    fn horizontal(&self) -> bool {
        self.snapshot.range.orientation == BoxOrientation::Horizontal
    }

    fn slider_length(&self) -> Option<u32> {
        let horizontal = self.horizontal();
        self.geometry.slider.map(|slider| {
            if horizontal {
                slider.width()
            } else {
                slider.height()
            }
        })
    }

    /// Main-axis offset from the widget origin.
    fn local(&self, x: i64, y: i64) -> Result<f64, ScaleInputError> {
        let origin = self.frame.input.widget_bounds;
        let difference = if self.horizontal() {
            x.checked_sub(origin.x())
        } else {
            y.checked_sub(origin.y())
        };
        Ok(difference.ok_or(ScaleInputError::ArithmeticOverflow)? as f64)
    }

    fn local_main(&self, rect: PixelRect) -> Result<f64, ScaleInputError> {
        self.local(rect.x(), rect.y())
    }

    fn coordinate_value(&self, coordinate: f64) -> Result<f64, ScaleInputError> {
        let trough = self.geometry.trough;
        let length = if self.horizontal() {
            trough.width()
        } else {
            trough.height()
        };
        let slider = self.slider_length().ok_or(ScaleInputError::MissingFrame)?;
        let start = self.local_main(trough)?;
        let mut fraction = if length == slider {
            1.0
        } else {
            (coordinate - start).max(0.0) / (f64::from(length) - f64::from(slider))
        };
        if self.snapshot.range.effective_inverted {
            fraction = 1.0 - fraction;
        }
        let numeric = self.snapshot.range.adjustment;
        finite(numeric.lower + fraction * (numeric.upper - numeric.lower - numeric.page_size))
    }

    /// Pointer target with GTK's near-current mark snapping.
    fn drag_value(&self, position: f64) -> Result<f64, ScaleInputError> {
        let value = self.coordinate_value(position)?;
        let delta = (self.coordinate_value(position + 1.0)? - value).abs();
        let current = self.snapshot.range.adjustment.value;
        let snapped = self.snapshot.marks.iter().find(|mark| {
            (current - mark.value).abs() < SCALE_INPUT_MARK_APPROACH_LENGTH * delta
                && (value - mark.value).abs() < SCALE_INPUT_MARK_SNAP_LENGTH * delta
        });
        Ok(snapped.map_or(value, |mark| mark.value))
    }
}

fn contains(bounds: PixelRect, x: i64, y: i64) -> bool {
    x >= bounds.x() && x < bounds.right() && y >= bounds.y() && y < bounds.bottom()
}

fn finite(value: f64) -> Result<f64, ScaleInputError> {
    if value.is_finite() {
        Ok(value)
    } else {
        Err(ScaleInputError::ArithmeticOverflow)
    }
}

/// GTK range/scale key bindings shared with Scrollbar input.
pub(crate) fn key_action(key: ScaleInputKey, control: bool) -> Option<RangeAction> {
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
