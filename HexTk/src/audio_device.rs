//! Module: hex_toolkit::audio_device
//! Purpose: Expose safe, explicitly selected native ALSA control operations.
//! Created: 2026-10-05
//! Architecture: Safe explicit controls delegate to private Linux UAPI.
//! Potentially blocking calls belong on a control worker, outside UI/sample paths.
mod linux_uapi;

use crate::audio::ChannelPosition;
use crate::audio_channel_map::{
    AudioChannelMapCatalog, AudioChannelMapError, AudioChannelMapPosition,
};
use crate::audio_pcm::{
    AudioPcmDirection, AudioPcmEndpoint, AudioPcmInfo, MAX_AUDIO_PCM_DEVICE_INDEX,
};
use crate::identity::OwnerId;
use std::borrow::Cow;
use std::error::Error;
use std::fmt;
use std::io;
use std::path::PathBuf;

/// Boolean/integer/enumerated value slots in the kernel value structure.
pub const MAX_AUDIO_CONTROL_VALUES: usize = 128;
pub const MAX_AUDIO_ELD_BYTES: usize = 256;
/// Native fixed storage includes each field's terminating NUL when present.
pub const AUDIO_CONTROL_ID_NAME_BYTES: usize = 44;
pub const AUDIO_CONTROL_CARD_ID_BYTES: usize = 16;
pub const AUDIO_CONTROL_ENUMERATED_NAME_BYTES: usize = 64;
/// Maximum card index accepted when constructing a device-node path.
pub const MAX_AUDIO_CONTROL_CARD_INDEX: u32 = 4_095;
/// Maximum native control-event records consumed by one nonblocking read.
pub const MAX_AUDIO_CONTROL_EVENTS: usize = 64;
/// Complete opaque union bytes retained for an unknown native event type.
pub const AUDIO_CONTROL_EVENT_PAYLOAD_BYTES: usize = 68;
/// Complete Linux control-event record size.
pub const AUDIO_CONTROL_EVENT_RECORD_BYTES: usize =
    size_of::<i32>() + AUDIO_CONTROL_EVENT_PAYLOAD_BYTES;
/// TLV read storage bytes, including its type/length words.
pub const MAX_AUDIO_CONTROL_TLV_BYTES: usize = 4_096;
/// ALSA's reserved hundredth-dB representation of mute, exposed separately from gain.
pub const AUDIO_CONTROL_DB_GAIN_MUTE: i64 = -9_999_999;

const TLV_WORD_BYTES: usize = size_of::<u32>();
const TLV_HEADER_WORDS: usize = 2;
const DB_PAYLOAD_WORDS: usize = 2;
const TLV_KIND_DB_SCALE: u32 = 1;
const TLV_KIND_DB_MINMAX: u32 = 4;
const TLV_KIND_DB_MINMAX_MUTE: u32 = 5;
const DB_SCALE_STEP_MASK: u32 = 0xffff;
const DB_SCALE_MUTE_FLAG: u32 = 0x10000;
const DB_SCALE_KNOWN_BITS: u32 = DB_SCALE_STEP_MASK | DB_SCALE_MUTE_FLAG;
const PLAYBACK_CHANNEL_MAP_NAME: &[u8] = b"Playback Channel Map";
const CAPTURE_CHANNEL_MAP_NAME: &[u8] = b"Capture Channel Map";

/// Failure of native control discovery, validation or external driver work.
#[derive(Debug)]
pub enum AudioDeviceError {
    /// The ABI implementation supports Linux x86-64 LP64 only.
    UnsupportedPlatform,
    InvalidCardIndex,
    /// A PCM endpoint token belongs to another control descriptor.
    ForeignPcmEndpoint,
    /// Fresh driver identity differs; the new observation is retained.
    PcmEndpointChanged {
        observed: Box<AudioControlPcmEndpointInfo>,
    },
    /// A filesystem or kernel operation failed, preserving permission/disconnect details.
    Io {
        operation: &'static str,
        source: io::Error,
    },
    NotCharacterDevice,
    IncompatibleProtocol,
    /// An external driver response violated a protocol invariant.
    MalformedResponse,
    /// The control catalog changed while it was being enumerated.
    CatalogChanged,
    /// An element handle belongs to another open-card owner.
    ForeignControl,
    /// Refetched metadata no longer identifies the original element.
    StaleControl,
    /// The kernel no longer finds the element.
    RemovedControl,
    /// The operation does not support this interface, type or count.
    UnsupportedControl,
    NotReadable,
    /// The card was opened read-only or the element is not writable by this owner.
    NotWritable,
    InactiveControl,
    /// Values do not match the element's type, count, range or nonzero step.
    InvalidValues,
    InvalidEnumeratedItem,
    /// Speaker positions must be unique and match the value-slot count.
    InvalidChannelMap,
    EventsNotSubscribed,
    /// An event read requested zero records or more than MAX_AUDIO_CONTROL_EVENTS.
    InvalidEventLimit,
    TlvNotReadable,
    TlvTooLarge,
    /// A TLV header, payload, scale or arithmetic range is malformed.
    InvalidTlv,
    UnsupportedTlv {
        kind: u32,
    },
    ChannelMapMetadata {
        source: AudioChannelMapError,
    },
    /// An advertised map exceeds this control's native channel-slot count.
    ChannelMapCapacityMismatch {
        channels: usize,
        value_count: usize,
    },
    /// A caller's PCM card/device/substream/direction association does not match.
    ChannelMapAssociationMismatch,
    ReceiverAssociationMismatch,
    AmbiguousReceiverControl,
    /// Capabilities changed between observations surrounding a native operation.
    MetadataChanged,
    /// A requested finite gain lies outside the representable dB range.
    InvalidDbGain,
    /// The metadata does not advertise a separate mute-at-minimum value.
    MuteUnsupported,
    /// A write was dispatched and its external effect is uncertain; acknowledged means the
    /// write ioctl succeeded but confirmation/readback failed.
    WriteIndeterminate {
        acknowledged: bool,
        source: Box<AudioDeviceError>,
    },
}

impl fmt::Display for AudioDeviceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { operation, source } => write!(formatter, "{operation}: {source}"),
            Self::WriteIndeterminate {
                acknowledged,
                source,
            } => write!(
                formatter,
                "control write state uncertain (acknowledged={acknowledged}): {source}"
            ),
            Self::ChannelMapMetadata { source } => {
                write!(formatter, "native channel-map metadata: {source}")
            }
            other => write!(formatter, "native audio control error: {other:?}"),
        }
    }
}

impl Error for AudioDeviceError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::WriteIndeterminate { source, .. } => Some(source.as_ref()),
            Self::ChannelMapMetadata { source } => Some(source),
            _ => None,
        }
    }
}

/// Explicit permissions requested for one control-device handle; ReadOnly rejects writes
/// before dispatch and ReadWrite never elevates privileges.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioControlOpenMode {
    ReadOnly,
    ReadWrite,
}

/// A discovered device path; it is not a persistent physical-card identity.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioControlNode {
    pub card_index: u32,
    pub path: PathBuf,
}

/// Validated version of the external ALSA control protocol.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioControlProtocol {
    pub major: u16,
    pub minor: u8,
    pub patch: u8,
}

/// Owned card metadata; no field promises a persistent unique hardware identity.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioDeviceCard {
    pub card_index: u32,
    pub id: String,
    pub driver: String,
    pub name: String,
    pub long_name: String,
    pub mixer_name: String,
    pub components: String,
}

/// Sealed control-descriptor identity for one PCM device/direction; raw labels are rechecked on
/// queries. Recreation, hotplug generations and separate PCM descriptors are not identified.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioControlPcmEndpointId {
    owner: OwnerId,
    endpoint: AudioPcmEndpoint,
    identity: linux_uapi::RawPcmIdentity,
}

impl AudioControlPcmEndpointId {
    pub const fn endpoint(&self) -> AudioPcmEndpoint {
        self.endpoint
    }

    pub fn driver_id_bytes(&self) -> &[u8] {
        linux_uapi::terminated_bytes(&self.identity.id)
    }

    pub fn name_bytes(&self) -> &[u8] {
        linux_uapi::terminated_bytes(&self.identity.name)
    }
}

/// One native control-PCM INFO result. Subdevice availability counts the whole direction at
/// that instant and reserves nothing; no rate, format or speaker mode is inferred.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioControlPcmEndpointInfo {
    id: AudioControlPcmEndpointId,
    info: AudioPcmInfo,
}

impl AudioControlPcmEndpointInfo {
    pub const fn id(&self) -> &AudioControlPcmEndpointId {
        &self.id
    }

    pub const fn info(&self) -> &AudioPcmInfo {
        &self.info
    }
}

/// Native subdevice-zero probe for one direction of an enumerated PCM device. Absent means
/// INFO returned ENOENT (no substreams at that call) and keeps the original kernel error.
#[derive(Debug)]
pub enum AudioControlPcmProbe {
    Present(AudioControlPcmEndpointInfo),
    Absent {
        endpoint: AudioPcmEndpoint,
        source: AudioDeviceError,
    },
}

/// Exact control interface, preserved independently of presentation names.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioControlInterface {
    Card,
    HardwareDependent,
    Mixer,
    Pcm,
    RawMidi,
    Timer,
    Sequencer,
    Unknown(i32),
}

/// Exact external element type; unsupported types remain visible as metadata.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioControlType {
    Boolean,
    /// Native signed-long integer value slots.
    Integer,
    /// Zero-based choice indices; labels do not establish hardware speaker routes.
    Enumerated,
    Bytes,
    Iec958,
    Integer64,
    Unknown(i32),
}

/// Owner-scoped opaque element identity; fields are rechecked against kernel replies.
/// Numids are session identities; recreation is undetectable.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioControlId {
    pub(crate) owner: OwnerId,
    pub(crate) raw: linux_uapi::RawElementId,
}

impl AudioControlId {
    pub const fn numid(&self) -> u32 {
        self.raw.numid
    }

    pub fn interface(&self) -> AudioControlInterface {
        linux_uapi::control_interface(self.raw.interface)
    }

    pub const fn device(&self) -> u32 {
        self.raw.device
    }

    pub const fn subdevice(&self) -> u32 {
        self.raw.subdevice
    }

    pub const fn index(&self) -> u32 {
        self.raw.index
    }

    /// Borrow name bytes up to the first terminator.
    pub fn name_bytes(&self) -> &[u8] {
        linux_uapi::terminated_bytes(&self.raw.name)
    }

    pub fn name(&self) -> Cow<'_, str> {
        String::from_utf8_lossy(self.name_bytes())
    }
}

/// Inclusive native integer bounds; step zero means variable step, otherwise values must lie
/// on the minimum-based grid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioControlIntegerRange {
    pub minimum: i64,
    pub maximum: i64,
    pub step: i64,
}

/// Element metadata as returned by one INFO query; value operations fetch it again. Lock
/// ownership refers to the querying descriptor.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioControlInfo {
    id: AudioControlId,
    kind: AudioControlType,
    value_count: usize,
    access: u32,
    owner_pid: i32,
    integer_range: Option<AudioControlIntegerRange>,
    enumerated_item_count: Option<u32>,
}

impl AudioControlInfo {
    pub const fn id(&self) -> &AudioControlId {
        &self.id
    }

    pub const fn control_type(&self) -> AudioControlType {
        self.kind
    }

    pub const fn value_count(&self) -> usize {
        self.value_count
    }

    /// All external capability bits, including unknown bits.
    pub const fn access_flags(&self) -> u32 {
        self.access
    }

    pub const fn owner_pid(&self) -> i32 {
        self.owner_pid
    }

    pub fn is_locked(&self) -> bool {
        self.access & linux_uapi::ACCESS_LOCK != 0
    }

    pub fn is_owned(&self) -> bool {
        self.is_locked() && self.access & linux_uapi::ACCESS_OWNER != 0
    }

    /// Raw integer bounds, available only for the Integer type.
    pub const fn integer_range(&self) -> Option<AudioControlIntegerRange> {
        self.integer_range
    }

    /// Nonzero driver-declared choice count of an Enumerated control; never a speaker mode.
    pub const fn enumerated_item_count(&self) -> Option<u32> {
        self.enumerated_item_count
    }

    pub fn is_readable(&self) -> bool {
        self.access & linux_uapi::ACCESS_READ != 0
    }

    pub fn is_tlv_readable(&self) -> bool {
        self.access & linux_uapi::ACCESS_TLV_READ != 0
    }

    /// Writable access is advertised, the element is active and no foreign lock blocks it.
    /// Card open mode is checked separately by the owning device.
    pub fn is_writable(&self) -> bool {
        self.access & linux_uapi::ACCESS_WRITE != 0
            && (!self.is_locked() || self.is_owned())
            && !self.is_inactive()
    }

    pub fn is_inactive(&self) -> bool {
        self.access & linux_uapi::ACCESS_INACTIVE != 0
    }

    /// Associate caller-known speaker positions with this mixer control's value slots; no
    /// physical mapping is discovered. Count must match exactly with unique positions.
    pub fn bind_channel_positions(
        &self,
        positions: &[ChannelPosition],
    ) -> Result<AudioControlChannelMap, AudioDeviceError> {
        let duplicate = positions
            .iter()
            .enumerate()
            .any(|(index, position)| positions[..index].contains(position));
        if self.id.interface() != AudioControlInterface::Mixer
            || !matches!(
                self.kind,
                AudioControlType::Boolean | AudioControlType::Integer
            )
            || positions.is_empty()
            || positions.len() != self.value_count
            || duplicate
        {
            return Err(AudioDeviceError::InvalidChannelMap);
        }
        Ok(AudioControlChannelMap {
            control: self.id,
            positions: positions.to_vec(),
        })
    }
}

/// One owned driver choice name for a requested zero-based index, not a negotiated route.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioControlEnumeratedItem {
    info: AudioControlInfo,
    index: u32,
    name: [u8; AUDIO_CONTROL_ENUMERATED_NAME_BYTES],
}

impl AudioControlEnumeratedItem {
    pub const fn control_info(&self) -> &AudioControlInfo {
        &self.info
    }

    pub const fn index(&self) -> u32 {
        self.index
    }

    pub fn name_bytes(&self) -> &[u8] {
        linux_uapi::terminated_bytes(&self.name)
    }

    pub fn name(&self) -> Cow<'_, str> {
        String::from_utf8_lossy(self.name_bytes())
    }
}

/// Caller-supplied association, distinct from a device-negotiated channel map.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioControlChannelMap {
    control: AudioControlId,
    positions: Vec<ChannelPosition>,
}

impl AudioControlChannelMap {
    pub const fn control(&self) -> &AudioControlId {
        &self.control
    }

    pub fn positions(&self) -> &[ChannelPosition] {
        &self.positions
    }

    /// Return the native slot associated with a named caller-known position.
    pub fn slot(&self, position: ChannelPosition) -> Option<usize> {
        self.positions
            .iter()
            .position(|candidate| *candidate == position)
    }
}

/// Complete owned native values, one per advertised slot, without normalized-volume or dB
/// inference. Enumerated values are choice indices below the item count.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AudioControlValues {
    Boolean(Vec<bool>),
    Integer(Vec<i64>),
    Enumerated(Vec<u32>),
}

/// Combined element-notification flags. Info, added and tlv changes require refetching
/// metadata; unknown mask bits call for a conservative rescan.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioControlEventChanges {
    pub value: bool,
    pub info: bool,
    pub added: bool,
    pub tlv: bool,
    pub unknown_mask: u32,
}

/// One notification from a subscribed control descriptor; notifications may coalesce and are not a
/// value snapshot. Identities may already be removed, so refetch before value operations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AudioControlEvent {
    Element {
        id: AudioControlId,
        changes: AudioControlEventChanges,
    },
    /// The all-bits removal sentinel, distinct from simultaneous change flags.
    Removed { id: AudioControlId },
    /// A future or unsupported event record with its complete native union payload.
    Unknown {
        event_type: i32,
        payload: [u8; AUDIO_CONTROL_EVENT_PAYLOAD_BYTES],
    },
}

/// Nonblocking event-read outcome. Disconnected covers end-of-stream and known disconnect
/// errors; Interrupted reads are not retried.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AudioControlEventRead {
    Events(Vec<AudioControlEvent>),
    WouldBlock,
    Interrupted,
    Disconnected,
}

/// Ordered discovery history: ENOENT-absent directions stay probes, distinct from the stop
/// error (removal, malformed response or another failure) that ended enumeration early.
#[derive(Debug)]
pub struct AudioControlPcmDiscoveryHistory {
    pub probes: Vec<AudioControlPcmProbe>,
    pub enumeration_attempts: usize,
    pub probe_attempts: usize,
    pub end_marker: bool,
    pub stop: Option<AudioDeviceError>,
}

/// Raw TLV read result and its independent typed qualification (None only after a failed read).
#[derive(Debug)]
pub struct AudioControlAssociatedTlvReport {
    pub raw: Result<AudioControlTlv, AudioDeviceError>,
    pub qualification: Option<Result<(), AudioDeviceError>>,
}

impl AudioControlAssociatedTlvReport {
    /// The raw TLV only when its qualification succeeded.
    pub fn qualified(&self) -> Option<&AudioControlTlv> {
        match (&self.raw, &self.qualification) {
            (Ok(tlv), Some(Ok(()))) => Some(tlv),
            _ => None,
        }
    }
}

/// Raw bytes of one bounded event read: MAX_AUDIO_CONTROL_EVENTS whole records.
pub const MAX_AUDIO_CONTROL_EVENT_BYTES: usize =
    MAX_AUDIO_CONTROL_EVENTS * AUDIO_CONTROL_EVENT_RECORD_BYTES;

/// One delivered whole record at its byte offset, with the literal type, mask and raw bytes;
/// decoded fails independently, so a malformed record never erases later records.
#[derive(Debug)]
pub struct AudioControlEventRecord {
    pub offset: usize,
    pub event_type: i32,
    pub raw_mask: u32,
    pub bytes: [u8; AUDIO_CONTROL_EVENT_RECORD_BYTES],
    pub decoded: Result<AudioControlEvent, AudioDeviceError>,
}

impl AudioControlEventRecord {
    /// Removal, addition, info, TLV, unknown bits or types and decode failures need a rescan;
    /// value-only changes need fresh value reads instead.
    pub fn requires_rescan(&self) -> bool {
        match &self.decoded {
            Ok(AudioControlEvent::Element { changes, .. }) => {
                changes.info || changes.added || changes.tlv || changes.unknown_mask != 0
            }
            Ok(AudioControlEvent::Removed { .. } | AudioControlEvent::Unknown { .. }) | Err(_) => {
                true
            }
        }
    }
}

/// One nonblocking event read: Delivered keeps byte count, whole records and trailing bytes;
/// Oversized exceeds the buffer; Disconnected keeps any errno; Failed is untouched.
#[derive(Debug)]
pub enum AudioControlEventReadOutcome {
    Delivered {
        reported_bytes: usize,
        records: Vec<AudioControlEventRecord>,
        trailing_bytes: usize,
    },
    Oversized {
        reported_bytes: usize,
    },
    WouldBlock,
    Interrupted,
    Disconnected(Option<io::Error>),
    Failed(io::Error),
}

/// Why a borrowed event report was refused before any record was iterated.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioControlEventAdmissionError {
    ForeignSource,
    RequestedRecords,
    RecordCount,
    RetainedCapacity,
}

/// Once-owned event read with the sealed local descriptor source, present even for empty or
/// failed outcomes. It is not a lossless log and proves no live value or physical identity.
#[derive(Debug)]
pub struct AudioControlEventReport {
    pub source: AudioControlEventSource,
    pub requested_records: usize,
    pub outcome: AudioControlEventReadOutcome,
}

impl AudioControlEventReport {
    pub fn records(&self) -> &[AudioControlEventRecord] {
        match &self.outcome {
            AudioControlEventReadOutcome::Delivered { records, .. } => records,
            _ => &[],
        }
    }

    /// A delivered record needing a rescan, incomplete trailing data or an oversized count.
    pub fn requires_rescan(&self) -> bool {
        match &self.outcome {
            AudioControlEventReadOutcome::Delivered {
                records,
                trailing_bytes,
                ..
            } => {
                *trailing_bytes != 0 || records.iter().any(AudioControlEventRecord::requires_rescan)
            }
            AudioControlEventReadOutcome::Oversized { .. } => true,
            _ => false,
        }
    }

    /// Admission before any record is inspected: exact sealed source, bounded request, records
    /// within the request and retained capacity within MAX_AUDIO_CONTROL_EVENT_BYTES.
    pub fn admit_for(
        &self,
        expected: AudioControlEventSource,
    ) -> Result<(), AudioControlEventAdmissionError> {
        if self.source != expected {
            return Err(AudioControlEventAdmissionError::ForeignSource);
        }
        if self.requested_records == 0 || self.requested_records > MAX_AUDIO_CONTROL_EVENTS {
            return Err(AudioControlEventAdmissionError::RequestedRecords);
        }
        if let AudioControlEventReadOutcome::Delivered { records, .. } = &self.outcome {
            if records.len() > self.requested_records {
                return Err(AudioControlEventAdmissionError::RecordCount);
            }
            if records.capacity() * AUDIO_CONTROL_EVENT_RECORD_BYTES > MAX_AUDIO_CONTROL_EVENT_BYTES
            {
                return Err(AudioControlEventAdmissionError::RetainedCapacity);
            }
        }
        Ok(())
    }
}

/// Local descriptor identity for event reads and observations. Numeric card indices do not
/// identify persistent hardware or hotplug generations.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioControlEventSource {
    owner: OwnerId,
    card_index: u32,
}

impl AudioControlEventSource {
    pub const fn card_index(self) -> u32 {
        self.card_index
    }

    pub fn same_owner(self, other: Self) -> bool {
        self.owner == other.owner
    }

    pub fn owns(self, id: &AudioControlId) -> bool {
        self.owner == id.owner
    }
}

/// Owned top-level TLV words with the control metadata read before them; stale after
/// metadata or TLV events. Shared by dB and channel-map controls.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioControlTlv {
    info: AudioControlInfo,
    words: Vec<u32>,
}

impl AudioControlTlv {
    pub fn control_info(&self) -> &AudioControlInfo {
        &self.info
    }

    pub fn words(&self) -> &[u32] {
        &self.words
    }

    /// Check this channel-map TLV against the paired worker's descriptor, the expected control,
    /// the PCM association and the accepted channel count; no device call.
    pub(crate) fn qualify_pcm_association(
        &self,
        source: AudioControlEventSource,
        id: &AudioControlId,
        association: AudioControlPcmAssociation,
        accepted_channels: usize,
    ) -> Result<(), AudioDeviceError> {
        if !source.owns(id) || !source.owns(self.info.id()) {
            return Err(AudioDeviceError::ForeignControl);
        }
        if self.info.id() != id {
            return Err(AudioDeviceError::StaleControl);
        }
        validate_channel_map_association(source.card_index(), &self.info, association)?;
        if accepted_channels == 0 {
            return Err(AudioDeviceError::InvalidChannelMap);
        }
        if accepted_channels > self.info.value_count {
            return Err(AudioDeviceError::ChannelMapCapacityMismatch {
                channels: accepted_channels,
                value_count: self.info.value_count,
            });
        }
        Ok(())
    }

    /// Interpret only DB_SCALE, DB_MINMAX and DB_MINMAX_MUTE metadata of a mixer Integer.
    /// Containers, DB_RANGE, DB_LINEAR and channel-map TLVs remain UnsupportedTlv.
    pub fn parse_db_metadata(&self) -> Result<AudioControlDbMetadata, AudioDeviceError> {
        if self.info.id.interface() != AudioControlInterface::Mixer
            || self.info.kind != AudioControlType::Integer
        {
            return Err(AudioDeviceError::UnsupportedControl);
        }
        let range = self
            .info
            .integer_range
            .ok_or(AudioDeviceError::UnsupportedControl)?;
        AudioControlDbMetadata::from_tlv(range, &self.words)
    }

    /// Interpret fixed/variable/paired maps of a readable PCM channel-map Integer control;
    /// every map must fit the slot count. No device call and no routing proof.
    pub fn parse_channel_map_metadata(&self) -> Result<AudioChannelMapCatalog, AudioDeviceError> {
        validate_channel_map_info(&self.info)?;
        let catalog = AudioChannelMapCatalog::from_tlv(&self.words)
            .map_err(|source| AudioDeviceError::ChannelMapMetadata { source })?;
        let value_count = self.info.value_count;
        if let Some(map) = catalog
            .maps()
            .iter()
            .find(|map| map.channel_count() > value_count)
        {
            let channels = map.channel_count();
            return Err(AudioDeviceError::ChannelMapCapacityMismatch {
                channels,
                value_count,
            });
        }
        Ok(catalog)
    }
}

fn validate_channel_map_info(info: &AudioControlInfo) -> Result<(), AudioDeviceError> {
    let name = info.id.name_bytes();
    if info.id.interface() != AudioControlInterface::Pcm
        || info.kind != AudioControlType::Integer
        || info.value_count == 0
        || info.value_count > MAX_AUDIO_CONTROL_VALUES
        || (name != PLAYBACK_CHANNEL_MAP_NAME && name != CAPTURE_CHANNEL_MAP_NAME)
        || info.integer_range.is_none()
    {
        return Err(AudioDeviceError::UnsupportedControl);
    }
    validate_readable(info)?;
    if !info.is_tlv_readable() {
        return Err(AudioDeviceError::TlvNotReadable);
    }
    Ok(())
}

fn validate_readable(info: &AudioControlInfo) -> Result<(), AudioDeviceError> {
    if info.is_inactive() {
        return Err(AudioDeviceError::InactiveControl);
    }
    if !info.is_readable() {
        return Err(AudioDeviceError::NotReadable);
    }
    Ok(())
}

/// Caller-controlled association with one PCM substream; keeps no PCM descriptor and proves no
/// lifetime or card identity. control_subdevice is the expected element subdevice field.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioControlPcmAssociation {
    pub endpoint: AudioPcmEndpoint,
    pub subdevice: u32,
    pub control_subdevice: u32,
}

impl AudioControlPcmAssociation {
    /// Copy endpoint/substream metadata from the caller without device access; it may be stale.
    pub const fn from_pcm_info(info: &AudioPcmInfo, control_subdevice: u32) -> Self {
        Self {
            endpoint: info.endpoint,
            subdevice: info.subdevice,
            control_subdevice,
        }
    }
}

/// Current-map values with the control metadata read before them. Every native slot is kept
/// (unknown zero tails, silent positions, flags); capacity is not the channel count.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioControlCurrentChannelMap {
    info: AudioControlInfo,
    association: AudioControlPcmAssociation,
    positions: Vec<AudioChannelMapPosition>,
}

impl AudioControlCurrentChannelMap {
    pub const fn control_info(&self) -> &AudioControlInfo {
        &self.info
    }

    pub const fn association(&self) -> AudioControlPcmAssociation {
        self.association
    }

    pub fn positions(&self) -> &[AudioChannelMapPosition] {
        &self.positions
    }

    pub fn slot_capacity(&self) -> usize {
        self.positions.len()
    }
}

fn validate_channel_map_association(
    card_index: u32,
    info: &AudioControlInfo,
    association: AudioControlPcmAssociation,
) -> Result<(), AudioDeviceError> {
    validate_channel_map_info(info)?;
    let expected_name = match association.endpoint.direction {
        AudioPcmDirection::Playback => PLAYBACK_CHANNEL_MAP_NAME,
        AudioPcmDirection::Capture => CAPTURE_CHANNEL_MAP_NAME,
    };
    let endpoint = association.endpoint;
    if endpoint.card_index != card_index
        || endpoint.device_index > MAX_AUDIO_PCM_DEVICE_INDEX
        || endpoint.device_index != info.id.device()
        || association.subdevice != info.id.index()
        || association.control_subdevice != info.id.subdevice()
        || info.id.name_bytes() != expected_name
    {
        return Err(AudioDeviceError::ChannelMapAssociationMismatch);
    }
    Ok(())
}

/// Card-interface single-Boolean Jack value; presence is the driver's report. Associating a
/// connector with a PCM endpoint needs caller policy.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioControlJackObservation {
    info: AudioControlInfo,
    source: AudioControlEventSource,
    present: bool,
}

impl AudioControlJackObservation {
    pub fn info(&self) -> &AudioControlInfo {
        &self.info
    }

    pub const fn id(&self) -> &AudioControlId {
        self.info.id()
    }

    pub const fn source(&self) -> AudioControlEventSource {
        self.source
    }

    pub const fn present(&self) -> bool {
        self.present
    }
}

/// Same-descriptor playback ELD bytes and optional HDA jack value. An empty payload means
/// no valid bound ELD, not necessarily unplugging.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioControlEldObservation {
    info: AudioControlInfo,
    association: AudioControlPcmAssociation,
    source: AudioControlEventSource,
    bytes: Vec<u8>,
    jack: Option<(AudioControlInfo, bool)>,
}

impl AudioControlEldObservation {
    pub fn control_info(&self) -> &AudioControlInfo {
        &self.info
    }

    pub const fn association(&self) -> AudioControlPcmAssociation {
        self.association
    }

    pub const fn source(&self) -> AudioControlEventSource {
        self.source
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn jack_present(&self) -> Option<bool> {
        self.jack.as_ref().map(|(_, present)| *present)
    }

    pub fn jack_info(&self) -> Option<&AudioControlInfo> {
        self.jack.as_ref().map(|(info, _)| info)
    }
}

fn validate_eld_association(
    card_index: u32,
    info: &AudioControlInfo,
    association: AudioControlPcmAssociation,
) -> Result<(), AudioDeviceError> {
    if info.id.interface() != AudioControlInterface::Pcm
        || info.kind != AudioControlType::Bytes
        || info.id.name_bytes() != b"ELD"
        || info.value_count > MAX_AUDIO_ELD_BYTES
    {
        return Err(AudioDeviceError::UnsupportedControl);
    }
    let endpoint = association.endpoint;
    if endpoint.direction != AudioPcmDirection::Playback
        || endpoint.card_index != card_index
        || endpoint.device_index != info.id.device()
        || association.subdevice != 0
        || info.id.index() != 0
        || association.control_subdevice != info.id.subdevice()
    {
        return Err(AudioDeviceError::ReceiverAssociationMismatch);
    }
    validate_readable(info)
}

/// Explicit dB gain in one-hundredth dB units, separated from the mute sentinel. Mute is the
/// advertised native minimum and is never selected for a finite request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioControlDbGain {
    Mute,
    HundredthsDb(i64),
}

/// Supported dB metadata interpretation: constant step per native unit, linear interpolation
/// between endpoints, or that interpolation with the native minimum reserved for mute.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioControlDbFormat {
    Scale,
    MinMax,
    MinMaxMute,
}

/// Rounding onto valid native steps when selecting a finite gain. Down picks the greatest level
/// not above the request, Up the least at or above it, Nearest ties to the lower raw level.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioControlDbRounding {
    Down,
    Up,
    Nearest,
}

/// Actual finite endpoints reachable on the declared native integer-step grid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioControlDbFiniteRange {
    pub minimum_hundredths_db: i64,
    pub maximum_hundredths_db: i64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DbCurve {
    Scale {
        minimum: i64,
        step: u32,
        mute: bool,
    },
    MinMax {
        minimum: i64,
        maximum: i64,
        mute: bool,
    },
}

/// Validated immutable integer-to-hundredth-dB conversion; arithmetic widens to i128 and
/// inverse lookup is a binary search. dB is driver metadata, not measured output.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioControlDbMetadata {
    range: AudioControlIntegerRange,
    curve: DbCurve,
}

impl AudioControlDbMetadata {
    /// Parse one top-level dB item and native range; finite endpoints must exceed the mute
    /// sentinel. Unknown types, extra flags, bad lengths and unrepresentable gain reject.
    pub fn from_tlv(
        range: AudioControlIntegerRange,
        words: &[u32],
    ) -> Result<Self, AudioDeviceError> {
        if range.minimum > range.maximum || range.step < 0 || words.len() < TLV_HEADER_WORDS {
            return Err(AudioDeviceError::InvalidTlv);
        }
        if words.len() > MAX_AUDIO_CONTROL_TLV_BYTES / TLV_WORD_BYTES {
            return Err(AudioDeviceError::TlvTooLarge);
        }
        let kind = words[0];
        let payload_bytes = words[1] as usize;
        if payload_bytes.div_ceil(TLV_WORD_BYTES) + TLV_HEADER_WORDS != words.len() {
            return Err(AudioDeviceError::InvalidTlv);
        }
        if !matches!(
            kind,
            TLV_KIND_DB_SCALE | TLV_KIND_DB_MINMAX | TLV_KIND_DB_MINMAX_MUTE
        ) {
            return Err(AudioDeviceError::UnsupportedTlv { kind });
        }
        if payload_bytes != DB_PAYLOAD_WORDS * TLV_WORD_BYTES {
            return Err(AudioDeviceError::InvalidTlv);
        }
        let minimum = i64::from(words[TLV_HEADER_WORDS] as i32);
        if minimum <= AUDIO_CONTROL_DB_GAIN_MUTE {
            return Err(AudioDeviceError::InvalidTlv);
        }
        let second = words[TLV_HEADER_WORDS + 1];
        let curve = if kind == TLV_KIND_DB_SCALE {
            if second & !DB_SCALE_KNOWN_BITS != 0 {
                return Err(AudioDeviceError::UnsupportedTlv { kind });
            }
            let step = second & DB_SCALE_STEP_MASK;
            DbCurve::Scale {
                minimum,
                step,
                mute: second & DB_SCALE_MUTE_FLAG != 0,
            }
        } else {
            let maximum = i64::from(second as i32);
            if maximum < minimum {
                return Err(AudioDeviceError::InvalidTlv);
            }
            DbCurve::MinMax {
                minimum,
                maximum,
                mute: kind == TLV_KIND_DB_MINMAX_MUTE,
            }
        };
        let result = Self { range, curve };
        // Establish representability once so later conversions cannot overflow.
        result.finite_range()?;
        Ok(result)
    }

    pub const fn raw_range(&self) -> AudioControlIntegerRange {
        self.range
    }

    pub fn format(&self) -> AudioControlDbFormat {
        match self.curve {
            DbCurve::Scale { .. } => AudioControlDbFormat::Scale,
            DbCurve::MinMax { mute: false, .. } => AudioControlDbFormat::MinMax,
            DbCurve::MinMax { mute: true, .. } => AudioControlDbFormat::MinMaxMute,
        }
    }

    /// Whether the raw minimum is an explicitly advertised mute value.
    pub fn has_mute(&self) -> bool {
        match self.curve {
            DbCurve::Scale { mute, .. } | DbCurve::MinMax { mute, .. } => mute,
        }
    }

    fn first_finite_index(&self) -> i128 {
        i128::from(self.has_mute())
    }

    fn native_step(&self) -> i128 {
        i128::from(self.range.step.max(1))
    }

    fn maximum_index(&self) -> i128 {
        (i128::from(self.range.maximum) - i128::from(self.range.minimum)) / self.native_step()
    }

    fn raw_for_index(&self, index: i128) -> Result<i64, AudioDeviceError> {
        i64::try_from(i128::from(self.range.minimum) + index * self.native_step())
            .map_err(|_| AudioDeviceError::InvalidTlv)
    }

    fn finite_gain_at(&self, raw: i64) -> Result<i64, AudioDeviceError> {
        let offset = i128::from(raw) - i128::from(self.range.minimum);
        let gain = match self.curve {
            DbCurve::Scale { minimum, step, .. } => i128::from(minimum) + offset * i128::from(step),
            DbCurve::MinMax {
                minimum, maximum, ..
            } => {
                let span = i128::from(self.range.maximum) - i128::from(self.range.minimum);
                let delta = i128::from(maximum) - i128::from(minimum);
                i128::from(minimum) + if span == 0 { 0 } else { delta * offset / span }
            }
        };
        i64::try_from(gain).map_err(|_| AudioDeviceError::InvalidTlv)
    }

    fn gain_at_index(&self, index: i128) -> Result<i64, AudioDeviceError> {
        self.finite_gain_at(self.raw_for_index(index)?)
    }

    /// Convert one in-range, step-aligned native value without touching hardware.
    pub fn gain_at(&self, raw: i64) -> Result<AudioControlDbGain, AudioDeviceError> {
        let offset = i128::from(raw) - i128::from(self.range.minimum);
        if raw < self.range.minimum || raw > self.range.maximum || offset % self.native_step() != 0
        {
            return Err(AudioDeviceError::InvalidValues);
        }
        if self.has_mute() && raw == self.range.minimum {
            return Ok(AudioControlDbGain::Mute);
        }
        Ok(AudioControlDbGain::HundredthsDb(self.finite_gain_at(raw)?))
    }

    /// Return reachable finite endpoints, or None when the only native level is mute.
    pub fn finite_range(&self) -> Result<Option<AudioControlDbFiniteRange>, AudioDeviceError> {
        let (first, last) = (self.first_finite_index(), self.maximum_index());
        if first > last {
            return Ok(None);
        }
        Ok(Some(AudioControlDbFiniteRange {
            minimum_hundredths_db: self.gain_at_index(first)?,
            maximum_hundredths_db: self.gain_at_index(last)?,
        }))
    }

    /// First finite index whose gain is at least target, or above it when strict.
    fn bound_index(&self, target: i64, strict: bool) -> Result<i128, AudioDeviceError> {
        let mut low = self.first_finite_index();
        let mut high = self.maximum_index() + 1;
        while low < high {
            let middle = low + (high - low) / 2;
            let gain = self.gain_at_index(middle)?;
            if gain < target || (strict && gain == target) {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        Ok(low)
    }

    /// Select an in-range, step-aligned level with explicit rounding; finite requests never
    /// select mute and out-of-range input is rejected, not clamped. Conversion only.
    pub fn raw_for_gain(
        &self,
        gain: AudioControlDbGain,
        rounding: AudioControlDbRounding,
    ) -> Result<i64, AudioDeviceError> {
        let target = match gain {
            AudioControlDbGain::Mute if self.has_mute() => return Ok(self.range.minimum),
            AudioControlDbGain::Mute => return Err(AudioDeviceError::MuteUnsupported),
            AudioControlDbGain::HundredthsDb(target) => target,
        };
        let range = self
            .finite_range()?
            .ok_or(AudioDeviceError::InvalidDbGain)?;
        if target < range.minimum_hundredths_db || target > range.maximum_hundredths_db {
            return Err(AudioDeviceError::InvalidDbGain);
        }
        let upper = self.bound_index(target, false)?;
        let chosen = match rounding {
            AudioControlDbRounding::Up => upper,
            AudioControlDbRounding::Down => self.bound_index(target, true)? - 1,
            AudioControlDbRounding::Nearest => {
                let upper_gain = self.gain_at_index(upper)?;
                if upper == self.first_finite_index() || upper_gain == target {
                    upper
                } else {
                    let lower_gain = self.gain_at_index(upper - 1)?;
                    let below = i128::from(target) - i128::from(lower_gain);
                    let above = i128::from(upper_gain) - i128::from(target);
                    if below <= above { upper - 1 } else { upper }
                }
            }
        };
        self.raw_for_index(chosen)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioControlLockAction {
    Acquire,
    Release,
}

/// One ALSA control character node at the Linux x86-64 LP64 ABI of /usr/include/sound/asound.h
/// (Linux v6.12 sound/core/control.c), driven by open_node instead of a /dev/snd file.
pub trait AudioControlCharacterNode: Send {
    /// One ioctl: command is the _IOC request number, record the exact native-endian kernel bytes;
    /// TLV_READ gets its 8-byte header plus the advertised payload. Errors carry the raw errno.
    fn ioctl(&mut self, command: u32, record: &mut [u8]) -> io::Result<()>;

    /// ELEM_LIST: record is the 80-byte snd_ctl_elem_list with its pids pointer zeroed; ids
    /// replaces that pointer with space 64-byte snd_ctl_elem_id slots (empty when space is 0).
    fn element_list(&mut self, record: &mut [u8], ids: &mut [u8]) -> io::Result<()>;

    /// Nonblocking read(2) of whole snd_ctl_event records (AUDIO_CONTROL_EVENT_RECORD_BYTES each):
    /// EAGAIN when none is queued, Ok(0) or ENODEV after disconnection.
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize>;
}

/// Safe owner of one native control file descriptor and validated card metadata. Every operation
/// may block in the kernel and must run on a control worker; Drop closes the descriptor.
pub struct AudioControlDevice {
    inner: linux_uapi::ControlHandle,
}

impl AudioControlDevice {
    /// Discover standard control nodes without opening cards or changing settings.
    /// A missing device directory means an empty catalog; other I/O failures persist.
    pub fn discover() -> Result<Vec<AudioControlNode>, AudioDeviceError> {
        linux_uapi::discover()
    }

    /// Open one standard control node and confirm protocol/card identity.
    /// Requests no elevated privileges and performs no control writes.
    pub fn open(card_index: u32, mode: AudioControlOpenMode) -> Result<Self, AudioDeviceError> {
        Ok(Self {
            inner: linux_uapi::ControlHandle::open(card_index, mode)?,
        })
    }

    /// Opens a caller node with the PVERSION and CARD_INFO checks of open. ReadOnly still refuses
    /// writes and lock changes before any request reaches the node.
    pub fn open_node(
        card_index: u32,
        mode: AudioControlOpenMode,
        node: Box<dyn AudioControlCharacterNode>,
    ) -> Result<Self, AudioDeviceError> {
        Ok(Self {
            inner: linux_uapi::ControlHandle::open_node(card_index, mode, node)?,
        })
    }

    pub fn card_info(&self) -> &AudioDeviceCard {
        &self.inner.card
    }

    /// Inspect this owned descriptor rather than reopening its original path (node identity only,
    /// not hotplug generation); NotCharacterDevice for a device opened from a caller node.
    pub fn node_metadata(
        &self,
    ) -> Result<crate::audio_inventory::AudioNodeMetadata, AudioDeviceError> {
        self.inner.node_metadata()
    }

    pub fn protocol(&self) -> AudioControlProtocol {
        self.inner.protocol
    }

    /// Enumerate owner-scoped element identities without inferring channel order. Concurrent
    /// catalog replacement returns CatalogChanged instead of silent truncation.
    pub fn list_controls(&mut self) -> Result<Vec<AudioControlId>, AudioDeviceError> {
        self.inner.list_controls()
    }

    /// Probe every PCM device on the card, playback before capture. Opens no PCM streams;
    /// the result is not atomic with respect to hotplug.
    pub fn list_pcm_endpoints(&mut self) -> Result<Vec<AudioControlPcmProbe>, AudioDeviceError> {
        self.inner.list_pcm_endpoints()
    }

    /// Discovery that keeps every probe gathered before a stop, the attempted NEXT_DEVICE and
    /// INFO counts, the native end marker and the original stop error (at most 769 ioctls).
    pub fn pcm_discovery_history(&mut self) -> AudioControlPcmDiscoveryHistory {
        self.inner.pcm_discovery_history()
    }

    /// Query one subdevice with a sealed owner token; a changed identity is returned in
    /// PcmEndpointChanged. A later PCM open may pick another subdevice.
    pub fn pcm_endpoint_info(
        &mut self,
        id: &AudioControlPcmEndpointId,
        subdevice: u32,
    ) -> Result<AudioControlPcmEndpointInfo, AudioDeviceError> {
        self.inner.pcm_endpoint_info(id, subdevice)
    }

    /// Fetch fresh metadata and reject foreign or changed element identities.
    pub fn control_info(
        &mut self,
        id: &AudioControlId,
    ) -> Result<AudioControlInfo, AudioDeviceError> {
        self.inner.control_info(id)
    }

    /// Fetch one enumerated choice name after checking the index against fresh metadata.
    pub fn enumerated_item(
        &mut self,
        id: &AudioControlId,
        index: u32,
    ) -> Result<AudioControlEnumeratedItem, AudioDeviceError> {
        self.inner.enumerated_item(id, index)
    }

    /// Read a supported readable boolean/integer/enumerated mixer element.
    pub fn read_control(
        &mut self,
        id: &AudioControlId,
    ) -> Result<AudioControlValues, AudioDeviceError> {
        self.inner.read_control(id, None)
    }

    /// Validate fresh capabilities and values before dispatch; returns actual readback, not the
    /// requested effect. Writers can race; failure after dispatch is WriteIndeterminate.
    pub fn write_control(
        &mut self,
        id: &AudioControlId,
        values: &AudioControlValues,
    ) -> Result<AudioControlValues, AudioDeviceError> {
        self.inner.write_control(id, values)
    }

    /// Lock or unlock one Mixer element (read-write open mode) and return the metadata read
    /// back afterwards. Releasing an element this descriptor does not own succeeds.
    pub fn change_control_lock(
        &mut self,
        id: &AudioControlId,
        action: AudioControlLockAction,
    ) -> Result<AudioControlInfo, AudioDeviceError> {
        self.inner.change_control_lock(id, action)
    }

    /// Enable or disable notifications (initially off). Disabling can discard queued events,
    /// so re-enabling needs a refresh.
    pub fn set_events_subscribed(&mut self, enabled: bool) -> Result<(), AudioDeviceError> {
        self.inner.set_events_subscribed(enabled)
    }

    pub fn events_subscribed(&self) -> bool {
        self.inner.events_subscribed
    }

    /// Return the local event owner of this descriptor lifetime without a driver call.
    pub fn event_source(&self) -> AudioControlEventSource {
        self.inner.event_source()
    }

    /// Read up to limit whole records in one nonblocking read; needs a subscription. Events are
    /// not a change log and a malformed record fails the whole read, which needs a rescan.
    pub fn read_events(&mut self, limit: usize) -> Result<AudioControlEventRead, AudioDeviceError> {
        self.inner.read_events(limit)
    }

    /// read_events as an owned report (source, counts, offsets, masks, raw records, I/O errors);
    /// Err only for an invalid limit or missing subscription, before any read.
    pub fn read_event_report(
        &mut self,
        limit: usize,
    ) -> Result<AudioControlEventReport, AudioDeviceError> {
        self.inner.read_event_report(limit)
    }

    /// Read TLV metadata of a readable mixer Integer control.
    pub fn read_control_tlv(
        &mut self,
        id: &AudioControlId,
    ) -> Result<AudioControlTlv, AudioDeviceError> {
        self.inner.read_control_tlv(id)
    }

    /// Channel-map TLV read plus the shared post-read PCM qualification; a failed qualification
    /// keeps the raw TLV, and qualification is None only after a failed read.
    pub fn read_associated_channel_map_tlv_report(
        &mut self,
        id: &AudioControlId,
        association: AudioControlPcmAssociation,
        accepted_channels: usize,
    ) -> AudioControlAssociatedTlvReport {
        let source = self.event_source();
        let raw = self.read_channel_map_tlv(id);
        let qualification = raw
            .as_ref()
            .ok()
            .map(|tlv| tlv.qualify_pcm_association(source, id, association, accepted_channels));
        AudioControlAssociatedTlvReport { raw, qualification }
    }

    /// Read available-map TLV words from one PCM channel-map Integer control. Callers must
    /// associate it with the PCM substream.
    pub fn read_channel_map_tlv(
        &mut self,
        id: &AudioControlId,
    ) -> Result<AudioControlTlv, AudioDeviceError> {
        self.inner.read_channel_map_tlv(id)
    }

    /// Read all current-map value slots for a caller-associated PCM; card, device/index,
    /// subdevice and direction must match. All flag bits and tails are kept.
    pub fn read_channel_map(
        &mut self,
        id: &AudioControlId,
        association: AudioControlPcmAssociation,
    ) -> Result<AudioControlCurrentChannelMap, AudioDeviceError> {
        self.inner.read_channel_map(id, association)
    }

    /// Read the standard PCM ELD Bytes control and, if present, its same-card HDMI/DP jack.
    pub fn read_pcm_eld(
        &mut self,
        id: &AudioControlId,
        association: AudioControlPcmAssociation,
    ) -> Result<AudioControlEldObservation, AudioDeviceError> {
        self.inner.read_pcm_eld(id, association)
    }

    pub fn read_jack(
        &mut self,
        id: &AudioControlId,
    ) -> Result<AudioControlJackObservation, AudioDeviceError> {
        self.inner.read_jack(id)
    }

    /// Write positions (remaining slots UNKNOWN) to a PCM channel-map control after
    /// before_write admits the PCM state, then return the readback.
    pub(crate) fn write_pcm_channel_map_history<E: From<AudioDeviceError>>(
        &mut self,
        id: &AudioControlId,
        association: AudioControlPcmAssociation,
        positions: &[AudioChannelMapPosition],
        before_write: impl FnOnce() -> Result<(), E>,
    ) -> AudioControlChannelMapWriteHistory<E> {
        self.inner
            .write_pcm_channel_map_history(id, association, positions, before_write)
    }

    pub(crate) fn write_pcm_channel_map<E: From<AudioDeviceError>>(
        &mut self,
        id: &AudioControlId,
        association: AudioControlPcmAssociation,
        positions: &[AudioChannelMapPosition],
        before_write: impl FnOnce() -> Result<(), E>,
    ) -> Result<AudioControlCurrentChannelMap, E> {
        self.inner
            .write_pcm_channel_map(id, association, positions, before_write)
    }
}

/// Every step of one paired channel-map write; AudioPcmStream turns it into its owned report.
pub(crate) struct AudioControlChannelMapWriteHistory<E> {
    pub(crate) before: Option<AudioControlCurrentChannelMap>,
    pub(crate) attempted: bool,
    pub(crate) acknowledged: bool,
    pub(crate) after: Option<AudioControlCurrentChannelMap>,
    pub(crate) primary: Option<E>,
    pub(crate) secondary: Option<AudioDeviceError>,
}

/// Kernel-observed identity of a connected Unix-stream peer at connection time; it does not
/// prevent that peer from passing its descriptor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioPeerCredentials {
    pub process_id: u32,
    pub user_id: u32,
    pub group_id: u32,
}

pub fn audio_effective_user_id() -> io::Result<u32> {
    linux_uapi::effective_user_id()
}

#[cfg(unix)]
pub fn audio_unix_peer_credentials(
    stream: &std::os::unix::net::UnixStream,
) -> io::Result<AudioPeerCredentials> {
    linux_uapi::unix_peer_credentials(stream)
}

pub(crate) const AUDIO_KERNEL_EVENT_BYTES: usize = 8_192;

pub(crate) struct AudioKernelEventDatagram {
    pub(crate) bytes: [u8; AUDIO_KERNEL_EVENT_BYTES],
    pub(crate) length: usize,
    pub(crate) authenticated: bool,
    pub(crate) truncated: bool,
}

pub(crate) struct AudioKernelEventSocket {
    inner: linux_uapi::KernelEventSocket,
}

impl AudioKernelEventSocket {
    pub(crate) fn open() -> io::Result<Self> {
        Ok(Self {
            inner: linux_uapi::KernelEventSocket::open()?,
        })
    }

    pub(crate) fn receive(&mut self) -> io::Result<Option<AudioKernelEventDatagram>> {
        self.inner.receive()
    }
}
