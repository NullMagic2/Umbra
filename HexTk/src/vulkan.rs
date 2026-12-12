//! Module: hex_toolkit.vulkan
//! Purpose: Execute replacement fills and compute paints through the system Vulkan driver.
//! Created: 2026-10-05
//! Architecture: Owns driver lifetimes, transfer/compute rendering, worker recording and
//! reusable device-local upload/readback pairs; native surfaces belong to presentation.
//! Terminal device errors stop admission; outstanding tickets keep their original device.

#![allow(unsafe_code)]

mod compute;
#[cfg(target_os = "linux")]
pub mod dma_buf;
pub mod presentation;
mod vector_compute;
pub use compute::{
    COMPUTE_WORKGROUP_SIDE, MAX_LINEAR_PAINT_COMPONENT, MAX_PAINT_BIN_BYTES,
    MAX_PAINT_TILE_REFERENCES, MAX_VULKAN_PAINT_JOBS, PAINT_TILE_SIDE, VulkanPaintJob,
    VulkanPaintMode,
};
pub use vector_compute::{MAX_VECTOR_RECORDING_WORKERS, VECTOR_WORKGROUP_SIDE};

use crate::geometry::{PixelDimensions, PixelRect};
use crate::surface::{CpuSurface, MAX_SURFACE_PIXELS, RGBA_CHANNEL_COUNT, RgbaPixel, SurfaceError};
use ash::{Device, Entry, Instance, vk};
use libloading::Library;
use std::error::Error;
use std::ffi::CStr;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, mpsc};
use std::thread::{self, JoinHandle};

/// Maximum caller-provided fill jobs in a transfer frame, excluding the background.
pub const MAX_VULKAN_JOBS: usize = 32;
/// Persistent command-recording threads owned by one renderer.
pub const VULKAN_RECORD_WORKERS: usize = 4;
/// Maximum outstanding tickets and cached pixel buffers owned by one renderer.
pub const VULKAN_FRAMES_IN_FLIGHT: usize = 3;
/// Fence wait budget before propagating a driver error and draining for cleanup.
pub const VULKAN_FENCE_TIMEOUT_NS: u64 = 10_000_000_000;
/// Vulkan API (core 1.1) that parallel vector recording needs from instance and device.
pub const VULKAN_PARALLEL_RECORDING_API: u32 = vk::API_VERSION_1_1;

#[cfg(target_os = "windows")]
const VULKAN_LOADER_NAME: &str = "vulkan-1.dll";
#[cfg(target_os = "macos")]
const VULKAN_LOADER_NAME: &str = "libvulkan.1.dylib";
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
const VULKAN_LOADER_NAME: &str = "libvulkan.so.1";

/// A rejected input, unavailable Vulkan service, or failed driver operation.
#[derive(Debug)]
pub enum VulkanError {
    Loader(String),
    NoDevice,
    NoHostVisibleMemory,
    TooManyJobs,
    /// Two nonempty fill rectangles overlap after clipping to the surface.
    OverlappingJobs,
    /// A compute queue, shader storage capability or required device limit is absent.
    ComputeUnavailable(&'static str),
    Shader(String),
    TooManyPaintJobs,
    /// A source-over payload is nonfinite, outside its documented range or subnormal.
    InvalidPaintColor,
    Backpressure,
    TicketCompleted,
    Driver {
        operation: &'static str,
        result: vk::Result,
    },
    TransferStorageFallbackFailed {
        primary: Box<VulkanError>,
        fallback: Box<VulkanError>,
    },
    WorkerSpawn(std::io::Error),
    WorkerPanic,
    NullMapping,
    /// Device loss or unconfirmed cleanup permanently stopped this owner.
    /// Outstanding tickets retain their original resources until qualified retirement.
    UnavailableAfterCleanupFailure,
    Surface(SurfaceError),
}

impl fmt::Display for VulkanError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Loader(message) => write!(formatter, "Vulkan loader unavailable: {message}"),
            Self::NoDevice => formatter.write_str("no Vulkan transfer device is available"),
            Self::NoHostVisibleMemory => {
                formatter.write_str("no compatible Vulkan host-visible memory is available")
            }
            Self::TooManyJobs => formatter.write_str("Vulkan frame exceeds the fill-job limit"),
            Self::OverlappingJobs => formatter.write_str("Vulkan fill jobs overlap after clipping"),
            Self::ComputeUnavailable(reason) => {
                write!(formatter, "Vulkan compute unavailable: {reason}")
            }
            Self::Shader(reason) => write!(
                formatter,
                "Vulkan paint shader compilation failed: {reason}"
            ),
            Self::TooManyPaintJobs => {
                formatter.write_str("Vulkan compute frame exceeds its paint-job limit")
            }
            Self::InvalidPaintColor => {
                formatter.write_str("Vulkan linear paint color or opacity is invalid")
            }
            Self::Backpressure => formatter.write_str("all Vulkan frame slots are occupied"),
            Self::TicketCompleted => formatter.write_str("Vulkan ticket already completed"),
            Self::Driver { operation, result } => {
                write!(formatter, "{operation} failed: {result:?}")
            }
            Self::TransferStorageFallbackFailed { primary, fallback } => {
                write!(
                    formatter,
                    "transfer storage failed: {primary}; host fallback failed: {fallback}"
                )
            }
            Self::WorkerSpawn(error) => write!(formatter, "Vulkan worker creation failed: {error}"),
            Self::WorkerPanic => formatter.write_str("a Vulkan recording worker panicked"),
            Self::NullMapping => formatter.write_str("Vulkan returned a null mapped pointer"),
            Self::UnavailableAfterCleanupFailure => formatter.write_str(
                "Vulkan renderer is unavailable after device loss or unconfirmed cleanup",
            ),
            Self::Surface(error) => error.fmt(formatter),
        }
    }
}

impl Error for VulkanError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::WorkerSpawn(error) => Some(error),
            Self::Surface(error) => Some(error),
            Self::TransferStorageFallbackFailed { fallback, .. } => Some(fallback.as_ref()),
            _ => None,
        }
    }
}

impl From<SurfaceError> for VulkanError {
    fn from(error: SurfaceError) -> Self {
        Self::Surface(error)
    }
}

fn driver_error(operation: &'static str, result: vk::Result) -> VulkanError {
    VulkanError::Driver { operation, result }
}

/// Properties of the selected device, without an assumption of hardware execution.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VulkanInfo {
    pub device_name: String,
    /// True for CPU devices or named Lavapipe, LLVMpipe and SwiftShader devices.
    /// Other virtualization does not establish whether physical GPU work occurs.
    pub software_device: bool,
    /// Driver-reported Vulkan API version encoded by Vulkan version conventions.
    pub api_version: u32,
    pub queue_family: u32,
    /// Whether the selected queue and SPIR-V storage-buffer feature support compute.
    /// Shader-specific storage/dispatch limits are checked when a frame is painted.
    pub compute_supported: bool,
}

/// Parallel recording inputs: loader instance API (1.0 without the query), requested API (capped
/// at 1.1), device API, compute, and whether that same device returned vkCmdDispatchBase.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VulkanParallelRecording {
    pub loader_api: u32,
    pub requested_instance_api: u32,
    pub device_api: u32,
    pub compute_supported: bool,
    pub dispatch_base_pointer: bool,
}

/// First unmet requirement of parallel vector recording; such devices record bands serially.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VulkanParallelRecordingRefusal {
    InstanceApi,
    DeviceApi,
    Compute,
    DispatchBasePointer,
}

impl VulkanParallelRecording {
    /// Inputs for a loader version; the requested instance API is the loader's, capped at 1.1.
    pub fn new(
        loader_api: u32,
        device_api: u32,
        compute_supported: bool,
        dispatch_base_pointer: bool,
    ) -> Self {
        Self {
            loader_api,
            requested_instance_api: loader_api.min(VULKAN_PARALLEL_RECORDING_API),
            device_api,
            compute_supported,
            dispatch_base_pointer,
        }
    }

    /// Admission checked before qualified pipelines are created, in the order of the refusals.
    pub fn admit(&self) -> Result<(), VulkanParallelRecordingRefusal> {
        if self.requested_instance_api < VULKAN_PARALLEL_RECORDING_API {
            Err(VulkanParallelRecordingRefusal::InstanceApi)
        } else if self.device_api < VULKAN_PARALLEL_RECORDING_API {
            Err(VulkanParallelRecordingRefusal::DeviceApi)
        } else if !self.compute_supported {
            Err(VulkanParallelRecordingRefusal::Compute)
        } else if !self.dispatch_base_pointer {
            Err(VulkanParallelRecordingRefusal::DispatchBasePointer)
        } else {
            Ok(())
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VulkanShaderKind {
    OrderedPaint,
    VectorFill,
}

/// A replacement fill, clipped to the frame. Transparent pixels also replace.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VulkanFillJob {
    pub rectangle: PixelRect,
    pub pixel: RgbaPixel,
}

struct InstanceOwner {
    _library: Library,
    _entry: Entry,
    instance: Instance,
}

impl Drop for InstanceOwner {
    fn drop(&mut self) {
        // SAFETY: Device owners retain this instance until all devices are gone.
        unsafe { self.instance.destroy_instance(None) };
    }
}

struct DeviceOwner {
    instance_owner: Arc<InstanceOwner>,
    device: Device,
    physical_device: vk::PhysicalDevice,
    queue_family: u32,
    queue: Mutex<vk::Queue>,
    unavailable: AtomicBool,
    supports_compute: bool,
    supports_dispatch_base: bool,
    vector_shaders: Mutex<vector_compute::VectorShaderCache>,
    #[cfg(target_os = "linux")]
    dma_buf_enabled: bool,
}

impl Drop for DeviceOwner {
    fn drop(&mut self) {
        // SAFETY: Last Arc ownership means no buffers or command owners remain.
        // Waiting drains outstanding driver work before destroying this device.
        unsafe {
            let _ = self.device.device_wait_idle();
            self.device.destroy_device(None);
        }
    }
}

/// Headless Vulkan renderer with a synchronized queue: three transfer frame slots keep independent
/// buffers, persistent CPU workers record on their own pools, one batch is submitted per frame.
pub struct VulkanRenderer {
    scheduler: Arc<FrameScheduler>,
    info: VulkanInfo,
    parallel_recording: VulkanParallelRecording,
    compute: Mutex<Option<compute::ComputePainter>>,
    vector: Mutex<Option<vector_compute::VectorComputePainter>>,
    #[cfg(target_os = "linux")]
    dma_buf: dma_buf::ExportAdmission,
}

impl VulkanRenderer {
    /// Load the system Vulkan runtime and select an available transfer device.
    /// No toolkit implementation or compiler runtime is downloaded or installed.
    pub fn new() -> Result<Self, VulkanError> {
        // SAFETY: Loads the platform Vulkan runtime; the library is retained until instance
        // destruction and all devices and workers release their InstanceOwner.
        let library = unsafe { Library::new(VULKAN_LOADER_NAME) }
            .map_err(|error| VulkanError::Loader(error.to_string()))?;
        // SAFETY: Vulkan defines the exported symbol with this exact ABI/type.
        let get_instance_proc_addr = unsafe {
            *library
                .get::<vk::PFN_vkGetInstanceProcAddr>(b"vkGetInstanceProcAddr\0")
                .map_err(|error| VulkanError::Loader(error.to_string()))?
        };
        // SAFETY: The Vulkan entry pointer is loaded from a retained live library.
        let entry = unsafe {
            Entry::from_static_fn(vk::StaticFn {
                get_instance_proc_addr,
            })
        };
        // Older loaders return None and retain the transfer-only API.
        let loader_version = entry
            .try_enumerate_instance_version()
            .map_err(|error| driver_error("vkEnumerateInstanceVersion", error))?
            .unwrap_or(vk::API_VERSION_1_0);
        let instance_version = loader_version.min(VULKAN_PARALLEL_RECORDING_API);
        let application = vk::ApplicationInfo::builder()
            .application_name(c"Hex Toolkit".as_ref())
            .api_version(instance_version);
        let create_info = vk::InstanceCreateInfo::builder().application_info(&application);
        // SAFETY: Builder storage lives through the call and requests no extensions.
        let instance = unsafe { entry.create_instance(&create_info, None) }
            .map_err(|error| driver_error("vkCreateInstance", error))?;
        let instance_owner = Arc::new(InstanceOwner {
            _library: library,
            _entry: entry,
            instance,
        });
        // SAFETY: Instance remains alive and enumeration has no external sync requirement.
        let physical_devices = unsafe { instance_owner.instance.enumerate_physical_devices() }
            .map_err(|error| driver_error("vkEnumeratePhysicalDevices", error))?;
        let mut candidates = Vec::new();
        for physical_device in physical_devices {
            // SAFETY: Enumeration supplied valid handles belonging to this live instance.
            let properties = unsafe {
                instance_owner
                    .instance
                    .get_physical_device_properties(physical_device)
            };
            // SAFETY: Vulkan guarantees a null-terminated device-name array.
            let name = unsafe { CStr::from_ptr(properties.device_name.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            let lowercase = name.to_ascii_lowercase();
            let software = properties.device_type == vk::PhysicalDeviceType::CPU
                || lowercase.contains("llvmpipe")
                || lowercase.contains("lavapipe")
                || lowercase.contains("swiftshader");
            // SAFETY: This is a live physical device from the current instance.
            let families = unsafe {
                instance_owner
                    .instance
                    .get_physical_device_queue_family_properties(physical_device)
            };
            let usable = |family: &vk::QueueFamilyProperties| {
                family.queue_count > 0
                    && family.queue_flags.intersects(
                        vk::QueueFlags::TRANSFER
                            | vk::QueueFlags::GRAPHICS
                            | vk::QueueFlags::COMPUTE,
                    )
            };
            let selected = families
                .iter()
                .enumerate()
                .find(|(_, family)| {
                    usable(family) && family.queue_flags.contains(vk::QueueFlags::COMPUTE)
                })
                .or_else(|| {
                    families
                        .iter()
                        .enumerate()
                        .find(|(_, family)| usable(family))
                });
            if let Some((index, family)) = selected {
                let rank = if software {
                    4
                } else {
                    match properties.device_type {
                        vk::PhysicalDeviceType::DISCRETE_GPU => 0,
                        vk::PhysicalDeviceType::INTEGRATED_GPU => 1,
                        vk::PhysicalDeviceType::VIRTUAL_GPU => 2,
                        _ => 3,
                    }
                };
                candidates.push((
                    rank,
                    physical_device,
                    VulkanInfo {
                        device_name: name,
                        software_device: software,
                        api_version: properties.api_version,
                        queue_family: index as u32,
                        compute_supported: family.queue_flags.contains(vk::QueueFlags::COMPUTE),
                    },
                ));
            }
        }
        candidates.sort_by_key(|candidate| candidate.0);
        let mut last_error = None;
        for (_, physical_device, mut info) in candidates {
            let core_storage =
                instance_version >= vk::API_VERSION_1_1 && info.api_version >= vk::API_VERSION_1_1;
            // SAFETY: Enumerated physical device belongs to the retained live instance.
            let extensions = unsafe {
                instance_owner
                    .instance
                    .enumerate_device_extension_properties(physical_device)
            }
            .unwrap_or_default();
            let storage_name = c"VK_KHR_storage_buffer_storage_class";
            let extension_storage = extensions.iter().any(|extension| {
                // SAFETY: Vulkan guarantees null termination of extension-name arrays.
                unsafe { CStr::from_ptr(extension.extension_name.as_ptr()) == storage_name }
            });
            let enabled_extensions = if !core_storage && extension_storage {
                vec![storage_name.as_ptr()]
            } else {
                Vec::new()
            };
            #[cfg(target_os = "linux")]
            let mut dma_buf_enabled = core_storage && dma_buf::extensions_available(&extensions);
            #[cfg(target_os = "linux")]
            let ordinary_extension_count = enabled_extensions.len();
            #[cfg(target_os = "linux")]
            let mut enabled_extensions = enabled_extensions;
            #[cfg(target_os = "linux")]
            if dma_buf_enabled {
                enabled_extensions
                    .extend(dma_buf::extension_names().iter().map(|name| name.as_ptr()));
            }
            info.compute_supported &= core_storage || extension_storage;
            let priorities = [1.0];
            let queue_create = [vk::DeviceQueueCreateInfo::builder()
                .queue_family_index(info.queue_family)
                .queue_priorities(&priorities)
                .build()];
            let device_create = vk::DeviceCreateInfo::builder()
                .queue_create_infos(&queue_create)
                .enabled_extension_names(&enabled_extensions);
            // SAFETY: Requested queue exists; no unsupported features or extensions are enabled.
            let created = unsafe {
                instance_owner
                    .instance
                    .create_device(physical_device, &device_create, None)
            };
            #[cfg(target_os = "linux")]
            let created = {
                if created.is_err() && dma_buf_enabled {
                    dma_buf_enabled = false;
                    enabled_extensions.truncate(ordinary_extension_count);
                    let ordinary_create = vk::DeviceCreateInfo::builder()
                        .queue_create_infos(&queue_create)
                        .enabled_extension_names(&enabled_extensions);
                    // SAFETY: Optional export admission failed; this retries only
                    // the previously supported ordinary queue/storage configuration.
                    unsafe {
                        instance_owner.instance.create_device(
                            physical_device,
                            &ordinary_create,
                            None,
                        )
                    }
                } else {
                    created
                }
            };
            let device = match created {
                Ok(device) => device,
                Err(error) => {
                    last_error = Some(driver_error("vkCreateDevice", error));
                    continue;
                }
            };
            // SAFETY: Queue zero was requested and device creation succeeded.
            let queue = unsafe { device.get_device_queue(info.queue_family, 0) };
            // SAFETY: Query uses this live exact device; eligibility includes the loader version
            // requested at instance creation, and the optional path never invokes ash's stub.
            let dispatch_base_pointer = core_storage
                && info.compute_supported
                && unsafe {
                    instance_owner
                        .instance
                        .get_device_proc_addr(device.handle(), c"vkCmdDispatchBase".as_ptr())
                        .is_some()
                };
            let parallel_recording = VulkanParallelRecording::new(
                loader_version,
                info.api_version,
                info.compute_supported,
                dispatch_base_pointer,
            );
            let supports_dispatch_base = parallel_recording.admit().is_ok();
            let driver = Arc::new(DeviceOwner {
                instance_owner,
                device,
                physical_device,
                queue_family: info.queue_family,
                queue: Mutex::new(queue),
                unavailable: AtomicBool::new(false),
                supports_compute: info.compute_supported,
                supports_dispatch_base,
                vector_shaders: Mutex::new(vector_compute::VectorShaderCache::default()),
                #[cfg(target_os = "linux")]
                dma_buf_enabled,
            });
            let scheduler = Arc::new(FrameScheduler::new(driver)?);
            return Ok(Self {
                scheduler,
                info,
                parallel_recording,
                compute: Mutex::new(None),
                vector: Mutex::new(None),
                #[cfg(target_os = "linux")]
                dma_buf: dma_buf::ExportAdmission::new(),
            });
        }
        Err(last_error.unwrap_or(VulkanError::NoDevice))
    }

    pub fn info(&self) -> &VulkanInfo {
        &self.info
    }

    /// The selected device's parallel recording inputs; admit() decides serial or parallel bands.
    pub fn parallel_recording(&self) -> VulkanParallelRecording {
        self.parallel_recording
    }

    pub fn is_available(&self) -> bool {
        !self.scheduler.driver.unavailable.load(Ordering::Acquire)
    }

    /// Device-loss recovery: a stopped owner is replaced by a freshly probed one (tickets keep the
    /// lost device); Ok(false) for a live owner, Err keeps the stopped one. Blocks; worker only.
    pub fn recover_after_device_loss(&mut self) -> Result<bool, VulkanError> {
        if self.is_available() {
            return Ok(false);
        }
        *self = Self::new()?;
        Ok(true)
    }

    fn check_available(&self) -> Result<(), VulkanError> {
        if self.is_available() {
            Ok(())
        } else {
            Err(VulkanError::UnavailableAfterCleanupFailure)
        }
    }

    // Lazily creates the cached painter; driver errors update terminal device state.
    fn with_painter<P, T>(
        &self,
        cache: &Mutex<Option<P>>,
        create: impl FnOnce(Arc<DeviceOwner>) -> Result<P, VulkanError>,
        render: impl FnOnce(&mut P) -> Result<T, VulkanError>,
    ) -> Result<T, VulkanError> {
        self.check_available()?;
        let mut cache = cache.lock().unwrap_or_else(PoisonError::into_inner);
        let result = match &mut *cache {
            Some(painter) => render(painter),
            None => create(Arc::clone(&self.scheduler.driver))
                .and_then(|painter| render(cache.insert(painter))),
        };
        self.scheduler.observe_result(result)
    }

    /// Dispatches an ordered vector scene with approximate f32 predicates; compiles, submits,
    /// waits and reads back synchronously. Call on a rendering worker.
    pub fn render_vector(
        &self,
        scene: &crate::vector_render::VectorScene,
    ) -> Result<CpuSurface, VulkanError> {
        self.with_painter(
            &self.vector,
            vector_compute::VectorComputePainter::new,
            |painter| painter.render(scene),
        )
    }

    /// GPU ICC vector readback on this Vulkan owner: LinearSamples converts linear RGB before its
    /// first encoding; QuantizedLayers keeps its layer ordering. Worker-only.
    #[cfg(target_os = "linux")]
    pub fn render_vector_gpu_icc(
        &self,
        scene: &crate::vector_render::VectorScene,
        output: &dma_buf::VulkanDmaBufIccOutput,
    ) -> Result<CpuSurface, VulkanError> {
        self.with_painter(
            &self.vector,
            vector_compute::VectorComputePainter::new,
            |painter| painter.render_icc(scene, output),
        )
    }

    /// Compiles and retains one shader pipeline before its first frame; may block, so run on a
    /// rendering worker. Submits no GPU work; failure preserves other prepared pipelines.
    pub fn prepare_shader(&self, kind: VulkanShaderKind) -> Result<(), VulkanError> {
        match kind {
            VulkanShaderKind::OrderedPaint => {
                self.with_painter(&self.compute, compute::ComputePainter::new, |_| Ok(()))
            }
            VulkanShaderKind::VectorFill => self.with_painter(
                &self.vector,
                vector_compute::VectorComputePainter::new,
                |_| Ok(()),
            ),
        }
    }

    /// Executes ordered overlapping replacement and source-over jobs in one serialized compute
    /// dispatch that waits for readback; run on a render worker. Results can differ from the CPU.
    pub fn render_painted(
        &self,
        dimensions: PixelDimensions,
        background: RgbaPixel,
        jobs: &[VulkanPaintJob],
    ) -> Result<CpuSurface, VulkanError> {
        self.with_painter(&self.compute, compute::ComputePainter::new, |painter| {
            painter.render(dimensions, background, jobs)
        })
    }

    /// Records on persistent workers and submits one batch without waiting for the GPU.
    /// Backpressure is explicit when all three slots are held by tickets.
    pub fn submit(
        &self,
        dimensions: PixelDimensions,
        background: RgbaPixel,
        jobs: &[VulkanFillJob],
    ) -> Result<VulkanTicket, VulkanError> {
        let result = self.prepare_frame(dimensions, background, jobs, false);
        self.scheduler.observe_result(result)
    }

    /// Blocking wrapper: waits for a frame slot, records and submits once, waits on one fence and
    /// returns CPU pixels. Use submit for backpressure; this cannot release caller-owned tickets.
    pub fn render(
        &self,
        dimensions: PixelDimensions,
        background: RgbaPixel,
        jobs: &[VulkanFillJob],
    ) -> Result<CpuSurface, VulkanError> {
        let result = self.prepare_frame(dimensions, background, jobs, true);
        self.scheduler.observe_result(result)?.wait()
    }

    fn prepare_frame(
        &self,
        dimensions: PixelDimensions,
        background: RgbaPixel,
        jobs: &[VulkanFillJob],
        blocking: bool,
    ) -> Result<VulkanTicket, VulkanError> {
        if dimensions.pixel_count() > MAX_SURFACE_PIXELS {
            return Err(SurfaceError::PixelLimitExceeded.into());
        }
        if jobs.len() > MAX_VULKAN_JOBS {
            return Err(VulkanError::TooManyJobs);
        }
        let clipped: Vec<VulkanFillJob> = jobs
            .iter()
            .filter_map(|job| {
                let rectangle = job.rectangle.intersection(dimensions.bounds())?;
                Some(VulkanFillJob { rectangle, ..*job })
            })
            .collect();
        for (index, job) in clipped.iter().enumerate() {
            if clipped[..index]
                .iter()
                .any(|prior| job.rectangle.intersection(prior.rectangle).is_some())
            {
                return Err(VulkanError::OverlappingJobs);
            }
        }
        let scheduler = &self.scheduler;
        let index = scheduler.acquire(blocking)?;
        let mut lease = FrameLease {
            scheduler: Arc::clone(scheduler),
            index,
            dimensions,
            buffer: None,
            pending: false,
        };
        // Serialize pool preparation while GPU work on other slots remains pending.
        let _preparation = scheduler
            .preparation
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.check_available()?;
        let buffer = scheduler.observe_result(lease.prepare_buffer())?;
        let active = (clipped.len() + 1).min(VULKAN_RECORD_WORKERS);
        let mut groups = vec![Vec::new(); active];
        for (position, job) in clipped.into_iter().enumerate() {
            groups[(position + 1) % active].push(job);
        }
        let mut issued = 0;
        let mut failure = None;
        for (worker, jobs) in groups.into_iter().enumerate() {
            let request = WorkerMessage::Record(RecordRequest {
                slot: index,
                buffer: Arc::clone(&buffer),
                dimensions,
                background: (worker == 0).then_some(background),
                jobs,
                final_barrier: worker + 1 == active,
            });
            if scheduler.workers.senders[worker].send(request).is_err() {
                failure = Some(VulkanError::WorkerPanic);
                scheduler.mark_unavailable();
                break;
            }
            issued += 1;
        }
        let mut commands = Vec::with_capacity(issued);
        for replies in &scheduler.workers.replies[..issued] {
            let reply = replies.records[index]
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .recv();
            match reply {
                Ok(Ok(command)) => commands.push(command),
                Ok(Err(error)) => {
                    scheduler.observe_error(&error);
                    failure.get_or_insert(error);
                }
                Err(_) => {
                    scheduler.mark_unavailable();
                    failure.get_or_insert(VulkanError::WorkerPanic);
                }
            }
        }
        if let Some(error) = failure {
            return Err(error);
        }
        let fence = lease.fence();
        // SAFETY: Exclusive slot ownership guarantees its previous work completed
        // and readback ended; no other host operation accesses this fence.
        let reset = unsafe { scheduler.driver.device.reset_fences(&[fence]) }
            .map_err(|error| driver_error("vkResetFences", error));
        scheduler.observe_result(reset)?;
        let submit = [vk::SubmitInfo::builder().command_buffers(&commands).build()];
        let submitted = {
            let queue = scheduler
                .driver
                .queue
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            self.check_available()?;
            lease.pending = true;
            // SAFETY: All worker recordings ended; queue mutex synchronizes host
            // submission and the lease retains every resource through completion.
            unsafe { scheduler.driver.device.queue_submit(*queue, &submit, fence) }
                .map_err(|error| driver_error("vkQueueSubmit", error))
        };
        if matches!(
            &submitted,
            Err(VulkanError::Driver {
                result: vk::Result::ERROR_DEVICE_LOST
                    | vk::Result::ERROR_OUT_OF_HOST_MEMORY
                    | vk::Result::ERROR_OUT_OF_DEVICE_MEMORY,
                ..
            })
        ) {
            // Allocation failures enqueue no work; loss qualifies destruction.
            // Other failures retain the uncertain lease for guarded retirement.
            lease.pending = false;
        }
        scheduler.observe_result(submitted)?;
        Ok(VulkanTicket { lease: Some(lease) })
    }
}

struct BufferOwner {
    driver: Arc<DeviceOwner>,
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    byte_count: vk::DeviceSize,
    coherent: bool,
    memory_flags: vk::MemoryPropertyFlags,
}

#[derive(Clone, Copy)]
enum BufferMemoryUsage {
    UploadStaging,
    Readback,
    DevicePreferred,
    HostFallback,
}

/// One reusable shader input owns its device buffer and optional host upload allocation; callers
/// serialize writes after the preceding fence. Only initialized word prefixes are copied.
struct UploadStorage {
    device: BufferOwner,
    staging: Option<BufferOwner>,
}

impl UploadStorage {
    fn new(driver: Arc<DeviceOwner>, bytes: u64) -> Result<Self, VulkanError> {
        Self::with_padding(driver, bytes, None)
    }

    #[cfg(target_os = "linux")]
    fn new_with_padding_limit(
        driver: Arc<DeviceOwner>,
        bytes: u64,
        maximum_padding: u64,
    ) -> Result<Self, VulkanError> {
        Self::with_padding(driver, bytes, Some(maximum_padding))
    }

    fn with_padding(
        driver: Arc<DeviceOwner>,
        bytes: u64,
        padding: Option<u64>,
    ) -> Result<Self, VulkanError> {
        let usage = vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST;
        let preferred = BufferMemoryUsage::DevicePreferred;
        let prepared = BufferOwner::allocate(Arc::clone(&driver), bytes, usage, padding, preferred)
            .and_then(|device| {
                let staging = if device.host_visible() {
                    None
                } else {
                    let usage = vk::BufferUsageFlags::TRANSFER_SRC;
                    let staging = BufferMemoryUsage::UploadStaging;
                    let driver = Arc::clone(&driver);
                    Some(BufferOwner::allocate(
                        driver, bytes, usage, padding, staging,
                    )?)
                };
                Ok(Self { device, staging })
            });
        prepared.or_else(|primary| {
            let device =
                BufferOwner::allocate_host_fallback(driver, bytes, usage, primary, padding)?;
            Ok(Self {
                device,
                staging: None,
            })
        })
    }

    fn host_buffer(&self) -> &BufferOwner {
        self.staging.as_ref().unwrap_or(&self.device)
    }

    fn write_words(&self, words: &[u32]) -> Result<u64, VulkanError> {
        self.write_word_chunks::<1>(std::iter::empty(), 0, words)
    }

    fn write_word_chunks<const WORDS: usize>(
        &self,
        chunks: impl ExactSizeIterator<Item = [u32; WORDS]>,
        prefix_words: usize,
        suffix: &[u32],
    ) -> Result<u64, VulkanError> {
        self.host_buffer()
            .write_word_chunks(chunks, prefix_words, suffix)?;
        Ok(((prefix_words + suffix.len()) * std::mem::size_of::<u32>()) as u64)
    }

    // Caller owns recording on this device and initializes the checked prefix by a successful
    // write; prior shader reads finish before replacement. One fence covers upload and dispatch.
    fn record_upload(&self, command: vk::CommandBuffer, bytes: u64) -> Result<(), VulkanError> {
        if bytes > self.device.byte_count
            || bytes > self.host_buffer().byte_count
            || bytes % std::mem::size_of::<u32>() as u64 != 0
        {
            return Err(SurfaceError::OutOfBounds.into());
        }
        self.host_buffer().require_host_visible()?;
        if bytes == 0 {
            return Ok(());
        }
        let barrier = |buffer: &BufferOwner, source, destination| {
            vk::BufferMemoryBarrier::builder()
                .buffer(buffer.buffer)
                .offset(0)
                .size(bytes)
                .src_access_mask(source)
                .dst_access_mask(destination)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .build()
        };
        let device = &self.device.driver.device;
        if let Some(staging) = &self.staging {
            let before = [
                barrier(
                    staging,
                    vk::AccessFlags::HOST_WRITE,
                    vk::AccessFlags::TRANSFER_READ,
                ),
                barrier(
                    &self.device,
                    vk::AccessFlags::SHADER_READ,
                    vk::AccessFlags::TRANSFER_WRITE,
                ),
            ];
            let regions = [vk::BufferCopy {
                src_offset: 0,
                dst_offset: 0,
                size: bytes,
            }];
            let after = [barrier(
                &self.device,
                vk::AccessFlags::TRANSFER_WRITE,
                vk::AccessFlags::SHADER_READ,
            )];
            // SAFETY: Nonaliasing dedicated buffers on this device, checked initialized aligned
            // extents and matching transfer usages; access masks match the stages.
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
                device.cmd_copy_buffer(command, staging.buffer, self.device.buffer, &regions);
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
        } else {
            let before = [barrier(
                &self.device,
                vk::AccessFlags::HOST_WRITE,
                vk::AccessFlags::SHADER_READ,
            )];
            // SAFETY: Direct storage is host-visible and flushed if noncoherent;
            // the checked written prefix becomes visible to this shader dispatch.
            unsafe {
                device.cmd_pipeline_barrier(
                    command,
                    vk::PipelineStageFlags::HOST,
                    vk::PipelineStageFlags::COMPUTE_SHADER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &before,
                    &[],
                );
            }
        }
        Ok(())
    }
}

/// The frame owner and recording workers retain this pair through fence completion and quarantine.
/// Allocations are dedicated and nonaliasing; only the host-visible member is mapped.
struct OutputStorage {
    render: BufferOwner,
    readback: Option<BufferOwner>,
    usage: vk::BufferUsageFlags,
}

impl OutputStorage {
    fn new(
        driver: Arc<DeviceOwner>,
        dimensions: PixelDimensions,
        usage: vk::BufferUsageFlags,
        readback_required: bool,
    ) -> Result<Self, VulkanError> {
        let bytes = dimensions.pixel_count() * RGBA_CHANNEL_COUNT as u64;
        let usage = usage | vk::BufferUsageFlags::TRANSFER_SRC;
        let preferred = BufferMemoryUsage::DevicePreferred;
        let prepared = BufferOwner::allocate(Arc::clone(&driver), bytes, usage, None, preferred)
            .and_then(|render| {
                let readback = if !readback_required || render.host_visible() {
                    None
                } else {
                    Some(Self::allocate_readback(&render)?)
                };
                Ok(Self {
                    render,
                    readback,
                    usage,
                })
            });
        prepared.or_else(|primary| Self::host_fallback(driver, bytes, usage, primary))
    }

    fn allocate_readback(render: &BufferOwner) -> Result<BufferOwner, VulkanError> {
        BufferOwner::allocate(
            Arc::clone(&render.driver),
            render.byte_count,
            vk::BufferUsageFlags::TRANSFER_DST,
            None,
            BufferMemoryUsage::Readback,
        )
    }

    fn host_fallback(
        driver: Arc<DeviceOwner>,
        bytes: u64,
        usage: vk::BufferUsageFlags,
        primary: VulkanError,
    ) -> Result<Self, VulkanError> {
        Ok(Self {
            render: BufferOwner::allocate_host_fallback(driver, bytes, usage, primary, None)?,
            readback: None,
            usage,
        })
    }

    // Only a completed, exclusively held output can add readback storage; GPU exports allocate no
    // staging. Out-of-device-memory permits one host-output replacement, preserving both failures.
    fn prepare_readback(&mut self) -> Result<(), VulkanError> {
        if self.readback.is_some() || self.render.host_visible() {
            return Ok(());
        }
        match Self::allocate_readback(&self.render) {
            Ok(readback) => self.readback = Some(readback),
            Err(primary) => {
                let driver = Arc::clone(&self.render.driver);
                *self = Self::host_fallback(driver, self.render.byte_count, self.usage, primary)?;
            }
        }
        Ok(())
    }

    fn host_buffer(&self) -> &BufferOwner {
        self.readback.as_ref().unwrap_or(&self.render)
    }

    fn readback(&self, dimensions: PixelDimensions) -> Result<CpuSurface, VulkanError> {
        self.host_buffer().readback(dimensions)
    }

    // Caller owns a recording command buffer on this device, initializes every active pixel first
    // and keeps the pair through its fence or quarantine. Only the initialized prefix is copied.
    fn record_readback(
        &self,
        command: vk::CommandBuffer,
        dimensions: PixelDimensions,
        source_stage: vk::PipelineStageFlags,
        source_access: vk::AccessFlags,
    ) -> Result<(), VulkanError> {
        self.host_buffer().require_host_visible()?;
        let bytes = dimensions.pixel_count() * RGBA_CHANNEL_COUNT as u64;
        if bytes == 0 || bytes > self.render.byte_count || bytes > self.host_buffer().byte_count {
            return Err(VulkanError::ComputeUnavailable(
                "readback exceeds initialized output capacity",
            ));
        }
        let barrier = |buffer: &BufferOwner, source, destination| {
            vk::BufferMemoryBarrier::builder()
                .buffer(buffer.buffer)
                .offset(0)
                .size(bytes)
                .src_access_mask(source)
                .dst_access_mask(destination)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .build()
        };
        let device = &self.render.driver.device;
        if let Some(readback) = &self.readback {
            let before = [
                barrier(&self.render, source_access, vk::AccessFlags::TRANSFER_READ),
                barrier(
                    readback,
                    vk::AccessFlags::TRANSFER_WRITE,
                    vk::AccessFlags::TRANSFER_WRITE,
                ),
            ];
            let regions = [vk::BufferCopy {
                src_offset: 0,
                dst_offset: 0,
                size: bytes,
            }];
            let after = [barrier(
                readback,
                vk::AccessFlags::TRANSFER_WRITE,
                vk::AccessFlags::HOST_READ,
            )];
            // SAFETY: Live nonaliasing allocations on the command's device, valid transfer usages,
            // checked bounds; host map/invalidate happens only after the fence completes.
            unsafe {
                device.cmd_pipeline_barrier(
                    command,
                    source_stage | vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &before,
                    &[],
                );
                device.cmd_copy_buffer(command, self.render.buffer, readback.buffer, &regions);
                device.cmd_pipeline_barrier(
                    command,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::HOST,
                    vk::DependencyFlags::empty(),
                    &[],
                    &after,
                    &[],
                );
            }
        } else {
            let after = [barrier(
                &self.render,
                source_access,
                vk::AccessFlags::HOST_READ,
            )];
            // SAFETY: Direct output is host-visible. Matching write/access stages
            // expose it to host reads qualified by the caller's retained fence.
            unsafe {
                device.cmd_pipeline_barrier(
                    command,
                    source_stage,
                    vk::PipelineStageFlags::HOST,
                    vk::DependencyFlags::empty(),
                    &[],
                    &after,
                    &[],
                );
            }
        }
        Ok(())
    }
}

fn select_memory_type(
    properties: &vk::PhysicalDeviceMemoryProperties,
    allowed: u32,
    required: vk::MemoryPropertyFlags,
    preferred: vk::MemoryPropertyFlags,
) -> Option<(u32, vk::MemoryPropertyFlags)> {
    let count = properties.memory_type_count as usize;
    let unsupported = vk::MemoryPropertyFlags::PROTECTED
        | vk::MemoryPropertyFlags::LAZILY_ALLOCATED
        | vk::MemoryPropertyFlags::DEVICE_COHERENT_AMD;
    let mut fallback = None;
    for (index, memory) in properties.memory_types.get(..count)?.iter().enumerate() {
        if allowed & (1u32 << index) == 0
            || !memory.property_flags.contains(required)
            || memory.property_flags.intersects(unsupported)
        {
            continue;
        }
        let candidate = (index as u32, memory.property_flags);
        if memory.property_flags.contains(preferred) {
            return Some(candidate);
        }
        fallback.get_or_insert(candidate);
    }
    fallback
}

fn select_buffer_memory_type(
    properties: &vk::PhysicalDeviceMemoryProperties,
    allowed: u32,
    usage: BufferMemoryUsage,
) -> Option<(u32, vk::MemoryPropertyFlags)> {
    let host = vk::MemoryPropertyFlags::HOST_VISIBLE;
    let coherent = vk::MemoryPropertyFlags::HOST_COHERENT;
    let cached = vk::MemoryPropertyFlags::HOST_CACHED;
    let local = vk::MemoryPropertyFlags::DEVICE_LOCAL;
    let choose =
        |allowed, required, preferred| select_memory_type(properties, allowed, required, preferred);
    let mask = |accept: &dyn Fn(vk::MemoryPropertyFlags) -> bool| {
        properties
            .memory_types
            .iter()
            .take(properties.memory_type_count as usize)
            .enumerate()
            .filter(|(_, memory)| accept(memory.property_flags))
            .fold(0u32, |mask, (index, _)| mask | (1u32 << index))
    };
    match usage {
        BufferMemoryUsage::Readback => {
            choose(allowed, host | cached, coherent).or_else(|| choose(allowed, host, coherent))
        }
        BufferMemoryUsage::UploadStaging => {
            let host_only = mask(&|flags| !flags.contains(local));
            choose(allowed & host_only, host, coherent).or_else(|| choose(allowed, host, coherent))
        }
        BufferMemoryUsage::HostFallback => {
            let host_only = mask(&|flags| !flags.contains(local));
            choose(allowed & host_only, host | cached, coherent)
                .or_else(|| choose(allowed & host_only, host, coherent))
                .or_else(|| choose(allowed, host | cached, coherent))
                .or_else(|| choose(allowed, host, coherent))
        }
        BufferMemoryUsage::DevicePreferred => {
            // Cached unified memory avoids staging; otherwise prefer unmappable local memory over a
            // host-visible aperture, with host-only storage as last resort.
            let device_only = mask(&|flags| flags.contains(local) && !flags.contains(host));
            choose(allowed, local | host | cached, coherent)
                .or_else(|| {
                    choose(
                        allowed & device_only,
                        local,
                        vk::MemoryPropertyFlags::empty(),
                    )
                })
                .or_else(|| choose(allowed, local, coherent))
                .or_else(|| choose(allowed, host | cached, coherent))
                .or_else(|| choose(allowed, host, coherent))
        }
    }
}

impl BufferOwner {
    // Only pre-submission allocation exhaustion permits a retry; no submitted work is replayed, and
    // both errors stay owned if the host allocation also fails.
    fn allocate_host_fallback(
        driver: Arc<DeviceOwner>,
        bytes: u64,
        usage: vk::BufferUsageFlags,
        primary: VulkanError,
        padding: Option<u64>,
    ) -> Result<Self, VulkanError> {
        if !matches!(
            primary,
            VulkanError::Driver {
                result: vk::Result::ERROR_OUT_OF_DEVICE_MEMORY,
                ..
            }
        ) {
            return Err(primary);
        }
        Self::allocate(
            driver,
            bytes,
            usage,
            padding,
            BufferMemoryUsage::HostFallback,
        )
        .map_err(|fallback| VulkanError::TransferStorageFallbackFailed {
            primary: Box::new(primary),
            fallback: Box::new(fallback),
        })
    }

    fn allocate(
        driver: Arc<DeviceOwner>,
        byte_count: u64,
        usage: vk::BufferUsageFlags,
        maximum_padding: Option<u64>,
        memory_usage: BufferMemoryUsage,
    ) -> Result<Self, VulkanError> {
        if byte_count == 0 || byte_count > MAX_SURFACE_PIXELS * RGBA_CHANNEL_COUNT as u64 {
            return Err(SurfaceError::PixelLimitExceeded.into());
        }
        let create = vk::BufferCreateInfo::builder()
            .size(byte_count)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        // SAFETY: Bounded nonzero size and valid device; builder remains alive.
        let buffer = unsafe { driver.device.create_buffer(&create, None) }
            .map_err(|error| driver_error("vkCreateBuffer", error))?;
        let mut owner = Self {
            driver,
            buffer,
            memory: vk::DeviceMemory::null(),
            byte_count,
            coherent: false,
            memory_flags: vk::MemoryPropertyFlags::empty(),
        };
        // SAFETY: Buffer and physical device belong to live retained driver handles.
        let requirements = unsafe { owner.driver.device.get_buffer_memory_requirements(buffer) };
        if requirements.size < byte_count
            || requirements.alignment == 0
            || !requirements.alignment.is_power_of_two()
        {
            return Err(VulkanError::ComputeUnavailable(
                "buffer memory requirements",
            ));
        }
        if maximum_padding.is_some_and(|padding| requirements.size - byte_count > padding) {
            return Err(VulkanError::ComputeUnavailable(
                "buffer padded memory requirements",
            ));
        }
        // SAFETY: This physical device belongs to the retained live instance.
        let properties = unsafe {
            owner
                .driver
                .instance_owner
                .instance
                .get_physical_device_memory_properties(owner.driver.physical_device)
        };
        let (memory_type, flags) =
            select_buffer_memory_type(&properties, requirements.memory_type_bits, memory_usage)
                .ok_or(VulkanError::NoHostVisibleMemory)?;
        owner.coherent = flags.contains(vk::MemoryPropertyFlags::HOST_COHERENT);
        owner.memory_flags = flags;
        let allocate = vk::MemoryAllocateInfo::builder()
            .allocation_size(requirements.size)
            .memory_type_index(memory_type);
        // SAFETY: Compatible memory type and required allocation size were obtained from Vulkan.
        owner.memory = unsafe { owner.driver.device.allocate_memory(&allocate, None) }
            .map_err(|error| driver_error("vkAllocateMemory", error))?;
        // SAFETY: Zero offset meets buffer alignment and allocation meets its requirements.
        unsafe {
            owner
                .driver
                .device
                .bind_buffer_memory(buffer, owner.memory, 0)
        }
        .map_err(|error| driver_error("vkBindBufferMemory", error))?;
        Ok(owner)
    }

    fn host_visible(&self) -> bool {
        self.memory_flags
            .contains(vk::MemoryPropertyFlags::HOST_VISIBLE)
    }

    fn require_host_visible(&self) -> Result<(), VulkanError> {
        if self.host_visible() {
            Ok(())
        } else {
            Err(VulkanError::NoHostVisibleMemory)
        }
    }

    fn map(&self) -> Result<Mapping<'_>, VulkanError> {
        self.require_host_visible()?;
        // SAFETY: Caller serializes host access after prior GPU completion. The entire dedicated
        // allocation is mapped so noncoherent atom expansion stays inside the mapping.
        let pointer = unsafe {
            self.driver.device.map_memory(
                self.memory,
                0,
                vk::WHOLE_SIZE,
                vk::MemoryMapFlags::empty(),
            )
        }
        .map_err(|error| driver_error("vkMapMemory", error))?;
        let mapping = Mapping {
            buffer: self,
            pointer: pointer.cast::<u8>(),
        };
        if pointer.is_null() {
            return Err(VulkanError::NullMapping);
        }
        Ok(mapping)
    }

    fn whole_range(&self) -> [vk::MappedMemoryRange; 1] {
        [vk::MappedMemoryRange::builder()
            .memory(self.memory)
            .offset(0)
            .size(vk::WHOLE_SIZE)
            .build()]
    }

    /// Uploads fixed word records, zeroed prefix padding and one borrowed suffix through a single
    /// mapping; the suffix is one contiguous copy with no frame-sized host allocation.
    fn write_word_chunks<const WORDS: usize>(
        &self,
        chunks: impl ExactSizeIterator<Item = [u32; WORDS]>,
        prefix_words: usize,
        suffix: &[u32],
    ) -> Result<(), VulkanError> {
        let word_bytes = std::mem::size_of::<u32>();
        let record_words = chunks.len() * WORDS;
        let byte_count = (prefix_words + suffix.len()) * word_bytes;
        if record_words > prefix_words || byte_count as u64 > self.byte_count {
            return Err(SurfaceError::OutOfBounds.into());
        }
        if byte_count == 0 {
            return Ok(());
        }
        let mapping = self.map()?;
        for (index, words) in chunks.enumerate() {
            // SAFETY: Checked record/prefix lengths bound every destination; the initialized local
            // array has contiguous native words, so byte copying needs no mapped u32 alignment.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    words.as_ptr().cast::<u8>(),
                    mapping.pointer.add(index * WORDS * word_bytes),
                    WORDS * word_bytes,
                );
            }
        }
        // SAFETY: Checked prefix and suffix extents cover these disjoint mapped ranges; padding is
        // initialized before submission and suffix words are separate CPU storage.
        unsafe {
            std::ptr::write_bytes(
                mapping.pointer.add(record_words * word_bytes),
                0,
                (prefix_words - record_words) * word_bytes,
            );
            std::ptr::copy_nonoverlapping(
                suffix.as_ptr().cast::<u8>(),
                mapping.pointer.add(prefix_words * word_bytes),
                suffix.len() * word_bytes,
            );
        }
        if !self.coherent {
            // SAFETY: Host writes finished inside the retained whole-allocation mapping and GPU
            // use is excluded; offset zero and allocation end satisfy noncoherent atom alignment.
            unsafe {
                self.driver
                    .device
                    .flush_mapped_memory_ranges(&self.whole_range())
            }
            .map_err(|error| driver_error("vkFlushMappedMemoryRanges", error))?;
        }
        Ok(())
    }

    fn readback(&self, dimensions: PixelDimensions) -> Result<CpuSurface, VulkanError> {
        let read_count = dimensions.pixel_count() * RGBA_CHANNEL_COUNT as u64;
        if read_count == 0 || read_count > self.byte_count {
            return Err(SurfaceError::OutOfBounds.into());
        }
        // The caller qualified the writing fence; this allocation remains owned while mapped.
        let mapping = self.map()?;
        if !self.coherent {
            // SAFETY: The completed GPU-to-host barrier and fence precede this invalidation; offset
            // zero and the mapped allocation end satisfy atom alignment; no concurrent uses.
            unsafe {
                self.driver
                    .device
                    .invalidate_mapped_memory_ranges(&self.whole_range())
            }
            .map_err(|error| driver_error("vkInvalidateMappedMemoryRanges", error))?;
        }
        // SAFETY: Nonnull mapped memory contains read_count initialized bytes; the
        // barrier/fences completed and no concurrent jobs can write this buffer.
        let bytes = unsafe { std::slice::from_raw_parts(mapping.pointer, read_count as usize) };
        let pixels = bytes
            .chunks_exact(RGBA_CHANNEL_COUNT)
            .map(|channels| RgbaPixel::new(channels[0], channels[1], channels[2], channels[3]))
            .collect();
        Ok(CpuSurface::from_pixels(dimensions, pixels)?)
    }
}

impl Drop for BufferOwner {
    fn drop(&mut self) {
        // SAFETY: Workers retain this owner and are joined/drained before its last
        // Arc drops. Buffer destruction precedes freeing its bound memory.
        unsafe {
            self.driver.device.destroy_buffer(self.buffer, None);
            if self.memory != vk::DeviceMemory::null() {
                self.driver.device.free_memory(self.memory, None);
            }
        }
    }
}

struct Mapping<'a> {
    buffer: &'a BufferOwner,
    pointer: *mut u8,
}

impl Drop for Mapping<'_> {
    fn drop(&mut self) {
        // SAFETY: This guard exists only after successful mapping and owns unmapping.
        unsafe { self.buffer.driver.device.unmap_memory(self.buffer.memory) };
    }
}

struct FenceOwner {
    driver: Arc<DeviceOwner>,
    fence: vk::Fence,
}

impl Drop for FenceOwner {
    fn drop(&mut self) {
        // SAFETY: Slot ownership keeps the fence alive through completion or
        // quarantines the whole scheduler when completion cannot be confirmed.
        unsafe { self.driver.device.destroy_fence(self.fence, None) };
    }
}

struct FrameSlot {
    buffer: Option<Arc<OutputStorage>>,
    fence: FenceOwner,
    busy: bool,
}

struct FrameScheduler {
    driver: Arc<DeviceOwner>,
    workers: WorkerPool,
    slots: Mutex<Vec<FrameSlot>>,
    available: Condvar,
    preparation: Mutex<()>,
}

impl FrameScheduler {
    fn new(driver: Arc<DeviceOwner>) -> Result<Self, VulkanError> {
        let mut slots = Vec::new();
        for _ in 0..VULKAN_FRAMES_IN_FLIGHT {
            // SAFETY: Valid live device and default unsignaled fence creation.
            let fence = unsafe {
                driver
                    .device
                    .create_fence(&vk::FenceCreateInfo::default(), None)
            }
            .map_err(|error| driver_error("vkCreateFence", error))?;
            slots.push(FrameSlot {
                buffer: None,
                fence: FenceOwner {
                    driver: Arc::clone(&driver),
                    fence,
                },
                busy: false,
            });
        }
        let workers = WorkerPool::new(&driver)?;
        Ok(Self {
            driver,
            workers,
            slots: Mutex::new(slots),
            available: Condvar::new(),
            preparation: Mutex::new(()),
        })
    }

    fn slots(&self) -> std::sync::MutexGuard<'_, Vec<FrameSlot>> {
        self.slots.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn acquire(&self, blocking: bool) -> Result<usize, VulkanError> {
        let mut slots = self.slots();
        loop {
            if self.driver.unavailable.load(Ordering::Acquire) {
                return Err(VulkanError::UnavailableAfterCleanupFailure);
            }
            if let Some(index) = slots.iter().position(|slot| !slot.busy) {
                slots[index].busy = true;
                return Ok(index);
            }
            if !blocking {
                return Err(VulkanError::Backpressure);
            }
            slots = self
                .available
                .wait(slots)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn observe_error(&self, error: &VulkanError) {
        match error {
            VulkanError::TransferStorageFallbackFailed { primary, fallback } => {
                self.observe_error(primary);
                self.observe_error(fallback);
            }
            VulkanError::Driver {
                result: vk::Result::ERROR_DEVICE_LOST,
                ..
            } => self.mark_unavailable(),
            _ => self.notify_if_unavailable(),
        }
    }

    fn observe_result<T>(&self, result: Result<T, VulkanError>) -> Result<T, VulkanError> {
        match &result {
            Err(error) => self.observe_error(error),
            Ok(_) => self.notify_if_unavailable(),
        }
        result
    }

    fn mark_unavailable(&self) {
        self.driver.unavailable.store(true, Ordering::Release);
        self.notify_if_unavailable();
    }

    fn notify_if_unavailable(&self) {
        if self.driver.unavailable.load(Ordering::Acquire) {
            // The waiter checks terminal state while owning slots. Taking that
            // same mutex closes the check-to-wait window before notification.
            let _slots = self.slots();
            self.available.notify_all();
        }
    }

    fn release(&self, index: usize) {
        // Clear worker references before slot reuse. Freed storage invalidates recorded
        // buffers; resetting them on next use is valid after qualified completion.
        for (sender, replies) in self.workers.senders.iter().zip(&self.workers.replies) {
            let acknowledged = sender.send(WorkerMessage::Release { slot: index }).is_ok()
                && replies.released[index]
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .recv()
                    .is_ok();
            if !acknowledged {
                self.driver.unavailable.store(true, Ordering::Release);
            }
            // FIFO release acknowledgement follows every record reply for this
            // exclusive slot. Retire a reply abandoned by an early return before reuse.
            match replies.records[index]
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .try_recv()
            {
                Ok(Err(error)) => self.observe_error(&error),
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.driver.unavailable.store(true, Ordering::Release);
                }
                _ => {}
            }
        }
        let mut slots = self.slots();
        slots[index].busy = false;
        self.available.notify_all();
    }
}

impl Drop for FrameScheduler {
    fn drop(&mut self) {
        // Last ownership excludes tickets/preparation; join workers before cache teardown.
        self.workers.shutdown();
    }
}

struct FrameLease {
    scheduler: Arc<FrameScheduler>,
    index: usize,
    dimensions: PixelDimensions,
    buffer: Option<Arc<OutputStorage>>,
    pending: bool,
}

impl FrameLease {
    fn prepare_buffer(&mut self) -> Result<Arc<OutputStorage>, VulkanError> {
        let required = self.dimensions.pixel_count() * RGBA_CHANNEL_COUNT as u64;
        let mut slots = self.scheduler.slots();
        let slot = &mut slots[self.index];
        let reusable = slot
            .buffer
            .as_ref()
            .is_some_and(|buffer| buffer.render.byte_count >= required);
        if !reusable {
            // Completion/readback/release acknowledgments permit freeing old storage before growth.
            slot.buffer = None;
            slot.buffer = Some(Arc::new(OutputStorage::new(
                Arc::clone(&self.scheduler.driver),
                self.dimensions,
                vk::BufferUsageFlags::TRANSFER_DST,
                true,
            )?));
        }
        let buffer = Arc::clone(slot.buffer.as_ref().expect("prepared frame buffer"));
        self.buffer = Some(Arc::clone(&buffer));
        Ok(buffer)
    }

    fn fence(&self) -> vk::Fence {
        self.scheduler.slots()[self.index].fence.fence
    }

    fn wait(&mut self) -> Result<(), VulkanError> {
        // SAFETY: Lease exclusively owns this submitted fence; it is neither
        // reset nor destroyed while retained, and waiting does not access queues.
        let result = unsafe {
            self.scheduler.driver.device.wait_for_fences(
                &[self.fence()],
                true,
                VULKAN_FENCE_TIMEOUT_NS,
            )
        };
        // Device loss qualifies destruction, never successful pixels. Preserve
        // the original failure while preventing a duplicate wait during Drop.
        if matches!(result, Ok(()) | Err(vk::Result::ERROR_DEVICE_LOST)) {
            self.pending = false;
        }
        self.scheduler
            .observe_result(result.map_err(|error| driver_error("vkWaitForFences", error)))
    }
}

impl Drop for FrameLease {
    fn drop(&mut self) {
        if self.pending {
            let _ = self.wait();
        }
        if self.pending {
            let queue = self
                .scheduler
                .driver
                .queue
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            // SAFETY: Queue mutex synchronizes the device drain. Every buffer,
            // pool and fence stays owned until successful drain or quarantine.
            let drained = unsafe { self.scheduler.driver.device.device_wait_idle() };
            drop(queue);
            self.scheduler
                .observe_result(drained.map_err(|error| driver_error("vkDeviceWaitIdle", error)))
                .ok();
            if !matches!(drained, Ok(()) | Err(vk::Result::ERROR_DEVICE_LOST)) {
                self.scheduler.mark_unavailable();
                // Quarantine retains pools/buffers/fences/device/loader until process exit.
                std::mem::forget(Arc::clone(&self.scheduler));
                return;
            }
        }
        self.scheduler.release(self.index);
    }
}

/// Outstanding frame lease retaining workers, buffers, device and loader. Dropping a pending ticket
/// can block draining GPU work, so keep it off the UI thread; held tickets consume slots.
pub struct VulkanTicket {
    lease: Option<FrameLease>,
}

impl VulkanTicket {
    /// Queries one fence without waiting; if ready, copies pixels and releases the slot. Calling
    /// again after a returned frame yields TicketCompleted.
    pub fn try_complete(&mut self) -> Result<Option<CpuSurface>, VulkanError> {
        if !self.poll_ready()? {
            return Ok(None);
        }
        self.finish().map(Some)
    }

    /// Polls completion and releases a ready frame without CPU mapping; false retains the
    /// unfinished ticket, true consumes it. Slot release can take time; no GPU work is cancelled.
    pub fn try_discard(&mut self) -> Result<bool, VulkanError> {
        if !self.poll_ready()? {
            return Ok(false);
        }
        self.lease.take();
        Ok(true)
    }

    /// Wait on this frame's fence and release its slot without CPU readback.
    /// Driver failure follows the same draining/retirement policy as wait.
    pub fn discard(mut self) -> Result<(), VulkanError> {
        self.lease_mut()?.wait()?;
        self.lease.take();
        Ok(())
    }

    /// Wait for one frame fence, perform owned CPU readback and release the slot.
    /// Driver timeout/error cleanup may take longer than the normal fence budget.
    pub fn wait(mut self) -> Result<CpuSurface, VulkanError> {
        self.lease_mut()?.wait()?;
        self.finish()
    }

    fn lease_mut(&mut self) -> Result<&mut FrameLease, VulkanError> {
        self.lease.as_mut().ok_or(VulkanError::TicketCompleted)
    }

    fn poll_ready(&mut self) -> Result<bool, VulkanError> {
        let lease = self.lease_mut()?;
        if lease.scheduler.driver.unavailable.load(Ordering::Acquire) {
            return Err(VulkanError::UnavailableAfterCleanupFailure);
        }
        // SAFETY: Exclusive lease ownership prevents concurrent fence reset/drop.
        let ready = unsafe {
            lease
                .scheduler
                .driver
                .device
                .get_fence_status(lease.fence())
        }
        .map_err(|error| driver_error("vkGetFenceStatus", error));
        let ready = lease.scheduler.observe_result(ready)?;
        if ready {
            lease.pending = false;
        }
        Ok(ready)
    }

    fn finish(&mut self) -> Result<CpuSurface, VulkanError> {
        let lease = self.lease.take().ok_or(VulkanError::TicketCompleted)?;
        if lease.scheduler.driver.unavailable.load(Ordering::Acquire) {
            return Err(VulkanError::UnavailableAfterCleanupFailure);
        }
        let buffer = lease.buffer.as_ref().expect("submitted frame buffer");
        lease
            .scheduler
            .observe_result(buffer.readback(lease.dimensions))
    }
}

struct RecordRequest {
    slot: usize,
    buffer: Arc<OutputStorage>,
    dimensions: PixelDimensions,
    background: Option<RgbaPixel>,
    jobs: Vec<VulkanFillJob>,
    final_barrier: bool,
}

enum WorkerMessage {
    Record(RecordRequest),
    Release { slot: usize },
    Stop,
}

type RecordReply = Result<vk::CommandBuffer, VulkanError>;

// Each worker has separate record/release lanes per exclusive frame slot; the owning lease drains
// them before releasing the slot.
struct WorkerReplies {
    records: [Mutex<mpsc::Receiver<RecordReply>>; VULKAN_FRAMES_IN_FLIGHT],
    released: [Mutex<mpsc::Receiver<()>>; VULKAN_FRAMES_IN_FLIGHT],
}

struct WorkerPool {
    senders: Vec<mpsc::SyncSender<WorkerMessage>>,
    replies: Vec<WorkerReplies>,
    handles: Mutex<Vec<JoinHandle<()>>>,
}

fn reply_lanes<T>() -> (
    Vec<mpsc::SyncSender<T>>,
    [Mutex<mpsc::Receiver<T>>; VULKAN_FRAMES_IN_FLIGHT],
) {
    let mut senders = Vec::with_capacity(VULKAN_FRAMES_IN_FLIGHT);
    let receivers = std::array::from_fn(|_| {
        let (sender, receiver) = mpsc::sync_channel(1);
        senders.push(sender);
        Mutex::new(receiver)
    });
    (senders, receivers)
}

impl WorkerPool {
    fn new(driver: &Arc<DeviceOwner>) -> Result<Self, VulkanError> {
        let mut pool = Self {
            senders: Vec::new(),
            replies: Vec::new(),
            handles: Mutex::new(Vec::new()),
        };
        for _ in 0..VULKAN_RECORD_WORKERS {
            let (sender, receiver) = mpsc::sync_channel(VULKAN_FRAMES_IN_FLIGHT);
            let (ready, initialized) = mpsc::sync_channel(1);
            let (records, record_receivers) = reply_lanes();
            let (released, release_receivers) = reply_lanes();
            let driver = Arc::clone(driver);
            let worker = thread::Builder::new()
                .name("hex-toolkit-vulkan-record".into())
                .spawn(move || worker_loop(driver, receiver, ready, records, released))
                .map_err(VulkanError::WorkerSpawn)?;
            pool.senders.push(sender);
            pool.replies.push(WorkerReplies {
                records: record_receivers,
                released: release_receivers,
            });
            pool.handles
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner)
                .push(worker);
            initialized.recv().map_err(|_| VulkanError::WorkerPanic)??;
        }
        Ok(pool)
    }

    fn shutdown(&self) {
        for sender in &self.senders {
            let _ = sender.send(WorkerMessage::Stop);
        }
        let handles = {
            let mut handles = self.handles.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut *handles)
        };
        for handle in handles {
            let _ = handle.join();
        }
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct WorkerCommands {
    driver: Arc<DeviceOwner>,
    pool: vk::CommandPool,
    commands: Vec<vk::CommandBuffer>,
    recorded: [bool; VULKAN_FRAMES_IN_FLIGHT],
    buffers: Vec<Option<Arc<OutputStorage>>>,
}

impl WorkerCommands {
    fn new(driver: Arc<DeviceOwner>) -> Result<Self, VulkanError> {
        let create = vk::CommandPoolCreateInfo::builder()
            .queue_family_index(driver.queue_family)
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
        // SAFETY: This persistent worker exclusively creates/accesses its own pool.
        let pool = unsafe { driver.device.create_command_pool(&create, None) }
            .map_err(|error| driver_error("vkCreateCommandPool", error))?;
        let mut owner = Self {
            driver,
            pool,
            commands: Vec::new(),
            recorded: [false; VULKAN_FRAMES_IN_FLIGHT],
            buffers: vec![None; VULKAN_FRAMES_IN_FLIGHT],
        };
        let allocate = vk::CommandBufferAllocateInfo::builder()
            .command_pool(pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(VULKAN_FRAMES_IN_FLIGHT as u32);
        // SAFETY: Worker exclusively owns the pool and requests one primary buffer per slot.
        owner.commands = unsafe { owner.driver.device.allocate_command_buffers(&allocate) }
            .map_err(|error| driver_error("vkAllocateCommandBuffers", error))?;
        Ok(owner)
    }

    fn record(&mut self, request: &RecordRequest) -> RecordReply {
        let command = self.commands[request.slot];
        let reused = self.recorded[request.slot];
        if reused {
            // SAFETY: Slot release follows frame completion and CPU readback; only
            // this worker accesses the pool, and this slot's buffer is not pending.
            unsafe {
                self.driver
                    .device
                    .reset_command_buffer(command, vk::CommandBufferResetFlags::empty())
            }
            .map_err(|error| driver_error("vkResetCommandBuffer", error))?;
        }
        self.buffers[request.slot] = Some(Arc::clone(&request.buffer));
        self.recorded[request.slot] = true;
        let begin = vk::CommandBufferBeginInfo::builder()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        // SAFETY: Newly allocated or completed/reset buffer, exclusively owned by this worker.
        unsafe { self.driver.device.begin_command_buffer(command, &begin) }
            .map_err(|error| driver_error("vkBeginCommandBuffer", error))?;
        if let Some(background) = request.background {
            // Preserve write-after-write ordering when a completed buffer is reused.
            self.barrier(
                command,
                &request.buffer.render,
                vk::AccessFlags::TRANSFER_WRITE,
                vk::AccessFlags::TRANSFER_WRITE,
                vk::PipelineStageFlags::TRANSFER,
            );
            let active_bytes = request.dimensions.pixel_count() * RGBA_CHANNEL_COUNT as u64;
            let data = pixel_word(background);
            // SAFETY: The bounded whole-frame prefix is initialized in one aligned
            // transfer; active byte count does not exceed retained buffer capacity.
            unsafe {
                self.driver.device.cmd_fill_buffer(
                    command,
                    request.buffer.render.buffer,
                    0,
                    active_bytes,
                    data,
                )
            };
            // Submission order places this command buffer first; this dependency
            // makes its background write happen before all later transfer fills.
            self.barrier(
                command,
                &request.buffer.render,
                vk::AccessFlags::TRANSFER_WRITE,
                vk::AccessFlags::TRANSFER_WRITE,
                vk::PipelineStageFlags::TRANSFER,
            );
        }
        for job in &request.jobs {
            let data = pixel_word(job.pixel);
            if job.rectangle.width() == request.dimensions.width() {
                let offset = job.rectangle.y() as u64
                    * u64::from(request.dimensions.width())
                    * RGBA_CHANNEL_COUNT as u64;
                let bytes = u64::from(job.rectangle.height())
                    * u64::from(request.dimensions.width())
                    * RGBA_CHANNEL_COUNT as u64;
                // SAFETY: Clipping makes a full-width rectangle a contiguous,
                // four-byte-aligned interval entirely inside the owned buffer.
                unsafe {
                    self.driver.device.cmd_fill_buffer(
                        command,
                        request.buffer.render.buffer,
                        offset,
                        bytes,
                        data,
                    )
                };
                continue;
            }
            for row in job.rectangle.y()..job.rectangle.bottom() {
                let offset = (row as u64 * u64::from(request.dimensions.width())
                    + job.rectangle.x() as u64)
                    * RGBA_CHANNEL_COUNT as u64;
                let size = u64::from(job.rectangle.width()) * RGBA_CHANNEL_COUNT as u64;
                // SAFETY: Clipped nonempty rows are in the initialized buffer prefix,
                // four-byte aligned, and this worker alone records its command buffer.
                unsafe {
                    self.driver.device.cmd_fill_buffer(
                        command,
                        request.buffer.render.buffer,
                        offset,
                        size,
                        data,
                    )
                };
            }
        }
        if request.final_barrier {
            request.buffer.record_readback(
                command,
                request.dimensions,
                vk::PipelineStageFlags::TRANSFER,
                vk::AccessFlags::TRANSFER_WRITE,
            )?;
        }
        // SAFETY: Recording began successfully; resource lifetimes remain retained.
        unsafe { self.driver.device.end_command_buffer(command) }
            .map_err(|error| driver_error("vkEndCommandBuffer", error))?;
        Ok(command)
    }

    fn barrier(
        &self,
        command: vk::CommandBuffer,
        buffer: &BufferOwner,
        source: vk::AccessFlags,
        destination: vk::AccessFlags,
        destination_stage: vk::PipelineStageFlags,
    ) {
        let barriers = [vk::BufferMemoryBarrier::builder()
            .buffer(buffer.buffer)
            .offset(0)
            .size(buffer.byte_count)
            .src_access_mask(source)
            .dst_access_mask(destination)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .build()];
        // SAFETY: Live owned buffer, access masks match transfer/host stages,
        // and no ownership transfer is performed. Caller owns command recording.
        unsafe {
            self.driver.device.cmd_pipeline_barrier(
                command,
                vk::PipelineStageFlags::TRANSFER,
                destination_stage,
                vk::DependencyFlags::empty(),
                &[],
                &barriers,
                &[],
            )
        };
    }
}

impl Drop for WorkerCommands {
    fn drop(&mut self) {
        if self.buffers.iter().any(Option::is_some) {
            let queue = self
                .driver
                .queue
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            // SAFETY: On exceptional worker exit, buffer references retain any
            // potentially pending resources; queue mutex serializes device drain.
            let drained = unsafe { self.driver.device.device_wait_idle() };
            drop(queue);
            if !matches!(drained, Ok(()) | Err(vk::Result::ERROR_DEVICE_LOST)) {
                self.driver.unavailable.store(true, Ordering::Release);
                for buffer in self.buffers.iter().flatten() {
                    std::mem::forget(Arc::clone(buffer));
                }
                std::mem::forget(Arc::clone(&self.driver));
                // Unknown pending execution retains this raw pool and all dependencies.
                return;
            }
        }
        // SAFETY: Normal shutdown cleared completed slot references; exceptional
        // shutdown drained work or observed device loss before pool destruction.
        unsafe { self.driver.device.destroy_command_pool(self.pool, None) };
    }
}

fn pixel_word(pixel: RgbaPixel) -> u32 {
    u32::from_ne_bytes([pixel.red, pixel.green, pixel.blue, pixel.alpha])
}

fn worker_loop(
    driver: Arc<DeviceOwner>,
    receiver: mpsc::Receiver<WorkerMessage>,
    ready: mpsc::SyncSender<Result<(), VulkanError>>,
    records: Vec<mpsc::SyncSender<RecordReply>>,
    released: Vec<mpsc::SyncSender<()>>,
) {
    let mut commands = match WorkerCommands::new(driver) {
        Ok(commands) => commands,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    if ready.send(Ok(())).is_err() {
        return;
    }
    while let Ok(message) = receiver.recv() {
        match message {
            WorkerMessage::Record(request) => {
                let result = commands.record(&request);
                if records[request.slot].send(result).is_err() {
                    break;
                }
            }
            WorkerMessage::Release { slot } => {
                commands.buffers[slot] = None;
                if released[slot].send(()).is_err() {
                    break;
                }
            }
            WorkerMessage::Stop => break,
        }
    }
}
