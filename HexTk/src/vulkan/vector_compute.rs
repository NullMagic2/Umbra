//! Module: hex_toolkit.vulkan.vector_compute
//! Purpose: Dispatch ordered sampled path fills through Vulkan compute.
//! Created: 2026-10-05
//! Architecture: Cached Naga shaders evaluate ordered f32 winding and sampled coverage; native
//! RGBA/BGRA and headless entries share one ABI with optional built-in-primary or ICC conversion.
//! Shared layouts, pipelines and persistent recorders also serve native presentation; recorders
//! split dispatches on core 1.1 devices. Parent modules own surfaces and profiles.
//! WGSL: https://www.w3.org/TR/WGSL/
//! Fences: https://docs.vulkan.org/spec/latest/chapters/synchronization.html
//! Dispatch base: https://docs.vulkan.org/refpages/latest/refpages/source/vkCmdDispatchBase.html

use super::presentation::PresentationTransform;
use super::{
    DeviceOwner, OutputStorage, UploadStorage, VULKAN_FENCE_TIMEOUT_NS, VulkanError, driver_error,
    pixel_word,
};
use crate::color::{RgbProfile, linear_profile_matrix};
use crate::surface::{CpuSurface, RGBA_CHANNEL_COUNT};
use crate::vector_render::{
    EDGE_COUNT_WORD, FIRST_EDGE_WORD, VECTOR_AFFINE_CLIP_MATRIX_WORDS, VECTOR_AFFINE_CLIP_START,
    VECTOR_BIN_COLUMNS_WORD, VECTOR_BIN_COUNT_WORD, VECTOR_BIN_ENABLED, VECTOR_BIN_HEADER_WORDS,
    VECTOR_BIN_MODE_WORD, VECTOR_BIN_START_WORD, VECTOR_BIN_TILE_WORDS, VECTOR_CIRCLE_DELTA_X_WORD,
    VECTOR_CIRCLE_DELTA_Y_WORD, VECTOR_CIRCLE_RADIUS_DELTA_WORD, VECTOR_CIRCLE_RADIUS_WORD,
    VECTOR_CLIP_AFFINE, VECTOR_CLIP_EMPTY, VECTOR_CLIP_MAXIMUM_X_EXCLUSIVE,
    VECTOR_CLIP_MAXIMUM_Y_EXCLUSIVE, VECTOR_CLIP_POLICY_WORD, VECTOR_EDGE_WORDS,
    VECTOR_ENCODED_GRADIENT_FLAG, VECTOR_GRADIENT_ALPHA_WORD, VECTOR_GRADIENT_AXIS_X_WORD,
    VECTOR_GRADIENT_AXIS_Y_WORD, VECTOR_GRADIENT_BLUE_WORD, VECTOR_GRADIENT_FLAG,
    VECTOR_GRADIENT_GREEN_WORD, VECTOR_GRADIENT_HEADER_WORDS, VECTOR_GRADIENT_OFFSET_WORD,
    VECTOR_GRADIENT_ORIGIN_X_WORD, VECTOR_GRADIENT_ORIGIN_Y_WORD, VECTOR_GRADIENT_OUTPUT_P3_WORD,
    VECTOR_GRADIENT_RED_WORD, VECTOR_GRADIENT_REFLECT, VECTOR_GRADIENT_REPEAT,
    VECTOR_GRADIENT_SPREAD_WORD, VECTOR_GRADIENT_STOP_WORDS, VECTOR_IMAGE_DX_WORD,
    VECTOR_IMAGE_DY_WORD, VECTOR_IMAGE_EXTEND_WORD, VECTOR_IMAGE_FILTER_WORD, VECTOR_IMAGE_FLAG,
    VECTOR_IMAGE_HEADER_WORDS, VECTOR_IMAGE_HEIGHT_WORD, VECTOR_IMAGE_INTERPOLATION_WORD,
    VECTOR_IMAGE_PAD, VECTOR_IMAGE_REFLECT, VECTOR_IMAGE_REPEAT, VECTOR_IMAGE_SOURCE_P3_WORD,
    VECTOR_IMAGE_TEXEL_WORDS, VECTOR_IMAGE_TRANSPARENT, VECTOR_IMAGE_WIDTH_WORD,
    VECTOR_IMAGE_XX_WORD, VECTOR_IMAGE_XY_WORD, VECTOR_IMAGE_YX_WORD, VECTOR_IMAGE_YY_WORD,
    VECTOR_JOB_PREFIX_WORDS, VECTOR_JOB_WORDS, VECTOR_LINEAR_SAMPLES, VECTOR_PAINT_COUNT_WORD,
    VECTOR_PAINT_FIRST_WORD, VECTOR_RADIAL_AXIS_X_WORD, VECTOR_RADIAL_AXIS_Y_WORD,
    VECTOR_RADIAL_GRADIENT_FLAG, VECTOR_RADIAL_HEADER_WORDS, VECTOR_RULE_MASK, VECTOR_RULE_WORD,
    VECTOR_TILE_SIDE, VECTOR_TWO_CIRCLE_FLAG, VECTOR_TWO_CIRCLE_HEADER_WORDS, VectorCoverage,
    VectorScene,
};
use crate::vector_render::{
    VECTOR_CENTER_COVERAGE_FLAG, VECTOR_SUBPIXEL_BGR, VECTOR_SUBPIXEL_CROSS_SAMPLES,
    VECTOR_SUBPIXEL_FILTER, VECTOR_SUBPIXEL_MASK, VECTOR_SUBPIXEL_SHIFT, VECTOR_SUBPIXEL_STRIPES,
    VECTOR_SUBPIXEL_VBGR, VECTOR_SUBPIXEL_VRGB,
};
use ash::{Device, vk};
use std::ffi::CStr;
use std::fmt::Write;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{
    Arc, Mutex, PoisonError,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle};

/// Shader workgroup side; each invocation owns one output pixel.
pub const VECTOR_WORKGROUP_SIDE: u32 = 8;
/// Maximum persistent private CPU vector command recorders, distinct from GPU lanes.
pub const MAX_VECTOR_RECORDING_WORKERS: usize = 4;
/// Push protocol words: width, height, count and flags, background pixel, sample count.
pub(super) const VECTOR_PUSH_WORDS: usize = 5;
pub(super) const VECTOR_PUSH_BYTES: usize = VECTOR_PUSH_WORDS * WORD_BYTES;
pub(super) const OUTPUT_BINDING: u32 = 0;
pub(super) const GEOMETRY_BINDING: u32 = 1;
pub(super) const ICC_BINDING: u32 = 2;
const WORD_BYTES: usize = size_of::<u32>();
const VECTOR_PREFIX_BYTES: u64 = (VECTOR_JOB_PREFIX_WORDS * WORD_BYTES) as u64;
const RECORDING_WORKER_NAME: &str = "hex-toolkit-vector-record";
// Retained exported-profile pipelines; the oldest entry is replaced round-robin.
#[cfg(target_os = "linux")]
const MAX_VECTOR_ICC_CACHES: usize = 3;
const NATIVE_SOURCE_P3_BIT: u32 = 1 << 16;
const NATIVE_OUTPUT_P3_BIT: u32 = 1 << 17;
const NATIVE_TRANSFORM_SHIFT: u32 = 18;
const NATIVE_TRANSFORM_MASK: u32 = PresentationTransform::MirrorRotate270 as u32;
const NATIVE_PREMULTIPLIED_BIT: u32 = 1 << 21;

/// Native entries encode two built-in profile flags above the fill count.
/// Headless entries keep their original count/push/geometry protocol.
fn native_profile_count(scene: &VectorScene, output: RgbProfile) -> u32 {
    let mut count = scene.jobs() as u32;
    if scene.output_profile() == RgbProfile::DisplayP3 {
        count |= NATIVE_SOURCE_P3_BIT;
    }
    if output == RgbProfile::DisplayP3 {
        count |= NATIVE_OUTPUT_P3_BIT;
    }
    count
}

pub(super) fn native_surface_count(
    scene: &VectorScene,
    output: RgbProfile,
    transform: PresentationTransform,
    premultiplied: bool,
) -> u32 {
    let premultiplied = if premultiplied {
        NATIVE_PREMULTIPLIED_BIT
    } else {
        0
    };
    native_profile_count(scene, output)
        | ((transform as u32) << NATIVE_TRANSFORM_SHIFT)
        | premultiplied
}

/// Packs the five-word push protocol for one scene with the given count word.
pub(super) fn vector_push(scene: &VectorScene, count: u32) -> [u8; VECTOR_PUSH_BYTES] {
    let words = [
        scene.dimensions().width(),
        scene.dimensions().height(),
        count,
        pixel_word(scene.background()),
        scene.coverage().samples(),
    ];
    let mut bytes = [0; VECTOR_PUSH_BYTES];
    for (chunk, word) in bytes.chunks_exact_mut(WORD_BYTES).zip(words) {
        chunk.copy_from_slice(&word.to_ne_bytes());
    }
    bytes
}

/// Storage-byte order selected at pipeline creation; geometry/background stay RGBA.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum VectorOutputOrder {
    Rgba = 0,
    Bgra = 1,
}

#[derive(Clone, Copy)]
pub(super) enum VectorShaderVariant {
    Headless = 0,
    Native = 1,
    NativeIcc = 2,
}

impl VectorShaderVariant {
    fn entry(self, order: VectorOutputOrder) -> &'static CStr {
        use VectorOutputOrder::{Bgra, Rgba};
        match (self, order) {
            (Self::Headless, Rgba) => c"vector_fill",
            (Self::Headless, Bgra) => c"vector_fill_bgra",
            (Self::Native, Rgba) => c"vector_native_rgba",
            (Self::Native, Bgra) => c"vector_native_bgra",
            (Self::NativeIcc, Rgba) => c"vector_icc_rgba",
            (Self::NativeIcc, Bgra) => c"vector_icc_bgra",
        }
    }
}

/// Owner-scoped compiler output for each entry/order pair; failed entries are not cached.
#[derive(Default)]
pub(super) struct VectorShaderCache {
    entries: [[Option<Arc<[u32]>>; 2]; 3],
    program: Option<(naga::Module, naga::valid::ModuleInfo)>,
}

impl VectorShaderCache {
    pub(super) fn words(
        &mut self,
        variant: VectorShaderVariant,
        order: VectorOutputOrder,
    ) -> Result<Arc<[u32]>, VulkanError> {
        let entry = &mut self.entries[variant as usize][order as usize];
        if let Some(words) = entry {
            return Ok(Arc::clone(words));
        }
        if self.program.is_none() {
            let source = profile_shader();
            let module = naga::front::wgsl::parse_str(&source)
                .map_err(|error| VulkanError::Shader(error.emit_to_string(&source)))?;
            let info = naga::valid::Validator::new(
                naga::valid::ValidationFlags::all(),
                naga::valid::Capabilities::PUSH_CONSTANT,
            )
            .validate(&module)
            .map_err(|error| VulkanError::Shader(error.to_string()))?;
            self.program = Some((module, info));
        }
        let (module, info) = self.program.as_ref().expect("parsed vector program");
        let pipeline = naga::back::spv::PipelineOptions {
            shader_stage: naga::ShaderStage::Compute,
            entry_point: variant
                .entry(order)
                .to_str()
                .expect("ASCII entry name")
                .into(),
        };
        let words: Arc<[u32]> = naga::back::spv::write_vec(
            module,
            info,
            &naga::back::spv::Options::default(),
            Some(&pipeline),
        )
        .map_err(|error| VulkanError::Shader(error.to_string()))?
        .into();
        self.entries[variant as usize][order as usize] = Some(Arc::clone(&words));
        Ok(words)
    }
}

/// Storage bytes and workgroup grid of one scene frame.
#[derive(Clone, Copy)]
pub(super) struct VectorFrameSize {
    pub(super) output_bytes: u64,
    pub(super) geometry_bytes: u64,
    pub(super) groups: [u32; 3],
}

/// Returns the frame size when the device storage range and dispatch counts admit it.
pub(super) fn frame_size(
    scene: &VectorScene,
    limits: &vk::PhysicalDeviceLimits,
) -> Option<VectorFrameSize> {
    let dimensions = scene.dimensions();
    let size = VectorFrameSize {
        output_bytes: dimensions.pixel_count() * RGBA_CHANNEL_COUNT as u64,
        geometry_bytes: scene.storage_bytes() as u64,
        groups: [
            dimensions.width().div_ceil(VECTOR_WORKGROUP_SIDE),
            dimensions.height().div_ceil(VECTOR_WORKGROUP_SIDE),
            1,
        ],
    };
    let range = u64::from(limits.max_storage_buffer_range);
    let fits = size.output_bytes <= range
        && size.geometry_bytes <= range
        && size
            .groups
            .iter()
            .zip(limits.max_compute_work_group_count)
            .all(|(&n, max)| n <= max);
    fits.then_some(size)
}

/// Whether device limits admit the vector shader with the given storage binding count.
pub(super) fn supports_vector_limits(limits: &vk::PhysicalDeviceLimits, bindings: u32) -> bool {
    limits.max_compute_work_group_size[0] >= VECTOR_WORKGROUP_SIDE
        && limits.max_compute_work_group_size[1] >= VECTOR_WORKGROUP_SIDE
        && limits.max_compute_work_group_invocations
            >= VECTOR_WORKGROUP_SIDE * VECTOR_WORKGROUP_SIDE
        && limits.max_push_constants_size >= VECTOR_PUSH_BYTES as u32
        && limits.max_per_stage_descriptor_storage_buffers >= bindings
        && limits.max_descriptor_set_storage_buffers >= bindings
        && u64::from(limits.max_storage_buffer_range) >= VECTOR_PREFIX_BYTES
}

/// Storage-buffer set layout, push layout and one descriptor set for vector pipelines.
/// Owners destroy it after qualified GPU completion; null handles are ignored by Vulkan.
#[derive(Default)]
pub(super) struct VectorLayout {
    set_layout: vk::DescriptorSetLayout,
    pub(super) pipeline_layout: vk::PipelineLayout,
    descriptors: vk::DescriptorPool,
    pub(super) set: vk::DescriptorSet,
}

impl VectorLayout {
    /// Creates storage bindings zero through bindings - 1; failures destroy partial objects.
    pub(super) fn new(device: &Device, bindings: u32) -> Result<Self, VulkanError> {
        let mut layout = Self::default();
        match layout.create(device, bindings) {
            Ok(()) => Ok(layout),
            Err(error) => {
                // SAFETY: Partially created objects were never used by any command.
                unsafe { layout.destroy(device) };
                Err(error)
            }
        }
    }

    fn create(&mut self, device: &Device, bindings: u32) -> Result<(), VulkanError> {
        let records: Vec<_> = (0..bindings)
            .map(|binding| {
                vk::DescriptorSetLayoutBinding::builder()
                    .binding(binding)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE)
                    .build()
            })
            .collect();
        // SAFETY: Initialized storage-buffer bindings live through the call on a live device.
        self.set_layout = unsafe {
            device.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::builder().bindings(&records),
                None,
            )
        }
        .map_err(|error| driver_error("vkCreateDescriptorSetLayout(vector)", error))?;
        let layouts = [self.set_layout];
        let ranges = [vk::PushConstantRange {
            stage_flags: vk::ShaderStageFlags::COMPUTE,
            offset: 0,
            size: VECTOR_PUSH_BYTES as u32,
        }];
        // SAFETY: Owned set layout and push range within caller-checked device limits.
        self.pipeline_layout = unsafe {
            device.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::builder()
                    .set_layouts(&layouts)
                    .push_constant_ranges(&ranges),
                None,
            )
        }
        .map_err(|error| driver_error("vkCreatePipelineLayout(vector)", error))?;
        let sizes = [vk::DescriptorPoolSize {
            ty: vk::DescriptorType::STORAGE_BUFFER,
            descriptor_count: bindings,
        }];
        // SAFETY: Pool capacity covers exactly one matching set.
        self.descriptors = unsafe {
            device.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::builder()
                    .max_sets(1)
                    .pool_sizes(&sizes),
                None,
            )
        }
        .map_err(|error| driver_error("vkCreateDescriptorPool(vector)", error))?;
        // SAFETY: Matching owned layout and pool capacity.
        self.set = unsafe {
            device.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::builder()
                    .descriptor_pool(self.descriptors)
                    .set_layouts(&layouts),
            )
        }
        .map_err(|error| driver_error("vkAllocateDescriptorSets(vector)", error))?[0];
        Ok(())
    }

    /// Points one binding at buffer. Safety: no pending command uses this set, and buffer
    /// belongs to device and outlives every command recorded with the set.
    pub(super) unsafe fn bind(
        &self,
        device: &Device,
        binding: u32,
        buffer: vk::Buffer,
        range: u64,
    ) {
        let information = [vk::DescriptorBufferInfo {
            buffer,
            offset: 0,
            range,
        }];
        let write = [vk::WriteDescriptorSet::builder()
            .dst_set(self.set)
            .dst_binding(binding)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .buffer_info(&information)
            .build()];
        // SAFETY: Caller guarantees the set is idle and the buffer outlives its use.
        unsafe { device.update_descriptor_sets(&write, &[]) };
    }

    /// Safety: no pending GPU work may use these objects; device is their live parent.
    pub(super) unsafe fn destroy(&self, device: &Device) {
        // SAFETY: Caller qualified completion; destroying null handles has no effect.
        unsafe {
            device.destroy_descriptor_pool(self.descriptors, None);
            device.destroy_pipeline_layout(self.pipeline_layout, None);
            device.destroy_descriptor_set_layout(self.set_layout, None);
        }
    }
}

/// Builds one compute pipeline for a cached shader entry on the given layout.
pub(super) fn create_vector_pipeline(
    device: &Device,
    shaders: &Mutex<VectorShaderCache>,
    layout: vk::PipelineLayout,
    variant: VectorShaderVariant,
    order: VectorOutputOrder,
    dispatch_base: bool,
) -> Result<vk::Pipeline, VulkanError> {
    let spirv = shaders
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .words(variant, order)?;
    // SAFETY: Rust Naga validated aligned SPIR-V words for this exact entry.
    let shader = unsafe {
        device.create_shader_module(&vk::ShaderModuleCreateInfo::builder().code(&spirv), None)
    }
    .map_err(|error| driver_error("vkCreateShaderModule(vector)", error))?;
    let stage = vk::PipelineShaderStageCreateInfo::builder()
        .stage(vk::ShaderStageFlags::COMPUTE)
        .module(shader)
        .name(variant.entry(order))
        .build();
    let flags = if dispatch_base {
        vk::PipelineCreateFlags::DISPATCH_BASE
    } else {
        vk::PipelineCreateFlags::empty()
    };
    let info = [vk::ComputePipelineCreateInfo::builder()
        .stage(stage)
        .layout(layout)
        .flags(flags)
        .build()];
    // SAFETY: Entry, storage bindings and push ABI match the layout; no work uses the result.
    let created =
        unsafe { device.create_compute_pipelines(vk::PipelineCache::null(), &info, None) };
    // SAFETY: Pipeline creation returned and no command references shader module objects.
    unsafe { device.destroy_shader_module(shader, None) };
    match created {
        Ok(pipelines) => Ok(pipelines[0]),
        Err((pipelines, error)) => {
            for pipeline in pipelines {
                // SAFETY: Partial handles were never used; null handles are ignored.
                unsafe { device.destroy_pipeline(pipeline, None) };
            }
            Err(driver_error("vkCreateComputePipelines(vector)", error))
        }
    }
}

#[derive(Clone, Copy)]
struct RecordRequest {
    pipeline: vk::Pipeline,
    layout: vk::PipelineLayout,
    set: vk::DescriptorSet,
    push: [u8; VECTOR_PUSH_BYTES],
    base_y: u32,
    groups: [u32; 3],
}

struct Recorder {
    requests: SyncSender<RecordRequest>,
    replies: Receiver<Result<vk::CommandBuffer, VulkanError>>,
    thread: Option<JoinHandle<()>>,
}

/// Persistent workers with private pools; owners retain device, pipelines and storage until
/// replies drain and GPU completion qualifies. Quarantine keeps possibly pending pools.
pub(super) struct VectorRecorders {
    workers: Vec<Recorder>,
    retain_pools: Arc<AtomicBool>,
}

fn recorder_terminated() -> VulkanError {
    VulkanError::ComputeUnavailable("vector recording worker terminated")
}

impl VectorRecorders {
    pub(super) fn new(device: &Device, family: u32, count: usize) -> Result<Self, VulkanError> {
        let mut owner = Self {
            workers: Vec::with_capacity(count),
            retain_pools: Arc::new(AtomicBool::new(false)),
        };
        for _ in 0..count {
            let (requests, inbox) = mpsc::sync_channel(1);
            let (results, replies) = mpsc::sync_channel(1);
            let device = device.clone();
            let retain = Arc::clone(&owner.retain_pools);
            let thread = thread::Builder::new()
                .name(RECORDING_WORKER_NAME.into())
                .spawn(move || run_recorder(device, family, retain, inbox, results))
                .map_err(VulkanError::WorkerSpawn)?;
            owner.workers.push(Recorder {
                requests,
                replies,
                thread: Some(thread),
            });
        }
        // Drain every started worker's initialization, including failures, before returning.
        let mut failure = None;
        for worker in &owner.workers {
            if let Err(error) = worker
                .replies
                .recv()
                .unwrap_or_else(|_| Err(recorder_terminated()))
            {
                failure.get_or_insert(error);
            }
        }
        failure.map_or(Ok(owner), Err)
    }

    /// Records nonempty, disjoint, exhaustive workgroup-row bands, one per worker. Every
    /// issued reply is drained, on errors too, before the caller may change resources.
    pub(super) fn record(
        &self,
        pipeline: vk::Pipeline,
        layout: vk::PipelineLayout,
        set: vk::DescriptorSet,
        push: [u8; VECTOR_PUSH_BYTES],
        groups: [u32; 3],
    ) -> Result<Vec<vk::CommandBuffer>, VulkanError> {
        let count = self.workers.len().min(groups[1] as usize);
        let workers = &self.workers[..count];
        let mut issued = [false; MAX_VECTOR_RECORDING_WORKERS];
        let mut base_y = 0;
        let mut failure = None;
        for (index, worker) in workers.iter().enumerate() {
            let rows = groups[1] / count as u32 + u32::from(index < groups[1] as usize % count);
            let request = RecordRequest {
                pipeline,
                layout,
                set,
                push,
                base_y,
                groups: [groups[0], rows, groups[2]],
            };
            base_y += rows;
            match worker.requests.send(request) {
                Ok(()) => issued[index] = true,
                Err(_) => {
                    failure.get_or_insert_with(recorder_terminated);
                }
            }
        }
        let mut commands = Vec::with_capacity(count);
        for (worker, _) in workers.iter().zip(issued).filter(|(_, issued)| *issued) {
            match worker
                .replies
                .recv()
                .unwrap_or_else(|_| Err(recorder_terminated()))
            {
                Ok(command) => commands.push(command),
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
        failure.map_or(Ok(commands), Err)
    }

    /// Called before shutdown when GPU completion is unqualified: workers then exit
    /// without destroying pools that may hold pending secondary buffers.
    pub(super) fn quarantine(&self) {
        self.retain_pools.store(true, Ordering::Release);
    }
}

impl Drop for VectorRecorders {
    fn drop(&mut self) {
        // Dropping the request senders ends each worker loop before joining.
        let threads: Vec<_> = self
            .workers
            .iter_mut()
            .filter_map(|w| w.thread.take())
            .collect();
        self.workers.clear();
        for thread in threads {
            let _ = thread.join();
        }
    }
}

fn run_recorder(
    device: Device,
    family: u32,
    retain: Arc<AtomicBool>,
    inbox: Receiver<RecordRequest>,
    replies: SyncSender<Result<vk::CommandBuffer, VulkanError>>,
) {
    let pool = match SecondaryPool::new(device, family, retain) {
        Ok(pool) => pool,
        Err(error) => {
            let _ = replies.send(Err(error));
            return;
        }
    };
    if replies.send(Ok(pool.command)).is_err() {
        return;
    }
    while let Ok(request) = inbox.recv() {
        if replies.send(pool.record(request)).is_err() {
            return;
        }
    }
}

struct SecondaryPool {
    device: Device,
    pool: vk::CommandPool,
    command: vk::CommandBuffer,
    retain: Arc<AtomicBool>,
}

impl SecondaryPool {
    fn new(device: Device, family: u32, retain: Arc<AtomicBool>) -> Result<Self, VulkanError> {
        let mut owner = Self {
            device,
            pool: vk::CommandPool::null(),
            command: vk::CommandBuffer::null(),
            retain,
        };
        // SAFETY: This persistent worker alone owns its pool; the family belongs to
        // the exact retained device and supports the selected compute queue.
        owner.pool = unsafe {
            owner.device.create_command_pool(
                &vk::CommandPoolCreateInfo::builder()
                    .queue_family_index(family)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )
        }
        .map_err(|error| driver_error("vkCreateCommandPool(vector secondary)", error))?;
        // SAFETY: The owned live pool allocates one exclusively used secondary.
        owner.command = unsafe {
            owner.device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::builder()
                    .command_pool(owner.pool)
                    .level(vk::CommandBufferLevel::SECONDARY)
                    .command_buffer_count(1),
            )
        }
        .map_err(|error| driver_error("vkAllocateCommandBuffers(vector secondary)", error))?[0];
        Ok(owner)
    }

    fn record(&self, request: RecordRequest) -> Result<vk::CommandBuffer, VulkanError> {
        // SAFETY: The owner sends a request only after the previous frame fence or before
        // any submission; this worker is the only host recorder for this pool.
        unsafe {
            self.device
                .reset_command_buffer(self.command, vk::CommandBufferResetFlags::empty())
        }
        .map_err(|error| driver_error("vkResetCommandBuffer(vector secondary)", error))?;
        let inheritance = vk::CommandBufferInheritanceInfo::default();
        // SAFETY: Reset secondary compute buffer outside render passes, with initialized
        // inheritance and no query state; it executes once in the owner primary.
        unsafe {
            self.device.begin_command_buffer(
                self.command,
                &vk::CommandBufferBeginInfo::builder()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT)
                    .inheritance_info(&inheritance),
            )
        }
        .map_err(|error| driver_error("vkBeginCommandBuffer(vector secondary)", error))?;
        // SAFETY: The owner retains matching pipeline, set, push ABI and buffers until completion;
        // bands partition workgroup rows, so workers write disjoint pixels.
        unsafe {
            let compute = vk::PipelineBindPoint::COMPUTE;
            self.device
                .cmd_bind_pipeline(self.command, compute, request.pipeline);
            self.device.cmd_bind_descriptor_sets(
                self.command,
                compute,
                request.layout,
                0,
                &[request.set],
                &[],
            );
            self.device.cmd_push_constants(
                self.command,
                request.layout,
                vk::ShaderStageFlags::COMPUTE,
                0,
                &request.push,
            );
            let [x, y, z] = request.groups;
            self.device
                .cmd_dispatch_base(self.command, 0, request.base_y, 0, x, y, z);
            self.device.end_command_buffer(self.command)
        }
        .map_err(|error| driver_error("vkEndCommandBuffer(vector secondary)", error))?;
        Ok(self.command)
    }
}

impl Drop for SecondaryPool {
    fn drop(&mut self) {
        if self.retain.load(Ordering::Acquire) {
            return;
        }
        // SAFETY: The owner joins workers only after qualified completion or before any
        // submission; pool destruction frees its secondary buffer on the live device.
        unsafe { self.device.destroy_command_pool(self.pool, None) };
    }
}

fn device_limits(driver: &DeviceOwner) -> vk::PhysicalDeviceLimits {
    // SAFETY: The physical device belongs to the retained live instance; immutable query.
    unsafe {
        driver
            .instance_owner
            .instance
            .get_physical_device_properties(driver.physical_device)
    }
    .limits
}

/// Serialized headless painter; the parent mutex serializes descriptors, storage and
/// submissions. Optional parallel recorders split dispatches on dispatch-base devices.
pub(super) struct VectorComputePainter {
    driver: Arc<DeviceOwner>,
    layout: VectorLayout,
    pipelines: [vk::Pipeline; 2],
    pool: vk::CommandPool,
    command: vk::CommandBuffer,
    fence: vk::Fence,
    output: Option<OutputStorage>,
    jobs: Option<UploadStorage>,
    uploaded: std::sync::Weak<Vec<u32>>,
    pending: bool,
    recorders: Option<VectorRecorders>,
    #[cfg(target_os = "linux")]
    submission_attempted: bool,
    #[cfg(target_os = "linux")]
    export_image: Option<Arc<super::dma_buf::ExportImage>>,
    #[cfg(target_os = "linux")]
    icc: [Option<ExportIccCache>; MAX_VECTOR_ICC_CACHES],
    #[cfg(target_os = "linux")]
    next_icc_replace: usize,
}

impl VectorComputePainter {
    pub(super) fn new(driver: Arc<DeviceOwner>) -> Result<Self, VulkanError> {
        if cfg!(target_endian = "big") {
            return Err(VulkanError::ComputeUnavailable(
                "vector RGBA storage currently requires a little-endian host",
            ));
        }
        if !driver.supports_compute {
            return Err(VulkanError::ComputeUnavailable(
                "selected queue or storage-buffer shader capability is unavailable",
            ));
        }
        if !supports_vector_limits(&device_limits(&driver), GEOMETRY_BINDING + 1) {
            return Err(VulkanError::ComputeUnavailable(
                "device limits do not support the vector fill shader",
            ));
        }
        let layout = VectorLayout::new(&driver.device, GEOMETRY_BINDING + 1)?;
        let mut owner = Self {
            driver,
            layout,
            pipelines: [vk::Pipeline::null(); 2],
            pool: vk::CommandPool::null(),
            command: vk::CommandBuffer::null(),
            fence: vk::Fence::null(),
            output: None,
            jobs: None,
            uploaded: std::sync::Weak::new(),
            pending: false,
            recorders: None,
            #[cfg(target_os = "linux")]
            submission_attempted: false,
            #[cfg(target_os = "linux")]
            export_image: None,
            #[cfg(target_os = "linux")]
            icc: Default::default(),
            #[cfg(target_os = "linux")]
            next_icc_replace: 0,
        };
        owner.headless_pipeline(VectorOutputOrder::Rgba)?;
        let device = &owner.driver.device;
        // SAFETY: Selected family supports compute; the parent mutex serializes host use.
        owner.pool = unsafe {
            device.create_command_pool(
                &vk::CommandPoolCreateInfo::builder()
                    .queue_family_index(owner.driver.queue_family)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )
        }
        .map_err(|error| driver_error("vkCreateCommandPool", error))?;
        // SAFETY: Pool capacity and lifetime support one owned primary command buffer.
        owner.command = unsafe {
            device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::builder()
                    .command_pool(owner.pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )
        }
        .map_err(|error| driver_error("vkAllocateCommandBuffers", error))?[0];
        // SAFETY: Default fence is unsignaled and owned for the painter lifetime.
        owner.fence = unsafe { device.create_fence(&vk::FenceCreateInfo::default(), None) }
            .map_err(|error| driver_error("vkCreateFence", error))?;
        owner.jobs = Some(UploadStorage::new(
            Arc::clone(&owner.driver),
            VECTOR_PREFIX_BYTES,
        )?);
        if owner.driver.supports_dispatch_base {
            let workers = thread::available_parallelism()
                .map_or(1, |count| count.get())
                .min(MAX_VECTOR_RECORDING_WORKERS);
            let device = &owner.driver.device;
            owner.recorders = Some(VectorRecorders::new(
                device,
                owner.driver.queue_family,
                workers,
            )?);
        }
        Ok(owner)
    }

    fn headless_pipeline(&mut self, order: VectorOutputOrder) -> Result<vk::Pipeline, VulkanError> {
        let pipeline = &mut self.pipelines[order as usize];
        if *pipeline == vk::Pipeline::null() {
            *pipeline = create_vector_pipeline(
                &self.driver.device,
                &self.driver.vector_shaders,
                self.layout.pipeline_layout,
                VectorShaderVariant::Headless,
                order,
                self.driver.supports_dispatch_base,
            )?;
        }
        Ok(*pipeline)
    }

    /// Serialized blocking render with RGBA readback, for a render worker; first use may
    /// compile a pipeline and spawn recorders.
    pub(super) fn render(&mut self, scene: &VectorScene) -> Result<CpuSurface, VulkanError> {
        #[cfg(target_os = "linux")]
        self.dispatch(scene, None, None)?;
        #[cfg(not(target_os = "linux"))]
        self.dispatch(scene)?;
        self.output
            .as_ref()
            .expect("completed vector output")
            .readback(scene.dimensions())
    }

    /// Worker-only ICC dispatch with completed straight-RGBA readback in the output profile.
    #[cfg(target_os = "linux")]
    pub(super) fn render_icc(
        &mut self,
        scene: &VectorScene,
        output: &super::dma_buf::VulkanDmaBufIccOutput,
    ) -> Result<CpuSurface, VulkanError> {
        let work = scene
            .dimensions()
            .pixel_count()
            .checked_mul(output.info().curve_work_per_pixel);
        if work.is_none_or(|work| work > super::presentation::color::MAX_NATIVE_ICC_CURVE_WORK) {
            return Err(VulkanError::ComputeUnavailable(
                "ICC readback curve-work limit",
            ));
        }
        self.dispatch(scene, None, Some(output))?;
        self.output
            .as_ref()
            .expect("completed ICC output")
            .readback(scene.dimensions())
    }

    #[cfg(target_os = "linux")]
    pub(super) fn render_export(
        &mut self,
        scene: &VectorScene,
        image: Arc<super::dma_buf::ExportImage>,
        icc: Option<&super::dma_buf::VulkanDmaBufIccOutput>,
    ) -> Result<(), VulkanError> {
        self.dispatch(scene, Some(image), icc)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn submission_attempted(&self) -> bool {
        self.submission_attempted
    }

    #[cfg(target_os = "linux")]
    pub(super) fn has_pending_work(&self) -> bool {
        self.pending
    }

    fn dispatch(
        &mut self,
        scene: &VectorScene,
        #[cfg(target_os = "linux")] image: Option<Arc<super::dma_buf::ExportImage>>,
        #[cfg(target_os = "linux")] icc: Option<&super::dma_buf::VulkanDmaBufIccOutput>,
    ) -> Result<(), VulkanError> {
        if self.driver.unavailable.load(Ordering::Acquire) {
            return Err(VulkanError::UnavailableAfterCleanupFailure);
        }
        #[cfg(target_os = "linux")]
        let (order, exporting) = (
            image
                .as_ref()
                .map_or(VectorOutputOrder::Rgba, |image| image.output_order()),
            image.is_some(),
        );
        #[cfg(target_os = "linux")]
        {
            self.submission_attempted = false;
            self.export_image = image;
        }
        #[cfg(not(target_os = "linux"))]
        let (order, exporting) = (VectorOutputOrder::Rgba, false);
        let size = frame_size(scene, &device_limits(&self.driver)).ok_or(
            VulkanError::ComputeUnavailable("vector frame exceeds storage or dispatch limits"),
        )?;
        #[cfg(target_os = "linux")]
        let (pipeline, icc_index) = match icc {
            Some(output) => {
                let index = self.prepare_icc_cache(output, order)?;
                let cache = self.icc[index].as_mut().expect("prepared ICC cache");
                (cache.pipeline(order)?, Some(index))
            }
            None => (self.headless_pipeline(order)?, None),
        };
        #[cfg(not(target_os = "linux"))]
        let pipeline = self.headless_pipeline(order)?;
        // VectorScene owns private validated packing/admission fields, so the
        // shader cannot receive unchecked counts, indices or sample policies.
        if !self
            .jobs
            .as_ref()
            .is_some_and(|jobs| jobs.device.byte_count >= size.geometry_bytes)
        {
            self.uploaded = std::sync::Weak::new();
            self.jobs = None;
            self.jobs = Some(UploadStorage::new(
                Arc::clone(&self.driver),
                size.geometry_bytes,
            )?);
        }
        if !self
            .output
            .as_ref()
            .is_some_and(|output| output.render.byte_count >= size.output_bytes)
        {
            self.output = None;
            self.output = Some(OutputStorage::new(
                Arc::clone(&self.driver),
                scene.dimensions(),
                vk::BufferUsageFlags::STORAGE_BUFFER,
                !exporting,
            )?);
        } else if !exporting {
            self.output
                .as_mut()
                .expect("reused vector output")
                .prepare_readback()?;
        }
        let output = self.output.as_ref().expect("prepared vector output");
        let geometry = self.jobs.as_ref().expect("prepared vector geometry");
        // Only completed submissions can reuse the immutable geometry. Retire
        // the old identity before writing, including on partial upload errors.
        let reuse = self
            .uploaded
            .upgrade()
            .is_some_and(|last| Arc::ptr_eq(&last, scene.packed_geometry()));
        let upload = if reuse {
            None
        } else {
            self.uploaded = std::sync::Weak::new();
            Some(geometry.write_words(scene.words())?)
        };
        let device = &self.driver.device;
        #[cfg(target_os = "linux")]
        let layout = match icc_index {
            Some(index) => &self.icc[index].as_ref().expect("prepared ICC cache").layout,
            None => &self.layout,
        };
        #[cfg(not(target_os = "linux"))]
        let layout = &self.layout;
        let (pipeline_layout, set) = (layout.pipeline_layout, layout.set);
        // SAFETY: Exclusive painter access and the completed previous fence leave the set idle;
        // uncertain completion permanently disables this shared driver and retains storage.
        unsafe {
            layout.bind(
                device,
                OUTPUT_BINDING,
                output.render.buffer,
                size.output_bytes,
            );
            layout.bind(
                device,
                GEOMETRY_BINDING,
                geometry.device.buffer,
                size.geometry_bytes,
            );
        }
        // SAFETY: The previous submission completed; the pool allows individual reset.
        unsafe { device.reset_command_buffer(self.command, vk::CommandBufferResetFlags::empty()) }
            .map_err(|error| driver_error("vkResetCommandBuffer", error))?;
        // SAFETY: Reset owned primary buffer and serialized recording.
        unsafe {
            device.begin_command_buffer(
                self.command,
                &vk::CommandBufferBeginInfo::builder()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )
        }
        .map_err(|error| driver_error("vkBeginCommandBuffer", error))?;
        if let Some(bytes) = upload {
            geometry.record_upload(self.command, bytes)?;
        }
        let count = scene.jobs() as u32;
        #[cfg(target_os = "linux")]
        let count = match icc_index {
            Some(index) => {
                let cache = self.icc[index].as_ref().expect("prepared ICC cache");
                if !cache.uploaded {
                    cache
                        .profile
                        .record_upload(self.command, cache.profile.device.byte_count)?;
                }
                native_profile_count(scene, scene.output_profile())
            }
            None => count,
        };
        let push = vector_push(scene, count);
        let secondary = match &self.recorders {
            Some(recorders) if size.groups[1] > 1 => {
                Some(recorders.record(pipeline, pipeline_layout, set, push, size.groups)?)
            }
            _ => None,
        };
        let barrier = |source, destination| {
            [vk::BufferMemoryBarrier::builder()
                .buffer(output.render.buffer)
                .offset(0)
                .size(size.output_bytes)
                .src_access_mask(source)
                .dst_access_mask(destination)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .build()]
        };
        let reuse = barrier(
            vk::AccessFlags::SHADER_WRITE | vk::AccessFlags::TRANSFER_READ,
            vk::AccessFlags::SHADER_WRITE,
        );
        // SAFETY: Checked descriptors, push protocol, retained storage and pipeline; groups
        // obey device limits and edge invocations exit before storage access.
        unsafe {
            device.cmd_pipeline_barrier(
                self.command,
                vk::PipelineStageFlags::COMPUTE_SHADER | vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                &reuse,
                &[],
            );
            if let Some(commands) = &secondary {
                // All private recordings ended; pools stay owned through this frame fence.
                device.cmd_execute_commands(self.command, commands);
            } else {
                let compute = vk::PipelineBindPoint::COMPUTE;
                device.cmd_bind_pipeline(self.command, compute, pipeline);
                device.cmd_bind_descriptor_sets(
                    self.command,
                    compute,
                    pipeline_layout,
                    0,
                    &[set],
                    &[],
                );
                device.cmd_push_constants(
                    self.command,
                    pipeline_layout,
                    vk::ShaderStageFlags::COMPUTE,
                    0,
                    &push,
                );
                let [x, y, z] = size.groups;
                device.cmd_dispatch(self.command, x, y, z);
            }
        }
        if exporting {
            let after = barrier(
                vk::AccessFlags::SHADER_WRITE,
                vk::AccessFlags::TRANSFER_READ,
            );
            // SAFETY: Shader writes become visible to the image copy; owned output and
            // image resources remain retained through the same fence.
            unsafe {
                device.cmd_pipeline_barrier(
                    self.command,
                    vk::PipelineStageFlags::COMPUTE_SHADER,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &after,
                    &[],
                );
            }
            #[cfg(target_os = "linux")]
            if let Some(image) = &self.export_image {
                image.record_copy(self.command, output.render.buffer);
            }
        } else {
            output.record_readback(
                self.command,
                scene.dimensions(),
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::AccessFlags::SHADER_WRITE,
            )?;
        }
        // SAFETY: The exclusively owned command buffer has finished recording.
        unsafe { device.end_command_buffer(self.command) }
            .map_err(|error| driver_error("vkEndCommandBuffer", error))?;
        // SAFETY: Previous submission has completed; no pending/reset race exists.
        unsafe { device.reset_fences(&[self.fence]) }
            .map_err(|error| driver_error("vkResetFences", error))?;
        let commands = [self.command];
        let submission = [vk::SubmitInfo::builder().command_buffers(&commands).build()];
        self.pending = true;
        #[cfg(target_os = "linux")]
        {
            self.submission_attempted = true;
        }
        let queue = self
            .driver
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // SAFETY: The shared queue mutex provides external synchronization; self retains
        // every referenced object through fence completion or quarantine.
        let submitted = unsafe { device.queue_submit(*queue, &submission, self.fence) };
        drop(queue);
        if let Err(error) = submitted {
            self.fail_submission(error, exporting);
            return Err(driver_error("vkQueueSubmit", error));
        }
        // SAFETY: Owned submitted fence, serialized wait with no concurrent reset.
        let waited =
            unsafe { device.wait_for_fences(&[self.fence], true, VULKAN_FENCE_TIMEOUT_NS) };
        if let Err(error) = waited {
            self.fail_submission(error, exporting);
            return Err(driver_error("vkWaitForFences", error));
        }
        self.pending = false;
        self.uploaded = Arc::downgrade(scene.packed_geometry());
        #[cfg(target_os = "linux")]
        {
            self.export_image = None;
            if let Some(index) = icc_index {
                self.icc[index]
                    .as_mut()
                    .expect("completed ICC cache")
                    .uploaded = true;
            }
        }
        Ok(())
    }

    // A miss builds its pipeline before publication, so failures keep earlier entries.
    // Earlier submissions completed before dispatch, so a replaced entry is idle.
    #[cfg(target_os = "linux")]
    fn prepare_icc_cache(
        &mut self,
        output: &super::dma_buf::VulkanDmaBufIccOutput,
        order: VectorOutputOrder,
    ) -> Result<usize, VulkanError> {
        let id = output.info().id;
        let existing = self.icc.iter().position(|cache| {
            cache
                .as_ref()
                .is_some_and(|cache| cache.output.info().id == id)
        });
        if let Some(index) = existing {
            return Ok(index);
        }
        let mut candidate = ExportIccCache::new(Arc::clone(&self.driver), output.clone())?;
        candidate.pipeline(order)?;
        let index = self
            .icc
            .iter()
            .position(Option::is_none)
            .unwrap_or(self.next_icc_replace);
        self.icc[index] = Some(candidate);
        self.next_icc_replace = (index + 1) % MAX_VECTOR_ICC_CACHES;
        Ok(index)
    }

    fn fail_submission(&mut self, error: vk::Result, exporting: bool) {
        if exporting {
            // No unbounded idle wait follows the finite export fence budget; device loss ends
            // local execution, other uncertainty keeps references and disables the device.
            if error == vk::Result::ERROR_DEVICE_LOST {
                self.pending = false;
            }
            self.driver.unavailable.store(true, Ordering::Release);
        } else {
            self.drain_after_failure();
        }
    }

    fn drain_after_failure(&mut self) {
        let queue = self
            .driver
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // SAFETY: The queue mutex synchronizes the drain; nothing is released before it.
        let drained = unsafe { self.driver.device.device_wait_idle() };
        drop(queue);
        if matches!(drained, Ok(()) | Err(vk::Result::ERROR_DEVICE_LOST)) {
            self.pending = false;
        }
        self.driver.unavailable.store(true, Ordering::Release);
    }
}

impl Drop for VectorComputePainter {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        let exporting = self.export_image.is_some();
        #[cfg(not(target_os = "linux"))]
        let exporting = false;
        if self.pending && !exporting {
            self.drain_after_failure();
        }
        if self.pending {
            // Unconfirmed work keeps every raw handle, storage and the device alive.
            if let Some(recorders) = &self.recorders {
                recorders.quarantine();
            }
            drop(self.recorders.take());
            std::mem::forget(self.output.take());
            std::mem::forget(self.jobs.take());
            #[cfg(target_os = "linux")]
            {
                std::mem::forget(self.export_image.take());
                std::mem::forget(std::mem::take(&mut self.icc));
            }
            std::mem::forget(Arc::clone(&self.driver));
            return;
        }
        // Join recorders before destroying the pipeline and descriptor dependencies.
        drop(self.recorders.take());
        let device = &self.driver.device;
        // SAFETY: Construction failures never submitted work; completed or drained frames
        // leave no pending use. Destroying null handles has no effect.
        unsafe {
            device.destroy_fence(self.fence, None);
            device.destroy_command_pool(self.pool, None);
            for pipeline in self.pipelines {
                device.destroy_pipeline(pipeline, None);
            }
            self.layout.destroy(device);
        }
    }
}

// Separate three-binding layout keeps the default two-binding readback/export layout.
// Mutable parent access and its fence serialize cache replacement and descriptors.
#[cfg(target_os = "linux")]
struct ExportIccCache {
    driver: Arc<DeviceOwner>,
    output: super::dma_buf::VulkanDmaBufIccOutput,
    profile: UploadStorage,
    layout: VectorLayout,
    pipelines: [vk::Pipeline; 2],
    uploaded: bool,
}

#[cfg(target_os = "linux")]
impl ExportIccCache {
    fn new(
        driver: Arc<DeviceOwner>,
        output: super::dma_buf::VulkanDmaBufIccOutput,
    ) -> Result<Self, VulkanError> {
        let limits = device_limits(&driver);
        let bytes = output.info().storage_bytes as u64;
        if !supports_vector_limits(&limits, ICC_BINDING + 1)
            || bytes > u64::from(limits.max_storage_buffer_range)
        {
            return Err(VulkanError::ComputeUnavailable(
                "ICC final-pass storage limits",
            ));
        }
        let profile = UploadStorage::new_with_padding_limit(
            Arc::clone(&driver),
            bytes,
            super::dma_buf::MAX_VULKAN_DMA_BUF_ICC_PADDING_BYTES,
        )?;
        profile.write_words(&output.packed().words)?;
        let layout = VectorLayout::new(&driver.device, ICC_BINDING + 1)?;
        let cache = Self {
            driver,
            output,
            profile,
            layout,
            pipelines: [vk::Pipeline::null(); 2],
            uploaded: false,
        };
        // SAFETY: Fresh idle set; the immutable buffer is retained through completion.
        unsafe {
            cache.layout.bind(
                &cache.driver.device,
                ICC_BINDING,
                cache.profile.device.buffer,
                bytes,
            )
        };
        Ok(cache)
    }

    fn pipeline(&mut self, order: VectorOutputOrder) -> Result<vk::Pipeline, VulkanError> {
        let pipeline = &mut self.pipelines[order as usize];
        if *pipeline == vk::Pipeline::null() {
            *pipeline = create_vector_pipeline(
                &self.driver.device,
                &self.driver.vector_shaders,
                self.layout.pipeline_layout,
                VectorShaderVariant::NativeIcc,
                order,
                self.driver.supports_dispatch_base,
            )?;
        }
        Ok(*pipeline)
    }
}

#[cfg(target_os = "linux")]
impl Drop for ExportIccCache {
    fn drop(&mut self) {
        let device = &self.driver.device;
        // SAFETY: The parent drops this cache only after qualified completion; uncertain
        // export retains the entire cache instead. Null handles are ignored.
        unsafe {
            for pipeline in self.pipelines {
                device.destroy_pipeline(pipeline, None);
            }
            self.layout.destroy(device);
        }
    }
}

// WGSL data compiled by Rust Naga. Strides/prefix match vector_render packing.
const VECTOR_SHADER: &str = r#"
const RULE_NONZERO: u32 = 0u;
const CHANNEL_MAX: f32 = 255.0;
const CHANNEL_MASK: u32 = 255u;
const GREEN_SHIFT: u32 = 8u;
const BLUE_SHIFT: u32 = 16u;
const ALPHA_SHIFT: u32 = 24u;
const GREEN_ALPHA_MASK: u32 = 0xff00ff00u;
const ENCODED_BREAKPOINT: f32 = 0.04045;
const LINEAR_BREAKPOINT: f32 = 0.0031308;
const LINEAR_SLOPE: f32 = 12.92;
const GAMMA_OFFSET: f32 = 0.055;
const GAMMA_SCALE: f32 = 1.055;
const GAMMA: f32 = 2.4;
const NATIVE_SOURCE_P3_BIT: u32 = 65536u;
const NATIVE_OUTPUT_P3_BIT: u32 = 131072u;
const NATIVE_COUNT_MASK: u32 = 65535u;
struct Words { data: array<u32>, }
struct Parameters { width: u32, height: u32, count: u32, background: u32, samples: u32, }
@group(0) @binding(0) var<storage, read_write> output_words: Words;
@group(0) @binding(1) var<storage, read> geometry_words: Words;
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
fn inside(base: u32, point: vec2<f32>) -> bool {
    let clip = geometry_words.data[base + CLIP_POLICY_WORD];
    if (clip & CLIP_EMPTY) != 0u { return false; }
    let low = vec2<f32>(bitcast<f32>(geometry_words.data[base]), bitcast<f32>(geometry_words.data[base + 1u]));
    let high = vec2<f32>(bitcast<f32>(geometry_words.data[base + 2u]), bitcast<f32>(geometry_words.data[base + 3u]));
    if any(point < low) || any(point > high) { return false; }
    if ((clip & CLIP_MAXIMUM_X_EXCLUSIVE) != 0u && point.x == high.x)
        || ((clip & CLIP_MAXIMUM_Y_EXCLUSIVE) != 0u && point.y == high.y) { return false; }
    if (clip & CLIP_AFFINE) != 0u {
        let affine = base + AFFINE_CLIP_START;
        let x = bitcast<f32>(geometry_words.data[affine]) * point.x
            + bitcast<f32>(geometry_words.data[affine + 1u]) * point.y
            + bitcast<f32>(geometry_words.data[affine + 4u]);
        let y = bitcast<f32>(geometry_words.data[affine + 2u]) * point.x
            + bitcast<f32>(geometry_words.data[affine + 3u]) * point.y
            + bitcast<f32>(geometry_words.data[affine + 5u]);
        let rectangle = affine + AFFINE_CLIP_MATRIX_WORDS;
        let minimum = vec2<f32>(bitcast<f32>(geometry_words.data[rectangle]),
            bitcast<f32>(geometry_words.data[rectangle + 1u]));
        let maximum = vec2<f32>(bitcast<f32>(geometry_words.data[rectangle + 2u]),
            bitcast<f32>(geometry_words.data[rectangle + 3u]));
        let local = vec2<f32>(x, y);
        if any(local < minimum) || any(local >= maximum) { return false; }
    }
    let first = geometry_words.data[base + FIRST_EDGE_WORD];
    let count = geometry_words.data[base + EDGE_COUNT_WORD];
    var winding = 0;
    var parity = false;
    var boundary = false;
    for (var index = 0u; index < count; index = index + 1u) {
        let edge = EDGE_PREFIX + (first + index) * EDGE_STRIDE;
        let a = vec2<f32>(bitcast<f32>(geometry_words.data[edge]), bitcast<f32>(geometry_words.data[edge + 1u]));
        let b = vec2<f32>(bitcast<f32>(geometry_words.data[edge + 2u]), bitcast<f32>(geometry_words.data[edge + 3u]));
        let relative = point - a;
        let direction = b - a;
        let determinant = direction.x * relative.y - direction.y * relative.x;
        boundary = boundary || (determinant == 0.0 && all(point >= min(a, b)) && all(point <= max(a, b)));
        let upward = a.y <= point.y && b.y > point.y;
        let downward = a.y > point.y && b.y <= point.y;
        if (upward && determinant > 0.0) || (downward && determinant < 0.0) {
            if upward { winding = winding + 1; } else { winding = winding - 1; }
            parity = !parity;
        }
    }
    if boundary { return true; }
    if (geometry_words.data[base + RULE_WORD] & RULE_MASK) == RULE_NONZERO { return winding != 0; }
    return parity;
}

fn gradient_stop(start: u32, index: u32) -> vec4<f32> {
    let stop = start + index * GRADIENT_STOP_WORDS;
    return vec4<f32>(bitcast<f32>(geometry_words.data[stop + GRADIENT_RED_WORD]),
        bitcast<f32>(geometry_words.data[stop + GRADIENT_GREEN_WORD]), bitcast<f32>(geometry_words.data[stop + GRADIENT_BLUE_WORD]),
        bitcast<f32>(geometry_words.data[stop + GRADIENT_ALPHA_WORD]));
}

fn circle_parameter(point: vec2<f32>, circles: vec4<f32>) -> vec2<f32> {
    let a = dot(circles.xy, circles.xy) - circles.w * circles.w;
    let b = dot(point, circles.xy) + circles.z * circles.w;
    let c = dot(point, point) - circles.z * circles.z;
    if a == 0.0 {
        if b == 0.0 { return vec2<f32>(0.0); }
        let t = c / (2.0 * b);
        if abs(t) <= MAXIMUM_FINITE_GRADIENT_PARAMETER && circles.z + t * circles.w >= 0.0 {
            return vec2<f32>(t, 1.0);
        }
        return vec2<f32>(0.0);
    }
    let discriminant = b * b - a * c;
    if discriminant < 0.0 { return vec2<f32>(0.0); }
    let root = sqrt(discriminant);
    let q = b + select(-root, root, b >= 0.0);
    var candidates = vec2<f32>(b / a);
    if q != 0.0 { candidates = vec2<f32>(q / a, c / q); }
    var result = vec2<f32>(0.0);
    for (var index = 0u; index < 2u; index = index + 1u) {
        let t = candidates[index];
        if abs(t) <= MAXIMUM_FINITE_GRADIENT_PARAMETER && circles.z + t * circles.w >= 0.0 {
            if result.y == 0.0 || t > result.x { result = vec2<f32>(t, 1.0); }
        }
    }
    return result;
}

fn gradient_sample(base: u32, point: vec2<f32>) -> vec4<f32> {
    let first = geometry_words.data[base + PAINT_FIRST_WORD];
    let count = geometry_words.data[base + PAINT_COUNT_WORD];
    let origin = vec2<f32>(bitcast<f32>(geometry_words.data[first + GRADIENT_ORIGIN_X_WORD]), bitcast<f32>(geometry_words.data[first + GRADIENT_ORIGIN_Y_WORD]));
    let axis = vec2<f32>(bitcast<f32>(geometry_words.data[first + GRADIENT_AXIS_X_WORD]), bitcast<f32>(geometry_words.data[first + GRADIENT_AXIS_Y_WORD]));
    let delta = point - origin;
    var parameter = dot(delta, axis);
    var header_words = GRADIENT_HEADER_WORDS;
    if (geometry_words.data[base + RULE_WORD] & RADIAL_GRADIENT_FLAG) != 0u {
        let second_axis = vec2<f32>(bitcast<f32>(geometry_words.data[first + RADIAL_AXIS_X_WORD]),
            bitcast<f32>(geometry_words.data[first + RADIAL_AXIS_Y_WORD]));
        let projected = vec2<f32>(parameter, dot(delta, second_axis));
        if (geometry_words.data[base + RULE_WORD] & TWO_CIRCLE_FLAG) != 0u {
            let circles = vec4<f32>(bitcast<f32>(geometry_words.data[first + CIRCLE_DELTA_X_WORD]),
                bitcast<f32>(geometry_words.data[first + CIRCLE_DELTA_Y_WORD]),
                bitcast<f32>(geometry_words.data[first + CIRCLE_RADIUS_WORD]),
                bitcast<f32>(geometry_words.data[first + CIRCLE_RADIUS_DELTA_WORD]));
            let selected = circle_parameter(projected, circles);
            if selected.y == 0.0 { return vec4<f32>(0.0); }
            parameter = selected.x;
        } else { parameter = length(projected); }
        header_words = RADIAL_HEADER_WORDS;
        if (geometry_words.data[base + RULE_WORD] & TWO_CIRCLE_FLAG) != 0u { header_words = TWO_CIRCLE_HEADER_WORDS; }
    }
    let spread = geometry_words.data[first + GRADIENT_SPREAD_WORD];
    if spread == GRADIENT_REPEAT { parameter = parameter - floor(parameter); }
    else if spread == GRADIENT_REFLECT {
        let period = parameter - floor(parameter * 0.5) * 2.0;
        parameter = select(period, 2.0 - period, period > 1.0);
    } else { parameter = clamp(parameter, 0.0, 1.0); }
    let start = first + header_words;
    var lower = 0u;
    var result = gradient_stop(start, count - 1u);
    for (var upper = 1u; upper < count; upper = upper + 1u) {
        let upper_offset = bitcast<f32>(geometry_words.data[start + upper * GRADIENT_STOP_WORDS + GRADIENT_OFFSET_WORD]);
        if parameter < upper_offset {
            let lower_offset = bitcast<f32>(geometry_words.data[start + lower * GRADIENT_STOP_WORDS + GRADIENT_OFFSET_WORD]);
            let weight = clamp((parameter - lower_offset) / (upper_offset - lower_offset), 0.0, 1.0);
            let a = gradient_stop(start, lower);
            let b = gradient_stop(start, upper);
            result = a + (b - a) * weight;
            break;
        }
        lower = upper;
    }
    // Drop tiny interpolated coverage before division; no driver float-control
    // capability or exact CPU/GPU denormal agreement is assumed.
    if result.w < MINIMUM_NORMAL_ALPHA * f32(parameters.samples) { return vec4<f32>(0.0); }
    if (geometry_words.data[base + RULE_WORD] & ENCODED_GRADIENT_FLAG) != 0u {
        let encoded = clamp(result.xyz, vec3<f32>(0.0), vec3<f32>(1.0));
        var linear = vec3<f32>(decode(encoded.x), decode(encoded.y), decode(encoded.z));
        if geometry_words.data[base + GRADIENT_OUTPUT_P3_WORD] != 0u { linear = srgb_to_p3(linear); }
        result = vec4<f32>(linear * result.w, result.w);
    }
    return result;
}

fn image_address(index: i32, size: i32, extension: u32) -> i32 {
    if extension == IMAGE_PAD { return clamp(index, 0, size - 1); }
    if extension == IMAGE_TRANSPARENT {
        if index < 0 || index >= size { return -1; }
        return index;
    }
    if extension == IMAGE_REPEAT { return ((index % size) + size) % size; }
    let period = 2 * size;
    let reflected = ((index % period) + period) % period;
    if reflected < size { return reflected; }
    return period - 1 - reflected;
}
fn image_texel(first: u32, position: vec2<i32>, width: u32, height: u32, extension: u32) -> vec4<f32> {
    let x = image_address(position.x, i32(width), extension);
    let y = image_address(position.y, i32(height), extension);
    if x < 0 || y < 0 { return vec4<f32>(0.0); }
    let offset = first + IMAGE_HEADER_WORDS + (u32(y) * width + u32(x)) * IMAGE_TEXEL_WORDS;
    return vec4<f32>(bitcast<f32>(geometry_words.data[offset]),
        bitcast<f32>(geometry_words.data[offset + 1u]),
        bitcast<f32>(geometry_words.data[offset + 2u]),
        bitcast<f32>(geometry_words.data[offset + 3u]));
}
fn image_sample(base: u32, point: vec2<f32>) -> vec4<f32> {
    let first = geometry_words.data[base + PAINT_FIRST_WORD];
    let x = point.x * bitcast<f32>(geometry_words.data[first + IMAGE_XX_WORD])
        + point.y * bitcast<f32>(geometry_words.data[first + IMAGE_XY_WORD])
        + bitcast<f32>(geometry_words.data[first + IMAGE_DX_WORD]);
    let y = point.x * bitcast<f32>(geometry_words.data[first + IMAGE_YX_WORD])
        + point.y * bitcast<f32>(geometry_words.data[first + IMAGE_YY_WORD])
        + bitcast<f32>(geometry_words.data[first + IMAGE_DY_WORD]);
    let width = geometry_words.data[first + IMAGE_WIDTH_WORD];
    let height = geometry_words.data[first + IMAGE_HEIGHT_WORD];
    let extension = geometry_words.data[first + IMAGE_EXTEND_WORD];
    var color = vec4<f32>(0.0);
    if geometry_words.data[first + IMAGE_FILTER_WORD] == 0u {
        color = image_texel(first, vec2<i32>(floor(vec2<f32>(x, y))), width, height, extension);
    } else {
        let position = vec2<f32>(x, y) - vec2<f32>(0.5);
        let lower = vec2<i32>(floor(position));
        let weight = position - floor(position);
        let a = image_texel(first, lower, width, height, extension);
        let b = image_texel(first, lower + vec2<i32>(1, 0), width, height, extension);
        let c = image_texel(first, lower + vec2<i32>(0, 1), width, height, extension);
        let d = image_texel(first, lower + vec2<i32>(1, 1), width, height, extension);
        let top = a * (1.0 - weight.x) + b * weight.x;
        let bottom = c * (1.0 - weight.x) + d * weight.x;
        color = top * (1.0 - weight.y) + bottom * weight.y;
    }
    if color.w < MINIMUM_NORMAL_ALPHA * f32(parameters.samples) { return vec4<f32>(0.0); }
    if geometry_words.data[first + IMAGE_INTERPOLATION_WORD] != 0u {
        let encoded = clamp(color.xyz / color.w, vec3<f32>(0.0), vec3<f32>(1.0));
        let linear = vec3<f32>(decode(encoded.x), decode(encoded.y), decode(encoded.z));
        let source_p3 = geometry_words.data[first + IMAGE_SOURCE_P3_WORD] != 0u;
        let output_p3 = geometry_words.data[base + GRADIENT_OUTPUT_P3_WORD] != 0u;
        return vec4<f32>(convert_profile(linear, source_p3, output_p3) * color.w, color.w);
    }
    return color;
}
fn sampled_paint(base: u32, point: vec2<f32>) -> vec4<f32> {
    if (geometry_words.data[base + RULE_WORD] & IMAGE_FLAG) != 0u { return image_sample(base, point); }
    return gradient_sample(base, point);
}

fn subpixel_coverage(base: u32, position: vec3<u32>, order: u32) -> vec3<f32> {
    let vertical = order == SUBPIXEL_VRGB || order == SUBPIXEL_VBGR;
    var areas: array<f32, SUBPIXEL_QUERIES>;
    for (var index = 0u; index < SUBPIXEL_QUERIES; index = index + 1u) {
        let along = (f32(index) - f32(SUBPIXEL_FILTER_SIDE) + 0.5) / f32(SUBPIXEL_STRIPES);
        var covered = 0.0;
        for (var cross = 0u; cross < SUBPIXEL_CROSS_COUNT; cross = cross + 1u) {
            var across = SUBPIXEL_CROSS_FIRST;
            if cross == 1u { across = SUBPIXEL_CROSS_SECOND; }
            var offset = vec2<f32>(along, across);
            if vertical { offset = vec2<f32>(across, along); }
            if inside(base, vec2<f32>(f32(position.x), f32(position.y)) + offset) { covered = covered + 1.0 / f32(SUBPIXEL_CROSS_COUNT); }
        }
        areas[index] = covered;
    }
    var filtered = vec3<f32>(0.0);
    for (var stripe = 0u; stripe < SUBPIXEL_STRIPES; stripe = stripe + 1u) {
        let value = SUBPIXEL_TAP_0 * areas[stripe] + SUBPIXEL_TAP_1 * areas[stripe + 1u]
            + SUBPIXEL_TAP_2 * areas[stripe + 2u] + SUBPIXEL_TAP_3 * areas[stripe + 3u]
            + SUBPIXEL_TAP_4 * areas[stripe + 4u];
        filtered[stripe] = min(value, 1.0);
    }
    if order == SUBPIXEL_BGR || order == SUBPIXEL_VBGR { return filtered.zyx; }
    return filtered;
}
fn scene_footer(count: u32) -> u32 {
    var footer = EDGE_PREFIX;
    if count != 0u {
        let last = (count - 1u) * JOB_STRIDE;
        footer = footer + (geometry_words.data[last + FIRST_EDGE_WORD] + geometry_words.data[last + EDGE_COUNT_WORD]) * EDGE_STRIDE;
    }
    return footer;
}
fn uses_linear_samples() -> bool {
    let footer = scene_footer(parameters.count & NATIVE_COUNT_MASK);
    return (geometry_words.data[footer + BIN_MODE_WORD] & LINEAR_SAMPLES) != 0u;
}
struct LinearResolved { color: vec3<f32>, alpha: f32, painted: bool, }
fn resolve_linear_pixel(position: vec3<u32>) -> LinearResolved {
    let count = parameters.count & NATIVE_COUNT_MASK;
    let footer = scene_footer(count);
    let tiled = (geometry_words.data[footer + BIN_MODE_WORD] & BIN_ENABLED) != 0u;
    var candidate_count = count;
    var candidate_first = 0u;
    if tiled {
        let tile = (position.y / TILE_SIDE) * geometry_words.data[footer + BIN_COLUMNS_WORD] + position.x / TILE_SIDE;
        let record = footer + BIN_HEADER_WORDS + tile * BIN_TILE_WORDS;
        candidate_first = geometry_words.data[record + BIN_START_WORD];
        candidate_count = geometry_words.data[record + BIN_COUNT_WORD];
    }
    let pixel = parameters.background;
    let background = vec3<f32>(decode(f32(pixel & CHANNEL_MASK) / CHANNEL_MAX),
        decode(f32((pixel >> GREEN_SHIFT) & CHANNEL_MASK) / CHANNEL_MAX),
        decode(f32((pixel >> BLUE_SHIFT) & CHANNEL_MASK) / CHANNEL_MAX));
    let background_alpha = f32((pixel >> ALPHA_SHIFT) & CHANNEL_MASK) / CHANNEL_MAX;
    var samples: array<vec4<f32>, LINEAR_SAMPLE_CAP>;
    for (var sample = 0u; sample < parameters.samples; sample = sample + 1u) {
        samples[sample] = vec4<f32>(background * background_alpha, background_alpha);
    }
    var painted = false;
    for (var candidate = 0u; candidate < candidate_count; candidate = candidate + 1u) {
        var index = candidate;
        if tiled { index = geometry_words.data[candidate_first + candidate]; }
        let base = index * JOB_STRIDE;
        let opacity = bitcast<f32>(geometry_words.data[base + 10u]);
        if opacity == 0.0 { continue; }
        let gradient = (geometry_words.data[base + RULE_WORD] & (GRADIENT_FLAG | IMAGE_FLAG)) != 0u;
        var source = vec3<f32>(0.0);
        if !gradient {
            source = vec3<f32>(bitcast<f32>(geometry_words.data[base + PAINT_FIRST_WORD]),
                bitcast<f32>(geometry_words.data[base + PAINT_COUNT_WORD]), bitcast<f32>(geometry_words.data[base + 9u]));
        }
        let rule = geometry_words.data[base + RULE_WORD];
        let order = (rule & SUBPIXEL_MASK) >> SUBPIXEL_SHIFT;
        if order != 0u && !gradient {
            let coverage = subpixel_coverage(base, position, order) * opacity;
            if all(coverage == vec3<f32>(0.0)) { continue; }
            for (var sample = 0u; sample < parameters.samples; sample = sample + 1u) {
                let previous = samples[sample];
                samples[sample] = vec4<f32>(source * coverage + previous.xyz * (vec3<f32>(1.0) - coverage),
                    coverage.y + previous.w * (1.0 - coverage.y));
            }
            painted = true;
            continue;
        }
        let center_only = (rule & CENTER_COVERAGE_FLAG) != 0u;
        for (var sample = 0u; sample < parameters.samples; sample = sample + 1u) {
            var offset = vec2<f32>(0.5, 0.5);
            if parameters.samples != 1u && !center_only { offset = vec2<f32>(0.25 + f32(sample & 1u) * 0.5, 0.25 + f32(sample >> 1u) * 0.5); }
            let point = vec2<f32>(f32(position.x), f32(position.y)) + offset;
            if !inside(base, point) { continue; }
            var paint = vec4<f32>(source * opacity, opacity);
            if gradient { paint = sampled_paint(base, point); }
            if paint.w == 0.0 { continue; }
            samples[sample] = paint + samples[sample] * (1.0 - paint.w);
            painted = true;
        }
    }
    if !painted { return LinearResolved(background, background_alpha, false); }
    var sum = vec4<f32>(0.0);
    for (var sample = 0u; sample < parameters.samples; sample = sample + 1u) { sum = sum + samples[sample]; }
    // Summed alpha is positive after at least one admitted positive paint sample.
    // Unpremultiplication by that sum avoids an extra intermediate division.
    return LinearResolved(sum.xyz / sum.w, sum.w / f32(parameters.samples), true);
}
fn render_vector_pixel(position: vec3<u32>, bgra_output: bool, native_profiles: bool) -> u32 {
    if position.x >= parameters.width || position.y >= parameters.height { return 0u; }
    var pixel = parameters.background;
    var count = parameters.count;
    let source_p3 = (parameters.count & NATIVE_SOURCE_P3_BIT) != 0u;
    let output_p3 = (parameters.count & NATIVE_OUTPUT_P3_BIT) != 0u;
    if uses_linear_samples() {
        let resolved = resolve_linear_pixel(position);
        var linear = resolved.color;
        if native_profiles { linear = convert_profile(linear, source_p3, output_p3); }
        if resolved.painted || (native_profiles && source_p3 != output_p3) {
            let alpha = u32(floor(clamp(resolved.alpha, 0.0, 1.0) * CHANNEL_MAX + 0.5));
            pixel = encode(linear.x) | (encode(linear.y) << GREEN_SHIFT)
                | (encode(linear.z) << BLUE_SHIFT) | (alpha << ALPHA_SHIFT);
        }
        if bgra_output {
            pixel = (pixel & GREEN_ALPHA_MASK) | ((pixel & CHANNEL_MASK) << BLUE_SHIFT)
                | ((pixel >> BLUE_SHIFT) & CHANNEL_MASK);
        }
        return pixel;
    }
    if native_profiles {
        count = parameters.count & NATIVE_COUNT_MASK;
        if source_p3 != output_p3 {
            let background_linear = vec3<f32>(decode(f32(pixel & CHANNEL_MASK) / CHANNEL_MAX),
                decode(f32((pixel >> GREEN_SHIFT) & CHANNEL_MASK) / CHANNEL_MAX),
                decode(f32((pixel >> BLUE_SHIFT) & CHANNEL_MASK) / CHANNEL_MAX));
            let converted = convert_profile(background_linear, source_p3, output_p3);
            pixel = encode(converted.x) | (encode(converted.y) << GREEN_SHIFT)
                | (encode(converted.z) << BLUE_SHIFT) | (pixel & (CHANNEL_MASK << ALPHA_SHIFT));
        }
    }
    var footer = EDGE_PREFIX;
    if count != 0u {
        let last = (count - 1u) * JOB_STRIDE;
        footer = footer + (geometry_words.data[last + FIRST_EDGE_WORD] + geometry_words.data[last + EDGE_COUNT_WORD]) * EDGE_STRIDE;
    }
    var candidate_count = count;
    var candidate_first = 0u;
    let tiled = (geometry_words.data[footer + BIN_MODE_WORD] & BIN_ENABLED) != 0u;
    if tiled {
        let columns = geometry_words.data[footer + BIN_COLUMNS_WORD];
        let tile = (position.y / TILE_SIDE) * columns + position.x / TILE_SIDE;
        let record = footer + BIN_HEADER_WORDS + tile * BIN_TILE_WORDS;
        candidate_first = geometry_words.data[record + BIN_START_WORD];
        candidate_count = geometry_words.data[record + BIN_COUNT_WORD];
    }
    for (var candidate = 0u; candidate < candidate_count; candidate = candidate + 1u) {
        var index = candidate;
        if tiled { index = geometry_words.data[candidate_first + candidate]; }
        let base = index * JOB_STRIDE;
        let opacity = bitcast<f32>(geometry_words.data[base + 10u]);
        if opacity == 0.0 { continue; }
        let gradient = (geometry_words.data[base + RULE_WORD] & (GRADIENT_FLAG | IMAGE_FLAG)) != 0u;
        let rule = geometry_words.data[base + RULE_WORD];
        let order = (rule & SUBPIXEL_MASK) >> SUBPIXEL_SHIFT;
        if order != 0u && !gradient {
            // Component-alpha source-over with alpha following green, as for LCD glyph masks.
            let coverage = subpixel_coverage(base, position, order) * opacity;
            let destination_alpha = f32((pixel >> ALPHA_SHIFT) & CHANNEL_MASK) / CHANNEL_MAX;
            let combined_alpha = coverage.y + destination_alpha * (1.0 - coverage.y);
            if all(coverage == vec3<f32>(0.0)) || combined_alpha == 0.0 { continue; }
            var solid = vec3<f32>(bitcast<f32>(geometry_words.data[base + PAINT_FIRST_WORD]),
                bitcast<f32>(geometry_words.data[base + PAINT_COUNT_WORD]), bitcast<f32>(geometry_words.data[base + 9u]));
            if native_profiles { solid = convert_profile(solid, source_p3, output_p3); }
            let below = vec3<f32>(decode(f32(pixel & CHANNEL_MASK) / CHANNEL_MAX),
                decode(f32((pixel >> GREEN_SHIFT) & CHANNEL_MASK) / CHANNEL_MAX),
                decode(f32((pixel >> BLUE_SHIFT) & CHANNEL_MASK) / CHANNEL_MAX));
            let mixed = (solid * coverage + below * destination_alpha * (vec3<f32>(1.0) - coverage)) / combined_alpha;
            let mixed_alpha = u32(floor(clamp(combined_alpha, 0.0, 1.0) * CHANNEL_MAX + 0.5));
            pixel = encode(mixed.x) | (encode(mixed.y) << GREEN_SHIFT) | (encode(mixed.z) << BLUE_SHIFT) | (mixed_alpha << ALPHA_SHIFT);
            continue;
        }
        var job_samples = parameters.samples;
        if (rule & CENTER_COVERAGE_FLAG) != 0u { job_samples = 1u; }
        var sum = vec4<f32>(0.0);
        var covered = 0u;
        for (var sample = 0u; sample < job_samples; sample = sample + 1u) {
            var offset = vec2<f32>(0.5, 0.5);
            if job_samples != 1u { offset = vec2<f32>(0.25 + f32(sample & 1u) * 0.5, 0.25 + f32(sample >> 1u) * 0.5); }
            let point = vec2<f32>(f32(position.x), f32(position.y)) + offset;
            if inside(base, point) {
                covered = covered + 1u;
                if gradient { sum = sum + sampled_paint(base, point); }
            }
        }
        if covered == 0u { continue; }
        var source_alpha = opacity * (f32(covered) / f32(job_samples));
        if gradient {
            if sum.w == 0.0 { continue; }
            source_alpha = sum.w / f32(job_samples);
        }
        let destination_alpha = f32((pixel >> ALPHA_SHIFT) & CHANNEL_MASK) / CHANNEL_MAX;
        let target_weight = destination_alpha * (1.0 - source_alpha);
        let combined_alpha = source_alpha + target_weight;
        let source_weight = source_alpha / combined_alpha;
        let destination_weight = target_weight / combined_alpha;
        var source = vec3<f32>(0.0);
        if gradient { source = sum.xyz / sum.w; }
        else { source = vec3<f32>(bitcast<f32>(geometry_words.data[base + PAINT_FIRST_WORD]),
            bitcast<f32>(geometry_words.data[base + PAINT_COUNT_WORD]), bitcast<f32>(geometry_words.data[base + 9u])); }
        // Preserve un-clipped signed primary values through source-over. Only
        // encode clips, after this layer's linear source/destination composition.
        if native_profiles { source = convert_profile(source, source_p3, output_p3); }
        let destination = vec3<f32>(decode(f32(pixel & CHANNEL_MASK) / CHANNEL_MAX),
            decode(f32((pixel >> GREEN_SHIFT) & CHANNEL_MASK) / CHANNEL_MAX),
            decode(f32((pixel >> BLUE_SHIFT) & CHANNEL_MASK) / CHANNEL_MAX));
        let result = source * source_weight + destination * destination_weight;
        let alpha = u32(floor(clamp(combined_alpha, 0.0, 1.0) * CHANNEL_MAX + 0.5));
        pixel = encode(result.x) | (encode(result.y) << GREEN_SHIFT) | (encode(result.z) << BLUE_SHIFT) | (alpha << ALPHA_SHIFT);
    }
    // Every layer uses canonical RGBA, including hidden RGB and quantization.
    // Swap red/blue only once after all compositing; alpha and green stay exact.
    if bgra_output {
        pixel = (pixel & GREEN_ALPHA_MASK) | ((pixel & CHANNEL_MASK) << BLUE_SHIFT)
            | ((pixel >> BLUE_SHIFT) & CHANNEL_MASK);
    }
    return pixel;
}
fn store_surface_pixel(position: vec3<u32>, original: u32) {
    if position.x >= parameters.width || position.y >= parameters.height { return; }
    var pixel = original;
    if (parameters.count & NATIVE_PREMULTIPLIED_BIT) != 0u {
        let alpha = (pixel >> ALPHA_SHIFT) & CHANNEL_MASK;
        let red = ((pixel & CHANNEL_MASK) * alpha + CHANNEL_MASK / 2u) / CHANNEL_MASK;
        let green = (((pixel >> GREEN_SHIFT) & CHANNEL_MASK) * alpha + CHANNEL_MASK / 2u) / CHANNEL_MASK;
        let blue = (((pixel >> BLUE_SHIFT) & CHANNEL_MASK) * alpha + CHANNEL_MASK / 2u) / CHANNEL_MASK;
        pixel = red | (green << GREEN_SHIFT) | (blue << BLUE_SHIFT) | (alpha << ALPHA_SHIFT);
    }
    let transform = (parameters.count >> NATIVE_TRANSFORM_SHIFT) & NATIVE_TRANSFORM_MASK;
    var destination = position.xy;
    var row_width = parameters.width;
    if transform == NATIVE_ROTATE_90 || transform == NATIVE_ROTATE_270
        || transform == NATIVE_MIRROR_ROTATE_90 || transform == NATIVE_MIRROR_ROTATE_270 { row_width = parameters.height; }
    if transform == NATIVE_ROTATE_90 { destination = vec2<u32>(position.y, parameters.width - 1u - position.x); }
    else if transform == NATIVE_ROTATE_180 { destination = vec2<u32>(parameters.width - 1u - position.x, parameters.height - 1u - position.y); }
    else if transform == NATIVE_ROTATE_270 { destination = vec2<u32>(parameters.height - 1u - position.y, position.x); }
    else if transform == NATIVE_MIRROR { destination.x = parameters.width - 1u - position.x; }
    else if transform == NATIVE_MIRROR_ROTATE_90 { destination = vec2<u32>(parameters.height - 1u - position.y, parameters.width - 1u - position.x); }
    else if transform == NATIVE_MIRROR_ROTATE_180 { destination.y = parameters.height - 1u - position.y; }
    else if transform == NATIVE_MIRROR_ROTATE_270 { destination = position.yx; }
    // Each supported inverse orientation is a bijection. No invocation reads
    // another output pixel, so disjoint recording bands stay race-free.
    output_words.data[destination.y * row_width + destination.x] = pixel;
}
@compute @workgroup_size(8, 8, 1)
fn vector_fill(@builtin(global_invocation_id) position: vec3<u32>) {
    store_surface_pixel(position, render_vector_pixel(position, false, false));
}
@compute @workgroup_size(8, 8, 1)
fn vector_fill_bgra(@builtin(global_invocation_id) position: vec3<u32>) {
    store_surface_pixel(position, render_vector_pixel(position, true, false));
}
@compute @workgroup_size(8, 8, 1)
fn vector_native_rgba(@builtin(global_invocation_id) position: vec3<u32>) {
    store_surface_pixel(position, render_vector_pixel(position, false, true));
}
@compute @workgroup_size(8, 8, 1)
fn vector_native_bgra(@builtin(global_invocation_id) position: vec3<u32>) {
    store_surface_pixel(position, render_vector_pixel(position, true, true));
}
"#;

// Only the ICC entries use these functions and binding two; other entries keep their
// two-descriptor layout. Words match presentation/color.rs.
const ICC_SHADER: &str = r#"
const ICC_MATRIX_WORDS: u32 = 9u;
const ICC_CURVE_PREFIX: u32 = 18u;
const ICC_CURVE_STRIDE: u32 = 14u;
const ICC_PARAMETER_WORD: u32 = 4u;
const ICC_JOIN_LEFT_WORD: u32 = 1u;
const ICC_JOIN_RIGHT_WORD: u32 = 2u;
const ICC_POLICY_WORD: u32 = 11u;
const ICC_ANALYTIC_POLICY: u32 = 1u;
const ICC_LOWER_WORD: u32 = 12u;
const ICC_UPPER_WORD: u32 = 13u;
const ICC_CURVE_LINEAR: u32 = 0u;
const ICC_CURVE_GAMMA: u32 = 1u;
const ICC_CURVE_SAMPLED: u32 = 2u;
const ICC_PARAMETRIC_STEPS: u32 = 32u;
const ICC_SAMPLE_SEARCH_STEPS: u32 = 13u;
@group(0) @binding(2) var<storage, read> icc_words: Words;
fn icc_scalar(index: u32) -> f32 { return bitcast<f32>(icc_words.data[index]); }
fn icc_parametric(base: u32, value: f32) -> f32 {
    let parameters = base + ICC_PARAMETER_WORD;
    let gamma = icc_scalar(parameters);
    let a = icc_scalar(parameters + 1u);
    let b = icc_scalar(parameters + 2u);
    let c = icc_scalar(parameters + 3u);
    let d = icc_scalar(parameters + 4u);
    let e = icc_scalar(parameters + 5u);
    let f = icc_scalar(parameters + 6u);
    let curve_function = icc_words.data[base + 3u];
    if curve_function <= 2u {
        if value >= -b / a {
            var result = pow(max(a * value + b, 0.0), gamma);
            if curve_function == 2u { result = result + c; }
            return result;
        }
        if curve_function == 2u { return c; }
        return 0.0;
    }
    if value >= d {
        var result = pow(max(a * value + b, 0.0), gamma);
        if curve_function == 4u { result = result + e; }
        return result;
    }
    var result = c * value;
    if curve_function == 4u { result = result + f; }
    return result;
}
// Host admission guarantees nonzero bounded denominators and finite roots; endpoints are
// handled by icc_encode first. Bisection is not charged as one analytic power evaluation.
fn icc_parametric_inverse(base: u32, value: f32) -> f32 {
    let parameter = base + ICC_PARAMETER_WORD;
    let gamma = icc_scalar(parameter);
    let a = icc_scalar(parameter + 1u);
    let b = icc_scalar(parameter + 2u);
    let c = icc_scalar(parameter + 3u);
    let d = icc_scalar(parameter + 4u);
    let e = icc_scalar(parameter + 5u);
    let f = icc_scalar(parameter + 6u);
    let curve_function = icc_words.data[base + 3u];
    var high_offset = 0.0;
    var minimum = 0.0;
    if curve_function == 2u { high_offset = c; }
    if curve_function >= 3u {
        var low_offset = 0.0;
        if curve_function == 4u { low_offset = f; high_offset = e; }
        let left = icc_scalar(base + ICC_JOIN_LEFT_WORD);
        let right = icc_scalar(base + ICC_JOIN_RIGHT_WORD);
        if value < left { return clamp((value - low_offset) / c, 0.0, d); }
        // The low branch excludes x=d. Its endpoint and any upward join gap
        // therefore have first inverse d, including an exact high-branch toe.
        if value <= right { return d; }
        minimum = d;
    }
    let root = pow(max(value - high_offset, 0.0), 1.0 / gamma);
    return clamp((root - b) / a, minimum, 1.0);
}
fn icc_encode(channel: u32, linear: f32) -> u32 {
    let base = ICC_CURVE_PREFIX + channel * ICC_CURVE_STRIDE;
    let value = clamp(linear, icc_scalar(base + ICC_LOWER_WORD), icc_scalar(base + ICC_UPPER_WORD));
    let curve = icc_words.data[base];
    var encoded: f32;
    if curve == ICC_CURVE_LINEAR { encoded = value; }
    else if curve == ICC_CURVE_GAMMA { encoded = pow(max(value, 0.0), 1.0 / icc_scalar(base + ICC_PARAMETER_WORD)); }
    else if curve == ICC_CURVE_SAMPLED {
        let first = icc_words.data[base + 1u];
        let count = icc_words.data[base + 2u];
        var lower = 0u;
        var upper = count;
        for (var step = 0u; step < ICC_SAMPLE_SEARCH_STEPS; step = step + 1u) {
            if lower >= upper { break; }
            let middle = lower + (upper - lower) / 2u;
            if icc_scalar(first + middle) < value { lower = middle + 1u; } else { upper = middle; }
        }
        if lower == 0u { encoded = 0.0; }
        else if lower >= count { encoded = 1.0; }
        else {
            let left = lower - 1u;
            let low = icc_scalar(first + left);
            let span = icc_scalar(first + lower) - low;
            var fraction = 0.0;
            if span > 0.0 { fraction = (value - low) / span; }
            encoded = (f32(left) + fraction) / f32(count - 1u);
        }
    } else {
        if value <= icc_scalar(base + ICC_LOWER_WORD) { encoded = 0.0; }
        else if value >= icc_scalar(base + ICC_UPPER_WORD) { encoded = 1.0; }
        else if icc_words.data[base + ICC_POLICY_WORD] == ICC_ANALYTIC_POLICY {
            encoded = icc_parametric_inverse(base, value);
        }
        else {
            var lower = 0.0;
            var upper = 1.0;
            for (var step = 0u; step < ICC_PARAMETRIC_STEPS; step = step + 1u) {
                let middle = (lower + upper) * 0.5;
                if middle == lower || middle == upper { break; }
                if icc_parametric(base, middle) < value { lower = middle; } else { upper = middle; }
            }
            encoded = upper;
        }
    }
    return u32(floor(clamp(encoded, 0.0, 1.0) * CHANNEL_MAX + 0.5));
}
fn icc_final_pixel(position: vec3<u32>, bgra_output: bool) -> u32 {
    if position.x >= parameters.width || position.y >= parameters.height { return 0u; }
    var linear: vec3<f32>;
    var alpha: u32;
    if uses_linear_samples() {
        let resolved = resolve_linear_pixel(position);
        linear = resolved.color;
        alpha = u32(floor(clamp(resolved.alpha, 0.0, 1.0) * CHANNEL_MAX + 0.5));
    } else {
        // Preserve the original quantized raster/decode ordering for this policy.
        let pixel = render_vector_pixel(position, false, true);
        linear = vec3<f32>(decode(f32(pixel & CHANNEL_MASK) / CHANNEL_MAX),
            decode(f32((pixel >> GREEN_SHIFT) & CHANNEL_MASK) / CHANNEL_MAX),
            decode(f32((pixel >> BLUE_SHIFT) & CHANNEL_MASK) / CHANNEL_MAX));
        alpha = (pixel >> ALPHA_SHIFT) & CHANNEL_MASK;
    }
    var matrix = 0u;
    if (parameters.count & NATIVE_SOURCE_P3_BIT) != 0u { matrix = ICC_MATRIX_WORDS; }
    let device_linear = vec3<f32>(
        dot(linear, vec3<f32>(icc_scalar(matrix), icc_scalar(matrix + 1u), icc_scalar(matrix + 2u))),
        dot(linear, vec3<f32>(icc_scalar(matrix + 3u), icc_scalar(matrix + 4u), icc_scalar(matrix + 5u))),
        dot(linear, vec3<f32>(icc_scalar(matrix + 6u), icc_scalar(matrix + 7u), icc_scalar(matrix + 8u))));
    var result = icc_encode(0u, device_linear.x) | (icc_encode(1u, device_linear.y) << GREEN_SHIFT)
        | (icc_encode(2u, device_linear.z) << BLUE_SHIFT) | (alpha << ALPHA_SHIFT);
    if bgra_output {
        result = (result & GREEN_ALPHA_MASK) | ((result & CHANNEL_MASK) << BLUE_SHIFT)
            | ((result >> BLUE_SHIFT) & CHANNEL_MASK);
    }
    return result;
}
@compute @workgroup_size(8, 8, 1)
fn vector_icc_rgba(@builtin(global_invocation_id) position: vec3<u32>) { store_surface_pixel(position, icc_final_pixel(position, false)); }
@compute @workgroup_size(8, 8, 1)
fn vector_icc_bgra(@builtin(global_invocation_id) position: vec3<u32>) { store_surface_pixel(position, icc_final_pixel(position, true)); }
"#;

// Emits shared Rust packing and policy constants plus profile matrix functions ahead of the
// fixed WGSL, so the shader never maintains an independent geometry or clipping ABI.
fn profile_shader() -> String {
    let mut source = String::with_capacity(VECTOR_SHADER.len() + ICC_SHADER.len());
    let constants: &[(&str, u32)] = &[
        ("JOB_STRIDE", VECTOR_JOB_WORDS as u32),
        ("EDGE_PREFIX", VECTOR_JOB_PREFIX_WORDS as u32),
        ("EDGE_STRIDE", VECTOR_EDGE_WORDS as u32),
        ("CLIP_POLICY_WORD", VECTOR_CLIP_POLICY_WORD as u32),
        (
            "CLIP_MAXIMUM_X_EXCLUSIVE",
            VECTOR_CLIP_MAXIMUM_X_EXCLUSIVE as u32,
        ),
        (
            "CLIP_MAXIMUM_Y_EXCLUSIVE",
            VECTOR_CLIP_MAXIMUM_Y_EXCLUSIVE as u32,
        ),
        ("CLIP_EMPTY", VECTOR_CLIP_EMPTY as u32),
        ("TILE_SIDE", VECTOR_TILE_SIDE as u32),
        ("BIN_HEADER_WORDS", VECTOR_BIN_HEADER_WORDS as u32),
        ("BIN_TILE_WORDS", VECTOR_BIN_TILE_WORDS as u32),
        ("BIN_ENABLED", VECTOR_BIN_ENABLED as u32),
        ("RULE_MASK", VECTOR_RULE_MASK as u32),
        ("GRADIENT_FLAG", VECTOR_GRADIENT_FLAG as u32),
        ("GRADIENT_HEADER_WORDS", VECTOR_GRADIENT_HEADER_WORDS as u32),
        ("GRADIENT_STOP_WORDS", VECTOR_GRADIENT_STOP_WORDS as u32),
        ("GRADIENT_REPEAT", VECTOR_GRADIENT_REPEAT as u32),
        ("GRADIENT_REFLECT", VECTOR_GRADIENT_REFLECT as u32),
        ("IMAGE_FLAG", VECTOR_IMAGE_FLAG as u32),
        ("IMAGE_XX_WORD", VECTOR_IMAGE_XX_WORD as u32),
        ("IMAGE_XY_WORD", VECTOR_IMAGE_XY_WORD as u32),
        ("IMAGE_YX_WORD", VECTOR_IMAGE_YX_WORD as u32),
        ("IMAGE_YY_WORD", VECTOR_IMAGE_YY_WORD as u32),
        ("IMAGE_DX_WORD", VECTOR_IMAGE_DX_WORD as u32),
        ("IMAGE_DY_WORD", VECTOR_IMAGE_DY_WORD as u32),
        ("IMAGE_WIDTH_WORD", VECTOR_IMAGE_WIDTH_WORD as u32),
        ("IMAGE_HEIGHT_WORD", VECTOR_IMAGE_HEIGHT_WORD as u32),
        ("IMAGE_EXTEND_WORD", VECTOR_IMAGE_EXTEND_WORD as u32),
        ("IMAGE_FILTER_WORD", VECTOR_IMAGE_FILTER_WORD as u32),
        (
            "IMAGE_INTERPOLATION_WORD",
            VECTOR_IMAGE_INTERPOLATION_WORD as u32,
        ),
        ("IMAGE_SOURCE_P3_WORD", VECTOR_IMAGE_SOURCE_P3_WORD as u32),
        ("IMAGE_HEADER_WORDS", VECTOR_IMAGE_HEADER_WORDS as u32),
        ("IMAGE_TEXEL_WORDS", VECTOR_IMAGE_TEXEL_WORDS as u32),
        ("IMAGE_PAD", VECTOR_IMAGE_PAD as u32),
        ("IMAGE_TRANSPARENT", VECTOR_IMAGE_TRANSPARENT as u32),
        ("IMAGE_REPEAT", VECTOR_IMAGE_REPEAT as u32),
        ("IMAGE_REFLECT", VECTOR_IMAGE_REFLECT as u32),
        ("RADIAL_GRADIENT_FLAG", VECTOR_RADIAL_GRADIENT_FLAG as u32),
        ("RADIAL_HEADER_WORDS", VECTOR_RADIAL_HEADER_WORDS as u32),
        ("RADIAL_AXIS_X_WORD", VECTOR_RADIAL_AXIS_X_WORD as u32),
        ("RADIAL_AXIS_Y_WORD", VECTOR_RADIAL_AXIS_Y_WORD as u32),
        ("TWO_CIRCLE_FLAG", VECTOR_TWO_CIRCLE_FLAG as u32),
        (
            "TWO_CIRCLE_HEADER_WORDS",
            VECTOR_TWO_CIRCLE_HEADER_WORDS as u32,
        ),
        ("CIRCLE_DELTA_X_WORD", VECTOR_CIRCLE_DELTA_X_WORD as u32),
        ("CIRCLE_DELTA_Y_WORD", VECTOR_CIRCLE_DELTA_Y_WORD as u32),
        ("CIRCLE_RADIUS_WORD", VECTOR_CIRCLE_RADIUS_WORD as u32),
        (
            "CIRCLE_RADIUS_DELTA_WORD",
            VECTOR_CIRCLE_RADIUS_DELTA_WORD as u32,
        ),
        ("ENCODED_GRADIENT_FLAG", VECTOR_ENCODED_GRADIENT_FLAG as u32),
        (
            "GRADIENT_OUTPUT_P3_WORD",
            VECTOR_GRADIENT_OUTPUT_P3_WORD as u32,
        ),
        (
            "GRADIENT_ORIGIN_X_WORD",
            VECTOR_GRADIENT_ORIGIN_X_WORD as u32,
        ),
        (
            "GRADIENT_ORIGIN_Y_WORD",
            VECTOR_GRADIENT_ORIGIN_Y_WORD as u32,
        ),
        ("GRADIENT_AXIS_X_WORD", VECTOR_GRADIENT_AXIS_X_WORD as u32),
        ("GRADIENT_AXIS_Y_WORD", VECTOR_GRADIENT_AXIS_Y_WORD as u32),
        ("GRADIENT_SPREAD_WORD", VECTOR_GRADIENT_SPREAD_WORD as u32),
        ("GRADIENT_OFFSET_WORD", VECTOR_GRADIENT_OFFSET_WORD as u32),
        ("GRADIENT_RED_WORD", VECTOR_GRADIENT_RED_WORD as u32),
        ("GRADIENT_GREEN_WORD", VECTOR_GRADIENT_GREEN_WORD as u32),
        ("GRADIENT_BLUE_WORD", VECTOR_GRADIENT_BLUE_WORD as u32),
        ("GRADIENT_ALPHA_WORD", VECTOR_GRADIENT_ALPHA_WORD as u32),
        ("RULE_WORD", VECTOR_RULE_WORD as u32),
        ("CENTER_COVERAGE_FLAG", VECTOR_CENTER_COVERAGE_FLAG),
        ("SUBPIXEL_SHIFT", VECTOR_SUBPIXEL_SHIFT),
        ("SUBPIXEL_MASK", VECTOR_SUBPIXEL_MASK),
        ("SUBPIXEL_BGR", VECTOR_SUBPIXEL_BGR),
        ("SUBPIXEL_VRGB", VECTOR_SUBPIXEL_VRGB),
        ("SUBPIXEL_VBGR", VECTOR_SUBPIXEL_VBGR),
        ("SUBPIXEL_STRIPES", VECTOR_SUBPIXEL_STRIPES as u32),
        (
            "SUBPIXEL_CROSS_COUNT",
            VECTOR_SUBPIXEL_CROSS_SAMPLES.len() as u32,
        ),
        (
            "SUBPIXEL_FILTER_SIDE",
            (VECTOR_SUBPIXEL_FILTER.len() / 2) as u32,
        ),
        (
            "SUBPIXEL_QUERIES",
            (VECTOR_SUBPIXEL_STRIPES + VECTOR_SUBPIXEL_FILTER.len() - 1) as u32,
        ),
        ("PAINT_FIRST_WORD", VECTOR_PAINT_FIRST_WORD as u32),
        ("PAINT_COUNT_WORD", VECTOR_PAINT_COUNT_WORD as u32),
        ("AFFINE_CLIP_START", VECTOR_AFFINE_CLIP_START as u32),
        (
            "AFFINE_CLIP_MATRIX_WORDS",
            VECTOR_AFFINE_CLIP_MATRIX_WORDS as u32,
        ),
        ("CLIP_AFFINE", VECTOR_CLIP_AFFINE as u32),
        ("LINEAR_SAMPLES", VECTOR_LINEAR_SAMPLES as u32),
        ("LINEAR_SAMPLE_CAP", VectorCoverage::FourSamples.samples()),
        ("BIN_MODE_WORD", VECTOR_BIN_MODE_WORD as u32),
        ("BIN_COLUMNS_WORD", VECTOR_BIN_COLUMNS_WORD as u32),
        ("BIN_START_WORD", VECTOR_BIN_START_WORD as u32),
        ("BIN_COUNT_WORD", VECTOR_BIN_COUNT_WORD as u32),
        ("FIRST_EDGE_WORD", FIRST_EDGE_WORD as u32),
        ("EDGE_COUNT_WORD", EDGE_COUNT_WORD as u32),
        ("NATIVE_TRANSFORM_SHIFT", NATIVE_TRANSFORM_SHIFT),
        ("NATIVE_TRANSFORM_MASK", NATIVE_TRANSFORM_MASK),
        ("NATIVE_PREMULTIPLIED_BIT", NATIVE_PREMULTIPLIED_BIT),
        ("NATIVE_ROTATE_90", PresentationTransform::Rotate90 as u32),
        ("NATIVE_ROTATE_180", PresentationTransform::Rotate180 as u32),
    ];
    for &(name, value) in constants {
        let _ = writeln!(source, "const {name}: u32 = {value}u;");
    }
    for (tap, weight) in VECTOR_SUBPIXEL_FILTER.iter().enumerate() {
        let _ = writeln!(
            source,
            "const SUBPIXEL_TAP_{tap}: f32 = {:?};",
            *weight as f32
        );
    }
    for (name, value) in ["SUBPIXEL_CROSS_FIRST", "SUBPIXEL_CROSS_SECOND"]
        .into_iter()
        .zip(VECTOR_SUBPIXEL_CROSS_SAMPLES)
    {
        let _ = writeln!(source, "const {name}: f32 = {:?};", value as f32);
    }
    for (name, transform) in [
        ("NATIVE_ROTATE_270", PresentationTransform::Rotate270),
        ("NATIVE_MIRROR", PresentationTransform::Mirror),
        (
            "NATIVE_MIRROR_ROTATE_90",
            PresentationTransform::MirrorRotate90,
        ),
        (
            "NATIVE_MIRROR_ROTATE_180",
            PresentationTransform::MirrorRotate180,
        ),
        (
            "NATIVE_MIRROR_ROTATE_270",
            PresentationTransform::MirrorRotate270,
        ),
    ] {
        let _ = writeln!(source, "const {name}: u32 = {}u;", transform as u32);
    }
    let _ = writeln!(
        source,
        "const MINIMUM_NORMAL_ALPHA: f32 = {:e};",
        f32::MIN_POSITIVE
    );
    let _ = writeln!(
        source,
        "const MAXIMUM_FINITE_GRADIENT_PARAMETER: f32 = {:e};",
        f32::MAX
    );
    for (name, input, output) in [
        ("srgb_to_p3", RgbProfile::Srgb, RgbProfile::DisplayP3),
        ("p3_to_srgb", RgbProfile::DisplayP3, RgbProfile::Srgb),
    ] {
        let rows = linear_profile_matrix(input, output).map(|row| {
            format!(
                "dot(value, vec3<f32>({:e}, {:e}, {:e}))",
                row[0] as f32, row[1] as f32, row[2] as f32
            )
        });
        let _ = writeln!(
            source,
            "fn {name}(value: vec3<f32>) -> vec3<f32> {{\n    return vec3<f32>({});\n}}",
            rows.join(", ")
        );
    }
    source.push_str("\nfn convert_profile(value: vec3<f32>, source_p3: bool, output_p3: bool) -> vec3<f32> {\n    if source_p3 == output_p3 { return value; }\n    if source_p3 { return p3_to_srgb(value); }\n    return srgb_to_p3(value);\n}\n");
    source.push_str(VECTOR_SHADER);
    source.push_str(ICC_SHADER);
    source
}
