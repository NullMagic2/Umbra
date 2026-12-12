//! Module: hex_toolkit.vulkan.dma_buf
//! Purpose: Export completed vector pixels in owned Linux DMA_BUF image payloads.
//! Created: 2026-10-06
//! Architecture: The renderer's exact device produces one-plane linear modifier images; this
//! module owns capability admission, dedicated memory, FDs and image leases. Export is separate
//! from server import, consumption, presentation and scanout.
//! Reference: docs.vulkan.org refpages VK_EXT_image_drm_format_modifier, vkGetMemoryFdKHR.

use super::presentation::color::{MAX_NATIVE_ICC_CURVE_WORK, PackedIccOutput};
use super::presentation::{NativeIccOutputInfo, PresentationError};
use super::{DeviceOwner, VulkanError, VulkanInfo, VulkanRenderer};
use crate::geometry::PixelDimensions;
use crate::icc::IccProfile;
use crate::surface::RGBA_CHANNEL_COUNT;
use crate::vector_render::VectorScene;
use ash::{
    extensions::{ext::ImageDrmFormatModifier, khr::ExternalMemoryFd},
    vk,
};
use std::ffi::CStr;
use std::fmt;
use std::os::fd::{AsFd, BorrowedFd, FromRawFd, OwnedFd};
use std::sync::mpsc::{self, Sender};
use std::sync::{
    Arc, Mutex, PoisonError,
    atomic::{AtomicUsize, Ordering},
};

/// Maximum simultaneously retained local export images; FD duplicates are not counted.
pub const MAX_VULKAN_DMA_BUF_FRAMES: usize = 3;
/// Maximum driver allocation padding beyond the bounded ICC profile payload.
pub const MAX_VULKAN_DMA_BUF_ICC_PADDING_BYTES: u64 = 1024 * 1024;
/// Explicit Linux linear modifier; plain Vulkan linear tiling is not substituted.
pub const VULKAN_DMA_BUF_LINEAR_MODIFIER: u64 = 0;
/// Linux ABGR8888 fourcc: little-endian memory bytes are R, G, B, A.
pub const VULKAN_DMA_BUF_ABGR8888: u32 = u32::from_le_bytes(*b"AB24");
/// Linux ARGB8888 fourcc: little-endian memory bytes are B, G, R, A.
pub const VULKAN_DMA_BUF_ARGB8888: u32 = u32::from_le_bytes(*b"AR24");

const EXPORT_USAGE: vk::ImageUsageFlags = vk::ImageUsageFlags::from_raw(
    vk::ImageUsageFlags::TRANSFER_DST.as_raw() | vk::ImageUsageFlags::SAMPLED.as_raw(),
);
const REQUIRED_FORMAT_FEATURES: vk::FormatFeatureFlags = vk::FormatFeatureFlags::from_raw(
    vk::FormatFeatureFlags::TRANSFER_DST.as_raw() | vk::FormatFeatureFlags::SAMPLED_IMAGE.as_raw(),
);
const HANDLE: vk::ExternalMemoryHandleTypeFlags = vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT;
const EXPORT_EXTENSIONS: [&CStr; 5] = [
    c"VK_KHR_external_memory_fd",
    c"VK_EXT_external_memory_dma_buf",
    c"VK_EXT_image_drm_format_modifier",
    c"VK_KHR_image_format_list",
    c"VK_EXT_queue_family_foreign",
];
const INSTANCE_FUNCTIONS: [&CStr; 2] = [
    c"vkGetPhysicalDeviceFormatProperties2",
    c"vkGetPhysicalDeviceImageFormatProperties2",
];
const DEVICE_FUNCTIONS: [&CStr; 3] = [
    c"vkGetImageMemoryRequirements2",
    c"vkGetMemoryFdKHR",
    c"vkGetImageDrmFormatModifierPropertiesEXT",
];

/// Explicit one-plane little-endian UNORM storage choice. Color/profile math stays
/// RGBA; BGRA swaps final shader output bytes for Linux ARGB8888 consumers.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum VulkanDmaBufFormat {
    /// R, G, B, A bytes in DRM ABGR8888; existing export default.
    #[default]
    Rgba8888,
    /// B, G, R, A bytes in DRM ARGB8888, often used by X11 TrueColor imports.
    Bgra8888,
}

impl VulkanDmaBufFormat {
    fn native_format(self) -> vk::Format {
        match self {
            Self::Rgba8888 => vk::Format::R8G8B8A8_UNORM,
            Self::Bgra8888 => vk::Format::B8G8R8A8_UNORM,
        }
    }

    fn drm_fourcc(self) -> u32 {
        match self {
            Self::Rgba8888 => VULKAN_DMA_BUF_ABGR8888,
            Self::Bgra8888 => VULKAN_DMA_BUF_ARGB8888,
        }
    }

    fn output_order(self) -> super::vector_compute::VectorOutputOrder {
        match self {
            Self::Rgba8888 => super::vector_compute::VectorOutputOrder::Rgba,
            Self::Bgra8888 => super::vector_compute::VectorOutputOrder::Bgra,
        }
    }
}

pub(super) fn extension_names() -> &'static [&'static CStr] {
    &EXPORT_EXTENSIONS
}

pub(super) fn extensions_available(extensions: &[vk::ExtensionProperties]) -> bool {
    EXPORT_EXTENSIONS.iter().all(|name| {
        extensions.iter().any(|extension| {
            // SAFETY: Vulkan's extension properties contain terminated name arrays.
            unsafe { CStr::from_ptr(extension.extension_name.as_ptr()) == *name }
        })
    })
}

/// Export rejection or original rendering/driver failure; no FD is handed out before local
/// completion. Failed submission may retain quarantined GPU objects.
#[derive(Debug)]
pub enum VulkanDmaBufError {
    IccPreparation(PresentationError),
    Unsupported(&'static str),
    /// Local image leases are exhausted; no new image was allocated.
    Backpressure,
    /// The background image retirement thread could not start; nothing was exported.
    RetirementSpawn(std::io::Error),
    InvalidLayout(&'static str),
    Driver {
        operation: &'static str,
        result: vk::Result,
    },
    Render {
        source: VulkanError,
        /// True once queue submission was attempted, including an uncertain failure.
        submission_attempted: bool,
        /// Work is absent or its lifetime was qualified by fence/device loss.
        local_retirement_confirmed: bool,
    },
}

impl fmt::Display for VulkanDmaBufError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IccPreparation(source) => {
                write!(formatter, "DMA_BUF ICC preparation failed: {source}")
            }
            Self::Unsupported(reason) => write!(formatter, "DMA_BUF export unsupported: {reason}"),
            Self::Backpressure => {
                formatter.write_str("all local DMA_BUF image leases are retained")
            }
            Self::RetirementSpawn(source) => {
                write!(formatter, "DMA_BUF retirement thread failed: {source}")
            }
            Self::InvalidLayout(reason) => write!(formatter, "invalid DMA_BUF layout: {reason}"),
            Self::Driver { operation, result } => {
                write!(formatter, "{operation} failed: {result:?}")
            }
            Self::Render { source, .. } => source.fmt(formatter),
        }
    }
}

impl std::error::Error for VulkanDmaBufError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::IccPreparation(source) => Some(source),
            Self::Render { source, .. } => Some(source),
            Self::RetirementSpawn(source) => Some(source),
            _ => None,
        }
    }
}

fn driver_error(operation: &'static str, result: vk::Result) -> VulkanDmaBufError {
    VulkanDmaBufError::Driver { operation, result }
}

/// Immutable ICC matrix/TRC final encoding; preparation does bounded Rust packing only. The parsed
/// profile and packed identity are shared, never inferred from a monitor or file name.
#[derive(Clone)]
pub struct VulkanDmaBufIccOutput {
    inner: Arc<IccOutputOwner>,
}

struct IccOutputOwner {
    profile: Arc<IccProfile>,
    packed: PackedIccOutput,
}

impl VulkanDmaBufIccOutput {
    /// Prepare the supported validated RGB matrix/TRC subset. Rejection retains
    /// caller ownership; unsupported or nonnormal binary32 payloads do not fall back.
    pub fn new(profile: &Arc<IccProfile>) -> Result<Self, VulkanDmaBufError> {
        let packed =
            PackedIccOutput::prepare(profile).map_err(VulkanDmaBufError::IccPreparation)?;
        Ok(Self {
            inner: Arc::new(IccOutputOwner {
                profile: Arc::clone(profile),
                packed,
            }),
        })
    }

    pub fn profile(&self) -> &IccProfile {
        &self.inner.profile
    }

    /// Exact original profile owner retained by this prepared policy. Borrowing
    /// or cloning this Arc neither reparses the profile nor executes GPU work.
    pub fn profile_owner(&self) -> &Arc<IccProfile> {
        &self.inner.profile
    }

    pub fn info(&self) -> NativeIccOutputInfo {
        self.inner.packed.info
    }

    pub(super) fn packed(&self) -> &PackedIccOutput {
        &self.inner.packed
    }
}

impl fmt::Debug for VulkanDmaBufIccOutput {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("VulkanDmaBufIccOutput")
            .field("info", &self.info())
            .finish_non_exhaustive()
    }
}

/// Exact queried one-plane image representation; offset and pitch are not inferred from width,
/// and UNORM encoding is separate from DRM format. Native import must negotiate this tuple.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VulkanDmaBufLayout {
    pub dimensions: PixelDimensions,
    pub drm_fourcc: u32,
    pub modifier: u64,
    /// First pixel's offset in the dedicated memory payload.
    pub offset: u64,
    /// Actual byte distance between rows.
    pub row_pitch: u64,
    /// Queried plane range size, including padding.
    pub plane_bytes: u64,
    /// Dedicated Vulkan allocation size; not a queried Linux FD length.
    pub allocation_bytes: u64,
}

/// Once-owned completed image and its FD; dropping it hands the local Vulkan image to the
/// renderer's retirement thread, so the dropping thread never waits on the device.
pub struct VulkanDmaBufFrame {
    fd: Option<OwnedFd>,
    image: Option<Arc<ExportImage>>,
    retire: Sender<Arc<ExportImage>>,
    device: VulkanInfo,
    icc_output: Option<VulkanDmaBufIccOutput>,
}

impl fmt::Debug for VulkanDmaBufFrame {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("VulkanDmaBufFrame")
            .field("layout", &self.layout())
            .field("format", &self.format())
            .field("device", &self.device)
            .finish_non_exhaustive()
    }
}

impl VulkanDmaBufFrame {
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_ref().expect("owned frame descriptor").as_fd()
    }

    /// Clone a kernel payload reference; this does not clone a local GPU image lease.
    pub fn try_clone_fd(&self) -> std::io::Result<OwnedFd> {
        self.fd
            .as_ref()
            .expect("owned frame descriptor")
            .try_clone()
    }

    /// Transfer the FD once and release the local image. The FD keeps its kernel payload alive
    /// independently; its eventual close is caller-owned.
    pub fn into_fd(mut self) -> OwnedFd {
        self.fd.take().expect("owned frame descriptor")
    }

    pub fn layout(&self) -> VulkanDmaBufLayout {
        self.image().layout
    }

    pub fn format(&self) -> VulkanDmaBufFormat {
        self.image().format
    }

    fn image(&self) -> &ExportImage {
        self.image.as_ref().expect("owned frame image")
    }

    pub fn device(&self) -> &VulkanInfo {
        &self.device
    }

    /// Original explicit ICC owner, absent for the unchanged built-in default.
    pub fn icc_output(&self) -> Option<&VulkanDmaBufIccOutput> {
        self.icc_output.as_ref()
    }
}

impl Drop for VulkanDmaBufFrame {
    fn drop(&mut self) {
        // The last image owner may hold the last device reference, whose drop waits for idle.
        if let Some(image) = self.image.take() {
            // A dead retirement thread hands the image back; it then drops here.
            let _ = self.retire.send(image);
        }
    }
}

/// Count of live export images shared by the renderer and its images, plus the lazily started
/// thread that drops retired images; it exits once the renderer and all its frames are gone.
pub(super) struct ExportAdmission {
    count: Arc<AtomicUsize>,
    retire: Mutex<Option<Sender<Arc<ExportImage>>>>,
}

impl ExportAdmission {
    pub(super) fn new() -> Self {
        Self {
            count: Arc::new(AtomicUsize::new(0)),
            retire: Mutex::new(None),
        }
    }

    fn acquire(&self) -> Result<ExportLease, VulkanDmaBufError> {
        self.count
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < MAX_VULKAN_DMA_BUF_FRAMES).then_some(count + 1)
            })
            .map_err(|_| VulkanDmaBufError::Backpressure)?;
        Ok(ExportLease(Arc::clone(&self.count)))
    }

    fn retirement(&self) -> Result<Sender<Arc<ExportImage>>, VulkanDmaBufError> {
        let mut slot = self.retire.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(sender) = slot.as_ref() {
            return Ok(sender.clone());
        }
        let (sender, receiver) = mpsc::channel::<Arc<ExportImage>>();
        std::thread::Builder::new()
            .name("hex-dma-buf-retire".to_owned())
            .spawn(move || receiver.into_iter().for_each(drop))
            .map_err(VulkanDmaBufError::RetirementSpawn)?;
        *slot = Some(sender.clone());
        Ok(sender)
    }
}

struct ExportLease(Arc<AtomicUsize>);

impl Drop for ExportLease {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

impl VulkanRenderer {
    /// Renders vector output and exports a fresh dedicated linear DMA_BUF image; worker-only
    /// blocking call, fence uses VULKAN_FENCE_TIMEOUT_NS. Opaque only; no FD before GPU completion.
    pub fn render_vector_dma_buf(
        &self,
        scene: &VectorScene,
    ) -> Result<VulkanDmaBufFrame, VulkanDmaBufError> {
        self.render_vector_dma_buf_with_format(scene, VulkanDmaBufFormat::Rgba8888)
    }

    /// Explicit native storage format with the same worker-only bounds and fence qualification;
    /// each format is queried independently, so BGRA never substitutes RGBA or byte-swaps.
    pub fn render_vector_dma_buf_with_format(
        &self,
        scene: &VectorScene,
        format: VulkanDmaBufFormat,
    ) -> Result<VulkanDmaBufFrame, VulkanDmaBufError> {
        self.render_vector_dma_buf_output(scene, format, None)
    }

    /// Applies GPU matrix/TRC encoding after the working-profile resolve, then emits exact
    /// RGBA/BGRA; no CPU transform or readback; bounded by MAX_NATIVE_ICC_CURVE_WORK/STORAGE_BYTES.
    pub fn render_vector_dma_buf_with_icc(
        &self,
        scene: &VectorScene,
        format: VulkanDmaBufFormat,
        output: &VulkanDmaBufIccOutput,
    ) -> Result<VulkanDmaBufFrame, VulkanDmaBufError> {
        self.render_vector_dma_buf_output(scene, format, Some(output))
    }

    fn render_vector_dma_buf_output(
        &self,
        scene: &VectorScene,
        format: VulkanDmaBufFormat,
        icc: Option<&VulkanDmaBufIccOutput>,
    ) -> Result<VulkanDmaBufFrame, VulkanDmaBufError> {
        let result = self.render_vector_dma_buf_frame(scene, format, icc);
        let device_lost = match &result {
            Err(VulkanDmaBufError::Driver { result, .. })
            | Err(VulkanDmaBufError::Render {
                source: VulkanError::Driver { result, .. },
                ..
            }) => *result == vk::Result::ERROR_DEVICE_LOST,
            _ => false,
        };
        if device_lost {
            self.scheduler
                .driver
                .unavailable
                .store(true, Ordering::Release);
        }
        self.scheduler.notify_if_unavailable();
        result
    }

    fn render_vector_dma_buf_frame(
        &self,
        scene: &VectorScene,
        format: VulkanDmaBufFormat,
        icc: Option<&VulkanDmaBufIccOutput>,
    ) -> Result<VulkanDmaBufFrame, VulkanDmaBufError> {
        if cfg!(target_endian = "big") {
            return Err(VulkanDmaBufError::Unsupported(
                "DMA_BUF export currently requires a little-endian host",
            ));
        }
        if scene.background().alpha != u8::MAX {
            return Err(VulkanDmaBufError::Unsupported(
                "DMA_BUF sharing currently requires opaque output",
            ));
        }
        if let Some(output) = icc {
            let work = scene
                .dimensions()
                .pixel_count()
                .checked_mul(output.info().curve_work_per_pixel);
            if work.is_none_or(|work| work > MAX_NATIVE_ICC_CURVE_WORK) {
                return Err(VulkanDmaBufError::Unsupported(
                    "ICC final-pass curve-work limit",
                ));
            }
        }
        let driver = &self.scheduler.driver;
        let render_error =
            |source, submission_attempted, local_retirement_confirmed| VulkanDmaBufError::Render {
                source,
                submission_attempted,
                local_retirement_confirmed,
            };
        if driver.unavailable.load(Ordering::Acquire) {
            return Err(render_error(
                VulkanError::UnavailableAfterCleanupFailure,
                false,
                false,
            ));
        }
        if !driver.supports_compute {
            return Err(VulkanDmaBufError::Unsupported(
                "selected device lacks vector compute capability",
            ));
        }
        check_functions(driver)?;
        let retire = self.dma_buf.retirement()?;
        let lease = self.dma_buf.acquire()?;
        let image = Arc::new(ExportImage::allocate(
            Arc::clone(driver),
            scene.dimensions(),
            format,
            lease,
        )?);
        let mut cache = self
            .vector
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if cache.is_none() {
            let painter = super::vector_compute::VectorComputePainter::new(Arc::clone(driver));
            *cache = Some(
                self.scheduler
                    .observe_result(painter)
                    .map_err(|source| render_error(source, false, true))?,
            );
        }
        let painter = cache.as_mut().expect("initialized vector cache");
        let result = painter.render_export(scene, Arc::clone(&image), icc);
        self.scheduler.observe_result(result).map_err(|source| {
            let attempted = painter.submission_attempted();
            render_error(source, attempted, !painter.has_pending_work())
        })?;
        let fd = image.export_fd()?;
        Ok(VulkanDmaBufFrame {
            fd: Some(fd),
            image: Some(image),
            retire,
            device: self.info.clone(),
            icc_output: icc.cloned(),
        })
    }
}

fn check_functions(driver: &DeviceOwner) -> Result<(), VulkanDmaBufError> {
    if !driver.dma_buf_enabled {
        return Err(VulkanDmaBufError::Unsupported(
            "required external-memory extensions were not enabled",
        ));
    }
    let instance = &driver.instance_owner.instance;
    for name in INSTANCE_FUNCTIONS {
        // SAFETY: Retained entry/instance and static terminated command names.
        if unsafe {
            driver
                .instance_owner
                ._entry
                .get_instance_proc_addr(instance.handle(), name.as_ptr())
        }
        .is_none()
        {
            return Err(VulkanDmaBufError::Unsupported(
                "required instance export function is unavailable",
            ));
        }
    }
    for name in DEVICE_FUNCTIONS {
        // SAFETY: Retained same-device instance and static command names.
        if unsafe { instance.get_device_proc_addr(driver.device.handle(), name.as_ptr()) }.is_none()
        {
            return Err(VulkanDmaBufError::Unsupported(
                "required device export function is unavailable",
            ));
        }
    }
    Ok(())
}

pub(super) struct ExportImage {
    driver: Arc<DeviceOwner>,
    image: vk::Image,
    memory: vk::DeviceMemory,
    layout: VulkanDmaBufLayout,
    format: VulkanDmaBufFormat,
    _lease: ExportLease,
}

impl ExportImage {
    pub(super) fn output_order(&self) -> super::vector_compute::VectorOutputOrder {
        self.format.output_order()
    }

    fn allocate(
        driver: Arc<DeviceOwner>,
        dimensions: PixelDimensions,
        format: VulkanDmaBufFormat,
        lease: ExportLease,
    ) -> Result<Self, VulkanDmaBufError> {
        let native_format = format.native_format();
        let instance = &driver.instance_owner.instance;
        let mut modifier_list = vk::DrmFormatModifierPropertiesListEXT::default();
        let mut format_properties = vk::FormatProperties2::builder()
            .push_next(&mut modifier_list)
            .build();
        // SAFETY: Live physical device, initialized count-only output chain.
        unsafe {
            instance.get_physical_device_format_properties2(
                driver.physical_device,
                native_format,
                &mut format_properties,
            )
        };
        let count = modifier_list.drm_format_modifier_count as usize;
        let mut modifiers = vec![vk::DrmFormatModifierPropertiesEXT::default(); count];
        modifier_list.p_drm_format_modifier_properties = modifiers.as_mut_ptr();
        // SAFETY: Driver writes at most the supplied initialized capacity; chain and array stay
        // live throughout this synchronous query.
        unsafe {
            instance.get_physical_device_format_properties2(
                driver.physical_device,
                native_format,
                &mut format_properties,
            )
        };
        let written = (modifier_list.drm_format_modifier_count as usize).min(count);
        let linear = modifiers[..written]
            .iter()
            .find(|modifier| modifier.drm_format_modifier == VULKAN_DMA_BUF_LINEAR_MODIFIER)
            .ok_or(VulkanDmaBufError::Unsupported(
                "linear DRM modifier not advertised",
            ))?;
        if linear.drm_format_modifier_plane_count != 1
            || !linear
                .drm_format_modifier_tiling_features
                .contains(REQUIRED_FORMAT_FEATURES)
        {
            return Err(VulkanDmaBufError::Unsupported(
                "linear one-plane sampling/transfer format unavailable",
            ));
        }
        let mut modifier = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::builder()
            .drm_format_modifier(VULKAN_DMA_BUF_LINEAR_MODIFIER)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .build();
        let mut external = vk::PhysicalDeviceExternalImageFormatInfo::builder()
            .handle_type(HANDLE)
            .build();
        let query = vk::PhysicalDeviceImageFormatInfo2::builder()
            .format(native_format)
            .ty(vk::ImageType::TYPE_2D)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(EXPORT_USAGE)
            .push_next(&mut modifier)
            .push_next(&mut external);
        let mut external_result = vk::ExternalImageFormatProperties::default();
        let mut result = vk::ImageFormatProperties2::builder()
            .push_next(&mut external_result)
            .build();
        // SAFETY: Exact format/modifier/usage/export chain, all output initialized.
        unsafe {
            instance.get_physical_device_image_format_properties2(
                driver.physical_device,
                &query,
                &mut result,
            )
        }
        .map_err(|error| {
            driver_error("vkGetPhysicalDeviceImageFormatProperties2(DMA_BUF)", error)
        })?;
        let properties = result.image_format_properties;
        let features = external_result.external_memory_properties;
        if !features
            .external_memory_features
            .contains(vk::ExternalMemoryFeatureFlags::EXPORTABLE)
            || !features.compatible_handle_types.contains(HANDLE)
        {
            return Err(VulkanDmaBufError::Unsupported(
                "exact linear image is not DMA_BUF exportable",
            ));
        }
        if dimensions.width() > properties.max_extent.width
            || dimensions.height() > properties.max_extent.height
            || properties.max_extent.depth < 1
            || properties.max_mip_levels < 1
            || properties.max_array_layers < 1
            || !properties
                .sample_counts
                .contains(vk::SampleCountFlags::TYPE_1)
        {
            return Err(VulkanDmaBufError::Unsupported(
                "exact exported image limits",
            ));
        }
        let modifiers = [VULKAN_DMA_BUF_LINEAR_MODIFIER];
        let mut modifier = vk::ImageDrmFormatModifierListCreateInfoEXT::builder()
            .drm_format_modifiers(&modifiers)
            .build();
        let mut external = vk::ExternalMemoryImageCreateInfo::builder()
            .handle_types(HANDLE)
            .build();
        let create = vk::ImageCreateInfo::builder()
            .image_type(vk::ImageType::TYPE_2D)
            .format(native_format)
            .extent(vk::Extent3D {
                width: dimensions.width(),
                height: dimensions.height(),
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(EXPORT_USAGE)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut modifier)
            .push_next(&mut external);
        // SAFETY: Exact parameters passed capability query; dependencies enabled.
        let image = unsafe { driver.device.create_image(&create, None) }
            .map_err(|error| driver_error("vkCreateImage(DMA_BUF)", error))?;
        let mut owner = Self {
            driver,
            image,
            memory: vk::DeviceMemory::null(),
            _lease: lease,
            format,
            layout: VulkanDmaBufLayout {
                dimensions,
                drm_fourcc: format.drm_fourcc(),
                modifier: VULKAN_DMA_BUF_LINEAR_MODIFIER,
                offset: 0,
                row_pitch: 0,
                plane_bytes: 0,
                allocation_bytes: 0,
            },
        };
        let mut dedicated = vk::MemoryDedicatedRequirements::default();
        let mut requirements = vk::MemoryRequirements2::builder()
            .push_next(&mut dedicated)
            .build();
        // SAFETY: Newly owned image and initialized requirements output chain.
        unsafe {
            owner.driver.device.get_image_memory_requirements2(
                &vk::ImageMemoryRequirementsInfo2::builder().image(image),
                &mut requirements,
            )
        };
        let requirements = requirements.memory_requirements;
        if requirements.size == 0
            || requirements.alignment == 0
            || !requirements.alignment.is_power_of_two()
            || requirements.size > properties.max_resource_size
        {
            return Err(VulkanDmaBufError::InvalidLayout(
                "dedicated allocation exceeds resource bound",
            ));
        }
        // SAFETY: Same retained live physical device and initialized value output.
        let memory = unsafe {
            owner
                .driver
                .instance_owner
                .instance
                .get_physical_device_memory_properties(owner.driver.physical_device)
        };
        let types = memory.memory_type_count as usize;
        if types > memory.memory_types.len() {
            return Err(VulkanDmaBufError::InvalidLayout("memory type count"));
        }
        let compatible = |index: usize| requirements.memory_type_bits & (1u32 << index) != 0;
        let memory_type = memory.memory_types[..types]
            .iter()
            .enumerate()
            .find(|(index, memory)| {
                compatible(*index)
                    && memory
                        .property_flags
                        .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
            })
            .or_else(|| {
                memory.memory_types[..types]
                    .iter()
                    .enumerate()
                    .find(|(index, _)| compatible(*index))
            })
            .map(|(index, _)| index as u32)
            .ok_or(VulkanDmaBufError::Unsupported(
                "compatible export memory type",
            ))?;
        let mut export = vk::ExportMemoryAllocateInfo::builder()
            .handle_types(HANDLE)
            .build();
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::builder()
            .image(image)
            .build();
        let allocate = vk::MemoryAllocateInfo::builder()
            .allocation_size(requirements.size)
            .memory_type_index(memory_type)
            .push_next(&mut export)
            .push_next(&mut dedicated);
        // SAFETY: Exact compatible type, bounded requirements and dedicated image.
        owner.memory = unsafe { owner.driver.device.allocate_memory(&allocate, None) }
            .map_err(|error| driver_error("vkAllocateMemory(DMA_BUF)", error))?;
        // SAFETY: Dedicated allocation has required size; offset zero is aligned.
        unsafe {
            owner
                .driver
                .device
                .bind_image_memory(image, owner.memory, 0)
        }
        .map_err(|error| driver_error("vkBindImageMemory(DMA_BUF)", error))?;
        let extension = ImageDrmFormatModifier::new(
            &owner.driver.instance_owner.instance,
            &owner.driver.device,
        );
        let mut chosen = vk::ImageDrmFormatModifierPropertiesEXT::default();
        // SAFETY: Function checked before allocation; bound image owned by this device.
        unsafe { extension.get_image_drm_format_modifier_properties(image, &mut chosen) }
            .map_err(|error| driver_error("vkGetImageDrmFormatModifierPropertiesEXT", error))?;
        if chosen.drm_format_modifier != VULKAN_DMA_BUF_LINEAR_MODIFIER {
            return Err(VulkanDmaBufError::InvalidLayout(
                "created modifier differs from admitted linear modifier",
            ));
        }
        // SAFETY: Advertised actual modifier has exactly one memory plane; no
        // array/depth pitch is read because those unused values may be undefined.
        let layout = unsafe {
            owner.driver.device.get_image_subresource_layout(
                image,
                vk::ImageSubresource {
                    aspect_mask: vk::ImageAspectFlags::MEMORY_PLANE_0_EXT,
                    mip_level: 0,
                    array_layer: 0,
                },
            )
        };
        let row_bytes = u64::from(dimensions.width())
            .checked_mul(RGBA_CHANNEL_COUNT as u64)
            .ok_or(VulkanDmaBufError::InvalidLayout("row byte overflow"))?;
        let required = u64::from(dimensions.height() - 1)
            .checked_mul(layout.row_pitch)
            .and_then(|rows| rows.checked_add(row_bytes))
            .ok_or(VulkanDmaBufError::InvalidLayout("plane address overflow"))?;
        if layout.row_pitch < row_bytes
            || layout.size < required
            || layout
                .offset
                .checked_add(layout.size)
                .is_none_or(|end| end > requirements.size)
        {
            return Err(VulkanDmaBufError::InvalidLayout(
                "linear plane exceeds dedicated allocation",
            ));
        }
        owner.layout.offset = layout.offset;
        owner.layout.row_pitch = layout.row_pitch;
        owner.layout.plane_bytes = layout.size;
        owner.layout.allocation_bytes = requirements.size;
        Ok(owner)
    }

    /// Record the GPU copy and foreign release in the painter's exact command buffer.
    /// The caller retains this owner until submission is complete or quarantined.
    pub(super) fn record_copy(&self, command: vk::CommandBuffer, output: vk::Buffer) {
        let range = vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        };
        let ready = [vk::ImageMemoryBarrier::builder()
            .image(self.image)
            .subresource_range(range)
            .old_layout(vk::ImageLayout::UNDEFINED)
            .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .src_access_mask(vk::AccessFlags::empty())
            .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .build()];
        let release = [vk::ImageMemoryBarrier::builder()
            .image(self.image)
            .subresource_range(range)
            .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .new_layout(vk::ImageLayout::GENERAL)
            .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .dst_access_mask(vk::AccessFlags::empty())
            .src_queue_family_index(self.driver.queue_family)
            .dst_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT)
            .build()];
        let copy = [vk::BufferImageCopy {
            buffer_offset: 0,
            buffer_row_length: 0,
            buffer_image_height: 0,
            image_subresource: vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            },
            image_offset: vk::Offset3D::default(),
            image_extent: vk::Extent3D {
                width: self.layout.dimensions.width(),
                height: self.layout.dimensions.height(),
                depth: 1,
            },
        }];
        // SAFETY: the caller exclusively records a primary from this device; checked output covers
        // the selected-order bytes and a prior barrier exposes compute writes. Image never reused.
        unsafe {
            self.driver.device.cmd_pipeline_barrier(
                command,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &ready,
            );
            self.driver.device.cmd_copy_buffer_to_image(
                command,
                output,
                self.image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &copy,
            );
            self.driver.device.cmd_pipeline_barrier(
                command,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &release,
            );
        }
    }

    fn export_fd(&self) -> Result<OwnedFd, VulkanDmaBufError> {
        let extension =
            ExternalMemoryFd::new(&self.driver.instance_owner.instance, &self.driver.device);
        // SAFETY: called only after fence-qualified rendering; dedicated memory was allocated
        // exportable. Success transfers one new FD payload reference, closed by OwnedFd.
        let fd = unsafe {
            extension.get_memory_fd(
                &vk::MemoryGetFdInfoKHR::builder()
                    .memory(self.memory)
                    .handle_type(HANDLE),
            )
        }
        .map_err(|error| driver_error("vkGetMemoryFdKHR(DMA_BUF)", error))?;
        if fd < 0 {
            return Err(VulkanDmaBufError::InvalidLayout(
                "successful FD export returned invalid descriptor",
            ));
        }
        // SAFETY: Vulkan transferred exclusive ownership of a nonnegative FD;
        // no other OwnedFd has been constructed for that returned descriptor.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

impl Drop for ExportImage {
    fn drop(&mut self) {
        // SAFETY: the painter retains this image through GPU completion or leaks its Arc on
        // uncertain retirement; foreign FD references outlive these handles; image never reused.
        unsafe {
            self.driver.device.destroy_image(self.image, None);
            if self.memory != vk::DeviceMemory::null() {
                self.driver.device.free_memory(self.memory, None);
            }
        }
    }
}
