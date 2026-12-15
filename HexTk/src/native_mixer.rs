//! Module: hex_toolkit::native_mixer
//! Purpose: Apply caller-mapped native channel volume and mute requests asynchronously.
//! Created: 2026-10-05
//! Architecture: Explicit slot mappings use standalone or paired PCM/control workers.
//! Sequential writes retain partial/indeterminate outcomes without route negotiation.
use crate::audio::ChannelPosition;
use crate::audio_device::{
    AudioControlChannelMap, AudioControlDbGain, AudioControlDbMetadata, AudioControlDbRounding,
    AudioControlEventSource, AudioControlId, AudioControlInfo, AudioControlIntegerRange,
    AudioControlProtocol, AudioControlTlv, AudioControlType, AudioControlValues, AudioDeviceCard,
    AudioDeviceError,
};
use crate::audio_device_worker::{
    AudioDeviceReply, AudioDeviceRequest, AudioDeviceSubmissionError, AudioDeviceWorker,
    AudioDeviceWorkerError,
};
use crate::audio_pcm_worker::{
    AudioPcmSubmissionError, AudioPcmWorker, AudioPcmWorkerError, AudioPcmWorkerReply,
    AudioPcmWorkerRequest,
};
use crate::audio_stream::MAX_PCM_STREAM_CHANNELS;
use std::error::Error;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};

/// Explicit interpretation of one complete native control vector.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NativeMixerControlRole {
    /// An integer control; raw units are driver steps, never inferred percentages.
    Volume,
    /// A boolean control; muted_value is the native value that means muted.
    Mute { muted_value: bool },
}

/// Scope is a caller declaration about native Boolean slots, never inferred from names or counts;
/// Global covers all positions of the PCM configuration, Shared only its declared speaker group.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NativeMixerMuteScope {
    Independent,
    Shared,
    Global,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NativeMixerMuteCapability {
    scope: NativeMixerMuteScope,
    slot: usize,
    positions: [ChannelPosition; MAX_PCM_STREAM_CHANNELS],
    position_count: usize,
}

impl NativeMixerMuteCapability {
    fn new(
        scope: NativeMixerMuteScope,
        slot: usize,
        positions: &[ChannelPosition],
    ) -> Result<Self, NativeMixerError> {
        if positions.is_empty()
            || positions.len() > MAX_PCM_STREAM_CHANNELS
            || positions
                .iter()
                .enumerate()
                .any(|(index, position)| positions[..index].contains(position))
            || (scope == NativeMixerMuteScope::Shared && positions.len() < 2)
            || (scope == NativeMixerMuteScope::Independent && positions.len() != 1)
        {
            return Err(NativeMixerError::InvalidBindings);
        }
        let mut capability = Self {
            scope,
            slot,
            positions: [ChannelPosition::FrontLeft; MAX_PCM_STREAM_CHANNELS],
            position_count: positions.len(),
        };
        capability.positions[..positions.len()].copy_from_slice(positions);
        Ok(capability)
    }

    pub const fn scope(&self) -> NativeMixerMuteScope {
        self.scope
    }

    pub const fn slot(&self) -> usize {
        self.slot
    }

    pub fn affected_positions(&self) -> &[ChannelPosition] {
        &self.positions[..self.position_count]
    }
}

/// Immutable baseline capabilities and caller-known speaker association.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NativeMixerBinding {
    info: AudioControlInfo,
    channels: AudioControlChannelMap,
    role: NativeMixerControlRole,
    shared_mute: Option<NativeMixerMuteCapability>,
}

impl NativeMixerBinding {
    /// Validates a complete speaker map without a device request; needs readable, active, writable
    /// integer volume or boolean mute metadata. Names and counts do not establish independence.
    pub fn new(
        info: AudioControlInfo,
        positions: &[ChannelPosition],
        role: NativeMixerControlRole,
    ) -> Result<Self, NativeMixerError> {
        if !info.is_readable() || !info.is_writable() || info.is_inactive() {
            return Err(NativeMixerError::InvalidBindings);
        }
        match role {
            NativeMixerControlRole::Volume => {
                if info.control_type() != AudioControlType::Integer {
                    return Err(NativeMixerError::InvalidBindings);
                }
                let range = info
                    .integer_range()
                    .ok_or(NativeMixerError::InvalidBindings)?;
                if range.minimum > range.maximum || range.step < 0 {
                    return Err(NativeMixerError::InvalidBindings);
                }
            }
            NativeMixerControlRole::Mute { .. } => {
                if info.control_type() != AudioControlType::Boolean {
                    return Err(NativeMixerError::InvalidBindings);
                }
            }
        }
        let channels = info
            .bind_channel_positions(positions)
            .map_err(NativeMixerError::Device)?;
        Ok(Self {
            info,
            channels,
            role,
            shared_mute: None,
        })
    }

    /// Binds one shared/global Boolean slot to all affected speakers; applying mute needs equal
    /// requests for the whole group, so a per-channel call cannot change other speakers.
    pub fn new_shared_mute(
        info: AudioControlInfo,
        affected_positions: &[ChannelPosition],
        muted_value: bool,
        scope: NativeMixerMuteScope,
    ) -> Result<Self, NativeMixerError> {
        if scope == NativeMixerMuteScope::Independent || info.value_count() != 1 {
            return Err(NativeMixerError::InvalidBindings);
        }
        let capability = NativeMixerMuteCapability::new(scope, 0, affected_positions)?;
        let mut binding = Self::new(
            info,
            &affected_positions[..1],
            NativeMixerControlRole::Mute { muted_value },
        )?;
        binding.shared_mute = Some(capability);
        Ok(binding)
    }

    pub fn control_info(&self) -> &AudioControlInfo {
        &self.info
    }

    /// Exact native slots; a shared Boolean slot has one representative speaker.
    /// affected_positions and slot_for_position include its full declared group.
    pub fn channel_map(&self) -> &AudioControlChannelMap {
        &self.channels
    }

    pub const fn role(&self) -> NativeMixerControlRole {
        self.role
    }

    pub fn affected_positions(&self) -> &[ChannelPosition] {
        match &self.shared_mute {
            Some(capability) => capability.affected_positions(),
            None => self.channels.positions(),
        }
    }

    pub fn slot_for_position(&self, position: ChannelPosition) -> Option<usize> {
        match &self.shared_mute {
            Some(capability) => capability
                .affected_positions()
                .contains(&position)
                .then_some(capability.slot),
            None => self.channels.slot(position),
        }
    }

    pub fn supports_positions(&self, positions: &[ChannelPosition]) -> bool {
        if positions.is_empty() || positions.len() > MAX_PCM_STREAM_CHANNELS {
            return false;
        }
        let affected = self.affected_positions();
        affected.iter().all(|position| positions.contains(position))
            && !positions
                .iter()
                .enumerate()
                .any(|(index, position)| positions[..index].contains(position))
            && self.shared_mute.as_ref().is_none_or(|capability| {
                capability.scope != NativeMixerMuteScope::Global
                    || affected.len() == positions.len()
            })
    }

    pub fn mute_capability(&self, position: ChannelPosition) -> Option<NativeMixerMuteCapability> {
        if !matches!(self.role, NativeMixerControlRole::Mute { .. }) {
            return None;
        }
        let slot = self.slot_for_position(position)?;
        if let Some(capability) = self.shared_mute {
            return Some(capability);
        }
        NativeMixerMuteCapability::new(NativeMixerMuteScope::Independent, slot, &[position]).ok()
    }
}

/// Requested gain in explicitly selected native or supported metadata units.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NativeMixerGain {
    /// Exact raw integer level on the driver's minimum-based step grid.
    RawStep(i64),
    /// Hundredths of a dB (or metadata mute) rounded by the caller's rule to a raw level.
    Decibels {
        gain: AudioControlDbGain,
        rounding: AudioControlDbRounding,
    },
}

/// One caller-known speaker update; at least one requested property must be present.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NativeMixerUpdate {
    pub position: ChannelPosition,
    pub gain: Option<NativeMixerGain>,
    pub muted: Option<bool>,
}

/// Independent native integer observation, without promising current hardware gain.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NativeMixerVolumeObservation {
    pub control: AudioControlId,
    pub raw_step: i64,
}

/// Native Boolean observation with caller-declared polarity and affected scope.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NativeMixerMuteObservation {
    pub control: AudioControlId,
    pub capability: NativeMixerMuteCapability,
    pub muted: bool,
}

/// Observations for one explicitly mapped speaker; None where no control is bound.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NativeMixerChannelState {
    pub position: ChannelPosition,
    pub volume: Option<NativeMixerVolumeObservation>,
    pub mute: Option<NativeMixerMuteObservation>,
}

/// Sequential native observations; controls are not read as one atomic snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NativeMixerSnapshot {
    pub card: AudioDeviceCard,
    pub channels: Vec<NativeMixerChannelState>,
}

/// A write whose native ioctl completed and returned an owned full readback.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NativeMixerControlCommit {
    pub control: AudioControlId,
    pub readback: AudioControlValues,
    pub matches_requested: bool,
}

/// Confirmed readbacks in attachment control order; no cross-control transaction is implied.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NativeMixerApplyReport {
    pub confirmed: Vec<NativeMixerControlCommit>,
}

/// Mapping, admission, revalidation or driver failure.
#[derive(Debug)]
pub enum NativeMixerError {
    /// Empty, wrong-type or unavailable control bindings.
    InvalidBindings,
    /// The bindings include identities from different open-card owners.
    ForeignControls,
    /// A native numid appears more than once, including across volume/mute roles.
    DuplicateControl,
    /// A speaker appears more than once for the same volume/mute role.
    DuplicateChannel,
    SharedMuteRequiresGroup {
        control: AudioControlId,
        capability: NativeMixerMuteCapability,
    },
    SharedMuteConflict {
        control: AudioControlId,
        slot: usize,
    },
    /// Empty, over-limit, repeated or property-free channel updates.
    InvalidUpdates,
    /// A requested channel property has no explicit binding.
    UnmappedChannel,
    /// Another operation through this shared mixer attachment already runs.
    Busy,
    /// Card metadata differs from the explicit attachment baseline.
    CardChanged,
    /// Fresh capabilities or supported TLV data differ from the checked baseline.
    MetadataChanged,
    /// Another writer changed the observed vector before this operation wrote it.
    ValuesChanged,
    /// Driver readback differed; it is retained in the failure's confirmed list.
    ReadbackDifferent,
    /// A typed worker reply did not match the submitted operation.
    UnexpectedReply,
    /// This wrapper future already transferred its terminal result.
    AlreadyTaken,
    Device(AudioDeviceError),
    /// Admission refusals and worker failures keep the original request and device cause.
    Submission(AudioDeviceSubmissionError),
    Worker(AudioDeviceWorkerError),
    PairedSubmission(AudioPcmSubmissionError),
    PairedWorker(AudioPcmWorkerError),
    /// The reply violated the selected identity or sealed opening baseline.
    UnexpectedPairedReply(Box<AudioPcmWorkerReply>),
    /// A read-only paired attachment refused the write; the updates are returned.
    ReadOnlyPairedAttachment {
        updates: Vec<NativeMixerUpdate>,
    },
    UnsupportedPairedRequest {
        request: AudioDeviceRequest,
    },
    /// A paired native write failed; requested is the returned whole vector.
    PairedControlWrite {
        id: AudioControlId,
        requested: AudioControlValues,
        source: AudioDeviceError,
    },
}

impl fmt::Display for NativeMixerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Device(source) => write!(formatter, "native mixer validation failed: {source}"),
            Self::Submission(source) => write!(
                formatter,
                "native mixer admission failed: {:?}",
                source.reason()
            ),
            Self::Worker(source) => write!(formatter, "native mixer worker failed: {source}"),
            Self::PairedSubmission(source) => write!(
                formatter,
                "paired mixer admission failed: {:?}",
                source.reason()
            ),
            Self::PairedWorker(source) => write!(formatter, "paired mixer worker failed: {source}"),
            Self::PairedControlWrite { source, .. } => {
                write!(formatter, "paired mixer write failed: {source}")
            }
            other => write!(formatter, "native mixer error: {other:?}"),
        }
    }
}

impl Error for NativeMixerError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Device(source) => Some(source),
            Self::Worker(source) => Some(source),
            Self::PairedWorker(source) => Some(source),
            Self::PairedControlWrite { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Terminal failure retains all confirmed earlier writes instead of claiming rollback.
#[derive(Debug)]
pub struct NativeMixerFailure {
    pub cause: NativeMixerError,
    pub confirmed: Vec<NativeMixerControlCommit>,
    /// A dispatched control whose effective result could not be confirmed.
    pub indeterminate: Option<AudioControlId>,
}

impl fmt::Display for NativeMixerFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} ({} confirmed writes, indeterminate={:?})",
            self.cause,
            self.confirmed.len(),
            self.indeterminate
        )
    }
}

impl Error for NativeMixerFailure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.cause)
    }
}

impl From<NativeMixerError> for NativeMixerFailure {
    fn from(cause: NativeMixerError) -> Self {
        Self {
            cause,
            confirmed: Vec::new(),
            indeterminate: None,
        }
    }
}

type Operation<T> = dyn Future<Output = Result<T, NativeMixerFailure>> + Send + 'static;

/// Owned lazy control operation yielding one result on polling; drop cancels queued work without
/// reversing dispatched writes. Await to keep partial/indeterminate outcomes.
pub struct NativeMixerFuture<T> {
    operation: Option<Pin<Box<Operation<T>>>>,
}

impl<T> NativeMixerFuture<T> {
    fn new(
        operation: impl Future<Output = Result<T, NativeMixerFailure>> + Send + 'static,
    ) -> Self {
        Self {
            operation: Some(Box::pin(operation)),
        }
    }
}

impl<T> Future for NativeMixerFuture<T> {
    type Output = Result<T, NativeMixerFailure>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let Some(operation) = this.operation.as_mut() else {
            return Poll::Ready(Err(NativeMixerError::AlreadyTaken.into()));
        };
        let result = operation.as_mut().poll(context);
        if result.is_ready() {
            this.operation = None;
        }
        result
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum PairedAccess {
    ReadOnly,
    Writable,
}

enum MixerWorker {
    Standalone(AudioDeviceWorker),
    Paired {
        worker: AudioPcmWorker,
        source: AudioControlEventSource,
        protocol: AudioControlProtocol,
        access: PairedAccess,
    },
}

struct MixerInner {
    worker: MixerWorker,
    card: AudioDeviceCard,
    bindings: Vec<NativeMixerBinding>,
    positions: Vec<ChannelPosition>,
    busy: AtomicBool,
}

struct OperationGuard(Arc<MixerInner>);

impl OperationGuard {
    fn acquire(inner: Arc<MixerInner>) -> Result<Self, NativeMixerError> {
        inner
            .busy
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .map_err(|_| NativeMixerError::Busy)?;
        Ok(Self(inner))
    }
}

impl Drop for OperationGuard {
    fn drop(&mut self) {
        self.0.busy.store(false, Ordering::Release);
    }
}

/// Shared attachment to one caller-created native worker and card; one operation runs at a
/// time (clones share the gate), but external writers interleave, so vectors are rechecked.
#[derive(Clone)]
pub struct NativeMixer {
    inner: Arc<MixerInner>,
}

impl NativeMixer {
    /// Lazily verifies the exact cached opening card and explicit bindings; no discovery, routing
    /// inference, native writes or opens. Foreign IDs are checked by fresh ControlInfo responses.
    pub fn attach(
        worker: AudioDeviceWorker,
        card: AudioDeviceCard,
        bindings: Vec<NativeMixerBinding>,
    ) -> NativeMixerFuture<Self> {
        NativeMixerFuture::new(async move {
            let worker = MixerWorker::Standalone(worker);
            let positions = validate_bindings(&bindings)?;
            check_card(&worker, &card).await?;
            for binding in &bindings {
                check_info(&worker, binding).await?;
            }
            Ok(Self {
                inner: Arc::new(MixerInner {
                    worker,
                    card,
                    bindings,
                    positions,
                    busy: AtomicBool::new(false),
                }),
            })
        })
    }

    /// Lazily attaches bindings to the paired PCM/control worker; cached card/protocol and sealed
    /// descriptor owner are checked. Read and dB metadata only; apply returns a typed refusal.
    pub fn attach_paired(
        worker: AudioPcmWorker,
        source: AudioControlEventSource,
        card: AudioDeviceCard,
        bindings: Vec<NativeMixerBinding>,
    ) -> NativeMixerFuture<Self> {
        Self::attach_paired_with_access(worker, source, card, bindings, PairedAccess::ReadOnly)
    }

    /// Opts into sequential native gain/mute writes through this paired owner after read-only
    /// qualification; external races and cancellation keep uncertainty, with no rollback or replay.
    pub fn attach_paired_writable(
        worker: AudioPcmWorker,
        source: AudioControlEventSource,
        card: AudioDeviceCard,
        bindings: Vec<NativeMixerBinding>,
    ) -> NativeMixerFuture<Self> {
        Self::attach_paired_with_access(worker, source, card, bindings, PairedAccess::Writable)
    }

    fn attach_paired_with_access(
        worker: AudioPcmWorker,
        source: AudioControlEventSource,
        card: AudioDeviceCard,
        bindings: Vec<NativeMixerBinding>,
        access: PairedAccess,
    ) -> NativeMixerFuture<Self> {
        NativeMixerFuture::new(async move {
            let positions = validate_bindings(&bindings)?;
            if bindings
                .iter()
                .any(|binding| !source.owns(binding.info.id()))
            {
                return Err(NativeMixerError::ForeignControls.into());
            }
            let reply = worker
                .submit(AudioPcmWorkerRequest::ControlCardInfo)
                .map_err(NativeMixerError::PairedSubmission)?
                .await
                .map_err(NativeMixerError::PairedWorker)?;
            let protocol = match reply {
                AudioPcmWorkerReply::ControlCardInfo {
                    card: observed,
                    protocol,
                    source: observed_source,
                } if observed == card && observed_source == source => protocol,
                reply => {
                    return Err(NativeMixerError::UnexpectedPairedReply(Box::new(reply)).into());
                }
            };
            let worker = MixerWorker::Paired {
                worker,
                source,
                protocol,
                access,
            };
            for binding in &bindings {
                check_info(&worker, binding).await?;
            }
            Ok(Self {
                inner: Arc::new(MixerInner {
                    worker,
                    card,
                    bindings,
                    positions,
                    busy: AtomicBool::new(false),
                }),
            })
        })
    }

    /// Whether this attachment explicitly refuses writes before native dispatch.
    pub fn is_read_only(&self) -> bool {
        matches!(
            self.inner.worker,
            MixerWorker::Paired {
                access: PairedAccess::ReadOnly,
                ..
            }
        )
    }

    pub(crate) fn paired_source(&self) -> Option<AudioControlEventSource> {
        match &self.inner.worker {
            MixerWorker::Paired { source, .. } => Some(*source),
            _ => None,
        }
    }

    pub(crate) fn paired_worker_matches(&self, expected: &AudioPcmWorker) -> bool {
        match &self.inner.worker {
            MixerWorker::Paired { worker, .. } => worker.same_owner(expected),
            _ => false,
        }
    }

    /// Borrow explicit native-slot mappings; no caller may mutate the baseline.
    pub fn bindings(&self) -> &[NativeMixerBinding] {
        &self.inner.bindings
    }

    pub fn card(&self) -> &AudioDeviceCard {
        &self.inner.card
    }

    /// Lazily reads raw volume and interpreted mute values, checking cached card evidence and fresh
    /// capabilities around each read; dB metadata is a separate operation.
    pub fn read(&self) -> NativeMixerFuture<NativeMixerSnapshot> {
        let inner = self.inner.clone();
        NativeMixerFuture::new(async move {
            let _guard = OperationGuard::acquire(inner.clone())?;
            check_card(&inner.worker, &inner.card).await?;
            let mut channels = Vec::with_capacity(inner.positions.len());
            for position in &inner.positions {
                channels.push(NativeMixerChannelState {
                    position: *position,
                    volume: None,
                    mute: None,
                });
            }
            for binding in &inner.bindings {
                check_info(&inner.worker, binding).await?;
                let values = read_values(&inner.worker, binding).await?;
                check_info(&inner.worker, binding).await?;
                for position in binding.affected_positions() {
                    let slot = binding
                        .slot_for_position(*position)
                        .ok_or(NativeMixerError::InvalidBindings)?;
                    let state = channels
                        .iter_mut()
                        .find(|state| state.position == *position)
                        .ok_or(NativeMixerError::InvalidBindings)?;
                    match (&values, binding.role) {
                        (AudioControlValues::Integer(values), NativeMixerControlRole::Volume) => {
                            state.volume = Some(NativeMixerVolumeObservation {
                                control: *binding.info.id(),
                                raw_step: values[slot],
                            });
                        }
                        (
                            AudioControlValues::Boolean(values),
                            NativeMixerControlRole::Mute { muted_value },
                        ) => {
                            state.mute = Some(NativeMixerMuteObservation {
                                control: *binding.info.id(),
                                capability: binding
                                    .mute_capability(*position)
                                    .ok_or(NativeMixerError::InvalidBindings)?,
                                muted: values[slot] == muted_value,
                            });
                        }
                        _ => return Err(NativeMixerError::UnexpectedReply.into()),
                    }
                }
            }
            Ok(NativeMixerSnapshot {
                card: inner.card.clone(),
                channels,
            })
        })
    }

    /// Lazily interprets native dB metadata for a mapped volume channel; needs readable TLV and
    /// unchanged owner/type/count/range/access. The conversion is an immutable snapshot.
    pub fn read_db_metadata(
        &self,
        position: ChannelPosition,
    ) -> NativeMixerFuture<AudioControlDbMetadata> {
        let inner = self.inner.clone();
        NativeMixerFuture::new(async move {
            let _guard = OperationGuard::acquire(inner.clone())?;
            check_card(&inner.worker, &inner.card).await?;
            let binding = inner
                .bindings
                .iter()
                .find(|binding| {
                    binding.role == NativeMixerControlRole::Volume
                        && binding.channels.slot(position).is_some()
                })
                .ok_or(NativeMixerError::UnmappedChannel)?;
            check_info(&inner.worker, binding).await?;
            let tlv = read_tlv(&inner.worker, binding).await?;
            check_info(&inner.worker, binding).await?;
            tlv.parse_db_metadata()
                .map_err(|error| NativeMixerError::Device(error).into())
        })
    }

    /// Preflights all updates before the first write, then writes complete vectors in order;
    /// checks repeat before each write and changes stop later writes. Read-only attachments refuse.
    pub fn apply(
        &self,
        updates: Vec<NativeMixerUpdate>,
    ) -> NativeMixerFuture<NativeMixerApplyReport> {
        let inner = self.inner.clone();
        NativeMixerFuture::new(async move {
            if matches!(
                inner.worker,
                MixerWorker::Paired {
                    access: PairedAccess::ReadOnly,
                    ..
                }
            ) {
                return Err(NativeMixerError::ReadOnlyPairedAttachment { updates }.into());
            }
            let _guard = OperationGuard::acquire(inner.clone())?;
            validate_updates(&inner.bindings, &updates)?;
            check_card(&inner.worker, &inner.card).await?;
            let prepared = prepare_updates(&inner, &updates).await?;
            apply_prepared(&inner, prepared).await
        })
    }
}

fn validate_bindings(
    bindings: &[NativeMixerBinding],
) -> Result<Vec<ChannelPosition>, NativeMixerError> {
    let owner = bindings
        .first()
        .ok_or(NativeMixerError::InvalidBindings)?
        .info
        .id()
        .owner;
    let mut positions = Vec::with_capacity(MAX_PCM_STREAM_CHANNELS);
    for (index, binding) in bindings.iter().enumerate() {
        if binding.info.id().owner != owner {
            return Err(NativeMixerError::ForeignControls);
        }
        for previous in &bindings[..index] {
            if previous.info.id().numid() == binding.info.id().numid() {
                return Err(NativeMixerError::DuplicateControl);
            }
            let same_role = matches!(
                (previous.role, binding.role),
                (
                    NativeMixerControlRole::Volume,
                    NativeMixerControlRole::Volume
                ) | (
                    NativeMixerControlRole::Mute { .. },
                    NativeMixerControlRole::Mute { .. }
                )
            );
            if same_role
                && binding
                    .affected_positions()
                    .iter()
                    .any(|position| previous.affected_positions().contains(position))
            {
                return Err(NativeMixerError::DuplicateChannel);
            }
        }
        for position in binding.affected_positions() {
            if !positions.contains(position) {
                if positions.len() == MAX_PCM_STREAM_CHANNELS {
                    return Err(NativeMixerError::InvalidBindings);
                }
                positions.push(*position);
            }
        }
    }
    if bindings
        .iter()
        .any(|binding| !binding.supports_positions(&positions))
    {
        return Err(NativeMixerError::InvalidBindings);
    }
    Ok(positions)
}

fn validate_updates(
    bindings: &[NativeMixerBinding],
    updates: &[NativeMixerUpdate],
) -> Result<(), NativeMixerError> {
    if updates.is_empty() || updates.len() > MAX_PCM_STREAM_CHANNELS {
        return Err(NativeMixerError::InvalidUpdates);
    }
    for (index, update) in updates.iter().enumerate() {
        if (update.gain.is_none() && update.muted.is_none())
            || updates[..index]
                .iter()
                .any(|previous| previous.position == update.position)
        {
            return Err(NativeMixerError::InvalidUpdates);
        }
        if update.gain.is_some()
            && !bindings.iter().any(|binding| {
                binding.role == NativeMixerControlRole::Volume
                    && binding.slot_for_position(update.position).is_some()
            })
        {
            return Err(NativeMixerError::UnmappedChannel);
        }
        if update.muted.is_some()
            && !bindings.iter().any(|binding| {
                matches!(binding.role, NativeMixerControlRole::Mute { .. })
                    && binding.slot_for_position(update.position).is_some()
            })
        {
            return Err(NativeMixerError::UnmappedChannel);
        }
    }
    for binding in bindings {
        let Some(capability) = binding.shared_mute else {
            continue;
        };
        let requested = updates.iter().find_map(|update| {
            capability
                .affected_positions()
                .contains(&update.position)
                .then_some(update.muted)
                .flatten()
        });
        let Some(muted) = requested else {
            continue;
        };
        for position in capability.affected_positions() {
            let request = updates
                .iter()
                .find(|update| update.position == *position)
                .and_then(|update| update.muted);
            match request {
                None => {
                    return Err(NativeMixerError::SharedMuteRequiresGroup {
                        control: *binding.info.id(),
                        capability,
                    });
                }
                Some(value) if value != muted => {
                    return Err(NativeMixerError::SharedMuteConflict {
                        control: *binding.info.id(),
                        slot: capability.slot,
                    });
                }
                Some(_) => {}
            }
        }
    }
    Ok(())
}

async fn request(
    worker: &MixerWorker,
    request: AudioDeviceRequest,
) -> Result<AudioDeviceReply, NativeMixerError> {
    match worker {
        MixerWorker::Standalone(worker) => worker
            .submit(request)
            .map_err(NativeMixerError::Submission)?
            .await
            .map_err(NativeMixerError::Worker),
        MixerWorker::Paired {
            worker,
            source,
            protocol,
            access,
        } => {
            if let AudioDeviceRequest::WriteControl { id, values } = request {
                if *access != PairedAccess::Writable {
                    return Err(NativeMixerError::UnsupportedPairedRequest {
                        request: AudioDeviceRequest::WriteControl { id, values },
                    });
                }
                let reply = worker
                    .submit(AudioPcmWorkerRequest::WriteMixerControl { id, values })
                    .map_err(NativeMixerError::PairedSubmission)?
                    .await
                    .map_err(NativeMixerError::PairedWorker)?;
                return match reply {
                    AudioPcmWorkerReply::MixerControlWritten {
                        id: observed,
                        requested,
                        outcome,
                    } if observed == id => {
                        outcome.map(AudioDeviceReply::Values).map_err(|source| {
                            NativeMixerError::PairedControlWrite {
                                id,
                                requested,
                                source,
                            }
                        })
                    }
                    reply => Err(NativeMixerError::UnexpectedPairedReply(Box::new(reply))),
                };
            }
            let operation = match &request {
                AudioDeviceRequest::CardInfo => AudioPcmWorkerRequest::ControlCardInfo,
                AudioDeviceRequest::ControlInfo(id) => AudioPcmWorkerRequest::ControlInfo(*id),
                AudioDeviceRequest::ReadControl(id) => AudioPcmWorkerRequest::ReadControl(*id),
                AudioDeviceRequest::ReadControlTlv(id) => {
                    AudioPcmWorkerRequest::ReadControlTlv(*id)
                }
                _ => return Err(NativeMixerError::UnsupportedPairedRequest { request }),
            };
            let reply = worker
                .submit(operation)
                .map_err(NativeMixerError::PairedSubmission)?
                .await
                .map_err(NativeMixerError::PairedWorker)?;
            match (request, reply) {
                (
                    AudioDeviceRequest::CardInfo,
                    AudioPcmWorkerReply::ControlCardInfo {
                        card,
                        protocol: actual,
                        source: actual_source,
                    },
                ) if actual == *protocol && actual_source == *source => {
                    Ok(AudioDeviceReply::CardInfo {
                        card,
                        protocol: actual,
                    })
                }
                (
                    AudioDeviceRequest::ControlInfo(expected),
                    AudioPcmWorkerReply::ControlInfo { id, outcome },
                ) if expected == id => outcome
                    .map(AudioDeviceReply::ControlInfo)
                    .map_err(NativeMixerError::Device),
                (
                    AudioDeviceRequest::ReadControl(expected),
                    AudioPcmWorkerReply::ControlRead { id, outcome },
                ) if expected == id => outcome
                    .map(AudioDeviceReply::Values)
                    .map_err(NativeMixerError::Device),
                (
                    AudioDeviceRequest::ReadControlTlv(expected),
                    AudioPcmWorkerReply::ControlTlv { id, outcome },
                ) if expected == id => outcome
                    .map(AudioDeviceReply::ControlTlv)
                    .map_err(NativeMixerError::Device),
                (_, reply) => Err(NativeMixerError::UnexpectedPairedReply(Box::new(reply))),
            }
        }
    }
}

// Both transports compare cached descriptor-opening evidence, never a fresh card query or
// physical identity; paired transport also checks seal and protocol before normalizing.
async fn check_card(
    worker: &MixerWorker,
    expected: &AudioDeviceCard,
) -> Result<(), NativeMixerError> {
    match request(worker, AudioDeviceRequest::CardInfo).await? {
        AudioDeviceReply::CardInfo { card, .. } if card == *expected => Ok(()),
        AudioDeviceReply::CardInfo { .. } => Err(NativeMixerError::CardChanged),
        _ => Err(NativeMixerError::UnexpectedReply),
    }
}

async fn check_info(
    worker: &MixerWorker,
    binding: &NativeMixerBinding,
) -> Result<(), NativeMixerError> {
    match request(worker, AudioDeviceRequest::ControlInfo(*binding.info.id())).await? {
        AudioDeviceReply::ControlInfo(info) if info == binding.info => Ok(()),
        AudioDeviceReply::ControlInfo(_) => Err(NativeMixerError::MetadataChanged),
        _ => Err(NativeMixerError::UnexpectedReply),
    }
}

fn valid_raw(range: AudioControlIntegerRange, raw: i64) -> bool {
    let step = i128::from(range.step.max(1));
    raw >= range.minimum
        && raw <= range.maximum
        && (i128::from(raw) - i128::from(range.minimum)) % step == 0
}

fn validate_values(
    binding: &NativeMixerBinding,
    values: &AudioControlValues,
) -> Result<(), NativeMixerError> {
    let valid = match (binding.role, values) {
        (NativeMixerControlRole::Volume, AudioControlValues::Integer(values)) => {
            let range = binding
                .info
                .integer_range()
                .ok_or(NativeMixerError::InvalidBindings)?;
            values.len() == binding.info.value_count()
                && values.iter().all(|value| valid_raw(range, *value))
        }
        (NativeMixerControlRole::Mute { .. }, AudioControlValues::Boolean(values)) => {
            values.len() == binding.info.value_count()
        }
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err(NativeMixerError::Device(AudioDeviceError::InvalidValues))
    }
}

async fn read_values(
    worker: &MixerWorker,
    binding: &NativeMixerBinding,
) -> Result<AudioControlValues, NativeMixerError> {
    match request(worker, AudioDeviceRequest::ReadControl(*binding.info.id())).await? {
        AudioDeviceReply::Values(values) => {
            validate_values(binding, &values)?;
            Ok(values)
        }
        _ => Err(NativeMixerError::UnexpectedReply),
    }
}

async fn read_tlv(
    worker: &MixerWorker,
    binding: &NativeMixerBinding,
) -> Result<AudioControlTlv, NativeMixerError> {
    match request(
        worker,
        AudioDeviceRequest::ReadControlTlv(*binding.info.id()),
    )
    .await?
    {
        AudioDeviceReply::ControlTlv(tlv) if tlv.control_info() == &binding.info => Ok(tlv),
        AudioDeviceReply::ControlTlv(_) => Err(NativeMixerError::MetadataChanged),
        _ => Err(NativeMixerError::UnexpectedReply),
    }
}

struct PreparedControl {
    index: usize,
    observed: AudioControlValues,
    requested: AudioControlValues,
    tlv: Option<AudioControlTlv>,
}

fn affects(binding: &NativeMixerBinding, update: &NativeMixerUpdate) -> bool {
    binding.slot_for_position(update.position).is_some()
        && match binding.role {
            NativeMixerControlRole::Volume => update.gain.is_some(),
            NativeMixerControlRole::Mute { .. } => update.muted.is_some(),
        }
}

async fn prepare_updates(
    inner: &MixerInner,
    updates: &[NativeMixerUpdate],
) -> Result<Vec<PreparedControl>, NativeMixerError> {
    let mut prepared = Vec::with_capacity(inner.bindings.len());
    for (index, binding) in inner.bindings.iter().enumerate() {
        if !updates.iter().any(|update| affects(binding, update)) {
            continue;
        }
        check_info(&inner.worker, binding).await?;
        // Only volume controls carry dB metadata; a mute binding affected by an update that
        // also requests a dB gain must not read TLV from its Boolean control.
        let needs_db = binding.role == NativeMixerControlRole::Volume
            && updates.iter().any(|update| {
                affects(binding, update)
                    && matches!(update.gain, Some(NativeMixerGain::Decibels { .. }))
            });
        let tlv = if needs_db {
            Some(read_tlv(&inner.worker, binding).await?)
        } else {
            None
        };
        let db = tlv
            .as_ref()
            .map(AudioControlTlv::parse_db_metadata)
            .transpose()
            .map_err(NativeMixerError::Device)?;
        let observed = read_values(&inner.worker, binding).await?;
        check_info(&inner.worker, binding).await?;
        let mut requested = observed.clone();
        for update in updates.iter().filter(|update| affects(binding, update)) {
            let slot = binding
                .slot_for_position(update.position)
                .ok_or(NativeMixerError::UnmappedChannel)?;
            match (&mut requested, binding.role) {
                (AudioControlValues::Integer(values), NativeMixerControlRole::Volume) => {
                    values[slot] = match update.gain.ok_or(NativeMixerError::InvalidUpdates)? {
                        NativeMixerGain::RawStep(raw) => raw,
                        NativeMixerGain::Decibels { gain, rounding } => db
                            .as_ref()
                            .ok_or(NativeMixerError::UnexpectedReply)?
                            .raw_for_gain(gain, rounding)
                            .map_err(NativeMixerError::Device)?,
                    };
                }
                (
                    AudioControlValues::Boolean(values),
                    NativeMixerControlRole::Mute { muted_value },
                ) => {
                    let muted = update.muted.ok_or(NativeMixerError::InvalidUpdates)?;
                    values[slot] = if muted { muted_value } else { !muted_value };
                }
                _ => return Err(NativeMixerError::UnexpectedReply),
            }
        }
        validate_values(binding, &requested)?;
        prepared.push(PreparedControl {
            index,
            observed,
            requested,
            tlv,
        });
    }
    Ok(prepared)
}

async fn recheck_prepared(
    inner: &MixerInner,
    control: &PreparedControl,
) -> Result<(), NativeMixerError> {
    let binding = &inner.bindings[control.index];
    check_card(&inner.worker, &inner.card).await?;
    check_prepared_metadata(inner, control).await?;
    let current = read_values(&inner.worker, binding).await?;
    if current != control.observed {
        return Err(NativeMixerError::ValuesChanged);
    }
    check_info(&inner.worker, binding).await
}

async fn check_prepared_metadata(
    inner: &MixerInner,
    control: &PreparedControl,
) -> Result<(), NativeMixerError> {
    let binding = &inner.bindings[control.index];
    check_info(&inner.worker, binding).await?;
    if let Some(expected) = &control.tlv {
        let current = read_tlv(&inner.worker, binding).await?;
        if current != *expected {
            return Err(NativeMixerError::MetadataChanged);
        }
    }
    Ok(())
}

fn write_uncertain(error: &NativeMixerError) -> bool {
    match error {
        NativeMixerError::Worker(AudioDeviceWorkerError::Device(
            AudioDeviceError::WriteIndeterminate { .. },
        ))
        | NativeMixerError::Worker(AudioDeviceWorkerError::WorkerPanicked)
        | NativeMixerError::PairedControlWrite {
            source: AudioDeviceError::WriteIndeterminate { .. },
            ..
        }
        | NativeMixerError::UnexpectedPairedReply(_) => true,
        NativeMixerError::PairedWorker(source) => {
            source.control_write_effects_indeterminate()
                || matches!(source, AudioPcmWorkerError::AlreadyTaken)
        }
        _ => false,
    }
}

async fn apply_prepared(
    inner: &MixerInner,
    prepared: Vec<PreparedControl>,
) -> Result<NativeMixerApplyReport, NativeMixerFailure> {
    let mut confirmed = Vec::with_capacity(prepared.len());
    for control in prepared {
        let id = *inner.bindings[control.index].info.id();
        if let Err(cause) = recheck_prepared(inner, &control).await {
            return Err(NativeMixerFailure {
                cause,
                confirmed,
                indeterminate: None,
            });
        }
        let outcome = request(
            &inner.worker,
            AudioDeviceRequest::WriteControl {
                id,
                values: control.requested.clone(),
            },
        )
        .await;
        match outcome {
            Ok(AudioDeviceReply::Values(readback)) => {
                if let Err(cause) = validate_values(&inner.bindings[control.index], &readback) {
                    return Err(NativeMixerFailure {
                        cause,
                        confirmed,
                        indeterminate: Some(id),
                    });
                }
                let matches_requested = readback == control.requested;
                confirmed.push(NativeMixerControlCommit {
                    control: id,
                    readback,
                    matches_requested,
                });
                if !matches_requested {
                    return Err(NativeMixerFailure {
                        cause: NativeMixerError::ReadbackDifferent,
                        confirmed,
                        indeterminate: None,
                    });
                }
                if let Err(cause) = check_prepared_metadata(inner, &control).await {
                    return Err(NativeMixerFailure {
                        cause,
                        confirmed,
                        indeterminate: None,
                    });
                }
            }
            Ok(_) => {
                return Err(NativeMixerFailure {
                    cause: NativeMixerError::UnexpectedReply,
                    confirmed,
                    indeterminate: Some(id),
                });
            }
            Err(cause) => {
                let indeterminate = if write_uncertain(&cause) {
                    Some(id)
                } else {
                    None
                };
                return Err(NativeMixerFailure {
                    cause,
                    confirmed,
                    indeterminate,
                });
            }
        }
    }
    Ok(NativeMixerApplyReport { confirmed })
}
