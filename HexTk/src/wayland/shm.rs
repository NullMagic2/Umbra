//! Double-buffered `wl_shm` surface and cursor buffer allocator for smooth Wayland CPU fallback.

#![allow(unsafe_code)]

use super::ffi::{
    MAP_FAILED, MAP_SHARED, MFD_CLOEXEC, PROT_READ, PROT_WRITE, WL_SHM_FORMAT_ARGB8888,
    WL_SHM_FORMAT_XRGB8888, WaylandClientLib, WlArgument, WlMessage, WlProxy, close, ftruncate,
    memfd_create, mmap, munmap,
};
use crate::surface::RgbaPixel;
use std::ffi::{c_int, c_void};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub(super) struct ShmSlot {
    pub buffer: *mut WlProxy,
    pool: *mut WlProxy,
    data: *mut u8,
    size: usize,
    pub width: u32,
    pub height: u32,
    busy: Arc<AtomicBool>,
    // Raw clone of `busy` handed to wl_buffer.release dispatcher; freed on destroy.
    busy_raw: *const AtomicBool,
}

unsafe impl Send for ShmSlot {}

unsafe extern "C" fn shm_buffer_release_dispatcher(
    _impl: *const c_void,
    _target: *mut c_void,
    opcode: u32,
    _msg: *const WlMessage,
    _args: *mut WlArgument,
) -> c_int {
    if opcode == 0 && !_impl.is_null() {
        let busy = unsafe { &*(_impl.cast::<AtomicBool>()) };
        busy.store(false, Ordering::Release);
    }
    0
}

impl ShmSlot {
    pub fn create(
        wl: &WaylandClientLib,
        shm: *mut WlProxy,
        width: u32,
        height: u32,
        alpha: bool,
    ) -> Result<Self, String> {
        let w = width.max(1);
        let h = height.max(1);
        let stride = w
            .checked_mul(4)
            .ok_or_else(|| "shm stride overflow".to_owned())?;
        let size = (stride as usize)
            .checked_mul(h as usize)
            .ok_or_else(|| "shm size overflow".to_owned())?;

        let fd = unsafe { memfd_create(c"hextk-wl-shm".as_ptr(), MFD_CLOEXEC) };
        if fd < 0 {
            return Err("memfd_create failed for Wayland wl_shm buffer".into());
        }
        if unsafe { ftruncate(fd, size as i64) } < 0 {
            unsafe { close(fd) };
            return Err("ftruncate failed for Wayland wl_shm buffer".into());
        }
        let mapped = unsafe {
            mmap(
                ptr::null_mut(),
                size,
                PROT_READ | PROT_WRITE,
                MAP_SHARED,
                fd,
                0,
            )
        };
        if mapped.is_null() || mapped == MAP_FAILED {
            unsafe { close(fd) };
            return Err("mmap failed for Wayland wl_shm buffer".into());
        }

        let mut pool_args = [
            WlArgument::new_id(),
            WlArgument::fd(fd),
            WlArgument::int(size as i32),
        ];
        let pool = unsafe { wl.create(shm, 0, wl.wl_shm_pool_interface, &mut pool_args) };
        unsafe { close(fd) };
        if pool.is_null() {
            unsafe { munmap(mapped, size) };
            return Err("wl_shm.create_pool failed".into());
        }

        let format = if alpha {
            WL_SHM_FORMAT_ARGB8888
        } else {
            WL_SHM_FORMAT_XRGB8888
        };
        let mut buf_args = [
            WlArgument::new_id(),
            WlArgument::int(0),
            WlArgument::int(w as i32),
            WlArgument::int(h as i32),
            WlArgument::int(stride as i32),
            WlArgument::uint(format),
        ];
        let buffer = unsafe { wl.create(pool, 0, wl.wl_buffer_interface, &mut buf_args) };
        if buffer.is_null() {
            unsafe {
                wl.call_destroy(pool, 1);
                munmap(mapped, size);
            }
            return Err("wl_shm_pool.create_buffer failed".into());
        }

        let busy = Arc::new(AtomicBool::new(false));
        let busy_raw = Arc::into_raw(Arc::clone(&busy));
        unsafe {
            (wl.proxy_add_dispatcher)(
                buffer,
                shm_buffer_release_dispatcher,
                busy_raw.cast(),
                ptr::null_mut(),
            );
        }

        Ok(Self {
            buffer,
            pool,
            data: mapped.cast(),
            size,
            width: w,
            height: h,
            busy,
            busy_raw,
        })
    }

    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::Acquire)
    }

    pub fn mark_busy(&self) {
        self.busy.store(true, Ordering::Release);
    }

    pub fn write_rgba(&mut self, pixels: &[RgbaPixel], alpha: bool) {
        let count = (self.width as usize)
            .saturating_mul(self.height as usize)
            .min(pixels.len());
        let dst = unsafe { std::slice::from_raw_parts_mut(self.data.cast::<u32>(), count) };
        if alpha {
            // Wayland ARGB8888 is premultiplied BGRA in little-endian memory.
            for (word, px) in dst.iter_mut().zip(pixels[..count].iter()) {
                let a = u32::from(px.alpha);
                let (r, g, b) = if a == 255 {
                    (u32::from(px.red), u32::from(px.green), u32::from(px.blue))
                } else if a == 0 {
                    (0, 0, 0)
                } else {
                    (
                        (u32::from(px.red) * a + 127) / 255,
                        (u32::from(px.green) * a + 127) / 255,
                        (u32::from(px.blue) * a + 127) / 255,
                    )
                };
                *word = (a << 24) | (r << 16) | (g << 8) | b;
            }
        } else {
            for (word, px) in dst.iter_mut().zip(pixels[..count].iter()) {
                *word = 0xff00_0000
                    | (u32::from(px.red) << 16)
                    | (u32::from(px.green) << 8)
                    | u32::from(px.blue);
            }
        }
    }

    pub fn destroy(&mut self, wl: &WaylandClientLib) {
        if !self.buffer.is_null() {
            unsafe { wl.call_destroy(self.buffer, 0) };
            self.buffer = ptr::null_mut();
        }
        if !self.pool.is_null() {
            unsafe { wl.call_destroy(self.pool, 1) };
            self.pool = ptr::null_mut();
        }
        if !self.data.is_null() {
            unsafe { munmap(self.data.cast(), self.size) };
            self.data = ptr::null_mut();
        }
        if !self.busy_raw.is_null() {
            unsafe { drop(Arc::from_raw(self.busy_raw)) };
            self.busy_raw = ptr::null();
        }
    }
}

/// Double-buffered `wl_shm` backing for a single Wayland window.
#[derive(Default)]
pub(super) struct ShmSurface {
    slots: [Option<ShmSlot>; 2],
    alpha: bool,
    backing: Vec<RgbaPixel>,
    pending: bool,
    width: u32,
    height: u32,
}

impl ShmSurface {
    pub fn present_rect(
        &mut self,
        wl: &WaylandClientLib,
        shm: *mut WlProxy,
        surface: *mut WlProxy,
        win_w: u32,
        win_h: u32,
        scale: i32,
        alpha: bool,
        defer: bool,
        composite_child: bool,
        src_pixels: &[RgbaPixel],
        src_w: u32,
        src_h: u32,
        dst_x: i32,
        dst_y: i32,
    ) -> Result<(), String> {
        let w = win_w.max(1);
        let h = win_h.max(1);
        if self.width != w || self.height != h || self.alpha != alpha {
            // A child or caret may be the first upload after a resize.
            // Keep the overlapping part of the last frame until Expose repaints it.
            let fill = if alpha { RgbaPixel::TRANSPARENT } else { RgbaPixel::BLACK };
            let mut next = vec![fill; w as usize * h as usize];
            if self.alpha == alpha && self.width != 0 {
                let overlap = w.min(self.width) as usize;
                for (old, new) in self.backing.chunks_exact(self.width as usize)
                    .zip(next.chunks_exact_mut(w as usize))
                {
                    new[..overlap].copy_from_slice(&old[..overlap]);
                }
            }
            self.backing = next;
            self.pending = true;
            self.width = w;
            self.height = h;
            self.alpha = alpha;
            self.destroy_slots(wl);
        }

        // Blit updated sub-rectangle into retained window backing.
        for row in 0..src_h {
            let ty = dst_y + row as i32;
            if ty < 0 || ty >= h as i32 {
                continue;
            }
            let src_off = (row as usize) * (src_w as usize);
            let dst_off = (ty as usize) * (w as usize);
            for col in 0..src_w {
                let tx = dst_x + col as i32;
                if tx < 0 || tx >= w as i32 {
                    continue;
                }
                if let Some(&px) = src_pixels.get(src_off + col as usize) {
                    let dst = &mut self.backing[dst_off + tx as usize];
                    *dst = if composite_child && px.alpha < 255 {
                        px.source_over(*dst)
                    } else {
                        px
                    };
                }
            }
        }

        if defer {
            self.pending = true;
            return Ok(());
        }
        self.submit(wl, shm, surface, scale, [dst_x, dst_y, src_w as i32, src_h as i32])
    }

    pub fn retry_pending(&mut self, wl: &WaylandClientLib, shm: *mut WlProxy,
                         surface: *mut WlProxy, scale: i32) -> Result<(), String> {
        if self.pending {
            self.submit(wl, shm, surface, scale, [0; 4])?;
        }
        Ok(())
    }

    fn submit(&mut self, wl: &WaylandClientLib, shm: *mut WlProxy,
              surface: *mut WlProxy, scale: i32, damage: [i32; 4]) -> Result<(), String> {
        let (w, h, alpha) = (self.width, self.height, self.alpha);
        // Coalesce in backing until wl_buffer.release. Never write a busy slot.
        let Some(idx) = self.slots.iter().position(|s| s.as_ref().is_none_or(|s| !s.is_busy())) else {
            self.pending = true;
            return Ok(());
        };
        if self.slots[idx].is_none() {
            self.slots[idx] = Some(ShmSlot::create(wl, shm, w, h, alpha)?);
        }
        let slot = self.slots[idx].as_mut().expect("slot initialized");
        slot.write_rgba(&self.backing, alpha);
        slot.mark_busy();

        unsafe {
            // wl_surface.set_buffer_scale (opcode 8, available since v3)
            if scale > 1 && (wl.proxy_get_version)(surface) >= 3 {
                let mut scale_args = [WlArgument::int(scale)];
                wl.call(surface, 8, &mut scale_args);
            }
            // wl_surface.attach (opcode 1)
            let mut attach_args = [
                WlArgument::obj(slot.buffer.cast()),
                WlArgument::int(0),
                WlArgument::int(0),
            ];
            wl.call(surface, 1, &mut attach_args);
            // wl_surface.damage_buffer (opcode 9 since v4) or damage (opcode 2)
            let buffer_coords = (wl.proxy_get_version)(surface) >= 4;
            let rect = if self.pending || !buffer_coords {
                [0, 0, w as i32, h as i32]
            } else {
                damage
            };
            let mut dmg_args = rect.map(WlArgument::int);
            wl.call(surface, if buffer_coords { 9 } else { 2 }, &mut dmg_args);
            self.pending = false;
            // wl_surface.commit (opcode 6)
            wl.call(surface, 6, &mut []);
        }
        Ok(())
    }

    pub fn backing_pixels(&self) -> (u32, u32, &[RgbaPixel]) {
        (self.width, self.height, &self.backing)
    }

    pub fn destroy_slots(&mut self, wl: &WaylandClientLib) {
        for slot in &mut self.slots {
            if let Some(mut s) = slot.take() {
                s.destroy(wl);
            }
        }
    }
}
