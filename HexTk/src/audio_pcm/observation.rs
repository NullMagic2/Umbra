//! Module: hex_toolkit::audio_pcm::observation
//! Purpose: Own scoped identities, host call windows and once-owned reports of PCM observations
//! and commands, plus the pure fixed-storage timing classifier that consumes them.
//! Created: 2026-12-04
//! Architecture: AudioPcmStream issues identities and runs the native calls through the private
//! UAPI; this module defines the report shapes, nominal-rate arithmetic and timing admission.
//! No native call, allocation, lock or callback happens here.

use super::{
    AUDIO_PCM_POINTER_UNION_WORDS, AudioPcmChannelLayoutRecord, AudioPcmChannelMapWriteError,
    AudioPcmDelayOutcome, AudioPcmEndpoint, AudioPcmError, AudioPcmPauseOutcome,
    AudioPcmPointerMoveKind, AudioPcmPointerQuery, AudioPcmPointerSnapshot, AudioPcmState,
    AudioPcmStatus, AudioPcmTimestampClock, AudioPcmTimestampOutcome, AudioPcmTimestampRequest,
    AudioPcmTimestampUnavailable,
};
use crate::audio_device::{AudioControlCurrentChannelMap, AudioDeviceError};
use crate::identity::OwnerId;
use std::io;
use std::time::{Duration, Instant};

const NANOSECONDS_PER_SECOND_WIDE: i128 = super::NANOSECONDS_PER_SECOND as i128;

/// Nonreused local owner of one configured stream; it is not a hardware or card identity.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioPcmObservationOwner(OwnerId);

/// Exact scope every observation of one configured stream carries: local owner, opened endpoint,
/// kernel-assigned subdevice and the explicitly configured system clock (None when disabled).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioPcmObservationScope {
    pub owner: AudioPcmObservationOwner,
    pub endpoint: AudioPcmEndpoint,
    pub subdevice: u32,
    pub clock: Option<AudioPcmTimestampClock>,
}

/// Scope, the checked never-repeated query sequence shared by DELAY and STATUS_EXT (from one)
/// and the local lifecycle-attempt epoch at the query; epochs are not native continuity.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioPcmObservationIdentity {
    pub scope: AudioPcmObservationScope,
    pub sequence: u64,
    pub lifecycle_epoch: u64,
}

/// Host Instant read immediately before and after one native call. It brackets the call on the
/// host only and measures no DAC/ADC time or physical latency.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioPcmHostWindow {
    pub before: Instant,
    pub after: Instant,
}

impl AudioPcmHostWindow {
    pub fn elapsed(&self) -> Duration {
        self.after.saturating_duration_since(self.before)
    }
}

/// Literal native result of one call: NotDispatched means no call was made (the owning report
/// keeps why), Failed keeps the original errno and Acknowledged the returned value.
#[derive(Debug)]
pub enum AudioPcmNativeCall<T> {
    NotDispatched,
    Acknowledged(T),
    Failed(io::Error),
}

impl<T> AudioPcmNativeCall<T> {
    pub fn is_dispatched(&self) -> bool {
        !matches!(self, Self::NotDispatched)
    }

    pub fn acknowledged(&self) -> Option<&T> {
        match self {
            Self::Acknowledged(value) => Some(value),
            _ => None,
        }
    }
}

/// Configured nominal rate used for conversion: the reported rational rate when present,
/// otherwise the accepted integer rate over one. It is not a measured clock calibration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioPcmNominalRate {
    pub numerator: u32,
    pub denominator: u32,
}

/// Signed delay frames and their nominal duration, rounded toward zero.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioPcmNominalDelay {
    pub frames: i64,
    pub nanoseconds: i64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPcmNominalDelayError {
    /// The DELAY call produced no signed frame count.
    NoFrames,
    /// A zero numerator or denominator cannot convert frames.
    InvalidRate,
    /// The converted duration or host instant leaves its representable range.
    Overflow,
}

/// One explicit DELAY call with its identity, host window and once-owned native result; no
/// STATUS, transfer, retry or recovery accompanies it.
#[derive(Debug)]
pub struct AudioPcmDelayObservation {
    pub identity: AudioPcmObservationIdentity,
    pub host: AudioPcmHostWindow,
    pub rate: AudioPcmNominalRate,
    pub result: Result<AudioPcmDelayOutcome, AudioPcmError>,
}

impl AudioPcmDelayObservation {
    /// Checked signed conversion frames * 1e9 * denominator / numerator, rounded toward zero.
    pub fn nominal_delay(&self) -> Result<AudioPcmNominalDelay, AudioPcmNominalDelayError> {
        let Ok(AudioPcmDelayOutcome::Frames(frames)) = &self.result else {
            return Err(AudioPcmNominalDelayError::NoFrames);
        };
        if self.rate.numerator == 0 || self.rate.denominator == 0 {
            return Err(AudioPcmNominalDelayError::InvalidRate);
        }
        let scaled = i128::from(*frames)
            .checked_mul(NANOSECONDS_PER_SECOND_WIDE)
            .and_then(|value| value.checked_mul(i128::from(self.rate.denominator)))
            .ok_or(AudioPcmNominalDelayError::Overflow)?;
        let nanoseconds = i64::try_from(scaled / i128::from(self.rate.numerator))
            .map_err(|_| AudioPcmNominalDelayError::Overflow)?;
        Ok(AudioPcmNominalDelay {
            frames: *frames,
            nanoseconds,
        })
    }

    /// Host window shifted by the nominal delay: the uncalibrated span in which queued playback
    /// would nominally finish (or captured data was nominally sampled for negative counts).
    pub fn nominal_host_window(&self) -> Result<AudioPcmHostWindow, AudioPcmNominalDelayError> {
        let delay = self.nominal_delay()?;
        let span = Duration::from_nanos(delay.nanoseconds.unsigned_abs());
        let shift = |instant: Instant| {
            if delay.nanoseconds >= 0 {
                instant.checked_add(span)
            } else {
                instant.checked_sub(span)
            }
        };
        match (shift(self.host.before), shift(self.host.after)) {
            (Some(before), Some(after)) => Ok(AudioPcmHostWindow { before, after }),
            _ => Err(AudioPcmNominalDelayError::Overflow),
        }
    }
}

/// One STATUS_EXT query with identity on the same sequence as DELAY; host is None when no
/// native call was made (disabled timestamps or unsupported protocol).
#[derive(Debug)]
pub struct AudioPcmTimestampObservation {
    pub identity: AudioPcmObservationIdentity,
    pub host: Option<AudioPcmHostWindow>,
    pub result: Result<AudioPcmTimestampOutcome, AudioPcmError>,
}

/// Literal LP64 SYNC_PTR copyback: flags, header padding and both 64-byte unions as words.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioPcmPointerRecord {
    pub flags: u32,
    pub header_padding: u32,
    pub status: [u64; AUDIO_PCM_POINTER_UNION_WORDS],
    pub control: [u64; AUDIO_PCM_POINTER_UNION_WORDS],
}

/// Pointer query: requested flags, host window, literal copyback or errno, and a separate
/// qualification present only after an acknowledged call (failed storage is no evidence).
#[derive(Debug)]
pub struct AudioPcmPointerObservation {
    pub query: AudioPcmPointerQuery,
    pub requested_flags: u32,
    pub refusal: Option<AudioPcmError>,
    pub host: Option<AudioPcmHostWindow>,
    pub call: AudioPcmNativeCall<AudioPcmPointerRecord>,
    pub qualified: Option<Result<AudioPcmPointerSnapshot, AudioPcmError>>,
}

/// One CHANNEL_INFO call for requested channel: host window, literal record or errno, and a
/// separate returned-channel qualification present only after an acknowledged call.
#[derive(Debug)]
pub struct AudioPcmChannelLayoutObservation {
    pub channel: u32,
    pub refusal: Option<AudioPcmError>,
    pub host: Option<AudioPcmHostWindow>,
    pub call: AudioPcmNativeCall<AudioPcmChannelLayoutRecord>,
    pub qualified: Option<Result<AudioPcmChannelLayoutRecord, AudioPcmError>>,
}

/// Conservative effect classification of a dispatched lifecycle command.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPcmCommandEffect {
    /// Refused before dispatch; the command was never submitted.
    NotDispatched,
    /// The native command returned success; later state can already differ.
    Acknowledged,
    /// The command was dispatched and failed; partial effects remain possible.
    Indeterminate,
}

/// At most STATUS, one command, one follow-up STATUS (only after dispatch; no rollback proof);
/// preflight None means a pure refusal; lifecycle_epoch advanced even for refusals.
#[derive(Debug)]
pub struct AudioPcmCommandReport<T> {
    pub lifecycle_epoch: u64,
    pub preflight: Option<Result<AudioPcmStatus, AudioPcmError>>,
    pub refusal: Option<AudioPcmError>,
    pub call: AudioPcmNativeCall<T>,
    pub post_status: Option<Result<AudioPcmStatus, AudioPcmError>>,
}

impl<T> AudioPcmCommandReport<T> {
    pub fn effect(&self) -> AudioPcmCommandEffect {
        match self.call {
            AudioPcmNativeCall::NotDispatched => AudioPcmCommandEffect::NotDispatched,
            AudioPcmNativeCall::Acknowledged(_) => AudioPcmCommandEffect::Acknowledged,
            AudioPcmNativeCall::Failed(_) => AudioPcmCommandEffect::Indeterminate,
        }
    }
}

/// Owned RESET attempt: refusal state, original command errno and follow-up STATUS stay apart.
pub type AudioPcmResetReport = AudioPcmCommandReport<()>;

/// Interpreted outcome of a pointer move; the raw scalar stays in the command report.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPcmPointerMoveEffect {
    NotDispatched,
    /// Acknowledged nonzero count within the request; it can be shorter than requested.
    Moved(usize),
    /// Zero REWIND: native internal errors can be suppressed to zero, so nothing is certified.
    ZeroRewindIndeterminate,
    /// Zero FORWARD acknowledged; no frames were skipped.
    NoneMoved,
    /// Acknowledged scalar larger than the request; it is retained but not interpreted.
    Malformed(u64),
    /// The command failed after dispatch; pointer changes remain possible.
    Indeterminate,
}

/// Owned REWIND/FORWARD attempt with requested frames and the raw unsigned native scalar.
#[derive(Debug)]
pub struct AudioPcmPointerMoveReport {
    pub kind: AudioPcmPointerMoveKind,
    pub requested_frames: usize,
    pub command: AudioPcmCommandReport<u64>,
}

impl AudioPcmPointerMoveReport {
    pub fn effect(&self) -> AudioPcmPointerMoveEffect {
        match &self.command.call {
            AudioPcmNativeCall::NotDispatched => AudioPcmPointerMoveEffect::NotDispatched,
            AudioPcmNativeCall::Failed(_) => AudioPcmPointerMoveEffect::Indeterminate,
            AudioPcmNativeCall::Acknowledged(raw) if *raw > self.requested_frames as u64 => {
                AudioPcmPointerMoveEffect::Malformed(*raw)
            }
            AudioPcmNativeCall::Acknowledged(0) => match self.kind {
                AudioPcmPointerMoveKind::RewindPlayback => {
                    AudioPcmPointerMoveEffect::ZeroRewindIndeterminate
                }
                AudioPcmPointerMoveKind::SkipCapture => AudioPcmPointerMoveEffect::NoneMoved,
            },
            AudioPcmNativeCall::Acknowledged(raw) => {
                AudioPcmPointerMoveEffect::Moved(*raw as usize)
            }
        }
    }
}

/// PAUSE attempt: pause()'s outcome (None where pause() errs; the error stays in command), raw
/// command result and follow-up STATUS for the raced state (two STATUS, one PAUSE at most).
#[derive(Debug)]
pub struct AudioPcmPauseReport {
    pub paused: bool,
    pub command: AudioPcmCommandReport<()>,
    pub outcome: Option<AudioPcmPauseOutcome>,
}

/// Map write history: map before, prewrite STATUS, attempted/acknowledged, readback (also after
/// a failed write), first error and secondary readback error; the epoch advanced beforehand.
#[derive(Debug)]
pub struct AudioPcmChannelMapWriteReport {
    pub lifecycle_epoch: u64,
    pub before: Option<AudioControlCurrentChannelMap>,
    pub prewrite_status: Option<AudioPcmStatus>,
    pub attempted: bool,
    pub acknowledged: bool,
    pub after: Option<AudioControlCurrentChannelMap>,
    pub primary_error: Option<AudioPcmChannelMapWriteError>,
    pub secondary_error: Option<AudioDeviceError>,
}

impl AudioPcmChannelMapWriteReport {
    /// The qualified readback after an acknowledged write without a primary error.
    pub fn readback(&self) -> Option<&AudioControlCurrentChannelMap> {
        match &self.primary_error {
            None => self.after.as_ref(),
            Some(_) => None,
        }
    }
}

/// Issues the identities of one configured stream; every advance is checked.
pub(crate) struct ObservationCounters {
    owner: AudioPcmObservationOwner,
    sequence: u64,
    epoch: u64,
}

impl ObservationCounters {
    pub(crate) fn new() -> Self {
        Self {
            owner: AudioPcmObservationOwner(OwnerId::new()),
            sequence: 0,
            epoch: 0,
        }
    }

    pub(crate) fn owner(&self) -> AudioPcmObservationOwner {
        self.owner
    }

    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }

    pub(crate) fn next_sequence(&mut self) -> Result<u64, AudioPcmError> {
        self.sequence = self
            .sequence
            .checked_add(1)
            .ok_or(AudioPcmError::ObservationIdentityExhausted)?;
        Ok(self.sequence)
    }

    pub(crate) fn advance_epoch(&mut self) -> Result<u64, AudioPcmError> {
        self.epoch = self
            .epoch
            .checked_add(1)
            .ok_or(AudioPcmError::ObservationIdentityExhausted)?;
        Ok(self.epoch)
    }
}

/// Why a timing tracker refused an observation; the tracker is unchanged.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPcmTimingRejection {
    ForeignOwner,
    ForeignEndpoint,
    ForeignSubdevice,
    ClockMismatch,
    /// Sequence not greater than the last admitted one (replayed or out of order).
    StaleSequence,
    /// Lifecycle epoch lower than the last admitted one.
    LifecycleRegression,
}

/// Simultaneous discontinuities; any flag replaces the baseline instead of giving intervals.
/// Pointer decreases are ambiguous (wrap or reset); skipped sequences are conservative.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AudioPcmTimingBreaks {
    pub lifecycle: bool,
    pub skipped_queries: bool,
    pub request_changed: bool,
    pub source_changed: bool,
    pub state_changed: bool,
    pub trigger_changed: bool,
    pub system_clock_reversed: bool,
    pub driver_clock_reversed: bool,
    pub audio_clock_reversed: bool,
    pub hardware_pointer_decreased: bool,
    pub application_pointer_decreased: bool,
}

impl AudioPcmTimingBreaks {
    pub fn any(&self) -> bool {
        *self != Self::default()
    }
}

/// Reason an admitted observation carried no comparable point; the baseline is cleared.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPcmTimingGap {
    /// The query made no native call.
    NoNativeCall,
    /// The native call failed with an unclassified error.
    Failed,
    /// Classified unavailable timestamps.
    Unavailable(AudioPcmTimestampUnavailable),
    /// Native state is neither Running nor Draining.
    Inactive(AudioPcmState),
    /// A required trigger, reference, driver or audio timestamp failed validation.
    Malformed(AudioPcmTimestampUnavailable),
}

/// Separate checked differences between adjacent comparable points, without clock conversion.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioPcmTimingIntervals {
    pub system: Duration,
    pub driver: Duration,
    pub audio: Duration,
    pub host: Duration,
    pub hardware_pointer_frames: u64,
    pub application_pointer_frames: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioPcmTimingReport {
    pub sequence: u64,
    pub lifecycle_epoch: u64,
    pub breaks: AudioPcmTimingBreaks,
    pub gap: Option<AudioPcmTimingGap>,
    pub intervals: Option<AudioPcmTimingIntervals>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct TimingPoint {
    request: AudioPcmTimestampRequest,
    state: AudioPcmState,
    source: super::AudioPcmAudioTimestampType,
    trigger: Duration,
    system: Duration,
    driver: Duration,
    audio: Duration,
    host: Instant,
    hardware_pointer: u64,
    application_pointer: u64,
}

fn duration(seconds: u64, nanoseconds: u32) -> Duration {
    Duration::new(seconds, nanoseconds)
}

fn system(
    result: Result<super::AudioPcmSystemTimestamp, AudioPcmTimestampUnavailable>,
) -> Result<Duration, AudioPcmTimingGap> {
    result
        .map(|stamp| duration(stamp.seconds, stamp.nanoseconds))
        .map_err(AudioPcmTimingGap::Malformed)
}

fn timing_point(
    observation: &AudioPcmTimestampObservation,
) -> Result<TimingPoint, AudioPcmTimingGap> {
    let Some(host) = observation.host else {
        return Err(AudioPcmTimingGap::NoNativeCall);
    };
    let snapshot = match &observation.result {
        Err(_) => return Err(AudioPcmTimingGap::Failed),
        Ok(AudioPcmTimestampOutcome::Unavailable(reason)) => {
            return Err(AudioPcmTimingGap::Unavailable(*reason));
        }
        Ok(AudioPcmTimestampOutcome::Observed(snapshot)) => snapshot,
    };
    let state = snapshot.status.state;
    if !matches!(state, AudioPcmState::Running | AudioPcmState::Draining) {
        return Err(AudioPcmTimingGap::Inactive(state));
    }
    let audio = snapshot
        .audio_timestamp()
        .map_err(AudioPcmTimingGap::Malformed)?;
    Ok(TimingPoint {
        request: snapshot.request,
        state,
        source: audio.actual_type,
        trigger: system(snapshot.trigger_timestamp())?,
        system: system(snapshot.reference_timestamp())?,
        driver: system(snapshot.driver_timestamp())?,
        audio: duration(audio.seconds, audio.nanoseconds),
        host: host.before,
        hardware_pointer: snapshot.status.hardware_pointer_frames,
        application_pointer: snapshot.status.application_pointer_frames,
    })
}

/// Fixed-storage STATUS_EXT classifier: exact scope and increasing identity before any change;
/// gaps clear the baseline, breaks replace it, only unbroken neighbours yield intervals.
#[derive(Clone, Copy, Debug)]
pub struct AudioPcmTimingTracker {
    scope: AudioPcmObservationScope,
    last: Option<(u64, u64)>,
    baseline: Option<TimingPoint>,
}

impl AudioPcmTimingTracker {
    pub fn new(scope: AudioPcmObservationScope) -> Self {
        Self {
            scope,
            last: None,
            baseline: None,
        }
    }

    pub fn scope(&self) -> AudioPcmObservationScope {
        self.scope
    }

    pub fn has_baseline(&self) -> bool {
        self.baseline.is_some()
    }

    fn check(&self, identity: &AudioPcmObservationIdentity) -> Result<(), AudioPcmTimingRejection> {
        let scope = &identity.scope;
        if scope.owner != self.scope.owner {
            return Err(AudioPcmTimingRejection::ForeignOwner);
        }
        if scope.endpoint != self.scope.endpoint {
            return Err(AudioPcmTimingRejection::ForeignEndpoint);
        }
        if scope.subdevice != self.scope.subdevice {
            return Err(AudioPcmTimingRejection::ForeignSubdevice);
        }
        if scope.clock != self.scope.clock {
            return Err(AudioPcmTimingRejection::ClockMismatch);
        }
        if let Some((sequence, epoch)) = self.last {
            if identity.sequence <= sequence {
                return Err(AudioPcmTimingRejection::StaleSequence);
            }
            if identity.lifecycle_epoch < epoch {
                return Err(AudioPcmTimingRejection::LifecycleRegression);
            }
        }
        Ok(())
    }

    pub fn admit(
        &mut self,
        observation: &AudioPcmTimestampObservation,
    ) -> Result<AudioPcmTimingReport, AudioPcmTimingRejection> {
        let identity = observation.identity;
        self.check(&identity)?;
        let mut breaks = AudioPcmTimingBreaks::default();
        if let Some((sequence, epoch)) = self.last {
            breaks.lifecycle = identity.lifecycle_epoch != epoch;
            breaks.skipped_queries = identity.sequence - sequence > 1;
        }
        self.last = Some((identity.sequence, identity.lifecycle_epoch));
        let mut report = AudioPcmTimingReport {
            sequence: identity.sequence,
            lifecycle_epoch: identity.lifecycle_epoch,
            breaks,
            gap: None,
            intervals: None,
        };
        let point = match timing_point(observation) {
            Ok(point) => point,
            Err(gap) => {
                self.baseline = None;
                report.gap = Some(gap);
                return Ok(report);
            }
        };
        if let Some(previous) = self.baseline.replace(point) {
            compare(&previous, &point, &mut report);
        }
        Ok(report)
    }
}

fn compare(previous: &TimingPoint, point: &TimingPoint, report: &mut AudioPcmTimingReport) {
    let breaks = &mut report.breaks;
    breaks.request_changed = previous.request != point.request;
    breaks.source_changed = previous.source != point.source;
    breaks.state_changed = previous.state != point.state;
    breaks.trigger_changed = previous.trigger != point.trigger;
    let system = point.system.checked_sub(previous.system);
    let driver = point.driver.checked_sub(previous.driver);
    let audio = point.audio.checked_sub(previous.audio);
    let hardware = point
        .hardware_pointer
        .checked_sub(previous.hardware_pointer);
    let application = point
        .application_pointer
        .checked_sub(previous.application_pointer);
    breaks.system_clock_reversed = system.is_none();
    breaks.driver_clock_reversed = driver.is_none();
    breaks.audio_clock_reversed = audio.is_none();
    breaks.hardware_pointer_decreased = hardware.is_none();
    breaks.application_pointer_decreased = application.is_none();
    if breaks.any() {
        return;
    }
    if let (Some(system), Some(driver), Some(audio), Some(hardware), Some(application)) =
        (system, driver, audio, hardware, application)
    {
        report.intervals = Some(AudioPcmTimingIntervals {
            system,
            driver,
            audio,
            host: point.host.saturating_duration_since(previous.host),
            hardware_pointer_frames: hardware,
            application_pointer_frames: application,
        });
    }
}
