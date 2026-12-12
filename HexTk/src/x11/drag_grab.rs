//! Module: hex_toolkit.x11.drag_grab
//! Purpose: Own original-core managed drag grabs and qualified session retirement.
//! Created: 2026-10-28
//! Architecture: One connection-owned session acquires real pointer/keyboard and
//! root passive-key interests in a serialized worker operation. Its lease is retired
//! through the worker's mandatory cleanup queue. Later core grabs supersede only
//! their channel, so old cleanup cannot ungrab new ownership.
//! Wire: X.Org core GrabPointer/GrabKeyboard/GrabKey/UngrabKey protocol. Source
//! policies: GTK3.24.52 gdkdnd-x11.c2670-2838, LGPL-2.0-or-later; no retained C.

use super::input::{InputGrabContext, X11InputDetails, X11InputGrabEvents, X11InputGrabRequest};
use super::{
    OwnerId, WORD_BYTES, X11Connection, X11CoreGrabObservation, X11CoreGrabStatus,
    X11DesktopOperation, X11DesktopResult, X11Error, X11FocusTime, X11PeerWindow, X11Request,
    X11Window, put_u16, put_u32, request,
};
use std::sync::Arc;

/// Size of GTK's managed drag key table (gdkdnd-x11.c grab_keys).
pub const MAX_X11_DRAG_KEYS: usize = 21;
const GRAB_KEY_OPCODE: u8 = 33;
const UNGRAB_KEY_OPCODE: u8 = 34;
const GRAB_KEY_BYTES: usize = WORD_BYTES * 4;
const UNGRAB_KEY_BYTES: usize = WORD_BYTES * 3;
const KEY_MODE_ASYNC: u8 = 1;
const CORE_MODIFIER_MASK: u16 = u8::MAX as u16;
pub(super) const CORE_DRAG_POINTER_EVENTS: u16 = (1 << 3) | (1 << 6);
/// The XI2 counterpart of CORE_DRAG_POINTER_EVENTS: button release and motion.
const X11_DRAG_INPUT_EVENTS: X11InputGrabEvents =
    X11InputGrabEvents::BUTTON_RELEASE.union(X11InputGrabEvents::MOTION);
const CORE_GRAB_SESSION_FIXED_REQUESTS: u64 = 6;
const CORE_GRAB_RELEASE_FIXED_REQUESTS: u64 = 3;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11DragKey {
    pub keycode: u8,
    pub modifiers: u16,
}

/// Connection-qualified authority; copying the token does not duplicate a grant.
/// Retiring an already retired/superseded token performs no channel mutation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11DragGrabLease {
    owner: OwnerId,
    id: OwnerId,
}

pub(super) struct DragGrabRecord {
    lease: X11DragGrabLease,
    window: X11Window,
    // The XI2 master grab (XIGrabDevice) used instead of a core pointer grab, if any.
    pointer_input: Option<(Arc<X11InputDetails>, InputGrabContext)>,
    pointer_owned: bool,
    keyboard_owned: bool,
    root: X11PeerWindow,
    keys: Vec<X11DragKey>,
}

/// Channel replies of one acquisition. Without a lease, any granted channel was already released.
#[derive(Debug)]
pub struct X11DragGrabReport {
    pub lease: Option<X11DragGrabLease>,
    pub pointer: Option<X11CoreGrabObservation>,
    pub keyboard: Option<X11CoreGrabObservation>,
}

impl X11DragGrabReport {
    pub fn accepted(&self) -> bool {
        self.lease.is_some()
    }
}

impl X11Connection {
    pub(super) fn drag_pointer_window(&self, lease: X11DragGrabLease) -> Option<X11Window> {
        self.drag_grab
            .as_ref()
            .filter(|record| record.lease == lease && record.pointer_owned)
            .map(|record| record.window)
    }

    /// Grab pointer (the XI2 master when given: a core grab cannot replace a press's XI2 implicit
    /// grab), keyboard and root keys; a refusal rolls back, an error closes the connection.
    pub fn acquire_drag_grab(
        &mut self,
        window: X11Window,
        root: X11PeerWindow,
        keys: Vec<X11DragKey>,
        pointer_input: Option<Arc<X11InputDetails>>,
    ) -> Result<X11DragGrabReport, X11Error> {
        self.check_window(window)?;
        self.check_peer(root)?;
        if self.drag_grab.is_some() {
            return Err(X11Error::Invalid("managed drag lease already active"));
        }
        if !self
            .setup
            .screens
            .iter()
            .any(|screen| screen.root == root.id())
            || keys.iter().enumerate().any(|(index, key)| {
                key.keycode < self.setup.minimum_keycode
                    || key.keycode > self.setup.maximum_keycode
                    || key.modifiers & !CORE_MODIFIER_MASK != 0
                    || keys[..index].contains(key)
            })
        {
            return Err(X11Error::Invalid("managed drag passive-key interests"));
        }
        let observed = self.query_window_geometry(self.peer_window(window.id())?)?;
        if observed.root != root {
            return Err(X11Error::Invalid(
                "managed drag root differs from window root",
            ));
        }
        // Reserve the acquire and worst-case rollback span so an active error trap cannot
        // exhaust its wire-serial budget mid-cleanup.
        let budget = CORE_GRAB_SESSION_FIXED_REQUESTS + keys.len() as u64 * 2;
        self.trap_request_budget(self.sequence + budget)?;
        let lease = X11DragGrabLease {
            owner: self.owner,
            id: OwnerId::new(),
        };
        self.drag_grab = Some(DragGrabRecord {
            lease,
            window,
            pointer_input: None,
            pointer_owned: false,
            keyboard_owned: false,
            root,
            keys: Vec::with_capacity(keys.len()),
        });
        let mut report = X11DragGrabReport {
            lease: Some(lease),
            pointer: None,
            keyboard: None,
        };
        let result = self.acquire_drag_channels(window, root, keys, pointer_input, &mut report);
        match result {
            Ok(true) => Ok(report),
            Ok(false) => {
                self.retire_drag_grab(lease)?;
                report.lease = None;
                Ok(report)
            }
            Err(error) => {
                self.drag_grab = None;
                self.close_with(error)
            }
        }
    }

    fn acquire_drag_channels(
        &mut self,
        window: X11Window,
        root: X11PeerWindow,
        keys: Vec<X11DragKey>,
        pointer_input: Option<Arc<X11InputDetails>>,
        report: &mut X11DragGrabReport,
    ) -> Result<bool, X11Error> {
        let time = X11FocusTime::current_time();
        let pointer = match pointer_input {
            Some(expected) => {
                let context = self.prepare_input_grab(&X11InputGrabRequest {
                    expected: expected.clone(),
                    window,
                    owner_events: false,
                    events: X11_DRAG_INPUT_EVENTS,
                    time,
                })?;
                let observed = self.native_input_grab(&context, 0)?;
                self.drag_record().pointer_input = Some((expected, context));
                X11CoreGrabObservation {
                    window,
                    pointer: true,
                    status: observed.status,
                    request: observed.request,
                }
            }
            None => {
                self.native_core_grab(window, false, Some((CORE_DRAG_POINTER_EVENTS, None)), time)?
            }
        };
        report.pointer = Some(pointer);
        if pointer.status != X11CoreGrabStatus::Success {
            return Ok(false);
        }
        self.drag_record().pointer_owned = true;
        let keyboard = self.native_core_grab(window, false, None, time)?;
        report.keyboard = Some(keyboard);
        if keyboard.status != X11CoreGrabStatus::Success {
            return Ok(false);
        }
        self.drag_record().keyboard_owned = true;
        for key in keys {
            self.drag_passive_key(root, key, true)?;
            self.drag_record().keys.push(key);
        }
        self.synchronize()?;
        Ok(true)
    }

    fn drag_record(&mut self) -> &mut DragGrabRecord {
        self.drag_grab.as_mut().expect("admitted drag lease")
    }

    /// Release what the lease still owns. Returns false for a retired or superseded lease;
    /// an error closes the connection, which releases its grabs.
    pub fn retire_drag_grab(&mut self, lease: X11DragGrabLease) -> Result<bool, X11Error> {
        if lease.owner != self.owner {
            return Err(X11Error::Invalid("foreign drag lease"));
        }
        if self
            .drag_grab
            .as_ref()
            .is_none_or(|record| record.lease != lease)
        {
            return Ok(false);
        }
        let record = self.drag_grab.take().expect("matching lease");
        let result = (|| {
            let ending =
                self.sequence + record.keys.len() as u64 + CORE_GRAB_RELEASE_FIXED_REQUESTS;
            self.trap_request_budget(ending)?;
            for key in &record.keys {
                self.drag_passive_key(record.root, *key, false)?;
            }
            let pointer_owned = match (&record.pointer_input, record.pointer_owned) {
                (Some((expected, _)), true) => {
                    let time = X11FocusTime::current_time();
                    self.ungrab_current_input_device(expected.clone(), time)?;
                    false
                }
                (_, owned) => owned,
            };
            for (owned, operation) in [
                (
                    record.keyboard_owned,
                    X11DesktopOperation::UngrabKeyboard { time: 0 },
                ),
                (
                    pointer_owned,
                    X11DesktopOperation::UngrabPointer { time: 0 },
                ),
            ] {
                if owned
                    && !matches!(
                        self.desktop_operation(operation)?,
                        X11DesktopResult::Sent(_)
                    )
                {
                    return Err(X11Error::Invalid("drag ungrab result"));
                }
            }
            self.synchronize().map(drop)
        })();
        match result {
            Ok(()) => Ok(true),
            Err(error) => self.close_with(error),
        }
    }

    /// The XI2 grab context of the lease's owned pointer channel, for a cursor re-grab.
    pub(super) fn drag_pointer_input(&self, lease: X11DragGrabLease) -> Option<InputGrabContext> {
        self.drag_grab
            .as_ref()
            .filter(|record| record.lease == lease && record.pointer_owned)
            .and_then(|record| record.pointer_input.as_ref().map(|(_, context)| *context))
    }

    /// A cursor re-grab of the drag's own XI2 pointer grab keeps the channel owned.
    pub(super) fn restore_drag_pointer(&mut self, lease: X11DragGrabLease) {
        if let Some(record) = self
            .drag_grab
            .as_mut()
            .filter(|record| record.lease == lease)
        {
            record.pointer_owned = true;
        }
    }

    /// A second drag grab replaces the first, as in GDK: the lease is forgotten without an ungrab
    /// (the new grabs take over), so the earlier drag's retirement changes nothing.
    pub fn supersede_drag_lease(&mut self) {
        self.drag_grab = None;
    }

    pub(super) fn supersede_drag_grab(&mut self, pointer: bool) {
        if let Some(record) = self.drag_grab.as_mut() {
            if pointer {
                record.pointer_owned = false;
            } else {
                record.keyboard_owned = false;
            }
        }
    }

    fn drag_passive_key(
        &mut self,
        root: X11PeerWindow,
        key: X11DragKey,
        acquire: bool,
    ) -> Result<X11Request, X11Error> {
        let mut bytes = if acquire {
            request(GRAB_KEY_OPCODE, 0, GRAB_KEY_BYTES)
        } else {
            request(UNGRAB_KEY_OPCODE, key.keycode, UNGRAB_KEY_BYTES)
        };
        put_u32(&mut bytes, root.id());
        put_u16(&mut bytes, key.modifiers);
        if acquire {
            bytes.extend([key.keycode, KEY_MODE_ASYNC, KEY_MODE_ASYNC, 0, 0, 0]);
        } else {
            put_u16(&mut bytes, 0);
        }
        self.send(&bytes)
    }
}
