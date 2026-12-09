use crate::session;
use crate::tools::{AppToolRequest, ImageAttachment, ToolOutput};
use crate::wayland_input::{self, InputBackend};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_LOG_BYTES: usize = 64 * 1024;
const DEFAULT_LAUNCH_WAIT_MS: u64 = 1500;
const MAX_WAIT_MS: u64 = 10_000;
const HELPER_TIMEOUT_SECS: u64 = 12;

struct GuiSession {
    id: String,
    pid: u32,
    app_name: Option<String>,
    command: String,
    args: Vec<String>,
    child: Option<Child>,
    stdout: Arc<Mutex<String>>,
    stderr: Arc<Mutex<String>>,
    exit_code: Option<i32>,
}

impl GuiSession {
    fn refresh_status(&mut self) -> bool {
        if let Some(child) = &mut self.child {
            match child.try_wait() {
                Ok(Some(status)) => {
                    self.exit_code = status.code().or(Some(-1));
                    false
                }
                Ok(None) => true,
                Err(_) => false,
            }
        } else {
            pid_is_alive(self.pid)
        }
    }

    fn read_logs(&self, clear: bool) -> (String, String) {
        let out = self
            .stdout
            .lock()
            .map(|mut g| {
                let s = g.clone();
                if clear {
                    g.clear();
                }
                s
            })
            .unwrap_or_default();
        let err = self
            .stderr
            .lock()
            .map(|mut g| {
                let s = g.clone();
                if clear {
                    g.clear();
                }
                s
            })
            .unwrap_or_default();
        (out, err)
    }

    fn terminate(&mut self, force: bool) {
        if let Some(child) = &mut self.child {
            terminate_process_tree(self.pid, force);
            let deadline = Instant::now() + Duration::from_millis(if force { 300 } else { 800 });
            loop {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        self.exit_code = status.code().or(Some(-1));
                        return;
                    }
                    Ok(None) => {
                        if Instant::now() >= deadline {
                            terminate_process_tree(self.pid, true);
                            let _ = child.kill();
                            if let Ok(status) = child.wait() {
                                self.exit_code = status.code().or(Some(-1));
                            }
                            return;
                        }
                        thread::sleep(Duration::from_millis(25));
                    }
                    Err(_) => return,
                }
            }
        } else if force {
            terminate_process_tree(self.pid, true);
        }
    }
}

#[derive(Default)]
struct GuiSessionManager {
    next_id: usize,
    sessions: HashMap<String, GuiSession>,
}

impl GuiSessionManager {
    fn alloc_id(&mut self, requested: Option<&str>) -> String {
        if let Some(raw) = requested.map(str::trim).filter(|s| !s.is_empty()) {
            let clean: String = raw
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
                .take(40)
                .collect();
            if !clean.is_empty() && !self.sessions.contains_key(&clean) {
                return clean;
            }
        }
        loop {
            self.next_id += 1;
            let candidate = format!("gui{}", self.next_id);
            if !self.sessions.contains_key(&candidate) {
                return candidate;
            }
        }
    }

    fn resolve_target(&mut self, args: &Value) -> Result<ResolvedTarget, String> {
        if let Some(sid) = args.get("session_id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            let sess = self
                .sessions
                .get_mut(sid)
                .ok_or_else(|| format!("Unknown GUI session '{sid}'. Call list_apps to see active sessions."))?;
            let running = sess.refresh_status();
            return Ok(ResolvedTarget {
                session_id: Some(sess.id.clone()),
                pid: Some(sess.pid),
                app_name: sess.app_name.clone(),
                running,
            });
        }
        if let Some(pid) = args.get("pid").and_then(Value::as_u64) {
            return Ok(ResolvedTarget {
                session_id: None,
                pid: Some(pid as u32),
                app_name: args.get("app_name").and_then(Value::as_str).map(str::to_owned),
                running: pid_is_alive(pid as u32),
            });
        }
        if let Some(name) = args.get("app_name").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            return Ok(ResolvedTarget {
                session_id: None,
                pid: None,
                app_name: Some(name.to_owned()),
                running: true,
            });
        }
        // Convenience: if exactly one managed session exists, default to it.
        if self.sessions.len() == 1 {
            let sess = self.sessions.values_mut().next().unwrap();
            let running = sess.refresh_status();
            return Ok(ResolvedTarget {
                session_id: Some(sess.id.clone()),
                pid: Some(sess.pid),
                app_name: sess.app_name.clone(),
                running,
            });
        }
        Err("Specify 'session_id', 'pid', or 'app_name' (or launch an application first).".into())
    }
}

struct ResolvedTarget {
    session_id: Option<String>,
    pid: Option<u32>,
    app_name: Option<String>,
    running: bool,
}

fn manager() -> &'static Mutex<GuiSessionManager> {
    static MANAGER: OnceLock<Mutex<GuiSessionManager>> = OnceLock::new();
    MANAGER.get_or_init(|| Mutex::new(GuiSessionManager::default()))
}

pub fn is_gui_tool(name: &str) -> bool {
    name == "gui_app"
}

pub fn tool_definitions() -> Vec<Value> {
    let mut props = serde_json::Map::new();
    props.insert(
        "action".into(),
        json!({
            "type": "string",
            "enum": [
                "list_apps", "launch", "attach", "inspect", "find",
                "click", "click_at", "drag", "scroll", "focus",
                "set_text", "type_text", "press_key", "set_value", "select",
                "wait", "screenshot", "read_output", "close"
            ],
            "description": "Operation to perform."
        }),
    );
    let str_fields = [
        ("session_id", "Managed session ID (optional when only one session is active, or custom name on launch/attach)."),
        ("command", "Executable path or command name for 'launch'."),
        ("cwd", "Working directory for 'launch'."),
        ("app_name", "Application or window title substring for 'attach' or direct targeting."),
        ("path", "Element tree path from 'inspect'/'find' (e.g. '0/1/3')."),
        ("root_path", "Subtree root path to drill into for 'inspect' or 'find'."),
        ("name", "Case-insensitive element name/label filter."),
        ("role", "Case-insensitive element role filter (e.g. 'push button', 'text', 'menu item', 'check box', 'slider', 'tab')."),
        ("text", "Text to set/type (for set_text/type_text) or text substring filter (for find)."),
        ("state", "Required accessible state filter for 'find' (e.g. 'showing', 'checked', 'focused', 'sensitive')."),
        ("action_name", "Specific AT-SPI action name to invoke on 'click' (e.g. 'click', 'toggle', 'expand or contract')."),
        ("key", "Key or shortcut for 'press_key' (e.g. 'Return', 'Escape', 'Tab', 'Ctrl+s', 'Alt+F4')."),
        ("filename", "Optional PNG filename for 'screenshot'."),
    ];
    for (k, desc) in str_fields {
        props.insert(k.into(), json!({ "type": "string", "description": desc }));
    }
    let int_fields = [
        ("pid", "Process ID for 'attach' or direct targeting."),
        ("index", "0-based match index when multiple elements match name/role/text (default 0)."),
        ("x", "X coordinate for click_at or drag start."),
        ("y", "Y coordinate for click_at or drag start."),
        ("to_x", "Destination X coordinate for 'drag'."),
        ("to_y", "Destination Y coordinate for 'drag'."),
        ("steps", "Interpolation steps for 'drag' (default 12)."),
        ("delta_y", "Vertical scroll wheel ticks for 'scroll' (positive = up, negative = down, default -3)."),
        ("child_index", "0-based child index for 'select' on a container."),
        ("max_depth", "Max tree depth for 'inspect' (default 5, max 16) or 'find' (default 14)."),
        ("max_nodes", "Max nodes returned by 'inspect' (default 200, max 1000) or matches by 'find' (default 30)."),
        ("wait_ms", "Milliseconds to wait on 'launch' (default 1500) or 'wait' (default 500, max 10000)."),
    ];
    for (k, desc) in int_fields {
        props.insert(k.into(), json!({ "type": "integer", "description": desc }));
    }
    let bool_fields = [
        ("force_mouse", "If true on 'click', synthesize a mouse click at the element center instead of invoking the AT-SPI action."),
        ("relative_to_window", "Interpret x/y/to_x/to_y relative to the target window's top-left corner."),
        ("visible_only", "For 'inspect' (default true) or 'find' (default false): limit to showing elements."),
        ("clear_output", "Clear buffered stdout/stderr after 'read_output'."),
        ("force", "Force-kill (SIGKILL) on 'close'."),
    ];
    for (k, desc) in bool_fields {
        props.insert(k.into(), json!({ "type": "boolean", "description": desc }));
    }
    props.insert(
        "args".into(),
        json!({ "type": "array", "items": { "type": "string" }, "description": "Command-line arguments for 'launch'." }),
    );
    props.insert(
        "env".into(),
        json!({ "type": "object", "additionalProperties": { "type": "string" }, "description": "Extra environment variables for 'launch'." }),
    );
    props.insert(
        "button".into(),
        json!({ "type": "string", "enum": ["left", "right", "middle", "double"], "description": "Mouse button for click/click_at/drag (default 'left')." }),
    );
    props.insert(
        "input_backend".into(),
        json!({
            "type": "string",
            "enum": ["auto", "uinput", "portal", "atspi", "xdotool"],
            "description": "Input injection backend for raw mouse/drag/scroll/keyboard actions (default 'auto': prefers /dev/uinput then XDG RemoteDesktop Portal on Wayland, or AT-SPI/xdotool on X11)."
        }),
    );
    props.insert(
        "value".into(),
        json!({ "type": "number", "description": "Numeric value for 'set_value' (sliders, spinbuttons, scrollbars)." }),
    );

    vec![json!({
        "type": "function",
        "function": {
            "name": "gui_app",
            "description": "Launch, attach to, browse UI elements of, and control external desktop GUI executables (GTK, Qt, wxWidgets, Electron, AccessKit, SDL/OpenGL/Vulkan, etc. via AT-SPI2 + Wayland /dev/uinput & XDG RemoteDesktop Portal + X11 fallback). \
Use 'launch' to start a GUI executable and keep it running across tool calls, 'attach' to target an already-running GUI app, 'list_apps' to see running GUI apps, sessions, and available input backends, \
'inspect' to browse the accessible widget tree (returns paths like '0/2/1', roles, names, text, states, bounds, actions, child_count; pass root_path to drill deeper), \
'find' to search elements by name/role/text/state, 'click' to activate/click an element, 'click_at', 'drag', or 'scroll' for coordinate mouse input (e.g. canvases), \
'focus', 'set_text', 'type_text', 'press_key', 'set_value', 'select', 'wait' (optionally waiting for an element to appear), 'screenshot' (captures the target window for visual inspection), \
'read_output' (stdout/stderr and running state), and 'close' to terminate a launched app.",
            "parameters": {
                "type": "object",
                "properties": Value::Object(props),
                "required": ["action"],
                "additionalProperties": false
            }
        }
    })]
}

pub fn execute(
    args: &Value,
    default_cwd: Option<&Path>,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(String),
    app_bridge: &mut dyn FnMut(AppToolRequest) -> Result<ToolOutput, String>,
) -> ToolOutput {
    let Some(action) = args.get("action").and_then(Value::as_str).map(str::trim) else {
        return ToolOutput::text(json!({"ok": false, "error": "gui_app requires 'action'."}).to_string());
    };

    if cancel.load(Ordering::Relaxed) {
        return ToolOutput::text(
            json!({"ok": false, "status": "cancelled", "cancelled": true, "message": "Cancelled by user."}).to_string(),
        );
    }

    match action {
        "list_apps" => action_list_apps(cancel),
        "launch" => action_launch(args, default_cwd, cancel, on_progress),
        "attach" => action_attach(args, cancel),
        "read_output" => action_read_output(args),
        "close" => action_close(args),
        "wait" => action_wait(args, cancel, on_progress),
        "screenshot" => action_screenshot(args, cancel, app_bridge),
        "inspect" | "find" | "click" | "click_at" | "drag" | "scroll" | "focus" | "set_text"
        | "type_text" | "press_key" | "set_value" | "select" => {
            action_atspi_command(action, args, cancel)
        }
        other => ToolOutput::text(
            json!({"ok": false, "error": format!("Unknown gui_app action '{other}'.")}).to_string(),
        ),
    }
}

fn action_list_apps(cancel: &AtomicBool) -> ToolOutput {
    let managed: Vec<Value> = if let Ok(mut mgr) = manager().lock() {
        mgr.sessions
            .values_mut()
            .map(|s| {
                let running = s.refresh_status();
                json!({
                    "session_id": s.id,
                    "pid": s.pid,
                    "app_name": s.app_name,
                    "command": s.command,
                    "args": s.args,
                    "running": running,
                    "exit_code": s.exit_code,
                    "managed_child": s.child.is_some(),
                })
            })
            .collect()
    } else {
        Vec::new()
    };

    let st = wayland_input::backend_status();
    let backends_json = json!({
        "wayland_session": st.wayland_session,
        "uinput_writable": st.uinput_writable,
        "uinput_active": st.uinput_active,
        "portal_active": st.portal_active,
    });

    let desktop = run_atspi_helper(&json!({"action": "list_apps"}), cancel);
    match desktop {
        Ok(mut v) => {
            if let Some(obj) = v.as_object_mut() {
                obj.insert("sessions".into(), Value::Array(managed));
                obj.insert("input_backends".into(), backends_json);
            }
            ToolOutput::text(v.to_string())
        }
        Err(err) => ToolOutput::text(
            json!({
                "ok": true,
                "sessions": managed,
                "desktop_apps": [],
                "input_backends": backends_json,
                "accessibility_warning": err,
            })
            .to_string(),
        ),
    }
}

fn action_launch(
    args: &Value,
    default_cwd: Option<&Path>,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(String),
) -> ToolOutput {
    let Some(raw_cmd) = args.get("command").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
        return ToolOutput::text(json!({"ok": false, "error": "launch requires a non-empty 'command'."}).to_string());
    };
    let cmd_args: Vec<String> = args
        .get("args")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
        .unwrap_or_default();
    let cwd = args
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| default_cwd.map(Path::to_path_buf));

    let resolved_cmd = resolve_executable(raw_cmd, cwd.as_deref());
    let mut command = Command::new(&resolved_cmd);
    command.args(&cmd_args);
    command.stdin(Stdio::null());
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    if let Some(dir) = &cwd {
        if dir.is_dir() {
            command.current_dir(dir);
        }
    }

    // Enable desktop accessibility bridges by default so GTK/Qt/wxWidgets/Electron expose their UI tree.
    let mut custom_env: HashMap<String, String> = HashMap::new();
    if let Some(env_obj) = args.get("env").and_then(Value::as_object) {
        for (k, v) in env_obj {
            if let Some(val) = v.as_str() {
                custom_env.insert(k.clone(), val.to_owned());
            }
        }
    }
    for (k, v) in [
        ("NO_AT_BRIDGE", "0"),
        ("GTK_MODULES", "gail:atk-bridge"),
        ("QT_ACCESSIBILITY", "1"),
        ("QT_LINUX_ACCESSIBILITY_ALWAYS_ON", "1"),
        ("ACCESSIBILITY_ENABLED", "1"),
    ] {
        if !custom_env.contains_key(k) && std::env::var_os(k).is_none() {
            command.env(k, v);
        }
    }
    for (k, v) in &custom_env {
        command.env(k, v);
    }

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }

    on_progress(format!("Launching GUI app `{raw_cmd}`…"));
    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => {
            return ToolOutput::text(
                json!({
                    "ok": false,
                    "error": format!("Failed to launch '{}': {e}", resolved_cmd.display())
                })
                .to_string(),
            );
        }
    };

    let pid = child.id();
    let stdout_buf = Arc::new(Mutex::new(String::new()));
    let stderr_buf = Arc::new(Mutex::new(String::new()));
    if let Some(out) = child.stdout.take() {
        spawn_log_reader(out, stdout_buf.clone());
    }
    if let Some(err) = child.stderr.take() {
        spawn_log_reader(err, stderr_buf.clone());
    }

    let wait_ms = args
        .get("wait_ms")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_LAUNCH_WAIT_MS)
        .min(MAX_WAIT_MS);

    let session_id = {
        let mut mgr = manager().lock().unwrap();
        let sid = mgr.alloc_id(args.get("session_id").and_then(Value::as_str));
        mgr.sessions.insert(
            sid.clone(),
            GuiSession {
                id: sid.clone(),
                pid,
                app_name: None,
                command: resolved_cmd.to_string_lossy().into_owned(),
                args: cmd_args.clone(),
                child: Some(child),
                stdout: stdout_buf.clone(),
                stderr: stderr_buf.clone(),
                exit_code: None,
            },
        );
        sid
    };

    // Wait briefly for the app to create a window (or detect an early exit/crash).
    let deadline = Instant::now() + Duration::from_millis(wait_ms);
    let mut discovered_app: Option<Value> = None;
    let mut still_running = true;
    let mut exit_code = None;
    let mut last_probe = Instant::now() - Duration::from_secs(1);

    while Instant::now() < deadline {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        {
            let mut mgr = manager().lock().unwrap();
            if let Some(s) = mgr.sessions.get_mut(&session_id) {
                still_running = s.refresh_status();
                exit_code = s.exit_code;
            }
        }
        if !still_running {
            break;
        }
        if last_probe.elapsed() >= Duration::from_millis(250) {
            last_probe = Instant::now();
            if let Ok(v) = run_atspi_helper(&json!({"action": "probe_app", "pid": pid}), cancel) {
                if v.get("found").and_then(Value::as_bool) == Some(true) {
                    if let Some(name) = v.get("app_name").and_then(Value::as_str) {
                        if let Ok(mut mgr) = manager().lock() {
                            if let Some(s) = mgr.sessions.get_mut(&session_id) {
                                s.app_name = Some(name.to_owned());
                            }
                        }
                    }
                    discovered_app = Some(v);
                    break;
                }
            }
        }
        thread::sleep(Duration::from_millis(50));
    }

    // Final status check
    let (stdout, stderr) = {
        let mut mgr = manager().lock().unwrap();
        if let Some(s) = mgr.sessions.get_mut(&session_id) {
            still_running = s.refresh_status();
            exit_code = s.exit_code;
            s.read_logs(false)
        } else {
            (String::new(), String::new())
        }
    };

    let mut resp = json!({
        "ok": still_running,
        "session_id": session_id,
        "pid": pid,
        "command": resolved_cmd.to_string_lossy(),
        "running": still_running,
        "exit_code": exit_code,
        "stdout": tail_chars(&stdout, 4000),
        "stderr": tail_chars(&stderr, 4000),
    });
    if let Some(info) = discovered_app {
        if let Some(obj) = resp.as_object_mut() {
            if let Some(n) = info.get("app_name") {
                obj.insert("app_name".into(), n.clone());
            }
            if let Some(w) = info.get("windows") {
                let any_active = w.as_array().is_some_and(|arr| {
                    arr.iter().any(|win| {
                        win.get("states")
                            .and_then(Value::as_array)
                            .is_some_and(|st| st.iter().any(|s| s.as_str() == Some("active")))
                    })
                });
                obj.insert("windows".into(), w.clone());
                obj.insert("window_in_foreground".into(), json!(any_active));
                if !any_active {
                    obj.insert(
                        "visibility_note".into(),
                        json!("The application window is open but currently behind Umbra (not foreground active, e.g. due to Wayland focus-stealing prevention). Tell the user it may be behind Umbra / reachable via Alt+Tab rather than claiming it is visible on top."),
                    );
                }
            }
        }
    } else if still_running {
        if let Some(obj) = resp.as_object_mut() {
            obj.insert(
                "note".into(),
                json!("Process is running, but no AT-SPI window was detected within wait_ms. Call wait or inspect once the UI finishes initializing."),
            );
        }
    }
    ToolOutput::text(resp.to_string())
}

fn action_attach(args: &Value, cancel: &AtomicBool) -> ToolOutput {
    let pid_arg = args.get("pid").and_then(Value::as_u64).map(|p| p as u32);
    let name_arg = args
        .get("app_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    if pid_arg.is_none() && name_arg.is_none() {
        return ToolOutput::text(
            json!({"ok": false, "error": "attach requires 'pid' or 'app_name'."}).to_string(),
        );
    }

    let probe = run_atspi_helper(
        &json!({
            "action": "probe_app",
            "pid": pid_arg,
            "app_name": name_arg,
        }),
        cancel,
    );

    let (resolved_pid, resolved_name, windows) = match probe {
        Ok(v) if v.get("found").and_then(Value::as_bool) == Some(true) => (
            v.get("pid").and_then(Value::as_u64).map(|p| p as u32).or(pid_arg).unwrap_or(0),
            v.get("app_name").and_then(Value::as_str).map(str::to_owned).or(name_arg),
            v.get("windows").cloned().unwrap_or_else(|| json!([])),
        ),
        Ok(v) => {
            if let Some(pid) = pid_arg.filter(|p| pid_is_alive(*p)) {
                (pid, name_arg, json!([]))
            } else {
                let err = v
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("No matching running GUI application found.");
                return ToolOutput::text(json!({"ok": false, "error": err}).to_string());
            }
        }
        Err(err) => {
            if let Some(pid) = pid_arg.filter(|p| pid_is_alive(*p)) {
                (pid, name_arg, json!([]))
            } else {
                return ToolOutput::text(json!({"ok": false, "error": err}).to_string());
            }
        }
    };

    let mut mgr = manager().lock().unwrap();
    let sid = mgr.alloc_id(args.get("session_id").and_then(Value::as_str));
    mgr.sessions.insert(
        sid.clone(),
        GuiSession {
            id: sid.clone(),
            pid: resolved_pid,
            app_name: resolved_name.clone(),
            command: resolved_name.clone().unwrap_or_else(|| format!("pid:{resolved_pid}")),
            args: Vec::new(),
            child: None,
            stdout: Arc::new(Mutex::new(String::new())),
            stderr: Arc::new(Mutex::new(String::new())),
            exit_code: None,
        },
    );

    ToolOutput::text(
        json!({
            "ok": true,
            "session_id": sid,
            "pid": resolved_pid,
            "app_name": resolved_name,
            "windows": windows,
        })
        .to_string(),
    )
}

fn action_read_output(args: &Value) -> ToolOutput {
    let clear = args.get("clear_output").and_then(Value::as_bool).unwrap_or(false);
    let mut mgr = manager().lock().unwrap();
    let target = match mgr.resolve_target(args) {
        Ok(t) => t,
        Err(e) => return ToolOutput::text(json!({"ok": false, "error": e}).to_string()),
    };
    let Some(sid) = target.session_id else {
        return ToolOutput::text(
            json!({"ok": false, "error": "read_output requires a managed session_id launched by gui_app."}).to_string(),
        );
    };
    let Some(sess) = mgr.sessions.get_mut(&sid) else {
        return ToolOutput::text(json!({"ok": false, "error": format!("Session '{sid}' not found.")}).to_string());
    };
    let running = sess.refresh_status();
    let (stdout, stderr) = sess.read_logs(clear);
    ToolOutput::text(
        json!({
            "ok": true,
            "session_id": sid,
            "pid": sess.pid,
            "running": running,
            "exit_code": sess.exit_code,
            "stdout": tail_chars(&stdout, 10_000),
            "stderr": tail_chars(&stderr, 10_000),
        })
        .to_string(),
    )
}

fn action_close(args: &Value) -> ToolOutput {
    let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
    let mut mgr = manager().lock().unwrap();
    let target = match mgr.resolve_target(args) {
        Ok(t) => t,
        Err(e) => return ToolOutput::text(json!({"ok": false, "error": e}).to_string()),
    };
    if let Some(sid) = target.session_id {
        if let Some(mut sess) = mgr.sessions.remove(&sid) {
            let was_child = sess.child.is_some();
            sess.terminate(force);
            return ToolOutput::text(
                json!({
                    "ok": true,
                    "session_id": sid,
                    "pid": sess.pid,
                    "terminated": was_child || force,
                    "detached_only": !was_child && !force,
                    "exit_code": sess.exit_code,
                })
                .to_string(),
            );
        }
    }
    if let Some(pid) = target.pid {
        if force {
            terminate_process_tree(pid, true);
            return ToolOutput::text(json!({"ok": true, "pid": pid, "terminated": true}).to_string());
        }
    }
    ToolOutput::text(json!({"ok": false, "error": "No matching session found to close."}).to_string())
}

fn action_wait(
    args: &Value,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(String),
) -> ToolOutput {
    let wait_ms = args
        .get("wait_ms")
        .and_then(Value::as_u64)
        .unwrap_or(500)
        .min(MAX_WAIT_MS);
    let has_filter = args.get("name").and_then(Value::as_str).is_some()
        || args.get("role").and_then(Value::as_str).is_some()
        || args.get("text").and_then(Value::as_str).is_some()
        || args.get("path").and_then(Value::as_str).is_some();

    let deadline = Instant::now() + Duration::from_millis(wait_ms);
    if !has_filter {
        on_progress(format!("Waiting {wait_ms} ms…"));
        while Instant::now() < deadline {
            if cancel.load(Ordering::Relaxed) {
                return ToolOutput::text(
                    json!({"ok": false, "status": "cancelled", "cancelled": true}).to_string(),
                );
            }
            thread::sleep(Duration::from_millis(40));
        }
        return ToolOutput::text(json!({"ok": true, "waited_ms": wait_ms}).to_string());
    }

    let target = {
        let mut mgr = manager().lock().unwrap();
        match mgr.resolve_target(args) {
            Ok(t) => t,
            Err(e) => return ToolOutput::text(json!({"ok": false, "error": e}).to_string()),
        }
    };

    on_progress("Waiting for UI element…".to_owned());
    loop {
        if cancel.load(Ordering::Relaxed) {
            return ToolOutput::text(
                json!({"ok": false, "status": "cancelled", "cancelled": true}).to_string(),
            );
        }
        let mut req = args.clone();
        if let Some(obj) = req.as_object_mut() {
            obj.insert("action".into(), json!("find"));
            if let Some(pid) = target.pid {
                obj.insert("pid".into(), json!(pid));
            }
            if let Some(name) = &target.app_name {
                obj.entry("app_name".to_owned()).or_insert_with(|| json!(name));
            }
        }
        if let Ok(v) = run_atspi_helper(&req, cancel) {
            if let Some(matches) = v.get("matches").and_then(Value::as_array) {
                if !matches.is_empty() {
                    return ToolOutput::text(
                        json!({
                            "ok": true,
                            "found": true,
                            "matches": matches,
                        })
                        .to_string(),
                    );
                }
            }
        }
        if Instant::now() >= deadline {
            return ToolOutput::text(
                json!({
                    "ok": false,
                    "found": false,
                    "error": format!("Timed out after {wait_ms} ms waiting for matching UI element."),
                })
                .to_string(),
            );
        }
        thread::sleep(Duration::from_millis(150));
    }
}

fn action_screenshot(
    args: &Value,
    cancel: &AtomicBool,
    app_bridge: &mut dyn FnMut(AppToolRequest) -> Result<ToolOutput, String>,
) -> ToolOutput {
    let target = {
        let mut mgr = manager().lock().unwrap();
        match mgr.resolve_target(args) {
            Ok(t) => t,
            Err(e) => return ToolOutput::text(json!({"ok": false, "error": e}).to_string()),
        }
    };

    // Focus the target window and fetch its bounds + screen size so we can crop cleanly.
    let mut focus_req = json!({"action": "focus"});
    if let Some(obj) = focus_req.as_object_mut() {
        if let Some(pid) = target.pid {
            obj.insert("pid".into(), json!(pid));
        }
        if let Some(name) = &target.app_name {
            obj.insert("app_name".into(), json!(name));
        }
    }
    let focus_info = run_atspi_helper(&focus_req, cancel).ok();
    let bounds: Option<(i32, i32, i32, i32)> = focus_info
        .as_ref()
        .and_then(|v| v.get("window_bounds").and_then(Value::as_array).cloned())
        .and_then(|arr| {
            if arr.len() == 4 {
                Some((
                    arr[0].as_i64()? as i32,
                    arr[1].as_i64()? as i32,
                    arr[2].as_i64()? as i32,
                    arr[3].as_i64()? as i32,
                ))
            } else {
                None
            }
        })
        .filter(|(_, _, w, h)| *w > 0 && *h > 0);
    let screen_size: Option<(i32, i32)> = focus_info
        .as_ref()
        .and_then(|v| v.get("screen_size").and_then(Value::as_array).cloned())
        .and_then(|arr| {
            if arr.len() == 2 {
                let w = arr[0].as_i64()? as i32;
                let h = arr[1].as_i64()? as i32;
                (w > 0 && h > 0).then_some((w, h))
            } else {
                None
            }
        });

    thread::sleep(Duration::from_millis(120));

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
            let label = target.session_id.as_deref().unwrap_or("gui_app");
            format!("{label}_{secs}.png")
        });
    let save_path = shots_dir.join(filename);
    let path_str = save_path.to_string_lossy().into_owned();

    // Try XDG Screenshot Portal first on Linux Wayland (works on GNOME 41+ where
    // org.gnome.Shell.Screenshot is restricted), then fall back to CLI/D-Bus tools.
    if cfg!(target_os = "linux") {
        let mut portal_err: Option<String> = None;
        if wayland_input::is_wayland_session() {
            match wayland_input::capture_portal_screenshot(&save_path, bounds, screen_size) {
                Ok(()) => {
                    if let Ok(att) = ImageAttachment::from_file(&save_path) {
                        return ToolOutput {
                            content: json!({
                                "ok": true,
                                "session_id": target.session_id,
                                "pid": target.pid,
                                "path": path_str,
                                "method": "xdg_screenshot_portal",
                                "bounds": bounds.map(|(x, y, w, h)| json!([x, y, w, h])),
                            })
                            .to_string(),
                            attached_image: Some(att),
                        };
                    }
                }
                Err(e) => portal_err = Some(e),
            }
        }

        let mut attempts: Vec<(&str, Vec<String>)> = Vec::new();
        if let Some((x, y, w, h)) = bounds {
            attempts.push((
                "gdbus",
                vec![
                    "call".into(),
                    "--session".into(),
                    "--dest".into(),
                    "org.gnome.Shell.Screenshot".into(),
                    "--object-path".into(),
                    "/org/gnome/Shell/Screenshot".into(),
                    "--method".into(),
                    "org.gnome.Shell.Screenshot.ScreenshotArea".into(),
                    x.to_string(),
                    y.to_string(),
                    w.to_string(),
                    h.to_string(),
                    "false".into(),
                    path_str.clone(),
                ],
            ));
            attempts.push(("grim", vec!["-g".into(), format!("{x},{y} {w}x{h}"), path_str.clone()]));
            attempts.push((
                "import",
                vec![
                    "-window".into(),
                    "root".into(),
                    "-crop".into(),
                    format!("{w}x{h}+{x}+{y}"),
                    "+repage".into(),
                    path_str.clone(),
                ],
            ));
        }
        attempts.push((
            "gdbus",
            vec![
                "call".into(),
                "--session".into(),
                "--dest".into(),
                "org.gnome.Shell.Screenshot".into(),
                "--object-path".into(),
                "/org/gnome/Shell/Screenshot".into(),
                "--method".into(),
                "org.gnome.Shell.Screenshot.ScreenshotWindow".into(),
                "true".into(),
                "false".into(),
                "false".into(),
                path_str.clone(),
            ],
        ));
        attempts.push(("gnome-screenshot", vec!["-w".into(), "-f".into(), path_str.clone()]));
        attempts.push(("scrot", vec!["-u".into(), path_str.clone()]));

        for (cmd, cmd_args) in attempts {
            if let Ok(st) = Command::new(cmd)
                .args(&cmd_args)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
            {
                if st.success() && save_path.is_file() {
                    if let Ok(att) = ImageAttachment::from_file(&save_path) {
                        return ToolOutput {
                            content: json!({
                                "ok": true,
                                "session_id": target.session_id,
                                "pid": target.pid,
                                "path": path_str,
                                "bounds": bounds.map(|(x, y, w, h)| json!([x, y, w, h])),
                            })
                            .to_string(),
                            attached_image: Some(att),
                        };
                    }
                }
            }
        }

        // Non-Wayland fallback: try XDG Screenshot Portal as well.
        if !wayland_input::is_wayland_session()
            && wayland_input::capture_portal_screenshot(&save_path, bounds, screen_size).is_ok()
        {
            if let Ok(att) = ImageAttachment::from_file(&save_path) {
                return ToolOutput {
                    content: json!({
                        "ok": true,
                        "session_id": target.session_id,
                        "pid": target.pid,
                        "path": path_str,
                        "method": "xdg_screenshot_portal",
                        "bounds": bounds.map(|(x, y, w, h)| json!([x, y, w, h])),
                    })
                    .to_string(),
                    attached_image: Some(att),
                };
            }
        }

        if let Some(err) = portal_err {
            return ToolOutput::text(
                json!({
                    "ok": false,
                    "error": format!("Screenshot capture failed: {err}")
                })
                .to_string(),
            );
        }
    }

    // Fallback: full screen capture via Umbra's app bridge.
    match app_bridge(AppToolRequest::ScreenshotScreen { save_path }) {
        Ok(out) => out,
        Err(e) => ToolOutput::text(json!({"ok": false, "error": e}).to_string()),
    }
}

fn action_atspi_command(action: &str, args: &Value, cancel: &AtomicBool) -> ToolOutput {
    let backend = InputBackend::parse(args.get("input_backend").and_then(Value::as_str));
    let prefer_native_input = matches!(backend, InputBackend::Uinput | InputBackend::Portal)
        || (backend == InputBackend::Auto && wayland_input::is_wayland_session());

    // Raw coordinate / keyboard actions can work even without targeting a specific AT-SPI app
    // (for example, SDL2/OpenGL/Vulkan windows that do not register on AT-SPI).
    let has_selector = args.get("path").and_then(Value::as_str).is_some()
        || args.get("name").and_then(Value::as_str).is_some()
        || args.get("role").and_then(Value::as_str).is_some();
    let rel_window = args
        .get("relative_to_window")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let can_run_without_atspi = !has_selector
        && !rel_window
        && matches!(action, "click_at" | "drag" | "scroll" | "press_key" | "type_text");

    let target = {
        let mut mgr = manager().lock().unwrap();
        match mgr.resolve_target(args) {
            Ok(t) => Some(t),
            Err(_) if can_run_without_atspi && prefer_native_input => None,
            Err(e) => return ToolOutput::text(json!({"ok": false, "error": e}).to_string()),
        }
    };
    if let Some(t) = &target {
        if !t.running {
            return ToolOutput::text(
                json!({
                    "ok": false,
                    "error": "Target GUI process is no longer running. Use read_output to inspect its stdout/stderr or launch it again.",
                    "session_id": t.session_id,
                    "pid": t.pid,
                })
                .to_string(),
            );
        }
    }

    let mut payload = args.clone();
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("action".into(), json!(action));
        if prefer_native_input {
            obj.insert("defer_input".into(), json!(true));
        }
        if let Some(t) = &target {
            if let Some(pid) = t.pid {
                obj.insert("pid".into(), json!(pid));
            }
            if let Some(name) = &t.app_name {
                obj.entry("app_name".to_owned()).or_insert_with(|| json!(name));
            }
        }
    }

    let sid = target.as_ref().and_then(|t| t.session_id.clone());

    if target.is_none() && can_run_without_atspi && prefer_native_input {
        return execute_direct_wayland_input(action, args, None, sid.as_deref(), backend);
    }

    match run_atspi_helper(&payload, cancel) {
        Ok(mut v) => {
            if let Some(deferred) = v.get("deferred").and_then(Value::as_str).map(str::to_owned) {
                let mut res = execute_deferred_wayland_input(&deferred, &v, sid.as_deref(), backend);
                // In auto mode, if native Wayland backends failed, retry legacy AT-SPI/xdotool.
                if backend == InputBackend::Auto
                    && serde_json::from_str::<Value>(&res.content)
                        .ok()
                        .and_then(|j| j.get("ok").and_then(Value::as_bool))
                        != Some(true)
                {
                    if let Some(obj) = payload.as_object_mut() {
                        obj.insert("defer_input".into(), json!(false));
                    }
                    if let Ok(mut fallback) = run_atspi_helper(&payload, cancel) {
                        if fallback.get("ok").and_then(Value::as_bool) == Some(true) {
                            if let Some(obj) = fallback.as_object_mut() {
                                if let Some(s) = &sid {
                                    obj.insert("session_id".into(), json!(s));
                                }
                            }
                            res = ToolOutput::text(fallback.to_string());
                        }
                    }
                }
                return res;
            }
            // If AT-SPI couldn't find the app on the bus, still allow direct screen-space Wayland input.
            if v.get("ok").and_then(Value::as_bool) != Some(true)
                && can_run_without_atspi
                && prefer_native_input
            {
                return execute_direct_wayland_input(action, args, None, sid.as_deref(), backend);
            }
            if let Some(obj) = v.as_object_mut() {
                if let Some(s) = sid {
                    obj.insert("session_id".into(), json!(s));
                }
            }
            ToolOutput::text(v.to_string())
        }
        Err(e) => {
            if can_run_without_atspi && prefer_native_input {
                return execute_direct_wayland_input(action, args, None, sid.as_deref(), backend);
            }
            ToolOutput::text(json!({"ok": false, "error": e}).to_string())
        }
    }
}

fn parse_screen_size(val: Option<&Value>) -> (i32, i32) {
    if let Some(arr) = val.and_then(Value::as_array) {
        if arr.len() == 2 {
            let w = arr[0].as_i64().unwrap_or(0) as i32;
            let h = arr[1].as_i64().unwrap_or(0) as i32;
            if w > 0 && h > 0 {
                return (w, h);
            }
        }
    }
    detect_screen_size().unwrap_or((1920, 1080))
}

fn detect_screen_size() -> Option<(i32, i32)> {
    // Fast query via Gdk.Display or xrandr on Linux.
    if cfg!(target_os = "linux") {
        if let Ok(out) = Command::new("python3")
            .args([
                "-c",
                "import gi; gi.require_version('Gdk','3.0'); from gi.repository import Gdk; d=Gdk.Display.get_default(); \
                 n=d.get_n_monitors() if d else 0; gs=[d.get_monitor(i).get_geometry() for i in range(n)]; \
                 print(max(g.x+g.width for g in gs), max(g.y+g.height for g in gs)) if gs else None",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
        {
            if out.status.success() {
                let s = String::from_utf8_lossy(&out.stdout);
                let mut parts = s.split_whitespace();
                if let (Some(w), Some(h)) = (parts.next(), parts.next()) {
                    if let (Ok(wi), Ok(hi)) = (w.parse::<i32>(), h.parse::<i32>()) {
                        if wi > 0 && hi > 0 {
                            return Some((wi, hi));
                        }
                    }
                }
            }
        }
    }
    None
}

fn execute_deferred_wayland_input(
    deferred: &str,
    v: &Value,
    sid: Option<&str>,
    backend: InputBackend,
) -> ToolOutput {
    let (sw, sh) = parse_screen_size(v.get("screen_size"));
    let element = v.get("element").cloned();
    match deferred {
        "click_at" => {
            let x = v["x"].as_i64().unwrap_or(0) as i32;
            let y = v["y"].as_i64().unwrap_or(0) as i32;
            let button = v["button"].as_str().unwrap_or("left");
            match wayland_input::click_at(x, y, sw, sh, button, backend) {
                Ok(used) => ToolOutput::text(
                    json!({
                        "ok": true,
                        "session_id": sid,
                        "method": format!("mouse_{used}"),
                        "clicked_at": [x, y],
                        "button": button,
                        "screen_size": [sw, sh],
                        "element": element,
                    })
                    .to_string(),
                ),
                Err(e) => ToolOutput::text(json!({"ok": false, "session_id": sid, "error": e}).to_string()),
            }
        }
        "drag" => {
            let x1 = v["x"].as_i64().unwrap_or(0) as i32;
            let y1 = v["y"].as_i64().unwrap_or(0) as i32;
            let x2 = v["to_x"].as_i64().unwrap_or(0) as i32;
            let y2 = v["to_y"].as_i64().unwrap_or(0) as i32;
            let steps = v["steps"].as_u64().unwrap_or(12) as usize;
            let button = v["button"].as_str().unwrap_or("left");
            match wayland_input::drag(x1, y1, x2, y2, sw, sh, steps, button, backend) {
                Ok(used) => ToolOutput::text(
                    json!({
                        "ok": true,
                        "session_id": sid,
                        "method": format!("drag_{used}"),
                        "from": [x1, y1],
                        "to": [x2, y2],
                        "button": button,
                        "screen_size": [sw, sh],
                    })
                    .to_string(),
                ),
                Err(e) => ToolOutput::text(json!({"ok": false, "session_id": sid, "error": e}).to_string()),
            }
        }
        "scroll" => {
            let x = v.get("x").and_then(Value::as_i64).map(|n| n as i32);
            let y = v.get("y").and_then(Value::as_i64).map(|n| n as i32);
            let delta_y = v["delta_y"].as_i64().unwrap_or(-3) as i32;
            match wayland_input::scroll(x, y, sw, sh, delta_y, backend) {
                Ok(used) => ToolOutput::text(
                    json!({
                        "ok": true,
                        "session_id": sid,
                        "method": format!("scroll_{used}"),
                        "at": x.zip(y).map(|(px, py)| json!([px, py])),
                        "delta_y": delta_y,
                    })
                    .to_string(),
                ),
                Err(e) => ToolOutput::text(json!({"ok": false, "session_id": sid, "error": e}).to_string()),
            }
        }
        "press_key" => {
            let key = v["key"].as_str().unwrap_or("");
            match wayland_input::press_key(key, backend) {
                Ok(used) => ToolOutput::text(
                    json!({
                        "ok": true,
                        "session_id": sid,
                        "method": format!("key_{used}"),
                        "key": key,
                        "path": v.get("path"),
                    })
                    .to_string(),
                ),
                Err(e) => ToolOutput::text(json!({"ok": false, "session_id": sid, "error": e}).to_string()),
            }
        }
        "type_text" => {
            let text = v["text"].as_str().unwrap_or("");
            match wayland_input::type_text(text, backend) {
                Ok(used) => ToolOutput::text(
                    json!({
                        "ok": true,
                        "session_id": sid,
                        "method": format!("type_{used}"),
                        "path": v.get("path"),
                    })
                    .to_string(),
                ),
                Err(e) => ToolOutput::text(json!({"ok": false, "session_id": sid, "error": e}).to_string()),
            }
        }
        "set_text" => {
            let text = v["text"].as_str().unwrap_or("");
            let _ = wayland_input::press_key("Ctrl+a", backend);
            let _ = wayland_input::press_key("BackSpace", backend);
            match wayland_input::type_text(text, backend) {
                Ok(used) => ToolOutput::text(
                    json!({
                        "ok": true,
                        "session_id": sid,
                        "method": format!("set_text_{used}"),
                        "element": element,
                    })
                    .to_string(),
                ),
                Err(e) => ToolOutput::text(json!({"ok": false, "session_id": sid, "error": e}).to_string()),
            }
        }
        other => ToolOutput::text(
            json!({"ok": false, "error": format!("Unknown deferred Wayland action '{other}'.")}).to_string(),
        ),
    }
}

fn execute_direct_wayland_input(
    action: &str,
    args: &Value,
    screen_size: Option<&Value>,
    sid: Option<&str>,
    backend: InputBackend,
) -> ToolOutput {
    let mut synthesized = args.clone();
    if let Some(obj) = synthesized.as_object_mut() {
        if let Some(sz) = screen_size {
            obj.insert("screen_size".into(), sz.clone());
        }
        if action == "click_at" && (args.get("x").is_none() || args.get("y").is_none()) {
            return ToolOutput::text(json!({"ok": false, "error": "click_at requires 'x' and 'y'."}).to_string());
        }
        if action == "drag"
            && (args.get("x").is_none()
                || args.get("y").is_none()
                || args.get("to_x").is_none()
                || args.get("to_y").is_none())
        {
            return ToolOutput::text(
                json!({"ok": false, "error": "drag requires 'x', 'y', 'to_x', and 'to_y'."}).to_string(),
            );
        }
        if action == "press_key" && args.get("key").and_then(Value::as_str).is_none() {
            return ToolOutput::text(json!({"ok": false, "error": "press_key requires 'key'."}).to_string());
        }
        if action == "type_text" && args.get("text").and_then(Value::as_str).is_none() {
            return ToolOutput::text(json!({"ok": false, "error": "type_text requires 'text'."}).to_string());
        }
    }
    execute_deferred_wayland_input(action, &synthesized, sid, backend)
}

fn run_atspi_helper(payload: &Value, cancel: &AtomicBool) -> Result<Value, String> {
    if !cfg!(target_os = "linux") {
        return Err("External GUI element inspection is currently implemented for Linux (AT-SPI2 / X11).".into());
    }

    let mut cmd = Command::new("python3");
    cmd.args(["-c", ATSPI_HELPER_PY]);
    cmd.stdin(Stdio::piped());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to invoke python3 for GUI automation helper: {e}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        let bytes = serde_json::to_vec(payload).map_err(|e| format!("JSON encode error: {e}"))?;
        let _ = stdin.write_all(&bytes);
    }

    let stdout_handle = child.stdout.take().map(|mut r| {
        thread::spawn(move || {
            let mut buf = String::new();
            let _ = r.read_to_string(&mut buf);
            buf
        })
    });
    let stderr_handle = child.stderr.take().map(|mut r| {
        thread::spawn(move || {
            let mut buf = String::new();
            let _ = r.read_to_string(&mut buf);
            buf
        })
    });

    let deadline = Instant::now() + Duration::from_secs(HELPER_TIMEOUT_SECS);
    let mut timed_out = false;
    let mut cancelled = false;
    let status = loop {
        if cancel.load(Ordering::Relaxed) {
            cancelled = true;
            terminate_process_tree(child.id(), true);
            let _ = child.kill();
            break child.wait();
        }
        match child.try_wait() {
            Ok(Some(st)) => break Ok(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    terminate_process_tree(child.id(), true);
                    let _ = child.kill();
                    break child.wait();
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(e) => break Err(e),
        }
    };

    let stdout = stdout_handle.and_then(|h| h.join().ok()).unwrap_or_default();
    let stderr = stderr_handle.and_then(|h| h.join().ok()).unwrap_or_default();

    if cancelled {
        return Err("Cancelled by user.".into());
    }
    if timed_out {
        return Err(format!("GUI accessibility query timed out after {HELPER_TIMEOUT_SECS}s."));
    }

    let trimmed = stdout.trim();
    if !trimmed.is_empty() {
        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
            return Ok(val);
        }
    }

    let status_desc = match status {
        Ok(st) => st.to_string(),
        Err(e) => e.to_string(),
    };
    let err_detail = stderr.trim();
    if err_detail.contains("AT-SPI") || err_detail.contains("accessibility bus") {
        Err(format!(
            "Could not connect to the Linux AT-SPI2 accessibility bus ({status_desc}): {err_detail}. Make sure the desktop accessibility service (at-spi-bus-launcher) is running."
        ))
    } else if err_detail.contains("No module named 'gi'") || err_detail.contains("Namespace Atspi not available") {
        Err(format!(
            "Python AT-SPI2 bindings are missing ({err_detail}). Install python3-gi and gir1.2-atspi-2.0."
        ))
    } else if !err_detail.is_empty() {
        Err(format!("GUI automation helper failed ({status_desc}): {err_detail}"))
    } else {
        Err(format!("GUI automation helper returned no JSON output ({status_desc})."))
    }
}

fn resolve_executable(raw: &str, cwd: Option<&Path>) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        return p.to_path_buf();
    }
    if raw.contains('/') || raw.contains('\\') {
        if let Some(dir) = cwd {
            let joined = dir.join(p);
            if joined.exists() {
                return joined;
            }
        }
    }
    PathBuf::from(raw)
}

fn spawn_log_reader<R: Read + Send + 'static>(mut reader: R, target: Arc<Mutex<String>>) {
    thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let text = String::from_utf8_lossy(&chunk[..n]);
                    if let Ok(mut buf) = target.lock() {
                        buf.push_str(&text);
                        if buf.len() > MAX_LOG_BYTES {
                            let drop_to = buf.len() - MAX_LOG_BYTES;
                            let cut = buf
                                .char_indices()
                                .find(|(i, _)| *i >= drop_to)
                                .map(|(i, _)| i)
                                .unwrap_or(buf.len());
                            buf.drain(..cut);
                        }
                    }
                }
            }
        }
    });
}

fn tail_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_owned();
    }
    let skip = count - max_chars;
    let start = s.char_indices().nth(skip).map(|(i, _)| i).unwrap_or(0);
    format!("… [truncated]\n{}", &s[start..])
}

#[cfg(unix)]
fn pid_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    Path::new(&format!("/proc/{pid}")).exists()
}

#[cfg(not(unix))]
fn pid_is_alive(pid: u32) -> bool {
    pid != 0
}

#[cfg(unix)]
fn terminate_process_tree(pid: u32, force: bool) {
    if pid == 0 {
        return;
    }
    let sig = if force { "-KILL" } else { "-TERM" };
    let neg = format!("-{pid}");
    let _ = Command::new("kill")
        .args([sig, &neg])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = Command::new("kill")
        .args([sig, &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(not(unix))]
fn terminate_process_tree(pid: u32, _force: bool) {
    if pid == 0 {
        return;
    }
    let _ = Command::new("taskkill")
        .args(["/F", "/T", "/PID", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

const ATSPI_HELPER_PY: &str = r#"
import json
import os
import shutil
import subprocess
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

INTERESTING_STATES = {
    "focused", "focusable", "active", "checked", "selected", "selectable",
    "expanded", "collapsed", "expandable", "sensitive", "enabled",
    "visible", "showing", "editable", "pressed", "modal", "read-only",
    "indeterminate", "busy", "armed",
}

CONTAINER_ROLES = {
    "application", "frame", "dialog", "window", "panel", "filler",
    "menu bar", "menu", "tool bar", "page tab list", "scroll pane",
    "split pane", "layered pane", "root pane", "viewport",
}

def respond(obj):
    sys.stdout.write(json.dumps(obj, ensure_ascii=False))
    sys.stdout.flush()
    sys.exit(0)

def descendant_pids(root_pid):
    pids = {int(root_pid)}
    if not os.path.isdir("/proc"):
        return pids
    children = {}
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        p = int(entry)
        try:
            with open(f"/proc/{p}/stat", "r", encoding="utf-8", errors="replace") as f:
                data = f.read()
            rparen = data.rfind(")")
            if rparen < 0:
                continue
            fields = data[rparen + 2:].split()
            if len(fields) >= 2:
                ppid = int(fields[1])
                children.setdefault(ppid, []).append(p)
        except Exception:
            continue
    stack = [int(root_pid)]
    while stack:
        cur = stack.pop()
        for ch in children.get(cur, ()):
            if ch not in pids:
                pids.add(ch)
                stack.append(ch)
    return pids

try:
    req = json.loads(sys.stdin.read() or "{}")
except Exception as exc:
    respond({"ok": False, "error": f"Invalid request JSON: {exc}"})

try:
    import gi
    gi.require_version("Atspi", "2.0")
    from gi.repository import Atspi
except Exception as exc:
    respond({"ok": False, "error": f"AT-SPI2 Python bindings unavailable: {exc}"})

# Guard against missing D-Bus session bus before Atspi.get_desktop() can abort via libdbind.
if not os.environ.get("DBUS_SESSION_BUS_ADDRESS") and not os.environ.get("AT_SPI_BUS_ADDRESS"):
    respond({
        "ok": False,
        "error": "No desktop D-Bus / AT-SPI session bus is available in this environment.",
    })

desktop = Atspi.get_desktop(0)
if desktop is None:
    respond({"ok": False, "error": "AT-SPI desktop object is unavailable."})

def safe_name(acc):
    try:
        return acc.get_name() or ""
    except Exception:
        return ""

def safe_role(acc):
    try:
        return acc.get_role_name() or ""
    except Exception:
        return ""

def safe_desc(acc):
    try:
        return acc.get_description() or ""
    except Exception:
        return ""

def safe_pid(acc):
    try:
        return int(acc.get_process_id())
    except Exception:
        return -1

def safe_child_count(acc):
    try:
        return max(0, int(acc.get_child_count()))
    except Exception:
        return 0

def safe_child(acc, idx):
    try:
        return acc.get_child_at_index(idx)
    except Exception:
        return None

def safe_states(acc):
    out = []
    try:
        ss = acc.get_state_set()
        if ss is not None:
            for st in ss.get_states():
                s = Atspi.StateType.value_nick if hasattr(Atspi.StateType, "value_nick") else None
                try:
                    name = st.value_nick
                except Exception:
                    name = str(st).lower().replace("_", "-")
                if name in INTERESTING_STATES:
                    out.append(name)
    except Exception:
        pass
    return out

def safe_bounds(acc):
    try:
        comp = acc.get_component_iface()
        if comp is None:
            return None
        ext = comp.get_extents(Atspi.CoordType.SCREEN)
        if ext is None:
            return None
        return [int(ext.x), int(ext.y), int(ext.width), int(ext.height)]
    except Exception:
        return None

def safe_text(acc, limit=240):
    try:
        ti = acc.get_text_iface()
        if ti is None:
            return None
        n = ti.get_character_count()
        if n <= 0:
            return ""
        txt = ti.get_text(0, min(n, limit))
        if n > limit:
            txt += "…"
        return txt
    except Exception:
        return None

def safe_actions(acc):
    out = []
    try:
        ai = acc.get_action_iface()
        if ai is None:
            return out
        n = ai.get_n_actions()
        for i in range(min(n, 12)):
            an = ai.get_action_name(i)
            if an:
                out.append(an)
    except Exception:
        pass
    return out

def safe_value(acc):
    try:
        vi = acc.get_value_iface()
        if vi is None:
            return None
        return {
            "current": vi.get_current_value(),
            "min": vi.get_minimum_value(),
            "max": vi.get_maximum_value(),
        }
    except Exception:
        return None

def node_summary(acc, path):
    item = {
        "path": path,
        "role": safe_role(acc),
        "name": safe_name(acc),
    }
    desc = safe_desc(acc)
    if desc and desc != item["name"]:
        item["description"] = desc[:160]
    txt = safe_text(acc)
    if txt is not None and txt != "" and txt != item["name"]:
        item["text"] = txt
    val = safe_value(acc)
    if val is not None:
        item["value"] = val
    states = safe_states(acc)
    if states:
        item["states"] = states
    bounds = safe_bounds(acc)
    if bounds and (bounds[2] > 0 or bounds[3] > 0):
        item["bounds"] = bounds
    actions = safe_actions(acc)
    if actions:
        item["actions"] = actions
    cc = safe_child_count(acc)
    if cc > 0:
        item["child_count"] = cc
    return item

def app_windows(app):
    wins = []
    for i in range(safe_child_count(app)):
        ch = safe_child(app, i)
        if ch is None:
            continue
        wins.append({
            "path": str(i),
            "name": safe_name(ch),
            "role": safe_role(ch),
            "bounds": safe_bounds(ch),
            "states": safe_states(ch),
        })
    return wins

def find_target_app(pid=None, app_name=None):
    pid_set = descendant_pids(pid) if pid is not None else set()
    needle = (app_name or "").strip().lower()
    fallback_by_name = None
    for i in range(safe_child_count(desktop)):
        app = safe_child(desktop, i)
        if app is None:
            continue
        apid = safe_pid(app)
        if pid_set and apid in pid_set:
            return app
        if needle:
            aname = safe_name(app).lower()
            if needle in aname:
                if fallback_by_name is None:
                    fallback_by_name = app
            else:
                for j in range(safe_child_count(app)):
                    w = safe_child(app, j)
                    if w is not None and needle in safe_name(w).lower():
                        if fallback_by_name is None:
                            fallback_by_name = app
                        break
    return fallback_by_name

def node_at_path(root, path_str):
    if not path_str:
        return root
    cur = root
    for part in str(path_str).strip("/").split("/"):
        if not part:
            continue
        try:
            idx = int(part)
        except ValueError:
            return None
        cur = safe_child(cur, idx)
        if cur is None:
            return None
    return cur

def primary_window(app):
    best = None
    for i in range(safe_child_count(app)):
        w = safe_child(app, i)
        if w is None:
            continue
        st = safe_states(w)
        if "active" in st:
            return w
        if best is None and "showing" in st:
            best = w
    return best or safe_child(app, 0)

def matches_filter(acc, name_f, role_f, text_f, state_f, visible_only):
    states = safe_states(acc)
    if visible_only and "showing" not in states:
        return False
    if state_f and state_f not in states:
        return False
    if role_f:
        role = safe_role(acc).lower()
        if role_f not in role:
            return False
    if name_f:
        nm = safe_name(acc).lower()
        desc = safe_desc(acc).lower()
        if name_f not in nm and name_f not in desc:
            return False
    if text_f:
        txt = (safe_text(acc, 1000) or "").lower()
        nm = safe_name(acc).lower()
        if text_f not in txt and text_f not in nm:
            return False
    return True

def search_tree(root, base_path, name_f, role_f, text_f, state_f, visible_only, max_depth, limit):
    matches = []
    visited = [0]
    max_scan = 4500

    def walk(acc, path, depth):
        if visited[0] >= max_scan or len(matches) >= limit * 3:
            return
        visited[0] += 1
        if path != "" and matches_filter(acc, name_f, role_f, text_f, state_f, visible_only):
            matches.append((acc, path))
        if depth >= max_depth:
            return
        cc = safe_child_count(acc)
        for i in range(cc):
            if visited[0] >= max_scan:
                break
            ch = safe_child(acc, i)
            if ch is None:
                continue
            cpath = f"{path}/{i}" if path else str(i)
            walk(ch, cpath, depth + 1)

    walk(root, base_path, 0)
    # Prefer showing elements first when visible_only is False.
    matches.sort(key=lambda pair: (0 if "showing" in safe_states(pair[0]) else 1))
    return matches[:limit], visited[0]

def resolve_element(app, req_obj):
    path = req_obj.get("path")
    if path is not None and str(path).strip() != "":
        el = node_at_path(app, str(path).strip())
        if el is None:
            return None, None, f"Element not found at path '{path}'."
        return el, str(path).strip(), None

    name_f = (req_obj.get("name") or "").strip().lower()
    role_f = (req_obj.get("role") or "").strip().lower()
    text_f = (req_obj.get("text") or "").strip().lower() if req_obj.get("action") == "find" else ""
    state_f = (req_obj.get("state") or "").strip().lower()
    if not name_f and not role_f and not text_f and not state_f:
        return None, None, "Specify 'path' or an element selector ('name', 'role', or 'state')."

    root_path = (req_obj.get("root_path") or "").strip()
    root = node_at_path(app, root_path) if root_path else app
    if root is None:
        return None, None, f"Root path '{root_path}' not found."
    idx = int(req_obj.get("index") or 0)
    matches, _ = search_tree(root, root_path, name_f, role_f, text_f, state_f, False, 14, max(idx + 5, 20))
    if idx < 0 or idx >= len(matches):
        return None, None, f"No element matched (name={name_f!r}, role={role_f!r}, index={idx})."
    return matches[idx][0], matches[idx][1], None

def synth_mouse(x, y, button="left"):
    ev_map = {"left": "b1c", "right": "b3c", "middle": "b2c", "double": "b1d"}
    ev = ev_map.get(button, "b1c")
    ok = False
    try:
        ok = bool(Atspi.generate_mouse_event(int(x), int(y), ev))
    except Exception:
        ok = False
    if ok:
        return True, "atspi"
    if shutil.which("xdotool"):
        xbtn = {"left": "1", "middle": "2", "right": "3"}.get(button, "1")
        cmd = ["xdotool", "mousemove", "--sync", str(int(x)), str(int(y))]
        if button == "double":
            cmd += ["click", "--repeat", "2", "--delay", "60", "1"]
        else:
            cmd += ["click", xbtn]
        if subprocess.run(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode == 0:
            return True, "xdotool"
    return False, "none"

def synth_drag(x1, y1, x2, y2, steps=12, button="left"):
    p_ev = {"left": "b1p", "middle": "b2p", "right": "b3p"}.get(button, "b1p")
    r_ev = {"left": "b1r", "middle": "b2r", "right": "b3r"}.get(button, "b1r")
    steps = max(2, min(int(steps), 100))
    try:
        if Atspi.generate_mouse_event(int(x1), int(y1), "abs") and Atspi.generate_mouse_event(int(x1), int(y1), p_ev):
            for i in range(1, steps + 1):
                nx = int(round(x1 + (x2 - x1) * (i / steps)))
                ny = int(round(y1 + (y2 - y1) * (i / steps)))
                Atspi.generate_mouse_event(nx, ny, "abs")
                time.sleep(0.012)
            Atspi.generate_mouse_event(int(x2), int(y2), r_ev)
            return True, "atspi"
    except Exception:
        pass
    if shutil.which("xdotool"):
        xbtn = {"left": "1", "middle": "2", "right": "3"}.get(button, "1")
        cmd = [
            "xdotool", "mousemove", "--sync", str(int(x1)), str(int(y1)),
            "mousedown", xbtn,
            "mousemove", "--sync", str(int(x2)), str(int(y2)),
            "mouseup", xbtn,
        ]
        if subprocess.run(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode == 0:
            return True, "xdotool"
    return False, "none"

def synth_key(key_spec):
    parts = [p.strip() for p in str(key_spec).split("+") if p.strip()]
    if not parts:
        return False, "Empty key specification."
    mods = parts[:-1]
    main = parts[-1]

    def to_sym(tok):
        low = tok.lower()
        if low in KEY_SYMS:
            return KEY_SYMS[low]
        if len(tok) == 1:
            return ord(tok)
        return None

    mod_syms = [to_sym(m) for m in mods]
    main_sym = to_sym(main)
    if main_sym is not None and all(s is not None for s in mod_syms):
        try:
            for ms in mod_syms:
                Atspi.generate_keyboard_event(ms, None, Atspi.KeySynthType.PRESS)
            ok = bool(Atspi.generate_keyboard_event(main_sym, None, Atspi.KeySynthType.SYM))
            for ms in reversed(mod_syms):
                Atspi.generate_keyboard_event(ms, None, Atspi.KeySynthType.RELEASE)
            if ok:
                return True, "atspi"
        except Exception:
            pass
    if shutil.which("xdotool"):
        xd = "+".join(
            {"ctrl": "ctrl", "control": "ctrl", "alt": "alt", "shift": "shift", "super": "super", "esc": "Escape", "enter": "Return"}.get(p.lower(), p)
            for p in parts
        )
        if subprocess.run(["xdotool", "key", "--clearmodifiers", xd], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode == 0:
            return True, "xdotool"
    return False, f"Could not synthesize key '{key_spec}'."

def focus_window_or_el(app, el=None):
    target = el if el is not None else primary_window(app)
    focused = False
    if target is not None:
        try:
            comp = target.get_component_iface()
            if comp is not None:
                focused = bool(comp.grab_focus())
        except Exception:
            pass
    if not focused and shutil.which("xdotool"):
        apid = safe_pid(app)
        if apid > 0:
            r = subprocess.run(
                ["xdotool", "search", "--pid", str(apid)],
                capture_output=True, text=True,
            )
            wids = [line.strip() for line in r.stdout.splitlines() if line.strip()]
            if wids:
                subprocess.run(["xdotool", "windowactivate", "--sync", wids[0]], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
                focused = True
    return focused

def get_screen_size():
    try:
        gi.require_version("Gdk", "3.0")
        from gi.repository import Gdk
        disp = Gdk.Display.get_default()
        if disp is not None:
            n = disp.get_n_monitors()
            if n > 0:
                max_x = 0
                max_y = 0
                for i in range(n):
                    g = disp.get_monitor(i).get_geometry()
                    max_x = max(max_x, int(g.x + g.width))
                    max_y = max(max_y, int(g.y + g.height))
                if max_x > 0 and max_y > 0:
                    return [max_x, max_y]
    except Exception:
        pass
    return [1920, 1080]

defer_input = bool(req.get("defer_input", False))
action = req.get("action")

if action == "list_apps":
    apps = []
    for i in range(safe_child_count(desktop)):
        app = safe_child(desktop, i)
        if app is None:
            continue
        wins = app_windows(app)
        apps.append({
            "name": safe_name(app),
            "pid": safe_pid(app),
            "window_count": len(wins),
            "windows": [w["name"] for w in wins if w["name"]][:8],
        })
    respond({"ok": True, "desktop_apps": apps})

pid = req.get("pid")
app_name = req.get("app_name")
app = find_target_app(pid=pid, app_name=app_name)

if action == "probe_app":
    if app is None:
        respond({"ok": True, "found": False})
    respond({
        "ok": True,
        "found": True,
        "pid": safe_pid(app),
        "app_name": safe_name(app),
        "windows": app_windows(app),
    })

if app is None:
    respond({
        "ok": False,
        "error": f"Application not found on AT-SPI accessibility bus (pid={pid}, app_name={app_name!r}). Call list_apps to see accessible apps.",
    })

if action == "inspect":
    root_path = (req.get("root_path") or "").strip()
    root = node_at_path(app, root_path) if root_path else app
    if root is None:
        respond({"ok": False, "error": f"Element not found at root_path '{root_path}'."})
    max_depth = max(1, min(int(req.get("max_depth") or 5), 16))
    max_nodes = max(1, min(int(req.get("max_nodes") or 200), 1000))
    visible_only = bool(req.get("visible_only", True))
    count = [0]
    truncated = [False]

    def build_tree(acc, path, depth):
        if count[0] >= max_nodes:
            truncated[0] = True
            return None
        role = safe_role(acc)
        states = safe_states(acc)
        if visible_only and path != root_path and "showing" not in states and role not in CONTAINER_ROLES:
            return None
        count[0] += 1
        node = node_summary(acc, path)
        if depth < max_depth:
            cc = safe_child_count(acc)
            kids = []
            for i in range(cc):
                if count[0] >= max_nodes:
                    truncated[0] = True
                    break
                ch = safe_child(acc, i)
                if ch is None:
                    continue
                cpath = f"{path}/{i}" if path else str(i)
                built = build_tree(ch, cpath, depth + 1)
                if built is not None:
                    kids.append(built)
            if kids:
                node["children"] = kids
        return node

    tree = build_tree(root, root_path, 0)
    respond({
        "ok": True,
        "app_name": safe_name(app),
        "pid": safe_pid(app),
        "node_count": count[0],
        "truncated": truncated[0],
        "tree": tree,
    })

elif action == "find":
    root_path = (req.get("root_path") or "").strip()
    root = node_at_path(app, root_path) if root_path else app
    if root is None:
        respond({"ok": False, "error": f"Element not found at root_path '{root_path}'."})
    name_f = (req.get("name") or "").strip().lower()
    role_f = (req.get("role") or "").strip().lower()
    text_f = (req.get("text") or "").strip().lower()
    state_f = (req.get("state") or "").strip().lower()
    visible_only = bool(req.get("visible_only", False))
    max_depth = max(1, min(int(req.get("max_depth") or 14), 20))
    limit = max(1, min(int(req.get("max_nodes") or 30), 200))
    matches, scanned = search_tree(root, root_path, name_f, role_f, text_f, state_f, visible_only, max_depth, limit)
    respond({
        "ok": True,
        "app_name": safe_name(app),
        "pid": safe_pid(app),
        "scanned": scanned,
        "matches": [node_summary(acc, p) for acc, p in matches],
    })

elif action == "focus":
    el = None
    el_path = None
    if req.get("path") or req.get("name") or req.get("role"):
        el, el_path, err = resolve_element(app, req)
        if err:
            respond({"ok": False, "error": err})
    focused = focus_window_or_el(app, el)
    win = primary_window(app)
    win_states = safe_states(win) if win is not None else []
    respond({
        "ok": True,
        "focused": focused,
        "active": "active" in win_states,
        "path": el_path,
        "window_bounds": safe_bounds(win) if win is not None else None,
        "screen_size": get_screen_size(),
    })

elif action == "click":
    el, el_path, err = resolve_element(app, req)
    if err:
        respond({"ok": False, "error": err})
    button = (req.get("button") or "left").lower()
    force_mouse = bool(req.get("force_mouse", False))
    wanted_action = (req.get("action_name") or "").strip().lower()

    if button == "left" and not force_mouse:
        try:
            ai = el.get_action_iface()
            if ai is not None:
                n = ai.get_n_actions()
                names = [(i, (ai.get_action_name(i) or "").lower()) for i in range(n)]
                chosen = None
                if wanted_action:
                    for i, an in names:
                        if wanted_action in an:
                            chosen = (i, an)
                            break
                if chosen is None:
                    for pref in ("click", "press", "activate", "toggle", "open", "jump", "expand or contract", "select"):
                        for i, an in names:
                            if an == pref or pref in an:
                                chosen = (i, an)
                                break
                        if chosen is not None:
                            break
                if chosen is None and names:
                    chosen = names[0]
                if chosen is not None:
                    ok = bool(ai.do_action(chosen[0]))
                    if ok:
                        respond({
                            "ok": True,
                            "method": "atspi_action",
                            "action_invoked": chosen[1],
                            "element": node_summary(el, el_path),
                        })
        except Exception:
            pass

    bounds = safe_bounds(el)
    if not bounds or bounds[2] <= 0 or bounds[3] <= 0:
        respond({"ok": False, "error": f"Element at '{el_path}' has no invokable AT-SPI action and no valid screen bounds."})
    cx = bounds[0] + bounds[2] // 2
    cy = bounds[1] + bounds[3] // 2
    focus_window_or_el(app, el)
    if defer_input:
        respond({
            "ok": True,
            "deferred": "click_at",
            "x": cx,
            "y": cy,
            "button": button,
            "screen_size": get_screen_size(),
            "element": node_summary(el, el_path),
        })
    ok, backend = synth_mouse(cx, cy, button)
    respond({
        "ok": ok,
        "method": f"mouse_{backend}",
        "clicked_at": [cx, cy],
        "button": button,
        "element": node_summary(el, el_path),
        **({} if ok else {"error": "Mouse event synthesis failed (compositor may block synthetic pointer events)."}),
    })

elif action == "click_at":
    if req.get("x") is None or req.get("y") is None:
        respond({"ok": False, "error": "click_at requires 'x' and 'y'."})
    x = int(req["x"])
    y = int(req["y"])
    if bool(req.get("relative_to_window", False)):
        win = primary_window(app)
        wb = safe_bounds(win) if win is not None else None
        if not wb:
            respond({"ok": False, "error": "Could not determine target window bounds for relative coordinates."})
        x += wb[0]
        y += wb[1]
    button = (req.get("button") or "left").lower()
    focus_window_or_el(app, None)
    if defer_input:
        respond({
            "ok": True,
            "deferred": "click_at",
            "x": x,
            "y": y,
            "button": button,
            "screen_size": get_screen_size(),
        })
    ok, backend = synth_mouse(x, y, button)
    respond({
        "ok": ok,
        "method": f"mouse_{backend}",
        "clicked_at": [x, y],
        "button": button,
        **({} if ok else {"error": "Mouse event synthesis failed."}),
    })

elif action == "drag":
    for k in ("x", "y", "to_x", "to_y"):
        if req.get(k) is None:
            respond({"ok": False, "error": f"drag requires '{k}'."})
    x1, y1, x2, y2 = int(req["x"]), int(req["y"]), int(req["to_x"]), int(req["to_y"])
    if bool(req.get("relative_to_window", False)):
        win = primary_window(app)
        wb = safe_bounds(win) if win is not None else None
        if not wb:
            respond({"ok": False, "error": "Could not determine target window bounds for relative coordinates."})
        x1 += wb[0]; y1 += wb[1]; x2 += wb[0]; y2 += wb[1]
    button = (req.get("button") or "left").lower()
    steps = int(req.get("steps") or 12)
    focus_window_or_el(app, None)
    if defer_input:
        respond({
            "ok": True,
            "deferred": "drag",
            "x": x1,
            "y": y1,
            "to_x": x2,
            "to_y": y2,
            "steps": steps,
            "button": button,
            "screen_size": get_screen_size(),
        })
    ok, backend = synth_drag(x1, y1, x2, y2, steps=steps, button=button)
    respond({
        "ok": ok,
        "method": f"drag_{backend}",
        "from": [x1, y1],
        "to": [x2, y2],
        "button": button,
        **({} if ok else {"error": "Drag synthesis failed."}),
    })

elif action == "scroll":
    delta_y = int(req.get("delta_y") if req.get("delta_y") is not None else -3)
    x = req.get("x")
    y = req.get("y")
    if x is not None and y is not None:
        x, y = int(x), int(y)
        if bool(req.get("relative_to_window", False)):
            win = primary_window(app)
            wb = safe_bounds(win) if win is not None else None
            if not wb:
                respond({"ok": False, "error": "Could not determine target window bounds for relative coordinates."})
            x += wb[0]
            y += wb[1]
    elif req.get("path") or req.get("name") or req.get("role"):
        el, _ep, err = resolve_element(app, req)
        if err:
            respond({"ok": False, "error": err})
        eb = safe_bounds(el)
        if eb and eb[2] > 0 and eb[3] > 0:
            x = eb[0] + eb[2] // 2
            y = eb[1] + eb[3] // 2
    focus_window_or_el(app, None)
    if defer_input:
        respond({
            "ok": True,
            "deferred": "scroll",
            "x": x,
            "y": y,
            "delta_y": delta_y,
            "screen_size": get_screen_size(),
        })
    ok = False
    if shutil.which("xdotool"):
        cmd = ["xdotool"]
        if x is not None and y is not None:
            cmd += ["mousemove", "--sync", str(x), str(y)]
        btn = "4" if delta_y > 0 else "5"
        cmd += ["click", "--repeat", str(max(1, abs(delta_y))), btn]
        ok = subprocess.run(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode == 0
    respond({
        "ok": ok,
        "method": "scroll_xdotool" if ok else "none",
        "delta_y": delta_y,
        **({} if ok else {"error": "Scroll synthesis failed."}),
    })

elif action == "set_text":
    text = req.get("text")
    if text is None:
        respond({"ok": False, "error": "set_text requires 'text'."})
    el, el_path, err = resolve_element(app, req)
    if err:
        respond({"ok": False, "error": err})
    try:
        edi = el.get_editable_text_iface()
        if edi is not None and edi.set_text_contents(str(text)):
            respond({"ok": True, "method": "atspi_editable_text", "element": node_summary(el, el_path)})
    except Exception:
        pass
    focus_window_or_el(app, el)
    if defer_input:
        respond({
            "ok": True,
            "deferred": "set_text",
            "text": str(text),
            "element": node_summary(el, el_path),
        })
    synth_key("Ctrl+a")
    synth_key("BackSpace")
    ok = False
    try:
        ok = bool(Atspi.generate_keyboard_event(0, str(text), Atspi.KeySynthType.STRING))
    except Exception:
        ok = False
    if not ok and shutil.which("xdotool"):
        ok = subprocess.run(["xdotool", "type", "--clearmodifiers", "--delay", "10", "--", str(text)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode == 0
    respond({
        "ok": ok,
        "method": "keyboard_fallback",
        "element": node_summary(el, el_path),
        **({} if ok else {"error": "Element does not support EditableText and keyboard synthesis failed."}),
    })

elif action == "type_text":
    text = req.get("text")
    if text is None:
        respond({"ok": False, "error": "type_text requires 'text'."})
    el = None
    el_path = None
    if req.get("path") or req.get("name") or req.get("role"):
        el, el_path, err = resolve_element(app, req)
        if err:
            respond({"ok": False, "error": err})
        focus_window_or_el(app, el)
        try:
            edi = el.get_editable_text_iface()
            ti = el.get_text_iface()
            if edi is not None:
                pos = ti.get_caret_offset() if ti is not None else 0
                if pos < 0:
                    pos = ti.get_character_count() if ti is not None else 0
                if edi.insert_text(pos, str(text), len(str(text).encode("utf-8"))):
                    respond({"ok": True, "method": "atspi_insert_text", "element": node_summary(el, el_path)})
        except Exception:
            pass
    else:
        focus_window_or_el(app, None)
    if defer_input:
        respond({
            "ok": True,
            "deferred": "type_text",
            "text": str(text),
            "path": el_path,
        })
    ok = False
    try:
        ok = bool(Atspi.generate_keyboard_event(0, str(text), Atspi.KeySynthType.STRING))
    except Exception:
        ok = False
    if not ok and shutil.which("xdotool"):
        ok = subprocess.run(["xdotool", "type", "--clearmodifiers", "--delay", "10", "--", str(text)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode == 0
    respond({
        "ok": ok,
        "method": "keyboard",
        "path": el_path,
        **({} if ok else {"error": "Keyboard text synthesis failed."}),
    })

elif action == "press_key":
    key = req.get("key")
    if not key:
        respond({"ok": False, "error": "press_key requires 'key'."})
    el = None
    el_path = None
    if req.get("path") or req.get("name") or req.get("role"):
        el, el_path, err = resolve_element(app, req)
        if err:
            respond({"ok": False, "error": err})
    focus_window_or_el(app, el)
    if defer_input:
        respond({
            "ok": True,
            "deferred": "press_key",
            "key": str(key),
            "path": el_path,
        })
    ok, info = synth_key(key)
    respond({
        "ok": ok,
        "key": key,
        "method": info if ok else "none",
        "path": el_path,
        **({} if ok else {"error": info}),
    })

elif action == "set_value":
    val = req.get("value")
    if val is None:
        respond({"ok": False, "error": "set_value requires numeric 'value'."})
    el, el_path, err = resolve_element(app, req)
    if err:
        respond({"ok": False, "error": err})
    try:
        vi = el.get_value_iface()
        if vi is None:
            respond({"ok": False, "error": f"Element at '{el_path}' does not support numeric Value."})
        ok = bool(vi.set_current_value(float(val)))
        respond({
            "ok": ok,
            "value": safe_value(el),
            "element": node_summary(el, el_path),
        })
    except Exception as exc:
        respond({"ok": False, "error": f"set_value failed: {exc}"})

elif action == "select":
    el, el_path, err = resolve_element(app, req)
    if err:
        respond({"ok": False, "error": err})
    child_idx = req.get("child_index")
    if child_idx is not None:
        try:
            si = el.get_selection_iface()
            if si is not None and si.select_child(int(child_idx)):
                respond({"ok": True, "method": "atspi_selection", "child_index": int(child_idx), "element": node_summary(el, el_path)})
        except Exception:
            pass
        ch = safe_child(el, int(child_idx))
        if ch is not None:
            el = ch
            el_path = f"{el_path}/{int(child_idx)}" if el_path else str(int(child_idx))
    # Try parent Selection interface first, then element action.
    try:
        parent = el.get_parent()
        if parent is not None:
            si = parent.get_selection_iface()
            if si is not None:
                idx_in_parent = el.get_index_in_parent()
                if idx_in_parent >= 0 and si.select_child(idx_in_parent):
                    respond({"ok": True, "method": "atspi_parent_selection", "element": node_summary(el, el_path)})
    except Exception:
        pass
    try:
        ai = el.get_action_iface()
        if ai is not None:
            for i in range(ai.get_n_actions()):
                an = (ai.get_action_name(i) or "").lower()
                if any(k in an for k in ("select", "click", "press", "activate")):
                    if ai.do_action(i):
                        respond({"ok": True, "method": "atspi_action", "action_invoked": an, "element": node_summary(el, el_path)})
    except Exception:
        pass
    respond({"ok": False, "error": f"Could not select element at '{el_path}'."})

else:
    respond({"ok": False, "error": f"Unsupported helper action '{action}'."})
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_helper_compiles_cleanly() {
        let out = Command::new("python3")
            .args(["-c", &format!("compile({:?}, 'atspi_helper.py', 'exec')", ATSPI_HELPER_PY)])
            .output()
            .expect("python3 should be installed");
        assert!(
            out.status.success(),
            "ATSPI_HELPER_PY syntax error: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn launch_read_output_and_close_managed_process() {
        let cancel = AtomicBool::new(false);
        let mut progress = Vec::new();
        let launched = execute(
            &json!({
                "action": "launch",
                "command": "sh",
                "args": ["-c", "echo hello-gui; sleep 10"],
                "wait_ms": 200,
                "session_id": "test_gui_sess"
            }),
            None,
            &cancel,
            &mut |p| progress.push(p),
            &mut |_| Ok(ToolOutput::text("{}")),
        );
        let v: Value = serde_json::from_str(&launched.content).expect("valid json");
        assert_eq!(v["ok"], json!(true), "launch output: {v}");
        assert_eq!(v["session_id"], json!("test_gui_sess"));
        assert_eq!(v["running"], json!(true));

        let read = execute(
            &json!({
                "action": "read_output",
                "session_id": "test_gui_sess",
                "clear_output": true
            }),
            None,
            &cancel,
            &mut |_| {},
            &mut |_| Ok(ToolOutput::text("{}")),
        );
        let rv: Value = serde_json::from_str(&read.content).expect("valid json");
        assert_eq!(rv["ok"], json!(true));
        assert!(rv["stdout"].as_str().unwrap_or("").contains("hello-gui"));

        let closed = execute(
            &json!({
                "action": "close",
                "session_id": "test_gui_sess",
                "force": true
            }),
            None,
            &cancel,
            &mut |_| {},
            &mut |_| Ok(ToolOutput::text("{}")),
        );
        let cv: Value = serde_json::from_str(&closed.content).expect("valid json");
        assert_eq!(cv["ok"], json!(true));
        assert_eq!(cv["terminated"], json!(true));
    }

    #[test]
    fn tail_chars_preserves_utf8_boundaries() {
        let s = "αβγδεζηθικ";
        let t = tail_chars(s, 4);
        assert!(t.ends_with("ηθικ"));
    }
}
