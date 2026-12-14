//! Module: hex_toolkit::renderer
//! Purpose: Parallel CPU vector and fill rendering with output color profiles and fractional scale.

use crate::color::{ProfiledColor, RgbProfile};
use crate::geometry::{GeometryError, PixelDimensions, PixelRect};
use crate::scaling::{ScaleFactor, ScalingError};
use crate::surface::{CpuSurface, MAX_SURFACE_PIXELS, RgbaPixel, SurfaceError};
use crate::vector_cpu::render_vector_cpu;
use crate::vector_render::{VectorCompositing, VectorCoverage, VectorScene};
use std::thread;

/// Maximum parallel software workers.
pub const MAX_RENDER_WORKERS: usize = 64;

// A complete 256px icon, including its supersampled backing, fits in one
// 256 KiB RGBA strip. Keep that work on the caller, including on HiDPI.
pub(crate) const INLINE_RASTER_PIXELS: u64 = 256 * 256;

pub(crate) fn cpu_workers(size: PixelDimensions) -> usize {
    let strips = (size.pixel_count() / INLINE_RASTER_PIXELS) as usize;
    let limit = strips.min(MAX_RENDER_WORKERS).min(size.height() as usize);
    if limit <= 1 {
        return 1;
    }
    thread::available_parallelism().map_or(1, |cpus| cpus.get().min(limit))
}

/// Per-output render settings, independent of monitor discovery.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RenderSettings {
    /// Exact logical-to-physical ratio. Default is one physical pixel per unit.
    pub scale: ScaleFactor,
    /// Destination encoding. Untagged toolkit outputs default to sRGB.
    pub profile: RgbProfile,
}

/// How an owned fill affects the destination.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FillMode {
    /// Replace all channels, including transparent colors.
    Replace,
    /// Composite in destination-profile linear light using straight alpha.
    SourceOver,
}

/// One logical rectangle and its explicitly profiled color.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RenderFill {
    /// Coordinates in logical units, mapped with consistent shared-edge snapping.
    pub rectangle: PixelRect,
    pub color: ProfiledColor,
    pub mode: FillMode,
}

/// Execution backend metadata for completed frames.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RenderBackend {
    Cpu,
    /// System Vulkan hardware GPU (`libvulkan.so.1`).
    VulkanHardware,
    /// System Vulkan software driver (e.g., lavapipe).
    VulkanSoftware,
    /// System OpenGL/EGL hardware GPU (`libEGL.so.1` + `libGLESv2.so.2`/`libGL.so.1`).
    OpenGlHardware,
    /// System OpenGL/EGL software driver (e.g., llvmpipe).
    OpenGlSoftware,
}

impl RenderBackend {
    pub fn from_gpu_info(info: &crate::gpu::GpuDeviceInfo) -> Self {
        match (info.backend, info.hardware) {
            (crate::gpu::GpuBackendKind::Vulkan, true) => Self::VulkanHardware,
            (crate::gpu::GpuBackendKind::Vulkan, false) => Self::VulkanSoftware,
            (crate::gpu::GpuBackendKind::OpenGl, true) => Self::OpenGlHardware,
            (crate::gpu::GpuBackendKind::OpenGl, false) => Self::OpenGlSoftware,
            (crate::gpu::GpuBackendKind::Cpu, _) => Self::Cpu,
        }
    }
}

/// The operation that generated pixels.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RenderTechnique {
    /// Parallel Rust CPU rasterization using double-precision color math.
    CpuRaster,
}

/// Execution metadata for a rendered rectangle frame.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RenderReport {
    pub backend: RenderBackend,
    pub technique: RenderTechnique,
    pub workers: usize,
    /// Number of source/background colors whose direct output conversion clipped.
    pub gamut_clipped_colors: usize,
}

/// A fully owned physical frame tagged with its output settings.
#[derive(Debug)]
pub struct RenderedFrame {
    pub surface: CpuSurface,
    pub settings: RenderSettings,
    pub report: RenderReport,
}

/// Vector execution metadata.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VectorRenderReport {
    pub backend: RenderBackend,
    pub compositing: VectorCompositing,
}

/// Fully owned prepared-vector result; no original path/widget references are retained.
#[derive(Debug)]
pub struct VectorRenderedFrame {
    pub surface: CpuSurface,
    pub output_profile: RgbProfile,
    pub coverage: VectorCoverage,
    pub report: VectorRenderReport,
}

impl VectorRenderedFrame {
    pub fn surface(&self) -> &CpuSurface {
        &self.surface
    }

    pub fn into_surface(self) -> CpuSurface {
        self.surface
    }
}

/// A rejected frame representation or failed software worker.
#[derive(Debug)]
pub enum RenderError {
    Scaling(ScalingError),
    Geometry(GeometryError),
    Surface(SurfaceError),
    WorkerSpawn(std::io::Error),
    WorkerPanic,
    VectorPath(crate::vector_path::PathError),
}

impl std::fmt::Display for RenderError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "frame rendering: {self:?}")
    }
}

impl std::error::Error for RenderError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Scaling(error) => Some(error),
            Self::Geometry(error) => Some(error),
            Self::Surface(error) => Some(error),
            Self::WorkerSpawn(error) => Some(error),
            Self::VectorPath(error) => Some(error),
            Self::WorkerPanic => None,
        }
    }
}

/// Frame renderer with CPU rasterization and system Vulkan/OpenGL GPU probe helpers.
#[derive(Clone, Copy, Debug, Default)]
pub struct Renderer;

impl Renderer {
    pub const fn new() -> Self {
        Self
    }

    pub const fn software() -> Self {
        Self
    }

    /// Probes the preferred system GPU backend (Vulkan first, OpenGL/EGL fallback).
    pub fn probe_gpu() -> Option<crate::gpu::GpuDeviceInfo> {
        crate::gpu::probe_gpu(crate::gpu::gpu_preference())
    }

    /// Renders a prepared physical-pixel vector scene on the CPU.
    pub fn render_vector(&self, scene: &VectorScene) -> Result<VectorRenderedFrame, RenderError> {
        let surface = render_vector_cpu(scene)?;
        Ok(VectorRenderedFrame {
            surface,
            output_profile: scene.output_profile(),
            coverage: scene.coverage(),
            report: VectorRenderReport {
                backend: RenderBackend::Cpu,
                compositing: scene.compositing(),
            },
        })
    }

    /// Renders a complete frame; input dimensions and rectangles are logical units.
    pub fn render(
        &self,
        logical_dimensions: PixelDimensions,
        background: ProfiledColor,
        fills: &[RenderFill],
        settings: RenderSettings,
    ) -> Result<RenderedFrame, RenderError> {
        let bounds = settings
            .scale
            .snap_rect(logical_dimensions.bounds())
            .map_err(RenderError::Scaling)?;
        let dimensions =
            PixelDimensions::new(bounds.width(), bounds.height()).map_err(RenderError::Geometry)?;
        if dimensions.pixel_count() > MAX_SURFACE_PIXELS {
            return Err(RenderError::Surface(SurfaceError::PixelLimitExceeded));
        }
        let background_conversion = background.convert(settings.profile);
        let background_pixel = background_conversion.color.to_pixel();
        let mut clipped_colors = usize::from(background_conversion.gamut_clipped);
        let mut cpu_jobs = Vec::with_capacity(fills.len());
        for fill in fills {
            let physical = settings
                .scale
                .snap_rect(fill.rectangle)
                .map_err(RenderError::Scaling)?;
            let conversion = fill.color.convert(settings.profile);
            clipped_colors += usize::from(conversion.gamut_clipped);
            let Some(rectangle) = physical.intersection(dimensions.bounds()) else {
                continue;
            };
            cpu_jobs.push(RenderFill { rectangle, ..*fill });
        }
        let (surface, workers) =
            cpu_render(dimensions, background_pixel, &cpu_jobs, settings.profile)?;
        Ok(RenderedFrame {
            surface,
            settings,
            report: RenderReport {
                backend: RenderBackend::Cpu,
                technique: RenderTechnique::CpuRaster,
                workers,
                gamut_clipped_colors: clipped_colors,
            },
        })
    }
}

fn cpu_render(
    dimensions: PixelDimensions,
    background: RgbaPixel,
    jobs: &[RenderFill],
    profile: RgbProfile,
) -> Result<(CpuSurface, usize), RenderError> {
    let height = dimensions.height() as usize;
    let count = cpu_workers(dimensions);
    if count == 1 {
        let (_, strip) = paint_strip(
            dimensions.width(),
            0,
            dimensions.height(),
            background,
            jobs,
            profile,
        )?;
        return Ok((strip, count));
    }
    let mut output =
        CpuSurface::new(dimensions, RgbaPixel::TRANSPARENT).map_err(RenderError::Surface)?;
    let chunks = thread::scope(|scope| {
        let mut workers = Vec::new();
        let mut failure = None;
        let mut start = 0;
        for index in 0..count {
            let rows = height / count + usize::from(index < height % count);
            let first = start as u32;
            start += rows;
            let spawned = thread::Builder::new()
                .name("hex-toolkit-cpu-render".into())
                .spawn_scoped(scope, move || {
                    paint_strip(
                        dimensions.width(),
                        first,
                        rows as u32,
                        background,
                        jobs,
                        profile,
                    )
                });
            match spawned {
                Ok(worker) => workers.push(worker),
                Err(error) => {
                    failure = Some(RenderError::WorkerSpawn(error));
                    break;
                }
            }
        }
        let mut chunks = Vec::new();
        for worker in workers {
            match worker.join() {
                Ok(Ok(chunk)) => chunks.push(chunk),
                Ok(Err(error)) => {
                    failure.get_or_insert(error);
                }
                Err(_) => {
                    failure.get_or_insert(RenderError::WorkerPanic);
                }
            }
        }
        failure.map_or(Ok(chunks), Err)
    })?;
    for (first, strip) in chunks {
        output.replace_rows(&strip, first);
    }
    Ok((output, count))
}

fn paint_strip(
    width: u32,
    first: u32,
    rows: u32,
    background: RgbaPixel,
    jobs: &[RenderFill],
    profile: RgbProfile,
) -> Result<(u32, CpuSurface), RenderError> {
    let dimensions = PixelDimensions::new(width, rows).map_err(RenderError::Geometry)?;
    let mut strip = CpuSurface::new(dimensions, background).map_err(RenderError::Surface)?;
    let bounds = PixelRect::new(0, i64::from(first), width, rows).map_err(RenderError::Geometry)?;
    for job in jobs {
        let Some(clipped) = job.rectangle.intersection(bounds) else {
            continue;
        };
        let local = clipped
            .translated(0, -i64::from(first))
            .map_err(RenderError::Geometry)?;
        if job.mode == FillMode::Replace {
            strip.fill_rect(local, job.color.convert(profile).color.to_pixel());
            continue;
        }
        for row in local.y()..local.bottom() {
            for column in local.x()..local.right() {
                let (column, row) = (column as u32, row as u32);
                let target = strip.pixel(column, row).expect("clipped strip coordinate");
                let blended = job
                    .color
                    .source_over(ProfiledColor::from_pixel(target, profile), profile)
                    .color
                    .to_pixel();
                strip
                    .set_pixel(column, row, blended)
                    .map_err(RenderError::Surface)?;
            }
        }
    }
    Ok((first, strip))
}
