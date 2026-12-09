//! System compilers and debuggers as agent tools: `toolchains` lists what is installed,
//! `compile` checks/builds/runs a file or project with the right toolchain, and `debug` runs a
//! program under gdb (or lldb) in batch mode with breakpoints and reports what it saw.

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};

/// Bare `project` is the opened project, while `./project` remains a literal path.
pub fn normalize_build_target(target: Option<&str>) -> Option<&str> {
    target.map(str::trim).filter(|target| !target.is_empty() && !target.eq_ignore_ascii_case("project"))
}

const MAX_OUTPUT_CHARS: usize = 14_000;
const MAX_DIAGNOSTICS: usize = 60;
const DEFAULT_MAX_STOPS: u64 = 25;

/// Compilers, build tools and debuggers this tool knows how to detect.
const KNOWN_TOOLS: &[(&str, &str)] = &[
    ("gcc", "--version"),
    ("g++", "--version"),
    ("clang", "--version"),
    ("clang++", "--version"),
    ("cc", "--version"),
    ("rustc", "--version"),
    ("cargo", "--version"),
    ("go", "version"),
    ("javac", "-version"),
    ("java", "-version"),
    ("python3", "--version"),
    ("node", "--version"),
    ("tsc", "--version"),
    ("zig", "version"),
    ("make", "--version"),
    ("cmake", "--version"),
    ("meson", "--version"),
    ("ninja", "--version"),
    ("mvn", "--version"),
    ("gradle", "--version"),
    ("dotnet", "--version"),
    ("npm", "--version"),
    ("pytest", "--version"),
    ("gdb", "--version"),
    ("rust-gdb", "--version"),
    ("lldb", "--version"),
    ("rust-lldb", "--version"),
    ("valgrind", "--version"),
    ("perf", "--version"),
    ("gprof", "--version"),
    ("heaptrack", "--version"),
    ("py-spy", "--version"),
    ("hyperfine", "--version"),
];

pub fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "type": "function",
            "function": {
                "name": "toolchains",
                "description": "List the compilers, build tools and debuggers installed on the user's system, with versions.",
                "parameters": { "type": "object", "properties": {}, "additionalProperties": false }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "compile",
                "description": "Compile code with any installed system toolchain (not only the language of the user's file) and return the compiler's errors and warnings as a list (file, line, column, message). Automatically detects and builds projects (Cargo.toml, CMakeLists.txt, meson.build, build.zig, go.mod, Makefile, build.ninja, pom.xml, build.gradle, *.csproj/*.sln, tsconfig.json, package.json, pyproject.toml/setup.py, or build.sh) or a single .c/.cpp/.rs/.go/.java/.py/.ts/.js/.zig file. Open editor tabs with unsaved changes under the target are saved first (like an IDE build) unless save_unsaved is false. Single files build into a cache folder, never into the project. Pass `code` + `language` to build and run a throwaway test program.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "target": { "type": "string", "description": "Module name, file or project folder. Defaults to the current project folder; target 'project' is an alias for this default." },
                        "code": { "type": "string", "description": "Instead of a project file: a complete small program to build in a scratch folder, in ANY installed language (independent of the user's file), e.g. to test an assumption." },
                        "language": { "type": "string", "description": "Language of `code`: c, cpp, rust, go, zig, java, python, javascript, typescript." },
                        "mode": { "type": "string", "enum": ["check", "build", "run", "test"], "description": "check = diagnostics only (fastest); build = produce a debug binary; run = build then run it; test = run the project's tests. Default: build." },
                        "compiler": { "type": "string", "description": "Override the compiler or build tool (e.g. clang++, gcc, rustc)." },
                        "flags": { "type": "array", "items": { "type": "string" }, "description": "Extra compiler/build flags." },
                        "program_args": { "type": "array", "items": { "type": "string" }, "description": "Arguments for the program (run mode)." },
                        "stdin": { "type": "string", "description": "Text piped to the program's standard input (run mode)." },
                        "save_unsaved": { "type": "boolean", "description": "Save open tabs with unsaved changes under the target first. Default true." },
                        "timeout_secs": { "type": "integer", "description": "Optional timeout in seconds (no timeout by default)." }
                    },
                    "additionalProperties": false
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "debug",
                "description": "Run a program under the system debugger (gdb, or lldb) non-interactively. At each breakpoint it prints the location, a short backtrace, the local variables and the results of your `commands`, then continues. If the program crashes it reports the signal, full backtrace and locals. Give a source file or project as `target` to build it with debug info first, or an executable as `program`.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "target": { "type": "string", "description": "Module name, source file or project folder to build with debug info and debug. Defaults to the current project; target 'project' is an alias for this default." },
                        "program": { "type": "string", "description": "An already-built executable to debug instead of building `target`." },
                        "code": { "type": "string", "description": "Instead of a project file: a complete small program to build in a scratch folder, in ANY installed language (independent of the user's file), e.g. to test an assumption." },
                        "language": { "type": "string", "description": "Language of `code`: c, cpp, rust, go, zig, java, python, javascript, typescript." },
                        "breakpoints": { "type": "array", "items": { "type": "string" }, "description": "Locations like \"main.c:42\", \"parse_config\" or \"Counter::add\"." },
                        "commands": { "type": "array", "items": { "type": "string" }, "description": "Debugger commands to run at every stop, e.g. \"print count\", \"info args\", \"p *node\"." },
                        "watch": { "type": "array", "items": { "type": "string" }, "description": "Expressions to watch (stop when they change; gdb only)." },
                        "program_args": { "type": "array", "items": { "type": "string" } },
                        "stdin": { "type": "string", "description": "Text piped to the program's standard input." },
                        "max_stops": { "type": "integer", "description": "Stop after this many breakpoint hits (default 25)." },
                        "debugger": { "type": "string", "enum": ["gdb", "lldb"], "description": "Defaults to gdb when installed." },
                        "save_unsaved": { "type": "boolean", "description": "Save open tabs with unsaved changes under the target first. Default true." },
                        "timeout_secs": { "type": "integer", "description": "Optional timeout in seconds (no timeout by default)." }
                    },
                    "additionalProperties": false
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "profile",
                "description": "Profile a program to find where it spends time or memory, so you can improve the code with evidence. Builds the target optimized with debug info (or takes `program`), times several runs (wall, CPU, peak memory) and, with the best available profiler (perf, valgrind callgrind/massif, gprof, Python cProfile), lists the hottest functions with their share of the time. Profile before optimizing and again after, to measure the gain.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "target": { "type": "string", "description": "Module name, source file or project folder to build and profile. Defaults to the current project; target 'project' is an alias for this default." },
                        "program": { "type": "string", "description": "An already-built executable to profile instead of building `target`." },
                        "code": { "type": "string", "description": "A complete small program (benchmark) to build in a scratch folder, in any installed language." },
                        "language": { "type": "string", "description": "Language of `code`: c, cpp, rust, go, zig, java, python, javascript, typescript." },
                        "kind": { "type": "string", "enum": ["cpu", "memory"], "description": "What to profile. Default cpu." },
                        "profiler": { "type": "string", "enum": ["auto", "perf", "callgrind", "massif", "gprof", "cprofile", "time"], "description": "Default auto: the best one that works here." },
                        "program_args": { "type": "array", "items": { "type": "string" } },
                        "stdin": { "type": "string", "description": "Text piped to the program's standard input." },
                        "runs": { "type": "integer", "description": "Timed runs (default 3, max 20)." },
                        "top": { "type": "integer", "description": "Hot functions to list (default 25)." },
                        "save_unsaved": { "type": "boolean", "description": "Save open tabs with unsaved changes under the target first. Default true." },
                        "timeout_secs": { "type": "integer", "description": "Optional timeout in seconds for the whole call (no timeout by default)." }
                    },
                    "additionalProperties": false
                }
            }
        }),
    ]
}

pub fn is_devtool(name: &str) -> bool {
    matches!(name, "toolchains" | "compile" | "debug" | "profile")
}

// ---------------------------------------------------------------------------------------------
// Process running

#[derive(Debug, Default)]
pub struct ProcResult {
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub timed_out: bool,
    pub cancelled: bool,
    pub stdout: String,
    pub stderr: String,
    pub spawn_error: Option<String>,
}

impl ProcResult {
    pub fn success(&self) -> bool {
        self.spawn_error.is_none() && !self.timed_out && !self.cancelled && self.exit_code == Some(0)
    }
}

fn round_secs(d: Duration) -> f64 {
    (d.as_secs_f64() * 10.0).round() / 10.0
}

fn trim_progress_snippet(line: &str) -> Option<String> {
    let clean = line.trim();
    if clean.is_empty() {
        return None;
    }
    let mut s: String = clean.chars().take(80).collect();
    if clean.chars().count() > 80 {
        s.push('…');
    }
    Some(s)
}

/// Runs `cmd` with a timeout, feeding `stdin`, reading both pipes on threads (so a chatty
/// program cannot block on a full pipe).
pub fn run_process(cmd: Command, stdin: Option<&str>, timeout: Duration) -> ProcResult {
    let never = AtomicBool::new(false);
    run_process_with_progress(cmd, stdin, Some(timeout), &never, "", &mut |_| {})
}

/// Runs `cmd` with an optional timeout, live cancellation checks, and periodic progress updates from
/// stdout/stderr so long builds, profiles, or debug sessions never appear stuck or ignore Cancel.
pub fn run_process_with_progress(
    mut cmd: Command,
    stdin: Option<&str>,
    timeout: Option<Duration>,
    cancel: &AtomicBool,
    progress_label: &str,
    on_progress: &mut dyn FnMut(String),
) -> ProcResult {
    if cancel.load(Ordering::Relaxed) {
        return ProcResult { cancelled: true, ..Default::default() };
    }
    cmd.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return ProcResult {
                spawn_error: Some(format!("{}: {e}", cmd.get_program().to_string_lossy())),
                ..Default::default()
            }
        }
    };
    if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
        let text = text.to_owned();
        std::thread::spawn(move || {
            let _ = pipe.write_all(text.as_bytes());
        });
    }

    let last_line: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let spawn_reader = |pipe: Option<Box<dyn Read + Send>>, last: Arc<Mutex<Option<String>>>| {
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let done = Arc::new(AtomicBool::new(false));
        let buf_bg = Arc::clone(&buf);
        let done_bg = Arc::clone(&done);
        std::thread::spawn(move || {
            if let Some(mut p) = pipe {
                let mut chunk = [0u8; 4096];
                let mut partial = String::new();
                loop {
                    match p.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            let slice = &chunk[..n];
                            if let Ok(mut guard) = buf_bg.lock() {
                                guard.extend_from_slice(slice);
                            }
                            let text = String::from_utf8_lossy(slice);
                            partial.push_str(&text);
                            while let Some(pos) = partial.find(['\n', '\r']) {
                                let line = partial[..pos].to_owned();
                                partial.drain(..=pos);
                                if let Some(snippet) = trim_progress_snippet(&line) {
                                    if let Ok(mut l) = last.lock() {
                                        *l = Some(snippet);
                                    }
                                }
                            }
                            if partial.len() > 512 {
                                if let Some(snippet) = trim_progress_snippet(&partial) {
                                    if let Ok(mut l) = last.lock() {
                                        *l = Some(snippet);
                                    }
                                }
                                partial.clear();
                            }
                        }
                        Err(_) => break,
                    }
                }
                if let Some(snippet) = trim_progress_snippet(&partial) {
                    if let Ok(mut l) = last.lock() {
                        *l = Some(snippet);
                    }
                }
            }
            done_bg.store(true, Ordering::Release);
        });
        (buf, done)
    };

    let (out_buf, out_done) = spawn_reader(
        child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>),
        Arc::clone(&last_line),
    );
    let (err_buf, err_done) = spawn_reader(
        child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>),
        Arc::clone(&last_line),
    );

    let started = Instant::now();
    let deadline = timeout.map(|t| started + t);
    let mut last_tick = started;
    if !progress_label.is_empty() {
        on_progress(format!("{progress_label}…"));
    }

    let mut result = ProcResult::default();
    let status = loop {
        if cancel.load(Ordering::Relaxed) {
            kill_tree(&mut child);
            result.cancelled = true;
            break wait_briefly(&mut child, Duration::from_millis(300));
        }
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if deadline.is_some_and(|d| Instant::now() >= d) => {
                kill_tree(&mut child);
                result.timed_out = true;
                break wait_briefly(&mut child, Duration::from_millis(300));
            }
            Ok(None) => {
                if !progress_label.is_empty() && last_tick.elapsed() >= Duration::from_secs(1) {
                    last_tick = Instant::now();
                    let secs = started.elapsed().as_secs();
                    let detail = last_line.lock().ok().and_then(|g| g.clone());
                    let msg = match detail {
                        Some(d) => format!("{progress_label} · {secs}s: {d}"),
                        None => format!("{progress_label} · {secs}s"),
                    };
                    on_progress(msg);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => break None,
        }
    };
    if let Some(st) = status {
        result.exit_code = st.code();
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            result.signal = st.signal();
        }
    }
    // Give reader threads a brief window to finish draining normal EOF without hanging
    // if a grandchild kept a pipe descriptor open.
    let drain_deadline = Instant::now() + Duration::from_millis(250);
    while (!out_done.load(Ordering::Acquire) || !err_done.load(Ordering::Acquire))
        && Instant::now() < drain_deadline
    {
        std::thread::sleep(Duration::from_millis(10));
    }
    let grab = |buf: Arc<Mutex<Vec<u8>>>| {
        buf.lock()
            .map(|g| String::from_utf8_lossy(&g).into_owned())
            .unwrap_or_default()
    };
    result.stdout = grab(out_buf);
    result.stderr = grab(err_buf);
    result
}

fn wait_briefly(child: &mut std::process::Child, max_wait: Duration) -> Option<std::process::ExitStatus> {
    let limit = Instant::now() + max_wait;
    loop {
        match child.try_wait() {
            Ok(Some(st)) => return Some(st),
            Ok(None) if Instant::now() >= limit => return None,
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => return None,
        }
    }
}

fn kill_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        // The child leads its own process group (see `new_command`), so this also stops the
        // program a build tool or debugger started.
        let _ = Command::new("kill").args(["-KILL", &format!("-{}", child.id())]).status();
    }
    let _ = child.kill();
}

fn new_command(program: &str) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    // English messages, so diagnostics and debugger output parse the same on every system.
    cmd.env("CLICOLOR", "0").env("TERM", "dumb").env("LC_MESSAGES", "C").env("LANGUAGE", "en");
    cmd
}

pub fn which(program: &str) -> Option<PathBuf> {
    let p = Path::new(program);
    if p.components().count() > 1 {
        return p.is_file().then(|| p.to_path_buf());
    }
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|v| std::env::split_paths(&v).collect()).unwrap_or_default();
    // Desktop launchers often miss the user's own toolchain folders.
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        dirs.push(home.join(".cargo/bin"));
        dirs.push(home.join(".local/bin"));
        dirs.push(home.join("go/bin"));
    }
    dirs.push(PathBuf::from("/usr/local/go/bin"));
    for dir in dirs {
        let candidate = dir.join(program);
        if candidate.is_file() {
            return Some(candidate);
        }
        if cfg!(windows) {
            let exe = dir.join(format!("{program}.exe"));
            if exe.is_file() {
                return Some(exe);
            }
        }
    }
    None
}

fn tool_command(program: &str) -> Command {
    match which(program) {
        Some(path) => new_command(&path.to_string_lossy()),
        None => new_command(program),
    }
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    // Keep the head and the tail: the first error and the final summary both matter.
    let head: String = text.chars().take(max * 2 / 3).collect();
    let tail: String = {
        let v: Vec<char> = text.chars().collect();
        v[v.len() - max / 3..].iter().collect()
    };
    format!("{head}\n… [output truncated] …\n{tail}")
}

// ---------------------------------------------------------------------------------------------
// toolchains

pub fn toolchains() -> Value {
    let mut found = Vec::new();
    let mut missing = Vec::new();
    for (name, flag) in KNOWN_TOOLS {
        match which(name) {
            Some(path) => {
                let mut cmd = new_command(&path.to_string_lossy());
                cmd.arg(flag);
                let r = run_process(cmd, None, Duration::from_secs(5));
                let text = if r.stdout.trim().is_empty() { &r.stderr } else { &r.stdout };
                let version = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim().to_owned();
                found.push(json!({"name": name, "path": path.display().to_string(), "version": version}));
            }
            None => missing.push(*name),
        }
    }
    json!({"installed": found, "not_found": missing})
}

// ---------------------------------------------------------------------------------------------
// Build planning

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Check,
    Build,
    Run,
    Test,
}

impl Mode {
    fn parse(s: Option<&str>) -> Self {
        match s.unwrap_or("build").to_ascii_lowercase().as_str() {
            "check" => Self::Check,
            "run" => Self::Run,
            "test" => Self::Test,
            _ => Self::Build,
        }
    }
}

/// One step of a build (a command line and where it runs).
#[derive(Debug, Clone)]
pub struct Step {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
}

impl Step {
    fn new(program: &str, args: &[&str], cwd: &Path) -> Self {
        Self { program: program.to_owned(), args: args.iter().map(|s| s.to_string()).collect(), cwd: cwd.to_path_buf() }
    }

    fn display(&self) -> String {
        let quote = |s: &String| if s.contains(' ') { format!("'{s}'") } else { s.clone() };
        std::iter::once(&self.program).chain(&self.args).map(quote).collect::<Vec<_>>().join(" ")
    }
}

#[derive(Debug, Clone)]
pub struct BuildPlan {
    pub kind: &'static str,
    pub steps: Vec<Step>,
    /// The executable the build produces (when known), for run/debug.
    pub binary: Option<PathBuf>,
    /// For project builds whose binary is found after building (cargo).
    pub cargo_dir: Option<PathBuf>,
    /// Build output folder to scan for a newly built executable (cmake/meson).
    pub output_dir: Option<PathBuf>,
    /// Commands that run the program themselves (interpreted languages, `cargo run`).
    pub runs_itself: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedProject {
    pub kind: &'static str,
    pub root: PathBuf,
    pub marker: String,
}

const SKIP_SUBDIRS: &[&str] = &[
    "target", "build", "node_modules", ".git", ".hg", ".svn", "dist", "out",
    ".venv", "venv", "__pycache__", ".cache",
];

fn detect_project_in_dir(dir: &Path) -> Option<DetectedProject> {
    if !dir.is_dir() {
        return None;
    }
    let check_file = |kind: &'static str, file: &str| -> Option<DetectedProject> {
        dir.join(file).is_file().then(|| DetectedProject {
            kind,
            root: dir.to_path_buf(),
            marker: file.to_owned(),
        })
    };
    for (kind, file) in [
        ("cargo", "Cargo.toml"),
        ("cmake", "CMakeLists.txt"),
        ("meson", "meson.build"),
        ("zig", "build.zig"),
        ("go", "go.mod"),
        ("make", "Makefile"),
        ("make", "makefile"),
        ("make", "GNUmakefile"),
        ("ninja", "build.ninja"),
        ("maven", "pom.xml"),
        ("gradle", "build.gradle.kts"),
        ("gradle", "build.gradle"),
    ] {
        if let Some(p) = check_file(kind, file) {
            return Some(p);
        }
    }
    // .NET solutions / projects (*.sln, *.csproj, *.fsproj)
    if let Ok(rd) = std::fs::read_dir(dir) {
        let mut names: Vec<String> = rd
            .flatten()
            .filter(|e| e.path().is_file())
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        names.sort();
        for ext in [".sln", ".csproj", ".fsproj"] {
            if let Some(m) = names.iter().find(|n| n.ends_with(ext)) {
                return Some(DetectedProject {
                    kind: "dotnet",
                    root: dir.to_path_buf(),
                    marker: m.clone(),
                });
            }
        }
    }
    for (kind, file) in [
        ("tsc", "tsconfig.json"),
        ("npm", "package.json"),
        ("python", "pyproject.toml"),
        ("python", "setup.py"),
        ("python", "pytest.ini"),
        ("script", "build.sh"),
    ] {
        if let Some(p) = check_file(kind, file) {
            return Some(p);
        }
    }
    None
}

/// Detects a buildable project containing `target` (walking upward, and when `target` is a
/// directory with no marker at or above it, checking one level down for wrapper folders).
pub fn detect_project(target: &Path, project_root: Option<&Path>) -> Option<DetectedProject> {
    let start = if target.is_dir() { target } else { target.parent()? };
    // Only stop at project_root when start is actually inside it.
    let stop_at = project_root.filter(|r| start.starts_with(r));
    let mut cur = Some(start);
    while let Some(d) = cur {
        if let Some(found) = detect_project_in_dir(d) {
            return Some(found);
        }
        if stop_at.is_some_and(|s| d == s) {
            break;
        }
        cur = d.parent();
    }
    // If the user opened a wrapper folder (e.g. `App-source/App/Cargo.toml`), inspect direct children.
    if target.is_dir() {
        if let Ok(rd) = std::fs::read_dir(target) {
            let mut dirs: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.is_dir()
                        && p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| !n.starts_with('.') && !SKIP_SUBDIRS.contains(&n))
                })
                .collect();
            dirs.sort();
            for sub in dirs {
                if let Some(found) = detect_project_in_dir(&sub) {
                    return Some(found);
                }
            }
        }
    }
    None
}

fn project_matches_extension(kind: &str, ext: &str) -> bool {
    match kind {
        "cargo" => ext == "rs",
        "cmake" | "meson" | "make" | "ninja" => {
            matches!(ext, "c" | "h" | "cc" | "cpp" | "cxx" | "c++" | "hpp" | "hh" | "hxx")
        }
        "zig" => ext == "zig",
        "go" => ext == "go",
        "maven" | "gradle" => matches!(ext, "java" | "kt" | "kts" | "groovy"),
        "dotnet" => matches!(ext, "cs" | "fs" | "vb"),
        "tsc" => matches!(ext, "ts" | "tsx" | "mts" | "cts"),
        "npm" => matches!(ext, "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx"),
        "python" => ext == "py",
        _ => false,
    }
}

fn find_upwards(start: &Path, file: &str, stop_at: Option<&Path>) -> Option<PathBuf> {
    let mut dir = if start.is_dir() { Some(start) } else { start.parent() };
    while let Some(d) = dir {
        if d.join(file).is_file() {
            return Some(d.to_path_buf());
        }
        if stop_at.is_some_and(|s| d == s) {
            break;
        }
        dir = d.parent();
    }
    None
}

fn build_cache_dir(source: &Path) -> PathBuf {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir)
        .join("umbra-code-editor/builds");
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    source.hash(&mut h);
    let stem = source.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "build".into());
    base.join(format!("{stem}-{:08x}", h.finish() as u32))
}

fn pick<'a>(override_: Option<&'a str>, choices: &[&'a str]) -> Option<&'a str> {
    if let Some(o) = override_ {
        return Some(o);
    }
    choices.iter().copied().find(|c| which(c).is_some())
}

fn plan_detected_project(
    proj: &DetectedProject,
    mode: Mode,
    compiler: Option<&str>,
    flags_ref: &[&str],
    for_debugger: bool,
) -> Result<BuildPlan, String> {
    let dir = &proj.root;
    let none_found = |what: &str| format!("No {what} found on this system (see the toolchains tool).");
    match proj.kind {
        "cargo" => {
            let mut args: Vec<&str> = match mode {
                Mode::Check => vec!["check"],
                Mode::Build => vec!["build"],
                Mode::Run if for_debugger => vec!["build"],
                Mode::Run => vec!["run"],
                Mode::Test => vec!["test"],
            };
            args.extend(["--message-format=short", "--color=never"]);
            args.extend(flags_ref.iter());
            Ok(BuildPlan {
                kind: "cargo",
                steps: vec![Step::new(compiler.unwrap_or("cargo"), &args, dir)],
                binary: None,
                cargo_dir: Some(dir.clone()),
                output_dir: None,
                runs_itself: mode == Mode::Run && !for_debugger || mode == Mode::Test,
            })
        }
        "cmake" => {
            let cm = pick(compiler, &["cmake"]).ok_or_else(|| none_found("CMake"))?;
            let build = dir.join("build");
            let build_s = build.to_string_lossy().into_owned();
            let mut steps = vec![Step::new(
                cm,
                &["-S", ".", "-B", &build_s, "-DCMAKE_BUILD_TYPE=Debug", "-DCMAKE_EXPORT_COMPILE_COMMANDS=ON"],
                dir,
            )];
            let mut b = vec!["--build", build_s.as_str()];
            b.extend(flags_ref.iter());
            steps.push(Step::new(cm, &b, dir));
            if mode == Mode::Test {
                steps.push(Step::new("ctest", &["--test-dir", &build_s, "--output-on-failure"], dir));
            }
            Ok(BuildPlan {
                kind: "cmake",
                steps,
                binary: None,
                cargo_dir: None,
                output_dir: Some(build),
                runs_itself: mode == Mode::Test,
            })
        }
        "meson" => {
            let m = pick(compiler, &["meson"]).ok_or_else(|| none_found("Meson"))?;
            let build = dir.join("build");
            let build_s = build.to_string_lossy().into_owned();
            let mut steps = Vec::new();
            if !build.join("build.ninja").is_file() {
                steps.push(Step::new(m, &["setup", &build_s], dir));
            }
            let mut c = vec!["compile", "-C", build_s.as_str()];
            c.extend(flags_ref.iter());
            steps.push(Step::new(m, &c, dir));
            if mode == Mode::Test {
                steps.push(Step::new(m, &["test", "-C", &build_s], dir));
            }
            Ok(BuildPlan {
                kind: "meson",
                steps,
                binary: None,
                cargo_dir: None,
                output_dir: Some(build),
                runs_itself: mode == Mode::Test,
            })
        }
        "zig" => {
            let z = pick(compiler, &["zig"]).ok_or_else(|| none_found("Zig compiler"))?;
            let mut args: Vec<&str> = match mode {
                Mode::Run if !for_debugger => vec!["build", "run"],
                Mode::Test => vec!["build", "test"],
                _ => vec!["build"],
            };
            args.extend(flags_ref.iter());
            Ok(BuildPlan {
                kind: "zig",
                steps: vec![Step::new(z, &args, dir)],
                binary: None,
                cargo_dir: None,
                output_dir: Some(dir.join("zig-out/bin")),
                runs_itself: (mode == Mode::Run && !for_debugger) || mode == Mode::Test,
            })
        }
        "go" => {
            let g = pick(compiler, &["go"]).ok_or_else(|| none_found("Go toolchain"))?;
            let mut args: Vec<&str> = match mode {
                Mode::Check => vec!["vet", "./..."],
                Mode::Test => vec!["test", "./..."],
                Mode::Run if !for_debugger => vec!["run", "."],
                _ => vec!["build", "./..."],
            };
            args.extend(flags_ref.iter());
            Ok(BuildPlan {
                kind: "go",
                steps: vec![Step::new(g, &args, dir)],
                binary: None,
                cargo_dir: None,
                output_dir: Some(dir.clone()),
                runs_itself: (mode == Mode::Run && !for_debugger) || mode == Mode::Test,
            })
        }
        "make" => {
            let mk = pick(compiler, &["make"]).ok_or_else(|| none_found("Make"))?;
            let mut args: Vec<&str> = if mode == Mode::Test { vec!["test"] } else { vec![] };
            args.extend(flags_ref.iter());
            Ok(BuildPlan {
                kind: "make",
                steps: vec![Step::new(mk, &args, dir)],
                binary: None,
                cargo_dir: None,
                output_dir: Some(dir.clone()),
                runs_itself: mode == Mode::Test,
            })
        }
        "ninja" => {
            let nj = pick(compiler, &["ninja"]).ok_or_else(|| none_found("Ninja"))?;
            let mut args: Vec<&str> = if mode == Mode::Test { vec!["test"] } else { vec![] };
            args.extend(flags_ref.iter());
            Ok(BuildPlan {
                kind: "ninja",
                steps: vec![Step::new(nj, &args, dir)],
                binary: None,
                cargo_dir: None,
                output_dir: Some(dir.clone()),
                runs_itself: mode == Mode::Test,
            })
        }
        "maven" => {
            let mvn = if dir.join("mvnw").is_file() {
                "./mvnw"
            } else {
                pick(compiler, &["mvn"]).ok_or_else(|| none_found("Maven (mvn)"))?
            };
            let mut args: Vec<&str> = match mode {
                Mode::Test => vec!["-B", "test"],
                _ => vec!["-B", "compile"],
            };
            args.extend(flags_ref.iter());
            Ok(BuildPlan {
                kind: "maven",
                steps: vec![Step::new(mvn, &args, dir)],
                binary: None,
                cargo_dir: None,
                output_dir: None,
                runs_itself: mode == Mode::Test,
            })
        }
        "gradle" => {
            let gr = if dir.join("gradlew").is_file() {
                "./gradlew"
            } else {
                pick(compiler, &["gradle"]).ok_or_else(|| none_found("Gradle"))?
            };
            let mut args: Vec<&str> = match mode {
                Mode::Test => vec!["test"],
                Mode::Run if !for_debugger => vec!["run"],
                Mode::Check => vec!["compileJava"],
                _ => vec!["build"],
            };
            args.extend(flags_ref.iter());
            Ok(BuildPlan {
                kind: "gradle",
                steps: vec![Step::new(gr, &args, dir)],
                binary: None,
                cargo_dir: None,
                output_dir: None,
                runs_itself: matches!(mode, Mode::Test | Mode::Run),
            })
        }
        "dotnet" => {
            let dn = pick(compiler, &["dotnet"]).ok_or_else(|| none_found(".NET SDK (dotnet)"))?;
            let mut args: Vec<&str> = match mode {
                Mode::Test => vec!["test"],
                Mode::Run if !for_debugger => vec!["run"],
                _ => vec!["build"],
            };
            args.extend(flags_ref.iter());
            Ok(BuildPlan {
                kind: "dotnet",
                steps: vec![Step::new(dn, &args, dir)],
                binary: None,
                cargo_dir: None,
                output_dir: None,
                runs_itself: (mode == Mode::Run && !for_debugger) || mode == Mode::Test,
            })
        }
        "tsc" => {
            let t = pick(compiler, &["tsc"]).ok_or_else(|| none_found("TypeScript compiler (tsc)"))?;
            let mut args = vec!["--noEmit", "--pretty", "false", "-p", "."];
            args.extend(flags_ref.iter());
            Ok(BuildPlan {
                kind: "tsc",
                steps: vec![Step::new(t, &args, dir)],
                binary: None,
                cargo_dir: None,
                output_dir: None,
                runs_itself: false,
            })
        }
        "npm" => {
            let npm = pick(compiler, &["npm", "pnpm", "yarn"]).ok_or_else(|| none_found("npm/pnpm/yarn"))?;
            let mut args: Vec<&str> = match mode {
                Mode::Test => vec!["test"],
                Mode::Run => vec!["start"],
                _ => vec!["run", "build"],
            };
            args.extend(flags_ref.iter());
            Ok(BuildPlan {
                kind: "npm",
                steps: vec![Step::new(npm, &args, dir)],
                binary: None,
                cargo_dir: None,
                output_dir: None,
                runs_itself: matches!(mode, Mode::Test | Mode::Run),
            })
        }
        "python" => {
            let py = pick(compiler, &["python3", "python"]).ok_or_else(|| none_found("Python interpreter"))?;
            let steps = if mode == Mode::Test {
                if let Some(pt) = pick(None, &["pytest"]) {
                    let mut a = vec!["-q"];
                    a.extend(flags_ref.iter());
                    vec![Step::new(pt, &a, dir)]
                } else {
                    vec![Step::new(py, &["-m", "unittest", "discover"], dir)]
                }
            } else {
                vec![Step::new(py, &["-m", "compileall", "-q", "."], dir)]
            };
            Ok(BuildPlan {
                kind: "python",
                steps,
                binary: None,
                cargo_dir: None,
                output_dir: None,
                runs_itself: mode == Mode::Test,
            })
        }
        "script" => {
            let mut args = vec!["./build.sh"];
            args.extend(flags_ref.iter());
            Ok(BuildPlan {
                kind: "script",
                steps: vec![Step::new("bash", &args, dir)],
                binary: None,
                cargo_dir: None,
                output_dir: Some(dir.clone()),
                runs_itself: false,
            })
        }
        other => Err(format!("Unsupported detected project kind '{other}'.")),
    }
}

/// Chooses how to build `target` (a file or folder). `project_root` limits the search for
/// project files (Cargo.toml, CMakeLists.txt, Makefile, etc.) above a single file.
pub fn plan_build(
    target: &Path,
    project_root: Option<&Path>,
    mode: Mode,
    compiler: Option<&str>,
    flags: &[String],
    for_debugger: bool,
) -> Result<BuildPlan, String> {
    let flags_ref: Vec<&str> = flags.iter().map(String::as_str).collect();
    let ext = target.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();

    // Detect an enclosing or child project automatically when building a directory, or when
    // building a source file that belongs to a detected project (unless compiler overrides to a
    // single-file compiler like `rustc` or `gcc`).
    if let Some(proj) = detect_project(target, project_root) {
        let compiler_ok = compiler.is_none() || compiler == Some(proj.kind);
        let applicable = target.is_dir() || project_matches_extension(proj.kind, &ext);
        if compiler_ok && applicable {
            return plan_detected_project(&proj, mode, compiler, &flags_ref, for_debugger);
        }
    }

    if target.is_dir() {
        return Err(format!(
            "No recognized project build file (Cargo.toml, CMakeLists.txt, meson.build, build.zig, go.mod, Makefile, build.ninja, pom.xml, build.gradle, *.csproj/*.sln, tsconfig.json, package.json, pyproject.toml, or build.sh) found for {}. Pass a source file as `target`.",
            target.display()
        ));
    }

    let dir = target.parent().unwrap_or(Path::new(".")).to_path_buf();
    let src = target.to_string_lossy().into_owned();
    let out_dir = build_cache_dir(target);
    let stem = target.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "a".into());
    let binary = out_dir.join(if cfg!(windows) { format!("{stem}.exe") } else { stem.clone() });
    let bin_s = binary.to_string_lossy().into_owned();
    let native = |program: &str, base: &[&str]| -> BuildPlan {
        let mut args: Vec<String> = base.iter().map(|s| s.to_string()).collect();
        args.extend(flags.iter().cloned());
        let check = mode == Mode::Check;
        if program.contains("rustc") {
            if check {
                args.extend(["--emit=metadata".into(), "-o".into(), out_dir.join("check.rmeta").to_string_lossy().into_owned()]);
            } else {
                args.extend(["-o".into(), bin_s.clone()]);
            }
        } else if check {
            args.push("-fsyntax-only".into());
        } else {
            args.extend(["-o".into(), bin_s.clone()]);
        }
        BuildPlan {
            kind: "native",
            steps: vec![Step { program: program.to_owned(), args, cwd: dir.clone() }],
            binary: (!check).then(|| binary.clone()),
            cargo_dir: None,
            output_dir: None,
            runs_itself: false,
        }
    };
    let none_found = |what: &str| format!("No {what} found on this system (see the toolchains tool).");
    let plan = match ext.as_str() {
        "c" => {
            let cc = pick(compiler, &["gcc", "clang", "cc"]).ok_or_else(|| none_found("C compiler"))?;
            native(cc, &["-g", "-O0", "-Wall", "-Wextra", "-fdiagnostics-color=never", &format!("-I{}", dir.display()), &src, "-lm"])
        }
        "cc" | "cpp" | "cxx" | "c++" => {
            let cxx = pick(compiler, &["g++", "clang++", "c++"]).ok_or_else(|| none_found("C++ compiler"))?;
            native(cxx, &["-g", "-O0", "-Wall", "-Wextra", "-std=c++20", "-fdiagnostics-color=never", &format!("-I{}", dir.display()), &src])
        }
        "rs" => {
            let rc = pick(compiler, &["rustc"]).ok_or_else(|| none_found("Rust compiler"))?;
            native(rc, &["-g", "--edition=2021", "--color=never", "--error-format=short", &src])
        }
        "zig" => {
            let z = pick(compiler, &["zig"]).ok_or_else(|| none_found("Zig compiler"))?;
            let emit = format!("-femit-bin={bin_s}");
            let mut args = vec!["build-exe", &src, emit.as_str()];
            if mode == Mode::Check {
                args = vec!["ast-check", &src];
            }
            args.extend(flags_ref.iter());
            BuildPlan {
                kind: "zig",
                steps: vec![Step::new(z, &args, &dir)],
                binary: (mode != Mode::Check).then(|| binary.clone()),
                cargo_dir: None,
                output_dir: None,
                runs_itself: false,
            }
        }
        "go" => {
            let g = pick(compiler, &["go"]).ok_or_else(|| none_found("Go toolchain"))?;
            let mut args: Vec<&str> = match mode {
                Mode::Check => vec!["vet", &src],
                Mode::Test => vec!["test", "./..."],
                _ => vec!["build", "-gcflags=all=-N -l", "-o", &bin_s, &src],
            };
            args.extend(flags_ref.iter());
            BuildPlan {
                kind: "go",
                steps: vec![Step::new(g, &args, &dir)],
                binary: matches!(mode, Mode::Build | Mode::Run).then(|| binary.clone()),
                cargo_dir: None,
                output_dir: None,
                runs_itself: mode == Mode::Test,
            }
        }
        "java" => {
            let j = pick(compiler, &["javac"]).ok_or_else(|| none_found("Java compiler"))?;
            let out = out_dir.to_string_lossy().into_owned();
            let mut args = vec!["-g", "-Xlint:all", "-d", out.as_str(), src.as_str()];
            args.extend(flags_ref.iter());
            let mut steps = vec![Step::new(j, &args, &dir)];
            if mode == Mode::Run {
                steps.push(Step::new("java", &["-cp", &out, &stem], &dir));
            }
            BuildPlan { kind: "java", steps, binary: None, cargo_dir: None, output_dir: None, runs_itself: mode == Mode::Run }
        }
        "py" => {
            let py = pick(compiler, &["python3", "python"]).ok_or_else(|| none_found("Python interpreter"))?;
            let steps = if mode == Mode::Run {
                let mut a = vec![src.as_str()];
                a.extend(flags_ref.iter());
                vec![Step::new(py, &a, &dir)]
            } else {
                vec![Step::new(py, &["-m", "py_compile", &src], &dir)]
            };
            BuildPlan { kind: "python", steps, binary: None, cargo_dir: None, output_dir: None, runs_itself: mode == Mode::Run }
        }
        "js" | "mjs" | "cjs" => {
            let n = pick(compiler, &["node"]).ok_or_else(|| none_found("Node.js"))?;
            let steps = if mode == Mode::Run {
                vec![Step::new(n, &[&src], &dir)]
            } else {
                vec![Step::new(n, &["--check", &src], &dir)]
            };
            BuildPlan { kind: "node", steps, binary: None, cargo_dir: None, output_dir: None, runs_itself: mode == Mode::Run }
        }
        "ts" | "tsx" => {
            let t = pick(compiler, &["tsc"]).ok_or_else(|| none_found("TypeScript compiler (tsc)"))?;
            let mut args = vec!["--noEmit", "--pretty", "false", src.as_str()];
            if find_upwards(target, "tsconfig.json", project_root).is_some() {
                args = vec!["--noEmit", "--pretty", "false", "-p", "."];
            }
            args.extend(flags_ref.iter());
            BuildPlan { kind: "tsc", steps: vec![Step::new(t, &args, &dir)], binary: None, cargo_dir: None, output_dir: None, runs_itself: false }
        }
        "h" | "hpp" | "hh" | "hxx" => {
            let cxx = pick(compiler, &["g++", "clang++"]).ok_or_else(|| none_found("C++ compiler"))?;
            let mut args = vec!["-fsyntax-only", "-Wall", "-x", "c++-header", src.as_str()];
            args.extend(flags_ref.iter());
            BuildPlan { kind: "native", steps: vec![Step::new(cxx, &args, &dir)], binary: None, cargo_dir: None, output_dir: None, runs_itself: false }
        }
        _ => {
            let Some(c) = compiler else {
                return Err(format!(
                    "Don't know how to compile '.{ext}' files. Pass `compiler` (and `flags`), or use run_command."
                ));
            };
            let mut args = flags_ref.clone();
            args.push(&src);
            BuildPlan { kind: "custom", steps: vec![Step::new(c, &args, &dir)], binary: None, cargo_dir: None, output_dir: None, runs_itself: false }
        }
    };
    if matches!(plan.kind, "native" | "zig" | "go" | "java") {
        std::fs::create_dir_all(&out_dir).map_err(|e| format!("cannot create {}: {e}", out_dir.display()))?;
    }
    Ok(plan)
}

/// Writes a throwaway program to a scratch folder (one per snippet) and returns its path.
pub fn scratch_target(code: &str, language: &str) -> Result<PathBuf, String> {
    let file = match language.trim().to_ascii_lowercase().as_str() {
        "c" => "main.c",
        "cpp" | "c++" | "cxx" | "cc" => "main.cpp",
        "rust" | "rs" => "main.rs",
        "go" | "golang" => "main.go",
        "zig" => "main.zig",
        "java" => "Main.java",
        "python" | "py" | "python3" => "main.py",
        "javascript" | "js" | "node" => "main.js",
        "typescript" | "ts" => "main.ts",
        other => return Err(format!("unsupported snippet language '{other}' (c, cpp, rust, go, zig, java, python, javascript, typescript)")),
    };
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (code, file).hash(&mut h);
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir)
        .join("umbra-code-editor/scratch")
        .join(format!("{:016x}", h.finish()));
    std::fs::create_dir_all(&base).map_err(|e| format!("cannot create {}: {e}", base.display()))?;
    let path = base.join(file);
    std::fs::write(&path, code).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(path)
}

// ---------------------------------------------------------------------------------------------
// Diagnostics

/// Parses `file:line[:col]: severity: message` lines (gcc, clang, rustc short format, go,
/// javac, tsc's `file(line,col): error`) into structured diagnostics.
pub fn parse_diagnostics(output: &str, base: &Path) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for raw in output.lines() {
        let line = raw.trim_end();
        if out.len() >= MAX_DIAGNOSTICS {
            break;
        }
        if let Some(d) = parse_colon_diag(line).or_else(|| parse_tsc_diag(line)) {
            let (file, l, c, sev, msg) = d;
            let path = Path::new(&file);
            let full = if path.is_absolute() { path.to_path_buf() } else { base.join(path) };
            let shown = if full.is_file() { full.display().to_string() } else { file.clone() };
            let entry = json!({"file": shown, "line": l, "column": c, "severity": sev, "message": msg});
            if !out.contains(&entry) {
                out.push(entry);
            }
        }
    }
    out
}

type Diag = (String, usize, Option<usize>, String, String);

fn parse_colon_diag(line: &str) -> Option<Diag> {
    // Skip a Windows drive letter so "C:\x.c:3:1: error" still splits correctly.
    let skip = if line.len() > 2 && line.as_bytes()[1] == b':' && line.as_bytes()[0].is_ascii_alphabetic() { 2 } else { 0 };
    let rest = &line[skip..];
    let mut parts = rest.splitn(5, ':');
    let file = format!("{}{}", &line[..skip], parts.next()?.trim());
    if file.is_empty() || file.contains(' ') && !file.contains('/') {
        return None;
    }
    let l: usize = parts.next()?.trim().parse().ok()?;
    let third = parts.next()?;
    let (col, sev_part, msg_part) = match third.trim().parse::<usize>() {
        Ok(c) => (Some(c), parts.next()?.to_owned(), parts.next().unwrap_or("").to_owned()),
        Err(_) => (None, third.to_owned(), parts.collect::<Vec<_>>().join(":")),
    };
    let sev_word = sev_part.trim().to_ascii_lowercase();
    let known = ["error", "warning", "note", "help", "fatal error"];
    let sev_key = sev_word.split(['[', ' ']).next().unwrap_or("");
    let (sev, msg) = if known.contains(&sev_word.as_str()) || known.contains(&sev_key) {
        let sev = if sev_word.starts_with("fatal") { "error" } else { sev_key };
        let code = sev_word.find('[').map(|i| sev_part.trim()[i..].to_owned()).unwrap_or_default();
        (sev.to_owned(), format!("{code} {}", msg_part.trim()).trim().to_owned())
    } else if col.is_some() {
        // go: "file.go:3:2: undefined: x"
        ("error".to_owned(), format!("{}:{}", sev_part.trim(), msg_part).trim_end_matches(':').trim().to_owned())
    } else {
        return None;
    };
    let ext_ok = Path::new(&file).extension().is_some();
    ext_ok.then_some((file, l, col, sev, msg))
}

fn parse_tsc_diag(line: &str) -> Option<Diag> {
    // src/a.ts(12,5): error TS2322: Type ...
    let open = line.find('(')?;
    let close = line[open..].find("):")? + open;
    let (l, c) = line[open + 1..close].split_once(',')?;
    let rest = line[close + 2..].trim();
    let (sev, msg) = rest.split_once(' ')?;
    if !matches!(sev, "error" | "warning") {
        return None;
    }
    Some((line[..open].to_owned(), l.parse().ok()?, c.parse().ok(), sev.to_owned(), msg.trim().to_owned()))
}

// ---------------------------------------------------------------------------------------------
// compile

pub struct Resolved {
    pub target: PathBuf,
    pub project_root: Option<PathBuf>,
    pub saved: Vec<String>,
}

fn str_list(args: &Value, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
        .unwrap_or_default()
}

fn optional_deadline(args: &Value, started: Instant) -> Option<Instant> {
    args.get("timeout_secs")
        .and_then(Value::as_u64)
        .filter(|&s| s > 0)
        .map(|s| started + Duration::from_secs(s.max(5)))
}

fn remaining_timeout(deadline: Option<Instant>, min_secs: u64) -> Option<Duration> {
    deadline.map(|d| d.saturating_duration_since(Instant::now()).max(Duration::from_secs(min_secs)))
}

struct BuildOutcome {
    ok: bool,
    report: Vec<Value>,
    diagnostics: Vec<Value>,
    binary: Option<PathBuf>,
    timed_out: bool,
    cancelled: bool,
}

fn run_build(
    plan: &BuildPlan,
    deadline: Option<Instant>,
    program_args: &[String],
    stdin: Option<&str>,
    cancel: &AtomicBool,
    progress_label: &str,
    on_progress: &mut dyn FnMut(String),
) -> BuildOutcome {
    let mut report = Vec::new();
    let mut all_output = String::new();
    let mut ok = true;
    let mut timed_out = false;
    let mut cancelled = false;
    let base = plan.steps.first().map(|s| s.cwd.clone()).unwrap_or_default();
    for (i, step) in plan.steps.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            ok = false;
            cancelled = true;
            break;
        }
        let left = remaining_timeout(deadline, 1);
        let mut cmd = tool_command(&step.program);
        cmd.args(&step.args).current_dir(&step.cwd);
        let last = i + 1 == plan.steps.len();
        let mut shown = step.display();
        if last && plan.runs_itself && !program_args.is_empty() {
            if plan.kind == "cargo" {
                cmd.arg("--");
            }
            cmd.args(program_args);
            shown.push_str(&format!(" {}", program_args.join(" ")));
        }
        let step_label = if progress_label.is_empty() {
            format!("Running {}", step.program)
        } else if plan.steps.len() > 1 {
            format!("{progress_label} (step {}/{}: {})", i + 1, plan.steps.len(), step.program)
        } else {
            progress_label.to_owned()
        };
        let r = run_process_with_progress(
            cmd,
            if last && plan.runs_itself { stdin } else { None },
            left,
            cancel,
            &step_label,
            on_progress,
        );
        all_output.push_str(&r.stderr);
        all_output.push('\n');
        all_output.push_str(&r.stdout);
        all_output.push('\n');
        let step_ok = r.success();
        let mut entry = json!({
            "command": shown,
            "cwd": step.cwd.display().to_string(),
            "exit_code": r.exit_code,
            "ok": step_ok,
        });
        if let Some(e) = &r.spawn_error {
            entry["error"] = json!(format!("could not start: {e}"));
        }
        if r.timed_out {
            entry["timed_out"] = json!(true);
            timed_out = true;
        }
        if r.cancelled {
            entry["cancelled"] = json!(true);
            cancelled = true;
        }
        if let Some(sig) = r.signal {
            entry["signal"] = json!(signal_name(sig));
        }
        if !r.stdout.trim().is_empty() {
            entry["stdout"] = json!(truncate(&r.stdout, MAX_OUTPUT_CHARS / 2));
        }
        if !r.stderr.trim().is_empty() {
            entry["stderr"] = json!(truncate(&r.stderr, MAX_OUTPUT_CHARS / 2));
        }
        report.push(entry);
        if !step_ok {
            ok = false;
            break;
        }
    }
    let mut binary = plan.binary.clone();
    if ok && binary.is_none() {
        if let Some(dir) = &plan.cargo_dir {
            binary = cargo_binary(&all_output, dir);
        } else if let Some(dir) = &plan.output_dir {
            binary = newest_executable_in(dir);
        }
    }
    BuildOutcome { ok, report, diagnostics: parse_diagnostics(&all_output, &base), binary, timed_out, cancelled }
}

fn newest_executable_in(dir: &Path) -> Option<PathBuf> {
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    let rd = std::fs::read_dir(dir).ok()?;
    for entry in rd.flatten() {
        let p = entry.path();
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name.starts_with('.') || name.ends_with(".sh") || name.ends_with(".so") || name.ends_with(".a") {
            continue;
        }
        #[cfg(unix)]
        let exec = {
            use std::os::unix::fs::PermissionsExt;
            meta.permissions().mode() & 0o111 != 0
        };
        #[cfg(not(unix))]
        let exec = p.extension().is_some_and(|e| e == "exe");
        if exec {
            if let Ok(t) = meta.modified() {
                if best.as_ref().is_none_or(|(bt, _)| t > *bt) {
                    best = Some((t, p));
                }
            }
        }
    }
    best.map(|(_, p)| p)
}

/// The executable a cargo build produced: from the "Running `target/debug/x`" line, else the
/// newest executable in target/debug.
fn cargo_binary(output: &str, dir: &Path) -> Option<PathBuf> {
    for line in output.lines() {
        if let Some(rest) = line.trim().strip_prefix("Running `") {
            let exe = rest.split(['`', ' ']).next()?;
            let p = dir.join(exe);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let target_dir = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from).unwrap_or_else(|| dir.join("target"));
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    let entries = ["debug", "release"]
        .iter()
        .filter_map(|d| std::fs::read_dir(target_dir.join(d)).ok())
        .flat_map(|rd| rd.flatten());
    for entry in entries {
        let p = entry.path();
        let Ok(meta) = entry.metadata() else { continue };
        #[cfg(unix)]
        let exec = {
            use std::os::unix::fs::PermissionsExt;
            meta.is_file() && meta.permissions().mode() & 0o111 != 0
        };
        #[cfg(not(unix))]
        let exec = p.extension().is_some_and(|e| e == "exe");
        if exec {
            let t = meta.modified().ok()?;
            if best.as_ref().is_none_or(|(bt, _)| t > *bt) {
                best = Some((t, p));
            }
        }
    }
    best.map(|(_, p)| p)
}

fn signal_name(sig: i32) -> String {
    let name = match sig {
        4 => "SIGILL",
        6 => "SIGABRT",
        7 => "SIGBUS",
        8 => "SIGFPE",
        9 => "SIGKILL",
        11 => "SIGSEGV",
        13 => "SIGPIPE",
        15 => "SIGTERM",
        _ => "",
    };
    if name.is_empty() { format!("signal {sig}") } else { name.to_owned() }
}

pub fn compile(args: &Value, resolved: &Resolved) -> Value {
    let never = AtomicBool::new(false);
    compile_with_progress(args, resolved, &never, &mut |_| {})
}

pub fn compile_with_progress(
    args: &Value,
    resolved: &Resolved,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(String),
) -> Value {
    let started = Instant::now();
    let mode = Mode::parse(args.get("mode").and_then(Value::as_str));
    let mode_name = format!("{mode:?}").to_lowercase();
    let compiler = args.get("compiler").and_then(Value::as_str).filter(|s| !s.trim().is_empty());
    let flags = str_list(args, "flags");
    let program_args = str_list(args, "program_args");
    let stdin = args.get("stdin").and_then(Value::as_str);
    let deadline = optional_deadline(args, started);

    let plan = match plan_build(&resolved.target, resolved.project_root.as_deref(), mode, compiler, &flags, false) {
        Ok(p) => p,
        Err(e) => {
            let elapsed = round_secs(started.elapsed());
            return json!({
                "ok": false,
                "status": "failed",
                "elapsed_secs": elapsed,
                "summary": format!("Compiler could not start: {e}"),
                "error": e,
                "target": resolved.target.display().to_string(),
            });
        }
    };
    let label = format!("Compiling ({} {mode_name})", plan.kind);
    let built = run_build(&plan, deadline, &program_args, stdin, cancel, &label, on_progress);
    let errors = built.diagnostics.iter().filter(|d| d["severity"] == "error").count();
    let warnings = built.diagnostics.iter().filter(|d| d["severity"] == "warning").count();
    let mut out = json!({
        "ok": built.ok,
        "target": resolved.target.display().to_string(),
        "toolchain": plan.kind,
        "mode": mode_name,
        "errors": errors,
        "warnings": warnings,
        "diagnostics": built.diagnostics,
        "steps": built.report,
    });
    if built.timed_out {
        out["timed_out"] = json!(true);
    }
    if built.cancelled {
        out["cancelled"] = json!(true);
    }
    if !resolved.saved.is_empty() {
        out["saved_before_build"] = json!(resolved.saved);
    }
    if let Some(bin) = &built.binary {
        out["binary"] = json!(bin.display().to_string());
    }
    // Run the freshly built executable.
    let mut run_timed_out = false;
    let mut run_cancelled = false;
    if built.ok && mode == Mode::Run && !plan.runs_itself {
        match &built.binary {
            Some(bin) => {
                let mut cmd = new_command(&bin.to_string_lossy());
                cmd.args(&program_args).current_dir(resolved.target.parent().filter(|_| resolved.target.is_file()).unwrap_or(&resolved.target));
                let left = remaining_timeout(deadline, 5);
                let r = run_process_with_progress(cmd, stdin, left, cancel, "Running compiled program", on_progress);
                let mut run = json!({
                    "exit_code": r.exit_code,
                    "stdout": truncate(&r.stdout, MAX_OUTPUT_CHARS / 2),
                    "stderr": truncate(&r.stderr, MAX_OUTPUT_CHARS / 2),
                });
                if let Some(sig) = r.signal {
                    run["crashed"] = json!(signal_name(sig));
                    run["hint"] = json!("Use the debug tool on this target to see where it crashed.");
                }
                if r.timed_out {
                    run["timed_out"] = json!(true);
                    run_timed_out = true;
                }
                if r.cancelled {
                    run["cancelled"] = json!(true);
                    run_cancelled = true;
                }
                out["run"] = run;
            }
            None => out["run"] = json!({"error": "The build did not report an executable to run."}),
        }
    }
    let elapsed = round_secs(started.elapsed());
    let status = if built.cancelled || run_cancelled {
        "cancelled"
    } else if built.timed_out || run_timed_out {
        "timed_out"
    } else if built.ok {
        "finished"
    } else {
        "failed"
    };
    let summary = match status {
        "cancelled" => format!("Compiler ({} {mode_name}) cancelled after {elapsed:.1}s.", plan.kind),
        "timed_out" => format!("Compiler ({} {mode_name}) timed out after {elapsed:.1}s.", plan.kind),
        "finished" => format!(
            "Compiler ({} {mode_name}) finished in {elapsed:.1}s: succeeded ({errors} errors, {warnings} warnings).",
            plan.kind
        ),
        _ => format!(
            "Compiler ({} {mode_name}) finished in {elapsed:.1}s: failed ({errors} errors, {warnings} warnings).",
            plan.kind
        ),
    };
    out["status"] = json!(status);
    out["elapsed_secs"] = json!(elapsed);
    let summary = if status == "failed" && mode == Mode::Test {
        let step=out["steps"].as_array().and_then(|steps|steps.iter().find(|step|step["ok"]==false));
        let detail=step.and_then(|step|step["stderr"].as_str().or_else(||step["stdout"].as_str()))
            .and_then(|text|text.lines().rev().find(|line|!line.trim().is_empty())).unwrap_or("See the failed test command output.");
        format!("Tests ({} {mode_name}) failed after {elapsed:.1}s. {} compiler errors; runtime/test failures are separate. {}", plan.kind, errors, truncate(detail,240))
    } else { summary };
    out["summary"] = json!(summary);
    out
}

// ---------------------------------------------------------------------------------------------
// debug

/// A gdb command script: breakpoints whose commands print the stop and continue (capped at
/// `max_stops`), then run, then a crash report.
pub fn gdb_script(breakpoints: &[String], watches: &[String], commands: &[String], max_stops: u64, program_args: &[String], has_stdin: bool, stdin_file: &Path) -> String {
    let mut s = String::new();
    s.push_str("set pagination off\nset confirm off\nset width 0\nset print pretty on\nset print elements 64\n");
    s.push_str("set breakpoint pending on\nset debuginfod enabled off\nset disable-randomization on\n");
    s.push_str("set $umbra_stops = 0\n");
    let on_stop = |s: &mut String, label: &str| {
        s.push_str("commands\n  silent\n  set $umbra_stops = $umbra_stops + 1\n");
        s.push_str(&format!("  printf \"\\n=== stop %d at {label} ===\\n\", $umbra_stops\n"));
        s.push_str("  frame\n  bt 6\n  info args\n  info locals\n");
        for c in commands {
            s.push_str(&format!("  echo >>> {}\\n\n  {c}\n", c.replace('\\', "\\\\")));
        }
        s.push_str(&format!(
            "  if $umbra_stops >= {max_stops}\n    printf \"\\n=== reached max_stops ({max_stops}); stopping ===\\n\"\n    kill\n  else\n    continue\n  end\nend\n"
        ));
    };
    for b in breakpoints {
        s.push_str(&format!("break {b}\n"));
        on_stop(&mut s, &b.replace('"', "'"));
    }
    if !watches.is_empty() {
        // Watchpoints need a running frame: stop at main first, add them, continue.
        s.push_str("tbreak main\n");
    }
    let mut run = String::from("run");
    for a in program_args {
        run.push(' ');
        run.push_str(&shell_quote(a));
    }
    if has_stdin {
        run.push_str(&format!(" < {}", shell_quote(&stdin_file.to_string_lossy())));
    }
    s.push_str(&run);
    s.push('\n');
    if !watches.is_empty() {
        for w in watches {
            s.push_str(&format!("watch {w}\n"));
            on_stop(&mut s, &format!("watch {}", w.replace('"', "'")));
        }
        s.push_str("continue\n");
    }
    // Reached when the program exits, crashes, or was killed at max_stops.
    s.push_str("echo \\n=== program stopped ===\\n\n");
    s.push_str("info program\n");
    s.push_str("bt full 12\n");
    s
}

fn shell_quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:,+".contains(c)) {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// An lldb command script: each breakpoint prints the stop and continues.
pub fn lldb_script(breakpoints: &[String], commands: &[String], max_stops: u64, program_args: &[String], has_stdin: bool, stdin_file: &Path) -> String {
    let mut s = String::from("settings set auto-confirm true\nsettings set target.disable-aslr true\n");
    if has_stdin {
        s.push_str(&format!("settings set target.input-path {}\n", stdin_file.display()));
    }
    if !program_args.is_empty() {
        s.push_str(&format!("settings set target.run-args {}\n", program_args.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" ")));
    }
    for (i, b) in breakpoints.iter().enumerate() {
        let n = i + 1;
        let set = match b.rsplit_once(':') {
            Some((f, l)) if l.chars().all(|c| c.is_ascii_digit()) && !l.is_empty() => format!("breakpoint set --file {f} --line {l}"),
            _ => format!("breakpoint set --name {b}"),
        };
        s.push_str(&set);
        s.push('\n');
        let mut cmd = format!("breakpoint command add {n} -o \"frame info\" -o \"thread backtrace -c 6\" -o \"frame variable\"");
        for c in commands {
            cmd.push_str(&format!(" -o \"{}\"", c.replace('"', "\\\"")));
        }
        cmd.push_str(" -o \"continue\"");
        s.push_str(&cmd);
        s.push('\n');
    }
    // Stops after `max_stops` hits in total are not capped in lldb; the timeout still applies.
    let _ = max_stops;
    s.push_str("run\n");
    s
}

#[allow(dead_code)]
pub fn debug(args: &Value, resolved: &Resolved) -> Value {
    let never = AtomicBool::new(false);
    debug_with_progress(args, resolved, &never, &mut |_| {})
}

pub fn debug_with_progress(
    args: &Value,
    resolved: &Resolved,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(String),
) -> Value {
    let started = Instant::now();
    let deadline = optional_deadline(args, started);
    let breakpoints = str_list(args, "breakpoints");
    let commands = str_list(args, "commands");
    let watches = str_list(args, "watch");
    let program_args = str_list(args, "program_args");
    let stdin = args.get("stdin").and_then(Value::as_str);
    let max_stops = args.get("max_stops").and_then(Value::as_u64).unwrap_or(DEFAULT_MAX_STOPS).clamp(1, 500);

    let mut out = json!({});
    if !resolved.saved.is_empty() {
        out["saved_before_build"] = json!(resolved.saved);
    }

    // The program: given, or built with debug info.
    let explicit = args.get("program").and_then(Value::as_str).filter(|s| !s.trim().is_empty());
    let (program, is_rust) = match explicit {
        Some(p) => {
            let path = PathBuf::from(p);
            let path = if path.is_relative() {
                resolved.project_root.as_ref().map(|r| r.join(&path)).filter(|p| p.is_file()).unwrap_or(path)
            } else {
                path
            };
            if !path.is_file() {
                return json!({
                    "ok": false,
                    "status": "failed",
                    "elapsed_secs": round_secs(started.elapsed()),
                    "summary": format!("Debugger could not start: program not found: {}", path.display()),
                    "error": format!("program not found: {}", path.display()),
                });
            }
            (path, false)
        }
        None => {
            let plan = match plan_build(&resolved.target, resolved.project_root.as_deref(), Mode::Run, None, &[], true) {
                Ok(p) => p,
                Err(e) => return json!({
                    "ok": false,
                    "status": "failed",
                    "elapsed_secs": round_secs(started.elapsed()),
                    "summary": format!("Debugger build failed: {e}"),
                    "error": e,
                }),
            };
            if matches!(plan.kind, "python" | "node" | "java" | "tsc") {
                return json!({"ok": false, "status": "failed", "elapsed_secs": round_secs(started.elapsed()), "error": format!("The debug tool drives native debuggers (gdb/lldb); {} code isn't supported. Use compile with mode \"run\" instead.", plan.kind)});
            }
            let built = run_build(&plan, deadline, &[], None, cancel, "Debugging (building)", on_progress);
            out["build"] = json!({"ok": built.ok, "steps": built.report, "diagnostics": built.diagnostics});
            if built.cancelled {
                let elapsed = round_secs(started.elapsed());
                out["ok"] = json!(false);
                out["cancelled"] = json!(true);
                out["status"] = json!("cancelled");
                out["elapsed_secs"] = json!(elapsed);
                out["summary"] = json!(format!("Debugger cancelled during build after {elapsed:.1}s."));
                return out;
            }
            if !built.ok {
                let elapsed = round_secs(started.elapsed());
                out["ok"] = json!(false);
                out["status"] = json!(if built.timed_out { "timed_out" } else { "failed" });
                out["elapsed_secs"] = json!(elapsed);
                out["summary"] = json!(format!("Debugger build failed after {elapsed:.1}s."));
                out["error"] = json!("The build failed; fix the errors first.");
                return out;
            }
            let Some(bin) = built.binary else {
                let elapsed = round_secs(started.elapsed());
                out["ok"] = json!(false);
                out["status"] = json!("failed");
                out["elapsed_secs"] = json!(elapsed);
                out["summary"] = json!("Debugger could not find a built executable.");
                out["error"] = json!("The build did not produce an executable I could find. Pass it as `program`.");
                return out;
            };
            (bin, plan.kind == "cargo" || resolved.target.extension().is_some_and(|e| e == "rs"))
        }
    };

    if cancel.load(Ordering::Relaxed) {
        let elapsed = round_secs(started.elapsed());
        out["ok"] = json!(false);
        out["cancelled"] = json!(true);
        out["status"] = json!("cancelled");
        out["elapsed_secs"] = json!(elapsed);
        out["summary"] = json!(format!("Debugger cancelled after {elapsed:.1}s."));
        return out;
    }

    let wanted = args.get("debugger").and_then(Value::as_str);
    let use_lldb = match wanted {
        Some("lldb") => true,
        Some(_) => false,
        None => which("gdb").is_none() && which("lldb").is_some(),
    };
    let scratch = build_cache_dir(&program).join("debug");
    if let Err(e) = std::fs::create_dir_all(&scratch) {
        return json!({"ok": false, "status": "failed", "elapsed_secs": round_secs(started.elapsed()), "error": format!("cannot create {}: {e}", scratch.display())});
    }
    let stdin_file = scratch.join("stdin.txt");
    if let Some(text) = stdin {
        let _ = std::fs::write(&stdin_file, text);
    }
    let script_path = scratch.join(if use_lldb { "script.lldb" } else { "script.gdb" });
    let (debugger, mut cmd, script) = if use_lldb {
        let dbg = if is_rust && which("rust-lldb").is_some() { "rust-lldb" } else { "lldb" };
        let script = lldb_script(&breakpoints, &commands, max_stops, &program_args, stdin.is_some(), &stdin_file);
        let mut c = tool_command(dbg);
        c.arg("--batch").arg("--no-lldbinit").arg("-s").arg(&script_path).arg("-k").arg("thread backtrace all").arg("-k").arg("frame variable").arg("--").arg(&program);
        (dbg, c, script)
    } else {
        if which("gdb").is_none() {
            return json!({"ok": false, "status": "failed", "elapsed_secs": round_secs(started.elapsed()), "error": "Neither gdb nor lldb is installed."});
        }
        let dbg = if is_rust && which("rust-gdb").is_some() { "rust-gdb" } else { "gdb" };
        let script = gdb_script(&breakpoints, &watches, &commands, max_stops, &program_args, stdin.is_some(), &stdin_file);
        let mut c = tool_command(dbg);
        c.arg("-q").arg("-nx").arg("-batch").arg("-x").arg(&script_path).arg(&program);
        (dbg, c, script)
    };
    if let Err(e) = std::fs::write(&script_path, &script) {
        return json!({"ok": false, "status": "failed", "elapsed_secs": round_secs(started.elapsed()), "error": format!("cannot write the debugger script: {e}")});
    }
    let cwd = if resolved.target.is_dir() { resolved.target.clone() } else { resolved.target.parent().map(Path::to_path_buf).unwrap_or_default() };
    if cwd.is_dir() {
        cmd.current_dir(&cwd);
    }
    let left = remaining_timeout(deadline, 5);
    let r = run_process_with_progress(cmd, None, left, cancel, &format!("Debugging ({debugger})"), on_progress);
    if let Some(e) = r.spawn_error {
        return json!({"ok": false, "status": "failed", "elapsed_secs": round_secs(started.elapsed()), "summary": format!("Could not start {debugger}: {e}"), "error": format!("could not start {debugger}: {e}")});
    }
    let transcript = clean_debugger_output(&r.stdout, &r.stderr);
    let crashed = ["SIGSEGV", "SIGABRT", "SIGFPE", "SIGBUS", "SIGILL", "stop reason = EXC_", "stop reason = signal"]
        .iter()
        .find(|s| transcript.contains(*s))
        .map(|s| s.trim_start_matches("stop reason = ").to_owned());
    let exit_code = transcript
        .lines()
        .find_map(|l| l.split("exited with code ").nth(1).map(|c| c.trim().trim_end_matches(']').to_owned()))
        .or_else(|| transcript.contains("exited normally").then(|| "0".to_owned()));
    let stops = transcript.matches("=== stop ").count();
    let elapsed = round_secs(started.elapsed());
    let status = if r.cancelled {
        "cancelled"
    } else if r.timed_out {
        "timed_out"
    } else {
        "finished"
    };
    let summary = if r.cancelled {
        format!("Debugger ({debugger}) cancelled after {elapsed:.1}s.")
    } else if r.timed_out {
        format!("Debugger ({debugger}) timed out after {elapsed:.1}s ({stops} breakpoint hits).")
    } else if let Some(sig) = &crashed {
        format!("Debugger ({debugger}) finished in {elapsed:.1}s: crashed with {sig} ({stops} breakpoint hits).")
    } else if let Some(code) = &exit_code {
        format!("Debugger ({debugger}) finished in {elapsed:.1}s: exited with code {code} ({stops} breakpoint hits).")
    } else {
        format!("Debugger ({debugger}) finished in {elapsed:.1}s ({stops} breakpoint hits).")
    };
    out["ok"] = json!(!r.timed_out && !r.cancelled);
    out["status"] = json!(status);
    out["elapsed_secs"] = json!(elapsed);
    out["summary"] = json!(summary);
    out["debugger"] = json!(debugger);
    out["program"] = json!(program.display().to_string());
    out["breakpoint_hits"] = json!(stops);
    if let Some(c) = crashed {
        out["crashed"] = json!(c);
    }
    if let Some(code) = exit_code {
        out["exit_code"] = json!(code);
    }
    if r.cancelled {
        out["cancelled"] = json!(true);
    }
    if r.timed_out {
        out["timed_out"] = json!(true);
        out["hint"] = json!("The debugger was stopped at the timeout (the program may wait for input or loop). Pass stdin, fewer breakpoints, or a larger timeout_secs.");
    }
    out["transcript"] = json!(truncate(&transcript, MAX_OUTPUT_CHARS));
    out
}

/// Drops debugger noise (thread start/exit chatter, debuginfod and libthread_db notices).
fn clean_debugger_output(stdout: &str, stderr: &str) -> String {
    let noise = [
        "[Thread debugging using libthread_db",
        "Using host libthread_db library",
        "[New Thread ",
        "[Thread ",
        "[Inferior 1 (process",
        "Download failed",
        "debuginfod",
        "warning: Error disabling address space randomization",
    ];
    let mut out = String::new();
    for line in stdout.lines().chain(stderr.lines()) {
        if line.contains("[Inferior 1 (process") {
            // Keep the exit line, it carries the exit code.
            if let Some(i) = line.find(") ") {
                out.push_str(&format!("[program{}\n", &line[i + 1..]));
            }
            continue;
        }
        if noise.iter().any(|n| line.contains(n)) {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

// ---------------------------------------------------------------------------------------------
// profile

/// Whether perf may sample user-space programs for this user.
fn perf_usable() -> bool {
    if which("perf").is_none() {
        return false;
    }
    std::fs::read_to_string("/proc/sys/kernel/perf_event_paranoid")
        .ok()
        .and_then(|v| v.trim().parse::<i32>().ok())
        .is_none_or(|v| v <= 2)
}

/// Extra flags that make a build fit for profiling: optimized, with symbols and frame pointers
/// (and `-pg` instrumentation for gprof).
fn profiling_flags(target: &Path, gprof: bool) -> Vec<String> {
    let ext = target.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    let in_cargo = (target.is_dir() || ext == "rs") && find_upwards(target, "Cargo.toml", None).is_some();
    let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    if in_cargo {
        return v(&["--release", "--config", "profile.release.debug=true"]);
    }
    match ext.as_str() {
        "c" | "cc" | "cpp" | "cxx" | "c++" => {
            let mut f = v(&["-O2", "-fno-omit-frame-pointer"]);
            if gprof {
                // gprof only sees real calls: keep functions out of line so each gets its time.
                f.extend(["-pg".into(), "-fno-inline".into()]);
            }
            f
        }
        "rs" => v(&["-C", "opt-level=2", "-C", "force-frame-pointers=yes"]),
        _ => Vec::new(),
    }
}

/// Parses `perf report --stdio` lines like `  23.45%  prog  libc.so  [.] func`.
pub fn parse_perf_report(text: &str, top: usize) -> Vec<Value> {
    let mut out = Vec::new();
    for line in text.lines() {
        let l = line.trim();
        if l.starts_with('#') || l.is_empty() {
            continue;
        }
        let Some((pct, rest)) = l.split_once('%') else { continue };
        let Ok(pct) = pct.trim().parse::<f64>() else { continue };
        let Some(sym_at) = rest.find("] ") else { continue };
        let before = rest[..sym_at].split_whitespace().collect::<Vec<_>>();
        let function = rest[sym_at + 2..].trim().to_owned();
        let object = before.iter().rev().nth(1).copied().unwrap_or("");
        out.push(json!({"function": function, "self_percent": pct, "object": object}));
        if out.len() >= top {
            break;
        }
    }
    out
}

/// Parses gprof's flat profile (`-b -p`).
pub fn parse_gprof_flat(text: &str, top: usize) -> Vec<Value> {
    let mut out = Vec::new();
    for line in text.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 4 {
            continue;
        }
        let (Ok(pct), Ok(_cum), Ok(self_s)) = (cols[0].parse::<f64>(), cols[1].parse::<f64>(), cols[2].parse::<f64>()) else {
            continue;
        };
        // With call counts there are 7 columns before the name, otherwise 3.
        let (calls, name_at) = match cols.get(3).and_then(|c| c.parse::<u64>().ok()) {
            Some(c) if cols.len() >= 7 => (Some(c), 6),
            _ => (None, 3),
        };
        let function = cols[name_at..].join(" ");
        if function.is_empty() {
            continue;
        }
        out.push(json!({"function": function, "self_percent": pct, "self_seconds": self_s, "calls": calls}));
        if out.len() >= top {
            break;
        }
    }
    out
}

struct Timing {
    wall: Vec<f64>,
    user: Vec<f64>,
    sys: Vec<f64>,
    max_rss_kb: Vec<u64>,
    exit_code: Option<i32>,
    crashed: Option<String>,
    stdout: String,
    stderr: String,
    timed_out: bool,
    cancelled: bool,
}

/// Runs the program `runs` times, measuring wall/user/sys time and peak memory (GNU time).
#[allow(clippy::too_many_arguments)]
fn time_runs(
    program: &Path,
    args: &[String],
    stdin: Option<&str>,
    cwd: &Path,
    runs: usize,
    deadline: Option<Instant>,
    scratch: &Path,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(String),
) -> Timing {
    let gnu_time = Path::new("/usr/bin/time").is_file();
    let mut t = Timing {
        wall: vec![],
        user: vec![],
        sys: vec![],
        max_rss_kb: vec![],
        exit_code: None,
        crashed: None,
        stdout: String::new(),
        stderr: String::new(),
        timed_out: false,
        cancelled: false,
    };
    let time_file = scratch.join("time.txt");
    for run_idx in 0..runs {
        if cancel.load(Ordering::Relaxed) {
            t.cancelled = true;
            break;
        }
        let left = deadline.map(|d| d.saturating_duration_since(Instant::now()));
        if left.is_some_and(|l| l < Duration::from_millis(200)) {
            t.timed_out = true;
            break;
        }
        let mut cmd = if gnu_time {
            let mut c = new_command("/usr/bin/time");
            c.arg("-f").arg("%e %U %S %M").arg("-o").arg(&time_file).arg(program);
            c
        } else {
            new_command(&program.to_string_lossy())
        };
        cmd.args(args).current_dir(cwd);
        let started = Instant::now();
        let label = format!("Profiling (timing run {}/{runs})", run_idx + 1);
        let r = run_process_with_progress(cmd, stdin, left, cancel, &label, on_progress);
        let wall = started.elapsed().as_secs_f64();
        if r.cancelled {
            t.cancelled = true;
            break;
        }
        if r.timed_out {
            t.timed_out = true;
            break;
        }
        t.exit_code = r.exit_code;
        if let Some(sig) = r.signal {
            t.crashed = Some(signal_name(sig));
        }
        t.stdout = r.stdout;
        t.stderr = r.stderr;
        let parsed = gnu_time
            .then(|| std::fs::read_to_string(&time_file).ok())
            .flatten()
            .and_then(|txt| {
                let last = txt.lines().rev().find(|l| l.split_whitespace().count() == 4)?.to_owned();
                let v: Vec<&str> = last.split_whitespace().collect();
                Some((v[0].parse::<f64>().ok()?, v[1].parse::<f64>().ok()?, v[2].parse::<f64>().ok()?, v[3].parse::<u64>().ok()?))
            });
        match parsed {
            Some((e, u, sy, m)) => {
                t.wall.push(e.max(wall.min(e + 0.01)));
                t.user.push(u);
                t.sys.push(sy);
                t.max_rss_kb.push(m);
            }
            None => t.wall.push(wall),
        }
        if t.crashed.is_some() {
            break;
        }
        // GNU time's own "Command exited with non-zero status" line is noise.
        t.stderr = t.stderr.lines().filter(|l| !l.starts_with("Command exited with")).collect::<Vec<_>>().join("\n");
    }
    t
}

fn stats(v: &[f64]) -> Value {
    if v.is_empty() {
        return Value::Null;
    }
    let mut s = v.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let r3 = |x: f64| (x * 1000.0).round() / 1000.0;
    json!({"min": r3(s[0]), "median": r3(s[s.len() / 2]), "max": r3(s[s.len() - 1])})
}

#[allow(dead_code)]
pub fn profile(args: &Value, resolved: &Resolved) -> Value {
    let never = AtomicBool::new(false);
    profile_with_progress(args, resolved, &never, &mut |_| {})
}

pub fn profile_with_progress(
    args: &Value,
    resolved: &Resolved,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(String),
) -> Value {
    let started = Instant::now();
    let deadline = optional_deadline(args, started);
    let program_args = str_list(args, "program_args");
    let stdin = args.get("stdin").and_then(Value::as_str);
    let runs = args.get("runs").and_then(Value::as_u64).unwrap_or(3).clamp(1, 20) as usize;
    let top = args.get("top").and_then(Value::as_u64).unwrap_or(25).clamp(5, 100) as usize;
    let memory = args.get("kind").and_then(Value::as_str) == Some("memory");
    let wanted = args.get("profiler").and_then(Value::as_str).unwrap_or("auto").to_ascii_lowercase();

    let mut out = json!({"kind": if memory { "memory" } else { "cpu" }});
    if !resolved.saved.is_empty() {
        out["saved_before_build"] = json!(resolved.saved);
    }
    let ext = resolved.target.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    let cwd = if resolved.target.is_dir() {
        resolved.target.clone()
    } else {
        resolved.target.parent().map(Path::to_path_buf).unwrap_or_default()
    };

    // Python: cProfile on the script itself.
    let explicit = args.get("program").and_then(Value::as_str).filter(|s| !s.trim().is_empty());
    if explicit.is_none() && ext == "py" {
        return profile_python(&resolved.target, &program_args, stdin, top, deadline, out, cancel, on_progress);
    }

    let is_c_family = matches!(ext.as_str(), "c" | "cc" | "cpp" | "cxx" | "c++");
    let use_perf = !memory && (wanted == "perf" || (wanted == "auto" && perf_usable()));
    let has_valgrind = which("valgrind").is_some();
    let use_callgrind = !memory && !use_perf && (wanted == "callgrind" || (wanted == "auto" && has_valgrind));
    let use_gprof = !memory && !use_perf && !use_callgrind && is_c_family && which("gprof").is_some() && matches!(wanted.as_str(), "auto" | "gprof");

    // The program: given, or built optimized with debug info.
    let program = match explicit {
        Some(p) => {
            let path = PathBuf::from(p);
            let path = if path.is_relative() {
                resolved.project_root.as_ref().map(|r| r.join(&path)).filter(|p| p.is_file()).unwrap_or(path)
            } else {
                path
            };
            if !path.is_file() {
                return json!({
                    "ok": false,
                    "status": "failed",
                    "elapsed_secs": round_secs(started.elapsed()),
                    "summary": format!("Profiler could not start: program not found: {}", path.display()),
                    "error": format!("program not found: {}", path.display()),
                });
            }
            path
        }
        None => {
            let flags = profiling_flags(&resolved.target, use_gprof);
            let plan = match plan_build(&resolved.target, resolved.project_root.as_deref(), Mode::Run, None, &flags, true) {
                Ok(p) => p,
                Err(e) => return json!({
                    "ok": false,
                    "status": "failed",
                    "elapsed_secs": round_secs(started.elapsed()),
                    "summary": format!("Profiler build failed: {e}"),
                    "error": e,
                }),
            };
            if matches!(plan.kind, "node" | "java" | "tsc") {
                return json!({"ok": false, "status": "failed", "elapsed_secs": round_secs(started.elapsed()), "error": format!("Profiling {} code isn't supported by this tool; use run_command with that runtime's profiler.", plan.kind)});
            }
            let built = run_build(&plan, deadline, &[], None, cancel, "Profiling (building)", on_progress);
            out["build"] = json!({
                "ok": built.ok,
                "commands": built.report.iter().map(|s| s["command"].clone()).collect::<Vec<_>>(),
                "diagnostics": built.diagnostics,
            });
            if built.cancelled {
                let elapsed = round_secs(started.elapsed());
                out["ok"] = json!(false);
                out["cancelled"] = json!(true);
                out["status"] = json!("cancelled");
                out["elapsed_secs"] = json!(elapsed);
                out["summary"] = json!(format!("Profiler cancelled during build after {elapsed:.1}s."));
                return out;
            }
            if !built.ok {
                let elapsed = round_secs(started.elapsed());
                out["ok"] = json!(false);
                out["status"] = json!(if built.timed_out { "timed_out" } else { "failed" });
                out["elapsed_secs"] = json!(elapsed);
                out["summary"] = json!(format!("Profiler build failed after {elapsed:.1}s."));
                out["error"] = json!("The build failed; fix the errors first.");
                out["steps"] = json!(built.report);
                return out;
            }
            match built.binary {
                Some(b) => b,
                None => {
                    let elapsed = round_secs(started.elapsed());
                    out["ok"] = json!(false);
                    out["status"] = json!("failed");
                    out["elapsed_secs"] = json!(elapsed);
                    out["summary"] = json!("Profiler could not find a built executable.");
                    out["error"] = json!("The build did not produce an executable I could find. Pass it as `program`.");
                    return out;
                }
            }
        }
    };
    out["program"] = json!(program.display().to_string());
    out["optimized_build"] = json!(explicit.is_none() && !profiling_flags(&resolved.target, false).is_empty());

    let scratch = build_cache_dir(&program).join("profile");
    if let Err(e) = std::fs::create_dir_all(&scratch) {
        return json!({"ok": false, "status": "failed", "elapsed_secs": round_secs(started.elapsed()), "error": format!("cannot create {}: {e}", scratch.display())});
    }
    let run_cwd = if use_gprof { scratch.clone() } else { cwd.clone() };
    let _ = std::fs::remove_file(scratch.join("gmon.out"));

    // Timing (and, for gprof builds, the gmon.out profile of the last run).
    let timing = time_runs(&program, &program_args, stdin, &run_cwd, runs, deadline, &scratch, cancel, on_progress);
    let mut timing_json = json!({"runs": timing.wall.len(), "wall_seconds": stats(&timing.wall)});
    if !timing.user.is_empty() {
        timing_json["user_seconds"] = stats(&timing.user);
        timing_json["system_seconds"] = stats(&timing.sys);
        let peak = timing.max_rss_kb.iter().copied().max().unwrap_or(0);
        timing_json["peak_memory_mb"] = json!((peak as f64 / 1024.0 * 10.0).round() / 10.0);
    }
    out["timing"] = timing_json;
    out["exit_code"] = json!(timing.exit_code);
    if let Some(c) = &timing.crashed {
        out["crashed"] = json!(c);
    }
    if !timing.stdout.trim().is_empty() {
        out["stdout"] = json!(truncate(&timing.stdout, 1500));
    }
    if !timing.stderr.trim().is_empty() {
        out["stderr"] = json!(truncate(&timing.stderr, 1500));
    }
    if timing.cancelled {
        let elapsed = round_secs(started.elapsed());
        out["ok"] = json!(false);
        out["cancelled"] = json!(true);
        out["status"] = json!("cancelled");
        out["elapsed_secs"] = json!(elapsed);
        out["summary"] = json!(format!("Profiler cancelled after {elapsed:.1}s."));
        return out;
    }
    if timing.timed_out {
        out["timed_out"] = json!(true);
        out["hint"] = json!("The runs did not finish before the timeout: pass a smaller input, fewer runs, or a larger timeout_secs.");
    }

    let left = || remaining_timeout(deadline, 5);
    let mut prof_cancelled = false;
    let mut prof_timed_out = false;

    if use_perf {
        let data = scratch.join("perf.data");
        let mut rec = tool_command("perf");
        rec.arg("record").arg("-g").arg("-F").arg("999").arg("-o").arg(&data).arg("--").arg(&program).args(&program_args).current_dir(&cwd);
        let r = run_process_with_progress(rec, stdin, left(), cancel, "Profiling (perf record)", on_progress);
        prof_cancelled = r.cancelled;
        prof_timed_out = r.timed_out;
        if r.cancelled {
            out["profiler"] = json!("perf");
        } else if r.stderr.contains("perf_event_paranoid") || r.stderr.contains("Permission denied") || !data.is_file() {
            out["profiler"] = json!("time");
            out["note"] = json!(format!("perf could not record: {}", truncate(r.stderr.trim(), 400)));
        } else {
            let mut rep = tool_command("perf");
            rep.arg("report").arg("-i").arg(&data).arg("--stdio").arg("--no-children").arg("-g").arg("none").arg("--percent-limit").arg("0.5").arg("--sort").arg("dso,symbol");
            let rr = run_process_with_progress(rep, None, left(), cancel, "Profiling (perf report)", on_progress);
            prof_cancelled = rr.cancelled;
            out["profiler"] = json!("perf");
            out["hotspots"] = json!(parse_perf_report(&rr.stdout, top));
            out["note"] = json!("self_percent = share of CPU samples spent in the function itself (callees excluded).");
        }
    } else if use_callgrind || (memory && has_valgrind && matches!(wanted.as_str(), "auto" | "massif")) {
        let tool = if memory { "massif" } else { "callgrind" };
        let file = scratch.join(format!("{tool}.out"));
        let mut c = tool_command("valgrind");
        c.arg(format!("--tool={tool}")).arg(format!("--{tool}-out-file={}", file.display())).arg(&program).args(&program_args).current_dir(&cwd);
        let r = run_process_with_progress(c, stdin, left(), cancel, &format!("Profiling ({tool})"), on_progress);
        prof_cancelled = r.cancelled;
        prof_timed_out = r.timed_out;
        if r.cancelled {
            out["profiler"] = json!(tool);
        } else if !file.is_file() {
            out["profiler"] = json!("time");
            out["note"] = json!(format!("valgrind failed: {}", truncate(r.stderr.trim(), 400)));
        } else {
            let mut a = if memory { tool_command("ms_print") } else { tool_command("callgrind_annotate") };
            if !memory {
                a.arg("--inclusive=no").arg("--auto=yes").arg("--context=0");
            }
            a.arg(&file).current_dir(&cwd);
            let ar = run_process_with_progress(a, None, left(), cancel, &format!("Profiling ({tool} report)"), on_progress);
            prof_cancelled = ar.cancelled;
            out["profiler"] = json!(tool);
            if memory {
                let (peak, tree) = parse_massif(&ar.stdout);
                if let Some(bytes) = peak {
                    out["peak_heap_bytes"] = json!(bytes);
                }
                out["peak_allocations"] = json!(tree);
                out["note"] = json!("massif: heap in use at its peak, and the call paths that allocated it (percent of the peak, bytes, function and file:line).");
            } else {
                let (hot, lines, total) = parse_callgrind(&ar.stdout, &program, &cwd, top);
                out["total_instructions"] = json!(total);
                out["hotspots"] = json!(hot);
                out["hot_lines"] = json!(lines);
                out["note"] = json!("callgrind counts executed instructions (exact and repeatable; the program runs about 50x slower). hotspots = per function, self cost; in_program = false marks library and loader code. hot_lines = the source lines with the most instructions, which also shows inlined functions.");
            }
        }
    } else if use_gprof {
        let gmon = scratch.join("gmon.out");
        if gmon.is_file() {
            let mut g = tool_command("gprof");
            g.arg("-b").arg("-p").arg(&program).arg(&gmon);
            let gr = run_process_with_progress(g, None, left(), cancel, "Profiling (gprof)", on_progress);
            prof_cancelled = gr.cancelled;
            let hot = parse_gprof_flat(&gr.stdout, top);
            out["profiler"] = json!("gprof");
            if hot.is_empty() {
                out["note"] = json!("gprof collected no samples (the program ran too briefly). Give it more work, e.g. a bigger input or a loop.");
            } else {
                out["hotspots"] = json!(hot);
                out["note"] = json!("gprof: self_percent = share of sampled time in the function itself; calls = exact call counts.");
            }
        } else {
            out["profiler"] = json!("time");
            out["note"] = json!("The gprof-instrumented program wrote no gmon.out (it must exit normally, not crash or be killed).");
        }
    } else {
        out["profiler"] = json!("time");
    }

    if !memory && out["profiler"] != "perf" && which("perf").is_some() && !perf_usable() {
        out["perf_note"] = json!("perf (sampling, any native language, no rebuild) is installed but blocked for normal users. The user can allow it with: sudo sysctl kernel.perf_event_paranoid=1");
    }
    if out["profiler"] == "time" {
        let mut hints = Vec::new();
        if !has_valgrind {
            hints.push("Installing valgrind enables callgrind (CPU) and massif (memory) profiles.");
        }
        if !is_c_family && which("perf").is_none() {
            hints.push("Installing perf (linux-tools) enables CPU sampling for any native language.");
        }
        hints.push("Only timing and peak memory were measured. To locate the hot spot anyway, time variants with the profile tool, or write a small benchmark with `code`.");
        out["hints"] = json!(hints);
    }
    let elapsed = round_secs(started.elapsed());
    let ok = !prof_cancelled && !prof_timed_out && !timing.timed_out && timing.crashed.is_none();
    let profiler_name = out["profiler"].as_str().unwrap_or("time").to_owned();
    let status = if prof_cancelled {
        "cancelled"
    } else if timing.timed_out || prof_timed_out {
        "timed_out"
    } else if ok {
        "finished"
    } else {
        "failed"
    };
    let summary = match status {
        "cancelled" => format!("Profiler ({profiler_name}) cancelled after {elapsed:.1}s."),
        "timed_out" => format!("Profiler ({profiler_name}) timed out after {elapsed:.1}s."),
        "finished" => format!(
            "Profiler ({profiler_name}) finished in {elapsed:.1}s ({} timed runs).",
            timing.wall.len()
        ),
        _ => format!("Profiler ({profiler_name}) finished in {elapsed:.1}s with errors."),
    };
    if prof_cancelled {
        out["cancelled"] = json!(true);
    }
    if prof_timed_out {
        out["timed_out"] = json!(true);
    }
    out["ok"] = json!(ok);
    out["status"] = json!(status);
    out["elapsed_secs"] = json!(elapsed);
    out["summary"] = json!(summary);
    out
}

/// Parses `callgrind_annotate --inclusive=no --auto=yes` output into the hottest functions
/// and source lines (with line numbers, counted through the annotated listings).
pub fn parse_callgrind(text: &str, program: &Path, base: &Path, top: usize) -> (Vec<Value>, Vec<Value>, Option<u64>) {
    let num = |s: &str| s.replace(',', "").parse::<u64>().ok();
    // "30,910,845 (99.40%)  rest"
    let split_count = |line: &str| -> Option<(u64, f64, String)> {
        let l = line.trim_start();
        let (count, rest) = l.split_once(' ')?;
        let count = num(count)?;
        let rest = rest.trim_start();
        let close = rest.strip_prefix('(')?.find("%)")?;
        let pct = rest[1..1 + close].trim().parse::<f64>().ok()?;
        Some((count, pct, rest[close + 3..].trim_start_matches(' ').to_owned()))
    };
    let program_s = program.to_string_lossy();
    let mut total = None;
    let mut functions = Vec::new();
    let mut hot_lines: Vec<(f64, Value)> = Vec::new();
    let mut section = "";
    let mut file = String::new();
    let mut line_no = 0usize;
    for raw in text.lines() {
        if raw.starts_with("-- Auto-annotated source:") {
            section = "source";
            file = raw.trim_start_matches("-- Auto-annotated source:").trim().to_owned();
            line_no = 0;
            continue;
        }
        if let Some(rest) = raw.strip_prefix("-- line ") {
            if let Some(n) = rest.split_whitespace().next().and_then(|n| n.parse::<usize>().ok()) {
                line_no = n - 1;
            }
            continue;
        }
        if raw.starts_with("Ir") && raw.contains("file:function") {
            section = "functions";
            continue;
        }
        if raw.starts_with("-----") || raw.starts_with("-- ") {
            if section == "functions" && !functions.is_empty() {
                section = "";
            }
            continue;
        }
        match section {
            "functions" => {
                if let Some((count, pct, rest)) = split_count(raw) {
                    let (loc, object) = match rest.rfind(" [") {
                        Some(i) if rest.ends_with(']') => (rest[..i].to_owned(), rest[i + 2..rest.len() - 1].to_owned()),
                        _ => (rest.clone(), String::new()),
                    };
                    let (src, func) = match loc.rsplit_once(':') {
                        Some((f, n)) => (f.to_owned(), n.to_owned()),
                        None => (String::new(), loc.clone()),
                    };
                    if functions.len() < top {
                        functions.push(json!({
                            "function": func,
                            "file": src,
                            "self_percent": pct,
                            "instructions": count,
                            "in_program": object.is_empty() || object == program_s,
                        }));
                    }
                }
            }
            "source" => {
                let body = raw.trim_start();
                if body.is_empty() {
                    continue;
                }
                // Call lines ("=> callee (Nx)") belong to the line above.
                let is_call = |rest: &str| rest.trim_start().starts_with("=> ");
                if let Some(code) = body.strip_prefix('.') {
                    if !is_call(code) {
                        line_no += 1;
                    }
                    continue;
                }
                if let Some((count, pct, rest)) = split_count(raw) {
                    if is_call(&rest) {
                        continue;
                    }
                    // The footer ("N (p%)  events annotated") ends the listings.
                    if rest.trim() == "events annotated" || rest.trim().starts_with("percentage of events annotated") {
                        section = "";
                        continue;
                    }
                    line_no += 1;
                    if pct >= 0.5 {
                        let path = Path::new(&file);
                        let shown = if path.is_relative() && base.join(path).is_file() { base.join(path).display().to_string() } else { file.clone() };
                        hot_lines.push((
                            pct,
                            json!({"file": shown, "line": line_no, "percent": pct, "instructions": count, "code": rest.trim()}),
                        ));
                    }
                }
            }
            _ => {
                if raw.contains("PROGRAM TOTALS") {
                    total = raw.split_whitespace().next().and_then(num);
                }
            }
        }
    }
    hot_lines.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let lines = hot_lines.into_iter().take(15).map(|(_, v)| v).collect();
    (functions, lines, total)
}

/// From `ms_print` output: the peak heap size and the allocation tree of the peak snapshot.
pub fn parse_massif(text: &str) -> (Option<u64>, String) {
    let lines: Vec<&str> = text.lines().collect();
    let Some(at) = lines.iter().rposition(|l| l.contains("(heap allocation functions)")) else {
        return (None, String::new());
    };
    let peak = lines[at]
        .split_once('(')
        .and_then(|(_, r)| r.split_once("B)"))
        .and_then(|(n, _)| n.replace(',', "").parse::<u64>().ok());
    let mut tree = vec![lines[at].trim().to_owned()];
    for l in &lines[at + 1..] {
        let t = l.trim_start();
        if t.is_empty() || t.starts_with("---") {
            break;
        }
        if t.starts_with("->") || t.starts_with('|') {
            tree.push(l.trim_end().to_owned());
        }
        if tree.len() >= 40 {
            break;
        }
    }
    (peak, tree.join("\n"))
}

#[allow(clippy::too_many_arguments)]
fn profile_python(
    script: &Path,
    args: &[String],
    stdin: Option<&str>,
    top: usize,
    deadline: Option<Instant>,
    mut out: Value,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(String),
) -> Value {
    let Some(py) = ["python3", "python"].into_iter().find(|p| which(p).is_some()) else {
        return json!({"ok": false, "status": "failed", "summary": "No Python interpreter found.", "error": "No Python interpreter found."});
    };
    let scratch = build_cache_dir(script).join("profile");
    let _ = std::fs::create_dir_all(&scratch);
    let stats_file = scratch.join("cprofile.out");
    let cwd = script.parent().map(Path::to_path_buf).unwrap_or_default();
    let mut c = tool_command(py);
    c.arg("-m").arg("cProfile").arg("-o").arg(&stats_file).arg(script).args(args).current_dir(&cwd);
    let started = Instant::now();
    let r = run_process_with_progress(
        c,
        stdin,
        remaining_timeout(deadline, 5),
        cancel,
        "Profiling (cProfile)",
        on_progress,
    );
    let wall = started.elapsed();
    out["timing"] = json!({"runs": 1, "wall_seconds": stats(&[wall.as_secs_f64()])});
    out["exit_code"] = json!(r.exit_code);
    if !r.stdout.trim().is_empty() {
        out["stdout"] = json!(truncate(&r.stdout, 1500));
    }
    if !r.stderr.trim().is_empty() {
        out["stderr"] = json!(truncate(&r.stderr, 2500));
    }
    if r.timed_out {
        out["timed_out"] = json!(true);
    }
    if r.cancelled {
        out["cancelled"] = json!(true);
    }
    out["profiler"] = json!("cprofile");
    if !r.cancelled && stats_file.is_file() {
        let code = format!(
            "import pstats,sys\ns=pstats.Stats(sys.argv[1]);s.strip_dirs();s.sort_stats('tottime').print_stats({top})"
        );
        let mut p = tool_command(py);
        p.arg("-c").arg(code).arg(&stats_file);
        let pr = run_process_with_progress(p, None, Some(Duration::from_secs(20)), cancel, "Profiling (cProfile report)", on_progress);
        let report: String = pr.stdout.lines().skip_while(|l| !l.contains("ncalls")).collect::<Vec<_>>().join("\n");
        out["report"] = json!(truncate(&report, MAX_OUTPUT_CHARS));
        out["note"] = json!("cProfile sorted by tottime (time in the function itself); cumtime includes callees.");
    }
    let elapsed = round_secs(started.elapsed());
    let ok = !r.cancelled && !r.timed_out && r.exit_code == Some(0);
    let status = if r.cancelled {
        "cancelled"
    } else if r.timed_out {
        "timed_out"
    } else if ok {
        "finished"
    } else {
        "failed"
    };
    let summary = match status {
        "cancelled" => format!("Profiler (cprofile) cancelled after {elapsed:.1}s."),
        "timed_out" => format!("Profiler (cprofile) timed out after {elapsed:.1}s."),
        "finished" => format!("Profiler (cprofile) finished in {elapsed:.1}s."),
        _ => format!("Profiler (cprofile) finished in {elapsed:.1}s with errors."),
    };
    out["ok"] = json!(ok);
    out["status"] = json!(status);
    out["elapsed_secs"] = json!(elapsed);
    out["summary"] = json!(summary);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_alias_is_shared_by_all_build_tools_and_preserves_literal_paths() {
        assert_eq!(normalize_build_target(Some(" project ")), None);
        assert_eq!(normalize_build_target(Some("PROJECT")), None);
        assert_eq!(normalize_build_target(None), None);
        assert_eq!(normalize_build_target(Some("./project")), Some("./project"));
        assert_eq!(normalize_build_target(Some("project/src/lib.rs")), Some("project/src/lib.rs"));
        assert_eq!(normalize_build_target(Some("/tmp/project")), Some("/tmp/project"));
    }

    #[test]
    fn parses_gcc_rustc_go_and_tsc_diagnostics() {
        let out = "\
small.c:5:3: error: 'x' undeclared (first use in this function)
small.c:9:10: warning: unused variable 'y' [-Wunused-variable]
src/main.rs:3:9: error[E0425]: cannot find value `z` in this scope
main.go:7:2: undefined: foo
src/a.ts(12,5): error TS2322: Type 'string' is not assignable to type 'number'.
In file included from x.h:1:
make: *** [Makefile:3: all] Error 1";
        let d = parse_diagnostics(out, Path::new("/nonexistent"));
        assert_eq!(d.len(), 5, "{d:#?}");
        assert_eq!(d[0]["line"], 5);
        assert_eq!(d[0]["severity"], "error");
        assert_eq!(d[1]["severity"], "warning");
        assert_eq!(d[2]["message"], "[E0425] cannot find value `z` in this scope");
        assert_eq!(d[3]["message"], "undefined: foo");
        assert_eq!(d[4]["line"], 12);
    }

    #[test]
    fn gdb_script_caps_stops_and_runs_with_args() {
        let s = gdb_script(&["a.c:3".into()], &[], &["print n".into()], 5, &["x y".into()], true, Path::new("/tmp/in.txt"));
        assert!(s.contains("break a.c:3\ncommands\n"));
        assert!(s.contains("if $umbra_stops >= 5"));
        assert!(s.contains("  print n\n"));
        assert!(s.contains("run 'x y' < /tmp/in.txt\n"));
    }

    #[test]
    fn plans_single_c_file_into_cache() {
        if which("gcc").is_none() && which("clang").is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("umbra-devtools-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("t.c");
        std::fs::write(&src, "#include <stdio.h>\nint main(void){ int *p = 0; printf(\"hi\\n\"); return 0; }\n").unwrap();
        let resolved = Resolved { target: src.clone(), project_root: Some(dir.clone()), saved: vec![] };
        let out = compile(&json!({"mode": "run"}), &resolved);
        assert_eq!(out["ok"], true, "{out:#}");
        assert_eq!(out["run"]["stdout"], "hi\n");
        assert!(!dir.join("t").exists(), "binary must not land in the project");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_perf_and_gprof_reports() {
        let perf = "# Samples: 1K\n#\n    61.20%  prog   [.] slow_sum\n    20.05%  prog   [.] main\n     5.00%  libc.so.6  [.] __memmove_avx_unaligned\n";
        let p = parse_perf_report(perf, 10);
        assert_eq!(p.len(), 3);
        assert_eq!(p[0]["function"], "slow_sum");
        assert_eq!(p[0]["self_percent"], 61.2);
        let gp = "Flat profile:\n\nEach sample counts as 0.01 seconds.\n  %   cumulative   self              self     total\n time   seconds   seconds    calls  ms/call  ms/call  name\n 75.00      0.03     0.03        1    30.00    30.00  slow_sum\n 25.00      0.04     0.01                             frame_dummy\n";
        let g = parse_gprof_flat(gp, 10);
        assert_eq!(g.len(), 2, "{g:?}");
        assert_eq!(g[0]["function"], "slow_sum");
        assert_eq!(g[0]["calls"], 1);
        assert_eq!(g[1]["function"], "frame_dummy");
    }

    #[test]
    fn parses_callgrind_and_massif() {
        let cg = "--------------------------------------------------------------------------------
Ir                  
--------------------------------------------------------------------------------
31,095,983 (100.0%)  PROGRAM TOTALS

--------------------------------------------------------------------------------
Ir                   file:function
--------------------------------------------------------------------------------
30,910,845 (99.40%)  m.c:main [/x/m]
    47,906 ( 0.15%)  ./elf/dl-lookup.c:do_lookup_x [/usr/lib/ld-linux-x86-64.so.2]

--------------------------------------------------------------------------------
-- Auto-annotated source: m.c
--------------------------------------------------------------------------------
Ir                  

         .           #include <stdio.h>
         .           long slow_sum(int n) {
    16,125 ( 0.05%)      for (int i = 0; i < n; i++)
22,290,900 (71.68%)          for (int j = 0; j < 200; j++)
 8,590,000 (27.62%)              s += (i ^ j) % 7;
    19,653 ( 0.06%)  => ???:0x0000000004001080 (100x)
-- line 40 ----------------------------------------
 1,000,000 ( 3.00%)  x++;
--------------------------------------------------------------------------------
Ir
--------------------------------------------------------------------------------
30,910,845 (99.40%)  events annotated
";
        let (f, l, total) = parse_callgrind(cg, Path::new("/x/m"), Path::new("/nonexistent"), 10);
        assert_eq!(total, Some(31_095_983));
        assert_eq!(f.len(), 2);
        assert_eq!(f[0]["function"], "main");
        assert_eq!(f[0]["in_program"], true);
        assert_eq!(f[1]["in_program"], false);
        assert_eq!(l.len(), 3);
        assert_eq!(l[0]["line"], 4);
        assert_eq!(l[0]["percent"], 71.68);
        assert_eq!(l[1]["line"], 5);
        assert_eq!(l[2]["line"], 40);
        let ms = " 49     31,080,389        3,059,416\n99.99% (3,059,000B) (heap allocation functions) malloc/new/new[], --alloc-fns, etc.\n->99.99% (3,059,000B) 0x4001103: leaky (m.c:12)\n  ->99.99% (3,059,000B) 0x40010A0: main (m.c:17)\n\n---\n";
        let (peak, tree) = parse_massif(ms);
        assert_eq!(peak, Some(3_059_000));
        assert!(tree.contains("leaky (m.c:12)"));
        assert!(tree.contains("main (m.c:17)"));
    }

    #[test]
    fn run_process_cancels_promptly_and_reports_progress() {
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(120));
            cancel_bg.store(true, Ordering::Relaxed);
        });
        let mut cmd = new_command("sleep");
        cmd.arg("10");
        let started = Instant::now();
        let mut updates = Vec::new();
        let res = run_process_with_progress(
            cmd,
            None,
            Some(Duration::from_secs(10)),
            &cancel,
            "Compiling (test)",
            &mut |msg| updates.push(msg),
        );
        assert!(res.cancelled, "process should have been cancelled");
        assert!(!res.success());
        assert!(started.elapsed() < Duration::from_secs(2), "cancel took too long: {:?}", started.elapsed());
        assert!(updates.iter().any(|u| u.contains("Compiling (test)")));
    }

    #[test]
    fn compile_reports_status_and_summary() {
        if which("gcc").is_none() && which("clang").is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("umbra-devtools-summary-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("ok.c");
        std::fs::write(&src, "int main(void) { return 0; }\n").unwrap();
        let resolved = Resolved { target: src, project_root: Some(dir.clone()), saved: vec![] };
        let out = compile(&json!({"mode": "check"}), &resolved);
        assert_eq!(out["ok"], true, "{out:#}");
        assert_eq!(out["status"], "finished");
        assert!(out["elapsed_secs"].as_f64().is_some());
        let summary = out["summary"].as_str().unwrap_or("");
        assert!(summary.contains("finished"), "unexpected summary: {summary}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detect_project_finds_upwards_and_nested_wrapper_projects() {
        let base = std::env::temp_dir().join(format!("umbra-detect-proj-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);

        // 1. Nested CMake file with no explicit project_root walks up past src/
        let cm_src = base.join("cpp_app/src");
        std::fs::create_dir_all(&cm_src).unwrap();
        std::fs::write(base.join("cpp_app/CMakeLists.txt"), "project(demo)\n").unwrap();
        let main_cpp = cm_src.join("main.cpp");
        std::fs::write(&main_cpp, "int main() { return 0; }\n").unwrap();
        let det = detect_project(&main_cpp, None).expect("should detect CMake upwards");
        assert_eq!(det.kind, "cmake");
        assert_eq!(det.root, base.join("cpp_app"));

        // 2. Wrapper folder containing a Cargo project one level down
        let inner = base.join("wrapper/inner_rust");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(inner.join("Cargo.toml"), "[package]\nname = \"x\"\nversion = \"0.1.0\"\n").unwrap();
        let det2 = detect_project(&base.join("wrapper"), None).expect("should detect nested Cargo");
        assert_eq!(det2.kind, "cargo");
        assert_eq!(det2.root, inner);

        // 3. Go module directory
        let go_dir = base.join("go_app");
        std::fs::create_dir_all(&go_dir).unwrap();
        std::fs::write(go_dir.join("go.mod"), "module example.com/demo\n").unwrap();
        let det3 = detect_project(&go_dir, None).expect("should detect go.mod");
        assert_eq!(det3.kind, "go");

        let _ = std::fs::remove_dir_all(&base);
    }
}
