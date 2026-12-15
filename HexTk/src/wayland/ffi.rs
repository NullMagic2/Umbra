//! Minimal dynamic bindings to system `libwayland-client.so.0`, optional `libwayland-cursor.so.0`,
//! optional `libxkbcommon.so.0`, and static `xdg-shell` / `xdg-decoration` protocol descriptors.
//! Zero extra crate dependencies beyond `libloading`.

#![allow(unsafe_code, dead_code, non_camel_case_types)]

use libloading::Library;
use std::ffi::{c_char, c_int, c_uint, c_void};
use std::ptr;

pub(super) const WL_MARSHAL_FLAG_DESTROY: u32 = 1;
pub(super) const WL_SHM_FORMAT_ARGB8888: u32 = 0;
pub(super) const WL_SHM_FORMAT_XRGB8888: u32 = 1;

pub(super) const WL_SEAT_CAPABILITY_POINTER: u32 = 1;
pub(super) const WL_SEAT_CAPABILITY_KEYBOARD: u32 = 2;

pub(super) const WL_POINTER_BUTTON_STATE_RELEASED: u32 = 0;
pub(super) const WL_POINTER_BUTTON_STATE_PRESSED: u32 = 1;
pub(super) const WL_POINTER_AXIS_VERTICAL_SCROLL: u32 = 0;
pub(super) const WL_POINTER_AXIS_HORIZONTAL_SCROLL: u32 = 1;

pub(super) const WL_KEYBOARD_KEYMAP_FORMAT_XKB_V1: u32 = 1;
pub(super) const WL_KEYBOARD_KEY_STATE_RELEASED: u32 = 0;
pub(super) const WL_KEYBOARD_KEY_STATE_PRESSED: u32 = 1;

pub(super) const WL_OUTPUT_MODE_CURRENT: u32 = 1;

pub(super) const XDG_TOPLEVEL_STATE_MAXIMIZED: u32 = 1;
pub(super) const XDG_TOPLEVEL_STATE_FULLSCREEN: u32 = 2;
pub(super) const XDG_TOPLEVEL_STATE_RESIZING: u32 = 3;
pub(super) const XDG_TOPLEVEL_STATE_ACTIVATED: u32 = 4;

pub(super) const XDG_POSITIONER_ANCHOR_TOP_LEFT: u32 = 5;
pub(super) const XDG_POSITIONER_GRAVITY_BOTTOM_RIGHT: u32 = 8;
pub(super) const XDG_POSITIONER_CONSTRAINT_ADJUSTMENT_SLIDE_X: u32 = 1;
pub(super) const XDG_POSITIONER_CONSTRAINT_ADJUSTMENT_SLIDE_Y: u32 = 2;
pub(super) const XDG_POSITIONER_CONSTRAINT_ADJUSTMENT_FLIP_X: u32 = 4;
pub(super) const XDG_POSITIONER_CONSTRAINT_ADJUSTMENT_FLIP_Y: u32 = 8;

pub(super) const ZXDG_TOPLEVEL_DECORATION_V1_MODE_SERVER_SIDE: u32 = 2;

pub(super) const XKB_KEYMAP_FORMAT_TEXT_V1: u32 = 1;
pub(super) const XKB_STATE_MODS_EFFECTIVE: u32 = 1 << 3;

#[repr(C)]
pub(super) struct WlDisplay {
    _private: [u8; 0],
}

#[repr(C)]
pub(super) struct WlProxy {
    _private: [u8; 0],
}

#[repr(C)]
pub(super) struct WlMessage {
    pub name: *const c_char,
    pub signature: *const c_char,
    pub types: *const *const WlInterface,
}
unsafe impl Sync for WlMessage {}

#[repr(C)]
pub(super) struct WlInterface {
    pub name: *const c_char,
    pub version: c_int,
    pub method_count: c_int,
    pub methods: *const WlMessage,
    pub event_count: c_int,
    pub events: *const WlMessage,
}
unsafe impl Sync for WlInterface {}

#[repr(C)]
pub(super) struct WlArray {
    pub size: usize,
    pub alloc: usize,
    pub data: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) union WlArgument {
    pub i: i32,
    pub u: u32,
    pub f: i32,
    pub s: *const c_char,
    pub o: *mut c_void,
    pub n: u32,
    pub a: *mut WlArray,
    pub h: i32,
}

impl WlArgument {
    pub const fn int(v: i32) -> Self {
        Self { i: v }
    }
    pub const fn uint(v: u32) -> Self {
        Self { u: v }
    }
    pub const fn str_ptr(v: *const c_char) -> Self {
        Self { s: v }
    }
    pub const fn obj(v: *mut c_void) -> Self {
        Self { o: v }
    }
    pub const fn new_id() -> Self {
        Self { o: ptr::null_mut() }
    }
    pub const fn fd(v: i32) -> Self {
        Self { h: v }
    }
}

pub(super) type WlDispatcherFunc = unsafe extern "C" fn(
    implementation: *const c_void,
    target: *mut c_void,
    opcode: u32,
    message: *const WlMessage,
    args: *mut WlArgument,
) -> c_int;

#[repr(C)]
pub(super) struct WlCursorImage {
    pub width: u32,
    pub height: u32,
    pub hotspot_x: u32,
    pub hotspot_y: u32,
    pub delay: u32,
}

#[repr(C)]
pub(super) struct WlCursor {
    pub image_count: c_uint,
    pub images: *mut *mut WlCursorImage,
    pub name: *mut c_char,
}

#[repr(C)]
pub(super) struct WlCursorTheme {
    _private: [u8; 0],
}

#[repr(C)]
pub(super) struct PollFd {
    pub fd: c_int,
    pub events: i16,
    pub revents: i16,
}

pub(super) const POLLIN: i16 = 0x0001;
pub(super) const MFD_CLOEXEC: c_uint = 0x0001;
pub(super) const PROT_READ: c_int = 0x1;
pub(super) const PROT_WRITE: c_int = 0x2;
pub(super) const MAP_SHARED: c_int = 0x01;
pub(super) const MAP_PRIVATE: c_int = 0x02;
pub(super) const MAP_FAILED: *mut c_void = !0usize as *mut c_void;
pub(super) const O_CLOEXEC: c_int = 0o2000000;
pub(super) const O_NONBLOCK: c_int = 0o4000;
pub(super) const F_GETFL: c_int = 3;
pub(super) const F_SETFL: c_int = 4;

unsafe extern "C" {
    pub(super) fn poll(fds: *mut PollFd, nfds: usize, timeout: c_int) -> c_int;
    pub(super) fn memfd_create(name: *const c_char, flags: c_uint) -> c_int;
    pub(super) fn ftruncate(fd: c_int, length: i64) -> c_int;
    pub(super) fn mmap(
        addr: *mut c_void,
        length: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        offset: i64,
    ) -> *mut c_void;
    pub(super) fn munmap(addr: *mut c_void, length: usize) -> c_int;
    pub(super) fn close(fd: c_int) -> c_int;
    pub(super) fn pipe2(fds: *mut c_int, flags: c_int) -> c_int;
    pub(super) fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
    pub(super) fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
    pub(super) fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
}

pub(super) fn wl_fixed_to_f64(fixed: i32) -> f64 {
    f64::from(fixed) / 256.0
}

// ---------------------------------------------------------------------------
// Static Wayland extension interfaces: xdg-shell (stable) + xdg-decoration-v1
// ---------------------------------------------------------------------------

struct SyncIfacePtr(*const WlInterface);
unsafe impl Sync for SyncIfacePtr {}

#[repr(transparent)]
struct TypeList<const N: usize>([*const WlInterface; N]);
unsafe impl<const N: usize> Sync for TypeList<N> {}

static NULL_TYPES: TypeList<8> = TypeList([ptr::null(); 8]);

static XDG_WM_BASE_CREATE_POS_TYPES: TypeList<1> = TypeList([&XDG_POSITIONER_INTERFACE]);
static XDG_WM_BASE_GET_SURF_TYPES: TypeList<2> = TypeList([&XDG_SURFACE_INTERFACE, ptr::null()]);

static XDG_WM_BASE_REQUESTS: [WlMessage; 4] = [
    WlMessage {
        name: c"destroy".as_ptr(),
        signature: c"".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"create_positioner".as_ptr(),
        signature: c"n".as_ptr(),
        types: XDG_WM_BASE_CREATE_POS_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"get_xdg_surface".as_ptr(),
        signature: c"no".as_ptr(),
        types: XDG_WM_BASE_GET_SURF_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"pong".as_ptr(),
        signature: c"u".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
];

static XDG_WM_BASE_EVENTS: [WlMessage; 1] = [WlMessage {
    name: c"ping".as_ptr(),
    signature: c"u".as_ptr(),
    types: NULL_TYPES.0.as_ptr(),
}];

pub(super) static XDG_WM_BASE_INTERFACE: WlInterface = WlInterface {
    name: c"xdg_wm_base".as_ptr(),
    version: 5,
    method_count: 4,
    methods: XDG_WM_BASE_REQUESTS.as_ptr(),
    event_count: 1,
    events: XDG_WM_BASE_EVENTS.as_ptr(),
};

static XDG_POSITIONER_REQUESTS: [WlMessage; 10] = [
    WlMessage {
        name: c"destroy".as_ptr(),
        signature: c"".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"set_size".as_ptr(),
        signature: c"ii".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"set_anchor_rect".as_ptr(),
        signature: c"iiii".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"set_anchor".as_ptr(),
        signature: c"u".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"set_gravity".as_ptr(),
        signature: c"u".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"set_constraint_adjustment".as_ptr(),
        signature: c"u".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"set_offset".as_ptr(),
        signature: c"ii".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"set_reactive".as_ptr(),
        signature: c"3".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"set_parent_size".as_ptr(),
        signature: c"3ii".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"set_parent_configure".as_ptr(),
        signature: c"3u".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
];

pub(super) static XDG_POSITIONER_INTERFACE: WlInterface = WlInterface {
    name: c"xdg_positioner".as_ptr(),
    version: 5,
    method_count: 10,
    methods: XDG_POSITIONER_REQUESTS.as_ptr(),
    event_count: 0,
    events: ptr::null(),
};

static XDG_SURFACE_GET_TOPLEVEL_TYPES: TypeList<1> = TypeList([&XDG_TOPLEVEL_INTERFACE]);
static XDG_SURFACE_GET_POPUP_TYPES: TypeList<3> = TypeList([
    &XDG_POPUP_INTERFACE,
    &XDG_SURFACE_INTERFACE,
    &XDG_POSITIONER_INTERFACE,
]);

static XDG_SURFACE_REQUESTS: [WlMessage; 5] = [
    WlMessage {
        name: c"destroy".as_ptr(),
        signature: c"".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"get_toplevel".as_ptr(),
        signature: c"n".as_ptr(),
        types: XDG_SURFACE_GET_TOPLEVEL_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"get_popup".as_ptr(),
        signature: c"n?oo".as_ptr(),
        types: XDG_SURFACE_GET_POPUP_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"set_window_geometry".as_ptr(),
        signature: c"iiii".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"ack_configure".as_ptr(),
        signature: c"u".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
];

static XDG_SURFACE_EVENTS: [WlMessage; 1] = [WlMessage {
    name: c"configure".as_ptr(),
    signature: c"u".as_ptr(),
    types: NULL_TYPES.0.as_ptr(),
}];

pub(super) static XDG_SURFACE_INTERFACE: WlInterface = WlInterface {
    name: c"xdg_surface".as_ptr(),
    version: 5,
    method_count: 5,
    methods: XDG_SURFACE_REQUESTS.as_ptr(),
    event_count: 1,
    events: XDG_SURFACE_EVENTS.as_ptr(),
};

static XDG_TOPLEVEL_SET_PARENT_TYPES: TypeList<1> = TypeList([&XDG_TOPLEVEL_INTERFACE]);

static XDG_TOPLEVEL_REQUESTS: [WlMessage; 14] = [
    WlMessage {
        name: c"destroy".as_ptr(),
        signature: c"".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"set_parent".as_ptr(),
        signature: c"?o".as_ptr(),
        types: XDG_TOPLEVEL_SET_PARENT_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"set_title".as_ptr(),
        signature: c"s".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"set_app_id".as_ptr(),
        signature: c"s".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"show_window_menu".as_ptr(),
        signature: c"ouii".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"move".as_ptr(),
        signature: c"ou".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"resize".as_ptr(),
        signature: c"ouu".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"set_max_size".as_ptr(),
        signature: c"ii".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"set_min_size".as_ptr(),
        signature: c"ii".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"set_maximized".as_ptr(),
        signature: c"".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"unset_maximized".as_ptr(),
        signature: c"".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"set_fullscreen".as_ptr(),
        signature: c"?o".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"unset_fullscreen".as_ptr(),
        signature: c"".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"set_minimized".as_ptr(),
        signature: c"".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
];

static XDG_TOPLEVEL_EVENTS: [WlMessage; 4] = [
    WlMessage {
        name: c"configure".as_ptr(),
        signature: c"iia".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"close".as_ptr(),
        signature: c"".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"configure_bounds".as_ptr(),
        signature: c"4ii".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"wm_capabilities".as_ptr(),
        signature: c"5a".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
];

pub(super) static XDG_TOPLEVEL_INTERFACE: WlInterface = WlInterface {
    name: c"xdg_toplevel".as_ptr(),
    version: 5,
    method_count: 14,
    methods: XDG_TOPLEVEL_REQUESTS.as_ptr(),
    event_count: 4,
    events: XDG_TOPLEVEL_EVENTS.as_ptr(),
};

static XDG_POPUP_REPOSITION_TYPES: TypeList<2> = TypeList([&XDG_POSITIONER_INTERFACE, ptr::null()]);

static XDG_POPUP_REQUESTS: [WlMessage; 3] = [
    WlMessage {
        name: c"destroy".as_ptr(),
        signature: c"".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"grab".as_ptr(),
        signature: c"ou".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"reposition".as_ptr(),
        signature: c"3ou".as_ptr(),
        types: XDG_POPUP_REPOSITION_TYPES.0.as_ptr(),
    },
];

static XDG_POPUP_EVENTS: [WlMessage; 3] = [
    WlMessage {
        name: c"configure".as_ptr(),
        signature: c"iiii".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"popup_done".as_ptr(),
        signature: c"".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"repositioned".as_ptr(),
        signature: c"3u".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
];

pub(super) static XDG_POPUP_INTERFACE: WlInterface = WlInterface {
    name: c"xdg_popup".as_ptr(),
    version: 5,
    method_count: 3,
    methods: XDG_POPUP_REQUESTS.as_ptr(),
    event_count: 3,
    events: XDG_POPUP_EVENTS.as_ptr(),
};

static ZXDG_DECORATION_GET_TYPES: TypeList<2> = TypeList([
    &ZXDG_TOPLEVEL_DECORATION_V1_INTERFACE,
    &XDG_TOPLEVEL_INTERFACE,
]);

static ZXDG_DECORATION_MGR_REQUESTS: [WlMessage; 2] = [
    WlMessage {
        name: c"destroy".as_ptr(),
        signature: c"".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"get_toplevel_decoration".as_ptr(),
        signature: c"no".as_ptr(),
        types: ZXDG_DECORATION_GET_TYPES.0.as_ptr(),
    },
];

pub(super) static ZXDG_DECORATION_MANAGER_V1_INTERFACE: WlInterface = WlInterface {
    name: c"zxdg_decoration_manager_v1".as_ptr(),
    version: 1,
    method_count: 2,
    methods: ZXDG_DECORATION_MGR_REQUESTS.as_ptr(),
    event_count: 0,
    events: ptr::null(),
};

static ZXDG_DECORATION_REQUESTS: [WlMessage; 3] = [
    WlMessage {
        name: c"destroy".as_ptr(),
        signature: c"".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"set_mode".as_ptr(),
        signature: c"u".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
    WlMessage {
        name: c"unset_mode".as_ptr(),
        signature: c"".as_ptr(),
        types: NULL_TYPES.0.as_ptr(),
    },
];

static ZXDG_DECORATION_EVENTS: [WlMessage; 1] = [WlMessage {
    name: c"configure".as_ptr(),
    signature: c"u".as_ptr(),
    types: NULL_TYPES.0.as_ptr(),
}];

pub(super) static ZXDG_TOPLEVEL_DECORATION_V1_INTERFACE: WlInterface = WlInterface {
    name: c"zxdg_toplevel_decoration_v1".as_ptr(),
    version: 1,
    method_count: 3,
    methods: ZXDG_DECORATION_REQUESTS.as_ptr(),
    event_count: 1,
    events: ZXDG_DECORATION_EVENTS.as_ptr(),
};

// ---------------------------------------------------------------------------
// Dynamic library handles: libwayland-client, libwayland-cursor, libxkbcommon
// ---------------------------------------------------------------------------

pub(super) struct WaylandClientLib {
    _lib: Library,
    pub display_connect: unsafe extern "C" fn(*const c_char) -> *mut WlDisplay,
    pub display_disconnect: unsafe extern "C" fn(*mut WlDisplay),
    pub display_get_fd: unsafe extern "C" fn(*mut WlDisplay) -> c_int,
    pub display_flush: unsafe extern "C" fn(*mut WlDisplay) -> c_int,
    pub display_dispatch: unsafe extern "C" fn(*mut WlDisplay) -> c_int,
    pub display_dispatch_pending: unsafe extern "C" fn(*mut WlDisplay) -> c_int,
    pub display_roundtrip: unsafe extern "C" fn(*mut WlDisplay) -> c_int,
    pub display_prepare_read: unsafe extern "C" fn(*mut WlDisplay) -> c_int,
    pub display_read_events: unsafe extern "C" fn(*mut WlDisplay) -> c_int,
    pub display_cancel_read: unsafe extern "C" fn(*mut WlDisplay),
    pub display_get_error: unsafe extern "C" fn(*mut WlDisplay) -> c_int,
    pub proxy_marshal_array_flags: unsafe extern "C" fn(
        *mut WlProxy,
        u32,
        *const WlInterface,
        u32,
        u32,
        *mut WlArgument,
    ) -> *mut WlProxy,
    pub proxy_add_dispatcher: unsafe extern "C" fn(
        *mut WlProxy,
        WlDispatcherFunc,
        *const c_void,
        *mut c_void,
    ) -> c_int,
    pub proxy_destroy: unsafe extern "C" fn(*mut WlProxy),
    pub proxy_get_version: unsafe extern "C" fn(*mut WlProxy) -> u32,
    pub wl_registry_interface: *const WlInterface,
    pub wl_compositor_interface: *const WlInterface,
    pub wl_shm_interface: *const WlInterface,
    pub wl_shm_pool_interface: *const WlInterface,
    pub wl_buffer_interface: *const WlInterface,
    pub wl_surface_interface: *const WlInterface,
    pub wl_seat_interface: *const WlInterface,
    pub wl_pointer_interface: *const WlInterface,
    pub wl_keyboard_interface: *const WlInterface,
    pub wl_output_interface: *const WlInterface,
    pub wl_data_device_manager_interface: *const WlInterface,
    pub wl_data_device_interface: *const WlInterface,
    pub wl_data_source_interface: *const WlInterface,
    pub wl_data_offer_interface: *const WlInterface,
}

unsafe impl Send for WaylandClientLib {}
unsafe impl Sync for WaylandClientLib {}

impl WaylandClientLib {
    pub fn load() -> Result<Self, String> {
        let lib = unsafe { Library::new("libwayland-client.so.0") }
            .or_else(|_| unsafe { Library::new("libwayland-client.so") })
            .map_err(|e| format!("libwayland-client.so.0 unavailable: {e}"))?;
        unsafe {
            let sym = |name: &[u8]| -> Result<*const c_void, String> {
                lib.get::<*const c_void>(name)
                    .map(|s| *s)
                    .map_err(|e| format!("missing symbol {}: {e}", String::from_utf8_lossy(name)))
            };
            let iface = |name: &[u8]| -> Result<*const WlInterface, String> {
                lib.get::<*const WlInterface>(name)
                    .map(|s| s.into_raw().into_raw().cast::<WlInterface>() as *const WlInterface)
                    .map_err(|e| {
                        format!("missing interface {}: {e}", String::from_utf8_lossy(name))
                    })
            };
            let display_connect = *lib
                .get(b"wl_display_connect\0")
                .map_err(|e| e.to_string())?;
            let display_disconnect = *lib
                .get(b"wl_display_disconnect\0")
                .map_err(|e| e.to_string())?;
            let display_get_fd = *lib
                .get(b"wl_display_get_fd\0")
                .map_err(|e| e.to_string())?;
            let display_flush = *lib
                .get(b"wl_display_flush\0")
                .map_err(|e| e.to_string())?;
            let display_dispatch = *lib
                .get(b"wl_display_dispatch\0")
                .map_err(|e| e.to_string())?;
            let display_dispatch_pending = *lib
                .get(b"wl_display_dispatch_pending\0")
                .map_err(|e| e.to_string())?;
            let display_roundtrip = *lib
                .get(b"wl_display_roundtrip\0")
                .map_err(|e| e.to_string())?;
            let display_prepare_read = *lib
                .get(b"wl_display_prepare_read\0")
                .map_err(|e| e.to_string())?;
            let display_read_events = *lib
                .get(b"wl_display_read_events\0")
                .map_err(|e| e.to_string())?;
            let display_cancel_read = *lib
                .get(b"wl_display_cancel_read\0")
                .map_err(|e| e.to_string())?;
            let display_get_error = *lib
                .get(b"wl_display_get_error\0")
                .map_err(|e| e.to_string())?;
            let proxy_marshal_array_flags = *lib
                .get(b"wl_proxy_marshal_array_flags\0")
                .map_err(|e| e.to_string())?;
            let proxy_add_dispatcher = *lib
                .get(b"wl_proxy_add_dispatcher\0")
                .map_err(|e| e.to_string())?;
            let proxy_destroy = *lib
                .get(b"wl_proxy_destroy\0")
                .map_err(|e| e.to_string())?;
            let proxy_get_version = *lib
                .get(b"wl_proxy_get_version\0")
                .map_err(|e| e.to_string())?;
            let _ = sym;
            let wl_registry_interface = iface(b"wl_registry_interface\0")?;
            let wl_compositor_interface = iface(b"wl_compositor_interface\0")?;
            let wl_shm_interface = iface(b"wl_shm_interface\0")?;
            let wl_shm_pool_interface = iface(b"wl_shm_pool_interface\0")?;
            let wl_buffer_interface = iface(b"wl_buffer_interface\0")?;
            let wl_surface_interface = iface(b"wl_surface_interface\0")?;
            let wl_seat_interface = iface(b"wl_seat_interface\0")?;
            let wl_pointer_interface = iface(b"wl_pointer_interface\0")?;
            let wl_keyboard_interface = iface(b"wl_keyboard_interface\0")?;
            let wl_output_interface = iface(b"wl_output_interface\0")?;
            let wl_data_device_manager_interface = iface(b"wl_data_device_manager_interface\0")?;
            let wl_data_device_interface = iface(b"wl_data_device_interface\0")?;
            let wl_data_source_interface = iface(b"wl_data_source_interface\0")?;
            let wl_data_offer_interface = iface(b"wl_data_offer_interface\0")?;

            Ok(Self {
                _lib: lib,
                display_connect,
                display_disconnect,
                display_get_fd,
                display_flush,
                display_dispatch,
                display_dispatch_pending,
                display_roundtrip,
                display_prepare_read,
                display_read_events,
                display_cancel_read,
                display_get_error,
                proxy_marshal_array_flags,
                proxy_add_dispatcher,
                proxy_destroy,
                proxy_get_version,
                wl_registry_interface,
                wl_compositor_interface,
                wl_shm_interface,
                wl_shm_pool_interface,
                wl_buffer_interface,
                wl_surface_interface,
                wl_seat_interface,
                wl_pointer_interface,
                wl_keyboard_interface,
                wl_output_interface,
                wl_data_device_manager_interface,
                wl_data_device_interface,
                wl_data_source_interface,
                wl_data_offer_interface,
            })
        }
    }

    pub unsafe fn call(&self, proxy: *mut WlProxy, opcode: u32, args: &mut [WlArgument]) {
        unsafe {
            let ver = (self.proxy_get_version)(proxy);
            (self.proxy_marshal_array_flags)(
                proxy,
                opcode,
                ptr::null(),
                ver,
                0,
                if args.is_empty() {
                    ptr::null_mut()
                } else {
                    args.as_mut_ptr()
                },
            );
        }
    }

    pub unsafe fn call_destroy(&self, proxy: *mut WlProxy, opcode: u32) {
        if proxy.is_null() {
            return;
        }
        unsafe {
            let ver = (self.proxy_get_version)(proxy);
            (self.proxy_marshal_array_flags)(
                proxy,
                opcode,
                ptr::null(),
                ver,
                WL_MARSHAL_FLAG_DESTROY,
                ptr::null_mut(),
            );
        }
    }

    pub unsafe fn create(
        &self,
        proxy: *mut WlProxy,
        opcode: u32,
        iface: *const WlInterface,
        args: &mut [WlArgument],
    ) -> *mut WlProxy {
        unsafe {
            let ver = (self.proxy_get_version)(proxy);
            (self.proxy_marshal_array_flags)(proxy, opcode, iface, ver, 0, args.as_mut_ptr())
        }
    }

    pub unsafe fn bind(
        &self,
        registry: *mut WlProxy,
        name: u32,
        iface: *const WlInterface,
        version: u32,
    ) -> *mut WlProxy {
        unsafe {
            let mut args = [
                WlArgument::uint(name),
                WlArgument::str_ptr((*iface).name),
                WlArgument::uint(version),
                WlArgument::new_id(),
            ];
            (self.proxy_marshal_array_flags)(registry, 0, iface, version, 0, args.as_mut_ptr())
        }
    }
}

pub(super) struct WaylandCursorLib {
    _lib: Library,
    pub theme_load: unsafe extern "C" fn(*const c_char, c_int, *mut WlProxy) -> *mut WlCursorTheme,
    pub theme_destroy: unsafe extern "C" fn(*mut WlCursorTheme),
    pub theme_get_cursor:
        unsafe extern "C" fn(*mut WlCursorTheme, *const c_char) -> *mut WlCursor,
    pub image_get_buffer: unsafe extern "C" fn(*mut WlCursorImage) -> *mut WlProxy,
}

unsafe impl Send for WaylandCursorLib {}

impl WaylandCursorLib {
    pub fn load() -> Option<Self> {
        let lib = unsafe { Library::new("libwayland-cursor.so.0") }
            .or_else(|_| unsafe { Library::new("libwayland-cursor.so") })
            .ok()?;
        unsafe {
            let theme_load = *lib.get(b"wl_cursor_theme_load\0").ok()?;
            let theme_destroy = *lib.get(b"wl_cursor_theme_destroy\0").ok()?;
            let theme_get_cursor = *lib.get(b"wl_cursor_theme_get_cursor\0").ok()?;
            let image_get_buffer = *lib.get(b"wl_cursor_image_get_buffer\0").ok()?;
            Some(Self {
                _lib: lib,
                theme_load,
                theme_destroy,
                theme_get_cursor,
                image_get_buffer,
            })
        }
    }
}

pub(super) struct XkbLib {
    _lib: Library,
    pub context_new: unsafe extern "C" fn(u32) -> *mut c_void,
    pub context_unref: unsafe extern "C" fn(*mut c_void),
    pub keymap_new_from_string:
        unsafe extern "C" fn(*mut c_void, *const c_char, u32, u32) -> *mut c_void,
    pub keymap_unref: unsafe extern "C" fn(*mut c_void),
    pub keymap_min_keycode: unsafe extern "C" fn(*mut c_void) -> u32,
    pub keymap_max_keycode: unsafe extern "C" fn(*mut c_void) -> u32,
    pub keymap_key_get_syms_by_level:
        unsafe extern "C" fn(*mut c_void, u32, u32, u32, *mut *const u32) -> c_int,
    pub keymap_mod_get_index: unsafe extern "C" fn(*mut c_void, *const c_char) -> u32,
    pub state_new: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    pub state_unref: unsafe extern "C" fn(*mut c_void),
    pub state_update_mask: unsafe extern "C" fn(*mut c_void, u32, u32, u32, u32, u32, u32) -> u32,
    pub state_mod_index_is_active: unsafe extern "C" fn(*mut c_void, u32, u32) -> c_int,
}

unsafe impl Send for XkbLib {}

impl XkbLib {
    pub fn load() -> Option<Self> {
        let lib = unsafe { Library::new("libxkbcommon.so.0") }
            .or_else(|_| unsafe { Library::new("libxkbcommon.so") })
            .ok()?;
        unsafe {
            let context_new = *lib.get(b"xkb_context_new\0").ok()?;
            let context_unref = *lib.get(b"xkb_context_unref\0").ok()?;
            let keymap_new_from_string = *lib.get(b"xkb_keymap_new_from_string\0").ok()?;
            let keymap_unref = *lib.get(b"xkb_keymap_unref\0").ok()?;
            let keymap_min_keycode = *lib.get(b"xkb_keymap_min_keycode\0").ok()?;
            let keymap_max_keycode = *lib.get(b"xkb_keymap_max_keycode\0").ok()?;
            let keymap_key_get_syms_by_level =
                *lib.get(b"xkb_keymap_key_get_syms_by_level\0").ok()?;
            let keymap_mod_get_index = *lib.get(b"xkb_keymap_mod_get_index\0").ok()?;
            let state_new = *lib.get(b"xkb_state_new\0").ok()?;
            let state_unref = *lib.get(b"xkb_state_unref\0").ok()?;
            let state_update_mask = *lib.get(b"xkb_state_update_mask\0").ok()?;
            let state_mod_index_is_active = *lib.get(b"xkb_state_mod_index_is_active\0").ok()?;
            Some(Self {
                _lib: lib,
                context_new,
                context_unref,
                keymap_new_from_string,
                keymap_unref,
                keymap_min_keycode,
                keymap_max_keycode,
                keymap_key_get_syms_by_level,
                keymap_mod_get_index,
                state_new,
                state_unref,
                state_update_mask,
                state_mod_index_is_active,
            })
        }
    }
}
