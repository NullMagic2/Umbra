//! Module: hex_toolkit::magnifier
//! Purpose: Own GtkMagnifier, a widget that paints another widget enlarged around a point.
//! Created: 2026-11-12
//! Architecture: The inspected widget is drawn through its own draw path into the magnifier's
//! draw context under a scale-and-translate transform; inspected redraws and allocations queue
//! the magnifier. Text widgets show it in a Popover while a touch handle is dragged.
//! Provenance: GTK 3.24.52 gtk/gtkmagnifier.c, Carlos Garnacho and GTK contributors,
//! LGPL-2.1-or-later. Independently translated into safe Rust; no upstream C is retained.

use crate::geometry::PixelRect;
use crate::signal::HandlerId;
use crate::vector_transform::VectorTransform;
use crate::widget::{WeakWidgetState, WidgetClass, WidgetClassError, WidgetDraw, WidgetState};
use crate::widget_layout::WidgetAxisSize;
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

/// GtkMagnifier:magnification default.
pub const DEFAULT_MAGNIFICATION: f64 = 1.0;

const HALF: f64 = 2.0;

const EMPTY_REQUEST: WidgetAxisSize = WidgetAxisSize {
    minimum: 0,
    natural: 0,
};

#[derive(Debug)]
pub enum MagnifierError {
    Widget(crate::widget::WidgetError),
    InvalidMagnification,
}

struct Inspected {
    widget: WeakWidgetState,
    handlers: [HandlerId; 2],
}

struct Inner {
    widget: WidgetState,
    inspected: RefCell<Option<Inspected>>,
    magnification: Cell<f64>,
    resize: Cell<bool>,
    coords: Cell<(f64, f64)>,
    drawing: Cell<bool>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(inspected) = self.inspected.get_mut().take() {
            disconnect_inspected(inspected);
        }
    }
}

fn disconnect_inspected(inspected: Inspected) {
    if let Some(widget) = inspected.widget.upgrade() {
        let [draw, allocate] = inspected.handlers;
        widget.disconnect_frame_handler(draw);
        widget.disconnect_size_allocate(allocate);
    }
}

#[derive(Clone)]
pub struct Magnifier(Rc<Inner>);

impl crate::widget_object::WidgetObject for Magnifier {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }
}

impl Magnifier {
    /// _gtk_magnifier_new: a windowless widget inspecting the given widget at magnification one.
    pub fn new(inspected: &WidgetState) -> Result<Self, MagnifierError> {
        let magnifier = Self(Rc::new_cyclic(|weak: &Weak<Inner>| Inner {
            widget: WidgetState::with_builtin_class(
                Rc::new(MagnifierClass(weak.clone())),
                "GtkMagnifier",
                "magnifier",
            ),
            inspected: RefCell::new(None),
            magnification: Cell::new(DEFAULT_MAGNIFICATION),
            resize: Cell::new(false),
            coords: Cell::new((0.0, 0.0)),
            drawing: Cell::new(false),
        }));
        let widget = magnifier.widget();
        widget.set_has_window(false).map_err(|_| {
            MagnifierError::Widget(crate::widget::WidgetError::HierarchyUnavailable)
        })?;
        let body = Rc::downgrade(&magnifier.0);
        widget
            .set_owned_body_capture(move || {
                body.upgrade()
                    .map(|inner| crate::widget_object::OwnedWidget::new(Magnifier(inner)))
            })
            .map_err(MagnifierError::Widget)?;
        magnifier.set_inspected(Some(inspected))?;
        Ok(magnifier)
    }

    pub fn widget(&self) -> WidgetState {
        self.0.widget.clone()
    }

    pub fn get_inspected(&self) -> Option<WidgetState> {
        self.0
            .inspected
            .borrow()
            .as_ref()
            .and_then(|inspected| inspected.widget.upgrade())
    }

    /// Inspected draws queue a magnifier redraw; inspected allocations queue a resize while
    /// the magnifier sizes itself from the inspected widget.
    pub fn set_inspected(&self, inspected: Option<&WidgetState>) -> Result<(), MagnifierError> {
        if let Some(previous) = self.0.inspected.borrow_mut().take() {
            disconnect_inspected(previous);
        }
        let Some(inspected) = inspected else {
            return Ok(());
        };
        let weak = Rc::downgrade(&self.0);
        let draw = inspected
            .connect_draw(move |_| {
                if let Some(inner) = weak.upgrade().filter(|inner| !inner.drawing.get()) {
                    let _ = inner.widget.queue_draw();
                }
                false
            })
            .map_err(MagnifierError::Widget)?;
        let weak = Rc::downgrade(&self.0);
        let allocate = inspected
            .connect_size_allocate(move |_| {
                if let Some(inner) = weak.upgrade().filter(|inner| inner.resize.get()) {
                    let _ = inner.widget.queue_resize();
                }
            })
            .map_err(MagnifierError::Widget)?;
        self.0.inspected.replace(Some(Inspected {
            widget: inspected.downgrade(),
            handlers: [draw, allocate],
        }));
        Ok(())
    }

    /// _gtk_magnifier_set_coords: the inspected point, in its own coordinates, at the center.
    pub fn set_coords(&self, x: f64, y: f64) -> Result<(), MagnifierError> {
        if self.0.coords.replace((x, y)) == (x, y) {
            return Ok(());
        }
        if self.0.widget.is_visible() {
            self.0.widget.queue_draw().map_err(MagnifierError::Widget)?;
        }
        Ok(())
    }

    pub fn get_coords(&self) -> (f64, f64) {
        self.0.coords.get()
    }

    pub fn get_magnification(&self) -> f64 {
        self.0.magnification.get()
    }

    pub fn set_magnification(&self, magnification: f64) -> Result<(), MagnifierError> {
        if !magnification.is_finite() || magnification <= 0.0 {
            return Err(MagnifierError::InvalidMagnification);
        }
        if self.0.magnification.replace(magnification) == magnification {
            return Ok(());
        }
        if self.0.resize.get() {
            self.0
                .widget
                .queue_resize()
                .map_err(MagnifierError::Widget)?;
        }
        Ok(())
    }

    pub fn get_resize(&self) -> bool {
        self.0.resize.get()
    }

    pub fn set_resize(&self, resize: bool) -> Result<(), MagnifierError> {
        if self.0.resize.replace(resize) != resize {
            self.0
                .widget
                .queue_resize()
                .map_err(MagnifierError::Widget)?;
        }
        Ok(())
    }

    // _gtk_magnifier_draw: the inspected widget scaled about the clamped point, which lands at
    // the magnifier center unless the magnifier sizes itself.
    fn draw(&self, draw: &WidgetDraw) -> Result<bool, WidgetClassError> {
        let Some(inspected) = self.get_inspected() else {
            return Ok(false);
        };
        if !inspected.is_visible() || self.0.drawing.get() {
            return Ok(false);
        }
        let own = self.0.widget.allocation();
        let target = inspected.allocation();
        let magnification = self.0.magnification.get();
        let (x, y) = self.0.coords.get();
        let x = x.clamp(0.0, f64::from(target.width.max(0)));
        let y = y.clamp(0.0, f64::from(target.height.max(0)));
        let (mut center_x, mut center_y) = (f64::from(own.x), f64::from(own.y));
        if !self.0.resize.get() {
            center_x += f64::from(own.width) / HALF;
            center_y += f64::from(own.height) / HALF;
        }
        let transform_error = |_| WidgetClassError::InvalidRequest;
        let transform =
            VectorTransform::translation(-(f64::from(target.x) + x), -(f64::from(target.y) + y))
                .and_then(|step| step.then(VectorTransform::scaling(magnification, magnification)?))
                .and_then(|step| step.then(VectorTransform::translation(center_x, center_y)?))
                .map_err(transform_error)?;
        let own_rect = PixelRect::new(
            i64::from(own.x),
            i64::from(own.y),
            own.width.max(0) as u32,
            own.height.max(0) as u32,
        )
        .map_err(|_| WidgetClassError::InvalidRequest)?;
        let Some(visible) = draw.context.clip.intersection(own_rect) else {
            return Ok(true);
        };
        let clip = transform
            .inverse()
            .and_then(|inverse| inverse.pixel_bounds(visible))
            .map_err(transform_error)?;
        let mut context = draw
            .context
            .clone()
            .with_transform(transform)
            .map_err(transform_error)?;
        context.clip = clip;
        self.0.drawing.set(true);
        let result = inspected.draw(&context);
        self.0.drawing.set(false);
        result?;
        Ok(true)
    }

    // The magnified inspected allocation while resizing, otherwise no request of its own.
    fn measure(&self, horizontal: bool) -> WidgetAxisSize {
        let size = match self.get_inspected().filter(|_| self.0.resize.get()) {
            Some(inspected) => {
                let allocation = inspected.allocation();
                let extent = if horizontal {
                    allocation.width
                } else {
                    allocation.height
                };
                (f64::from(extent.max(0)) * self.0.magnification.get()).min(f64::from(i32::MAX))
                    as i32
            }
            None => 0,
        };
        WidgetAxisSize {
            minimum: size,
            natural: size,
        }
    }
}

struct MagnifierClass(Weak<Inner>);

impl MagnifierClass {
    fn magnifier(&self) -> Option<Magnifier> {
        self.0.upgrade().map(Magnifier)
    }
}

impl WidgetClass for MagnifierClass {
    fn get_preferred_width(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.magnifier()
            .map_or(EMPTY_REQUEST, |magnifier| magnifier.measure(true))
    }

    fn get_preferred_height(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.magnifier()
            .map_or(EMPTY_REQUEST, |magnifier| magnifier.measure(false))
    }

    fn draw_checked(&self, draw: &WidgetDraw) -> Result<bool, WidgetClassError> {
        match self.magnifier() {
            Some(magnifier) => magnifier.draw(draw),
            None => Ok(false),
        }
    }
}
