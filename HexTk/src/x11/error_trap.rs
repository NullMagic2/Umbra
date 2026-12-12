//! Module: hex_toolkit.x11.error_trap
//! Purpose: Own nested native error intervals on one connection.
//! Created: 2026-10-28
//! Architecture: The canonical connection ingress records real server errors;
//! serialized worker commands open/close intervals shared with display-manager
//! frames. Checked pops await ordering, ignored pops retain their interval until
//! processed. No process-global Xlib handler, host query or fatal exit is installed.

use super::{X11Connection, X11Error, X11RequestError, X11ServerMessage};
use crate::identity::OwnerId;
use std::sync::{Arc, Mutex, Weak};

const WIRE_SEQUENCE_MODULUS: u64 = u16::MAX as u64 + 1;
const WIRE_SEQUENCE_MASK: u64 = u16::MAX as u64;
// Errors carry only a 16-bit serial, so an open interval must not span a full wrap.
const MAX_TRAPPED_REQUESTS: u64 = WIRE_SEQUENCE_MODULUS - 2;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct X11ErrorTrapSnapshot {
    pub start_sequence: Option<u64>,
    pub end_sequence: Option<u64>,
    pub error_code: u8,
    pub last_error: Option<X11RequestError>,
    pub active: bool,
    pub processed: bool,
}

struct TrapShared {
    connection: Mutex<Option<OwnerId>>,
    snapshot: Mutex<X11ErrorTrapSnapshot>,
}

/// One-use interval; a running or detached command keeps its state after the requesting
/// future is cancelled. Trapping never exits the process or fabricates native success.
#[derive(Clone)]
pub struct X11ErrorTrapStatus(Arc<TrapShared>);

impl std::fmt::Debug for X11ErrorTrapStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("X11ErrorTrapStatus")
            .field(&self.snapshot())
            .finish()
    }
}

impl Default for X11ErrorTrapStatus {
    fn default() -> Self {
        Self::new()
    }
}

impl X11ErrorTrapStatus {
    pub fn new() -> Self {
        Self(Arc::new(TrapShared {
            connection: Mutex::new(None),
            snapshot: Mutex::new(X11ErrorTrapSnapshot::default()),
        }))
    }

    pub fn snapshot(&self) -> X11ErrorTrapSnapshot {
        *self
            .0
            .snapshot
            .lock()
            .expect("error trap snapshot poisoned")
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11ErrorTrapAction {
    Push,
    Pop,
    PopIgnored,
}

pub(super) struct TrapRecord {
    shared: Weak<TrapShared>,
    snapshot: X11ErrorTrapSnapshot,
}

impl TrapRecord {
    fn publish(&self) {
        if let Some(shared) = self.shared.upgrade() {
            *shared
                .snapshot
                .lock()
                .expect("error trap snapshot poisoned") = self.snapshot;
        }
    }

    fn is(&self, status: &X11ErrorTrapStatus) -> bool {
        Weak::as_ptr(&self.shared) == Arc::as_ptr(&status.0)
    }
}

impl X11Connection {
    pub(super) fn trap_request_budget(&self, sequence: u64) -> Result<(), X11Error> {
        let budget = MAX_TRAPPED_REQUESTS + u64::from(self.error_trap_barrier);
        if !self.error_traps.is_empty()
            && sequence.saturating_sub(self.error_trap_processed) > budget
        {
            return Err(X11Error::Limit(
                "error trap outstanding requests; pop or synchronize",
            ));
        }
        Ok(())
    }

    /// Close intervals whose status was dropped without a pop.
    fn retire_abandoned_error_traps(&mut self) {
        let end = self.sequence + 1;
        for trap in &mut self.error_traps {
            if trap.snapshot.active && trap.shared.strong_count() == 0 {
                trap.snapshot.active = false;
                trap.snapshot.end_sequence = Some(end);
            }
        }
        self.prune_error_traps();
    }

    fn prune_error_traps(&mut self) {
        let processed = self.error_trap_processed;
        self.error_traps.retain_mut(|trap| {
            let done = trap
                .snapshot
                .end_sequence
                .is_some_and(|end| end.saturating_sub(1) <= processed);
            if done {
                trap.snapshot.processed = true;
                trap.publish();
            }
            !done
        });
    }

    pub(super) fn observe_error_traps(&mut self, message: &X11ServerMessage) {
        let wire = match message {
            X11ServerMessage::Reply(reply) => reply.sequence,
            // Before the initial ordering barrier, old raw errors have no serial anchor.
            X11ServerMessage::Error(_) if self.error_traps.is_empty() => return,
            X11ServerMessage::Error(error) => error.sequence,
            // Event serials can be stale and KeymapNotify has none; only a reply/error
            // certifies processed progress.
            X11ServerMessage::Event(_) => return,
        };
        // Push performs a real barrier and send bounds the unprocessed span below the modulus.
        let mut sequence = (self.sequence & !WIRE_SEQUENCE_MASK) | u64::from(wire);
        if sequence > self.sequence {
            let Some(previous) = sequence.checked_sub(WIRE_SEQUENCE_MODULUS) else {
                return;
            };
            sequence = previous;
        }
        self.error_trap_processed = self.error_trap_processed.max(sequence);
        if let X11ServerMessage::Error(error) = message {
            if let Some(trap) = self.error_traps.iter_mut().rev().find(|trap| {
                trap.snapshot
                    .start_sequence
                    .is_some_and(|start| start <= sequence)
                    && trap.snapshot.end_sequence.is_none_or(|end| sequence < end)
            }) {
                trap.snapshot.error_code = error.code;
                trap.snapshot.last_error = Some(*error);
                trap.publish();
            }
        }
        self.prune_error_traps();
    }

    // Synchronize until every issued request is processed, so trapped serials are anchored.
    fn drain_error_trap_barriers(&mut self) -> Result<(), X11Error> {
        while self.error_trap_processed < self.sequence {
            let barrier = self.synchronize()?;
            self.error_trap_processed = self.error_trap_processed.max(barrier.request.sequence);
            self.prune_error_traps();
        }
        Ok(())
    }

    /// Push opens an interval after a barrier; Pop waits for processing and returns the last
    /// trapped error code (zero for none); PopIgnored closes without waiting.
    pub fn error_trap(
        &mut self,
        status: &X11ErrorTrapStatus,
        action: X11ErrorTrapAction,
    ) -> Result<u8, X11Error> {
        {
            let mut connection = status
                .0
                .connection
                .lock()
                .expect("error trap owner poisoned");
            if connection.is_some_and(|owner| owner != self.owner) {
                return Err(X11Error::Invalid("foreign error trap"));
            }
            *connection = Some(self.owner);
        }
        if self.is_closed() {
            return Err(X11Error::Closed);
        }
        self.retire_abandoned_error_traps();
        let before = status.snapshot();
        if action == X11ErrorTrapAction::Push {
            if before.start_sequence.is_some() {
                return Err(X11Error::Invalid("error trap already pushed"));
            }
            self.drain_error_trap_barriers()?;
            let record = TrapRecord {
                shared: Arc::downgrade(&status.0),
                snapshot: X11ErrorTrapSnapshot {
                    start_sequence: Some(self.sequence + 1),
                    active: true,
                    ..X11ErrorTrapSnapshot::default()
                },
            };
            record.publish();
            self.error_traps.push(record);
            return Ok(0);
        }
        let last = self
            .error_traps
            .iter()
            .rposition(|trap| trap.snapshot.active);
        match last {
            Some(index) if self.error_traps[index].is(status) => {}
            _ if before.start_sequence.is_none() => return Ok(0),
            Some(_) => return Err(X11Error::Invalid("error trap pop order")),
            None => return Err(X11Error::Invalid("error trap not active")),
        }
        if action == X11ErrorTrapAction::Pop {
            self.drain_error_trap_barriers()?;
        }
        let end = self.sequence + 1;
        let index = self
            .error_traps
            .iter()
            .rposition(|trap| trap.snapshot.active)
            .filter(|index| self.error_traps[*index].is(status))
            .ok_or(X11Error::Invalid("error trap pop order changed"))?;
        let trap = &mut self.error_traps[index];
        trap.snapshot.end_sequence = Some(end);
        trap.snapshot.active = false;
        let code = trap.snapshot.error_code;
        trap.publish();
        self.prune_error_traps();
        Ok(if action == X11ErrorTrapAction::Pop {
            code
        } else {
            0
        })
    }
}
