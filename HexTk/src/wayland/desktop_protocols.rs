//! Module: hex_toolkit.wayland.desktop_protocols
//! Purpose: Observe optional compositor toplevel/workspace protocols and fence action requests.
//! Created: 2026-12-11
//! Architecture: Wlr foreign-toplevel v3 and ext-workspace v1 publish atomic done snapshots.
//! Private connection/generation receipts reject retired handles. Requests never synthesize
//! geometry, workspace membership or successful policy decisions absent compositor observations.
use super::{
    Client, Event, Global, Object as BaseObject,
    input::InputReceipt,
    wire::{Cursor, bad, string},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    sync::atomic::{AtomicU64, Ordering},
};
const MAX_HANDLES: usize = 1024;
const MAX_RETIRED_HANDLES: usize = 4096;
const FIRST_SERVER_OBJECT: u32 = 0xff00_0000;
const TOP_STOP: u16 = 0;
const WORKSPACE_STOP: u16 = 1;
const MAX_DIMENSIONS: usize = 16;
const TOP_DESTROY: u16 = 7;
const TOP_ACTIVATE: u16 = 4;
const TOP_CLOSE: u16 = 5;
const WORKSPACE_DESTROY: u16 = 0;
const GROUP_DESTROY: u16 = 1;
const WORKSPACE_COMMIT: u16 = 0;
pub const WORKSPACE_ACTIVE: u32 = 1;
pub const WORKSPACE_URGENT: u32 = 2;
pub const WORKSPACE_HIDDEN: u32 = 4;
pub const CAN_ACTIVATE: u32 = 1;
pub const CAN_DEACTIVATE: u32 = 2;
pub const CAN_REMOVE: u32 = 4;
pub const CAN_ASSIGN: u32 = 8;
pub const CAN_CREATE: u32 = 1;
static CONNECTION: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandleReceipt {
    object: u32,
    generation: u64,
    connection: u64,
}

impl HandleReceipt {
    pub fn identity(&self) -> u32 {
        self.object
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Toplevel {
    pub receipt: HandleReceipt,
    pub title: String,
    pub app_id: String,
    pub outputs: BTreeSet<u32>,
    pub states: BTreeSet<u32>,
    pub parent: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Workspace {
    pub receipt: HandleReceipt,
    pub persistent_id: Option<String>,
    pub name: String,
    pub coordinates: Vec<u32>,
    pub state: u32,
    pub capabilities: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceGroup {
    pub receipt: HandleReceipt,
    pub outputs: BTreeSet<u32>,
    pub workspaces: BTreeSet<u32>,
    pub capabilities: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DesktopEvent {
    Toplevel(Toplevel),
    Closed(u32),
    Workspaces,
    Availability,
}

#[derive(Clone, Copy)]
pub enum ToplevelAction {
    Activate,
    Minimize,
    Restore,
    Close,
    Maximize,
    Unmaximize,
}

#[derive(Clone, Copy)]
pub enum WorkspaceAction {
    Activate,
    Deactivate,
    Remove,
}

#[derive(Clone, Copy)]
pub(super) enum Object {
    ToplevelManager,
    Toplevel,
    WorkspaceManager,
    Workspace,
    Group,
}

pub(super) struct State {
    ready: bool,
    connection: u64,
    generation: u64,
    retired: BTreeSet<u32>,
    toplevel_manager: Option<(u32, u32)>,
    workspace_manager: Option<(u32, u32)>,
    pending_tops: BTreeMap<u32, Toplevel>,
    tops: BTreeMap<u32, Toplevel>,
    pending_workspaces: BTreeMap<u32, Workspace>,
    workspaces: BTreeMap<u32, Workspace>,
    pending_groups: BTreeMap<u32, WorkspaceGroup>,
    groups: BTreeMap<u32, WorkspaceGroup>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            ready: false,
            connection: CONNECTION.fetch_add(1, Ordering::Relaxed),
            generation: 0,
            retired: BTreeSet::new(),
            toplevel_manager: None,
            workspace_manager: None,
            pending_tops: BTreeMap::new(),
            tops: BTreeMap::new(),
            pending_workspaces: BTreeMap::new(),
            workspaces: BTreeMap::new(),
            pending_groups: BTreeMap::new(),
            groups: BTreeMap::new(),
        }
    }
}

impl Client {
    pub fn toplevels_supported(&self) -> bool {
        self.alive && self.desktop.toplevel_manager.is_some()
    }

    pub fn workspaces_supported(&self) -> bool {
        self.alive && self.desktop.workspace_manager.is_some()
    }

    pub fn toplevels(&self) -> Vec<Toplevel> {
        self.desktop.tops.values().cloned().collect()
    }

    pub fn workspaces(&self) -> Vec<Workspace> {
        self.desktop.workspaces.values().cloned().collect()
    }

    pub fn workspace_groups(&self) -> Vec<WorkspaceGroup> {
        self.desktop.groups.values().cloned().collect()
    }

    pub fn toplevel_current(&self, r: &HandleReceipt) -> bool {
        self.toplevels_supported()
            && r.connection == self.desktop.connection
            && self
                .desktop
                .tops
                .get(&r.object)
                .is_some_and(|t| t.receipt == *r)
            && self.desktop.pending_tops.contains_key(&r.object)
    }

    pub fn workspace_current(&self, r: &HandleReceipt) -> bool {
        self.workspaces_supported()
            && r.connection == self.desktop.connection
            && self
                .desktop
                .workspaces
                .get(&r.object)
                .is_some_and(|w| w.receipt == *r)
            && self.desktop.pending_workspaces.contains_key(&r.object)
    }

    pub fn request_toplevel(
        &mut self,
        r: &HandleReceipt,
        action: ToplevelAction,
        input: Option<&InputReceipt>,
    ) -> io::Result<()> {
        if !self.toplevel_current(r) {
            return Err(bad("Toplevel observation is retired"));
        }
        let (op, args) = match action {
            ToplevelAction::Activate => {
                let input = input
                    .filter(|r| self.input_current(r))
                    .ok_or_else(|| bad("Window activation requires current seat input"))?;
                (TOP_ACTIVATE, vec![self.input_seat_object(input.seat())?])
            }
            ToplevelAction::Minimize => (2, vec![]),
            ToplevelAction::Restore => (3, vec![]),
            ToplevelAction::Close => (TOP_CLOSE, vec![]),
            ToplevelAction::Maximize => (0, vec![]),
            ToplevelAction::Unmaximize => (1, vec![]),
        };
        self.send(r.object, op, &args)
    }

    pub fn request_workspace(
        &mut self,
        r: &HandleReceipt,
        action: WorkspaceAction,
    ) -> io::Result<()> {
        if !self.workspace_current(r) {
            return Err(bad("Workspace observation is retired"));
        }
        let (cap, op) = match action {
            WorkspaceAction::Activate => (CAN_ACTIVATE, 1),
            WorkspaceAction::Deactivate => (CAN_DEACTIVATE, 2),
            WorkspaceAction::Remove => (CAN_REMOVE, 4),
        };
        // Both the published snapshot and newest staged policy must permit the request.
        if self.desktop.workspaces[&r.object].capabilities & cap == 0
            || self.desktop.pending_workspaces[&r.object].capabilities & cap == 0
        {
            return Err(bad("Compositor disables this workspace action"));
        }
        self.send(r.object, op, &[])?;
        self.send(
            self.desktop
                .workspace_manager
                .ok_or_else(|| bad("Workspace manager retired"))?
                .1,
            WORKSPACE_COMMIT,
            &[],
        )
    }

    pub fn create_workspace(&mut self, r: &HandleReceipt, name: &str) -> io::Result<()> {
        let valid = self.workspaces_supported()
            && r.connection == self.desktop.connection
            && self
                .desktop
                .groups
                .get(&r.object)
                .is_some_and(|g| g.receipt == *r && g.capabilities & CAN_CREATE != 0)
            && self
                .desktop
                .pending_groups
                .get(&r.object)
                .is_some_and(|g| g.capabilities & CAN_CREATE != 0);
        if !valid || name.is_empty() {
            return Err(bad("Workspace group creation is unavailable"));
        }
        self.wire.send(r.object, 0, &string(name)?, None)?;
        self.send(
            self.desktop
                .workspace_manager
                .ok_or_else(|| bad("Workspace manager retired"))?
                .1,
            WORKSPACE_COMMIT,
            &[],
        )
    }

    pub fn assign_workspace(&mut self, r: &HandleReceipt, group: &HandleReceipt) -> io::Result<()> {
        if !self.workspace_current(r)
            || self.desktop.workspaces[&r.object].capabilities & CAN_ASSIGN == 0
            || self.desktop.pending_workspaces[&r.object].capabilities & CAN_ASSIGN == 0
            || group.connection != self.desktop.connection
            || !self
                .desktop
                .groups
                .get(&group.object)
                .is_some_and(|g| g.receipt == *group)
            || !self.desktop.pending_groups.contains_key(&group.object)
        {
            return Err(bad("Workspace assignment is unavailable"));
        }
        self.send(r.object, 3, &[group.object])?;
        self.send(
            self.desktop
                .workspace_manager
                .ok_or_else(|| bad("Workspace manager retired"))?
                .1,
            WORKSPACE_COMMIT,
            &[],
        )
    }

    pub(super) fn init_desktop(&mut self) -> io::Result<()> {
        self.desktop.ready = true;
        for g in self.globals.values().cloned().collect::<Vec<_>>() {
            self.desktop_global_added(&g)?;
        }
        Ok(())
    }

    pub(super) fn desktop_global_added(&mut self, g: &Global) -> io::Result<()> {
        if !self.desktop.ready {
            return Ok(());
        }
        match g.interface.as_str() {
            "zwlr_foreign_toplevel_manager_v1"
                if self.desktop.toplevel_manager.is_none() && g.version >= 3 =>
            {
                let id = self.bind(g, 3, BaseObject::Desktop(Object::ToplevelManager))?;
                self.desktop.toplevel_manager = Some((g.name, id));
            }
            "ext_workspace_manager_v1"
                if self.desktop.workspace_manager.is_none() && g.version >= 1 =>
            {
                let id = self.bind(g, 1, BaseObject::Desktop(Object::WorkspaceManager))?;
                self.desktop.workspace_manager = Some((g.name, id));
            }
            _ => (),
        }
        Ok(())
    }

    pub(super) fn desktop_global_removed(&mut self, name: u32) -> io::Result<()> {
        if self.desktop.toplevel_manager.is_some_and(|m| m.0 == name) {
            self.retire_toplevel_manager(true)?;
        }
        if self.desktop.workspace_manager.is_some_and(|m| m.0 == name) {
            self.retire_workspace_manager(true)?;
        }
        Ok(())
    }

    fn retire_toplevel_manager(&mut self, stop: bool) -> io::Result<()> {
        if let Some((_, manager)) = self.desktop.toplevel_manager.take() {
            if stop {
                self.send(manager, TOP_STOP, &[])?;
            }
        }
        for id in self
            .desktop
            .pending_tops
            .keys()
            .copied()
            .collect::<Vec<_>>()
        {
            self.destroy_desktop_handle(id, TOP_DESTROY)?;
        }
        self.desktop.pending_tops.clear();
        for id in std::mem::take(&mut self.desktop.tops).keys() {
            self.events
                .push_back(Event::Desktop(DesktopEvent::Closed(*id)));
        }
        self.events
            .push_back(Event::Desktop(DesktopEvent::Availability));
        Ok(())
    }

    fn retire_workspace_manager(&mut self, stop: bool) -> io::Result<()> {
        if let Some((_, manager)) = self.desktop.workspace_manager.take() {
            if stop {
                self.send(manager, WORKSPACE_STOP, &[])?;
            }
        }
        for id in self
            .desktop
            .pending_workspaces
            .keys()
            .copied()
            .collect::<Vec<_>>()
        {
            self.destroy_desktop_handle(id, WORKSPACE_DESTROY)?;
        }
        for id in self
            .desktop
            .pending_groups
            .keys()
            .copied()
            .collect::<Vec<_>>()
        {
            self.destroy_desktop_handle(id, GROUP_DESTROY)?;
        }
        self.desktop.pending_workspaces.clear();
        self.desktop.pending_groups.clear();
        self.desktop.workspaces.clear();
        self.desktop.groups.clear();
        self.events
            .push_back(Event::Desktop(DesktopEvent::Availability));
        Ok(())
    }

    // Locally destroyed proxies may have already queued events. Keep bounded inert dispatch
    // until a terminal event or server ID reuse; terminal events permit immediate removal.
    fn destroy_desktop_handle(&mut self, id: u32, opcode: u16) -> io::Result<()> {
        if !self.desktop.retired.contains(&id) {
            if self.desktop.retired.len() >= MAX_RETIRED_HANDLES {
                return Err(bad("Retired desktop proxy budget exhausted"));
            }
            self.send(id, opcode, &[])?;
            self.desktop.retired.insert(id);
        }
        Ok(())
    }

    fn finish_desktop_handle(&mut self, id: u32, opcode: u16) -> io::Result<()> {
        if !self.desktop.retired.remove(&id) {
            self.send(id, opcode, &[])?;
        }
        self.objects.remove(&id);
        Ok(())
    }

    fn desktop_handle(&mut self, id: u32, kind: Object) -> io::Result<HandleReceipt> {
        if id < FIRST_SERVER_OBJECT
            || (self.objects.contains_key(&id) && !self.desktop.retired.contains(&id))
            || self.desktop.pending_tops.len()
                + self.desktop.pending_workspaces.len()
                + self.desktop.pending_groups.len()
                >= MAX_HANDLES
        {
            return Err(bad("Invalid compositor handle identity/budget"));
        }
        self.desktop.generation = self
            .desktop
            .generation
            .checked_add(1)
            .ok_or_else(|| bad("Desktop generation exhausted"))?;
        self.desktop.retired.remove(&id);
        self.objects.insert(id, BaseObject::Desktop(kind));
        Ok(HandleReceipt {
            object: id,
            generation: self.desktop.generation,
            connection: self.desktop.connection,
        })
    }

    fn observed_output(&self, id: u32) -> Option<u32> {
        self.output_objects
            .iter()
            .find_map(|(name, object)| (*object == id).then_some(*name))
    }

    pub(super) fn desktop_event(&mut self, id: u32, op: u16, bytes: &[u8]) -> io::Result<()> {
        let BaseObject::Desktop(kind) = *self
            .objects
            .get(&id)
            .ok_or_else(|| bad("Unknown desktop protocol object"))?
        else {
            return Err(bad("Wrong desktop object"));
        };
        let mut c = Cursor::new(bytes);
        match kind {
            Object::ToplevelManager => match op {
                0 => {
                    let object = c.word()?;
                    if self.desktop.toplevel_manager.is_some_and(|m| m.1 == id) {
                        let receipt = self.desktop_handle(object, Object::Toplevel)?;
                        self.desktop.pending_tops.insert(
                            object,
                            Toplevel {
                                receipt,
                                title: String::new(),
                                app_id: String::new(),
                                outputs: BTreeSet::new(),
                                states: BTreeSet::new(),
                                parent: None,
                            },
                        );
                    } else {
                        self.desktop_handle(object, Object::Toplevel)?;
                        self.destroy_desktop_handle(object, TOP_DESTROY)?;
                    }
                }
                1 => {
                    if self.desktop.toplevel_manager.is_some_and(|m| m.1 == id) {
                        self.retire_toplevel_manager(false)?;
                    }
                }
                _ => return Err(bad("Unknown toplevel manager event")),
            },
            Object::Toplevel => match op {
                0 | 1 => {
                    let text = c.text()?;
                    if let Some(t) = self.desktop.pending_tops.get_mut(&id) {
                        if op == 0 {
                            t.title = text;
                        } else {
                            t.app_id = text;
                        }
                    }
                }
                2 | 3 => {
                    let output = self.observed_output(c.word()?);
                    if let (Some(t), Some(output)) =
                        (self.desktop.pending_tops.get_mut(&id), output)
                    {
                        if op == 2 {
                            t.outputs.insert(output);
                        } else {
                            t.outputs.remove(&output);
                        }
                    }
                }
                4 => {
                    let states = array_words(&mut c, MAX_DIMENSIONS)?;
                    if let Some(t) = self.desktop.pending_tops.get_mut(&id) {
                        t.states = states.into_iter().collect();
                    }
                }
                5 => {
                    if let Some(t) = self.desktop.pending_tops.get(&id).cloned() {
                        self.desktop.tops.insert(id, t.clone());
                        self.events
                            .push_back(Event::Desktop(DesktopEvent::Toplevel(t)));
                    }
                }
                6 => {
                    self.desktop.pending_tops.remove(&id);
                    self.desktop.tops.remove(&id);
                    self.finish_desktop_handle(id, TOP_DESTROY)?;
                    self.events
                        .push_back(Event::Desktop(DesktopEvent::Closed(id)));
                }
                7 => {
                    let parent = c.word()?;
                    if let Some(t) = self.desktop.pending_tops.get_mut(&id) {
                        t.parent = (parent != 0).then_some(parent);
                    }
                }
                _ => return Err(bad("Unknown toplevel event")),
            },
            Object::WorkspaceManager => match op {
                0 => {
                    let object = c.word()?;
                    if self.desktop.workspace_manager.is_some_and(|m| m.1 == id) {
                        let receipt = self.desktop_handle(object, Object::Group)?;
                        self.desktop.pending_groups.insert(
                            object,
                            WorkspaceGroup {
                                receipt,
                                outputs: BTreeSet::new(),
                                workspaces: BTreeSet::new(),
                                capabilities: 0,
                            },
                        );
                    } else {
                        self.desktop_handle(object, Object::Group)?;
                        self.destroy_desktop_handle(object, GROUP_DESTROY)?;
                    }
                }
                1 => {
                    let object = c.word()?;
                    if self.desktop.workspace_manager.is_some_and(|m| m.1 == id) {
                        let receipt = self.desktop_handle(object, Object::Workspace)?;
                        self.desktop.pending_workspaces.insert(
                            object,
                            Workspace {
                                receipt,
                                persistent_id: None,
                                name: String::new(),
                                coordinates: vec![],
                                state: 0,
                                capabilities: 0,
                            },
                        );
                    } else {
                        self.desktop_handle(object, Object::Workspace)?;
                        self.destroy_desktop_handle(object, WORKSPACE_DESTROY)?;
                    }
                }
                2 if self.desktop.workspace_manager.is_some_and(|m| m.1 == id) => {
                    self.desktop.workspaces = self.desktop.pending_workspaces.clone();
                    self.desktop.groups = self.desktop.pending_groups.clone();
                    self.events
                        .push_back(Event::Desktop(DesktopEvent::Workspaces));
                }
                2 => (),
                3 => {
                    if self.desktop.workspace_manager.is_some_and(|m| m.1 == id) {
                        self.retire_workspace_manager(false)?;
                    }
                }
                _ => return Err(bad("Unknown workspace manager event")),
            },
            Object::Group => match op {
                0 => {
                    let caps = c.word()?;
                    if let Some(g) = self.desktop.pending_groups.get_mut(&id) {
                        g.capabilities = caps;
                    }
                }
                1 | 2 => {
                    let output = self.observed_output(c.word()?);
                    if let (Some(g), Some(output)) =
                        (self.desktop.pending_groups.get_mut(&id), output)
                    {
                        if op == 1 {
                            g.outputs.insert(output);
                        } else {
                            g.outputs.remove(&output);
                        }
                    }
                }
                3 | 4 => {
                    let workspace = c.word()?;
                    if let Some(g) = self.desktop.pending_groups.get_mut(&id) {
                        if op == 3 {
                            g.workspaces.insert(workspace);
                        } else {
                            g.workspaces.remove(&workspace);
                        }
                    }
                }
                5 => {
                    self.desktop.pending_groups.remove(&id);
                    self.finish_desktop_handle(id, GROUP_DESTROY)?;
                }
                _ => return Err(bad("Unknown workspace group event")),
            },
            Object::Workspace => match op {
                0 | 1 => {
                    let value = c.text()?;
                    if let Some(w) = self.desktop.pending_workspaces.get_mut(&id) {
                        if op == 0 {
                            if w.persistent_id.is_some() {
                                return Err(bad("Workspace persistent identity changed"));
                            }
                            w.persistent_id = Some(value);
                        } else {
                            w.name = value;
                        }
                    }
                }
                2 => {
                    let coords = array_words(&mut c, MAX_DIMENSIONS)?;
                    if let Some(w) = self.desktop.pending_workspaces.get_mut(&id) {
                        w.coordinates = coords;
                    }
                }
                3 | 4 => {
                    let bits = c.word()?;
                    if let Some(w) = self.desktop.pending_workspaces.get_mut(&id) {
                        if op == 3 {
                            w.state = bits;
                        } else {
                            w.capabilities = bits;
                        }
                    }
                }
                5 => {
                    self.desktop.pending_workspaces.remove(&id);
                    self.finish_desktop_handle(id, WORKSPACE_DESTROY)?;
                }
                _ => return Err(bad("Unknown workspace event")),
            },
        }
        c.end()
    }
}

fn array_words(c: &mut Cursor<'_>, limit: usize) -> io::Result<Vec<u32>> {
    let bytes = c.array()?;
    if bytes.len() % 4 != 0 || bytes.len() / 4 > limit {
        return Err(bad("Compositor state array exceeds bounds"));
    }
    bytes
        .chunks_exact(4)
        .map(|b| Ok(u32::from_ne_bytes(b.try_into().map_err(bad)?)))
        .collect()
}
