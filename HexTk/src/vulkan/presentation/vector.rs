//! Module: hex_toolkit.vulkan.presentation.vector
//! Purpose: Render prepared vector paths on the native presenter's exact device.
//! Created: 2026-10-05
//! Architecture: Caches same-device compute, device-local inputs and staged/direct
//! uploads before GPU copies to RGBA/BGRA swapchains. Shared vector_compute recorders
//! record disjoint regions; uncertain retirement retains every resource.
//! Final stores compensate WSI orientation and alpha after profile/ICC encoding.
//! References: https://docs.vulkan.org/refpages/latest/refpages/source/vkCmdCopyBufferToImage.html
//! https://docs.vulkan.org/spec/latest/chapters/synchronization.html
//! https://docs.vulkan.org/refpages/latest/refpages/source/vkCmdWriteTimestamp.html

use super::color::{MAX_NATIVE_ICC_CURVE_WORK, NativeIccOutputInfo, PackedIccOutput};
use super::{
    FrameContent, IMAGE_LAYER_COUNT, MAX_COLOR_CHANNEL, NativePresentDeadline, PresentReport,
    PresentationAlphaMode, PresentationCompositeAlpha, PresentationError, PresentationState,
    PresentationTransform, PresenterOwner, VulkanPresenter, driver, failure_state,
};
use crate::color::RgbProfile;
use crate::vector_render::VectorScene;
use crate::vulkan::vector_compute::{
    GEOMETRY_BINDING, ICC_BINDING, MAX_VECTOR_RECORDING_WORKERS, OUTPUT_BINDING, VectorFrameSize,
    VectorLayout, VectorOutputOrder, VectorRecorders, VectorShaderCache, VectorShaderVariant,
    create_vector_pipeline, frame_size, native_surface_count, supports_vector_limits, vector_push,
};
use crate::vulkan::{BufferMemoryUsage, VulkanError};
use ash::{Device, Instance, vk};
use std::sync::Mutex;

mod flights;
pub(super) use flights::NativeVectorFlights;
pub use flights::{NATIVE_VECTOR_FRAME_SLOTS, NativeVectorFlightState, NativeVectorTicket};

// Device allocation requirements may include alignment padding. Each allocation
// must stay within its requested payload plus this explicit padding cap.
const MAX_ALLOCATION_PADDING_BYTES: u64 = 1024 * 1024;
const MIN_TIMESTAMP_VALID_BITS: u32 = 36;
const TIMESTAMP_QUERY_COUNT: u32 = 2;
const TIMESTAMP_START_QUERY: u32 = 0;
const TIMESTAMP_END_QUERY: u32 = 1;

/// Validated queue counter width and nanoseconds per tick, retaining driver f32 bits.
/// These properties describe the selected queue; they do not establish executed timing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NativeGpuTimestampCapability {
    valid_bits: u32,
    period_bits: u32,
}

impl NativeGpuTimestampCapability {
    fn new(valid_bits: u32, period: f32) -> Option<Self> {
        let valid = (MIN_TIMESTAMP_VALID_BITS..=u64::BITS).contains(&valid_bits)
            && period.is_finite()
            && period > 0.0;
        valid.then_some(Self {
            valid_bits,
            period_bits: period.to_bits(),
        })
    }

    pub const fn timestamp_valid_bits(self) -> u32 {
        self.valid_bits
    }

    /// Original positive finite driver nanoseconds per tick, widened exactly.
    pub fn timestamp_period_nanoseconds(self) -> f64 {
        f64::from(f32::from_bits(self.period_bits))
    }

    /// Approximate counter wrap interval in nanoseconds; elapsed intervals must be shorter.
    pub fn counter_cycle_nanoseconds(self) -> f64 {
        (1u128 << self.valid_bits) as f64 * self.timestamp_period_nanoseconds()
    }

    fn mask(self) -> u64 {
        u64::MAX >> (u64::BITS - self.valid_bits)
    }
}

/// Same-queue TOP/BOTTOM timestamps around uploads, dispatch and image copy; ticks are masked
/// and wrap modulo the counter. Excludes acquisition and CPU recording; not GPU utilization.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NativeGpuTimestampMeasurement {
    capability: NativeGpuTimestampCapability,
    start_ticks: u64,
    end_ticks: u64,
}

impl NativeGpuTimestampMeasurement {
    fn new(capability: NativeGpuTimestampCapability, start: u64, end: u64) -> Self {
        Self {
            capability,
            start_ticks: start & capability.mask(),
            end_ticks: end & capability.mask(),
        }
    }

    pub const fn capability(self) -> NativeGpuTimestampCapability {
        self.capability
    }

    pub const fn start_ticks(self) -> u64 {
        self.start_ticks
    }

    pub const fn end_ticks(self) -> u64 {
        self.end_ticks
    }

    /// Unsigned modulo delta, allowing one counter wrap but not detecting full cycles.
    pub fn elapsed_ticks(self) -> u64 {
        self.end_ticks.wrapping_sub(self.start_ticks) & self.capability.mask()
    }

    pub fn elapsed_nanoseconds(self) -> f64 {
        self.elapsed_ticks() as f64 * self.capability.timestamp_period_nanoseconds()
    }
}

/// Scene word upload of one frame. Words are written straight into the geometry upload buffer
/// with no retained byte scratch, so byte_scratch_reused is always false (compatibility field).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct NativeVectorUploadDiagnostic {
    pub byte_scratch_reused: bool,
    /// The cache kept its geometry buffer instead of allocating one; false after cache creation,
    /// replacement or growth.
    pub geometry_buffer_reused: bool,
    pub geometry_words: usize,
}

/// Completed same-device vector submission and native presentation-resource retirement.
/// It establishes neither visible scanout nor exact CPU predicate parity.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NativeVectorPresentReport {
    pub presentation: PresentReport,
    /// Available GPU interval of a ticket submission; None on the blocking path, without
    /// queue timestamp support or when the query results were unavailable.
    pub gpu_timestamps: Option<NativeGpuTimestampMeasurement>,
    pub upload: NativeVectorUploadDiagnostic,
}

impl VulkanPresenter {
    /// Compute and present one vector scene (compute-capable queue, 8-bit RGBA/BGRA
    /// swapchain). Blocks on driver waits: call from the presentation worker.
    pub fn present_vector(
        &mut self,
        scene: &VectorScene,
    ) -> Result<NativeVectorPresentReport, PresentationError> {
        self.present_vector_at(scene, NativePresentDeadline::Immediate)
    }

    /// Blocking native vector presentation with a caller-qualified extension-clock not-before
    /// deadline. Nonzero timing admission rejects before preparation.
    pub fn present_vector_at(
        &mut self,
        scene: &VectorScene,
        deadline: NativePresentDeadline,
    ) -> Result<NativeVectorPresentReport, PresentationError> {
        if self.state != PresentationState::Ready {
            return Err(PresentationError::State(self.state));
        }
        let owner = self.owner.as_mut().expect("ready presenter owner");
        owner.check_vector(scene, deadline)?;
        let timing = owner.timings.reserve(
            deadline,
            owner.swapchain_generation,
            owner.timing_api.is_some(),
        )?;
        // Preparation occurs before acquisition, so capability/allocation errors
        // do not acquire a swapchain image or dispatch partially prepared work.
        if let Err(error) = owner.prepare_vector(scene) {
            owner.timings.note_failure(timing, &error);
            if error.is_device_lost() {
                self.state = PresentationState::Quarantined;
            }
            return Err(error);
        }
        let presentation = match owner.present_frame(FrameContent::Vector(scene), timing) {
            Ok(report) => report,
            Err(error) => {
                owner.timings.note_failure(timing, &error);
                self.state = failure_state(&error, owner.has_pending());
                return Err(error);
            }
        };
        if presentation.suboptimal {
            self.state = PresentationState::NeedsRecreation;
        }
        let cache = owner.vector.as_mut().expect("retained vector cache");
        cache.profile_uploaded = true;
        Ok(NativeVectorPresentReport {
            presentation,
            gpu_timestamps: None,
            upload: cache.upload,
        })
    }
}

impl PresenterOwner {
    /// Admission shared by blocking and ticket submissions; nothing is acquired or queued.
    fn check_vector(
        &self,
        scene: &VectorScene,
        deadline: NativePresentDeadline,
    ) -> Result<(), PresentationError> {
        self.timings.validate(deadline, self.timing_api.is_some())?;
        if !self.supports_compute {
            return Err(PresentationError::Unsupported(
                "native vector compute queue",
            ));
        }
        native_output_order(self.format)?;
        if self.context().surface_options.alpha == PresentationAlphaMode::Opaque
            && u32::from(scene.background().alpha) != MAX_COLOR_CHANNEL
        {
            return Err(PresentationError::Unsupported(
                "native vectors require opaque background",
            ));
        }
        if self.dimensions != Some(scene.dimensions()) {
            return Err(PresentationError::InvalidSelection);
        }
        Ok(())
    }

    fn prepare_vector(&mut self, scene: &VectorScene) -> Result<(), PresentationError> {
        let output_order = native_output_order(self.format)?;
        let profile_info = self.icc_output.as_ref().map(|output| output.info);
        if let Some(cache) = &self.vector {
            if cache.output_order != output_order || cache.profile_info != profile_info {
                // Swapchain recreation may select a different format. Replace only an
                // idle cache; its old pipeline cannot emit the new byte order.
                if cache.pending {
                    return Err(PresentationError::Unsupported(
                        "cannot change native vector output order while graphics is pending",
                    ));
                }
                self.vector = None;
            }
        }
        if self.vector.is_none() {
            let physical = self.context().devices[self.selection.device_index].physical;
            self.vector = Some(NativeVectorPainter::new(
                self.device().clone(),
                self.context().instance(),
                physical,
                output_order,
                self.queue_family,
                self.icc_output.as_deref(),
                &self.vector_shaders,
            )?);
        }
        self.vector
            .as_mut()
            .expect("created native vector cache")
            .prepare(scene)
    }

    fn surface_encoding(&self) -> NativeSurfaceEncoding {
        NativeSurfaceEncoding {
            image_dimensions: self.image_dimensions.expect("created native image extent"),
            transform: self.transform,
            // Storage maps through this value's inverse. Windows declare an
            // app-applied pre-rotation; display planes rotate during scanout.
            store_transform: self
                .display_plane
                .map_or(self.transform.inverse(), |plane| plane.transform),
            composite_alpha: self.composite_alpha,
        }
    }

    pub(super) fn record_vector(
        &self,
        image: vk::Image,
        scene: &VectorScene,
    ) -> Result<(), PresentationError> {
        self.vector
            .as_ref()
            .expect("prepared native vector cache")
            .record(
                self.command,
                image,
                scene,
                self.output_profile,
                self.surface_encoding(),
                None,
            )
    }
}

fn native_output_order(format: vk::Format) -> Result<VectorOutputOrder, PresentationError> {
    match format {
        vk::Format::R8G8B8A8_UNORM | vk::Format::R8G8B8A8_SRGB => Ok(VectorOutputOrder::Rgba),
        vk::Format::B8G8R8A8_UNORM | vk::Format::B8G8R8A8_SRGB => Ok(VectorOutputOrder::Bgra),
        _ => Err(PresentationError::Unsupported(
            "native vectors require eight-bit RGBA/BGRA",
        )),
    }
}

/// Maps shared vector compute failures, keeping driver results classifiable.
fn compute_error(error: VulkanError) -> PresentationError {
    match error {
        VulkanError::Driver { operation, result } => driver(operation, result),
        VulkanError::WorkerSpawn(error) => PresentationError::RecordingWorkerSpawn(error),
        error => PresentationError::VectorShader(error),
    }
}

#[derive(Clone, Copy)]
struct NativeSurfaceEncoding {
    image_dimensions: crate::geometry::PixelDimensions,
    transform: PresentationTransform,
    store_transform: PresentationTransform,
    composite_alpha: PresentationCompositeAlpha,
}

// A Device dispatch clone is not native device ownership; only PresenterOwner builds this cache.
// It drops the cache before its device and retains runtime/device on uncertain work.
pub(super) struct NativeVectorPainter {
    device: Device,
    output_order: VectorOutputOrder,
    limits: vk::PhysicalDeviceLimits,
    memory: vk::PhysicalDeviceMemoryProperties,
    layout: VectorLayout,
    pipeline: vk::Pipeline,
    output: Option<NativeBuffer>,
    geometry: Option<NativeUpload>,
    profile: Option<NativeUpload>,
    profile_info: Option<NativeIccOutputInfo>,
    // The immutable ICC buffer is copied by GPU until one frame using it completes.
    profile_uploaded: bool,
    frame: Option<VectorFrameSize>,
    pending: bool,
    recorders: Option<VectorRecorders>,
    upload: NativeVectorUploadDiagnostic,
}

impl NativeVectorPainter {
    fn new(
        device: Device,
        instance: &Instance,
        physical: vk::PhysicalDevice,
        output_order: VectorOutputOrder,
        queue_family: u32,
        icc: Option<&PackedIccOutput>,
        shaders: &Mutex<VectorShaderCache>,
    ) -> Result<Self, PresentationError> {
        if cfg!(target_endian = "big") {
            return Err(PresentationError::Unsupported(
                "native vector packed pixels require little endian",
            ));
        }
        // SAFETY: Instance/physical belong to the parent device's retained context;
        // these immutable queries retain no caller pointers or command resources.
        let (properties, memory) = unsafe {
            (
                instance.get_physical_device_properties(physical),
                instance.get_physical_device_memory_properties(physical),
            )
        };
        if properties.api_version < vk::API_VERSION_1_1 {
            return Err(PresentationError::Unsupported(
                "native multithread vector recording requires Vulkan 1.1 dispatch base",
            ));
        }
        let bindings = if icc.is_some() {
            ICC_BINDING + 1
        } else {
            GEOMETRY_BINDING + 1
        };
        if !supports_vector_limits(&properties.limits, bindings) {
            return Err(PresentationError::Unsupported(
                "native vector storage/compute device limits",
            ));
        }
        let layout = VectorLayout::new(&device, bindings).map_err(compute_error)?;
        let mut cache = Self {
            device,
            output_order,
            limits: properties.limits,
            memory,
            layout,
            pipeline: vk::Pipeline::null(),
            output: None,
            geometry: None,
            profile: None,
            profile_info: icc.map(|output| output.info),
            profile_uploaded: false,
            frame: None,
            pending: false,
            recorders: None,
            upload: NativeVectorUploadDiagnostic::default(),
        };
        let variant = if icc.is_some() {
            VectorShaderVariant::NativeIcc
        } else {
            VectorShaderVariant::Native
        };
        cache.pipeline = create_vector_pipeline(
            &cache.device,
            shaders,
            cache.layout.pipeline_layout,
            variant,
            output_order,
            true,
        )
        .map_err(compute_error)?;
        if let Some(output) = icc {
            let bytes = output.info.storage_bytes as u64;
            if bytes > u64::from(cache.limits.max_storage_buffer_range) {
                return Err(PresentationError::Unsupported(
                    "native ICC storage descriptor range",
                ));
            }
            let profile = NativeUpload::allocate(cache.device.clone(), &cache.memory, bytes)?;
            profile.host().upload_words(&output.words)?;
            // SAFETY: Fresh idle exact-device set; the immutable buffer is retained
            // until qualified graphics completion, cache teardown or quarantine.
            unsafe {
                cache
                    .layout
                    .bind(&cache.device, ICC_BINDING, profile.storage.buffer, bytes)
            };
            cache.profile = Some(profile);
        }
        let recorders =
            VectorRecorders::new(&cache.device, queue_family, MAX_VECTOR_RECORDING_WORKERS);
        cache.recorders = Some(recorders.map_err(compute_error)?);
        Ok(cache)
    }

    fn prepare(&mut self, scene: &VectorScene) -> Result<(), PresentationError> {
        if self.pending {
            return Err(PresentationError::Unsupported(
                "native vector cache has pending graphics references",
            ));
        }
        if let Some(profile) = self.profile_info {
            let work = scene
                .dimensions()
                .pixel_count()
                .checked_mul(profile.curve_work_per_pixel);
            if work.is_none_or(|work| work > MAX_NATIVE_ICC_CURVE_WORK) {
                return Err(PresentationError::Capacity("native ICC final curve work"));
            }
        }
        let size = frame_size(scene, &self.limits).ok_or(PresentationError::Unsupported(
            "native vector frame storage/dispatch limits",
        ))?;
        if !self
            .output
            .as_ref()
            .is_some_and(|buffer| buffer.bytes >= size.output_bytes)
        {
            let usage = vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_SRC;
            let output = NativeBuffer::allocate(
                self.device.clone(),
                &self.memory,
                size.output_bytes,
                usage,
                vk::MemoryPropertyFlags::DEVICE_LOCAL,
                vk::MemoryPropertyFlags::empty(),
            );
            let output = output.or_else(|primary| {
                NativeBuffer::host_fallback(
                    self.device.clone(),
                    &self.memory,
                    size.output_bytes,
                    usage,
                    primary,
                )
            })?;
            self.output = Some(output);
        }
        let geometry_buffer_reused = self
            .geometry
            .as_ref()
            .is_some_and(|upload| upload.storage.bytes >= size.geometry_bytes);
        if !geometry_buffer_reused {
            let geometry =
                NativeUpload::allocate(self.device.clone(), &self.memory, size.geometry_bytes)?;
            self.geometry = Some(geometry);
        }
        let output = self.output.as_ref().expect("allocated native pixels");
        let geometry = self.geometry.as_ref().expect("allocated native geometry");
        geometry.host().upload_words(scene.words())?;
        self.upload = NativeVectorUploadDiagnostic {
            byte_scratch_reused: false,
            geometry_buffer_reused,
            geometry_words: scene.words().len(),
        };
        // SAFETY: No pending references, exact device descriptors and checked ranges;
        // this cache retains both buffers through GPU completion.
        unsafe {
            self.layout.bind(
                &self.device,
                OUTPUT_BINDING,
                output.buffer,
                size.output_bytes,
            );
            let buffer = geometry.storage.buffer;
            self.layout
                .bind(&self.device, GEOMETRY_BINDING, buffer, size.geometry_bytes);
        }
        self.frame = Some(size);
        Ok(())
    }

    fn record(
        &self,
        command: vk::CommandBuffer,
        image: vk::Image,
        scene: &VectorScene,
        output_profile: Option<RgbProfile>,
        encoding: NativeSurfaceEncoding,
        timestamp_pool: Option<vk::QueryPool>,
    ) -> Result<(), PresentationError> {
        if encoding.image_dimensions
            != encoding
                .store_transform
                .image_dimensions(scene.dimensions())?
        {
            return Err(PresentationError::InvalidSelection);
        }
        let size = self.frame.ok_or(PresentationError::Unsupported(
            "native vector scene not prepared",
        ))?;
        let output = self.output.as_ref().expect("prepared native pixels");
        let geometry = self.geometry.as_ref().expect("prepared native geometry");
        // SAFETY: Parent's sole command buffer belongs to this exact device/family;
        // prior graphics work completed before private recording is invoked.
        unsafe {
            self.device
                .reset_command_buffer(command, vk::CommandBufferResetFlags::empty())
        }
        .map_err(|error| driver("vkResetCommandBuffer(native vector)", error))?;
        // SAFETY: Reset exclusive primary buffer, not pending. No other recorder exists.
        unsafe {
            self.device.begin_command_buffer(
                command,
                &vk::CommandBufferBeginInfo::builder()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )
        }
        .map_err(|error| driver("vkBeginCommandBuffer(native vector)", error))?;
        let output_barrier = |source, destination| {
            [buffer_barrier(
                output.buffer,
                size.output_bytes,
                source,
                destination,
            )]
        };
        let output_reuse = output_barrier(
            vk::AccessFlags::TRANSFER_READ,
            vk::AccessFlags::SHADER_WRITE,
        );
        let output_ready = output_barrier(
            vk::AccessFlags::SHADER_WRITE,
            vk::AccessFlags::TRANSFER_READ,
        );
        let range = vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: IMAGE_LAYER_COUNT,
        };
        let image_barrier = |old, new, source, destination| {
            [vk::ImageMemoryBarrier::builder()
                .image(image)
                .subresource_range(range)
                .old_layout(old)
                .new_layout(new)
                .src_access_mask(source)
                .dst_access_mask(destination)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .build()]
        };
        let image_ready = image_barrier(
            vk::ImageLayout::UNDEFINED,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::AccessFlags::empty(),
            vk::AccessFlags::TRANSFER_WRITE,
        );
        let image_present = image_barrier(
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::ImageLayout::PRESENT_SRC_KHR,
            vk::AccessFlags::TRANSFER_WRITE,
            vk::AccessFlags::empty(),
        );
        // ICC retains working primaries. Built-in conversion follows the selected
        // layer-quantized or final-only sample resolve in the shared shader.
        let count = native_surface_count(
            scene,
            output_profile.unwrap_or(scene.output_profile()),
            encoding.store_transform,
            encoding.composite_alpha.premultiplied(),
        );
        // The shared recorders drain all issued regions before returning, including errors.
        let recorded = self
            .recorders
            .as_ref()
            .expect("initialized native vector recorders")
            .record(
                self.pipeline,
                self.layout.pipeline_layout,
                self.layout.set,
                vector_push(scene, count),
                size.groups,
            )
            .map_err(compute_error)?;
        let copy = [vk::BufferImageCopy {
            buffer_offset: 0,
            buffer_row_length: 0,
            buffer_image_height: 0,
            image_subresource: vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: IMAGE_LAYER_COUNT,
            },
            image_offset: vk::Offset3D::default(),
            image_extent: vk::Extent3D {
                width: encoding.image_dimensions.width(),
                height: encoding.image_dimensions.height(),
                depth: 1,
            },
        }];
        let barrier = |source, destination, buffers: &[_], images: &[_]| {
            let flags = vk::DependencyFlags::empty();
            // SAFETY: Recording into the exclusive primary buffer of this device.
            unsafe {
                self.device.cmd_pipeline_barrier(
                    command,
                    source,
                    destination,
                    flags,
                    &[],
                    buffers,
                    images,
                )
            };
        };
        if let Some(pool) = timestamp_pool {
            // SAFETY: The exclusive flight owns two queries on this exact device; its prior
            // graphics use completed before reset/recording. The queue supports timestamps.
            unsafe {
                self.device.cmd_reset_query_pool(
                    command,
                    pool,
                    TIMESTAMP_START_QUERY,
                    TIMESTAMP_QUERY_COUNT,
                );
                let top = vk::PipelineStageFlags::TOP_OF_PIPE;
                self.device
                    .cmd_write_timestamp(command, top, pool, TIMESTAMP_START_QUERY);
            }
        }
        geometry.record(command, size.geometry_bytes);
        if let Some(profile) = &self.profile {
            if !self.profile_uploaded {
                profile.record(command, profile.storage.bytes);
            }
        }
        let stage = vk::PipelineStageFlags::TRANSFER;
        let compute = vk::PipelineStageFlags::COMPUTE_SHADER;
        barrier(stage, compute, &output_reuse, &[]);
        // SAFETY: Validated scene packing bounds every shader address; one invocation writes one
        // pixel. Acquisition was waited and formats pre-checked; barriers order upload and copy.
        unsafe { self.device.cmd_execute_commands(command, &recorded) };
        barrier(compute, stage, &output_ready, &[]);
        barrier(
            vk::PipelineStageFlags::TOP_OF_PIPE,
            stage,
            &[],
            &image_ready,
        );
        // SAFETY: The image is in TRANSFER_DST layout and the buffer holds the shader output.
        unsafe {
            self.device.cmd_copy_buffer_to_image(
                command,
                output.buffer,
                image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &copy,
            );
        }
        barrier(
            stage,
            vk::PipelineStageFlags::BOTTOM_OF_PIPE,
            &[],
            &image_present,
        );
        if let Some(pool) = timestamp_pool {
            let bottom = vk::PipelineStageFlags::BOTTOM_OF_PIPE;
            // SAFETY: Same exclusive reset query pool as the start timestamp.
            unsafe {
                self.device
                    .cmd_write_timestamp(command, bottom, pool, TIMESTAMP_END_QUERY)
            };
        }
        // SAFETY: Exclusive recording scope completed all valid primary commands.
        unsafe { self.device.end_command_buffer(command) }
            .map_err(|error| driver("vkEndCommandBuffer(native vector)", error))
    }

    pub(super) fn arm(&mut self) {
        self.pending = true;
    }

    pub(super) fn disarm(&mut self) {
        self.pending = false;
    }
}

impl Drop for NativeVectorPainter {
    fn drop(&mut self) {
        if self.pending {
            // Recorders exit without destroying potentially pending pools, and buffers are
            // leaked; the parent's quarantine keeps device, instance and loader alive.
            if let Some(recorders) = &self.recorders {
                recorders.quarantine();
            }
            drop(self.recorders.take());
            std::mem::forget(self.output.take());
            std::mem::forget(self.geometry.take());
            std::mem::forget(self.profile.take());
            return;
        }
        // Join private recorders before pipeline/descriptor destruction.
        drop(self.recorders.take());
        // SAFETY: Cache creation submitted nothing, or a graphics fence qualified all
        // shader/copy references. Parent drops this cache before its device.
        unsafe {
            self.device.destroy_pipeline(self.pipeline, None);
            self.layout.destroy(&self.device);
        }
    }
}

fn buffer_barrier(
    buffer: vk::Buffer,
    bytes: u64,
    source: vk::AccessFlags,
    destination: vk::AccessFlags,
) -> vk::BufferMemoryBarrier {
    vk::BufferMemoryBarrier::builder()
        .buffer(buffer)
        .offset(0)
        .size(bytes)
        .src_access_mask(source)
        .dst_access_mask(destination)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .build()
}

// One flight owns both allocations; host-visible device-local memory bypasses staging.
// Completion or quarantine applies to the whole pair, including ICC storage.
struct NativeUpload {
    storage: NativeBuffer,
    staging: Option<NativeBuffer>,
}

impl NativeUpload {
    fn allocate(
        device: Device,
        memory: &vk::PhysicalDeviceMemoryProperties,
        bytes: u64,
    ) -> Result<Self, PresentationError> {
        let usage = vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST;
        let host = vk::MemoryPropertyFlags::HOST_VISIBLE;
        let coherent = vk::MemoryPropertyFlags::HOST_COHERENT;
        let preferred = || -> Result<Self, PresentationError> {
            let local = vk::MemoryPropertyFlags::DEVICE_LOCAL;
            let storage = NativeBuffer::allocate(
                device.clone(),
                memory,
                bytes,
                usage,
                local,
                host | coherent,
            )?;
            let staging = if storage.host_visible {
                None
            } else {
                let cached = coherent | vk::MemoryPropertyFlags::HOST_CACHED;
                let source = vk::BufferUsageFlags::TRANSFER_SRC;
                Some(NativeBuffer::allocate(
                    device.clone(),
                    memory,
                    bytes,
                    source,
                    host,
                    cached,
                )?)
            };
            Ok(Self { storage, staging })
        };
        preferred().or_else(|primary| {
            Ok(Self {
                storage: NativeBuffer::host_fallback(
                    device.clone(),
                    memory,
                    bytes,
                    usage,
                    primary,
                )?,
                staging: None,
            })
        })
    }

    fn host(&self) -> &NativeBuffer {
        self.staging.as_ref().unwrap_or(&self.storage)
    }

    /// Records the staged copy, or the host-write visibility barrier for direct storage,
    /// ahead of all dispatches in the primary buffer.
    fn record(&self, command: vk::CommandBuffer, bytes: u64) {
        let device = &self.storage.device;
        let storage = self.storage.buffer;
        let Some(staging) = &self.staging else {
            let ready = [buffer_barrier(
                storage,
                bytes,
                vk::AccessFlags::HOST_WRITE,
                vk::AccessFlags::SHADER_READ,
            )];
            // SAFETY: Direct device-local allocation is host-visible and flushed;
            // its initialized prefix stays owned through shader completion.
            unsafe {
                device.cmd_pipeline_barrier(
                    command,
                    vk::PipelineStageFlags::HOST,
                    vk::PipelineStageFlags::COMPUTE_SHADER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &ready,
                    &[],
                );
            }
            return;
        };
        let before = [
            buffer_barrier(
                staging.buffer,
                bytes,
                vk::AccessFlags::HOST_WRITE,
                vk::AccessFlags::TRANSFER_READ,
            ),
            buffer_barrier(
                storage,
                bytes,
                vk::AccessFlags::SHADER_READ,
                vk::AccessFlags::TRANSFER_WRITE,
            ),
        ];
        let after = [buffer_barrier(
            storage,
            bytes,
            vk::AccessFlags::TRANSFER_WRITE,
            vk::AccessFlags::SHADER_READ,
        )];
        let copies = [vk::BufferCopy {
            src_offset: 0,
            dst_offset: 0,
            size: bytes,
        }];
        // SAFETY: Dedicated nonaliasing allocations share this live device; usages cover the
        // prefix. Host writes were flushed; this primary precedes all dispatches.
        unsafe {
            device.cmd_pipeline_barrier(
                command,
                vk::PipelineStageFlags::HOST | vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &before,
                &[],
            );
            device.cmd_copy_buffer(command, staging.buffer, storage, &copies);
            device.cmd_pipeline_barrier(
                command,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                &after,
                &[],
            );
        }
    }
}

struct NativeBuffer {
    device: Device,
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    bytes: u64,
    host_visible: bool,
    coherent: bool,
}

impl NativeBuffer {
    fn allocate(
        device: Device,
        properties: &vk::PhysicalDeviceMemoryProperties,
        bytes: u64,
        usage: vk::BufferUsageFlags,
        required: vk::MemoryPropertyFlags,
        preferred: vk::MemoryPropertyFlags,
    ) -> Result<Self, PresentationError> {
        Self::allocate_with(device, bytes, usage, |allowed| {
            crate::vulkan::select_memory_type(properties, allowed, required, preferred)
        })
    }

    /// Retries an out-of-device-memory failure in host-visible memory.
    fn host_fallback(
        device: Device,
        properties: &vk::PhysicalDeviceMemoryProperties,
        bytes: u64,
        usage: vk::BufferUsageFlags,
        primary: PresentationError,
    ) -> Result<Self, PresentationError> {
        if !matches!(
            primary,
            PresentationError::Driver {
                result: vk::Result::ERROR_OUT_OF_DEVICE_MEMORY,
                ..
            }
        ) {
            return Err(primary);
        }
        Self::allocate_with(device, bytes, usage, |allowed| {
            let usage = BufferMemoryUsage::HostFallback;
            crate::vulkan::select_buffer_memory_type(properties, allowed, usage)
        })
        .map_err(
            |fallback| PresentationError::TransferStorageFallbackFailed {
                primary: Box::new(primary),
                fallback: Box::new(fallback),
            },
        )
    }

    fn allocate_with(
        device: Device,
        bytes: u64,
        usage: vk::BufferUsageFlags,
        select: impl FnOnce(u32) -> Option<(u32, vk::MemoryPropertyFlags)>,
    ) -> Result<Self, PresentationError> {
        let mut owner = Self {
            device,
            buffer: vk::Buffer::null(),
            memory: vk::DeviceMemory::null(),
            bytes,
            host_visible: false,
            coherent: false,
        };
        // SAFETY: Nonzero bounded payload, same exclusive parent device/family and
        // valid requested usage; the owner cleans partially created allocations.
        owner.buffer = unsafe {
            owner.device.create_buffer(
                &vk::BufferCreateInfo::builder()
                    .size(bytes)
                    .usage(usage)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE),
                None,
            )
        }
        .map_err(|error| driver("vkCreateBuffer(native vector)", error))?;
        // SAFETY: Newly owned buffer on this live exact device, no pending references.
        let requirements = unsafe { owner.device.get_buffer_memory_requirements(owner.buffer) };
        if requirements.size < bytes
            || requirements.size - bytes > MAX_ALLOCATION_PADDING_BYTES
            || !requirements.alignment.is_power_of_two()
        {
            return Err(PresentationError::Capacity(
                "native vector padded memory requirements",
            ));
        }
        let (memory_type, flags) = select(requirements.memory_type_bits).ok_or(
            PresentationError::Unsupported("native vector required memory properties"),
        )?;
        owner.host_visible = flags.contains(vk::MemoryPropertyFlags::HOST_VISIBLE);
        owner.coherent = flags.contains(vk::MemoryPropertyFlags::HOST_COHERENT);
        // SAFETY: In-range compatible type, bounded driver requirement and live device.
        owner.memory = unsafe {
            owner.device.allocate_memory(
                &vk::MemoryAllocateInfo::builder()
                    .allocation_size(requirements.size)
                    .memory_type_index(memory_type),
                None,
            )
        }
        .map_err(|error| driver("vkAllocateMemory(native vector)", error))?;
        // SAFETY: Fresh compatible allocation; offset zero obeys the checked alignment.
        unsafe {
            owner
                .device
                .bind_buffer_memory(owner.buffer, owner.memory, 0)
        }
        .map_err(|error| driver("vkBindBufferMemory(native vector)", error))?;
        Ok(owner)
    }

    fn upload_words(&self, words: &[u32]) -> Result<(), PresentationError> {
        let byte_count = std::mem::size_of_val(words);
        if !self.host_visible || byte_count as u64 > self.bytes || words.is_empty() {
            return Err(PresentationError::Unsupported(
                "native vector host-visible upload range",
            ));
        }
        // SAFETY: Host-visible dedicated allocation with no pending shader read. Map through
        // the allocation end for atom alignment; only the active payload is written.
        let pointer = unsafe {
            self.device
                .map_memory(self.memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())
        }
        .map_err(|error| driver("vkMapMemory(native vector)", error))?;
        let mut result = Ok(());
        if pointer.is_null() {
            result = Err(PresentationError::Unsupported(
                "driver returned null mapping",
            ));
        } else {
            // SAFETY: The live mapping has byte_count writable bytes and cannot overlap words;
            // initialized u32 words have no padding and match their native byte order.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    words.as_ptr().cast::<u8>(),
                    pointer.cast::<u8>(),
                    byte_count,
                )
            };
            if !self.coherent {
                let ranges = [vk::MappedMemoryRange::builder()
                    .memory(self.memory)
                    .offset(0)
                    .size(vk::WHOLE_SIZE)
                    .build()];
                // SAFETY: The allocation stays mapped through its end; offset zero is aligned.
                // Failed flushing returns before any command consumes the upload.
                result = unsafe { self.device.flush_mapped_memory_ranges(&ranges) }
                    .map_err(|error| driver("vkFlushMappedMemoryRanges(native vector)", error));
            }
        }
        // SAFETY: One unmap of this successful mapping before any later upload or destruction.
        unsafe { self.device.unmap_memory(self.memory) };
        result
    }
}

impl Drop for NativeBuffer {
    fn drop(&mut self) {
        // SAFETY: Construction submitted nothing, or the cache was disarmed after graphics
        // completion. The parent retains the device; null handles are ignored.
        unsafe {
            self.device.destroy_buffer(self.buffer, None);
            self.device.free_memory(self.memory, None);
        }
    }
}
