//! Module: hex_toolkit.wayland.data_device
//! Purpose: Own native seat data offers, bounded streams and explicit DND action negotiation.
//! Created: 2026-12-11
//! Architecture: Core data-device objects and transferred descriptors retain compositor/seat
//! generations. Reads/writes are nonblocking and bounded; cancellation retires offers instead
//! of replaying X11 selections, DirectSave or a privileged clipboard-manager authority.
use super::{
    Client, Event, Object as BaseObject,
    input::InputReceipt,
    wire::{Cursor, bad, string, words},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{self, Read, Write},
    os::{fd::AsFd, unix::net::UnixStream},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};
pub const MAX_TRANSFER: usize = 1024 * 1024;
pub const COPY: u32 = 1;
pub const MOVE: u32 = 2;
const MAX_OFFERS: usize = 64;
const MAX_RETIRED_OFFERS: usize = 4096;
const FIRST_SERVER_OBJECT: u32 = 0xff00_0000;
const MAX_TYPES: usize = 32;
const MAX_SOURCES: usize = 8;
const MAX_WRITES: usize = 16;
static CONNECTION: AtomicU64 = AtomicU64::new(1);
const TRANSFER_WAIT: Duration = Duration::from_secs(3);
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DataReceipt {
    pub(super) seat: u32,
    pub(super) offer: u32,
    epoch: u64,
    device: u32,
    connection: u64,
    drag: bool,
}
impl DataReceipt {
    pub fn seat(&self) -> u32 {
        self.seat
    }
    pub fn identity(&self) -> u32 {
        self.offer
    }
    pub fn is_drag(&self) -> bool {
        self.drag
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    pub receipt: DataReceipt,
    pub mime_types: Vec<String>,
    pub source_actions: u32,
    pub selected_action: u32,
    pub dropped: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DataEvent {
    Selection {
        seat: u32,
        offer: Option<Offer>,
    },
    DragEnter {
        surface: u32,
        position: [i32; 2],
        offer: Option<Offer>,
    },
    DragMotion {
        seat: u32,
        position: [i32; 2],
    },
    DragLeave(u32),
    Drop(Offer),
    SourceCancelled(u32),
    SourceFinished(u32),
    SourceAction {
        source: u32,
        action: u32,
    },
    WriteFailed {
        source: u32,
        error: String,
    },
}
#[derive(Clone, Copy)]
pub(super) enum Object {
    Device(u32),
    Offer,
    Source,
}
struct Offered {
    seat: u32,
    device: u32,
    target: Option<u32>,
    accepted_mime: Option<String>,
    accepted_action: u32,
    epoch: u64,
    mime: Vec<String>,
    source_actions: u32,
    action: u32,
    serial: u32,
    dropped: bool,
}
struct Source {
    seat: u32,
    device: u32,
    origin: Option<u32>,
    mime: BTreeMap<String, Vec<u8>>,
    drag: bool,
}
struct PendingWrite {
    source: u32,
    file: File,
    bytes: Vec<u8>,
    at: usize,
    deadline: Instant,
}
pub(super) struct State {
    connection: u64,
    ready: bool,
    manager: Option<u32>,
    global: Option<u32>,
    devices: BTreeMap<u32, u32>,
    offers: BTreeMap<u32, Offered>,
    retired_offers: BTreeSet<u32>,
    selection: BTreeMap<u32, u32>,
    drag: BTreeMap<u32, u32>,
    sources: BTreeMap<u32, Source>,
    writes: Vec<PendingWrite>,
    epoch: u64,
}

impl Default for State {
    fn default() -> Self {
        Self {
            connection: CONNECTION.fetch_add(1, Ordering::Relaxed),
            ready: false,
            manager: None,
            global: None,
            devices: BTreeMap::new(),
            offers: BTreeMap::new(),
            retired_offers: BTreeSet::new(),
            selection: BTreeMap::new(),
            drag: BTreeMap::new(),
            sources: BTreeMap::new(),
            writes: vec![],
            epoch: 0,
        }
    }
}

pub struct Transfer {
    receipt: DataReceipt,
    stream: Option<UnixStream>,
    bytes: Vec<u8>,
    deadline: Instant,
    complete: bool,
}
impl Transfer {
    pub fn receipt(&self) -> &DataReceipt {
        &self.receipt
    }
    pub fn cancel(&mut self) {
        self.stream.take();
        self.bytes.clear();
    }
    pub fn poll(&mut self, client: &Client) -> io::Result<Option<Vec<u8>>> {
        if self.complete {
            return Err(bad("Transfer was already consumed"));
        }
        if !client.offer_current(&self.receipt) || Instant::now() >= self.deadline {
            self.cancel();
            return Err(bad("Native data offer retired or timed out"));
        }
        let stream = self
            .stream
            .as_mut()
            .ok_or_else(|| bad("Transfer was cancelled"))?;
        let mut buffer = [0u8; 8192];
        for _ in 0..16 {
            match stream.read(&mut buffer) {
                Ok(0) => {
                    self.complete = true;
                    self.stream.take();
                    return Ok(Some(std::mem::take(&mut self.bytes)));
                }
                Ok(n) => {
                    if self.bytes.len() + n > MAX_TRANSFER {
                        self.cancel();
                        return Err(bad("Native data transfer exceeds bounds"));
                    }
                    self.bytes.extend(&buffer[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    self.cancel();
                    return Err(e);
                }
            }
        }
        Ok(None)
    }
}
impl Client {
    pub fn data_supported(&self) -> bool {
        self.alive && self.data.manager.is_some() && !self.data.devices.is_empty()
    }
    pub(super) fn init_data(&mut self) -> io::Result<()> {
        self.data.ready = true;
        let globals = self.globals.values().cloned().collect::<Vec<_>>();
        for g in globals {
            self.data_global_added(&g)?;
        }
        Ok(())
    }
    pub(super) fn data_global_added(&mut self, g: &super::Global) -> io::Result<()> {
        if !self.data.ready {
            return Ok(());
        }
        if g.interface == "wl_data_device_manager" && self.data.manager.is_none() && g.version >= 3
        {
            let id = self.bind(g, 3, BaseObject::Other)?;
            self.data.manager = Some(id);
            self.data.global = Some(g.name);
        }
        if self.data.manager.is_some() {
            let seats = self.seats();
            for seat in seats {
                if !self.data.devices.contains_key(&seat.id) {
                    let seat_object = self.input_seat_object(seat.id)?;
                    let id = self.id(BaseObject::Data(Object::Device(seat.id)))?;
                    self.send(
                        self.data
                            .manager
                            .ok_or_else(|| bad("Data manager unavailable"))?,
                        1,
                        &[id, seat_object],
                    )?;
                    self.data.devices.insert(seat.id, id);
                }
            }
        }
        Ok(())
    }
    pub(super) fn data_global_removed(&mut self, name: u32) -> io::Result<()> {
        if self.data.global == Some(name) {
            for seat in self.data.devices.keys().copied().collect::<Vec<_>>() {
                self.retire_data_seat(seat)?;
            }
            self.data.manager = None;
            self.data.global = None;
        } else {
            self.retire_data_seat(name)?;
        }
        Ok(())
    }

    fn retire_data_seat(&mut self, seat: u32) -> io::Result<()> {
        if let Some(id) = self.data.devices.remove(&seat) {
            self.send(id, 2, &[])?;
        }
        for id in self
            .data
            .offers
            .iter()
            .filter(|(_, o)| o.seat == seat)
            .map(|(id, _)| *id)
            .collect::<Vec<_>>()
        {
            self.retire_offer(id)?;
        }
        for id in self
            .data
            .sources
            .iter()
            .filter(|(_, s)| s.seat == seat)
            .map(|(id, _)| *id)
            .collect::<Vec<_>>()
        {
            self.retire_source(id)?;
        }
        self.data.selection.remove(&seat);
        self.data.drag.remove(&seat);
        Ok(())
    }

    pub(super) fn retire_data_surface(&mut self, surface: u32) -> io::Result<()> {
        for id in self
            .data
            .offers
            .iter()
            .filter(|(_, o)| o.target == Some(surface))
            .map(|(id, _)| *id)
            .collect::<Vec<_>>()
        {
            self.data.drag.retain(|_, offer| *offer != id);
            self.retire_offer(id)?;
        }
        for id in self
            .data
            .sources
            .iter()
            .filter(|(_, s)| s.origin == Some(surface))
            .map(|(id, _)| *id)
            .collect::<Vec<_>>()
        {
            self.retire_source(id)?;
        }
        Ok(())
    }

    fn retire_source(&mut self, id: u32) -> io::Result<()> {
        if self.data.sources.remove(&id).is_some() {
            self.send(id, 1, &[])?;
        }
        self.data.writes.retain(|w| w.source != id);
        Ok(())
    }

    fn introduce_offer(&mut self, seat: u32, device: u32, offer: u32) -> io::Result<()> {
        if offer < FIRST_SERVER_OBJECT
            || self.data.offers.len() >= MAX_OFFERS
            || (self.objects.contains_key(&offer) && !self.data.retired_offers.contains(&offer))
        {
            return Err(bad("Native data offer budget/id invalid"));
        }
        self.data.retired_offers.remove(&offer);
        self.data.epoch = self
            .data
            .epoch
            .checked_add(1)
            .ok_or_else(|| bad("Data generation exhausted"))?;
        self.objects.insert(offer, BaseObject::Data(Object::Offer));
        self.data.offers.insert(
            offer,
            Offered {
                seat,
                device,
                target: None,
                accepted_mime: None,
                accepted_action: 0,
                epoch: self.data.epoch,
                mime: vec![],
                source_actions: 0,
                action: 0,
                serial: 0,
                dropped: false,
            },
        );
        Ok(())
    }

    fn offer_snapshot(&self, seat: u32, id: u32, drag: bool) -> Option<Offer> {
        let o = self.data.offers.get(&id)?;
        if o.seat != seat || self.data.devices.get(&seat) != Some(&o.device) {
            return None;
        }
        Some(Offer {
            receipt: DataReceipt {
                seat,
                offer: id,
                epoch: o.epoch,
                device: o.device,
                connection: self.data.connection,
                drag,
            },
            mime_types: o.mime.clone(),
            source_actions: o.source_actions,
            selected_action: o.action,
            dropped: o.dropped,
        })
    }
    pub fn selection_offer(&self, seat: u32) -> Option<Offer> {
        self.data
            .selection
            .get(&seat)
            .and_then(|id| self.offer_snapshot(seat, *id, false))
    }
    pub fn offer_current(&self, r: &DataReceipt) -> bool {
        self.alive
            && r.connection == self.data.connection
            && self.data.manager.is_some()
            && self.data.devices.get(&r.seat) == Some(&r.device)
            && self
                .data
                .offers
                .get(&r.offer)
                .is_some_and(|o| o.epoch == r.epoch && o.seat == r.seat && o.device == r.device)
            && if r.drag {
                self.data.drag.get(&r.seat) == Some(&r.offer)
            } else {
                self.clipboard_focus_current(r.seat)
                    && self.data.selection.get(&r.seat) == Some(&r.offer)
            }
    }
    fn new_source(
        &mut self,
        receipt: &InputReceipt,
        mime: BTreeMap<String, Vec<u8>>,
        drag: bool,
    ) -> io::Result<u32> {
        if self.data.manager.is_none()
            || mime.is_empty()
            || mime.len() > MAX_TYPES
            || mime
                .keys()
                .any(|m| m.is_empty() || m.len() > 256 || m.contains('\0'))
            || mime.values().any(|b| b.len() > MAX_TRANSFER)
            || self.data.sources.len() >= MAX_SOURCES
            || self
                .data
                .sources
                .values()
                .flat_map(|s| s.mime.values())
                .map(Vec::len)
                .sum::<usize>()
                + mime.values().map(Vec::len).sum::<usize>()
                > 8 * MAX_TRANSFER
        {
            return Err(bad("Native data source unavailable or outside bounds"));
        }
        let id = self.id(BaseObject::Data(Object::Source))?;
        self.send(
            self.data
                .manager
                .ok_or_else(|| bad("Data manager unavailable"))?,
            0,
            &[id],
        )?;
        for name in mime.keys() {
            self.wire.send(id, 0, &string(name)?, None)?;
        }
        if drag {
            self.send(id, 2, &[COPY | MOVE])?;
        }
        let device = *self
            .data
            .devices
            .get(&receipt.seat)
            .ok_or_else(|| bad("Seat data device unavailable"))?;
        self.data.sources.insert(
            id,
            Source {
                seat: receipt.seat,
                device,
                origin: drag.then_some(receipt.surface),
                mime,
                drag,
            },
        );
        Ok(id)
    }
    pub fn set_selection(
        &mut self,
        receipt: &InputReceipt,
        mime: BTreeMap<String, Vec<u8>>,
    ) -> io::Result<u32> {
        if !self.input_current(receipt) {
            return Err(bad("Clipboard selection requires current seat input"));
        }
        let device = *self
            .data
            .devices
            .get(&receipt.seat)
            .ok_or_else(|| bad("Seat data device unavailable"))?;
        let source = self.new_source(receipt, mime, false)?;
        self.send(device, 1, &[source, receipt.serial])?;
        Ok(source)
    }
    pub fn start_drag(
        &mut self,
        receipt: &InputReceipt,
        mime: BTreeMap<String, Vec<u8>>,
    ) -> io::Result<u32> {
        if !self.drag_input_current(receipt) {
            return Err(bad("Native drag requires current seat input"));
        }
        let device = *self
            .data
            .devices
            .get(&receipt.seat)
            .ok_or_else(|| bad("Seat data device unavailable"))?;
        let source = self.new_source(receipt, mime, true)?;
        self.send(device, 0, &[source, receipt.surface, 0, receipt.serial])?;
        self.consume_drag_input(receipt)?;
        Ok(source)
    }
    pub fn accept_drag(&mut self, r: &DataReceipt, mime: &str, action: u32) -> io::Result<()> {
        if !r.drag || !self.offer_current(r) || ![COPY, MOVE].contains(&action) {
            return Err(bad("Native drag offer/action is retired"));
        }
        let offer = self
            .data
            .offers
            .get(&r.offer)
            .ok_or_else(|| bad("Missing drag offer"))?;
        if !offer.mime.iter().any(|m| m == mime) || offer.source_actions & action == 0 {
            return Err(bad("Drag MIME/action not offered"));
        }
        let mut body = words(&[offer.serial]);
        body.extend(string(mime)?);
        self.wire.send(r.offer, 0, &body, None)?;
        self.send(r.offer, 4, &[action, action])?;
        let offered = self
            .data
            .offers
            .get_mut(&r.offer)
            .ok_or_else(|| bad("Drag offer retired"))?;
        offered.accepted_mime = Some(mime.to_owned());
        offered.accepted_action = action;
        Ok(())
    }
    pub fn receive_offer(&mut self, r: &DataReceipt, mime: &str) -> io::Result<Transfer> {
        if !self.offer_current(r)
            || !self
                .data
                .offers
                .get(&r.offer)
                .is_some_and(|o| o.mime.iter().any(|m| m == mime))
        {
            return Err(bad("Native data offer/MIME is retired"));
        }
        if r.drag
            && !self.data.offers.get(&r.offer).is_some_and(|o| {
                o.dropped
                    && [COPY, MOVE].contains(&o.action)
                    && o.accepted_mime.as_deref() == Some(mime)
                    && o.accepted_action == o.action
                    && o.source_actions & o.action != 0
            })
        {
            return Err(bad("Native drop is not admitted"));
        }
        let (reader, writer) = UnixStream::pair()?;
        reader.set_nonblocking(true)?;
        self.wire
            .send(r.offer, 1, &string(mime)?, Some(writer.as_fd()))?;
        drop(writer);
        Ok(Transfer {
            receipt: r.clone(),
            stream: Some(reader),
            bytes: vec![],
            deadline: Instant::now() + TRANSFER_WAIT,
            complete: false,
        })
    }
    pub fn finish_drop(&mut self, r: &DataReceipt) -> io::Result<()> {
        if !r.drag
            || !self.offer_current(r)
            || !self.data.offers.get(&r.offer).is_some_and(|o| {
                o.dropped
                    && [COPY, MOVE].contains(&o.action)
                    && o.accepted_mime.is_some()
                    && o.accepted_action == o.action
                    && o.source_actions & o.action != 0
            })
        {
            return Err(bad("Cannot finish an unqualified native drop"));
        }
        self.send(r.offer, 3, &[])?;
        self.retire_offer(r.offer)?;
        self.data.drag.remove(&r.seat);
        Ok(())
    }
    pub fn cancel_offer(&mut self, r: &DataReceipt) -> io::Result<()> {
        if self.offer_current(r) {
            self.data.selection.retain(|_, id| *id != r.offer);
            self.data.drag.retain(|_, id| *id != r.offer);
            self.retire_offer(r.offer)?;
        }
        Ok(())
    }
    fn retire_offer(&mut self, id: u32) -> io::Result<()> {
        if self.data.offers.remove(&id).is_some() {
            if self.data.retired_offers.len() >= MAX_RETIRED_OFFERS {
                return Err(bad("Retired data offer budget exceeded"));
            }
            self.send(id, 2, &[])?;
            self.data.retired_offers.insert(id);
        }
        Ok(())
    }
    pub(super) fn pump_data(&mut self) -> io::Result<()> {
        let mut keep = vec![];
        for mut write in self.data.writes.drain(..) {
            let current = self
                .data
                .sources
                .get(&write.source)
                .is_some_and(|s| self.data.devices.get(&s.seat) == Some(&s.device));
            let result = (|| -> io::Result<bool> {
                if !current || Instant::now() >= write.deadline {
                    return Err(bad("Native data source retired or write timed out"));
                }
                for _ in 0..16 {
                    if write.at == write.bytes.len() {
                        return Ok(true);
                    }
                    match write.file.write(&write.bytes[write.at..]) {
                        Ok(0) => return Err(bad("Native data write made no progress")),
                        Ok(n) => write.at += n,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) => return Err(e),
                    }
                }
                Ok(false)
            })();
            match result {
                Ok(true) => (),
                Ok(false) => keep.push(write),
                Err(e) => self.events.push_back(Event::Data(DataEvent::WriteFailed {
                    source: write.source,
                    error: e.to_string(),
                })),
            }
        }
        self.data.writes = keep;
        Ok(())
    }
    pub(super) fn data_event(&mut self, id: u32, op: u16, bytes: &[u8]) -> io::Result<()> {
        let BaseObject::Data(object) = *self
            .objects
            .get(&id)
            .ok_or_else(|| bad("Unknown data object"))?
        else {
            return Err(bad("Wrong data object"));
        };
        let mut c = Cursor::new(bytes);
        match object {
            Object::Device(seat) => {
                if self.data.devices.get(&seat) != Some(&id) || self.data.manager.is_none() {
                    if op == 0 {
                        let offer = c.word()?;
                        self.introduce_offer(seat, id, offer)?;
                        self.retire_offer(offer)?;
                        c.end()?;
                    }
                    return Ok(());
                }
                match op {
                    0 => {
                        let offer = c.word()?;
                        self.introduce_offer(seat, id, offer)?;
                    }
                    1 => {
                        let serial = c.word()?;
                        let surface = c.word()?;
                        let position = [c.word()? as i32, c.word()? as i32];
                        let offer = c.word()?;
                        if let Some(old) = self.data.drag.remove(&seat) {
                            if old != offer {
                                self.retire_offer(old)?;
                            }
                        }
                        if offer != 0 {
                            if !self.surfaces.get(&surface).is_some_and(|s| !s.closed) {
                                return Err(bad("Drag target surface is retired"));
                            }
                            let offered = self
                                .data
                                .offers
                                .get_mut(&offer)
                                .filter(|o| o.seat == seat && o.device == id)
                                .ok_or_else(|| bad("Drag entered with foreign or unknown offer"))?;
                            offered.serial = serial;
                            offered.target = Some(surface);
                            self.data.drag.insert(seat, offer);
                        }
                        self.events.push_back(Event::Data(DataEvent::DragEnter {
                            surface,
                            position,
                            offer: self.offer_snapshot(seat, offer, true),
                        }));
                    }
                    2 => {
                        if let Some(offer) = self.data.drag.get(&seat).copied() {
                            if !self.data.offers.get(&offer).is_some_and(|o| o.dropped) {
                                self.data.drag.remove(&seat);
                                self.retire_offer(offer)?;
                            }
                        }
                        self.events
                            .push_back(Event::Data(DataEvent::DragLeave(seat)));
                    }
                    3 => {
                        c.word()?;
                        let position = [c.word()? as i32, c.word()? as i32];
                        self.events
                            .push_back(Event::Data(DataEvent::DragMotion { seat, position }));
                    }
                    4 => {
                        if let Some(offer) = self.data.drag.get(&seat).copied() {
                            if let Some(o) = self.data.offers.get_mut(&offer) {
                                o.dropped = true;
                            }
                            if let Some(o) = self.offer_snapshot(seat, offer, true) {
                                self.events.push_back(Event::Data(DataEvent::Drop(o)));
                            }
                        }
                    }
                    5 => {
                        let offer = c.word()?;
                        let old = self.data.selection.remove(&seat);
                        if offer != 0 {
                            if !self
                                .data
                                .offers
                                .get(&offer)
                                .is_some_and(|o| o.seat == seat && o.device == id)
                            {
                                return Err(bad("Selection uses foreign or unknown offer"));
                            }
                            self.data.selection.insert(seat, offer);
                        }
                        if let Some(old) = old {
                            if old != offer && !self.data.drag.values().any(|id| *id == old) {
                                self.retire_offer(old)?;
                            }
                        }
                        self.events.push_back(Event::Data(DataEvent::Selection {
                            seat,
                            offer: self.offer_snapshot(seat, offer, false),
                        }));
                    }
                    _ => return Err(bad("Unknown data device event")),
                }
            }
            Object::Offer => match op {
                0 => {
                    let mime = c.text()?;
                    if mime.len() > 256 {
                        return Err(bad("Native offer MIME exceeds bounds"));
                    }
                    if let Some(o) = self.data.offers.get_mut(&id) {
                        if o.mime.len() >= MAX_TYPES {
                            return Err(bad("Native offer MIME count exceeds bounds"));
                        }
                        if !o.mime.contains(&mime) {
                            o.mime.push(mime);
                        }
                    }
                }
                1 => {
                    let actions = c.word()?;
                    if actions & !(COPY | MOVE | 4) != 0 {
                        return Err(bad("Unknown native source actions"));
                    }
                    if let Some(o) = self.data.offers.get_mut(&id) {
                        o.source_actions = actions;
                    }
                }
                2 => {
                    let action = c.word()?;
                    if ![0, COPY, MOVE, 4].contains(&action) {
                        return Err(bad("Unknown native selected action"));
                    }
                    if let Some(o) = self.data.offers.get_mut(&id) {
                        o.action = action;
                    }
                }
                _ => return Err(bad("Unknown data offer event")),
            },
            Object::Source => {
                if !self
                    .data
                    .sources
                    .get(&id)
                    .is_some_and(|s| self.data.devices.get(&s.seat) == Some(&s.device))
                {
                    if op == 1 {
                        c.text()?;
                        drop(self.wire.take_fd()?);
                        c.end()?;
                    }
                    return Ok(());
                }
                match op {
                    0 => {
                        c.nullable_text()?;
                    }
                    1 => {
                        let mime = c.text()?;
                        let fd = self.wire.take_fd()?;
                        let payload = self
                            .data
                            .sources
                            .get(&id)
                            .and_then(|s| s.mime.get(&mime))
                            .cloned();
                        if let Some(bytes) = payload {
                            if self.data.writes.len() >= MAX_WRITES {
                                return Err(bad("Native data write queue exceeded"));
                            }
                            crate::x11::linux_uapi::nonblocking(fd.as_fd())?;
                            self.data.writes.push(PendingWrite {
                                source: id,
                                file: File::from(fd),
                                bytes,
                                at: 0,
                                deadline: Instant::now() + TRANSFER_WAIT,
                            });
                        }
                    }
                    2 => {
                        self.retire_source(id)?;
                        self.events
                            .push_back(Event::Data(DataEvent::SourceCancelled(id)));
                    }
                    3 => (),
                    4 => {
                        if self.data.sources.get(&id).is_some_and(|s| s.drag) {
                            self.events
                                .push_back(Event::Data(DataEvent::SourceFinished(id)));
                            self.retire_source(id)?;
                        }
                    }
                    5 => {
                        let action = c.word()?;
                        self.events
                            .push_back(Event::Data(DataEvent::SourceAction { source: id, action }));
                    }
                    _ => return Err(bad("Unknown data source event")),
                }
            }
        }
        c.end()
    }
}
