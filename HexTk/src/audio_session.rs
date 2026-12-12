//! Module: hex_toolkit::audio_session
//! Purpose: Coordinate explicit PCM setup and native mixer/route controls.
//! Created: 2026-10-05
//! Architecture: Owned PCM workers refine/configure one explicit descriptor and
//! forward lifecycle/sample operations. Bound mixer and route attachments run their
//! own sequential native writes without physical-routing or cross-descriptor atomicity
//! claims; failures keep the original native errors. The ledger submodule versions
//! every polled operation, caches genuine observations and keeps effect histories.
use crate::audio::{ChannelPosition, SoundMode};
use crate::audio_device::{
    AudioControlCurrentChannelMap, AudioControlEnumeratedItem, AudioControlEventSource,
    AudioControlId, AudioControlPcmAssociation, AudioControlValues, AudioDeviceCard,
    AudioDeviceError,
};
use crate::audio_device_worker::{
    AudioDeviceReply, AudioDeviceRequest, AudioDeviceSubmissionError, AudioDeviceWorker,
    AudioDeviceWorkerError,
};
use crate::audio_pcm::{
    AUDIO_PCM_SUBFORMAT_STANDARD, AudioPcmAcceptedConfig, AudioPcmAccess, AudioPcmCapabilities,
    AudioPcmDevice, AudioPcmEndpoint, AudioPcmError, AudioPcmInfo, AudioPcmIntervalParameter,
    AudioPcmMaskParameter, AudioPcmNativeInterval, AudioPcmNativeMask, AudioPcmProtocol,
    AudioPcmRefineRequest, AudioPcmRequest, AudioPcmResumeOutcome, AudioPcmState,
    AudioPcmTimestampClock,
};
use crate::audio_pcm_worker::{
    AudioPcmFuture, AudioPcmRejection, AudioPcmSubmissionError, AudioPcmWorker,
    AudioPcmWorkerCreateError, AudioPcmWorkerDeviceFactoryError, AudioPcmWorkerDevices,
    AudioPcmWorkerError, AudioPcmWorkerReply, AudioPcmWorkerRequest, AudioPcmWorkerStatus,
};
use crate::native_mixer::{
    NativeMixer, NativeMixerApplyReport, NativeMixerBinding, NativeMixerControlRole,
    NativeMixerError, NativeMixerFailure, NativeMixerSnapshot, NativeMixerUpdate,
};
use crate::native_routes::{
    NativeRouteBinding, NativeRouteError, NativeRouteFailure, NativeRouteObservation,
    NativeRouteSelection, NativeRoutes,
};
use std::error::Error;
use std::fmt;
use std::future::Future;
use std::ops::ControlFlow;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};
mod ledger;
use ledger::{Admission, Ledger, MapQualification, Plan, RequestFacts, Store, Terminal};
pub use ledger::{
    AudioSessionEffect, AudioSessionEffectHistory, AudioSessionEffectRecord, AudioSessionObserved,
    AudioSessionOperationReport, AudioSessionOwner, AudioSessionRefusal, AudioSessionRevision,
    AudioSessionSnapshot,
};

/// Recovery workflows run Status, Resume, Prepare and Status at most once each.
pub const MAX_AUDIO_SESSION_RECOVERY_STAGES: usize = 4;

type ReportSlot = Arc<Mutex<Option<AudioSessionOperationReport>>>;

/// Opening-time refinement and paired control owner captured on the worker thread.
#[derive(Default)]
struct SetupCapture {
    refinement: Option<AudioPcmCapabilities>,
    control_source: Option<AudioControlEventSource>,
}

/// Exact setup proposal; construction neither opens nor probes a node.
/// Its refinement query constrains all nine numeric axes of the exact configure path.
#[derive(Debug)]
pub struct AudioSessionProposal {
    endpoint: AudioPcmEndpoint,
    configuration: AudioPcmRequest,
    access: AudioPcmAccess,
    refinement: AudioPcmRefineRequest,
    timestamp_clock: Option<AudioPcmTimestampClock>,
}

impl AudioSessionProposal {
    /// Validate a complete declared sample-slot order with interleaved copied access.
    pub fn new(
        endpoint: AudioPcmEndpoint,
        configuration: AudioPcmRequest,
    ) -> Result<Self, AudioSessionError> {
        Self::new_with_access(endpoint, configuration, AudioPcmAccess::RwInterleaved)
    }

    /// Select copied-frame access for both refinement and configure.
    pub fn new_with_access(
        endpoint: AudioPcmEndpoint,
        configuration: AudioPcmRequest,
        access: AudioPcmAccess,
    ) -> Result<Self, AudioSessionError> {
        configuration.validate().map_err(AudioSessionError::Pcm)?;
        let refinement = exact_refinement(endpoint, &configuration, access)?;
        Ok(Self {
            endpoint,
            configuration,
            access,
            refinement,
            timestamp_clock: None,
        })
    }

    pub const fn access(&self) -> AudioPcmAccess {
        self.access
    }

    /// Opt into this monotonic clock before native configuration; no live mutation.
    pub fn with_timestamps(mut self, clock: AudioPcmTimestampClock) -> Self {
        self.timestamp_clock = Some(clock);
        self
    }

    pub const fn timestamp_clock(&self) -> Option<AudioPcmTimestampClock> {
        self.timestamp_clock
    }

    pub const fn endpoint(&self) -> AudioPcmEndpoint {
        self.endpoint
    }

    /// Borrow the exact supported request; positions are caller declarations only.
    pub const fn configuration(&self) -> &AudioPcmRequest {
        &self.configuration
    }

    /// Read-only native query required before exact configure; submitting it
    /// separately does not confirm this proposal.
    pub const fn refinement_request(&self) -> AudioPcmRefineRequest {
        self.refinement
    }

    /// Lazily open, HW_REFINE and exactly configure one caller-selected descriptor on a
    /// new worker. Unpolled drop has no effects; dispatched setup is never rolled back.
    pub fn open(
        self,
        factory: impl FnOnce() -> Result<AudioPcmDevice, AudioPcmError> + Send + 'static,
    ) -> AudioSessionFuture<AudioSession> {
        AudioSessionFuture::new(async move {
            let captured = Arc::new(Mutex::new(SetupCapture::default()));
            let worker_capture = captured.clone();
            let query = self.refinement;
            let opening = move || {
                let mut device = factory()?;
                capture_setup_refinement(&mut device, query, &worker_capture)?;
                Ok(device)
            };
            let (endpoint, configuration) = (self.endpoint, self.configuration.clone());
            let worker = match self.timestamp_clock {
                Some(clock) => AudioPcmWorker::new_with_access_and_timestamps(
                    endpoint,
                    configuration,
                    self.access,
                    clock,
                    opening,
                ),
                None => {
                    AudioPcmWorker::new_with_access(endpoint, configuration, self.access, opening)
                }
            }
            .map_err(AudioSessionError::PcmWorkerCreate)?;
            self.finish_open(worker, captured).await
        })
    }

    /// Like open, with a paired control descriptor whose card must match before HW_REFINE.
    /// No discovery, prepare/start or map write occurs; matching indices prove no physical card.
    pub fn open_with_controls(
        self,
        factory: impl FnOnce() -> Result<AudioPcmWorkerDevices, AudioPcmWorkerDeviceFactoryError>
        + Send
        + 'static,
    ) -> AudioSessionFuture<AudioSession> {
        AudioSessionFuture::new(async move {
            let captured = Arc::new(Mutex::new(SetupCapture::default()));
            let worker_capture = captured.clone();
            let query = self.refinement;
            let endpoint = self.endpoint;
            let opening = move || {
                let mut devices = factory()?;
                if devices.pcm.info().endpoint != endpoint {
                    return Err(AudioPcmWorkerDeviceFactoryError::Pcm(
                        AudioPcmError::IdentityChanged,
                    ));
                }
                if devices.control.card_info().card_index != endpoint.card_index {
                    return Err(AudioPcmWorkerDeviceFactoryError::Control(
                        AudioDeviceError::ChannelMapAssociationMismatch,
                    ));
                }
                capture_setup_refinement(&mut devices.pcm, query, &worker_capture)
                    .map_err(AudioPcmWorkerDeviceFactoryError::Pcm)?;
                lock(&worker_capture).control_source = Some(devices.control.event_source());
                Ok(devices)
            };
            let configuration = self.configuration.clone();
            let worker = match self.timestamp_clock {
                Some(clock) => AudioPcmWorker::new_with_controls_access_and_timestamps(
                    endpoint,
                    configuration,
                    self.access,
                    clock,
                    opening,
                ),
                None => AudioPcmWorker::new_with_controls_and_access(
                    endpoint,
                    configuration,
                    self.access,
                    opening,
                ),
            }
            .map_err(AudioSessionError::PcmWorkerCreate)?;
            self.finish_open(worker, captured).await
        })
    }

    async fn finish_open(
        self,
        worker: AudioPcmWorker,
        captured: Arc<Mutex<SetupCapture>>,
    ) -> Result<AudioSession, AudioSessionError> {
        let reply = worker
            .submit(AudioPcmWorkerRequest::Info)
            .map_err(AudioSessionError::PcmSubmission)?
            .await
            .map_err(AudioSessionError::PcmWorker)?;
        let AudioPcmWorkerReply::Info {
            info,
            protocol,
            config,
            ..
        } = reply
        else {
            return Err(AudioSessionError::UnexpectedReply);
        };
        let (capabilities, control_source) = {
            let mut captured = lock(&captured);
            (
                captured
                    .refinement
                    .take()
                    .ok_or(AudioSessionError::MissingRefinement)?,
                captured.control_source,
            )
        };
        if info.endpoint != self.endpoint
            || capabilities.request != self.refinement
            || capabilities.subdevice != info.subdevice
            || capabilities.protocol != protocol
            || !configuration_matches(&self.configuration, self.access, &config)
            || config.timestamp_clock != self.timestamp_clock
        {
            return Err(AudioSessionError::SetupChanged);
        }
        let configuration = AudioSessionConfiguration {
            requested: self.configuration,
            requested_access: self.access,
            info,
            protocol,
            refinement: capabilities,
            accepted: config,
            control_source,
        };
        Ok(AudioSession {
            inner: Arc::new(SessionInner {
                worker,
                configuration,
                mixer: Mutex::new(None),
                routes: Mutex::new(None),
                ledger: Ledger::new(),
            }),
        })
    }
}

fn capture_setup_refinement(
    device: &mut AudioPcmDevice,
    query: AudioPcmRefineRequest,
    captured: &Mutex<SetupCapture>,
) -> Result<(), AudioPcmError> {
    if device.info().endpoint != query.endpoint {
        return Err(AudioPcmError::IdentityChanged);
    }
    let capabilities = device.refine_capabilities(query)?;
    lock(captured).refinement = Some(capabilities);
    Ok(())
}

/// Native setup evidence from the owned descriptor's worker at opening time.
/// These are configuration-time observations, not live hotplug guarantees.
#[derive(Debug)]
pub struct AudioSessionConfiguration {
    requested: AudioPcmRequest,
    requested_access: AudioPcmAccess,
    info: AudioPcmInfo,
    protocol: AudioPcmProtocol,
    refinement: AudioPcmCapabilities,
    accepted: AudioPcmAcceptedConfig,
    control_source: Option<AudioControlEventSource>,
}

impl AudioSessionConfiguration {
    pub const fn requested(&self) -> &AudioPcmRequest {
        &self.requested
    }

    pub const fn requested_access(&self) -> AudioPcmAccess {
        self.requested_access
    }

    pub const fn info(&self) -> &AudioPcmInfo {
        &self.info
    }

    pub const fn protocol(&self) -> AudioPcmProtocol {
        self.protocol
    }

    /// Conditional HW_REFINE result for the exact query, not a supported-combinations list.
    pub const fn refinement(&self) -> &AudioPcmCapabilities {
        &self.refinement
    }

    pub const fn accepted(&self) -> &AudioPcmAcceptedConfig {
        &self.accepted
    }

    /// Paired descriptor owner and opening card token, or None for PCM-only sessions.
    pub const fn control_event_source(&self) -> Option<AudioControlEventSource> {
        self.control_source
    }
}

/// A failed PCM forwarding step; every variant except AlreadyTaken retains the original
/// request storage (a dispatched capture buffer may be modified).
#[derive(Debug)]
pub enum AudioSessionPcmFailure {
    Preflight {
        request: AudioPcmWorkerRequest,
        reason: AudioPcmRejection,
    },
    CancelledBeforeAdmission {
        request: AudioPcmWorkerRequest,
    },
    /// Live admission rejected the request; no driver operation dispatched.
    Submission(AudioPcmSubmissionError),
    /// Original worker error with request buffers and dispatch/uncertainty metadata.
    Worker(AudioPcmWorkerError),
    AlreadyTaken,
}

impl AudioSessionPcmFailure {
    pub fn into_request(self) -> Option<AudioPcmWorkerRequest> {
        match self {
            Self::Preflight { request, .. } | Self::CancelledBeforeAdmission { request } => {
                Some(request)
            }
            Self::Submission(source) => Some(source.into_parts().0),
            Self::Worker(source) => source.into_request(),
            Self::AlreadyTaken => None,
        }
    }
}

impl fmt::Display for AudioSessionPcmFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Preflight { reason, .. } => {
                write!(formatter, "PCM session preflight rejected: {reason:?}")
            }
            Self::CancelledBeforeAdmission { .. } => {
                formatter.write_str("PCM session request cancelled before admission")
            }
            Self::Submission(source) => write!(
                formatter,
                "PCM session admission rejected: {:?}",
                source.reason()
            ),
            Self::Worker(source) => write!(formatter, "PCM session worker failed: {source}"),
            Self::AlreadyTaken => formatter.write_str("PCM session result already transferred"),
        }
    }
}

impl Error for AudioSessionPcmFailure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Worker(source) => Some(source),
            _ => None,
        }
    }
}

/// Local validation, setup or native coordination error.
/// Native variants keep original failures without claiming setup rollback.
#[derive(Debug)]
pub enum AudioSessionError {
    InvalidProposal,
    /// Factory/refinement/setup results do not identify the same setup.
    SetupChanged,
    MissingRefinement,
    MixerNotBound,
    RoutesNotBound,
    InvalidRouteBinding,
    /// Card index or named bindings disagree with this session or its declared slots.
    InvalidMixerBinding,
    InvalidMixerUpdates,
    ChannelMapChanged,
    UnexpectedReply,
    AlreadyTaken,
    /// The session guard refused before admission; nothing was submitted.
    Refused(AudioSessionRefusal),
    Pcm(AudioPcmError),
    PcmWorkerCreate(AudioPcmWorkerCreateError),
    PcmSubmission(AudioPcmSubmissionError),
    PcmWorker(AudioPcmWorkerError),
    ControlSubmission(AudioDeviceSubmissionError),
    ControlWorker(AudioDeviceWorkerError),
    Mixer(NativeMixerFailure),
    Route(NativeRouteFailure),
}

impl fmt::Display for AudioSessionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pcm(source) => write!(formatter, "audio session PCM validation failed: {source}"),
            Self::PcmWorkerCreate(source) => {
                write!(formatter, "audio session worker creation failed: {source}")
            }
            Self::PcmSubmission(source) => write!(
                formatter,
                "audio session PCM admission failed: {:?}",
                source.reason()
            ),
            Self::PcmWorker(source) => {
                write!(formatter, "audio session PCM worker failed: {source}")
            }
            Self::ControlSubmission(source) => write!(
                formatter,
                "audio session control admission failed: {:?}",
                source.reason()
            ),
            Self::ControlWorker(source) => write!(
                formatter,
                "audio session control observation failed: {source}"
            ),
            Self::Mixer(source) => {
                write!(formatter, "audio session mixer operation failed: {source}")
            }
            Self::Route(source) => {
                write!(formatter, "audio session route operation failed: {source}")
            }
            other => write!(formatter, "audio session error: {other:?}"),
        }
    }
}

impl Error for AudioSessionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Pcm(source) => Some(source),
            Self::PcmWorkerCreate(source) => Some(source),
            Self::PcmWorker(source) => Some(source),
            Self::ControlWorker(source) => Some(source),
            Self::Mixer(source) => Some(source),
            Self::Route(source) => Some(source),
            _ => None,
        }
    }
}

/// Owned lazy control-side future with once-only terminal transfer. Drop cancels
/// the queued worker request and later stages; dispatched work is never reversed.
pub struct AudioSessionFuture<T> {
    operation: Option<Pin<Box<dyn Future<Output = Result<T, AudioSessionError>> + Send>>>,
    report: ReportSlot,
}

impl<T> AudioSessionFuture<T> {
    fn new(operation: impl Future<Output = Result<T, AudioSessionError>> + Send + 'static) -> Self {
        Self::with_report(ReportSlot::default(), operation)
    }

    fn with_report(
        report: ReportSlot,
        operation: impl Future<Output = Result<T, AudioSessionError>> + Send + 'static,
    ) -> Self {
        Self {
            operation: Some(Box::pin(operation)),
            report,
        }
    }

    /// Ledger bookkeeping of a finished session-bound operation; None while running, for
    /// opening futures and for the separate-descriptor map observation.
    pub fn report(&self) -> Option<AudioSessionOperationReport> {
        lock(&self.report).clone()
    }
}

/// One admitted bound mixer, route or attachment operation; dropping it before finish ends
/// the admission as dropped, so dispatched writes leave a Lost effect.
struct TrackedOperation {
    inner: Arc<SessionInner>,
    admission: Option<Admission>,
    report: ReportSlot,
}

impl TrackedOperation {
    fn admit(
        inner: &Arc<SessionInner>,
        plan: Plan,
        report: &ReportSlot,
    ) -> Result<Self, AudioSessionError> {
        let mut ledger = inner.ledger.lock();
        if let Err(refusal) = ledger.check(plan, None) {
            *lock(report) = Some(ledger.refusal_report(refusal, inner.routes_tainted()));
            return Err(AudioSessionError::Refused(refusal));
        }
        Ok(Self {
            inner: inner.clone(),
            admission: Some(ledger.admit(plan, None)),
            report: report.clone(),
        })
    }

    fn finish(mut self, terminal: Terminal) {
        if let Some(admission) = self.admission.take() {
            self.end(admission, terminal);
        }
    }

    fn end(&self, admission: Admission, terminal: Terminal) {
        let mut ledger = self.inner.ledger.lock();
        let report = ledger.finish(admission, terminal, self.inner.routes_tainted());
        *lock(&self.report) = Some(report);
    }
}

impl Drop for TrackedOperation {
    fn drop(&mut self) {
        if let Some(admission) = self.admission.take() {
            self.end(admission, Terminal::Dropped);
        }
    }
}

/// Record a local refusal before admission at one terminal revision and return its error.
fn refuse<T>(
    inner: &SessionInner,
    report: &ReportSlot,
    error: AudioSessionError,
) -> Result<T, AudioSessionError> {
    let mut ledger = inner.ledger.lock();
    *lock(report) = Some(ledger.refused(Plan::ReadOnly, inner.routes_tainted()));
    Err(error)
}

impl<T> Future for AudioSessionFuture<T> {
    type Output = Result<T, AudioSessionError>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let Some(operation) = this.operation.as_mut() else {
            return Poll::Ready(Err(AudioSessionError::AlreadyTaken));
        };
        let result = operation.as_mut().poll(context);
        if result.is_ready() {
            this.operation = None;
        }
        result
    }
}

enum PcmFutureState {
    Unsubmitted {
        inner: Arc<SessionInner>,
        request: AudioPcmWorkerRequest,
        expected: Option<AudioSessionRevision>,
    },
    /// The admission is kept so completion, failure or drop ends it at one terminal revision.
    Submitted {
        inner: Arc<SessionInner>,
        active: AudioPcmFuture,
        facts: RequestFacts,
        admission: Admission,
    },
    Cancelled(AudioPcmWorkerRequest),
}

/// Owned lazy PCM forwarding future: the first poll runs the session guard and worker
/// preflight, then submits; the original reply/error and sample storage transfer once.
pub struct AudioSessionPcmFuture {
    state: Option<PcmFutureState>,
    report: Option<AudioSessionOperationReport>,
}

impl AudioSessionPcmFuture {
    /// Cancel an unpolled request or ask the worker to remove a queued one; poll to
    /// recover the request. Running or completed native work returns false.
    pub fn cancel(&mut self) -> bool {
        match &self.state {
            Some(PcmFutureState::Unsubmitted { .. }) => {
                let Some(PcmFutureState::Unsubmitted { request, .. }) = self.state.take() else {
                    unreachable!("state checked above");
                };
                self.state = Some(PcmFutureState::Cancelled(request));
                true
            }
            Some(PcmFutureState::Submitted { active, .. }) => active.cancel(),
            _ => false,
        }
    }

    /// Terminal ledger bookkeeping captured with the result; None before completion and
    /// for a cancellation that happened before the first poll.
    pub fn report(&self) -> Option<&AudioSessionOperationReport> {
        self.report.as_ref()
    }

    /// Guard, preflight, admit and submit under the ledger guard so revision order is the
    /// worker FIFO order; refusals end with their report and the intact request.
    fn submit(
        &mut self,
        inner: Arc<SessionInner>,
        request: AudioPcmWorkerRequest,
        expected: Option<AudioSessionRevision>,
    ) -> Result<(Arc<SessionInner>, AudioPcmFuture, RequestFacts, Admission), AudioSessionPcmFailure>
    {
        let facts = RequestFacts::of(&request);
        let mut ledger = inner.ledger.lock();
        let tainted = inner.routes_tainted();
        if let Err(refusal) = ledger.check(facts.plan, expected) {
            self.report = Some(ledger.refusal_report(refusal, tainted));
            return Err(AudioSessionPcmFailure::CancelledBeforeAdmission { request });
        }
        if let Err(reason) = inner.worker.validate_request(&request) {
            self.report = Some(ledger.refused(facts.plan, tainted));
            return Err(AudioSessionPcmFailure::Preflight { request, reason });
        }
        let admission = ledger.admit(facts.plan, Some(facts.discriminant));
        match inner.worker.submit(request) {
            Ok(active) => {
                drop(ledger);
                Ok((inner, active, facts, admission))
            }
            Err(source) => {
                self.report = Some(ledger.finish(admission, Terminal::NotDispatched, tainted));
                Err(AudioSessionPcmFailure::Submission(source))
            }
        }
    }
}

impl Future for AudioSessionPcmFuture {
    type Output = Result<AudioPcmWorkerReply, AudioSessionPcmFailure>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let (inner, mut active, facts, admission) = match this.state.take() {
            None => return Poll::Ready(Err(AudioSessionPcmFailure::AlreadyTaken)),
            Some(PcmFutureState::Cancelled(request)) => {
                return Poll::Ready(Err(AudioSessionPcmFailure::CancelledBeforeAdmission {
                    request,
                }));
            }
            Some(PcmFutureState::Submitted {
                inner,
                active,
                facts,
                admission,
            }) => (inner, active, facts, admission),
            Some(PcmFutureState::Unsubmitted {
                inner,
                request,
                expected,
            }) => match this.submit(inner, request, expected) {
                Ok(submitted) => submitted,
                Err(failure) => return Poll::Ready(Err(failure)),
            },
        };
        let result = match Pin::new(&mut active).poll(context) {
            Poll::Pending => {
                this.state = Some(PcmFutureState::Submitted {
                    inner,
                    active,
                    facts,
                    admission,
                });
                return Poll::Pending;
            }
            Poll::Ready(result) => result,
        };
        let terminal = match &result {
            Ok(reply) => {
                if let (Some(expected), AudioPcmWorkerReply::EventsRead { limit, outcome }) =
                    (facts.events_limit(), reply)
                {
                    let routes = lock(&inner.routes).clone();
                    if let Some(routes) = routes.filter(|_| *limit == expected) {
                        let _ = routes.observe_control_events(outcome);
                    }
                }
                ledger::reply_terminal(facts, reply, inner.map_qualification())
            }
            Err(source) => ledger::worker_error_terminal(facts.plan, source),
        };
        let mut ledger = inner.ledger.lock();
        this.report = Some(ledger.finish(admission, terminal, inner.routes_tainted()));
        Poll::Ready(result.map_err(AudioSessionPcmFailure::Worker))
    }
}

impl Drop for AudioSessionPcmFuture {
    /// A queued request the worker removes is proven unexecuted; anything else is dropped
    /// with possible dispatch.
    fn drop(&mut self) {
        let Some(PcmFutureState::Submitted {
            inner,
            active,
            admission,
            ..
        }) = self.state.take()
        else {
            return;
        };
        let terminal = if active.cancel() {
            Terminal::NotDispatched
        } else {
            Terminal::Dropped
        };
        drop(active);
        let mut ledger = inner.ledger.lock();
        let _ = ledger.finish(admission, terminal, inner.routes_tainted());
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AudioSessionRecoveryWouldBlock {
    #[default]
    ReturnRetryRequired,
    PrepareIfAuthorized,
}

/// Opt-in to one resume attempt and, separately, prepare/data discard. EAGAIN never
/// sleeps or retries; it may prepare only when discard is authorized.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AudioSessionRecoveryPolicy {
    pub allow_prepare_discard: bool,
    pub would_block: AudioSessionRecoveryWouldBlock,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioSessionRecoveryStage {
    InitialStatus,
    Resume,
    Prepare,
    VerificationStatus,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioSessionRecoveryOutcome {
    NoRecoverableFaultObserved(AudioPcmState),
    ResumeAcknowledged,
    Prepared,
    RetryRequired,
    PrepareNotAuthorized,
    StateChanged(AudioPcmState),
    Interrupted,
    Unsupported,
    Disconnected,
    UnexpectedReply,
    Cancelled,
    /// Another session operation ended between two stages; the later stage was not admitted.
    Stale,
}

/// One recovery stage: the original reply or failure and its ledger report.
#[derive(Debug)]
pub struct AudioSessionRecoveryStageRecord {
    pub stage: AudioSessionRecoveryStage,
    pub result: Result<AudioPcmWorkerReply, AudioSessionPcmFailure>,
    pub report: Option<AudioSessionOperationReport>,
}

/// Bounded recovery history: at most MAX_AUDIO_SESSION_RECOVERY_STAGES records, the policy, the
/// outcome (None after a failed stage), sticky uncertainty and the final ledger snapshot.
#[derive(Debug)]
pub struct AudioSessionRecoveryReport {
    pub policy: AudioSessionRecoveryPolicy,
    pub stages: Vec<AudioSessionRecoveryStageRecord>,
    pub outcome: Option<AudioSessionRecoveryOutcome>,
    pub uncertain: bool,
    pub final_snapshot: AudioSessionSnapshot,
}

/// Shared recovery state machine. Every stage after the initial Status is admitted only at
/// the terminal revision of the stage before it, and every stage must run exclusively.
struct RecoveryRun {
    session: AudioSession,
    policy: AudioSessionRecoveryPolicy,
    stage: AudioSessionRecoveryStage,
    active: AudioSessionPcmFuture,
    cancel_requested: bool,
    stages: Vec<AudioSessionRecoveryStageRecord>,
    finished: bool,
}

impl RecoveryRun {
    fn new(session: &AudioSession, policy: AudioSessionRecoveryPolicy) -> Self {
        let stage = AudioSessionRecoveryStage::InitialStatus;
        Self {
            session: session.clone(),
            policy,
            stage,
            active: session.pcm_operation(recovery_request(stage)),
            cancel_requested: false,
            stages: Vec::with_capacity(MAX_AUDIO_SESSION_RECOVERY_STAGES),
            finished: false,
        }
    }

    fn cancel(&mut self) -> bool {
        if self.cancel_requested {
            return false;
        }
        self.cancel_requested = true;
        let _ = self.active.cancel();
        true
    }

    fn poll_report(&mut self, context: &mut Context<'_>) -> Poll<AudioSessionRecoveryReport> {
        if self.finished {
            return Poll::Ready(self.finish(None, None));
        }
        loop {
            let result = match Pin::new(&mut self.active).poll(context) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(result) => result,
            };
            let report = self.active.report().cloned();
            if report.as_ref().is_some_and(|report| {
                matches!(
                    report.refusal,
                    Some(AudioSessionRefusal::StaleRevision { .. })
                )
            }) {
                let stale = Some(AudioSessionRecoveryOutcome::Stale);
                return Poll::Ready(self.finish(stale, report));
            }
            let step = match &result {
                Err(_) => None,
                Ok(_) if self.cancel_requested => {
                    Some(ControlFlow::Break(AudioSessionRecoveryOutcome::Cancelled))
                }
                Ok(_) if !report.as_ref().is_some_and(stage_was_exclusive) => {
                    Some(ControlFlow::Break(AudioSessionRecoveryOutcome::Stale))
                }
                Ok(reply) if self.stages.len() + 1 < MAX_AUDIO_SESSION_RECOVERY_STAGES => {
                    Some(recovery_step(self.policy, self.stage, reply))
                }
                Ok(reply) => Some(match recovery_step(self.policy, self.stage, reply) {
                    ControlFlow::Continue(_) => {
                        ControlFlow::Break(AudioSessionRecoveryOutcome::UnexpectedReply)
                    }
                    other => other,
                }),
            };
            let terminal = report.as_ref().map(|report| report.terminal);
            self.stages.push(AudioSessionRecoveryStageRecord {
                stage: self.stage,
                result,
                report,
            });
            match step {
                None => return Poll::Ready(self.finish(None, None)),
                Some(ControlFlow::Break(outcome)) => {
                    return Poll::Ready(self.finish(Some(outcome), None));
                }
                Some(ControlFlow::Continue(stage)) => {
                    self.stage = stage;
                    let request = recovery_request(stage);
                    self.active = match terminal {
                        Some(revision) => self.session.pcm_operation_if_current(request, revision),
                        None => self.session.pcm_operation(request),
                    };
                }
            }
        }
    }

    fn finish(
        &mut self,
        outcome: Option<AudioSessionRecoveryOutcome>,
        refusal: Option<AudioSessionOperationReport>,
    ) -> AudioSessionRecoveryReport {
        self.finished = true;
        let stages = std::mem::take(&mut self.stages);
        let uncertain = stages.iter().any(|record| {
            record
                .report
                .as_ref()
                .and_then(|report| report.effect)
                .is_some_and(AudioSessionEffect::is_uncertain)
        });
        let final_snapshot = refusal
            .or_else(|| stages.last().and_then(|record| record.report.clone()))
            .map_or_else(|| self.session.snapshot(), |report| report.snapshot);
        AudioSessionRecoveryReport {
            policy: self.policy,
            stages,
            outcome,
            uncertain,
            final_snapshot,
        }
    }
}

/// A stage qualifies only when no other session operation was admitted or ended while it ran.
fn stage_was_exclusive(report: &AudioSessionOperationReport) -> bool {
    report
        .pending
        .map(AudioSessionRevision::get)
        .and_then(|pending| pending.checked_add(1))
        == Some(report.terminal.get())
}

/// Lazy Status/Resume/Prepare/Status sequence; no Start request is ever submitted and no
/// samples are replayed. A failed stage returns its original PCM failure.
pub struct AudioSessionRecoveryFuture {
    run: RecoveryRun,
}

impl AudioSessionRecoveryFuture {
    /// Latch a stop intent once; the current child's result is still collected and
    /// no later stage starts. True does not prove child cancellation.
    pub fn cancel(&mut self) -> bool {
        self.run.cancel()
    }
}

impl Future for AudioSessionRecoveryFuture {
    type Output = Result<AudioSessionRecoveryOutcome, AudioSessionPcmFailure>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let report = match self.get_mut().run.poll_report(context) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(report) => report,
        };
        Poll::Ready(match report.outcome {
            Some(outcome) => Ok(outcome),
            None => Err(report
                .stages
                .into_iter()
                .last()
                .and_then(|record| record.result.err())
                .unwrap_or(AudioSessionPcmFailure::AlreadyTaken)),
        })
    }
}

/// The same recovery returning its whole bounded stage history once; later polls return an
/// empty history without an outcome.
pub struct AudioSessionRecoveryHistoryFuture {
    run: RecoveryRun,
}

impl AudioSessionRecoveryHistoryFuture {
    /// Latch a stop intent exactly like AudioSessionRecoveryFuture::cancel.
    pub fn cancel(&mut self) -> bool {
        self.run.cancel()
    }
}

impl Future for AudioSessionRecoveryHistoryFuture {
    type Output = AudioSessionRecoveryReport;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        self.get_mut().run.poll_report(context)
    }
}

fn recovery_request(stage: AudioSessionRecoveryStage) -> AudioPcmWorkerRequest {
    match stage {
        AudioSessionRecoveryStage::InitialStatus
        | AudioSessionRecoveryStage::VerificationStatus => AudioPcmWorkerRequest::Status,
        AudioSessionRecoveryStage::Resume => AudioPcmWorkerRequest::Resume,
        AudioSessionRecoveryStage::Prepare => AudioPcmWorkerRequest::Prepare,
    }
}

fn recovery_prepare(
    policy: AudioSessionRecoveryPolicy,
    state: AudioPcmState,
) -> ControlFlow<AudioSessionRecoveryOutcome, AudioSessionRecoveryStage> {
    match state {
        AudioPcmState::Xrun | AudioPcmState::Suspended if policy.allow_prepare_discard => {
            ControlFlow::Continue(AudioSessionRecoveryStage::Prepare)
        }
        AudioPcmState::Xrun | AudioPcmState::Suspended => {
            ControlFlow::Break(AudioSessionRecoveryOutcome::PrepareNotAuthorized)
        }
        AudioPcmState::Disconnected => {
            ControlFlow::Break(AudioSessionRecoveryOutcome::Disconnected)
        }
        state => ControlFlow::Break(AudioSessionRecoveryOutcome::StateChanged(state)),
    }
}

/// Return either the next recovery stage or the terminal outcome for one stage's reply.
fn recovery_step(
    policy: AudioSessionRecoveryPolicy,
    stage: AudioSessionRecoveryStage,
    reply: &AudioPcmWorkerReply,
) -> ControlFlow<AudioSessionRecoveryOutcome, AudioSessionRecoveryStage> {
    use AudioSessionRecoveryOutcome as Outcome;
    use AudioSessionRecoveryStage as Stage;
    use ControlFlow::{Break, Continue};
    match (stage, reply) {
        (Stage::InitialStatus, AudioPcmWorkerReply::StatusObserved(status)) => match status.state {
            AudioPcmState::Xrun => recovery_prepare(policy, status.state),
            AudioPcmState::Suspended => Continue(Stage::Resume),
            AudioPcmState::Disconnected => Break(Outcome::Disconnected),
            AudioPcmState::Unknown(_) => Break(Outcome::StateChanged(status.state)),
            state => Break(Outcome::NoRecoverableFaultObserved(state)),
        },
        // Resume runs only after a Suspended status; NotSuspended re-reads the changed state.
        (Stage::Resume, AudioPcmWorkerReply::ResumeObserved(resume)) => match resume {
            AudioPcmResumeOutcome::Resumed => Break(Outcome::ResumeAcknowledged),
            AudioPcmResumeOutcome::WouldBlock
                if policy.would_block == AudioSessionRecoveryWouldBlock::ReturnRetryRequired =>
            {
                Break(Outcome::RetryRequired)
            }
            AudioPcmResumeOutcome::WouldBlock => recovery_prepare(policy, AudioPcmState::Suspended),
            AudioPcmResumeOutcome::Unsupported if policy.allow_prepare_discard => {
                Continue(Stage::Prepare)
            }
            AudioPcmResumeOutcome::Unsupported => Break(Outcome::Unsupported),
            AudioPcmResumeOutcome::Interrupted => Break(Outcome::Interrupted),
            AudioPcmResumeOutcome::NotSuspended => Continue(Stage::VerificationStatus),
            AudioPcmResumeOutcome::Disconnected => Break(Outcome::Disconnected),
        },
        (Stage::Prepare, AudioPcmWorkerReply::Prepared) => Continue(Stage::VerificationStatus),
        (Stage::VerificationStatus, AudioPcmWorkerReply::StatusObserved(status)) => {
            Break(if status.state == AudioPcmState::Prepared {
                Outcome::Prepared
            } else {
                Outcome::StateChanged(status.state)
            })
        }
        _ => Break(Outcome::UnexpectedReply),
    }
}

/// Lock order: the ledger guard may be held while reading the routes slot, never the reverse.
struct SessionInner {
    worker: AudioPcmWorker,
    configuration: AudioSessionConfiguration,
    mixer: Mutex<Option<NativeMixer>>,
    routes: Mutex<Option<NativeRoutes>>,
    ledger: Ledger,
}

impl SessionInner {
    fn routes_tainted(&self) -> bool {
        lock(&self.routes)
            .as_ref()
            .is_some_and(NativeRoutes::is_baseline_invalidated)
    }

    fn map_qualification(&self) -> MapQualification<'_> {
        MapQualification {
            info: &self.configuration.info,
            accepted: &self.configuration.accepted,
            source: self.configuration.control_source,
        }
    }

    /// Replace a bound attachment slot and clear its cached observation at one terminal revision.
    fn replace_attachment(
        &self,
        store: Store,
        install: impl FnOnce(),
    ) -> Result<(), AudioSessionError> {
        let mut ledger = self.ledger.lock();
        ledger
            .check(Plan::ReadOnly, None)
            .map_err(AudioSessionError::Refused)?;
        install();
        let tainted = self.routes_tainted();
        ledger
            .replace(store, tainted)
            .map_err(AudioSessionError::Refused)
    }
}

/// Shared coordination of one configured PCM worker; clones share the worker and the bound
/// mixer/route attachments. The worker serializes native requests in submission order.
#[derive(Clone)]
pub struct AudioSession {
    inner: Arc<SessionInner>,
}

impl fmt::Debug for AudioSession {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AudioSession")
            .field("configuration", &self.inner.configuration)
            .finish_non_exhaustive()
    }
}

impl AudioSession {
    /// Retire this worker's admissions; queued requests cancel, dispatched calls finish.
    pub fn request_shutdown(&self) {
        self.inner.worker.request_shutdown();
    }

    /// Local queue/admission state only; no hardware query or wait occurs.
    pub fn worker_status(&self) -> AudioPcmWorkerStatus {
        self.inner.worker.status()
    }

    pub fn configuration(&self) -> &AudioSessionConfiguration {
        &self.inner.configuration
    }

    /// Unchanged caller-declared PCM sample-slot order, without driver route proof.
    pub fn declared_positions(&self) -> &[ChannelPosition] {
        &self.inner.configuration.accepted.positions
    }

    pub fn is_same_session(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    pub fn mixer_bound(&self) -> bool {
        lock(&self.inner.mixer).is_some()
    }

    pub fn routes_bound(&self) -> bool {
        lock(&self.inner.routes).is_some()
    }

    pub fn routes_baseline_invalidated(&self) -> bool {
        self.inner.routes_tainted()
    }

    /// Nonreused local owner shared by every clone of this opened session.
    pub fn owner(&self) -> AudioSessionOwner {
        self.inner.ledger.owner()
    }

    pub fn revision(&self) -> AudioSessionRevision {
        self.inner.ledger.lock().revision()
    }

    /// Consistent ledger copy taken under the shared guard; no native request occurs.
    pub fn snapshot(&self) -> AudioSessionSnapshot {
        let ledger = self.inner.ledger.lock();
        ledger.snapshot(self.inner.routes_tainted())
    }

    /// Bind a caller-created mixer naming this card and only declared positions, without
    /// native IO; it replaces any earlier mixer and its cached snapshot.
    pub fn bind_mixer(&self, mixer: &NativeMixer) -> Result<(), AudioSessionError> {
        let inner = &self.inner;
        let configuration = &inner.configuration;
        if mixer.paired_source().is_some_and(|source| {
            configuration.control_source != Some(source)
                || !mixer.paired_worker_matches(&inner.worker)
        }) || mixer.card().card_index != configuration.info.endpoint.card_index
            || mixer.bindings().is_empty()
            || mixer
                .bindings()
                .iter()
                .any(|binding| !binding.supports_positions(&configuration.accepted.positions))
        {
            return Err(AudioSessionError::InvalidMixerBinding);
        }
        inner.replace_attachment(Store::ReplaceMixer, || {
            *lock(&inner.mixer) = Some(mixer.clone());
        })
    }

    /// Lazily attach mixer bindings through this session's paired worker and bind them; writable
    /// opts into later explicit apply_mixer writes. Success replaces the cached snapshot.
    pub fn attach_paired_mixer(
        &self,
        card: AudioDeviceCard,
        bindings: Vec<NativeMixerBinding>,
        writable: bool,
    ) -> AudioSessionFuture<()> {
        let inner = self.inner.clone();
        let report = ReportSlot::default();
        let slot = report.clone();
        AudioSessionFuture::with_report(report, async move {
            let configuration = &inner.configuration;
            let Some(source) = configuration.control_source else {
                return refuse(&inner, &slot, AudioSessionError::InvalidMixerBinding);
            };
            if bindings.is_empty()
                || card.card_index != configuration.info.endpoint.card_index
                || bindings.iter().any(|binding| {
                    !source.owns(binding.control_info().id())
                        || !binding.supports_positions(&configuration.accepted.positions)
                })
            {
                return refuse(&inner, &slot, AudioSessionError::InvalidMixerBinding);
            }
            let tracked = TrackedOperation::admit(&inner, Plan::ReadOnly, &slot)?;
            let attachment = if writable {
                NativeMixer::attach_paired_writable(inner.worker.clone(), source, card, bindings)
            } else {
                NativeMixer::attach_paired(inner.worker.clone(), source, card, bindings)
            };
            let mixer = match attachment.await {
                Ok(mixer) => mixer,
                Err(failure) => {
                    tracked.finish(completed(None, Store::Nothing));
                    return Err(AudioSessionError::Mixer(failure));
                }
            };
            *lock(&inner.mixer) = Some(mixer);
            tracked.finish(completed(None, Store::ReplaceMixer));
            Ok(())
        })
    }

    /// Bind routes whose paired worker, source and opening card qualify this session.
    pub fn bind_routes(&self, routes: &NativeRoutes) -> Result<(), AudioSessionError> {
        let inner = &self.inner;
        let source = inner
            .configuration
            .control_source
            .ok_or(AudioSessionError::InvalidRouteBinding)?;
        if routes.card().card_index != inner.configuration.info.endpoint.card_index
            || routes.paired_source() != Some(source)
            || !routes.paired_worker_matches(&inner.worker)
            || !source.owns(routes.binding().control_info().id())
        {
            return Err(AudioSessionError::InvalidRouteBinding);
        }
        inner.replace_attachment(Store::ReplaceRoutes, || {
            *lock(&inner.routes) = Some(routes.clone());
        })
    }

    /// Lazily create and bind routes on this paired descriptor; attachment reads no selected
    /// value and infers no mode. Writable opts into later explicit selection.
    pub fn attach_paired_routes(
        &self,
        card: AudioDeviceCard,
        binding: NativeRouteBinding,
        writable: bool,
    ) -> AudioSessionFuture<()> {
        let inner = self.inner.clone();
        let report = ReportSlot::default();
        let slot = report.clone();
        AudioSessionFuture::with_report(report, async move {
            let Some(source) = inner.configuration.control_source else {
                return refuse(&inner, &slot, AudioSessionError::InvalidRouteBinding);
            };
            if card.card_index != inner.configuration.info.endpoint.card_index
                || !source.owns(binding.control_info().id())
            {
                return refuse(&inner, &slot, AudioSessionError::InvalidRouteBinding);
            }
            let tracked = TrackedOperation::admit(&inner, Plan::ReadOnly, &slot)?;
            let operation = if writable {
                NativeRoutes::attach_paired_writable(inner.worker.clone(), source, card, binding)
            } else {
                NativeRoutes::attach_paired(inner.worker.clone(), source, card, binding)
            };
            let routes = match operation.await {
                Ok(routes) => routes,
                Err(failure) => {
                    tracked.finish(completed(None, Store::Nothing));
                    return Err(AudioSessionError::Route(failure));
                }
            };
            *lock(&inner.routes) = Some(routes);
            tracked.finish(completed(None, Store::ReplaceRoutes));
            Ok(())
        })
    }

    fn bound_routes(&self) -> Result<NativeRoutes, AudioSessionError> {
        lock(&self.inner.routes)
            .clone()
            .ok_or(AudioSessionError::RoutesNotBound)
    }

    fn bound_mixer(&self) -> Result<NativeMixer, AudioSessionError> {
        lock(&self.inner.mixer)
            .clone()
            .ok_or(AudioSessionError::MixerNotBound)
    }

    /// Return the bound selector's full native values; success caches the observation.
    pub fn observe_routes(&self) -> AudioSessionFuture<NativeRouteObservation> {
        let (inner, routes) = (self.inner.clone(), self.bound_routes());
        let report = ReportSlot::default();
        let slot = report.clone();
        AudioSessionFuture::with_report(report, async move {
            let routes = match routes {
                Ok(routes) => routes,
                Err(error) => return refuse(&inner, &slot, error),
            };
            let tracked = TrackedOperation::admit(&inner, Plan::ReadOnly, &slot)?;
            let result = routes.read().await;
            let store = match &result {
                Ok(observation) => Store::Routes(observation.clone()),
                Err(_) => Store::Nothing,
            };
            tracked.finish(completed(None, store));
            result.map_err(AudioSessionError::Route)
        })
    }

    /// Return one caller-selected native label without mapping it to a mode.
    pub fn observe_route_item(&self, index: u32) -> AudioSessionFuture<AudioControlEnumeratedItem> {
        let (inner, routes) = (self.inner.clone(), self.bound_routes());
        let report = ReportSlot::default();
        let slot = report.clone();
        AudioSessionFuture::with_report(report, async move {
            let routes = match routes {
                Ok(routes) => routes,
                Err(error) => return refuse(&inner, &slot, error),
            };
            let tracked = TrackedOperation::admit(&inner, Plan::ReadOnly, &slot)?;
            let result = routes.enumerated_item(index).await;
            tracked.finish(completed(None, Store::Nothing));
            result.map_err(AudioSessionError::Route)
        })
    }

    /// Select an explicitly mapped mode; refusals precede admission and dispatch. Admission
    /// takes the cached route observation; the route history records the effect.
    pub fn select_route(&self, mode: SoundMode) -> AudioSessionFuture<NativeRouteSelection> {
        let (inner, routes) = (self.inner.clone(), self.bound_routes());
        let report = ReportSlot::default();
        let slot = report.clone();
        AudioSessionFuture::with_report(report, async move {
            let routes = match routes {
                Ok(routes) => routes,
                Err(error) => return refuse(&inner, &slot, error),
            };
            let refusal = if routes.is_read_only() {
                Some(NativeRouteError::ReadOnlyPairedAttachment { requested: mode })
            } else if routes.is_baseline_invalidated() {
                Some(NativeRouteError::BaselineInvalidated)
            } else if !routes
                .binding()
                .choices()
                .iter()
                .any(|choice| choice.mode == mode)
            {
                Some(NativeRouteError::UnmappedMode)
            } else {
                None
            };
            if let Some(cause) = refusal {
                return refuse(&inner, &slot, AudioSessionError::Route(cause.into()));
            }
            let plan = Plan::Mutation(ledger::EffectDomain::Route, ledger::ROUTES_ONLY);
            let tracked = TrackedOperation::admit(&inner, plan, &slot)?;
            let result = routes.select(mode).await;
            tracked.finish(ledger::route_terminal(&result));
            result.map_err(AudioSessionError::Route)
        })
    }

    /// Observe one caller-selected current-map control through a separate worker,
    /// retaining all slots and flags; capacity must cover the accepted channels.
    pub fn observe_channel_map(
        &self,
        worker: AudioDeviceWorker,
        id: AudioControlId,
        control_subdevice: u32,
    ) -> AudioSessionFuture<AudioControlCurrentChannelMap> {
        let inner = self.inner.clone();
        AudioSessionFuture::new(async move {
            let association = AudioControlPcmAssociation::from_pcm_info(
                &inner.configuration.info,
                control_subdevice,
            );
            let reply = worker
                .submit(AudioDeviceRequest::ReadChannelMap { id, association })
                .map_err(AudioSessionError::ControlSubmission)?
                .await
                .map_err(AudioSessionError::ControlWorker)?;
            let AudioDeviceReply::CurrentChannelMap(observed) = reply else {
                return Err(AudioSessionError::UnexpectedReply);
            };
            if observed.association() != association
                || observed.control_info().id() != &id
                || observed.slot_capacity() < inner.configuration.accepted.channels
            {
                return Err(AudioSessionError::ChannelMapChanged);
            }
            Ok(observed)
        })
    }

    /// Read the bound mixer with its fresh native validation; success caches the snapshot.
    pub fn observe_mixer(&self) -> AudioSessionFuture<NativeMixerSnapshot> {
        let (inner, mixer) = (self.inner.clone(), self.bound_mixer());
        let report = ReportSlot::default();
        let slot = report.clone();
        AudioSessionFuture::with_report(report, async move {
            let mixer = match mixer {
                Ok(mixer) => mixer,
                Err(error) => return refuse(&inner, &slot, error),
            };
            let tracked = TrackedOperation::admit(&inner, Plan::ReadOnly, &slot)?;
            let result = mixer.read().await;
            let store = match &result {
                Ok(snapshot) => Store::Mixer(snapshot.clone()),
                Err(_) => Store::Nothing,
            };
            tracked.finish(completed(None, store));
            result.map_err(AudioSessionError::Mixer)
        })
    }

    /// Apply gain/mute through the bound writable mixer; refusals keep the updates before
    /// admission, failures keep the confirmed prefix and uncertainty in the mixer history.
    pub fn apply_mixer(
        &self,
        updates: Vec<NativeMixerUpdate>,
    ) -> AudioSessionFuture<NativeMixerApplyReport> {
        let (inner, mixer) = (self.inner.clone(), self.bound_mixer());
        let report = ReportSlot::default();
        let slot = report.clone();
        AudioSessionFuture::with_report(report, async move {
            let mixer = match mixer {
                Ok(mixer) => mixer,
                Err(error) => return refuse(&inner, &slot, error),
            };
            if updates.is_empty() {
                return refuse(&inner, &slot, AudioSessionError::InvalidMixerUpdates);
            }
            if mixer.is_read_only() {
                let cause = NativeMixerError::ReadOnlyPairedAttachment { updates };
                return refuse(&inner, &slot, AudioSessionError::Mixer(cause.into()));
            }
            if let Err(error) = validate_updates(&inner.configuration, &mixer, &updates) {
                return refuse(&inner, &slot, error);
            }
            let plan = Plan::Mutation(ledger::EffectDomain::Mixer, ledger::MIXER_ONLY);
            let tracked = TrackedOperation::admit(&inner, plan, &slot)?;
            let result = mixer.apply(updates).await;
            tracked.finish(ledger::mixer_terminal(&result));
            result.map_err(AudioSessionError::Mixer)
        })
    }

    /// Lazily forward one owned native PCM request; rejected requests return intact and
    /// no implicit prepare, start, retry or recovery occurs.
    pub fn pcm_operation(&self, request: AudioPcmWorkerRequest) -> AudioSessionPcmFuture {
        self.pcm_future(request, None)
    }

    /// Like pcm_operation, admitted only while the session is still at expected; otherwise the
    /// first poll returns CancelledBeforeAdmission with a StaleRevision report.
    pub fn pcm_operation_if_current(
        &self,
        request: AudioPcmWorkerRequest,
        expected: AudioSessionRevision,
    ) -> AudioSessionPcmFuture {
        self.pcm_future(request, Some(expected))
    }

    fn pcm_future(
        &self,
        request: AudioPcmWorkerRequest,
        expected: Option<AudioSessionRevision>,
    ) -> AudioSessionPcmFuture {
        AudioSessionPcmFuture {
            state: Some(PcmFutureState::Unsubmitted {
                inner: self.inner.clone(),
                request,
                expected,
            }),
            report: None,
        }
    }

    /// Fresh metadata of one Mixer identity on the paired descriptor; read-only.
    pub fn read_control_info(&self, id: AudioControlId) -> AudioSessionPcmFuture {
        self.pcm_operation(AudioPcmWorkerRequest::ControlInfo(id))
    }

    /// Explicit complete raw Mixer write; admission takes the mixer, map, status and route
    /// caches and the control-write history records the effect.
    pub fn write_mixer_control(
        &self,
        id: AudioControlId,
        values: AudioControlValues,
    ) -> AudioSessionPcmFuture {
        self.pcm_operation(AudioPcmWorkerRequest::WriteMixerControl { id, values })
    }

    /// Descriptor subscription; admission takes the mixer, map and status caches.
    pub fn subscribe_events(&self, enabled: bool) -> AudioSessionPcmFuture {
        self.pcm_operation(AudioPcmWorkerRequest::SubscribeEvents(enabled))
    }

    /// One nonblocking event read; the report taints a bound route baseline as before.
    pub fn read_events(&self, limit: usize) -> AudioSessionPcmFuture {
        self.pcm_operation(AudioPcmWorkerRequest::ReadEvents { limit })
    }

    /// Paired current-map read on the shared worker; a qualified reply refreshes the cached map.
    pub fn refresh_channel_map(
        &self,
        id: AudioControlId,
        control_subdevice: u32,
    ) -> AudioSessionPcmFuture {
        self.pcm_operation(AudioPcmWorkerRequest::ReadChannelMap {
            id,
            control_subdevice,
        })
    }

    /// Recovery: observe STATUS, resume once, optionally prepare (discarding data) and
    /// verify with STATUS. No retry, start or sample replay occurs.
    pub fn recover_pcm(&self, policy: AudioSessionRecoveryPolicy) -> AudioSessionRecoveryFuture {
        AudioSessionRecoveryFuture {
            run: RecoveryRun::new(self, policy),
        }
    }

    /// The same recovery returning its bounded stage history, policy and final snapshot.
    pub fn recover_pcm_with_history(
        &self,
        policy: AudioSessionRecoveryPolicy,
    ) -> AudioSessionRecoveryHistoryFuture {
        AudioSessionRecoveryHistoryFuture {
            run: RecoveryRun::new(self, policy),
        }
    }

    /// Transfer the configured worker only when uniquely owned; outstanding clones or
    /// futures return this session unchanged. No native request occurs.
    pub fn into_pcm_worker(self) -> Result<AudioPcmWorker, Self> {
        match Arc::try_unwrap(self.inner) {
            Ok(inner) => Ok(inner.worker),
            Err(inner) => Err(Self { inner }),
        }
    }
}

fn completed(effect: Option<AudioSessionEffect>, store: Store) -> Terminal {
    Terminal::Completed { effect, store }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Each update must name a distinct declared position and only properties that the
/// bound mixer maps for that position.
fn validate_updates(
    configuration: &AudioSessionConfiguration,
    mixer: &NativeMixer,
    updates: &[NativeMixerUpdate],
) -> Result<(), AudioSessionError> {
    for (index, update) in updates.iter().enumerate() {
        if (update.gain.is_none() && update.muted.is_none())
            || !configuration.accepted.positions.contains(&update.position)
            || updates[..index]
                .iter()
                .any(|previous| previous.position == update.position)
            || (update.gain.is_some()
                && !mixer.bindings().iter().any(|binding| {
                    binding.role() == NativeMixerControlRole::Volume
                        && binding.slot_for_position(update.position).is_some()
                }))
            || (update.muted.is_some()
                && !mixer.bindings().iter().any(|binding| {
                    matches!(binding.role(), NativeMixerControlRole::Mute { .. })
                        && binding.slot_for_position(update.position).is_some()
                }))
        {
            return Err(AudioSessionError::InvalidMixerUpdates);
        }
    }
    Ok(())
}

fn exact_refinement(
    endpoint: AudioPcmEndpoint,
    request: &AudioPcmRequest,
    access: AudioPcmAccess,
) -> Result<AudioPcmRefineRequest, AudioSessionError> {
    let mut query = AudioPcmRefineRequest::new(endpoint);
    for (parameter, identity) in [
        (AudioPcmMaskParameter::Access, access.native_identity()),
        (
            AudioPcmMaskParameter::Format,
            request.format.native_identity(),
        ),
        (
            AudioPcmMaskParameter::Subformat,
            AUDIO_PCM_SUBFORMAT_STANDARD,
        ),
    ] {
        query.parameters.set_mask(
            parameter,
            AudioPcmNativeMask::single(identity).map_err(AudioSessionError::Pcm)?,
        );
    }
    let frame_bytes = request
        .format
        .sample_bytes()
        .checked_mul(request.positions.len())
        .ok_or(AudioSessionError::InvalidProposal)?;
    let period_bytes = request
        .period_frames
        .checked_mul(frame_bytes)
        .ok_or(AudioSessionError::InvalidProposal)?;
    let buffer_bytes = request
        .buffer_frames
        .checked_mul(frame_bytes)
        .ok_or(AudioSessionError::InvalidProposal)?;
    let sample_bits = request
        .format
        .sample_bytes()
        .checked_mul(u8::BITS as usize)
        .ok_or(AudioSessionError::InvalidProposal)?;
    let frame_bits = frame_bytes
        .checked_mul(u8::BITS as usize)
        .ok_or(AudioSessionError::InvalidProposal)?;
    for (parameter, value) in [
        (AudioPcmIntervalParameter::SampleBits, sample_bits),
        (AudioPcmIntervalParameter::FrameBits, frame_bits),
        (AudioPcmIntervalParameter::Channels, request.positions.len()),
        (AudioPcmIntervalParameter::Rate, request.rate as usize),
        (AudioPcmIntervalParameter::PeriodSize, request.period_frames),
        (AudioPcmIntervalParameter::PeriodBytes, period_bytes),
        (
            AudioPcmIntervalParameter::Periods,
            request.buffer_frames / request.period_frames,
        ),
        (AudioPcmIntervalParameter::BufferSize, request.buffer_frames),
        (AudioPcmIntervalParameter::BufferBytes, buffer_bytes),
    ] {
        let value = u32::try_from(value).map_err(|_| AudioSessionError::InvalidProposal)?;
        query
            .parameters
            .set_interval(parameter, AudioPcmNativeInterval::exact_integer(value));
    }
    query.validate().map_err(AudioSessionError::Pcm)?;
    Ok(query)
}

fn configuration_matches(
    request: &AudioPcmRequest,
    access: AudioPcmAccess,
    accepted: &AudioPcmAcceptedConfig,
) -> bool {
    let frame_bytes = request.format.sample_bytes() * request.positions.len();
    accepted.access == access
        && accepted.format == request.format
        && accepted.rate == request.rate
        && accepted.positions == request.positions
        && accepted.channels == request.positions.len()
        && accepted.period_frames == request.period_frames
        && accepted.buffer_frames == request.buffer_frames
        && accepted.periods == request.buffer_frames / request.period_frames
        && accepted.frame_bytes == frame_bytes
        && accepted.period_bytes == request.period_frames * frame_bytes
        && accepted.buffer_bytes == request.buffer_frames * frame_bytes
        && accepted.avail_min_frames == request.period_frames as u64
        && accepted.stop_threshold_frames == request.buffer_frames as u64
        && accepted.start_threshold_frames == accepted.pointer_boundary_frames
        && accepted.pointer_boundary_frames > request.buffer_frames as u64
}
