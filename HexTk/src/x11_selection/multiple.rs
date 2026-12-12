//! Module: hex_toolkit::x11_selection::multiple
//! Purpose: Requestor-side ICCCM MULTIPLE reads and owner-side MULTIPLE serve reports.
//! Created: 2026-11-30
//! Architecture: Extends the parent session. A requestor MULTIPLE preflights caller pairs, writes
//! the ATOM_PAIR parameter list, converts MULTIPLE and correlates the owner's reply list before
//! reading each child as a direct value or an INCR transfer; it shares the session's single
//! receive slot with Read. Retirement keeps completed values and partial prefixes and
//! quarantines child properties a late owner may still write. Owner-side serving records one
//! immutable report per MULTIPLE request, including an unprocessed suffix after a failure.

use super::{
    FORMAT_WORDS, MAX_X11_PROPERTY_BYTES, MAX_X11_SELECTION_BYTES, WORD_BYTES, X11Atom,
    X11PropertyData, X11SelectionError, X11SelectionNotifyEvent, X11SelectionSession,
    X11SelectionValue, le_word,
};
use std::time::{Duration, Instant};

/// Pairs one requestor MULTIPLE may name.
pub const X11_MULTIPLE_MAX_PAIRS: usize = 32;
pub const X11_MULTIPLE_CHILD_MAX_BYTES: usize = MAX_X11_SELECTION_BYTES;
/// GetProperty reads one child may need, including the INCR marker and terminator.
pub const X11_MULTIPLE_CHILD_MAX_READS: usize = 128;
pub const X11_MULTIPLE_CHILD_MAX_CHUNKS: usize = 64;
pub const X11_MULTIPLE_MAX_BYTES: usize = 4 * MAX_X11_SELECTION_BYTES;
pub const X11_MULTIPLE_MAX_READS: usize = 512;
pub const X11_MULTIPLE_MAX_CHUNKS: usize = 256;
/// Child properties kept from reuse after interrupted MULTIPLE reads; the oldest leaves first.
pub const X11_MULTIPLE_QUARANTINE_LIMIT: usize = 32;
/// Pairs an owner converts per MULTIPLE request; later pairs are refused with PairLimit.
pub const X11_MULTIPLE_SERVE_MAX_PAIRS: usize = 32;
/// Aggregate direct payload one served MULTIPLE writes; INCR children do not count.
pub const X11_MULTIPLE_SERVE_MAX_DIRECT_BYTES: usize = 256 * 1024;
/// Owner-side MULTIPLE reports a session keeps for diagnostics.
pub const X11_MULTIPLE_SERVE_REPORTS: usize = 8;

/// Why an owner refused one MULTIPLE pair before or during conversion.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11MultipleServeRefusal {
    /// The target is not offered or its conversion was rejected.
    Unavailable,
    Nested,
    /// The pair names the MULTIPLE control property.
    Control,
    /// The pair names one of the session's own reserved properties.
    Private,
    Duplicate,
    /// An earlier pair already names this property for another target.
    Alias,
    PairLimit,
    PayloadLimit,
}

/// One served pair. Uncertain: the connection failed while it was written; Unprocessed pairs
/// form the suffix that was never attempted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11MultipleServeOutcome {
    Direct { bytes: usize },
    Incremental,
    Refused(X11MultipleServeRefusal),
    Uncertain,
    Unprocessed,
}

impl X11MultipleServeOutcome {
    pub fn converted(self) -> bool {
        matches!(self, Self::Direct { .. } | Self::Incremental)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11MultipleServedPair {
    pub target: u32,
    pub property: u32,
    pub outcome: X11MultipleServeOutcome,
}

/// The rewritten pair list: written and accepted, rejected by the server, failed in transit
/// (Uncertain) or never written because a pair failed first.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11MultipleServeReply {
    Written,
    Rejected,
    Uncertain,
    NotWritten,
}

/// Immutable owner-side record of one MULTIPLE request. Accepted writes do not prove that the
/// requestor read them.
#[derive(Debug)]
pub struct X11MultipleServeReport {
    pub requestor: u32,
    pub selection: u32,
    pub time_ms: u32,
    pub control: u32,
    pub pairs: Vec<X11MultipleServedPair>,
    pub reply: X11MultipleServeReply,
}

impl X11MultipleServeReport {
    /// Pairs whose conversion was decided or attempted, in request order.
    pub fn processed(&self) -> &[X11MultipleServedPair] {
        &self.pairs[..self.pairs.len() - self.unprocessed().len()]
    }

    pub fn unprocessed(&self) -> &[X11MultipleServedPair] {
        let start = self
            .pairs
            .iter()
            .position(|pair| pair.outcome == X11MultipleServeOutcome::Unprocessed)
            .unwrap_or(self.pairs.len());
        &self.pairs[start..]
    }
}

/// One requested child: the target and the caller's own property receiving it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11MultiplePair {
    pub target: X11Atom,
    pub property: X11Atom,
}

/// Ordered requestor MULTIPLE; the session writes the pairs to its own control property.
/// Child parameter properties are not supported.
#[derive(Clone, Debug)]
pub struct X11MultipleRequest {
    pub selection: X11Atom,
    pub pairs: Vec<X11MultiplePair>,
    pub time_ms: u32,
    pub timeout: Duration,
}

/// Refusal before any native effect; index names the first offending pair.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11MultiplePreflight {
    Empty,
    TooManyPairs {
        pairs: usize,
    },
    /// The selection atom belongs to another connection.
    ForeignSelection,
    Foreign {
        index: usize,
    },
    /// The target is MULTIPLE itself.
    Nested {
        index: usize,
    },
    /// The property is the session's control, read, store or timestamp property.
    Reserved {
        index: usize,
    },
    Aliased {
        index: usize,
    },
    Quarantined {
        index: usize,
    },
    /// The timeout cannot be represented as a deadline.
    Timeout,
    /// The child receive log could not be reserved.
    Allocation,
}

/// Retired child. Interrupted keeps an unfinished INCR prefix; Failed keeps the bytes received
/// before its error; Unanswered children never got a correlated owner answer.
#[derive(Clone, Debug)]
pub enum X11MultipleChildOutcome {
    Value(X11SelectionValue),
    Refused,
    Failed {
        error: X11SelectionError,
        prefix: Vec<u8>,
    },
    Interrupted {
        kind: Option<(X11Atom, u8)>,
        lower_bound: usize,
        prefix: Vec<u8>,
    },
    Unanswered,
}

#[derive(Clone, Debug)]
pub struct X11MultipleChild {
    pub pair: X11MultiplePair,
    pub outcome: X11MultipleChildOutcome,
    pub reads: usize,
    pub chunks: usize,
}

#[derive(Clone, Debug)]
pub enum X11MultipleStatus {
    /// Every child reached a value, refusal or failure.
    Completed,
    /// The owner answered the MULTIPLE conversion with property None.
    OwnerRefused,
    TimedOut,
    Cancelled,
    Closed,
    Failed(X11SelectionError),
}

/// Once-delivered MULTIPLE result. control_acknowledged: the session deleted its control list
/// after every child ended; interrupted reads leave it for the owner.
#[derive(Clone, Debug)]
pub struct X11MultipleReport {
    pub request: X11MultipleRequest,
    pub status: X11MultipleStatus,
    pub children: Vec<X11MultipleChild>,
    pub control_acknowledged: bool,
    /// Child properties this retirement quarantined.
    pub quarantined: Vec<X11Atom>,
}

enum ChildState {
    Unanswered,
    Refused,
    Incremental {
        lower_bound: usize,
        kind: Option<(X11Atom, u8)>,
        bytes: Vec<u8>,
    },
    Done(X11SelectionValue),
    Failed {
        error: X11SelectionError,
        prefix: Vec<u8>,
    },
}

struct Child {
    pair: X11MultiplePair,
    state: ChildState,
    reads: usize,
    chunks: usize,
}

impl Child {
    fn terminal(&self) -> bool {
        matches!(
            self.state,
            ChildState::Refused | ChildState::Done(_) | ChildState::Failed { .. }
        )
    }

    fn fail(&mut self, error: X11SelectionError) {
        let prefix = match &mut self.state {
            ChildState::Incremental { bytes, .. } => std::mem::take(bytes),
            _ => Vec::new(),
        };
        self.state = ChildState::Failed { error, prefix };
    }
}

#[derive(Default)]
struct Totals {
    reads: usize,
    chunks: usize,
    bytes: usize,
}

pub(super) struct ActiveMultiple {
    request: X11MultipleRequest,
    pub(super) deadline: Instant,
    answered: bool,
    children: Vec<Child>,
    totals: Totals,
}

/// Apply one property read to a child: a direct value or INCR marker first, then INCR chunks
/// and the terminator. An error fails only this child.
fn absorb(
    child: &mut Child,
    totals: &mut Totals,
    incr: X11Atom,
    (kind, format, bytes): (X11Atom, u8, Vec<u8>),
) -> Result<(), X11SelectionError> {
    match &mut child.state {
        ChildState::Unanswered if kind != incr => {
            totals.bytes += bytes.len();
            child.state = ChildState::Done(X11SelectionValue {
                property_type: kind,
                format,
                bytes,
            });
        }
        ChildState::Unanswered => {
            if format != FORMAT_WORDS || bytes.len() != WORD_BYTES {
                return Err(X11SelectionError::Invalid("INCR lower-bound property"));
            }
            let lower_bound = le_word(&bytes) as usize;
            if lower_bound > X11_MULTIPLE_CHILD_MAX_BYTES {
                return Err(X11SelectionError::Limit("INCR lower bound"));
            }
            child.state = ChildState::Incremental {
                lower_bound,
                kind: None,
                bytes: Vec::new(),
            };
        }
        ChildState::Incremental {
            lower_bound,
            kind: prior,
            bytes: received,
        } => {
            if kind == incr || prior.is_some_and(|prior| prior != (kind, format)) {
                return Err(X11SelectionError::Invalid("INCR type/format changed"));
            }
            *prior = Some((kind, format));
            if bytes.is_empty() {
                if received.len() < *lower_bound {
                    return Err(X11SelectionError::Invalid("INCR shorter than lower bound"));
                }
                let bytes = std::mem::take(received);
                child.state = ChildState::Done(X11SelectionValue {
                    property_type: kind,
                    format,
                    bytes,
                });
                return Ok(());
            }
            child.chunks += 1;
            totals.chunks += 1;
            if child.chunks > X11_MULTIPLE_CHILD_MAX_CHUNKS
                || totals.chunks > X11_MULTIPLE_MAX_CHUNKS
            {
                return Err(X11SelectionError::Limit("MULTIPLE INCR chunks"));
            }
            if received.len() + bytes.len() > X11_MULTIPLE_CHILD_MAX_BYTES
                || totals.bytes + bytes.len() > X11_MULTIPLE_MAX_BYTES
            {
                return Err(X11SelectionError::Limit("MULTIPLE received bytes"));
            }
            totals.bytes += bytes.len();
            received.extend_from_slice(&bytes);
        }
        _ => {}
    }
    Ok(())
}

impl X11SelectionSession {
    /// Pure checks of caller pairs against this session's atoms, reserved properties and
    /// quarantine; returns the deadline.
    fn preflight_multiple(
        &self,
        request: &X11MultipleRequest,
    ) -> Result<Instant, X11MultiplePreflight> {
        let pairs = &request.pairs;
        if pairs.is_empty() {
            return Err(X11MultiplePreflight::Empty);
        }
        if pairs.len() > X11_MULTIPLE_MAX_PAIRS {
            return Err(X11MultiplePreflight::TooManyPairs { pairs: pairs.len() });
        }
        if self.connection.validate_atom(request.selection).is_err() {
            return Err(X11MultiplePreflight::ForeignSelection);
        }
        let reserved = self.atoms.reserved();
        for (index, pair) in pairs.iter().enumerate() {
            let foreign = self.connection.validate_atom(pair.target).is_err()
                || self.connection.validate_atom(pair.property).is_err();
            if foreign {
                return Err(X11MultiplePreflight::Foreign { index });
            }
            if pair.target == self.atoms.multiple {
                return Err(X11MultiplePreflight::Nested { index });
            }
            if reserved.contains(&pair.property) {
                return Err(X11MultiplePreflight::Reserved { index });
            }
            if pairs[..index]
                .iter()
                .any(|earlier| earlier.property == pair.property)
            {
                return Err(X11MultiplePreflight::Aliased { index });
            }
            if self.quarantine.contains(&pair.property) {
                return Err(X11MultiplePreflight::Quarantined { index });
            }
        }
        Instant::now()
            .checked_add(request.timeout)
            .ok_or(X11MultiplePreflight::Timeout)
    }

    /// Delete the child properties and write the pair list, confirming both with a barrier
    /// before the MULTIPLE conversion; only a confirmed conversion becomes the active receive.
    pub(super) fn begin_multiple(
        &mut self,
        request: X11MultipleRequest,
    ) -> Result<(), X11SelectionError> {
        let deadline = self
            .preflight_multiple(&request)
            .map_err(X11SelectionError::Preflight)?;
        let mut children = Vec::new();
        children
            .try_reserve_exact(request.pairs.len())
            .map_err(|_| X11SelectionError::Preflight(X11MultiplePreflight::Allocation))?;
        let peer = self.connection.peer_window(self.window.id())?;
        let mut writes = Vec::with_capacity(request.pairs.len() + 1);
        for pair in &request.pairs {
            writes.push(self.connection.delete_property(peer, pair.property)?);
        }
        let words = request
            .pairs
            .iter()
            .flat_map(|pair| [pair.target.id(), pair.property.id()])
            .collect();
        let control = self.atoms.control;
        writes.push(self.connection.change_property(
            self.window,
            control,
            self.atoms.atom_pair,
            &X11PropertyData::from_words(words)?,
        )?);
        self.confirm(&writes)?;
        let conversion = self.connection.convert_selection(
            self.window,
            request.selection,
            self.atoms.multiple,
            Some(control),
            request.time_ms,
        )?;
        self.confirm(&[conversion])?;
        children.extend(request.pairs.iter().map(|pair| Child {
            pair: *pair,
            state: ChildState::Unanswered,
            reads: 0,
            chunks: 0,
        }));
        self.multiple = Some(ActiveMultiple {
            request,
            deadline,
            answered: false,
            children,
            totals: Totals::default(),
        });
        Ok(())
    }

    /// Consume the SelectionNotify of the active MULTIPLE (same selection, MULTIPLE target and
    /// time); true when it was this read's notification.
    pub(super) fn multiple_notified(
        &mut self,
        notify: X11SelectionNotifyEvent,
    ) -> Result<bool, X11SelectionError> {
        let Some(active) = &self.multiple else {
            return Ok(false);
        };
        if active.answered
            || notify.selection != active.request.selection.id()
            || notify.target != self.atoms.multiple.id()
            || notify.time_ms != active.request.time_ms
        {
            return Ok(false);
        }
        match notify.property {
            None => self.finish_multiple(X11MultipleStatus::OwnerRefused),
            Some(property) if property == self.atoms.control.id() => {
                if let Err(error) = self.correlate() {
                    if self.connection.is_closed() {
                        return Err(error);
                    }
                    self.finish_multiple(X11MultipleStatus::Failed(error));
                }
            }
            Some(_) => self.finish_multiple(X11MultipleStatus::Failed(X11SelectionError::Invalid(
                "unexpected MULTIPLE reply property",
            ))),
        }
        Ok(true)
    }

    /// Admit the owner's pair list only as complete ordered ATOM_PAIR or ATOM words that keep
    /// every target and either keep the property or refuse it with None; then read children.
    fn correlate(&mut self) -> Result<(), X11SelectionError> {
        let peer = self.connection.peer_window(self.window.id())?;
        let reply = self.connection.get_property(
            peer,
            self.atoms.control,
            None,
            0,
            (MAX_X11_PROPERTY_BYTES / WORD_BYTES) as u32,
            false,
        )?;
        let (atom_pair, atom) = (self.atoms.atom_pair, self.atoms.atom);
        let Some(active) = self.multiple.as_mut() else {
            return Ok(());
        };
        let pair_type = reply
            .property_type
            .is_some_and(|kind| kind == atom_pair || kind == atom);
        let words: Vec<u32> = match reply.data {
            Some(data)
                if pair_type
                    && reply.bytes_after == 0
                    && data.format() == FORMAT_WORDS
                    && data.encoded().len() == active.children.len() * 2 * WORD_BYTES =>
            {
                data.encoded()
                    .chunks_exact(WORD_BYTES)
                    .map(le_word)
                    .collect()
            }
            _ => return Err(X11SelectionError::Invalid("MULTIPLE reply pair list")),
        };
        let mut accepted = Vec::with_capacity(active.children.len());
        for (child, pair) in active.children.iter().zip(words.chunks_exact(2)) {
            if pair[0] != child.pair.target.id() {
                return Err(X11SelectionError::Invalid(
                    "MULTIPLE reply changed a target",
                ));
            }
            match pair[1] {
                0 => accepted.push(false),
                property if property == child.pair.property.id() => accepted.push(true),
                _ => {
                    return Err(X11SelectionError::Invalid(
                        "MULTIPLE reply changed a property",
                    ));
                }
            }
        }
        active.answered = true;
        for (child, accepted) in active.children.iter_mut().zip(&accepted) {
            if !accepted {
                child.state = ChildState::Refused;
            }
        }
        for (index, accepted) in accepted.into_iter().enumerate() {
            if accepted {
                self.read_child(index)?;
            }
        }
        self.complete_multiple();
        Ok(())
    }

    /// Whether atom is the property of a child waiting for INCR chunks.
    pub(super) fn multiple_incremental(&self, atom: u32) -> bool {
        self.multiple.as_ref().is_some_and(|active| {
            active.children.iter().any(|child| {
                child.pair.property.id() == atom
                    && matches!(child.state, ChildState::Incremental { .. })
            })
        })
    }

    /// A genuine NewValue on an INCR child property: read the chunk or terminator.
    pub(super) fn multiple_chunk(&mut self, atom: u32) -> Result<(), X11SelectionError> {
        let index = self.multiple.as_ref().and_then(|active| {
            active.children.iter().position(|child| {
                child.pair.property.id() == atom
                    && matches!(child.state, ChildState::Incremental { .. })
            })
        });
        if let Some(index) = index {
            self.read_child(index)?;
            self.complete_multiple();
        }
        Ok(())
    }

    /// Read child index once under its remaining limits; only a closed connection is an error.
    fn read_child(&mut self, index: usize) -> Result<(), X11SelectionError> {
        let Some(active) = &self.multiple else {
            return Ok(());
        };
        let child = &active.children[index];
        let received = match &child.state {
            ChildState::Incremental { bytes, .. } => bytes.len(),
            _ => 0,
        };
        let limit = (X11_MULTIPLE_CHILD_MAX_BYTES - received)
            .min(X11_MULTIPLE_MAX_BYTES.saturating_sub(active.totals.bytes));
        let property = child.pair.property;
        let mut reads = 0;
        let result = self.take_property_at(property, limit, &mut reads);
        if self.connection.is_closed() {
            return result.map(drop);
        }
        let incr = self.atoms.incr;
        let Some(ActiveMultiple {
            children, totals, ..
        }) = self.multiple.as_mut()
        else {
            return Ok(());
        };
        let child = &mut children[index];
        child.reads += reads;
        totals.reads += reads;
        let outcome = result.and_then(|read| {
            if child.reads > X11_MULTIPLE_CHILD_MAX_READS || totals.reads > X11_MULTIPLE_MAX_READS {
                return Err(X11SelectionError::Limit("MULTIPLE property reads"));
            }
            absorb(child, totals, incr, read)
        });
        if let Err(error) = outcome {
            child.fail(error);
        }
        Ok(())
    }

    fn complete_multiple(&mut self) {
        let done = self
            .multiple
            .as_ref()
            .is_some_and(|active| active.answered && active.children.iter().all(Child::terminal));
        if done {
            self.finish_multiple(X11MultipleStatus::Completed);
        }
    }

    /// Retire the active MULTIPLE into its report. Interrupted, failed and unanswered children
    /// of an interrupted read are quarantined; only a finished read deletes the control list.
    pub(super) fn finish_multiple(&mut self, status: X11MultipleStatus) {
        let Some(active) = self.multiple.take() else {
            return;
        };
        let finished = matches!(
            status,
            X11MultipleStatus::Completed | X11MultipleStatus::OwnerRefused
        );
        let mut quarantined = Vec::new();
        let mut children = Vec::with_capacity(active.children.len());
        for child in active.children {
            let outcome = match child.state {
                ChildState::Done(value) => X11MultipleChildOutcome::Value(value),
                ChildState::Refused => X11MultipleChildOutcome::Refused,
                ChildState::Unanswered if finished => X11MultipleChildOutcome::Refused,
                ChildState::Unanswered => X11MultipleChildOutcome::Unanswered,
                ChildState::Failed { error, prefix } => {
                    X11MultipleChildOutcome::Failed { error, prefix }
                }
                ChildState::Incremental {
                    lower_bound,
                    kind,
                    bytes,
                } => X11MultipleChildOutcome::Interrupted {
                    kind,
                    lower_bound,
                    prefix: bytes,
                },
            };
            let late_writes = !matches!(
                outcome,
                X11MultipleChildOutcome::Value(_) | X11MultipleChildOutcome::Refused
            );
            if late_writes {
                quarantined.push(child.pair.property);
            }
            children.push(X11MultipleChild {
                pair: child.pair,
                outcome,
                reads: child.reads,
                chunks: child.chunks,
            });
        }
        for property in &quarantined {
            self.quarantine_property(*property);
        }
        let control_acknowledged = finished && self.delete_control();
        self.multiple_result = Some(X11MultipleReport {
            request: active.request,
            status,
            children,
            control_acknowledged,
            quarantined,
        });
    }

    fn quarantine_property(&mut self, property: X11Atom) {
        if self.quarantine.contains(&property) {
            return;
        }
        if self.quarantine.len() == X11_MULTIPLE_QUARANTINE_LIMIT {
            self.quarantine.pop_front();
        }
        self.quarantine.push_back(property);
    }

    /// Best effort: a failure leaves the list for the next MULTIPLE to overwrite.
    fn delete_control(&mut self) -> bool {
        if self.connection.is_closed() {
            return false;
        }
        let control = self.atoms.control;
        let deleted = self
            .connection
            .peer_window(self.window.id())
            .and_then(|peer| self.connection.delete_property(peer, control));
        match deleted {
            Ok(request) => self.accepted(&[request]).unwrap_or(false),
            Err(_) => false,
        }
    }
}
