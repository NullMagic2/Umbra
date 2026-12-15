//! Module: hex_toolkit::audio_pcm_worker
//! Purpose: Own bounded asynchronous native PCM lifecycle and sample requests.
//! Created: 2026-10-05
//! Architecture: Caller factory/configuration runs on one device thread.
//! A bounded FIFO feeds once-only futures with weak queue references; explicit
//! readiness-driven transfers run outside scheduling locks without automatic recovery.
use crate::audio::MAX_PCM_FRAMES;
use crate::audio_channel_map::AudioChannelMapPosition;
use crate::audio_device::{
    AudioControlCurrentChannelMap, AudioControlDevice, AudioControlEldObservation,
    AudioControlEnumeratedItem, AudioControlEventRead, AudioControlEventSource, AudioControlId,
    AudioControlInfo, AudioControlInterface, AudioControlJackObservation, AudioControlLockAction,
    AudioControlPcmAssociation, AudioControlPcmEndpointId, AudioControlPcmEndpointInfo,
    AudioControlPcmProbe, AudioControlProtocol, AudioControlTlv, AudioControlValues,
    AudioDeviceCard, AudioDeviceError, MAX_AUDIO_CONTROL_EVENTS, MAX_AUDIO_CONTROL_VALUES,
};
use crate::audio_pcm::{
    AUDIO_PCM_PACKED24_SAMPLE_BYTES, AudioPcmAcceptedConfig, AudioPcmAccess, AudioPcmCapabilities,
    AudioPcmChannelLayoutRecord, AudioPcmChannelMapWriteError, AudioPcmDelayOutcome,
    AudioPcmDevice, AudioPcmDirection, AudioPcmDrainOutcome, AudioPcmEndpoint, AudioPcmError,
    AudioPcmFormat, AudioPcmInfo, AudioPcmPauseOutcome, AudioPcmPointerMoveKind,
    AudioPcmPointerQuery, AudioPcmPointerSnapshot, AudioPcmProtocol, AudioPcmRefineRequest,
    AudioPcmRequest, AudioPcmResumeOutcome, AudioPcmSoftwareParameters, AudioPcmSoftwareThresholds,
    AudioPcmStatus, AudioPcmStream, AudioPcmTimestampClock, AudioPcmTimestampOutcome,
    AudioPcmTimestampRequest, AudioPcmTransfer, MAX_AUDIO_PCM_CARD_INDEX,
    MAX_AUDIO_PCM_DEVICE_INDEX, validate_channel_layout,
};
use crate::audio_stream::MAX_PCM_STREAM_CHANNELS;
use std::collections::VecDeque;
use std::error::Error;
use std::fmt;
use std::future::Future;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::task::{Context, Poll, Waker};
use std::thread::{self, JoinHandle};
mod admission;
mod bridge;
mod mixer;
mod notified;
mod pooled;
mod streaming;
pub use admission::{AudioPcmWorkerClosedError, AudioPcmWorkerClosedFuture};
pub use bridge::{
    AudioPcmBridgeCancellation, AudioPcmBridgeCaptureEnd, AudioPcmBridgeCompletion,
    AudioPcmBridgeCreateError, AudioPcmBridgeCreateReason, AudioPcmBridgeEndpoint,
    AudioPcmBridgeFailure, AudioPcmBridgeFailureCause, AudioPcmBridgeFuture,
    AudioPcmBridgeProcessingPlanError, AudioPcmBridgeProcessingPlanReason, AudioPcmBridgeProgress,
    AudioPcmBridgeRampEnableError, AudioPcmBridgeRecovery, AudioPcmBridgeResampleEnableError,
    AudioPcmBridgeResampleEnableReason, AudioPcmBridgeResampleRecovery, AudioPcmBridgeStop,
    AudioPcmBridgeStorage,
};
pub use mixer::{
    AudioPcmMixAlignment, AudioPcmMixOwnedInput, AudioPcmMixPlaybackCancellation,
    AudioPcmMixPlaybackCreateError, AudioPcmMixPlaybackCreateReason, AudioPcmMixPlaybackError,
    AudioPcmMixPlaybackFault, AudioPcmMixPlaybackFuture, AudioPcmMixPlaybackNative,
    AudioPcmMixPlaybackOutcome, AudioPcmMixResampleReason, AudioPcmMixResampleTail,
    AudioPcmMixResampledCreateError, AudioPcmMixResampledSource, AudioPcmMixResamplingRecovery,
    AudioPcmMixerBridge, AudioPcmMixerBridgeBindError, AudioPcmMixerBridgeBinding,
    AudioPcmMixerBridgeError, AudioPcmMixerBridgeFault, AudioPcmMixerBridgeOutcome,
    AudioPcmRingPlayback, AudioPcmRingPlaybackBlock, AudioPcmRingPlaybackCause,
    AudioPcmRingPlaybackContinueError, AudioPcmRingPlaybackControl,
    AudioPcmRingPlaybackCreateError, AudioPcmRingPlaybackCreateReason, AudioPcmRingPlaybackError,
    AudioPcmRingPlaybackEvent, AudioPcmRingPlaybackNext, AudioPcmRingPlaybackNotifiedCreateError,
    AudioPcmRingPlaybackNotifiedCreateReason, AudioPcmRingPlaybackPlanError,
    AudioPcmRingPlaybackRecovery,
};
pub use notified::{PcmNotifiedConsumer, PcmNotifiedProducer, pcm_notified_stream};
pub use pooled::{
    AudioPcmPooledFuture, AudioPcmPooledRejection, AudioPcmPooledRejectionReason,
    AudioPcmPooledReport, AudioPcmPooledStreamingFuture, AudioPcmPooledStreamingReport,
};
pub use streaming::{
    AudioPcmStreamingCancellation, AudioPcmStreamingCompletion, AudioPcmStreamingFailure,
    AudioPcmStreamingFuture, AudioPcmStreamingProgress, AudioPcmStreamingTermination,
};
/// Maximum queued plus running operations; completed replies are caller-owned.
pub const MAX_AUDIO_PCM_REQUESTS: usize = 8;

type Packed24 = [u8; AUDIO_PCM_PACKED24_SAMPLE_BYTES];

/// Owned request; refusal returns the original input. Integer variants keep literal values;
/// planar requests hold one plane per channel slot.
#[derive(Debug)]
pub enum AudioPcmWorkerRequest {
    /// Return cached descriptor identity and confirmed configuration.
    Info,
    /// Cached opening card/protocol of the paired control descriptor.
    ControlCardInfo,
    /// Enumerate controls on this paired session's owned control descriptor.
    ListControls,
    /// Probe PCM devices through the paired control descriptor; no stream is opened.
    ListPcmEndpoints,
    /// Recheck one caller-selected subdevice.
    PcmEndpointInfo {
        id: AudioControlPcmEndpointId,
        subdevice: u32,
    },
    /// Fresh metadata for a Mixer-interface identity.
    ControlInfo(AudioControlId),
    ChangeControlLock {
        id: AudioControlId,
        action: AudioControlLockAction,
    },
    /// One literal choice label of an enumerated Mixer control.
    EnumeratedItem {
        id: AudioControlId,
        index: u32,
    },
    /// Raw TLV words for one Integer Mixer element.
    ReadControlTlv(AudioControlId),
    /// Raw available-map TLV; no active PCM association.
    ReadChannelMapTlv(AudioControlId),
    /// The same TLV, qualified against this configured PCM and a control subdevice.
    ReadAssociatedChannelMapTlv {
        id: AudioControlId,
        control_subdevice: u32,
    },
    /// Complete boolean/integer/enumerated values of a Mixer control.
    ReadControl(AudioControlId),
    ReadJack(AudioControlId),
    /// Explicit complete raw Mixer vector; PCM map writes use SetChannelMap.
    WriteMixerControl {
        id: AudioControlId,
        values: AudioControlValues,
    },
    /// Descriptor subscription; disabling can discard pending events.
    SubscribeEvents(bool),
    /// One nonblocking read of up to limit control events.
    ReadEvents {
        limit: usize,
    },
    /// Read native map slots associated with this PCM subdevice.
    ReadChannelMap {
        id: AudioControlId,
        control_subdevice: u32,
    },
    ReadPcmEld {
        id: AudioControlId,
        control_subdevice: u32,
    },
    /// Prepared-state map write serialized with PCM work.
    SetChannelMap {
        id: AudioControlId,
        control_subdevice: u32,
        positions: Vec<AudioChannelMapPosition>,
    },
    /// Refine explicit constraints without configuring or starting the native stream.
    RefineCapabilities(AudioPcmRefineRequest),
    /// Native status; this clears native peak counters.
    Status,
    Delay,
    StatusExt(AudioPcmTimestampRequest),
    Drain,
    Resume,
    /// Hardware pause (true) or release (false), without emulation/retry.
    Pause(bool),
    Prepare,
    Start,
    DropStream,
    ResetPosition,
    MoveApplicationPointer {
        kind: AudioPcmPointerMoveKind,
        frames: usize,
    },
    SetSoftwareThresholds(AudioPcmSoftwareThresholds),
    QueryPointers(AudioPcmPointerQuery),
    ChannelLayout(u32),
    /// Interleaved sample transfers; the vector returns in the reply.
    WriteFloat(Vec<f32>),
    WriteInteger(Vec<i16>),
    ReadFloat(Vec<f32>),
    ReadInteger(Vec<i16>),
    WriteInteger32(Vec<i32>),
    ReadInteger32(Vec<i32>),
    WritePadded24(Vec<i32>),
    ReadPadded24(Vec<i32>),
    WritePacked24(Vec<Packed24>),
    ReadPacked24(Vec<Packed24>),
    WriteFloatPlanar(Vec<Vec<f32>>),
    ReadFloatPlanar(Vec<Vec<f32>>),
    WriteIntegerPlanar(Vec<Vec<i16>>),
    ReadIntegerPlanar(Vec<Vec<i16>>),
    WriteInteger32Planar(Vec<Vec<i32>>),
    ReadInteger32Planar(Vec<Vec<i32>>),
    WritePadded24Planar(Vec<Vec<i32>>),
    ReadPadded24Planar(Vec<Vec<i32>>),
    WritePacked24Planar(Vec<Vec<Packed24>>),
    ReadPacked24Planar(Vec<Vec<Packed24>>),
}

impl AudioPcmWorkerRequest {
    /// True for interleaved or planar sample transfers, whose vectors are unbounded payloads.
    pub fn carries_samples(&self) -> bool {
        use AudioPcmWorkerRequest as R;
        matches!(
            self,
            R::WriteFloat(_)
                | R::WriteInteger(_)
                | R::ReadFloat(_)
                | R::ReadInteger(_)
                | R::WriteInteger32(_)
                | R::ReadInteger32(_)
                | R::WritePadded24(_)
                | R::ReadPadded24(_)
                | R::WritePacked24(_)
                | R::ReadPacked24(_)
                | R::WriteFloatPlanar(_)
                | R::ReadFloatPlanar(_)
                | R::WriteIntegerPlanar(_)
                | R::ReadIntegerPlanar(_)
                | R::WriteInteger32Planar(_)
                | R::ReadInteger32Planar(_)
                | R::WritePadded24Planar(_)
                | R::ReadPadded24Planar(_)
                | R::WritePacked24Planar(_)
                | R::ReadPacked24Planar(_)
        )
    }
}

/// Owned once-only response, including original buffers; capture errors can leave modified
/// content and only the confirmed prefix is usable.
#[derive(Debug)]
pub enum AudioPcmWorkerReply {
    ControlCardInfo {
        card: AudioDeviceCard,
        protocol: AudioControlProtocol,
        source: AudioControlEventSource,
    },
    Controls(Result<Vec<AudioControlId>, AudioDeviceError>),
    PcmEndpoints {
        source: AudioControlEventSource,
        outcome: Result<Vec<AudioControlPcmProbe>, AudioDeviceError>,
    },
    PcmEndpointInfo {
        id: AudioControlPcmEndpointId,
        subdevice: u32,
        source: AudioControlEventSource,
        outcome: Result<AudioControlPcmEndpointInfo, AudioDeviceError>,
    },
    ControlInfo {
        id: AudioControlId,
        outcome: Result<AudioControlInfo, AudioDeviceError>,
    },
    ControlLock {
        id: AudioControlId,
        action: AudioControlLockAction,
        outcome: Result<AudioControlInfo, AudioDeviceError>,
    },
    EnumeratedItem {
        id: AudioControlId,
        index: u32,
        outcome: Result<AudioControlEnumeratedItem, AudioDeviceError>,
    },
    ControlTlv {
        id: AudioControlId,
        outcome: Result<AudioControlTlv, AudioDeviceError>,
    },
    ChannelMapTlv {
        id: AudioControlId,
        outcome: Result<AudioControlTlv, AudioDeviceError>,
    },
    /// The TLV only after it qualified against this PCM association.
    AssociatedChannelMapTlv {
        id: AudioControlId,
        outcome: Result<AudioControlTlv, AudioDeviceError>,
    },
    ControlRead {
        id: AudioControlId,
        outcome: Result<AudioControlValues, AudioDeviceError>,
    },
    /// Original requested storage and validated native readback on success.
    MixerControlWritten {
        id: AudioControlId,
        requested: AudioControlValues,
        outcome: Result<AudioControlValues, AudioDeviceError>,
    },
    /// Requested and resulting subscription state.
    EventsSubscribed {
        requested: bool,
        outcome: Result<bool, AudioDeviceError>,
    },
    EventsRead {
        limit: usize,
        outcome: Result<AudioControlEventRead, AudioDeviceError>,
    },
    ChannelMapObserved(Result<AudioControlCurrentChannelMap, AudioDeviceError>),
    PcmEldObserved(Result<AudioControlEldObservation, AudioDeviceError>),
    JackObserved {
        id: AudioControlId,
        outcome: Result<AudioControlJackObservation, AudioDeviceError>,
    },
    /// Original request storage and the map readback after the write.
    ChannelMapWritten {
        id: AudioControlId,
        control_subdevice: u32,
        positions: Vec<AudioChannelMapPosition>,
        outcome: Result<AudioControlCurrentChannelMap, AudioPcmChannelMapWriteError>,
    },
    /// Cached opening identity, configuration and latest acknowledged software parameters.
    Info {
        info: AudioPcmInfo,
        protocol: AudioPcmProtocol,
        config: AudioPcmAcceptedConfig,
        software_parameters: Option<AudioPcmSoftwareParameters>,
    },
    Capabilities(AudioPcmCapabilities),
    Prepared,
    Started,
    StreamDropped,
    StatusObserved(AudioPcmStatus),
    DelayObserved(AudioPcmDelayOutcome),
    TimestampObserved(AudioPcmTimestampOutcome),
    DrainObserved(AudioPcmDrainOutcome),
    ResumeObserved(AudioPcmResumeOutcome),
    PauseObserved(AudioPcmPauseOutcome),
    PositionReset,
    /// Frames the kernel moved the application pointer by.
    PointerMoved(usize),
    SoftwareUpdated,
    PointersObserved(AudioPcmPointerSnapshot),
    ChannelLayoutObserved(AudioPcmChannelLayoutRecord),
    FloatTransferred {
        direction: AudioPcmDirection,
        buffer: Vec<f32>,
        outcome: Result<AudioPcmTransfer, AudioPcmError>,
    },
    IntegerTransferred {
        direction: AudioPcmDirection,
        buffer: Vec<i16>,
        outcome: Result<AudioPcmTransfer, AudioPcmError>,
    },
    Integer32Transferred {
        direction: AudioPcmDirection,
        buffer: Vec<i32>,
        outcome: Result<AudioPcmTransfer, AudioPcmError>,
    },
    Padded24Transferred {
        direction: AudioPcmDirection,
        buffer: Vec<i32>,
        outcome: Result<AudioPcmTransfer, AudioPcmError>,
    },
    Packed24Transferred {
        direction: AudioPcmDirection,
        buffer: Vec<Packed24>,
        outcome: Result<AudioPcmTransfer, AudioPcmError>,
    },
    FloatPlanarTransferred {
        direction: AudioPcmDirection,
        planes: Vec<Vec<f32>>,
        outcome: Result<AudioPcmTransfer, AudioPcmError>,
    },
    IntegerPlanarTransferred {
        direction: AudioPcmDirection,
        planes: Vec<Vec<i16>>,
        outcome: Result<AudioPcmTransfer, AudioPcmError>,
    },
    Integer32PlanarTransferred {
        direction: AudioPcmDirection,
        planes: Vec<Vec<i32>>,
        outcome: Result<AudioPcmTransfer, AudioPcmError>,
    },
    Padded24PlanarTransferred {
        direction: AudioPcmDirection,
        planes: Vec<Vec<i32>>,
        outcome: Result<AudioPcmTransfer, AudioPcmError>,
    },
    Packed24PlanarTransferred {
        direction: AudioPcmDirection,
        planes: Vec<Vec<Packed24>>,
        outcome: Result<AudioPcmTransfer, AudioPcmError>,
    },
}

impl AudioPcmWorkerReply {
    /// True for transfer replies, which return the original sample vectors or planes.
    pub fn carries_samples(&self) -> bool {
        use AudioPcmWorkerReply as P;
        matches!(
            self,
            P::FloatTransferred { .. }
                | P::IntegerTransferred { .. }
                | P::Integer32Transferred { .. }
                | P::Padded24Transferred { .. }
                | P::Packed24Transferred { .. }
                | P::FloatPlanarTransferred { .. }
                | P::IntegerPlanarTransferred { .. }
                | P::Integer32PlanarTransferred { .. }
                | P::Padded24PlanarTransferred { .. }
                | P::Packed24PlanarTransferred { .. }
        )
    }
}

/// Terminal scheduling, initialization or lifecycle outcome with the original request storage.
/// Device errors happened after dispatch and do not prove rollback.
#[derive(Debug)]
pub enum AudioPcmWorkerError {
    Device {
        request: AudioPcmWorkerRequest,
        source: AudioPcmError,
    },
    /// Queued-only cancellation; this request never reached the driver.
    Cancelled { request: AudioPcmWorkerRequest },
    /// Last admission owner dropped while this request remained queued.
    WorkerDropped { request: AudioPcmWorkerRequest },
    /// Opening/exact configuration failed before request dispatch.
    InitializationFailed {
        request: AudioPcmWorkerRequest,
        source: Arc<AudioPcmError>,
    },
    /// Paired control factory or descriptor association failed before dispatch.
    ControlInitializationFailed {
        request: AudioPcmWorkerRequest,
        source: Arc<AudioDeviceError>,
    },
    /// The worker unwound; dispatched tells whether this request had started.
    WorkerPanicked {
        request: AudioPcmWorkerRequest,
        dispatched: bool,
    },
    /// A future already transferred its owned terminal result once.
    AlreadyTaken,
}

impl AudioPcmWorkerError {
    /// Whether a dispatched raw Mixer write can have external control effects before failure.
    pub fn control_write_effects_indeterminate(&self) -> bool {
        match self {
            Self::Device { request, .. }
            | Self::WorkerPanicked {
                request,
                dispatched: true,
            } => matches!(request, AudioPcmWorkerRequest::WriteMixerControl { .. }),
            _ => false,
        }
    }

    pub(crate) fn request_mut(&mut self) -> Option<&mut AudioPcmWorkerRequest> {
        match self {
            Self::Device { request, .. }
            | Self::Cancelled { request }
            | Self::WorkerDropped { request }
            | Self::InitializationFailed { request, .. }
            | Self::ControlInitializationFailed { request, .. }
            | Self::WorkerPanicked { request, .. } => Some(request),
            Self::AlreadyTaken => None,
        }
    }

    /// Borrowed original request; AlreadyTaken returns None.
    pub fn request(&self) -> Option<&AudioPcmWorkerRequest> {
        match self {
            Self::Device { request, .. }
            | Self::Cancelled { request }
            | Self::WorkerDropped { request }
            | Self::InitializationFailed { request, .. }
            | Self::ControlInitializationFailed { request, .. }
            | Self::WorkerPanicked { request, .. } => Some(request),
            Self::AlreadyTaken => None,
        }
    }

    /// Recover request ownership; AlreadyTaken returns None.
    pub fn into_request(self) -> Option<AudioPcmWorkerRequest> {
        match self {
            Self::Device { request, .. }
            | Self::Cancelled { request }
            | Self::WorkerDropped { request }
            | Self::InitializationFailed { request, .. }
            | Self::ControlInitializationFailed { request, .. }
            | Self::WorkerPanicked { request, .. } => Some(request),
            Self::AlreadyTaken => None,
        }
    }
}

impl fmt::Display for AudioPcmWorkerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Device { source, .. } => write!(formatter, "PCM operation failed: {source}"),
            Self::InitializationFailed { source, .. } => {
                write!(formatter, "PCM initialization failed: {source}")
            }
            Self::ControlInitializationFailed { source, .. } => {
                write!(formatter, "PCM control initialization failed: {source}")
            }
            Self::Cancelled { .. } => formatter.write_str("PCM request cancelled before dispatch"),
            Self::WorkerDropped { .. } => {
                formatter.write_str("PCM worker owner dropped before dispatch")
            }
            Self::WorkerPanicked { dispatched, .. } => {
                write!(formatter, "PCM worker panicked (dispatched={dispatched})")
            }
            Self::AlreadyTaken => formatter.write_str("PCM future result already transferred"),
        }
    }
}

impl Error for AudioPcmWorkerError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Device { source, .. } => Some(source),
            Self::InitializationFailed { source, .. } => Some(source.as_ref()),
            Self::ControlInitializationFailed { source, .. } => Some(source.as_ref()),
            _ => None,
        }
    }
}

/// Pure input-validation or thread-creation failure; no factory ran.
#[derive(Debug)]
pub enum AudioPcmWorkerCreateError {
    InvalidEndpoint {
        endpoint: AudioPcmEndpoint,
        configuration: AudioPcmRequest,
    },
    InvalidConfiguration {
        configuration: AudioPcmRequest,
        source: AudioPcmError,
    },
    /// Owned native readiness-interrupt sockets could not be initialized.
    Readiness(io::Error),
    Spawn(io::Error),
}

impl fmt::Display for AudioPcmWorkerCreateError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidEndpoint { .. } => formatter.write_str("invalid PCM worker endpoint"),
            Self::InvalidConfiguration { source, .. } => {
                write!(formatter, "invalid PCM worker configuration: {source}")
            }
            Self::Readiness(source) => {
                write!(formatter, "PCM readiness interrupt setup failed: {source}")
            }
            Self::Spawn(source) => write!(formatter, "PCM worker thread creation failed: {source}"),
        }
    }
}

impl Error for AudioPcmWorkerCreateError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidConfiguration { source, .. } => Some(source),
            Self::Spawn(source) | Self::Readiness(source) => Some(source),
            Self::InvalidEndpoint { .. } => None,
        }
    }
}

/// Reason a complete owned request was never admitted.
#[derive(Clone, Debug)]
pub enum AudioPcmRejection {
    /// This worker was constructed without an owning control descriptor.
    ControlsUnavailable,
    /// The identity does not use the interface required by this operation.
    UnsupportedControlInterface,
    /// Raw Mixer storage is empty or exceeds the native value slots.
    InvalidControlValues,
    /// Event read limit is zero or exceeds MAX_AUDIO_CONTROL_EVENTS.
    InvalidEventLimit,
    /// Map positions do not match the session channel count.
    InvalidChannelMap,
    /// Streaming admission accepts only typed sample read/write requests.
    NotSampleRequest,
    /// Query endpoint differs from this opened card/device/direction.
    WrongEndpoint,
    InvalidCapabilityQuery,
    WrongDirection,
    WrongFormat,
    WrongAccess,
    /// Length or whole-frame shape exceeds session bounds.
    InvalidBuffer,
    InvalidSoftwareThresholds,
    InvalidChannel,
    /// A float playback buffer contains nonfinite or out-of-range values.
    InvalidSamples,
    /// Queued plus running operations reach MAX_AUDIO_PCM_REQUESTS.
    Backpressure,
    /// The final admission owner closed this queue.
    Closed,
    InitializationFailed(Arc<AudioPcmError>),
    ControlInitializationFailed(Arc<AudioDeviceError>),
    WorkerPanicked,
}

/// Admission rejection retains the exact original owned request/vector.
#[derive(Debug)]
pub struct AudioPcmSubmissionError {
    request: AudioPcmWorkerRequest,
    reason: AudioPcmRejection,
}

impl AudioPcmSubmissionError {
    pub fn request(&self) -> &AudioPcmWorkerRequest {
        &self.request
    }

    pub fn reason(&self) -> &AudioPcmRejection {
        &self.reason
    }

    pub fn into_parts(self) -> (AudioPcmWorkerRequest, AudioPcmRejection) {
        (self.request, self.reason)
    }
}

/// Admission/initialization state, not native running or readiness state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPcmWorkerState {
    Starting,
    Ready,
    /// Admission stopped; a dispatched kernel operation may still be active.
    Closed,
}

/// Queue accounting observed under one short scheduling mutex.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioPcmWorkerStatus {
    pub state: AudioPcmWorkerState,
    pub queued: usize,
    pub running: usize,
    pub outstanding: usize,
}

type CompletionResult = Result<AudioPcmWorkerReply, AudioPcmWorkerError>;

struct Completion {
    result: Option<CompletionResult>,
    taken: bool,
    waker: Option<Waker>,
}

struct WorkItem {
    id: u64,
    request: AudioPcmWorkerRequest,
    completion: Arc<Mutex<Completion>>,
    streaming: Option<Arc<streaming::State>>,
}

#[derive(Clone)]
enum Failure {
    OwnerDropped,
    Shutdown,
    Initialization(Arc<AudioPcmError>),
    ControlInitialization(Arc<AudioDeviceError>),
    Panicked,
}

impl Failure {
    fn outcome(&self, request: AudioPcmWorkerRequest) -> AudioPcmWorkerError {
        match self {
            Self::OwnerDropped => AudioPcmWorkerError::WorkerDropped { request },
            Self::Shutdown => AudioPcmWorkerError::Cancelled { request },
            Self::Initialization(source) => AudioPcmWorkerError::InitializationFailed {
                request,
                source: source.clone(),
            },
            Self::ControlInitialization(source) => {
                AudioPcmWorkerError::ControlInitializationFailed {
                    request,
                    source: source.clone(),
                }
            }
            Self::Panicked => AudioPcmWorkerError::WorkerPanicked {
                request,
                dispatched: false,
            },
        }
    }

    fn rejection(&self) -> AudioPcmRejection {
        match self {
            Self::OwnerDropped | Self::Shutdown => AudioPcmRejection::Closed,
            Self::Initialization(source) => AudioPcmRejection::InitializationFailed(source.clone()),
            Self::ControlInitialization(source) => {
                AudioPcmRejection::ControlInitializationFailed(source.clone())
            }
            Self::Panicked => AudioPcmRejection::WorkerPanicked,
        }
    }
}

struct Queue {
    pending: VecDeque<WorkItem>,
    running: Option<u64>,
    outstanding: usize,
    next_id: u64,
    initialized: bool,
    failure: Option<Failure>,
}

struct Shared {
    queue: Mutex<Queue>,
    ready: Condvar,
    endpoint: AudioPcmEndpoint,
    format: AudioPcmFormat,
    access: AudioPcmAccess,
    channels: usize,
    positions: Vec<crate::audio::ChannelPosition>,
    buffer_frames: usize,
    controls_enabled: bool,
    streaming_wake: streaming::Wake,
    admission: Arc<admission::Admission>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

// Caller wakers run outside locks; a wake or drop panic is contained so other futures, observers
// and the worker thread still finish with owned results and no fabricated worker panic.
fn wake_isolated(waker: Waker) {
    let _ = catch_unwind(AssertUnwindSafe(|| waker.wake()));
}

fn drop_isolated<T>(hook: T) {
    let _ = catch_unwind(AssertUnwindSafe(|| drop(hook)));
}

fn finish(completion: &Arc<Mutex<Completion>>, result: CompletionResult) {
    let waker = {
        let mut completion = lock(completion);
        if completion.result.is_some() || completion.taken {
            return;
        }
        completion.result = Some(result);
        completion.waker.take()
    };
    if let Some(waker) = waker {
        wake_isolated(waker);
    }
}

fn stop(shared: &Shared, failure: Failure) {
    let (pending, terminal) = {
        let mut queue = lock(&shared.queue);
        let terminal = queue.failure.get_or_insert(failure).clone();
        let pending = std::mem::take(&mut queue.pending);
        queue.outstanding -= pending.len();
        (pending, terminal)
    };
    shared.ready.notify_all();
    shared.streaming_wake.signal();
    shared.admission.close(terminal.rejection());
    for item in pending {
        finish(&item.completion, Err(terminal.outcome(item.request)));
    }
}

/// Failure to observe a finished PCM worker thread; neither proves native quiescence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPcmWorkerJoinError {
    /// Another caller is joining the thread.
    Busy,
    /// The worker thread returned by unwinding.
    WorkerPanicked,
}

impl fmt::Display for AudioPcmWorkerJoinError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "PCM worker completion observation failed: {self:?}"
        )
    }
}

impl Error for AudioPcmWorkerJoinError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPcmWorkerCompletionError {
    Join(AudioPcmWorkerJoinError),
    /// This future already delivered its terminal result once.
    AlreadyTaken,
    /// MAX_PCM_COMPLETION_WAITERS futures are already registered (or registration ids are
    /// exhausted); this future registered nothing and may be polled again later.
    WaiterLimit,
}

/// Concurrently registered completion waiters per worker.
pub const MAX_PCM_COMPLETION_WAITERS: usize = 8;

impl fmt::Display for AudioPcmWorkerCompletionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Join(source) => write!(formatter, "PCM worker completion failed: {source}"),
            Self::AlreadyTaken => formatter.write_str("PCM completion already delivered"),
            Self::WaiterLimit => formatter.write_str("PCM completion waiter limit reached"),
        }
    }
}

impl Error for AudioPcmWorkerCompletionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Join(source) => Some(source),
            Self::AlreadyTaken | Self::WaiterLimit => None,
        }
    }
}

/// Completion waiters are keyed by checked nonreused registration ids so a dropped observer
/// removes only its own waker; at most MAX_PCM_COMPLETION_WAITERS are registered at once.
#[derive(Default)]
struct ThreadState {
    returned: bool,
    joined: Option<Result<(), AudioPcmWorkerJoinError>>,
    next_waiter: u64,
    wakers: Vec<(u64, Waker)>,
}

struct ThreadObservation {
    handle: Mutex<Option<JoinHandle<()>>>,
    state: Mutex<ThreadState>,
}

impl ThreadObservation {
    fn join(&self, handle: JoinHandle<()>) -> Result<(), AudioPcmWorkerJoinError> {
        let result = handle
            .join()
            .map(drop)
            .map_err(|_| AudioPcmWorkerJoinError::WorkerPanicked);
        let wakers = {
            let mut state = lock(&self.state);
            state.joined = Some(result);
            std::mem::take(&mut state.wakers)
        };
        wakers
            .into_iter()
            .for_each(|(_, waker)| wake_isolated(waker));
        result
    }
}

// Signals completion observers once the worker body has returned or unwound.
struct WorkerReturn(Arc<ThreadObservation>);

impl Drop for WorkerReturn {
    fn drop(&mut self) {
        let wakers = {
            let mut state = lock(&self.0.state);
            state.returned = true;
            std::mem::take(&mut state.wakers)
        };
        wakers
            .into_iter()
            .for_each(|(_, waker)| wake_isolated(waker));
    }
}

/// Resolves once the worker thread has been joined; it joins only after the worker body has
/// returned, so polling never waits on live driver calls.
pub struct AudioPcmWorkerCompletionFuture {
    observation: Arc<ThreadObservation>,
    waiter: Option<u64>,
    taken: bool,
}

impl AudioPcmWorkerCompletionFuture {
    fn unregister(&mut self) {
        let Some(id) = self.waiter.take() else {
            return;
        };
        let removed = {
            let mut state = lock(&self.observation.state);
            state
                .wakers
                .iter()
                .position(|(waiter, _)| *waiter == id)
                .map(|index| state.wakers.remove(index))
        };
        drop_isolated(removed);
    }
}

impl Drop for AudioPcmWorkerCompletionFuture {
    fn drop(&mut self) {
        self.unregister();
    }
}

impl Future for AudioPcmWorkerCompletionFuture {
    type Output = Result<(), AudioPcmWorkerCompletionError>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if this.taken {
            return Poll::Ready(Err(AudioPcmWorkerCompletionError::AlreadyTaken));
        }
        let observation = this.observation.clone();
        let (returned, previous) = {
            let mut state = lock(&observation.state);
            if let Some(result) = state.joined {
                drop(state);
                this.taken = true;
                this.unregister();
                return Poll::Ready(result.map_err(AudioPcmWorkerCompletionError::Join));
            }
            let slot = this
                .waiter
                .and_then(|id| state.wakers.iter_mut().find(|(waiter, _)| *waiter == id));
            let previous = match slot {
                Some((_, waker)) if waker.will_wake(context.waker()) => None,
                Some((_, waker)) => Some(std::mem::replace(waker, context.waker().clone())),
                None => {
                    let next = state.next_waiter.checked_add(1);
                    let (Some(next), true) =
                        (next, state.wakers.len() < MAX_PCM_COMPLETION_WAITERS)
                    else {
                        return Poll::Ready(Err(AudioPcmWorkerCompletionError::WaiterLimit));
                    };
                    let id = state.next_waiter;
                    state.next_waiter = next;
                    state.wakers.push((id, context.waker().clone()));
                    this.waiter = Some(id);
                    None
                }
            };
            (state.returned, previous)
        };
        drop_isolated(previous);
        // A missing handle means another observer is joining and will wake this future.
        let handle = if returned {
            lock(&observation.handle).take()
        } else {
            None
        };
        let Some(handle) = handle else {
            return Poll::Pending;
        };
        this.taken = true;
        let result = observation
            .join(handle)
            .map_err(AudioPcmWorkerCompletionError::Join);
        this.unregister();
        Poll::Ready(result)
    }
}

struct Owner {
    shared: Arc<Shared>,
    observation: Arc<ThreadObservation>,
}

impl Drop for Owner {
    fn drop(&mut self) {
        stop(&self.shared, Failure::OwnerDropped);
    }
}

/// Owning admission for one persistent PCM worker; queued/running storage is bounded. Scheduling
/// allocates/locks (not realtime); last-owner shutdown detaches without joining blocked drivers.
#[derive(Clone)]
pub struct AudioPcmWorker {
    owner: Arc<Owner>,
}

/// Weak admission handle for callbacks without keeping a PCM worker alive.
#[derive(Clone)]
pub struct WeakAudioPcmWorker {
    owner: Weak<Owner>,
}

impl WeakAudioPcmWorker {
    pub fn upgrade(&self) -> Option<AudioPcmWorker> {
        self.owner.upgrade().map(|owner| AudioPcmWorker { owner })
    }
}

/// Paired native devices from the caller's worker-side factory; both descriptors move into one
/// serialized worker. Card association is checked, not persistent identity.
pub struct AudioPcmWorkerDevices {
    pub pcm: AudioPcmDevice,
    pub control: AudioControlDevice,
}

/// Original failure from one explicit paired-device factory.
#[derive(Debug)]
pub enum AudioPcmWorkerDeviceFactoryError {
    Pcm(AudioPcmError),
    Control(AudioDeviceError),
}

impl fmt::Display for AudioPcmWorkerDeviceFactoryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pcm(source) => write!(formatter, "PCM device factory: {source}"),
            Self::Control(source) => write!(formatter, "PCM control factory: {source}"),
        }
    }
}

impl Error for AudioPcmWorkerDeviceFactoryError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Pcm(source) => Some(source),
            Self::Control(source) => Some(source),
        }
    }
}

type DeviceFactory = Box<
    dyn FnOnce() -> Result<
            (AudioPcmDevice, Option<AudioControlDevice>),
            AudioPcmWorkerDeviceFactoryError,
        > + Send,
>;

fn pcm_factory(
    factory: impl FnOnce() -> Result<AudioPcmDevice, AudioPcmError> + Send + 'static,
) -> DeviceFactory {
    Box::new(move || {
        factory()
            .map(|device| (device, None))
            .map_err(AudioPcmWorkerDeviceFactoryError::Pcm)
    })
}

fn paired_factory(
    factory: impl FnOnce() -> Result<AudioPcmWorkerDevices, AudioPcmWorkerDeviceFactoryError>
    + Send
    + 'static,
) -> DeviceFactory {
    Box::new(move || factory().map(|devices| (devices.pcm, Some(devices.control))))
}

impl AudioPcmWorker {
    pub(crate) fn same_owner(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.owner, &other.owner)
    }

    /// Start an exact-endpoint interleaved worker after pure validation; factory and configure
    /// run only on the worker thread.
    pub fn new(
        endpoint: AudioPcmEndpoint,
        configuration: AudioPcmRequest,
        factory: impl FnOnce() -> Result<AudioPcmDevice, AudioPcmError> + Send + 'static,
    ) -> Result<Self, AudioPcmWorkerCreateError> {
        Self::create(
            endpoint,
            configuration,
            AudioPcmAccess::RwInterleaved,
            None,
            false,
            pcm_factory(factory),
        )
    }

    /// Own both descriptors on one worker; no prepare or route selection is inferred.
    pub fn new_with_controls(
        endpoint: AudioPcmEndpoint,
        configuration: AudioPcmRequest,
        factory: impl FnOnce() -> Result<AudioPcmWorkerDevices, AudioPcmWorkerDeviceFactoryError>
        + Send
        + 'static,
    ) -> Result<Self, AudioPcmWorkerCreateError> {
        Self::create(
            endpoint,
            configuration,
            AudioPcmAccess::RwInterleaved,
            None,
            true,
            paired_factory(factory),
        )
    }

    /// Exact access negotiation; no flattening, conversion or automatic prepare/start.
    pub fn new_with_access(
        endpoint: AudioPcmEndpoint,
        configuration: AudioPcmRequest,
        access: AudioPcmAccess,
        factory: impl FnOnce() -> Result<AudioPcmDevice, AudioPcmError> + Send + 'static,
    ) -> Result<Self, AudioPcmWorkerCreateError> {
        Self::create(
            endpoint,
            configuration,
            access,
            None,
            false,
            pcm_factory(factory),
        )
    }

    /// Selects monotonic timestamps before configuration; old protocols fail initialization.
    pub fn new_with_access_and_timestamps(
        endpoint: AudioPcmEndpoint,
        configuration: AudioPcmRequest,
        access: AudioPcmAccess,
        clock: AudioPcmTimestampClock,
        factory: impl FnOnce() -> Result<AudioPcmDevice, AudioPcmError> + Send + 'static,
    ) -> Result<Self, AudioPcmWorkerCreateError> {
        Self::create(
            endpoint,
            configuration,
            access,
            Some(clock),
            false,
            pcm_factory(factory),
        )
    }

    pub fn new_with_controls_and_access(
        endpoint: AudioPcmEndpoint,
        configuration: AudioPcmRequest,
        access: AudioPcmAccess,
        factory: impl FnOnce() -> Result<AudioPcmWorkerDevices, AudioPcmWorkerDeviceFactoryError>
        + Send
        + 'static,
    ) -> Result<Self, AudioPcmWorkerCreateError> {
        Self::create(
            endpoint,
            configuration,
            access,
            None,
            true,
            paired_factory(factory),
        )
    }

    pub fn new_with_controls_access_and_timestamps(
        endpoint: AudioPcmEndpoint,
        configuration: AudioPcmRequest,
        access: AudioPcmAccess,
        clock: AudioPcmTimestampClock,
        factory: impl FnOnce() -> Result<AudioPcmWorkerDevices, AudioPcmWorkerDeviceFactoryError>
        + Send
        + 'static,
    ) -> Result<Self, AudioPcmWorkerCreateError> {
        Self::create(
            endpoint,
            configuration,
            access,
            Some(clock),
            true,
            paired_factory(factory),
        )
    }

    fn create(
        endpoint: AudioPcmEndpoint,
        configuration: AudioPcmRequest,
        access: AudioPcmAccess,
        clock: Option<AudioPcmTimestampClock>,
        controls_enabled: bool,
        factory: DeviceFactory,
    ) -> Result<Self, AudioPcmWorkerCreateError> {
        if endpoint.card_index > MAX_AUDIO_PCM_CARD_INDEX
            || endpoint.device_index > MAX_AUDIO_PCM_DEVICE_INDEX
        {
            return Err(AudioPcmWorkerCreateError::InvalidEndpoint {
                endpoint,
                configuration,
            });
        }
        if let Err(source) = configuration.validate() {
            return Err(AudioPcmWorkerCreateError::InvalidConfiguration {
                configuration,
                source,
            });
        }
        let streaming_wake =
            streaming::Wake::new().map_err(AudioPcmWorkerCreateError::Readiness)?;
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue {
                pending: VecDeque::new(),
                running: None,
                outstanding: 0,
                next_id: 0,
                initialized: false,
                failure: None,
            }),
            ready: Condvar::new(),
            endpoint,
            format: configuration.format,
            access,
            channels: configuration.positions.len(),
            positions: configuration.positions.clone(),
            buffer_frames: configuration.buffer_frames,
            controls_enabled,
            streaming_wake,
            admission: Arc::new(admission::Admission::new()),
        });
        let observation = Arc::new(ThreadObservation {
            handle: Mutex::new(None),
            state: Mutex::new(ThreadState::default()),
        });
        let owner = Arc::new(Owner {
            shared: shared.clone(),
            observation: observation.clone(),
        });
        let handle = thread::Builder::new()
            .name("hex-toolkit-pcm-device".to_owned())
            .spawn(move || {
                let _return = WorkerReturn(observation);
                run_worker(shared, configuration, clock, factory);
            })
            .map_err(AudioPcmWorkerCreateError::Spawn)?;
        *lock(&owner.observation.handle) = Some(handle);
        Ok(Self { owner })
    }

    pub fn downgrade(&self) -> WeakAudioPcmWorker {
        WeakAudioPcmWorker {
            owner: Arc::downgrade(&self.owner),
        }
    }

    /// Close admission and cancel queued requests, returning exact buffers in Cancelled outcomes;
    /// dispatched calls continue. Repeated calls keep the first terminal reason.
    pub fn request_shutdown(&self) {
        stop(&self.owner.shared, Failure::Shutdown);
    }

    /// Await admission closure, independent of thread completion; preserves the first reason.
    pub fn admission_closed(&self) -> AudioPcmWorkerClosedFuture {
        AudioPcmWorkerClosedFuture::new(self.owner.shared.admission.clone())
    }

    /// Await joined thread completion. Success proves local thread exit only.
    pub fn completion(&self) -> AudioPcmWorkerCompletionFuture {
        AudioPcmWorkerCompletionFuture {
            observation: self.owner.observation.clone(),
            waiter: None,
            taken: false,
        }
    }

    /// Join an already-finished thread without waiting on live driver calls; false means native
    /// work is still running.
    pub fn try_join(&self) -> Result<bool, AudioPcmWorkerJoinError> {
        let observation = &self.owner.observation;
        if let Some(result) = lock(&observation.state).joined {
            return result.map(|()| true);
        }
        let handle = {
            let mut handle = lock(&observation.handle);
            match handle.as_ref() {
                None => return Err(AudioPcmWorkerJoinError::Busy),
                Some(running) if !running.is_finished() => return Ok(false),
                Some(_) => handle.take().expect("finished worker handle"),
            }
        };
        observation.join(handle).map(|()| true)
    }

    /// Read scheduling state without querying the native device.
    pub fn status(&self) -> AudioPcmWorkerStatus {
        let queue = lock(&self.owner.shared.queue);
        AudioPcmWorkerStatus {
            state: if queue.failure.is_some() {
                AudioPcmWorkerState::Closed
            } else if queue.initialized {
                AudioPcmWorkerState::Ready
            } else {
                AudioPcmWorkerState::Starting
            },
            queued: queue.pending.len(),
            running: usize::from(queue.running.is_some()),
            outstanding: queue.outstanding,
        }
    }

    /// Validate input against this immutable session without reserving queue space.
    pub fn validate_request(
        &self,
        request: &AudioPcmWorkerRequest,
    ) -> Result<(), AudioPcmRejection> {
        validate_request(&self.owner.shared, request)
    }

    /// Admit one owned request or return it unchanged on rejection. The driver never runs here.
    pub fn submit(
        &self,
        request: AudioPcmWorkerRequest,
    ) -> Result<AudioPcmFuture, AudioPcmSubmissionError> {
        self.submit_work(request, None)
    }

    /// Feed sample storage through readiness-driven suffix calls; needs explicit Running state.
    /// A running request owns the FIFO, so cancel/shutdown is the interrupt path.
    pub fn submit_streaming(
        &self,
        request: AudioPcmWorkerRequest,
    ) -> Result<AudioPcmStreamingFuture, AudioPcmSubmissionError> {
        let Some(frames) = streaming::request_frames(&request, self.owner.shared.channels) else {
            return Err(AudioPcmSubmissionError {
                request,
                reason: AudioPcmRejection::NotSampleRequest,
            });
        };
        let state = Arc::new(streaming::State::new(frames));
        self.submit_work(request, Some(state.clone()))
            .map(|inner| AudioPcmStreamingFuture::new(inner, state))
    }

    fn submit_work(
        &self,
        request: AudioPcmWorkerRequest,
        streaming: Option<Arc<streaming::State>>,
    ) -> Result<AudioPcmFuture, AudioPcmSubmissionError> {
        if let Err(reason) = validate_request(&self.owner.shared, &request) {
            return Err(AudioPcmSubmissionError { request, reason });
        }
        let completion = Arc::new(Mutex::new(Completion {
            result: None,
            taken: false,
            waker: None,
        }));
        let id = {
            let mut queue = lock(&self.owner.shared.queue);
            if let Some(failure) = &queue.failure {
                return Err(AudioPcmSubmissionError {
                    request,
                    reason: failure.rejection(),
                });
            }
            if queue.outstanding >= MAX_AUDIO_PCM_REQUESTS {
                return Err(AudioPcmSubmissionError {
                    request,
                    reason: AudioPcmRejection::Backpressure,
                });
            }
            queue.next_id += 1;
            queue.outstanding += 1;
            let id = queue.next_id;
            queue.pending.push_back(WorkItem {
                id,
                request,
                completion: completion.clone(),
                streaming,
            });
            id
        };
        self.owner.shared.ready.notify_one();
        Ok(AudioPcmFuture {
            id,
            shared: Arc::downgrade(&self.owner.shared),
            completion,
        })
    }
}

fn valid_floats(samples: &[f32]) -> bool {
    samples
        .iter()
        .all(|sample| sample.is_finite() && (-1.0..=1.0).contains(sample))
}

fn validate_request(
    shared: &Shared,
    request: &AudioPcmWorkerRequest,
) -> Result<(), AudioPcmRejection> {
    use AudioPcmDirection::{Capture, Playback};
    use AudioPcmFormat::{FloatLe, Signed16Le, Signed24Le, Signed24PackedLe, Signed32Le};
    use AudioPcmWorkerRequest as R;
    let controls = || {
        if shared.controls_enabled {
            Ok(())
        } else {
            Err(AudioPcmRejection::ControlsUnavailable)
        }
    };
    let interface = |id: &AudioControlId, expected| {
        controls()?;
        if id.interface() == expected {
            Ok(())
        } else {
            Err(AudioPcmRejection::UnsupportedControlInterface)
        }
    };
    let samples = |length, direction, format| validate_samples(shared, length, direction, format);
    let planes =
        |planes: &[usize], direction, format| validate_planes(shared, planes, direction, format);
    match request {
        R::ControlCardInfo
        | R::ListControls
        | R::ReadChannelMap { .. }
        | R::ReadPcmEld { .. }
        | R::ListPcmEndpoints
        | R::PcmEndpointInfo { .. }
        | R::SubscribeEvents(_) => controls(),
        R::ReadEvents { limit } => {
            controls()?;
            if (1..=MAX_AUDIO_CONTROL_EVENTS).contains(limit) {
                Ok(())
            } else {
                Err(AudioPcmRejection::InvalidEventLimit)
            }
        }
        R::ReadJack(id) => interface(id, AudioControlInterface::Card),
        R::ControlInfo(id)
        | R::ReadControl(id)
        | R::ChangeControlLock { id, .. }
        | R::ReadControlTlv(id)
        | R::EnumeratedItem { id, .. } => interface(id, AudioControlInterface::Mixer),
        R::ReadChannelMapTlv(id) | R::ReadAssociatedChannelMapTlv { id, .. } => {
            interface(id, AudioControlInterface::Pcm)
        }
        R::WriteMixerControl { id, values } => {
            interface(id, AudioControlInterface::Mixer)?;
            let length = match values {
                AudioControlValues::Boolean(values) => values.len(),
                AudioControlValues::Integer(values) => values.len(),
                AudioControlValues::Enumerated(values) => values.len(),
            };
            if length != 0 && length <= MAX_AUDIO_CONTROL_VALUES {
                Ok(())
            } else {
                Err(AudioPcmRejection::InvalidControlValues)
            }
        }
        R::SetChannelMap { positions, .. } => {
            controls()?;
            if positions.len() == shared.channels {
                Ok(())
            } else {
                Err(AudioPcmRejection::InvalidChannelMap)
            }
        }
        R::RefineCapabilities(query) => {
            if query.endpoint != shared.endpoint {
                return Err(AudioPcmRejection::WrongEndpoint);
            }
            query
                .validate()
                .map_err(|_| AudioPcmRejection::InvalidCapabilityQuery)
        }
        R::MoveApplicationPointer { kind, frames } => kind
            .validate(shared.endpoint.direction, *frames, shared.buffer_frames)
            .map_err(|source| match source {
                AudioPcmError::WrongDirection => AudioPcmRejection::WrongDirection,
                _ => AudioPcmRejection::InvalidBuffer,
            }),
        R::ChannelLayout(channel) => validate_channel_layout(*channel, shared.channels)
            .map_err(|_| AudioPcmRejection::InvalidChannel),
        R::SetSoftwareThresholds(request) => request
            .validate(shared.buffer_frames)
            .map_err(|_| AudioPcmRejection::InvalidSoftwareThresholds),
        R::Info
        | R::Prepare
        | R::Start
        | R::DropStream
        | R::ResetPosition
        | R::QueryPointers(_)
        | R::Status
        | R::Delay
        | R::StatusExt(_)
        | R::Drain
        | R::Resume
        | R::Pause(_) => Ok(()),
        R::WriteFloat(buffer) => {
            samples(buffer.len(), Playback, FloatLe)?;
            if valid_floats(buffer) {
                Ok(())
            } else {
                Err(AudioPcmRejection::InvalidSamples)
            }
        }
        R::ReadFloat(buffer) => samples(buffer.len(), Capture, FloatLe),
        R::WriteInteger(buffer) => samples(buffer.len(), Playback, Signed16Le),
        R::ReadInteger(buffer) => samples(buffer.len(), Capture, Signed16Le),
        R::WriteInteger32(buffer) => samples(buffer.len(), Playback, Signed32Le),
        R::ReadInteger32(buffer) => samples(buffer.len(), Capture, Signed32Le),
        R::WritePadded24(buffer) => samples(buffer.len(), Playback, Signed24Le),
        R::ReadPadded24(buffer) => samples(buffer.len(), Capture, Signed24Le),
        R::WritePacked24(buffer) => samples(buffer.len(), Playback, Signed24PackedLe),
        R::ReadPacked24(buffer) => samples(buffer.len(), Capture, Signed24PackedLe),
        R::WriteFloatPlanar(buffer) => {
            planes(&lengths(buffer), Playback, FloatLe)?;
            if buffer.iter().all(|plane| valid_floats(plane)) {
                Ok(())
            } else {
                Err(AudioPcmRejection::InvalidSamples)
            }
        }
        R::ReadFloatPlanar(buffer) => planes(&lengths(buffer), Capture, FloatLe),
        R::WriteIntegerPlanar(buffer) => planes(&lengths(buffer), Playback, Signed16Le),
        R::ReadIntegerPlanar(buffer) => planes(&lengths(buffer), Capture, Signed16Le),
        R::WriteInteger32Planar(buffer) => planes(&lengths(buffer), Playback, Signed32Le),
        R::ReadInteger32Planar(buffer) => planes(&lengths(buffer), Capture, Signed32Le),
        R::WritePadded24Planar(buffer) => planes(&lengths(buffer), Playback, Signed24Le),
        R::ReadPadded24Planar(buffer) => planes(&lengths(buffer), Capture, Signed24Le),
        R::WritePacked24Planar(buffer) => planes(&lengths(buffer), Playback, Signed24PackedLe),
        R::ReadPacked24Planar(buffer) => planes(&lengths(buffer), Capture, Signed24PackedLe),
    }
}

fn lengths<T>(planes: &[Vec<T>]) -> Vec<usize> {
    planes.iter().map(Vec::len).collect()
}

fn validate_shape(
    shared: &Shared,
    direction: AudioPcmDirection,
    format: AudioPcmFormat,
) -> Result<(), AudioPcmRejection> {
    if direction != shared.endpoint.direction {
        return Err(AudioPcmRejection::WrongDirection);
    }
    if format != shared.format {
        return Err(AudioPcmRejection::WrongFormat);
    }
    Ok(())
}

fn validate_samples(
    shared: &Shared,
    length: usize,
    direction: AudioPcmDirection,
    format: AudioPcmFormat,
) -> Result<(), AudioPcmRejection> {
    validate_shape(shared, direction, format)?;
    if !matches!(
        shared.access,
        AudioPcmAccess::RwInterleaved | AudioPcmAccess::MmapInterleaved
    ) {
        return Err(AudioPcmRejection::WrongAccess);
    }
    if length > MAX_PCM_FRAMES * shared.channels || length % shared.channels != 0 {
        return Err(AudioPcmRejection::InvalidBuffer);
    }
    Ok(())
}

fn validate_planes(
    shared: &Shared,
    lengths: &[usize],
    direction: AudioPcmDirection,
    format: AudioPcmFormat,
) -> Result<(), AudioPcmRejection> {
    validate_shape(shared, direction, format)?;
    if shared.access != AudioPcmAccess::RwNonInterleaved {
        return Err(AudioPcmRejection::WrongAccess);
    }
    let frames = *lengths.first().ok_or(AudioPcmRejection::InvalidBuffer)?;
    if lengths.len() != shared.channels
        || frames > MAX_PCM_FRAMES
        || lengths.iter().any(|length| *length != frames)
    {
        return Err(AudioPcmRejection::InvalidBuffer);
    }
    Ok(())
}

// Stack reborrows keep complete owned planes while submitting only a common frame suffix.
fn playback_planes<T, R>(
    planes: &[Vec<T>],
    offset: usize,
    operation: impl FnOnce(&[&[T]]) -> R,
) -> Result<R, AudioPcmError> {
    if planes.len() > MAX_PCM_STREAM_CHANNELS || planes.iter().any(|plane| offset > plane.len()) {
        return Err(AudioPcmError::InvalidBuffer);
    }
    let mut slices: [&[T]; MAX_PCM_STREAM_CHANNELS] = [&[]; MAX_PCM_STREAM_CHANNELS];
    for (slice, plane) in slices.iter_mut().zip(planes) {
        *slice = &plane[offset..];
    }
    Ok(operation(&slices[..planes.len()]))
}

fn capture_planes<T, R>(
    planes: &mut [Vec<T>],
    offset: usize,
    operation: impl FnOnce(&mut [&mut [T]]) -> R,
) -> Result<R, AudioPcmError> {
    if planes.len() > MAX_PCM_STREAM_CHANNELS || planes.iter().any(|plane| offset > plane.len()) {
        return Err(AudioPcmError::InvalidBuffer);
    }
    let count = planes.len();
    let mut slices: [&mut [T]; MAX_PCM_STREAM_CHANNELS] =
        std::array::from_fn(|_| Default::default());
    for (slice, plane) in slices.iter_mut().zip(planes.iter_mut()) {
        *slice = &mut plane[offset..];
    }
    Ok(operation(&mut slices[..count]))
}

/// Transfer the planar suffix starting at frame_offset of a planar sample request.
pub(super) fn transfer_planar(
    stream: &mut AudioPcmStream,
    request: &mut AudioPcmWorkerRequest,
    frame_offset: usize,
) -> Result<AudioPcmTransfer, AudioPcmError> {
    use AudioPcmWorkerRequest as R;
    match request {
        R::WriteFloatPlanar(planes) => playback_planes(planes, frame_offset, |planes| {
            stream.write_f32_planar(planes)
        })?,
        R::ReadFloatPlanar(planes) => capture_planes(planes, frame_offset, |planes| {
            stream.read_f32_planar(planes)
        })?,
        R::WriteIntegerPlanar(planes) => playback_planes(planes, frame_offset, |planes| {
            stream.write_i16_planar(planes)
        })?,
        R::ReadIntegerPlanar(planes) => capture_planes(planes, frame_offset, |planes| {
            stream.read_i16_planar(planes)
        })?,
        R::WriteInteger32Planar(planes) => playback_planes(planes, frame_offset, |planes| {
            stream.write_i32_planar(planes)
        })?,
        R::ReadInteger32Planar(planes) => capture_planes(planes, frame_offset, |planes| {
            stream.read_i32_planar(planes)
        })?,
        R::WritePadded24Planar(planes) => playback_planes(planes, frame_offset, |planes| {
            stream.write_s24_le_planar(planes)
        })?,
        R::ReadPadded24Planar(planes) => capture_planes(planes, frame_offset, |planes| {
            stream.read_s24_le_planar(planes)
        })?,
        R::WritePacked24Planar(planes) => playback_planes(planes, frame_offset, |planes| {
            stream.write_s24_3le_planar(planes)
        })?,
        R::ReadPacked24Planar(planes) => capture_planes(planes, frame_offset, |planes| {
            stream.read_s24_3le_planar(planes)
        })?,
        _ => Err(AudioPcmError::InvalidBuffer),
    }
}

/// Move the planes of a planar sample request into its reply with the transfer outcome.
pub(super) fn reply_planar(
    request: &mut AudioPcmWorkerRequest,
    outcome: Result<AudioPcmTransfer, AudioPcmError>,
) -> Result<AudioPcmWorkerReply, AudioPcmError> {
    use AudioPcmDirection::{Capture, Playback};
    use AudioPcmWorkerReply as P;
    use AudioPcmWorkerRequest as R;
    macro_rules! reply {
        ($variant:ident, $planes:expr, $direction:expr) => {
            Ok(P::$variant {
                direction: $direction,
                planes: std::mem::take($planes),
                outcome,
            })
        };
    }
    match request {
        R::WriteFloatPlanar(planes) => reply!(FloatPlanarTransferred, planes, Playback),
        R::ReadFloatPlanar(planes) => reply!(FloatPlanarTransferred, planes, Capture),
        R::WriteIntegerPlanar(planes) => reply!(IntegerPlanarTransferred, planes, Playback),
        R::ReadIntegerPlanar(planes) => reply!(IntegerPlanarTransferred, planes, Capture),
        R::WriteInteger32Planar(planes) => reply!(Integer32PlanarTransferred, planes, Playback),
        R::ReadInteger32Planar(planes) => reply!(Integer32PlanarTransferred, planes, Capture),
        R::WritePadded24Planar(planes) => reply!(Padded24PlanarTransferred, planes, Playback),
        R::ReadPadded24Planar(planes) => reply!(Padded24PlanarTransferred, planes, Capture),
        R::WritePacked24Planar(planes) => reply!(Packed24PlanarTransferred, planes, Playback),
        R::ReadPacked24Planar(planes) => reply!(Packed24PlanarTransferred, planes, Capture),
        _ => Err(AudioPcmError::InvalidBuffer),
    }
}

// Admission already refused control requests on workers without a control descriptor.
fn paired(
    control: &mut Option<AudioControlDevice>,
) -> Result<&mut AudioControlDevice, AudioPcmError> {
    control.as_mut().ok_or(AudioPcmError::InvalidConfiguration)
}

fn execute(
    stream: &mut AudioPcmStream,
    control: &mut Option<AudioControlDevice>,
    request: &mut AudioPcmWorkerRequest,
) -> Result<AudioPcmWorkerReply, AudioPcmError> {
    use AudioPcmDirection::{Capture, Playback};
    use AudioPcmWorkerReply as P;
    use AudioPcmWorkerRequest as R;
    macro_rules! transfer {
        ($variant:ident, $buffer:expr, $call:ident, $direction:expr) => {{
            let outcome = stream.$call($buffer);
            Ok(P::$variant {
                direction: $direction,
                buffer: std::mem::take($buffer),
                outcome,
            })
        }};
    }
    match request {
        R::ControlCardInfo => {
            let control = paired(control)?;
            Ok(P::ControlCardInfo {
                card: control.card_info().clone(),
                protocol: control.protocol(),
                source: control.event_source(),
            })
        }
        R::ListControls => Ok(P::Controls(paired(control)?.list_controls())),
        R::ListPcmEndpoints => {
            let control = paired(control)?;
            Ok(P::PcmEndpoints {
                source: control.event_source(),
                outcome: control.list_pcm_endpoints(),
            })
        }
        R::PcmEndpointInfo { id, subdevice } => {
            let control = paired(control)?;
            Ok(P::PcmEndpointInfo {
                id: *id,
                subdevice: *subdevice,
                source: control.event_source(),
                outcome: control.pcm_endpoint_info(id, *subdevice),
            })
        }
        R::ControlInfo(id) => Ok(P::ControlInfo {
            id: *id,
            outcome: paired(control)?.control_info(id),
        }),
        R::ChangeControlLock { id, action } => Ok(P::ControlLock {
            id: *id,
            action: *action,
            outcome: paired(control)?.change_control_lock(id, *action),
        }),
        R::EnumeratedItem { id, index } => Ok(P::EnumeratedItem {
            id: *id,
            index: *index,
            outcome: paired(control)?.enumerated_item(id, *index),
        }),
        R::ReadControlTlv(id) => Ok(P::ControlTlv {
            id: *id,
            outcome: paired(control)?.read_control_tlv(id),
        }),
        R::ReadChannelMapTlv(id) => Ok(P::ChannelMapTlv {
            id: *id,
            outcome: paired(control)?.read_channel_map_tlv(id),
        }),
        R::ReadAssociatedChannelMapTlv {
            id,
            control_subdevice,
        } => {
            let control = paired(control)?;
            let source = control.event_source();
            let association =
                AudioControlPcmAssociation::from_pcm_info(stream.info(), *control_subdevice);
            let channels = stream.config().channels;
            let outcome = control.read_channel_map_tlv(id).and_then(|tlv| {
                tlv.qualify_pcm_association(source, id, association, channels)
                    .map(|()| tlv)
            });
            Ok(P::AssociatedChannelMapTlv { id: *id, outcome })
        }
        R::ReadJack(id) => Ok(P::JackObserved {
            id: *id,
            outcome: paired(control)?.read_jack(id),
        }),
        R::ReadControl(id) => Ok(P::ControlRead {
            id: *id,
            outcome: paired(control)?.read_control(id),
        }),
        R::WriteMixerControl { id, values } => {
            let outcome = paired(control)?.write_control(id, values);
            let requested = std::mem::replace(values, AudioControlValues::Boolean(Vec::new()));
            Ok(P::MixerControlWritten {
                id: *id,
                requested,
                outcome,
            })
        }
        R::SubscribeEvents(enabled) => {
            let control = paired(control)?;
            let outcome = control
                .set_events_subscribed(*enabled)
                .map(|()| control.events_subscribed());
            Ok(P::EventsSubscribed {
                requested: *enabled,
                outcome,
            })
        }
        R::ReadEvents { limit } => Ok(P::EventsRead {
            limit: *limit,
            outcome: paired(control)?.read_events(*limit),
        }),
        R::ReadChannelMap {
            id,
            control_subdevice,
        } => {
            let association =
                AudioControlPcmAssociation::from_pcm_info(stream.info(), *control_subdevice);
            Ok(P::ChannelMapObserved(
                paired(control)?.read_channel_map(id, association),
            ))
        }
        R::ReadPcmEld {
            id,
            control_subdevice,
        } => {
            let association =
                AudioControlPcmAssociation::from_pcm_info(stream.info(), *control_subdevice);
            Ok(P::PcmEldObserved(
                paired(control)?.read_pcm_eld(id, association),
            ))
        }
        R::SetChannelMap {
            id,
            control_subdevice,
            positions,
        } => {
            let outcome =
                stream.set_channel_map(paired(control)?, id, *control_subdevice, positions);
            Ok(P::ChannelMapWritten {
                id: *id,
                control_subdevice: *control_subdevice,
                positions: std::mem::take(positions),
                outcome,
            })
        }
        R::RefineCapabilities(query) => stream.refine_capabilities(*query).map(P::Capabilities),
        R::Info => Ok(P::Info {
            info: stream.info().clone(),
            protocol: stream.protocol(),
            config: stream.config().clone(),
            software_parameters: stream.software_parameters(),
        }),
        R::Prepare => stream.prepare().map(|()| P::Prepared),
        R::Start => stream.start().map(|()| P::Started),
        R::DropStream => stream.drop_stream().map(|()| P::StreamDropped),
        R::ResetPosition => stream.reset_position().map(|()| P::PositionReset),
        R::MoveApplicationPointer { kind, frames } => stream
            .move_application_pointer(*kind, *frames)
            .map(P::PointerMoved),
        R::SetSoftwareThresholds(request) => stream
            .set_software_thresholds(*request)
            .map(|()| P::SoftwareUpdated),
        R::ChannelLayout(channel) => stream
            .channel_layout(*channel)
            .map(P::ChannelLayoutObserved),
        R::QueryPointers(query) => stream.query_pointers(*query).map(P::PointersObserved),
        R::Status => stream.status().map(P::StatusObserved),
        R::Delay => stream.delay().map(P::DelayObserved),
        R::StatusExt(request) => stream.status_ext(*request).map(P::TimestampObserved),
        R::Drain => stream.drain_nonblocking().map(P::DrainObserved),
        R::Resume => stream.resume().map(P::ResumeObserved),
        R::Pause(paused) => stream.pause(*paused).map(P::PauseObserved),
        R::WriteFloatPlanar(_)
        | R::ReadFloatPlanar(_)
        | R::WriteIntegerPlanar(_)
        | R::ReadIntegerPlanar(_)
        | R::WriteInteger32Planar(_)
        | R::ReadInteger32Planar(_)
        | R::WritePadded24Planar(_)
        | R::ReadPadded24Planar(_)
        | R::WritePacked24Planar(_)
        | R::ReadPacked24Planar(_) => {
            let outcome = transfer_planar(stream, request, 0);
            reply_planar(request, outcome)
        }
        R::WriteFloat(buffer) => transfer!(FloatTransferred, buffer, write_f32, Playback),
        R::ReadFloat(buffer) => transfer!(FloatTransferred, buffer, read_f32, Capture),
        R::WriteInteger(buffer) => transfer!(IntegerTransferred, buffer, write_i16, Playback),
        R::ReadInteger(buffer) => transfer!(IntegerTransferred, buffer, read_i16, Capture),
        R::WriteInteger32(buffer) => transfer!(Integer32Transferred, buffer, write_i32, Playback),
        R::ReadInteger32(buffer) => transfer!(Integer32Transferred, buffer, read_i32, Capture),
        R::WritePadded24(buffer) => transfer!(Padded24Transferred, buffer, write_s24_le, Playback),
        R::ReadPadded24(buffer) => transfer!(Padded24Transferred, buffer, read_s24_le, Capture),
        R::WritePacked24(buffer) => transfer!(Packed24Transferred, buffer, write_s24_3le, Playback),
        R::ReadPacked24(buffer) => transfer!(Packed24Transferred, buffer, read_s24_3le, Capture),
    }
}

fn initialize(
    shared: &Shared,
    configuration: AudioPcmRequest,
    clock: Option<AudioPcmTimestampClock>,
    factory: DeviceFactory,
) -> Result<(AudioPcmStream, Option<AudioControlDevice>), AudioPcmWorkerDeviceFactoryError> {
    let (device, control) = factory()?;
    if device.info().endpoint != shared.endpoint {
        return Err(AudioPcmWorkerDeviceFactoryError::Pcm(
            AudioPcmError::IdentityChanged,
        ));
    }
    if control
        .as_ref()
        .is_some_and(|control| control.card_info().card_index != shared.endpoint.card_index)
    {
        return Err(AudioPcmWorkerDeviceFactoryError::Control(
            AudioDeviceError::ChannelMapAssociationMismatch,
        ));
    }
    let stream = match clock {
        Some(clock) => {
            device.configure_with_access_and_timestamps(configuration, shared.access, clock)
        }
        None => device.configure_with_access(configuration, shared.access),
    }
    .map_err(AudioPcmWorkerDeviceFactoryError::Pcm)?;
    Ok((stream, control))
}

// Unwinds are caught at this thread boundary so a panic cannot strand queued or running futures.
fn run_worker(
    shared: Arc<Shared>,
    configuration: AudioPcmRequest,
    clock: Option<AudioPcmTimestampClock>,
    factory: DeviceFactory,
) {
    // A last-owner drop observed before this dispatch suppresses initialization.
    if lock(&shared.queue).failure.is_some() {
        return;
    }
    let initialized = catch_unwind(AssertUnwindSafe(|| {
        initialize(&shared, configuration, clock, factory)
    }));
    let (mut stream, mut control) = match initialized {
        Ok(Ok(devices)) => devices,
        Ok(Err(AudioPcmWorkerDeviceFactoryError::Pcm(source))) => {
            return stop(&shared, Failure::Initialization(Arc::new(source)));
        }
        Ok(Err(AudioPcmWorkerDeviceFactoryError::Control(source))) => {
            return stop(&shared, Failure::ControlInitialization(Arc::new(source)));
        }
        Err(_) => return stop(&shared, Failure::Panicked),
    };
    {
        let mut queue = lock(&shared.queue);
        if queue.failure.is_some() {
            return;
        }
        queue.initialized = true;
    }
    loop {
        let WorkItem {
            id,
            mut request,
            completion,
            streaming,
        } = {
            let mut queue = lock(&shared.queue);
            loop {
                if queue.failure.is_some() {
                    return;
                }
                if let Some(item) = queue.pending.pop_front() {
                    break item;
                }
                queue = shared
                    .ready
                    .wait(queue)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        };
        lock(&shared.queue).running = Some(id);
        // Borrow, not consume, owned buffers so a panic keeps the original storage.
        let result = catch_unwind(AssertUnwindSafe(|| match streaming.as_deref() {
            Some(state) => streaming::execute(&shared, state, &mut stream, &mut request),
            None => execute(&mut stream, &mut control, &mut request),
        }));
        {
            let mut queue = lock(&shared.queue);
            queue.running = None;
            queue.outstanding -= 1;
        }
        match result {
            Ok(Ok(reply)) => finish(&completion, Ok(reply)),
            Ok(Err(source)) => finish(
                &completion,
                Err(AudioPcmWorkerError::Device { request, source }),
            ),
            Err(_) => {
                // Close admission first so no newly submitted item escapes failure cleanup.
                stop(&shared, Failure::Panicked);
                finish(
                    &completion,
                    Err(AudioPcmWorkerError::WorkerPanicked {
                        request,
                        dispatched: true,
                    }),
                );
                return;
            }
        }
    }
}

/// Owned future with once-only result transfer and weak scheduling ownership. Cancellation removes
/// only queued work; a dispatched operation returns its outcome; drop cannot undo effects.
pub struct AudioPcmFuture {
    id: u64,
    shared: Weak<Shared>,
    completion: Arc<Mutex<Completion>>,
}

impl AudioPcmFuture {
    /// Cancel only while queued; the future then returns its unchanged request.
    /// Running/completed items return false, without modifying native stream state.
    pub fn cancel(&self) -> bool {
        let Some(shared) = self.shared.upgrade() else {
            return false;
        };
        let item = {
            let mut queue = lock(&shared.queue);
            let Some(index) = queue.pending.iter().position(|item| item.id == self.id) else {
                return false;
            };
            queue.outstanding -= 1;
            queue.pending.remove(index)
        };
        let Some(item) = item else {
            return false;
        };
        finish(
            &item.completion,
            Err(AudioPcmWorkerError::Cancelled {
                request: item.request,
            }),
        );
        true
    }
}

impl Future for AudioPcmFuture {
    type Output = Result<AudioPcmWorkerReply, AudioPcmWorkerError>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let mut completion = lock(&self.completion);
        if completion.taken {
            return Poll::Ready(Err(AudioPcmWorkerError::AlreadyTaken));
        }
        if let Some(result) = completion.result.take() {
            completion.taken = true;
            let waker = completion.waker.take();
            drop(completion);
            drop_isolated(waker);
            return Poll::Ready(result);
        }
        let previous = if completion
            .waker
            .as_ref()
            .is_none_or(|waker| !waker.will_wake(context.waker()))
        {
            completion.waker.replace(context.waker().clone())
        } else {
            None
        };
        drop(completion);
        drop_isolated(previous);
        Poll::Pending
    }
}

impl Drop for AudioPcmFuture {
    // Queued cancellation runs before the caller waker is released, so a hostile waker drop
    // cannot leave this request queued.
    fn drop(&mut self) {
        let waker = lock(&self.completion).waker.take();
        self.cancel();
        drop_isolated(waker);
    }
}
