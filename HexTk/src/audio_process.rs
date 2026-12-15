//! Module: hex_toolkit::audio_process
//! Purpose: Apply gain/mute, explicit routing and bounded multi-stream PCM mixing.
//! Created: 2026-10-05
//! Architecture: Inline static/ramp plans validate caller buffers before mutation;
//! sample processing allocates no storage, locks or callbacks. A ramp preview renders a batch
//! once and commits cumulative prefixes; native playback/capture ramps opt in through the bridge.
//! Mixers own preallocated accumulation storage and publish caller output only after validation.
//! Ring mixing retains consumed source prefixes; processing failures cannot roll back cursors.
use crate::audio::{ChannelControl, ChannelPosition, MAX_PCM_FRAMES, SoundMode, Volume};
use crate::audio_stream::{
    MAX_PCM_STREAM_CHANNELS, PcmConsumer, PcmConsumerReadiness, PcmStreamError, PcmUnderflow,
};
use crate::identity::OwnerId;
use std::error::Error;
use std::fmt;

const NORMALIZED_SAMPLE_MAX: f32 = Volume::FULL.value();
const NORMALIZED_SAMPLE_MIN: f32 = -NORMALIZED_SAMPLE_MAX;
const UNUSED_CHANNEL: ChannelControl = ChannelControl {
    position: SoundMode::Stereo.channels()[0],
    volume: Volume::FULL,
    muted: false,
};

/// Maximum explicit gain-ramp duration in frames, exactly representable in binary64; no sample
/// rate or wall-time duration is inferred.
pub const MAX_PCM_RAMP_FRAMES: u64 = u32::MAX as u64;

/// Maximum explicitly routed source streams in one mixing plan.
pub const MAX_PCM_MIX_STREAMS: usize = 16;

/// Maximum absolute signed coefficient for one routing edge.
pub const MAX_PCM_ROUTING_GAIN: f64 = 1.0;

const PCM_F32_FRACTION_BITS: u32 = f32::MANTISSA_DIGITS - 1;
const PCM_F32_EXPONENT_BIAS: u32 = f32::MAX_EXP as u32 - 1;
const PCM_F32_SIGN_MASK: u32 = 1 << (u32::BITS - 1);
const PCM_F32_FRACTION_MASK: u32 = (1 << PCM_F32_FRACTION_BITS) - 1;

macro_rules! display_as_debug {
    ($type:ty, $prefix:literal) => {
        impl fmt::Display for $type {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(formatter, concat!($prefix, ": {:?}"), self)
            }
        }
    };
}

fn is_normalized(sample: &f32) -> bool {
    (NORMALIZED_SAMPLE_MIN..=NORMALIZED_SAMPLE_MAX).contains(sample)
}

fn is_unique_channel_map(channels: &[ChannelPosition]) -> bool {
    !channels.is_empty()
        && channels.len() <= MAX_PCM_STREAM_CHANNELS
        && channels
            .iter()
            .enumerate()
            .all(|(index, position)| !channels[..index].contains(position))
}

fn sample_at_gain(sample: f32, gain: f64) -> f32 {
    if gain == 0.0 {
        0.0
    } else if gain == 1.0 {
        sample
    } else {
        (f64::from(sample) * gain) as f32
    }
}

/// Shared CPU encoding of prevalidated finite samples: quantize to the reported significant bits
/// (asymmetric scale, ties away), aligned in the logical word. No dither or clipping.
#[derive(Clone, Copy)]
pub(crate) struct PcmIntegerEncoder {
    negative_scale: u64,
    positive_scale: u64,
    padding: u32,
}

impl PcmIntegerEncoder {
    pub(crate) fn new(
        format: crate::audio_pcm::AudioPcmFormat,
        significant_bits: u32,
    ) -> Option<Self> {
        use crate::audio_pcm::AudioPcmFormat;
        let logical_bits = match format {
            AudioPcmFormat::Signed16Le => i16::BITS,
            AudioPcmFormat::Signed32Le => i32::BITS,
            AudioPcmFormat::Signed24Le | AudioPcmFormat::Signed24PackedLe => {
                crate::audio_pcm::AUDIO_PCM_PACKED24_SAMPLE_BYTES as u32 * u8::BITS
            }
            AudioPcmFormat::FloatLe => return None,
        };
        if significant_bits == 0 || significant_bits > logical_bits {
            return None;
        }
        let negative_scale = 1u64 << (significant_bits - 1);
        Some(Self {
            negative_scale,
            positive_scale: negative_scale - 1,
            padding: logical_bits - significant_bits,
        })
    }

    pub(crate) fn encode(self, value: f32) -> i32 {
        let word = value.to_bits();
        let negative = word & PCM_F32_SIGN_MASK != 0;
        let exponent = (word & !PCM_F32_SIGN_MASK) >> PCM_F32_FRACTION_BITS;
        let fraction = word & PCM_F32_FRACTION_MASK;
        let (significand, shift) = if exponent == 0 {
            (fraction, PCM_F32_FRACTION_BITS + PCM_F32_EXPONENT_BIAS - 1)
        } else {
            (
                fraction | (1 << PCM_F32_FRACTION_BITS),
                PCM_F32_FRACTION_BITS + PCM_F32_EXPONENT_BIAS - exponent,
            )
        };
        let scale = if negative {
            self.negative_scale
        } else {
            self.positive_scale
        };
        let product = u64::from(significand) * scale;
        // Normalized f32 inputs give shift >= 23 and product < 2^55; larger denominators are below
        // half a quantization step, so no shift-width or output overflow is possible.
        let rounded = if shift >= u64::BITS {
            0
        } else {
            let remainder = product & ((1u64 << shift) - 1);
            (product >> shift) + u64::from(remainder >= (1u64 << (shift - 1)))
        };
        let quantized = if negative {
            -(rounded as i64)
        } else {
            rounded as i64
        };
        (quantized << self.padding) as i32
    }
}

/// Invalid plan configuration or rejected caller-owned PCM request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PcmProcessingError {
    /// The channel list was empty, oversized or contained repeated positions.
    InvalidChannelMap,
    InvalidFrameShape,
    /// One request exceeded the shared MAX_PCM_FRAMES limit.
    BufferTooLarge,
    /// Input included a nonfinite sample or amplitude outside minus one to one.
    InvalidSample,
    /// Separate output must contain exactly as many samples as the input.
    OutputLengthMismatch,
    /// A ramp has an unresolved preview; ordinary processing is blocked.
    RampTransactionPending,
}

display_as_debug!(PcmProcessingError, "PCM processing rejected");

impl Error for PcmProcessingError {}

/// Immutable inline gain/mute plan keeping channel order; effective gain is master times channel
/// gain in f64. Mute/zero emits positive zero, unity copies sample bits, others round once to f32.
#[derive(Clone, Debug)]
pub struct PcmProcessingPlan {
    master: Volume,
    channels: [ChannelControl; MAX_PCM_STREAM_CHANNELS],
    gains: [f64; MAX_PCM_STREAM_CHANNELS],
    channel_count: usize,
}

impl PcmProcessingPlan {
    /// Owns bounded controls for unique named channel positions; empty and duplicate maps reject.
    pub fn new(
        master_volume: Volume,
        channels: &[ChannelControl],
    ) -> Result<Self, PcmProcessingError> {
        let positions: Vec<ChannelPosition> =
            channels.iter().map(|channel| channel.position).collect();
        if !is_unique_channel_map(&positions) {
            return Err(PcmProcessingError::InvalidChannelMap);
        }
        let mut plan = Self {
            master: master_volume,
            channels: [UNUSED_CHANNEL; MAX_PCM_STREAM_CHANNELS],
            gains: [0.0; MAX_PCM_STREAM_CHANNELS],
            channel_count: channels.len(),
        };
        plan.channels[..channels.len()].copy_from_slice(channels);
        for (gain, channel) in plan.gains.iter_mut().zip(channels) {
            if !channel.muted {
                *gain = f64::from(master_volume.value()) * f64::from(channel.volume.value());
            }
        }
        Ok(plan)
    }

    pub const fn master_volume(&self) -> Volume {
        self.master
    }

    pub fn channel_controls(&self) -> &[ChannelControl] {
        &self.channels[..self.channel_count]
    }

    /// Compares all positions in order; callers check this when wiring an independently
    /// constructed stream and plan, since nothing is reordered automatically.
    pub fn matches_channel_map(&self, channels: &[ChannelPosition]) -> bool {
        channels.len() == self.channel_count
            && self
                .channel_controls()
                .iter()
                .zip(channels)
                .all(|(control, position)| control.position == *position)
    }

    fn validate_samples(&self, samples: &[f32]) -> Result<usize, PcmProcessingError> {
        if samples.len() % self.channel_count != 0 {
            return Err(PcmProcessingError::InvalidFrameShape);
        }
        let frames = samples.len() / self.channel_count;
        if frames > MAX_PCM_FRAMES {
            return Err(PcmProcessingError::BufferTooLarge);
        }
        if !samples.iter().all(is_normalized) {
            return Err(PcmProcessingError::InvalidSample);
        }
        Ok(frames)
    }

    fn validate_pair(&self, input: &[f32], output: &[f32]) -> Result<usize, PcmProcessingError> {
        if output.len() != input.len() {
            return Err(PcmProcessingError::OutputLengthMismatch);
        }
        self.validate_samples(input)
    }

    /// Validates the whole request, then modifies complete interleaved frames; errors preserve
    /// every sample. Returns the frame count.
    pub fn process_in_place(&self, samples: &mut [f32]) -> Result<usize, PcmProcessingError> {
        let frames = self.validate_samples(samples)?;
        for frame in samples.chunks_exact_mut(self.channel_count) {
            for (sample, gain) in frame.iter_mut().zip(&self.gains) {
                *sample = sample_at_gain(*sample, *gain);
            }
        }
        Ok(frames)
    }

    /// Like process_in_place, writing equal-length caller output; errors leave both untouched.
    pub fn process_into(
        &self,
        input: &[f32],
        output: &mut [f32],
    ) -> Result<usize, PcmProcessingError> {
        let frames = self.validate_pair(input, output)?;
        for (index, (sample, target)) in input.iter().zip(output.iter_mut()).enumerate() {
            *target = sample_at_gain(*sample, self.gains[index % self.channel_count]);
        }
        Ok(frames)
    }
}

/// Inline ramp state: effective linear gains in the target plan's channel order. Start gains are
/// captured at retarget; current gains describe the last processed frame.
#[derive(Clone, Debug)]
pub struct PcmRampSnapshot {
    target: PcmProcessingPlan,
    start_gains: [f64; MAX_PCM_STREAM_CHANNELS],
    current_gains: [f64; MAX_PCM_STREAM_CHANNELS],
    duration_frames: u64,
    completed_frames: u64,
}

impl PcmRampSnapshot {
    /// Target control values; mute takes effect as target zero gain at the ramp end.
    pub fn target_plan(&self) -> &PcmProcessingPlan {
        &self.target
    }

    pub fn start_gains(&self) -> &[f64] {
        &self.start_gains[..self.target.channel_count]
    }

    pub fn current_gains(&self) -> &[f64] {
        &self.current_gains[..self.target.channel_count]
    }

    /// Total duration; zero means an immediate target without frame use.
    pub const fn duration_frames(&self) -> u64 {
        self.duration_frames
    }

    pub const fn completed_frames(&self) -> u64 {
        self.completed_frames
    }

    pub const fn remaining_frames(&self) -> u64 {
        self.duration_frames - self.completed_frames
    }

    pub const fn is_active(&self) -> bool {
        self.completed_frames < self.duration_frames
    }

    fn advance_frames(&mut self, frames: usize) {
        let advance = (frames as u64).min(self.remaining_frames());
        if advance == 0 {
            return;
        }
        self.completed_frames += advance;
        let final_frame = self.completed_frames == self.duration_frames;
        let fraction = self.completed_frames as f64 / self.duration_frames as f64;
        for channel in 0..self.target.channel_count {
            let (start, target) = (self.start_gains[channel], self.target.gains[channel]);
            self.current_gains[channel] = if final_frame {
                target
            } else {
                (start + (target - start) * fraction).clamp(start.min(target), start.max(target))
            };
        }
    }

    // Caller validates shape, samples and output length first; preview and ordinary
    // processing share this per-frame interpolation.
    fn render(&mut self, input: &[f32], output: &mut [f32]) {
        let channels = self.target.channel_count;
        for (input_frame, output_frame) in input
            .chunks_exact(channels)
            .zip(output.chunks_exact_mut(channels))
        {
            self.advance_frames(1);
            for ((sample, target), gain) in input_frame
                .iter()
                .zip(output_frame)
                .zip(&self.current_gains)
            {
                *target = sample_at_gain(*sample, *gain);
            }
        }
    }
}

/// Rejected retarget; current gains and progress are unchanged.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PcmRampRetargetError {
    /// Count, position or order differs from this processor's fixed interleaving.
    ChannelMapMismatch,
    /// Requested duration exceeds MAX_PCM_RAMP_FRAMES.
    DurationTooLong,
    /// An unresolved preview fixes this processor's target until finish or abort.
    TransactionPending,
}

display_as_debug!(PcmRampRetargetError, "PCM ramp target rejected");

impl Error for PcmRampRetargetError {}

/// Rejected preview, confirmation or retirement; nothing changes. Prefix counts are caller
/// assertions about native acceptance.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PcmRampTransactionError {
    /// A preview is already outstanding.
    Busy,
    Processing(PcmProcessingError),
    /// No preview is outstanding.
    NoPreview,
    /// Cumulative prefix exceeds the previewed frame count.
    PrefixTooLong,
    /// Cumulative prefix precedes an already committed prefix.
    OutOfOrderPrefix,
    /// This cumulative prefix has already committed, including initial prefix zero.
    AlreadyConfirmed,
    /// finish_preview requires all frames confirmed; abort_preview keeps a partial prefix.
    IncompletePrefix,
    /// The ticket belongs to another processor (including the original of a clone).
    ForeignTransaction,
    /// The ticket names an earlier, retired preview of this processor.
    StaleTransaction,
    /// The checked local preview sequence cannot advance further.
    SequenceExhausted,
}

/// Opaque identity of one preview: the issuing processor's private owner and its checked
/// nonreused preview sequence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PcmRampTicket {
    owner: OwnerId,
    sequence: u64,
}

display_as_debug!(PcmRampTransactionError, "PCM ramp transaction rejected");

impl Error for PcmRampTransactionError {}

#[derive(Clone, Copy, Debug)]
struct RampPreview {
    frames: usize,
    confirmed: usize,
    sequence: u64,
}

/// Inline fixed-map ramp, initially inactive; retargeting starts from current gains. Frame k of N
/// uses start + (target - start) * k/N. An outstanding preview blocks process and retarget.
#[derive(Debug)]
pub struct PcmRampProcessor {
    state: PcmRampSnapshot,
    preview: Option<RampPreview>,
    owner: OwnerId,
    sequence: u64,
}

/// A clone forks committed state only, with a fresh owner identity; an outstanding preview
/// stays with the original, so a fork can never confirm or retire its transaction.
impl Clone for PcmRampProcessor {
    fn clone(&self) -> Self {
        Self {
            state: self.state.clone(),
            preview: None,
            owner: OwnerId::new(),
            sequence: 0,
        }
    }
}

impl PcmRampProcessor {
    /// Starts at the plan's effective gains without a transition.
    pub fn new(initial: PcmProcessingPlan) -> Self {
        let gains = initial.gains;
        Self {
            state: PcmRampSnapshot {
                target: initial,
                start_gains: gains,
                current_gains: gains,
                duration_frames: 0,
                completed_frames: 0,
            },
            preview: None,
            owner: OwnerId::new(),
            sequence: 0,
        }
    }

    /// Committed gains and progress, excluding any unconfirmed previewed frames.
    pub fn snapshot(&self) -> PcmRampSnapshot {
        self.state.clone()
    }

    pub fn matches_channel_map(&self, channels: &[ChannelPosition]) -> bool {
        self.state.target.matches_channel_map(channels)
    }

    /// Installs a same-map target starting from current gains. Zero duration switches
    /// immediately; positive duration advances from the next frame.
    pub fn retarget(
        &mut self,
        target: PcmProcessingPlan,
        duration_frames: u64,
    ) -> Result<(), PcmRampRetargetError> {
        if self.preview.is_some() {
            return Err(PcmRampRetargetError::TransactionPending);
        }
        let current = self
            .state
            .target
            .channel_controls()
            .iter()
            .map(|control| control.position);
        if !target
            .channel_controls()
            .iter()
            .map(|control| control.position)
            .eq(current)
        {
            return Err(PcmRampRetargetError::ChannelMapMismatch);
        }
        if duration_frames > MAX_PCM_RAMP_FRAMES {
            return Err(PcmRampRetargetError::DurationTooLong);
        }
        self.state.start_gains = self.state.current_gains;
        if duration_frames == 0 {
            self.state.current_gains = target.gains;
        }
        self.state.target = target;
        self.state.duration_frames = duration_frames;
        self.state.completed_frames = 0;
        Ok(())
    }

    /// Validates the whole input before changing samples or progress; returns frames processed.
    pub fn process_in_place(&mut self, samples: &mut [f32]) -> Result<usize, PcmProcessingError> {
        if self.preview.is_some() {
            return Err(PcmProcessingError::RampTransactionPending);
        }
        let frames = self.state.target.validate_samples(samples)?;
        for frame in samples.chunks_exact_mut(self.state.target.channel_count) {
            self.state.advance_frames(1);
            for (sample, gain) in frame.iter_mut().zip(&self.state.current_gains) {
                *sample = sample_at_gain(*sample, *gain);
            }
        }
        Ok(frames)
    }

    /// Like process_in_place, writing equal-length caller output; errors preserve everything.
    pub fn process_into(
        &mut self,
        input: &[f32],
        output: &mut [f32],
    ) -> Result<usize, PcmProcessingError> {
        if self.preview.is_some() {
            return Err(PcmProcessingError::RampTransactionPending);
        }
        let frames = self.state.target.validate_pair(input, output)?;
        self.state.render(input, output);
        Ok(frames)
    }

    /// Renders a batch into caller output without committing progress and opens the single
    /// preview. Callers then confirm the natively accepted prefix and finish or abort.
    pub fn preview_into(
        &mut self,
        input: &[f32],
        output: &mut [f32],
    ) -> Result<usize, PcmRampTransactionError> {
        self.preview_ticketed(input, output)
            .map(|(_, frames)| frames)
    }

    /// preview_into returning the preview's ticket; every preview takes the next sequence.
    pub fn preview_ticketed(
        &mut self,
        input: &[f32],
        output: &mut [f32],
    ) -> Result<(PcmRampTicket, usize), PcmRampTransactionError> {
        if self.preview.is_some() {
            return Err(PcmRampTransactionError::Busy);
        }
        let sequence = self
            .sequence
            .checked_add(1)
            .ok_or(PcmRampTransactionError::SequenceExhausted)?;
        let frames = self
            .state
            .target
            .validate_pair(input, output)
            .map_err(PcmRampTransactionError::Processing)?;
        self.state.clone().render(input, output);
        self.sequence = sequence;
        self.preview = Some(RampPreview {
            frames,
            confirmed: 0,
            sequence,
        });
        let ticket = PcmRampTicket {
            owner: self.owner,
            sequence,
        };
        Ok((ticket, frames))
    }

    // Foreign owners and retired sequences are refused before any state is inspected.
    fn check_ticket(&self, ticket: PcmRampTicket) -> Result<(), PcmRampTransactionError> {
        if ticket.owner != self.owner {
            return Err(PcmRampTransactionError::ForeignTransaction);
        }
        match self.preview {
            Some(preview) if preview.sequence == ticket.sequence => Ok(()),
            _ => Err(PcmRampTransactionError::StaleTransaction),
        }
    }

    /// confirm_prefix for exactly the preview named by ticket.
    pub fn confirm_prefix_for(
        &mut self,
        ticket: PcmRampTicket,
        cumulative_frames: usize,
    ) -> Result<(), PcmRampTransactionError> {
        self.check_ticket(ticket)?;
        self.confirm_prefix(cumulative_frames)
    }

    pub fn finish_preview_for(
        &mut self,
        ticket: PcmRampTicket,
    ) -> Result<(), PcmRampTransactionError> {
        self.check_ticket(ticket)?;
        self.finish_preview()
    }

    pub fn abort_preview_for(
        &mut self,
        ticket: PcmRampTicket,
    ) -> Result<usize, PcmRampTransactionError> {
        self.check_ticket(ticket)?;
        self.abort_preview()
    }

    pub fn has_pending_preview(&self) -> bool {
        self.preview.is_some()
    }

    /// Commits a strictly increasing cumulative prefix of the outstanding preview.
    pub fn confirm_prefix(
        &mut self,
        cumulative_frames: usize,
    ) -> Result<(), PcmRampTransactionError> {
        let preview = self
            .preview
            .as_mut()
            .ok_or(PcmRampTransactionError::NoPreview)?;
        if cumulative_frames > preview.frames {
            return Err(PcmRampTransactionError::PrefixTooLong);
        }
        if cumulative_frames < preview.confirmed {
            return Err(PcmRampTransactionError::OutOfOrderPrefix);
        }
        if cumulative_frames == preview.confirmed {
            return Err(PcmRampTransactionError::AlreadyConfirmed);
        }
        self.state
            .advance_frames(cumulative_frames - preview.confirmed);
        preview.confirmed = cumulative_frames;
        Ok(())
    }

    /// Retires a fully confirmed preview (an empty preview counts as full).
    pub fn finish_preview(&mut self) -> Result<(), PcmRampTransactionError> {
        let preview = self.preview.ok_or(PcmRampTransactionError::NoPreview)?;
        if preview.confirmed != preview.frames {
            return Err(PcmRampTransactionError::IncompletePrefix);
        }
        self.preview = None;
        Ok(())
    }

    /// Retires the preview at its confirmed prefix and returns that prefix. Progress is never
    /// rolled back and unconfirmed native work is not proven absent.
    pub fn abort_preview(&mut self) -> Result<usize, PcmRampTransactionError> {
        let preview = self
            .preview
            .take()
            .ok_or(PcmRampTransactionError::NoPreview)?;
        Ok(preview.confirmed)
    }
}

/// Routing/mixing rejection; caller output and mixer state are unchanged.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PcmMixingError {
    /// Named maps must be nonempty, unique and within MAX_PCM_STREAM_CHANNELS.
    InvalidChannelMap,
    /// Coefficient count differs from output channels times input channels.
    InvalidMatrixShape,
    /// A coefficient is nonfinite or exceeds MAX_PCM_ROUTING_GAIN in magnitude.
    InvalidCoefficient,
    TooManyStreams,
    /// A source/replacement output map differs in count, positions or order.
    OutputMapMismatch,
    /// Constructor frame capacity must be positive and within MAX_PCM_FRAMES.
    InvalidCapacity,
    InputCountMismatch,
    /// Stream indices follow the installed source-plan order.
    InputMapMismatch {
        stream: usize,
    },
    InputFrameShape {
        stream: usize,
    },
    FrameCountMismatch {
        stream: usize,
    },
    InvalidSample {
        stream: usize,
        sample: usize,
    },
    /// Requested frames exceed this mixer's preallocated capacity.
    BufferTooLarge,
    OutputFrameShape,
    OutputCapacity,
    /// RejectClipping found a pre-rounding output outside minus one through one.
    Clipping {
        frame: usize,
        channel: usize,
    },
}

display_as_debug!(PcmMixingError, "PCM mixing rejected");

impl Error for PcmMixingError {}

/// Linear routing in named interleaved order; coefficients are destination-major
/// (output * input_count + input), signed, finite and bounded by MAX_PCM_ROUTING_GAIN.
#[derive(Clone, Debug, PartialEq)]
pub struct PcmRoutingMatrix {
    input: Vec<ChannelPosition>,
    output: Vec<ChannelPosition>,
    coefficients: Vec<f64>,
}

impl PcmRoutingMatrix {
    pub fn new(
        input: &[ChannelPosition],
        output: &[ChannelPosition],
        coefficients: &[f64],
    ) -> Result<Self, PcmMixingError> {
        if !is_unique_channel_map(input) || !is_unique_channel_map(output) {
            return Err(PcmMixingError::InvalidChannelMap);
        }
        if coefficients.len() != input.len() * output.len() {
            return Err(PcmMixingError::InvalidMatrixShape);
        }
        if !coefficients
            .iter()
            .all(|coefficient| coefficient.abs() <= MAX_PCM_ROUTING_GAIN)
        {
            return Err(PcmMixingError::InvalidCoefficient);
        }
        Ok(Self {
            input: input.to_vec(),
            output: output.to_vec(),
            coefficients: coefficients.to_vec(),
        })
    }

    pub fn input_channels(&self) -> &[ChannelPosition] {
        &self.input
    }

    pub fn output_channels(&self) -> &[ChannelPosition] {
        &self.output
    }

    pub fn matches_input_map(&self, channels: &[ChannelPosition]) -> bool {
        self.input == channels
    }

    pub fn matches_output_map(&self, channels: &[ChannelPosition]) -> bool {
        self.output == channels
    }

    /// One destination/source edge, or None for an invalid index.
    pub fn coefficient(&self, output: usize, input: usize) -> Option<f64> {
        (output < self.output.len() && input < self.input.len())
            .then(|| self.coefficients[output * self.input.len() + input])
    }
}

/// One routed source with an extra normalized attenuation; zero silences the stream.
#[derive(Clone, Debug)]
pub struct PcmMixSourcePlan {
    pub routing: PcmRoutingMatrix,
    pub gain: Volume,
}

/// Explicit handling of pre-rounding mixed amplitude after master attenuation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PcmMixOutputPolicy {
    /// Reject the whole block if any final f64 amplitude exceeds the unit range.
    RejectClipping,
    /// Clamp final f64 values into the unit range before one f32 rounding.
    ClampNormalized,
    /// Preserve finite amplitude above unity; the output is not normalized PCM.
    PreserveFinite,
}

/// Mixing configuration; every stream maps to the same output order and master attenuation is
/// explicit headroom. Zero sources give silence; no padding or rate conversion.
#[derive(Clone, Debug)]
pub struct PcmMixingPlan {
    output: Vec<ChannelPosition>,
    sources: Vec<PcmMixSourcePlan>,
    master: Volume,
    policy: PcmMixOutputPolicy,
}

impl PcmMixingPlan {
    pub fn new(
        output: &[ChannelPosition],
        sources: &[PcmMixSourcePlan],
        master: Volume,
        policy: PcmMixOutputPolicy,
    ) -> Result<Self, PcmMixingError> {
        if !is_unique_channel_map(output) {
            return Err(PcmMixingError::InvalidChannelMap);
        }
        if sources.len() > MAX_PCM_MIX_STREAMS {
            return Err(PcmMixingError::TooManyStreams);
        }
        if !sources
            .iter()
            .all(|source| source.routing.matches_output_map(output))
        {
            return Err(PcmMixingError::OutputMapMismatch);
        }
        Ok(Self {
            output: output.to_vec(),
            sources: sources.to_vec(),
            master,
            policy,
        })
    }

    pub fn output_channels(&self) -> &[ChannelPosition] {
        &self.output
    }

    pub fn sources(&self) -> &[PcmMixSourcePlan] {
        &self.sources
    }

    pub fn matches_output_map(&self, channels: &[ChannelPosition]) -> bool {
        self.output == channels
    }

    pub const fn master_volume(&self) -> Volume {
        self.master
    }

    pub const fn output_policy(&self) -> PcmMixOutputPolicy {
        self.policy
    }
}

/// Caller-borrowed normalized input; its channel order is checked against the source matrix on
/// every request, and every input holds exactly the requested frame count, even when muted.
#[derive(Clone, Copy, Debug)]
pub struct PcmMixInput<'a> {
    pub channels: &'a [ChannelPosition],
    pub samples: &'a [f32],
}

/// Failed plan replacement returns the uninstalled plan.
#[derive(Debug)]
pub struct PcmMixPlanReplacementError {
    pub plan: PcmMixingPlan,
    pub reason: PcmMixingError,
}

impl fmt::Display for PcmMixPlanReplacementError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.reason, formatter)
    }
}

impl Error for PcmMixPlanReplacementError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.reason)
    }
}

/// Multi-stream f32 mixer owning preallocated f64 accumulation; processing allocates, locks and
/// calls nothing. Summation order is fixed; output rounds once to f32.
#[derive(Debug)]
pub struct PcmMixer {
    plan: PcmMixingPlan,
    max_frames: usize,
    scratch: Vec<f64>,
}

impl PcmMixer {
    pub fn new(plan: PcmMixingPlan, max_frames: usize) -> Result<Self, PcmMixingError> {
        if max_frames == 0 || max_frames > MAX_PCM_FRAMES {
            return Err(PcmMixingError::InvalidCapacity);
        }
        let scratch = vec![0.0; max_frames * plan.output.len()];
        Ok(Self {
            plan,
            max_frames,
            scratch,
        })
    }

    pub fn plan(&self) -> &PcmMixingPlan {
        &self.plan
    }

    pub const fn max_frames(&self) -> usize {
        self.max_frames
    }

    /// Installs a same-output-map plan between processing calls and returns the previous one.
    pub fn replace_plan(
        &mut self,
        plan: PcmMixingPlan,
    ) -> Result<PcmMixingPlan, PcmMixPlanReplacementError> {
        if !plan.matches_output_map(&self.plan.output) {
            return Err(PcmMixPlanReplacementError {
                plan,
                reason: PcmMixingError::OutputMapMismatch,
            });
        }
        Ok(std::mem::replace(&mut self.plan, plan))
    }

    /// Validates all sources and output capacity, accumulates in private scratch, then writes
    /// only the requested output prefix; errors leave output unchanged.
    pub fn process_into(
        &mut self,
        inputs: &[PcmMixInput<'_>],
        frames: usize,
        output: &mut [f32],
    ) -> Result<(), PcmMixingError> {
        if frames > self.max_frames {
            return Err(PcmMixingError::BufferTooLarge);
        }
        if inputs.len() != self.plan.sources.len() {
            return Err(PcmMixingError::InputCountMismatch);
        }
        let channels = self.plan.output.len();
        if output.len() % channels != 0 {
            return Err(PcmMixingError::OutputFrameShape);
        }
        if output.len() / channels < frames {
            return Err(PcmMixingError::OutputCapacity);
        }
        for (stream, (input, source)) in inputs.iter().zip(&self.plan.sources).enumerate() {
            let count = source.routing.input.len();
            if !source.routing.matches_input_map(input.channels) {
                return Err(PcmMixingError::InputMapMismatch { stream });
            }
            if input.samples.len() % count != 0 {
                return Err(PcmMixingError::InputFrameShape { stream });
            }
            if input.samples.len() / count != frames {
                return Err(PcmMixingError::FrameCountMismatch { stream });
            }
            if let Some(sample) = input
                .samples
                .iter()
                .position(|sample| !is_normalized(sample))
            {
                return Err(PcmMixingError::InvalidSample { stream, sample });
            }
        }
        let scratch = &mut self.scratch[..frames * channels];
        scratch.fill(0.0);
        for (input, source) in inputs.iter().zip(&self.plan.sources) {
            let gain = f64::from(source.gain.value());
            if gain == 0.0 {
                continue;
            }
            let count = source.routing.input.len();
            let pairs = input
                .samples
                .chunks_exact(count)
                .zip(scratch.chunks_exact_mut(channels));
            for (input_frame, output_frame) in pairs {
                for (destination, row) in output_frame
                    .iter_mut()
                    .zip(source.routing.coefficients.chunks_exact(count))
                {
                    for (sample, coefficient) in input_frame.iter().zip(row) {
                        *destination += f64::from(*sample) * coefficient * gain;
                    }
                }
            }
        }
        let master = f64::from(self.plan.master.value());
        for (index, sample) in scratch.iter_mut().enumerate() {
            *sample *= master;
            let reject = self.plan.policy == PcmMixOutputPolicy::RejectClipping;
            if reject && sample.abs() > f64::from(NORMALIZED_SAMPLE_MAX) {
                return Err(PcmMixingError::Clipping {
                    frame: index / channels,
                    channel: index % channels,
                });
            }
        }
        for (sample, destination) in scratch.iter().zip(output.iter_mut()) {
            let value = if self.plan.policy == PcmMixOutputPolicy::ClampNormalized {
                sample.clamp(
                    f64::from(NORMALIZED_SAMPLE_MIN),
                    f64::from(NORMALIZED_SAMPLE_MAX),
                )
            } else {
                *sample
            };
            let rounded = value as f32;
            *destination = if rounded == 0.0 { 0.0 } else { rounded };
        }
        Ok(())
    }
}

/// Local block underrun behavior, independent of native PCM xruns.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PcmRingMixUnderrun {
    /// Retain consumed prefixes until every source supplies the complete block.
    WaitForAll,
    /// After one bounded read per source, fill its missing suffix with positive zero.
    SilenceMissing,
}

/// One source's block prefix: real frames first, then a synthetic zero suffix that never counts
/// as consumed. producer_closed reports the last read; the total spans all blocks.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PcmRingMixSourceProgress {
    pub frames_read: usize,
    pub frames_silenced: usize,
    pub producer_closed: bool,
    pub frames_consumed_total: u64,
}

/// Current or last block; a pending block keeps its frame count and underrun policy across
/// calls, and a mixed block stays visible until the next block starts.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PcmRingMixProgress {
    pub frames_requested: usize,
    pub underrun: PcmRingMixUnderrun,
    /// No output has been published while true, even after a mixing failure.
    pub pending: bool,
    sources: [PcmRingMixSourceProgress; MAX_PCM_MIX_STREAMS],
    source_count: usize,
}

impl PcmRingMixProgress {
    /// Source-plan ordered prefixes.
    pub fn sources(&self) -> &[PcmRingMixSourceProgress] {
        &self.sources[..self.source_count]
    }
}

/// A call either retains an incomplete block or publishes one complete mix.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PcmRingMixStep {
    /// Output unchanged; repeat the same request when inputs are ready.
    Pending(PcmRingMixProgress),
    /// Output prefix was published; the next call starts another block.
    Mixed(PcmRingMixProgress),
}

/// Admission or processing fault; ring consumption is never rolled back and output is unchanged.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PcmRingMixError {
    Mixing(PcmMixingError),
    /// Frame count or underrun policy differs from the pending block.
    PendingRequestMismatch,
    /// A closed source cannot complete WaitForAll; its consumed prefix stays staged.
    ClosedIncomplete {
        stream: usize,
    },
    /// Raw ring error; earlier source reads stay staged.
    Stream {
        stream: usize,
        source: PcmStreamError,
    },
}

display_as_debug!(PcmRingMixError, "PCM ring mixing rejected");

impl Error for PcmRingMixError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Mixing(source) => Some(source),
            _ => None,
        }
    }
}

/// Constructor rejection returns every original ring and the unchanged mixer.
pub struct PcmRingMixerCreateError {
    pub mixer: PcmMixer,
    pub sources: Vec<PcmConsumer>,
    pub reason: PcmRingMixError,
}

impl fmt::Debug for PcmRingMixerCreateError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PcmRingMixerCreateError")
            .field("reason", &self.reason)
            .finish_non_exhaustive()
    }
}

impl fmt::Display for PcmRingMixerCreateError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.reason, formatter)
    }
}

impl Error for PcmRingMixerCreateError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.reason)
    }
}

/// Owned recovery: each staging buffer stays initialized and progress identifies its valid
/// prefix and synthetic suffix. Consumed frames are not pushed back.
pub struct PcmRingMixerParts {
    pub mixer: PcmMixer,
    pub sources: Vec<PcmConsumer>,
    pub staging: Vec<Vec<f32>>,
    pub progress: Option<PcmRingMixProgress>,
}

/// Exact-order multi-ring mixing; constructor-allocated staging keeps source prefixes across
/// partial reads and failures. At most one raw read per incomplete source per call.
pub struct PcmRingMixer {
    mixer: PcmMixer,
    sources: Vec<PcmConsumer>,
    staging: Vec<Vec<f32>>,
    progress: Option<PcmRingMixProgress>,
}

impl PcmRingMixer {
    /// Validates source counts and maps against the plan before consuming anything.
    pub fn new(
        mixer: PcmMixer,
        sources: Vec<PcmConsumer>,
    ) -> Result<Self, PcmRingMixerCreateError> {
        if let Err(reason) = check_ring_sources(mixer.plan(), &sources) {
            return Err(PcmRingMixerCreateError {
                mixer,
                sources,
                reason: PcmRingMixError::Mixing(reason),
            });
        }
        let staging = sources
            .iter()
            .map(|source| vec![0.0; mixer.max_frames() * source.channels().len()])
            .collect();
        Ok(Self {
            mixer,
            sources,
            staging,
            progress: None,
        })
    }

    pub fn plan(&self) -> &PcmMixingPlan {
        self.mixer.plan()
    }

    pub fn max_frames(&self) -> usize {
        self.mixer.max_frames()
    }

    pub const fn progress(&self) -> Option<PcmRingMixProgress> {
        self.progress
    }

    /// Remaining ring frames and producer closure for one source, excluding staged prefixes.
    pub fn source_readiness(&self, stream: usize) -> Option<PcmConsumerReadiness> {
        self.sources.get(stream).map(PcmConsumer::readiness)
    }

    /// Retained real frames, excluding zero padding; the next block can overwrite this storage.
    pub fn source_samples(&self, stream: usize) -> Option<&[f32]> {
        let source = self.progress?.sources().get(stream).copied()?;
        Some(&self.staging[stream][..source.frames_read * self.sources[stream].channels().len()])
    }

    /// Replaces processing, including retry of a staged failed mix; source count and orders stay
    /// exact. A pending block keeps its underrun policy and consumed frames.
    pub fn replace_plan(
        &mut self,
        plan: PcmMixingPlan,
    ) -> Result<PcmMixingPlan, PcmMixPlanReplacementError> {
        if let Err(reason) = check_ring_sources(&plan, &self.sources) {
            return Err(PcmMixPlanReplacementError { plan, reason });
        }
        self.mixer.replace_plan(plan)
    }

    /// Consumes bounded source prefixes and publishes one complete block only when ready; pending
    /// and errors never alter output. A staged mixing failure retries without rereading rings.
    pub fn process_into(
        &mut self,
        frames: usize,
        underrun: PcmRingMixUnderrun,
        output: &mut [f32],
    ) -> Result<PcmRingMixStep, PcmRingMixError> {
        let channels = self.mixer.plan().output.len();
        let reject = |error| Err(PcmRingMixError::Mixing(error));
        if frames > self.mixer.max_frames() {
            return reject(PcmMixingError::BufferTooLarge);
        }
        if output.len() % channels != 0 {
            return reject(PcmMixingError::OutputFrameShape);
        }
        if output.len() / channels < frames {
            return reject(PcmMixingError::OutputCapacity);
        }
        let progress = match self.progress.filter(|progress| progress.pending) {
            Some(pending) => {
                if pending.frames_requested != frames || pending.underrun != underrun {
                    return Err(PcmRingMixError::PendingRequestMismatch);
                }
                let closed = pending.sources().iter().position(|source| {
                    source.producer_closed && source.frames_read + source.frames_silenced != frames
                });
                if let (PcmRingMixUnderrun::WaitForAll, Some(stream)) = (underrun, closed) {
                    return Err(PcmRingMixError::ClosedIncomplete { stream });
                }
                self.progress.insert(pending)
            }
            None => {
                let mut sources = [PcmRingMixSourceProgress::default(); MAX_PCM_MIX_STREAMS];
                if let Some(previous) = self.progress {
                    for (source, previous) in sources.iter_mut().zip(previous.sources()) {
                        source.frames_consumed_total = previous.frames_consumed_total;
                    }
                }
                self.progress.insert(PcmRingMixProgress {
                    frames_requested: frames,
                    underrun,
                    pending: true,
                    sources,
                    source_count: self.sources.len(),
                })
            }
        };
        for (stream, (ring, staging)) in self.sources.iter_mut().zip(&mut self.staging).enumerate()
        {
            let source = &mut progress.sources[stream];
            let staged = source.frames_read + source.frames_silenced;
            if staged == frames {
                continue;
            }
            let count = ring.channels().len();
            let requested = (frames - staged).min(ring.capacity_frames());
            let read = ring
                .pop_interleaved(
                    &mut staging[staged * count..(staged + requested) * count],
                    PcmUnderflow::LeaveUnfilled,
                )
                .map_err(|source| PcmRingMixError::Stream { stream, source })?;
            source.frames_read += read.frames_read;
            source.frames_consumed_total += read.frames_read as u64;
            source.producer_closed = read.producer_closed;
            if underrun == PcmRingMixUnderrun::SilenceMissing {
                source.frames_silenced = frames - source.frames_read;
                staging[source.frames_read * count..frames * count].fill(0.0);
            } else if read.producer_closed && source.frames_read < frames {
                return Err(PcmRingMixError::ClosedIncomplete { stream });
            }
        }
        if progress
            .sources()
            .iter()
            .any(|source| source.frames_read + source.frames_silenced != frames)
        {
            return Ok(PcmRingMixStep::Pending(*progress));
        }
        let mut inputs = [PcmMixInput {
            channels: &[],
            samples: &[],
        }; MAX_PCM_MIX_STREAMS];
        for ((input, ring), staging) in inputs.iter_mut().zip(&self.sources).zip(&self.staging) {
            let channels = ring.channels();
            *input = PcmMixInput {
                channels,
                samples: &staging[..frames * channels.len()],
            };
        }
        self.mixer
            .process_into(&inputs[..self.sources.len()], frames, output)
            .map_err(PcmRingMixError::Mixing)?;
        progress.pending = false;
        Ok(PcmRingMixStep::Mixed(*progress))
    }

    /// Moves every owner and buffer out without consuming input or rolling back cursors.
    pub fn into_parts(self) -> PcmRingMixerParts {
        PcmRingMixerParts {
            mixer: self.mixer,
            sources: self.sources,
            staging: self.staging,
            progress: self.progress,
        }
    }
}

fn check_ring_sources(plan: &PcmMixingPlan, sources: &[PcmConsumer]) -> Result<(), PcmMixingError> {
    if sources.len() != plan.sources.len() {
        return Err(PcmMixingError::InputCountMismatch);
    }
    let mismatch = sources
        .iter()
        .zip(&plan.sources)
        .position(|(source, plan)| !plan.routing.matches_input_map(source.channels()));
    match mismatch {
        Some(stream) => Err(PcmMixingError::InputMapMismatch { stream }),
        None => Ok(()),
    }
}
