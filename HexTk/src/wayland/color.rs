//! Module: hex_toolkit.wayland.color
//! Purpose: Declare working sRGB surfaces and observe compositor-owned output color epochs.
//! Created: 2026-12-11
//! Architecture: Optional color-management-v1 is negotiated before typed declarations. Opaque
//! output descriptions are observed, never used as client output transforms. Generation receipts
//! fence commits; absent/failed descriptions remain explicit compositor-default compatibility.
use super::{
    Client, Configure, Event, Object as ClientObject,
    wire::{Cursor, bad},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT_CONNECTION: AtomicU64 = AtomicU64::new(1);

const PROTOCOL: &str = "wp_color_manager_v1";
const COLOR_VERSION: u32 = 1;
const MAX_ADVERTISEMENTS: usize = 128;
const DESTROY: u16 = 0;
const GET_OUTPUT: u16 = 1;
const GET_SURFACE: u16 = 2;
const CREATE_PARAMETERS: u16 = 5;
const CREATE_DESCRIPTION: u16 = 0;
const SET_TRANSFER_FUNCTION: u16 = 1;
const SET_PRIMARIES: u16 = 3;
const SET_DESCRIPTION: u16 = 1;
const GET_DESCRIPTION: u16 = 1;
const PARAMETRIC_FEATURE: u32 = 1;
const SRGB_PRIMARIES: u32 = 1;
const SRGB_TRANSFER: u32 = 9;
const RELATIVE_INTENT: u32 = 1;
const EVENT_INTENT: u16 = 0;
const EVENT_FEATURE: u16 = 1;
const EVENT_TRANSFER: u16 = 2;
const EVENT_PRIMARIES: u16 = 3;
const EVENT_MANAGER_DONE: u16 = 4;
const EVENT_DESCRIPTION_FAILED: u16 = 0;
const EVENT_DESCRIPTION_READY: u16 = 1;
const EVENT_OUTPUT_CHANGED: u16 = 0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoding {
    CompositorDefault,
    ExplicitSrgb,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputColorStatus {
    pub output: u32,
    pub generation: u64,
    pub identity: Option<u32>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColorStatus {
    pub active: bool,
    pub protocol: bool,
    pub capabilities_complete: bool,
    pub encoding: Encoding,
    pub generation: u64,
    pub pending: bool,
    pub error: Option<String>,
    pub outputs: Vec<OutputColorStatus>,
}

impl ColorStatus {
    pub fn unified_available(&self) -> bool {
        self.active
            && self.protocol
            && self.encoding == Encoding::ExplicitSrgb
            && !self.pending
            && !self.outputs.is_empty()
            && self
                .outputs
                .iter()
                .all(|o| o.identity.is_some() && o.error.is_none())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColorReceipt {
    connection: u64,
    pub surface: u32,
    pub output: u32,
    pub surface_generation: u64,
    pub color_generation: u64,
    pub output_generation: u64,
    pub encoding: Encoding,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ColorEvent {
    WorkingDescription { generation: u64 },
    OutputDescription { output: u32, generation: u64 },
}

#[derive(Clone, Copy)]
pub(super) enum Object {
    Manager,
    Output(u32),
    WorkingDescription,
    OutputDescription { output: u32, generation: u64 },
}

#[derive(Default)]
pub(super) struct State {
    connection: u64,
    manager: Option<u32>,
    done: bool,
    features: BTreeSet<u32>,
    transfers: BTreeSet<u32>,
    primaries: BTreeSet<u32>,
    intents: BTreeSet<u32>,
    description: Option<u32>,
    ready: bool,
    pending: bool,
    error: Option<String>,
    generation: u64,
    outputs: BTreeMap<u32, OutputState>,
    surfaces: BTreeMap<u32, u32>,
}

struct OutputState {
    object: u32,
    description: Option<u32>,
    status: OutputColorStatus,
}

impl Client {
    pub(super) fn init_color(&mut self) -> io::Result<()> {
        self.color.connection = NEXT_CONNECTION.fetch_add(1, Ordering::Relaxed);
        self.color.manager = self.bind_optional(PROTOCOL, COLOR_VERSION, COLOR_VERSION)?;
        if let Some(manager) = self.color.manager {
            self.objects
                .insert(manager, ClientObject::Color(Object::Manager));
        }
        Ok(())
    }

    pub fn color_status(&self) -> ColorStatus {
        ColorStatus {
            active: self.alive,
            protocol: self.color.manager.is_some(),
            capabilities_complete: self.color.manager.is_none() || self.color.done,
            encoding: if self.color.ready {
                Encoding::ExplicitSrgb
            } else {
                Encoding::CompositorDefault
            },
            generation: self.color.generation,
            pending: self.color.pending,
            error: self.color.error.clone(),
            outputs: self
                .color
                .outputs
                .values()
                .map(|s| s.status.clone())
                .collect(),
        }
    }

    pub fn color_receipt(&self, ticket: &Configure) -> io::Result<ColorReceipt> {
        if !self.is_current(ticket) {
            return Err(bad("Color declaration belongs to a retired surface"));
        }
        Ok(ColorReceipt {
            connection: self.color.connection,
            surface: ticket.surface,
            output: ticket.output,
            surface_generation: ticket.generation,
            color_generation: self.color.generation,
            output_generation: self
                .color
                .outputs
                .get(&ticket.output)
                .map_or(0, |o| o.status.generation),
            encoding: if self.color.ready {
                Encoding::ExplicitSrgb
            } else {
                Encoding::CompositorDefault
            },
        })
    }

    pub fn present_color(
        &mut self,
        ticket: &Configure,
        receipt: &ColorReceipt,
        pixels: &[u32],
    ) -> io::Result<()> {
        if &self.color_receipt(ticket)? != receipt {
            return Err(bad(
                "Working/output color generation changed before presentation",
            ));
        }
        self.present(ticket, pixels)
    }

    pub(super) fn prepare_surface_color(&mut self, ticket: &Configure) -> io::Result<()> {
        let Some(manager) = self.color.manager else {
            return Ok(());
        };
        if !self.color.done || self.color.pending {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "Working color description is not ready",
            ));
        }
        if !self.color.ready {
            return Ok(());
        }
        let description = self
            .color
            .description
            .ok_or_else(|| bad("Ready working description is missing"))?;
        let surface = if let Some(id) = self.color.surfaces.get(&ticket.surface) {
            *id
        } else {
            let id = self.id(ClientObject::Other)?;
            self.send(manager, GET_SURFACE, &[id, ticket.surface])?;
            self.color.surfaces.insert(ticket.surface, id);
            id
        };
        self.send(surface, SET_DESCRIPTION, &[description, RELATIVE_INTENT])
    }

    pub(super) fn retire_surface_color(&mut self, surface: u32) -> io::Result<()> {
        if let Some(id) = self.color.surfaces.remove(&surface) {
            self.send(id, DESTROY, &[])?;
        }
        Ok(())
    }

    pub(super) fn color_output_added(&mut self, output: u32) -> io::Result<()> {
        let Some(manager) = self.color.manager else {
            return Ok(());
        };
        let id = self.id(ClientObject::Color(Object::Output(output)))?;
        let wl_output = *self
            .output_objects
            .get(&output)
            .ok_or_else(|| bad("Color output has no native identity"))?;
        self.send(manager, GET_OUTPUT, &[id, wl_output])?;
        self.color.outputs.insert(
            output,
            OutputState {
                object: id,
                description: None,
                status: OutputColorStatus {
                    output,
                    generation: 0,
                    identity: None,
                    error: None,
                },
            },
        );
        self.query_output_color(output)
    }

    pub(super) fn color_output_removed(&mut self, output: u32) -> io::Result<()> {
        if let Some(state) = self.color.outputs.remove(&output) {
            if let Some(description) = state.description {
                self.send(description, DESTROY, &[])?;
            }
            self.send(state.object, DESTROY, &[])?;
        }
        Ok(())
    }

    fn query_output_color(&mut self, output: u32) -> io::Result<()> {
        let Some(state) = self.color.outputs.get_mut(&output) else {
            return Ok(());
        };
        state.status.generation = state
            .status
            .generation
            .checked_add(1)
            .ok_or_else(|| bad("Output color generation exhausted"))?;
        state.status.identity = None;
        state.status.error = None;
        let generation = state.status.generation;
        let object = state.object;
        let previous = state.description.take();
        if let Some(id) = previous {
            self.send(id, DESTROY, &[])?;
        }
        let id = self.id(ClientObject::Color(Object::OutputDescription {
            output,
            generation,
        }))?;
        self.send(object, GET_DESCRIPTION, &[id])?;
        if let Some(state) = self.color.outputs.get_mut(&output) {
            state.description = Some(id);
        }
        self.events
            .push_back(Event::Color(ColorEvent::OutputDescription {
                output,
                generation,
            }));
        Ok(())
    }

    fn prepare_working_description(&mut self) -> io::Result<()> {
        let manager = self
            .color
            .manager
            .ok_or_else(|| bad("Color manager missing"))?;
        if !(self.color.features.contains(&PARAMETRIC_FEATURE)
            && self.color.transfers.contains(&SRGB_TRANSFER)
            && self.color.primaries.contains(&SRGB_PRIMARIES)
            && self.color.intents.contains(&RELATIVE_INTENT))
        {
            self.color.error = Some("Compositor did not admit the working sRGB/relative contract; default handling remains unqualified".into());
            self.working_color_changed()?;
            return Ok(());
        }
        let creator = self.id(ClientObject::Other)?;
        self.send(manager, CREATE_PARAMETERS, &[creator])?;
        self.send(creator, SET_TRANSFER_FUNCTION, &[SRGB_TRANSFER])?;
        self.send(creator, SET_PRIMARIES, &[SRGB_PRIMARIES])?;
        let description = self.id(ClientObject::Color(Object::WorkingDescription))?;
        self.send(creator, CREATE_DESCRIPTION, &[description])?;
        self.color.description = Some(description);
        self.color.pending = true;
        Ok(())
    }

    fn working_color_changed(&mut self) -> io::Result<()> {
        self.color.generation = self
            .color
            .generation
            .checked_add(1)
            .ok_or_else(|| bad("Working color generation exhausted"))?;
        self.events
            .push_back(Event::Color(ColorEvent::WorkingDescription {
                generation: self.color.generation,
            }));
        Ok(())
    }

    pub(super) fn color_event(&mut self, id: u32, opcode: u16, bytes: &[u8]) -> io::Result<()> {
        let mut cursor = Cursor::new(bytes);
        let ClientObject::Color(object) = *self
            .objects
            .get(&id)
            .ok_or_else(|| bad("Unknown color protocol object"))?
        else {
            return Err(bad("Event is not a color protocol object"));
        };
        match object {
            Object::Manager => {
                let values = match opcode {
                    EVENT_INTENT => Some(&mut self.color.intents),
                    EVENT_FEATURE => Some(&mut self.color.features),
                    EVENT_TRANSFER => Some(&mut self.color.transfers),
                    EVENT_PRIMARIES => Some(&mut self.color.primaries),
                    EVENT_MANAGER_DONE => None,
                    _ => return Err(bad("Unknown color-manager event")),
                };
                if let Some(values) = values {
                    if self.color.done || values.len() >= MAX_ADVERTISEMENTS {
                        return Err(bad("Invalid color capability advertisement"));
                    }
                    values.insert(cursor.word()?);
                } else {
                    if self.color.done {
                        return Err(bad("Duplicate color-manager admission barrier"));
                    }
                    self.color.done = true;
                    cursor.end()?;
                    return self.prepare_working_description();
                }
            }
            Object::Output(output) => {
                if opcode != EVENT_OUTPUT_CHANGED {
                    return Err(bad("Unknown output color event"));
                }
                cursor.end()?;
                return self.query_output_color(output);
            }
            Object::WorkingDescription => {
                if self.color.description != Some(id) {
                    return Ok(());
                }
                match opcode {
                    EVENT_DESCRIPTION_READY => {
                        cursor.word()?;
                        self.color.ready = true;
                        self.color.pending = false;
                        self.color.error = None;
                    }
                    EVENT_DESCRIPTION_FAILED => {
                        let cause = cursor.word()?;
                        let message = cursor.text()?;
                        self.color.ready = false;
                        self.color.pending = false;
                        self.color.error =
                            Some(format!("Working description rejected ({cause}): {message}"));
                    }
                    _ => return Err(bad("Unknown working image-description event")),
                }
                self.working_color_changed()?;
            }
            Object::OutputDescription { output, generation } => {
                let Some(state) = self.color.outputs.get_mut(&output) else {
                    return Ok(());
                };
                if state.status.generation != generation || state.description != Some(id) {
                    return Ok(());
                }
                match opcode {
                    EVENT_DESCRIPTION_READY => state.status.identity = Some(cursor.word()?),
                    EVENT_DESCRIPTION_FAILED => {
                        let cause = cursor.word()?;
                        let message = cursor.text()?;
                        state.status.error = Some(format!(
                            "Output description unavailable ({cause}): {message}"
                        ));
                    }
                    _ => return Err(bad("Unknown output image-description event")),
                }
                self.events
                    .push_back(Event::Color(ColorEvent::OutputDescription {
                        output,
                        generation,
                    }));
            }
        }
        cursor.end()
    }
}
