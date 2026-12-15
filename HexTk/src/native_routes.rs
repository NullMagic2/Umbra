//! Module: hex_toolkit::native_routes
//! Purpose: Select explicitly declared speaker modes through native enum controls.
//! Created: 2026-10-05
//! Architecture: Explicit enum-slot recipes use standalone or paired control workers.
//! Sequential readback preserves other slots without inferring physical routing.
use crate::audio::SoundMode;
use crate::audio_device::{
    AudioControlEnumeratedItem, AudioControlEvent, AudioControlEventAdmissionError,
    AudioControlEventRead, AudioControlEventReadOutcome, AudioControlEventReport,
    AudioControlEventSource, AudioControlId, AudioControlInfo, AudioControlProtocol,
    AudioControlType, AudioControlValues, AudioDeviceCard, AudioDeviceError,
};
use crate::audio_device_worker::{
    AudioDeviceReply, AudioDeviceRequest, AudioDeviceSubmissionError, AudioDeviceWorker,
    AudioDeviceWorkerError,
};
use crate::audio_pcm_worker::{
    AudioPcmSubmissionError, AudioPcmWorker, AudioPcmWorkerError, AudioPcmWorkerReply,
    AudioPcmWorkerRequest,
};
use std::error::Error;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::task::{Context, Poll};

/// Caller-known association; a label or channel count is never interpreted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NativeRouteChoice {
    pub mode: SoundMode,
    pub item_index: u32,
}

/// Immutable explicit recipe for one complete-vector native control.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NativeRouteBinding {
    info: AudioControlInfo,
    slot: usize,
    choices: Vec<NativeRouteChoice>,
}

impl NativeRouteBinding {
    /// Validate an active readable/writable Mixer enum snapshot and bounded recipe; the device
    /// rechecks ownership on use. Modes and indices must be unique; unmapped choices stay valid.
    pub fn new(
        info: AudioControlInfo,
        slot: usize,
        choices: Vec<NativeRouteChoice>,
    ) -> Result<Self, NativeRouteError> {
        let binding = Self {
            info,
            slot,
            choices,
        };
        binding.validate()?;
        Ok(binding)
    }

    pub fn control_info(&self) -> &AudioControlInfo {
        &self.info
    }

    pub fn slot(&self) -> usize {
        self.slot
    }

    pub fn choices(&self) -> &[NativeRouteChoice] {
        &self.choices
    }

    fn validate(&self) -> Result<(), NativeRouteError> {
        let count = self.info.enumerated_item_count().unwrap_or(0);
        if self.info.control_type() != AudioControlType::Enumerated
            || self.info.id().interface() != crate::audio_device::AudioControlInterface::Mixer
            || !self.info.is_readable()
            || !self.info.is_writable()
            || self.info.is_inactive()
            || self.slot >= self.info.value_count()
            || count == 0
            || self.choices.is_empty()
        {
            return Err(NativeRouteError::InvalidBinding);
        }
        for (index, choice) in self.choices.iter().enumerate() {
            if choice.item_index >= count
                || self.choices[..index].iter().any(|earlier| {
                    earlier.mode == choice.mode || earlier.item_index == choice.item_index
                })
            {
                return Err(NativeRouteError::InvalidBinding);
            }
        }
        Ok(())
    }

    fn mode(&self, index: u32) -> Option<SoundMode> {
        self.choices
            .iter()
            .find(|choice| choice.item_index == index)
            .map(|choice| choice.mode)
    }
}

/// Independently observed native vector and caller-interpreted selected slot. Unmapped choices
/// stay in values; mode appears only for an explicit recipe and does not certify physical routing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NativeRouteObservation {
    pub control: AudioControlId,
    pub values: Vec<u32>,
    pub item_index: u32,
    pub mode: Option<SoundMode>,
}

/// Native observation after selection, without physical-routing proof. Full
/// readback survives mismatch; wrote_control is false for an observed no-op.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NativeRouteSelection {
    pub requested: SoundMode,
    pub wrote_control: bool,
    pub observation: NativeRouteObservation,
    pub matches_requested: bool,
}

/// Recipe, admission, identity, capability, readback or native operation failure.
#[derive(Debug)]
pub enum NativeRouteError {
    /// Empty/ambiguous/out-of-range recipe or unsupported native capabilities.
    InvalidBinding,
    UnmappedMode,
    /// Another operation through this shared attachment is pending.
    Busy,
    /// Opening card metadata or fresh element metadata differs from the attachment baseline.
    CardChanged,
    MetadataChanged,
    /// Another writer changed the complete vector between preflight reads.
    ValuesChanged,
    /// Acknowledged full readback differs; failure retains the observed selection.
    ReadbackDifferent,
    UnexpectedReply,
    /// This future already transferred its terminal result.
    AlreadyTaken,
    /// Admission refusals and worker failures keep the original request and uncertainty.
    Submission(AudioDeviceSubmissionError),
    Worker(AudioDeviceWorkerError),
    PairedSubmission(AudioPcmSubmissionError),
    PairedWorker(AudioPcmWorkerError),
    /// A paired native failure with the original query or requested full vector.
    PairedControlOperation {
        request: AudioDeviceRequest,
        source: AudioDeviceError,
    },
    UnexpectedPairedReply(Box<AudioPcmWorkerReply>),
    /// A read-only paired attachment refused this mode before submitting requests.
    ReadOnlyPairedAttachment {
        requested: SoundMode,
    },
    UnsupportedPairedRequest {
        request: AudioDeviceRequest,
    },
    /// The item was read but a later metadata check failed; both are returned.
    EnumeratedItemQualification {
        item: AudioControlEnumeratedItem,
        source: Box<NativeRouteError>,
    },
    /// Relevant observed events invalidated this shared paired baseline.
    BaselineInvalidated,
    /// This attachment has no paired event descriptor.
    EventSourceUnavailable,
    /// A borrowed event report was refused before any record was read; nothing was tainted.
    EventReportRefused(AudioControlEventAdmissionError),
    InvalidItemIndex {
        index: u32,
    },
}

/// Unknown masks on any element, or a removal, addition, info or TLV change of the bound
/// element, invalidate the selected baseline; unknown event types always do.
fn event_invalidates_binding(event: &AudioControlEvent, bound: &AudioControlId) -> bool {
    match event {
        AudioControlEvent::Element { id, changes } => {
            changes.unknown_mask != 0
                || (id == bound && (changes.info || changes.added || changes.tlv))
        }
        AudioControlEvent::Removed { id } => id == bound,
        AudioControlEvent::Unknown { .. } => true,
    }
}

impl fmt::Display for NativeRouteError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Worker(source) => write!(formatter, "native route worker failed: {source}"),
            Self::Submission(source) => write!(
                formatter,
                "native route admission failed: {:?}",
                source.reason()
            ),
            other => write!(formatter, "native route error: {other:?}"),
        }
    }
}

impl Error for NativeRouteError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Worker(source) => Some(source),
            Self::PairedWorker(source) => Some(source),
            Self::PairedControlOperation { source, .. } => Some(source),
            Self::EnumeratedItemQualification { source, .. } => Some(source.as_ref()),
            _ => None,
        }
    }
}

/// Terminal failure preserves an acknowledged readback and uncertain dispatch separately.
#[derive(Debug)]
pub struct NativeRouteFailure {
    pub cause: NativeRouteError,
    /// Acknowledged selection, including a differing readback or later metadata failure.
    pub confirmed: Option<NativeRouteSelection>,
    /// A dispatched write whose effective result could not be observed reliably.
    pub indeterminate: Option<AudioControlId>,
}

impl fmt::Display for NativeRouteFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} (confirmed={}, indeterminate={:?})",
            self.cause,
            self.confirmed.is_some(),
            self.indeterminate
        )
    }
}

impl Error for NativeRouteFailure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.cause)
    }
}

impl From<NativeRouteError> for NativeRouteFailure {
    fn from(cause: NativeRouteError) -> Self {
        Self {
            cause,
            confirmed: None,
            indeterminate: None,
        }
    }
}

type RouteOperation<T> = dyn Future<Output = Result<T, NativeRouteFailure>> + Send + 'static;

/// Lazy once-only future; only polling submits native operations. Drop cancels the queued
/// request and later steps; dispatched writes may finish after drop and are never rolled back.
pub struct NativeRouteFuture<T> {
    operation: Option<Pin<Box<RouteOperation<T>>>>,
}

impl<T> NativeRouteFuture<T> {
    fn new(
        operation: impl Future<Output = Result<T, NativeRouteFailure>> + Send + 'static,
    ) -> Self {
        Self {
            operation: Some(Box::pin(operation)),
        }
    }
}

impl<T> Future for NativeRouteFuture<T> {
    type Output = Result<T, NativeRouteFailure>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let Some(operation) = this.operation.as_mut() else {
            return Poll::Ready(Err(NativeRouteError::AlreadyTaken.into()));
        };
        let outcome = operation.as_mut().poll(context);
        if outcome.is_ready() {
            this.operation = None;
        }
        outcome
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum PairedAccess {
    ReadOnly,
    Writable,
}

enum RouteWorker {
    Standalone(AudioDeviceWorker),
    Paired {
        worker: AudioPcmWorker,
        source: AudioControlEventSource,
        protocol: AudioControlProtocol,
        access: PairedAccess,
        invalidated: Arc<AtomicBool>,
    },
}

struct RouteInner {
    worker: RouteWorker,
    card: AudioDeviceCard,
    binding: NativeRouteBinding,
    busy: AtomicBool,
}

struct RouteGuard(Arc<RouteInner>);

impl RouteGuard {
    fn acquire(inner: Arc<RouteInner>) -> Result<Self, NativeRouteError> {
        inner
            .busy
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .map_err(|_| NativeRouteError::Busy)?;
        Ok(Self(inner))
    }
}

impl Drop for RouteGuard {
    fn drop(&mut self) {
        self.0.busy.store(false, Ordering::Release);
    }
}

/// Clone-shared async attachment to one native routing recipe. Other attachments, raw requests
/// and external writers can interleave; identical-key replacement or relabeling goes undetected.
#[derive(Clone)]
pub struct NativeRoutes {
    inner: Arc<RouteInner>,
}

impl NativeRoutes {
    /// Lazily check descriptor card and fresh expected capabilities; no writes or opens.
    pub fn attach(
        worker: AudioDeviceWorker,
        card: AudioDeviceCard,
        binding: NativeRouteBinding,
    ) -> NativeRouteFuture<Self> {
        NativeRouteFuture::new(async move {
            binding.validate()?;
            let worker = RouteWorker::Standalone(worker);
            check_card(&worker, &card).await?;
            check_info(&worker, &binding).await?;
            Ok(Self {
                inner: Arc::new(RouteInner {
                    worker,
                    card,
                    binding,
                    busy: AtomicBool::new(false),
                }),
            })
        })
    }

    /// Attach to the paired descriptor with read-only policy; card/protocol/source and baseline
    /// capabilities are checked, the recipe needs writable hardware. No opens or native writes.
    pub fn attach_paired(
        worker: AudioPcmWorker,
        source: AudioControlEventSource,
        card: AudioDeviceCard,
        binding: NativeRouteBinding,
    ) -> NativeRouteFuture<Self> {
        Self::attach_paired_with_access(worker, source, card, binding, PairedAccess::ReadOnly)
    }

    /// Opt into later explicit selection writes using the same read-only setup.
    /// Selection is sequential and does not reconfigure PCM or certify routing.
    pub fn attach_paired_writable(
        worker: AudioPcmWorker,
        source: AudioControlEventSource,
        card: AudioDeviceCard,
        binding: NativeRouteBinding,
    ) -> NativeRouteFuture<Self> {
        Self::attach_paired_with_access(worker, source, card, binding, PairedAccess::Writable)
    }

    fn attach_paired_with_access(
        worker: AudioPcmWorker,
        source: AudioControlEventSource,
        card: AudioDeviceCard,
        binding: NativeRouteBinding,
        access: PairedAccess,
    ) -> NativeRouteFuture<Self> {
        NativeRouteFuture::new(async move {
            binding.validate()?;
            if !source.owns(binding.info.id()) {
                return Err(NativeRouteError::InvalidBinding.into());
            }
            let reply = worker
                .submit(AudioPcmWorkerRequest::ControlCardInfo)
                .map_err(NativeRouteError::PairedSubmission)?
                .await
                .map_err(NativeRouteError::PairedWorker)?;
            let protocol = match reply {
                AudioPcmWorkerReply::ControlCardInfo {
                    card: observed,
                    protocol,
                    source: actual,
                } if observed == card && actual == source => protocol,
                reply => {
                    return Err(NativeRouteError::UnexpectedPairedReply(Box::new(reply)).into());
                }
            };
            let worker = RouteWorker::Paired {
                worker,
                source,
                protocol,
                access,
                invalidated: Arc::new(AtomicBool::new(false)),
            };
            check_info(&worker, &binding).await?;
            Ok(Self {
                inner: Arc::new(RouteInner {
                    worker,
                    card,
                    binding,
                    busy: AtomicBool::new(false),
                }),
            })
        })
    }

    /// Whether selection is refused before any driver request.
    pub fn is_read_only(&self) -> bool {
        matches!(
            self.inner.worker,
            RouteWorker::Paired {
                access: PairedAccess::ReadOnly,
                ..
            }
        )
    }

    /// Monotonic local event-qualified taint; false cannot certify hardware freshness.
    pub fn is_baseline_invalidated(&self) -> bool {
        match &self.inner.worker {
            RouteWorker::Paired { invalidated, .. } => invalidated.load(Ordering::Acquire),
            RouteWorker::Standalone(_) => false,
        }
    }

    /// Inspects one event read from this attachment's paired descriptor. Relevant element
    /// changes, unknown records and read gaps taint all clones; returns the current taint.
    pub fn observe_control_events(
        &self,
        events: &Result<AudioControlEventRead, AudioDeviceError>,
    ) -> Result<bool, NativeRouteError> {
        let RouteWorker::Paired { invalidated, .. } = &self.inner.worker else {
            return Err(NativeRouteError::EventSourceUnavailable);
        };
        let bound = self.inner.binding.info.id();
        let invalidates = match events {
            Ok(AudioControlEventRead::WouldBlock) => false,
            Ok(AudioControlEventRead::Events(events)) => events
                .iter()
                .any(|event| event_invalidates_binding(event, bound)),
            Ok(AudioControlEventRead::Interrupted | AudioControlEventRead::Disconnected)
            | Err(_) => true,
        };
        if invalidates {
            invalidated.store(true, Ordering::Release);
        }
        Ok(invalidated.load(Ordering::Acquire))
    }

    /// Inspects one borrowed event report. The report must come from this attachment's exact
    /// sealed paired source and stay within the record and retained-capacity bounds; this is
    /// checked before any record is read, and a refused report leaves the taint untouched.
    /// Admitted reports taint like `observe_control_events`; undecodable records, trailing
    /// bytes, oversized reads and failed reads also taint. Returns the current taint.
    pub fn observe_control_event_report(
        &self,
        report: &AudioControlEventReport,
    ) -> Result<bool, NativeRouteError> {
        let RouteWorker::Paired {
            invalidated,
            source,
            ..
        } = &self.inner.worker
        else {
            return Err(NativeRouteError::EventSourceUnavailable);
        };
        report
            .admit_for(*source)
            .map_err(NativeRouteError::EventReportRefused)?;
        let bound = self.inner.binding.info.id();
        let invalidates = match &report.outcome {
            AudioControlEventReadOutcome::WouldBlock => false,
            AudioControlEventReadOutcome::Delivered {
                records,
                trailing_bytes,
                ..
            } => {
                *trailing_bytes != 0
                    || records.iter().any(|record| match &record.decoded {
                        Ok(event) => event_invalidates_binding(event, bound),
                        Err(_) => true,
                    })
            }
            AudioControlEventReadOutcome::Oversized { .. }
            | AudioControlEventReadOutcome::Interrupted
            | AudioControlEventReadOutcome::Disconnected(_)
            | AudioControlEventReadOutcome::Failed(_) => true,
        };
        if invalidates {
            invalidated.store(true, Ordering::Release);
        }
        Ok(invalidated.load(Ordering::Acquire))
    }

    pub(crate) fn paired_source(&self) -> Option<AudioControlEventSource> {
        match &self.inner.worker {
            RouteWorker::Paired { source, .. } => Some(*source),
            _ => None,
        }
    }

    pub(crate) fn paired_worker_matches(&self, expected: &AudioPcmWorker) -> bool {
        match &self.inner.worker {
            RouteWorker::Paired { worker, .. } => worker.same_owner(expected),
            _ => false,
        }
    }

    /// Read one native choice label between exact baseline checks. Raw bytes and index stay
    /// uninterpreted; later qualification failure keeps the original item and cause.
    pub fn enumerated_item(&self, index: u32) -> NativeRouteFuture<AudioControlEnumeratedItem> {
        let inner = self.inner.clone();
        NativeRouteFuture::new(async move {
            if index >= inner.binding.info.enumerated_item_count().unwrap_or(0) {
                return Err(NativeRouteError::InvalidItemIndex { index }.into());
            }
            let _guard = RouteGuard::acquire(inner.clone())?;
            check_card(&inner.worker, &inner.card).await?;
            check_info(&inner.worker, &inner.binding).await?;
            let reply = request(
                &inner.worker,
                AudioDeviceRequest::EnumeratedItem {
                    id: *inner.binding.info.id(),
                    index,
                },
            )
            .await?;
            let item = match reply {
                AudioDeviceReply::EnumeratedItem(item) => item,
                _ => return Err(NativeRouteError::UnexpectedReply.into()),
            };
            let qualification = if item.index() != index {
                Err(NativeRouteError::UnexpectedReply)
            } else if item.control_info() != &inner.binding.info {
                Err(NativeRouteError::MetadataChanged)
            } else {
                check_info(&inner.worker, &inner.binding).await
            };
            if let Err(source) = qualification {
                return Err(NativeRouteError::EnumeratedItemQualification {
                    item,
                    source: Box::new(source),
                }
                .into());
            }
            Ok(item)
        })
    }

    pub fn binding(&self) -> &NativeRouteBinding {
        &self.inner.binding
    }

    /// Borrow expected open-descriptor metadata, not a persistent hotplug identity.
    pub fn card(&self) -> &AudioDeviceCard {
        &self.inner.card
    }

    /// Lazily observe the entire vector with surrounding fresh metadata checks.
    pub fn read(&self) -> NativeRouteFuture<NativeRouteObservation> {
        let inner = self.inner.clone();
        NativeRouteFuture::new(async move {
            let _guard = RouteGuard::acquire(inner.clone())?;
            check_card(&inner.worker, &inner.card).await?;
            check_info(&inner.worker, &inner.binding).await?;
            let observation = read_values(&inner.worker, &inner.binding).await?;
            check_info(&inner.worker, &inner.binding).await?;
            Ok(observation)
        })
    }

    /// Lazily select one declared mode, preserving other slots. Two complete reads detect
    /// changes (no atomic native write); a no-op skips the write. PCM sessions are not reopened.
    pub fn select(&self, mode: SoundMode) -> NativeRouteFuture<NativeRouteSelection> {
        let inner = self.inner.clone();
        NativeRouteFuture::new(async move {
            if matches!(
                inner.worker,
                RouteWorker::Paired {
                    access: PairedAccess::ReadOnly,
                    ..
                }
            ) {
                return Err(NativeRouteError::ReadOnlyPairedAttachment { requested: mode }.into());
            }
            let _guard = RouteGuard::acquire(inner.clone())?;
            let binding = &inner.binding;
            let item_index = binding
                .choices
                .iter()
                .find(|choice| choice.mode == mode)
                .ok_or(NativeRouteError::UnmappedMode)?
                .item_index;
            check_card(&inner.worker, &inner.card).await?;
            check_info(&inner.worker, binding).await?;
            let original = read_values(&inner.worker, binding).await?;
            check_info(&inner.worker, binding).await?;
            let mut requested = original.values.clone();
            requested[binding.slot] = item_index;
            let current = read_values(&inner.worker, binding).await?;
            if current.values != original.values {
                return Err(NativeRouteError::ValuesChanged.into());
            }
            check_info(&inner.worker, binding).await?;
            if current.values == requested {
                return Ok(NativeRouteSelection {
                    requested: mode,
                    wrote_control: false,
                    observation: current,
                    matches_requested: true,
                });
            }
            let id = *binding.info.id();
            let outcome = request(
                &inner.worker,
                AudioDeviceRequest::WriteControl {
                    id,
                    values: AudioControlValues::Enumerated(requested.clone()),
                },
            )
            .await;
            let observation = match outcome {
                Ok(AudioDeviceReply::Values(values)) => {
                    observation(binding, values).map_err(|cause| NativeRouteFailure {
                        cause,
                        confirmed: None,
                        indeterminate: Some(id),
                    })?
                }
                Ok(_) => {
                    return Err(NativeRouteFailure {
                        cause: NativeRouteError::UnexpectedReply,
                        confirmed: None,
                        indeterminate: Some(id),
                    });
                }
                Err(cause) => {
                    let uncertain = write_uncertain(&cause);
                    return Err(NativeRouteFailure {
                        cause,
                        confirmed: None,
                        indeterminate: if uncertain { Some(id) } else { None },
                    });
                }
            };
            let selection = NativeRouteSelection {
                requested: mode,
                wrote_control: true,
                matches_requested: observation.values == requested,
                observation,
            };
            if !selection.matches_requested {
                return Err(NativeRouteFailure {
                    cause: NativeRouteError::ReadbackDifferent,
                    confirmed: Some(selection),
                    indeterminate: None,
                });
            }
            if let Err(cause) = check_info(&inner.worker, binding).await {
                return Err(NativeRouteFailure {
                    cause,
                    confirmed: Some(selection),
                    indeterminate: None,
                });
            }
            Ok(selection)
        })
    }
}

async fn request(
    worker: &RouteWorker,
    request: AudioDeviceRequest,
) -> Result<AudioDeviceReply, NativeRouteError> {
    match worker {
        RouteWorker::Standalone(worker) => worker
            .submit(request)
            .map_err(NativeRouteError::Submission)?
            .await
            .map_err(NativeRouteError::Worker),
        RouteWorker::Paired {
            worker,
            source,
            protocol,
            access,
            invalidated,
        } => {
            // This local check is not atomic with worker submission or native IO.
            // Already-dispatched writes retain their original outcome/uncertainty.
            if invalidated.load(Ordering::Acquire) {
                return Err(NativeRouteError::BaselineInvalidated);
            }
            if let AudioDeviceRequest::WriteControl { id, values } = request {
                if *access != PairedAccess::Writable {
                    return Err(NativeRouteError::UnsupportedPairedRequest {
                        request: AudioDeviceRequest::WriteControl { id, values },
                    });
                }
                let reply = worker
                    .submit(AudioPcmWorkerRequest::WriteMixerControl { id, values })
                    .map_err(NativeRouteError::PairedSubmission)?
                    .await
                    .map_err(NativeRouteError::PairedWorker)?;
                return match reply {
                    AudioPcmWorkerReply::MixerControlWritten {
                        id: actual,
                        requested,
                        outcome,
                    } if actual == id => outcome.map(AudioDeviceReply::Values).map_err(|source| {
                        NativeRouteError::PairedControlOperation {
                            request: AudioDeviceRequest::WriteControl {
                                id,
                                values: requested,
                            },
                            source,
                        }
                    }),
                    reply => Err(NativeRouteError::UnexpectedPairedReply(Box::new(reply))),
                };
            }
            let operation = match &request {
                AudioDeviceRequest::CardInfo => AudioPcmWorkerRequest::ControlCardInfo,
                AudioDeviceRequest::ControlInfo(id) => AudioPcmWorkerRequest::ControlInfo(*id),
                AudioDeviceRequest::ReadControl(id) => AudioPcmWorkerRequest::ReadControl(*id),
                AudioDeviceRequest::EnumeratedItem { id, index } => {
                    AudioPcmWorkerRequest::EnumeratedItem {
                        id: *id,
                        index: *index,
                    }
                }
                _ => return Err(NativeRouteError::UnsupportedPairedRequest { request }),
            };
            let reply = worker
                .submit(operation)
                .map_err(NativeRouteError::PairedSubmission)?
                .await
                .map_err(NativeRouteError::PairedWorker)?;
            match (&request, reply) {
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
                ) if *expected == id => outcome
                    .map(AudioDeviceReply::ControlInfo)
                    .map_err(|source| NativeRouteError::PairedControlOperation { request, source }),
                (
                    AudioDeviceRequest::ReadControl(expected),
                    AudioPcmWorkerReply::ControlRead { id, outcome },
                ) if *expected == id => outcome
                    .map(AudioDeviceReply::Values)
                    .map_err(|source| NativeRouteError::PairedControlOperation { request, source }),
                (
                    AudioDeviceRequest::EnumeratedItem {
                        id: expected,
                        index: expected_index,
                    },
                    AudioPcmWorkerReply::EnumeratedItem { id, index, outcome },
                ) if *expected == id && *expected_index == index => outcome
                    .map(AudioDeviceReply::EnumeratedItem)
                    .map_err(|source| NativeRouteError::PairedControlOperation { request, source }),
                (_, reply) => Err(NativeRouteError::UnexpectedPairedReply(Box::new(reply))),
            }
        }
    }
}

fn write_uncertain(error: &NativeRouteError) -> bool {
    match error {
        NativeRouteError::Worker(AudioDeviceWorkerError::Device(
            AudioDeviceError::WriteIndeterminate { .. },
        ))
        | NativeRouteError::Worker(AudioDeviceWorkerError::WorkerPanicked)
        | NativeRouteError::PairedControlOperation {
            source: AudioDeviceError::WriteIndeterminate { .. },
            ..
        }
        | NativeRouteError::UnexpectedPairedReply(_) => true,
        NativeRouteError::PairedWorker(source) => {
            source.control_write_effects_indeterminate()
                || matches!(source, AudioPcmWorkerError::AlreadyTaken)
        }
        _ => false,
    }
}

// Compare cached opening card evidence, not a fresh physical-card query.
async fn check_card(
    worker: &RouteWorker,
    expected: &AudioDeviceCard,
) -> Result<(), NativeRouteError> {
    match request(worker, AudioDeviceRequest::CardInfo).await? {
        AudioDeviceReply::CardInfo { card, .. } if card == *expected => Ok(()),
        AudioDeviceReply::CardInfo { .. } => Err(NativeRouteError::CardChanged),
        _ => Err(NativeRouteError::UnexpectedReply),
    }
}

async fn check_info(
    worker: &RouteWorker,
    binding: &NativeRouteBinding,
) -> Result<(), NativeRouteError> {
    match request(worker, AudioDeviceRequest::ControlInfo(*binding.info.id())).await? {
        AudioDeviceReply::ControlInfo(info) if info == binding.info => Ok(()),
        AudioDeviceReply::ControlInfo(_) => Err(NativeRouteError::MetadataChanged),
        _ => Err(NativeRouteError::UnexpectedReply),
    }
}

fn observation(
    binding: &NativeRouteBinding,
    values: AudioControlValues,
) -> Result<NativeRouteObservation, NativeRouteError> {
    let AudioControlValues::Enumerated(values) = values else {
        return Err(NativeRouteError::UnexpectedReply);
    };
    let count = binding
        .info
        .enumerated_item_count()
        .ok_or(NativeRouteError::InvalidBinding)?;
    if values.len() != binding.info.value_count() || values.iter().any(|value| *value >= count) {
        return Err(NativeRouteError::UnexpectedReply);
    }
    let item_index = values[binding.slot];
    Ok(NativeRouteObservation {
        control: *binding.info.id(),
        values,
        item_index,
        mode: binding.mode(item_index),
    })
}

async fn read_values(
    worker: &RouteWorker,
    binding: &NativeRouteBinding,
) -> Result<NativeRouteObservation, NativeRouteError> {
    match request(worker, AudioDeviceRequest::ReadControl(*binding.info.id())).await? {
        AudioDeviceReply::Values(values) => observation(binding, values),
        _ => Err(NativeRouteError::UnexpectedReply),
    }
}
