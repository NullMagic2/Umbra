//! Module: hex_toolkit.gl_area
//! Purpose: Embed owned GL framebuffer rendering in the actual widget draw path.
//! Created: 2026-10-28
//! Architecture: GTK3.24.52 gtkglarea.c guides options, context ownership and
//! RUN_LAST callbacks. WidgetState owns lifecycle/notifications; gdk_gl owns
//! external driver resources. Completed GPU frames use an explicit CPU readback
//! bridge into profiled widget composition; an input-only child window receives events
//! and context errors paint as centered text, as GTK's error screen does.

use crate::color::RgbProfile;
use crate::gdk_gl::{GdkGlBufferOptions, GdkGlContext, GdkGlError, GdkGlFramebuffer, GdkGlSession};
use crate::geometry::{GdkRectangle, PixelDimensions, PixelRect};
use crate::image::{ImagePixels, ImageSnapshot};
use crate::signal::{HandlerId, Signal};
use crate::surface::CpuSurface;
use crate::widget::{
    WidgetClass, WidgetClassError, WidgetDraw, WidgetError, WidgetNativeClassFuture,
    WidgetNativeError, WidgetState,
};
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::Arc;

const VERSION_RADIX: i32 = 10;
/// GTK's message when create-context neither produced a context nor set an error.
const NO_CONTEXT_MESSAGE: &str = "OpenGL context creation failed";

#[derive(Debug)]
pub enum GlAreaError {
    Gl(GdkGlError),
    Widget(WidgetError),
    Native(WidgetNativeError),
    NotRealized,
    AlreadyRealized,
    NoContext,
    InvalidVersion,
    InvalidAllocation,
    InvalidProperty,
}

impl std::fmt::Display for GlAreaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "GL area: {self:?}")
    }
}

impl std::error::Error for GlAreaError {}

impl GlAreaError {
    /// The error message GTK's error screen shows.
    pub fn message(&self) -> String {
        match self {
            Self::NoContext => NO_CONTEXT_MESSAGE.to_owned(),
            other => other.to_string(),
        }
    }
}

impl From<GdkGlError> for GlAreaError {
    fn from(value: GdkGlError) -> Self {
        Self::Gl(value)
    }
}

impl From<WidgetError> for GlAreaError {
    fn from(value: WidgetError) -> Self {
        Self::Widget(value)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GlAreaProperty {
    AutoRender,
    Context,
    HasAlpha,
    HasDepthBuffer,
    HasStencilBuffer,
    UseEs,
}

impl GlAreaProperty {
    pub fn name(self) -> &'static str {
        match self {
            Self::AutoRender => "auto-render",
            Self::Context => "context",
            Self::HasAlpha => "has-alpha",
            Self::HasDepthBuffer => "has-depth-buffer",
            Self::HasStencilBuffer => "has-stencil-buffer",
            Self::UseEs => "use-es",
        }
    }
}

#[derive(Clone)]
pub enum GlAreaValue {
    Boolean(bool),
    Context(Option<GdkGlContext>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GlAreaSignal {
    CreateContext,
    Resize,
    Render,
}

#[derive(Clone)]
pub struct GlAreaRender {
    pub area: GlArea,
    pub context: GdkGlContext,
    pub framebuffer: GdkGlFramebuffer,
}

#[derive(Clone)]
pub struct GlAreaResize {
    pub render: GlAreaRender,
    pub width: i32,
    pub height: i32,
}

pub trait GlAreaClass {
    fn create_context(&self, area: &GlArea) -> Result<Option<GdkGlContext>, GlAreaError> {
        area.create_context_default().map(Some)
    }

    fn resize(&self, event: &GlAreaResize) -> Result<(), GlAreaError> {
        event
            .render
            .framebuffer
            .viewport(&event.render.area.0.session)?;
        Ok(())
    }

    fn render(&self, _event: &GlAreaRender) -> Result<bool, GlAreaError> {
        Ok(false)
    }
}

struct DefaultGlAreaClass;

impl GlAreaClass for DefaultGlAreaClass {}

struct AreaInner {
    widget: WidgetState,
    session: GdkGlSession,
    class: Rc<dyn GlAreaClass>,
    auto_render: Cell<bool>,
    alpha: Cell<bool>,
    depth: Cell<bool>,
    stencil: Cell<bool>,
    use_es: Cell<bool>,
    required_version: Cell<i32>,
    context: RefCell<Option<GdkGlContext>>,
    buffers: RefCell<Option<GdkGlFramebuffer>>,
    error: RefCell<Option<Rc<GlAreaError>>>,
    runtime_error: RefCell<Option<Rc<GlAreaError>>>,
    output: RefCell<Option<Arc<ImagePixels>>>,
    needs_render: Cell<bool>,
    needs_resize: Cell<bool>,
    buffers_dirty: Cell<bool>,
    emissions: RefCell<Vec<(GlAreaSignal, Rc<Cell<bool>>)>>,
    create: Signal<GlArea, Option<GdkGlContext>>,
    create_after: Signal<GlArea, Option<GdkGlContext>>,
    render: Signal<GlAreaRender, bool>,
    render_after: Signal<GlAreaRender, bool>,
    resize: Signal<GlAreaResize>,
    resize_after: Signal<GlAreaResize>,
    event_window: RefCell<Option<crate::gdk_window::GdkWindow>>,
}

#[derive(Clone)]
pub struct GlArea(Rc<AreaInner>);

impl crate::widget_object::WidgetObject for GlArea {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }
}

#[derive(Clone)]
pub struct WeakGlArea(Weak<AreaInner>);

impl WeakGlArea {
    pub fn upgrade(&self) -> Option<GlArea> {
        self.0.upgrade().map(GlArea)
    }
}

impl GlArea {
    pub fn new(session: GdkGlSession) -> Result<Self, GlAreaError> {
        Self::with_class(session, Rc::new(DefaultGlAreaClass))
    }

    pub fn with_class(
        session: GdkGlSession,
        class: Rc<dyn GlAreaClass>,
    ) -> Result<Self, GlAreaError> {
        let widget_class = Rc::new(AreaWidgetClass(RefCell::new(Weak::new())));
        let widget = WidgetState::with_builtin_class(widget_class.clone(), "GtkGLArea", "widget");
        widget.set_has_window(false).map_err(GlAreaError::Native)?;
        widget.set_app_paintable(true)?;
        let area = Self(Rc::new(AreaInner {
            widget,
            session,
            class,
            auto_render: Cell::new(true),
            alpha: Cell::new(false),
            depth: Cell::new(false),
            stencil: Cell::new(false),
            use_es: Cell::new(false),
            required_version: Cell::new(0),
            context: RefCell::new(None),
            buffers: RefCell::new(None),
            error: RefCell::new(None),
            runtime_error: RefCell::new(None),
            output: RefCell::new(None),
            needs_render: Cell::new(true),
            needs_resize: Cell::new(true),
            buffers_dirty: Cell::new(true),
            emissions: RefCell::new(Vec::new()),
            create: Signal::new(),
            create_after: Signal::new(),
            render: Signal::new(),
            render_after: Signal::new(),
            resize: Signal::new(),
            resize_after: Signal::new(),
            event_window: RefCell::new(None),
        }));
        *widget_class.0.borrow_mut() = Rc::downgrade(&area.0);
        area.0
            .widget
            .style_class()
            .set_accessible_role(crate::accessibility::AccessibleRole::DRAWING_AREA);
        let weak = area.downgrade();
        area.0
            .widget
            .connect_notify(Some("scale-factor"), move |_| {
                if let Some(area) = weak.upgrade() {
                    area.0.needs_resize.set(true);
                }
            });
        Ok(area)
    }

    pub fn widget(&self) -> WidgetState {
        self.0.widget.clone()
    }

    pub fn downgrade(&self) -> WeakGlArea {
        WeakGlArea(Rc::downgrade(&self.0))
    }

    pub fn get_auto_render(&self) -> bool {
        self.0.auto_render.get()
    }

    pub fn get_has_alpha(&self) -> bool {
        self.0.alpha.get()
    }

    pub fn get_has_depth_buffer(&self) -> bool {
        self.0.depth.get()
    }

    pub fn get_has_stencil_buffer(&self) -> bool {
        self.0.stencil.get()
    }

    pub fn get_use_es(&self) -> bool {
        self.0.use_es.get()
    }

    pub fn get_required_version(&self) -> (i32, i32) {
        let version = self.0.required_version.get();
        (version / VERSION_RADIX, version % VERSION_RADIX)
    }

    pub fn get_context(&self) -> Option<GdkGlContext> {
        self.0.context.borrow().clone()
    }

    pub fn get_error(&self) -> Option<Rc<GlAreaError>> {
        self.0.error.borrow().clone()
    }

    /// Takes the last failure from a draw, which cannot return errors itself.
    pub fn take_runtime_error(&self) -> Option<Rc<GlAreaError>> {
        self.0.runtime_error.borrow_mut().take()
    }

    pub fn property(&self, property: GlAreaProperty) -> GlAreaValue {
        match property {
            GlAreaProperty::AutoRender => GlAreaValue::Boolean(self.get_auto_render()),
            GlAreaProperty::Context => GlAreaValue::Context(self.get_context()),
            GlAreaProperty::HasAlpha => GlAreaValue::Boolean(self.get_has_alpha()),
            GlAreaProperty::HasDepthBuffer => GlAreaValue::Boolean(self.get_has_depth_buffer()),
            GlAreaProperty::HasStencilBuffer => GlAreaValue::Boolean(self.get_has_stencil_buffer()),
            GlAreaProperty::UseEs => GlAreaValue::Boolean(self.get_use_es()),
        }
    }

    /// Terminal destroy: a destroyed area keeps its last error.
    pub fn set_error(&self, error: Option<Rc<GlAreaError>>) {
        if self.0.widget.is_destroyed() {
            return;
        }
        let retired = self.0.error.replace(error);
        drop(retired);
    }

    pub fn set_property(
        &self,
        property: GlAreaProperty,
        value: GlAreaValue,
    ) -> Result<(), GlAreaError> {
        let GlAreaValue::Boolean(value) = value else {
            return Err(GlAreaError::InvalidProperty);
        };
        let _freeze = self.0.widget.freeze_property_notify();
        match property {
            GlAreaProperty::AutoRender => self.set_auto_render(value),
            GlAreaProperty::HasAlpha => self.set_has_alpha(value),
            GlAreaProperty::HasDepthBuffer => self.set_has_depth_buffer(value),
            GlAreaProperty::HasStencilBuffer => self.set_has_stencil_buffer(value),
            GlAreaProperty::UseEs => self.set_use_es(value)?,
            GlAreaProperty::Context => return Err(GlAreaError::InvalidProperty),
        }
        Ok(())
    }

    pub fn set_required_version(&self, major: i32, minor: i32) -> Result<(), GlAreaError> {
        self.0.widget.ensure_live()?;
        if self.0.widget.get_realized() {
            return Err(GlAreaError::AlreadyRealized);
        }
        let version = major
            .checked_mul(VERSION_RADIX)
            .and_then(|value| value.checked_add(minor))
            .ok_or(GlAreaError::InvalidVersion)?;
        self.0.required_version.set(version);
        Ok(())
    }

    pub fn set_use_es(&self, use_es: bool) -> Result<(), GlAreaError> {
        self.0.widget.ensure_live()?;
        if self.0.widget.get_realized() {
            return Err(GlAreaError::AlreadyRealized);
        }
        self.set_boolean(GlAreaProperty::UseEs, &self.0.use_es, use_es);
        Ok(())
    }

    pub fn set_auto_render(&self, auto: bool) {
        if self.set_boolean(GlAreaProperty::AutoRender, &self.0.auto_render, auto) && auto {
            let _ = self.0.widget.queue_draw();
        }
    }

    pub fn set_has_alpha(&self, alpha: bool) {
        if self.set_boolean(GlAreaProperty::HasAlpha, &self.0.alpha, alpha) {
            self.retire_buffers();
        }
    }

    pub fn set_has_depth_buffer(&self, depth: bool) {
        if self.set_boolean(GlAreaProperty::HasDepthBuffer, &self.0.depth, depth) {
            self.0.buffers_dirty.set(true);
        }
    }

    pub fn set_has_stencil_buffer(&self, stencil: bool) {
        if self.set_boolean(GlAreaProperty::HasStencilBuffer, &self.0.stencil, stencil) {
            self.0.buffers_dirty.set(true);
        }
    }

    pub fn queue_render(&self) -> Result<(), GlAreaError> {
        self.0.needs_render.set(true);
        self.0.widget.queue_draw()?;
        Ok(())
    }

    pub fn make_current(&self) -> Result<(), GlAreaError> {
        if !self.0.widget.get_realized() {
            return Err(GlAreaError::NotRealized);
        }
        if let Some(context) = self.get_context() {
            context.make_current(&self.0.session)?;
        }
        Ok(())
    }

    pub fn attach_buffers(&self) -> Result<Option<GdkGlFramebuffer>, GlAreaError> {
        let Some(context) = self.get_context() else {
            return Ok(None);
        };
        self.make_current()?;
        let options = self.buffer_options()?;
        let current = self.0.buffers.borrow().clone();
        let buffers = match current {
            Some(buffers)
                if !self.0.buffers_dirty.get()
                    && !self.0.needs_resize.get()
                    && buffers.options() == options =>
            {
                buffers
            }
            _ => {
                let buffers = GdkGlFramebuffer::new(&context, &self.0.session, options)?;
                let retired = self.0.buffers.replace(Some(buffers.clone()));
                drop(retired);
                self.0.buffers_dirty.set(false);
                self.0.needs_render.set(true);
                buffers
            }
        };
        buffers.attach(&self.0.session)?;
        Ok(Some(buffers))
    }

    pub fn create_context_default(&self) -> Result<GdkGlContext, GlAreaError> {
        if !self.0.widget.get_realized() {
            return Err(GlAreaError::NotRealized);
        }
        let window = self.0.widget.get_window();
        let context = self.0.session.create_context(window.as_ref(), None)?;
        context.set_use_es(i32::from(self.get_use_es()))?;
        let version = self.get_required_version();
        context.set_required_version(version.0, version.1)?;
        context.realize(&self.0.session)?;
        Ok(context)
    }

    /// Stops the innermost running emission of kind.
    pub fn stop_emission(&self, kind: GlAreaSignal) -> bool {
        let active = self.0.emissions.borrow();
        let Some((_, stopped)) = active.iter().rev().find(|(active, _)| *active == kind) else {
            return false;
        };
        stopped.set(true);
        true
    }

    pub fn connect_create_context(
        &self,
        after: bool,
        callback: impl Fn(&GlArea) -> Option<GdkGlContext> + 'static,
    ) -> HandlerId {
        if after {
            &self.0.create_after
        } else {
            &self.0.create
        }
        .connect(callback)
    }

    pub fn connect_render(
        &self,
        after: bool,
        callback: impl Fn(&GlAreaRender) -> bool + 'static,
    ) -> HandlerId {
        if after {
            &self.0.render_after
        } else {
            &self.0.render
        }
        .connect(callback)
    }

    pub fn connect_resize(
        &self,
        after: bool,
        callback: impl Fn(&GlAreaResize) + 'static,
    ) -> HandlerId {
        if after {
            &self.0.resize_after
        } else {
            &self.0.resize
        }
        .connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.create.disconnect(handler)
            || self.0.create_after.disconnect(handler)
            || self.0.render.disconnect(handler)
            || self.0.render_after.disconnect(handler)
            || self.0.resize.disconnect(handler)
            || self.0.resize_after.disconnect(handler)
    }

    pub fn set_handler_blocked(&self, handler: HandlerId, blocked: bool) -> bool {
        self.0.create.set_blocked(handler, blocked)
            || self.0.create_after.set_blocked(handler, blocked)
            || self.0.render.set_blocked(handler, blocked)
            || self.0.render_after.set_blocked(handler, blocked)
            || self.0.resize.set_blocked(handler, blocked)
            || self.0.resize_after.set_blocked(handler, blocked)
    }

    /// Runs resize/render as needed and reads the frame back; None without a context.
    pub fn render_frame(&self) -> Result<Option<Arc<ImagePixels>>, Rc<GlAreaError>> {
        if let Some(error) = self.get_error() {
            return Err(error);
        }
        self.render_frame_inner().map_err(Rc::new)?;
        Ok(self.0.output.borrow().clone())
    }

    fn render_frame_inner(&self) -> Result<(), GlAreaError> {
        if !self.0.widget.get_realized() {
            return Err(GlAreaError::NotRealized);
        }
        let Some(buffers) = self.attach_buffers()? else {
            return Ok(());
        };
        let options = buffers.options();
        let event = GlAreaRender {
            area: self.clone(),
            context: buffers.context(),
            framebuffer: buffers.clone(),
        };
        if self.0.needs_render.get() || self.get_auto_render() {
            if self.0.needs_resize.get() {
                self.emit_resize(&GlAreaResize {
                    render: event.clone(),
                    width: options.width as i32,
                    height: options.height as i32,
                })?;
                self.0.needs_resize.set(false);
            }
            self.emit_render(&event)?;
        }
        self.0.needs_render.set(false);
        let pixels = Arc::new(ImagePixels::new(
            buffers.read_pixels(&self.0.session)?,
            RgbProfile::Srgb,
        ));
        *self.0.output.borrow_mut() = Some(pixels);
        self.make_current()
    }

    fn buffer_options(&self) -> Result<GdkGlBufferOptions, GlAreaError> {
        let allocation = self.0.widget.allocation();
        if allocation.width <= 0 || allocation.height <= 0 {
            return Err(GlAreaError::InvalidAllocation);
        }
        let scale = self
            .0
            .widget
            .get_scale_factor()
            .map_err(GlAreaError::Native)?;
        let bounds = PixelRect::new(0, 0, allocation.width as u32, allocation.height as u32)
            .map_err(|_| GlAreaError::InvalidAllocation)?;
        let physical = scale
            .snap_rect(bounds)
            .map_err(|_| GlAreaError::InvalidAllocation)?;
        Ok(GdkGlBufferOptions {
            width: physical.width(),
            height: physical.height(),
            alpha: self.get_has_alpha(),
            depth: self.get_has_depth_buffer(),
            stencil: self.get_has_stencil_buffer(),
        })
    }

    // Runs body with an emission record that stop_emission can flag; the closure receives the
    // check that ends delivery when stopped or when the widget is destroyed.
    fn emission<T>(&self, kind: GlAreaSignal, body: impl FnOnce(&dyn Fn() -> bool) -> T) -> T {
        let stopped = Rc::new(Cell::new(false));
        self.0.emissions.borrow_mut().push((kind, stopped.clone()));
        let result = body(&|| stopped.get() || self.0.widget.is_destroyed());
        self.0
            .emissions
            .borrow_mut()
            .retain(|(_, flag)| !Rc::ptr_eq(flag, &stopped));
        result
    }

    fn initialize_context(&self) {
        self.set_error(None);
        let retired = self.0.context.borrow_mut().take();
        drop(retired);
        let context = self.emission(GlAreaSignal::CreateContext, |interrupted| {
            let first_some = |signal: &Signal<GlArea, Option<GdkGlContext>>| {
                let mut context = None;
                let ids = signal.snapshot_ids();
                signal.emit_in(
                    self,
                    &ids,
                    |_, created| {
                        context = created;
                        context.is_some()
                    },
                    interrupted,
                );
                context
            };
            let mut context = first_some(&self.0.create);
            if context.is_none() && !interrupted() {
                match self.0.class.create_context(self) {
                    Ok(created) => context = created,
                    Err(error) => self.set_error(Some(Rc::new(error))),
                }
            }
            if context.is_none() && !interrupted() {
                context = first_some(&self.0.create_after);
            }
            context
        });
        if let Some(context) = &context {
            if let Err(error) = self.0.session.admit(context) {
                self.set_error(Some(Rc::new(error.into())));
                return;
            }
        }
        *self.0.context.borrow_mut() = context;
        if self.get_context().is_none() && self.get_error().is_none() {
            self.set_error(Some(Rc::new(GlAreaError::NoContext)));
        }
        self.0.needs_resize.set(true);
    }

    fn emit_resize(&self, event: &GlAreaResize) -> Result<(), GlAreaError> {
        self.emission(GlAreaSignal::Resize, |interrupted| {
            let after_ids = self.0.resize_after.snapshot_ids();
            let ids = self.0.resize.snapshot_ids();
            self.0
                .resize
                .emit_in(event, &ids, |_, ()| false, interrupted);
            if !interrupted() {
                self.0.class.resize(event)?;
            }
            if !interrupted() {
                self.0
                    .resize_after
                    .emit_in(event, &after_ids, |_, ()| false, interrupted);
            }
            Ok(())
        })
    }

    // Render is RUN_LAST with a boolean accumulator: the first true return ends delivery.
    fn emit_render(&self, event: &GlAreaRender) -> Result<(), GlAreaError> {
        self.emission(GlAreaSignal::Render, |interrupted| {
            let after_ids = self.0.render_after.snapshot_ids();
            let mut handled = false;
            let ids = self.0.render.snapshot_ids();
            self.0.render.emit_in(
                event,
                &ids,
                |_, done| {
                    handled = done;
                    done
                },
                interrupted,
            );
            if !handled && !interrupted() {
                handled = self.0.class.render(event)?;
            }
            if !handled && !interrupted() {
                self.0
                    .render_after
                    .emit_in(event, &after_ids, |_, done| done, interrupted);
            }
            Ok(())
        })
    }

    // Stores the value and notifies; returns whether it changed.
    // Terminal destroy: a destroyed area keeps its last values and notifies nothing.
    fn set_boolean(&self, property: GlAreaProperty, slot: &Cell<bool>, value: bool) -> bool {
        if self.0.widget.is_destroyed() || slot.replace(value) == value {
            return false;
        }
        self.0.widget.notify_property(property.name());
        true
    }

    fn retire_buffers(&self) {
        let retired = self.0.buffers.borrow_mut().take();
        self.0.buffers_dirty.set(true);
        let output = self.0.output.borrow_mut().take();
        drop((retired, output));
    }

    fn retire_context(&self) {
        self.retire_buffers();
        let context = self.0.context.borrow_mut().take();
        if let Some(context) = &context {
            if self
                .0
                .session
                .get_current()
                .is_some_and(|current| current.same_context(context))
            {
                if let Err(error) = self.0.session.clear_current() {
                    *self.0.runtime_error.borrow_mut() = Some(Rc::new(error.into()));
                }
            }
        }
        self.set_error(None);
        drop(context);
    }
}

impl GlArea {
    // gtk_gl_area_draw_error_screen: the message laid out at the allocation width, centered,
    // vertically centered in the widget's text color.
    fn draw_error_screen(&self, draw: &WidgetDraw, error: &GlAreaError) -> Result<(), GlAreaError> {
        fn failure<E>(_: E) -> GlAreaError {
            GlAreaError::InvalidAllocation
        }
        let widget = self.widget();
        let allocation = widget.allocation();
        let layout = widget
            .create_pango_layout(Some(&error.message()))
            .map_err(failure)?;
        let mut options = layout.options();
        options.width = Some(f64::from(allocation.width.max(0)));
        options.alignment = crate::text_layout::TextLineAlignment::Center;
        layout.set_options(options).map_err(failure)?;
        let height = layout.prepare().map_err(failure)?.layout.height().ceil() as i32;
        options.origin = crate::vector_path::PathPoint::new(
            f64::from(allocation.x),
            f64::from(allocation.y + (allocation.height - height) / 2),
        )
        .map_err(failure)?;
        layout.set_options(options).map_err(failure)?;
        let color = widget
            .get_style_context()
            .map_err(failure)?
            .capture()
            .map_err(failure)?
            .computed()
            .color;
        let fills = layout
            .prepare()
            .map_err(failure)?
            .layout
            .vector_fills(crate::vector_path::FlattenOptions::default(), color)
            .map_err(failure)?
            .into_iter()
            .map(|fill| crate::vector_render::VectorClippedFill { fill, clip: None })
            .collect::<Vec<_>>();
        draw.context.paint_vector_fills(&fills).map_err(failure)
    }

    fn event_window(&self) -> Option<crate::gdk_window::GdkWindow> {
        self.0.event_window.borrow().clone()
    }
}

struct AreaWidgetClass(RefCell<Weak<AreaInner>>);

impl AreaWidgetClass {
    fn area(&self) -> Option<GlArea> {
        self.0.borrow().upgrade().map(GlArea)
    }
}

impl WidgetClass for AreaWidgetClass {
    // gtk_gl_area_realize: an input-only child window at the allocation selects the widget's
    // events, then create-context runs.
    fn realize(&self, widget: &WidgetState) -> Result<(), WidgetNativeError> {
        widget.realize_default()?;
        let parent = widget
            .get_parent_window()?
            .ok_or(WidgetNativeError::MissingWindow)?;
        let window = crate::container::create_widget_child_window(
            widget,
            &parent,
            widget.allocation(),
            crate::gdk_event::GdkEventMask::default(),
            true,
        )?;
        if let Some(area) = self.area() {
            area.0.event_window.replace(Some(window));
            area.initialize_context();
        }
        Ok(())
    }

    fn map<'a>(&'a self, widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let first = widget.map_default().await?;
            if let Some(window) = self.area().and_then(|area| area.event_window()) {
                window.show().await?;
            }
            Ok(first)
        })
    }

    // GTK hides the event window without iterating the main loop; here the hide awaits, so
    // the widget unmaps first and no frame draws (and renders) it in between.
    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let unmapped = widget.unmap_default().await?;
            let hidden = match self.area().and_then(|area| area.event_window()) {
                Some(window) => Some(window.hide().await?),
                None => None,
            };
            Ok(hidden.or(unmapped))
        })
    }

    fn unrealize<'a>(&'a self, widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let mut first = None;
            if let Some(area) = self.area() {
                area.retire_context();
                let retired = area.0.event_window.borrow_mut().take();
                if let Some(window) = retired {
                    first = crate::container::destroy_widget_child_window(widget, &window).await?;
                }
            }
            Ok(first.or(widget.unrealize_default().await?))
        })
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: GdkRectangle,
        _baseline: i32,
    ) -> Result<(), WidgetClassError> {
        widget.set_allocation(allocation)?;
        if let Some(area) = self.area() {
            if widget.get_realized() {
                if let Some(window) = area.event_window() {
                    crate::container::wait_window(
                        &window,
                        window.move_resize(
                            f64::from(allocation.x),
                            f64::from(allocation.y),
                            f64::from(allocation.width),
                            f64::from(allocation.height),
                        ),
                    )
                    .map_err(|error| WidgetClassError::Native(Box::new(error)))?;
                }
                area.0.needs_resize.set(true);
            }
        }
        Ok(())
    }

    fn draw(&self, draw: &WidgetDraw) -> bool {
        let Some(area) = self.area() else {
            return false;
        };
        if let Some(error) = area.get_error() {
            if let Err(failure) = area.draw_error_screen(draw, &error) {
                *area.0.runtime_error.borrow_mut() = Some(Rc::new(failure));
            }
            return false;
        }
        let pixels = match area.render_frame() {
            Ok(Some(pixels)) => pixels,
            Ok(None) => return false,
            Err(failure) => {
                *area.0.runtime_error.borrow_mut() = Some(failure);
                return false;
            }
        };
        let allocation = draw.widget.allocation();
        let result = paint_output(draw, &pixels, allocation);
        if let Err(error) = result {
            *area.0.runtime_error.borrow_mut() = Some(Rc::new(error));
        }
        true
    }

    fn destroy(&self, _widget: &WidgetState) {
        if let Some(area) = self.0.borrow().upgrade().map(GlArea) {
            area.retire_context();
        }
    }
}

fn paint_output(
    draw: &WidgetDraw,
    pixels: &Arc<ImagePixels>,
    allocation: GdkRectangle,
) -> Result<(), GlAreaError> {
    if allocation.width <= 0 || allocation.height <= 0 {
        return Ok(());
    }
    let width = allocation.width as u32;
    let height = allocation.height as u32;
    let dimensions =
        PixelDimensions::new(width, height).map_err(|_| GlAreaError::InvalidAllocation)?;
    let source = pixels.dimensions();
    let mut surface = CpuSurface::new(dimensions, crate::surface::RgbaPixel::TRANSPARENT)
        .map_err(|_| GlAreaError::InvalidAllocation)?;
    for y in 0..height {
        for x in 0..width {
            let sx = (u64::from(x) * u64::from(source.width()) / u64::from(width)) as u32;
            let sy = (u64::from(y) * u64::from(source.height()) / u64::from(height)) as u32;
            let pixel = pixels
                .surface()
                .pixel(sx, sy)
                .ok_or(GlAreaError::InvalidAllocation)?;
            surface
                .set_pixel(x, y, pixel)
                .map_err(|_| GlAreaError::InvalidAllocation)?;
        }
    }
    let snapshot =
        ImageSnapshot::from_pixels(Arc::new(ImagePixels::new(surface, pixels.profile())));
    let bounds = PixelRect::new(
        i64::from(allocation.x),
        i64::from(allocation.y),
        width,
        height,
    )
    .map_err(|_| GlAreaError::InvalidAllocation)?;
    draw.context
        .paint_image(&snapshot, bounds)
        .map_err(|_| GlAreaError::InvalidAllocation)?;
    Ok(())
}
