//! Module: hex_toolkit::x11_selection
//! Purpose: Own X11 clipboard offers, transfers and worker completions.
//! Created: 2026-10-06
//! Architecture: A dedicated worker thread owns one session (connection plus window) and pumps
//! its events between FIFO jobs that UI-thread callers await as futures or once-owned tickets.
//! The session serves TARGETS, TIMESTAMP, MULTIPLE and INCR, reads one target or one MULTIPLE
//! set at a time and hands CLIPBOARD to a manager with SAVE_TARGETS. Deferred targets are
//! converted through UI-thread notices; typed Label, Entry and decoded wrappers live in typed.
//! Manager reference: https://wiki.freedesktop.org/www/ClipboardManager/
//! Protocol reference: https://xorg.freedesktop.org/archive/current/doc/xorg-docs/icccm/icccm.html

#![deny(unsafe_code)]

mod multiple;
mod typed;

pub use multiple::*;
pub use typed::*;

use crate::selection_data::SelectionFormat;
use crate::x11::{
    MAX_X11_PROPERTY_BYTES, X11Atom, X11AtomName, X11Connection, X11Error, X11EventKind,
    X11EventMask, X11PeerWindow, X11PropertyData, X11PropertyState, X11Request, X11RequestError,
    X11SelectionNotifyEvent, X11SelectionRequestEvent, X11ServerMessage, X11Window,
};
use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::thread;
use std::time::{Duration, Instant};

/// Largest value accepted from an untrusted owner, including all INCR chunks.
pub const MAX_X11_SELECTION_BYTES: usize = 1024 * 1024;
/// Outgoing INCR transfers still running after this are abandoned.
pub const X11_SELECTION_SEND_TIMEOUT: Duration = Duration::from_secs(60);
/// Queued jobs a checked submission may find before it is refused with Backpressure.
pub const X11_SELECTION_QUEUE_LIMIT: usize = 32;
/// Outgoing INCR slots: active transfers plus terminal reports not yet collected.
pub const X11_SELECTION_SEND_SLOTS: usize = 8;
/// Data chunks one outgoing INCR transfer may need; larger values are refused.
pub const X11_SELECTION_SEND_MAX_CHUNKS: usize = 256;
const PUMP_INTERVAL: Duration = Duration::from_millis(20);
const STORE_OWNER_POLL_INTERVAL: Duration = Duration::from_millis(500);
const WORD_BYTES: usize = std::mem::size_of::<u32>();
const FORMAT_WORDS: u8 = 32;
const PRIVATE_PROPERTY: &[u8] = b"_HEX_TOOLKIT_SELECTION";
const STORE_PROPERTY: &[u8] = b"_HEX_TOOLKIT_STORE";
/// gdk_x11_get_server_time: a one-byte write of this property reports the server time.
const TIME_PROPERTY: &[u8] = b"_HEX_TOOLKIT_TIMESTAMP";
const TIME_PROPERTY_BYTE: u8 = b'a';
const MULTIPLE_PROPERTY: &[u8] = b"_HEX_TOOLKIT_MULTIPLE";
/// TARGET_SIZES entry for SAVE_TARGETS, a side-effect conversion without data.
const STORE_SIDE_EFFECT_SIZE: u32 = u32::MAX;
/// TARGET_SIZES entry (-1) for a deferred target whose size is known only once converted.
const UNKNOWN_TARGET_SIZE: u32 = u32::MAX;
/// A deferred request still unanswered by the UI thread after this is refused.
pub const X11_SELECTION_ANSWER_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug)]
pub enum X11SelectionError {
    Native(Arc<X11Error>),
    /// Failure after the identified conversion request was sent.
    TransferFailed {
        request: X11Request,
        cause: Arc<X11SelectionError>,
    },
    /// Unsupported caller input or malformed peer transfer.
    Invalid(&'static str),
    /// A received value exceeded MAX_X11_SELECTION_BYTES.
    Limit(&'static str),
    ServerRejected(X11RequestError),
    /// The owner refused the conversion.
    Refused,
    TimedOut,
    /// The worker has shut down or its connection closed.
    Closed,
    /// The worker thread could not be spawned.
    Spawn(Arc<std::io::Error>),
    /// A queued job was withdrawn before it started, or the active receive was cancelled.
    Cancelled,
    /// A checked submission found X11_SELECTION_QUEUE_LIMIT jobs already queued.
    Backpressure,
    /// A requestor MULTIPLE was refused before any native effect.
    Preflight(X11MultiplePreflight),
}

impl fmt::Display for X11SelectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "X11 selection: {self:?}")
    }
}

impl std::error::Error for X11SelectionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Native(error) => Some(error.as_ref()),
            Self::TransferFailed { cause, .. } => Some(cause.as_ref()),
            Self::Spawn(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

impl From<X11Error> for X11SelectionError {
    fn from(error: X11Error) -> Self {
        Self::Native(Arc::new(error))
    }
}

/// Offered format8/16/32 bytes; numeric units are little-endian.
#[derive(Debug)]
pub struct X11SelectionPayload {
    format: SelectionFormat,
    bytes: Vec<u8>,
}

impl X11SelectionPayload {
    /// Copy whole format units; the INCR length marker limits a payload to u32::MAX bytes.
    pub fn new(format: SelectionFormat, bytes: &[u8]) -> Result<Self, X11SelectionError> {
        if bytes.len() % format.bytes() != 0 {
            return Err(X11SelectionError::Invalid("offered payload alignment"));
        }
        if u32::try_from(bytes.len()).is_err() {
            return Err(X11SelectionError::Limit("offered payload bytes"));
        }
        Ok(Self {
            format,
            bytes: bytes.to_vec(),
        })
    }

    pub const fn format(&self) -> SelectionFormat {
        self.format
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Storage a request of this payload uses on a server accepting MAX_X11_PROPERTY_BYTES per
    /// property; a server with a smaller request limit sends smaller payloads incrementally.
    pub fn storage(&self) -> X11SelectionStorage {
        if self.bytes.len() <= MAX_X11_PROPERTY_BYTES {
            X11SelectionStorage::Direct
        } else {
            X11SelectionStorage::Incremental
        }
    }
}

/// How an owner stores one converted payload: one property write or an INCR transfer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11SelectionStorage {
    Direct,
    Incremental,
}

/// One offered target; payloads larger than one property are sent with INCR.
#[derive(Debug)]
pub struct X11SelectionLargeTarget {
    pub target: X11Atom,
    pub property_type: X11Atom,
    pub data: X11SelectionPayload,
}

/// Immutable offer; TARGETS lists its ready entries, then its deferred targets, after the
/// synthesized targets. A deferred target is converted by the UI thread when requested.
#[derive(Debug)]
pub struct X11SelectionOffer {
    targets: Vec<X11SelectionLargeTarget>,
    deferred: Vec<X11Atom>,
    store: Option<X11SelectionStoreTargets>,
}

impl X11SelectionOffer {
    pub fn new_large(targets: Vec<X11SelectionLargeTarget>) -> Result<Self, X11SelectionError> {
        let atoms: Vec<X11Atom> = targets.iter().map(|entry| entry.target).collect();
        reject_duplicates(&atoms)?;
        Ok(Self {
            targets,
            deferred: Vec::new(),
            store: None,
        })
    }

    /// Offer whose payloads are produced on request through X11SelectionNotice::Request.
    /// Repeated targets stay listed, as GTK advertises every entry of a clipboard target table.
    pub fn new_deferred(targets: Vec<X11Atom>) -> Result<Self, X11SelectionError> {
        Ok(Self {
            targets: Vec::new(),
            deferred: targets,
            store: None,
        })
    }

    pub fn deferred_targets(&self) -> &[X11Atom] {
        &self.deferred
    }

    pub fn ready_targets(&self) -> &[X11SelectionLargeTarget] {
        &self.targets
    }

    fn offers(&self, target: X11Atom) -> bool {
        self.deferred.contains(&target) || self.targets.iter().any(|entry| entry.target == target)
    }

    /// Opt in to SAVE_TARGETS; selected targets must be distinct entries of this offer.
    pub fn with_store_targets(
        mut self,
        policy: X11SelectionStoreTargets,
    ) -> Result<Self, X11SelectionError> {
        if let X11SelectionStoreTargets::Selected(targets) = &policy {
            for (index, target) in targets.iter().enumerate() {
                if targets[..index].contains(target) || !self.offers(*target) {
                    return Err(X11SelectionError::Invalid(
                        "store target absent or repeated",
                    ));
                }
            }
        }
        self.store = Some(policy);
        Ok(self)
    }
}

fn reject_duplicates(targets: &[X11Atom]) -> Result<(), X11SelectionError> {
    for (index, target) in targets.iter().enumerate() {
        if targets[..index].contains(target) {
            return Err(X11SelectionError::Invalid("duplicate target"));
        }
    }
    Ok(())
}

/// Manager target policy for SAVE_TARGETS.
#[derive(Clone, Debug)]
pub enum X11SelectionStoreTargets {
    /// Leave the parameter property absent so the manager negotiates TARGETS.
    All,
    /// Write this ordered ATOM32 list, including an explicit empty list.
    Selected(Vec<X11Atom>),
}

/// SAVE_TARGETS result; SendEvent is unauthenticated, so Acknowledged proves no persistence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11SelectionStoreOutcome {
    /// The manager answered with the store property.
    Acknowledged,
    /// No CLIPBOARD_MANAGER owner exists.
    ManagerAbsent,
    /// The manager refused SAVE_TARGETS.
    Refused,
    /// Manager ownership changed while the request was pending.
    ManagerChanged,
    /// This session no longer owned CLIPBOARD.
    OwnerChanged,
    TimedOut,
    /// The manager answered with an unexpected property.
    Failed,
}

#[derive(Debug)]
pub struct X11SelectionStoreReport {
    pub outcome: X11SelectionStoreOutcome,
}

/// confirmed means the server accepted the claim and reports this session's window as owner.
#[derive(Clone, Debug)]
pub struct X11SelectionClaimReport {
    pub confirmed: bool,
}

/// Received value without protocol padding; numeric units keep little-endian wire order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct X11SelectionValue {
    pub property_type: X11Atom,
    /// Protocol unit width: 8, 16 or 32.
    pub format: u8,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Copy)]
struct Atoms {
    clipboard: X11Atom,
    atom: X11Atom,
    atom_pair: X11Atom,
    integer: X11Atom,
    targets: X11Atom,
    timestamp: X11Atom,
    incr: X11Atom,
    multiple: X11Atom,
    clipboard_manager: X11Atom,
    save_targets: X11Atom,
    target_sizes: X11Atom,
    null: X11Atom,
    /// Requestor property for ordinary reads.
    property: X11Atom,
    /// Parameter and reply property for SAVE_TARGETS.
    store_property: X11Atom,
    time_property: X11Atom,
    /// Parameter and reply property of requestor MULTIPLE conversions.
    control: X11Atom,
}

impl Atoms {
    /// Session-owned properties a caller-chosen MULTIPLE child property may not alias.
    fn reserved(&self) -> [X11Atom; 4] {
        [
            self.property,
            self.store_property,
            self.time_property,
            self.control,
        ]
    }
}

/// A claimed selection; store is the SAVE_TARGETS advertisement, replaceable while owned.
struct Owned {
    selection: X11Atom,
    time_ms: u32,
    offer: Arc<X11SelectionOffer>,
    store: Option<X11SelectionStoreTargets>,
}

/// A SelectionRequest waiting for the UI thread to convert its deferred targets.
struct Deferred {
    serial: u64,
    request: X11SelectionRequestEvent,
    time_ms: u32,
    offer: Arc<X11SelectionOffer>,
    storable: bool,
    deadline: Instant,
}

/// The owned offer a request is served from, with the UI answers for its deferred targets.
struct Serving<'a> {
    time_ms: u32,
    offer: Arc<X11SelectionOffer>,
    storable: bool,
    answers: &'a [X11SelectionLargeTarget],
}

/// Worker-to-UI notice: Request asks for deferred conversions (answer with Answer); Cleared
/// reports that another client took a selection while this offer owned it.
#[derive(Debug)]
pub enum X11SelectionNotice {
    Request(X11SelectionDeferredRequest),
    Cleared {
        selection: X11Atom,
        offer: Arc<X11SelectionOffer>,
    },
}

/// Distinct deferred targets of one SelectionRequest, in request order.
#[derive(Debug)]
pub struct X11SelectionDeferredRequest {
    pub serial: u64,
    pub selection: X11Atom,
    pub offer: Arc<X11SelectionOffer>,
    pub targets: Vec<X11Atom>,
}

struct Read {
    selection: X11Atom,
    target: X11Atom,
    time_ms: u32,
    request: X11Request,
    deadline: Instant,
    /// INCR lower bound once the marker was read.
    lower_bound: Option<usize>,
    /// Type and format of the first INCR chunk.
    kind: Option<(X11Atom, u8)>,
    bytes: Vec<u8>,
}

struct Outgoing {
    id: X11SelectionSendId,
    requestor: X11PeerWindow,
    property: X11Atom,
    target: u32,
    property_type: X11Atom,
    format: u8,
    data: Vec<u8>,
    offset: usize,
    /// Nonempty data chunks written so far.
    chunks: usize,
    /// The zero-length terminator was written; its deletion ends the transfer.
    terminated: bool,
    deadline: Instant,
    /// This client's requestor mask before the first INCR send to it widened it.
    events: X11EventMask,
}

struct Store {
    time_ms: u32,
    deadline: Instant,
    manager: Option<X11PeerWindow>,
    probe: Instant,
}

/// Dedicated owner/requestor window and connection; reserve the window for this session.
pub struct X11SelectionSession {
    connection: X11Connection,
    window: X11Window,
    atoms: Atoms,
    owned: Vec<Owned>,
    read: Option<Read>,
    read_result: Option<Result<X11SelectionValue, X11SelectionError>>,
    sends: Vec<Outgoing>,
    store: Option<Store>,
    store_outcome: Option<X11SelectionStoreOutcome>,
    time_pending: bool,
    time_result: Option<u32>,
    deferred: Vec<Deferred>,
    next_serial: u64,
    notices: Vec<X11SelectionNotice>,
    multiple: Option<multiple::ActiveMultiple>,
    multiple_result: Option<X11MultipleReport>,
    /// Requestor child properties an interrupted MULTIPLE left to a possibly late owner.
    quarantine: VecDeque<X11Atom>,
    served: VecDeque<Arc<X11MultipleServeReport>>,
    served_changed: bool,
    next_send: u64,
    /// Terminal outgoing reports not yet collected; they share X11_SELECTION_SEND_SLOTS.
    send_records: VecDeque<X11SelectionSendReport>,
    /// An accepted Close: the worker completes the remaining jobs with Closed and stops.
    closing: bool,
}

impl X11SelectionSession {
    /// Intern the protocol atoms and select PropertyNotify on the dedicated owned window.
    pub fn new(
        mut connection: X11Connection,
        window: X11Window,
    ) -> Result<Self, X11SelectionError> {
        connection.validate_owned_window(window)?;
        let mut intern = |name: &[u8]| -> Result<X11Atom, X11SelectionError> {
            connection
                .intern_atom(&X11AtomName::new(name.to_vec())?, false)?
                .ok_or(X11SelectionError::Invalid("missing interned atom"))
        };
        let atoms = Atoms {
            clipboard: intern(b"CLIPBOARD")?,
            atom: intern(b"ATOM")?,
            atom_pair: intern(b"ATOM_PAIR")?,
            integer: intern(b"INTEGER")?,
            targets: intern(b"TARGETS")?,
            timestamp: intern(b"TIMESTAMP")?,
            incr: intern(b"INCR")?,
            multiple: intern(b"MULTIPLE")?,
            clipboard_manager: intern(b"CLIPBOARD_MANAGER")?,
            save_targets: intern(b"SAVE_TARGETS")?,
            target_sizes: intern(b"TARGET_SIZES")?,
            null: intern(b"NULL")?,
            property: intern(PRIVATE_PROPERTY)?,
            store_property: intern(STORE_PROPERTY)?,
            time_property: intern(TIME_PROPERTY)?,
            control: intern(MULTIPLE_PROPERTY)?,
        };
        let mut session = Self {
            connection,
            window,
            atoms,
            owned: Vec::new(),
            read: None,
            read_result: None,
            sends: Vec::new(),
            store: None,
            store_outcome: None,
            time_pending: false,
            time_result: None,
            deferred: Vec::new(),
            next_serial: 0,
            notices: Vec::new(),
            multiple: None,
            multiple_result: None,
            quarantine: VecDeque::new(),
            served: VecDeque::new(),
            served_changed: false,
            next_send: 0,
            send_records: VecDeque::new(),
            closing: false,
        };
        let mask = session
            .connection
            .set_window_event_mask(window, X11EventMask::PROPERTY_CHANGED)?;
        if !session.accepted(&[mask])? {
            return Err(X11SelectionError::Invalid("requestor event mask rejected"));
        }
        Ok(session)
    }

    /// Synchronize; false when the server rejected one of the requests.
    fn accepted(&mut self, requests: &[X11Request]) -> Result<bool, X11SelectionError> {
        let barrier = self.connection.synchronize()?;
        Ok(!barrier
            .errors
            .iter()
            .any(|error| requests.iter().any(|request| error.is_for(*request))))
    }

    /// Synchronize, failing with the server rejection of one of the requests.
    fn confirm(&mut self, requests: &[X11Request]) -> Result<(), X11SelectionError> {
        let barrier = self.connection.synchronize()?;
        match barrier
            .errors
            .into_iter()
            .find(|error| requests.iter().any(|request| error.is_for(*request)))
        {
            Some(error) => Err(X11SelectionError::ServerRejected(error)),
            None => Ok(()),
        }
    }

    fn execute(
        &mut self,
        operation: X11SelectionOperation,
    ) -> Result<Option<X11SelectionReply>, X11SelectionError> {
        let reply = match operation {
            X11SelectionOperation::InternAtom(name) => X11SelectionReply::Atom(
                self.connection
                    .intern_atom(&name, false)?
                    .ok_or(X11SelectionError::Invalid("missing interned atom"))?,
            ),
            X11SelectionOperation::AtomName(atom) => {
                X11SelectionReply::AtomName(self.connection.get_atom_name(atom)?)
            }
            X11SelectionOperation::AtomNameId(id) => {
                let atom = self.connection.observed_atom(id)?;
                X11SelectionReply::AtomName(self.connection.get_atom_name(atom)?)
            }
            X11SelectionOperation::Owns(selection) => X11SelectionReply::Owns(
                self.owned.iter().any(|owned| owned.selection == selection)
                    && self.is_owner(selection)?,
            ),
            X11SelectionOperation::Claim {
                selection,
                offer,
                time_ms,
            } => X11SelectionReply::Claimed(X11SelectionClaimReport {
                confirmed: self.claim(selection, offer, time_ms)?,
            }),
            X11SelectionOperation::ReleaseOwned(selection) => {
                X11SelectionReply::ReleasedOwned(self.release(selection)?)
            }
            X11SelectionOperation::Read {
                selection,
                target,
                time_ms,
                timeout,
            } => {
                self.begin_read(selection, target, time_ms, timeout)?;
                return Ok(None);
            }
            X11SelectionOperation::Store {
                time_ms,
                timeout,
                targets,
            } => match self.begin_store(time_ms, timeout, targets)? {
                Some(outcome) => X11SelectionReply::Stored(X11SelectionStoreReport { outcome }),
                None => return Ok(None),
            },
            X11SelectionOperation::SetStoreTargets { selection, targets } => {
                X11SelectionReply::StoreTargetsSet(self.set_store_targets(selection, targets)?)
            }
            X11SelectionOperation::Answer { serial, values } => {
                X11SelectionReply::Answered(self.answer(serial, &values)?)
            }
            X11SelectionOperation::ServerTime => {
                self.begin_server_time()?;
                return Ok(None);
            }
            X11SelectionOperation::ReadMultiple(request) => {
                self.begin_multiple(request)?;
                return Ok(None);
            }
            X11SelectionOperation::CancelReceive => {
                X11SelectionReply::ReceiveCancelled(self.cancel_receive())
            }
            X11SelectionOperation::Sends => X11SelectionReply::Sends(self.collect_sends()),
            X11SelectionOperation::CancelSend(id) => {
                X11SelectionReply::SendCancelled(self.cancel_send(id))
            }
            X11SelectionOperation::Close => X11SelectionReply::Closed(self.close()?),
        };
        Ok(Some(reply))
    }

    /// Stop the active Read with Cancelled, or retire the active MULTIPLE keeping its partials.
    fn cancel_receive(&mut self) -> bool {
        if self.read.is_some() {
            self.finish_read(Err(X11SelectionError::Cancelled));
            return true;
        }
        if self.multiple.is_some() {
            self.finish_multiple(X11MultipleStatus::Cancelled);
            return true;
        }
        false
    }

    /// Snapshot of active sends, then every terminal report not yet collected (which it frees).
    fn collect_sends(&mut self) -> Vec<X11SelectionSendReport> {
        let active = self
            .sends
            .iter()
            .map(|send| send.report(X11SelectionSendState::Active));
        active.chain(self.send_records.drain(..)).collect()
    }

    fn cancel_send(&mut self, id: X11SelectionSendId) -> bool {
        let Some(index) = self.sends.iter().position(|send| send.id == id) else {
            return false;
        };
        let send = self.sends.remove(index);
        self.end_sends(vec![send], X11SelectionSendState::Cancelled);
        true
    }

    /// Terminal Close: retire the receive, refuse unanswered deferred requests and interrupt
    /// sends, keeping every report. The worker stops after answering.
    fn close(&mut self) -> Result<X11SelectionCloseReport, X11SelectionError> {
        let receive = match (&self.read, self.multiple.is_some()) {
            (Some(read), _) => Some(X11SelectionPendingReceive::Read {
                selection: read.selection,
                target: read.target,
                time_ms: read.time_ms,
                lower_bound: read.lower_bound,
                received: read.bytes.clone(),
            }),
            (None, true) => {
                self.finish_multiple(X11MultipleStatus::Closed);
                self.multiple_result
                    .clone()
                    .map(X11SelectionPendingReceive::Multiple)
            }
            (None, false) => None,
        };
        if self.read.is_some() {
            self.finish_read(Err(X11SelectionError::Closed));
        }
        let deferred = std::mem::take(&mut self.deferred);
        let refused = deferred.len();
        for deferred in deferred {
            self.reply_deferred(deferred, &[])?;
        }
        let sends = std::mem::take(&mut self.sends);
        self.end_sends(sends, X11SelectionSendState::Interrupted);
        self.closing = true;
        Ok(X11SelectionCloseReport {
            sends: self.send_records.drain(..).collect(),
            receive,
            served_multiple: self.served.iter().cloned().collect(),
            refused_deferred: refused,
            owned: self.owned.iter().map(|owned| owned.selection).collect(),
        })
    }

    fn owner(&mut self, selection: X11Atom) -> Result<Option<X11PeerWindow>, X11SelectionError> {
        Ok(self.connection.get_selection_owner(selection)?.window)
    }

    fn is_owner(&mut self, selection: X11Atom) -> Result<bool, X11SelectionError> {
        let window = self.window.id();
        Ok(self
            .owner(selection)?
            .is_some_and(|owner| owner.id() == window))
    }

    /// Claim with a nonzero native timestamp, replacing any offer this session already holds.
    fn claim(
        &mut self,
        selection: X11Atom,
        offer: Arc<X11SelectionOffer>,
        time_ms: u32,
    ) -> Result<bool, X11SelectionError> {
        if time_ms == 0 {
            return Err(X11SelectionError::Invalid(
                "acquisition needs a native event timestamp",
            ));
        }
        if offer.store.is_some() && selection != self.atoms.clipboard {
            return Err(X11SelectionError::Invalid(
                "store policy requires CLIPBOARD",
            ));
        }
        if self
            .owned
            .iter()
            .any(|owned| owned.selection == selection && !time_at_or_after(time_ms, owned.time_ms))
        {
            return Err(X11SelectionError::Invalid(
                "acquisition predates current ownership",
            ));
        }
        let request = self
            .connection
            .set_selection_owner(selection, Some(self.window), time_ms)?;
        let owner = self.is_owner(selection)?;
        let confirmed = self.accepted(&[request])? && owner;
        if confirmed {
            self.owned.retain(|owned| owned.selection != selection);
            let store = offer.store.clone();
            self.owned.push(Owned {
                selection,
                time_ms,
                offer,
                store,
            });
        }
        Ok(confirmed)
    }

    /// Replace the SAVE_TARGETS advertisement of an owned selection; false when not owned.
    fn set_store_targets(
        &mut self,
        selection: X11Atom,
        targets: Option<X11SelectionStoreTargets>,
    ) -> Result<bool, X11SelectionError> {
        if targets.is_some() && selection != self.atoms.clipboard {
            return Err(X11SelectionError::Invalid(
                "store policy requires CLIPBOARD",
            ));
        }
        let Some(owned) = self
            .owned
            .iter_mut()
            .find(|owned| owned.selection == selection)
        else {
            return Ok(false);
        };
        owned.store = targets;
        Ok(true)
    }

    /// Release with the original acquisition time; false when nothing owned was released.
    fn release(&mut self, selection: X11Atom) -> Result<bool, X11SelectionError> {
        let Some(time_ms) = self
            .owned
            .iter()
            .find(|owned| owned.selection == selection)
            .map(|owned| owned.time_ms)
        else {
            return Ok(false);
        };
        if !self.is_owner(selection)? {
            return Ok(false);
        }
        let request = self
            .connection
            .set_selection_owner(selection, None, time_ms)?;
        let owner = self.owner(selection)?;
        let accepted = self.accepted(&[request])?;
        if !owner.is_some_and(|owner| owner.id() == self.window.id()) {
            self.owned.retain(|owned| owned.selection != selection);
            if selection == self.atoms.clipboard && self.store.is_some() {
                self.finish_store(X11SelectionStoreOutcome::OwnerChanged);
            }
        }
        Ok(accepted && owner.is_none())
    }

    fn begin_read(
        &mut self,
        selection: X11Atom,
        target: X11Atom,
        time_ms: u32,
        timeout: Duration,
    ) -> Result<(), X11SelectionError> {
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(X11SelectionError::Invalid("conversion timeout"))?;
        let peer = self.connection.peer_window(self.window.id())?;
        self.connection.delete_property(peer, self.atoms.property)?;
        let request = self.connection.convert_selection(
            self.window,
            selection,
            target,
            Some(self.atoms.property),
            time_ms,
        )?;
        self.confirm(&[request])?;
        self.read = Some(Read {
            selection,
            target,
            time_ms,
            request,
            deadline,
            lower_bound: None,
            kind: None,
            bytes: Vec::new(),
        });
        Ok(())
    }

    fn finish_read(&mut self, result: Result<X11SelectionValue, X11SelectionError>) {
        self.read = None;
        self.read_result = Some(result);
    }

    /// Fail the active read with a receive error; only a closed connection stops the session.
    fn settle_read(
        &mut self,
        result: Result<(), X11SelectionError>,
    ) -> Result<(), X11SelectionError> {
        let Err(cause) = result else {
            return Ok(());
        };
        if let Some(read) = &self.read {
            let request = read.request;
            self.finish_read(Err(X11SelectionError::TransferFailed {
                request,
                cause: Arc::new(cause.clone()),
            }));
        }
        if self.connection.is_closed() {
            return Err(cause);
        }
        Ok(())
    }

    /// Read and delete the whole requestor property, at most MAX_X11_SELECTION_BYTES.
    fn take_property(&mut self) -> Result<(X11Atom, u8, Vec<u8>), X11SelectionError> {
        let property = self.atoms.property;
        self.take_property_at(property, MAX_X11_SELECTION_BYTES, &mut 0)
    }

    /// Read and delete one property of the owned window, counting each GetProperty in reads.
    fn take_property_at(
        &mut self,
        property: X11Atom,
        limit: usize,
        reads: &mut usize,
    ) -> Result<(X11Atom, u8, Vec<u8>), X11SelectionError> {
        let peer = self.connection.peer_window(self.window.id())?;
        let mut offset = 0u32;
        let mut value: Option<(X11Atom, u8, Vec<u8>)> = None;
        loop {
            *reads += 1;
            let reply = self.connection.get_property(
                peer,
                property,
                None,
                offset,
                (MAX_X11_PROPERTY_BYTES / WORD_BYTES) as u32,
                true,
            )?;
            let (Some(kind), Some(data)) = (reply.property_type, reply.data) else {
                return Err(X11SelectionError::Invalid("missing selection property"));
            };
            let (prior_kind, prior_format, bytes) =
                value.get_or_insert_with(|| (kind, data.format(), Vec::new()));
            if *prior_kind != kind || *prior_format != data.format() {
                return Err(X11SelectionError::Invalid(
                    "property type/format changed during read",
                ));
            }
            let length = data.encoded().len();
            if bytes.len() + length + reply.bytes_after as usize > limit {
                return Err(X11SelectionError::Limit("received bytes"));
            }
            bytes.extend_from_slice(data.encoded());
            if reply.bytes_after == 0 {
                break;
            }
            if length == 0 || length % WORD_BYTES != 0 {
                return Err(X11SelectionError::Invalid("property progress alignment"));
            }
            offset += (length / WORD_BYTES) as u32;
        }
        value.ok_or(X11SelectionError::Invalid("missing selection property"))
    }

    /// Consume the reply property: a direct value, the INCR marker or one INCR chunk.
    fn receive(&mut self) -> Result<(), X11SelectionError> {
        let (kind, format, mut bytes) = self.take_property()?;
        let incr = self.atoms.incr;
        let Some(read) = self.read.as_mut() else {
            return Ok(());
        };
        let Some(lower_bound) = read.lower_bound else {
            if kind != incr {
                self.finish_read(Ok(X11SelectionValue {
                    property_type: kind,
                    format,
                    bytes,
                }));
                return Ok(());
            }
            if format != FORMAT_WORDS || bytes.len() != WORD_BYTES {
                return Err(X11SelectionError::Invalid("INCR lower-bound property"));
            }
            let lower_bound = le_word(&bytes) as usize;
            if lower_bound > MAX_X11_SELECTION_BYTES {
                return Err(X11SelectionError::Limit("INCR lower bound"));
            }
            read.lower_bound = Some(lower_bound);
            return Ok(());
        };
        if kind == incr || read.kind.is_some_and(|prior| prior != (kind, format)) {
            return Err(X11SelectionError::Invalid("INCR type/format changed"));
        }
        read.kind = Some((kind, format));
        if !bytes.is_empty() {
            if read.bytes.len() + bytes.len() > MAX_X11_SELECTION_BYTES {
                return Err(X11SelectionError::Limit("received bytes"));
            }
            read.bytes.append(&mut bytes);
            return Ok(());
        }
        if read.bytes.len() < lower_bound {
            return Err(X11SelectionError::Invalid("INCR shorter than lower bound"));
        }
        let bytes = std::mem::take(&mut read.bytes);
        self.finish_read(Ok(X11SelectionValue {
            property_type: kind,
            format,
            bytes,
        }));
        Ok(())
    }

    /// Send SAVE_TARGETS to the manager; Some is an outcome reached before dispatch.
    fn begin_store(
        &mut self,
        time_ms: u32,
        timeout: Duration,
        policy: X11SelectionStoreTargets,
    ) -> Result<Option<X11SelectionStoreOutcome>, X11SelectionError> {
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(X11SelectionError::Invalid("store timeout"))?;
        if !self
            .owned
            .iter()
            .any(|owned| owned.selection == self.atoms.clipboard)
        {
            return Err(X11SelectionError::Invalid("CLIPBOARD is not owned"));
        }
        let parameter = match policy {
            X11SelectionStoreTargets::All => None,
            X11SelectionStoreTargets::Selected(targets) => Some(X11PropertyData::from_words(
                targets.iter().map(|target| target.id()).collect(),
            )?),
        };
        if !self.is_owner(self.atoms.clipboard)? {
            return Ok(Some(X11SelectionStoreOutcome::OwnerChanged));
        }
        let manager = self.owner(self.atoms.clipboard_manager)?;
        if manager.is_none() {
            return Ok(Some(X11SelectionStoreOutcome::ManagerAbsent));
        }
        let peer = self.connection.peer_window(self.window.id())?;
        let property = self.atoms.store_property;
        let write = match parameter {
            Some(parameter) => {
                self.connection
                    .change_peer_property(peer, property, self.atoms.atom, &parameter)?
            }
            None => self.connection.delete_property(peer, property)?,
        };
        let conversion = self.connection.convert_selection(
            self.window,
            self.atoms.clipboard_manager,
            self.atoms.save_targets,
            Some(property),
            time_ms,
        )?;
        self.confirm(&[write, conversion])?;
        self.store = Some(Store {
            time_ms,
            deadline,
            manager,
            probe: Instant::now(),
        });
        Ok(None)
    }

    // The PropertyNotify of a one-byte write to the owned window carries the server time.
    fn begin_server_time(&mut self) -> Result<(), X11SelectionError> {
        let property = self.atoms.time_property;
        let data = X11PropertyData::from_bytes(vec![TIME_PROPERTY_BYTE])?;
        let write = self
            .connection
            .change_property(self.window, property, property, &data)?;
        self.confirm(&[write])?;
        self.time_pending = true;
        Ok(())
    }

    fn finish_store(&mut self, outcome: X11SelectionStoreOutcome) {
        self.store = None;
        self.store_outcome = Some(outcome);
    }

    /// Whether events must be pumped for owned offers, transfers or an active receive.
    fn busy(&self) -> bool {
        self.read.is_some()
            || self.multiple.is_some()
            || !self.owned.is_empty()
            || !self.sends.is_empty()
            || !self.deferred.is_empty()
    }

    /// Wait at most timeout for one event and dispatch it; errors mean the connection closed.
    fn pump(&mut self, timeout: Duration) -> Result<(), X11SelectionError> {
        let now = Instant::now();
        if self.read.as_ref().is_some_and(|read| read.deadline <= now) {
            self.finish_read(Err(X11SelectionError::TimedOut));
        }
        if self
            .multiple
            .as_ref()
            .is_some_and(|active| active.deadline <= now)
        {
            self.finish_multiple(X11MultipleStatus::TimedOut);
        }
        let (ended, sends) = std::mem::take(&mut self.sends)
            .into_iter()
            .partition(|send| send.deadline <= now);
        self.sends = sends;
        self.end_sends(ended, X11SelectionSendState::TimedOut);
        let (expired, deferred) = std::mem::take(&mut self.deferred)
            .into_iter()
            .partition(|deferred: &Deferred| deferred.deadline <= now);
        self.deferred = deferred;
        for deferred in expired {
            self.reply_deferred(deferred, &[])?;
        }
        if let Some(store) = &self.store {
            let manager = store.manager;
            if store.deadline <= now {
                self.finish_store(X11SelectionStoreOutcome::TimedOut);
            } else if store.probe + STORE_OWNER_POLL_INTERVAL <= now {
                if self.owner(self.atoms.clipboard_manager)? != manager {
                    self.finish_store(X11SelectionStoreOutcome::ManagerChanged);
                } else if let Some(store) = &mut self.store {
                    store.probe = now;
                }
            }
        }
        let deadlines = self
            .read
            .iter()
            .map(|read| read.deadline)
            .chain(self.multiple.iter().map(|active| active.deadline))
            .chain(self.sends.iter().map(|send| send.deadline))
            .chain(self.deferred.iter().map(|deferred| deferred.deadline))
            .chain(
                self.store
                    .iter()
                    .flat_map(|store| [store.deadline, store.probe + STORE_OWNER_POLL_INTERVAL]),
            );
        let wait = deadlines.fold(timeout, |wait, deadline| {
            wait.min(deadline.saturating_duration_since(now))
        });
        let Some(X11ServerMessage::Event(event)) = self.connection.poll_message(wait)? else {
            return Ok(());
        };
        let own = self.window.id();
        match event.kind {
            X11EventKind::PropertyChanged {
                window,
                atom,
                state: X11PropertyState::Deleted,
                ..
            } if !event.synthetic => self.advance_send(window, atom)?,
            X11EventKind::PropertyChanged {
                window,
                atom,
                time_ms,
                state: X11PropertyState::NewValue,
            } if !event.synthetic
                && window == own
                && atom == self.atoms.time_property.id()
                && self.time_pending =>
            {
                self.time_pending = false;
                self.time_result = Some(time_ms);
            }
            X11EventKind::PropertyChanged {
                window,
                atom,
                state: X11PropertyState::NewValue,
                ..
            } if !event.synthetic
                && window == own
                && atom == self.atoms.property.id()
                && self
                    .read
                    .as_ref()
                    .is_some_and(|read| read.lower_bound.is_some()) =>
            {
                let result = self.receive();
                self.settle_read(result)?;
            }
            X11EventKind::PropertyChanged {
                window,
                atom,
                state: X11PropertyState::NewValue,
                ..
            } if !event.synthetic && window == own && self.multiple_incremental(atom) => {
                self.multiple_chunk(atom)?;
            }
            X11EventKind::Destroy { window, .. } if !event.synthetic => {
                let (gone, sends) = std::mem::take(&mut self.sends)
                    .into_iter()
                    .partition(|send| send.requestor.id() == window);
                self.sends = sends;
                self.end_sends(gone, X11SelectionSendState::RequestorDestroyed);
            }
            X11EventKind::SelectionCleared {
                owner_window,
                selection,
                time_ms,
            } if !event.synthetic && owner_window == own => {
                let (lost, kept) = std::mem::take(&mut self.owned)
                    .into_iter()
                    .partition(|owned| {
                        owned.selection.id() == selection
                            && time_at_or_after(time_ms, owned.time_ms)
                    });
                self.owned = kept;
                for owned in lost {
                    self.notices.push(X11SelectionNotice::Cleared {
                        selection: owned.selection,
                        offer: owned.offer,
                    });
                }
            }
            X11EventKind::SelectionRequested(request)
                if !event.synthetic && request.owner_window == own =>
            {
                if let Err(error) = self.serve(request) {
                    if self.connection.is_closed() {
                        return Err(error);
                    }
                }
            }
            X11EventKind::SelectionNotified(notify) if notify.requestor_window == own => {
                self.notified(notify)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn notified(&mut self, notify: X11SelectionNotifyEvent) -> Result<(), X11SelectionError> {
        if self.store.as_ref().is_some_and(|store| {
            notify.selection == self.atoms.clipboard_manager.id()
                && notify.target == self.atoms.save_targets.id()
                && notify.time_ms == store.time_ms
        }) {
            self.finish_store(match notify.property {
                None => X11SelectionStoreOutcome::Refused,
                Some(property) if property == self.atoms.store_property.id() => {
                    X11SelectionStoreOutcome::Acknowledged
                }
                Some(_) => X11SelectionStoreOutcome::Failed,
            });
            return Ok(());
        }
        if self.multiple_notified(notify)? {
            return Ok(());
        }
        if !self.read.as_ref().is_some_and(|read| {
            read.lower_bound.is_none()
                && notify.selection == read.selection.id()
                && notify.target == read.target.id()
                && notify.time_ms == read.time_ms
        }) {
            return Ok(());
        }
        let result = match notify.property {
            None => {
                self.finish_read(Err(X11SelectionError::Refused));
                return Ok(());
            }
            Some(property) if property == self.atoms.property.id() => self.receive(),
            Some(_) => Err(X11SelectionError::Invalid("unexpected reply property")),
        };
        self.settle_read(result)
    }

    /// Answer one SelectionRequest with a SelectionNotify, refusing by sending property None.
    /// A request naming deferred targets waits for the UI thread's Answer instead.
    fn serve(&mut self, request: X11SelectionRequestEvent) -> Result<(), X11SelectionError> {
        let peer = self.connection.peer_window(request.requestor_window)?;
        let owned = self
            .owned
            .iter()
            .find(|owned| {
                owned.selection.id() == request.selection
                    && (request.time_ms == 0 || time_at_or_after(request.time_ms, owned.time_ms))
            })
            .map(|owned| {
                let storable = owned.store.is_some();
                (
                    owned.selection,
                    owned.time_ms,
                    Arc::clone(&owned.offer),
                    storable,
                )
            });
        let Some((selection, time_ms, offer, storable)) = owned else {
            return self.reply(peer, request, None);
        };
        let targets = self.deferred_targets(peer, request, &offer)?;
        if targets.is_empty() {
            let serving = Serving {
                time_ms,
                offer,
                storable,
                answers: &[],
            };
            return self.reply(peer, request, Some(&serving));
        }
        let serial = self.next_serial;
        self.next_serial += 1;
        self.notices
            .push(X11SelectionNotice::Request(X11SelectionDeferredRequest {
                serial,
                selection,
                offer: Arc::clone(&offer),
                targets,
            }));
        self.deferred.push(Deferred {
            serial,
            request,
            time_ms,
            offer,
            storable,
            deadline: Instant::now() + X11_SELECTION_ANSWER_TIMEOUT,
        });
        Ok(())
    }

    /// Deferred targets the request needs, including those named by a MULTIPLE pair list.
    fn deferred_targets(
        &mut self,
        peer: X11PeerWindow,
        request: X11SelectionRequestEvent,
        offer: &X11SelectionOffer,
    ) -> Result<Vec<X11Atom>, X11SelectionError> {
        let requested = if request.target == self.atoms.multiple.id() {
            match self.multiple_pairs(peer, request) {
                Ok(Some((_, pairs))) => pairs.chunks_exact(2).map(|pair| pair[0]).collect(),
                Err(error) if self.connection.is_closed() => return Err(error),
                _ => Vec::new(),
            }
        } else {
            vec![request.target]
        };
        let mut targets: Vec<X11Atom> = Vec::new();
        for id in requested {
            if let Some(atom) = offer.deferred.iter().find(|atom| atom.id() == id) {
                if !targets.contains(atom) {
                    targets.push(*atom);
                }
            }
        }
        Ok(targets)
    }

    /// Complete a deferred request with the UI answers; false when it already expired.
    fn answer(
        &mut self,
        serial: u64,
        values: &[X11SelectionLargeTarget],
    ) -> Result<bool, X11SelectionError> {
        let Some(index) = self
            .deferred
            .iter()
            .position(|deferred| deferred.serial == serial)
        else {
            return Ok(false);
        };
        let deferred = self.deferred.remove(index);
        self.reply_deferred(deferred, values)?;
        Ok(true)
    }

    // A requestor that vanished meanwhile only fails its own reply.
    fn reply_deferred(
        &mut self,
        deferred: Deferred,
        answers: &[X11SelectionLargeTarget],
    ) -> Result<(), X11SelectionError> {
        let serving = Serving {
            time_ms: deferred.time_ms,
            offer: deferred.offer,
            storable: deferred.storable,
            answers,
        };
        let request = deferred.request;
        let result = self
            .connection
            .peer_window(request.requestor_window)
            .map_err(X11SelectionError::from)
            .and_then(|peer| self.reply(peer, request, Some(&serving)));
        match result {
            Err(error) if self.connection.is_closed() => Err(error),
            _ => Ok(()),
        }
    }

    fn reply(
        &mut self,
        peer: X11PeerWindow,
        request: X11SelectionRequestEvent,
        serving: Option<&Serving<'_>>,
    ) -> Result<(), X11SelectionError> {
        let started_sends = self.sends.len();
        let property = match serving {
            None => None,
            Some(serving) if request.target == self.atoms.multiple.id() => {
                match self.serve_multiple(peer, request, serving) {
                    Ok(property) => property,
                    Err(error) if self.connection.is_closed() => return Err(error),
                    Err(_) => None,
                }
            }
            Some(serving) => {
                let property = request.property.unwrap_or(request.target);
                let unlimited = usize::MAX;
                self.convert(
                    peer,
                    serving,
                    property,
                    request.target,
                    request.selection,
                    unlimited,
                )?
                .converted()
                .then_some(property)
            }
        };
        if property.is_none() {
            let ended = self.sends.split_off(started_sends);
            self.end_sends(ended, X11SelectionSendState::Failed);
        }
        let notify = X11SelectionNotifyEvent {
            time_ms: request.time_ms,
            requestor_window: request.requestor_window,
            selection: request.selection,
            target: request.target,
            property,
        };
        if let Err(error) = self.connection.send_selection_notify(peer, notify) {
            let ended = self.sends.split_off(started_sends);
            self.end_sends(ended, X11SelectionSendState::Failed);
            return Err(error.into());
        }
        Ok(())
    }

    /// The MULTIPLE control property and its flattened (target, property) words.
    fn multiple_pairs(
        &mut self,
        peer: X11PeerWindow,
        request: X11SelectionRequestEvent,
    ) -> Result<Option<(X11Atom, Vec<u32>)>, X11SelectionError> {
        let Some(control_id) = request.property else {
            return Ok(None);
        };
        let control = self.connection.observed_atom(control_id)?;
        let reply = self.connection.get_property(
            peer,
            control,
            None,
            0,
            (MAX_X11_PROPERTY_BYTES / WORD_BYTES) as u32,
            false,
        )?;
        let pair_type = reply
            .property_type
            .is_some_and(|kind| kind == self.atoms.atom_pair || kind == self.atoms.atom);
        let Some(data) = reply.data.filter(|data| {
            pair_type
                && reply.bytes_after == 0
                && data.format() == FORMAT_WORDS
                && data.encoded().len() % (2 * WORD_BYTES) == 0
        }) else {
            return Ok(None);
        };
        let pairs = data
            .encoded()
            .chunks_exact(WORD_BYTES)
            .map(le_word)
            .collect();
        Ok(Some((control, pairs)))
    }

    /// Convert each pair in order under the serve policy, replacing a refused pair's property
    /// with None. Every outcome, including an unprocessed suffix after a failure, is reported.
    fn serve_multiple(
        &mut self,
        peer: X11PeerWindow,
        request: X11SelectionRequestEvent,
        serving: &Serving<'_>,
    ) -> Result<Option<u32>, X11SelectionError> {
        let Some((control, mut pairs)) = self.multiple_pairs(peer, request)? else {
            return Ok(None);
        };
        let control_id = control.id();
        let mut report = X11MultipleServeReport {
            requestor: request.requestor_window,
            selection: request.selection,
            time_ms: request.time_ms,
            control: control_id,
            pairs: Vec::with_capacity(pairs.len() / 2),
            reply: X11MultipleServeReply::NotWritten,
        };
        let mut budget = X11_MULTIPLE_SERVE_MAX_DIRECT_BYTES;
        let mut failure = None;
        for index in 0..pairs.len() / 2 {
            let (target, property) = (pairs[2 * index], pairs[2 * index + 1]);
            let outcome = if failure.is_some() {
                X11MultipleServeOutcome::Unprocessed
            } else if let Some(refusal) = self.serve_refusal(&pairs, index, control_id) {
                X11MultipleServeOutcome::Refused(refusal)
            } else {
                match self.convert(peer, serving, property, target, request.selection, budget) {
                    Ok(conversion) => conversion.outcome(),
                    Err(error) => {
                        failure = Some(error);
                        X11MultipleServeOutcome::Uncertain
                    }
                }
            };
            if let X11MultipleServeOutcome::Direct { bytes } = outcome {
                budget -= bytes;
            }
            if !outcome.converted() {
                pairs[2 * index + 1] = 0;
            }
            report.pairs.push(X11MultipleServedPair {
                target,
                property,
                outcome,
            });
        }
        if let Some(error) = failure {
            self.record_served(report);
            return Err(error);
        }
        let written = self
            .connection
            .change_peer_property(
                peer,
                control,
                self.atoms.atom_pair,
                &X11PropertyData::from_words(pairs)?,
            )
            .map_err(X11SelectionError::from)
            .and_then(|write| self.accepted(&[write]));
        report.reply = match written {
            Ok(true) => X11MultipleServeReply::Written,
            Ok(false) => X11MultipleServeReply::Rejected,
            Err(_) => X11MultipleServeReply::Uncertain,
        };
        self.record_served(report);
        Ok(written?.then_some(control_id))
    }

    /// Policy refusal of pair index before any conversion: nested MULTIPLE, the control or a
    /// session property, a repeated pair, a property aliased by an earlier pair, or the pair cap.
    fn serve_refusal(
        &self,
        pairs: &[u32],
        index: usize,
        control: u32,
    ) -> Option<X11MultipleServeRefusal> {
        let (target, property) = (pairs[2 * index], pairs[2 * index + 1]);
        let earlier = &pairs[..2 * index];
        let reserved = self.atoms.reserved();
        if index >= X11_MULTIPLE_SERVE_MAX_PAIRS {
            Some(X11MultipleServeRefusal::PairLimit)
        } else if target == self.atoms.multiple.id() {
            Some(X11MultipleServeRefusal::Nested)
        } else if property == control {
            Some(X11MultipleServeRefusal::Control)
        } else if reserved.iter().any(|atom| atom.id() == property) {
            Some(X11MultipleServeRefusal::Private)
        } else if earlier
            .chunks_exact(2)
            .any(|pair| pair == [target, property])
        {
            Some(X11MultipleServeRefusal::Duplicate)
        } else if earlier.chunks_exact(2).any(|pair| pair[1] == property) {
            Some(X11MultipleServeRefusal::Alias)
        } else {
            None
        }
    }

    fn record_served(&mut self, report: X11MultipleServeReport) {
        if self.served.len() == X11_MULTIPLE_SERVE_REPORTS {
            self.served.pop_front();
        }
        self.served.push_back(Arc::new(report));
        self.served_changed = true;
    }

    /// Write one target to the requestor property; Refused and PayloadLimit refuse it. A direct
    /// payload above budget is refused. Only a closed connection is an error.
    fn convert(
        &mut self,
        peer: X11PeerWindow,
        serving: &Serving<'_>,
        property: u32,
        target: u32,
        selection: u32,
        budget: usize,
    ) -> Result<Conversion, X11SelectionError> {
        match self.write_target(peer, serving, property, target, selection, budget) {
            Err(error) if self.connection.is_closed() => Err(error),
            Err(_) => Ok(Conversion::Refused),
            Ok(conversion) => Ok(conversion),
        }
    }

    fn write_target(
        &mut self,
        peer: X11PeerWindow,
        serving: &Serving<'_>,
        property: u32,
        target: u32,
        selection: u32,
        budget: usize,
    ) -> Result<Conversion, X11SelectionError> {
        let Some((kind, format, bytes)) = prepare(self.atoms, serving, target, selection) else {
            return Ok(Conversion::Refused);
        };
        if self
            .sends
            .iter()
            .any(|send| send.requestor == peer && send.property.id() == property)
        {
            return Ok(Conversion::Refused);
        }
        let property = self.connection.observed_atom(property)?;
        let chunk = self.connection.maximum_property_bytes();
        if bytes.len() <= chunk {
            if bytes.len() > budget {
                return Ok(Conversion::PayloadLimit);
            }
            let data = property_data(format, &bytes)?;
            let write = self
                .connection
                .change_peer_property(peer, property, kind, &data)?;
            let length = bytes.len();
            return Ok(match self.accepted(&[write])? {
                true => Conversion::Direct(length),
                false => Conversion::Refused,
            });
        }
        if self.sends.len() >= X11_SELECTION_SEND_SLOTS
            || chunk == 0
            || bytes.len().div_ceil(chunk) > X11_SELECTION_SEND_MAX_CHUNKS
        {
            return Ok(Conversion::Refused);
        }
        let length =
            u32::try_from(bytes.len()).map_err(|_| X11SelectionError::Limit("INCR length"))?;
        let marker = X11PropertyData::from_words(vec![length])?;
        // A running send to this requestor already widened the mask and saved the original.
        let active = self.sends.iter().find(|send| send.requestor == peer);
        let (events, mut requests) = match active.map(|send| send.events) {
            Some(events) => (events, Vec::new()),
            None => {
                let events = self.connection.get_peer_event_mask(peer)?.events;
                let wanted = X11EventMask::from_bits(
                    events.bits()
                        | X11EventMask::PROPERTY_CHANGED.bits()
                        | X11EventMask::STRUCTURE.bits(),
                )?;
                (
                    events,
                    vec![self.connection.set_peer_event_mask(peer, wanted)?],
                )
            }
        };
        let widened = !requests.is_empty();
        let accepted = self
            .connection
            .change_peer_property(peer, property, self.atoms.incr, &marker)
            .map_err(X11SelectionError::from)
            .and_then(|write| {
                requests.push(write);
                self.accepted(&requests)
            });
        if !matches!(accepted, Ok(true)) {
            if widened {
                let _ = self.connection.set_peer_event_mask(peer, events);
            }
            return accepted.map(|_| Conversion::Refused);
        }
        let id = X11SelectionSendId(self.next_send);
        self.next_send += 1;
        self.sends.push(Outgoing {
            id,
            requestor: peer,
            property,
            target,
            property_type: kind,
            format,
            data: bytes,
            offset: 0,
            chunks: 0,
            terminated: false,
            deadline: Instant::now() + X11_SELECTION_SEND_TIMEOUT,
            events,
        });
        // Uncollected terminal reports give their slots to new transfers, oldest first.
        while self.sends.len() + self.send_records.len() > X11_SELECTION_SEND_SLOTS {
            self.send_records.pop_front();
        }
        Ok(Conversion::Incremental)
    }

    /// Record ended sends and restore each requestor's original mask once its last INCR send
    /// has ended, as GTK does; a destroyed requestor needs no restoration.
    fn end_sends(&mut self, ended: Vec<Outgoing>, state: X11SelectionSendState) {
        for (index, send) in ended.iter().enumerate() {
            let peer = send.requestor;
            let mut later = self.sends.iter().chain(&ended[index + 1..]);
            if state != X11SelectionSendState::RequestorDestroyed
                && !later.any(|other| other.requestor == peer)
            {
                // Best effort: a requestor destroyed meanwhile only yields an ignored error.
                let _ = self.connection.set_peer_event_mask(peer, send.events);
            }
        }
        for send in ended {
            if self.sends.len() + self.send_records.len() >= X11_SELECTION_SEND_SLOTS {
                self.send_records.pop_front();
            }
            self.send_records.push_back(send.report(state));
        }
    }

    /// Answer the requestor's deletion with the next INCR chunk, the terminator or completion.
    fn advance_send(&mut self, window: u32, property: u32) -> Result<(), X11SelectionError> {
        let Some(index) = self
            .sends
            .iter()
            .position(|send| send.requestor.id() == window && send.property.id() == property)
        else {
            return Ok(());
        };
        if self.sends[index].terminated {
            let send = self.sends.remove(index);
            self.end_sends(vec![send], X11SelectionSendState::Completed);
            return Ok(());
        }
        match self.send_chunk(index) {
            Ok(true) => Ok(()),
            Err(error) if self.connection.is_closed() => Err(error),
            _ => {
                let send = self.sends.remove(index);
                self.end_sends(vec![send], X11SelectionSendState::Failed);
                Ok(())
            }
        }
    }

    fn send_chunk(&mut self, index: usize) -> Result<bool, X11SelectionError> {
        let chunk = self.connection.maximum_property_bytes();
        let send = &mut self.sends[index];
        let end = send.offset.saturating_add(chunk).min(send.data.len());
        let data = property_data(send.format, &send.data[send.offset..end])?;
        send.terminated = send.offset == end;
        if !send.terminated {
            send.chunks += 1;
        }
        send.offset = end;
        let (peer, property, kind) = (send.requestor, send.property, send.property_type);
        let write = self
            .connection
            .change_peer_property(peer, property, kind, &data)?;
        self.accepted(&[write])
    }
}

/// Result of one owner-side conversion into a requestor property.
#[derive(Clone, Copy)]
enum Conversion {
    Refused,
    /// The direct payload exceeded the remaining MULTIPLE budget.
    PayloadLimit,
    Direct(usize),
    Incremental,
}

impl Conversion {
    fn converted(self) -> bool {
        matches!(self, Self::Direct(_) | Self::Incremental)
    }

    fn outcome(self) -> X11MultipleServeOutcome {
        match self {
            Self::Refused => X11MultipleServeOutcome::Refused(X11MultipleServeRefusal::Unavailable),
            Self::PayloadLimit => {
                X11MultipleServeOutcome::Refused(X11MultipleServeRefusal::PayloadLimit)
            }
            Self::Direct(bytes) => X11MultipleServeOutcome::Direct { bytes },
            Self::Incremental => X11MultipleServeOutcome::Incremental,
        }
    }
}

impl Outgoing {
    fn report(&self, state: X11SelectionSendState) -> X11SelectionSendReport {
        X11SelectionSendReport {
            id: self.id,
            requestor: self.requestor.id(),
            property: self.property,
            target: self.target,
            property_type: self.property_type,
            format: self.format,
            total_bytes: self.data.len(),
            sent_bytes: self.offset,
            chunks: self.chunks,
            terminated: self.terminated,
            state,
        }
    }
}

/// Identity of one outgoing INCR transfer within its session.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct X11SelectionSendId(u64);

/// Accepted server writes prove no requestor consumption; Completed means the requestor
/// deleted the zero-length terminator.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11SelectionSendState {
    Active,
    Completed,
    TimedOut,
    Cancelled,
    RequestorDestroyed,
    /// A chunk write or the transfer's SelectionNotify failed.
    Failed,
    /// A terminal Close stopped the transfer.
    Interrupted,
}

/// One outgoing INCR transfer; sent_bytes counts data written, chunks the nonempty writes.
#[derive(Clone, Debug)]
pub struct X11SelectionSendReport {
    pub id: X11SelectionSendId,
    pub requestor: u32,
    pub property: X11Atom,
    pub target: u32,
    pub property_type: X11Atom,
    pub format: u8,
    pub total_bytes: usize,
    pub sent_bytes: usize,
    pub chunks: usize,
    /// The zero-length terminator was written.
    pub terminated: bool,
    pub state: X11SelectionSendState,
}

/// The receive a terminal Close interrupted: a Read's received prefix or a retired MULTIPLE.
#[derive(Clone, Debug)]
pub enum X11SelectionPendingReceive {
    Read {
        selection: X11Atom,
        target: X11Atom,
        time_ms: u32,
        lower_bound: Option<usize>,
        received: Vec<u8>,
    },
    Multiple(X11MultipleReport),
}

/// Everything an explicit Close retired; dropping the last worker handle instead stops the
/// session without any report.
#[derive(Debug)]
pub struct X11SelectionCloseReport {
    /// Interrupted active sends, then terminal reports not yet collected.
    pub sends: Vec<X11SelectionSendReport>,
    pub receive: Option<X11SelectionPendingReceive>,
    pub served_multiple: Vec<Arc<X11MultipleServeReport>>,
    /// Deferred requests still unanswered, refused with property None.
    pub refused_deferred: usize,
    /// Selections still owned; the server clears them when the connection closes.
    pub owned: Vec<X11Atom>,
}

/// Synthesized, offered or answered deferred conversion of target as (type, format,
/// little-endian bytes); an unanswered deferred target is refused.
fn prepare(
    atoms: Atoms,
    serving: &Serving<'_>,
    target: u32,
    selection: u32,
) -> Option<(X11Atom, u8, Vec<u8>)> {
    let offer = &serving.offer;
    let storable = selection == atoms.clipboard.id() && serving.storable;
    let mut synthesized = vec![atoms.targets, atoms.timestamp, atoms.multiple];
    if storable {
        synthesized.extend([atoms.save_targets, atoms.target_sizes]);
    }
    if target == atoms.targets.id() {
        let offered = offer.targets.iter().map(|entry| entry.target);
        let ids = synthesized
            .into_iter()
            .chain(offered)
            .chain(offer.deferred.iter().copied())
            .map(X11Atom::id);
        return Some((atoms.atom, FORMAT_WORDS, words(ids)));
    }
    if target == atoms.timestamp.id() {
        return Some((atoms.integer, FORMAT_WORDS, words([serving.time_ms])));
    }
    if storable && target == atoms.save_targets.id() {
        return Some((atoms.null, FORMAT_WORDS, Vec::new()));
    }
    if storable && target == atoms.target_sizes.id() {
        let count = (synthesized.len() + offer.targets.len() + offer.deferred.len()) as u32;
        let mut sizes = vec![
            atoms.targets.id(),
            count * WORD_BYTES as u32,
            atoms.timestamp.id(),
            WORD_BYTES as u32,
            atoms.multiple.id(),
            0,
            atoms.save_targets.id(),
            STORE_SIDE_EFFECT_SIZE,
            atoms.target_sizes.id(),
            count * 2 * WORD_BYTES as u32,
        ];
        for entry in &offer.targets {
            sizes.extend([entry.target.id(), entry.data.bytes.len() as u32]);
        }
        for deferred in &offer.deferred {
            sizes.extend([deferred.id(), UNKNOWN_TARGET_SIZE]);
        }
        return Some((atoms.atom, FORMAT_WORDS, words(sizes)));
    }
    let answered = offer
        .deferred
        .iter()
        .any(|deferred| deferred.id() == target)
        .then_some(serving.answers)
        .unwrap_or_default();
    offer
        .targets
        .iter()
        .chain(answered)
        .find(|entry| entry.target.id() == target)
        .map(|entry| {
            let data = &entry.data;
            (entry.property_type, data.format.bits(), data.bytes.clone())
        })
}

fn words(values: impl IntoIterator<Item = u32>) -> Vec<u8> {
    values.into_iter().flat_map(u32::to_le_bytes).collect()
}

fn le_word(unit: &[u8]) -> u32 {
    u32::from_le_bytes([unit[0], unit[1], unit[2], unit[3]])
}

fn property_data(format: u8, bytes: &[u8]) -> Result<X11PropertyData, X11Error> {
    match format {
        8 => X11PropertyData::from_bytes(bytes.to_vec()),
        16 => X11PropertyData::from_shorts(
            bytes
                .chunks_exact(2)
                .map(|unit| u16::from_le_bytes([unit[0], unit[1]]))
                .collect(),
        ),
        _ => X11PropertyData::from_words(bytes.chunks_exact(WORD_BYTES).map(le_word).collect()),
    }
}

/// Server timestamps wrap; a time at most half the range ahead counts as later.
fn time_at_or_after(time: u32, previous: u32) -> bool {
    time.wrapping_sub(previous) < 1 << (u32::BITS - 1)
}

/// Worker job; connection-local atoms come from earlier InternAtom replies.
#[derive(Debug)]
pub enum X11SelectionOperation {
    Owns(X11Atom),
    ReleaseOwned(X11Atom),
    /// Install an offer with a nonzero native timestamp, replacing a previous local offer.
    Claim {
        selection: X11Atom,
        offer: Arc<X11SelectionOffer>,
        time_ms: u32,
    },
    /// Convert one target; reads run one at a time while the worker keeps serving.
    Read {
        selection: X11Atom,
        target: X11Atom,
        time_ms: u32,
        timeout: Duration,
    },
    /// Hand the owned CLIPBOARD offer to the clipboard manager with SAVE_TARGETS.
    Store {
        time_ms: u32,
        timeout: Duration,
        targets: X11SelectionStoreTargets,
    },
    /// Advertise (Some) or withdraw (None) SAVE_TARGETS for an owned selection at once.
    SetStoreTargets {
        selection: X11Atom,
        targets: Option<X11SelectionStoreTargets>,
    },
    /// Converted deferred targets for a notice serial; absent targets are refused.
    Answer {
        serial: u64,
        values: Vec<X11SelectionLargeTarget>,
    },
    InternAtom(X11AtomName),
    AtomName(X11Atom),
    AtomNameId(u32),
    /// The X server's current time, read as GDK does from a property change on the window.
    ServerTime,
    /// Requestor MULTIPLE; it shares the single receive slot with Read.
    ReadMultiple(X11MultipleRequest),
    /// Stop the active Read or MULTIPLE; false when no receive was active.
    CancelReceive,
    /// Observe active sends and collect terminal send reports.
    Sends,
    CancelSend(X11SelectionSendId),
    /// Terminal: retire everything into a report, then complete later jobs with Closed.
    Close,
}

#[derive(Debug)]
pub enum X11SelectionReply {
    Owns(bool),
    ReleasedOwned(bool),
    Claimed(X11SelectionClaimReport),
    Value(X11SelectionValue),
    Atom(X11Atom),
    AtomName(X11AtomName),
    Stored(X11SelectionStoreReport),
    StoreTargetsSet(bool),
    Answered(bool),
    ServerTime(u32),
    Multiple(X11MultipleReport),
    ReceiveCancelled(bool),
    Sends(Vec<X11SelectionSendReport>),
    SendCancelled(bool),
    Closed(X11SelectionCloseReport),
}

#[derive(Debug)]
pub struct X11SelectionSubmissionError {
    pub error: X11SelectionError,
}

/// A checked submission the worker did not accept, with the exact operation it refused.
#[derive(Debug)]
pub struct X11SelectionRejected {
    pub operation: X11SelectionOperation,
    pub error: X11SelectionError,
}

type Outcome = Result<X11SelectionReply, X11SelectionError>;

enum Slot {
    Pending(Option<Waker>),
    Ready(Outcome),
    Taken,
}

/// Sticky scheduling faults of one completion: a caller waker panicked when cloned, woken or
/// dropped. The worker and the stored outcome survive; a lost wake may need an explicit repoll.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct X11SchedulingDiagnosis {
    pub clone_panicked: bool,
    pub wake_panicked: bool,
    pub drop_panicked: bool,
}

impl X11SchedulingDiagnosis {
    pub fn is_clean(&self) -> bool {
        *self == Self::default()
    }
}

struct CompletionState {
    slot: Slot,
    diagnosis: X11SchedulingDiagnosis,
}

type Completion = Arc<Mutex<CompletionState>>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Caller waker code runs outside every lock; an unwind from it is contained and reported.
fn guarded<T>(action: impl FnOnce() -> T) -> Option<T> {
    catch_unwind(AssertUnwindSafe(action)).ok()
}

fn wake_guarded(waker: Waker) -> bool {
    guarded(|| waker.wake()).is_some()
}

/// Drop a replaced or unused waker outside the lock, recording a panicking drop.
fn dispose(completion: &Completion, waker: Option<Waker>) {
    if let Some(waker) = waker {
        if guarded(|| drop(waker)).is_none() {
            lock(completion).diagnosis.drop_panicked = true;
        }
    }
}

/// Take a finished outcome: Some(Some) once, Some(None) after it was taken, None while pending.
fn take_finished(state: &mut CompletionState) -> Option<Option<Outcome>> {
    match std::mem::replace(&mut state.slot, Slot::Taken) {
        Slot::Ready(outcome) => Some(Some(outcome)),
        Slot::Taken => Some(None),
        pending => {
            state.slot = pending;
            None
        }
    }
}

/// Ready-first poll: the waker is cloned outside the lock and an outcome that arrived meanwhile
/// is returned at once; a panicking clone keeps the slot untouched and sets clone_panicked.
fn poll_completion(completion: &Completion, context: &mut Context<'_>) -> Poll<Option<Outcome>> {
    if let Some(finished) = take_finished(&mut lock(completion)) {
        return Poll::Ready(finished);
    }
    let cloned = guarded(|| context.waker().clone());
    let mut state = lock(completion);
    if cloned.is_none() {
        state.diagnosis.clone_panicked = true;
    }
    if let Some(finished) = take_finished(&mut state) {
        drop(state);
        dispose(completion, cloned);
        return Poll::Ready(finished);
    }
    let stale = match (&mut state.slot, cloned) {
        (Slot::Pending(waker), Some(cloned)) => waker.replace(cloned),
        _ => None,
    };
    drop(state);
    dispose(completion, stale);
    Poll::Pending
}

/// Completes its future once; dropping it unanswered completes the future with Closed.
struct Responder(Completion);

impl Responder {
    fn finish(self, outcome: Outcome) {
        self.complete(outcome);
    }

    fn complete(&self, outcome: Outcome) {
        let waker = {
            let mut state = lock(&self.0);
            let Slot::Pending(waker) = &mut state.slot else {
                return;
            };
            let waker = waker.take();
            state.slot = Slot::Ready(outcome);
            waker
        };
        if let Some(waker) = waker {
            if !wake_guarded(waker) {
                lock(&self.0).diagnosis.wake_panicked = true;
            }
        }
    }
}

impl Drop for Responder {
    fn drop(&mut self) {
        self.complete(Err(X11SelectionError::Closed));
    }
}

/// Worker-wide identity of one accepted job, in admission order.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct X11SelectionJobId(u64);

struct Job {
    id: X11SelectionJobId,
    operation: X11SelectionOperation,
    responder: Responder,
}

struct Queue {
    jobs: VecDeque<Job>,
    /// Terminal error once the worker stopped accepting jobs.
    closed: Option<X11SelectionError>,
    next_id: u64,
}

/// Notices published by the worker for its single UI-thread consumer.
struct Notices {
    pending: VecDeque<X11SelectionNotice>,
    waker: Option<Waker>,
}

struct Shared {
    queue: Mutex<Queue>,
    changed: Condvar,
    notices: Mutex<Notices>,
    served: Mutex<Vec<Arc<X11MultipleServeReport>>>,
}

impl Shared {
    fn publish(&self, notices: Vec<X11SelectionNotice>) {
        if notices.is_empty() {
            return;
        }
        let waker = {
            let mut published = lock(&self.notices);
            published.pending.extend(notices);
            published.waker.take()
        };
        if let Some(waker) = waker {
            wake_guarded(waker);
        }
    }

    /// Withdraw a still queued job, completing it with Cancelled outside the queue lock.
    fn cancel(&self, id: X11SelectionJobId, completion: &Completion) -> X11SelectionCancel {
        let job = {
            let mut queue = lock(&self.queue);
            let index = queue.jobs.iter().position(|job| job.id == id);
            index.and_then(|index| queue.jobs.remove(index))
        };
        if let Some(job) = job {
            job.responder.finish(Err(X11SelectionError::Cancelled));
            return X11SelectionCancel::Cancelled;
        }
        match lock(completion).slot {
            Slot::Pending(_) => X11SelectionCancel::Running,
            Slot::Ready(_) | Slot::Taken => X11SelectionCancel::Finished,
        }
    }
}

/// Stop admission and complete every queued job with the terminal error; a waiting notice
/// consumer then observes the end of its stream.
fn terminate(shared: &Shared, error: X11SelectionError) {
    let (error, jobs) = {
        let mut queue = lock(&shared.queue);
        let error = queue.closed.get_or_insert(error).clone();
        (error, std::mem::take(&mut queue.jobs))
    };
    shared.changed.notify_all();
    let waker = lock(&shared.notices).waker.take();
    if let Some(waker) = waker {
        wake_guarded(waker);
    }
    for job in jobs {
        job.responder.finish(Err(error.clone()));
    }
}

/// Terminates the worker when the last handle drops or the worker thread exits or unwinds.
struct Terminator(Arc<Shared>);

impl Drop for Terminator {
    fn drop(&mut self) {
        terminate(&self.0, X11SelectionError::Closed);
    }
}

/// Handle to the thread owning one session; it stops when the last handle drops.
#[derive(Clone)]
pub struct X11SelectionWorker {
    handle: Arc<Terminator>,
}

impl X11SelectionWorker {
    /// Spawn the worker; a factory error completes every accepted job with that error.
    pub fn with_factory<F>(factory: F) -> Result<Self, X11SelectionError>
    where
        F: FnOnce() -> Result<X11SelectionSession, X11SelectionError> + Send + 'static,
    {
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue {
                jobs: VecDeque::new(),
                closed: None,
                next_id: 0,
            }),
            changed: Condvar::new(),
            notices: Mutex::new(Notices {
                pending: VecDeque::new(),
                waker: None,
            }),
            served: Mutex::new(Vec::new()),
        });
        let running = Terminator(Arc::clone(&shared));
        thread::Builder::new()
            .name("hex-toolkit-x11-selection".into())
            .spawn(move || match factory() {
                Ok(session) => run(&running.0, session),
                Err(error) => terminate(&running.0, error),
            })
            .map_err(|error| X11SelectionError::Spawn(Arc::new(error)))?;
        Ok(Self {
            handle: Arc::new(Terminator(shared)),
        })
    }

    /// Queue one job; it fails only after the worker stopped.
    pub fn submit(
        &self,
        operation: X11SelectionOperation,
    ) -> Result<X11SelectionFuture, X11SelectionSubmissionError> {
        match self.admit(operation, false) {
            Ok((_, completion)) => Ok(X11SelectionFuture(completion)),
            Err(rejected) => Err(X11SelectionSubmissionError {
                error: rejected.error,
            }),
        }
    }

    /// Checked admission: a stopped worker, X11_SELECTION_QUEUE_LIMIT queued jobs or a failed
    /// queue allocation return the exact operation; nothing is retried.
    pub fn try_submit(
        &self,
        operation: X11SelectionOperation,
    ) -> Result<X11SelectionTicket, X11SelectionRejected> {
        let (id, completion) = self.admit(operation, true)?;
        Ok(X11SelectionTicket {
            id,
            completion,
            shared: Arc::clone(&self.handle.0),
            collected: false,
        })
    }

    fn admit(
        &self,
        operation: X11SelectionOperation,
        checked: bool,
    ) -> Result<(X11SelectionJobId, Completion), X11SelectionRejected> {
        let shared = &self.handle.0;
        let mut queue = lock(&shared.queue);
        let refusal = if let Some(error) = &queue.closed {
            Some(error.clone())
        } else if checked && queue.jobs.len() >= X11_SELECTION_QUEUE_LIMIT {
            Some(X11SelectionError::Backpressure)
        } else if checked && queue.jobs.try_reserve(1).is_err() {
            Some(X11SelectionError::Limit("selection job queue allocation"))
        } else {
            None
        };
        if let Some(error) = refusal {
            return Err(X11SelectionRejected { operation, error });
        }
        let id = X11SelectionJobId(queue.next_id);
        queue.next_id += 1;
        let completion = Arc::new(Mutex::new(CompletionState {
            slot: Slot::Pending(None),
            diagnosis: X11SchedulingDiagnosis::default(),
        }));
        queue.jobs.push_back(Job {
            id,
            operation,
            responder: Responder(Arc::clone(&completion)),
        });
        drop(queue);
        shared.changed.notify_one();
        Ok((id, completion))
    }

    /// Notice stream for the UI thread; it does not keep the worker alive.
    pub fn notices(&self) -> X11SelectionNotices {
        X11SelectionNotices(Arc::clone(&self.handle.0))
    }

    /// The latest owner-side MULTIPLE reports, oldest first, published by the worker before
    /// it answers later jobs; they remain readable after the worker stopped.
    pub fn served_multiple(&self) -> Vec<Arc<X11MultipleServeReport>> {
        lock(&self.handle.0.served).clone()
    }
}

/// Deferred-request and selection-loss notices in worker order; one consumer polls at a time.
#[derive(Clone)]
pub struct X11SelectionNotices(Arc<Shared>);

impl X11SelectionNotices {
    /// Next notice, or None once the worker stopped and every notice was taken.
    pub fn next(&self) -> impl Future<Output = Option<X11SelectionNotice>> + 'static {
        let shared = Arc::clone(&self.0);
        std::future::poll_fn(move |context| {
            let mut notices = lock(&shared.notices);
            if let Some(notice) = notices.pending.pop_front() {
                return Poll::Ready(Some(notice));
            }
            if lock(&shared.queue).closed.is_some() {
                return Poll::Ready(None);
            }
            notices.waker = Some(context.waker().clone());
            Poll::Pending
        })
    }
}

/// Result of one submitted job; dropping it does not cancel the job.
pub struct X11SelectionFuture(Completion);

impl Future for X11SelectionFuture {
    type Output = Outcome;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        match poll_completion(&self.0, context) {
            Poll::Ready(Some(outcome)) => Poll::Ready(outcome),
            Poll::Ready(None) => panic!("X11SelectionFuture polled after completion"),
            Poll::Pending => Poll::Pending,
        }
    }
}

/// What cancelling a ticket found: the job was still queued and is withdrawn, it already
/// started (native effects may follow), or its outcome exists.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11SelectionCancel {
    Cancelled,
    Running,
    Finished,
}

/// A once-owned ticket was polled again after it returned its outcome.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11SelectionCollectError {
    AlreadyCollected,
}

/// Collected outcome of one job; diagnosis is sampled when the outcome is taken.
#[derive(Debug)]
pub struct X11SelectionCompletion {
    pub id: X11SelectionJobId,
    pub outcome: Outcome,
    pub diagnosis: X11SchedulingDiagnosis,
}

/// Once-owned result of one checked submission. Cancellation withdraws only a queued job, and
/// dropping the ticket does the same; a running job keeps its native effects.
pub struct X11SelectionTicket {
    id: X11SelectionJobId,
    completion: Completion,
    shared: Arc<Shared>,
    collected: bool,
}

impl fmt::Debug for X11SelectionTicket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("X11SelectionTicket")
            .field("id", &self.id)
            .field("collected", &self.collected)
            .finish()
    }
}

impl X11SelectionTicket {
    pub fn id(&self) -> X11SelectionJobId {
        self.id
    }

    pub fn cancel(&self) -> X11SelectionCancel {
        self.shared.cancel(self.id, &self.completion)
    }

    /// Current sticky diagnosis, including faults after the outcome was collected.
    pub fn diagnosis(&self) -> X11SchedulingDiagnosis {
        lock(&self.completion).diagnosis
    }
}

impl Future for X11SelectionTicket {
    type Output = Result<X11SelectionCompletion, X11SelectionCollectError>;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        if self.collected {
            return Poll::Ready(Err(X11SelectionCollectError::AlreadyCollected));
        }
        match poll_completion(&self.completion, context) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(outcome) => {
                self.collected = true;
                let Some(outcome) = outcome else {
                    return Poll::Ready(Err(X11SelectionCollectError::AlreadyCollected));
                };
                Poll::Ready(Ok(X11SelectionCompletion {
                    id: self.id,
                    outcome,
                    diagnosis: self.diagnosis(),
                }))
            }
        }
    }
}

impl Drop for X11SelectionTicket {
    fn drop(&mut self) {
        if !self.collected {
            self.cancel();
        }
    }
}

/// Which waiting slot an accepted operation occupies until the session finishes it.
fn slot_of(operation: &X11SelectionOperation) -> Option<WaitSlot> {
    match operation {
        X11SelectionOperation::Read { .. } | X11SelectionOperation::ReadMultiple(_) => {
            Some(WaitSlot::Receive)
        }
        X11SelectionOperation::Store { .. } => Some(WaitSlot::Store),
        X11SelectionOperation::ServerTime => Some(WaitSlot::Time),
        _ => None,
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum WaitSlot {
    Receive,
    Store,
    Time,
}

/// Responders of jobs whose replies arrive through later events.
#[derive(Default)]
struct Waiting {
    receive: Option<Responder>,
    store: Option<Responder>,
    time: Option<Responder>,
}

impl Waiting {
    fn get(&mut self, slot: WaitSlot) -> &mut Option<Responder> {
        match slot {
            WaitSlot::Receive => &mut self.receive,
            WaitSlot::Store => &mut self.store,
            WaitSlot::Time => &mut self.time,
        }
    }

    fn any(&self) -> bool {
        self.receive.is_some() || self.store.is_some() || self.time.is_some()
    }

    /// Hand finished session results to their responders.
    fn deliver(&mut self, session: &mut X11SelectionSession) {
        if let Some(result) = session.read_result.take() {
            if let Some(responder) = self.receive.take() {
                responder.finish(result.map(X11SelectionReply::Value));
            }
        }
        if let Some(report) = session.multiple_result.take() {
            if let Some(responder) = self.receive.take() {
                responder.finish(Ok(X11SelectionReply::Multiple(report)));
            }
        }
        if let Some(server_time) = session.time_result.take() {
            if let Some(responder) = self.time.take() {
                responder.finish(Ok(X11SelectionReply::ServerTime(server_time)));
            }
        }
        if let Some(outcome) = session.store_outcome.take() {
            if let Some(responder) = self.store.take() {
                let report = X11SelectionStoreReport { outcome };
                responder.finish(Ok(X11SelectionReply::Stored(report)));
            }
        }
    }
}

/// Next runnable job: the queue front unless its slot is busy; a queued Close overtakes jobs
/// waiting for a busy slot. None with busy set returns to pumping.
fn next_job(shared: &Shared, waiting: &Waiting, busy: bool) -> Option<(Option<Job>, bool)> {
    let mut queue = lock(&shared.queue);
    loop {
        if queue.closed.is_some() {
            return None;
        }
        let blocked = match queue.jobs.front().map(|job| slot_of(&job.operation)) {
            None => true,
            Some(Some(WaitSlot::Receive)) => waiting.receive.is_some(),
            Some(Some(WaitSlot::Store)) => waiting.store.is_some(),
            Some(Some(WaitSlot::Time)) => waiting.time.is_some(),
            Some(None) => false,
        };
        let closing = |job: &Job| matches!(job.operation, X11SelectionOperation::Close);
        let index = if blocked {
            queue.jobs.iter().position(closing)
        } else {
            Some(0)
        };
        if let Some(index) = index {
            let job = queue.jobs.remove(index);
            return Some((job, !queue.jobs.is_empty()));
        }
        if busy {
            return Some((None, false));
        }
        queue = shared
            .changed
            .wait(queue)
            .unwrap_or_else(PoisonError::into_inner);
    }
}

/// Run jobs in FIFO order, pumping events between them while anything needs the connection.
/// A Read or MULTIPLE, Store or ServerTime waits at the queue front while its slot is busy.
fn run(shared: &Shared, mut session: X11SelectionSession) {
    let mut waiting = Waiting::default();
    let mut failure = None;
    loop {
        shared.publish(std::mem::take(&mut session.notices));
        if session.served_changed {
            session.served_changed = false;
            *lock(&shared.served) = session.served.iter().cloned().collect();
        }
        if failure.is_some() || session.connection.is_closed() {
            let error = failure.unwrap_or(X11SelectionError::Closed);
            if session.multiple.is_some() {
                session.finish_multiple(X11MultipleStatus::Failed(error.clone()));
            }
            waiting.deliver(&mut session);
            for responder in [waiting.receive, waiting.store, waiting.time] {
                if let Some(responder) = responder {
                    responder.finish(Err(error.clone()));
                }
            }
            return terminate(shared, error);
        }
        waiting.deliver(&mut session);
        if session.closing {
            return terminate(shared, X11SelectionError::Closed);
        }
        let busy = waiting.any() || session.busy();
        let Some((job, more)) = next_job(shared, &waiting, busy) else {
            return;
        };
        if let Some(job) = job {
            let slot = slot_of(&job.operation);
            match (session.execute(job.operation), slot) {
                (Ok(Some(reply)), _) => job.responder.finish(Ok(reply)),
                (Ok(None), Some(slot)) => *waiting.get(slot) = Some(job.responder),
                (Ok(None), None) => job.responder.finish(Err(X11SelectionError::Closed)),
                (Err(error), _) => job.responder.finish(Err(error)),
            }
        }
        if !session.closing && (waiting.any() || session.busy()) {
            let timeout = if more { Duration::ZERO } else { PUMP_INTERVAL };
            failure = session.pump(timeout).err();
        }
    }
}
