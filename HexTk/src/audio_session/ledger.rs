//! Module: hex_toolkit::audio_session::ledger
//! Purpose: Own session revisions, cached native observations and sticky effect histories.
//! Created: 2026-12-04
//! Architecture: One mutex-guarded ledger per opened session, shared by its clones. Polled
//! operations end at exactly one terminal revision; dispatching observations and mutations
//! first reserve a pending revision and take the observations they may change. Proven
//! nondispatch restores only untouched slots at the terminal revision. Effect histories keep
//! their first and latest uncertain record forever. Nothing here performs native work.

use crate::audio_device::{AudioControlCurrentChannelMap, AudioControlEventSource};
use crate::audio_pcm::{AudioPcmAcceptedConfig, AudioPcmInfo, AudioPcmPointerSnapshot};
use crate::audio_pcm::{AudioPcmPauseOutcome, AudioPcmResumeOutcome};
use crate::audio_pcm::{AudioPcmPointerQuery, AudioPcmStatus, AudioPcmTransfer};
use crate::audio_pcm_worker::{AudioPcmWorkerError, AudioPcmWorkerReply, AudioPcmWorkerRequest};
use crate::identity::OwnerId;
use crate::native_mixer::{NativeMixerApplyReport, NativeMixerFailure, NativeMixerSnapshot};
use crate::native_routes::{NativeRouteFailure, NativeRouteObservation, NativeRouteSelection};
use std::mem::Discriminant;
use std::sync::{Mutex, MutexGuard};

/// Nonreused local identity of one opened session; clones share it, reopening never does.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioSessionOwner(OwnerId);

/// Checked session revision; it only orders local session work and certifies no native time.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct AudioSessionRevision(u64);

impl AudioSessionRevision {
    /// The revision of a freshly opened session before any operation ended.
    pub const OPENED: Self = Self(0);

    pub const fn get(self) -> u64 {
        self.0
    }

    fn checked_add(self, count: u64) -> Option<Self> {
        self.0.checked_add(count).map(Self)
    }
}

/// A cached genuine native observation and the revision that stored it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioSessionObserved<T> {
    pub revision: AudioSessionRevision,
    pub value: T,
}

/// Classified effect of one dispatched mutation; Partial counts confirmed frames or writes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioSessionEffect {
    /// The native reply arrived and its own outcome describes what changed.
    Acknowledged,
    /// The operation stopped before its native write; no effect is claimed.
    NotAttempted,
    Partial {
        confirmed: usize,
    },
    /// Dispatched work whose effective result could not be confirmed.
    Indeterminate,
    /// Dispatched or possibly dispatched work dropped before its result was observed.
    Lost,
}

impl AudioSessionEffect {
    pub const fn is_uncertain(self) -> bool {
        matches!(self, Self::Indeterminate | Self::Lost)
    }
}

/// One history entry; request names the PCM request kind, None for bound mixer or route work.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioSessionEffectRecord {
    pub revision: AudioSessionRevision,
    pub request: Option<Discriminant<AudioPcmWorkerRequest>>,
    pub effect: AudioSessionEffect,
}

/// Bounded per-domain history: the latest record plus the first and latest uncertain records,
/// which later status reads and successful operations never clear.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AudioSessionEffectHistory {
    pub last: Option<AudioSessionEffectRecord>,
    pub first_uncertain: Option<AudioSessionEffectRecord>,
    pub last_uncertain: Option<AudioSessionEffectRecord>,
}

impl AudioSessionEffectHistory {
    pub const fn is_uncertain(&self) -> bool {
        self.first_uncertain.is_some()
    }

    fn record(&mut self, record: AudioSessionEffectRecord) {
        self.last = Some(record);
        if record.effect.is_uncertain() {
            self.first_uncertain.get_or_insert(record);
            self.last_uncertain = Some(record);
        }
    }
}

/// Consistent copy of the ledger taken under its guard. Observations are configuration-local
/// caches, never fresh native facts; the route taint is read from the bound attachment.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioSessionSnapshot {
    pub owner: AudioSessionOwner,
    pub revision: AudioSessionRevision,
    pub pending_operations: usize,
    pub status: Option<AudioSessionObserved<AudioPcmStatus>>,
    pub pointers: Option<AudioSessionObserved<AudioPcmPointerSnapshot>>,
    pub channel_map: Option<AudioSessionObserved<AudioControlCurrentChannelMap>>,
    pub mixer: Option<AudioSessionObserved<NativeMixerSnapshot>>,
    pub routes: Option<AudioSessionObserved<NativeRouteObservation>>,
    pub routes_baseline_invalidated: bool,
    pub pcm_effects: AudioSessionEffectHistory,
    pub control_write_effects: AudioSessionEffectHistory,
    pub map_write_effects: AudioSessionEffectHistory,
    pub mixer_effects: AudioSessionEffectHistory,
    pub route_effects: AudioSessionEffectHistory,
}

/// Session-guard refusals before admission; the ledger and the worker stay untouched.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioSessionRefusal {
    StaleRevision {
        expected: AudioSessionRevision,
        current: AudioSessionRevision,
    },
    RevisionsExhausted,
}

/// Terminal bookkeeping of one polled operation, captured with its terminal revision.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioSessionOperationReport {
    pub pending: Option<AudioSessionRevision>,
    pub terminal: AudioSessionRevision,
    pub effect: Option<AudioSessionEffect>,
    pub nondispatch_proven: bool,
    pub refusal: Option<AudioSessionRefusal>,
    pub snapshot: AudioSessionSnapshot,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum EffectDomain {
    Pcm,
    ControlWrite,
    MapWrite,
    Mixer,
    Route,
}

/// Observation slots an admitted operation takes before dispatch.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct Invalidation {
    status: bool,
    pointers: bool,
    channel_map: bool,
    mixer: bool,
    routes: bool,
}

const STATUS_AND_TIMING: Invalidation = Invalidation {
    status: true,
    pointers: true,
    channel_map: false,
    mixer: false,
    routes: false,
};
const MAP_ONLY: Invalidation = Invalidation {
    status: false,
    pointers: false,
    channel_map: true,
    mixer: false,
    routes: false,
};
const MAP_AND_STATUS: Invalidation = Invalidation {
    status: true,
    pointers: false,
    channel_map: true,
    mixer: false,
    routes: false,
};
const CONTROL_STATE: Invalidation = Invalidation {
    status: true,
    pointers: false,
    channel_map: true,
    mixer: true,
    routes: true,
};
pub(super) const MIXER_ONLY: Invalidation = Invalidation {
    status: false,
    pointers: false,
    channel_map: false,
    mixer: true,
    routes: false,
};
pub(super) const ROUTES_ONLY: Invalidation = Invalidation {
    status: false,
    pointers: false,
    channel_map: false,
    mixer: false,
    routes: true,
};

/// ReadOnly keeps every cache and history and uses only a terminal revision.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Plan {
    ReadOnly,
    Observation(Invalidation),
    Mutation(EffectDomain, Invalidation),
}

impl Plan {
    fn invalidation(self) -> Invalidation {
        match self {
            Self::ReadOnly => Invalidation::default(),
            Self::Observation(slots) | Self::Mutation(_, slots) => slots,
        }
    }

    fn domain(self) -> Option<EffectDomain> {
        match self {
            Self::Mutation(domain, _) => Some(domain),
            _ => None,
        }
    }
}

/// Classify a PCM worker request by what its dispatch can change in this session.
pub(super) fn request_plan(request: &AudioPcmWorkerRequest) -> Plan {
    use AudioPcmWorkerRequest as R;
    match request {
        R::Info
        | R::ControlCardInfo
        | R::ListControls
        | R::ListPcmEndpoints
        | R::PcmEndpointInfo { .. }
        | R::ControlInfo(_)
        | R::EnumeratedItem { .. }
        | R::ReadControlTlv(_)
        | R::ReadChannelMapTlv(_)
        | R::ReadAssociatedChannelMapTlv { .. }
        | R::ReadControl(_)
        | R::ReadJack(_)
        | R::ReadPcmEld { .. }
        | R::RefineCapabilities(_)
        | R::Delay
        | R::ChannelLayout(_)
        | R::QueryPointers(AudioPcmPointerQuery::Cached) => Plan::ReadOnly,
        R::Status | R::StatusExt(_) | R::QueryPointers(AudioPcmPointerQuery::RefreshHardware) => {
            Plan::Observation(STATUS_AND_TIMING)
        }
        R::ReadChannelMap { .. } => Plan::Observation(MAP_ONLY),
        R::SubscribeEvents(_) | R::ReadEvents { .. } => Plan::Observation(Invalidation {
            routes: false,
            ..CONTROL_STATE
        }),
        R::WriteMixerControl { .. } | R::ChangeControlLock { .. } => {
            Plan::Mutation(EffectDomain::ControlWrite, CONTROL_STATE)
        }
        R::SetChannelMap { .. } => Plan::Mutation(EffectDomain::MapWrite, MAP_AND_STATUS),
        _ => Plan::Mutation(EffectDomain::Pcm, STATUS_AND_TIMING),
    }
}

/// Genuine data a completed operation stores, or an attachment replacement that clears a slot.
pub(super) enum Store {
    Nothing,
    Status(AudioPcmStatus),
    Pointers(AudioPcmPointerSnapshot),
    ChannelMap(AudioControlCurrentChannelMap),
    Mixer(NativeMixerSnapshot),
    Routes(NativeRouteObservation),
    ReplaceMixer,
    ReplaceRoutes,
}

pub(super) enum Terminal {
    /// Proven never dispatched: untouched taken observations return.
    NotDispatched,
    Completed {
        effect: Option<AudioSessionEffect>,
        store: Store,
    },
    /// Dropped after possible dispatch; mutations record Lost.
    Dropped,
}

#[derive(Default)]
struct Observations {
    status: Option<AudioSessionObserved<AudioPcmStatus>>,
    pointers: Option<AudioSessionObserved<AudioPcmPointerSnapshot>>,
    channel_map: Option<AudioSessionObserved<AudioControlCurrentChannelMap>>,
    mixer: Option<AudioSessionObserved<NativeMixerSnapshot>>,
    routes: Option<AudioSessionObserved<NativeRouteObservation>>,
}

impl Observations {
    fn take(&mut self, slots: Invalidation) -> Self {
        fn take_if<T>(slot: &mut Option<T>, selected: bool) -> Option<T> {
            if selected { slot.take() } else { None }
        }
        Self {
            status: take_if(&mut self.status, slots.status),
            pointers: take_if(&mut self.pointers, slots.pointers),
            channel_map: take_if(&mut self.channel_map, slots.channel_map),
            mixer: take_if(&mut self.mixer, slots.mixer),
            routes: take_if(&mut self.routes, slots.routes),
        }
    }
}

#[derive(Default)]
struct Histories {
    pcm: AudioSessionEffectHistory,
    control_write: AudioSessionEffectHistory,
    map_write: AudioSessionEffectHistory,
    mixer: AudioSessionEffectHistory,
    route: AudioSessionEffectHistory,
}

impl Histories {
    fn get(&mut self, domain: EffectDomain) -> &mut AudioSessionEffectHistory {
        match domain {
            EffectDomain::Pcm => &mut self.pcm,
            EffectDomain::ControlWrite => &mut self.control_write,
            EffectDomain::MapWrite => &mut self.map_write,
            EffectDomain::Mixer => &mut self.mixer,
            EffectDomain::Route => &mut self.route,
        }
    }
}

/// Mutable ledger state; invalidations counts every pending take so stale stores are skipped.
struct LedgerState {
    revision: AudioSessionRevision,
    pending: usize,
    invalidations: u64,
    observations: Observations,
    histories: Histories,
}

/// Admission of one operation: its plan, pending revision and the observations it took.
pub(super) struct Admission {
    plan: Plan,
    request: Option<Discriminant<AudioPcmWorkerRequest>>,
    pending: Option<AudioSessionRevision>,
    invalidations: u64,
    taken: Observations,
}

pub(super) struct Ledger {
    owner: AudioSessionOwner,
    state: Mutex<LedgerState>,
}

/// Held ledger guard; admission and worker submission happen under it so revision order
/// matches worker FIFO order.
pub(super) struct LedgerGuard<'a> {
    owner: AudioSessionOwner,
    state: MutexGuard<'a, LedgerState>,
}

impl Ledger {
    pub(super) fn new() -> Self {
        Self {
            owner: AudioSessionOwner(OwnerId::new()),
            state: Mutex::new(LedgerState {
                revision: AudioSessionRevision::OPENED,
                pending: 0,
                invalidations: 0,
                observations: Observations::default(),
                histories: Histories::default(),
            }),
        }
    }

    pub(super) fn owner(&self) -> AudioSessionOwner {
        self.owner
    }

    pub(super) fn lock(&self) -> LedgerGuard<'_> {
        LedgerGuard {
            owner: self.owner,
            state: self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        }
    }
}

impl LedgerGuard<'_> {
    pub(super) fn revision(&self) -> AudioSessionRevision {
        self.state.revision
    }

    pub(super) fn snapshot(&self, routes_baseline_invalidated: bool) -> AudioSessionSnapshot {
        let state = &*self.state;
        let observations = &state.observations;
        let histories = &state.histories;
        AudioSessionSnapshot {
            owner: self.owner,
            revision: state.revision,
            pending_operations: state.pending,
            status: observations.status.clone(),
            pointers: observations.pointers.clone(),
            channel_map: observations.channel_map.clone(),
            mixer: observations.mixer.clone(),
            routes: observations.routes.clone(),
            routes_baseline_invalidated,
            pcm_effects: histories.pcm,
            control_write_effects: histories.control_write,
            map_write_effects: histories.map_write,
            mixer_effects: histories.mixer,
            route_effects: histories.route,
        }
    }

    /// Session guard: refuse a stale expectation, or a plan whose revisions no longer fit.
    pub(super) fn check(
        &self,
        plan: Plan,
        expected: Option<AudioSessionRevision>,
    ) -> Result<(), AudioSessionRefusal> {
        let current = self.state.revision;
        if let Some(expected) = expected.filter(|expected| *expected != current) {
            return Err(AudioSessionRefusal::StaleRevision { expected, current });
        }
        let needed = match plan {
            Plan::ReadOnly => 1,
            _ => 2,
        };
        current
            .checked_add(self.state.pending as u64 + needed)
            .map(|_| ())
            .ok_or(AudioSessionRefusal::RevisionsExhausted)
    }

    /// Reserve the pending revision of a dispatching plan and take its observations; ReadOnly
    /// plans only count as pending. Callers run check first.
    pub(super) fn admit(
        &mut self,
        plan: Plan,
        request: Option<Discriminant<AudioPcmWorkerRequest>>,
    ) -> Admission {
        let state = &mut *self.state;
        state.pending += 1;
        let pending = match plan {
            Plan::ReadOnly => None,
            _ => {
                state.revision = AudioSessionRevision(state.revision.0 + 1);
                state.invalidations = state.invalidations.wrapping_add(1);
                Some(state.revision)
            }
        };
        Admission {
            plan,
            request,
            pending,
            invalidations: state.invalidations,
            taken: state.observations.take(plan.invalidation()),
        }
    }

    /// One terminal revision for an operation refused before admission by local checks.
    pub(super) fn refused(
        &mut self,
        plan: Plan,
        routes_tainted: bool,
    ) -> AudioSessionOperationReport {
        if let Err(refusal) = self.check(plan, None) {
            return self.refusal_report(refusal, routes_tainted);
        }
        let admission = self.admit(Plan::ReadOnly, None);
        self.finish(admission, Terminal::NotDispatched, routes_tainted)
    }

    /// A synchronous attachment replacement: one terminal revision clearing the slot.
    pub(super) fn replace(
        &mut self,
        store: Store,
        routes_tainted: bool,
    ) -> Result<(), AudioSessionRefusal> {
        self.check(Plan::ReadOnly, None)?;
        let admission = self.admit(Plan::ReadOnly, None);
        let effect = None;
        self.finish(
            admission,
            Terminal::Completed { effect, store },
            routes_tainted,
        );
        Ok(())
    }

    pub(super) fn refusal_report(
        &self,
        refusal: AudioSessionRefusal,
        routes_tainted: bool,
    ) -> AudioSessionOperationReport {
        AudioSessionOperationReport {
            pending: None,
            terminal: self.state.revision,
            effect: None,
            nondispatch_proven: true,
            refusal: Some(refusal),
            snapshot: self.snapshot(routes_tainted),
        }
    }

    /// End an admission at one new terminal revision.
    pub(super) fn finish(
        &mut self,
        admission: Admission,
        terminal: Terminal,
        routes_tainted: bool,
    ) -> AudioSessionOperationReport {
        let state = &mut *self.state;
        state.pending -= 1;
        state.revision = AudioSessionRevision(state.revision.0 + 1);
        let revision = state.revision;
        let untouched = state.invalidations == admission.invalidations;
        let nondispatch_proven = matches!(terminal, Terminal::NotDispatched);
        let effect = match terminal {
            Terminal::NotDispatched => {
                if untouched {
                    restore(&mut state.observations, admission.taken, revision);
                }
                None
            }
            Terminal::Completed { effect, store } => {
                let replacement = matches!(store, Store::ReplaceMixer | Store::ReplaceRoutes);
                if replacement {
                    state.invalidations = state.invalidations.wrapping_add(1);
                }
                if untouched || replacement {
                    apply_store(&mut state.observations, store, revision);
                }
                effect
            }
            Terminal::Dropped => Some(AudioSessionEffect::Lost),
        };
        let effect = admission.plan.domain().and(effect);
        if let (Some(domain), Some(effect)) = (admission.plan.domain(), effect) {
            state
                .histories
                .get(domain)
                .record(AudioSessionEffectRecord {
                    revision,
                    request: admission.request,
                    effect,
                });
        }
        AudioSessionOperationReport {
            pending: admission.pending,
            terminal: revision,
            effect,
            nondispatch_proven,
            refusal: None,
            snapshot: self.snapshot(routes_tainted),
        }
    }
}

/// Return taken observations to slots nobody refilled, stamped with the new revision.
fn restore(observations: &mut Observations, taken: Observations, revision: AudioSessionRevision) {
    restore_slot(&mut observations.status, taken.status, revision);
    restore_slot(&mut observations.pointers, taken.pointers, revision);
    restore_slot(&mut observations.channel_map, taken.channel_map, revision);
    restore_slot(&mut observations.mixer, taken.mixer, revision);
    restore_slot(&mut observations.routes, taken.routes, revision);
}

fn restore_slot<T>(
    slot: &mut Option<AudioSessionObserved<T>>,
    taken: Option<AudioSessionObserved<T>>,
    revision: AudioSessionRevision,
) {
    if slot.is_none() {
        *slot = taken.map(|observed| AudioSessionObserved {
            revision,
            value: observed.value,
        });
    }
}

fn apply_store(observations: &mut Observations, store: Store, revision: AudioSessionRevision) {
    fn stamped<T>(value: T, revision: AudioSessionRevision) -> Option<AudioSessionObserved<T>> {
        Some(AudioSessionObserved { revision, value })
    }
    match store {
        Store::Nothing => {}
        Store::Status(status) => observations.status = stamped(status, revision),
        Store::Pointers(pointers) => observations.pointers = stamped(pointers, revision),
        Store::ChannelMap(map) => observations.channel_map = stamped(map, revision),
        Store::Mixer(snapshot) => observations.mixer = stamped(snapshot, revision),
        Store::Routes(observation) => observations.routes = stamped(observation, revision),
        Store::ReplaceMixer => observations.mixer = None,
        Store::ReplaceRoutes => observations.routes = None,
    }
}

/// Request details the reply alone cannot classify, captured before submission.
#[derive(Clone, Copy)]
pub(super) struct RequestFacts {
    pub(super) discriminant: Discriminant<AudioPcmWorkerRequest>,
    pub(super) plan: Plan,
    pointer_frames: Option<usize>,
    events_limit: Option<usize>,
    map_subdevice: Option<u32>,
}

impl RequestFacts {
    pub(super) fn of(request: &AudioPcmWorkerRequest) -> Self {
        use AudioPcmWorkerRequest as R;
        Self {
            discriminant: std::mem::discriminant(request),
            plan: request_plan(request),
            pointer_frames: match request {
                R::MoveApplicationPointer { frames, .. } => Some(*frames),
                _ => None,
            },
            events_limit: match request {
                R::ReadEvents { limit } => Some(*limit),
                _ => None,
            },
            map_subdevice: match request {
                R::ReadChannelMap {
                    control_subdevice, ..
                } => Some(*control_subdevice),
                _ => None,
            },
        }
    }

    pub(super) const fn events_limit(&self) -> Option<usize> {
        self.events_limit
    }
}

/// Session facts a qualified map observation must match.
pub(super) struct MapQualification<'a> {
    pub(super) info: &'a AudioPcmInfo,
    pub(super) accepted: &'a AudioPcmAcceptedConfig,
    pub(super) source: Option<AudioControlEventSource>,
}

/// Terminal of a PCM worker reply: its effect for mutations and the genuine data it stores.
pub(super) fn reply_terminal(
    facts: RequestFacts,
    reply: &AudioPcmWorkerReply,
    map: MapQualification<'_>,
) -> Terminal {
    use AudioPcmWorkerReply as P;
    let store = match (facts.plan, reply) {
        (Plan::Observation(_), P::StatusObserved(status)) => Store::Status(*status),
        (Plan::Observation(_), P::PointersObserved(pointers)) => Store::Pointers(*pointers),
        (_, P::ChannelMapObserved(Ok(observed))) => match facts.map_subdevice {
            Some(subdevice) if map_qualifies(observed, subdevice, &map) => {
                Store::ChannelMap(observed.clone())
            }
            _ => Store::Nothing,
        },
        _ => Store::Nothing,
    };
    let effect = facts.plan.domain().map(|_| reply_effect(facts, reply));
    Terminal::Completed { effect, store }
}

/// Owner-sealed exact element, actual PCM association and untrimmed slots covering channels.
fn map_qualifies(
    observed: &AudioControlCurrentChannelMap,
    control_subdevice: u32,
    map: &MapQualification<'_>,
) -> bool {
    let association =
        crate::audio_device::AudioControlPcmAssociation::from_pcm_info(map.info, control_subdevice);
    map.source
        .is_some_and(|source| source.owns(observed.control_info().id()))
        && observed.association() == association
        && observed.control_info().id().subdevice() == control_subdevice
        && observed.slot_capacity() >= map.accepted.channels
}

fn transfer_effect(
    outcome: &Result<AudioPcmTransfer, crate::audio_pcm::AudioPcmError>,
) -> AudioSessionEffect {
    match outcome {
        Ok(AudioPcmTransfer::Frames {
            frames,
            requested_frames,
        }) if frames < requested_frames => AudioSessionEffect::Partial { confirmed: *frames },
        Ok(_) => AudioSessionEffect::Acknowledged,
        Err(_) => AudioSessionEffect::Indeterminate,
    }
}

fn reply_effect(facts: RequestFacts, reply: &AudioPcmWorkerReply) -> AudioSessionEffect {
    use crate::audio_pcm::{AudioPcmChannelMapWriteError, AudioPcmDrainOutcome};
    use AudioPcmWorkerReply as P;
    use AudioSessionEffect as E;
    match reply {
        P::FloatTransferred { outcome, .. } | P::FloatPlanarTransferred { outcome, .. } => {
            transfer_effect(outcome)
        }
        P::IntegerTransferred { outcome, .. } | P::IntegerPlanarTransferred { outcome, .. } => {
            transfer_effect(outcome)
        }
        P::Integer32Transferred { outcome, .. }
        | P::Integer32PlanarTransferred { outcome, .. }
        | P::Padded24Transferred { outcome, .. }
        | P::Padded24PlanarTransferred { outcome, .. } => transfer_effect(outcome),
        P::Packed24Transferred { outcome, .. } | P::Packed24PlanarTransferred { outcome, .. } => {
            transfer_effect(outcome)
        }
        P::DrainObserved(AudioPcmDrainOutcome::Interrupted)
        | P::ResumeObserved(
            AudioPcmResumeOutcome::WouldBlock | AudioPcmResumeOutcome::Interrupted,
        )
        | P::PauseObserved(
            AudioPcmPauseOutcome::WouldBlock
            | AudioPcmPauseOutcome::Interrupted
            | AudioPcmPauseOutcome::StateChanged,
        ) => E::Indeterminate,
        P::PointerMoved(moved) => match facts.pointer_frames {
            Some(requested) if *moved == 0 && requested > 0 => E::Indeterminate,
            Some(requested) if *moved < requested => E::Partial { confirmed: *moved },
            _ => E::Acknowledged,
        },
        P::MixerControlWritten {
            outcome: Err(_), ..
        }
        | P::ControlLock {
            outcome: Err(_), ..
        } => E::Indeterminate,
        P::ChannelMapWritten {
            positions, outcome, ..
        } => match outcome {
            Ok(readback) if readback.positions().starts_with(positions) => E::Acknowledged,
            Ok(_) | Err(AudioPcmChannelMapWriteError::Control(_)) => E::Indeterminate,
            Err(_) => E::NotAttempted,
        },
        _ => E::Acknowledged,
    }
}

/// Terminal of a worker failure: proven nondispatch, or a dispatched indeterminate effect.
pub(super) fn worker_error_terminal(plan: Plan, error: &AudioPcmWorkerError) -> Terminal {
    match error {
        AudioPcmWorkerError::Cancelled { .. }
        | AudioPcmWorkerError::WorkerDropped { .. }
        | AudioPcmWorkerError::InitializationFailed { .. }
        | AudioPcmWorkerError::ControlInitializationFailed { .. }
        | AudioPcmWorkerError::WorkerPanicked {
            dispatched: false, ..
        } => Terminal::NotDispatched,
        _ => Terminal::Completed {
            effect: plan.domain().map(|_| AudioSessionEffect::Indeterminate),
            store: Store::Nothing,
        },
    }
}

/// Bound mixer apply: all matching readbacks acknowledge; a confirmed prefix is partial.
pub(super) fn mixer_terminal(
    result: &Result<NativeMixerApplyReport, NativeMixerFailure>,
) -> Terminal {
    let effect = match result {
        Ok(report)
            if report
                .confirmed
                .iter()
                .all(|commit| commit.matches_requested) =>
        {
            AudioSessionEffect::Acknowledged
        }
        Ok(_) => AudioSessionEffect::Indeterminate,
        Err(failure) if failure.indeterminate.is_some() => AudioSessionEffect::Indeterminate,
        Err(failure) if !failure.confirmed.is_empty() => AudioSessionEffect::Partial {
            confirmed: failure.confirmed.len(),
        },
        Err(_) => AudioSessionEffect::NotAttempted,
    };
    Terminal::Completed {
        effect: Some(effect),
        store: Store::Nothing,
    }
}

/// Bound route selection: a matching readback or observed no-op acknowledges; a differing or
/// unobserved write stays indeterminate.
pub(super) fn route_terminal(
    result: &Result<NativeRouteSelection, NativeRouteFailure>,
) -> Terminal {
    let (effect, store) = match result {
        Ok(selection) if selection.matches_requested => (
            AudioSessionEffect::Acknowledged,
            Store::Routes(selection.observation.clone()),
        ),
        Ok(_) => (AudioSessionEffect::Indeterminate, Store::Nothing),
        Err(failure) if failure.indeterminate.is_some() || failure.confirmed.is_some() => {
            (AudioSessionEffect::Indeterminate, Store::Nothing)
        }
        Err(_) => (AudioSessionEffect::NotAttempted, Store::Nothing),
    };
    Terminal::Completed {
        effect: Some(effect),
        store,
    }
}
