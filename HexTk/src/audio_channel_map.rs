//! Module: hex_toolkit::audio_channel_map
//! Purpose: Parse ALSA channel-map TLV metadata into owned identities.
//! Created: 2026-10-05
//! Architecture: Safe sound/tlv.h and sound/asound.h metadata parser; preserves native
//! map order/flags without opening devices or inferring routes.
use crate::audio_device::{MAX_AUDIO_CONTROL_TLV_BYTES, MAX_AUDIO_CONTROL_VALUES};
use std::error::Error;
use std::fmt;

/// Maximum complete input size, including the top-level TLV header.
pub const MAX_AUDIO_CHANNEL_MAP_TLV_BYTES: usize = MAX_AUDIO_CONTROL_TLV_BYTES;
/// Maximum positions in one advertised map; PCM session limits remain separate.
pub const MAX_AUDIO_CHANNEL_MAP_CHANNELS: usize = MAX_AUDIO_CONTROL_VALUES;
/// Maximum map declarations retained from one catalog.
pub const MAX_AUDIO_CHANNEL_MAPS: usize = 64;
/// Native ALSA mask separating position codes from their flag bits.
pub const AUDIO_CHANNEL_MAP_POSITION_MASK: u32 = 0xffff;
/// Native ALSA flag declaring phase inversion for this channel position.
pub const AUDIO_CHANNEL_MAP_PHASE_INVERSE: u32 = 1 << 16;
/// Native ALSA flag declaring a driver-specific position-code namespace.
pub const AUDIO_CHANNEL_MAP_DRIVER_SPECIFIC: u32 = 2 << 16;

const TLV_WORD_BYTES: usize = size_of::<u32>();
const TLV_HEADER_WORDS: usize = 2;
const TLV_KIND_CONTAINER: u32 = 0;
const TLV_KIND_FIXED: u32 = 0x101;
const TLV_KIND_VARIABLE: u32 = 0x102;
const TLV_KIND_PAIRED: u32 = 0x103;
const KNOWN_POSITION_FLAGS: u32 =
    AUDIO_CHANNEL_MAP_PHASE_INVERSE | AUDIO_CHANNEL_MAP_DRIVER_SPECIFIC;

/// A malformed or unsupported caller-supplied metadata catalog. Offsets are word offsets of
/// the offending header in the complete input; bytes is the declared payload length.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioChannelMapError {
    /// Input, including headers, exceeds MAX_AUDIO_CHANNEL_MAP_TLV_BYTES.
    InputTooLarge,
    TruncatedHeader {
        word_offset: usize,
    },
    LengthNotWordAligned {
        word_offset: usize,
        bytes: u32,
    },
    /// A declared payload exceeds its parent or trailing words remain at the root.
    LengthMismatch {
        word_offset: usize,
        bytes: u32,
    },
    /// The parser accepts only channel-map records and one root container.
    UnsupportedTlv {
        kind: u32,
        word_offset: usize,
    },
    /// Containers below the root are unsupported.
    NestedContainer {
        word_offset: usize,
    },
    /// A map has zero positions or exceeds MAX_AUDIO_CHANNEL_MAP_CHANNELS.
    InvalidChannelCount {
        channels: usize,
    },
    /// The container declares more than MAX_AUDIO_CHANNEL_MAPS maps; offset is the first extra.
    TooManyMaps {
        word_offset: usize,
    },
}

impl fmt::Display for AudioChannelMapError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "audio channel-map metadata error: {self:?}")
    }
}

impl Error for AudioChannelMapError {}

/// Driver-declared permutation category, not a selected channel arrangement. The parser
/// performs no swaps for Variable or Paired maps.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioChannelMapKind {
    Fixed,
    Variable,
    Paired,
}

impl AudioChannelMapKind {
    /// Return the exact supported ALSA TLV type code.
    pub const fn tlv_type(self) -> u32 {
        match self {
            Self::Fixed => TLV_KIND_FIXED,
            Self::Variable => TLV_KIND_VARIABLE,
            Self::Paired => TLV_KIND_PAIRED,
        }
    }
}

/// Standard ALSA position identities (sound/asound.h numbering). Metadata only, never proof of an
/// audible route; driver-specific and future codes stay raw.
#[repr(u16)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioChannelMapStandardPosition {
    Unknown = 0,
    /// Not applicable or silent, as declared by the driver.
    NotApplicable = 1,
    Mono = 2,
    FrontLeft = 3,
    FrontRight = 4,
    RearLeft = 5,
    RearRight = 6,
    FrontCenter = 7,
    /// Low-frequency effects.
    LowFrequency = 8,
    SideLeft = 9,
    SideRight = 10,
    RearCenter = 11,
    FrontLeftCenter = 12,
    FrontRightCenter = 13,
    RearLeftCenter = 14,
    RearRightCenter = 15,
    FrontLeftWide = 16,
    FrontRightWide = 17,
    FrontLeftHigh = 18,
    FrontCenterHigh = 19,
    FrontRightHigh = 20,
    TopCenter = 21,
    TopFrontLeft = 22,
    TopFrontRight = 23,
    TopFrontCenter = 24,
    TopRearLeft = 25,
    TopRearRight = 26,
    TopRearCenter = 27,
    TopFrontLeftCenter = 28,
    TopFrontRightCenter = 29,
    TopSideLeft = 30,
    TopSideRight = 31,
    LeftLowFrequency = 32,
    RightLowFrequency = 33,
    BottomCenter = 34,
    BottomLeftCenter = 35,
    BottomRightCenter = 36,
}

/// Standard positions indexed by their native code.
const STANDARD_POSITIONS: [AudioChannelMapStandardPosition; 37] = {
    use AudioChannelMapStandardPosition::*;
    [
        Unknown,
        NotApplicable,
        Mono,
        FrontLeft,
        FrontRight,
        RearLeft,
        RearRight,
        FrontCenter,
        LowFrequency,
        SideLeft,
        SideRight,
        RearCenter,
        FrontLeftCenter,
        FrontRightCenter,
        RearLeftCenter,
        RearRightCenter,
        FrontLeftWide,
        FrontRightWide,
        FrontLeftHigh,
        FrontCenterHigh,
        FrontRightHigh,
        TopCenter,
        TopFrontLeft,
        TopFrontRight,
        TopFrontCenter,
        TopRearLeft,
        TopRearRight,
        TopRearCenter,
        TopFrontLeftCenter,
        TopFrontRightCenter,
        TopSideLeft,
        TopSideRight,
        LeftLowFrequency,
        RightLowFrequency,
        BottomCenter,
        BottomLeftCenter,
        BottomRightCenter,
    ]
};

/// One losslessly preserved external position word, including all flag bits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioChannelMapPosition {
    raw: u32,
}

impl AudioChannelMapPosition {
    /// Preserve any external word without rejecting future or driver-specific codes.
    pub const fn from_raw(raw: u32) -> Self {
        Self { raw }
    }

    pub const fn raw(self) -> u32 {
        self.raw
    }

    /// Return the driver's low sixteen-bit position identity, excluding flags.
    pub const fn position_code(self) -> u16 {
        (self.raw & AUDIO_CHANNEL_MAP_POSITION_MASK) as u16
    }

    /// Whether the driver declares this channel phase inverted; samples are never inverted.
    pub const fn phase_inverted(self) -> bool {
        self.raw & AUDIO_CHANNEL_MAP_PHASE_INVERSE != 0
    }

    pub const fn driver_specific(self) -> bool {
        self.raw & AUDIO_CHANNEL_MAP_DRIVER_SPECIFIC != 0
    }

    /// Preserve flag bits that this parser does not interpret.
    pub const fn unknown_flags(self) -> u32 {
        self.raw & !(AUDIO_CHANNEL_MAP_POSITION_MASK | KNOWN_POSITION_FLAGS)
    }

    /// Recognizes a standard identity only when code and flag semantics are known; driver-specific,
    /// unknown-flag and future codes return None. Phase inversion is kept separately.
    pub fn standard_position(self) -> Option<AudioChannelMapStandardPosition> {
        if self.driver_specific() || self.unknown_flags() != 0 {
            return None;
        }
        STANDARD_POSITIONS
            .get(usize::from(self.position_code()))
            .copied()
    }
}

/// One owned channel-map declaration in exact native position-word order. Unknown, silent,
/// driver-specific and duplicate positions remain represented.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioChannelMap {
    kind: AudioChannelMapKind,
    positions: Vec<AudioChannelMapPosition>,
}

impl AudioChannelMap {
    pub const fn kind(&self) -> AudioChannelMapKind {
        self.kind
    }

    pub fn positions(&self) -> &[AudioChannelMapPosition] {
        &self.positions
    }

    pub fn channel_count(&self) -> usize {
        self.positions.len()
    }
}

/// Owned declarations from one exact top-level channel-map TLV, parsed from caller
/// metadata. Not proof a card or PCM session accepts them.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioChannelMapCatalog {
    maps: Vec<AudioChannelMap>,
}

impl AudioChannelMapCatalog {
    /// Parses one map or a root container of at most 64 maps; lengths exclude the two-word header,
    /// whole words only. Maps hold 1..=128 positions; input is at most 4096 bytes.
    pub fn from_tlv(words: &[u32]) -> Result<Self, AudioChannelMapError> {
        if words.len() > MAX_AUDIO_CHANNEL_MAP_TLV_BYTES / TLV_WORD_BYTES {
            return Err(AudioChannelMapError::InputTooLarge);
        }
        let root = record_at(words, 0, words.len())?;
        if root.end != words.len() {
            let bytes = words[1];
            return Err(AudioChannelMapError::LengthMismatch {
                word_offset: 0,
                bytes,
            });
        }
        let mut maps = Vec::new();
        if root.kind == TLV_KIND_CONTAINER {
            let mut offset = root.payload;
            while offset < root.end {
                if maps.len() == MAX_AUDIO_CHANNEL_MAPS {
                    return Err(AudioChannelMapError::TooManyMaps {
                        word_offset: offset,
                    });
                }
                let record = record_at(words, offset, root.end)?;
                maps.push(parse_map(words, record, offset)?);
                offset = record.end;
            }
        } else {
            maps.push(parse_map(words, root, 0)?);
        }
        Ok(Self { maps })
    }

    pub fn maps(&self) -> &[AudioChannelMap] {
        &self.maps
    }
}

#[derive(Clone, Copy)]
struct TlvRecord {
    kind: u32,
    payload: usize,
    end: usize,
}

/// Read the type/length header at offset and check that its payload fits in the parent.
fn record_at(
    words: &[u32],
    offset: usize,
    parent_end: usize,
) -> Result<TlvRecord, AudioChannelMapError> {
    let payload = offset + TLV_HEADER_WORDS;
    if payload > parent_end {
        return Err(AudioChannelMapError::TruncatedHeader {
            word_offset: offset,
        });
    }
    let bytes = words[offset + 1];
    if bytes as usize % TLV_WORD_BYTES != 0 {
        return Err(AudioChannelMapError::LengthNotWordAligned {
            word_offset: offset,
            bytes,
        });
    }
    let end = payload + bytes as usize / TLV_WORD_BYTES;
    if end > parent_end {
        return Err(AudioChannelMapError::LengthMismatch {
            word_offset: offset,
            bytes,
        });
    }
    Ok(TlvRecord {
        kind: words[offset],
        payload,
        end,
    })
}

fn parse_map(
    words: &[u32],
    record: TlvRecord,
    offset: usize,
) -> Result<AudioChannelMap, AudioChannelMapError> {
    let kind = match record.kind {
        TLV_KIND_FIXED => AudioChannelMapKind::Fixed,
        TLV_KIND_VARIABLE => AudioChannelMapKind::Variable,
        TLV_KIND_PAIRED => AudioChannelMapKind::Paired,
        TLV_KIND_CONTAINER => {
            return Err(AudioChannelMapError::NestedContainer {
                word_offset: offset,
            });
        }
        kind => {
            return Err(AudioChannelMapError::UnsupportedTlv {
                kind,
                word_offset: offset,
            });
        }
    };
    let raw = &words[record.payload..record.end];
    if raw.is_empty() || raw.len() > MAX_AUDIO_CHANNEL_MAP_CHANNELS {
        return Err(AudioChannelMapError::InvalidChannelCount {
            channels: raw.len(),
        });
    }
    let positions = raw
        .iter()
        .copied()
        .map(AudioChannelMapPosition::from_raw)
        .collect();
    Ok(AudioChannelMap { kind, positions })
}
