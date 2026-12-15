//! Module: hex_toolkit.x11.cursor
//! Purpose: Own color/bitmap cursors on windows and cursor-carrying pointer grabs.
//! Created: 2026-10-27
//! Architecture: The X11 worker negotiates XRender, uploads premultiplied pixels, installs the
//! cursor, then frees temporary IDs; a barrier confirms the server processed the writes without
//! errors. Cursor leases keep server cursors until retired. Core bitmap fallback shares
//! libXcursor's four color-reduction policies; cursor fonts use OpenFont.
//! Wire layouts: X.Org Render protocol 0.5+ (X11R7.7 renderproto.txt) and core xproto
//! (X11R7.7 x11protocol.html), under xorg.freedesktop.org/archive/X11R7.7/doc.

use super::{
    CORE_REPLY_DATA_OFFSET, Cursor, MAX_X11_IMAGE_REQUEST_BYTES, OPCODE_CHANGE_WINDOW_ATTRIBUTES,
    OPCODE_CREATE_GC, OPCODE_FREE_GC, OPCODE_FREE_PIXMAP, WORD_BYTES, X11Connection,
    X11CoreGrabObservation, X11Error, X11FocusTime, X11NativeExtension, X11NativeVersion,
    X11Request, X11Window, put_u16, put_u32, request,
};
use crate::surface::RgbaPixel;

/// Largest accepted cursor edge; it also bounds the serial span an upload may need.
pub const MAX_X11_CURSOR_EDGE: u16 = 1024;
/// Last even source glyph of the core cursor font.
pub const MAX_X11_CURSOR_GLYPH: u16 = 152;
pub const X11_CURSOR_REPLACEMENT_VERSION: (u32, u32) = (2, 0);
const CURSOR_CHANNEL_BITS: u8 = 8;
const CURSOR_CHANNEL_MAX: u32 = u8::MAX as u32;
const CURSOR_CHANNEL_ROUNDING: u32 = CURSOR_CHANNEL_MAX / 2;
const CURSOR_DEPTH: u8 = 32;
const CURSOR_PIXEL_BYTES: usize = 4;
const CURSOR_PIXMAP_OPCODE: u8 = 53;
const CURSOR_PUT_IMAGE_OPCODE: u8 = 72;
const CURSOR_FREE_OPCODE: u8 = 95;
const CURSOR_Z_PIXMAP: u8 = 2;
const CURSOR_XY_BITMAP: u8 = 0;
const CURSOR_BITMAP_DEPTH: u8 = 1;
const CURSOR_CORE_CREATE_OPCODE: u8 = 93;
const CURSOR_CORE_CREATE_BYTES: usize = 32;
const CURSOR_OPEN_FONT_OPCODE: u8 = 45;
const CURSOR_CLOSE_FONT_OPCODE: u8 = 46;
const CURSOR_GLYPH_CREATE_OPCODE: u8 = 94;
const CURSOR_GLYPH_CREATE_BYTES: usize = 32;
const CURSOR_FONT_HEADER_BYTES: usize = 12;
const CURSOR_FONT_NAME: &[u8] = b"cursor";
const XFIXES_CURSOR_REPLACE_OPCODE: u8 = 26;
const XFIXES_CURSOR_REPLACE_BYTES: usize = 12;
const CURSOR_BITMAP_GC_BYTES: usize = CURSOR_FIXED_REQUEST_BYTES + 2 * WORD_BYTES;
const CURSOR_GC_FOREGROUND_BACKGROUND: u32 = (1 << 2) | (1 << 3);
const CURSOR_ALPHA_THRESHOLD: u32 = 128;
const CURSOR_BRIGHTNESS_WEIGHTS: [u32; 3] = [153, 301, 58];
const CURSOR_BRIGHTNESS_SHIFT: u32 = 9;
const CURSOR_UNPREMULTIPLY_SCALE: u32 = 256;
const CURSOR_ORDERED_DITHER: [[u32; 2]; 2] = [[1, 3], [4, 2]];
const CURSOR_DITHER_LEVELS: u32 = 5;
const CURSOR_DITHER_ROUNDING: u32 = CURSOR_CHANNEL_MAX / 2;
const CURSOR_DIFFUSION_WEIGHTS: [i64; 3] = [7, 3, 5];
const CURSOR_DIFFUSION_SHIFT: u32 = 4;
const CURSOR_BITMAP_PLANES: u64 = 2;
const CURSOR_FIXED_REQUEST_BYTES: usize = 16;
const CURSOR_IMAGE_REQUEST_BYTES: usize = 24;
const CURSOR_RESOURCE_REQUEST_BYTES: usize = 8;
const CURSOR_ACTIVE_GRAB_OPCODE: u8 = 30;
const CURSOR_CURRENT_TIME: u32 = 0;
const CURSOR_WINDOW_ATTRIBUTE: u32 = 1 << 14;
const RENDER_FORMAT_QUERY_OPCODE: u8 = 1;
const RENDER_PICTURE_CREATE_OPCODE: u8 = 4;
const RENDER_PICTURE_FREE_OPCODE: u8 = 7;
const RENDER_CURSOR_CREATE_OPCODE: u8 = 27;
const RENDER_ANIM_CURSOR_CREATE_OPCODE: u8 = 31;
const RENDER_ANIM_CURSOR_HEADER_BYTES: usize = 8;
const RENDER_ANIM_CURSOR_ELEMENT_BYTES: usize = 8;
const RENDER_ANIM_CURSOR_VERSION: (u32, u32) = (0, 8);
const RENDER_PICTURE_CREATE_BYTES: usize = 20;
const RENDER_DIRECT_FORMAT: u8 = 1;
const RENDER_FORMAT_BYTES: usize = 28;
const RENDER_VISUAL_BYTES: usize = 8;
const RENDER_CURSOR_VERSION: (u32, u32) = (0, 5);
const RENDER_SUBPIXEL_VERSION: (u32, u32) = (0, 6);
const CURSOR_CLEANUP_RESOURCES: usize = 4;
// Worst-case upload: one image request per bitmap row and plane, plus fixed requests.
const CURSOR_UPLOAD_REQUESTS: u64 = MAX_X11_CURSOR_EDGE as u64 * CURSOR_BITMAP_PLANES + 19;

type CursorResources = [Option<CursorResource>; CURSOR_CLEANUP_RESOURCES];

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum X11CursorDither {
    #[default]
    Threshold,
    Median,
    Ordered,
    Diffuse,
}

/// Connection policy; changing it affects later constructions only.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11CursorPolicy {
    pub prefer_argb: bool,
    pub animate: bool,
    pub dither: X11CursorDither,
}

impl Default for X11CursorPolicy {
    fn default() -> Self {
        Self {
            prefer_argb: true,
            animate: true,
            dither: X11CursorDither::Threshold,
        }
    }
}

/// Capabilities use the same policy and actual ARGB format discovery as creation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11CursorCapabilities {
    pub policy: X11CursorPolicy,
    pub argb: bool,
    pub animation: bool,
}

#[derive(Clone, Copy)]
enum CursorRasterSupport {
    Argb {
        version: X11NativeVersion,
        format: u32,
    },
    Core(X11CursorDither),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct X11CursorImage {
    width: u16,
    height: u16,
    hotspot: [u16; 2],
    pixels: Vec<RgbaPixel>,
}

impl X11CursorImage {
    pub fn new(
        width: u16,
        height: u16,
        hotspot: [u16; 2],
        pixels: &[RgbaPixel],
    ) -> Result<Self, X11Error> {
        if width == 0
            || height == 0
            || width > MAX_X11_CURSOR_EDGE
            || height > MAX_X11_CURSOR_EDGE
            || hotspot[0] >= width
            || hotspot[1] >= height
            || pixels.len() != usize::from(width) * usize::from(height)
        {
            return Err(X11Error::Invalid("cursor image geometry"));
        }
        Ok(Self {
            width,
            height,
            hotspot,
            pixels: pixels.to_vec(),
        })
    }

    pub fn dimensions(&self) -> [u16; 2] {
        [self.width, self.height]
    }

    pub fn hotspot(&self) -> [u16; 2] {
        self.hotspot
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn pixels(&self) -> &[RgbaPixel] {
        &self.pixels
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct X11CursorAnimationFrame {
    pub image: X11CursorImage,
    pub delay_ms: u32,
}

/// A connection-qualified server cursor; copying the token transfers no lifetime.
/// The worker's owner retires it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11CursorLease {
    owner: crate::identity::OwnerId,
    id: u32,
}

impl X11CursorLease {
    #[cfg(target_os = "linux")]
    pub(crate) const fn from_parts(owner: crate::identity::OwnerId, id: u32) -> Self {
        Self { owner, id }
    }

    pub fn id(self) -> u32 {
        self.id
    }
}

#[derive(Clone, Copy)]
struct CursorResource {
    opcode: u8,
    minor: u8,
    id: u32,
}

impl X11Connection {
    pub fn cursor_policy(&self) -> X11CursorPolicy {
        self.cursor_policy
    }

    pub fn set_cursor_policy(&mut self, policy: X11CursorPolicy) -> X11CursorPolicy {
        std::mem::replace(&mut self.cursor_policy, policy)
    }

    pub fn create_native_cursor(
        &mut self,
        image: X11CursorImage,
    ) -> Result<X11CursorLease, X11Error> {
        let support = self.cursor_raster_support()?;
        let mut resources = [None; CURSOR_CLEANUP_RESOURCES];
        let mut writes = Vec::new();
        let created = self.create_raster_cursor(image, support, &mut resources, &mut writes);
        self.finish_owned_cursor(resources, writes, created)
    }

    pub fn create_native_glyph_cursor(&mut self, glyph: u16) -> Result<X11CursorLease, X11Error> {
        if glyph > MAX_X11_CURSOR_GLYPH || glyph % 2 != 0 {
            return Err(X11Error::Invalid("cursor font source glyph"));
        }
        let mut resources = [None; CURSOR_CLEANUP_RESOURCES];
        let mut writes = Vec::new();
        let created = (|| {
            let font = self.allocate_resource()?;
            let cursor = self.allocate_resource()?;
            let padded_name = CURSOR_FONT_NAME.len().div_ceil(WORD_BYTES) * WORD_BYTES;
            let mut bytes = request(
                CURSOR_OPEN_FONT_OPCODE,
                0,
                CURSOR_FONT_HEADER_BYTES + padded_name,
            );
            put_u32(&mut bytes, font);
            put_u16(&mut bytes, CURSOR_FONT_NAME.len() as u16);
            put_u16(&mut bytes, 0);
            bytes.extend_from_slice(CURSOR_FONT_NAME);
            bytes.resize(CURSOR_FONT_HEADER_BYTES + padded_name, 0);
            writes.push(self.send(&bytes)?);
            resources[0] = Some(CursorResource {
                opcode: CURSOR_CLOSE_FONT_OPCODE,
                minor: 0,
                id: font,
            });
            let mut bytes = request(CURSOR_GLYPH_CREATE_OPCODE, 0, CURSOR_GLYPH_CREATE_BYTES);
            put_u32(&mut bytes, cursor);
            put_u32(&mut bytes, font);
            put_u32(&mut bytes, font);
            put_u16(&mut bytes, glyph);
            put_u16(&mut bytes, glyph + 1);
            for channel in [0; 3].into_iter().chain([u16::MAX; 3]) {
                put_u16(&mut bytes, channel);
            }
            writes.push(self.send(&bytes)?);
            resources[CURSOR_CLEANUP_RESOURCES - 1] = Some(CursorResource {
                opcode: CURSOR_FREE_OPCODE,
                minor: 0,
                id: cursor,
            });
            Ok(cursor)
        })();
        self.finish_owned_cursor(resources, writes, created)
    }

    // Free the temporary upload resources, keep a created cursor and admit it only when the
    // server processed every write without an error.
    fn finish_owned_cursor(
        &mut self,
        mut resources: CursorResources,
        mut writes: Vec<X11Request>,
        created: Result<u32, X11Error>,
    ) -> Result<X11CursorLease, X11Error> {
        if created.is_ok() {
            resources[CURSOR_CLEANUP_RESOURCES - 1] = None;
        }
        self.release_cursor_resources(resources, &mut writes);
        let confirmed = self.confirm(&writes);
        let id = created?;
        if let Err(error) = confirmed {
            let _ = self.free_cursor(id);
            return Err(error);
        }
        let lease = X11CursorLease {
            owner: self.owner,
            id,
        };
        self.cursors.push(lease);
        Ok(lease)
    }

    /// Without XRender animation support or with animation disabled by policy, the first frame
    /// becomes a static cursor.
    pub fn create_native_cursor_animation(
        &mut self,
        frames: Vec<X11CursorAnimationFrame>,
    ) -> Result<X11CursorLease, X11Error> {
        let version = self
            .native_extension_version(X11NativeExtension::Render)?
            .filter(|version| (version.major, version.minor) >= RENDER_ANIM_CURSOR_VERSION)
            .filter(|_| self.cursor_policy.prefer_argb && self.cursor_policy.animate);
        let Some(version) = version.filter(|_| frames.len() > 1) else {
            let first = frames
                .into_iter()
                .next()
                .ok_or(X11Error::Invalid("empty cursor animation"))?;
            return self.create_native_cursor(first.image);
        };
        let mut bytes = request(
            version.opcode,
            RENDER_ANIM_CURSOR_CREATE_OPCODE,
            RENDER_ANIM_CURSOR_HEADER_BYTES + frames.len() * RENDER_ANIM_CURSOR_ELEMENT_BYTES,
        );
        let id = self.allocate_resource()?;
        put_u32(&mut bytes, id);
        let mut admitted = Vec::with_capacity(frames.len());
        let mut created = Ok(());
        for frame in frames {
            match self.create_native_cursor(frame.image) {
                Ok(cursor) => {
                    admitted.push(cursor);
                    put_u32(&mut bytes, cursor.id);
                    put_u32(&mut bytes, frame.delay_ms);
                }
                Err(error) => {
                    created = Err(error);
                    break;
                }
            }
        }
        let created = created.and_then(|()| {
            let request = self.send(&bytes)?;
            self.confirm(&[request])
        });
        // The animation holds server references to its frames; their client IDs retire
        // after its creation was processed.
        for cursor in admitted {
            if let Err(error) = self.retire_native_cursor(cursor) {
                return self.close_with(error);
            }
        }
        created?;
        let lease = X11CursorLease {
            owner: self.owner,
            id,
        };
        self.cursors.push(lease);
        Ok(lease)
    }

    fn check_cursor(&self, cursor: X11CursorLease) -> Result<(), X11Error> {
        if cursor.owner != self.owner || !self.cursors.contains(&cursor) {
            return Err(X11Error::Invalid("foreign or retired cursor"));
        }
        Ok(())
    }

    pub fn retire_native_cursor(&mut self, cursor: X11CursorLease) -> Result<(), X11Error> {
        self.check_cursor(cursor)?;
        self.cursors.retain(|current| *current != cursor);
        self.free_cursor(cursor.id)
    }

    // A cursor whose release cannot be issued has no owner left to retry it, so the
    // connection closes and the server frees it.
    fn free_cursor(&mut self, id: u32) -> Result<(), X11Error> {
        let mut bytes = request(CURSOR_FREE_OPCODE, 0, CURSOR_RESOURCE_REQUEST_BYTES);
        put_u32(&mut bytes, id);
        match self.send(&bytes) {
            Ok(request) => self.confirm(&[request]),
            Err(error) => self.close_with(error),
        }
    }

    /// XFixes 2 ChangeCursor: every reference to destination now shows source. Returns
    /// false when XFixes 2 is unavailable and nothing was sent.
    pub fn replace_native_cursor(
        &mut self,
        source: X11CursorLease,
        destination: X11CursorLease,
    ) -> Result<bool, X11Error> {
        self.check_cursor(source)?;
        self.check_cursor(destination)?;
        let Some(version) = self
            .native_extension_version(X11NativeExtension::XFixes)?
            .filter(|version| (version.major, version.minor) >= X11_CURSOR_REPLACEMENT_VERSION)
        else {
            return Ok(false);
        };
        let mut bytes = request(
            version.opcode,
            XFIXES_CURSOR_REPLACE_OPCODE,
            XFIXES_CURSOR_REPLACE_BYTES,
        );
        put_u32(&mut bytes, source.id);
        put_u32(&mut bytes, destination.id);
        let request = self.send(&bytes)?;
        self.confirm(&[request])?;
        Ok(true)
    }

    pub fn install_owned_window_cursor(
        &mut self,
        window: X11Window,
        cursor: Option<X11CursorLease>,
    ) -> Result<(), X11Error> {
        if let Some(cursor) = cursor {
            self.check_cursor(cursor)?;
        }
        let request = self.send_window_cursor(window, cursor.map_or(0, |cursor| cursor.id))?;
        self.confirm(&[request])
    }

    fn send_window_cursor(
        &mut self,
        window: X11Window,
        cursor: u32,
    ) -> Result<X11Request, X11Error> {
        self.check_window(window)?;
        let mut bytes = request(
            OPCODE_CHANGE_WINDOW_ATTRIBUTES,
            0,
            CURSOR_FIXED_REQUEST_BYTES,
        );
        put_u32(&mut bytes, window.id);
        put_u32(&mut bytes, CURSOR_WINDOW_ATTRIBUTE);
        put_u32(&mut bytes, cursor);
        self.send(&bytes)
    }

    /// Upload a temporary cursor (None means the parent's) and set it on the window.
    pub(super) fn install_window_cursor(
        &mut self,
        window: X11Window,
        image: Option<X11CursorImage>,
    ) -> Result<(), X11Error> {
        self.check_window(window)?;
        self.upload_cursor(image, true, |this, cursor, writes| {
            writes.push(this.send_window_cursor(window, cursor)?);
            Ok(())
        })
    }

    /// Change the cursor of the lease's active pointer grab. Returns false when the lease
    /// no longer owns the pointer channel.
    pub fn change_drag_cursor(
        &mut self,
        lease: super::drag_grab::X11DragGrabLease,
        image: X11CursorImage,
    ) -> Result<bool, X11Error> {
        if self.drag_pointer_window(lease).is_none() {
            return Ok(false);
        }
        // An XI2 drag grab changes its cursor by grabbing the master again (GDK's re-grab).
        if let Some(context) = self.drag_pointer_input(lease) {
            let observed = self.upload_cursor(Some(image), true, |this, cursor, _| {
                this.native_input_grab(&context, cursor)
            })?;
            let granted = observed.status == super::X11CoreGrabStatus::Success;
            if granted {
                self.restore_drag_pointer(lease);
            }
            return Ok(granted);
        }
        self.upload_cursor(Some(image), true, |this, cursor, writes| {
            let mut bytes = request(CURSOR_ACTIVE_GRAB_OPCODE, 0, CURSOR_FIXED_REQUEST_BYTES);
            put_u32(&mut bytes, cursor);
            put_u32(&mut bytes, CURSOR_CURRENT_TIME);
            put_u16(&mut bytes, super::drag_grab::CORE_DRAG_POINTER_EVENTS);
            put_u16(&mut bytes, 0);
            writes.push(this.send(&bytes)?);
            Ok(true)
        })
    }

    pub fn grab_pointer_with_cursor(
        &mut self,
        window: X11Window,
        owner_events: bool,
        events: u16,
        time: X11FocusTime,
        image: X11CursorImage,
    ) -> Result<X11CoreGrabObservation, X11Error> {
        self.grab_pointer_with_cursor_confined(window, owner_events, events, None, time, image)
    }

    /// Only the decoded reply establishes the grab; a failed cursor cleanup after a
    /// granted grab does not turn it into an error.
    pub fn grab_pointer_with_cursor_confined(
        &mut self,
        window: X11Window,
        owner_events: bool,
        events: u16,
        confine_to: Option<X11Window>,
        time: X11FocusTime,
        image: X11CursorImage,
    ) -> Result<X11CoreGrabObservation, X11Error> {
        self.check_window(window)?;
        self.upload_cursor(Some(image), false, |this, cursor, _| {
            let pointer = Some((events, confine_to));
            this.native_core_grab_with_cursor(window, owner_events, pointer, time, cursor)
        })
    }

    pub(super) fn install_input_grab_cursor(
        &mut self,
        context: super::input::InputGrabContext,
        image: Option<X11CursorImage>,
    ) -> Result<super::input::X11InputGrabObservation, X11Error> {
        self.upload_cursor(image, false, |this, cursor, _| {
            this.native_input_grab(&context, cursor)
        })
    }

    // Upload an optional cursor, run the target request with its ID (0 for none), free the
    // temporary resources and confirm the writes. A lax target ignores confirmation errors.
    fn upload_cursor<R>(
        &mut self,
        image: Option<X11CursorImage>,
        strict: bool,
        target: impl FnOnce(&mut Self, u32, &mut Vec<X11Request>) -> Result<R, X11Error>,
    ) -> Result<R, X11Error> {
        // A partial upload must not exhaust an active error trap's serial budget.
        self.trap_request_budget(self.sequence + CURSOR_UPLOAD_REQUESTS)?;
        let mut resources = [None; CURSOR_CLEANUP_RESOURCES];
        let mut writes = Vec::new();
        let result = (|| {
            let cursor = match image {
                Some(image) => {
                    let support = self.cursor_raster_support()?;
                    self.create_raster_cursor(image, support, &mut resources, &mut writes)?
                }
                None => 0,
            };
            target(self, cursor, &mut writes)
        })();
        self.release_cursor_resources(resources, &mut writes);
        let confirmed = self.confirm(&writes);
        let value = result?;
        if strict {
            confirmed?;
        }
        Ok(value)
    }

    // Temporary upload IDs have no surviving owner; an unissued release closes the connection.
    fn release_cursor_resources(
        &mut self,
        resources: CursorResources,
        writes: &mut Vec<X11Request>,
    ) {
        for resource in resources.into_iter().rev().flatten() {
            let mut bytes = request(
                resource.opcode,
                resource.minor,
                CURSOR_RESOURCE_REQUEST_BYTES,
            );
            put_u32(&mut bytes, resource.id);
            match self.send(&bytes) {
                Ok(request) => writes.push(request),
                Err(_) => self.stream = None,
            }
        }
    }

    pub fn cursor_capabilities(&mut self) -> Result<X11CursorCapabilities, X11Error> {
        let support = self.cursor_raster_support()?;
        Ok(X11CursorCapabilities {
            policy: self.cursor_policy,
            argb: matches!(support, CursorRasterSupport::Argb { .. }),
            animation: self.cursor_policy.animate
                && matches!(support,
                CursorRasterSupport::Argb { version, .. }
                    if (version.major, version.minor) >= RENDER_ANIM_CURSOR_VERSION),
        })
    }

    fn cursor_raster_support(&mut self) -> Result<CursorRasterSupport, X11Error> {
        if self.cursor_policy.prefer_argb {
            match self.cursor_argb_format() {
                Ok((version, format)) => return Ok(CursorRasterSupport::Argb { version, format }),
                Err(X11Error::Unsupported(_)) => (),
                Err(error) => return Err(error),
            }
        }
        Ok(CursorRasterSupport::Core(self.cursor_policy.dither))
    }

    fn create_raster_cursor(
        &mut self,
        image: X11CursorImage,
        support: CursorRasterSupport,
        resources: &mut CursorResources,
        writes: &mut Vec<X11Request>,
    ) -> Result<u32, X11Error> {
        match support {
            CursorRasterSupport::Argb { version, format } => {
                self.create_argb_cursor(image, version, format, resources, writes)
            }
            CursorRasterSupport::Core(dither) => {
                self.create_core_cursor(image, dither, resources, writes)
            }
        }
    }

    fn create_core_cursor(
        &mut self,
        image: X11CursorImage,
        dither: X11CursorDither,
        resources: &mut CursorResources,
        writes: &mut Vec<X11Request>,
    ) -> Result<u32, X11Error> {
        let raster = CoreCursorRaster::new(&image, dither);
        let pad = usize::from(self.setup.bitmap_scanline_pad);
        let unit = usize::from(self.setup.bitmap_scanline_unit);
        let unit_bytes = unit / u8::BITS as usize;
        let row_bytes = usize::from(image.width).div_ceil(pad) * pad / u8::BITS as usize;
        let request_limit = (usize::from(self.setup.maximum_request_words) * WORD_BYTES)
            .min(MAX_X11_IMAGE_REQUEST_BYTES);
        let rows = request_limit
            .checked_sub(CURSOR_IMAGE_REQUEST_BYTES)
            .map(|bytes| bytes / row_bytes)
            .filter(|rows| *rows != 0)
            .ok_or(X11Error::Limit("core cursor bitmap request"))?;
        let source = self.allocate_resource()?;
        let mask = self.allocate_resource()?;
        let graphics = self.allocate_resource()?;
        let cursor = self.allocate_resource()?;
        for (index, pixmap) in [source, mask].into_iter().enumerate() {
            let mut bytes = request(
                CURSOR_PIXMAP_OPCODE,
                CURSOR_BITMAP_DEPTH,
                CURSOR_FIXED_REQUEST_BYTES,
            );
            put_u32(&mut bytes, pixmap);
            put_u32(&mut bytes, self.screen().root);
            put_u16(&mut bytes, image.width);
            put_u16(&mut bytes, image.height);
            writes.push(self.send(&bytes)?);
            resources[index] = Some(CursorResource {
                opcode: OPCODE_FREE_PIXMAP,
                minor: 0,
                id: pixmap,
            });
        }
        let mut bytes = request(OPCODE_CREATE_GC, 0, CURSOR_BITMAP_GC_BYTES);
        put_u32(&mut bytes, graphics);
        put_u32(&mut bytes, source);
        put_u32(&mut bytes, CURSOR_GC_FOREGROUND_BACKGROUND);
        put_u32(&mut bytes, 1);
        put_u32(&mut bytes, 0);
        writes.push(self.send(&bytes)?);
        resources[2] = Some(CursorResource {
            opcode: OPCODE_FREE_GC,
            minor: 0,
            id: graphics,
        });
        for (pixmap, pixels) in [(source, &raster.source), (mask, &raster.mask)] {
            for top in (0..usize::from(image.height)).step_by(rows) {
                let height = rows.min(usize::from(image.height) - top);
                let count = height * row_bytes;
                let padded = count.div_ceil(WORD_BYTES) * WORD_BYTES;
                let mut bytes = request(
                    CURSOR_PUT_IMAGE_OPCODE,
                    CURSOR_XY_BITMAP,
                    CURSOR_IMAGE_REQUEST_BYTES + padded,
                );
                put_u32(&mut bytes, pixmap);
                put_u32(&mut bytes, graphics);
                put_u16(&mut bytes, image.width);
                put_u16(&mut bytes, height as u16);
                put_u16(&mut bytes, 0);
                put_u16(&mut bytes, top as u16);
                bytes.extend([0, CURSOR_BITMAP_DEPTH, 0, 0]);
                bytes.resize(CURSOR_IMAGE_REQUEST_BYTES + padded, 0);
                for y in 0..height {
                    for x in 0..usize::from(image.width) {
                        if pixels[(top + y) * usize::from(image.width) + x] == 0 {
                            continue;
                        }
                        let bit = if self.setup.bitmap_least_significant_first {
                            x % unit
                        } else {
                            unit - 1 - x % unit
                        };
                        let byte = if self.setup.image_little_endian {
                            bit / u8::BITS as usize
                        } else {
                            unit_bytes - 1 - bit / u8::BITS as usize
                        };
                        let offset = CURSOR_IMAGE_REQUEST_BYTES
                            + y * row_bytes
                            + x / unit * unit_bytes
                            + byte;
                        bytes[offset] |= 1 << (bit % u8::BITS as usize);
                    }
                }
                writes.push(self.send(&bytes)?);
            }
        }
        let mut bytes = request(CURSOR_CORE_CREATE_OPCODE, 0, CURSOR_CORE_CREATE_BYTES);
        put_u32(&mut bytes, cursor);
        put_u32(&mut bytes, source);
        put_u32(&mut bytes, mask);
        for channel in raster.foreground.into_iter().chain(raster.background) {
            put_u16(&mut bytes, channel);
        }
        put_u16(&mut bytes, image.hotspot[0]);
        put_u16(&mut bytes, image.hotspot[1]);
        writes.push(self.send(&bytes)?);
        resources[3] = Some(CursorResource {
            opcode: CURSOR_FREE_OPCODE,
            minor: 0,
            id: cursor,
        });
        Ok(cursor)
    }

    fn cursor_argb_format(&mut self) -> Result<(X11NativeVersion, u32), X11Error> {
        if !self.setup.formats.iter().any(|format| {
            format.depth == CURSOR_DEPTH
                && format.bits_per_pixel == CURSOR_DEPTH
                && format.scanline_pad == CURSOR_DEPTH
        }) {
            return Err(X11Error::Unsupported("32-bit ARGB cursor pixmap"));
        }
        let version = self
            .native_extension_version(X11NativeExtension::Render)?
            .filter(|version| (version.major, version.minor) >= RENDER_CURSOR_VERSION)
            .ok_or(X11Error::Unsupported("XRender cursor version"))?;
        let bytes = request(version.opcode, RENDER_FORMAT_QUERY_OPCODE, WORD_BYTES);
        let request = self.send(&bytes)?;
        let reply = self.await_core_reply(request)?;
        let format = cursor_picture_format(&reply.header, &reply.additional, version)?;
        Ok((version, format))
    }

    fn create_argb_cursor(
        &mut self,
        image: X11CursorImage,
        version: X11NativeVersion,
        format: u32,
        resources: &mut CursorResources,
        writes: &mut Vec<X11Request>,
    ) -> Result<u32, X11Error> {
        let row_bytes = usize::from(image.width) * CURSOR_PIXEL_BYTES;
        let request_limit = (usize::from(self.setup.maximum_request_words) * WORD_BYTES)
            .min(MAX_X11_IMAGE_REQUEST_BYTES);
        let rows = request_limit
            .checked_sub(CURSOR_IMAGE_REQUEST_BYTES)
            .map(|bytes| bytes / row_bytes)
            .filter(|rows| *rows != 0)
            .ok_or(X11Error::Limit("cursor image request"))?;
        let pixmap = self.allocate_resource()?;
        let graphics = self.allocate_resource()?;
        let picture = self.allocate_resource()?;
        let cursor = self.allocate_resource()?;

        let mut bytes = request(
            CURSOR_PIXMAP_OPCODE,
            CURSOR_DEPTH,
            CURSOR_FIXED_REQUEST_BYTES,
        );
        put_u32(&mut bytes, pixmap);
        put_u32(&mut bytes, self.screen().root);
        put_u16(&mut bytes, image.width);
        put_u16(&mut bytes, image.height);
        writes.push(self.send(&bytes)?);
        resources[0] = Some(CursorResource {
            opcode: OPCODE_FREE_PIXMAP,
            minor: 0,
            id: pixmap,
        });

        let mut bytes = request(OPCODE_CREATE_GC, 0, CURSOR_FIXED_REQUEST_BYTES);
        put_u32(&mut bytes, graphics);
        put_u32(&mut bytes, pixmap);
        put_u32(&mut bytes, 0);
        writes.push(self.send(&bytes)?);
        resources[1] = Some(CursorResource {
            opcode: OPCODE_FREE_GC,
            minor: 0,
            id: graphics,
        });

        for top in (0..usize::from(image.height)).step_by(rows) {
            let height = rows.min(usize::from(image.height) - top);
            let count = height * usize::from(image.width);
            let first = top * usize::from(image.width);
            let mut bytes = request(
                CURSOR_PUT_IMAGE_OPCODE,
                CURSOR_Z_PIXMAP,
                CURSOR_IMAGE_REQUEST_BYTES + height * row_bytes,
            );
            put_u32(&mut bytes, pixmap);
            put_u32(&mut bytes, graphics);
            put_u16(&mut bytes, image.width);
            put_u16(&mut bytes, height as u16);
            put_u16(&mut bytes, 0);
            put_u16(&mut bytes, top as u16);
            bytes.extend([0, CURSOR_DEPTH, 0, 0]);
            for pixel in &image.pixels[first..first + count] {
                let alpha = u32::from(pixel.alpha);
                let [red, green, blue] = cursor_premultiplied_channels(*pixel);
                let packed = (alpha << (CURSOR_CHANNEL_BITS * 3))
                    | (red << (CURSOR_CHANNEL_BITS * 2))
                    | (green << CURSOR_CHANNEL_BITS)
                    | blue;
                bytes.extend(if self.setup.image_little_endian {
                    packed.to_le_bytes()
                } else {
                    packed.to_be_bytes()
                });
            }
            writes.push(self.send(&bytes)?);
        }

        let mut bytes = request(
            version.opcode,
            RENDER_PICTURE_CREATE_OPCODE,
            RENDER_PICTURE_CREATE_BYTES,
        );
        put_u32(&mut bytes, picture);
        put_u32(&mut bytes, pixmap);
        put_u32(&mut bytes, format);
        put_u32(&mut bytes, 0);
        writes.push(self.send(&bytes)?);
        resources[2] = Some(CursorResource {
            opcode: version.opcode,
            minor: RENDER_PICTURE_FREE_OPCODE,
            id: picture,
        });

        let mut bytes = request(
            version.opcode,
            RENDER_CURSOR_CREATE_OPCODE,
            CURSOR_FIXED_REQUEST_BYTES,
        );
        put_u32(&mut bytes, cursor);
        put_u32(&mut bytes, picture);
        put_u16(&mut bytes, image.hotspot[0]);
        put_u16(&mut bytes, image.hotspot[1]);
        writes.push(self.send(&bytes)?);
        resources[3] = Some(CursorResource {
            opcode: CURSOR_FREE_OPCODE,
            minor: 0,
            id: cursor,
        });
        Ok(cursor)
    }
}

// Rust adaptation of libXcursor1.2.3 cursor.c color reduction (Keith Packard, permissive X11
// license in reference/Xcursor-License.txt); the all-transparent case yields an empty mask.
struct CoreCursorRaster {
    source: Vec<u8>,
    mask: Vec<u8>,
    foreground: [u16; 3],
    background: [u16; 3],
}

fn cursor_premultiplied_channels(pixel: RgbaPixel) -> [u32; 3] {
    [pixel.red, pixel.green, pixel.blue].map(|channel| {
        (u32::from(channel) * u32::from(pixel.alpha) + CURSOR_CHANNEL_ROUNDING) / CURSOR_CHANNEL_MAX
    })
}

fn cursor_pixel_brightness(pixel: RgbaPixel) -> u32 {
    if pixel.alpha == 0 {
        return 0;
    }
    let channels = cursor_premultiplied_channels(pixel).map(|channel| {
        (channel * CURSOR_UNPREMULTIPLY_SCALE / u32::from(pixel.alpha)).min(CURSOR_CHANNEL_MAX)
    });
    channels
        .into_iter()
        .zip(CURSOR_BRIGHTNESS_WEIGHTS)
        .map(|(channel, weight)| channel * weight)
        .sum::<u32>()
        >> CURSOR_BRIGHTNESS_SHIFT
}

impl CoreCursorRaster {
    fn new(image: &X11CursorImage, dither: X11CursorDither) -> Self {
        let mut raster = Self {
            source: vec![0; image.pixels.len()],
            mask: vec![0; image.pixels.len()],
            foreground: [0; 3],
            background: [u16::MAX; 3],
        };
        match dither {
            X11CursorDither::Threshold | X11CursorDither::Ordered => {
                for (index, pixel) in image.pixels.iter().copied().enumerate() {
                    let alpha = u32::from(pixel.alpha);
                    let brightness = cursor_pixel_brightness(pixel);
                    let (opaque, dark) = if dither == X11CursorDither::Threshold {
                        (
                            alpha >= CURSOR_ALPHA_THRESHOLD,
                            brightness <= CURSOR_ALPHA_THRESHOLD,
                        )
                    } else {
                        let x = index % usize::from(image.width);
                        let y = index / usize::from(image.width);
                        let threshold = CURSOR_ORDERED_DITHER[y % CURSOR_ORDERED_DITHER.len()]
                            [x % CURSOR_ORDERED_DITHER[0].len()];
                        let quantize = |value| {
                            (value * CURSOR_DITHER_LEVELS + CURSOR_DITHER_ROUNDING)
                                / CURSOR_CHANNEL_MAX
                        };
                        (
                            quantize(alpha) > threshold,
                            quantize(brightness) <= threshold,
                        )
                    };
                    raster.mask[index] = u8::from(opaque);
                    raster.source[index] = u8::from(opaque && dark);
                }
            }
            X11CursorDither::Median => raster.median(image),
            X11CursorDither::Diffuse => raster.diffuse(image),
        }
        raster
    }

    fn median(&mut self, image: &X11CursorImage) {
        let mut colors = Vec::with_capacity(image.pixels.len());
        let color = |pixel: RgbaPixel| {
            cursor_premultiplied_channels(pixel).map(|channel| {
                if pixel.alpha == 0 {
                    0
                } else {
                    channel * CURSOR_CHANNEL_MAX / u32::from(pixel.alpha)
                }
            })
        };
        let mut minimum = [CURSOR_CHANNEL_MAX; 3];
        let mut maximum = [0; 3];
        for pixel in image
            .pixels
            .iter()
            .copied()
            .filter(|pixel| u32::from(pixel.alpha) >= CURSOR_ALPHA_THRESHOLD)
        {
            let channels = color(pixel);
            for axis in 0..channels.len() {
                minimum[axis] = minimum[axis].min(channels[axis]);
                maximum[axis] = maximum[axis].max(channels[axis]);
            }
            colors.push(channels);
        }
        if colors.is_empty() {
            return;
        }
        let range = |axis: usize| maximum[axis] - minimum[axis];
        let axis = if range(1) >= range(0) && range(1) >= range(2) {
            1
        } else if range(0) >= range(2) {
            0
        } else {
            2
        };
        colors.sort_unstable_by_key(|color| color[axis]);
        let split = colors.len() / 2;
        let median = colors[split][axis];
        let average = |colors: &[[u32; 3]]| -> [u16; 3] {
            if colors.is_empty() {
                return [0; 3];
            }
            let mut total = [0u64; 3];
            for color in colors {
                for axis in 0..total.len() {
                    total[axis] += u64::from(color[axis]);
                }
            }
            total.map(|sum| {
                let channel = (sum / colors.len() as u64) as u16;
                channel | (channel << CURSOR_CHANNEL_BITS)
            })
        };
        self.foreground = average(&colors[..split]);
        self.background = average(&colors[split..]);
        for (index, pixel) in image.pixels.iter().copied().enumerate() {
            let opaque = u32::from(pixel.alpha) >= CURSOR_ALPHA_THRESHOLD;
            self.mask[index] = u8::from(opaque);
            self.source[index] = u8::from(opaque && color(pixel)[axis] < median);
        }
    }

    fn diffuse(&mut self, image: &X11CursorImage) {
        let mut intensities = vec![0i64; image.pixels.len()];
        let mut alphas = vec![0i64; image.pixels.len()];
        let mut minimum = i64::from(CURSOR_CHANNEL_MAX);
        let mut maximum = 0;
        for (index, pixel) in image.pixels.iter().copied().enumerate() {
            let intensity = i64::from(cursor_pixel_brightness(pixel));
            intensities[index] = intensity;
            alphas[index] = i64::from(pixel.alpha);
            minimum = minimum.min(intensity);
            maximum = maximum.max(intensity);
        }
        let middle = (maximum + minimum + 1) / 2;
        let width = usize::from(image.width);
        let height = usize::from(image.height);
        for y in 0..height {
            for x in 0..width {
                let index = y * width + x;
                let opaque = alphas[index] >= i64::from(CURSOR_ALPHA_THRESHOLD);
                let light = intensities[index] >= middle;
                self.mask[index] = u8::from(opaque);
                self.source[index] = u8::from(!light);
                let alpha_error = alphas[index]
                    - if opaque {
                        i64::from(CURSOR_CHANNEL_MAX)
                    } else {
                        0
                    };
                let intensity_error = intensities[index] - if light { maximum } else { minimum };
                let diffuse = |values: &mut [i64], error: i64| {
                    let parts = CURSOR_DIFFUSION_WEIGHTS
                        .map(|weight| (error * weight) >> CURSOR_DIFFUSION_SHIFT);
                    let remaining = error - parts.iter().sum::<i64>();
                    if x + 1 < width {
                        values[index + 1] += parts[0];
                    }
                    if y + 1 < height {
                        if x != 0 {
                            values[index + width - 1] += parts[1];
                        }
                        values[index + width] += parts[2];
                        if x + 1 < width {
                            values[index + width + 1] += remaining;
                        }
                    }
                };
                diffuse(&mut alphas, alpha_error);
                diffuse(&mut intensities, intensity_error);
            }
        }
        let gray = |value: i64| {
            let value = value as u16;
            [value | (value << CURSOR_CHANNEL_BITS); 3]
        };
        self.foreground = gray(minimum);
        self.background = gray(maximum);
    }
}

fn cursor_picture_format(
    header: &[u8],
    additional: &[u8],
    version: X11NativeVersion,
) -> Result<u32, X11Error> {
    let mut fields = Cursor::new(header);
    fields.skip(CORE_REPLY_DATA_OFFSET)?;
    let formats = fields.u32()? as usize;
    let screens = fields.u32()? as usize;
    let depths = fields.u32()? as usize;
    let visuals = fields.u32()? as usize;
    let subpixels = if (version.major, version.minor) >= RENDER_SUBPIXEL_VERSION {
        fields.u32()? as usize
    } else {
        fields.skip(WORD_BYTES)?;
        0
    };
    if subpixels > screens {
        return Err(X11Error::Invalid("XRender cursor subpixel count"));
    }
    let mut body = Cursor::new(additional);
    let mut selected = None;
    for _ in 0..formats {
        let mut format = Cursor::new(body.take(RENDER_FORMAT_BYTES)?);
        let id = format.u32()?;
        let direct = format.u8()? == RENDER_DIRECT_FORMAT;
        let depth = format.u8()?;
        format.skip(2)?;
        let mut channels = [0u16; 8];
        for channel in &mut channels {
            *channel = format.u16()?;
        }
        let channel = u16::from(u8::MAX);
        let shift = u16::from(CURSOR_CHANNEL_BITS);
        if id != 0
            && direct
            && depth == CURSOR_DEPTH
            && channels
                == [
                    shift * 2,
                    channel,
                    shift,
                    channel,
                    0,
                    channel,
                    shift * 3,
                    channel,
                ]
        {
            selected.get_or_insert(id);
        }
    }
    let mut actual_depths = 0usize;
    let mut actual_visuals = 0usize;
    for _ in 0..screens {
        let count = body.u32()? as usize;
        body.skip(WORD_BYTES)?;
        actual_depths += count;
        for _ in 0..count {
            body.skip(2)?;
            let count = usize::from(body.u16()?);
            body.skip(WORD_BYTES)?;
            actual_visuals += count;
            body.skip(count * RENDER_VISUAL_BYTES)?;
        }
    }
    body.skip(subpixels * WORD_BYTES)?;
    if actual_depths != depths || actual_visuals != visuals || body.remaining() != 0 {
        return Err(X11Error::Invalid("XRender cursor format extent"));
    }
    selected.ok_or(X11Error::Unsupported("XRender ARGB32 cursor format"))
}
