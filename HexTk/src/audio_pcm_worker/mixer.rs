//! Module: hex_toolkit::audio_pcm_worker::mixer
//! Purpose: Bind mixer changes, finite mixes and ongoing ring mixes to native PCM.
//! Created: 2026-10-06
//! Architecture: Weak controller callbacks coalesce into next-batch plan validation.
//! Faults await cancelled native work and retain samples, outcomes and provenance.
use super::bridge::{
    AudioPcmBridgeCompletion, AudioPcmBridgeFailure, AudioPcmBridgeFuture,
    AudioPcmBridgeProcessingPlanError,
};
use super::notified::{MixerReadiness, PcmNotifiedConsumer};
use super::{
    AudioPcmFuture, AudioPcmRejection, AudioPcmStreamingCompletion, AudioPcmStreamingFailure,
    AudioPcmStreamingFuture, AudioPcmStreamingTermination, AudioPcmSubmissionError, AudioPcmWorker,
    AudioPcmWorkerClosedFuture, AudioPcmWorkerError, AudioPcmWorkerReply, AudioPcmWorkerRequest,
    WeakAudioPcmWorker,
};
use crate::audio::{
    AudioBackend, AudioController, AudioSelection, AudioSnapshot, ChannelPosition, MAX_PCM_FRAMES,
    WeakAudioController,
};
use crate::audio_pcm::{AudioPcmDirection, AudioPcmEndpoint, AudioPcmFormat, MAX_AUDIO_PCM_RATE};
use crate::audio_process::{
    PcmMixInput, PcmMixOutputPolicy, PcmMixPlanReplacementError, PcmMixer, PcmMixingError,
    PcmMixingPlan, PcmProcessingError, PcmProcessingPlan, PcmRingMixError, PcmRingMixProgress,
    PcmRingMixStep, PcmRingMixUnderrun, PcmRingMixer, PcmRingMixerParts,
};
use crate::audio_resample::{
    PcmResampleConfig, PcmResampleError, PcmResampleFilterInfo, PcmResampleOutput,
    PcmResampleState, PcmResampler,
};
use crate::signal::HandlerId;
use std::cell::{Cell, RefCell};
use std::future::Future;
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

fn normalized(sample: &f32) -> bool {
    (-1.0..=1.0).contains(sample)
}

// Whether a cached Info reply matches the explicit float playback endpoint, rate and map.
fn info_matches(
    reply: &Result<AudioPcmWorkerReply, AudioPcmWorkerError>,
    endpoint: AudioPcmEndpoint,
    rate: u32,
    positions: &[ChannelPosition],
) -> bool {
    matches!(reply, Ok(AudioPcmWorkerReply::Info { info, config, .. })
        if info.endpoint == endpoint && endpoint.direction == AudioPcmDirection::Playback
            && config.format == AudioPcmFormat::FloatLe && config.rate == rate
            && config.channels == positions.len() && config.positions.as_slice() == positions)
}

// Stores the caller waker for a signal and returns a wake handle for stop/nudge requests.
fn install_waker(slot: &Mutex<Option<Waker>>, context: &Context<'_>) {
    let previous = super::lock(slot).replace(context.waker().clone());
    drop(previous);
}

fn wake(slot: &Mutex<Option<Waker>>) -> bool {
    let waker = super::lock(slot).take();
    waker.map(Waker::wake).is_some()
}

/// Explicit caller association; logical card IDs are never interpreted as ALSA
/// indices. Mode order must match the ring and lazily accepted native PCM order.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioPcmMixerBridgeBinding {
    pub selection: AudioSelection,
    /// Exact caller-selected native endpoint retained by the PCM worker.
    pub endpoint: AudioPcmEndpoint,
}

/// First logical attachment failure, separate from native bridge results.
#[derive(Debug)]
pub enum AudioPcmMixerBridgeFault {
    /// Source selection disappeared or changed; later restoration does not resume.
    SelectionChanged {
        observed: Option<AudioSelection>,
    },
    /// Ring or snapshot order/count differs from the declared mode.
    ChannelMapMismatch,
    CardMissing,
    /// Selected card no longer advertises the bound mode.
    UnsupportedMode,
    /// Native endpoint differs from the caller's explicit association.
    NativeEndpointMismatch {
        observed: AudioPcmEndpoint,
    },
    /// Bridge resources already transferred before attachment.
    BridgeFinished,
    /// Last owning controller disappeared; attachment never keeps it alive.
    ControllerDropped,
    Processing(PcmProcessingError),
    /// Bridge rejected next-batch replacement; the rejected plan remains owned.
    PlanRejected(AudioPcmBridgeProcessingPlanError),
}

/// Failed attachment retains the original bridge and caller association.
pub struct AudioPcmMixerBridgeBindError {
    pub bridge: AudioPcmBridgeFuture,
    pub binding: AudioPcmMixerBridgeBinding,
    pub fault: AudioPcmMixerBridgeFault,
}

impl std::fmt::Debug for AudioPcmMixerBridgeBindError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AudioPcmMixerBridgeBindError")
            .field("binding", &self.binding)
            .field("fault", &self.fault)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Display for AudioPcmMixerBridgeBindError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "PCM mixer attachment rejected: {:?}", self.fault)
    }
}

impl std::error::Error for AudioPcmMixerBridgeBindError {}

/// Exactly-once terminal envelope. A logical fault can accompany native success
/// or failure; original buffers stay inside the unchanged bridge result.
#[derive(Debug)]
pub struct AudioPcmMixerBridgeOutcome {
    pub binding: AudioPcmMixerBridgeBinding,
    /// First attachment fault, if any; no rollback or native silence is implied.
    pub fault: Option<AudioPcmMixerBridgeFault>,
    pub bridge: Result<AudioPcmBridgeCompletion, AudioPcmBridgeFailure>,
}

/// Repeated terminal poll; no payload or sample buffer is cloned.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPcmMixerBridgeError {
    AlreadyTaken,
}

impl std::fmt::Display for AudioPcmMixerBridgeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("PCM mixer bridge outcome already transferred")
    }
}

impl std::error::Error for AudioPcmMixerBridgeError {}

#[derive(Default)]
struct Mailbox {
    active: bool,
    fault: Option<AudioPcmMixerBridgeFault>,
    waker: Option<Waker>,
}

fn latch(mailbox: &RefCell<Mailbox>, fault: AudioPcmMixerBridgeFault) {
    mailbox.borrow_mut().fault.get_or_insert(fault);
}

fn notify(mailbox: &RefCell<Mailbox>, fault: Option<AudioPcmMixerBridgeFault>) {
    let waker = {
        let mut state = mailbox.borrow_mut();
        if !state.active {
            return;
        }
        if let Some(fault) = fault {
            state.fault.get_or_insert(fault);
        }
        state.waker.take()
    };
    if let Some(waker) = waker {
        waker.wake();
    }
}

// Dropped with the registered callback, which reports controller destruction.
struct SourceDropGuard {
    mailbox: Weak<RefCell<Mailbox>>,
    armed: Rc<Cell<bool>>,
}

impl Drop for SourceDropGuard {
    fn drop(&mut self) {
        if let (true, Some(mailbox)) = (self.armed.get(), self.mailbox.upgrade()) {
            notify(&mailbox, Some(AudioPcmMixerBridgeFault::ControllerDropped));
        }
    }
}

fn validate_snapshot(
    binding: AudioPcmMixerBridgeBinding,
    snapshot: &AudioSnapshot,
) -> Result<PcmProcessingPlan, AudioPcmMixerBridgeFault> {
    if snapshot.selection != Some(binding.selection) {
        return Err(AudioPcmMixerBridgeFault::SelectionChanged {
            observed: snapshot.selection,
        });
    }
    let positions = binding.selection.mode.channels();
    if snapshot.channels.len() != positions.len()
        || !snapshot
            .channels
            .iter()
            .zip(positions)
            .all(|(channel, position)| channel.position == *position)
    {
        return Err(AudioPcmMixerBridgeFault::ChannelMapMismatch);
    }
    PcmProcessingPlan::new(snapshot.global_volume, &snapshot.channels)
        .map_err(AudioPcmMixerBridgeFault::Processing)
}

fn read_plan<B: AudioBackend + 'static>(
    controller: &AudioController<B>,
    binding: AudioPcmMixerBridgeBinding,
) -> Result<PcmProcessingPlan, AudioPcmMixerBridgeFault> {
    let cards = controller.cards();
    let Some(card) = cards
        .iter()
        .find(|card| card.id() == binding.selection.card)
    else {
        return Err(AudioPcmMixerBridgeFault::CardMissing);
    };
    if !card.modes().contains(&binding.selection.mode) {
        return Err(AudioPcmMixerBridgeFault::UnsupportedMode);
    }
    validate_snapshot(binding, &controller.snapshot())
}

fn refresh<B: AudioBackend + 'static>(
    controller: &WeakAudioController<B>,
    binding: AudioPcmMixerBridgeBinding,
    mailbox: &RefCell<Mailbox>,
    bridge: &mut AudioPcmBridgeFuture,
) {
    if mailbox.borrow().fault.is_none() {
        let plan = match controller.upgrade() {
            Some(controller) => read_plan(&controller, binding),
            None => Err(AudioPcmMixerBridgeFault::ControllerDropped),
        };
        match plan {
            Err(fault) => latch(mailbox, fault),
            Ok(plan) => {
                let same = bridge.processing_plan().is_some_and(|old| {
                    old.master_volume() == plan.master_volume()
                        && old.channel_controls() == plan.channel_controls()
                });
                if !same {
                    if let Err(error) = bridge.replace_processing_plan(Some(plan)) {
                        latch(mailbox, AudioPcmMixerBridgeFault::PlanRejected(error));
                    }
                }
            }
        }
    }
    if mailbox.borrow().fault.is_some() {
        bridge.cancellation().cancel();
    }
}

/// Local !Send controller/bridge wrapper with one weak coalescing callback. Each batch rechecks
/// catalog and selection before installing the next plan.
pub struct AudioPcmMixerBridge<B: AudioBackend + 'static> {
    controller: WeakAudioController<B>,
    binding: AudioPcmMixerBridgeBinding,
    bridge: Option<AudioPcmBridgeFuture>,
    mailbox: Rc<RefCell<Mailbox>>,
    armed: Rc<Cell<bool>>,
    handler: Option<HandlerId>,
}

impl<B: AudioBackend + 'static> Unpin for AudioPcmMixerBridge<B> {}

impl<B: AudioBackend + 'static> AudioPcmMixerBridge<B> {
    /// Bind and install a complete initial software plan without native work. Failure returns
    /// bridge ownership.
    pub fn bind(
        controller: &AudioController<B>,
        mut bridge: AudioPcmBridgeFuture,
        binding: AudioPcmMixerBridgeBinding,
    ) -> Result<Self, AudioPcmMixerBridgeBindError> {
        let result = (|| {
            let Some((endpoint, positions)) = bridge.binding_metadata() else {
                return Err(AudioPcmMixerBridgeFault::BridgeFinished);
            };
            if endpoint != binding.endpoint {
                return Err(AudioPcmMixerBridgeFault::NativeEndpointMismatch {
                    observed: endpoint,
                });
            }
            if positions != binding.selection.mode.channels() {
                return Err(AudioPcmMixerBridgeFault::ChannelMapMismatch);
            }
            let plan = read_plan(controller, binding)?;
            bridge
                .replace_processing_plan(Some(plan))
                .map_err(AudioPcmMixerBridgeFault::PlanRejected)?;
            Ok(())
        })();
        if let Err(fault) = result {
            return Err(AudioPcmMixerBridgeBindError {
                bridge,
                binding,
                fault,
            });
        }
        let mailbox = Rc::new(RefCell::new(Mailbox {
            active: true,
            ..Mailbox::default()
        }));
        let armed = Rc::new(Cell::new(true));
        let guard = SourceDropGuard {
            mailbox: Rc::downgrade(&mailbox),
            armed: armed.clone(),
        };
        let weak = Rc::downgrade(&mailbox);
        let handler = controller.connect_changed(move |change| {
            let _keep_guard = &guard;
            if let Some(mailbox) = weak.upgrade() {
                notify(&mailbox, validate_snapshot(binding, &change.current).err());
            }
        });
        Ok(Self {
            controller: controller.downgrade(),
            binding,
            bridge: Some(bridge),
            mailbox,
            armed,
            handler: Some(handler),
        })
    }

    /// None means terminal bridge resources have already transferred.
    pub fn cancellation(&self) -> Option<super::AudioPcmBridgeCancellation> {
        self.bridge.as_ref().map(AudioPcmBridgeFuture::cancellation)
    }

    fn detach(&mut self) {
        self.armed.set(false);
        let waker = {
            let mut state = self.mailbox.borrow_mut();
            state.active = false;
            state.waker.take()
        };
        drop(waker);
        if let (Some(handler), Some(controller)) = (self.handler.take(), self.controller.upgrade())
        {
            controller.disconnect_changed(handler);
        }
    }
}

impl<B: AudioBackend + 'static> Future for AudioPcmMixerBridge<B> {
    type Output = Result<AudioPcmMixerBridgeOutcome, AudioPcmMixerBridgeError>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let Some(bridge) = this.bridge.as_mut() else {
            return Poll::Ready(Err(AudioPcmMixerBridgeError::AlreadyTaken));
        };
        let previous = this
            .mailbox
            .borrow_mut()
            .waker
            .replace(context.waker().clone());
        drop(previous);
        refresh(&this.controller, this.binding, &this.mailbox, bridge);
        let (controller, binding, mailbox) = (&this.controller, this.binding, &this.mailbox);
        let Poll::Ready(result) = bridge.poll_with_boundary(context, &mut |bridge| {
            refresh(controller, binding, mailbox, bridge)
        }) else {
            // Source changes can arrive inside native scheduling; cancellation wakes retained work.
            if this.mailbox.borrow().fault.is_some() {
                bridge.cancellation().cancel();
            }
            return Poll::Pending;
        };
        this.detach();
        drop(this.bridge.take());
        let fault = this.mailbox.borrow_mut().fault.take();
        Poll::Ready(Ok(AudioPcmMixerBridgeOutcome {
            binding: this.binding,
            fault,
            bridge: result,
        }))
    }
}

impl<B: AudioBackend + 'static> Drop for AudioPcmMixerBridge<B> {
    fn drop(&mut self) {
        self.detach();
    }
}

/// Caller-declared common frame interval. Origins are application timeline labels,
/// not hardware/audio-clock observations.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioPcmMixAlignment {
    pub start_frame: u64,
    /// Exact complete frame count, including explicit zero-source silence.
    pub frames: usize,
    pub sample_rate: u32,
}

impl AudioPcmMixAlignment {
    fn valid(&self) -> bool {
        self.sample_rate != 0
            && self.sample_rate <= MAX_AUDIO_PCM_RATE
            && self.start_frame.checked_add(self.frames as u64).is_some()
    }
}

/// Original source ownership for an aligned finite mix; samples remain unchanged.
#[derive(Debug)]
pub struct AudioPcmMixOwnedInput {
    pub channels: Vec<ChannelPosition>,
    /// Complete finite normalized f32 samples; no implicit short-source padding.
    pub samples: Vec<f32>,
    pub start_frame: u64,
    pub sample_rate: u32,
}

/// Admission failure before mixing or native submission.
#[derive(Clone, Debug)]
pub enum AudioPcmMixPlaybackCreateReason {
    /// Rate/origin interval is invalid or its exclusive end would overflow.
    InvalidAlignment,
    /// A source declares a different application origin or rate.
    AlignmentMismatch {
        stream: usize,
    },
    /// Source count differs from the installed mixing plan.
    InputCount,
    /// Native float playback requires a normalized final output policy.
    UnnormalizedPolicy,
    Mixing(PcmMixingError),
    /// Worker request preflight rejected the output shape.
    Worker(AudioPcmRejection),
    Resampling(AudioPcmMixResampleReason),
}

/// Disposition of a complete finite conversion, including its filter tail.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPcmMixResampleTail {
    /// Every finished source must have exactly the requested destination length.
    RequireExactOutput,
    /// Mix the requested prefix; retain the complete converted vector and suffix.
    RetainOutputSuffix,
}

/// Pure preparation rejection. Prior completed or partial conversions remain owned.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPcmMixResampleReason {
    /// Invalid destination rate, length or exclusive timeline end.
    Destination,
    /// Source count differs from the mixing plan.
    Capacity,
    /// Source map differs from its routing source.
    ChannelMap { stream: usize },
    /// Source rate, shape, origin interval or normalized sample is invalid.
    Source { stream: usize },
    /// Source/destination origins represent different exact rational times.
    Origin { stream: usize },
    /// Converted length exceeds MAX_PCM_FRAMES or the chosen tail policy.
    Length { stream: usize },
    Converter {
        stream: usize,
        source: PcmResampleError,
    },
    /// Unexpected no-progress or count result; no implicit retry.
    Progress { stream: usize },
}

/// One source's local conversion; converted_samples includes any unplayed suffix.
pub struct AudioPcmMixResampledSource {
    pub stream: usize,
    /// Converter after actual work, if the rates differed.
    pub converter: Option<PcmResampler>,
    pub converted_samples: Vec<f32>,
    pub input_consumed: usize,
    /// Valid converted destination frames, including the finite filter tail.
    pub produced_frames: usize,
    /// Destination prefix selected for mixing; zero until this source is ready.
    pub selected_frames: usize,
    pub padding_frames_added: usize,
    pub clipped_samples: usize,
}

impl AudioPcmMixResampledSource {
    pub fn filter_info(&self) -> Option<PcmResampleFilterInfo> {
        self.converter.as_ref().map(PcmResampler::filter_info)
    }
}

impl std::fmt::Debug for AudioPcmMixResampledSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioPcmMixResampledSource")
            .field("stream", &self.stream)
            .field("state", &self.converter.as_ref().map(PcmResampler::state))
            .field("input_consumed", &self.input_consumed)
            .field("produced_frames", &self.produced_frames)
            .field("selected_frames", &self.selected_frames)
            .field("clipped_samples", &self.clipped_samples)
            .finish_non_exhaustive()
    }
}

/// Original rate-domain sources and conversion provenance; on rejection sources hold the
/// attempted prefix.
#[derive(Debug)]
pub struct AudioPcmMixResamplingRecovery {
    pub original_inputs: Vec<AudioPcmMixOwnedInput>,
    pub tail: AudioPcmMixResampleTail,
    pub sources: Vec<AudioPcmMixResampledSource>,
}

/// Preparation or exact-mix admission error; no native work was admitted.
#[derive(Debug)]
pub struct AudioPcmMixResampledCreateError {
    pub playback: AudioPcmMixPlaybackCreateError,
    pub resampling: AudioPcmMixResamplingRecovery,
}

impl std::fmt::Display for AudioPcmMixResampledCreateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.playback, f)
    }
}

impl std::error::Error for AudioPcmMixResampledCreateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.playback)
    }
}

/// Unadmitted resources; no constructor rejection loses a source or mixer.
pub struct AudioPcmMixPlaybackCreateError {
    pub mixer: PcmMixer,
    pub alignment: AudioPcmMixAlignment,
    pub inputs: Vec<AudioPcmMixOwnedInput>,
    pub reason: AudioPcmMixPlaybackCreateReason,
}

impl std::fmt::Debug for AudioPcmMixPlaybackCreateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioPcmMixPlaybackCreateError")
            .field("alignment", &self.alignment)
            .field("reason", &self.reason)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Display for AudioPcmMixPlaybackCreateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "mixed PCM playback rejected: {:?}", self.reason)
    }
}

impl std::error::Error for AudioPcmMixPlaybackCreateError {}

/// First local orchestration fault; native failures remain owned separately.
#[derive(Debug)]
pub enum AudioPcmMixPlaybackFault {
    /// Stop was requested; an in-flight or completed transfer can still win.
    Cancelled,
    /// Last worker owner disappeared; this future keeps only weak admission.
    WorkerUnavailable,
    /// Info could not be admitted; the error is in info_rejection.
    InfoRejected,
    /// Info failed or returned another reply kind, retained in info.
    InfoFailed,
    /// Confirmed endpoint/format/rate/count/map differs from the batch.
    NativeConfigurationMismatch,
    /// Native sample admission rejected; the mixed vector stays in the rejection.
    PlaybackRejected,
}

/// Ownership of the mixed-vector request.
#[derive(Debug)]
pub enum AudioPcmMixPlaybackNative {
    /// No sample request was submitted; unsubmitted_output owns the mixed vector.
    NotSubmitted,
    Rejected(AudioPcmSubmissionError),
    Finished(Result<AudioPcmStreamingCompletion, AudioPcmStreamingFailure>),
}

/// Once-owned processing and transfer history; inputs and mixer return.
pub struct AudioPcmMixPlaybackOutcome {
    pub alignment: AudioPcmMixAlignment,
    pub inputs: Vec<AudioPcmMixOwnedInput>,
    pub resampling: Option<AudioPcmMixResamplingRecovery>,
    pub mixer: PcmMixer,
    pub info: Option<Result<AudioPcmWorkerReply, AudioPcmWorkerError>>,
    pub info_rejection: Option<AudioPcmSubmissionError>,
    pub native: AudioPcmMixPlaybackNative,
    /// Mixed buffer when it never reached sample submission.
    pub unsubmitted_output: Option<Vec<f32>>,
    pub fault: Option<AudioPcmMixPlaybackFault>,
    pub stop_requested: bool,
}

impl std::fmt::Debug for AudioPcmMixPlaybackOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioPcmMixPlaybackOutcome")
            .field("alignment", &self.alignment)
            .field("fault", &self.fault)
            .field("native", &self.native)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPcmMixPlaybackError {
    AlreadyTaken,
}

impl std::fmt::Display for AudioPcmMixPlaybackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("mixed PCM playback outcome already transferred")
    }
}

impl std::error::Error for AudioPcmMixPlaybackError {}

struct MixPlaybackStop {
    requested: AtomicBool,
    finished: AtomicBool,
    waker: Mutex<Option<Waker>>,
}

/// Cloneable stop signal; await the original future afterwards to recover native effects.
#[derive(Clone)]
pub struct AudioPcmMixPlaybackCancellation {
    signal: Arc<MixPlaybackStop>,
}

impl AudioPcmMixPlaybackCancellation {
    /// True is a new request, not native cancellation acknowledgement.
    pub fn cancel(&self) -> bool {
        if self.signal.finished.load(Ordering::Acquire)
            || self.signal.requested.swap(true, Ordering::AcqRel)
        {
            return false;
        }
        wake(&self.signal.waker);
        true
    }
}

enum MixPlaybackPhase {
    Initial,
    Info(AudioPcmFuture),
    Native(AudioPcmStreamingFuture),
    Done,
}

/// One aligned multi-stream mix then finite native playback; construction mixes once.
pub struct AudioPcmMixPlaybackFuture {
    worker: WeakAudioPcmWorker,
    endpoint: AudioPcmEndpoint,
    mixer: Option<PcmMixer>,
    alignment: AudioPcmMixAlignment,
    inputs: Vec<AudioPcmMixOwnedInput>,
    resampling: Option<AudioPcmMixResamplingRecovery>,
    output: Option<Vec<f32>>,
    info: Option<Result<AudioPcmWorkerReply, AudioPcmWorkerError>>,
    info_rejection: Option<AudioPcmSubmissionError>,
    phase: MixPlaybackPhase,
    signal: Arc<MixPlaybackStop>,
}

impl AudioPcmMixPlaybackFuture {
    /// Prepare finite source-rate conversions, then use the exact constructor; origins must satisfy
    /// source_start/source_rate == destination_start/destination_rate.
    pub fn new_resampled(
        worker: &AudioPcmWorker,
        mixer: PcmMixer,
        alignment: AudioPcmMixAlignment,
        inputs: Vec<AudioPcmMixOwnedInput>,
        tail: AudioPcmMixResampleTail,
    ) -> Result<Self, AudioPcmMixResampledCreateError> {
        let mut resampling = AudioPcmMixResamplingRecovery {
            original_inputs: inputs,
            tail,
            sources: Vec::new(),
        };
        let mut aligned = Vec::new();
        if let Err(reason) =
            prepare_mix_resampling(&mixer, alignment, &mut resampling, &mut aligned)
        {
            return Err(AudioPcmMixResampledCreateError {
                playback: AudioPcmMixPlaybackCreateError {
                    mixer,
                    alignment,
                    inputs: aligned,
                    reason: AudioPcmMixPlaybackCreateReason::Resampling(reason),
                },
                resampling,
            });
        }
        match Self::new(worker, mixer, alignment, aligned) {
            Ok(mut future) => {
                future.resampling = Some(resampling);
                Ok(future)
            }
            Err(playback) => Err(AudioPcmMixResampledCreateError {
                playback,
                resampling,
            }),
        }
    }

    /// Validate alignment, preflight native output shape, then mix once; errors keep the mixer
    /// and inputs. Only normalized output policies enter native playback.
    pub fn new(
        worker: &AudioPcmWorker,
        mut mixer: PcmMixer,
        alignment: AudioPcmMixAlignment,
        inputs: Vec<AudioPcmMixOwnedInput>,
    ) -> Result<Self, AudioPcmMixPlaybackCreateError> {
        use AudioPcmMixPlaybackCreateReason as Reason;
        let reject = |mixer, inputs, reason| {
            Err(AudioPcmMixPlaybackCreateError {
                mixer,
                alignment,
                inputs,
                reason,
            })
        };
        if !alignment.valid() {
            return reject(mixer, inputs, Reason::InvalidAlignment);
        }
        if inputs.len() != mixer.plan().sources().len() {
            return reject(mixer, inputs, Reason::InputCount);
        }
        if mixer.plan().output_policy() == PcmMixOutputPolicy::PreserveFinite {
            return reject(mixer, inputs, Reason::UnnormalizedPolicy);
        }
        if let Some(stream) = inputs.iter().position(|input| {
            input.start_frame != alignment.start_frame || input.sample_rate != alignment.sample_rate
        }) {
            return reject(mixer, inputs, Reason::AlignmentMismatch { stream });
        }
        let request =
            AudioPcmWorkerRequest::WriteFloat(vec![
                0.0;
                alignment.frames
                    * mixer.plan().output_channels().len()
            ]);
        if let Err(reason) = worker.validate_request(&request) {
            return reject(mixer, inputs, Reason::Worker(reason));
        }
        let AudioPcmWorkerRequest::WriteFloat(mut output) = request else {
            unreachable!("float playback request")
        };
        let borrowed: Vec<PcmMixInput<'_>> = inputs
            .iter()
            .map(|input| PcmMixInput {
                channels: &input.channels,
                samples: &input.samples,
            })
            .collect();
        let mixed = mixer.process_into(&borrowed, alignment.frames, &mut output);
        drop(borrowed);
        if let Err(error) = mixed {
            return reject(mixer, inputs, Reason::Mixing(error));
        }
        Ok(Self {
            worker: worker.downgrade(),
            endpoint: worker.owner.shared.endpoint,
            mixer: Some(mixer),
            alignment,
            inputs,
            resampling: None,
            output: Some(output),
            info: None,
            info_rejection: None,
            phase: MixPlaybackPhase::Initial,
            signal: Arc::new(MixPlaybackStop {
                requested: AtomicBool::new(false),
                finished: AtomicBool::new(false),
                waker: Mutex::new(None),
            }),
        })
    }

    /// Independent stop handle; it retains no admission owner or source sample vector.
    pub fn cancellation(&self) -> AudioPcmMixPlaybackCancellation {
        AudioPcmMixPlaybackCancellation {
            signal: self.signal.clone(),
        }
    }

    fn stop_requested(&self) -> bool {
        self.signal.requested.load(Ordering::Acquire)
    }

    fn finish(
        &mut self,
        fault: Option<AudioPcmMixPlaybackFault>,
        native: AudioPcmMixPlaybackNative,
    ) -> Poll<Result<AudioPcmMixPlaybackOutcome, AudioPcmMixPlaybackError>> {
        self.phase = MixPlaybackPhase::Done;
        self.signal.finished.store(true, Ordering::Release);
        let stop_requested = self.stop_requested();
        let fault = fault.or(stop_requested.then_some(AudioPcmMixPlaybackFault::Cancelled));
        drop(super::lock(&self.signal.waker).take());
        Poll::Ready(Ok(AudioPcmMixPlaybackOutcome {
            alignment: self.alignment,
            inputs: std::mem::take(&mut self.inputs),
            resampling: self.resampling.take(),
            mixer: self.mixer.take().expect("one mixer outcome"),
            info: self.info.take(),
            info_rejection: self.info_rejection.take(),
            native,
            unsubmitted_output: self.output.take(),
            fault,
            stop_requested,
        }))
    }
}

impl Future for AudioPcmMixPlaybackFuture {
    type Output = Result<AudioPcmMixPlaybackOutcome, AudioPcmMixPlaybackError>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        use AudioPcmMixPlaybackFault as Fault;
        use AudioPcmMixPlaybackNative::NotSubmitted;
        let this = self.get_mut();
        install_waker(&this.signal.waker, context);
        loop {
            let stop = this.stop_requested();
            match &mut this.phase {
                MixPlaybackPhase::Initial => {
                    if stop {
                        return this.finish(None, NotSubmitted);
                    }
                    let Some(worker) = this.worker.upgrade() else {
                        return this.finish(Some(Fault::WorkerUnavailable), NotSubmitted);
                    };
                    match worker.submit(AudioPcmWorkerRequest::Info) {
                        Ok(future) => this.phase = MixPlaybackPhase::Info(future),
                        Err(error) => {
                            this.info_rejection = Some(error);
                            return this.finish(Some(Fault::InfoRejected), NotSubmitted);
                        }
                    }
                }
                MixPlaybackPhase::Info(future) => {
                    if stop {
                        future.cancel();
                    }
                    let Poll::Ready(result) = Pin::new(future).poll(context) else {
                        return Poll::Pending;
                    };
                    let positions = this
                        .mixer
                        .as_ref()
                        .expect("live mixer")
                        .plan()
                        .output_channels();
                    let fault = match &result {
                        Ok(AudioPcmWorkerReply::Info { .. })
                            if !info_matches(
                                &result,
                                this.endpoint,
                                this.alignment.sample_rate,
                                positions,
                            ) =>
                        {
                            Some(Fault::NativeConfigurationMismatch)
                        }
                        Ok(AudioPcmWorkerReply::Info { .. }) => None,
                        // A queued Info removed by this future's own stop is the stop, not a
                        // native failure; finish reports the Cancelled fault.
                        Err(AudioPcmWorkerError::Cancelled { .. }) if this.stop_requested() => None,
                        _ => Some(Fault::InfoFailed),
                    };
                    this.info = Some(result);
                    if fault.is_some() || this.stop_requested() {
                        return this.finish(fault, NotSubmitted);
                    }
                    let Some(worker) = this.worker.upgrade() else {
                        return this.finish(Some(Fault::WorkerUnavailable), NotSubmitted);
                    };
                    let request = AudioPcmWorkerRequest::WriteFloat(
                        this.output.take().expect("unsubmitted mixed vector"),
                    );
                    match worker.submit_streaming(request) {
                        Ok(future) => this.phase = MixPlaybackPhase::Native(future),
                        Err(error) => {
                            return this.finish(
                                Some(Fault::PlaybackRejected),
                                AudioPcmMixPlaybackNative::Rejected(error),
                            );
                        }
                    }
                }
                MixPlaybackPhase::Native(future) => {
                    if stop {
                        future.cancel();
                    }
                    let Poll::Ready(result) = Pin::new(future).poll(context) else {
                        return Poll::Pending;
                    };
                    return this.finish(None, AudioPcmMixPlaybackNative::Finished(result));
                }
                MixPlaybackPhase::Done => {
                    return Poll::Ready(Err(AudioPcmMixPlaybackError::AlreadyTaken));
                }
            }
        }
    }
}

impl Drop for AudioPcmMixPlaybackFuture {
    fn drop(&mut self) {
        self.signal.requested.store(true, Ordering::Release);
        self.signal.finished.store(true, Ordering::Release);
        match &self.phase {
            MixPlaybackPhase::Info(future) => {
                future.cancel();
            }
            MixPlaybackPhase::Native(future) => {
                future.cancel();
            }
            _ => {}
        }
    }
}

fn prepare_mix_resampling(
    mixer: &PcmMixer,
    alignment: AudioPcmMixAlignment,
    recovery: &mut AudioPcmMixResamplingRecovery,
    aligned: &mut Vec<AudioPcmMixOwnedInput>,
) -> Result<(), AudioPcmMixResampleReason> {
    use AudioPcmMixResampleReason as Reason;
    if !alignment.valid() || alignment.frames > mixer.max_frames() {
        return Err(Reason::Destination);
    }
    let inputs = &recovery.original_inputs;
    if inputs.len() != mixer.plan().sources().len() {
        return Err(Reason::Capacity);
    }
    // Validate every original, including unselected suffixes, before conversion.
    for (stream, input) in inputs.iter().enumerate() {
        if input.channels.as_slice() != mixer.plan().sources()[stream].routing.input_channels() {
            return Err(Reason::ChannelMap { stream });
        }
        let channels = input.channels.len();
        if input.sample_rate == 0
            || input.sample_rate > MAX_AUDIO_PCM_RATE
            || input.samples.len() % channels != 0
            || input
                .start_frame
                .checked_add((input.samples.len() / channels) as u64)
                .is_none()
            || !input.samples.iter().all(normalized)
        {
            return Err(Reason::Source { stream });
        }
        if u128::from(input.start_frame) * u128::from(alignment.sample_rate)
            != u128::from(alignment.start_frame) * u128::from(input.sample_rate)
        {
            return Err(Reason::Origin { stream });
        }
    }
    for (stream, input) in inputs.iter().enumerate() {
        let channels = input.channels.len();
        let input_frames = input.samples.len() / channels;
        let converter = if input.sample_rate == alignment.sample_rate {
            None
        } else {
            Some(
                PcmResampler::new(
                    PcmResampleConfig {
                        source_rate: input.sample_rate,
                        destination_rate: alignment.sample_rate,
                        output: PcmResampleOutput::ClampNormalized,
                    },
                    &input.channels,
                )
                .map_err(|source| Reason::Converter { stream, source })?,
            )
        };
        let complete_frames = match &converter {
            Some(converter) if input_frames != 0 => {
                // Output centers k*source/destination lie below real_frames+tail_support.
                let numerator = (input_frames as u128
                    + converter.filter_info().tail_center_frames as u128)
                    * u128::from(alignment.sample_rate);
                numerator.div_ceil(u128::from(input.sample_rate)) as usize
            }
            _ => input_frames,
        };
        recovery.sources.push(AudioPcmMixResampledSource {
            stream,
            converter,
            converted_samples: Vec::new(),
            input_consumed: 0,
            produced_frames: 0,
            selected_frames: 0,
            padding_frames_added: 0,
            clipped_samples: 0,
        });
        if complete_frames > MAX_PCM_FRAMES
            || complete_frames < alignment.frames
            || (recovery.tail == AudioPcmMixResampleTail::RequireExactOutput
                && complete_frames != alignment.frames)
        {
            return Err(Reason::Length { stream });
        }
        let state = &mut recovery.sources[stream];
        state
            .converted_samples
            .resize(complete_frames * channels, 0.0);
        if let Some(converter) = &mut state.converter {
            while state.input_consumed < input_frames {
                let progress = converter
                    .process(
                        &input.samples[state.input_consumed * channels..],
                        &mut state.converted_samples[state.produced_frames * channels..],
                    )
                    .map_err(|source| Reason::Converter { stream, source })?;
                state.input_consumed += progress.input_consumed;
                state.produced_frames += progress.output_produced;
                state.clipped_samples += progress.clipped_samples;
                if progress.input_consumed == 0 && progress.output_produced == 0 {
                    return Err(Reason::Progress { stream });
                }
            }
            while converter.state() != PcmResampleState::Finished {
                let progress = converter
                    .finish(&mut state.converted_samples[state.produced_frames * channels..])
                    .map_err(|source| Reason::Converter { stream, source })?;
                state.produced_frames += progress.output_produced;
                state.padding_frames_added += progress.padding_frames_added;
                state.clipped_samples += progress.clipped_samples;
                if progress.output_produced == 0 && converter.state() != PcmResampleState::Finished
                {
                    return Err(Reason::Progress { stream });
                }
            }
        } else {
            state.converted_samples.copy_from_slice(&input.samples);
            state.input_consumed = input_frames;
            state.produced_frames = input_frames;
        }
        if state.produced_frames != complete_frames {
            return Err(Reason::Progress { stream });
        }
        aligned.push(AudioPcmMixOwnedInput {
            channels: input.channels.clone(),
            samples: state.converted_samples[..alignment.frames * channels].to_vec(),
            start_frame: alignment.start_frame,
            sample_rate: alignment.sample_rate,
        });
        state.selected_frames = alignment.frames;
    }
    Ok(())
}

/// Ongoing playback constructor failure before source consumption or native work.
#[derive(Clone, Debug)]
pub enum AudioPcmRingPlaybackCreateReason {
    /// Nonpositive/oversized block, invalid rate or overflowing caller interval.
    Alignment,
    /// The supplied ring mixer already owns an incomplete block.
    PendingBlock,
    /// Native float input requires normalized final mixer output.
    UnnormalizedPolicy,
    Worker(AudioPcmRejection),
}

/// Constructor rejection preserves the entire original ongoing mixer.
pub struct AudioPcmRingPlaybackCreateError {
    pub mixer: PcmRingMixer,
    pub alignment: AudioPcmMixAlignment,
    pub underrun: PcmRingMixUnderrun,
    pub reason: AudioPcmRingPlaybackCreateReason,
}

impl std::fmt::Debug for AudioPcmRingPlaybackCreateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioPcmRingPlaybackCreateError")
            .field("alignment", &self.alignment)
            .field("reason", &self.reason)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Display for AudioPcmRingPlaybackCreateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ongoing mixed playback rejected: {:?}", self.reason)
    }
}

impl std::error::Error for AudioPcmRingPlaybackCreateError {}

#[derive(Clone, Debug)]
pub enum AudioPcmRingPlaybackNotifiedCreateReason {
    Mixing(PcmRingMixError),
    Playback(AudioPcmRingPlaybackCreateReason),
}

/// Every notified consumer is restored on rejection; no reads or playback occur.
pub struct AudioPcmRingPlaybackNotifiedCreateError {
    pub mixer: PcmMixer,
    pub sources: Vec<PcmNotifiedConsumer>,
    pub alignment: AudioPcmMixAlignment,
    pub underrun: PcmRingMixUnderrun,
    pub reason: AudioPcmRingPlaybackNotifiedCreateReason,
}

impl std::fmt::Debug for AudioPcmRingPlaybackNotifiedCreateError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AudioPcmRingPlaybackNotifiedCreateError")
            .field("alignment", &self.alignment)
            .field("reason", &self.reason)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Display for AudioPcmRingPlaybackNotifiedCreateError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "notified mixed playback rejected: {:?}",
            self.reason
        )
    }
}

impl std::error::Error for AudioPcmRingPlaybackNotifiedCreateError {}

/// Terminal classification; native/source causes and accepted prefixes stay owned separately.
#[derive(Debug)]
pub enum AudioPcmRingPlaybackCause {
    /// Caller requested an input boundary; any started block was retained.
    InputEnded,
    /// Stop requested; any queued/running native outcome is still collected.
    Cancelled,
    WorkerUnavailable,
    /// Admission closed; recovery retains the first rejection reason.
    AdmissionClosed,
    /// Initial Info admission failed; its rejection is retained.
    InfoRejected,
    /// Initial Info failed or returned a different reply kind.
    InfoFailed,
    /// Cached endpoint/format/rate/channel order differs from the mixer.
    NativeConfigurationMismatch,
    /// Source consumption/mixing failed; staged prefixes stay owned.
    Mixing(PcmRingMixError),
    /// Output revalidation rejected before further source reads or submission.
    OutputPreflight(AudioPcmRejection),
    /// WriteFloat admission rejected the prepared vector.
    PlaybackRejected,
    /// Transfer failed or stopped before the complete block.
    NativeIncomplete,
}

/// One fully transferred block; the caller owns the vector until returning one for a new block.
#[derive(Debug)]
pub struct AudioPcmRingPlaybackBlock {
    pub alignment: AudioPcmMixAlignment,
    pub mixing: PcmRingMixProgress,
    pub native: AudioPcmStreamingCompletion,
}

/// Terminal once-owned state; staged originals survive source, mixing, admission,
/// cancellation and native partial failures.
pub struct AudioPcmRingPlaybackRecovery {
    pub alignment: AudioPcmMixAlignment,
    /// Mixer and staging; notified construction moves consumers to notified_sources.
    pub mixer: PcmRingMixerParts,
    pub notified_sources: Option<Vec<PcmNotifiedConsumer>>,
    pub info: Option<Result<AudioPcmWorkerReply, AudioPcmWorkerError>>,
    pub info_rejection: Option<AudioPcmSubmissionError>,
    /// First observed admission-closure reason; not proof that accepted work finished.
    pub admission_closed: Option<AudioPcmRejection>,
    pub native: AudioPcmMixPlaybackNative,
    /// Vector that never reached sample submission.
    pub unsubmitted_output: Option<Vec<f32>>,
    /// True only when unsubmitted_output contains this block's successful mix.
    pub unsubmitted_output_mixed: bool,
    pub delivered_blocks: u64,
    pub stop_requested: bool,
    pub input_end_requested: bool,
    pub cause: AudioPcmRingPlaybackCause,
}

impl std::fmt::Debug for AudioPcmRingPlaybackRecovery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioPcmRingPlaybackRecovery")
            .field("alignment", &self.alignment)
            .field("delivered_blocks", &self.delivered_blocks)
            .field("cause", &self.cause)
            .field("native", &self.native)
            .finish_non_exhaustive()
    }
}

/// One owned block or the single terminal recovery.
#[derive(Debug)]
pub enum AudioPcmRingPlaybackEvent {
    /// Complete native count confirmed; explicit buffer return admits a new block.
    Block(AudioPcmRingPlaybackBlock),
    Finished(AudioPcmRingPlaybackRecovery),
}

/// Local access/buffer-return rejection; errors never consume input.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPcmRingPlaybackError {
    AlreadyTaken,
    /// The last event owns the vector; return storage before another next call.
    BufferRequired,
    /// Buffer return is only admitted after a delivered full block.
    NotBetweenBlocks,
    /// Stop/end has been requested; poll to collect terminal ownership instead.
    Stopping,
    /// Vector length differs from this destination block.
    BufferShape,
    /// A returned vector contains nonfinite or unnormalized samples.
    InvalidSample,
    /// Native float playback rejects a finite but unnormalized mixing policy.
    UnnormalizedPolicy,
}

impl std::fmt::Display for AudioPcmRingPlaybackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ongoing mixed playback access rejected: {self:?}")
    }
}

impl std::error::Error for AudioPcmRingPlaybackError {}

/// Rejected buffer ownership; no vector or source samples were consumed.
#[derive(Debug)]
pub struct AudioPcmRingPlaybackContinueError {
    pub buffer: Vec<f32>,
    pub reason: AudioPcmRingPlaybackError,
}

impl std::fmt::Display for AudioPcmRingPlaybackContinueError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.reason, f)
    }
}

impl std::error::Error for AudioPcmRingPlaybackContinueError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.reason)
    }
}

/// Rejected block policy, preserving uninstalled ownership.
#[derive(Debug)]
pub enum AudioPcmRingPlaybackPlanError {
    State {
        plan: PcmMixingPlan,
        cause: AudioPcmRingPlaybackError,
    },
    Replacement(PcmMixPlanReplacementError),
}

impl std::fmt::Display for AudioPcmRingPlaybackPlanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ongoing mixed playback plan rejected: {self:?}")
    }
}

impl std::error::Error for AudioPcmRingPlaybackPlanError {}

struct RingPlaybackSignal {
    stop: AtomicBool,
    end: AtomicBool,
    finished: AtomicBool,
    waker: Mutex<Option<Waker>>,
}

/// Cloneable stop/input-end/readiness signal retaining no source vector or admission owner.
#[derive(Clone)]
pub struct AudioPcmRingPlaybackControl {
    signal: Arc<RingPlaybackSignal>,
}

impl AudioPcmRingPlaybackControl {
    fn raise(&self, flag: &AtomicBool) -> bool {
        if self.signal.finished.load(Ordering::Acquire) || flag.swap(true, Ordering::AcqRel) {
            return false;
        }
        self.nudge();
        true
    }

    /// Request cancellation; an accepted transfer still returns its outcome. No drop/drain.
    pub fn stop(&self) -> bool {
        self.raise(&self.signal.stop)
    }

    /// Prevent another fresh source block; a partial/native block completes first.
    pub fn end_input(&self) -> bool {
        self.raise(&self.signal.end)
    }

    /// Readiness nudge, needed for raw sources. True means a registered waker was woken.
    pub fn nudge(&self) -> bool {
        !self.signal.finished.load(Ordering::Acquire) && wake(&self.signal.waker)
    }
}

enum RingPlaybackPhase {
    Initial,
    Info(AudioPcmFuture),
    Collect,
    Native(AudioPcmStreamingFuture),
    BetweenBlocks,
    Done,
}

fn restore_notified_sources(
    output: &mut Vec<PcmNotifiedConsumer>,
    sources: Vec<crate::audio_stream::PcmConsumer>,
    readiness: Vec<MixerReadiness>,
) {
    output.extend(
        sources
            .into_iter()
            .zip(readiness)
            .map(|(source, readiness)| readiness.into_consumer(source)),
    );
}

/// Caller-driven raw-ring mixing with readiness-driven native playback; each full block parks
/// until buffer return. Partial/error results end with ownership.
pub struct AudioPcmRingPlayback {
    worker: WeakAudioPcmWorker,
    closed: Option<AudioPcmWorkerClosedFuture>,
    admission_closed: Option<AudioPcmRejection>,
    notified: Option<Vec<MixerReadiness>>,
    endpoint: AudioPcmEndpoint,
    mixer: Option<PcmRingMixer>,
    alignment: AudioPcmMixAlignment,
    underrun: PcmRingMixUnderrun,
    output: Option<Vec<f32>>,
    output_mixed: bool,
    delivered_blocks: u64,
    info: Option<Result<AudioPcmWorkerReply, AudioPcmWorkerError>>,
    info_rejection: Option<AudioPcmSubmissionError>,
    cause: Option<AudioPcmRingPlaybackCause>,
    phase: RingPlaybackPhase,
    signal: Arc<RingPlaybackSignal>,
}

impl AudioPcmRingPlayback {
    /// Preflight the native request shape without source reads or device calls. A supplied
    /// pending ring block rejects with ownership.
    pub fn new(
        worker: &AudioPcmWorker,
        mixer: PcmRingMixer,
        alignment: AudioPcmMixAlignment,
        underrun: PcmRingMixUnderrun,
    ) -> Result<Self, AudioPcmRingPlaybackCreateError> {
        use AudioPcmRingPlaybackCreateReason as Reason;
        let reject = |mixer, reason| {
            Err(AudioPcmRingPlaybackCreateError {
                mixer,
                alignment,
                underrun,
                reason,
            })
        };
        if alignment.frames == 0 || alignment.frames > mixer.max_frames() || !alignment.valid() {
            return reject(mixer, Reason::Alignment);
        }
        if mixer.progress().is_some_and(|progress| progress.pending) {
            return reject(mixer, Reason::PendingBlock);
        }
        if mixer.plan().output_policy() == PcmMixOutputPolicy::PreserveFinite {
            return reject(mixer, Reason::UnnormalizedPolicy);
        }
        let request =
            AudioPcmWorkerRequest::WriteFloat(vec![
                0.0;
                alignment.frames
                    * mixer.plan().output_channels().len()
            ]);
        if let Err(reason) = worker.validate_request(&request) {
            return reject(mixer, Reason::Worker(reason));
        }
        let AudioPcmWorkerRequest::WriteFloat(output) = request else {
            unreachable!("float playback request")
        };
        Ok(Self {
            worker: worker.downgrade(),
            closed: Some(worker.admission_closed()),
            admission_closed: None,
            notified: None,
            endpoint: worker.owner.shared.endpoint,
            mixer: Some(mixer),
            alignment,
            underrun,
            output: Some(output),
            output_mixed: false,
            delivered_blocks: 0,
            info: None,
            info_rejection: None,
            cause: None,
            phase: RingPlaybackPhase::Initial,
            signal: Arc::new(RingPlaybackSignal {
                stop: AtomicBool::new(false),
                end: AtomicBool::new(false),
                finished: AtomicBool::new(false),
                waker: Mutex::new(None),
            }),
        })
    }

    /// Opt into publication/closure wakes; recovery restores the notified wrappers.
    pub fn new_notified(
        worker: &AudioPcmWorker,
        mixer: PcmMixer,
        mut sources: Vec<PcmNotifiedConsumer>,
        alignment: AudioPcmMixAlignment,
        underrun: PcmRingMixUnderrun,
    ) -> Result<Self, AudioPcmRingPlaybackNotifiedCreateError> {
        use AudioPcmRingPlaybackNotifiedCreateReason as Reason;
        let reject = |mixer, sources, reason| {
            Err(AudioPcmRingPlaybackNotifiedCreateError {
                mixer,
                sources,
                alignment,
                underrun,
                reason,
            })
        };
        let (raw, readiness): (Vec<_>, Vec<_>) = sources
            .drain(..)
            .map(PcmNotifiedConsumer::into_mixer_source)
            .unzip();
        let ring = match PcmRingMixer::new(mixer, raw) {
            Ok(ring) => ring,
            Err(error) => {
                restore_notified_sources(&mut sources, error.sources, readiness);
                return reject(error.mixer, sources, Reason::Mixing(error.reason));
            }
        };
        match Self::new(worker, ring, alignment, underrun) {
            Ok(mut playback) => {
                playback.notified = Some(readiness);
                Ok(playback)
            }
            Err(error) => {
                let parts = error.mixer.into_parts();
                restore_notified_sources(&mut sources, parts.sources, readiness);
                reject(parts.mixer, sources, Reason::Playback(error.reason))
            }
        }
    }

    pub fn control(&self) -> AudioPcmRingPlaybackControl {
        AudioPcmRingPlaybackControl {
            signal: self.signal.clone(),
        }
    }

    /// Current/last source-prefix state.
    pub fn source_progress(&self) -> Option<PcmRingMixProgress> {
        self.mixer.as_ref().and_then(PcmRingMixer::progress)
    }

    /// Retained original prefix; a new block may overwrite it after buffer return.
    pub fn source_samples(&self, stream: usize) -> Option<&[f32]> {
        self.mixer.as_ref()?.source_samples(stream)
    }

    pub fn info(&self) -> Option<&Result<AudioPcmWorkerReply, AudioPcmWorkerError>> {
        self.info.as_ref()
    }

    /// Await one event. Raw-source starvation needs polling or nudge; notified sources wake on
    /// publication or closure.
    pub fn next(&mut self) -> AudioPcmRingPlaybackNext<'_> {
        AudioPcmRingPlaybackNext {
            owner: self,
            taken: false,
        }
    }

    fn mixer(&self) -> &PcmRingMixer {
        self.mixer.as_ref().expect("live ring mixer")
    }

    fn stopping(&self) -> bool {
        self.signal.stop.load(Ordering::Acquire) || self.signal.end.load(Ordering::Acquire)
    }

    /// Return normalized storage for a new block after full delivery; returned data is
    /// overwritten by the next mix, never replayed.
    pub fn continue_with_buffer(
        &mut self,
        buffer: Vec<f32>,
    ) -> Result<(), AudioPcmRingPlaybackContinueError> {
        let reason = if !matches!(self.phase, RingPlaybackPhase::BetweenBlocks) {
            Some(AudioPcmRingPlaybackError::NotBetweenBlocks)
        } else if self.stopping() {
            Some(AudioPcmRingPlaybackError::Stopping)
        } else if buffer.len()
            != self.alignment.frames * self.mixer().plan().output_channels().len()
        {
            Some(AudioPcmRingPlaybackError::BufferShape)
        } else if !buffer.iter().all(normalized) {
            Some(AudioPcmRingPlaybackError::InvalidSample)
        } else {
            None
        };
        if let Some(reason) = reason {
            return Err(AudioPcmRingPlaybackContinueError { buffer, reason });
        }
        self.alignment.start_frame += self.alignment.frames as u64;
        self.output = Some(buffer);
        self.output_mixed = false;
        self.phase = RingPlaybackPhase::Collect;
        Ok(())
    }

    /// Install a same-map/source-order plan only between delivered blocks.
    pub fn replace_plan(
        &mut self,
        plan: PcmMixingPlan,
    ) -> Result<PcmMixingPlan, AudioPcmRingPlaybackPlanError> {
        let cause = if !matches!(self.phase, RingPlaybackPhase::BetweenBlocks) {
            Some(AudioPcmRingPlaybackError::NotBetweenBlocks)
        } else if self.stopping() {
            Some(AudioPcmRingPlaybackError::Stopping)
        } else if plan.output_policy() == PcmMixOutputPolicy::PreserveFinite {
            Some(AudioPcmRingPlaybackError::UnnormalizedPolicy)
        } else {
            None
        };
        if let Some(cause) = cause {
            return Err(AudioPcmRingPlaybackPlanError::State { plan, cause });
        }
        self.mixer
            .as_mut()
            .expect("live ring mixer")
            .replace_plan(plan)
            .map_err(AudioPcmRingPlaybackPlanError::Replacement)
    }

    fn latch(&mut self, cause: AudioPcmRingPlaybackCause) {
        self.cause.get_or_insert(cause);
    }

    // Latches stop, input end (when no block is pending) and admission closure.
    fn observe(&mut self, context: &mut Context<'_>, block_pending: bool) {
        if let Some(observer) = self.closed.as_mut() {
            if let Poll::Ready(result) = Pin::new(observer).poll(context) {
                self.closed = None;
                if let Ok(reason) = result {
                    self.admission_closed = Some(reason);
                    self.latch(AudioPcmRingPlaybackCause::AdmissionClosed);
                }
            }
        }
        if self.signal.stop.load(Ordering::Acquire) {
            self.latch(AudioPcmRingPlaybackCause::Cancelled);
        }
        if !block_pending && self.signal.end.load(Ordering::Acquire) {
            self.latch(AudioPcmRingPlaybackCause::InputEnded);
        }
    }

    fn notify_consumed_sources(
        &self,
        before: Option<PcmRingMixProgress>,
        after: Option<PcmRingMixProgress>,
    ) {
        let Some(readiness) = &self.notified else {
            return;
        };
        let total = |progress: Option<PcmRingMixProgress>, index: usize| {
            progress
                .and_then(|progress| {
                    progress
                        .sources()
                        .get(index)
                        .map(|source| source.frames_consumed_total)
                })
                .unwrap_or(0)
        };
        for (index, readiness) in readiness.iter().enumerate() {
            if total(before, index) != total(after, index) {
                readiness.consumed();
            }
        }
    }

    // Arms readable wakes for incomplete notified sources; true if one is already ready.
    fn arm_incomplete_sources(&mut self, context: &Context<'_>) -> bool {
        let Some(readiness) = &mut self.notified else {
            return false;
        };
        let mixer = self.mixer.as_ref().expect("live ring mixer");
        let progress = mixer.progress().expect("pending block");
        let mut ready = false;
        for (index, (readiness, source)) in readiness.iter_mut().zip(progress.sources()).enumerate()
        {
            if source.frames_read + source.frames_silenced == progress.frames_requested {
                readiness.clear_readable();
                continue;
            }
            readiness.arm_readable(context);
            let observed = mixer
                .source_readiness(index)
                .expect("source notification pairing");
            if observed.frames_available != 0 || observed.producer_closed {
                readiness.clear_readable();
                ready = true;
            }
        }
        ready
    }

    fn finish(
        &mut self,
        native: AudioPcmMixPlaybackNative,
    ) -> Poll<Result<AudioPcmRingPlaybackEvent, AudioPcmRingPlaybackError>> {
        self.phase = RingPlaybackPhase::Done;
        self.signal.finished.store(true, Ordering::Release);
        self.closed = None;
        drop(super::lock(&self.signal.waker).take());
        let unsubmitted_output_mixed = self.output.is_some() && self.output_mixed;
        let mut mixer = self
            .mixer
            .take()
            .expect("once ring mixer recovery")
            .into_parts();
        let notified_sources = self.notified.take().map(|mut readiness| {
            for readiness in &mut readiness {
                readiness.clear_readable();
            }
            let mut sources = Vec::new();
            restore_notified_sources(&mut sources, std::mem::take(&mut mixer.sources), readiness);
            sources
        });
        Poll::Ready(Ok(AudioPcmRingPlaybackEvent::Finished(
            AudioPcmRingPlaybackRecovery {
                alignment: self.alignment,
                mixer,
                notified_sources,
                info: self.info.take(),
                info_rejection: self.info_rejection.take(),
                admission_closed: self.admission_closed.take(),
                native,
                unsubmitted_output: self.output.take(),
                unsubmitted_output_mixed,
                delivered_blocks: self.delivered_blocks,
                stop_requested: self.signal.stop.load(Ordering::Acquire),
                input_end_requested: self.signal.end.load(Ordering::Acquire),
                cause: self.cause.take().expect("terminal cause"),
            },
        )))
    }

    /// Advance toward one owned event; BufferRequired is explicit between blocks.
    pub fn poll_next(
        &mut self,
        context: &mut Context<'_>,
    ) -> Poll<Result<AudioPcmRingPlaybackEvent, AudioPcmRingPlaybackError>> {
        use AudioPcmMixPlaybackNative::NotSubmitted;
        use AudioPcmRingPlaybackCause as Cause;
        install_waker(&self.signal.waker, context);
        loop {
            let pending_block = self
                .mixer
                .as_ref()
                .and_then(PcmRingMixer::progress)
                .is_some_and(|progress| progress.pending);
            self.observe(context, pending_block);
            let native_active = matches!(
                self.phase,
                RingPlaybackPhase::Info(_) | RingPlaybackPhase::Native(_)
            );
            if self.cause.is_some()
                && !native_active
                && !matches!(self.phase, RingPlaybackPhase::Done)
            {
                return self.finish(NotSubmitted);
            }
            match &mut self.phase {
                RingPlaybackPhase::Initial => {
                    let Some(worker) = self.worker.upgrade() else {
                        self.latch(Cause::WorkerUnavailable);
                        return self.finish(NotSubmitted);
                    };
                    match worker.submit(AudioPcmWorkerRequest::Info) {
                        Ok(future) => self.phase = RingPlaybackPhase::Info(future),
                        Err(error) => {
                            self.info_rejection = Some(error);
                            self.latch(Cause::InfoRejected);
                            return self.finish(NotSubmitted);
                        }
                    }
                }
                RingPlaybackPhase::Info(future) => {
                    if self.cause.is_some() || self.signal.end.load(Ordering::Acquire) {
                        future.cancel();
                    }
                    let Poll::Ready(result) = Pin::new(future).poll(context) else {
                        return Poll::Pending;
                    };
                    let mixer = self.mixer.as_ref().expect("live ring mixer");
                    let cause = match &result {
                        Ok(AudioPcmWorkerReply::Info { .. })
                            if !info_matches(
                                &result,
                                self.endpoint,
                                self.alignment.sample_rate,
                                mixer.plan().output_channels(),
                            ) =>
                        {
                            Some(Cause::NativeConfigurationMismatch)
                        }
                        Ok(AudioPcmWorkerReply::Info { .. }) => None,
                        _ => Some(Cause::InfoFailed),
                    };
                    self.info = Some(result);
                    if let Some(cause) = cause {
                        self.latch(cause);
                    }
                    self.observe(context, false);
                    if self.cause.is_some() {
                        return self.finish(NotSubmitted);
                    }
                    self.phase = RingPlaybackPhase::Collect;
                }
                RingPlaybackPhase::Collect => {
                    let Some(worker) = self.worker.upgrade() else {
                        self.latch(Cause::WorkerUnavailable);
                        return self.finish(NotSubmitted);
                    };
                    // Native shape revalidation precedes fresh source consumption.
                    let request = AudioPcmWorkerRequest::WriteFloat(
                        self.output.take().expect("held ring output"),
                    );
                    let validation = worker.validate_request(&request);
                    let AudioPcmWorkerRequest::WriteFloat(mut output) = request else {
                        unreachable!("float buffer")
                    };
                    if let Err(source) = validation {
                        self.output = Some(output);
                        self.latch(Cause::OutputPreflight(source));
                        return self.finish(NotSubmitted);
                    }
                    if let Some(readiness) = &mut self.notified {
                        for readiness in readiness {
                            readiness.begin_read();
                        }
                    }
                    let mixer = self.mixer.as_mut().expect("live ring mixer");
                    let before = mixer.progress();
                    let result =
                        mixer.process_into(self.alignment.frames, self.underrun, &mut output);
                    let after = mixer.progress();
                    self.output = Some(output);
                    self.notify_consumed_sources(before, after);
                    match result {
                        Ok(PcmRingMixStep::Pending(_)) => {
                            if self.arm_incomplete_sources(context) {
                                context.waker().wake_by_ref();
                            }
                            self.observe(context, true);
                            if self.cause.is_some() {
                                return self.finish(NotSubmitted);
                            }
                            return Poll::Pending;
                        }
                        Err(error) => {
                            self.latch(Cause::Mixing(error));
                            return self.finish(NotSubmitted);
                        }
                        Ok(PcmRingMixStep::Mixed(_)) => self.output_mixed = true,
                    }
                    self.observe(context, true);
                    if self.signal.stop.load(Ordering::Acquire) || self.cause.is_some() {
                        return self.finish(NotSubmitted);
                    }
                    let request = AudioPcmWorkerRequest::WriteFloat(
                        self.output.take().expect("mixed ring output"),
                    );
                    match worker.submit_streaming(request) {
                        Ok(future) => self.phase = RingPlaybackPhase::Native(future),
                        Err(error) => {
                            self.latch(Cause::PlaybackRejected);
                            return self.finish(AudioPcmMixPlaybackNative::Rejected(error));
                        }
                    }
                }
                RingPlaybackPhase::Native(future) => {
                    if self.cause.is_some() || self.signal.stop.load(Ordering::Acquire) {
                        future.cancel();
                    }
                    let Poll::Ready(result) = Pin::new(future).poll(context) else {
                        return Poll::Pending;
                    };
                    let full = matches!(&result, Ok(completion)
                        if matches!(&completion.reply, AudioPcmWorkerReply::FloatTransferred { outcome: Ok(_), .. })
                            && completion.progress.termination == AudioPcmStreamingTermination::AllTransferred
                            && completion.progress.confirmed_frames == self.alignment.frames);
                    if !full {
                        self.latch(Cause::NativeIncomplete);
                    }
                    self.observe(context, false);
                    if self.cause.is_some() {
                        return self.finish(AudioPcmMixPlaybackNative::Finished(result));
                    }
                    let Ok(native) = result else {
                        unreachable!("full native outcome")
                    };
                    self.phase = RingPlaybackPhase::BetweenBlocks;
                    self.output_mixed = false;
                    self.delivered_blocks += 1;
                    let mixing = self.mixer().progress().expect("mixed ring block");
                    return Poll::Ready(Ok(AudioPcmRingPlaybackEvent::Block(
                        AudioPcmRingPlaybackBlock {
                            alignment: self.alignment,
                            mixing,
                            native,
                        },
                    )));
                }
                RingPlaybackPhase::BetweenBlocks => {
                    return Poll::Ready(Err(AudioPcmRingPlaybackError::BufferRequired));
                }
                RingPlaybackPhase::Done => {
                    return Poll::Ready(Err(AudioPcmRingPlaybackError::AlreadyTaken));
                }
            }
        }
    }
}

/// Borrowed one-event future; dropping it keeps the coordinator and accepted operation.
pub struct AudioPcmRingPlaybackNext<'a> {
    owner: &'a mut AudioPcmRingPlayback,
    taken: bool,
}

impl Future for AudioPcmRingPlaybackNext<'_> {
    type Output = Result<AudioPcmRingPlaybackEvent, AudioPcmRingPlaybackError>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if this.taken {
            return Poll::Ready(Err(AudioPcmRingPlaybackError::AlreadyTaken));
        }
        let result = this.owner.poll_next(context);
        this.taken = result.is_ready();
        result
    }
}

impl Drop for AudioPcmRingPlayback {
    fn drop(&mut self) {
        self.signal.stop.store(true, Ordering::Release);
        self.signal.finished.store(true, Ordering::Release);
        match &self.phase {
            RingPlaybackPhase::Info(future) => {
                future.cancel();
            }
            RingPlaybackPhase::Native(future) => {
                future.cancel();
            }
            _ => {}
        }
        if let Some(mut readiness) = self.notified.take() {
            for readiness in &mut readiness {
                readiness.clear_readable();
            }
            drop(self.mixer.take());
            // Raw consumers publish death before waking their producers.
            for readiness in &readiness {
                readiness.consumed();
            }
        }
    }
}
