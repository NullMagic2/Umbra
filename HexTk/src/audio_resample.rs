//! Module: hex_toolkit::audio_resample
//! Purpose: Convert bounded interleaved PCM between explicit rational sample rates.
//! Created: 2026-10-06
//! Architecture: Constructor-built sinc phase banks and owned history feed pure
//! allocation-free processing. No native device, clock correction or quality proof.
//! Derivation: Julius O. Smith, Windowed Sinc Interpolation and Blackman-Harris
//! Window Family, https://www.dsprelated.com/freebooks/pasp/Windowed_Sinc_Interpolation.html
//! and https://www.dsprelated.com/freebooks/sasp/Blackman_Harris_Window_Family.html.
use crate::audio::{ChannelPosition, MAX_PCM_FRAMES};
use crate::audio_pcm::MAX_AUDIO_PCM_RATE;
use crate::audio_stream::MAX_PCM_STREAM_CHANNELS;
use std::error::Error;
use std::fmt;

/// Maximum exact reduced destination phases in the preallocated filter bank.
pub const MAX_PCM_RESAMPLE_PHASES: u32 = 1024;

/// Fixed number of source-coordinate taps per output sample.
pub const PCM_RESAMPLE_FILTER_TAPS: usize = 64;

/// Maximum expansion or decimation ratio supported by this fixed filter.
pub const MAX_PCM_RESAMPLE_RATIO: u32 = 8;

const LEFT_SUPPORT: usize = PCM_RESAMPLE_FILTER_TAPS / 2 - 1;
const RIGHT_SUPPORT: usize = PCM_RESAMPLE_FILTER_TAPS / 2;
const CUTOFF_ROLLOFF: f64 = 0.9;
const BLACKMAN_CONSTANT: f64 = 0.42;
const BLACKMAN_FIRST_COSINE: f64 = 0.5;
const BLACKMAN_SECOND_COSINE: f64 = 0.08;
const SAMPLE_MINIMUM: f32 = -1.0;
const SAMPLE_MAXIMUM: f32 = 1.0;

/// Explicit handling of finite sinc overshoot; clipping is never implicit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PcmResampleOutput {
    /// Preserve overshoot, which can exceed native/ring normalized sample limits.
    PreserveFinite,
    /// Clamp to [-1, 1] and count actually clipped output samples.
    ClampNormalized,
}

/// Integer sample rates; reduced destination/source is an exact rational. Rates nonzero and <=
/// MAX_AUDIO_PCM_RATE, ratio within [1/8, 8], phases within MAX_PCM_RESAMPLE_PHASES.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PcmResampleConfig {
    pub source_rate: u32,
    pub destination_rate: u32,
    pub output: PcmResampleOutput,
}

/// Validation failures; process/finish errors leave state and caller output unchanged.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PcmResampleError {
    /// Empty, repeated or oversized named channel map.
    InvalidChannelMap,
    /// Zero rate or rate above the shared supported maximum.
    InvalidRate,
    /// Expansion/decimation exceeds the fixed filter's supported ratio.
    UnsupportedRatio,
    /// Exact rational destination phase count exceeds MAX_PCM_RESAMPLE_PHASES.
    TooManyPhases,
    /// Caller buffer ends within an interleaved frame.
    InvalidFrameShape,
    /// Input or output request exceeds MAX_PCM_FRAMES.
    BufferTooLarge,
    /// Any input sample is nonfinite or outside [-1, 1].
    InvalidSample,
    /// Input was sealed by finish; only finish may drain its remaining tail.
    InputSealed,
    /// RequireFinished rate change was requested before the tail was drained.
    TransitionRequiresDrain,
}

impl fmt::Display for PcmResampleError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "PCM resampling rejected: {self:?}")
    }
}

impl Error for PcmResampleError {}

/// Filter geometry, not measured latency: taps read n-31..n+32 around the output center's
/// integer coordinate, negative indices are zero. Equal-rate conversion still filters.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PcmResampleFilterInfo {
    pub taps: usize,
    pub phases: u32,
    /// Cutoff relative to source Nyquist: 0.9*min(1,destination/source).
    pub cutoff_source_nyquist: f64,
    pub lookahead_input_frames: usize,
    pub initial_padding_frames: usize,
    /// Finish emits output centers below the real input count plus this value.
    pub tail_center_frames: usize,
}

/// Exact next output coordinate in source-frame units; no float phase accumulation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PcmResamplePhase {
    pub source_frame: u64,
    /// Fractional numerator, strictly smaller than its denominator.
    pub numerator: u32,
    pub denominator: u32,
}

/// Explicit end-of-input lifecycle; no replay, rate change or hidden restart.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PcmResampleState {
    Open,
    /// End declared; finish emits its finite zero-padded tail.
    Flushing,
    /// Tail complete, or explicitly finished empty input.
    Finished,
}

/// Immediate reason the bounded request stopped; it is not an asynchronous wake.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PcmResampleBlocked {
    Input,
    /// Caller output capacity is exhausted, including an empty output slice.
    Output,
    Finished,
}

/// Whole-frame prefixes from one request: resubmit only unconsumed input, publish only the
/// produced output prefix. Padding frames are finish-time zeros, never real input.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PcmResampleProgress {
    pub input_consumed: usize,
    pub output_produced: usize,
    pub padding_frames_added: usize,
    pub clipped_samples: usize,
    pub blocked: PcmResampleBlocked,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PcmResampleRateChange {
    RequireFinished,
    DiscardHistory,
}

/// Unique streaming CPU converter; construction allocates all state, processing allocates, locks
/// and calls nothing. f64 sums round once to f32. No realtime guarantee.
pub struct PcmResampler {
    config: PcmResampleConfig,
    channels: Vec<ChannelPosition>,
    filter: PcmResampleFilterInfo,
    coefficients: Vec<f64>,
    history: Vec<f32>,
    history_head: usize,
    history_frames: usize,
    history_start: u64,
    loaded_frames: u64,
    source_step: u32,
    phase: PcmResamplePhase,
    state: PcmResampleState,
    input_frames: u64,
    output_frames: u64,
}

impl PcmResampler {
    /// Builds an exact rational filter bank preserving channel order. Opens no devices.
    pub fn new(
        config: PcmResampleConfig,
        channels: &[ChannelPosition],
    ) -> Result<Self, PcmResampleError> {
        if channels.is_empty()
            || channels.len() > MAX_PCM_STREAM_CHANNELS
            || channels
                .iter()
                .enumerate()
                .any(|(index, channel)| channels[..index].contains(channel))
        {
            return Err(PcmResampleError::InvalidChannelMap);
        }
        let (source, destination) = (config.source_rate, config.destination_rate);
        if source == 0
            || destination == 0
            || source > MAX_AUDIO_PCM_RATE
            || destination > MAX_AUDIO_PCM_RATE
        {
            return Err(PcmResampleError::InvalidRate);
        }
        if u64::from(destination) > u64::from(source) * u64::from(MAX_PCM_RESAMPLE_RATIO)
            || u64::from(source) > u64::from(destination) * u64::from(MAX_PCM_RESAMPLE_RATIO)
        {
            return Err(PcmResampleError::UnsupportedRatio);
        }
        let common = greatest_common_divisor(source, destination);
        let phases = destination / common;
        if phases > MAX_PCM_RESAMPLE_PHASES {
            return Err(PcmResampleError::TooManyPhases);
        }
        let cutoff = CUTOFF_ROLLOFF * (f64::from(destination) / f64::from(source)).min(1.0);
        Ok(Self {
            config,
            channels: channels.to_vec(),
            filter: PcmResampleFilterInfo {
                taps: PCM_RESAMPLE_FILTER_TAPS,
                phases,
                cutoff_source_nyquist: cutoff,
                lookahead_input_frames: RIGHT_SUPPORT,
                initial_padding_frames: LEFT_SUPPORT,
                tail_center_frames: LEFT_SUPPORT,
            },
            coefficients: filter_bank(phases, cutoff),
            history: vec![0.0; PCM_RESAMPLE_FILTER_TAPS * channels.len()],
            history_head: 0,
            history_frames: 0,
            history_start: 0,
            loaded_frames: 0,
            source_step: source / common,
            phase: PcmResamplePhase {
                source_frame: 0,
                numerator: 0,
                denominator: phases,
            },
            state: PcmResampleState::Open,
            input_frames: 0,
            output_frames: 0,
        })
    }

    pub fn channels(&self) -> &[ChannelPosition] {
        &self.channels
    }

    pub const fn config(&self) -> PcmResampleConfig {
        self.config
    }

    pub const fn filter_info(&self) -> PcmResampleFilterInfo {
        self.filter
    }

    pub const fn state(&self) -> PcmResampleState {
        self.state
    }

    /// Real input frames consumed, excluding implicit and finish padding.
    pub const fn input_frames(&self) -> u64 {
        self.input_frames
    }

    /// Cumulative generated output, including the padded tail.
    pub const fn output_frames(&self) -> u64 {
        self.output_frames
    }

    pub const fn phase(&self) -> PcmResamplePhase {
        self.phase
    }

    /// Restarts with a fresh phase and history for new rates. RequireFinished refuses while a
    /// tail is undrained; DiscardHistory drops it. Errors keep the current converter.
    pub fn change_rates(
        &mut self,
        config: PcmResampleConfig,
        policy: PcmResampleRateChange,
    ) -> Result<(), PcmResampleError> {
        if policy == PcmResampleRateChange::RequireFinished
            && self.state != PcmResampleState::Finished
        {
            return Err(PcmResampleError::TransitionRequiresDrain);
        }
        *self = Self::new(config, &self.channels)?;
        Ok(())
    }

    /// Validates shapes and samples before consuming anything. Empty output consumes nothing;
    /// partial prefixes keep history. Input shortage never inserts silence or seals the stream.
    pub fn process(
        &mut self,
        input: &[f32],
        output: &mut [f32],
    ) -> Result<PcmResampleProgress, PcmResampleError> {
        let input_count = self.frame_count(input.len())?;
        let output_count = self.frame_count(output.len())?;
        if self.state != PcmResampleState::Open {
            return Err(PcmResampleError::InputSealed);
        }
        if input
            .iter()
            .any(|sample| !(SAMPLE_MINIMUM..=SAMPLE_MAXIMUM).contains(sample))
        {
            return Err(PcmResampleError::InvalidSample);
        }
        let channels = self.channels.len();
        let mut consumed = 0;
        let mut produced = 0;
        let mut clipped = 0;
        while produced < output_count {
            self.discard_unneeded();
            let needed = self.phase.source_frame + RIGHT_SUPPORT as u64;
            while self.loaded_frames <= needed && consumed < input_count {
                self.append_frame(Some(&input[consumed * channels..][..channels]));
                self.input_frames += 1;
                consumed += 1;
            }
            if self.loaded_frames <= needed {
                break;
            }
            clipped += self.output_frame(&mut output[produced * channels..][..channels]);
            produced += 1;
        }
        let blocked = if produced == output_count {
            PcmResampleBlocked::Output
        } else {
            PcmResampleBlocked::Input
        };
        Ok(PcmResampleProgress {
            input_consumed: consumed,
            output_produced: produced,
            padding_frames_added: 0,
            clipped_samples: clipped,
            blocked,
        })
    }

    /// Seals input; zero padding emits centers floor(t) < input_frames + 31. Repeat until
    /// Finished; padding never counts as input_frames.
    pub fn finish(&mut self, output: &mut [f32]) -> Result<PcmResampleProgress, PcmResampleError> {
        let output_count = self.frame_count(output.len())?;
        let channels = self.channels.len();
        let end = self.input_frames + LEFT_SUPPORT as u64;
        let mut produced = 0;
        let mut padding = 0;
        let mut clipped = 0;
        if self.state == PcmResampleState::Open {
            self.state = PcmResampleState::Flushing;
        }
        if self.input_frames == 0 || self.phase.source_frame >= end {
            self.state = PcmResampleState::Finished;
        }
        while self.state != PcmResampleState::Finished && produced < output_count {
            self.discard_unneeded();
            let needed = self.phase.source_frame + RIGHT_SUPPORT as u64;
            while self.loaded_frames <= needed {
                self.append_frame(None);
                padding += 1;
            }
            clipped += self.output_frame(&mut output[produced * channels..][..channels]);
            produced += 1;
            if self.phase.source_frame >= end {
                self.state = PcmResampleState::Finished;
            }
        }
        let blocked = if self.state == PcmResampleState::Finished {
            PcmResampleBlocked::Finished
        } else {
            PcmResampleBlocked::Output
        };
        Ok(PcmResampleProgress {
            input_consumed: 0,
            output_produced: produced,
            padding_frames_added: padding,
            clipped_samples: clipped,
            blocked,
        })
    }

    fn frame_count(&self, samples: usize) -> Result<usize, PcmResampleError> {
        if samples % self.channels.len() != 0 {
            return Err(PcmResampleError::InvalidFrameShape);
        }
        let frames = samples / self.channels.len();
        if frames > MAX_PCM_FRAMES {
            return Err(PcmResampleError::BufferTooLarge);
        }
        Ok(frames)
    }

    fn discard_unneeded(&mut self) {
        let keep = self.phase.source_frame.saturating_sub(LEFT_SUPPORT as u64);
        while self.history_frames > 0 && self.history_start < keep {
            self.history_head = (self.history_head + 1) % PCM_RESAMPLE_FILTER_TAPS;
            self.history_start += 1;
            self.history_frames -= 1;
        }
        if self.history_frames == 0 {
            self.history_start = self.loaded_frames;
        }
    }

    // At most 64 positions n-31..n+32 are live after pruning; large source steps
    // may skip old coordinates, which are counted but never stored.
    fn append_frame(&mut self, frame: Option<&[f32]>) {
        let keep = self.phase.source_frame.saturating_sub(LEFT_SUPPORT as u64);
        if self.loaded_frames >= keep {
            let slot = (self.history_head + self.history_frames) % PCM_RESAMPLE_FILTER_TAPS;
            let channels = self.channels.len();
            let destination = &mut self.history[slot * channels..][..channels];
            match frame {
                Some(frame) => destination.copy_from_slice(frame),
                None => destination.fill(0.0),
            }
            if self.history_frames == 0 {
                self.history_start = self.loaded_frames;
            }
            self.history_frames += 1;
        }
        self.loaded_frames += 1;
    }

    fn source_sample(&self, tap: usize, channel: usize) -> f64 {
        let Some(index) = (self.phase.source_frame + tap as u64).checked_sub(LEFT_SUPPORT as u64)
        else {
            return 0.0;
        };
        let slot =
            (self.history_head + (index - self.history_start) as usize) % PCM_RESAMPLE_FILTER_TAPS;
        f64::from(self.history[slot * self.channels.len() + channel])
    }

    /// Writes one output frame, advances the exact phase and returns the clipped sample count.
    fn output_frame(&mut self, output: &mut [f32]) -> usize {
        let start = self.phase.numerator as usize * PCM_RESAMPLE_FILTER_TAPS;
        let coefficients = &self.coefficients[start..start + PCM_RESAMPLE_FILTER_TAPS];
        let mut clipped = 0;
        for (channel, destination) in output.iter_mut().enumerate() {
            let mut sum: f64 = coefficients
                .iter()
                .enumerate()
                .map(|(tap, coefficient)| coefficient * self.source_sample(tap, channel))
                .sum();
            if self.config.output == PcmResampleOutput::ClampNormalized {
                let limited = sum.clamp(f64::from(SAMPLE_MINIMUM), f64::from(SAMPLE_MAXIMUM));
                clipped += usize::from(limited != sum);
                sum = limited;
            }
            *destination = sum as f32;
        }
        self.output_frames += 1;
        let numerator = u64::from(self.phase.numerator) + u64::from(self.source_step);
        self.phase.source_frame += numerator / u64::from(self.phase.denominator);
        self.phase.numerator = (numerator % u64::from(self.phase.denominator)) as u32;
        clipped
    }
}

fn greatest_common_divisor(mut first: u32, mut second: u32) -> u32 {
    while second != 0 {
        (first, second) = (second, first % second);
    }
    first
}

/// Blackman-windowed sinc taps per phase, each phase normalized to unit DC gain.
fn filter_bank(phases: u32, cutoff: f64) -> Vec<f64> {
    let mut bank = Vec::with_capacity(phases as usize * PCM_RESAMPLE_FILTER_TAPS);
    for phase in 0..phases {
        let fraction = f64::from(phase) / f64::from(phases);
        let start = bank.len();
        for tap in 0..PCM_RESAMPLE_FILTER_TAPS {
            let angle =
                std::f64::consts::PI * cutoff * (tap as f64 - LEFT_SUPPORT as f64 - fraction);
            let sinc = if angle == 0.0 {
                1.0
            } else {
                angle.sin() / angle
            };
            let window_angle =
                std::f64::consts::TAU * tap as f64 / (PCM_RESAMPLE_FILTER_TAPS - 1) as f64;
            let window = if tap == 0 || tap == PCM_RESAMPLE_FILTER_TAPS - 1 {
                0.0
            } else {
                BLACKMAN_CONSTANT - BLACKMAN_FIRST_COSINE * window_angle.cos()
                    + BLACKMAN_SECOND_COSINE * (window_angle * 2.0).cos()
            };
            bank.push(cutoff * sinc * window);
        }
        let sum: f64 = bank[start..].iter().sum();
        bank[start..]
            .iter_mut()
            .for_each(|coefficient| *coefficient /= sum);
    }
    bank
}
