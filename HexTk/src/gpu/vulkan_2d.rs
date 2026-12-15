//! Minimal hardware Vulkan 1.0 2D widget renderer (SDF rounded boxes + solid rects +
//! persistent R8 glyph atlas + RGBA image atlas) using precompiled SPIR-V (`vulkan_shaders.rs`).
//! Runs inside a single `VkRenderPass` directly on `VulkanWindow`'s persistent `rgba_image`,
//! preserving pixels outside `list.clip` via `VK_ATTACHMENT_LOAD_OP_LOAD` + dynamic scissor.

#![allow(unsafe_code)]

use super::scene::{GpuDrawList, GpuDrawOp};
use super::vulkan::{
    PfnVkGetInstanceProcAddr, VkBufferImageCopy, VkCommandBuffer, VkDevice, VkDeviceMemory,
    VkDeviceSize, VkExtent2D, VkExtent3D, VkFlags, VkImage, VkImageCreateInfo,
    VkImageSubresourceLayers, VkImageSubresourceRange, VkInstance, VkMemoryAllocateInfo,
    VkMemoryRequirements, VkOffset3D, VkResult, VulkanWindow,
};
use super::vulkan_shaders::{VK2D_FRAG_SPV, VK2D_VERT_SPV};
use super::GpuError;
use crate::geometry::PixelRect;
use std::collections::HashMap;
use std::ffi::{c_char, c_void};
use std::mem::{size_of, zeroed};
use std::ptr;

type VkImageView = u64;
type VkRenderPass = u64;
type VkFramebuffer = u64;
type VkShaderModule = u64;
type VkDescriptorSetLayout = u64;
type VkPipelineLayout = u64;
type VkPipeline = u64;
type VkPipelineCache = u64;
type VkDescriptorPool = u64;
type VkDescriptorSet = u64;
type VkSampler = u64;

const VK_SUCCESS: VkResult = 0;
const VK_FORMAT_R8_UNORM: u32 = 9;
const VK_FORMAT_R8G8B8A8_UNORM: u32 = 37;
const VK_IMAGE_ASPECT_COLOR_BIT: VkFlags = 1;
const VK_IMAGE_USAGE_TRANSFER_DST_BIT: VkFlags = 0x2;
const VK_IMAGE_USAGE_SAMPLED_BIT: VkFlags = 0x4;
const VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT: VkFlags = 0x1;

const VK_IMAGE_LAYOUT_UNDEFINED: u32 = 0;
const VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL: u32 = 2;
const VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL: u32 = 5;
const VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL: u32 = 6;
const VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL: u32 = 7;

const VK_ACCESS_SHADER_READ_BIT: VkFlags = 0x20;
const VK_ACCESS_COLOR_ATTACHMENT_READ_BIT: VkFlags = 0x80;
const VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT: VkFlags = 0x100;
const VK_ACCESS_TRANSFER_READ_BIT: VkFlags = 0x800;
const VK_ACCESS_TRANSFER_WRITE_BIT: VkFlags = 0x1000;

const VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT: VkFlags = 0x1;
const VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT: VkFlags = 0x80;
const VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT: VkFlags = 0x400;
const VK_PIPELINE_STAGE_TRANSFER_BIT: VkFlags = 0x1000;

const VK_SHADER_STAGE_VERTEX_BIT: VkFlags = 0x1;
const VK_SHADER_STAGE_FRAGMENT_BIT: VkFlags = 0x10;
const VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER: u32 = 1;
const VK_PRIMITIVE_TOPOLOGY_TRIANGLE_STRIP: u32 = 4;
const VK_DYNAMIC_STATE_VIEWPORT: u32 = 0;
const VK_DYNAMIC_STATE_SCISSOR: u32 = 1;
const VK_PIPELINE_BIND_POINT_GRAPHICS: u32 = 0;
const VK_SUBPASS_CONTENTS_INLINE: u32 = 0;

const VK_STYPE_IMAGE_CREATE_INFO: u32 = 14;
const VK_STYPE_IMAGE_VIEW_CREATE_INFO: u32 = 15;
const VK_STYPE_SHADER_MODULE_CREATE_INFO: u32 = 16;
const VK_STYPE_PIPELINE_SHADER_STAGE_CREATE_INFO: u32 = 18;
const VK_STYPE_PIPELINE_VERTEX_INPUT_STATE_CREATE_INFO: u32 = 19;
const VK_STYPE_PIPELINE_INPUT_ASSEMBLY_STATE_CREATE_INFO: u32 = 20;
const VK_STYPE_PIPELINE_VIEWPORT_STATE_CREATE_INFO: u32 = 22;
const VK_STYPE_PIPELINE_RASTERIZATION_STATE_CREATE_INFO: u32 = 23;
const VK_STYPE_PIPELINE_MULTISAMPLE_STATE_CREATE_INFO: u32 = 24;
const VK_STYPE_PIPELINE_COLOR_BLEND_STATE_CREATE_INFO: u32 = 26;
const VK_STYPE_PIPELINE_DYNAMIC_STATE_CREATE_INFO: u32 = 27;
const VK_STYPE_GRAPHICS_PIPELINE_CREATE_INFO: u32 = 28;
const VK_STYPE_PIPELINE_LAYOUT_CREATE_INFO: u32 = 30;
const VK_STYPE_SAMPLER_CREATE_INFO: u32 = 31;
const VK_STYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO: u32 = 32;
const VK_STYPE_DESCRIPTOR_POOL_CREATE_INFO: u32 = 33;
const VK_STYPE_DESCRIPTOR_SET_ALLOCATE_INFO: u32 = 34;
const VK_STYPE_WRITE_DESCRIPTOR_SET: u32 = 35;
const VK_STYPE_FRAMEBUFFER_CREATE_INFO: u32 = 37;
const VK_STYPE_RENDER_PASS_CREATE_INFO: u32 = 38;
const VK_STYPE_RENDER_PASS_BEGIN_INFO: u32 = 43;
const VK_STYPE_MEMORY_ALLOCATE_INFO: u32 = 5;

const GLYPH_ATLAS_DIM: u32 = 2048;
const IMAGE_ATLAS_DIM: u32 = 2048;

#[repr(C)]
#[derive(Clone, Copy)]
struct VkComponentMapping {
    r: u32,
    g: u32,
    b: u32,
    a: u32,
}

#[repr(C)]
struct VkImageViewCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: VkFlags,
    image: VkImage,
    view_type: u32,
    format: u32,
    components: VkComponentMapping,
    subresource_range: VkImageSubresourceRange,
}
const _: () = assert!(size_of::<VkImageViewCreateInfo>() == 80);

#[repr(C)]
struct VkSamplerCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: VkFlags,
    mag_filter: u32,
    min_filter: u32,
    mipmap_mode: u32,
    address_mode_u: u32,
    address_mode_v: u32,
    address_mode_w: u32,
    mip_lod_bias: f32,
    anisotropy_enable: u32,
    max_anisotropy: f32,
    compare_enable: u32,
    compare_op: u32,
    min_lod: f32,
    max_lod: f32,
    border_color: u32,
    unnormalized_coordinates: u32,
}
const _: () = assert!(size_of::<VkSamplerCreateInfo>() == 80);

#[repr(C)]
struct VkShaderModuleCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: VkFlags,
    code_size: usize,
    p_code: *const u32,
}
const _: () = assert!(size_of::<VkShaderModuleCreateInfo>() == 40);

#[repr(C)]
struct VkAttachmentDescription {
    flags: VkFlags,
    format: u32,
    samples: u32,
    load_op: u32,
    store_op: u32,
    stencil_load_op: u32,
    stencil_store_op: u32,
    initial_layout: u32,
    final_layout: u32,
}
const _: () = assert!(size_of::<VkAttachmentDescription>() == 36);

#[repr(C)]
struct VkAttachmentReference {
    attachment: u32,
    layout: u32,
}

#[repr(C)]
struct VkSubpassDescription {
    flags: VkFlags,
    pipeline_bind_point: u32,
    input_attachment_count: u32,
    p_input_attachments: *const VkAttachmentReference,
    color_attachment_count: u32,
    p_color_attachments: *const VkAttachmentReference,
    p_resolve_attachments: *const VkAttachmentReference,
    p_depth_stencil_attachment: *const VkAttachmentReference,
    preserve_attachment_count: u32,
    p_preserve_attachments: *const u32,
}
const _: () = assert!(size_of::<VkSubpassDescription>() == 72);

#[repr(C)]
struct VkSubpassDependency {
    src_subpass: u32,
    dst_subpass: u32,
    src_stage_mask: VkFlags,
    dst_stage_mask: VkFlags,
    src_access_mask: VkFlags,
    dst_access_mask: VkFlags,
    dependency_flags: VkFlags,
}
const _: () = assert!(size_of::<VkSubpassDependency>() == 28);

#[repr(C)]
struct VkRenderPassCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: VkFlags,
    attachment_count: u32,
    p_attachments: *const VkAttachmentDescription,
    subpass_count: u32,
    p_subpasses: *const VkSubpassDescription,
    dependency_count: u32,
    p_dependencies: *const VkSubpassDependency,
}
const _: () = assert!(size_of::<VkRenderPassCreateInfo>() == 64);

#[repr(C)]
struct VkFramebufferCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: VkFlags,
    render_pass: VkRenderPass,
    attachment_count: u32,
    p_attachments: *const VkImageView,
    width: u32,
    height: u32,
    layers: u32,
}
const _: () = assert!(size_of::<VkFramebufferCreateInfo>() == 64);

#[repr(C)]
struct VkDescriptorSetLayoutBinding {
    binding: u32,
    descriptor_type: u32,
    descriptor_count: u32,
    stage_flags: VkFlags,
    p_immutable_samplers: *const VkSampler,
}
const _: () = assert!(size_of::<VkDescriptorSetLayoutBinding>() == 24);

#[repr(C)]
struct VkDescriptorSetLayoutCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: VkFlags,
    binding_count: u32,
    p_bindings: *const VkDescriptorSetLayoutBinding,
}
const _: () = assert!(size_of::<VkDescriptorSetLayoutCreateInfo>() == 32);

#[repr(C)]
struct VkPushConstantRange {
    stage_flags: VkFlags,
    offset: u32,
    size: u32,
}

#[repr(C)]
struct VkPipelineLayoutCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: VkFlags,
    set_layout_count: u32,
    p_set_layouts: *const VkDescriptorSetLayout,
    push_constant_range_count: u32,
    p_push_constant_ranges: *const VkPushConstantRange,
}
const _: () = assert!(size_of::<VkPipelineLayoutCreateInfo>() == 48);

#[repr(C)]
struct VkPipelineShaderStageCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: VkFlags,
    stage: VkFlags,
    module: VkShaderModule,
    p_name: *const c_char,
    p_specialization_info: *const c_void,
}
const _: () = assert!(size_of::<VkPipelineShaderStageCreateInfo>() == 48);

#[repr(C)]
struct VkPipelineVertexInputStateCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: VkFlags,
    vertex_binding_description_count: u32,
    p_vertex_binding_descriptions: *const c_void,
    vertex_attribute_description_count: u32,
    p_vertex_attribute_descriptions: *const c_void,
}
const _: () = assert!(size_of::<VkPipelineVertexInputStateCreateInfo>() == 48);

#[repr(C)]
struct VkPipelineInputAssemblyStateCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: VkFlags,
    topology: u32,
    primitive_restart_enable: u32,
}
const _: () = assert!(size_of::<VkPipelineInputAssemblyStateCreateInfo>() == 32);

#[repr(C)]
#[derive(Clone, Copy)]
struct VkViewport {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    min_depth: f32,
    max_depth: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkOffset2D {
    x: i32,
    y: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkRect2D {
    offset: VkOffset2D,
    extent: VkExtent2D,
}

#[repr(C)]
struct VkPipelineViewportStateCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: VkFlags,
    viewport_count: u32,
    p_viewports: *const VkViewport,
    scissor_count: u32,
    p_scissors: *const VkRect2D,
}
const _: () = assert!(size_of::<VkPipelineViewportStateCreateInfo>() == 48);

#[repr(C)]
struct VkPipelineRasterizationStateCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: VkFlags,
    depth_clamp_enable: u32,
    rasterizer_discard_enable: u32,
    polygon_mode: u32,
    cull_mode: VkFlags,
    front_face: u32,
    depth_bias_enable: u32,
    depth_bias_constant_factor: f32,
    depth_bias_clamp: f32,
    depth_bias_slope_factor: f32,
    line_width: f32,
}
const _: () = assert!(size_of::<VkPipelineRasterizationStateCreateInfo>() == 64);

#[repr(C)]
struct VkPipelineMultisampleStateCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: VkFlags,
    rasterization_samples: u32,
    sample_shading_enable: u32,
    min_sample_shading: f32,
    p_sample_mask: *const u32,
    alpha_to_coverage_enable: u32,
    alpha_to_one_enable: u32,
}
const _: () = assert!(size_of::<VkPipelineMultisampleStateCreateInfo>() == 48);

#[repr(C)]
struct VkPipelineColorBlendAttachmentState {
    blend_enable: u32,
    src_color_blend_factor: u32,
    dst_color_blend_factor: u32,
    color_blend_op: u32,
    src_alpha_blend_factor: u32,
    dst_alpha_blend_factor: u32,
    alpha_blend_op: u32,
    color_write_mask: VkFlags,
}
const _: () = assert!(size_of::<VkPipelineColorBlendAttachmentState>() == 32);

#[repr(C)]
struct VkPipelineColorBlendStateCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: VkFlags,
    logic_op_enable: u32,
    logic_op: u32,
    attachment_count: u32,
    p_attachments: *const VkPipelineColorBlendAttachmentState,
    blend_constants: [f32; 4],
}
const _: () = assert!(size_of::<VkPipelineColorBlendStateCreateInfo>() == 56);

#[repr(C)]
struct VkPipelineDynamicStateCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: VkFlags,
    dynamic_state_count: u32,
    p_dynamic_states: *const u32,
}
const _: () = assert!(size_of::<VkPipelineDynamicStateCreateInfo>() == 32);

#[repr(C)]
struct VkGraphicsPipelineCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: VkFlags,
    stage_count: u32,
    p_stages: *const VkPipelineShaderStageCreateInfo,
    p_vertex_input_state: *const VkPipelineVertexInputStateCreateInfo,
    p_input_assembly_state: *const VkPipelineInputAssemblyStateCreateInfo,
    p_tessellation_state: *const c_void,
    p_viewport_state: *const VkPipelineViewportStateCreateInfo,
    p_rasterization_state: *const VkPipelineRasterizationStateCreateInfo,
    p_multisample_state: *const VkPipelineMultisampleStateCreateInfo,
    p_depth_stencil_state: *const c_void,
    p_color_blend_state: *const VkPipelineColorBlendStateCreateInfo,
    p_dynamic_state: *const VkPipelineDynamicStateCreateInfo,
    layout: VkPipelineLayout,
    render_pass: VkRenderPass,
    subpass: u32,
    base_pipeline_handle: VkPipeline,
    base_pipeline_index: i32,
}
const _: () = assert!(size_of::<VkGraphicsPipelineCreateInfo>() == 144);

#[repr(C)]
struct VkDescriptorPoolSize {
    ty: u32,
    descriptor_count: u32,
}

#[repr(C)]
struct VkDescriptorPoolCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: VkFlags,
    max_sets: u32,
    pool_size_count: u32,
    p_pool_sizes: *const VkDescriptorPoolSize,
}
const _: () = assert!(size_of::<VkDescriptorPoolCreateInfo>() == 40);

#[repr(C)]
struct VkDescriptorSetAllocateInfo {
    s_type: u32,
    p_next: *const c_void,
    descriptor_pool: VkDescriptorPool,
    descriptor_set_count: u32,
    p_set_layouts: *const VkDescriptorSetLayout,
}
const _: () = assert!(size_of::<VkDescriptorSetAllocateInfo>() == 40);

#[repr(C)]
struct VkDescriptorImageInfo {
    sampler: VkSampler,
    image_view: VkImageView,
    image_layout: u32,
}
const _: () = assert!(size_of::<VkDescriptorImageInfo>() == 24);

#[repr(C)]
struct VkWriteDescriptorSet {
    s_type: u32,
    p_next: *const c_void,
    dst_set: VkDescriptorSet,
    dst_binding: u32,
    dst_array_element: u32,
    descriptor_count: u32,
    descriptor_type: u32,
    p_image_info: *const VkDescriptorImageInfo,
    p_buffer_info: *const c_void,
    p_texel_buffer_view: *const c_void,
}
const _: () = assert!(size_of::<VkWriteDescriptorSet>() == 64);

#[repr(C)]
struct VkRenderPassBeginInfo {
    s_type: u32,
    p_next: *const c_void,
    render_pass: VkRenderPass,
    framebuffer: VkFramebuffer,
    render_area: VkRect2D,
    clear_value_count: u32,
    p_clear_values: *const c_void,
}
const _: () = assert!(size_of::<VkRenderPassBeginInfo>() == 64);

#[repr(C)]
#[derive(Clone, Copy)]
struct PushConstants2D {
    rect: [f32; 4],
    radii: [f32; 4],
    fill: [f32; 4],
    border: [f32; 4],
    uv: [f32; 4],
    params: [f32; 4], // (viewport_w, viewport_h, border_width, mode)
}
const _: () = assert!(size_of::<PushConstants2D>() == 96);

type PfnCreateImageView =
    unsafe extern "C" fn(VkDevice, *const VkImageViewCreateInfo, *const c_void, *mut VkImageView) -> VkResult;
type PfnDestroyImageView = unsafe extern "C" fn(VkDevice, VkImageView, *const c_void);
type PfnCreateSampler =
    unsafe extern "C" fn(VkDevice, *const VkSamplerCreateInfo, *const c_void, *mut VkSampler) -> VkResult;
type PfnDestroySampler = unsafe extern "C" fn(VkDevice, VkSampler, *const c_void);
type PfnCreateShaderModule =
    unsafe extern "C" fn(VkDevice, *const VkShaderModuleCreateInfo, *const c_void, *mut VkShaderModule) -> VkResult;
type PfnDestroyShaderModule = unsafe extern "C" fn(VkDevice, VkShaderModule, *const c_void);
type PfnCreateRenderPass =
    unsafe extern "C" fn(VkDevice, *const VkRenderPassCreateInfo, *const c_void, *mut VkRenderPass) -> VkResult;
type PfnDestroyRenderPass = unsafe extern "C" fn(VkDevice, VkRenderPass, *const c_void);
type PfnCreateFramebuffer =
    unsafe extern "C" fn(VkDevice, *const VkFramebufferCreateInfo, *const c_void, *mut VkFramebuffer) -> VkResult;
type PfnDestroyFramebuffer = unsafe extern "C" fn(VkDevice, VkFramebuffer, *const c_void);
type PfnCreateDescriptorSetLayout = unsafe extern "C" fn(
    VkDevice,
    *const VkDescriptorSetLayoutCreateInfo,
    *const c_void,
    *mut VkDescriptorSetLayout,
) -> VkResult;
type PfnDestroyDescriptorSetLayout =
    unsafe extern "C" fn(VkDevice, VkDescriptorSetLayout, *const c_void);
type PfnCreatePipelineLayout =
    unsafe extern "C" fn(VkDevice, *const VkPipelineLayoutCreateInfo, *const c_void, *mut VkPipelineLayout) -> VkResult;
type PfnDestroyPipelineLayout = unsafe extern "C" fn(VkDevice, VkPipelineLayout, *const c_void);
type PfnCreateGraphicsPipelines = unsafe extern "C" fn(
    VkDevice,
    VkPipelineCache,
    u32,
    *const VkGraphicsPipelineCreateInfo,
    *const c_void,
    *mut VkPipeline,
) -> VkResult;
type PfnDestroyPipeline = unsafe extern "C" fn(VkDevice, VkPipeline, *const c_void);
type PfnCreateDescriptorPool =
    unsafe extern "C" fn(VkDevice, *const VkDescriptorPoolCreateInfo, *const c_void, *mut VkDescriptorPool) -> VkResult;
type PfnDestroyDescriptorPool = unsafe extern "C" fn(VkDevice, VkDescriptorPool, *const c_void);
type PfnAllocateDescriptorSets =
    unsafe extern "C" fn(VkDevice, *const VkDescriptorSetAllocateInfo, *mut VkDescriptorSet) -> VkResult;
type PfnUpdateDescriptorSets =
    unsafe extern "C" fn(VkDevice, u32, *const VkWriteDescriptorSet, u32, *const c_void);
type PfnCmdBeginRenderPass =
    unsafe extern "C" fn(VkCommandBuffer, *const VkRenderPassBeginInfo, u32);
type PfnCmdEndRenderPass = unsafe extern "C" fn(VkCommandBuffer);
type PfnCmdBindPipeline = unsafe extern "C" fn(VkCommandBuffer, u32, VkPipeline);
type PfnCmdBindDescriptorSets = unsafe extern "C" fn(
    VkCommandBuffer,
    u32,
    VkPipelineLayout,
    u32,
    u32,
    *const VkDescriptorSet,
    u32,
    *const u32,
);
type PfnCmdSetViewport = unsafe extern "C" fn(VkCommandBuffer, u32, u32, *const VkViewport);
type PfnCmdSetScissor = unsafe extern "C" fn(VkCommandBuffer, u32, u32, *const VkRect2D);
type PfnCmdPushConstants =
    unsafe extern "C" fn(VkCommandBuffer, VkPipelineLayout, VkFlags, u32, u32, *const c_void);
type PfnCmdDraw = unsafe extern "C" fn(VkCommandBuffer, u32, u32, u32, u32);

#[derive(Clone, Copy)]
pub(super) struct Vk2dFns {
    create_image_view: PfnCreateImageView,
    destroy_image_view: PfnDestroyImageView,
    create_sampler: PfnCreateSampler,
    destroy_sampler: PfnDestroySampler,
    create_shader_module: PfnCreateShaderModule,
    destroy_shader_module: PfnDestroyShaderModule,
    create_render_pass: PfnCreateRenderPass,
    destroy_render_pass: PfnDestroyRenderPass,
    create_framebuffer: PfnCreateFramebuffer,
    destroy_framebuffer: PfnDestroyFramebuffer,
    create_desc_set_layout: PfnCreateDescriptorSetLayout,
    destroy_desc_set_layout: PfnDestroyDescriptorSetLayout,
    create_pipeline_layout: PfnCreatePipelineLayout,
    destroy_pipeline_layout: PfnDestroyPipelineLayout,
    create_graphics_pipelines: PfnCreateGraphicsPipelines,
    destroy_pipeline: PfnDestroyPipeline,
    create_desc_pool: PfnCreateDescriptorPool,
    destroy_desc_pool: PfnDestroyDescriptorPool,
    allocate_desc_sets: PfnAllocateDescriptorSets,
    update_desc_sets: PfnUpdateDescriptorSets,
    cmd_begin_render_pass: PfnCmdBeginRenderPass,
    cmd_end_render_pass: PfnCmdEndRenderPass,
    cmd_bind_pipeline: PfnCmdBindPipeline,
    cmd_bind_desc_sets: PfnCmdBindDescriptorSets,
    cmd_set_viewport: PfnCmdSetViewport,
    cmd_set_scissor: PfnCmdSetScissor,
    cmd_push_constants: PfnCmdPushConstants,
    cmd_draw: PfnCmdDraw,
}

unsafe fn load<T: Copy>(
    get_proc: PfnVkGetInstanceProcAddr,
    instance: VkInstance,
    name: &'static [u8],
) -> Result<T, GpuError> {
    let ptr = unsafe { get_proc(instance, name.as_ptr().cast()) };
    if ptr.is_null() {
        return Err(GpuError("missing Vulkan 2D function".into()));
    }
    Ok(unsafe { std::mem::transmute_copy(&ptr) })
}

impl Vk2dFns {
    pub(super) unsafe fn load_all(
        get_proc: PfnVkGetInstanceProcAddr,
        instance: VkInstance,
    ) -> Result<Self, GpuError> {
        unsafe {
            Ok(Self {
                create_image_view: load(get_proc, instance, b"vkCreateImageView\0")?,
                destroy_image_view: load(get_proc, instance, b"vkDestroyImageView\0")?,
                create_sampler: load(get_proc, instance, b"vkCreateSampler\0")?,
                destroy_sampler: load(get_proc, instance, b"vkDestroySampler\0")?,
                create_shader_module: load(get_proc, instance, b"vkCreateShaderModule\0")?,
                destroy_shader_module: load(get_proc, instance, b"vkDestroyShaderModule\0")?,
                create_render_pass: load(get_proc, instance, b"vkCreateRenderPass\0")?,
                destroy_render_pass: load(get_proc, instance, b"vkDestroyRenderPass\0")?,
                create_framebuffer: load(get_proc, instance, b"vkCreateFramebuffer\0")?,
                destroy_framebuffer: load(get_proc, instance, b"vkDestroyFramebuffer\0")?,
                create_desc_set_layout: load(get_proc, instance, b"vkCreateDescriptorSetLayout\0")?,
                destroy_desc_set_layout: load(get_proc, instance, b"vkDestroyDescriptorSetLayout\0")?,
                create_pipeline_layout: load(get_proc, instance, b"vkCreatePipelineLayout\0")?,
                destroy_pipeline_layout: load(get_proc, instance, b"vkDestroyPipelineLayout\0")?,
                create_graphics_pipelines: load(get_proc, instance, b"vkCreateGraphicsPipelines\0")?,
                destroy_pipeline: load(get_proc, instance, b"vkDestroyPipeline\0")?,
                create_desc_pool: load(get_proc, instance, b"vkCreateDescriptorPool\0")?,
                destroy_desc_pool: load(get_proc, instance, b"vkDestroyDescriptorPool\0")?,
                allocate_desc_sets: load(get_proc, instance, b"vkAllocateDescriptorSets\0")?,
                update_desc_sets: load(get_proc, instance, b"vkUpdateDescriptorSets\0")?,
                cmd_begin_render_pass: load(get_proc, instance, b"vkCmdBeginRenderPass\0")?,
                cmd_end_render_pass: load(get_proc, instance, b"vkCmdEndRenderPass\0")?,
                cmd_bind_pipeline: load(get_proc, instance, b"vkCmdBindPipeline\0")?,
                cmd_bind_desc_sets: load(get_proc, instance, b"vkCmdBindDescriptorSets\0")?,
                cmd_set_viewport: load(get_proc, instance, b"vkCmdSetViewport\0")?,
                cmd_set_scissor: load(get_proc, instance, b"vkCmdSetScissor\0")?,
                cmd_push_constants: load(get_proc, instance, b"vkCmdPushConstants\0")?,
                cmd_draw: load(get_proc, instance, b"vkCmdDraw\0")?,
            })
        }
    }
}

#[derive(Clone, Copy)]
struct AtlasSlot {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

pub(super) struct Vulkan2dState {
    fns: Vk2dFns,
    sampler: VkSampler,
    render_pass: VkRenderPass,
    desc_set_layout: VkDescriptorSetLayout,
    pipeline_layout: VkPipelineLayout,
    pipeline: VkPipeline,
    desc_pool: VkDescriptorPool,
    desc_set: VkDescriptorSet,
    glyph_image: VkImage,
    glyph_mem: VkDeviceMemory,
    glyph_view: VkImageView,
    glyph_initialized: bool,
    glyph_cursor_x: u32,
    glyph_cursor_y: u32,
    glyph_row_h: u32,
    glyph_slots: HashMap<u64, AtlasSlot>,
    img_image: VkImage,
    img_mem: VkDeviceMemory,
    img_view: VkImageView,
    img_initialized: bool,
    rgba_view: VkImageView,
    rgba_fb: VkFramebuffer,
    rgba_fb_image: VkImage,
}

fn create_atlas_image(
    win: &VulkanWindow,
    fns2d: &Vk2dFns,
    width: u32,
    height: u32,
    format: u32,
) -> Result<(VkImage, VkDeviceMemory, VkImageView), GpuError> {
    let ici = VkImageCreateInfo {
        s_type: VK_STYPE_IMAGE_CREATE_INFO,
        p_next: ptr::null(),
        flags: 0,
        image_type: 1,
        format,
        extent: VkExtent3D { width, height, depth: 1 },
        mip_levels: 1,
        array_layers: 1,
        samples: 1,
        tiling: 0,
        usage: VK_IMAGE_USAGE_TRANSFER_DST_BIT | VK_IMAGE_USAGE_SAMPLED_BIT,
        sharing_mode: 0,
        queue_family_index_count: 0,
        p_queue_family_indices: ptr::null(),
        initial_layout: VK_IMAGE_LAYOUT_UNDEFINED,
    };
    let mut img = 0u64;
    let res = unsafe { (win.fns.create_image)(win.device, &ici, ptr::null(), &mut img) };
    if res != VK_SUCCESS {
        return Err(GpuError(format!("vkCreateImage (atlas) failed ({res})")));
    }
    let mut req: VkMemoryRequirements = unsafe { zeroed() };
    unsafe { (win.fns.get_image_mem_req)(win.device, img, &mut req) };
    let mem_type = win
        .find_memory_type(req.memory_type_bits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT)
        .or_else(|_| win.find_memory_type(req.memory_type_bits, 0))?;
    let mai = VkMemoryAllocateInfo {
        s_type: VK_STYPE_MEMORY_ALLOCATE_INFO,
        p_next: ptr::null(),
        allocation_size: req.size,
        memory_type_index: mem_type,
    };
    let mut mem = 0u64;
    let res = unsafe { (win.fns.allocate_memory)(win.device, &mai, ptr::null(), &mut mem) };
    if res != VK_SUCCESS {
        unsafe { (win.fns.destroy_image)(win.device, img, ptr::null()) };
        return Err(GpuError(format!("vkAllocateMemory (atlas) failed ({res})")));
    }
    if unsafe { (win.fns.bind_image_mem)(win.device, img, mem, 0) } != VK_SUCCESS {
        unsafe {
            (win.fns.free_memory)(win.device, mem, ptr::null());
            (win.fns.destroy_image)(win.device, img, ptr::null());
        }
        return Err(GpuError("vkBindImageMemory (atlas) failed".into()));
    }
    let view = create_2d_view(win.device, fns2d, img, format)?;
    Ok((img, mem, view))
}

fn create_2d_view(
    device: VkDevice,
    fns2d: &Vk2dFns,
    image: VkImage,
    format: u32,
) -> Result<VkImageView, GpuError> {
    let ci = VkImageViewCreateInfo {
        s_type: VK_STYPE_IMAGE_VIEW_CREATE_INFO,
        p_next: ptr::null(),
        flags: 0,
        image,
        view_type: 1, // VK_IMAGE_VIEW_TYPE_2D
        format,
        components: VkComponentMapping { r: 0, g: 0, b: 0, a: 0 },
        subresource_range: VkImageSubresourceRange {
            aspect_mask: VK_IMAGE_ASPECT_COLOR_BIT,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        },
    };
    let mut view = 0u64;
    let res = unsafe { (fns2d.create_image_view)(device, &ci, ptr::null(), &mut view) };
    if res != VK_SUCCESS {
        return Err(GpuError(format!("vkCreateImageView failed ({res})")));
    }
    Ok(view)
}

impl Vulkan2dState {
    pub(super) fn new(win: &VulkanWindow, fns: Vk2dFns) -> Result<Self, GpuError> {
        let device = win.device;
        let sampler_ci = VkSamplerCreateInfo {
            s_type: VK_STYPE_SAMPLER_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
            mag_filter: 0, // NEAREST
            min_filter: 0,
            mipmap_mode: 0,
            address_mode_u: 2, // CLAMP_TO_EDGE
            address_mode_v: 2,
            address_mode_w: 2,
            mip_lod_bias: 0.0,
            anisotropy_enable: 0,
            max_anisotropy: 1.0,
            compare_enable: 0,
            compare_op: 0,
            min_lod: 0.0,
            max_lod: 0.0,
            border_color: 0,
            unnormalized_coordinates: 0,
        };
        let mut sampler = 0u64;
        if unsafe { (fns.create_sampler)(device, &sampler_ci, ptr::null(), &mut sampler) } != VK_SUCCESS {
            return Err(GpuError("vkCreateSampler failed".into()));
        }

        let att = VkAttachmentDescription {
            flags: 0,
            format: VK_FORMAT_R8G8B8A8_UNORM,
            samples: 1,
            load_op: 0, // VK_ATTACHMENT_LOAD_OP_LOAD (preserves undamaged pixels!)
            store_op: 0, // VK_ATTACHMENT_STORE_OP_STORE
            stencil_load_op: 2,
            stencil_store_op: 1,
            initial_layout: VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
            final_layout: VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
        };
        let color_ref = VkAttachmentReference {
            attachment: 0,
            layout: VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
        };
        let subpass = VkSubpassDescription {
            flags: 0,
            pipeline_bind_point: VK_PIPELINE_BIND_POINT_GRAPHICS,
            input_attachment_count: 0,
            p_input_attachments: ptr::null(),
            color_attachment_count: 1,
            p_color_attachments: &color_ref,
            p_resolve_attachments: ptr::null(),
            p_depth_stencil_attachment: ptr::null(),
            preserve_attachment_count: 0,
            p_preserve_attachments: ptr::null(),
        };
        let dep = VkSubpassDependency {
            src_subpass: !0u32, // VK_SUBPASS_EXTERNAL
            dst_subpass: 0,
            src_stage_mask: VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT
                | VK_PIPELINE_STAGE_TRANSFER_BIT,
            dst_stage_mask: VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT,
            src_access_mask: VK_ACCESS_TRANSFER_WRITE_BIT | VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT,
            dst_access_mask: VK_ACCESS_COLOR_ATTACHMENT_READ_BIT
                | VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT,
            dependency_flags: 0,
        };
        let rp_ci = VkRenderPassCreateInfo {
            s_type: VK_STYPE_RENDER_PASS_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
            attachment_count: 1,
            p_attachments: &att,
            subpass_count: 1,
            p_subpasses: &subpass,
            dependency_count: 1,
            p_dependencies: &dep,
        };
        let mut render_pass = 0u64;
        if unsafe { (fns.create_render_pass)(device, &rp_ci, ptr::null(), &mut render_pass) } != VK_SUCCESS {
            return Err(GpuError("vkCreateRenderPass failed".into()));
        }

        let bindings = [
            VkDescriptorSetLayoutBinding {
                binding: 0,
                descriptor_type: VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,
                descriptor_count: 1,
                stage_flags: VK_SHADER_STAGE_FRAGMENT_BIT,
                p_immutable_samplers: ptr::null(),
            },
            VkDescriptorSetLayoutBinding {
                binding: 1,
                descriptor_type: VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,
                descriptor_count: 1,
                stage_flags: VK_SHADER_STAGE_FRAGMENT_BIT,
                p_immutable_samplers: ptr::null(),
            },
        ];
        let dsl_ci = VkDescriptorSetLayoutCreateInfo {
            s_type: VK_STYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
            binding_count: 2,
            p_bindings: bindings.as_ptr(),
        };
        let mut desc_set_layout = 0u64;
        if unsafe { (fns.create_desc_set_layout)(device, &dsl_ci, ptr::null(), &mut desc_set_layout) }
            != VK_SUCCESS
        {
            return Err(GpuError("vkCreateDescriptorSetLayout failed".into()));
        }

        let pc_range = VkPushConstantRange {
            stage_flags: VK_SHADER_STAGE_VERTEX_BIT | VK_SHADER_STAGE_FRAGMENT_BIT,
            offset: 0,
            size: size_of::<PushConstants2D>() as u32,
        };
        let pl_ci = VkPipelineLayoutCreateInfo {
            s_type: VK_STYPE_PIPELINE_LAYOUT_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
            set_layout_count: 1,
            p_set_layouts: &desc_set_layout,
            push_constant_range_count: 1,
            p_push_constant_ranges: &pc_range,
        };
        let mut pipeline_layout = 0u64;
        if unsafe { (fns.create_pipeline_layout)(device, &pl_ci, ptr::null(), &mut pipeline_layout) }
            != VK_SUCCESS
        {
            return Err(GpuError("vkCreatePipelineLayout failed".into()));
        }

        let create_mod = |words: &[u32]| -> Result<VkShaderModule, GpuError> {
            let sm_ci = VkShaderModuleCreateInfo {
                s_type: VK_STYPE_SHADER_MODULE_CREATE_INFO,
                p_next: ptr::null(),
                flags: 0,
                code_size: std::mem::size_of_val(words),
                p_code: words.as_ptr(),
            };
            let mut m = 0u64;
            let res = unsafe { (fns.create_shader_module)(device, &sm_ci, ptr::null(), &mut m) };
            if res != VK_SUCCESS {
                return Err(GpuError(format!("vkCreateShaderModule failed ({res})")));
            }
            Ok(m)
        };
        let vs = create_mod(VK2D_VERT_SPV)?;
        let fs = match create_mod(VK2D_FRAG_SPV) {
            Ok(m) => m,
            Err(e) => {
                unsafe { (fns.destroy_shader_module)(device, vs, ptr::null()) };
                return Err(e);
            }
        };

        let entry = b"main\0".as_ptr().cast::<c_char>();
        let stages = [
            VkPipelineShaderStageCreateInfo {
                s_type: VK_STYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
                p_next: ptr::null(),
                flags: 0,
                stage: VK_SHADER_STAGE_VERTEX_BIT,
                module: vs,
                p_name: entry,
                p_specialization_info: ptr::null(),
            },
            VkPipelineShaderStageCreateInfo {
                s_type: VK_STYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
                p_next: ptr::null(),
                flags: 0,
                stage: VK_SHADER_STAGE_FRAGMENT_BIT,
                module: fs,
                p_name: entry,
                p_specialization_info: ptr::null(),
            },
        ];
        let vi = VkPipelineVertexInputStateCreateInfo {
            s_type: VK_STYPE_PIPELINE_VERTEX_INPUT_STATE_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
            vertex_binding_description_count: 0,
            p_vertex_binding_descriptions: ptr::null(),
            vertex_attribute_description_count: 0,
            p_vertex_attribute_descriptions: ptr::null(),
        };
        let ia = VkPipelineInputAssemblyStateCreateInfo {
            s_type: VK_STYPE_PIPELINE_INPUT_ASSEMBLY_STATE_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
            topology: VK_PRIMITIVE_TOPOLOGY_TRIANGLE_STRIP,
            primitive_restart_enable: 0,
        };
        let vp = VkPipelineViewportStateCreateInfo {
            s_type: VK_STYPE_PIPELINE_VIEWPORT_STATE_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
            viewport_count: 1,
            p_viewports: ptr::null(),
            scissor_count: 1,
            p_scissors: ptr::null(),
        };
        let rast = VkPipelineRasterizationStateCreateInfo {
            s_type: VK_STYPE_PIPELINE_RASTERIZATION_STATE_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
            depth_clamp_enable: 0,
            rasterizer_discard_enable: 0,
            polygon_mode: 0,
            cull_mode: 0,
            front_face: 0,
            depth_bias_enable: 0,
            depth_bias_constant_factor: 0.0,
            depth_bias_clamp: 0.0,
            depth_bias_slope_factor: 0.0,
            line_width: 1.0,
        };
        let ms = VkPipelineMultisampleStateCreateInfo {
            s_type: VK_STYPE_PIPELINE_MULTISAMPLE_STATE_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
            rasterization_samples: 1,
            sample_shading_enable: 0,
            min_sample_shading: 1.0,
            p_sample_mask: ptr::null(),
            alpha_to_coverage_enable: 0,
            alpha_to_one_enable: 0,
        };
        let blend_att = VkPipelineColorBlendAttachmentState {
            blend_enable: 1,
            src_color_blend_factor: 6, // SRC_ALPHA
            dst_color_blend_factor: 7, // ONE_MINUS_SRC_ALPHA
            color_blend_op: 0,         // ADD
            src_alpha_blend_factor: 1, // ONE
            dst_alpha_blend_factor: 7, // ONE_MINUS_SRC_ALPHA
            alpha_blend_op: 0,         // ADD
            color_write_mask: 0xF,
        };
        let cb = VkPipelineColorBlendStateCreateInfo {
            s_type: VK_STYPE_PIPELINE_COLOR_BLEND_STATE_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
            logic_op_enable: 0,
            logic_op: 0,
            attachment_count: 1,
            p_attachments: &blend_att,
            blend_constants: [0.0; 4],
        };
        let dyn_states = [VK_DYNAMIC_STATE_VIEWPORT, VK_DYNAMIC_STATE_SCISSOR];
        let ds = VkPipelineDynamicStateCreateInfo {
            s_type: VK_STYPE_PIPELINE_DYNAMIC_STATE_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
            dynamic_state_count: 2,
            p_dynamic_states: dyn_states.as_ptr(),
        };
        let gp_ci = VkGraphicsPipelineCreateInfo {
            s_type: VK_STYPE_GRAPHICS_PIPELINE_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
            stage_count: 2,
            p_stages: stages.as_ptr(),
            p_vertex_input_state: &vi,
            p_input_assembly_state: &ia,
            p_tessellation_state: ptr::null(),
            p_viewport_state: &vp,
            p_rasterization_state: &rast,
            p_multisample_state: &ms,
            p_depth_stencil_state: ptr::null(),
            p_color_blend_state: &cb,
            p_dynamic_state: &ds,
            layout: pipeline_layout,
            render_pass,
            subpass: 0,
            base_pipeline_handle: 0,
            base_pipeline_index: -1,
        };
        let mut pipeline = 0u64;
        let res = unsafe {
            (fns.create_graphics_pipelines)(device, 0, 1, &gp_ci, ptr::null(), &mut pipeline)
        };
        unsafe {
            (fns.destroy_shader_module)(device, vs, ptr::null());
            (fns.destroy_shader_module)(device, fs, ptr::null());
        }
        if res != VK_SUCCESS {
            return Err(GpuError(format!("vkCreateGraphicsPipelines failed ({res})")));
        }

        let (glyph_image, glyph_mem, glyph_view) =
            create_atlas_image(win, &fns, GLYPH_ATLAS_DIM, GLYPH_ATLAS_DIM, VK_FORMAT_R8_UNORM)?;
        let (img_image, img_mem, img_view) =
            create_atlas_image(win, &fns, IMAGE_ATLAS_DIM, IMAGE_ATLAS_DIM, VK_FORMAT_R8G8B8A8_UNORM)?;

        let pool_size = VkDescriptorPoolSize {
            ty: VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,
            descriptor_count: 2,
        };
        let dp_ci = VkDescriptorPoolCreateInfo {
            s_type: VK_STYPE_DESCRIPTOR_POOL_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
            max_sets: 1,
            pool_size_count: 1,
            p_pool_sizes: &pool_size,
        };
        let mut desc_pool = 0u64;
        if unsafe { (fns.create_desc_pool)(device, &dp_ci, ptr::null(), &mut desc_pool) } != VK_SUCCESS {
            return Err(GpuError("vkCreateDescriptorPool failed".into()));
        }
        let dsa = VkDescriptorSetAllocateInfo {
            s_type: VK_STYPE_DESCRIPTOR_SET_ALLOCATE_INFO,
            p_next: ptr::null(),
            descriptor_pool: desc_pool,
            descriptor_set_count: 1,
            p_set_layouts: &desc_set_layout,
        };
        let mut desc_set = 0u64;
        if unsafe { (fns.allocate_desc_sets)(device, &dsa, &mut desc_set) } != VK_SUCCESS {
            return Err(GpuError("vkAllocateDescriptorSets failed".into()));
        }
        let glyph_info = VkDescriptorImageInfo {
            sampler,
            image_view: glyph_view,
            image_layout: VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
        };
        let img_info = VkDescriptorImageInfo {
            sampler,
            image_view: img_view,
            image_layout: VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
        };
        let writes = [
            VkWriteDescriptorSet {
                s_type: VK_STYPE_WRITE_DESCRIPTOR_SET,
                p_next: ptr::null(),
                dst_set: desc_set,
                dst_binding: 0,
                dst_array_element: 0,
                descriptor_count: 1,
                descriptor_type: VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,
                p_image_info: &glyph_info,
                p_buffer_info: ptr::null(),
                p_texel_buffer_view: ptr::null(),
            },
            VkWriteDescriptorSet {
                s_type: VK_STYPE_WRITE_DESCRIPTOR_SET,
                p_next: ptr::null(),
                dst_set: desc_set,
                dst_binding: 1,
                dst_array_element: 0,
                descriptor_count: 1,
                descriptor_type: VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,
                p_image_info: &img_info,
                p_buffer_info: ptr::null(),
                p_texel_buffer_view: ptr::null(),
            },
        ];
        unsafe { (fns.update_desc_sets)(device, 2, writes.as_ptr(), 0, ptr::null()) };

        Ok(Self {
            fns,
            sampler,
            render_pass,
            desc_set_layout,
            pipeline_layout,
            pipeline,
            desc_pool,
            desc_set,
            glyph_image,
            glyph_mem,
            glyph_view,
            glyph_initialized: false,
            glyph_cursor_x: 1,
            glyph_cursor_y: 1,
            glyph_row_h: 0,
            glyph_slots: HashMap::with_capacity(512),
            img_image,
            img_mem,
            img_view,
            img_initialized: false,
            rgba_view: 0,
            rgba_fb: 0,
            rgba_fb_image: 0,
        })
    }

    pub(super) fn destroy(&mut self, win: &VulkanWindow) {
        let device = win.device;
        unsafe {
            if self.rgba_fb != 0 {
                (self.fns.destroy_framebuffer)(device, self.rgba_fb, ptr::null());
                self.rgba_fb = 0;
            }
            if self.rgba_view != 0 {
                (self.fns.destroy_image_view)(device, self.rgba_view, ptr::null());
                self.rgba_view = 0;
            }
            if self.desc_pool != 0 {
                (self.fns.destroy_desc_pool)(device, self.desc_pool, ptr::null());
                self.desc_pool = 0;
            }
            if self.glyph_view != 0 {
                (self.fns.destroy_image_view)(device, self.glyph_view, ptr::null());
            }
            if self.glyph_image != 0 {
                (win.fns.destroy_image)(device, self.glyph_image, ptr::null());
            }
            if self.glyph_mem != 0 {
                (win.fns.free_memory)(device, self.glyph_mem, ptr::null());
            }
            if self.img_view != 0 {
                (self.fns.destroy_image_view)(device, self.img_view, ptr::null());
            }
            if self.img_image != 0 {
                (win.fns.destroy_image)(device, self.img_image, ptr::null());
            }
            if self.img_mem != 0 {
                (win.fns.free_memory)(device, self.img_mem, ptr::null());
            }
            if self.pipeline != 0 {
                (self.fns.destroy_pipeline)(device, self.pipeline, ptr::null());
            }
            if self.pipeline_layout != 0 {
                (self.fns.destroy_pipeline_layout)(device, self.pipeline_layout, ptr::null());
            }
            if self.desc_set_layout != 0 {
                (self.fns.destroy_desc_set_layout)(device, self.desc_set_layout, ptr::null());
            }
            if self.render_pass != 0 {
                (self.fns.destroy_render_pass)(device, self.render_pass, ptr::null());
            }
            if self.sampler != 0 {
                (self.fns.destroy_sampler)(device, self.sampler, ptr::null());
            }
        }
    }

    fn ensure_framebuffer(
        &mut self,
        device: VkDevice,
        rgba_image: VkImage,
        width: u32,
        height: u32,
    ) -> Result<(), GpuError> {
        if self.rgba_fb != 0 && self.rgba_fb_image == rgba_image {
            return Ok(());
        }
        unsafe {
            if self.rgba_fb != 0 {
                (self.fns.destroy_framebuffer)(device, self.rgba_fb, ptr::null());
                self.rgba_fb = 0;
            }
            if self.rgba_view != 0 {
                (self.fns.destroy_image_view)(device, self.rgba_view, ptr::null());
                self.rgba_view = 0;
            }
        }
        let view = create_2d_view(device, &self.fns, rgba_image, VK_FORMAT_R8G8B8A8_UNORM)?;
        let fb_ci = VkFramebufferCreateInfo {
            s_type: VK_STYPE_FRAMEBUFFER_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
            render_pass: self.render_pass,
            attachment_count: 1,
            p_attachments: &view,
            width,
            height,
            layers: 1,
        };
        let mut fb = 0u64;
        let res = unsafe { (self.fns.create_framebuffer)(device, &fb_ci, ptr::null(), &mut fb) };
        if res != VK_SUCCESS {
            unsafe { (self.fns.destroy_image_view)(device, view, ptr::null()) };
            return Err(GpuError(format!("vkCreateFramebuffer failed ({res})")));
        }
        self.rgba_view = view;
        self.rgba_fb = fb;
        self.rgba_fb_image = rgba_image;
        Ok(())
    }

    pub(super) fn render(win: &mut VulkanWindow, list: &GpuDrawList, present: bool) -> Result<(), GpuError> {
        let w = list.width.max(1);
        let h = list.height.max(1);
        let wf = w as f32;
        let hf = h as f32;

        win.ensure_rgba_image(w, h)?;
        let mut state = win
            .vk2d
            .take()
            .ok_or_else(|| GpuError("Vulkan 2D pipeline unavailable".into()))?;
        let res = (|| -> Result<(), GpuError> {
            state.ensure_framebuffer(win.device, win.rgba_image, w, h)?;

            // Reset glyph atlas between frames (never mid-frame) if it is nearly full.
            if state.glyph_cursor_y > GLYPH_ATLAS_DIM * 3 / 4 {
                state.glyph_slots.clear();
                state.glyph_cursor_x = 1;
                state.glyph_cursor_y = 1;
                state.glyph_row_h = 0;
            }

            // Collect glyph uploads (only cache misses) and per-frame ImageQuad uploads.
            let mut staging_bytes: usize = 0;
            let mut glyph_copies: Vec<(usize, AtlasSlot, &[u8])> = Vec::new();
            let mut img_copies: Vec<(usize, AtlasSlot, usize)> = Vec::new();
            let mut op_slots: Vec<Option<AtlasSlot>> = vec![None; list.ops.len()];
            let (mut img_cx, mut img_cy, mut img_rh) = (1u32, 1u32, 0u32);

            for (idx, op) in list.ops.iter().enumerate() {
                match op {
                    GpuDrawOp::GlyphQuad {
                        key,
                        mask_w,
                        mask_h,
                        coverage,
                        ..
                    } => {
                        if let Some(&slot) = state.glyph_slots.get(key) {
                            if slot.w == *mask_w && slot.h == *mask_h {
                                op_slots[idx] = Some(slot);
                                continue;
                            }
                        }
                        if *mask_w == 0
                            || *mask_h == 0
                            || *mask_w + 2 > GLYPH_ATLAS_DIM
                            || *mask_h + 2 > GLYPH_ATLAS_DIM
                        {
                            continue;
                        }
                        if state.glyph_cursor_x + *mask_w + 1 > GLYPH_ATLAS_DIM {
                            state.glyph_cursor_x = 1;
                            state.glyph_cursor_y += state.glyph_row_h + 1;
                            state.glyph_row_h = 0;
                        }
                        if state.glyph_cursor_y + *mask_h + 1 > GLYPH_ATLAS_DIM {
                            state.glyph_slots.clear();
                            state.glyph_cursor_x = 1;
                            state.glyph_cursor_y = 1;
                            state.glyph_row_h = 0;
                        }
                        let slot = AtlasSlot {
                            x: state.glyph_cursor_x,
                            y: state.glyph_cursor_y,
                            w: *mask_w,
                            h: *mask_h,
                        };
                        state.glyph_cursor_x += *mask_w + 1;
                        state.glyph_row_h = state.glyph_row_h.max(*mask_h);
                        state.glyph_slots.insert(*key, slot);
                        staging_bytes = (staging_bytes + 3) & !3;
                        let off = staging_bytes;
                        let len = (*mask_w as usize) * (*mask_h as usize);
                        if coverage.len() >= len {
                            staging_bytes += len;
                            glyph_copies.push((off, slot, &coverage[..len]));
                            op_slots[idx] = Some(slot);
                        }
                    }
                    GpuDrawOp::ImageQuad {
                        src_w,
                        src_h,
                        pixels,
                        ..
                    } => {
                        if *src_w == 0
                            || *src_h == 0
                            || *src_w + 2 > IMAGE_ATLAS_DIM
                            || *src_h + 2 > IMAGE_ATLAS_DIM
                            || pixels.len() < (*src_w as usize) * (*src_h as usize)
                        {
                            continue;
                        }
                        if img_cx + *src_w + 1 > IMAGE_ATLAS_DIM {
                            img_cx = 1;
                            img_cy += img_rh + 1;
                            img_rh = 0;
                        }
                        if img_cy + *src_h + 1 > IMAGE_ATLAS_DIM {
                            continue;
                        }
                        let slot = AtlasSlot {
                            x: img_cx,
                            y: img_cy,
                            w: *src_w,
                            h: *src_h,
                        };
                        img_cx += *src_w + 1;
                        img_rh = img_rh.max(*src_h);
                        staging_bytes = (staging_bytes + 3) & !3;
                        let off = staging_bytes;
                        staging_bytes += (*src_w as usize) * (*src_h as usize) * 4;
                        img_copies.push((off, slot, idx));
                        op_slots[idx] = Some(slot);
                    }
                    _ => {}
                }
            }

            // Wait for any previous frame BEFORE writing staging buffer!
            win.wait_previous_frame();
            if staging_bytes > 0 {
                win.ensure_staging(staging_bytes as VkDeviceSize)?;
                unsafe {
                    for (off, _, bytes) in &glyph_copies {
                        ptr::copy_nonoverlapping(
                            bytes.as_ptr(),
                            win.staging_ptr.add(*off),
                            bytes.len(),
                        );
                    }
                    for (off, _, op_idx) in &img_copies {
                        if let GpuDrawOp::ImageQuad {
                            src_w,
                            src_h,
                            pixels,
                            ..
                        } = &list.ops[*op_idx]
                        {
                            let count = (*src_w as usize) * (*src_h as usize);
                            let dst = std::slice::from_raw_parts_mut(
                                win.staging_ptr.add(*off).cast::<u32>(),
                                count,
                            );
                            for (word, px) in dst.iter_mut().zip(pixels[..count].iter()) {
                                *word = u32::from_ne_bytes([px.red, px.green, px.blue, px.alpha]);
                            }
                        }
                    }
                }
            }

            let swap = present.then(|| win.acquire_swap_image(w, h, false)).transpose()?;
            let cmd = win.begin_one_time_command();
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

            // 1) Upload new glyph masks into persistent glyph atlas.
            if !glyph_copies.is_empty() || !state.glyph_initialized {
                let (old, src_acc, src_stg) = if state.glyph_initialized {
                    (
                        VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
                        VK_ACCESS_SHADER_READ_BIT,
                        VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT,
                    )
                } else {
                    (VK_IMAGE_LAYOUT_UNDEFINED, 0, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT)
                };
                win.barrier(
                    state.glyph_image,
                    subres,
                    old,
                    VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                    src_acc,
                    VK_ACCESS_TRANSFER_WRITE_BIT,
                    src_stg,
                    VK_PIPELINE_STAGE_TRANSFER_BIT,
                );
                for (off, slot, _) in &glyph_copies {
                    let copy = VkBufferImageCopy {
                        buffer_offset: *off as VkDeviceSize,
                        buffer_row_length: 0,
                        buffer_image_height: 0,
                        image_subresource: layers,
                        image_offset: VkOffset3D {
                            x: slot.x as i32,
                            y: slot.y as i32,
                            z: 0,
                        },
                        image_extent: VkExtent3D {
                            width: slot.w,
                            height: slot.h,
                            depth: 1,
                        },
                    };
                    unsafe {
                        (win.fns.cmd_copy_buffer_to_image)(
                            cmd,
                            win.staging_buf,
                            state.glyph_image,
                            VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                            1,
                            &copy,
                        );
                    }
                }
                win.barrier(
                    state.glyph_image,
                    subres,
                    VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                    VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
                    VK_ACCESS_TRANSFER_WRITE_BIT,
                    VK_ACCESS_SHADER_READ_BIT,
                    VK_PIPELINE_STAGE_TRANSFER_BIT,
                    VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT,
                );
                state.glyph_initialized = true;
            }

            // 2) Upload per-frame ImageQuads into image atlas.
            if !img_copies.is_empty() || !state.img_initialized {
                let (old, src_acc, src_stg) = if state.img_initialized {
                    (
                        VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
                        VK_ACCESS_SHADER_READ_BIT,
                        VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT,
                    )
                } else {
                    (VK_IMAGE_LAYOUT_UNDEFINED, 0, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT)
                };
                win.barrier(
                    state.img_image,
                    subres,
                    old,
                    VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                    src_acc,
                    VK_ACCESS_TRANSFER_WRITE_BIT,
                    src_stg,
                    VK_PIPELINE_STAGE_TRANSFER_BIT,
                );
                for (off, slot, _) in &img_copies {
                    let copy = VkBufferImageCopy {
                        buffer_offset: *off as VkDeviceSize,
                        buffer_row_length: 0,
                        buffer_image_height: 0,
                        image_subresource: layers,
                        image_offset: VkOffset3D {
                            x: slot.x as i32,
                            y: slot.y as i32,
                            z: 0,
                        },
                        image_extent: VkExtent3D {
                            width: slot.w,
                            height: slot.h,
                            depth: 1,
                        },
                    };
                    unsafe {
                        (win.fns.cmd_copy_buffer_to_image)(
                            cmd,
                            win.staging_buf,
                            state.img_image,
                            VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                            1,
                            &copy,
                        );
                    }
                }
                win.barrier(
                    state.img_image,
                    subres,
                    VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                    VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
                    VK_ACCESS_TRANSFER_WRITE_BIT,
                    VK_ACCESS_SHADER_READ_BIT,
                    VK_PIPELINE_STAGE_TRANSFER_BIT,
                    VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT,
                );
                state.img_initialized = true;
            }

            // 3) Transition persistent rgba_image -> COLOR_ATTACHMENT_OPTIMAL (preserving pixels!).
            let (rgba_old, rgba_acc, rgba_stg) = if win.rgba_image_initialized {
                (
                    VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                    VK_ACCESS_TRANSFER_READ_BIT,
                    VK_PIPELINE_STAGE_TRANSFER_BIT,
                )
            } else {
                (VK_IMAGE_LAYOUT_UNDEFINED, 0, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT)
            };
            win.barrier(
                win.rgba_image,
                subres,
                rgba_old,
                VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
                rgba_acc,
                VK_ACCESS_COLOR_ATTACHMENT_READ_BIT | VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT,
                rgba_stg,
                VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT,
            );

            // 4) Execute ALL 2D widget ops inside ONE Vulkan render pass!
            let rp_begin = VkRenderPassBeginInfo {
                s_type: VK_STYPE_RENDER_PASS_BEGIN_INFO,
                p_next: ptr::null(),
                render_pass: state.render_pass,
                framebuffer: state.rgba_fb,
                render_area: VkRect2D {
                    offset: VkOffset2D { x: 0, y: 0 },
                    extent: VkExtent2D { width: w, height: h },
                },
                clear_value_count: 0,
                p_clear_values: ptr::null(),
            };
            let viewport = VkViewport {
                x: 0.0,
                y: 0.0,
                width: wf,
                height: hf,
                min_depth: 0.0,
                max_depth: 1.0,
            };
            let to_scissor = |r: PixelRect| VkRect2D {
                offset: VkOffset2D {
                    x: r.x().max(0) as i32,
                    y: r.y().max(0) as i32,
                },
                extent: VkExtent2D {
                    width: r.width(),
                    height: r.height(),
                },
            };
            let inv_glyph = 1.0 / GLYPH_ATLAS_DIM as f32;
            let inv_img = 1.0 / IMAGE_ATLAS_DIM as f32;
            let rgba_f = |c: crate::surface::RgbaPixel| {
                [
                    f32::from(c.red) / 255.0,
                    f32::from(c.green) / 255.0,
                    f32::from(c.blue) / 255.0,
                    f32::from(c.alpha) / 255.0,
                ]
            };

            unsafe {
                (state.fns.cmd_begin_render_pass)(cmd, &rp_begin, VK_SUBPASS_CONTENTS_INLINE);
                (state.fns.cmd_bind_pipeline)(cmd, VK_PIPELINE_BIND_POINT_GRAPHICS, state.pipeline);
                (state.fns.cmd_bind_desc_sets)(
                    cmd,
                    VK_PIPELINE_BIND_POINT_GRAPHICS,
                    state.pipeline_layout,
                    0,
                    1,
                    &state.desc_set,
                    0,
                    ptr::null(),
                );
                (state.fns.cmd_set_viewport)(cmd, 0, 1, &viewport);

                for (idx, op) in list.ops.iter().enumerate() {
                    let (sc, pc) = match op {
                        GpuDrawOp::FillRect { rect, color } => (
                            to_scissor(list.clip),
                            PushConstants2D {
                                rect: [
                                    rect.x() as f32,
                                    rect.y() as f32,
                                    rect.width() as f32,
                                    rect.height() as f32,
                                ],
                                radii: [0.0; 4],
                                fill: rgba_f(*color),
                                border: [0.0; 4],
                                uv: [0.0; 4],
                                params: [wf, hf, 0.0, 0.0],
                            },
                        ),
                        GpuDrawOp::RoundedBox {
                            rect,
                            clip,
                            radii,
                            fill,
                            border_width,
                            border_color,
                        } => {
                            let Some(sc) = clip.intersection(list.clip) else {
                                continue;
                            };
                            (
                                to_scissor(sc),
                                PushConstants2D {
                                    rect: [
                                        rect.x() as f32,
                                        rect.y() as f32,
                                        rect.width() as f32,
                                        rect.height() as f32,
                                    ],
                                    radii: *radii,
                                    fill: rgba_f(*fill),
                                    border: rgba_f(*border_color),
                                    uv: [0.0; 4],
                                    params: [wf, hf, *border_width, 0.0],
                                },
                            )
                        }
                        GpuDrawOp::GlyphQuad {
                            rect, clip, color, ..
                        } => {
                            let (Some(slot), Some(sc)) =
                                (op_slots[idx], clip.intersection(list.clip))
                            else {
                                continue;
                            };
                            (
                                to_scissor(sc),
                                PushConstants2D {
                                    rect: [
                                        rect.x() as f32,
                                        rect.y() as f32,
                                        rect.width() as f32,
                                        rect.height() as f32,
                                    ],
                                    radii: [0.0; 4],
                                    fill: rgba_f(*color),
                                    border: [0.0; 4],
                                    uv: [
                                        slot.x as f32 * inv_glyph,
                                        slot.y as f32 * inv_glyph,
                                        (slot.x + slot.w) as f32 * inv_glyph,
                                        (slot.y + slot.h) as f32 * inv_glyph,
                                    ],
                                    params: [wf, hf, 0.0, 1.0],
                                },
                            )
                        }
                        GpuDrawOp::ImageQuad { rect, clip, .. } => {
                            let (Some(slot), Some(sc)) =
                                (op_slots[idx], clip.intersection(list.clip))
                            else {
                                continue;
                            };
                            (
                                to_scissor(sc),
                                PushConstants2D {
                                    rect: [
                                        rect.x() as f32,
                                        rect.y() as f32,
                                        rect.width() as f32,
                                        rect.height() as f32,
                                    ],
                                    radii: [0.0; 4],
                                    fill: [1.0; 4],
                                    border: [0.0; 4],
                                    uv: [
                                        slot.x as f32 * inv_img,
                                        slot.y as f32 * inv_img,
                                        (slot.x + slot.w) as f32 * inv_img,
                                        (slot.y + slot.h) as f32 * inv_img,
                                    ],
                                    params: [wf, hf, 0.0, 2.0],
                                },
                            )
                        }
                    };
                    (state.fns.cmd_set_scissor)(cmd, 0, 1, &sc);
                    (state.fns.cmd_push_constants)(
                        cmd,
                        state.pipeline_layout,
                        VK_SHADER_STAGE_VERTEX_BIT | VK_SHADER_STAGE_FRAGMENT_BIT,
                        0,
                        size_of::<PushConstants2D>() as u32,
                        (&pc as *const PushConstants2D).cast(),
                    );
                    (state.fns.cmd_draw)(cmd, 4, 1, 0, 0);
                }

                (state.fns.cmd_end_render_pass)(cmd);
            }

            if list.clip.x() <= 0
                && list.clip.y() <= 0
                && list.clip.right() >= i64::from(w)
                && list.clip.bottom() >= i64::from(h)
            {
                win.rgba_image_initialized = true;
            }

            if let Some((image_index, swap_image)) = swap {
                win.blit_rgba_and_present(swap_image, image_index, w, h, false)
            } else {
                win.submit_offscreen()
            }
        })();
        win.vk2d = Some(state);
        res
    }
}
