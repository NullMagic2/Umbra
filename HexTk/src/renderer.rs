//! Module: hex_toolkit::renderer
//! Purpose: Select Vulkan automatically and apply output color and fractional scale.
//! Created: 2026-10-05
//! Architecture: Selects Vulkan transfer/compute or explicit CPU fallback, applying profiles
//! and fractional scale. Owned headless frames report the backend actually used.

use crate::color::{ProfiledColor, RgbProfile};
use crate::geometry::{GeometryError, PixelDimensions, PixelRect};
use crate::scaling::{ScaleFactor, ScalingError};
use crate::surface::{CpuSurface, MAX_SURFACE_PIXELS, RgbaPixel, SurfaceError};
use crate::vector_cpu::render_vector_cpu;
use crate::vector_render::{VectorCompositing, VectorCoverage, VectorScene};
#[cfg(target_os = "linux")]
use crate::vulkan::dma_buf::{
    VulkanDmaBufError, VulkanDmaBufFormat, VulkanDmaBufFrame, VulkanDmaBufIccOutput,
};
use crate::vulkan::{
    MAX_VULKAN_JOBS, MAX_VULKAN_PAINT_JOBS, VulkanError, VulkanFillJob, VulkanInfo, VulkanPaintJob,
    VulkanRenderer, VulkanShaderKind,
};
use std::thread;

/// Maximum parallel software workers, bounded by the shared Vulkan job policy.
pub const MAX_RENDER_WORKERS: usize = MAX_VULKAN_JOBS;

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

/// The actual execution path used for a completed frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RenderBackend {
    Cpu,
    /// A driver classified as hardware executed Vulkan work.
    VulkanHardware,
    VulkanSoftware,
}

/// Why an automatic frame used the CPU path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RenderFallback {
    SoftwareRequested,
    VulkanUnavailable(String),
    UnsupportedVulkanFrame,
    VulkanFrameFailed(String),
}

/// Explicit GPU operation failure; never substituted with CPU output.
#[derive(Debug)]
pub enum GpuRenderError<E> {
    /// This renderer has no Vulkan owner, including explicit software selection.
    Unavailable(RenderFallback),
    /// Original Vulkan, shader, export or readback failure.
    Native(E),
}

#[cfg(target_os = "linux")]
pub type DmaBufRenderError = GpuRenderError<VulkanDmaBufError>;
#[cfg(target_os = "linux")]
pub type GpuIccRenderError = GpuRenderError<VulkanError>;
pub type GpuShaderPreparationError = GpuRenderError<VulkanError>;

impl<E: std::fmt::Display> std::fmt::Display for GpuRenderError<E> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable(reason) => {
                write!(formatter, "Vulkan renderer unavailable: {reason:?}")
            }
            Self::Native(source) => source.fmt(formatter),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for GpuRenderError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Native(source) => Some(source),
            Self::Unavailable(_) => None,
        }
    }
}

/// GPU ICC readback: ICC-encoded straight RGBA pixels from the selected Vulkan device.
#[cfg(target_os = "linux")]
#[derive(Debug)]
pub struct GpuIccVectorFrame {
    pub surface: CpuSurface,
    pub output_profile: std::sync::Arc<crate::icc::IccProfile>,
    pub device: VulkanInfo,
}

/// The operation that actually generated pixels, independently of device type.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RenderTechnique {
    /// Parallel Rust CPU rasterization, using double-precision color math.
    CpuRaster,
    /// Batched Vulkan transfers for disjoint replacement rectangles.
    VulkanTransfer,
    /// Vulkan compute shader with ordered painting and single-precision color math.
    VulkanCompute,
}

/// Execution metadata. Successful Vulkan initialization is not a GPU-frame claim.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RenderReport {
    pub backend: RenderBackend,
    pub technique: RenderTechnique,
    pub workers: usize,
    pub device_name: Option<String>,
    pub fallback: Option<RenderFallback>,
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

/// Vector execution metadata independent of source preparation or driver selection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VectorRenderReport {
    pub backend: RenderBackend,
    pub device_name: Option<String>,
    pub fallback: Option<RenderFallback>,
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

/// Automatic Vulkan renderer with explicit CPU fallback, owned on a render thread; disjoint
/// replacements use transfers, overlap/blending uses f32 compute. Unsupported work uses CPU math.
pub struct Renderer {
    vulkan: Option<VulkanRenderer>,
    unavailable: RenderFallback,
}

impl Default for Renderer {
    fn default() -> Self {
        Self::new()
    }
}

fn vulkan_backend(vulkan: &VulkanRenderer) -> RenderBackend {
    if vulkan.info().software_device {
        RenderBackend::VulkanSoftware
    } else {
        RenderBackend::VulkanHardware
    }
}

impl Renderer {
    /// Probe Vulkan automatically; unavailable Vulkan keeps rendering operational.
    pub fn new() -> Self {
        match VulkanRenderer::new() {
            Ok(vulkan) => Self {
                vulkan: Some(vulkan),
                unavailable: RenderFallback::SoftwareRequested,
            },
            Err(error) => Self {
                vulkan: None,
                unavailable: RenderFallback::VulkanUnavailable(error.to_string()),
            },
        }
    }

    /// Choose a deterministic CPU-only renderer without loading a driver.
    pub fn software() -> Self {
        Self {
            vulkan: None,
            unavailable: RenderFallback::SoftwareRequested,
        }
    }

    /// Probes a fresh Vulkan owner, preserving this renderer on failure. May block.
    pub fn retry_vulkan(&mut self) -> Result<(), VulkanError> {
        self.vulkan = Some(VulkanRenderer::new()?);
        self.unavailable = RenderFallback::SoftwareRequested;
        Ok(())
    }

    /// Borrow initialized driver selection metadata, without claiming frame execution.
    pub fn vulkan_info(&self) -> Option<&VulkanInfo> {
        self.vulkan.as_ref().map(VulkanRenderer::info)
    }

    fn gpu<E>(&self) -> Result<&VulkanRenderer, GpuRenderError<E>> {
        self.vulkan
            .as_ref()
            .ok_or_else(|| GpuRenderError::Unavailable(self.unavailable.clone()))
    }

    /// Prepares a retained base pipeline before a frame needs it. Never substitutes CPU output.
    pub fn prepare_vulkan_shader(
        &self,
        kind: VulkanShaderKind,
    ) -> Result<(), GpuShaderPreparationError> {
        self.gpu()?
            .prepare_shader(kind)
            .map_err(GpuRenderError::Native)
    }

    /// Exports completed RGBA vector output through this renderer's Vulkan owner.
    #[cfg(target_os = "linux")]
    pub fn render_vector_dma_buf(
        &self,
        scene: &VectorScene,
    ) -> Result<VulkanDmaBufFrame, DmaBufRenderError> {
        self.render_vector_dma_buf_with_format(scene, VulkanDmaBufFormat::Rgba8888)
    }

    /// Exports with an explicit native byte layout; failure never substitutes another format.
    #[cfg(target_os = "linux")]
    pub fn render_vector_dma_buf_with_format(
        &self,
        scene: &VectorScene,
        format: VulkanDmaBufFormat,
    ) -> Result<VulkanDmaBufFrame, DmaBufRenderError> {
        self.gpu()?
            .render_vector_dma_buf_with_format(scene, format)
            .map_err(GpuRenderError::Native)
    }

    /// Applies the matrix/TRC ICC encoding on this Vulkan owner after working-profile composition.
    #[cfg(target_os = "linux")]
    pub fn render_vector_dma_buf_with_icc(
        &self,
        scene: &VectorScene,
        format: VulkanDmaBufFormat,
        output: &VulkanDmaBufIccOutput,
    ) -> Result<VulkanDmaBufFrame, DmaBufRenderError> {
        self.gpu()?
            .render_vector_dma_buf_with_icc(scene, format, output)
            .map_err(GpuRenderError::Native)
    }

    /// Runs the ICC final shader and reads back completed RGBA; no CPU ICC fallback.
    #[cfg(target_os = "linux")]
    pub fn render_vector_gpu_icc(
        &self,
        scene: &VectorScene,
        output: &VulkanDmaBufIccOutput,
    ) -> Result<GpuIccVectorFrame, GpuIccRenderError> {
        let vulkan = self.gpu()?;
        let surface = vulkan
            .render_vector_gpu_icc(scene, output)
            .map_err(GpuRenderError::Native)?;
        Ok(GpuIccVectorFrame {
            surface,
            output_profile: output.profile_owner().clone(),
            device: vulkan.info().clone(),
        })
    }

    /// Renders a prepared physical-pixel scene preferring Vulkan; failed native dispatch
    /// regenerates the whole result in Rust. GPU rounding can differ from CPU predicates.
    pub fn render_vector(&self, scene: &VectorScene) -> Result<VectorRenderedFrame, RenderError> {
        let frame = |surface, report| VectorRenderedFrame {
            surface,
            output_profile: scene.output_profile(),
            coverage: scene.coverage(),
            report,
        };
        let fallback = match &self.vulkan {
            Some(vulkan) => match vulkan.render_vector(scene) {
                Ok(surface) => {
                    let report = VectorRenderReport {
                        backend: vulkan_backend(vulkan),
                        device_name: Some(vulkan.info().device_name.clone()),
                        fallback: None,
                        compositing: scene.compositing(),
                    };
                    return Ok(frame(surface, report));
                }
                Err(error) => RenderFallback::VulkanFrameFailed(error.to_string()),
            },
            None => self.unavailable.clone(),
        };
        let surface = render_vector_cpu(scene)?;
        let report = VectorRenderReport {
            backend: RenderBackend::Cpu,
            device_name: None,
            fallback: Some(fallback),
            compositing: scene.compositing(),
        };
        Ok(frame(surface, report))
    }

    /// Renders a complete frame; input dimensions and rectangles are logical units. Scaling/color
    /// validation precedes submission; returned frames are owned snapshots.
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
        // Validate the budget without allocating an unused CPU frame on Vulkan.
        if dimensions.pixel_count() > MAX_SURFACE_PIXELS {
            return Err(RenderError::Surface(SurfaceError::PixelLimitExceeded));
        }
        let background_conversion = background.convert(settings.profile);
        let background_pixel = background_conversion.color.to_pixel();
        let mut clipped_colors = usize::from(background_conversion.gamut_clipped);
        let mut jobs = Vec::new();
        let mut paint_jobs = Vec::new();
        let mut cpu_jobs = Vec::new();
        let mut gpu_supported = true;
        let mut compute_supported = true;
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
            if gpu_supported {
                gpu_supported = jobs.len() < MAX_VULKAN_JOBS
                    && fill.mode == FillMode::Replace
                    && !jobs
                        .iter()
                        .any(|job: &VulkanFillJob| job.rectangle.intersection(rectangle).is_some());
                if gpu_supported {
                    jobs.push(VulkanFillJob {
                        rectangle,
                        pixel: conversion.color.to_pixel(),
                    });
                }
            }
            if compute_supported {
                let opacity = fill.color.alpha();
                let paint = if paint_jobs.len() >= MAX_VULKAN_PAINT_JOBS {
                    None
                } else if fill.mode == FillMode::Replace {
                    Some(VulkanPaintJob::replace(
                        rectangle,
                        conversion.color.to_pixel(),
                    ))
                } else if opacity > 0.0 && opacity < f64::from(f32::MIN_POSITIVE) {
                    None
                } else {
                    let linear = fill
                        .color
                        .linear_in(settings.profile)
                        .map(|value| value as f32);
                    VulkanPaintJob::source_over(rectangle, linear, opacity as f32).ok()
                };
                match paint {
                    Some(job) => paint_jobs.push(job),
                    None => compute_supported = false,
                }
            }
            cpu_jobs.push(RenderFill { rectangle, ..*fill });
        }
        let report = |backend, technique, workers, device_name, fallback| RenderReport {
            backend,
            technique,
            workers,
            device_name,
            fallback,
            gamut_clipped_colors: clipped_colors,
        };
        let fallback = match &self.vulkan {
            Some(vulkan) if gpu_supported || compute_supported => {
                let result = if gpu_supported {
                    vulkan
                        .render(dimensions, background_pixel, &jobs)
                        .map(|surface| (surface, RenderTechnique::VulkanTransfer, 1))
                } else {
                    vulkan
                        .render_painted(dimensions, background_pixel, &paint_jobs)
                        .map(|surface| (surface, RenderTechnique::VulkanCompute, 1))
                };
                match result {
                    Ok((surface, technique, workers)) => {
                        let device = Some(vulkan.info().device_name.clone());
                        return Ok(RenderedFrame {
                            surface,
                            settings,
                            report: report(
                                vulkan_backend(vulkan),
                                technique,
                                workers,
                                device,
                                None,
                            ),
                        });
                    }
                    Err(error) => RenderFallback::VulkanFrameFailed(error.to_string()),
                }
            }
            Some(_) => RenderFallback::UnsupportedVulkanFrame,
            None => self.unavailable.clone(),
        };
        let (surface, workers) =
            cpu_render(dimensions, background_pixel, &cpu_jobs, settings.profile)?;
        Ok(RenderedFrame {
            surface,
            settings,
            report: report(
                RenderBackend::Cpu,
                RenderTechnique::CpuRaster,
                workers,
                None,
                Some(fallback),
            ),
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
        // Join every scoped worker before returning an error or dropping storage.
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
        for row in 0..strip.dimensions().height() {
            for column in 0..dimensions.width() {
                let pixel = strip
                    .pixel(column, row)
                    .expect("validated strip coordinate");
                output
                    .set_pixel(column, first + row, pixel)
                    .map_err(RenderError::Surface)?;
            }
        }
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
