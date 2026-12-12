//! Module: hex_toolkit.wayland
//! Purpose: Own native Rust Wayland desktop surfaces, input, data and compositor observations.
//! Created: 2026-12-10
//! Architecture: An explicit registry admission barrier precedes layer surfaces. Configure/scale
//! receipts fence commits; bounded SHM files remain owned until buffer release. Seat grants and
//! data/desktop/color receipts fence optional services; compositor policy owns final outcomes.
pub mod color;
pub mod data_device;
pub mod desktop_protocols;
pub mod input;
mod wire;
use std::{
    collections::{BTreeMap, VecDeque},
    fs::{File, OpenOptions},
    io::{self, Write},
    os::{
        fd::AsFd,
        unix::{
            fs::{FileTypeExt, OpenOptionsExt},
            net::UnixStream,
        },
    },
    path::PathBuf,
    time::{Duration, Instant},
};
use wire::{Cursor, Wire, bad, string, words};
const DISPLAY: u32 = 1;
const REGISTRY: u32 = 2;
const MAX_OBJECTS: u32 = 65536;
const MAX_GLOBALS: usize = 256;
const MAX_OUTPUTS: usize = 32;
const MAX_INFLIGHT: usize = 8;
const MAX_BUFFER_BYTES: u64 = 64 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 128 * 1024 * 1024;
const MAX_LOGICAL_EDGE: u32 = 16384;
const SCALE_UNIT: u32 = 120;
const MAX_SCALE: u32 = SCALE_UNIT * 8;
const ALL_EDGES: u32 = 15;
const BACKGROUND: u32 = 0;
const OVERLAY: u32 = 3;
const ARGB8888: u32 = 0;
const KEYBOARD_NONE: u32 = 0;
const EXCLUSIVE_IGNORE: u32 = u32::MAX;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Global {
    pub name: u32,
    pub interface: String,
    pub version: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Output {
    pub global: u32,
    pub name: String,
    pub description: String,
    pub logical_position: Option<[i32; 2]>,
    pub logical_size: Option<[u32; 2]>,
    pub mode: [u32; 2],
    pub integer_scale: u32,
    pub transform: u32,
    pub complete: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Geometry {
    pub logical: [u32; 2],
    pub pixels: [u32; 2],
    pub scale_120: u32,
    pub transform: u32,
    pub fractional: bool,
}

impl Geometry {
    pub fn new(
        logical: [u32; 2],
        scale_120: u32,
        transform: u32,
        fractional: bool,
    ) -> io::Result<Self> {
        if logical.iter().any(|n| *n == 0 || *n > MAX_LOGICAL_EDGE)
            || scale_120 == 0
            || scale_120 > MAX_SCALE
            || transform > 7
            || (!fractional && scale_120 % SCALE_UNIT != 0)
        {
            return Err(bad("Unsupported Wayland geometry/scale/transform"));
        }
        let mut pixels = logical.map(|n| {
            ((u64::from(n) * u64::from(scale_120) + u64::from(SCALE_UNIT) / 2)
                / u64::from(SCALE_UNIT)) as u32
        });
        if transform % 2 == 1 {
            pixels.swap(0, 1);
        }
        if pixels.contains(&0) || u64::from(pixels[0]) * u64::from(pixels[1]) * 4 > MAX_BUFFER_BYTES
        {
            return Err(bad("Wayland buffer exceeds pixel budget"));
        }
        Ok(Self {
            logical,
            pixels,
            scale_120,
            transform,
            fractional,
        })
    }
    /// Convert a surface-oriented physical pixel to the buffer's inverse output transform.
    pub fn buffer_point(&self, x: u32, y: u32) -> io::Result<[u32; 2]> {
        let [bw, bh] = self.pixels;
        let [w, h] = if self.transform % 2 == 1 {
            [bh, bw]
        } else {
            [bw, bh]
        };
        if x >= w || y >= h {
            return Err(bad("Pixel outside Wayland surface"));
        }
        let x = if self.transform >= 4 { w - 1 - x } else { x };
        Ok(match self.transform % 4 {
            0 => [x, y],
            1 => [y, w - 1 - x],
            2 => [w - 1 - x, h - 1 - y],
            _ => [h - 1 - y, x],
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Configure {
    pub surface: u32,
    pub output: u32,
    pub generation: u64,
    pub serial: u32,
    pub geometry: Geometry,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Output(Output),
    Removed(u32),
    Configure(Configure),
    Closed(u32),
    Input(input::InputEvent),
    Data(data_device::DataEvent),
    Desktop(desktop_protocols::DesktopEvent),
    Color(color::ColorEvent),
}

#[derive(Clone, Copy)]
enum Object {
    Registry,
    Callback,
    Output(u32),
    Logical(u32),
    Layer(u32),
    Fractional(u32),
    Buffer,
    Surface,
    Other,
    Input(input::Object),
    Data(data_device::Object),
    Desktop(desktop_protocols::Object),
    Color(color::Object),
}
struct Surface {
    output: u32,
    layer: u32,
    overlay: bool,
    viewport: Option<u32>,
    fractional: Option<u32>,
    scale: u32,
    configured: Option<Configure>,
    closed: bool,
    generation: u64,
}
struct Buffer {
    _file: File,
    bytes: u64,
}

pub struct Client {
    wire: Wire,
    globals: BTreeMap<u32, Global>,
    objects: BTreeMap<u32, Object>,
    outputs: BTreeMap<u32, Output>,
    output_objects: BTreeMap<u32, u32>,
    logical_objects: BTreeMap<u32, u32>,
    surfaces: BTreeMap<u32, Surface>,
    buffers: BTreeMap<u32, Buffer>,
    events: VecDeque<Event>,
    next: u32,
    compositor: u32,
    shm: u32,
    layer: u32,
    viewport: Option<u32>,
    fractional: Option<u32>,
    logical: Option<u32>,
    runtime: PathBuf,
    argb: bool,
    alive: bool,
    input: input::State,
    data: data_device::State,
    desktop: desktop_protocols::State,
    color: color::State,
}

impl Client {
    pub fn connect_environment(deadline: Duration) -> io::Result<Self> {
        Self::connect_mode(deadline, false)
    }
    /// Connect an ordinary xdg-shell client without acquiring desktop layer authority.
    pub fn connect_application(deadline: Duration) -> io::Result<Self> {
        Self::connect_mode(deadline, true)
    }
    fn connect_mode(deadline: Duration, application: bool) -> io::Result<Self> {
        if std::env::var_os("WAYLAND_SOCKET").is_some() {
            return Err(bad(
                "Inherited WAYLAND_SOCKET is not admitted; use a named compositor socket",
            ));
        }
        let runtime = PathBuf::from(
            std::env::var_os("XDG_RUNTIME_DIR").ok_or_else(|| bad("Missing XDG_RUNTIME_DIR"))?,
        );
        let name = std::env::var_os("WAYLAND_DISPLAY").ok_or_else(|| {
            bad("Missing WAYLAND_DISPLAY; native Wayland never falls back to DISPLAY")
        })?;
        let display = PathBuf::from(name);
        let path = if display.is_absolute() {
            display
        } else {
            if display.components().count() != 1 {
                return Err(bad("Invalid Wayland socket name"));
            }
            runtime.join(display)
        };
        if !std::fs::symlink_metadata(&path)?.file_type().is_socket() {
            return Err(bad("Wayland endpoint is not a native Unix socket"));
        }
        Self::admit(UnixStream::connect(path)?, runtime, deadline, application)
    }
    /// The supplied stream and scratch directory must belong to the admitted compositor/session.
    pub fn from_stream(
        stream: UnixStream,
        runtime: PathBuf,
        deadline: Duration,
    ) -> io::Result<Self> {
        Self::admit(stream, runtime, deadline, false)
    }
    fn admit(
        stream: UnixStream,
        runtime: PathBuf,
        deadline: Duration,
        application: bool,
    ) -> io::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::symlink_metadata(&runtime)?;
        if !runtime.is_absolute()
            || !metadata.is_dir()
            || metadata.file_type().is_symlink()
            || metadata.mode() & 0o077 != 0
        {
            return Err(bad(
                "Wayland SHM requires a private absolute runtime directory",
            ));
        }
        let mut c = Self {
            wire: Wire::new(stream, deadline)?,
            globals: BTreeMap::new(),
            objects: BTreeMap::from([(REGISTRY, Object::Registry)]),
            outputs: BTreeMap::new(),
            output_objects: BTreeMap::new(),
            logical_objects: BTreeMap::new(),
            surfaces: BTreeMap::new(),
            buffers: BTreeMap::new(),
            events: VecDeque::new(),
            next: 3,
            compositor: 0,
            shm: 0,
            layer: 0,
            viewport: None,
            fractional: None,
            logical: None,
            runtime,
            argb: false,
            alive: true,
            input: input::State::default(),
            data: data_device::State::default(),
            desktop: desktop_protocols::State::default(),
            color: color::State::default(),
        };
        c.send(DISPLAY, 1, &[REGISTRY])?;
        c.roundtrip()?;
        c.compositor = c.bind_required("wl_compositor", 4, 4)?;
        c.shm = c.bind_required("wl_shm", 1, 1)?;
        if !application {
            c.layer = c.bind_required("zwlr_layer_shell_v1", 1, 4)?;
        }
        c.viewport = c.bind_optional("wp_viewporter", 1, 1)?;
        c.fractional = c.bind_optional("wp_fractional_scale_manager_v1", 1, 1)?;
        c.logical = c.bind_optional("zxdg_output_manager_v1", 1, 3)?;
        c.init_input()?;
        if application && !c.has_shell() {
            return Err(bad("Application requires xdg_wm_base"));
        }
        c.init_data()?;
        c.init_desktop()?;
        c.init_color()?;
        let outputs = c
            .globals
            .values()
            .filter(|g| g.interface == "wl_output")
            .cloned()
            .collect::<Vec<_>>();
        for g in outputs {
            c.bind_output(g)?;
        }
        c.roundtrip()?;
        if !c.argb {
            return Err(bad("Compositor does not advertise wl_shm ARGB8888"));
        }
        Ok(c)
    }
    pub fn globals(&self) -> Vec<Global> {
        self.globals.values().cloned().collect()
    }
    pub fn outputs(&self) -> Vec<Output> {
        self.outputs.values().cloned().collect()
    }

    /// Snapshot the latest admitted configure after dispatch; it grants no input authority.
    pub fn configured(&self, surface: u32) -> Option<Configure> {
        self.surfaces
            .get(&surface)
            .and_then(|s| s.configured.as_ref())
            .filter(|t| self.is_current(t))
            .cloned()
    }
    pub fn fractional_supported(&self) -> bool {
        self.viewport.is_some() && self.fractional.is_some()
    }
    fn id(&mut self, kind: Object) -> io::Result<u32> {
        let id = self.next;
        if id >= MAX_OBJECTS {
            return Err(bad("Wayland object budget exhausted"));
        }
        self.next += 1;
        self.objects.insert(id, kind);
        Ok(id)
    }
    fn send(&mut self, id: u32, op: u16, args: &[u32]) -> io::Result<()> {
        self.wire.send(id, op, &words(args), None)
    }
    fn bind(&mut self, g: &Global, version: u32, kind: Object) -> io::Result<u32> {
        let id = self.id(kind)?;
        let mut b = words(&[g.name]);
        b.extend(string(&g.interface)?);
        b.extend(words(&[version, id]));
        self.wire.send(REGISTRY, 0, &b, None)?;
        Ok(id)
    }
    fn bind_optional(&mut self, name: &str, min: u32, max: u32) -> io::Result<Option<u32>> {
        let g = self.globals.values().find(|g| g.interface == name).cloned();
        g.map(|g| {
            if g.version < min {
                return Err(bad(format!("Unsupported {name} version")));
            }
            self.bind(&g, g.version.min(max), Object::Other)
        })
        .transpose()
    }
    fn bind_required(&mut self, name: &str, min: u32, max: u32) -> io::Result<u32> {
        self.bind_optional(name, min, max)?
            .ok_or_else(|| bad(format!("Required native Wayland protocol missing: {name}")))
    }
    fn bind_output(&mut self, g: Global) -> io::Result<()> {
        if self.outputs.contains_key(&g.name) {
            return Ok(());
        }
        if self.outputs.len() >= MAX_OUTPUTS || g.version < 2 {
            return Err(bad("Unsupported Wayland output count/version"));
        }
        let id = self.bind(&g, g.version.min(4), Object::Output(g.name))?;
        self.output_objects.insert(g.name, id);
        self.outputs.insert(
            g.name,
            Output {
                global: g.name,
                name: format!("wayland-output-{}", g.name),
                description: String::new(),
                logical_position: None,
                logical_size: None,
                mode: [0, 0],
                integer_scale: 1,
                transform: 0,
                complete: false,
            },
        );
        if let Some(manager) = self.logical {
            let logical = self.id(Object::Logical(g.name))?;
            self.send(manager, 1, &[logical, id])?;
            self.logical_objects.insert(g.name, logical);
        }
        self.color_output_added(g.name)?;
        Ok(())
    }
    fn roundtrip(&mut self) -> io::Result<()> {
        let id = self.id(Object::Callback)?;
        self.send(DISPLAY, 0, &[id])?;
        let until = self.wire.until();
        while self.objects.contains_key(&id) {
            if Instant::now() >= until {
                return Err(bad("Wayland admission roundtrip timed out"));
            }
            self.receive()?;
        }
        Ok(())
    }
    pub fn poll(&mut self) -> io::Result<Vec<Event>> {
        if !self.alive {
            return Err(bad("Wayland connection is retired"));
        }
        self.pump_data()?;
        for _ in 0..256 {
            match self.receive() {
                Ok(true) => (),
                Ok(false) => break,
                Err(e) => {
                    self.alive = false;
                    self.surfaces.clear();
                    return Err(e);
                }
            }
        }
        self.pump_data()?;
        Ok(self.events.drain(..).collect())
    }
    fn receive(&mut self) -> io::Result<bool> {
        let Some((id, op, b)) = self.wire.receive()? else {
            return Ok(false);
        };
        self.dispatch(id, op, &b)?;
        Ok(true)
    }
    fn dispatch(&mut self, id: u32, op: u16, bytes: &[u8]) -> io::Result<()> {
        let mut c = Cursor::new(bytes);
        if id == DISPLAY {
            match op {
                0 => {
                    let object = c.word()?;
                    let code = c.word()?;
                    let message = c.text()?;
                    return Err(bad(format!(
                        "Wayland protocol error {object}/{code}: {message}"
                    )));
                }
                1 => {
                    let removed = c.word()?;
                    self.objects.remove(&removed);
                }
                _ => return Err(bad("Unknown display event")),
            }
            return c.end();
        }
        let object = *self
            .objects
            .get(&id)
            .ok_or_else(|| bad("Event for unknown Wayland object"))?;
        match object {
            Object::Callback => {
                if op != 0 {
                    return Err(bad("Invalid callback event"));
                }
                c.word()?;
                self.objects.remove(&id);
            }
            Object::Registry => match op {
                0 => {
                    let name = c.word()?;
                    let interface = c.text()?;
                    let version = c.word()?;
                    if version == 0
                        || self.globals.len() >= MAX_GLOBALS
                        || self.globals.contains_key(&name)
                    {
                        return Err(bad("Invalid compositor registry"));
                    }
                    let g = Global {
                        name,
                        interface,
                        version,
                    };
                    self.globals.insert(name, g.clone());
                    self.input_global_added(&g)?;
                    self.data_global_added(&g)?;
                    self.desktop_global_added(&g)?;
                    if self.compositor != 0 && g.interface == "wl_output" {
                        self.bind_output(g)?;
                    }
                }
                1 => {
                    let name = c.word()?;
                    if let Some(g) = self.globals.remove(&name) {
                        self.input_global_removed(name)?;
                        self.data_global_removed(name)?;
                        self.desktop_global_removed(name)?;
                        if g.interface == "wl_output" {
                            self.remove_output(name)?;
                        } else if matches!(g.interface.as_str(), "wl_compositor" | "wl_shm")
                            || (self.layer != 0 && g.interface == "zwlr_layer_shell_v1")
                        {
                            return Err(bad("Required compositor global was removed"));
                        }
                    }
                }
                _ => return Err(bad("Unknown registry event")),
            },
            Object::Output(output) => {
                let Some(o) = self.outputs.get_mut(&output) else {
                    return Ok(());
                };
                match op {
                    0 => {
                        c.word()?;
                        c.word()?;
                        c.word()?;
                        c.word()?;
                        c.word()?;
                        c.text()?;
                        c.text()?;
                        let t = c.word()?;
                        if t > 7 {
                            return Err(bad("Invalid output transform"));
                        }
                        o.transform = t;
                    }
                    1 => {
                        let flags = c.word()?;
                        let width = c.word()?;
                        let height = c.word()?;
                        c.word()?;
                        if flags & 1 != 0 {
                            o.mode = [width, height];
                        }
                    }
                    2 => {
                        o.complete = true;
                    }
                    3 => {
                        let scale = c.word()?;
                        if scale == 0 || scale > MAX_SCALE / SCALE_UNIT {
                            return Err(bad("Invalid integer output scale"));
                        }
                        o.integer_scale = scale;
                    }
                    4 => o.name = c.text()?,
                    5 => o.description = c.text()?,
                    _ => return Err(bad("Unknown output event")),
                }
                if op == 2 {
                    let snapshot = o.clone();
                    self.output_changed(snapshot)?;
                }
            }
            Object::Logical(output) => {
                let Some(o) = self.outputs.get_mut(&output) else {
                    return Ok(());
                };
                match op {
                    0 => o.logical_position = Some([c.word()? as i32, c.word()? as i32]),
                    1 => {
                        let size = [c.word()?, c.word()?];
                        if size.contains(&0) || size.iter().any(|n| *n > MAX_LOGICAL_EDGE) {
                            return Err(bad("Invalid logical output size"));
                        }
                        o.logical_size = Some(size);
                    }
                    2 => (),
                    3 => o.name = c.text()?,
                    4 => o.description = c.text()?,
                    _ => return Err(bad("Unknown logical output event")),
                }
                let snapshot = o.clone();
                self.events.push_back(Event::Output(snapshot));
            }
            Object::Layer(surface) => match op {
                0 => {
                    let serial = c.word()?;
                    let size = [c.word()?, c.word()?];
                    self.send(id, 6, &[serial])?;
                    self.configure(surface, serial, Some(size))?;
                }
                1 => {
                    self.retire_surface(surface)?;
                    self.events.push_back(Event::Closed(surface));
                }
                _ => return Err(bad("Unknown layer event")),
            },
            Object::Fractional(surface) => {
                if op != 0 {
                    return Err(bad("Unknown fractional event"));
                }
                let scale = c.word()?;
                if scale == 0 || scale > MAX_SCALE {
                    return Err(bad("Invalid fractional scale"));
                }
                if let Some(s) = self.surfaces.get_mut(&surface) {
                    s.scale = scale;
                    let old = s.configured.clone();
                    if let Some(old) = old {
                        self.configure(surface, old.serial, Some(old.geometry.logical))?;
                    }
                }
            }
            Object::Buffer => {
                if op != 0 {
                    return Err(bad("Unknown buffer event"));
                }
                if self.buffers.remove(&id).is_some() {
                    self.send(id, 0, &[])?;
                }
            }
            Object::Surface => {
                if op > 1 {
                    return Err(bad("Unknown surface event"));
                }
                let output_id = c.word()?;
                if op == 0 && self.is_application(id) {
                    if let Some((&global, _)) = self
                        .output_objects
                        .iter()
                        .find(|(_, obj)| **obj == output_id)
                    {
                        self.move_application(id, global)?;
                    }
                }
            }
            Object::Input(_) => self.input_event(id, op, bytes)?,
            Object::Data(_) => self.data_event(id, op, bytes)?,
            Object::Desktop(_) => self.desktop_event(id, op, bytes)?,
            Object::Color(_) => self.color_event(id, op, bytes)?,
            Object::Other => {
                if id == self.shm && op == 0 {
                    if c.word()? == ARGB8888 {
                        self.argb = true;
                    }
                } else {
                    return Err(bad("Unexpected compositor event"));
                }
            }
        }
        if !matches!(
            object,
            Object::Input(_) | Object::Data(_) | Object::Desktop(_) | Object::Color(_)
        ) {
            c.end()?;
        }
        if self.events.len() > 1024 {
            return Err(bad("Wayland event budget exceeded"));
        }
        Ok(())
    }
    fn output_changed(&mut self, o: Output) -> io::Result<()> {
        self.events.push_back(Event::Output(o.clone()));
        let ids = self
            .surfaces
            .iter()
            .filter(|(_, s)| s.output == o.global && !s.closed)
            .map(|(id, _)| *id)
            .collect::<Vec<_>>();
        for id in ids {
            let old = self.surfaces[&id].configured.clone();
            if let Some(old) = old {
                self.configure(id, old.serial, Some(old.geometry.logical))?;
            }
        }
        Ok(())
    }
    fn configure(&mut self, id: u32, serial: u32, size: Option<[u32; 2]>) -> io::Result<()> {
        let fractional = self.fractional_supported();
        let s = self
            .surfaces
            .get_mut(&id)
            .ok_or_else(|| bad("Layer surface retired"))?;
        if s.closed {
            return Ok(());
        }
        let o = self
            .outputs
            .get(&s.output)
            .ok_or_else(|| bad("Surface output retired"))?;
        let mut logical = size.unwrap_or([0, 0]);
        let fallback = o.logical_size.unwrap_or_else(|| {
            let mut m = o.mode;
            if o.transform % 2 == 1 {
                m.swap(0, 1);
            }
            m.map(|n| n / o.integer_scale)
        });
        for i in 0..2 {
            if logical[i] == 0 {
                logical[i] = fallback[i];
            }
        }
        let scale = if fractional {
            s.scale
        } else {
            o.integer_scale * SCALE_UNIT
        };
        let geometry = Geometry::new(logical, scale, o.transform, fractional)?;
        s.generation = s
            .generation
            .checked_add(1)
            .ok_or_else(|| bad("Surface generation exhausted"))?;
        let ticket = Configure {
            surface: id,
            output: s.output,
            generation: s.generation,
            serial,
            geometry,
        };
        s.configured = Some(ticket.clone());
        self.events.push_back(Event::Configure(ticket));
        Ok(())
    }
    pub fn create_background(&mut self, output: u32) -> io::Result<u32> {
        self.create_layer(output, BACKGROUND, "hex-desktop")
    }

    /// Create a full work-area overlay. It reserves no space, never requests
    /// focus and receives no input until a region is staged with a frame.
    pub fn create_overlay(&mut self, output: u32, namespace: &str) -> io::Result<u32> {
        if namespace.is_empty() || namespace.len() > 128 || namespace.chars().any(char::is_control)
        {
            return Err(bad("Invalid overlay namespace"));
        }
        self.create_layer(output, OVERLAY, namespace)
    }

    /// Replace the pending input region in logical surface coordinates.
    /// The next presentation commits the pixels and hit targets together.
    pub fn set_overlay_input(
        &mut self,
        ticket: &Configure,
        rectangles: &[[u32; 4]],
    ) -> io::Result<()> {
        if !self.is_current(ticket) || !self.surfaces[&ticket.surface].overlay {
            return Err(bad(
                "Overlay configure receipt is stale or has another role",
            ));
        }
        let [w, h] = ticket.geometry.logical;
        if rectangles.len() > 256
            || rectangles.iter().any(|&[x, y, width, height]| {
                width == 0 || height == 0 || x >= w || y >= h || width > w - x || height > h - y
            })
        {
            return Err(bad("Invalid overlay input region"));
        }
        let region = self.id(Object::Other)?;
        self.send(self.compositor, 1, &[region])?;
        for r in rectangles {
            self.send(region, 1, r)?;
        }
        self.send(ticket.surface, 5, &[region])?;
        self.send(region, 0, &[])
    }

    fn create_layer(&mut self, output: u32, role: u32, namespace: &str) -> io::Result<u32> {
        let overlay = role == OVERLAY;
        if self.layer == 0 || !self.alive || !self.outputs.get(&output).is_some_and(|o| o.complete)
        {
            return Err(bad("Output is not admitted/configured"));
        }
        if self
            .surfaces
            .values()
            .any(|s| s.output == output && !s.closed && s.layer != 0 && s.overlay == overlay)
        {
            return Err(bad("Output already has an owned surface for this layer"));
        }
        let surface = self.id(Object::Surface)?;
        self.send(self.compositor, 0, &[surface])?;
        let layer = self.id(Object::Layer(surface))?;
        let mut b = words(&[layer, surface, self.output_objects[&output], role]);
        b.extend(string(namespace)?);
        self.wire.send(self.layer, 0, &b, None)?;
        self.attach_surface_resources(surface, output, layer)?;
        self.surfaces
            .get_mut(&surface)
            .ok_or_else(|| bad("Missing owned layer"))?
            .overlay = overlay;
        let region = self.id(Object::Other)?;
        self.send(self.compositor, 1, &[region])?;
        self.send(surface, 5, &[region])?;
        self.send(region, 0, &[])?;
        self.send(layer, 0, &[0, 0])?;
        self.send(layer, 1, &[ALL_EDGES])?;
        self.send(layer, 2, &[if overlay { 0 } else { EXCLUSIVE_IGNORE }])?;
        self.send(layer, 4, &[KEYBOARD_NONE])?;
        self.send(surface, 6, &[])?;
        Ok(surface)
    }
    fn attach_surface_resources(
        &mut self,
        surface: u32,
        output: u32,
        layer: u32,
    ) -> io::Result<()> {
        let viewport = if let Some(manager) = self.viewport {
            let v = self.id(Object::Other)?;
            self.send(manager, 1, &[v, surface])?;
            Some(v)
        } else {
            None
        };
        let fractional = if self.fractional_supported() {
            let manager = self
                .fractional
                .ok_or_else(|| bad("Missing fractional manager"))?;
            let f = self.id(Object::Fractional(surface))?;
            self.send(manager, 1, &[f, surface])?;
            Some(f)
        } else {
            None
        };
        self.surfaces.insert(
            surface,
            Surface {
                output,
                layer,
                overlay: false,
                viewport,
                fractional,
                scale: self.outputs[&output].integer_scale * SCALE_UNIT,
                configured: None,
                closed: false,
                generation: 0,
            },
        );
        Ok(())
    }
    pub fn is_current(&self, ticket: &Configure) -> bool {
        self.alive
            && self
                .surfaces
                .get(&ticket.surface)
                .is_some_and(|s| !s.closed && s.configured.as_ref() == Some(ticket))
    }
    pub fn present(&mut self, ticket: &Configure, pixels: &[u32]) -> io::Result<()> {
        if !self.alive
            || !self
                .surfaces
                .get(&ticket.surface)
                .is_some_and(|s| !s.closed && s.configured.as_ref() == Some(ticket))
        {
            return Err(bad("Wayland configure/scale receipt is stale"));
        }
        self.prepare_surface_color(ticket)?;
        let g = &ticket.geometry;
        let count = u64::from(g.pixels[0]) * u64::from(g.pixels[1]);
        if pixels.len() as u64 != count {
            return Err(bad("Buffer pixels differ from configured geometry"));
        }
        let bytes = count * 4;
        if self.buffers.len() >= MAX_INFLIGHT
            || self.buffers.values().map(|b| b.bytes).sum::<u64>() + bytes > MAX_TOTAL_BYTES
        {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "Compositor has not released the bounded buffer pool",
            ));
        }
        let pool = self.id(Object::Other)?;
        let buffer = self.id(Object::Buffer)?;
        let path = self
            .runtime
            .join(format!(".hextk-wayland-{}-{pool}", std::process::id()));
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        std::fs::remove_file(&path)?;
        file.set_len(bytes)?;
        for chunk in pixels.chunks(4096) {
            let raw = chunk
                .iter()
                .flat_map(|p| p.to_ne_bytes())
                .collect::<Vec<_>>();
            file.write_all(&raw)?;
        }
        self.wire.send(
            self.shm,
            0,
            &words(&[pool, bytes as u32]),
            Some(file.as_fd()),
        )?;
        self.send(
            pool,
            0,
            &[
                buffer,
                0,
                g.pixels[0],
                g.pixels[1],
                g.pixels[0] * 4,
                ARGB8888,
            ],
        )?;
        self.send(pool, 1, &[])?;
        self.buffers.insert(buffer, Buffer { _file: file, bytes });
        let viewport = self.surfaces[&ticket.surface].viewport;
        if g.fractional {
            self.send(ticket.surface, 8, &[1])?;
            self.send(
                viewport.ok_or_else(|| bad("Fractional buffer lacks viewport"))?,
                2,
                &g.logical,
            )?;
        } else {
            self.send(ticket.surface, 8, &[g.scale_120 / SCALE_UNIT])?;
            if let Some(v) = viewport {
                self.send(v, 2, &[u32::MAX, u32::MAX])?;
            }
        }
        self.send(ticket.surface, 7, &[g.transform])?;
        self.send(ticket.surface, 1, &[buffer, 0, 0])?;
        self.send(ticket.surface, 9, &[0, 0, g.pixels[0], g.pixels[1]])?;
        self.send(ticket.surface, 6, &[])
    }
    pub fn retire_surface(&mut self, id: u32) -> io::Result<()> {
        self.retire_input_surface(id)?;
        self.retire_surface_color(id)?;
        if let Some(s) = self.surfaces.get_mut(&id) {
            if s.closed {
                return Ok(());
            }
            s.closed = true;
            s.configured = None;
            s.generation = s.generation.saturating_add(1);
            let layer = s.layer;
            let viewport = s.viewport;
            let fractional = s.fractional;
            if layer != 0 {
                self.send(layer, 7, &[])?;
            }
            if let Some(v) = viewport {
                self.send(v, 0, &[])?;
            }
            if let Some(f) = fractional {
                self.send(f, 0, &[])?;
            }
            self.send(id, 0, &[])?;
        }
        Ok(())
    }
    fn remove_output(&mut self, output: u32) -> io::Result<()> {
        let ids = self
            .surfaces
            .iter()
            .filter(|(_, s)| s.output == output)
            .map(|(id, _)| *id)
            .collect::<Vec<_>>();
        for id in ids {
            if self.is_application(id) {
                if let Some(other) = self
                    .outputs
                    .values()
                    .find(|o| o.complete && o.global != output)
                {
                    self.move_application(id, other.global)?;
                    continue;
                }
                self.events.push_back(Event::Closed(id));
            }
            self.retire_surface(id)?;
        }
        if let Some(id) = self.logical_objects.remove(&output) {
            self.send(id, 0, &[])?;
        }
        self.color_output_removed(output)?;
        self.outputs.remove(&output);
        self.output_objects.remove(&output);
        self.events.push_back(Event::Removed(output));
        Ok(())
    }
    pub fn shutdown(&mut self) {
        let ids = self.surfaces.keys().copied().collect::<Vec<_>>();
        for id in ids {
            let _ = self.retire_surface(id);
        }
        self.alive = false;
        self.data = data_device::State::default();
        self.buffers.clear();
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.shutdown();
    }
}
