//! Module: hex_toolkit::gpu
//! Purpose: Lightweight hardware GPU presentation calling system Vulkan (preferred) and
//! OpenGL/EGL APIs directly via `libloading`, with automatic fallback to CPU X11 PutImage.
//! Zero extra crate dependencies (no `ash`, no `naga`, no runtime SPIR-V compiler).

#[cfg(target_os = "linux")]
mod opengl;
pub mod scene;
#[cfg(target_os = "linux")]
mod vulkan;
#[cfg(target_os = "linux")]
mod vulkan_2d;
#[cfg(target_os = "linux")]
mod vulkan_shaders;

pub use scene::{GpuDrawList, GpuDrawOp};

use crate::surface::RgbaPixel;
use std::fmt;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};

const PREF_UNSET: u8 = 0;
const PREF_AUTO: u8 = 1;
const PREF_VULKAN: u8 = 2;
const PREF_OPENGL: u8 = 3;
const PREF_CPU: u8 = 4;

static GPU_PREFERENCE_OVERRIDE: AtomicU8 = AtomicU8::new(PREF_UNSET);
static GPU_PREFERENCE_EPOCH: AtomicU64 = AtomicU64::new(1);

/// Active GPU execution backend.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GpuBackendKind {
    Vulkan,
    OpenGl,
    Cpu,
}

impl GpuBackendKind {
    /// Returns a canonical lowercase identifier (`"vulkan"`, `"opengl"`, `"cpu"`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Vulkan => "vulkan",
            Self::OpenGl => "opengl",
            Self::Cpu => "cpu",
        }
    }
}

impl fmt::Display for GpuBackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Preferred hardware acceleration backend policy.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum GpuPreference {
    /// Automatic hardware GPU acceleration: prefer Vulkan, fall back to OpenGL/EGL, then smooth CPU.
    #[default]
    Auto,
    /// Prefer Vulkan (falling back smoothly to CPU if Vulkan is unavailable).
    Vulkan,
    /// Prefer OpenGL via EGL/GL (falling back smoothly to CPU if OpenGL is unavailable).
    OpenGl,
    /// Disable GPU acceleration and use smooth CPU rendering.
    Cpu,
}

impl GpuPreference {
    /// Parses a backend name (`"auto"`/`"gpu"`, `"vulkan"`/`"vk"`, `"opengl"`/`"gl"`/`"egl"`,
    /// `"cpu"`/`"software"`/`"off"`).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" | "gpu" | "default" | "on" | "1" | "true" => Some(Self::Auto),
            "vulkan" | "vk" => Some(Self::Vulkan),
            "opengl" | "gl" | "egl" | "gles" => Some(Self::OpenGl),
            "cpu" | "software" | "off" | "none" | "0" | "false" => Some(Self::Cpu),
            _ => None,
        }
    }

    /// Returns a canonical lowercase identifier (`"auto"`, `"vulkan"`, `"opengl"`, `"cpu"`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Vulkan => "vulkan",
            Self::OpenGl => "opengl",
            Self::Cpu => "cpu",
        }
    }

    /// Reads `HEXTK_GPU` (`auto`/`gpu`, `vulkan`, `opengl`/`gl`, `cpu`/`software`), defaulting to `Auto`.
    pub fn from_env() -> Self {
        std::env::var("HEXTK_GPU")
            .ok()
            .and_then(|raw| Self::parse(&raw))
            .unwrap_or(Self::Auto)
    }

    const fn to_atomic(self) -> u8 {
        match self {
            Self::Auto => PREF_AUTO,
            Self::Vulkan => PREF_VULKAN,
            Self::OpenGl => PREF_OPENGL,
            Self::Cpu => PREF_CPU,
        }
    }

    const fn from_atomic(raw: u8) -> Option<Self> {
        match raw {
            PREF_AUTO => Some(Self::Auto),
            PREF_VULKAN => Some(Self::Vulkan),
            PREF_OPENGL => Some(Self::OpenGl),
            PREF_CPU => Some(Self::Cpu),
            _ => None,
        }
    }
}

impl fmt::Display for GpuPreference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for GpuPreference {
    type Err = GpuError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| {
            GpuError(format!(
                "unknown GPU backend '{s}' (expected auto/gpu, vulkan, opengl, or cpu)"
            ))
        })
    }
}

/// Returns the active process-wide hardware acceleration preference.
/// Uses any value set via [`set_gpu_preference`], falling back to [`GpuPreference::from_env`].
pub fn gpu_preference() -> GpuPreference {
    GpuPreference::from_atomic(GPU_PREFERENCE_OVERRIDE.load(Ordering::Acquire))
        .unwrap_or_else(GpuPreference::from_env)
}

/// Programmatically changes the process-wide hardware acceleration backend (`Auto`, `Vulkan`,
/// `OpenGl`, or `Cpu`). Existing windows without a per-window override immediately switch
/// backends and schedule a full repaint on the new renderer.
pub fn set_gpu_preference(preference: GpuPreference) {
    GPU_PREFERENCE_OVERRIDE.store(preference.to_atomic(), Ordering::Release);
    GPU_PREFERENCE_EPOCH.fetch_add(1, Ordering::AcqRel);
    crate::window::notify_global_gpu_preference_changed();
}

/// Clears any programmatic override set by [`set_gpu_preference`], returning to the `HEXTK_GPU`
/// environment variable (defaulting to [`GpuPreference::Auto`]).
pub fn reset_gpu_preference() {
    GPU_PREFERENCE_OVERRIDE.store(PREF_UNSET, Ordering::Release);
    GPU_PREFERENCE_EPOCH.fetch_add(1, Ordering::AcqRel);
    crate::window::notify_global_gpu_preference_changed();
}

pub(crate) fn gpu_preference_epoch() -> u64 {
    GPU_PREFERENCE_EPOCH.load(Ordering::Acquire)
}

/// Probes all available system GPU backends (Vulkan and OpenGL/EGL) in preference order.
pub fn available_gpu_backends() -> Vec<GpuDeviceInfo> {
    #[cfg(target_os = "linux")]
    {
        let mut out = Vec::with_capacity(2);
        if let Some(vk) = vulkan::probe() {
            out.push(vk);
        }
        if let Some(gl) = opengl::probe() {
            out.push(gl);
        }
        out
    }
    #[cfg(not(target_os = "linux"))]
    {
        Vec::new()
    }
}

/// Summary of the selected GPU device and driver.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GpuDeviceInfo {
    pub backend: GpuBackendKind,
    pub name: String,
    pub hardware: bool,
}

/// Error from probing, initializing, or presenting on a GPU backend.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GpuError(pub String);

impl fmt::Display for GpuError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for GpuError {}

/// Probes available system GPU APIs according to `preference` (default: Vulkan -> OpenGL).
/// Returns `None` when CPU mode is requested or no system GPU driver is available.
pub fn probe_gpu(preference: GpuPreference) -> Option<GpuDeviceInfo> {
    #[cfg(target_os = "linux")]
    {
        match preference {
            GpuPreference::Cpu => None,
            GpuPreference::Vulkan => vulkan::probe(),
            GpuPreference::OpenGl => opengl::probe(),
            GpuPreference::Auto => {
                // Prefer hardware Vulkan, then hardware OpenGL, then software Vulkan/OpenGL.
                let vk = vulkan::probe();
                if vk.as_ref().is_some_and(|info| info.hardware) {
                    return vk;
                }
                let gl = opengl::probe();
                if gl.as_ref().is_some_and(|info| info.hardware) {
                    return gl;
                }
                vk.or(gl)
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = preference;
        None
    }
}

enum PresenterBackend {
    #[cfg(target_os = "linux")]
    Vulkan(vulkan::VulkanWindow),
    #[cfg(target_os = "linux")]
    OpenGl(opengl::OpenGlWindow),
}

/// Per-window hardware-accelerated RGBA presenter bound directly to a native X11 Window ID.
pub struct GpuPresenter {
    backend: PresenterBackend,
    info: GpuDeviceInfo,
}

impl GpuPresenter {
    /// Creates a GPU presenter attached to an existing X11 `window_id`.
    /// Under `GpuPreference::Auto`, tries Vulkan (`VK_KHR_xlib_surface` + `VK_KHR_swapchain`)
    /// first and automatically falls back to OpenGL (`libEGL` + `libGL`/`libGLESv2`).
    pub fn for_x11_window(
        display_name: Option<&str>,
        window_id: u32,
        width: u32,
        height: u32,
        preference: GpuPreference,
    ) -> Result<Self, GpuError> {
        #[cfg(target_os = "linux")]
        {
            match preference {
                GpuPreference::Cpu => Err(GpuError("GPU disabled by preference".into())),
                GpuPreference::Vulkan => {
                    let (win, info) = vulkan::VulkanWindow::new(display_name, window_id, width, height)?;
                    Ok(Self {
                        backend: PresenterBackend::Vulkan(win),
                        info,
                    })
                }
                GpuPreference::OpenGl => {
                    let (win, info) = opengl::OpenGlWindow::new(display_name, window_id, width, height)?;
                    Ok(Self {
                        backend: PresenterBackend::OpenGl(win),
                        info,
                    })
                }
                GpuPreference::Auto => {
                    // Default to hardware Vulkan (full Vulkan 2D SDF + glyph atlas + swapchain),
                    // then fall back to hardware OpenGL/EGL (matching 2D SDF + glyph atlas + FBO),
                    // and finally fall back smoothly to CPU rendering if no hardware GPU exists.
                    if let Ok((win, info)) =
                        vulkan::VulkanWindow::new(display_name, window_id, width, height)
                    {
                        if info.hardware {
                            return Ok(Self {
                                backend: PresenterBackend::Vulkan(win),
                                info,
                            });
                        }
                    }
                    match opengl::OpenGlWindow::new(display_name, window_id, width, height) {
                        Ok((win, info)) if info.hardware => Ok(Self {
                            backend: PresenterBackend::OpenGl(win),
                            info,
                        }),
                        Ok(_) => Err(GpuError(
                            "no hardware GPU available; falling back to smooth CPU rendering"
                                .into(),
                        )),
                        Err(gl_err) => Err(GpuError(format!(
                            "no hardware GPU available ({gl_err}); falling back to CPU rendering"
                        ))),
                    }
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (display_name, window_id, width, height, preference);
            Err(GpuError("X11 GPU presentation is only supported on Linux".into()))
        }
    }

    /// Creates a GPU presenter attached to a native Wayland `(wl_display, wl_surface)` pair.
    /// Under `GpuPreference::Auto`, tries Vulkan (`VK_KHR_wayland_surface`) first, then
    /// OpenGL/EGL (`libwayland-egl` + `EGL_PLATFORM_WAYLAND_KHR`), falling back to `wl_shm` CPU.
    #[cfg(target_os = "linux")]
    pub(crate) fn for_wayland_surface(
        handles: crate::wayland::WaylandSurfaceHandles,
        width: u32,
        height: u32,
        preference: GpuPreference,
    ) -> Result<Self, GpuError> {
        match preference {
            GpuPreference::Cpu => Err(GpuError("GPU disabled by preference".into())),
            GpuPreference::Vulkan => {
                let (win, info) =
                    vulkan::VulkanWindow::new_wayland(handles.display, handles.surface, width, height)?;
                Ok(Self {
                    backend: PresenterBackend::Vulkan(win),
                    info,
                })
            }
            GpuPreference::OpenGl => {
                let (win, info) =
                    opengl::OpenGlWindow::new_wayland(handles.display, handles.surface, width, height)?;
                Ok(Self {
                    backend: PresenterBackend::OpenGl(win),
                    info,
                })
            }
            GpuPreference::Auto => {
                if let Ok((win, info)) = vulkan::VulkanWindow::new_wayland(
                    handles.display,
                    handles.surface,
                    width,
                    height,
                ) {
                    if info.hardware {
                        return Ok(Self {
                            backend: PresenterBackend::Vulkan(win),
                            info,
                        });
                    }
                }
                match opengl::OpenGlWindow::new_wayland(
                    handles.display,
                    handles.surface,
                    width,
                    height,
                ) {
                    Ok((win, info)) if info.hardware => Ok(Self {
                        backend: PresenterBackend::OpenGl(win),
                        info,
                    }),
                    Ok(_) => Err(GpuError(
                        "no hardware Wayland GPU available; falling back to smooth wl_shm rendering"
                            .into(),
                    )),
                    Err(gl_err) => Err(GpuError(format!(
                        "no hardware Wayland GPU available ({gl_err}); falling back to wl_shm rendering"
                    ))),
                }
            }
        }
    }

    pub fn backend(&self) -> GpuBackendKind {
        self.info.backend
    }

    pub fn device_info(&self) -> &GpuDeviceInfo {
        &self.info
    }

    /// True when the active GPU backend can execute 2D widget draw lists directly on the GPU.
    pub fn supports_draw_list(&self) -> bool {
        #[cfg(target_os = "linux")]
        match &self.backend {
            PresenterBackend::Vulkan(win) => win.supports_draw_list(),
            PresenterBackend::OpenGl(_) => true,
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    /// True when the GPU backend's persistent framebuffer must be repainted in full (initial frame or resize).
    pub fn needs_full_redraw(&self, width: u32, height: u32) -> bool {
        #[cfg(target_os = "linux")]
        match &self.backend {
            PresenterBackend::Vulkan(win) => win.needs_full_redraw(width, height),
            PresenterBackend::OpenGl(win) => win.needs_full_redraw(width, height),
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (width, height);
            false
        }
    }

    /// Executes a recorded 2D widget `GpuDrawList` directly on the GPU and presents the frame.
    pub fn render_draw_list(&mut self, list: &GpuDrawList) -> Result<(), GpuError> {
        self.render_pass(list, true)
    }

    pub(crate) fn render_pass(&mut self, list: &GpuDrawList, present: bool) -> Result<(), GpuError> {
        #[cfg(target_os = "linux")]
        match &mut self.backend {
            PresenterBackend::Vulkan(win) => win.render_draw_list(list, present),
            PresenterBackend::OpenGl(win) => win.render_draw_list(list, present),
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (list, present);
            Err(GpuError("GPU 2D rendering is only supported on Linux".into()))
        }
    }

    /// Presents a tightly packed `width * height` RGBA8 pixel frame to the window on the GPU.
    /// Automatically recreates the swapchain/texture when `width`/`height` change.
    pub fn present_rgba(
        &mut self,
        pixels: &[RgbaPixel],
        width: u32,
        height: u32,
        alpha: bool,
    ) -> Result<(), GpuError> {
        self.present_rgba_region(pixels, width, height, alpha, None)
    }

    /// Presents a frame, uploading only the `dirty` sub-rectangle when the backend supports
    /// persistent backing images (e.g. Vulkan).
    pub fn present_rgba_region(
        &mut self,
        pixels: &[RgbaPixel],
        width: u32,
        height: u32,
        alpha: bool,
        dirty: Option<crate::geometry::PixelRect>,
    ) -> Result<(), GpuError> {
        let expected = (width as usize).saturating_mul(height as usize);
        if width == 0 || height == 0 || pixels.len() < expected {
            return Err(GpuError("invalid RGBA frame dimensions".into()));
        }
        #[cfg(target_os = "linux")]
        match &mut self.backend {
            PresenterBackend::Vulkan(win) => {
                win.present_rgba(&pixels[..expected], width, height, alpha, dirty)
            }
            PresenterBackend::OpenGl(win) => {
                win.present_rgba(&pixels[..expected], width, height, alpha)
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (pixels, width, height, alpha, dirty);
            unreachable!()
        }
    }
}
