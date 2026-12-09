//! Native Wayland (and Linux-wide) pointer & keyboard injection backends:
//!
//! 1. **Linux `/dev/uinput`** (pure Rust ioctls, zero external crates): creates persistent virtual
//!    pointer (`EV_ABS` + `REL_WHEEL` + `BTN_LEFT/RIGHT/MIDDLE`) and virtual keyboard (`EV_KEY`)
//!    devices when `/dev/uinput` is writable. Works immediately on Wayland and X11 with no popup.
//! 2. **XDG RemoteDesktop Portal (`org.freedesktop.portal.RemoteDesktop`)**: persistent D-Bus
//!    session helper via `python3` + `gi.repository.Gio`. Built into GNOME/KDE/wlroots Wayland;
//!    prompts the user once per session, then injects real Wayland pointer motion, clicks, drags,
//!    wheel scrolls, and layout-independent keysyms into any window.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputBackend {
    Auto,
    Uinput,
    Portal,
    Atspi,
    Xdotool,
}

impl InputBackend {
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("uinput") => Self::Uinput,
            Some("portal") | Some("remotedesktop") | Some("remote_desktop") => Self::Portal,
            Some("atspi") | Some("at-spi") => Self::Atspi,
            Some("xdotool") | Some("x11") => Self::Xdotool,
            _ => Self::Auto,
        }
    }
}

pub fn is_wayland_session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
        || std::env::var("XDG_SESSION_TYPE")
            .map(|v| v.eq_ignore_ascii_case("wayland"))
            .unwrap_or(false)
}

#[derive(Debug, Clone)]
pub struct BackendStatus {
    pub wayland_session: bool,
    pub uinput_writable: bool,
    pub uinput_active: bool,
    pub portal_active: bool,
}

pub fn backend_status() -> BackendStatus {
    #[cfg(target_os = "linux")]
    let uinput_writable = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/uinput")
        .is_ok();
    #[cfg(not(target_os = "linux"))]
    let uinput_writable = false;

    let uinput_active = {
        #[cfg(target_os = "linux")]
        {
            uinput_state().lock().map(|g| g.is_some()).unwrap_or(false)
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    };
    let portal_active = portal_state()
        .lock()
        .map(|mut g| g.as_mut().is_some_and(|p| p.is_alive()))
        .unwrap_or(false);

    BackendStatus {
        wayland_session: is_wayland_session(),
        uinput_writable,
        uinput_active,
        portal_active,
    }
}

pub fn click_at(
    x: i32,
    y: i32,
    screen_w: i32,
    screen_h: i32,
    button: &str,
    backend: InputBackend,
) -> Result<&'static str, String> {
    match backend {
        InputBackend::Uinput => {
            uinput_click_at(x, y, screen_w, screen_h, button)?;
            Ok("uinput")
        }
        InputBackend::Portal => {
            portal_call(&json!({"cmd": "click_at", "x": x, "y": y, "button": button}))?;
            Ok("xdg_remote_desktop_portal")
        }
        InputBackend::Auto => {
            if uinput_click_at(x, y, screen_w, screen_h, button).is_ok() {
                return Ok("uinput");
            }
            portal_call(&json!({"cmd": "click_at", "x": x, "y": y, "button": button}))?;
            Ok("xdg_remote_desktop_portal")
        }
        InputBackend::Atspi | InputBackend::Xdotool => {
            Err("Requested legacy X11/AT-SPI backend.".into())
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn drag(
    x1: i32,
    y1: i32,
    x2: i32,
    y2: i32,
    screen_w: i32,
    screen_h: i32,
    steps: usize,
    button: &str,
    backend: InputBackend,
) -> Result<&'static str, String> {
    let steps = steps.clamp(2, 100);
    match backend {
        InputBackend::Uinput => {
            uinput_drag(x1, y1, x2, y2, screen_w, screen_h, steps, button)?;
            Ok("uinput")
        }
        InputBackend::Portal => {
            portal_call(&json!({
                "cmd": "drag",
                "x": x1, "y": y1, "to_x": x2, "to_y": y2,
                "steps": steps, "button": button
            }))?;
            Ok("xdg_remote_desktop_portal")
        }
        InputBackend::Auto => {
            if uinput_drag(x1, y1, x2, y2, screen_w, screen_h, steps, button).is_ok() {
                return Ok("uinput");
            }
            portal_call(&json!({
                "cmd": "drag",
                "x": x1, "y": y1, "to_x": x2, "to_y": y2,
                "steps": steps, "button": button
            }))?;
            Ok("xdg_remote_desktop_portal")
        }
        InputBackend::Atspi | InputBackend::Xdotool => {
            Err("Requested legacy X11/AT-SPI backend.".into())
        }
    }
}

pub fn scroll(
    x: Option<i32>,
    y: Option<i32>,
    screen_w: i32,
    screen_h: i32,
    delta_y: i32,
    backend: InputBackend,
) -> Result<&'static str, String> {
    match backend {
        InputBackend::Uinput => {
            uinput_scroll(x, y, screen_w, screen_h, delta_y)?;
            Ok("uinput")
        }
        InputBackend::Portal => {
            portal_call(&json!({
                "cmd": "scroll",
                "x": x, "y": y, "delta_y": delta_y
            }))?;
            Ok("xdg_remote_desktop_portal")
        }
        InputBackend::Auto => {
            if uinput_scroll(x, y, screen_w, screen_h, delta_y).is_ok() {
                return Ok("uinput");
            }
            portal_call(&json!({
                "cmd": "scroll",
                "x": x, "y": y, "delta_y": delta_y
            }))?;
            Ok("xdg_remote_desktop_portal")
        }
        InputBackend::Atspi | InputBackend::Xdotool => {
            Err("Requested legacy X11/AT-SPI backend.".into())
        }
    }
}

pub fn press_key(key_spec: &str, backend: InputBackend) -> Result<&'static str, String> {
    match backend {
        InputBackend::Uinput => {
            uinput_press_key(key_spec)?;
            Ok("uinput")
        }
        InputBackend::Portal => {
            portal_call(&json!({"cmd": "press_key", "key": key_spec}))?;
            Ok("xdg_remote_desktop_portal")
        }
        InputBackend::Auto => {
            if uinput_press_key(key_spec).is_ok() {
                return Ok("uinput");
            }
            portal_call(&json!({"cmd": "press_key", "key": key_spec}))?;
            Ok("xdg_remote_desktop_portal")
        }
        InputBackend::Atspi | InputBackend::Xdotool => {
            Err("Requested legacy X11/AT-SPI backend.".into())
        }
    }
}

pub fn type_text(text: &str, backend: InputBackend) -> Result<&'static str, String> {
    match backend {
        InputBackend::Uinput => {
            uinput_type_text(text)?;
            Ok("uinput")
        }
        InputBackend::Portal => {
            portal_call(&json!({"cmd": "type_text", "text": text}))?;
            Ok("xdg_remote_desktop_portal")
        }
        InputBackend::Auto => {
            // Note: uinput uses physical US scancodes; prefer uinput for pure ASCII,
            // and fall back to portal (keysyms, full Unicode) if uinput fails or text has non-ASCII.
            if text.is_ascii() && uinput_type_text(text).is_ok() {
                return Ok("uinput");
            }
            if portal_call(&json!({"cmd": "type_text", "text": text})).is_ok() {
                return Ok("xdg_remote_desktop_portal");
            }
            uinput_type_text(text)?;
            Ok("uinput")
        }
        InputBackend::Atspi | InputBackend::Xdotool => {
            Err("Requested legacy X11/AT-SPI backend.".into())
        }
    }
}

// ============================================================================
// Backend 1: Pure-Rust Linux /dev/uinput Virtual Pointer + Keyboard
// ============================================================================

#[cfg(target_os = "linux")]
mod uinput_impl {
    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::os::unix::io::AsRawFd;
    use std::thread;
    use std::time::Duration;

    const UI_DEV_CREATE: usize = 0x5501;
    const UI_DEV_DESTROY: usize = 0x5502;
    const UI_DEV_SETUP: usize = 0x405c_5503;
    const UI_ABS_SETUP: usize = 0x401c_5504;
    const UI_SET_EVBIT: usize = 0x4004_5564;
    const UI_SET_KEYBIT: usize = 0x4004_5565;
    const UI_SET_RELBIT: usize = 0x4004_5566;
    const UI_SET_ABSBIT: usize = 0x4004_5567;
    const UI_SET_PROPBIT: usize = 0x4004_556e;

    const BUS_VIRTUAL: u16 = 0x06;
    const INPUT_PROP_DIRECT: i32 = 0x01;

    const EV_SYN: u16 = 0x00;
    const EV_KEY: u16 = 0x01;
    const EV_REL: u16 = 0x02;
    const EV_ABS: u16 = 0x03;

    const SYN_REPORT: u16 = 0x00;
    const REL_WHEEL: u16 = 0x08;
    const ABS_X: u16 = 0x00;
    const ABS_Y: u16 = 0x01;
    const ABS_MAX: i32 = 65535;

    const BTN_LEFT: u16 = 0x110;
    const BTN_RIGHT: u16 = 0x111;
    const BTN_MIDDLE: u16 = 0x112;

    const KEY_LEFTSHIFT: u16 = 42;
    const KEY_LEFTCTRL: u16 = 29;
    const KEY_LEFTALT: u16 = 56;
    const KEY_LEFTMETA: u16 = 125;

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct InputId {
        pub bustype: u16,
        pub vendor: u16,
        pub product: u16,
        pub version: u16,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct UinputSetup {
        pub id: InputId,
        pub name: [u8; 80],
        pub ff_effects_max: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct InputAbsInfo {
        pub value: i32,
        pub minimum: i32,
        pub maximum: i32,
        pub fuzz: i32,
        pub flat: i32,
        pub resolution: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct UinputAbsSetup {
        pub code: u16,
        pub _pad: u16,
        pub absinfo: InputAbsInfo,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct InputEvent {
        pub tv_sec: i64,
        pub tv_usec: i64,
        pub type_: u16,
        pub code: u16,
        pub value: i32,
    }

    unsafe extern "C" {
        fn ioctl(fd: i32, request: usize, ...) -> i32;
    }

    fn ioctl_int(file: &File, req: usize, arg: i32) -> Result<(), String> {
        let rc = unsafe { ioctl(file.as_raw_fd(), req, arg) };
        if rc < 0 {
            Err(format!("uinput ioctl 0x{req:x} failed: {}", std::io::Error::last_os_error()))
        } else {
            Ok(())
        }
    }

    fn ioctl_ptr<T>(file: &File, req: usize, ptr: *const T) -> Result<(), String> {
        let rc = unsafe { ioctl(file.as_raw_fd(), req, ptr) };
        if rc < 0 {
            Err(format!("uinput ioctl 0x{req:x} failed: {}", std::io::Error::last_os_error()))
        } else {
            Ok(())
        }
    }

    fn ioctl_none(file: &File, req: usize) -> Result<(), String> {
        let rc = unsafe { ioctl(file.as_raw_fd(), req) };
        if rc < 0 {
            Err(format!("uinput ioctl 0x{req:x} failed: {}", std::io::Error::last_os_error()))
        } else {
            Ok(())
        }
    }

    fn write_event(file: &mut File, type_: u16, code: u16, value: i32) -> Result<(), String> {
        let ev = InputEvent {
            tv_sec: 0,
            tv_usec: 0,
            type_,
            code,
            value,
        };
        let bytes = unsafe {
            std::slice::from_raw_parts(
                (&ev as *const InputEvent) as *const u8,
                std::mem::size_of::<InputEvent>(),
            )
        };
        file.write_all(bytes)
            .map_err(|e| format!("uinput write failed: {e}"))
    }

    fn make_setup(label: &str, product: u16) -> UinputSetup {
        let mut name = [0u8; 80];
        let src = label.as_bytes();
        let n = src.len().min(79);
        name[..n].copy_from_slice(&src[..n]);
        UinputSetup {
            id: InputId {
                bustype: BUS_VIRTUAL,
                vendor: 0x1D6B,
                product,
                version: 1,
            },
            name,
            ff_effects_max: 0,
        }
    }

    pub struct UinputDevices {
        pointer: File,
        keyboard: File,
    }

    impl Drop for UinputDevices {
        fn drop(&mut self) {
            let _ = ioctl_none(&self.pointer, UI_DEV_DESTROY);
            let _ = ioctl_none(&self.keyboard, UI_DEV_DESTROY);
        }
    }

    impl UinputDevices {
        pub fn open() -> Result<Self, String> {
            let pointer = Self::create_pointer()?;
            let keyboard = Self::create_keyboard()?;
            // Give libinput / Mutter a short moment to attach the new virtual devices.
            thread::sleep(Duration::from_millis(220));
            Ok(Self { pointer, keyboard })
        }

        fn create_pointer() -> Result<File, String> {
            let f = OpenOptions::new()
                .write(true)
                .open("/dev/uinput")
                .map_err(|e| format!("Cannot open /dev/uinput: {e}"))?;

            ioctl_int(&f, UI_SET_EVBIT, EV_KEY as i32)?;
            ioctl_int(&f, UI_SET_EVBIT, EV_ABS as i32)?;
            ioctl_int(&f, UI_SET_EVBIT, EV_REL as i32)?;
            ioctl_int(&f, UI_SET_PROPBIT, INPUT_PROP_DIRECT)?;

            ioctl_int(&f, UI_SET_KEYBIT, BTN_LEFT as i32)?;
            ioctl_int(&f, UI_SET_KEYBIT, BTN_RIGHT as i32)?;
            ioctl_int(&f, UI_SET_KEYBIT, BTN_MIDDLE as i32)?;
            ioctl_int(&f, UI_SET_RELBIT, REL_WHEEL as i32)?;

            for axis in [ABS_X, ABS_Y] {
                ioctl_int(&f, UI_SET_ABSBIT, axis as i32)?;
                let abs = UinputAbsSetup {
                    code: axis,
                    _pad: 0,
                    absinfo: InputAbsInfo {
                        value: 0,
                        minimum: 0,
                        maximum: ABS_MAX,
                        fuzz: 0,
                        flat: 0,
                        resolution: 100,
                    },
                };
                ioctl_ptr(&f, UI_ABS_SETUP, &abs)?;
            }

            let setup = make_setup("Umbra Virtual Pointer", 0x554D);
            ioctl_ptr(&f, UI_DEV_SETUP, &setup)?;
            ioctl_none(&f, UI_DEV_CREATE)?;
            Ok(f)
        }

        fn create_keyboard() -> Result<File, String> {
            let f = OpenOptions::new()
                .write(true)
                .open("/dev/uinput")
                .map_err(|e| format!("Cannot open /dev/uinput: {e}"))?;

            ioctl_int(&f, UI_SET_EVBIT, EV_KEY as i32)?;
            for code in 1..=248 {
                ioctl_int(&f, UI_SET_KEYBIT, code)?;
            }
            let setup = make_setup("Umbra Virtual Keyboard", 0x554E);
            ioctl_ptr(&f, UI_DEV_SETUP, &setup)?;
            ioctl_none(&f, UI_DEV_CREATE)?;
            Ok(f)
        }

        fn move_abs(&mut self, x: i32, y: i32, screen_w: i32, screen_h: i32) -> Result<(), String> {
            let (ax, ay) = pixel_to_abs(x, y, screen_w, screen_h);
            write_event(&mut self.pointer, EV_ABS, ABS_X, ax)?;
            write_event(&mut self.pointer, EV_ABS, ABS_Y, ay)?;
            write_event(&mut self.pointer, EV_SYN, SYN_REPORT, 0)?;
            Ok(())
        }

        fn button_code(button: &str) -> u16 {
            match button {
                "right" => BTN_RIGHT,
                "middle" => BTN_MIDDLE,
                _ => BTN_LEFT,
            }
        }

        pub fn click_at(
            &mut self,
            x: i32,
            y: i32,
            screen_w: i32,
            screen_h: i32,
            button: &str,
        ) -> Result<(), String> {
            self.move_abs(x, y, screen_w, screen_h)?;
            thread::sleep(Duration::from_millis(12));
            let code = Self::button_code(button);
            let clicks = if button == "double" { 2 } else { 1 };
            for i in 0..clicks {
                write_event(&mut self.pointer, EV_KEY, code, 1)?;
                write_event(&mut self.pointer, EV_SYN, SYN_REPORT, 0)?;
                thread::sleep(Duration::from_millis(18));
                write_event(&mut self.pointer, EV_KEY, code, 0)?;
                write_event(&mut self.pointer, EV_SYN, SYN_REPORT, 0)?;
                if i + 1 < clicks {
                    thread::sleep(Duration::from_millis(55));
                }
            }
            Ok(())
        }

        #[allow(clippy::too_many_arguments)]
        pub fn drag(
            &mut self,
            x1: i32,
            y1: i32,
            x2: i32,
            y2: i32,
            screen_w: i32,
            screen_h: i32,
            steps: usize,
            button: &str,
        ) -> Result<(), String> {
            let code = Self::button_code(button);
            self.move_abs(x1, y1, screen_w, screen_h)?;
            thread::sleep(Duration::from_millis(15));
            write_event(&mut self.pointer, EV_KEY, code, 1)?;
            write_event(&mut self.pointer, EV_SYN, SYN_REPORT, 0)?;
            thread::sleep(Duration::from_millis(15));
            for i in 1..=steps {
                let t = i as f64 / steps as f64;
                let nx = (x1 as f64 + (x2 - x1) as f64 * t).round() as i32;
                let ny = (y1 as f64 + (y2 - y1) as f64 * t).round() as i32;
                self.move_abs(nx, ny, screen_w, screen_h)?;
                thread::sleep(Duration::from_millis(10));
            }
            write_event(&mut self.pointer, EV_KEY, code, 0)?;
            write_event(&mut self.pointer, EV_SYN, SYN_REPORT, 0)?;
            Ok(())
        }

        pub fn scroll(
            &mut self,
            x: Option<i32>,
            y: Option<i32>,
            screen_w: i32,
            screen_h: i32,
            delta_y: i32,
        ) -> Result<(), String> {
            if let (Some(px), Some(py)) = (x, y) {
                self.move_abs(px, py, screen_w, screen_h)?;
                thread::sleep(Duration::from_millis(10));
            }
            write_event(&mut self.pointer, EV_REL, REL_WHEEL, delta_y)?;
            write_event(&mut self.pointer, EV_SYN, SYN_REPORT, 0)?;
            Ok(())
        }

        pub fn press_key(&mut self, key_spec: &str) -> Result<(), String> {
            let parts: Vec<&str> = key_spec
                .split('+')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            if parts.is_empty() {
                return Err("Empty key specification.".into());
            }
            let (mods, main_tok) = (&parts[..parts.len() - 1], parts[parts.len() - 1]);
            let mut mod_codes = Vec::with_capacity(mods.len());
            for m in mods {
                let code = modifier_evdev_code(m)
                    .ok_or_else(|| format!("Unknown modifier key '{m}' for uinput."))?;
                mod_codes.push(code);
            }
            let (main_code, needs_shift) = key_token_to_evdev(main_tok)
                .ok_or_else(|| format!("Unknown key '{main_tok}' for uinput."))?;
            if needs_shift && !mod_codes.contains(&KEY_LEFTSHIFT) {
                mod_codes.push(KEY_LEFTSHIFT);
            }
            for &mc in &mod_codes {
                write_event(&mut self.keyboard, EV_KEY, mc, 1)?;
                write_event(&mut self.keyboard, EV_SYN, SYN_REPORT, 0)?;
            }
            write_event(&mut self.keyboard, EV_KEY, main_code, 1)?;
            write_event(&mut self.keyboard, EV_SYN, SYN_REPORT, 0)?;
            thread::sleep(Duration::from_millis(12));
            write_event(&mut self.keyboard, EV_KEY, main_code, 0)?;
            write_event(&mut self.keyboard, EV_SYN, SYN_REPORT, 0)?;
            for &mc in mod_codes.iter().rev() {
                write_event(&mut self.keyboard, EV_KEY, mc, 0)?;
                write_event(&mut self.keyboard, EV_SYN, SYN_REPORT, 0)?;
            }
            Ok(())
        }

        pub fn type_text(&mut self, text: &str) -> Result<(), String> {
            for ch in text.chars() {
                let (code, shift) = char_to_evdev(ch)
                    .ok_or_else(|| format!("Character '{ch}' cannot be mapped to a US evdev scancode."))?;
                if shift {
                    write_event(&mut self.keyboard, EV_KEY, KEY_LEFTSHIFT, 1)?;
                    write_event(&mut self.keyboard, EV_SYN, SYN_REPORT, 0)?;
                }
                write_event(&mut self.keyboard, EV_KEY, code, 1)?;
                write_event(&mut self.keyboard, EV_SYN, SYN_REPORT, 0)?;
                thread::sleep(Duration::from_millis(6));
                write_event(&mut self.keyboard, EV_KEY, code, 0)?;
                write_event(&mut self.keyboard, EV_SYN, SYN_REPORT, 0)?;
                if shift {
                    write_event(&mut self.keyboard, EV_KEY, KEY_LEFTSHIFT, 0)?;
                    write_event(&mut self.keyboard, EV_SYN, SYN_REPORT, 0)?;
                }
                thread::sleep(Duration::from_millis(6));
            }
            Ok(())
        }
    }

    pub fn pixel_to_abs(x: i32, y: i32, screen_w: i32, screen_h: i32) -> (i32, i32) {
        let w = screen_w.max(2) - 1;
        let h = screen_h.max(2) - 1;
        let cx = x.clamp(0, w) as i64;
        let cy = y.clamp(0, h) as i64;
        let ax = ((cx * ABS_MAX as i64 + (w as i64 / 2)) / w as i64) as i32;
        let ay = ((cy * ABS_MAX as i64 + (h as i64 / 2)) / h as i64) as i32;
        (ax.clamp(0, ABS_MAX), ay.clamp(0, ABS_MAX))
    }

    fn modifier_evdev_code(tok: &str) -> Option<u16> {
        match tok.to_ascii_lowercase().as_str() {
            "ctrl" | "control" | "control_l" => Some(KEY_LEFTCTRL),
            "shift" | "shift_l" => Some(KEY_LEFTSHIFT),
            "alt" | "alt_l" => Some(KEY_LEFTALT),
            "super" | "super_l" | "meta" | "win" | "cmd" => Some(KEY_LEFTMETA),
            _ => None,
        }
    }

    pub fn key_token_to_evdev(tok: &str) -> Option<(u16, bool)> {
        if let Some(m) = modifier_evdev_code(tok) {
            return Some((m, false));
        }
        match tok.to_ascii_lowercase().as_str() {
            "esc" | "escape" => Some((1, false)),
            "backspace" => Some((14, false)),
            "tab" => Some((15, false)),
            "return" | "enter" | "kp_enter" => Some((28, false)),
            "space" => Some((57, false)),
            "f1" => Some((59, false)),
            "f2" => Some((60, false)),
            "f3" => Some((61, false)),
            "f4" => Some((62, false)),
            "f5" => Some((63, false)),
            "f6" => Some((64, false)),
            "f7" => Some((65, false)),
            "f8" => Some((66, false)),
            "f9" => Some((67, false)),
            "f10" => Some((68, false)),
            "f11" => Some((87, false)),
            "f12" => Some((88, false)),
            "home" => Some((102, false)),
            "up" => Some((103, false)),
            "page_up" | "pageup" | "prior" => Some((104, false)),
            "left" => Some((105, false)),
            "right" => Some((106, false)),
            "end" => Some((107, false)),
            "down" => Some((108, false)),
            "page_down" | "pagedown" | "next" => Some((109, false)),
            "insert" => Some((110, false)),
            "delete" | "del" => Some((111, false)),
            _ => {
                let mut chars = tok.chars();
                let ch = chars.next()?;
                if chars.next().is_some() {
                    return None;
                }
                char_to_evdev(ch)
            }
        }
    }

    pub fn char_to_evdev(ch: char) -> Option<(u16, bool)> {
        Some(match ch {
            '1' => (2, false), '!' => (2, true),
            '2' => (3, false), '@' => (3, true),
            '3' => (4, false), '#' => (4, true),
            '4' => (5, false), '$' => (5, true),
            '5' => (6, false), '%' => (6, true),
            '6' => (7, false), '^' => (7, true),
            '7' => (8, false), '&' => (8, true),
            '8' => (9, false), '*' => (9, true),
            '9' => (10, false), '(' => (10, true),
            '0' => (11, false), ')' => (11, true),
            '-' => (12, false), '_' => (12, true),
            '=' => (13, false), '+' => (13, true),
            '\t' => (15, false),
            'q' => (16, false), 'Q' => (16, true),
            'w' => (17, false), 'W' => (17, true),
            'e' => (18, false), 'E' => (18, true),
            'r' => (19, false), 'R' => (19, true),
            't' => (20, false), 'T' => (20, true),
            'y' => (21, false), 'Y' => (21, true),
            'u' => (22, false), 'U' => (22, true),
            'i' => (23, false), 'I' => (23, true),
            'o' => (24, false), 'O' => (24, true),
            'p' => (25, false), 'P' => (25, true),
            '[' => (26, false), '{' => (26, true),
            ']' => (27, false), '}' => (27, true),
            '\n' | '\r' => (28, false),
            'a' => (30, false), 'A' => (30, true),
            's' => (31, false), 'S' => (31, true),
            'd' => (32, false), 'D' => (32, true),
            'f' => (33, false), 'F' => (33, true),
            'g' => (34, false), 'G' => (34, true),
            'h' => (35, false), 'H' => (35, true),
            'j' => (36, false), 'J' => (36, true),
            'k' => (37, false), 'K' => (37, true),
            'l' => (38, false), 'L' => (38, true),
            ';' => (39, false), ':' => (39, true),
            '\'' => (40, false), '"' => (40, true),
            '`' => (41, false), '~' => (41, true),
            '\\' => (43, false), '|' => (43, true),
            'z' => (44, false), 'Z' => (44, true),
            'x' => (45, false), 'X' => (45, true),
            'c' => (46, false), 'C' => (46, true),
            'v' => (47, false), 'V' => (47, true),
            'b' => (48, false), 'B' => (48, true),
            'n' => (49, false), 'N' => (49, true),
            'm' => (50, false), 'M' => (50, true),
            ',' => (51, false), '<' => (51, true),
            '.' => (52, false), '>' => (52, true),
            '/' => (53, false), '?' => (53, true),
            ' ' => (57, false),
            _ => return None,
        })
    }
}

#[cfg(target_os = "linux")]
fn uinput_state() -> &'static Mutex<Option<uinput_impl::UinputDevices>> {
    static STATE: OnceLock<Mutex<Option<uinput_impl::UinputDevices>>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(None))
}

#[cfg(target_os = "linux")]
fn with_uinput<F>(f: F) -> Result<(), String>
where
    F: FnOnce(&mut uinput_impl::UinputDevices) -> Result<(), String>,
{
    let mut guard = uinput_state().lock().map_err(|_| "uinput lock poisoned".to_owned())?;
    if guard.is_none() {
        *guard = Some(uinput_impl::UinputDevices::open()?);
    }
    let dev = guard.as_mut().unwrap();
    let res = f(dev);
    if res.is_err() {
        // Drop and allow clean reopen on next attempt.
        *guard = None;
    }
    res
}

#[cfg(not(target_os = "linux"))]
fn with_uinput<F>(_f: F) -> Result<(), String> {
    Err("/dev/uinput is only supported on Linux.".into())
}

fn uinput_click_at(x: i32, y: i32, sw: i32, sh: i32, button: &str) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        with_uinput(|d| d.click_at(x, y, sw, sh, button))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (x, y, sw, sh, button);
        Err("/dev/uinput is only supported on Linux.".into())
    }
}

#[allow(clippy::too_many_arguments)]
fn uinput_drag(
    x1: i32,
    y1: i32,
    x2: i32,
    y2: i32,
    sw: i32,
    sh: i32,
    steps: usize,
    button: &str,
) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        with_uinput(|d| d.drag(x1, y1, x2, y2, sw, sh, steps, button))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (x1, y1, x2, y2, sw, sh, steps, button);
        Err("/dev/uinput is only supported on Linux.".into())
    }
}

fn uinput_scroll(x: Option<i32>, y: Option<i32>, sw: i32, sh: i32, delta_y: i32) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        with_uinput(|d| d.scroll(x, y, sw, sh, delta_y))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (x, y, sw, sh, delta_y);
        Err("/dev/uinput is only supported on Linux.".into())
    }
}

fn uinput_press_key(key_spec: &str) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        with_uinput(|d| d.press_key(key_spec))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = key_spec;
        Err("/dev/uinput is only supported on Linux.".into())
    }
}

fn uinput_type_text(text: &str) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        with_uinput(|d| d.type_text(text))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = text;
        Err("/dev/uinput is only supported on Linux.".into())
    }
}

// ============================================================================
// Backend 2: Persistent XDG RemoteDesktop Portal D-Bus Worker
// ============================================================================

struct PortalWorker {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Drop for PortalWorker {
    fn drop(&mut self) {
        let _ = self.stdin.write_all(b"{\"cmd\":\"close\"}\n");
        let _ = self.stdin.flush();
        thread::sleep(Duration::from_millis(30));
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl PortalWorker {
    fn spawn() -> Result<Self, String> {
        if !cfg!(target_os = "linux") {
            return Err("XDG RemoteDesktop Portal is only available on Linux.".into());
        }
        let mut child = Command::new("python3")
            .args(["-u", "-c", PORTAL_WORKER_PY])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("Failed to start XDG RemoteDesktop portal worker: {e}"))?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "Portal worker stdin unavailable.".to_owned())?;
        let stdout = BufReader::new(
            child
                .stdout
                .take()
                .ok_or_else(|| "Portal worker stdout unavailable.".to_owned())?,
        );

        let mut worker = Self { child, stdin, stdout };
        // Wait for the initial ready/error handshake (which opens & authorizes the portal session).
        let mut line = String::new();
        worker
            .stdout
            .read_line(&mut line)
            .map_err(|e| format!("Portal worker handshake failed: {e}"))?;
        let v: Value = serde_json::from_str(line.trim())
            .map_err(|e| format!("Invalid portal handshake JSON ({e}): {}", line.trim()))?;
        if v.get("ok").and_then(Value::as_bool) != Some(true) {
            let err = v
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("XDG RemoteDesktop Portal session failed to initialize.");
            return Err(err.to_owned());
        }
        Ok(worker)
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn send(&mut self, req: &Value) -> Result<Value, String> {
        let encoded = serde_json::to_string(req).map_err(|e| format!("JSON encode error: {e}"))?;
        self.stdin
            .write_all(encoded.as_bytes())
            .and_then(|_| self.stdin.write_all(b"\n"))
            .and_then(|_| self.stdin.flush())
            .map_err(|e| format!("Portal worker write failed: {e}"))?;

        let mut line = String::new();
        let n = self
            .stdout
            .read_line(&mut line)
            .map_err(|e| format!("Portal worker read failed: {e}"))?;
        if n == 0 {
            return Err("XDG RemoteDesktop Portal session closed unexpectedly.".into());
        }
        let v: Value = serde_json::from_str(line.trim())
            .map_err(|e| format!("Invalid portal response JSON ({e}): {}", line.trim()))?;
        if v.get("ok").and_then(Value::as_bool) == Some(true) {
            Ok(v)
        } else {
            let err = v
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("XDG RemoteDesktop Portal command failed.");
            Err(err.to_owned())
        }
    }
}

fn portal_state() -> &'static Mutex<Option<PortalWorker>> {
    static STATE: OnceLock<Mutex<Option<PortalWorker>>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(None))
}

fn portal_call(req: &Value) -> Result<Value, String> {
    let mut guard = portal_state()
        .lock()
        .map_err(|_| "Portal session lock poisoned.".to_owned())?;
    if let Some(w) = guard.as_mut() {
        if !w.is_alive() {
            *guard = None;
        }
    }
    if guard.is_none() {
        *guard = Some(PortalWorker::spawn()?);
    }
    let res = guard.as_mut().unwrap().send(req);
    if res.is_err() && !guard.as_mut().is_some_and(|w| w.is_alive()) {
        *guard = None;
    }
    res
}

const PORTAL_WORKER_PY: &str = r#"
import json
import os
import secrets
import sys
import time

KEY_SYMS = {
    "return": 0xFF0D, "enter": 0xFF0D, "kp_enter": 0xFF8D,
    "escape": 0xFF1B, "esc": 0xFF1B,
    "tab": 0xFF09, "iso_left_tab": 0xFE20,
    "backspace": 0xFF08, "delete": 0xFFFF, "del": 0xFFFF,
    "insert": 0xFF63, "home": 0xFF50, "end": 0xFF57,
    "page_up": 0xFF55, "pageup": 0xFF55, "prior": 0xFF55,
    "page_down": 0xFF56, "pagedown": 0xFF56, "next": 0xFF56,
    "left": 0xFF51, "up": 0xFF52, "right": 0xFF53, "down": 0xFF54,
    "space": 0x0020,
    "f1": 0xFFBE, "f2": 0xFFBF, "f3": 0xFFC0, "f4": 0xFFC1,
    "f5": 0xFFC2, "f6": 0xFFC3, "f7": 0xFFC4, "f8": 0xFFC5,
    "f9": 0xFFC6, "f10": 0xFFC7, "f11": 0xFFC8, "f12": 0xFFC9,
    "ctrl": 0xFFE3, "control": 0xFFE3, "control_l": 0xFFE3,
    "shift": 0xFFE1, "shift_l": 0xFFE1,
    "alt": 0xFFE9, "alt_l": 0xFFE9,
    "super": 0xFFEB, "super_l": 0xFFEB, "meta": 0xFFEB,
}

BTN_CODES = {
    "left": 0x110,
    "double": 0x110,
    "right": 0x111,
    "middle": 0x112,
}

PORTAL_BUS = "org.freedesktop.portal.Desktop"
PORTAL_PATH = "/org/freedesktop/portal/desktop"
RD_IFACE = "org.freedesktop.portal.RemoteDesktop"
SC_IFACE = "org.freedesktop.portal.ScreenCast"
REQ_IFACE = "org.freedesktop.portal.Request"
SESS_IFACE = "org.freedesktop.portal.Session"

def send(obj):
    sys.stdout.write(json.dumps(obj, ensure_ascii=False) + "\n")
    sys.stdout.flush()

try:
    import gi
    from gi.repository import Gio, GLib
except Exception as exc:
    send({"ok": False, "error": f"PyGObject Gio/GLib unavailable for XDG RemoteDesktop Portal: {exc}"})
    sys.exit(1)

if not os.environ.get("DBUS_SESSION_BUS_ADDRESS"):
    send({"ok": False, "error": "No D-Bus session bus available for XDG RemoteDesktop Portal."})
    sys.exit(1)

try:
    bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
except Exception as exc:
    send({"ok": False, "error": f"Could not connect to session D-Bus: {exc}"})
    sys.exit(1)

sender = bus.get_unique_name().lstrip(":").replace(".", "_")

def portal_request(iface, method, params, timeout_ms=45000):
    token = f"umbra_{secrets.token_hex(6)}"
    expected_path = f"/org/freedesktop/portal/desktop/request/{sender}/{token}"
    result = {"done": False, "code": None, "results": None}
    loop = GLib.MainLoop()

    def on_response(_conn, _sender_name, _obj_path, _iface_name, _sig_name, parameters):
        code, res_dict = parameters.unpack()
        result["done"] = True
        result["code"] = int(code)
        result["results"] = res_dict
        loop.quit()

    sub_id = bus.signal_subscribe(
        PORTAL_BUS, REQ_IFACE, "Response", expected_path, None,
        Gio.DBusSignalFlags.NONE, on_response
    )
    timeout_id = GLib.timeout_add(timeout_ms, lambda: (loop.quit(), False)[1])

    # Inject handle_token into the options dict (last argument of params tuple).
    try:
        args_list = list(params)
        opts = dict(args_list[-1])
        opts["handle_token"] = GLib.Variant("s", token)
        args_list[-1] = opts
        sig_parts = []
        for idx, val in enumerate(args_list):
            if idx == len(args_list) - 1:
                sig_parts.append("a{sv}")
            elif isinstance(val, str) and val.startswith("/"):
                sig_parts.append("o")
            else:
                sig_parts.append("s")
        variant = GLib.Variant("(" + "".join(sig_parts) + ")", tuple(args_list))
        bus.call_sync(
            PORTAL_BUS, PORTAL_PATH, iface, method, variant, None,
            Gio.DBusCallFlags.NONE, 10000, None
        )
        if not result["done"]:
            loop.run()
    finally:
        GLib.source_remove(timeout_id)
        bus.signal_unsubscribe(sub_id)

    if not result["done"]:
        raise RuntimeError(f"Timed out waiting for XDG Portal {method} response.")
    if result["code"] != 0:
        raise RuntimeError(f"XDG RemoteDesktop Portal {method} denied or cancelled (code={result['code']}).")
    return result["results"] or {}

try:
    sess_token = f"umbra_sess_{secrets.token_hex(6)}"
    res = portal_request(
        RD_IFACE, "CreateSession",
        ({"session_handle_token": GLib.Variant("s", sess_token)},),
        timeout_ms=10000,
    )
    session_handle = res.get("session_handle")
    if not session_handle:
        raise RuntimeError("CreateSession returned no session_handle.")

    # Request keyboard (1) + pointer (2) with persist_mode=2 (persist while running).
    portal_request(
        RD_IFACE, "SelectDevices",
        (session_handle, {
            "types": GLib.Variant("u", 1 | 2),
            "persist_mode": GLib.Variant("u", 2),
        }),
        timeout_ms=10000,
    )

    # Also select a monitor ScreenCast source so NotifyPointerMotionAbsolute has a valid stream ID.
    try:
        portal_request(
            SC_IFACE, "SelectSources",
            (session_handle, {
                "types": GLib.Variant("u", 1),
                "multiple": GLib.Variant("b", False),
            }),
            timeout_ms=10000,
        )
    except Exception:
        pass

    start_res = portal_request(
        RD_IFACE, "Start",
        (session_handle, "", {}),
        timeout_ms=45000,
    )
    raw_streams = start_res.get("streams") or []
    streams = []
    for item in raw_streams:
        node_id = int(item[0])
        props = item[1] if len(item) > 1 and isinstance(item[1], dict) else {}
        pos = props.get("position", (0, 0))
        size = props.get("size", (1920, 1080))
        streams.append({
            "id": node_id,
            "x": int(pos[0]), "y": int(pos[1]),
            "w": int(size[0]), "h": int(size[1]),
        })
except Exception as exc:
    send({"ok": False, "error": str(exc)})
    sys.exit(1)

send({"ok": True, "session": session_handle, "streams": streams})

def pick_stream(x, y):
    for st in streams:
        if st["x"] <= x < st["x"] + st["w"] and st["y"] <= y < st["y"] + st["h"]:
            return st
    return streams[0] if streams else None

def move_abs(x, y):
    st = pick_stream(x, y)
    if st is None:
        raise RuntimeError("RemoteDesktop session has no ScreenCast monitor stream for absolute pointer positioning.")
    rx = float(x - st["x"])
    ry = float(y - st["y"])
    bus.call_sync(
        PORTAL_BUS, PORTAL_PATH, RD_IFACE, "NotifyPointerMotionAbsolute",
        GLib.Variant("(oa{sv}udd)", (session_handle, {}, int(st["id"]), rx, ry)),
        None, Gio.DBusCallFlags.NONE, 5000, None,
    )

def pointer_button(btn_code, pressed):
    bus.call_sync(
        PORTAL_BUS, PORTAL_PATH, RD_IFACE, "NotifyPointerButton",
        GLib.Variant("(oa{sv}iu)", (session_handle, {}, int(btn_code), 1 if pressed else 0)),
        None, Gio.DBusCallFlags.NONE, 5000, None,
    )

def pointer_axis(delta_y):
    # Portal vertical axis = 0; positive steps scroll down, whereas uinput REL_WHEEL positive is up.
    steps = -int(delta_y)
    bus.call_sync(
        PORTAL_BUS, PORTAL_PATH, RD_IFACE, "NotifyPointerAxisDiscrete",
        GLib.Variant("(oa{sv}ui)", (session_handle, {}, 0, steps)),
        None, Gio.DBusCallFlags.NONE, 5000, None,
    )

def key_sym(sym, pressed):
    bus.call_sync(
        PORTAL_BUS, PORTAL_PATH, RD_IFACE, "NotifyKeyboardKeysym",
        GLib.Variant("(oa{sv}iu)", (session_handle, {}, int(sym), 1 if pressed else 0)),
        None, Gio.DBusCallFlags.NONE, 5000, None,
    )

def char_to_keysym(ch):
    cp = ord(ch)
    if cp == 0x0A or cp == 0x0D:
        return 0xFF0D
    if cp == 0x09:
        return 0xFF09
    if 0x20 <= cp <= 0x7E:
        return cp
    if 0xA0 <= cp <= 0xFF:
        return cp
    return 0x01000000 | cp

def token_to_keysym(tok):
    low = tok.lower()
    if low in KEY_SYMS:
        return KEY_SYMS[low]
    if len(tok) == 1:
        return char_to_keysym(tok)
    raise RuntimeError(f"Unknown keysym token '{tok}'.")

for raw_line in sys.stdin:
    raw_line = raw_line.strip()
    if not raw_line:
        continue
    try:
        req = json.loads(raw_line)
        cmd = req.get("cmd")
        if cmd == "close":
            try:
                bus.call_sync(PORTAL_BUS, session_handle, SESS_IFACE, "Close", None, None, Gio.DBusCallFlags.NONE, 2000, None)
            except Exception:
                pass
            send({"ok": True})
            break
        elif cmd == "click_at":
            x, y = int(req["x"]), int(req["y"])
            btn_name = (req.get("button") or "left").lower()
            code = BTN_CODES.get(btn_name, 0x110)
            move_abs(x, y)
            time.sleep(0.015)
            clicks = 2 if btn_name == "double" else 1
            for i in range(clicks):
                pointer_button(code, True)
                time.sleep(0.018)
                pointer_button(code, False)
                if i + 1 < clicks:
                    time.sleep(0.055)
            send({"ok": True})
        elif cmd == "drag":
            x1, y1, x2, y2 = int(req["x"]), int(req["y"]), int(req["to_x"]), int(req["to_y"])
            steps = max(2, min(int(req.get("steps") or 12), 100))
            code = BTN_CODES.get((req.get("button") or "left").lower(), 0x110)
            move_abs(x1, y1)
            time.sleep(0.015)
            pointer_button(code, True)
            time.sleep(0.015)
            for i in range(1, steps + 1):
                t = i / steps
                move_abs(int(round(x1 + (x2 - x1) * t)), int(round(y1 + (y2 - y1) * t)))
                time.sleep(0.010)
            pointer_button(code, False)
            send({"ok": True})
        elif cmd == "scroll":
            if req.get("x") is not None and req.get("y") is not None:
                move_abs(int(req["x"]), int(req["y"]))
                time.sleep(0.010)
            pointer_axis(int(req.get("delta_y") or -3))
            send({"ok": True})
        elif cmd == "press_key":
            parts = [p.strip() for p in str(req.get("key") or "").split("+") if p.strip()]
            if not parts:
                raise RuntimeError("Empty key specification.")
            mod_syms = [token_to_keysym(m) for m in parts[:-1]]
            main_sym = token_to_keysym(parts[-1])
            for ms in mod_syms:
                key_sym(ms, True)
            key_sym(main_sym, True)
            time.sleep(0.012)
            key_sym(main_sym, False)
            for ms in reversed(mod_syms):
                key_sym(ms, False)
            send({"ok": True})
        elif cmd == "type_text":
            for ch in str(req.get("text") or ""):
                ks = char_to_keysym(ch)
                key_sym(ks, True)
                time.sleep(0.006)
                key_sym(ks, False)
                time.sleep(0.006)
            send({"ok": True})
        else:
            send({"ok": False, "error": f"Unknown portal command '{cmd}'."})
    except Exception as exc:
        send({"ok": False, "error": str(exc)})
"#;

/// Captures the desktop screen via `org.freedesktop.portal.Screenshot` (the official Wayland
/// screenshot API on GNOME 41+, KDE Plasma, and wlroots) and optionally crops it to `crop`
/// `[x, y, w, h]` in logical screen coordinates.
pub fn capture_portal_screenshot(
    save_path: &Path,
    crop: Option<(i32, i32, i32, i32)>,
    screen_size: Option<(i32, i32)>,
) -> Result<(), String> {
    if !cfg!(target_os = "linux") {
        return Err("XDG Screenshot Portal is only available on Linux.".into());
    }
    let payload = json!({
        "save_path": save_path.to_string_lossy(),
        "crop": crop.map(|(x, y, w, h)| json!([x, y, w, h])),
        "screen_size": screen_size.map(|(w, h)| json!([w, h])),
    });
    let mut child = Command::new("python3")
        .args(["-c", PORTAL_SCREENSHOT_PY])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to launch XDG Screenshot Portal helper: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let bytes = serde_json::to_vec(&payload).map_err(|e| format!("JSON encode error: {e}"))?;
        let _ = stdin.write_all(&bytes);
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("XDG Screenshot Portal helper wait failed: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    if let Ok(v) = serde_json::from_str::<Value>(stdout.trim()) {
        if v.get("ok").and_then(Value::as_bool) == Some(true) && save_path.is_file() {
            return Ok(());
        }
        if let Some(err) = v.get("error").and_then(Value::as_str) {
            return Err(err.to_owned());
        }
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    Err(format!(
        "XDG Screenshot Portal capture failed ({}): {}",
        out.status,
        stderr.trim()
    ))
}

const PORTAL_SCREENSHOT_PY: &str = r#"
import json
import os
import secrets
import shutil
import sys
import urllib.parse

def respond(obj):
    sys.stdout.write(json.dumps(obj, ensure_ascii=False))
    sys.stdout.flush()
    sys.exit(0)

try:
    req = json.loads(sys.stdin.read() or "{}")
    save_path = req["save_path"]
    crop = req.get("crop")
    screen_size = req.get("screen_size")
except Exception as exc:
    respond({"ok": False, "error": f"Invalid screenshot request: {exc}"})

try:
    import gi
    from gi.repository import Gio, GLib
except Exception as exc:
    respond({"ok": False, "error": f"PyGObject Gio/GLib unavailable: {exc}"})

if not os.environ.get("DBUS_SESSION_BUS_ADDRESS"):
    respond({"ok": False, "error": "No D-Bus session bus available for XDG Screenshot Portal."})

try:
    bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
    sender = bus.get_unique_name().lstrip(":").replace(".", "_")
    token = f"umbra_shot_{secrets.token_hex(6)}"
    expected_path = f"/org/freedesktop/portal/desktop/request/{sender}/{token}"
    result = {"done": False, "code": None, "results": None}
    loop = GLib.MainLoop()

    def on_response(_conn, _sender_name, _obj_path, _iface_name, _sig_name, parameters):
        code, res_dict = parameters.unpack()
        result["done"] = True
        result["code"] = int(code)
        result["results"] = res_dict
        loop.quit()

    sub_id = bus.signal_subscribe(
        "org.freedesktop.portal.Desktop",
        "org.freedesktop.portal.Request",
        "Response",
        expected_path,
        None,
        Gio.DBusSignalFlags.NONE,
        on_response,
    )
    timeout_id = GLib.timeout_add(25000, lambda: (loop.quit(), False)[1])
    try:
        opts = {
            "handle_token": GLib.Variant("s", token),
            "modal": GLib.Variant("b", False),
            "interactive": GLib.Variant("b", False),
        }
        bus.call_sync(
            "org.freedesktop.portal.Desktop",
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.Screenshot",
            "Screenshot",
            GLib.Variant("(sa{sv})", ("", opts)),
            None,
            Gio.DBusCallFlags.NONE,
            10000,
            None,
        )
        if not result["done"]:
            loop.run()
    finally:
        GLib.source_remove(timeout_id)
        bus.signal_unsubscribe(sub_id)

    if not result["done"]:
        respond({"ok": False, "error": "Timed out waiting for XDG Screenshot Portal response."})
    if result["code"] != 0:
        respond({"ok": False, "error": f"XDG Screenshot Portal denied or cancelled (code={result['code']})."})

    uri = (result["results"] or {}).get("uri")
    if not uri:
        respond({"ok": False, "error": "XDG Screenshot Portal returned no image URI."})

    parsed = urllib.parse.urlparse(uri)
    src_path = urllib.parse.unquote(parsed.path)
    if not os.path.isfile(src_path):
        respond({"ok": False, "error": f"Portal screenshot file not found: {src_path}"})

    os.makedirs(os.path.dirname(os.path.abspath(save_path)), exist_ok=True)
    cropped = False
    if crop and len(crop) == 4 and crop[2] > 0 and crop[3] > 0:
        try:
            from PIL import Image
            with Image.open(src_path) as im:
                iw, ih = im.size
                sx, sy = 1.0, 1.0
                if screen_size and len(screen_size) == 2 and screen_size[0] > 0 and screen_size[1] > 0:
                    sx = iw / float(screen_size[0])
                    sy = ih / float(screen_size[1])
                x1 = max(0, min(iw - 1, int(round(crop[0] * sx))))
                y1 = max(0, min(ih - 1, int(round(crop[1] * sy))))
                x2 = max(x1 + 1, min(iw, int(round((crop[0] + crop[2]) * sx))))
                y2 = max(y1 + 1, min(ih, int(round((crop[1] + crop[3]) * sy))))
                im.crop((x1, y1, x2, y2)).save(save_path, format="PNG")
                cropped = True
        except Exception:
            cropped = False
    if not cropped:
        shutil.copyfile(src_path, save_path)

    # Clean up the temporary screenshot left by the portal in ~/Pictures when distinct.
    try:
        if os.path.abspath(src_path) != os.path.abspath(save_path):
            os.remove(src_path)
    except Exception:
        pass

    respond({"ok": True, "path": save_path, "cropped": cropped})
except Exception as exc:
    respond({"ok": False, "error": str(exc)})
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portal_worker_python_compiles_cleanly() {
        for (name, src) in [
            ("portal_worker.py", PORTAL_WORKER_PY),
            ("portal_screenshot.py", PORTAL_SCREENSHOT_PY),
        ] {
            let out = Command::new("python3")
                .args(["-c", &format!("compile({:?}, {:?}, 'exec')", src, name)])
                .output()
                .expect("python3 should be installed");
            assert!(
                out.status.success(),
                "{name} syntax error: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn uinput_struct_sizes_match_kernel_abi() {
        use std::mem::size_of;
        assert_eq!(size_of::<uinput_impl::InputEvent>(), 24);
        assert_eq!(size_of::<uinput_impl::UinputSetup>(), 92);
        assert_eq!(size_of::<uinput_impl::UinputAbsSetup>(), 28);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn uinput_coordinate_and_key_mappings_work() {
        assert_eq!(uinput_impl::pixel_to_abs(0, 0, 1920, 1080), (0, 0));
        assert_eq!(uinput_impl::pixel_to_abs(1919, 1079, 1920, 1080), (65535, 65535));
        let (mx, my) = uinput_impl::pixel_to_abs(960, 540, 1920, 1080);
        assert!((mx - 32768).abs() <= 40);
        assert!((my - 32768).abs() <= 40);

        assert_eq!(uinput_impl::key_token_to_evdev("Return"), Some((28, false)));
        assert_eq!(uinput_impl::key_token_to_evdev("F4"), Some((62, false)));
        assert_eq!(uinput_impl::char_to_evdev('A'), Some((30, true)));
        assert_eq!(uinput_impl::char_to_evdev('a'), Some((30, false)));
        assert_eq!(uinput_impl::char_to_evdev('@'), Some((3, true)));
    }
}
