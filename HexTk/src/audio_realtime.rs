//! Module: hex_toolkit::audio_realtime
//! Purpose: Own a native FLOAT stream and bounded preallocated ring sample steps.
//! Created: 2026-10-24
//! Architecture: Explicit control-side configuration/lifecycle hands unique native
//! ownership to a caller-selected sample thread. Prepared steps use existing atomic
//! SPSC rings and inline DSP without worker queues, futures, callbacks or formatting.
//! Native O_NONBLOCK ioctls can still block inside the kernel. No scheduling deadline,
//! hardware compatibility or realtime certification follows.

use crate::audio::{ChannelPosition, MAX_PCM_FRAMES};
use crate::audio_pcm::{
    AudioPcmAccess, AudioPcmDevice, AudioPcmDirection, AudioPcmError, AudioPcmFormat,
    AudioPcmRequest, AudioPcmState, AudioPcmStatus, AudioPcmStream, AudioPcmTimestampClock,
    AudioPcmTimestampOutcome, AudioPcmTimestampRequest, AudioPcmTransfer,
};
use crate::audio_process::{PcmProcessingError, PcmProcessingPlan};
use crate::audio_stream::{PcmConsumer, PcmProducer, PcmStreamError, PcmUnderflow};
use std::error::Error;
use std::fmt;

pub enum AudioRealtimeTransport {
    Playback(PcmConsumer),
    Capture(PcmProducer),
}

impl AudioRealtimeTransport {
    pub fn direction(&self) -> AudioPcmDirection {
        match self {
            Self::Playback(_) => AudioPcmDirection::Playback,
            Self::Capture(_) => AudioPcmDirection::Capture,
        }
    }

    pub fn channels(&self) -> &[ChannelPosition] {
        match self {
            Self::Playback(input) => input.channels(),
            Self::Capture(output) => output.channels(),
        }
    }

    pub fn capacity_frames(&self) -> usize {
        match self {
            Self::Playback(input) => input.capacity_frames(),
            Self::Capture(output) => output.capacity_frames(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioRealtimeConfiguration {
    pub block_frames: usize,
    pub timestamp_clock: Option<AudioPcmTimestampClock>,
}

/// Local ownership/lifecycle state; asynchronous driver state is observed separately through
/// native transfers or explicit status calls.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioRealtimePhase {
    Configured,
    Prepared,
    Running,
    Stopped,
    Faulted,
}

#[derive(Debug)]
pub enum AudioRealtimeCreateReason {
    InvalidBlockFrames,
    UnsupportedAccess,
    UnsupportedFormat,
    UnsupportedSoftwarePolicy,
    WrongDirection,
    ChannelMapMismatch,
    NativeState(AudioPcmState),
    Native(AudioPcmError),
}

/// Setup stays control-side; native configuration refusal closes the consumed descriptor, pure
/// refusals keep the device open, later refusals keep the stream. Transport and DSP stay owned.
pub struct AudioRealtimeCreateError {
    pub device: Option<AudioPcmDevice>,
    pub stream: Option<AudioPcmStream>,
    pub transport: AudioRealtimeTransport,
    pub processing: Option<PcmProcessingPlan>,
    pub reason: AudioRealtimeCreateReason,
}

impl fmt::Debug for AudioRealtimeCreateError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AudioRealtimeCreateError")
            .field("reason", &self.reason)
            .finish()
    }
}

impl fmt::Display for AudioRealtimeCreateError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "native sample path setup: {:?}", self.reason)
    }
}

impl Error for AudioRealtimeCreateError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match &self.reason {
            AudioRealtimeCreateReason::Native(source) => Some(source),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub enum AudioRealtimeControlError {
    PendingFrames { frames: usize },
    InvalidPhase(AudioRealtimePhase),
    ChannelMapMismatch,
    Native(AudioPcmError),
}

/// Step failure; the stream is then Faulted until stop and prepare.
#[derive(Debug)]
pub enum AudioRealtimeFault {
    InvalidPhase(AudioRealtimePhase),
    Ring(PcmStreamError),
    Processing(PcmProcessingError),
    Native(AudioPcmError),
    MalformedTransfer,
}

/// Saturating software ownership and acknowledged native frame counts. Native acceptance is not
/// physical playback or valid capture content.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AudioRealtimeCounters {
    pub ring_frames_read: u64,
    pub native_frames: u64,
    pub ring_frames_written: u64,
    pub transfer_attempts: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioRealtimeStepKind {
    PlaybackInputEmpty,
    Playback,
    Capture,
    CaptureBackpressure,
    NativeBoundary,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioRealtimeStep {
    pub kind: AudioRealtimeStepKind,
    pub loaded_frames: usize,
    pub native_transfer: Option<AudioPcmTransfer>,
    pub published_frames: usize,
    pub playback_producer_closed: bool,
}

/// Unique sample-thread owner admitting only RW_INTERLEAVED FLOAT_LE; DSP runs once per block.
/// Step does at most one transfer; drop may close the descriptor, so hand back to control first.
pub struct AudioRealtimeStream {
    stream: AudioPcmStream,
    transport: AudioRealtimeTransport,
    processing: Option<PcmProcessingPlan>,
    scratch: Vec<f32>,
    block_frames: usize,
    channels: usize,
    pending_offset: usize,
    pending_frames: usize,
    pending_valid: bool,
    effects_indeterminate: bool,
    counters: AudioRealtimeCounters,
    phase: AudioRealtimePhase,
}

fn check_transport(
    block_frames: usize,
    buffer_frames: usize,
    direction: AudioPcmDirection,
    positions: &[ChannelPosition],
    transport: &AudioRealtimeTransport,
    processing: Option<&PcmProcessingPlan>,
) -> Option<AudioRealtimeCreateReason> {
    if block_frames == 0
        || block_frames > MAX_PCM_FRAMES
        || block_frames > buffer_frames
        || block_frames > transport.capacity_frames()
    {
        Some(AudioRealtimeCreateReason::InvalidBlockFrames)
    } else if direction != transport.direction() {
        Some(AudioRealtimeCreateReason::WrongDirection)
    } else if positions != transport.channels()
        || processing.is_some_and(|plan| !plan.matches_channel_map(transport.channels()))
    {
        Some(AudioRealtimeCreateReason::ChannelMapMismatch)
    } else {
        None
    }
}

impl AudioRealtimeStream {
    pub fn configure(
        device: AudioPcmDevice,
        request: AudioPcmRequest,
        transport: AudioRealtimeTransport,
        processing: Option<PcmProcessingPlan>,
        configuration: AudioRealtimeConfiguration,
    ) -> Result<Self, AudioRealtimeCreateError> {
        let refusal = if request.format != AudioPcmFormat::FloatLe {
            Some(AudioRealtimeCreateReason::UnsupportedFormat)
        } else {
            check_transport(
                configuration.block_frames,
                request.buffer_frames,
                device.info().endpoint.direction,
                request.positions.as_slice(),
                &transport,
                processing.as_ref(),
            )
            .or_else(|| {
                request
                    .validate()
                    .err()
                    .map(AudioRealtimeCreateReason::Native)
            })
        };
        if let Some(reason) = refusal {
            return Err(AudioRealtimeCreateError {
                device: Some(device),
                stream: None,
                transport,
                processing,
                reason,
            });
        }
        let configured = match configuration.timestamp_clock {
            Some(clock) => device.configure_with_access_and_timestamps(
                request,
                AudioPcmAccess::RwInterleaved,
                clock,
            ),
            None => device.configure_with_access(request, AudioPcmAccess::RwInterleaved),
        };
        match configured {
            Ok(stream) => {
                Self::from_configured(stream, transport, processing, configuration.block_frames)
            }
            Err(source) => Err(AudioRealtimeCreateError {
                device: None,
                stream: None,
                transport,
                processing,
                reason: AudioRealtimeCreateReason::Native(source),
            }),
        }
    }

    /// Admits a stream still in Setup whose software parameters start at the pointer boundary,
    /// stop at a full buffer and disable silence filling.
    pub fn from_configured(
        mut stream: AudioPcmStream,
        transport: AudioRealtimeTransport,
        processing: Option<PcmProcessingPlan>,
        block_frames: usize,
    ) -> Result<Self, AudioRealtimeCreateError> {
        let config = stream.config();
        let channels = config.channels;
        let software_ok = stream.software_parameters().is_some_and(|software| {
            software.start_threshold_frames == config.pointer_boundary_frames
                && software.stop_threshold_frames == config.buffer_frames as u64
                && software.pointer_boundary_frames == config.pointer_boundary_frames
                && software.silence_threshold_frames == 0
                && software.silence_size_frames == 0
        });
        let mut refusal = if config.access != AudioPcmAccess::RwInterleaved {
            Some(AudioRealtimeCreateReason::UnsupportedAccess)
        } else if config.format != AudioPcmFormat::FloatLe {
            Some(AudioRealtimeCreateReason::UnsupportedFormat)
        } else if !software_ok {
            Some(AudioRealtimeCreateReason::UnsupportedSoftwarePolicy)
        } else {
            check_transport(
                block_frames,
                config.buffer_frames,
                stream.info().endpoint.direction,
                config.positions.as_slice(),
                &transport,
                processing.as_ref(),
            )
        };
        if refusal.is_none() {
            refusal = match stream.status() {
                Ok(status) if status.state == AudioPcmState::Setup => None,
                Ok(status) => Some(AudioRealtimeCreateReason::NativeState(status.state)),
                Err(source) => Some(AudioRealtimeCreateReason::Native(source)),
            };
        }
        if let Some(reason) = refusal {
            return Err(AudioRealtimeCreateError {
                device: None,
                stream: Some(stream),
                transport,
                processing,
                reason,
            });
        }
        Ok(Self {
            stream,
            transport,
            processing,
            scratch: vec![0.0; block_frames * channels],
            block_frames,
            channels,
            pending_offset: 0,
            pending_frames: 0,
            pending_valid: true,
            effects_indeterminate: false,
            counters: AudioRealtimeCounters::default(),
            phase: AudioRealtimePhase::Configured,
        })
    }

    pub const fn phase(&self) -> AudioRealtimePhase {
        self.phase
    }

    pub const fn pending_frames(&self) -> usize {
        self.pending_frames
    }

    /// False when a failed capture left pending samples of unknown content.
    pub const fn pending_samples_valid(&self) -> bool {
        self.pending_valid
    }

    /// Sticky across lifecycle recovery: later stop/prepare cannot recover frames whose native
    /// outcome is unknown.
    pub const fn effects_indeterminate(&self) -> bool {
        self.effects_indeterminate
    }

    pub const fn counters(&self) -> AudioRealtimeCounters {
        self.counters
    }

    pub fn config(&self) -> &crate::audio_pcm::AudioPcmAcceptedConfig {
        self.stream.config()
    }

    pub fn pending_samples(&self) -> &[f32] {
        let start = self.pending_offset * self.channels;
        &self.scratch[start..start + self.pending_frames * self.channels]
    }

    // A failed native control leaves the stream Faulted with indeterminate effects.
    fn control(
        &mut self,
        operation: fn(&mut AudioPcmStream) -> Result<(), AudioPcmError>,
        next: AudioRealtimePhase,
    ) -> Result<(), AudioRealtimeControlError> {
        self.phase = AudioRealtimePhase::Faulted;
        let prior_uncertainty = self.effects_indeterminate;
        self.effects_indeterminate = true;
        operation(&mut self.stream).map_err(AudioRealtimeControlError::Native)?;
        self.effects_indeterminate = prior_uncertainty;
        self.phase = next;
        Ok(())
    }

    pub fn prepare(&mut self) -> Result<(), AudioRealtimeControlError> {
        if self.pending_frames != 0 {
            return Err(AudioRealtimeControlError::PendingFrames {
                frames: self.pending_frames,
            });
        }
        self.control(AudioPcmStream::prepare, AudioRealtimePhase::Prepared)?;
        self.pending_valid = true;
        Ok(())
    }

    pub fn start(&mut self) -> Result<(), AudioRealtimeControlError> {
        if self.phase != AudioRealtimePhase::Prepared {
            return Err(AudioRealtimeControlError::InvalidPhase(self.phase));
        }
        self.control(AudioPcmStream::start, AudioRealtimePhase::Running)
    }

    /// Discards native queued data but keeps local pending samples for inspection or handoff.
    pub fn stop(&mut self) -> Result<(), AudioRealtimeControlError> {
        self.control(AudioPcmStream::drop_stream, AudioRealtimePhase::Stopped)
    }

    pub fn discard_pending(&mut self) {
        self.pending_offset = 0;
        self.pending_frames = 0;
        self.pending_valid = true;
    }

    pub fn replace_processing(
        &mut self,
        processing: Option<PcmProcessingPlan>,
    ) -> Result<Option<PcmProcessingPlan>, (Option<PcmProcessingPlan>, AudioRealtimeControlError)>
    {
        if self.pending_frames != 0 {
            return Err((
                processing,
                AudioRealtimeControlError::PendingFrames {
                    frames: self.pending_frames,
                },
            ));
        }
        if processing
            .as_ref()
            .is_some_and(|plan| !plan.matches_channel_map(self.transport.channels()))
        {
            return Err((processing, AudioRealtimeControlError::ChannelMapMismatch));
        }
        Ok(std::mem::replace(&mut self.processing, processing))
    }

    /// Native STATUS refreshes hardware and clears peak/overrange counters.
    pub fn observe_status(&mut self) -> Result<AudioPcmStatus, AudioPcmError> {
        self.stream.status()
    }

    /// Uses only the clock chosen during configuration; never restarts after a discontinuity.
    pub fn observe_timing(
        &mut self,
        request: AudioPcmTimestampRequest,
    ) -> Result<AudioPcmTimestampOutcome, AudioPcmError> {
        self.stream.status_ext(request)
    }

    /// Playback may step while Prepared (to prefill); capture requires Running.
    pub fn step(&mut self) -> Result<AudioRealtimeStep, AudioRealtimeFault> {
        let playback = self.transport.direction() == AudioPcmDirection::Playback;
        if self.phase != AudioRealtimePhase::Running
            && !(playback && self.phase == AudioRealtimePhase::Prepared)
        {
            return Err(AudioRealtimeFault::InvalidPhase(self.phase));
        }
        if playback {
            self.playback_step()
        } else {
            self.capture_step()
        }
    }

    fn playback_step(&mut self) -> Result<AudioRealtimeStep, AudioRealtimeFault> {
        let AudioRealtimeTransport::Playback(input) = &mut self.transport else {
            unreachable!("playback transport")
        };
        let mut closed = input.readiness().producer_closed;
        let mut loaded = 0;
        if self.pending_frames == 0 {
            let read = input.pop_interleaved(&mut self.scratch, PcmUnderflow::LeaveUnfilled);
            let read = read.map_err(|source| self.fail(AudioRealtimeFault::Ring(source), false))?;
            loaded = read.frames_read;
            closed |= read.producer_closed;
            self.pending_offset = 0;
            self.pending_frames = loaded;
            self.counters.ring_frames_read =
                self.counters.ring_frames_read.saturating_add(loaded as u64);
            if loaded == 0 {
                return Ok(AudioRealtimeStep {
                    kind: AudioRealtimeStepKind::PlaybackInputEmpty,
                    loaded_frames: 0,
                    native_transfer: None,
                    published_frames: 0,
                    playback_producer_closed: closed,
                });
            }
            self.process_pending(loaded)?;
        }
        let start = self.pending_offset * self.channels;
        let end = start + self.pending_frames * self.channels;
        self.counters.transfer_attempts = self.counters.transfer_attempts.saturating_add(1);
        let outcome = self.stream.write_f32(&self.scratch[start..end]);
        let transfer = outcome.map_err(|source| self.native_failure(source))?;
        if let AudioPcmTransfer::Frames {
            frames,
            requested_frames,
        } = transfer
        {
            if requested_frames != self.pending_frames || frames > self.pending_frames {
                return Err(self.fail(AudioRealtimeFault::MalformedTransfer, true));
            }
            self.counters.native_frames = self.counters.native_frames.saturating_add(frames as u64);
            self.advance_pending(frames);
        }
        Ok(AudioRealtimeStep {
            kind: self.classify_boundary(transfer, AudioRealtimeStepKind::Playback),
            loaded_frames: loaded,
            native_transfer: Some(transfer),
            published_frames: 0,
            playback_producer_closed: closed,
        })
    }

    fn capture_step(&mut self) -> Result<AudioRealtimeStep, AudioRealtimeFault> {
        let mut native = None;
        let step = |kind, native, published_frames| AudioRealtimeStep {
            kind,
            loaded_frames: 0,
            native_transfer: native,
            published_frames,
            playback_producer_closed: false,
        };
        if self.pending_frames == 0 {
            self.counters.transfer_attempts = self.counters.transfer_attempts.saturating_add(1);
            let outcome = self.stream.read_f32(&mut self.scratch);
            let transfer = outcome.map_err(|source| self.native_failure(source))?;
            native = Some(transfer);
            let frames = match transfer {
                AudioPcmTransfer::Frames {
                    frames,
                    requested_frames,
                } if requested_frames == self.block_frames && frames <= self.block_frames => frames,
                AudioPcmTransfer::Frames { .. } => {
                    return Err(self.fail(AudioRealtimeFault::MalformedTransfer, true));
                }
                _ => {
                    return Ok(step(
                        self.classify_boundary(transfer, AudioRealtimeStepKind::Capture),
                        native,
                        0,
                    ));
                }
            };
            self.counters.native_frames = self.counters.native_frames.saturating_add(frames as u64);
            self.pending_offset = 0;
            self.pending_frames = frames;
            if frames == 0 {
                return Ok(step(AudioRealtimeStepKind::Capture, native, 0));
            }
            self.process_pending(frames)?;
        }
        let AudioRealtimeTransport::Capture(output) = &mut self.transport else {
            unreachable!("capture transport")
        };
        let available = output
            .writable_frames()
            .map(|available| available.min(self.pending_frames));
        let frames =
            available.map_err(|source| self.fail(AudioRealtimeFault::Ring(source), false))?;
        if frames == 0 {
            return Ok(step(AudioRealtimeStepKind::CaptureBackpressure, native, 0));
        }
        let AudioRealtimeTransport::Capture(output) = &mut self.transport else {
            unreachable!("capture transport")
        };
        let start = self.pending_offset * self.channels;
        let published =
            output.push_interleaved(&self.scratch[start..start + frames * self.channels]);
        let published =
            published.map_err(|source| self.fail(AudioRealtimeFault::Ring(source), false))?;
        self.counters.ring_frames_written = self
            .counters
            .ring_frames_written
            .saturating_add(published as u64);
        self.advance_pending(published);
        Ok(step(AudioRealtimeStepKind::Capture, native, published))
    }

    fn process_pending(&mut self, frames: usize) -> Result<(), AudioRealtimeFault> {
        let Some(processing) = &self.processing else {
            return Ok(());
        };
        if let Err(source) =
            processing.process_in_place(&mut self.scratch[..frames * self.channels])
        {
            self.pending_valid = false;
            return Err(self.fail(AudioRealtimeFault::Processing(source), false));
        }
        Ok(())
    }

    fn advance_pending(&mut self, frames: usize) {
        self.pending_offset += frames;
        self.pending_frames -= frames;
        if self.pending_frames == 0 {
            self.pending_offset = 0;
        }
    }

    fn classify_boundary(
        &mut self,
        transfer: AudioPcmTransfer,
        ordinary: AudioRealtimeStepKind,
    ) -> AudioRealtimeStepKind {
        if matches!(
            transfer,
            AudioPcmTransfer::Xrun | AudioPcmTransfer::Suspended | AudioPcmTransfer::Disconnected
        ) {
            self.phase = AudioRealtimePhase::Faulted;
            AudioRealtimeStepKind::NativeBoundary
        } else {
            ordinary
        }
    }

    fn fail(&mut self, fault: AudioRealtimeFault, indeterminate: bool) -> AudioRealtimeFault {
        self.phase = AudioRealtimePhase::Faulted;
        self.effects_indeterminate |= indeterminate;
        fault
    }

    // Invalid captured samples keep their transferred extent as invalid pending frames; an
    // indeterminate capture marks the whole block pending and invalid.
    fn native_failure(&mut self, source: AudioPcmError) -> AudioRealtimeFault {
        let capture = self.transport.direction() == AudioPcmDirection::Capture;
        if let AudioPcmError::InvalidCapturedSamples { frames_transferred } = &source {
            if capture && *frames_transferred <= self.block_frames {
                self.pending_offset = 0;
                self.pending_frames = *frames_transferred;
                self.pending_valid = false;
                self.counters.native_frames = self
                    .counters
                    .native_frames
                    .saturating_add(*frames_transferred as u64);
            }
        }
        let indeterminate = matches!(
            &source,
            AudioPcmError::TransferIndeterminate { .. }
                | AudioPcmError::MappingCommitIndeterminate { .. }
                | AudioPcmError::MalformedResponse
        );
        if indeterminate && capture {
            self.pending_offset = 0;
            self.pending_frames = self.block_frames;
            self.pending_valid = false;
        }
        self.fail(AudioRealtimeFault::Native(source), indeterminate)
    }

    /// Moves every native, transport and storage owner out without closing or stopping it; hand
    /// these to the control thread before stop or drop.
    pub fn into_parts(self) -> AudioRealtimeParts {
        AudioRealtimeParts {
            stream: self.stream,
            transport: self.transport,
            processing: self.processing,
            scratch: self.scratch,
            pending_offset_frames: self.pending_offset,
            pending_frames: self.pending_frames,
        }
    }
}

pub struct AudioRealtimeParts {
    pub stream: AudioPcmStream,
    pub transport: AudioRealtimeTransport,
    pub processing: Option<PcmProcessingPlan>,
    pub scratch: Vec<f32>,
    pub pending_offset_frames: usize,
    pub pending_frames: usize,
}
