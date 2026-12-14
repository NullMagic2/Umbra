//! Module: hex_toolkit.uri_launcher
//! Purpose: Own GTK URI launching: GIO default handlers, desktop files and the OpenURI portal.
//! Created: 2026-11-06
//! Architecture: show_uri resolves the default application like GIO (scheme handler, then the
//! file content type from shared-mime-info globs/magic, mimeapps.list defaults and desktop-file
//! associations) and spawns its expanded Exec line or D-Bus activates it. Sandboxed callers fall
//! back to an OpenURI portal worker on the shared desktop-bus transport. DesktopAppRegistry
//! exposes the same desktop-file index to application choosers.
//! Protocol: xdg-desktop-portal 1.18.4 OpenURI/Request XML, freedesktop Desktop Entry, MIME Apps
//! and shared-mime-info specifications; LGPL-2.0-or-later GLib gdesktopappinfo.c behavior.

use crate::desktop_bus::{
    BusMessage, BusMessageKind, BusValue, DesktopBusConnection, DesktopBusError,
};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt::{self, Write};
use std::future::Future;
use std::io::Read;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

pub const DEFAULT_URI_RESPONSE_TIMEOUT: Duration = Duration::from_secs(300);
const RECEIVE_SLICE: Duration = Duration::from_millis(100);
const PORTAL_NAME: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const OPEN_INTERFACE: &str = "org.freedesktop.portal.OpenURI";
const REQUEST_INTERFACE: &str = "org.freedesktop.portal.Request";
const REQUEST_PATH_PREFIX: &str = "/org/freedesktop/portal/desktop/request/";
const BUS_NAME: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";
const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";
const ASK_VERSION: u32 = 3;
const ACTIVATION_TOKEN_VERSION: u32 = 4;
const SERVICE_STARTED: u32 = 1;
const SERVICE_ALREADY_RUNNING: u32 = 2;
const RESPONSE_SUCCESS: u32 = 0;
const RESPONSE_CANCELLED: u32 = 1;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UriParent(String);

impl UriParent {
    pub fn x11(window: &crate::gdk_window::GdkWindow) -> Result<Self, UriLaunchError> {
        if window.is_destroyed() || window.get_display().is_closed() {
            return Err(UriLaunchError::StaleParent);
        }
        Ok(Self(format!("x11:{:x}", window.native_window().id())))
    }

    /// The caller owns an already exported Wayland handle for the interaction's
    /// lifetime. This does not export a surface or authenticate an arbitrary handle.
    pub fn exported_wayland(handle: &str) -> Result<Self, UriLaunchError> {
        if handle.is_empty() || handle.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err(UriLaunchError::InvalidParent);
        }
        Ok(Self(format!("wayland:{handle}")))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    // gtk_window_export_handle on an unrealized X11 window: its xid reads as 0.
    fn unrealized_x11() -> Self {
        Self("x11:0".to_owned())
    }
}

#[derive(Clone, Debug)]
pub struct UriLaunchRequest {
    uri: String,
    parent: UriParent,
    ask: bool,
    activation_token: Option<String>,
    timeout: Duration,
    await_response: bool,
}

impl UriLaunchRequest {
    pub fn new(uri: &str) -> Result<Self, UriLaunchError> {
        let Some((scheme, _)) = uri.split_once(':') else {
            return Err(UriLaunchError::InvalidUri);
        };
        if uri.chars().any(|c| c.is_control() || c.is_whitespace())
            || !scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            || !scheme
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'-' | b'.'))
        {
            return Err(UriLaunchError::InvalidUri);
        }
        if scheme.eq_ignore_ascii_case("file") {
            return Err(UriLaunchError::UnsupportedFileUri);
        }
        Ok(Self {
            uri: uri.to_owned(),
            parent: UriParent::default(),
            ask: false,
            activation_token: None,
            timeout: DEFAULT_URI_RESPONSE_TIMEOUT,
            await_response: true,
        })
    }

    // The default-handler path hands GLib's portal any URI string; the portal judges it.
    fn forwarded(uri: &str) -> Result<Self, UriLaunchError> {
        if uri.contains('\0') {
            return Err(UriLaunchError::InvalidUri);
        }
        let scheme = uri.split_once(':').map_or("", |(scheme, _)| scheme);
        if scheme.eq_ignore_ascii_case("file") {
            return Err(UriLaunchError::UnsupportedFileUri);
        }
        Ok(Self {
            uri: uri.to_owned(),
            parent: UriParent::default(),
            ask: false,
            activation_token: None,
            timeout: DEFAULT_URI_RESPONSE_TIMEOUT,
            await_response: true,
        })
    }

    pub fn uri(&self) -> &str {
        &self.uri
    }

    pub fn parent(&self) -> &UriParent {
        &self.parent
    }

    pub fn with_parent(mut self, parent: UriParent) -> Self {
        self.parent = parent;
        self
    }

    pub fn with_ask(mut self, ask: bool) -> Self {
        self.ask = ask;
        self
    }

    pub fn with_activation_token(mut self, token: Option<&str>) -> Result<Self, UriLaunchError> {
        if token.is_some_and(|token| token.is_empty() || token.chars().any(char::is_control)) {
            return Err(UriLaunchError::InvalidActivationToken);
        }
        self.activation_token = token.map(str::to_owned);
        Ok(self)
    }

    /// Bounds the Response wait after the OpenURI request is sent; connection, discovery
    /// and Close keep the transport's deadlines. Cancellation does not undo effects.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// False resolves Success once OpenURI returns its request handle, as GLib's synchronous
    /// portal call does, without waiting for the Response signal.
    pub fn with_response_wait(mut self, await_response: bool) -> Self {
        self.await_response = await_response;
        self
    }

    /// Starts the worker immediately; polling only observes its outcome.
    pub fn launch(self) -> Result<UriLaunchFuture, UriLaunchError> {
        let completion = Arc::new(Mutex::new(Completion::default()));
        let cancelled = Arc::new(AtomicBool::new(false));
        let output = completion.clone();
        let cancellation = cancelled.clone();
        std::thread::Builder::new()
            .name("hex-uri-launch".to_owned())
            .spawn(move || {
                // A panic must still resolve the future instead of leaving it pending forever.
                let run = AssertUnwindSafe(|| launch(&self, &cancellation));
                let result =
                    std::panic::catch_unwind(run).unwrap_or(Err(UriLaunchError::WorkerPanicked));
                let waker = {
                    let mut state = lock(&output);
                    state.result = Some(result);
                    state.waker.take()
                };
                if let Some(waker) = waker {
                    waker.wake();
                }
            })
            .map_err(UriLaunchError::Io)?;
        Ok(UriLaunchFuture {
            completion,
            cancelled,
        })
    }
}

#[derive(Debug)]
pub enum UriLaunchError {
    InvalidUri,
    UnsupportedFileUri,
    InvalidParent,
    StaleParent,
    InvalidActivationToken,
    UnsupportedScreen,
    UnsupportedTimestamp,
    Cancelled,
    TimedOut,
    PortalOwnerChanged,
    UnsupportedPortalVersion(u32),
    Protocol(&'static str),
    Bus(DesktopBusError),
    Io(std::io::Error),
    WorkerPanicked,
    NoDefaultHandler,
    InvalidDesktopEntry(std::path::PathBuf),
    InvalidCommand,
    Display(crate::gdk_desktop::GdkDesktopError),
}

impl fmt::Display for UriLaunchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "URI launch: {self:?}")
    }
}

impl std::error::Error for UriLaunchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Bus(error) => Some(error),
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<DesktopBusError> for UriLaunchError {
    fn from(error: DesktopBusError) -> Self {
        Self::Bus(error)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UriLaunchResponse {
    Success,
    UserCancelled,
    Other(u32),
}

#[derive(Default)]
struct Completion {
    result: Option<Result<UriLaunchResponse, UriLaunchError>>,
    waker: Option<Waker>,
}

fn lock(completion: &Mutex<Completion>) -> MutexGuard<'_, Completion> {
    completion.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Success needs the matching Response from the portal owner. Cancel and Drop request
/// closure; the boolean reports only the first change. Abandoning does not prove no effects.
pub struct UriLaunchFuture {
    completion: Arc<Mutex<Completion>>,
    cancelled: Arc<AtomicBool>,
}

impl UriLaunchFuture {
    /// An already finished launch, as returned by a local default-application launch.
    pub fn ready(result: Result<UriLaunchResponse, UriLaunchError>) -> Self {
        let completion = Completion {
            result: Some(result),
            waker: None,
        };
        Self {
            completion: Arc::new(Mutex::new(completion)),
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn cancel(&self) -> bool {
        !self.cancelled.swap(true, Ordering::AcqRel)
    }
}

impl Future for UriLaunchFuture {
    type Output = Result<UriLaunchResponse, UriLaunchError>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = lock(&self.completion);
        match state.result.take() {
            Some(result) => Poll::Ready(result),
            None => {
                state.waker = Some(context.waker().clone());
                Poll::Pending
            }
        }
    }
}

impl Drop for UriLaunchFuture {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn returned(message: BusMessage) -> Result<BusMessage, UriLaunchError> {
    match message.kind {
        BusMessageKind::MethodReturn => Ok(message),
        BusMessageKind::Error => Err(DesktopBusError::RemoteError(Box::new(message)).into()),
        _ => Err(UriLaunchError::Protocol("method return kind")),
    }
}

fn dict(key: &str, value: BusValue) -> BusValue {
    BusValue::DictEntry(
        Box::new(BusValue::String(key.to_owned())),
        Box::new(BusValue::Variant(Box::new(value))),
    )
}

fn random_token() -> Result<String, UriLaunchError> {
    let mut random = [0; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut source| source.read_exact(&mut random))
        .map_err(UriLaunchError::Io)?;
    let mut token = String::from("hex_toolkit_");
    for byte in random {
        let _ = write!(token, "{byte:02x}");
    }
    Ok(token)
}

fn owner_changed(message: &BusMessage, owner: &str) -> bool {
    message.kind == BusMessageKind::Signal
        && message.sender.as_deref() == Some(BUS_NAME)
        && message.path.as_deref() == Some(BUS_PATH)
        && message.interface.as_deref() == Some(BUS_NAME)
        && message.member.as_deref() == Some("NameOwnerChanged")
        && matches!(message.body.as_slice(), [BusValue::String(name), BusValue::String(old), BusValue::String(new)]
            if name == PORTAL_NAME && old == owner && new != owner)
}

fn is_response(message: &BusMessage, owner: &str) -> bool {
    message.kind == BusMessageKind::Signal
        && message.sender.as_deref() == Some(owner)
        && message.interface.as_deref() == Some(REQUEST_INTERFACE)
        && message.member.as_deref() == Some("Response")
}

// Request.Response (u a{sv}): the response code and the results dictionary.
fn read_response(message: &BusMessage) -> Result<PortalOutcome, UriLaunchError> {
    match message.body.as_slice() {
        [
            BusValue::U32(code),
            BusValue::Array {
                element_signature,
                values,
            },
        ] if element_signature == "{sv}" => {
            let results = values
                .iter()
                .filter_map(|entry| match entry {
                    BusValue::DictEntry(key, value) => match (&**key, &**value) {
                        (BusValue::String(key), BusValue::Variant(value)) => {
                            Some((key.clone(), (**value).clone()))
                        }
                        _ => None,
                    },
                    _ => None,
                })
                .collect();
            Ok(PortalOutcome::Response(*code, results))
        }
        _ => Err(UriLaunchError::Protocol("portal Response signature")),
    }
}

/// One portal request: the interface needs minimum_version; the method gets arguments, then
/// options plus a handle_token; Request.Response ends it. timeout None waits until cancelled.
pub(crate) struct PortalCall {
    pub interface: &'static str,
    pub method: &'static str,
    pub minimum_version: u32,
    pub arguments: Vec<BusValue>,
    pub options: Vec<BusValue>,
    pub timeout: Option<Duration>,
    pub await_response: bool,
}

/// Unavailable: no request was made (no bus, no portal or too old a version). Failed: the
/// request was refused or broke off. Response: the code and results of Request.Response.
pub(crate) enum PortalOutcome {
    Unavailable(UriLaunchError),
    Failed(UriLaunchError),
    Response(u32, Vec<(String, BusValue)>),
}

/// The a{sv} entry key -> variant(value) used by portal options.
pub(crate) fn portal_option(key: &str, value: BusValue) -> BusValue {
    dict(key, value)
}

fn launch(
    request: &UriLaunchRequest,
    cancelled: &AtomicBool,
) -> Result<UriLaunchResponse, UriLaunchError> {
    let mut options = Vec::new();
    if request.ask {
        options.push(dict("ask", BusValue::Bool(true)));
    }
    if let Some(token) = &request.activation_token {
        options.push(dict("activation_token", BusValue::String(token.clone())));
    }
    let minimum_version = if request.activation_token.is_some() {
        ACTIVATION_TOKEN_VERSION
    } else if request.ask {
        ASK_VERSION
    } else {
        1
    };
    let call = PortalCall {
        interface: OPEN_INTERFACE,
        method: "OpenURI",
        minimum_version,
        arguments: vec![
            BusValue::String(request.parent.as_str().to_owned()),
            BusValue::String(request.uri.clone()),
        ],
        options,
        timeout: Some(request.timeout),
        await_response: request.await_response,
    };
    match portal_request(call, cancelled) {
        PortalOutcome::Unavailable(error) | PortalOutcome::Failed(error) => Err(error),
        PortalOutcome::Response(code, _) => Ok(match code {
            RESPONSE_SUCCESS => UriLaunchResponse::Success,
            RESPONSE_CANCELLED => UriLaunchResponse::UserCancelled,
            other => UriLaunchResponse::Other(other),
        }),
    }
}

/// Runs one portal request on the calling worker; see PortalCall. Cancellation and failures
/// after the call close the request at the portal owner.
pub(crate) fn portal_request(call: PortalCall, cancelled: &AtomicBool) -> PortalOutcome {
    let check = || -> Result<(), UriLaunchError> {
        if cancelled.load(Ordering::Acquire) {
            Err(UriLaunchError::Cancelled)
        } else {
            Ok(())
        }
    };
    let prepared = (|| {
        check()?;
        let mut bus = DesktopBusConnection::connect_session()?;
        check()?;
        bus.add_match(&format!("type='signal',sender='{BUS_NAME}',interface='{BUS_NAME}',member='NameOwnerChanged',arg0='{PORTAL_NAME}'"))?;
        check()?;
        // A running portal is used as is (GLib calls it directly); only an unowned name is
        // started, so a bus without activation still reaches a running portal.
        if bus.get_name_owner(PORTAL_NAME).is_err() {
            let reply = returned(bus.call(
                BUS_NAME,
                BUS_PATH,
                BUS_NAME,
                "StartServiceByName",
                vec![BusValue::String(PORTAL_NAME.to_owned()), BusValue::U32(0)],
            )?)?;
            if !matches!(
                reply.body.as_slice(),
                [BusValue::U32(SERVICE_STARTED | SERVICE_ALREADY_RUNNING)]
            ) {
                return Err(UriLaunchError::Protocol("StartServiceByName result"));
            }
        }
        check()?;
        let owner = bus.get_name_owner(PORTAL_NAME)?;
        check()?;
        bus.add_match(&format!(
            "type='signal',sender='{owner}',interface='{REQUEST_INTERFACE}',member='Response'"
        ))?;
        check()?;
        let reply = returned(bus.call(
            &owner,
            PORTAL_PATH,
            PROPERTIES_INTERFACE,
            "Get",
            vec![
                BusValue::String(call.interface.to_owned()),
                BusValue::String("version".to_owned()),
            ],
        )?)?;
        let [BusValue::Variant(value)] = reply.body.as_slice() else {
            return Err(UriLaunchError::Protocol("portal version variant"));
        };
        let BusValue::U32(version) = **value else {
            return Err(UriLaunchError::Protocol("portal version type"));
        };
        if version == 0 || version < call.minimum_version {
            return Err(UriLaunchError::UnsupportedPortalVersion(version));
        }
        // Watch installation precedes owner discovery. Consume the queued loss of
        // that exact owner before invoking it; a replacement never inherits a request.
        if bus
            .take_pending()
            .iter()
            .any(|message| owner_changed(message, &owner))
        {
            return Err(UriLaunchError::PortalOwnerChanged);
        }
        check()?;
        Ok((bus, owner))
    })();
    let (mut bus, owner) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => return PortalOutcome::Unavailable(error),
    };
    let token = match random_token() {
        Ok(token) => token,
        Err(error) => return PortalOutcome::Unavailable(error),
    };
    let sender = bus.unique_name().trim_start_matches(':').replace('.', "_");
    let predicted = format!("{REQUEST_PATH_PREFIX}{sender}/{token}");
    let mut options = vec![dict("handle_token", BusValue::String(token))];
    options.extend(call.options);
    let mut body = call.arguments;
    body.push(BusValue::Array {
        element_signature: "{sv}".to_owned(),
        values: options,
    });
    let mut message = BusMessage::new(BusMessageKind::MethodCall, body);
    message.destination = Some(owner.clone());
    message.path = Some(PORTAL_PATH.to_owned());
    message.interface = Some(call.interface.to_owned());
    message.member = Some(call.method.to_owned());
    let mut request_path: Option<String> = None;
    let outcome = (|| {
        check()?;
        let serial = bus.send(message)?;
        let deadline = call
            .timeout
            .and_then(|timeout| Instant::now().checked_add(timeout));
        // Responses can overtake the method reply; keep them until the handle is known.
        let mut early: Vec<BusMessage> = Vec::new();
        loop {
            check()?;
            let remaining = deadline.map_or(RECEIVE_SLICE, |deadline| {
                deadline.saturating_duration_since(Instant::now())
            });
            if remaining.is_zero() {
                return Err(UriLaunchError::TimedOut);
            }
            let Some(message) = bus.receive(RECEIVE_SLICE.min(remaining))? else {
                continue;
            };
            if owner_changed(&message, &owner) {
                return Err(UriLaunchError::PortalOwnerChanged);
            }
            if matches!(
                message.kind,
                BusMessageKind::MethodReturn | BusMessageKind::Error
            ) && message.reply_serial == Some(serial)
                && message.destination.as_deref() == Some(bus.unique_name())
                && (message.sender.as_deref() == Some(owner.as_str())
                    || message.kind == BusMessageKind::Error
                        && message.sender.as_deref() == Some(BUS_NAME))
            {
                if request_path.is_some() {
                    return Err(UriLaunchError::Protocol("duplicate portal reply"));
                }
                let reply = returned(message)?;
                let [BusValue::ObjectPath(path)] = reply.body.as_slice() else {
                    return Err(UriLaunchError::Protocol("portal request handle"));
                };
                if !path.starts_with(REQUEST_PATH_PREFIX) {
                    return Err(UriLaunchError::Protocol("portal request namespace"));
                }
                request_path = Some(path.clone());
                if !call.await_response {
                    return Ok(PortalOutcome::Response(RESPONSE_SUCCESS, Vec::new()));
                }
                let path = Some(path.as_str());
                if let Some(response) = early.iter().find(|m| m.path.as_deref() == path) {
                    return read_response(response);
                }
            } else if is_response(&message, &owner) {
                match request_path.as_deref() {
                    None => early.push(message),
                    Some(path) if message.path.as_deref() == Some(path) => {
                        return read_response(&message);
                    }
                    Some(_) => {}
                }
            }
        }
    })();
    match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            // Close targets the original unique owner even after replacement; it does not
            // roll back an effect, so its result is not part of the outcome.
            let path = request_path.as_deref().unwrap_or(&predicted);
            let _ = bus.call(&owner, path, REQUEST_INTERFACE, "Close", Vec::new());
            PortalOutcome::Failed(error)
        }
    }
}

const SCHEME_HANDLER_PREFIX: &str = "x-scheme-handler/";
const FILE_SCHEME: &str = "file";
const LOCALHOST: &str = "localhost";
const DESKTOP_GROUP: &str = "Desktop Entry";
const FILE_FIELD_CODES: [&str; 4] = ["%f", "%F", "%u", "%U"];
const DEFAULT_APPLICATIONS_GROUP: &str = "Default Applications";
const ADDED_ASSOCIATIONS_GROUP: &str = "Added Associations";
const REMOVED_ASSOCIATIONS_GROUP: &str = "Removed Associations";
const MIMEAPPS_FILE: &str = "mimeapps.list";
const LEGACY_DEFAULTS_FILE: &str = "defaults.list";
const DESKTOP_SUFFIX: &str = ".desktop";
const APPLICATIONS_DIRECTORY: &str = "applications";
const MIME_DIRECTORY: &str = "mime";
const APPLICATION_TYPE: &str = "Application";
const DIRECTORY_CONTENT_TYPE: &str = "inode/directory";
const CHARACTER_DEVICE_CONTENT_TYPE: &str = "inode/chardevice";
const BLOCK_DEVICE_CONTENT_TYPE: &str = "inode/blockdevice";
const FIFO_CONTENT_TYPE: &str = "inode/fifo";
const SOCKET_CONTENT_TYPE: &str = "inode/socket";
const ZERO_SIZE_CONTENT_TYPE: &str = "application/x-zerosize";
const TEXT_CONTENT_TYPE: &str = "text/plain";
const UNKNOWN_CONTENT_TYPE: &str = "application/octet-stream";
const DESKTOP_CONTENT_TYPE: &str = "application/x-desktop";
const INODE_MEDIA: &str = "inode/";
const TEXT_MEDIA: &str = "text/";
/// GIO sniffs this many leading bytes and trusts magic of at least this priority over globs.
const SNIFF_BYTES: u64 = 4096;
const HIGH_MAGIC_PRIORITY: u32 = 80;
const MAGIC_HEADER: &[u8] = b"MIME-Magic\0\n";
const GLOB_CASE_SENSITIVE_FLAG: &str = "cs";
const NO_GLOBS: &str = "__NOGLOBS__";
const DESKTOP_SCAN_DEPTH: usize = 8;
const XDG_DEFAULT_DATA_DIRS: &str = "/usr/local/share/:/usr/share/";
const XDG_DEFAULT_CONFIG_DIRS: &str = "/etc/xdg";
const FLATPAK_INFO_FILE: &str = "/.flatpak-info";
const PORTAL_ENVIRONMENT: &str = "GIO_USE_PORTALS";
const SNAP_ENVIRONMENT: &str = "SNAP";
const PARENT_WINDOW_ENVIRONMENT: &str = "PARENT_WINDOW_ID";
const DISPLAY_ENVIRONMENT: &str = "DISPLAY";
const LAUNCHED_DESKTOP_FILE_ENVIRONMENT: &str = "GIO_LAUNCHED_DESKTOP_FILE";
const APPLICATION_INTERFACE: &str = "org.freedesktop.Application";
/// GLib's terminal search order and each terminal's command flag.
const TERMINALS: [(&str, Option<&str>); 12] = [
    ("xdg-terminal-exec", None),
    ("kgx", Some("-e")),
    ("gnome-terminal", Some("--")),
    ("mate-terminal", Some("-x")),
    ("xfce4-terminal", Some("-x")),
    ("tilix", Some("-e")),
    ("konsole", Some("-e")),
    ("nxterm", Some("-e")),
    ("color-xterm", Some("-e")),
    ("rxvt", Some("-e")),
    ("dtterm", Some("-e")),
    ("xterm", Some("-e")),
];

/// XDG locations GIO consults; config directories hold only mimeapps.list files.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DesktopDirectories {
    pub config: Vec<std::path::PathBuf>,
    pub data: Vec<std::path::PathBuf>,
    pub desktops: Vec<String>,
}

impl DesktopDirectories {
    pub fn from_environment() -> Self {
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
        let single = |name: &str, fallback: &str| {
            std::env::var_os(name)
                .filter(|value| !value.is_empty())
                .map(std::path::PathBuf::from)
                .or_else(|| home.as_ref().map(|home| home.join(fallback)))
        };
        let list = |name: &str, fallback: &str| {
            let value = std::env::var(name)
                .ok()
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| fallback.to_owned());
            value
                .split(':')
                .filter(|entry| !entry.is_empty())
                .map(std::path::PathBuf::from)
                .collect::<Vec<_>>()
        };
        let mut config: Vec<_> = single("XDG_CONFIG_HOME", ".config").into_iter().collect();
        config.extend(list("XDG_CONFIG_DIRS", XDG_DEFAULT_CONFIG_DIRS));
        let mut data: Vec<_> = single("XDG_DATA_HOME", ".local/share")
            .into_iter()
            .collect();
        data.extend(list("XDG_DATA_DIRS", XDG_DEFAULT_DATA_DIRS));
        let desktops = std::env::var("XDG_CURRENT_DESKTOP")
            .unwrap_or_default()
            .split(':')
            .filter(|name| !name.is_empty())
            .map(str::to_ascii_lowercase)
            .collect();
        Self {
            config,
            data,
            desktops,
        }
    }
}

/// Key-file groups in file order; values keep the raw text after the first '='.
fn read_key_file(path: &std::path::Path) -> Option<Vec<(String, Vec<(String, String)>)>> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut groups: Vec<(String, Vec<(String, String)>)> = Vec::new();
    for line in text.lines() {
        let line = line.trim_start();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(name) = line
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
        {
            groups.push((name.to_owned(), Vec::new()));
        } else if let (Some((key, value)), Some(group)) = (line.split_once('='), groups.last_mut())
        {
            group
                .1
                .push((key.trim_end().to_owned(), value.trim_start().to_owned()));
        }
    }
    Some(groups)
}

fn key_file_value<'a>(
    groups: &'a [(String, Vec<(String, String)>)],
    group: &str,
    key: &str,
) -> Option<&'a str> {
    groups
        .iter()
        .filter(|(name, _)| name == group)
        .flat_map(|(_, entries)| entries.iter())
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.as_str())
}

// Key-file string escapes: \s, \n, \t, \r and \; a list also splits on unescaped ';'.
fn key_file_strings(value: &str, list: bool) -> Vec<String> {
    let mut items = vec![String::new()];
    let mut characters = value.chars();
    while let Some(character) = characters.next() {
        let current = items.last_mut().expect("key-file items start non-empty");
        match character {
            '\\' => match characters.next() {
                Some('s') => current.push(' '),
                Some('n') => current.push('\n'),
                Some('t') => current.push('\t'),
                Some('r') => current.push('\r'),
                Some(other) => current.push(other),
                None => {}
            },
            ';' if list => items.push(String::new()),
            other => current.push(other),
        }
    }
    if list {
        items.retain(|item| !item.is_empty());
    }
    items
}

fn key_file_boolean(value: Option<&str>) -> bool {
    value.is_some_and(|value| value.trim() == "true")
}

// The associations one mimeapps.list or defaults.list contributes, keyed by MIME type.
#[derive(Default)]
struct MimeTweaks {
    defaults: BTreeMap<String, Vec<String>>,
    additions: BTreeMap<String, Vec<String>>,
    removals: BTreeMap<String, Vec<String>>,
}

impl MimeTweaks {
    fn read(&mut self, path: &std::path::Path, defaults_only: bool) {
        let Some(groups) = read_key_file(path) else {
            return;
        };
        for (group, entries) in &groups {
            let target = match group.as_str() {
                DEFAULT_APPLICATIONS_GROUP => &mut self.defaults,
                ADDED_ASSOCIATIONS_GROUP if !defaults_only => &mut self.additions,
                REMOVED_ASSOCIATIONS_GROUP if !defaults_only => &mut self.removals,
                _ => continue,
            };
            for (mime, value) in entries {
                let list = target.entry(mime.clone()).or_default();
                for id in key_file_strings(value, true) {
                    if !list.contains(&id) {
                        list.push(id);
                    }
                }
            }
        }
    }
}

/// One GIO desktop-file directory: its mimeapps tweaks and, for data directories, its
/// applications indexed by desktop id (relative path with '/' replaced by '-').
struct DesktopFileDir {
    tweaks: MimeTweaks,
    apps: BTreeMap<String, std::path::PathBuf>,
    mime_index: RefCell<Option<BTreeMap<String, Vec<String>>>>,
}

impl DesktopFileDir {
    fn new(base: &std::path::Path, desktops: &[String], data: bool) -> Self {
        let directory = if data {
            base.join(APPLICATIONS_DIRECTORY)
        } else {
            base.to_path_buf()
        };
        let mut tweaks = MimeTweaks::default();
        for desktop in desktops {
            tweaks.read(&directory.join(format!("{desktop}-{MIMEAPPS_FILE}")), false);
        }
        tweaks.read(&directory.join(MIMEAPPS_FILE), false);
        let mut apps = BTreeMap::new();
        if data {
            tweaks.read(&directory.join(LEGACY_DEFAULTS_FILE), true);
            scan_desktop_files(&directory, "", DESKTOP_SCAN_DEPTH, &mut apps);
        }
        Self {
            tweaks,
            apps,
            mime_index: RefCell::new(None),
        }
    }

    // Desktop ids declaring each MimeType, read on first use.
    fn mime_apps(&self, mime: &str) -> Vec<String> {
        let mut index = self.mime_index.borrow_mut();
        let index = index.get_or_insert_with(|| {
            let mut index: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for (id, path) in &self.apps {
                let Some(groups) = read_key_file(path) else {
                    continue;
                };
                if let Some(types) = key_file_value(&groups, DESKTOP_GROUP, "MimeType") {
                    for mime in key_file_strings(types, true) {
                        index.entry(mime).or_default().push(id.clone());
                    }
                }
            }
            index
        });
        index.get(mime).cloned().unwrap_or_default()
    }
}

fn scan_desktop_files(
    directory: &std::path::Path,
    prefix: &str,
    depth: usize,
    apps: &mut BTreeMap<String, std::path::PathBuf>,
) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        if path.is_dir() {
            if depth > 0 {
                scan_desktop_files(&path, &format!("{prefix}{name}-"), depth - 1, apps);
            }
        } else if name.ends_with(DESKTOP_SUFFIX) {
            apps.entry(format!("{prefix}{name}")).or_insert(path);
        }
    }
}

/// A loadable Application desktop entry: not Hidden, with an installed Exec or TryExec program.
#[derive(Clone, Debug)]
struct DesktopApp {
    id: String,
    path: std::path::PathBuf,
    name: Option<String>,
    localized_names: Vec<(String, String)>,
    icon: Option<String>,
    exec: Option<String>,
    working_directory: Option<String>,
    terminal: bool,
    no_fuse: bool,
    dbus_activatable: bool,
    no_display: bool,
    only_show_in: Vec<String>,
    not_show_in: Vec<String>,
}

impl DesktopApp {
    fn load(id: &str, path: &std::path::Path) -> Option<Self> {
        let groups = read_key_file(path)?;
        let value = |key| key_file_value(&groups, DESKTOP_GROUP, key);
        let string = |key| value(key).and_then(|raw| key_file_strings(raw, false).pop());
        if value("Type") != Some(APPLICATION_TYPE) || key_file_boolean(value("Hidden")) {
            return None;
        }
        if let Some(program) = string("TryExec") {
            find_program(&program)?;
        }
        let exec = string("Exec").filter(|exec| !exec.is_empty());
        if let Some(exec) = &exec {
            let argv = shell_parse_argv(exec).ok()?;
            find_program(&argv[0])?;
        }
        let localized_names = groups
            .iter()
            .filter(|(name, _)| name == DESKTOP_GROUP)
            .flat_map(|(_, entries)| entries.iter())
            .filter_map(|(key, raw)| {
                let locale = key.strip_prefix("Name[")?.strip_suffix(']')?;
                Some((locale.to_owned(), key_file_strings(raw, false).pop()?))
            })
            .collect();
        Some(Self {
            id: id.to_owned(),
            path: path.to_path_buf(),
            name: string("Name"),
            localized_names,
            icon: string("Icon"),
            exec,
            working_directory: string("Path").filter(|path| !path.is_empty()),
            terminal: key_file_boolean(value("Terminal")),
            no_fuse: key_file_boolean(value("X-GIO-NoFuse")),
            dbus_activatable: key_file_boolean(value("DBusActivatable")),
            no_display: key_file_boolean(value("NoDisplay")),
            only_show_in: value("OnlyShowIn")
                .map_or_else(Vec::new, |raw| key_file_strings(raw, true)),
            not_show_in: value("NotShowIn")
                .map_or_else(Vec::new, |raw| key_file_strings(raw, true)),
        })
    }

    // g_app_info_should_show: not NoDisplay, and the first current desktop named in OnlyShowIn
    // or NotShowIn decides; without a match only an absent OnlyShowIn shows the entry.
    fn should_show(&self, desktops: &[String]) -> bool {
        if self.no_display {
            return false;
        }
        let named = |list: &[String], desktop: &str| {
            list.iter().any(|entry| entry.eq_ignore_ascii_case(desktop))
        };
        for desktop in desktops {
            if named(&self.only_show_in, desktop) {
                return true;
            }
            if named(&self.not_show_in, desktop) {
                return false;
            }
        }
        self.only_show_in.is_empty()
    }

    // GDesktopAppInfo binary: the first space-delimited word of Exec.
    fn binary(&self) -> Option<String> {
        let exec = self.exec.as_deref()?.trim_start_matches(' ');
        let binary = exec.split(' ').next().unwrap_or_default();
        (!binary.is_empty()).then(|| binary.to_owned())
    }

    // g_key_file_get_locale_string: the first Name[locale] in language order, else Name.
    fn localized_name(&self, languages: &[String]) -> Option<String> {
        languages
            .iter()
            .find_map(|language| {
                self.localized_names
                    .iter()
                    .find(|(locale, _)| locale == language)
                    .map(|(_, name)| name.clone())
            })
            .or_else(|| self.name.clone())
    }

    fn supports_uris(&self) -> bool {
        self.exec
            .as_deref()
            .is_some_and(|exec| exec.contains("%u") || exec.contains("%U"))
    }
}

// g_find_program_in_path: a path containing '/' must be executable, else PATH is searched.
fn find_program(program: &str) -> Option<std::path::PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let executable = |path: &std::path::Path| {
        std::fs::metadata(path)
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    };
    if program.contains('/') {
        let path = std::path::PathBuf::from(program);
        return executable(&path).then_some(path);
    }
    let search = std::env::var_os("PATH")?;
    std::env::split_paths(&search)
        .map(|directory| directory.join(program))
        .find(|candidate| executable(candidate))
}

/// shared-mime-info aliases, subclasses, globs2 and magic from every data directory.
#[derive(Default)]
struct MimeDatabase {
    aliases: BTreeMap<String, String>,
    parents: BTreeMap<String, Vec<String>>,
    literal_globs: Vec<(u32, String, String, bool)>,
    globs: Vec<(u32, String, String, bool)>,
    magic: Vec<MagicSection>,
}

struct MagicSection {
    priority: u32,
    mime: String,
    matchlets: Vec<Matchlet>,
}

struct Matchlet {
    indent: usize,
    offset: usize,
    value: Vec<u8>,
    mask: Option<Vec<u8>>,
    range: usize,
}

impl MimeDatabase {
    fn load(directories: &DesktopDirectories) -> Self {
        let mut database = Self::default();
        for base in &directories.data {
            let mime = base.join(MIME_DIRECTORY);
            for (file, pairs) in [("aliases", true), ("subclasses", false)] {
                let Ok(text) = std::fs::read_to_string(mime.join(file)) else {
                    continue;
                };
                for line in text.lines() {
                    let Some((first, second)) = line.split_once(' ') else {
                        continue;
                    };
                    if pairs {
                        database
                            .aliases
                            .entry(first.to_owned())
                            .or_insert_with(|| second.to_owned());
                    } else {
                        let parents = database.parents.entry(first.to_owned()).or_default();
                        if !parents.iter().any(|parent| parent == second) {
                            parents.push(second.to_owned());
                        }
                    }
                }
            }
            if let Ok(text) = std::fs::read_to_string(mime.join("globs2")) {
                database.read_globs(&text);
            }
            if let Ok(bytes) = std::fs::read(mime.join("magic")) {
                database.read_magic(&bytes);
            }
        }
        database
            .magic
            .sort_by(|left, right| right.priority.cmp(&left.priority));
        database
    }

    fn read_globs(&mut self, text: &str) {
        for line in text.lines().filter(|line| !line.starts_with('#')) {
            let mut fields = line.splitn(4, ':');
            let (Some(weight), Some(mime), Some(glob)) =
                (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            let Ok(weight) = weight.parse::<u32>() else {
                continue;
            };
            if glob == NO_GLOBS {
                self.literal_globs.retain(|(_, known, _, _)| known != mime);
                self.globs.retain(|(_, known, _, _)| known != mime);
                continue;
            }
            let case_sensitive = fields.next().is_some_and(|flags| {
                flags
                    .split(',')
                    .any(|flag| flag == GLOB_CASE_SENSITIVE_FLAG)
            });
            let entry = (weight, mime.to_owned(), glob.to_owned(), case_sensitive);
            if glob.contains(['*', '?', '[']) {
                self.globs.push(entry);
            } else {
                self.literal_globs.push(entry);
            }
        }
    }

    // Sections "[priority:type]" hold "[indent]>offset=<u16 length><value>[&mask][~word][+range]".
    fn read_magic(&mut self, bytes: &[u8]) {
        let Some(mut rest) = bytes.strip_prefix(MAGIC_HEADER) else {
            return;
        };
        while let Some(stripped) = rest.strip_prefix(b"[") {
            let Some(end) = stripped.iter().position(|byte| *byte == b'\n') else {
                return;
            };
            let header = String::from_utf8_lossy(&stripped[..end]);
            rest = &stripped[end + 1..];
            let header = header.trim_end_matches(']');
            let Some((priority, mime)) = header.split_once(':') else {
                return;
            };
            let mut section = MagicSection {
                priority: priority.parse().unwrap_or(0),
                mime: mime.split(':').next().unwrap_or(mime).to_owned(),
                matchlets: Vec::new(),
            };
            while !rest.is_empty() && rest[0] != b'[' {
                let Some((matchlet, remaining)) = parse_matchlet(rest) else {
                    return;
                };
                rest = remaining;
                section.matchlets.extend(matchlet);
            }
            self.magic.push(section);
        }
    }

    fn unalias<'a>(&'a self, mime: &'a str) -> &'a str {
        self.aliases.get(mime).map_or(mime, String::as_str)
    }

    // xdg_mime_mime_type_subclass, including the text/plain and octet-stream special cases.
    fn is_subclass(&self, mime: &str, base: &str, depth: usize) -> bool {
        let (mime, base) = (self.unalias(mime), self.unalias(base));
        if mime == base
            || base.strip_suffix("/*").is_some_and(|media| {
                mime.split_once('/')
                    .is_some_and(|(candidate, _)| candidate == media)
            })
            || base == TEXT_CONTENT_TYPE && mime.starts_with(TEXT_MEDIA)
            || base == UNKNOWN_CONTENT_TYPE && !mime.starts_with(INODE_MEDIA)
        {
            return true;
        }
        depth > 0
            && self.parents.get(mime).is_some_and(|parents| {
                parents
                    .iter()
                    .any(|parent| self.is_subclass(parent, base, depth - 1))
            })
    }

    // Literal names win; then the longest simple suffix globs; then full globs, by weight.
    fn types_for_name(&self, name: &str) -> Vec<String> {
        let lower = name.to_lowercase();
        let matches = |glob: &str, case_sensitive: bool, matcher: &dyn Fn(&str, &str) -> bool| {
            if case_sensitive {
                matcher(glob, name)
            } else {
                matcher(&glob.to_lowercase(), &lower)
            }
        };
        let mut found: Vec<(u32, String)> = self
            .literal_globs
            .iter()
            .filter(|(_, _, glob, cs)| matches(glob, *cs, &|glob, name| glob == name))
            .map(|(weight, mime, _, _)| (*weight, mime.clone()))
            .collect();
        if found.is_empty() {
            fn simple(glob: &str) -> Option<&str> {
                glob.strip_prefix('*')
                    .filter(|suffix| !suffix.contains(['*', '?', '[']))
            }
            let mut longest = 0;
            for (weight, mime, glob, cs) in &self.globs {
                let Some(suffix) = simple(glob) else { continue };
                if suffix.len() >= longest
                    && matches(suffix, *cs, &|suffix, name| name.ends_with(suffix))
                {
                    if suffix.len() > longest {
                        found.clear();
                        longest = suffix.len();
                    }
                    found.push((*weight, mime.clone()));
                }
            }
        }
        if found.is_empty() {
            for (weight, mime, glob, cs) in &self.globs {
                if matches(glob, *cs, &|glob, name| {
                    glob_match(glob.as_bytes(), name.as_bytes())
                }) {
                    found.push((*weight, mime.clone()));
                }
            }
        }
        found.sort_by(|left, right| right.0.cmp(&left.0));
        let mut types: Vec<String> = Vec::new();
        for (_, mime) in found {
            let mime = self.unalias(&mime).to_owned();
            if !types.contains(&mime) {
                types.push(mime);
            }
        }
        types
    }

    fn sniff(&self, data: &[u8]) -> Option<(u32, &str)> {
        self.magic
            .iter()
            .find(|section| magic_matches(&section.matchlets, 0, data))
            .map(|section| (section.priority, section.mime.as_str()))
    }

    // g_content_type_guess for a local file name with optional leading bytes.
    fn guess(&self, name: &str, data: Option<&[u8]>) -> (String, bool) {
        let names = self.types_for_name(name);
        if names.len() == 1 {
            return (names[0].clone(), false);
        }
        let sniffed = data.map(|data| {
            let (priority, mime) = self.sniff(data).map_or_else(
                || {
                    let text = data.iter().all(|byte| {
                        !byte.is_ascii_control()
                            || byte.is_ascii_whitespace()
                            || *byte == 0x0b
                            || *byte == 0x08
                    });
                    (
                        0,
                        if text {
                            TEXT_CONTENT_TYPE
                        } else {
                            UNKNOWN_CONTENT_TYPE
                        },
                    )
                },
                |(priority, mime)| (priority, mime),
            );
            let mime = if mime == DESKTOP_CONTENT_TYPE {
                TEXT_CONTENT_TYPE
            } else {
                mime
            };
            (priority, mime.to_owned())
        });
        let known = sniffed
            .as_ref()
            .filter(|(_, mime)| mime != UNKNOWN_CONTENT_TYPE);
        if names.is_empty() {
            return match sniffed {
                Some((_, mime)) => {
                    let uncertain = mime == UNKNOWN_CONTENT_TYPE;
                    (mime, uncertain)
                }
                None => (UNKNOWN_CONTENT_TYPE.to_owned(), true),
            };
        }
        if let Some((priority, mime)) = known {
            if *priority >= HIGH_MAGIC_PRIORITY {
                return (mime.clone(), false);
            }
            if let Some(name) = names
                .iter()
                .find(|name| self.is_subclass(name, mime, self.parents.len()))
            {
                return (name.clone(), false);
            }
        }
        (names[0].clone(), true)
    }

    // The type, its explicit parents and theirs, unaliased and without duplicates.
    fn types_with_parents(&self, content_type: &str) -> Vec<String> {
        let mut types = vec![self.unalias(content_type).to_owned()];
        let mut index = 0;
        while index < types.len() {
            let current = self.unalias(&types[index]).to_owned();
            for parent in self.parents.get(&current).into_iter().flatten() {
                let parent = self.unalias(parent).to_owned();
                if !types.contains(&parent) {
                    types.push(parent);
                }
            }
            index += 1;
        }
        types
    }
}

fn parse_matchlet(bytes: &[u8]) -> Option<(Option<Matchlet>, &[u8])> {
    let number = |bytes: &[u8]| -> (usize, usize) {
        let digits = bytes
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        let value = std::str::from_utf8(&bytes[..digits])
            .ok()
            .and_then(|text| text.parse().ok())
            .unwrap_or(0);
        (value, digits)
    };
    let (indent, used) = number(bytes);
    let bytes = bytes[used..].strip_prefix(b">")?;
    let (offset, used) = number(bytes);
    let bytes = bytes[used..].strip_prefix(b"=")?;
    let length = usize::from(u16::from_be_bytes([*bytes.first()?, *bytes.get(1)?]));
    let value = bytes.get(2..2 + length)?.to_vec();
    let mut rest = &bytes[2 + length..];
    let mut mask = None;
    let mut range = 1;
    let mut word = 1;
    loop {
        match rest.first()? {
            b'&' => {
                mask = Some(rest.get(1..1 + length)?.to_vec());
                rest = &rest[1 + length..];
            }
            b'~' => {
                let (size, used) = number(&rest[1..]);
                word = size;
                rest = &rest[1 + used..];
            }
            b'+' => {
                let (size, used) = number(&rest[1..]);
                range = size.max(1);
                rest = &rest[1 + used..];
            }
            b'\n' => break,
            _ => return None,
        }
    }
    // Multi-byte words are stored big-endian; little-endian hosts compare swapped words.
    let swap = |bytes: Vec<u8>| -> Vec<u8> {
        if cfg!(target_endian = "little") && word > 1 && bytes.len() % word == 0 {
            bytes
                .chunks(word)
                .flat_map(|chunk| chunk.iter().rev().copied().collect::<Vec<_>>())
                .collect()
        } else {
            bytes
        }
    };
    let matchlet = Matchlet {
        indent,
        offset,
        value: swap(value),
        mask: mask.map(swap),
        range,
    };
    Some((Some(matchlet), &rest[1..]))
}

// Any matchlet at this indent matches when its value occurs in its range and, if it has nested
// matchlets, one of them matches too.
fn magic_matches(matchlets: &[Matchlet], indent: usize, data: &[u8]) -> bool {
    let mut index = 0;
    while index < matchlets.len() {
        let matchlet = &matchlets[index];
        let end = matchlets[index + 1..]
            .iter()
            .position(|next| next.indent <= indent)
            .map_or(matchlets.len(), |position| index + 1 + position);
        if matchlet.indent == indent && matchlet_matches(matchlet, data) {
            let children = &matchlets[index + 1..end];
            if children.is_empty() || magic_matches(children, indent + 1, data) {
                return true;
            }
        }
        index = end;
    }
    false
}

fn matchlet_matches(matchlet: &Matchlet, data: &[u8]) -> bool {
    (matchlet.offset..matchlet.offset + matchlet.range).any(|start| {
        let Some(window) = data.get(start..start + matchlet.value.len()) else {
            return false;
        };
        window.iter().enumerate().all(|(index, byte)| {
            let mask = matchlet.mask.as_ref().map_or(0xff, |mask| mask[index]);
            byte & mask == matchlet.value[index] & mask
        })
    })
}

// fnmatch without flags: '*', '?' and bracket classes with ranges and '!' negation.
fn glob_match(pattern: &[u8], name: &[u8]) -> bool {
    match pattern.first() {
        None => name.is_empty(),
        Some(b'*') => (0..=name.len()).any(|skip| glob_match(&pattern[1..], &name[skip..])),
        Some(b'?') => !name.is_empty() && glob_match(&pattern[1..], &name[1..]),
        Some(b'[') => {
            let Some(close) = pattern.iter().skip(2).position(|byte| *byte == b']') else {
                return name.first() == Some(&b'[') && glob_match(&pattern[1..], &name[1..]);
            };
            let class = &pattern[1..close + 2];
            let (negated, class) = match class.first() {
                Some(b'!') => (true, &class[1..]),
                _ => (false, class),
            };
            let Some(&byte) = name.first() else {
                return false;
            };
            let mut hit = false;
            let mut index = 0;
            while index < class.len() {
                if index + 2 < class.len() && class[index + 1] == b'-' {
                    hit |= (class[index]..=class[index + 2]).contains(&byte);
                    index += 3;
                } else {
                    hit |= class[index] == byte;
                    index += 1;
                }
            }
            hit != negated && glob_match(&pattern[close + 3..], &name[1..])
        }
        Some(&literal) => name.first() == Some(&literal) && glob_match(&pattern[1..], &name[1..]),
    }
}

/// Resolve a local file URI with empty/localhost authority and a percent-decoded path.
/// Remote hosts, encoded slashes/NUL and malformed escapes have no local path.
pub fn file_uri_path(uri: &str) -> Option<std::path::PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let (scheme, rest) = uri.split_once(':')?;
    if !scheme.eq_ignore_ascii_case(FILE_SCHEME) {
        return None;
    }
    let rest = rest.strip_prefix("//")?;
    let slash = rest.find('/')?;
    let (host, path) = rest.split_at(slash);
    if !host.is_empty() && !host.eq_ignore_ascii_case(LOCALHOST) {
        return None;
    }
    let path = path.split(['?', '#']).next().unwrap_or(path);
    let bytes = path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = std::str::from_utf8(bytes.get(index + 1..index + 3)?).ok()?;
            let byte = u8::from_str_radix(hex, 16).ok()?;
            if byte == 0 || byte == b'/' {
                return None;
            }
            decoded.push(byte);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    Some(std::path::PathBuf::from(std::ffi::OsString::from_vec(
        decoded,
    )))
}

/// GIO standard::content-type of a local path: inode types, x-zerosize, then globs and magic.
/// Blocking: it loads the directories' MIME data, so callers run it on a worker.
pub fn query_file_content_type(
    directories: &DesktopDirectories,
    path: &std::path::Path,
) -> std::io::Result<String> {
    std::fs::metadata(path)?;
    let database = MimeDatabase::load(directories);
    local_content_type(&database, path).ok_or_else(|| std::io::ErrorKind::InvalidInput.into())
}

// g_file_query_info standard::content-type for a local path.
fn local_content_type(database: &MimeDatabase, path: &std::path::Path) -> Option<String> {
    use std::os::unix::fs::FileTypeExt;
    let metadata = std::fs::metadata(path).ok()?;
    let kind = metadata.file_type();
    let fixed = if kind.is_dir() {
        Some(DIRECTORY_CONTENT_TYPE)
    } else if kind.is_char_device() {
        Some(CHARACTER_DEVICE_CONTENT_TYPE)
    } else if kind.is_block_device() {
        Some(BLOCK_DEVICE_CONTENT_TYPE)
    } else if kind.is_fifo() {
        Some(FIFO_CONTENT_TYPE)
    } else if kind.is_socket() {
        Some(SOCKET_CONTENT_TYPE)
    } else if metadata.len() == 0 {
        Some(ZERO_SIZE_CONTENT_TYPE)
    } else {
        None
    };
    if let Some(fixed) = fixed {
        return Some(fixed.to_owned());
    }
    let name = path.file_name()?.to_string_lossy().into_owned();
    let (guess, uncertain) = database.guess(&name, None);
    if !uncertain {
        return Some(guess);
    }
    let mut data = Vec::new();
    let read = std::fs::File::open(path)
        .and_then(|file| file.take(SNIFF_BYTES).read_to_end(&mut data))
        .is_ok();
    Some(if read {
        database.guess(&name, Some(&data)).0
    } else {
        guess
    })
}

/// GIO's default application lookup over explicit directories and MIME data.
struct AppLookup {
    dirs: Vec<DesktopFileDir>,
    mime: MimeDatabase,
}

impl AppLookup {
    fn new(directories: &DesktopDirectories) -> Self {
        let mut dirs: Vec<DesktopFileDir> = directories
            .config
            .iter()
            .map(|base| DesktopFileDir::new(base, &directories.desktops, false))
            .collect();
        dirs.extend(
            directories
                .data
                .iter()
                .map(|base| DesktopFileDir::new(base, &directories.desktops, true)),
        );
        Self {
            dirs,
            mime: MimeDatabase::load(directories),
        }
    }

    // An id is masked in a directory when a higher-priority directory provides it.
    fn masked(&self, dir: usize, id: &str) -> bool {
        self.dirs[..dir].iter().any(|dir| dir.apps.contains_key(id))
    }

    fn get_app(&self, id: &str) -> Option<DesktopApp> {
        let path = self.dirs.iter().find_map(|dir| dir.apps.get(id))?;
        DesktopApp::load(id, path)
    }

    /// g_app_info_get_default_for_type: per type and then its parents, defaults then
    /// associations; the first installed one (supporting URIs when required) wins.
    fn default_for_type(&self, content_type: &str, must_support_uris: bool) -> Option<DesktopApp> {
        let mut blocklist: Vec<String> = Vec::new();
        for mime in self.mime.types_with_parents(content_type) {
            let mut results: Vec<String> = Vec::new();
            for dir in &self.dirs {
                for id in dir.tweaks.defaults.get(&mime).into_iter().flatten() {
                    if !results.contains(id) {
                        results.push(id.clone());
                    }
                }
            }
            self.mime_lookup(&mime, &mut results, &mut blocklist);
            let found = results
                .iter()
                .filter_map(|id| self.get_app(id))
                .find(|app| !must_support_uris || app.supports_uris());
            if found.is_some() {
                return found;
            }
        }
        None
    }

    // GIO desktop_file_dir_mime_lookup over every directory in priority order: added
    // associations, then removed ones into the blocklist, then MimeType declarations.
    fn mime_lookup(&self, mime: &str, hits: &mut Vec<String>, blocklist: &mut Vec<String>) {
        for (index, dir) in self.dirs.iter().enumerate() {
            let admissible = |id: &String, hits: &[String], blocklist: &[String]| {
                !self.masked(index, id) && !blocklist.contains(id) && !hits.contains(id)
            };
            for id in dir.tweaks.additions.get(mime).into_iter().flatten() {
                if admissible(id, hits, blocklist) {
                    hits.push(id.clone());
                }
            }
            for id in dir.tweaks.removals.get(mime).into_iter().flatten() {
                if admissible(id, hits, blocklist) {
                    blocklist.push(id.clone());
                }
            }
            for id in dir.mime_apps(mime) {
                if admissible(&id, hits, blocklist) {
                    hits.push(id);
                }
            }
        }
    }

    // g_desktop_app_info_get_desktop_ids_for_content_type: the type alone, or with fallback
    // also its unaliased form and explicit parents, sharing one blocklist.
    fn desktop_ids_for_type(&self, content_type: &str, fallback: bool) -> Vec<String> {
        let mut types = vec![content_type.to_owned()];
        if fallback {
            for mime in self.mime.types_with_parents(content_type) {
                if !types.contains(&mime) {
                    types.push(mime);
                }
            }
        }
        let mut hits = Vec::new();
        let mut blocklist = Vec::new();
        for mime in &types {
            self.mime_lookup(mime, &mut hits, &mut blocklist);
        }
        hits
    }

    fn default_for_scheme(&self, scheme: &str) -> Option<DesktopApp> {
        let content_type = format!("{SCHEME_HANDLER_PREFIX}{}", scheme.to_ascii_lowercase());
        self.default_for_type(&content_type, false)
    }

    /// GIO launch_default_for_uri: the scheme handler first, then the file's content type.
    fn default_for_uri(&self, uri: &str) -> Option<DesktopApp> {
        let scheme = uri.split_once(':').map(|(scheme, _)| scheme)?;
        if let Some(app) = self.default_for_scheme(scheme) {
            return Some(app);
        }
        let path = file_uri_path(uri)?;
        let content_type = local_content_type(&self.mime, &path)?;
        self.default_for_type(&content_type, false)
    }
}

/// One installed application as g_app_info_get_all reports it; name is the localized Name.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DesktopApplication {
    pub id: String,
    pub name: String,
    pub executable: Option<String>,
    pub icon: Option<String>,
    pub should_show: bool,
    /// g_app_info_supports_files or g_app_info_supports_uris: Exec takes %f, %F, %u or %U.
    pub opens_files: bool,
}

/// GIO's desktop-file registry over explicit directories, read once when built; the first
/// config directory is the user one that receives mimeapps.list writes.
pub struct DesktopAppRegistry {
    lookup: AppLookup,
    desktops: Vec<String>,
    languages: Vec<String>,
    user_config: Option<std::path::PathBuf>,
}

impl DesktopAppRegistry {
    pub fn new(directories: &DesktopDirectories) -> Self {
        let languages = crate::localization::MessageLanguages::from_environment()
            .map(|languages| languages.names().to_vec())
            .unwrap_or_default();
        Self {
            lookup: AppLookup::new(directories),
            desktops: directories.desktops.clone(),
            languages,
            user_config: directories.config.first().cloned(),
        }
    }

    fn application(&self, app: DesktopApp) -> Option<DesktopApplication> {
        Some(DesktopApplication {
            should_show: app.should_show(&self.desktops),
            opens_files: app
                .exec
                .as_deref()
                .is_some_and(|exec| FILE_FIELD_CODES.iter().any(|code| exec.contains(code))),
            executable: app.binary(),
            name: app
                .localized_name(&self.languages)
                .filter(|name| !name.is_empty())?,
            icon: app.icon,
            id: app.id,
        })
    }

    /// g_app_info_get_all: every loadable entry, a higher-priority directory masking an id.
    pub fn applications(&self) -> Vec<DesktopApplication> {
        let mut seen = std::collections::BTreeSet::new();
        let mut applications = Vec::new();
        for dir in &self.lookup.dirs {
            for (id, path) in &dir.apps {
                if !seen.insert(id.clone()) {
                    continue;
                }
                if let Some(app) = DesktopApp::load(id, path).and_then(|app| self.application(app))
                {
                    applications.push(app);
                }
            }
        }
        applications
    }

    /// Launch an installed desktop entry without inventing a file/URI argument. Desktop Exec
    /// quoting/field codes, terminal wrapping and child reaping share the URI launch path.
    pub fn launch_application(
        &self,
        id: &str,
        environment: &UriLaunchEnvironment,
    ) -> Result<(), UriLaunchError> {
        let app = self
            .lookup
            .get_app(id)
            .ok_or_else(|| UriLaunchError::InvalidDesktopEntry(id.into()))?;
        launch_app_optional(&app, None, environment)
    }

    /// g_app_info_get_default_for_type with must_support_uris false.
    pub fn default_for_type(&self, content_type: &str) -> Option<String> {
        self.lookup
            .default_for_type(content_type, false)
            .map(|app| app.id)
    }

    /// g_app_info_get_recommended_for_type: loadable ids associated with the type itself.
    pub fn recommended_for_type(&self, content_type: &str) -> Vec<String> {
        self.loadable(self.lookup.desktop_ids_for_type(content_type, false))
    }

    /// g_app_info_get_fallback_for_type: ids for the type and its parents, minus recommended.
    pub fn fallback_for_type(&self, content_type: &str) -> Vec<String> {
        let recommended = self.lookup.desktop_ids_for_type(content_type, false);
        let all = self.lookup.desktop_ids_for_type(content_type, true);
        self.loadable(
            all.into_iter()
                .filter(|id| !recommended.contains(id))
                .collect(),
        )
    }

    fn loadable(&self, ids: Vec<String>) -> Vec<String> {
        ids.into_iter()
            .filter(|id| self.lookup.get_app(id).is_some())
            .collect()
    }

    /// g_app_info_set_as_last_used_for_type: the id leads Added Associations and leaves Removed
    /// ones in the atomically replaced user mimeapps.list; this registry keeps its old index.
    pub fn set_as_last_used_for_type(&self, id: &str, content_type: &str) -> std::io::Result<()> {
        let Some(directory) = &self.user_config else {
            return Err(std::io::ErrorKind::NotFound.into());
        };
        if self.lookup.get_app(id).is_none() || content_type.is_empty() {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        let path = directory.join(MIMEAPPS_FILE);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(error),
        };
        let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
        let mut added = vec![id.to_owned()];
        added.extend(
            key_file_line_list(&lines, ADDED_ASSOCIATIONS_GROUP, content_type)
                .into_iter()
                .filter(|existing| existing != id),
        );
        set_key_file_line(
            &mut lines,
            ADDED_ASSOCIATIONS_GROUP,
            content_type,
            Some(&added),
        );
        let removed: Vec<String> =
            key_file_line_list(&lines, REMOVED_ASSOCIATIONS_GROUP, content_type)
                .into_iter()
                .filter(|existing| existing != id)
                .collect();
        let removed = (!removed.is_empty()).then_some(removed.as_slice());
        set_key_file_line(
            &mut lines,
            REMOVED_ASSOCIATIONS_GROUP,
            content_type,
            removed,
        );
        let mut text = lines.join("\n");
        text.push('\n');
        std::fs::create_dir_all(directory)?;
        let temporary = directory.join(format!(".{MIMEAPPS_FILE}.{}", std::process::id()));
        std::fs::write(&temporary, text)?;
        std::fs::rename(&temporary, &path)
    }
}

// The line range of a key-file group's entries, after its header.
fn key_file_group_range(lines: &[String], group: &str) -> Option<std::ops::Range<usize>> {
    let header = format!("[{group}]");
    let start = lines.iter().position(|line| line.trim() == header)? + 1;
    let end = lines[start..]
        .iter()
        .position(|line| line.trim_start().starts_with('['))
        .map_or(lines.len(), |offset| start + offset);
    Some(start..end)
}

fn key_file_line_index(lines: &[String], group: &str, key: &str) -> Option<usize> {
    key_file_group_range(lines, group)?.find(|&index| {
        lines[index]
            .split_once('=')
            .is_some_and(|(name, _)| name.trim() == key)
    })
}

fn key_file_line_list(lines: &[String], group: &str, key: &str) -> Vec<String> {
    key_file_line_index(lines, group, key)
        .and_then(|index| {
            lines[index]
                .split_once('=')
                .map(|(_, value)| value.trim_start())
        })
        .map_or_else(Vec::new, |value| key_file_strings(value, true))
}

// Replaces, inserts or (for None) removes one list entry, creating the group when needed.
fn set_key_file_line(lines: &mut Vec<String>, group: &str, key: &str, list: Option<&[String]>) {
    let existing = key_file_line_index(lines, group, key);
    let Some(list) = list else {
        if let Some(index) = existing {
            lines.remove(index);
        }
        return;
    };
    let mut line = format!("{key}=");
    for id in list {
        line.push_str(id);
        line.push(';');
    }
    if let Some(index) = existing {
        lines[index] = line;
    } else if let Some(range) = key_file_group_range(lines, group) {
        let end = (range.start..range.end)
            .rev()
            .find(|&index| !lines[index].trim().is_empty())
            .map_or(range.start, |index| index + 1);
        lines.insert(end, line);
    } else {
        if lines.last().is_some_and(|last| !last.trim().is_empty()) {
            lines.push(String::new());
        }
        lines.push(format!("[{group}]"));
        lines.push(line);
    }
}

/// What GIO's launch context passes to a launched application's environment.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UriLaunchEnvironment {
    pub display: Option<String>,
    pub parent: Option<UriParent>,
}

// GLib expand_macro: %u/%U pass a local path unless X-GIO-NoFuse or an anchor; %f/%F only paths.
fn expand_exec(app: &DesktopApp, exec: &str, uri: &str) -> Result<Vec<String>, UriLaunchError> {
    expand_exec_optional(app, exec, Some(uri))
}

fn expand_exec_optional(
    app: &DesktopApp,
    exec: &str,
    uri: Option<&str>,
) -> Result<Vec<String>, UriLaunchError> {
    let used = std::cell::Cell::new(false);
    let expand_single = |macro_: char| -> Option<String> {
        let uri = uri?;
        match macro_ {
            'u' | 'U' => Some(shell_quote(uri)),
            _ => file_uri_path(uri).map(|path| shell_quote(&path.to_string_lossy())),
        }
    };
    let expand = |macro_: char, output: &mut String| {
        let force = !app.no_fuse && matches!(macro_, 'u' | 'U');
        let expanded = match macro_ {
            'u' | 'U' | 'f' | 'F' if used.get() => None,
            'u' | 'U' | 'f' | 'F' => {
                used.set(true);
                if force && uri.is_some_and(|uri| !uri.contains('#')) {
                    expand_single('f').or_else(|| expand_single(macro_))
                } else {
                    expand_single(macro_)
                }
            }
            'i' => app
                .icon
                .as_deref()
                .map(|icon| format!("--icon {}", shell_quote(icon))),
            'c' => app.name.as_deref().map(shell_quote),
            'k' => Some(shell_quote(&app.path.to_string_lossy())),
            '%' => Some("%".to_owned()),
            _ => None,
        };
        output.push_str(expanded.as_deref().unwrap_or(""));
    };
    let mut line = String::new();
    let mut characters = exec.chars().peekable();
    while let Some(character) = characters.next() {
        match (character, characters.peek().copied()) {
            ('%', Some(macro_)) => {
                characters.next();
                expand(macro_, &mut line);
            }
            (character, _) => line.push(character),
        }
    }
    if !used.get() {
        line.push(' ');
        expand('f', &mut line);
    }
    shell_parse_argv(&line)
        .map_err(|_| UriLaunchError::InvalidDesktopEntry(app.path.clone()))
}

/// Spawns the application (or activates it over D-Bus) for one URI; the child is reaped on a
/// helper thread, as GLib's child watch does.
fn launch_app(
    app: &DesktopApp,
    uri: &str,
    environment: &UriLaunchEnvironment,
) -> Result<(), UriLaunchError> {
    launch_app_optional(app, Some(uri), environment)
}

fn launch_app_optional(
    app: &DesktopApp,
    uri: Option<&str>,
    environment: &UriLaunchEnvironment,
) -> Result<(), UriLaunchError> {
    if app.dbus_activatable {
        if let Some(name) = app.id.strip_suffix(DESKTOP_SUFFIX) {
            return activate_over_bus_optional(name, uri);
        }
    }
    let exec = app
        .exec
        .as_deref()
        .ok_or_else(|| UriLaunchError::InvalidDesktopEntry(app.path.clone()))?;
    let mut argv = match uri {
        Some(uri) => expand_exec(app, exec, uri)?,
        None => expand_exec_optional(app, exec, None)?,
    };
    if app.terminal {
        let (terminal, flag) = TERMINALS
            .iter()
            .find_map(|(name, flag)| find_program(name).map(|path| (path, flag)))
            .ok_or_else(|| UriLaunchError::InvalidDesktopEntry(app.path.clone()))?;
        let mut prefix = vec![terminal.to_string_lossy().into_owned()];
        prefix.extend(flag.map(str::to_owned));
        prefix.append(&mut argv);
        argv = prefix;
    }
    let executable = argv
        .first()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| UriLaunchError::InvalidDesktopEntry(app.path.clone()))?;
    let mut command = std::process::Command::new(executable);
    command
        .args(&argv[1..])
        .env(LAUNCHED_DESKTOP_FILE_ENVIRONMENT, &app.path);
    if let Some(display) = &environment.display {
        command.env(DISPLAY_ENVIRONMENT, display);
    }
    if let Some(parent) = environment
        .parent
        .as_ref()
        .filter(|parent| !parent.as_str().is_empty())
    {
        command.env(PARENT_WINDOW_ENVIRONMENT, parent.as_str());
    }
    if let Some(directory) = &app.working_directory {
        command.current_dir(directory);
    }
    spawn_and_reap(command)
}

/// Launch a user-entered command with shell-style argument quoting, without executing a shell.
/// Shell operators, substitutions and redirects are ordinary arguments. Display context and
/// child reaping use the same path as desktop-entry application launches.
pub fn launch_command_line(
    command: &str,
    environment: &UriLaunchEnvironment,
) -> Result<(), UriLaunchError> {
    const MAX_COMMAND_BYTES: usize = 8192;
    if command.len() > MAX_COMMAND_BYTES || command.contains('\0') {
        return Err(UriLaunchError::InvalidCommand);
    }
    let argv = shell_parse_argv(command).map_err(|_| UriLaunchError::InvalidCommand)?;
    let program = argv
        .first()
        .filter(|program| !program.is_empty())
        .ok_or(UriLaunchError::InvalidCommand)?;
    let mut command = std::process::Command::new(program);
    command.args(&argv[1..]);
    if let Some(display) = &environment.display {
        command.env(DISPLAY_ENVIRONMENT, display);
    }
    spawn_and_reap(command)
}

fn spawn_and_reap(mut command: std::process::Command) -> Result<(), UriLaunchError> {
    let mut child = command.spawn().map_err(UriLaunchError::Io)?;
    std::thread::Builder::new()
        .name("hex-uri-reaper".to_owned())
        .spawn(move || {
            let _ = child.wait();
        })
        .map_err(UriLaunchError::Io)?;
    Ok(())
}

// org.freedesktop.Application.Open on the well-known name; the object path replaces '.' with
// '/' and '-' with '_'. GLib sends it without awaiting the reply.
fn activate_over_bus_optional(name: &str, uri: Option<&str>) -> Result<(), UriLaunchError> {
    let path = format!("/{}", name.replace('.', "/").replace('-', "_"));
    let mut bus = DesktopBusConnection::connect_session()?;
    let mut body = Vec::new();
    if let Some(uri) = uri {
        body.push(BusValue::Array {
            element_signature: "s".into(),
            values: vec![BusValue::String(uri.into())],
        });
    }
    body.push(BusValue::Array {
        element_signature: "{sv}".into(),
        values: Vec::new(),
    });
    let mut call = BusMessage::new(BusMessageKind::MethodCall, body);
    call.destination = Some(name.to_owned());
    call.path = Some(path);
    call.interface = Some(APPLICATION_INTERFACE.to_owned());
    call.member = Some(if uri.is_some() { "Open" } else { "Activate" }.to_owned());
    bus.send(call)?;
    Ok(())
}

/// g_app_info_launch_default_for_uri without the portal fallback: Ok(false) when no installed
/// application handles the URI's scheme or file content type.
pub fn launch_default_for_uri(
    uri: &str,
    directories: &DesktopDirectories,
    environment: &UriLaunchEnvironment,
) -> Result<bool, UriLaunchError> {
    let lookup = AppLookup::new(directories);
    match lookup.default_for_uri(uri) {
        Some(app) => launch_app(&app, uri, environment).map(|()| true),
        None => Ok(false),
    }
}

// glib_should_use_portal: GIO_USE_PORTALS=1, a Flatpak sandbox or a Snap environment.
fn should_use_portal() -> bool {
    std::env::var(PORTAL_ENVIRONMENT).is_ok_and(|value| value.starts_with('1'))
        || std::path::Path::new(FLATPAK_INFO_FILE).exists()
        || std::env::var_os(SNAP_ENVIRONMENT).is_some()
}

fn validate_uri(uri: &str) -> Result<(), UriLaunchError> {
    let valid = uri.split_once(':').is_some_and(|(scheme, _)| {
        scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'-' | b'.'))
    });
    if valid && !uri.contains('\0') {
        Ok(())
    } else {
        Err(UriLaunchError::InvalidUri)
    }
}

// The local default handler first; on failure a sandboxed process asks the OpenURI portal,
// which succeeds once the request is accepted.
fn launch_default(
    uri: &str,
    environment: UriLaunchEnvironment,
) -> Result<UriLaunchFuture, UriLaunchError> {
    // GLib finds no handler for an invalid URI and still asks the portal with it.
    let local = validate_uri(uri).and_then(|()| {
        launch_default_for_uri(uri, &DesktopDirectories::from_environment(), &environment)
    });
    match local {
        Ok(true) => return Ok(UriLaunchFuture::ready(Ok(UriLaunchResponse::Success))),
        Ok(false) if !should_use_portal() => return Err(UriLaunchError::NoDefaultHandler),
        Err(error) if !should_use_portal() => return Err(error),
        _ => {}
    }
    let mut request = UriLaunchRequest::forwarded(uri)?.with_response_wait(false);
    if let Some(parent) = environment.parent {
        request = request.with_parent(parent);
    }
    request.launch()
}

/// gtk_show_uri: the launch context's display is the screen's (else the inherited DISPLAY); the
/// timestamp joins that context. Local launches return an already finished future.
pub fn show_uri(
    screen: Option<&crate::gdk_desktop::GdkScreen>,
    uri: &str,
    timestamp: u32,
) -> Result<UriLaunchFuture, UriLaunchError> {
    let display = screen
        .map(|screen| {
            let context = crate::gdk_desktop::GdkAppLaunchContext::for_display(screen.display())
                .map_err(UriLaunchError::Display)?;
            context
                .set_screen(Some(screen))
                .map_err(UriLaunchError::Display)?;
            context.set_timestamp(timestamp);
            Ok::<_, UriLaunchError>(context.launch_display_name())
        })
        .transpose()?;
    launch_default(
        uri,
        UriLaunchEnvironment {
            display,
            parent: None,
        },
    )
}

/// gtk_show_uri_on_window: the parent's display and exported x11 handle (DISPLAY, PARENT_WINDOW_ID)
/// go to the launch; with a parent the call always starts and the future carries the outcome.
pub fn show_uri_on_window(
    parent: Option<&crate::window::Window>,
    uri: &str,
    timestamp: u32,
) -> Result<UriLaunchFuture, UriLaunchError> {
    let mut environment = UriLaunchEnvironment::default();
    if let Some(parent) = parent {
        let widget = parent.widget();
        if widget.is_destroyed() {
            return Err(UriLaunchError::StaleParent);
        }
        // An unrealized parent keeps the inherited display, as GTK's default display; a
        // realized parent without a live display cannot name the launch display.
        environment.parent = Some(match widget.get_window() {
            Some(native) => {
                let display = widget
                    .get_display()
                    .map_err(|_| UriLaunchError::StaleParent)?;
                let context = crate::gdk_desktop::GdkAppLaunchContext::for_display(&display)
                    .map_err(UriLaunchError::Display)?;
                context.set_timestamp(timestamp);
                environment.display = Some(context.launch_display_name());
                UriParent::x11(&native)?
            }
            None => UriParent::unrealized_x11(),
        });
    }
    let exported = environment.parent.is_some();
    match launch_default(uri, environment) {
        // GTK launches asynchronously once the parent is exported: failures reach the future.
        Err(error) if exported => Ok(UriLaunchFuture::ready(Err(error))),
        launched => launched,
    }
}

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn shell_parse_argv(command: &str) -> Result<Vec<String>, ()> {
    let mut words = Vec::new();
    let mut current: Option<String> = None;
    let mut characters = command.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            ' ' | '\t' | '\n' => words.extend(current.take()),
            '#' if current.is_none() => {
                for skipped in characters.by_ref() {
                    if skipped == '\n' {
                        break;
                    }
                }
            }
            '\'' => {
                let word = current.get_or_insert_with(String::new);
                loop {
                    match characters.next() {
                        Some('\'') => break,
                        Some(quoted) => word.push(quoted),
                        None => return Err(()),
                    }
                }
            }
            '"' => {
                let word = current.get_or_insert_with(String::new);
                loop {
                    match characters.next() {
                        Some('"') => break,
                        Some('\\') => match characters.next() {
                            Some(escaped @ ('"' | '\\' | '$' | '`')) => word.push(escaped),
                            Some('\n') => {}
                            Some(other) => {
                                word.push('\\');
                                word.push(other);
                            }
                            None => return Err(()),
                        },
                        Some(quoted) => word.push(quoted),
                        None => return Err(()),
                    }
                }
            }
            '\\' => match characters.next() {
                Some('\n') => {}
                Some(escaped) => current.get_or_insert_with(String::new).push(escaped),
                None => return Err(()),
            },
            other => current.get_or_insert_with(String::new).push(other),
        }
    }
    words.extend(current);
    if words.is_empty() {
        return Err(());
    }
    Ok(words)
}
