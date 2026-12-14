//! Module: hex_toolkit.separator
//! Purpose: Own a concrete oriented separator and explicit styled request geometry.
//! Created: 2026-10-06
//! Architecture: A windowless WidgetClass, also retained by menu separators, consumes the shared
//! CSS and vector services; checked extents reject invalid allocations. Advanced CSS gadget
//! effects and accessibility are separate.
//! Provenance: GTK 3.24.52 gtkseparator.c, Peter Mattis, Spencer Kimball, Josh MacDonald and
//! GTK contributors, LGPL-2.0-or-later; independently written Rust preserves orientation
//! no-ops, resize intent and separator style metadata.

use crate::box_layout::{BoxMeasurement, BoxOrientation};
use crate::geometry::{GdkRectangle, PixelRect};
use crate::layout::MAX_PIXEL_COUNT;
use crate::signal::{HandlerId, Signal};
use crate::vector_path::FlattenOptions;
use crate::vector_render::{VectorClipRect, VectorClippedPaintFill, VectorPaint, VectorPaintFill};
use crate::widget::{WidgetClass, WidgetClassError, WidgetError, WidgetState};
use crate::widget_layout::{WidgetAxisSize, WidgetLayoutAxis, WidgetRequestMode};
use crate::widget_object::{OwnedWidget, WidgetObject};
use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::{Rc, Weak};

/// Allocated separator body; no live widget or native resource is retained.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SeparatorGeometry {
    pub orientation: BoxOrientation,
    pub bounds: PixelRect,
}

/// Orientation notification, delivered after the change is committed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SeparatorChange {
    pub orientation: BoxOrientation,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SeparatorError {
    Widget(WidgetError),
    Css(crate::css::CssError),
    /// Allocation is smaller than a supplied gadget minimum.
    BelowMinimum,
    /// Allocated dimensions exceed the signed widget extent policy.
    ExtentLimit,
    Style(String),
    Paint(String),
}

impl fmt::Display for SeparatorError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "separator rejected: {self:?}")
    }
}

impl std::error::Error for SeparatorError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(error) => Some(error),
            Self::Css(error) => Some(error),
            _ => None,
        }
    }
}

impl From<WidgetError> for SeparatorError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

fn style_error(error: impl fmt::Display) -> SeparatorError {
    SeparatorError::Style(error.to_string())
}

fn paint_error(error: impl fmt::Display) -> SeparatorError {
    SeparatorError::Paint(error.to_string())
}

struct Inner {
    widget: WidgetState,
    orientation: Cell<BoxOrientation>,
    class_error: RefCell<Option<SeparatorError>>,
    changed: Signal<SeparatorChange>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.widget.destroy();
    }
}

/// Shared concrete body, accepted by owning Rust containers without GObject.
#[derive(Clone)]
pub struct Separator {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakSeparator {
    inner: Weak<Inner>,
}

impl WeakSeparator {
    pub fn upgrade(&self) -> Option<Separator> {
        self.inner.upgrade().map(|inner| Separator { inner })
    }
}

impl Default for Separator {
    fn default() -> Self {
        Self::new(BoxOrientation::Horizontal)
    }
}

impl WidgetObject for Separator {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }
}

impl Separator {
    pub fn new(orientation: BoxOrientation) -> Self {
        let separator = Self::new_named(orientation, "GtkSeparator");
        separator.set_body(OwnedWidget::new);
        separator
    }

    pub(crate) fn for_menu_item() -> Self {
        let separator = Self::new_named(BoxOrientation::Horizontal, "GtkSeparatorMenuItem");
        separator.set_body(OwnedWidget::new);
        separator
    }

    fn new_named(orientation: BoxOrientation, nominal: &str) -> Self {
        let separator = Self {
            inner: Rc::new_cyclic(|weak: &Weak<Inner>| Inner {
                widget: WidgetState::with_builtin_class(
                    Rc::new(SeparatorWidgetClass(weak.clone())),
                    nominal,
                    "separator",
                ),
                orientation: Cell::new(orientation),
                class_error: RefCell::new(None),
                changed: Signal::new(),
            }),
        };
        separator
            .widget()
            .set_has_window(false)
            .expect("fresh windowless Separator");
        if nominal != "GtkSeparatorMenuItem" {
            separator
                .orientation_style()
                .expect("fixed Separator orientation class");
        }
        separator
    }

    // The base widget resolves its concrete owner through a weak factory to avoid a cycle.
    fn set_body(&self, wrap: impl Fn(Separator) -> OwnedWidget + 'static) {
        let body = self.downgrade();
        self.widget()
            .set_owned_body_capture(move || body.upgrade().map(&wrap))
            .expect("fresh Separator body");
    }

    pub fn widget(&self) -> WidgetState {
        self.inner.widget.clone()
    }

    pub fn downgrade(&self) -> WeakSeparator {
        WeakSeparator {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn orientation(&self) -> BoxOrientation {
        self.inner.orientation.get()
    }

    pub fn set_orientation(&self, orientation: BoxOrientation) -> Result<(), SeparatorError> {
        // Terminal destroy: a destroyed separator keeps its orientation.
        self.widget().ensure_live()?;
        if self.orientation() == orientation {
            return Ok(());
        }
        self.inner.orientation.set(orientation);
        self.orientation_style()?;
        self.widget().queue_resize()?;
        self.widget().notify_property("orientation");
        self.inner.changed.emit(&SeparatorChange { orientation });
        Ok(())
    }

    /// Allocate the full gadget rectangle from caller-resolved CSS requests.
    pub fn geometry(
        &self,
        bounds: PixelRect,
        requests: BoxMeasurement,
    ) -> Result<SeparatorGeometry, SeparatorError> {
        if bounds.width() > MAX_PIXEL_COUNT || bounds.height() > MAX_PIXEL_COUNT {
            return Err(SeparatorError::ExtentLimit);
        }
        if bounds.width() < requests.horizontal.minimum()
            || bounds.height() < requests.vertical.minimum()
        {
            return Err(SeparatorError::BelowMinimum);
        }
        Ok(SeparatorGeometry {
            orientation: self.orientation(),
            bounds,
        })
    }

    /// Observe orientation changes; use a weak self-reference to avoid capture cycles.
    pub fn connect_changed(
        &self,
        callback: impl Fn(&SeparatorChange) + 'static,
    ) -> Result<HandlerId, SeparatorError> {
        if self.widget().is_destroyed() {
            return Err(SeparatorError::Widget(WidgetError::Destroyed));
        }
        Ok(self.inner.changed.connect(callback))
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.inner.changed.disconnect(handler)
    }

    pub fn take_class_error(&self) -> Option<SeparatorError> {
        self.inner.class_error.borrow_mut().take()
    }

    fn orientation_style(&self) -> Result<(), SeparatorError> {
        let context = self.widget().get_style_context().map_err(style_error)?;
        let (old, new) = match self.orientation() {
            BoxOrientation::Horizontal => ("vertical", "horizontal"),
            BoxOrientation::Vertical => ("horizontal", "vertical"),
        };
        context.remove_class(old);
        context.add_class(new).map_err(style_error)?;
        Ok(())
    }

    pub(crate) fn styled_request(
        &self,
        axis: WidgetLayoutAxis,
    ) -> Result<WidgetAxisSize, SeparatorError> {
        let context = self.widget().get_style_context().map_err(style_error)?;
        let capture = context.capture().map_err(style_error)?;
        let style = capture.computed();
        let (minimum, padding, margin) = match axis {
            WidgetLayoutAxis::Horizontal => (
                style.minimum_width,
                [style.padding.left, style.padding.right],
                [style.margin.left, style.margin.right],
            ),
            WidgetLayoutAxis::Vertical => (
                style.minimum_height,
                [style.padding.top, style.padding.bottom],
                [style.margin.top, style.margin.bottom],
            ),
        };
        let size = [style.border_width, style.border_width]
            .into_iter()
            .chain(padding)
            .map(i64::from)
            .chain(margin.map(i64::from))
            .fold(i64::from(minimum), |sum, extra| sum + extra)
            .max(0);
        let size = u32::try_from(size)
            .ok()
            .filter(|size| *size <= MAX_PIXEL_COUNT)
            .ok_or(SeparatorError::ExtentLimit)?;
        Ok(WidgetAxisSize {
            minimum: size as i32,
            natural: size as i32,
        })
    }

    // The empty CSS gadget has no intrinsic content; its node owns minimum sizes, padding/margins
    // and background/border, drawn as clipped vector rectangles.
    pub fn draw_styled(
        &self,
        context: &crate::widget::WidgetDrawContext,
    ) -> Result<(), SeparatorError> {
        let style_context = self.widget().get_style_context().map_err(style_error)?;
        let capture = style_context.capture().map_err(style_error)?;
        let style = capture.computed();
        style
            .check_uniform_border_paint()
            .map_err(SeparatorError::Css)?;
        let allocation = self.widget().allocation();
        let inset = |extent: i32, first: i32, last: i32| {
            u32::try_from(i64::from(extent) - i64::from(first) - i64::from(last))
                .map_err(|_| SeparatorError::BelowMinimum)
        };
        let width = inset(allocation.width, style.margin.left, style.margin.right)?;
        let height = inset(allocation.height, style.margin.top, style.margin.bottom)?;
        if width == 0 || height == 0 {
            return Ok(());
        }
        let bounds = PixelRect::new(
            i64::from(allocation.x) + i64::from(style.margin.left),
            i64::from(allocation.y) + i64::from(style.margin.top),
            width,
            height,
        )
        .map_err(paint_error)?;
        if bounds.intersection(context.clip).is_none() {
            return Ok(());
        }
        let clip = VectorClipRect::from_rect(bounds).map_err(paint_error)?;
        let mut paints: Vec<VectorClippedPaintFill> = style
            .background_fills(bounds, Some(clip))
            .map_err(paint_error)?;
        let mut add = |rect: Result<PixelRect, _>, paint: VectorPaint| {
            let rect = rect.map_err(paint_error)?;
            if rect.width() == 0 || rect.height() == 0 {
                return Ok::<(), SeparatorError>(());
            }
            let fill = crate::widget_paint::rectangle_fill(
                rect,
                style.background,
                FlattenOptions::default(),
            )
            .map_err(paint_error)?;
            let mut fill = VectorPaintFill::from(fill);
            fill.paint = paint;
            paints.push(fill.with_clip(clip));
            Ok(())
        };
        let border = style.border_width.min(width / 2).min(height / 2);
        if border != 0 {
            let (x, y) = (bounds.x(), bounds.y());
            let (inner_y, inner_height) = (y + i64::from(border), height - border * 2);
            for rect in [
                PixelRect::new(x, y, width, border),
                PixelRect::new(x, bounds.bottom() - i64::from(border), width, border),
                PixelRect::new(x, inner_y, border, inner_height),
                PixelRect::new(
                    bounds.right() - i64::from(border),
                    inner_y,
                    border,
                    inner_height,
                ),
            ] {
                add(rect, VectorPaint::Solid(style.border))?;
            }
        }
        context.paint_vector_paints(&paints).map_err(paint_error)
    }
}

struct SeparatorWidgetClass(Weak<Inner>);

impl SeparatorWidgetClass {
    fn separator(&self) -> Option<Separator> {
        self.0.upgrade().map(|inner| Separator { inner })
    }

    fn measure(&self, axis: WidgetLayoutAxis) -> WidgetAxisSize {
        let Some(separator) = self.separator() else {
            return WidgetAxisSize {
                minimum: 0,
                natural: 0,
            };
        };
        separator.styled_request(axis).unwrap_or_else(|error| {
            separator.inner.class_error.replace(Some(error));
            WidgetAxisSize {
                minimum: -1,
                natural: -1,
            }
        })
    }
}

impl WidgetClass for SeparatorWidgetClass {
    fn can_draw_directly(&self) -> bool {
        true
    }
    fn get_request_mode(&self, _widget: &WidgetState) -> WidgetRequestMode {
        WidgetRequestMode::ConstantSize
    }

    fn get_preferred_width(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal)
    }

    fn get_preferred_height(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical)
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: GdkRectangle,
        _baseline: i32,
    ) -> Result<(), WidgetClassError> {
        if allocation.width < 0 || allocation.height < 0 {
            return Err(WidgetClassError::InvalidRequest);
        }
        widget.set_allocation(allocation)?;
        widget.set_clip(allocation)
    }

    fn draw(&self, draw: &crate::widget::WidgetDraw) -> bool {
        if let Some(separator) = self.separator() {
            if let Err(error) = separator.draw_styled(&draw.context) {
                separator.inner.class_error.replace(Some(error));
            }
        }
        false
    }
}

macro_rules! oriented_separator {
    ($name:ident, $orientation:expr, $nominal:literal) => {
        #[derive(Clone)]
        pub struct $name(Separator);

        impl $name {
            pub fn new() -> Self {
                let separator = Separator::new_named($orientation, $nominal);
                separator.set_body(|separator| OwnedWidget::new($name(separator)));
                Self(separator)
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl std::ops::Deref for $name {
            type Target = Separator;

            fn deref(&self) -> &Self::Target {
                &self.0
            }
        }

        impl WidgetObject for $name {
            fn widget_state(&self) -> WidgetState {
                self.widget()
            }
        }
    };
}

oriented_separator!(HSeparator, BoxOrientation::Horizontal, "GtkHSeparator");
oriented_separator!(VSeparator, BoxOrientation::Vertical, "GtkVSeparator");
