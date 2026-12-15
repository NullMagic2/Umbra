//! Module: hex_toolkit::pulse_audio
//! Purpose: Provide an explicit worker-thread pactl compatibility boundary.
//! Created: 2026-10-05
//! Architecture: One lazy control worker serializes pactl requests and completes futures;
//! commands recheck the observed server instance and endpoint identity before and after
//! writing. An explicit event worker invalidates cached sessions and may follow a restarted
//! server. pulse_native owns PCM.
//! Protocol reference: PulseAudio v17.0 src/utils/pactl.c and man/pactl.1.xml.in,
//! https://github.com/pulseaudio/pulseaudio/tree/v17.0; no native code is retained.
use crate::audio::{AudioCardId, ChannelPosition, SoundMode};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::Future;
#[cfg(unix)]
use std::io::Read;
#[cfg(unix)]
use std::os::fd::OwnedFd;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
#[cfg(unix)]
use std::process::{Child, Command, Stdio};
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::task::{Context, Poll, Waker};
#[cfg(unix)]
use std::time::{Duration, Instant};

/// PulseAudio's raw PA_VOLUME_NORM value, representing 100 percent UI volume.
/// These opaque server units are not linear PCM amplitude.
pub const PULSE_NORMAL_VOLUME: u32 = 65_536;

/// Maximum supported PulseAudio UI percentage; this adapter does not amplify.
pub const MAX_PULSE_VOLUME_PERCENT: f64 = 100.0;

/// Synthetic exit status when a subprocess terminated without an exit code.
pub const PROCESS_NO_EXIT_CODE: i32 = -1;

/// PulseAudio's protocol channel-map capacity, including unsupported named positions.
pub const MAX_PULSE_CHANNELS: usize = 32;

/// Maximum explicit volume arguments accepted by the pinned pactl parser.
pub const MAX_PACTL_VOLUME_CHANNELS: usize = MAX_PULSE_CHANNELS - 1;

pub const MAX_PULSE_COMMAND_STDOUT_BYTES: usize = 1_048_576;

pub const MAX_PULSE_COMMAND_STDERR_BYTES: usize = 65_536;

pub const PULSE_COMMAND_TIMEOUT_MILLIS: u64 = 30_000;

/// Retained unparsed subscription output; a longer unterminated line ends the subscription.
pub const MAX_PULSE_EVENT_BUFFER_BYTES: usize = 65_536;

/// Undelivered subscription events retained for the reader; a full queue ends the subscription.
pub const MAX_PULSE_SUBSCRIPTION_EVENTS: usize = 1024;

/// Parsed endpoint listing bounds: endpoints per direction, ports per endpoint and the bytes of
/// any name or label that becomes a pactl argument or token field.
pub const MAX_PULSE_ENDPOINTS: usize = 256;

pub const MAX_PULSE_PORTS: usize = 64;

pub const MAX_PULSE_TEXT_BYTES: usize = 1024;

/// Queued plus running control-worker requests; completed replies hold no slot.
pub const MAX_PULSE_WORKER_REQUESTS: usize = 16;

#[cfg(unix)]
const PULSE_COMMAND_POLL_MILLIS: u64 = 10;

#[cfg(unix)]
const PULSE_CAPTURE_CHUNK_BYTES: usize = 8192;

#[cfg(unix)]
const PULSE_EVENT_POLL_MILLIS: u64 = 20;

// Reconnecting subscriptions retry the server after this delay, doubling up to the maximum.
#[cfg(unix)]
const PULSE_RECONNECT_INITIAL_MILLIS: u64 = 250;

#[cfg(unix)]
const PULSE_RECONNECT_MAX_MILLIS: u64 = 5_000;

/// Why a pactl child was stopped; it may already have changed the server.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PulseProcessStop {
    Timeout,
    StdoutLimit,
    StderrLimit,
    CaptureFailure(String),
    WaitFailure(String),
}

/// An explicit PulseAudio compatibility or worker lifecycle failure.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PulseError {
    /// The pactl executable was not found.
    MissingUtility,
    /// Process creation or output capture failed.
    ProcessFailure(String),
    ProcessInterrupted(PulseProcessStop),
    /// The utility reported an unavailable audio service.
    ServiceUnavailable(String),
    /// A pactl command returned an unsuccessful exit status; stderr is decoded lossily.
    CommandFailed {
        arguments: Vec<String>,
        status: i32,
        stderr: String,
    },
    /// JSON output was malformed or omitted required capability fields.
    InvalidJson(String),
    UnknownCard,
    UnknownSink,
    /// No discovered available profile maps to the requested sound mode.
    UnsupportedMode,
    /// The requested channel is not present in the discovered channel map.
    UnsupportedChannel,
    /// A percentage is nonfinite or outside zero through 100.
    InvalidVolume,
    /// A queued request was cancelled before worker execution.
    Cancelled,
    WorkerSpawn(String),
    /// An injected runner or processing operation panicked on the worker.
    WorkerPanicked,
    /// Explicit worker shutdown prevents admission or queued execution.
    WorkerClosed,
    /// Queued plus running requests already fill MAX_PULSE_WORKER_REQUESTS.
    Backpressure,
    /// The last adapter owner was dropped before this queued request dispatched.
    WorkerDropped,
    /// This future already transferred its terminal reply.
    AlreadyTaken,
    /// A request exceeded a pactl or protocol bound.
    EndpointLimit(&'static str),
    /// A discovered endpoint token belongs to another adapter, disappeared or changed.
    EndpointChanged,
    UnknownPort,
    /// Port availability does not satisfy the caller's explicit policy.
    UnavailablePort,
    /// Fresh command readback differs from the requested acknowledged state.
    ReadbackMismatch,
    StreamChanged,
    StreamDirectionMismatch,
    SubscriptionEnded,
    ServerSessionInvalidated,
    ServerChanged {
        expected: PulseServerIdentity,
        observed: PulseServerIdentity,
    },
}

impl std::fmt::Display for PulseError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "PulseAudio compatibility: {self:?}")
    }
}

impl std::error::Error for PulseError {}

/// Observed server-instance cookie, not the auth-file cookie; a 32-bit random value, no atomic
/// lease. Defaults, client index and tile size can change within one instance.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PulseServerIdentity {
    pub server_string: String,
    pub server_name: String,
    pub server_version: String,
    pub user_name: String,
    pub host_name: String,
    pub protocol_version: u32,
    pub instance_cookie: u32,
}

/// One observation of the server instance. A command failure, server event or identity change
/// starts a new epoch, so older sessions and their endpoint tokens stop being current.
#[derive(Clone, Debug)]
pub struct PulseServerSession {
    owner: Weak<Inner>,
    epoch: u64,
    identity: PulseServerIdentity,
}

impl PulseServerSession {
    pub fn identity(&self) -> &PulseServerIdentity {
        &self.identity
    }
}

impl PartialEq for PulseServerSession {
    fn eq(&self, other: &Self) -> bool {
        Weak::ptr_eq(&self.owner, &other.owner)
            && self.epoch == other.epoch
            && self.identity == other.identity
    }
}

impl Eq for PulseServerSession {}

/// Command results owned by the adapter, allowing deterministic mock runners.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PulseCommandOutput {
    /// Successful exit is zero; signal-only termination may use minus one.
    pub status: i32,
    /// Raw stdout bytes, parsed only after successful exit.
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Injectable subprocess boundary; implementations must preserve argument boundaries.
/// Calls occur only on adapter worker threads; the system runner fixes the child locale to C.
pub trait PulseCommandRunner: Send + Sync + 'static {
    /// Execute one argument vector against pactl without invoking a shell.
    fn run(&self, arguments: &[String]) -> Result<PulseCommandOutput, PulseError>;
}

/// Actual pactl runner; using mutating adapter methods changes the server's state.
#[derive(Default)]
pub struct SystemPactlRunner;

impl PulseCommandRunner for SystemPactlRunner {
    fn run(&self, arguments: &[String]) -> Result<PulseCommandOutput, PulseError> {
        #[cfg(unix)]
        {
            run_bounded_pactl(arguments)
        }
        #[cfg(not(unix))]
        {
            let _ = arguments;
            Err(PulseError::ProcessFailure(
                "bounded pactl transport requires Unix sockets".into(),
            ))
        }
    }
}

#[cfg(unix)]
struct PulseCapture {
    stream: UnixStream,
    bytes: Vec<u8>,
    eof: bool,
    limit: usize,
    limit_error: PulseProcessStop,
}

#[cfg(unix)]
impl PulseCapture {
    /// Creates a nonblocking pipe whose write end becomes the child's stdio.
    fn new(limit: usize, limit_error: PulseProcessStop) -> Result<(Self, Stdio), PulseError> {
        let failure = |error: std::io::Error| PulseError::ProcessFailure(error.to_string());
        let (stream, writer) = UnixStream::pair().map_err(failure)?;
        stream.set_nonblocking(true).map_err(failure)?;
        let capture = Self {
            stream,
            bytes: Vec::new(),
            eof: false,
            limit,
            limit_error,
        };
        Ok((capture, Stdio::from(OwnedFd::from(writer))))
    }

    fn drain(&mut self) -> Result<(), PulseProcessStop> {
        let mut buffer = [0; PULSE_CAPTURE_CHUNK_BYTES];
        while !self.eof {
            match self.stream.read(&mut buffer) {
                Ok(0) => self.eof = true,
                Ok(length) => {
                    if self.bytes.len() + length > self.limit {
                        return Err(self.limit_error.clone());
                    }
                    self.bytes.extend_from_slice(&buffer[..length]);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(PulseProcessStop::CaptureFailure(error.to_string())),
            }
        }
        Ok(())
    }
}

#[cfg(unix)]
fn spawn_pactl(arguments: &[String], stdout: Stdio, stderr: Stdio) -> Result<Child, PulseError> {
    Command::new("pactl")
        .env("LC_ALL", "C")
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
        .spawn()
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                PulseError::MissingUtility
            } else {
                PulseError::ProcessFailure(error.to_string())
            }
        })
}

/// Kills a still-running child and reaps it; this never rolls back server changes.
#[cfg(unix)]
fn stop_pactl(child: &mut Child) {
    if !matches!(child.try_wait(), Ok(Some(_))) {
        let _ = child.kill();
    }
    let _ = child.wait();
}

#[cfg(unix)]
fn run_bounded_pactl(arguments: &[String]) -> Result<PulseCommandOutput, PulseError> {
    let (mut stdout, stdout_writer) = PulseCapture::new(
        MAX_PULSE_COMMAND_STDOUT_BYTES,
        PulseProcessStop::StdoutLimit,
    )?;
    let (mut stderr, stderr_writer) = PulseCapture::new(
        MAX_PULSE_COMMAND_STDERR_BYTES,
        PulseProcessStop::StderrLimit,
    )?;
    let mut child = spawn_pactl(arguments, stdout_writer, stderr_writer)?;
    let started = Instant::now();
    let timeout = Duration::from_millis(PULSE_COMMAND_TIMEOUT_MILLIS);
    let mut status = None;
    let reason = loop {
        if let Err(reason) = stdout.drain().and_then(|()| stderr.drain()) {
            break reason;
        }
        if status.is_none() {
            match child.try_wait() {
                Ok(observed) => status = observed,
                Err(error) => break PulseProcessStop::WaitFailure(error.to_string()),
            }
        }
        if let (Some(status), true) = (status, stdout.eof && stderr.eof) {
            return Ok(PulseCommandOutput {
                status: status.code().unwrap_or(PROCESS_NO_EXIT_CODE),
                stdout: stdout.bytes,
                stderr: stderr.bytes,
            });
        }
        if started.elapsed() >= timeout {
            break PulseProcessStop::Timeout;
        }
        std::thread::sleep(Duration::from_millis(PULSE_COMMAND_POLL_MILLIS));
    };
    stop_pactl(&mut child);
    Err(PulseError::ProcessInterrupted(reason))
}

/// Availability reported by discovery, without guessing from a name.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PulseAvailability {
    Available,
    Unavailable,
    /// Availability was unknown or not supplied.
    Unknown,
}

/// One discovered profile; mode is the known stereo/5.1/7.1 token mapping, if any.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PulseProfile {
    pub name: String,
    pub mode: Option<SoundMode>,
    pub availability: PulseAvailability,
    pub priority: u64,
}

/// A discovered card and its advertised profiles; missing profiles are never invented.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PulseCard {
    pub id: AudioCardId,
    pub name: String,
    pub profiles: Vec<PulseProfile>,
    pub active_profile: Option<String>,
}

/// A raw volume at one named channel; position is None for auxiliary/custom names.
/// raw_volume is opaque PA units, retained unchanged when restoring software mute.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PulseChannel {
    pub name: String,
    pub position: Option<ChannelPosition>,
    pub raw_volume: u32,
}

/// A discovered sink with channel_map ordering; virtual sinks may have no card.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PulseSink {
    pub index: u32,
    pub name: String,
    pub card: Option<AudioCardId>,
    pub muted: bool,
    pub channels: Vec<PulseChannel>,
}

/// Server endpoint direction: sinks receive playback; sources include monitor/virtual capture.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PulseEndpointDirection {
    Playback,
    Capture,
}

impl PulseEndpointDirection {
    fn noun(self) -> &'static str {
        match self {
            Self::Playback => "sink",
            Self::Capture => "source",
        }
    }
}

/// Sealed adapter/session observation identity; commands recheck the server instance and
/// index/name/map. Separate pactl processes give no atomic lease.
#[derive(Clone, Debug)]
pub struct PulseEndpointId {
    owner: Weak<Inner>,
    direction: PulseEndpointDirection,
    index: u32,
    name: String,
    channel_names: Vec<String>,
    server_session: PulseServerSession,
}

impl PulseEndpointId {
    pub const fn direction(&self) -> PulseEndpointDirection {
        self.direction
    }

    pub const fn index(&self) -> u32 {
        self.index
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Ordered channel identities, including unknown/custom names.
    pub fn channel_names(&self) -> &[String] {
        &self.channel_names
    }

    pub fn server_session(&self) -> &PulseServerSession {
        &self.server_session
    }
}

impl PartialEq for PulseEndpointId {
    fn eq(&self, other: &Self) -> bool {
        Weak::ptr_eq(&self.owner, &other.owner)
            && self.direction == other.direction
            && self.index == other.index
            && self.name == other.name
            && self.channel_names == other.channel_names
            && self.server_session == other.server_session
    }
}

impl Eq for PulseEndpointId {}

/// Application streams use client/module/properties/map provenance besides server/index.
/// Conservative detection, not an atomic lease: an external destroy/recreate race remains.
#[derive(Clone, Debug)]
pub struct PulseApplicationStreamId {
    owner: Weak<Inner>,
    direction: PulseEndpointDirection,
    index: u32,
    client: Option<u32>,
    owner_module: Option<u32>,
    driver: String,
    sample_specification: String,
    channel_names: Vec<String>,
    properties: BTreeMap<String, String>,
    server_session: PulseServerSession,
}

impl PulseApplicationStreamId {
    pub const fn direction(&self) -> PulseEndpointDirection {
        self.direction
    }

    pub const fn index(&self) -> u32 {
        self.index
    }

    pub const fn client(&self) -> Option<u32> {
        self.client
    }

    pub fn properties(&self) -> &BTreeMap<String, String> {
        &self.properties
    }

    pub fn server_session(&self) -> &PulseServerSession {
        &self.server_session
    }
}

impl PartialEq for PulseApplicationStreamId {
    fn eq(&self, other: &Self) -> bool {
        Weak::ptr_eq(&self.owner, &other.owner)
            && self.server_session == other.server_session
            && self.direction == other.direction
            && self.index == other.index
            && self.client == other.client
            && self.owner_module == other.owner_module
            && self.driver == other.driver
            && self.sample_specification == other.sample_specification
            && self.channel_names == other.channel_names
            && self.properties == other.properties
    }
}

#[derive(Clone, Debug)]
pub struct PulseApplicationStream {
    pub id: PulseApplicationStreamId,
    pub endpoint_index: u32,
    pub channels: Vec<PulseChannel>,
    pub muted: bool,
    pub corked: bool,
}

/// Owned stream-move receipt. applied means acknowledged with a matching readback; uncertain
/// means attempted without that proof. Errors stay as returned; nothing is retried.
#[derive(Clone, Debug)]
pub struct PulseStreamMoveReceipt {
    pub target_index: u32,
    pub before: Option<PulseApplicationStream>,
    pub target: Option<PulseEndpoint>,
    pub attempted: bool,
    pub acknowledged: bool,
    pub after: Option<PulseApplicationStream>,
    pub error: Option<PulseError>,
    pub readback_error: Option<PulseError>,
}

impl PulseStreamMoveReceipt {
    pub fn applied(&self) -> bool {
        self.acknowledged
            && self.error.is_none()
            && self
                .after
                .as_ref()
                .is_some_and(|after| after.endpoint_index == self.target_index)
    }

    pub fn uncertain(&self) -> bool {
        self.attempted && !self.applied()
    }
}

/// Owned endpoint-command report; secondary read failures never replace the primary error.
#[derive(Clone, Debug)]
pub struct PulseEndpointCommandReport {
    pub before: Option<PulseEndpoint>,
    pub attempted: bool,
    pub acknowledged: bool,
    pub after: Option<PulseEndpoint>,
    pub default_name: Option<String>,
    pub error: Option<PulseError>,
    pub secondary_errors: Vec<PulseError>,
    pub restoration_invalidated: bool,
}

/// Fresh discovered port; opaque names and raw availability labels are preserved, and
/// priority is never used to choose a port implicitly.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PulsePort {
    pub name: String,
    pub description: String,
    pub availability: PulseAvailability,
    pub availability_label: String,
    pub priority: u64,
}

/// Fresh complete endpoint observation. muted is the endpoint-wide server mute, distinct
/// from software per-channel silence. monitor_source is a capture's monitored sink name only.
#[derive(Clone, Debug)]
pub struct PulseEndpoint {
    pub id: PulseEndpointId,
    pub channels: Vec<PulseChannel>,
    pub muted: bool,
    pub ports: Vec<PulsePort>,
    pub active_port: Option<String>,
    pub monitor_source: Option<String>,
    pub software_mutes: Vec<PulseSoftwareMute>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PulseSoftwareMute {
    pub channel_name: String,
    pub restore_raw_volume: u32,
}

/// Caller policy for selecting a freshly advertised port; Unavailable always rejects.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PulsePortPolicy {
    /// Require explicitly Available; Unknown rejects before writing.
    RequireAvailable,
    /// Also permit Unknown.
    AllowUnknown,
}

/// One endpoint control operation; volume is opaque PA units, per-channel mute is software
/// zero/restore. Full-vector volume allows at most MAX_PACTL_VOLUME_CHANNELS channels.
#[derive(Clone, Debug, PartialEq)]
pub enum PulseEndpointCommand {
    SetPort {
        name: String,
        policy: PulsePortPolicy,
    },
    /// Assign all unmuted channel volumes; saved software-muted targets also update.
    SetVolume(PulseVolumePercent),
    /// Assign one known channel, preserving other raw values and any software mute.
    SetChannelVolume {
        channel: ChannelPosition,
        volume: PulseVolumePercent,
    },
    /// Set endpoint-wide service mute independently of saved channel volumes.
    SetMuted(bool),
    /// Zero/restore one known channel using the local restoration journal.
    SetChannelMuted {
        channel: ChannelPosition,
        muted: bool,
    },
    /// Set only the fallback/default endpoint; existing application streams are not moved.
    SetDefault,
}

/// Owned card and sink discovery snapshot, without an assumed default device.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PulseSnapshot {
    pub server_session: PulseServerSession,
    pub cards: Vec<PulseCard>,
    pub sinks: Vec<PulseSink>,
}

/// Result of setting a discovered card profile and choosing its playback sink.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PulseSelection {
    pub server_session: PulseServerSession,
    pub card: AudioCardId,
    pub profile: String,
    pub sink: u32,
    pub endpoint: PulseEndpointId,
}

/// PulseAudio UI percentage in zero through 100, distinct from linear Volume.
/// Conversion to raw units scales PA_VOLUME_NORM, without claiming PCM gain.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PulseVolumePercent(f64);

impl PulseVolumePercent {
    pub fn new(value: f64) -> Result<Self, PulseError> {
        if value.is_finite() && (0.0..=MAX_PULSE_VOLUME_PERCENT).contains(&value) {
            Ok(Self(value))
        } else {
            Err(PulseError::InvalidVolume)
        }
    }

    pub const fn value(self) -> f64 {
        self.0
    }

    fn raw(self) -> u32 {
        (self.0 * f64::from(PULSE_NORMAL_VOLUME) / MAX_PULSE_VOLUME_PERCENT).round() as u32
    }
}

/// Endpoint index, endpoint name and channel name of one software-muted channel.
type MuteKey = (u32, String, String);

/// A saved channel qualifies restoration only while the endpoint keeps this exact ordered map.
#[derive(Clone)]
struct SavedMute {
    raw_volume: u32,
    channel_names: Arc<[String]>,
}

type MuteJournal = BTreeMap<MuteKey, SavedMute>;

/// Last observed server instance; identity None means the cached session was invalidated.
struct ServerState {
    epoch: u64,
    identity: Option<PulseServerIdentity>,
}

struct Inner {
    this: Weak<Inner>,
    runner: Arc<dyn PulseCommandRunner>,
    muted_sinks: Mutex<MuteJournal>,
    muted_sources: Mutex<MuteJournal>,
    server: Mutex<ServerState>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn arguments(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| (*part).to_owned()).collect()
}

fn parse_json(bytes: &[u8]) -> Result<Value, PulseError> {
    serde_json::from_slice(bytes).map_err(|error| PulseError::InvalidJson(error.to_string()))
}

impl Inner {
    fn invalidate_server(&self) {
        let mut state = lock(&self.server);
        if state.identity.take().is_some() {
            state.epoch += 1;
        }
        drop(state);
        self.clear_profile_journals();
    }

    fn observe_server(&self) -> Result<PulseServerSession, PulseError> {
        let identity = self
            .command(arguments(&["--format=json", "--", "info"]))
            .and_then(|bytes| parse_server_identity(parse_json(&bytes)?));
        let identity = match identity {
            Ok(identity) => identity,
            Err(error) => {
                self.invalidate_server();
                return Err(error);
            }
        };
        let mut state = lock(&self.server);
        let changed = state.identity.as_ref() != Some(&identity);
        if changed {
            state.epoch += 1;
            state.identity = Some(identity.clone());
        }
        let epoch = state.epoch;
        drop(state);
        if changed {
            self.clear_profile_journals();
        }
        Ok(PulseServerSession {
            owner: self.this.clone(),
            epoch,
            identity,
        })
    }

    fn local_session_matches(&self, session: &PulseServerSession) -> bool {
        let state = lock(&self.server);
        std::ptr::eq(session.owner.as_ptr(), self)
            && state.epoch == session.epoch
            && state.identity.as_ref() == Some(&session.identity)
    }

    /// Reobserves the server and rejects a restarted instance or a newer local epoch.
    fn verify_server(&self, session: &PulseServerSession) -> Result<(), PulseError> {
        let observed = self.observe_server()?;
        if session.identity != observed.identity {
            return Err(PulseError::ServerChanged {
                expected: session.identity.clone(),
                observed: observed.identity,
            });
        }
        if *session != observed {
            return Err(PulseError::ServerSessionInvalidated);
        }
        Ok(())
    }

    fn guard_session(&self, session: &PulseServerSession) -> Result<(), PulseError> {
        if !self.local_session_matches(session) {
            return Err(PulseError::ServerSessionInvalidated);
        }
        self.verify_server(session)
    }

    /// Always reobserves the server after a discovery; the discovery error takes precedence.
    fn finish<T>(
        &self,
        session: &PulseServerSession,
        result: Result<T, PulseError>,
    ) -> Result<T, PulseError> {
        let verified = self.verify_server(session);
        let value = result?;
        verified.map(|()| value)
    }

    /// Guards the session, runs one discovery and reobserves the server afterwards.
    fn guarded<T>(
        &self,
        session: &PulseServerSession,
        discovery: impl FnOnce(&Self) -> Result<T, PulseError>,
    ) -> Result<T, PulseError> {
        self.guard_session(session)?;
        self.finish(session, discovery(self))
    }

    /// Runs pactl; any failure invalidates the cached server session.
    fn command(&self, arguments: Vec<String>) -> Result<Vec<u8>, PulseError> {
        let output = self.runner.run(&arguments).and_then(|output| {
            if output.status == 0 {
                return Ok(output.stdout);
            }
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            let lower = stderr.to_ascii_lowercase();
            Err(
                if lower.contains("connection refused")
                    || lower.contains("connection failure")
                    || lower.contains("pa_context_connect() failed")
                {
                    PulseError::ServiceUnavailable(stderr)
                } else {
                    PulseError::CommandFailed {
                        arguments,
                        status: output.status,
                        stderr,
                    }
                },
            )
        });
        if output.is_err() {
            self.invalidate_server();
        }
        output
    }

    fn session_command(
        &self,
        session: &PulseServerSession,
        parts: Vec<String>,
    ) -> Result<Vec<u8>, PulseError> {
        let mut qualified = vec![format!("--server={}", session.identity.server_string)];
        qualified.extend(parts);
        self.command(qualified)
    }

    fn json_list(&self, kind: &str, session: &PulseServerSession) -> Result<Value, PulseError> {
        let bytes =
            self.session_command(session, arguments(&["--format=json", "--", "list", kind]))?;
        parse_json(&bytes)
    }

    fn cards(&self, session: &PulseServerSession) -> Result<Vec<PulseCard>, PulseError> {
        parse_cards(self.json_list("cards", session)?)
    }

    fn sinks(&self, session: &PulseServerSession) -> Result<Vec<PulseSink>, PulseError> {
        parse_sinks(self.json_list("sinks", session)?)
    }

    fn observe_card(
        &self,
        session: &PulseServerSession,
        id: AudioCardId,
        name: &str,
    ) -> Result<PulseCard, PulseError> {
        self.guarded(session, |inner| inner.cards(session))?
            .into_iter()
            .find(|card| card.id == id && card.name == name)
            .ok_or(PulseError::UnknownCard)
    }

    fn application_streams(
        &self,
        direction: PulseEndpointDirection,
        session: &PulseServerSession,
    ) -> Result<Vec<PulseApplicationStream>, PulseError> {
        let kind = match direction {
            PulseEndpointDirection::Playback => "sink-inputs",
            PulseEndpointDirection::Capture => "source-outputs",
        };
        parse_application_streams(self.json_list(kind, session)?, direction, session)
    }

    fn application_stream(
        &self,
        id: &PulseApplicationStreamId,
    ) -> Result<PulseApplicationStream, PulseError> {
        self.guarded(&id.server_session, |inner| {
            inner.application_streams(id.direction, &id.server_session)
        })?
        .into_iter()
        .find(|stream| stream.id == *id)
        .ok_or(PulseError::StreamChanged)
    }

    /// Endpoint JSON cannot reliably associate every sink/source with a PA card, so
    /// profile changes clear both journals rather than guess that association.
    fn clear_profile_journals(&self) {
        lock(&self.muted_sinks).clear();
        lock(&self.muted_sources).clear();
    }

    fn journal(&self, direction: PulseEndpointDirection) -> MutexGuard<'_, MuteJournal> {
        match direction {
            PulseEndpointDirection::Playback => lock(&self.muted_sinks),
            PulseEndpointDirection::Capture => lock(&self.muted_sources),
        }
    }

    fn clear_endpoint_journal(&self, id: &PulseEndpointId) {
        self.journal(id.direction)
            .retain(|(index, name, _), _| *index != id.index || *name != id.name);
    }

    /// Lists endpoints and attaches saved software mutes. A saved channel whose map changed
    /// or whose volume is no longer zero clears that endpoint's journal and fails.
    fn endpoints(
        &self,
        direction: PulseEndpointDirection,
        session: &PulseServerSession,
    ) -> Result<Vec<PulseEndpoint>, PulseError> {
        let list = self.json_list(&format!("{}s", direction.noun()), session)?;
        let mut endpoints = parse_endpoints(list, direction, session)?;
        let mut journal = self.journal(direction);
        journal.retain(|(index, name, _), _| {
            endpoints
                .iter()
                .any(|endpoint| endpoint.id.index == *index && endpoint.id.name == *name)
        });
        for endpoint in &mut endpoints {
            let id = &endpoint.id;
            let saved: Vec<_> = journal
                .iter()
                .filter(|((index, name, _), _)| *index == id.index && *name == id.name)
                .collect();
            let stale = saved.iter().any(|((_, _, channel), saved)| {
                saved.channel_names.as_ref() != id.channel_names.as_slice()
                    || !channel_is_zero(&endpoint.channels, channel)
            });
            if stale {
                journal.retain(|(index, name, _), _| *index != id.index || *name != id.name);
                return Err(PulseError::EndpointChanged);
            }
            endpoint.software_mutes = saved
                .into_iter()
                .map(|((_, _, channel), saved)| PulseSoftwareMute {
                    channel_name: channel.clone(),
                    restore_raw_volume: saved.raw_volume,
                })
                .collect();
        }
        Ok(endpoints)
    }

    fn observe_endpoint(&self, id: &PulseEndpointId) -> Result<PulseEndpoint, PulseError> {
        if !std::ptr::eq(id.owner.as_ptr(), self) {
            return Err(PulseError::EndpointChanged);
        }
        self.guarded(&id.server_session, |inner| {
            inner
                .endpoints(id.direction, &id.server_session)?
                .into_iter()
                .find(|endpoint| endpoint.id.index == id.index)
                .ok_or(PulseError::EndpointChanged)
        })
    }

    fn endpoint(&self, id: &PulseEndpointId) -> Result<PulseEndpoint, PulseError> {
        let current = self.observe_endpoint(id)?;
        if current.id != *id {
            return Err(PulseError::EndpointChanged);
        }
        Ok(current)
    }

    fn read_default(
        &self,
        session: &PulseServerSession,
        direction: PulseEndpointDirection,
    ) -> Result<String, PulseError> {
        let command = format!("get-default-{}", direction.noun());
        let bytes = self.session_command(session, vec!["--".into(), command])?;
        let text = std::str::from_utf8(&bytes)
            .map_err(|error| PulseError::InvalidJson(error.to_string()))?;
        let name = text.strip_suffix('\n').unwrap_or(text);
        endpoint_text(name)?;
        Ok(name.to_owned())
    }

    /// Applies one command with fresh preflight and readback. attempted records whether pactl
    /// was asked to write, since a failed attempt may still have changed the server.
    fn control_endpoint(
        &self,
        id: &PulseEndpointId,
        command: &PulseEndpointCommand,
        attempted: &mut bool,
    ) -> Result<(), PulseError> {
        let before = self.endpoint(id)?;
        let saved: MuteJournal = self
            .journal(id.direction)
            .iter()
            .filter(|((index, name, _), _)| *index == id.index && *name == id.name)
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        if saved.iter().any(|((_, _, channel), saved)| {
            saved.channel_names.as_ref() != id.channel_names.as_slice()
                || !channel_is_zero(&before.channels, channel)
        }) {
            return Err(PulseError::EndpointChanged);
        }
        let mute_map: Arc<[String]> = id.channel_names.clone().into();
        let key = |index: usize| {
            (
                id.index,
                id.name.clone(),
                before.channels[index].name.clone(),
            )
        };
        let channel_index = |channel: &ChannelPosition| {
            before
                .channels
                .iter()
                .position(|item| item.position == Some(*channel))
                .ok_or(PulseError::UnsupportedChannel)
        };
        let mut volumes: Vec<u32> = before.channels.iter().map(|item| item.raw_volume).collect();
        let mut updates: Vec<(MuteKey, Option<SavedMute>)> = Vec::new();
        // A software-muted channel stays zero; its saved restore target takes the new volume.
        let mut assign = |index: usize, raw_volume: u32| {
            let key = key(index);
            if saved.contains_key(&key) {
                volumes[index] = 0;
                let channel_names = mute_map.clone();
                updates.push((
                    key,
                    Some(SavedMute {
                        raw_volume,
                        channel_names,
                    }),
                ));
            } else {
                volumes[index] = raw_volume;
            }
        };
        let (operation, mut extra, check_volumes, check_muted) = match command {
            PulseEndpointCommand::SetPort { name, policy } => {
                let port = before
                    .ports
                    .iter()
                    .find(|port| port.name == *name)
                    .ok_or(PulseError::UnknownPort)?;
                if port.availability == PulseAvailability::Unavailable
                    || port.availability == PulseAvailability::Unknown
                        && *policy == PulsePortPolicy::RequireAvailable
                {
                    return Err(PulseError::UnavailablePort);
                }
                self.clear_endpoint_journal(id);
                ("port", vec![name.clone()], false, None)
            }
            PulseEndpointCommand::SetVolume(volume) => {
                for index in 0..before.channels.len() {
                    assign(index, volume.raw());
                }
                ("volume", Vec::new(), true, Some(before.muted))
            }
            PulseEndpointCommand::SetChannelVolume { channel, volume } => {
                assign(channel_index(channel)?, volume.raw());
                ("volume", Vec::new(), true, Some(before.muted))
            }
            PulseEndpointCommand::SetChannelMuted { channel, muted } => {
                let index = channel_index(channel)?;
                let key = key(index);
                match (saved.get(&key), *muted) {
                    (Some(_), true) | (None, false) => return Ok(()),
                    (Some(restore), false) => {
                        volumes[index] = restore.raw_volume;
                        updates.push((key, None));
                    }
                    (None, true) => {
                        volumes[index] = 0;
                        let raw_volume = before.channels[index].raw_volume;
                        let channel_names = mute_map.clone();
                        updates.push((
                            key,
                            Some(SavedMute {
                                raw_volume,
                                channel_names,
                            }),
                        ));
                    }
                }
                ("volume", Vec::new(), true, Some(before.muted))
            }
            PulseEndpointCommand::SetMuted(muted) => (
                "mute",
                vec![u8::from(*muted).to_string()],
                true,
                Some(*muted),
            ),
            PulseEndpointCommand::SetDefault => ("default", Vec::new(), false, None),
        };
        if operation == "volume" {
            if volumes.len() > MAX_PACTL_VOLUME_CHANNELS {
                return Err(PulseError::EndpointLimit("pactl volume channel count"));
            }
            extra = volumes.iter().map(u32::to_string).collect();
        }
        let verb = match operation {
            "default" => format!("set-default-{}", id.direction.noun()),
            _ => format!("set-{}-{operation}", id.direction.noun()),
        };
        let mut parts = vec!["--".into(), verb, id.name.clone()];
        parts.extend(extra);
        self.guard_session(&id.server_session)?;
        *attempted = true;
        self.session_command(&id.server_session, parts)?;
        self.guard_session(&id.server_session)?;
        {
            let mut journal = self.journal(id.direction);
            for (key, value) in updates {
                match value {
                    Some(value) => journal.insert(key, value),
                    None => journal.remove(&key),
                };
            }
        }
        let after = self.endpoint(id)?;
        let saved_remain_zero = self
            .journal(id.direction)
            .keys()
            .filter(|(index, name, _)| *index == id.index && *name == id.name)
            .all(|(_, _, channel)| channel_is_zero(&after.channels, channel));
        let matched = saved_remain_zero
            && (!check_volumes
                || after
                    .channels
                    .iter()
                    .map(|item| item.raw_volume)
                    .eq(volumes))
            && check_muted.is_none_or(|muted| after.muted == muted)
            && match command {
                PulseEndpointCommand::SetPort { name, .. } => {
                    after.active_port.as_ref() == Some(name)
                }
                PulseEndpointCommand::SetDefault => {
                    self.read_default(&id.server_session, id.direction)? == id.name
                }
                _ => true,
            };
        if matched {
            Ok(())
        } else {
            Err(PulseError::ReadbackMismatch)
        }
    }

    /// Selects the best available profile for mode, sets it, then makes the card's matching
    /// sink the default. Each write is preceded by a session guard and followed by readback.
    fn select_card(
        &self,
        session: &PulseServerSession,
        expected: &PulseCard,
        mode: SoundMode,
    ) -> Result<PulseSelection, PulseError> {
        let card = expected.id;
        let descriptor = self
            .guarded(session, |inner| inner.cards(session))?
            .into_iter()
            .find(|item| item.id == card && item.name == expected.name)
            .ok_or(PulseError::UnknownCard)?;
        let profile = best_profile(descriptor.profiles.iter().filter(|profile| {
            profile.mode == Some(mode)
                && expected
                    .profiles
                    .iter()
                    .any(|item| item.name == profile.name && item.mode == Some(mode))
        }))
        .ok_or(PulseError::UnsupportedMode)?
        .name
        .clone();
        endpoint_text(&descriptor.name)?;
        endpoint_text(&profile)?;
        let sinks = self.finish(session, self.sinks(session))?;
        if !sinks.iter().any(|sink| sink.card == Some(card)) {
            return Err(PulseError::UnknownSink);
        }
        self.set_card_profile(session, card, &descriptor.name, &profile)?;
        let sink = self
            .finish(session, self.sinks(session))?
            .into_iter()
            .find(|sink| sink.card == Some(card) && sink_matches_mode(sink, mode))
            .ok_or(PulseError::UnknownSink)?;
        let endpoint = self
            .finish(
                session,
                self.endpoints(PulseEndpointDirection::Playback, session),
            )?
            .into_iter()
            .find(|endpoint| {
                endpoint.id.index == sink.index
                    && endpoint.id.name == sink.name
                    && endpoint.channels == sink.channels
            })
            .ok_or(PulseError::EndpointChanged)?;
        self.guard_session(session)?;
        let parts = vec![
            "--".into(),
            "set-default-sink".into(),
            endpoint.id.name.clone(),
        ];
        self.session_command(session, parts)?;
        self.guard_session(session)?;
        let readback = self.endpoint(&endpoint.id)?;
        if self.read_default(session, PulseEndpointDirection::Playback)? != endpoint.id.name {
            return Err(PulseError::ReadbackMismatch);
        }
        let observed = self.observe_card(session, card, &descriptor.name)?;
        if observed.active_profile.as_deref() != Some(profile.as_str()) {
            return Err(PulseError::ReadbackMismatch);
        }
        self.guard_session(session)?;
        Ok(PulseSelection {
            server_session: session.clone(),
            card,
            profile,
            sink: sink.index,
            endpoint: readback.id,
        })
    }

    /// Writes an advertised available profile after fresh observation, then reads it back.
    fn set_card_profile(
        &self,
        session: &PulseServerSession,
        card: AudioCardId,
        card_name: &str,
        profile: &str,
    ) -> Result<(), PulseError> {
        let observed = self.observe_card(session, card, card_name)?;
        if !observed
            .profiles
            .iter()
            .any(|item| item.name == profile && item.availability == PulseAvailability::Available)
        {
            return Err(PulseError::UnsupportedMode);
        }
        self.guard_session(session)?;
        self.clear_profile_journals();
        let parts = vec![
            "--".into(),
            "set-card-profile".into(),
            card_name.into(),
            profile.into(),
        ];
        self.session_command(session, parts)?;
        let observed = self.observe_card(session, card, card_name)?;
        if observed.active_profile.as_deref() != Some(profile) {
            return Err(PulseError::ReadbackMismatch);
        }
        Ok(())
    }
}

fn channel_is_zero(channels: &[PulseChannel], name: &str) -> bool {
    channels
        .iter()
        .any(|channel| channel.name == name && channel.raw_volume == 0)
}

/// Highest priority wins; equal priorities prefer the lexically smaller name.
fn best_profile<'a>(profiles: impl Iterator<Item = &'a PulseProfile>) -> Option<&'a PulseProfile> {
    profiles
        .filter(|profile| profile.availability == PulseAvailability::Available)
        .max_by(|first, second| {
            first
                .priority
                .cmp(&second.priority)
                .then_with(|| second.name.cmp(&first.name))
        })
}

/// External-pactl worker adapter: no command at construction, one lazy shared worker. Queued
/// cancel/drop suppresses execution; running subprocesses are never cancelled; drop never joins.
#[derive(Clone)]
pub struct PulseAudioAdapter {
    owner: Arc<PulseOwner>,
}

impl PulseAudioAdapter {
    pub fn same_owner(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.owner, &other.owner)
    }

    /// Own an injectable runner without running it or changing host state.
    pub fn new(runner: Arc<dyn PulseCommandRunner>) -> Self {
        let inner = Arc::new_cyclic(|this| Inner {
            this: this.clone(),
            runner,
            muted_sinks: Mutex::default(),
            muted_sources: Mutex::default(),
            server: Mutex::new(ServerState {
                epoch: 0,
                identity: None,
            }),
        });
        let shared = Arc::new(WorkerShared {
            queue: Mutex::new(WorkerQueue {
                pending: VecDeque::new(),
                running: false,
                running_control: false,
                next_id: 0,
                control_revision: 0,
                started: false,
                exited: false,
                closed: None,
            }),
            ready: Condvar::new(),
        });
        Self {
            owner: Arc::new(PulseOwner { inner, shared }),
        }
    }

    /// Construct the real utility boundary; commands start only through request methods.
    pub fn system() -> Self {
        Self::new(Arc::new(SystemPactlRunner))
    }

    /// Local admission/execution state, not server readiness or connectivity.
    pub fn status(&self) -> PulseWorkerStatus {
        let queue = lock(&self.owner.shared.queue);
        let state = match (queue.started, queue.closed.is_some(), queue.exited) {
            (false, false, _) => PulseWorkerState::Dormant,
            (true, false, _) => PulseWorkerState::Running,
            (true, true, false) => PulseWorkerState::Closing,
            _ => PulseWorkerState::Closed,
        };
        PulseWorkerStatus {
            state,
            queued: queue.pending.len(),
            running: usize::from(queue.running),
        }
    }

    /// Seal admission and reject queued work; an already running operation finishes.
    /// This does not join the thread, kill pactl, restore volumes or undo server effects.
    pub fn request_shutdown(&self) {
        stop_worker(&self.owner.shared, PulseError::WorkerClosed);
        self.owner.inner.invalidate_server();
    }

    /// Pure local check that never contacts the server and cannot discover an unobserved
    /// restart; preparation must refresh explicitly.
    pub fn session_is_current(&self, session: &PulseServerSession) -> bool {
        matches!(
            self.status().state,
            PulseWorkerState::Dormant | PulseWorkerState::Running
        ) && self.owner.inner.local_session_matches(session)
    }

    /// Counts accepted control requests, including cancelled ones. External clients are
    /// outside this local revision and require fresh server readback.
    pub fn control_revision(&self) -> u64 {
        lock(&self.owner.shared.queue).control_revision
    }

    pub fn control_is_idle(&self) -> bool {
        let queue = lock(&self.owner.shared.queue);
        !queue.running_control && !queue.pending.iter().any(|job| job.mutating)
    }

    pub fn refresh_server_async(&self) -> Result<PulseFuture<PulseServerSession>, PulseError> {
        self.schedule(false, Inner::observe_server)
    }

    fn schedule<T: Send + 'static>(
        &self,
        mutating: bool,
        operation: impl FnOnce(&Inner) -> Result<T, PulseError> + Send + 'static,
    ) -> Result<PulseFuture<T>, PulseError> {
        let shared = &self.owner.shared;
        let mut queue = lock(&shared.queue);
        if let Some(closed) = &queue.closed {
            return Err(closed.clone());
        }
        if queue.pending.len() + usize::from(queue.running) >= MAX_PULSE_WORKER_REQUESTS {
            return Err(PulseError::Backpressure);
        }
        if !queue.started {
            let worker = shared.clone();
            let inner = self.owner.inner.clone();
            std::thread::Builder::new()
                .name("hex-toolkit-pulse-control".into())
                .spawn(move || worker_main(worker, inner))
                .map_err(|error| PulseError::WorkerSpawn(error.to_string()))?;
            queue.started = true;
        }
        queue.next_id += 1;
        if mutating {
            queue.control_revision += 1;
        }
        let state = Arc::new(Mutex::new(Completion {
            outcome: None,
            taken: false,
            waker: None,
        }));
        let completion = state.clone();
        let run: Job = Box::new(move |target| {
            let outcome = match target {
                Ok((inner, shared)) => {
                    // A panicking runner must still release the running slot and its future.
                    let outcome = catch_unwind(AssertUnwindSafe(|| operation(inner)))
                        .unwrap_or(Err(PulseError::WorkerPanicked));
                    let mut queue = lock(&shared.queue);
                    queue.running = false;
                    queue.running_control = false;
                    outcome
                }
                Err(error) => Err(error),
            };
            complete(&completion, outcome);
        });
        let id = queue.next_id;
        queue.pending.push_back(QueuedJob { id, mutating, run });
        drop(queue);
        shared.ready.notify_one();
        Ok(PulseFuture {
            id,
            shared: Arc::downgrade(shared),
            state,
        })
    }

    /// Discover cards and sinks from structured JSON on the worker thread.
    pub fn discover_async(&self) -> Result<PulseFuture<PulseSnapshot>, PulseError> {
        self.schedule(false, |inner| {
            let server_session = inner.observe_server()?;
            let discovery = inner
                .cards(&server_session)
                .and_then(|cards| Ok((cards, inner.sinks(&server_session)?)));
            let (cards, sinks) = inner.finish(&server_session, discovery)?;
            Ok(PulseSnapshot {
                server_session,
                cards,
                sinks,
            })
        })
    }

    /// Discover ports and ordered volumes for one direction, including virtual/monitor
    /// capture sources. This reads metadata and starts no PCM capture.
    pub fn discover_endpoints_async(
        &self,
        direction: PulseEndpointDirection,
    ) -> Result<PulseFuture<Vec<PulseEndpoint>>, PulseError> {
        self.schedule(false, move |inner| {
            let session = inner.observe_server()?;
            inner.finish(&session, inner.endpoints(direction, &session))
        })
    }

    pub fn observe_endpoint_async(
        &self,
        endpoint: &PulseEndpointId,
    ) -> Result<PulseFuture<PulseEndpoint>, PulseError> {
        self.check_owner(&endpoint.owner, PulseError::EndpointChanged)?;
        let endpoint = endpoint.clone();
        self.schedule(false, move |inner| inner.endpoint(&endpoint))
    }

    /// Launch the system pactl event process, even with an injected runner. Take a fresh
    /// snapshot to cover the startup gap; dropping the handle never joins.
    #[cfg(unix)]
    pub fn subscribe_system_async(
        &self,
        session: &PulseServerSession,
    ) -> Result<PulseFuture<PulseSubscription>, PulseError> {
        self.check_owner(&session.owner, PulseError::ServerSessionInvalidated)?;
        let session = session.clone();
        self.schedule(false, move |inner| {
            inner.guard_session(&session)?;
            PulseSubscription::start(inner.this.clone(), session, false)
        })
    }

    /// Service-restart recovery: subscribes on a fresh session; after server loss it re-observes
    /// with backoff, follows the new session and queues a Server Change event before its events.
    #[cfg(unix)]
    pub fn subscribe_system_reconnecting_async(
        &self,
    ) -> Result<PulseFuture<PulseSubscription>, PulseError> {
        self.schedule(false, |inner| {
            let session = inner.observe_server()?;
            PulseSubscription::start(inner.this.clone(), session, true)
        })
    }

    pub fn discover_application_streams_async(
        &self,
        direction: PulseEndpointDirection,
    ) -> Result<PulseFuture<Vec<PulseApplicationStream>>, PulseError> {
        self.schedule(false, move |inner| {
            let session = inner.observe_server()?;
            inner.finish(&session, inner.application_streams(direction, &session))
        })
    }

    /// Moves a stream to an endpoint of the same direction and session, then reads back the
    /// stream route and the destination identity. No rollback or replay occurs.
    pub fn move_application_stream_async(
        &self,
        stream: &PulseApplicationStreamId,
        target: &PulseEndpointId,
    ) -> Result<PulseFuture<()>, PulseError> {
        self.check_owner(&stream.owner, PulseError::StreamChanged)?;
        self.check_owner(&target.owner, PulseError::StreamChanged)?;
        if stream.direction != target.direction {
            return Err(PulseError::StreamDirectionMismatch);
        }
        if stream.server_session != target.server_session {
            return Err(PulseError::ServerSessionInvalidated);
        }
        let stream = stream.clone();
        let target = target.clone();
        self.schedule(true, move |inner| {
            let session = &stream.server_session;
            inner.guard_session(session)?;
            inner.application_stream(&stream)?;
            inner.endpoint(&target)?;
            inner.guard_session(session)?;
            let command = match stream.direction {
                PulseEndpointDirection::Playback => "move-sink-input",
                PulseEndpointDirection::Capture => "move-source-output",
            };
            let parts = vec![
                "--".into(),
                command.into(),
                stream.index.to_string(),
                target.name.clone(),
            ];
            inner.session_command(session, parts)?;
            let after = inner.application_stream(&stream)?;
            inner.endpoint(&target)?;
            if after.endpoint_index != target.index {
                return Err(PulseError::ReadbackMismatch);
            }
            Ok(())
        })
    }

    /// Stream move with an owned receipt (before, target, flags, readback, primary and readback
    /// errors); no retry or rollback; admission refusals still return Err unqueued.
    pub fn move_application_stream_receipt_async(
        &self,
        stream: &PulseApplicationStreamId,
        target: &PulseEndpointId,
    ) -> Result<PulseFuture<PulseStreamMoveReceipt>, PulseError> {
        self.check_owner(&stream.owner, PulseError::StreamChanged)?;
        self.check_owner(&target.owner, PulseError::StreamChanged)?;
        if stream.direction != target.direction {
            return Err(PulseError::StreamDirectionMismatch);
        }
        if stream.server_session != target.server_session {
            return Err(PulseError::ServerSessionInvalidated);
        }
        let stream = stream.clone();
        let target = target.clone();
        self.schedule(true, move |inner| {
            let mut receipt = PulseStreamMoveReceipt {
                target_index: target.index,
                before: None,
                target: None,
                attempted: false,
                acknowledged: false,
                after: None,
                error: None,
                readback_error: None,
            };
            let session = &stream.server_session;
            let prepared = inner.guard_session(session).and_then(|()| {
                receipt.before = Some(inner.application_stream(&stream)?);
                receipt.target = Some(inner.endpoint(&target)?);
                inner.guard_session(session)
            });
            if let Err(error) = prepared {
                receipt.error = Some(error);
                return Ok(receipt);
            }
            let command = match stream.direction {
                PulseEndpointDirection::Playback => "move-sink-input",
                PulseEndpointDirection::Capture => "move-source-output",
            };
            let parts = vec![
                "--".into(),
                command.into(),
                stream.index.to_string(),
                target.name.clone(),
            ];
            receipt.attempted = true;
            match inner.session_command(session, parts) {
                Ok(_) => receipt.acknowledged = true,
                Err(error) => receipt.error = Some(error),
            }
            match inner.application_stream(&stream) {
                Ok(after) => {
                    if receipt.acknowledged && after.endpoint_index != target.index {
                        receipt.error = Some(PulseError::ReadbackMismatch);
                    }
                    receipt.after = Some(after);
                }
                Err(error) => receipt.readback_error = Some(error),
            }
            Ok(receipt)
        })
    }

    /// Endpoint command with an owned report: before/after, flags, default name afterwards,
    /// primary error, secondary read failures and journal invalidation.
    pub fn apply_endpoint_report_async(
        &self,
        endpoint: &PulseEndpointId,
        command: &PulseEndpointCommand,
    ) -> Result<PulseFuture<PulseEndpointCommandReport>, PulseError> {
        self.check_owner(&endpoint.owner, PulseError::EndpointChanged)?;
        if let PulseEndpointCommand::SetPort { name, .. } = command {
            endpoint_text(name)?;
        }
        let endpoint = endpoint.clone();
        let command = command.clone();
        self.schedule(true, move |inner| {
            let mut report = PulseEndpointCommandReport {
                before: None,
                attempted: false,
                acknowledged: false,
                after: None,
                default_name: None,
                error: None,
                secondary_errors: Vec::new(),
                restoration_invalidated: false,
            };
            match inner.endpoint(&endpoint) {
                Ok(before) => report.before = Some(before),
                Err(error) => {
                    report.error = Some(error);
                    inner.clear_endpoint_journal(&endpoint);
                    report.restoration_invalidated = true;
                    return Ok(report);
                }
            }
            let result = inner.control_endpoint(&endpoint, &command, &mut report.attempted);
            report.acknowledged = match &result {
                Ok(()) => true,
                Err(PulseError::ReadbackMismatch) => report.attempted,
                Err(_) => false,
            };
            if let Err(error) = result {
                let changed = matches!(
                    error,
                    PulseError::EndpointChanged
                        | PulseError::ServerChanged { .. }
                        | PulseError::ServerSessionInvalidated
                );
                if report.attempted || changed {
                    inner.clear_endpoint_journal(&endpoint);
                    report.restoration_invalidated = true;
                }
                report.error = Some(error);
            }
            if report.attempted {
                match inner.endpoint(&endpoint) {
                    Ok(after) => report.after = Some(after),
                    Err(error) => report.secondary_errors.push(error),
                }
            }
            match inner.read_default(&endpoint.server_session, endpoint.direction) {
                Ok(name) => report.default_name = Some(name),
                Err(error) => report.secondary_errors.push(error),
            }
            Ok(report)
        })
    }

    /// Revalidate the endpoint token and apply one command on the worker. A failed attempt
    /// or a changed endpoint/server clears that endpoint's software-mute journal.
    pub fn apply_endpoint_async(
        &self,
        endpoint: &PulseEndpointId,
        command: &PulseEndpointCommand,
    ) -> Result<PulseFuture<()>, PulseError> {
        self.check_owner(&endpoint.owner, PulseError::EndpointChanged)?;
        if let PulseEndpointCommand::SetPort { name, .. } = command {
            endpoint_text(name)?;
        }
        let endpoint = endpoint.clone();
        let command = command.clone();
        self.schedule(true, move |inner| {
            let mut attempted = false;
            let result = inner.control_endpoint(&endpoint, &command, &mut attempted);
            if let Err(error) = &result {
                let changed = matches!(
                    error,
                    PulseError::EndpointChanged
                        | PulseError::ServerChanged { .. }
                        | PulseError::ServerSessionInvalidated
                );
                if attempted || changed {
                    inner.clear_endpoint_journal(&endpoint);
                }
            }
            result
        })
    }

    /// Selects the best advertised available profile for mode; the name-derived mode is only
    /// a hint and endpoint maps must be observed separately.
    pub fn set_card_mode_from_snapshot_async(
        &self,
        snapshot: &PulseSnapshot,
        card: AudioCardId,
        mode: SoundMode,
    ) -> Result<PulseFuture<()>, PulseError> {
        let descriptor = find_card(snapshot, card)?;
        let profile = best_profile(
            descriptor
                .profiles
                .iter()
                .filter(|profile| profile.mode == Some(mode)),
        )
        .ok_or(PulseError::UnsupportedMode)?;
        self.set_card_profile_from_snapshot_async(snapshot, card, &profile.name)
    }

    /// Sets one advertised profile. Standard pactl JSON relates no endpoint to the card, so
    /// callers discover and choose an endpoint separately.
    pub fn set_card_profile_from_snapshot_async(
        &self,
        snapshot: &PulseSnapshot,
        card: AudioCardId,
        profile: &str,
    ) -> Result<PulseFuture<()>, PulseError> {
        self.check_owner(
            &snapshot.server_session.owner,
            PulseError::ServerSessionInvalidated,
        )?;
        endpoint_text(profile)?;
        let expected = find_card(snapshot, card)?;
        endpoint_text(&expected.name)?;
        if !expected.profiles.iter().any(|item| item.name == profile) {
            return Err(PulseError::UnsupportedMode);
        }
        let card_name = expected.name.clone();
        let profile = profile.to_owned();
        let session = snapshot.server_session.clone();
        self.schedule(true, move |inner| {
            inner.set_card_profile(&session, card, &card_name, &profile)
        })
    }

    /// Select a profile from one snapshot, then make the card's matching sink the default.
    /// Needs a card association in sink JSON; a missing one rejects before mutation.
    pub fn select_card_from_snapshot_async(
        &self,
        snapshot: &PulseSnapshot,
        card: AudioCardId,
        mode: SoundMode,
    ) -> Result<PulseFuture<PulseSelection>, PulseError> {
        self.check_owner(
            &snapshot.server_session.owner,
            PulseError::ServerSessionInvalidated,
        )?;
        let expected = find_card(snapshot, card)?.clone();
        let session = snapshot.server_session.clone();
        self.schedule(true, move |inner| {
            inner.select_card(&session, &expected, mode)
        })
    }

    fn check_owner(&self, owner: &Weak<Inner>, error: PulseError) -> Result<(), PulseError> {
        if std::ptr::eq(owner.as_ptr(), Arc::as_ptr(&self.owner.inner)) {
            Ok(())
        } else {
            Err(error)
        }
    }
}

fn find_card(snapshot: &PulseSnapshot, card: AudioCardId) -> Result<&PulseCard, PulseError> {
    snapshot
        .cards
        .iter()
        .find(|item| item.id == card)
        .ok_or(PulseError::UnknownCard)
}

fn required_u64(value: &Value, field: &str) -> Result<u64, PulseError> {
    value
        .get(field)
        .and_then(Value::as_u64)
        .ok_or_else(|| PulseError::InvalidJson(format!("missing unsigned {field}")))
}

fn required_u32(value: &Value, field: &str) -> Result<u32, PulseError> {
    u32::try_from(required_u64(value, field)?)
        .map_err(|_| PulseError::InvalidJson(format!("{field} exceeds u32")))
}

fn required_bool(value: &Value, field: &str) -> Result<bool, PulseError> {
    value
        .get(field)
        .and_then(Value::as_bool)
        .ok_or_else(|| PulseError::InvalidJson(format!("missing boolean {field}")))
}

fn json_array<'a>(value: &'a Value, what: &str) -> Result<&'a Vec<Value>, PulseError> {
    value
        .as_array()
        .ok_or_else(|| PulseError::InvalidJson(format!("{what} must be an array")))
}

/// Names become pactl arguments, so they must be nonempty, bounded and free of NUL bytes.
fn endpoint_text(text: &str) -> Result<(), PulseError> {
    if text.is_empty() || text.contains('\0') {
        return Err(PulseError::InvalidJson("empty or NUL endpoint text".into()));
    }
    if text.len() > MAX_PULSE_TEXT_BYTES {
        return Err(PulseError::EndpointLimit("text bytes"));
    }
    Ok(())
}

fn required_text(value: &Value, field: &str) -> Result<String, PulseError> {
    let text = value
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| PulseError::InvalidJson(format!("missing string {field}")))?;
    endpoint_text(text)?;
    Ok(text.to_owned())
}

fn optional_text(value: &Value, field: &str) -> Result<Option<String>, PulseError> {
    match value.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => endpoint_text(text).map(|()| Some(text.clone())),
        _ => Err(PulseError::InvalidJson(format!(
            "invalid nullable string {field}"
        ))),
    }
}

fn parse_server_identity(value: Value) -> Result<PulseServerIdentity, PulseError> {
    let invalid = || PulseError::InvalidJson("invalid instance cookie".into());
    let cookie = required_text(&value, "cookie")?;
    let (high, low) = cookie.split_once(':').ok_or_else(invalid)?;
    let half = |text: &str| {
        if text.len() == 4 && text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            u16::from_str_radix(text, 16).map_err(|_| invalid())
        } else {
            Err(invalid())
        }
    };
    let instance_cookie = (u32::from(half(high)?) << u16::BITS) | u32::from(half(low)?);
    Ok(PulseServerIdentity {
        server_string: required_text(&value, "server_string")?,
        server_name: required_text(&value, "server_name")?,
        server_version: required_text(&value, "server_version")?,
        user_name: required_text(&value, "user_name")?,
        host_name: required_text(&value, "host_name")?,
        protocol_version: required_u32(&value, "server_protocol_version")?,
        instance_cookie,
    })
}

fn profile_mode(name: &str) -> Option<SoundMode> {
    name.split('+')
        .filter_map(|part| part.strip_prefix("output:"))
        .find_map(|output| {
            if output.contains("surround-71") || output.contains("surround71") {
                Some(SoundMode::Surround71)
            } else if output.contains("surround-51") || output.contains("surround51") {
                Some(SoundMode::Surround51)
            } else if output.contains("-stereo") {
                Some(SoundMode::Stereo)
            } else {
                None
            }
        })
}

/// Card-profile availability is boolean (or yes/no) in pactl v17, unlike tri-state ports.
fn parse_profile(name: String, value: &Value) -> Result<PulseProfile, PulseError> {
    endpoint_text(&name)?;
    let availability = match value.get("available") {
        Some(Value::Bool(true)) => PulseAvailability::Available,
        Some(Value::Bool(false)) => PulseAvailability::Unavailable,
        Some(Value::String(value)) if value == "yes" => PulseAvailability::Available,
        Some(Value::String(value)) if value == "no" => PulseAvailability::Unavailable,
        _ => PulseAvailability::Unknown,
    };
    Ok(PulseProfile {
        mode: profile_mode(&name),
        name,
        availability,
        priority: required_u64(value, "priority")?,
    })
}

fn parse_cards(value: Value) -> Result<Vec<PulseCard>, PulseError> {
    let mut cards: Vec<PulseCard> = Vec::new();
    for value in json_array(&value, "cards")? {
        let id = AudioCardId::new(u64::from(required_u32(value, "index")?));
        let name = required_text(value, "name")?;
        if cards.iter().any(|card| card.id == id || card.name == name) {
            return Err(PulseError::InvalidJson(
                "duplicate card index or name".into(),
            ));
        }
        let profiles = match value.get("profiles") {
            Some(Value::Object(profiles)) => profiles
                .iter()
                .map(|(name, value)| parse_profile(name.clone(), value))
                .collect::<Result<Vec<_>, _>>()?,
            Some(Value::Array(profiles)) => profiles
                .iter()
                .map(|profile| parse_profile(required_text(profile, "name")?, profile))
                .collect::<Result<Vec<_>, _>>()?,
            _ => {
                let message = "card profiles must be an object or array";
                return Err(PulseError::InvalidJson(message.into()));
            }
        };
        let names: BTreeSet<_> = profiles.iter().map(|profile| &profile.name).collect();
        if names.len() != profiles.len() {
            return Err(PulseError::InvalidJson("duplicate profile name".into()));
        }
        let active_profile = optional_text(value, "active_profile")?;
        if active_profile
            .as_ref()
            .is_some_and(|name| !names.contains(name))
        {
            let message = "active profile absent from advertised profiles";
            return Err(PulseError::InvalidJson(message.into()));
        }
        cards.push(PulseCard {
            id,
            name,
            profiles,
            active_profile,
        });
    }
    Ok(cards)
}

fn channel_position(name: &str) -> Option<ChannelPosition> {
    match name {
        "front-left" => Some(ChannelPosition::FrontLeft),
        "front-right" => Some(ChannelPosition::FrontRight),
        "front-center" => Some(ChannelPosition::FrontCenter),
        "lfe" => Some(ChannelPosition::LowFrequency),
        "rear-left" => Some(ChannelPosition::RearLeft),
        "rear-right" => Some(ChannelPosition::RearRight),
        "side-left" => Some(ChannelPosition::SideLeft),
        "side-right" => Some(ChannelPosition::SideRight),
        _ => None,
    }
}

fn parse_sinks(value: Value) -> Result<Vec<PulseSink>, PulseError> {
    let mut sinks: Vec<PulseSink> = Vec::new();
    for value in json_array(&value, "sinks")? {
        let index = required_u32(value, "index")?;
        let name = required_text(value, "name")?;
        if sinks
            .iter()
            .any(|sink| sink.index == index || sink.name == name)
        {
            return Err(PulseError::InvalidJson(
                "duplicate sink index or name".into(),
            ));
        }
        let card = match value.get("card") {
            Some(Value::Null) | None => None,
            Some(card) => Some(AudioCardId::new(card.as_u64().ok_or_else(|| {
                PulseError::InvalidJson("card must be unsigned index or null".into())
            })?)),
        };
        sinks.push(PulseSink {
            index,
            name,
            card,
            muted: required_bool(value, "mute")?,
            channels: parse_channels(value)?,
        });
    }
    Ok(sinks)
}

fn sink_matches_mode(sink: &PulseSink, mode: SoundMode) -> bool {
    let positions = sink
        .channels
        .iter()
        .map(|channel| channel.position)
        .collect::<Option<Vec<_>>>();
    positions.is_some_and(|positions| mode.accepts_positions(&positions))
}

fn parse_channels(value: &Value) -> Result<Vec<PulseChannel>, PulseError> {
    let names: Vec<String> = match value.get("channel_map") {
        Some(Value::String(map)) => map.split(',').map(|name| name.trim().to_owned()).collect(),
        Some(Value::Array(map)) => map
            .iter()
            .map(|name| {
                name.as_str().map(str::to_owned).ok_or_else(|| {
                    PulseError::InvalidJson("channel map entry must be string".into())
                })
            })
            .collect::<Result<_, _>>()?,
        _ => {
            let message = "channel_map must be a string or array";
            return Err(PulseError::InvalidJson(message.into()));
        }
    };
    if names.len() > MAX_PULSE_CHANNELS {
        return Err(PulseError::EndpointLimit("channel count"));
    }
    if names.is_empty() || names.iter().collect::<BTreeSet<_>>().len() != names.len() {
        return Err(PulseError::InvalidJson(
            "empty or duplicate channel map".into(),
        ));
    }
    names
        .into_iter()
        .map(|name| {
            endpoint_text(&name)?;
            let raw_volume = value
                .get("volume")
                .and_then(|volume| volume.get(&name))
                .and_then(|volume| volume.get("value"))
                .and_then(Value::as_u64)
                .and_then(|volume| u32::try_from(volume).ok())
                .ok_or_else(|| {
                    PulseError::InvalidJson(format!("missing raw channel volume for {name}"))
                })?;
            Ok(PulseChannel {
                position: channel_position(&name),
                name,
                raw_volume,
            })
        })
        .collect()
}

fn parse_port(port: &Value) -> Result<PulsePort, PulseError> {
    let description = port
        .get("description")
        .and_then(Value::as_str)
        .ok_or_else(|| PulseError::InvalidJson("missing port description".into()))?;
    if description.contains('\0') {
        return Err(PulseError::InvalidJson("NUL port description".into()));
    }
    if description.len() > MAX_PULSE_TEXT_BYTES {
        return Err(PulseError::EndpointLimit("text bytes"));
    }
    let availability_label = required_text(port, "availability")?;
    let availability = match availability_label.as_str() {
        "available" => PulseAvailability::Available,
        "not available" => PulseAvailability::Unavailable,
        _ => PulseAvailability::Unknown,
    };
    Ok(PulsePort {
        name: required_text(port, "name")?,
        description: description.to_owned(),
        availability,
        availability_label,
        priority: required_u64(port, "priority")?,
    })
}

fn parse_endpoints(
    value: Value,
    direction: PulseEndpointDirection,
    session: &PulseServerSession,
) -> Result<Vec<PulseEndpoint>, PulseError> {
    let mut endpoints: Vec<PulseEndpoint> = Vec::new();
    let listing = json_array(&value, "endpoints")?;
    if listing.len() > MAX_PULSE_ENDPOINTS {
        return Err(PulseError::EndpointLimit("endpoint count"));
    }
    for value in listing {
        let index = required_u32(value, "index")?;
        let name = required_text(value, "name")?;
        if endpoints
            .iter()
            .any(|endpoint| endpoint.id.index == index || endpoint.id.name == name)
        {
            return Err(PulseError::InvalidJson(
                "duplicate endpoint index or name".into(),
            ));
        }
        let channels = parse_channels(value)?;
        let ports = value
            .get("ports")
            .and_then(Value::as_array)
            .ok_or_else(|| PulseError::InvalidJson("endpoint ports must be an array".into()))?;
        if ports.len() > MAX_PULSE_PORTS {
            return Err(PulseError::EndpointLimit("port count"));
        }
        let ports = ports
            .iter()
            .map(parse_port)
            .collect::<Result<Vec<_>, _>>()?;
        let port_names: BTreeSet<_> = ports.iter().map(|port| &port.name).collect();
        if port_names.len() != ports.len() {
            return Err(PulseError::InvalidJson("duplicate port name".into()));
        }
        let active_port = optional_text(value, "active_port")?;
        if active_port
            .as_ref()
            .is_some_and(|name| !port_names.contains(name))
        {
            let message = "active port absent from advertised ports";
            return Err(PulseError::InvalidJson(message.into()));
        }
        let monitor_source = match direction {
            PulseEndpointDirection::Capture => optional_text(value, "monitor_source")?,
            PulseEndpointDirection::Playback => None,
        };
        endpoints.push(PulseEndpoint {
            id: PulseEndpointId {
                owner: session.owner.clone(),
                direction,
                index,
                name,
                channel_names: channels
                    .iter()
                    .map(|channel| channel.name.clone())
                    .collect(),
                server_session: session.clone(),
            },
            muted: required_bool(value, "mute")?,
            channels,
            ports,
            active_port,
            monitor_source,
            software_mutes: Vec::new(),
        });
    }
    Ok(endpoints)
}

fn optional_stream_index(value: &Value, field: &str) -> Result<Option<u32>, PulseError> {
    let invalid = || PulseError::InvalidJson(format!("invalid stream {field}"));
    match value.get(field) {
        Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => text.parse().map(Some).map_err(|_| invalid()),
        Some(value) => value
            .as_u64()
            .and_then(|number| u32::try_from(number).ok())
            .map(Some)
            .ok_or_else(invalid),
        None => Err(PulseError::InvalidJson(format!("missing stream {field}"))),
    }
}

fn parse_application_streams(
    value: Value,
    direction: PulseEndpointDirection,
    session: &PulseServerSession,
) -> Result<Vec<PulseApplicationStream>, PulseError> {
    let mut streams: Vec<PulseApplicationStream> = Vec::new();
    for value in json_array(&value, "application streams")? {
        let index = required_u32(value, "index")?;
        if streams.iter().any(|stream| stream.id.index == index) {
            return Err(PulseError::InvalidJson(
                "duplicate application stream index".into(),
            ));
        }
        let mut properties = BTreeMap::new();
        let props = value
            .get("properties")
            .and_then(Value::as_object)
            .ok_or_else(|| PulseError::InvalidJson("stream properties must be an object".into()))?;
        for (key, text) in props {
            endpoint_text(key)?;
            let text = text
                .as_str()
                .filter(|text| !text.contains('\0'))
                .ok_or_else(|| PulseError::InvalidJson("stream property must be text".into()))?;
            properties.insert(key.clone(), text.to_owned());
        }
        let channels = parse_channels(value)?;
        streams.push(PulseApplicationStream {
            id: PulseApplicationStreamId {
                owner: session.owner.clone(),
                direction,
                index,
                client: optional_stream_index(value, "client")?,
                owner_module: optional_stream_index(value, "owner_module")?,
                driver: required_text(value, "driver")?,
                sample_specification: required_text(value, "sample_specification")?,
                channel_names: channels
                    .iter()
                    .map(|channel| channel.name.clone())
                    .collect(),
                properties,
                server_session: session.clone(),
            },
            endpoint_index: required_u32(value, direction.noun())?,
            channels,
            muted: required_bool(value, "mute")?,
            corked: required_bool(value, "corked")?,
        });
    }
    Ok(streams)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PulseEventKind {
    New,
    Change,
    Remove,
    Unknown(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PulseEventFacility {
    Sink,
    Source,
    SinkInput,
    SourceOutput,
    Module,
    Client,
    SampleCache,
    Server,
    Card,
    Unknown(String),
}

/// Change hint, never a full snapshot or durable server sequence; sequence is local to this
/// subscription. Structural and server events revoke cached sessions.
#[derive(Clone, Debug)]
pub struct PulseEvent {
    pub sequence: u64,
    pub kind: PulseEventKind,
    pub facility: PulseEventFacility,
    pub index: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PulseSubscriptionStatus {
    Starting,
    ProcessRunning,
    /// A reconnecting subscription waits for the server to come back.
    Reconnecting,
    Ended,
}

#[cfg(unix)]
struct EventQueue {
    events: VecDeque<PulseEvent>,
    status: PulseSubscriptionStatus,
    error: Option<PulseError>,
    waker: Option<Waker>,
    sequence: u64,
    session: PulseServerSession,
    reconnects: u64,
}

#[cfg(unix)]
struct EventShared {
    queue: Mutex<EventQueue>,
    stopped: AtomicBool,
    changed: Condvar,
}

/// Owns event delivery, not the adapter or daemon; a worker drains pipes and reaps its child.
/// Buffered events precede the terminal error.
#[cfg(unix)]
pub struct PulseSubscription {
    shared: Arc<EventShared>,
}

#[cfg(unix)]
impl PulseSubscription {
    fn start(
        owner: Weak<Inner>,
        session: PulseServerSession,
        reconnect: bool,
    ) -> Result<Self, PulseError> {
        let shared = Arc::new(EventShared {
            queue: Mutex::new(EventQueue {
                events: VecDeque::new(),
                status: PulseSubscriptionStatus::Starting,
                error: None,
                waker: None,
                sequence: 0,
                session: session.clone(),
                reconnects: 0,
            }),
            stopped: AtomicBool::new(false),
            changed: Condvar::new(),
        });
        let worker = shared.clone();
        std::thread::Builder::new()
            .name("hex-toolkit-pulse-events".into())
            .spawn(move || {
                let mut session = session;
                let error = loop {
                    let error = subscription_main(&worker, &owner, &session);
                    if let Some(inner) = owner.upgrade() {
                        inner.invalidate_server();
                    }
                    if !reconnect || error.is_none() {
                        break error;
                    }
                    match reconnect_server(&worker, &owner) {
                        Ok(next) => session = next,
                        Err(None) => break error,
                        Err(Some(overflow)) => break Some(overflow),
                    }
                };
                let waker = {
                    let mut queue = lock(&worker.queue);
                    queue.status = PulseSubscriptionStatus::Ended;
                    queue.error = error;
                    queue.waker.take()
                };
                if let Some(waker) = waker {
                    waker.wake();
                }
            })
            .map_err(|error| PulseError::WorkerSpawn(error.to_string()))?;
        Ok(Self { shared })
    }

    pub fn status(&self) -> PulseSubscriptionStatus {
        lock(&self.shared.queue).status
    }

    /// The server session the event process currently follows; a reconnect replaces it.
    pub fn session(&self) -> PulseServerSession {
        lock(&self.shared.queue).session.clone()
    }

    /// How many times a reconnecting subscription followed a restarted server.
    pub fn reconnect_count(&self) -> u64 {
        lock(&self.shared.queue).reconnects
    }

    pub fn request_stop(&self) {
        self.shared.stopped.store(true, Ordering::Release);
        self.shared.changed.notify_one();
    }

    /// Returns a buffered event, the terminal error once ended, or None.
    pub fn try_next(&mut self) -> Result<Option<PulseEvent>, PulseError> {
        let mut queue = lock(&self.shared.queue);
        match (queue.events.pop_front(), &queue.error) {
            (Some(event), _) => Ok(Some(event)),
            (None, Some(error)) => Err(error.clone()),
            (None, None) => Ok(None),
        }
    }

    /// Waits for the next event; None means the subscription ended after request_stop.
    pub async fn next_event(&mut self) -> Result<Option<PulseEvent>, PulseError> {
        std::future::poll_fn(|context| {
            let mut queue = lock(&self.shared.queue);
            if let Some(event) = queue.events.pop_front() {
                return Poll::Ready(Ok(Some(event)));
            }
            if queue.status == PulseSubscriptionStatus::Ended {
                return Poll::Ready(queue.error.clone().map_or(Ok(None), Err));
            }
            queue.waker = Some(context.waker().clone());
            Poll::Pending
        })
        .await
    }
}

#[cfg(unix)]
impl Drop for PulseSubscription {
    fn drop(&mut self) {
        self.request_stop();
    }
}

/// Structural, server and unknown events revoke the cached session; card changes clear
/// software-mute journals because profile changes can rebuild endpoints.
#[cfg(unix)]
fn apply_event_hint(inner: &Inner, event: &PulseEvent) {
    use PulseEventFacility as Facility;
    let structural = matches!(event.kind, PulseEventKind::New | PulseEventKind::Remove)
        && matches!(
            event.facility,
            Facility::Sink
                | Facility::Source
                | Facility::SinkInput
                | Facility::SourceOutput
                | Facility::Card
        );
    if structural
        || matches!(event.facility, Facility::Server | Facility::Unknown(_))
        || matches!(event.kind, PulseEventKind::Unknown(_))
    {
        inner.invalidate_server();
    } else if event.facility == Facility::Card {
        inner.clear_profile_journals();
    }
}

#[cfg(unix)]
fn parse_event(bytes: &[u8], sequence: u64) -> Result<PulseEvent, PulseError> {
    let value = parse_json(bytes)?;
    let kind = match required_text(&value, "event")?.as_str() {
        "new" => PulseEventKind::New,
        "change" => PulseEventKind::Change,
        "remove" => PulseEventKind::Remove,
        other => PulseEventKind::Unknown(other.to_owned()),
    };
    let facility = match required_text(&value, "on")?.as_str() {
        "sink" => PulseEventFacility::Sink,
        "source" => PulseEventFacility::Source,
        "sink-input" => PulseEventFacility::SinkInput,
        "source-output" => PulseEventFacility::SourceOutput,
        "module" => PulseEventFacility::Module,
        "client" => PulseEventFacility::Client,
        "sample-cache" => PulseEventFacility::SampleCache,
        "server" => PulseEventFacility::Server,
        "card" => PulseEventFacility::Card,
        other => PulseEventFacility::Unknown(other.to_owned()),
    };
    Ok(PulseEvent {
        sequence,
        kind,
        facility,
        index: required_u32(&value, "index")?,
    })
}

/// Runs pactl subscribe until stop, failure or exit, then kills and reaps the child.
/// Returns the terminal error, or None after request_stop.
#[cfg(unix)]
fn subscription_main(
    shared: &EventShared,
    owner: &Weak<Inner>,
    session: &PulseServerSession,
) -> Option<PulseError> {
    let started = (|| -> Result<_, PulseError> {
        let (stdout, stdout_writer) =
            PulseCapture::new(MAX_PULSE_EVENT_BUFFER_BYTES, PulseProcessStop::StdoutLimit)?;
        let (stderr, stderr_writer) = PulseCapture::new(
            MAX_PULSE_COMMAND_STDERR_BYTES,
            PulseProcessStop::StderrLimit,
        )?;
        let parts = vec![
            format!("--server={}", session.identity.server_string),
            "--format=json".into(),
            "--".into(),
            "subscribe".into(),
        ];
        Ok((
            spawn_pactl(&parts, stdout_writer, stderr_writer)?,
            stdout,
            stderr,
        ))
    })();
    let (mut child, mut stdout, mut stderr) = match started {
        Ok(resources) => resources,
        Err(error) => return Some(error),
    };
    lock(&shared.queue).status = PulseSubscriptionStatus::ProcessRunning;
    let error = loop {
        if shared.stopped.load(Ordering::Acquire) {
            break None;
        }
        let Some(inner) = owner.upgrade() else {
            break Some(PulseError::WorkerDropped);
        };
        // Observe exit before draining, so lines written just before exit are still delivered.
        let exited = !matches!(child.try_wait(), Ok(None));
        if let Err(reason) = stdout.drain().and_then(|()| stderr.drain()) {
            break Some(PulseError::ProcessInterrupted(reason));
        }
        let mut consumed = 0;
        let mut failure = None;
        while let Some(length) = stdout.bytes[consumed..]
            .iter()
            .position(|byte| *byte == b'\n')
        {
            let line = &stdout.bytes[consumed..consumed + length];
            consumed += length + 1;
            let sequence = lock(&shared.queue).sequence + 1;
            match parse_event(line, sequence) {
                Ok(event) => {
                    apply_event_hint(&inner, &event);
                    if !push_event(shared, event) {
                        failure = Some(PulseError::Backpressure);
                        break;
                    }
                }
                Err(error) => {
                    failure = Some(error);
                    break;
                }
            }
        }
        if failure.is_some() {
            break failure;
        }
        stdout.bytes.drain(..consumed);
        if exited || stdout.eof {
            break Some(PulseError::SubscriptionEnded);
        }
        drop(inner);
        let queue = lock(&shared.queue);
        if shared.stopped.load(Ordering::Acquire) {
            break None;
        }
        let poll = Duration::from_millis(PULSE_EVENT_POLL_MILLIS);
        drop(shared.changed.wait_timeout(queue, poll));
    };
    stop_pactl(&mut child);
    error
}

// Queues one event under the next subscription sequence and wakes the reader; false means the
// unread queue is full and the event was not queued.
#[cfg(unix)]
fn push_event(shared: &EventShared, event: PulseEvent) -> bool {
    let waker = {
        let mut queue = lock(&shared.queue);
        if queue.events.len() >= MAX_PULSE_SUBSCRIPTION_EVENTS {
            return false;
        }
        queue.sequence = event.sequence;
        queue.events.push_back(event);
        queue.waker.take()
    };
    if let Some(waker) = waker {
        waker.wake();
    }
    true
}

/// Probes pactl info with doubling delays, then records the session and queues Server Change.
/// Err(None) after request_stop or adapter loss; Err(Some) when the full queue refused it.
#[cfg(unix)]
fn reconnect_server(
    shared: &EventShared,
    owner: &Weak<Inner>,
) -> Result<PulseServerSession, Option<PulseError>> {
    lock(&shared.queue).status = PulseSubscriptionStatus::Reconnecting;
    let mut delay = PULSE_RECONNECT_INITIAL_MILLIS;
    loop {
        let queue = lock(&shared.queue);
        if shared.stopped.load(Ordering::Acquire) {
            return Err(None);
        }
        drop(
            shared
                .changed
                .wait_timeout(queue, Duration::from_millis(delay)),
        );
        if shared.stopped.load(Ordering::Acquire) {
            return Err(None);
        }
        let inner = owner.upgrade().ok_or(None)?;
        if let Ok(session) = inner.observe_server() {
            let sequence = {
                let mut queue = lock(&shared.queue);
                queue.session = session.clone();
                queue.reconnects += 1;
                queue.status = PulseSubscriptionStatus::Starting;
                queue.sequence + 1
            };
            let server_change = PulseEvent {
                sequence,
                kind: PulseEventKind::Change,
                facility: PulseEventFacility::Server,
                index: 0,
            };
            if !push_event(shared, server_change) {
                return Err(Some(PulseError::Backpressure));
            }
            return Ok(session);
        }
        delay = (delay * 2).min(PULSE_RECONNECT_MAX_MILLIS);
    }
}

/// Local persistent-worker lifecycle, independent of external service availability.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PulseWorkerState {
    /// Construction has not started a thread or run a command.
    Dormant,
    /// The worker accepts serialized requests, including while idle.
    Running,
    /// Admission is sealed while an accepted operation or worker teardown remains.
    Closing,
    /// Admission and command execution have ended; this is not a joined-thread proof.
    Closed,
}

/// Local queued/running work; completed replies consume no slot. running is zero or one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PulseWorkerStatus {
    pub state: PulseWorkerState,
    pub queued: usize,
    pub running: usize,
}

struct Completion<T> {
    outcome: Option<Result<T, PulseError>>,
    taken: bool,
    waker: Option<Waker>,
}

/// Runs on the worker with the adapter state, or is rejected with the given error.
type Job = Box<dyn FnOnce(Result<(&Inner, &WorkerShared), PulseError>) + Send>;

struct QueuedJob {
    id: u64,
    mutating: bool,
    run: Job,
}

struct WorkerQueue {
    pending: VecDeque<QueuedJob>,
    running: bool,
    running_control: bool,
    next_id: u64,
    control_revision: u64,
    started: bool,
    exited: bool,
    closed: Option<PulseError>,
}

struct WorkerShared {
    queue: Mutex<WorkerQueue>,
    ready: Condvar,
}

struct PulseOwner {
    inner: Arc<Inner>,
    shared: Arc<WorkerShared>,
}

impl Drop for PulseOwner {
    fn drop(&mut self) {
        stop_worker(&self.shared, PulseError::WorkerDropped);
    }
}

fn complete<T>(state: &Mutex<Completion<T>>, outcome: Result<T, PulseError>) {
    let waker = {
        let mut completion = lock(state);
        if completion.taken || completion.outcome.is_some() {
            return;
        }
        completion.outcome = Some(outcome);
        completion.waker.take()
    };
    if let Some(waker) = waker {
        waker.wake();
    }
}

/// Seals admission with the first failure and rejects every queued job with it.
fn stop_worker(shared: &WorkerShared, failure: PulseError) {
    let (pending, failure) = {
        let mut queue = lock(&shared.queue);
        let failure = queue.closed.get_or_insert(failure).clone();
        (std::mem::take(&mut queue.pending), failure)
    };
    shared.ready.notify_all();
    for job in pending {
        (job.run)(Err(failure.clone()));
    }
}

fn worker_main(shared: Arc<WorkerShared>, inner: Arc<Inner>) {
    loop {
        let job = {
            let mut queue = lock(&shared.queue);
            loop {
                if queue.closed.is_some() {
                    break None;
                }
                if let Some(job) = queue.pending.pop_front() {
                    queue.running = true;
                    queue.running_control = job.mutating;
                    break Some(job);
                }
                queue = shared
                    .ready
                    .wait(queue)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        };
        let Some(job) = job else { break };
        (job.run)(Ok((&inner, &shared)));
    }
    drop(inner);
    lock(&shared.queue).exited = true;
}

/// Transfers its terminal result once (then AlreadyTaken); dropping it cancels queued work.
pub struct PulseFuture<T> {
    id: u64,
    shared: Weak<WorkerShared>,
    state: Arc<Mutex<Completion<T>>>,
}

impl<T> PulseFuture<T> {
    /// Remove this queued request without running a command; false means it was already
    /// dispatched, completed or retired. The future then resolves to Cancelled.
    pub fn cancel(&self) -> bool {
        let Some(shared) = self.shared.upgrade() else {
            return false;
        };
        let job = {
            let mut queue = lock(&shared.queue);
            let Some(index) = queue.pending.iter().position(|job| job.id == self.id) else {
                return false;
            };
            queue.pending.remove(index)
        };
        let Some(job) = job else { return false };
        (job.run)(Err(PulseError::Cancelled));
        true
    }
}

impl<T> Future for PulseFuture<T> {
    type Output = Result<T, PulseError>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let mut completion = lock(&self.state);
        if completion.taken {
            return Poll::Ready(Err(PulseError::AlreadyTaken));
        }
        match completion.outcome.take() {
            Some(outcome) => {
                completion.taken = true;
                completion.waker = None;
                Poll::Ready(outcome)
            }
            None => {
                completion.waker = Some(context.waker().clone());
                Poll::Pending
            }
        }
    }
}

impl<T> Drop for PulseFuture<T> {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
#[test]
fn pactl_json_rejects_malformed_or_wrongly_shaped_replies() {
    assert!(parse_json(b"[").is_err());
    assert!(parse_sinks(parse_json(b"{}").unwrap()).is_err());
    assert!(parse_sinks(parse_json(b"[]").unwrap()).unwrap().is_empty());
}
