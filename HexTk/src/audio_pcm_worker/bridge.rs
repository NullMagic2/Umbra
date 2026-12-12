//! Module: hex_toolkit::audio_pcm_worker::bridge
//! Purpose: Bridge a notified SPSC ring to float or normalized integer native transfers.
//! Created: 2026-10-05
//! Architecture: One lazy future owns a ring endpoint and one native batch with weak worker
//! admission. Ring-side samples stay normalized interleaved f32 and are coded into reusable
//! native storage (interleaved or planar). Static/ramp processing keeps raw samples; ramp
//! commits use accepted playback or published capture prefixes. Optional rational conversion
//! keeps its history. Caller prepare/prefill/start remain explicit; acceptance is not audibility.
use super::notified::{PcmNotifiedConsumer, PcmNotifiedProducer};
use super::{
    AudioPcmFuture, AudioPcmRejection, AudioPcmStreamingCompletion, AudioPcmStreamingFailure,
    AudioPcmStreamingFuture, AudioPcmStreamingTermination, AudioPcmSubmissionError, AudioPcmWorker,
    AudioPcmWorkerClosedFuture, AudioPcmWorkerError, AudioPcmWorkerReply, AudioPcmWorkerRequest,
    WeakAudioPcmWorker,
};
use crate::audio::ChannelPosition;
use crate::audio_pcm::{
    AUDIO_PCM_PACKED24_SAMPLE_BYTES, AudioPcmAccess, AudioPcmDirection, AudioPcmEndpoint,
    AudioPcmFormat,
};
use crate::audio_process::{
    MAX_PCM_RAMP_FRAMES, PcmIntegerEncoder, PcmProcessingError, PcmProcessingPlan,
    PcmRampProcessor, PcmRampRetargetError, PcmRampSnapshot, PcmRampTransactionError,
};
use crate::audio_resample::{
    PcmResampleBlocked, PcmResampleError, PcmResampleOutput, PcmResampleProgress, PcmResampleState,
    PcmResampler,
};
use crate::audio_stream::PcmStreamError;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

type Packed24 = [u8; AUDIO_PCM_PACKED24_SAMPLE_BYTES];
use AudioPcmWorkerRequest as R;

/// Native sample type coded from or to normalized f32. Integer formats use asymmetric full
/// scale (2^(bits-1) negative, 2^(bits-1)-1 positive), ties away, no dither or clipping.
trait Sample: Copy + Default {
    fn encode(value: f32, encoder: Option<PcmIntegerEncoder>) -> Self;
    fn decode(self, bits: u32) -> f32;
}

fn scale(value: i32, bits: u32) -> f32 {
    // Sign-extend the low significant bits; padded S24 ignores its opaque upper byte.
    let value = (value << (32 - bits)) >> (32 - bits);
    let negative = (1u64 << (bits - 1)) as f64;
    (f64::from(value) / if value < 0 { negative } else { negative - 1.0 }) as f32
}

impl Sample for f32 {
    fn encode(value: f32, _: Option<PcmIntegerEncoder>) -> Self {
        value
    }
    fn decode(self, _: u32) -> f32 {
        self
    }
}

impl Sample for i16 {
    fn encode(value: f32, encoder: Option<PcmIntegerEncoder>) -> Self {
        encoder.expect("integer encoder").encode(value) as i16
    }
    fn decode(self, bits: u32) -> f32 {
        scale(i32::from(self), bits)
    }
}

impl Sample for i32 {
    fn encode(value: f32, encoder: Option<PcmIntegerEncoder>) -> Self {
        encoder.expect("integer encoder").encode(value)
    }
    fn decode(self, bits: u32) -> f32 {
        scale(self, bits)
    }
}

impl Sample for Packed24 {
    fn encode(value: f32, encoder: Option<PcmIntegerEncoder>) -> Self {
        let bytes = encoder
            .expect("integer encoder")
            .encode(value)
            .to_le_bytes();
        [bytes[0], bytes[1], bytes[2]]
    }
    fn decode(self, bits: u32) -> f32 {
        scale(i32::from_le_bytes([self[0], self[1], self[2], 0]), bits)
    }
}

fn encode_interleaved<T: Sample>(
    output: &mut Vec<T>,
    input: &[f32],
    encoder: Option<PcmIntegerEncoder>,
) {
    output.clear();
    output.extend(input.iter().map(|&value| T::encode(value, encoder)));
}

fn encode_planar<T: Sample>(
    planes: &mut [Vec<T>],
    input: &[f32],
    encoder: Option<PcmIntegerEncoder>,
) {
    let channels = planes.len();
    for (channel, plane) in planes.iter_mut().enumerate() {
        plane.clear();
        plane.extend(
            input
                .iter()
                .skip(channel)
                .step_by(channels)
                .map(|&value| T::encode(value, encoder)),
        );
    }
}

fn decode_interleaved<T: Sample>(input: &[T], output: &mut Vec<f32>, samples: usize, bits: u32) {
    output.clear();
    output.extend(
        input[..samples.min(input.len())]
            .iter()
            .map(|sample| sample.decode(bits)),
    );
}

fn decode_planar<T: Sample>(planes: &[Vec<T>], output: &mut Vec<f32>, frames: usize, bits: u32) {
    output.clear();
    let frames = planes.iter().map(Vec::len).min().unwrap_or(0).min(frames);
    for frame in 0..frames {
        output.extend(planes.iter().map(|plane| plane[frame].decode(bits)));
    }
}

fn resize<T: Sample>(buffer: &mut Vec<T>, length: usize) {
    buffer.resize(length, T::default());
}

// Runs one generic body per sample request variant; $other handles non-sample requests.
macro_rules! request_samples {
    ($request:expr, |$buffer:ident| $interleaved:expr, |$planes:ident| $planar:expr, $other:expr) => {
        match $request {
            R::WriteFloat($buffer) | R::ReadFloat($buffer) => $interleaved,
            R::WriteInteger($buffer) | R::ReadInteger($buffer) => $interleaved,
            R::WriteInteger32($buffer)
            | R::ReadInteger32($buffer)
            | R::WritePadded24($buffer)
            | R::ReadPadded24($buffer) => $interleaved,
            R::WritePacked24($buffer) | R::ReadPacked24($buffer) => $interleaved,
            R::WriteFloatPlanar($planes) | R::ReadFloatPlanar($planes) => $planar,
            R::WriteIntegerPlanar($planes) | R::ReadIntegerPlanar($planes) => $planar,
            R::WriteInteger32Planar($planes)
            | R::ReadInteger32Planar($planes)
            | R::WritePadded24Planar($planes)
            | R::ReadPadded24Planar($planes) => $planar,
            R::WritePacked24Planar($planes) | R::ReadPacked24Planar($planes) => $planar,
            _ => $other,
        }
    };
}

macro_rules! reply_samples {
    ($reply:expr, |$buffer:ident| $interleaved:expr, |$planes:ident| $planar:expr, $other:expr) => {
        match $reply {
            AudioPcmWorkerReply::FloatTransferred {
                buffer: $buffer, ..
            } => $interleaved,
            AudioPcmWorkerReply::IntegerTransferred {
                buffer: $buffer, ..
            } => $interleaved,
            AudioPcmWorkerReply::Integer32Transferred {
                buffer: $buffer, ..
            }
            | AudioPcmWorkerReply::Padded24Transferred {
                buffer: $buffer, ..
            } => $interleaved,
            AudioPcmWorkerReply::Packed24Transferred {
                buffer: $buffer, ..
            } => $interleaved,
            AudioPcmWorkerReply::FloatPlanarTransferred {
                planes: $planes, ..
            } => $planar,
            AudioPcmWorkerReply::IntegerPlanarTransferred {
                planes: $planes, ..
            } => $planar,
            AudioPcmWorkerReply::Integer32PlanarTransferred {
                planes: $planes, ..
            }
            | AudioPcmWorkerReply::Padded24PlanarTransferred {
                planes: $planes, ..
            } => $planar,
            AudioPcmWorkerReply::Packed24PlanarTransferred {
                planes: $planes, ..
            } => $planar,
            _ => $other,
        }
    };
}

fn native_request(
    format: AudioPcmFormat,
    planar: bool,
    direction: AudioPcmDirection,
    channels: usize,
    frames: usize,
) -> AudioPcmWorkerRequest {
    let playback = direction == AudioPcmDirection::Playback;
    let samples = channels * frames;
    macro_rules! make {
        ($write:ident, $read:ident, $value:expr) => {
            if playback {
                R::$write($value)
            } else {
                R::$read($value)
            }
        };
    }
    match (format, planar) {
        (AudioPcmFormat::FloatLe, false) => make!(WriteFloat, ReadFloat, vec![0.0; samples]),
        (AudioPcmFormat::Signed16Le, false) => make!(WriteInteger, ReadInteger, vec![0; samples]),
        (AudioPcmFormat::Signed32Le, false) => {
            make!(WriteInteger32, ReadInteger32, vec![0; samples])
        }
        (AudioPcmFormat::Signed24Le, false) => make!(WritePadded24, ReadPadded24, vec![0; samples]),
        (AudioPcmFormat::Signed24PackedLe, false) => make!(
            WritePacked24,
            ReadPacked24,
            vec![Packed24::default(); samples]
        ),
        (AudioPcmFormat::FloatLe, true) => make!(
            WriteFloatPlanar,
            ReadFloatPlanar,
            vec![vec![0.0; frames]; channels]
        ),
        (AudioPcmFormat::Signed16Le, true) => make!(
            WriteIntegerPlanar,
            ReadIntegerPlanar,
            vec![vec![0; frames]; channels]
        ),
        (AudioPcmFormat::Signed32Le, true) => make!(
            WriteInteger32Planar,
            ReadInteger32Planar,
            vec![vec![0; frames]; channels]
        ),
        (AudioPcmFormat::Signed24Le, true) => make!(
            WritePadded24Planar,
            ReadPadded24Planar,
            vec![vec![0; frames]; channels]
        ),
        (AudioPcmFormat::Signed24PackedLe, true) => make!(
            WritePacked24Planar,
            ReadPacked24Planar,
            vec![vec![Packed24::default(); frames]; channels]
        ),
    }
}

// Moves sample storage out of a transfer reply into the matching reusable request.
fn reclaim(reply: AudioPcmWorkerReply) -> Option<AudioPcmWorkerRequest> {
    use AudioPcmWorkerReply as A;
    macro_rules! pair {
        ($direction:expr, $value:expr, $write:ident, $read:ident) => {
            if $direction == AudioPcmDirection::Playback {
                R::$write($value)
            } else {
                R::$read($value)
            }
        };
    }
    Some(match reply {
        A::FloatTransferred {
            direction, buffer, ..
        } => pair!(direction, buffer, WriteFloat, ReadFloat),
        A::IntegerTransferred {
            direction, buffer, ..
        } => pair!(direction, buffer, WriteInteger, ReadInteger),
        A::Integer32Transferred {
            direction, buffer, ..
        } => pair!(direction, buffer, WriteInteger32, ReadInteger32),
        A::Padded24Transferred {
            direction, buffer, ..
        } => pair!(direction, buffer, WritePadded24, ReadPadded24),
        A::Packed24Transferred {
            direction, buffer, ..
        } => pair!(direction, buffer, WritePacked24, ReadPacked24),
        A::FloatPlanarTransferred {
            direction, planes, ..
        } => pair!(direction, planes, WriteFloatPlanar, ReadFloatPlanar),
        A::IntegerPlanarTransferred {
            direction, planes, ..
        } => pair!(direction, planes, WriteIntegerPlanar, ReadIntegerPlanar),
        A::Integer32PlanarTransferred {
            direction, planes, ..
        } => pair!(direction, planes, WriteInteger32Planar, ReadInteger32Planar),
        A::Padded24PlanarTransferred {
            direction, planes, ..
        } => pair!(direction, planes, WritePadded24Planar, ReadPadded24Planar),
        A::Packed24PlanarTransferred {
            direction, planes, ..
        } => pair!(direction, planes, WritePacked24Planar, ReadPacked24Planar),
        _ => return None,
    })
}

// Whether a sample transfer reply carries a successful last native outcome.
fn reply_succeeded(reply: &AudioPcmWorkerReply) -> bool {
    use AudioPcmWorkerReply as A;
    match reply {
        A::FloatTransferred { outcome, .. }
        | A::IntegerTransferred { outcome, .. }
        | A::Integer32Transferred { outcome, .. }
        | A::Padded24Transferred { outcome, .. }
        | A::Packed24Transferred { outcome, .. }
        | A::FloatPlanarTransferred { outcome, .. }
        | A::IntegerPlanarTransferred { outcome, .. }
        | A::Integer32PlanarTransferred { outcome, .. }
        | A::Padded24PlanarTransferred { outcome, .. }
        | A::Packed24PlanarTransferred { outcome, .. } => outcome.is_ok(),
        _ => false,
    }
}

fn error_request(error: &AudioPcmWorkerError) -> Option<&AudioPcmWorkerRequest> {
    match error {
        AudioPcmWorkerError::Device { request, .. }
        | AudioPcmWorkerError::Cancelled { request }
        | AudioPcmWorkerError::WorkerDropped { request }
        | AudioPcmWorkerError::InitializationFailed { request, .. }
        | AudioPcmWorkerError::ControlInitializationFailed { request, .. }
        | AudioPcmWorkerError::WorkerPanicked { request, .. } => Some(request),
        AudioPcmWorkerError::AlreadyTaken => None,
    }
}

fn significant_bits(format: AudioPcmFormat) -> u32 {
    match format {
        AudioPcmFormat::FloatLe | AudioPcmFormat::Signed32Le => i32::BITS,
        AudioPcmFormat::Signed16Le => i16::BITS,
        AudioPcmFormat::Signed24Le | AudioPcmFormat::Signed24PackedLe => {
            AUDIO_PCM_PACKED24_SAMPLE_BYTES as u32 * u8::BITS
        }
    }
}

/// Rejected converter admission retains the converter and leaves the bridge intact.
pub struct AudioPcmBridgeResampleEnableError {
    pub converter: PcmResampler,
    pub reason: AudioPcmBridgeResampleEnableReason,
}

/// Preconditions for optional conversion before any bridge polling.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPcmBridgeResampleEnableReason {
    /// The lazy bridge has already been polled.
    AlreadyPolled,
    AlreadyEnabled,
    /// Exact named channel order differs from the ring.
    ChannelMapMismatch,
    /// Converter is not a fresh Open converter with zero input/output counts.
    ConverterAlreadyUsed,
    /// Native and ring normalized samples require explicit ClampNormalized.
    ClampRequired,
}

impl std::fmt::Display for AudioPcmBridgeResampleEnableError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "PCM bridge conversion rejected: {:?}",
            self.reason
        )
    }
}

impl std::fmt::Debug for AudioPcmBridgeResampleEnableError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AudioPcmBridgeResampleEnableError")
            .field("reason", &self.reason)
            .finish_non_exhaustive()
    }
}

impl std::error::Error for AudioPcmBridgeResampleEnableError {}

/// Advanced converter plus its conversion-side samples at termination. Playback's side buffer
/// holds ring-rate input, capture's holds converted output awaiting publication.
pub struct AudioPcmBridgeResampleRecovery {
    pub converter: PcmResampler,
    pub side_buffer: Vec<f32>,
    pub side_offset_frames: usize,
    pub side_pending_frames: usize,
    /// Playback producer closure or explicit capture EOF was observed.
    pub input_closed: bool,
}

impl std::fmt::Debug for AudioPcmBridgeResampleRecovery {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AudioPcmBridgeResampleRecovery")
            .field("side_offset_frames", &self.side_offset_frames)
            .field("side_pending_frames", &self.side_pending_frames)
            .field("input_closed", &self.input_closed)
            .finish_non_exhaustive()
    }
}

struct BridgeResample {
    converter: PcmResampler,
    side_buffer: Vec<f32>,
    /// Consumed prefix of the conversion input (playback side buffer or capture primary buffer).
    source_offset: usize,
    source_frames: usize,
    /// Capture output frames in side_buffer awaiting publication.
    destination_frames: usize,
    needs_input: bool,
    input_closed: bool,
}

impl BridgeResample {
    fn note(&mut self, progress: PcmResampleProgress) {
        self.source_offset += progress.input_consumed;
        self.needs_input = progress.blocked == PcmResampleBlocked::Input;
    }

    // Zero output without input progress, padding or a legitimate input wait is a stall.
    fn stalled(&self, progress: PcmResampleProgress) -> bool {
        progress.input_consumed == 0
            && progress.padding_frames_added == 0
            && !(self.needs_input && self.source_offset == self.source_frames)
    }
}

/// Live plan replacement failed without changing the scheduled or active plan.
#[derive(Debug)]
pub struct AudioPcmBridgeProcessingPlanError {
    pub requested: Option<PcmProcessingPlan>,
    pub reason: AudioPcmBridgeProcessingPlanReason,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPcmBridgeProcessingPlanReason {
    /// Plan positions differ from this exact interleaved ring order.
    ChannelMapMismatch,
    /// The terminal bridge already transferred its resources.
    Finished,
    /// Ramp mode requires an explicit complete target, never bypass.
    RampRequiresPlan,
}

impl std::fmt::Display for AudioPcmBridgeProcessingPlanError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "PCM bridge processing-plan replacement failed: {:?}",
            self.reason
        )
    }
}

impl std::error::Error for AudioPcmBridgeProcessingPlanError {}

/// Rejected ramp admission; bridge state and samples are intact.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPcmBridgeRampEnableError {
    /// A complete plan must already be installed explicitly.
    PlanRequired,
    /// The installed plan differs from the ring's exact named channel map.
    ChannelMapMismatch,
    /// Duration exceeds MAX_PCM_RAMP_FRAMES; zero means immediate gain.
    DurationTooLong,
    /// The bridge has already been polled.
    AlreadyPolled,
    AlreadyEnabled,
}

impl std::fmt::Display for AudioPcmBridgeRampEnableError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "PCM bridge ramp rejected: {self:?}")
    }
}

impl std::error::Error for AudioPcmBridgeRampEnableError {}

struct BridgeRamp {
    processor: PcmRampProcessor,
    duration_frames: u64,
}

/// Exactly one unique normalized-float ring endpoint transferred into the native bridge.
#[derive(Debug)]
pub enum AudioPcmBridgeEndpoint {
    Playback(PcmNotifiedConsumer),
    Capture(PcmNotifiedProducer),
}

impl AudioPcmBridgeEndpoint {
    pub fn direction(&self) -> AudioPcmDirection {
        match self {
            Self::Playback(_) => AudioPcmDirection::Playback,
            Self::Capture(_) => AudioPcmDirection::Capture,
        }
    }

    /// Exact caller-declared interleaved order, checked against accepted PCM Info.
    pub fn channels(&self) -> &[ChannelPosition] {
        match self {
            Self::Playback(endpoint) => endpoint.channels(),
            Self::Capture(endpoint) => endpoint.channels(),
        }
    }

    pub fn capacity_frames(&self) -> usize {
        match self {
            Self::Playback(endpoint) => endpoint.capacity_frames(),
            Self::Capture(endpoint) => endpoint.capacity_frames(),
        }
    }

    fn clear_waiter(&mut self) {
        match self {
            Self::Playback(endpoint) => endpoint.clear_waiter(),
            Self::Capture(endpoint) => endpoint.clear_waiter(),
        }
    }
}

/// Construction rejection, retaining the unique endpoint without native work.
#[derive(Debug)]
pub struct AudioPcmBridgeCreateError {
    pub endpoint: AudioPcmBridgeEndpoint,
    pub reason: AudioPcmBridgeCreateReason,
}

#[derive(Clone, Debug)]
pub enum AudioPcmBridgeCreateReason {
    /// Batch must contain one through endpoint capacity complete frames.
    InvalidBatch,
    /// Worker format/direction/buffer validation rejected this request shape.
    Worker(AudioPcmRejection),
}

impl std::fmt::Display for AudioPcmBridgeCreateError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "PCM bridge construction failed: {:?}",
            self.reason
        )
    }
}

impl std::error::Error for AudioPcmBridgeCreateError {}

/// Aggregate accounting; transport, native and usable frames remain distinct.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AudioPcmBridgeProgress {
    pub playback_frames_dequeued: u64,
    pub native_frames_confirmed: u64,
    /// Confirmed playback or validated capture prefix frames; not audible frames.
    pub native_frames_validated: u64,
    pub capture_frames_published: u64,
    pub completed_batches: u64,
    /// Frames processed once by an installed plan.
    pub processing_frames: u64,
}

/// Reason a bridge stopped without claiming native draining or hardware silence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPcmBridgeStop {
    /// Producer closed; all input (and any converter tail) was accepted natively. No DRAIN.
    PlaybackProducerDrained,
    CaptureConsumerClosed,
    /// Caller sealed capture input; usable frames and any converter tail were published.
    CaptureInputEnded,
    /// Explicit cancellation stopped later operations after awaiting an active batch.
    Cancelled,
}

/// Last native operation owner retained at termination, with its original diagnostics.
#[derive(Debug)]
pub enum AudioPcmBridgeStorage {
    NativeCompletion(AudioPcmStreamingCompletion),
    NativeFailure(AudioPcmStreamingFailure),
    AdmissionFailure(AudioPcmSubmissionError),
}

/// Recoverable endpoint, ring-side samples and the known pending frame range.
#[derive(Debug)]
pub struct AudioPcmBridgeRecovery {
    pub endpoint: AudioPcmBridgeEndpoint,
    /// Normalized interleaved batch: raw dequeued (or converted) playback samples, or decoded
    /// native capture samples before processing.
    pub buffer: Vec<f32>,
    /// Unaccepted playback or unpublished capture frames in buffer.
    pub pending_offset_frames: usize,
    pub pending_frames: usize,
    pub storage: Option<AudioPcmBridgeStorage>,
    pub progress: AudioPcmBridgeProgress,
    pub plan: Option<PcmProcessingPlan>,
    /// Ramp processor with any unresolved preview retired at its confirmed prefix.
    pub ramp: Option<PcmRampProcessor>,
    pub resampling: Option<AudioPcmBridgeResampleRecovery>,
}

#[derive(Debug)]
pub struct AudioPcmBridgeCompletion {
    pub reason: AudioPcmBridgeStop,
    pub recovery: AudioPcmBridgeRecovery,
}

/// Failure cause; native diagnostics stay in the recovery storage.
#[derive(Debug)]
pub enum AudioPcmBridgeFailureCause {
    /// Playback sample outside finite minus one through one before coding.
    InvalidSample {
        sample_index: usize,
        value: f32,
    },
    /// Accepted format, access, rate, positions or precision differ from the bridge.
    ConfigurationMismatch,
    /// Sample admission was rejected; the rejection is in recovery storage.
    Admission,
    InitialAdmission(AudioPcmSubmissionError),
    /// Native batch stopped early; the original result is in recovery storage.
    NativeBoundary,
    /// Unexpected reply kind or invalid captured float content.
    MalformedCompletion,
    /// Initial Info failed.
    Worker(AudioPcmWorkerError),
    WorkerClosed,
    AdmissionClosed(AudioPcmRejection),
    Ring(PcmStreamError),
    Processing(PcmProcessingError),
    RampRetarget(PcmRampRetargetError),
    RampTransaction(PcmRampTransactionError),
    Resampling(PcmResampleError),
    /// A conversion step made no sample or input progress.
    ResamplingNoProgress,
}

#[derive(Debug)]
pub enum AudioPcmBridgeFailure {
    Failed {
        cause: AudioPcmBridgeFailureCause,
        recovery: AudioPcmBridgeRecovery,
    },
    /// This future already transferred its terminal resources.
    AlreadyTaken,
}

impl std::fmt::Display for AudioPcmBridgeFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed { cause, .. } => write!(formatter, "PCM bridge stopped: {cause:?}"),
            Self::AlreadyTaken => formatter.write_str("PCM bridge result already transferred"),
        }
    }
}

impl std::error::Error for AudioPcmBridgeFailure {}

struct StopSignal {
    cancelled: AtomicBool,
    capture_end: AtomicBool,
    finished: AtomicBool,
    waker: Mutex<Option<Waker>>,
}

impl StopSignal {
    fn raise(&self, flag: &AtomicBool) -> bool {
        if self.finished.load(Ordering::Acquire) || flag.swap(true, Ordering::AcqRel) {
            return false;
        }
        let waker = super::lock(&self.waker).take();
        if let Some(waker) = waker {
            waker.wake();
        }
        true
    }
}

/// Cloneable capture EOF signal: new reads stop and an existing read is cancelled cooperatively.
#[derive(Clone)]
pub struct AudioPcmBridgeCaptureEnd {
    signal: Arc<StopSignal>,
}

impl AudioPcmBridgeCaptureEnd {
    /// Latch EOF once and wake the bridge; true is a request, not completion.
    pub fn finish(&self) -> bool {
        self.signal.raise(&self.signal.capture_end)
    }
}

/// Cloneable cancellation signal; active kernel calls can win the race and polling afterwards
/// awaits the existing batch outcome.
#[derive(Clone)]
pub struct AudioPcmBridgeCancellation {
    signal: Arc<StopSignal>,
}

impl AudioPcmBridgeCancellation {
    /// True means this call was the first request, not that native operations stopped.
    pub fn cancel(&self) -> bool {
        self.signal.raise(&self.signal.cancelled)
    }
}

enum Phase {
    Initial,
    Info(AudioPcmFuture),
    Ready,
    Native(AudioPcmStreamingFuture),
    Publish,
    Done,
}

type BridgeOutput = Result<AudioPcmBridgeCompletion, AudioPcmBridgeFailure>;

/// Lazy float or normalized-integer bridge; prepare/prefill/start are explicit and native
/// backpressure returns an owned failure. Drop forfeits recovery.
pub struct AudioPcmBridgeFuture {
    endpoint: Option<AudioPcmBridgeEndpoint>,
    native_endpoint: AudioPcmEndpoint,
    worker: WeakAudioPcmWorker,
    closed: AudioPcmWorkerClosedFuture,
    signal: Arc<StopSignal>,
    phase: Phase,
    polled: bool,
    format: AudioPcmFormat,
    planar: bool,
    encoder: Option<PcmIntegerEncoder>,
    native: Option<AudioPcmWorkerRequest>,
    buffer: Vec<f32>,
    scratch: Vec<f32>,
    processed: bool,
    chunk_frames: usize,
    channels: usize,
    pending_offset: usize,
    pending_frames: usize,
    eof_read_cancelled: bool,
    progress: AudioPcmBridgeProgress,
    stop: Option<AudioPcmBridgeStop>,
    plan: Option<PcmProcessingPlan>,
    batch_plan: Option<PcmProcessingPlan>,
    ramp: Option<BridgeRamp>,
    resampling: Option<BridgeResample>,
}

impl AudioPcmBridgeFuture {
    /// Interleaved FLOAT_LE bridge; lazy Info checks accepted positions before any ring access.
    pub fn new(
        worker: &AudioPcmWorker,
        endpoint: AudioPcmBridgeEndpoint,
        chunk_frames: usize,
    ) -> Result<Self, AudioPcmBridgeCreateError> {
        Self::with_format(
            worker,
            endpoint,
            chunk_frames,
            AudioPcmFormat::FloatLe,
            false,
        )
    }

    /// Bridge using an explicit native format and interleaved or planar transport. Integer
    /// formats require full significant bits in the accepted configuration.
    pub fn with_format(
        worker: &AudioPcmWorker,
        endpoint: AudioPcmBridgeEndpoint,
        chunk_frames: usize,
        format: AudioPcmFormat,
        planar: bool,
    ) -> Result<Self, AudioPcmBridgeCreateError> {
        if chunk_frames == 0 || chunk_frames > endpoint.capacity_frames() {
            return Err(AudioPcmBridgeCreateError {
                endpoint,
                reason: AudioPcmBridgeCreateReason::InvalidBatch,
            });
        }
        let channels = endpoint.channels().len();
        let request = native_request(format, planar, endpoint.direction(), channels, chunk_frames);
        if let Err(reason) = worker.validate_request(&request) {
            return Err(AudioPcmBridgeCreateError {
                endpoint,
                reason: AudioPcmBridgeCreateReason::Worker(reason),
            });
        }
        Ok(Self {
            endpoint: Some(endpoint),
            native_endpoint: worker.owner.shared.endpoint,
            worker: worker.downgrade(),
            closed: worker.admission_closed(),
            signal: Arc::new(StopSignal {
                cancelled: AtomicBool::new(false),
                capture_end: AtomicBool::new(false),
                finished: AtomicBool::new(false),
                waker: Mutex::new(None),
            }),
            phase: Phase::Initial,
            polled: false,
            format,
            planar,
            encoder: PcmIntegerEncoder::new(format, significant_bits(format)),
            native: Some(request),
            buffer: Vec::with_capacity(chunk_frames * channels),
            scratch: Vec::new(),
            processed: false,
            chunk_frames,
            channels,
            pending_offset: 0,
            pending_frames: 0,
            eof_read_cancelled: false,
            progress: AudioPcmBridgeProgress::default(),
            stop: None,
            plan: None,
            batch_plan: None,
            ramp: None,
            resampling: None,
        })
    }

    pub fn cancellation(&self) -> AudioPcmBridgeCancellation {
        AudioPcmBridgeCancellation {
            signal: self.signal.clone(),
        }
    }

    /// Explicit capture EOF control; None for playback or a finished bridge.
    pub fn capture_input_end(&self) -> Option<AudioPcmBridgeCaptureEnd> {
        (!matches!(self.phase, Phase::Done)
            && self.native_endpoint.direction == AudioPcmDirection::Capture)
            .then(|| AudioPcmBridgeCaptureEnd {
                signal: self.signal.clone(),
            })
    }

    pub fn progress(&self) -> AudioPcmBridgeProgress {
        self.progress
    }

    /// Installs a fresh exact-map converter before the first poll; Info later verifies the
    /// native nominal rate. Rejection returns the converter.
    pub fn enable_resampling(
        &mut self,
        converter: PcmResampler,
    ) -> Result<(), AudioPcmBridgeResampleEnableError> {
        let reason = if self.polled {
            Some(AudioPcmBridgeResampleEnableReason::AlreadyPolled)
        } else if self.resampling.is_some() {
            Some(AudioPcmBridgeResampleEnableReason::AlreadyEnabled)
        } else if converter.channels() != self.endpoint.as_ref().expect("endpoint").channels() {
            Some(AudioPcmBridgeResampleEnableReason::ChannelMapMismatch)
        } else if converter.state() != PcmResampleState::Open
            || converter.input_frames() != 0
            || converter.output_frames() != 0
        {
            Some(AudioPcmBridgeResampleEnableReason::ConverterAlreadyUsed)
        } else if converter.config().output != PcmResampleOutput::ClampNormalized {
            Some(AudioPcmBridgeResampleEnableReason::ClampRequired)
        } else {
            None
        };
        if let Some(reason) = reason {
            return Err(AudioPcmBridgeResampleEnableError { converter, reason });
        }
        self.resampling = Some(BridgeResample {
            converter,
            side_buffer: Vec::new(),
            source_offset: 0,
            source_frames: 0,
            destination_frames: 0,
            needs_input: true,
            input_closed: false,
        });
        Ok(())
    }

    pub fn resampler(&self) -> Option<&PcmResampler> {
        self.resampling
            .as_ref()
            .map(|conversion| &conversion.converter)
    }

    /// The plan scheduled for the next batch; None is bypass.
    pub fn processing_plan(&self) -> Option<&PcmProcessingPlan> {
        self.plan.as_ref()
    }

    /// Enables gain ramps before the first poll; the installed plan seeds gains. Playback commits
    /// accepted native frames (native rate), capture commits published frames (ring rate).
    pub fn enable_ramp(
        &mut self,
        duration_frames: u64,
    ) -> Result<(), AudioPcmBridgeRampEnableError> {
        let channels = self.endpoint.as_ref().expect("endpoint").channels();
        let error = if self.polled {
            AudioPcmBridgeRampEnableError::AlreadyPolled
        } else if self.ramp.is_some() {
            AudioPcmBridgeRampEnableError::AlreadyEnabled
        } else if duration_frames > MAX_PCM_RAMP_FRAMES {
            AudioPcmBridgeRampEnableError::DurationTooLong
        } else {
            match &self.plan {
                None => AudioPcmBridgeRampEnableError::PlanRequired,
                Some(plan) if !plan.matches_channel_map(channels) => {
                    AudioPcmBridgeRampEnableError::ChannelMapMismatch
                }
                Some(plan) => {
                    self.ramp = Some(BridgeRamp {
                        processor: PcmRampProcessor::new(plan.clone()),
                        duration_frames,
                    });
                    return Ok(());
                }
            }
        };
        Err(error)
    }

    /// Committed ramp gains, excluding previewed samples of an outstanding batch.
    pub fn ramp_snapshot(&self) -> Option<PcmRampSnapshot> {
        self.ramp.as_ref().map(|ramp| ramp.processor.snapshot())
    }

    pub(super) fn binding_metadata(&self) -> Option<(AudioPcmEndpoint, &[ChannelPosition])> {
        self.endpoint
            .as_ref()
            .map(|endpoint| (self.native_endpoint, endpoint.channels()))
    }

    /// Replaces the next batch's plan and returns the previous one. None selects bypass, which
    /// ramp mode rejects.
    pub fn replace_processing_plan(
        &mut self,
        plan: Option<PcmProcessingPlan>,
    ) -> Result<Option<PcmProcessingPlan>, AudioPcmBridgeProcessingPlanError> {
        let reason = match &self.endpoint {
            None => Some(AudioPcmBridgeProcessingPlanReason::Finished),
            Some(_) if self.ramp.is_some() && plan.is_none() => {
                Some(AudioPcmBridgeProcessingPlanReason::RampRequiresPlan)
            }
            Some(endpoint)
                if plan
                    .as_ref()
                    .is_some_and(|plan| !plan.matches_channel_map(endpoint.channels())) =>
            {
                Some(AudioPcmBridgeProcessingPlanReason::ChannelMapMismatch)
            }
            Some(_) => None,
        };
        match reason {
            Some(reason) => Err(AudioPcmBridgeProcessingPlanError {
                requested: plan,
                reason,
            }),
            None => Ok(std::mem::replace(&mut self.plan, plan)),
        }
    }

    fn direction(&self) -> AudioPcmDirection {
        self.native_endpoint.direction
    }

    fn capture_end_requested(&self) -> bool {
        self.direction() == AudioPcmDirection::Capture
            && self.signal.capture_end.load(Ordering::Acquire)
    }

    fn observe_stop(&mut self) {
        if self.signal.cancelled.load(Ordering::Acquire) {
            self.stop = Some(AudioPcmBridgeStop::Cancelled);
        }
        if self.stop.is_none() {
            if let Some(AudioPcmBridgeEndpoint::Capture(endpoint)) = &self.endpoint {
                if matches!(
                    endpoint.writable_frames(),
                    Err(PcmStreamError::ConsumerClosed)
                ) {
                    self.stop = Some(AudioPcmBridgeStop::CaptureConsumerClosed);
                }
            }
        }
    }

    // Capture consumer closure must wake queued native work even behind blocked requests.
    fn watch_consumer(&mut self, context: &mut Context<'_>) {
        if let Some(AudioPcmBridgeEndpoint::Capture(endpoint)) = &mut self.endpoint {
            if endpoint.poll_consumer_closed(context).is_ready() && self.stop.is_none() {
                self.stop = Some(AudioPcmBridgeStop::CaptureConsumerClosed);
            }
        }
    }

    fn accepts(&self, reply: &AudioPcmWorkerReply) -> bool {
        let AudioPcmWorkerReply::Info { info, config, .. } = reply else {
            return false;
        };
        let access = if self.planar {
            config.access == AudioPcmAccess::RwNonInterleaved
        } else {
            matches!(
                config.access,
                AudioPcmAccess::RwInterleaved | AudioPcmAccess::MmapInterleaved
            )
        };
        let rate = self.resampling.as_ref().is_none_or(|conversion| {
            let rates = conversion.converter.config();
            config.rate
                == if self.direction() == AudioPcmDirection::Playback {
                    rates.destination_rate
                } else {
                    rates.source_rate
                }
        });
        access
            && rate
            && config.format == self.format
            && info.endpoint == self.native_endpoint
            && config.channels == self.channels
            && config.positions.as_slice() == self.endpoint.as_ref().expect("endpoint").channels()
            && (self.format == AudioPcmFormat::FloatLe
                || config.significant_bits == significant_bits(self.format))
    }

    // Static or previewed ramp processing into output; false means bypass.
    fn process(
        plan: Option<&PcmProcessingPlan>,
        ramp: &mut Option<BridgeRamp>,
        input: &[f32],
        output: &mut Vec<f32>,
    ) -> Result<bool, AudioPcmBridgeFailureCause> {
        let Some(plan) = plan else {
            return Ok(false);
        };
        if input.is_empty() {
            return Ok(false);
        }
        output.resize(input.len(), 0.0);
        match ramp {
            Some(ramp) => {
                let current = ramp.processor.snapshot();
                if current.target_plan().master_volume() != plan.master_volume()
                    || current.target_plan().channel_controls() != plan.channel_controls()
                {
                    ramp.processor
                        .retarget(plan.clone(), ramp.duration_frames)
                        .map_err(AudioPcmBridgeFailureCause::RampRetarget)?;
                }
                ramp.processor
                    .preview_into(input, output)
                    .map_err(AudioPcmBridgeFailureCause::RampTransaction)?;
            }
            None => {
                plan.process_into(input, output)
                    .map_err(AudioPcmBridgeFailureCause::Processing)?;
            }
        }
        Ok(true)
    }

    fn note_processed(&mut self, processed: bool, frames: usize) {
        self.processed = processed;
        if processed {
            self.progress.processing_frames += frames as u64;
        }
    }

    // Retires an outstanding preview at the committed prefix.
    fn reconcile_ramp(&mut self, committed: usize) -> Result<(), PcmRampTransactionError> {
        let Some(ramp) = &mut self.ramp else {
            return Ok(());
        };
        if !ramp.processor.has_pending_preview() {
            return Ok(());
        }
        if committed != 0 {
            ramp.processor.confirm_prefix(committed)?;
        }
        ramp.processor.abort_preview().map(drop)
    }

    fn pending_range(&self) -> (usize, usize) {
        match &self.resampling {
            Some(conversion) if self.direction() == AudioPcmDirection::Capture => (
                conversion.source_offset,
                conversion.source_frames - conversion.source_offset,
            ),
            _ => (
                self.pending_offset,
                self.pending_frames - self.pending_offset,
            ),
        }
    }

    fn end(
        &mut self,
        result: Result<AudioPcmBridgeStop, AudioPcmBridgeFailureCause>,
        storage: Option<AudioPcmBridgeStorage>,
    ) -> Poll<BridgeOutput> {
        let (pending_offset_frames, pending_frames) = self.pending_range();
        let direction = self.direction();
        self.phase = Phase::Done;
        self.closed.unregister();
        self.signal.finished.store(true, Ordering::Release);
        let waker = super::lock(&self.signal.waker).take();
        drop(waker);
        let mut endpoint = self
            .endpoint
            .take()
            .expect("terminal endpoint transferred once");
        endpoint.clear_waiter();
        let ramp = self.ramp.take().map(|mut ramp| {
            if ramp.processor.has_pending_preview() {
                let _ = ramp.processor.abort_preview();
            }
            ramp.processor
        });
        let resampling = self.resampling.take().map(|conversion| {
            let (side_offset_frames, side_pending_frames) =
                if direction == AudioPcmDirection::Playback {
                    (
                        conversion.source_offset,
                        conversion.source_frames - conversion.source_offset,
                    )
                } else {
                    (0, conversion.destination_frames)
                };
            AudioPcmBridgeResampleRecovery {
                converter: conversion.converter,
                side_buffer: conversion.side_buffer,
                side_offset_frames,
                side_pending_frames,
                input_closed: conversion.input_closed,
            }
        });
        let recovery = AudioPcmBridgeRecovery {
            endpoint,
            buffer: std::mem::take(&mut self.buffer),
            pending_offset_frames,
            pending_frames,
            storage,
            progress: self.progress,
            plan: self.plan.take(),
            ramp,
            resampling,
        };
        Poll::Ready(match result {
            Ok(reason) => Ok(AudioPcmBridgeCompletion { reason, recovery }),
            Err(cause) => Err(AudioPcmBridgeFailure::Failed { cause, recovery }),
        })
    }

    fn done(&mut self, reason: AudioPcmBridgeStop) -> Poll<BridgeOutput> {
        self.end(Ok(reason), None)
    }

    fn fail(&mut self, cause: AudioPcmBridgeFailureCause) -> Poll<BridgeOutput> {
        self.end(Err(cause), None)
    }

    // Selects the plan, codes playback samples and submits one native batch of pending frames.
    fn submit_batch(&mut self) -> Option<Poll<BridgeOutput>> {
        self.batch_plan = self.plan.clone();
        self.pending_offset = 0;
        self.processed = false;
        let Some(worker) = self.worker.upgrade() else {
            if self.direction() == AudioPcmDirection::Capture {
                self.pending_frames = 0;
            }
            return Some(self.fail(AudioPcmBridgeFailureCause::WorkerClosed));
        };
        let mut request = self.native.take().expect("reusable native storage");
        if self.direction() == AudioPcmDirection::Playback {
            let samples = &self.buffer[..self.pending_frames * self.channels];
            let processed = match Self::process(
                self.batch_plan.as_ref(),
                &mut self.ramp,
                samples,
                &mut self.scratch,
            ) {
                Ok(processed) => processed,
                Err(cause) => {
                    self.native = Some(request);
                    return Some(self.fail(cause));
                }
            };
            self.note_processed(processed, self.pending_frames);
            let samples = if processed {
                &self.scratch[..]
            } else {
                &self.buffer[..self.pending_frames * self.channels]
            };
            if let Some((sample_index, &value)) = samples
                .iter()
                .enumerate()
                .find(|(_, value)| !value.is_finite() || !(-1.0..=1.0).contains(*value))
            {
                self.native = Some(request);
                return Some(self.fail(AudioPcmBridgeFailureCause::InvalidSample {
                    sample_index,
                    value,
                }));
            }
            let encoder = self.encoder;
            request_samples!(
                &mut request,
                |buffer| encode_interleaved(buffer, samples, encoder),
                |planes| encode_planar(planes, samples, encoder),
                unreachable!("sample request")
            );
        } else {
            let (frames, length) = (self.pending_frames, self.pending_frames * self.channels);
            request_samples!(
                &mut request,
                |buffer| resize(buffer, length),
                |planes| for plane in planes.iter_mut() {
                    resize(plane, frames)
                },
                unreachable!("sample request")
            );
        }
        match worker.submit_streaming(request) {
            Ok(future) => {
                self.phase = Phase::Native(future);
                None
            }
            Err(error) => {
                if self.direction() == AudioPcmDirection::Capture {
                    self.pending_frames = 0;
                }
                Some(self.end(
                    Err(AudioPcmBridgeFailureCause::Admission),
                    Some(AudioPcmBridgeStorage::AdmissionFailure(error)),
                ))
            }
        }
    }

    fn native_result(
        &mut self,
        result: Result<AudioPcmStreamingCompletion, AudioPcmStreamingFailure>,
    ) -> Option<Poll<BridgeOutput>> {
        let (progress, succeeded) = match &result {
            Ok(completion) => (completion.progress, reply_succeeded(&completion.reply)),
            Err(failure) => (failure.progress, false),
        };
        self.progress.native_frames_confirmed += progress.confirmed_frames as u64;
        self.progress.native_frames_validated += progress.validated_frames as u64;
        self.progress.completed_batches += 1;
        let full = succeeded
            && progress.termination == AudioPcmStreamingTermination::AllTransferred
            && progress.validated_frames == progress.requested_frames;
        let playback = self.direction() == AudioPcmDirection::Playback;
        let storage = |result| {
            Some(match result {
                Ok(completion) => AudioPcmBridgeStorage::NativeCompletion(completion),
                Err(failure) => AudioPcmBridgeStorage::NativeFailure(failure),
            })
        };
        let mut continue_ok = full;
        if playback {
            self.pending_offset = progress.confirmed_frames.min(self.pending_frames);
            if let Err(error) = self.reconcile_ramp(progress.confirmed_frames) {
                return Some(self.end(
                    Err(AudioPcmBridgeFailureCause::RampTransaction(error)),
                    storage(result),
                ));
            }
        } else {
            let (frames, bits) = (progress.validated_frames, significant_bits(self.format));
            let samples = frames * self.channels;
            let buffer = &mut self.buffer;
            buffer.clear();
            match &result {
                Ok(completion) => reply_samples!(
                    &completion.reply,
                    |native| decode_interleaved(native, buffer, samples, bits),
                    |planes| decode_planar(planes, buffer, frames, bits),
                    ()
                ),
                Err(failure) => {
                    if let Some(request) = error_request(&failure.source) {
                        request_samples!(
                            request,
                            |native| decode_interleaved(native, buffer, samples, bits),
                            |planes| decode_planar(planes, buffer, frames, bits),
                            ()
                        )
                    }
                }
            }
            self.pending_frames = self.buffer.len() / self.channels;
            if self.format == AudioPcmFormat::FloatLe
                && self
                    .buffer
                    .iter()
                    .any(|value| !(-1.0..=1.0).contains(value))
            {
                self.pending_frames = 0;
                return Some(self.end(
                    Err(AudioPcmBridgeFailureCause::MalformedCompletion),
                    storage(result),
                ));
            }
            // An EOF-cancelled read is accepted with its validated prefix.
            continue_ok |= self.eof_read_cancelled
                && self.stop.is_none()
                && progress.termination == AudioPcmStreamingTermination::Cancelled;
            match &mut self.resampling {
                Some(conversion) => {
                    conversion.source_offset = 0;
                    conversion.source_frames = self.pending_frames;
                    conversion.needs_input = false;
                }
                None => {
                    let samples = &self.buffer[..self.pending_frames * self.channels];
                    match Self::process(
                        self.batch_plan.as_ref(),
                        &mut self.ramp,
                        samples,
                        &mut self.scratch,
                    ) {
                        Ok(processed) => self.note_processed(processed, self.pending_frames),
                        Err(cause) => return Some(self.end(Err(cause), storage(result))),
                    }
                }
            }
        }
        if !continue_ok || self.stop.is_some() {
            return Some(match self.stop {
                Some(reason) => self.end(Ok(reason), storage(result)),
                None => self.end(
                    Err(AudioPcmBridgeFailureCause::NativeBoundary),
                    storage(result),
                ),
            });
        }
        let reclaimed = match result {
            Ok(completion) => reclaim(completion.reply),
            Err(failure) => failure.source.into_request(),
        };
        let Some(request) = reclaimed else {
            return Some(self.fail(AudioPcmBridgeFailureCause::MalformedCompletion));
        };
        self.native = Some(request);
        if playback {
            self.pending_frames = 0;
            self.pending_offset = 0;
        }
        self.phase = if !playback && self.resampling.is_none() && self.pending_frames != 0 {
            Phase::Publish
        } else {
            Phase::Ready
        };
        None
    }

    fn publish(&mut self, context: &mut Context<'_>) -> Option<Poll<BridgeOutput>> {
        let frames = match &self.resampling {
            _ if self.processed => self.scratch.len() / self.channels,
            Some(conversion) => conversion.destination_frames,
            None => self.pending_frames,
        };
        let Some(AudioPcmBridgeEndpoint::Capture(endpoint)) = &mut self.endpoint else {
            unreachable!("capture")
        };
        let writable = endpoint.poll_writable(context, frames);
        self.observe_stop();
        if let Some(reason) = self.stop {
            return Some(self.done(reason));
        }
        match writable {
            Poll::Pending => return Some(Poll::Pending),
            Poll::Ready(Err(PcmStreamError::ConsumerClosed)) => {
                return Some(self.done(AudioPcmBridgeStop::CaptureConsumerClosed));
            }
            Poll::Ready(Err(error)) => {
                return Some(self.fail(AudioPcmBridgeFailureCause::Ring(error)));
            }
            Poll::Ready(Ok(())) => {}
        }
        let samples = if self.processed {
            &self.scratch[..]
        } else {
            match &self.resampling {
                Some(conversion) => {
                    &conversion.side_buffer[..conversion.destination_frames * self.channels]
                }
                None => &self.buffer[..self.pending_frames * self.channels],
            }
        };
        let Some(AudioPcmBridgeEndpoint::Capture(endpoint)) = &mut self.endpoint else {
            unreachable!("capture")
        };
        match endpoint.push_interleaved(samples) {
            Ok(frames) => {
                self.progress.capture_frames_published += frames as u64;
                match &mut self.resampling {
                    Some(conversion) => conversion.destination_frames = 0,
                    None => self.pending_frames = 0,
                }
                self.processed = false;
                self.phase = Phase::Ready;
                self.reconcile_ramp(frames)
                    .err()
                    .map(|error| self.fail(AudioPcmBridgeFailureCause::RampTransaction(error)))
            }
            Err(PcmStreamError::ConsumerClosed) => {
                Some(self.done(AudioPcmBridgeStop::CaptureConsumerClosed))
            }
            Err(error) => Some(self.fail(AudioPcmBridgeFailureCause::Ring(error))),
        }
    }

    // Starts one batch without conversion; returns None after advancing to Native.
    fn start_batch(
        &mut self,
        context: &mut Context<'_>,
        boundary: &mut impl FnMut(&mut Self),
    ) -> Option<Poll<BridgeOutput>> {
        self.buffer.resize(self.chunk_frames * self.channels, 0.0);
        let frames = match self.endpoint.as_mut().expect("endpoint") {
            AudioPcmBridgeEndpoint::Playback(endpoint) => {
                match endpoint.poll_pop_interleaved(context, &mut self.buffer) {
                    Poll::Pending => return Some(Poll::Pending),
                    Poll::Ready(Err(error)) => {
                        return Some(self.fail(AudioPcmBridgeFailureCause::Ring(error)));
                    }
                    Poll::Ready(Ok(read)) if read.frames_read == 0 && read.producer_closed => {
                        return Some(self.done(AudioPcmBridgeStop::PlaybackProducerDrained));
                    }
                    Poll::Ready(Ok(read)) => {
                        self.progress.playback_frames_dequeued += read.frames_read as u64;
                        self.pending_frames = read.frames_read;
                        read.frames_read
                    }
                }
            }
            AudioPcmBridgeEndpoint::Capture(endpoint) => {
                if self.signal.capture_end.load(Ordering::Acquire) {
                    return Some(self.done(AudioPcmBridgeStop::CaptureInputEnded));
                }
                match endpoint.poll_writable(context, self.chunk_frames) {
                    Poll::Pending => return Some(Poll::Pending),
                    Poll::Ready(Err(PcmStreamError::ConsumerClosed)) => {
                        return Some(self.done(AudioPcmBridgeStop::CaptureConsumerClosed));
                    }
                    Poll::Ready(Err(error)) => {
                        return Some(self.fail(AudioPcmBridgeFailureCause::Ring(error)));
                    }
                    Poll::Ready(Ok(())) => self.chunk_frames,
                }
            }
        };
        self.buffer.truncate(frames * self.channels);
        // Changes made at this boundary apply to the batch being selected.
        boundary(self);
        if self.capture_end_requested() {
            return Some(self.done(AudioPcmBridgeStop::CaptureInputEnded));
        }
        self.observe_stop();
        if let Some(reason) = self.stop {
            return Some(self.done(reason));
        }
        self.pending_frames = frames;
        self.submit_batch()
    }

    // One conversion step: refill or read input, convert, then submit (playback) or stage
    // publication (capture). Returns None to continue the poll loop.
    fn step_resampling(
        &mut self,
        context: &mut Context<'_>,
        boundary: &mut impl FnMut(&mut Self),
    ) -> Option<Poll<BridgeOutput>> {
        let playback = self.direction() == AudioPcmDirection::Playback;
        let finished_reason = if playback {
            AudioPcmBridgeStop::PlaybackProducerDrained
        } else {
            AudioPcmBridgeStop::CaptureInputEnded
        };
        let capture_end = self.capture_end_requested();
        let channels = self.channels;
        let conversion = self.resampling.as_mut().expect("conversion enabled");
        if conversion.converter.state() == PcmResampleState::Finished {
            return Some(self.done(finished_reason));
        }
        if capture_end {
            conversion.input_closed = true;
        }
        let exhausted = conversion.source_offset == conversion.source_frames;
        if exhausted && !conversion.input_closed && conversion.needs_input {
            if playback {
                conversion
                    .side_buffer
                    .resize(self.chunk_frames * channels, 0.0);
                let Some(AudioPcmBridgeEndpoint::Playback(endpoint)) = &mut self.endpoint else {
                    unreachable!("playback")
                };
                match endpoint.poll_pop_interleaved(context, &mut conversion.side_buffer) {
                    Poll::Pending => return Some(Poll::Pending),
                    Poll::Ready(Err(error)) => {
                        return Some(self.fail(AudioPcmBridgeFailureCause::Ring(error)));
                    }
                    Poll::Ready(Ok(read)) => {
                        conversion.side_buffer.truncate(read.frames_read * channels);
                        conversion.source_offset = 0;
                        conversion.source_frames = read.frames_read;
                        conversion.input_closed = read.frames_read == 0 && read.producer_closed;
                        self.progress.playback_frames_dequeued += read.frames_read as u64;
                    }
                }
                return None;
            }
            // Capture admission needs actual ring capacity; publication waits for its whole batch.
            let Some(AudioPcmBridgeEndpoint::Capture(endpoint)) = &mut self.endpoint else {
                unreachable!("capture")
            };
            match endpoint.poll_writable(context, 1) {
                Poll::Pending => return Some(Poll::Pending),
                Poll::Ready(Err(PcmStreamError::ConsumerClosed)) => {
                    return Some(self.done(AudioPcmBridgeStop::CaptureConsumerClosed));
                }
                Poll::Ready(Err(error)) => {
                    return Some(self.fail(AudioPcmBridgeFailureCause::Ring(error)));
                }
                Poll::Ready(Ok(())) => {}
            }
            conversion.source_offset = 0;
            conversion.source_frames = 0;
            self.pending_frames = self.chunk_frames;
            return self.submit_batch();
        }
        let range = conversion.source_offset * channels..conversion.source_frames * channels;
        let (input, output) = if playback {
            (&conversion.side_buffer[range], &mut self.buffer)
        } else {
            (&self.buffer[range], &mut conversion.side_buffer)
        };
        output.resize(self.chunk_frames * channels, 0.0);
        let converted = if conversion.input_closed && exhausted {
            conversion.converter.finish(output)
        } else {
            conversion.converter.process(input, output)
        };
        let progress = match converted {
            Ok(progress) => progress,
            Err(error) => return Some(self.fail(AudioPcmBridgeFailureCause::Resampling(error))),
        };
        output.truncate(progress.output_produced * channels);
        conversion.note(progress);
        if progress.output_produced == 0 {
            if progress.blocked == PcmResampleBlocked::Finished {
                return Some(self.done(finished_reason));
            }
            if conversion.stalled(progress) {
                return Some(self.fail(AudioPcmBridgeFailureCause::ResamplingNoProgress));
            }
            return None;
        }
        if !playback {
            conversion.destination_frames = progress.output_produced;
        }
        boundary(self);
        self.observe_stop();
        if let Some(reason) = self.stop {
            return Some(self.done(reason));
        }
        if playback {
            self.pending_frames = progress.output_produced;
            return self.submit_batch();
        }
        self.batch_plan = self.plan.clone();
        let conversion = self.resampling.as_ref().expect("capture conversion");
        let samples = &conversion.side_buffer[..progress.output_produced * channels];
        match Self::process(
            self.batch_plan.as_ref(),
            &mut self.ramp,
            samples,
            &mut self.scratch,
        ) {
            Ok(processed) => self.note_processed(processed, progress.output_produced),
            Err(cause) => return Some(self.fail(cause)),
        }
        self.phase = Phase::Publish;
        None
    }

    // The boundary hook runs between batches without sample borrows, so plan changes made there
    // (for example by a mixer adapter) apply to the next selected batch.
    pub(super) fn poll_with_boundary(
        &mut self,
        context: &mut Context<'_>,
        boundary: &mut impl FnMut(&mut Self),
    ) -> Poll<BridgeOutput> {
        self.polled = true;
        if matches!(self.phase, Phase::Done) {
            return Poll::Ready(Err(AudioPcmBridgeFailure::AlreadyTaken));
        }
        let previous = super::lock(&self.signal.waker).replace(context.waker().clone());
        drop(previous);
        loop {
            self.observe_stop();
            if !matches!(self.phase, Phase::Native(_) | Phase::Info(_)) {
                if let Some(reason) = self.stop {
                    return self.done(reason);
                }
            }
            match &mut self.phase {
                Phase::Initial => {
                    if self.capture_end_requested() {
                        return self.done(AudioPcmBridgeStop::CaptureInputEnded);
                    }
                    let Some(worker) = self.worker.upgrade() else {
                        return self.fail(AudioPcmBridgeFailureCause::WorkerClosed);
                    };
                    match worker.submit(AudioPcmWorkerRequest::Info) {
                        Ok(future) => self.phase = Phase::Info(future),
                        Err(error) => {
                            return self.fail(AudioPcmBridgeFailureCause::InitialAdmission(error));
                        }
                    }
                }
                Phase::Info(_) => {
                    self.watch_consumer(context);
                    let Phase::Info(future) = &mut self.phase else {
                        unreachable!("info phase")
                    };
                    if self.stop.is_some() {
                        future.cancel();
                    }
                    let Poll::Ready(result) = Pin::new(future).poll(context) else {
                        return Poll::Pending;
                    };
                    self.observe_stop();
                    match result {
                        Ok(reply) if self.accepts(&reply) => self.phase = Phase::Ready,
                        Ok(_) => {
                            return self.fail(AudioPcmBridgeFailureCause::ConfigurationMismatch);
                        }
                        Err(source) => {
                            return match self.stop {
                                Some(reason) => self.done(reason),
                                None => self.fail(AudioPcmBridgeFailureCause::Worker(source)),
                            };
                        }
                    }
                }
                Phase::Native(_) => {
                    self.watch_consumer(context);
                    let eof = self.capture_end_requested() && !self.eof_read_cancelled;
                    self.eof_read_cancelled |= eof;
                    let Phase::Native(future) = &mut self.phase else {
                        unreachable!("native phase")
                    };
                    if self.stop.is_some() || eof {
                        future.cancel();
                    }
                    let Poll::Ready(result) = Pin::new(future).poll(context) else {
                        return Poll::Pending;
                    };
                    self.observe_stop();
                    if let Some(output) = self.native_result(result) {
                        return output;
                    }
                }
                Phase::Publish => {
                    if let Some(output) = self.publish(context) {
                        return output;
                    }
                }
                Phase::Ready => {
                    boundary(self);
                    self.observe_stop();
                    if let Some(reason) = self.stop {
                        return self.done(reason);
                    }
                    if !self.capture_end_requested() {
                        if let Poll::Ready(Ok(reason)) = Pin::new(&mut self.closed).poll(context) {
                            return self.fail(AudioPcmBridgeFailureCause::AdmissionClosed(reason));
                        }
                    }
                    let output = if self.resampling.is_some() {
                        self.step_resampling(context, boundary)
                    } else {
                        self.start_batch(context, boundary)
                    };
                    if let Some(output) = output {
                        return output;
                    }
                }
                Phase::Done => return Poll::Ready(Err(AudioPcmBridgeFailure::AlreadyTaken)),
            }
        }
    }
}

impl Future for AudioPcmBridgeFuture {
    type Output = BridgeOutput;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        self.get_mut().poll_with_boundary(context, &mut |_| {})
    }
}

impl Drop for AudioPcmBridgeFuture {
    fn drop(&mut self) {
        self.signal.finished.store(true, Ordering::Release);
        let waker = super::lock(&self.signal.waker).take();
        drop(waker);
        if let Some(endpoint) = &mut self.endpoint {
            endpoint.clear_waiter();
        }
        if let Phase::Native(future) = &self.phase {
            future.cancel();
        }
    }
}
