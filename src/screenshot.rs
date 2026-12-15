//! Unified desktop and window screenshot capture for Umbra Code Editor.
//!
//! Captures screenshots cleanly across Wayland (GNOME, KDE, wlroots), XWayland, and X11:
//! - Live HexTk windows are rendered directly to an offscreen RGBA surface (zero external tools,
//!   zero Wayland compositor restrictions or confirmation dialogs).
//! - Full-screen and external desktop window captures use the native XDG Screenshot Portal over
//!   HexTk's pure-Rust D-Bus session client first on Wayland, with GNOME Shell D-Bus and standard
//!   CLI fallbacks (`grim`, `spectacle`, `gnome-screenshot`, `import`, `scrot`, `ffmpeg`), plus
//!   pure-Rust PNG cropping via the `image` crate.

use crate::tools::ImageAttachment;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::SystemTime;

/// Maximum number of recent AI screenshot captures retained in RAM before older ones are pruned.
pub const MAX_RETAINED_SCREENSHOTS: usize = 16;

/// Returns the volatile RAM-backed directory for AI screenshots:
/// prefers `$XDG_RUNTIME_DIR/umbra-screenshots` (`/run/user/$UID/umbra-screenshots`, private
/// per-user tmpfs), then `/dev/shm/umbra-screenshots`, falling back to `std::env::temp_dir()`.
pub fn screenshot_dir() -> PathBuf {
    #[cfg(target_os = "linux")]
    {
        if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
        {
            return runtime_dir.join("umbra-screenshots");
        }
        let shm = Path::new("/dev/shm");
        if shm.is_dir() {
            return shm.join("umbra-screenshots");
        }
    }
    std::env::temp_dir().join("umbra-screenshots")
}

/// Ensures the RAM screenshot directory exists and prunes captures older than `max_keep`.
pub fn prepare_screenshot_dir() -> Result<PathBuf, std::io::Error> {
    let dir = screenshot_dir();
    fs::create_dir_all(&dir)?;
    prune_old_screenshots(&dir, MAX_RETAINED_SCREENSHOTS);
    Ok(dir)
}

/// Removes the oldest image captures in `dir` so at most `max_keep` remain.
pub fn prune_old_screenshots(dir: &Path, max_keep: usize) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_file() {
                return None;
            }
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase)?;
            if !matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp") {
                return None;
            }
            let modified = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            Some((modified, path))
        })
        .collect();
    if files.len() <= max_keep {
        return;
    }
    files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    for (_, path) in files.into_iter().skip(max_keep) {
        let _ = fs::remove_file(path);
    }
}

/// Deletes all volatile screenshots stored in the current session's RAM screenshot directory
/// (called when clearing the conversation).
pub fn clear_screenshots() {
    prune_old_screenshots(&screenshot_dir(), 0);
}

#[derive(Clone, Debug, Default)]
pub enum CaptureTarget {
    /// Capture the full desktop screen.
    #[default]
    Screen,
    /// Capture the active or specified window.
    Window {
        x11_window_id: Option<u32>,
        bounds: Option<(i32, i32, i32, i32)>,
        screen_size: Option<(i32, i32)>,
    },
    /// Capture a screen-space rectangle `(x, y, w, h)` with optional logical screen size for HiDPI.
    #[allow(dead_code)]
    Region {
        bounds: (i32, i32, i32, i32),
        screen_size: Option<(i32, i32)>,
    },
}

#[derive(Clone, Debug)]
pub struct CaptureRequest {
    pub save_path: PathBuf,
    pub target: CaptureTarget,
}

#[derive(Clone, Debug)]
pub struct CaptureResult {
    pub path: PathBuf,
    pub method: &'static str,
    pub width: u32,
    pub height: u32,
    pub attachment: ImageAttachment,
}

impl CaptureTarget {
    fn bounds_and_screen(&self) -> (Option<(i32, i32, i32, i32)>, Option<(i32, i32)>) {
        match *self {
            Self::Screen => (None, None),
            Self::Window {
                bounds,
                screen_size,
                ..
            } => (bounds, screen_size),
            Self::Region {
                bounds,
                screen_size,
            } => (Some(bounds), screen_size),
        }
    }

    fn is_window(&self) -> bool {
        matches!(self, Self::Window { .. })
    }

    fn x11_window_id(&self) -> Option<u32> {
        match *self {
            Self::Window { x11_window_id, .. } => x11_window_id,
            _ => None,
        }
    }
}

/// Save a HexTk `CpuSurface` directly to `save_path` as a PNG and load it as an `ImageAttachment`.
#[cfg(target_os = "linux")]
pub fn save_surface_png(
    surface: &hex_toolkit::surface::CpuSurface,
    save_path: &Path,
) -> Result<CaptureResult, String> {
    ensure_parent_dir(save_path)?;
    let dims = surface.dimensions();
    let (width, height) = (dims.width(), dims.height());
    let pixels = surface.pixels();
    let mut raw = Vec::with_capacity(pixels.len() * 4);
    for p in pixels {
        raw.extend_from_slice(&[p.red, p.green, p.blue, p.alpha]);
    }
    let img = image::RgbaImage::from_raw(width, height, raw)
        .ok_or_else(|| "Surface dimensions did not match RGBA pixel buffer.".to_owned())?;
    img.save_with_format(save_path, image::ImageFormat::Png)
        .map_err(|e| format!("Failed to encode window screenshot PNG: {e}"))?;
    let attachment = ImageAttachment::from_file(save_path)?;
    Ok(CaptureResult {
        path: save_path.to_path_buf(),
        method: "hextk_window_surface",
        width,
        height,
        attachment,
    })
}

/// Capture a screenshot via the XDG Desktop Screenshot Portal (pure-Rust D-Bus on Linux)
/// and optionally crop it to `crop` `[x, y, w, h]` scaled from `screen_size`.
pub fn capture_portal_screenshot(
    save_path: &Path,
    crop: Option<(i32, i32, i32, i32)>,
    screen_size: Option<(i32, i32)>,
) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        ensure_parent_dir(save_path)?;
        capture_xdg_portal_dbus(save_path, crop, screen_size)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (save_path, crop, screen_size);
        Err("XDG Screenshot Portal is only available on Linux.".to_owned())
    }
}

/// Unified screenshot capture across Wayland, XWayland, and X11.
pub fn capture(request: &CaptureRequest) -> Result<CaptureResult, String> {
    ensure_parent_dir(&request.save_path)?;
    let _ = fs::remove_file(&request.save_path);

    let (bounds, screen_size) = request.target.bounds_and_screen();
    let mut errors: Vec<String> = Vec::new();

    #[cfg(target_os = "linux")]
    {
        let on_wayland = crate::wayland_input::is_wayland_session();

        // On Wayland, XDG Screenshot Portal is the primary compositor-sanctioned API.
        if on_wayland {
            match capture_xdg_portal_dbus(&request.save_path, bounds, screen_size) {
                Ok(()) => return load_capture_result(&request.save_path, "xdg_screenshot_portal"),
                Err(e) => errors.push(format!("xdg-portal: {e}")),
            }
        } else if let Some(win_id) = request.target.x11_window_id() {
            // On native X11 with an explicit window ID, direct X11 window capture avoids grabbing
            // unrelated windows or showing portal dialogs.
            if let Some(method) = try_x11_window_cli(&request.save_path, win_id, &mut errors) {
                return load_capture_result(&request.save_path, method);
            }
        }

        // Pure-Rust GNOME Shell D-Bus screenshot (works on X11 GNOME and older Wayland GNOME).
        match capture_gnome_shell_dbus(&request.save_path, &request.target) {
            Ok(()) => return load_capture_result(&request.save_path, "gnome_shell_dbus"),
            Err(e) => errors.push(format!("gnome-shell-dbus: {e}")),
        }

        // Standard Wayland / X11 screenshot CLI fallbacks.
        if let Some(method) = try_cli_fallbacks(&request.save_path, &request.target, on_wayland, &mut errors) {
            return load_capture_result(&request.save_path, method);
        }

        // On non-Wayland sessions, also try XDG Screenshot Portal as a final fallback.
        if !on_wayland {
            match capture_xdg_portal_dbus(&request.save_path, bounds, screen_size) {
                Ok(()) => return load_capture_result(&request.save_path, "xdg_screenshot_portal"),
                Err(e) => errors.push(format!("xdg-portal: {e}")),
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = (bounds, screen_size);
        errors.push("Native desktop capture is handled by the platform UI backend.".to_owned());
    }

    Err(format!(
        "Could not capture screenshot ({})",
        if errors.is_empty() {
            "no capture backend succeeded".to_owned()
        } else {
            errors.join("; ")
        }
    ))
}

fn ensure_parent_dir(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create screenshot directory: {e}"))?;
        }
    }
    Ok(())
}

fn load_capture_result(save_path: &Path, method: &'static str) -> Result<CaptureResult, String> {
    let dims = image::image_dimensions(save_path)
        .map_err(|e| format!("Captured screenshot is not a valid image: {e}"))?;
    let attachment = ImageAttachment::from_file(save_path)?;
    Ok(CaptureResult {
        path: save_path.to_path_buf(),
        method,
        width: dims.0,
        height: dims.1,
        attachment,
    })
}

/// Copy `src_path` to `save_path` as PNG, applying an optional logical-coordinate crop scaled
/// against `screen_size` for HiDPI displays.
fn finalize_image_file(
    src_path: &Path,
    save_path: &Path,
    crop: Option<(i32, i32, i32, i32)>,
    screen_size: Option<(i32, i32)>,
) -> Result<(), String> {
    ensure_parent_dir(save_path)?;
    if let Some((cx, cy, cw, ch)) = crop.filter(|&(_, _, w, h)| w > 0 && h > 0) {
        if let Ok(img) = image::open(src_path) {
            let iw = img.width();
            let ih = img.height();
            let (sx, sy) = match screen_size {
                Some((sw, sh)) if sw > 0 && sh > 0 => (iw as f64 / sw as f64, ih as f64 / sh as f64),
                _ => (1.0, 1.0),
            };
            let x1 = ((cx as f64 * sx).round() as i64).clamp(0, iw.saturating_sub(1) as i64) as u32;
            let y1 = ((cy as f64 * sy).round() as i64).clamp(0, ih.saturating_sub(1) as i64) as u32;
            let x2 = (((cx + cw) as f64 * sx).round() as i64).clamp((x1 + 1) as i64, iw as i64) as u32;
            let y2 = (((cy + ch) as f64 * sy).round() as i64).clamp((y1 + 1) as i64, ih as i64) as u32;
            let cropped = img.crop_imm(x1, y1, x2 - x1, y2 - y1);
            cropped
                .save_with_format(save_path, image::ImageFormat::Png)
                .map_err(|e| format!("Failed to save cropped screenshot: {e}"))?;
            return Ok(());
        }
    }
    if src_path != save_path {
        fs::copy(src_path, save_path)
            .map_err(|e| format!("Failed to copy captured screenshot: {e}"))?;
    }
    Ok(())
}

/// Decode a `file://...` URI (or raw filesystem path) returned by XDG Desktop Portal.
fn percent_decode_file_uri(uri: &str) -> PathBuf {
    let raw = if let Some(rest) = uri.strip_prefix("file://localhost") {
        rest
    } else if let Some(rest) = uri.strip_prefix("file://") {
        rest
    } else {
        uri
    };
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    PathBuf::from(String::from_utf8_lossy(&out).into_owned())
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
fn capture_xdg_portal_dbus(
    save_path: &Path,
    crop: Option<(i32, i32, i32, i32)>,
    screen_size: Option<(i32, i32)>,
) -> Result<(), String> {
    use hex_toolkit::desktop_bus::{BusMessage, BusMessageKind, BusValue, DesktopBusConnection};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    const BUS_NAME: &str = "org.freedesktop.DBus";
    const BUS_PATH: &str = "/org/freedesktop/DBus";
    const PORTAL_NAME: &str = "org.freedesktop.portal.Desktop";
    const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
    const SCREENSHOT_IFACE: &str = "org.freedesktop.portal.Screenshot";
    const REQUEST_IFACE: &str = "org.freedesktop.portal.Request";
    const REQUEST_PREFIX: &str = "/org/freedesktop/portal/desktop/request/";
    const PORTAL_TIMEOUT: Duration = Duration::from_secs(25);
    const SLICE: Duration = Duration::from_millis(200);

    static COUNTER: AtomicU64 = AtomicU64::new(1);

    let mut bus = DesktopBusConnection::connect_session()
        .map_err(|e| format!("session bus unavailable: {e}"))?;
    if bus.get_name_owner(PORTAL_NAME).is_err() {
        let _ = bus.call(
            BUS_NAME,
            BUS_PATH,
            BUS_NAME,
            "StartServiceByName",
            vec![BusValue::String(PORTAL_NAME.to_owned()), BusValue::U32(0)],
        );
    }
    let owner = bus
        .get_name_owner(PORTAL_NAME)
        .map_err(|e| format!("portal service unavailable: {e}"))?;

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let token = format!("umbra_shot_{}_{}_{}", std::process::id(), seq, (nanos as u64));

    bus.add_match(&format!(
        "type='signal',sender='{owner}',interface='{REQUEST_IFACE}',member='Response'"
    ))
    .map_err(|e| format!("failed to watch portal response: {e}"))?;

    let dict = |key: &str, value: BusValue| {
        BusValue::DictEntry(
            Box::new(BusValue::String(key.to_owned())),
            Box::new(BusValue::Variant(Box::new(value))),
        )
    };
    let options = BusValue::Array {
        element_signature: "{sv}".to_owned(),
        values: vec![
            dict("handle_token", BusValue::String(token)),
            dict("modal", BusValue::Bool(false)),
            dict("interactive", BusValue::Bool(false)),
        ],
    };
    let mut call = BusMessage::new(
        BusMessageKind::MethodCall,
        vec![BusValue::String(String::new()), options],
    );
    call.destination = Some(owner.clone());
    call.path = Some(PORTAL_PATH.to_owned());
    call.interface = Some(SCREENSHOT_IFACE.to_owned());
    call.member = Some("Screenshot".to_owned());

    let serial = bus
        .send(call)
        .map_err(|e| format!("failed to send portal Screenshot call: {e}"))?;

    let deadline = Instant::now() + PORTAL_TIMEOUT;
    let mut request_path: Option<String> = None;
    let mut early_responses: Vec<BusMessage> = Vec::new();

    let extract_response = |msg: &BusMessage| -> Result<(u32, Option<String>), String> {
        let Some(BusValue::U32(code)) = msg.body.first() else {
            return Err("malformed portal Response code".to_owned());
        };
        let mut uri = None;
        if let Some(BusValue::Array { values, .. }) = msg.body.get(1) {
            for entry in values {
                if let BusValue::DictEntry(k, v) = entry {
                    if let (BusValue::String(key), BusValue::Variant(inner)) =
                        (k.as_ref(), v.as_ref())
                    {
                        if key == "uri" {
                            if let BusValue::String(val) = inner.as_ref() {
                                uri = Some(val.clone());
                            }
                        }
                    }
                }
            }
        }
        Ok((*code, uri))
    };

    let (code, uri) = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("timed out waiting for XDG Screenshot Portal response".to_owned());
        }
        let Some(msg) = bus
            .receive(SLICE.min(remaining))
            .map_err(|e| format!("D-Bus receive failed: {e}"))?
        else {
            continue;
        };

        if matches!(msg.kind, BusMessageKind::MethodReturn | BusMessageKind::Error)
            && msg.reply_serial == Some(serial)
        {
            if msg.kind == BusMessageKind::Error {
                return Err(format!(
                    "portal call error: {}",
                    msg.error_name.as_deref().unwrap_or("unknown")
                ));
            }
            let Some(BusValue::ObjectPath(path)) = msg.body.first() else {
                return Err("portal Screenshot did not return a request path".to_owned());
            };
            if !path.starts_with(REQUEST_PREFIX) {
                return Err(format!("unexpected portal request path: {path}"));
            }
            if let Some(early) = early_responses
                .iter()
                .find(|m| m.path.as_deref() == Some(path.as_str()))
            {
                break extract_response(early)?;
            }
            request_path = Some(path.clone());
        } else if msg.kind == BusMessageKind::Signal
            && msg.sender.as_deref() == Some(owner.as_str())
            && msg.interface.as_deref() == Some(REQUEST_IFACE)
            && msg.member.as_deref() == Some("Response")
        {
            match request_path.as_deref() {
                Some(path) if msg.path.as_deref() == Some(path) => break extract_response(&msg)?,
                None => early_responses.push(msg),
                _ => {}
            }
        }
    };

    if code != 0 {
        return Err(format!("portal denied or cancelled (code={code})"));
    }
    let uri = uri.ok_or_else(|| "portal returned no image URI".to_owned())?;
    let src_path = percent_decode_file_uri(&uri);
    if !src_path.is_file() {
        return Err(format!(
            "portal screenshot file not found: {}",
            src_path.display()
        ));
    }
    finalize_image_file(&src_path, save_path, crop, screen_size)?;
    if fs::canonicalize(&src_path).ok() != fs::canonicalize(save_path).ok() {
        let _ = fs::remove_file(&src_path);
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn capture_gnome_shell_dbus(save_path: &Path, target: &CaptureTarget) -> Result<(), String> {
    use hex_toolkit::desktop_bus::{BusMessageKind, BusValue, DesktopBusConnection};

    const DEST: &str = "org.gnome.Shell.Screenshot";
    const PATH: &str = "/org/gnome/Shell/Screenshot";

    let mut bus = DesktopBusConnection::connect_session()
        .map_err(|e| format!("session bus unavailable: {e}"))?;
    let path_str = save_path.to_string_lossy().into_owned();
    let (bounds, _) = target.bounds_and_screen();

    let reply = if let Some((x, y, w, h)) = bounds.filter(|&(_, _, w, h)| w > 0 && h > 0) {
        bus.call(
            DEST,
            PATH,
            DEST,
            "ScreenshotArea",
            vec![
                BusValue::I32(x),
                BusValue::I32(y),
                BusValue::I32(w),
                BusValue::I32(h),
                BusValue::Bool(false),
                BusValue::String(path_str),
            ],
        )
    } else if target.is_window() {
        bus.call(
            DEST,
            PATH,
            DEST,
            "ScreenshotWindow",
            vec![
                BusValue::Bool(true),
                BusValue::Bool(false),
                BusValue::Bool(false),
                BusValue::String(path_str),
            ],
        )
    } else {
        bus.call(
            DEST,
            PATH,
            DEST,
            "Screenshot",
            vec![
                BusValue::Bool(false),
                BusValue::Bool(false),
                BusValue::String(path_str),
            ],
        )
    }
    .map_err(|e| format!("D-Bus call failed: {e}"))?;

    if reply.kind == BusMessageKind::Error {
        return Err(reply
            .error_name
            .unwrap_or_else(|| "GNOME Shell screenshot rejected".to_owned()));
    }
    if matches!(reply.body.first(), Some(BusValue::Bool(false))) {
        return Err("GNOME Shell screenshot returned false".to_owned());
    }
    if !save_path.is_file() {
        return Err("GNOME Shell screenshot produced no file".to_owned());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn run_cli_capture(cmd: &str, args: &[String], save_path: &Path) -> Result<(), String> {
    let _ = fs::remove_file(save_path);
    let status = Command::new(cmd)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("{cmd}: {e}"))?;
    if !status.success() {
        return Err(format!("{cmd} exited with {status}"));
    }
    if !save_path.is_file() {
        return Err(format!("{cmd} produced no file"));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn try_x11_window_cli(
    save_path: &Path,
    win_id: u32,
    errors: &mut Vec<String>,
) -> Option<&'static str> {
    let path_str = save_path.to_string_lossy().into_owned();
    let id_str = win_id.to_string();

    if run_cli_capture(
        "import",
        &["-window".into(), id_str.clone(), path_str.clone()],
        save_path,
    )
    .is_ok()
    {
        return Some("import_window");
    }

    if let Ok(display) = std::env::var("DISPLAY") {
        let ff_args = vec![
            "-loglevel".into(),
            "error".into(),
            "-y".into(),
            "-f".into(),
            "x11grab".into(),
            "-window_id".into(),
            id_str,
            "-i".into(),
            display,
            "-frames:v".into(),
            "1".into(),
            path_str,
        ];
        match run_cli_capture("ffmpeg", &ff_args, save_path) {
            Ok(()) => return Some("ffmpeg_x11grab_window"),
            Err(e) => errors.push(e),
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn try_cli_fallbacks(
    save_path: &Path,
    target: &CaptureTarget,
    on_wayland: bool,
    errors: &mut Vec<String>,
) -> Option<&'static str> {
    let path_str = save_path.to_string_lossy().into_owned();
    let (bounds, screen_size) = target.bounds_and_screen();
    let active_window = target.is_window();

    // (method_name, command, args, already_cropped_to_bounds)
    let mut candidates: Vec<(&'static str, &str, Vec<String>, bool)> = Vec::new();

    if on_wayland {
        if let Some((x, y, w, h)) = bounds.filter(|&(_, _, w, h)| w > 0 && h > 0) {
            candidates.push((
                "grim_region",
                "grim",
                vec!["-g".into(), format!("{x},{y} {w}x{h}"), path_str.clone()],
                true,
            ));
        }
        candidates.push(("grim", "grim", vec![path_str.clone()], false));
        candidates.push((
            "spectacle",
            "spectacle",
            if active_window && bounds.is_none() {
                vec!["-a".into(), "-b".into(), "-n".into(), "-o".into(), path_str.clone()]
            } else {
                vec!["-f".into(), "-b".into(), "-n".into(), "-o".into(), path_str.clone()]
            },
            active_window && bounds.is_none(),
        ));
    }

    if let Some((x, y, w, h)) = bounds.filter(|&(_, _, w, h)| w > 0 && h > 0) {
        candidates.push((
            "import_region",
            "import",
            vec![
                "-window".into(),
                "root".into(),
                "-crop".into(),
                format!("{w}x{h}+{x}+{y}"),
                "+repage".into(),
                path_str.clone(),
            ],
            true,
        ));
    }

    candidates.push((
        "gnome_screenshot",
        "gnome-screenshot",
        if active_window && bounds.is_none() {
            vec!["-w".into(), "-f".into(), path_str.clone()]
        } else {
            vec!["-f".into(), path_str.clone()]
        },
        active_window && bounds.is_none(),
    ));

    candidates.push((
        "scrot",
        "scrot",
        if active_window && bounds.is_none() {
            vec!["-u".into(), path_str.clone()]
        } else {
            vec![path_str.clone()]
        },
        active_window && bounds.is_none(),
    ));

    candidates.push((
        "import_root",
        "import",
        vec!["-window".into(), "root".into(), path_str.clone()],
        false,
    ));

    if let Ok(display) = std::env::var("DISPLAY") {
        let mut ff_args = vec![
            "-loglevel".into(),
            "error".into(),
            "-y".into(),
            "-f".into(),
            "x11grab".into(),
        ];
        let mut already_cropped = false;
        if let Some(win_id) = target.x11_window_id() {
            ff_args.push("-window_id".into());
            ff_args.push(win_id.to_string());
            already_cropped = true;
        }
        ff_args.extend(["-i".into(), display, "-frames:v".into(), "1".into(), path_str]);
        candidates.push(("ffmpeg_x11grab", "ffmpeg", ff_args, already_cropped));
    }

    for (method, cmd, args, already_cropped) in candidates {
        match run_cli_capture(cmd, &args, save_path) {
            Ok(()) => {
                if !already_cropped && bounds.is_some() {
                    if let Err(e) = finalize_image_file(save_path, save_path, bounds, screen_size) {
                        errors.push(format!("{method} crop: {e}"));
                        continue;
                    }
                }
                return Some(method);
            }
            Err(e) => errors.push(e),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_decodes_portal_file_uris() {
        assert_eq!(
            percent_decode_file_uri("file:///home/user/Pictures/My%20Shot%20%C3%A9.png"),
            PathBuf::from("/home/user/Pictures/My Shot é.png")
        );
        assert_eq!(
            percent_decode_file_uri("file://localhost/tmp/test%2B1.png"),
            PathBuf::from("/tmp/test+1.png")
        );
        assert_eq!(
            percent_decode_file_uri("/tmp/plain.png"),
            PathBuf::from("/tmp/plain.png")
        );
    }

    #[test]
    fn finalize_image_file_crops_with_hidpi_scaling() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("full.png");
        let dst = dir.path().join("nested").join("crop.png");

        // 2x HiDPI 400x200 capture representing a 200x100 logical screen.
        let mut img = image::RgbaImage::from_pixel(400, 200, image::Rgba([10, 20, 30, 255]));
        for y in 40..120 {
            for x in 100..260 {
                img.put_pixel(x, y, image::Rgba([200, 100, 50, 255]));
            }
        }
        img.save(&src).unwrap();

        // Logical crop (50, 20, 80, 40) -> physical (100..260, 40..120) = 160x80.
        finalize_image_file(&src, &dst, Some((50, 20, 80, 40)), Some((200, 100))).unwrap();
        let cropped = image::open(&dst).unwrap().to_rgba8();
        assert_eq!(cropped.dimensions(), (160, 80));
        assert_eq!(*cropped.get_pixel(0, 0), image::Rgba([200, 100, 50, 255]));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn save_surface_png_round_trips_hextk_cpu_surface() {
        use hex_toolkit::geometry::PixelDimensions;
        use hex_toolkit::surface::{CpuSurface, RgbaPixel};

        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("shots").join("window.png");
        let surface = CpuSurface::new(
            PixelDimensions::new(64, 32).unwrap(),
            RgbaPixel::new(12, 34, 56, 255),
        )
        .unwrap();

        let res = save_surface_png(&surface, &dst).unwrap();
        assert_eq!(res.method, "hextk_window_surface");
        assert_eq!((res.width, res.height), (64, 32));
        assert!(dst.is_file());
        let decoded = image::open(&dst).unwrap().to_rgba8();
        assert_eq!(decoded.dimensions(), (64, 32));
        assert_eq!(*decoded.get_pixel(10, 10), image::Rgba([12, 34, 56, 255]));
    }

    #[test]
    fn screenshot_dir_uses_volatile_storage_and_prunes_oldest() {
        let dir = screenshot_dir();
        assert!(
            dir.ends_with("umbra-screenshots"),
            "unexpected screenshot dir: {}",
            dir.display()
        );
        #[cfg(target_os = "linux")]
        {
            let s = dir.to_string_lossy();
            assert!(
                s.starts_with("/run/") || s.starts_with("/dev/shm/") || s.starts_with("/tmp/"),
                "expected RAM/tmpfs or temp dir, got {s}"
            );
        }

        let tmp = tempfile::tempdir().unwrap();
        for i in 0..5 {
            fs::write(tmp.path().join(format!("shot_{i}.png")), b"png").unwrap();
            std::thread::sleep(std::time::Duration::from_millis(12));
        }
        prune_old_screenshots(tmp.path(), 2);
        let mut remaining: Vec<String> = fs::read_dir(tmp.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        remaining.sort();
        assert_eq!(remaining, vec!["shot_3.png", "shot_4.png"]);

        prune_old_screenshots(tmp.path(), 0);
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);
    }
}
