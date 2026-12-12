//! Module: hex_toolkit::text_handle
//! Purpose: Own the touch selection handles (GtkTextHandle) that text widgets place and drag.
//! Created: 2026-11-12
//! Architecture: Each handle is a popup Window over the parent's toplevel, shaped to the paint
//! of the parent's cursor-handle CSS node, with an invisible input border around it. Owners place
//! handles in parent coordinates; button-1 drags emit handle-dragged with the dragged point.
//! Provenance: GTK 3.24.52 gtk/gtktexthandle.c, Carlos Garnacho and GTK contributors,
//! LGPL-2.1-or-later. Independently translated into safe Rust; no upstream C is retained.

use crate::gdk_event::{GdkEvent, GdkEventMask, GdkEventType};
use crate::geometry::{GdkRectangle, LogicalRect, PixelDimensions, PixelRect};
use crate::signal::{HandlerId, Signal};
use crate::widget::{WeakWidgetState, WidgetDrawContext, WidgetState};
use crate::widget_layout::WidgetLayoutDirection;
use crate::widget_path::WidgetPathState;
use crate::window::{Window, WindowType};
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

/// GtkWidget text-handle-width and text-handle-height style property defaults.
pub const DEFAULT_TEXT_HANDLE_WIDTH: i32 = 16;
pub const DEFAULT_TEXT_HANDLE_HEIGHT: i32 = 20;

const TEXT_HANDLE_NODE: &str = "cursor-handle";
const TEXT_HANDLE_TOP_CLASS: &str = "top";
const TEXT_HANDLE_BOTTOM_CLASS: &str = "bottom";
const TEXT_HANDLE_INSERTION_CLASS: &str = "insertion-cursor";
const HALF: i32 = 2;

/// The cursor handle doubles as the selection-end handle, as in GTK.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextHandlePosition {
    Cursor,
    SelectionStart,
}

impl TextHandlePosition {
    pub const SELECTION_END: Self = Self::Cursor;

    pub const ALL: [Self; 2] = [Self::Cursor, Self::SelectionStart];

    fn index(self) -> usize {
        match self {
            Self::Cursor => 0,
            Self::SelectionStart => 1,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TextHandleMode {
    #[default]
    None,
    Cursor,
    Selection,
}

/// handle-dragged: the dragged pointing point in parent widget coordinates.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TextHandleDrag {
    pub position: TextHandlePosition,
    pub x: i32,
    pub y: i32,
}

#[derive(Debug)]
pub enum TextHandleError {
    Widget(crate::widget::WidgetError),
    Window(String),
    Native(String),
    Style(String),
}

fn window_error(error: impl std::fmt::Debug) -> TextHandleError {
    TextHandleError::Window(format!("{error:?}"))
}

fn native_error(error: impl std::fmt::Debug) -> TextHandleError {
    TextHandleError::Native(format!("{error:?}"))
}

fn style_error(error: impl std::fmt::Debug) -> TextHandleError {
    TextHandleError::Style(format!("{error:?}"))
}

/// One handle (GTK's HandleWindow): the parent rectangle it points to, the invisible input
/// border around the painted handle, press offsets and the three visibility inputs.
#[derive(Clone)]
struct HandleWindow {
    window: Option<Window>,
    pointing_to: GdkRectangle,
    border: [i32; 4],
    direction: WidgetLayoutDirection,
    dragged: bool,
    press_root: (f64, f64),
    press_anchor: (i32, i32),
    mode_visible: bool,
    user_visible: bool,
    has_point: bool,
}

impl Default for HandleWindow {
    fn default() -> Self {
        Self {
            window: None,
            pointing_to: GdkRectangle {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            },
            border: [0; 4],
            direction: WidgetLayoutDirection::LeftToRight,
            dragged: false,
            press_root: (0.0, 0.0),
            press_anchor: (0, 0),
            mode_visible: false,
            user_visible: false,
            has_point: false,
        }
    }
}

struct Inner {
    parent: WeakWidgetState,
    mode: Cell<TextHandleMode>,
    windows: [RefCell<HandleWindow>; 2],
    dragged: Signal<TextHandleDrag>,
    drag_started: Signal<TextHandlePosition>,
    drag_finished: Signal<TextHandlePosition>,
    error: RefCell<Option<TextHandleError>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        for slot in &mut self.windows {
            if let Some(window) = slot.get_mut().window.take() {
                window.widget().destroy();
            }
        }
    }
}

#[derive(Clone)]
pub struct TextHandle(Rc<Inner>);

impl TextHandle {
    /// _gtk_text_handle_new: no handle is shown until a mode, a position and visibility exist.
    pub fn new(parent: &WidgetState) -> Self {
        Self(Rc::new(Inner {
            parent: parent.downgrade(),
            mode: Cell::new(TextHandleMode::None),
            windows: Default::default(),
            dragged: Signal::new(),
            drag_started: Signal::new(),
            drag_finished: Signal::new(),
            error: RefCell::new(None),
        }))
    }

    pub fn get_mode(&self) -> TextHandleMode {
        self.0.mode.get()
    }

    /// _gtk_text_handle_set_mode: cursor mode shows the cursor handle as an insertion cursor,
    /// selection mode both handles, none hides both.
    pub fn set_mode(&self, mode: TextHandleMode) {
        if self.0.mode.replace(mode) == mode {
            return;
        }
        let (cursor, start) = match mode {
            TextHandleMode::None => (false, false),
            TextHandleMode::Cursor => (true, false),
            TextHandleMode::Selection => (true, true),
        };
        self.slot(TextHandlePosition::Cursor)
            .borrow_mut()
            .mode_visible = cursor;
        self.slot(TextHandlePosition::SelectionStart)
            .borrow_mut()
            .mode_visible = start;
        for position in TextHandlePosition::ALL {
            self.update(position);
        }
    }

    /// _gtk_text_handle_set_position: ignored without a mode, or for the start handle in cursor
    /// mode; the rectangle is in parent widget coordinates.
    pub fn set_position(&self, position: TextHandlePosition, rectangle: GdkRectangle) {
        let mode = self.get_mode();
        if mode == TextHandleMode::None
            || (mode == TextHandleMode::Cursor && position != TextHandlePosition::Cursor)
        {
            return;
        }
        {
            let mut slot = self.slot(position).borrow_mut();
            slot.pointing_to = rectangle;
            slot.has_point = true;
        }
        if self.parent().is_some_and(|parent| parent.is_visible()) {
            self.update(position);
        }
    }

    pub fn set_visible(&self, position: TextHandlePosition, visible: bool) {
        self.slot(position).borrow_mut().user_visible = visible;
        self.update(position);
    }

    pub fn set_direction(&self, position: TextHandlePosition, direction: WidgetLayoutDirection) {
        let changed = {
            let mut slot = self.slot(position).borrow_mut();
            std::mem::replace(&mut slot.direction, direction) != direction
        };
        if changed {
            self.update(position);
        }
    }

    pub fn get_is_dragged(&self, position: TextHandlePosition) -> bool {
        self.slot(position).borrow().dragged
    }

    /// The handle's popup Window while one has been created.
    pub fn window(&self, position: TextHandlePosition) -> Option<Window> {
        self.slot(position).borrow().window.clone()
    }

    pub fn connect_handle_dragged(
        &self,
        callback: impl Fn(&TextHandleDrag) + 'static,
    ) -> HandlerId {
        self.0.dragged.connect(callback)
    }

    pub fn connect_drag_started(
        &self,
        callback: impl Fn(&TextHandlePosition) + 'static,
    ) -> HandlerId {
        self.0.drag_started.connect(callback)
    }

    pub fn connect_drag_finished(
        &self,
        callback: impl Fn(&TextHandlePosition) + 'static,
    ) -> HandlerId {
        self.0.drag_finished.connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.dragged.disconnect(handler)
            || self.0.drag_started.disconnect(handler)
            || self.0.drag_finished.disconnect(handler)
    }

    pub fn take_error(&self) -> Option<TextHandleError> {
        self.0.error.borrow_mut().take()
    }

    fn slot(&self, position: TextHandlePosition) -> &RefCell<HandleWindow> {
        &self.0.windows[position.index()]
    }

    fn parent(&self) -> Option<WidgetState> {
        self.0
            .parent
            .upgrade()
            .filter(|parent| !parent.is_destroyed())
    }

    fn keep(&self, result: Result<(), TextHandleError>) {
        if let Err(error) = result {
            self.0.error.replace(Some(error));
        }
    }

    /// _gtk_text_handle_update: a drawable parent shows a handle that has a point and both
    /// visibilities, placed under its pointing rectangle; any other handle is hidden.
    fn update(&self, position: TextHandlePosition) {
        let Some(parent) = self.parent() else {
            return;
        };
        if !parent.is_drawable() {
            return;
        }
        let slot = self.slot(position).borrow().clone();
        if slot.has_point && slot.mode_visible && slot.user_visible {
            let result = self.show_handle(&parent, position);
            self.keep(result);
        } else if let Some(window) = slot.window {
            let result = window.widget().hide().map_err(TextHandleError::Widget);
            self.keep(result);
        }
    }

    // GtkWidget text-handle-width/height of the parent.
    fn handle_size(&self, parent: &WidgetState) -> (i32, i32) {
        let read = |name: &str, fallback: i32| {
            parent
                .get_style_context()
                .ok()
                .and_then(|context| context.get_style_property(name).ok())
                .and_then(|value| match value {
                    crate::style_values::StyleValue::Number(number)
                        if number.is_finite() && number >= 1.0 =>
                    {
                        Some(number.min(f64::from(i32::MAX)) as i32)
                    }
                    _ => None,
                })
                .unwrap_or(fallback)
        };
        (
            read("text-handle-width", DEFAULT_TEXT_HANDLE_WIDTH),
            read("text-handle-height", DEFAULT_TEXT_HANDLE_HEIGHT),
        )
    }

    // The cursor-handle node under the parent's node: top for the start handle, bottom for the
    // end handle, plus insertion-cursor in cursor mode, with the handle direction.
    fn handle_style(
        &self,
        parent: &WidgetState,
        position: TextHandlePosition,
    ) -> Result<crate::style_context::StyleCapture, TextHandleError> {
        let mut classes = vec![];
        if position == TextHandlePosition::SelectionStart {
            classes.push(TEXT_HANDLE_TOP_CLASS);
        } else {
            classes.push(TEXT_HANDLE_BOTTOM_CLASS);
            if self.get_mode() == TextHandleMode::Cursor {
                classes.push(TEXT_HANDLE_INSERTION_CLASS);
            }
        }
        let direction = match self.slot(position).borrow().direction {
            WidgetLayoutDirection::RightToLeft => WidgetPathState::DIR_RTL,
            _ => WidgetPathState::DIR_LTR,
        };
        parent
            .get_style_context()
            .map_err(style_error)?
            .capture()
            .and_then(|capture| capture.child(TEXT_HANDLE_NODE, &classes, direction))
            .map_err(style_error)
    }

    fn show_handle(
        &self,
        parent: &WidgetState,
        position: TextHandlePosition,
    ) -> Result<(), TextHandleError> {
        let window = self.ensure_window(parent, position)?;
        let toplevel = parent.get_toplevel().map_err(TextHandleError::Widget)?;
        let (width, height) = self.handle_size(parent);
        let slot = self.slot(position).borrow().clone();
        let mode = self.get_mode();
        let pointing = slot.pointing_to;
        let (mut x, y) = parent
            .translate_coordinates(&toplevel, pointing.x, pointing.y + pointing.height)
            .map_err(TextHandleError::Widget)?
            .ok_or(TextHandleError::Widget(
                crate::widget::WidgetError::HierarchyUnavailable,
            ))?;
        let rtl = slot.direction == WidgetLayoutDirection::RightToLeft;
        if position == TextHandlePosition::Cursor && mode == TextHandleMode::Cursor {
            x -= width / HALF;
        } else if (position == TextHandlePosition::Cursor && rtl)
            || (position == TextHandlePosition::SelectionStart && !rtl)
        {
            x -= width;
        }
        // The window is up to three handles wide and high, the handle centered in an invisible
        // input border that shrinks at the toplevel edges.
        let bounds = toplevel.allocation();
        let horizontal = width.min(x.max(0)).min((bounds.width - width - x).max(0));
        let vertical = height.min((bounds.height - height - y).max(0));
        let border = [horizontal, 0, horizontal, vertical];
        self.slot(position).borrow_mut().border = border;
        let (window_width, window_height) = (width + HALF * horizontal, height + vertical);
        let (origin_x, origin_y) = toplevel_root_origin(&toplevel)?;
        // Geometry offsets are measured from the top-left corner, so they stay nonnegative.
        let root_x = (origin_x + i64::from(x - horizontal)).max(0);
        let root_y = (origin_y + i64::from(y)).max(0);
        let widget = window.widget();
        widget
            .set_direction(Some(slot.direction))
            .map_err(TextHandleError::Widget)?;
        widget
            .set_size_request(window_width, window_height)
            .map_err(window_error)?;
        window.parse_geometry(&format!("+{root_x}+{root_y}"));
        widget.show().map_err(TextHandleError::Widget)?;
        widget
            .size_allocate_with_baseline(
                GdkRectangle {
                    x: 0,
                    y: 0,
                    width: window_width,
                    height: window_height,
                },
                crate::widget_layout::NO_WIDGET_BASELINE,
            )
            .map_err(window_error)?;
        self.shape(parent, position, &window, (window_width, window_height))?;
        widget.queue_draw().map_err(TextHandleError::Widget)
    }

    // The handle Window lives in the toplevel's environment as its transient popup.
    fn ensure_window(
        &self,
        parent: &WidgetState,
        position: TextHandlePosition,
    ) -> Result<Window, TextHandleError> {
        if let Some(window) = self.slot(position).borrow().window.clone() {
            return Ok(window);
        }
        let toplevel = parent
            .containing_window()
            .map_err(TextHandleError::Widget)?;
        let window = match &toplevel {
            Some(toplevel) => {
                Window::with_type_environment(WindowType::Popup, &toplevel.environment())
                    .map_err(window_error)?
            }
            None => Window::new_with_type(WindowType::Popup),
        };
        if let Some(toplevel) = &toplevel {
            window
                .set_transient_for(Some(toplevel))
                .map_err(window_error)?;
        }
        window.set_resizable(false);
        window.set_accept_focus(false);
        let widget = window.widget();
        widget
            .set_events(
                GdkEventMask::BUTTON_PRESS
                    .union(GdkEventMask::BUTTON_RELEASE)
                    .union(GdkEventMask::ENTER_NOTIFY)
                    .union(GdkEventMask::LEAVE_NOTIFY)
                    .union(GdkEventMask::POINTER_MOTION),
            )
            .map_err(native_error)?;
        let weak = Rc::downgrade(&self.0);
        widget
            .connect_draw(move |draw| {
                let Some(handle) = upgrade(&weak) else {
                    return false;
                };
                let result = handle.draw(position, &draw.context);
                handle.keep(result);
                true
            })
            .map_err(TextHandleError::Widget)?;
        let weak = Rc::downgrade(&self.0);
        widget
            .connect_event(move |event| {
                upgrade(&weak).is_some_and(|handle| handle.event(position, &event.event))
            })
            .map_err(TextHandleError::Widget)?;
        self.slot(position).borrow_mut().window = Some(window.clone());
        Ok(window)
    }

    // The handle rectangle inside the window, past the left and top border.
    fn handle_rect(&self, parent: &WidgetState, position: TextHandlePosition) -> GdkRectangle {
        let (width, height) = self.handle_size(parent);
        let border = self.slot(position).borrow().border;
        GdkRectangle {
            x: border[0],
            y: border[1],
            width,
            height,
        }
    }

    // gtk_render_handle on the cursor-handle node: background, frame, then the icon source.
    fn draw(
        &self,
        position: TextHandlePosition,
        context: &WidgetDrawContext,
    ) -> Result<(), TextHandleError> {
        let Some(parent) = self.parent() else {
            return Ok(());
        };
        let style = self.handle_style(&parent, position)?;
        let rect = self.handle_rect(&parent, position);
        paint_handle(context, &style, rect)
    }

    // The bounding shape keeps only painted handle pixels; the whole window takes input.
    fn shape(
        &self,
        parent: &WidgetState,
        position: TextHandlePosition,
        window: &Window,
        size: (i32, i32),
    ) -> Result<(), TextHandleError> {
        let Some(native) = window.widget().get_window() else {
            return Ok(());
        };
        let dimensions = PixelDimensions::new(size.0.max(1) as u32, size.1.max(1) as u32)
            .map_err(native_error)?;
        let surface =
            crate::surface::CpuSurface::new(dimensions, crate::surface::RgbaPixel::TRANSPARENT)
                .map_err(native_error)?;
        let target = Rc::new(RefCell::new(surface));
        let context = WidgetDrawContext::new(target.clone(), dimensions.bounds());
        let style = self.handle_style(parent, position)?;
        paint_handle(&context, &style, self.handle_rect(parent, position))?;
        let rectangles = opaque_runs(&target.borrow(), dimensions)?;
        let worker = native.native_display().worker();
        let shaped = native.clone();
        worker
            .wait_native(async move {
                shaped
                    .shape_combine_region(Some(&rectangles), 0.0, 0.0)
                    .await?;
                shaped.input_shape_combine_region(None, 0.0, 0.0).await
            })
            .map_err(native_error)?
            .map_err(native_error)
    }

    // gtk_text_handle_widget_event: a press starts a drag at the pointer, a release ends it,
    // button-1 motion emits handle-dragged for the moved pointing point.
    fn event(&self, position: TextHandlePosition, event: &GdkEvent) -> bool {
        let root = event
            .get_root_coords()
            .map(|point| (point.x, point.y))
            .unwrap_or_default();
        match event.get_event_type() {
            GdkEventType::ButtonPress => {
                {
                    let mut slot = self.slot(position).borrow_mut();
                    let pointing = slot.pointing_to;
                    slot.press_root = root;
                    slot.press_anchor = (pointing.x, pointing.y + pointing.height);
                    slot.dragged = true;
                }
                self.0.drag_started.emit(&position);
            }
            GdkEventType::ButtonRelease => {
                self.0.drag_finished.emit(&position);
                self.slot(position).borrow_mut().dragged = false;
            }
            GdkEventType::MotionNotify => {
                let slot = self.slot(position).borrow().clone();
                let held = event.get_state().unwrap_or(0) & crate::gdk_event::GDK_BUTTON1_MASK;
                if held == 0 || !slot.dragged {
                    return true;
                }
                let delta = |now: f64, start: f64| (now - start).round() as i32;
                let drag = TextHandleDrag {
                    position,
                    x: slot.press_anchor.0 + delta(root.0, slot.press_root.0),
                    y: slot.press_anchor.1 + delta(root.1, slot.press_root.1)
                        - slot.border[1] / HALF,
                };
                self.0.dragged.emit(&drag);
            }
            _ => {}
        }
        true
    }
}

fn upgrade(weak: &Weak<Inner>) -> Option<TextHandle> {
    weak.upgrade().map(TextHandle)
}

// The toplevel's native window origin in root coordinates.
fn toplevel_root_origin(toplevel: &WidgetState) -> Result<(i64, i64), TextHandleError> {
    let native = toplevel.get_window().ok_or(TextHandleError::Native(
        "toplevel has no native window".to_owned(),
    ))?;
    let worker = native.native_display().worker();
    let target = native.clone();
    let origin = worker
        .wait_native(async move { target.get_origin().await })
        .map_err(native_error)?
        .map_err(native_error)?;
    Ok((origin.x.trunc() as i64, origin.y.trunc() as i64))
}

/// Paints a cursor-handle box: CSS background color, uniform border, then the -gtk-icon-source
/// image over the whole rectangle.
fn paint_handle(
    context: &WidgetDrawContext,
    style: &crate::style_context::StyleCapture,
    rect: GdkRectangle,
) -> Result<(), TextHandleError> {
    if rect.width <= 0 || rect.height <= 0 {
        return Ok(());
    }
    let computed = style.computed();
    let bounds = PixelRect::new(
        i64::from(rect.x),
        i64::from(rect.y),
        rect.width as u32,
        rect.height as u32,
    )
    .map_err(style_error)?;
    let srgb = |color: crate::color::ProfiledColor| {
        color
            .convert(crate::color::RgbProfile::Srgb)
            .color
            .to_pixel()
    };
    let background = srgb(computed.background);
    if background.alpha != 0 {
        context.fill(bounds, background).map_err(style_error)?;
    }
    let border = computed
        .border_width
        .min(bounds.width() / HALF as u32)
        .min(bounds.height() / HALF as u32);
    let color = srgb(computed.border);
    if border != 0 && color.alpha != 0 {
        let edge = i64::from(border);
        let inner_height = bounds.height() - border * HALF as u32;
        for (x, y, width, height) in [
            (bounds.x(), bounds.y(), bounds.width(), border),
            (bounds.x(), bounds.bottom() - edge, bounds.width(), border),
            (bounds.x(), bounds.y() + edge, border, inner_height),
            (
                bounds.right() - edge,
                bounds.y() + edge,
                border,
                inner_height,
            ),
        ] {
            if width != 0 && height != 0 {
                let side = PixelRect::new(x, y, width, height).map_err(style_error)?;
                context.fill(side, color).map_err(style_error)?;
            }
        }
    }
    let request = crate::legacy_style::CssIconPaintRequest {
        bounds: LogicalRect {
            x: f64::from(rect.x),
            y: f64::from(rect.y),
            width: f64::from(rect.width),
            height: f64::from(rect.height),
        },
        clip: None,
        device_scale: context.device_scale(),
        flatten: crate::vector_path::FlattenOptions::default(),
        image_resources: None,
        image_decode_options: crate::png::PngDecodeOptions {
            unmarked_profile: Some(crate::color::RgbProfile::Srgb),
            ..crate::png::PngDecodeOptions::default()
        },
    };
    let paint = request.paint(style).map_err(style_error)?;
    context
        .paint_vector_paints(&paint.clipped_fills)
        .map_err(style_error)
}

// Row runs of nonzero alpha as shape rectangles.
fn opaque_runs(
    surface: &crate::surface::CpuSurface,
    dimensions: PixelDimensions,
) -> Result<Vec<PixelRect>, TextHandleError> {
    let mut rectangles = Vec::new();
    for y in 0..dimensions.height() {
        let mut start = None;
        for x in 0..=dimensions.width() {
            let opaque =
                x < dimensions.width() && surface.pixel(x, y).is_some_and(|pixel| pixel.alpha != 0);
            match (opaque, start) {
                (true, None) => start = Some(x),
                (false, Some(first)) => {
                    rectangles.push(
                        PixelRect::new(i64::from(first), i64::from(y), x - first, 1)
                            .map_err(native_error)?,
                    );
                    start = None;
                }
                _ => {}
            }
        }
    }
    Ok(rectangles)
}
