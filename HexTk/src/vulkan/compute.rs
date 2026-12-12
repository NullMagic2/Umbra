//! Module: hex_toolkit.vulkan.compute
//! Purpose: Execute ordered overlapping paints in a bounded Vulkan compute shader.
//! Created: 2026-10-05
//! Architecture: Caches a Naga compute pipeline plus reusable job/output storage for ordered
//! per-pixel paints with owned readback. Sparse tile bins or flat traversal preserve layer order;
//! linear-light layers quantize to eight bits between jobs.

use super::{
    DeviceOwner, OutputStorage, UploadStorage, VULKAN_FENCE_TIMEOUT_NS, VulkanError, driver_error,
    pixel_word,
};
use crate::geometry::{PixelDimensions, PixelRect};
use crate::surface::{CpuSurface, MAX_SURFACE_PIXELS, RGBA_CHANNEL_COUNT, RgbaPixel, SurfaceError};
#[path = "tiles.rs"]
mod tiles;

use ash::vk;
use std::sync::{Arc, atomic::Ordering};
use tiles::JOB_WORD_COUNT;

/// Maximum ordered paint jobs in one compute frame, including disjoint jobs.
pub const MAX_VULKAN_PAINT_JOBS: usize = 256;
/// Maximum absolute linear RGB component accepted at the driver boundary.
pub const MAX_LINEAR_PAINT_COMPONENT: f32 = 16.0;
/// Shader workgroup dimensions. Each invocation owns one output pixel.
pub const COMPUTE_WORKGROUP_SIDE: u32 = 8;
/// Side length of the host binning tiles, in physical pixels.
pub const PAINT_TILE_SIDE: u32 = 32;
/// Maximum tile-to-job references allocated for one sparse frame.
pub const MAX_PAINT_TILE_REFERENCES: usize = 524_288;
/// Maximum packed job/header/reference storage, in bytes.
pub const MAX_PAINT_BIN_BYTES: usize = 4 * 1024 * 1024;
const JOB_BUFFER_BYTES: u64 =
    (MAX_VULKAN_PAINT_JOBS * JOB_WORD_COUNT * std::mem::size_of::<u32>()) as u64;
const PUSH_CONSTANT_BYTES: u32 = 6 * std::mem::size_of::<u32>() as u32;
const OUTPUT_BINDING: u32 = 0;
const JOB_BINDING: u32 = 1;
const STORAGE_BINDING_COUNT: u32 = 2;
const MODE_REPLACE: u32 = 0;
const MODE_SOURCE_OVER: u32 = 1;

/// Operation applied in insertion order by the compute shader.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VulkanPaintMode {
    /// Replace encoded channels exactly, including hidden transparent RGB.
    Replace,
    /// Blend destination-profile linear RGB with straight alpha.
    SourceOver,
}

/// One ordered paint command. Rectangle coordinates are physical pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VulkanPaintJob {
    pub rectangle: PixelRect,
    /// Encoded RGBA for replacement. Unused during source-over.
    pub pixel: RgbaPixel,
    /// Unclipped destination-profile linear RGB for source-over; unused for replacement.
    pub linear_color: [f32; 3],
    /// Straight source-over opacity; unused for replacement.
    pub alpha: f32,
    pub mode: VulkanPaintMode,
}

impl VulkanPaintJob {
    /// Create an exact encoded replacement without floating-point conversion.
    pub const fn replace(rectangle: PixelRect, pixel: RgbaPixel) -> Self {
        Self {
            rectangle,
            pixel,
            linear_color: [0.0; 3],
            alpha: 0.0,
            mode: VulkanPaintMode::Replace,
        }
    }

    /// Validate linear source values and opacity. Positive subnormal opacity is
    /// rejected because GPU denormal flushing could erase hidden straight color.
    pub fn source_over(
        rectangle: PixelRect,
        linear_color: [f32; 3],
        alpha: f32,
    ) -> Result<Self, VulkanError> {
        let job = Self {
            rectangle,
            pixel: RgbaPixel::TRANSPARENT,
            linear_color,
            alpha,
            mode: VulkanPaintMode::SourceOver,
        };
        job.validate()?;
        Ok(job)
    }

    fn packed_words(self) -> [u32; JOB_WORD_COUNT] {
        [
            self.rectangle.x() as u32,
            self.rectangle.y() as u32,
            self.rectangle.right() as u32,
            self.rectangle.bottom() as u32,
            pixel_word(self.pixel),
            if self.mode == VulkanPaintMode::Replace {
                MODE_REPLACE
            } else {
                MODE_SOURCE_OVER
            },
            self.linear_color[0].to_bits(),
            self.linear_color[1].to_bits(),
            self.linear_color[2].to_bits(),
            self.alpha.to_bits(),
        ]
    }

    fn validate(self) -> Result<(), VulkanError> {
        if self.mode == VulkanPaintMode::Replace {
            return Ok(());
        }
        if !self.alpha.is_finite()
            || !(0.0..=1.0).contains(&self.alpha)
            || (self.alpha > 0.0 && self.alpha < f32::MIN_POSITIVE)
            || self
                .linear_color
                .iter()
                .any(|value| !value.is_finite() || value.abs() > MAX_LINEAR_PAINT_COMPONENT)
        {
            return Err(VulkanError::InvalidPaintColor);
        }
        Ok(())
    }
}

// WGSL is shader data compiled by Rust Naga, not host implementation or legacy code.
// The ten-word job protocol is shared by upload code and this explicitly named stride.
const PAINT_SHADER: &str = r#"
const JOB_STRIDE: u32 = 10u;
const JOB_PREFIX_WORDS: u32 = 2560u;
const TILE_SIDE: u32 = 32u;
const TILE_HEADER_WORDS: u32 = 2u;
const MODE_REPLACE: u32 = 0u;
const CHANNEL_MAX: f32 = 255.0;
const GREEN_SHIFT: u32 = 8u;
const BLUE_SHIFT: u32 = 16u;
const ALPHA_SHIFT: u32 = 24u;
const CHANNEL_MASK: u32 = 255u;
const ENCODED_BREAKPOINT: f32 = 0.04045;
const LINEAR_BREAKPOINT: f32 = 0.0031308;
const LINEAR_SLOPE: f32 = 12.92;
const GAMMA_OFFSET: f32 = 0.055;
const GAMMA_SCALE: f32 = 1.055;
const GAMMA: f32 = 2.4;
struct Words { data: array<u32>, }
struct Parameters { width: u32, height: u32, count: u32, background: u32, tile_columns: u32, tiled: u32, }
@group(0) @binding(0) var<storage, read_write> output_words: Words;
@group(0) @binding(1) var<storage, read> job_words: Words;
var<push_constant> parameters: Parameters;
fn decode(value: f32) -> f32 {
    if value <= ENCODED_BREAKPOINT { return value / LINEAR_SLOPE; }
    return pow((value + GAMMA_OFFSET) / GAMMA_SCALE, GAMMA);
}
fn encode(value: f32) -> u32 {
    let bounded = clamp(value, 0.0, 1.0);
    var encoded: f32;
    if bounded <= LINEAR_BREAKPOINT { encoded = bounded * LINEAR_SLOPE; }
    else { encoded = GAMMA_SCALE * pow(bounded, 1.0 / GAMMA) - GAMMA_OFFSET; }
    return u32(floor(clamp(encoded, 0.0, 1.0) * CHANNEL_MAX + 0.5));
}
@compute @workgroup_size(8, 8, 1)
fn paint(@builtin(global_invocation_id) position: vec3<u32>) {
    if position.x >= parameters.width || position.y >= parameters.height { return; }
    var pixel = parameters.background;
    var count = parameters.count;
    var start = 0u;
    if parameters.tiled != 0u {
        let tile = (position.y / TILE_SIDE) * parameters.tile_columns + position.x / TILE_SIDE;
        let header = JOB_PREFIX_WORDS + tile * TILE_HEADER_WORDS;
        start = job_words.data[header];
        count = job_words.data[header + 1u];
    }
    for (var candidate = 0u; candidate < count; candidate = candidate + 1u) {
        var index = candidate;
        if parameters.tiled != 0u { index = job_words.data[start + candidate]; }
        let base = index * JOB_STRIDE;
        if position.x < job_words.data[base] || position.y < job_words.data[base + 1u]
            || position.x >= job_words.data[base + 2u] || position.y >= job_words.data[base + 3u] {
            continue;
        }
        if job_words.data[base + 5u] == MODE_REPLACE { pixel = job_words.data[base + 4u]; continue; }
        let source_alpha = bitcast<f32>(job_words.data[base + 9u]);
        if source_alpha == 0.0 { continue; }
        let destination_alpha = f32((pixel >> ALPHA_SHIFT) & CHANNEL_MASK) / CHANNEL_MAX;
        let target_weight = destination_alpha * (1.0 - source_alpha);
        let combined_alpha = source_alpha + target_weight;
        let source_weight = source_alpha / combined_alpha;
        let destination_weight = target_weight / combined_alpha;
        let source = vec3<f32>(bitcast<f32>(job_words.data[base + 6u]),
            bitcast<f32>(job_words.data[base + 7u]), bitcast<f32>(job_words.data[base + 8u]));
        let destination = vec3<f32>(decode(f32(pixel & CHANNEL_MASK) / CHANNEL_MAX),
            decode(f32((pixel >> GREEN_SHIFT) & CHANNEL_MASK) / CHANNEL_MAX),
            decode(f32((pixel >> BLUE_SHIFT) & CHANNEL_MASK) / CHANNEL_MAX));
        let result = source * source_weight + destination * destination_weight;
        let alpha = u32(floor(clamp(combined_alpha, 0.0, 1.0) * CHANNEL_MAX + 0.5));
        pixel = encode(result.x) | (encode(result.y) << GREEN_SHIFT)
            | (encode(result.z) << BLUE_SHIFT) | (alpha << ALPHA_SHIFT);
    }
    output_words.data[position.y * parameters.width + position.x] = pixel;
}
"#;

/// A cached serialized compute path. Parent renderer mutex owns host synchronization.
pub(super) struct ComputePainter {
    driver: Arc<DeviceOwner>,
    set_layout: vk::DescriptorSetLayout,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    descriptors: vk::DescriptorPool,
    set: vk::DescriptorSet,
    pool: vk::CommandPool,
    command: vk::CommandBuffer,
    fence: vk::Fence,
    output: Option<Arc<OutputStorage>>,
    jobs: Option<Arc<UploadStorage>>,
    // Reusable host scratch; it holds no driver pointers.
    clipped: Vec<VulkanPaintJob>,
    tiles: tiles::TileScratch,
    pending: bool,
    recorded: bool,
}

impl ComputePainter {
    pub(super) fn new(driver: Arc<DeviceOwner>) -> Result<Self, VulkanError> {
        if !driver.supports_compute {
            return Err(VulkanError::ComputeUnavailable(
                "selected queue or storage-buffer shader capability is unavailable",
            ));
        }
        // SAFETY: Physical device belongs to a retained live instance.
        let limits = unsafe {
            driver
                .instance_owner
                .instance
                .get_physical_device_properties(driver.physical_device)
        }
        .limits;
        if limits.max_compute_work_group_size[0] < COMPUTE_WORKGROUP_SIDE
            || limits.max_compute_work_group_size[1] < COMPUTE_WORKGROUP_SIDE
            || limits.max_compute_work_group_invocations
                < COMPUTE_WORKGROUP_SIDE * COMPUTE_WORKGROUP_SIDE
            || limits.max_push_constants_size < PUSH_CONSTANT_BYTES
            || limits.max_per_stage_descriptor_storage_buffers < STORAGE_BINDING_COUNT
            || limits.max_descriptor_set_storage_buffers < STORAGE_BINDING_COUNT
            || u64::from(limits.max_storage_buffer_range) < JOB_BUFFER_BYTES
        {
            return Err(VulkanError::ComputeUnavailable(
                "device limits do not support the paint shader",
            ));
        }
        let mut owner = Self {
            driver,
            set_layout: vk::DescriptorSetLayout::null(),
            pipeline_layout: vk::PipelineLayout::null(),
            pipeline: vk::Pipeline::null(),
            descriptors: vk::DescriptorPool::null(),
            set: vk::DescriptorSet::null(),
            pool: vk::CommandPool::null(),
            command: vk::CommandBuffer::null(),
            fence: vk::Fence::null(),
            output: None,
            jobs: None,
            clipped: Vec::new(),
            tiles: tiles::TileScratch::default(),
            pending: false,
            recorded: false,
        };
        let bindings = [OUTPUT_BINDING, JOB_BINDING].map(|binding| {
            vk::DescriptorSetLayoutBinding::builder()
                .binding(binding)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE)
                .build()
        });
        // SAFETY: Two valid storage-buffer bindings; builder arrays live through the call.
        owner.set_layout = unsafe {
            owner.driver.device.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::builder().bindings(&bindings),
                None,
            )
        }
        .map_err(|error| driver_error("vkCreateDescriptorSetLayout", error))?;
        let layouts = [owner.set_layout];
        let ranges = [vk::PushConstantRange {
            stage_flags: vk::ShaderStageFlags::COMPUTE,
            offset: 0,
            size: PUSH_CONSTANT_BYTES,
        }];
        // SAFETY: Valid owned descriptor layout and push range within checked device limits.
        owner.pipeline_layout = unsafe {
            owner.driver.device.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::builder()
                    .set_layouts(&layouts)
                    .push_constant_ranges(&ranges),
                None,
            )
        }
        .map_err(|error| driver_error("vkCreatePipelineLayout", error))?;
        let spirv = compile_shader()?;
        // SAFETY: Rust Naga validated and compiled the shader to aligned SPIR-V words.
        let shader = unsafe {
            owner
                .driver
                .device
                .create_shader_module(&vk::ShaderModuleCreateInfo::builder().code(&spirv), None)
        }
        .map_err(|error| driver_error("vkCreateShaderModule", error))?;
        let shader_guard = ShaderOwner {
            driver: Arc::clone(&owner.driver),
            shader,
        };
        let stage = vk::PipelineShaderStageCreateInfo::builder()
            .stage(vk::ShaderStageFlags::COMPUTE)
            .module(shader)
            .name(c"paint")
            .build();
        let pipeline_info = [vk::ComputePipelineCreateInfo::builder()
            .stage(stage)
            .layout(owner.pipeline_layout)
            .build()];
        // SAFETY: Valid shader entry point and matching owned pipeline layout; nothing is submitted
        // yet.
        match unsafe {
            owner.driver.device.create_compute_pipelines(
                vk::PipelineCache::null(),
                &pipeline_info,
                None,
            )
        } {
            Ok(pipelines) => owner.pipeline = pipelines[0],
            Err((pipelines, error)) => {
                for pipeline in pipelines {
                    // SAFETY: Partially created pipelines belong to this device and were never
                    // submitted.
                    unsafe { owner.driver.device.destroy_pipeline(pipeline, None) };
                }
                return Err(driver_error("vkCreateComputePipelines", error));
            }
        }
        drop(shader_guard);
        let sizes = [vk::DescriptorPoolSize {
            ty: vk::DescriptorType::STORAGE_BUFFER,
            descriptor_count: STORAGE_BINDING_COUNT,
        }];
        // SAFETY: Descriptor pool reserves exactly the two bindings used by one set.
        owner.descriptors = unsafe {
            owner.driver.device.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::builder()
                    .max_sets(1)
                    .pool_sizes(&sizes),
                None,
            )
        }
        .map_err(|error| driver_error("vkCreateDescriptorPool", error))?;
        // SAFETY: Matching descriptor layout and pool capacity; owner retains both.
        owner.set = unsafe {
            owner.driver.device.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::builder()
                    .descriptor_pool(owner.descriptors)
                    .set_layouts(&layouts),
            )
        }
        .map_err(|error| driver_error("vkAllocateDescriptorSets", error))?[0];
        // SAFETY: Selected family supports compute; mutex serializes this pool's host use.
        owner.pool = unsafe {
            owner.driver.device.create_command_pool(
                &vk::CommandPoolCreateInfo::builder()
                    .queue_family_index(owner.driver.queue_family)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )
        }
        .map_err(|error| driver_error("vkCreateCommandPool", error))?;
        // SAFETY: Pool capacity and lifetime support one owned primary command buffer.
        owner.command = unsafe {
            owner.driver.device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::builder()
                    .command_pool(owner.pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )
        }
        .map_err(|error| driver_error("vkAllocateCommandBuffers", error))?[0];
        // SAFETY: Default fence is unsignaled and owned for the painter lifetime.
        owner.fence = unsafe {
            owner
                .driver
                .device
                .create_fence(&vk::FenceCreateInfo::default(), None)
        }
        .map_err(|error| driver_error("vkCreateFence", error))?;
        owner.jobs = Some(Arc::new(UploadStorage::new(
            Arc::clone(&owner.driver),
            JOB_BUFFER_BYTES,
        )?));
        Ok(owner)
    }

    pub(super) fn render(
        &mut self,
        dimensions: PixelDimensions,
        background: RgbaPixel,
        jobs: &[VulkanPaintJob],
    ) -> Result<CpuSurface, VulkanError> {
        if self.driver.unavailable.load(Ordering::Acquire) {
            return Err(VulkanError::UnavailableAfterCleanupFailure);
        }
        if dimensions.pixel_count() > MAX_SURFACE_PIXELS {
            return Err(SurfaceError::PixelLimitExceeded.into());
        }
        if jobs.len() > MAX_VULKAN_PAINT_JOBS {
            return Err(VulkanError::TooManyPaintJobs);
        }
        self.clipped.clear();
        for job in jobs {
            job.validate()?;
            if let Some(rectangle) = job.rectangle.intersection(dimensions.bounds()) {
                self.clipped.push(VulkanPaintJob { rectangle, ..*job });
            }
        }
        let bytes = dimensions.pixel_count() * RGBA_CHANNEL_COUNT as u64;
        let groups = [
            dimensions.width().div_ceil(COMPUTE_WORKGROUP_SIDE),
            dimensions.height().div_ceil(COMPUTE_WORKGROUP_SIDE),
            1,
        ];
        // SAFETY: Device and instance remain retained and physical-device queries are immutable.
        let limits = unsafe {
            self.driver
                .instance_owner
                .instance
                .get_physical_device_properties(self.driver.physical_device)
        }
        .limits;
        if bytes > u64::from(limits.max_storage_buffer_range)
            || groups
                .iter()
                .zip(limits.max_compute_work_group_count)
                .any(|(&count, maximum)| count > maximum)
        {
            return Err(VulkanError::ComputeUnavailable(
                "frame exceeds compute storage or dispatch limits",
            ));
        }
        let bins = self.tiles.prepare(
            dimensions,
            &self.clipped,
            u64::from(limits.max_storage_buffer_range),
        )?;
        let tiling_used = bins.is_some();
        let tile_columns = bins.as_ref().map_or(0, |bins| bins.columns);
        let packed_bytes = JOB_BUFFER_BYTES
            + bins.as_ref().map_or(0, |_| {
                (self.tiles.words().len() * std::mem::size_of::<u32>()) as u64
            });
        if self
            .jobs
            .as_ref()
            .is_none_or(|buffer| buffer.device.byte_count < packed_bytes)
        {
            self.jobs = None;
            self.jobs = Some(Arc::new(UploadStorage::new(
                Arc::clone(&self.driver),
                packed_bytes,
            )?));
        }
        if !self
            .output
            .as_ref()
            .is_some_and(|buffer| buffer.render.byte_count >= bytes)
        {
            self.output = None;
            self.output = Some(Arc::new(OutputStorage::new(
                Arc::clone(&self.driver),
                dimensions,
                vk::BufferUsageFlags::STORAGE_BUFFER,
                true,
            )?));
        }
        let output = Arc::clone(self.output.as_ref().expect("prepared compute output"));
        let job_buffer = Arc::clone(self.jobs.as_ref().expect("initialized compute jobs"));
        let prefix_words = if tiling_used {
            MAX_VULKAN_PAINT_JOBS * JOB_WORD_COUNT
        } else {
            self.clipped.len() * JOB_WORD_COUNT
        };
        let uploaded_bytes = job_buffer.write_word_chunks(
            self.clipped.iter().map(|job| job.packed_words()),
            prefix_words,
            if tiling_used { self.tiles.words() } else { &[] },
        )?;
        let output_info = [vk::DescriptorBufferInfo {
            buffer: output.render.buffer,
            offset: 0,
            range: bytes,
        }];
        let job_info = [vk::DescriptorBufferInfo {
            buffer: job_buffer.device.buffer,
            offset: 0,
            range: packed_bytes,
        }];
        let writes = [
            vk::WriteDescriptorSet::builder()
                .dst_set(self.set)
                .dst_binding(OUTPUT_BINDING)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .buffer_info(&output_info)
                .build(),
            vk::WriteDescriptorSet::builder()
                .dst_set(self.set)
                .dst_binding(JOB_BINDING)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .buffer_info(&job_info)
                .build(),
        ];
        // SAFETY: Previous fence completed; descriptor set is not in use and both
        // live buffers match descriptor ranges and storage-buffer usage.
        unsafe { self.driver.device.update_descriptor_sets(&writes, &[]) };
        if self.recorded {
            // SAFETY: Serialized painter waits/drains before returning, so this
            // command buffer is not pending when reset and its pool supports reset.
            unsafe {
                self.driver
                    .device
                    .reset_command_buffer(self.command, vk::CommandBufferResetFlags::empty())
            }
            .map_err(|error| driver_error("vkResetCommandBuffer", error))?;
        }
        self.recorded = true;
        // SAFETY: Newly allocated or reset command buffer, serialized host use.
        unsafe {
            self.driver.device.begin_command_buffer(
                self.command,
                &vk::CommandBufferBeginInfo::builder()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )
        }
        .map_err(|error| driver_error("vkBeginCommandBuffer", error))?;
        job_buffer.record_upload(self.command, uploaded_bytes)?;
        let reuse = [vk::BufferMemoryBarrier::builder()
            .buffer(output.render.buffer)
            .offset(0)
            .size(bytes)
            .src_access_mask(vk::AccessFlags::SHADER_WRITE | vk::AccessFlags::TRANSFER_READ)
            .dst_access_mask(vk::AccessFlags::SHADER_WRITE)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .build()];
        let parameters = [
            dimensions.width(),
            dimensions.height(),
            self.clipped.len() as u32,
            pixel_word(background),
            tile_columns,
            u32::from(tiling_used),
        ];
        let mut parameter_bytes = [0u8; PUSH_CONSTANT_BYTES as usize];
        for (word, bytes) in parameters
            .iter()
            .zip(parameter_bytes.chunks_exact_mut(std::mem::size_of::<u32>()))
        {
            bytes.copy_from_slice(&word.to_ne_bytes());
        }
        // SAFETY: Matching access/stage masks, valid owned buffers/descriptors, push constants
        // match the six-word shader protocol; dispatch limits checked, edge invocations exit early.
        unsafe {
            self.driver.device.cmd_pipeline_barrier(
                self.command,
                vk::PipelineStageFlags::COMPUTE_SHADER | vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                &reuse,
                &[],
            );
            self.driver.device.cmd_bind_pipeline(
                self.command,
                vk::PipelineBindPoint::COMPUTE,
                self.pipeline,
            );
            self.driver.device.cmd_bind_descriptor_sets(
                self.command,
                vk::PipelineBindPoint::COMPUTE,
                self.pipeline_layout,
                0,
                &[self.set],
                &[],
            );
            self.driver.device.cmd_push_constants(
                self.command,
                self.pipeline_layout,
                vk::ShaderStageFlags::COMPUTE,
                0,
                &parameter_bytes,
            );
            self.driver
                .device
                .cmd_dispatch(self.command, groups[0], groups[1], groups[2]);
        }
        output.record_readback(
            self.command,
            dimensions,
            vk::PipelineStageFlags::COMPUTE_SHADER,
            vk::AccessFlags::SHADER_WRITE,
        )?;
        // SAFETY: All owned commands have been recorded successfully.
        unsafe { self.driver.device.end_command_buffer(self.command) }
            .map_err(|error| driver_error("vkEndCommandBuffer", error))?;
        // SAFETY: Previous dispatch completed and this fence is not associated with pending work.
        unsafe { self.driver.device.reset_fences(&[self.fence]) }
            .map_err(|error| driver_error("vkResetFences", error))?;
        let commands = [self.command];
        let submission = [vk::SubmitInfo::builder().command_buffers(&commands).build()];
        self.pending = true;
        {
            let queue = self
                .driver
                .queue
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            // SAFETY: Shared queue mutex serializes submission; all referenced
            // resources remain retained until completion, drain or quarantine.
            let submitted = unsafe {
                self.driver
                    .device
                    .queue_submit(*queue, &submission, self.fence)
            };
            drop(queue);
            if let Err(error) = submitted {
                self.drain_after_failure();
                return Err(driver_error("vkQueueSubmit", error));
            }
        }
        // SAFETY: Fence is owned and submitted once; no concurrent reset is possible.
        if let Err(error) = unsafe {
            self.driver
                .device
                .wait_for_fences(&[self.fence], true, VULKAN_FENCE_TIMEOUT_NS)
        } {
            self.drain_after_failure();
            return Err(driver_error("vkWaitForFences", error));
        }
        self.pending = false;
        output.readback(dimensions)
    }

    fn drain_after_failure(&mut self) {
        let queue = self
            .driver
            .queue
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // SAFETY: Queue mutex synchronizes drain; no resources are released until confirmation.
        let drained = unsafe { self.driver.device.device_wait_idle() };
        drop(queue);
        if matches!(drained, Ok(()) | Err(vk::Result::ERROR_DEVICE_LOST)) {
            self.pending = false;
        }
        self.driver.unavailable.store(true, Ordering::Release);
    }
}

impl Drop for ComputePainter {
    fn drop(&mut self) {
        if self.pending {
            self.drain_after_failure();
        }
        if self.pending {
            // Unconfirmed work keeps all raw handles, storage and loader lifetime.
            // Terminal quarantine avoids freeing any object still used by the GPU.
            if let Some(output) = &self.output {
                std::mem::forget(Arc::clone(output));
            }
            if let Some(jobs) = &self.jobs {
                std::mem::forget(Arc::clone(jobs));
            }
            std::mem::forget(Arc::clone(&self.driver));
            return;
        }
        // SAFETY: Construction failures never submitted work; successful or
        // drained frames leave no pending use. Dependencies are destroyed in order.
        unsafe {
            if self.fence != vk::Fence::null() {
                self.driver.device.destroy_fence(self.fence, None);
            }
            if self.pool != vk::CommandPool::null() {
                self.driver.device.destroy_command_pool(self.pool, None);
            }
            if self.descriptors != vk::DescriptorPool::null() {
                self.driver
                    .device
                    .destroy_descriptor_pool(self.descriptors, None);
            }
            if self.pipeline != vk::Pipeline::null() {
                self.driver.device.destroy_pipeline(self.pipeline, None);
            }
            if self.pipeline_layout != vk::PipelineLayout::null() {
                self.driver
                    .device
                    .destroy_pipeline_layout(self.pipeline_layout, None);
            }
            if self.set_layout != vk::DescriptorSetLayout::null() {
                self.driver
                    .device
                    .destroy_descriptor_set_layout(self.set_layout, None);
            }
        }
    }
}

struct ShaderOwner {
    driver: Arc<DeviceOwner>,
    shader: vk::ShaderModule,
}

impl Drop for ShaderOwner {
    fn drop(&mut self) {
        // SAFETY: Pipeline creation finished/failed and no command references this module.
        unsafe { self.driver.device.destroy_shader_module(self.shader, None) };
    }
}

fn compile_shader() -> Result<Vec<u32>, VulkanError> {
    let module = naga::front::wgsl::parse_str(PAINT_SHADER)
        .map_err(|error| VulkanError::Shader(error.emit_to_string(PAINT_SHADER)))?;
    let info = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::PUSH_CONSTANT,
    )
    .validate(&module)
    .map_err(|error| VulkanError::Shader(error.to_string()))?;
    let pipeline = naga::back::spv::PipelineOptions {
        shader_stage: naga::ShaderStage::Compute,
        entry_point: "paint".into(),
    };
    naga::back::spv::write_vec(
        &module,
        &info,
        &naga::back::spv::Options::default(),
        Some(&pipeline),
    )
    .map_err(|error| VulkanError::Shader(error.to_string()))
}
