//! Module: hex_toolkit.gdk_gl
//! Purpose: Own explicit GL contexts, sharing and caller-thread current selection.
//! Created: 2026-10-28
//! Architecture: GTK3.24.52 gdkglcontext.c supplies the public behavior contract.
//! A caller-owned session connects display/window identities to actual system EGL
//! contexts. The private driver boundary follows EGL 1.5/KHR_create_context and
//! MESA_platform_surfaceless; it bundles no C implementation or GLib binding.
//! These are detached pbuffer contexts, not a native-window GL paint backend.
//! Native-window or explicitly supplied program authority contributes startup GL
//! disable, GLES and legacy preferences without changing Vulkan rendering defaults.

use crate::gdk_desktop::GdkDisplay;
use crate::gdk_program::GdkGlFlags;
use crate::gdk_window::GdkWindow;
use crate::identity::OwnerId;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

const VERSION_RADIX: i32 = 100;
const DESKTOP_MIN_VERSION: i32 = 302;
const ES_MIN_VERSION: i32 = 200;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GdkGlError {
    UnsupportedPlatform,
    Unavailable(String),
    MissingProcedure(&'static str),
    UnsupportedCapability(&'static str),
    Native { operation: &'static str, code: i32 },
    WrongSession,
    WrongDisplay,
    WrongProgram,
    DisplayClosed,
    WindowDestroyed,
    AlreadyRealized,
    NotRealized,
    NotCurrent,
    InvalidVersion,
    InvalidDriverString,
    InvalidDriverConfig,
    FramebufferIncomplete(u32),
    Gl(u32),
    InvalidDimensions,
    InvalidColor,
}

impl std::fmt::Display for GdkGlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "GL context: {self:?}")
    }
}

impl std::error::Error for GdkGlError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkGlApi {
    Desktop,
    Es,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkGlExecutionIdentity {
    KnownSoftware,
    Unclassified,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GdkGlContextInfo {
    pub api: GdkGlApi,
    pub major: i32,
    pub minor: i32,
    pub legacy: bool,
    pub vendor: String,
    pub renderer: String,
    pub version_string: String,
    pub execution_identity: GdkGlExecutionIdentity,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkGlContextProperty {
    Display,
    Window,
    SharedContext,
}

#[derive(Clone)]
pub enum GdkGlContextValue {
    Display(GdkDisplay),
    Window(Option<GdkWindow>),
    SharedContext(Option<GdkGlContext>),
}

#[derive(Clone, Copy)]
struct ContextOptions {
    major: i32,
    minor: i32,
    use_es: i32,
    debug: bool,
    forward: bool,
    force_legacy: bool,
}

impl Default for ContextOptions {
    fn default() -> Self {
        Self {
            major: 0,
            minor: 0,
            use_es: -1,
            debug: false,
            forward: false,
            force_legacy: false,
        }
    }
}

impl ContextOptions {
    fn required_version(self) -> (i32, i32) {
        let default = if self.use_es > 0 { (2, 0) } else { (3, 2) };
        (
            if self.major > 0 {
                self.major
            } else {
                default.0
            },
            if self.minor > 0 {
                self.minor
            } else {
                default.1
            },
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GdkGlFramebufferFormat {
    pub rgba_bits: [u8; 4],
    pub buffer_bits: u16,
    pub depth_bits: u8,
    pub stencil_bits: u8,
    pub aux_buffers: u32,
    pub accum_bits: [u8; 4],
    pub sample_buffers: u32,
    pub samples: u32,
}

#[derive(Debug)]
pub enum GdkWindowGlError {
    Window(Box<crate::gdk_window::GdkWindowError>),
    Gl(GdkGlError),
}

impl std::fmt::Display for GdkWindowGlError {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(output, "window GL context: {self:?}")
    }
}

impl std::error::Error for GdkWindowGlError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Window(error) => Some(error.as_ref()),
            Self::Gl(error) => Some(error),
        }
    }
}

impl From<GdkGlError> for GdkWindowGlError {
    fn from(error: GdkGlError) -> Self {
        Self::Gl(error)
    }
}

/// Startup GL policy of a program, or the defaults without one.
fn program_gl_flags(program: Option<&crate::gdk_program::GdkProgram>) -> GdkGlFlags {
    program.map_or_else(GdkGlFlags::default, |program| program.snapshot().startup.gl)
}

fn same_authority(
    first: Option<&crate::gdk_program::GdkProgram>,
    second: Option<&crate::gdk_program::GdkProgram>,
) -> bool {
    match (first, second) {
        (Some(first), Some(second)) => first.shares_authority_with(second),
        _ => true,
    }
}

/// GDK_GL_ERROR_NOT_AVAILABLE's message when the X server lacks GLX 1.3.
const GL_NOT_AVAILABLE: &str = "No GL implementation is available";

// gdk_x11_screen_init_gl fails without the GLX extension or with a GLX older than 1.3.
fn glx_missing(error: &crate::gdk_window::GdkWindowError) -> bool {
    use crate::x11::X11Error;
    let native = match error {
        crate::gdk_window::GdkWindowError::Native(native) => native,
        crate::gdk_window::GdkWindowError::Worker(
            crate::x11_worker::X11WorkerError::Connection(native),
        ) => native.as_ref(),
        _ => return false,
    };
    matches!(
        native,
        X11Error::Unsupported("GLX extension" | "GLX framebuffer configuration version")
    )
}

fn gl_disabled() -> GdkGlError {
    GdkGlError::Unavailable("GL disabled by the program startup policy".to_owned())
}

struct SessionInner {
    owner: OwnerId,
    display: GdkDisplay,
    program: Option<crate::gdk_program::GdkProgram>,
    driver: RefCell<Option<Arc<driver::Display>>>,
    current: RefCell<Option<GdkGlContext>>,
    paint_contexts: RefCell<Vec<GdkGlContext>>,
}

/// Caller-thread authority holding its current context strongly, with no context-to-session cycle;
/// construction opens no driver. The driver lease is shared.
#[derive(Clone)]
pub struct GdkGlSession(Rc<SessionInner>);

impl GdkGlSession {
    pub fn new(display: &GdkDisplay) -> Result<Self, GdkGlError> {
        Self::create(display, None)
    }

    pub fn with_program(
        display: &GdkDisplay,
        program: &crate::gdk_program::GdkProgram,
    ) -> Result<Self, GdkGlError> {
        Self::create(display, Some(program.clone()))
    }

    fn create(
        display: &GdkDisplay,
        program: Option<crate::gdk_program::GdkProgram>,
    ) -> Result<Self, GdkGlError> {
        if display.is_closed() {
            return Err(GdkGlError::DisplayClosed);
        }
        Ok(Self(Rc::new(SessionInner {
            owner: OwnerId::new(),
            display: display.clone(),
            program,
            driver: RefCell::new(None),
            current: RefCell::new(None),
            paint_contexts: RefCell::new(Vec::new()),
        })))
    }

    pub fn create_context(
        &self,
        window: Option<&GdkWindow>,
        shared: Option<&GdkGlContext>,
    ) -> Result<GdkGlContext, GdkGlError> {
        if self.0.display.is_closed() {
            return Err(GdkGlError::DisplayClosed);
        }
        if let Some(window) = window {
            if window.get_display() != self.0.display {
                return Err(GdkGlError::WrongDisplay);
            }
            if window.is_destroyed() {
                return Err(GdkGlError::WindowDestroyed);
            }
        }
        if let Some(shared) = shared {
            self.admit(shared)?;
        }
        let window_program = window
            .and_then(|window| window.native_display().native_desktop())
            .map(|desktop| desktop.program());
        let shared_program = shared.and_then(|shared| shared.0.program.clone());
        let program = self
            .0
            .program
            .clone()
            .or(window_program.clone())
            .or(shared_program.clone());
        if !same_authority(self.0.program.as_ref(), window_program.as_ref())
            || !same_authority(program.as_ref(), shared_program.as_ref())
        {
            return Err(GdkGlError::WrongProgram);
        }
        let flags = program_gl_flags(program.as_ref());
        if flags.contains(GdkGlFlags::DISABLE) {
            return Err(gl_disabled());
        }
        let mut options = ContextOptions::default();
        if flags.contains(GdkGlFlags::GLES) {
            options.use_es = 1;
        }
        options.force_legacy = flags.contains(GdkGlFlags::LEGACY);
        Ok(GdkGlContext(Rc::new(ContextInner {
            session: self.0.owner,
            display: self.0.display.clone(),
            window: window.cloned(),
            shared: shared.cloned(),
            program,
            options: Cell::new(options),
            framebuffer: Cell::new(shared.and_then(|shared| shared.0.framebuffer.get())),
            native: RefCell::new(None),
            info: RefCell::new(None),
        })))
    }

    pub fn get_current(&self) -> Option<GdkGlContext> {
        let current = self.0.current.borrow().clone();
        let current = current.filter(|context| {
            context
                .0
                .native
                .borrow()
                .as_ref()
                .is_some_and(|native| native.is_current())
        });
        if current.is_none() {
            let retired = self.0.current.borrow_mut().take();
            drop(retired);
        }
        current
    }

    pub fn clear_current(&self) -> Result<(), GdkGlError> {
        if let Some(current) = self.get_current() {
            if let Some(native) = current.0.native.borrow().as_ref() {
                native.clear_current()?;
            }
            let retired = self.0.current.borrow_mut().take();
            drop(retired);
        }
        Ok(())
    }

    pub(crate) fn admit(&self, context: &GdkGlContext) -> Result<(), GdkGlError> {
        if context.0.session != self.0.owner {
            return Err(GdkGlError::WrongSession);
        }
        if self.0.display.is_closed() {
            return Err(GdkGlError::DisplayClosed);
        }
        Ok(())
    }

    fn driver(&self) -> Result<Arc<driver::Display>, GdkGlError> {
        if let Some(driver) = self.0.driver.borrow().clone() {
            return Ok(driver);
        }
        let driver = driver::Display::open()?;
        *self.0.driver.borrow_mut() = Some(driver.clone());
        Ok(driver)
    }
}

struct ContextInner {
    session: OwnerId,
    display: GdkDisplay,
    window: Option<GdkWindow>,
    shared: Option<GdkGlContext>,
    program: Option<crate::gdk_program::GdkProgram>,
    options: Cell<ContextOptions>,
    framebuffer: Cell<Option<GdkGlFramebufferFormat>>,
    native: RefCell<Option<Rc<driver::Context>>>,
    info: RefCell<Option<GdkGlContextInfo>>,
}

#[derive(Clone)]
pub struct GdkGlContext(Rc<ContextInner>);

/// Address backed by an owned context/library. Calling it needs the application's own unsafe ABI
/// conversion; it does not promise extension support.
pub struct GdkGlProcedure {
    context: GdkGlContext,
    address: usize,
}

impl GdkGlProcedure {
    pub fn context(&self) -> GdkGlContext {
        self.context.clone()
    }

    pub fn address(&self) -> *const std::ffi::c_void {
        self.address as *const std::ffi::c_void
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GdkGlBufferOptions {
    pub width: u32,
    pub height: u32,
    pub alpha: bool,
    pub depth: bool,
    pub stencil: bool,
}

/// The driver owns the framebuffer resources. Capture copies bottom-up premultiplied GL output to
/// top-down straight RGBA: an explicit readback.
#[derive(Clone)]
pub struct GdkGlFramebuffer {
    context: GdkGlContext,
    native: Rc<driver::Framebuffer>,
    options: GdkGlBufferOptions,
}

impl GdkGlFramebuffer {
    pub fn new(
        context: &GdkGlContext,
        session: &GdkGlSession,
        options: GdkGlBufferOptions,
    ) -> Result<Self, GdkGlError> {
        context.make_current(session)?;
        let native = driver::Framebuffer::create(context.realized()?, options)?;
        Ok(Self {
            context: context.clone(),
            native: Rc::new(native),
            options,
        })
    }

    pub fn context(&self) -> GdkGlContext {
        self.context.clone()
    }

    pub fn options(&self) -> GdkGlBufferOptions {
        self.options
    }

    pub fn attach(&self, session: &GdkGlSession) -> Result<(), GdkGlError> {
        self.context.make_current(session)?;
        self.native.attach()
    }

    pub fn viewport(&self, session: &GdkGlSession) -> Result<(), GdkGlError> {
        self.attach(session)?;
        self.native.viewport()
    }

    pub fn clear(&self, session: &GdkGlSession, color: [f32; 4]) -> Result<(), GdkGlError> {
        if color.iter().any(|value| !value.is_finite()) {
            return Err(GdkGlError::InvalidColor);
        }
        self.attach(session)?;
        self.native.clear(color)
    }

    pub fn read_pixels(
        &self,
        session: &GdkGlSession,
    ) -> Result<crate::surface::CpuSurface, GdkGlError> {
        self.attach(session)?;
        self.native.read_pixels()
    }
}

impl GdkGlContext {
    // Server-derived requested precision is available before realization. A
    // successful realization checks the chosen EGL config against every channel.
    pub fn framebuffer_format(&self) -> Option<GdkGlFramebufferFormat> {
        self.0.framebuffer.get()
    }

    pub fn get_proc_address(
        &self,
        session: &GdkGlSession,
        name: &std::ffi::CStr,
    ) -> Result<GdkGlProcedure, GdkGlError> {
        self.make_current(session)?;
        let address = self.realized()?.procedure(name)?;
        Ok(GdkGlProcedure {
            context: self.clone(),
            address,
        })
    }

    pub fn same_context(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    pub fn property(&self, property: GdkGlContextProperty) -> GdkGlContextValue {
        match property {
            GdkGlContextProperty::Display => GdkGlContextValue::Display(self.get_display()),
            GdkGlContextProperty::Window => GdkGlContextValue::Window(self.get_window()),
            GdkGlContextProperty::SharedContext => {
                GdkGlContextValue::SharedContext(self.get_shared_context())
            }
        }
    }

    pub fn get_display(&self) -> GdkDisplay {
        self.0.display.clone()
    }

    pub fn get_window(&self) -> Option<GdkWindow> {
        self.0.window.clone()
    }

    pub fn get_shared_context(&self) -> Option<Self> {
        self.0.shared.clone()
    }

    pub fn get_debug_enabled(&self) -> bool {
        self.0.options.get().debug
    }

    pub fn get_forward_compatible(&self) -> bool {
        self.0.options.get().forward
    }

    pub fn get_required_version(&self) -> (i32, i32) {
        self.0.options.get().required_version()
    }

    pub fn get_use_es(&self) -> bool {
        self.0
            .native
            .borrow()
            .as_ref()
            .is_some_and(|native| native.api() == GdkGlApi::Es)
    }

    pub fn get_version(&self) -> Result<(i32, i32), GdkGlError> {
        self.realized()?;
        Ok(self
            .0
            .info
            .borrow()
            .as_ref()
            .map_or((0, 0), |info| (info.major, info.minor)))
    }

    pub fn is_legacy(&self) -> Result<bool, GdkGlError> {
        let native = self.realized()?;
        Ok(self
            .0
            .info
            .borrow()
            .as_ref()
            .map_or(native.legacy(), |info| info.legacy))
    }

    pub fn set_debug_enabled(&self, enabled: bool) -> Result<(), GdkGlError> {
        self.configure(|options| {
            options.debug = enabled;
            Ok(())
        })
    }

    pub fn set_forward_compatible(&self, enabled: bool) -> Result<(), GdkGlError> {
        self.configure(|options| {
            options.forward = enabled;
            Ok(())
        })
    }

    pub fn set_use_es(&self, use_es: i32) -> Result<(), GdkGlError> {
        self.configure(|options| {
            options.use_es = use_es;
            Ok(())
        })
    }

    pub fn set_required_version(&self, major: i32, minor: i32) -> Result<(), GdkGlError> {
        self.configure(|options| {
            if major == 0 && minor == 0 {
                options.major = 0;
                options.minor = 0;
                return Ok(());
            }
            let requested = major
                .checked_mul(VERSION_RADIX)
                .and_then(|v| v.checked_add(minor))
                .ok_or(GdkGlError::InvalidVersion)?;
            let minimum = if options.use_es > 0 {
                ES_MIN_VERSION
            } else {
                DESKTOP_MIN_VERSION
            };
            let version = requested.max(minimum);
            options.major = version / VERSION_RADIX;
            options.minor = version % VERSION_RADIX;
            Ok(())
        })
    }

    pub fn realize(&self, session: &GdkGlSession) -> Result<(), GdkGlError> {
        session.admit(self)?;
        self.realize_inner(session)
    }

    // As in the source, the first successful selection discovers the GL version; a retirement or
    // inspection error keeps the selection, allowing retry.
    pub fn make_current(&self, session: &GdkGlSession) -> Result<GdkGlContextInfo, GdkGlError> {
        session.admit(self)?;
        self.realize_inner(session)?;
        let native = self.realized()?;
        let previous = session.get_current();
        let previous_native = previous.as_ref().map(GdkGlContext::realized).transpose()?;
        native.make_current()?;
        let retired = session.0.current.borrow_mut().replace(self.clone());
        drop(retired);
        if let Some(previous) = previous_native.as_deref() {
            previous.retire_other_api(native.api())?;
        }
        if let Some(info) = self.0.info.borrow().clone() {
            return Ok(info);
        }
        let info = native.inspect()?;
        *self.0.info.borrow_mut() = Some(info.clone());
        Ok(info)
    }

    pub fn info(&self) -> Option<GdkGlContextInfo> {
        self.0.info.borrow().clone()
    }

    fn configure(
        &self,
        edit: impl FnOnce(&mut ContextOptions) -> Result<(), GdkGlError>,
    ) -> Result<(), GdkGlError> {
        if self.0.native.borrow().is_some() {
            return Err(GdkGlError::AlreadyRealized);
        }
        let mut options = self.0.options.get();
        edit(&mut options)?;
        self.0.options.set(options);
        Ok(())
    }

    fn realized(&self) -> Result<Rc<driver::Context>, GdkGlError> {
        self.0
            .native
            .borrow()
            .clone()
            .ok_or(GdkGlError::NotRealized)
    }

    fn realize_inner(&self, session: &GdkGlSession) -> Result<(), GdkGlError> {
        if self.0.native.borrow().is_some() {
            return Ok(());
        }
        if self.0.window.as_ref().is_some_and(GdkWindow::is_destroyed) {
            return Err(GdkGlError::WindowDestroyed);
        }
        let flags = program_gl_flags(self.0.program.as_ref());
        if flags.contains(GdkGlFlags::DISABLE) {
            return Err(gl_disabled());
        }
        let mut options = self.0.options.get();
        if options.use_es < 0 && flags.contains(GdkGlFlags::GLES) {
            options.use_es = 1;
        }
        options.force_legacy |= flags.contains(GdkGlFlags::LEGACY);
        let shared = if let Some(shared) = &self.0.shared {
            shared.realize_inner(session)?;
            Some(shared.realized()?)
        } else {
            None
        };
        let native = driver::Context::create(
            session.driver()?,
            options,
            shared.as_deref(),
            self.0.framebuffer.get(),
        )?;
        options.use_es = i32::from(native.api() == GdkGlApi::Es);
        self.0.options.set(options);
        *self.0.native.borrow_mut() = Some(Rc::new(native));
        Ok(())
    }
}

impl GdkWindow {
    // The returned context is unrealized. Only its shared backing context is
    // realized here; this operation does not bind it as the thread's current GL.
    pub async fn create_gl_context(
        &self,
        session: &GdkGlSession,
    ) -> Result<GdkGlContext, GdkWindowGlError> {
        let candidate = session.create_context(Some(self), None)?;
        let observation = self.gl_visual_config().await.map_err(|error| {
            if glx_missing(&error) {
                GdkGlError::Unavailable(GL_NOT_AVAILABLE.to_owned()).into()
            } else {
                GdkWindowGlError::Window(Box::new(error))
            }
        })?;
        session.admit(&candidate)?;
        if self.is_destroyed() {
            return Err(GdkGlError::WindowDestroyed.into());
        }
        session.0.paint_contexts.borrow_mut().retain(|context| {
            context
                .0
                .window
                .as_ref()
                .is_some_and(|window| !window.is_destroyed())
        });
        let format = GdkGlFramebufferFormat {
            rgba_bits: observation.rgba_bits,
            buffer_bits: observation.buffer_bits,
            depth_bits: observation.depth_bits,
            stencil_bits: observation.stencil_bits,
            aux_buffers: observation.aux_buffers,
            accum_bits: observation.accum_bits,
            sample_buffers: observation.sample_buffers,
            samples: observation.samples,
        };
        let existing = session
            .0
            .paint_contexts
            .borrow()
            .iter()
            .find(|context| {
                context
                    .0
                    .window
                    .as_ref()
                    .is_some_and(|window| window.shares_object_with(self))
            })
            .cloned();
        let paint = match existing {
            Some(context) => context,
            None => {
                candidate.0.framebuffer.set(Some(format));
                candidate.realize_inner(session)?;
                session
                    .0
                    .paint_contexts
                    .borrow_mut()
                    .push(candidate.clone());
                candidate
            }
        };
        let context = session.create_context(Some(self), Some(&paint))?;
        context.0.framebuffer.set(Some(format));
        Ok(context)
    }
}

#[allow(unsafe_code)]
mod driver {
    use super::{
        ContextOptions, GdkGlApi, GdkGlBufferOptions, GdkGlContextInfo, GdkGlError,
        GdkGlExecutionIdentity, GdkGlFramebufferFormat,
    };
    use libloading::Library;
    use std::ffi::{CStr, c_char, c_void};
    use std::ptr;
    use std::rc::Rc;
    use std::sync::{Arc, Condvar, Mutex, Weak};

    const EGL_FALSE: u32 = 0;
    const EGL_NONE: i32 = 0x3038;
    const EGL_EXTENSIONS: i32 = 0x3055;
    const EGL_CLIENT_APIS: i32 = 0x308d;
    const EGL_PLATFORM_SURFACELESS_MESA: u32 = 0x31dd;
    const EGL_OPENGL_API: u32 = 0x30a2;
    const EGL_OPENGL_ES_API: u32 = 0x30a0;
    const EGL_SURFACE_TYPE: i32 = 0x3033;
    const EGL_PBUFFER_BIT: i32 = 0x0001;
    const EGL_RENDERABLE_TYPE: i32 = 0x3040;
    const EGL_OPENGL_BIT: i32 = 0x0008;
    const EGL_OPENGL_ES2_BIT: i32 = 0x0004;
    const EGL_OPENGL_ES3_BIT: i32 = 0x0040;
    const EGL_BUFFER_SIZE: i32 = 0x3020;
    const EGL_DEPTH_SIZE: i32 = 0x3025;
    const EGL_STENCIL_SIZE: i32 = 0x3026;
    const EGL_SAMPLE_BUFFERS: i32 = 0x3032;
    const EGL_SAMPLES: i32 = 0x3031;
    const EGL_RED_SIZE: i32 = 0x3024;
    const EGL_GREEN_SIZE: i32 = 0x3023;
    const EGL_BLUE_SIZE: i32 = 0x3022;
    const EGL_ALPHA_SIZE: i32 = 0x3021;
    const COLOR_BITS: i32 = 8;
    const EGL_WIDTH: i32 = 0x3057;
    const EGL_HEIGHT: i32 = 0x3056;
    const PBUFFER_EDGE: i32 = 1;
    const EGL_CONTEXT_MAJOR_VERSION: i32 = 0x3098;
    const EGL_CONTEXT_MINOR_VERSION: i32 = 0x30fb;
    const EGL_CONTEXT_FLAGS_KHR: i32 = 0x30fc;
    const EGL_CONTEXT_OPENGL_PROFILE_MASK: i32 = 0x30fd;
    const EGL_CONTEXT_OPENGL_DEBUG: i32 = 0x31b0;
    const EGL_CONTEXT_OPENGL_FORWARD_COMPATIBLE: i32 = 0x31b1;
    const EGL_CONTEXT_OPENGL_DEBUG_BIT: i32 = 0x0001;
    const EGL_CONTEXT_OPENGL_FORWARD_COMPATIBLE_BIT: i32 = 0x0002;
    const EGL_CONTEXT_OPENGL_CORE_PROFILE_BIT: i32 = 0x0001;
    const GL_VENDOR: u32 = 0x1f00;
    const GL_RENDERER: u32 = 0x1f01;
    const GL_VERSION: u32 = 0x1f02;
    const GL_CONTEXT_PROFILE_MASK: u32 = 0x9126;
    const GL_CONTEXT_CORE_PROFILE_BIT: i32 = 0x0001;
    const EGL_MIN_VERSION: (i32, i32) = (1, 4);
    const EGL_CORE_CONTEXT_VERSION: (i32, i32) = (1, 5);
    const GL_CORE_PROFILE_VERSION: (i32, i32) = (3, 2);

    type Handle = *mut c_void;
    type GetError = unsafe extern "system" fn() -> i32;
    type QueryString = unsafe extern "system" fn(Handle, i32) -> *const c_char;
    type GetProcAddress =
        unsafe extern "system" fn(*const c_char) -> Option<unsafe extern "system" fn()>;
    type GetPlatformDisplay = unsafe extern "system" fn(u32, Handle, *const isize) -> Handle;
    type GetPlatformDisplayExt = unsafe extern "system" fn(u32, Handle, *const i32) -> Handle;
    type Initialize = unsafe extern "system" fn(Handle, *mut i32, *mut i32) -> u32;
    type Terminate = unsafe extern "system" fn(Handle) -> u32;
    type BindApi = unsafe extern "system" fn(u32) -> u32;
    type QueryApi = unsafe extern "system" fn() -> u32;
    type ChooseConfig =
        unsafe extern "system" fn(Handle, *const i32, *mut Handle, i32, *mut i32) -> u32;
    type GetConfigAttrib = unsafe extern "system" fn(Handle, Handle, i32, *mut i32) -> u32;
    type CreateContext = unsafe extern "system" fn(Handle, Handle, Handle, *const i32) -> Handle;
    type DestroyContext = unsafe extern "system" fn(Handle, Handle) -> u32;
    type CreatePbuffer = unsafe extern "system" fn(Handle, Handle, *const i32) -> Handle;
    type DestroySurface = unsafe extern "system" fn(Handle, Handle) -> u32;
    type MakeCurrent = unsafe extern "system" fn(Handle, Handle, Handle, Handle) -> u32;
    type GetCurrentContext = unsafe extern "system" fn() -> Handle;
    type GetCurrentDisplay = unsafe extern "system" fn() -> Handle;
    type GetCurrentSurface = unsafe extern "system" fn(i32) -> Handle;
    type GlGetString = unsafe extern "system" fn(u32) -> *const u8;
    type GlGetInteger = unsafe extern "system" fn(u32, *mut i32);

    struct Dispatch {
        get_error: GetError,
        query_string: QueryString,
        get_proc_address: GetProcAddress,
        initialize: Initialize,
        terminate: Terminate,
        bind_api: BindApi,
        query_api: QueryApi,
        choose_config: ChooseConfig,
        get_config_attrib: GetConfigAttrib,
        create_context: CreateContext,
        destroy_context: DestroyContext,
        create_pbuffer: CreatePbuffer,
        destroy_surface: DestroySurface,
        make_current: MakeCurrent,
        get_current_context: GetCurrentContext,
        get_current_display: GetCurrentDisplay,
        get_current_surface: GetCurrentSurface,
    }

    // EGL returns the same surfaceless display to independent callers; serialize lease
    // init/termination. Handles are EGL address integers; contexts stay Rc.
    enum LeaseState {
        Empty,
        Live(Weak<Display>),
    }

    static DISPLAY_LEASE: (Mutex<LeaseState>, Condvar) =
        (Mutex::new(LeaseState::Empty), Condvar::new());

    pub(super) struct Display {
        handle: usize,
        dispatch: Dispatch,
        desktop: bool,
        es: bool,
        core_context_attributes: bool,
        registered: bool,
        desktop_library: Option<Library>,
        es_library: Option<Library>,
        library: Library,
    }

    impl Display {
        pub(super) fn open() -> Result<Arc<Self>, GdkGlError> {
            let (mutex, changed) = &DISPLAY_LEASE;
            let mut state = mutex.lock().unwrap_or_else(|error| error.into_inner());
            loop {
                match &*state {
                    LeaseState::Live(weak) => {
                        if let Some(display) = weak.upgrade() {
                            return Ok(display);
                        }
                        state = changed
                            .wait(state)
                            .unwrap_or_else(|error| error.into_inner());
                    }
                    LeaseState::Empty => {
                        let mut display = Self::load()?;
                        display.registered = true;
                        let display = Arc::new(display);
                        *state = LeaseState::Live(Arc::downgrade(&display));
                        return Ok(display);
                    }
                }
            }
        }

        fn load() -> Result<Self, GdkGlError> {
            if !cfg!(all(
                target_os = "linux",
                target_arch = "x86_64",
                target_pointer_width = "64"
            )) {
                return Err(GdkGlError::UnsupportedPlatform);
            }
            // The caller explicitly requested an external GPU service. Only the
            // system loader names are accepted; Library owns each dispatch lifetime.
            let library = unsafe { Library::new("libEGL.so.1") }
                .map_err(|error| GdkGlError::Unavailable(error.to_string()))?;
            let dispatch = Dispatch::load(&library)?;
            // EGL owns the returned immutable, terminated strings until its next
            // relevant display mutation. Each string is copied before that point.
            let extensions =
                unsafe { driver_string((dispatch.query_string)(ptr::null_mut(), EGL_EXTENSIONS))? };
            if !extensions
                .split_ascii_whitespace()
                .any(|v| v == "EGL_MESA_platform_surfaceless")
            {
                return Err(GdkGlError::UnsupportedCapability(
                    "EGL_MESA_platform_surfaceless",
                ));
            }
            let display = if let Ok(get_platform) =
                unsafe { library.get::<GetPlatformDisplay>(b"eglGetPlatformDisplay\0") }
            {
                // Null attributes and EGL_DEFAULT_DISPLAY are specified for this platform.
                unsafe { get_platform(EGL_PLATFORM_SURFACELESS_MESA, ptr::null_mut(), ptr::null()) }
            } else {
                let get_platform =
                    unsafe { (dispatch.get_proc_address)(c"eglGetPlatformDisplayEXT".as_ptr()) }
                        .ok_or(GdkGlError::MissingProcedure("eglGetPlatformDisplayEXT"))?;
                // Khronos defines this exact extension function signature. Only
                // this named procedure is converted, while its Library is owned.
                let get_platform: GetPlatformDisplayExt =
                    unsafe { std::mem::transmute(get_platform) };
                unsafe { get_platform(EGL_PLATFORM_SURFACELESS_MESA, ptr::null_mut(), ptr::null()) }
            };
            if display.is_null() {
                return Err(dispatch.error("eglGetPlatformDisplay"));
            }
            let mut version = (0, 0);
            // Output slots are initialized, writable EGLint values; display is native.
            if unsafe { (dispatch.initialize)(display, &mut version.0, &mut version.1) }
                == EGL_FALSE
            {
                return Err(dispatch.error("eglInitialize"));
            }
            let mut result = Self {
                handle: display as usize,
                dispatch,
                desktop: false,
                es: false,
                core_context_attributes: version >= EGL_CORE_CONTEXT_VERSION,
                registered: false,
                desktop_library: None,
                es_library: None,
                library,
            };
            if version < EGL_MIN_VERSION {
                return Err(GdkGlError::UnsupportedCapability("EGL 1.4"));
            }
            // The local unregistered Display also terminates initialized EGL on
            // any subsequent error, without taking the already-held lease mutex.
            let extensions =
                unsafe { driver_string((result.dispatch.query_string)(display, EGL_EXTENSIONS))? };
            if version < EGL_CORE_CONTEXT_VERSION
                && !extensions
                    .split_ascii_whitespace()
                    .any(|v| v == "EGL_KHR_create_context")
            {
                return Err(GdkGlError::UnsupportedCapability("EGL_KHR_create_context"));
            }
            let apis =
                unsafe { driver_string((result.dispatch.query_string)(display, EGL_CLIENT_APIS))? };
            result.desktop = apis.split_ascii_whitespace().any(|v| v == "OpenGL");
            result.es = apis.split_ascii_whitespace().any(|v| v == "OpenGL_ES");
            // Core GL symbols need not be returned by older EGL implementations.
            // These optional system libraries provide the alternative dispatch.
            result.desktop_library = unsafe { Library::new("libOpenGL.so.0") }
                .ok()
                .or_else(|| unsafe { Library::new("libGL.so.1") }.ok());
            result.es_library = unsafe { Library::new("libGLESv2.so.2") }.ok();
            Ok(result)
        }

        fn handle(&self) -> Handle {
            self.handle as Handle
        }

        fn bind(&self, api: GdkGlApi) -> Result<(), GdkGlError> {
            // EGL's API selection is thread-local, and both supported tokens are valid.
            if unsafe { (self.dispatch.bind_api)(api_token(api)) } == EGL_FALSE {
                return Err(self.dispatch.error("eglBindAPI"));
            }
            Ok(())
        }

        fn gl_string_proc(&self, api: GdkGlApi) -> Result<GlGetString, GdkGlError> {
            if let Some(library) = self.gl_library(api) {
                // The named core GL function has the independently declared ABI.
                if let Ok(symbol) = unsafe { library.get::<GlGetString>(b"glGetString\0") } {
                    return Ok(*symbol);
                }
            }
            // A nonnull EGL procedure retains this Display's live system library.
            let procedure = unsafe { (self.dispatch.get_proc_address)(c"glGetString".as_ptr()) }
                .ok_or(GdkGlError::MissingProcedure("glGetString"))?;
            Ok(unsafe {
                std::mem::transmute::<unsafe extern "system" fn(), GlGetString>(procedure)
            })
        }

        fn gl_integer_proc(&self, api: GdkGlApi) -> Result<GlGetInteger, GdkGlError> {
            if let Some(library) = self.gl_library(api) {
                if let Ok(symbol) = unsafe { library.get::<GlGetInteger>(b"glGetIntegerv\0") } {
                    return Ok(*symbol);
                }
            }
            let procedure = unsafe { (self.dispatch.get_proc_address)(c"glGetIntegerv".as_ptr()) }
                .ok_or(GdkGlError::MissingProcedure("glGetIntegerv"))?;
            Ok(unsafe {
                std::mem::transmute::<unsafe extern "system" fn(), GlGetInteger>(procedure)
            })
        }

        fn gl_library(&self, api: GdkGlApi) -> Option<&Library> {
            match api {
                GdkGlApi::Desktop => self.desktop_library.as_ref(),
                GdkGlApi::Es => self.es_library.as_ref(),
            }
        }
    }

    impl Drop for Display {
        fn drop(&mut self) {
            let retire = || {
                // Every native context/surface owns an Arc to this initialized
                // display; the last Arc therefore has no remaining toolkit users.
                unsafe {
                    (self.dispatch.terminate)(self.handle());
                }
            };
            if self.registered {
                let (mutex, changed) = &DISPLAY_LEASE;
                let mut state = mutex.lock().unwrap_or_else(|error| error.into_inner());
                retire();
                *state = LeaseState::Empty;
                changed.notify_all();
            } else {
                retire();
            }
            // All calls above precede automatic system-library field destruction.
            let _keep_dispatch_loaded = &self.library;
        }
    }

    impl Dispatch {
        fn load(library: &Library) -> Result<Self, GdkGlError> {
            macro_rules! egl {
                ($name:literal) => {
                    symbol(library, concat!($name, "\0"))?
                };
            }
            // All fixed names and signatures below are EGL's core ABI. Symbols
            // are copied only into an owner that retains this same Library.
            unsafe {
                Ok(Self {
                    get_error: egl!("eglGetError"),
                    query_string: egl!("eglQueryString"),
                    get_proc_address: egl!("eglGetProcAddress"),
                    initialize: egl!("eglInitialize"),
                    terminate: egl!("eglTerminate"),
                    bind_api: egl!("eglBindAPI"),
                    query_api: egl!("eglQueryAPI"),
                    choose_config: egl!("eglChooseConfig"),
                    get_config_attrib: egl!("eglGetConfigAttrib"),
                    create_context: egl!("eglCreateContext"),
                    destroy_context: egl!("eglDestroyContext"),
                    create_pbuffer: egl!("eglCreatePbufferSurface"),
                    destroy_surface: egl!("eglDestroySurface"),
                    make_current: egl!("eglMakeCurrent"),
                    get_current_context: egl!("eglGetCurrentContext"),
                    get_current_display: egl!("eglGetCurrentDisplay"),
                    get_current_surface: egl!("eglGetCurrentSurface"),
                })
            }
        }

        fn error(&self, operation: &'static str) -> GdkGlError {
            // Read the calling thread's EGL error before any cleanup can replace it.
            GdkGlError::Native {
                operation,
                code: unsafe { (self.get_error)() },
            }
        }
    }

    unsafe fn symbol<T: Copy>(library: &Library, name: &'static str) -> Result<T, GdkGlError> {
        // Callers supply the exact core ABI for a fixed, NUL-terminated name.
        unsafe { library.get::<T>(name.as_bytes()) }
            .map(|symbol| *symbol)
            .map_err(|_| GdkGlError::MissingProcedure(name.trim_end_matches('\0')))
    }

    struct ApiRestore<'a> {
        display: &'a Display,
        previous: u32,
    }

    impl Drop for ApiRestore<'_> {
        fn drop(&mut self) {
            // previous came from EGL on this same caller thread. Creation does
            // not change current draw/read surfaces or the previous native context.
            unsafe {
                (self.display.dispatch.bind_api)(self.previous);
            }
        }
    }

    pub(super) struct Context {
        display: Arc<Display>,
        handle: Handle,
        pbuffer: Handle,
        api: GdkGlApi,
        legacy: bool,
    }

    impl Context {
        pub(super) fn procedure(&self, name: &CStr) -> Result<usize, GdkGlError> {
            let bytes = name.to_bytes();
            if !bytes.starts_with(b"gl") || !bytes.iter().all(u8::is_ascii_alphanumeric) {
                return Err(GdkGlError::UnsupportedCapability("GL procedure name"));
            }
            if !self.is_current() {
                return Err(GdkGlError::NotCurrent);
            }
            if let Some(library) = self.display.gl_library(self.api) {
                // This is only an owned opaque address. It is never invoked with
                // this erased signature; the external caller supplies its real ABI.
                if let Ok(symbol) =
                    unsafe { library.get::<unsafe extern "system" fn()>(name.to_bytes_with_nul()) }
                {
                    return Ok(*symbol as usize);
                }
            }
            unsafe { (self.display.dispatch.get_proc_address)(name.as_ptr()) }
                .map(|procedure| procedure as usize)
                .ok_or(GdkGlError::UnsupportedCapability("GL procedure address"))
        }

        pub(super) fn create(
            display: Arc<Display>,
            options: ContextOptions,
            shared: Option<&Self>,
            format: Option<GdkGlFramebufferFormat>,
        ) -> Result<Self, GdkGlError> {
            let api = if let Some(shared) = shared {
                if !Arc::ptr_eq(&display, &shared.display) {
                    return Err(GdkGlError::WrongDisplay);
                }
                if (options.use_es == 0 && shared.api == GdkGlApi::Es)
                    || (options.use_es > 0 && shared.api == GdkGlApi::Desktop)
                {
                    return Err(GdkGlError::UnsupportedCapability(
                        "incompatible sharing APIs",
                    ));
                }
                shared.api
            } else if options.use_es > 0 || (options.use_es < 0 && !display.desktop) {
                GdkGlApi::Es
            } else {
                GdkGlApi::Desktop
            };
            if !(match api {
                GdkGlApi::Desktop => display.desktop,
                GdkGlApi::Es => display.es,
            }) {
                return Err(GdkGlError::UnsupportedCapability("requested client API"));
            }
            // The previous per-thread API is restored on every creation path.
            let restore = ApiRestore {
                display: &display,
                previous: unsafe { (display.dispatch.query_api)() },
            };
            display.bind(api)?;
            let mut actual_options = options;
            actual_options.use_es = i32::from(api == GdkGlApi::Es);
            let (major, minor) = actual_options.required_version();
            let renderable = match api {
                GdkGlApi::Desktop => EGL_OPENGL_BIT,
                GdkGlApi::Es if major >= 3 => EGL_OPENGL_ES3_BIT,
                GdkGlApi::Es => EGL_OPENGL_ES2_BIT,
            };
            // EGL has no auxiliary or accumulation buffers. A selected GLX
            // format requiring them cannot be reproduced by this detached path.
            if format.is_some_and(|format| format.aux_buffers != 0 || format.accum_bits != [0; 4]) {
                return Err(GdkGlError::UnsupportedCapability(
                    "GLX ancillary buffers in EGL",
                ));
            }
            let rgba = format.map_or([COLOR_BITS; 4], |format| format.rgba_bits.map(i32::from));
            let depth = format.map_or(0, |format| i32::from(format.depth_bits));
            let stencil = format.map_or(0, |format| i32::from(format.stencil_bits));
            let buffer_bits = format.map_or(0, |format| i32::from(format.buffer_bits));
            let sample_buffers = i32::try_from(format.map_or(0, |format| format.sample_buffers))
                .map_err(|_| GdkGlError::InvalidDriverConfig)?;
            let samples = i32::try_from(format.map_or(0, |format| format.samples))
                .map_err(|_| GdkGlError::InvalidDriverConfig)?;
            let expected_format = [
                rgba[0],
                rgba[1],
                rgba[2],
                rgba[3],
                buffer_bits,
                depth,
                stencil,
                sample_buffers,
                samples,
            ];
            let format_attributes = [
                EGL_RED_SIZE,
                EGL_GREEN_SIZE,
                EGL_BLUE_SIZE,
                EGL_ALPHA_SIZE,
                EGL_BUFFER_SIZE,
                EGL_DEPTH_SIZE,
                EGL_STENCIL_SIZE,
                EGL_SAMPLE_BUFFERS,
                EGL_SAMPLES,
            ];
            let config_attributes = [
                EGL_SURFACE_TYPE,
                EGL_PBUFFER_BIT,
                EGL_RENDERABLE_TYPE,
                renderable,
                EGL_RED_SIZE,
                rgba[0],
                EGL_GREEN_SIZE,
                rgba[1],
                EGL_BLUE_SIZE,
                rgba[2],
                EGL_ALPHA_SIZE,
                rgba[3],
                EGL_BUFFER_SIZE,
                buffer_bits,
                EGL_DEPTH_SIZE,
                depth,
                EGL_STENCIL_SIZE,
                stencil,
                EGL_SAMPLE_BUFFERS,
                sample_buffers,
                EGL_SAMPLES,
                samples,
                EGL_NONE,
            ];
            let mut config = ptr::null_mut();
            let mut found = 0;
            if format.is_some() {
                // With zero output capacity EGL writes only the count. Both
                // lists are terminated; the initialized vector is its exact capacity.
                if unsafe {
                    (display.dispatch.choose_config)(
                        display.handle(),
                        config_attributes.as_ptr(),
                        ptr::null_mut(),
                        0,
                        &mut found,
                    )
                } == EGL_FALSE
                {
                    return Err(display.dispatch.error("eglChooseConfig(count)"));
                }
                let count = usize::try_from(found).map_err(|_| GdkGlError::InvalidDriverConfig)?;
                if count == 0 {
                    return Err(GdkGlError::UnsupportedCapability(
                        "window framebuffer configurations",
                    ));
                }
                let mut configs = vec![ptr::null_mut(); count];
                if unsafe {
                    (display.dispatch.choose_config)(
                        display.handle(),
                        config_attributes.as_ptr(),
                        configs.as_mut_ptr(),
                        found,
                        &mut found,
                    )
                } == EGL_FALSE
                {
                    return Err(display.dispatch.error("eglChooseConfig(window)"));
                }
                let written =
                    usize::try_from(found).map_err(|_| GdkGlError::InvalidDriverConfig)?;
                if written > configs.len() {
                    return Err(GdkGlError::InvalidDriverConfig);
                }
                for candidate in configs
                    .into_iter()
                    .take(written)
                    .filter(|value| !value.is_null())
                {
                    let mut actual = format_attributes.map(|_| 0);
                    for (channel, attribute) in actual.iter_mut().zip(format_attributes) {
                        // The config belongs to this live Display and channel is
                        // one initialized writable integer for the synchronous query.
                        if unsafe {
                            (display.dispatch.get_config_attrib)(
                                display.handle(),
                                candidate,
                                attribute,
                                channel,
                            )
                        } == EGL_FALSE
                        {
                            return Err(display.dispatch.error("eglGetConfigAttrib"));
                        }
                    }
                    if actual == expected_format {
                        config = candidate;
                        break;
                    }
                }
            } else {
                // Preserve generic detached-context selection when no native
                // window format was requested; capacity is exactly one handle.
                if unsafe {
                    (display.dispatch.choose_config)(
                        display.handle(),
                        config_attributes.as_ptr(),
                        &mut config,
                        1,
                        &mut found,
                    )
                } == EGL_FALSE
                {
                    return Err(display.dispatch.error("eglChooseConfig"));
                }
            }
            if config.is_null() || found < 1 {
                return Err(GdkGlError::UnsupportedCapability(
                    "matching window pbuffer config",
                ));
            }
            let mut flags = 0;
            if options.debug {
                flags |= EGL_CONTEXT_OPENGL_DEBUG_BIT;
            }
            if options.forward && api == GdkGlApi::Desktop {
                flags |= EGL_CONTEXT_OPENGL_FORWARD_COMPATIBLE_BIT;
            }
            let attributes = [
                EGL_CONTEXT_MAJOR_VERSION,
                major,
                EGL_CONTEXT_MINOR_VERSION,
                minor,
                EGL_CONTEXT_FLAGS_KHR,
                flags,
                EGL_CONTEXT_OPENGL_PROFILE_MASK,
                EGL_CONTEXT_OPENGL_CORE_PROFILE_BIT,
                EGL_NONE,
            ];
            let es_attributes = [
                EGL_CONTEXT_MAJOR_VERSION,
                major,
                EGL_CONTEXT_MINOR_VERSION,
                minor,
                EGL_CONTEXT_FLAGS_KHR,
                flags,
                EGL_NONE,
            ];
            let core_attributes = [
                EGL_CONTEXT_MAJOR_VERSION,
                major,
                EGL_CONTEXT_MINOR_VERSION,
                minor,
                EGL_CONTEXT_OPENGL_DEBUG,
                i32::from(options.debug),
                EGL_CONTEXT_OPENGL_FORWARD_COMPATIBLE,
                i32::from(options.forward),
                EGL_CONTEXT_OPENGL_PROFILE_MASK,
                EGL_CONTEXT_OPENGL_CORE_PROFILE_BIT,
                EGL_NONE,
            ];
            let core_es_attributes = [
                EGL_CONTEXT_MAJOR_VERSION,
                major,
                EGL_CONTEXT_MINOR_VERSION,
                minor,
                EGL_CONTEXT_OPENGL_DEBUG,
                i32::from(options.debug),
                EGL_NONE,
            ];
            let legacy_attributes = [EGL_NONE];
            let share = shared.map_or(ptr::null_mut(), |context| context.handle);
            let mut legacy = api == GdkGlApi::Desktop && options.force_legacy
                || shared.is_some_and(|context| context.legacy);
            let requested_attributes: &[i32] = if legacy {
                &legacy_attributes
            } else if display.core_context_attributes && api == GdkGlApi::Es {
                &core_es_attributes
            } else if display.core_context_attributes {
                &core_attributes
            } else if api == GdkGlApi::Es {
                &es_attributes
            } else {
                &attributes
            };
            // Share handles are borrowed from live contexts on this same display.
            let mut handle = unsafe {
                (display.dispatch.create_context)(
                    display.handle(),
                    config,
                    share,
                    requested_attributes.as_ptr(),
                )
            };
            if handle.is_null() && api == GdkGlApi::Desktop && !legacy {
                // Source GDK also retries a legacy context after core creation fails.
                let _original_error = display.dispatch.error("eglCreateContext(core)");
                handle = unsafe {
                    (display.dispatch.create_context)(
                        display.handle(),
                        config,
                        share,
                        legacy_attributes.as_ptr(),
                    )
                };
                legacy = true;
            }
            if handle.is_null() {
                return Err(display.dispatch.error("eglCreateContext"));
            }
            let pbuffer_attributes = [EGL_WIDTH, PBUFFER_EDGE, EGL_HEIGHT, PBUFFER_EDGE, EGL_NONE];
            let pbuffer = unsafe {
                (display.dispatch.create_pbuffer)(
                    display.handle(),
                    config,
                    pbuffer_attributes.as_ptr(),
                )
            };
            if pbuffer.is_null() {
                let error = display.dispatch.error("eglCreatePbufferSurface");
                unsafe {
                    (display.dispatch.destroy_context)(display.handle(), handle);
                }
                return Err(error);
            }
            drop(restore);
            Ok(Self {
                display,
                handle,
                pbuffer,
                api,
                legacy,
            })
        }

        pub(super) fn api(&self) -> GdkGlApi {
            self.api
        }

        pub(super) fn legacy(&self) -> bool {
            self.legacy
        }

        pub(super) fn is_current(&self) -> bool {
            // eglGetCurrentContext addresses the currently bound client API.
            unsafe {
                (self.display.dispatch.query_api)() == api_token(self.api)
                    && (self.display.dispatch.get_current_context)() == self.handle
            }
        }

        pub(super) fn clear_current(&self) -> Result<(), GdkGlError> {
            if !self.is_current() {
                return Err(GdkGlError::NotCurrent);
            }
            // Unbind only the actual owned current context; no host display settings change.
            if unsafe {
                (self.display.dispatch.make_current)(
                    self.display.handle(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            } == EGL_FALSE
            {
                return Err(self.display.dispatch.error("eglMakeCurrent(clear)"));
            }
            Ok(())
        }

        pub(super) fn make_current(&self) -> Result<(), GdkGlError> {
            if self.is_current() {
                return Ok(());
            }
            let old_api = unsafe { (self.display.dispatch.query_api)() };
            self.display.bind(self.api)?;
            if unsafe {
                (self.display.dispatch.make_current)(
                    self.display.handle(),
                    self.pbuffer,
                    self.pbuffer,
                    self.handle,
                )
            } == EGL_FALSE
            {
                let error = self.display.dispatch.error("eglMakeCurrent");
                unsafe {
                    (self.display.dispatch.bind_api)(old_api);
                }
                return Err(error);
            }
            Ok(())
        }

        pub(super) fn retire_other_api(&self, selected_api: GdkGlApi) -> Result<(), GdkGlError> {
            if self.api != selected_api {
                // EGL has separate current state per API. Retire the session's
                // former API selection while preserving the newly committed one.
                let restore = ApiRestore {
                    display: &self.display,
                    previous: api_token(selected_api),
                };
                self.display.bind(self.api)?;
                if self.is_current() {
                    self.clear_current()?;
                }
                drop(restore);
            }
            Ok(())
        }

        pub(super) fn inspect(&self) -> Result<GdkGlContextInfo, GdkGlError> {
            if !self.is_current() {
                return Err(GdkGlError::NotCurrent);
            }
            let get_string = self.display.gl_string_proc(self.api)?;
            // These are immutable GL strings belonging to this actual current
            // context. Copy before any subsequent GL mutation or context release.
            let vendor = unsafe { driver_string(get_string(GL_VENDOR).cast())? };
            let renderer = unsafe { driver_string(get_string(GL_RENDERER).cast())? };
            let version_string = unsafe { driver_string(get_string(GL_VERSION).cast())? };
            let version = gl_version(&version_string)?;
            let mut legacy = self.legacy;
            if self.api == GdkGlApi::Desktop {
                legacy |= version < GL_CORE_PROFILE_VERSION;
                if version >= GL_CORE_PROFILE_VERSION {
                    let get_integer = self.display.gl_integer_proc(self.api)?;
                    let mut mask = 0;
                    // This token exists in desktop GL >=3.2; one GLint is written.
                    unsafe {
                        get_integer(GL_CONTEXT_PROFILE_MASK, &mut mask);
                    }
                    legacy |= mask & GL_CONTEXT_CORE_PROFILE_BIT == 0;
                }
            }
            let lower = renderer.to_ascii_lowercase();
            let execution_identity = if [
                "llvmpipe",
                "softpipe",
                "swiftshader",
                "swrast",
                "software rasterizer",
            ]
            .iter()
            .any(|name| lower.contains(name))
            {
                GdkGlExecutionIdentity::KnownSoftware
            } else {
                GdkGlExecutionIdentity::Unclassified
            };
            Ok(GdkGlContextInfo {
                api: self.api,
                major: version.0,
                minor: version.1,
                legacy,
                vendor,
                renderer,
                version_string,
                execution_identity,
            })
        }
    }

    impl Drop for Context {
        fn drop(&mut self) {
            // Context is !Send and cannot be current on another toolkit thread.
            // Inspect its API without leaving a different API selected afterwards.
            let restore = ApiRestore {
                display: &self.display,
                previous: unsafe { (self.display.dispatch.query_api)() },
            };
            if self.display.bind(self.api).is_ok() && self.is_current() {
                let _ = self.clear_current();
            }
            unsafe {
                (self.display.dispatch.destroy_context)(self.display.handle(), self.handle);
                (self.display.dispatch.destroy_surface)(self.display.handle(), self.pbuffer);
            }
            drop(restore);
        }
    }

    const EGL_DRAW: i32 = 0x3059;
    const EGL_READ: i32 = 0x305a;
    const GL_FRAMEBUFFER: u32 = 0x8d40;
    const GL_RENDERBUFFER: u32 = 0x8d41;
    const GL_COLOR_ATTACHMENT0: u32 = 0x8ce0;
    const GL_DEPTH_ATTACHMENT: u32 = 0x8d00;
    const GL_STENCIL_ATTACHMENT: u32 = 0x8d20;
    const GL_FRAMEBUFFER_COMPLETE: u32 = 0x8cd5;
    const GL_TEXTURE_2D: u32 = 0x0de1;
    const GL_RGBA8: u32 = 0x8058;
    const GL_RGB8: u32 = 0x8051;
    const GL_DEPTH_COMPONENT24: u32 = 0x81a6;
    const GL_DEPTH24_STENCIL8: u32 = 0x88f0;
    const GL_RGBA: u32 = 0x1908;
    const GL_UNSIGNED_BYTE: u32 = 0x1401;
    const GL_TEXTURE_MIN_FILTER: u32 = 0x2801;
    const GL_TEXTURE_MAG_FILTER: u32 = 0x2800;
    const GL_NEAREST: i32 = 0x2600;
    const GL_PACK_ALIGNMENT: u32 = 0x0d05;
    const GL_PACK_ROW_LENGTH: u32 = 0x0d02;
    const GL_PACK_SKIP_ROWS: u32 = 0x0d03;
    const GL_PACK_SKIP_PIXELS: u32 = 0x0d04;
    const GL_PACK_SWAP_BYTES: u32 = 0x0d00;
    const GL_PIXEL_PACK_BUFFER: u32 = 0x88eb;
    const GL_PIXEL_UNPACK_BUFFER: u32 = 0x88ec;
    const GL_PIXEL_PACK_BUFFER_BINDING: u32 = 0x88ed;
    const GL_PIXEL_UNPACK_BUFFER_BINDING: u32 = 0x88ef;
    const GL_COLOR_BUFFER_BIT: u32 = 0x00004000;
    const GL_DEPTH_BUFFER_BIT: u32 = 0x00000100;
    const GL_STENCIL_BUFFER_BIT: u32 = 0x00000400;
    const FRAMEBUFFER_MIN_VERSION: (i32, i32) = (3, 0);

    type GenObjects = unsafe extern "system" fn(i32, *mut u32);
    type DeleteObjects = unsafe extern "system" fn(i32, *const u32);
    type BindObject = unsafe extern "system" fn(u32, u32);
    type TextureParameter = unsafe extern "system" fn(u32, u32, i32);
    type TextureImage =
        unsafe extern "system" fn(u32, i32, i32, i32, i32, i32, u32, u32, *const c_void);
    type RenderbufferStorage = unsafe extern "system" fn(u32, u32, i32, i32);
    type FramebufferTexture = unsafe extern "system" fn(u32, u32, u32, u32, i32);
    type FramebufferRenderbuffer = unsafe extern "system" fn(u32, u32, u32, u32);
    type CheckFramebuffer = unsafe extern "system" fn(u32) -> u32;
    type PixelStore = unsafe extern "system" fn(u32, i32);
    type ReadPixels = unsafe extern "system" fn(i32, i32, i32, i32, u32, u32, *mut c_void);
    type Viewport = unsafe extern "system" fn(i32, i32, i32, i32);
    type ClearColor = unsafe extern "system" fn(f32, f32, f32, f32);
    type Clear = unsafe extern "system" fn(u32);
    type GlGetError = unsafe extern "system" fn() -> u32;

    struct FramebufferDispatch {
        gen_framebuffers: GenObjects,
        delete_framebuffers: DeleteObjects,
        bind_framebuffer: BindObject,
        gen_renderbuffers: GenObjects,
        delete_renderbuffers: DeleteObjects,
        bind_renderbuffer: BindObject,
        renderbuffer_storage: RenderbufferStorage,
        gen_textures: GenObjects,
        delete_textures: DeleteObjects,
        bind_texture: BindObject,
        texture_parameter: TextureParameter,
        texture_image: TextureImage,
        framebuffer_texture: FramebufferTexture,
        framebuffer_renderbuffer: FramebufferRenderbuffer,
        check_framebuffer: CheckFramebuffer,
        get_integer: GlGetInteger,
        pixel_store: PixelStore,
        bind_buffer: BindObject,
        read_pixels: ReadPixels,
        viewport: Viewport,
        clear_color: ClearColor,
        clear: Clear,
        get_error: GlGetError,
    }

    impl FramebufferDispatch {
        fn load(context: &Context) -> Result<Self, GdkGlError> {
            let display = &context.display;
            let api = context.api;
            macro_rules! gl {
                ($name:literal) => {
                    gl_symbol(display, api, concat!($name, "\0"))?
                };
            }
            // Each fixed procedure name below is paired with its exact OpenGL
            // core signature; Framebuffer retains the context and driver libraries.
            unsafe {
                Ok(Self {
                    gen_framebuffers: gl!("glGenFramebuffers"),
                    delete_framebuffers: gl!("glDeleteFramebuffers"),
                    bind_framebuffer: gl!("glBindFramebuffer"),
                    gen_renderbuffers: gl!("glGenRenderbuffers"),
                    delete_renderbuffers: gl!("glDeleteRenderbuffers"),
                    bind_renderbuffer: gl!("glBindRenderbuffer"),
                    renderbuffer_storage: gl!("glRenderbufferStorage"),
                    gen_textures: gl!("glGenTextures"),
                    delete_textures: gl!("glDeleteTextures"),
                    bind_texture: gl!("glBindTexture"),
                    texture_parameter: gl!("glTexParameteri"),
                    texture_image: gl!("glTexImage2D"),
                    framebuffer_texture: gl!("glFramebufferTexture2D"),
                    framebuffer_renderbuffer: gl!("glFramebufferRenderbuffer"),
                    check_framebuffer: gl!("glCheckFramebufferStatus"),
                    get_integer: display.gl_integer_proc(api)?,
                    pixel_store: gl!("glPixelStorei"),
                    bind_buffer: gl!("glBindBuffer"),
                    read_pixels: gl!("glReadPixels"),
                    viewport: gl!("glViewport"),
                    clear_color: gl!("glClearColor"),
                    clear: gl!("glClear"),
                    get_error: gl!("glGetError"),
                })
            }
        }

        fn result(&self) -> Result<(), GdkGlError> {
            // An earlier application error may also be observed here; never
            // silently return pixels after a failed GL operation.
            let code = unsafe { (self.get_error)() };
            if code == 0 {
                Ok(())
            } else {
                Err(GdkGlError::Gl(code))
            }
        }
    }

    unsafe fn gl_symbol<T: Copy>(
        display: &Display,
        api: GdkGlApi,
        name: &'static str,
    ) -> Result<T, GdkGlError> {
        let description = name.trim_end_matches('\0');
        let name = CStr::from_bytes_with_nul(name.as_bytes())
            .map_err(|_| GdkGlError::MissingProcedure(description))?;
        if let Some(library) = display.gl_library(api) {
            if let Ok(symbol) = unsafe { library.get::<T>(name.to_bytes_with_nul()) } {
                return Ok(*symbol);
            }
        }
        let procedure = unsafe { (display.dispatch.get_proc_address)(name.as_ptr()) }
            .ok_or(GdkGlError::MissingProcedure(description))?;
        // All callers use a concrete function pointer of the named procedure's
        // ABI. No arbitrary value types or user-supplied type/name pairs enter here.
        Ok(unsafe { std::mem::transmute_copy(&procedure) })
    }

    struct CurrentRestore<'a> {
        context: &'a Context,
        previous_api: u32,
        previous_display: Handle,
        previous_context: Handle,
        previous_draw: Handle,
        previous_read: Handle,
    }

    impl<'a> CurrentRestore<'a> {
        fn enter(context: &'a Context) -> Result<Self, GdkGlError> {
            let dispatch = &context.display.dispatch;
            let previous_api = unsafe { (dispatch.query_api)() };
            let api_restore = ApiRestore {
                display: &context.display,
                previous: previous_api,
            };
            context.display.bind(context.api)?;
            // Capture the target API's current state, which can differ from the
            // API selected on entry. No callbacks run before restoring this state.
            let restore = Self {
                context,
                previous_api,
                previous_display: unsafe { (dispatch.get_current_display)() },
                previous_context: unsafe { (dispatch.get_current_context)() },
                previous_draw: unsafe { (dispatch.get_current_surface)(EGL_DRAW) },
                previous_read: unsafe { (dispatch.get_current_surface)(EGL_READ) },
            };
            context.make_current()?;
            std::mem::forget(api_restore);
            Ok(restore)
        }
    }

    impl Drop for CurrentRestore<'_> {
        fn drop(&mut self) {
            let dispatch = &self.context.display.dispatch;
            // These borrowed EGL objects cannot be retired by callbacks during this synchronous
            // operation; restore the target API state, then the original selection.
            unsafe {
                (dispatch.bind_api)(api_token(self.context.api));
                (dispatch.make_current)(
                    if self.previous_context.is_null() {
                        self.context.display.handle()
                    } else {
                        self.previous_display
                    },
                    self.previous_draw,
                    self.previous_read,
                    self.previous_context,
                );
                (dispatch.bind_api)(self.previous_api);
            }
        }
    }

    pub(super) struct Framebuffer {
        context: Rc<Context>,
        dispatch: FramebufferDispatch,
        options: GdkGlBufferOptions,
        framebuffer: u32,
        color: u32,
        depth_stencil: u32,
    }

    impl Framebuffer {
        pub(super) fn create(
            context: Rc<Context>,
            options: GdkGlBufferOptions,
        ) -> Result<Self, GdkGlError> {
            use crate::surface::MAX_SURFACE_PIXELS;
            if !context.is_current() {
                return Err(GdkGlError::NotCurrent);
            }
            if options.width == 0
                || options.height == 0
                || options.width > i32::MAX as u32
                || options.height > i32::MAX as u32
                || u64::from(options.width) * u64::from(options.height) > MAX_SURFACE_PIXELS
            {
                return Err(GdkGlError::InvalidDimensions);
            }
            let info = context.inspect()?;
            if (info.major, info.minor) < FRAMEBUFFER_MIN_VERSION {
                return Err(GdkGlError::UnsupportedCapability(
                    "GL3 framebuffer storage/readback",
                ));
            }
            let dispatch = FramebufferDispatch::load(&context)?;
            let mut result = Self {
                context,
                dispatch,
                options,
                framebuffer: 0,
                color: 0,
                depth_stencil: 0,
            };
            let gl = &result.dispatch;
            // Output slots are owned GLuints. All storage sizes have passed the
            // signed native dimension and shared bounded surface admissions.
            unsafe {
                (gl.gen_framebuffers)(1, &mut result.framebuffer);
                (gl.bind_framebuffer)(GL_FRAMEBUFFER, result.framebuffer);
                if options.alpha {
                    (gl.gen_textures)(1, &mut result.color);
                    (gl.bind_texture)(GL_TEXTURE_2D, result.color);
                    (gl.texture_parameter)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
                    (gl.texture_parameter)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
                    let mut old_unpack = 0;
                    (gl.get_integer)(GL_PIXEL_UNPACK_BUFFER_BINDING, &mut old_unpack);
                    (gl.bind_buffer)(GL_PIXEL_UNPACK_BUFFER, 0);
                    (gl.texture_image)(
                        GL_TEXTURE_2D,
                        0,
                        GL_RGBA8 as i32,
                        options.width as i32,
                        options.height as i32,
                        0,
                        GL_RGBA,
                        GL_UNSIGNED_BYTE,
                        ptr::null(),
                    );
                    (gl.bind_buffer)(GL_PIXEL_UNPACK_BUFFER, old_unpack as u32);
                    (gl.framebuffer_texture)(
                        GL_FRAMEBUFFER,
                        GL_COLOR_ATTACHMENT0,
                        GL_TEXTURE_2D,
                        result.color,
                        0,
                    );
                } else {
                    (gl.gen_renderbuffers)(1, &mut result.color);
                    (gl.bind_renderbuffer)(GL_RENDERBUFFER, result.color);
                    (gl.renderbuffer_storage)(
                        GL_RENDERBUFFER,
                        GL_RGB8,
                        options.width as i32,
                        options.height as i32,
                    );
                    (gl.framebuffer_renderbuffer)(
                        GL_FRAMEBUFFER,
                        GL_COLOR_ATTACHMENT0,
                        GL_RENDERBUFFER,
                        result.color,
                    );
                }
                if options.depth || options.stencil {
                    (gl.gen_renderbuffers)(1, &mut result.depth_stencil);
                    (gl.bind_renderbuffer)(GL_RENDERBUFFER, result.depth_stencil);
                    (gl.renderbuffer_storage)(
                        GL_RENDERBUFFER,
                        if options.stencil {
                            GL_DEPTH24_STENCIL8
                        } else {
                            GL_DEPTH_COMPONENT24
                        },
                        options.width as i32,
                        options.height as i32,
                    );
                    if options.depth {
                        (gl.framebuffer_renderbuffer)(
                            GL_FRAMEBUFFER,
                            GL_DEPTH_ATTACHMENT,
                            GL_RENDERBUFFER,
                            result.depth_stencil,
                        );
                    }
                    if options.stencil {
                        (gl.framebuffer_renderbuffer)(
                            GL_FRAMEBUFFER,
                            GL_STENCIL_ATTACHMENT,
                            GL_RENDERBUFFER,
                            result.depth_stencil,
                        );
                    }
                }
            }
            if result.framebuffer == 0
                || result.color == 0
                || ((options.depth || options.stencil) && result.depth_stencil == 0)
            {
                gl.result()?;
                return Err(GdkGlError::UnsupportedCapability(
                    "GL framebuffer object names",
                ));
            }
            let status = unsafe { (gl.check_framebuffer)(GL_FRAMEBUFFER) };
            if status != GL_FRAMEBUFFER_COMPLETE {
                return Err(GdkGlError::FramebufferIncomplete(status));
            }
            gl.result()?;
            Ok(result)
        }

        pub(super) fn attach(&self) -> Result<(), GdkGlError> {
            if !self.context.is_current() {
                return Err(GdkGlError::NotCurrent);
            }
            unsafe {
                (self.dispatch.bind_framebuffer)(GL_FRAMEBUFFER, self.framebuffer);
            }
            self.dispatch.result()
        }

        pub(super) fn viewport(&self) -> Result<(), GdkGlError> {
            self.attach()?;
            unsafe {
                (self.dispatch.viewport)(
                    0,
                    0,
                    self.options.width as i32,
                    self.options.height as i32,
                );
            }
            self.dispatch.result()
        }

        pub(super) fn clear(&self, color: [f32; 4]) -> Result<(), GdkGlError> {
            self.attach()?;
            let mut mask = GL_COLOR_BUFFER_BIT;
            if self.options.depth {
                mask |= GL_DEPTH_BUFFER_BIT;
            }
            if self.options.stencil {
                mask |= GL_STENCIL_BUFFER_BIT;
            }
            unsafe {
                (self.dispatch.clear_color)(color[0], color[1], color[2], color[3]);
                (self.dispatch.clear)(mask);
            }
            self.dispatch.result()
        }

        pub(super) fn read_pixels(&self) -> Result<crate::surface::CpuSurface, GdkGlError> {
            use crate::geometry::PixelDimensions;
            use crate::surface::{CpuSurface, RGBA_CHANNEL_COUNT, RgbaPixel};
            self.attach()?;
            let count = self.options.width as usize * self.options.height as usize;
            let mut bytes = vec![0_u8; count * RGBA_CHANNEL_COUNT];
            let gl = &self.dispatch;
            let mut old_buffer = 0;
            let parameters = [
                GL_PACK_ALIGNMENT,
                GL_PACK_ROW_LENGTH,
                GL_PACK_SKIP_ROWS,
                GL_PACK_SKIP_PIXELS,
            ];
            let mut previous = [0; 4];
            let mut old_swap = 0;
            // Reset every pack parameter that could expand a client-memory write; restore a bound
            // PBO and pack policy after synchronous IO.
            unsafe {
                (gl.get_integer)(GL_PIXEL_PACK_BUFFER_BINDING, &mut old_buffer);
                (gl.bind_buffer)(GL_PIXEL_PACK_BUFFER, 0);
                for (index, parameter) in parameters.iter().copied().enumerate() {
                    (gl.get_integer)(parameter, &mut previous[index]);
                    (gl.pixel_store)(parameter, i32::from(parameter == GL_PACK_ALIGNMENT));
                }
                if self.context.api == GdkGlApi::Desktop {
                    (gl.get_integer)(GL_PACK_SWAP_BYTES, &mut old_swap);
                    (gl.pixel_store)(GL_PACK_SWAP_BYTES, 0);
                }
                (gl.read_pixels)(
                    0,
                    0,
                    self.options.width as i32,
                    self.options.height as i32,
                    GL_RGBA,
                    GL_UNSIGNED_BYTE,
                    bytes.as_mut_ptr().cast(),
                );
                for (parameter, value) in parameters.into_iter().zip(previous) {
                    (gl.pixel_store)(parameter, value);
                }
                if self.context.api == GdkGlApi::Desktop {
                    (gl.pixel_store)(GL_PACK_SWAP_BYTES, old_swap);
                }
                (gl.bind_buffer)(GL_PIXEL_PACK_BUFFER, old_buffer as u32);
            }
            gl.result()?;
            let mut pixels = Vec::with_capacity(count);
            for y in (0..self.options.height as usize).rev() {
                for x in 0..self.options.width as usize {
                    let offset = (y * self.options.width as usize + x) * RGBA_CHANNEL_COUNT;
                    let channels = &bytes[offset..offset + RGBA_CHANNEL_COUNT];
                    let alpha = if self.options.alpha {
                        channels[3]
                    } else {
                        u8::MAX
                    };
                    let straight = |channel: u8| -> u8 {
                        if alpha == 0 {
                            0
                        } else {
                            ((u32::from(channel) * u32::from(u8::MAX) + u32::from(alpha) / 2)
                                / u32::from(alpha))
                            .min(u32::from(u8::MAX)) as u8
                        }
                    };
                    pixels.push(RgbaPixel::new(
                        straight(channels[0]),
                        straight(channels[1]),
                        straight(channels[2]),
                        alpha,
                    ));
                }
            }
            let dimensions = PixelDimensions::new(self.options.width, self.options.height)
                .map_err(|_| GdkGlError::InvalidDimensions)?;
            CpuSurface::from_pixels(dimensions, pixels).map_err(|_| GdkGlError::InvalidDimensions)
        }
    }

    impl Drop for Framebuffer {
        fn drop(&mut self) {
            // Never delete numeric GL names in a foreign current context; context destruction
            // reclaims them if the owner cannot rebind after loss.
            if let Ok(_restore) = CurrentRestore::enter(&self.context) {
                unsafe {
                    if self.color != 0 {
                        if self.options.alpha {
                            (self.dispatch.delete_textures)(1, &self.color);
                        } else {
                            (self.dispatch.delete_renderbuffers)(1, &self.color);
                        }
                    }
                    if self.depth_stencil != 0 {
                        (self.dispatch.delete_renderbuffers)(1, &self.depth_stencil);
                    }
                    if self.framebuffer != 0 {
                        (self.dispatch.delete_framebuffers)(1, &self.framebuffer);
                    }
                }
            }
        }
    }

    fn api_token(api: GdkGlApi) -> u32 {
        match api {
            GdkGlApi::Desktop => EGL_OPENGL_API,
            GdkGlApi::Es => EGL_OPENGL_ES_API,
        }
    }

    unsafe fn driver_string(value: *const c_char) -> Result<String, GdkGlError> {
        if value.is_null() {
            return Err(GdkGlError::InvalidDriverString);
        }
        // SAFETY: EGL/GL guarantee terminated storage for these string queries; the data is
        // copied while the caller still owns the driver and display.
        let bytes = unsafe { CStr::from_ptr(value) }.to_bytes();
        String::from_utf8(bytes.to_vec()).map_err(|_| GdkGlError::InvalidDriverString)
    }

    fn gl_version(text: &str) -> Result<(i32, i32), GdkGlError> {
        let text = text
            .strip_prefix("OpenGL ES-CM ")
            .or_else(|| text.strip_prefix("OpenGL ES-CL "))
            .or_else(|| text.strip_prefix("OpenGL ES "))
            .unwrap_or(text);
        let token = text
            .split_ascii_whitespace()
            .next()
            .ok_or(GdkGlError::InvalidDriverString)?;
        let mut parts = token.split('.');
        let major = parts
            .next()
            .ok_or(GdkGlError::InvalidDriverString)?
            .parse::<i32>()
            .map_err(|_| GdkGlError::InvalidDriverString)?;
        let minor = parts
            .next()
            .ok_or(GdkGlError::InvalidDriverString)?
            .parse::<i32>()
            .map_err(|_| GdkGlError::InvalidDriverString)?;
        if major <= 0 || minor < 0 || minor >= super::VERSION_RADIX {
            return Err(GdkGlError::InvalidDriverString);
        }
        Ok((major, minor))
    }
}
