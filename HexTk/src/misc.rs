//! Module: hex_toolkit.misc
//! Purpose: Share deprecated Misc alignment/padding with a real vector Arrow body.
//! Created: 2026-10-27
//! Architecture: WidgetClass reads current requisitions; explicit resolved style and
//! allocation feed immutable arrow fills. Native theme discovery stays with callers.
//! Provenance: GTK3.24.52 deprecated/gtkmisc.c and gtkarrow.c, LGPL-2.0-or-later.

use crate::color::ProfiledColor;
use crate::geometry::GdkRectangle;
use crate::signal::{HandlerId, Signal};
use crate::vector_path::{FlattenOptions, PathBuilder, PathCommand, PathFillRule, PathPoint};
use crate::vector_render::VectorFill;
use crate::widget::{WidgetClass, WidgetClassError, WidgetState};
use crate::widget_layout::FrameShadowType;
use crate::widget_layout::{WidgetAxisSize, WidgetLayoutDirection};
use crate::widget_object::WidgetObject;
use std::cell::Cell;
use std::rc::{Rc, Weak};
use std::sync::Arc;

pub const MIN_ARROW_SIZE: i32 = 15;
pub const DEFAULT_ARROW_SCALING: f64 = 0.7;
const CENTER: f64 = 0.5;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ArrowType {
    Up,
    Down,
    Left,
    Right,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ArrowMetrics {
    pub scaling: f64,
    pub border: [i32; 4],
}

impl Default for ArrowMetrics {
    fn default() -> Self {
        Self {
            scaling: DEFAULT_ARROW_SCALING,
            border: [0; 4],
        }
    }
}

#[derive(Debug)]
pub enum MiscError {
    InvalidValue,
    Path(String),
}

impl std::fmt::Display for MiscError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "misc: {self:?}")
    }
}

impl std::error::Error for MiscError {}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MiscValue {
    Fraction(f32),
    Pixels(i32),
}

#[derive(Clone, Copy)]
struct MiscState {
    xalign: f32,
    yalign: f32,
    xpad: i32,
    ypad: i32,
}

#[derive(Clone, Copy)]
struct ArrowState {
    direction: ArrowType,
    shadow: FrameShadowType,
    metrics: ArrowMetrics,
}

struct Inner {
    widget: WidgetState,
    state: Cell<MiscState>,
    arrow: Cell<Option<ArrowState>>,
    changed: Signal<&'static str>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.widget.destroy();
    }
}

struct MiscClass(Weak<Inner>);

impl MiscClass {
    fn measure(&self, horizontal: bool) -> WidgetAxisSize {
        let Some(inner) = self.0.upgrade() else {
            return WidgetAxisSize {
                minimum: 0,
                natural: 0,
            };
        };
        let state = inner.state.get();
        let padding = if horizontal { state.xpad } else { state.ypad };
        let arrow = inner.arrow.get();
        let base = if arrow.is_some() { MIN_ARROW_SIZE } else { 0 };
        let border = arrow.map_or(0, |arrow| {
            let (first, second) = if horizontal { (1, 3) } else { (0, 2) };
            arrow.metrics.border[first].saturating_add(arrow.metrics.border[second])
        });
        let size = base
            .saturating_add(padding.saturating_mul(2))
            .saturating_add(border);
        WidgetAxisSize {
            minimum: size,
            natural: size,
        }
    }
}

impl WidgetClass for MiscClass {
    fn draw_checked(&self, draw: &crate::widget::WidgetDraw) -> Result<bool, WidgetClassError> {
        let Some(inner) = self.0.upgrade().filter(|i| i.arrow.get().is_some()) else {
            return Ok(false);
        };
        let arrow = Arrow { misc: Misc(inner) };
        let style = draw
            .widget
            .get_style_context()
            .map_err(|e| WidgetClassError::Style(Box::new(e)))?
            .capture()
            .map_err(|e| WidgetClassError::Drawing(Box::new(e)))?;
        if let Some(fill) = arrow
            .paint(
                draw.widget.allocation(),
                style.computed().color,
                FlattenOptions::default(),
            )
            .map_err(|e| WidgetClassError::Drawing(Box::new(e)))?
        {
            draw.context
                .paint_vector_fills(&[fill.unclipped()])
                .map_err(|e| WidgetClassError::Drawing(Box::new(e)))?;
        }
        Ok(false)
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
        rectangle: GdkRectangle,
        _baseline: i32,
    ) -> Result<(), WidgetClassError> {
        widget.set_allocation(rectangle)?;
        Ok(())
    }
}

#[derive(Clone)]
pub struct Misc(Rc<Inner>);

impl Default for Misc {
    fn default() -> Self {
        Self::new()
    }
}

impl WidgetObject for Misc {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }
}

impl Misc {
    pub fn new() -> Self {
        Self(Rc::new_cyclic(|weak| Inner {
            widget: WidgetState::with_builtin_class(
                Rc::new(MiscClass(weak.clone())),
                "GtkMisc",
                "widget",
            ),
            state: Cell::new(MiscState {
                xalign: 0.5,
                yalign: 0.5,
                xpad: 0,
                ypad: 0,
            }),
            arrow: Cell::new(None),
            changed: Signal::new(),
        }))
    }

    pub fn widget(&self) -> WidgetState {
        self.0.widget.clone()
    }

    pub fn get_alignment(&self) -> (f32, f32) {
        let state = self.0.state.get();
        (state.xalign, state.yalign)
    }

    pub fn get_padding(&self) -> (i32, i32) {
        let state = self.0.state.get();
        (state.xpad, state.ypad)
    }

    // gtk_misc_set_alignment/set_padding and gtk_arrow_set: the changed names notify the
    // widget inside one freeze, and the typed observers at once.
    fn notify(&self, properties: &[&'static str]) {
        let _freeze = self.widget().freeze_notify();
        for property in properties {
            self.widget().notify_property(property);
            self.0.changed.emit(property);
        }
    }

    pub fn set_alignment(&self, xalign: f32, yalign: f32) -> Result<(), MiscError> {
        // Terminal destroy: a destroyed misc keeps its last alignment and padding.
        if self.widget().is_destroyed() {
            return Err(MiscError::InvalidValue);
        }
        if !xalign.is_finite() || !yalign.is_finite() {
            return Err(MiscError::InvalidValue);
        }
        let mut state = self.0.state.get();
        let xalign = xalign.clamp(0.0, 1.0);
        let yalign = yalign.clamp(0.0, 1.0);
        let mut properties = Vec::new();
        if state.xalign != xalign {
            state.xalign = xalign;
            properties.push("xalign");
        }
        if state.yalign != yalign {
            state.yalign = yalign;
            properties.push("yalign");
        }
        self.0.state.set(state);
        self.notify(&properties);
        Ok(())
    }

    // GTK compares the clamped gint request before storing its unsigned-16-bit
    // representation, so repeated oversized requests still publish notifications.
    pub fn set_padding(&self, xpad: i32, ypad: i32) {
        if self.widget().is_destroyed() {
            return;
        }
        let mut state = self.0.state.get();
        let xpad = xpad.max(0);
        let ypad = ypad.max(0);
        let mut properties = Vec::new();
        if state.xpad != xpad {
            state.xpad = i32::from(xpad as u16);
            properties.push("xpad");
        }
        if state.ypad != ypad {
            state.ypad = i32::from(ypad as u16);
            properties.push("ypad");
        }
        self.0.state.set(state);
        self.notify(&properties);
    }

    pub fn get_property(&self, name: &str) -> Result<MiscValue, MiscError> {
        let state = self.0.state.get();
        match name {
            "xalign" => Ok(MiscValue::Fraction(state.xalign)),
            "yalign" => Ok(MiscValue::Fraction(state.yalign)),
            "xpad" => Ok(MiscValue::Pixels(state.xpad)),
            "ypad" => Ok(MiscValue::Pixels(state.ypad)),
            _ => Err(MiscError::InvalidValue),
        }
    }

    /// One GObject property write: without explicit notify it notifies on every write, even an
    /// equal one or an out-of-range alignment GObject refuses (which changes nothing).
    pub fn set_property(&self, name: &str, value: MiscValue) -> Result<(), MiscError> {
        if self.widget().is_destroyed() {
            return Err(MiscError::InvalidValue);
        }
        let state = self.0.state.get();
        let _freeze = self.widget().freeze_notify();
        let out_of_range = |value: f32| !(0.0..=1.0).contains(&value);
        let (property, result) = match (name, value) {
            ("xalign", MiscValue::Fraction(value)) if out_of_range(value) => {
                ("xalign", Err(MiscError::InvalidValue))
            }
            ("yalign", MiscValue::Fraction(value)) if out_of_range(value) => {
                ("yalign", Err(MiscError::InvalidValue))
            }
            ("xalign", MiscValue::Fraction(value)) => {
                ("xalign", self.set_alignment(value, state.yalign))
            }
            ("yalign", MiscValue::Fraction(value)) => {
                ("yalign", self.set_alignment(state.xalign, value))
            }
            ("xpad", MiscValue::Pixels(value)) => ("xpad", Ok(self.set_padding(value, state.ypad))),
            ("ypad", MiscValue::Pixels(value)) => ("ypad", Ok(self.set_padding(state.xpad, value))),
            _ => return Err(MiscError::InvalidValue),
        };
        self.widget().notify_property(property);
        result
    }

    /// Receives the name of each changed property, including Arrow properties.
    pub fn connect_changed(&self, callback: impl Fn(&&'static str) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.0.changed.disconnect(handler)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ArrowValue {
    Direction(ArrowType),
    Shadow(FrameShadowType),
}

#[derive(Clone)]
pub struct Arrow {
    misc: Misc,
}

impl WidgetObject for Arrow {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }
}

impl Arrow {
    pub fn new(direction: ArrowType, shadow: FrameShadowType) -> Self {
        let misc = Misc::new();
        misc.widget().set_constructed_type("GtkArrow", "widget");
        misc.0.arrow.set(Some(ArrowState {
            direction,
            shadow,
            metrics: ArrowMetrics::default(),
        }));
        Self { misc }
    }

    pub fn misc(&self) -> Misc {
        self.misc.clone()
    }

    pub fn widget(&self) -> WidgetState {
        self.misc.widget()
    }

    fn state(&self) -> ArrowState {
        self.misc.0.arrow.get().expect("arrow state")
    }

    pub fn arrow_type(&self) -> ArrowType {
        self.state().direction
    }

    pub fn shadow_type(&self) -> FrameShadowType {
        self.state().shadow
    }

    pub fn set(&self, direction: ArrowType, shadow: FrameShadowType) {
        if self.widget().is_destroyed() {
            return;
        }
        let mut arrow = self.state();
        let mut properties = Vec::new();
        if arrow.direction != direction {
            arrow.direction = direction;
            properties.push("arrow-type");
        }
        if arrow.shadow != shadow {
            arrow.shadow = shadow;
            properties.push("shadow-type");
        }
        self.misc.0.arrow.set(Some(arrow));
        self.misc.notify(&properties);
    }

    pub fn get_property(&self, name: &str) -> Result<ArrowValue, MiscError> {
        match name {
            "arrow-type" => Ok(ArrowValue::Direction(self.arrow_type())),
            "shadow-type" => Ok(ArrowValue::Shadow(self.shadow_type())),
            _ => Err(MiscError::InvalidValue),
        }
    }

    /// One GObject property write; arrow-type and shadow-type notify on every write.
    pub fn set_property(&self, name: &str, value: ArrowValue) -> Result<(), MiscError> {
        if self.widget().is_destroyed() {
            return Err(MiscError::InvalidValue);
        }
        let _freeze = self.widget().freeze_notify();
        let property = match (name, value) {
            ("arrow-type", ArrowValue::Direction(value)) => {
                self.set(value, self.shadow_type());
                "arrow-type"
            }
            ("shadow-type", ArrowValue::Shadow(value)) => {
                self.set(self.arrow_type(), value);
                "shadow-type"
            }
            _ => return Err(MiscError::InvalidValue),
        };
        self.widget().notify_property(property);
        Ok(())
    }

    pub fn set_metrics(&self, metrics: ArrowMetrics) -> Result<(), MiscError> {
        if !metrics.scaling.is_finite()
            || !(0.0..=1.0).contains(&metrics.scaling)
            || metrics.border.iter().any(|value| *value < 0)
        {
            return Err(MiscError::InvalidValue);
        }
        let mut arrow = self.state();
        if arrow.metrics != metrics {
            arrow.metrics = metrics;
            self.misc.0.arrow.set(Some(arrow));
            // arrow-scaling is a style property: typed observers only, no GObject notify.
            self.misc.0.changed.emit(&"arrow-scaling");
        }
        Ok(())
    }

    /// Builds the GtkArrow triangle inside allocation minus padding and style border;
    /// returns None for ArrowType::None or an empty content box.
    pub fn paint(
        &self,
        allocation: GdkRectangle,
        color: ProfiledColor,
        flatten: FlattenOptions,
    ) -> Result<Option<VectorFill>, MiscError> {
        if allocation.width < 0 || allocation.height < 0 {
            return Err(MiscError::InvalidValue);
        }
        let arrow = self.state();
        let state = self.misc.0.state.get();
        let border = arrow.metrics.border.map(i64::from);
        let left = i64::from(state.xpad) + border[3];
        let top = i64::from(state.ypad) + border[0];
        let width = i64::from(allocation.width) - left - i64::from(state.xpad) - border[1];
        let height = i64::from(allocation.height) - top - i64::from(state.ypad) - border[2];
        if width <= 0 || height <= 0 {
            return Ok(None);
        }
        let extent = (width.min(height) as f64 * arrow.metrics.scaling).trunc();
        if extent <= 0.0 {
            return Ok(None);
        }
        let rtl = self.widget().direction() == WidgetLayoutDirection::RightToLeft;
        let xalign = if rtl {
            1.0 - state.xalign
        } else {
            state.xalign
        };
        let direction = match (rtl, arrow.direction) {
            (true, ArrowType::Left) => ArrowType::Right,
            (true, ArrowType::Right) => ArrowType::Left,
            (_, direction) => direction,
        };
        let x = f64::from(allocation.x) + left as f64 + (width as f64 - extent) * f64::from(xalign);
        let y = f64::from(allocation.y)
            + top as f64
            + (height as f64 - extent) * f64::from(state.yalign);
        let points = match direction {
            ArrowType::Up => [
                (x, y + extent),
                (x + extent * CENTER, y),
                (x + extent, y + extent),
            ],
            ArrowType::Down => [(x, y), (x + extent, y), (x + extent * CENTER, y + extent)],
            ArrowType::Left => [
                (x + extent, y),
                (x + extent, y + extent),
                (x, y + extent * CENTER),
            ],
            ArrowType::Right => [(x, y), (x + extent, y + extent * CENTER), (x, y + extent)],
            ArrowType::None => return Ok(None),
        };
        let path_error = |error: &dyn std::fmt::Display| MiscError::Path(error.to_string());
        let mut path = PathBuilder::new();
        for (index, (x, y)) in points.into_iter().enumerate() {
            let point = PathPoint::new(x, y).map_err(|error| path_error(&error))?;
            let command = if index == 0 {
                PathCommand::Move(point)
            } else {
                PathCommand::Line(point)
            };
            path.push(command).map_err(|error| path_error(&error))?;
        }
        path.push(PathCommand::Close)
            .map_err(|error| path_error(&error))?;
        let path = path
            .snapshot()
            .flatten(flatten)
            .map_err(|error| path_error(&error))?;
        Ok(Some(VectorFill {
            path: Arc::new(path),
            color,
            rule: PathFillRule::NonZero,
        }))
    }
}
