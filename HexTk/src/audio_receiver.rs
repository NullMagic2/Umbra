//! Module: hex_toolkit::audio_receiver
//! Purpose: Parse bounded receiver ELD and qualify explicit PCM sink observations.
//! Created: 2026-10-24
//! Architecture: Pure safe ELD parsing consumes the dedicated same-owner PCM ELD
//! control observation; availability also requires its standard native jack.
//! References: Linux v6.12 include/drm/drm_eld.h and sound/pci/hda/hda_eld.c.
//! Descriptor capabilities are advertisements, never measured route certification.

use crate::audio::ChannelPosition;
use crate::audio_device::{AudioControlEldObservation, MAX_AUDIO_ELD_BYTES};
use crate::audio_pcm::{AudioPcmAcceptedConfig, AudioPcmFormat};
use std::error::Error;
use std::fmt;

pub const MAX_AUDIO_ELD_MONITOR_NAME: usize = 16;
pub const MAX_AUDIO_RECEIVER_CHANNELS: usize = 8;
const ELD_HEADER_BYTES: usize = 4;
const ELD_FIXED_BYTES: usize = 20;
const ELD_DESCRIPTOR_BYTES: usize = 3;
const ELD_VERSION_OFFSET: usize = 0;
const ELD_BASELINE_LENGTH_OFFSET: usize = 2;
const ELD_NAME_EDID_OFFSET: usize = 4;
const ELD_COUNT_CONNECTION_OFFSET: usize = 5;
const ELD_SYNC_DELAY_OFFSET: usize = 6;
const ELD_SPEAKERS_OFFSET: usize = 7;
const ELD_PORT_OFFSET: usize = 8;
const ELD_MANUFACTURER_OFFSET: usize = 16;
const ELD_PRODUCT_OFFSET: usize = 18;
const ELD_VERSION_SHIFT: u32 = 3;
const ELD_EDID_SHIFT: u32 = 5;
const ELD_DESCRIPTOR_COUNT_SHIFT: u32 = 4;
const ELD_CONNECTION_SHIFT: u32 = 2;
const ELD_NAME_MASK: u8 = 0x1f;
const ELD_CONNECTION_MASK: u8 = 0x03;
const ELD_SPEAKER_MASK: u8 = 0x7f;
const ELD_VERSION_STANDARD: u8 = 2;
const ELD_VERSION_PARTIAL: u8 = 31;
const ELD_MAX_KNOWN_EDID_VERSION: u8 = 3;
const ELD_SYNC_DELAY_MILLISECONDS: u16 = 2;
const ELD_CODING_LPCM: u8 = 1;
const ELD_FRONT_PAIR: u8 = 1 << 0;
const ELD_LOW_FREQUENCY: u8 = 1 << 1;
const ELD_FRONT_CENTER: u8 = 1 << 2;
const ELD_REAR_PAIR: u8 = 1 << 3;
const ELD_REAR_CENTER_PAIR: u8 = 1 << 6;
const ELD_CODING_SHIFT: u32 = 3;
const ELD_CODING_MASK: u8 = 0x0f;
const ELD_CHANNEL_MASK: u8 = 0x07;
const ELD_RATE_MASK: u8 = 0x7f;
const ELD_SAMPLE_BITS_MASK: u8 = 0x07;
const ELD_RESERVED_HIGH_BIT: u8 = 0x80;
const ELD_RATES: [u32; 7] = [32_000, 44_100, 48_000, 88_200, 96_000, 176_400, 192_000];
const ELD_SAMPLE_BITS: [u8; 3] = [16, 20, 24];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioReceiverConnection {
    Hdmi,
    DisplayPort,
    Unknown(u8),
}

/// One short audio descriptor; reserved_bits marks set bits the format leaves reserved.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioEldDescriptor {
    pub coding_type: u8,
    pub maximum_channels: u8,
    pub rate_mask: u8,
    pub sample_bits_mask: u8,
    pub reserved_bits: bool,
}

impl AudioEldDescriptor {
    fn parse(raw: &[u8]) -> Self {
        let coding_type = (raw[0] >> ELD_CODING_SHIFT) & ELD_CODING_MASK;
        let lpcm = coding_type == ELD_CODING_LPCM;
        Self {
            coding_type,
            maximum_channels: (raw[0] & ELD_CHANNEL_MASK) + 1,
            rate_mask: raw[1] & ELD_RATE_MASK,
            sample_bits_mask: if lpcm {
                raw[2] & ELD_SAMPLE_BITS_MASK
            } else {
                0
            },
            reserved_bits: raw[0] & ELD_RESERVED_HIGH_BIT != 0
                || raw[1] & !ELD_RATE_MASK != 0
                || (lpcm && raw[2] & !ELD_SAMPLE_BITS_MASK != 0),
        }
    }

    pub fn supports_lpcm(&self, rate: u32, channels: usize, sample_bits: u8) -> bool {
        self.coding_type == ELD_CODING_LPCM
            && !self.reserved_bits
            && channels != 0
            && channels <= usize::from(self.maximum_channels)
            && mask_advertises(&ELD_RATES, rate, self.rate_mask)
            && mask_advertises(&ELD_SAMPLE_BITS, sample_bits, self.sample_bits_mask)
    }
}

/// Bit N of an ELD capability mask advertises entry N of its known value table.
fn mask_advertises<T: PartialEq>(known: &[T], value: T, mask: u8) -> bool {
    known
        .iter()
        .enumerate()
        .any(|(index, entry)| *entry == value && mask & (1 << index) != 0)
}

/// Owns the complete original bytes, including the vendor tail; header fields are read from
/// them. Monitor names are raw bytes, not UTF-8. Zero speaker allocation stays unknown.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioEld {
    bytes: Vec<u8>,
    baseline_bytes: usize,
    descriptors: Vec<AudioEldDescriptor>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioReceiverError {
    InputTooLarge,
    Truncated,
    UnsupportedVersion(u8),
    InvalidBaselineLength,
    InvalidMonitorNameLength,
    NoValidEld,
    JackUnknown,
    JackNotReady,
    UnknownConnection,
    UnknownSpeakers,
    UnknownEdidVersion,
    UnsupportedLpcm,
    InvalidPositions,
    UnsupportedSpeakerPosition(ChannelPosition),
    MissingSpeakerAllocation { required: u8, advertised: u8 },
}

impl fmt::Display for AudioReceiverError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "audio receiver: {self:?}")
    }
}

impl Error for AudioReceiverError {}

/// Exact requested wire precision and named channel order. Construction checks
/// shape only; receiver support is checked by qualify_format against a parsed ELD.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioReceiverFormat {
    rate: u32,
    sample_bits: u8,
    positions: Vec<ChannelPosition>,
}

impl AudioReceiverFormat {
    pub fn new(
        rate: u32,
        positions: &[ChannelPosition],
        sample_bits: u8,
    ) -> Result<Self, AudioReceiverError> {
        if positions.is_empty()
            || positions.len() > MAX_AUDIO_RECEIVER_CHANNELS
            || positions
                .iter()
                .enumerate()
                .any(|(index, position)| positions[..index].contains(position))
        {
            return Err(AudioReceiverError::InvalidPositions);
        }
        if rate == 0 || sample_bits == 0 {
            return Err(AudioReceiverError::UnsupportedLpcm);
        }
        Ok(Self {
            rate,
            sample_bits,
            positions: positions.to_vec(),
        })
    }

    /// Container width alone does not give wire precision: require the driver's nonzero significant
    /// bits, bounded by the container. Float PCM needs explicit conversion elsewhere.
    pub fn from_pcm(config: &AudioPcmAcceptedConfig) -> Result<Self, AudioReceiverError> {
        let container_bits = match config.format {
            AudioPcmFormat::Signed16Le => 16,
            AudioPcmFormat::Signed24Le | AudioPcmFormat::Signed24PackedLe => 24,
            AudioPcmFormat::Signed32Le => 32,
            AudioPcmFormat::FloatLe => return Err(AudioReceiverError::UnsupportedLpcm),
        };
        if config.significant_bits == 0 || config.significant_bits > container_bits {
            return Err(AudioReceiverError::UnsupportedLpcm);
        }
        if config.channels != config.positions.len() {
            return Err(AudioReceiverError::InvalidPositions);
        }
        Self::new(
            config.rate,
            &config.positions,
            config.significant_bits as u8,
        )
    }

    pub const fn rate(&self) -> u32 {
        self.rate
    }

    pub const fn sample_bits(&self) -> u8 {
        self.sample_bits
    }

    pub fn positions(&self) -> &[ChannelPosition] {
        &self.positions
    }
}

impl AudioEld {
    pub fn parse(input: &[u8]) -> Result<Self, AudioReceiverError> {
        if input.len() > MAX_AUDIO_ELD_BYTES {
            return Err(AudioReceiverError::InputTooLarge);
        }
        if input.len() < ELD_FIXED_BYTES {
            return Err(AudioReceiverError::Truncated);
        }
        let version = input[ELD_VERSION_OFFSET] >> ELD_VERSION_SHIFT;
        if version != ELD_VERSION_STANDARD && version != ELD_VERSION_PARTIAL {
            return Err(AudioReceiverError::UnsupportedVersion(version));
        }
        let baseline_bytes =
            ELD_HEADER_BYTES + usize::from(input[ELD_BASELINE_LENGTH_OFFSET]) * ELD_HEADER_BYTES;
        if baseline_bytes < ELD_FIXED_BYTES || baseline_bytes > input.len() {
            return Err(AudioReceiverError::InvalidBaselineLength);
        }
        let name_bytes = usize::from(input[ELD_NAME_EDID_OFFSET] & ELD_NAME_MASK);
        if name_bytes > MAX_AUDIO_ELD_MONITOR_NAME {
            return Err(AudioReceiverError::InvalidMonitorNameLength);
        }
        let count = usize::from(input[ELD_COUNT_CONNECTION_OFFSET] >> ELD_DESCRIPTOR_COUNT_SHIFT);
        let start = ELD_FIXED_BYTES + name_bytes;
        let end = start + count * ELD_DESCRIPTOR_BYTES;
        if end > baseline_bytes {
            return Err(AudioReceiverError::Truncated);
        }
        Ok(Self {
            bytes: input.to_vec(),
            baseline_bytes,
            descriptors: input[start..end]
                .chunks_exact(ELD_DESCRIPTOR_BYTES)
                .map(AudioEldDescriptor::parse)
                .collect(),
        })
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn monitor_name_bytes(&self) -> &[u8] {
        let length = usize::from(self.bytes[ELD_NAME_EDID_OFFSET] & ELD_NAME_MASK);
        &self.bytes[ELD_FIXED_BYTES..ELD_FIXED_BYTES + length]
    }

    pub fn descriptors(&self) -> &[AudioEldDescriptor] {
        &self.descriptors
    }

    pub fn connection(&self) -> AudioReceiverConnection {
        match (self.bytes[ELD_COUNT_CONNECTION_OFFSET] >> ELD_CONNECTION_SHIFT)
            & ELD_CONNECTION_MASK
        {
            0 => AudioReceiverConnection::Hdmi,
            1 => AudioReceiverConnection::DisplayPort,
            other => AudioReceiverConnection::Unknown(other),
        }
    }

    pub fn speaker_allocation(&self) -> u8 {
        self.bytes[ELD_SPEAKERS_OFFSET] & ELD_SPEAKER_MASK
    }

    pub fn version(&self) -> u8 {
        self.bytes[ELD_VERSION_OFFSET] >> ELD_VERSION_SHIFT
    }

    pub fn edid_version(&self) -> u8 {
        self.bytes[ELD_NAME_EDID_OFFSET] >> ELD_EDID_SHIFT
    }

    pub fn vendor_bytes(&self) -> &[u8] {
        &self.bytes[self.baseline_bytes..]
    }

    pub fn port_id(&self) -> u64 {
        u64::from_le_bytes(self.field(ELD_PORT_OFFSET))
    }

    pub fn manufacturer_id(&self) -> u16 {
        u16::from_le_bytes(self.field(ELD_MANUFACTURER_OFFSET))
    }

    pub fn product_id(&self) -> u16 {
        u16::from_le_bytes(self.field(ELD_PRODUCT_OFFSET))
    }

    pub fn advertised_sync_delay_milliseconds(&self) -> u16 {
        u16::from(self.bytes[ELD_SYNC_DELAY_OFFSET]) * ELD_SYNC_DELAY_MILLISECONDS
    }

    /// Fixed-size header field; parse guarantees ELD_FIXED_BYTES are present.
    fn field<const N: usize>(&self, offset: usize) -> [u8; N] {
        let mut bytes = [0; N];
        bytes.copy_from_slice(&self.bytes[offset..offset + N]);
        bytes
    }

    /// Speaker bits are CEA positions, not ALSA aliases; side channels are refused, rear-center
    /// uses its own bit. The native PCM map must match this caller order before playback.
    pub fn qualify_format(
        &self,
        format: &AudioReceiverFormat,
    ) -> Result<usize, AudioReceiverError> {
        let mut required = 0;
        for position in format.positions() {
            required |= match position {
                ChannelPosition::FrontLeft | ChannelPosition::FrontRight => ELD_FRONT_PAIR,
                ChannelPosition::FrontCenter => ELD_FRONT_CENTER,
                ChannelPosition::LowFrequency => ELD_LOW_FREQUENCY,
                ChannelPosition::RearLeft | ChannelPosition::RearRight => ELD_REAR_PAIR,
                ChannelPosition::RearLeftCenter | ChannelPosition::RearRightCenter => {
                    ELD_REAR_CENTER_PAIR
                }
                ChannelPosition::SideLeft | ChannelPosition::SideRight => {
                    return Err(AudioReceiverError::UnsupportedSpeakerPosition(*position));
                }
            };
        }
        let descriptor = self.qualify_lpcm(
            format.rate(),
            format.positions().len(),
            format.sample_bits(),
        )?;
        let advertised = self.speaker_allocation();
        if advertised & required != required {
            return Err(AudioReceiverError::MissingSpeakerAllocation {
                required,
                advertised,
            });
        }
        Ok(descriptor)
    }

    /// Index of the first descriptor advertising this LPCM shape; partial ELDs never qualify.
    pub fn qualify_lpcm(
        &self,
        rate: u32,
        channels: usize,
        sample_bits: u8,
    ) -> Result<usize, AudioReceiverError> {
        if self.version() != ELD_VERSION_STANDARD {
            return Err(AudioReceiverError::UnsupportedVersion(self.version()));
        }
        if self.edid_version() > ELD_MAX_KNOWN_EDID_VERSION {
            return Err(AudioReceiverError::UnknownEdidVersion);
        }
        if matches!(self.connection(), AudioReceiverConnection::Unknown(_)) {
            return Err(AudioReceiverError::UnknownConnection);
        }
        if self.speaker_allocation() == 0 {
            return Err(AudioReceiverError::UnknownSpeakers);
        }
        self.descriptors
            .iter()
            .position(|descriptor| descriptor.supports_lpcm(rate, channels, sample_bits))
            .ok_or(AudioReceiverError::UnsupportedLpcm)
    }
}

/// HDA jack false means monitor-absent OR invalid ELD, not proof of unplug. The original control
/// observation is kept on parse failure. Query again after events.
#[derive(Clone, Debug)]
pub struct AudioReceiverObservation {
    control: AudioControlEldObservation,
    parsed: Result<Option<AudioEld>, AudioReceiverError>,
}

impl AudioReceiverObservation {
    pub fn from_control(control: AudioControlEldObservation) -> Self {
        let parsed = if control.bytes().is_empty() {
            Ok(None)
        } else {
            AudioEld::parse(control.bytes()).map(Some)
        };
        Self { control, parsed }
    }

    pub fn control(&self) -> &AudioControlEldObservation {
        &self.control
    }

    pub fn eld(&self) -> Result<Option<&AudioEld>, AudioReceiverError> {
        self.parsed
            .as_ref()
            .map(Option::as_ref)
            .map_err(|error| *error)
    }

    /// The parsed ELD, only when the jack reports present and the ELD parsed.
    pub fn ready_eld(&self) -> Result<&AudioEld, AudioReceiverError> {
        match self.control.jack_present() {
            None => Err(AudioReceiverError::JackUnknown),
            Some(false) => Err(AudioReceiverError::JackNotReady),
            Some(true) => self.eld()?.ok_or(AudioReceiverError::NoValidEld),
        }
    }

    /// Descriptor index for this ELD only; a match reserves no receiver and certifies no playback.
    pub fn qualify_format(
        &self,
        format: &AudioReceiverFormat,
    ) -> Result<usize, AudioReceiverError> {
        self.ready_eld()?.qualify_format(format)
    }
}
