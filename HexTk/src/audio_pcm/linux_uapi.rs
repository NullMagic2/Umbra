//! Module: hex_toolkit::audio_pcm::linux_uapi
//! Purpose: Isolate independently written Linux x86-64 LP64 PCM ABI, ioctls and readiness.
//! Created: 2026-10-05
//! Architecture: Private Linux x86-64 LP64 ioctl/poll boundary with owned File handles
//! and initialized repr(C) records; borrowed sample slices outlive synchronous calls.
//! Protocol reference: https://github.com/torvalds/linux/blob/v6.12/sound/core/pcm_native.c
#![allow(unsafe_code)]
use super::observation::{
    AudioPcmChannelLayoutObservation, AudioPcmCommandReport, AudioPcmHostWindow,
    AudioPcmNativeCall, AudioPcmPauseReport, AudioPcmPointerMoveReport, AudioPcmPointerObservation,
    AudioPcmPointerRecord, AudioPcmResetReport,
};
use super::{
    AUDIO_PCM_NATIVE_MASK_WORDS, AUDIO_PCM_POINTER_UNION_WORDS, AUDIO_PCM_SOFTWARE_RESERVED_BYTES,
    AUDIO_PCM_SUBFORMAT_STANDARD, AudioPcmAcceptedConfig, AudioPcmAccess, AudioPcmCapabilities,
    AudioPcmChannelLayoutRecord, AudioPcmCharacterNode, AudioPcmDelayOutcome,
    AudioPcmDelayUnavailable, AudioPcmDirection, AudioPcmDrainOutcome, AudioPcmEndpoint,
    AudioPcmError, AudioPcmFormat, AudioPcmHardwareParameters, AudioPcmInfo,
    AudioPcmNativeInterval, AudioPcmNativeMask, AudioPcmPauseOutcome, AudioPcmPointerMoveKind,
    AudioPcmPointerQuery, AudioPcmPointerSnapshot, AudioPcmProtocol, AudioPcmRateRatio,
    AudioPcmRawTimestamp, AudioPcmReadiness, AudioPcmRealtimeTimestamp, AudioPcmRefineRequest,
    AudioPcmRequest, AudioPcmResumeOutcome, AudioPcmSoftwareParameters, AudioPcmSoftwareThresholds,
    AudioPcmState, AudioPcmStatus, AudioPcmTimestampClock, AudioPcmTimestampOutcome,
    AudioPcmTimestampRequest, AudioPcmTimestampSnapshot, AudioPcmTimestampUnavailable,
    AudioPcmTransfer, HARDWARE_INTERVAL_PARAMETERS, HARDWARE_MASK_PARAMETERS,
    MAX_AUDIO_PCM_CARD_INDEX, MAX_AUDIO_PCM_DEVICE_INDEX, NANOSECONDS_PER_SECOND,
    validate_channel_layout,
};
use crate::audio::MAX_PCM_FRAMES;
use crate::audio_stream::MAX_PCM_STREAM_CHANNELS;
use std::ffi::{c_int, c_ulong, c_void};
use std::fs::{File, OpenOptions};
use std::io;
#[cfg(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
))]
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
#[cfg(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
))]
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::path::PathBuf;
use std::time::Instant;
const DEVICE_DIRECTORY: &str = "/dev/snd";
const OPEN_NONBLOCK: i32 = 0o4000;
const OPEN_NOFOLLOW: i32 = 0o400000;
const PCM_STREAM_PLAYBACK: i32 = 0;
const PCM_STREAM_CAPTURE: i32 = 1;
const PCM_HARDWARE_NO_RESAMPLE: u32 = 1;
const PCM_PROTOCOL_MAJOR: u16 = 2;
const PCM_PROTOCOL_MINOR: u8 = 0;
const PROTOCOL_PATCH_BITS: u32 = 8;
const PROTOCOL_MAJOR_SHIFT: u32 = PROTOCOL_PATCH_BITS * 2;
const PROTOCOL_BYTE_MASK: u32 = 0xff;
const PCM_USER_PROTOCOL: u32 = (2 << PROTOCOL_MAJOR_SHIFT) | 18;
const MIN_STATUS_PROTOCOL_PATCH: u8 = 11;
const MIN_TIMESTAMP_PROTOCOL_PATCH: u8 = 18;
const MIN_POINTER_PROTOCOL_PATCH: u8 = MIN_STATUS_PROTOCOL_PATCH;
const POINTER_HARDWARE_SYNC: u32 = 1;
const POINTER_READ_APPLICATION: u32 = 2;
const POINTER_READ_AVAILABILITY_MINIMUM: u32 = 4;
const POINTER_STATE_WORD: usize = 0;
const POINTER_HARDWARE_WORD: usize = 1;
const POINTER_REFERENCE_SECONDS_WORD: usize = 2;
const POINTER_REFERENCE_NANOSECONDS_WORD: usize = 3;
const POINTER_SUSPENDED_STATE_WORD: usize = 4;
const POINTER_AUDIO_SECONDS_WORD: usize = 5;
const POINTER_AUDIO_NANOSECONDS_WORD: usize = 6;
const POINTER_APPLICATION_WORD: usize = 0;
const POINTER_AVAILABILITY_MINIMUM_WORD: usize = 1;
const POINTER_HEADER_BYTES: usize = 2 * std::mem::size_of::<u32>();
const POINTER_UNION_BYTES: usize = AUDIO_PCM_POINTER_UNION_WORDS * std::mem::size_of::<u64>();
const POINTER_RECORD_BYTES: usize = POINTER_HEADER_BYTES + 2 * POINTER_UNION_BYTES;
const CHANNEL_LAYOUT_OFFSET_POSITION: usize = 2 * std::mem::size_of::<u32>();
const CHANNEL_LAYOUT_FIRST_POSITION: usize =
    CHANNEL_LAYOUT_OFFSET_POSITION + std::mem::size_of::<i64>();
const CHANNEL_LAYOUT_STEP_POSITION: usize =
    CHANNEL_LAYOUT_FIRST_POSITION + std::mem::size_of::<u32>();
const CHANNEL_LAYOUT_RECORD_BYTES: usize =
    CHANNEL_LAYOUT_STEP_POSITION + std::mem::size_of::<u32>();
const TIMESTAMP_DISABLED: i32 = 0;
const TIMESTAMP_ENABLED: i32 = 1;
const PCM_INFO_MMAP: u32 = 0x00000001;
const PCM_INFO_MMAP_VALID: u32 = 0x00000002;
const MAP_SHARED: c_int = 1;
const PROTECTION_READ: c_int = 1;
const PROTECTION_WRITE: c_int = 2;
const PCM_MAPPING_DATA_OFFSET: i64 = 0;
const MAP_FAILED_ADDRESS: usize = usize::MAX;
const PCM_INFO_RESUME: u32 = 0x00040000;
const PCM_INFO_PAUSE: u32 = 0x00080000;
const PCM_STATE_OPEN: i32 = 0;
const PCM_STATE_SETUP: i32 = 1;
const PCM_STATE_PREPARED: i32 = 2;
const PCM_STATE_RUNNING: i32 = 3;
const PCM_STATE_XRUN: i32 = 4;
const PCM_STATE_DRAINING: i32 = 5;
const PCM_STATE_PAUSED: i32 = 6;
const PCM_STATE_SUSPENDED: i32 = 7;
const PCM_STATE_DISCONNECTED: i32 = 8;
const STATUS_RESERVED_BYTES: usize = 20;
const PCM_ID_BYTES: usize = 64;
const PCM_NAME_BYTES: usize = 80;
const PCM_SUBDEVICE_NAME_BYTES: usize = 32;
const PCM_SYNC_BYTES: usize = super::HARDWARE_SYNCHRONIZATION_BYTES;
const PCM_INFO_RESERVED_BYTES: usize = 64;
const PCM_HARDWARE_RESERVED_BYTES: usize = 48;
const HARDWARE_MASK_WORDS: usize = AUDIO_PCM_NATIVE_MASK_WORDS;
const HARDWARE_MASK_COUNT: usize = HARDWARE_MASK_PARAMETERS;
const HARDWARE_RESERVED_MASKS: usize = 5;
const HARDWARE_INTERVAL_FIRST: usize = super::HARDWARE_INTERVAL_FIRST;
const HARDWARE_INTERVAL_COUNT: usize = HARDWARE_INTERVAL_PARAMETERS;
const HARDWARE_RESERVED_INTERVALS: usize = 9;
const PARAM_ACCESS: usize = super::AudioPcmMaskParameter::Access as usize;
const PARAM_FORMAT: usize = super::AudioPcmMaskParameter::Format as usize;
const PARAM_SUBFORMAT: usize = super::AudioPcmMaskParameter::Subformat as usize;
const PARAM_SAMPLE_BITS: usize = super::AudioPcmIntervalParameter::SampleBits as usize;
const PARAM_FRAME_BITS: usize = super::AudioPcmIntervalParameter::FrameBits as usize;
const PARAM_CHANNELS: usize = super::AudioPcmIntervalParameter::Channels as usize;
const PARAM_RATE: usize = super::AudioPcmIntervalParameter::Rate as usize;
const PARAM_PERIOD_SIZE: usize = super::AudioPcmIntervalParameter::PeriodSize as usize;
const PARAM_PERIOD_BYTES: usize = super::AudioPcmIntervalParameter::PeriodBytes as usize;
const PARAM_PERIODS: usize = super::AudioPcmIntervalParameter::Periods as usize;
const PARAM_BUFFER_SIZE: usize = super::AudioPcmIntervalParameter::BufferSize as usize;
const PARAM_BUFFER_BYTES: usize = super::AudioPcmIntervalParameter::BufferBytes as usize;
const INTERVAL_OPEN_MIN: u32 = super::AUDIO_PCM_INTERVAL_OPEN_MINIMUM;
const INTERVAL_OPEN_MAX: u32 = super::AUDIO_PCM_INTERVAL_OPEN_MAXIMUM;
const INTERVAL_INTEGER: u32 = super::AUDIO_PCM_INTERVAL_INTEGER;
const INTERVAL_EMPTY: u32 = super::AUDIO_PCM_INTERVAL_EMPTY;
const INTERVAL_KNOWN_FLAGS: u32 = super::KNOWN_INTERVAL_FLAGS;
const REQUESTED_PARAMETER_BITS: u32 = ((1 << HARDWARE_MASK_COUNT) - 1)
    | (((1 << HARDWARE_INTERVAL_COUNT) - 1) << HARDWARE_INTERVAL_FIRST);
const IOC_NUMBER_BITS: u32 = 8;
const IOC_TYPE_BITS: u32 = 8;
const IOC_SIZE_BITS: u32 = 14;
const IOC_TYPE_SHIFT: u32 = IOC_NUMBER_BITS;
const IOC_SIZE_SHIFT: u32 = IOC_TYPE_SHIFT + IOC_TYPE_BITS;
const IOC_DIRECTION_SHIFT: u32 = IOC_SIZE_SHIFT + IOC_SIZE_BITS;
const IOC_READ: u32 = 2;
const IOC_WRITE: u32 = 1;
const IOC_PCM_TYPE: u8 = b'A';
const OP_PROTOCOL: u8 = 0x00;
const OP_INFO: u8 = 0x01;
const OP_HW_REFINE: u8 = 0x10;
const OP_HW_PARAMS: u8 = 0x11;
const OP_SW_PARAMS: u8 = 0x13;
const OP_STATUS: u8 = 0x20;
const OP_DELAY: u8 = 0x21;
const OP_SYNC_PTR: u8 = 0x23;
const OP_STATUS_EXT: u8 = 0x24;
const OP_CHANNEL_INFO: u8 = 0x32;
const OP_PREPARE: u8 = 0x40;
const OP_RESET: u8 = 0x41;
const OP_START: u8 = 0x42;
const OP_DROP: u8 = 0x43;
const OP_DRAIN: u8 = 0x44;
const OP_PAUSE: u8 = 0x45;
const OP_REWIND: u8 = 0x46;
const OP_RESUME: u8 = 0x47;
const OP_FORWARD: u8 = 0x49;
const OP_WRITE_INTERLEAVED: u8 = 0x50;
const OP_READ_INTERLEAVED: u8 = 0x51;
const OP_WRITE_PLANAR: u8 = 0x52;
const OP_READ_PLANAR: u8 = 0x53;
const ERRNO_INTERRUPTED: i32 = 4;
const ERRNO_NO_DEVICE_ADDRESS: i32 = 6;
const ERRNO_WOULD_BLOCK: i32 = 11;
const ERRNO_NO_DEVICE: i32 = 19;
const ERRNO_NO_IOCTL: i32 = 25;
const ERRNO_BROKEN_PIPE: i32 = 32;
const ERRNO_NOT_IMPLEMENTED: i32 = 38;
const ERRNO_BAD_STATE: i32 = 77;
const ERRNO_STREAM_SUSPENDED: i32 = 86;
const ERRNO_NOT_SUPPORTED: i32 = 95;
const POLL_INPUT: i16 = 0x001;
const POLL_OUTPUT: i16 = 0x004;
const POLL_ERROR: i16 = 0x008;
const POLL_HANGUP: i16 = 0x010;
const POLL_INVALID: i16 = 0x020;
const POLL_READINESS_DESCRIPTORS: usize = 2;
const POLL_INDEFINITE_TIMEOUT: c_int = -1;

/// Linux x86-64 sys/poll.h: int fd, short events, short returned events.
#[repr(C)]
struct RawPollDescriptor {
    descriptor: c_int,
    events: i16,
    returned_events: i16,
}

/// Kernel records made only of integer fields with no implicit padding and no pointers, so every
/// byte is initialized and any byte pattern a caller node writes back is a valid value.
pub(crate) unsafe trait KernelRecord: Sized {
    fn record_bytes(&mut self) -> &mut [u8] {
        // SAFETY: the implementor contract makes all size_of bytes initialized and every bit
        // pattern valid; the exclusive borrow covers exactly this record's storage.
        unsafe {
            std::slice::from_raw_parts_mut(
                (self as *mut Self).cast::<u8>(),
                std::mem::size_of::<Self>(),
            )
        }
    }
}

/// Contiguous record array bytes; arrays of padding-free records add no padding.
pub(crate) fn kernel_records_bytes<T: KernelRecord>(records: &mut [T]) -> &mut [u8] {
    // SAFETY: as record_bytes, over the slice's len times size_of initialized element bytes.
    unsafe {
        std::slice::from_raw_parts_mut(
            records.as_mut_ptr().cast::<u8>(),
            std::mem::size_of_val(records),
        )
    }
}

/// Size of one record field, named through a field projection; used by declare_kernel_record.
pub(crate) const fn kernel_field_bytes<R, F>(_field: fn(&R) -> &F) -> usize {
    std::mem::size_of::<F>()
}

// Lists every field of an integer-only record; the size check refuses implicit padding.
macro_rules! declare_kernel_record {
    ($record:ty { $($field:ident),+ $(,)? }) => {
        // SAFETY: the listed fields are integers or integer arrays and fill the whole record.
        unsafe impl $crate::audio_pcm::KernelRecord for $record {}
        const _: () = assert!(
            std::mem::size_of::<$record>()
                == 0 $(+ $crate::audio_pcm::kernel_field_bytes(|record: &$record| &record.$field))+
        );
    };
}
pub(crate) use declare_kernel_record;

// SAFETY: primitive integers have no padding and accept every bit pattern.
unsafe impl KernelRecord for i32 {}

// SAFETY: primitive integers have no padding and accept every bit pattern.
unsafe impl KernelRecord for i64 {}

// SAFETY: primitive integers have no padding and accept every bit pattern.
unsafe impl KernelRecord for u64 {}

declare_kernel_record!(RawMask { bits });
declare_kernel_record!(RawInterval {
    minimum,
    maximum,
    flags
});
declare_kernel_record!(RawHardwareParams {
    flags,
    masks,
    reserved_masks,
    intervals,
    reserved_intervals,
    requested_mask,
    changed_mask,
    info,
    significant_bits,
    rate_numerator,
    rate_denominator,
    fifo_frames,
    synchronization,
    reserved,
});
declare_kernel_record!(RawSoftwareParams {
    timestamp_mode,
    period_step,
    sleep_minimum,
    alignment_padding,
    avail_minimum,
    transfer_alignment,
    start_threshold,
    stop_threshold,
    silence_threshold,
    silence_size,
    boundary,
    protocol,
    timestamp_type,
    reserved,
});
declare_kernel_record!(RawInfo {
    device,
    subdevice,
    stream,
    card,
    id,
    name,
    subdevice_name,
    device_class,
    device_subclass,
    subdevices_total,
    subdevices_available,
    synchronization_padding,
    reserved,
});
declare_kernel_record!(RawTimespec {
    seconds,
    nanoseconds
});
declare_kernel_record!(RawChannelLayout {
    channel,
    alignment_padding,
    offset,
    first,
    step,
});
declare_kernel_record!(RawPointerQuery {
    flags,
    header_padding,
    status,
    control,
});
declare_kernel_record!(RawStatus {
    state,
    timespec_alignment_padding,
    trigger_timestamp,
    reference_timestamp,
    application_pointer,
    hardware_pointer,
    delay,
    available,
    peak_available,
    adc_overrange,
    suspended_state,
    audio_timestamp_data,
    audio_timestamp,
    driver_timestamp,
    audio_timestamp_accuracy,
    reserved,
});

/// Fixed-width sample representations that node transfers stage byte for byte in native order.
pub(super) trait PcmSample: Copy {
    fn encode(self, target: &mut [u8]);

    fn decode(source: &[u8]) -> Self;
}

macro_rules! numeric_pcm_sample {
    ($($sample:ty),+) => {$(
        impl PcmSample for $sample {
            fn encode(self, target: &mut [u8]) {
                target.copy_from_slice(&self.to_ne_bytes());
            }

            fn decode(source: &[u8]) -> Self {
                let mut bytes = [0; std::mem::size_of::<$sample>()];
                bytes.copy_from_slice(source);
                Self::from_ne_bytes(bytes)
            }
        }
    )+};
}

numeric_pcm_sample!(f32, i16, i32);

impl PcmSample for [u8; super::AUDIO_PCM_PACKED24_SAMPLE_BYTES] {
    fn encode(self, target: &mut [u8]) {
        target.copy_from_slice(&self);
    }

    fn decode(source: &[u8]) -> Self {
        let mut bytes = [0; super::AUDIO_PCM_PACKED24_SAMPLE_BYTES];
        bytes.copy_from_slice(source);
        bytes
    }
}

// Each staged slot holds exactly one sample of size_of bytes; slots never straddle samples.
fn encode_samples<T: PcmSample>(target: &mut [u8], samples: &[T]) {
    for (slot, sample) in target
        .chunks_exact_mut(std::mem::size_of::<T>())
        .zip(samples)
    {
        sample.encode(slot);
    }
}

fn decode_samples<T: PcmSample>(source: &[u8], samples: &mut [T]) {
    for (sample, slot) in samples
        .iter_mut()
        .zip(source.chunks_exact(std::mem::size_of::<T>()))
    {
        *sample = T::decode(slot);
    }
}

/// Reusable node staging: grows once to the largest transfer and is zeroed before each use.
fn staging_bytes(staging: &mut Vec<u8>, bytes: usize) -> &mut [u8] {
    if staging.len() < bytes {
        staging.resize(bytes, 0);
    }
    let prefix = &mut staging[..bytes];
    prefix.fill(0);
    prefix
}

/// Owned PCM descriptor: a native /dev/snd file, or a caller node plus its sample staging.
enum PcmDescriptor {
    Native(File),
    Node {
        node: Box<dyn AudioPcmCharacterNode>,
        staging: Vec<u8>,
    },
}

#[derive(Clone, Copy)]
#[repr(C)]
struct RawMask {
    bits: [u32; HARDWARE_MASK_WORDS],
}

impl RawMask {
    const EMPTY: Self = Self {
        bits: [0; HARDWARE_MASK_WORDS],
    };

    fn single(value: u32) -> Self {
        let mut result = Self::EMPTY;
        result.bits[value as usize / u32::BITS as usize] = 1 << (value % u32::BITS);
        result
    }

    fn matches(&self, value: u32) -> bool {
        self.bits == Self::single(value).bits
    }
}

#[derive(Clone, Copy)]
#[repr(C)]
struct RawInterval {
    minimum: u32,
    maximum: u32,
    flags: u32,
}

impl RawInterval {
    const EMPTY: Self = Self {
        minimum: 0,
        maximum: 0,
        flags: 0,
    };
    const ANY: Self = Self {
        minimum: 0,
        maximum: u32::MAX,
        flags: 0,
    };

    fn exact(value: u32) -> Self {
        Self {
            minimum: value,
            maximum: value,
            flags: INTERVAL_INTEGER,
        }
    }

    fn value(&self) -> Result<u32, AudioPcmError> {
        if self.minimum != self.maximum
            || self.flags & (INTERVAL_OPEN_MIN | INTERVAL_OPEN_MAX | INTERVAL_EMPTY) != 0
            || self.flags & !INTERVAL_KNOWN_FLAGS != 0
        {
            return Err(AudioPcmError::MalformedResponse);
        }
        Ok(self.minimum)
    }
}

#[repr(C)]
struct RawHardwareParams {
    flags: u32,
    masks: [RawMask; HARDWARE_MASK_COUNT],
    reserved_masks: [RawMask; HARDWARE_RESERVED_MASKS],
    intervals: [RawInterval; HARDWARE_INTERVAL_COUNT],
    reserved_intervals: [RawInterval; HARDWARE_RESERVED_INTERVALS],
    requested_mask: u32,
    changed_mask: u32,
    info: u32,
    significant_bits: u32,
    rate_numerator: u32,
    rate_denominator: u32,
    fifo_frames: u64,
    synchronization: [u8; PCM_SYNC_BYTES],
    reserved: [u8; PCM_HARDWARE_RESERVED_BYTES],
}

impl RawHardwareParams {
    fn for_refinement(request: &AudioPcmRefineRequest) -> Self {
        Self {
            flags: if request.avoid_resampling {
                PCM_HARDWARE_NO_RESAMPLE
            } else {
                0
            },
            masks: request.parameters.masks.map(|mask| RawMask {
                bits: *mask.words(),
            }),
            reserved_masks: [RawMask::EMPTY; HARDWARE_RESERVED_MASKS],
            intervals: request.parameters.intervals.map(|interval| RawInterval {
                minimum: interval.minimum(),
                maximum: interval.maximum(),
                flags: interval.flags(),
            }),
            reserved_intervals: [RawInterval::EMPTY; HARDWARE_RESERVED_INTERVALS],
            requested_mask: REQUESTED_PARAMETER_BITS,
            changed_mask: 0,
            info: 0,
            significant_bits: 0,
            rate_numerator: 0,
            rate_denominator: 0,
            fifo_frames: 0,
            synchronization: [0; PCM_SYNC_BYTES],
            reserved: [0; PCM_HARDWARE_RESERVED_BYTES],
        }
    }

    fn capability_snapshot(
        &self,
        request: AudioPcmRefineRequest,
        subdevice: u32,
        protocol: AudioPcmProtocol,
    ) -> Result<AudioPcmCapabilities, AudioPcmError> {
        let parameters = AudioPcmHardwareParameters {
            masks: self
                .masks
                .map(|mask| AudioPcmNativeMask::from_words(mask.bits)),
            intervals: self.intervals.map(|interval| {
                AudioPcmNativeInterval::from_raw(interval.minimum, interval.maximum, interval.flags)
            }),
        };
        for (returned, original) in parameters.masks.iter().zip(&request.parameters.masks) {
            if returned.is_empty()
                || returned
                    .words()
                    .iter()
                    .zip(original.words())
                    .any(|(returned, original)| *returned & !*original != 0)
            {
                return Err(AudioPcmError::MalformedResponse);
            }
        }
        for (returned, original) in parameters
            .intervals
            .iter()
            .zip(&request.parameters.intervals)
        {
            // Unknown response flags are kept; known bounds must be nonempty and consistent,
            // and only understood flags permit the open-boundary/integer subset checks.
            AudioPcmNativeInterval::from_raw(
                returned.minimum(),
                returned.maximum(),
                returned.flags() & INTERVAL_KNOWN_FLAGS,
            )
            .validate_input()
            .map_err(|_| AudioPcmError::MalformedResponse)?;
            if returned.minimum() < original.minimum()
                || returned.maximum() > original.maximum()
                || (returned.unknown_flags() == 0
                    && ((original.open_minimum()
                        && returned.minimum() == original.minimum()
                        && !returned.open_minimum())
                        || (original.open_maximum()
                            && returned.maximum() == original.maximum()
                            && !returned.open_maximum())
                        || (original.integer() && !returned.integer())))
            {
                return Err(AudioPcmError::MalformedResponse);
            }
        }
        Ok(AudioPcmCapabilities {
            request,
            subdevice,
            protocol,
            parameters,
            hardware_flags: self.flags,
            requested_parameter_mask: self.requested_mask,
            changed_parameter_mask: self.changed_mask,
            info_flags: self.info,
            significant_bits: self.significant_bits,
            rate_numerator: self.rate_numerator,
            rate_denominator: self.rate_denominator,
            fifo_size_native_units: self.fifo_frames,
            synchronization_id: self.synchronization,
        })
    }

    fn exact(request: &AudioPcmRequest, access: AudioPcmAccess) -> Self {
        let mut result = Self {
            flags: PCM_HARDWARE_NO_RESAMPLE,
            masks: [RawMask::EMPTY; HARDWARE_MASK_COUNT],
            reserved_masks: [RawMask::EMPTY; HARDWARE_RESERVED_MASKS],
            intervals: [RawInterval::ANY; HARDWARE_INTERVAL_COUNT],
            reserved_intervals: [RawInterval::EMPTY; HARDWARE_RESERVED_INTERVALS],
            requested_mask: REQUESTED_PARAMETER_BITS,
            changed_mask: 0,
            info: 0,
            significant_bits: 0,
            rate_numerator: 0,
            rate_denominator: 0,
            fifo_frames: 0,
            synchronization: [0; PCM_SYNC_BYTES],
            reserved: [0; PCM_HARDWARE_RESERVED_BYTES],
        };
        result.masks[PARAM_ACCESS] = RawMask::single(access.native_identity());
        result.masks[PARAM_FORMAT] = RawMask::single(request.format.native_identity());
        result.masks[PARAM_SUBFORMAT] = RawMask::single(AUDIO_PCM_SUBFORMAT_STANDARD);
        let frame_bytes = request.format.sample_bytes() * request.positions.len();
        for (parameter, value) in [
            (
                PARAM_SAMPLE_BITS,
                request.format.sample_bytes() * u8::BITS as usize,
            ),
            (PARAM_FRAME_BITS, frame_bytes * u8::BITS as usize),
            (PARAM_CHANNELS, request.positions.len()),
            (PARAM_RATE, request.rate as usize),
            (PARAM_PERIOD_SIZE, request.period_frames),
            (PARAM_PERIOD_BYTES, request.period_frames * frame_bytes),
            (PARAM_PERIODS, request.buffer_frames / request.period_frames),
            (PARAM_BUFFER_SIZE, request.buffer_frames),
            (PARAM_BUFFER_BYTES, request.buffer_frames * frame_bytes),
        ] {
            // The validated parent limits every product to at most 2 MiB,
            // fitting the UAPI's unsigned 32-bit interval representation.
            result.intervals[parameter - HARDWARE_INTERVAL_FIRST] =
                RawInterval::exact(value as u32);
        }
        result
    }

    fn value(&self, parameter: usize) -> Result<usize, AudioPcmError> {
        self.intervals[parameter - HARDWARE_INTERVAL_FIRST]
            .value()
            .map(|value| value as usize)
    }

    fn check_exact(
        &self,
        request: &AudioPcmRequest,
        access: AudioPcmAccess,
    ) -> Result<(), AudioPcmError> {
        let expected = Self::exact(request, access);
        if !self.masks[PARAM_ACCESS].matches(access.native_identity())
            || !self.masks[PARAM_FORMAT].matches(request.format.native_identity())
            || !self.masks[PARAM_SUBFORMAT].matches(AUDIO_PCM_SUBFORMAT_STANDARD)
        {
            return Err(AudioPcmError::MalformedResponse);
        }
        for parameter in [
            PARAM_SAMPLE_BITS,
            PARAM_FRAME_BITS,
            PARAM_CHANNELS,
            PARAM_RATE,
            PARAM_PERIOD_SIZE,
            PARAM_PERIOD_BYTES,
            PARAM_PERIODS,
            PARAM_BUFFER_SIZE,
            PARAM_BUFFER_BYTES,
        ] {
            if self.value(parameter)? != expected.value(parameter)? {
                return Err(AudioPcmError::MalformedResponse);
            }
        }
        Ok(())
    }
}

#[repr(C)]
struct RawSoftwareParams {
    timestamp_mode: i32,
    period_step: u32,
    sleep_minimum: u32,
    alignment_padding: u32,
    avail_minimum: u64,
    transfer_alignment: u64,
    start_threshold: u64,
    stop_threshold: u64,
    silence_threshold: u64,
    silence_size: u64,
    boundary: u64,
    protocol: u32,
    timestamp_type: u32,
    reserved: [u8; AUDIO_PCM_SOFTWARE_RESERVED_BYTES],
}

impl RawSoftwareParams {
    fn manual_start(request: &AudioPcmRequest, clock: Option<AudioPcmTimestampClock>) -> Self {
        Self::from_dimensions(request.buffer_frames, request.period_frames, clock)
    }

    fn from_dimensions(
        buffer_frames: usize,
        period_frames: usize,
        clock: Option<AudioPcmTimestampClock>,
    ) -> Self {
        // The native signed-long pointer limit is Linux x86-64; the ALSA boundary is a
        // power-of-two multiple of buffer within the positive domain (at most 63 iterations).
        let buffer = buffer_frames as u64;
        let pointer_limit = i64::MAX as u64 - buffer;
        let mut boundary = buffer;
        while boundary <= pointer_limit / 2 {
            boundary *= 2;
        }
        Self {
            timestamp_mode: if clock.is_some() {
                TIMESTAMP_ENABLED
            } else {
                TIMESTAMP_DISABLED
            },
            period_step: 1,
            sleep_minimum: 0,
            alignment_padding: 0,
            avail_minimum: period_frames as u64,
            transfer_alignment: 1,
            start_threshold: boundary,
            stop_threshold: buffer,
            silence_threshold: 0,
            silence_size: 0,
            boundary,
            protocol: PCM_USER_PROTOCOL,
            timestamp_type: clock.map(|clock| clock as u32).unwrap_or(0),
            reserved: [0; AUDIO_PCM_SOFTWARE_RESERVED_BYTES],
        }
    }

    fn with_thresholds(
        config: &AudioPcmAcceptedConfig,
        request: AudioPcmSoftwareThresholds,
    ) -> Self {
        let mut params = Self::from_dimensions(
            config.buffer_frames,
            config.period_frames,
            config.timestamp_clock,
        );
        params.boundary = config.pointer_boundary_frames;
        params.avail_minimum = request.avail_min_frames as u64;
        params.start_threshold = request.start_threshold.frames(params.boundary);
        params.stop_threshold = request.stop_threshold.frames(params.boundary);
        params
    }

    fn snapshot(&self) -> AudioPcmSoftwareParameters {
        AudioPcmSoftwareParameters {
            timestamp_mode: self.timestamp_mode,
            period_step: self.period_step,
            sleep_minimum: self.sleep_minimum,
            alignment_padding: self.alignment_padding,
            avail_min_frames: self.avail_minimum,
            transfer_alignment_frames: self.transfer_alignment,
            start_threshold_frames: self.start_threshold,
            stop_threshold_frames: self.stop_threshold,
            silence_threshold_frames: self.silence_threshold,
            silence_size_frames: self.silence_size,
            pointer_boundary_frames: self.boundary,
            protocol: self.protocol,
            timestamp_type: self.timestamp_type,
            reserved: self.reserved,
        }
    }

    fn check(
        &self,
        request: &AudioPcmRequest,
        clock: Option<AudioPcmTimestampClock>,
    ) -> Result<(), AudioPcmError> {
        let mode = if clock.is_some() {
            TIMESTAMP_ENABLED
        } else {
            TIMESTAMP_DISABLED
        };
        if self.timestamp_mode != mode
            || self.timestamp_type != clock.map(|clock| clock as u32).unwrap_or(0)
            || self.period_step != 1
            || self.avail_minimum != request.period_frames as u64
            || self.stop_threshold != request.buffer_frames as u64
            || self.silence_threshold != 0
            || self.silence_size != 0
            || self.boundary <= MAX_PCM_FRAMES as u64
            || self.boundary % request.buffer_frames as u64 != 0
            || self.start_threshold != self.boundary
        {
            return Err(AudioPcmError::MalformedResponse);
        }
        Ok(())
    }
}

#[repr(C)]
struct RawInfo {
    device: u32,
    subdevice: u32,
    stream: i32,
    card: i32,
    id: [u8; PCM_ID_BYTES],
    name: [u8; PCM_NAME_BYTES],
    subdevice_name: [u8; PCM_SUBDEVICE_NAME_BYTES],
    device_class: i32,
    device_subclass: i32,
    subdevices_total: u32,
    subdevices_available: u32,
    synchronization_padding: [u8; PCM_SYNC_BYTES],
    reserved: [u8; PCM_INFO_RESERVED_BYTES],
}

impl RawInfo {
    fn empty() -> Self {
        Self {
            device: 0,
            subdevice: 0,
            stream: 0,
            card: 0,
            id: [0; PCM_ID_BYTES],
            name: [0; PCM_NAME_BYTES],
            subdevice_name: [0; PCM_SUBDEVICE_NAME_BYTES],
            device_class: 0,
            device_subclass: 0,
            subdevices_total: 0,
            subdevices_available: 0,
            synchronization_padding: [0; PCM_SYNC_BYTES],
            reserved: [0; PCM_INFO_RESERVED_BYTES],
        }
    }
}

#[repr(C)]
struct RawTransfer {
    result: i64,
    buffer: *mut c_void,
    frames: u64,
}

#[repr(C)]
struct RawPlanarTransfer {
    result: i64,
    buffers: *mut *mut c_void,
    frames: u64,
}

#[derive(Clone, Copy)]
#[repr(C)]
struct RawTimespec {
    seconds: i64,
    nanoseconds: i64,
}

impl RawTimespec {
    const EMPTY: Self = Self {
        seconds: 0,
        nanoseconds: 0,
    };

    fn raw(self) -> AudioPcmRawTimestamp {
        AudioPcmRawTimestamp {
            seconds: self.seconds,
            nanoseconds: self.nanoseconds,
        }
    }

    fn trigger(&self) -> Result<Option<AudioPcmRealtimeTimestamp>, AudioPcmError> {
        if self.nanoseconds < 0 || self.nanoseconds >= NANOSECONDS_PER_SECOND {
            return Err(AudioPcmError::MalformedResponse);
        }
        if self.seconds == 0 && self.nanoseconds == 0 {
            return Ok(None);
        }
        Ok(Some(AudioPcmRealtimeTimestamp {
            seconds: self.seconds,
            nanoseconds: self.nanoseconds as u32,
        }))
    }
}

// CHANNEL_INFO has an LP64 signed long offset after an explicitly initialized
// alignment word; no pointer-bearing layout or compat representation is exposed.
#[repr(C)]
struct RawChannelLayout {
    channel: u32,
    alignment_padding: u32,
    offset: i64,
    first: u32,
    step: u32,
}

impl RawChannelLayout {
    fn empty(channel: u32) -> Self {
        Self {
            channel,
            alignment_padding: 0,
            offset: 0,
            first: 0,
            step: 0,
        }
    }

    fn record(&self) -> AudioPcmChannelLayoutRecord {
        AudioPcmChannelLayoutRecord {
            channel: self.channel,
            alignment_padding: self.alignment_padding,
            offset_bytes: self.offset,
            first_sample_bits: self.first,
            step_bits: self.step,
        }
    }
}

// Linux v3.10/v6.12 LP64 SYNC_PTR: one padded flags header and two 64-byte unions. Explicit
// integer words initialize every byte, no unsafe reinterpretation or compat requests.
#[repr(C)]
struct RawPointerQuery {
    flags: u32,
    header_padding: u32,
    status: [u64; AUDIO_PCM_POINTER_UNION_WORDS],
    control: [u64; AUDIO_PCM_POINTER_UNION_WORDS],
}

impl RawPointerQuery {
    fn empty(query: AudioPcmPointerQuery) -> Self {
        let refresh = match query {
            AudioPcmPointerQuery::Cached => 0,
            AudioPcmPointerQuery::RefreshHardware => POINTER_HARDWARE_SYNC,
        };
        Self {
            flags: POINTER_READ_APPLICATION | POINTER_READ_AVAILABILITY_MINIMUM | refresh,
            header_padding: 0,
            status: [0; AUDIO_PCM_POINTER_UNION_WORDS],
            control: [0; AUDIO_PCM_POINTER_UNION_WORDS],
        }
    }

    fn record(&self) -> AudioPcmPointerRecord {
        AudioPcmPointerRecord {
            flags: self.flags,
            header_padding: self.header_padding,
            status: self.status,
            control: self.control,
        }
    }

    fn snapshot(
        &self,
        expected_flags: u32,
        boundary: u64,
    ) -> Result<AudioPcmPointerSnapshot, AudioPcmError> {
        let hardware = self.status[POINTER_HARDWARE_WORD];
        let application = self.control[POINTER_APPLICATION_WORD];
        if self.flags != expected_flags || hardware >= boundary || application >= boundary {
            return Err(AudioPcmError::MalformedResponse);
        }
        let state = native_state(self.status[POINTER_STATE_WORD] as u32 as i32);
        Ok(AudioPcmPointerSnapshot {
            state,
            hardware_pointer_frames: hardware,
            application_pointer_frames: application,
            avail_min_frames: self.control[POINTER_AVAILABILITY_MINIMUM_WORD],
            pointer_boundary_frames: boundary,
            reference_timestamp: AudioPcmRawTimestamp {
                seconds: self.status[POINTER_REFERENCE_SECONDS_WORD] as i64,
                nanoseconds: self.status[POINTER_REFERENCE_NANOSECONDS_WORD] as i64,
            },
            audio_timestamp: AudioPcmRawTimestamp {
                seconds: self.status[POINTER_AUDIO_SECONDS_WORD] as i64,
                nanoseconds: self.status[POINTER_AUDIO_NANOSECONDS_WORD] as i64,
            },
            suspended_from: if state == AudioPcmState::Suspended {
                Some(native_state(
                    self.status[POINTER_SUSPENDED_STATE_WORD] as u32 as i32,
                ))
            } else {
                None
            },
        })
    }
}

#[repr(C)]
struct RawStatus {
    state: i32,
    timespec_alignment_padding: u32,
    trigger_timestamp: RawTimespec,
    reference_timestamp: RawTimespec,
    application_pointer: u64,
    hardware_pointer: u64,
    delay: i64,
    available: u64,
    peak_available: u64,
    adc_overrange: u64,
    suspended_state: i32,
    audio_timestamp_data: u32,
    audio_timestamp: RawTimespec,
    driver_timestamp: RawTimespec,
    audio_timestamp_accuracy: u32,
    reserved: [u8; STATUS_RESERVED_BYTES],
}

impl RawStatus {
    fn empty() -> Self {
        Self {
            state: 0,
            timespec_alignment_padding: 0,
            trigger_timestamp: RawTimespec::EMPTY,
            reference_timestamp: RawTimespec::EMPTY,
            application_pointer: 0,
            hardware_pointer: 0,
            delay: 0,
            available: 0,
            peak_available: 0,
            adc_overrange: 0,
            suspended_state: 0,
            audio_timestamp_data: 0,
            audio_timestamp: RawTimespec::EMPTY,
            driver_timestamp: RawTimespec::EMPTY,
            audio_timestamp_accuracy: 0,
            reserved: [0; STATUS_RESERVED_BYTES],
        }
    }
}
#[cfg(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
))]
const _: () = {
    assert!(std::mem::size_of::<RawMask>() == 32);
    assert!(std::mem::size_of::<RawPollDescriptor>() == 8);
    assert!(std::mem::offset_of!(RawPollDescriptor, events) == 4);
    assert!(std::mem::offset_of!(RawPollDescriptor, returned_events) == 6);
    assert!(std::mem::size_of::<RawInterval>() == 12);
    assert!(std::mem::size_of::<RawHardwareParams>() == 608);
    assert!(std::mem::size_of::<RawSoftwareParams>() == 136);
    assert!(std::mem::size_of::<RawInfo>() == 288);
    assert!(std::mem::size_of::<RawTransfer>() == 24);
    assert!(std::mem::size_of::<RawPlanarTransfer>() == 24);
    assert!(std::mem::offset_of!(RawPlanarTransfer, buffers) == 8);
    assert!(std::mem::offset_of!(RawPlanarTransfer, frames) == 16);
    assert!(std::mem::size_of::<RawTimespec>() == 16);
    assert!(std::mem::size_of::<RawStatus>() == 152);
    assert!(std::mem::size_of::<RawChannelLayout>() == CHANNEL_LAYOUT_RECORD_BYTES);
    assert!(std::mem::align_of::<RawChannelLayout>() == std::mem::align_of::<i64>());
    assert!(std::mem::offset_of!(RawChannelLayout, offset) == CHANNEL_LAYOUT_OFFSET_POSITION);
    assert!(std::mem::offset_of!(RawChannelLayout, first) == CHANNEL_LAYOUT_FIRST_POSITION);
    assert!(std::mem::offset_of!(RawChannelLayout, step) == CHANNEL_LAYOUT_STEP_POSITION);
    assert!(std::mem::size_of::<RawPointerQuery>() == POINTER_RECORD_BYTES);
    assert!(std::mem::align_of::<RawPointerQuery>() == std::mem::align_of::<u64>());
    assert!(std::mem::offset_of!(RawPointerQuery, status) == POINTER_HEADER_BYTES);
    assert!(
        std::mem::offset_of!(RawPointerQuery, control)
            == POINTER_HEADER_BYTES + POINTER_UNION_BYTES
    );
    assert!(std::mem::offset_of!(RawStatus, trigger_timestamp) == 8);
    assert!(std::mem::offset_of!(RawStatus, reference_timestamp) == 24);
    assert!(std::mem::offset_of!(RawStatus, application_pointer) == 40);
    assert!(std::mem::offset_of!(RawStatus, suspended_state) == 88);
    assert!(std::mem::offset_of!(RawStatus, audio_timestamp) == 96);
    assert!(std::mem::offset_of!(RawStatus, driver_timestamp) == 112);
    assert!(std::mem::offset_of!(RawStatus, audio_timestamp_accuracy) == 128);
    assert!(std::mem::offset_of!(RawStatus, reserved) == 132);
};
#[cfg(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
))]
unsafe extern "C" {
    fn ioctl(descriptor: c_int, command: c_ulong, ...) -> c_int;

    fn poll(descriptors: *mut RawPollDescriptor, count: c_ulong, timeout: c_int) -> c_int;

    fn mmap(
        address: *mut c_void,
        length: usize,
        protection: c_int,
        flags: c_int,
        descriptor: c_int,
        offset: i64,
    ) -> *mut c_void;

    fn munmap(address: *mut c_void, length: usize) -> c_int;
}

fn ioctl_code(direction: u32, operation: u8, size: usize) -> c_ulong {
    ((direction as c_ulong) << IOC_DIRECTION_SHIFT)
        | ((size as c_ulong) << IOC_SIZE_SHIFT)
        | ((IOC_PCM_TYPE as c_ulong) << IOC_TYPE_SHIFT)
        | operation as c_ulong
}

fn native_ioctl(file: &File, command: c_ulong, argument: *mut c_void) -> io::Result<()> {
    #[cfg(all(
        target_os = "linux",
        target_arch = "x86_64",
        target_pointer_width = "64"
    ))]
    {
        // SAFETY: argument is an exclusive initialized repr(C) record sized by command, null (_IO)
        // or PAUSE's scalar; it and the owned descriptor outlive this synchronous syscall.
        let result = unsafe { ioctl(file.as_raw_fd(), command, argument) };
        if result < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
    #[cfg(not(all(
        target_os = "linux",
        target_arch = "x86_64",
        target_pointer_width = "64"
    )))]
    {
        let _ = (file, command, argument);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Linux x86-64 LP64 PCM ABI required",
        ))
    }
}

fn native_record<T>(file: &File, direction: u32, operation: u8, record: &mut T) -> io::Result<()> {
    native_ioctl(
        file,
        ioctl_code(direction, operation, std::mem::size_of::<T>()),
        (record as *mut T).cast::<c_void>(),
    )
}

// Every ALSA PCM request number fits the 32-bit _IOC encoding (2+14+8+8 bits).
fn node_command(direction: u32, operation: u8, size: usize) -> u32 {
    ioctl_code(direction, operation, size) as u32
}

fn kernel_record<T: KernelRecord>(
    descriptor: &mut PcmDescriptor,
    direction: u32,
    operation: u8,
    record: &mut T,
) -> io::Result<()> {
    match descriptor {
        PcmDescriptor::Native(file) => native_record(file, direction, operation, record),
        PcmDescriptor::Node { node, .. } => node.ioctl(
            node_command(direction, operation, std::mem::size_of::<T>()),
            record.record_bytes(),
        ),
    }
}

fn kernel_command(descriptor: &mut PcmDescriptor, operation: u8) -> io::Result<()> {
    match descriptor {
        PcmDescriptor::Native(file) => {
            native_ioctl(file, ioctl_code(0, operation, 0), std::ptr::null_mut())
        }
        PcmDescriptor::Node { node, .. } => node.ioctl(node_command(0, operation, 0), &mut []),
    }
}

// PAUSE takes a scalar unsigned long, not a pointer, despite _IOW; only 0/1 is passed.
// A node receives that scalar as the 4-byte native-endian int the command size encodes.
fn kernel_pause(descriptor: &mut PcmDescriptor, paused: bool) -> io::Result<()> {
    match descriptor {
        PcmDescriptor::Native(file) => native_ioctl(
            file,
            ioctl_code(IOC_WRITE, OP_PAUSE, std::mem::size_of::<c_int>()),
            usize::from(paused) as *mut c_void,
        ),
        PcmDescriptor::Node { node, .. } => {
            let mut scalar = c_int::from(paused);
            node.ioctl(
                node_command(IOC_WRITE, OP_PAUSE, std::mem::size_of::<c_int>()),
                scalar.record_bytes(),
            )
        }
    }
}

fn native_direction(direction: AudioPcmDirection) -> i32 {
    match direction {
        AudioPcmDirection::Playback => PCM_STREAM_PLAYBACK,
        AudioPcmDirection::Capture => PCM_STREAM_CAPTURE,
    }
}

fn native_state(state: i32) -> AudioPcmState {
    match state {
        PCM_STATE_OPEN => AudioPcmState::Open,
        PCM_STATE_SETUP => AudioPcmState::Setup,
        PCM_STATE_PREPARED => AudioPcmState::Prepared,
        PCM_STATE_RUNNING => AudioPcmState::Running,
        PCM_STATE_XRUN => AudioPcmState::Xrun,
        PCM_STATE_DRAINING => AudioPcmState::Draining,
        PCM_STATE_PAUSED => AudioPcmState::Paused,
        PCM_STATE_SUSPENDED => AudioPcmState::Suspended,
        PCM_STATE_DISCONNECTED => AudioPcmState::Disconnected,
        other => AudioPcmState::Unknown(other),
    }
}

fn is_disconnected(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(ERRNO_NO_DEVICE) | Some(ERRNO_NO_DEVICE_ADDRESS) | Some(ERRNO_NO_IOCTL)
    )
}

fn drain_outcome(status: &AudioPcmStatus) -> Result<AudioPcmDrainOutcome, AudioPcmError> {
    match status.state {
        AudioPcmState::Setup => Ok(AudioPcmDrainOutcome::Complete),
        AudioPcmState::Draining if status.direction == AudioPcmDirection::Capture => {
            Ok(AudioPcmDrainOutcome::CaptureStopped {
                unread_frames: status.available_frames,
            })
        }
        AudioPcmState::Running | AudioPcmState::Draining => Ok(AudioPcmDrainOutcome::Pending),
        AudioPcmState::Xrun => Ok(AudioPcmDrainOutcome::Xrun),
        AudioPcmState::Suspended => Ok(AudioPcmDrainOutcome::Suspended),
        AudioPcmState::Disconnected => Ok(AudioPcmDrainOutcome::Disconnected),
        state => Err(AudioPcmError::InvalidState {
            operation: "observe PCM drain",
            state,
        }),
    }
}

fn owned_text(bytes: &[u8]) -> String {
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

fn transfer_error(error: io::Error) -> Result<AudioPcmTransfer, AudioPcmError> {
    match error.raw_os_error() {
        Some(ERRNO_WOULD_BLOCK) => Ok(AudioPcmTransfer::WouldBlock),
        Some(ERRNO_INTERRUPTED) => Ok(AudioPcmTransfer::Interrupted),
        Some(ERRNO_BROKEN_PIPE) => Ok(AudioPcmTransfer::Xrun),
        Some(ERRNO_STREAM_SUSPENDED) => Ok(AudioPcmTransfer::Suspended),
        Some(ERRNO_NO_DEVICE) | Some(ERRNO_NO_DEVICE_ADDRESS) | Some(ERRNO_NO_IOCTL) => {
            Ok(AudioPcmTransfer::Disconnected)
        }
        _ => Err(AudioPcmError::TransferIndeterminate { source: error }),
    }
}

fn check_planes(
    mut lengths: impl ExactSizeIterator<Item = usize>,
    frames: usize,
    channels: usize,
) -> Result<(), AudioPcmError> {
    if channels == 0
        || channels > MAX_PCM_STREAM_CHANNELS
        || lengths.len() != channels
        || frames > MAX_PCM_FRAMES
        || lengths.any(|length| length != frames)
    {
        return Err(AudioPcmError::InvalidBuffer);
    }
    Ok(())
}

fn playback_pointers<T>(
    planes: &[&[T]],
    frames: usize,
    channels: usize,
    pointers: &mut [*mut c_void; MAX_PCM_STREAM_CHANNELS],
) -> Result<(), AudioPcmError> {
    check_planes(planes.iter().map(|plane| plane.len()), frames, channels)?;
    for (pointer, plane) in pointers.iter_mut().zip(planes) {
        *pointer = plane.as_ptr().cast::<c_void>() as *mut c_void;
    }
    Ok(())
}

fn capture_pointers<T>(
    planes: &mut [&mut [T]],
    frames: usize,
    channels: usize,
    pointers: &mut [*mut c_void; MAX_PCM_STREAM_CHANNELS],
) -> Result<(), AudioPcmError> {
    check_planes(planes.iter().map(|plane| plane.len()), frames, channels)?;
    for (pointer, plane) in pointers.iter_mut().zip(planes) {
        *pointer = plane.as_mut_ptr().cast::<c_void>();
    }
    Ok(())
}

// The DMA address never leaves this private owner; volatile byte access forms no Rust
// references into shared memory. Capture publishes only after pointer acknowledgement.
struct MappedRing {
    address: usize,
    bytes: usize,
    staging: Vec<u8>,
    invalidated: bool,
}

impl MappedRing {
    fn create(
        descriptor: &mut PcmDescriptor,
        config: &AudioPcmAcceptedConfig,
        direction: AudioPcmDirection,
    ) -> Result<Self, AudioPcmError> {
        let required = PCM_INFO_MMAP | PCM_INFO_MMAP_VALID;
        if config.hardware_info_flags & required != required
            || config.channels == 0
            || config.channels > MAX_PCM_STREAM_CHANNELS
            || config.buffer_frames == 0
            || config.buffer_frames > MAX_PCM_FRAMES
            || config.channels.checked_mul(config.format.sample_bytes()) != Some(config.frame_bytes)
            || config.buffer_frames.checked_mul(config.frame_bytes) != Some(config.buffer_bytes)
            || config.buffer_bytes > isize::MAX as usize
        {
            return Err(AudioPcmError::UnsupportedMapping);
        }
        let sample_bits = config.format.sample_bytes() * u8::BITS as usize;
        let frame_bits = config.frame_bytes * u8::BITS as usize;
        for channel in 0..config.channels {
            let mut layout = RawChannelLayout::empty(channel as u32);
            kernel_record(descriptor, IOC_READ, OP_CHANNEL_INFO, &mut layout).map_err(
                |source| AudioPcmError::ConfigurationRejected {
                    operation: "inspect mapped PCM channel geometry",
                    source,
                },
            )?;
            if layout.channel != channel as u32
                || layout.offset != PCM_MAPPING_DATA_OFFSET
                || layout.first as usize != channel * sample_bits
                || layout.step as usize != frame_bits
            {
                return Err(AudioPcmError::UnsupportedMapping);
            }
        }
        // Caller nodes have no shared DMA memory; mapping them is a possible later extension.
        let PcmDescriptor::Native(file) = descriptor else {
            return Err(AudioPcmError::UnsupportedMapping);
        };
        let staging = vec![0; config.buffer_bytes];
        #[cfg(all(
            target_os = "linux",
            target_arch = "x86_64",
            target_pointer_width = "64"
        ))]
        {
            let protection = match direction {
                AudioPcmDirection::Playback => PROTECTION_READ | PROTECTION_WRITE,
                AudioPcmDirection::Capture => PROTECTION_READ,
            };
            // SAFETY: the exclusive descriptor accepted exact mmap parameters and channels are
            // offset zero. Only buffer_bytes is accessed; no MAP_FIXED or executable pages.
            let address = unsafe {
                mmap(
                    std::ptr::null_mut(),
                    config.buffer_bytes,
                    protection,
                    MAP_SHARED,
                    file.as_raw_fd(),
                    PCM_MAPPING_DATA_OFFSET,
                )
            } as usize;
            if address == MAP_FAILED_ADDRESS {
                return Err(AudioPcmError::ConfigurationRejected {
                    operation: "map PCM DMA ring",
                    source: io::Error::last_os_error(),
                });
            }
            let ring = Self {
                address,
                bytes: config.buffer_bytes,
                staging,
                invalidated: false,
            };
            if address == 0 || address.checked_add(config.buffer_bytes).is_none() {
                return Err(AudioPcmError::UnsupportedMapping);
            }
            Ok(ring)
        }
        #[cfg(not(all(
            target_os = "linux",
            target_arch = "x86_64",
            target_pointer_width = "64"
        )))]
        {
            let _ = (file, direction, staging);
            Err(AudioPcmError::UnsupportedPlatform)
        }
    }

    fn transfer(
        &mut self,
        file: &File,
        caller: *mut c_void,
        requested: usize,
        boundary: u64,
        buffer_frames: usize,
        channels: usize,
        format: AudioPcmFormat,
        direction: AudioPcmDirection,
    ) -> Result<AudioPcmTransfer, AudioPcmError> {
        if self.invalidated {
            return Err(AudioPcmError::MappingInvalidated);
        }
        let frame_bytes = channels
            .checked_mul(format.sample_bytes())
            .ok_or(AudioPcmError::InvalidBuffer)?;
        if requested > MAX_PCM_FRAMES
            || buffer_frames == 0
            || boundary == 0
            || boundary % buffer_frames as u64 != 0
            || buffer_frames.checked_mul(frame_bytes) != Some(self.bytes)
            || self.staging.len() != self.bytes
        {
            return Err(AudioPcmError::InvalidBuffer);
        }
        let mut pointers = RawPointerQuery::empty(AudioPcmPointerQuery::RefreshHardware);
        let flags = pointers.flags;
        if let Err(error) = native_record(file, IOC_READ | IOC_WRITE, OP_SYNC_PTR, &mut pointers) {
            return transfer_error(error);
        }
        let snapshot = pointers.snapshot(flags, boundary)?;
        match snapshot.state {
            AudioPcmState::Xrun => return Ok(AudioPcmTransfer::Xrun),
            AudioPcmState::Suspended => return Ok(AudioPcmTransfer::Suspended),
            AudioPcmState::Disconnected => return Ok(AudioPcmTransfer::Disconnected),
            AudioPcmState::Prepared | AudioPcmState::Running => {}
            state => {
                return Err(AudioPcmError::InvalidState {
                    operation: "transfer mapped PCM frames",
                    state,
                });
            }
        }
        let application = snapshot.application_pointer_frames;
        let hardware = snapshot.hardware_pointer_frames;
        let queued = match direction {
            AudioPcmDirection::Playback => {
                if application >= hardware {
                    application - hardware
                } else {
                    boundary - (hardware - application)
                }
            }
            AudioPcmDirection::Capture => {
                if hardware >= application {
                    hardware - application
                } else {
                    boundary - (application - hardware)
                }
            }
        };
        if queued > buffer_frames as u64 {
            return Ok(AudioPcmTransfer::Xrun);
        }
        let available = match direction {
            AudioPcmDirection::Playback => buffer_frames - queued as usize,
            AudioPcmDirection::Capture => queued as usize,
        };
        let frames = requested.min(available);
        if frames == 0 {
            return Ok(AudioPcmTransfer::WouldBlock);
        }
        let bytes = frames
            .checked_mul(frame_bytes)
            .ok_or(AudioPcmError::InvalidBuffer)?;
        let offset = (application % buffer_frames as u64) as usize * frame_bytes;
        let first = bytes.min(self.bytes - offset);
        let second = bytes - first;
        let stage = &mut self.staging[..bytes];
        // SAFETY: transfer() gets checked typed slices; the prefix is bounded by the ring with
        // at most one wrap, inside the mapped length. Volatile access; hot-unplug may SIGBUS.
        unsafe {
            match direction {
                AudioPcmDirection::Playback => {
                    std::ptr::copy_nonoverlapping(caller.cast::<u8>(), stage.as_mut_ptr(), bytes);
                    for (index, byte) in stage[..first].iter().enumerate() {
                        std::ptr::write_volatile((self.address + offset + index) as *mut u8, *byte);
                    }
                    for (index, byte) in stage[first..].iter().enumerate() {
                        std::ptr::write_volatile((self.address + index) as *mut u8, *byte);
                    }
                }
                AudioPcmDirection::Capture => {
                    for (index, byte) in stage[..first].iter_mut().enumerate() {
                        *byte =
                            std::ptr::read_volatile((self.address + offset + index) as *const u8);
                    }
                    for (index, byte) in stage[first..first + second].iter_mut().enumerate() {
                        *byte = std::ptr::read_volatile((self.address + index) as *const u8);
                    }
                }
            }
        }
        if direction == AudioPcmDirection::Capture {
            // Capture can overrun during copy: refresh before commit and refuse a lapped range;
            // capture only read the ring, so cache sync cannot discard playback writes.
            let mut refreshed = RawPointerQuery::empty(AudioPcmPointerQuery::RefreshHardware);
            let refresh_flags = refreshed.flags;
            if let Err(error) =
                native_record(file, IOC_READ | IOC_WRITE, OP_SYNC_PTR, &mut refreshed)
            {
                return transfer_error(error);
            }
            let after = refreshed.snapshot(refresh_flags, boundary)?;
            match after.state {
                AudioPcmState::Xrun => return Ok(AudioPcmTransfer::Xrun),
                AudioPcmState::Suspended => return Ok(AudioPcmTransfer::Suspended),
                AudioPcmState::Disconnected => return Ok(AudioPcmTransfer::Disconnected),
                AudioPcmState::Prepared | AudioPcmState::Running => {}
                state => {
                    return Err(AudioPcmError::InvalidState {
                        operation: "recheck mapped capture range",
                        state,
                    });
                }
            }
            if after.application_pointer_frames != application {
                self.invalidated = true;
                return Err(AudioPcmError::MappingInvalidated);
            }
            let produced = if after.hardware_pointer_frames >= application {
                after.hardware_pointer_frames - application
            } else {
                boundary - (application - after.hardware_pointer_frames)
            };
            if produced > buffer_frames as u64 {
                return Ok(AudioPcmTransfer::Xrun);
            }
            if produced < frames as u64 {
                return Err(AudioPcmError::MalformedResponse);
            }
        }
        let next = if frames as u64 >= boundary - application {
            frames as u64 - (boundary - application)
        } else {
            application + frames as u64
        };
        // Clearing APPL writes the new pointer; AVAIL_MIN keeps the threshold. HWSYNC is
        // omitted after CPU writes so DMA sync cannot invalidate uncommitted playback bytes.
        let mut commit = RawPointerQuery::empty(AudioPcmPointerQuery::Cached);
        commit.flags = POINTER_READ_AVAILABILITY_MINIMUM;
        commit.control[POINTER_APPLICATION_WORD] = next;
        if let Err(source) = native_record(file, IOC_READ | IOC_WRITE, OP_SYNC_PTR, &mut commit) {
            self.invalidated = true;
            return Err(AudioPcmError::MappingCommitIndeterminate {
                frames_staged: frames,
                application_pointer_frames: next,
                source,
            });
        }
        let committed = commit.snapshot(POINTER_READ_AVAILABILITY_MINIMUM, boundary);
        if committed.as_ref().map_or(true, |snapshot| {
            !matches!(
                snapshot.state,
                AudioPcmState::Prepared | AudioPcmState::Running
            ) || snapshot.application_pointer_frames != next
        }) {
            self.invalidated = true;
            return Err(AudioPcmError::MappingCommitIndeterminate {
                frames_staged: frames,
                application_pointer_frames: next,
                source: io::Error::new(
                    io::ErrorKind::InvalidData,
                    "mapped PCM commit lost a usable state or pointer acknowledgement",
                ),
            });
        }
        if direction == AudioPcmDirection::Capture {
            // SAFETY: the exclusive typed capture slice stays borrowed and is disjoint from
            // staging; only acknowledged data is published.
            unsafe {
                std::ptr::copy_nonoverlapping(stage.as_ptr(), caller.cast::<u8>(), bytes);
            }
        }
        Ok(AudioPcmTransfer::Frames {
            frames,
            requested_frames: requested,
        })
    }
}

impl Drop for MappedRing {
    fn drop(&mut self) {
        #[cfg(all(
            target_os = "linux",
            target_arch = "x86_64",
            target_pointer_width = "64"
        ))]
        {
            // SAFETY: this unique owner holds exactly the address and length from mmap; no
            // references escape and the File outlives it. A munmap failure cannot be retried.
            let _ = unsafe { munmap(self.address as *mut c_void, self.bytes) };
        }
    }
}

pub(super) struct PcmHandle {
    // Fields drop in declaration order: unmap before closing the owning descriptor.
    mapped_ring: Option<MappedRing>,
    descriptor: PcmDescriptor,
    info: AudioPcmInfo,
    protocol: AudioPcmProtocol,
    transfer_format: Option<AudioPcmFormat>,
    transfer_access: Option<AudioPcmAccess>,
    transfer_channels: usize,
    transfer_boundary: u64,
    transfer_buffer_frames: usize,
    hardware_info_flags: u32,
    timestamp_clock: Option<AudioPcmTimestampClock>,
    software_parameters: Option<AudioPcmSoftwareParameters>,
}

/// Classify the native errno values shared by DELAY and STATUS_EXT.
fn unavailable_reason(error: &io::Error) -> Option<AudioPcmDelayUnavailable> {
    Some(match error.raw_os_error() {
        Some(ERRNO_BROKEN_PIPE) => AudioPcmDelayUnavailable::Xrun,
        Some(ERRNO_STREAM_SUSPENDED) => AudioPcmDelayUnavailable::Suspended,
        Some(ERRNO_BAD_STATE) => AudioPcmDelayUnavailable::InvalidState,
        Some(ERRNO_WOULD_BLOCK) => AudioPcmDelayUnavailable::WouldBlock,
        Some(ERRNO_INTERRUPTED) => AudioPcmDelayUnavailable::Interrupted,
        Some(ERRNO_NOT_IMPLEMENTED) | Some(ERRNO_NOT_SUPPORTED) | Some(ERRNO_NO_IOCTL) => {
            AudioPcmDelayUnavailable::Unsupported
        }
        _ if is_disconnected(error) => AudioPcmDelayUnavailable::Disconnected,
        _ => return None,
    })
}

// Classified PAUSE errno; None keeps an unexpected errno as an indeterminate command.
fn pause_failure(source: &io::Error) -> Option<AudioPcmPauseOutcome> {
    Some(match source.raw_os_error() {
        Some(ERRNO_WOULD_BLOCK) => AudioPcmPauseOutcome::WouldBlock,
        Some(ERRNO_INTERRUPTED) => AudioPcmPauseOutcome::Interrupted,
        Some(ERRNO_BAD_STATE) => AudioPcmPauseOutcome::StateChanged,
        Some(ERRNO_BROKEN_PIPE) => AudioPcmPauseOutcome::Xrun,
        Some(ERRNO_STREAM_SUSPENDED) => AudioPcmPauseOutcome::Suspended,
        Some(ERRNO_NOT_IMPLEMENTED) | Some(ERRNO_NOT_SUPPORTED) | Some(ERRNO_NO_IOCTL) => {
            AudioPcmPauseOutcome::Unsupported
        }
        _ if is_disconnected(source) => AudioPcmPauseOutcome::Disconnected,
        _ => return None,
    })
}

impl PcmHandle {
    #[cfg(all(
        target_os = "linux",
        target_arch = "x86_64",
        target_pointer_width = "64"
    ))]
    pub(super) fn wait_readiness(
        &mut self,
        wake: &std::os::unix::net::UnixStream,
    ) -> Result<AudioPcmReadiness, AudioPcmError> {
        let direction = match self.info.endpoint.direction {
            AudioPcmDirection::Playback => POLL_OUTPUT,
            AudioPcmDirection::Capture => POLL_INPUT,
        };
        let polled: BorrowedFd<'_> = match &self.descriptor {
            PcmDescriptor::Native(file) => file.as_fd(),
            PcmDescriptor::Node { node, .. } => node.readiness(),
        };
        let mut descriptors = [
            RawPollDescriptor {
                descriptor: polled.as_raw_fd(),
                events: direction,
                returned_events: 0,
            },
            RawPollDescriptor {
                descriptor: wake.as_raw_fd(),
                events: POLL_INPUT,
                returned_events: 0,
            },
        ];
        // SAFETY: two initialized repr(C) pollfd records live in exclusive storage for this
        // call and both descriptors stay live. No sample pointer crosses this boundary.
        let count = unsafe {
            poll(
                descriptors.as_mut_ptr(),
                POLL_READINESS_DESCRIPTORS as c_ulong,
                POLL_INDEFINITE_TIMEOUT,
            )
        };
        if count < 0 {
            let source = io::Error::last_os_error();
            if source.raw_os_error() == Some(ERRNO_INTERRUPTED) {
                return Ok(AudioPcmReadiness::Interrupted);
            }
            return Err(AudioPcmError::Io {
                operation: "poll PCM readiness",
                source,
            });
        }
        if count == 0 || count as usize > POLL_READINESS_DESCRIPTORS {
            return Err(AudioPcmError::MalformedResponse);
        }
        let wake_events = descriptors[1].returned_events;
        if wake_events & (POLL_ERROR | POLL_HANGUP | POLL_INVALID) != 0 {
            return Ok(AudioPcmReadiness::WakeClosed);
        }
        if wake_events & POLL_INPUT != 0 {
            return Ok(AudioPcmReadiness::Wake);
        }
        let native_events = descriptors[0].returned_events;
        if native_events & POLL_INVALID != 0 {
            return Err(AudioPcmError::Io {
                operation: "poll invalid PCM descriptor",
                source: io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "owned PCM descriptor was invalid",
                ),
            });
        }
        // Native error/hangup wakes one transfer to obtain its typed xrun/suspend/disconnect
        // outcome; it is not readiness proof (Linux v6.12 snd_pcm_poll).
        if native_events & (direction | POLL_ERROR | POLL_HANGUP) != 0 {
            return Ok(AudioPcmReadiness::Native);
        }
        Err(AudioPcmError::MalformedResponse)
    }

    fn node_path(endpoint: AudioPcmEndpoint) -> PathBuf {
        let suffix = match endpoint.direction {
            AudioPcmDirection::Playback => "p",
            AudioPcmDirection::Capture => "c",
        };
        PathBuf::from(DEVICE_DIRECTORY).join(format!(
            "pcmC{}D{}{suffix}",
            endpoint.card_index, endpoint.device_index
        ))
    }

    fn admit_endpoint(endpoint: AudioPcmEndpoint) -> Result<(), AudioPcmError> {
        if !cfg!(all(
            target_os = "linux",
            target_arch = "x86_64",
            target_pointer_width = "64"
        )) {
            return Err(AudioPcmError::UnsupportedPlatform);
        }
        if endpoint.card_index > MAX_AUDIO_PCM_CARD_INDEX
            || endpoint.device_index > MAX_AUDIO_PCM_DEVICE_INDEX
        {
            return Err(AudioPcmError::InvalidEndpoint);
        }
        Ok(())
    }

    pub(super) fn open(endpoint: AudioPcmEndpoint) -> Result<Self, AudioPcmError> {
        Self::admit_endpoint(endpoint)?;
        let mut options = OpenOptions::new();
        // Linux shared writable mmap needs a readable and writable descriptor; the PCM node
        // suffix still owns direction, capture stays read-only, and no descriptor is reopened.
        options
            .read(true)
            .write(endpoint.direction == AudioPcmDirection::Playback);
        #[cfg(all(
            target_os = "linux",
            target_arch = "x86_64",
            target_pointer_width = "64"
        ))]
        options.custom_flags(OPEN_NONBLOCK | OPEN_NOFOLLOW);
        let file = options
            .open(Self::node_path(endpoint))
            .map_err(|source| AudioPcmError::Io {
                operation: "open PCM node",
                source,
            })?;
        #[cfg(all(
            target_os = "linux",
            target_arch = "x86_64",
            target_pointer_width = "64"
        ))]
        if !file
            .metadata()
            .map_err(|source| AudioPcmError::Io {
                operation: "inspect PCM node",
                source,
            })?
            .file_type()
            .is_char_device()
        {
            return Err(AudioPcmError::NotCharacterDevice);
        }
        Self::identify(PcmDescriptor::Native(file), endpoint)
    }

    pub(super) fn open_node(
        endpoint: AudioPcmEndpoint,
        node: Box<dyn AudioPcmCharacterNode>,
    ) -> Result<Self, AudioPcmError> {
        Self::admit_endpoint(endpoint)?;
        let descriptor = PcmDescriptor::Node {
            node,
            staging: Vec::new(),
        };
        Self::identify(descriptor, endpoint)
    }

    /// PVERSION then INFO, in the native open order; the endpoint must match exactly.
    fn identify(
        mut descriptor: PcmDescriptor,
        endpoint: AudioPcmEndpoint,
    ) -> Result<Self, AudioPcmError> {
        let mut version: c_int = 0;
        kernel_record(&mut descriptor, IOC_READ, OP_PROTOCOL, &mut version).map_err(|source| {
            AudioPcmError::Io {
                operation: "read PCM protocol",
                source,
            }
        })?;
        let version = u32::try_from(version).map_err(|_| AudioPcmError::IncompatibleProtocol)?;
        let protocol = AudioPcmProtocol {
            major: (version >> PROTOCOL_MAJOR_SHIFT) as u16,
            minor: ((version >> PROTOCOL_PATCH_BITS) & PROTOCOL_BYTE_MASK) as u8,
            patch: (version & PROTOCOL_BYTE_MASK) as u8,
        };
        if protocol.major != PCM_PROTOCOL_MAJOR || protocol.minor != PCM_PROTOCOL_MINOR {
            return Err(AudioPcmError::IncompatibleProtocol);
        }
        let mut raw = RawInfo::empty();
        kernel_record(&mut descriptor, IOC_READ, OP_INFO, &mut raw).map_err(|source| {
            AudioPcmError::Io {
                operation: "read PCM identity",
                source,
            }
        })?;
        if raw.card < 0
            || raw.card as u32 != endpoint.card_index
            || raw.device != endpoint.device_index
            || raw.stream != native_direction(endpoint.direction)
        {
            return Err(AudioPcmError::IdentityChanged);
        }
        if raw.subdevices_total == 0
            || raw.subdevice >= raw.subdevices_total
            || raw.subdevices_available > raw.subdevices_total
        {
            return Err(AudioPcmError::MalformedResponse);
        }
        let info = AudioPcmInfo {
            endpoint,
            subdevice: raw.subdevice,
            subdevices_total: raw.subdevices_total,
            subdevices_available: raw.subdevices_available,
            id: owned_text(&raw.id),
            name: owned_text(&raw.name),
            subdevice_name: owned_text(&raw.subdevice_name),
            device_class: raw.device_class,
            device_subclass: raw.device_subclass,
        };
        Ok(Self {
            mapped_ring: None,
            descriptor,
            info,
            protocol,
            transfer_format: None,
            transfer_access: None,
            transfer_channels: 0,
            transfer_boundary: 0,
            transfer_buffer_frames: 0,
            hardware_info_flags: 0,
            timestamp_clock: None,
            software_parameters: None,
        })
    }

    pub(super) fn node_metadata(
        &self,
    ) -> Result<crate::audio_inventory::AudioNodeMetadata, AudioPcmError> {
        let PcmDescriptor::Native(file) = &self.descriptor else {
            return Err(AudioPcmError::NotCharacterDevice);
        };
        crate::audio_inventory::AudioNodeMetadata::from_open_file(
            file,
            Self::node_path(self.info.endpoint),
        )
        .map_err(|source| AudioPcmError::Io {
            operation: "inspect opened PCM identity",
            source,
        })
    }

    pub(super) fn info(&self) -> &AudioPcmInfo {
        &self.info
    }

    pub(super) fn protocol(&self) -> AudioPcmProtocol {
        self.protocol
    }

    pub(super) fn refine_capabilities(
        &mut self,
        request: AudioPcmRefineRequest,
    ) -> Result<AudioPcmCapabilities, AudioPcmError> {
        request.validate()?;
        if request.endpoint != self.info.endpoint {
            return Err(AudioPcmError::IdentityChanged);
        }
        let mut hardware = RawHardwareParams::for_refinement(&request);
        // HW_REFINE narrows the record through native rules without HW_PARAMS or replacing the
        // buffer. Kernel rules may block; one ioctl is no deadline bound.
        kernel_record(
            &mut self.descriptor,
            IOC_READ | IOC_WRITE,
            OP_HW_REFINE,
            &mut hardware,
        )
        .map_err(|source| AudioPcmError::CapabilityQueryRejected { source })?;
        hardware.capability_snapshot(request, self.info.subdevice, self.protocol)
    }

    pub(super) fn configure(
        mut self,
        request: AudioPcmRequest,
        access: AudioPcmAccess,
        clock: Option<AudioPcmTimestampClock>,
    ) -> Result<(Self, AudioPcmAcceptedConfig), AudioPcmError> {
        request.validate()?;
        if access == AudioPcmAccess::MmapInterleaved
            && self.protocol.patch < MIN_POINTER_PROTOCOL_PATCH
        {
            return Err(AudioPcmError::UnsupportedPointerProtocol);
        }
        if clock.is_some() && self.protocol.patch < MIN_TIMESTAMP_PROTOCOL_PATCH {
            return Err(AudioPcmError::UnsupportedTimestampProtocol);
        }
        let rejected =
            |operation| move |source| AudioPcmError::ConfigurationRejected { operation, source };
        let mut hardware = RawHardwareParams::exact(&request, access);
        kernel_record(
            &mut self.descriptor,
            IOC_READ | IOC_WRITE,
            OP_HW_REFINE,
            &mut hardware,
        )
        .map_err(rejected("refine exact PCM hardware parameters"))?;
        hardware.check_exact(&request, access)?;
        hardware.requested_mask = REQUESTED_PARAMETER_BITS;
        kernel_record(
            &mut self.descriptor,
            IOC_READ | IOC_WRITE,
            OP_HW_PARAMS,
            &mut hardware,
        )
        .map_err(rejected("apply exact PCM hardware parameters"))?;
        hardware.check_exact(&request, access)?;
        let mut software = RawSoftwareParams::manual_start(&request, clock);
        kernel_record(
            &mut self.descriptor,
            IOC_READ | IOC_WRITE,
            OP_SW_PARAMS,
            &mut software,
        )
        .map_err(rejected("apply manual-start PCM software parameters"))?;
        software.check(&request, clock)?;
        let rate_ratio = match (hardware.rate_numerator, hardware.rate_denominator) {
            (0, 0) => None,
            (numerator, denominator) if numerator > 0 && denominator > 0 => {
                Some(AudioPcmRateRatio {
                    numerator,
                    denominator,
                })
            }
            _ => return Err(AudioPcmError::MalformedResponse),
        };
        let accepted = AudioPcmAcceptedConfig {
            access,
            format: request.format,
            rate: hardware.value(PARAM_RATE)? as u32,
            rate_ratio,
            channels: hardware.value(PARAM_CHANNELS)?,
            positions: request.positions,
            period_frames: hardware.value(PARAM_PERIOD_SIZE)?,
            buffer_frames: hardware.value(PARAM_BUFFER_SIZE)?,
            periods: hardware.value(PARAM_PERIODS)?,
            frame_bytes: hardware.value(PARAM_FRAME_BITS)? / u8::BITS as usize,
            period_bytes: hardware.value(PARAM_PERIOD_BYTES)?,
            buffer_bytes: hardware.value(PARAM_BUFFER_BYTES)?,
            hardware_info_flags: hardware.info,
            significant_bits: hardware.significant_bits,
            fifo_frames: hardware.fifo_frames,
            avail_min_frames: software.avail_minimum,
            start_threshold_frames: software.start_threshold,
            stop_threshold_frames: software.stop_threshold,
            pointer_boundary_frames: software.boundary,
            timestamp_clock: clock,
        };
        if access == AudioPcmAccess::MmapInterleaved {
            self.mapped_ring = Some(MappedRing::create(
                &mut self.descriptor,
                &accepted,
                self.info.endpoint.direction,
            )?);
        }
        self.transfer_format = Some(accepted.format);
        self.transfer_access = Some(accepted.access);
        self.transfer_channels = accepted.channels;
        self.transfer_boundary = accepted.pointer_boundary_frames;
        self.transfer_buffer_frames = accepted.buffer_frames;
        self.hardware_info_flags = accepted.hardware_info_flags;
        self.timestamp_clock = accepted.timestamp_clock;
        self.software_parameters = Some(software.snapshot());
        Ok((self, accepted))
    }

    pub(super) fn software_parameters(&self) -> Option<AudioPcmSoftwareParameters> {
        self.software_parameters
    }

    /// Requires Setup through Suspended; SW_PARAMS must echo the requested record exactly.
    pub(super) fn set_software_thresholds(
        &mut self,
        config: &AudioPcmAcceptedConfig,
        request: AudioPcmSoftwareThresholds,
    ) -> Result<(), AudioPcmError> {
        request.validate(self.transfer_buffer_frames)?;
        if self.transfer_format.is_none()
            || config.buffer_frames != self.transfer_buffer_frames
            || config.pointer_boundary_frames != self.transfer_boundary
        {
            return Err(AudioPcmError::InvalidConfiguration);
        }
        let mut parameters = RawSoftwareParams::with_thresholds(config, request);
        let requested = parameters.snapshot();
        let state = self.status()?.state;
        if !matches!(
            state,
            AudioPcmState::Setup
                | AudioPcmState::Prepared
                | AudioPcmState::Running
                | AudioPcmState::Xrun
                | AudioPcmState::Draining
                | AudioPcmState::Paused
                | AudioPcmState::Suspended
        ) {
            return Err(AudioPcmError::InvalidState {
                operation: "set PCM software thresholds",
                state,
            });
        }
        // Linux v6.12 can assign SW_PARAMS before a running-state error, so a failed call
        // leaves the acknowledged parameters unknown.
        self.software_parameters = None;
        kernel_record(
            &mut self.descriptor,
            IOC_READ | IOC_WRITE,
            OP_SW_PARAMS,
            &mut parameters,
        )
        .map_err(|source| AudioPcmError::CommandIndeterminate {
            operation: "set PCM software thresholds",
            source,
        })?;
        if parameters.snapshot() != requested {
            return Err(AudioPcmError::MalformedResponse);
        }
        self.software_parameters = Some(requested);
        Ok(())
    }

    pub(super) fn prepare(&mut self) -> Result<(), AudioPcmError> {
        // A failed prepare cannot establish a fresh pointer generation.
        if let Some(ring) = &mut self.mapped_ring {
            ring.invalidated = true;
        }
        kernel_command(&mut self.descriptor, OP_PREPARE).map_err(|source| AudioPcmError::Io {
            operation: "prepare PCM stream",
            source,
        })?;
        if let Some(ring) = &mut self.mapped_ring {
            ring.invalidated = false;
        }
        Ok(())
    }

    pub(super) fn reset_position(&mut self) -> Result<(), AudioPcmError> {
        let state = self.status()?.state;
        if !matches!(
            state,
            AudioPcmState::Running
                | AudioPcmState::Prepared
                | AudioPcmState::Paused
                | AudioPcmState::Suspended
        ) {
            return Err(AudioPcmError::InvalidState {
                operation: "reset PCM position",
                state,
            });
        }
        // Linux v6.12 runs the driver reset and aligns appl_ptr to hw_ptr; hardware can race
        // the state preflight, so failure does not prove no pointer change.
        kernel_command(&mut self.descriptor, OP_RESET).map_err(|source| {
            AudioPcmError::CommandIndeterminate {
                operation: "reset PCM position",
                source,
            }
        })
    }

    pub(super) fn move_application_pointer(
        &mut self,
        kind: AudioPcmPointerMoveKind,
        frames: usize,
    ) -> Result<usize, AudioPcmError> {
        kind.validate(
            self.info.endpoint.direction,
            frames,
            self.transfer_buffer_frames,
        )?;
        let state = self.status()?.state;
        let allowed = matches!(
            state,
            AudioPcmState::Running | AudioPcmState::Prepared | AudioPcmState::Paused
        ) || (kind == AudioPcmPointerMoveKind::RewindPlayback
            && state == AudioPcmState::Draining);
        if !allowed {
            return Err(AudioPcmError::InvalidState {
                operation: "move PCM application pointer",
                state,
            });
        }
        let operation = match kind {
            AudioPcmPointerMoveKind::RewindPlayback => OP_REWIND,
            AudioPcmPointerMoveKind::SkipCapture => OP_FORWARD,
        };
        // asound.h encodes IOC_WRITE but the signed result lands in the same unsigned u64
        // scalar. REWIND can suppress appl_ptr errors to zero frames.
        let mut raw_frames = frames as u64;
        kernel_record(&mut self.descriptor, IOC_WRITE, operation, &mut raw_frames).map_err(
            |source| AudioPcmError::CommandIndeterminate {
                operation: "move PCM application pointer",
                source,
            },
        )?;
        if raw_frames > frames as u64 {
            return Err(AudioPcmError::MalformedResponse);
        }
        Ok(raw_frames as usize)
    }

    pub(super) fn start(&mut self) -> Result<(), AudioPcmError> {
        kernel_command(&mut self.descriptor, OP_START).map_err(|source| AudioPcmError::Io {
            operation: "start PCM stream",
            source,
        })
    }

    pub(super) fn drop_stream(&mut self) -> Result<(), AudioPcmError> {
        kernel_command(&mut self.descriptor, OP_DROP).map_err(|source| AudioPcmError::Io {
            operation: "drop PCM stream",
            source,
        })
    }

    fn require_configured(&self) -> Result<(), AudioPcmError> {
        if self.transfer_format.is_none() || self.transfer_boundary == 0 {
            return Err(AudioPcmError::InvalidConfiguration);
        }
        Ok(())
    }

    pub(super) fn channel_layout(
        &mut self,
        channel: u32,
    ) -> Result<AudioPcmChannelLayoutRecord, AudioPcmError> {
        self.require_configured()?;
        validate_channel_layout(channel, self.transfer_channels)?;
        let mut raw = RawChannelLayout::empty(channel);
        // Despite _IOR, Linux copies the full record in first and copies back only on success;
        // offset=-1 and zero bit fields can be valid unmappable driver metadata.
        kernel_record(&mut self.descriptor, IOC_READ, OP_CHANNEL_INFO, &mut raw).map_err(
            |source| AudioPcmError::Io {
                operation: "inspect PCM channel layout",
                source,
            },
        )?;
        if raw.channel != channel {
            return Err(AudioPcmError::MalformedResponse);
        }
        Ok(raw.record())
    }

    pub(super) fn query_pointers(
        &mut self,
        query: AudioPcmPointerQuery,
    ) -> Result<AudioPcmPointerSnapshot, AudioPcmError> {
        if self.protocol.patch < MIN_POINTER_PROTOCOL_PATCH {
            return Err(AudioPcmError::UnsupportedPointerProtocol);
        }
        self.require_configured()?;
        let mut raw = RawPointerQuery::empty(query);
        let requested_flags = raw.flags;
        kernel_record(
            &mut self.descriptor,
            IOC_READ | IOC_WRITE,
            OP_SYNC_PTR,
            &mut raw,
        )
        .map_err(|source| AudioPcmError::Io {
            operation: "query PCM pointers",
            source,
        })?;
        raw.snapshot(requested_flags, self.transfer_boundary)
    }

    pub(super) fn status(&mut self) -> Result<AudioPcmStatus, AudioPcmError> {
        if self.protocol.patch < MIN_STATUS_PROTOCOL_PATCH {
            return Err(AudioPcmError::UnsupportedStatusProtocol);
        }
        self.require_configured()?;
        let mut raw = RawStatus::empty();
        kernel_record(&mut self.descriptor, IOC_READ, OP_STATUS, &mut raw).map_err(|source| {
            AudioPcmError::Io {
                operation: "observe PCM status",
                source,
            }
        })?;
        self.status_snapshot(&raw)
    }

    fn status_snapshot(&self, raw: &RawStatus) -> Result<AudioPcmStatus, AudioPcmError> {
        if raw.application_pointer >= self.transfer_boundary
            || raw.hardware_pointer >= self.transfer_boundary
        {
            return Err(AudioPcmError::MalformedResponse);
        }
        let state = native_state(raw.state);
        Ok(AudioPcmStatus {
            direction: self.info.endpoint.direction,
            state,
            trigger_timestamp: if self.timestamp_clock.is_none() {
                raw.trigger_timestamp.trigger()?
            } else {
                None
            },
            application_pointer_frames: raw.application_pointer,
            hardware_pointer_frames: raw.hardware_pointer,
            delay_frames: raw.delay,
            available_frames: raw.available,
            peak_available_frames: raw.peak_available,
            adc_overrange_events: raw.adc_overrange,
            buffer_frames: self.transfer_buffer_frames,
            suspended_from: if state == AudioPcmState::Suspended {
                Some(native_state(raw.suspended_state))
            } else {
                None
            },
        })
    }

    pub(super) fn status_ext(
        &mut self,
        request: AudioPcmTimestampRequest,
    ) -> Result<AudioPcmTimestampOutcome, AudioPcmError> {
        let Some(clock) = self.timestamp_clock else {
            return Ok(AudioPcmTimestampOutcome::Unavailable(
                AudioPcmTimestampUnavailable::Disabled,
            ));
        };
        if self.protocol.patch < MIN_TIMESTAMP_PROTOCOL_PATCH {
            return Ok(AudioPcmTimestampOutcome::Unavailable(
                AudioPcmTimestampUnavailable::UnsupportedProtocol,
            ));
        }
        let mut raw = RawStatus::empty();
        raw.audio_timestamp_data = request.native_bits();
        // The 2.0.11 and current STATUS layouts both occupy 152 bytes with identical core
        // fields; the reused reserved tail is not interpreted. Native x86-64 timespec.
        if let Err(source) = kernel_record(
            &mut self.descriptor,
            IOC_READ | IOC_WRITE,
            OP_STATUS_EXT,
            &mut raw,
        ) {
            return match unavailable_reason(&source) {
                Some(reason) => Ok(AudioPcmTimestampOutcome::Unavailable(reason.into())),
                None => Err(AudioPcmError::Io {
                    operation: "observe PCM extended timestamps",
                    source,
                }),
            };
        }
        Ok(AudioPcmTimestampOutcome::Observed(
            AudioPcmTimestampSnapshot {
                status: self.status_snapshot(&raw)?,
                clock,
                request,
                trigger: raw.trigger_timestamp.raw(),
                reference: raw.reference_timestamp.raw(),
                driver: raw.driver_timestamp.raw(),
                audio: raw.audio_timestamp.raw(),
                native_report_data: raw.audio_timestamp_data,
                native_accuracy_nanoseconds: raw.audio_timestamp_accuracy,
            },
        ))
    }

    pub(super) fn delay(&mut self) -> Result<AudioPcmDelayOutcome, AudioPcmError> {
        self.require_configured()?;
        // DELAY may refresh hw_ptr/state without transferring samples.
        let mut frames: i64 = 0;
        match kernel_record(&mut self.descriptor, IOC_READ, OP_DELAY, &mut frames) {
            Ok(()) => Ok(AudioPcmDelayOutcome::Frames(frames)),
            Err(source) => match unavailable_reason(&source) {
                Some(reason) => Ok(AudioPcmDelayOutcome::Unavailable(reason)),
                None => Err(AudioPcmError::Io {
                    operation: "observe PCM delay",
                    source,
                }),
            },
        }
    }

    pub(super) fn drain_nonblocking(&mut self) -> Result<AudioPcmDrainOutcome, AudioPcmError> {
        let before = self.status()?;
        if !matches!(
            before.state,
            AudioPcmState::Running | AudioPcmState::Draining
        ) {
            return drain_outcome(&before);
        }
        // Kernel hwsync can refresh pointers and xrun state; EAGAIN leaves drain in progress.
        match kernel_command(&mut self.descriptor, OP_DRAIN) {
            Ok(()) => {}
            Err(source) if source.raw_os_error() == Some(ERRNO_WOULD_BLOCK) => {}
            Err(source) if source.raw_os_error() == Some(ERRNO_INTERRUPTED) => {
                return Ok(AudioPcmDrainOutcome::Interrupted);
            }
            Err(source) if is_disconnected(&source) => {
                return Ok(AudioPcmDrainOutcome::Disconnected);
            }
            Err(source) => {
                return Err(AudioPcmError::CommandIndeterminate {
                    operation: "drain PCM stream",
                    source,
                });
            }
        }
        drain_outcome(&self.status()?)
    }

    pub(super) fn resume(&mut self) -> Result<AudioPcmResumeOutcome, AudioPcmError> {
        match self.status()?.state {
            AudioPcmState::Suspended => {}
            AudioPcmState::Disconnected => return Ok(AudioPcmResumeOutcome::Disconnected),
            state @ AudioPcmState::Unknown(_) => {
                return Err(AudioPcmError::InvalidState {
                    operation: "resume PCM stream",
                    state,
                });
            }
            _ => return Ok(AudioPcmResumeOutcome::NotSuspended),
        }
        if self.hardware_info_flags & PCM_INFO_RESUME == 0 {
            return Ok(AudioPcmResumeOutcome::Unsupported);
        }
        match kernel_command(&mut self.descriptor, OP_RESUME) {
            Ok(()) => Ok(AudioPcmResumeOutcome::Resumed),
            Err(source) => match source.raw_os_error() {
                Some(ERRNO_WOULD_BLOCK) => Ok(AudioPcmResumeOutcome::WouldBlock),
                Some(ERRNO_INTERRUPTED) => Ok(AudioPcmResumeOutcome::Interrupted),
                Some(ERRNO_NOT_IMPLEMENTED) | Some(ERRNO_NOT_SUPPORTED) => {
                    Ok(AudioPcmResumeOutcome::Unsupported)
                }
                _ if is_disconnected(&source) => Ok(AudioPcmResumeOutcome::Disconnected),
                _ => Err(AudioPcmError::CommandIndeterminate {
                    operation: "resume PCM stream",
                    source,
                }),
            },
        }
    }

    // Early pause outcome for a preflight state: Ok(Some) returns without a command, Ok(None)
    // dispatches, Err refuses an unknown or unrelated state.
    fn pause_preflight(
        &self,
        state: AudioPcmState,
        paused: bool,
    ) -> Result<Option<AudioPcmPauseOutcome>, AudioPcmError> {
        let (target, required) = if paused {
            (AudioPcmState::Paused, AudioPcmState::Running)
        } else {
            (AudioPcmState::Running, AudioPcmState::Paused)
        };
        Ok(Some(match state {
            state if state == target => AudioPcmPauseOutcome::AlreadyInRequestedState,
            AudioPcmState::Xrun => AudioPcmPauseOutcome::Xrun,
            AudioPcmState::Suspended => AudioPcmPauseOutcome::Suspended,
            AudioPcmState::Disconnected => AudioPcmPauseOutcome::Disconnected,
            state if state == required => {
                if self.hardware_info_flags & PCM_INFO_PAUSE == 0 {
                    AudioPcmPauseOutcome::Unsupported
                } else {
                    return Ok(None);
                }
            }
            state => {
                return Err(AudioPcmError::InvalidState {
                    operation: "pause PCM stream",
                    state,
                });
            }
        }))
    }

    pub(super) fn pause(&mut self, paused: bool) -> Result<AudioPcmPauseOutcome, AudioPcmError> {
        let state = self.status()?.state;
        if let Some(outcome) = self.pause_preflight(state, paused)? {
            return Ok(outcome);
        }
        // STATUS cannot reserve stream state; triggers can race xrun, suspension or removal and
        // a failed trigger is not proof of rollback.
        let Err(source) = kernel_pause(&mut self.descriptor, paused) else {
            return Ok(AudioPcmPauseOutcome::Acknowledged);
        };
        pause_failure(&source).ok_or(AudioPcmError::CommandIndeterminate {
            operation: "pause PCM stream",
            source,
        })
    }

    pub(super) fn timestamp_clock(&self) -> Option<AudioPcmTimestampClock> {
        self.timestamp_clock
    }

    /// True when status_ext would make a native STATUS_EXT call.
    pub(super) fn timestamps_dispatch(&self) -> bool {
        self.timestamp_clock.is_some() && self.protocol.patch >= MIN_TIMESTAMP_PROTOCOL_PATCH
    }

    pub(super) fn observe_pointers(
        &mut self,
        query: AudioPcmPointerQuery,
    ) -> AudioPcmPointerObservation {
        let mut raw = RawPointerQuery::empty(query);
        let requested_flags = raw.flags;
        let mut observation = AudioPcmPointerObservation {
            query,
            requested_flags,
            refusal: None,
            host: None,
            call: AudioPcmNativeCall::NotDispatched,
            qualified: None,
        };
        if self.protocol.patch < MIN_POINTER_PROTOCOL_PATCH {
            observation.refusal = Some(AudioPcmError::UnsupportedPointerProtocol);
            return observation;
        }
        if let Err(refusal) = self.require_configured() {
            observation.refusal = Some(refusal);
            return observation;
        }
        let before = Instant::now();
        let result = kernel_record(
            &mut self.descriptor,
            IOC_READ | IOC_WRITE,
            OP_SYNC_PTR,
            &mut raw,
        );
        observation.host = Some(AudioPcmHostWindow {
            before,
            after: Instant::now(),
        });
        match result {
            Ok(()) => {
                observation.call = AudioPcmNativeCall::Acknowledged(raw.record());
                observation.qualified = Some(raw.snapshot(requested_flags, self.transfer_boundary));
            }
            Err(source) => observation.call = AudioPcmNativeCall::Failed(source),
        }
        observation
    }

    pub(super) fn observe_channel_layout(
        &mut self,
        channel: u32,
    ) -> AudioPcmChannelLayoutObservation {
        let mut observation = AudioPcmChannelLayoutObservation {
            channel,
            refusal: None,
            host: None,
            call: AudioPcmNativeCall::NotDispatched,
            qualified: None,
        };
        if let Err(refusal) = self
            .require_configured()
            .and_then(|()| validate_channel_layout(channel, self.transfer_channels))
        {
            observation.refusal = Some(refusal);
            return observation;
        }
        let mut raw = RawChannelLayout::empty(channel);
        let before = Instant::now();
        let result = kernel_record(&mut self.descriptor, IOC_READ, OP_CHANNEL_INFO, &mut raw);
        observation.host = Some(AudioPcmHostWindow {
            before,
            after: Instant::now(),
        });
        match result {
            Ok(()) => {
                let record = raw.record();
                observation.call = AudioPcmNativeCall::Acknowledged(record);
                observation.qualified = Some(if record.channel == channel {
                    Ok(record)
                } else {
                    Err(AudioPcmError::MalformedResponse)
                });
            }
            Err(source) => observation.call = AudioPcmNativeCall::Failed(source),
        }
        observation
    }

    // Shared shape of the command reports: an optional preflight STATUS, at most one command
    // and a follow-up STATUS only after the command was dispatched.
    fn command_report<T>(
        &mut self,
        lifecycle_epoch: u64,
        admit: impl FnOnce(&Self, &AudioPcmStatus) -> Result<bool, AudioPcmError>,
        command: impl FnOnce(&mut PcmDescriptor) -> io::Result<T>,
    ) -> AudioPcmCommandReport<T> {
        let mut report = AudioPcmCommandReport {
            lifecycle_epoch,
            preflight: None,
            refusal: None,
            call: AudioPcmNativeCall::NotDispatched,
            post_status: None,
        };
        let preflight = self.status();
        let admitted = match &preflight {
            Ok(status) => admit(self, status),
            Err(_) => Ok(false),
        };
        report.preflight = Some(preflight);
        match admitted {
            Ok(true) => {}
            Ok(false) => return report,
            Err(refusal) => {
                report.refusal = Some(refusal);
                return report;
            }
        }
        report.call = match command(&mut self.descriptor) {
            Ok(value) => AudioPcmNativeCall::Acknowledged(value),
            Err(source) => AudioPcmNativeCall::Failed(source),
        };
        report.post_status = Some(self.status());
        report
    }

    pub(super) fn reset_report(&mut self, lifecycle_epoch: u64) -> AudioPcmResetReport {
        self.command_report(
            lifecycle_epoch,
            |_, status| {
                if matches!(
                    status.state,
                    AudioPcmState::Running
                        | AudioPcmState::Prepared
                        | AudioPcmState::Paused
                        | AudioPcmState::Suspended
                ) {
                    Ok(true)
                } else {
                    Err(AudioPcmError::InvalidState {
                        operation: "reset PCM position",
                        state: status.state,
                    })
                }
            },
            |descriptor| kernel_command(descriptor, OP_RESET),
        )
    }

    pub(super) fn move_pointer_report(
        &mut self,
        lifecycle_epoch: u64,
        kind: AudioPcmPointerMoveKind,
        frames: usize,
    ) -> AudioPcmPointerMoveReport {
        if let Err(refusal) = kind.validate(
            self.info.endpoint.direction,
            frames,
            self.transfer_buffer_frames,
        ) {
            return AudioPcmPointerMoveReport {
                kind,
                requested_frames: frames,
                command: AudioPcmCommandReport {
                    lifecycle_epoch,
                    preflight: None,
                    refusal: Some(refusal),
                    call: AudioPcmNativeCall::NotDispatched,
                    post_status: None,
                },
            };
        }
        let operation = match kind {
            AudioPcmPointerMoveKind::RewindPlayback => OP_REWIND,
            AudioPcmPointerMoveKind::SkipCapture => OP_FORWARD,
        };
        let command = self.command_report(
            lifecycle_epoch,
            |_, status| {
                let state = status.state;
                if matches!(
                    state,
                    AudioPcmState::Running | AudioPcmState::Prepared | AudioPcmState::Paused
                ) || (kind == AudioPcmPointerMoveKind::RewindPlayback
                    && state == AudioPcmState::Draining)
                {
                    Ok(true)
                } else {
                    Err(AudioPcmError::InvalidState {
                        operation: "move PCM application pointer",
                        state,
                    })
                }
            },
            |descriptor| {
                let mut raw_frames = frames as u64;
                kernel_record(descriptor, IOC_WRITE, operation, &mut raw_frames)
                    .map(|()| raw_frames)
            },
        );
        AudioPcmPointerMoveReport {
            kind,
            requested_frames: frames,
            command,
        }
    }

    pub(super) fn pause_report(
        &mut self,
        lifecycle_epoch: u64,
        paused: bool,
    ) -> AudioPcmPauseReport {
        let mut early = None;
        let command = self.command_report(
            lifecycle_epoch,
            |handle, status| {
                early = handle.pause_preflight(status.state, paused)?;
                Ok(early.is_none())
            },
            |descriptor| kernel_pause(descriptor, paused),
        );
        let outcome = match &command.call {
            AudioPcmNativeCall::NotDispatched => early,
            AudioPcmNativeCall::Acknowledged(()) => Some(AudioPcmPauseOutcome::Acknowledged),
            AudioPcmNativeCall::Failed(source) => pause_failure(source),
        };
        AudioPcmPauseReport {
            paused,
            command,
            outcome,
        }
    }

    fn check_transfer(
        &self,
        sample_bytes: usize,
        format: AudioPcmFormat,
        direction: AudioPcmDirection,
    ) -> Result<(), AudioPcmError> {
        if direction != self.info.endpoint.direction {
            return Err(AudioPcmError::WrongDirection);
        }
        if self.transfer_format != Some(format) || sample_bytes != format.sample_bytes() {
            return Err(AudioPcmError::WrongFormat);
        }
        Ok(())
    }

    /// Interleaved whole-frame playback of typed samples in the configured format.
    pub(super) fn write<T: PcmSample>(
        &mut self,
        samples: &[T],
        format: AudioPcmFormat,
    ) -> Result<AudioPcmTransfer, AudioPcmError> {
        if let PcmDescriptor::Node { .. } = self.descriptor {
            return self.node_write(samples, format);
        }
        self.transfer(
            samples.as_ptr().cast::<c_void>() as *mut c_void,
            samples.len(),
            std::mem::size_of::<T>(),
            format,
            AudioPcmDirection::Playback,
        )
    }

    /// Interleaved whole-frame capture into typed caller storage.
    pub(super) fn read<T: PcmSample>(
        &mut self,
        samples: &mut [T],
        format: AudioPcmFormat,
    ) -> Result<AudioPcmTransfer, AudioPcmError> {
        if let PcmDescriptor::Node { .. } = self.descriptor {
            return self.node_read(samples, format);
        }
        self.transfer(
            samples.as_mut_ptr().cast::<c_void>(),
            samples.len(),
            std::mem::size_of::<T>(),
            format,
            AudioPcmDirection::Capture,
        )
    }

    /// Direction, format, access and whole-frame admission shared by every interleaved path.
    fn interleaved_frames(
        &self,
        samples: usize,
        sample_bytes: usize,
        format: AudioPcmFormat,
        direction: AudioPcmDirection,
    ) -> Result<usize, AudioPcmError> {
        self.check_transfer(sample_bytes, format, direction)?;
        if !matches!(
            self.transfer_access,
            Some(AudioPcmAccess::RwInterleaved | AudioPcmAccess::MmapInterleaved)
        ) {
            return Err(AudioPcmError::WrongAccess);
        }
        let channels = self.transfer_channels;
        if channels == 0 || samples % channels != 0 || samples / channels > MAX_PCM_FRAMES {
            return Err(AudioPcmError::InvalidBuffer);
        }
        Ok(samples / channels)
    }

    // The pointer always comes from write/read: a live typed slice of samples elements.
    // Pointer-bearing transfer records reach only the native descriptor, never a node.
    fn transfer(
        &mut self,
        pointer: *mut c_void,
        samples: usize,
        sample_bytes: usize,
        format: AudioPcmFormat,
        direction: AudioPcmDirection,
    ) -> Result<AudioPcmTransfer, AudioPcmError> {
        let frames = self.interleaved_frames(samples, sample_bytes, format, direction)?;
        let channels = self.transfer_channels;
        if frames == 0 {
            return Ok(AudioPcmTransfer::Frames {
                frames: 0,
                requested_frames: 0,
            });
        }
        let PcmDescriptor::Native(file) = &self.descriptor else {
            return Err(AudioPcmError::InvalidConfiguration);
        };
        if self.transfer_access == Some(AudioPcmAccess::MmapInterleaved) {
            let ring = self
                .mapped_ring
                .as_mut()
                .ok_or(AudioPcmError::InvalidConfiguration)?;
            return ring.transfer(
                file,
                pointer,
                frames,
                self.transfer_boundary,
                self.transfer_buffer_frames,
                channels,
                format,
                direction,
            );
        }
        let (io_direction, operation) = match direction {
            AudioPcmDirection::Playback => (IOC_WRITE, OP_WRITE_INTERLEAVED),
            AudioPcmDirection::Capture => (IOC_READ, OP_READ_INTERLEAVED),
        };
        let mut raw = RawTransfer {
            result: 0,
            buffer: pointer,
            frames: frames as u64,
        };
        let result = native_record(file, io_direction, operation, &mut raw);
        transfer_result(result, raw.result, frames)
    }

    /// Node WRITEI: the same admission as native, then samples staged as native-order bytes.
    fn node_write<T: PcmSample>(
        &mut self,
        samples: &[T],
        format: AudioPcmFormat,
    ) -> Result<AudioPcmTransfer, AudioPcmError> {
        let frames = self.interleaved_frames(
            samples.len(),
            std::mem::size_of::<T>(),
            format,
            AudioPcmDirection::Playback,
        )?;
        if frames == 0 {
            return Ok(AudioPcmTransfer::Frames {
                frames: 0,
                requested_frames: 0,
            });
        }
        let PcmDescriptor::Node { node, staging } = &mut self.descriptor else {
            return Err(AudioPcmError::InvalidConfiguration);
        };
        let bytes = staging_bytes(staging, std::mem::size_of_val(samples));
        encode_samples(bytes, samples);
        node_transfer_result(node.write_interleaved(bytes, frames), frames)
    }

    /// Node READI: only the reported whole-frame prefix is decoded into caller storage.
    fn node_read<T: PcmSample>(
        &mut self,
        samples: &mut [T],
        format: AudioPcmFormat,
    ) -> Result<AudioPcmTransfer, AudioPcmError> {
        let frames = self.interleaved_frames(
            samples.len(),
            std::mem::size_of::<T>(),
            format,
            AudioPcmDirection::Capture,
        )?;
        let channels = self.transfer_channels;
        if frames == 0 {
            return Ok(AudioPcmTransfer::Frames {
                frames: 0,
                requested_frames: 0,
            });
        }
        let PcmDescriptor::Node { node, staging } = &mut self.descriptor else {
            return Err(AudioPcmError::InvalidConfiguration);
        };
        let bytes = staging_bytes(staging, std::mem::size_of_val(samples));
        let outcome = node_transfer_result(node.read_interleaved(bytes, frames), frames)?;
        if let AudioPcmTransfer::Frames { frames: read, .. } = outcome {
            decode_samples(bytes, &mut samples[..read * channels]);
        }
        Ok(outcome)
    }

    /// Non-interleaved playback with one equal-length plane per configured channel.
    pub(super) fn write_planar<T: PcmSample>(
        &mut self,
        planes: &[&[T]],
        format: AudioPcmFormat,
    ) -> Result<AudioPcmTransfer, AudioPcmError> {
        self.check_transfer(
            std::mem::size_of::<T>(),
            format,
            AudioPcmDirection::Playback,
        )?;
        let frames = planes.first().map_or(0, |plane| plane.len());
        if let PcmDescriptor::Node { .. } = self.descriptor {
            return self.node_write_planar(planes, frames);
        }
        let mut pointers = [std::ptr::null_mut(); MAX_PCM_STREAM_CHANNELS];
        playback_pointers(planes, frames, self.transfer_channels, &mut pointers)?;
        self.transfer_planes(&mut pointers, frames, AudioPcmDirection::Playback)
    }

    /// Non-interleaved capture into one equal-length plane per configured channel.
    pub(super) fn read_planar<T: PcmSample>(
        &mut self,
        planes: &mut [&mut [T]],
        format: AudioPcmFormat,
    ) -> Result<AudioPcmTransfer, AudioPcmError> {
        self.check_transfer(std::mem::size_of::<T>(), format, AudioPcmDirection::Capture)?;
        let frames = planes.first().map_or(0, |plane| plane.len());
        if let PcmDescriptor::Node { .. } = self.descriptor {
            return self.node_read_planar(planes, frames);
        }
        let mut pointers = [std::ptr::null_mut(); MAX_PCM_STREAM_CHANNELS];
        capture_pointers(planes, frames, self.transfer_channels, &mut pointers)?;
        self.transfer_planes(&mut pointers, frames, AudioPcmDirection::Capture)
    }

    /// Planar access admission; false means an empty transfer that dispatches nothing.
    fn planar_frames_pending(&self, frames: usize) -> Result<bool, AudioPcmError> {
        if self.transfer_access != Some(AudioPcmAccess::RwNonInterleaved) {
            return Err(AudioPcmError::WrongAccess);
        }
        Ok(frames != 0)
    }

    fn transfer_planes(
        &mut self,
        pointers: &mut [*mut c_void; MAX_PCM_STREAM_CHANNELS],
        frames: usize,
        direction: AudioPcmDirection,
    ) -> Result<AudioPcmTransfer, AudioPcmError> {
        if !self.planar_frames_pending(frames)? {
            return Ok(AudioPcmTransfer::Frames {
                frames: 0,
                requested_frames: 0,
            });
        }
        let (io_direction, operation) = match direction {
            AudioPcmDirection::Playback => (IOC_WRITE, OP_WRITE_PLANAR),
            AudioPcmDirection::Capture => (IOC_READ, OP_READ_PLANAR),
        };
        let mut raw = RawPlanarTransfer {
            result: 0,
            buffers: pointers.as_mut_ptr(),
            frames: frames as u64,
        };
        let PcmDescriptor::Native(file) = &self.descriptor else {
            return Err(AudioPcmError::InvalidConfiguration);
        };
        // Plane pointers come from live typed slices of exactly frames samples each.
        let result = native_record(file, io_direction, operation, &mut raw);
        transfer_result(result, raw.result, frames)
    }

    /// Node WRITEN: validated planes are staged as one contiguous run of per-channel byte planes.
    fn node_write_planar<T: PcmSample>(
        &mut self,
        planes: &[&[T]],
        frames: usize,
    ) -> Result<AudioPcmTransfer, AudioPcmError> {
        check_planes(
            planes.iter().map(|plane| plane.len()),
            frames,
            self.transfer_channels,
        )?;
        if !self.planar_frames_pending(frames)? {
            return Ok(AudioPcmTransfer::Frames {
                frames: 0,
                requested_frames: 0,
            });
        }
        let PcmDescriptor::Node { node, staging } = &mut self.descriptor else {
            return Err(AudioPcmError::InvalidConfiguration);
        };
        let plane_bytes = frames * std::mem::size_of::<T>();
        let bytes = staging_bytes(staging, plane_bytes * planes.len());
        let mut views: [&[u8]; MAX_PCM_STREAM_CHANNELS] = [&[]; MAX_PCM_STREAM_CHANNELS];
        for ((view, chunk), plane) in views
            .iter_mut()
            .zip(bytes.chunks_exact_mut(plane_bytes))
            .zip(planes)
        {
            encode_samples(chunk, plane);
            *view = chunk;
        }
        let result = node.write_planar(&views[..planes.len()], frames);
        node_transfer_result(result, frames)
    }

    /// Node READN: only the reported prefix of every plane is decoded into caller storage.
    fn node_read_planar<T: PcmSample>(
        &mut self,
        planes: &mut [&mut [T]],
        frames: usize,
    ) -> Result<AudioPcmTransfer, AudioPcmError> {
        check_planes(
            planes.iter().map(|plane| plane.len()),
            frames,
            self.transfer_channels,
        )?;
        if !self.planar_frames_pending(frames)? {
            return Ok(AudioPcmTransfer::Frames {
                frames: 0,
                requested_frames: 0,
            });
        }
        let PcmDescriptor::Node { node, staging } = &mut self.descriptor else {
            return Err(AudioPcmError::InvalidConfiguration);
        };
        let sample_bytes = std::mem::size_of::<T>();
        let plane_bytes = frames * sample_bytes;
        let bytes = staging_bytes(staging, plane_bytes * planes.len());
        let outcome = {
            let mut views: [&mut [u8]; MAX_PCM_STREAM_CHANNELS] = Default::default();
            for (view, chunk) in views.iter_mut().zip(bytes.chunks_exact_mut(plane_bytes)) {
                *view = chunk;
            }
            let result = node.read_planar(&mut views[..planes.len()], frames);
            node_transfer_result(result, frames)?
        };
        if let AudioPcmTransfer::Frames { frames: read, .. } = outcome {
            for (plane, chunk) in planes.iter_mut().zip(bytes.chunks_exact(plane_bytes)) {
                decode_samples(&chunk[..read * sample_bytes], &mut plane[..read]);
            }
        }
        Ok(outcome)
    }
}

/// Node transfer counts follow the native result checks: errno outcomes, then at most frames.
fn node_transfer_result(
    result: io::Result<usize>,
    frames: usize,
) -> Result<AudioPcmTransfer, AudioPcmError> {
    match result {
        Ok(count) => transfer_result(Ok(()), i64::try_from(count).unwrap_or(i64::MAX), frames),
        Err(error) => transfer_error(error),
    }
}

fn transfer_result(
    result: io::Result<()>,
    native: i64,
    frames: usize,
) -> Result<AudioPcmTransfer, AudioPcmError> {
    if let Err(error) = result {
        return transfer_error(error);
    }
    if native < 0 {
        let errno = native
            .checked_neg()
            .and_then(|value| i32::try_from(value).ok())
            .ok_or(AudioPcmError::MalformedResponse)?;
        return transfer_error(io::Error::from_raw_os_error(errno));
    }
    if native as u64 > frames as u64 {
        return Err(AudioPcmError::MalformedResponse);
    }
    Ok(AudioPcmTransfer::Frames {
        frames: native as usize,
        requested_frames: frames,
    })
}
