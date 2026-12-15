//! Minimal direct Vulkan X11 presenter via `libvulkan.so.1` + `libX11.so.6` (`libloading`).
//! Uses `VK_KHR_xlib_surface`, `VK_KHR_swapchain`, persistent mapped staging memory, and
//! hardware `vkCmdCopyBufferToImage` / `vkCmdBlitImage` — zero `ash` or `naga` crates.

#![allow(unsafe_code)]

use super::{GpuBackendKind, GpuDeviceInfo, GpuError};
use crate::surface::RgbaPixel;
use libloading::Library;
use std::ffi::{CStr, CString, c_char, c_int, c_ulong, c_void};
use std::mem::{size_of, zeroed};
use std::ptr;

pub(super) type VkResult = i32;
type VkBool32 = u32;
pub(super) type VkFlags = u32;
pub(super) type VkDeviceSize = u64;
pub(super) type VkInstance = *mut c_void;
type VkPhysicalDevice = *mut c_void;
pub(super) type VkDevice = *mut c_void;
type VkQueue = *mut c_void;
pub(super) type VkCommandBuffer = *mut c_void;
type VkSurfaceKHR = u64;
type VkSwapchainKHR = u64;
pub(super) type VkImage = u64;
pub(super) type VkBuffer = u64;
pub(super) type VkDeviceMemory = u64;
type VkCommandPool = u64;
type VkSemaphore = u64;
type VkFence = u64;

const VK_SUCCESS: VkResult = 0;
const VK_SUBOPTIMAL_KHR: VkResult = 1_000_001_003;
const VK_ERROR_OUT_OF_DATE_KHR: VkResult = -1_000_001_004;

const VK_STYPE_APPLICATION_INFO: u32 = 0;
const VK_STYPE_INSTANCE_CREATE_INFO: u32 = 1;
const VK_STYPE_DEVICE_QUEUE_CREATE_INFO: u32 = 2;
const VK_STYPE_DEVICE_CREATE_INFO: u32 = 3;
const VK_STYPE_SUBMIT_INFO: u32 = 4;
const VK_STYPE_MEMORY_ALLOCATE_INFO: u32 = 5;
const VK_STYPE_FENCE_CREATE_INFO: u32 = 8;
const VK_STYPE_SEMAPHORE_CREATE_INFO: u32 = 9;
const VK_STYPE_BUFFER_CREATE_INFO: u32 = 12;
const VK_STYPE_IMAGE_CREATE_INFO: u32 = 14;
const VK_STYPE_COMMAND_POOL_CREATE_INFO: u32 = 39;
const VK_STYPE_COMMAND_BUFFER_ALLOCATE_INFO: u32 = 40;
const VK_STYPE_COMMAND_BUFFER_BEGIN_INFO: u32 = 42;
const VK_STYPE_IMAGE_MEMORY_BARRIER: u32 = 45;
const VK_STYPE_SWAPCHAIN_CREATE_INFO_KHR: u32 = 1_000_001_000;
const VK_STYPE_PRESENT_INFO_KHR: u32 = 1_000_001_001;
const VK_STYPE_XLIB_SURFACE_CREATE_INFO_KHR: u32 = 1_000_004_000;
const VK_STYPE_WAYLAND_SURFACE_CREATE_INFO_KHR: u32 = 1_000_006_000;

const VK_API_VERSION_1_0: u32 = 1 << 22;
const VK_FORMAT_R8G8B8A8_UNORM: u32 = 37;
const VK_FORMAT_B8G8R8A8_UNORM: u32 = 44;
const VK_IMAGE_LAYOUT_UNDEFINED: u32 = 0;
const VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL: u32 = 6;
const VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL: u32 = 7;
const VK_IMAGE_LAYOUT_PRESENT_SRC_KHR: u32 = 1_000_001_002;
const VK_IMAGE_USAGE_TRANSFER_SRC_BIT: u32 = 0x1;
const VK_IMAGE_USAGE_TRANSFER_DST_BIT: u32 = 0x2;
const VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT: u32 = 0x10;
const VK_BUFFER_USAGE_TRANSFER_SRC_BIT: u32 = 0x1;
const VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT: u32 = 0x1;
const VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT: u32 = 0x2;
const VK_MEMORY_PROPERTY_HOST_COHERENT_BIT: u32 = 0x4;
const VK_QUEUE_GRAPHICS_BIT: u32 = 0x1;
const VK_IMAGE_ASPECT_COLOR_BIT: u32 = 0x1;
const VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT: u32 = 0x1;
const VK_PIPELINE_STAGE_TRANSFER_BIT: u32 = 0x1000;
const VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT: u32 = 0x2000;
const VK_ACCESS_TRANSFER_READ_BIT: u32 = 0x800;
const VK_ACCESS_TRANSFER_WRITE_BIT: u32 = 0x1000;
const VK_QUEUE_FAMILY_IGNORED: u32 = !0u32;
const VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT: u32 = 0x2;
const VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT: u32 = 0x1;
const VK_FENCE_CREATE_SIGNALED_BIT: u32 = 0x1;
const VK_COMPOSITE_ALPHA_OPAQUE_BIT_KHR: u32 = 0x1;
const VK_COMPOSITE_ALPHA_PRE_MULTIPLIED_BIT_KHR: u32 = 0x2;
const VK_PRESENT_MODE_MAILBOX_KHR: u32 = 1;
const VK_PRESENT_MODE_FIFO_KHR: u32 = 2;
const VK_PHYSICAL_DEVICE_TYPE_INTEGRATED_GPU: u32 = 1;
const VK_PHYSICAL_DEVICE_TYPE_DISCRETE_GPU: u32 = 2;
const VK_PHYSICAL_DEVICE_TYPE_VIRTUAL_GPU: u32 = 3;

#[repr(C)]
struct VkApplicationInfo {
    s_type: u32,
    p_next: *const c_void,
    p_application_name: *const c_char,
    application_version: u32,
    p_engine_name: *const c_char,
    engine_version: u32,
    api_version: u32,
}

#[repr(C)]
struct VkInstanceCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: VkFlags,
    p_application_info: *const VkApplicationInfo,
    enabled_layer_count: u32,
    pp_enabled_layer_names: *const *const c_char,
    enabled_extension_count: u32,
    pp_enabled_extension_names: *const *const c_char,
}

#[repr(C)]
struct VkXlibSurfaceCreateInfoKHR {
    s_type: u32,
    p_next: *const c_void,
    flags: VkFlags,
    dpy: *mut c_void,
    window: c_ulong,
}

#[repr(C)]
struct VkWaylandSurfaceCreateInfoKHR {
    s_type: u32,
    p_next: *const c_void,
    flags: VkFlags,
    display: *mut c_void,
    surface: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct VkExtent2D {
    pub(super) width: u32,
    pub(super) height: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct VkExtent3D {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) depth: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct VkOffset3D {
    pub(super) x: i32,
    pub(super) y: i32,
    pub(super) z: i32,
}

#[repr(C)]
struct VkPhysicalDevicePropertiesRaw {
    api_version: u32,
    driver_version: u32,
    vendor_id: u32,
    device_id: u32,
    device_type: u32,
    device_name: [c_char; 256],
    _rest: [u8; 824 - 276],
}
const _: () = assert!(size_of::<VkPhysicalDevicePropertiesRaw>() == 824);

#[repr(C)]
#[derive(Clone, Copy)]
struct VkQueueFamilyProperties {
    queue_flags: VkFlags,
    queue_count: u32,
    timestamp_valid_bits: u32,
    min_image_transfer_granularity: VkExtent3D,
}
const _: () = assert!(size_of::<VkQueueFamilyProperties>() == 24);

#[repr(C)]
#[derive(Clone, Copy)]
struct VkMemoryType {
    property_flags: VkFlags,
    heap_index: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkPhysicalDeviceMemoryPropertiesRaw {
    memory_type_count: u32,
    memory_types: [VkMemoryType; 32],
    _heaps: [u8; 520 - 4 - 256],
}
const _: () = assert!(size_of::<VkPhysicalDeviceMemoryPropertiesRaw>() == 520);

#[repr(C)]
#[derive(Clone, Copy)]
struct VkSurfaceCapabilitiesKHR {
    min_image_count: u32,
    max_image_count: u32,
    current_extent: VkExtent2D,
    min_image_extent: VkExtent2D,
    max_image_extent: VkExtent2D,
    max_image_array_layers: u32,
    supported_transforms: VkFlags,
    current_transform: VkFlags,
    supported_composite_alpha: VkFlags,
    supported_usage_flags: VkFlags,
}
const _: () = assert!(size_of::<VkSurfaceCapabilitiesKHR>() == 52);

#[repr(C)]
#[derive(Clone, Copy)]
struct VkSurfaceFormatKHR {
    format: u32,
    color_space: u32,
}

#[repr(C)]
struct VkDeviceQueueCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: VkFlags,
    queue_family_index: u32,
    queue_count: u32,
    p_queue_priorities: *const f32,
}

#[repr(C)]
struct VkDeviceCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: VkFlags,
    queue_create_info_count: u32,
    p_queue_create_infos: *const VkDeviceQueueCreateInfo,
    enabled_layer_count: u32,
    pp_enabled_layer_names: *const *const c_char,
    enabled_extension_count: u32,
    pp_enabled_extension_names: *const *const c_char,
    p_enabled_features: *const c_void,
}

#[repr(C)]
struct VkSwapchainCreateInfoKHR {
    s_type: u32,
    p_next: *const c_void,
    flags: VkFlags,
    surface: VkSurfaceKHR,
    min_image_count: u32,
    image_format: u32,
    image_color_space: u32,
    image_extent: VkExtent2D,
    image_array_layers: u32,
    image_usage: VkFlags,
    image_sharing_mode: u32,
    queue_family_index_count: u32,
    p_queue_family_indices: *const u32,
    pre_transform: VkFlags,
    composite_alpha: VkFlags,
    present_mode: u32,
    clipped: VkBool32,
    old_swapchain: VkSwapchainKHR,
}
const _: () = assert!(size_of::<VkSwapchainCreateInfoKHR>() == 104);

#[repr(C)]
struct VkBufferCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: VkFlags,
    size: VkDeviceSize,
    usage: VkFlags,
    sharing_mode: u32,
    queue_family_index_count: u32,
    p_queue_family_indices: *const u32,
}

#[repr(C)]
pub(super) struct VkImageCreateInfo {
    pub(super) s_type: u32,
    pub(super) p_next: *const c_void,
    pub(super) flags: VkFlags,
    pub(super) image_type: u32,
    pub(super) format: u32,
    pub(super) extent: VkExtent3D,
    pub(super) mip_levels: u32,
    pub(super) array_layers: u32,
    pub(super) samples: u32,
    pub(super) tiling: u32,
    pub(super) usage: VkFlags,
    pub(super) sharing_mode: u32,
    pub(super) queue_family_index_count: u32,
    pub(super) p_queue_family_indices: *const u32,
    pub(super) initial_layout: u32,
}

#[repr(C)]
pub(super) struct VkMemoryRequirements {
    pub(super) size: VkDeviceSize,
    pub(super) alignment: VkDeviceSize,
    pub(super) memory_type_bits: u32,
}

#[repr(C)]
pub(super) struct VkMemoryAllocateInfo {
    pub(super) s_type: u32,
    pub(super) p_next: *const c_void,
    pub(super) allocation_size: VkDeviceSize,
    pub(super) memory_type_index: u32,
}

#[repr(C)]
struct VkCommandPoolCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: VkFlags,
    queue_family_index: u32,
}

#[repr(C)]
struct VkCommandBufferAllocateInfo {
    s_type: u32,
    p_next: *const c_void,
    command_pool: VkCommandPool,
    level: u32,
    command_buffer_count: u32,
}

#[repr(C)]
struct VkCommandBufferBeginInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: VkFlags,
    p_inheritance_info: *const c_void,
}

#[repr(C)]
struct VkSemaphoreCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: VkFlags,
}

#[repr(C)]
struct VkFenceCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: VkFlags,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct VkImageSubresourceRange {
    pub(super) aspect_mask: VkFlags,
    pub(super) base_mip_level: u32,
    pub(super) level_count: u32,
    pub(super) base_array_layer: u32,
    pub(super) layer_count: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct VkImageSubresourceLayers {
    pub(super) aspect_mask: VkFlags,
    pub(super) mip_level: u32,
    pub(super) base_array_layer: u32,
    pub(super) layer_count: u32,
}

#[repr(C)]
struct VkImageMemoryBarrier {
    s_type: u32,
    p_next: *const c_void,
    src_access_mask: VkFlags,
    dst_access_mask: VkFlags,
    old_layout: u32,
    new_layout: u32,
    src_queue_family_index: u32,
    dst_queue_family_index: u32,
    image: VkImage,
    subresource_range: VkImageSubresourceRange,
}
const _: () = assert!(size_of::<VkImageMemoryBarrier>() == 72);

#[repr(C)]
pub(super) struct VkBufferImageCopy {
    pub(super) buffer_offset: VkDeviceSize,
    pub(super) buffer_row_length: u32,
    pub(super) buffer_image_height: u32,
    pub(super) image_subresource: VkImageSubresourceLayers,
    pub(super) image_offset: VkOffset3D,
    pub(super) image_extent: VkExtent3D,
}
const _: () = assert!(size_of::<VkBufferImageCopy>() == 56);

#[repr(C)]
struct VkImageBlit {
    src_subresource: VkImageSubresourceLayers,
    src_offsets: [VkOffset3D; 2],
    dst_subresource: VkImageSubresourceLayers,
    dst_offsets: [VkOffset3D; 2],
}
const _: () = assert!(size_of::<VkImageBlit>() == 80);

#[repr(C)]
struct VkSubmitInfo {
    s_type: u32,
    p_next: *const c_void,
    wait_semaphore_count: u32,
    p_wait_semaphores: *const VkSemaphore,
    p_wait_dst_stage_mask: *const VkFlags,
    command_buffer_count: u32,
    p_command_buffers: *const VkCommandBuffer,
    signal_semaphore_count: u32,
    p_signal_semaphores: *const VkSemaphore,
}
const _: () = assert!(size_of::<VkSubmitInfo>() == 72);

#[repr(C)]
struct VkPresentInfoKHR {
    s_type: u32,
    p_next: *const c_void,
    wait_semaphore_count: u32,
    p_wait_semaphores: *const VkSemaphore,
    swapchain_count: u32,
    p_swapchains: *const VkSwapchainKHR,
    p_image_indices: *const u32,
    p_results: *mut VkResult,
}
const _: () = assert!(size_of::<VkPresentInfoKHR>() == 64);

pub(super) type PfnVkGetInstanceProcAddr =
    unsafe extern "C" fn(VkInstance, *const c_char) -> *const c_void;
type PfnGetInstanceProcAddr = PfnVkGetInstanceProcAddr;
type PfnCreateInstance =
    unsafe extern "C" fn(*const VkInstanceCreateInfo, *const c_void, *mut VkInstance) -> VkResult;
type PfnDestroyInstance = unsafe extern "C" fn(VkInstance, *const c_void);
type PfnEnumeratePhysicalDevices =
    unsafe extern "C" fn(VkInstance, *mut u32, *mut VkPhysicalDevice) -> VkResult;
type PfnGetPhysicalDeviceProperties =
    unsafe extern "C" fn(VkPhysicalDevice, *mut VkPhysicalDevicePropertiesRaw);
type PfnGetPhysicalDeviceMemoryProperties =
    unsafe extern "C" fn(VkPhysicalDevice, *mut VkPhysicalDeviceMemoryPropertiesRaw);
type PfnGetPhysicalDeviceQueueFamilyProperties =
    unsafe extern "C" fn(VkPhysicalDevice, *mut u32, *mut VkQueueFamilyProperties);
type PfnCreateXlibSurfaceKHR = unsafe extern "C" fn(
    VkInstance,
    *const VkXlibSurfaceCreateInfoKHR,
    *const c_void,
    *mut VkSurfaceKHR,
) -> VkResult;
type PfnCreateWaylandSurfaceKHR = unsafe extern "C" fn(
    VkInstance,
    *const VkWaylandSurfaceCreateInfoKHR,
    *const c_void,
    *mut VkSurfaceKHR,
) -> VkResult;
type PfnDestroySurfaceKHR = unsafe extern "C" fn(VkInstance, VkSurfaceKHR, *const c_void);
type PfnGetPhysicalDeviceSurfaceSupportKHR =
    unsafe extern "C" fn(VkPhysicalDevice, u32, VkSurfaceKHR, *mut VkBool32) -> VkResult;
type PfnGetPhysicalDeviceSurfaceCapabilitiesKHR =
    unsafe extern "C" fn(VkPhysicalDevice, VkSurfaceKHR, *mut VkSurfaceCapabilitiesKHR) -> VkResult;
type PfnGetPhysicalDeviceSurfaceFormatsKHR = unsafe extern "C" fn(
    VkPhysicalDevice,
    VkSurfaceKHR,
    *mut u32,
    *mut VkSurfaceFormatKHR,
) -> VkResult;
type PfnGetPhysicalDeviceSurfacePresentModesKHR = unsafe extern "C" fn(
    VkPhysicalDevice,
    VkSurfaceKHR,
    *mut u32,
    *mut u32,
) -> VkResult;
type PfnCreateDevice = unsafe extern "C" fn(
    VkPhysicalDevice,
    *const VkDeviceCreateInfo,
    *const c_void,
    *mut VkDevice,
) -> VkResult;
type PfnDestroyDevice = unsafe extern "C" fn(VkDevice, *const c_void);
type PfnDeviceWaitIdle = unsafe extern "C" fn(VkDevice) -> VkResult;
type PfnGetDeviceQueue = unsafe extern "C" fn(VkDevice, u32, u32, *mut VkQueue);
type PfnCreateSwapchainKHR = unsafe extern "C" fn(
    VkDevice,
    *const VkSwapchainCreateInfoKHR,
    *const c_void,
    *mut VkSwapchainKHR,
) -> VkResult;
type PfnDestroySwapchainKHR = unsafe extern "C" fn(VkDevice, VkSwapchainKHR, *const c_void);
type PfnGetSwapchainImagesKHR =
    unsafe extern "C" fn(VkDevice, VkSwapchainKHR, *mut u32, *mut VkImage) -> VkResult;
type PfnAcquireNextImageKHR = unsafe extern "C" fn(
    VkDevice,
    VkSwapchainKHR,
    u64,
    VkSemaphore,
    VkFence,
    *mut u32,
) -> VkResult;
type PfnQueuePresentKHR = unsafe extern "C" fn(VkQueue, *const VkPresentInfoKHR) -> VkResult;
type PfnCreateBuffer =
    unsafe extern "C" fn(VkDevice, *const VkBufferCreateInfo, *const c_void, *mut VkBuffer) -> VkResult;
type PfnDestroyBuffer = unsafe extern "C" fn(VkDevice, VkBuffer, *const c_void);
type PfnGetBufferMemoryRequirements =
    unsafe extern "C" fn(VkDevice, VkBuffer, *mut VkMemoryRequirements);
type PfnBindBufferMemory =
    unsafe extern "C" fn(VkDevice, VkBuffer, VkDeviceMemory, VkDeviceSize) -> VkResult;
type PfnCreateImage =
    unsafe extern "C" fn(VkDevice, *const VkImageCreateInfo, *const c_void, *mut VkImage) -> VkResult;
type PfnDestroyImage = unsafe extern "C" fn(VkDevice, VkImage, *const c_void);
type PfnGetImageMemoryRequirements =
    unsafe extern "C" fn(VkDevice, VkImage, *mut VkMemoryRequirements);
type PfnBindImageMemory =
    unsafe extern "C" fn(VkDevice, VkImage, VkDeviceMemory, VkDeviceSize) -> VkResult;
type PfnAllocateMemory = unsafe extern "C" fn(
    VkDevice,
    *const VkMemoryAllocateInfo,
    *const c_void,
    *mut VkDeviceMemory,
) -> VkResult;
type PfnFreeMemory = unsafe extern "C" fn(VkDevice, VkDeviceMemory, *const c_void);
type PfnMapMemory = unsafe extern "C" fn(
    VkDevice,
    VkDeviceMemory,
    VkDeviceSize,
    VkDeviceSize,
    VkFlags,
    *mut *mut c_void,
) -> VkResult;
type PfnUnmapMemory = unsafe extern "C" fn(VkDevice, VkDeviceMemory);
type PfnCreateCommandPool = unsafe extern "C" fn(
    VkDevice,
    *const VkCommandPoolCreateInfo,
    *const c_void,
    *mut VkCommandPool,
) -> VkResult;
type PfnDestroyCommandPool = unsafe extern "C" fn(VkDevice, VkCommandPool, *const c_void);
type PfnAllocateCommandBuffers =
    unsafe extern "C" fn(VkDevice, *const VkCommandBufferAllocateInfo, *mut VkCommandBuffer) -> VkResult;
type PfnBeginCommandBuffer =
    unsafe extern "C" fn(VkCommandBuffer, *const VkCommandBufferBeginInfo) -> VkResult;
type PfnEndCommandBuffer = unsafe extern "C" fn(VkCommandBuffer) -> VkResult;
type PfnResetCommandBuffer = unsafe extern "C" fn(VkCommandBuffer, VkFlags) -> VkResult;
type PfnCmdPipelineBarrier = unsafe extern "C" fn(
    VkCommandBuffer,
    VkFlags,
    VkFlags,
    VkFlags,
    u32,
    *const c_void,
    u32,
    *const c_void,
    u32,
    *const VkImageMemoryBarrier,
);
type PfnCmdCopyBufferToImage = unsafe extern "C" fn(
    VkCommandBuffer,
    VkBuffer,
    VkImage,
    u32,
    u32,
    *const VkBufferImageCopy,
);
type PfnCmdBlitImage = unsafe extern "C" fn(
    VkCommandBuffer,
    VkImage,
    u32,
    VkImage,
    u32,
    u32,
    *const VkImageBlit,
    u32,
);
type PfnCreateSemaphore = unsafe extern "C" fn(
    VkDevice,
    *const VkSemaphoreCreateInfo,
    *const c_void,
    *mut VkSemaphore,
) -> VkResult;
type PfnDestroySemaphore = unsafe extern "C" fn(VkDevice, VkSemaphore, *const c_void);
type PfnCreateFence =
    unsafe extern "C" fn(VkDevice, *const VkFenceCreateInfo, *const c_void, *mut VkFence) -> VkResult;
type PfnDestroyFence = unsafe extern "C" fn(VkDevice, VkFence, *const c_void);
type PfnWaitForFences =
    unsafe extern "C" fn(VkDevice, u32, *const VkFence, VkBool32, u64) -> VkResult;
type PfnResetFences = unsafe extern "C" fn(VkDevice, u32, *const VkFence) -> VkResult;
type PfnQueueSubmit =
    unsafe extern "C" fn(VkQueue, u32, *const VkSubmitInfo, VkFence) -> VkResult;

type PfnXOpenDisplay = unsafe extern "C" fn(*const c_char) -> *mut c_void;
type PfnXCloseDisplay = unsafe extern "C" fn(*mut c_void) -> c_int;

#[derive(Clone, Copy)]
pub(super) struct VkFns {
    destroy_instance: PfnDestroyInstance,
    enumerate_physical_devices: PfnEnumeratePhysicalDevices,
    get_physical_device_properties: PfnGetPhysicalDeviceProperties,
    get_physical_device_memory_properties: PfnGetPhysicalDeviceMemoryProperties,
    get_physical_device_queue_family_properties: PfnGetPhysicalDeviceQueueFamilyProperties,
    create_xlib_surface: Option<PfnCreateXlibSurfaceKHR>,
    create_wayland_surface: Option<PfnCreateWaylandSurfaceKHR>,
    destroy_surface: PfnDestroySurfaceKHR,
    get_surface_support: PfnGetPhysicalDeviceSurfaceSupportKHR,
    get_surface_capabilities: PfnGetPhysicalDeviceSurfaceCapabilitiesKHR,
    get_surface_formats: PfnGetPhysicalDeviceSurfaceFormatsKHR,
    get_surface_present_modes: PfnGetPhysicalDeviceSurfacePresentModesKHR,
    create_device: PfnCreateDevice,
    destroy_device: PfnDestroyDevice,
    device_wait_idle: PfnDeviceWaitIdle,
    get_device_queue: PfnGetDeviceQueue,
    create_swapchain: PfnCreateSwapchainKHR,
    destroy_swapchain: PfnDestroySwapchainKHR,
    get_swapchain_images: PfnGetSwapchainImagesKHR,
    acquire_next_image: PfnAcquireNextImageKHR,
    queue_present: PfnQueuePresentKHR,
    create_buffer: PfnCreateBuffer,
    destroy_buffer: PfnDestroyBuffer,
    get_buffer_mem_req: PfnGetBufferMemoryRequirements,
    bind_buffer_mem: PfnBindBufferMemory,
    pub(super) create_image: PfnCreateImage,
    pub(super) destroy_image: PfnDestroyImage,
    pub(super) get_image_mem_req: PfnGetImageMemoryRequirements,
    pub(super) bind_image_mem: PfnBindImageMemory,
    pub(super) allocate_memory: PfnAllocateMemory,
    pub(super) free_memory: PfnFreeMemory,
    map_memory: PfnMapMemory,
    unmap_memory: PfnUnmapMemory,
    create_command_pool: PfnCreateCommandPool,
    destroy_command_pool: PfnDestroyCommandPool,
    allocate_command_buffers: PfnAllocateCommandBuffers,
    begin_command_buffer: PfnBeginCommandBuffer,
    end_command_buffer: PfnEndCommandBuffer,
    reset_command_buffer: PfnResetCommandBuffer,
    cmd_pipeline_barrier: PfnCmdPipelineBarrier,
    pub(super) cmd_copy_buffer_to_image: PfnCmdCopyBufferToImage,
    cmd_blit_image: PfnCmdBlitImage,
    create_semaphore: PfnCreateSemaphore,
    destroy_semaphore: PfnDestroySemaphore,
    create_fence: PfnCreateFence,
    destroy_fence: PfnDestroyFence,
    wait_for_fences: PfnWaitForFences,
    reset_fences: PfnResetFences,
    queue_submit: PfnQueueSubmit,
}

unsafe fn load_proc<T: Copy>(
    get_proc: PfnGetInstanceProcAddr,
    instance: VkInstance,
    name: &'static [u8],
) -> Result<T, GpuError> {
    let ptr = unsafe { get_proc(instance, name.as_ptr().cast()) };
    if ptr.is_null() {
        let label = CStr::from_bytes_with_nul(name)
            .map(|s| s.to_string_lossy())
            .unwrap_or_default();
        return Err(GpuError(format!("missing Vulkan symbol {label}")));
    }
    Ok(unsafe { std::mem::transmute_copy(&ptr) })
}

fn device_rank(device_type: u32) -> u8 {
    match device_type {
        VK_PHYSICAL_DEVICE_TYPE_DISCRETE_GPU => 4,
        VK_PHYSICAL_DEVICE_TYPE_INTEGRATED_GPU => 3,
        VK_PHYSICAL_DEVICE_TYPE_VIRTUAL_GPU => 2,
        _ => 1,
    }
}

fn device_is_hardware(device_type: u32) -> bool {
    matches!(
        device_type,
        VK_PHYSICAL_DEVICE_TYPE_DISCRETE_GPU
            | VK_PHYSICAL_DEVICE_TYPE_INTEGRATED_GPU
            | VK_PHYSICAL_DEVICE_TYPE_VIRTUAL_GPU
    )
}

fn device_name(props: &VkPhysicalDevicePropertiesRaw) -> String {
    unsafe { CStr::from_ptr(props.device_name.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}

fn create_instance_raw(
    surface_ext: Option<&'static [u8]>,
) -> Result<(Library, VkInstance, PfnGetInstanceProcAddr), GpuError> {
    let lib = unsafe { Library::new("libvulkan.so.1") }
        .map_err(|e| GpuError(format!("libvulkan.so.1 unavailable: {e}")))?;
    let get_proc: PfnGetInstanceProcAddr = unsafe {
        *lib.get::<PfnGetInstanceProcAddr>(b"vkGetInstanceProcAddr\0")
            .map_err(|e| GpuError(format!("vkGetInstanceProcAddr missing: {e}")))?
    };
    let create_instance: PfnCreateInstance =
        unsafe { load_proc(get_proc, ptr::null_mut(), b"vkCreateInstance\0") }?;

    let app_name = b"HexTk\0";
    let app_info = VkApplicationInfo {
        s_type: VK_STYPE_APPLICATION_INFO,
        p_next: ptr::null(),
        p_application_name: app_name.as_ptr().cast(),
        application_version: 1,
        p_engine_name: app_name.as_ptr().cast(),
        engine_version: 1,
        api_version: VK_API_VERSION_1_0,
    };
    let exts = [
        b"VK_KHR_surface\0".as_ptr().cast::<c_char>(),
        surface_ext
            .unwrap_or(b"VK_KHR_xlib_surface\0")
            .as_ptr()
            .cast::<c_char>(),
    ];
    let create_info = VkInstanceCreateInfo {
        s_type: VK_STYPE_INSTANCE_CREATE_INFO,
        p_next: ptr::null(),
        flags: 0,
        p_application_info: &app_info,
        enabled_layer_count: 0,
        pp_enabled_layer_names: ptr::null(),
        enabled_extension_count: if surface_ext.is_some() { exts.len() as u32 } else { 0 },
        pp_enabled_extension_names: if surface_ext.is_some() {
            exts.as_ptr()
        } else {
            ptr::null()
        },
    };
    let mut instance = ptr::null_mut();
    let res = unsafe { create_instance(&create_info, ptr::null(), &mut instance) };
    if res != VK_SUCCESS || instance.is_null() {
        return Err(GpuError(format!("vkCreateInstance failed ({res})")));
    }
    Ok((lib, instance, get_proc))
}

pub(super) fn probe() -> Option<GpuDeviceInfo> {
    let (_lib, instance, get_proc) = create_instance_raw(None).ok()?;
    let destroy_instance: PfnDestroyInstance =
        unsafe { load_proc(get_proc, instance, b"vkDestroyInstance\0") }.ok()?;
    let enum_devs: PfnEnumeratePhysicalDevices =
        unsafe { load_proc(get_proc, instance, b"vkEnumeratePhysicalDevices\0") }.ok()?;
    let get_props: PfnGetPhysicalDeviceProperties =
        unsafe { load_proc(get_proc, instance, b"vkGetPhysicalDeviceProperties\0") }.ok()?;

    let mut count = 0u32;
    let res = unsafe { enum_devs(instance, &mut count, ptr::null_mut()) };
    let mut best: Option<(u8, GpuDeviceInfo)> = None;
    if res == VK_SUCCESS && count > 0 {
        let mut devs = vec![ptr::null_mut(); count as usize];
        if unsafe { enum_devs(instance, &mut count, devs.as_mut_ptr()) } == VK_SUCCESS {
            for dev in devs {
                let mut props: VkPhysicalDevicePropertiesRaw = unsafe { zeroed() };
                unsafe { get_props(dev, &mut props) };
                let rank = device_rank(props.device_type);
                let info = GpuDeviceInfo {
                    backend: GpuBackendKind::Vulkan,
                    name: device_name(&props),
                    hardware: device_is_hardware(props.device_type),
                };
                if best.as_ref().is_none_or(|(r, _)| rank > *r) {
                    best = Some((rank, info));
                }
            }
        }
    }
    unsafe { destroy_instance(instance, ptr::null()) };
    best.map(|(_, info)| info)
}

struct VulkanSharedDevice {
    _vk_lib: Library,
    _x11_lib: Option<Library>,
    x_close_display: Option<PfnXCloseDisplay>,
    display: *mut c_void,
    display_key: String,
    fns: VkFns,
    vk2d_fns: Option<super::vulkan_2d::Vk2dFns>,
    instance: VkInstance,
    physical: VkPhysicalDevice,
    mem_props: VkPhysicalDeviceMemoryPropertiesRaw,
    device: VkDevice,
    queue: VkQueue,
    queue_family: u32,
    info: GpuDeviceInfo,
}

impl Drop for VulkanSharedDevice {
    fn drop(&mut self) {
        unsafe {
            if !self.device.is_null() {
                let _ = (self.fns.device_wait_idle)(self.device);
                (self.fns.destroy_device)(self.device, ptr::null());
            }
            if !self.instance.is_null() {
                (self.fns.destroy_instance)(self.instance, ptr::null());
            }
            if let Some(close) = self.x_close_display {
                if !self.display.is_null() {
                    close(self.display);
                }
            }
        }
    }
}

std::thread_local! {
    static SHARED_VULKAN: std::cell::RefCell<Option<std::rc::Rc<VulkanSharedDevice>>> =
        const { std::cell::RefCell::new(None) };
}

impl VulkanSharedDevice {
    fn load_fns(
        get_proc: PfnGetInstanceProcAddr,
        instance: VkInstance,
        wayland: bool,
    ) -> Result<VkFns, GpuError> {
        unsafe {
            Ok(VkFns {
                destroy_instance: load_proc(get_proc, instance, b"vkDestroyInstance\0")?,
                enumerate_physical_devices: load_proc(get_proc, instance, b"vkEnumeratePhysicalDevices\0")?,
                get_physical_device_properties: load_proc(get_proc, instance, b"vkGetPhysicalDeviceProperties\0")?,
                get_physical_device_memory_properties: load_proc(get_proc, instance, b"vkGetPhysicalDeviceMemoryProperties\0")?,
                get_physical_device_queue_family_properties: load_proc(get_proc, instance, b"vkGetPhysicalDeviceQueueFamilyProperties\0")?,
                create_xlib_surface: if !wayland {
                    Some(load_proc(get_proc, instance, b"vkCreateXlibSurfaceKHR\0")?)
                } else {
                    None
                },
                create_wayland_surface: if wayland {
                    Some(load_proc(get_proc, instance, b"vkCreateWaylandSurfaceKHR\0")?)
                } else {
                    None
                },
                destroy_surface: load_proc(get_proc, instance, b"vkDestroySurfaceKHR\0")?,
                get_surface_support: load_proc(get_proc, instance, b"vkGetPhysicalDeviceSurfaceSupportKHR\0")?,
                get_surface_capabilities: load_proc(get_proc, instance, b"vkGetPhysicalDeviceSurfaceCapabilitiesKHR\0")?,
                get_surface_formats: load_proc(get_proc, instance, b"vkGetPhysicalDeviceSurfaceFormatsKHR\0")?,
                get_surface_present_modes: load_proc(get_proc, instance, b"vkGetPhysicalDeviceSurfacePresentModesKHR\0")?,
                create_device: load_proc(get_proc, instance, b"vkCreateDevice\0")?,
                destroy_device: load_proc(get_proc, instance, b"vkDestroyDevice\0")?,
                device_wait_idle: load_proc(get_proc, instance, b"vkDeviceWaitIdle\0")?,
                get_device_queue: load_proc(get_proc, instance, b"vkGetDeviceQueue\0")?,
                create_swapchain: load_proc(get_proc, instance, b"vkCreateSwapchainKHR\0")?,
                destroy_swapchain: load_proc(get_proc, instance, b"vkDestroySwapchainKHR\0")?,
                get_swapchain_images: load_proc(get_proc, instance, b"vkGetSwapchainImagesKHR\0")?,
                acquire_next_image: load_proc(get_proc, instance, b"vkAcquireNextImageKHR\0")?,
                queue_present: load_proc(get_proc, instance, b"vkQueuePresentKHR\0")?,
                create_buffer: load_proc(get_proc, instance, b"vkCreateBuffer\0")?,
                destroy_buffer: load_proc(get_proc, instance, b"vkDestroyBuffer\0")?,
                get_buffer_mem_req: load_proc(get_proc, instance, b"vkGetBufferMemoryRequirements\0")?,
                bind_buffer_mem: load_proc(get_proc, instance, b"vkBindBufferMemory\0")?,
                create_image: load_proc(get_proc, instance, b"vkCreateImage\0")?,
                destroy_image: load_proc(get_proc, instance, b"vkDestroyImage\0")?,
                get_image_mem_req: load_proc(get_proc, instance, b"vkGetImageMemoryRequirements\0")?,
                bind_image_mem: load_proc(get_proc, instance, b"vkBindImageMemory\0")?,
                allocate_memory: load_proc(get_proc, instance, b"vkAllocateMemory\0")?,
                free_memory: load_proc(get_proc, instance, b"vkFreeMemory\0")?,
                map_memory: load_proc(get_proc, instance, b"vkMapMemory\0")?,
                unmap_memory: load_proc(get_proc, instance, b"vkUnmapMemory\0")?,
                create_command_pool: load_proc(get_proc, instance, b"vkCreateCommandPool\0")?,
                destroy_command_pool: load_proc(get_proc, instance, b"vkDestroyCommandPool\0")?,
                allocate_command_buffers: load_proc(get_proc, instance, b"vkAllocateCommandBuffers\0")?,
                begin_command_buffer: load_proc(get_proc, instance, b"vkBeginCommandBuffer\0")?,
                end_command_buffer: load_proc(get_proc, instance, b"vkEndCommandBuffer\0")?,
                reset_command_buffer: load_proc(get_proc, instance, b"vkResetCommandBuffer\0")?,
                cmd_pipeline_barrier: load_proc(get_proc, instance, b"vkCmdPipelineBarrier\0")?,
                cmd_copy_buffer_to_image: load_proc(get_proc, instance, b"vkCmdCopyBufferToImage\0")?,
                cmd_blit_image: load_proc(get_proc, instance, b"vkCmdBlitImage\0")?,
                create_semaphore: load_proc(get_proc, instance, b"vkCreateSemaphore\0")?,
                destroy_semaphore: load_proc(get_proc, instance, b"vkDestroySemaphore\0")?,
                create_fence: load_proc(get_proc, instance, b"vkCreateFence\0")?,
                destroy_fence: load_proc(get_proc, instance, b"vkDestroyFence\0")?,
                wait_for_fences: load_proc(get_proc, instance, b"vkWaitForFences\0")?,
                reset_fences: load_proc(get_proc, instance, b"vkResetFences\0")?,
                queue_submit: load_proc(get_proc, instance, b"vkQueueSubmit\0")?,
            })
        }
    }

    fn finish_device(
        vk_lib: Library,
        x11_lib: Option<Library>,
        x_close_display: Option<PfnXCloseDisplay>,
        display: *mut c_void,
        display_key: String,
        get_proc: PfnGetInstanceProcAddr,
        instance: VkInstance,
        fns: VkFns,
        surface: VkSurfaceKHR,
    ) -> Result<(std::rc::Rc<Self>, VkSurfaceKHR), GpuError> {
        let cleanup = |destroy_surf: bool| unsafe {
            if destroy_surf && surface != 0 {
                (fns.destroy_surface)(instance, surface, ptr::null());
            }
            if let Some(close) = x_close_display {
                if !display.is_null() {
                    close(display);
                }
            }
            (fns.destroy_instance)(instance, ptr::null());
        };

        let (physical, queue_family, info) = match select_physical_device(&fns, instance, surface) {
            Ok(found) => found,
            Err(err) => {
                cleanup(true);
                return Err(err);
            }
        };

        let mut mem_props: VkPhysicalDeviceMemoryPropertiesRaw = unsafe { zeroed() };
        unsafe { (fns.get_physical_device_memory_properties)(physical, &mut mem_props) };

        let priority = 1.0f32;
        let qci = VkDeviceQueueCreateInfo {
            s_type: VK_STYPE_DEVICE_QUEUE_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
            queue_family_index: queue_family,
            queue_count: 1,
            p_queue_priorities: &priority,
        };
        let swapchain_ext = b"VK_KHR_swapchain\0".as_ptr().cast::<c_char>();
        let dci = VkDeviceCreateInfo {
            s_type: VK_STYPE_DEVICE_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
            queue_create_info_count: 1,
            p_queue_create_infos: &qci,
            enabled_layer_count: 0,
            pp_enabled_layer_names: ptr::null(),
            enabled_extension_count: 1,
            pp_enabled_extension_names: &swapchain_ext,
            p_enabled_features: ptr::null(),
        };
        let mut device = ptr::null_mut();
        let res = unsafe { (fns.create_device)(physical, &dci, ptr::null(), &mut device) };
        if res != VK_SUCCESS || device.is_null() {
            cleanup(true);
            return Err(GpuError(format!("vkCreateDevice failed ({res})")));
        }
        let mut queue = ptr::null_mut();
        unsafe { (fns.get_device_queue)(device, queue_family, 0, &mut queue) };

        let vk2d_fns = unsafe { super::vulkan_2d::Vk2dFns::load_all(get_proc, instance).ok() };
        let shared = std::rc::Rc::new(Self {
            _vk_lib: vk_lib,
            _x11_lib: x11_lib,
            x_close_display,
            display,
            display_key,
            fns,
            vk2d_fns,
            instance,
            physical,
            mem_props,
            device,
            queue,
            queue_family,
            info,
        });
        SHARED_VULKAN.with(|slot| *slot.borrow_mut() = Some(shared.clone()));
        Ok((shared, surface))
    }

    fn verify_existing_surface(
        existing: &std::rc::Rc<Self>,
        surface: VkSurfaceKHR,
    ) -> Result<(), GpuError> {
        let mut supported = 0u32;
        let sres = unsafe {
            (existing.fns.get_surface_support)(
                existing.physical,
                existing.queue_family,
                surface,
                &mut supported,
            )
        };
        if sres != VK_SUCCESS || supported == 0 {
            unsafe {
                (existing.fns.destroy_surface)(existing.instance, surface, ptr::null());
            }
            return Err(GpuError("surface incompatible with shared Vulkan queue".into()));
        }
        Ok(())
    }

    fn acquire(
        display_name: Option<&str>,
        first_window_id: u32,
    ) -> Result<(std::rc::Rc<Self>, VkSurfaceKHR), GpuError> {
        let key = format!("x11:{}", display_name.unwrap_or(""));
        if let Some(existing) = SHARED_VULKAN.with(|slot| {
            slot.borrow()
                .as_ref()
                .filter(|s| s.display_key == key)
                .cloned()
        }) {
            let create_xlib = existing
                .fns
                .create_xlib_surface
                .ok_or_else(|| GpuError("shared Vulkan instance has no Xlib WSI".into()))?;
            let surf_ci = VkXlibSurfaceCreateInfoKHR {
                s_type: VK_STYPE_XLIB_SURFACE_CREATE_INFO_KHR,
                p_next: ptr::null(),
                flags: 0,
                dpy: existing.display,
                window: c_ulong::from(first_window_id),
            };
            let mut surface = 0u64;
            let res = unsafe { create_xlib(existing.instance, &surf_ci, ptr::null(), &mut surface) };
            if res != VK_SUCCESS || surface == 0 {
                return Err(GpuError(format!("vkCreateXlibSurfaceKHR failed ({res})")));
            }
            Self::verify_existing_surface(&existing, surface)?;
            return Ok((existing, surface));
        }

        let (vk_lib, instance, get_proc) = create_instance_raw(Some(b"VK_KHR_xlib_surface\0"))?;
        let fns = Self::load_fns(get_proc, instance, false)?;

        let x11_lib = unsafe { Library::new("libX11.so.6") }.map_err(|e| {
            unsafe { (fns.destroy_instance)(instance, ptr::null()) };
            GpuError(format!("libX11.so.6 unavailable: {e}"))
        })?;
        let x_open: PfnXOpenDisplay = unsafe {
            *x11_lib
                .get::<PfnXOpenDisplay>(b"XOpenDisplay\0")
                .map_err(|e| {
                    (fns.destroy_instance)(instance, ptr::null());
                    GpuError(format!("XOpenDisplay missing: {e}"))
                })?
        };
        let x_close_display: PfnXCloseDisplay = unsafe {
            *x11_lib
                .get::<PfnXCloseDisplay>(b"XCloseDisplay\0")
                .map_err(|e| {
                    (fns.destroy_instance)(instance, ptr::null());
                    GpuError(format!("XCloseDisplay missing: {e}"))
                })?
        };
        let cname = display_name.and_then(|s| CString::new(s).ok());
        let display = unsafe { x_open(cname.as_ref().map_or(ptr::null(), |s| s.as_ptr())) };
        if display.is_null() {
            unsafe { (fns.destroy_instance)(instance, ptr::null()) };
            return Err(GpuError("XOpenDisplay failed".into()));
        }

        let create_xlib = fns
            .create_xlib_surface
            .ok_or_else(|| GpuError("vkCreateXlibSurfaceKHR missing".into()))?;
        let surf_ci = VkXlibSurfaceCreateInfoKHR {
            s_type: VK_STYPE_XLIB_SURFACE_CREATE_INFO_KHR,
            p_next: ptr::null(),
            flags: 0,
            dpy: display,
            window: c_ulong::from(first_window_id),
        };
        let mut surface = 0u64;
        let res = unsafe { create_xlib(instance, &surf_ci, ptr::null(), &mut surface) };
        if res != VK_SUCCESS || surface == 0 {
            unsafe {
                x_close_display(display);
                (fns.destroy_instance)(instance, ptr::null());
            }
            return Err(GpuError(format!("vkCreateXlibSurfaceKHR failed ({res})")));
        }

        Self::finish_device(
            vk_lib,
            Some(x11_lib),
            Some(x_close_display),
            display,
            key,
            get_proc,
            instance,
            fns,
            surface,
        )
    }

    fn acquire_wayland(
        wl_display: *mut c_void,
        wl_surface: *mut c_void,
    ) -> Result<(std::rc::Rc<Self>, VkSurfaceKHR), GpuError> {
        if wl_display.is_null() || wl_surface.is_null() {
            return Err(GpuError("null Wayland display or surface".into()));
        }
        let key = format!("wayland:{wl_display:p}");
        if let Some(existing) = SHARED_VULKAN.with(|slot| {
            slot.borrow()
                .as_ref()
                .filter(|s| s.display_key == key)
                .cloned()
        }) {
            let create_wl = existing
                .fns
                .create_wayland_surface
                .ok_or_else(|| GpuError("shared Vulkan instance has no Wayland WSI".into()))?;
            let surf_ci = VkWaylandSurfaceCreateInfoKHR {
                s_type: VK_STYPE_WAYLAND_SURFACE_CREATE_INFO_KHR,
                p_next: ptr::null(),
                flags: 0,
                display: wl_display,
                surface: wl_surface,
            };
            let mut surface = 0u64;
            let res = unsafe { create_wl(existing.instance, &surf_ci, ptr::null(), &mut surface) };
            if res != VK_SUCCESS || surface == 0 {
                return Err(GpuError(format!("vkCreateWaylandSurfaceKHR failed ({res})")));
            }
            Self::verify_existing_surface(&existing, surface)?;
            return Ok((existing, surface));
        }

        let (vk_lib, instance, get_proc) = create_instance_raw(Some(b"VK_KHR_wayland_surface\0"))?;
        let fns = Self::load_fns(get_proc, instance, true)?;
        let create_wl = fns
            .create_wayland_surface
            .ok_or_else(|| GpuError("vkCreateWaylandSurfaceKHR missing".into()))?;
        let surf_ci = VkWaylandSurfaceCreateInfoKHR {
            s_type: VK_STYPE_WAYLAND_SURFACE_CREATE_INFO_KHR,
            p_next: ptr::null(),
            flags: 0,
            display: wl_display,
            surface: wl_surface,
        };
        let mut surface = 0u64;
        let res = unsafe { create_wl(instance, &surf_ci, ptr::null(), &mut surface) };
        if res != VK_SUCCESS || surface == 0 {
            unsafe { (fns.destroy_instance)(instance, ptr::null()) };
            return Err(GpuError(format!("vkCreateWaylandSurfaceKHR failed ({res})")));
        }

        Self::finish_device(
            vk_lib,
            None,
            None,
            wl_display,
            key,
            get_proc,
            instance,
            fns,
            surface,
        )
    }
}

pub(super) struct VulkanWindow {
    _shared: std::rc::Rc<VulkanSharedDevice>,
    pub(super) fns: VkFns,
    instance: VkInstance,
    surface: VkSurfaceKHR,
    physical: VkPhysicalDevice,
    mem_props: VkPhysicalDeviceMemoryPropertiesRaw,
    pub(super) device: VkDevice,
    queue: VkQueue,
    swapchain: VkSwapchainKHR,
    swapchain_images: Vec<VkImage>,
    swapchain_format: u32,
    extent: VkExtent2D,
    command_pool: VkCommandPool,
    command_buffer: VkCommandBuffer,
    image_available: VkSemaphore,
    render_finished: VkSemaphore,
    in_flight: VkFence,
    pub(super) staging_buf: VkBuffer,
    staging_mem: VkDeviceMemory,
    pub(super) staging_ptr: *mut u8,
    staging_size: VkDeviceSize,
    // Persistent device-local R8G8B8A8_UNORM backing image: serves as both the Vulkan 2D
    // render target and partial dirty-rect staging target before vkCmdBlitImage to swapchain.
    pub(super) rgba_image: VkImage,
    rgba_mem: VkDeviceMemory,
    rgba_extent: VkExtent2D,
    pub(super) rgba_image_initialized: bool,
    pub(super) vk2d: Option<super::vulkan_2d::Vulkan2dState>,
}

impl VulkanWindow {
    fn from_shared(
        shared: std::rc::Rc<VulkanSharedDevice>,
        surface: VkSurfaceKHR,
        width: u32,
        height: u32,
    ) -> Result<(Self, GpuDeviceInfo), GpuError> {
        let info = shared.info.clone();
        let queue_family = shared.queue_family;
        let vk2d_fns = shared.vk2d_fns;
        let mut win = Self {
            fns: shared.fns,
            instance: shared.instance,
            surface,
            physical: shared.physical,
            mem_props: shared.mem_props,
            device: shared.device,
            queue: shared.queue,
            _shared: shared,
            swapchain: 0,
            swapchain_images: Vec::new(),
            swapchain_format: VK_FORMAT_B8G8R8A8_UNORM,
            extent: VkExtent2D { width: 0, height: 0 },
            command_pool: 0,
            command_buffer: ptr::null_mut(),
            image_available: 0,
            render_finished: 0,
            in_flight: 0,
            staging_buf: 0,
            staging_mem: 0,
            staging_ptr: ptr::null_mut(),
            staging_size: 0,
            rgba_image: 0,
            rgba_mem: 0,
            rgba_extent: VkExtent2D { width: 0, height: 0 },
            rgba_image_initialized: false,
            vk2d: None,
        };
        win.init_sync_and_commands(queue_family)?;
        win.recreate_swapchain(width.max(1), height.max(1), false)?;
        if let Some(fns2d) = vk2d_fns {
            win.vk2d = super::vulkan_2d::Vulkan2dState::new(&win, fns2d).ok();
        }
        Ok((win, info))
    }

    pub(super) fn new(
        display_name: Option<&str>,
        window_id: u32,
        width: u32,
        height: u32,
    ) -> Result<(Self, GpuDeviceInfo), GpuError> {
        let (shared, surface) = VulkanSharedDevice::acquire(display_name, window_id)?;
        Self::from_shared(shared, surface, width, height)
    }

    pub(super) fn new_wayland(
        wl_display: *mut c_void,
        wl_surface: *mut c_void,
        width: u32,
        height: u32,
    ) -> Result<(Self, GpuDeviceInfo), GpuError> {
        let (shared, surface) = VulkanSharedDevice::acquire_wayland(wl_display, wl_surface)?;
        Self::from_shared(shared, surface, width, height)
    }

    pub(super) fn supports_draw_list(&self) -> bool {
        self.vk2d.is_some()
    }

    pub(super) fn needs_full_redraw(&self, width: u32, height: u32) -> bool {
        !self.rgba_image_initialized
            || self.rgba_extent.width != width
            || self.rgba_extent.height != height
    }

    pub(super) fn render_draw_list(
        &mut self,
        list: &super::scene::GpuDrawList,
        present: bool,
    ) -> Result<(), GpuError> {
        super::vulkan_2d::Vulkan2dState::render(self, list, present)
    }

    // An intermediate pass writes only to the persistent image. Reuse the
    // frame fence for staging lifetime, without acquiring a swapchain image.
    pub(super) fn submit_offscreen(&self) -> Result<(), GpuError> {
        unsafe {
            let end = (self.fns.end_command_buffer)(self.command_buffer);
            if end != VK_SUCCESS {
                return Err(GpuError(format!("vkEndCommandBuffer failed ({end})")));
            }
            let submit = VkSubmitInfo {
                s_type: VK_STYPE_SUBMIT_INFO,
                p_next: ptr::null(),
                wait_semaphore_count: 0,
                p_wait_semaphores: ptr::null(),
                p_wait_dst_stage_mask: ptr::null(),
                command_buffer_count: 1,
                p_command_buffers: &self.command_buffer,
                signal_semaphore_count: 0,
                p_signal_semaphores: ptr::null(),
            };
            let result = (self.fns.queue_submit)(self.queue, 1, &submit, self.in_flight);
            if result != VK_SUCCESS {
                return Err(GpuError(format!("vkQueueSubmit failed ({result})")));
            }
        }
        Ok(())
    }

    pub(super) fn wait_previous_frame(&self) {
        unsafe {
            let _ = (self.fns.wait_for_fences)(self.device, 1, &self.in_flight, 1, u64::MAX);
        }
    }

    pub(super) fn acquire_swap_image(
        &mut self,
        width: u32,
        height: u32,
        alpha: bool,
    ) -> Result<(u32, VkImage), GpuError> {
        if self.extent.width != width || self.extent.height != height {
            self.recreate_swapchain(width, height, alpha)?;
        }
        let mut image_index = 0u32;
        let acq = unsafe {
            (self.fns.acquire_next_image)(
                self.device,
                self.swapchain,
                u64::MAX,
                self.image_available,
                0,
                &mut image_index,
            )
        };
        if acq == VK_ERROR_OUT_OF_DATE_KHR {
            self.recreate_swapchain(width, height, alpha)?;
            let acq2 = unsafe {
                (self.fns.acquire_next_image)(
                    self.device,
                    self.swapchain,
                    u64::MAX,
                    self.image_available,
                    0,
                    &mut image_index,
                )
            };
            if acq2 != VK_SUCCESS && acq2 != VK_SUBOPTIMAL_KHR {
                return Err(GpuError(format!("vkAcquireNextImageKHR failed ({acq2})")));
            }
        } else if acq != VK_SUCCESS && acq != VK_SUBOPTIMAL_KHR {
            return Err(GpuError(format!("vkAcquireNextImageKHR failed ({acq})")));
        }
        let swap_image = *self
            .swapchain_images
            .get(image_index as usize)
            .ok_or_else(|| GpuError("swapchain image index out of range".into()))?;
        Ok((image_index, swap_image))
    }

    pub(super) fn begin_one_time_command(&self) -> VkCommandBuffer {
        unsafe {
            let _ = (self.fns.reset_fences)(self.device, 1, &self.in_flight);
            let _ = (self.fns.reset_command_buffer)(self.command_buffer, 0);
            let begin = VkCommandBufferBeginInfo {
                s_type: VK_STYPE_COMMAND_BUFFER_BEGIN_INFO,
                p_next: ptr::null(),
                flags: VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
                p_inheritance_info: ptr::null(),
            };
            (self.fns.begin_command_buffer)(self.command_buffer, &begin);
        }
        self.command_buffer
    }

    pub(super) fn blit_rgba_and_present(
        &mut self,
        swap_image: VkImage,
        image_index: u32,
        width: u32,
        height: u32,
        alpha: bool,
    ) -> Result<(), GpuError> {
        let subres = VkImageSubresourceRange {
            aspect_mask: VK_IMAGE_ASPECT_COLOR_BIT,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        };
        let layers = VkImageSubresourceLayers {
            aspect_mask: VK_IMAGE_ASPECT_COLOR_BIT,
            mip_level: 0,
            base_array_layer: 0,
            layer_count: 1,
        };
        unsafe {
            self.barrier(
                swap_image,
                subres,
                VK_IMAGE_LAYOUT_UNDEFINED,
                VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                0,
                VK_ACCESS_TRANSFER_WRITE_BIT,
                VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                VK_PIPELINE_STAGE_TRANSFER_BIT,
            );
            let blit = VkImageBlit {
                src_subresource: layers,
                src_offsets: [
                    VkOffset3D { x: 0, y: 0, z: 0 },
                    VkOffset3D {
                        x: width as i32,
                        y: height as i32,
                        z: 1,
                    },
                ],
                dst_subresource: layers,
                dst_offsets: [
                    VkOffset3D { x: 0, y: 0, z: 0 },
                    VkOffset3D {
                        x: self.extent.width as i32,
                        y: self.extent.height as i32,
                        z: 1,
                    },
                ],
            };
            (self.fns.cmd_blit_image)(
                self.command_buffer,
                self.rgba_image,
                VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                swap_image,
                VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                1,
                &blit,
                0,
            );
            self.barrier(
                swap_image,
                subres,
                VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                VK_IMAGE_LAYOUT_PRESENT_SRC_KHR,
                VK_ACCESS_TRANSFER_WRITE_BIT,
                0,
                VK_PIPELINE_STAGE_TRANSFER_BIT,
                VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT,
            );
            (self.fns.end_command_buffer)(self.command_buffer);

            let wait_stage = VK_PIPELINE_STAGE_TRANSFER_BIT;
            let submit = VkSubmitInfo {
                s_type: VK_STYPE_SUBMIT_INFO,
                p_next: ptr::null(),
                wait_semaphore_count: 1,
                p_wait_semaphores: &self.image_available,
                p_wait_dst_stage_mask: &wait_stage,
                command_buffer_count: 1,
                p_command_buffers: &self.command_buffer,
                signal_semaphore_count: 1,
                p_signal_semaphores: &self.render_finished,
            };
            let res = (self.fns.queue_submit)(self.queue, 1, &submit, self.in_flight);
            if res != VK_SUCCESS {
                return Err(GpuError(format!("vkQueueSubmit failed ({res})")));
            }
            let present = VkPresentInfoKHR {
                s_type: VK_STYPE_PRESENT_INFO_KHR,
                p_next: ptr::null(),
                wait_semaphore_count: 1,
                p_wait_semaphores: &self.render_finished,
                swapchain_count: 1,
                p_swapchains: &self.swapchain,
                p_image_indices: &image_index,
                p_results: ptr::null_mut(),
            };
            let pres = (self.fns.queue_present)(self.queue, &present);
            if pres == VK_ERROR_OUT_OF_DATE_KHR || pres == VK_SUBOPTIMAL_KHR {
                let _ = self.recreate_swapchain(width, height, alpha);
            } else if pres != VK_SUCCESS {
                return Err(GpuError(format!("vkQueuePresentKHR failed ({pres})")));
            }
        }
        Ok(())
    }

    fn init_sync_and_commands(&mut self, queue_family: u32) -> Result<(), GpuError> {
        let pool_ci = VkCommandPoolCreateInfo {
            s_type: VK_STYPE_COMMAND_POOL_CREATE_INFO,
            p_next: ptr::null(),
            flags: VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT,
            queue_family_index: queue_family,
        };
        let res = unsafe {
            (self.fns.create_command_pool)(self.device, &pool_ci, ptr::null(), &mut self.command_pool)
        };
        if res != VK_SUCCESS {
            return Err(GpuError(format!("vkCreateCommandPool failed ({res})")));
        }
        let alloc_ci = VkCommandBufferAllocateInfo {
            s_type: VK_STYPE_COMMAND_BUFFER_ALLOCATE_INFO,
            p_next: ptr::null(),
            command_pool: self.command_pool,
            level: 0,
            command_buffer_count: 1,
        };
        let res = unsafe {
            (self.fns.allocate_command_buffers)(self.device, &alloc_ci, &mut self.command_buffer)
        };
        if res != VK_SUCCESS {
            return Err(GpuError(format!("vkAllocateCommandBuffers failed ({res})")));
        }
        let sem_ci = VkSemaphoreCreateInfo {
            s_type: VK_STYPE_SEMAPHORE_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
        };
        let fence_ci = VkFenceCreateInfo {
            s_type: VK_STYPE_FENCE_CREATE_INFO,
            p_next: ptr::null(),
            flags: VK_FENCE_CREATE_SIGNALED_BIT,
        };
        unsafe {
            if (self.fns.create_semaphore)(self.device, &sem_ci, ptr::null(), &mut self.image_available) != VK_SUCCESS
                || (self.fns.create_semaphore)(self.device, &sem_ci, ptr::null(), &mut self.render_finished) != VK_SUCCESS
                || (self.fns.create_fence)(self.device, &fence_ci, ptr::null(), &mut self.in_flight) != VK_SUCCESS
            {
                return Err(GpuError("failed creating Vulkan sync primitives".into()));
            }
        }
        Ok(())
    }

    pub(super) fn find_memory_type(&self, type_bits: u32, required: VkFlags) -> Result<u32, GpuError> {
        let count = self.mem_props.memory_type_count.min(32);
        for i in 0..count {
            if (type_bits & (1 << i)) != 0
                && (self.mem_props.memory_types[i as usize].property_flags & required) == required
            {
                return Ok(i);
            }
        }
        Err(GpuError("no compatible Vulkan memory type".into()))
    }

    pub(super) fn ensure_staging(&mut self, required: VkDeviceSize) -> Result<(), GpuError> {
        if self.staging_size >= required && self.staging_buf != 0 {
            return Ok(());
        }
        unsafe {
            let _ = (self.fns.device_wait_idle)(self.device);
            if !self.staging_ptr.is_null() && self.staging_mem != 0 {
                (self.fns.unmap_memory)(self.device, self.staging_mem);
                self.staging_ptr = ptr::null_mut();
            }
            if self.staging_buf != 0 {
                (self.fns.destroy_buffer)(self.device, self.staging_buf, ptr::null());
                self.staging_buf = 0;
            }
            if self.staging_mem != 0 {
                (self.fns.free_memory)(self.device, self.staging_mem, ptr::null());
                self.staging_mem = 0;
            }
        }
        let size = required.max(64 * 1024);
        let bci = VkBufferCreateInfo {
            s_type: VK_STYPE_BUFFER_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
            size,
            usage: VK_BUFFER_USAGE_TRANSFER_SRC_BIT,
            sharing_mode: 0,
            queue_family_index_count: 0,
            p_queue_family_indices: ptr::null(),
        };
        let mut buf = 0u64;
        let res = unsafe { (self.fns.create_buffer)(self.device, &bci, ptr::null(), &mut buf) };
        if res != VK_SUCCESS {
            return Err(GpuError(format!("vkCreateBuffer failed ({res})")));
        }
        let mut req: VkMemoryRequirements = unsafe { zeroed() };
        unsafe { (self.fns.get_buffer_mem_req)(self.device, buf, &mut req) };
        let mem_type = self.find_memory_type(
            req.memory_type_bits,
            VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT,
        )?;
        let mai = VkMemoryAllocateInfo {
            s_type: VK_STYPE_MEMORY_ALLOCATE_INFO,
            p_next: ptr::null(),
            allocation_size: req.size,
            memory_type_index: mem_type,
        };
        let mut mem = 0u64;
        let res = unsafe { (self.fns.allocate_memory)(self.device, &mai, ptr::null(), &mut mem) };
        if res != VK_SUCCESS {
            unsafe { (self.fns.destroy_buffer)(self.device, buf, ptr::null()) };
            return Err(GpuError(format!("vkAllocateMemory (staging) failed ({res})")));
        }
        let res = unsafe { (self.fns.bind_buffer_mem)(self.device, buf, mem, 0) };
        if res != VK_SUCCESS {
            unsafe {
                (self.fns.free_memory)(self.device, mem, ptr::null());
                (self.fns.destroy_buffer)(self.device, buf, ptr::null());
            }
            return Err(GpuError(format!("vkBindBufferMemory failed ({res})")));
        }
        let mut mapped = ptr::null_mut();
        let res = unsafe { (self.fns.map_memory)(self.device, mem, 0, size, 0, &mut mapped) };
        if res != VK_SUCCESS || mapped.is_null() {
            unsafe {
                (self.fns.free_memory)(self.device, mem, ptr::null());
                (self.fns.destroy_buffer)(self.device, buf, ptr::null());
            }
            return Err(GpuError(format!("vkMapMemory failed ({res})")));
        }
        self.staging_buf = buf;
        self.staging_mem = mem;
        self.staging_ptr = mapped.cast();
        self.staging_size = size;
        Ok(())
    }

    pub(super) fn ensure_rgba_image(&mut self, width: u32, height: u32) -> Result<(), GpuError> {
        if self.rgba_image != 0 && self.rgba_extent.width == width && self.rgba_extent.height == height {
            return Ok(());
        }
        unsafe {
            let _ = (self.fns.device_wait_idle)(self.device);
            if self.rgba_image != 0 {
                (self.fns.destroy_image)(self.device, self.rgba_image, ptr::null());
                self.rgba_image = 0;
            }
            if self.rgba_mem != 0 {
                (self.fns.free_memory)(self.device, self.rgba_mem, ptr::null());
                self.rgba_mem = 0;
            }
        }
        let ici = VkImageCreateInfo {
            s_type: VK_STYPE_IMAGE_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
            image_type: 1, // VK_IMAGE_TYPE_2D
            format: VK_FORMAT_R8G8B8A8_UNORM,
            extent: VkExtent3D { width, height, depth: 1 },
            mip_levels: 1,
            array_layers: 1,
            samples: 1,
            tiling: 0, // VK_IMAGE_TILING_OPTIMAL
            usage: VK_IMAGE_USAGE_TRANSFER_DST_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT | 0x10, // + COLOR_ATTACHMENT_BIT
            sharing_mode: 0,
            queue_family_index_count: 0,
            p_queue_family_indices: ptr::null(),
            initial_layout: VK_IMAGE_LAYOUT_UNDEFINED,
        };
        let mut img = 0u64;
        let res = unsafe { (self.fns.create_image)(self.device, &ici, ptr::null(), &mut img) };
        if res != VK_SUCCESS {
            return Err(GpuError(format!("vkCreateImage failed ({res})")));
        }
        let mut req: VkMemoryRequirements = unsafe { zeroed() };
        unsafe { (self.fns.get_image_mem_req)(self.device, img, &mut req) };
        let mem_type = self
            .find_memory_type(req.memory_type_bits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT)
            .or_else(|_| self.find_memory_type(req.memory_type_bits, 0))?;
        let mai = VkMemoryAllocateInfo {
            s_type: VK_STYPE_MEMORY_ALLOCATE_INFO,
            p_next: ptr::null(),
            allocation_size: req.size,
            memory_type_index: mem_type,
        };
        let mut mem = 0u64;
        let res = unsafe { (self.fns.allocate_memory)(self.device, &mai, ptr::null(), &mut mem) };
        if res != VK_SUCCESS {
            unsafe { (self.fns.destroy_image)(self.device, img, ptr::null()) };
            return Err(GpuError(format!("vkAllocateMemory (image) failed ({res})")));
        }
        let res = unsafe { (self.fns.bind_image_mem)(self.device, img, mem, 0) };
        if res != VK_SUCCESS {
            unsafe {
                (self.fns.free_memory)(self.device, mem, ptr::null());
                (self.fns.destroy_image)(self.device, img, ptr::null());
            }
            return Err(GpuError(format!("vkBindImageMemory failed ({res})")));
        }
        self.rgba_image = img;
        self.rgba_mem = mem;
        self.rgba_extent = VkExtent2D { width, height };
        self.rgba_image_initialized = false;
        Ok(())
    }

    fn recreate_swapchain(&mut self, width: u32, height: u32, alpha: bool) -> Result<(), GpuError> {
        unsafe {
            let _ = (self.fns.device_wait_idle)(self.device);
        }
        let mut caps: VkSurfaceCapabilitiesKHR = unsafe { zeroed() };
        let res = unsafe { (self.fns.get_surface_capabilities)(self.physical, self.surface, &mut caps) };
        if res != VK_SUCCESS {
            return Err(GpuError(format!("vkGetPhysicalDeviceSurfaceCapabilitiesKHR failed ({res})")));
        }
        if (caps.supported_usage_flags & VK_IMAGE_USAGE_TRANSFER_DST_BIT) == 0 {
            return Err(GpuError("Vulkan swapchain does not support TRANSFER_DST".into()));
        }
        let mut fmt_count = 0u32;
        unsafe {
            (self.fns.get_surface_formats)(self.physical, self.surface, &mut fmt_count, ptr::null_mut());
        }
        if fmt_count == 0 {
            return Err(GpuError("no Vulkan surface formats".into()));
        }
        let mut formats = vec![VkSurfaceFormatKHR { format: 0, color_space: 0 }; fmt_count as usize];
        unsafe {
            (self.fns.get_surface_formats)(self.physical, self.surface, &mut fmt_count, formats.as_mut_ptr());
        }
        let chosen = formats
            .iter()
            .copied()
            .find(|f| f.format == VK_FORMAT_R8G8B8A8_UNORM)
            .or_else(|| formats.iter().copied().find(|f| f.format == VK_FORMAT_B8G8R8A8_UNORM))
            .unwrap_or(formats[0]);

        let extent = if caps.current_extent.width != !0u32 {
            VkExtent2D {
                width: caps.current_extent.width.max(1),
                height: caps.current_extent.height.max(1),
            }
        } else {
            VkExtent2D {
                width: width.clamp(caps.min_image_extent.width.max(1), caps.max_image_extent.width.max(1)),
                height: height.clamp(caps.min_image_extent.height.max(1), caps.max_image_extent.height.max(1)),
            }
        };
        let mut img_count = caps.min_image_count.max(2);
        if caps.max_image_count > 0 {
            img_count = img_count.min(caps.max_image_count);
        }
        let composite_alpha = if alpha && (caps.supported_composite_alpha & VK_COMPOSITE_ALPHA_PRE_MULTIPLIED_BIT_KHR) != 0 {
            VK_COMPOSITE_ALPHA_PRE_MULTIPLIED_BIT_KHR
        } else if (caps.supported_composite_alpha & VK_COMPOSITE_ALPHA_OPAQUE_BIT_KHR) != 0 {
            VK_COMPOSITE_ALPHA_OPAQUE_BIT_KHR
        } else {
            1 << caps.supported_composite_alpha.trailing_zeros()
        };

        let mut mode_count = 0u32;
        unsafe {
            (self.fns.get_surface_present_modes)(
                self.physical,
                self.surface,
                &mut mode_count,
                ptr::null_mut(),
            );
        }
        let mut present_mode = VK_PRESENT_MODE_FIFO_KHR;
        if mode_count > 0 {
            let mut modes = vec![VK_PRESENT_MODE_FIFO_KHR; mode_count as usize];
            unsafe {
                (self.fns.get_surface_present_modes)(
                    self.physical,
                    self.surface,
                    &mut mode_count,
                    modes.as_mut_ptr(),
                );
            }
            if modes.contains(&VK_PRESENT_MODE_MAILBOX_KHR) {
                present_mode = VK_PRESENT_MODE_MAILBOX_KHR;
            }
        }

        let old = self.swapchain;
        let sci = VkSwapchainCreateInfoKHR {
            s_type: VK_STYPE_SWAPCHAIN_CREATE_INFO_KHR,
            p_next: ptr::null(),
            flags: 0,
            surface: self.surface,
            min_image_count: img_count,
            image_format: chosen.format,
            image_color_space: chosen.color_space,
            image_extent: extent,
            image_array_layers: 1,
            image_usage: VK_IMAGE_USAGE_TRANSFER_DST_BIT | VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT,
            image_sharing_mode: 0,
            queue_family_index_count: 0,
            p_queue_family_indices: ptr::null(),
            pre_transform: caps.current_transform,
            composite_alpha,
            present_mode,
            clipped: 1,
            old_swapchain: old,
        };
        let mut next_sc = 0u64;
        let res = unsafe { (self.fns.create_swapchain)(self.device, &sci, ptr::null(), &mut next_sc) };
        if old != 0 {
            unsafe { (self.fns.destroy_swapchain)(self.device, old, ptr::null()) };
        }
        if res != VK_SUCCESS || next_sc == 0 {
            self.swapchain = 0;
            return Err(GpuError(format!("vkCreateSwapchainKHR failed ({res})")));
        }
        let mut count = 0u32;
        unsafe { (self.fns.get_swapchain_images)(self.device, next_sc, &mut count, ptr::null_mut()) };
        let mut images = vec![0u64; count as usize];
        unsafe { (self.fns.get_swapchain_images)(self.device, next_sc, &mut count, images.as_mut_ptr()) };

        self.swapchain = next_sc;
        self.swapchain_images = images;
        self.swapchain_format = chosen.format;
        self.extent = extent;
        Ok(())
    }

    pub(super) fn present_rgba(
        &mut self,
        pixels: &[RgbaPixel],
        width: u32,
        height: u32,
        alpha: bool,
        dirty: Option<crate::geometry::PixelRect>,
    ) -> Result<(), GpuError> {
        if self.swapchain == 0 || self.extent.width != width || self.extent.height != height {
            self.recreate_swapchain(width, height, alpha)?;
        }
        self.ensure_rgba_image(width, height)?;

        // Clamp optional dirty region to frame bounds; use partial upload only when the
        // persistent device-local rgba_image already holds the previous frame.
        let region = dirty.filter(|_| self.rgba_image_initialized).and_then(|r| {
            let x0 = r.x().clamp(0, i64::from(width)) as u32;
            let y0 = r.y().clamp(0, i64::from(height)) as u32;
            let x1 = (r.x() + i64::from(r.width())).clamp(0, i64::from(width)) as u32;
            let y1 = (r.y() + i64::from(r.height())).clamp(0, i64::from(height)) as u32;
            let rw = x1.saturating_sub(x0);
            let rh = y1.saturating_sub(y0);
            (rw > 0 && rh > 0 && (rw < width || rh < height)).then_some((x0, y0, rw, rh))
        });

        let (upload_x, upload_y, upload_w, upload_h, partial) = match region {
            Some((x, y, w, h)) => (x, y, w, h, true),
            None => (0, 0, width, height, false),
        };
        let upload_pixels = (upload_w as usize) * (upload_h as usize);
        self.ensure_staging((upload_pixels * 4) as VkDeviceSize)?;

        // Wait for previous frame fence.
        unsafe {
            let _ = (self.fns.wait_for_fences)(self.device, 1, &self.in_flight, 1, u64::MAX);
        }

        // Copy only the dirty rectangle's rows into persistently mapped staging buffer.
        let dst = unsafe {
            std::slice::from_raw_parts_mut(self.staging_ptr.cast::<u32>(), upload_pixels)
        };
        let stride = width as usize;
        if !partial {
            if alpha {
                for (word, px) in dst.iter_mut().zip(pixels.iter()) {
                    *word = u32::from_ne_bytes([px.red, px.green, px.blue, px.alpha]);
                }
            } else {
                for (word, px) in dst.iter_mut().zip(pixels.iter()) {
                    let p = if px.alpha == 255 {
                        *px
                    } else {
                        px.source_over(RgbaPixel::BLACK)
                    };
                    *word = u32::from_ne_bytes([p.red, p.green, p.blue, p.alpha]);
                }
            }
        } else {
            let rw = upload_w as usize;
            let x0 = upload_x as usize;
            let y0 = upload_y as usize;
            for row in 0..(upload_h as usize) {
                let src_row = &pixels[(y0 + row) * stride + x0..(y0 + row) * stride + x0 + rw];
                let dst_row = &mut dst[row * rw..(row + 1) * rw];
                if alpha {
                    for (word, px) in dst_row.iter_mut().zip(src_row.iter()) {
                        *word = u32::from_ne_bytes([px.red, px.green, px.blue, px.alpha]);
                    }
                } else {
                    for (word, px) in dst_row.iter_mut().zip(src_row.iter()) {
                        let p = if px.alpha == 255 {
                            *px
                        } else {
                            px.source_over(RgbaPixel::BLACK)
                        };
                        *word = u32::from_ne_bytes([p.red, p.green, p.blue, p.alpha]);
                    }
                }
            }
        }

        // Acquire swapchain image (retry once if OUT_OF_DATE).
        let mut image_index = 0u32;
        let acq = unsafe {
            (self.fns.acquire_next_image)(
                self.device,
                self.swapchain,
                u64::MAX,
                self.image_available,
                0,
                &mut image_index,
            )
        };
        if acq == VK_ERROR_OUT_OF_DATE_KHR {
            self.recreate_swapchain(width, height, alpha)?;
            let acq2 = unsafe {
                (self.fns.acquire_next_image)(
                    self.device,
                    self.swapchain,
                    u64::MAX,
                    self.image_available,
                    0,
                    &mut image_index,
                )
            };
            if acq2 != VK_SUCCESS && acq2 != VK_SUBOPTIMAL_KHR {
                return Err(GpuError(format!("vkAcquireNextImageKHR failed ({acq2})")));
            }
        } else if acq != VK_SUCCESS && acq != VK_SUBOPTIMAL_KHR {
            return Err(GpuError(format!("vkAcquireNextImageKHR failed ({acq})")));
        }

        let swap_image = *self
            .swapchain_images
            .get(image_index as usize)
            .ok_or_else(|| GpuError("swapchain image index out of range".into()))?;

        unsafe {
            let _ = (self.fns.reset_fences)(self.device, 1, &self.in_flight);
            let _ = (self.fns.reset_command_buffer)(self.command_buffer, 0);
            let begin = VkCommandBufferBeginInfo {
                s_type: VK_STYPE_COMMAND_BUFFER_BEGIN_INFO,
                p_next: ptr::null(),
                flags: VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
                p_inheritance_info: ptr::null(),
            };
            (self.fns.begin_command_buffer)(self.command_buffer, &begin);

            let subres = VkImageSubresourceRange {
                aspect_mask: VK_IMAGE_ASPECT_COLOR_BIT,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            };
            let layers = VkImageSubresourceLayers {
                aspect_mask: VK_IMAGE_ASPECT_COLOR_BIT,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            };
            let copy = VkBufferImageCopy {
                buffer_offset: 0,
                buffer_row_length: 0,
                buffer_image_height: 0,
                image_subresource: layers,
                image_offset: VkOffset3D {
                    x: upload_x as i32,
                    y: upload_y as i32,
                    z: 0,
                },
                image_extent: VkExtent3D {
                    width: upload_w,
                    height: upload_h,
                    depth: 1,
                },
            };

            // Update persistent device-local RGBA backing image (preserving prior pixels on partial
            // updates), then hardware-blit to the swapchain image.
            let (old_layout, src_access, src_stage) = if partial {
                (
                    VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                    VK_ACCESS_TRANSFER_READ_BIT,
                    VK_PIPELINE_STAGE_TRANSFER_BIT,
                )
            } else {
                (
                    VK_IMAGE_LAYOUT_UNDEFINED,
                    0,
                    VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                )
            };
            self.barrier(
                self.rgba_image,
                subres,
                old_layout,
                VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                src_access,
                VK_ACCESS_TRANSFER_WRITE_BIT,
                src_stage,
                VK_PIPELINE_STAGE_TRANSFER_BIT,
            );
            (self.fns.cmd_copy_buffer_to_image)(
                self.command_buffer,
                self.staging_buf,
                self.rgba_image,
                VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                1,
                &copy,
            );
            self.barrier(
                self.rgba_image,
                subres,
                VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                VK_ACCESS_TRANSFER_WRITE_BIT,
                VK_ACCESS_TRANSFER_READ_BIT,
                VK_PIPELINE_STAGE_TRANSFER_BIT,
                VK_PIPELINE_STAGE_TRANSFER_BIT,
            );
            self.barrier(
                swap_image,
                subres,
                VK_IMAGE_LAYOUT_UNDEFINED,
                VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                0,
                VK_ACCESS_TRANSFER_WRITE_BIT,
                VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                VK_PIPELINE_STAGE_TRANSFER_BIT,
            );
            let blit = VkImageBlit {
                src_subresource: layers,
                src_offsets: [
                    VkOffset3D { x: 0, y: 0, z: 0 },
                    VkOffset3D {
                        x: width as i32,
                        y: height as i32,
                        z: 1,
                    },
                ],
                dst_subresource: layers,
                dst_offsets: [
                    VkOffset3D { x: 0, y: 0, z: 0 },
                    VkOffset3D {
                        x: self.extent.width as i32,
                        y: self.extent.height as i32,
                        z: 1,
                    },
                ],
            };
            (self.fns.cmd_blit_image)(
                self.command_buffer,
                self.rgba_image,
                VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                swap_image,
                VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                1,
                &blit,
                0, // VK_FILTER_NEAREST
            );
            self.rgba_image_initialized = true;

            self.barrier(swap_image, subres, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, VK_IMAGE_LAYOUT_PRESENT_SRC_KHR, VK_ACCESS_TRANSFER_WRITE_BIT, 0, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT);
            (self.fns.end_command_buffer)(self.command_buffer);

            let wait_stage = VK_PIPELINE_STAGE_TRANSFER_BIT;
            let submit = VkSubmitInfo {
                s_type: VK_STYPE_SUBMIT_INFO,
                p_next: ptr::null(),
                wait_semaphore_count: 1,
                p_wait_semaphores: &self.image_available,
                p_wait_dst_stage_mask: &wait_stage,
                command_buffer_count: 1,
                p_command_buffers: &self.command_buffer,
                signal_semaphore_count: 1,
                p_signal_semaphores: &self.render_finished,
            };
            let res = (self.fns.queue_submit)(self.queue, 1, &submit, self.in_flight);
            if res != VK_SUCCESS {
                return Err(GpuError(format!("vkQueueSubmit failed ({res})")));
            }
            let present = VkPresentInfoKHR {
                s_type: VK_STYPE_PRESENT_INFO_KHR,
                p_next: ptr::null(),
                wait_semaphore_count: 1,
                p_wait_semaphores: &self.render_finished,
                swapchain_count: 1,
                p_swapchains: &self.swapchain,
                p_image_indices: &image_index,
                p_results: ptr::null_mut(),
            };
            let pres = (self.fns.queue_present)(self.queue, &present);
            if pres == VK_ERROR_OUT_OF_DATE_KHR || pres == VK_SUBOPTIMAL_KHR {
                let _ = self.recreate_swapchain(width, height, alpha);
            } else if pres != VK_SUCCESS {
                return Err(GpuError(format!("vkQueuePresentKHR failed ({pres})")));
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn barrier(
        &self,
        image: VkImage,
        subresource_range: VkImageSubresourceRange,
        old_layout: u32,
        new_layout: u32,
        src_access_mask: VkFlags,
        dst_access_mask: VkFlags,
        src_stage: VkFlags,
        dst_stage: VkFlags,
    ) {
        let barrier = VkImageMemoryBarrier {
            s_type: VK_STYPE_IMAGE_MEMORY_BARRIER,
            p_next: ptr::null(),
            src_access_mask,
            dst_access_mask,
            old_layout,
            new_layout,
            src_queue_family_index: VK_QUEUE_FAMILY_IGNORED,
            dst_queue_family_index: VK_QUEUE_FAMILY_IGNORED,
            image,
            subresource_range,
        };
        unsafe {
            (self.fns.cmd_pipeline_barrier)(
                self.command_buffer,
                src_stage,
                dst_stage,
                0,
                0,
                ptr::null(),
                0,
                ptr::null(),
                1,
                &barrier,
            );
        }
    }
}

impl Drop for VulkanWindow {
    fn drop(&mut self) {
        unsafe {
            if !self.device.is_null() {
                if self.in_flight != 0 {
                    let _ = (self.fns.wait_for_fences)(self.device, 1, &self.in_flight, 1, u64::MAX);
                } else {
                    let _ = (self.fns.device_wait_idle)(self.device);
                }
                if let Some(mut vk2d) = self.vk2d.take() {
                    vk2d.destroy(self);
                }
                if !self.staging_ptr.is_null() && self.staging_mem != 0 {
                    (self.fns.unmap_memory)(self.device, self.staging_mem);
                }
                if self.staging_buf != 0 {
                    (self.fns.destroy_buffer)(self.device, self.staging_buf, ptr::null());
                }
                if self.staging_mem != 0 {
                    (self.fns.free_memory)(self.device, self.staging_mem, ptr::null());
                }
                if self.rgba_image != 0 {
                    (self.fns.destroy_image)(self.device, self.rgba_image, ptr::null());
                }
                if self.rgba_mem != 0 {
                    (self.fns.free_memory)(self.device, self.rgba_mem, ptr::null());
                }
                if self.in_flight != 0 {
                    (self.fns.destroy_fence)(self.device, self.in_flight, ptr::null());
                }
                if self.render_finished != 0 {
                    (self.fns.destroy_semaphore)(self.device, self.render_finished, ptr::null());
                }
                if self.image_available != 0 {
                    (self.fns.destroy_semaphore)(self.device, self.image_available, ptr::null());
                }
                if self.command_pool != 0 {
                    (self.fns.destroy_command_pool)(self.device, self.command_pool, ptr::null());
                }
                if self.swapchain != 0 {
                    (self.fns.destroy_swapchain)(self.device, self.swapchain, ptr::null());
                }
            }
            if self.surface != 0 && !self.instance.is_null() {
                (self.fns.destroy_surface)(self.instance, self.surface, ptr::null());
            }
        }
    }
}

fn select_physical_device(
    fns: &VkFns,
    instance: VkInstance,
    surface: VkSurfaceKHR,
) -> Result<(VkPhysicalDevice, u32, GpuDeviceInfo), GpuError> {
    let mut count = 0u32;
    let res = unsafe { (fns.enumerate_physical_devices)(instance, &mut count, ptr::null_mut()) };
    if res != VK_SUCCESS || count == 0 {
        return Err(GpuError("no Vulkan physical devices found".into()));
    }
    let mut devs = vec![ptr::null_mut(); count as usize];
    let res = unsafe { (fns.enumerate_physical_devices)(instance, &mut count, devs.as_mut_ptr()) };
    if res != VK_SUCCESS {
        return Err(GpuError(format!("vkEnumeratePhysicalDevices failed ({res})")));
    }

    let mut best: Option<(u8, VkPhysicalDevice, u32, GpuDeviceInfo)> = None;
    for dev in devs {
        let mut qcount = 0u32;
        unsafe { (fns.get_physical_device_queue_family_properties)(dev, &mut qcount, ptr::null_mut()) };
        if qcount == 0 {
            continue;
        }
        let mut qprops = vec![unsafe { zeroed::<VkQueueFamilyProperties>() }; qcount as usize];
        unsafe { (fns.get_physical_device_queue_family_properties)(dev, &mut qcount, qprops.as_mut_ptr()) };

        let mut family = None;
        for (idx, qp) in qprops.iter().enumerate() {
            if qp.queue_count == 0 || (qp.queue_flags & VK_QUEUE_GRAPHICS_BIT) == 0 {
                continue;
            }
            let mut supported = 0u32;
            if unsafe { (fns.get_surface_support)(dev, idx as u32, surface, &mut supported) }
                == VK_SUCCESS
                && supported != 0
            {
                family = Some(idx as u32);
                break;
            }
        }
        let Some(qfam) = family else { continue };
        let mut props: VkPhysicalDevicePropertiesRaw = unsafe { zeroed() };
        unsafe { (fns.get_physical_device_properties)(dev, &mut props) };
        let rank = device_rank(props.device_type);
        let info = GpuDeviceInfo {
            backend: GpuBackendKind::Vulkan,
            name: device_name(&props),
            hardware: device_is_hardware(props.device_type),
        };
        if best.as_ref().is_none_or(|(r, _, _, _)| rank > *r) {
            best = Some((rank, dev, qfam, info));
        }
    }
    best.map(|(_, d, q, i)| (d, q, i))
        .ok_or_else(|| GpuError("no Vulkan device supports X11 presentation".into()))
}
