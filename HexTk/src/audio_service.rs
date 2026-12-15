//! Module: hex_toolkit::audio_service
//! Purpose: Own an optional authenticated local audio stream service and client.
//! Created: 2026-10-24
//! Architecture: Explicit Unix connections exchange bounded versioned PCM/control
//! frames with one serialized Rust backend. Linux peer credentials stay inside
//! audio_device's private ABI boundary; clients never receive native control access.

use crate::audio::{MAX_PCM_FRAMES, SoundMode, Volume};
use crate::audio_device::audio_effective_user_id;
#[cfg(unix)]
use crate::audio_device::audio_unix_peer_credentials;
use crate::identity::OwnerId;
use std::collections::VecDeque;
use std::error::Error;
use std::fmt;
use std::future::Future;
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub const AUDIO_SERVICE_PROTOCOL_VERSION: u16 = 1;
pub const MAX_AUDIO_SERVICE_CLIENTS: usize = 16;
pub const MAX_AUDIO_SERVICE_STREAMS: usize = 64;
pub const MAX_AUDIO_SERVICE_CLIENT_STREAMS: usize = 8;
pub const MAX_AUDIO_SERVICE_PACKET_BYTES: usize = 65_536;
pub const MAX_AUDIO_SERVICE_QUEUED_SAMPLES: usize = 1_048_576;
const MAGIC: [u8; 4] = *b"HXAS";
// Version 1 is little-endian: magic, u16 version/op, u64 sequence, u32 payload length, zero u32
// reserved. Replies set the high op bit and lead with u32 status; connection gives the session.
const HEADER_VERSION_OFFSET: usize = MAGIC.len();
const HEADER_OPERATION_OFFSET: usize = HEADER_VERSION_OFFSET + std::mem::size_of::<u16>();
const HEADER_SEQUENCE_OFFSET: usize = HEADER_OPERATION_OFFSET + std::mem::size_of::<u16>();
const HEADER_LENGTH_OFFSET: usize = HEADER_SEQUENCE_OFFSET + std::mem::size_of::<u64>();
const HEADER_RESERVED_OFFSET: usize = HEADER_LENGTH_OFFSET + std::mem::size_of::<u32>();
const HEADER_BYTES: usize = HEADER_RESERVED_OFFSET + std::mem::size_of::<u32>();
const HELLO_SESSION_OFFSET: usize = 0;
const HELLO_RATE_OFFSET: usize = HELLO_SESSION_OFFSET + std::mem::size_of::<u64>();
const HELLO_CHANNELS_OFFSET: usize = HELLO_RATE_OFFSET + std::mem::size_of::<u32>();
const HELLO_STREAMS_OFFSET: usize = HELLO_CHANNELS_OFFSET + std::mem::size_of::<u32>();
const HELLO_PACKET_OFFSET: usize = HELLO_STREAMS_OFFSET + std::mem::size_of::<u32>();
const HELLO_BYTES: usize = HELLO_PACKET_OFFSET + std::mem::size_of::<u32>();
const HANDLE_GENERATION_OFFSET: usize = std::mem::size_of::<u32>();
const HANDLE_BYTES: usize = HANDLE_GENERATION_OFFSET + std::mem::size_of::<u64>();
const SAMPLE_BYTES: usize = std::mem::size_of::<f32>();
const MAX_REPLY_BYTES: usize = 64;
const MIN_SAMPLE_RATE: u32 = 8_000;
const MAX_SAMPLE_RATE: u32 = 384_000;
const PRIVATE_DIRECTORY_MODE: u32 = 0o700;
const PRIVATE_SOCKET_MODE: u32 = 0o600;
const GROUP_OTHER_PERMISSIONS: u32 = 0o077;
const GROUP_OTHER_WRITE: u32 = 0o022;
const STICKY_DIRECTORY_BIT: u32 = 0o1000;
const ROOT_USER_ID: u32 = 0;
const MAX_UNIX_PATH_BYTES: usize = 107;
pub const AUDIO_SERVICE_IDLE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CLIENT_TIMEOUT: Duration = Duration::from_secs(30);
const POLL_INTERVAL: Duration = Duration::from_millis(2);
const OP_HELLO: u16 = 1;
const OP_CREATE: u16 = 2;
const OP_ENQUEUE: u16 = 3;
const OP_GAIN: u16 = 4;
const OP_MUTE: u16 = 5;
const OP_REMOVE: u16 = 6;
const OP_REPLY_FLAG: u16 = 0x8000;
const STATUS_OK: u32 = 0;
const STATUS_INVALID: u32 = 1;
const STATUS_QUOTA: u32 = 2;
const STATUS_STALE: u32 = 3;
const STATUS_UNSUPPORTED: u32 = 4;
const STATUS_BACKEND: u32 = 5;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioServiceFormat {
    pub sample_rate: u32,
    pub mode: SoundMode,
}

impl AudioServiceFormat {
    fn validate(self) -> Result<(), AudioServiceError> {
        if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&self.sample_rate) {
            return Err(AudioServiceError::InvalidConfiguration);
        }
        Ok(())
    }
}

/// Parent must be canonical, user-owned and deny group/other writes; ancestors trusted; the final
/// private dir must not exist. No stale socket is removed. Limits include reserved PCM capacity.
#[derive(Clone, Debug)]
pub struct AudioServiceConfig {
    pub directory: PathBuf,
    pub format: AudioServiceFormat,
    pub max_clients: usize,
    pub max_streams: usize,
    pub max_client_streams: usize,
    pub max_queued_samples: usize,
}

impl AudioServiceConfig {
    pub fn new(directory: PathBuf, format: AudioServiceFormat) -> Self {
        Self {
            directory,
            format,
            max_clients: MAX_AUDIO_SERVICE_CLIENTS,
            max_streams: MAX_AUDIO_SERVICE_STREAMS,
            max_client_streams: MAX_AUDIO_SERVICE_CLIENT_STREAMS,
            max_queued_samples: MAX_AUDIO_SERVICE_QUEUED_SAMPLES,
        }
    }

    fn validate(&self) -> Result<(), AudioServiceError> {
        self.format.validate()?;
        if !self.directory.is_absolute()
            || self.directory.file_name().is_none()
            || self.max_clients == 0
            || self.max_clients > MAX_AUDIO_SERVICE_CLIENTS
            || self.max_streams == 0
            || self.max_streams > MAX_AUDIO_SERVICE_STREAMS
            || self.max_client_streams == 0
            || self.max_client_streams > MAX_AUDIO_SERVICE_CLIENT_STREAMS
            || self.max_queued_samples == 0
            || self.max_queued_samples > MAX_AUDIO_SERVICE_QUEUED_SAMPLES
        {
            return Err(AudioServiceError::InvalidConfiguration);
        }
        Ok(())
    }

    pub fn socket_path(&self) -> PathBuf {
        self.directory.join("audio.sock")
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioServiceReject {
    InvalidRequest,
    QuotaExceeded,
    StaleStream,
    Unsupported,
    BackendUnavailable,
}

#[derive(Debug)]
pub enum AudioServiceError {
    InvalidConfiguration,
    UnsupportedPlatform,
    UnsafeDirectory,
    UnauthorizedPeer,
    Protocol,
    Disconnected,
    TimedOut,
    Closed,
    AlreadyTaken,
    Cancelled,
    WorkerPanicked,
    ShutdownDeferred,
    Rejected(AudioServiceReject),
    Io {
        operation: &'static str,
        source: io::Error,
    },
}

impl fmt::Display for AudioServiceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { operation, source } => {
                write!(formatter, "audio service {operation}: {source}")
            }
            error => write!(formatter, "audio service: {error:?}"),
        }
    }
}

impl Error for AudioServiceError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

fn service_io(operation: &'static str, source: io::Error) -> AudioServiceError {
    AudioServiceError::Io { operation, source }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Backend identities are minted only after authenticated admission. Service
/// ownership prevents equal wire slots from different listener instances aliasing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioServiceStreamId {
    owner: OwnerId,
    session: u64,
    slot: u32,
    generation: u64,
}

impl AudioServiceStreamId {
    pub const fn session(self) -> u64 {
        self.session
    }

    pub const fn slot(self) -> u32 {
        self.slot
    }

    pub const fn generation(self) -> u64 {
        self.generation
    }
}

/// Implementations do bounded nonblocking work, keep state on rejected calls and release all
/// session resources on removal. Runs on the listener worker, never a realtime callback.
pub trait AudioServiceBackend: Send + 'static {
    fn create(
        &mut self,
        id: AudioServiceStreamId,
        format: AudioServiceFormat,
        capacity_frames: usize,
    ) -> Result<(), AudioServiceReject>;

    fn enqueue(
        &mut self,
        id: AudioServiceStreamId,
        samples: &[f32],
    ) -> Result<usize, AudioServiceReject>;

    fn set_gain(
        &mut self,
        id: AudioServiceStreamId,
        gain: Volume,
    ) -> Result<(), AudioServiceReject>;

    fn set_muted(
        &mut self,
        id: AudioServiceStreamId,
        muted: bool,
    ) -> Result<(), AudioServiceReject>;

    /// Removing an already absent identity must be harmless.
    fn remove(&mut self, id: AudioServiceStreamId);
}

/// Counts describe this pull only: source_frames sums consumed frames across streams, silent_frames
/// counts output frames with no queued data. Muted data still counts as a source.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AudioServiceMixReport {
    pub frames: usize,
    pub source_frames: usize,
    pub silent_frames: usize,
    pub clipped_samples: usize,
}

struct MixerStream {
    id: AudioServiceStreamId,
    samples: Vec<f32>,
    read_frame: usize,
    frames: usize,
    gain: Volume,
    muted: bool,
}

struct MixerState {
    format: AudioServiceFormat,
    streams: Vec<MixerStream>,
    max_streams: usize,
    max_samples: usize,
    reserved_samples: usize,
}

/// Bounded backend with independent PCM queues and software controls; clone it to pull interleaved
/// output (no realtime guarantee). Underflow is silence; f64 sums clip. No sound card.
#[derive(Clone)]
pub struct AudioServiceMixer {
    state: Arc<Mutex<MixerState>>,
}

impl AudioServiceMixer {
    pub fn new(
        format: AudioServiceFormat,
        max_streams: usize,
        max_samples: usize,
    ) -> Result<Self, AudioServiceError> {
        format.validate()?;
        if max_streams == 0
            || max_streams > MAX_AUDIO_SERVICE_STREAMS
            || max_samples == 0
            || max_samples > MAX_AUDIO_SERVICE_QUEUED_SAMPLES
        {
            return Err(AudioServiceError::InvalidConfiguration);
        }
        let streams = Vec::with_capacity(max_streams);
        Ok(Self {
            state: Arc::new(Mutex::new(MixerState {
                format,
                streams,
                max_streams,
                max_samples,
                reserved_samples: 0,
            })),
        })
    }

    pub fn format(&self) -> AudioServiceFormat {
        lock(&self.state).format
    }

    pub fn stream_count(&self) -> usize {
        lock(&self.state).streams.len()
    }

    pub fn render_into(
        &self,
        output: &mut [f32],
    ) -> Result<AudioServiceMixReport, AudioServiceError> {
        let mut state = lock(&self.state);
        let channels = state.format.mode.channels().len();
        if output.len() % channels != 0 || output.len() / channels > MAX_PCM_FRAMES {
            return Err(AudioServiceError::Rejected(
                AudioServiceReject::InvalidRequest,
            ));
        }
        let frames = output.len() / channels;
        let mut report = AudioServiceMixReport {
            frames,
            ..AudioServiceMixReport::default()
        };
        let available = state
            .streams
            .iter()
            .map(|stream| stream.frames)
            .max()
            .unwrap_or(0);
        report.silent_frames = frames.saturating_sub(available);
        for frame in 0..frames {
            for channel in 0..channels {
                let mut mixed = 0.0_f64;
                for stream in &state.streams {
                    if frame < stream.frames && !stream.muted {
                        let capacity = stream.samples.len() / channels;
                        let index = ((stream.read_frame + frame) % capacity) * channels + channel;
                        mixed += f64::from(stream.samples[index]) * f64::from(stream.gain.value());
                    }
                }
                if !(-1.0..=1.0).contains(&mixed) {
                    report.clipped_samples += 1;
                }
                output[frame * channels + channel] = mixed.clamp(-1.0, 1.0) as f32;
            }
        }
        for stream in &mut state.streams {
            let consumed = frames.min(stream.frames);
            stream.read_frame = (stream.read_frame + consumed) % (stream.samples.len() / channels);
            stream.frames -= consumed;
            report.source_frames += consumed;
        }
        Ok(report)
    }
}

impl AudioServiceBackend for AudioServiceMixer {
    fn create(
        &mut self,
        id: AudioServiceStreamId,
        format: AudioServiceFormat,
        capacity_frames: usize,
    ) -> Result<(), AudioServiceReject> {
        let mut state = lock(&self.state);
        if state.format != format || capacity_frames == 0 || capacity_frames > MAX_PCM_FRAMES {
            return Err(AudioServiceReject::Unsupported);
        }
        if state.streams.iter().any(|stream| stream.id == id) {
            return Err(AudioServiceReject::StaleStream);
        }
        let count = capacity_frames
            .checked_mul(format.mode.channels().len())
            .ok_or(AudioServiceReject::QuotaExceeded)?;
        if state.streams.len() == state.max_streams
            || count > state.max_samples.saturating_sub(state.reserved_samples)
        {
            return Err(AudioServiceReject::QuotaExceeded);
        }
        state.streams.push(MixerStream {
            id,
            samples: vec![0.0; count],
            read_frame: 0,
            frames: 0,
            gain: Volume::FULL,
            muted: false,
        });
        state.reserved_samples += count;
        Ok(())
    }

    fn enqueue(
        &mut self,
        id: AudioServiceStreamId,
        samples: &[f32],
    ) -> Result<usize, AudioServiceReject> {
        let mut state = lock(&self.state);
        let channels = state.format.mode.channels().len();
        if samples.len() % channels != 0
            || samples.len() / channels > MAX_PCM_FRAMES
            || samples
                .iter()
                .any(|sample| !sample.is_finite() || !(-1.0..=1.0).contains(sample))
        {
            return Err(AudioServiceReject::InvalidRequest);
        }
        let stream = state
            .streams
            .iter_mut()
            .find(|stream| stream.id == id)
            .ok_or(AudioServiceReject::StaleStream)?;
        let capacity = stream.samples.len() / channels;
        let accepted = (samples.len() / channels).min(capacity - stream.frames);
        for frame in 0..accepted {
            let destination = ((stream.read_frame + stream.frames + frame) % capacity) * channels;
            stream.samples[destination..destination + channels]
                .copy_from_slice(&samples[frame * channels..(frame + 1) * channels]);
        }
        stream.frames += accepted;
        Ok(accepted)
    }

    fn set_gain(
        &mut self,
        id: AudioServiceStreamId,
        gain: Volume,
    ) -> Result<(), AudioServiceReject> {
        let mut state = lock(&self.state);
        let stream = state
            .streams
            .iter_mut()
            .find(|stream| stream.id == id)
            .ok_or(AudioServiceReject::StaleStream)?;
        stream.gain = gain;
        Ok(())
    }

    fn set_muted(
        &mut self,
        id: AudioServiceStreamId,
        muted: bool,
    ) -> Result<(), AudioServiceReject> {
        let mut state = lock(&self.state);
        let stream = state
            .streams
            .iter_mut()
            .find(|stream| stream.id == id)
            .ok_or(AudioServiceReject::StaleStream)?;
        stream.muted = muted;
        Ok(())
    }

    fn remove(&mut self, id: AudioServiceStreamId) {
        let mut state = lock(&self.state);
        if let Some(index) = state.streams.iter().position(|stream| stream.id == id) {
            let removed = state.streams.swap_remove(index);
            state.reserved_samples -= removed.samples.len();
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AudioServiceStatus {
    pub running: bool,
    pub clients: usize,
    pub streams: usize,
    pub reserved_samples: usize,
    pub rejected_connections: u64,
    pub rejected_packets: u64,
    pub completed_requests: u64,
}

struct ServiceShared {
    stop: AtomicBool,
    status: Mutex<AudioServiceStatus>,
}

/// Startup and shutdown are explicit; an idle client turn expires after AUDIO_SERVICE_IDLE_TIMEOUT.
/// Drop joins the worker and removes only its own socket; a blocking backend delays shutdown.
pub struct AudioService {
    shared: Arc<ServiceShared>,
    worker: Option<JoinHandle<Result<(), AudioServiceError>>>,
    #[cfg(unix)]
    paths: Option<ServicePaths>,
}

impl AudioService {
    pub fn start(
        config: AudioServiceConfig,
        backend: impl AudioServiceBackend,
    ) -> Result<Self, AudioServiceError> {
        config.validate()?;
        #[cfg(not(unix))]
        {
            let _ = backend;
            Err(AudioServiceError::UnsupportedPlatform)
        }
        #[cfg(unix)]
        {
            let uid = audio_effective_user_id().map_err(|error| service_io("identity", error))?;
            let (listener, paths) = ServicePaths::create(&config, uid)?;
            listener
                .set_nonblocking(true)
                .map_err(|error| service_io("listener mode", error))?;
            let shared = Arc::new(ServiceShared {
                stop: AtomicBool::new(false),
                status: Mutex::new(AudioServiceStatus {
                    running: true,
                    ..AudioServiceStatus::default()
                }),
            });
            let work_shared = shared.clone();
            let owner = OwnerId::new();
            let worker = thread::Builder::new()
                .name("hex-audio-service".to_owned())
                .spawn(move || {
                    let result = run_service(listener, config, backend, owner, uid, &work_shared);
                    let mut status = lock(&work_shared.status);
                    *status = AudioServiceStatus {
                        running: false,
                        clients: 0,
                        streams: 0,
                        reserved_samples: 0,
                        ..*status
                    };
                    result
                })
                .map_err(|error| service_io("spawn", error))?;
            Ok(Self {
                shared,
                worker: Some(worker),
                paths: Some(paths),
            })
        }
    }

    pub fn status(&self) -> AudioServiceStatus {
        *lock(&self.shared.status)
    }

    pub fn close(&mut self) -> Result<AudioServiceStatus, AudioServiceError> {
        self.shared.stop.store(true, Ordering::Release);
        let worker_result = if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            if worker.thread().id() == thread::current().id() {
                drop(worker);
                Err(AudioServiceError::ShutdownDeferred)
            } else {
                worker
                    .join()
                    .map_err(|_| AudioServiceError::WorkerPanicked)?
            }
        } else {
            Ok(())
        };
        #[cfg(unix)]
        let path_result = self.paths.take().map_or(Ok(()), |mut paths| paths.remove());
        #[cfg(not(unix))]
        let path_result = Ok(());
        worker_result?;
        path_result?;
        Ok(self.status())
    }
}

impl Drop for AudioService {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

#[cfg(unix)]
struct ServicePaths {
    directory: PathBuf,
    socket: PathBuf,
    directory_identity: (u64, u64),
    socket_identity: Option<(u64, u64)>,
    removed: bool,
}

#[cfg(unix)]
impl ServicePaths {
    fn create(
        config: &AudioServiceConfig,
        uid: u32,
    ) -> Result<(UnixListener, Self), AudioServiceError> {
        use std::os::unix::ffi::OsStrExt;
        let socket = config.socket_path();
        if socket.as_os_str().as_bytes().len() > MAX_UNIX_PATH_BYTES {
            return Err(AudioServiceError::InvalidConfiguration);
        }
        let parent = config
            .directory
            .parent()
            .ok_or(AudioServiceError::UnsafeDirectory)?;
        validate_parent_chain(parent, uid)?;
        let parent_metadata = std::fs::symlink_metadata(parent)
            .map_err(|error| service_io("parent metadata", error))?;
        if !parent_metadata.is_dir()
            || parent_metadata.uid() != uid
            || parent_metadata.mode() & GROUP_OTHER_WRITE != 0
        {
            return Err(AudioServiceError::UnsafeDirectory);
        }
        std::fs::DirBuilder::new()
            .mode(PRIVATE_DIRECTORY_MODE)
            .create(&config.directory)
            .map_err(|error| service_io("private directory create", error))?;
        let metadata = std::fs::symlink_metadata(&config.directory)
            .map_err(|error| service_io("private directory metadata", error))?;
        if !metadata.is_dir()
            || metadata.uid() != uid
            || metadata.mode() & GROUP_OTHER_PERMISSIONS != 0
        {
            return Err(AudioServiceError::UnsafeDirectory);
        }
        let mut paths = Self {
            directory: config.directory.clone(),
            socket: socket.clone(),
            directory_identity: (metadata.dev(), metadata.ino()),
            socket_identity: None,
            removed: false,
        };
        let listener = UnixListener::bind(&socket).map_err(|error| service_io("bind", error))?;
        let socket_metadata = std::fs::symlink_metadata(&socket)
            .map_err(|error| service_io("socket metadata", error))?;
        paths.socket_identity = Some((socket_metadata.dev(), socket_metadata.ino()));
        std::fs::set_permissions(
            &socket,
            std::fs::Permissions::from_mode(PRIVATE_SOCKET_MODE),
        )
        .map_err(|error| service_io("socket permissions", error))?;
        Ok((listener, paths))
    }

    fn remove(&mut self) -> Result<(), AudioServiceError> {
        if self.removed {
            return Ok(());
        }
        if let Some(identity) = self.socket_identity {
            match std::fs::symlink_metadata(&self.socket) {
                Ok(metadata)
                    if metadata.file_type().is_socket()
                        && (metadata.dev(), metadata.ino()) == identity =>
                {
                    std::fs::remove_file(&self.socket)
                        .map_err(|error| service_io("socket remove", error))?;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                _ => return Err(AudioServiceError::UnsafeDirectory),
            }
        }
        match std::fs::symlink_metadata(&self.directory) {
            Ok(metadata)
                if metadata.is_dir()
                    && (metadata.dev(), metadata.ino()) == self.directory_identity =>
            {
                std::fs::remove_dir(&self.directory)
                    .map_err(|error| service_io("directory remove", error))?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            _ => return Err(AudioServiceError::UnsafeDirectory),
        }
        self.removed = true;
        Ok(())
    }
}

#[cfg(unix)]
impl Drop for ServicePaths {
    fn drop(&mut self) {
        let _ = self.remove();
    }
}

#[derive(Clone, Copy)]
struct PacketHeader {
    operation: u16,
    sequence: u64,
    bytes: usize,
}

impl PacketHeader {
    fn decode(bytes: &[u8; HEADER_BYTES], max_payload: usize) -> Result<Self, AudioServiceError> {
        if bytes[..MAGIC.len()] != MAGIC
            || read_u16(bytes, HEADER_VERSION_OFFSET)? != AUDIO_SERVICE_PROTOCOL_VERSION
            || read_u32(bytes, HEADER_RESERVED_OFFSET)? != 0
        {
            return Err(AudioServiceError::Protocol);
        }
        let sequence = read_u64(bytes, HEADER_SEQUENCE_OFFSET)?;
        let count = read_u32(bytes, HEADER_LENGTH_OFFSET)? as usize;
        if sequence == 0 || count > max_payload {
            return Err(AudioServiceError::Protocol);
        }
        Ok(Self {
            operation: read_u16(bytes, HEADER_OPERATION_OFFSET)?,
            sequence,
            bytes: count,
        })
    }

    fn encode(self) -> [u8; HEADER_BYTES] {
        let mut bytes = [0; HEADER_BYTES];
        bytes[..MAGIC.len()].copy_from_slice(&MAGIC);
        bytes[HEADER_VERSION_OFFSET..HEADER_OPERATION_OFFSET]
            .copy_from_slice(&AUDIO_SERVICE_PROTOCOL_VERSION.to_le_bytes());
        bytes[HEADER_OPERATION_OFFSET..HEADER_SEQUENCE_OFFSET]
            .copy_from_slice(&self.operation.to_le_bytes());
        bytes[HEADER_SEQUENCE_OFFSET..HEADER_LENGTH_OFFSET]
            .copy_from_slice(&self.sequence.to_le_bytes());
        bytes[HEADER_LENGTH_OFFSET..HEADER_RESERVED_OFFSET]
            .copy_from_slice(&(self.bytes as u32).to_le_bytes());
        bytes
    }
}

fn read_u16(bytes: &[u8], offset: usize) -> Result<u16, AudioServiceError> {
    let field = bytes
        .get(offset..offset + std::mem::size_of::<u16>())
        .ok_or(AudioServiceError::Protocol)?;
    Ok(u16::from_le_bytes(
        field.try_into().map_err(|_| AudioServiceError::Protocol)?,
    ))
}

fn read_u32(bytes: &[u8], offset: usize) -> Result<u32, AudioServiceError> {
    let field = bytes
        .get(offset..offset + std::mem::size_of::<u32>())
        .ok_or(AudioServiceError::Protocol)?;
    Ok(u32::from_le_bytes(
        field.try_into().map_err(|_| AudioServiceError::Protocol)?,
    ))
}

fn read_u64(bytes: &[u8], offset: usize) -> Result<u64, AudioServiceError> {
    let field = bytes
        .get(offset..offset + std::mem::size_of::<u64>())
        .ok_or(AudioServiceError::Protocol)?;
    Ok(u64::from_le_bytes(
        field.try_into().map_err(|_| AudioServiceError::Protocol)?,
    ))
}

fn reject_status(error: AudioServiceReject) -> u32 {
    match error {
        AudioServiceReject::InvalidRequest => STATUS_INVALID,
        AudioServiceReject::QuotaExceeded => STATUS_QUOTA,
        AudioServiceReject::StaleStream => STATUS_STALE,
        AudioServiceReject::Unsupported => STATUS_UNSUPPORTED,
        AudioServiceReject::BackendUnavailable => STATUS_BACKEND,
    }
}

fn status_reject(status: u32) -> Result<(), AudioServiceError> {
    let reject = match status {
        STATUS_OK => return Ok(()),
        STATUS_INVALID => AudioServiceReject::InvalidRequest,
        STATUS_QUOTA => AudioServiceReject::QuotaExceeded,
        STATUS_STALE => AudioServiceReject::StaleStream,
        STATUS_UNSUPPORTED => AudioServiceReject::Unsupported,
        STATUS_BACKEND => AudioServiceReject::BackendUnavailable,
        _ => return Err(AudioServiceError::Protocol),
    };
    Err(AudioServiceError::Rejected(reject))
}

#[cfg(unix)]
struct PacketReader {
    header: [u8; HEADER_BYTES],
    header_read: usize,
    parsed: Option<PacketHeader>,
    body: Vec<u8>,
    body_read: usize,
}

#[cfg(unix)]
impl PacketReader {
    fn new() -> Self {
        Self {
            header: [0; HEADER_BYTES],
            header_read: 0,
            parsed: None,
            body: Vec::with_capacity(MAX_AUDIO_SERVICE_PACKET_BYTES),
            body_read: 0,
        }
    }

    fn reset(&mut self) {
        self.header_read = 0;
        self.parsed = None;
        self.body_read = 0;
        self.body.clear();
    }

    fn receive(&mut self, stream: &mut UnixStream) -> Result<bool, AudioServiceError> {
        if self.header_read < HEADER_BYTES {
            match stream.read(&mut self.header[self.header_read..]) {
                Ok(0) => return Err(AudioServiceError::Disconnected),
                Ok(count) => self.header_read += count,
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock
                        || error.kind() == io::ErrorKind::Interrupted =>
                {
                    return Ok(false);
                }
                Err(error) => return Err(service_io("receive header", error)),
            }
            if self.header_read < HEADER_BYTES {
                return Ok(false);
            }
        }
        if self.parsed.is_none() {
            let header = PacketHeader::decode(&self.header, MAX_AUDIO_SERVICE_PACKET_BYTES)?;
            self.body.resize(header.bytes, 0);
            self.parsed = Some(header);
        }
        if self.body_read < self.body.len() {
            match stream.read(&mut self.body[self.body_read..]) {
                Ok(0) => return Err(AudioServiceError::Disconnected),
                Ok(count) => self.body_read += count,
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock
                        || error.kind() == io::ErrorKind::Interrupted =>
                {
                    return Ok(false);
                }
                Err(error) => return Err(service_io("receive payload", error)),
            }
        }
        Ok(self.body_read == self.body.len())
    }
}

#[derive(Clone, Copy)]
struct ActiveStream {
    id: AudioServiceStreamId,
    reserved_samples: usize,
}

#[derive(Clone, Copy)]
struct StreamSlot {
    generation: u64,
    active: Option<ActiveStream>,
}

impl StreamSlot {
    const EMPTY: Self = Self {
        generation: 0,
        active: None,
    };
}

#[cfg(unix)]
struct ServiceConnection {
    stream: UnixStream,
    reader: PacketReader,
    reply: [u8; MAX_REPLY_BYTES],
    reply_bytes: usize,
    reply_sent: usize,
    session: u64,
    greeted: bool,
    last_sequence: u64,
    slots: [StreamSlot; MAX_AUDIO_SERVICE_CLIENT_STREAMS],
    samples: Vec<f32>,
    turn_started: Instant,
}

#[cfg(unix)]
impl ServiceConnection {
    fn new(stream: UnixStream, session: u64) -> Self {
        Self {
            stream,
            reader: PacketReader::new(),
            reply: [0; MAX_REPLY_BYTES],
            reply_bytes: 0,
            reply_sent: 0,
            session,
            greeted: false,
            last_sequence: 0,
            slots: [StreamSlot::EMPTY; MAX_AUDIO_SERVICE_CLIENT_STREAMS],
            samples: Vec::with_capacity(MAX_AUDIO_SERVICE_PACKET_BYTES / SAMPLE_BYTES),
            turn_started: Instant::now(),
        }
    }

    fn queue_reply(&mut self, header: PacketHeader, status: u32, body: &[u8]) {
        let payload_bytes = std::mem::size_of::<u32>() + body.len();
        let reply_header = PacketHeader {
            operation: header.operation | OP_REPLY_FLAG,
            sequence: header.sequence,
            bytes: payload_bytes,
        };
        self.reply[..HEADER_BYTES].copy_from_slice(&reply_header.encode());
        self.reply[HEADER_BYTES..HEADER_BYTES + std::mem::size_of::<u32>()]
            .copy_from_slice(&status.to_le_bytes());
        let start = HEADER_BYTES + std::mem::size_of::<u32>();
        self.reply[start..start + body.len()].copy_from_slice(body);
        self.reply_bytes = HEADER_BYTES + payload_bytes;
        self.reply_sent = 0;
    }

    fn send_reply(&mut self) -> Result<(), AudioServiceError> {
        match self
            .stream
            .write(&self.reply[self.reply_sent..self.reply_bytes])
        {
            Ok(0) => return Err(AudioServiceError::Disconnected),
            Ok(count) => self.reply_sent += count,
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    || error.kind() == io::ErrorKind::Interrupted =>
            {
                return Ok(());
            }
            Err(error) => return Err(service_io("send reply", error)),
        }
        if self.reply_sent == self.reply_bytes {
            self.reply_sent = 0;
            self.reply_bytes = 0;
            self.turn_started = Instant::now();
        }
        Ok(())
    }

    fn handle(&self, bytes: &[u8]) -> Result<ActiveStream, AudioServiceReject> {
        let slot = read_u32(bytes, 0).map_err(|_| AudioServiceReject::InvalidRequest)? as usize;
        let generation = read_u64(bytes, std::mem::size_of::<u32>())
            .map_err(|_| AudioServiceReject::InvalidRequest)?;
        self.slots
            .get(slot)
            .and_then(|entry| entry.active)
            .filter(|entry| entry.id.generation == generation)
            .ok_or(AudioServiceReject::StaleStream)
    }

    fn disconnect(
        &mut self,
        backend: &mut impl AudioServiceBackend,
        status: &mut AudioServiceStatus,
    ) {
        for slot in &mut self.slots {
            if let Some(active) = slot.active.take() {
                backend.remove(active.id);
                status.streams -= 1;
                status.reserved_samples -= active.reserved_samples;
            }
        }
    }
}

#[cfg(unix)]
fn run_service<B: AudioServiceBackend>(
    listener: UnixListener,
    config: AudioServiceConfig,
    mut backend: B,
    owner: OwnerId,
    uid: u32,
    shared: &ServiceShared,
) -> Result<(), AudioServiceError> {
    let mut clients: Vec<ServiceConnection> = Vec::with_capacity(config.max_clients);
    let mut next_session = 1_u64;
    let mut status = AudioServiceStatus {
        running: true,
        ..AudioServiceStatus::default()
    };
    let result = (|| {
        while !shared.stop.load(Ordering::Acquire) {
            for _ in 0..config.max_clients {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let permitted = audio_unix_peer_credentials(&stream)
                            .is_ok_and(|credentials| credentials.user_id == uid);
                        if !permitted || clients.len() == config.max_clients {
                            status.rejected_connections =
                                status.rejected_connections.saturating_add(1);
                            continue;
                        }
                        if stream.set_nonblocking(true).is_err() {
                            status.rejected_connections =
                                status.rejected_connections.saturating_add(1);
                            continue;
                        }
                        clients.push(ServiceConnection::new(stream, next_session));
                        next_session += 1;
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => break,
                    Err(error) => return Err(service_io("accept", error)),
                }
            }
            let mut index = 0;
            while index < clients.len() {
                let client = &mut clients[index];
                let result = if client.turn_started.elapsed() >= AUDIO_SERVICE_IDLE_TIMEOUT {
                    Err(AudioServiceError::TimedOut)
                } else if client.reply_bytes > 0 {
                    client.send_reply()
                } else {
                    match client.reader.receive(&mut client.stream) {
                        Ok(true) => dispatch(client, &mut backend, &config, owner, &mut status),
                        Ok(false) => Ok(()),
                        Err(error) => Err(error),
                    }
                };
                if result.is_err() {
                    let mut client = clients.swap_remove(index);
                    client.disconnect(&mut backend, &mut status);
                    status.rejected_packets = status.rejected_packets.saturating_add(1);
                } else {
                    index += 1;
                }
            }
            status.clients = clients.len();
            *lock(&shared.status) = status;
            thread::park_timeout(POLL_INTERVAL);
        }
        Ok(())
    })();
    for client in &mut clients {
        client.disconnect(&mut backend, &mut status);
    }
    result
}

#[cfg(unix)]
fn dispatch(
    client: &mut ServiceConnection,
    backend: &mut impl AudioServiceBackend,
    config: &AudioServiceConfig,
    owner: OwnerId,
    status: &mut AudioServiceStatus,
) -> Result<(), AudioServiceError> {
    let header = client.reader.parsed.ok_or(AudioServiceError::Protocol)?;
    if header.sequence != client.last_sequence + 1
        || header.operation & OP_REPLY_FLAG != 0
        || (!client.greeted && header.operation != OP_HELLO)
        || (client.greeted && header.operation == OP_HELLO)
    {
        return Err(AudioServiceError::Protocol);
    }
    client.last_sequence = header.sequence;
    let mut response = [0_u8; MAX_REPLY_BYTES - HEADER_BYTES - std::mem::size_of::<u32>()];
    let result = dispatch_operation(
        client,
        backend,
        config,
        owner,
        status,
        header.operation,
        &mut response,
    );
    let (reply_status, bytes) = match result {
        Ok(bytes) => {
            status.completed_requests = status.completed_requests.saturating_add(1);
            (STATUS_OK, bytes)
        }
        Err(reject) => {
            status.rejected_packets = status.rejected_packets.saturating_add(1);
            (reject_status(reject), 0)
        }
    };
    client.queue_reply(header, reply_status, &response[..bytes]);
    client.reader.reset();
    client.turn_started = Instant::now();
    Ok(())
}

#[cfg(unix)]
fn dispatch_operation(
    client: &mut ServiceConnection,
    backend: &mut impl AudioServiceBackend,
    config: &AudioServiceConfig,
    owner: OwnerId,
    status: &mut AudioServiceStatus,
    operation: u16,
    response: &mut [u8],
) -> Result<usize, AudioServiceReject> {
    let body = &client.reader.body;
    match operation {
        OP_HELLO if body.is_empty() => {
            client.greeted = true;
            response[HELLO_SESSION_OFFSET..HELLO_RATE_OFFSET]
                .copy_from_slice(&client.session.to_le_bytes());
            response[HELLO_RATE_OFFSET..HELLO_CHANNELS_OFFSET]
                .copy_from_slice(&config.format.sample_rate.to_le_bytes());
            response[HELLO_CHANNELS_OFFSET..HELLO_STREAMS_OFFSET]
                .copy_from_slice(&(config.format.mode.channels().len() as u32).to_le_bytes());
            response[HELLO_STREAMS_OFFSET..HELLO_PACKET_OFFSET]
                .copy_from_slice(&(config.max_client_streams as u32).to_le_bytes());
            response[HELLO_PACKET_OFFSET..HELLO_BYTES]
                .copy_from_slice(&(MAX_AUDIO_SERVICE_PACKET_BYTES as u32).to_le_bytes());
            Ok(HELLO_BYTES)
        }
        OP_CREATE if body.len() == std::mem::size_of::<u32>() => {
            let frames =
                read_u32(body, 0).map_err(|_| AudioServiceReject::InvalidRequest)? as usize;
            if frames == 0 || frames > MAX_PCM_FRAMES {
                return Err(AudioServiceReject::InvalidRequest);
            }
            let count = frames * config.format.mode.channels().len();
            if status.streams == config.max_streams
                || count
                    > config
                        .max_queued_samples
                        .saturating_sub(status.reserved_samples)
            {
                return Err(AudioServiceReject::QuotaExceeded);
            }
            let (slot_index, slot) = client.slots[..config.max_client_streams]
                .iter_mut()
                .enumerate()
                .find(|(_, slot)| slot.active.is_none())
                .ok_or(AudioServiceReject::QuotaExceeded)?;
            slot.generation += 1;
            let id = AudioServiceStreamId {
                owner,
                session: client.session,
                slot: slot_index as u32,
                generation: slot.generation,
            };
            backend.create(id, config.format, frames)?;
            slot.active = Some(ActiveStream {
                id,
                reserved_samples: count,
            });
            status.streams += 1;
            status.reserved_samples += count;
            response[..HANDLE_GENERATION_OFFSET].copy_from_slice(&id.slot.to_le_bytes());
            response[HANDLE_GENERATION_OFFSET..HANDLE_BYTES]
                .copy_from_slice(&id.generation.to_le_bytes());
            Ok(HANDLE_BYTES)
        }
        OP_ENQUEUE if body.len() >= HANDLE_BYTES => {
            let active = client.handle(body)?;
            let channels = config.format.mode.channels().len();
            let raw = &body[HANDLE_BYTES..];
            if raw.len() % (SAMPLE_BYTES * channels) != 0 {
                return Err(AudioServiceReject::InvalidRequest);
            }
            client.samples.clear();
            for bytes in raw.chunks_exact(SAMPLE_BYTES) {
                let bits = u32::from_le_bytes(
                    bytes
                        .try_into()
                        .map_err(|_| AudioServiceReject::InvalidRequest)?,
                );
                let sample = f32::from_bits(bits);
                if !sample.is_finite() || !(-1.0..=1.0).contains(&sample) {
                    return Err(AudioServiceReject::InvalidRequest);
                }
                client.samples.push(sample);
            }
            let accepted = backend.enqueue(active.id, &client.samples)?;
            if accepted > client.samples.len() / channels {
                return Err(AudioServiceReject::BackendUnavailable);
            }
            response[..std::mem::size_of::<u32>()]
                .copy_from_slice(&(accepted as u32).to_le_bytes());
            Ok(std::mem::size_of::<u32>())
        }
        OP_GAIN if body.len() == HANDLE_BYTES + SAMPLE_BYTES => {
            let active = client.handle(body)?;
            let gain = Volume::new(f32::from_bits(
                read_u32(body, HANDLE_BYTES).map_err(|_| AudioServiceReject::InvalidRequest)?,
            ))
            .map_err(|_| AudioServiceReject::InvalidRequest)?;
            backend.set_gain(active.id, gain)?;
            Ok(0)
        }
        OP_MUTE if body.len() == HANDLE_BYTES + std::mem::size_of::<u8>() => {
            let active = client.handle(body)?;
            let muted = match body[HANDLE_BYTES] {
                0 => false,
                1 => true,
                _ => return Err(AudioServiceReject::InvalidRequest),
            };
            backend.set_muted(active.id, muted)?;
            Ok(0)
        }
        OP_REMOVE if body.len() == HANDLE_BYTES => {
            let active = client.handle(body)?;
            backend.remove(active.id);
            client.slots[active.id.slot as usize].active = None;
            status.streams -= 1;
            status.reserved_samples -= active.reserved_samples;
            Ok(0)
        }
        OP_HELLO | OP_CREATE | OP_ENQUEUE | OP_GAIN | OP_MUTE | OP_REMOVE => {
            Err(AudioServiceReject::InvalidRequest)
        }
        _ => Err(AudioServiceReject::Unsupported),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioServiceStreamHandle {
    client: OwnerId,
    session: u64,
    slot: u32,
    generation: u64,
}

impl AudioServiceStreamHandle {
    pub const fn session(self) -> u64 {
        self.session
    }

    pub const fn slot(self) -> u32 {
        self.slot
    }

    pub const fn generation(self) -> u64 {
        self.generation
    }
}

#[derive(Debug)]
pub enum AudioServiceRequest {
    Create {
        capacity_frames: usize,
    },
    Enqueue {
        stream: AudioServiceStreamHandle,
        samples: Vec<f32>,
    },
    SetGain {
        stream: AudioServiceStreamHandle,
        gain: Volume,
    },
    SetMuted {
        stream: AudioServiceStreamHandle,
        muted: bool,
    },
    Remove {
        stream: AudioServiceStreamHandle,
    },
}

#[derive(Debug)]
pub enum AudioServiceReply {
    Created(AudioServiceStreamHandle),
    Enqueued { frames: usize },
    Updated,
    Removed,
}

type CallResult = Result<AudioServiceReply, AudioServiceError>;

#[derive(Default)]
struct CompletionState {
    result: Option<CallResult>,
    taken: bool,
    waker: Option<Waker>,
}

struct ClientCall {
    id: u64,
    request: AudioServiceRequest,
    completion: Arc<Mutex<CompletionState>>,
}

struct ClientQueue {
    calls: VecDeque<ClientCall>,
    next_id: u64,
    outstanding: usize,
    closed: bool,
}

struct ClientShared {
    queue: Mutex<ClientQueue>,
    ready: std::sync::Condvar,
}

/// One authenticated connection and serialized worker; connect blocks without a portable timeout,
/// later round trips have deadlines. Drop closes the socket, joins and resolves futures.
pub struct AudioServiceClient {
    owner: OwnerId,
    session: u64,
    format: AudioServiceFormat,
    shared: Arc<ClientShared>,
    worker: Option<JoinHandle<()>>,
    #[cfg(unix)]
    shutdown: Option<UnixStream>,
}

impl AudioServiceClient {
    pub fn connect(socket: &Path, timeout: Duration) -> Result<Self, AudioServiceError> {
        if timeout.is_zero() || timeout > MAX_CLIENT_TIMEOUT {
            return Err(AudioServiceError::InvalidConfiguration);
        }
        #[cfg(not(unix))]
        {
            let _ = socket;
            Err(AudioServiceError::UnsupportedPlatform)
        }
        #[cfg(unix)]
        {
            let uid = audio_effective_user_id().map_err(|error| service_io("identity", error))?;
            validate_client_path(socket, uid)?;
            let mut stream =
                UnixStream::connect(socket).map_err(|error| service_io("connect", error))?;
            let peer = audio_unix_peer_credentials(&stream)
                .map_err(|error| service_io("peer credentials", error))?;
            if peer.user_id != uid {
                return Err(AudioServiceError::UnauthorizedPeer);
            }
            let deadline = Instant::now()
                .checked_add(timeout)
                .ok_or(AudioServiceError::InvalidConfiguration)?;
            let header = PacketHeader {
                operation: OP_HELLO,
                sequence: 1,
                bytes: 0,
            };
            write_deadline(&mut stream, &header.encode(), deadline)?;
            let reply = receive_reply(&mut stream, header, deadline)?;
            if reply.len() != HELLO_BYTES {
                return Err(AudioServiceError::Protocol);
            }
            let session = read_u64(&reply, HELLO_SESSION_OFFSET)?;
            let channels = read_u32(&reply, HELLO_CHANNELS_OFFSET)?;
            let mode = match channels {
                2 => SoundMode::Stereo,
                6 => SoundMode::Surround51,
                8 => SoundMode::Surround71,
                _ => return Err(AudioServiceError::Protocol),
            };
            let format = AudioServiceFormat {
                sample_rate: read_u32(&reply, HELLO_RATE_OFFSET)?,
                mode,
            };
            format.validate()?;
            if session == 0
                || read_u32(&reply, HELLO_STREAMS_OFFSET)? == 0
                || read_u32(&reply, HELLO_STREAMS_OFFSET)? as usize
                    > MAX_AUDIO_SERVICE_CLIENT_STREAMS
                || read_u32(&reply, HELLO_PACKET_OFFSET)? as usize != MAX_AUDIO_SERVICE_PACKET_BYTES
            {
                return Err(AudioServiceError::Protocol);
            }
            let shutdown = stream
                .try_clone()
                .map_err(|error| service_io("clone connection", error))?;
            let shared = Arc::new(ClientShared {
                queue: Mutex::new(ClientQueue {
                    calls: VecDeque::new(),
                    next_id: 0,
                    outstanding: 0,
                    closed: false,
                }),
                ready: std::sync::Condvar::new(),
            });
            let owner = OwnerId::new();
            let work_shared = shared.clone();
            let worker = thread::Builder::new()
                .name("hex-audio-client".to_owned())
                .spawn(move || run_client(stream, work_shared, owner, session, format, timeout))
                .map_err(|error| service_io("spawn client", error))?;
            Ok(Self {
                owner,
                session,
                format,
                shared,
                worker: Some(worker),
                shutdown: Some(shutdown),
            })
        }
    }

    pub const fn format(&self) -> AudioServiceFormat {
        self.format
    }

    pub const fn session(&self) -> u64 {
        self.session
    }

    pub fn outstanding(&self) -> usize {
        lock(&self.shared.queue).outstanding
    }

    pub fn is_closed(&self) -> bool {
        lock(&self.shared.queue).closed
    }

    /// Queue one request for the connection worker; malformed requests and closed clients are
    /// refused without queuing.
    pub fn submit(
        &self,
        request: AudioServiceRequest,
    ) -> Result<AudioServiceFuture, AudioServiceError> {
        if !valid_client_request(&request, self.owner, self.session, self.format) {
            return Err(AudioServiceError::Rejected(
                AudioServiceReject::InvalidRequest,
            ));
        }
        let completion = Arc::new(Mutex::new(CompletionState::default()));
        let mut queue = lock(&self.shared.queue);
        if queue.closed {
            return Err(AudioServiceError::Closed);
        }
        queue.next_id += 1;
        let id = queue.next_id;
        queue.calls.push_back(ClientCall {
            id,
            request,
            completion: completion.clone(),
        });
        queue.outstanding += 1;
        drop(queue);
        self.shared.ready.notify_one();
        Ok(AudioServiceFuture {
            id,
            shared: Arc::downgrade(&self.shared),
            completion,
        })
    }

    pub fn close(&mut self) -> Result<(), AudioServiceError> {
        stop_client(&self.shared);
        #[cfg(unix)]
        let shutdown_result = self.shutdown.take().map_or(Ok(()), |stream| {
            match stream.shutdown(std::net::Shutdown::Both) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotConnected => Ok(()),
                Err(error) => Err(service_io("client shutdown", error)),
            }
        });
        #[cfg(not(unix))]
        let shutdown_result = Ok(());
        if let Some(worker) = self.worker.take() {
            if worker.thread().id() == thread::current().id() {
                drop(worker);
                return Err(AudioServiceError::ShutdownDeferred);
            } else {
                worker
                    .join()
                    .map_err(|_| AudioServiceError::WorkerPanicked)?;
            }
        }
        shutdown_result
    }
}

impl Drop for AudioServiceClient {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

fn valid_client_request(
    request: &AudioServiceRequest,
    owner: OwnerId,
    session: u64,
    format: AudioServiceFormat,
) -> bool {
    let handle = match request {
        AudioServiceRequest::Create { capacity_frames } => {
            return *capacity_frames > 0 && *capacity_frames <= MAX_PCM_FRAMES;
        }
        AudioServiceRequest::Enqueue { stream, samples } => {
            if samples.len() % format.mode.channels().len() != 0
                || samples.len() > (MAX_AUDIO_SERVICE_PACKET_BYTES - HANDLE_BYTES) / SAMPLE_BYTES
                || samples
                    .iter()
                    .any(|sample| !sample.is_finite() || !(-1.0..=1.0).contains(sample))
            {
                return false;
            }
            stream
        }
        AudioServiceRequest::SetGain { stream, .. }
        | AudioServiceRequest::SetMuted { stream, .. }
        | AudioServiceRequest::Remove { stream } => stream,
    };
    handle.client == owner
        && handle.session == session
        && (handle.slot as usize) < MAX_AUDIO_SERVICE_CLIENT_STREAMS
        && handle.generation != 0
}

fn complete(completion: &Mutex<CompletionState>, result: CallResult) {
    let waker = {
        let mut state = lock(completion);
        if state.taken || state.result.is_some() {
            return;
        }
        state.result = Some(result);
        state.waker.take()
    };
    if let Some(waker) = waker {
        waker.wake();
    }
}

fn stop_client(shared: &ClientShared) {
    let pending = {
        let mut queue = lock(&shared.queue);
        queue.closed = true;
        let pending = std::mem::take(&mut queue.calls);
        queue.outstanding -= pending.len();
        pending
    };
    shared.ready.notify_all();
    for call in pending {
        complete(&call.completion, Err(AudioServiceError::Disconnected));
    }
}

/// Drop cancels only a queued call; a dispatched call may change remote state even when its
/// reply is lost, and nothing is undone. Enqueued counts accepted frames, not playback.
pub struct AudioServiceFuture {
    id: u64,
    shared: std::sync::Weak<ClientShared>,
    completion: Arc<Mutex<CompletionState>>,
}

impl AudioServiceFuture {
    pub fn cancel(&self) -> bool {
        let Some(shared) = self.shared.upgrade() else {
            return false;
        };
        let call = {
            let mut queue = lock(&shared.queue);
            let Some(index) = queue.calls.iter().position(|call| call.id == self.id) else {
                return false;
            };
            queue.outstanding -= 1;
            queue.calls.remove(index)
        };
        call.is_some_and(|call| {
            complete(&call.completion, Err(AudioServiceError::Cancelled));
            true
        })
    }
}

impl Future for AudioServiceFuture {
    type Output = CallResult;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = lock(&self.completion);
        if state.taken {
            return Poll::Ready(Err(AudioServiceError::AlreadyTaken));
        }
        if let Some(result) = state.result.take() {
            state.taken = true;
            return Poll::Ready(result);
        }
        state.waker = Some(context.waker().clone());
        Poll::Pending
    }
}

impl Drop for AudioServiceFuture {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(unix)]
fn validate_client_path(socket: &Path, uid: u32) -> Result<(), AudioServiceError> {
    if !socket.is_absolute() {
        return Err(AudioServiceError::UnsafeDirectory);
    }
    let directory = socket.parent().ok_or(AudioServiceError::UnsafeDirectory)?;
    validate_parent_chain(directory, uid)?;
    let metadata = std::fs::symlink_metadata(directory)
        .map_err(|error| service_io("service directory", error))?;
    if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & GROUP_OTHER_PERMISSIONS != 0
    {
        return Err(AudioServiceError::UnsafeDirectory);
    }
    let metadata =
        std::fs::symlink_metadata(socket).map_err(|error| service_io("service socket", error))?;
    if !metadata.file_type().is_socket()
        || metadata.uid() != uid
        || metadata.mode() & GROUP_OTHER_PERMISSIONS != 0
    {
        return Err(AudioServiceError::UnsafeDirectory);
    }
    Ok(())
}

#[cfg(unix)]
fn validate_parent_chain(directory: &Path, uid: u32) -> Result<(), AudioServiceError> {
    let canonical = std::fs::canonicalize(directory)
        .map_err(|error| service_io("canonical directory", error))?;
    if canonical != directory {
        return Err(AudioServiceError::UnsafeDirectory);
    }
    for ancestor in directory.ancestors() {
        let metadata = std::fs::symlink_metadata(ancestor)
            .map_err(|error| service_io("ancestor metadata", error))?;
        let writable = metadata.mode() & GROUP_OTHER_WRITE != 0;
        let root_sticky =
            metadata.uid() == ROOT_USER_ID && metadata.mode() & STICKY_DIRECTORY_BIT != 0;
        if !metadata.is_dir()
            || (metadata.uid() != uid && metadata.uid() != ROOT_USER_ID)
            || (writable && !root_sticky)
        {
            return Err(AudioServiceError::UnsafeDirectory);
        }
    }
    Ok(())
}

#[cfg(unix)]
fn time_left(deadline: Instant) -> Result<Duration, AudioServiceError> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
        .ok_or(AudioServiceError::TimedOut)
}

#[cfg(unix)]
fn write_deadline(
    stream: &mut UnixStream,
    mut bytes: &[u8],
    deadline: Instant,
) -> Result<(), AudioServiceError> {
    while !bytes.is_empty() {
        stream
            .set_write_timeout(Some(time_left(deadline)?))
            .map_err(|error| service_io("write timeout", error))?;
        match stream.write(bytes) {
            Ok(0) => return Err(AudioServiceError::Disconnected),
            Ok(count) => bytes = &bytes[count..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    || error.kind() == io::ErrorKind::TimedOut =>
            {
                return Err(AudioServiceError::TimedOut);
            }
            Err(error) => return Err(service_io("client write", error)),
        }
    }
    Ok(())
}

#[cfg(unix)]
fn read_deadline(
    stream: &mut UnixStream,
    mut bytes: &mut [u8],
    deadline: Instant,
) -> Result<(), AudioServiceError> {
    while !bytes.is_empty() {
        stream
            .set_read_timeout(Some(time_left(deadline)?))
            .map_err(|error| service_io("read timeout", error))?;
        match stream.read(bytes) {
            Ok(0) => return Err(AudioServiceError::Disconnected),
            Ok(count) => bytes = &mut bytes[count..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    || error.kind() == io::ErrorKind::TimedOut =>
            {
                return Err(AudioServiceError::TimedOut);
            }
            Err(error) => return Err(service_io("client read", error)),
        }
    }
    Ok(())
}

#[cfg(unix)]
fn receive_reply(
    stream: &mut UnixStream,
    request: PacketHeader,
    deadline: Instant,
) -> Result<Vec<u8>, AudioServiceError> {
    let mut raw_header = [0; HEADER_BYTES];
    read_deadline(stream, &mut raw_header, deadline)?;
    let header = PacketHeader::decode(&raw_header, MAX_REPLY_BYTES - HEADER_BYTES)?;
    if header.sequence != request.sequence
        || header.operation != (request.operation | OP_REPLY_FLAG)
        || header.bytes < std::mem::size_of::<u32>()
    {
        return Err(AudioServiceError::Protocol);
    }
    let mut payload = vec![0; header.bytes];
    read_deadline(stream, &mut payload, deadline)?;
    let status = read_u32(&payload, 0)?;
    if status != STATUS_OK && payload.len() != std::mem::size_of::<u32>() {
        return Err(AudioServiceError::Protocol);
    }
    status_reject(status)?;
    drop(payload.drain(..std::mem::size_of::<u32>()));
    Ok(payload)
}

#[cfg(unix)]
fn run_client(
    mut stream: UnixStream,
    shared: Arc<ClientShared>,
    owner: OwnerId,
    session: u64,
    format: AudioServiceFormat,
    timeout: Duration,
) {
    let mut sequence = 1_u64;
    loop {
        let call = {
            let mut queue = lock(&shared.queue);
            while queue.calls.is_empty() && !queue.closed {
                queue = shared
                    .ready
                    .wait(queue)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            if queue.closed {
                return;
            }
            queue.calls.pop_front()
        };
        let Some(call) = call else {
            continue;
        };
        sequence += 1;
        let result = client_round_trip(
            &mut stream,
            &call.request,
            owner,
            session,
            format,
            sequence,
            timeout,
        );
        let fatal = result
            .as_ref()
            .is_err_and(|error| !matches!(error, AudioServiceError::Rejected(_)));
        complete(&call.completion, result);
        lock(&shared.queue).outstanding -= 1;
        if fatal {
            stop_client(&shared);
            return;
        }
    }
}

#[cfg(unix)]
fn client_round_trip(
    stream: &mut UnixStream,
    request: &AudioServiceRequest,
    owner: OwnerId,
    session: u64,
    format: AudioServiceFormat,
    sequence: u64,
    timeout: Duration,
) -> Result<AudioServiceReply, AudioServiceError> {
    let mut payload = Vec::new();
    let (operation, handle) = match request {
        AudioServiceRequest::Create { capacity_frames } => {
            payload.extend_from_slice(&(*capacity_frames as u32).to_le_bytes());
            (OP_CREATE, None)
        }
        AudioServiceRequest::Enqueue { stream, .. } => (OP_ENQUEUE, Some(*stream)),
        AudioServiceRequest::SetGain { stream, .. } => (OP_GAIN, Some(*stream)),
        AudioServiceRequest::SetMuted { stream, .. } => (OP_MUTE, Some(*stream)),
        AudioServiceRequest::Remove { stream } => (OP_REMOVE, Some(*stream)),
    };
    if let Some(handle) = handle {
        payload.extend_from_slice(&handle.slot.to_le_bytes());
        payload.extend_from_slice(&handle.generation.to_le_bytes());
    }
    match request {
        AudioServiceRequest::Enqueue { samples, .. } => {
            for sample in samples {
                payload.extend_from_slice(&sample.to_bits().to_le_bytes());
            }
        }
        AudioServiceRequest::SetGain { gain, .. } => {
            payload.extend_from_slice(&gain.value().to_bits().to_le_bytes())
        }
        AudioServiceRequest::SetMuted { muted, .. } => payload.push(u8::from(*muted)),
        _ => {}
    }
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or(AudioServiceError::InvalidConfiguration)?;
    let header = PacketHeader {
        operation,
        sequence,
        bytes: payload.len(),
    };
    write_deadline(stream, &header.encode(), deadline)?;
    write_deadline(stream, &payload, deadline)?;
    let reply = receive_reply(stream, header, deadline)?;
    match request {
        AudioServiceRequest::Create { .. } if reply.len() == HANDLE_BYTES => {
            let slot = read_u32(&reply, 0)?;
            let generation = read_u64(&reply, std::mem::size_of::<u32>())?;
            if slot as usize >= MAX_AUDIO_SERVICE_CLIENT_STREAMS || generation == 0 {
                return Err(AudioServiceError::Protocol);
            }
            Ok(AudioServiceReply::Created(AudioServiceStreamHandle {
                client: owner,
                session,
                slot,
                generation,
            }))
        }
        AudioServiceRequest::Enqueue { samples, .. }
            if reply.len() == std::mem::size_of::<u32>() =>
        {
            let frames = read_u32(&reply, 0)? as usize;
            if frames > samples.len() / format.mode.channels().len() {
                return Err(AudioServiceError::Protocol);
            }
            Ok(AudioServiceReply::Enqueued { frames })
        }
        AudioServiceRequest::SetGain { .. } | AudioServiceRequest::SetMuted { .. }
            if reply.is_empty() =>
        {
            Ok(AudioServiceReply::Updated)
        }
        AudioServiceRequest::Remove { .. } if reply.is_empty() => Ok(AudioServiceReply::Removed),
        _ => Err(AudioServiceError::Protocol),
    }
}
