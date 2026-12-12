//! Module: hex_toolkit::audio_pcm
//! Purpose: Own explicitly opened, exactly configured native playback/capture streams.
//! Created: 2026-10-05
//! Architecture: Safe explicit stream configuration/lifecycle delegates to private
//! Linux UAPI; nonblocking whole-frame transfers allocate no buffers or callbacks.
mod linux_uapi;
mod observation;
use crate::audio::{ChannelPosition, MAX_PCM_FRAMES};
use crate::audio_channel_map::AudioChannelMapPosition;
use crate::audio_device::{
    AudioControlCurrentChannelMap, AudioControlDevice, AudioControlId, AudioControlPcmAssociation,
    AudioDeviceError, MAX_AUDIO_CONTROL_CARD_INDEX,
};
use crate::audio_stream::MAX_PCM_STREAM_CHANNELS;
pub(crate) use linux_uapi::{
    KernelRecord, declare_kernel_record, kernel_field_bytes, kernel_records_bytes,
};
use std::error::Error;
use std::fmt;
use std::io;
use std::os::fd::BorrowedFd;
use std::time::Instant;

pub use observation::{
    AudioPcmChannelLayoutObservation, AudioPcmChannelMapWriteReport, AudioPcmCommandEffect,
    AudioPcmCommandReport, AudioPcmDelayObservation, AudioPcmHostWindow, AudioPcmNativeCall,
    AudioPcmNominalDelay, AudioPcmNominalDelayError, AudioPcmNominalRate,
    AudioPcmObservationIdentity, AudioPcmObservationOwner, AudioPcmObservationScope,
    AudioPcmPauseReport, AudioPcmPointerMoveEffect, AudioPcmPointerMoveReport,
    AudioPcmPointerObservation, AudioPcmPointerRecord, AudioPcmResetReport,
    AudioPcmTimestampObservation, AudioPcmTimingBreaks, AudioPcmTimingGap, AudioPcmTimingIntervals,
    AudioPcmTimingRejection, AudioPcmTimingReport, AudioPcmTimingTracker,
};
/// Maximum ALSA card index accepted by the shared explicit device-path policy.
pub const MAX_AUDIO_PCM_CARD_INDEX: u32 = MAX_AUDIO_CONTROL_CARD_INDEX;
/// Maximum PCM device index accepted by the bounded native-node policy.
pub const MAX_AUDIO_PCM_DEVICE_INDEX: u32 = 255;
/// Upper bound for this initial exact hardware sample-rate path.
pub const MAX_AUDIO_PCM_RATE: u32 = 384_000;
/// A configured buffer must contain at least two complete periods.
pub const MIN_AUDIO_PCM_PERIODS: usize = 2;
/// Native ALSA identities for supported explicit sample access.
pub const AUDIO_PCM_ACCESS_MMAP_INTERLEAVED: u32 = 0;
pub const AUDIO_PCM_ACCESS_RW_INTERLEAVED: u32 = 3;
pub const AUDIO_PCM_ACCESS_RW_NONINTERLEAVED: u32 = 4;
/// Native ALSA standard sample subformat identity.
pub const AUDIO_PCM_SUBFORMAT_STANDARD: u32 = 0;
const NATIVE_FORMAT_SIGNED16_LE: u32 = 2;
const NATIVE_FORMAT_SIGNED24_LE: u32 = 6;
const NATIVE_FORMAT_SIGNED32_LE: u32 = 10;
const NATIVE_FORMAT_SIGNED24_PACKED_LE: u32 = 32;
/// Packed S24_3LE sample width; arrays contain least-significant byte first.
pub const AUDIO_PCM_PACKED24_SAMPLE_BYTES: usize = 3;
const NATIVE_FORMAT_FLOAT_LE: u32 = 14;
const NANOSECONDS_PER_SECOND: i64 = 1_000_000_000;
const AUDIO_TIMESTAMP_DELAY_BIT: u32 = 1 << 4;
const AUDIO_TIMESTAMP_REQUEST_MASK: u32 = 0xffff;
const AUDIO_TIMESTAMP_REPORT_VALID: u32 = 1 << 16;
const AUDIO_TIMESTAMP_REPORT_TYPE_SHIFT: u32 = 17;
const AUDIO_TIMESTAMP_REPORT_TYPE_MASK: u32 = 0xf;
const AUDIO_TIMESTAMP_REPORT_ACCURACY: u32 = 1 << 21;
const AUDIO_TIMESTAMP_KNOWN_BITS: u32 = AUDIO_TIMESTAMP_REPORT_TYPE_MASK
    | AUDIO_TIMESTAMP_DELAY_BIT
    | AUDIO_TIMESTAMP_REPORT_VALID
    | (AUDIO_TIMESTAMP_REPORT_TYPE_MASK << AUDIO_TIMESTAMP_REPORT_TYPE_SHIFT)
    | AUDIO_TIMESTAMP_REPORT_ACCURACY;
/// Fixed u32 word count in one native ALSA 256-bit parameter mask.
pub const AUDIO_PCM_NATIVE_MASK_WORDS: usize = 8;
/// Number of exact native identities representable by one hardware mask.
pub const AUDIO_PCM_NATIVE_MASK_BITS: usize = AUDIO_PCM_NATIVE_MASK_WORDS * u32::BITS as usize;
/// Native interval flag excluding its minimum endpoint.
pub const AUDIO_PCM_INTERVAL_OPEN_MINIMUM: u32 = 1;
/// Native interval flag excluding its maximum endpoint.
pub const AUDIO_PCM_INTERVAL_OPEN_MAXIMUM: u32 = 1 << 1;
/// Native interval flag restricting values to integers; it does not describe holes.
pub const AUDIO_PCM_INTERVAL_INTEGER: u32 = 1 << 2;
/// Native interval flag declaring no values remain.
pub const AUDIO_PCM_INTERVAL_EMPTY: u32 = 1 << 3;
const HARDWARE_MASK_PARAMETERS: usize = 3;
const HARDWARE_INTERVAL_PARAMETERS: usize = 12;
const HARDWARE_INTERVAL_FIRST: usize = 8;
const HARDWARE_SYNCHRONIZATION_BYTES: usize = 16;
const KNOWN_INTERVAL_FLAGS: u32 = AUDIO_PCM_INTERVAL_OPEN_MINIMUM
    | AUDIO_PCM_INTERVAL_OPEN_MAXIMUM
    | AUDIO_PCM_INTERVAL_INTEGER
    | AUDIO_PCM_INTERVAL_EMPTY;

/// Native PCM direction; playback and capture have separate device descriptors.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPcmDirection {
    /// Send interleaved frames to the external driver.
    Playback,
    /// Obtain interleaved frames from the external driver.
    Capture,
}

/// Explicit Linux PCM node identity; no persistent-card or speaker-route promise.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioPcmEndpoint {
    pub card_index: u32,
    pub device_index: u32,
    pub direction: AudioPcmDirection,
}

/// Explicit native access; entry points default to RwInterleaved. MmapInterleaved owns a private
/// DMA mapping and staging and never exposes mapped pointers; planar mappings are unsupported.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPcmAccess {
    MmapInterleaved,
    RwInterleaved,
    RwNonInterleaved,
}

impl AudioPcmAccess {
    pub const fn native_identity(self) -> u32 {
        match self {
            Self::MmapInterleaved => AUDIO_PCM_ACCESS_MMAP_INTERLEAVED,
            Self::RwInterleaved => AUDIO_PCM_ACCESS_RW_INTERLEAVED,
            Self::RwNonInterleaved => AUDIO_PCM_ACCESS_RW_NONINTERLEAVED,
        }
    }
}

/// Exact sample representations with no implicit conversion, sign extension or masking.
/// Signed24Le keeps three low bytes in i32 with an opaque high byte; Signed24PackedLe is 3 bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPcmFormat {
    /// IEEE-754 32-bit little-endian samples, validated as finite [-1, 1] for writes.
    FloatLe,
    /// Signed 16-bit little-endian samples with their complete native value range.
    Signed16Le,
    Signed32Le,
    Signed24Le,
    Signed24PackedLe,
}

impl AudioPcmFormat {
    /// Exact ALSA format mask identity, without enabling unsupported formats.
    pub const fn native_identity(self) -> u32 {
        match self {
            Self::FloatLe => NATIVE_FORMAT_FLOAT_LE,
            Self::Signed16Le => NATIVE_FORMAT_SIGNED16_LE,
            Self::Signed32Le => NATIVE_FORMAT_SIGNED32_LE,
            Self::Signed24Le => NATIVE_FORMAT_SIGNED24_LE,
            Self::Signed24PackedLe => NATIVE_FORMAT_SIGNED24_PACKED_LE,
        }
    }

    /// Physical storage bytes for one channel sample.
    pub const fn sample_bytes(self) -> usize {
        match self {
            Self::FloatLe => std::mem::size_of::<f32>(),
            Self::Signed16Le => std::mem::size_of::<i16>(),
            Self::Signed32Le | Self::Signed24Le => std::mem::size_of::<i32>(),
            Self::Signed24PackedLe => AUDIO_PCM_PACKED24_SAMPLE_BYTES,
        }
    }
}

/// Validated external PCM control-protocol version, not a kernel release number.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioPcmProtocol {
    pub major: u16,
    pub minor: u8,
    pub patch: u8,
}

/// Identity observed when this particular PCM descriptor opened.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioPcmInfo {
    pub endpoint: AudioPcmEndpoint,
    /// Subdevice assigned by the kernel; no subdevice preference is inferred.
    pub subdevice: u32,
    pub subdevices_total: u32,
    pub subdevices_available: u32,
    /// Driver presentation ID, not a persistent hardware identity.
    pub id: String,
    pub name: String,
    pub subdevice_name: String,
    /// Raw device class; it does not establish a speaker mode.
    pub device_class: i32,
    pub device_subclass: i32,
}

/// One native hardware mask axis, retaining identities beyond implemented transfers.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPcmMaskParameter {
    /// Native access mask; advertised bits alone do not establish mapping support.
    Access = 0,
    /// ALSA sample-format identity: returned formats do not widen typed transfer support.
    Format = 1,
    /// ALSA subformat identity.
    Subformat = 2,
}

impl AudioPcmMaskParameter {
    pub const fn native_index(self) -> u8 {
        self as u8
    }
}

/// One native interval axis; values are bounds, not enumerated supported choices.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPcmIntervalParameter {
    /// Physical storage bits per sample.
    SampleBits = 8,
    /// Physical storage bits per interleaved frame.
    FrameBits = 9,
    /// Channel count without a physical speaker mapping.
    Channels = 10,
    /// Approximate sample rate in samples per second.
    Rate = 11,
    /// Approximate period duration in microseconds.
    PeriodTime = 12,
    /// Approximate period size in frames.
    PeriodSize = 13,
    /// Approximate period storage size in bytes.
    PeriodBytes = 14,
    /// Approximate number of periods per buffer.
    Periods = 15,
    /// Approximate buffer duration in microseconds.
    BufferTime = 16,
    /// Hardware buffer size in frames.
    BufferSize = 17,
    /// Hardware buffer storage size in bytes.
    BufferBytes = 18,
    /// Legacy approximate tick duration in microseconds, retained without using it.
    TickTime = 19,
}

impl AudioPcmIntervalParameter {
    pub const fn native_index(self) -> u8 {
        self as u8
    }

    const fn storage_index(self) -> usize {
        self as usize - HARDWARE_INTERVAL_FIRST
    }
}

/// Lossless fixed-size native parameter mask; individual bits identify raw choices.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioPcmNativeMask {
    words: [u32; AUDIO_PCM_NATIVE_MASK_WORDS],
}

impl AudioPcmNativeMask {
    /// Preserve every caller or returned native mask word without selecting a value.
    pub const fn from_words(words: [u32; AUDIO_PCM_NATIVE_MASK_WORDS]) -> Self {
        Self { words }
    }

    /// Initially permit every native identity; the kernel will refine this mask.
    pub const fn any() -> Self {
        Self {
            words: [u32::MAX; AUDIO_PCM_NATIVE_MASK_WORDS],
        }
    }

    /// Represent one exact native identity, rejecting indices outside 0 through 255.
    pub fn single(native_identity: u32) -> Result<Self, AudioPcmError> {
        if native_identity as usize >= AUDIO_PCM_NATIVE_MASK_BITS {
            return Err(AudioPcmError::InvalidCapabilityQuery);
        }
        let mut words = [0; AUDIO_PCM_NATIVE_MASK_WORDS];
        words[native_identity as usize / u32::BITS as usize] = 1 << (native_identity % u32::BITS);
        Ok(Self { words })
    }

    /// Borrow all eight exact words; unknown future identities remain represented.
    pub const fn words(&self) -> &[u32; AUDIO_PCM_NATIVE_MASK_WORDS] {
        &self.words
    }

    /// Whether a raw identity's bit is present; this does not prove a complete setup.
    pub fn contains(&self, native_identity: u32) -> bool {
        (native_identity as usize) < AUDIO_PCM_NATIVE_MASK_BITS
            && self.words[native_identity as usize / u32::BITS as usize]
                & (1 << (native_identity % u32::BITS))
                != 0
    }

    pub fn is_empty(&self) -> bool {
        self.words.iter().all(|word| *word == 0)
    }
}

/// Native numeric bounds and flags, preserving unknown bits without inventing steps.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioPcmNativeInterval {
    minimum: u32,
    maximum: u32,
    flags: u32,
}

impl AudioPcmNativeInterval {
    /// Preserve raw bounds and flags; capability requests validate these before I/O.
    pub const fn from_raw(minimum: u32, maximum: u32, flags: u32) -> Self {
        Self {
            minimum,
            maximum,
            flags,
        }
    }

    /// Initially permit the complete unsigned native numeric interval.
    pub const fn any() -> Self {
        Self {
            minimum: 0,
            maximum: u32::MAX,
            flags: 0,
        }
    }

    /// Restrict one interval axis to one exact closed integer value.
    pub const fn exact_integer(value: u32) -> Self {
        Self {
            minimum: value,
            maximum: value,
            flags: AUDIO_PCM_INTERVAL_INTEGER,
        }
    }

    pub const fn minimum(self) -> u32 {
        self.minimum
    }

    pub const fn maximum(self) -> u32 {
        self.maximum
    }

    pub const fn flags(self) -> u32 {
        self.flags
    }

    pub const fn open_minimum(self) -> bool {
        self.flags & AUDIO_PCM_INTERVAL_OPEN_MINIMUM != 0
    }

    pub const fn open_maximum(self) -> bool {
        self.flags & AUDIO_PCM_INTERVAL_OPEN_MAXIMUM != 0
    }

    pub const fn integer(self) -> bool {
        self.flags & AUDIO_PCM_INTERVAL_INTEGER != 0
    }

    pub const fn is_empty(self) -> bool {
        self.flags & AUDIO_PCM_INTERVAL_EMPTY != 0
    }

    pub const fn unknown_flags(self) -> u32 {
        self.flags & !KNOWN_INTERVAL_FLAGS
    }

    /// Return a closed single integer bound only when all flags are understood.
    /// This describes one axis only; it is not proof of a feasible combined setup.
    pub const fn exact_integer_value(self) -> Option<u32> {
        if self.minimum == self.maximum
            && self.integer()
            && !self.is_empty()
            && !self.open_minimum()
            && !self.open_maximum()
            && self.unknown_flags() == 0
        {
            Some(self.minimum)
        } else {
            None
        }
    }

    fn validate_input(self) -> Result<(), AudioPcmError> {
        if self.unknown_flags() != 0
            || self.is_empty()
            || self.minimum > self.maximum
            || (self.minimum == self.maximum && (self.open_minimum() || self.open_maximum()))
        {
            return Err(AudioPcmError::InvalidCapabilityQuery);
        }
        if self.integer() {
            let low = self
                .minimum
                .checked_add(u32::from(self.open_minimum()))
                .ok_or(AudioPcmError::InvalidCapabilityQuery)?;
            let high = self
                .maximum
                .checked_sub(u32::from(self.open_maximum()))
                .ok_or(AudioPcmError::InvalidCapabilityQuery)?;
            if low > high {
                return Err(AudioPcmError::InvalidCapabilityQuery);
            }
        }
        Ok(())
    }
}

/// All three native masks and twelve interval axes in fixed owned storage; refined bounds may
/// hide holes and cross-axis dependencies, so the driver's rule graph is not enumerated.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioPcmHardwareParameters {
    masks: [AudioPcmNativeMask; HARDWARE_MASK_PARAMETERS],
    intervals: [AudioPcmNativeInterval; HARDWARE_INTERVAL_PARAMETERS],
}

impl AudioPcmHardwareParameters {
    /// Create broad caller constraints without opening or probing any device.
    pub const fn any() -> Self {
        Self {
            masks: [AudioPcmNativeMask::any(); HARDWARE_MASK_PARAMETERS],
            intervals: [AudioPcmNativeInterval::any(); HARDWARE_INTERVAL_PARAMETERS],
        }
    }

    /// Return a copied native mask using its typed parameter identity.
    pub const fn mask(&self, parameter: AudioPcmMaskParameter) -> AudioPcmNativeMask {
        self.masks[parameter as usize]
    }

    /// Replace one entire native mask; a request rejects empty masks before dispatch.
    pub fn set_mask(&mut self, parameter: AudioPcmMaskParameter, mask: AudioPcmNativeMask) {
        self.masks[parameter as usize] = mask;
    }

    /// Return a copied native interval, including its original open/unknown flags.
    pub const fn interval(&self, parameter: AudioPcmIntervalParameter) -> AudioPcmNativeInterval {
        self.intervals[parameter.storage_index()]
    }

    /// Replace one entire interval; requests reject empty/unknown-flag constraints.
    pub fn set_interval(
        &mut self,
        parameter: AudioPcmIntervalParameter,
        interval: AudioPcmNativeInterval,
    ) {
        self.intervals[parameter.storage_index()] = interval;
    }

    fn validate_input(&self) -> Result<(), AudioPcmError> {
        if self.masks.iter().any(AudioPcmNativeMask::is_empty) {
            return Err(AudioPcmError::InvalidCapabilityQuery);
        }
        for interval in self.intervals {
            interval.validate_input()?;
        }
        Ok(())
    }
}

/// Explicit fixed-size refinement request for an already caller-opened endpoint.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioPcmRefineRequest {
    pub endpoint: AudioPcmEndpoint,
    /// Complete native parameter constraints, not preferred or guessed common rates.
    pub parameters: AudioPcmHardwareParameters,
    /// Request the native NORESAMPLE hardware flag; no userspace converter is added.
    pub avoid_resampling: bool,
}

impl AudioPcmRefineRequest {
    /// Create broad native constraints with explicit endpoint and NORESAMPLE policy.
    /// No descriptor is opened and no configuration is selected by construction.
    pub const fn new(endpoint: AudioPcmEndpoint) -> Self {
        Self {
            endpoint,
            parameters: AudioPcmHardwareParameters::any(),
            avoid_resampling: true,
        }
    }

    /// Validate bounded endpoint, nonempty masks and consistent understood intervals.
    /// This detects malformed caller input without asserting hardware compatibility.
    pub fn validate(&self) -> Result<(), AudioPcmError> {
        if self.endpoint.card_index > MAX_AUDIO_PCM_CARD_INDEX
            || self.endpoint.device_index > MAX_AUDIO_PCM_DEVICE_INDEX
        {
            return Err(AudioPcmError::InvalidEndpoint);
        }
        self.parameters.validate_input()
    }
}

/// One native HW_REFINE response with the original constraints; marginal bounds can hide holes,
/// so their product is not a setup list. Opening IDs are not leases.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioPcmCapabilities {
    pub request: AudioPcmRefineRequest,
    pub subdevice: u32,
    pub protocol: AudioPcmProtocol,
    /// Refined masks and interval bounds with all native returned identities/flags.
    pub parameters: AudioPcmHardwareParameters,
    pub hardware_flags: u32,
    pub requested_parameter_mask: u32,
    pub changed_parameter_mask: u32,
    pub info_flags: u32,
    /// Raw significant bits; zero/broad context may be unavailable.
    pub significant_bits: u32,
    /// Raw rate numerator; unspecific intervals may not establish a rate.
    pub rate_numerator: u32,
    /// Raw rate denominator; zero remains explicit rather than fabricating a rate.
    pub rate_denominator: u32,
    /// Raw FIFO value in native units.
    pub fifo_size_native_units: u64,
    pub synchronization_id: [u8; HARDWARE_SYNCHRONIZATION_BYTES],
}

/// Complete exact request; unsupported combinations fail without fallback conversion.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioPcmRequest {
    pub format: AudioPcmFormat,
    pub rate: u32,
    /// Caller-known native slot order, unique and from one through eight channels.
    /// This is not negotiated, applied or certified as a hardware speaker route.
    pub positions: Vec<ChannelPosition>,
    /// Exact positive period size, no larger than MAX_PCM_FRAMES.
    pub period_frames: usize,
    pub buffer_frames: usize,
}

impl AudioPcmRequest {
    /// Validate resource bounds, explicit channel uniqueness and whole periods.
    /// Does not contact a device or establish hardware support.
    pub fn validate(&self) -> Result<(), AudioPcmError> {
        if self.rate == 0
            || self.rate > MAX_AUDIO_PCM_RATE
            || self.positions.is_empty()
            || self.positions.len() > MAX_PCM_STREAM_CHANNELS
            || self.period_frames == 0
            || self.period_frames > MAX_PCM_FRAMES
            || self.buffer_frames > MAX_PCM_FRAMES
            || self.buffer_frames / self.period_frames < MIN_AUDIO_PCM_PERIODS
            || self.buffer_frames % self.period_frames != 0
        {
            return Err(AudioPcmError::InvalidConfiguration);
        }
        for (index, position) in self.positions.iter().enumerate() {
            if self.positions[..index].contains(position) {
                return Err(AudioPcmError::InvalidConfiguration);
            }
        }
        Ok(())
    }
}

/// Driver-reported rational rate; it is not a measured clock calibration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioPcmRateRatio {
    pub numerator: u32,
    /// Nonzero denominator.
    pub denominator: u32,
}

/// Initial configuration confirmed by returned kernel parameters; thresholds keep that setup
/// after updates, and software_parameters reports the latest acknowledgment separately.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioPcmAcceptedConfig {
    pub access: AudioPcmAccess,
    pub format: AudioPcmFormat,
    pub rate: u32,
    /// Reported rational hardware rate, or None when both fields are unspecified.
    pub rate_ratio: Option<AudioPcmRateRatio>,
    /// Confirmed native channel count, without inferred stereo/surround routing.
    pub channels: usize,
    /// Unchanged caller-declared native slot order; physical mapping remains external.
    pub positions: Vec<ChannelPosition>,
    pub period_frames: usize,
    pub buffer_frames: usize,
    pub periods: usize,
    pub frame_bytes: usize,
    pub period_bytes: usize,
    pub buffer_bytes: usize,
    /// Driver capability bits, preserved without advertising unimplemented methods.
    pub hardware_info_flags: u32,
    /// Driver-reported significant sample bits; zero can mean unspecified.
    pub significant_bits: u32,
    pub fifo_frames: u64,
    /// Confirmed minimum frames available for a native readiness wakeup.
    pub avail_min_frames: u64,
    /// Automatic start threshold; configured to the native pointer boundary.
    pub start_threshold_frames: u64,
    pub stop_threshold_frames: u64,
    /// Confirmed native pointer wrapping boundary; not a transport ring capacity.
    pub pointer_boundary_frames: u64,
    /// Explicitly enabled native system clock; None preserves default disabled timing.
    pub timestamp_clock: Option<AudioPcmTimestampClock>,
}

/// Literal CHANNEL_INFO copyback for LP64: offset is signed (-1 means unmappable), first/step
/// keep native bit units. No field certifies mmap support, routing or safe memory access.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioPcmChannelLayoutRecord {
    pub channel: u32,
    pub alignment_padding: u32,
    pub offset_bytes: i64,
    pub first_sample_bits: u32,
    pub step_bits: u32,
}

pub(crate) fn validate_channel_layout(channel: u32, channels: usize) -> Result<(), AudioPcmError> {
    if channel as usize >= channels {
        Err(AudioPcmError::InvalidChannel)
    } else {
        Ok(())
    }
}

pub const AUDIO_PCM_SOFTWARE_RESERVED_BYTES: usize = 56;
pub const AUDIO_PCM_POINTER_UNION_WORDS: usize = 8;

/// Both modes read the application pointer and availability minimum; RefreshHardware can change
/// state (xrun). Neither writes pointers or thresholds; a call can block despite O_NONBLOCK.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPcmPointerQuery {
    Cached,
    RefreshHardware,
}

/// Qualified core pointer metadata, not full STATUS or delay. Pointers wrap at
/// pointer_boundary_frames, not ring capacity; timestamps stay raw timespec words.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioPcmPointerSnapshot {
    pub state: AudioPcmState,
    pub hardware_pointer_frames: u64,
    pub application_pointer_frames: u64,
    pub avail_min_frames: u64,
    pub pointer_boundary_frames: u64,
    pub reference_timestamp: AudioPcmRawTimestamp,
    pub audio_timestamp: AudioPcmRawTimestamp,
    pub suspended_from: Option<AudioPcmState>,
}

/// Thresholds select 0..buffer frames or the native pointer boundary; start-at-boundary prevents
/// transfer-triggered start, stop-at-boundary disables xrun stop. Not ring capacity.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPcmThreshold {
    Frames(usize),
    PointerBoundary,
}

impl AudioPcmThreshold {
    fn valid(self, buffer_frames: usize) -> bool {
        match self {
            Self::Frames(frames) => frames <= buffer_frames,
            Self::PointerBoundary => true,
        }
    }

    pub(crate) fn frames(self, boundary: u64) -> u64 {
        match self {
            Self::Frames(frames) => frames as u64,
            Self::PointerBoundary => boundary,
        }
    }
}

/// Software policy: availability 1..buffer frames and finite start/stop thresholds fit the buffer.
/// Updating a running stream can change state; transfers may start it at the threshold.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioPcmSoftwareThresholds {
    pub avail_min_frames: usize,
    pub start_threshold: AudioPcmThreshold,
    pub stop_threshold: AudioPcmThreshold,
}

impl AudioPcmSoftwareThresholds {
    pub(crate) fn validate(self, buffer_frames: usize) -> Result<(), AudioPcmError> {
        if buffer_frames == 0
            || buffer_frames > MAX_PCM_FRAMES
            || self.avail_min_frames == 0
            || self.avail_min_frames > buffer_frames
            || !self.start_threshold.valid(buffer_frames)
            || !self.stop_threshold.valid(buffer_frames)
        {
            return Err(AudioPcmError::InvalidSoftwareThresholds);
        }
        Ok(())
    }
}

/// Literal SW_PARAMS record for LP64 including padding; a failed call can return input, partial
/// copyback or applied settings without proving acknowledgment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioPcmSoftwareParameters {
    pub timestamp_mode: i32,
    pub period_step: u32,
    pub sleep_minimum: u32,
    pub alignment_padding: u32,
    pub avail_min_frames: u64,
    pub transfer_alignment_frames: u64,
    pub start_threshold_frames: u64,
    pub stop_threshold_frames: u64,
    pub silence_threshold_frames: u64,
    pub silence_size_frames: u64,
    pub pointer_boundary_frames: u64,
    pub protocol: u32,
    pub timestamp_type: u32,
    pub reserved: [u8; AUDIO_PCM_SOFTWARE_RESERVED_BYTES],
}

/// One bounded nonblocking whole-frame transfer observation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPcmTransfer {
    /// Transfer completed wholly or partially; a zero count is not disconnection.
    Frames {
        /// Confirmed complete frames transferred; never larger than the request.
        frames: usize,
        /// Caller-requested complete frame count, permitting explicit partial handling.
        requested_frames: usize,
    },
    /// Driver has no currently available transfer capacity/data; no automatic retry.
    WouldBlock,
    /// Interrupted operation; no automatic retry or deadline claim.
    Interrupted,
    /// Playback underrun or capture overrun; caller may explicitly prepare again.
    Xrun,
    /// Driver reports suspension; explicit resume is separate from this transfer.
    Suspended,
    /// Driver no longer exposes the stream; reopening/rebinding is caller-owned.
    Disconnected,
}

/// Internal readiness observation; no event reserves later transfer capacity.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AudioPcmReadiness {
    /// One native readiness/error event; actual transfer must confirm its meaning.
    Native,
    /// Owned interrupt reader has a coalesced control byte.
    Wake,
    /// Interrupt descriptor reports close/error/invalidity; no transfer proof.
    WakeClosed,
    /// Readiness syscall was interrupted; caller policy remains explicit.
    Interrupted,
}

/// Exact native state names; unknown values remain visible without inference.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPcmState {
    /// Descriptor opened without hardware parameters.
    Open,
    /// Hardware configured but not prepared.
    Setup,
    /// Prepared; transfer-triggered start follows the configured software policy.
    Prepared,
    /// Native stream reports running at this observation.
    Running,
    /// Playback underrun or capture overrun.
    Xrun,
    /// Playback is finishing queued data, or stopped capture retains unread data.
    Draining,
    /// Native hardware-paused state; explicit pause(false) requests release.
    Paused,
    /// Native power-management suspension.
    Suspended,
    /// Native stream is disconnected.
    Disconnected,
    /// Unrecognized driver state; control operations do not guess its semantics.
    Unknown(i32),
}

/// Realtime-clock trigger timestamp, not a monotonic deadline or audio clock.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioPcmRealtimeTimestamp {
    pub seconds: i64,
    /// Fractional nanoseconds, validated below one billion.
    pub nanoseconds: u32,
}

/// Explicit pre-configuration system-clock selection; never an audio-clock identity.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum AudioPcmTimestampClock {
    /// Linux CLOCK_MONOTONIC, subject to frequency corrections.
    Monotonic = 1,
    /// Linux CLOCK_MONOTONIC_RAW, without frequency corrections.
    MonotonicRaw = 2,
}

/// Unmodified native timespec words; validated accessors never conceal malformed data.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioPcmRawTimestamp {
    pub seconds: i64,
    /// Native signed fractional nanoseconds, not yet range-validated.
    pub nanoseconds: i64,
}

impl AudioPcmRawTimestamp {
    fn validate(self, zero_is_sentinel: bool) -> Result<(u64, u32), AudioPcmTimestampUnavailable> {
        if self.seconds < 0 || self.nanoseconds < 0 || self.nanoseconds >= NANOSECONDS_PER_SECOND {
            return Err(AudioPcmTimestampUnavailable::MalformedTimestamp);
        }
        if zero_is_sentinel && self.seconds == 0 && self.nanoseconds == 0 {
            return Err(AudioPcmTimestampUnavailable::ZeroTimestamp);
        }
        Ok((self.seconds as u64, self.nanoseconds as u32))
    }

    fn system(
        self,
        clock: AudioPcmTimestampClock,
    ) -> Result<AudioPcmSystemTimestamp, AudioPcmTimestampUnavailable> {
        let (seconds, nanoseconds) = self.validate(true)?;
        Ok(AudioPcmSystemTimestamp {
            clock,
            seconds,
            nanoseconds,
        })
    }
}

/// Range-validated system timestamp in the explicitly configured monotonic domain.
/// This is driver/core-reported system time, not Unix time or a host Instant conversion.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioPcmSystemTimestamp {
    pub clock: AudioPcmTimestampClock,
    pub seconds: u64,
    /// Fractional nanoseconds below one billion.
    pub nanoseconds: u32,
}

/// Named native audio-time request/report identities, independent of system clocks.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum AudioPcmAudioTimestampType {
    /// Time derived from the DMA hardware pointer; not a physical link measurement.
    Dma = 1,
    /// Link time reset on startup.
    Link = 2,
    /// Link time without startup reset.
    LinkAbsolute = 3,
    /// Indirectly estimated link time.
    LinkEstimated = 4,
    /// Driver reports link time synchronized with system time.
    LinkSynchronized = 5,
}

impl AudioPcmAudioTimestampType {
    fn from_native(value: u32) -> Option<Self> {
        match value {
            1 => Some(Self::Dma),
            2 => Some(Self::Link),
            3 => Some(Self::LinkAbsolute),
            4 => Some(Self::LinkEstimated),
            5 => Some(Self::LinkSynchronized),
            _ => None,
        }
    }
}

/// Explicit STATUS_EXT audio-time selection; fallback is reported by actual type.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioPcmTimestampRequest {
    /// Desired DMA/link source; driver support is not assumed.
    pub audio_type: AudioPcmAudioTimestampType,
    pub include_delay: bool,
}

impl AudioPcmTimestampRequest {
    fn native_bits(self) -> u32 {
        self.audio_type as u32
            | if self.include_delay {
                AUDIO_TIMESTAMP_DELAY_BIT
            } else {
                0
            }
    }
}

/// Validity reason for an unavailable operation or range/metadata-gated timestamp.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPcmTimestampUnavailable {
    /// Explicit timestamp mode was not enabled during configuration.
    Disabled,
    /// Native protocol is outside the supported 2.0.18-or-newer subset.
    UnsupportedProtocol,
    /// Native ioctl is unsupported; no STATUS fallback is substituted.
    Unsupported,
    /// Native call was interrupted.
    Interrupted,
    /// Native call would block; no retry occurs.
    WouldBlock,
    /// Native underrun/overrun.
    Xrun,
    /// Native suspension.
    Suspended,
    /// Native state rejected the call, without inferring the actual resulting state.
    InvalidState,
    /// Native device/descriptor disconnection.
    Disconnected,
    /// Native all-zero system timestamp sentinel; raw words remain available.
    ZeroTimestamp,
    /// Negative seconds or fractional nanoseconds outside the accepted range.
    MalformedTimestamp,
    /// Native audio report-valid flag is absent, commonly in inactive states.
    AudioReportUnavailable,
    /// Returned reserved bits or request echo do not match supported semantics.
    UnknownReportMetadata,
    /// Reported actual audio-time type is unrecognized or legacy COMPAT.
    UnsupportedAudioType,
}

/// Range-validated audio time; zero is valid when its report-valid bit is set. actual_type names
/// the source (DMA fallback included); accuracy stays native metadata.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioPcmAudioTimestamp {
    pub actual_type: AudioPcmAudioTimestampType,
    pub seconds: u64,
    /// Fractional nanoseconds below one billion.
    pub nanoseconds: u32,
}

/// One native STATUS_EXT snapshot with raw timing words; fields can be stale after state capture.
/// It clears peak/overrange counters but changes no SW_PARAMS clock mode.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioPcmTimestampSnapshot {
    /// Core status; its legacy realtime trigger field stays None in this mode.
    pub status: AudioPcmStatus,
    pub clock: AudioPcmTimestampClock,
    pub request: AudioPcmTimestampRequest,
    pub trigger: AudioPcmRawTimestamp,
    pub reference: AudioPcmRawTimestamp,
    pub driver: AudioPcmRawTimestamp,
    pub audio: AudioPcmRawTimestamp,
    /// Complete returned packed request/report bits, including unknown values.
    pub native_report_data: u32,
    pub native_accuracy_nanoseconds: u32,
}

impl AudioPcmTimestampSnapshot {
    /// Validated trigger system time; raw all-zero sentinel remains distinguishable.
    pub fn trigger_timestamp(
        &self,
    ) -> Result<AudioPcmSystemTimestamp, AudioPcmTimestampUnavailable> {
        self.trigger.system(self.clock)
    }

    /// Validated reference system time; never promoted to an audio-clock reading.
    pub fn reference_timestamp(
        &self,
    ) -> Result<AudioPcmSystemTimestamp, AudioPcmTimestampUnavailable> {
        self.reference.system(self.clock)
    }

    /// Validated driver assembly system time, without a simultaneity guarantee.
    pub fn driver_timestamp(
        &self,
    ) -> Result<AudioPcmSystemTimestamp, AudioPcmTimestampUnavailable> {
        self.driver.system(self.clock)
    }

    /// Validate report bits, actual source and audio timespec; zero audio time is usable.
    pub fn audio_timestamp(&self) -> Result<AudioPcmAudioTimestamp, AudioPcmTimestampUnavailable> {
        if self.native_report_data & !AUDIO_TIMESTAMP_KNOWN_BITS != 0
            || self.native_report_data & AUDIO_TIMESTAMP_REQUEST_MASK != self.request.native_bits()
        {
            return Err(AudioPcmTimestampUnavailable::UnknownReportMetadata);
        }
        if self.native_report_data & AUDIO_TIMESTAMP_REPORT_VALID == 0 {
            return Err(AudioPcmTimestampUnavailable::AudioReportUnavailable);
        }
        let actual_type = AudioPcmAudioTimestampType::from_native(
            (self.native_report_data >> AUDIO_TIMESTAMP_REPORT_TYPE_SHIFT)
                & AUDIO_TIMESTAMP_REPORT_TYPE_MASK,
        )
        .ok_or(AudioPcmTimestampUnavailable::UnsupportedAudioType)?;
        let (seconds, nanoseconds) = self.audio.validate(false)?;
        Ok(AudioPcmAudioTimestamp {
            actual_type,
            seconds,
            nanoseconds,
        })
    }

    /// Return reported accuracy only with a valid typed audio report and accuracy bit.
    /// Some(0) preserves a native zero accuracy word; no calibration is inferred.
    pub fn audio_accuracy_nanoseconds(&self) -> Option<u32> {
        self.audio_timestamp().ok()?;
        (self.native_report_data & AUDIO_TIMESTAMP_REPORT_ACCURACY != 0)
            .then_some(self.native_accuracy_nanoseconds)
    }
}

/// Once-owned EXT result, retaining native errors rather than substituting zeros.
#[derive(Debug)]
pub enum AudioPcmTimestampOutcome {
    /// Native snapshot; individual timestamp fields still require validity accessors.
    Observed(AudioPcmTimestampSnapshot),
    /// Unsupported/disabled mode or classified native failure.
    Unavailable(AudioPcmTimestampUnavailable),
}

/// Native STATUS observation reserving no transfer capacity; exposes realtime trigger time only
/// (monotonic data is STATUS_EXT). Refresh clears peak counters; fields are not a transaction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioPcmStatus {
    pub direction: AudioPcmDirection,
    pub state: AudioPcmState,
    /// Realtime trigger time; None for the zero sentinel or opted-in monotonic mode.
    pub trigger_timestamp: Option<AudioPcmRealtimeTimestamp>,
    pub application_pointer_frames: u64,
    pub hardware_pointer_frames: u64,
    /// Signed driver-reported delay, retained without negative-value clamping.
    pub delay_frames: i64,
    pub available_frames: u64,
    pub peak_available_frames: u64,
    /// Native ADC overrange observations since their previous clearing read.
    pub adc_overrange_events: u64,
    /// Configured native buffer size, used only for bounded observation conversion.
    pub buffer_frames: usize,
    /// Driver state saved by suspension, meaningful only while Suspended.
    pub suspended_from: Option<AudioPcmState>,
}

impl AudioPcmStatus {
    /// Bounded availability for a transferable state; None means error/unknown state or beyond the
    /// buffer. Some(0) is a valid empty observation, never a readiness reservation.
    pub fn bounded_available_frames(&self) -> Option<usize> {
        if matches!(
            self.state,
            AudioPcmState::Prepared | AudioPcmState::Running | AudioPcmState::Draining
        ) && self.available_frames <= self.buffer_frames as u64
        {
            Some(self.available_frames as usize)
        } else {
            None
        }
    }
}

/// Native reason a DELAY call produced no usable signed frame observation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPcmDelayUnavailable {
    /// Native underrun/overrun; no automatic reset is performed.
    Xrun,
    /// Suspended stream; no automatic resume is performed.
    Suspended,
    /// Native state disallows DELAY, including stopped capture drain.
    InvalidState,
    /// Native call would block; no retry is performed.
    WouldBlock,
    /// Native call was interrupted; no retry is performed.
    Interrupted,
    /// Native driver/kernel does not implement this observation.
    Unsupported,
    /// Native descriptor/device is disconnected; no reopening occurs.
    Disconnected,
}

/// Once-owned native delay result. A failed call never promotes initialized
/// output storage to a valid zero-frame value. Negative reported counts survive.
#[derive(Debug)]
pub enum AudioPcmDelayOutcome {
    /// Exact signed native delay, including direction-specific driver contributions.
    Frames(i64),
    /// Classified native failure; no zero value is substituted.
    Unavailable(AudioPcmDelayUnavailable),
}

/// Result of a single explicit nonblocking drain attempt and bounded status reads.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPcmDrainOutcome {
    /// Native Setup state observed; this is not proof of audible hardware output.
    /// A raced native xrun can also reach Setup through the kernel's drain semantics.
    Complete,
    /// Native drain remains in progress; caller owns readiness waiting and later calls.
    Pending,
    /// Capture stopped with unread data; caller must explicitly read or discard it.
    CaptureStopped {
        /// Raw driver-reported unread frames at the post-command observation.
        unread_frames: u64,
    },
    /// Kernel command was interrupted; state/effects must be reconciled explicitly.
    Interrupted,
    /// Xrun was observed; drain does not silently prepare/reset the stream.
    Xrun,
    /// Suspension was observed; drain does not implicitly resume.
    Suspended,
    /// Driver reports disconnection; no automatic reopening occurs.
    Disconnected,
}

/// Outcome of one explicit native suspension-resume request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPcmResumeOutcome {
    /// Resume ioctl acknowledged; saved state may be restored, including Running.
    Resumed,
    /// Device is not currently ready to resume; no retry occurs here.
    WouldBlock,
    /// Native resume was interrupted, without a rollback claim.
    Interrupted,
    /// Native capability/kernel does not support resume; no prepare fallback occurs.
    Unsupported,
    /// Preflight state was not Suspended; no resume command was submitted.
    NotSuspended,
    /// Driver reports disconnection.
    Disconnected,
}

/// One explicit hardware pause/release outcome, without emulation or retry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPcmPauseOutcome {
    /// The pause ioctl succeeded; the later observation can already differ.
    Acknowledged,
    /// Preflight observed the requested state; no command was dispatched.
    AlreadyInRequestedState,
    /// Hardware capability or native command is unsupported; no fallback occurs.
    Unsupported,
    /// Native command returned EAGAIN; effective changes remain uncertain.
    WouldBlock,
    /// Native command was interrupted; effective changes remain uncertain.
    Interrupted,
    /// Native command rejected a raced state; no rollback is assumed.
    StateChanged,
    /// Xrun observed or reported; no automatic prepare occurs.
    Xrun,
    /// Suspension observed or reported; no automatic resume occurs.
    Suspended,
    /// Disconnection observed or reported; no reopening occurs.
    Disconnected,
}

/// Application-pointer operations: playback rewind withdraws queued frames, capture skip
/// discards unread frames. Playback forward and capture rewind are outside this subset.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPcmPointerMoveKind {
    /// Native REWIND on an explicitly owned playback stream.
    RewindPlayback,
    /// Native FORWARD on an explicitly owned capture stream.
    SkipCapture,
}

impl AudioPcmPointerMoveKind {
    pub(crate) fn validate(
        self,
        direction: AudioPcmDirection,
        frames: usize,
        buffer_frames: usize,
    ) -> Result<(), AudioPcmError> {
        let expected = match self {
            Self::RewindPlayback => AudioPcmDirection::Playback,
            Self::SkipCapture => AudioPcmDirection::Capture,
        };
        if direction != expected {
            return Err(AudioPcmError::WrongDirection);
        }
        if frames == 0 || frames > buffer_frames || frames > MAX_PCM_FRAMES {
            return Err(AudioPcmError::InvalidBuffer);
        }
        Ok(())
    }
}

/// Native PCM input, negotiation, lifecycle or transfer failure.
#[derive(Debug)]
pub enum AudioPcmError {
    /// This implementation supports only Linux x86-64's little-endian LP64 ABI.
    UnsupportedPlatform,
    /// Card/device index exceeds the explicit node-path bound.
    InvalidEndpoint,
    /// Node was not a character device.
    NotCharacterDevice,
    /// The external driver returned an incompatible PCM protocol.
    IncompatibleProtocol,
    /// Typed STATUS supports the source-reviewed native 2.0.11-or-newer layout.
    UnsupportedStatusProtocol,
    UnsupportedPointerProtocol,
    /// Explicit timestamp configuration supports the reviewed 2.0.18-or-newer subset.
    UnsupportedTimestampProtocol,
    /// Opened PCM identity does not match the requested card/device/direction.
    IdentityChanged,
    /// Shape, rate, speaker uniqueness or buffer/period request violated bounds.
    InvalidConfiguration,
    InvalidSoftwareThresholds,
    InvalidChannel,
    /// Capability masks/intervals are empty, inconsistent or contain unknown input flags.
    InvalidCapabilityQuery,
    /// The kernel could not refine the caller's exact native constraint space.
    CapabilityQueryRejected {
        source: io::Error,
    },
    /// Driver could not satisfy the exact requested supported configuration.
    ConfigurationRejected {
        operation: &'static str,
        source: io::Error,
    },
    /// Playback/capture direction does not permit the requested typed operation.
    WrongDirection,
    /// Typed sample representation does not match the accepted configuration.
    WrongFormat,
    WrongAccess,
    /// Native DMA flags or channel geometry do not permit bounded packed access.
    UnsupportedMapping,
    /// An earlier pointer commit was uncertain. Explicit successful prepare is required.
    MappingInvalidated,
    /// DMA bytes were staged but the pointer commit was not confirmed; no frames are credited and
    /// capture storage is unchanged. A playback ring prefix may contain data.
    MappingCommitIndeterminate {
        frames_staged: usize,
        application_pointer_frames: u64,
        source: io::Error,
    },
    /// Samples do not form whole frames or exceed MAX_PCM_FRAMES.
    InvalidBuffer,
    /// Whole playback input was rejected before dispatch for nonfinite/out-of-range samples.
    InvalidSamples,
    /// Captured float content was invalid; its prefix has already been consumed.
    InvalidCapturedSamples {
        frames_transferred: usize,
    },
    /// Returned native dimensions, masks, thresholds or transfer counts were inconsistent.
    MalformedResponse,
    /// The observed native state refuses this operation.
    InvalidState {
        operation: &'static str,
        state: AudioPcmState,
    },
    /// A dispatched native command failed unexpectedly; effective changes are unknown.
    CommandIndeterminate {
        operation: &'static str,
        source: io::Error,
    },
    /// An unexpected transfer syscall failure leaves effective progress unconfirmed.
    TransferIndeterminate {
        source: io::Error,
    },
    /// Lifecycle/open syscall failed; dispatched lifecycle effects are not rolled back.
    Io {
        operation: &'static str,
        source: io::Error,
    },
    /// The checked local observation sequence or lifecycle epoch cannot advance further.
    ObservationIdentityExhausted,
}

impl fmt::Display for AudioPcmError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ConfigurationRejected { operation, source }
            | Self::Io { operation, source }
            | Self::CommandIndeterminate { operation, source } => {
                write!(formatter, "{operation}: {source}")
            }
            Self::MappingCommitIndeterminate {
                frames_staged,
                source,
                ..
            } => write!(
                formatter,
                "PCM mapped commit of {frames_staged} staged frames uncertain: {source}"
            ),
            Self::TransferIndeterminate { source } => {
                write!(formatter, "PCM transfer progress uncertain: {source}")
            }
            Self::CapabilityQueryRejected { source } => {
                write!(formatter, "refine PCM capabilities: {source}")
            }
            other => write!(formatter, "native PCM error: {other:?}"),
        }
    }
}

impl Error for AudioPcmError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ConfigurationRejected { source, .. }
            | Self::Io { source, .. }
            | Self::CommandIndeterminate { source, .. }
            | Self::TransferIndeterminate { source }
            | Self::MappingCommitIndeterminate { source, .. }
            | Self::CapabilityQueryRejected { source } => Some(source),
            _ => None,
        }
    }
}

impl From<AudioPcmDelayUnavailable> for AudioPcmTimestampUnavailable {
    fn from(reason: AudioPcmDelayUnavailable) -> Self {
        match reason {
            AudioPcmDelayUnavailable::Xrun => Self::Xrun,
            AudioPcmDelayUnavailable::Suspended => Self::Suspended,
            AudioPcmDelayUnavailable::InvalidState => Self::InvalidState,
            AudioPcmDelayUnavailable::WouldBlock => Self::WouldBlock,
            AudioPcmDelayUnavailable::Interrupted => Self::Interrupted,
            AudioPcmDelayUnavailable::Unsupported => Self::Unsupported,
            AudioPcmDelayUnavailable::Disconnected => Self::Disconnected,
        }
    }
}

/// Failure of admission, PCM state qualification or the control write and readback.
#[derive(Debug)]
pub enum AudioPcmChannelMapWriteError {
    /// Requested positions do not match the descriptor's accepted channel count.
    ChannelCount { accepted: usize, requested: usize },
    /// The prewrite PCM status read failed or was not Prepared.
    Pcm(AudioPcmError),
    /// Control qualification, write or readback failed.
    Control(AudioDeviceError),
}

impl From<AudioDeviceError> for AudioPcmChannelMapWriteError {
    fn from(source: AudioDeviceError) -> Self {
        Self::Control(source)
    }
}

impl fmt::Display for AudioPcmChannelMapWriteError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pcm(source) => write!(formatter, "PCM channel-map state: {source}"),
            Self::Control(source) => write!(formatter, "PCM channel-map control: {source}"),
            other => write!(formatter, "PCM channel-map admission: {other:?}"),
        }
    }
}

impl Error for AudioPcmChannelMapWriteError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Pcm(source) => Some(source),
            Self::Control(source) => Some(source),
            _ => None,
        }
    }
}

/// One ALSA PCM character node at the Linux x86-64 LP64 ABI of /usr/include/sound/asound.h
/// (Linux v6.12 sound/core/pcm_native.c), driven by open_node instead of a /dev/snd file.
pub trait AudioPcmCharacterNode: Send {
    /// One ioctl: command is the _IOC request number, record the exact native-endian kernel bytes
    /// (empty for _IO, a 4-byte 0/1 int for PAUSE). Errors carry the raw errno.
    fn ioctl(&mut self, command: u32, record: &mut [u8]) -> io::Result<()>;

    /// WRITEI of frames whole interleaved frames; returns frames accepted (at most frames) or the
    /// kernel errno: EAGAIN, EINTR, EPIPE xrun, ESTRPIPE suspend, ENODEV removal.
    fn write_interleaved(&mut self, samples: &[u8], frames: usize) -> io::Result<usize>;

    /// READI into at most frames interleaved frames; only the returned prefix is published.
    fn read_interleaved(&mut self, samples: &mut [u8], frames: usize) -> io::Result<usize>;

    /// WRITEN with one plane per configured channel, each exactly frames samples long.
    fn write_planar(&mut self, planes: &[&[u8]], frames: usize) -> io::Result<usize>;

    /// READN into at most frames samples per plane; only the returned prefix is published.
    fn read_planar(&mut self, planes: &mut [&mut [u8]], frames: usize) -> io::Result<usize>;

    /// Descriptor polled as the native node: POLLOUT (playback) or POLLIN (capture) when ready,
    /// POLLERR or POLLHUP so the next transfer reports its xrun, suspend or removal errno.
    fn readiness(&self) -> BorrowedFd<'_>;
}

/// One explicitly opened native descriptor before hardware configuration.
/// Import and construction of endpoint/request values do not open devices.
pub struct AudioPcmDevice {
    inner: linux_uapi::PcmHandle,
}

impl AudioPcmDevice {
    /// Opens one nonblocking native node and verifies identity; playback opens read/write, capture
    /// read-only. The kernel assigns the subdevice; no discovery, fallback or configuration.
    pub fn open(endpoint: AudioPcmEndpoint) -> Result<Self, AudioPcmError> {
        Ok(Self {
            inner: linux_uapi::PcmHandle::open(endpoint)?,
        })
    }

    /// Opens a caller node with the same platform, PVERSION and INFO identity checks as open.
    /// Mapping (MmapInterleaved) is refused as UnsupportedMapping; mapped rings may come later.
    pub fn open_node(
        endpoint: AudioPcmEndpoint,
        node: Box<dyn AudioPcmCharacterNode>,
    ) -> Result<Self, AudioPcmError> {
        Ok(Self {
            inner: linux_uapi::PcmHandle::open_node(endpoint, node)?,
        })
    }

    /// Owned-descriptor identity via fstat, with the node path label; NotCharacterDevice when
    /// the device was opened from a caller node, which has no filesystem identity.
    pub fn node_metadata(
        &self,
    ) -> Result<crate::audio_inventory::AudioNodeMetadata, AudioPcmError> {
        self.inner.node_metadata()
    }

    pub fn info(&self) -> &AudioPcmInfo {
        self.inner.info()
    }

    pub fn protocol(&self) -> AudioPcmProtocol {
        self.inner.protocol()
    }

    /// One HW_REFINE on this open device; no configuration, retry or default selection, endpoint
    /// must match. Native rules may block, so callers own scheduling; ranges can hold holes.
    pub fn refine_capabilities(
        &mut self,
        request: AudioPcmRefineRequest,
    ) -> Result<AudioPcmCapabilities, AudioPcmError> {
        self.inner.refine_capabilities(request)
    }

    /// Consumes the descriptor to select exact interleaved params; failure closes it. Success
    /// leaves the stream unprepared with automatic start disabled and no plug layer.
    pub fn configure(self, request: AudioPcmRequest) -> Result<AudioPcmStream, AudioPcmError> {
        self.configure_with(request, AudioPcmAccess::RwInterleaved, None)
    }

    /// Opts into one monotonic clock mode at initial configuration (protocol 2.0.18+).
    pub fn configure_with_timestamps(
        self,
        request: AudioPcmRequest,
        clock: AudioPcmTimestampClock,
    ) -> Result<AudioPcmStream, AudioPcmError> {
        self.configure_with(request, AudioPcmAccess::RwInterleaved, Some(clock))
    }

    /// Exact native access; MmapInterleaved owns mapping and staging.
    pub fn configure_with_access(
        self,
        request: AudioPcmRequest,
        access: AudioPcmAccess,
    ) -> Result<AudioPcmStream, AudioPcmError> {
        self.configure_with(request, access, None)
    }

    pub fn configure_with_access_and_timestamps(
        self,
        request: AudioPcmRequest,
        access: AudioPcmAccess,
        clock: AudioPcmTimestampClock,
    ) -> Result<AudioPcmStream, AudioPcmError> {
        self.configure_with(request, access, Some(clock))
    }

    fn configure_with(
        self,
        request: AudioPcmRequest,
        access: AudioPcmAccess,
        clock: Option<AudioPcmTimestampClock>,
    ) -> Result<AudioPcmStream, AudioPcmError> {
        let (inner, config) = self.inner.configure(request, access, clock)?;
        Ok(AudioPcmStream {
            inner,
            config,
            counters: observation::ObservationCounters::new(),
        })
    }
}

fn valid_float(sample: &f32) -> bool {
    sample.is_finite() && (-1.0..=1.0).contains(sample)
}

/// Exclusive descriptor ownership after configuration; no cloned descriptors or raw FDs.
/// Mapped streams never export pointers; drop releases via close, without drain or deadline.
pub struct AudioPcmStream {
    inner: linux_uapi::PcmHandle,
    config: AudioPcmAcceptedConfig,
    counters: observation::ObservationCounters,
}

impl AudioPcmStream {
    /// Worker-only blocking readiness wait on this descriptor and a borrowed interrupt reader;
    /// no buffer, start or recovery operation. It can block indefinitely on external readiness.
    #[cfg(all(
        target_os = "linux",
        target_arch = "x86_64",
        target_pointer_width = "64"
    ))]
    pub(crate) fn wait_readiness(
        &mut self,
        wake: &std::os::unix::net::UnixStream,
    ) -> Result<AudioPcmReadiness, AudioPcmError> {
        self.inner.wait_readiness(wake)
    }

    pub fn config(&self) -> &AudioPcmAcceptedConfig {
        &self.config
    }

    /// Latest acknowledged SW_PARAMS record; None after a failed dispatched update.
    pub fn software_parameters(&self) -> Option<AudioPcmSoftwareParameters> {
        self.inner.software_parameters()
    }

    /// Owned-descriptor identity via fstat, with the node path label; NotCharacterDevice for a
    /// stream configured from a caller node.
    pub fn node_metadata(
        &self,
    ) -> Result<crate::audio_inventory::AudioNodeMetadata, AudioPcmError> {
        self.inner.node_metadata()
    }

    pub fn info(&self) -> &AudioPcmInfo {
        self.inner.info()
    }

    pub fn protocol(&self) -> AudioPcmProtocol {
        self.inner.protocol()
    }

    /// Inspects constraint-space bounds via one HW_REFINE without replacing this setup.
    pub fn refine_capabilities(
        &mut self,
        request: AudioPcmRefineRequest,
    ) -> Result<AudioPcmCapabilities, AudioPcmError> {
        self.inner.refine_capabilities(request)
    }

    /// Explicitly prepare/reset native buffer state, including xrun recovery.
    /// Previously buffered samples may be discarded; no automatic recovery occurs.
    pub fn prepare(&mut self) -> Result<(), AudioPcmError> {
        self.counters.advance_epoch()?;
        self.inner.prepare()
    }

    /// Explicitly start capture, or playback after caller-selected prefill.
    pub fn start(&mut self) -> Result<(), AudioPcmError> {
        self.counters.advance_epoch()?;
        self.inner.start()
    }

    /// Explicitly stop and discard native queued data, retaining configuration.
    pub fn drop_stream(&mut self) -> Result<(), AudioPcmError> {
        self.counters.advance_epoch()?;
        self.inner.drop_stream()
    }

    /// Resets native pointers in Running/Prepared/Paused/Suspended; RESET may discard samples.
    pub fn reset_position(&mut self) -> Result<(), AudioPcmError> {
        self.counters.advance_epoch()?;
        self.inner.reset_position()
    }

    /// Withdraws queued playback or discards unread capture frames, returning the frames moved.
    pub fn move_application_pointer(
        &mut self,
        kind: AudioPcmPointerMoveKind,
        frames: usize,
    ) -> Result<usize, AudioPcmError> {
        self.counters.advance_epoch()?;
        self.inner.move_application_pointer(kind, frames)
    }

    /// Replaces bounded software thresholds; timestamp/period/silence policy stay as configured.
    /// Running updates can stop/xrun the stream.
    pub fn set_software_thresholds(
        &mut self,
        request: AudioPcmSoftwareThresholds,
    ) -> Result<(), AudioPcmError> {
        self.counters.advance_epoch()?;
        self.inner.set_software_thresholds(&self.config, request)
    }

    /// Reads one native status record; it clears peak/overrange counters. Protocol 2.0.11+.
    pub fn status(&mut self) -> Result<AudioPcmStatus, AudioPcmError> {
        self.inner.status()
    }

    /// Queries one accepted channel's CHANNEL_INFO record without mapping it.
    pub fn channel_layout(
        &mut self,
        channel: u32,
    ) -> Result<AudioPcmChannelLayoutRecord, AudioPcmError> {
        self.inner.channel_layout(channel)
    }

    /// Reads application/hardware pointers without writing them or clearing counters.
    pub fn query_pointers(
        &mut self,
        query: AudioPcmPointerQuery,
    ) -> Result<AudioPcmPointerSnapshot, AudioPcmError> {
        self.inner.query_pointers(query)
    }

    /// One native DELAY call; it may refresh the hardware pointer.
    pub fn delay(&mut self) -> Result<AudioPcmDelayOutcome, AudioPcmError> {
        self.counters.next_sequence()?;
        self.inner.delay()
    }

    /// One STATUS_EXT snapshot under the preconfigured clock; disabled mode makes no native call.
    pub fn status_ext(
        &mut self,
        request: AudioPcmTimestampRequest,
    ) -> Result<AudioPcmTimestampOutcome, AudioPcmError> {
        self.counters.next_sequence()?;
        self.inner.status_ext(request)
    }

    /// Drains only Running/Draining streams in nonblocking mode; other states return their
    /// observed outcome. At most one command; no retry.
    pub fn drain_nonblocking(&mut self) -> Result<AudioPcmDrainOutcome, AudioPcmError> {
        self.counters.advance_epoch()?;
        self.inner.drain_nonblocking()
    }

    /// Resumes suspension when advertised, possibly restoring Running without extra start.
    pub fn resume(&mut self) -> Result<AudioPcmResumeOutcome, AudioPcmError> {
        self.counters.advance_epoch()?;
        self.inner.resume()
    }

    /// Hardware pause/release, dispatched only for Running/Paused on capable hardware.
    pub fn pause(&mut self, paused: bool) -> Result<AudioPcmPauseOutcome, AudioPcmError> {
        self.counters.advance_epoch()?;
        self.inner.pause(paused)
    }

    /// Exact scope of this stream's observations; the owner is never reused.
    pub fn observation_scope(&self) -> AudioPcmObservationScope {
        AudioPcmObservationScope {
            owner: self.counters.owner(),
            endpoint: self.info().endpoint,
            subdevice: self.info().subdevice,
            clock: self.inner.timestamp_clock(),
        }
    }

    /// Current local lifecycle-attempt epoch; every prepare, start, drop, reset, pointer move,
    /// threshold update, drain, resume, pause and channel-map write attempt advances it first.
    pub fn lifecycle_epoch(&self) -> u64 {
        self.counters.epoch()
    }

    fn next_identity(&mut self) -> Result<AudioPcmObservationIdentity, AudioPcmError> {
        let sequence = self.counters.next_sequence()?;
        Ok(AudioPcmObservationIdentity {
            scope: self.observation_scope(),
            sequence,
            lifecycle_epoch: self.counters.epoch(),
        })
    }

    /// Nominal rate for conversions: the reported rational rate, else the accepted rate over one.
    pub fn nominal_rate(&self) -> AudioPcmNominalRate {
        match self.config.rate_ratio {
            Some(ratio) => AudioPcmNominalRate {
                numerator: ratio.numerator,
                denominator: ratio.denominator,
            },
            None => AudioPcmNominalRate {
                numerator: self.config.rate,
                denominator: 1,
            },
        }
    }

    /// One explicit DELAY call bracketed by host instants; Err only when the checked sequence is
    /// exhausted, every native result stays inside the observation.
    pub fn observe_delay(&mut self) -> Result<AudioPcmDelayObservation, AudioPcmError> {
        let identity = self.next_identity()?;
        let before = Instant::now();
        let result = self.inner.delay();
        let after = Instant::now();
        Ok(AudioPcmDelayObservation {
            identity,
            host: AudioPcmHostWindow { before, after },
            rate: self.nominal_rate(),
            result,
        })
    }

    /// One STATUS_EXT query on the DELAY sequence; host is None when no native call is made.
    pub fn observe_status_ext(
        &mut self,
        request: AudioPcmTimestampRequest,
    ) -> Result<AudioPcmTimestampObservation, AudioPcmError> {
        let identity = self.next_identity()?;
        let dispatched = self.inner.timestamps_dispatch();
        let before = Instant::now();
        let result = self.inner.status_ext(request);
        let after = Instant::now();
        Ok(AudioPcmTimestampObservation {
            identity,
            host: dispatched.then_some(AudioPcmHostWindow { before, after }),
            result,
        })
    }

    /// One SYNC_PTR query retaining the literal copyback or errno beside its qualification.
    pub fn observe_pointers(&mut self, query: AudioPcmPointerQuery) -> AudioPcmPointerObservation {
        self.inner.observe_pointers(query)
    }

    /// One CHANNEL_INFO query retaining the literal record or errno beside its qualification.
    pub fn observe_channel_layout(&mut self, channel: u32) -> AudioPcmChannelLayoutObservation {
        self.inner.observe_channel_layout(channel)
    }

    /// STATUS, RESET only for Running/Prepared/Paused/Suspended, then one follow-up STATUS. The
    /// epoch advances even when the attempt is refused; Err only for epoch exhaustion.
    pub fn reset_position_report(&mut self) -> Result<AudioPcmResetReport, AudioPcmError> {
        let epoch = self.counters.advance_epoch()?;
        Ok(self.inner.reset_report(epoch))
    }

    /// Pure validation, STATUS, one REWIND/FORWARD and a follow-up STATUS, with the raw scalar.
    pub fn move_application_pointer_report(
        &mut self,
        kind: AudioPcmPointerMoveKind,
        frames: usize,
    ) -> Result<AudioPcmPointerMoveReport, AudioPcmError> {
        let epoch = self.counters.advance_epoch()?;
        Ok(self.inner.move_pointer_report(epoch, kind, frames))
    }

    /// pause() with bounded observations: at most two STATUS calls and one PAUSE.
    pub fn pause_report(&mut self, paused: bool) -> Result<AudioPcmPauseReport, AudioPcmError> {
        let epoch = self.counters.advance_epoch()?;
        Ok(self.inner.pause_report(epoch, paused))
    }

    /// Writes the native channel map of this Prepared PCM through its paired control descriptor
    /// and returns the readback; remaining slots become UNKNOWN. Use a worker.
    pub fn set_channel_map(
        &mut self,
        control: &mut AudioControlDevice,
        id: &AudioControlId,
        control_subdevice: u32,
        positions: &[AudioChannelMapPosition],
    ) -> Result<AudioControlCurrentChannelMap, AudioPcmChannelMapWriteError> {
        self.counters
            .advance_epoch()
            .map_err(AudioPcmChannelMapWriteError::Pcm)?;
        if positions.len() != self.config.channels || positions.is_empty() {
            return Err(AudioPcmChannelMapWriteError::ChannelCount {
                accepted: self.config.channels,
                requested: positions.len(),
            });
        }
        let association = AudioControlPcmAssociation::from_pcm_info(self.info(), control_subdevice);
        control.write_pcm_channel_map(id, association, positions, || {
            let state = self
                .status()
                .map_err(AudioPcmChannelMapWriteError::Pcm)?
                .state;
            if state != AudioPcmState::Prepared {
                return Err(AudioPcmChannelMapWriteError::Pcm(
                    AudioPcmError::InvalidState {
                        operation: "write PCM channel map",
                        state,
                    },
                ));
            }
            Ok(())
        })
    }

    /// set_channel_map as one owned history report (epoch first, readback even after a failed
    /// write); Err only for epoch exhaustion.
    pub fn set_channel_map_report(
        &mut self,
        control: &mut AudioControlDevice,
        id: &AudioControlId,
        control_subdevice: u32,
        positions: &[AudioChannelMapPosition],
    ) -> Result<AudioPcmChannelMapWriteReport, AudioPcmError> {
        let lifecycle_epoch = self.counters.advance_epoch()?;
        let mut report = AudioPcmChannelMapWriteReport {
            lifecycle_epoch,
            before: None,
            prewrite_status: None,
            attempted: false,
            acknowledged: false,
            after: None,
            primary_error: None,
            secondary_error: None,
        };
        if positions.len() != self.config.channels || positions.is_empty() {
            report.primary_error = Some(AudioPcmChannelMapWriteError::ChannelCount {
                accepted: self.config.channels,
                requested: positions.len(),
            });
            return Ok(report);
        }
        let association = AudioControlPcmAssociation::from_pcm_info(self.info(), control_subdevice);
        let mut prewrite = None;
        let history = control.write_pcm_channel_map_history(id, association, positions, || {
            let status = self.status().map_err(AudioPcmChannelMapWriteError::Pcm)?;
            prewrite = Some(status);
            if status.state != AudioPcmState::Prepared {
                return Err(AudioPcmChannelMapWriteError::Pcm(
                    AudioPcmError::InvalidState {
                        operation: "write PCM channel map",
                        state: status.state,
                    },
                ));
            }
            Ok(())
        });
        report.before = history.before;
        report.prewrite_status = prewrite;
        report.attempted = history.attempted;
        report.acknowledged = history.acknowledged;
        report.after = history.after;
        report.primary_error = history.primary;
        report.secondary_error = history.secondary;
        Ok(report)
    }

    fn check_captured_floats(
        &self,
        outcome: AudioPcmTransfer,
        samples: &[f32],
        stride: usize,
    ) -> Result<AudioPcmTransfer, AudioPcmError> {
        if let AudioPcmTransfer::Frames { frames, .. } = outcome {
            if samples[..frames * stride]
                .iter()
                .any(|sample| !valid_float(sample))
            {
                return Err(AudioPcmError::InvalidCapturedSamples {
                    frames_transferred: frames,
                });
            }
        }
        Ok(outcome)
    }

    /// Validates all input first, then submits one whole-frame FLOAT_LE write; a partial result
    /// commits only its confirmed prefix. No allocation, locks, retry or implicit conversion.
    pub fn write_f32(&mut self, samples: &[f32]) -> Result<AudioPcmTransfer, AudioPcmError> {
        if !samples.iter().all(valid_float) {
            return Err(AudioPcmError::InvalidSamples);
        }
        self.inner.write(samples, AudioPcmFormat::FloatLe)
    }

    pub fn write_i16(&mut self, samples: &[i16]) -> Result<AudioPcmTransfer, AudioPcmError> {
        self.inner.write(samples, AudioPcmFormat::Signed16Le)
    }

    pub fn write_i32(&mut self, samples: &[i32]) -> Result<AudioPcmTransfer, AudioPcmError> {
        self.inner.write(samples, AudioPcmFormat::Signed32Le)
    }

    /// Raw S24_LE: three low bytes in four-byte containers, passed unchanged.
    pub fn write_s24_le(&mut self, samples: &[i32]) -> Result<AudioPcmTransfer, AudioPcmError> {
        self.inner.write(samples, AudioPcmFormat::Signed24Le)
    }

    /// Literal least-significant-byte-first packed samples interleaved by channel.
    pub fn write_s24_3le(
        &mut self,
        samples: &[[u8; AUDIO_PCM_PACKED24_SAMPLE_BYTES]],
    ) -> Result<AudioPcmTransfer, AudioPcmError> {
        self.inner.write(samples, AudioPcmFormat::Signed24PackedLe)
    }

    /// Whole-frame FLOAT_LE read; only the reported prefix is usable, and invalid captured
    /// floats report the consumed frame count.
    pub fn read_f32(&mut self, output: &mut [f32]) -> Result<AudioPcmTransfer, AudioPcmError> {
        let outcome = self.inner.read(output, AudioPcmFormat::FloatLe)?;
        self.check_captured_floats(outcome, output, self.config.channels)
    }

    pub fn read_i16(&mut self, output: &mut [i16]) -> Result<AudioPcmTransfer, AudioPcmError> {
        self.inner.read(output, AudioPcmFormat::Signed16Le)
    }

    pub fn read_i32(&mut self, output: &mut [i32]) -> Result<AudioPcmTransfer, AudioPcmError> {
        self.inner.read(output, AudioPcmFormat::Signed32Le)
    }

    pub fn read_s24_le(&mut self, output: &mut [i32]) -> Result<AudioPcmTransfer, AudioPcmError> {
        self.inner.read(output, AudioPcmFormat::Signed24Le)
    }

    pub fn read_s24_3le(
        &mut self,
        output: &mut [[u8; AUDIO_PCM_PACKED24_SAMPLE_BYTES]],
    ) -> Result<AudioPcmTransfer, AudioPcmError> {
        self.inner.read(output, AudioPcmFormat::Signed24PackedLe)
    }

    /// Non-interleaved transfer: one equal-sized plane per channel in slot order, at most
    /// MAX_PCM_FRAMES samples each; no conversion or retry.
    pub fn write_f32_planar(
        &mut self,
        planes: &[&[f32]],
    ) -> Result<AudioPcmTransfer, AudioPcmError> {
        if !planes.iter().all(|plane| plane.iter().all(valid_float)) {
            return Err(AudioPcmError::InvalidSamples);
        }
        self.inner.write_planar(planes, AudioPcmFormat::FloatLe)
    }

    pub fn write_i16_planar(
        &mut self,
        planes: &[&[i16]],
    ) -> Result<AudioPcmTransfer, AudioPcmError> {
        self.inner.write_planar(planes, AudioPcmFormat::Signed16Le)
    }

    pub fn write_i32_planar(
        &mut self,
        planes: &[&[i32]],
    ) -> Result<AudioPcmTransfer, AudioPcmError> {
        self.inner.write_planar(planes, AudioPcmFormat::Signed32Le)
    }

    pub fn write_s24_le_planar(
        &mut self,
        planes: &[&[i32]],
    ) -> Result<AudioPcmTransfer, AudioPcmError> {
        self.inner.write_planar(planes, AudioPcmFormat::Signed24Le)
    }

    pub fn write_s24_3le_planar(
        &mut self,
        planes: &[&[[u8; AUDIO_PCM_PACKED24_SAMPLE_BYTES]]],
    ) -> Result<AudioPcmTransfer, AudioPcmError> {
        self.inner
            .write_planar(planes, AudioPcmFormat::Signed24PackedLe)
    }

    pub fn read_f32_planar(
        &mut self,
        planes: &mut [&mut [f32]],
    ) -> Result<AudioPcmTransfer, AudioPcmError> {
        let outcome = self.inner.read_planar(planes, AudioPcmFormat::FloatLe)?;
        for plane in planes.iter() {
            self.check_captured_floats(outcome, plane, 1)?;
        }
        Ok(outcome)
    }

    pub fn read_i16_planar(
        &mut self,
        planes: &mut [&mut [i16]],
    ) -> Result<AudioPcmTransfer, AudioPcmError> {
        self.inner.read_planar(planes, AudioPcmFormat::Signed16Le)
    }

    pub fn read_i32_planar(
        &mut self,
        planes: &mut [&mut [i32]],
    ) -> Result<AudioPcmTransfer, AudioPcmError> {
        self.inner.read_planar(planes, AudioPcmFormat::Signed32Le)
    }

    pub fn read_s24_le_planar(
        &mut self,
        planes: &mut [&mut [i32]],
    ) -> Result<AudioPcmTransfer, AudioPcmError> {
        self.inner.read_planar(planes, AudioPcmFormat::Signed24Le)
    }

    pub fn read_s24_3le_planar(
        &mut self,
        planes: &mut [&mut [[u8; AUDIO_PCM_PACKED24_SAMPLE_BYTES]]],
    ) -> Result<AudioPcmTransfer, AudioPcmError> {
        self.inner
            .read_planar(planes, AudioPcmFormat::Signed24PackedLe)
    }
}
