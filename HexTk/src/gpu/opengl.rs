//! Minimal direct OpenGL/EGL X11 2D widget renderer & presenter via `libEGL.so.1` +
//! `libGLESv2.so.2`/`libGL.so.1` + `libX11.so.6` (`libloading`).
//!
//! Executes widget `GpuDrawList` commands directly on the GPU into a persistent window FBO using:
//! - an analytical SDF rounded-box/solid-rect shader (`FillRect`, `RoundedBox`),
//! - a batched persistent 1024x1024 `GL_ALPHA` glyph atlas shader (`GlyphQuad`), and
//! - a textured RGBA quad shader (`ImageQuad` + FBO blit).
//! Also supports RGBA pixel-frame presentation when callers fall back to CPU rasterization.

#![allow(unsafe_code)]

use super::scene::{GpuDrawList, GpuDrawOp};
use super::{GpuBackendKind, GpuDeviceInfo, GpuError};
use crate::geometry::PixelRect;
use crate::surface::RgbaPixel;
use libloading::Library;
use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_ulong, c_void};
use std::ptr;

type EglDisplay = *mut c_void;
type EglConfig = *mut c_void;
type EglContext = *mut c_void;
type EglSurface = *mut c_void;
type EglBool = c_uint;
type EglInt = i32;
type EglEnum = c_uint;

const EGL_FALSE: EglBool = 0;
const EGL_NONE: EglInt = 0x3038;
const EGL_RED_SIZE: EglInt = 0x3024;
const EGL_GREEN_SIZE: EglInt = 0x3023;
const EGL_BLUE_SIZE: EglInt = 0x3022;
const EGL_ALPHA_SIZE: EglInt = 0x3021;
const EGL_SURFACE_TYPE: EglInt = 0x3033;
const EGL_RENDERABLE_TYPE: EglInt = 0x3040;
const EGL_WINDOW_BIT: EglInt = 0x0004;
const EGL_OPENGL_ES2_BIT: EglInt = 0x0004;
const EGL_OPENGL_ES_API: EglEnum = 0x30A0;
const EGL_CONTEXT_CLIENT_VERSION: EglInt = 0x3098;
const EGL_PLATFORM_WAYLAND_KHR: EglEnum = 0x31D8;

const GL_TEXTURE_2D: c_uint = 0x0DE1;
const GL_ALPHA: c_uint = 0x1906;
const GL_RGBA: c_uint = 0x1908;
const GL_UNSIGNED_BYTE: c_uint = 0x1401;
const GL_NEAREST: c_int = 0x2600;
const GL_CLAMP_TO_EDGE: c_int = 0x812F;
const GL_TEXTURE_MIN_FILTER: c_uint = 0x2801;
const GL_TEXTURE_MAG_FILTER: c_uint = 0x2800;
const GL_TEXTURE_WRAP_S: c_uint = 0x2802;
const GL_TEXTURE_WRAP_T: c_uint = 0x2803;
const GL_UNPACK_ALIGNMENT: c_uint = 0x0CF5;
const GL_FRAGMENT_SHADER: c_uint = 0x8B30;
const GL_VERTEX_SHADER: c_uint = 0x8B31;
const GL_COMPILE_STATUS: c_uint = 0x8B81;
const GL_LINK_STATUS: c_uint = 0x8B82;
const GL_TRIANGLES: c_uint = 0x0004;
const GL_TRIANGLE_STRIP: c_uint = 0x0005;
const GL_FLOAT: c_uint = 0x1406;
const GL_RENDERER: c_uint = 0x1F01;
const GL_TEXTURE0: c_uint = 0x84C0;
const GL_BLEND: c_uint = 0x0BE2;
const GL_SCISSOR_TEST: c_uint = 0x0C11;
const GL_ONE: c_uint = 1;
const GL_SRC_ALPHA: c_uint = 0x0302;
const GL_ONE_MINUS_SRC_ALPHA: c_uint = 0x0303;
const GL_COLOR_BUFFER_BIT: c_uint = 0x4000;
const GL_FRAMEBUFFER: c_uint = 0x8D40;
const GL_COLOR_ATTACHMENT0: c_uint = 0x8CE0;
const GL_FRAMEBUFFER_COMPLETE: c_uint = 0x8CD5;

const ATLAS_DIM: u32 = 1024;

type PfnXOpenDisplay = unsafe extern "C" fn(*const c_char) -> *mut c_void;
type PfnXCloseDisplay = unsafe extern "C" fn(*mut c_void) -> c_int;

type PfnWlEglWindowCreate = unsafe extern "C" fn(*mut c_void, c_int, c_int) -> *mut c_void;
type PfnWlEglWindowResize = unsafe extern "C" fn(*mut c_void, c_int, c_int, c_int, c_int);
type PfnWlEglWindowDestroy = unsafe extern "C" fn(*mut c_void);

type PfnEglGetDisplay = unsafe extern "C" fn(*mut c_void) -> EglDisplay;
type PfnEglGetPlatformDisplay =
    unsafe extern "C" fn(EglEnum, *mut c_void, *const isize) -> EglDisplay;
type PfnEglInitialize = unsafe extern "C" fn(EglDisplay, *mut EglInt, *mut EglInt) -> EglBool;
type PfnEglTerminate = unsafe extern "C" fn(EglDisplay) -> EglBool;
type PfnEglBindApi = unsafe extern "C" fn(EglEnum) -> EglBool;
type PfnEglChooseConfig =
    unsafe extern "C" fn(EglDisplay, *const EglInt, *mut EglConfig, EglInt, *mut EglInt) -> EglBool;
type PfnEglCreateWindowSurface =
    unsafe extern "C" fn(EglDisplay, EglConfig, c_ulong, *const EglInt) -> EglSurface;
type PfnEglDestroySurface = unsafe extern "C" fn(EglDisplay, EglSurface) -> EglBool;
type PfnEglCreateContext =
    unsafe extern "C" fn(EglDisplay, EglConfig, EglContext, *const EglInt) -> EglContext;
type PfnEglDestroyContext = unsafe extern "C" fn(EglDisplay, EglContext) -> EglBool;
type PfnEglMakeCurrent =
    unsafe extern "C" fn(EglDisplay, EglSurface, EglSurface, EglContext) -> EglBool;
type PfnEglSwapBuffers = unsafe extern "C" fn(EglDisplay, EglSurface) -> EglBool;
type PfnEglSwapInterval = unsafe extern "C" fn(EglDisplay, EglInt) -> EglBool;
type PfnEglGetProcAddress = unsafe extern "C" fn(*const c_char) -> *const c_void;

type PfnGlGetString = unsafe extern "C" fn(c_uint) -> *const c_char;
type PfnGlViewport = unsafe extern "C" fn(c_int, c_int, c_int, c_int);
type PfnGlScissor = unsafe extern "C" fn(c_int, c_int, c_int, c_int);
type PfnGlEnable = unsafe extern "C" fn(c_uint);
type PfnGlDisable = unsafe extern "C" fn(c_uint);
type PfnGlBlendFuncSeparate = unsafe extern "C" fn(c_uint, c_uint, c_uint, c_uint);
type PfnGlClearColor = unsafe extern "C" fn(f32, f32, f32, f32);
type PfnGlClear = unsafe extern "C" fn(c_uint);
type PfnGlPixelStorei = unsafe extern "C" fn(c_uint, c_int);
type PfnGlGenTextures = unsafe extern "C" fn(c_int, *mut c_uint);
type PfnGlDeleteTextures = unsafe extern "C" fn(c_int, *const c_uint);
type PfnGlActiveTexture = unsafe extern "C" fn(c_uint);
type PfnGlBindTexture = unsafe extern "C" fn(c_uint, c_uint);
type PfnGlTexParameteri = unsafe extern "C" fn(c_uint, c_uint, c_int);
type PfnGlTexImage2D = unsafe extern "C" fn(
    c_uint, c_int, c_int, c_int, c_int, c_int, c_uint, c_uint, *const c_void,
);
type PfnGlTexSubImage2D = unsafe extern "C" fn(
    c_uint, c_int, c_int, c_int, c_int, c_int, c_uint, c_uint, *const c_void,
);
type PfnGlGenFramebuffers = unsafe extern "C" fn(c_int, *mut c_uint);
type PfnGlDeleteFramebuffers = unsafe extern "C" fn(c_int, *const c_uint);
type PfnGlBindFramebuffer = unsafe extern "C" fn(c_uint, c_uint);
type PfnGlFramebufferTexture2D = unsafe extern "C" fn(c_uint, c_uint, c_uint, c_uint, c_int);
type PfnGlCheckFramebufferStatus = unsafe extern "C" fn(c_uint) -> c_uint;
type PfnGlCreateShader = unsafe extern "C" fn(c_uint) -> c_uint;
type PfnGlShaderSource =
    unsafe extern "C" fn(c_uint, c_int, *const *const c_char, *const c_int);
type PfnGlCompileShader = unsafe extern "C" fn(c_uint);
type PfnGlGetShaderiv = unsafe extern "C" fn(c_uint, c_uint, *mut c_int);
type PfnGlDeleteShader = unsafe extern "C" fn(c_uint);
type PfnGlCreateProgram = unsafe extern "C" fn() -> c_uint;
type PfnGlAttachShader = unsafe extern "C" fn(c_uint, c_uint);
type PfnGlLinkProgram = unsafe extern "C" fn(c_uint);
type PfnGlGetProgramiv = unsafe extern "C" fn(c_uint, c_uint, *mut c_int);
type PfnGlUseProgram = unsafe extern "C" fn(c_uint);
type PfnGlDeleteProgram = unsafe extern "C" fn(c_uint);
type PfnGlGetAttribLocation = unsafe extern "C" fn(c_uint, *const c_char) -> c_int;
type PfnGlGetUniformLocation = unsafe extern "C" fn(c_uint, *const c_char) -> c_int;
type PfnGlUniform1i = unsafe extern "C" fn(c_int, c_int);
type PfnGlUniform1f = unsafe extern "C" fn(c_int, f32);
type PfnGlUniform2f = unsafe extern "C" fn(c_int, f32, f32);
type PfnGlUniform4f = unsafe extern "C" fn(c_int, f32, f32, f32, f32);
type PfnGlEnableVertexAttribArray = unsafe extern "C" fn(c_uint);
type PfnGlDisableVertexAttribArray = unsafe extern "C" fn(c_uint);
type PfnGlVertexAttribPointer =
    unsafe extern "C" fn(c_uint, c_int, c_uint, u8, c_int, *const c_void);
type PfnGlDrawArrays = unsafe extern "C" fn(c_uint, c_int, c_int);

struct GlFns {
    get_string: PfnGlGetString,
    viewport: PfnGlViewport,
    scissor: PfnGlScissor,
    enable: PfnGlEnable,
    disable: PfnGlDisable,
    blend_func_separate: PfnGlBlendFuncSeparate,
    clear_color: PfnGlClearColor,
    clear: PfnGlClear,
    pixel_store_i: PfnGlPixelStorei,
    gen_textures: PfnGlGenTextures,
    delete_textures: PfnGlDeleteTextures,
    active_texture: PfnGlActiveTexture,
    bind_texture: PfnGlBindTexture,
    tex_parameter_i: PfnGlTexParameteri,
    tex_image_2d: PfnGlTexImage2D,
    tex_sub_image_2d: PfnGlTexSubImage2D,
    gen_framebuffers: PfnGlGenFramebuffers,
    delete_framebuffers: PfnGlDeleteFramebuffers,
    bind_framebuffer: PfnGlBindFramebuffer,
    framebuffer_texture_2d: PfnGlFramebufferTexture2D,
    check_framebuffer_status: PfnGlCheckFramebufferStatus,
    create_shader: PfnGlCreateShader,
    shader_source: PfnGlShaderSource,
    compile_shader: PfnGlCompileShader,
    get_shader_iv: PfnGlGetShaderiv,
    delete_shader: PfnGlDeleteShader,
    create_program: PfnGlCreateProgram,
    attach_shader: PfnGlAttachShader,
    link_program: PfnGlLinkProgram,
    get_program_iv: PfnGlGetProgramiv,
    use_program: PfnGlUseProgram,
    delete_program: PfnGlDeleteProgram,
    get_attrib_location: PfnGlGetAttribLocation,
    get_uniform_location: PfnGlGetUniformLocation,
    uniform_1i: PfnGlUniform1i,
    uniform_1f: PfnGlUniform1f,
    uniform_2f: PfnGlUniform2f,
    uniform_4f: PfnGlUniform4f,
    enable_vertex_attrib_array: PfnGlEnableVertexAttribArray,
    disable_vertex_attrib_array: PfnGlDisableVertexAttribArray,
    vertex_attrib_pointer: PfnGlVertexAttribPointer,
    draw_arrays: PfnGlDrawArrays,
}

struct EglFns {
    terminate: PfnEglTerminate,
    destroy_surface: PfnEglDestroySurface,
    destroy_context: PfnEglDestroyContext,
    make_current: PfnEglMakeCurrent,
    swap_buffers: PfnEglSwapBuffers,
}

unsafe fn load_gl_sym<T: Copy>(
    gl_lib: &Library,
    egl_get_proc: PfnEglGetProcAddress,
    name: &'static [u8],
) -> Result<T, GpuError> {
    if let Ok(sym) = unsafe { gl_lib.get::<T>(name) } {
        return Ok(*sym);
    }
    let ptr = unsafe { egl_get_proc(name.as_ptr().cast()) };
    if ptr.is_null() {
        let label = CStr::from_bytes_with_nul(name)
            .map(|s| s.to_string_lossy())
            .unwrap_or_default();
        return Err(GpuError(format!("missing OpenGL symbol {label}")));
    }
    Ok(unsafe { std::mem::transmute_copy(&ptr) })
}

fn is_software_renderer(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("llvmpipe") || lower.contains("softpipe") || lower.contains("swrast")
}

pub(super) fn probe() -> Option<GpuDeviceInfo> {
    let egl_lib = unsafe { Library::new("libEGL.so.1") }.ok()?;
    let gl_lib = unsafe { Library::new("libGLESv2.so.2").or_else(|_| Library::new("libGL.so.1")) }.ok()?;
    let get_display: PfnEglGetDisplay = unsafe { *egl_lib.get(b"eglGetDisplay\0").ok()? };
    let initialize: PfnEglInitialize = unsafe { *egl_lib.get(b"eglInitialize\0").ok()? };
    let terminate: PfnEglTerminate = unsafe { *egl_lib.get(b"eglTerminate\0").ok()? };
    let bind_api: PfnEglBindApi = unsafe { *egl_lib.get(b"eglBindAPI\0").ok()? };
    let choose_cfg: PfnEglChooseConfig = unsafe { *egl_lib.get(b"eglChooseConfig\0").ok()? };
    let create_ctx: PfnEglCreateContext = unsafe { *egl_lib.get(b"eglCreateContext\0").ok()? };
    let destroy_ctx: PfnEglDestroyContext = unsafe { *egl_lib.get(b"eglDestroyContext\0").ok()? };
    let make_current: PfnEglMakeCurrent = unsafe { *egl_lib.get(b"eglMakeCurrent\0").ok()? };
    let get_proc: PfnEglGetProcAddress = unsafe { *egl_lib.get(b"eglGetProcAddress\0").ok()? };
    let gl_get_string: PfnGlGetString = unsafe { load_gl_sym(&gl_lib, get_proc, b"glGetString\0") }.ok()?;

    let dpy = unsafe { get_display(ptr::null_mut()) };
    if dpy.is_null() {
        return None;
    }
    let (mut major, mut minor) = (0, 0);
    if unsafe { initialize(dpy, &mut major, &mut minor) } == EGL_FALSE {
        return None;
    }
    let _ = unsafe { bind_api(EGL_OPENGL_ES_API) };
    let cfg_attrs = [
        EGL_SURFACE_TYPE, EGL_WINDOW_BIT,
        EGL_RENDERABLE_TYPE, EGL_OPENGL_ES2_BIT,
        EGL_RED_SIZE, 8, EGL_GREEN_SIZE, 8, EGL_BLUE_SIZE, 8,
        EGL_NONE,
    ];
    let mut cfg = ptr::null_mut();
    let mut num = 0;
    if unsafe { choose_cfg(dpy, cfg_attrs.as_ptr(), &mut cfg, 1, &mut num) } == EGL_FALSE || num == 0 {
        unsafe { terminate(dpy) };
        return None;
    }
    let ctx_attrs = [EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE];
    let ctx = unsafe { create_ctx(dpy, cfg, ptr::null_mut(), ctx_attrs.as_ptr()) };
    let mut name = format!("OpenGL ES via EGL {major}.{minor}");
    if !ctx.is_null() {
        if unsafe { make_current(dpy, ptr::null_mut(), ptr::null_mut(), ctx) } != EGL_FALSE {
            let ptr = unsafe { gl_get_string(GL_RENDERER) };
            if !ptr.is_null() {
                name = unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
            }
            unsafe { make_current(dpy, ptr::null_mut(), ptr::null_mut(), ptr::null_mut()) };
        }
        unsafe { destroy_ctx(dpy, ctx) };
    }
    unsafe { terminate(dpy) };
    Some(GpuDeviceInfo {
        backend: GpuBackendKind::OpenGl,
        hardware: !is_software_renderer(&name),
        name,
    })
}

// 1) Textured quad shader: used for CPU-fallback fullscreen upload, FBO blit, and ImageQuad.
const QUAD_VERT_SRC: &[u8] = b"\
attribute vec2 a_pos;
attribute vec2 a_uv;
varying vec2 v_uv;
void main() {
    v_uv = a_uv;
    gl_Position = vec4(a_pos, 0.0, 1.0);
}\0";

const QUAD_FRAG_SRC: &[u8] = b"\
precision mediump float;
uniform sampler2D u_tex;
varying vec2 v_uv;
void main() {
    gl_FragColor = texture2D(u_tex, v_uv);
}\0";

// 2) Analytical SDF rounded-box & solid-rect shader (pixel-exact top-down coordinates).
const SDF_VERT_SRC: &[u8] = b"\
attribute vec2 a_px;
uniform vec2 u_viewport;
varying vec2 v_px;
void main() {
    v_px = a_px;
    vec2 ndc = vec2(a_px.x / u_viewport.x * 2.0 - 1.0, 1.0 - a_px.y / u_viewport.y * 2.0);
    gl_Position = vec4(ndc, 0.0, 1.0);
}\0";

const SDF_FRAG_SRC: &[u8] = b"\
precision highp float;
uniform vec4 u_rect;
uniform vec4 u_radii;
uniform vec4 u_fill;
uniform vec4 u_border;
uniform float u_bw;
varying vec2 v_px;
void main() {
    vec2 center = u_rect.xy + u_rect.zw * 0.5;
    vec2 half_sz = u_rect.zw * 0.5;
    vec2 p = v_px - center;
    float r = (p.x < 0.0) ? ((p.y < 0.0) ? u_radii.x : u_radii.w)
                          : ((p.y < 0.0) ? u_radii.y : u_radii.z);
    vec2 q = abs(p) - (half_sz - vec2(r));
    float d_out = length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
    float outer_cov = clamp(0.5 - d_out, 0.0, 1.0);
    if (outer_cov <= 0.0) discard;
    if (u_bw > 0.0 && u_border.a > 0.0) {
        float d_in = d_out + u_bw;
        float inner_cov = clamp(0.5 - d_in, 0.0, 1.0);
        float border_cov = clamp(outer_cov - inner_cov, 0.0, 1.0);
        float fa = u_fill.a * inner_cov;
        float ba = u_border.a * border_cov;
        float out_a = ba + fa * (1.0 - ba);
        if (out_a <= 0.0) discard;
        vec3 rgb = (u_border.rgb * ba + u_fill.rgb * fa * (1.0 - ba)) / out_a;
        gl_FragColor = vec4(rgb, out_a);
    } else {
        gl_FragColor = vec4(u_fill.rgb, u_fill.a * outer_cov);
    }
}\0";

// 3) Batched glyph atlas shader (8 floats per vertex: px, py, u, v, r, g, b, a).
const GLYPH_VERT_SRC: &[u8] = b"\
attribute vec2 a_px;
attribute vec2 a_uv;
attribute vec4 a_color;
uniform vec2 u_viewport;
varying vec2 v_uv;
varying vec4 v_color;
void main() {
    v_uv = a_uv;
    v_color = a_color;
    vec2 ndc = vec2(a_px.x / u_viewport.x * 2.0 - 1.0, 1.0 - a_px.y / u_viewport.y * 2.0);
    gl_Position = vec4(ndc, 0.0, 1.0);
}\0";

const GLYPH_FRAG_SRC: &[u8] = b"\
precision mediump float;
uniform sampler2D u_atlas;
varying vec2 v_uv;
varying vec4 v_color;
void main() {
    float cov = texture2D(u_atlas, v_uv).a;
    if (cov <= 0.0) discard;
    gl_FragColor = vec4(v_color.rgb, v_color.a * cov);
}\0";

// Fullscreen quad with Y flipped (CPU row 0 -> top of screen).
const FULLSCREEN_CPU_VERTS: [f32; 16] = [
    -1.0, -1.0, 0.0, 1.0,
     1.0, -1.0, 1.0, 1.0,
    -1.0,  1.0, 0.0, 0.0,
     1.0,  1.0, 1.0, 0.0,
];

// Fullscreen quad without Y flip (FBO texture -> default framebuffer).
const FULLSCREEN_FBO_VERTS: [f32; 16] = [
    -1.0, -1.0, 0.0, 0.0,
     1.0, -1.0, 1.0, 0.0,
    -1.0,  1.0, 0.0, 1.0,
     1.0,  1.0, 1.0, 1.0,
];

#[derive(Clone, Copy)]
struct AtlasSlot {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

struct GlyphAtlas {
    texture: c_uint,
    cursor_x: u32,
    cursor_y: u32,
    row_h: u32,
    slots: HashMap<u64, AtlasSlot>,
}

impl GlyphAtlas {
    fn new(texture: c_uint) -> Self {
        Self {
            texture,
            cursor_x: 1,
            cursor_y: 1,
            row_h: 0,
            slots: HashMap::with_capacity(512),
        }
    }

    unsafe fn reset(&mut self, gl: &GlFns) {
        self.slots.clear();
        self.cursor_x = 1;
        self.cursor_y = 1;
        self.row_h = 0;
        let zeros = vec![0u8; (ATLAS_DIM * ATLAS_DIM) as usize];
        unsafe {
            (gl.active_texture)(GL_TEXTURE0);
            (gl.bind_texture)(GL_TEXTURE_2D, self.texture);
            (gl.pixel_store_i)(GL_UNPACK_ALIGNMENT, 1);
            (gl.tex_image_2d)(
                GL_TEXTURE_2D,
                0,
                GL_ALPHA as c_int,
                ATLAS_DIM as c_int,
                ATLAS_DIM as c_int,
                0,
                GL_ALPHA,
                GL_UNSIGNED_BYTE,
                zeros.as_ptr().cast(),
            );
            (gl.pixel_store_i)(GL_UNPACK_ALIGNMENT, 4);
        }
    }

    unsafe fn allocate(
        &mut self,
        gl: &GlFns,
        key: u64,
        w: u32,
        h: u32,
        coverage: &[u8],
    ) -> Option<AtlasSlot> {
        if let Some(&slot) = self.slots.get(&key) {
            if slot.w == w && slot.h == h {
                return Some(slot);
            }
        }
        if w == 0 || h == 0 || w + 2 > ATLAS_DIM || h + 2 > ATLAS_DIM {
            return None;
        }
        if self.cursor_x + w + 1 > ATLAS_DIM {
            self.cursor_x = 1;
            self.cursor_y += self.row_h + 1;
            self.row_h = 0;
        }
        if self.cursor_y + h + 1 > ATLAS_DIM {
            unsafe { self.reset(gl) };
        }
        let slot = AtlasSlot {
            x: self.cursor_x,
            y: self.cursor_y,
            w,
            h,
        };
        self.cursor_x += w + 1;
        self.row_h = self.row_h.max(h);
        unsafe {
            (gl.active_texture)(GL_TEXTURE0);
            (gl.bind_texture)(GL_TEXTURE_2D, self.texture);
            (gl.pixel_store_i)(GL_UNPACK_ALIGNMENT, 1);
            (gl.tex_sub_image_2d)(
                GL_TEXTURE_2D,
                0,
                slot.x as c_int,
                slot.y as c_int,
                w as c_int,
                h as c_int,
                GL_ALPHA,
                GL_UNSIGNED_BYTE,
                coverage.as_ptr().cast(),
            );
            (gl.pixel_store_i)(GL_UNPACK_ALIGNMENT, 4);
        }
        self.slots.insert(key, slot);
        Some(slot)
    }
}

struct QuadProgram {
    program: c_uint,
    pos_loc: c_uint,
    uv_loc: c_uint,
}

struct SdfProgram {
    program: c_uint,
    px_loc: c_uint,
    u_viewport: c_int,
    u_rect: c_int,
    u_radii: c_int,
    u_fill: c_int,
    u_border: c_int,
    u_bw: c_int,
}

struct GlyphProgram {
    program: c_uint,
    px_loc: c_uint,
    uv_loc: c_uint,
    color_loc: c_uint,
    u_viewport: c_int,
}

pub(super) struct OpenGlWindow {
    _egl_lib: Library,
    _gl_lib: Library,
    _x11_lib: Option<Library>,
    x_close_display: Option<PfnXCloseDisplay>,
    x_display: *mut c_void,
    _wl_egl_lib: Option<Library>,
    wl_egl_window: *mut c_void,
    wl_egl_resize: Option<PfnWlEglWindowResize>,
    wl_egl_destroy: Option<PfnWlEglWindowDestroy>,
    wl_egl_size: (u32, u32),
    egl: EglFns,
    gl: GlFns,
    egl_display: EglDisplay,
    surface: EglSurface,
    context: EglContext,
    quad: QuadProgram,
    sdf: SdfProgram,
    glyph: GlyphProgram,
    texture: c_uint,
    tex_w: u32,
    tex_h: u32,
    img_texture: c_uint,
    fbo: c_uint,
    fbo_tex: c_uint,
    fbo_w: u32,
    fbo_h: u32,
    fbo_valid: bool,
    atlas: GlyphAtlas,
    scratch: Vec<u8>,
    glyph_verts: Vec<f32>,
}

struct NativeEglTarget {
    x11_lib: Option<Library>,
    x_close_display: Option<PfnXCloseDisplay>,
    x_display: *mut c_void,
    wl_egl_lib: Option<Library>,
    wl_egl_window: *mut c_void,
    wl_egl_resize: Option<PfnWlEglWindowResize>,
    wl_egl_destroy: Option<PfnWlEglWindowDestroy>,
    egl_display: EglDisplay,
    native_window: c_ulong,
}

impl OpenGlWindow {
    pub(super) fn new(
        display_name: Option<&str>,
        window_id: u32,
        width: u32,
        height: u32,
    ) -> Result<(Self, GpuDeviceInfo), GpuError> {
        let egl_lib = unsafe { Library::new("libEGL.so.1") }
            .map_err(|e| GpuError(format!("libEGL.so.1 unavailable: {e}")))?;
        let gl_lib = unsafe {
            Library::new("libGLESv2.so.2").or_else(|_| Library::new("libGL.so.1"))
        }
        .map_err(|e| GpuError(format!("libGLESv2/libGL unavailable: {e}")))?;
        let x11_lib = unsafe { Library::new("libX11.so.6") }
            .map_err(|e| GpuError(format!("libX11.so.6 unavailable: {e}")))?;
        let x_open: PfnXOpenDisplay = unsafe {
            *x11_lib.get(b"XOpenDisplay\0").map_err(|e| GpuError(e.to_string()))?
        };
        let x_close_display: PfnXCloseDisplay = unsafe {
            *x11_lib.get(b"XCloseDisplay\0").map_err(|e| GpuError(e.to_string()))?
        };
        let get_display: PfnEglGetDisplay = unsafe {
            *egl_lib.get(b"eglGetDisplay\0").map_err(|e| GpuError(e.to_string()))?
        };
        let cname = display_name.and_then(|s| CString::new(s).ok());
        let x_display = unsafe { x_open(cname.as_ref().map_or(ptr::null(), |s| s.as_ptr())) };
        if x_display.is_null() {
            return Err(GpuError("XOpenDisplay failed".into()));
        }
        let egl_display = unsafe { get_display(x_display) };
        if egl_display.is_null() {
            unsafe { x_close_display(x_display) };
            return Err(GpuError("eglGetDisplay failed".into()));
        }
        Self::from_native_target(
            egl_lib,
            gl_lib,
            NativeEglTarget {
                x11_lib: Some(x11_lib),
                x_close_display: Some(x_close_display),
                x_display,
                wl_egl_lib: None,
                wl_egl_window: ptr::null_mut(),
                wl_egl_resize: None,
                wl_egl_destroy: None,
                egl_display,
                native_window: c_ulong::from(window_id),
            },
            width,
            height,
        )
    }

    pub(super) fn new_wayland(
        wl_display: *mut c_void,
        wl_surface: *mut c_void,
        width: u32,
        height: u32,
    ) -> Result<(Self, GpuDeviceInfo), GpuError> {
        if wl_display.is_null() || wl_surface.is_null() {
            return Err(GpuError("null Wayland display or surface".into()));
        }
        let egl_lib = unsafe { Library::new("libEGL.so.1") }
            .map_err(|e| GpuError(format!("libEGL.so.1 unavailable: {e}")))?;
        let gl_lib = unsafe {
            Library::new("libGLESv2.so.2").or_else(|_| Library::new("libGL.so.1"))
        }
        .map_err(|e| GpuError(format!("libGLESv2/libGL unavailable: {e}")))?;
        let wl_egl_lib = unsafe { Library::new("libwayland-egl.so.1") }
            .or_else(|_| unsafe { Library::new("libwayland-egl.so") })
            .map_err(|e| GpuError(format!("libwayland-egl.so.1 unavailable: {e}")))?;
        let wl_create: PfnWlEglWindowCreate = unsafe {
            *wl_egl_lib
                .get(b"wl_egl_window_create\0")
                .map_err(|e| GpuError(e.to_string()))?
        };
        let wl_resize: PfnWlEglWindowResize = unsafe {
            *wl_egl_lib
                .get(b"wl_egl_window_resize\0")
                .map_err(|e| GpuError(e.to_string()))?
        };
        let wl_destroy: PfnWlEglWindowDestroy = unsafe {
            *wl_egl_lib
                .get(b"wl_egl_window_destroy\0")
                .map_err(|e| GpuError(e.to_string()))?
        };

        let egl_display = if let Ok(get_plat) =
            unsafe { egl_lib.get::<PfnEglGetPlatformDisplay>(b"eglGetPlatformDisplay\0") }
        {
            unsafe { (*get_plat)(EGL_PLATFORM_WAYLAND_KHR, wl_display, ptr::null()) }
        } else {
            let get_display: PfnEglGetDisplay = unsafe {
                *egl_lib.get(b"eglGetDisplay\0").map_err(|e| GpuError(e.to_string()))?
            };
            unsafe { get_display(wl_display) }
        };
        if egl_display.is_null() {
            return Err(GpuError("eglGetPlatformDisplay(Wayland) failed".into()));
        }
        let w = width.max(1) as c_int;
        let h = height.max(1) as c_int;
        let wl_egl_window = unsafe { wl_create(wl_surface, w, h) };
        if wl_egl_window.is_null() {
            return Err(GpuError("wl_egl_window_create failed".into()));
        }
        Self::from_native_target(
            egl_lib,
            gl_lib,
            NativeEglTarget {
                x11_lib: None,
                x_close_display: None,
                x_display: ptr::null_mut(),
                wl_egl_lib: Some(wl_egl_lib),
                wl_egl_window,
                wl_egl_resize: Some(wl_resize),
                wl_egl_destroy: Some(wl_destroy),
                egl_display,
                native_window: wl_egl_window as usize as c_ulong,
            },
            width,
            height,
        )
    }

    fn from_native_target(
        egl_lib: Library,
        gl_lib: Library,
        target: NativeEglTarget,
        width: u32,
        height: u32,
    ) -> Result<(Self, GpuDeviceInfo), GpuError> {
        let initialize: PfnEglInitialize = unsafe {
            *egl_lib.get(b"eglInitialize\0").map_err(|e| GpuError(e.to_string()))?
        };
        let bind_api: PfnEglBindApi = unsafe {
            *egl_lib.get(b"eglBindAPI\0").map_err(|e| GpuError(e.to_string()))?
        };
        let choose_cfg: PfnEglChooseConfig = unsafe {
            *egl_lib.get(b"eglChooseConfig\0").map_err(|e| GpuError(e.to_string()))?
        };
        let create_surface: PfnEglCreateWindowSurface = unsafe {
            *egl_lib.get(b"eglCreateWindowSurface\0").map_err(|e| GpuError(e.to_string()))?
        };
        let create_ctx: PfnEglCreateContext = unsafe {
            *egl_lib.get(b"eglCreateContext\0").map_err(|e| GpuError(e.to_string()))?
        };
        let swap_interval: PfnEglSwapInterval = unsafe {
            *egl_lib.get(b"eglSwapInterval\0").map_err(|e| GpuError(e.to_string()))?
        };
        let get_proc: PfnEglGetProcAddress = unsafe {
            *egl_lib.get(b"eglGetProcAddress\0").map_err(|e| GpuError(e.to_string()))?
        };
        let egl = unsafe {
            EglFns {
                terminate: *egl_lib.get(b"eglTerminate\0").map_err(|e| GpuError(e.to_string()))?,
                destroy_surface: *egl_lib.get(b"eglDestroySurface\0").map_err(|e| GpuError(e.to_string()))?,
                destroy_context: *egl_lib.get(b"eglDestroyContext\0").map_err(|e| GpuError(e.to_string()))?,
                make_current: *egl_lib.get(b"eglMakeCurrent\0").map_err(|e| GpuError(e.to_string()))?,
                swap_buffers: *egl_lib.get(b"eglSwapBuffers\0").map_err(|e| GpuError(e.to_string()))?,
            }
        };
        let gl = unsafe {
            GlFns {
                get_string: load_gl_sym(&gl_lib, get_proc, b"glGetString\0")?,
                viewport: load_gl_sym(&gl_lib, get_proc, b"glViewport\0")?,
                scissor: load_gl_sym(&gl_lib, get_proc, b"glScissor\0")?,
                enable: load_gl_sym(&gl_lib, get_proc, b"glEnable\0")?,
                disable: load_gl_sym(&gl_lib, get_proc, b"glDisable\0")?,
                blend_func_separate: load_gl_sym(&gl_lib, get_proc, b"glBlendFuncSeparate\0")?,
                clear_color: load_gl_sym(&gl_lib, get_proc, b"glClearColor\0")?,
                clear: load_gl_sym(&gl_lib, get_proc, b"glClear\0")?,
                pixel_store_i: load_gl_sym(&gl_lib, get_proc, b"glPixelStorei\0")?,
                gen_textures: load_gl_sym(&gl_lib, get_proc, b"glGenTextures\0")?,
                delete_textures: load_gl_sym(&gl_lib, get_proc, b"glDeleteTextures\0")?,
                active_texture: load_gl_sym(&gl_lib, get_proc, b"glActiveTexture\0")?,
                bind_texture: load_gl_sym(&gl_lib, get_proc, b"glBindTexture\0")?,
                tex_parameter_i: load_gl_sym(&gl_lib, get_proc, b"glTexParameteri\0")?,
                tex_image_2d: load_gl_sym(&gl_lib, get_proc, b"glTexImage2D\0")?,
                tex_sub_image_2d: load_gl_sym(&gl_lib, get_proc, b"glTexSubImage2D\0")?,
                gen_framebuffers: load_gl_sym(&gl_lib, get_proc, b"glGenFramebuffers\0")?,
                delete_framebuffers: load_gl_sym(&gl_lib, get_proc, b"glDeleteFramebuffers\0")?,
                bind_framebuffer: load_gl_sym(&gl_lib, get_proc, b"glBindFramebuffer\0")?,
                framebuffer_texture_2d: load_gl_sym(&gl_lib, get_proc, b"glFramebufferTexture2D\0")?,
                check_framebuffer_status: load_gl_sym(&gl_lib, get_proc, b"glCheckFramebufferStatus\0")?,
                create_shader: load_gl_sym(&gl_lib, get_proc, b"glCreateShader\0")?,
                shader_source: load_gl_sym(&gl_lib, get_proc, b"glShaderSource\0")?,
                compile_shader: load_gl_sym(&gl_lib, get_proc, b"glCompileShader\0")?,
                get_shader_iv: load_gl_sym(&gl_lib, get_proc, b"glGetShaderiv\0")?,
                delete_shader: load_gl_sym(&gl_lib, get_proc, b"glDeleteShader\0")?,
                create_program: load_gl_sym(&gl_lib, get_proc, b"glCreateProgram\0")?,
                attach_shader: load_gl_sym(&gl_lib, get_proc, b"glAttachShader\0")?,
                link_program: load_gl_sym(&gl_lib, get_proc, b"glLinkProgram\0")?,
                get_program_iv: load_gl_sym(&gl_lib, get_proc, b"glGetProgramiv\0")?,
                use_program: load_gl_sym(&gl_lib, get_proc, b"glUseProgram\0")?,
                delete_program: load_gl_sym(&gl_lib, get_proc, b"glDeleteProgram\0")?,
                get_attrib_location: load_gl_sym(&gl_lib, get_proc, b"glGetAttribLocation\0")?,
                get_uniform_location: load_gl_sym(&gl_lib, get_proc, b"glGetUniformLocation\0")?,
                uniform_1i: load_gl_sym(&gl_lib, get_proc, b"glUniform1i\0")?,
                uniform_1f: load_gl_sym(&gl_lib, get_proc, b"glUniform1f\0")?,
                uniform_2f: load_gl_sym(&gl_lib, get_proc, b"glUniform2f\0")?,
                uniform_4f: load_gl_sym(&gl_lib, get_proc, b"glUniform4f\0")?,
                enable_vertex_attrib_array: load_gl_sym(&gl_lib, get_proc, b"glEnableVertexAttribArray\0")?,
                disable_vertex_attrib_array: load_gl_sym(&gl_lib, get_proc, b"glDisableVertexAttribArray\0")?,
                vertex_attrib_pointer: load_gl_sym(&gl_lib, get_proc, b"glVertexAttribPointer\0")?,
                draw_arrays: load_gl_sym(&gl_lib, get_proc, b"glDrawArrays\0")?,
            }
        };

        let cleanup_target = |terminate_egl: bool| unsafe {
            if terminate_egl && !target.egl_display.is_null() {
                (egl.terminate)(target.egl_display);
            }
            if let Some(destroy) = target.wl_egl_destroy {
                if !target.wl_egl_window.is_null() {
                    destroy(target.wl_egl_window);
                }
            }
            if let Some(close) = target.x_close_display {
                if !target.x_display.is_null() {
                    close(target.x_display);
                }
            }
        };

        let egl_display = target.egl_display;
        let (mut major, mut minor) = (0, 0);
        if egl_display.is_null()
            || unsafe { initialize(egl_display, &mut major, &mut minor) } == EGL_FALSE
        {
            cleanup_target(false);
            return Err(GpuError("eglInitialize failed".into()));
        }
        let _ = unsafe { bind_api(EGL_OPENGL_ES_API) };
        let cfg_attrs = [
            EGL_SURFACE_TYPE, EGL_WINDOW_BIT,
            EGL_RENDERABLE_TYPE, EGL_OPENGL_ES2_BIT,
            EGL_RED_SIZE, 8, EGL_GREEN_SIZE, 8, EGL_BLUE_SIZE, 8, EGL_ALPHA_SIZE, 8,
            EGL_NONE,
        ];
        let mut cfg = ptr::null_mut();
        let mut num = 0;
        if unsafe { choose_cfg(egl_display, cfg_attrs.as_ptr(), &mut cfg, 1, &mut num) }
            == EGL_FALSE
            || num == 0
        {
            cleanup_target(true);
            return Err(GpuError("eglChooseConfig found no RGBA8 config".into()));
        }
        let surface =
            unsafe { create_surface(egl_display, cfg, target.native_window, ptr::null()) };
        if surface.is_null() {
            cleanup_target(true);
            return Err(GpuError("eglCreateWindowSurface failed".into()));
        }
        let ctx_attrs = [EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE];
        let context = unsafe { create_ctx(egl_display, cfg, ptr::null_mut(), ctx_attrs.as_ptr()) };
        if context.is_null() {
            unsafe { (egl.destroy_surface)(egl_display, surface) };
            cleanup_target(true);
            return Err(GpuError("eglCreateContext failed".into()));
        }

        let mut win = Self {
            _egl_lib: egl_lib,
            _gl_lib: gl_lib,
            _x11_lib: target.x11_lib,
            x_close_display: target.x_close_display,
            x_display: target.x_display,
            _wl_egl_lib: target.wl_egl_lib,
            wl_egl_window: target.wl_egl_window,
            wl_egl_resize: target.wl_egl_resize,
            wl_egl_destroy: target.wl_egl_destroy,
            wl_egl_size: (width.max(1), height.max(1)),
            egl,
            gl,
            egl_display,
            surface,
            context,
            quad: QuadProgram { program: 0, pos_loc: 0, uv_loc: 0 },
            sdf: SdfProgram {
                program: 0,
                px_loc: 0,
                u_viewport: -1,
                u_rect: -1,
                u_radii: -1,
                u_fill: -1,
                u_border: -1,
                u_bw: -1,
            },
            glyph: GlyphProgram {
                program: 0,
                px_loc: 0,
                uv_loc: 0,
                color_loc: 0,
                u_viewport: -1,
            },
            texture: 0,
            tex_w: 0,
            tex_h: 0,
            img_texture: 0,
            fbo: 0,
            fbo_tex: 0,
            fbo_w: 0,
            fbo_h: 0,
            fbo_valid: false,
            atlas: GlyphAtlas::new(0),
            scratch: Vec::new(),
            glyph_verts: Vec::with_capacity(4096),
        };

        let info = win.init_gl(swap_interval, width.max(1), height.max(1))?;
        Ok((win, info))
    }

    fn init_gl(
        &mut self,
        swap_interval: PfnEglSwapInterval,
        width: u32,
        height: u32,
    ) -> Result<GpuDeviceInfo, GpuError> {
        unsafe {
            self.resize_wl_egl_if_needed(width, height);
            if (self.egl.make_current)(self.egl_display, self.surface, self.surface, self.context) == EGL_FALSE {
                return Err(GpuError("eglMakeCurrent failed".into()));
            }
            let _ = swap_interval(self.egl_display, 0);
            let renderer_ptr = (self.gl.get_string)(GL_RENDERER);
            let name = if renderer_ptr.is_null() {
                "OpenGL ES".to_owned()
            } else {
                CStr::from_ptr(renderer_ptr).to_string_lossy().into_owned()
            };

            let quad_prog = link_program(&self.gl, QUAD_VERT_SRC, QUAD_FRAG_SRC)?;
            self.quad = QuadProgram {
                program: quad_prog,
                pos_loc: (self.gl.get_attrib_location)(quad_prog, b"a_pos\0".as_ptr().cast()).max(0) as c_uint,
                uv_loc: (self.gl.get_attrib_location)(quad_prog, b"a_uv\0".as_ptr().cast()).max(0) as c_uint,
            };
            (self.gl.use_program)(quad_prog);
            let tex_loc = (self.gl.get_uniform_location)(quad_prog, b"u_tex\0".as_ptr().cast());
            if tex_loc >= 0 {
                (self.gl.uniform_1i)(tex_loc, 0);
            }

            let sdf_prog = link_program(&self.gl, SDF_VERT_SRC, SDF_FRAG_SRC)?;
            self.sdf = SdfProgram {
                program: sdf_prog,
                px_loc: (self.gl.get_attrib_location)(sdf_prog, b"a_px\0".as_ptr().cast()).max(0) as c_uint,
                u_viewport: (self.gl.get_uniform_location)(sdf_prog, b"u_viewport\0".as_ptr().cast()),
                u_rect: (self.gl.get_uniform_location)(sdf_prog, b"u_rect\0".as_ptr().cast()),
                u_radii: (self.gl.get_uniform_location)(sdf_prog, b"u_radii\0".as_ptr().cast()),
                u_fill: (self.gl.get_uniform_location)(sdf_prog, b"u_fill\0".as_ptr().cast()),
                u_border: (self.gl.get_uniform_location)(sdf_prog, b"u_border\0".as_ptr().cast()),
                u_bw: (self.gl.get_uniform_location)(sdf_prog, b"u_bw\0".as_ptr().cast()),
            };

            let glyph_prog = link_program(&self.gl, GLYPH_VERT_SRC, GLYPH_FRAG_SRC)?;
            self.glyph = GlyphProgram {
                program: glyph_prog,
                px_loc: (self.gl.get_attrib_location)(glyph_prog, b"a_px\0".as_ptr().cast()).max(0) as c_uint,
                uv_loc: (self.gl.get_attrib_location)(glyph_prog, b"a_uv\0".as_ptr().cast()).max(0) as c_uint,
                color_loc: (self.gl.get_attrib_location)(glyph_prog, b"a_color\0".as_ptr().cast()).max(0) as c_uint,
                u_viewport: (self.gl.get_uniform_location)(glyph_prog, b"u_viewport\0".as_ptr().cast()),
            };
            (self.gl.use_program)(glyph_prog);
            let atlas_loc = (self.gl.get_uniform_location)(glyph_prog, b"u_atlas\0".as_ptr().cast());
            if atlas_loc >= 0 {
                (self.gl.uniform_1i)(atlas_loc, 0);
            }

            let mut texs = [0u32; 4];
            (self.gl.gen_textures)(4, texs.as_mut_ptr());
            self.texture = texs[0];
            self.img_texture = texs[1];
            self.fbo_tex = texs[2];
            let atlas_tex = texs[3];
            for tex in texs {
                (self.gl.active_texture)(GL_TEXTURE0);
                (self.gl.bind_texture)(GL_TEXTURE_2D, tex);
                (self.gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
                (self.gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
                (self.gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
                (self.gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
            }
            self.atlas = GlyphAtlas::new(atlas_tex);
            self.atlas.reset(&self.gl);

            (self.gl.gen_framebuffers)(1, &mut self.fbo);
            self.ensure_fbo(width, height)?;
            (self.gl.pixel_store_i)(GL_UNPACK_ALIGNMENT, 4);
            (self.gl.viewport)(0, 0, width as c_int, height as c_int);
            (self.egl.make_current)(self.egl_display, ptr::null_mut(), ptr::null_mut(), ptr::null_mut());

            Ok(GpuDeviceInfo {
                backend: GpuBackendKind::OpenGl,
                hardware: !is_software_renderer(&name),
                name,
            })
        }
    }

    unsafe fn resize_wl_egl_if_needed(&mut self, width: u32, height: u32) {
        if let Some(resize) = self.wl_egl_resize {
            if !self.wl_egl_window.is_null() && self.wl_egl_size != (width, height) {
                unsafe { resize(self.wl_egl_window, width as c_int, height as c_int, 0, 0) };
                self.wl_egl_size = (width, height);
            }
        }
    }

    unsafe fn ensure_fbo(&mut self, width: u32, height: u32) -> Result<(), GpuError> {
        unsafe { self.resize_wl_egl_if_needed(width, height) };
        if self.fbo_w == width && self.fbo_h == height {
            return Ok(());
        }
        unsafe {
            (self.gl.active_texture)(GL_TEXTURE0);
            (self.gl.bind_texture)(GL_TEXTURE_2D, self.fbo_tex);
            (self.gl.tex_image_2d)(
                GL_TEXTURE_2D,
                0,
                GL_RGBA as c_int,
                width as c_int,
                height as c_int,
                0,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                ptr::null(),
            );
            (self.gl.bind_framebuffer)(GL_FRAMEBUFFER, self.fbo);
            (self.gl.framebuffer_texture_2d)(
                GL_FRAMEBUFFER,
                GL_COLOR_ATTACHMENT0,
                GL_TEXTURE_2D,
                self.fbo_tex,
                0,
            );
            let status = (self.gl.check_framebuffer_status)(GL_FRAMEBUFFER);
            (self.gl.bind_framebuffer)(GL_FRAMEBUFFER, 0);
            if status != GL_FRAMEBUFFER_COMPLETE {
                return Err(GpuError(format!("OpenGL FBO incomplete: 0x{status:x}")));
            }
        }
        self.fbo_w = width;
        self.fbo_h = height;
        self.fbo_valid = false;
        Ok(())
    }

    pub(super) fn needs_full_redraw(&self, width: u32, height: u32) -> bool {
        !self.fbo_valid || self.fbo_w != width || self.fbo_h != height
    }

    /// Executes a `GpuDrawList` directly on the GPU into the persistent window FBO,
    /// blits the FBO to the window surface, and presents via `eglSwapBuffers`.
    pub(super) fn render_draw_list(&mut self, list: &GpuDrawList, present: bool) -> Result<(), GpuError> {
        let w = list.width.max(1);
        let h = list.height.max(1);
        let wf = w as f32;
        let hf = h as f32;

        unsafe {
            self.resize_wl_egl_if_needed(w, h);
            if (self.egl.make_current)(self.egl_display, self.surface, self.surface, self.context) == EGL_FALSE {
                return Err(GpuError("eglMakeCurrent failed".into()));
            }
            let result = (|| -> Result<(), GpuError> {
                self.ensure_fbo(w, h)?;
                (self.gl.bind_framebuffer)(GL_FRAMEBUFFER, self.fbo);
                (self.gl.viewport)(0, 0, w as c_int, h as c_int);
                (self.gl.enable)(GL_SCISSOR_TEST);
                set_scissor_top_down(&self.gl, list.clip, h);
                if list.clear_clip {
                    (self.gl.clear_color)(0.0, 0.0, 0.0, 0.0);
                    (self.gl.clear)(GL_COLOR_BUFFER_BIT);
                }
                (self.gl.enable)(GL_BLEND);
                (self.gl.blend_func_separate)(
                    GL_SRC_ALPHA,
                    GL_ONE_MINUS_SRC_ALPHA,
                    GL_ONE,
                    GL_ONE_MINUS_SRC_ALPHA,
                );

                let mut i = 0;
                while i < list.ops.len() {
                    match &list.ops[i] {
                        GpuDrawOp::FillRect { rect, color } => {
                            set_scissor_top_down(&self.gl, list.clip, h);
                            self.draw_sdf_box(
                                wf,
                                hf,
                                *rect,
                                [0.0; 4],
                                *color,
                                0.0,
                                RgbaPixel::TRANSPARENT,
                            );
                            i += 1;
                        }
                        GpuDrawOp::RoundedBox {
                            rect,
                            clip,
                            radii,
                            fill,
                            border_width,
                            border_color,
                        } => {
                            if let Some(sc) = clip.intersection(list.clip) {
                                set_scissor_top_down(&self.gl, sc, h);
                                self.draw_sdf_box(
                                    wf,
                                    hf,
                                    *rect,
                                    *radii,
                                    *fill,
                                    *border_width,
                                    *border_color,
                                );
                            }
                            i += 1;
                        }
                        GpuDrawOp::GlyphQuad { clip: first_clip, .. } => {
                            // Batch consecutive GlyphQuads sharing the same clip into one draw call.
                            let batch_clip = *first_clip;
                            self.glyph_verts.clear();
                            let inv_atlas = 1.0 / ATLAS_DIM as f32;
                            while i < list.ops.len() {
                                let GpuDrawOp::GlyphQuad {
                                    key,
                                    rect,
                                    clip,
                                    color,
                                    mask_w,
                                    mask_h,
                                    coverage,
                                } = &list.ops[i]
                                else {
                                    break;
                                };
                                if *clip != batch_clip {
                                    break;
                                }
                                if let Some(slot) =
                                    self.atlas.allocate(&self.gl, *key, *mask_w, *mask_h, coverage)
                                {
                                    let x0 = rect.x() as f32;
                                    let y0 = rect.y() as f32;
                                    let x1 = rect.right() as f32;
                                    let y1 = rect.bottom() as f32;
                                    let u0 = slot.x as f32 * inv_atlas;
                                    let v0 = slot.y as f32 * inv_atlas;
                                    let u1 = (slot.x + slot.w) as f32 * inv_atlas;
                                    let v1 = (slot.y + slot.h) as f32 * inv_atlas;
                                    let r = f32::from(color.red) / 255.0;
                                    let g = f32::from(color.green) / 255.0;
                                    let b = f32::from(color.blue) / 255.0;
                                    let a = f32::from(color.alpha) / 255.0;
                                    self.glyph_verts.extend_from_slice(&[
                                        x0, y0, u0, v0, r, g, b, a,
                                        x1, y0, u1, v0, r, g, b, a,
                                        x0, y1, u0, v1, r, g, b, a,
                                        x1, y0, u1, v0, r, g, b, a,
                                        x1, y1, u1, v1, r, g, b, a,
                                        x0, y1, u0, v1, r, g, b, a,
                                    ]);
                                }
                                i += 1;
                            }
                            if !self.glyph_verts.is_empty() {
                                if let Some(sc) = batch_clip.intersection(list.clip) {
                                    set_scissor_top_down(&self.gl, sc, h);
                                    self.flush_glyph_batch(wf, hf);
                                }
                            }
                        }
                        GpuDrawOp::ImageQuad {
                            rect,
                            clip,
                            src_w,
                            src_h,
                            pixels,
                        } => {
                            if *src_w > 0 && *src_h > 0 && !pixels.is_empty() {
                                if let Some(sc) = clip.intersection(list.clip) {
                                    set_scissor_top_down(&self.gl, sc, h);
                                    self.draw_image_quad(wf, hf, *rect, *src_w, *src_h, pixels);
                                }
                            }
                            i += 1;
                        }
                    }
                }

                // Mark FBO valid once a full-window pass completes.
                if list.clip.x() <= 0
                    && list.clip.y() <= 0
                    && list.clip.right() >= i64::from(w)
                    && list.clip.bottom() >= i64::from(h)
                {
                    self.fbo_valid = true;
                }

                if !present {
                    return Ok(());
                }
                // Only swap once all child passes have updated the persistent FBO.
                (self.gl.bind_framebuffer)(GL_FRAMEBUFFER, 0);
                (self.gl.disable)(GL_SCISSOR_TEST);
                (self.gl.disable)(GL_BLEND);
                (self.gl.viewport)(0, 0, w as c_int, h as c_int);
                (self.gl.active_texture)(GL_TEXTURE0);
                (self.gl.bind_texture)(GL_TEXTURE_2D, self.fbo_tex);
                self.draw_textured_strip(&FULLSCREEN_FBO_VERTS);
                let ok = (self.egl.swap_buffers)(self.egl_display, self.surface);
                if ok == EGL_FALSE {
                    return Err(GpuError("eglSwapBuffers failed".into()));
                }
                Ok(())
            })();
            (self.egl.make_current)(self.egl_display, ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
            result
        }
    }

    unsafe fn draw_sdf_box(
        &self,
        wf: f32,
        hf: f32,
        rect: PixelRect,
        radii: [f32; 4],
        fill: RgbaPixel,
        bw: f32,
        border: RgbaPixel,
    ) {
        let x0 = rect.x() as f32;
        let y0 = rect.y() as f32;
        let x1 = rect.right() as f32;
        let y1 = rect.bottom() as f32;
        let verts: [f32; 8] = [x0, y0, x1, y0, x0, y1, x1, y1];
        unsafe {
            (self.gl.use_program)(self.sdf.program);
            (self.gl.uniform_2f)(self.sdf.u_viewport, wf, hf);
            (self.gl.uniform_4f)(self.sdf.u_rect, x0, y0, x1 - x0, y1 - y0);
            (self.gl.uniform_4f)(self.sdf.u_radii, radii[0], radii[1], radii[2], radii[3]);
            (self.gl.uniform_4f)(
                self.sdf.u_fill,
                f32::from(fill.red) / 255.0,
                f32::from(fill.green) / 255.0,
                f32::from(fill.blue) / 255.0,
                f32::from(fill.alpha) / 255.0,
            );
            (self.gl.uniform_4f)(
                self.sdf.u_border,
                f32::from(border.red) / 255.0,
                f32::from(border.green) / 255.0,
                f32::from(border.blue) / 255.0,
                f32::from(border.alpha) / 255.0,
            );
            (self.gl.uniform_1f)(self.sdf.u_bw, bw);
            (self.gl.enable_vertex_attrib_array)(self.sdf.px_loc);
            (self.gl.vertex_attrib_pointer)(
                self.sdf.px_loc,
                2,
                GL_FLOAT,
                0,
                0,
                verts.as_ptr().cast(),
            );
            (self.gl.draw_arrays)(GL_TRIANGLE_STRIP, 0, 4);
            (self.gl.disable_vertex_attrib_array)(self.sdf.px_loc);
        }
    }

    unsafe fn flush_glyph_batch(&self, wf: f32, hf: f32) {
        let stride = (8 * std::mem::size_of::<f32>()) as c_int;
        let base = self.glyph_verts.as_ptr();
        let count = (self.glyph_verts.len() / 8) as c_int;
        unsafe {
            (self.gl.active_texture)(GL_TEXTURE0);
            (self.gl.bind_texture)(GL_TEXTURE_2D, self.atlas.texture);
            (self.gl.use_program)(self.glyph.program);
            (self.gl.uniform_2f)(self.glyph.u_viewport, wf, hf);
            (self.gl.enable_vertex_attrib_array)(self.glyph.px_loc);
            (self.gl.enable_vertex_attrib_array)(self.glyph.uv_loc);
            (self.gl.enable_vertex_attrib_array)(self.glyph.color_loc);
            (self.gl.vertex_attrib_pointer)(self.glyph.px_loc, 2, GL_FLOAT, 0, stride, base.cast());
            (self.gl.vertex_attrib_pointer)(
                self.glyph.uv_loc,
                2,
                GL_FLOAT,
                0,
                stride,
                base.add(2).cast(),
            );
            (self.gl.vertex_attrib_pointer)(
                self.glyph.color_loc,
                4,
                GL_FLOAT,
                0,
                stride,
                base.add(4).cast(),
            );
            (self.gl.draw_arrays)(GL_TRIANGLES, 0, count);
            (self.gl.disable_vertex_attrib_array)(self.glyph.px_loc);
            (self.gl.disable_vertex_attrib_array)(self.glyph.uv_loc);
            (self.gl.disable_vertex_attrib_array)(self.glyph.color_loc);
        }
    }

    unsafe fn draw_image_quad(
        &mut self,
        wf: f32,
        hf: f32,
        rect: PixelRect,
        src_w: u32,
        src_h: u32,
        pixels: &[RgbaPixel],
    ) {
        self.scratch.clear();
        self.scratch.reserve(pixels.len() * 4);
        for px in pixels {
            self.scratch.extend_from_slice(&[px.red, px.green, px.blue, px.alpha]);
        }
        let x0 = rect.x() as f32 / wf * 2.0 - 1.0;
        let x1 = rect.right() as f32 / wf * 2.0 - 1.0;
        let y0 = 1.0 - rect.y() as f32 / hf * 2.0;
        let y1 = 1.0 - rect.bottom() as f32 / hf * 2.0;
        let verts: [f32; 16] = [
            x0, y0, 0.0, 0.0,
            x1, y0, 1.0, 0.0,
            x0, y1, 0.0, 1.0,
            x1, y1, 1.0, 1.0,
        ];
        unsafe {
            (self.gl.active_texture)(GL_TEXTURE0);
            (self.gl.bind_texture)(GL_TEXTURE_2D, self.img_texture);
            (self.gl.tex_image_2d)(
                GL_TEXTURE_2D,
                0,
                GL_RGBA as c_int,
                src_w as c_int,
                src_h as c_int,
                0,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                self.scratch.as_ptr().cast(),
            );
            self.draw_textured_strip(&verts);
        }
    }

    unsafe fn draw_textured_strip(&self, verts: &[f32; 16]) {
        let stride = (4 * std::mem::size_of::<f32>()) as c_int;
        let base = verts.as_ptr();
        unsafe {
            (self.gl.use_program)(self.quad.program);
            (self.gl.enable_vertex_attrib_array)(self.quad.pos_loc);
            (self.gl.enable_vertex_attrib_array)(self.quad.uv_loc);
            (self.gl.vertex_attrib_pointer)(self.quad.pos_loc, 2, GL_FLOAT, 0, stride, base.cast());
            (self.gl.vertex_attrib_pointer)(
                self.quad.uv_loc,
                2,
                GL_FLOAT,
                0,
                stride,
                base.add(2).cast(),
            );
            (self.gl.draw_arrays)(GL_TRIANGLE_STRIP, 0, 4);
            (self.gl.disable_vertex_attrib_array)(self.quad.pos_loc);
            (self.gl.disable_vertex_attrib_array)(self.quad.uv_loc);
        }
    }

    pub(super) fn present_rgba(
        &mut self,
        pixels: &[RgbaPixel],
        width: u32,
        height: u32,
        alpha: bool,
    ) -> Result<(), GpuError> {
        self.scratch.clear();
        self.scratch.reserve(pixels.len() * 4);
        for px in pixels {
            let p = if alpha || px.alpha == 255 {
                *px
            } else {
                px.source_over(RgbaPixel::BLACK)
            };
            self.scratch.extend_from_slice(&[p.red, p.green, p.blue, p.alpha]);
        }

        unsafe {
            self.resize_wl_egl_if_needed(width, height);
            if (self.egl.make_current)(self.egl_display, self.surface, self.surface, self.context) == EGL_FALSE {
                return Err(GpuError("eglMakeCurrent failed".into()));
            }
            (self.gl.bind_framebuffer)(GL_FRAMEBUFFER, 0);
            (self.gl.disable)(GL_SCISSOR_TEST);
            (self.gl.disable)(GL_BLEND);
            (self.gl.viewport)(0, 0, width as c_int, height as c_int);
            (self.gl.active_texture)(GL_TEXTURE0);
            (self.gl.bind_texture)(GL_TEXTURE_2D, self.texture);
            if self.tex_w != width || self.tex_h != height {
                (self.gl.tex_image_2d)(
                    GL_TEXTURE_2D,
                    0,
                    GL_RGBA as c_int,
                    width as c_int,
                    height as c_int,
                    0,
                    GL_RGBA,
                    GL_UNSIGNED_BYTE,
                    self.scratch.as_ptr().cast(),
                );
                self.tex_w = width;
                self.tex_h = height;
            } else {
                (self.gl.tex_sub_image_2d)(
                    GL_TEXTURE_2D,
                    0,
                    0,
                    0,
                    width as c_int,
                    height as c_int,
                    GL_RGBA,
                    GL_UNSIGNED_BYTE,
                    self.scratch.as_ptr().cast(),
                );
            }
            self.draw_textured_strip(&FULLSCREEN_CPU_VERTS);
            self.fbo_valid = false;
            let ok = (self.egl.swap_buffers)(self.egl_display, self.surface);
            (self.egl.make_current)(self.egl_display, ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
            if ok == EGL_FALSE {
                return Err(GpuError("eglSwapBuffers failed".into()));
            }
        }
        Ok(())
    }
}

unsafe fn set_scissor_top_down(gl: &GlFns, rect: PixelRect, viewport_h: u32) {
    let x = rect.x().max(0) as c_int;
    let y = (i64::from(viewport_h) - rect.bottom()).max(0) as c_int;
    let w = rect.width() as c_int;
    let h = rect.height() as c_int;
    unsafe { (gl.scissor)(x, y, w, h) };
}

unsafe fn compile_shader(gl: &GlFns, kind: c_uint, source: &'static [u8]) -> Result<c_uint, GpuError> {
    let shader = unsafe { (gl.create_shader)(kind) };
    let ptr = source.as_ptr().cast::<c_char>();
    unsafe {
        (gl.shader_source)(shader, 1, &ptr, ptr::null());
        (gl.compile_shader)(shader);
    }
    let mut ok = 0;
    unsafe { (gl.get_shader_iv)(shader, GL_COMPILE_STATUS, &mut ok) };
    if ok == 0 {
        unsafe { (gl.delete_shader)(shader) };
        return Err(GpuError("OpenGL shader compilation failed".into()));
    }
    Ok(shader)
}

unsafe fn link_program(
    gl: &GlFns,
    vert: &'static [u8],
    frag: &'static [u8],
) -> Result<c_uint, GpuError> {
    let vs = unsafe { compile_shader(gl, GL_VERTEX_SHADER, vert) }?;
    let fs = match unsafe { compile_shader(gl, GL_FRAGMENT_SHADER, frag) } {
        Ok(s) => s,
        Err(e) => {
            unsafe { (gl.delete_shader)(vs) };
            return Err(e);
        }
    };
    let prog = unsafe { (gl.create_program)() };
    unsafe {
        (gl.attach_shader)(prog, vs);
        (gl.attach_shader)(prog, fs);
        (gl.link_program)(prog);
        (gl.delete_shader)(vs);
        (gl.delete_shader)(fs);
    }
    let mut linked = 0;
    unsafe { (gl.get_program_iv)(prog, GL_LINK_STATUS, &mut linked) };
    if linked == 0 {
        unsafe { (gl.delete_program)(prog) };
        return Err(GpuError("OpenGL shader link failed".into()));
    }
    Ok(prog)
}

impl Drop for OpenGlWindow {
    fn drop(&mut self) {
        unsafe {
            if !self.egl_display.is_null() {
                if !self.context.is_null() && !self.surface.is_null() {
                    if (self.egl.make_current)(self.egl_display, self.surface, self.surface, self.context) != EGL_FALSE {
                        let texs = [self.texture, self.img_texture, self.fbo_tex, self.atlas.texture];
                        for tex in texs {
                            if tex != 0 {
                                (self.gl.delete_textures)(1, &tex);
                            }
                        }
                        if self.fbo != 0 {
                            (self.gl.delete_framebuffers)(1, &self.fbo);
                        }
                        for prog in [self.quad.program, self.sdf.program, self.glyph.program] {
                            if prog != 0 {
                                (self.gl.delete_program)(prog);
                            }
                        }
                        (self.egl.make_current)(self.egl_display, ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
                    }
                }
                if !self.context.is_null() {
                    (self.egl.destroy_context)(self.egl_display, self.context);
                }
                if !self.surface.is_null() {
                    (self.egl.destroy_surface)(self.egl_display, self.surface);
                }
                if let Some(destroy) = self.wl_egl_destroy {
                    if !self.wl_egl_window.is_null() {
                        destroy(self.wl_egl_window);
                    }
                }
                (self.egl.terminate)(self.egl_display);
            }
            if let Some(close) = self.x_close_display {
                if !self.x_display.is_null() {
                    close(self.x_display);
                }
            }
        }
    }
}
