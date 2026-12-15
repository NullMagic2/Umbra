//! Module: hex_toolkit.gdk_program
//! Purpose: Own program options, backend admission and native program defaults.
//! Created: 2026-10-28
//! Architecture: Cloned program/application identity feeds display opening, diagnostics, WM_CLASS.
//! No process-global registry, native connection, argv mutation or import-time output;
//! initialization is asynchronous and returns the opened display. Tracing is unsupported.
//! Provenance: GTK3.24.52 gdk.c/gdkdisplaymanager.c option and class semantics, written in Rust.
//! GLib2.84.4 glib-init.c informs debug token folding; no GLib code or ABI is retained.

use std::cell::{Cell, RefCell};
use std::io::Write;
use std::rc::{Rc, Weak};

const WAYLAND_BACKEND: &str = "wayland";
const X11_BACKEND: &str = "x11";
const ALL_BACKENDS: &str = "*";

/// Display server backend supported by HexTk.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkBackendKind {
    Wayland,
    X11,
}

impl GdkBackendKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Wayland => WAYLAND_BACKEND,
            Self::X11 => X11_BACKEND,
        }
    }
}

/// Resolves an ordered, deduplicated list of allowed backends from `allowed_backends`
/// (program policy) and `env_value` (`GDK_BACKEND`).
pub fn resolve_allowed_backends(
    allowed_backends: &str,
    env_value: Option<&str>,
) -> Result<Vec<GdkBackendKind>, GdkProgramError> {
    let allow_any = allowed_backends
        .split(',')
        .any(|token| token.trim() == ALL_BACKENDS);
    let program_allows = |kind: GdkBackendKind| -> bool {
        if allow_any {
            return true;
        }
        allowed_backends
            .split(',')
            .any(|token| token.trim().eq_ignore_ascii_case(kind.as_str()))
    };
    let backend_list = match env_value {
        Some("help") => {
            let _ = writeln!(std::io::stderr().lock(), "Supported GDK backends: wayland, x11");
            allowed_backends
        }
        Some(list) => list,
        None => allowed_backends,
    };
    let mut out = Vec::new();
    let mut push_unique = |kind: GdkBackendKind| {
        if program_allows(kind) && !out.contains(&kind) {
            out.push(kind);
        }
    };
    for raw in backend_list.split(',') {
        let token = raw.trim();
        if token == ALL_BACKENDS {
            #[cfg(target_os = "linux")]
            push_unique(GdkBackendKind::Wayland);
            push_unique(GdkBackendKind::X11);
        } else if token.eq_ignore_ascii_case(WAYLAND_BACKEND) {
            #[cfg(target_os = "linux")]
            push_unique(GdkBackendKind::Wayland);
        } else if token.eq_ignore_ascii_case(X11_BACKEND) {
            push_unique(GdkBackendKind::X11);
        }
    }
    if out.is_empty() {
        return Err(GdkProgramError::NoAllowedBackend);
    }
    Ok(out)
}
const UNKNOWN_PROGRAM_NAME: &str = "<unknown>";
const EMPTY_PATH_BASENAME: &str = ".";
const ROOT_PATH_BASENAME: &str = "/";
const GDK_INIT_FAILURE_STATUS: i32 = 1;
const GDK_OPTION_ENTRY_COUNT: usize = 5;
const GDK_DEBUG_FLAG_COUNT: usize = 14;
const GDK_GL_OPTION_COUNT: usize = 8;
const GDK_GL_OPTIONS: [(&str, GdkGlFlags); GDK_GL_OPTION_COUNT] = [
    ("disable", GdkGlFlags::DISABLE),
    ("always", GdkGlFlags::ALWAYS),
    ("software-draw", GdkGlFlags::SOFTWARE_DRAW),
    ("software-draw-gl", GdkGlFlags::SOFTWARE_DRAW_GL),
    ("software-draw-surface", GdkGlFlags::SOFTWARE_DRAW_SURFACE),
    ("texture-rectangle", GdkGlFlags::TEXTURE_RECTANGLE),
    ("legacy", GdkGlFlags::LEGACY),
    ("gles", GdkGlFlags::GLES),
];
const GDK_DEBUG_OPTIONS: [(GdkDebugFlag, &str); GDK_DEBUG_FLAG_COUNT] = [
    (GdkDebugFlag::Events, "events"),
    (GdkDebugFlag::Misc, "misc"),
    (GdkDebugFlag::DragAndDrop, "dnd"),
    (GdkDebugFlag::InputMethod, "xim"),
    (GdkDebugFlag::NoGrabs, "nograbs"),
    (GdkDebugFlag::Input, "input"),
    (GdkDebugFlag::Cursor, "cursor"),
    (GdkDebugFlag::Multihead, "multihead"),
    (GdkDebugFlag::Xinerama, "xinerama"),
    (GdkDebugFlag::Draw, "draw"),
    (GdkDebugFlag::EventLoop, "eventloop"),
    (GdkDebugFlag::Frames, "frames"),
    (GdkDebugFlag::Settings, "settings"),
    (GdkDebugFlag::OpenGl, "opengl"),
];
const GDK_OPTION_SPECS: [(GdkOptionKind, &str, &str, &str); GDK_OPTION_ENTRY_COUNT] = [
    (
        GdkOptionKind::ProgramClass,
        "class",
        "CLASS",
        "Program class as used by the window manager",
    ),
    (
        GdkOptionKind::ProgramName,
        "name",
        "NAME",
        "Program name as used by the window manager",
    ),
    (
        GdkOptionKind::Display,
        "display",
        "DISPLAY",
        "X display to use",
    ),
    (
        GdkOptionKind::EnableDebug,
        "gdk-debug",
        "FLAGS",
        "GDK debugging flags to set",
    ),
    (
        GdkOptionKind::DisableDebug,
        "gdk-no-debug",
        "FLAGS",
        "GDK debugging flags to unset",
    ),
];

/// Program state shared by every clone of a GdkProgram.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GdkProgramSnapshot {
    pub program_name: Option<String>,
    pub application_name: Option<String>,
    pub program_class: Option<String>,
    pub display_argument: Option<String>,
    pub allowed_backends: String,
    pub show_events: bool,
    pub debug_flags: Vec<GdkDebugFlag>,
    pub startup: GdkStartupPolicy,
    pub core_devices_only: bool,
    pub initialized: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkProgramError {
    InvalidText,
    MissingOptionValue,
    UnsupportedDebugFlag,
    NoAllowedBackend,
    MissingDisplayName,
    ApplicationNameAlreadySet,
    NotInitialized,
}

impl std::fmt::Display for GdkProgramError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "program configuration: {self:?}")
    }
}

impl std::error::Error for GdkProgramError {}

struct ProgramInner {
    state: RefCell<GdkProgramSnapshot>,
    class_from_arguments: Cell<bool>,
    native_windows_reported: Cell<bool>,
}

#[derive(Clone)]
pub struct GdkProgram(Rc<ProgramInner>);

impl std::fmt::Debug for GdkProgram {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        output
            .debug_struct("GdkProgram")
            .field("snapshot", &self.snapshot())
            .finish()
    }
}

impl Default for GdkProgram {
    fn default() -> Self {
        Self::new(None).expect("empty program configuration")
    }
}

impl GdkProgram {
    pub fn new(program_name: Option<&str>) -> Result<Self, GdkProgramError> {
        program_name.map_or(Ok(()), validate_text)?;
        Ok(Self(Rc::new(ProgramInner {
            state: RefCell::new(GdkProgramSnapshot {
                program_name: program_name.map(str::to_owned),
                application_name: None,
                program_class: program_name.map(default_class),
                display_argument: None,
                allowed_backends: ALL_BACKENDS.to_owned(),
                show_events: false,
                debug_flags: Vec::new(),
                startup: GdkStartupPolicy::default(),
                core_devices_only: false,
                initialized: false,
            }),
            class_from_arguments: Cell::new(false),
            native_windows_reported: Cell::new(false),
        })))
    }

    pub fn from_process() -> Result<Self, GdkProgramError> {
        let argument = std::env::args_os().next();
        let name = argument
            .as_deref()
            .map(|argument| {
                std::path::Path::new(argument)
                    .file_name()
                    .unwrap_or(argument)
                    .to_str()
                    .ok_or(GdkProgramError::InvalidText)
            })
            .transpose()?;
        Self::new(name)
    }

    pub fn get_application_name(&self) -> Option<String> {
        let state = self.0.state.borrow();
        state
            .application_name
            .as_ref()
            .or(state.program_name.as_ref())
            .cloned()
    }

    /// Localized application identity is assigned once per shared program authority.
    /// An unset application name follows subsequent program-name changes.
    pub fn set_application_name(&self, name: &str) -> Result<(), GdkProgramError> {
        validate_text(name)?;
        let mut state = self.0.state.borrow_mut();
        if state.application_name.is_some() {
            return Err(GdkProgramError::ApplicationNameAlreadySet);
        }
        state.application_name = Some(name.to_owned());
        Ok(())
    }

    pub fn snapshot(&self) -> GdkProgramSnapshot {
        self.0.state.borrow().clone()
    }

    pub fn shares_authority_with(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    pub fn get_program_class(&self) -> Option<String> {
        self.0.state.borrow().program_class.clone()
    }

    pub fn set_program_class(&self, class: Option<&str>) -> Result<(), GdkProgramError> {
        if self.0.class_from_arguments.get() {
            return Ok(());
        }
        class.map_or(Ok(()), validate_text)?;
        self.0.state.borrow_mut().program_class = class.map(str::to_owned);
        Ok(())
    }

    pub fn get_display_arg_name(&self) -> Option<String> {
        self.0.state.borrow().display_argument.clone()
    }

    pub fn get_show_events(&self) -> bool {
        self.0.state.borrow().show_events
    }

    pub fn set_show_events(&self, enabled: bool) {
        let mut state = self.0.state.borrow_mut();
        state.show_events = enabled;
        if !enabled {
            state
                .debug_flags
                .retain(|flag| *flag != GdkDebugFlag::Events);
        } else if !state.debug_flags.contains(&GdkDebugFlag::Events) {
            state.debug_flags.push(GdkDebugFlag::Events);
        }
    }

    pub fn debug_flags(&self) -> Vec<GdkDebugFlag> {
        self.0.state.borrow().debug_flags.clone()
    }

    pub fn set_allowed_backends(&self, backends: &str) -> Result<(), GdkProgramError> {
        validate_text(backends)?;
        self.0.state.borrow_mut().allowed_backends = backends.to_owned();
        Ok(())
    }

    /// Returns false once GDK is initialized, when the request no longer has an effect.
    pub fn disable_multidevice(&self) -> bool {
        let mut state = self.0.state.borrow_mut();
        if state.initialized {
            return false;
        }
        state.core_devices_only = true;
        true
    }

    /// GOption: pre-parse, then argv[0] names an unnamed program; callbacks (class, name, debug)
    /// stay applied on a later error, --display and argv removal (GOption "--" rule) need success.
    pub fn parse_args(&self, arguments: &mut Vec<String>) -> Result<usize, GdkProgramError> {
        if self.0.state.borrow().initialized {
            return Ok(0);
        }
        for argument in arguments.iter() {
            validate_text(argument)?;
        }
        self.pre_parse_libgtk_only()?;
        {
            let mut state = self.0.state.borrow_mut();
            if state.program_name.is_none() {
                state.program_name = Some(arguments.first().map_or_else(
                    || UNKNOWN_PROGRAM_NAME.to_owned(),
                    |name| path_basename(name),
                ));
            }
        }
        let mut display = None;
        let mut parsed = vec![false; arguments.len()];
        let mut separator = None;
        let mut stop = false;
        let mut has_unknown = false;
        let mut index = 1;
        while index < arguments.len() {
            let argument = arguments[index].as_str();
            if argument.len() > 1 && argument.starts_with('-') && !stop {
                match argument.strip_prefix("--") {
                    Some("") => {
                        separator = Some(index);
                        stop = true;
                    }
                    Some(option) => {
                        let (name, inline) = option
                            .split_once('=')
                            .map_or((option, None), |(name, value)| (name, Some(value)));
                        match GdkOptionKind::from_name(name) {
                            Some(kind) => {
                                parsed[index] = true;
                                let value = match inline {
                                    Some(value) => value,
                                    None => {
                                        index += 1;
                                        let value = arguments
                                            .get(index)
                                            .ok_or(GdkProgramError::MissingOptionValue)?;
                                        parsed[index] = true;
                                        value.as_str()
                                    }
                                };
                                if kind == GdkOptionKind::Display {
                                    display = Some(value.to_owned());
                                } else {
                                    self.apply_parsed_option(kind, value)?;
                                }
                            }
                            None => has_unknown = true,
                        }
                    }
                    None => has_unknown = true,
                }
            } else if has_unknown || argument.starts_with('-') {
                separator = None;
            }
            index += 1;
        }
        if let Some(separator) = separator {
            parsed[separator] = true;
        }
        if let Some(display) = display {
            self.0.state.borrow_mut().display_argument = Some(display);
        }
        let before = arguments.len();
        let mut flags = parsed.into_iter();
        arguments.retain(|_| !flags.next().unwrap_or(false));
        Ok(before - arguments.len())
    }

    fn apply_parsed_option(&self, kind: GdkOptionKind, value: &str) -> Result<(), GdkProgramError> {
        let mut overridden = self.0.class_from_arguments.get();
        let result = apply_option(&mut self.0.state.borrow_mut(), &mut overridden, kind, value);
        self.0.class_from_arguments.set(overridden);
        result
    }

    pub(crate) fn prepare_opening(&self) -> Result<Vec<GdkBackendKind>, GdkProgramError> {
        self.mark_opened()?;
        let state = self.snapshot();
        let environment = match std::env::var("GDK_BACKEND") {
            Ok(value) => Some(value),
            Err(std::env::VarError::NotPresent) => None,
            Err(std::env::VarError::NotUnicode(_)) => {
                return Err(GdkProgramError::NoAllowedBackend);
            }
        };
        resolve_allowed_backends(&state.allowed_backends, environment.as_deref())
    }

    pub(crate) fn preferred_env_display_name(&self) -> Option<String> {
        let env_backend = std::env::var("GDK_BACKEND").ok();
        let allowed = self.snapshot().allowed_backends;
        let backends = resolve_allowed_backends(&allowed, env_backend.as_deref())
            .unwrap_or_else(|_| vec![GdkBackendKind::Wayland, GdkBackendKind::X11]);
        for backend in backends {
            match backend {
                GdkBackendKind::Wayland => {
                    if let Ok(name) = std::env::var("WAYLAND_DISPLAY") {
                        if !name.is_empty() {
                            return Some(name);
                        }
                    }
                }
                GdkBackendKind::X11 => {
                    if let Ok(name) = std::env::var("DISPLAY") {
                        if !name.is_empty() {
                            return Some(name);
                        }
                    }
                }
            }
        }
        None
    }

    /// Runs environment preprocessing once if argument parsing never initialized the program.
    pub(crate) fn mark_opened(&self) -> Result<(), GdkProgramError> {
        if !self.0.state.borrow().initialized {
            self.pre_parse_libgtk_only()?;
        }
        Ok(())
    }

    /// The GDK_NATIVE_WINDOWS warning is printed to stderr and returned once per program
    /// authority; trace requests are returned only, as in a GDK built without the profiler.
    pub fn pre_parse_libgtk_only(&self) -> Result<Vec<GdkStartupWarning>, GdkProgramError> {
        let warnings = self.pre_parse_with_environment(&GdkStartupEnvironment::capture()?)?;
        if warnings.contains(&GdkStartupWarning::NativeWindowsIgnored) {
            let _ = writeln!(
                std::io::stderr().lock(),
                "Gdk-WARNING **: GDK_NATIVE_WINDOWS is not supported in GTK3; \
                 use gdk_window_ensure_native() for native windows."
            );
        }
        Ok(warnings)
    }

    /// Applies GDK_DEBUG, GDK_GL, GDK_RENDERING and tracing input; returns startup warnings.
    pub fn pre_parse_with_environment(
        &self,
        environment: &GdkStartupEnvironment,
    ) -> Result<Vec<GdkStartupWarning>, GdkProgramError> {
        for value in [&environment.debug, &environment.gl, &environment.rendering]
            .into_iter()
            .flatten()
        {
            validate_text(value)?;
        }
        let mut state = self.0.state.borrow_mut();
        state.program_class = state.program_name.as_deref().map(default_class);
        if let Some(value) = &environment.debug {
            state.debug_flags = parse_debug_flags(value);
            state.show_events = state.debug_flags.contains(&GdkDebugFlag::Events);
        }
        if let Some(value) = &environment.gl {
            let keys = GDK_GL_OPTIONS.map(|(name, flags)| (name, flags.bits()));
            state.startup.gl = GdkGlFlags(parse_flag_bits(value, &keys));
        }
        let rendering = match environment.rendering.as_deref() {
            Some("similar") => Some(GdkRenderingMode::Similar),
            Some("image") => Some(GdkRenderingMode::Image),
            Some("recording") => Some(GdkRenderingMode::Recording),
            _ => None,
        };
        if let Some(mode) = rendering {
            state.startup.rendering = mode;
        }
        state.startup.trace = environment.trace;
        state.initialized = true;
        let mut warnings = Vec::new();
        if environment.native_windows && !self.0.native_windows_reported.replace(true) {
            warnings.push(GdkStartupWarning::NativeWindowsIgnored);
        }
        if let Some(trace) = environment.trace {
            warnings.push(GdkStartupWarning::TraceNotSupported(trace));
        }
        Ok(warnings)
    }

    pub(crate) fn show_native_event(&self, event: &crate::x11::X11Event) {
        if !self.get_show_events() {
            return;
        }
        let _ = writeln!(
            std::io::stderr().lock(),
            "Hex Toolkit X11 event {:?}: sequence={:?} synthetic={}",
            std::mem::discriminant(&event.kind),
            event.sequence,
            event.synthetic
        );
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkDebugFlag {
    Events,
    Misc,
    DragAndDrop,
    InputMethod,
    NoGrabs,
    Input,
    Cursor,
    Multihead,
    Xinerama,
    Draw,
    EventLoop,
    Frames,
    Settings,
    OpenGl,
}

impl GdkDebugFlag {
    pub fn name(self) -> &'static str {
        GDK_DEBUG_OPTIONS
            .iter()
            .find(|(flag, _)| *flag == self)
            .map(|(_, name)| *name)
            .expect("fixed GDK debug flag")
    }
}

// Registration owns the same program authority as argument parsing. Consumers can adapt this table
// into their parser without borrowing argv or a foreign option group.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkOptionKind {
    ProgramClass,
    ProgramName,
    Display,
    EnableDebug,
    DisableDebug,
}

impl GdkOptionKind {
    fn from_name(name: &str) -> Option<Self> {
        GDK_OPTION_SPECS
            .iter()
            .find(|(_, candidate, _, _)| *candidate == name)
            .map(|(kind, _, _, _)| *kind)
    }
}

#[derive(Clone)]
pub struct GdkOptionEntry {
    program: GdkProgram,
    pub kind: GdkOptionKind,
    pub long_name: &'static str,
    pub argument_name: &'static str,
    pub description: &'static str,
    pub in_main_group: bool,
}

impl GdkOptionEntry {
    pub fn apply(&self, value: &str) -> Result<(), GdkProgramError> {
        validate_text(value)?;
        let mut next = self.program.snapshot();
        let mut class_from_arguments = self.program.0.class_from_arguments.get();
        apply_option(&mut next, &mut class_from_arguments, self.kind, value)?;
        *self.program.0.state.borrow_mut() = next;
        self.program
            .0
            .class_from_arguments
            .set(class_from_arguments);
        Ok(())
    }
}

pub fn add_option_entries_libgtk_only(program: &GdkProgram, group: &mut Vec<GdkOptionEntry>) {
    for (kind, long_name, argument_name, description) in GDK_OPTION_SPECS {
        group.push(GdkOptionEntry {
            program: program.clone(),
            kind,
            long_name,
            argument_name,
            description,
            in_main_group: kind == GdkOptionKind::Display,
        });
    }
}

fn apply_option(
    next: &mut GdkProgramSnapshot,
    class_from_arguments: &mut bool,
    kind: GdkOptionKind,
    value: &str,
) -> Result<(), GdkProgramError> {
    match kind {
        GdkOptionKind::ProgramClass => {
            if !*class_from_arguments {
                next.program_class = Some(value.to_owned());
            }
            *class_from_arguments = true;
        }
        GdkOptionKind::ProgramName => next.program_name = Some(value.to_owned()),
        GdkOptionKind::Display => next.display_argument = Some(value.to_owned()),
        GdkOptionKind::EnableDebug | GdkOptionKind::DisableDebug => {
            let flags = parse_debug_flags(value);
            if flags.is_empty() && !value.is_empty() {
                return Err(GdkProgramError::UnsupportedDebugFlag);
            }
            if kind == GdkOptionKind::EnableDebug {
                for flag in flags {
                    if !next.debug_flags.contains(&flag) {
                        next.debug_flags.push(flag);
                    }
                }
            } else {
                next.debug_flags.retain(|flag| !flags.contains(flag));
            }
            next.show_events = next.debug_flags.contains(&GdkDebugFlag::Events);
        }
    }
    Ok(())
}

// GTK's debug callback uses GLib's all-except-listed convention; unknown words are ignored if
// another selects. Callers reject a nonempty zero result; help prints the accepted names.
fn parse_debug_flags(value: &str) -> Vec<GdkDebugFlag> {
    let keys: [(&str, u32); GDK_DEBUG_FLAG_COUNT] =
        std::array::from_fn(|index| (GDK_DEBUG_OPTIONS[index].1, 1 << index));
    let selected = parse_flag_bits(value, &keys);
    GDK_DEBUG_OPTIONS
        .into_iter()
        .enumerate()
        .filter(|(index, _)| selected & (1 << index) != 0)
        .map(|(_, (flag, _))| flag)
        .collect()
}

fn parse_flag_bits(value: &str, keys: &[(&str, u32)]) -> u32 {
    if value.eq_ignore_ascii_case("help") {
        let mut output = std::io::stderr().lock();
        let _ = write!(output, "Supported debug values:");
        for (name, _) in keys {
            let _ = write!(output, " {name}");
        }
        let _ = writeln!(output, " all help");
        return 0;
    }
    let normalize = |byte: u8| {
        if byte == b'_' {
            b'-'
        } else {
            byte.to_ascii_lowercase()
        }
    };
    let same = |a: &str, b: &str| {
        a.len() == b.len()
            && a.bytes()
                .zip(b.bytes())
                .all(|(a, b)| normalize(a) == normalize(b))
    };
    let mut selected = 0u32;
    let mut invert = false;
    for token in value.split([':', ';', ',', ' ', '\t']) {
        if same("all", token) {
            invert = true;
        } else {
            for (key, bits) in keys {
                if same(key, token) {
                    selected |= *bits;
                }
            }
        }
    }
    if invert {
        keys.iter().fold(0, |mask, (_, bits)| mask | bits) & !selected
    } else {
        selected
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct GdkGlFlags(u32);

impl GdkGlFlags {
    pub const DISABLE: Self = Self(1 << 0);
    pub const ALWAYS: Self = Self(1 << 1);
    pub const SOFTWARE_DRAW_GL: Self = Self(1 << 2);
    pub const SOFTWARE_DRAW_SURFACE: Self = Self(1 << 3);
    pub const SOFTWARE_DRAW: Self = Self(Self::SOFTWARE_DRAW_GL.0 | Self::SOFTWARE_DRAW_SURFACE.0);
    pub const TEXTURE_RECTANGLE: Self = Self(1 << 4);
    pub const LEGACY: Self = Self(1 << 5);
    pub const GLES: Self = Self(1 << 6);

    pub const fn bits(self) -> u32 {
        self.0
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum GdkRenderingMode {
    #[default]
    Similar,
    Image,
    Recording,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkTraceRequest {
    Descriptor(i32),
    Session,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct GdkStartupPolicy {
    pub gl: GdkGlFlags,
    pub rendering: GdkRenderingMode,
    pub trace: Option<GdkTraceRequest>,
}

// Startup input captured read-only from the process environment; nothing is ever written back.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct GdkStartupEnvironment {
    pub debug: Option<String>,
    pub gl: Option<String>,
    pub rendering: Option<String>,
    pub native_windows: bool,
    pub trace: Option<GdkTraceRequest>,
}

impl GdkStartupEnvironment {
    pub fn capture() -> Result<Self, GdkProgramError> {
        // Undecodable bytes become replacement characters, which match no GDK key, as in C.
        let read = |name| std::env::var_os(name).map(|value| value.to_string_lossy().into_owned());
        let trace = match read("GTK_TRACE_FD") {
            Some(value) => trace_descriptor(&value)
                .ok()
                .map(GdkTraceRequest::Descriptor),
            None => std::env::var_os("GTK_TRACE").map(|_| GdkTraceRequest::Session),
        };
        Ok(Self {
            debug: read("GDK_DEBUG"),
            gl: read("GDK_GL"),
            rendering: read("GDK_RENDERING"),
            native_windows: std::env::var_os("GDK_NATIVE_WINDOWS").is_some(),
            trace,
        })
    }
}

// Parses like C atoi: leading whitespace, an optional sign, then decimal digits.
fn trace_descriptor(value: &str) -> Result<i32, GdkProgramError> {
    let value = value.trim_start_matches(|value: char| value.is_ascii_whitespace());
    let (negative, digits) = match value.as_bytes().first() {
        Some(b'-') => (true, &value[1..]),
        Some(b'+') => (false, &value[1..]),
        _ => (false, value),
    };
    let mut number = 0i64;
    for byte in digits.bytes().take_while(u8::is_ascii_digit) {
        number = number
            .checked_mul(10)
            .and_then(|number| number.checked_add(i64::from(byte - b'0')))
            .ok_or(GdkProgramError::InvalidText)?;
    }
    i32::try_from(if negative { -number } else { number }).map_err(|_| GdkProgramError::InvalidText)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GdkStartupWarning {
    NativeWindowsIgnored,
    TraceNotSupported(GdkTraceRequest),
}

#[derive(Debug)]
pub enum GdkInitializationError {
    Program(GdkProgramError),
    Native(crate::gdk_desktop::GdkNativeDesktopError),
    AlreadyRunning,
    ClosedDuringOpening,
}

impl std::fmt::Display for GdkInitializationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "GDK initialization: {self:?}")
    }
}

impl std::error::Error for GdkInitializationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Program(error) => Some(error),
            Self::Native(error) => Some(error),
            _ => None,
        }
    }
}

struct GdkInitializationInner {
    manager: crate::gdk_desktop::GdkNativeDisplayManager,
    running: Cell<bool>,
}

/// The single initialization authority of one display manager.
#[derive(Clone)]
pub struct GdkInitialization(Rc<GdkInitializationInner>);

#[derive(Clone)]
pub struct WeakGdkInitialization(Weak<GdkInitializationInner>);

impl WeakGdkInitialization {
    pub fn upgrade(&self) -> Option<GdkInitialization> {
        self.0.upgrade().map(GdkInitialization)
    }
}

struct RunningGuard<'a>(&'a Cell<bool>);

impl Drop for RunningGuard<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

impl GdkInitialization {
    pub fn new(manager: &crate::gdk_desktop::GdkNativeDisplayManager) -> Self {
        if let Some(existing) = manager.initialization_authority() {
            return existing;
        }
        let initialization = Self(Rc::new(GdkInitializationInner {
            manager: manager.clone(),
            running: Cell::new(false),
        }));
        manager.register_initialization_authority(initialization.downgrade());
        initialization
    }

    pub fn downgrade(&self) -> WeakGdkInitialization {
        WeakGdkInitialization(Rc::downgrade(&self.0))
    }

    pub fn program(&self) -> GdkProgram {
        self.0.manager.program()
    }

    pub fn display_manager(&self) -> crate::gdk_desktop::GdkNativeDisplayManager {
        self.0.manager.clone()
    }

    pub fn is_initializing(&self) -> bool {
        self.0.running.get()
    }

    /// gdk_init: as init_check, but a failure warns "cannot open display" with the --display
    /// argument (empty when absent) and exits the process with status 1.
    pub async fn init(
        &self,
        arguments: &mut Vec<String>,
        cookie: Option<crate::x11::X11Cookie>,
        timeout: std::time::Duration,
    ) -> crate::gdk_desktop::GdkNativeDisplay {
        match self.init_check(arguments, cookie, timeout).await {
            Ok(display) => display,
            Err(_) => {
                let name = self.program().get_display_arg_name().unwrap_or_default();
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "Gdk-WARNING **: cannot open display: {name}"
                );
                std::process::exit(GDK_INIT_FAILURE_STATUS);
            }
        }
    }

    pub async fn init_check(
        &self,
        arguments: &mut Vec<String>,
        cookie: Option<crate::x11::X11Cookie>,
        timeout: std::time::Duration,
    ) -> Result<crate::gdk_desktop::GdkNativeDisplay, GdkInitializationError> {
        let opening = crate::gdk_desktop::GdkDisplayOpening::new();
        self.init_check_with_opening(arguments, cookie, timeout, opening)
            .await
    }

    /// Parses GDK arguments, then reuses the default display or opens one. As in GDK, an argument
    /// error is a stderr warning and opening continues with the options applied before it.
    pub async fn init_check_with_opening(
        &self,
        arguments: &mut Vec<String>,
        cookie: Option<crate::x11::X11Cookie>,
        timeout: std::time::Duration,
        opening: crate::gdk_desktop::GdkDisplayOpening,
    ) -> Result<crate::gdk_desktop::GdkNativeDisplay, GdkInitializationError> {
        if self.0.running.replace(true) {
            return Err(GdkInitializationError::AlreadyRunning);
        }
        let _running = RunningGuard(&self.0.running);
        let program = self.program();
        if let Err(error) = program.parse_args(arguments) {
            let _ = writeln!(std::io::stderr().lock(), "GDK argument parsing: {error}");
            program
                .mark_opened()
                .map_err(GdkInitializationError::Program)?;
        }
        let manager = self.display_manager();
        if let Some(display) = manager.get_default_display() {
            return Ok(display);
        }
        let name = program
            .get_display_arg_name()
            .or_else(|| program.preferred_env_display_name())
            .ok_or(GdkInitializationError::Program(
                GdkProgramError::MissingDisplayName,
            ))?;
        let display = manager
            .open_display_with_opening(&name, cookie, timeout, &opening)
            .await
            .map_err(GdkInitializationError::Native)?;
        if display.is_closed() {
            return Err(GdkInitializationError::ClosedDuringOpening);
        }
        Ok(display)
    }
}

// g_path_get_basename: trailing separators are ignored; empty and all-separator paths are special.
fn path_basename(path: &str) -> String {
    if path.is_empty() {
        return EMPTY_PATH_BASENAME.to_owned();
    }
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return ROOT_PATH_BASENAME.to_owned();
    }
    trimmed.rsplit('/').next().unwrap_or(trimmed).to_owned()
}

fn validate_text(text: &str) -> Result<(), GdkProgramError> {
    if text.contains('\0') {
        Err(GdkProgramError::InvalidText)
    } else {
        Ok(())
    }
}

fn default_class(name: &str) -> String {
    let mut class = name.to_owned();
    if let Some(first) = class.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    class
}

#[cfg(test)]
mod tests {
    use super::{GdkBackendKind, GdkProgramError, resolve_allowed_backends};

    #[test]
    fn backend_resolution_respects_order_and_intersection() {
        assert_eq!(
            resolve_allowed_backends("*", None).unwrap(),
            vec![GdkBackendKind::Wayland, GdkBackendKind::X11]
        );
        assert_eq!(
            resolve_allowed_backends("*", Some("x11")).unwrap(),
            vec![GdkBackendKind::X11]
        );
        assert_eq!(
            resolve_allowed_backends("*", Some("wayland")).unwrap(),
            vec![GdkBackendKind::Wayland]
        );
        assert_eq!(
            resolve_allowed_backends("*", Some("x11,wayland")).unwrap(),
            vec![GdkBackendKind::X11, GdkBackendKind::Wayland]
        );
        assert_eq!(
            resolve_allowed_backends("x11", Some("wayland,x11")).unwrap(),
            vec![GdkBackendKind::X11]
        );
        assert_eq!(
            resolve_allowed_backends("wayland", Some("x11")),
            Err(GdkProgramError::NoAllowedBackend)
        );
        assert_eq!(
            resolve_allowed_backends("*", Some("unknown")),
            Err(GdkProgramError::NoAllowedBackend)
        );
    }
}
