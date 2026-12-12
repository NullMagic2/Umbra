//! Module: hex_toolkit.x11
//! Purpose: Supply a safe Rust X11 core socket/window/input foundation.
//! Created: 2026-10-05
//! Architecture: Core messages over UnixStream with explicit display/auth; uploads, window
//! metadata, ICCCM focus, DRI3/Present, XI2, XKB, XFixes and synthetic input use Rust wire
//! messages. Operations return the decoded value or the first transport/server error.
//! No Xlib/XCB or IME; blocking I/O belongs on a worker.
//! Provenance: synthetic input follows GTK3.24.52 gdktestutils-x11.c (Tim Janik/Imendio AB,
//! LGPL-2.0-or-later); layouts follow X.Org core, ICCCM, EWMH, DRI3 and Present specs.
//! Reference: https://xorg.freedesktop.org/archive/X11R7.7/doc/xproto/x11protocol.html

#![deny(unsafe_code)]

pub mod composite;
mod cursor;
pub mod drag_grab;
pub mod error_trap;
pub mod input;
#[cfg(target_os = "linux")]
pub(crate) mod linux_uapi;
pub use cursor::{
    MAX_X11_CURSOR_EDGE, MAX_X11_CURSOR_GLYPH, X11_CURSOR_REPLACEMENT_VERSION,
    X11CursorAnimationFrame, X11CursorCapabilities, X11CursorDither, X11CursorImage,
    X11CursorLease, X11CursorPolicy,
};
pub mod outputs;
#[path = "x11_pixel.rs"]
mod pixel;
pub mod report;
pub mod scale_policy;
pub mod wm;
pub mod xsettings;
use crate::geometry::{PixelDimensions, PixelRect};
use crate::icc::{IccError, IccProfile};
use crate::identity::OwnerId;
use crate::surface::CpuSurface;
#[cfg(target_os = "linux")]
use crate::vulkan::dma_buf::{
    VULKAN_DMA_BUF_ABGR8888, VULKAN_DMA_BUF_ARGB8888, VULKAN_DMA_BUF_LINEAR_MODIFIER,
    VulkanDmaBufFormat, VulkanDmaBufFrame, VulkanDmaBufLayout,
};
use crate::x11_keyboard::{
    X11CoreKeymap, X11CoreModifierMap, X11KeyboardError, X11KeyboardMappingRequest,
    X11KeyboardRange, X11ModifierMappingRequest,
};
use pixel::ImagePlan;
pub use pixel::{
    MAX_X11_IMAGE_READBACK_BYTES, MAX_X11_IMAGE_REQUEST_BYTES, X11ImageFormat, X11ImagePosition,
    X11ImageReadback, X11ImageReadbackError, X11ImageTarget, X11ImageUploadProgress,
};
use report::X11HintRequest;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Ordinary variable reply/generic-event cap, excluding its header. Explicit Image/ICC and GLX
/// framebuffer-configuration queries may admit only their exact reply to the larger cap.
pub const MAX_X11_SERVER_PAYLOAD_BYTES: usize = 65_536;
pub const MAX_X11_EXPLICIT_REPLY_BYTES: usize = 16 * 1024 * 1024;
/// Maximum property payload bytes, excluding the fixed request and wire padding.
pub const MAX_X11_PROPERTY_BYTES: usize = 16_384;
pub const X11_NORMAL_SIZE_HINT_WORDS: usize = 18;
/// Maximum socket timeout accepted by this backend.
pub const MAX_X11_IO_TIMEOUT: Duration = Duration::from_secs(60);
/// Largest explicit authority file read; real files hold a few short records, and the bound
/// keeps a hostile or device path from growing memory without limit.
pub const MAX_X11_AUTHORITY_BYTES: usize = 1024 * 1024;
/// Prior core errors one completed focus query or barrier keeps; later ones are only counted.
pub const MAX_X11_BARRIER_ERRORS: usize = 256;
/// WM_PROTOCOLS writes retained until a completed core query qualifies them.
pub const MAX_X11_PROTOCOL_EPOCHS: usize = 256;
/// WM_PROTOCOLS atoms the protocol editor reads or writes; longer lists are refused unwritten.
pub const MAX_X11_WM_PROTOCOL_ATOMS: usize = 64;
#[cfg(target_os = "linux")]
const DRI3_PIXMAP_FROM_BUFFERS_OPCODE: u8 = 7;
#[cfg(target_os = "linux")]
const DRI3_PIXMAP_FROM_BUFFERS_BYTES: usize = 64;
#[cfg(target_os = "linux")]
const DRI3_PIXEL_BYTES: u64 = 4;
#[cfg(target_os = "linux")]
const DRI3_PIXEL_BITS: u8 = (DRI3_PIXEL_BYTES * u8::BITS as u64) as u8;
#[cfg(target_os = "linux")]
const DRI3_COLOR_DEPTH: u8 = 24;
#[cfg(target_os = "linux")]
const DRI3_LOW_COLOR_MASK: u32 = 0x0000ff;
#[cfg(target_os = "linux")]
const DRI3_GREEN_COLOR_MASK: u32 = 0x00ff00;
#[cfg(target_os = "linux")]
const DRI3_HIGH_COLOR_MASK: u32 = 0xff0000;
#[cfg(target_os = "linux")]
const DRI3_TRUE_COLOR_CLASS: u8 = X11_VISUAL_TRUE_COLOR;
#[cfg(target_os = "linux")]
const DRI3_UNUSED_PLANES: usize = 3;
#[cfg(target_os = "linux")]
const OPCODE_FREE_PIXMAP: u8 = 54;
#[cfg(target_os = "linux")]
const PRESENT_PIXMAP_OPCODE: u8 = 1;
#[cfg(target_os = "linux")]
const PRESENT_PIXMAP_BYTES: usize = 72;
#[cfg(target_os = "linux")]
const PRESENT_PIXMAP_ZERO_FIELDS: usize = 8;

const PROTOCOL_MAJOR: u16 = 11;
const PROTOCOL_MINOR: u16 = 0;
const LITTLE_ENDIAN_MARKER: u8 = b'l';
const WORD_BYTES: usize = 4;
const SERVER_PREFIX_BYTES: usize = 8;
const SERVER_PACKET_BYTES: usize = 32;
const SERVER_SEQUENCE_OFFSET: usize = 2;
const WIRE_SEQUENCE_MODULUS: u64 = 1u64 << u16::BITS;
const READ_SCRATCH_BYTES: usize = 8192;
const MAX_IMMEDIATE_READS: usize = 2;
const SERVER_SETUP_FIXED_BYTES: usize = 32;
const SCREEN_BYTES: usize = 40;
const DEPTH_BYTES: usize = 8;
const VISUAL_BYTES: usize = 24;
const FORMAT_BYTES: usize = 8;
const AUTH_FAMILY_LOCAL: u16 = 256;
const AUTH_FAMILY_WILD: u16 = u16::MAX;
const COOKIE_BYTES: usize = 16;
const CLIENT_MESSAGE_BYTES: usize = 20;
const COOKIE_PROTOCOL: &[u8] = b"MIT-MAGIC-COOKIE-1";
const RESOURCE_ALLOWED_BITS: u32 = 0x1fff_ffff;
const MIN_RESOURCE_MASK_BITS: u32 = 18;
const OPCODE_CREATE_WINDOW: u8 = 1;
const OPCODE_DESTROY_WINDOW: u8 = 4;
const OPCODE_MAP_WINDOW: u8 = 8;
const OPCODE_CONFIGURE_WINDOW: u8 = 12;
const OPCODE_SET_INPUT_FOCUS: u8 = 42;
const OPCODE_GET_INPUT_FOCUS: u8 = 43;
const OPCODE_QUERY_EXTENSION: u8 = 98;
const QUERY_EXTENSION_FIXED_BYTES: usize = 8;
const GPU_QUERY_VERSION_BYTES: usize = 12;
const GPU_QUERY_VERSION_MINOR_OPCODE: u8 = 0;
const EXTENSION_MAJOR_OPCODE_MINIMUM: u8 = 128;
const EXTENSION_PRESENT_OFFSET: usize = 8;
const EXTENSION_MAJOR_OPCODE_OFFSET: usize = 9;
const EXTENSION_FIRST_EVENT_OFFSET: usize = 10;
const EXTENSION_FIRST_ERROR_OFFSET: usize = 11;
const GPU_VERSION_MAJOR_OFFSET: usize = 8;
const GENERIC_EVENT_TYPE_OFFSET: usize = 8;
const GPU_PROTOCOL_MAJOR_VERSION: u32 = 1;
const GPU_PROTOCOL_MAXIMUM_MINOR_VERSION: u32 = 4;
const NAME_DRI3_EXTENSION: &[u8] = b"DRI3";
const NAME_PRESENT_EXTENSION: &[u8] = b"Present";
const DRI3_GET_MODIFIERS_OPCODE: u8 = 6;
const DRI3_GET_MODIFIERS_BYTES: usize = 12;
const DRI3_MODIFIERS_MINIMUM_MINOR: u32 = 2;
const DRI3_WINDOW_MODIFIER_COUNT_OFFSET: usize = 8;
const DRI3_MODIFIER_BYTES: usize = std::mem::size_of::<u64>();
const PRESENT_SELECT_INPUT_OPCODE: u8 = 3;
const PRESENT_NOTIFY_MSC_OPCODE: u8 = 2;
const PRESENT_QUERY_CAPABILITIES_OPCODE: u8 = 4;
const PRESENT_QUERY_CAPABILITIES_BYTES: usize = 8;
const PRESENT_CAPABILITIES_OFFSET: usize = 8;
const PRESENT_SELECT_INPUT_BYTES: usize = 16;
const PRESENT_NOTIFY_MSC_BYTES: usize = 40;
const PRESENT_CONFIGURE_EVENT: u16 = 0;
const PRESENT_COMPLETE_EVENT: u16 = 1;
const PRESENT_IDLE_EVENT: u16 = 2;
const PRESENT_LONG_EVENT_BYTES: usize = 40;
const PRESENT_EVENT_ID_OFFSET: usize = 12;
const PRESENT_EVENT_WINDOW_OFFSET: usize = 16;
const PRESENT_COMPLETE_KIND_OFFSET: usize = 10;
const PRESENT_COMPLETE_MODE_OFFSET: usize = 11;
const PRESENT_COMPLETE_KIND_PIXMAP: u8 = 0;
const PRESENT_COMPLETE_KIND_NOTIFY_MSC: u8 = 1;
const PRESENT_COMPLETE_MODE_COPY: u8 = 0;
const PRESENT_COMPLETE_MODE_FLIP: u8 = 1;
const PRESENT_COMPLETE_MODE_SKIP: u8 = 2;
const PRESENT_COMPLETE_MODE_SUBOPTIMAL_COPY: u8 = 3;
const SET_INPUT_FOCUS_BYTES: usize = 12;
const FOCUS_NONE: u32 = 0;
const FOCUS_POINTER_ROOT: u32 = 1;
const FOCUS_REVERT_NONE: u8 = 0;
const FOCUS_REVERT_POINTER_ROOT: u8 = 1;
const FOCUS_REVERT_PARENT: u8 = 2;
const FOCUS_CURRENT_TIME: u32 = 0;
const FOCUS_REVERT_OFFSET: usize = 1;
const FOCUS_WINDOW_OFFSET: usize = 8;
const REPLY_LENGTH_OFFSET: usize = 4;
const REPLY_TYPE: u8 = 1;
const OPCODE_INTERN_ATOM: u8 = 16;
const OPCODE_GET_ATOM_NAME: u8 = 17;
const ATOM_NAME_REPLY_LENGTH_OFFSET: usize = 8;
const OPCODE_CHANGE_PROPERTY: u8 = 18;
const OPCODE_DELETE_PROPERTY: u8 = 19;
const OPCODE_GET_PROPERTY: u8 = 20;
const OPCODE_SET_SELECTION_OWNER: u8 = 22;
const OPCODE_GET_SELECTION_OWNER: u8 = 23;
const OPCODE_CONVERT_SELECTION: u8 = 24;
const OPCODE_SEND_EVENT: u8 = 25;
const OPCODE_UNGRAB_POINTER: u8 = 27;
const OPCODE_UNGRAB_KEYBOARD: u8 = 32;
const ROOT_WM_EVENT_MASK: u32 = (1 << 19) | (1 << 20);
const EWMH_APPLICATION_SOURCE: u32 = 1;
const EWMH_STATE_REMOVE: u32 = 0;
const EWMH_STATE_ADD: u32 = 1;
const ICCCM_ICONIC_STATE: u32 = 3;
const EWMH_MOVE_POINTER: u32 = 8;
const EWMH_RESIZE_KEYBOARD: u32 = 9;
const EWMH_MOVE_KEYBOARD: u32 = 10;
const EWMH_MOVE_CANCEL: u32 = 11;
const MOTIF_MINIMUM_WORDS: usize = 5;
const MOTIF_FLAGS_INDEX: usize = 0;
const MOTIF_FUNCTIONS_INDEX: usize = 1;
const MOTIF_DECORATIONS_INDEX: usize = 2;
const MOTIF_FUNCTIONS_FLAG: u32 = 1 << 0;
const MOTIF_DECORATIONS_FLAG: u32 = 1 << 1;
const MOTIF_FUNCTION_ALL: u32 = 1 << 0;
const MOTIF_FUNCTION_CLOSE: u32 = 1 << 5;
const NAME_MOTIF_HINTS: &[u8] = b"_MOTIF_WM_HINTS";
const NAME_NET_SUPPORTED: &[u8] = b"_NET_SUPPORTED";
const NAME_NET_CLOSE_WINDOW: &[u8] = b"_NET_CLOSE_WINDOW";
const NAME_WM_CHANGE_STATE: &[u8] = b"WM_CHANGE_STATE";
const NAME_WM_NORMAL_HINTS: &[u8] = b"WM_NORMAL_HINTS";
const NAME_WM_SIZE_HINTS: &[u8] = b"WM_SIZE_HINTS";
const NORMAL_HINT_FLAGS_INDEX: usize = 0;
const NORMAL_HINT_MIN_WIDTH_INDEX: usize = 5;
const NORMAL_HINT_MIN_HEIGHT_INDEX: usize = 6;
const NORMAL_HINT_MAX_WIDTH_INDEX: usize = 7;
const NORMAL_HINT_MAX_HEIGHT_INDEX: usize = 8;
const NORMAL_HINT_MIN_SIZE_FLAG: u32 = 1 << 4;
const NORMAL_HINT_MAX_SIZE_FLAG: u32 = 1 << 5;
const NORMAL_HINT_SIZE_FLAGS: u32 = NORMAL_HINT_MIN_SIZE_FLAG | NORMAL_HINT_MAX_SIZE_FLAG;
const NAME_NET_WM_STATE: &[u8] = b"_NET_WM_STATE";
const NAME_NET_MAXIMIZED_VERT: &[u8] = b"_NET_WM_STATE_MAXIMIZED_VERT";
const NAME_NET_MAXIMIZED_HORZ: &[u8] = b"_NET_WM_STATE_MAXIMIZED_HORZ";
const NAME_NET_WM_MOVERESIZE: &[u8] = b"_NET_WM_MOVERESIZE";
const NAME_GTK_SHOW_WINDOW_MENU: &[u8] = b"_GTK_SHOW_WINDOW_MENU";
const WINDOW_MENU_CORE_DEVICE_ID: u32 = 0;
const OPCODE_CHANGE_WINDOW_ATTRIBUTES: u8 = 2;
const OPCODE_GET_WINDOW_ATTRIBUTES: u8 = 3;
const WINDOW_ATTRIBUTES_ADDITIONAL_BYTES: usize = 12;
const WINDOW_ATTRIBUTES_CLIENT_MASK_OFFSET: usize = 4;
const DELETE_PROPERTY_BYTES: usize = 12;
const GET_PROPERTY_BYTES: usize = 24;
const SET_SELECTION_OWNER_BYTES: usize = 16;
const CONVERT_SELECTION_BYTES: usize = 24;
const SEND_EVENT_BYTES: usize = 12 + SERVER_PACKET_BYTES;
const SET_EVENT_MASK_BYTES: usize = 16;
const OPCODE_CREATE_GC: u8 = 55;
const OPCODE_FREE_GC: u8 = 60;
const CREATE_GC_BYTES: usize = 28;
const GC_FUNCTION: u32 = 1;
const GC_PLANE_MASK: u32 = 1 << 1;
const GC_GRAPHICS_EXPOSURES: u32 = 1 << 16;
const GC_COPY: u32 = 3;
const INTERN_ATOM_FIXED_BYTES: usize = 8;
const CHANGE_PROPERTY_FIXED_BYTES: usize = 24;
const ATOM_REPLY_VALUE_OFFSET: usize = 8;
const PROPERTY_FORMAT_BYTES: u8 = 8;
const PROPERTY_FORMAT_SHORTS: u8 = 16;
const PROPERTY_FORMAT_WORDS: u8 = 32;
const PREDEFINED_ATOM: u32 = 4;
const PREDEFINED_CARDINAL: u32 = 6;
const SCREEN_ICC_PROPERTY_NAME: &[u8] = b"_ICC_PROFILE";
const PREDEFINED_STRING: u32 = 31;
const PREDEFINED_WM_HINTS: u32 = 35;
const PREDEFINED_WM_NAME: u32 = 39;
const WM_HINT_MINIMUM_WORDS: usize = 9;
const WM_HINT_FLAGS_INDEX: usize = 0;
const WM_HINT_INPUT_INDEX: usize = 1;
const WM_HINT_INPUT_FLAG: u32 = 1;
const PREDEFINED_WM_CLASS: u32 = 67;
const LATIN1_REPLACEMENT: u8 = b'?';
const NAME_NET_WM_NAME: &[u8] = b"_NET_WM_NAME";
const NAME_UTF8_STRING: &[u8] = b"UTF8_STRING";
const NAME_WM_PROTOCOLS: &[u8] = b"WM_PROTOCOLS";
const NAME_WM_DELETE_WINDOW: &[u8] = b"WM_DELETE_WINDOW";
const NAME_WM_TAKE_FOCUS: &[u8] = b"WM_TAKE_FOCUS";
const CREATE_WINDOW_HEADER_BYTES: usize = 32;
const CREATE_WINDOW_BYTES: usize = CREATE_WINDOW_HEADER_BYTES + 2 * WORD_BYTES;
const RESOURCE_REQUEST_BYTES: usize = 8;
const INPUT_OUTPUT_CLASS: u16 = 1;
const CORE_COPY_FROM_PARENT: u32 = 0;
const ATTRIBUTE_BACKGROUND_PIXEL: u32 = 1 << 1;
const ATTRIBUTE_EVENT_MASK: u32 = 1 << 11;
const ATTRIBUTE_COLORMAP: u32 = 1 << 13;
const ATTRIBUTE_BORDER_PIXEL: u32 = 1 << 3;
const OPCODE_CREATE_COLORMAP: u8 = 78;
const CREATE_COLORMAP_BYTES: usize = 16;
const COLORMAP_ALLOC_NONE: u8 = 0;
const EVENT_KEY_PRESS: u8 = 2;
const EVENT_KEY_RELEASE: u8 = 3;
const EVENT_BUTTON_PRESS: u8 = 4;
const EVENT_BUTTON_RELEASE: u8 = 5;
const EVENT_MOTION: u8 = 6;
const EVENT_ENTER_WINDOW: u8 = 7;
const EVENT_LEAVE_WINDOW: u8 = 8;
const CROSSING_FOCUS_FLAG: u8 = 1 << 0;
const CROSSING_SAME_SCREEN_FLAG: u8 = 1 << 1;
const EVENT_FOCUS_IN: u8 = 9;
const EVENT_FOCUS_OUT: u8 = 10;
const EVENT_KEYMAP: u8 = 11;
const EVENT_EXPOSE: u8 = 12;
const EVENT_DESTROY: u8 = 17;
const EVENT_UNMAP: u8 = 18;
const EVENT_MAP: u8 = 19;
const EVENT_REPARENT: u8 = 21;
const EVENT_CONFIGURE: u8 = 22;
const EVENT_PROPERTY_NOTIFY: u8 = 28;
const EVENT_SELECTION_CLEAR: u8 = 29;
const EVENT_SELECTION_REQUEST: u8 = 30;
const EVENT_SELECTION_NOTIFY: u8 = 31;
const EVENT_CLIENT_MESSAGE: u8 = 33;
const EVENT_MAPPING_NOTIFY: u8 = 34;
const MAPPING_REQUEST_MODIFIER: u8 = 0;
const MAPPING_REQUEST_KEYBOARD: u8 = 1;
const MAPPING_REQUEST_POINTER: u8 = 2;
const EVENT_GENERIC: u8 = 35;
const SYNTHETIC_EVENT_BIT: u8 = 0x80;
const EVENT_TYPE_MASK: u8 = 0x7f;

/// Failure at an explicit local transport, policy, authentication or protocol boundary.
#[derive(Debug)]
pub enum X11Error {
    ScalePolicy(String),
    /// Socket/file I/O failed. Connected I/O errors, including timeouts, are terminal.
    Io(io::Error),
    /// A supported representation is malformed. Messages never include cookie data.
    Invalid(&'static str),
    /// A protocol or input size limit was exceeded.
    Limit(&'static str),
    /// A required feature is deliberately unavailable in this core implementation.
    Unsupported(&'static str),
    /// No matching local or wildcard MIT cookie was found in the explicit file.
    MissingCookie,
    /// Server refused setup or requested unsupported further authentication.
    /// The server reason is omitted because it could contain authentication data.
    SetupRejected(u8),
    /// The selected setup screen does not exist.
    ScreenUnavailable,
    /// A window belongs to another connection or is already locally destroyed.
    InvalidWindow,
    /// An atom belongs to another connection or is zero.
    InvalidAtom,
    /// A graphics context belongs to another connection or is locally freed/rejected.
    InvalidGraphicsContext,
    /// The server rejected a request.
    ServerRequest(X11RequestError),
    /// This connection has closed or lost stream framing after an error.
    Closed,
    /// Client resource IDs have been exhausted.
    IdentityExhausted,
    /// Core keyboard scope or reply parsing failed.
    Keyboard(X11KeyboardError),
    /// Foreign, locally freed or server-rejected imported pixmap token.
    #[cfg(target_os = "linux")]
    InvalidPixmap,
}

impl fmt::Display for X11Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ScalePolicy(error) => write!(formatter, "desktop scale policy: {error}"),
            Self::Io(error) => write!(formatter, "X11 I/O failed: {error}"),
            Self::Invalid(reason) => write!(formatter, "invalid X11 representation: {reason}"),
            Self::Limit(reason) => write!(formatter, "X11 limit exceeded: {reason}"),
            Self::Unsupported(reason) => write!(formatter, "unsupported X11 feature: {reason}"),
            Self::MissingCookie => formatter.write_str("matching X11 cookie unavailable"),
            Self::SetupRejected(status) => {
                write!(formatter, "X11 setup rejected with status {status}")
            }
            Self::ScreenUnavailable => formatter.write_str("X11 screen unavailable"),
            Self::InvalidWindow => formatter.write_str("invalid or foreign X11 window handle"),
            Self::InvalidAtom => formatter.write_str("invalid or foreign X11 atom handle"),
            Self::InvalidGraphicsContext => {
                formatter.write_str("invalid or foreign X11 graphics context")
            }
            Self::ServerRequest(error) => write!(
                formatter,
                "X11 request opcode{} sequence{} failed with code{}",
                error.major_opcode, error.sequence, error.code
            ),
            Self::Closed => formatter.write_str("X11 connection closed"),
            Self::IdentityExhausted => formatter.write_str("X11 identity space exhausted"),
            Self::Keyboard(error) => error.fmt(formatter),
            #[cfg(target_os = "linux")]
            Self::InvalidPixmap => formatter.write_str("invalid or foreign X11 imported pixmap"),
        }
    }
}

impl std::error::Error for X11Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for X11Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}
/// Explicit local Unix-socket display address; TCP, SSH forwarding and abstract sockets are absent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11Display {
    /// Local display number used in the filesystem socket name and authority record.
    pub display: u16,
    /// Setup root-screen index, independent of the authorization display number.
    pub screen: u16,
}

impl X11Display {
    /// Parse :N[.screen], unix:N[.screen] or unix/:N[.screen]. No environment is read.
    pub fn parse(value: &str) -> Result<Self, X11Error> {
        let number = value
            .strip_prefix(':')
            .or_else(|| value.strip_prefix("unix:"))
            .or_else(|| value.strip_prefix("unix/:"))
            .ok_or(X11Error::Unsupported(
                "remote or non-filesystem display address",
            ))?;
        let mut parts = number.split('.');
        let display = decimal(parts.next().unwrap_or_default())?;
        let screen = match parts.next() {
            Some(value) => decimal(value)?,
            None => 0,
        };
        if parts.next().is_some() {
            return Err(X11Error::Invalid("display address"));
        }
        Ok(Self { display, screen })
    }

    /// Return the conventional filesystem transport path, without opening it.
    pub fn socket_path(self) -> PathBuf {
        PathBuf::from(format!("/tmp/.X11-unix/X{}", self.display))
    }
}

fn decimal(value: &str) -> Result<u16, X11Error> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(X11Error::Invalid("decimal display component"));
    }
    value
        .parse()
        .map_err(|_| X11Error::Invalid("display component range"))
}

/// Private MIT cookie bytes. Debug is redacted; no cookie accessor or logging is provided.
pub struct X11Cookie {
    bytes: [u8; COOKIE_BYTES],
}

impl fmt::Debug for X11Cookie {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("X11Cookie([redacted])")
    }
}

impl X11Cookie {
    /// Accept an explicit 128-bit cookie. The caller retains responsibility for its source.
    pub const fn from_bytes(bytes: [u8; COOKIE_BYTES]) -> Self {
        Self { bytes }
    }

    /// Read only the explicit file, at most MAX_X11_AUTHORITY_BYTES. FamilyLocal must match the
    /// hostname, FamilyWild is a fallback; an empty display number matches every display.
    pub fn from_authority_file(
        path: &Path,
        display: X11Display,
        hostname: &[u8],
    ) -> Result<Self, X11Error> {
        if hostname.is_empty() {
            return Err(X11Error::Invalid("local authority hostname"));
        }
        let mut bytes = Vec::new();
        let read = std::fs::File::open(path)?
            .take(MAX_X11_AUTHORITY_BYTES as u64 + 1)
            .read_to_end(&mut bytes);
        let result = match read {
            Err(error) => Err(error.into()),
            Ok(_) if bytes.len() > MAX_X11_AUTHORITY_BYTES => {
                Err(X11Error::Limit("authority file bytes"))
            }
            Ok(_) => parse_authority(&bytes, display.display, hostname),
        };
        // Best-effort clearing; no compiler-resistant zeroization guarantee is made.
        bytes.fill(0);
        result
    }
}

impl Drop for X11Cookie {
    fn drop(&mut self) {
        self.bytes.fill(0);
    }
}

fn parse_authority(bytes: &[u8], display: u16, hostname: &[u8]) -> Result<X11Cookie, X11Error> {
    let number = display.to_string();
    let mut cursor = Cursor::new(bytes);
    let mut selected = None;
    let mut rank = 0;
    while cursor.remaining() > 0 {
        let family = cursor.be_u16()?;
        let address = authority_field(&mut cursor)?;
        let record_number = authority_field(&mut cursor)?;
        let protocol = authority_field(&mut cursor)?;
        let data = authority_field(&mut cursor)?;
        let candidate_rank = if family == AUTH_FAMILY_LOCAL && address == hostname {
            2
        } else if family == AUTH_FAMILY_WILD {
            1
        } else {
            0
        };
        if candidate_rank > rank
            && (record_number == number.as_bytes() || record_number.is_empty())
            && protocol == COOKIE_PROTOCOL
        {
            if data.len() != COOKIE_BYTES {
                return Err(X11Error::Invalid("MIT cookie length"));
            }
            let mut secret = [0u8; COOKIE_BYTES];
            secret.copy_from_slice(data);
            selected = Some(X11Cookie::from_bytes(secret));
            rank = candidate_rank;
        }
    }
    selected.ok_or(X11Error::MissingCookie)
}

fn authority_field<'a>(cursor: &mut Cursor<'a>) -> Result<&'a [u8], X11Error> {
    let length = usize::from(cursor.be_u16()?);
    cursor.take(length)
}

/// Root visual metadata supplied by the server; it is not an Xlib/XCB ABI object.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11Visual {
    pub id: u32,
    /// Core visual class number, 0 through 5; TrueColor is 4.
    pub class: u8,
    /// Effective root depth.
    pub depth: u8,
    /// Precision of one colormap component.
    pub bits_per_rgb: u8,
    /// Number of colormap entries.
    pub colormap_entries: u16,
    pub red_mask: u32,
    pub green_mask: u32,
    pub blue_mask: u32,
}

const X11_VISUAL_PSEUDO_COLOR: u8 = 3;
const X11_VISUAL_TRUE_COLOR: u8 = 4;
const X11_VISUAL_DIRECT_COLOR: u8 = 5;
const X11_INDEXED_VISUAL_DEPTH: u8 = u8::BITS as u8;
const X11_RGBA_VISUAL_DEPTH: u8 = u32::BITS as u8;
const X11_RGBA_VISUAL_MASKS: [u32; 3] = [0xff0000, 0x00ff00, 0x0000ff];

impl X11Visual {
    pub(crate) fn is_rgba_8888(self) -> bool {
        self.depth == X11_RGBA_VISUAL_DEPTH
            && matches!(self.class, X11_VISUAL_TRUE_COLOR | X11_VISUAL_DIRECT_COLOR)
            && [self.red_mask, self.green_mask, self.blue_mask] == X11_RGBA_VISUAL_MASKS
    }
}

// GTK3 visual enumeration uses pairwise swaps; a stable sort changes tied identities. GTK3.24.52
// gdkvisual-x11.c, Mattis, Kimball, MacDonald, GTK Team, LGPL-2.0-or-later.
pub(crate) fn order_visuals<T>(visuals: &mut [T], describe: impl Fn(&T) -> X11Visual) {
    for current in 0..visuals.len() {
        for candidate in current + 1..visuals.len() {
            let first = describe(&visuals[current]);
            let next = describe(&visuals[candidate]);
            if next.depth < first.depth {
                continue;
            }
            let replace = if next.depth == X11_INDEXED_VISUAL_DEPTH
                && first.depth == X11_INDEXED_VISUAL_DEPTH
            {
                next.class == X11_VISUAL_PSEUDO_COLOR
                    || (first.class != X11_VISUAL_PSEUDO_COLOR && next.class > first.class)
            } else {
                next.depth > first.depth || (next.depth == first.depth && next.class > first.class)
            };
            if replace {
                visuals.swap(current, candidate);
            }
        }
    }
}

// Server-qualified framebuffer metadata; querying it creates no GL resources.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11GlxVisualConfig {
    pub visual: X11Visual,
    pub version: X11NativeVersion,
    pub request: X11Request,
    pub config_id: u32,
    pub rgba_bits: [u8; 4],
    pub buffer_bits: u16,
    pub depth_bits: u8,
    pub stencil_bits: u8,
    pub aux_buffers: u32,
    pub accum_bits: [u8; 4],
    pub sample_buffers: u32,
    pub samples: u32,
}

/// One setup root screen with its matching visual and physical pixel dimensions.
/// The white/black values use that visual's encoded pixel representation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11Screen {
    pub root: u32,
    pub default_colormap: u32,
    pub white_pixel: u32,
    pub black_pixel: u32,
    pub width: u16,
    pub height: u16,
    /// Root visual, matched against the depth/visual list.
    pub visual: X11Visual,
}

/// Server image layout metadata; upload accepts the byte-addressable TrueColor subset.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11PixmapFormat {
    pub depth: u8,
    /// Image bits per pixel; can exceed depth.
    pub bits_per_pixel: u8,
    /// Scanline alignment in bits.
    pub scanline_pad: u8,
}

/// Connection-owned immutable Copy graphics context for one screen and depth. Needs explicit free
/// or connection teardown; handles never free on Drop.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11GraphicsContext {
    owner: OwnerId,
    id: u32,
    root: u32,
    depth: u8,
}

impl X11GraphicsContext {
    /// Protocol context resource ID, without granting cross-connection ownership.
    pub const fn id(self) -> u32 {
        self.id
    }
}

/// Validated setup using little-endian protocol integers. Image ordering is separate.
#[derive(Clone, Debug)]
pub struct X11Setup {
    pub release: u32,
    /// Base ORed with selected mask bits to create client resource identifiers.
    pub resource_id_base: u32,
    /// Contiguous client-owned resource bits; at least eighteen.
    pub resource_id_mask: u32,
    /// Maximum core request size in four-byte words. BIG-REQUESTS is unsupported.
    pub maximum_request_words: u16,
    /// Server vendor bytes, without assumptions about text encoding.
    pub vendor: Vec<u8>,
    /// True when image pixel bytes are least-significant-first.
    pub image_little_endian: bool,
    /// True when bitmap bits are least-significant-first.
    pub bitmap_least_significant_first: bool,
    pub bitmap_scanline_unit: u8,
    pub bitmap_scanline_pad: u8,
    pub minimum_keycode: u8,
    pub maximum_keycode: u8,
    pub formats: Vec<X11PixmapFormat>,
    /// Validated root screens.
    pub screens: Vec<X11Screen>,
    pub screen_metadata: Vec<X11ScreenMetadata>,
}

#[derive(Clone, Debug)]
pub struct X11ScreenMetadata {
    pub width_mm: u16,
    pub height_mm: u16,
    pub visuals: Vec<X11Visual>,
}

impl X11ScreenMetadata {
    fn rgba_visual(&self) -> Option<X11Visual> {
        let mut visuals = self.visuals.clone();
        order_visuals(&mut visuals, |visual| *visual);
        visuals.into_iter().find(|visual| visual.is_rgba_8888())
    }
}

/// Validated atom name. Atoms are byte strings, not assumed to be UTF8.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct X11AtomName {
    bytes: Vec<u8>,
}

impl X11AtomName {
    /// Accept a nonempty name that fits the 16-bit InternAtom length field.
    pub fn new(bytes: Vec<u8>) -> Result<Self, X11Error> {
        if bytes.is_empty() || bytes.len() > usize::from(u16::MAX) {
            return Err(X11Error::Invalid("atom name length"));
        }
        Ok(Self { bytes })
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }
}

/// Connection-owned atom identifier. The underlying server atom is never deleted here.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11Atom {
    owner: OwnerId,
    id: u32,
}

impl X11Atom {
    /// Return the protocol atom ID; this does not grant cross-connection ownership.
    pub const fn id(self) -> u32 {
        self.id
    }
}

/// Connection-bound peer window ID; conveys no ownership or sender authentication.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11PeerWindow {
    owner: OwnerId,
    id: u32,
}

impl X11PeerWindow {
    pub const fn id(self) -> u32 {
        self.id
    }
}

/// Matched GetProperty result. Missing properties have no type/data; mismatched
/// requested types retain the actual type and bytes_after without fabricated data.
#[derive(Debug)]
pub struct X11PropertyReply {
    /// Actual observed atom type, or None for an absent property.
    pub property_type: Option<X11Atom>,
    /// Actual unit width, including mismatched-type replies; zero only when absent.
    pub format: u8,
    /// Complete retrieved format units, excluding wire padding; None for absence/type mismatch.
    pub data: Option<X11PropertyData>,
    /// Server-reported remaining bytes after this retrieval.
    pub bytes_after: u32,
    /// True when the matched GetProperty request deleted the entire matching property.
    pub deleted: bool,
    pub request: X11Request,
}

/// Selected-root _ICC_PROFILE qualification: Parsed means the RGB matrix/TRC parser accepted the
/// bytes, with no monitor association or output policy.
#[derive(Debug)]
pub enum X11ScreenIccState {
    /// The server had no atom with this name, or the root had no such property.
    Absent,
    /// Actual type or format differs from the admitted CARDINAL/8 subset.
    UnsupportedProperty,
    /// The single read left remote bytes; the retained prefix is never parsed.
    Incomplete,
    /// Original parser error, including an empty present property or unsupported profile.
    ProfileRejected(IccError),
    Parsed(Arc<IccProfile>),
}

/// The selected root and ICC atom observed by this connection's single profile subscription.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11ScreenIccSubscription {
    root: X11PeerWindow,
    atom: X11Atom,
}

impl X11ScreenIccSubscription {
    pub const fn root(self) -> X11PeerWindow {
        self.root
    }

    pub const fn atom(self) -> X11Atom {
        self.atom
    }
}

struct ScreenIccObserver {
    token: X11ScreenIccSubscription,
    previous: X11EventMask,
    installed: X11EventMask,
}
/// Selection ownership query result; an observed window does not authenticate another client.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11SelectionOwner {
    /// Observed owner, or None when unowned.
    pub window: Option<X11PeerWindow>,
    pub request: X11Request,
}

/// Core SelectionRequest fields, including obsolete None reply-property support.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11SelectionRequestEvent {
    /// Caller/server timestamp, zero means CurrentTime.
    pub time_ms: u32,
    /// Current selection owner's window.
    pub owner_window: u32,
    /// Destination requestor window.
    pub requestor_window: u32,
    /// Selection atom ID.
    pub selection: u32,
    /// Target atom ID.
    pub target: u32,
    /// Reply property atom, or None for an obsolete requestor.
    pub property: Option<u32>,
}

/// Core SelectionNotify fields; successful owner notifications are normally synthetic
/// and therefore cannot authenticate the source. Exact pending-request matching is required.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11SelectionNotifyEvent {
    /// Original conversion timestamp.
    pub time_ms: u32,
    /// Requestor window.
    pub requestor_window: u32,
    pub selection: u32,
    pub target: u32,
    /// Reply property atom, or None on conversion refusal.
    pub property: Option<u32>,
}

/// Core PropertyNotify state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11PropertyState {
    /// A property was created or replaced.
    NewValue,
    /// A property was deleted.
    Deleted,
}

/// Validated owned UTF8 title, excluding embedded NUL.
#[derive(Debug)]
pub struct X11WindowTitle {
    text: String,
}

impl X11WindowTitle {
    /// Empty titles are valid.
    pub fn new(text: String) -> Result<Self, X11Error> {
        if text.contains('\0') {
            return Err(X11Error::Invalid("title NUL"));
        }
        Ok(Self { text })
    }

    /// Return the original Unicode title, without legacy fallback replacement.
    pub fn as_str(&self) -> &str {
        &self.text
    }
}

/// WM_CLASS instance/class encoded as two separate NUL-terminated byte strings.
#[derive(Debug)]
pub struct X11WindowClass {
    bytes: Vec<u8>,
}

impl X11WindowClass {
    /// UTF8 labels retain their exact bytes; empty components are permitted.
    pub fn new(instance: &str, class: &str) -> Result<Self, X11Error> {
        Self::from_bytes(instance.as_bytes(), class.as_bytes())
    }

    /// Xlib copies these protocol STRING fields without charset conversion.
    /// Raw byte callers retain non-UTF8 identities without lossy substitution.
    pub fn from_bytes(instance: &[u8], class: &[u8]) -> Result<Self, X11Error> {
        if instance.contains(&0) || class.contains(&0) {
            return Err(X11Error::Invalid("WM_CLASS NUL"));
        }
        let mut bytes = instance.to_vec();
        bytes.push(0);
        bytes.extend_from_slice(class);
        bytes.push(0);
        Ok(Self { bytes })
    }

    pub fn from_encoded(bytes: &[u8]) -> Result<Self, X11Error> {
        let split = bytes
            .iter()
            .position(|byte| *byte == 0)
            .ok_or(X11Error::Invalid("WM_CLASS components"))?;
        let class = bytes[split + 1..]
            .strip_suffix(&[0])
            .ok_or(X11Error::Invalid("WM_CLASS terminator"))?;
        Self::from_bytes(&bytes[..split], class)
    }

    pub fn components(&self) -> (&[u8], &[u8]) {
        let split = self
            .bytes
            .iter()
            .position(|byte| *byte == 0)
            .expect("validated WM_CLASS");
        (
            &self.bytes[..split],
            &self.bytes[split + 1..self.bytes.len() - 1],
        )
    }

    /// Return the two-NUL STRING property representation.
    pub fn encoded(&self) -> &[u8] {
        &self.bytes
    }
}

/// Only ICCCM minimum/maximum client dimensions, excluding borders; None clears that flag, fixed
/// pins both. Bounds fit positive INT32; advice only.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11NormalSizeHints {
    minimum: Option<PixelDimensions>,
    maximum: Option<PixelDimensions>,
}

impl X11NormalSizeHints {
    pub fn new(
        minimum: Option<PixelDimensions>,
        maximum: Option<PixelDimensions>,
    ) -> Result<Self, X11Error> {
        if let (Some(minimum), Some(maximum)) = (minimum, maximum) {
            if minimum.width() > maximum.width() || minimum.height() > maximum.height() {
                return Err(X11Error::Invalid("minimum normal size exceeds maximum"));
            }
        }
        Ok(Self { minimum, maximum })
    }

    pub const fn fixed(dimensions: PixelDimensions) -> Self {
        Self {
            minimum: Some(dimensions),
            maximum: Some(dimensions),
        }
    }

    pub const fn unconstrained() -> Self {
        Self {
            minimum: None,
            maximum: None,
        }
    }

    pub const fn minimum(self) -> Option<PixelDimensions> {
        self.minimum
    }

    pub const fn maximum(self) -> Option<PixelDimensions> {
        self.maximum
    }

    /// Pure canonical ICCCM version-1 words; fields outside this subset are zero.
    /// Native replacement instead merges into the existing property.
    pub fn words(self) -> [u32; X11_NORMAL_SIZE_HINT_WORDS] {
        let mut words = [0; X11_NORMAL_SIZE_HINT_WORDS];
        self.apply(&mut words);
        words
    }

    fn apply(self, words: &mut [u32]) {
        words[NORMAL_HINT_FLAGS_INDEX] &= !NORMAL_HINT_SIZE_FLAGS;
        if let Some(dimensions) = self.minimum {
            words[NORMAL_HINT_FLAGS_INDEX] |= NORMAL_HINT_MIN_SIZE_FLAG;
            words[NORMAL_HINT_MIN_WIDTH_INDEX] = dimensions.width();
            words[NORMAL_HINT_MIN_HEIGHT_INDEX] = dimensions.height();
        }
        if let Some(dimensions) = self.maximum {
            words[NORMAL_HINT_FLAGS_INDEX] |= NORMAL_HINT_MAX_SIZE_FLAG;
            words[NORMAL_HINT_MAX_WIDTH_INDEX] = dimensions.width();
            words[NORMAL_HINT_MAX_HEIGHT_INDEX] = dimensions.height();
        }
    }
}

/// Validated owned property payload. Short/word data is serialized little-endian.
#[derive(Clone, Debug)]
pub struct X11PropertyData {
    format: u8,
    units: u32,
    bytes: Vec<u8>,
}

impl X11PropertyData {
    /// Bound and normalize arbitrary eight-bit property bytes.
    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self, X11Error> {
        if bytes.len() > MAX_X11_PROPERTY_BYTES {
            return Err(X11Error::Limit("property bytes"));
        }
        Ok(Self {
            format: PROPERTY_FORMAT_BYTES,
            units: bytes.len() as u32,
            bytes,
        })
    }

    /// Bound and serialize sixteen-bit property units; empty data is valid.
    pub fn from_shorts(values: Vec<u16>) -> Result<Self, X11Error> {
        Self::from_units(
            PROPERTY_FORMAT_SHORTS,
            values.len(),
            std::mem::size_of::<u16>(),
            values.into_iter().flat_map(u16::to_le_bytes),
        )
    }

    /// Bound and serialize thirty-two-bit property units, independent of host word size.
    pub fn from_words(values: Vec<u32>) -> Result<Self, X11Error> {
        Self::from_units(
            PROPERTY_FORMAT_WORDS,
            values.len(),
            std::mem::size_of::<u32>(),
            values.into_iter().flat_map(u32::to_le_bytes),
        )
    }

    fn from_units(
        format: u8,
        count: usize,
        unit_bytes: usize,
        values: impl Iterator<Item = u8>,
    ) -> Result<Self, X11Error> {
        if count.saturating_mul(unit_bytes) > MAX_X11_PROPERTY_BYTES {
            return Err(X11Error::Limit("property bytes"));
        }
        let bytes = values.collect();
        Ok(Self {
            format,
            units: count as u32,
            bytes,
        })
    }

    /// Protocol unit width in bits: 8, 16 or 32.
    pub const fn format(&self) -> u8 {
        self.format
    }

    /// Number of format units, excluding request padding.
    pub const fn units(&self) -> u32 {
        self.units
    }

    /// Exact serialized payload bytes.
    pub fn encoded(&self) -> &[u8] {
        &self.bytes
    }
}

/// Advisory decoration policy: Client requests no Motif decorations; ServerDefault clears only the
/// override flag. Neither proves the WM changed the titlebar.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11ClientDecoration {
    /// The application owns its titlebar and requests no server decoration.
    Client,
    /// Stop overriding the WM decoration policy.
    ServerDefault,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11WmStateHint {
    Modal,
    Sticky,
    Fullscreen,
    Above,
    Below,
    SkipTaskbar,
    SkipPager,
    DemandsAttention,
    MaximizedVertical,
    MaximizedHorizontal,
}

impl X11WmStateHint {
    pub const fn atom_name(self) -> &'static [u8] {
        match self {
            Self::Modal => b"_NET_WM_STATE_MODAL",
            Self::Sticky => b"_NET_WM_STATE_STICKY",
            Self::Fullscreen => b"_NET_WM_STATE_FULLSCREEN",
            Self::Above => b"_NET_WM_STATE_ABOVE",
            Self::Below => b"_NET_WM_STATE_BELOW",
            Self::SkipTaskbar => b"_NET_WM_STATE_SKIP_TASKBAR",
            Self::SkipPager => b"_NET_WM_STATE_SKIP_PAGER",
            Self::DemandsAttention => b"_NET_WM_STATE_DEMANDS_ATTENTION",
            Self::MaximizedVertical => b"_NET_WM_STATE_MAXIMIZED_VERT",
            Self::MaximizedHorizontal => b"_NET_WM_STATE_MAXIMIZED_HORZ",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum X11ResizeEdge {
    NorthWest,
    North,
    NorthEast,
    East,
    SouthEast,
    South,
    SouthWest,
    West,
}

/// Advisory close-button availability, separate from WM_DELETE_WINDOW. ALL enables the full Motif
/// function set; ALL|CLOSE excludes close.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11CloseButtonPolicy {
    Enabled,
    Disabled,
}

pub const X11_KEYBOARD_DRAG_BUTTON: u8 = 0;

/// Native semantic action in signed physical root pixels. Restore removes both maximization states;
/// Move releases this connection grabs first. No local state change.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11WindowControl {
    Activate {
        time: X11FocusTime,
    },
    Desktop {
        desktop: u32,
    },
    State {
        state: X11WmStateHint,
        enabled: bool,
    },
    FullscreenMonitors {
        edges: [u32; 4],
    },
    WindowMenu {
        root: X11PeerWindow,
        root_x: i32,
        root_y: i32,
    },
    /// Capability-only observation; never releases grabs or sends menu advice.
    WindowMenuSupport {
        root: X11PeerWindow,
    },
    /// The caller has released the actual event seat. None names the core device;
    /// an extension ID must belong to this connection. No additional grab release.
    WindowMenuForDevice {
        root: X11PeerWindow,
        device: Option<input::X11InputDeviceId>,
        root_x: i32,
        root_y: i32,
    },
    Resize {
        root_x: i32,
        root_y: i32,
        direction: X11ResizeEdge,
        button: u8,
        time: X11FocusTime,
    },
    /// Ask the WM to close the owned window; it may issue WM_DELETE_WINDOW.
    Close {
        time: X11FocusTime,
    },
    /// ICCCM WM_CHANGE_STATE IconicState advice; no host capability is inferred.
    Minimize,
    /// Add both EWMH maximization states.
    Maximize,
    /// Remove both EWMH maximization states, without deiconifying or mapping.
    Restore,
    /// Begin a pointer-driven move. Button must be nonzero and the caller supplies real press
    /// coordinates/time; stale timestamps may be ignored by the server.
    Move {
        /// Root physical x at the initiating button press.
        root_x: i32,
        /// Root physical y at the initiating button press.
        root_y: i32,
        /// Nonzero core pointer button.
        button: u8,
        /// Native time used by explicit grab-release requests, not the EWMH payload.
        time: X11FocusTime,
    },
    /// Ask the WM to cancel a move; no grabs are released for this action.
    CancelMove,
}

/// Explicit ICCCM keyboard input model. This selects WM_HINTS InputHint and
/// WM_TAKE_FOCUS advertisement only; it does not acquire focus or enforce policy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11WmInputModel {
    /// InputHint false, no WM_TAKE_FOCUS; no keyboard input is requested.
    NoInput,
    /// InputHint true, no WM_TAKE_FOCUS; the WM assigns native focus.
    Passive,
    /// InputHint true with WM_TAKE_FOCUS; caller handles offers/local transitions.
    LocallyActive,
    /// InputHint false with WM_TAKE_FOCUS; caller explicitly acquires native focus.
    GloballyActive,
}

impl X11WmInputModel {
    fn input_hint(self) -> bool {
        matches!(self, Self::Passive | Self::LocallyActive)
    }

    fn takes_focus(self) -> bool {
        matches!(self, Self::LocallyActive | Self::GloballyActive)
    }
}

struct WmProtocolState {
    protocols: X11Atom,
    delete_window: Option<X11Atom>,
    take_focus: Option<X11Atom>,
}

// One EWMH client message to the root: the support atoms it requires, its payload and the
// time of the core grab release that must precede it.
struct WindowControlPlan {
    root: X11PeerWindow,
    message_type: X11Atom,
    required: Vec<X11Atom>,
    payload: [u32; 5],
    release_time: Option<X11FocusTime>,
    support_only: bool,
}

/// Path that wrote WM_PROTOCOLS: the protocol editor, a direct owned-window property write
/// (which supersedes the classified list) or a write to a peer window.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11ProtocolWriteKind {
    Protocols,
    Owned,
    Peer,
}

/// Retained WM_PROTOCOLS write: kept past later writes until a completed core query; its low
/// sequence blocks aliasing property writes, and an aliasing ChangeProperty error is kept here.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct X11ProtocolEpoch {
    pub window: X11PeerWindow,
    pub request: X11Request,
    pub kind: X11ProtocolWriteKind,
    /// Complete atom list written by the protocol editor; None for raw property writes.
    pub protocols: Option<Vec<u32>>,
    pub rejection: Option<X11RequestError>,
}

struct DeferredEvent {
    event: X11Event,
    serial: Option<X11EventSerial>,
}

enum DeferredMessage {
    Event(DeferredEvent),
    Error(X11RequestError),
}

/// Physical core geometry relative to the native parent (root coordinates for root children); width
/// and height must be nonzero.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11WindowGeometry {
    /// Signed protocol x coordinate.
    pub x: i16,
    /// Signed protocol y coordinate.
    pub y: i16,
    /// Inner width in physical pixels, 1 through 65,535.
    pub width: u16,
    /// Inner height in physical pixels, 1 through 65,535.
    pub height: u16,
}

impl X11WindowGeometry {
    fn validate(self) -> Result<(), X11Error> {
        if self.width == 0 || self.height == 0 {
            return Err(X11Error::Invalid("zero window dimension"));
        }
        Ok(())
    }
}

/// Supported core event interests, including substructure redirection; extension events are absent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11EventMask(u32);

/// This client's observed interests on a peer. Other clients' selections are
/// excluded; the observation is not a lease against later caller mask changes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11EventMaskObservation {
    /// Connection-bound peer whose attributes were queried.
    pub window: X11PeerWindow,
    /// Exact supported interests selected by this connection.
    pub events: X11EventMask,
    /// Matched GetWindowAttributes request.
    pub request: X11Request,
}

impl X11EventMask {
    pub const ENTER_WINDOW: Self = Self(1 << 4);
    pub const LEAVE_WINDOW: Self = Self(1 << 5);
    pub const POINTER_MOTION_HINT: Self = Self(1 << 7);
    pub const VISIBILITY: Self = Self(1 << 16);
    pub const SUBSTRUCTURE: Self = Self(1 << 19);
    /// Map and configure requests of children are redirected to this client (XEMBED sockets).
    pub const SUBSTRUCTURE_REDIRECT: Self = Self(1 << 20);

    /// Pointer crossings, key/button input, motion, focus, expose and structure events.
    pub const DEFAULT: Self = Self(
        (1 << 0)
            | (1 << 1)
            | (1 << 2)
            | (1 << 3)
            | Self::ENTER_WINDOW.0
            | Self::LEAVE_WINDOW.0
            | (1 << 6)
            | (1 << 15)
            | (1 << 17)
            | (1 << 21),
    );
    /// Property replacement/deletion events, needed by incremental selections.
    pub const PROPERTY_CHANGED: Self = Self(1 << 22);
    const BUTTON_MOTION_SELECTIONS: u32 =
        (1 << 8) | (1 << 9) | (1 << 10) | (1 << 11) | (1 << 12) | (1 << 13);
    /// Structure notifications, including requestor destruction.
    pub const STRUCTURE: Self = Self(1 << 17);

    /// Validate that only the supported core interests are requested.
    pub fn from_bits(bits: u32) -> Result<Self, X11Error> {
        if bits
            & !(Self::DEFAULT.0
                | Self::PROPERTY_CHANGED.0
                | Self::BUTTON_MOTION_SELECTIONS
                | Self::POINTER_MOTION_HINT.0
                | Self::VISIBILITY.0
                | Self::SUBSTRUCTURE.0
                | Self::SUBSTRUCTURE_REDIRECT.0)
            != 0
        {
            return Err(X11Error::Unsupported("event selection mask"));
        }
        Ok(Self(bits))
    }

    /// Return the protocol event-selection bits.
    pub const fn bits(self) -> u32 {
        self.0
    }
}

/// A connection-owned window token; clones reference the same resource, with no implicit
/// destruction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11Window {
    owner: OwnerId,
    id: u32,
}

impl X11Window {
    /// Return only the protocol window ID, never an Xlib/XCB pointer.
    pub const fn id(self) -> u32 {
        self.id
    }
}

// Connection-qualified local request boundary, sampled without issuing a wire
// request. It is not an event timestamp, low wire serial or server completion.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11RequestSerial {
    owner: OwnerId,
    next: u64,
}

impl X11RequestSerial {
    pub const fn next_sequence(self) -> u64 {
        self.next
    }

    pub fn is_for_window(self, window: X11Window) -> bool {
        self.owner == window.owner
    }
}

// A unique expansion of a core input event's low16 sequence within the actual
// connection's known processed-to-issued interval. Ambiguous wraps remain absent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11EventSerial {
    owner: OwnerId,
    sequence: u64,
}

impl X11EventSerial {
    pub const fn sequence(self) -> u64 {
        self.sequence
    }

    pub fn is_for_window(self, window: X11Window) -> bool {
        self.owner == window.owner
    }
}

/// Locally issued request sequence. Only its low sixteen bits appear on the wire.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11Request {
    /// Monotonic sequence on this connection, beginning at one.
    pub sequence: u64,
    /// Core or discovered extension major opcode.
    pub opcode: u8,
}

/// Named native GPU protocol discovery, separate from Vulkan driver selection. Querying creates no
/// pixmaps, selects no events and presents nothing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11GpuProtocol {
    /// Direct-rendering image/descriptor sharing protocol.
    Dri3,
    /// Pixmap presentation and completion protocol.
    Present,
}

impl X11GpuProtocol {
    fn name(self) -> &'static [u8] {
        match self {
            Self::Dri3 => NAME_DRI3_EXTENSION,
            Self::Present => NAME_PRESENT_EXTENSION,
        }
    }
}

/// A literal offered/returned protocol version. These queries admit 1.0..1.4;
/// returned negotiation does not claim implementation of commands in that version.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct X11GpuProtocolVersion {
    /// Protocol major version.
    pub major: u32,
    /// Protocol minor version.
    pub minor: u32,
}

impl X11GpuProtocolVersion {
    fn validate(self) -> Result<(), X11Error> {
        if self.major != GPU_PROTOCOL_MAJOR_VERSION
            || self.minor > GPU_PROTOCOL_MAXIMUM_MINOR_VERSION
        {
            return Err(X11Error::Unsupported(
                "GPU protocol version offer outside 1.0..1.4",
            ));
        }
        Ok(())
    }
}

/// Ordered modifier advertisements for one depth/bpp pair; window and screen lists stay distinct,
/// with duplicates and unknown values kept. No import or device match implied.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct X11Dri3Modifiers {
    window: Vec<u64>,
    screen: Vec<u64>,
}

impl X11Dri3Modifiers {
    /// Borrow original window-specific modifier order without normalization.
    pub fn window(&self) -> &[u64] {
        &self.window
    }

    /// Borrow original screen-wide modifier order without normalization.
    pub fn screen(&self) -> &[u64] {
        &self.screen
    }
}

/// Connection-owned server pixmap for an imported GPU payload; destroying its window does not free
/// it. Needs explicit free or close; copy/drop do nothing native.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11Dri3Pixmap {
    owner: OwnerId,
    id: u32,
    window: X11Window,
    layout: VulkanDmaBufLayout,
    request: X11Request,
}

#[cfg(target_os = "linux")]
impl X11Dri3Pixmap {
    /// Server resource identity, without cross-connection authority.
    pub const fn id(self) -> u32 {
        self.id
    }

    /// Original depth/visual target; not a current window-liveness observation.
    pub const fn window(self) -> X11Window {
        self.window
    }

    /// Exact original image layout, without external device/profile qualification.
    pub const fn layout(self) -> VulkanDmaBufLayout {
        self.layout
    }

    /// Completely written import request, not by itself server acceptance.
    pub const fn request(self) -> X11Request {
        self.request
    }
}

/// Immutable native preparation identity with a barrier-qualified event selection and setup-derived
/// storage order. Grants no raw-command authority; imports recheck tokens.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11Dri3OutputTarget {
    selection: X11PresentSelection,
    format: VulkanDmaBufFormat,
}

#[cfg(target_os = "linux")]
impl X11Dri3OutputTarget {
    pub const fn window(self) -> X11Window {
        self.selection.window
    }

    /// Exact selected and barrier-qualified Complete/Idle namespace.
    pub const fn selection(self) -> X11PresentSelection {
        self.selection
    }

    /// Original matching root visual's RGBA/BGRA storage choice.
    pub const fn format(self) -> VulkanDmaBufFormat {
        self.format
    }
}

/// Literal target-specific capability bits, not driver or implemented-command proof.
/// Future bits are preserved; advertised fence/syncobj support creates no resources.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11PresentCapabilities(u32);

impl X11PresentCapabilities {
    /// Asynchronous presentation capability bit.
    pub const ASYNC_BIT: u32 = 1 << 0;
    /// Fence capability bit.
    pub const FENCE_BIT: u32 = 1 << 1;
    /// UST scheduling capability bit.
    pub const UST_BIT: u32 = 1 << 2;
    /// Asynchronous tearing capability bit.
    pub const ASYNC_MAY_TEAR_BIT: u32 = 1 << 3;
    /// Synchronization-object capability bit.
    pub const SYNCOBJ_BIT: u32 = 1 << 4;

    pub const fn bits(self) -> u32 {
        self.0
    }

    pub const fn asynchronous(self) -> bool {
        self.0 & Self::ASYNC_BIT != 0
    }

    pub const fn fences(self) -> bool {
        self.0 & Self::FENCE_BIT != 0
    }

    /// Literal advertised UST capability, without host-clock calibration.
    pub const fn ust(self) -> bool {
        self.0 & Self::UST_BIT != 0
    }

    pub const fn asynchronous_may_tear(self) -> bool {
        self.0 & Self::ASYNC_MAY_TEAR_BIT != 0
    }

    pub const fn sync_objects(self) -> bool {
        self.0 & Self::SYNCOBJ_BIT != 0
    }

    /// Unrecognized original bits, without silently dropping future advertisements.
    pub const fn unknown_bits(self) -> u32 {
        self.0
            & !(Self::ASYNC_BIT
                | Self::FENCE_BIT
                | Self::UST_BIT
                | Self::ASYNC_MAY_TEAR_BIT
                | Self::SYNCOBJ_BIT)
    }
}

/// Explicit supported Present interests, independent of core window event masks.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11PresentEventMask(u32);

impl X11PresentEventMask {
    /// No interests, used only by explicit deselection.
    pub const NONE: Self = Self(0);
    /// Window/pixmap geometry observations.
    pub const CONFIGURE: Self = Self(1 << 0);
    /// Pixmap or requested MSC completion observations.
    pub const COMPLETE: Self = Self(1 << 1);
    /// Pixmap idle observations, separate from completion.
    pub const IDLE: Self = Self(1 << 2);
    /// All three supported observation kinds; redirect is not supported.
    pub const ALL: Self = Self(Self::CONFIGURE.0 | Self::COMPLETE.0 | Self::IDLE.0);

    /// Combine supported interests without accepting arbitrary wire bits.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn bits(self) -> u32 {
        self.0
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

/// Fully sent selection identity, not server acceptance or authenticated ownership. Copies keep the
/// request after deselection so late events can be decoded.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11PresentSelection {
    window: X11Window,
    event_id: u32,
    opcode: u8,
    mask: X11PresentEventMask,
    request: X11Request,
}

impl X11PresentSelection {
    pub const fn window(self) -> X11Window {
        self.window
    }

    /// Allocated server event identity, never inferred from a request sequence.
    pub const fn event_id(self) -> u32 {
        self.event_id
    }

    /// Requested interests, without an acceptance claim.
    pub const fn mask(self) -> X11PresentEventMask {
        self.mask
    }

    /// Original complete SelectInput write.
    pub const fn request(self) -> X11Request {
        self.request
    }

    /// Interpret a borrowed XGE event in this selection namespace; unrelated events give None.
    /// Never retires GPU resources or authenticates the producer.
    pub fn decode_event(self, event: &X11Event) -> Result<Option<X11PresentObservation>, X11Error> {
        let X11EventKind::Generic(raw) = &event.kind else {
            return Ok(None);
        };
        if raw.extension_opcode() != self.opcode {
            return Ok(None);
        }
        let header = raw.header();
        let word = |offset| {
            u32::from_le_bytes(
                header[offset..offset + WORD_BYTES]
                    .try_into()
                    .expect("fixed Present word"),
            )
        };
        if word(PRESENT_EVENT_ID_OFFSET) != self.event_id
            || word(PRESENT_EVENT_WINDOW_OFFSET) != self.window.id
        {
            return Ok(None);
        }
        let kind = match raw.event_type() {
            PRESENT_CONFIGURE_EVENT => {
                if raw.wire_length() != PRESENT_LONG_EVENT_BYTES {
                    return Err(X11Error::Invalid("Present ConfigureNotify length"));
                }
                let mut fields = Cursor::new(&header[PRESENT_EVENT_WINDOW_OFFSET + WORD_BYTES..]);
                let x = fields.i16()?;
                let y = fields.i16()?;
                let width = fields.u16()?;
                let height = fields.u16()?;
                let offset_x = fields.i16()?;
                let offset_y = fields.i16()?;
                let mut suffix = Cursor::new(raw.additional());
                X11PresentEvent::Configure {
                    x,
                    y,
                    width,
                    height,
                    offset_x,
                    offset_y,
                    pixmap_width: suffix.u16()?,
                    pixmap_height: suffix.u16()?,
                    pixmap_flags: suffix.u32()?,
                }
            }
            PRESENT_COMPLETE_EVENT => {
                if raw.wire_length() != PRESENT_LONG_EVENT_BYTES {
                    return Err(X11Error::Invalid("Present CompleteNotify length"));
                }
                let mut fields = Cursor::new(&header[PRESENT_EVENT_WINDOW_OFFSET + WORD_BYTES..]);
                let serial = fields.u32()?;
                let ust_microseconds = fields.u64()?;
                let msc = Cursor::new(raw.additional()).u64()?;
                let kind = match header[PRESENT_COMPLETE_KIND_OFFSET] {
                    PRESENT_COMPLETE_KIND_PIXMAP => X11PresentCompleteKind::Pixmap,
                    PRESENT_COMPLETE_KIND_NOTIFY_MSC => X11PresentCompleteKind::NotifyMsc,
                    value => X11PresentCompleteKind::Unknown(value),
                };
                let mode = match header[PRESENT_COMPLETE_MODE_OFFSET] {
                    PRESENT_COMPLETE_MODE_COPY => X11PresentCompleteMode::Copy,
                    PRESENT_COMPLETE_MODE_FLIP => X11PresentCompleteMode::Flip,
                    PRESENT_COMPLETE_MODE_SKIP => X11PresentCompleteMode::Skip,
                    PRESENT_COMPLETE_MODE_SUBOPTIMAL_COPY => X11PresentCompleteMode::SuboptimalCopy,
                    value => X11PresentCompleteMode::Unknown(value),
                };
                X11PresentEvent::Complete {
                    kind,
                    mode,
                    serial,
                    ust_microseconds,
                    msc,
                }
            }
            PRESENT_IDLE_EVENT => {
                if raw.wire_length() != SERVER_PACKET_BYTES {
                    return Err(X11Error::Invalid("Present IdleNotify length"));
                }
                let mut fields = Cursor::new(&header[PRESENT_EVENT_WINDOW_OFFSET + WORD_BYTES..]);
                X11PresentEvent::Idle {
                    serial: fields.u32()?,
                    pixmap: fields.u32()?,
                    idle_fence: fields.u32()?,
                }
            }
            event_type => X11PresentEvent::Unknown { event_type },
        };
        Ok(Some(X11PresentObservation {
            selection: self,
            sequence: u16::from_le_bytes([header[2], header[3]]),
            synthetic: header[0] & SYNTHETIC_EVENT_BIT != 0,
            kind,
        }))
    }
}

/// Raw completion namespace; future values do not silently become pixmap success.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11PresentCompleteKind {
    /// Completion of a pixmap submission.
    Pixmap,
    /// Completion of NotifyMSC, without an image submission.
    NotifyMsc,
    /// Unrecognized literal server value.
    Unknown(u8),
}

/// Actual reported presentation mode, independent of resource-idle observations.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11PresentCompleteMode {
    /// Copy mode.
    Copy,
    /// Flip mode.
    Flip,
    /// Skipped submission.
    Skip,
    /// Suboptimal copy mode.
    SuboptimalCopy,
    /// Unrecognized literal server value.
    Unknown(u8),
}

/// Decoded original Present fields; no host-time calibration or completion effects.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11PresentEvent {
    /// Literal geometry, including signed offsets and independent pixmap dimensions.
    Configure {
        /// Window x position.
        x: i16,
        /// Window y position.
        y: i16,
        width: u16,
        height: u16,
        /// Pixmap horizontal offset.
        offset_x: i16,
        /// Pixmap vertical offset.
        offset_y: i16,
        /// Pixmap width.
        pixmap_width: u16,
        /// Pixmap height.
        pixmap_height: u16,
        /// Unchanged pixmap flags.
        pixmap_flags: u32,
    },
    /// Server-reported kind/mode, caller serial and independent raw UST/MSC domains.
    Complete {
        kind: X11PresentCompleteKind,
        mode: X11PresentCompleteMode,
        /// Caller serial, not the wire sequence.
        serial: u32,
        /// Uncalibrated server UST in microseconds.
        ust_microseconds: u64,
        /// Raw media stream counter.
        msc: u64,
    },
    /// Idle observation; resource reuse remains the renderer's explicit decision.
    Idle {
        serial: u32,
        /// Literal pixmap identity.
        pixmap: u32,
        /// Literal idle-fence identity; zero remains zero.
        idle_fence: u32,
    },
    /// Unimplemented extension event, with original bytes still owned by the caller.
    Unknown {
        /// Literal extension event type.
        event_type: u16,
    },
}

/// Selection attribution and original immutable-header provenance of one event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11PresentObservation {
    /// Original sent selection, which need not still be active.
    pub selection: X11PresentSelection,
    /// Original low sixteen-bit request sequence, without wrap expansion.
    pub sequence: u16,
    /// Original SendEvent flag; false does not prove sender authentication.
    pub synthetic: bool,
    pub kind: X11PresentEvent,
}

/// Raw server-counter scheduling, without conversion from host deadlines.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11PresentMscSchedule {
    target: u64,
    divisor: u64,
    remainder: u64,
}

impl X11PresentMscSchedule {
    /// Zero divisor requires zero remainder; otherwise remainder must be smaller.
    pub fn new(target: u64, divisor: u64, remainder: u64) -> Result<Self, X11Error> {
        if (divisor == 0 && remainder != 0) || (divisor != 0 && remainder >= divisor) {
            return Err(X11Error::Invalid("Present MSC divisor/remainder"));
        }
        Ok(Self {
            target,
            divisor,
            remainder,
        })
    }

    pub const fn target(self) -> u64 {
        self.target
    }

    /// Literal modulus, zero for no modulus constraint.
    pub const fn divisor(self) -> u64 {
        self.divisor
    }

    pub const fn remainder(self) -> u64 {
        self.remainder
    }

    fn encode(self, bytes: &mut Vec<u8>) {
        for value in [self.target, self.divisor, self.remainder] {
            bytes.extend(value.to_le_bytes());
        }
    }
}

/// Asynchronous server rejection. Its sequence is deliberately not expanded across wraps.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11RequestError {
    /// Core or extension error number.
    pub code: u8,
    /// Low sixteen bits of the failed request sequence.
    pub sequence: u16,
    /// Bad resource, atom or value, when defined for this error code.
    pub bad_value: u32,
    /// Minor opcode.
    pub minor_opcode: u16,
    /// Major opcode.
    pub major_opcode: u8,
}

impl X11RequestError {
    /// Whether this error rejects the given request.
    pub fn is_for(&self, request: X11Request) -> bool {
        self.sequence == request.sequence as u16 && self.major_opcode == request.opcode
    }
}
/// Raw core input type. Keycodes are not text or key symbols.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11InputKind {
    /// Core key press.
    KeyPress,
    /// Core key release.
    KeyRelease,
    /// Core button press.
    ButtonPress,
    /// Core button release.
    ButtonRelease,
    /// Core pointer motion, with protocol detail rather than a button number.
    Motion,
}

/// Core key/button/motion data in physical root and event-window coordinates.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11InputEvent {
    pub kind: X11InputKind,
    /// Keycode, button number or motion detail, according to kind.
    pub detail: u8,
    /// Server millisecond timestamp; wraps according to the core protocol.
    pub time_ms: u32,
    /// Root window ID.
    pub root: u32,
    pub window: u32,
    /// Child window ID, or zero.
    pub child: u32,
    /// Pointer x relative to root.
    pub root_x: i16,
    /// Pointer y relative to root.
    pub root_y: i16,
    /// Pointer x relative to event window.
    pub x: i16,
    /// Pointer y relative to event window.
    pub y: i16,
    /// Core modifier/button state before the event.
    pub state: u16,
    /// Whether root and event window belong to the same screen.
    pub same_screen: bool,
}

/// Core pointer-window crossings keep physical coordinates and raw mode/detail; the packed
/// focus/same-screen bits are independent and unused flag bits are ignored.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11CrossingEvent {
    pub entered: bool,
    pub detail: u8,
    pub time_ms: u32,
    pub root: u32,
    pub window: u32,
    pub child: u32,
    pub root_x: i16,
    pub root_y: i16,
    pub x: i16,
    pub y: i16,
    pub state: u16,
    pub mode: u8,
    pub focus: bool,
    pub same_screen: bool,
}

/// Class of a connection-wide core MappingNotify request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11MappingKind {
    /// Core modifier-role mapping changed.
    Modifier,
    /// Core keyboard symbol rows changed.
    Keyboard,
    /// Core pointer button mapping changed.
    Pointer,
    /// Unknown raw request kind, without interpreting its key-range bytes.
    Unknown(u8),
}

/// Connection-wide MappingNotify data. Key range bytes are meaningful only for
/// Keyboard; other kinds preserve them as raw protocol data, without validation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11MappingChange {
    pub kind: X11MappingKind,
    /// First changed keycode when kind is Keyboard.
    pub first_keycode: u8,
    /// Number of changed keycodes when kind is Keyboard.
    pub count: u8,
}

/// Connection-qualified XFixes selection observation. The listener differs from the new owner;
/// destruction/close can carry no owner. Raw subtype and timestamps are kept.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11SelectionOwnerChange {
    pub window: X11PeerWindow,
    pub owner: Option<X11PeerWindow>,
    pub selection: X11Atom,
    pub reason: u8,
    pub time_ms: u32,
    pub selection_time_ms: u32,
}

impl X11SelectionOwnerChange {
    pub fn is_for(&self, window: X11Window) -> bool {
        self.window.owner == window.owner
            && self.window.id == window.id
            && self.selection.owner == window.owner
            && self.owner.is_none_or(|owner| owner.owner == window.owner)
    }
}

/// Supported core/extension events and owned uninterpreted extension messages.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum X11EventKind {
    Damage(composite::X11CompositeDamage),
    Xkb(X11XkbEvent),
    SelectionOwnerChanged(X11SelectionOwnerChange),
    /// Connection-wide mapping notification; not scoped to a window ID.
    MappingChanged(X11MappingChange),
    /// Raw key/button/motion event; no keysym, layout, repeat or IME translation.
    Input(X11InputEvent),
    Crossing(X11CrossingEvent),
    /// Focus change with raw core detail/mode values.
    Focus {
        window: u32,
        /// True for FocusIn; false for FocusOut.
        focused: bool,
        /// Core focus detail.
        detail: u8,
        /// Core focus mode.
        mode: u8,
    },
    /// Exposed rectangle and number of remaining expose events.
    Expose {
        window: u32,
        /// Rectangle x in window pixels.
        x: u16,
        /// Rectangle y in window pixels.
        y: u16,
        /// Rectangle width in pixels.
        width: u16,
        /// Rectangle height in pixels.
        height: u16,
        /// Number of remaining expose events in this sequence.
        remaining: u16,
    },
    /// Server reports resource destruction; synthetic notifications do not invalidate local
    /// resources.
    Destroy {
        /// Window receiving the structure notification.
        event_window: u32,
        window: u32,
    },
    /// Server map notification, distinct from acceptance of a local request.
    Map {
        /// Window receiving the structure notification.
        event_window: u32,
        window: u32,
        /// Whether the window bypasses window-manager redirection.
        override_redirect: bool,
    },
    /// Server unmap notification.
    Unmap {
        /// Window receiving the structure notification.
        event_window: u32,
        window: u32,
        /// Whether unmapping resulted from parent configuration.
        from_configure: bool,
    },
    Reparent {
        event_window: u32,
        window: u32,
        parent: u32,
        x: i16,
        y: i16,
        override_redirect: bool,
    },
    /// Server-selected geometry and stacking, which can differ from requested geometry.
    Configure {
        /// Window receiving the structure notification.
        event_window: u32,
        window: u32,
        /// Sibling above this window, or zero.
        above_sibling: u32,
        /// Server-selected position and inner size.
        geometry: X11WindowGeometry,
        /// Border width in physical pixels.
        border_width: u16,
        /// Whether the window bypasses window-manager redirection.
        override_redirect: bool,
    },
    /// Core property mutation/deletion, without interpreting its contents.
    PropertyChanged {
        window: u32,
        /// Changed atom.
        atom: u32,
        /// Server timestamp.
        time_ms: u32,
        /// Creation/replacement or deletion.
        state: X11PropertyState,
    },
    /// Loss of selection ownership; only genuine server events should invalidate owners.
    SelectionCleared {
        /// Server ownership-change timestamp.
        time_ms: u32,
        /// Former owner window.
        owner_window: u32,
        /// Selection atom.
        selection: u32,
    },
    /// Conversion request forwarded to the current owner.
    SelectionRequested(X11SelectionRequestEvent),
    /// Conversion result forwarded to the requestor.
    SelectionNotified(X11SelectionNotifyEvent),
    /// Raw client message not classified as an advertised owned window protocol.
    ClientMessage {
        window: u32,
        /// Protocol atom identifying message type.
        message_type: u32,
        /// Unit width: 8, 16 or 32 bits. Numeric interpretation follows little-endian negotiation.
        format: u8,
        /// Uninterpreted twenty-byte message body.
        data: [u8; CLIENT_MESSAGE_BYTES],
    },
    /// A matching WM_DELETE_WINDOW message for an advertised owned resource.
    /// Receipt never destroys it and cannot authenticate the sender as a window manager.
    CloseRequested {
        /// Still-owned connection token; explicit destroy remains the caller's choice.
        window: X11Window,
        /// Protocol timestamp from the second thirty-two-bit client-message word.
        time_ms: u32,
    },
    /// An offer of native focus for a locally advertised WM_TAKE_FOCUS protocol.
    /// Receipt does not authenticate the sender or change native/local focus.
    TakeFocusRequested {
        /// Retained owned window; caller elects whether and where to take focus.
        window: X11Window,
        /// Exact message timestamp; zero violates ICCCM and must not become CurrentTime.
        time_ms: u32,
    },
    /// Bounded complete XGE wire event. No extension-specific resource, timing or
    /// input meaning is inferred, and no interest is selected merely by decoding it.
    Generic(X11GenericEvent),
    /// Uninterpreted fixed-size event outside the supported core set.
    Opaque {
        /// Core or extension event type without the synthetic flag.
        event_type: u8,
        /// Complete fixed protocol event, including its original synthetic bit.
        bytes: [u8; SERVER_PACKET_BYTES],
    },
}

/// One event with the SendEvent synthetic flag kept separate from its type.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct X11Event {
    /// Low request sequence, absent only for KeymapNotify.
    pub sequence: Option<u16>,
    /// True when generated by the core SendEvent request.
    pub synthetic: bool,
    pub kind: X11EventKind,
}

/// Immutable uninterpreted GenericEvent header and exact variable suffix, created only by the
/// connection decoder. Not an authenticated producer or completion.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct X11GenericEvent {
    header: [u8; SERVER_PACKET_BYTES],
    additional: Vec<u8>,
}

impl X11GenericEvent {
    /// Actual extension major opcode from the fixed XGE header.
    pub const fn extension_opcode(&self) -> u8 {
        self.header[1]
    }

    /// Little-endian extension-specific event identifier.
    pub fn event_type(&self) -> u16 {
        u16::from_le_bytes([
            self.header[GENERIC_EVENT_TYPE_OFFSET],
            self.header[GENERIC_EVENT_TYPE_OFFSET + 1],
        ])
    }

    /// Exact original fixed wire header, including sequence and synthetic flag.
    pub fn header(&self) -> &[u8; SERVER_PACKET_BYTES] {
        &self.header
    }

    /// Exact bounded extension suffix; its meaning remains protocol-specific.
    pub fn additional(&self) -> &[u8] {
        &self.additional
    }

    /// Complete actual wire byte length, without any client-side ABI fields.
    pub fn wire_length(&self) -> usize {
        SERVER_PACKET_BYTES + self.additional.len()
    }
}

/// Bounded generic reply. Internal GetInputFocus and InternAtom waits interpret
/// their exactly matched replies; other protocol payloads remain uninterpreted.
#[derive(Debug)]
pub struct X11Reply {
    /// Wire sequence modulo 65,536.
    pub sequence: u16,
    /// Fixed protocol header.
    pub header: [u8; SERVER_PACKET_BYTES],
    /// Additional bounded bytes, with protocol-specific meaning left to the caller.
    pub additional: Vec<u8>,
}

/// One completely framed server message.
#[derive(Debug)]
pub enum X11ServerMessage {
    /// Decoded core or completely framed uninterpreted extension event.
    Event(X11Event),
    /// Asynchronous request error; receipt does not poison a framed connection.
    Error(X11RequestError),
    /// Generic bounded reply.
    Reply(X11Reply),
}

/// Native focus destination: None discards keyboard events; PointerRoot follows the pointer root
/// screen. Peer binds the connection only and cannot prove liveness.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11FocusDestination {
    /// Explicitly discard native keyboard delivery.
    None,
    /// Dynamically use the pointer's root screen.
    PointerRoot,
    /// Locally retained owned window token; server liveness/viewability remain separate.
    Owned(X11Window),
    /// Explicit connection-local external/untracked window token.
    Peer(X11PeerWindow),
}

/// Core fallback when a focus window becomes unviewable: Parent picks the closest viewable
/// ancestor. The server ignores it for focus None or PointerRoot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11FocusRevert {
    /// Revert to discarding keyboard delivery.
    None,
    /// Revert to the pointer's root screen.
    PointerRoot,
    /// Revert to the closest viewable ancestor.
    Parent,
}

impl X11FocusRevert {
    fn encoded(self) -> u8 {
        match self {
            Self::None => FOCUS_REVERT_NONE,
            Self::PointerRoot => FOCUS_REVERT_POINTER_ROOT,
            Self::Parent => FOCUS_REVERT_PARENT,
        }
    }

    fn decoded(value: u8) -> Result<Self, X11Error> {
        match value {
            FOCUS_REVERT_NONE => Ok(Self::None),
            FOCUS_REVERT_POINTER_ROOT => Ok(Self::PointerRoot),
            FOCUS_REVERT_PARENT => Ok(Self::Parent),
            _ => Err(X11Error::Invalid("input focus revert policy")),
        }
    }
}

/// Explicit native clock argument: nonzero server milliseconds, not wall-clock; the server silently
/// ignores older-than-last or later-than-current timestamps.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11FocusTime {
    value: u32,
}

impl X11FocusTime {
    /// Let the server replace CurrentTime with its current timestamp.
    pub const fn current_time() -> Self {
        Self {
            value: FOCUS_CURRENT_TIME,
        }
    }

    /// Accept an actual nonzero native event timestamp, without guessing server time.
    pub fn timestamp(value: u32) -> Result<Self, X11Error> {
        if value == FOCUS_CURRENT_TIME {
            return Err(X11Error::Invalid("use explicit focus CurrentTime"));
        }
        Ok(Self { value })
    }

    /// Exact wire timestamp; zero exclusively denotes explicit CurrentTime.
    pub const fn value(self) -> u32 {
        self.value
    }
}

/// Raw server focus identity. A Window remains connection-local even when foreign,
/// destroyed or untracked; this observation grants no owned-window operations.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11ObservedFocus {
    /// Native keyboard events are discarded.
    None,
    /// Native focus follows the pointer's root screen.
    PointerRoot,
    /// Exact non-special server resource ID, without liveness authentication.
    Window(X11PeerWindow),
}

/// One observed server state, independent of local InputRouter or focus-event delivery.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11FocusState {
    /// Native destination.
    pub focus: X11ObservedFocus,
    /// Native revert policy.
    pub revert_to: X11FocusRevert,
}

// The message and its input serial receipt stay paired across reply deferral; a mutable raw message
// discards the receipt. Ambiguous serials have no receipt.
#[derive(Debug)]
pub struct X11ObservedMessage {
    message: X11ServerMessage,
    event_serial: Option<X11EventSerial>,
}

impl X11ObservedMessage {
    pub(crate) fn unqualified_event(event: X11Event) -> Self {
        Self {
            message: X11ServerMessage::Event(event),
            event_serial: None,
        }
    }

    pub fn message(&self) -> &X11ServerMessage {
        &self.message
    }

    pub const fn event_serial(&self) -> Option<X11EventSerial> {
        self.event_serial
    }

    pub fn into_message(self) -> X11ServerMessage {
        self.message
    }
}

/// Errors observed before a GetInputFocus synchronization barrier completed.
#[derive(Debug)]
pub struct X11SyncReport {
    /// Local barrier sequence; preceding requests have been processed by the server.
    pub request: X11Request,
    /// Errors observed while waiting, including deferred errors from atom reply waits, in
    /// server order and at most MAX_X11_BARRIER_ERRORS. Errors already read are not replayed.
    pub errors: Vec<X11RequestError>,
    /// Errors past the bound: counted, not kept.
    pub omitted: usize,
}

/// Step of an explicit reported operation: local validation before I/O, the preflight core
/// barrier, reading server state, writing requests, or the final core barrier or reply.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11ReportStage {
    Validation,
    Preflight,
    Read,
    Write,
    Query,
}

/// The error that ended a reported operation and the stage it ended in.
#[derive(Debug)]
pub struct X11ReportFailure {
    pub stage: X11ReportStage,
    pub error: X11Error,
}

impl X11ReportFailure {
    pub fn new(stage: X11ReportStage, error: X11Error) -> Self {
        Self { stage, error }
    }
}

/// Safe single-owner protocol connection. Drop closes the socket without blocking; destroy requests
/// invalidate local handles at once. Duplicated descriptors must not share the socket.
pub struct X11Connection {
    stream: Option<UnixStream>,
    owner: OwnerId,
    setup: X11Setup,
    screen: usize,
    next_resource: u64,
    sequence: u64,
    server_sequence_floor: u64,
    last_event_serial: Option<X11EventSerial>,
    error_traps: Vec<error_trap::TrapRecord>,
    error_trap_processed: u64,
    error_trap_barrier: bool,
    windows: BTreeSet<u32>,
    pending_creates: BTreeMap<u16, u32>,
    image_formats: BTreeMap<u32, ImageTargetFormat>,
    visual_colormaps: BTreeMap<(u32, u32), u32>,
    pending_colormaps: BTreeMap<u16, (u32, u32)>,
    graphics_contexts: BTreeSet<u32>,
    pending_graphics_contexts: BTreeMap<u16, u32>,
    atoms: BTreeMap<X11AtomName, X11Atom>,
    screen_icc_observer: Option<ScreenIccObserver>,
    output_watch: Option<outputs::OutputWatchState>,
    scale_policy: Option<scale_policy::PolicyOwner>,
    class_frozen: BTreeSet<u32>,
    composites: BTreeMap<u32, composite::CompositeRecord>,
    drag_grab: Option<drag_grab::DragGrabRecord>,
    input_negotiation: Option<input::InputNegotiation>,
    cursors: Vec<cursor::X11CursorLease>,
    cursor_policy: cursor::X11CursorPolicy,
    xkb_event_base: Option<u8>,
    xfixes_event_base: Option<u8>,
    wm_protocols: BTreeMap<u32, WmProtocolState>,
    protocol_epochs: VecDeque<X11ProtocolEpoch>,
    present_opcode: Option<u8>,
    dri3_negotiation: Option<(u8, X11GpuProtocolVersion)>,
    present_selections: Vec<X11PresentSelection>,
    #[cfg(target_os = "linux")]
    dri3_pixmaps: Vec<X11Dri3Pixmap>,
    queued: VecDeque<DeferredMessage>,
    incoming: Vec<u8>,
}

/// Cached image format of an owned window, qualified by its root and depth.
#[derive(Clone, Copy)]
struct ImageTargetFormat {
    format: X11ImageFormat,
    root: u32,
    depth: u8,
}

impl X11Connection {
    /// Connect explicitly to a filesystem Unix socket and negotiate protocol 11.0.
    /// No authentication fallback, environment lookup or connection occurs until called.
    pub fn connect(
        display: X11Display,
        cookie: Option<&X11Cookie>,
        timeout: Duration,
    ) -> Result<Self, X11Error> {
        Self::from_stream(
            UnixStream::connect(display.socket_path())?,
            display.screen,
            cookie,
            timeout,
        )
    }

    /// Negotiate over an explicit connected socket. Timeout must be nonzero and at most sixty
    /// seconds; the setup/reply format is validated.
    pub fn from_stream(
        mut stream: UnixStream,
        screen: u16,
        cookie: Option<&X11Cookie>,
        timeout: Duration,
    ) -> Result<Self, X11Error> {
        if timeout.is_zero() || timeout > MAX_X11_IO_TIMEOUT {
            return Err(X11Error::Invalid("socket timeout"));
        }
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        let name = if cookie.is_some() {
            COOKIE_PROTOCOL
        } else {
            &[]
        };
        let mut request = vec![LITTLE_ENDIAN_MARKER, 0];
        put_u16(&mut request, PROTOCOL_MAJOR);
        put_u16(&mut request, PROTOCOL_MINOR);
        put_u16(&mut request, name.len() as u16);
        put_u16(&mut request, cookie.map_or(0, |_| COOKIE_BYTES as u16));
        put_u16(&mut request, 0);
        request.extend(name);
        pad(&mut request);
        if let Some(cookie) = cookie {
            request.extend(cookie.bytes);
        }
        pad(&mut request);
        let sent = stream.write_all(&request);
        request.fill(0);
        sent?;
        let mut prefix = [0u8; SERVER_PREFIX_BYTES];
        stream.read_exact(&mut prefix)?;
        let mut header = Cursor::new(&prefix);
        let status = header.u8()?;
        header.skip(1)?;
        let major = header.u16()?;
        let minor = header.u16()?;
        let mut body = vec![0; usize::from(header.u16()?) * WORD_BYTES];
        stream.read_exact(&mut body)?;
        if status != 1 {
            return Err(X11Error::SetupRejected(status));
        }
        if major != PROTOCOL_MAJOR || minor != PROTOCOL_MINOR {
            return Err(X11Error::Unsupported(
                "server protocol version or byte order",
            ));
        }
        let setup = parse_setup(&body)?;
        if usize::from(screen) >= setup.screens.len() {
            return Err(X11Error::ScreenUnavailable);
        }
        let next_resource = if setup.resource_id_base == 0 { 1 } else { 0 };
        Ok(Self {
            stream: Some(stream),
            owner: OwnerId::new(),
            setup,
            screen: usize::from(screen),
            next_resource,
            sequence: 0,
            server_sequence_floor: 0,
            last_event_serial: None,
            error_traps: Vec::new(),
            error_trap_processed: 0,
            error_trap_barrier: false,
            windows: BTreeSet::new(),
            pending_creates: BTreeMap::new(),
            image_formats: BTreeMap::new(),
            visual_colormaps: BTreeMap::new(),
            pending_colormaps: BTreeMap::new(),
            graphics_contexts: BTreeSet::new(),
            pending_graphics_contexts: BTreeMap::new(),
            atoms: BTreeMap::new(),
            screen_icc_observer: None,
            output_watch: None,
            scale_policy: None,
            class_frozen: BTreeSet::new(),
            composites: BTreeMap::new(),
            drag_grab: None,
            input_negotiation: None,
            cursors: Vec::new(),
            cursor_policy: cursor::X11CursorPolicy::default(),
            xkb_event_base: None,
            xfixes_event_base: None,
            wm_protocols: BTreeMap::new(),
            protocol_epochs: VecDeque::new(),
            present_opcode: None,
            dri3_negotiation: None,
            present_selections: Vec::new(),
            #[cfg(target_os = "linux")]
            dri3_pixmaps: Vec::new(),
            queued: VecDeque::new(),
            incoming: Vec::new(),
        })
    }

    /// Return validated server setup; no mutable access to resource-allocation policy is exposed.
    pub const fn setup(&self) -> &X11Setup {
        &self.setup
    }

    /// Return the selected root screen and its visual metadata.
    pub fn screen(&self) -> X11Screen {
        self.setup.screens[self.screen]
    }

    fn root_peer(&self) -> X11PeerWindow {
        X11PeerWindow {
            owner: self.owner,
            id: self.screen().root,
        }
    }

    fn setup_root_screen(&self, root: u32) -> Option<(usize, X11Screen)> {
        self.setup
            .screens
            .iter()
            .position(|screen| screen.root == root)
            .map(|index| (index, self.setup.screens[index]))
    }

    /// Exact setup visual of a drawable, from its attributes and geometry.
    fn drawable_visual(
        &mut self,
        window: X11PeerWindow,
    ) -> Result<(X11WindowAttributes, X11GeometryObservation, X11Visual), X11Error> {
        let attributes = self.query_window_attributes(window)?;
        let geometry = self.query_window_geometry(window)?;
        let (index, _) = self
            .setup_root_screen(geometry.root.id)
            .ok_or(X11Error::Unsupported("drawable screen root"))?;
        let visual = self.setup.screen_metadata[index]
            .visuals
            .iter()
            .copied()
            .find(|visual| visual.id == attributes.visual_id && visual.depth == geometry.depth)
            .ok_or(X11Error::Unsupported("drawable visual description"))?;
        Ok((attributes, geometry, visual))
    }

    /// Send creation of an unmapped root child with zero border. The handle proves a sent request,
    /// not acceptance; a decoded rejection invalidates it.
    pub fn create_window(
        &mut self,
        geometry: X11WindowGeometry,
        events: X11EventMask,
    ) -> Result<(X11Window, X11Request), X11Error> {
        self.create_owned_window(self.screen().root, geometry, events, false, false, None)
    }

    /// Create an unmapped root-child InputOutput window with explicit bypass policy; only setup
    /// roots are accepted, with depth/visual from that root screen.
    pub fn create_output_window(
        &mut self,
        parent: X11PeerWindow,
        geometry: X11WindowGeometry,
        events: X11EventMask,
        override_redirect: bool,
    ) -> Result<(X11Window, X11Request, X11Screen), X11Error> {
        self.check_peer(parent)?;
        let (_, screen) = self
            .setup_root_screen(parent.id)
            .ok_or(X11Error::Unsupported(
                "InputOutput creation requires a setup root",
            ))?;
        let (window, request) =
            self.create_owned_window(parent.id, geometry, events, false, override_redirect, None)?;
        Ok((window, request, screen))
    }

    /// Root-child visual selection accepts exact setup visuals. Shared nondefault colormaps are
    /// cached for the connection lifetime (GTK3.24.52), not leaked per window.
    pub fn create_output_window_with_visual(
        &mut self,
        parent: X11PeerWindow,
        geometry: X11WindowGeometry,
        events: X11EventMask,
        visual: X11Visual,
        override_redirect: bool,
    ) -> Result<(X11Window, X11Request, X11Screen), X11Error> {
        self.check_peer(parent)?;
        geometry.validate()?;
        // A foreign parent (an XEMBED socket of another client) is on the screen offering the
        // visual, as GDK creates a plug inside its socket.
        let (index, screen) = self
            .setup_root_screen(parent.id)
            .or_else(|| self.visual_screen(visual))
            .ok_or(X11Error::Unsupported(
                "visual output requires a screen visual",
            ))?;
        if !self.setup.screen_metadata[index].visuals.contains(&visual) {
            return Err(X11Error::Invalid("output visual not on selected screen"));
        }
        let key = (screen.root, visual.id);
        let colormap = if visual == screen.visual {
            screen.default_colormap
        } else if let Some(colormap) = self.visual_colormaps.get(&key) {
            *colormap
        } else {
            let id = self.allocate_resource()?;
            let mut bytes = request(
                OPCODE_CREATE_COLORMAP,
                COLORMAP_ALLOC_NONE,
                CREATE_COLORMAP_BYTES,
            );
            put_u32(&mut bytes, id);
            put_u32(&mut bytes, screen.root);
            put_u32(&mut bytes, visual.id);
            let create = self.send(&bytes)?;
            self.visual_colormaps.insert(key, id);
            self.pending_colormaps.insert(create.sequence as u16, key);
            id
        };
        let (window, request) = self.create_owned_window(
            parent.id,
            geometry,
            events,
            false,
            override_redirect,
            Some((visual, colormap)),
        )?;
        Ok((window, request, screen))
    }

    fn visual_screen(&self, visual: X11Visual) -> Option<(usize, X11Screen)> {
        let index = self
            .setup
            .screen_metadata
            .iter()
            .position(|metadata| metadata.visuals.contains(&visual))?;
        Some((index, *self.setup.screens.get(index)?))
    }

    /// An unmapped InputOutput child inherits its owned parent's depth, visual
    /// and colormap. No background pixel, override bypass or WM policy is added.
    pub fn create_child_output_window(
        &mut self,
        parent: X11Window,
        geometry: X11WindowGeometry,
        events: X11EventMask,
    ) -> Result<(X11Window, X11Request), X11Error> {
        self.check_window(parent)?;
        self.create_owned_window(parent.id(), geometry, events, false, false, None)
    }

    pub fn create_child_input_window(
        &mut self,
        parent: X11Window,
        geometry: X11WindowGeometry,
        events: X11EventMask,
    ) -> Result<(X11Window, X11Request), X11Error> {
        self.check_window(parent)?;
        self.create_owned_window(parent.id(), geometry, events, true, false, None)
    }

    pub fn create_input_window_with_policy(
        &mut self,
        parent: X11PeerWindow,
        geometry: X11WindowGeometry,
        events: X11EventMask,
        override_redirect: bool,
    ) -> Result<(X11Window, X11Request), X11Error> {
        self.check_peer(parent)?;
        self.create_owned_window(parent.id, geometry, events, true, override_redirect, None)
    }

    fn create_owned_window(
        &mut self,
        parent: u32,
        geometry: X11WindowGeometry,
        events: X11EventMask,
        input_only: bool,
        override_redirect: bool,
        visual: Option<(X11Visual, u32)>,
    ) -> Result<(X11Window, X11Request), X11Error> {
        geometry.validate()?;
        let screen = if input_only {
            None
        } else {
            self.setup_root_screen(parent).map(|(_, screen)| screen)
        };
        if !input_only && screen.is_none() && visual.is_none() && !self.windows.contains(&parent) {
            return Err(X11Error::Unsupported(
                "InputOutput creation requires a setup root or owned parent",
            ));
        }
        let bypass = input_only || override_redirect;
        let mut attributes = ATTRIBUTE_EVENT_MASK;
        if visual.is_some() {
            attributes |= ATTRIBUTE_COLORMAP | ATTRIBUTE_BORDER_PIXEL;
        }
        if screen.is_some() {
            attributes |= ATTRIBUTE_BACKGROUND_PIXEL;
        }
        if bypass {
            attributes |= CORE_OVERRIDE_REDIRECT_MASK;
        }
        let (depth, visual_id) = match (visual, screen) {
            (Some((visual, _)), _) => (visual.depth, visual.id),
            (None, Some(screen)) => (screen.visual.depth, screen.visual.id),
            (None, None) => (CORE_COPY_FROM_PARENT as u8, CORE_COPY_FROM_PARENT),
        };
        let id = self.allocate_resource()?;
        let mut bytes = request(
            OPCODE_CREATE_WINDOW,
            depth,
            CREATE_WINDOW_HEADER_BYTES + attributes.count_ones() as usize * WORD_BYTES,
        );
        put_u32(&mut bytes, id);
        put_u32(&mut bytes, parent);
        put_u16(&mut bytes, geometry.x as u16);
        put_u16(&mut bytes, geometry.y as u16);
        put_u16(&mut bytes, geometry.width);
        put_u16(&mut bytes, geometry.height);
        put_u16(&mut bytes, 0);
        put_u16(
            &mut bytes,
            if input_only {
                CORE_INPUT_ONLY_CLASS
            } else {
                INPUT_OUTPUT_CLASS
            },
        );
        put_u32(&mut bytes, visual_id);
        put_u32(&mut bytes, attributes);
        // Values follow the attribute mask bit order.
        if let Some(screen) = screen {
            put_u32(
                &mut bytes,
                if visual.is_some() {
                    0
                } else {
                    screen.black_pixel
                },
            );
        }
        if visual.is_some() {
            put_u32(&mut bytes, 0);
        }
        if bypass {
            put_u32(&mut bytes, u32::from(override_redirect));
        }
        put_u32(&mut bytes, events.bits());
        if let Some((_, colormap)) = visual {
            put_u32(&mut bytes, colormap);
        }
        let token = self.send(&bytes)?;
        self.windows.insert(id);
        self.pending_creates.insert(token.sequence as u16, id);
        Ok((
            X11Window {
                owner: self.owner,
                id,
            },
            token,
        ))
    }

    /// Send a map request; a window manager can defer or redirect mapping, so wait for MapNotify if
    /// needed.
    pub fn map_window(&mut self, window: X11Window) -> Result<X11Request, X11Error> {
        self.check_window(window)?;
        let request = self.resource_request(OPCODE_MAP_WINDOW, window.id)?;
        self.class_frozen.insert(window.id);
        Ok(request)
    }

    /// Request x/y/width/height in core physical units. Server/WM can select different geometry.
    pub fn configure_window(
        &mut self,
        window: X11Window,
        geometry: X11WindowGeometry,
    ) -> Result<X11Request, X11Error> {
        geometry.validate()?;
        let position = (geometry.x, geometry.y);
        let size = (geometry.width, geometry.height);
        self.configure_core_fields(window, Some(position), Some(size))
    }

    /// Send destruction and invalidate local token copies on a successful write.
    pub fn destroy_window(&mut self, window: X11Window) -> Result<X11Request, X11Error> {
        self.check_window(window)?;
        let token = self.resource_request(OPCODE_DESTROY_WINDOW, window.id)?;
        self.forget_window(window.id);
        Ok(token)
    }

    /// Read one queued or newly framed server message. Timeouts apply to socket I/O, not the whole
    /// message; any I/O or framing error closes the stream permanently.
    pub fn read_message(&mut self) -> Result<X11ServerMessage, X11Error> {
        self.read_observed_message()
            .map(X11ObservedMessage::into_message)
    }

    pub fn read_observed_message(&mut self) -> Result<X11ObservedMessage, X11Error> {
        if self.is_closed() {
            return Err(X11Error::Closed);
        }
        if let Some(message) = self.queued.pop_front() {
            return Ok(match message {
                DeferredMessage::Event(event) => X11ObservedMessage {
                    message: X11ServerMessage::Event(event.event),
                    event_serial: event.serial,
                },
                DeferredMessage::Error(error) => X11ObservedMessage {
                    message: X11ServerMessage::Error(error),
                    event_serial: None,
                },
            });
        }
        let message = self.read_wire_message()?;
        Ok(X11ObservedMessage {
            message,
            event_serial: self.last_event_serial.take(),
        })
    }

    /// Poll one complete packet, keeping a partial header/body on idle timeout; zero
    /// duration makes at most two nonblocking reads. Terminal failures close the connection.
    pub fn poll_message(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<X11ServerMessage>, X11Error> {
        self.poll_observed_message(timeout)
            .map(|message| message.map(X11ObservedMessage::into_message))
    }

    /// Unread input waits: deferred messages, a buffered packet or socket bytes, read nonblocking
    /// into the partial-packet buffer; a failed blocking-mode restore closes and reports true.
    pub fn has_pending_input(&mut self) -> bool {
        if !self.queued.is_empty() {
            return true;
        }
        let Ok(desired) = packet_length(&self.incoming, None) else {
            return true;
        };
        if self.incoming.len() == desired {
            return true;
        }
        let Some(stream) = self.stream.as_mut() else {
            return false;
        };
        if stream.set_nonblocking(true).is_err() {
            return false;
        }
        let mut scratch = [0u8; SERVER_PACKET_BYTES];
        let wanted = (desired - self.incoming.len()).min(scratch.len());
        let readable = match stream.read(&mut scratch[..wanted]) {
            Ok(count) => {
                self.incoming.extend_from_slice(&scratch[..count]);
                true
            }
            Err(error) => !matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ),
        };
        if stream.set_nonblocking(false).is_err() {
            self.stream = None;
            return true;
        }
        readable
    }

    pub fn poll_observed_message(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<X11ObservedMessage>, X11Error> {
        if self.is_closed() {
            return Err(X11Error::Closed);
        }
        if timeout > MAX_X11_IO_TIMEOUT {
            return Err(X11Error::Limit("poll timeout"));
        }
        if !self.queued.is_empty() {
            return self.read_observed_message().map(Some);
        }
        let result = self.read_poll_packet(timeout);
        match result {
            Ok(Some((header, additional))) => {
                let message =
                    self.apply_message_result(decode_server_packet(header, additional))?;
                Ok(Some(X11ObservedMessage {
                    message,
                    event_serial: self.last_event_serial.take(),
                }))
            }
            Ok(None) => Ok(None),
            Err(error) => self.close_with(error),
        }
    }

    /// Write core focus without waiting for acceptance; window targets must be viewable at
    /// execution. Ownership is validated first; a failed write may be partial and closes transport.
    pub fn set_input_focus(
        &mut self,
        destination: X11FocusDestination,
        revert_to: X11FocusRevert,
        time: X11FocusTime,
    ) -> Result<X11Request, X11Error> {
        let focus = match destination {
            X11FocusDestination::None => FOCUS_NONE,
            X11FocusDestination::PointerRoot => FOCUS_POINTER_ROOT,
            X11FocusDestination::Owned(window) => {
                self.check_window(window)?;
                window.id
            }
            X11FocusDestination::Peer(window) => {
                self.check_peer(window)?;
                if window.id == FOCUS_POINTER_ROOT {
                    return Err(X11Error::InvalidWindow);
                }
                window.id
            }
        };
        let mut bytes = request(
            OPCODE_SET_INPUT_FOCUS,
            revert_to.encoded(),
            SET_INPUT_FOCUS_BYTES,
        );
        put_u32(&mut bytes, focus);
        put_u32(&mut bytes, time.value());
        self.send(&bytes)
    }

    /// Query native focus. The reply orders all earlier requests, so errors read meanwhile are
    /// returned alongside the state.
    fn query_input_focus(&mut self) -> Result<(X11FocusState, X11SyncReport), X11Error> {
        let token = self.send(&request(OPCODE_GET_INPUT_FOCUS, 0, WORD_BYTES))?;
        let mut errors = Vec::new();
        let mut omitted = 0;
        let mut keep = |error, errors: &mut Vec<X11RequestError>| {
            if errors.len() < MAX_X11_BARRIER_ERRORS {
                errors.push(error);
            } else {
                omitted += 1;
            }
        };
        for message in std::mem::take(&mut self.queued) {
            match message {
                DeferredMessage::Error(error) => keep(error, &mut errors),
                event => self.queued.push_back(event),
            }
        }
        loop {
            match self.read_wire_message()? {
                X11ServerMessage::Reply(reply) => {
                    if reply.sequence != token.sequence as u16
                        || reply.header[0] != REPLY_TYPE
                        || !reply.additional.is_empty()
                    {
                        return self.close_with(X11Error::Invalid("unexpected input focus reply"));
                    }
                    let revert_to = match X11FocusRevert::decoded(reply.header[FOCUS_REVERT_OFFSET])
                    {
                        Ok(value) => value,
                        Err(error) => return self.close_with(error),
                    };
                    let mut fields = Cursor::new(&reply.header);
                    fields.skip(FOCUS_WINDOW_OFFSET)?;
                    let focus = match fields.u32()? {
                        FOCUS_NONE => X11ObservedFocus::None,
                        FOCUS_POINTER_ROOT => X11ObservedFocus::PointerRoot,
                        id => X11ObservedFocus::Window(self.peer_window(id)?),
                    };
                    self.server_sequence_floor = self.server_sequence_floor.max(token.sequence);
                    self.pending_creates.clear();
                    self.pending_graphics_contexts.clear();
                    self.pending_colormaps.clear();
                    self.protocol_epochs.clear();
                    let barrier = X11SyncReport {
                        request: token,
                        errors,
                        omitted,
                    };
                    return Ok((X11FocusState { focus, revert_to }, barrier));
                }
                X11ServerMessage::Error(error) if error.is_for(token) => {
                    return self.close_with(X11Error::ServerRequest(error));
                }
                X11ServerMessage::Error(error) => keep(error, &mut errors),
                X11ServerMessage::Event(event) => self.defer_event(event),
            }
        }
    }

    /// Query the native focus state; errors observed meanwhile are dropped.
    pub fn get_input_focus(&mut self) -> Result<X11FocusState, X11Error> {
        Ok(self.query_input_focus()?.0)
    }

    /// Await GetInputFocus ordering: prior requests were processed. Errors seen during the
    /// query are returned with the barrier.
    pub fn synchronize(&mut self) -> Result<X11SyncReport, X11Error> {
        let previous = std::mem::replace(&mut self.error_trap_barrier, true);
        let observation = self.query_input_focus();
        self.error_trap_barrier = previous;
        Ok(observation?.1)
    }

    /// Synchronize and turn a server rejection of one of the requests into an error.
    fn confirm(&mut self, requests: &[X11Request]) -> Result<(), X11Error> {
        let barrier = self.synchronize()?;
        match barrier
            .errors
            .into_iter()
            .find(|error| requests.iter().any(|request| error.is_for(*request)))
        {
            Some(error) => Err(X11Error::ServerRequest(error)),
            None => Ok(()),
        }
    }

    pub fn request_serial_snapshot(&self) -> Result<X11RequestSerial, X11Error> {
        if self.is_closed() {
            return Err(X11Error::Closed);
        }
        Ok(X11RequestSerial {
            owner: self.owner,
            next: self.sequence + 1,
        })
    }

    /// Whether a framing/I/O failure has permanently closed this stream.
    pub fn is_closed(&self) -> bool {
        self.stream.is_none()
    }

    /// Inspect the selected root visual's supported core image format.
    /// Does not send requests or infer a monitor color profile.
    pub fn image_format(&self) -> Result<X11ImageFormat, X11Error> {
        if self.stream.is_none() {
            return Err(X11Error::Closed);
        }
        X11ImageFormat::select(&self.setup, self.screen())
    }

    fn image_target_format(
        &mut self,
        window: X11PeerWindow,
    ) -> Result<ImageTargetFormat, X11Error> {
        self.check_peer(window)?;
        let owned = self.windows.contains(&window.id);
        if let Some(cached) = self.image_formats.get(&window.id).filter(|_| owned) {
            return Ok(*cached);
        }
        let (attributes, geometry, visual) = self.drawable_visual(window)?;
        if attributes.input_only {
            return Err(X11Error::Unsupported("InputOnly image target"));
        }
        let target = ImageTargetFormat {
            format: X11ImageFormat::select_visual(&self.setup, visual)?,
            root: geometry.root.id,
            depth: geometry.depth,
        };
        if owned {
            self.image_formats.insert(window.id, target);
        }
        Ok(target)
    }

    /// Read one bounded actual-visual rectangle from the server; no partial image escapes.
    pub fn read_image(
        &mut self,
        window: X11PeerWindow,
        rectangle: X11WindowGeometry,
    ) -> Result<CpuSurface, X11ImageReadbackError> {
        let format = self.image_target_format(window)?.format;
        let maximum = format.readback_bytes(rectangle.width, rectangle.height)?;
        let request = self.send(&pixel::readback_request(window, rectangle))?;
        let reply = self.await_reply_with_limit(request, None, maximum)?;
        format.decode_reply(rectangle.width, rectangle.height, &reply)
    }

    /// Create a Copy GC qualified by the drawable screen and depth; resources outlive the window.
    /// Create rejection still invalidates the token.
    pub fn create_graphics_context(
        &mut self,
        window: X11Window,
    ) -> Result<(X11GraphicsContext, X11Request), X11Error> {
        self.check_window(window)?;
        let target = self.image_target_format(self.peer_window(window.id)?)?;
        let id = self.allocate_resource()?;
        let mut bytes = request(OPCODE_CREATE_GC, 0, CREATE_GC_BYTES);
        put_u32(&mut bytes, id);
        put_u32(&mut bytes, window.id);
        put_u32(
            &mut bytes,
            GC_FUNCTION | GC_PLANE_MASK | GC_GRAPHICS_EXPOSURES,
        );
        put_u32(&mut bytes, GC_COPY);
        put_u32(&mut bytes, ((1u64 << target.depth) - 1) as u32);
        put_u32(&mut bytes, 0);
        let token = self.send(&bytes)?;
        self.graphics_contexts.insert(id);
        self.pending_graphics_contexts
            .insert(token.sequence as u16, id);
        let context = X11GraphicsContext {
            owner: self.owner,
            id,
            root: target.root,
            depth: target.depth,
        };
        Ok((context, token))
    }

    /// Send FreeGC and invalidate local token copies after the complete write.
    pub fn free_graphics_context(
        &mut self,
        context: X11GraphicsContext,
    ) -> Result<X11Request, X11Error> {
        self.check_graphics_context(context)?;
        let request = self.resource_request(OPCODE_FREE_GC, context.id)?;
        self.graphics_contexts.remove(&context.id);
        Ok(request)
    }

    /// Upload row-major ZPixmap tiles; returns the last PutImage request. A failed write may leave
    /// earlier tiles drawn.
    pub fn upload_surface(
        &mut self,
        window: X11Window,
        context: X11GraphicsContext,
        surface: &CpuSurface,
        position: X11ImagePosition,
    ) -> Result<Option<X11Request>, X11Error> {
        let progress = self.upload_surface_reported(window, context, surface, position);
        match progress.failure {
            Some(failure) => Err(failure.error),
            None => Ok(progress.last),
        }
    }

    /// Upload like upload_surface but report the plan and exact progress of fully written tiles.
    /// A write failure may leave a partial tile on the wire and closes transport.
    pub fn upload_surface_reported(
        &mut self,
        window: X11Window,
        context: X11GraphicsContext,
        surface: &CpuSurface,
        position: X11ImagePosition,
    ) -> X11ImageUploadProgress {
        let mut progress = X11ImageUploadProgress::default();
        let plan = match self.upload_plan(window, context, surface, position) {
            Ok(plan) => plan,
            Err(error) => {
                progress.failure = Some(X11ReportFailure::new(X11ReportStage::Validation, error));
                return progress;
            }
        };
        progress.planned_requests = plan.requests;
        let mut scratch = Vec::with_capacity(plan.maximum_request_bytes);
        for index in 0..plan.requests {
            let tile = plan.tile(index);
            plan.encode(&mut scratch, surface, window.id, context.id, &tile);
            match self.send(&scratch) {
                Ok(request) => progress.record(request, &tile, scratch.len()),
                Err(error) => {
                    progress.failure = Some(X11ReportFailure::new(X11ReportStage::Write, error));
                    break;
                }
            }
        }
        progress
    }

    fn upload_plan(
        &mut self,
        window: X11Window,
        context: X11GraphicsContext,
        surface: &CpuSurface,
        position: X11ImagePosition,
    ) -> Result<ImagePlan, X11Error> {
        self.check_window(window)?;
        self.check_graphics_context(context)?;
        let target = self.image_target_format(self.peer_window(window.id)?)?;
        if context.root != target.root || context.depth != target.depth {
            return Err(X11Error::InvalidGraphicsContext);
        }
        ImagePlan::new(
            target.format,
            surface,
            position,
            self.setup.maximum_request_words,
        )
    }

    fn check_graphics_context(&self, context: X11GraphicsContext) -> Result<(), X11Error> {
        if self.stream.is_none() {
            return Err(X11Error::Closed);
        }
        if context.owner != self.owner || !self.graphics_contexts.contains(&context.id) {
            return Err(X11Error::InvalidGraphicsContext);
        }
        Ok(())
    }

    /// Resolve a name by exact reply sequence; nonzero atoms are cached. Only-if-exists misses
    /// give an uncached None.
    pub fn intern_atom(
        &mut self,
        name: &X11AtomName,
        only_if_exists: bool,
    ) -> Result<Option<X11Atom>, X11Error> {
        if self.stream.is_none() {
            return Err(X11Error::Closed);
        }
        if let Some(atom) = self.atoms.get(name) {
            return Ok(Some(*atom));
        }
        let length = INTERN_ATOM_FIXED_BYTES + name.bytes.len() + padding(name.bytes.len());
        let mut bytes = request(OPCODE_INTERN_ATOM, u8::from(only_if_exists), length);
        put_u16(&mut bytes, name.bytes.len() as u16);
        put_u16(&mut bytes, 0);
        bytes.extend(&name.bytes);
        pad(&mut bytes);
        let token = self.send(&bytes)?;
        let reply = self.await_core_reply(token)?;
        if !reply.additional.is_empty() {
            return self.close_with(X11Error::Invalid("unexpected atom reply"));
        }
        let mut fields = Cursor::new(&reply.header);
        fields.skip(ATOM_REPLY_VALUE_OFFSET)?;
        let id = fields.u32()?;
        if id == 0 {
            if !only_if_exists {
                return self.close_with(X11Error::Invalid("zero created atom"));
            }
            return Ok(None);
        }
        let atom = self.predefined(id);
        self.atoms.insert(name.clone(), atom);
        Ok(Some(atom))
    }

    pub fn get_atom_name(&mut self, atom: X11Atom) -> Result<X11AtomName, X11Error> {
        self.check_atom(atom)?;
        if let Some((name, _)) = self.atoms.iter().find(|(_, known)| **known == atom) {
            return Ok(name.clone());
        }
        let mut bytes = request(OPCODE_GET_ATOM_NAME, 0, RESOURCE_REQUEST_BYTES);
        put_u32(&mut bytes, atom.id);
        let token = self.send(&bytes)?;
        let reply = self.await_core_reply(token)?;
        let offset = ATOM_NAME_REPLY_LENGTH_OFFSET;
        let length = usize::from(u16::from_le_bytes([
            reply.header[offset],
            reply.header[offset + 1],
        ]));
        if length == 0 || reply.additional.len() != length + padding(length) {
            return self.close_with(X11Error::Invalid("atom name reply length"));
        }
        X11AtomName::new(reply.additional[..length].to_vec())
    }

    /// Read _ICC_PROFILE from the selected setup root, never an inferred monitor. Only complete
    /// CARDINAL/8 reaches the parser; empty data is a parser refusal. Use a worker.
    pub fn read_screen_icc_profile(&mut self) -> Result<X11ScreenIccState, X11Error> {
        Ok(self.read_screen_icc()?.1)
    }

    fn read_screen_icc(&mut self) -> Result<(Option<X11Atom>, X11ScreenIccState), X11Error> {
        let name = X11AtomName::new(SCREEN_ICC_PROPERTY_NAME.to_vec())?;
        let Some(atom) = self.intern_atom(&name, true)? else {
            return Ok((None, X11ScreenIccState::Absent));
        };
        let length = (MAX_X11_PROPERTY_BYTES / WORD_BYTES) as u32;
        let property = self.get_property(self.root_peer(), atom, None, 0, length, false)?;
        let state = if property.property_type.is_none() {
            X11ScreenIccState::Absent
        } else if property.property_type != Some(self.predefined(PREDEFINED_CARDINAL))
            || property.format != PROPERTY_FORMAT_BYTES
        {
            X11ScreenIccState::UnsupportedProperty
        } else if property.bytes_after != 0 {
            X11ScreenIccState::Incomplete
        } else {
            let data = property
                .data
                .ok_or(X11Error::Invalid("ICC property data absent"))?;
            match IccProfile::parse(data.encoded()) {
                Ok(profile) => X11ScreenIccState::Parsed(Arc::new(profile)),
                Err(source) => X11ScreenIccState::ProfileRejected(source),
            }
        };
        Ok((Some(atom), state))
    }

    /// Discover the selected root profile, then add property interests on that root while
    /// preserving existing ones. No subscription is made when the ICC atom does not exist.
    pub fn subscribe_screen_icc_profile(
        &mut self,
    ) -> Result<(X11ScreenIccState, Option<X11ScreenIccSubscription>), X11Error> {
        if self.screen_icc_observer.is_some() {
            return Err(X11Error::Invalid("ICC root already subscribed"));
        }
        let root = self.root_peer();
        let (atom, state) = self.read_screen_icc()?;
        let Some(atom) = atom else {
            return Ok((state, None));
        };
        let previous = self.get_peer_event_mask(root)?.events;
        let installed = X11EventMask(previous.0 | X11EventMask::PROPERTY_CHANGED.0);
        if installed != previous {
            let write = self.set_peer_event_mask(root, installed)?;
            self.confirm(&[write])?;
        }
        let token = X11ScreenIccSubscription { root, atom };
        self.screen_icc_observer = Some(ScreenIccObserver {
            token,
            previous,
            installed,
        });
        Ok((state, Some(token)))
    }

    /// Restore the prior root mask only if the current one still equals the installed mask,
    /// then retire the subscription.
    pub fn unsubscribe_screen_icc_profile(
        &mut self,
        subscription: X11ScreenIccSubscription,
    ) -> Result<(), X11Error> {
        let observer = self
            .screen_icc_observer
            .as_ref()
            .filter(|observer| observer.token == subscription)
            .ok_or(X11Error::Invalid(
                "foreign or retired ICC root subscription",
            ))?;
        let (previous, installed) = (observer.previous, observer.installed);
        let current = self.get_peer_event_mask(subscription.root)?.events;
        if current == installed && previous != installed {
            let write = self.set_peer_event_mask(subscription.root, previous)?;
            self.confirm(&[write])?;
        }
        self.screen_icc_observer = None;
        Ok(())
    }

    pub fn current_screen_icc_subscription(&self) -> Option<X11ScreenIccSubscription> {
        self.screen_icc_observer
            .as_ref()
            .map(|observer| observer.token)
    }

    /// Whether a caller-pumped event is a genuine change of the subscribed root profile.
    pub fn observe_screen_icc_event(
        &self,
        subscription: X11ScreenIccSubscription,
        event: &X11Event,
    ) -> bool {
        let active = self.stream.is_some()
            && self
                .screen_icc_observer
                .as_ref()
                .is_some_and(|observer| observer.token == subscription);
        active
            && !event.synthetic
            && matches!(&event.kind, X11EventKind::PropertyChanged { window, atom, .. }
                if *window == subscription.root.id && *atom == subscription.atom.id)
    }
    /// Discover one named GPU protocol and negotiate its version; None means the extension is
    /// absent. Unsupported offers reject before I/O; malformed replies close the connection.
    pub fn query_gpu_protocol(
        &mut self,
        protocol: X11GpuProtocol,
        offered: X11GpuProtocolVersion,
    ) -> Result<Option<X11GpuProtocolVersion>, X11Error> {
        let report = self.query_gpu_protocol_reported(protocol, offered);
        match report.failure {
            Some(failure) => Err(failure.error),
            None => Ok(report.negotiated),
        }
    }

    /// Query DRI3 1.2+ modifier lists for an owned window and setup-advertised depth/bpp pair.
    /// Malformed counts close transport; over-long lists refuse and leave it open. No import.
    pub fn query_dri3_modifiers(
        &mut self,
        window: X11Window,
        depth: u8,
        bits_per_pixel: u8,
    ) -> Result<X11Dri3Modifiers, X11Error> {
        let report = self.query_dri3_modifiers_reported(window, depth, bits_per_pixel);
        match (report.modifiers, report.failure) {
            (_, Some(failure)) => Err(failure.error),
            (Some(modifiers), None) => Ok(modifiers),
            (None, None) => Err(X11Error::Invalid("DRI3 modifier report")),
        }
    }

    fn dri3_opcode(&self) -> Result<u8, X11Error> {
        let (opcode, version) = self.dri3_negotiation.ok_or(X11Error::Unsupported(
            "DRI3 not negotiated on this connection",
        ))?;
        if version.minor < DRI3_MODIFIERS_MINIMUM_MINOR {
            return Err(X11Error::Unsupported("DRI3 requires version 1.2"));
        }
        Ok(opcode)
    }
    #[cfg(target_os = "linux")]
    fn dri3_frame_format(&self) -> Result<VulkanDmaBufFormat, X11Error> {
        if !cfg!(all(target_arch = "x86_64", target_pointer_width = "64")) {
            return Err(X11Error::Unsupported(
                "DRI3 descriptor transfer requires Linux x86-64 LP64",
            ));
        }
        let visual = self.screen().visual;
        if visual.class != DRI3_TRUE_COLOR_CLASS
            || !matches!(visual.depth, DRI3_COLOR_DEPTH | DRI3_PIXEL_BITS)
            || visual.green_mask != DRI3_GREEN_COLOR_MASK
            || !self.setup.formats.iter().any(|format| {
                format.depth == visual.depth && format.bits_per_pixel == DRI3_PIXEL_BITS
            })
        {
            return Err(X11Error::Unsupported(
                "DRI3 root visual requires supported 32-bit TrueColor storage",
            ));
        }
        match (visual.red_mask, visual.blue_mask) {
            (DRI3_HIGH_COLOR_MASK, DRI3_LOW_COLOR_MASK) => Ok(VulkanDmaBufFormat::Bgra8888),
            (DRI3_LOW_COLOR_MASK, DRI3_HIGH_COLOR_MASK) => Ok(VulkanDmaBufFormat::Rgba8888),
            _ => Err(X11Error::Unsupported(
                "DRI3 root color masks lack an exact RGBA/BGRA representation",
            )),
        }
    }

    /// Negotiate DRI3 1.2 and Present 1.0, then select Complete/Idle interests, confirmed by a
    /// core barrier. Dropping the target never deselects.
    #[cfg(target_os = "linux")]
    pub fn prepare_dri3_output(
        &mut self,
        window: X11Window,
    ) -> Result<X11Dri3OutputTarget, X11Error> {
        self.check_window(window)?;
        let format = self.dri3_frame_format()?;
        let dri3 = X11GpuProtocolVersion {
            major: GPU_PROTOCOL_MAJOR_VERSION,
            minor: DRI3_MODIFIERS_MINIMUM_MINOR,
        };
        self.query_gpu_protocol(X11GpuProtocol::Dri3, dri3)?;
        self.dri3_opcode()?;
        let present = X11GpuProtocolVersion {
            major: GPU_PROTOCOL_MAJOR_VERSION,
            minor: 0,
        };
        if self
            .query_gpu_protocol(X11GpuProtocol::Present, present)?
            .is_none()
        {
            return Err(X11Error::Unsupported("Present absent on this connection"));
        }
        let selection = self.select_present_events(
            window,
            X11PresentEventMask::COMPLETE.union(X11PresentEventMask::IDLE),
        )?;
        if let Err(error) = self.confirm(&[selection.request]) {
            self.present_selections
                .retain(|current| *current != selection);
            return Err(error);
        }
        Ok(X11Dri3OutputTarget { selection, format })
    }

    /// Import a completed GPU frame via DRI3 1.2+ PixmapFromBuffers (Linux x86-64, opaque linear
    /// RGBA/BGRA), confirmed by a core barrier. Blocking work belongs on X11Worker.
    #[cfg(target_os = "linux")]
    pub fn import_dri3_frame(
        &mut self,
        window: X11Window,
        frame: &VulkanDmaBufFrame,
    ) -> Result<X11Dri3Pixmap, X11Error> {
        self.check_window(window)?;
        let expected_format = self.dri3_frame_format()?;
        let opcode = self.dri3_opcode()?;
        let layout = frame.layout();
        let visual = self.screen().visual;
        let fourcc = match expected_format {
            VulkanDmaBufFormat::Rgba8888 => VULKAN_DMA_BUF_ABGR8888,
            VulkanDmaBufFormat::Bgra8888 => VULKAN_DMA_BUF_ARGB8888,
        };
        if frame.format() != expected_format
            || layout.drm_fourcc != fourcc
            || layout.modifier != VULKAN_DMA_BUF_LINEAR_MODIFIER
        {
            return Err(X11Error::Unsupported(
                "DRI3 frame encoding and root visual do not match",
            ));
        }
        let width =
            u16::try_from(layout.dimensions.width()).map_err(|_| X11Error::Limit("DRI3 width"))?;
        let height = u16::try_from(layout.dimensions.height())
            .map_err(|_| X11Error::Limit("DRI3 height"))?;
        let stride = u32::try_from(layout.row_pitch).map_err(|_| X11Error::Limit("DRI3 stride"))?;
        let offset = u32::try_from(layout.offset).map_err(|_| X11Error::Limit("DRI3 offset"))?;
        let row_bytes = u64::from(width) * DRI3_PIXEL_BYTES;
        let used_bytes = layout
            .row_pitch
            .checked_mul(u64::from(height).saturating_sub(1))
            .and_then(|prefix| prefix.checked_add(row_bytes));
        if width == 0
            || height == 0
            || layout.row_pitch < row_bytes
            || used_bytes.is_none_or(|used| used > layout.plane_bytes)
            || layout
                .offset
                .checked_add(layout.plane_bytes)
                .is_none_or(|end| end > layout.allocation_bytes)
        {
            return Err(X11Error::Invalid(
                "DRI3 frame exceeds its actual image allocation",
            ));
        }
        let modifiers = self.query_dri3_modifiers(window, visual.depth, DRI3_PIXEL_BITS)?;
        if !modifiers.window.contains(&layout.modifier)
            && !modifiers.screen.contains(&layout.modifier)
        {
            return Err(X11Error::Unsupported(
                "actual DMA_BUF modifier absent from target advertisements",
            ));
        }
        let id = self.allocate_resource()?;
        let mut bytes = request(
            opcode,
            DRI3_PIXMAP_FROM_BUFFERS_OPCODE,
            DRI3_PIXMAP_FROM_BUFFERS_BYTES,
        );
        put_u32(&mut bytes, id);
        put_u32(&mut bytes, window.id);
        bytes.extend([1, 0, 0, 0]);
        put_u16(&mut bytes, width);
        put_u16(&mut bytes, height);
        put_u32(&mut bytes, stride);
        put_u32(&mut bytes, offset);
        bytes.resize(bytes.len() + DRI3_UNUSED_PLANES * 2 * WORD_BYTES, 0);
        bytes.extend([visual.depth, DRI3_PIXEL_BITS, 0, 0]);
        bytes.extend(layout.modifier.to_le_bytes());
        let request = self.send_descriptor_request(&bytes, frame.fd())?;
        if let Err(error) = self.confirm(&[request]) {
            // The pixmap may exist unless the server rejected it; a closed stream frees it anyway.
            let rejected = matches!(&error, X11Error::ServerRequest(e) if e.is_for(request));
            if !rejected && !self.is_closed() {
                let _ = self.resource_request(OPCODE_FREE_PIXMAP, id);
            }
            return Err(error);
        }
        let pixmap = X11Dri3Pixmap {
            owner: self.owner,
            id,
            window,
            layout,
            request,
        };
        self.dri3_pixmaps.push(pixmap);
        Ok(pixmap)
    }

    /// Send FreePixmap for an exact live imported token; retires local copies after a full write
    /// without claiming server release. Window destruction frees no pixmaps.
    #[cfg(target_os = "linux")]
    pub fn free_dri3_pixmap(&mut self, pixmap: X11Dri3Pixmap) -> Result<X11Request, X11Error> {
        self.check_pixmap(pixmap)?;
        let request = self.resource_request(OPCODE_FREE_PIXMAP, pixmap.id)?;
        self.dri3_pixmaps.retain(|slot| *slot != pixmap);
        Ok(request)
    }

    #[cfg(target_os = "linux")]
    fn check_pixmap(&self, pixmap: X11Dri3Pixmap) -> Result<(), X11Error> {
        if self.stream.is_none() {
            return Err(X11Error::Closed);
        }
        if !self.dri3_pixmaps.contains(&pixmap) {
            return Err(X11Error::InvalidPixmap);
        }
        Ok(())
    }

    /// Submit an imported pixmap at window origin; needs live Complete+Idle interests. A full
    /// write proves neither acceptance nor visibility; freeing is separate.
    #[cfg(target_os = "linux")]
    pub fn present_dri3_pixmap(
        &mut self,
        selection: X11PresentSelection,
        pixmap: X11Dri3Pixmap,
        serial: u32,
        schedule: X11PresentMscSchedule,
    ) -> Result<X11Request, X11Error> {
        self.check_present_selection(selection)?;
        if selection.window != pixmap.window {
            return Err(X11Error::Invalid(
                "Present pixmap and event selection windows differ",
            ));
        }
        if !selection
            .mask
            .contains(X11PresentEventMask::COMPLETE.union(X11PresentEventMask::IDLE))
        {
            return Err(X11Error::Invalid(
                "Present pixmap requires Complete and Idle interests",
            ));
        }
        self.check_pixmap(pixmap)?;
        let mut bytes = request(
            selection.opcode,
            PRESENT_PIXMAP_OPCODE,
            PRESENT_PIXMAP_BYTES,
        );
        put_u32(&mut bytes, selection.window.id);
        put_u32(&mut bytes, pixmap.id);
        put_u32(&mut bytes, serial);
        // Both regions, packed zero x/y offsets, CRTC, wait/idle fences, options
        // and padding use their protocol zero identities. GPU work is complete.
        bytes.resize(bytes.len() + PRESENT_PIXMAP_ZERO_FIELDS * WORD_BYTES, 0);
        schedule.encode(&mut bytes);
        self.send(&bytes)
    }

    /// Allocate one event identity and send Present SelectInput; needs Present negotiation.
    /// No frame is submitted.
    pub fn select_present_events(
        &mut self,
        window: X11Window,
        mask: X11PresentEventMask,
    ) -> Result<X11PresentSelection, X11Error> {
        self.check_window(window)?;
        if mask == X11PresentEventMask::NONE {
            return Err(X11Error::Invalid("empty initial Present interests"));
        }
        let opcode = self.present_opcode.ok_or(X11Error::Unsupported(
            "Present not negotiated on this connection",
        ))?;
        let event_id = self.allocate_resource()?;
        let request = self.present_select_input(opcode, event_id, window, mask)?;
        let selection = X11PresentSelection {
            window,
            event_id,
            opcode,
            mask,
            request,
        };
        self.present_selections.push(selection);
        Ok(selection)
    }

    fn present_select_input(
        &mut self,
        opcode: u8,
        event_id: u32,
        window: X11Window,
        mask: X11PresentEventMask,
    ) -> Result<X11Request, X11Error> {
        let mut bytes = request(
            opcode,
            PRESENT_SELECT_INPUT_OPCODE,
            PRESENT_SELECT_INPUT_BYTES,
        );
        put_u32(&mut bytes, event_id);
        put_u32(&mut bytes, window.id);
        put_u32(&mut bytes, mask.bits());
        self.send(&bytes)
    }

    /// Send zero interests for an exact active selection; a complete write releases only the local
    /// slot, and late events remain possible. No destructor sends requests.
    pub fn deselect_present_events(
        &mut self,
        selection: X11PresentSelection,
    ) -> Result<X11Request, X11Error> {
        let index = self.check_present_selection(selection)?;
        let request = self.present_select_input(
            selection.opcode,
            selection.event_id,
            selection.window,
            X11PresentEventMask::NONE,
        )?;
        self.present_selections.remove(index);
        Ok(request)
    }

    /// Request one server-counter notification without presenting; needs an active Complete
    /// interest. Serials are caller-owned and may collide.
    pub fn notify_present_msc(
        &mut self,
        selection: X11PresentSelection,
        serial: u32,
        schedule: X11PresentMscSchedule,
    ) -> Result<X11Request, X11Error> {
        self.check_present_selection(selection)?;
        if !selection.mask.contains(X11PresentEventMask::COMPLETE) {
            return Err(X11Error::Invalid("Present Complete interest required"));
        }
        let mut bytes = request(
            selection.opcode,
            PRESENT_NOTIFY_MSC_OPCODE,
            PRESENT_NOTIFY_MSC_BYTES,
        );
        put_u32(&mut bytes, selection.window.id);
        put_u32(&mut bytes, serial);
        put_u32(&mut bytes, 0);
        schedule.encode(&mut bytes);
        self.send(&bytes)
    }

    /// Query native capabilities for an owned window after Present negotiation.
    pub fn query_present_capabilities(
        &mut self,
        window: X11Window,
    ) -> Result<X11PresentCapabilities, X11Error> {
        self.check_window(window)?;
        let opcode = self.present_opcode.ok_or(X11Error::Unsupported(
            "Present not negotiated on this connection",
        ))?;
        let mut bytes = request(
            opcode,
            PRESENT_QUERY_CAPABILITIES_OPCODE,
            PRESENT_QUERY_CAPABILITIES_BYTES,
        );
        put_u32(&mut bytes, window.id);
        let token = self.send(&bytes)?;
        let reply = self.await_reply(token, Some(u16::from(PRESENT_QUERY_CAPABILITIES_OPCODE)))?;
        if !reply.additional.is_empty() {
            return self.close_with(X11Error::Invalid("Present capabilities reply length"));
        }
        let mut fields = Cursor::new(&reply.header);
        fields.skip(PRESENT_CAPABILITIES_OFFSET)?;
        Ok(X11PresentCapabilities(fields.u32()?))
    }

    fn check_present_selection(&self, selection: X11PresentSelection) -> Result<usize, X11Error> {
        self.check_window(selection.window)?;
        if self.present_opcode != Some(selection.opcode) {
            return Err(X11Error::Unsupported(
                "Present not negotiated on this connection",
            ));
        }
        self.present_selections
            .iter()
            .position(|current| *current == selection)
            .ok_or(X11Error::Invalid("inactive or foreign Present selection"))
    }

    /// Query the selected setup's complete key range explicitly. This performs
    /// socket I/O and supplies raw core keysyms, not Unicode/IME or XKB state.
    pub fn keyboard_mapping(&mut self) -> Result<X11CoreKeymap, X11Error> {
        let range = X11KeyboardRange::from_setup(&self.setup).map_err(X11Error::Keyboard)?;
        let query = X11KeyboardMappingRequest::all(range).map_err(X11Error::Keyboard)?;
        self.get_keyboard_mapping(query)
    }

    fn check_keyboard_range(&self, range: X11KeyboardRange) -> Result<(), X11Error> {
        if range != X11KeyboardRange::from_setup(&self.setup).map_err(X11Error::Keyboard)? {
            return Err(X11Error::Keyboard(X11KeyboardError::InvalidRange));
        }
        Ok(())
    }

    /// Core keyboard mapping query with exact reply correlation.
    pub fn get_keyboard_mapping(
        &mut self,
        query: X11KeyboardMappingRequest,
    ) -> Result<X11CoreKeymap, X11Error> {
        self.check_keyboard_range(query.range())?;
        let token = self.send(&query.wire_bytes())?;
        let reply = self.await_core_reply(token)?;
        X11CoreKeymap::from_reply(query, token, &reply).map_err(X11Error::Keyboard)
    }

    /// Query all eight modifier slots against the setup range. No CapsLock/NumLock role or cached
    /// policy is returned; derive roles from this and a refreshed keymap.
    pub fn modifier_mapping(&mut self) -> Result<X11CoreModifierMap, X11Error> {
        let range = X11KeyboardRange::from_setup(&self.setup).map_err(X11Error::Keyboard)?;
        self.get_modifier_mapping(X11ModifierMappingRequest::new(range))
    }

    /// Execute GetModifierMapping with exact range and reply matching.
    pub fn get_modifier_mapping(
        &mut self,
        query: X11ModifierMappingRequest,
    ) -> Result<X11CoreModifierMap, X11Error> {
        self.check_keyboard_range(query.range())?;
        let token = self.send(&query.wire_bytes())?;
        let reply = self.await_core_reply(token)?;
        X11CoreModifierMap::from_reply(query, token, &reply).map_err(X11Error::Keyboard)
    }
    /// Send replacement of an owned 8/16/32-bit property; read errors for acceptance. Raw
    /// WM_PROTOCOLS replacement clears typed classification; WM_CLASS freezes at first mapping.
    pub fn change_property(
        &mut self,
        window: X11Window,
        property: X11Atom,
        property_type: X11Atom,
        data: &X11PropertyData,
    ) -> Result<X11Request, X11Error> {
        if property.id == PREDEFINED_WM_CLASS && self.class_frozen.contains(&window.id) {
            return Err(X11Error::Unsupported("WM_CLASS after first mapping"));
        }
        self.change_property_mode(
            window,
            property,
            property_type,
            data,
            X11PropertyMode::Replace,
        )
    }

    fn change_property_mode(
        &mut self,
        window: X11Window,
        property: X11Atom,
        property_type: X11Atom,
        data: &X11PropertyData,
        mode: X11PropertyMode,
    ) -> Result<X11Request, X11Error> {
        self.check_window(window)?;
        let token = self.write_property(window.id, property, property_type, data, mode)?;
        if self
            .wm_protocols
            .get(&window.id)
            .is_some_and(|state| state.protocols.id == property.id)
        {
            self.wm_protocols.remove(&window.id);
        }
        Ok(token)
    }

    fn write_property(
        &mut self,
        window: u32,
        property: X11Atom,
        property_type: X11Atom,
        data: &X11PropertyData,
        mode: X11PropertyMode,
    ) -> Result<X11Request, X11Error> {
        self.check_atom(property)?;
        self.check_atom(property_type)?;
        let protocols = X11AtomName::new(NAME_WM_PROTOCOLS.to_vec())
            .ok()
            .and_then(|name| self.atoms.get(&name).copied())
            .is_some_and(|atom| atom == property);
        if protocols && self.protocol_epochs.len() >= MAX_X11_PROTOCOL_EPOCHS {
            return Err(X11Error::Limit("unqualified WM_PROTOCOLS writes"));
        }
        let length = CHANGE_PROPERTY_FIXED_BYTES + data.bytes.len() + padding(data.bytes.len());
        let mut bytes = request(OPCODE_CHANGE_PROPERTY, mode as u8, length);
        for value in [window, property.id, property_type.id] {
            put_u32(&mut bytes, value);
        }
        bytes.extend([data.format, 0, 0, 0]);
        put_u32(&mut bytes, data.units);
        bytes.extend(&data.bytes);
        pad(&mut bytes);
        let token = self.send(&bytes)?;
        if protocols {
            let kind = if self.windows.contains(&window) {
                X11ProtocolWriteKind::Owned
            } else {
                X11ProtocolWriteKind::Peer
            };
            self.protocol_epochs.push_back(X11ProtocolEpoch {
                window: X11PeerWindow {
                    owner: self.owner,
                    id: window,
                },
                request: token,
                kind,
                protocols: None,
                rejection: None,
            });
        }
        Ok(token)
    }

    /// Bind an observed nonzero raw atom to this connection; X11 requests still check server
    /// validity.
    pub fn observed_atom(&self, id: u32) -> Result<X11Atom, X11Error> {
        if self.stream.is_none() {
            return Err(X11Error::Closed);
        }
        if id == 0 {
            return Err(X11Error::InvalidAtom);
        }
        Ok(self.predefined(id))
    }

    /// Bind a nonzero peer window ID without granting owned-window operations.
    pub fn peer_window(&self, id: u32) -> Result<X11PeerWindow, X11Error> {
        if self.stream.is_none() {
            return Err(X11Error::Closed);
        }
        if id == 0 {
            return Err(X11Error::InvalidWindow);
        }
        Ok(X11PeerWindow {
            owner: self.owner,
            id,
        })
    }

    /// Validate an owned window without sending or reading requests.
    pub fn validate_owned_window(&self, window: X11Window) -> Result<(), X11Error> {
        self.check_window(window)
    }

    /// Validate a connection-bound atom without performing native work.
    pub fn validate_atom(&self, atom: X11Atom) -> Result<(), X11Error> {
        self.check_atom(atom)
    }

    /// Largest four-byte-aligned property payload fitting the server request limit and local cap;
    /// zero means none is guaranteed to fit. No native I/O.
    pub fn maximum_property_bytes(&self) -> usize {
        let wire_bytes = usize::from(self.setup.maximum_request_words) * WORD_BYTES;
        let available = wire_bytes
            .saturating_sub(CHANGE_PROPERTY_FIXED_BYTES)
            .min(MAX_X11_PROPERTY_BYTES);
        available - available % WORD_BYTES
    }

    /// Replace this client's supported event interests on an owned window. Other
    /// clients' masks are unaffected; caller should reserve a dedicated requestor window.
    pub fn set_window_event_mask(
        &mut self,
        window: X11Window,
        events: X11EventMask,
    ) -> Result<X11Request, X11Error> {
        self.check_window(window)?;
        self.set_peer_event_mask(
            X11PeerWindow {
                owner: window.owner,
                id: window.id,
            },
            events,
        )
    }

    /// Query this client event mask on a peer with an exact core reply. Unsupported existing bits
    /// reject without touching other clients.
    pub fn get_peer_event_mask(
        &mut self,
        window: X11PeerWindow,
    ) -> Result<X11EventMaskObservation, X11Error> {
        self.check_peer(window)?;
        let mut bytes = request(OPCODE_GET_WINDOW_ATTRIBUTES, 0, RESOURCE_REQUEST_BYTES);
        put_u32(&mut bytes, window.id);
        let token = self.send(&bytes)?;
        let reply = self.await_core_reply(token)?;
        if reply.additional.len() != WINDOW_ATTRIBUTES_ADDITIONAL_BYTES {
            return self.close_with(X11Error::Invalid("window attributes reply length"));
        }
        let first = WINDOW_ATTRIBUTES_CLIENT_MASK_OFFSET;
        let bits = u32::from_le_bytes(
            reply.additional[first..first + WORD_BYTES]
                .try_into()
                .expect("fixed client mask range"),
        );
        Ok(X11EventMaskObservation {
            window,
            events: X11EventMask::from_bits(bits)?,
            request: token,
        })
    }

    /// Replace this client interests on a connection-bound peer; preserving prior interests is the
    /// caller duty.
    pub fn set_peer_event_mask(
        &mut self,
        window: X11PeerWindow,
        events: X11EventMask,
    ) -> Result<X11Request, X11Error> {
        self.check_peer(window)?;
        if let Some(observer) = &mut self.output_watch {
            observer.invalidate_root(window);
        }
        let mut bytes = request(OPCODE_CHANGE_WINDOW_ATTRIBUTES, 0, SET_EVENT_MASK_BYTES);
        put_u32(&mut bytes, window.id);
        put_u32(&mut bytes, ATTRIBUTE_EVENT_MASK);
        put_u32(&mut bytes, events.bits());
        self.send(&bytes)
    }

    /// Send selection acquisition/release. CurrentTime is allowed at this low-level
    /// boundary, but an observed GetSelectionOwner is needed before asserting ownership.
    pub fn set_selection_owner(
        &mut self,
        selection: X11Atom,
        window: Option<X11Window>,
        time_ms: u32,
    ) -> Result<X11Request, X11Error> {
        self.check_atom(selection)?;
        if let Some(window) = window {
            self.check_window(window)?;
        }
        let mut bytes = request(OPCODE_SET_SELECTION_OWNER, 0, SET_SELECTION_OWNER_BYTES);
        put_u32(&mut bytes, window.map_or(0, |window| window.id));
        put_u32(&mut bytes, selection.id);
        put_u32(&mut bytes, time_ms);
        self.send(&bytes)
    }

    /// Query observed selection owner with exact reply matching and bounded event deferral.
    pub fn get_selection_owner(
        &mut self,
        selection: X11Atom,
    ) -> Result<X11SelectionOwner, X11Error> {
        self.check_atom(selection)?;
        let mut bytes = request(OPCODE_GET_SELECTION_OWNER, 0, RESOURCE_REQUEST_BYTES);
        put_u32(&mut bytes, selection.id);
        let token = self.send(&bytes)?;
        let reply = self.await_core_reply(token)?;
        if !reply.additional.is_empty() {
            return self.close_with(X11Error::Invalid("selection owner reply length"));
        }
        let id = u32::from_le_bytes(reply.header[8..12].try_into().expect("fixed header range"));
        let window = if id == 0 {
            None
        } else {
            Some(self.peer_window(id)?)
        };
        Ok(X11SelectionOwner {
            window,
            request: token,
        })
    }

    /// Send one conversion; completion arrives later as SelectionNotify. No owner
    /// presence, refusal, completion or clipboard persistence is inferred here.
    pub fn convert_selection(
        &mut self,
        window: X11Window,
        selection: X11Atom,
        target: X11Atom,
        property: Option<X11Atom>,
        time_ms: u32,
    ) -> Result<X11Request, X11Error> {
        self.check_window(window)?;
        self.check_atom(selection)?;
        self.check_atom(target)?;
        if let Some(property) = property {
            self.check_atom(property)?;
        }
        let mut bytes = request(OPCODE_CONVERT_SELECTION, 0, CONVERT_SELECTION_BYTES);
        for value in [
            window.id,
            selection.id,
            target.id,
            property.map_or(0, |atom| atom.id),
            time_ms,
        ] {
            put_u32(&mut bytes, value);
        }
        self.send(&bytes)
    }

    /// Read at most MAX_X11_PROPERTY_BYTES starting at a four-byte offset. Any type
    /// is selected by None; delete occurs when bytes_after is zero, including nonzero offsets.
    pub fn get_property(
        &mut self,
        window: X11PeerWindow,
        property: X11Atom,
        property_type: Option<X11Atom>,
        offset_words: u32,
        length_words: u32,
        delete: bool,
    ) -> Result<X11PropertyReply, X11Error> {
        self.check_peer(window)?;
        self.check_atom(property)?;
        if let Some(property_type) = property_type {
            self.check_atom(property_type)?;
        }
        if delete {
            self.check_peer_property_deletion(window, property)?;
        }
        if length_words > (MAX_X11_PROPERTY_BYTES / WORD_BYTES) as u32 {
            return Err(X11Error::Limit("GetProperty retrieval bytes"));
        }
        let mut bytes = request(OPCODE_GET_PROPERTY, u8::from(delete), GET_PROPERTY_BYTES);
        for value in [
            window.id,
            property.id,
            property_type.map_or(0, |atom| atom.id),
            offset_words,
            length_words,
        ] {
            put_u32(&mut bytes, value);
        }
        let token = self.send(&bytes)?;
        let reply = self.await_core_reply(token)?;
        let format = reply.header[1];
        let read_word = |offset| {
            u32::from_le_bytes(
                reply.header[offset..offset + WORD_BYTES]
                    .try_into()
                    .expect("fixed property header"),
            )
        };
        let actual_type = read_word(8);
        let bytes_after = read_word(12);
        let units = read_word(16);
        if format == 0 {
            if actual_type != 0 || units != 0 || bytes_after != 0 || !reply.additional.is_empty() {
                return self.close_with(X11Error::Invalid("absent property reply"));
            }
            return Ok(X11PropertyReply {
                property_type: None,
                format: 0,
                data: None,
                bytes_after: 0,
                deleted: false,
                request: token,
            });
        }
        let unit_bytes = match format {
            PROPERTY_FORMAT_BYTES => 1,
            PROPERTY_FORMAT_SHORTS => 2,
            PROPERTY_FORMAT_WORDS => WORD_BYTES,
            _ => return self.close_with(X11Error::Invalid("property reply format")),
        };
        if actual_type == 0 {
            return self.close_with(X11Error::Invalid("nonempty property type"));
        }
        if property_type.is_some_and(|atom| atom.id != actual_type) {
            if units != 0 || !reply.additional.is_empty() {
                return self.close_with(X11Error::Invalid("mismatched property payload"));
            }
            return Ok(X11PropertyReply {
                property_type: Some(self.observed_atom(actual_type)?),
                format,
                data: None,
                bytes_after,
                deleted: false,
                request: token,
            });
        }
        let length = usize::try_from(units)
            .ok()
            .and_then(|units| units.checked_mul(unit_bytes))
            .ok_or(X11Error::Limit("property reply units"))?;
        if actual_type == 0
            || length > MAX_X11_PROPERTY_BYTES
            || length > length_words as usize * WORD_BYTES
            || length + padding(length) != reply.additional.len()
        {
            return self.close_with(X11Error::Invalid("property reply size"));
        }
        let mut data = reply.additional;
        data.truncate(length);
        if delete && bytes_after == 0 {
            self.invalidate_deleted_protocol(window, property);
        }
        Ok(X11PropertyReply {
            property_type: Some(self.observed_atom(actual_type)?),
            format,
            data: Some(X11PropertyData {
                format,
                units,
                bytes: data,
            }),
            bytes_after,
            deleted: delete && bytes_after == 0,
            request: token,
        })
    }

    /// Send property deletion on a connection-bound peer; the token is not proof of acceptance.
    pub fn delete_property(
        &mut self,
        window: X11PeerWindow,
        property: X11Atom,
    ) -> Result<X11Request, X11Error> {
        self.check_peer(window)?;
        self.check_atom(property)?;
        self.check_peer_property_deletion(window, property)?;
        let mut bytes = request(OPCODE_DELETE_PROPERTY, 0, DELETE_PROPERTY_BYTES);
        put_u32(&mut bytes, window.id);
        put_u32(&mut bytes, property.id);
        let token = self.send(&bytes)?;
        self.invalidate_deleted_protocol(window, property);
        Ok(token)
    }

    /// Replace a peer reply property. Owned peers retain existing metadata
    /// guards; foreign windows remain server-validated and are never added to local ownership.
    pub fn change_peer_property(
        &mut self,
        window: X11PeerWindow,
        property: X11Atom,
        property_type: X11Atom,
        data: &X11PropertyData,
    ) -> Result<X11Request, X11Error> {
        self.check_peer(window)?;
        if self.windows.contains(&window.id) {
            return self.change_property(
                X11Window {
                    owner: self.owner,
                    id: window.id,
                },
                property,
                property_type,
                data,
            );
        }
        self.write_property(
            window.id,
            property,
            property_type,
            data,
            X11PropertyMode::Replace,
        )
    }

    /// Send a core SelectionNotify to the exact peer with propagate false and no
    /// event mask, as required by ICCCM. It proves only a fully written SendEvent request.
    pub fn send_selection_notify(
        &mut self,
        window: X11PeerWindow,
        notification: X11SelectionNotifyEvent,
    ) -> Result<X11Request, X11Error> {
        self.check_peer(window)?;
        if notification.requestor_window != window.id
            || notification.selection == 0
            || notification.target == 0
            || notification.property == Some(0)
        {
            return Err(X11Error::Invalid("selection notification fields"));
        }
        let mut bytes = request(OPCODE_SEND_EVENT, 0, SEND_EVENT_BYTES);
        put_u32(&mut bytes, window.id);
        put_u32(&mut bytes, 0);
        bytes.push(EVENT_SELECTION_NOTIFY);
        bytes.push(0);
        put_u16(&mut bytes, 0);
        for value in [
            notification.time_ms,
            notification.requestor_window,
            notification.selection,
            notification.target,
            notification.property.unwrap_or(0),
        ] {
            put_u32(&mut bytes, value);
        }
        bytes.resize(SEND_EVENT_BYTES, 0);
        self.send(&bytes)
    }

    fn check_peer(&self, window: X11PeerWindow) -> Result<(), X11Error> {
        if self.stream.is_none() {
            return Err(X11Error::Closed);
        }
        if window.owner != self.owner || window.id == 0 {
            return Err(X11Error::InvalidWindow);
        }
        Ok(())
    }

    fn await_core_reply(&mut self, token: X11Request) -> Result<X11Reply, X11Error> {
        self.await_reply(token, None)
    }

    // Extension queries are serialized and consume their own reply or error; exact minor matching
    // keeps earlier SelectInput/NotifyMSC errors from ending another query.

    fn await_reply(&mut self, token: X11Request, minor: Option<u16>) -> Result<X11Reply, X11Error> {
        self.await_reply_with_limit(token, minor, MAX_X11_SERVER_PAYLOAD_BYTES)
    }

    // Only the exact outstanding image/ICC reply may use a larger budget.
    // Unrelated replies and generic events retain the ordinary packet limit.
    fn await_reply_with_limit(
        &mut self,
        token: X11Request,
        minor: Option<u16>,
        maximum: usize,
    ) -> Result<X11Reply, X11Error> {
        if maximum > MAX_X11_EXPLICIT_REPLY_BYTES {
            return Err(X11Error::Limit("explicit reply budget"));
        }
        loop {
            let result = self.read_packet(Some((token, maximum)));
            match self.apply_message_result(result)? {
                X11ServerMessage::Reply(reply) if reply.sequence == token.sequence as u16 => {
                    self.server_sequence_floor = self.server_sequence_floor.max(token.sequence);
                    return Ok(reply);
                }
                X11ServerMessage::Reply(_) => {
                    return self.close_with(X11Error::Invalid("unexpected core reply"));
                }
                X11ServerMessage::Error(error)
                    if error.is_for(token)
                        && minor.is_none_or(|opcode| opcode == error.minor_opcode) =>
                {
                    self.server_sequence_floor = self.server_sequence_floor.max(token.sequence);
                    return Err(X11Error::ServerRequest(error));
                }
                X11ServerMessage::Error(error) => {
                    self.queued.push_back(DeferredMessage::Error(error))
                }
                X11ServerMessage::Event(event) => self.defer_event(event),
            }
        }
    }

    /// Send UTF8 _NET_WM_NAME plus Latin1 WM_NAME (non-Latin1 become question marks). The writes
    /// are non-atomic; a later failure may leave the first changed.
    pub fn set_title(&mut self, window: X11Window, title: &X11WindowTitle) -> Result<(), X11Error> {
        self.check_window(window)?;
        let legacy: Vec<u8> = title
            .text
            .chars()
            .map(|character| u8::try_from(u32::from(character)).unwrap_or(LATIN1_REPLACEMENT))
            .collect();
        let utf8_data = X11PropertyData::from_bytes(title.text.as_bytes().to_vec())?;
        let legacy_data = X11PropertyData::from_bytes(legacy)?;
        let property = self.resolve_atom(NAME_NET_WM_NAME)?;
        let property_type = self.resolve_atom(NAME_UTF8_STRING)?;
        self.change_property(window, property, property_type, &utf8_data)?;
        self.change_property(
            window,
            self.predefined(PREDEFINED_WM_NAME),
            self.predefined(PREDEFINED_STRING),
            &legacy_data,
        )?;
        Ok(())
    }

    /// Send the validated two-NUL WM_CLASS STRING representation. The owning
    /// toolkit class determines creation-time versus explicit runtime policy.
    pub fn set_window_class(
        &mut self,
        window: X11Window,
        class: &X11WindowClass,
    ) -> Result<X11Request, X11Error> {
        self.check_window(window)?;
        let data = X11PropertyData::from_bytes(class.bytes.clone())?;
        self.change_property(
            window,
            self.predefined(PREDEFINED_WM_CLASS),
            self.predefined(PREDEFINED_STRING),
            &data,
        )
    }

    /// Read-modify-write a format-32 property of an owned window: an absent property starts as
    /// minimum_words zeros, a present one must already hold that many. A record over maximum_words
    /// is refused unwritten. Other writers can race.
    fn edit_window_words(
        &mut self,
        window: X11Window,
        property: X11Atom,
        property_type: X11Atom,
        (minimum_words, maximum_words): (usize, usize),
        edit: impl FnOnce(&mut Vec<u32>),
    ) -> Result<X11Request, X11Error> {
        self.check_window(window)?;
        let mut words =
            self.read_peer_words(self.peer_window(window.id)?, property, property_type)?;
        if words.len() > maximum_words {
            return Err(X11Error::Limit("window-manager hint words"));
        }
        if words.is_empty() {
            words.resize(minimum_words, 0);
        } else if words.len() < minimum_words {
            return Err(X11Error::Invalid("window-manager property word count"));
        }
        edit(&mut words);
        if words.len() > maximum_words {
            return Err(X11Error::Limit("window-manager hint words"));
        }
        let data = X11PropertyData::from_words(words)?;
        self.change_property(window, property, property_type, &data)
    }

    fn edit_window_hint(
        &mut self,
        window: X11Window,
        hint: X11HintRequest,
    ) -> Result<X11Request, X11Error> {
        self.check_window(window)?;
        let target = self.hint_target(hint)?;
        self.edit_window_words(
            window,
            target.property,
            target.property_type,
            (target.minimum_words, report::MAX_X11_REPORTED_HINT_WORDS),
            |words| hint.apply(words),
        )
    }

    /// Merge minimum/maximum advice into WM_NORMAL_HINTS, preserving other fields.
    pub fn configure_normal_size_hints(
        &mut self,
        window: X11Window,
        hints: X11NormalSizeHints,
    ) -> Result<X11Request, X11Error> {
        self.edit_window_hint(window, X11HintRequest::NormalSize(hints))
    }

    /// Request client or default server decoration, preserving other Motif words.
    pub fn configure_client_decoration(
        &mut self,
        window: X11Window,
        policy: X11ClientDecoration,
    ) -> Result<X11Request, X11Error> {
        self.edit_window_hint(window, X11HintRequest::Decoration(policy))
    }

    /// Replace only the Motif functions word with GTK3 ALL or ALL|CLOSE, preserving other words.
    pub fn configure_close_button(
        &mut self,
        window: X11Window,
        policy: X11CloseButtonPolicy,
    ) -> Result<X11Request, X11Error> {
        self.edit_window_hint(window, X11HintRequest::CloseButton(policy))
    }

    /// Advise the WM; false means _NET_SUPPORTED lacks the EWMH action and nothing was sent.
    /// Move, Resize and WindowMenu release this connection's core grabs first.
    pub fn request_window_control(
        &mut self,
        window: X11Window,
        action: X11WindowControl,
    ) -> Result<bool, X11Error> {
        let plan = self.plan_window_control(window, action)?;
        if !self.window_control_supported(&plan)? {
            return Ok(false);
        }
        if plan.support_only {
            return Ok(true);
        }
        if let Some(time) = plan.release_time {
            for opcode in [OPCODE_UNGRAB_POINTER, OPCODE_UNGRAB_KEYBOARD] {
                self.release_control_grab(opcode, time)?;
            }
        }
        self.send_window_control(window, &plan)?;
        Ok(true)
    }

    // Validate the window and resolve the EWMH message, its required root support atoms and
    // the grab release time, without writing anything but atom interning.
    fn plan_window_control(
        &mut self,
        window: X11Window,
        action: X11WindowControl,
    ) -> Result<WindowControlPlan, X11Error> {
        self.check_window(window)?;
        let root = match action {
            X11WindowControl::WindowMenu { root, .. }
            | X11WindowControl::WindowMenuSupport { root }
            | X11WindowControl::WindowMenuForDevice { root, .. } => {
                self.check_peer(root)?;
                let geometry = self.query_window_geometry(self.peer_window(window.id)?)?;
                if geometry.root != root {
                    return Err(X11Error::Invalid(
                        "window menu root differs from window screen",
                    ));
                }
                root
            }
            _ => self.root_peer(),
        };
        let source = EWMH_APPLICATION_SOURCE;
        let (message_type, required, payload) = match action {
            X11WindowControl::WindowMenu { root_x, root_y, .. }
            | X11WindowControl::WindowMenuForDevice { root_x, root_y, .. } => {
                let atom = self.resolve_atom(NAME_GTK_SHOW_WINDOW_MENU)?;
                let device = match action {
                    X11WindowControl::WindowMenuForDevice {
                        device: Some(id), ..
                    } => self.window_menu_input_id(id)?,
                    _ => WINDOW_MENU_CORE_DEVICE_ID,
                };
                (
                    atom,
                    vec![atom],
                    [device, root_x as u32, root_y as u32, 0, 0],
                )
            }
            X11WindowControl::WindowMenuSupport { .. } => {
                let atom = self.resolve_atom(NAME_GTK_SHOW_WINDOW_MENU)?;
                (atom, vec![atom], [0; 5])
            }
            X11WindowControl::Activate { time } => {
                let atom = self.resolve_atom(b"_NET_ACTIVE_WINDOW")?;
                (atom, vec![atom], [source, time.value(), 0, 0, 0])
            }
            X11WindowControl::Desktop { desktop } => {
                let atom = self.resolve_atom(b"_NET_WM_DESKTOP")?;
                (atom, vec![atom], [desktop, source, 0, 0, 0])
            }
            X11WindowControl::FullscreenMonitors { edges } => {
                let atom = self.resolve_atom(b"_NET_WM_FULLSCREEN_MONITORS")?;
                let [top, bottom, left, right] = edges;
                (atom, vec![atom], [top, bottom, left, right, source])
            }
            X11WindowControl::State { state, enabled } => {
                let property = self.resolve_atom(NAME_NET_WM_STATE)?;
                let atom = self.resolve_atom(state.atom_name())?;
                let operation = if enabled {
                    EWMH_STATE_ADD
                } else {
                    EWMH_STATE_REMOVE
                };
                (
                    property,
                    vec![property, atom],
                    [operation, atom.id, 0, source, 0],
                )
            }
            X11WindowControl::Resize {
                root_x,
                root_y,
                direction,
                button,
                ..
            } => {
                let atom = self.resolve_atom(NAME_NET_WM_MOVERESIZE)?;
                let direction = if button == X11_KEYBOARD_DRAG_BUTTON {
                    EWMH_RESIZE_KEYBOARD
                } else {
                    direction as u32
                };
                let payload = [
                    root_x as u32,
                    root_y as u32,
                    direction,
                    button.into(),
                    source,
                ];
                (atom, vec![atom], payload)
            }
            X11WindowControl::Close { time } => {
                let atom = self.resolve_atom(NAME_NET_CLOSE_WINDOW)?;
                (atom, vec![atom], [time.value(), source, 0, 0, 0])
            }
            X11WindowControl::Minimize => {
                let atom = self.resolve_atom(NAME_WM_CHANGE_STATE)?;
                (atom, Vec::new(), [ICCCM_ICONIC_STATE, 0, 0, 0, 0])
            }
            X11WindowControl::Maximize | X11WindowControl::Restore => {
                let atom = self.resolve_atom(NAME_NET_WM_STATE)?;
                let vertical = self.resolve_atom(NAME_NET_MAXIMIZED_VERT)?;
                let horizontal = self.resolve_atom(NAME_NET_MAXIMIZED_HORZ)?;
                let operation = if action == X11WindowControl::Maximize {
                    EWMH_STATE_ADD
                } else {
                    EWMH_STATE_REMOVE
                };
                let payload = [operation, vertical.id, horizontal.id, source, 0];
                (atom, vec![atom, vertical, horizontal], payload)
            }
            X11WindowControl::Move {
                root_x,
                root_y,
                button,
                ..
            } => {
                let atom = self.resolve_atom(NAME_NET_WM_MOVERESIZE)?;
                let direction = if button == X11_KEYBOARD_DRAG_BUTTON {
                    EWMH_MOVE_KEYBOARD
                } else {
                    EWMH_MOVE_POINTER
                };
                let payload = [
                    root_x as u32,
                    root_y as u32,
                    direction,
                    button.into(),
                    source,
                ];
                (atom, vec![atom], payload)
            }
            X11WindowControl::CancelMove => {
                let atom = self.resolve_atom(NAME_NET_WM_MOVERESIZE)?;
                (atom, vec![atom], [0, 0, EWMH_MOVE_CANCEL, 0, source])
            }
        };
        let release_time = match action {
            X11WindowControl::Move { time, .. } | X11WindowControl::Resize { time, .. } => {
                Some(time)
            }
            X11WindowControl::WindowMenu { .. } => Some(X11FocusTime::current_time()),
            _ => None,
        };
        Ok(WindowControlPlan {
            root,
            message_type,
            required,
            payload,
            release_time,
            support_only: matches!(action, X11WindowControl::WindowMenuSupport { .. }),
        })
    }

    fn window_control_supported(&mut self, plan: &WindowControlPlan) -> Result<bool, X11Error> {
        if plan.required.is_empty() {
            return Ok(true);
        }
        let supported = self.resolve_atom(NAME_NET_SUPPORTED)?;
        let atom_type = self.predefined(PREDEFINED_ATOM);
        let words = self.read_peer_words(plan.root, supported, atom_type)?;
        Ok(plan.required.iter().all(|atom| words.contains(&atom.id)))
    }

    fn release_control_grab(
        &mut self,
        opcode: u8,
        time: X11FocusTime,
    ) -> Result<X11Request, X11Error> {
        let mut bytes = request(opcode, 0, RESOURCE_REQUEST_BYTES);
        put_u32(&mut bytes, time.value());
        self.send(&bytes)
    }

    fn send_window_control(
        &mut self,
        window: X11Window,
        plan: &WindowControlPlan,
    ) -> Result<X11Request, X11Error> {
        let mut bytes = request(OPCODE_SEND_EVENT, 0, SEND_EVENT_BYTES);
        put_u32(&mut bytes, plan.root.id);
        put_u32(&mut bytes, ROOT_WM_EVENT_MASK);
        bytes.extend([EVENT_CLIENT_MESSAGE, PROPERTY_FORMAT_WORDS, 0, 0]);
        put_u32(&mut bytes, window.id);
        put_u32(&mut bytes, plan.message_type.id);
        for value in plan.payload {
            put_u32(&mut bytes, value);
        }
        self.send(&bytes)
    }

    /// Send WM_PROTOCOLS/WM_DELETE_WINDOW at CurrentTime to the window itself with no event mask,
    /// as GDK does when destroying a foreign window.
    pub fn send_delete_window(&mut self, window: X11Window) -> Result<X11Request, X11Error> {
        self.check_window(window)?;
        let protocols = self.resolve_atom(NAME_WM_PROTOCOLS)?;
        let delete_window = self.resolve_atom(NAME_WM_DELETE_WINDOW)?;
        let mut bytes = request(OPCODE_SEND_EVENT, 0, SEND_EVENT_BYTES);
        put_u32(&mut bytes, window.id);
        put_u32(&mut bytes, 0);
        bytes.extend([EVENT_CLIENT_MESSAGE, PROPERTY_FORMAT_WORDS, 0, 0]);
        put_u32(&mut bytes, window.id);
        put_u32(&mut bytes, protocols.id);
        put_u32(&mut bytes, delete_window.id);
        bytes.resize(SEND_EVENT_BYTES, 0);
        self.send(&bytes)
    }

    /// Add WM_DELETE_WINDOW preserving existing WM_PROTOCOLS atoms; receipt never authenticates
    /// messages. The read/modify/write is non-atomic.
    pub fn register_delete_window(&mut self, window: X11Window) -> Result<X11Request, X11Error> {
        let delete_window = self.resolve_atom(NAME_WM_DELETE_WINDOW)?;
        self.edit_wm_protocols(window, |words| {
            if !words.contains(&delete_window.id) {
                words.push(delete_window.id);
            }
        })
    }

    /// Change only InputHint and its boolean word, preserving other WM_HINTS fields.
    pub fn configure_accept_focus(
        &mut self,
        window: X11Window,
        accept_focus: bool,
    ) -> Result<X11Request, X11Error> {
        self.edit_window_hint(window, X11HintRequest::AcceptFocus(accept_focus))
    }

    /// Configure an ICCCM model: the InputHint word plus WM_TAKE_FOCUS membership, preserving
    /// unrelated hint words and protocol atoms.
    pub fn configure_wm_input_model(
        &mut self,
        window: X11Window,
        model: X11WmInputModel,
    ) -> Result<(), X11Error> {
        let take_focus = self.resolve_atom(NAME_WM_TAKE_FOCUS)?;
        // The protocol list is planned first so a refused list leaves WM_HINTS unwritten too.
        let words = self.plan_wm_protocols(window, |words| {
            if !model.takes_focus() {
                words.retain(|word| *word != take_focus.id);
            } else if !words.contains(&take_focus.id) {
                words.push(take_focus.id);
            }
        })?;
        self.configure_accept_focus(window, model.input_hint())?;
        self.write_wm_protocols(window, words)?;
        Ok(())
    }

    fn edit_wm_protocols(
        &mut self,
        window: X11Window,
        edit: impl FnOnce(&mut Vec<u32>),
    ) -> Result<X11Request, X11Error> {
        let words = self.plan_wm_protocols(window, edit)?;
        self.write_wm_protocols(window, words)
    }

    // Read and edit a protocol list, refusing over-long lists and a full epoch log unwritten.
    fn plan_wm_protocols(
        &mut self,
        window: X11Window,
        edit: impl FnOnce(&mut Vec<u32>),
    ) -> Result<Vec<u32>, X11Error> {
        self.check_window(window)?;
        let protocols = self.resolve_atom(NAME_WM_PROTOCOLS)?;
        let atom_type = self.predefined(PREDEFINED_ATOM);
        let mut words = self.read_peer_words(self.peer_window(window.id)?, protocols, atom_type)?;
        if words.contains(&0) {
            return Err(X11Error::Invalid("zero WM_PROTOCOLS atom"));
        }
        if words.len() > MAX_X11_WM_PROTOCOL_ATOMS {
            return Err(X11Error::Limit("WM_PROTOCOLS atoms"));
        }
        edit(&mut words);
        if words.len() > MAX_X11_WM_PROTOCOL_ATOMS {
            return Err(X11Error::Limit("WM_PROTOCOLS atoms"));
        }
        if self.protocol_epochs.len() >= MAX_X11_PROTOCOL_EPOCHS {
            return Err(X11Error::Limit("unqualified WM_PROTOCOLS writes"));
        }
        Ok(words)
    }

    // Replaced protocol lists are classified locally so incoming WM messages map to typed events.
    fn write_wm_protocols(
        &mut self,
        window: X11Window,
        words: Vec<u32>,
    ) -> Result<X11Request, X11Error> {
        let protocols = self.resolve_atom(NAME_WM_PROTOCOLS)?;
        let delete_window = self.resolve_atom(NAME_WM_DELETE_WINDOW)?;
        let take_focus = self.resolve_atom(NAME_WM_TAKE_FOCUS)?;
        let atom_type = self.predefined(PREDEFINED_ATOM);
        let data = X11PropertyData::from_words(words.clone())?;
        let request = self.change_property(window, protocols, atom_type, &data)?;
        if let Some(epoch) = self.protocol_epochs.back_mut() {
            epoch.kind = X11ProtocolWriteKind::Protocols;
            epoch.protocols = Some(words.clone());
        }
        let listed = |atom: X11Atom| words.contains(&atom.id).then_some(atom);
        self.wm_protocols.insert(
            window.id,
            WmProtocolState {
                protocols,
                delete_window: listed(delete_window),
                take_focus: listed(take_focus),
            },
        );
        Ok(request)
    }

    /// Read a complete format-32 property; an absent property gives no words.
    fn read_peer_words(
        &mut self,
        window: X11PeerWindow,
        property: X11Atom,
        expected_type: X11Atom,
    ) -> Result<Vec<u32>, X11Error> {
        let length = (MAX_X11_PROPERTY_BYTES / WORD_BYTES) as u32;
        let reply = self.get_property(window, property, None, 0, length, false)?;
        if reply.bytes_after != 0 {
            return Err(X11Error::Limit("window-manager property words"));
        }
        if reply.property_type.is_none() {
            return Ok(Vec::new());
        }
        if reply.property_type != Some(expected_type) || reply.format != PROPERTY_FORMAT_WORDS {
            return Err(X11Error::Invalid("window-manager property type/format"));
        }
        let data = reply
            .data
            .ok_or(X11Error::Invalid("window-manager property data"))?;
        Ok(data
            .bytes
            .chunks_exact(WORD_BYTES)
            .map(|bytes| u32::from_le_bytes(bytes.try_into().expect("property word")))
            .collect())
    }

    fn check_atom(&self, atom: X11Atom) -> Result<(), X11Error> {
        if atom.owner != self.owner || atom.id == 0 {
            return Err(X11Error::InvalidAtom);
        }
        Ok(())
    }

    fn predefined(&self, id: u32) -> X11Atom {
        X11Atom {
            owner: self.owner,
            id,
        }
    }

    fn resolve_atom(&mut self, bytes: &[u8]) -> Result<X11Atom, X11Error> {
        let name = X11AtomName::new(bytes.to_vec())?;
        self.intern_atom(&name, false)?
            .ok_or(X11Error::Invalid("missing created atom"))
    }

    fn check_peer_property_deletion(
        &self,
        window: X11PeerWindow,
        property: X11Atom,
    ) -> Result<(), X11Error> {
        if self.windows.contains(&window.id)
            && property.id == PREDEFINED_WM_CLASS
            && self.class_frozen.contains(&window.id)
        {
            return Err(X11Error::Unsupported("WM_CLASS after first mapping"));
        }
        Ok(())
    }

    fn invalidate_deleted_protocol(&mut self, window: X11PeerWindow, property: X11Atom) {
        if self
            .wm_protocols
            .get(&window.id)
            .is_some_and(|state| state.protocols == property)
        {
            self.wm_protocols.remove(&window.id);
        }
    }

    fn defer_event(&mut self, event: X11Event) {
        let serial = self
            .last_event_serial
            .take()
            .filter(|serial| event.sequence == Some(serial.sequence as u16));
        self.queued
            .push_back(DeferredMessage::Event(DeferredEvent { event, serial }));
    }

    fn input_event_serial(&mut self, low: u16) -> Option<X11EventSerial> {
        let delta = u64::from(low.wrapping_sub(self.server_sequence_floor as u16));
        let sequence = self.server_sequence_floor.checked_add(delta)?;
        if sequence > self.sequence
            || sequence
                .checked_add(WIRE_SEQUENCE_MODULUS)
                .is_some_and(|next| next <= self.sequence)
        {
            return None;
        }
        self.server_sequence_floor = sequence;
        Some(X11EventSerial {
            owner: self.owner,
            sequence,
        })
    }

    fn classify_window_protocol(&self, event: &mut X11Event) -> Result<(), X11Error> {
        let X11EventKind::ClientMessage {
            window,
            message_type,
            format: PROPERTY_FORMAT_WORDS,
            data,
        } = &event.kind
        else {
            return Ok(());
        };
        let Some(state) = self
            .wm_protocols
            .get(window)
            .filter(|state| self.windows.contains(window) && state.protocols.id == *message_type)
        else {
            return Ok(());
        };
        let mut payload = Cursor::new(data);
        let protocol = payload.u32()?;
        let time_ms = payload.u32()?;
        let owned = X11Window {
            owner: self.owner,
            id: *window,
        };
        if state.delete_window.is_some_and(|atom| atom.id == protocol) {
            event.kind = X11EventKind::CloseRequested {
                window: owned,
                time_ms,
            };
        } else if state.take_focus.is_some_and(|atom| atom.id == protocol) {
            event.kind = X11EventKind::TakeFocusRequested {
                window: owned,
                time_ms,
            };
        }
        Ok(())
    }

    fn allocate_resource(&mut self) -> Result<u32, X11Error> {
        if self.stream.is_none() {
            return Err(X11Error::Closed);
        }
        let mask = self.setup.resource_id_mask;
        if self.next_resource >= 1u64 << mask.count_ones() {
            return Err(X11Error::IdentityExhausted);
        }
        let id =
            self.setup.resource_id_base | ((self.next_resource as u32) << mask.trailing_zeros());
        self.next_resource += 1;
        Ok(id)
    }

    fn check_window(&self, window: X11Window) -> Result<(), X11Error> {
        if self.stream.is_none() {
            return Err(X11Error::Closed);
        }
        if window.owner != self.owner || !self.windows.contains(&window.id) {
            return Err(X11Error::InvalidWindow);
        }
        Ok(())
    }

    fn resource_request(&mut self, opcode: u8, id: u32) -> Result<X11Request, X11Error> {
        let mut bytes = request(opcode, 0, RESOURCE_REQUEST_BYTES);
        put_u32(&mut bytes, id);
        self.send(&bytes)
    }

    // Requests must be whole words within the server's core request size.
    fn next_request(&self, bytes: &[u8]) -> Result<X11Request, X11Error> {
        if bytes.len() < WORD_BYTES
            || bytes.len() % WORD_BYTES != 0
            || bytes.len() / WORD_BYTES > usize::from(self.setup.maximum_request_words)
        {
            return Err(X11Error::Limit("core request bytes"));
        }
        let request = X11Request {
            sequence: self.sequence + 1,
            opcode: bytes[0],
        };
        if request.opcode == OPCODE_CHANGE_PROPERTY && self.property_write_aliases(request) {
            return Err(X11Error::Limit(
                "property write would alias a retained protocol write",
            ));
        }
        self.trap_request_budget(request.sequence)?;
        Ok(request)
    }

    // A retained protocol write or a queued ChangeProperty error with the same low sixteen
    // sequence bits would make a later error for this request ambiguous.
    fn property_write_aliases(&self, request: X11Request) -> bool {
        let low = request.sequence as u16;
        self.protocol_epochs
            .iter()
            .any(|epoch| epoch.request.sequence as u16 == low)
            || self.queued.iter().any(|message| {
                matches!(message, DeferredMessage::Error(error)
                    if error.major_opcode == OPCODE_CHANGE_PROPERTY && error.sequence == low)
            })
    }

    /// WM_PROTOCOLS writes not yet qualified by a completed core query, oldest first.
    pub fn retained_protocol_epochs(&self) -> Vec<X11ProtocolEpoch> {
        self.protocol_epochs.iter().cloned().collect()
    }

    fn send(&mut self, bytes: &[u8]) -> Result<X11Request, X11Error> {
        let request = self.next_request(bytes)?;
        let stream = self.stream.as_mut().ok_or(X11Error::Closed)?;
        if let Err(error) = stream.write_all(bytes) {
            return self.close_with(error.into());
        }
        self.sequence = request.sequence;
        Ok(request)
    }

    #[cfg(target_os = "linux")]
    fn send_descriptor_request(
        &mut self,
        bytes: &[u8],
        descriptor: std::os::fd::BorrowedFd<'_>,
    ) -> Result<X11Request, X11Error> {
        let request = self.next_request(bytes)?;
        let stream = self.stream.as_mut().ok_or(X11Error::Closed)?;
        let transferred = match linux_uapi::send_fd(stream, bytes, descriptor) {
            Ok(0) => return self.close_with(io::Error::from(io::ErrorKind::WriteZero).into()),
            Ok(count) => count,
            Err(error) => return self.close_with(error.into()),
        };
        // Rights are already transferred with the positive prefix. Ordinary
        // suffix writes cannot repeat them, even across EINTR or a short write.
        if let Err(error) = stream.write_all(&bytes[transferred..]) {
            return self.close_with(error.into());
        }
        self.sequence = request.sequence;
        Ok(request)
    }

    fn read_wire_message(&mut self) -> Result<X11ServerMessage, X11Error> {
        let result = self.read_packet(None);
        self.apply_message_result(result)
    }

    // Classify events into typed kinds and retire local handles the server rejected or destroyed.
    fn apply_message_result(
        &mut self,
        result: Result<X11ServerMessage, X11Error>,
    ) -> Result<X11ServerMessage, X11Error> {
        self.last_event_serial = None;
        let result = result.and_then(|mut message| {
            self.observe_error_traps(&message);
            if let X11ServerMessage::Event(event) = &mut message {
                // GDK's motion-hint proxy reads the serial of core and XI2 input alike.
                let input_opcode = self
                    .input_negotiation
                    .as_ref()
                    .map(|negotiation| negotiation.version().opcode);
                let input = match &event.kind {
                    X11EventKind::Input(_) => true,
                    X11EventKind::Generic(generic) => {
                        Some(generic.extension_opcode()) == input_opcode
                    }
                    _ => false,
                };
                if input {
                    self.last_event_serial =
                        event.sequence.and_then(|low| self.input_event_serial(low));
                }
                self.classify_window_protocol(event)?;
                self.classify_composite_damage(event)?;
                self.classify_xkb_event(event)?;
                self.classify_selection_owner_change(event)?;
            }
            Ok(message)
        });
        match &result {
            Ok(X11ServerMessage::Event(event)) if !event.synthetic => match &event.kind {
                X11EventKind::Destroy { window, .. } => self.forget_window(*window),
                X11EventKind::Map { window, .. } if self.windows.contains(window) => {
                    self.class_frozen.insert(*window);
                }
                _ => {}
            },
            Ok(X11ServerMessage::Error(error)) => match error.major_opcode {
                OPCODE_CHANGE_PROPERTY => {
                    if let Some(epoch) = self
                        .protocol_epochs
                        .iter_mut()
                        .rev()
                        .find(|epoch| epoch.request.sequence as u16 == error.sequence)
                    {
                        epoch.rejection = Some(*error);
                    }
                }
                OPCODE_CREATE_COLORMAP => {
                    if let Some(key) = self.pending_colormaps.remove(&error.sequence) {
                        self.visual_colormaps.remove(&key);
                    }
                }
                OPCODE_CREATE_GC => {
                    if let Some(id) = self.pending_graphics_contexts.remove(&error.sequence) {
                        self.graphics_contexts.remove(&id);
                    }
                }
                OPCODE_CREATE_WINDOW => {
                    if let Some(id) = self.pending_creates.remove(&error.sequence) {
                        self.forget_window(id);
                    }
                }
                _ => {}
            },
            Err(_) => self.stream = None,
            _ => {}
        }
        result
    }

    fn forget_window(&mut self, window: u32) {
        self.windows.remove(&window);
        self.image_formats.remove(&window);
        self.present_selections
            .retain(|selection| selection.window.id != window);
        self.pending_creates.retain(|_, id| *id != window);
        self.class_frozen.remove(&window);
        self.wm_protocols.remove(&window);
    }

    fn read_packet(
        &mut self,
        reply: Option<(X11Request, usize)>,
    ) -> Result<X11ServerMessage, X11Error> {
        loop {
            let desired = packet_length(&self.incoming, reply)?;
            if self.incoming.len() == desired {
                let (header, additional) = take_packet(&mut self.incoming);
                return decode_server_packet(header, additional);
            }
            let mut scratch = [0u8; READ_SCRATCH_BYTES];
            let wanted = (desired - self.incoming.len()).min(READ_SCRATCH_BYTES);
            let stream = self.stream.as_mut().ok_or(X11Error::Closed)?;
            match stream.read(&mut scratch[..wanted]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "X11 packet ended early",
                    )
                    .into());
                }
                Ok(count) => self.incoming.extend_from_slice(&scratch[..count]),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }

    fn read_poll_packet(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<([u8; SERVER_PACKET_BYTES], Vec<u8>)>, X11Error> {
        let stream = self.stream.as_mut().ok_or(X11Error::Closed)?;
        let previous_timeout = stream.read_timeout()?;
        let immediate = timeout.is_zero();
        if immediate {
            stream.set_nonblocking(true)?;
        }
        let started = Instant::now();
        let incoming = &mut self.incoming;
        let result = (|| -> Result<_, X11Error> {
            let mut attempts = 0usize;
            loop {
                let desired = packet_length(incoming, None)?;
                if incoming.len() == desired {
                    return Ok(Some(take_packet(incoming)));
                }
                if immediate {
                    if attempts == MAX_IMMEDIATE_READS {
                        return Ok(None);
                    }
                } else {
                    let remaining = timeout
                        .checked_sub(started.elapsed())
                        .filter(|time| !time.is_zero());
                    let Some(remaining) = remaining else {
                        return Ok(None);
                    };
                    stream.set_read_timeout(Some(remaining))?;
                }
                attempts += 1;
                let mut scratch = [0u8; READ_SCRATCH_BYTES];
                let wanted = (desired - incoming.len()).min(READ_SCRATCH_BYTES);
                match stream.read(&mut scratch[..wanted]) {
                    Ok(0) => {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "X11 packet ended early",
                        )
                        .into());
                    }
                    Ok(count) => incoming.extend_from_slice(&scratch[..count]),
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                        ) =>
                    {
                        return Ok(None);
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        })();
        let restore_mode = if immediate {
            stream.set_nonblocking(false)
        } else {
            Ok(())
        };
        let restore_timeout = stream.set_read_timeout(previous_timeout);
        // Original framing/read failure takes precedence; restoration failure is otherwise
        // terminal.
        let packet = result?;
        restore_mode?;
        restore_timeout?;
        Ok(packet)
    }

    fn close_with<T>(&mut self, error: X11Error) -> Result<T, X11Error> {
        self.stream = None;
        Err(error)
    }
}

// Only the exact outstanding reply named by the caller may exceed the ordinary payload limit.
fn packet_length(incoming: &[u8], reply: Option<(X11Request, usize)>) -> Result<usize, X11Error> {
    if incoming.len() < SERVER_PACKET_BYTES {
        return Ok(SERVER_PACKET_BYTES);
    }
    let variable = incoming[0] == REPLY_TYPE || incoming[0] & EVENT_TYPE_MASK == EVENT_GENERIC;
    let additional = if variable {
        let words = u32::from_le_bytes(
            incoming[REPLY_LENGTH_OFFSET..REPLY_LENGTH_OFFSET + WORD_BYTES]
                .try_into()
                .expect("fixed payload length"),
        );
        usize::try_from(words)
            .ok()
            .and_then(|words| words.checked_mul(WORD_BYTES))
            .ok_or(X11Error::Limit("server payload bytes"))?
    } else {
        0
    };
    let sequence = u16::from_le_bytes([
        incoming[SERVER_SEQUENCE_OFFSET],
        incoming[SERVER_SEQUENCE_OFFSET + 1],
    ]);
    let maximum = reply
        .filter(|(request, _)| incoming[0] == REPLY_TYPE && sequence == request.sequence as u16)
        .map_or(MAX_X11_SERVER_PAYLOAD_BYTES, |(_, maximum)| maximum);
    if additional > maximum {
        return Err(X11Error::Limit("server payload bytes"));
    }
    Ok(SERVER_PACKET_BYTES + additional)
}

fn take_packet(incoming: &mut Vec<u8>) -> ([u8; SERVER_PACKET_BYTES], Vec<u8>) {
    let mut bytes = std::mem::take(incoming);
    let mut header = [0u8; SERVER_PACKET_BYTES];
    header.copy_from_slice(&bytes[..SERVER_PACKET_BYTES]);
    bytes.drain(..SERVER_PACKET_BYTES);
    (header, bytes)
}

fn decode_server_packet(
    bytes: [u8; SERVER_PACKET_BYTES],
    additional: Vec<u8>,
) -> Result<X11ServerMessage, X11Error> {
    let mut cursor = Cursor::new(&bytes);
    let response = cursor.u8()?;
    let detail = cursor.u8()?;
    let sequence = cursor.u16()?;
    match response {
        0 => Ok(X11ServerMessage::Error(X11RequestError {
            code: detail,
            sequence,
            bad_value: cursor.u32()?,
            minor_opcode: cursor.u16()?,
            major_opcode: cursor.u8()?,
        })),
        1 => Ok(X11ServerMessage::Reply(X11Reply {
            sequence,
            header: bytes,
            additional,
        })),
        _ => {
            let event_type = response & EVENT_TYPE_MASK;
            if event_type == EVENT_GENERIC {
                if detail < EXTENSION_MAJOR_OPCODE_MINIMUM
                    || additional.len() > MAX_X11_SERVER_PAYLOAD_BYTES
                    || packet_length(&bytes, None)? != SERVER_PACKET_BYTES + additional.len()
                {
                    return Err(X11Error::Invalid("generic extension event framing"));
                }
                return Ok(X11ServerMessage::Event(X11Event {
                    sequence: Some(sequence),
                    synthetic: response & !EVENT_TYPE_MASK != 0,
                    kind: X11EventKind::Generic(X11GenericEvent {
                        header: bytes,
                        additional,
                    }),
                }));
            }
            if event_type < EVENT_KEY_PRESS {
                return Err(X11Error::Invalid("event type"));
            }
            Ok(X11ServerMessage::Event(decode_event(bytes)?))
        }
    }
}

fn parse_setup(bytes: &[u8]) -> Result<X11Setup, X11Error> {
    if bytes.len() < SERVER_SETUP_FIXED_BYTES {
        return Err(X11Error::Invalid("short setup"));
    }
    let mut cursor = Cursor::new(bytes);
    let release = cursor.u32()?;
    let base = cursor.u32()?;
    let mask = cursor.u32()?;
    let contiguous = mask >> mask.trailing_zeros().min(u32::BITS - 1);
    if mask.count_ones() < MIN_RESOURCE_MASK_BITS
        || base & mask != 0
        || (base | mask) & !RESOURCE_ALLOWED_BITS != 0
        || contiguous & contiguous.wrapping_add(1) != 0
    {
        return Err(X11Error::Invalid("resource ID base/mask"));
    }
    cursor.skip(WORD_BYTES)?; // motion buffer size is not used by this client.
    let vendor_bytes = usize::from(cursor.u16()?);
    let maximum_request_words = cursor.u16()?;
    let screen_count = usize::from(cursor.u8()?);
    let format_count = usize::from(cursor.u8()?);
    let image_little_endian = !protocol_bool(cursor.u8()?)?;
    let bitmap_least_significant_first = !protocol_bool(cursor.u8()?)?;
    let unit = cursor.u8()?;
    let bitmap_pad = cursor.u8()?;
    let minimum_keycode = cursor.u8()?;
    let maximum_keycode = cursor.u8()?;
    cursor.skip(WORD_BYTES)?;
    if screen_count == 0
        || format_count == 0
        || usize::from(maximum_request_words) < CREATE_WINDOW_BYTES / WORD_BYTES
    {
        return Err(X11Error::Invalid("setup counts or request size"));
    }
    if !scanline_bits(unit)
        || !scanline_bits(bitmap_pad)
        || unit > bitmap_pad
        || minimum_keycode < 8
        || maximum_keycode < minimum_keycode
    {
        return Err(X11Error::Invalid("setup bitmap or keycode range"));
    }
    let vendor = cursor.take(vendor_bytes)?.to_vec();
    cursor.skip(padding(vendor_bytes))?;
    let mut formats = Vec::with_capacity(format_count);
    for _ in 0..format_count {
        let data = cursor.take(FORMAT_BYTES)?;
        let mut format = Cursor::new(data);
        let depth = format.u8()?;
        let bits_per_pixel = format.u8()?;
        let scanline_pad = format.u8()?;
        if depth == 0
            || depth > 32
            || !matches!(bits_per_pixel, 1 | 4 | 8 | 16 | 24 | 32)
            || bits_per_pixel < depth
            || !scanline_bits(scanline_pad)
        {
            return Err(X11Error::Invalid("pixmap format"));
        }
        formats.push(X11PixmapFormat {
            depth,
            bits_per_pixel,
            scanline_pad,
        });
    }
    let mut screens = Vec::with_capacity(screen_count);
    let mut screen_metadata = Vec::with_capacity(screen_count);
    for _ in 0..screen_count {
        let mut screen = Cursor::new(cursor.take(SCREEN_BYTES)?);
        let root = screen.u32()?;
        let default_colormap = screen.u32()?;
        let white_pixel = screen.u32()?;
        let black_pixel = screen.u32()?;
        screen.skip(WORD_BYTES)?; // current server event mask.
        let width = screen.u16()?;
        let height = screen.u16()?;
        let width_mm = screen.u16()?;
        let height_mm = screen.u16()?;
        screen.skip(2 * std::mem::size_of::<u16>())?; // colormap count bounds.
        let root_visual = screen.u32()?;
        let backing_store = screen.u8()?;
        protocol_bool(screen.u8()?)?;
        let root_depth = screen.u8()?;
        let depth_count = usize::from(screen.u8()?);
        if root == 0
            || default_colormap == 0
            || root_visual == 0
            || width == 0
            || height == 0
            || backing_store > 2
            || root_depth == 0
            || root_depth > 32
            || depth_count == 0
        {
            return Err(X11Error::Invalid("root screen"));
        }
        let mut selected = None;
        let mut visuals = Vec::new();
        for _ in 0..depth_count {
            let mut depth_data = Cursor::new(cursor.take(DEPTH_BYTES)?);
            let depth = depth_data.u8()?;
            depth_data.skip(1)?;
            let count = usize::from(depth_data.u16()?);
            if depth == 0 || depth > 32 {
                return Err(X11Error::Invalid("setup depth"));
            }
            for _ in 0..count {
                let mut visual = Cursor::new(cursor.take(VISUAL_BYTES)?);
                let id = visual.u32()?;
                let class = visual.u8()?;
                let bits_per_rgb = visual.u8()?;
                let colormap_entries = visual.u16()?;
                let red_mask = visual.u32()?;
                let green_mask = visual.u32()?;
                let blue_mask = visual.u32()?;
                if id == 0 || class > 5 || bits_per_rgb == 0 || colormap_entries == 0 {
                    return Err(X11Error::Invalid("visual metadata"));
                }
                let described = X11Visual {
                    id,
                    class,
                    depth,
                    bits_per_rgb,
                    colormap_entries,
                    red_mask,
                    green_mask,
                    blue_mask,
                };
                visuals.push(described);
                if id == root_visual {
                    if selected.is_some() || depth != root_depth {
                        return Err(X11Error::Invalid("root visual/depth"));
                    }
                    selected = Some(described);
                }
            }
        }
        let visual = selected.ok_or(X11Error::Invalid("missing root visual"))?;
        if !formats.iter().any(|format| format.depth == root_depth) {
            return Err(X11Error::Invalid("missing root pixmap format"));
        }
        screens.push(X11Screen {
            root,
            default_colormap,
            white_pixel,
            black_pixel,
            width,
            height,
            visual,
        });
        screen_metadata.push(X11ScreenMetadata {
            width_mm,
            height_mm,
            visuals,
        });
    }
    if cursor.remaining() != 0 {
        return Err(X11Error::Invalid("trailing setup bytes"));
    }
    Ok(X11Setup {
        release,
        resource_id_base: base,
        resource_id_mask: mask,
        maximum_request_words,
        vendor,
        image_little_endian,
        bitmap_least_significant_first,
        bitmap_scanline_unit: unit,
        bitmap_scanline_pad: bitmap_pad,
        minimum_keycode,
        maximum_keycode,
        formats,
        screens,
        screen_metadata,
    })
}

fn decode_event(bytes: [u8; SERVER_PACKET_BYTES]) -> Result<X11Event, X11Error> {
    let mut cursor = Cursor::new(&bytes);
    let response = cursor.u8()?;
    let detail = cursor.u8()?;
    let sequence = cursor.u16()?;
    let event_type = response & EVENT_TYPE_MASK;
    let kind = match event_type {
        EVENT_KEY_PRESS | EVENT_KEY_RELEASE | EVENT_BUTTON_PRESS | EVENT_BUTTON_RELEASE
        | EVENT_MOTION => {
            let kind = match event_type {
                EVENT_KEY_PRESS => X11InputKind::KeyPress,
                EVENT_KEY_RELEASE => X11InputKind::KeyRelease,
                EVENT_BUTTON_PRESS => X11InputKind::ButtonPress,
                EVENT_BUTTON_RELEASE => X11InputKind::ButtonRelease,
                _ => X11InputKind::Motion,
            };
            X11EventKind::Input(X11InputEvent {
                kind,
                detail,
                time_ms: cursor.u32()?,
                root: cursor.u32()?,
                window: cursor.u32()?,
                child: cursor.u32()?,
                root_x: cursor.i16()?,
                root_y: cursor.i16()?,
                x: cursor.i16()?,
                y: cursor.i16()?,
                state: cursor.u16()?,
                same_screen: protocol_bool(cursor.u8()?)?,
            })
        }
        EVENT_ENTER_WINDOW | EVENT_LEAVE_WINDOW => {
            let time_ms = cursor.u32()?;
            let root = cursor.u32()?;
            let window = cursor.u32()?;
            let child = cursor.u32()?;
            let root_x = cursor.i16()?;
            let root_y = cursor.i16()?;
            let x = cursor.i16()?;
            let y = cursor.i16()?;
            let state = cursor.u16()?;
            let mode = cursor.u8()?;
            let flags = cursor.u8()?;
            X11EventKind::Crossing(X11CrossingEvent {
                entered: event_type == EVENT_ENTER_WINDOW,
                detail,
                time_ms,
                root,
                window,
                child,
                root_x,
                root_y,
                x,
                y,
                state,
                mode,
                focus: flags & CROSSING_FOCUS_FLAG != 0,
                same_screen: flags & CROSSING_SAME_SCREEN_FLAG != 0,
            })
        }
        EVENT_FOCUS_IN | EVENT_FOCUS_OUT => X11EventKind::Focus {
            window: cursor.u32()?,
            focused: event_type == EVENT_FOCUS_IN,
            detail,
            mode: cursor.u8()?,
        },
        EVENT_EXPOSE => X11EventKind::Expose {
            window: cursor.u32()?,
            x: cursor.u16()?,
            y: cursor.u16()?,
            width: cursor.u16()?,
            height: cursor.u16()?,
            remaining: cursor.u16()?,
        },
        EVENT_DESTROY => X11EventKind::Destroy {
            event_window: cursor.u32()?,
            window: cursor.u32()?,
        },
        EVENT_MAP => X11EventKind::Map {
            event_window: cursor.u32()?,
            window: cursor.u32()?,
            override_redirect: protocol_bool(cursor.u8()?)?,
        },
        EVENT_UNMAP => X11EventKind::Unmap {
            event_window: cursor.u32()?,
            window: cursor.u32()?,
            from_configure: protocol_bool(cursor.u8()?)?,
        },
        EVENT_REPARENT => X11EventKind::Reparent {
            event_window: cursor.u32()?,
            window: cursor.u32()?,
            parent: cursor.u32()?,
            x: cursor.i16()?,
            y: cursor.i16()?,
            override_redirect: protocol_bool(cursor.u8()?)?,
        },
        EVENT_CONFIGURE => X11EventKind::Configure {
            event_window: cursor.u32()?,
            window: cursor.u32()?,
            above_sibling: cursor.u32()?,
            geometry: X11WindowGeometry {
                x: cursor.i16()?,
                y: cursor.i16()?,
                width: cursor.u16()?,
                height: cursor.u16()?,
            },
            border_width: cursor.u16()?,
            override_redirect: protocol_bool(cursor.u8()?)?,
        },
        EVENT_PROPERTY_NOTIFY => {
            let window = cursor.u32()?;
            let atom = cursor.u32()?;
            let time_ms = cursor.u32()?;
            let state = match cursor.u8()? {
                0 => X11PropertyState::NewValue,
                1 => X11PropertyState::Deleted,
                _ => return Err(X11Error::Invalid("property notification state")),
            };
            X11EventKind::PropertyChanged {
                window,
                atom,
                time_ms,
                state,
            }
        }
        EVENT_SELECTION_CLEAR => X11EventKind::SelectionCleared {
            time_ms: cursor.u32()?,
            owner_window: cursor.u32()?,
            selection: cursor.u32()?,
        },
        EVENT_SELECTION_REQUEST => {
            let time_ms = cursor.u32()?;
            let owner_window = cursor.u32()?;
            let requestor_window = cursor.u32()?;
            let selection = cursor.u32()?;
            let target = cursor.u32()?;
            let property = cursor.u32()?;
            X11EventKind::SelectionRequested(X11SelectionRequestEvent {
                time_ms,
                owner_window,
                requestor_window,
                selection,
                target,
                property: if property == 0 { None } else { Some(property) },
            })
        }
        EVENT_SELECTION_NOTIFY => {
            let time_ms = cursor.u32()?;
            let requestor_window = cursor.u32()?;
            let selection = cursor.u32()?;
            let target = cursor.u32()?;
            let property = cursor.u32()?;
            X11EventKind::SelectionNotified(X11SelectionNotifyEvent {
                time_ms,
                requestor_window,
                selection,
                target,
                property: if property == 0 { None } else { Some(property) },
            })
        }
        EVENT_MAPPING_NOTIFY => {
            let kind = match cursor.u8()? {
                MAPPING_REQUEST_MODIFIER => X11MappingKind::Modifier,
                MAPPING_REQUEST_KEYBOARD => X11MappingKind::Keyboard,
                MAPPING_REQUEST_POINTER => X11MappingKind::Pointer,
                raw => X11MappingKind::Unknown(raw),
            };
            X11EventKind::MappingChanged(X11MappingChange {
                kind,
                first_keycode: cursor.u8()?,
                count: cursor.u8()?,
            })
        }
        EVENT_CLIENT_MESSAGE => {
            if !matches!(detail, 8 | 16 | 32) {
                return Err(X11Error::Invalid("client message format"));
            }
            let window = cursor.u32()?;
            let message_type = cursor.u32()?;
            let mut data = [0u8; CLIENT_MESSAGE_BYTES];
            data.copy_from_slice(cursor.take(CLIENT_MESSAGE_BYTES)?);
            X11EventKind::ClientMessage {
                window,
                message_type,
                format: detail,
                data,
            }
        }
        _ => X11EventKind::Opaque { event_type, bytes },
    };
    Ok(X11Event {
        sequence: if event_type == EVENT_KEYMAP {
            None
        } else {
            Some(sequence)
        },
        synthetic: response & SYNTHETIC_EVENT_BIT != 0,
        kind,
    })
}

fn protocol_bool(value: u8) -> Result<bool, X11Error> {
    match value {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(X11Error::Invalid("protocol boolean")),
    }
}

fn scanline_bits(value: u8) -> bool {
    matches!(value, 8 | 16 | 32)
}

fn padding(length: usize) -> usize {
    (WORD_BYTES - length % WORD_BYTES) % WORD_BYTES
}

fn pad(bytes: &mut Vec<u8>) {
    bytes.resize(bytes.len() + padding(bytes.len()), 0);
}

fn put_u16(bytes: &mut Vec<u8>, value: u16) {
    bytes.extend(value.to_le_bytes());
}

fn put_u32(bytes: &mut Vec<u8>, value: u32) {
    bytes.extend(value.to_le_bytes());
}

fn request(opcode: u8, detail: u8, total_bytes: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(total_bytes);
    bytes.push(opcode);
    bytes.push(detail);
    put_u16(&mut bytes, (total_bytes / WORD_BYTES) as u16);
    bytes
}

struct Cursor<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    fn remaining(&self) -> usize {
        self.bytes.len() - self.position
    }

    fn take(&mut self, count: usize) -> Result<&'a [u8], X11Error> {
        let end = self
            .position
            .checked_add(count)
            .ok_or(X11Error::Invalid("field length overflow"))?;
        let bytes = self
            .bytes
            .get(self.position..end)
            .ok_or(X11Error::Invalid("truncated field"))?;
        self.position = end;
        Ok(bytes)
    }

    fn skip(&mut self, count: usize) -> Result<(), X11Error> {
        self.take(count).map(|_| ())
    }

    fn u8(&mut self) -> Result<u8, X11Error> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, X11Error> {
        let bytes = self.take(std::mem::size_of::<u16>())?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    fn be_u16(&mut self) -> Result<u16, X11Error> {
        let bytes = self.take(std::mem::size_of::<u16>())?;
        Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    fn i16(&mut self) -> Result<i16, X11Error> {
        Ok(self.u16()? as i16)
    }

    fn u32(&mut self) -> Result<u32, X11Error> {
        let bytes = self.take(std::mem::size_of::<u32>())?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn u64(&mut self) -> Result<u64, X11Error> {
        let bytes = self.take(std::mem::size_of::<u64>())?;
        Ok(u64::from_le_bytes(
            bytes.try_into().expect("checked eight-byte field"),
        ))
    }
}
const CORE_UNMAP_WINDOW_OPCODE: u8 = 10;
const CORE_REPARENT_WINDOW_OPCODE: u8 = 7;
const CORE_GET_GEOMETRY_OPCODE: u8 = 14;
const CORE_QUERY_TREE_OPCODE: u8 = 15;
const CORE_QUERY_POINTER_OPCODE: u8 = 38;
const CORE_GET_MOTION_EVENTS_OPCODE: u8 = 39;
const CORE_GET_MOTION_EVENTS_BYTES: usize = 16;
const CORE_TIME_COORD_BYTES: usize = 8;
const CORE_TRANSLATE_COORDINATES_OPCODE: u8 = 40;
const CORE_BELL_OPCODE: u8 = 104;
const CORE_STACK_MASK: u16 = 1 << 6;
const CORE_SIBLING_MASK: u16 = 1 << 5;
const CORE_OVERRIDE_REDIRECT_MASK: u32 = 1 << 9;
const CORE_BACKGROUND_PIXMAP_MASK: u32 = 1 << 0;
const CORE_BACKGROUND_PIXEL_MASK: u32 = 1 << 1;
const CORE_BACKGROUND_PIXMAP_NONE: u32 = 0;
const CORE_BACKGROUND_PARENT_RELATIVE: u32 = 1;
const CORE_INPUT_ONLY_CLASS: u16 = 2;
const CORE_REPLY_DATA_OFFSET: usize = 8;
const CORE_REPARENT_BYTES: usize = 16;
const CORE_CONFIGURE_FIXED_BYTES: usize = 12;
const CORE_CHANGE_ATTRIBUTE_BYTES: usize = 16;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11StackMode {
    Above,
    Below,
    TopIf,
    BottomIf,
    Opposite,
}

impl X11StackMode {
    fn wire(self) -> u32 {
        match self {
            Self::Above => 0,
            Self::Below => 1,
            Self::TopIf => 2,
            Self::BottomIf => 3,
            Self::Opposite => 4,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11WindowMapState {
    Unmapped,
    Unviewable,
    Viewable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11GeometryObservation {
    pub window: X11PeerWindow,
    pub request: X11Request,
    pub root: X11PeerWindow,
    pub depth: u8,
    pub geometry: X11WindowGeometry,
    pub border_width: u16,
}

#[derive(Clone, Debug)]
pub struct X11TreeObservation {
    pub window: X11PeerWindow,
    pub request: X11Request,
    pub root: X11PeerWindow,
    pub parent: Option<X11PeerWindow>,
    pub children: Vec<X11PeerWindow>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11PointerObservation {
    pub window: X11PeerWindow,
    pub request: X11Request,
    pub root: X11PeerWindow,
    pub child: Option<X11PeerWindow>,
    pub same_screen: bool,
    pub root_x: i16,
    pub root_y: i16,
    pub x: i16,
    pub y: i16,
    pub modifiers: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11CoordinateObservation {
    pub source: X11PeerWindow,
    pub destination: X11PeerWindow,
    pub request: X11Request,
    pub child: Option<X11PeerWindow>,
    pub same_screen: bool,
    pub x: i16,
    pub y: i16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11WindowAttributes {
    pub window: X11PeerWindow,
    pub request: X11Request,
    pub visual_id: u32,
    pub input_only: bool,
    pub bit_gravity: u8,
    pub window_gravity: u8,
    pub backing_store: u8,
    pub backing_planes: u32,
    pub backing_pixel: u32,
    pub save_under: bool,
    pub map_is_installed: bool,
    pub map_state: X11WindowMapState,
    pub override_redirect: bool,
    pub colormap: u32,
    pub all_event_masks: u32,
    pub your_event_mask: u32,
    pub do_not_propagate_mask: u16,
}

#[derive(Clone, Debug)]
pub enum X11WindowBackground {
    None,
    Solid(crate::color::GdkRgba),
    /// ParentRelative when the parent has the same depth, else None, as X requires.
    ParentRelative,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11SimulatedInputKind {
    KeyPress,
    KeyRelease,
    ButtonPress,
    ButtonRelease,
}

impl X11SimulatedInputKind {
    fn event_type(self) -> u8 {
        match self {
            Self::KeyPress => EVENT_KEY_PRESS,
            Self::KeyRelease => EVENT_KEY_RELEASE,
            Self::ButtonPress => EVENT_BUTTON_PRESS,
            Self::ButtonRelease => EVENT_BUTTON_RELEASE,
        }
    }

    // Core event masks: KeyPress, KeyRelease, ButtonPress and ButtonRelease are bits 0..3.
    fn event_mask(self) -> u32 {
        1 << (self.event_type() - EVENT_KEY_PRESS)
    }
}

// One worker operation owns translation, optional warp, SendEvent and synchronization.
// Acceptance is not delivery to an application.
#[derive(Clone, Copy, Debug)]
pub struct X11SimulatedInput {
    pub kind: X11SimulatedInputKind,
    pub detail: u8,
    pub modifiers: u16,
    pub x: i16,
    pub y: i16,
    pub warp: bool,
}

#[derive(Clone, Debug)]
pub enum X11CoreWindowOperation {
    SyncRendering,
    SimulateInputPair(X11SimulatedInput),
    SimulateInput(X11SimulatedInput),
    Unmap,
    Move {
        x: i16,
        y: i16,
    },
    Resize {
        width: u16,
        height: u16,
    },
    Stack {
        sibling: Option<X11PeerWindow>,
        mode: X11StackMode,
    },
    Reparent {
        parent: X11PeerWindow,
        x: i16,
        y: i16,
    },
    Geometry,
    Screen,
    Visual,
    GlxVisualConfig,
    Tree,
    Attributes,
    Pointer,
    MotionHistory {
        start: u32,
        stop: u32,
    },
    Translate {
        destination: Option<X11PeerWindow>,
        x: i16,
        y: i16,
    },
    SetOverrideRedirect(bool),
    SetEvents(X11EventMask),
    SetBackground(X11WindowBackground),
    Bell(i8),
}

#[derive(Debug)]
pub enum X11CoreWindowResult {
    /// The operation completed and was confirmed by a core barrier.
    Done,
    Screen(X11Screen),
    Visual(X11Visual),
    GlxVisualConfig(X11GlxVisualConfig),
    Sent(X11Request),
    Geometry(X11GeometryObservation),
    Tree(X11TreeObservation),
    Attributes(X11WindowAttributes),
    Pointer(X11PointerObservation),
    MotionHistory(X11MotionHistoryObservation),
    Coordinates(X11CoordinateObservation),
}

impl X11Connection {
    // Send a synthetic event at the translated root position, then synchronize; a server error
    // for the warp or the SendEvent fails the operation.
    fn simulate_window_input(
        &mut self,
        window: X11Window,
        input: X11SimulatedInput,
    ) -> Result<(), X11Error> {
        let peer = self.peer_window(window.id)?;
        let root = self.query_window_geometry(peer)?.root;
        let coordinates = self.translate_window_coordinates(peer, root, input.x, input.y)?;
        let mut sent = Vec::new();
        if input.warp {
            sent.push(self.warp_pointer(window.id, input.x, input.y)?);
        }
        let mut bytes = request(OPCODE_SEND_EVENT, 1, SEND_EVENT_BYTES);
        put_u32(&mut bytes, window.id);
        put_u32(&mut bytes, input.kind.event_mask());
        bytes.extend([input.kind.event_type(), input.detail, 0, 0]);
        put_u32(&mut bytes, 0);
        put_u32(&mut bytes, root.id);
        put_u32(&mut bytes, window.id);
        put_u32(&mut bytes, coordinates.child.unwrap_or(peer).id);
        for value in [coordinates.x, coordinates.y, input.x, input.y] {
            put_u16(&mut bytes, value as u16);
        }
        put_u16(&mut bytes, input.modifiers);
        bytes.extend([u8::from(coordinates.same_screen), 0]);
        sent.push(self.send(&bytes)?);
        self.confirm(&sent)
    }

    fn warp_pointer(&mut self, destination: u32, x: i16, y: i16) -> Result<X11Request, X11Error> {
        let mut bytes = request(DESKTOP_WARP_POINTER_OPCODE, 0, DESKTOP_WARP_POINTER_BYTES);
        put_u32(&mut bytes, 0);
        put_u32(&mut bytes, destination);
        for value in [0, 0, 0, 0, x, y] {
            put_u16(&mut bytes, value as u16);
        }
        self.send(&bytes)
    }

    // The X11 GTK utility reads and discards one default-root pixel; read raw data without
    // TrueColor decoding so indexed roots get the same barrier.
    fn synchronize_rendering(&mut self) -> Result<(), X11Error> {
        const DEPTH_OFFSET: usize = 1;
        const VISUAL_OFFSET: usize = 8;
        let screen = self.screen();
        let pixel = X11WindowGeometry {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
        let request = self.send(&pixel::readback_request(self.root_peer(), pixel))?;
        let reply = self.await_reply_with_limit(request, None, WORD_BYTES)?;
        let mut fields = Cursor::new(&reply.header);
        fields.skip(VISUAL_OFFSET)?;
        if reply.header[DEPTH_OFFSET] != screen.visual.depth
            || fields.u32()? != screen.visual.id
            || reply.additional.len() != WORD_BYTES
        {
            return Err(X11Error::Invalid("render synchronization image reply"));
        }
        Ok(())
    }

    // Opaque colors encodable in the window visual become a background pixel; anything else
    // falls back to no background, as in GTK.
    fn set_window_background(
        &mut self,
        window: X11Window,
        background: X11WindowBackground,
    ) -> Result<(), X11Error> {
        let mut pixel = None;
        if let X11WindowBackground::Solid(color) = background {
            if [color.red, color.green, color.blue, color.alpha]
                .into_iter()
                .any(|channel| !channel.is_finite() || !(0.0..=1.0).contains(&channel))
            {
                return Err(X11Error::Invalid("background color channels"));
            }
            if color.alpha == 1.0 {
                let (_, _, visual) = self.drawable_visual(self.peer_window(window.id)?)?;
                pixel = pixel::background_pixel(visual, color).ok();
            }
        }
        let mut pixmap = CORE_BACKGROUND_PIXMAP_NONE;
        if matches!(background, X11WindowBackground::ParentRelative) {
            let peer = self.peer_window(window.id)?;
            let depth = self.query_window_geometry(peer)?.depth;
            if let Some(parent) = self.query_window_tree(peer)?.parent {
                if self.query_window_geometry(parent)?.depth == depth {
                    pixmap = CORE_BACKGROUND_PARENT_RELATIVE;
                }
            }
        }
        let mut bytes = request(
            OPCODE_CHANGE_WINDOW_ATTRIBUTES,
            0,
            CORE_CHANGE_ATTRIBUTE_BYTES,
        );
        put_u32(&mut bytes, window.id);
        put_u32(
            &mut bytes,
            if pixel.is_some() {
                CORE_BACKGROUND_PIXEL_MASK
            } else {
                CORE_BACKGROUND_PIXMAP_MASK
            },
        );
        put_u32(&mut bytes, pixel.unwrap_or(pixmap));
        let write = self.send(&bytes)?;
        self.confirm(&[write])
    }

    /// Core replies retain their exact request identity. Writes prove dispatch only;
    /// window-manager adoption, MapNotify and visible presentation stay distinct.
    pub fn window_core_operation(
        &mut self,
        window: X11Window,
        operation: X11CoreWindowOperation,
    ) -> Result<X11CoreWindowResult, X11Error> {
        self.check_window(window)?;
        let peer = self.peer_window(window.id)?;
        let done = |result: Result<(), X11Error>| result.map(|()| X11CoreWindowResult::Done);
        match operation {
            X11CoreWindowOperation::SyncRendering => done(self.synchronize_rendering()),
            X11CoreWindowOperation::SimulateInputPair(input) => {
                let release = match input.kind {
                    X11SimulatedInputKind::KeyPress => X11SimulatedInputKind::KeyRelease,
                    X11SimulatedInputKind::ButtonPress => X11SimulatedInputKind::ButtonRelease,
                    _ => return Err(X11Error::Invalid("input pair requires a press")),
                };
                self.simulate_window_input(window, input)?;
                let release = X11SimulatedInput {
                    kind: release,
                    ..input
                };
                done(self.simulate_window_input(window, release))
            }
            X11CoreWindowOperation::SimulateInput(input) => {
                done(self.simulate_window_input(window, input))
            }
            X11CoreWindowOperation::Move { x, y } => self
                .configure_core_fields(window, Some((x, y)), None)
                .map(X11CoreWindowResult::Sent),
            X11CoreWindowOperation::Resize { width, height } => self
                .configure_core_fields(window, None, Some((width, height)))
                .map(X11CoreWindowResult::Sent),
            X11CoreWindowOperation::Unmap => self
                .resource_request(CORE_UNMAP_WINDOW_OPCODE, window.id)
                .map(X11CoreWindowResult::Sent),
            X11CoreWindowOperation::Stack { sibling, mode } => self
                .stack_window(window, sibling, mode)
                .map(X11CoreWindowResult::Sent),
            X11CoreWindowOperation::Reparent { parent, x, y } => self
                .reparent_window(window, parent, x, y)
                .map(X11CoreWindowResult::Sent),
            X11CoreWindowOperation::Screen => {
                let geometry = self.query_window_geometry(peer)?;
                self.setup_root_screen(geometry.root.id)
                    .map(|(_, screen)| X11CoreWindowResult::Screen(screen))
                    .ok_or(X11Error::Unsupported("window screen root"))
            }
            X11CoreWindowOperation::GlxVisualConfig => self
                .glx_visual_config(window)
                .map(X11CoreWindowResult::GlxVisualConfig),
            X11CoreWindowOperation::Visual => self
                .drawable_visual(peer)
                .map(|(_, _, visual)| X11CoreWindowResult::Visual(visual)),
            X11CoreWindowOperation::Geometry => self
                .query_window_geometry(peer)
                .map(X11CoreWindowResult::Geometry),
            X11CoreWindowOperation::Tree => {
                self.query_window_tree(peer).map(X11CoreWindowResult::Tree)
            }
            X11CoreWindowOperation::Attributes => self
                .query_window_attributes(peer)
                .map(X11CoreWindowResult::Attributes),
            X11CoreWindowOperation::Pointer => self
                .query_window_pointer(peer)
                .map(X11CoreWindowResult::Pointer),
            X11CoreWindowOperation::MotionHistory { start, stop } => self
                .query_motion_history(peer, start, stop)
                .map(X11CoreWindowResult::MotionHistory),
            X11CoreWindowOperation::Translate { destination, x, y } => {
                let destination = match destination {
                    Some(destination) => destination,
                    None => self.query_window_geometry(peer)?.root,
                };
                self.translate_window_coordinates(peer, destination, x, y)
                    .map(X11CoreWindowResult::Coordinates)
            }
            X11CoreWindowOperation::SetEvents(events) => self
                .set_window_event_mask(window, events)
                .map(X11CoreWindowResult::Sent),
            X11CoreWindowOperation::SetBackground(background) => {
                done(self.set_window_background(window, background))
            }
            X11CoreWindowOperation::SetOverrideRedirect(value) => {
                let mut bytes = request(
                    OPCODE_CHANGE_WINDOW_ATTRIBUTES,
                    0,
                    CORE_CHANGE_ATTRIBUTE_BYTES,
                );
                put_u32(&mut bytes, window.id);
                put_u32(&mut bytes, CORE_OVERRIDE_REDIRECT_MASK);
                put_u32(&mut bytes, u32::from(value));
                self.send(&bytes).map(X11CoreWindowResult::Sent)
            }
            X11CoreWindowOperation::Bell(percent) => {
                if !(-100..=100).contains(&percent) {
                    return Err(X11Error::Invalid("bell percent"));
                }
                self.send(&request(CORE_BELL_OPCODE, percent as u8, WORD_BYTES))
                    .map(X11CoreWindowResult::Sent)
            }
        }
    }

    fn configure_core_fields(
        &mut self,
        window: X11Window,
        position: Option<(i16, i16)>,
        size: Option<(u16, u16)>,
    ) -> Result<X11Request, X11Error> {
        const POSITION_MASK: u16 = 0x0003;
        const SIZE_MASK: u16 = 0x000c;
        const PAIRED_VALUE_BYTES: usize = WORD_BYTES * 2;
        self.check_window(window)?;
        if size.is_some_and(|(width, height)| width == 0 || height == 0) {
            return Err(X11Error::Invalid("zero configured dimension"));
        }
        let length = CORE_CONFIGURE_FIXED_BYTES
            + PAIRED_VALUE_BYTES * (usize::from(position.is_some()) + usize::from(size.is_some()));
        let mut bytes = request(OPCODE_CONFIGURE_WINDOW, 0, length);
        put_u32(&mut bytes, window.id);
        put_u16(
            &mut bytes,
            if position.is_some() { POSITION_MASK } else { 0 }
                | if size.is_some() { SIZE_MASK } else { 0 },
        );
        put_u16(&mut bytes, 0);
        if let Some((x, y)) = position {
            put_u32(&mut bytes, u32::from(x as u16));
            put_u32(&mut bytes, u32::from(y as u16));
        }
        if let Some((width, height)) = size {
            put_u32(&mut bytes, u32::from(width));
            put_u32(&mut bytes, u32::from(height));
        }
        self.send(&bytes)
    }

    pub fn stack_window(
        &mut self,
        window: X11Window,
        sibling: Option<X11PeerWindow>,
        mode: X11StackMode,
    ) -> Result<X11Request, X11Error> {
        self.check_window(window)?;
        if let Some(sibling) = sibling {
            self.check_peer(sibling)?;
            if sibling.id == window.id {
                return Err(X11Error::Invalid("same stack sibling"));
            }
        }
        let size =
            CORE_CONFIGURE_FIXED_BYTES + WORD_BYTES + usize::from(sibling.is_some()) * WORD_BYTES;
        let mut bytes = request(OPCODE_CONFIGURE_WINDOW, 0, size);
        put_u32(&mut bytes, window.id);
        put_u16(
            &mut bytes,
            CORE_STACK_MASK
                | if sibling.is_some() {
                    CORE_SIBLING_MASK
                } else {
                    0
                },
        );
        put_u16(&mut bytes, 0);
        if let Some(sibling) = sibling {
            put_u32(&mut bytes, sibling.id);
        }
        put_u32(&mut bytes, mode.wire());
        self.send(&bytes)
    }

    pub fn reparent_window(
        &mut self,
        window: X11Window,
        parent: X11PeerWindow,
        x: i16,
        y: i16,
    ) -> Result<X11Request, X11Error> {
        self.check_window(window)?;
        self.check_peer(parent)?;
        if window.id == parent.id {
            return Err(X11Error::Invalid("same reparent window"));
        }
        let mut bytes = request(CORE_REPARENT_WINDOW_OPCODE, 0, CORE_REPARENT_BYTES);
        put_u32(&mut bytes, window.id);
        put_u32(&mut bytes, parent.id);
        put_u16(&mut bytes, x as u16);
        put_u16(&mut bytes, y as u16);
        self.send(&bytes)
    }

    pub fn query_window_geometry(
        &mut self,
        window: X11PeerWindow,
    ) -> Result<X11GeometryObservation, X11Error> {
        self.check_peer(window)?;
        let request = self.resource_request(CORE_GET_GEOMETRY_OPCODE, window.id)?;
        let reply = self.await_core_reply(request)?;
        if !reply.additional.is_empty() {
            return self.close_with(X11Error::Invalid("geometry reply length"));
        }
        let mut fields = Cursor::new(&reply.header);
        fields.skip(CORE_REPLY_DATA_OFFSET)?;
        let root = self.peer_window(fields.u32()?)?;
        let geometry = X11WindowGeometry {
            x: fields.i16()?,
            y: fields.i16()?,
            width: fields.u16()?,
            height: fields.u16()?,
        };
        if geometry.width == 0 || geometry.height == 0 {
            return self.close_with(X11Error::Invalid("zero observed geometry"));
        }
        Ok(X11GeometryObservation {
            window,
            request,
            root,
            depth: reply.header[1],
            geometry,
            border_width: fields.u16()?,
        })
    }

    pub fn query_window_tree(
        &mut self,
        window: X11PeerWindow,
    ) -> Result<X11TreeObservation, X11Error> {
        self.check_peer(window)?;
        let request = self.resource_request(CORE_QUERY_TREE_OPCODE, window.id)?;
        let reply = self.await_core_reply(request)?;
        let mut fields = Cursor::new(&reply.header);
        fields.skip(CORE_REPLY_DATA_OFFSET)?;
        let root = self.peer_window(fields.u32()?)?;
        let parent = fields.u32()?;
        let count = usize::from(fields.u16()?);
        if reply.additional.len() != count * WORD_BYTES {
            return self.close_with(X11Error::Invalid("query tree reply length"));
        }
        let children = reply
            .additional
            .chunks_exact(WORD_BYTES)
            .map(|id| self.peer_window(u32::from_le_bytes(id.try_into().expect("word"))))
            .collect::<Result<_, _>>()?;
        Ok(X11TreeObservation {
            window,
            request,
            root,
            parent: if parent == 0 {
                None
            } else {
                Some(self.peer_window(parent)?)
            },
            children,
        })
    }

    pub fn query_window_pointer(
        &mut self,
        window: X11PeerWindow,
    ) -> Result<X11PointerObservation, X11Error> {
        self.check_peer(window)?;
        let request = self.resource_request(CORE_QUERY_POINTER_OPCODE, window.id)?;
        let reply = self.await_core_reply(request)?;
        if !reply.additional.is_empty() || reply.header[1] > 1 {
            return self.close_with(X11Error::Invalid("query pointer reply"));
        }
        let mut fields = Cursor::new(&reply.header);
        fields.skip(CORE_REPLY_DATA_OFFSET)?;
        let root = self.peer_window(fields.u32()?)?;
        let child = fields.u32()?;
        Ok(X11PointerObservation {
            window,
            request,
            root,
            child: if child == 0 {
                None
            } else {
                Some(self.peer_window(child)?)
            },
            same_screen: reply.header[1] != 0,
            root_x: fields.i16()?,
            root_y: fields.i16()?,
            x: fields.i16()?,
            y: fields.i16()?,
            modifiers: fields.u16()?,
        })
    }

    pub fn translate_window_coordinates(
        &mut self,
        source: X11PeerWindow,
        destination: X11PeerWindow,
        x: i16,
        y: i16,
    ) -> Result<X11CoordinateObservation, X11Error> {
        self.check_peer(source)?;
        self.check_peer(destination)?;
        let mut bytes = request(CORE_TRANSLATE_COORDINATES_OPCODE, 0, CORE_REPARENT_BYTES);
        put_u32(&mut bytes, source.id);
        put_u32(&mut bytes, destination.id);
        put_u16(&mut bytes, x as u16);
        put_u16(&mut bytes, y as u16);
        let request = self.send(&bytes)?;
        let reply = self.await_core_reply(request)?;
        if !reply.additional.is_empty() || reply.header[1] > 1 {
            return self.close_with(X11Error::Invalid("translate coordinates reply"));
        }
        let mut fields = Cursor::new(&reply.header);
        fields.skip(CORE_REPLY_DATA_OFFSET)?;
        let child = fields.u32()?;
        Ok(X11CoordinateObservation {
            source,
            destination,
            request,
            child: if child == 0 {
                None
            } else {
                Some(self.peer_window(child)?)
            },
            same_screen: reply.header[1] != 0,
            x: fields.i16()?,
            y: fields.i16()?,
        })
    }

    pub fn query_window_attributes(
        &mut self,
        window: X11PeerWindow,
    ) -> Result<X11WindowAttributes, X11Error> {
        self.check_peer(window)?;
        let request = self.resource_request(OPCODE_GET_WINDOW_ATTRIBUTES, window.id)?;
        let reply = self.await_core_reply(request)?;
        if reply.additional.len() != WINDOW_ATTRIBUTES_ADDITIONAL_BYTES {
            return self.close_with(X11Error::Invalid("window attributes length"));
        }
        let mut fields = Cursor::new(&reply.header);
        fields.skip(CORE_REPLY_DATA_OFFSET)?;
        let visual_id = fields.u32()?;
        let class = fields.u16()?;
        if class != INPUT_OUTPUT_CLASS && class != CORE_INPUT_ONLY_CLASS {
            return self.close_with(X11Error::Invalid("window class"));
        }
        let bit_gravity = fields.u8()?;
        let window_gravity = fields.u8()?;
        let backing_planes = fields.u32()?;
        let backing_pixel = fields.u32()?;
        let save_under = fields.u8()?;
        let map_is_installed = fields.u8()?;
        let map_state = fields.u8()?;
        let override_redirect = fields.u8()?;
        if save_under > 1 || map_is_installed > 1 || override_redirect > 1 || reply.header[1] > 2 {
            return self.close_with(X11Error::Invalid("window attributes enum"));
        }
        let map_state = match map_state {
            0 => X11WindowMapState::Unmapped,
            1 => X11WindowMapState::Unviewable,
            2 => X11WindowMapState::Viewable,
            _ => return self.close_with(X11Error::Invalid("map state")),
        };
        let colormap = fields.u32()?;
        let mut fields = Cursor::new(&reply.additional);
        Ok(X11WindowAttributes {
            window,
            request,
            visual_id,
            input_only: class != INPUT_OUTPUT_CLASS,
            bit_gravity,
            window_gravity,
            backing_store: reply.header[1],
            backing_planes,
            backing_pixel,
            save_under: save_under != 0,
            map_is_installed: map_is_installed != 0,
            map_state,
            override_redirect: override_redirect != 0,
            colormap,
            all_event_masks: fields.u32()?,
            your_event_mask: fields.u32()?,
            do_not_propagate_mask: fields.u16()?,
        })
    }
}
const DESKTOP_WARP_POINTER_OPCODE: u8 = 41;
const DESKTOP_WARP_POINTER_BYTES: usize = 24;
const DESKTOP_UNGRAB_POINTER_OPCODE: u8 = 27;
const DESKTOP_UNGRAB_KEYBOARD_OPCODE: u8 = 32;
const DESKTOP_TIMESTAMP_BYTES: usize = 8;

#[derive(Clone, Debug)]
pub enum X11DesktopOperation {
    ClientMessage {
        destination: X11PeerWindow,
        window: X11PeerWindow,
        message_type: X11Atom,
        payload: [u32; 5],
    },
    /// Send to clients selecting the mask on the destination, rather than its creator.
    /// EWMH/ICCCM requests to a root use SubstructureNotify and SubstructureRedirect.
    SelectedClientMessage {
        destination: X11PeerWindow,
        window: X11PeerWindow,
        message_type: X11Atom,
        payload: [u32; 5],
        event_mask: X11EventMask,
    },
    PeerWindow {
        id: u32,
    },
    Native(X11NativeDesktopOperation),
    PeerGeometry {
        window: X11PeerWindow,
    },
    PeerTree {
        window: X11PeerWindow,
    },
    PeerAttributes {
        window: X11PeerWindow,
    },
    Setup,
    Flush,
    RootGeometry {
        screen: usize,
    },
    RootPointer {
        screen: usize,
    },
    PointerWindowSnapshot {
        screen: usize,
    },
    PeerPointer {
        window: X11PeerWindow,
    },
    RootTree {
        screen: usize,
    },
    ReadProperty {
        window: Option<X11PeerWindow>,
        name: X11AtomName,
    },
    SelectionOwner {
        name: X11AtomName,
    },
    Extension {
        name: X11AtomName,
    },
    Bell,
    Warp {
        screen: usize,
        x: i16,
        y: i16,
    },
    UngrabPointer {
        time: u32,
    },
    UngrabKeyboard {
        time: u32,
    },
}

#[derive(Debug)]
pub enum X11DesktopResult {
    PeerWindow(X11PeerWindow),
    Native(X11NativeDesktopResult),
    Flushed,
    Setup {
        setup: X11Setup,
        selected_screen: usize,
        roots: Vec<X11PeerWindow>,
    },
    Geometry(X11GeometryObservation),
    Pointer(X11PointerObservation),
    /// Root query first, then one observation per descended window.
    PointerWindowSnapshot(Vec<X11PointerObservation>),
    Tree(X11TreeObservation),
    Attributes(X11WindowAttributes),
    Property(Option<X11PropertyReply>),
    SelectionOwner(Option<X11PeerWindow>),
    Extension {
        present: bool,
        opcode: u8,
        first_event: u8,
        first_error: u8,
    },
    Sent(X11Request),
}

impl X11Connection {
    fn send_selected_client_message(
        &mut self,
        destination: X11PeerWindow,
        window: X11PeerWindow,
        message_type: X11Atom,
        payload: [u32; 5],
        event_mask: X11EventMask,
    ) -> Result<X11DesktopResult, X11Error> {
        self.check_peer(destination)?;
        self.check_peer(window)?;
        self.check_atom(message_type)?;
        let mut bytes = request(OPCODE_SEND_EVENT, 0, SEND_EVENT_BYTES);
        put_u32(&mut bytes, destination.id);
        put_u32(&mut bytes, event_mask.bits());
        bytes.push(EVENT_CLIENT_MESSAGE);
        bytes.push(PROPERTY_FORMAT_WORDS);
        put_u16(&mut bytes, 0);
        put_u32(&mut bytes, window.id);
        put_u32(&mut bytes, message_type.id);
        for word in payload {
            put_u32(&mut bytes, word);
        }
        self.send(&bytes).map(X11DesktopResult::Sent)
    }

    /// Setup facts are retained from the actual connection handshake. All other
    /// observations query this same serialized connection and preserve native tokens.
    pub fn desktop_operation(
        &mut self,
        operation: X11DesktopOperation,
    ) -> Result<X11DesktopResult, X11Error> {
        match operation {
            X11DesktopOperation::ClientMessage {
                destination,
                window,
                message_type,
                payload,
            } => self.send_selected_client_message(
                destination,
                window,
                message_type,
                payload,
                X11EventMask(0),
            ),
            X11DesktopOperation::SelectedClientMessage {
                destination,
                window,
                message_type,
                payload,
                event_mask,
            } => self.send_selected_client_message(
                destination,
                window,
                message_type,
                payload,
                event_mask,
            ),
            X11DesktopOperation::PeerWindow { id } => {
                self.peer_window(id).map(X11DesktopResult::PeerWindow)
            }
            X11DesktopOperation::Native(operation) => self
                .native_desktop_extra(operation)
                .map(X11DesktopResult::Native),
            X11DesktopOperation::PeerGeometry { window } => self
                .query_window_geometry(window)
                .map(X11DesktopResult::Geometry),
            X11DesktopOperation::PeerTree { window } => {
                self.query_window_tree(window).map(X11DesktopResult::Tree)
            }
            X11DesktopOperation::PeerAttributes { window } => self
                .query_window_attributes(window)
                .map(X11DesktopResult::Attributes),
            X11DesktopOperation::Flush => {
                if self.stream.is_none() {
                    return Err(X11Error::Closed);
                }
                Ok(X11DesktopResult::Flushed)
            }
            X11DesktopOperation::Setup => Ok(X11DesktopResult::Setup {
                setup: self.setup.clone(),
                selected_screen: self.screen,
                roots: (0..self.setup.screens.len())
                    .map(|screen| self.desktop_root(screen))
                    .collect::<Result<_, _>>()?,
            }),
            X11DesktopOperation::RootGeometry { screen } => {
                let root = self.desktop_root(screen)?;
                self.query_window_geometry(root)
                    .map(X11DesktopResult::Geometry)
            }
            X11DesktopOperation::RootPointer { screen } => {
                let root = self.desktop_root(screen)?;
                self.query_window_pointer(root)
                    .map(X11DesktopResult::Pointer)
            }
            X11DesktopOperation::PointerWindowSnapshot { screen } => self
                .pointer_window_snapshot(screen)
                .map(X11DesktopResult::PointerWindowSnapshot),
            X11DesktopOperation::PeerPointer { window } => self
                .query_window_pointer(window)
                .map(X11DesktopResult::Pointer),
            X11DesktopOperation::RootTree { screen } => {
                let root = self.desktop_root(screen)?;
                self.query_window_tree(root).map(X11DesktopResult::Tree)
            }
            X11DesktopOperation::ReadProperty { window, name } => {
                let window = match window {
                    Some(window) => window,
                    None => self.desktop_root(self.screen)?,
                };
                self.check_peer(window)?;
                let Some(atom) = self.intern_atom(&name, true)? else {
                    return Ok(X11DesktopResult::Property(None));
                };
                self.get_property(
                    window,
                    atom,
                    None,
                    0,
                    (MAX_X11_PROPERTY_BYTES / WORD_BYTES) as u32,
                    false,
                )
                .map(|value| X11DesktopResult::Property(Some(value)))
            }
            X11DesktopOperation::SelectionOwner { name } => {
                let Some(atom) = self.intern_atom(&name, true)? else {
                    return Ok(X11DesktopResult::SelectionOwner(None));
                };
                self.get_selection_owner(atom)
                    .map(|owner| X11DesktopResult::SelectionOwner(owner.window))
            }
            X11DesktopOperation::Extension { name } => {
                let found = self.query_extension(name.as_bytes())?;
                let (opcode, first_event, first_error) = found.unwrap_or_default();
                Ok(X11DesktopResult::Extension {
                    present: found.is_some(),
                    opcode,
                    first_event,
                    first_error,
                })
            }
            X11DesktopOperation::Bell => self
                .send(&request(CORE_BELL_OPCODE, 0, WORD_BYTES))
                .map(X11DesktopResult::Sent),
            X11DesktopOperation::Warp { screen, x, y } => {
                let root = self.desktop_root(screen)?;
                self.warp_pointer(root.id, x, y).map(X11DesktopResult::Sent)
            }
            X11DesktopOperation::UngrabPointer { time }
            | X11DesktopOperation::UngrabKeyboard { time } => {
                let opcode = if matches!(operation, X11DesktopOperation::UngrabPointer { .. }) {
                    DESKTOP_UNGRAB_POINTER_OPCODE
                } else {
                    DESKTOP_UNGRAB_KEYBOARD_OPCODE
                };
                let mut bytes = request(opcode, 0, DESKTOP_TIMESTAMP_BYTES);
                put_u32(&mut bytes, time);
                self.send(&bytes).map(X11DesktopResult::Sent)
            }
        }
    }

    fn desktop_root(&self, screen: usize) -> Result<X11PeerWindow, X11Error> {
        self.peer_window(
            self.setup
                .screens
                .get(screen)
                .ok_or(X11Error::Invalid("screen index"))?
                .root,
        )
    }

    /// QueryExtension: the major opcode and first event and error codes, or None when absent.
    fn query_extension(&mut self, name: &[u8]) -> Result<Option<(u8, u8, u8)>, X11Error> {
        let mut bytes = request(
            OPCODE_QUERY_EXTENSION,
            0,
            QUERY_EXTENSION_FIXED_BYTES + name.len() + padding(name.len()),
        );
        put_u16(&mut bytes, name.len() as u16);
        put_u16(&mut bytes, 0);
        bytes.extend_from_slice(name);
        pad(&mut bytes);
        let token = self.send(&bytes)?;
        let reply = self.await_core_reply(token)?;
        let header = reply.header;
        if !reply.additional.is_empty() || header[EXTENSION_PRESENT_OFFSET] > 1 {
            return self.close_with(X11Error::Invalid("extension reply"));
        }
        if header[EXTENSION_PRESENT_OFFSET] == 0 {
            return Ok(None);
        }
        let opcode = header[EXTENSION_MAJOR_OPCODE_OFFSET];
        if opcode < EXTENSION_MAJOR_OPCODE_MINIMUM {
            return self.close_with(X11Error::Invalid("extension opcode"));
        }
        Ok(Some((
            opcode,
            header[EXTENSION_FIRST_EVENT_OFFSET],
            header[EXTENSION_FIRST_ERROR_OFFSET],
        )))
    }
}

#[derive(Debug)]
pub enum X11WindowHintOperation {
    Replace {
        name: X11AtomName,
        property_type: X11AtomName,
        data: X11PropertyData,
    },
    Delete {
        name: X11AtomName,
    },
    EditWords {
        name: X11AtomName,
        property_type: X11AtomName,
        minimum_words: usize,
        edits: Vec<(usize, u32)>,
        flags: u32,
        clear_flags: u32,
    },
    EditAtoms {
        name: X11AtomName,
        atom: X11AtomName,
        enabled: bool,
    },
}

impl X11Connection {
    /// Replace, delete or edit one window property; the write is confirmed by a core barrier.
    pub fn window_hint_operation(
        &mut self,
        window: X11Window,
        operation: X11WindowHintOperation,
    ) -> Result<(), X11Error> {
        self.check_window(window)?;
        let write = match operation {
            X11WindowHintOperation::Replace {
                name,
                property_type,
                data,
            } => {
                let property = self.resolve_atom(name.as_bytes())?;
                let property_type = self.resolve_atom(property_type.as_bytes())?;
                self.change_property(window, property, property_type, &data)?
            }
            X11WindowHintOperation::Delete { name } => {
                let Some(property) = self.intern_atom(&name, true)? else {
                    return Ok(());
                };
                self.delete_property(self.peer_window(window.id)?, property)?
            }
            X11WindowHintOperation::EditWords {
                name,
                property_type,
                minimum_words,
                edits,
                flags,
                clear_flags,
            } => {
                if !(MOTIF_MINIMUM_WORDS..=X11_NORMAL_SIZE_HINT_WORDS).contains(&minimum_words)
                    || edits
                        .iter()
                        .any(|(index, _)| *index == 0 || *index >= minimum_words)
                {
                    return Err(X11Error::Invalid("hint word edits"));
                }
                let property = self.resolve_atom(name.as_bytes())?;
                let property_type = self.resolve_atom(property_type.as_bytes())?;
                let bounds = (minimum_words, report::MAX_X11_REPORTED_HINT_WORDS);
                self.edit_window_words(window, property, property_type, bounds, |words| {
                    words[0] = (words[0] & !clear_flags) | flags;
                    for (index, value) in edits {
                        words[index] = value;
                    }
                })?
            }
            X11WindowHintOperation::EditAtoms {
                name,
                atom,
                enabled,
            } => {
                let property = self.resolve_atom(name.as_bytes())?;
                let atom = self.resolve_atom(atom.as_bytes())?;
                let atom_type = self.predefined(PREDEFINED_ATOM);
                let bounds = (0, MAX_X11_PROPERTY_BYTES / WORD_BYTES);
                self.edit_window_words(window, property, atom_type, bounds, |words| {
                    if !enabled {
                        words.retain(|word| *word != atom.id);
                    } else if !words.contains(&atom.id) {
                        words.push(atom.id);
                    }
                })?
            }
        };
        self.confirm(&[write])
    }
}

const NATIVE_EXTENSION_VERSION_OPCODE: u8 = 0;
const NATIVE_QUERY_BEST_SIZE_OPCODE: u8 = 97;
const NATIVE_VERSION_REQUEST_BYTES: usize = WORD_BYTES * 3;
const NATIVE_CURSOR_SHAPE_CLASS: u8 = 0;
const NATIVE_CURSOR_QUERY_BYTES: usize = WORD_BYTES * 3;
// GDK asks QueryBestCursor for 128x128 and reports the server's answer as the maximal size.
const NATIVE_CURSOR_QUERY_EDGE: u16 = 128;
const SHAPE_RECTANGLES_OPCODE: u8 = 1;
const SHAPE_MASK_OPCODE: u8 = 2;
const SHAPE_EXTENTS_OPCODE: u8 = 5;
const SHAPE_GET_RECTANGLES_OPCODE: u8 = 8;
const SHAPE_RECTANGLES_FIXED_BYTES: usize = WORD_BYTES * 4;
const SHAPE_MASK_BYTES: usize = WORD_BYTES * 5;
const SHAPE_GET_RECTANGLES_BYTES: usize = WORD_BYTES * 3;
const SHAPE_SET_OPERATION: u8 = 0;
const SHAPE_BOUNDING_KIND: u8 = 0;
const SHAPE_CLIP_KIND: u8 = 1;
const SHAPE_INPUT_KIND: u8 = 2;
const SHAPE_UNSORTED: u8 = 0;
const SHAPE_MAX_ORDERING: u8 = 3;
const SHAPE_ORDERING_OFFSET: usize = 1;
const XFIXES_SELECT_SELECTION_OPCODE: u8 = 2;
const XFIXES_SELECT_SELECTION_BYTES: usize = WORD_BYTES * 4;
const XFIXES_SELECTION_EVENTS: u32 = (1 << 0) | (1 << 1) | (1 << 2);
const XFIXES_FIRST_EXTENSION_EVENT: u8 = 64;
const XFIXES_SELECTION_NOTIFY_EVENT: u8 = 0;
pub const X11_COMPOSITE_REQUIRED_VERSION: (u32, u32) = (0, 4);
pub const X11_SHAPE_INPUT_VERSION: (u32, u32) = (1, 1);
const XFIXES_OFFERED_VERSION: (u32, u32) = (5, 0);
const XRENDER_OFFERED_VERSION: (u32, u32) = (0, 11);
const GLX_OFFERED_VERSION: (u32, u32) = (1, 4);
const GLX_FRAMEBUFFER_VERSION: (u32, u32) = (1, 3);
const GLX_QUERY_VERSION_OPCODE: u8 = 7;
const GLX_GET_FB_CONFIGS_OPCODE: u8 = 21;
const GLX_CONFIG_REQUEST_BYTES: usize = WORD_BYTES * 2;
const GLX_CONFIG_ATTRIBUTE_BYTES: usize = WORD_BYTES * 2;
const GLX_BUFFER_SIZE: u32 = 2;
const GLX_LEVEL: u32 = 3;
const GLX_DOUBLEBUFFER: u32 = 5;
const GLX_STEREO: u32 = 6;
const GLX_AUX_BUFFERS: u32 = 7;
const GLX_RED_SIZE: u32 = 8;
const GLX_GREEN_SIZE: u32 = 9;
const GLX_BLUE_SIZE: u32 = 10;
const GLX_ALPHA_SIZE: u32 = 11;
const GLX_DEPTH_SIZE: u32 = 12;
const GLX_STENCIL_SIZE: u32 = 13;
const GLX_ACCUM_RED_SIZE: u32 = 14;
const GLX_ACCUM_GREEN_SIZE: u32 = 15;
const GLX_ACCUM_BLUE_SIZE: u32 = 16;
const GLX_ACCUM_ALPHA_SIZE: u32 = 17;
const GLX_CONFIG_CAVEAT: u32 = 0x20;
const GLX_TRANSPARENT_TYPE: u32 = 0x23;
const GLX_NONE: u32 = 0x8000;
const GLX_SLOW_CONFIG: u32 = 0x8001;
const GLX_NON_CONFORMANT_CONFIG: u32 = 0x800d;
const GLX_SAMPLE_BUFFERS: u32 = 100000;
const GLX_SAMPLES: u32 = 100001;
const GLX_VISUAL_ID: u32 = 0x800b;
const GLX_DRAWABLE_TYPE: u32 = 0x8010;
const GLX_RENDER_TYPE: u32 = 0x8011;
const GLX_CONFIG_ID: u32 = 0x8013;
const GLX_WINDOW_BIT: u32 = 1;
const GLX_RGBA_BIT: u32 = 1;
const NATIVE_SHAPE_RECTANGLE_BYTES: usize = 8;

// GLX 1.4 section 3.3, Table 3.4: request RGB, double-buffered opaque windows, alpha only for the
// default screen RGBA visual; equal preferences keep server order.
struct GlxFramebufferCandidate {
    config_id: u32,
    rgba_bits: [u32; 4],
    buffer_bits: u32,
    caveat: u32,
    depth_bits: u32,
    stencil_bits: u32,
    aux_buffers: u32,
    accum_bits: [u32; 4],
    sample_buffers: u32,
    samples: u32,
}

impl GlxFramebufferCandidate {
    fn preferred_to(&self, other: &Self, alpha_required: bool) -> bool {
        use std::cmp::Reverse;
        let preference = |candidate: &Self| {
            (
                candidate.caveat,
                Reverse(
                    candidate
                        .rgba_bits
                        .iter()
                        .take(candidate.rgba_bits.len() - usize::from(!alpha_required))
                        .map(|bits| u64::from(*bits))
                        .sum::<u64>(),
                ),
                candidate.buffer_bits,
                candidate.aux_buffers,
                candidate.sample_buffers,
                candidate.samples,
                Reverse(candidate.depth_bits),
                candidate.stencil_bits,
            )
        };
        preference(self) < preference(other)
    }

    fn observation(
        self,
        visual: X11Visual,
        version: X11NativeVersion,
        request: X11Request,
    ) -> Result<X11GlxVisualConfig, X11Error> {
        let precision =
            |bits| u8::try_from(bits).map_err(|_| X11Error::Unsupported("GLX component precision"));
        let mut rgba_bits = [0; 4];
        let mut accum_bits = [0; 4];
        for (target, bits) in rgba_bits.iter_mut().zip(self.rgba_bits) {
            *target = precision(bits)?;
        }
        for (target, bits) in accum_bits.iter_mut().zip(self.accum_bits) {
            *target = precision(bits)?;
        }
        Ok(X11GlxVisualConfig {
            visual,
            version,
            request,
            config_id: self.config_id,
            rgba_bits,
            buffer_bits: u16::try_from(self.buffer_bits)
                .map_err(|_| X11Error::Unsupported("GLX color buffer precision"))?,
            depth_bits: precision(self.depth_bits)?,
            stencil_bits: precision(self.stencil_bits)?,
            aux_buffers: self.aux_buffers,
            accum_bits,
            sample_buffers: self.sample_buffers,
            samples: self.samples,
        })
    }
}

fn glx_store_attribute(target: &mut Option<u32>, value: u32) -> Result<(), X11Error> {
    if target.replace(value).is_some() {
        return Err(X11Error::Invalid("duplicate GLX framebuffer attribute"));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11NativeExtension {
    Xkb,
    Glx,
    Render,
    Shape,
    Composite,
    Damage,
    XFixes,
    Xinerama,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11NativeVersion {
    pub opcode: u8,
    pub major: u32,
    pub minor: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum X11PropertyMode {
    Replace = 0,
    Prepend = 1,
    Append = 2,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11ShapeKind {
    Bounding,
    Clip,
    Input,
}

#[derive(Clone, Debug)]
pub enum X11NativeDesktopOperation {
    ErrorTrap {
        status: error_trap::X11ErrorTrapStatus,
        action: error_trap::X11ErrorTrapAction,
    },
    Composite(composite::X11CompositeCommand),
    Withdraw {
        window: X11Window,
        notify_root: bool,
    },
    XineramaScreens {
        window: X11Window,
    },
    WindowCursor {
        window: X11Window,
        image: Option<X11CursorImage>,
    },
    ShapeRectangles {
        window: X11PeerWindow,
        kind: X11ShapeKind,
    },
    AtomFromId {
        id: u32,
    },
    PeerPropertyChange {
        window: X11PeerWindow,
        property: X11Atom,
        property_type: X11Atom,
        data: X11PropertyData,
    },
    KeyboardGrab {
        window: X11Window,
        owner_events: bool,
        time: X11FocusTime,
    },
    PointerGrab {
        window: X11Window,
        owner_events: bool,
        events: u16,
        confine_to: Option<X11Window>,
        time: X11FocusTime,
    },
    StartupComplete {
        identifier: String,
    },
    XkbMap,
    XkbState,
    XkbSelectEvents,
    XkbDetectableAutorepeat,
    InputSelectEvents {
        window: X11PeerWindow,
        masks: Vec<input::X11InputEventMask>,
    },
    ChildShapes {
        window: X11Window,
        children: Vec<X11Window>,
        kind: X11ShapeKind,
        merge: bool,
        parent_input_specified: bool,
    },
    Version(X11NativeExtension),
    CursorLimit {
        screen: usize,
    },
    ShapeSet {
        window: X11Window,
        kind: X11ShapeKind,
        rectangles: Option<Vec<PixelRect>>,
        x: i16,
        y: i16,
    },
    ShapeQuery {
        window: X11Window,
    },
    PropertyGet {
        window: X11PeerWindow,
        property: X11Atom,
        expected_type: Option<X11Atom>,
        offset: u32,
        length: u32,
        delete: bool,
    },
    PropertyDelete {
        window: X11PeerWindow,
        property: X11Atom,
    },
    PropertyChange {
        window: X11Window,
        property: X11Atom,
        property_type: X11Atom,
        mode: X11PropertyMode,
        data: X11PropertyData,
    },
    SelectionOwnerGet {
        selection: X11Atom,
    },
    SelectionOwnerSet {
        selection: X11Atom,
        window: Option<X11Window>,
        time: u32,
    },
    SelectionConvert {
        window: X11Window,
        selection: X11Atom,
        target: X11Atom,
        time: u32,
    },
    StoreClipboard {
        window: X11Window,
        time: u32,
        targets: Vec<X11AtomName>,
    },
    SelectionPropertyGet {
        window: X11Window,
    },
    SelectionNotify {
        window: X11PeerWindow,
        notification: X11SelectionNotifyEvent,
    },
    SelectionWatch {
        window: X11Window,
        selection: X11Atom,
    },
    PeerCore {
        window: X11PeerWindow,
        operation: X11PeerCoreOperation,
    },
}

/// Core requests on a connection-bound peer, including windows other clients own, as XEMBED
/// embedders issue them. Sent results are written requests, not proof of server acceptance.
#[derive(Clone, Copy, Debug)]
pub enum X11PeerCoreOperation {
    SelectEvents(X11EventMask),
    Reparent {
        parent: X11PeerWindow,
        x: i16,
        y: i16,
    },
    Map,
    Unmap,
    Configure(X11WindowGeometry),
    /// Synthetic ConfigureNotify with the window's root origin and the given size.
    SendConfigure {
        width: u16,
        height: u16,
    },
    /// Synthetic key press or release at the window origin, sent with no event mask.
    SendKey {
        press: bool,
        keycode: u8,
        state: u16,
        time: u32,
    },
    /// XFixes save-set insertion (root target, unmap on client exit); Done without XFixes.
    SaveSetInsert,
}

#[derive(Debug)]
pub enum X11NativeDesktopResult {
    /// The operation completed; writes were confirmed by a core barrier where noted.
    Done,
    /// Last trapped error code on a checked pop, zero for none.
    ErrorTrap(u8),
    XineramaScreens(Vec<PixelRect>),
    ShapeRectangles(Vec<PixelRect>),
    Atom(X11Atom),
    Grab(X11CoreGrabObservation),
    XkbMap(Option<X11XkbMapObservation>),
    /// Whether XKB exists and its core-keyboard events were selected.
    XkbEvents(bool),
    /// Whether the server set detectable autorepeat for this client.
    XkbAutorepeat(bool),
    /// XISelectEvents was confirmed; the XInput major opcode of its generic events.
    InputEventsSelected(u8),
    XkbState(X11XkbState),
    Version(Option<X11NativeVersion>),
    CursorLimit {
        width: u16,
        height: u16,
    },
    Shaped {
        bounding: bool,
        clip: bool,
    },
    Property(X11PropertyReply),
    SelectionOwner(X11SelectionOwner),
    /// Whether a clipboard manager owned CLIPBOARD_MANAGER and was asked to save targets.
    ClipboardStore(bool),
    Sent(X11Request),
}

const XFIXES_CHANGE_SAVE_SET_OPCODE: u8 = 1;
const XFIXES_CHANGE_SAVE_SET_BYTES: usize = WORD_BYTES * 3;
const XFIXES_SAVE_SET_INSERT: u8 = 0;
const XFIXES_SAVE_SET_ROOT: u8 = 1;
const XFIXES_SAVE_SET_UNMAP: u8 = 1;
const PEER_CONFIGURE_ALL_MASK: u16 = 0x000f;
const PEER_CONFIGURE_VALUES: usize = 4;

impl X11Connection {
    fn peer_core_operation(
        &mut self,
        window: X11PeerWindow,
        operation: X11PeerCoreOperation,
    ) -> Result<X11NativeDesktopResult, X11Error> {
        self.check_peer(window)?;
        let sent = match operation {
            X11PeerCoreOperation::SelectEvents(events) => {
                self.set_peer_event_mask(window, events)?
            }
            X11PeerCoreOperation::Reparent { parent, x, y } => {
                self.check_peer(parent)?;
                let mut bytes = request(CORE_REPARENT_WINDOW_OPCODE, 0, CORE_REPARENT_BYTES);
                put_u32(&mut bytes, window.id);
                put_u32(&mut bytes, parent.id);
                put_u16(&mut bytes, x as u16);
                put_u16(&mut bytes, y as u16);
                self.send(&bytes)?
            }
            X11PeerCoreOperation::Map => self.resource_request(OPCODE_MAP_WINDOW, window.id)?,
            X11PeerCoreOperation::Unmap => {
                self.resource_request(CORE_UNMAP_WINDOW_OPCODE, window.id)?
            }
            X11PeerCoreOperation::Configure(geometry) => {
                if geometry.width == 0 || geometry.height == 0 {
                    return Err(X11Error::Invalid("zero configured dimension"));
                }
                let length = CORE_CONFIGURE_FIXED_BYTES + WORD_BYTES * PEER_CONFIGURE_VALUES;
                let mut bytes = request(OPCODE_CONFIGURE_WINDOW, 0, length);
                put_u32(&mut bytes, window.id);
                put_u16(&mut bytes, PEER_CONFIGURE_ALL_MASK);
                put_u16(&mut bytes, 0);
                put_u32(&mut bytes, u32::from(geometry.x as u16));
                put_u32(&mut bytes, u32::from(geometry.y as u16));
                put_u32(&mut bytes, u32::from(geometry.width));
                put_u32(&mut bytes, u32::from(geometry.height));
                self.send(&bytes)?
            }
            X11PeerCoreOperation::SendConfigure { width, height } => {
                let root = self.query_window_geometry(window)?.root;
                let origin = self.translate_window_coordinates(window, root, 0, 0)?;
                let mut bytes = request(OPCODE_SEND_EVENT, 0, SEND_EVENT_BYTES);
                put_u32(&mut bytes, window.id);
                put_u32(&mut bytes, 0);
                bytes.extend([EVENT_CONFIGURE, 0, 0, 0]);
                put_u32(&mut bytes, window.id);
                put_u32(&mut bytes, window.id);
                put_u32(&mut bytes, 0);
                put_u16(&mut bytes, origin.x as u16);
                put_u16(&mut bytes, origin.y as u16);
                put_u16(&mut bytes, width);
                put_u16(&mut bytes, height);
                bytes.resize(SEND_EVENT_BYTES, 0);
                self.send(&bytes)?
            }
            X11PeerCoreOperation::SendKey {
                press,
                keycode,
                state,
                time,
            } => {
                let root = self.query_window_geometry(window)?.root;
                let mut bytes = request(OPCODE_SEND_EVENT, 0, SEND_EVENT_BYTES);
                put_u32(&mut bytes, window.id);
                put_u32(&mut bytes, 0);
                let kind = if press {
                    EVENT_KEY_PRESS
                } else {
                    EVENT_KEY_RELEASE
                };
                bytes.extend([kind, keycode, 0, 0]);
                put_u32(&mut bytes, time);
                put_u32(&mut bytes, root.id);
                put_u32(&mut bytes, window.id);
                put_u32(&mut bytes, 0);
                bytes.extend([0; WORD_BYTES * 2]);
                put_u16(&mut bytes, state);
                bytes.push(1);
                bytes.resize(SEND_EVENT_BYTES, 0);
                self.send(&bytes)?
            }
            X11PeerCoreOperation::SaveSetInsert => {
                let Some(version) = self.native_extension_version(X11NativeExtension::XFixes)?
                else {
                    return Ok(X11NativeDesktopResult::Done);
                };
                let mut bytes = request(
                    version.opcode,
                    XFIXES_CHANGE_SAVE_SET_OPCODE,
                    XFIXES_CHANGE_SAVE_SET_BYTES,
                );
                bytes.extend([
                    XFIXES_SAVE_SET_INSERT,
                    XFIXES_SAVE_SET_ROOT,
                    XFIXES_SAVE_SET_UNMAP,
                    0,
                ]);
                put_u32(&mut bytes, window.id);
                self.send(&bytes)?
            }
        };
        Ok(X11NativeDesktopResult::Sent(sent))
    }

    // ICCCM withdrawal: unmap, then optionally send the synthetic UnmapNotify to the root.
    fn native_withdraw(&mut self, window: X11Window, notify_root: bool) -> Result<(), X11Error> {
        self.check_window(window)?;
        let root = self
            .query_window_geometry(self.peer_window(window.id)?)?
            .root;
        let mut sent = vec![self.resource_request(CORE_UNMAP_WINDOW_OPCODE, window.id)?];
        if notify_root {
            let mut bytes = request(OPCODE_SEND_EVENT, 0, SEND_EVENT_BYTES);
            put_u32(&mut bytes, root.id);
            put_u32(&mut bytes, ROOT_WM_EVENT_MASK);
            bytes.extend([EVENT_UNMAP, 0, 0, 0]);
            put_u32(&mut bytes, root.id);
            put_u32(&mut bytes, window.id);
            bytes.resize(SEND_EVENT_BYTES, 0);
            sent.push(self.send(&bytes)?);
        }
        self.confirm(&sent)
    }

    fn native_extension_version(
        &mut self,
        extension: X11NativeExtension,
    ) -> Result<Option<X11NativeVersion>, X11Error> {
        let name = match extension {
            X11NativeExtension::Shape => b"SHAPE".as_slice(),
            X11NativeExtension::Xkb => b"XKEYBOARD".as_slice(),
            X11NativeExtension::Render => b"RENDER".as_slice(),
            X11NativeExtension::Glx => b"GLX".as_slice(),
            X11NativeExtension::Composite => b"Composite".as_slice(),
            X11NativeExtension::Damage => b"DAMAGE".as_slice(),
            X11NativeExtension::XFixes => b"XFIXES".as_slice(),
            X11NativeExtension::Xinerama => b"XINERAMA".as_slice(),
        };
        let Some((opcode, first_event, _)) = self.query_extension(name)? else {
            return Ok(None);
        };
        let (minor_opcode, length) = match extension {
            X11NativeExtension::Glx => (GLX_QUERY_VERSION_OPCODE, NATIVE_VERSION_REQUEST_BYTES),
            X11NativeExtension::Shape => (NATIVE_EXTENSION_VERSION_OPCODE, WORD_BYTES),
            X11NativeExtension::Xkb | X11NativeExtension::Xinerama => {
                (NATIVE_EXTENSION_VERSION_OPCODE, XKB_USE_EXTENSION_BYTES)
            }
            _ => (
                NATIVE_EXTENSION_VERSION_OPCODE,
                NATIVE_VERSION_REQUEST_BYTES,
            ),
        };
        let mut bytes = request(opcode, minor_opcode, length);
        match extension {
            X11NativeExtension::Shape => {}
            X11NativeExtension::Xkb => {
                put_u16(&mut bytes, XKB_REQUIRED_VERSION.0 as u16);
                put_u16(&mut bytes, XKB_REQUIRED_VERSION.1 as u16);
            }
            X11NativeExtension::Xinerama => bytes.extend_from_slice(&[1, 1, 0, 0]),
            _ => {
                let (major, minor) = match extension {
                    X11NativeExtension::Render => XRENDER_OFFERED_VERSION,
                    X11NativeExtension::Glx => GLX_OFFERED_VERSION,
                    X11NativeExtension::Composite => X11_COMPOSITE_REQUIRED_VERSION,
                    X11NativeExtension::Damage => composite::DAMAGE_OFFERED_VERSION,
                    _ => XFIXES_OFFERED_VERSION,
                };
                put_u32(&mut bytes, major);
                put_u32(&mut bytes, minor);
            }
        }
        let token = self.send(&bytes)?;
        let reply = self.await_core_reply(token)?;
        if !reply.additional.is_empty() {
            return Err(X11Error::Invalid("native extension version extent"));
        }
        let mut fields = Cursor::new(&reply.header);
        fields.skip(CORE_REPLY_DATA_OFFSET)?;
        if extension == X11NativeExtension::Xkb {
            match reply.header[XKB_REPLY_SUPPORTED_OFFSET] {
                0 => return Ok(None),
                1 => {}
                _ => return Err(X11Error::Invalid("XKB support flag")),
            }
        }
        let (major, minor) = if matches!(
            extension,
            X11NativeExtension::Shape | X11NativeExtension::Xkb | X11NativeExtension::Xinerama
        ) {
            (u32::from(fields.u16()?), u32::from(fields.u16()?))
        } else {
            (fields.u32()?, fields.u32()?)
        };
        if extension == X11NativeExtension::Xkb {
            if !(XKB_FIRST_EXTENSION_EVENT..=EVENT_TYPE_MASK).contains(&first_event) {
                return Err(X11Error::Invalid("XKB extension event base"));
            }
            self.xkb_event_base = Some(first_event);
        }
        if extension == X11NativeExtension::XFixes && major >= 1 {
            if !(XFIXES_FIRST_EXTENSION_EVENT..=EVENT_TYPE_MASK).contains(&first_event) {
                return Err(X11Error::Invalid("XFixes extension event base"));
            }
            self.xfixes_event_base = Some(first_event);
        }
        Ok(Some(X11NativeVersion {
            opcode,
            major,
            minor,
        }))
    }

    fn glx_visual_config(&mut self, window: X11Window) -> Result<X11GlxVisualConfig, X11Error> {
        self.check_window(window)?;
        let (attributes, geometry, visual) = self.drawable_visual(self.peer_window(window.id)?)?;
        if attributes.input_only {
            return Err(X11Error::Unsupported("input-only GL visual"));
        }
        let (screen, _) = self
            .setup_root_screen(geometry.root.id)
            .expect("drawable visual screen");
        let alpha_required = self.setup.screen_metadata[self.screen]
            .rgba_visual()
            .is_some_and(|rgba| rgba.id == visual.id);
        let version = self
            .native_extension_version(X11NativeExtension::Glx)?
            .ok_or(X11Error::Unsupported("GLX extension"))?;
        if (version.major, version.minor) < GLX_FRAMEBUFFER_VERSION {
            return Err(X11Error::Unsupported(
                "GLX framebuffer configuration version",
            ));
        }
        let mut bytes = request(
            version.opcode,
            GLX_GET_FB_CONFIGS_OPCODE,
            GLX_CONFIG_REQUEST_BYTES,
        );
        put_u32(
            &mut bytes,
            u32::try_from(screen).map_err(|_| X11Error::Limit("GLX screen index"))?,
        );
        let token = self.send(&bytes)?;
        // A server lists hundreds of configurations; this exact reply may use the explicit cap.
        let reply = self.await_reply_with_limit(token, None, MAX_X11_EXPLICIT_REPLY_BYTES)?;
        let mut fields = Cursor::new(&reply.header);
        fields.skip(CORE_REPLY_DATA_OFFSET)?;
        let count = fields.u32()? as usize;
        let properties = fields.u32()? as usize;
        let expected = count
            .checked_mul(properties)
            .and_then(|value| value.checked_mul(GLX_CONFIG_ATTRIBUTE_BYTES))
            .ok_or(X11Error::Limit("GLX framebuffer configuration extent"))?;
        if reply.additional.len() != expected {
            return Err(X11Error::Invalid("GLX framebuffer configuration extent"));
        }
        let mut data = Cursor::new(&reply.additional);
        let mut selected: Option<GlxFramebufferCandidate> = None;
        for _ in 0..count {
            let mut config = None;
            let mut candidate_visual = None;
            let mut level = None;
            let mut stereo = None;
            let mut doublebuffer = None;
            let mut drawable = None;
            let mut render = None;
            let mut rgba = [None; 4];
            let mut accum = [None; 4];
            let mut buffer_bits = None;
            let mut caveat = None;
            let mut transparent = None;
            let mut depth = None;
            let mut stencil = None;
            let mut aux = None;
            let mut sample_buffers = None;
            let mut samples = None;
            for _ in 0..properties {
                let property = data.u32()?;
                let value = data.u32()?;
                match property {
                    GLX_CONFIG_ID => glx_store_attribute(&mut config, value)?,
                    GLX_VISUAL_ID => glx_store_attribute(&mut candidate_visual, value)?,
                    GLX_LEVEL => glx_store_attribute(&mut level, value)?,
                    GLX_STEREO => glx_store_attribute(&mut stereo, value)?,
                    GLX_DOUBLEBUFFER => glx_store_attribute(&mut doublebuffer, value)?,
                    GLX_DRAWABLE_TYPE => glx_store_attribute(&mut drawable, value)?,
                    GLX_RENDER_TYPE => glx_store_attribute(&mut render, value)?,
                    GLX_RED_SIZE => glx_store_attribute(&mut rgba[0], value)?,
                    GLX_GREEN_SIZE => glx_store_attribute(&mut rgba[1], value)?,
                    GLX_BLUE_SIZE => glx_store_attribute(&mut rgba[2], value)?,
                    GLX_ALPHA_SIZE => glx_store_attribute(&mut rgba[3], value)?,
                    GLX_ACCUM_RED_SIZE => glx_store_attribute(&mut accum[0], value)?,
                    GLX_ACCUM_GREEN_SIZE => glx_store_attribute(&mut accum[1], value)?,
                    GLX_ACCUM_BLUE_SIZE => glx_store_attribute(&mut accum[2], value)?,
                    GLX_ACCUM_ALPHA_SIZE => glx_store_attribute(&mut accum[3], value)?,
                    GLX_BUFFER_SIZE => glx_store_attribute(&mut buffer_bits, value)?,
                    GLX_CONFIG_CAVEAT => glx_store_attribute(&mut caveat, value)?,
                    GLX_TRANSPARENT_TYPE => glx_store_attribute(&mut transparent, value)?,
                    GLX_DEPTH_SIZE => glx_store_attribute(&mut depth, value)?,
                    GLX_STENCIL_SIZE => glx_store_attribute(&mut stencil, value)?,
                    GLX_AUX_BUFFERS => glx_store_attribute(&mut aux, value)?,
                    GLX_SAMPLE_BUFFERS => glx_store_attribute(&mut sample_buffers, value)?,
                    GLX_SAMPLES => glx_store_attribute(&mut samples, value)?,
                    _ => {}
                }
            }
            if candidate_visual == Some(visual.id)
                && config.is_some_and(|id| id != 0)
                && transparent == Some(GLX_NONE)
                && (!alpha_required || rgba[3].is_some_and(|bits| bits > 0))
                && level == Some(0)
                && stereo == Some(0)
                && doublebuffer == Some(1)
                && drawable.is_some_and(|value| value & GLX_WINDOW_BIT != 0)
                && render.is_some_and(|value| value & GLX_RGBA_BIT != 0)
                && rgba[..3]
                    .iter()
                    .all(|bits| bits.is_some_and(|bits| bits > 0))
            {
                let required = |value: Option<u32>| {
                    value.ok_or(X11Error::Invalid("missing GLX framebuffer attribute"))
                };
                let mut rgba_bits = [0; 4];
                let mut accum_bits = [0; 4];
                for (target, bits) in rgba_bits.iter_mut().zip(rgba) {
                    *target = required(bits)?;
                }
                for (target, bits) in accum_bits.iter_mut().zip(accum) {
                    *target = required(bits)?;
                }
                let caveat = required(caveat)?;
                if !matches!(
                    caveat,
                    GLX_NONE | GLX_SLOW_CONFIG | GLX_NON_CONFORMANT_CONFIG
                ) {
                    return Err(X11Error::Invalid("GLX configuration caveat"));
                }
                let (sample_buffers, samples) = match (sample_buffers, samples) {
                    (None, None) => (0, 0),
                    (Some(buffers), Some(samples)) => (buffers, samples),
                    _ => return Err(X11Error::Invalid("incomplete GLX sample attributes")),
                };
                let candidate = GlxFramebufferCandidate {
                    config_id: required(config)?,
                    rgba_bits,
                    buffer_bits: required(buffer_bits)?,
                    caveat,
                    depth_bits: required(depth)?,
                    stencil_bits: required(stencil)?,
                    aux_buffers: required(aux)?,
                    accum_bits,
                    sample_buffers,
                    samples,
                };
                if selected
                    .as_ref()
                    .is_none_or(|current| candidate.preferred_to(current, alpha_required))
                {
                    selected = Some(candidate);
                }
            }
        }
        selected
            .ok_or(X11Error::Unsupported(
                "GLX window visual framebuffer format",
            ))?
            .observation(visual, version, token)
    }

    fn native_xinerama_screens(&mut self, window: X11Window) -> Result<Vec<PixelRect>, X11Error> {
        const IS_ACTIVE: u8 = 4;
        const QUERY_SCREENS: u8 = 5;
        const SCREEN_BYTES: usize = 8;
        self.check_window(window)?;
        let peer = self.peer_window(window.id)?;
        if self.query_window_geometry(peer)?.root.id != self.screen().root {
            return Err(X11Error::Unsupported("Xinerama monitor root"));
        }
        let version = self
            .native_extension_version(X11NativeExtension::Xinerama)?
            .filter(|version| (version.major, version.minor) >= (1, 1))
            .ok_or(X11Error::Unsupported("Xinerama 1.1 monitor indices"))?;
        let active = self.send(&request(version.opcode, IS_ACTIVE, WORD_BYTES))?;
        let active = self.await_core_reply(active)?;
        if !active.additional.is_empty() {
            return Err(X11Error::Invalid("Xinerama active extent"));
        }
        let mut fields = Cursor::new(&active.header);
        fields.skip(CORE_REPLY_DATA_OFFSET)?;
        match fields.u32()? {
            0 => return Err(X11Error::Unsupported("inactive Xinerama")),
            1 => (),
            _ => return Err(X11Error::Invalid("Xinerama active flag")),
        }
        let query = self.send(&request(version.opcode, QUERY_SCREENS, WORD_BYTES))?;
        let reply = self.await_core_reply(query)?;
        let mut fields = Cursor::new(&reply.header);
        fields.skip(CORE_REPLY_DATA_OFFSET)?;
        let count = fields.u32()? as usize;
        if count == 0 || count.checked_mul(SCREEN_BYTES) != Some(reply.additional.len()) {
            return Err(X11Error::Invalid("Xinerama monitor extent"));
        }
        let mut screens = Vec::with_capacity(count);
        let mut fields = Cursor::new(&reply.additional);
        for _ in 0..count {
            let x = i64::from(fields.i16()?);
            let y = i64::from(fields.i16()?);
            let width = u32::from(fields.u16()?);
            let height = u32::from(fields.u16()?);
            if width == 0 || height == 0 {
                return Err(X11Error::Invalid("empty Xinerama monitor"));
            }
            screens.push(
                PixelRect::new(x, y, width, height)
                    .map_err(|_| X11Error::Invalid("Xinerama monitor geometry"))?,
            );
        }
        Ok(screens)
    }

    fn native_desktop_extra(
        &mut self,
        operation: X11NativeDesktopOperation,
    ) -> Result<X11NativeDesktopResult, X11Error> {
        use X11NativeDesktopResult as R;
        let done = |_| R::Done;
        match operation {
            X11NativeDesktopOperation::ErrorTrap { status, action } => {
                self.error_trap(&status, action).map(R::ErrorTrap)
            }
            X11NativeDesktopOperation::Composite(command) => self
                .configure_composite(command.status(), command.enabled())
                .map(done),
            X11NativeDesktopOperation::Withdraw {
                window,
                notify_root,
            } => self.native_withdraw(window, notify_root).map(done),
            X11NativeDesktopOperation::XineramaScreens { window } => {
                self.native_xinerama_screens(window).map(R::XineramaScreens)
            }
            X11NativeDesktopOperation::WindowCursor { window, image } => {
                self.install_window_cursor(window, image).map(done)
            }
            X11NativeDesktopOperation::ShapeRectangles { window, kind } => {
                self.check_peer(window)?;
                let Some(version) = self.native_extension_version(X11NativeExtension::Shape)?
                else {
                    let geometry = self.query_window_geometry(window)?.geometry;
                    let bounds =
                        PixelRect::new(0, 0, u32::from(geometry.width), u32::from(geometry.height))
                            .map_err(|_| X11Error::Invalid("shape fallback bounds"))?;
                    return Ok(R::ShapeRectangles(vec![bounds]));
                };
                check_shape_kind(version, kind)?;
                self.native_shape_rectangles(version.opcode, window, kind)
                    .map(R::ShapeRectangles)
            }
            X11NativeDesktopOperation::AtomFromId { id } => self.observed_atom(id).map(R::Atom),
            X11NativeDesktopOperation::PeerPropertyChange {
                window,
                property,
                property_type,
                data,
            } => self
                .change_peer_property(window, property, property_type, &data)
                .map(R::Sent),
            X11NativeDesktopOperation::KeyboardGrab {
                window,
                owner_events,
                time,
            } => self
                .native_core_grab(window, owner_events, None, time)
                .map(R::Grab),
            X11NativeDesktopOperation::PointerGrab {
                window,
                owner_events,
                events,
                confine_to,
                time,
            } => self
                .native_core_grab(window, owner_events, Some((events, confine_to)), time)
                .map(R::Grab),
            X11NativeDesktopOperation::StartupComplete { identifier } => {
                self.native_startup_complete(identifier).map(done)
            }
            X11NativeDesktopOperation::XkbSelectEvents => {
                self.native_xkb_select_events().map(R::XkbEvents)
            }
            X11NativeDesktopOperation::XkbDetectableAutorepeat => self
                .native_xkb_detectable_autorepeat()
                .map(R::XkbAutorepeat),
            X11NativeDesktopOperation::InputSelectEvents { window, masks } => self
                .select_input_events(window, &masks)
                .map(R::InputEventsSelected),
            X11NativeDesktopOperation::XkbMap => self.native_xkb_map().map(R::XkbMap),
            X11NativeDesktopOperation::XkbState => {
                let version = self
                    .native_extension_version(X11NativeExtension::Xkb)?
                    .ok_or(X11Error::Unsupported("XKB state"))?;
                self.native_xkb_state(version.opcode).map(R::XkbState)
            }
            X11NativeDesktopOperation::ChildShapes {
                window,
                children,
                kind,
                merge,
                parent_input_specified,
            } => self
                .native_child_shapes(window, children, kind, merge, parent_input_specified)
                .map(done),
            X11NativeDesktopOperation::Version(extension) => {
                self.native_extension_version(extension).map(R::Version)
            }
            X11NativeDesktopOperation::CursorLimit { screen } => {
                let root = self.desktop_root(screen)?;
                let mut bytes = request(
                    NATIVE_QUERY_BEST_SIZE_OPCODE,
                    NATIVE_CURSOR_SHAPE_CLASS,
                    NATIVE_CURSOR_QUERY_BYTES,
                );
                put_u32(&mut bytes, root.id);
                put_u16(&mut bytes, NATIVE_CURSOR_QUERY_EDGE);
                put_u16(&mut bytes, NATIVE_CURSOR_QUERY_EDGE);
                let token = self.send(&bytes)?;
                let reply = self.await_core_reply(token)?;
                if !reply.additional.is_empty() {
                    return Err(X11Error::Invalid("cursor limit reply extent"));
                }
                let mut fields = Cursor::new(&reply.header);
                fields.skip(CORE_REPLY_DATA_OFFSET)?;
                Ok(R::CursorLimit {
                    width: fields.u16()?,
                    height: fields.u16()?,
                })
            }
            X11NativeDesktopOperation::ShapeSet {
                window,
                kind,
                rectangles,
                x,
                y,
            } => self
                .native_shape_set(window, kind, rectangles.as_deref(), x, y)
                .map(done),
            X11NativeDesktopOperation::ShapeQuery { window } => {
                let (bounding, clip) = self.native_shape_query(window)?;
                Ok(R::Shaped { bounding, clip })
            }
            X11NativeDesktopOperation::PropertyGet {
                window,
                property,
                expected_type,
                offset,
                length,
                delete,
            } => self
                .get_property(window, property, expected_type, offset, length, delete)
                .map(R::Property),
            X11NativeDesktopOperation::PropertyDelete { window, property } => {
                self.delete_property(window, property).map(R::Sent)
            }
            X11NativeDesktopOperation::PropertyChange {
                window,
                property,
                property_type,
                mode,
                data,
            } => self
                .change_property_mode(window, property, property_type, &data, mode)
                .map(R::Sent),
            X11NativeDesktopOperation::SelectionOwnerGet { selection } => {
                self.get_selection_owner(selection).map(R::SelectionOwner)
            }
            X11NativeDesktopOperation::SelectionOwnerSet {
                selection,
                window,
                time,
            } => {
                self.set_selection_owner(selection, window, time)?;
                self.get_selection_owner(selection).map(R::SelectionOwner)
            }
            X11NativeDesktopOperation::SelectionConvert {
                window,
                selection,
                target,
                time,
            } => {
                let property = self.resolve_atom(b"GDK_SELECTION")?;
                self.convert_selection(window, selection, target, Some(property), time)
                    .map(R::Sent)
            }
            X11NativeDesktopOperation::StoreClipboard {
                window,
                time,
                targets,
            } => self
                .store_clipboard(window, time, &targets)
                .map(R::ClipboardStore),
            X11NativeDesktopOperation::SelectionPropertyGet { window } => {
                self.check_window(window)?;
                let property = self.resolve_atom(b"GDK_SELECTION")?;
                let peer = self.peer_window(window.id)?;
                let length = (MAX_X11_PROPERTY_BYTES / WORD_BYTES) as u32;
                self.get_property(peer, property, None, 0, length, false)
                    .map(R::Property)
            }
            X11NativeDesktopOperation::SelectionNotify {
                window,
                notification,
            } => self
                .send_selection_notify(window, notification)
                .map(R::Sent),
            X11NativeDesktopOperation::SelectionWatch { window, selection } => {
                self.check_window(window)?;
                self.check_atom(selection)?;
                let version = self
                    .native_extension_version(X11NativeExtension::XFixes)?
                    .filter(|version| version.major >= 1)
                    .ok_or(X11Error::Unsupported("XFIXES selection notification"))?;
                let mut bytes = request(
                    version.opcode,
                    XFIXES_SELECT_SELECTION_OPCODE,
                    XFIXES_SELECT_SELECTION_BYTES,
                );
                put_u32(&mut bytes, window.id);
                put_u32(&mut bytes, selection.id);
                put_u32(&mut bytes, XFIXES_SELECTION_EVENTS);
                self.send(&bytes).map(R::Sent)
            }
            X11NativeDesktopOperation::PeerCore { window, operation } => {
                self.peer_core_operation(window, operation)
            }
        }
    }

    fn shape_version(&mut self, kind: X11ShapeKind) -> Result<X11NativeVersion, X11Error> {
        let version = self
            .native_extension_version(X11NativeExtension::Shape)?
            .ok_or(X11Error::Unsupported("SHAPE"))?;
        check_shape_kind(version, kind)?;
        Ok(version)
    }

    // Set (or with None reset) one region of an owned window, confirmed by a core barrier.
    fn native_shape_set(
        &mut self,
        window: X11Window,
        kind: X11ShapeKind,
        rectangles: Option<&[PixelRect]>,
        x: i16,
        y: i16,
    ) -> Result<(), X11Error> {
        self.check_window(window)?;
        let mut wire = Vec::new();
        for rectangle in rectangles.unwrap_or_default() {
            let field = |value: Result<i16, _>| value.map_err(|_| X11Error::Invalid("shape"));
            let size = |value: Result<u16, _>| value.map_err(|_| X11Error::Invalid("shape"));
            put_u16(&mut wire, field(i16::try_from(rectangle.x()))? as u16);
            put_u16(&mut wire, field(i16::try_from(rectangle.y()))? as u16);
            put_u16(&mut wire, size(u16::try_from(rectangle.width()))?);
            put_u16(&mut wire, size(u16::try_from(rectangle.height()))?);
        }
        let version = self.shape_version(kind)?;
        let mut bytes = if rectangles.is_some() {
            request(
                version.opcode,
                SHAPE_RECTANGLES_OPCODE,
                SHAPE_RECTANGLES_FIXED_BYTES + wire.len(),
            )
        } else {
            request(version.opcode, SHAPE_MASK_OPCODE, SHAPE_MASK_BYTES)
        };
        bytes.extend([
            SHAPE_SET_OPERATION,
            shape_kind_wire(kind),
            SHAPE_UNSORTED,
            0,
        ]);
        put_u32(&mut bytes, window.id);
        put_u16(&mut bytes, x as u16);
        put_u16(&mut bytes, y as u16);
        if rectangles.is_some() {
            bytes.extend(wire);
        } else {
            put_u32(&mut bytes, 0);
        }
        let token = self.send(&bytes)?;
        self.confirm(&[token])
    }

    // Whether the bounding and clip regions are explicitly shaped.
    fn native_shape_query(&mut self, window: X11Window) -> Result<(bool, bool), X11Error> {
        self.check_window(window)?;
        let version = self
            .native_extension_version(X11NativeExtension::Shape)?
            .ok_or(X11Error::Unsupported("SHAPE"))?;
        let mut bytes = request(version.opcode, SHAPE_EXTENTS_OPCODE, RESOURCE_REQUEST_BYTES);
        put_u32(&mut bytes, window.id);
        let token = self.send(&bytes)?;
        let reply = self.await_core_reply(token)?;
        let mut fields = Cursor::new(&reply.header);
        fields.skip(CORE_REPLY_DATA_OFFSET)?;
        let bounding = protocol_bool(fields.u8()?)?;
        let clip = protocol_bool(fields.u8()?)?;
        if !reply.additional.is_empty() {
            return Err(X11Error::Invalid("shape extents reply"));
        }
        Ok((bounding, clip))
    }
}

fn shape_kind_wire(kind: X11ShapeKind) -> u8 {
    match kind {
        X11ShapeKind::Bounding => SHAPE_BOUNDING_KIND,
        X11ShapeKind::Clip => SHAPE_CLIP_KIND,
        X11ShapeKind::Input => SHAPE_INPUT_KIND,
    }
}

fn check_shape_kind(version: X11NativeVersion, kind: X11ShapeKind) -> Result<(), X11Error> {
    if kind == X11ShapeKind::Input && (version.major, version.minor) < X11_SHAPE_INPUT_VERSION {
        return Err(X11Error::Unsupported("SHAPE input regions"));
    }
    Ok(())
}

impl X11Connection {
    fn native_shape_rectangles(
        &mut self,
        opcode: u8,
        window: X11PeerWindow,
        kind: X11ShapeKind,
    ) -> Result<Vec<PixelRect>, X11Error> {
        self.check_peer(window)?;
        let mut bytes = request(
            opcode,
            SHAPE_GET_RECTANGLES_OPCODE,
            SHAPE_GET_RECTANGLES_BYTES,
        );
        put_u32(&mut bytes, window.id);
        bytes.extend([shape_kind_wire(kind), 0, 0, 0]);
        let token = self.send(&bytes)?;
        let reply = self.await_core_reply(token)?;
        let mut fields = Cursor::new(&reply.header);
        fields.skip(CORE_REPLY_DATA_OFFSET)?;
        let count = fields.u32()? as usize;
        if reply.header[SHAPE_ORDERING_OFFSET] > SHAPE_MAX_ORDERING
            || count * NATIVE_SHAPE_RECTANGLE_BYTES != reply.additional.len()
        {
            return Err(X11Error::Invalid("shape rectangle reply"));
        }
        reply
            .additional
            .chunks_exact(NATIVE_SHAPE_RECTANGLE_BYTES)
            .map(|bytes| {
                let mut fields = Cursor::new(bytes);
                PixelRect::new(
                    i64::from(fields.i16()?),
                    i64::from(fields.i16()?),
                    u32::from(fields.u16()?),
                    u32::from(fields.u16()?),
                )
                .map_err(|_| X11Error::Invalid("shape rectangle"))
            })
            .collect()
    }

    // GTK combine_child_shapes: the union of mapped, non-input-only children's regions (input
    // regions also intersect child input shapes), optionally merged with the parent's region.
    fn native_child_shapes(
        &mut self,
        window: X11Window,
        children: Vec<X11Window>,
        kind: X11ShapeKind,
        merge: bool,
        parent_input_specified: bool,
    ) -> Result<(), X11Error> {
        self.check_window(window)?;
        for child in &children {
            self.check_window(*child)?;
        }
        let opcode = self.shape_version(kind)?.opcode;
        let peer = self.peer_window(window.id)?;
        let geometry = self.query_window_geometry(peer)?.geometry;
        let tree = self.query_window_tree(peer)?;
        let local_bounds = |width: u16, height: u16| {
            PixelRect::new(0, 0, u32::from(width), u32::from(height))
                .map_err(|_| X11Error::Invalid("shape bounds"))
        };
        let bounds = local_bounds(geometry.width, geometry.height)?;
        let mut rectangles = Vec::new();
        if merge {
            let mut kinds = Vec::new();
            if self.native_shape_query(window)?.0 {
                kinds.push(X11ShapeKind::Bounding);
            }
            if kind == X11ShapeKind::Input && parent_input_specified {
                kinds.push(X11ShapeKind::Input);
            }
            for parent_kind in kinds {
                let parent = self.native_shape_rectangles(opcode, peer, parent_kind)?;
                rectangles.extend(
                    parent
                        .into_iter()
                        .filter_map(|rect| rect.intersection(bounds)),
                );
            }
        }
        for child in children {
            let Some(child_peer) = tree
                .children
                .iter()
                .find(|candidate| candidate.id == child.id)
                .copied()
            else {
                continue;
            };
            let attributes = self.query_window_attributes(child_peer)?;
            if attributes.map_state == X11WindowMapState::Unmapped || attributes.input_only {
                continue;
            }
            let child_geometry = self.query_window_geometry(child_peer)?.geometry;
            let local = local_bounds(child_geometry.width, child_geometry.height)?;
            let bounding =
                self.native_shape_rectangles(opcode, child_peer, X11ShapeKind::Bounding)?;
            let input = if kind == X11ShapeKind::Input {
                Some(self.native_shape_rectangles(opcode, child_peer, X11ShapeKind::Input)?)
            } else {
                None
            };
            for rectangle in bounding
                .into_iter()
                .filter_map(|rect| rect.intersection(local))
            {
                let pieces = match &input {
                    None => vec![rectangle],
                    Some(input) => input
                        .iter()
                        .filter_map(|input| input.intersection(rectangle))
                        .collect(),
                };
                for piece in pieces {
                    let translated = PixelRect::new(
                        piece.x() + i64::from(child_geometry.x),
                        piece.y() + i64::from(child_geometry.y),
                        piece.width(),
                        piece.height(),
                    )
                    .map_err(|_| X11Error::Invalid("child shape translation"))?;
                    rectangles.extend(translated.intersection(bounds));
                }
            }
        }
        // All observations precede the one mutating region request.
        self.native_shape_set(window, kind, Some(&rectangles), 0, 0)
    }
}

const XKB_USE_EXTENSION_BYTES: usize = WORD_BYTES * 2;
const XKB_REQUIRED_VERSION: (u32, u32) = (1, 0);
const XKB_CORE_KEYBOARD: u16 = 0x0100;
const XKB_GET_STATE_OPCODE: u8 = 4;
const XKB_GET_CONTROLS_OPCODE: u8 = 6;
const XKB_CONTROLS_REPLY_BYTES: usize = 92;
const XKB_CONTROLS_NUM_GROUPS_OFFSET: usize = 9;
const XKB_GET_MAP_OPCODE: u8 = 8;
const XKB_GET_NAMES_OPCODE: u8 = 17;
const XKB_GET_MAP_BYTES: usize = WORD_BYTES * 7;
const XKB_GET_NAMES_BYTES: usize = WORD_BYTES * 3;
const XKB_GET_MAP_COMPONENTS: u16 = (1 << 0) | (1 << 1) | (1 << 2) | (1 << 6);
const XKB_VIRTUAL_MODIFIER_NAMES: u32 = 1 << 11;
const XKB_MAP_HEAD_RANGE_BYTES: usize = 8;
const XKB_MAP_TAIL_RANGE_BYTES: usize = 6;
const XKB_REPLY_SUPPORTED_OFFSET: usize = 1;
const XKB_MAXIMUM_GROUPS: u8 = 4;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11XkbState {
    pub modifiers: u8,
    pub base_modifiers: u8,
    pub latched_modifiers: u8,
    pub locked_modifiers: u8,
    pub group: u8,
    pub request: X11Request,
}

#[derive(Debug)]
pub struct X11XkbMapObservation {
    pub mapping: X11Reply,
    pub names: X11Reply,
    pub state: X11XkbState,
    pub num_groups: u8,
    pub virtual_role_atoms: [Option<X11Atom>; 3],
}

impl X11Connection {
    fn native_xkb_state(&mut self, opcode: u8) -> Result<X11XkbState, X11Error> {
        let mut bytes = request(opcode, XKB_GET_STATE_OPCODE, RESOURCE_REQUEST_BYTES);
        put_u16(&mut bytes, XKB_CORE_KEYBOARD);
        put_u16(&mut bytes, 0);
        let token = self.send(&bytes)?;
        let reply = self.await_core_reply(token)?;
        if !reply.additional.is_empty() {
            return Err(X11Error::Invalid("XKB state reply extent"));
        }
        let mut fields = Cursor::new(&reply.header);
        fields.skip(CORE_REPLY_DATA_OFFSET)?;
        let modifiers = fields.u8()?;
        let base_modifiers = fields.u8()?;
        let latched_modifiers = fields.u8()?;
        let locked_modifiers = fields.u8()?;
        let group = fields.u8()?;
        if group >= XKB_MAXIMUM_GROUPS {
            return Err(X11Error::Invalid("XKB effective group"));
        }
        Ok(X11XkbState {
            modifiers,
            base_modifiers,
            latched_modifiers,
            locked_modifiers,
            group,
            request: token,
        })
    }

    fn native_xkb_map(&mut self) -> Result<Option<X11XkbMapObservation>, X11Error> {
        let Some(version) = self.native_extension_version(X11NativeExtension::Xkb)? else {
            return Ok(None);
        };
        let mut bytes = request(version.opcode, XKB_GET_MAP_OPCODE, XKB_GET_MAP_BYTES);
        put_u16(&mut bytes, XKB_CORE_KEYBOARD);
        put_u16(&mut bytes, XKB_GET_MAP_COMPONENTS);
        put_u16(&mut bytes, 0);
        bytes.extend([0; XKB_MAP_HEAD_RANGE_BYTES]);
        put_u16(&mut bytes, u16::MAX);
        bytes.extend([0; XKB_MAP_TAIL_RANGE_BYTES]);
        put_u16(&mut bytes, 0);
        let token = self.send(&bytes)?;
        let mapping = self.await_core_reply(token)?;
        let mut bytes = request(version.opcode, XKB_GET_NAMES_OPCODE, XKB_GET_NAMES_BYTES);
        put_u16(&mut bytes, XKB_CORE_KEYBOARD);
        put_u16(&mut bytes, 0);
        put_u32(&mut bytes, XKB_VIRTUAL_MODIFIER_NAMES);
        let token = self.send(&bytes)?;
        let names = self.await_core_reply(token)?;
        let mut virtual_role_atoms = [None; 3];
        for (index, name) in [b"Meta".as_slice(), b"Super", b"Hyper"]
            .into_iter()
            .enumerate()
        {
            virtual_role_atoms[index] =
                self.intern_atom(&X11AtomName::new(name.to_vec())?, true)?;
        }
        let mut bytes = request(
            version.opcode,
            XKB_GET_CONTROLS_OPCODE,
            RESOURCE_REQUEST_BYTES,
        );
        put_u16(&mut bytes, XKB_CORE_KEYBOARD);
        put_u16(&mut bytes, 0);
        let token = self.send(&bytes)?;
        let controls = self.await_core_reply(token)?;
        if controls.header.len() + controls.additional.len() != XKB_CONTROLS_REPLY_BYTES {
            return Err(X11Error::Invalid("XKB controls reply extent"));
        }
        let num_groups = controls.header[XKB_CONTROLS_NUM_GROUPS_OFFSET];
        if num_groups > XKB_MAXIMUM_GROUPS {
            return Err(X11Error::Invalid("XKB controls group count"));
        }
        let state = self.native_xkb_state(version.opcode)?;
        if num_groups != 0 && state.group >= num_groups {
            return Err(X11Error::Invalid("XKB state group outside controls"));
        }
        Ok(Some(X11XkbMapObservation {
            mapping,
            names,
            state,
            num_groups,
            virtual_role_atoms,
        }))
    }
}

const STARTUP_BROADCAST_MASK: u32 = 1 << 22;
const STARTUP_SENDER_EDGE: u16 = 1;

impl X11Connection {
    // GDK's broadcast_startup_message "remove" (spaces, quotes, backslashes escaped, empty ID
    // allowed) from a temporary sender destroyed even when a chunk fails; NUL is refused.
    fn native_startup_complete(&mut self, identifier: String) -> Result<(), X11Error> {
        if identifier.contains('\0') {
            return Err(X11Error::Invalid("startup notification identifier"));
        }
        let mut message = b"remove: ID=\"".to_vec();
        for byte in identifier.as_bytes() {
            if matches!(*byte, b'\\' | b'"' | b' ') {
                message.push(b'\\');
            }
            message.push(*byte);
        }
        message.extend([b'"', 0]);
        let begin = self.resolve_atom(b"_NET_STARTUP_INFO_BEGIN")?;
        let continuation = self.resolve_atom(b"_NET_STARTUP_INFO")?;
        let edge = STARTUP_SENDER_EDGE;
        let geometry = X11WindowGeometry {
            x: 0,
            y: 0,
            width: edge,
            height: edge,
        };
        let (sender, create) = self.create_window(geometry, X11EventMask(0))?;
        let mut sent = vec![create];
        let mut result = Ok(());
        for (index, chunk) in message.chunks(CLIENT_MESSAGE_BYTES).enumerate() {
            let mut bytes = request(OPCODE_SEND_EVENT, 0, SEND_EVENT_BYTES);
            put_u32(&mut bytes, self.screen().root);
            put_u32(&mut bytes, STARTUP_BROADCAST_MASK);
            bytes.extend([EVENT_CLIENT_MESSAGE, PROPERTY_FORMAT_BYTES, 0, 0]);
            put_u32(&mut bytes, sender.id);
            put_u32(
                &mut bytes,
                if index == 0 {
                    begin.id
                } else {
                    continuation.id
                },
            );
            bytes.extend_from_slice(chunk);
            bytes.resize(SEND_EVENT_BYTES, 0);
            match self.send(&bytes) {
                Ok(request) => sent.push(request),
                Err(error) => {
                    result = Err(error);
                    break;
                }
            }
        }
        sent.push(self.destroy_window(sender)?);
        result?;
        self.confirm(&sent)
    }
}
const CORE_GRAB_POINTER_OPCODE: u8 = 26;
const CORE_GRAB_KEYBOARD_OPCODE: u8 = 31;
const CORE_GRAB_ASYNCHRONOUS: u8 = 1;
const CORE_POINTER_GRAB_BYTES: usize = WORD_BYTES * 6;
const CORE_KEYBOARD_GRAB_BYTES: usize = WORD_BYTES * 4;
const CORE_POINTER_GRAB_EVENT_MASK: u16 = 0x3ffc;
const CORE_GRAB_REPLY_STATUS: usize = 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11CoreGrabStatus {
    Success,
    AlreadyGrabbed,
    InvalidTime,
    NotViewable,
    Frozen,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11CoreGrabObservation {
    pub window: X11Window,
    pub pointer: bool,
    pub status: X11CoreGrabStatus,
    pub request: X11Request,
}

fn decode_core_grab_status(status: u8) -> Result<X11CoreGrabStatus, X11Error> {
    match status {
        0 => Ok(X11CoreGrabStatus::Success),
        1 => Ok(X11CoreGrabStatus::AlreadyGrabbed),
        2 => Ok(X11CoreGrabStatus::InvalidTime),
        3 => Ok(X11CoreGrabStatus::NotViewable),
        4 => Ok(X11CoreGrabStatus::Frozen),
        _ => Err(X11Error::Invalid("native grab status")),
    }
}

impl X11Connection {
    fn native_core_grab(
        &mut self,
        window: X11Window,
        owner_events: bool,
        pointer: Option<(u16, Option<X11Window>)>,
        time: X11FocusTime,
    ) -> Result<X11CoreGrabObservation, X11Error> {
        self.native_core_grab_with_cursor(window, owner_events, pointer, time, 0)
    }

    // A granted core grab replaces any drag grab on the same channel.
    fn native_core_grab_with_cursor(
        &mut self,
        window: X11Window,
        owner_events: bool,
        pointer: Option<(u16, Option<X11Window>)>,
        time: X11FocusTime,
        cursor: u32,
    ) -> Result<X11CoreGrabObservation, X11Error> {
        self.check_window(window)?;
        let mut bytes = match pointer {
            Some(_) => request(
                CORE_GRAB_POINTER_OPCODE,
                u8::from(owner_events),
                CORE_POINTER_GRAB_BYTES,
            ),
            None => request(
                CORE_GRAB_KEYBOARD_OPCODE,
                u8::from(owner_events),
                CORE_KEYBOARD_GRAB_BYTES,
            ),
        };
        put_u32(&mut bytes, window.id);
        if let Some((events, confine)) = pointer {
            if events & !CORE_POINTER_GRAB_EVENT_MASK != 0 {
                return Err(X11Error::Invalid("core pointer grab events"));
            }
            if let Some(confine) = confine {
                self.check_window(confine)?;
            }
            put_u16(&mut bytes, events);
            bytes.extend([CORE_GRAB_ASYNCHRONOUS; 2]);
            put_u32(&mut bytes, confine.map_or(0, |window| window.id));
            put_u32(&mut bytes, cursor);
            put_u32(&mut bytes, time.value);
        } else {
            put_u32(&mut bytes, time.value);
            bytes.extend([CORE_GRAB_ASYNCHRONOUS, CORE_GRAB_ASYNCHRONOUS, 0, 0]);
        }
        let token = self.send(&bytes)?;
        let reply = self.await_core_reply(token)?;
        if !reply.additional.is_empty() {
            return Err(X11Error::Invalid("core grab reply extent"));
        }
        let status = decode_core_grab_status(reply.header[CORE_GRAB_REPLY_STATUS])?;
        if status == X11CoreGrabStatus::Success {
            self.supersede_drag_grab(pointer.is_some());
        }
        Ok(X11CoreGrabObservation {
            window,
            pointer: pointer.is_some(),
            status,
            request: token,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11MotionTimeCoord {
    pub time: u32,
    pub x: i16,
    pub y: i16,
}

#[derive(Debug)]
pub struct X11MotionHistoryObservation {
    pub window: X11PeerWindow,
    pub request: X11Request,
    pub events: Vec<X11MotionTimeCoord>,
}

impl X11Connection {
    /// Core history is a server snapshot, including borders at the window's
    /// current placement. Time0 is CurrentTime; wrap/range rules belong to X11.
    pub fn query_motion_history(
        &mut self,
        window: X11PeerWindow,
        start: u32,
        stop: u32,
    ) -> Result<X11MotionHistoryObservation, X11Error> {
        self.check_peer(window)?;
        let mut bytes = request(
            CORE_GET_MOTION_EVENTS_OPCODE,
            0,
            CORE_GET_MOTION_EVENTS_BYTES,
        );
        put_u32(&mut bytes, window.id);
        put_u32(&mut bytes, start);
        put_u32(&mut bytes, stop);
        let request = self.send(&bytes)?;
        let reply = self.await_core_reply(request)?;
        let mut header = Cursor::new(&reply.header);
        header.skip(CORE_REPLY_DATA_OFFSET)?;
        let count = header.u32()? as usize;
        if count.checked_mul(CORE_TIME_COORD_BYTES) != Some(reply.additional.len()) {
            return self.close_with(X11Error::Invalid("motion history reply"));
        }
        let mut coordinates = Cursor::new(&reply.additional);
        let events = (0..count)
            .map(|_| {
                Ok(X11MotionTimeCoord {
                    time: coordinates.u32()?,
                    x: coordinates.i16()?,
                    y: coordinates.i16()?,
                })
            })
            .collect::<Result<_, X11Error>>()?;
        Ok(X11MotionHistoryObservation {
            window,
            request,
            events,
        })
    }
}

const CORE_GRAB_SERVER_OPCODE: u8 = 36;
const CORE_UNGRAB_SERVER_OPCODE: u8 = 37;

impl X11Connection {
    /// Ask the clipboard manager to save targets (ICCCM SAVE_TARGETS); false when none owns
    /// CLIPBOARD_MANAGER. A sent conversion proves neither acceptance nor storage.
    pub fn store_clipboard(
        &mut self,
        window: X11Window,
        time: u32,
        targets: &[X11AtomName],
    ) -> Result<bool, X11Error> {
        self.check_window(window)?;
        let manager = self.resolve_atom(b"CLIPBOARD_MANAGER")?;
        let save = self.resolve_atom(b"SAVE_TARGETS")?;
        if self.get_selection_owner(manager)?.window.is_none() {
            return Ok(false);
        }
        let mut property = None;
        if !targets.is_empty() {
            let selection = self.resolve_atom(b"GDK_SELECTION")?;
            let ids = targets
                .iter()
                .map(|name| Ok(self.resolve_atom(name.as_bytes())?.id))
                .collect::<Result<Vec<_>, X11Error>>()?;
            let values = X11PropertyData::from_words(ids)?;
            let atom_type = self.predefined(PREDEFINED_ATOM);
            self.change_property(window, selection, atom_type, &values)?;
            property = Some(selection);
        }
        self.convert_selection(window, manager, save, property, time)?;
        Ok(true)
    }

    /// Under a server grab (always released), walk QueryPointer from the screen root down to the
    /// deepest child: the root query first, then one observation per descended window.
    pub fn pointer_window_snapshot(
        &mut self,
        screen: usize,
    ) -> Result<Vec<X11PointerObservation>, X11Error> {
        let selected_root = self.desktop_root(screen)?;
        let grab = self.send(&request(CORE_GRAB_SERVER_OPCODE, 0, WORD_BYTES))?;
        let mut observations = Vec::new();
        let result = (|| {
            let initial = self.query_window_pointer(selected_root)?;
            observations.push(initial);
            let mut next = if initial.root == selected_root {
                initial.child
            } else {
                Some(initial.root)
            };
            while let Some(window) = next {
                if observations
                    .iter()
                    .skip(1)
                    .any(|seen| seen.window == window)
                {
                    return Err(X11Error::Invalid("pointer window ancestry cycle"));
                }
                let observed = self.query_window_pointer(window)?;
                observations.push(observed);
                if !observed.same_screen
                    || observed.root != initial.root
                    || observed.root_x != initial.root_x
                    || observed.root_y != initial.root_y
                {
                    return Err(X11Error::Invalid("pointer moved during window query"));
                }
                next = observed.child;
            }
            Ok(())
        })();
        let ungrab = self.send(&request(CORE_UNGRAB_SERVER_OPCODE, 0, WORD_BYTES))?;
        result?;
        self.confirm(&[grab, ungrab])?;
        Ok(observations)
    }
}

const XKB_SELECT_EVENTS_OPCODE: u8 = 1;
const XKB_PER_CLIENT_FLAGS_OPCODE: u8 = 21;
const XKB_PER_CLIENT_FLAGS_BYTES: usize = WORD_BYTES * 7;
const XKB_DETECTABLE_AUTOREPEAT: u32 = 1;
const XKB_SELECT_EVENTS_BYTES: usize = WORD_BYTES * 5;
const XKB_EVENT_NEW_KEYBOARD: u8 = 0;
const XKB_EVENT_MAP: u8 = 1;
const XKB_EVENT_STATE: u8 = 2;
const XKB_SELECTED_EVENTS: u16 =
    (1 << XKB_EVENT_NEW_KEYBOARD) | (1 << XKB_EVENT_MAP) | (1 << XKB_EVENT_STATE);
const XKB_ALL_MAP_PARTS: u16 = 0x00ff;
const XKB_ALL_STATE_PARTS: u16 = 0x3fff;
const XKB_SELECTED_STATE_PARTS: u16 = (1 << 0) | (1 << 4);
const XKB_FIRST_EXTENSION_EVENT: u8 = 64;
const XKB_NEW_KEYBOARD_RANGE_AND_REQUEST_BYTES: usize = 6;
const XKB_STATE_GROUP_COMPAT_AND_BUTTON_BYTES: usize = 12;

// Fixed XKB packets stay available in full; named fields are only the subset the canonical keymap
// consumes, and an event state cannot impersonate a query token.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11XkbEvent {
    pub event_base: u8,
    pub time_ms: u32,
    pub device: u8,
    pub notification: X11XkbNotification,
    pub bytes: [u8; SERVER_PACKET_BYTES],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11XkbNotification {
    NewKeyboard {
        old_device: u8,
        changed: u16,
    },
    Map {
        changed: u16,
    },
    State {
        modifiers: u8,
        base_modifiers: u8,
        latched_modifiers: u8,
        locked_modifiers: u8,
        group: u8,
        changed: u16,
    },
}

impl X11Connection {
    // Select new-keyboard, map and state notifications for the core keyboard. False means
    // XKB is unavailable.
    fn native_xkb_select_events(&mut self) -> Result<bool, X11Error> {
        let Some(version) = self.native_extension_version(X11NativeExtension::Xkb)? else {
            return Ok(false);
        };
        let mut bytes = request(
            version.opcode,
            XKB_SELECT_EVENTS_OPCODE,
            XKB_SELECT_EVENTS_BYTES,
        );
        put_u16(&mut bytes, XKB_CORE_KEYBOARD);
        put_u16(&mut bytes, XKB_SELECTED_EVENTS);
        put_u16(&mut bytes, 0);
        put_u16(
            &mut bytes,
            (1 << XKB_EVENT_NEW_KEYBOARD) | (1 << XKB_EVENT_MAP),
        );
        put_u16(&mut bytes, XKB_ALL_MAP_PARTS);
        put_u16(&mut bytes, XKB_ALL_MAP_PARTS);
        put_u16(&mut bytes, XKB_ALL_STATE_PARTS);
        put_u16(&mut bytes, XKB_SELECTED_STATE_PARTS);
        let token = self.send(&bytes)?;
        self.confirm(&[token])?;
        Ok(true)
    }

    // XkbSetDetectableAutoRepeat: PerClientFlags turning the flag on; true only when the
    // server supports it and reports it set. False also means XKB is unavailable.
    fn native_xkb_detectable_autorepeat(&mut self) -> Result<bool, X11Error> {
        let Some(version) = self.native_extension_version(X11NativeExtension::Xkb)? else {
            return Ok(false);
        };
        let mut bytes = request(
            version.opcode,
            XKB_PER_CLIENT_FLAGS_OPCODE,
            XKB_PER_CLIENT_FLAGS_BYTES,
        );
        put_u16(&mut bytes, XKB_CORE_KEYBOARD);
        put_u16(&mut bytes, 0);
        put_u32(&mut bytes, XKB_DETECTABLE_AUTOREPEAT);
        put_u32(&mut bytes, XKB_DETECTABLE_AUTOREPEAT);
        bytes.extend([0; WORD_BYTES * 3]);
        let token = self.send(&bytes)?;
        let reply = self.await_core_reply(token)?;
        let mut fields = Cursor::new(&reply.header);
        fields.skip(CORE_REPLY_DATA_OFFSET)?;
        let supported = fields.u32()?;
        let value = fields.u32()?;
        Ok(supported & value & XKB_DETECTABLE_AUTOREPEAT != 0)
    }

    fn classify_selection_owner_change(&self, event: &mut X11Event) -> Result<(), X11Error> {
        let X11EventKind::Opaque { event_type, bytes } = &event.kind else {
            return Ok(());
        };
        if self
            .xfixes_event_base
            .and_then(|base| base.checked_add(XFIXES_SELECTION_NOTIFY_EVENT))
            != Some(*event_type)
        {
            return Ok(());
        }
        let mut fields = Cursor::new(bytes);
        let _response = fields.u8()?;
        let reason = fields.u8()?;
        let _sequence = fields.u16()?;
        let window = self.peer_window(fields.u32()?)?;
        let owner_id = fields.u32()?;
        let owner = if owner_id == 0 {
            None
        } else {
            Some(self.peer_window(owner_id)?)
        };
        let selection = self.observed_atom(fields.u32()?)?;
        let time_ms = fields.u32()?;
        let selection_time_ms = fields.u32()?;
        event.kind = X11EventKind::SelectionOwnerChanged(X11SelectionOwnerChange {
            window,
            owner,
            selection,
            reason,
            time_ms,
            selection_time_ms,
        });
        Ok(())
    }

    fn classify_xkb_event(&self, event: &mut X11Event) -> Result<(), X11Error> {
        let X11EventKind::Opaque { event_type, bytes } = &event.kind else {
            return Ok(());
        };
        if self.xkb_event_base != Some(*event_type) {
            return Ok(());
        }
        let bytes = *bytes;
        let mut fields = Cursor::new(&bytes);
        let _response = fields.u8()?;
        let subtype = fields.u8()?;
        let _sequence = fields.u16()?;
        let time_ms = fields.u32()?;
        let device = fields.u8()?;
        let notification = match subtype {
            XKB_EVENT_NEW_KEYBOARD => {
                let old_device = fields.u8()?;
                fields.skip(XKB_NEW_KEYBOARD_RANGE_AND_REQUEST_BYTES)?;
                X11XkbNotification::NewKeyboard {
                    old_device,
                    changed: fields.u16()?,
                }
            }
            XKB_EVENT_MAP => {
                let _pointer_button_actions = fields.u8()?;
                X11XkbNotification::Map {
                    changed: fields.u16()?,
                }
            }
            XKB_EVENT_STATE => {
                let modifiers = fields.u8()?;
                let base_modifiers = fields.u8()?;
                let latched_modifiers = fields.u8()?;
                let locked_modifiers = fields.u8()?;
                let group = fields.u8()?;
                if group >= XKB_MAXIMUM_GROUPS {
                    return Err(X11Error::Invalid("XKB event effective group"));
                }
                fields.skip(XKB_STATE_GROUP_COMPAT_AND_BUTTON_BYTES)?;
                X11XkbNotification::State {
                    modifiers,
                    base_modifiers,
                    latched_modifiers,
                    locked_modifiers,
                    group,
                    changed: fields.u16()?,
                }
            }
            _ => return Ok(()),
        };
        event.kind = X11EventKind::Xkb(X11XkbEvent {
            event_base: bytes[0] & EVENT_TYPE_MASK,
            time_ms,
            device,
            notification,
            bytes,
        });
        Ok(())
    }
}
