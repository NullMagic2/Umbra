//! Module: hex_toolkit::managed_renderer
//! Purpose: Encode rendered frames with an explicit ICC output profile.
//! Created: 2026-10-05
//! Architecture: Default entry points encode ICC on the CPU after built-in readback. The explicit
//! final policy chooses GPU or direct CPU linear resolve, with exact-profile packing reuse.
//! Profile discovery/presentation remain separate; source has no execution credit.

use crate::color::{ProfiledColor, RgbProfile};
use crate::geometry::PixelDimensions;
use crate::icc::{IccError, IccProfile};
#[cfg(target_os = "linux")]
use crate::renderer::{GpuIccRenderError, GpuIccVectorFrame};
use crate::renderer::{RenderError, RenderFill, RenderSettings, Renderer};
use crate::surface::{CpuSurface, MAX_COLOR_CHANNEL, RgbaPixel};
use crate::vector_cpu::{CpuIccVectorError, render_vector_cpu_with_icc};
use crate::vector_render::VectorScene;
#[cfg(target_os = "linux")]
use crate::vulkan::dma_buf::{VulkanDmaBufError, VulkanDmaBufIccOutput};
use std::sync::Arc;

/// A frame failure in the working raster or explicit ICC output stage.
#[derive(Debug)]
pub enum ManagedRenderError {
    Render(RenderError),
    Profile(IccError),
}

/// Packed-profile retention bound, derived from the shared frame capacity.
pub const MAX_MANAGED_ICC_PROFILE_CACHE: usize = crate::frame_queue::MAX_IN_FLIGHT_FRAMES;

/// Retains packed GPU payloads for up to MAX_MANAGED_ICC_PROFILE_CACHE profiles, matched by Arc
/// identity; misses replace entries in insertion order. Clear and Drop free only Rust storage.
#[derive(Debug, Default)]
pub struct ManagedVectorFinalCache {
    #[cfg(target_os = "linux")]
    entries: [Option<VulkanDmaBufIccOutput>; MAX_MANAGED_ICC_PROFILE_CACHE],
    #[cfg(target_os = "linux")]
    next_replace: usize,
}

impl ManagedVectorFinalCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        #[cfg(target_os = "linux")]
        {
            self.entries.iter().flatten().count()
        }
        #[cfg(not(target_os = "linux"))]
        {
            0
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    #[cfg(target_os = "linux")]
    fn prepare(
        &mut self,
        profile: &Arc<IccProfile>,
    ) -> Result<VulkanDmaBufIccOutput, VulkanDmaBufError> {
        let mut cached = self.entries.iter().flatten();
        if let Some(output) = cached.find(|output| Arc::ptr_eq(output.profile_owner(), profile)) {
            return Ok(output.clone());
        }
        let output = VulkanDmaBufIccOutput::new(profile)?;
        self.entries[self.next_replace] = Some(output.clone());
        self.next_replace = (self.next_replace + 1) % MAX_MANAGED_ICC_PROFILE_CACHE;
        Ok(output)
    }
}

/// Final ICC backend policy. PreferGpuFinal falls back to the CPU; RequireGpuFinal never
/// substitutes; CpuFinal does no driver work.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManagedVectorFinalPolicy {
    CpuFinal,
    PreferGpuFinal,
    RequireGpuFinal,
}

/// Why GPU final rendering was not used. It is Linux-only and never substitutes CPU output.
#[derive(Debug)]
pub enum ManagedVectorGpuRefusal {
    UnsupportedPlatform,
    #[cfg(target_os = "linux")]
    Packing(VulkanDmaBufError),
    #[cfg(target_os = "linux")]
    Render(GpuIccRenderError),
}

impl std::fmt::Display for ManagedVectorGpuRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedPlatform => {
                formatter.write_str("GPU ICC output is unsupported on this platform")
            }
            #[cfg(target_os = "linux")]
            Self::Packing(source) => write!(formatter, "GPU ICC preparation failed: {source}"),
            #[cfg(target_os = "linux")]
            Self::Render(source) => write!(formatter, "GPU ICC output failed: {source}"),
        }
    }
}

impl std::error::Error for ManagedVectorGpuRefusal {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::UnsupportedPlatform => None,
            #[cfg(target_os = "linux")]
            Self::Packing(source) => Some(source),
            #[cfg(target_os = "linux")]
            Self::Render(source) => Some(source),
        }
    }
}

/// The CPU or GPU final output; both encode the requested ICC profile.
#[derive(Debug)]
pub enum ManagedVectorFinalFrame {
    Cpu(CpuSurface),
    #[cfg(target_os = "linux")]
    Gpu(GpuIccVectorFrame),
}

impl ManagedVectorFinalFrame {
    pub fn surface(&self) -> &CpuSurface {
        match self {
            Self::Cpu(surface) => surface,
            #[cfg(target_os = "linux")]
            Self::Gpu(frame) => &frame.surface,
        }
    }
}

/// Final-policy failure with the GPU refusal (absent for CpuFinal) and the CPU failure (absent
/// when RequireGpuFinal refused before any CPU work).
#[derive(Debug)]
pub struct ManagedVectorFinalError {
    pub cpu_error: Option<CpuIccVectorError>,
    pub gpu_refusal: Option<ManagedVectorGpuRefusal>,
}

impl std::fmt::Display for ManagedVectorFinalError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("explicit managed vector ICC output failed")?;
        if let Some(source) = &self.cpu_error {
            write!(formatter, ": {source}")?;
        }
        if let Some(source) = &self.gpu_refusal {
            write!(formatter, "; {source}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ManagedVectorFinalError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        if let Some(source) = &self.cpu_error {
            return Some(source);
        }
        self.gpu_refusal
            .as_ref()
            .map(|source| source as &(dyn std::error::Error + 'static))
    }
}

impl Renderer {
    /// Explicit final ICC encoding following policy. Worker-only and synchronous.
    pub fn render_vector_with_icc_final(
        &self,
        scene: &VectorScene,
        output_profile: Arc<IccProfile>,
        policy: ManagedVectorFinalPolicy,
    ) -> Result<ManagedVectorFinalFrame, ManagedVectorFinalError> {
        self.render_vector_icc_final(scene, output_profile, policy, None)
    }

    /// Same final policy reusing packed profiles from cache; CpuFinal bypasses the cache.
    pub fn render_vector_with_icc_final_cached(
        &self,
        scene: &VectorScene,
        output_profile: Arc<IccProfile>,
        policy: ManagedVectorFinalPolicy,
        cache: &mut ManagedVectorFinalCache,
    ) -> Result<ManagedVectorFinalFrame, ManagedVectorFinalError> {
        self.render_vector_icc_final(scene, output_profile, policy, Some(cache))
    }

    fn render_vector_icc_final(
        &self,
        scene: &VectorScene,
        output_profile: Arc<IccProfile>,
        policy: ManagedVectorFinalPolicy,
        cache: Option<&mut ManagedVectorFinalCache>,
    ) -> Result<ManagedVectorFinalFrame, ManagedVectorFinalError> {
        let gpu_refusal = if policy == ManagedVectorFinalPolicy::CpuFinal {
            None
        } else {
            match self.render_vector_gpu_final(scene, &output_profile, cache) {
                Ok(frame) => return Ok(frame),
                Err(refusal) => Some(refusal),
            }
        };
        if policy == ManagedVectorFinalPolicy::RequireGpuFinal {
            return Err(ManagedVectorFinalError {
                cpu_error: None,
                gpu_refusal,
            });
        }
        render_vector_cpu_with_icc(scene, output_profile)
            .map(ManagedVectorFinalFrame::Cpu)
            .map_err(|source| ManagedVectorFinalError {
                cpu_error: Some(source),
                gpu_refusal,
            })
    }

    #[cfg(target_os = "linux")]
    fn render_vector_gpu_final(
        &self,
        scene: &VectorScene,
        output_profile: &Arc<IccProfile>,
        cache: Option<&mut ManagedVectorFinalCache>,
    ) -> Result<ManagedVectorFinalFrame, ManagedVectorGpuRefusal> {
        let output = match cache {
            Some(cache) => cache.prepare(output_profile),
            None => VulkanDmaBufIccOutput::new(output_profile),
        }
        .map_err(ManagedVectorGpuRefusal::Packing)?;
        self.render_vector_gpu_icc(scene, &output)
            .map(ManagedVectorFinalFrame::Gpu)
            .map_err(ManagedVectorGpuRefusal::Render)
    }

    #[cfg(not(target_os = "linux"))]
    fn render_vector_gpu_final(
        &self,
        _scene: &VectorScene,
        _output_profile: &Arc<IccProfile>,
        _cache: Option<&mut ManagedVectorFinalCache>,
    ) -> Result<ManagedVectorFinalFrame, ManagedVectorGpuRefusal> {
        Err(ManagedVectorGpuRefusal::UnsupportedPlatform)
    }

    /// Rasterize with automatic backend selection, then encode ICC on the calling thread. The
    /// working surface is eight-bit even with LinearSamples; alpha and hidden RGB are preserved.
    pub fn render_vector_with_icc(
        &self,
        scene: &VectorScene,
        output_profile: Arc<IccProfile>,
    ) -> Result<CpuSurface, ManagedRenderError> {
        let frame = self
            .render_vector(scene)
            .map_err(ManagedRenderError::Render)?;
        let mut surface = frame.into_surface();
        encode_output_surface(&mut surface, scene.output_profile(), &output_profile)?;
        Ok(surface)
    }

    /// Render in the working profile, then encode ICC on the calling thread after readback.
    /// Built-in quantization/clipping precedes conversion, so no unclipped ICC-primary composition.
    pub fn render_with_icc(
        &self,
        dimensions: PixelDimensions,
        background: ProfiledColor,
        fills: &[RenderFill],
        settings: RenderSettings,
        output_profile: Arc<IccProfile>,
    ) -> Result<CpuSurface, ManagedRenderError> {
        let mut frame = self
            .render(dimensions, background, fills, settings)
            .map_err(ManagedRenderError::Render)?;
        encode_output_surface(&mut frame.surface, settings.profile, &output_profile)?;
        Ok(frame.surface)
    }
}

/// Convert every pixel from working_profile into output_profile, keeping alpha.
fn encode_output_surface(
    surface: &mut CpuSurface,
    working_profile: RgbProfile,
    output_profile: &IccProfile,
) -> Result<(), ManagedRenderError> {
    let physical = surface.dimensions();
    for row in 0..physical.height() {
        for column in 0..physical.width() {
            let pixel = surface.pixel(column, row).expect("pixel inside surface");
            let conversion = output_profile
                .from_color(ProfiledColor::from_pixel(pixel, working_profile))
                .map_err(ManagedRenderError::Profile)?;
            let [red, green, blue] = conversion
                .channels
                .map(|value| (value.clamp(0.0, 1.0) * f64::from(MAX_COLOR_CHANNEL)).round() as u8);
            surface
                .set_pixel(column, row, RgbaPixel::new(red, green, blue, pixel.alpha))
                .expect("pixel inside surface");
        }
    }
    Ok(())
}
