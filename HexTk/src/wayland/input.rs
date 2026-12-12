//! Module: hex_toolkit.wayland.input
//! Purpose: Qualify native seats, resolved keyboard symbols and compositor-owned popup grabs.
//! Created: 2026-12-11
//! Architecture: Serial receipts belong to one connection/seat/focus generation. Root grabs need
//! fresh press receipts; nested popups inherit only a live compositor grab. No X11 grabs or
//! global pointer positions are used. Bounded resolved XKB symbols supply menu navigation.
use super::{
    Client, Configure, Event, Object as BaseObject,
    wire::{Cursor, bad},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Read, Seek, SeekFrom},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};
const MAX_KEYMAP: usize = 1024 * 1024;
const MAX_SEATS: usize = 16;
const MAX_POPUPS: usize = 16;
const SERIAL_LIFETIME: Duration = Duration::from_secs(2);
const FIXED_UNIT: f64 = 256.0;
const POINTER: u32 = 1;
const KEYBOARD: u32 = 2;
const KEYMAP_XKB_V1: u32 = 1;
const KEY_PRESSED: u32 = 1;
const SHIFT: u32 = 1;
const CAPS: u32 = 2;
const ANCHOR_BOTTOM_RIGHT: u32 = 8;
const CONSTRAIN_ALL: u32 = 63;
const LAYER_KEYBOARD_ON_DEMAND: u32 = 2;
static NEXT: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputReceipt {
    pub(super) seat: u32,
    pub(super) surface: u32,
    pub(super) serial: u32,
    pub(super) pointer_press: bool,
    instance: u64,
    sequence: u64,
    issued: Instant,
}
impl InputReceipt {
    pub fn seat(&self) -> u32 {
        self.seat
    }
    pub fn surface(&self) -> u32 {
        self.surface
    }
    pub fn serial(&self) -> u32 {
        self.serial
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seat {
    pub id: u32,
    pub name: String,
    pub pointer: bool,
    pub keyboard: bool,
    pub keymap_ready: bool,
    pub keyboard_focus: Option<u32>,
    pub pointer_focus: Option<u32>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InputEvent {
    Seat(Seat),
    Removed(u32),
    Enter {
        seat: u32,
        surface: u32,
        position: [i32; 2],
    },
    Leave {
        seat: u32,
        surface: u32,
    },
    Motion {
        seat: u32,
        surface: u32,
        position: [i32; 2],
    },
    Button {
        seat: u32,
        surface: u32,
        button: u32,
        pressed: bool,
        receipt: Option<InputReceipt>,
    },
    Key {
        seat: u32,
        surface: u32,
        key: u32,
        symbol: Option<String>,
        modifiers: u32,
        pressed: bool,
        receipt: Option<InputReceipt>,
    },
    Focus {
        seat: u32,
        surface: Option<u32>,
    },
    Axis {
        seat: u32,
        surface: u32,
        axis: u32,
        value: i32,
    },
    PopupDone(u32),
}
impl InputEvent {
    pub fn logical(position: [i32; 2]) -> [f64; 2] {
        position.map(|v| f64::from(v) / FIXED_UNIT)
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Popup {
    pub surface: u32,
    pub parent: u32,
    pub seat: u32,
    pub position: [i32; 2],
    pub logical: [u32; 2],
}
#[derive(Clone, Copy)]
pub(super) enum Object {
    Seat(u32),
    Pointer(u32),
    Keyboard(u32),
    Shell,
    XdgSurface(u32),
    Toplevel(u32),
    Token,
    Popup(u32),
}
struct SeatState {
    object: u32,
    buttons: BTreeSet<u32>,
    implicit: Option<(u32, u32)>,
    info: Seat,
    pointer: Option<u32>,
    keyboard: Option<u32>,
    position: [i32; 2],
    modifiers: u32,
    group: u32,
    keymap: Keymap,
    sequence: u64,
    receipt: Option<InputReceipt>,
    consumed: Option<u32>,
    grab: Option<u32>,
}
struct Application {
    role: u32,
    xdg: u32,
    size: [u32; 2],
}
struct PopupState {
    info: Popup,
    xdg: u32,
    role: u32,
    root: u32,
    serial: u32,
}
pub(super) struct State {
    instance: u64,
    ready: bool,
    seats: BTreeMap<u32, SeatState>,
    shell: Option<u32>,
    shell_global: Option<u32>,
    apps: BTreeMap<u32, Application>,
    token: Option<(u32, Option<String>)>,
    activation: Option<u32>,
    popups: BTreeMap<u32, PopupState>,
}
impl Default for State {
    fn default() -> Self {
        Self {
            instance: NEXT.fetch_add(1, Ordering::Relaxed),
            ready: false,
            seats: BTreeMap::new(),
            shell: None,
            shell_global: None,
            apps: BTreeMap::new(),
            activation: None,
            token: None,
            popups: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Default)]
pub struct Keymap {
    symbols: BTreeMap<u32, Vec<Vec<String>>>,
}
impl Keymap {
    /// Parse only fully resolved keycodes/symbol groups. Unknown XKB expressions remain unavailable.
    pub fn parse(bytes: &[u8]) -> io::Result<Self> {
        if bytes.len() > MAX_KEYMAP {
            return Err(bad("Wayland keymap exceeds bounds"));
        }
        let text = std::str::from_utf8(bytes.strip_suffix(&[0]).unwrap_or(bytes)).map_err(bad)?;
        if !text.contains("xkb_keymap") || text.contains("include ") {
            return Err(bad("Expected a resolved XKB keymap"));
        }
        let mut tokens = vec![];
        let mut at = 0;
        let b = text.as_bytes();
        while at < b.len() {
            if b[at].is_ascii_whitespace() {
                at += 1;
                continue;
            }
            if b.get(at..at + 2) == Some(b"//") {
                while at < b.len() && b[at] != b'\n' {
                    at += 1;
                }
                continue;
            }
            if b.get(at..at + 2) == Some(b"/*") {
                at += 2;
                while at + 1 < b.len() && &b[at..at + 2] != b"*/" {
                    at += 1;
                }
                at = (at + 2).min(b.len());
                continue;
            }
            if b[at] == b'"' {
                at += 1;
                while at < b.len() {
                    let c = b[at];
                    at += 1;
                    if c == b'\\' {
                        at = (at + 1).min(b.len());
                    } else if c == b'"' {
                        break;
                    }
                }
                continue;
            }
            if !b[at].is_ascii() {
                return Err(bad("Unquoted non-ASCII XKB token is unsupported"));
            }
            let start = at;
            if b[at].is_ascii_alphanumeric() || b[at] == b'_' {
                at += 1;
                while at < b.len() && (b[at].is_ascii_alphanumeric() || b[at] == b'_') {
                    at += 1;
                }
            } else {
                at += 1;
            }
            tokens.push(&text[start..at]);
            if tokens.len() > 200000 {
                return Err(bad("Keymap token budget exceeded"));
            }
        }
        let mut names = BTreeMap::new();
        for w in tokens.windows(6) {
            if w[0] == "<" && w[2] == ">" && w[3] == "=" && w[5] == ";" {
                if let Ok(code) = w[4].parse::<u32>() {
                    if (8..=65535).contains(&code) {
                        names.insert(w[1], code);
                    }
                }
            }
        }
        let mut result = Self::default();
        let mut i = 0;
        while i + 5 < tokens.len() {
            if tokens[i] != "key"
                || tokens[i + 1] != "<"
                || tokens[i + 3] != ">"
                || tokens[i + 4] != "{"
            {
                i += 1;
                continue;
            }
            let name = tokens[i + 2];
            i += 5;
            let mut depth = 1;
            let mut groups = vec![];
            while i < tokens.len() && depth > 0 {
                match tokens[i] {
                    "{" => depth += 1,
                    "}" => depth -= 1,
                    "[" if depth == 1 => {
                        let symbol_list = i == 0
                            || tokens[i - 1] == "="
                            || tokens[i - 1] == "{"
                            || tokens[i - 1] == ",";
                        i += 1;
                        let mut symbols = vec![];
                        while i < tokens.len() && tokens[i] != "]" {
                            let s = tokens[i];
                            if s != "," {
                                if s.len() > 64
                                    || !s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                                {
                                    symbols.clear();
                                    break;
                                }
                                symbols.push(canonical_symbol(s));
                            }
                            i += 1;
                        }
                        if symbol_list && !symbols.is_empty() {
                            groups.push(symbols);
                        }
                    }
                    _ => (),
                }
                i += 1;
            }
            if let Some(code) = names.get(name) {
                if !groups.is_empty() {
                    result.symbols.insert(*code, groups);
                }
            }
        }
        if result.symbols.is_empty() {
            return Err(bad("No resolved keyboard symbols were admitted"));
        }
        Ok(result)
    }
    pub fn symbol(&self, evdev: u32, group: u32, modifiers: u32) -> Option<String> {
        let groups = self.symbols.get(&evdev.checked_add(8)?)?;
        let levels = groups.get(group as usize).or_else(|| groups.first())?;
        let shifted = modifiers & SHIFT != 0;
        let mut value = levels
            .get(usize::from(shifted))
            .or_else(|| levels.first())?
            .clone();
        if modifiers & CAPS != 0 {
            if let Some(keyval) = symbol_keyval(&value) {
                let case = crate::keysym::keyval_case(keyval);
                if case.lower != case.upper {
                    let keyval = if shifted { case.lower } else { case.upper };
                    value = crate::keysym::keyval_name(keyval).unwrap_or(value);
                }
            }
        }
        if value == "NoSymbol" || value == "VoidSymbol" {
            None
        } else {
            Some(value)
        }
    }
}

// Resolved XKB can serialize the same symbol as a name, hexadecimal keyval or Uxxxx.
// Unknown spellings stay explicit; only admitted values use the SDK's canonical names.
fn symbol_keyval(symbol: &str) -> Option<u32> {
    if let Some(hex) = symbol
        .strip_prefix("0x")
        .or_else(|| symbol.strip_prefix("0X"))
    {
        return u32::from_str_radix(hex, 16).ok();
    }
    if let Some(hex) = symbol
        .strip_prefix("U+")
        .or_else(|| symbol.strip_prefix('U'))
    {
        if !hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return u32::from_str_radix(hex, 16)
                .ok()
                .and_then(char::from_u32)
                .map(crate::keysym::unicode_to_keyval);
        }
    }
    let keyval = crate::keysym::keyval_from_name(symbol);
    (keyval != crate::keysym::KEYVAL_VOID_SYMBOL).then_some(keyval)
}

fn canonical_symbol(symbol: &str) -> String {
    symbol_keyval(symbol)
        .and_then(crate::keysym::keyval_name)
        .unwrap_or_else(|| symbol.to_owned())
}

impl Client {
    pub(super) fn input_seat_object(&self, seat: u32) -> io::Result<u32> {
        self.input
            .seats
            .get(&seat)
            .map(|s| s.object)
            .ok_or_else(|| bad("Seat object is unavailable"))
    }

    pub(super) fn drag_input_current(&self, receipt: &InputReceipt) -> bool {
        receipt.pointer_press
            && self.input_current(receipt)
            && self.input.seats.get(&receipt.seat).is_some_and(|s| {
                !s.buttons.is_empty() && s.implicit == Some((receipt.surface, receipt.serial))
            })
    }

    pub(super) fn consume_drag_input(&mut self, receipt: &InputReceipt) -> io::Result<()> {
        if !self.drag_input_current(receipt) {
            return Err(bad("Native drag press is no longer available"));
        }
        let seat = self
            .input
            .seats
            .get_mut(&receipt.seat)
            .ok_or_else(|| bad("Native drag seat retired"))?;
        seat.implicit = None;
        seat.consumed = Some(receipt.serial);
        Ok(())
    }

    pub(super) fn clipboard_focus_current(&self, seat: u32) -> bool {
        self.alive
            && self
                .input
                .seats
                .get(&seat)
                .and_then(|s| s.info.keyboard_focus)
                .is_some_and(|surface| self.surfaces.get(&surface).is_some_and(|s| !s.closed))
    }

    pub fn seats(&self) -> Vec<Seat> {
        self.input.seats.values().map(|s| s.info.clone()).collect()
    }
    pub fn popup_supported(&self) -> bool {
        self.alive && self.input.shell.is_some() && !self.input.seats.is_empty()
    }
    pub fn popup(&self, surface: u32) -> Option<Popup> {
        self.input.popups.get(&surface).map(|p| p.info.clone())
    }
    pub fn input_current(&self, receipt: &InputReceipt) -> bool {
        self.alive
            && receipt.instance == self.input.instance
            && receipt.issued.elapsed() <= SERIAL_LIFETIME
            && self
                .surfaces
                .get(&receipt.surface)
                .is_some_and(|s| !s.closed)
            && self.input.seats.get(&receipt.seat).is_some_and(|s| {
                s.receipt.as_ref() == Some(receipt)
                    && s.sequence == receipt.sequence
                    && if receipt.pointer_press {
                        s.info.pointer_focus == Some(receipt.surface)
                    } else {
                        s.info.keyboard_focus == Some(receipt.surface)
                    }
            })
    }
    pub(super) fn init_input(&mut self) -> io::Result<()> {
        self.input.ready = true;
        let globals = self.globals.values().cloned().collect::<Vec<_>>();
        for g in globals {
            self.input_global_added(&g)?;
        }
        Ok(())
    }
    pub(super) fn input_global_added(&mut self, g: &super::Global) -> io::Result<()> {
        if !self.input.ready {
            return Ok(());
        }
        match g.interface.as_str() {
            "xdg_wm_base" if self.input.shell.is_none() => {
                let id = self.bind(g, g.version.min(1), BaseObject::Input(Object::Shell))?;
                self.input.shell = Some(id);
                self.input.shell_global = Some(g.name);
            }
            "wl_seat" if !self.input.seats.contains_key(&g.name) => {
                if g.version < 5 {
                    return Ok(());
                }
                if self.input.seats.len() >= MAX_SEATS {
                    return Err(bad("Seat count exceeds bounds"));
                }
                let object = self.bind(g, 5, BaseObject::Input(Object::Seat(g.name)))?;
                self.input.seats.insert(
                    g.name,
                    SeatState {
                        object,
                        buttons: BTreeSet::new(),
                        implicit: None,
                        info: Seat {
                            id: g.name,
                            name: format!("seat-{}", g.name),
                            pointer: false,
                            keyboard: false,
                            keymap_ready: false,
                            keyboard_focus: None,
                            pointer_focus: None,
                        },
                        pointer: None,
                        keyboard: None,
                        position: [0, 0],
                        modifiers: 0,
                        group: 0,
                        keymap: Keymap::default(),
                        sequence: 0,
                        receipt: None,
                        consumed: None,
                        grab: None,
                    },
                );
            }
            _ => (),
        }
        Ok(())
    }
    pub(super) fn input_global_removed(&mut self, name: u32) -> io::Result<()> {
        if self.input.shell_global == Some(name) {
            for surface in self.input.apps.keys().copied().collect::<Vec<_>>() {
                self.retire_surface(surface)?;
                self.events.push_back(Event::Closed(surface));
            }
            let shell = self.input.shell.take();
            self.input.shell_global = None;
            let ids = self.input.popups.keys().copied().collect::<Vec<_>>();
            for id in ids.into_iter().rev() {
                self.retire_surface(id)?;
                self.events
                    .push_back(Event::Input(InputEvent::PopupDone(id)));
            }
            if let Some(shell) = shell {
                self.send(shell, 0, &[])?;
            }
        }
        if self.input.seats.contains_key(&name) {
            let ids = self
                .input
                .popups
                .iter()
                .filter(|(_, p)| p.info.seat == name)
                .map(|(id, _)| *id)
                .collect::<Vec<_>>();
            for id in ids.into_iter().rev() {
                self.retire_surface(id)?;
            }
            if let Some(seat) = self.input.seats.remove(&name) {
                if let Some(pointer) = seat.pointer {
                    self.send(pointer, 1, &[])?;
                }
                if let Some(keyboard) = seat.keyboard {
                    self.send(keyboard, 0, &[])?;
                }
                self.send(seat.object, 3, &[])?;
            }
            self.events
                .push_back(Event::Input(InputEvent::Removed(name)));
        }
        Ok(())
    }
    fn mint_input(
        &mut self,
        seat: u32,
        surface: u32,
        serial: u32,
        pointer_press: bool,
    ) -> io::Result<InputReceipt> {
        if !self.surfaces.get(&surface).is_some_and(|s| !s.closed) {
            return Err(bad("Input surface is retired"));
        }
        let s = self
            .input
            .seats
            .get_mut(&seat)
            .ok_or_else(|| bad("Input seat is retired"))?;
        s.sequence = s
            .sequence
            .checked_add(1)
            .ok_or_else(|| bad("Input generation exhausted"))?;
        let receipt = InputReceipt {
            seat,
            surface,
            serial,
            instance: self.input.instance,
            sequence: s.sequence,
            issued: Instant::now(),
            pointer_press,
        };
        s.receipt = Some(receipt.clone());
        Ok(receipt)
    }
    pub(super) fn input_event(&mut self, id: u32, opcode: u16, bytes: &[u8]) -> io::Result<()> {
        let BaseObject::Input(object) = *self
            .objects
            .get(&id)
            .ok_or_else(|| bad("Unknown input object"))?
        else {
            return Err(bad("Wrong input object"));
        };
        let mut c = Cursor::new(bytes);
        match object {
            Object::Shell => {
                if opcode != 0 {
                    return Err(bad("Unknown xdg shell event"));
                }
                let serial = c.word()?;
                if self.input.shell == Some(id) {
                    self.send(id, 3, &[serial])?;
                }
            }
            Object::Seat(seat) => {
                if !self.input.seats.get(&seat).is_some_and(|s| s.object == id) {
                    return Ok(());
                }
                match opcode {
                    0 => {
                        let caps = c.word()?;
                        let pointer = self.input.seats[&seat].pointer;
                        let keyboard = self.input.seats[&seat].keyboard;
                        if caps & POINTER != 0 && pointer.is_none() {
                            let p = self.id(BaseObject::Input(Object::Pointer(seat)))?;
                            self.send(id, 0, &[p])?;
                            self.input
                                .seats
                                .get_mut(&seat)
                                .ok_or_else(|| bad("Seat lost"))?
                                .pointer = Some(p);
                        } else if caps & POINTER == 0 {
                            if let Some(p) = pointer {
                                self.send(p, 1, &[])?;
                            }
                            let s = self
                                .input
                                .seats
                                .get_mut(&seat)
                                .ok_or_else(|| bad("Seat lost"))?;
                            s.pointer = None;
                            s.buttons.clear();
                            s.implicit = None;
                            s.info.pointer_focus = None;
                            s.receipt = None;
                        }
                        if caps & KEYBOARD != 0 && keyboard.is_none() {
                            let k = self.id(BaseObject::Input(Object::Keyboard(seat)))?;
                            self.send(id, 1, &[k])?;
                            self.input
                                .seats
                                .get_mut(&seat)
                                .ok_or_else(|| bad("Seat lost"))?
                                .keyboard = Some(k);
                        } else if caps & KEYBOARD == 0 {
                            if let Some(k) = keyboard {
                                self.send(k, 0, &[])?;
                            }
                            let s = self
                                .input
                                .seats
                                .get_mut(&seat)
                                .ok_or_else(|| bad("Seat lost"))?;
                            s.keyboard = None;
                            s.info.keyboard_focus = None;
                            s.info.keymap_ready = false;
                            s.receipt = None;
                        }
                        let s = self
                            .input
                            .seats
                            .get_mut(&seat)
                            .ok_or_else(|| bad("Seat lost"))?;
                        s.info.pointer = caps & POINTER != 0;
                        s.info.keyboard = caps & KEYBOARD != 0;
                        self.events
                            .push_back(Event::Input(InputEvent::Seat(s.info.clone())));
                    }
                    1 => {
                        let name = c.text()?;
                        let s = self
                            .input
                            .seats
                            .get_mut(&seat)
                            .ok_or_else(|| bad("Seat lost"))?;
                        s.info.name = name;
                        self.events
                            .push_back(Event::Input(InputEvent::Seat(s.info.clone())));
                    }
                    _ => return Err(bad("Unknown seat event")),
                }
            }
            Object::Pointer(seat) => {
                if !self
                    .input
                    .seats
                    .get(&seat)
                    .is_some_and(|s| s.pointer == Some(id))
                {
                    return Ok(());
                }
                match opcode {
                    0 => {
                        c.word()?;
                        let surface = c.word()?;
                        let position = [c.word()? as i32, c.word()? as i32];
                        let s = self
                            .input
                            .seats
                            .get_mut(&seat)
                            .ok_or_else(|| bad("Seat lost"))?;
                        if s.info.pointer_focus != Some(surface) {
                            s.receipt = None;
                            s.buttons.clear();
                            s.implicit = None;
                        }
                        s.info.pointer_focus = Some(surface);
                        s.position = position;
                        self.events.push_back(Event::Input(InputEvent::Enter {
                            seat,
                            surface,
                            position,
                        }));
                    }
                    1 => {
                        c.word()?;
                        let surface = c.word()?;
                        let s = self
                            .input
                            .seats
                            .get_mut(&seat)
                            .ok_or_else(|| bad("Seat lost"))?;
                        s.info.pointer_focus = None;
                        s.buttons.clear();
                        s.implicit = None;
                        if s.receipt.as_ref().is_some_and(|r| r.surface == surface) {
                            s.receipt = None;
                        }
                        self.events
                            .push_back(Event::Input(InputEvent::Leave { seat, surface }));
                    }
                    2 => {
                        c.word()?;
                        let position = [c.word()? as i32, c.word()? as i32];
                        let s = self
                            .input
                            .seats
                            .get_mut(&seat)
                            .ok_or_else(|| bad("Seat lost"))?;
                        s.position = position;
                        if let Some(surface) = s.info.pointer_focus {
                            self.events.push_back(Event::Input(InputEvent::Motion {
                                seat,
                                surface,
                                position,
                            }));
                        }
                    }
                    3 => {
                        let serial = c.word()?;
                        c.word()?;
                        let button = c.word()?;
                        let pressed = c.word()? == KEY_PRESSED;
                        if let Some(surface) = self.input.seats[&seat].info.pointer_focus {
                            let s = self
                                .input
                                .seats
                                .get_mut(&seat)
                                .ok_or_else(|| bad("Seat lost"))?;
                            if pressed {
                                if s.buttons.is_empty() {
                                    s.implicit = Some((surface, serial));
                                }
                                s.buttons.insert(button);
                            } else {
                                s.buttons.remove(&button);
                                if s.buttons.is_empty() {
                                    s.implicit = None;
                                }
                            }
                            let receipt = if pressed {
                                Some(self.mint_input(seat, surface, serial, true)?)
                            } else {
                                None
                            };
                            self.events.push_back(Event::Input(InputEvent::Button {
                                seat,
                                surface,
                                button,
                                pressed,
                                receipt,
                            }));
                        }
                    }
                    4 => {
                        c.word()?;
                        let axis = c.word()?;
                        let value = c.word()? as i32;
                        if let Some(surface) = self.input.seats[&seat].info.pointer_focus {
                            self.events.push_back(Event::Input(InputEvent::Axis {
                                seat,
                                surface,
                                axis,
                                value,
                            }));
                        }
                    }
                    5 => (),
                    6 => {
                        c.word()?;
                    }
                    7 | 8 => {
                        c.word()?;
                        c.word()?;
                    }
                    _ => return Err(bad("Unknown pointer event")),
                }
            }
            Object::Keyboard(seat) => {
                if !self
                    .input
                    .seats
                    .get(&seat)
                    .is_some_and(|s| s.keyboard == Some(id))
                {
                    // Even ignored events retain their wire-signature descriptor ownership.
                    if opcode == 0 {
                        c.word()?;
                        c.word()?;
                        drop(self.wire.take_fd()?);
                        c.end()?;
                    }
                    return Ok(());
                }
                match opcode {
                    0 => {
                        let format = c.word()?;
                        let size = c.word()? as usize;
                        let fd = self.wire.take_fd()?;
                        let map = if format == KEYMAP_XKB_V1 && size > 0 && size <= MAX_KEYMAP {
                            let mut f = std::fs::File::from(fd);
                            let m = f.metadata()?;
                            let mut data = vec![];
                            if !m.is_file() || m.len() < size as u64 {
                                return Err(bad("Invalid keyboard keymap descriptor"));
                            }
                            f.seek(SeekFrom::Start(0))?;
                            f.by_ref().take(size as u64).read_to_end(&mut data)?;
                            Keymap::parse(&data).ok()
                        } else {
                            None
                        };
                        let s = self
                            .input
                            .seats
                            .get_mut(&seat)
                            .ok_or_else(|| bad("Seat lost"))?;
                        s.info.keymap_ready = map.is_some();
                        s.keymap = map.unwrap_or_default();
                        s.receipt = None;
                        self.events
                            .push_back(Event::Input(InputEvent::Seat(s.info.clone())));
                    }
                    1 => {
                        c.word()?;
                        let surface = c.word()?;
                        c.array()?;
                        let s = self
                            .input
                            .seats
                            .get_mut(&seat)
                            .ok_or_else(|| bad("Seat lost"))?;
                        s.info.keyboard_focus = Some(surface);
                        s.receipt = None;
                        self.events.push_back(Event::Input(InputEvent::Focus {
                            seat,
                            surface: Some(surface),
                        }));
                    }
                    2 => {
                        c.word()?;
                        c.word()?;
                        let s = self
                            .input
                            .seats
                            .get_mut(&seat)
                            .ok_or_else(|| bad("Seat lost"))?;
                        s.info.keyboard_focus = None;
                        s.receipt = None;
                        self.events.push_back(Event::Input(InputEvent::Focus {
                            seat,
                            surface: None,
                        }));
                    }
                    3 => {
                        let serial = c.word()?;
                        c.word()?;
                        let key = c.word()?;
                        let pressed = c.word()? == KEY_PRESSED;
                        let s = &self.input.seats[&seat];
                        if let Some(surface) = s.info.keyboard_focus {
                            let modifiers = s.modifiers;
                            let symbol = s.keymap.symbol(key, s.group, modifiers);
                            let receipt = if pressed {
                                Some(self.mint_input(seat, surface, serial, false)?)
                            } else {
                                None
                            };
                            self.events.push_back(Event::Input(InputEvent::Key {
                                seat,
                                surface,
                                key,
                                symbol,
                                modifiers,
                                pressed,
                                receipt,
                            }));
                        }
                    }
                    4 => {
                        c.word()?;
                        let mods = c.word()? | c.word()? | c.word()?;
                        let group = c.word()?;
                        let s = self
                            .input
                            .seats
                            .get_mut(&seat)
                            .ok_or_else(|| bad("Seat lost"))?;
                        s.modifiers = mods;
                        s.group = group;
                    }
                    5 => {
                        c.word()?;
                        c.word()?;
                    }
                    _ => return Err(bad("Unknown keyboard event")),
                }
            }
            Object::Token => {
                if opcode != 0 {
                    return Err(bad("Unknown activation token event"));
                }
                let token = c.text()?;
                if let Some((pending, out)) = &mut self.input.token {
                    if *pending == id && token.len() <= 4096 {
                        *out = Some(token);
                    }
                }
            }
            Object::Toplevel(surface) => match opcode {
                0 => {
                    let dimensions = [c.word()? as i32, c.word()? as i32];
                    let states = c.array()?;
                    if states.len() % 4 != 0 || dimensions.iter().any(|n| *n < 0) {
                        return Err(bad("Invalid xdg_toplevel configure"));
                    }
                    if let Some(app) = self.input.apps.get_mut(&surface) {
                        for (size, n) in app.size.iter_mut().zip(dimensions) {
                            if n > 0 {
                                *size = n as u32;
                            }
                        }
                    }
                }
                1 => {
                    if self.is_application(surface) {
                        self.retire_surface(surface)?;
                        self.events.push_back(Event::Closed(surface));
                    }
                }
                _ => return Err(bad("Unknown xdg_toplevel event")),
            },
            Object::XdgSurface(surface) => {
                if opcode != 0 {
                    return Err(bad("Unknown xdg surface event"));
                }
                let serial = c.word()?;
                if let Some(app) = self.input.apps.get(&surface).filter(|p| p.xdg == id) {
                    let size = app.size;
                    self.send(id, 4, &[serial])?;
                    self.configure(surface, serial, Some(size))?;
                } else if let Some(p) = self.input.popups.get(&surface).filter(|p| p.xdg == id) {
                    let size = p.info.logical;
                    self.send(id, 4, &[serial])?;
                    self.configure(surface, serial, Some(size))?;
                }
            }
            Object::Popup(surface) => match opcode {
                0 => {
                    let position = [c.word()? as i32, c.word()? as i32];
                    let logical = [c.word()?, c.word()?];
                    if let Some(p) = self.input.popups.get_mut(&surface) {
                        p.info.position = position;
                        p.info.logical = logical;
                    }
                }
                1 => {
                    self.retire_surface(surface)?;
                    self.events
                        .push_back(Event::Input(InputEvent::PopupDone(surface)));
                }
                _ => return Err(bad("Unknown popup event")),
            },
        }
        c.end()
    }
    pub fn interactive_surface(&mut self, surface: u32) -> io::Result<()> {
        let s = self
            .surfaces
            .get(&surface)
            .ok_or_else(|| bad("Unknown input surface"))?;
        if s.closed || s.layer == 0 {
            return Err(bad("Input background is retired"));
        }
        let layer = s.layer;
        let layer_version = self
            .globals
            .values()
            .find(|g| g.interface == "zwlr_layer_shell_v1")
            .map(|g| g.version)
            .unwrap_or(0);
        if layer_version < 4 {
            return Err(bad(
                "On-demand layer keyboard focus requires layer-shell version 4",
            ));
        }
        self.send(surface, 5, &[0])?;
        self.send(layer, 4, &[LAYER_KEYBOARD_ON_DEMAND])?;
        self.send(surface, 6, &[])
    }
    pub fn create_popup(
        &mut self,
        parent: &Configure,
        receipt: &InputReceipt,
        rect: [i32; 4],
        size: [u32; 2],
    ) -> io::Result<u32> {
        if !self.input_current(receipt)
            || receipt.surface != parent.surface
            || self
                .input
                .seats
                .get(&receipt.seat)
                .is_some_and(|s| s.grab.is_some())
            || self
                .input
                .seats
                .get(&receipt.seat)
                .is_some_and(|s| s.consumed == Some(receipt.serial))
        {
            return Err(bad("Popup requires an unused current seat press"));
        }
        let id = self.popup_impl(parent, receipt.seat, receipt.serial, rect, size, None)?;
        let s = self
            .input
            .seats
            .get_mut(&receipt.seat)
            .ok_or_else(|| bad("Popup seat retired"))?;
        s.consumed = Some(receipt.serial);
        s.grab = Some(id);
        Ok(id)
    }
    pub fn create_submenu(
        &mut self,
        parent: &Configure,
        rect: [i32; 4],
        size: [u32; 2],
    ) -> io::Result<u32> {
        let p = self
            .input
            .popups
            .get(&parent.surface)
            .ok_or_else(|| bad("Submenu parent is not a popup"))?;
        let seat = p.info.seat;
        let serial = p.serial;
        let root = p.root;
        if self.input.seats.get(&seat).and_then(|s| s.grab) != Some(root)
            || self
                .input
                .popups
                .values()
                .any(|p| p.info.parent == parent.surface)
        {
            return Err(bad("Submenu grab was dismissed"));
        }
        self.popup_impl(parent, seat, serial, rect, size, Some(root))
    }
    fn popup_impl(
        &mut self,
        parent: &Configure,
        seat: u32,
        serial: u32,
        rect: [i32; 4],
        size: [u32; 2],
        root: Option<u32>,
    ) -> io::Result<u32> {
        if !self.is_current(parent)
            || self.input.popups.len() >= MAX_POPUPS
            || size.contains(&0)
            || size.iter().any(|n| *n > 4096)
            || rect[2] <= 0
            || rect[3] <= 0
            || rect[0] < 0
            || rect[1] < 0
            || i64::from(rect[0]) + i64::from(rect[2]) > i64::from(parent.geometry.logical[0])
            || i64::from(rect[1]) + i64::from(rect[3]) > i64::from(parent.geometry.logical[1])
        {
            return Err(bad("Invalid or retired popup geometry"));
        }
        let shell = self
            .input
            .shell
            .ok_or_else(|| bad("Compositor has no admitted xdg shell"))?;
        let positioner = self.id(BaseObject::Other)?;
        self.send(shell, 1, &[positioner])?;
        self.send(positioner, 1, &size)?;
        self.send(positioner, 2, &rect.map(|n| n as u32))?;
        self.send(positioner, 3, &[ANCHOR_BOTTOM_RIGHT])?;
        self.send(positioner, 4, &[ANCHOR_BOTTOM_RIGHT])?;
        self.send(positioner, 5, &[CONSTRAIN_ALL])?;
        let surface = self.id(BaseObject::Surface)?;
        self.send(self.compositor, 0, &[surface])?;
        let xdg = self.id(BaseObject::Input(Object::XdgSurface(surface)))?;
        self.send(shell, 2, &[xdg, surface])?;
        let role = self.id(BaseObject::Input(Object::Popup(surface)))?;
        let parent_xdg = self
            .input
            .popups
            .get(&parent.surface)
            .map(|p| p.xdg)
            .or_else(|| self.input.apps.get(&parent.surface).map(|a| a.xdg))
            .unwrap_or(0);
        self.send(xdg, 2, &[role, parent_xdg, positioner])?;
        if parent_xdg == 0 {
            let layer = self.surfaces[&parent.surface].layer;
            self.send(layer, 5, &[role])?;
        }
        let seat_object = self.input_seat_object(seat)?;
        self.send(role, 1, &[seat_object, serial])?;
        self.send(positioner, 0, &[])?;
        self.attach_surface_resources(surface, parent.output, 0)?;
        self.input.popups.insert(
            surface,
            PopupState {
                info: Popup {
                    surface,
                    parent: parent.surface,
                    seat,
                    position: [rect[0], rect[1]],
                    logical: size,
                },
                xdg,
                role,
                root: root.unwrap_or(surface),
                serial,
            },
        );
        self.send(surface, 6, &[])?;
        Ok(surface)
    }
    pub(super) fn retire_input_surface(&mut self, surface: u32) -> io::Result<()> {
        self.retire_data_surface(surface)?;
        let children = self
            .input
            .popups
            .iter()
            .filter(|(_, p)| p.info.parent == surface)
            .map(|(id, _)| *id)
            .collect::<Vec<_>>();
        for id in children.into_iter().rev() {
            self.retire_surface(id)?;
            self.events
                .push_back(Event::Input(InputEvent::PopupDone(id)));
        }
        if let Some(app) = self.input.apps.remove(&surface) {
            self.send(app.role, 0, &[])?;
            self.send(app.xdg, 0, &[])?;
        }
        if let Some(p) = self.input.popups.remove(&surface) {
            self.send(p.role, 0, &[])?;
            self.send(p.xdg, 0, &[])?;
            if let Some(s) = self.input.seats.get_mut(&p.info.seat) {
                if s.grab == Some(surface) {
                    s.grab = None;
                }
            }
        }
        for s in self.input.seats.values_mut() {
            if s.receipt.as_ref().is_some_and(|r| r.surface == surface) {
                s.receipt = None;
            }
            if s.info.keyboard_focus == Some(surface) {
                s.info.keyboard_focus = None;
            }
            if s.info.pointer_focus == Some(surface) {
                s.info.pointer_focus = None;
                s.buttons.clear();
                s.implicit = None;
            }
        }
        Ok(())
    }
}

impl Client {
    pub(super) fn has_shell(&self) -> bool {
        self.input.shell.is_some()
    }
    pub(super) fn is_application(&self, surface: u32) -> bool {
        self.input.apps.contains_key(&surface)
    }
    pub(super) fn move_application(&mut self, id: u32, output: u32) -> io::Result<()> {
        if !self.outputs.get(&output).is_some_and(|o| o.complete) {
            return Ok(());
        }
        if let Some(s) = self
            .surfaces
            .get_mut(&id)
            .filter(|s| !s.closed && s.output != output)
        {
            s.output = output;
            if let Some(t) = s.configured.clone() {
                self.configure(id, t.serial, Some(t.geometry.logical))?;
            }
        }
        Ok(())
    }

    /// Allocate a normal application surface. Wait for Configure before attaching pixels.
    pub fn create_toplevel(
        &mut self,
        title: &str,
        app_id: &str,
        size: [u32; 2],
    ) -> io::Result<u32> {
        if !self.alive
            || self.input.apps.len() >= 32
            || title.len() > 4096
            || app_id.is_empty()
            || app_id.len() > 256
        {
            return Err(bad("Invalid application window"));
        }
        let shell = self.input.shell.ok_or_else(|| bad("No xdg shell"))?;
        let output = self
            .outputs
            .values()
            .find(|o| o.complete)
            .ok_or_else(|| bad("No configured output"))?
            .global;
        super::Geometry::new(size, 120, 0, false)?;
        let title = super::wire::string(title)?;
        let app_id = super::wire::string(app_id)?;
        let surface = self.id(BaseObject::Surface)?;
        self.send(self.compositor, 0, &[surface])?;
        let xdg = self.id(BaseObject::Input(Object::XdgSurface(surface)))?;
        self.send(shell, 2, &[xdg, surface])?;
        let role = self.id(BaseObject::Input(Object::Toplevel(surface)))?;
        self.send(xdg, 1, &[role])?;
        self.wire.send(role, 2, &title, None)?;
        self.wire.send(role, 3, &app_id, None)?;
        self.attach_surface_resources(surface, output, 0)?;
        self.input
            .apps
            .insert(surface, Application { role, xdg, size });
        self.send(surface, 6, &[])?;
        Ok(surface)
    }
    fn activation_manager(&mut self) -> io::Result<Option<u32>> {
        if self.input.activation.is_none() {
            self.input.activation = self.bind_optional("xdg_activation_v1", 1, 1)?;
        }
        Ok(self.input.activation)
    }
    /// Hand off an incoming token. Focus is decided exclusively by the compositor.
    pub fn activate_toplevel(&mut self, surface: u32, token: &str) -> io::Result<bool> {
        if !self.is_application(surface) || token.is_empty() || token.len() > 4096 {
            return Ok(false);
        }
        let Some(manager) = self.activation_manager()? else {
            return Ok(false);
        };
        let mut body = super::wire::string(token)?;
        body.extend(surface.to_ne_bytes());
        self.wire.send(manager, 2, &body, None)?;
        Ok(true)
    }
    /// Obtain one launch token using the focused seat's current press.
    pub fn launch_token(&mut self, r: &InputReceipt) -> io::Result<Option<String>> {
        if !self.input_current(r) || !self.is_application(r.surface) {
            return Ok(None);
        }
        let Some(manager) = self.activation_manager()? else {
            return Ok(None);
        };
        let seat = self.input_seat_object(r.seat)?;
        let id = self.id(BaseObject::Input(Object::Token))?;
        self.input.token = Some((id, None));
        self.send(manager, 1, &[id])?;
        self.send(id, 0, &[r.serial, seat])?;
        self.send(id, 2, &[r.surface])?;
        self.send(id, 3, &[])?;
        self.roundtrip()?;
        self.send(id, 4, &[])?;
        Ok(self.input.token.take().and_then(|(_, v)| v))
    }
}
