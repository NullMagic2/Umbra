//! Module: hex_toolkit.system_tray
//! Purpose: Export StatusNotifierItem properties and defer native tray input.
//! Created: 2026-10-06
//! Architecture: One explicit session-bus worker owns the item and watcher registration;
//! caller threads consume events and once-owned futures. Registration and host availability
//! do not prove painting. No DBusMenu, XEmbed fallback or notification suppression is provided.
//! Protocol: https://specifications.freedesktop.org/status-notifier-item/latest/
//! KDE dialect: https://github.com/KDE/kstatusnotifieritem (org.kde.StatusNotifierItem.xml)

#![deny(unsafe_code)]

use crate::desktop_bus::{
    BUS_NO_AUTO_START, BUS_NO_REPLY_EXPECTED, BusMessage, BusMessageKind, BusValue,
    DesktopBusConnection, DesktopBusError,
};
use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::task::{Context, Poll, Waker};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Undrained remote input beyond this count is refused with LimitsExceeded, since any
/// session-bus client may invoke the item.
pub const MAX_TRAY_EVENTS: usize = 64;
const ARGB_CHANNELS: usize = 4;
const ITEM_PATH: &str = "/StatusNotifierItem";
const WATCHER_PATH: &str = "/StatusNotifierWatcher";
const KDE_ITEM: &str = "org.kde.StatusNotifierItem";
const FD_ITEM: &str = "org.freedesktop.StatusNotifierItem";
const KDE_WATCHER: &str = "org.kde.StatusNotifierWatcher";
const FD_WATCHER: &str = "org.freedesktop.StatusNotifierWatcher";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const INTROSPECTABLE: &str = "org.freedesktop.DBus.Introspectable";
const PEER: &str = "org.freedesktop.DBus.Peer";
const BUS_NAME: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";
const READ_TURN: Duration = Duration::from_millis(20);
const CALL_TIMEOUT: Duration = Duration::from_secs(2);
const PROPERTY_NAMES: [&str; 16] = [
    "Category",
    "Id",
    "Title",
    "Status",
    "WindowId",
    "IconThemePath",
    "Menu",
    "ItemIsMenu",
    "IconName",
    "IconPixmap",
    "OverlayIconName",
    "OverlayIconPixmap",
    "AttentionIconName",
    "AttentionIconPixmap",
    "AttentionMovieName",
    "ToolTip",
];

/// Stable item classification from the StatusNotifierItem specification.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TrayCategory {
    ApplicationStatus,
    Communications,
    SystemServices,
    Hardware,
}

impl TrayCategory {
    fn wire(self) -> &'static str {
        match self {
            Self::ApplicationStatus => "ApplicationStatus",
            Self::Communications => "Communications",
            Self::SystemServices => "SystemServices",
            Self::Hardware => "Hardware",
        }
    }
}

/// Host presentation hint, never a visibility acknowledgement.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TrayStatus {
    Passive,
    Active,
    NeedsAttention,
}

impl TrayStatus {
    fn wire(self) -> &'static str {
        match self {
            Self::Passive => "Passive",
            Self::Active => "Active",
            Self::NeedsAttention => "NeedsAttention",
        }
    }
}

/// Owned rows of network-order ARGB32 bytes: A, R, G, B, without local conversion.
/// Positive dimensions and exact tightly packed byte length are checked once.
#[derive(Debug, Eq, PartialEq)]
pub struct TrayIconPixmap {
    width: u32,
    height: u32,
    argb: Vec<u8>,
}

impl TrayIconPixmap {
    pub fn new(width: u32, height: u32, argb: Vec<u8>) -> Result<Self, TrayError> {
        if width == 0 || height == 0 || i32::try_from(width.max(height)).is_err() {
            return Err(TrayError::InvalidSnapshot("icon dimensions"));
        }
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|pixels| pixels.checked_mul(ARGB_CHANNELS));
        if Some(argb.len()) != expected {
            return Err(TrayError::InvalidSnapshot("icon byte length"));
        }
        Ok(Self {
            width,
            height,
            argb,
        })
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn argb(&self) -> &[u8] {
        &self.argb
    }
}

/// Tooltip description passes through unchanged; hosts choose its markup
/// interpretation and rendering.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct TrayToolTip {
    pub icon_name: String,
    pub pixmaps: Vec<TrayIconPixmap>,
    pub title: String,
    pub description: String,
}

/// TraySnapshot validates and privately retains this input; category and id are fixed on a running
/// worker. window_id is a native 32-bit id (zero unspecified); Menu is always '/'.
#[derive(Debug, Eq, PartialEq)]
pub struct TrayProperties {
    pub category: TrayCategory,
    pub id: String,
    pub title: String,
    pub status: TrayStatus,
    pub window_id: u32,
    pub icon_theme_path: String,
    pub icon_name: String,
    pub icon_pixmaps: Vec<TrayIconPixmap>,
    pub overlay_icon_name: String,
    pub overlay_icon_pixmaps: Vec<TrayIconPixmap>,
    pub attention_icon_name: String,
    pub attention_icon_pixmaps: Vec<TrayIconPixmap>,
    pub attention_movie_name: String,
    pub tooltip: TrayToolTip,
}

impl TrayProperties {
    pub fn new(id: String, title: String) -> Self {
        Self {
            category: TrayCategory::ApplicationStatus,
            id,
            title,
            status: TrayStatus::Active,
            window_id: 0,
            icon_theme_path: String::new(),
            icon_name: String::new(),
            icon_pixmaps: Vec::new(),
            overlay_icon_name: String::new(),
            overlay_icon_pixmaps: Vec::new(),
            attention_icon_name: String::new(),
            attention_icon_pixmaps: Vec::new(),
            attention_movie_name: String::new(),
            tooltip: TrayToolTip::default(),
        }
    }
}

/// Immutable validated snapshot, cheaply shared with commands and completed replies.
#[derive(Debug, Eq, PartialEq)]
pub struct TraySnapshot {
    properties: TrayProperties,
}

impl TraySnapshot {
    /// Rejects an empty id and strings containing NUL, which the bus cannot carry.
    pub fn new(properties: TrayProperties) -> Result<Self, TrayError> {
        if properties.id.is_empty() {
            return Err(TrayError::InvalidSnapshot("empty id"));
        }
        let texts = [
            &properties.id,
            &properties.title,
            &properties.icon_theme_path,
            &properties.icon_name,
            &properties.overlay_icon_name,
            &properties.attention_icon_name,
            &properties.attention_movie_name,
            &properties.tooltip.icon_name,
            &properties.tooltip.title,
            &properties.tooltip.description,
        ];
        if texts.iter().any(|value| value.contains('\0')) {
            return Err(TrayError::InvalidSnapshot("string contains NUL"));
        }
        Ok(Self { properties })
    }

    pub fn properties(&self) -> &TrayProperties {
        &self.properties
    }
}

/// Auto tries KDE first and freedesktop only when KDE has no owner. No XEmbed
/// fallback is provided; explicit variants select the matching service dialect.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TrayWatcherProtocol {
    #[default]
    Auto,
    Kde,
    Freedesktop,
}

impl TrayWatcherProtocol {
    fn name(self) -> &'static str {
        match self {
            Self::Freedesktop => FD_WATCHER,
            _ => KDE_WATCHER,
        }
    }

    fn index(self) -> usize {
        if self == Self::Freedesktop { 1 } else { 0 }
    }
}

/// Historical registration observation; host availability never proves display. Indeterminate means
/// a sent registration may have succeeded unacknowledged; Unavailable retries on refresh.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TrayRegistration {
    NotAttempted,
    Unavailable {
        reason: String,
    },
    Indeterminate {
        protocol: TrayWatcherProtocol,
        owner: String,
        reason: &'static str,
        error_name: Option<String>,
    },
    Rejected {
        protocol: TrayWatcherProtocol,
        owner: String,
        error_name: String,
    },
    Registered {
        protocol: TrayWatcherProtocol,
        owner: String,
        host_available: Option<bool>,
    },
}

/// Worker observation with the bus unique name and local snapshot; owner-change signals invalidate
/// registration.
#[derive(Clone, Debug)]
pub struct TrayInfo {
    pub unique_name: String,
    pub snapshot: Arc<TraySnapshot>,
    pub registration: TrayRegistration,
}

/// Update replaces validated properties and signals changes on both interfaces; identity changes
/// reject. Info makes no native call; an accepted Close seals admission even if its future drops.
#[derive(Debug)]
pub enum TrayRequest {
    Update(Arc<TraySnapshot>),
    RefreshRegistration,
    Info,
    Close,
}

/// Completed operations never prove host painting. Closed drops the connection so the bus
/// unregisters it.
#[derive(Debug)]
pub enum TrayReply {
    Updated { info: TrayInfo },
    Registration(TrayInfo),
    Info(TrayInfo),
    Closed,
}

/// Failures keep native causes without rollback; invalid snapshots precede bus traffic.
#[derive(Debug)]
pub enum TrayError {
    InvalidSnapshot(&'static str),
    IdentityChange,
    Transport(DesktopBusError),
    Protocol(&'static str),
    Cancelled,
    ResultTaken,
    Closed(Arc<str>),
    WorkerPanicked,
    ThreadSpawn(std::io::Error),
}

impl fmt::Display for TrayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "tray error: {self:?}")
    }
}

impl std::error::Error for TrayError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Transport(error) => Some(error),
            Self::ThreadSpawn(error) => Some(error),
            _ => None,
        }
    }
}

impl From<DesktopBusError> for TrayError {
    fn from(value: DesktopBusError) -> Self {
        Self::Transport(value)
    }
}

/// Refusal after an accepted Close, shutdown or terminal failure; retains the unexecuted request.
#[derive(Debug)]
pub struct TraySubmitError {
    pub request: TrayRequest,
}

/// Axis reported by a correctly typed remote Scroll call.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TrayScrollOrientation {
    Horizontal,
    Vertical,
}

/// Remote screen coordinates are hints, not validated positions; Scroll keeps its signed delta.
/// ContextMenu asks the application to open its own menu; no menu object is exported.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TrayInput {
    Activate {
        x: i32,
        y: i32,
    },
    SecondaryActivate {
        x: i32,
        y: i32,
    },
    ContextMenu {
        x: i32,
        y: i32,
    },
    Scroll {
        delta: i32,
        orientation: TrayScrollOrientation,
    },
}

/// Once-enqueued input with local monotonic sequence.
/// sender is bus-supplied; arbitrary session clients may invoke the item.
#[derive(Debug)]
pub struct TrayEvent {
    pub sequence: u64,
    pub sender: Option<String>,
    pub input: TrayInput,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Phase {
    Queued,
    Running,
    Complete,
    Taken,
}

struct CompletionState {
    phase: Phase,
    cancelled: bool,
    result: Option<Result<TrayReply, TrayError>>,
    waker: Option<Waker>,
}

struct Completion {
    state: Mutex<CompletionState>,
}

struct Job {
    request: TrayRequest,
    completion: Arc<Completion>,
}

struct Queue {
    pending: VecDeque<Job>,
    closed: bool,
}

struct Shared {
    queue: Mutex<Queue>,
    events: Mutex<VecDeque<TrayEvent>>,
    shutdown: AtomicBool,
}

impl Drop for Shared {
    fn drop(&mut self) {
        let pending = {
            let queue = self
                .queue
                .get_mut()
                .unwrap_or_else(|error| error.into_inner());
            std::mem::take(&mut queue.pending)
        };
        let reason: Arc<str> = Arc::from("tray owner dropped before execution");
        for job in pending {
            finish(&job.completion, Err(TrayError::Closed(reason.clone())));
        }
    }
}

/// Once-owned completion future. Dropping it cancels queued ordinary work only;
/// running operations continue and accepted Close is never cancelled. Polling does no I/O.
pub struct TrayFuture {
    completion: Arc<Completion>,
    shared: Weak<Shared>,
    terminal: bool,
}

impl TrayFuture {
    /// Cancel only a still-queued nonterminal request. Running effects remain owned by the worker.
    pub fn cancel(&self) -> bool {
        if self.terminal {
            return false;
        }
        let mut state = lock(&self.completion.state);
        if state.phase != Phase::Queued {
            return false;
        }
        state.cancelled = true;
        true
    }

    pub fn shutdown_requested(&self) -> bool {
        match self.shared.upgrade() {
            Some(shared) => shared.shutdown.load(Ordering::Acquire),
            None => true,
        }
    }
}

impl Future for TrayFuture {
    type Output = Result<TrayReply, TrayError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = lock(&self.completion.state);
        if let Some(result) = state.result.take() {
            state.phase = Phase::Taken;
            state.waker = None;
            Poll::Ready(result)
        } else if state.phase == Phase::Taken {
            Poll::Ready(Err(TrayError::ResultTaken))
        } else {
            state.waker = Some(cx.waker().clone());
            Poll::Pending
        }
    }
}

impl Drop for TrayFuture {
    fn drop(&mut self) {
        lock(&self.completion.state).waker = None;
        self.cancel();
    }
}

/// Persistent driver-owning worker running factory initialization and socket operations; drop never
/// joins. Bus read turns are 20 ms, watcher replies wait two seconds; shutdown is cooperative.
pub struct TrayWorker {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl TrayWorker {
    pub fn connect_session(initial: Arc<TraySnapshot>) -> Result<Self, TrayError> {
        Self::connect_session_with_protocol(initial, TrayWatcherProtocol::Auto)
    }

    pub fn connect_session_with_protocol(
        initial: Arc<TraySnapshot>,
        protocol: TrayWatcherProtocol,
    ) -> Result<Self, TrayError> {
        Self::with_factory(initial, protocol, DesktopBusConnection::connect_session)
    }

    /// Invoke an explicit connection factory once on the dedicated worker thread.
    pub fn with_factory<F>(
        initial: Arc<TraySnapshot>,
        protocol: TrayWatcherProtocol,
        factory: F,
    ) -> Result<Self, TrayError>
    where
        F: FnOnce() -> Result<DesktopBusConnection, DesktopBusError> + Send + 'static,
    {
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue {
                pending: VecDeque::new(),
                closed: false,
            }),
            events: Mutex::new(VecDeque::new()),
            shutdown: AtomicBool::new(false),
        });
        let child = Arc::downgrade(&shared);
        let thread = thread::Builder::new()
            .name("hex-toolkit-tray".into())
            .spawn(move || {
                // A panic must still close the queue so pending futures complete.
                let outcome = catch_unwind(AssertUnwindSafe(|| {
                    run(child.clone(), initial, protocol, factory)
                }));
                let reason: Arc<str> = match outcome {
                    Ok(Ok(())) => Arc::from("tray worker closed"),
                    Ok(Err(error)) => Arc::from(error.to_string()),
                    Err(_) => Arc::from("tray worker panicked; remote effects indeterminate"),
                };
                if let Some(shared) = child.upgrade() {
                    terminate(&shared, reason);
                }
            })
            .map_err(TrayError::ThreadSpawn)?;
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    /// Admission with owned rejection. Accepted Close seals the queue immediately.
    pub fn submit(&self, request: TrayRequest) -> Result<TrayFuture, TraySubmitError> {
        let mut queue = lock(&self.shared.queue);
        if queue.closed || self.shared.shutdown.load(Ordering::Acquire) {
            return Err(TraySubmitError { request });
        }
        let terminal = matches!(request, TrayRequest::Close);
        let completion = Arc::new(Completion {
            state: Mutex::new(CompletionState {
                phase: Phase::Queued,
                cancelled: false,
                result: None,
                waker: None,
            }),
        });
        if terminal {
            queue.closed = true;
        }
        queue.pending.push_back(Job {
            request,
            completion: completion.clone(),
        });
        Ok(TrayFuture {
            completion,
            shared: Arc::downgrade(&self.shared),
            terminal,
        })
    }

    /// Drain all current events without executing user code; accepted methods are not rolled back.
    pub fn take_events(&self) -> Vec<TrayEvent> {
        lock(&self.shared.events).drain(..).collect()
    }

    /// Drain first, then dispatch on the caller thread outside queue locks. New/reentrant events
    /// wait for another drain.
    pub fn dispatch_events(&self, mut callback: impl FnMut(&TrayEvent)) {
        for event in self.take_events() {
            callback(&event);
        }
    }

    pub fn shutdown(&self) {
        self.shared.shutdown.store(true, Ordering::Release);
    }

    /// Join only a thread already known to have finished; never wait for native work.
    pub fn try_join(&mut self) -> bool {
        if self.thread.is_none() {
            return true;
        }
        if !self
            .thread
            .as_ref()
            .is_some_and(|thread| thread.is_finished())
        {
            return false;
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        true
    }
}

impl Drop for TrayWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct Service {
    connection: DesktopBusConnection,
    snapshot: Arc<TraySnapshot>,
    protocol: TrayWatcherProtocol,
    registration: TrayRegistration,
    event_sequence: u64,
    watcher_generations: [u64; 2],
    host_observed_during_query: bool,
}

impl Service {
    fn info(&self) -> TrayInfo {
        TrayInfo {
            unique_name: self.connection.unique_name().into(),
            snapshot: self.snapshot.clone(),
            registration: self.registration.clone(),
        }
    }

    fn exchange(
        &mut self,
        shared: &Shared,
        destination: &str,
        path: &str,
        interface: &str,
        member: &str,
        body: Vec<BusValue>,
    ) -> Result<BusMessage, TrayError> {
        let serial = self.connection.send(BusMessage {
            kind: BusMessageKind::MethodCall,
            flags: BUS_NO_AUTO_START,
            serial: 0,
            reply_serial: None,
            path: Some(path.into()),
            interface: Some(interface.into()),
            member: Some(member.into()),
            destination: Some(destination.into()),
            sender: None,
            error_name: None,
            body,
        })?;
        let start = Instant::now();
        for message in self.connection.take_pending() {
            self.message(message, shared)?;
        }
        loop {
            let remaining = CALL_TIMEOUT
                .checked_sub(start.elapsed())
                .filter(|time| !time.is_zero())
                .ok_or(TrayError::Transport(DesktopBusError::Timeout {
                    serial: Some(serial),
                    effect_indeterminate: true,
                }))?;
            let Some(message) = self.connection.receive(remaining.min(READ_TURN))? else {
                continue;
            };
            let matching = matches!(
                message.kind,
                BusMessageKind::MethodReturn | BusMessageKind::Error
            ) && message.reply_serial == Some(serial)
                && message.destination.as_deref() == Some(self.connection.unique_name())
                && (message.sender.as_deref() == Some(destination)
                    || (message.kind == BusMessageKind::Error
                        && message.sender.as_deref() == Some(BUS_NAME)));
            if matching {
                return Ok(message);
            }
            // Hosts can query the item synchronously before returning registration:
            // reply now, never invoke caller callbacks here.
            self.message(message, shared)?;
        }
    }

    fn owner(&mut self, name: &str, shared: &Shared) -> Result<Option<String>, TrayError> {
        let reply = self.exchange(
            shared,
            BUS_NAME,
            BUS_PATH,
            BUS_NAME,
            "GetNameOwner",
            vec![BusValue::String(name.into())],
        )?;
        if reply.kind == BusMessageKind::Error {
            if reply.error_name.as_deref() == Some("org.freedesktop.DBus.Error.NameHasNoOwner") {
                return Ok(None);
            }
            return Err(TrayError::Protocol("GetNameOwner rejected"));
        }
        match reply.body.as_slice() {
            [BusValue::String(owner)] if owner.starts_with(':') => Ok(Some(owner.clone())),
            _ => Err(TrayError::Protocol("GetNameOwner reply")),
        }
    }

    fn refresh(&mut self, shared: &Shared) -> Result<(), TrayError> {
        self.registration = TrayRegistration::NotAttempted;
        let choices: &[TrayWatcherProtocol] = match self.protocol {
            TrayWatcherProtocol::Auto => {
                &[TrayWatcherProtocol::Kde, TrayWatcherProtocol::Freedesktop]
            }
            TrayWatcherProtocol::Kde => &[TrayWatcherProtocol::Kde],
            TrayWatcherProtocol::Freedesktop => &[TrayWatcherProtocol::Freedesktop],
        };
        let mut selected = None;
        for &protocol in choices {
            if let Some(owner) = self.owner(protocol.name(), shared)? {
                selected = Some((protocol, owner, self.watcher_generations[protocol.index()]));
                break;
            }
        }
        let Some((protocol, owner, generation)) = selected else {
            self.registration = TrayRegistration::Unavailable {
                reason: "no selected watcher owner; explicit retry required".into(),
            };
            return Ok(());
        };
        let unique = self.connection.unique_name().to_string();
        let reply = match self.exchange(
            shared,
            &owner,
            WATCHER_PATH,
            protocol.name(),
            "RegisterStatusNotifierItem",
            vec![BusValue::String(unique)],
        ) {
            Ok(reply) => reply,
            Err(TrayError::Transport(DesktopBusError::Timeout { .. })) => {
                self.registration = if self.watcher_generations[protocol.index()] != generation {
                    TrayRegistration::Unavailable {
                        reason: "watcher lifetime changed during registration; retry required"
                            .into(),
                    }
                } else {
                    TrayRegistration::Indeterminate {
                        protocol,
                        owner,
                        reason: "registration reply timed out; remote acceptance is unknown",
                        error_name: None,
                    }
                };
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        if self.watcher_generations[protocol.index()] != generation {
            self.registration = TrayRegistration::Unavailable {
                reason: "watcher lifetime changed during registration; retry required".into(),
            };
            return Ok(());
        }
        if reply.kind == BusMessageKind::Error {
            let error_name = reply
                .error_name
                .unwrap_or_else(|| "org.freedesktop.DBus.Error.Failed".into());
            self.registration = if reply.sender.as_deref() == Some(BUS_NAME) {
                TrayRegistration::Indeterminate {
                    protocol,
                    owner,
                    reason: "daemon error does not prove watcher refusal",
                    error_name: Some(error_name),
                }
            } else {
                TrayRegistration::Rejected {
                    protocol,
                    owner,
                    error_name,
                }
            };
            return Ok(());
        }
        if reply.kind != BusMessageKind::MethodReturn || !reply.body.is_empty() {
            self.registration = TrayRegistration::Indeterminate {
                protocol,
                owner,
                reason: "malformed registration reply; acceptance is unknown",
                error_name: None,
            };
            return Err(TrayError::Protocol("registration reply"));
        }
        self.registration = TrayRegistration::Registered {
            protocol,
            owner: owner.clone(),
            host_available: None,
        };
        self.host_observed_during_query = false;
        let host_reply = self.exchange(
            shared,
            &owner,
            WATCHER_PATH,
            PROPERTIES,
            "Get",
            vec![
                BusValue::String(protocol.name().into()),
                BusValue::String("IsStatusNotifierHostRegistered".into()),
            ],
        );
        let host_available = match host_reply {
            Ok(reply) if reply.kind == BusMessageKind::MethodReturn => {
                match reply.body.as_slice() {
                    [BusValue::Variant(value)] => match value.as_ref() {
                        BusValue::Bool(value) => Some(*value),
                        _ => None,
                    },
                    _ => None,
                }
            }
            Ok(_) | Err(TrayError::Transport(DesktopBusError::Timeout { .. })) => None,
            Err(error) => return Err(error),
        };
        let current_owner = self.owner(protocol.name(), shared)?;
        if current_owner.as_deref() != Some(owner.as_str())
            || self.watcher_generations[protocol.index()] != generation
        {
            self.registration = TrayRegistration::Unavailable {
                reason: "watcher lifetime changed during registration; retry required".into(),
            };
        } else {
            let host_available = if self.host_observed_during_query {
                let signalled = match &self.registration {
                    TrayRegistration::Registered { host_available, .. } => *host_available,
                    _ => None,
                };
                // A query and a conflicting signal do not establish the order of the underlying
                // host state changes.
                match (host_available, signalled) {
                    (None, signalled) => signalled,
                    (Some(queried), Some(signalled)) if queried == signalled => Some(signalled),
                    _ => None,
                }
            } else {
                host_available
            };
            self.registration = TrayRegistration::Registered {
                protocol,
                owner,
                host_available,
            };
        }
        Ok(())
    }

    fn update(&mut self, snapshot: Arc<TraySnapshot>) -> Result<TrayReply, TrayError> {
        let before = &self.snapshot.properties;
        let after = &snapshot.properties;
        if before.id != after.id || before.category != after.category {
            return Err(TrayError::IdentityChange);
        }
        if before == after {
            return Ok(TrayReply::Updated { info: self.info() });
        }
        let changed: Vec<&str> = PROPERTY_NAMES
            .into_iter()
            .filter(|name| property_changed(name, before, after))
            .collect();
        let title = before.title != after.title;
        let icon = before.icon_name != after.icon_name
            || before.icon_pixmaps != after.icon_pixmaps
            || before.icon_theme_path != after.icon_theme_path;
        let attention = before.attention_icon_name != after.attention_icon_name
            || before.attention_icon_pixmaps != after.attention_icon_pixmaps
            || before.attention_movie_name != after.attention_movie_name;
        let overlay = before.overlay_icon_name != after.overlay_icon_name
            || before.overlay_icon_pixmaps != after.overlay_icon_pixmaps;
        let tooltip = before.tooltip != after.tooltip;
        let status = before.status != after.status;
        let kde_changes = changed_values(KDE_ITEM, &changed, after);
        let fd_changes = changed_values(FD_ITEM, &changed, after);
        self.snapshot = snapshot;
        for interface in [KDE_ITEM, FD_ITEM] {
            for (enabled, signal) in [
                (title, "NewTitle"),
                (icon, "NewIcon"),
                (attention, "NewAttentionIcon"),
                (overlay, "NewOverlayIcon"),
                (tooltip, "NewToolTip"),
            ] {
                if enabled {
                    self.connection
                        .signal(ITEM_PATH, interface, signal, Vec::new())?;
                }
            }
            if status {
                self.connection.signal(
                    ITEM_PATH,
                    interface,
                    "NewStatus",
                    vec![BusValue::String(
                        self.snapshot.properties.status.wire().into(),
                    )],
                )?;
            }
        }
        for (interface, values) in [(KDE_ITEM, kde_changes), (FD_ITEM, fd_changes)] {
            self.connection.signal(
                ITEM_PATH,
                PROPERTIES,
                "PropertiesChanged",
                vec![
                    BusValue::String(interface.into()),
                    values,
                    BusValue::Array {
                        element_signature: "s".into(),
                        values: Vec::new(),
                    },
                ],
            )?;
        }
        Ok(TrayReply::Updated { info: self.info() })
    }

    fn message(&mut self, message: BusMessage, shared: &Shared) -> Result<(), TrayError> {
        if message.kind == BusMessageKind::Signal {
            self.observe_signal(&message);
            return Ok(());
        }
        if message.kind != BusMessageKind::MethodCall {
            return Ok(());
        }
        let result = self.method(&message, shared);
        if message.flags & BUS_NO_REPLY_EXPECTED != 0 {
            return Ok(());
        }
        match result {
            Ok(body) => {
                self.connection.reply(&message, body)?;
            }
            Err(MethodError { name, description }) => {
                self.connection.reply_error(
                    &message,
                    name,
                    vec![BusValue::String(description.into())],
                )?;
            }
        }
        Ok(())
    }

    fn method(
        &mut self,
        message: &BusMessage,
        shared: &Shared,
    ) -> Result<Vec<BusValue>, MethodError> {
        if message.path.as_deref() != Some(ITEM_PATH) {
            return Err(MethodError::object());
        }
        let member = message.member.as_deref().ok_or_else(MethodError::unknown)?;
        let interface = message.interface.as_deref().unwrap_or(match member {
            "Introspect" => INTROSPECTABLE,
            "Ping" => PEER,
            "Get" | "GetAll" | "Set" => PROPERTIES,
            "Activate" | "SecondaryActivate" | "ContextMenu" | "Scroll" => KDE_ITEM,
            _ => "",
        });
        let body = message.body.as_slice();
        match (interface, member) {
            (INTROSPECTABLE, "Introspect") => {
                if !body.is_empty() {
                    return Err(MethodError::arguments());
                }
                Ok(vec![BusValue::String(introspection())])
            }
            (PEER, "Ping") => {
                if !body.is_empty() {
                    return Err(MethodError::arguments());
                }
                Ok(Vec::new())
            }
            (PROPERTIES, "Get") => {
                let [BusValue::String(item_interface), BusValue::String(property)] = body else {
                    return Err(MethodError::arguments());
                };
                check_item_interface(item_interface)?;
                if !PROPERTY_NAMES.contains(&property.as_str()) {
                    return Err(MethodError {
                        name: "org.freedesktop.DBus.Error.UnknownProperty",
                        description: "unknown item property",
                    });
                }
                Ok(vec![BusValue::Variant(Box::new(property_value(
                    item_interface,
                    property,
                    &self.snapshot.properties,
                )))])
            }
            (PROPERTIES, "GetAll") => {
                let [BusValue::String(item_interface)] = body else {
                    return Err(MethodError::arguments());
                };
                check_item_interface(item_interface)?;
                Ok(vec![changed_values(
                    item_interface,
                    &PROPERTY_NAMES,
                    &self.snapshot.properties,
                )])
            }
            (PROPERTIES, "Set") => {
                let [
                    BusValue::String(item_interface),
                    BusValue::String(property),
                    BusValue::Variant(_),
                ] = body
                else {
                    return Err(MethodError::arguments());
                };
                check_item_interface(item_interface)?;
                if !PROPERTY_NAMES.contains(&property.as_str()) {
                    return Err(MethodError {
                        name: "org.freedesktop.DBus.Error.UnknownProperty",
                        description: "unknown item property",
                    });
                }
                Err(MethodError {
                    name: "org.freedesktop.DBus.Error.PropertyReadOnly",
                    description: "item properties are read-only",
                })
            }
            (KDE_ITEM | FD_ITEM, "Activate" | "SecondaryActivate" | "ContextMenu" | "Scroll") => {
                let input = match member {
                    "Scroll" => {
                        let [BusValue::I32(delta), BusValue::String(orientation)] = body else {
                            return Err(MethodError::arguments());
                        };
                        let orientation = match orientation.as_str() {
                            "horizontal" => TrayScrollOrientation::Horizontal,
                            "vertical" => TrayScrollOrientation::Vertical,
                            _ => return Err(MethodError::arguments()),
                        };
                        TrayInput::Scroll {
                            delta: *delta,
                            orientation,
                        }
                    }
                    _ => {
                        let [BusValue::I32(x), BusValue::I32(y)] = body else {
                            return Err(MethodError::arguments());
                        };
                        match member {
                            "Activate" => TrayInput::Activate { x: *x, y: *y },
                            "SecondaryActivate" => TrayInput::SecondaryActivate { x: *x, y: *y },
                            _ => TrayInput::ContextMenu { x: *x, y: *y },
                        }
                    }
                };
                let mut events = lock(&shared.events);
                if events.len() >= MAX_TRAY_EVENTS {
                    return Err(MethodError::limits());
                }
                self.event_sequence += 1;
                events.push_back(TrayEvent {
                    sequence: self.event_sequence,
                    sender: message.sender.clone(),
                    input,
                });
                Ok(Vec::new())
            }
            _ => Err(MethodError::unknown()),
        }
    }

    fn observe_signal(&mut self, message: &BusMessage) {
        if message.sender.as_deref() == Some(BUS_NAME)
            && message.path.as_deref() == Some(BUS_PATH)
            && message.interface.as_deref() == Some(BUS_NAME)
            && message.member.as_deref() == Some("NameOwnerChanged")
        {
            if let [
                BusValue::String(name),
                BusValue::String(_old),
                BusValue::String(new),
            ] = message.body.as_slice()
            {
                let index = match name.as_str() {
                    KDE_WATCHER => Some(TrayWatcherProtocol::Kde.index()),
                    FD_WATCHER => Some(TrayWatcherProtocol::Freedesktop.index()),
                    _ => None,
                };
                if let Some(index) = index {
                    self.watcher_generations[index] =
                        self.watcher_generations[index].wrapping_add(1);
                }
                let selected = match &self.registration {
                    TrayRegistration::Registered {
                        protocol, owner, ..
                    }
                    | TrayRegistration::Rejected {
                        protocol, owner, ..
                    }
                    | TrayRegistration::Indeterminate {
                        protocol, owner, ..
                    } => Some((*protocol, owner.as_str())),
                    _ => None,
                };
                if let Some((protocol, owner)) = selected {
                    if name == protocol.name() && new != owner {
                        self.registration = TrayRegistration::Unavailable {
                            reason: "watcher owner changed; explicit retry required".into(),
                        };
                    }
                }
            }
            return;
        }
        let TrayRegistration::Registered {
            protocol,
            owner,
            host_available,
        } = &mut self.registration
        else {
            return;
        };
        if message.sender.as_deref() != Some(owner.as_str())
            || message.path.as_deref() != Some(WATCHER_PATH)
        {
            return;
        }
        if message.interface.as_deref() == Some(protocol.name()) && message.body.is_empty() {
            match message.member.as_deref() {
                Some("StatusNotifierHostRegistered") => {
                    *host_available = Some(true);
                    self.host_observed_during_query = true;
                }
                Some("StatusNotifierHostUnregistered") => {
                    *host_available = Some(false);
                    self.host_observed_during_query = true;
                }
                _ => {}
            }
        }
        if message.interface.as_deref() == Some(PROPERTIES)
            && message.member.as_deref() == Some("PropertiesChanged")
        {
            if let [
                BusValue::String(interface),
                BusValue::Array {
                    element_signature,
                    values,
                },
                BusValue::Array {
                    element_signature: invalid_signature,
                    values: invalidated,
                },
            ] = message.body.as_slice()
            {
                if interface != protocol.name()
                    || element_signature != "{sv}"
                    || invalid_signature != "s"
                {
                    return;
                }
                for value in values {
                    if let BusValue::DictEntry(key, value) = value {
                        if matches!(key.as_ref(), BusValue::String(key) if key == "IsStatusNotifierHostRegistered")
                        {
                            self.host_observed_during_query = true;
                            *host_available = match value.as_ref() {
                                BusValue::Variant(value) => match value.as_ref() {
                                    BusValue::Bool(value) => Some(*value),
                                    _ => None,
                                },
                                _ => None,
                            };
                        }
                    }
                }
                if invalidated.iter().any(|value| matches!(value, BusValue::String(name) if name == "IsStatusNotifierHostRegistered")) {
                    *host_available = None;
                    self.host_observed_during_query = true;
                }
            }
        }
    }
}

fn run<F>(
    weak: Weak<Shared>,
    snapshot: Arc<TraySnapshot>,
    protocol: TrayWatcherProtocol,
    factory: F,
) -> Result<(), TrayError>
where
    F: FnOnce() -> Result<DesktopBusConnection, DesktopBusError>,
{
    let connection = factory()?;
    let mut service = Service {
        connection,
        snapshot,
        protocol,
        registration: TrayRegistration::NotAttempted,
        event_sequence: 0,
        watcher_generations: [0; 2],
        host_observed_during_query: false,
    };
    for name in [KDE_WATCHER, FD_WATCHER] {
        service.connection.add_match(&format!("type='signal',sender='org.freedesktop.DBus',interface='org.freedesktop.DBus',member='NameOwnerChanged',arg0='{name}'"))?;
        service.connection.add_match(&format!(
            "type='signal',sender='{name}',path='{WATCHER_PATH}'"
        ))?;
    }
    {
        let Some(shared) = weak.upgrade() else {
            return Ok(());
        };
        if shared.shutdown.load(Ordering::Acquire) {
            return Ok(());
        }
        service.refresh(&shared)?;
    }
    loop {
        let Some(shared) = weak.upgrade() else {
            return Ok(());
        };
        if shared.shutdown.load(Ordering::Acquire) {
            return Ok(());
        }
        // Pending calls accumulated during watcher round trips are handled before the next command.
        for message in service.connection.take_pending() {
            service.message(message, &shared)?;
        }
        let job = { lock(&shared.queue).pending.pop_front() };
        if let Some(job) = job {
            let running = RunningCompletion {
                completion: job.completion.clone(),
            };
            let cancelled = {
                let mut state = lock(&job.completion.state);
                let cancelled = state.cancelled && !matches!(job.request, TrayRequest::Close);
                if state.phase != Phase::Taken {
                    state.phase = Phase::Running;
                }
                cancelled
            };
            let is_close = matches!(job.request, TrayRequest::Close);
            let result = if cancelled {
                Err(TrayError::Cancelled)
            } else {
                match job.request {
                    TrayRequest::Update(snapshot) => service.update(snapshot),
                    TrayRequest::RefreshRegistration => service
                        .refresh(&shared)
                        .map(|()| TrayReply::Registration(service.info())),
                    TrayRequest::Info => Ok(TrayReply::Info(service.info())),
                    TrayRequest::Close => Ok(TrayReply::Closed),
                }
            };
            let fatal = matches!(&result, Err(TrayError::Transport(_)));
            let reason = if fatal {
                result
                    .as_ref()
                    .err()
                    .map(|error| Arc::<str>::from(error.to_string()))
            } else {
                None
            };
            // Close completion follows actual local disconnect, not only request acceptance.
            if is_close {
                drop(service);
                finish(&job.completion, result);
                return Ok(());
            }
            finish(&job.completion, result);
            drop(running);
            if let Some(reason) = reason {
                terminate(&shared, reason);
                return Ok(());
            }
        }
        if let Some(message) = service.connection.receive(READ_TURN)? {
            service.message(message, &shared)?;
        }
        drop(shared);
    }
}

struct MethodError {
    name: &'static str,
    description: &'static str,
}

impl MethodError {
    fn arguments() -> Self {
        Self {
            name: "org.freedesktop.DBus.Error.InvalidArgs",
            description: "invalid method arguments",
        }
    }

    fn unknown() -> Self {
        Self {
            name: "org.freedesktop.DBus.Error.UnknownMethod",
            description: "unsupported interface or method",
        }
    }

    fn object() -> Self {
        Self {
            name: "org.freedesktop.DBus.Error.UnknownObject",
            description: "unknown item object",
        }
    }

    fn limits() -> Self {
        Self {
            name: "org.freedesktop.DBus.Error.LimitsExceeded",
            description: "undrained item input queue is full",
        }
    }
}

fn check_item_interface(interface: &str) -> Result<(), MethodError> {
    if interface == KDE_ITEM || interface == FD_ITEM {
        Ok(())
    } else {
        Err(MethodError {
            name: "org.freedesktop.DBus.Error.UnknownInterface",
            description: "unknown item interface",
        })
    }
}

fn pixmaps_value(pixmaps: &[TrayIconPixmap]) -> BusValue {
    let values = pixmaps
        .iter()
        .map(|pixmap| {
            BusValue::Struct(vec![
                BusValue::I32(pixmap.width as i32),
                BusValue::I32(pixmap.height as i32),
                BusValue::ByteArray(pixmap.argb.clone()),
            ])
        })
        .collect();
    BusValue::Array {
        element_signature: "(iiay)".into(),
        values,
    }
}

/// Serializes one of PROPERTY_NAMES.
fn property_value(interface: &str, name: &str, p: &TrayProperties) -> BusValue {
    match name {
        "Category" => BusValue::String(p.category.wire().into()),
        "Id" => BusValue::String(p.id.clone()),
        "Title" => BusValue::String(p.title.clone()),
        "Status" => BusValue::String(p.status.wire().into()),
        // KDE declares i whereas the freedesktop draft declares u; preserve all native ID bits.
        "WindowId" if interface == KDE_ITEM => BusValue::I32(p.window_id as i32),
        "WindowId" => BusValue::U32(p.window_id),
        "IconThemePath" => BusValue::String(p.icon_theme_path.clone()),
        "Menu" => BusValue::ObjectPath("/".into()),
        "ItemIsMenu" => BusValue::Bool(false),
        "IconName" => BusValue::String(p.icon_name.clone()),
        "IconPixmap" => pixmaps_value(&p.icon_pixmaps),
        "OverlayIconName" => BusValue::String(p.overlay_icon_name.clone()),
        "OverlayIconPixmap" => pixmaps_value(&p.overlay_icon_pixmaps),
        "AttentionIconName" => BusValue::String(p.attention_icon_name.clone()),
        "AttentionIconPixmap" => pixmaps_value(&p.attention_icon_pixmaps),
        "AttentionMovieName" => BusValue::String(p.attention_movie_name.clone()),
        "ToolTip" => BusValue::Struct(vec![
            BusValue::String(p.tooltip.icon_name.clone()),
            pixmaps_value(&p.tooltip.pixmaps),
            BusValue::String(p.tooltip.title.clone()),
            BusValue::String(p.tooltip.description.clone()),
        ]),
        _ => unreachable!("unlisted item property {name}"),
    }
}

fn changed_values(interface: &str, names: &[&str], p: &TrayProperties) -> BusValue {
    let values = names
        .iter()
        .map(|&name| {
            BusValue::DictEntry(
                Box::new(BusValue::String(name.into())),
                Box::new(BusValue::Variant(Box::new(property_value(
                    interface, name, p,
                )))),
            )
        })
        .collect();
    BusValue::Array {
        element_signature: "{sv}".into(),
        values,
    }
}

fn property_changed(name: &str, a: &TrayProperties, b: &TrayProperties) -> bool {
    match name {
        "Category" => a.category != b.category,
        "Id" => a.id != b.id,
        "Title" => a.title != b.title,
        "Status" => a.status != b.status,
        "WindowId" => a.window_id != b.window_id,
        "IconThemePath" => a.icon_theme_path != b.icon_theme_path,
        "IconName" => a.icon_name != b.icon_name,
        "IconPixmap" => a.icon_pixmaps != b.icon_pixmaps,
        "OverlayIconName" => a.overlay_icon_name != b.overlay_icon_name,
        "OverlayIconPixmap" => a.overlay_icon_pixmaps != b.overlay_icon_pixmaps,
        "AttentionIconName" => a.attention_icon_name != b.attention_icon_name,
        "AttentionIconPixmap" => a.attention_icon_pixmaps != b.attention_icon_pixmaps,
        "AttentionMovieName" => a.attention_movie_name != b.attention_movie_name,
        "ToolTip" => a.tooltip != b.tooltip,
        _ => false,
    }
}

fn introspection() -> String {
    let mut xml = String::from("<node>");
    for interface in [KDE_ITEM, FD_ITEM] {
        xml.push_str(&format!("<interface name=\"{interface}\">"));
        for name in PROPERTY_NAMES {
            let signature = match name {
                "WindowId" if interface == KDE_ITEM => "i",
                "WindowId" => "u",
                "Menu" => "o",
                "ItemIsMenu" => "b",
                "IconPixmap" | "AttentionIconPixmap" | "OverlayIconPixmap" => "a(iiay)",
                "ToolTip" => "(sa(iiay)ss)",
                _ => "s",
            };
            xml.push_str(&format!(
                "<property name=\"{name}\" type=\"{signature}\" access=\"read\"/>"
            ));
        }
        for method in ["Activate", "SecondaryActivate", "ContextMenu"] {
            xml.push_str(&format!("<method name=\"{method}\"><arg name=\"x\" type=\"i\" direction=\"in\"/><arg name=\"y\" type=\"i\" direction=\"in\"/></method>"));
        }
        xml.push_str("<method name=\"Scroll\"><arg name=\"delta\" type=\"i\" direction=\"in\"/><arg name=\"orientation\" type=\"s\" direction=\"in\"/></method>");
        for signal in [
            "NewTitle",
            "NewIcon",
            "NewAttentionIcon",
            "NewOverlayIcon",
            "NewToolTip",
        ] {
            xml.push_str(&format!("<signal name=\"{signal}\"/>"));
        }
        xml.push_str(
            "<signal name=\"NewStatus\"><arg name=\"status\" type=\"s\"/></signal></interface>",
        );
    }
    xml.push_str("<interface name=\"org.freedesktop.DBus.Properties\"><method name=\"Get\"><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"v\" direction=\"out\"/></method><method name=\"GetAll\"><arg type=\"s\" direction=\"in\"/><arg type=\"a{sv}\" direction=\"out\"/></method><method name=\"Set\"><arg type=\"s\" direction=\"in\"/><arg type=\"s\" direction=\"in\"/><arg type=\"v\" direction=\"in\"/></method><signal name=\"PropertiesChanged\"><arg type=\"s\"/><arg type=\"a{sv}\"/><arg type=\"as\"/></signal></interface>");
    xml.push_str("<interface name=\"org.freedesktop.DBus.Introspectable\"><method name=\"Introspect\"><arg type=\"s\" direction=\"out\"/></method></interface><interface name=\"org.freedesktop.DBus.Peer\"><method name=\"Ping\"/></interface></node>");
    xml
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

fn finish(completion: &Completion, result: Result<TrayReply, TrayError>) {
    let waker = {
        let mut state = lock(&completion.state);
        if matches!(state.phase, Phase::Complete | Phase::Taken) {
            return;
        }
        state.phase = Phase::Complete;
        state.result = Some(result);
        state.waker.take()
    };
    if let Some(waker) = waker {
        waker.wake();
    }
}

struct RunningCompletion {
    completion: Arc<Completion>,
}

impl Drop for RunningCompletion {
    fn drop(&mut self) {
        finish(&self.completion, Err(TrayError::WorkerPanicked));
    }
}

fn terminate(shared: &Shared, reason: Arc<str>) {
    shared.shutdown.store(true, Ordering::Release);
    let pending = {
        let mut queue = lock(&shared.queue);
        queue.closed = true;
        std::mem::take(&mut queue.pending)
    };
    for job in pending {
        finish(&job.completion, Err(TrayError::Closed(reason.clone())));
    }
}
