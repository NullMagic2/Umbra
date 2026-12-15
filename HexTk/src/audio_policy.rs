//! Module: hex_toolkit::audio_policy
//! Purpose: Own versioned direct-device audio preferences keyed by physical identity.
//! Created: 2026-10-24
//! Architecture: Pure data encoding and explicit inventory resolution sit above
//! audio_inventory and audio_pcm. Parsing never reads files, opens devices, applies
//! controls, starts capture or chooses a substitute device.

use crate::audio::{ChannelPosition, SoundMode, Volume};
use crate::audio_inventory::{
    AudioInventory, AudioInventoryEndpointToken, AudioInventoryError, AudioPhysicalIdentity,
};
use crate::audio_pcm::{
    AudioPcmAccess, AudioPcmDirection, AudioPcmEndpoint, AudioPcmFormat, AudioPcmRequest,
    MAX_AUDIO_PCM_DEVICE_INDEX,
};
use std::error::Error;
use std::fmt;

pub const AUDIO_POLICY_VERSION: u16 = 3;
const AUDIO_POLICY_CANONICAL_VERSION: u16 = 1;
const POLICY_LEGACY_POSITION_COUNT: usize = 8;
pub const MAX_AUDIO_POLICY_RECORDS: usize = 128;
pub const MAX_AUDIO_POLICY_BYTES: usize = 1_048_576;
const POLICY_MAGIC: &[u8; 8] = b"HEXAPOL\0";
const IDENTITY_USB_SERIAL: u8 = 1;
const IDENTITY_USB_TOPOLOGY: u8 = 2;
const IDENTITY_PCI_TOPOLOGY: u8 = 3;
const DIRECTION_PLAYBACK: u8 = 0;
const DIRECTION_CAPTURE: u8 = 1;
const MODES: [SoundMode; 3] = [
    SoundMode::Stereo,
    SoundMode::Surround51,
    SoundMode::Surround71,
];

const FORMATS: [AudioPcmFormat; 5] = [
    AudioPcmFormat::FloatLe,
    AudioPcmFormat::Signed16Le,
    AudioPcmFormat::Signed32Le,
    AudioPcmFormat::Signed24Le,
    AudioPcmFormat::Signed24PackedLe,
];

const ACCESSES: [AudioPcmAccess; 3] = [
    AudioPcmAccess::RwInterleaved,
    AudioPcmAccess::RwNonInterleaved,
    AudioPcmAccess::MmapInterleaved,
];

/// Encoded position tags index this table, which lists every ChannelPosition; versions before
/// 3 use only the first eight.
const POSITIONS: [ChannelPosition; 10] = [
    ChannelPosition::FrontLeft,
    ChannelPosition::FrontRight,
    ChannelPosition::FrontCenter,
    ChannelPosition::LowFrequency,
    ChannelPosition::RearLeft,
    ChannelPosition::RearRight,
    ChannelPosition::SideLeft,
    ChannelPosition::SideRight,
    ChannelPosition::RearLeftCenter,
    ChannelPosition::RearRightCenter,
];

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AudioPolicyChannel {
    pub position: ChannelPosition,
    pub volume: Volume,
    pub muted: bool,
}

/// Gains are normalized linear software gains, never hardware dB or PulseAudio percentages.
/// Positions keep exact PCM slot order. A saved capture direction never permits recording.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioPolicyRecord {
    pub identity: AudioPhysicalIdentity,
    pub device_index: u32,
    pub direction: AudioPcmDirection,
    pub mode: SoundMode,
    pub positions: Vec<ChannelPosition>,
    pub format: AudioPcmFormat,
    pub access: AudioPcmAccess,
    pub rate: u32,
    pub period_frames: usize,
    pub buffer_frames: usize,
    pub master_volume: Volume,
    pub master_muted: bool,
    pub channels: Vec<AudioPolicyChannel>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPolicyIdentityConsent {
    PhysicalOnly,
    AllowLocation,
}

impl AudioPolicyRecord {
    /// Requires a valid identity and PCM request, and one channel entry per listed position.
    pub fn validate(&self) -> Result<(), AudioPolicyError> {
        self.identity
            .validate()
            .map_err(AudioPolicyError::Inventory)?;
        let channels_match = self.channels.len() == self.positions.len()
            && self.channels.iter().enumerate().all(|(index, channel)| {
                self.positions.contains(&channel.position)
                    && !self.channels[..index]
                        .iter()
                        .any(|old| old.position == channel.position)
            });
        if self.device_index > MAX_AUDIO_PCM_DEVICE_INDEX || !channels_match {
            return Err(AudioPolicyError::InvalidPreference);
        }
        self.pcm_request().map(drop)
    }

    pub fn mode_for_positions(
        positions: &[ChannelPosition],
    ) -> Result<SoundMode, AudioPolicyError> {
        MODES
            .into_iter()
            .find(|mode| mode.accepts_positions(positions))
            .ok_or(AudioPolicyError::InvalidPreference)
    }

    pub fn pcm_request(&self) -> Result<AudioPcmRequest, AudioPolicyError> {
        if Self::mode_for_positions(&self.positions)? != self.mode {
            return Err(AudioPolicyError::InvalidPreference);
        }
        let request = AudioPcmRequest {
            format: self.format,
            rate: self.rate,
            positions: self.positions.clone(),
            period_frames: self.period_frames,
            buffer_frames: self.buffer_frames,
        };
        request
            .validate()
            .map_err(|_| AudioPolicyError::InvalidPreference)?;
        Ok(request)
    }

    pub fn resolve(
        &self,
        inventory: &AudioInventory,
        consent: AudioPolicyIdentityConsent,
    ) -> Result<AudioInventoryEndpointToken, AudioPolicyError> {
        self.validate()?;
        let card = match consent {
            AudioPolicyIdentityConsent::PhysicalOnly => inventory.match_identity(&self.identity),
            AudioPolicyIdentityConsent::AllowLocation => {
                inventory.match_identity_at_location(&self.identity)
            }
        }
        .map_err(AudioPolicyError::Inventory)?;
        inventory
            .select_endpoint(AudioPcmEndpoint {
                card_index: card.card_index(),
                device_index: self.device_index,
                direction: self.direction,
            })
            .map_err(AudioPolicyError::Inventory)
    }
}

/// One document owns at most one preference per identity. Edits return a fresh validated
/// document, leaving the previous intact; missing or ambiguous matches keep preferences.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioPolicyDocument {
    records: Vec<AudioPolicyRecord>,
}

#[derive(Debug)]
pub enum AudioPolicyError {
    InputTooLarge,
    TooManyRecords,
    Truncated,
    InvalidSignature,
    UnsupportedVersion { version: u16 },
    UnknownTag,
    InvalidBoolean,
    InvalidUtf8,
    InvalidPreference,
    DuplicateIdentity,
    LengthMismatch,
    Inventory(AudioInventoryError),
}

impl fmt::Display for AudioPolicyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Inventory(source) => write!(formatter, "audio policy identity: {source}"),
            other => write!(formatter, "audio policy: {other:?}"),
        }
    }
}

impl Error for AudioPolicyError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Inventory(source) => Some(source),
            _ => None,
        }
    }
}

impl AudioPolicyDocument {
    pub fn new(records: &[AudioPolicyRecord]) -> Result<Self, AudioPolicyError> {
        validate_records(records)?;
        Ok(Self {
            records: records.to_vec(),
        })
    }

    pub fn records(&self) -> &[AudioPolicyRecord] {
        &self.records
    }

    pub fn with_record(&self, record: &AudioPolicyRecord) -> Result<Self, AudioPolicyError> {
        record.validate()?;
        let mut records = self.records.clone();
        match records
            .iter()
            .position(|old| old.identity == record.identity)
        {
            Some(index) => records[index] = record.clone(),
            None if records.len() < MAX_AUDIO_POLICY_RECORDS => records.push(record.clone()),
            None => return Err(AudioPolicyError::TooManyRecords),
        }
        Ok(Self { records })
    }

    pub fn without_identity(&self, identity: &AudioPhysicalIdentity) -> Self {
        Self {
            records: self
                .records
                .iter()
                .filter(|record| &record.identity != identity)
                .cloned()
                .collect(),
        }
    }

    /// Version 3 little-endian: magic, u16 version/count, u32 length-prefixed records.
    /// Records are validated, so every count, length and frame value fits its field.
    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = POLICY_MAGIC.to_vec();
        bytes.extend_from_slice(&AUDIO_POLICY_VERSION.to_le_bytes());
        bytes.extend_from_slice(&(self.records.len() as u16).to_le_bytes());
        for record in &self.records {
            let body = encode_record(record);
            bytes.extend_from_slice(&(body.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&body);
        }
        bytes
    }

    /// Decodes versions 1-3; unknown tags, bad booleans, duplicates or trailing data reject.
    pub fn decode(input: &[u8]) -> Result<Self, AudioPolicyError> {
        if input.len() > MAX_AUDIO_POLICY_BYTES {
            return Err(AudioPolicyError::InputTooLarge);
        }
        let mut cursor = Cursor::new(input);
        if cursor.take(POLICY_MAGIC.len())? != POLICY_MAGIC {
            return Err(AudioPolicyError::InvalidSignature);
        }
        let version = cursor.u16()?;
        if !(AUDIO_POLICY_CANONICAL_VERSION..=AUDIO_POLICY_VERSION).contains(&version) {
            return Err(AudioPolicyError::UnsupportedVersion { version });
        }
        let count = usize::from(cursor.u16()?);
        if count > MAX_AUDIO_POLICY_RECORDS {
            return Err(AudioPolicyError::TooManyRecords);
        }
        let mut records = Vec::with_capacity(count);
        for _ in 0..count {
            let length = cursor.u32()? as usize;
            let mut record_cursor = Cursor::new(cursor.take(length)?);
            records.push(decode_record(&mut record_cursor, version)?);
            record_cursor.finish()?;
        }
        cursor.finish()?;
        validate_records(&records)?;
        Ok(Self { records })
    }
}

fn validate_records(records: &[AudioPolicyRecord]) -> Result<(), AudioPolicyError> {
    if records.len() > MAX_AUDIO_POLICY_RECORDS {
        return Err(AudioPolicyError::TooManyRecords);
    }
    for (index, record) in records.iter().enumerate() {
        record.validate()?;
        if records[..index]
            .iter()
            .any(|old| old.identity == record.identity)
        {
            return Err(AudioPolicyError::DuplicateIdentity);
        }
    }
    Ok(())
}

fn encode_record(record: &AudioPolicyRecord) -> Vec<u8> {
    let (tag, vendor, product, text) = match &record.identity {
        AudioPhysicalIdentity::UsbSerial {
            vendor,
            product,
            serial,
        } => (IDENTITY_USB_SERIAL, *vendor, *product, serial),
        AudioPhysicalIdentity::UsbTopology {
            vendor,
            product,
            device_path,
        } => (IDENTITY_USB_TOPOLOGY, *vendor, *product, device_path),
        AudioPhysicalIdentity::PciTopology {
            vendor,
            device,
            device_path,
        } => (IDENTITY_PCI_TOPOLOGY, *vendor, *device, device_path),
    };
    let mut bytes = vec![tag];
    bytes.extend_from_slice(&vendor.to_le_bytes());
    bytes.extend_from_slice(&product.to_le_bytes());
    bytes.extend_from_slice(&(text.len() as u16).to_le_bytes());
    bytes.extend_from_slice(text.as_bytes());
    bytes.extend_from_slice(&record.device_index.to_le_bytes());
    bytes.push(match record.direction {
        AudioPcmDirection::Playback => DIRECTION_PLAYBACK,
        AudioPcmDirection::Capture => DIRECTION_CAPTURE,
    });
    bytes.push(record.mode.channels().len() as u8);
    bytes.push(record.positions.len() as u8);
    bytes.extend(
        record
            .positions
            .iter()
            .map(|position| position_tag(*position)),
    );
    for value in [
        record.format.native_identity(),
        record.access.native_identity(),
        record.rate,
        record.period_frames as u32,
        record.buffer_frames as u32,
        record.master_volume.value().to_bits(),
    ] {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes.push(u8::from(record.master_muted));
    bytes.push(record.channels.len() as u8);
    for channel in &record.channels {
        bytes.push(position_tag(channel.position));
        bytes.extend_from_slice(&channel.volume.value().to_bits().to_le_bytes());
        bytes.push(u8::from(channel.muted));
    }
    bytes
}

/// Version 1 stores no positions and implies the mode's canonical order.
fn decode_record(
    cursor: &mut Cursor<'_>,
    version: u16,
) -> Result<AudioPolicyRecord, AudioPolicyError> {
    let identity = decode_identity(cursor)?;
    let device_index = cursor.u32()?;
    let direction = match cursor.byte()? {
        DIRECTION_PLAYBACK => AudioPcmDirection::Playback,
        DIRECTION_CAPTURE => AudioPcmDirection::Capture,
        _ => return Err(AudioPolicyError::UnknownTag),
    };
    let mode_channels = usize::from(cursor.byte()?);
    let mode = MODES
        .into_iter()
        .find(|mode| mode.channels().len() == mode_channels)
        .ok_or(AudioPolicyError::UnknownTag)?;
    let positions = if version == AUDIO_POLICY_CANONICAL_VERSION {
        mode.channels().to_vec()
    } else {
        cursor.expect_count(mode_channels)?;
        (0..mode_channels)
            .map(|_| decode_position(cursor, version))
            .collect::<Result<Vec<_>, _>>()?
    };
    let format_tag = cursor.u32()?;
    let format = FORMATS
        .into_iter()
        .find(|format| format.native_identity() == format_tag)
        .ok_or(AudioPolicyError::UnknownTag)?;
    let access_tag = cursor.u32()?;
    let access = ACCESSES
        .into_iter()
        .find(|access| access.native_identity() == access_tag)
        .ok_or(AudioPolicyError::UnknownTag)?;
    let rate = cursor.u32()?;
    let period_frames = cursor.u32()? as usize;
    let buffer_frames = cursor.u32()? as usize;
    let master_volume = decode_volume(cursor)?;
    let master_muted = cursor.boolean()?;
    cursor.expect_count(mode_channels)?;
    let mut channels = Vec::with_capacity(mode_channels);
    for _ in 0..mode_channels {
        channels.push(AudioPolicyChannel {
            position: decode_position(cursor, version)?,
            volume: decode_volume(cursor)?,
            muted: cursor.boolean()?,
        });
    }
    Ok(AudioPolicyRecord {
        identity,
        device_index,
        direction,
        mode,
        positions,
        format,
        access,
        rate,
        period_frames,
        buffer_frames,
        master_volume,
        master_muted,
        channels,
    })
}

fn decode_identity(cursor: &mut Cursor<'_>) -> Result<AudioPhysicalIdentity, AudioPolicyError> {
    let tag = cursor.byte()?;
    let vendor = cursor.u16()?;
    let product = cursor.u16()?;
    let length = usize::from(cursor.u16()?);
    let text = std::str::from_utf8(cursor.take(length)?)
        .map_err(|_| AudioPolicyError::InvalidUtf8)?
        .to_owned();
    match tag {
        IDENTITY_USB_SERIAL => Ok(AudioPhysicalIdentity::UsbSerial {
            vendor,
            product,
            serial: text,
        }),
        IDENTITY_USB_TOPOLOGY => Ok(AudioPhysicalIdentity::UsbTopology {
            vendor,
            product,
            device_path: text,
        }),
        IDENTITY_PCI_TOPOLOGY => Ok(AudioPhysicalIdentity::PciTopology {
            vendor,
            device: product,
            device_path: text,
        }),
        _ => Err(AudioPolicyError::UnknownTag),
    }
}

fn decode_position(
    cursor: &mut Cursor<'_>,
    version: u16,
) -> Result<ChannelPosition, AudioPolicyError> {
    let index = usize::from(cursor.byte()?);
    if version < AUDIO_POLICY_VERSION && index >= POLICY_LEGACY_POSITION_COUNT {
        return Err(AudioPolicyError::UnknownTag);
    }
    POSITIONS
        .get(index)
        .copied()
        .ok_or(AudioPolicyError::UnknownTag)
}

fn decode_volume(cursor: &mut Cursor<'_>) -> Result<Volume, AudioPolicyError> {
    Volume::new(f32::from_bits(cursor.u32()?)).map_err(|_| AudioPolicyError::InvalidPreference)
}

fn position_tag(position: ChannelPosition) -> u8 {
    POSITIONS
        .iter()
        .position(|value| *value == position)
        .unwrap_or_default() as u8
}

struct Cursor<'a> {
    input: &'a [u8],
    offset: usize,
}

impl<'a> Cursor<'a> {
    fn new(input: &'a [u8]) -> Self {
        Self { input, offset: 0 }
    }

    fn finish(&self) -> Result<(), AudioPolicyError> {
        if self.offset == self.input.len() {
            Ok(())
        } else {
            Err(AudioPolicyError::LengthMismatch)
        }
    }

    fn take(&mut self, length: usize) -> Result<&'a [u8], AudioPolicyError> {
        let end = self.offset.saturating_add(length);
        let bytes = self
            .input
            .get(self.offset..end)
            .ok_or(AudioPolicyError::Truncated)?;
        self.offset = end;
        Ok(bytes)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], AudioPolicyError> {
        self.take(N)?
            .try_into()
            .map_err(|_| AudioPolicyError::Truncated)
    }

    fn byte(&mut self) -> Result<u8, AudioPolicyError> {
        Ok(self.array::<1>()?[0])
    }

    fn u16(&mut self) -> Result<u16, AudioPolicyError> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    fn u32(&mut self) -> Result<u32, AudioPolicyError> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn boolean(&mut self) -> Result<bool, AudioPolicyError> {
        match self.byte()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(AudioPolicyError::InvalidBoolean),
        }
    }

    fn expect_count(&mut self, count: usize) -> Result<(), AudioPolicyError> {
        if usize::from(self.byte()?) == count {
            Ok(())
        } else {
            Err(AudioPolicyError::InvalidPreference)
        }
    }
}
