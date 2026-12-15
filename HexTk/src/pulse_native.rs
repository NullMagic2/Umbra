//! Module: hex_toolkit::pulse_native
//! Purpose: Own an explicit bounded PulseAudio native Unix connection and PCM streams.
//! Created: 2026-10-24
//! Architecture: Caller-driven nonblocking socket turns retain framing, commands,
//! subscription events and copied PCM. Protocol 16 deliberately disables SHM,
//! MEMFD, credentials passing, codec extensions and implicit reconnect/replay.
//! Wire reference: PulseAudio v17.0 native-common.h, pstream.c, tagstruct.c,
//! protocol-native.c and pulse/stream.c; independently written Rust only.

#![cfg(unix)]

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::fs::File;
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

pub const PULSE_NATIVE_PROTOCOL_VERSION: u32 = 16;
pub const PULSE_NATIVE_COOKIE_BYTES: usize = 256;
pub const MAX_PULSE_NATIVE_PACKET_BYTES: usize = 1024 * 1024;
pub const MAX_PULSE_NATIVE_QUEUED_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_PULSE_NATIVE_EVENT_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_PULSE_NATIVE_EVENTS: usize = 128;
pub const MAX_PULSE_NATIVE_CHANNELS: usize = 32;
pub const MAX_PULSE_NATIVE_TEXT_BYTES: usize = 1024;
pub const PULSE_NATIVE_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

const DESCRIPTOR_BYTES: usize = 20;
const WORD_BYTES: usize = 4;
const PUMP_IO_TURNS: usize = 64;
const PUMP_BYTE_BUDGET: usize = 256 * 1024;
const INVALID_INDEX: u32 = u32::MAX;
const PROTOCOL_VERSION_MASK: u32 = 0xffff;
const MAX_SAMPLE_RATE: u32 = 384_000;
const MAX_CHANNEL_POSITION: u8 = 50;
const MAX_CREDIT_BYTES: u64 = u32::MAX as u64;
const NORMAL_VOLUME: u32 = 65_536;
const MAX_RAW_VOLUME: u32 = u32::MAX / 2;
const SUBSCRIPTION_MASK: u32 = 0x02ff;
const EXACT_STREAM_FLAGS: [bool; 7] = [true, true, false, false, false, false, false];

const ERROR: u32 = 0;
const REPLY: u32 = 2;
const CREATE_PLAYBACK: u32 = 3;
const DELETE_PLAYBACK: u32 = 4;
const CREATE_CAPTURE: u32 = 5;
const DELETE_CAPTURE: u32 = 6;
const AUTH: u32 = 8;
const SET_CLIENT_NAME: u32 = 9;
const DRAIN_PLAYBACK: u32 = 12;
const GET_SERVER_INFO: u32 = 20;
const GET_SINKS: u32 = 22;
const GET_SOURCES: u32 = 24;
const GET_SINK_INPUTS: u32 = 30;
const GET_SOURCE_OUTPUTS: u32 = 32;
const SUBSCRIBE: u32 = 35;
const SET_SINK_VOLUME: u32 = 36;
const SET_SOURCE_VOLUME: u32 = 38;
const SET_SINK_MUTE: u32 = 39;
const SET_SOURCE_MUTE: u32 = 40;
const CORK_PLAYBACK: u32 = 41;
const FLUSH_PLAYBACK: u32 = 42;
const SET_DEFAULT_SINK: u32 = 44;
const SET_DEFAULT_SOURCE: u32 = 45;
const CORK_CAPTURE: u32 = 58;
const FLUSH_CAPTURE: u32 = 59;
const REQUEST: u32 = 61;
const OVERFLOW: u32 = 62;
const UNDERFLOW: u32 = 63;
const PLAYBACK_KILLED: u32 = 64;
const CAPTURE_KILLED: u32 = 65;
const SUBSCRIBE_EVENT: u32 = 66;
const MOVE_SINK_INPUT: u32 = 67;
const MOVE_SOURCE_OUTPUT: u32 = 68;
const PLAYBACK_SUSPENDED: u32 = 76;
const CAPTURE_SUSPENDED: u32 = 77;
const PLAYBACK_MOVED: u32 = 78;
const CAPTURE_MOVED: u32 = 79;
const STARTED: u32 = 86;
const GET_CARDS: u32 = 89;
const SET_CARD_PROFILE: u32 = 90;
const PLAYBACK_BUFFER_CHANGED: u32 = 94;
const CAPTURE_BUFFER_CHANGED: u32 = 95;
const SET_SINK_PORT: u32 = 96;
const SET_SOURCE_PORT: u32 = 97;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PulseNativeError {
    Io(String),
    InvalidCookie,
    InvalidText,
    InvalidSampleSpec,
    InvalidBuffer,
    UnsupportedVersion(u32),
    UnsupportedFlags(u32),
    Malformed(&'static str),
    Limit(&'static str),
    Backpressure,
    NotReady,
    ForeignStream,
    UnknownStream,
    StreamBusy,
    StreamKilled,
    NoPlaybackCredit,
    IdentityExhausted,
    Server(u32),
    RequestTimeout(u32),
    Disconnected,
    Closed,
}

impl fmt::Display for PulseNativeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PulseAudio native: {self:?}")
    }
}

impl std::error::Error for PulseNativeError {}

/// Authentication input is explicit; no environment paths, autospawn or fallback
/// credentials are consulted. Debug never formats cookie bytes.
pub struct PulseNativeCookie([u8; PULSE_NATIVE_COOKIE_BYTES]);

impl PulseNativeCookie {
    pub fn from_bytes(bytes: [u8; PULSE_NATIVE_COOKIE_BYTES]) -> Self {
        Self(bytes)
    }

    pub fn read_from(path: impl AsRef<Path>) -> Result<Self, PulseNativeError> {
        let mut file = File::open(path).map_err(io_error)?;
        let mut bytes = [0; PULSE_NATIVE_COOKIE_BYTES];
        file.read_exact(&mut bytes)
            .map_err(|_| PulseNativeError::InvalidCookie)?;
        let mut extra = [0];
        if file.read(&mut extra).map_err(io_error)? != 0 {
            return Err(PulseNativeError::InvalidCookie);
        }
        Ok(Self(bytes))
    }
}

impl fmt::Debug for PulseNativeCookie {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PulseNativeCookie([redacted])")
    }
}

impl Drop for PulseNativeCookie {
    fn drop(&mut self) {
        self.0.fill(0);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PulseNativeDirection {
    Playback,
    Capture,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PulseNativeSampleFormat {
    Signed16LittleEndian,
    Float32LittleEndian,
}

impl PulseNativeSampleFormat {
    fn wire(self) -> u8 {
        match self {
            Self::Signed16LittleEndian => 3,
            Self::Float32LittleEndian => 5,
        }
    }

    fn sample_bytes(self) -> usize {
        match self {
            Self::Signed16LittleEndian => 2,
            Self::Float32LittleEndian => 4,
        }
    }
}

/// Positions are exact PulseAudio protocol identities, not inferred physical
/// speaker wiring. PCM is interleaved in this order; conversion is caller-owned.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PulseNativeSampleSpec {
    pub format: PulseNativeSampleFormat,
    pub rate: u32,
    pub positions: Vec<u8>,
}

impl PulseNativeSampleSpec {
    pub fn validate(&self) -> Result<(), PulseNativeError> {
        if self.rate == 0
            || self.rate > MAX_SAMPLE_RATE
            || self.positions.is_empty()
            || self.positions.len() > MAX_PULSE_NATIVE_CHANNELS
            || self.positions.iter().enumerate().any(|(index, position)| {
                *position > MAX_CHANNEL_POSITION || self.positions[..index].contains(position)
            })
        {
            return Err(PulseNativeError::InvalidSampleSpec);
        }
        Ok(())
    }

    pub fn frame_bytes(&self) -> usize {
        self.format.sample_bytes() * self.positions.len()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PulseNativeBufferAttributes {
    pub maximum_bytes: u32,
    pub target_bytes: u32,
    pub prebuffer_bytes: u32,
    pub minimum_request_bytes: u32,
    pub capture_fragment_bytes: u32,
}

impl PulseNativeBufferAttributes {
    fn validate(
        self,
        frame_bytes: usize,
        direction: PulseNativeDirection,
    ) -> Result<(), PulseNativeError> {
        let maximum = self.maximum_bytes as usize;
        if maximum == 0 || maximum > MAX_PULSE_NATIVE_QUEUED_BYTES || maximum % frame_bytes != 0 {
            return Err(PulseNativeError::InvalidBuffer);
        }
        let fields = match direction {
            PulseNativeDirection::Playback => [
                self.target_bytes,
                self.prebuffer_bytes,
                self.minimum_request_bytes,
            ],
            PulseNativeDirection::Capture => [
                self.capture_fragment_bytes,
                self.capture_fragment_bytes,
                self.capture_fragment_bytes,
            ],
        };
        if fields
            .iter()
            .any(|value| *value > self.maximum_bytes || *value as usize % frame_bytes != 0)
            || (direction == PulseNativeDirection::Playback
                && (self.target_bytes == 0
                    || self.minimum_request_bytes == 0
                    || self.prebuffer_bytes > self.target_bytes))
            || (direction == PulseNativeDirection::Capture
                && (self.capture_fragment_bytes == 0
                    || self.capture_fragment_bytes as usize > MAX_PULSE_NATIVE_PACKET_BYTES))
        {
            return Err(PulseNativeError::InvalidBuffer);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PulseNativeStreamConfig {
    pub direction: PulseNativeDirection,
    pub endpoint_name: Option<String>,
    pub media_name: String,
    pub sample: PulseNativeSampleSpec,
    pub buffer: PulseNativeBufferAttributes,
    pub start_corked: bool,
}

#[derive(Clone, Debug)]
pub struct PulseNativeStream {
    owner: Weak<()>,
    identity: u32,
    channel: u32,
    direction: PulseNativeDirection,
}

impl PulseNativeStream {
    pub fn channel(&self) -> u32 {
        self.channel
    }

    pub fn direction(&self) -> PulseNativeDirection {
        self.direction
    }
}

impl PartialEq for PulseNativeStream {
    fn eq(&self, other: &Self) -> bool {
        Weak::ptr_eq(&self.owner, &other.owner)
            && self.identity == other.identity
            && self.channel == other.channel
            && self.direction == other.direction
    }
}

impl Eq for PulseNativeStream {}

#[derive(Clone, Debug)]
pub struct PulseNativeStreamState {
    pub stream: PulseNativeStream,
    pub application_stream_index: u32,
    pub endpoint_index: u32,
    pub endpoint_name: String,
    pub sample: PulseNativeSampleSpec,
    pub buffer: PulseNativeBufferAttributes,
    pub configured_latency_micros: u64,
    pub suspended: bool,
    pub corked: bool,
    pub playback_credit_bytes: u64,
    pub control_pending: Option<u32>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PulseNativeState {
    Authenticating,
    SettingClientName,
    Ready,
    Failed,
    Closed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PulseNativeQuery {
    Server,
    Sinks,
    Sources,
    SinkInputs,
    SourceOutputs,
    Cards,
}

/// Query replies keep protocol field order; the reader decodes bounded native tag values without
/// pactl. Borrowed data ties to the owned payload; discard the reader after a decode error.
#[derive(Clone, Debug, PartialEq)]
pub enum PulseNativeValue<'a> {
    String(Option<&'a str>),
    Unsigned32(u32),
    Unsigned8(u8),
    Unsigned64(u64),
    Signed64(i64),
    Boolean(bool),
    Microseconds(u64),
    Timeval { seconds: u32, microseconds: u32 },
    Bytes(&'a [u8]),
    SampleSpec { format: u8, channels: u8, rate: u32 },
    ChannelMap(&'a [u8]),
    ChannelVolumes(Vec<u32>),
    Volume(u32),
    Properties(Vec<(&'a str, &'a [u8])>),
}

pub struct PulseNativeTagReader<'a> {
    reader: Reader<'a>,
}

impl<'a> PulseNativeTagReader<'a> {
    pub fn new(bytes: &'a [u8]) -> Result<Self, PulseNativeError> {
        if bytes.len() > MAX_PULSE_NATIVE_PACKET_BYTES {
            return Err(PulseNativeError::Limit("tag payload bytes"));
        }
        Ok(Self {
            reader: Reader::new(bytes),
        })
    }

    pub fn remaining(&self) -> &'a [u8] {
        self.reader.remaining()
    }

    pub fn next_value(&mut self) -> Result<Option<PulseNativeValue<'a>>, PulseNativeError> {
        if self.reader.remaining().is_empty() {
            return Ok(None);
        }
        // Bounds the quadratic duplicate-key check on server input.
        const MAX_PROPERTIES: usize = 256;
        let kind = self.reader.remaining()[0];
        let value = match kind {
            b't' | b'N' => PulseNativeValue::String(self.reader.string()?),
            b'L' => PulseNativeValue::Unsigned32(self.reader.u32()?),
            b'B' => {
                self.reader.tag(kind)?;
                PulseNativeValue::Unsigned8(self.reader.take(1)?[0])
            }
            b'R' | b'r' | b'U' => {
                self.reader.tag(kind)?;
                let bytes = self.reader.take(8)?;
                let raw = u64::from_be_bytes([
                    bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
                ]);
                match kind {
                    b'R' => PulseNativeValue::Unsigned64(raw),
                    b'r' => PulseNativeValue::Signed64(raw as i64),
                    _ => PulseNativeValue::Microseconds(raw),
                }
            }
            b'1' | b'0' => PulseNativeValue::Boolean(self.reader.boolean()?),
            b'T' => {
                self.reader.tag(kind)?;
                let seconds = self.reader.raw_u32()?;
                let microseconds = self.reader.raw_u32()?;
                if microseconds >= 1_000_000 {
                    return Err(PulseNativeError::Malformed("timeval microseconds"));
                }
                PulseNativeValue::Timeval {
                    seconds,
                    microseconds,
                }
            }
            b'x' => {
                self.reader.tag(kind)?;
                let length = self.reader.raw_u32()? as usize;
                PulseNativeValue::Bytes(self.reader.take(length)?)
            }
            b'a' => {
                self.reader.tag(kind)?;
                let bytes = self.reader.take(2)?;
                let format = bytes[0];
                let channels = bytes[1];
                let rate = self.reader.raw_u32()?;
                if channels == 0 || channels as usize > MAX_PULSE_NATIVE_CHANNELS || rate == 0 {
                    return Err(PulseNativeError::InvalidSampleSpec);
                }
                PulseNativeValue::SampleSpec {
                    format,
                    channels,
                    rate,
                }
            }
            b'm' => {
                self.reader.tag(kind)?;
                let count = self.reader.take(1)?[0] as usize;
                if count == 0 || count > MAX_PULSE_NATIVE_CHANNELS {
                    return Err(PulseNativeError::InvalidSampleSpec);
                }
                let positions = self.reader.take(count)?;
                if positions
                    .iter()
                    .any(|position| *position > MAX_CHANNEL_POSITION)
                {
                    return Err(PulseNativeError::InvalidSampleSpec);
                }
                PulseNativeValue::ChannelMap(positions)
            }
            b'v' => {
                self.reader.tag(kind)?;
                let count = self.reader.take(1)?[0] as usize;
                if count > MAX_PULSE_NATIVE_CHANNELS {
                    return Err(PulseNativeError::Limit("volume channels"));
                }
                let volumes = (0..count)
                    .map(|_| self.reader.raw_u32())
                    .collect::<Result<_, _>>()?;
                PulseNativeValue::ChannelVolumes(volumes)
            }
            b'V' => {
                self.reader.tag(kind)?;
                PulseNativeValue::Volume(self.reader.raw_u32()?)
            }
            b'P' => {
                self.reader.tag(kind)?;
                let mut fields = Vec::new();
                while let Some(key) = self.reader.string()? {
                    if fields.len() >= MAX_PROPERTIES {
                        return Err(PulseNativeError::Limit("property fields"));
                    }
                    validate_text(key)?;
                    if fields.iter().any(|(existing, _)| *existing == key) {
                        return Err(PulseNativeError::Malformed("duplicate property"));
                    }
                    let length = self.reader.u32()? as usize;
                    self.reader.tag(b'x')?;
                    if self.reader.raw_u32()? as usize != length {
                        return Err(PulseNativeError::Malformed("property length"));
                    }
                    fields.push((key, self.reader.take(length)?));
                }
                PulseNativeValue::Properties(fields)
            }
            _ => return Err(PulseNativeError::Malformed("unsupported native tag")),
        };
        Ok(Some(value))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PulseNativeStreamControl {
    Cork(bool),
    Flush,
    Drain,
    Delete,
}

/// Every payload is owned. Socket completion is not server consumption or actual
/// playback; command acknowledgement is separate from subscription/readback.
#[derive(Debug)]
pub enum PulseNativeEvent {
    Ready {
        server_protocol: u32,
        client_index: u32,
    },
    Reply {
        tag: u32,
        command: u32,
        result: Result<Vec<u8>, u32>,
    },
    StreamCreated {
        tag: u32,
        state: PulseNativeStreamState,
    },
    PlaybackCredit {
        stream: PulseNativeStream,
        additional_bytes: u32,
        available_bytes: u64,
    },
    PlaybackSent {
        stream: PulseNativeStream,
        bytes: Vec<u8>,
    },
    Captured {
        stream: PulseNativeStream,
        bytes: Vec<u8>,
    },
    Subscription {
        facility: u8,
        operation: PulseNativeChange,
        index: u32,
    },
    StreamNotice {
        stream: PulseNativeStream,
        notice: PulseNativeStreamNotice,
    },
    Unsolicited {
        command: u32,
        tag: u32,
        payload: Vec<u8>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PulseNativeChange {
    New,
    Changed,
    Removed,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PulseNativeStreamNotice {
    Started,
    Underflow,
    Overflow,
    Suspended(bool),
    Moved,
    BufferChanged,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PulseNativePumpReport {
    pub read_bytes: usize,
    pub written_bytes: usize,
    pub received_frames: usize,
    pub would_block: bool,
    pub backpressured: bool,
}

#[derive(Debug)]
pub struct PulseNativePlaybackRejection {
    pub bytes: Vec<u8>,
    pub reason: PulseNativeError,
}

#[derive(Debug)]
pub struct PulseNativePendingPlayback {
    pub stream: PulseNativeStream,
    pub bytes: Vec<u8>,
    pub header_bytes_sent: usize,
    pub payload_bytes_sent: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PulseNativePendingRequest {
    pub tag: u32,
    pub command: u32,
    pub wire_bytes_sent: usize,
    pub creating: Option<PulseNativeStreamConfig>,
    pub body: Vec<u8>,
}

/// Retirement owns pending data and exact socket progress. An unacknowledged request or partially
/// sent PCM is never replayed on another connection; closing releases server stream ownership.
#[derive(Debug)]
pub struct PulseNativeRetired {
    pub failure: Option<PulseNativeError>,
    pub shutdown_error: Option<String>,
    pub playback: Vec<PulseNativePendingPlayback>,
    pub requests: Vec<PulseNativePendingRequest>,
    pub events: VecDeque<PulseNativeEvent>,
    pub partial_header: Vec<u8>,
    pub partial_payload: Vec<u8>,
    pub expected_payload_bytes: usize,
}

#[derive(Clone)]
enum PendingKind {
    Auth,
    Name,
    Plain,
    Query,
    Create(PulseNativeStreamConfig),
    Control(PulseNativeStream, PulseNativeStreamControl),
}

struct PendingRequest {
    command: u32,
    kind: PendingKind,
    born: Instant,
    wire_sent: usize,
    body: Vec<u8>,
}

impl PendingRequest {
    fn into_public(self, tag: u32) -> PulseNativePendingRequest {
        PulseNativePendingRequest {
            tag,
            command: self.command,
            wire_bytes_sent: self.wire_sent,
            creating: match self.kind {
                PendingKind::Create(config) => Some(config),
                _ => None,
            },
            body: self.body,
        }
    }
}

struct Outbound {
    header: [u8; DESCRIPTOR_BYTES],
    header_sent: usize,
    payload: Vec<u8>,
    payload_sent: usize,
    tag: Option<u32>,
    playback: Option<PulseNativeStream>,
    secret: bool,
}

impl Drop for Outbound {
    fn drop(&mut self) {
        if self.secret {
            self.payload.fill(0);
        }
    }
}

/// Built on caller workers; connect may block. pump is bounded and nonblocking: no sleeping, user
/// code, reconnect or pactl. Backpressure stops reads; deadlines include pump wait; no retry.
pub struct PulseNativeConnection {
    socket: UnixStream,
    owner: Arc<()>,
    state: PulseNativeState,
    server_protocol: u32,
    client_name: String,
    next_tag: u32,
    pending: BTreeMap<u32, PendingRequest>,
    outgoing: VecDeque<Outbound>,
    outgoing_bytes: usize,
    events: VecDeque<PulseNativeEvent>,
    event_bytes: usize,
    streams: Vec<PulseNativeStreamState>,
    read_header: [u8; DESCRIPTOR_BYTES],
    header_read: usize,
    read_payload: Vec<u8>,
    payload_read: usize,
    failure: Option<PulseNativeError>,
}

impl fmt::Debug for PulseNativeConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PulseNativeConnection")
            .field("state", &self.state)
            .field("pending", &self.pending.len())
            .field("streams", &self.streams.len())
            .field("outgoing_bytes", &self.outgoing_bytes)
            .field("event_bytes", &self.event_bytes)
            .finish()
    }
}

impl PulseNativeConnection {
    pub fn connect(
        path: impl AsRef<Path>,
        cookie: PulseNativeCookie,
        client_name: &str,
    ) -> Result<Self, PulseNativeError> {
        validate_text(client_name)?;
        let socket = UnixStream::connect(path).map_err(io_error)?;
        Self::from_stream(socket, cookie, client_name)
    }

    pub fn from_stream(
        socket: UnixStream,
        cookie: PulseNativeCookie,
        client_name: &str,
    ) -> Result<Self, PulseNativeError> {
        validate_text(client_name)?;
        socket.set_nonblocking(true).map_err(io_error)?;
        let mut connection = Self {
            socket,
            owner: Arc::new(()),
            state: PulseNativeState::Authenticating,
            server_protocol: 0,
            client_name: client_name.to_owned(),
            next_tag: 0,
            pending: BTreeMap::new(),
            outgoing: VecDeque::new(),
            outgoing_bytes: 0,
            events: VecDeque::new(),
            event_bytes: 0,
            streams: Vec::new(),
            read_header: [0; DESCRIPTOR_BYTES],
            header_read: 0,
            read_payload: Vec::new(),
            payload_read: 0,
            failure: None,
        };
        let mut body = Tags::new();
        body.u32(PULSE_NATIVE_PROTOCOL_VERSION);
        body.arbitrary(&cookie.0);
        connection.enqueue(AUTH, body.bytes, PendingKind::Auth, true)?;
        Ok(connection)
    }

    pub fn state(&self) -> PulseNativeState {
        self.state
    }

    pub fn streams(&self) -> &[PulseNativeStreamState] {
        &self.streams
    }

    pub fn stream_state(
        &self,
        stream: &PulseNativeStream,
    ) -> Result<&PulseNativeStreamState, PulseNativeError> {
        let index = self.stream_index(stream)?;
        Ok(&self.streams[index])
    }

    pub fn next_event(&mut self) -> Option<PulseNativeEvent> {
        let event = self.events.pop_front()?;
        self.event_bytes -= event_payload_bytes(&event);
        Some(event)
    }

    pub fn subscribe(&mut self, mask: u32) -> Result<u32, PulseNativeError> {
        self.require_ready()?;
        if mask & !SUBSCRIPTION_MASK != 0 {
            return Err(PulseNativeError::UnsupportedFlags(mask));
        }
        let mut body = Tags::new();
        body.u32(mask);
        self.enqueue(SUBSCRIBE, body.bytes, PendingKind::Plain, false)
    }

    pub fn query(&mut self, query: PulseNativeQuery) -> Result<u32, PulseNativeError> {
        self.require_ready()?;
        let command = match query {
            PulseNativeQuery::Server => GET_SERVER_INFO,
            PulseNativeQuery::Sinks => GET_SINKS,
            PulseNativeQuery::Sources => GET_SOURCES,
            PulseNativeQuery::SinkInputs => GET_SINK_INPUTS,
            PulseNativeQuery::SourceOutputs => GET_SOURCE_OUTPUTS,
            PulseNativeQuery::Cards => GET_CARDS,
        };
        self.enqueue(command, Vec::new(), PendingKind::Query, false)
    }

    pub fn set_volume(
        &mut self,
        direction: PulseNativeDirection,
        endpoint: &str,
        volumes: &[u32],
    ) -> Result<u32, PulseNativeError> {
        self.require_ready()?;
        validate_text(endpoint)?;
        if volumes.is_empty()
            || volumes.len() > MAX_PULSE_NATIVE_CHANNELS
            || volumes.iter().any(|volume| *volume > MAX_RAW_VOLUME)
        {
            return Err(PulseNativeError::InvalidBuffer);
        }
        let mut body = Tags::new();
        body.u32(INVALID_INDEX);
        body.string(Some(endpoint));
        body.cvolume(volumes);
        self.enqueue(
            by_direction(direction, SET_SINK_VOLUME, SET_SOURCE_VOLUME),
            body.bytes,
            PendingKind::Plain,
            false,
        )
    }

    pub fn set_muted(
        &mut self,
        direction: PulseNativeDirection,
        endpoint: &str,
        muted: bool,
    ) -> Result<u32, PulseNativeError> {
        self.require_ready()?;
        validate_text(endpoint)?;
        let mut body = Tags::new();
        body.u32(INVALID_INDEX);
        body.string(Some(endpoint));
        body.boolean(muted);
        self.enqueue(
            by_direction(direction, SET_SINK_MUTE, SET_SOURCE_MUTE),
            body.bytes,
            PendingKind::Plain,
            false,
        )
    }

    pub fn set_default(
        &mut self,
        direction: PulseNativeDirection,
        endpoint: &str,
    ) -> Result<u32, PulseNativeError> {
        self.require_ready()?;
        validate_text(endpoint)?;
        let mut body = Tags::new();
        body.string(Some(endpoint));
        self.enqueue(
            by_direction(direction, SET_DEFAULT_SINK, SET_DEFAULT_SOURCE),
            body.bytes,
            PendingKind::Plain,
            false,
        )
    }

    pub fn set_port(
        &mut self,
        direction: PulseNativeDirection,
        endpoint: &str,
        port: &str,
    ) -> Result<u32, PulseNativeError> {
        self.require_ready()?;
        validate_text(endpoint)?;
        validate_text(port)?;
        let mut body = Tags::new();
        body.u32(INVALID_INDEX);
        body.string(Some(endpoint));
        body.string(Some(port));
        self.enqueue(
            by_direction(direction, SET_SINK_PORT, SET_SOURCE_PORT),
            body.bytes,
            PendingKind::Plain,
            false,
        )
    }

    pub fn set_card_profile(&mut self, card: &str, profile: &str) -> Result<u32, PulseNativeError> {
        self.require_ready()?;
        validate_text(card)?;
        validate_text(profile)?;
        let mut body = Tags::new();
        body.u32(INVALID_INDEX);
        body.string(Some(card));
        body.string(Some(profile));
        self.enqueue(SET_CARD_PROFILE, body.bytes, PendingKind::Plain, false)
    }

    /// Application-stream indices are scoped to this live connection, not physical identity.
    /// Callers must observe their target; acknowledgement is not readback.
    pub fn move_application_stream(
        &mut self,
        direction: PulseNativeDirection,
        index: u32,
        endpoint: &str,
    ) -> Result<u32, PulseNativeError> {
        self.require_ready()?;
        validate_text(endpoint)?;
        if index == INVALID_INDEX {
            return Err(PulseNativeError::UnknownStream);
        }
        let mut body = Tags::new();
        body.u32(index);
        body.u32(INVALID_INDEX);
        body.string(Some(endpoint));
        self.enqueue(
            by_direction(direction, MOVE_SINK_INPUT, MOVE_SOURCE_OUTPUT),
            body.bytes,
            PendingKind::Plain,
            false,
        )
    }

    pub fn create_stream(
        &mut self,
        config: &PulseNativeStreamConfig,
    ) -> Result<u32, PulseNativeError> {
        self.require_ready()?;
        config.sample.validate()?;
        validate_text(&config.media_name)?;
        if let Some(name) = &config.endpoint_name {
            validate_text(name)?;
        }
        config
            .buffer
            .validate(config.sample.frame_bytes(), config.direction)?;
        let sync_id = self
            .next_tag
            .checked_add(1)
            .filter(|value| *value != INVALID_INDEX)
            .ok_or(PulseNativeError::IdentityExhausted)?;
        let mut body = Tags::new();
        body.sample(&config.sample);
        body.channel_map(&config.sample.positions);
        body.u32(INVALID_INDEX);
        body.string(config.endpoint_name.as_deref());
        body.u32(config.buffer.maximum_bytes);
        body.boolean(config.start_corked);
        if config.direction == PulseNativeDirection::Playback {
            body.u32(config.buffer.target_bytes);
            body.u32(config.buffer.prebuffer_bytes);
            body.u32(config.buffer.minimum_request_bytes);
            body.u32(sync_id);
            body.cvolume(&vec![NORMAL_VOLUME; config.sample.positions.len()]);
        } else {
            body.u32(config.buffer.capture_fragment_bytes);
        }
        for flag in EXACT_STREAM_FLAGS {
            body.boolean(flag);
        }
        body.boolean(false);
        body.boolean(false);
        body.properties(&[("media.name", &config.media_name)]);
        if config.direction == PulseNativeDirection::Capture {
            body.u32(INVALID_INDEX);
        }
        if config.direction == PulseNativeDirection::Playback {
            body.boolean(false);
        }
        body.boolean(false);
        if config.direction == PulseNativeDirection::Playback {
            body.boolean(false);
        }
        body.boolean(false);
        body.boolean(false);
        let command = by_direction(config.direction, CREATE_PLAYBACK, CREATE_CAPTURE);
        self.enqueue(
            command,
            body.bytes,
            PendingKind::Create(config.clone()),
            false,
        )
    }

    /// Cancellation only removes packets with zero socket progress; a partial frame cannot be
    /// skipped, so retire the connection to recover those owners with exact progress.
    pub fn cancel_queued_request(
        &mut self,
        tag: u32,
    ) -> Result<Option<PulseNativePendingRequest>, PulseNativeError> {
        self.require_ready()?;
        let Some(position) = self.outgoing.iter().position(|packet| {
            packet.tag == Some(tag) && packet.header_sent == 0 && packet.payload_sent == 0
        }) else {
            return Ok(None);
        };
        let pending = self
            .pending
            .get(&tag)
            .ok_or(PulseNativeError::Malformed("queued request owner"))?;
        if matches!(pending.kind, PendingKind::Auth | PendingKind::Name) {
            return Err(PulseNativeError::NotReady);
        }
        if let PendingKind::Control(stream, _) = &pending.kind {
            let index = self.stream_index(stream)?;
            self.streams[index].control_pending = None;
        }
        let packet = self
            .outgoing
            .remove(position)
            .ok_or(PulseNativeError::Malformed("cancel request packet"))?;
        self.outgoing_bytes -= DESCRIPTOR_BYTES + packet.payload.capacity();
        let pending = self
            .pending
            .remove(&tag)
            .ok_or(PulseNativeError::Malformed("cancel request owner"))?;
        Ok(Some(pending.into_public(tag)))
    }

    pub fn cancel_queued_playback(
        &mut self,
        stream: &PulseNativeStream,
    ) -> Result<Vec<Vec<u8>>, PulseNativeError> {
        self.require_ready()?;
        let index = self.stream_index(stream)?;
        if self.outgoing.iter().any(|packet| {
            packet.playback.as_ref() == Some(stream)
                && (packet.header_sent != 0 || packet.payload_sent != 0)
        }) {
            return Err(PulseNativeError::StreamBusy);
        }
        let restored = self
            .outgoing
            .iter()
            .filter(|packet| packet.playback.as_ref() == Some(stream))
            .map(|packet| packet.payload.len() as u64)
            .sum::<u64>();
        let credit = self.streams[index]
            .playback_credit_bytes
            .checked_add(restored)
            .filter(|value| *value <= MAX_CREDIT_BYTES)
            .ok_or(PulseNativeError::Limit("restored playback credit"))?;
        let mut bytes = Vec::new();
        while let Some(position) = self
            .outgoing
            .iter()
            .position(|packet| packet.playback.as_ref() == Some(stream))
        {
            let mut packet = self
                .outgoing
                .remove(position)
                .ok_or(PulseNativeError::Malformed("cancel playback packet"))?;
            self.outgoing_bytes -= DESCRIPTOR_BYTES + packet.payload.capacity();
            bytes.push(std::mem::take(&mut packet.payload));
        }
        self.streams[index].playback_credit_bytes = credit;
        Ok(bytes)
    }

    pub fn control_stream(
        &mut self,
        stream: &PulseNativeStream,
        control: PulseNativeStreamControl,
    ) -> Result<u32, PulseNativeError> {
        self.require_ready()?;
        let index = self.stream_index(stream)?;
        if self.streams[index].control_pending.is_some()
            || self
                .outgoing
                .iter()
                .any(|packet| packet.playback.as_ref() == Some(stream))
        {
            return Err(PulseNativeError::StreamBusy);
        }
        // Pulse's native client keeps requested-byte accounting on flush (v17 stream.c:2217);
        // resetting would diverge from the server. The control barrier blocks writes until acked.
        let command = match (stream.direction, control) {
            (PulseNativeDirection::Playback, PulseNativeStreamControl::Cork(_)) => CORK_PLAYBACK,
            (PulseNativeDirection::Capture, PulseNativeStreamControl::Cork(_)) => CORK_CAPTURE,
            (PulseNativeDirection::Playback, PulseNativeStreamControl::Flush) => FLUSH_PLAYBACK,
            (PulseNativeDirection::Capture, PulseNativeStreamControl::Flush) => FLUSH_CAPTURE,
            (PulseNativeDirection::Playback, PulseNativeStreamControl::Drain) => DRAIN_PLAYBACK,
            (PulseNativeDirection::Capture, PulseNativeStreamControl::Drain) => {
                return Err(PulseNativeError::InvalidBuffer);
            }
            (PulseNativeDirection::Playback, PulseNativeStreamControl::Delete) => DELETE_PLAYBACK,
            (PulseNativeDirection::Capture, PulseNativeStreamControl::Delete) => DELETE_CAPTURE,
        };
        let mut body = Tags::new();
        body.u32(stream.channel);
        if let PulseNativeStreamControl::Cork(corked) = control {
            body.boolean(corked);
        }
        let tag = self.enqueue(
            command,
            body.bytes,
            PendingKind::Control(stream.clone(), control),
            false,
        )?;
        self.streams[index].control_pending = Some(tag);
        Ok(tag)
    }

    pub fn queue_playback(
        &mut self,
        stream: &PulseNativeStream,
        bytes: Vec<u8>,
    ) -> Result<(), PulseNativePlaybackRejection> {
        let result = (|| {
            self.require_ready()?;
            let index = self.stream_index(stream)?;
            let state = &self.streams[index];
            if stream.direction != PulseNativeDirection::Playback
                || bytes.is_empty()
                || bytes.len() % state.sample.frame_bytes() != 0
            {
                return Err(PulseNativeError::InvalidBuffer);
            }
            if state.control_pending.is_some() {
                return Err(PulseNativeError::StreamBusy);
            }
            if bytes.len() as u64 > state.playback_credit_bytes {
                return Err(PulseNativeError::NoPlaybackCredit);
            }
            self.admit_outgoing(bytes.len(), bytes.capacity())?;
            Ok(index)
        })();
        let index = match result {
            Ok(index) => index,
            Err(reason) => return Err(PulseNativePlaybackRejection { bytes, reason }),
        };
        self.streams[index].playback_credit_bytes -= bytes.len() as u64;
        self.outgoing_bytes += DESCRIPTOR_BYTES + bytes.capacity();
        self.outgoing.push_back(Outbound {
            header: descriptor(bytes.len(), stream.channel),
            header_sent: 0,
            payload: bytes,
            payload_sent: 0,
            tag: None,
            playback: Some(stream.clone()),
            secret: false,
        });
        Ok(())
    }

    pub fn pump(&mut self) -> Result<PulseNativePumpReport, PulseNativeError> {
        if let Some(error) = &self.failure {
            return Err(error.clone());
        }
        if self.state == PulseNativeState::Closed {
            return Err(PulseNativeError::Closed);
        }
        let result = self.pump_inner();
        if let Err(error) = &result {
            self.failure = Some(error.clone());
            self.state = PulseNativeState::Failed;
            let _ = self.socket.shutdown(Shutdown::Both);
        }
        result
    }

    pub fn retire(mut self) -> PulseNativeRetired {
        let shutdown_error = self
            .socket
            .shutdown(Shutdown::Both)
            .err()
            .map(|error| error.to_string());
        self.state = PulseNativeState::Closed;
        let mut playback = Vec::new();
        while let Some(mut packet) = self.outgoing.pop_front() {
            if let Some(stream) = packet.playback.take() {
                playback.push(PulseNativePendingPlayback {
                    stream,
                    bytes: std::mem::take(&mut packet.payload),
                    header_bytes_sent: packet.header_sent,
                    payload_bytes_sent: packet.payload_sent,
                });
            }
        }
        let requests = std::mem::take(&mut self.pending)
            .into_iter()
            .map(|(tag, request)| request.into_public(tag))
            .collect();
        self.read_payload.truncate(self.payload_read);
        PulseNativeRetired {
            failure: self.failure.take(),
            shutdown_error,
            playback,
            requests,
            events: std::mem::take(&mut self.events),
            partial_header: self.read_header[..self.header_read].to_vec(),
            partial_payload: std::mem::take(&mut self.read_payload),
            expected_payload_bytes: if self.header_read == DESCRIPTOR_BYTES {
                read_word(&self.read_header, 0) as usize
            } else {
                0
            },
        }
    }

    fn require_ready(&self) -> Result<(), PulseNativeError> {
        if self.state == PulseNativeState::Ready {
            Ok(())
        } else {
            Err(self.failure.clone().unwrap_or(PulseNativeError::NotReady))
        }
    }

    fn stream_index(&self, stream: &PulseNativeStream) -> Result<usize, PulseNativeError> {
        if !Weak::ptr_eq(&stream.owner, &Arc::downgrade(&self.owner)) {
            return Err(PulseNativeError::ForeignStream);
        }
        self.streams
            .iter()
            .position(|state| state.stream == *stream)
            .ok_or(PulseNativeError::UnknownStream)
    }

    fn channel_index(
        &self,
        channel: u32,
        direction: PulseNativeDirection,
    ) -> Result<usize, PulseNativeError> {
        self.streams
            .iter()
            .position(|state| {
                state.stream.channel == channel && state.stream.direction == direction
            })
            .ok_or(PulseNativeError::UnknownStream)
    }

    fn admit_outgoing(&mut self, length: usize, capacity: usize) -> Result<(), PulseNativeError> {
        if length > MAX_PULSE_NATIVE_PACKET_BYTES {
            return Err(PulseNativeError::Limit("packet bytes"));
        }
        if self.outgoing_bytes + DESCRIPTOR_BYTES + capacity > MAX_PULSE_NATIVE_QUEUED_BYTES {
            return Err(PulseNativeError::Backpressure);
        }
        Ok(())
    }

    fn enqueue(
        &mut self,
        command: u32,
        mut payload: Vec<u8>,
        kind: PendingKind,
        secret: bool,
    ) -> Result<u32, PulseNativeError> {
        let tag = self
            .next_tag
            .checked_add(1)
            .filter(|tag| *tag != INVALID_INDEX)
            .ok_or(PulseNativeError::IdentityExhausted)?;
        let mut tags = Tags::new();
        tags.u32(command);
        tags.u32(tag);
        tags.bytes.extend_from_slice(&payload);
        if secret {
            payload.fill(0);
        }
        if let Err(error) = self.admit_outgoing(tags.bytes.len(), tags.bytes.capacity()) {
            if secret {
                tags.bytes.fill(0);
            }
            return Err(error);
        }
        self.next_tag = tag;
        self.pending.insert(
            tag,
            PendingRequest {
                command,
                kind,
                born: Instant::now(),
                wire_sent: 0,
                body: if secret { Vec::new() } else { payload },
            },
        );
        self.outgoing_bytes += DESCRIPTOR_BYTES + tags.bytes.capacity();
        self.outgoing.push_back(Outbound {
            header: descriptor(tags.bytes.len(), INVALID_INDEX),
            header_sent: 0,
            payload: tags.bytes,
            payload_sent: 0,
            tag: Some(tag),
            playback: None,
            secret,
        });
        Ok(tag)
    }

    fn push_event(&mut self, event: PulseNativeEvent) -> Result<(), PulseNativeError> {
        let bytes = event_payload_bytes(&event);
        if self.events.len() >= MAX_PULSE_NATIVE_EVENTS
            || self
                .event_bytes
                .checked_add(bytes)
                .is_none_or(|total| total > MAX_PULSE_NATIVE_EVENT_BYTES)
        {
            return Err(PulseNativeError::Backpressure);
        }
        self.event_bytes += bytes;
        self.events.push_back(event);
        Ok(())
    }

    fn pump_inner(&mut self) -> Result<PulseNativePumpReport, PulseNativeError> {
        if let Some((&tag, _)) = self
            .pending
            .iter()
            .find(|(_, request)| request.born.elapsed() >= PULSE_NATIVE_REQUEST_TIMEOUT)
        {
            return Err(PulseNativeError::RequestTimeout(tag));
        }
        let mut report = PulseNativePumpReport::default();
        for _ in 0..PUMP_IO_TURNS {
            if report.written_bytes >= PUMP_BYTE_BUDGET || self.outgoing.is_empty() {
                break;
            }
            let packet = self
                .outgoing
                .front_mut()
                .ok_or(PulseNativeError::Malformed("write queue"))?;
            if packet.playback.is_some()
                && (self.events.len() >= MAX_PULSE_NATIVE_EVENTS
                    || self.event_bytes + packet.payload.capacity() > MAX_PULSE_NATIVE_EVENT_BYTES)
            {
                report.backpressured = true;
                break;
            }
            let bytes = if packet.header_sent < DESCRIPTOR_BYTES {
                &packet.header[packet.header_sent..]
            } else {
                &packet.payload[packet.payload_sent..]
            };
            let length = bytes.len().min(PUMP_BYTE_BUDGET - report.written_bytes);
            match self.socket.write(&bytes[..length]) {
                Ok(0) => return Err(PulseNativeError::Disconnected),
                Ok(written) => {
                    if packet.header_sent < DESCRIPTOR_BYTES {
                        packet.header_sent += written;
                    } else {
                        packet.payload_sent += written;
                    }
                    if let Some(tag) = packet.tag {
                        if let Some(request) = self.pending.get_mut(&tag) {
                            request.wire_sent += written;
                        }
                    }
                    report.written_bytes += written;
                    if packet.header_sent == DESCRIPTOR_BYTES
                        && packet.payload_sent == packet.payload.len()
                    {
                        let mut packet = self
                            .outgoing
                            .pop_front()
                            .ok_or(PulseNativeError::Malformed("write completion"))?;
                        self.outgoing_bytes -= DESCRIPTOR_BYTES + packet.payload.capacity();
                        if let Some(stream) = packet.playback.take() {
                            self.push_event(PulseNativeEvent::PlaybackSent {
                                stream,
                                bytes: std::mem::take(&mut packet.payload),
                            })?;
                        }
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    report.would_block = true;
                    break;
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(io_error(error)),
            }
        }
        for _ in 0..PUMP_IO_TURNS {
            if report.read_bytes >= PUMP_BYTE_BUDGET {
                break;
            }
            if self.events.len() >= MAX_PULSE_NATIVE_EVENTS {
                report.backpressured = true;
                break;
            }
            if self.header_read == DESCRIPTOR_BYTES {
                let expected = read_word(&self.read_header, 0) as usize;
                if expected == 0 || expected > MAX_PULSE_NATIVE_PACKET_BYTES {
                    return Err(PulseNativeError::Limit("incoming frame"));
                }
                let flags = read_word(&self.read_header, 4);
                if flags != 0
                    || read_word(&self.read_header, 2) != 0
                    || read_word(&self.read_header, 3) != 0
                {
                    return Err(PulseNativeError::UnsupportedFlags(flags));
                }
                if self.event_bytes + expected > MAX_PULSE_NATIVE_EVENT_BYTES {
                    report.backpressured = true;
                    break;
                }
                if self.read_payload.len() != expected {
                    self.read_payload.resize(expected, 0);
                }
                if self.event_bytes + self.read_payload.capacity() > MAX_PULSE_NATIVE_EVENT_BYTES {
                    report.backpressured = true;
                    break;
                }
                if self.payload_read == expected {
                    let channel = read_word(&self.read_header, 1);
                    let mut payload = std::mem::take(&mut self.read_payload);
                    if let Err(error) = self.receive_frame(channel, &mut payload) {
                        self.read_payload = payload;
                        return Err(error);
                    }
                    self.header_read = 0;
                    self.payload_read = 0;
                    report.received_frames += 1;
                    continue;
                }
            }
            let bytes = if self.header_read < DESCRIPTOR_BYTES {
                &mut self.read_header[self.header_read..]
            } else {
                &mut self.read_payload[self.payload_read..]
            };
            let length = bytes.len().min(PUMP_BYTE_BUDGET - report.read_bytes);
            match self.socket.read(&mut bytes[..length]) {
                Ok(0) => return Err(PulseNativeError::Disconnected),
                Ok(read) => {
                    if self.header_read < DESCRIPTOR_BYTES {
                        self.header_read += read;
                    } else {
                        self.payload_read += read;
                    }
                    report.read_bytes += read;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    report.would_block = true;
                    break;
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(io_error(error)),
            }
        }
        Ok(report)
    }

    fn receive_frame(
        &mut self,
        channel: u32,
        payload: &mut Vec<u8>,
    ) -> Result<(), PulseNativeError> {
        if channel != INVALID_INDEX {
            let index = self.channel_index(channel, PulseNativeDirection::Capture)?;
            let state = &self.streams[index];
            if payload.len() % state.sample.frame_bytes() != 0 {
                return Err(PulseNativeError::Malformed("unaligned capture"));
            }
            return self.push_event(PulseNativeEvent::Captured {
                stream: state.stream.clone(),
                bytes: std::mem::take(payload),
            });
        }
        let mut tags = Reader::new(&payload);
        let command = tags.u32()?;
        let tag = tags.u32()?;
        if command == REPLY || command == ERROR {
            return self.receive_reply(command, tag, tags);
        }
        match command {
            REQUEST => {
                let channel = tags.u32()?;
                let additional = tags.u32()?;
                tags.finish()?;
                let index = self.channel_index(channel, PulseNativeDirection::Playback)?;
                let state = &mut self.streams[index];
                state.playback_credit_bytes = state
                    .playback_credit_bytes
                    .checked_add(u64::from(additional))
                    .filter(|value| *value <= MAX_CREDIT_BYTES)
                    .ok_or(PulseNativeError::Limit("playback credit"))?;
                let event = PulseNativeEvent::PlaybackCredit {
                    stream: state.stream.clone(),
                    additional_bytes: additional,
                    available_bytes: state.playback_credit_bytes,
                };
                self.push_event(event)
            }
            SUBSCRIBE_EVENT => {
                let event = tags.u32()?;
                let index = tags.u32()?;
                tags.finish()?;
                let facility = (event & 0x0f) as u8;
                if facility > 9 || event & !0x3f != 0 {
                    return Err(PulseNativeError::Malformed("subscription event"));
                }
                let operation = match event & 0x30 {
                    0 => PulseNativeChange::New,
                    0x10 => PulseNativeChange::Changed,
                    0x20 => PulseNativeChange::Removed,
                    _ => return Err(PulseNativeError::Malformed("subscription operation")),
                };
                self.push_event(PulseNativeEvent::Subscription {
                    facility,
                    operation,
                    index,
                })
            }
            PLAYBACK_KILLED | CAPTURE_KILLED => {
                let _ = tags.u32()?;
                tags.finish()?;
                Err(PulseNativeError::StreamKilled)
            }
            OVERFLOW
            | UNDERFLOW
            | STARTED
            | PLAYBACK_SUSPENDED
            | CAPTURE_SUSPENDED
            | PLAYBACK_MOVED
            | CAPTURE_MOVED
            | PLAYBACK_BUFFER_CHANGED
            | CAPTURE_BUFFER_CHANGED => self.receive_stream_notice(command, tags),
            _ => self.push_event(PulseNativeEvent::Unsolicited {
                command,
                tag,
                payload: payload[tags.position..].to_vec(),
            }),
        }
    }

    fn receive_reply(
        &mut self,
        command: u32,
        tag: u32,
        mut tags: Reader<'_>,
    ) -> Result<(), PulseNativeError> {
        if self.outgoing.iter().any(|packet| packet.tag == Some(tag)) {
            return Err(PulseNativeError::Malformed("reply before complete request"));
        }
        let pending = self
            .pending
            .get(&tag)
            .ok_or(PulseNativeError::Malformed("unmatched reply"))?;
        let request_command = pending.command;
        let kind = pending.kind.clone();
        if command == ERROR {
            let code = tags.u32()?;
            tags.finish()?;
            if let PendingKind::Control(stream, _) = &kind {
                let index = self.stream_index(stream)?;
                self.streams[index].control_pending = None;
            }
            if matches!(kind, PendingKind::Auth | PendingKind::Name) {
                return Err(PulseNativeError::Server(code));
            }
            self.push_event(PulseNativeEvent::Reply {
                tag,
                command: request_command,
                result: Err(code),
            })?;
            self.pending.remove(&tag);
            return Ok(());
        }
        let result = match kind {
            PendingKind::Auth => {
                let version = tags.u32()?;
                tags.finish()?;
                if version & !PROTOCOL_VERSION_MASK != 0 {
                    return Err(PulseNativeError::UnsupportedFlags(version));
                }
                if version < PULSE_NATIVE_PROTOCOL_VERSION {
                    return Err(PulseNativeError::UnsupportedVersion(version));
                }
                self.server_protocol = version;
                let mut name = Tags::new();
                name.properties(&[("application.name", &self.client_name)]);
                self.enqueue(SET_CLIENT_NAME, name.bytes, PendingKind::Name, false)?;
                self.state = PulseNativeState::SettingClientName;
                Ok(())
            }
            PendingKind::Name => {
                let client_index = tags.u32()?;
                tags.finish()?;
                if client_index == INVALID_INDEX {
                    return Err(PulseNativeError::Malformed("client index"));
                }
                self.state = PulseNativeState::Ready;
                self.push_event(PulseNativeEvent::Ready {
                    server_protocol: self.server_protocol,
                    client_index,
                })
            }
            PendingKind::Create(config) => {
                let channel = tags.u32()?;
                let application_stream_index = tags.u32()?;
                if channel == INVALID_INDEX
                    || application_stream_index == INVALID_INDEX
                    || self.streams.iter().any(|state| {
                        state.stream.channel == channel
                            && state.stream.direction == config.direction
                    })
                {
                    return Err(PulseNativeError::Malformed("created stream identity"));
                }
                let credit = if config.direction == PulseNativeDirection::Playback {
                    u64::from(tags.u32()?)
                } else {
                    0
                };
                let buffer = tags.buffer(config.direction)?;
                let sample = tags.sample()?;
                if sample != config.sample {
                    return Err(PulseNativeError::Malformed("changed sample specification"));
                }
                buffer.validate(sample.frame_bytes(), config.direction)?;
                let endpoint_index = tags.u32()?;
                let endpoint_name = tags
                    .string()?
                    .ok_or(PulseNativeError::Malformed("endpoint name"))?
                    .to_owned();
                validate_text(&endpoint_name)?;
                if endpoint_index == INVALID_INDEX {
                    return Err(PulseNativeError::Malformed("endpoint index"));
                }
                let suspended = tags.boolean()?;
                let latency = tags.usec()?;
                tags.finish()?;
                let stream = PulseNativeStream {
                    owner: Arc::downgrade(&self.owner),
                    identity: tag,
                    channel,
                    direction: config.direction,
                };
                let state = PulseNativeStreamState {
                    stream,
                    application_stream_index,
                    endpoint_index,
                    endpoint_name,
                    sample,
                    buffer,
                    configured_latency_micros: latency,
                    suspended,
                    corked: config.start_corked,
                    playback_credit_bytes: credit,
                    control_pending: None,
                };
                self.streams.push(state.clone());
                self.push_event(PulseNativeEvent::StreamCreated { tag, state })
            }
            PendingKind::Control(stream, control) => {
                tags.finish()?;
                let index = self.stream_index(&stream)?;
                self.streams[index].control_pending = None;
                match control {
                    PulseNativeStreamControl::Cork(value) => self.streams[index].corked = value,
                    PulseNativeStreamControl::Delete => {
                        self.streams.remove(index);
                    }
                    _ => {}
                }
                self.push_event(PulseNativeEvent::Reply {
                    tag,
                    command: request_command,
                    result: Ok(Vec::new()),
                })
            }
            PendingKind::Plain => {
                tags.finish()?;
                self.push_event(PulseNativeEvent::Reply {
                    tag,
                    command: request_command,
                    result: Ok(Vec::new()),
                })
            }
            PendingKind::Query => self.push_event(PulseNativeEvent::Reply {
                tag,
                command: request_command,
                result: Ok(tags.remaining().to_vec()),
            }),
        };
        if result.is_ok() {
            self.pending.remove(&tag);
        }
        result
    }

    fn receive_stream_notice(
        &mut self,
        command: u32,
        mut tags: Reader<'_>,
    ) -> Result<(), PulseNativeError> {
        let channel = tags.u32()?;
        let direction = if matches!(
            command,
            CAPTURE_SUSPENDED | CAPTURE_MOVED | CAPTURE_BUFFER_CHANGED
        ) {
            PulseNativeDirection::Capture
        } else {
            PulseNativeDirection::Playback
        };
        let index = self.channel_index(channel, direction)?;
        let state = &mut self.streams[index];
        let notice = match command {
            OVERFLOW => PulseNativeStreamNotice::Overflow,
            UNDERFLOW => PulseNativeStreamNotice::Underflow,
            STARTED => PulseNativeStreamNotice::Started,
            PLAYBACK_SUSPENDED | CAPTURE_SUSPENDED => {
                let value = tags.boolean()?;
                state.suspended = value;
                PulseNativeStreamNotice::Suspended(value)
            }
            PLAYBACK_MOVED | CAPTURE_MOVED => {
                let endpoint_index = tags.u32()?;
                let name = tags
                    .string()?
                    .ok_or(PulseNativeError::Malformed("moved endpoint"))?
                    .to_owned();
                if endpoint_index == INVALID_INDEX {
                    return Err(PulseNativeError::Malformed("moved index"));
                }
                let suspended = tags.boolean()?;
                let buffer = tags.buffer(direction)?;
                buffer.validate(state.sample.frame_bytes(), direction)?;
                let latency = tags.usec()?;
                state.endpoint_index = endpoint_index;
                state.endpoint_name = name;
                state.suspended = suspended;
                state.buffer = buffer;
                state.configured_latency_micros = latency;
                PulseNativeStreamNotice::Moved
            }
            PLAYBACK_BUFFER_CHANGED | CAPTURE_BUFFER_CHANGED => {
                let buffer = tags.buffer(direction)?;
                buffer.validate(state.sample.frame_bytes(), direction)?;
                let latency = tags.usec()?;
                state.buffer = buffer;
                state.configured_latency_micros = latency;
                PulseNativeStreamNotice::BufferChanged
            }
            _ => return Err(PulseNativeError::Malformed("stream notice")),
        };
        tags.finish()?;
        let stream = state.stream.clone();
        self.push_event(PulseNativeEvent::StreamNotice { stream, notice })
    }
}

fn by_direction(direction: PulseNativeDirection, playback: u32, capture: u32) -> u32 {
    match direction {
        PulseNativeDirection::Playback => playback,
        PulseNativeDirection::Capture => capture,
    }
}

fn io_error(error: std::io::Error) -> PulseNativeError {
    PulseNativeError::Io(error.to_string())
}

fn validate_text(text: &str) -> Result<(), PulseNativeError> {
    if text.is_empty() || text.len() > MAX_PULSE_NATIVE_TEXT_BYTES || text.contains('\0') {
        Err(PulseNativeError::InvalidText)
    } else {
        Ok(())
    }
}

fn descriptor(length: usize, channel: u32) -> [u8; DESCRIPTOR_BYTES] {
    let mut bytes = [0; DESCRIPTOR_BYTES];
    bytes[..WORD_BYTES].copy_from_slice(&(length as u32).to_be_bytes());
    bytes[WORD_BYTES..WORD_BYTES * 2].copy_from_slice(&channel.to_be_bytes());
    bytes
}

fn read_word(bytes: &[u8], word: usize) -> u32 {
    let offset = word * WORD_BYTES;
    u32::from_be_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn event_payload_bytes(event: &PulseNativeEvent) -> usize {
    match event {
        PulseNativeEvent::Reply {
            result: Ok(bytes), ..
        }
        | PulseNativeEvent::PlaybackSent { bytes, .. }
        | PulseNativeEvent::Captured { bytes, .. }
        | PulseNativeEvent::Unsolicited { payload: bytes, .. } => bytes.capacity(),
        _ => 0,
    }
}

struct Tags {
    bytes: Vec<u8>,
}

impl Tags {
    fn new() -> Self {
        Self { bytes: Vec::new() }
    }

    fn u32(&mut self, value: u32) {
        self.bytes.push(b'L');
        self.bytes.extend_from_slice(&value.to_be_bytes());
    }

    fn boolean(&mut self, value: bool) {
        self.bytes.push(if value { b'1' } else { b'0' });
    }

    fn string(&mut self, value: Option<&str>) {
        if let Some(value) = value {
            self.bytes.push(b't');
            self.bytes.extend_from_slice(value.as_bytes());
            self.bytes.push(0);
        } else {
            self.bytes.push(b'N');
        }
    }

    fn arbitrary(&mut self, bytes: &[u8]) {
        self.bytes.push(b'x');
        self.bytes
            .extend_from_slice(&(bytes.len() as u32).to_be_bytes());
        self.bytes.extend_from_slice(bytes);
    }

    fn sample(&mut self, sample: &PulseNativeSampleSpec) {
        self.bytes.push(b'a');
        self.bytes.push(sample.format.wire());
        self.bytes.push(sample.positions.len() as u8);
        self.bytes.extend_from_slice(&sample.rate.to_be_bytes());
    }

    fn channel_map(&mut self, positions: &[u8]) {
        self.bytes.push(b'm');
        self.bytes.push(positions.len() as u8);
        self.bytes.extend_from_slice(positions);
    }

    fn cvolume(&mut self, volumes: &[u32]) {
        self.bytes.push(b'v');
        self.bytes.push(volumes.len() as u8);
        for volume in volumes {
            self.bytes.extend_from_slice(&volume.to_be_bytes());
        }
    }

    fn properties(&mut self, fields: &[(&str, &str)]) {
        self.bytes.push(b'P');
        for (key, value) in fields {
            self.string(Some(key));
            self.u32((value.len() + 1) as u32);
            let mut bytes = value.as_bytes().to_vec();
            bytes.push(0);
            self.arbitrary(&bytes);
        }
        self.string(None);
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    fn take(&mut self, length: usize) -> Result<&'a [u8], PulseNativeError> {
        let end = self
            .position
            .checked_add(length)
            .ok_or(PulseNativeError::Malformed("tag length overflow"))?;
        let bytes = self
            .bytes
            .get(self.position..end)
            .ok_or(PulseNativeError::Malformed("short tag"))?;
        self.position = end;
        Ok(bytes)
    }

    fn tag(&mut self, expected: u8) -> Result<(), PulseNativeError> {
        if self.take(1)?[0] == expected {
            Ok(())
        } else {
            Err(PulseNativeError::Malformed("tag type"))
        }
    }

    fn u32(&mut self) -> Result<u32, PulseNativeError> {
        self.tag(b'L')?;
        let bytes = self.take(WORD_BYTES)?;
        Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn raw_u32(&mut self) -> Result<u32, PulseNativeError> {
        let bytes = self.take(WORD_BYTES)?;
        Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn usec(&mut self) -> Result<u64, PulseNativeError> {
        self.tag(b'U')?;
        let bytes = self.take(8)?;
        Ok(u64::from_be_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }

    fn boolean(&mut self) -> Result<bool, PulseNativeError> {
        match self.take(1)?[0] {
            b'1' => Ok(true),
            b'0' => Ok(false),
            _ => Err(PulseNativeError::Malformed("boolean")),
        }
    }

    fn string(&mut self) -> Result<Option<&'a str>, PulseNativeError> {
        match self.take(1)?[0] {
            b'N' => Ok(None),
            b't' => {
                let remaining = self.remaining();
                let length = remaining
                    .iter()
                    .take(MAX_PULSE_NATIVE_TEXT_BYTES + 1)
                    .position(|byte| *byte == 0)
                    .ok_or(PulseNativeError::Limit("string bytes"))?;
                let text = std::str::from_utf8(self.take(length)?)
                    .map_err(|_| PulseNativeError::Malformed("UTF-8 string"))?;
                self.take(1)?;
                Ok(Some(text))
            }
            _ => Err(PulseNativeError::Malformed("string tag")),
        }
    }

    fn sample(&mut self) -> Result<PulseNativeSampleSpec, PulseNativeError> {
        self.tag(b'a')?;
        let raw = self.take(2)?;
        let format = match raw[0] {
            3 => PulseNativeSampleFormat::Signed16LittleEndian,
            5 => PulseNativeSampleFormat::Float32LittleEndian,
            _ => return Err(PulseNativeError::InvalidSampleSpec),
        };
        let channels = usize::from(raw[1]);
        let bytes = self.take(WORD_BYTES)?;
        let rate = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        self.tag(b'm')?;
        let count = usize::from(self.take(1)?[0]);
        if count != channels || count > MAX_PULSE_NATIVE_CHANNELS {
            return Err(PulseNativeError::InvalidSampleSpec);
        }
        let positions = self.take(count)?.to_vec();
        let sample = PulseNativeSampleSpec {
            format,
            rate,
            positions,
        };
        sample.validate()?;
        Ok(sample)
    }

    fn buffer(
        &mut self,
        direction: PulseNativeDirection,
    ) -> Result<PulseNativeBufferAttributes, PulseNativeError> {
        let maximum_bytes = self.u32()?;
        if direction == PulseNativeDirection::Playback {
            Ok(PulseNativeBufferAttributes {
                maximum_bytes,
                target_bytes: self.u32()?,
                prebuffer_bytes: self.u32()?,
                minimum_request_bytes: self.u32()?,
                capture_fragment_bytes: 0,
            })
        } else {
            Ok(PulseNativeBufferAttributes {
                maximum_bytes,
                target_bytes: 0,
                prebuffer_bytes: 0,
                minimum_request_bytes: 0,
                capture_fragment_bytes: self.u32()?,
            })
        }
    }

    fn remaining(&self) -> &'a [u8] {
        &self.bytes[self.position..]
    }

    fn finish(&self) -> Result<(), PulseNativeError> {
        if self.position == self.bytes.len() {
            Ok(())
        } else {
            Err(PulseNativeError::Malformed("trailing tags"))
        }
    }
}
