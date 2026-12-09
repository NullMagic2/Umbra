use crate::session;
use crate::settings::ToolExecutionMode;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_IMAGE_BYTES: usize = 12 * 1024 * 1024;
const MAX_COMMAND_OUTPUT_CHARS: usize = 12_000;
const MAX_READ_FILE_CHARS: usize = 16_000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImageAttachment {
    pub label: String,
    pub mime: String,
    pub data_url: String,
}

impl ImageAttachment {
    pub fn from_bytes(label: impl Into<String>, mime: &str, bytes: &[u8]) -> Result<Self, String> {
        if bytes.is_empty() {
            return Err("Image data is empty.".into());
        }
        if bytes.len() > MAX_IMAGE_BYTES {
            return Err(format!(
                "Image exceeds maximum size ({} MB).",
                MAX_IMAGE_BYTES / (1024 * 1024)
            ));
        }
        let encoded = base64_encode(bytes);
        Ok(Self {
            label: label.into(),
            mime: mime.to_owned(),
            data_url: format!("data:{mime};base64,{encoded}"),
        })
    }

    pub fn from_file(path: &Path) -> Result<Self, String> {
        let bytes = fs::read(path).map_err(|e| format!("Failed to read image: {e}"))?;
        let mime = detect_image_mime(path, &bytes)
            .ok_or_else(|| "Unsupported image format (use PNG, JPEG, WebP, GIF, or BMP).".to_owned())?;
        let label = path
            .file_name()
            .and_then(|v| v.to_str())
            .unwrap_or("image")
            .to_owned();
        Self::from_bytes(label, mime, &bytes)
    }

    pub fn from_rgba(label: impl Into<String>, rgba: &[u8], width: u32, height: u32) -> Result<Self, String> {
        let (scaled, w, h) = downscale_if_large(rgba, width, height, 1600);
        let png = encode_rgba_png(&scaled, w, h)?;
        Self::from_bytes(label, "image/png", &png)
    }
}

pub fn is_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|ext| matches!(ext.to_ascii_lowercase().as_str(), "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp"))
        .unwrap_or(false)
}

fn detect_image_mime(path: &Path, bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("image/jpeg");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.starts_with(b"BM") {
        return Some("image/bmp");
    }
    match path.extension().and_then(|e| e.to_str())?.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        "bmp" => Some("image/bmp"),
        _ => None,
    }
}

pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((triple >> 6) & 0x3F) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(triple & 0x3F) as usize] as char } else { '=' });
    }
    out
}

fn downscale_if_large(rgba: &[u8], width: u32, height: u32, max_width: u32) -> (Vec<u8>, u32, u32) {
    if width <= max_width || width < 2 || height < 2 {
        return (rgba.to_vec(), width, height);
    }
    let scale = width.div_ceil(max_width).max(2);
    let new_w = (width / scale).max(1);
    let new_h = (height / scale).max(1);
    let mut out = vec![0u8; (new_w * new_h * 4) as usize];
    for y in 0..new_h {
        for x in 0..new_w {
            let src = ((y * scale * width + x * scale) * 4) as usize;
            let dst = ((y * new_w + x) * 4) as usize;
            if src + 4 <= rgba.len() {
                out[dst..dst + 4].copy_from_slice(&rgba[src..src + 4]);
            }
        }
    }
    (out, new_w, new_h)
}

/// Encodes raw RGBA pixels into a valid PNG byte stream with zero external dependencies.
pub fn encode_rgba_png(rgba: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
    let expected = (width as usize).saturating_mul(height as usize).saturating_mul(4);
    if width == 0 || height == 0 || rgba.len() < expected {
        return Err("Invalid RGBA dimensions for PNG encoding.".into());
    }

    let row_bytes = (width as usize) * 4;
    let mut raw = Vec::with_capacity((row_bytes + 1) * (height as usize));
    for y in 0..height as usize {
        raw.push(0u8); // Filter type 0 (None)
        let start = y * row_bytes;
        raw.extend_from_slice(&rgba[start..start + row_bytes]);
    }

    // Wrap raw scanlines in valid uncompressed zlib (DEFLATE stored blocks).
    let mut zlib = Vec::with_capacity(raw.len() + (raw.len() / 65535 + 1) * 5 + 6);
    zlib.push(0x78);
    zlib.push(0x01);
    let mut offset = 0usize;
    while offset < raw.len() {
        let len = (raw.len() - offset).min(65535);
        let is_last = offset + len >= raw.len();
        zlib.push(if is_last { 0x01 } else { 0x00 });
        let len16 = len as u16;
        let nlen16 = !len16;
        zlib.extend_from_slice(&len16.to_le_bytes());
        zlib.extend_from_slice(&nlen16.to_le_bytes());
        zlib.extend_from_slice(&raw[offset..offset + len]);
        offset += len;
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut png = Vec::with_capacity(zlib.len() + 64);
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // 8-bit depth
    ihdr[9] = 6; // RGBA color type
    write_png_chunk(&mut png, b"IHDR", &ihdr);
    write_png_chunk(&mut png, b"IDAT", &zlib);
    write_png_chunk(&mut png, b"IEND", &[]);
    Ok(png)
}

fn write_png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32(kind, data);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn adler32(data: &[u8]) -> u32 {
    const MOD: u32 = 65521;
    let mut s1 = 1u32;
    let mut s2 = 0u32;
    for &b in data {
        s1 = (s1 + b as u32) % MOD;
        s2 = (s2 + s1) % MOD;
    }
    (s2 << 16) | s1
}

fn crc32(prefix: &[u8], data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in prefix.iter().chain(data.iter()) {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if (crc & 1) != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

#[derive(Debug, Clone)]
pub enum AppToolRequest {
    /// Request project-scoped permission for a directory or a file write.
    AuthorizePath { path: PathBuf, directory: bool, reason: String },
    OpenCodeFile { path: PathBuf },
    QueryCodeGraph { name: String, args: Value },
    ConfirmDelete { path: PathBuf, permanent: bool },
    GetState,
    OpenFile { path: String },
    NewTab,
    SwitchTab { index: usize },
    SetText { text: String },
    GetText { start_line: Option<usize>, end_line: Option<usize> },
    SaveFile,
    SetTheme { theme: String },
    TogglePanel { panel: String },
    ResizeWindow { width: i32, height: i32 },
    FindText { needle: String },
    ScreenshotWindow { save_path: PathBuf },
    ScreenshotScreen { save_path: PathBuf },
    /// Replace lines `start_line..=end_line` of a module/file in the editor with `code`
    /// (`end_line == start_line - 1` inserts before `start_line`).
    EditModule { module: String, start_line: usize, end_line: usize, code: String },
    /// Resolve a build target (module name, path, or the project when empty) and, when `save`,
    /// save open tabs with unsaved changes under it. Answers JSON
    /// `{"target": path, "project_root": path|null, "saved": [paths]}`.
    PrepareBuild { target: Option<String>, save: bool },
    /// Return the live editor buffer if `path` is currently open in a tab. Answers JSON
    /// `{"open": true, "path": path, "unsaved": bool, "content": text}` or `{"open": false}`.
    ReadOpenFile { path: String },
    /// Sync any matching open editor tab with `content` that was just written to `path` on disk.
    /// Answers JSON `{"synced": bool}`.
    SyncWrittenFile { path: String, content: String },
}

/// Arguments of an `edit_module` call, checked and turned into a line splice:
/// (module, start_line, end_line, code), where `end_line == start_line - 1` means an insert
/// and empty `code` means a delete.
pub fn edit_module_args(args: &Value) -> Result<(String, usize, usize, String), String> {
    let module = args
        .get("module")
        .or_else(|| args.get("module_name"))
        .or_else(|| args.get("path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("edit_module requires 'module' (a CodeGraph module name or a file path).")?;
    let num = |k: &str| -> Option<i64> {
        match args.get(k)? {
            Value::Number(n) => n.as_i64(),
            Value::String(s) => s.trim().parse().ok(),
            _ => None,
        }
    };
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .map(|a| a.trim().to_ascii_lowercase())
        .ok_or("edit_module requires 'action': \"insert\", \"replace\" or \"delete\".")?;
    let start = num("start_line").filter(|v| *v >= 1).ok_or("edit_module requires 'start_line' (1-based).")? as usize;
    let code = args.get("code").and_then(Value::as_str);
    let end = || -> Result<usize, String> {
        let end = num("end_line").ok_or(format!("edit_module '{action}' requires 'end_line' (1-based, inclusive)."))?;
        if end < start as i64 {
            return Err("end_line must be >= start_line.".into());
        }
        Ok(end as usize)
    };
    match action.as_str() {
        "insert" => {
            let code = code.filter(|c| !c.is_empty()).ok_or("edit_module 'insert' requires non-empty 'code'.")?;
            Ok((module.to_owned(), start, start - 1, code.to_owned()))
        }
        "replace" => {
            let code = code
                .filter(|c| !c.is_empty())
                .ok_or("edit_module 'replace' requires non-empty 'code'; use action \"delete\" to remove lines.")?;
            Ok((module.to_owned(), start, end()?, code.to_owned()))
        }
        "delete" => Ok((module.to_owned(), start, end()?, String::new())),
        other => Err(format!("unknown edit_module action '{other}'; use \"insert\", \"replace\" or \"delete\".")),
    }
}

#[derive(Debug, Clone)]
pub struct ToolOutput {
    pub content: String,
    pub attached_image: Option<ImageAttachment>,
}

/// Per-request directory handles. The model selects an observed directory instead of
/// reproducing a filesystem path (which is especially error-prone with spaces/accents).
pub struct ToolDirectories {
    paths: Vec<PathBuf>,
}

impl ToolDirectories {
    pub fn new(default_cwd: Option<&Path>, roots: &[PathBuf], approved: &[PathBuf]) -> Self {
        let mut directories = Self { paths: Vec::new() };
        if let Some(root) = default_cwd.map(Path::to_path_buf).or_else(|| std::env::current_dir().ok()) {
            directories.register(&root);
        }
        for root in roots.iter().chain(approved) { directories.register(root); }
        directories
    }

    fn register(&mut self, path: &Path) -> String {
        let path = crate::directory_access::normalize(path)
            .unwrap_or_else(|_| std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()));
        let index = match self.paths.iter().position(|known| known == &path) {
            Some(index) => index,
            None => { self.paths.push(path); self.paths.len() - 1 }
        };
        if index == 0 { "project".into() } else { format!("dir_{index}") }
    }

    pub fn catalog(&self) -> Vec<Value> {
        self.paths.iter().enumerate().map(|(index, path)| json!({
            "directory_id": if index == 0 { "project".into() } else { format!("dir_{index}") },
            "path": path,
        })).collect()
    }

    fn command_args(&self, args: &Value, default_cwd: Option<&Path>) -> Result<Value, ToolOutput> {
        if !args.is_object() || args.get("directory_id").is_some_and(|v| !v.is_string())
            || args.get("cwd").is_some_and(|v| !v.is_string()) {
            return Err(ToolOutput::text(json!({"ok": false, "executed": false,
                "status": "invalid_directory", "error": "Command arguments must be an object with a string directory_id, if supplied."}).to_string()));
        }
        let directory_id = args.get("directory_id").and_then(Value::as_str).unwrap_or("project");
        let selected = self.catalog().into_iter().find(|entry| entry["directory_id"] == directory_id)
            .and_then(|entry| entry["path"].as_str().map(PathBuf::from));
        let legacy = args.get("cwd").and_then(Value::as_str).filter(|s| !s.is_empty());
        let selected = if let Some(raw) = legacy {
            let path = resolve_tool_path(raw, default_cwd);
            let normalized = crate::directory_access::normalize(&path).ok();
            self.paths.iter().find(|known| normalized.as_ref() == Some(*known)).cloned()
        } else { selected };
        let Some(selected) = selected else {
            return Err(ToolOutput::text(json!({
                "ok": false, "executed": false, "status": "invalid_directory",
                "error": "Unknown command directory. Do not retype or guess filesystem paths. Omit directory_id to use the opened project, or copy an ID returned by list_directory or request_directory_access.",
                "summary": "Command not run: select a known directory_id; the opened project is 'project'.",
                "known_directories": self.catalog(),
                "retry": {"command": args.get("command"), "directory_id": "project", "timeout_secs": args.get("timeout_secs").unwrap_or(&json!(30))},
            }).to_string()));
        };
        if legacy.is_some() && args.get("directory_id").is_some() {
            return Err(ToolOutput::text(json!({"ok": false, "executed": false,
                "status": "invalid_directory", "error": "Use directory_id only; do not supply both cwd and directory_id."}).to_string()));
        }
        let mut prepared = args.clone();
        prepared["cwd"] = json!(selected);
        if let Some(object) = prepared.as_object_mut() { object.remove("directory_id"); }
        Ok(prepared)
    }

    fn listing_args(&self, args: &Value) -> Result<Value, ToolOutput> {
        let mut prepared = args.clone();
        if !args.is_object() {
            return Err(ToolOutput::text(json!({"ok": false, "error": "Directory-listing arguments must be an object."}).to_string()));
        }
        if let Some(value) = args.get("directory_id") {
            let selected = value.as_str().and_then(|id| {
                if id == "project" { self.paths.first() } else {
                    id.strip_prefix("dir_").and_then(|index| index.parse::<usize>().ok())
                        .filter(|index| *index > 0).and_then(|index| self.paths.get(index))
                }
            });
            if args.get("path").is_some() || selected.is_none() {
                return Err(ToolOutput::text(json!({"ok": false, "status": "invalid_directory",
                    "error": "Use one known directory_id, without a path. Omit both to list the opened project.",
                    "known_directories": self.catalog()}).to_string()));
            }
            prepared["path"] = json!(selected.unwrap());
            prepared.as_object_mut().unwrap().remove("directory_id");
        } else if args.get("path").is_none() {
            prepared["path"] = json!(".");
        }
        Ok(prepared)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn execute(
        &mut self, name: &str, args: &Value, mode: ToolExecutionMode, default_cwd: Option<&Path>,
        cancel: &AtomicBool, on_progress: &mut dyn FnMut(String), approve: &mut dyn FnMut(&str, &Value) -> bool,
        app_bridge: &mut dyn FnMut(AppToolRequest) -> Result<ToolOutput, String>,
    ) -> ToolOutput {
        if cancel.load(Ordering::Relaxed) || mode == ToolExecutionMode::Off {
            return execute_computer_tool(name, args, mode, default_cwd, cancel, on_progress, approve, app_bridge);
        }
        let prepared = if name == "run_command" {
            match self.command_args(args, default_cwd) { Ok(args) => args, Err(out) => return out }
        } else if name == "list_directory" || (matches!(name, "create_archive" | "delete_path") && args.get("directory_id").is_some()) {
            match self.listing_args(args) { Ok(args) => args, Err(out) => return out }
        } else { args.clone() };
        let mut out = execute_computer_tool(name, &prepared, mode, default_cwd, cancel, on_progress, approve, app_bridge);
        if let Ok(mut value) = serde_json::from_str::<Value>(&out.content) {
            if name == "run_command" {
                if let Some(cwd) = value.get("cwd").and_then(Value::as_str).map(PathBuf::from) {
                    value["directory_id"] = json!(self.register(&cwd));
                }
            } else if (name == "list_directory" && value["ok"] == true)
                || (name == "request_directory_access" && value["allowed"] == true) {
                if let Some(path) = value["path"].as_str().map(PathBuf::from) {
                    value["directory_id"] = json!(self.register(&path));
                    if let Some(names) = value["dirs"].as_array() {
                        let subdirectories: Vec<Value> = names.iter().filter_map(Value::as_str).map(|name| {
                            let child = path.join(name);
                            json!({"name": name, "path": child, "directory_id": self.register(&child)})
                        }).collect();
                        value["subdirectories"] = json!(subdirectories);
                    }
                }
            }
            if let Some(directory) = value["listed_directory"].as_str().map(PathBuf::from) {
                value["directory_id"] = json!(self.register(&directory));
                let subdirectories: Vec<Value> = value["directory_entries"].as_array().into_iter().flatten()
                    .filter(|entry| entry["kind"] == "directory").filter_map(|entry| {
                        let path = PathBuf::from(entry["path"].as_str()?);
                        Some(json!({"name": entry["name"], "path": path, "directory_id": self.register(&path)}))
                    }).collect();
                value["subdirectories"] = json!(subdirectories);
            }
            out.content = value.to_string();
        }
        out
    }
}

impl ToolOutput {
    pub fn text(content: impl Into<String>) -> Self {
        Self { content: content.into(), attached_image: None }
    }
}

pub fn is_computer_tool(name: &str) -> bool {
    matches!(
        name,
        "request_directory_access" | "run_command" | "read_file" | "write_file" | "list_directory" | "inspect_archive" | "extract_archive" | "create_archive" | "delete_path" | "take_screenshot" | "control_app" | "edit_module"
    ) || crate::devtools::is_devtool(name)
        || crate::web::is_web_tool(name)
        || crate::gui_app::is_gui_tool(name)
}

/// The computer tools the permissions allow.
pub fn computer_tool_definitions(perms: &crate::settings::ToolPermissions) -> Vec<Value> {
    let mut defs = base_computer_tool_definitions();
    defs.extend(crate::archive_tools::tool_definitions());
    defs.extend(crate::devtools::tool_definitions());
    defs.extend(crate::web::tool_definitions());
    defs.extend(crate::gui_app::tool_definitions());
    defs.retain(|d| d["function"]["name"].as_str().is_some_and(|n| perms.allows(n)));
    defs
}

fn base_computer_tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "type": "function",
            "function": {
                "name": "request_directory_access",
                "description": "Ask the user to allow editing another directory and its subdirectories for this task, or remember the approval for the current project. Call before using any tool to modify files outside opened project folders or already approved directories. A denial must be respected.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "Exact directory path. Relative paths use the editor working_directory."},
                        "reason": {"type": "string", "description": "Explain why this directory is needed and what will be changed."}
                    },
                    "required": ["path", "reason"], "additionalProperties": false
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "run_command",
                "description": "Run a shell command in the opened project by default. For project tests use command 'cargo test' without a directory argument. To work elsewhere, use a directory_id returned by list_directory or request_directory_access. Do not invent a cwd path. Spaces in the selected directory are handled by Umbra.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "command": { "type": "string", "description": "Shell command to run." },
                        "directory_id": {"type": "string", "description": "Omit for the opened project, or use 'project'. Other IDs must come from the known_directories catalog, list_directory, or request_directory_access. This is an ID, not a filesystem path."},
                        "timeout_secs": { "type": "integer", "description": "Timeout in seconds (default 30, max 120)." },
                        "write_directories": {"type": "array", "items": {"type": "string"}, "description": "Declare any additional directories the command will modify, including absolute paths outside cwd. Umbra requests approval for each unapproved directory. Directory grants do not replace the tool execution mode."}
                    },
                    "required": ["command"],
                    "additionalProperties": false
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "Read part of a text file using 1-based start_line and end_line (up to 120 lines and 16 KB per call). Follow next_start_line when truncated; do not repeat the same prefix. For a supported code file without a range, return a CodeGraph outline, then use codegraph_symbol_source for needed symbols. Copy paths from observed listings; archives use inspect_archive.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Exact observed file path, including extension." },
                        "start_line": { "type": "integer", "description": "1-based start line." },
                        "end_line": { "type": "integer", "description": "1-based inclusive end line." }
                    },
                    "required": ["path"],
                    "additionalProperties": false
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "write_file",
                "description": "Write or overwrite a text file on the user's computer.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "content": { "type": "string" }
                    },
                    "required": ["path", "content"],
                    "additionalProperties": false
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "list_directory",
                "description": "List the opened project by omitting all arguments. To list a discovered subdirectory, copy its directory_id from a previous listing instead of retyping its name or path. The listing provides verified file choices for numbered reads. A path may also be used for new directory discovery; relative paths use the opened project.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "directory_id": {"type": "string", "description": "Known directory ID from a previous listing, or 'project'. Do not supply both directory_id and path."}
                    },
                    "required": [],
                    "additionalProperties": false
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "take_screenshot",
                "description": "Take a photo/screenshot of the Umbra application window, the desktop screen, or the webcam, save it as PNG, and attach it for visual inspection if the model supports vision.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "target": {
                            "type": "string",
                            "enum": ["umbra", "screen", "camera"],
                            "description": "What to capture: 'umbra' (the editor window), 'screen' (full desktop), or 'camera' (webcam photo)."
                        },
                        "filename": { "type": "string", "description": "Optional filename (saved inside Umbra's screenshots folder)." }
                    },
                    "additionalProperties": false
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "edit_module",
                "description": "Change code in a project file. The edit is applied in Umbra's editor and saved to disk; the result reports `saved`. \
action \"insert\": put `code` before start_line (use the last line + 1 to append). \
action \"replace\": replace lines start_line..end_line (1-based, inclusive) with `code`. \
action \"delete\": remove lines start_line..end_line. \
Look up the current lines first so the numbers are exact. Prefer this over write_file for changes to project code. \
The result shows the edited lines. Live CodeGraph queries refresh edited files; obtain a new outline if symbol IDs have changed.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["insert", "replace", "delete"] },
                        "module": { "type": "string", "description": "CodeGraph module name or file path." },
                        "start_line": { "type": "integer", "description": "1-based line: where to insert before, or the first line to replace/delete." },
                        "end_line": { "type": "integer", "description": "Last line to replace/delete (inclusive). Not used for insert." },
                        "code": { "type": "string", "description": "The new code, with its indentation. Not used for delete." }
                    },
                    "required": ["action", "module", "start_line"],
                    "additionalProperties": false
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "control_app",
                "description": "Control and test the running Umbra Code Editor UI directly: inspect state, open/create/switch tabs, read/set editor text, save, change theme, toggle panels, resize window, or run find.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": [
                                "get_state", "open_file", "new_tab", "switch_tab",
                                "set_text", "get_text", "save_file", "set_theme",
                                "toggle_panel", "resize_window", "find_text"
                            ]
                        },
                        "path": { "type": "string", "description": "File path for open_file." },
                        "index": { "type": "integer", "description": "0-based tab index for switch_tab." },
                        "text": { "type": "string", "description": "Replacement text for set_text." },
                        "start_line": { "type": "integer", "description": "1-based start line for get_text." },
                        "end_line": { "type": "integer", "description": "1-based end line for get_text." },
                        "theme": { "type": "string", "description": "Theme name (or 'Default') for set_theme." },
                        "panel": { "type": "string", "enum": ["project", "agent", "line_numbers"], "description": "Panel to toggle for toggle_panel." },
                        "width": { "type": "integer", "description": "Window width for resize_window." },
                        "height": { "type": "integer", "description": "Window height for resize_window." },
                        "needle": { "type": "string", "description": "Search text for find_text." }
                    },
                    "required": ["action"],
                    "additionalProperties": false
                }
            }
        }),
    ]
}

#[allow(clippy::too_many_arguments)]
pub fn execute_computer_tool(
    name: &str,
    args: &Value,
    mode: ToolExecutionMode,
    default_cwd: Option<&Path>,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(String),
    approve: &mut dyn FnMut(&str, &Value) -> bool,
    app_bridge: &mut dyn FnMut(AppToolRequest) -> Result<ToolOutput, String>,
) -> ToolOutput {
    if cancel.load(Ordering::Relaxed) {
        return ToolOutput::text(
            json!({"ok": false, "status": "cancelled", "cancelled": true, "message": "Tool execution was cancelled by the user."}).to_string(),
        );
    }

    if mode == ToolExecutionMode::Off {
        return ToolOutput::text(
            json!({"error": "Computer tools are disabled. Switch Tools mode to Manual (Ask) or Automatic."}).to_string(),
        );
    }

    if mode == ToolExecutionMode::Manual && name != "request_directory_access" && !approve(name, args) {
        return ToolOutput::text(
            json!({"status": "denied", "message": "User denied permission for this tool call."}).to_string(),
        );
    }

    if cancel.load(Ordering::Relaxed) {
        return ToolOutput::text(
            json!({"ok": false, "status": "cancelled", "cancelled": true, "message": "Tool execution was cancelled by the user."}).to_string(),
        );
    }

    match name {
        "request_directory_access" => {
            let Some(path) = args.get("path").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) else {
                return ToolOutput::text(json!({"ok": false, "error": "A non-empty directory path is required."}).to_string());
            };
            let Some(reason) = args.get("reason").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) else {
                return ToolOutput::text(json!({"ok": false, "error": "Explain why directory access is needed."}).to_string());
            };
            match app_bridge(AppToolRequest::AuthorizePath {
                path: resolve_tool_path(path, default_cwd), directory: true, reason: reason.to_owned(),
            }) {
                Ok(out) => out,
                Err(e) => ToolOutput::text(json!({"ok": false, "error": e}).to_string()),
            }
        }
        "run_command" => run_command_tool(args, default_cwd, cancel, on_progress, app_bridge),
        "read_file" => read_file_tool(args, default_cwd, app_bridge),
        "inspect_archive" | "extract_archive" | "create_archive" | "delete_path" => crate::archive_tools::execute(name, args, default_cwd, cancel, app_bridge),
        "write_file" => write_file_tool(args, default_cwd, app_bridge),
        "list_directory" => list_directory_tool(args, default_cwd),
        "take_screenshot" => take_screenshot_tool(args, app_bridge),
        "control_app" => control_app_tool(args, app_bridge),
        "gui_app" => crate::gui_app::execute(args, default_cwd, cancel, on_progress, app_bridge),
        "toolchains" => ToolOutput::text(crate::devtools::toolchains().to_string()),
        "web_search" | "fetch_url" => ToolOutput::text(crate::web::execute(name, args).to_string()),
        "compile" | "debug" | "profile" => devtool_call(name, args, default_cwd, cancel, on_progress, app_bridge),
        "edit_module" => match edit_module_args(args) {
            Ok((module, start_line, end_line, code)) => {
                match app_bridge(AppToolRequest::EditModule { module, start_line, end_line, code }) {
                    Ok(out) => out,
                    Err(e) => ToolOutput::text(json!({"ok": false, "error": e}).to_string()),
                }
            }
            Err(e) => ToolOutput::text(json!({"ok": false, "error": e}).to_string()),
        },
        _ => ToolOutput::text(format!("ERROR: unknown tool '{name}'")),
    }
}

/// Runs `compile` / `debug` / `profile`: resolves the target (a snippet, or a module/file/folder through
/// the editor, which also saves unsaved tabs under it) and calls the devtools module.
fn devtool_call(
    name: &str,
    args: &Value,
    default_cwd: Option<&Path>,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(String),
    app_bridge: &mut dyn FnMut(AppToolRequest) -> Result<ToolOutput, String>,
) -> ToolOutput {
    let err = |e: String| ToolOutput::text(json!({"ok": false, "status": "failed", "error": e}).to_string());
    let resolved = if let Some(code) = args.get("code").and_then(Value::as_str).filter(|c| !c.trim().is_empty()) {
        let Some(lang) = args.get("language").and_then(Value::as_str) else {
            return err("`code` needs `language` (c, cpp, rust, go, zig, java, python, javascript, typescript).".into());
        };
        match crate::devtools::scratch_target(code, lang) {
            Ok(path) => crate::devtools::Resolved {
                project_root: path.parent().map(Path::to_path_buf),
                target: path,
                saved: Vec::new(),
            },
            Err(e) => return err(e),
        }
    } else {
        let target = crate::devtools::normalize_build_target(args.get("target").and_then(Value::as_str)).map(str::to_owned);
        let save = args.get("save_unsaved").and_then(Value::as_bool).unwrap_or(true);
        let answer = match app_bridge(AppToolRequest::PrepareBuild { target: target.clone(), save }) {
            Ok(out) => serde_json::from_str::<Value>(&out.content).ok(),
            Err(_) => None,
        };
        match answer {
            Some(v) if v.get("target").and_then(Value::as_str).is_some() => crate::devtools::Resolved {
                target: PathBuf::from(v["target"].as_str().unwrap_or_default()),
                project_root: v.get("project_root").and_then(Value::as_str).map(PathBuf::from),
                saved: v
                    .get("saved")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(|s| s.as_str().map(str::to_owned)).collect())
                    .unwrap_or_default(),
            },
            Some(v) if v.get("error").is_some() => {
                return err(v["error"].as_str().unwrap_or("could not resolve the target").to_owned())
            }
            _ => {
                // No editor to ask: a path relative to the working folder.
                let base = default_cwd.map(Path::to_path_buf).unwrap_or_default();
                let path = target.map(|t| base.join(t)).unwrap_or_else(|| base.clone());
                if !path.exists() {
                    return err(format!("target not found: {}", path.display()));
                }
                crate::devtools::Resolved { target: path, project_root: Some(base), saved: Vec::new() }
            }
        }
    };
    let out = match name {
        "compile" => crate::devtools::compile_with_progress(args, &resolved, cancel, on_progress),
        "profile" => crate::devtools::profile_with_progress(args, &resolved, cancel, on_progress),
        _ => crate::devtools::debug_with_progress(args, &resolved, cancel, on_progress),
    };
    ToolOutput::text(out.to_string())
}

fn run_command_tool(
    args: &Value,
    default_cwd: Option<&Path>,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(String),
    app_bridge: &mut dyn FnMut(AppToolRequest) -> Result<ToolOutput, String>,
) -> ToolOutput {
    let Some(command) = args.get("command").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) else {
        return ToolOutput::text("ERROR: run_command requires a non-empty 'command' string.");
    };
    let timeout_secs = args
        .get("timeout_secs")
        .and_then(Value::as_u64)
        .unwrap_or(30)
        .clamp(1, 120);
    let cwd = args
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(|raw| resolve_tool_path(raw, default_cwd))
        .or_else(|| default_cwd.map(Path::to_path_buf))
        .or_else(|| std::env::current_dir().ok());
    let cwd = cwd.map(|dir| std::path::absolute(&dir).unwrap_or(dir));
    if let Some(dir) = &cwd {
        if !dir.is_dir() {
            return ToolOutput::text(json!({
                "ok": false, "executed": false, "status": "invalid_directory", "cwd": dir,
                "default_cwd": default_cwd,
                "summary": format!("Command not run: working directory '{}' is unavailable.", dir.display()),
                "error": format!("Working directory '{}' does not exist or is not a directory. No command was run.", dir.display()),
            }).to_string());
        }
        if let Err(out) = authorize_path(dir.clone(), true, &format!("Run a shell command in this directory:\n{command}"), app_bridge) {
            return out;
        }
    }
    if let Some(directories) = args.get("write_directories") {
        let Some(directories) = directories.as_array() else {
            return ToolOutput::text(json!({"ok": false, "error": "write_directories must be an array of directory paths."}).to_string());
        };
        for directory in directories {
            let Some(raw) = directory.as_str().filter(|s| !s.trim().is_empty()) else {
                return ToolOutput::text(json!({"ok": false, "error": "write_directories must contain non-empty directory paths."}).to_string());
            };
            if let Err(out) = authorize_path(resolve_tool_path(raw, cwd.as_deref()), true,
                &format!("This shell command will modify files in this directory:\n{command}"), app_bridge) {
                return out;
            }
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return ToolOutput::text(json!({"ok": false, "status": "cancelled"}).to_string());
    }

    let mut cmd = if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.args(["/C", command]);
        c
    } else {
        let mut c = Command::new("bash");
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            c.process_group(0);
        }
        // Login profiles may change directories; preserve the editor's working directory.
        c.args(["-c", command]);
        c
    };
    if let Some(dir) = &cwd {
        cmd.current_dir(dir);
    }

    let started = Instant::now();
    let r = crate::devtools::run_process_with_progress(
        cmd,
        None,
        Some(Duration::from_secs(timeout_secs)),
        cancel,
        "Running command",
        on_progress,
    );
    if let Some(e) = r.spawn_error {
        return ToolOutput::text(json!({"ok": false, "executed": false, "status": "failed", "cwd": cwd, "error": e}).to_string());
    }
    let elapsed = (started.elapsed().as_secs_f64() * 10.0).round() / 10.0;
    let status = if r.cancelled {
        "cancelled"
    } else if r.timed_out {
        "timed_out"
    } else if r.success() {
        "finished"
    } else {
        "failed"
    };
    let summary = match status {
        "cancelled" => format!("Command cancelled after {elapsed:.1}s."),
        "timed_out" => format!("Command timed out after {elapsed:.1}s."),
        "finished" => format!("Command finished in {elapsed:.1}s (exit code 0)."),
        _ => format!("Command failed in {elapsed:.1}s (exit code {}).", r.exit_code.map(|code| code.to_string()).unwrap_or_else(|| "unavailable".into())),
    };

    ToolOutput::text(
        json!({
            "ok": r.success(),
            "executed": true,
            "command": command,
            "cwd": cwd,
            "status": status,
            "elapsed_secs": elapsed,
            "summary": summary,
            "timed_out": r.timed_out,
            "cancelled": r.cancelled,
            "exit_code": r.exit_code,
            "stdout": truncate_text(&r.stdout, MAX_COMMAND_OUTPUT_CHARS),
            "stderr": truncate_text(&r.stderr, MAX_COMMAND_OUTPUT_CHARS / 2),
        })
        .to_string(),
    )
}

pub(crate) fn resolve_tool_path(raw: &str, default_cwd: Option<&Path>) -> PathBuf {
    let p = PathBuf::from(raw);
    let resolved = if p.is_absolute() {
        p
    } else if let Some(base) = default_cwd {
        base.join(p)
    } else {
        p
    };
    std::path::absolute(&resolved).unwrap_or(resolved)
}

pub(crate) fn authorize_path(
    path: PathBuf, directory: bool, reason: &str,
    app_bridge: &mut dyn FnMut(AppToolRequest) -> Result<ToolOutput, String>,
) -> Result<(), ToolOutput> {
    match app_bridge(AppToolRequest::AuthorizePath { path: path.clone(), directory, reason: reason.to_owned() }) {
        Ok(out) if serde_json::from_str::<Value>(&out.content).ok()
            .is_some_and(|v| v["allowed"] == true) => Ok(()),
        Ok(_) => Err(ToolOutput::text(json!({"ok": false, "status": "denied", "path": path,
            "error": "Directory access was not approved. No changes were made; respect this decision."}).to_string())),
        Err(e) => Err(ToolOutput::text(json!({"ok": false, "path": path, "error": e}).to_string())),
    }
}

pub fn open_code_file_tool(args: &Value, default_cwd: Option<&Path>,
    app_bridge: &mut dyn FnMut(AppToolRequest) -> Result<ToolOutput, String>) -> ToolOutput {
    let Some(raw) = args["path"].as_str() else {
        return ToolOutput::text(json!({"ok": false, "error": "codegraph_open_file requires 'path'."}).to_string());
    };
    let path = resolve_tool_path(raw, default_cwd);
    if let Err(e) = fs::metadata(&path) { return failed_file_read(&path, default_cwd, &e); }
    app_bridge(AppToolRequest::OpenCodeFile { path }).unwrap_or_else(|error|
        ToolOutput::text(json!({"ok": false, "error": error}).to_string()))
}

pub fn read_file_tool(
    args: &Value,
    default_cwd: Option<&Path>,
    app_bridge: &mut dyn FnMut(AppToolRequest) -> Result<ToolOutput, String>,
) -> ToolOutput {
    let Some(raw_path) = args.get("path").and_then(Value::as_str) else {
        return ToolOutput::text("ERROR: read_file requires 'path'.");
    };
    let resolved = resolve_tool_path(raw_path, default_cwd);
    let resolved_str = resolved.display().to_string();
    if crate::archive_tools::is_archive_path(&resolved) && resolved.is_file() {
        return ToolOutput::text(json!({"ok": false, "status": "archive_requires_tool", "path": resolved,
            "error": "This is an archive, not a UTF-8 text file. Use inspect_archive to list or preview its contents; extract_archive to unpack it."}).to_string());
    }
    if args.get("start_line").is_none() && args.get("end_line").is_none()
        && crate::codegraph_service::CodeGraphService::supports_path(&resolved) && resolved.is_file() {
        match app_bridge(AppToolRequest::OpenCodeFile { path: resolved.clone() }) {
            Ok(out) => return out,
            Err(error) => return ToolOutput::text(json!({"ok": false, "error": error,
                "hint": "CodeGraph is unavailable; use an explicit bounded start_line/end_line range if necessary."}).to_string()),
        }
    }

    // Prefer the live editor buffer if this file is currently open in Umbra so `read_file`
    // and `edit_module` never disagree.
    let open_buf = app_bridge(AppToolRequest::ReadOpenFile {
        path: resolved_str.clone(),
    })
    .ok()
    .and_then(|out| serde_json::from_str::<Value>(&out.content).ok())
    .filter(|v| v.get("open").and_then(Value::as_bool) == Some(true));

    let (display_path, text, source, unsaved) = if let Some(v) = open_buf {
        let p = v
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or(&resolved_str)
            .to_owned();
        let content = v
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let dirty = v.get("unsaved").and_then(Value::as_bool).unwrap_or(false);
        (p, content, "editor_buffer", dirty)
    } else {
        let text = match fs::read_to_string(&resolved) {
            Ok(t) => t,
            Err(e) => return failed_file_read(&resolved, default_cwd, &e),
        };
        (resolved_str, text, "disk", false)
    };

    let lines: Vec<&str> = text.lines().collect();
    let start = args.get("start_line").and_then(Value::as_u64).unwrap_or(1).max(1) as usize;
    let requested_end = args.get("end_line").and_then(Value::as_u64).map(|v| v as usize).unwrap_or(lines.len());
    if requested_end < start && !lines.is_empty() {
        return ToolOutput::text(json!({"ok": false, "error": "end_line must be at least start_line."}).to_string());
    }
    if start > lines.len().max(1) {
        return ToolOutput::text(json!({"ok": false, "status": "out_of_range", "path": display_path,
            "total_lines": lines.len(), "requested_start_line": start,
            "error": format!("Cannot read line {start}: this file has only {} lines. No content was returned.", lines.len()),
            "retry": {"start_line": 1, "end_line": lines.len().min(120)},
        }).to_string());
    }
    let end = requested_end.min(lines.len()).min(start.saturating_add(119));
    let mut numbered = String::new();
    let mut returned_end = None;
    let mut partial_last_line = false;
    if start <= end && start <= lines.len() {
        for (i, line) in lines[start - 1..end].iter().enumerate() {
            let line_text = format!("{}: {}\n", start + i, line);
            if !numbered.is_empty() && numbered.len() + line_text.len() > MAX_READ_FILE_CHARS { break; }
            // A single very long line must not bypass the byte limit; expose its truncation.
            let mut cap = line_text.len().min(MAX_READ_FILE_CHARS);
            while !line_text.is_char_boundary(cap) { cap -= 1; }
            numbered.push_str(&line_text[..cap]);
            returned_end = Some(start + i);
            if cap < line_text.len() { partial_last_line = true; break; }
        }
    }
    let more = returned_end.is_some_and(|last| last < requested_end.min(lines.len()));
    let mut out = json!({
        "ok": true, "path": display_path, "source": source, "unsaved": unsaved,
        "total_lines": lines.len(), "start_line": start, "end_line": returned_end,
        "requested_end_line": requested_end, "truncated": more || partial_last_line, "partial_last_line": partial_last_line,
        "next_start_line": if more { returned_end.map(|last| last + 1) } else { None },
        "content": numbered,
    });
    if lines.is_empty() {
        out["status"] = json!("empty_file");
        out["summary"] = json!(format!("File is empty (0 lines): {display_path}"));
    }
    if unsaved {
        out["note"] = json!("Showing the live open editor buffer (includes unsaved edits not yet written to disk).");
    }
    ToolOutput::text(out.to_string())
}

/// Give the model observed filenames to recover with, rather than another opportunity to guess.
fn failed_file_read(path: &Path, default_cwd: Option<&Path>, error: &std::io::Error) -> ToolOutput {
    let nearest = path.ancestors().find(|ancestor| ancestor.is_dir());
    // A misspelling above the root must not redirect recovery to an unrelated parent.
    let directory = match (default_cwd.filter(|root| root.is_dir()), nearest) {
        (Some(root), Some(parent)) if !parent.starts_with(root) => Some(root),
        (_, directory) => directory,
    };
    let mut entries: Vec<Value> = directory.and_then(|dir| fs::read_dir(dir).ok()).into_iter().flatten()
        .filter_map(Result::ok).map(|entry| json!({
            "name": entry.file_name().to_string_lossy(),
            "path": entry.path(),
            "kind": if entry.path().is_dir() { "directory" } else { "file" },
            "file_type": crate::archive_tools::file_kind(&entry.path()),
        })).collect();
    entries.sort_by_key(|entry| entry["name"].as_str().unwrap_or("").to_ascii_lowercase());
    let truncated = entries.len() > 40;
    entries.truncate(40);
    let status = match error.kind() {
        std::io::ErrorKind::NotFound => "not_found",
        std::io::ErrorKind::IsADirectory => "not_a_file",
        _ => "failed",
    };
    ToolOutput::text(json!({
        "ok": false, "status": status, "path": path, "cwd": default_cwd,
        "error": error.to_string(),
        "summary": format!("Cannot read '{}': {}", path.display(), error),
        "listed_directory": directory, "directory_entries": entries, "entries_truncated": truncated,
        "hint": "Choose an exact file path from directory_entries, including its extension. If needed, use list_directory on listed_directory. Do not repeat the same nonexistent path or fabricate another spelling.",
    }).to_string())
}

fn write_file_tool(
    args: &Value,
    default_cwd: Option<&Path>,
    app_bridge: &mut dyn FnMut(AppToolRequest) -> Result<ToolOutput, String>,
) -> ToolOutput {
    let Some(path_str) = args.get("path").and_then(Value::as_str) else {
        return ToolOutput::text("ERROR: write_file requires 'path'.");
    };
    let Some(content) = args.get("content").and_then(Value::as_str) else {
        return ToolOutput::text("ERROR: write_file requires 'content'.");
    };
    let path = resolve_tool_path(path_str, default_cwd);
    if let Err(out) = authorize_path(path.clone(), false, "Write this file using the AI file tool.", app_bridge) {
        return out;
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            if let Err(e) = fs::create_dir_all(parent) {
                return ToolOutput::text(json!({"ok": false, "error": e.to_string()}).to_string());
            }
        }
    }
    if let Err(e) = fs::write(&path, content) {
        return ToolOutput::text(json!({"ok": false, "error": e.to_string()}).to_string());
    }
    let synced = app_bridge(AppToolRequest::SyncWrittenFile {
        path: path.display().to_string(),
        content: content.to_owned(),
    })
    .ok()
    .and_then(|out| serde_json::from_str::<Value>(&out.content).ok())
    .and_then(|v| v.get("synced").and_then(Value::as_bool))
    .unwrap_or(false);
    ToolOutput::text(
        json!({
            "ok": true,
            "path": path.display().to_string(),
            "bytes": content.len(),
            "total_lines": content.lines().count(),
            "editor_tab_synced": synced,
        })
        .to_string(),
    )
}

fn list_directory_tool(args: &Value, default_cwd: Option<&Path>) -> ToolOutput {
    let Some(raw_path) = args.get("path").and_then(Value::as_str) else {
        return ToolOutput::text("ERROR: list_directory requires 'path'.");
    };
    let path = resolve_tool_path(raw_path, default_cwd);
    let entries = match fs::read_dir(&path) {
        Ok(e) => e,
        Err(e) => return ToolOutput::text(json!({"ok": false, "path": path, "cwd": default_cwd, "error": e.to_string()}).to_string()),
    };
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.path().is_dir() {
            dirs.push(name);
        } else {
            files.push(name);
        }
    }
    dirs.sort_by_key(|s| s.to_ascii_lowercase());
    files.sort_by_key(|s| s.to_ascii_lowercase());
    let file_entries: Vec<Value> = files.iter().map(|name| json!({"name": name,
        "file_type": crate::archive_tools::file_kind(&path.join(name))})).collect();
    ToolOutput::text(json!({"ok": true, "path": path, "dirs": dirs, "files": files, "file_entries": file_entries}).to_string())
}

fn take_screenshot_tool(
    args: &Value,
    app_bridge: &mut dyn FnMut(AppToolRequest) -> Result<ToolOutput, String>,
) -> ToolOutput {
    let target = args.get("target").and_then(Value::as_str).unwrap_or("umbra");
    let shots_dir = session::data_dir().join("screenshots");
    if let Err(e) = fs::create_dir_all(&shots_dir) {
        return ToolOutput::text(json!({"ok": false, "error": e.to_string()}).to_string());
    }

    let filename = args
        .get("filename")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            let safe: String = s
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
                .collect();
            if safe.ends_with(".png") { safe } else { format!("{safe}.png") }
        })
        .unwrap_or_else(|| {
            let secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            format!("{target}_{secs}.png")
        });
    let save_path = shots_dir.join(filename);

    match target {
        "camera" => capture_camera_photo(&save_path),
        "screen" => match app_bridge(AppToolRequest::ScreenshotScreen { save_path: save_path.clone() }) {
            Ok(out) => out,
            Err(e) => ToolOutput::text(json!({"ok": false, "error": e}).to_string()),
        },
        _ => match app_bridge(AppToolRequest::ScreenshotWindow { save_path: save_path.clone() }) {
            Ok(out) => out,
            Err(e) => ToolOutput::text(json!({"ok": false, "error": e}).to_string()),
        },
    }
}

fn capture_camera_photo(save_path: &Path) -> ToolOutput {
    let path_str = save_path.to_string_lossy().into_owned();
    let result = if cfg!(target_os = "linux") {
        Command::new("ffmpeg")
            .args(["-y", "-f", "video4linux2", "-i", "/dev/video0", "-frames:v", "1", &path_str])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
    } else {
        return ToolOutput::text(
            json!({"ok": false, "error": "Camera capture is currently supported on Linux with ffmpeg and /dev/video0."}).to_string(),
        );
    };

    match result {
        Ok(out) if out.status.success() && save_path.is_file() => {
            let attachment = ImageAttachment::from_file(save_path).ok();
            ToolOutput {
                content: json!({"ok": true, "target": "camera", "path": path_str}).to_string(),
                attached_image: attachment,
            }
        }
        Ok(out) => {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            ToolOutput::text(json!({"ok": false, "error": format!("Camera capture failed: {err}")}).to_string())
        }
        Err(e) => ToolOutput::text(json!({"ok": false, "error": format!("Failed to invoke ffmpeg: {e}")}).to_string()),
    }
}

fn control_app_tool(
    args: &Value,
    app_bridge: &mut dyn FnMut(AppToolRequest) -> Result<ToolOutput, String>,
) -> ToolOutput {
    let Some(action) = args.get("action").and_then(Value::as_str) else {
        return ToolOutput::text("ERROR: control_app requires 'action'.");
    };
    let req = match action {
        "get_state" => AppToolRequest::GetState,
        "open_file" => match args.get("path").and_then(Value::as_str) {
            Some(path) => AppToolRequest::OpenFile { path: path.to_owned() },
            None => return ToolOutput::text("ERROR: open_file requires 'path'."),
        },
        "new_tab" => AppToolRequest::NewTab,
        "switch_tab" => match args.get("index").and_then(Value::as_u64) {
            Some(index) => AppToolRequest::SwitchTab { index: index as usize },
            None => return ToolOutput::text("ERROR: switch_tab requires 'index'."),
        },
        "set_text" => match args.get("text").and_then(Value::as_str) {
            Some(text) => AppToolRequest::SetText { text: text.to_owned() },
            None => return ToolOutput::text("ERROR: set_text requires 'text'."),
        },
        "get_text" => AppToolRequest::GetText {
            start_line: args.get("start_line").and_then(Value::as_u64).map(|v| v as usize),
            end_line: args.get("end_line").and_then(Value::as_u64).map(|v| v as usize),
        },
        "save_file" => AppToolRequest::SaveFile,
        "set_theme" => match args.get("theme").and_then(Value::as_str) {
            Some(theme) => AppToolRequest::SetTheme { theme: theme.to_owned() },
            None => return ToolOutput::text("ERROR: set_theme requires 'theme'."),
        },
        "toggle_panel" => match args.get("panel").and_then(Value::as_str) {
            Some(panel) => AppToolRequest::TogglePanel { panel: panel.to_owned() },
            None => return ToolOutput::text("ERROR: toggle_panel requires 'panel'."),
        },
        "resize_window" => {
            let Some(width) = args.get("width").and_then(Value::as_i64) else {
                return ToolOutput::text("ERROR: resize_window requires 'width'.");
            };
            let Some(height) = args.get("height").and_then(Value::as_i64) else {
                return ToolOutput::text("ERROR: resize_window requires 'height'.");
            };
            AppToolRequest::ResizeWindow { width: width as i32, height: height as i32 }
        }
        "find_text" => match args.get("needle").and_then(Value::as_str) {
            Some(needle) => AppToolRequest::FindText { needle: needle.to_owned() },
            None => return ToolOutput::text("ERROR: find_text requires 'needle'."),
        },
        other => return ToolOutput::text(format!("ERROR: unknown control_app action '{other}'")),
    };

    match app_bridge(req) {
        Ok(out) => out,
        Err(e) => ToolOutput::text(json!({"ok": false, "error": e}).to_string()),
    }
}

fn truncate_text(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let end = text.char_indices().nth(max_chars).map(|(i, _)| i).unwrap_or(text.len());
    format!("{}\n… [truncated]", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    fn tool_result(name: &str, args: Value, base: &Path, allowed: bool) -> Value {
        let out = execute_computer_tool(name, &args, ToolExecutionMode::Automatic, Some(base),
            &AtomicBool::new(false), &mut |_| {}, &mut |_, _| true,
            &mut |request| Ok(ToolOutput::text(match request {
                AppToolRequest::AuthorizePath { .. } => json!({"ok": allowed, "allowed": allowed}),
                _ => json!({}),
            }.to_string())));
        serde_json::from_str(&out.content).unwrap()
    }

    fn session_tool(directories: &mut ToolDirectories, name: &str, args: Value, base: &Path) -> Value {
        let out = directories.execute(name, &args, ToolExecutionMode::Automatic, Some(base),
            &AtomicBool::new(false), &mut |_| {}, &mut |_, _| true,
            &mut |request| Ok(ToolOutput::text(match request {
                AppToolRequest::AuthorizePath { path, .. } => json!({"ok": true, "allowed": true, "path": path}),
                _ => json!({}),
            }.to_string())));
        serde_json::from_str(&out.content).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn beyond_eof_is_an_error_and_empty_file_is_explicit() {
        let dir=tempfile::tempdir().unwrap();fs::write(dir.path().join("rustfmt.toml"),"edition = \"2024\"\n").unwrap();
        fs::write(dir.path().join("empty.txt"),"").unwrap();
        let out=tool_result("read_file",json!({"path":"rustfmt.toml","start_line":200,"end_line":300}),dir.path(),true);
        assert_eq!(out["ok"],false);assert_eq!(out["status"],"out_of_range");assert_eq!(out["total_lines"],1);
        assert!(out["error"].as_str().unwrap().contains("No content was returned"));
        let empty=tool_result("read_file",json!({"path":"empty.txt"}),dir.path(),true);
        assert_eq!(empty["ok"],true);assert_eq!(empty["status"],"empty_file");assert!(empty["summary"].as_str().unwrap().contains("0 lines"));
    }

    #[test]
    fn reads_return_requested_parts_and_pagination() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("report.html"), (1..=560).map(|i| format!("line {i}\n")).collect::<String>()).unwrap();
        let mut directories = ToolDirectories::new(Some(dir.path()), &[], &[]);
        let part = session_tool(&mut directories, "read_file", json!({"path":"report.html","start_line":330,"end_line":365}), dir.path());
        assert_eq!(part["start_line"], 330); assert_eq!(part["end_line"], 365);assert_eq!(part["truncated"], false);
        assert!(part["content"].as_str().unwrap().starts_with("330:"));assert!(!part["content"].as_str().unwrap().contains("329:"));
        let broad = session_tool(&mut directories, "read_file", json!({"path":"report.html","end_line":560}), dir.path());
        assert_eq!(broad["end_line"],120);assert_eq!(broad["next_start_line"],121);assert_eq!(broad["truncated"],true);
        let repeated = session_tool(&mut directories, "read_file", json!({"path":"report.html","end_line":560}), dir.path());
        assert_eq!(repeated["content"], broad["content"], "a repeated read returns the text again");
        fs::write(dir.path().join("report.html"), "updated\n").unwrap();
        let updated = session_tool(&mut directories, "read_file", json!({"path":"report.html","end_line":560}), dir.path());
        assert!(updated["content"].as_str().unwrap().contains("updated"));
    }

    #[test]
    fn code_without_a_range_indexes_on_demand_and_explicit_range_still_reads_source() {
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("new.rs");fs::write(&path,"fn needed() { }\n").unwrap();
        let mut called=false;
        let outline=read_file_tool(&json!({"path":"new.rs"}),Some(dir.path()),&mut |request|{
            if let AppToolRequest::OpenCodeFile{path:actual}=request {assert_eq!(actual,path);called=true;}
            Ok(ToolOutput::text(json!({"ok":true,"status":"codegraph_outline","symbols":[]}).to_string()))
        });
        assert!(called);assert!(outline.content.contains("codegraph_outline"));
        let part=read_file_tool(&json!({"path":"new.rs","start_line":1,"end_line":1}),Some(dir.path()),&mut |_| Ok(ToolOutput::text("{}")));
        assert!(serde_json::from_str::<Value>(&part.content).unwrap()["content"].as_str().unwrap().contains("fn needed()"));
    }

    #[test]
    fn recovery_stays_at_project_when_an_absolute_path_is_misspelled_above_it() {
        let dir=tempfile::tempdir().unwrap();
        let project=dir.path().join("Software/My Tasks/Slate-XTX_7900");fs::create_dir_all(project.join("tests/core")).unwrap();
        fs::write(dir.path().join("Software/unrelated.tar.gz"),b"binary").unwrap();
        let mut directories=ToolDirectories::new(Some(&project),&[],&[]);
        let result=session_tool(&mut directories,"read_file",json!({"path":dir.path().join("Software/Claute Tasks/Slate-XT/missing.rs")}),&project);
        assert_eq!(result["listed_directory"],project.to_string_lossy().as_ref());
        assert_eq!(result["subdirectories"][0]["name"],"tests");
        let tests=session_tool(&mut directories,"list_directory",json!({"directory_id":result["subdirectories"][0]["directory_id"]}),&project);
        assert_eq!(tests["files"],json!([]));assert_eq!(tests["subdirectories"][0]["name"],"core");
    }

    #[test]
    fn archives_are_labeled_and_not_read_as_utf8_text() {
        let dir=tempfile::tempdir().unwrap();fs::write(dir.path().join("bundle.tar.gz"),[0x1f,0x8b,0xff,0x00]).unwrap();
        let result=tool_result("read_file",json!({"path":"bundle.tar.gz"}),dir.path(),true);
        assert_eq!(result["status"],"archive_requires_tool");
        let listing=tool_result("list_directory",json!({"path":"."}),dir.path(),true);
        assert_eq!(listing["file_entries"][0]["file_type"],"archive");
    }

    #[test]
    fn directory_discovery_uses_registered_ids_without_typing_paths() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src/ip")).unwrap();
        fs::write(dir.path().join("src/ip/gfx11_rings.rs"), "fn ring_test() {}\n").unwrap();
        let mut directories = ToolDirectories::new(Some(dir.path()), &[], &[]);
        let root = session_tool(&mut directories, "list_directory", json!({}), dir.path());
        let source = session_tool(&mut directories, "list_directory",
            json!({"directory_id": root["subdirectories"][0]["directory_id"]}), dir.path());
        let ip = session_tool(&mut directories, "list_directory",
            json!({"directory_id": source["subdirectories"][0]["directory_id"]}), dir.path());
        assert_eq!(ip["ok"], true);
        assert_eq!(ip["files"], json!(["gfx11_rings.rs"]));
        assert_eq!(ip["path"], dir.path().join("src/ip").display().to_string());
    }

    #[test]
    fn command_directory_ids_preserve_spaces_and_accents_without_retyping() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("My Tasks/Projeto com Músicas");
        fs::create_dir_all(project.join("nested folder")).unwrap();
        let mut directories = ToolDirectories::new(Some(&project), &[], &[]);
        let root = session_tool(&mut directories, "run_command", json!({"command": "pwd -P"}), &project);
        assert_eq!(root["ok"], true);
        assert_eq!(root["executed"], true);
        assert_eq!(root["stdout"].as_str().unwrap().trim(), project.canonicalize().unwrap().display().to_string());
        let listed = session_tool(&mut directories, "list_directory", json!({"path": "."}), &project);
        let id = listed["subdirectories"][0]["directory_id"].as_str().unwrap();
        let child = session_tool(&mut directories, "run_command", json!({"command": "pwd -P", "directory_id": id}), &project);
        assert_eq!(child["ok"], true);
        assert_eq!(child["cwd"], project.join("nested folder").display().to_string());
    }

    #[test]
    fn misspelled_or_invented_command_directories_are_not_executed() {
        let dir = tempfile::tempdir().unwrap();
        let mut directories = ToolDirectories::new(Some(dir.path()), &[], &[]);
        for args in [json!({"command": "echo must-not-run", "cwd": "/home/user/Claute Taskes/Slate-XT X7900"}),
            json!({"command": "echo must-not-run", "directory_id": "dir_999"}),
            json!({"command": "echo must-not-run", "directory_id": 1})] {
            let result = session_tool(&mut directories, "run_command", args, dir.path());
            assert_eq!(result["ok"], false);
            assert_eq!(result["executed"], false);
            assert!(result["stdout"].is_null());
        }
    }

    #[cfg(unix)]
    #[test]
    fn approved_external_directories_return_usable_command_handles() {
        let project = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        let mut directories = ToolDirectories::new(Some(project.path()), &[], &[]);
        let approval = session_tool(&mut directories, "request_directory_access",
            json!({"path": external.path(), "reason": "Update a shared resource"}), project.path());
        let result = session_tool(&mut directories, "run_command",
            json!({"command": "pwd -P", "directory_id": approval["directory_id"]}), project.path());
        assert_eq!(result["ok"], true);
        assert_eq!(result["cwd"], external.path().display().to_string());
    }

    #[test]
    fn failed_reads_return_observed_filenames_and_the_actual_error() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src/ip")).unwrap();
        fs::write(dir.path().join("src/ip/gfx11.rs"), "fn main() {}\n").unwrap();
        let result = tool_result("read_file", json!({"path": "src/ip/gfx"}), dir.path(), true);
        assert_eq!(result["ok"], false);
        assert_eq!(result["status"], "not_found");
        assert_eq!(result["directory_entries"][0]["name"], "gfx11.rs");
        assert!(result["summary"].as_str().unwrap().contains("Cannot read"));
        assert_eq!(result["directory_entries"][0]["path"], dir.path().join("src/ip/gfx11.rs").display().to_string());
    }

    #[test]
    fn command_schema_offers_directory_ids_instead_of_free_form_cwd() {
        let definitions = computer_tool_definitions(&crate::settings::ToolPermissions::default());
        let command = definitions.iter().find(|tool| tool["function"]["name"] == "run_command").unwrap();
        let properties = &command["function"]["parameters"]["properties"];
        assert!(properties["cwd"].is_null());
        assert_eq!(properties["directory_id"]["type"], "string");
    }

    #[test]
    fn all_file_tools_use_the_open_project_directory() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("My Tasks/Slate-XTX_7900/Imagens e Músicas");
        fs::create_dir_all(&project).unwrap();
        let written = tool_result("write_file", json!({"path": "note.txt", "content": "project marker"}), &project, true);
        assert_eq!(written["ok"], true);
        let listed = tool_result("list_directory", json!({"path": "."}), &project, true);
        assert_eq!(listed["ok"], true);
        assert_eq!(listed["path"], project.display().to_string());
        assert_eq!(listed["files"], json!(["note.txt"]));
        let read = tool_result("read_file", json!({"path": "note.txt"}), &project, true);
        assert_eq!(read["ok"], true);
        assert!(read["content"].as_str().unwrap().contains("project marker"));
    }

    #[test]
    fn directory_listing_errors_report_the_resolved_path() {
        let dir = tempfile::tempdir().unwrap();
        let result = tool_result("list_directory", json!({"path": "missing"}), dir.path(), true);
        assert_eq!(result["ok"], false);
        assert_eq!(result["path"], dir.path().join("missing").display().to_string());
    }

    #[cfg(unix)]
    #[test]
    fn shell_commands_use_project_and_relative_working_directories() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("Project with spaces");
        fs::create_dir_all(project.join("nested folder")).unwrap();
        for (args, expected) in [
            (json!({"command": "pwd -P"}), project.clone()),
            (json!({"command": "pwd -P", "cwd": "nested folder"}), project.join("nested folder")),
        ] {
            let result = tool_result("run_command", args, &project, true);
            assert_eq!(result["ok"], true, "{result}");
            assert_eq!(result["cwd"], expected.display().to_string());
            assert_eq!(result["stdout"].as_str().unwrap().trim(), expected.canonicalize().unwrap().display().to_string());
        }
    }

    #[test]
    fn invalid_shell_cwd_does_not_run_the_command_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let result = tool_result("run_command", json!({"command": "echo should-not-run", "cwd": "missing"}), dir.path(), true);
        assert_eq!(result["ok"], false);
        assert_eq!(result["cwd"], dir.path().join("missing").display().to_string());
        assert!(result["stdout"].is_null());
    }

    #[test]
    fn rejected_directory_writes_do_not_create_files_or_parent_directories() {
        let dir = tempfile::tempdir().unwrap();
        let result = tool_result("write_file", json!({"path": "outside/new/file.txt", "content": "no"}), dir.path(), false);
        assert_eq!(result["status"], "denied");
        assert!(!dir.path().join("outside").exists());
    }

    #[cfg(unix)]
    #[test]
    fn shell_declared_external_writes_require_directory_approval() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let mut asked = Vec::new();
        let out = execute_computer_tool("run_command", &json!({
            "command": "echo should-not-run", "write_directories": [outside.path()],
        }), ToolExecutionMode::Automatic, Some(dir.path()), &AtomicBool::new(false), &mut |_| {}, &mut |_, _| true,
        &mut |req| match req {
            AppToolRequest::AuthorizePath { path, .. } => {
                let allowed = path == dir.path();
                asked.push(path);
                Ok(ToolOutput::text(json!({"allowed": allowed}).to_string()))
            }
            _ => unreachable!(),
        });
        let result: Value = serde_json::from_str(&out.content).unwrap();
        assert_eq!(result["status"], "denied");
        assert_eq!(asked, vec![dir.path().to_path_buf(), outside.path().to_path_buf()]);
        assert!(result["stdout"].is_null());
    }

    #[test]
    fn access_request_uses_the_project_base_and_only_one_permission_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let mut requested = false;
        let out = execute_computer_tool("request_directory_access",
            &json!({"path": "../external", "reason": "Update shared assets"}), ToolExecutionMode::Manual,
            Some(dir.path()), &AtomicBool::new(false), &mut |_| {}, &mut |_, _| panic!("must not prompt twice"),
            &mut |req| match req {
                AppToolRequest::AuthorizePath { path, directory, reason } => {
                    assert!(directory);
                    assert_eq!(path, resolve_tool_path("../external", Some(dir.path())));
                    assert_eq!(reason, "Update shared assets");
                    requested = true;
                    Ok(ToolOutput::text(json!({"ok": true, "allowed": true}).to_string()))
                }
                _ => unreachable!(),
            });
        assert!(requested);
        assert!(out.content.contains("true"));
    }


    #[test]
    fn base64_encodes_standard_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"Umbra"), "VW1icmE=");
    }

    #[test]
    fn encodes_valid_png_header_and_iend() {
        let rgba = [255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255];
        let png = encode_rgba_png(&rgba, 2, 2).unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(png.ends_with(b"IEND\xae\x42\x60\x82"));
    }

    #[test]
    fn manual_mode_denies_when_user_refuses() {
        let mut asked = false;
        let cancel = AtomicBool::new(false);
        let out = execute_computer_tool(
            "run_command",
            &json!({"command": "echo hi"}),
            ToolExecutionMode::Manual,
            None,
            &cancel,
            &mut |_| {},
            &mut |_, _| {
                asked = true;
                false
            },
            &mut |_| Ok(ToolOutput::text("unused")),
        );
        assert!(asked);
        assert!(out.content.contains("denied"));
    }

    #[test]
    fn off_mode_blocks_computer_tools() {
        let cancel = AtomicBool::new(false);
        let out = execute_computer_tool(
            "run_command",
            &json!({"command": "echo hi"}),
            ToolExecutionMode::Off,
            None,
            &cancel,
            &mut |_| {},
            &mut |_, _| true,
            &mut |_| Ok(ToolOutput::text("unused")),
        );
        assert!(out.content.contains("disabled"));
    }

    #[test]
    fn read_file_prefers_open_editor_buffer_and_marks_unsaved() {
        let cancel = AtomicBool::new(false);
        let out = execute_computer_tool(
            "read_file",
            &json!({"path": "src/color.rs"}),
            ToolExecutionMode::Automatic,
            Some(Path::new("/tmp/proj")),
            &cancel,
            &mut |_| {},
            &mut |_, _| true,
            &mut |req| match req {
                AppToolRequest::ReadOpenFile { path } => Ok(ToolOutput::text(
                    json!({
                        "open": true,
                        "path": path,
                        "unsaved": true,
                        "content": "line one\nline two edited\n",
                    })
                    .to_string(),
                )),
                _ => Ok(ToolOutput::text("{}")),
            },
        );
        let v: Value = serde_json::from_str(&out.content).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["source"], "editor_buffer");
        assert_eq!(v["unsaved"], true);
        assert_eq!(v["total_lines"], 2);
        assert!(v["content"].as_str().unwrap().contains("2: line two edited"));
    }

    #[test]
    fn write_file_syncs_matching_open_editor_tab() {
        let dir = std::env::temp_dir().join(format!("umbra-write-sync-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sample.rs");
        let cancel = AtomicBool::new(false);
        let mut synced_content = String::new();
        let out = execute_computer_tool(
            "write_file",
            &json!({"path": file.display().to_string(), "content": "fn main() {}\n"}),
            ToolExecutionMode::Automatic,
            None,
            &cancel,
            &mut |_| {},
            &mut |_, _| true,
            &mut |req| match req {
                AppToolRequest::AuthorizePath { .. } => Ok(ToolOutput::text(json!({"allowed": true}).to_string())),
                AppToolRequest::SyncWrittenFile { content, .. } => {
                    synced_content = content;
                    Ok(ToolOutput::text(json!({"synced": true}).to_string()))
                }
                _ => Ok(ToolOutput::text("{}")),
            },
        );
        let v: Value = serde_json::from_str(&out.content).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["editor_tab_synced"], true);
        assert_eq!(synced_content, "fn main() {}\n");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod edit_module_tests {
    use super::edit_module_args;
    use serde_json::json;

    #[test]
    fn actions_map_to_splices() {
        let ins = edit_module_args(&json!({"action":"insert","module":"m","start_line":3,"code":"x"})).unwrap();
        assert_eq!((ins.1, ins.2), (3, 2));
        let rep = edit_module_args(&json!({"action":"replace","module":"m","start_line":3,"end_line":5,"code":"x"})).unwrap();
        assert_eq!((rep.1, rep.2, rep.3.as_str()), (3, 5, "x"));
        let del = edit_module_args(&json!({"action":"delete","module":"m","start_line":3,"end_line":4})).unwrap();
        assert_eq!((del.1, del.2, del.3.as_str()), (3, 4, ""));
        assert!(edit_module_args(&json!({"module":"m","start_line":3,"end_line":4,"code":""})).is_err());
        assert!(edit_module_args(&json!({"action":"replace","module":"m","start_line":3,"end_line":4,"code":""})).is_err());
        assert!(edit_module_args(&json!({"action":"delete","module":"m","start_line":4,"end_line":3})).is_err());
    }
}
