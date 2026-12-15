//! Module: hex_toolkit.alignment
//! Purpose: Own one aligned child and consume padding/fill in measured allocation.
//! Created: 2026-10-25
//! Architecture: WidgetClass forwards measurement and allocation into the actual
//! child body and propagates actual drawing. Shared native container mapping
//! includes its owned child; inherited frame services consume layout and damage requests.
//! Provenance: GTK 3.24.52 deprecated/gtkalignment.c, LGPL-2.0-or-later.

use crate::geometry::GdkRectangle;
use crate::identity::OwnerId;
use crate::signal::{HandlerId, Signal};
use crate::widget::{
    WidgetChange, WidgetClass, WidgetClassError, WidgetError, WidgetParentError, WidgetState,
};
use crate::widget_layout::{
    WidgetAxisSize, WidgetBaselines, WidgetLayoutAxis, WidgetLayoutDirection, WidgetRequestMode,
};
use crate::widget_object::{OwnedWidget, WidgetObject};
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

const ALIGNMENT_PROPERTIES: [&str; 4] = ["xalign", "yalign", "xscale", "yscale"];
const PADDING_PROPERTIES: [&str; 4] = [
    "top-padding",
    "bottom-padding",
    "left-padding",
    "right-padding",
];
const NO_BASELINE: WidgetBaselines = WidgetBaselines {
    minimum: -1,
    natural: -1,
};

#[derive(Debug)]
pub enum AlignmentError {
    Widget(WidgetError),
    Class(WidgetClassError),
    Parent(WidgetParentError),
    InvalidPolicy,
    InvalidProperty,
    Overflow,
}

impl std::fmt::Display for AlignmentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "alignment: {self:?}")
    }
}

impl std::error::Error for AlignmentError {}

impl From<WidgetError> for AlignmentError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<WidgetClassError> for AlignmentError {
    fn from(error: WidgetClassError) -> Self {
        Self::Class(error)
    }
}

impl From<WidgetParentError> for AlignmentError {
    fn from(error: WidgetParentError) -> Self {
        Self::Parent(error)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AlignmentValue {
    Fraction(f32),
    Padding(u32),
}

struct Child {
    object: OwnedWidget,
    handler: HandlerId,
}

struct State {
    values: [f32; 4],
    padding: [u32; 4],
    border: u16,
    child: Option<Child>,
}

struct Inner {
    widget: WidgetState,
    owner: OwnerId,
    state: RefCell<State>,
    destroyed: Cell<Option<HandlerId>>,
    changed: Signal<&'static str>,
    error: RefCell<Option<AlignmentError>>,
}

impl Inner {
    fn release(&self, child: Child, destroy: bool) {
        let widget = child.object.widget_state();
        widget.disconnect_changed(child.handler);
        widget.release_container_parent(self.owner);
        if destroy {
            widget.destroy();
        }
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(id) = self.destroyed.take() {
            self.widget.disconnect_changed(id);
        }
        if let Some(child) = self.state.get_mut().child.take() {
            self.release(child, true);
        }
        self.widget.destroy();
    }
}

struct AlignmentClass(Weak<Inner>);

impl AlignmentClass {
    /// Runs a layout step, storing its error for take_source_error and returning fallback.
    fn run<T>(&self, fallback: T, step: impl FnOnce(&Alignment) -> Result<T, AlignmentError>) -> T {
        let Some(inner) = self.0.upgrade() else {
            return fallback;
        };
        let alignment = Alignment(inner);
        step(&alignment).unwrap_or_else(|error| {
            alignment.0.error.replace(Some(error));
            fallback
        })
    }

    fn measure(&self, axis: WidgetLayoutAxis, for_size: i32) -> WidgetAxisSize {
        let failed = WidgetAxisSize {
            minimum: -1,
            natural: -1,
        };
        self.run(failed, |alignment| alignment.measure(axis, for_size))
    }
}

impl WidgetClass for AlignmentClass {
    fn can_draw_directly(&self) -> bool {
        true
    }

    fn map<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(widget.map_container_default())
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(widget.unmap_container_default())
    }

    fn get_request_mode(&self, _widget: &WidgetState) -> WidgetRequestMode {
        self.run(WidgetRequestMode::ConstantSize, Alignment::request_mode)
    }

    fn get_preferred_width(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal, -1)
    }

    fn get_preferred_height(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical, -1)
    }

    fn get_preferred_width_for_height(&self, _widget: &WidgetState, height: i32) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal, height)
    }

    fn get_preferred_height_for_width(&self, _widget: &WidgetState, width: i32) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical, width)
    }

    fn has_baseline_support(&self, _widget: &WidgetState) -> bool {
        true
    }

    fn get_preferred_height_and_baseline_for_width(
        &self,
        _widget: &WidgetState,
        width: i32,
    ) -> (WidgetAxisSize, WidgetBaselines) {
        let failed = WidgetAxisSize {
            minimum: -1,
            natural: -1,
        };
        self.run((failed, NO_BASELINE), |alignment| {
            alignment.measure_with_baseline(WidgetLayoutAxis::Vertical, width)
        })
    }

    fn draw(&self, draw: &crate::widget::WidgetDraw) -> bool {
        self.run(false, |alignment| {
            alignment.draw_child(draw)?;
            Ok(false)
        })
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        rectangle: GdkRectangle,
        baseline: i32,
    ) -> Result<(), WidgetClassError> {
        let inner = self.0.upgrade().ok_or(WidgetClassError::StaleOperation)?;
        let alignment = Alignment(inner);
        widget.set_allocation(rectangle)?;
        alignment.allocate(rectangle, baseline).map_err(|error| {
            alignment.0.error.replace(Some(error));
            WidgetClassError::InvalidRequest
        })
    }
}

#[derive(Clone)]
pub struct Alignment(Rc<Inner>);

impl WidgetObject for Alignment {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn remove_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildRemovalError> {
        use crate::widget_object::WidgetChildRemovalError;
        if !self.child().is_some_and(|entry| {
            entry
                .widget_state()
                .shares_state_with(&child.widget_state())
        }) {
            return Err(WidgetChildRemovalError::NotChild);
        }
        self.set_child(None).map_err(WidgetChildRemovalError::class)
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        Ok(self.child().into_iter().collect())
    }
}

impl Alignment {
    pub fn new(xalign: f32, yalign: f32, xscale: f32, yscale: f32) -> Result<Self, AlignmentError> {
        let values = validated([xalign, yalign, xscale, yscale])?;
        let alignment = Self(Rc::new_cyclic(|weak| Inner {
            widget: WidgetState::with_builtin_class(
                Rc::new(AlignmentClass(weak.clone())),
                "GtkAlignment",
                "widget",
            ),
            owner: OwnerId::new(),
            state: RefCell::new(State {
                values,
                padding: [0; 4],
                border: 0,
                child: None,
            }),
            destroyed: Cell::new(None),
            changed: Signal::new(),
            error: RefCell::new(None),
        }));
        let body_source = Rc::downgrade(&alignment.0);
        alignment
            .widget()
            .set_owned_body_capture(move || {
                body_source
                    .upgrade()
                    .map(|inner| OwnedWidget::new(Alignment(inner)))
            })
            .expect("fresh alignment body capture");
        let weak = Rc::downgrade(&alignment.0);
        let handler = alignment.widget().connect_changed(move |event| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            if !matches!(event, WidgetChange::Destroyed) {
                return;
            }
            let child = inner.state.borrow_mut().child.take();
            if let Some(child) = child {
                inner.release(child, true);
            }
        })?;
        alignment.0.destroyed.set(Some(handler));
        Ok(alignment)
    }

    pub fn widget(&self) -> WidgetState {
        self.0.widget.clone()
    }

    pub fn child(&self) -> Option<OwnedWidget> {
        self.0
            .state
            .borrow()
            .child
            .as_ref()
            .filter(|child| !child.object.widget_state().is_destroyed())
            .map(|child| child.object.clone())
    }

    pub fn set_child(&self, object: Option<OwnedWidget>) -> Result<(), AlignmentError> {
        if match (self.child(), &object) {
            (None, None) => true,
            (Some(old), Some(new)) => old.widget_state().shares_state_with(&new.widget_state()),
            _ => false,
        } {
            return Ok(());
        }
        let previous = self.child();
        if let Some(child) = &object {
            if child.widget_state().has_container_parent() {
                return Err(AlignmentError::Widget(WidgetError::AlreadyParented));
            }
        }
        let removed_transition = previous
            .as_ref()
            .map(|child| child.widget_state().prepare_parent_transition(None))
            .transpose()?;
        let added_transition = object
            .as_ref()
            .map(|child| {
                child
                    .widget_state()
                    .prepare_parent_transition(Some(&self.widget()))
            })
            .transpose()?;
        let replacement = match &object {
            Some(object) => Some(self.adopt(object)?),
            None => None,
        };
        let retired = std::mem::replace(&mut self.0.state.borrow_mut().child, replacement);
        if let Some(child) = retired {
            self.0.release(child, false);
        }
        if let Some(transition) = removed_transition {
            transition.publish_now()?;
        }
        drop(previous);
        if let Some(transition) = added_transition {
            transition.publish_now()?;
        }
        self.widget().queue_resize()?;
        self.widget().queue_draw()?;
        Ok(())
    }

    fn adopt(&self, object: &OwnedWidget) -> Result<Child, AlignmentError> {
        let widget = object.widget_state();
        widget.claim_container_parent(self.0.owner, &self.widget())?;
        let weak = Rc::downgrade(&self.0);
        let observed = widget.downgrade();
        let handler = widget.connect_changed(move |event| {
            if !matches!(event, WidgetChange::Destroyed) {
                return;
            }
            let (Some(inner), Some(widget)) = (weak.upgrade(), observed.upgrade()) else {
                return;
            };
            let retired = {
                let mut state = inner.state.borrow_mut();
                let current = state
                    .child
                    .as_ref()
                    .is_some_and(|child| child.object.widget_state().shares_state_with(&widget));
                if current { state.child.take() } else { None }
            };
            if let Some(child) = retired {
                inner.release(child, false);
            }
        });
        match handler {
            Ok(handler) => Ok(Child {
                object: object.clone(),
                handler,
            }),
            Err(error) => {
                widget.release_container_parent(self.0.owner);
                Err(error.into())
            }
        }
    }

    pub fn set(
        &self,
        xalign: f32,
        yalign: f32,
        xscale: f32,
        yscale: f32,
    ) -> Result<(), AlignmentError> {
        if self.widget().is_destroyed() {
            return Err(WidgetError::Destroyed.into());
        }
        let values = validated([xalign, yalign, xscale, yscale])?;
        let previous = std::mem::replace(&mut self.0.state.borrow_mut().values, values);
        if previous == values {
            return Ok(());
        }
        self.notify_changed(&ALIGNMENT_PROPERTIES, |index| {
            previous[index] != values[index]
        });
        self.invalidate_policy()
    }

    pub fn get_padding(&self) -> [u32; 4] {
        self.0.state.borrow().padding
    }

    pub fn set_padding(
        &self,
        top: u32,
        bottom: u32,
        left: u32,
        right: u32,
    ) -> Result<(), AlignmentError> {
        if self.widget().is_destroyed() {
            return Err(WidgetError::Destroyed.into());
        }
        let padding = [top, bottom, left, right];
        let previous = std::mem::replace(&mut self.0.state.borrow_mut().padding, padding);
        self.notify_changed(&PADDING_PROPERTIES, |index| {
            previous[index] != padding[index]
        });
        self.invalidate_policy()
    }

    // gtk_alignment_set and set_padding: each changed property notifies the widget inside one
    // freeze (delivered at the thaw), and its typed observers at once.
    fn notify_changed(&self, names: &[&'static str; 4], changed: impl Fn(usize) -> bool) {
        let _freeze = self.widget().freeze_notify();
        for (index, name) in names.iter().enumerate() {
            if changed(index) {
                self.widget().notify_property(name);
                self.0.changed.emit(name);
            }
        }
    }

    fn invalidate_policy(&self) -> Result<(), AlignmentError> {
        if let Some(child) = self.child() {
            child.widget_state().queue_resize()?;
        }
        self.widget().queue_draw()?;
        Ok(())
    }

    pub fn border_width(&self) -> u16 {
        self.0.state.borrow().border
    }

    pub fn set_border_width(&self, border: u16) -> Result<(), AlignmentError> {
        if std::mem::replace(&mut self.0.state.borrow_mut().border, border) == border {
            return Ok(());
        }
        self.widget().notify_property("border-width");
        self.widget().queue_resize()?;
        self.widget().queue_draw()?;
        Ok(())
    }

    pub fn get_property(&self, name: &str) -> Result<AlignmentValue, AlignmentError> {
        let state = self.0.state.borrow();
        if let Some(index) = ALIGNMENT_PROPERTIES.iter().position(|value| *value == name) {
            return Ok(AlignmentValue::Fraction(state.values[index]));
        }
        if let Some(index) = PADDING_PROPERTIES.iter().position(|value| *value == name) {
            return Ok(AlignmentValue::Padding(state.padding[index]));
        }
        Err(AlignmentError::InvalidProperty)
    }

    /// GtkAlignment's properties lack G_PARAM_EXPLICIT_NOTIFY: g_object_set notifies the written
    /// name even when the value is unchanged, merged with the setter's own notifications.
    pub fn set_property(&self, name: &str, value: AlignmentValue) -> Result<(), AlignmentError> {
        if self.widget().is_destroyed() {
            return Err(WidgetError::Destroyed.into());
        }
        let _freeze = self.widget().freeze_notify();
        let result = self.write_property(name, value);
        if result.is_ok() {
            if let Some(name) = ALIGNMENT_PROPERTIES
                .iter()
                .chain(PADDING_PROPERTIES.iter())
                .find(|property| **property == name)
            {
                self.widget().notify_property(name);
            }
        }
        result
    }

    fn write_property(&self, name: &str, value: AlignmentValue) -> Result<(), AlignmentError> {
        match value {
            AlignmentValue::Fraction(value) => {
                let index = ALIGNMENT_PROPERTIES
                    .iter()
                    .position(|property| *property == name)
                    .ok_or(AlignmentError::InvalidProperty)?;
                let mut values = self.0.state.borrow().values;
                values[index] = value;
                self.set(values[0], values[1], values[2], values[3])
            }
            AlignmentValue::Padding(value) => {
                let index = PADDING_PROPERTIES
                    .iter()
                    .position(|property| *property == name)
                    .ok_or(AlignmentError::InvalidProperty)?;
                let mut padding = self.get_padding();
                padding[index] = value;
                self.set_padding(padding[0], padding[1], padding[2], padding[3])
            }
        }
    }

    fn request_mode(&self) -> Result<WidgetRequestMode, AlignmentError> {
        match self.child() {
            Some(child) => Ok(child.widget_state().request_mode()?),
            None => Ok(WidgetRequestMode::ConstantSize),
        }
    }

    fn draw_child(&self, draw: &crate::widget::WidgetDraw) -> Result<(), AlignmentError> {
        if let Some(child) = self.child() {
            if child.widget_state().is_drawable() {
                child.widget_state().draw(&draw.context)?;
            }
        }
        Ok(())
    }

    fn layout_state(&self) -> ([f32; 4], [i64; 4], i64, Option<OwnedWidget>) {
        let state = self.0.state.borrow();
        let values = state.values;
        let padding = state.padding.map(i64::from);
        let border = i64::from(state.border);
        drop(state);
        let child = self
            .child()
            .filter(|child| child.widget_state().is_visible());
        (values, padding, border, child)
    }

    pub fn measure(
        &self,
        axis: WidgetLayoutAxis,
        for_size: i32,
    ) -> Result<WidgetAxisSize, AlignmentError> {
        self.measure_with_baseline(axis, for_size)
            .map(|(size, _)| size)
    }

    fn measure_with_baseline(
        &self,
        axis: WidgetLayoutAxis,
        for_size: i32,
    ) -> Result<(WidgetAxisSize, WidgetBaselines), AlignmentError> {
        if for_size < -1 {
            return Err(AlignmentError::InvalidPolicy);
        }
        let (values, padding, border, child) = self.layout_state();
        let Some(child) = child else {
            let border = to_i32(2 * border)?;
            let size = WidgetAxisSize {
                minimum: border,
                natural: border,
            };
            return Ok((size, NO_BASELINE));
        };
        let widget = child.widget_state();
        let (near, far, other_near, other_far, scale, opposite) = match axis {
            WidgetLayoutAxis::Horizontal => (
                padding[2],
                padding[3],
                padding[0],
                padding[1],
                values[3],
                WidgetLayoutAxis::Vertical,
            ),
            WidgetLayoutAxis::Vertical => (
                padding[0],
                padding[1],
                padding[2],
                padding[3],
                values[2],
                WidgetLayoutAxis::Horizontal,
            ),
        };
        let constraint = if for_size == -1 {
            -1
        } else {
            let minimum = widget.preferred_axis(opposite, -1)?.minimum;
            // GTK subtracts opposite padding here, but not container border.
            let available = i64::from(for_size) - other_near - other_far;
            let constrained = if available > i64::from(minimum) {
                (f64::from(minimum) * (1.0 - f64::from(scale))
                    + available as f64 * f64::from(scale)) as i64
            } else {
                available
            };
            if constrained < -1 {
                return Err(AlignmentError::InvalidPolicy);
            }
            to_i32(constrained)?
        };
        let (size, baselines) = if axis == WidgetLayoutAxis::Vertical {
            widget.preferred_height_and_baseline_for_width(constraint)?
        } else {
            (widget.preferred_axis(axis, constraint)?, NO_BASELINE)
        };
        let extra = near + far + 2 * border;
        let offset = padding[0] + border;
        let adjust_baseline = |baseline: i32| {
            if baseline < 0 {
                Ok(-1)
            } else {
                to_i32(i64::from(baseline) + offset)
            }
        };
        Ok((
            WidgetAxisSize {
                minimum: to_i32(i64::from(size.minimum) + extra)?,
                natural: to_i32(i64::from(size.natural) + extra)?,
            },
            WidgetBaselines {
                minimum: adjust_baseline(baselines.minimum)?,
                natural: adjust_baseline(baselines.natural)?,
            },
        ))
    }

    pub fn allocate(&self, rectangle: GdkRectangle, baseline: i32) -> Result<(), AlignmentError> {
        if rectangle.width < 0 || rectangle.height < 0 || baseline < -1 {
            return Err(AlignmentError::InvalidPolicy);
        }
        let (values, padding, border, child) = self.layout_state();
        let Some(child) = child else {
            return Ok(());
        };
        let widget = child.widget_state();
        let width = (i64::from(rectangle.width) - padding[2] - padding[3] - 2 * border).max(1);
        let height = (i64::from(rectangle.height) - padding[0] - padding[1] - 2 * border).max(1);
        let width = to_i32(width)?;
        let height = to_i32(height)?;
        let (natural_width, natural_height) =
            if widget.request_mode()? == WidgetRequestMode::HeightForWidth {
                let natural = widget.preferred_axis(WidgetLayoutAxis::Horizontal, -1)?;
                let w = width.min(natural.natural);
                let natural = widget.preferred_axis(WidgetLayoutAxis::Vertical, w)?;
                (w, height.min(natural.natural))
            } else {
                let natural = widget.preferred_axis(WidgetLayoutAxis::Vertical, -1)?;
                let h = height.min(natural.natural);
                let natural = widget.preferred_axis(WidgetLayoutAxis::Horizontal, h)?;
                (width.min(natural.natural), h)
            };
        let baseline = if baseline == -1 {
            -1
        } else {
            to_i32(i64::from(baseline) - border - padding[0])?
        };
        let (yscale, yalign) = if baseline != -1 {
            (1.0, 0.0)
        } else {
            (f64::from(values[3]), f64::from(values[1]))
        };
        let child_width = (f64::from(natural_width) * (1.0 - f64::from(values[2]))
            + f64::from(width) * f64::from(values[2])) as i32;
        let child_height =
            (f64::from(natural_height) * (1.0 - yscale) + f64::from(height) * yscale) as i32;
        let rtl = self.widget().direction() == WidgetLayoutDirection::RightToLeft;
        let xalign = if rtl {
            1.0 - f64::from(values[0])
        } else {
            f64::from(values[0])
        };
        let x = (f64::from(rectangle.x)
            + border as f64
            + padding[if rtl { 3 } else { 2 }] as f64
            + xalign * f64::from(width - child_width)) as i64;
        let y = (f64::from(rectangle.y)
            + border as f64
            + padding[0] as f64
            + yalign * f64::from(height - child_height)) as i64;
        let allocation = GdkRectangle {
            x: to_i32(x)?,
            y: to_i32(y)?,
            width: child_width,
            height: child_height,
        };
        widget.size_allocate_with_baseline(allocation, baseline)?;
        Ok(())
    }

    /// Emits the name of each property changed by set, set_padding or set_property.
    pub fn connect_changed(&self, callback: impl Fn(&&'static str) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.changed.disconnect(handler)
    }

    pub fn take_source_error(&self) -> Option<AlignmentError> {
        self.0.error.borrow_mut().take()
    }
}

fn to_i32(value: i64) -> Result<i32, AlignmentError> {
    i32::try_from(value).map_err(|_| AlignmentError::Overflow)
}

fn validated(values: [f32; 4]) -> Result<[f32; 4], AlignmentError> {
    if values.iter().any(|value| !value.is_finite()) {
        return Err(AlignmentError::InvalidPolicy);
    }
    Ok(values.map(|value| value.clamp(0.0, 1.0)))
}
