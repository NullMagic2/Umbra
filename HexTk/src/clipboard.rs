//! Module: hex_toolkit.clipboard
//! Purpose: Share display-qualified clipboards with local providers and native futures.
//! Created: 2026-10-27
//! Architecture: A runtime owns clipboard identities and caller-thread providers; the X11
//! adapter uses the selection worker, with direct/INCR transfers never on the UI thread.
//! Providers stay lazy natively: the worker defers each request to a UI-thread task that runs
//! the provider's get callback, and reports selection loss so the clear callback runs at once.
//! Owner-event dispatch uses a run-first class and ordered callbacks.
//! Provenance: GTK3.24.52 gtkclipboard.c/gtkselection.c, LGPL-2.0-or-later.

use crate::context::{ContextError, MainContext, WeakMainContext};
use crate::gdk_desktop::GdkDisplay;
use crate::image::ImagePixels;
use crate::selection_data::{
    SELECTION_PNG, SelectionByteOrder, SelectionData, SelectionFormat, SelectionTarget,
    SelectionTargetEntry, SelectionTextLocale, SelectionUriError, SelectionUriService,
};
use crate::signal::{HandlerId, Signal};
use crate::x11::{X11Atom, X11AtomName};
use crate::x11_selection::{
    X11SelectionDeferredRequest, X11SelectionLargeTarget, X11SelectionNotice, X11SelectionOffer,
    X11SelectionOperation, X11SelectionPayload, X11SelectionReply, X11SelectionStoreOutcome,
    X11SelectionStoreTargets, X11SelectionWorker,
};
use std::any::Any;
use std::cell::{Cell, RefCell};
use std::future::Future;
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

pub const CLIPBOARD_TIMEOUT: Duration = Duration::from_secs(30);
/// gtk_clipboard_store waits this long for the clipboard manager.
pub const CLIPBOARD_STORE_TIMEOUT: Duration = Duration::from_secs(10);
const CLIPBOARD_WAIT_QUANTUM: Duration = Duration::from_millis(1);
const CLIPBOARD_SELECTION_NAME: &str = "CLIPBOARD";
/// Socket timeout of a native display's selection connection.
const CLIPBOARD_SOCKET_TIMEOUT: Duration = Duration::from_secs(5);
/// GTK's clipboard widget is a 1x1 unmapped window; the selection worker owns one like it.
const CLIPBOARD_WINDOW_EXTENT: u16 = 1;
/// Server times wrap; a time less than half the range behind another counts as older.
const CLIPBOARD_TIME_HALF_RANGE: u32 = 1 << (u32::BITS - 1);
/// GTK request_image order; each target is tried only after the previous one yields no image.
const CLIPBOARD_IMAGE_REQUEST_TARGETS: [&str; 4] =
    [SELECTION_PNG, "image/jpeg", "image/gif", "image/bmp"];
const CLIPBOARD_TEXT_REQUEST_TARGETS: [&str; 4] = [
    crate::selection_data::SELECTION_TEXT_UTF8,
    crate::selection_data::SELECTION_UTF8,
    crate::selection_data::SELECTION_COMPOUND_TEXT,
    crate::selection_data::SELECTION_STRING,
];

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ClipboardError {
    Closed,
    Unavailable,
    InvalidValue,
    Stale,
    Timeout,
    Codec(String),
    Native(String),
    Context(String),
}

impl std::fmt::Display for ClipboardError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "clipboard: {self:?}")
    }
}

impl std::error::Error for ClipboardError {}

pub type ClipboardFuture<T> = Pin<Box<dyn Future<Output = Result<T, ClipboardError>>>>;
/// gtk_clipboard_set_with_data's get_func: converts the requested target, given the info of
/// its target entry.
pub type ClipboardGet =
    Rc<dyn Fn(&Clipboard, &SelectionTarget, u32) -> Result<SelectionData, ClipboardError>>;
pub type ClipboardClear = Rc<dyn Fn(&Clipboard)>;

/// Lazy provider handed to a backend claim. get converts one advertised target on the UI
/// thread when a requestor asks for it; lost runs when another client takes the selection.
#[derive(Clone)]
pub struct ClipboardServer {
    pub targets: Vec<SelectionTarget>,
    pub get: Rc<dyn Fn(&SelectionTarget) -> Result<SelectionData, ClipboardError>>,
    pub lost: Rc<dyn Fn()>,
}

pub trait ClipboardBackend {
    /// Return true only while actual selection-owner events for this display are
    /// routed through the owning ClipboardRuntime. This authorizes target caching.
    fn supports_owner_change_notifications(&self, _display: &GdkDisplay) -> bool {
        false
    }

    fn owns(&self, _selection: SelectionTarget) -> ClipboardFuture<bool> {
        Box::pin(async { Err(ClipboardError::Unavailable) })
    }

    fn claim(&self, selection: SelectionTarget, server: ClipboardServer) -> ClipboardFuture<bool>;

    fn release(&self, selection: SelectionTarget) -> ClipboardFuture<()>;

    /// Advertise SAVE_TARGETS for an owned selection at once; None withdraws it.
    fn set_store_targets(
        &self,
        selection: SelectionTarget,
        targets: Option<Vec<SelectionTarget>>,
    ) -> ClipboardFuture<()>;

    fn request(
        &self,
        selection: SelectionTarget,
        target: SelectionTarget,
    ) -> ClipboardFuture<SelectionData>;

    fn targets(&self, selection: SelectionTarget) -> ClipboardFuture<Vec<SelectionTarget>>;

    /// Hand CLIPBOARD to the manager; an empty list lets the manager choose from TARGETS.
    fn store(&self, targets: Vec<SelectionTarget>) -> ClipboardFuture<()>;
}

/// One native claim: the worker offer and the provider that answers its deferred targets.
struct ServedClaim {
    selection: X11Atom,
    offer: Arc<X11SelectionOffer>,
    targets: Vec<(X11Atom, SelectionTarget)>,
    server: ClipboardServer,
}

struct X11BackendState {
    worker: X11SelectionWorker,
    timestamp: Rc<dyn Fn() -> u32>,
    context: WeakMainContext,
    claims: RefCell<Vec<ServedClaim>>,
    serving: Cell<bool>,
    last_times: RefCell<Vec<(X11Atom, u32)>>,
}

/// The first claim starts a serving task on the context (weak both ways, ending with the
/// worker); once the context is dropped, claims fail with a context error.
#[derive(Clone)]
pub struct X11ClipboardBackend(Rc<X11BackendState>);

impl X11ClipboardBackend {
    pub fn new(
        context: MainContext,
        worker: X11SelectionWorker,
        timestamp: Rc<dyn Fn() -> u32>,
    ) -> Self {
        Self(Rc::new(X11BackendState {
            worker,
            timestamp,
            context: context.downgrade(),
            claims: RefCell::new(Vec::new()),
            serving: Cell::new(false),
            last_times: RefCell::new(Vec::new()),
        }))
    }

    /// The backend of an open native display: a selection worker on its own connection to the
    /// display's server (with its Xauthority cookie) owning a 1x1 unmapped window.
    pub fn connect(
        context: MainContext,
        display: &GdkDisplay,
        timestamp: Rc<dyn Fn() -> u32>,
    ) -> Result<Self, ClipboardError> {
        display
            .native_display()
            .ok_or(ClipboardError::Unavailable)?;
        let name = display.name().to_owned();
        let address = crate::x11::X11Display::parse(&name).map_err(native)?;
        let cookie = crate::toolkit_init::xauthority_cookie(&name);
        let worker = X11SelectionWorker::with_factory(move || {
            let mut connection = crate::x11::X11Connection::connect(
                address,
                cookie.as_ref(),
                CLIPBOARD_SOCKET_TIMEOUT,
            )?;
            let geometry = crate::x11::X11WindowGeometry {
                x: 0,
                y: 0,
                width: CLIPBOARD_WINDOW_EXTENT,
                height: CLIPBOARD_WINDOW_EXTENT,
            };
            let (window, _) =
                connection.create_window(geometry, crate::x11::X11EventMask::PROPERTY_CHANGED)?;
            crate::x11_selection::X11SelectionSession::new(connection, window)
        })
        .map_err(native)?;
        Ok(Self::new(context, worker, timestamp))
    }

    async fn operation(
        &self,
        operation: X11SelectionOperation,
    ) -> Result<X11SelectionReply, ClipboardError> {
        self.0
            .worker
            .submit(operation)
            .map_err(native)?
            .await
            .map_err(native)
    }

    // clipboard_get_timestamp: the current event time, else the server time; never older than
    // the last time used for the selection, accounting for wraparound.
    async fn time(&self, selection: X11Atom) -> Result<u32, ClipboardError> {
        let mut time = match (self.0.timestamp)() {
            crate::gdk_desktop::GDK_CURRENT_TIME => self.server_time().await?,
            time => time,
        };
        let mut last_times = self.0.last_times.borrow_mut();
        match last_times.iter_mut().find(|(known, _)| *known == selection) {
            Some((_, last)) => {
                let behind = last.wrapping_sub(time);
                if behind != 0 && behind < CLIPBOARD_TIME_HALF_RANGE {
                    time = *last;
                }
                *last = time;
            }
            None => last_times.push((selection, time)),
        }
        Ok(time)
    }

    async fn server_time(&self) -> Result<u32, ClipboardError> {
        match self.operation(X11SelectionOperation::ServerTime).await? {
            X11SelectionReply::ServerTime(time) => Ok(time),
            _ => Err(ClipboardError::Unavailable),
        }
    }

    async fn atom(&self, target: &SelectionTarget) -> Result<X11Atom, ClipboardError> {
        let name = X11AtomName::new(target.name().as_bytes().to_vec()).map_err(native)?;
        match self
            .operation(X11SelectionOperation::InternAtom(name))
            .await?
        {
            X11SelectionReply::Atom(atom) => Ok(atom),
            _ => Err(ClipboardError::Unavailable),
        }
    }

    async fn atoms(&self, targets: &[SelectionTarget]) -> Result<Vec<X11Atom>, ClipboardError> {
        let mut atoms = Vec::with_capacity(targets.len());
        for target in targets {
            atoms.push(self.atom(target).await?);
        }
        Ok(atoms)
    }

    async fn name(
        &self,
        operation: X11SelectionOperation,
    ) -> Result<SelectionTarget, ClipboardError> {
        match self.operation(operation).await? {
            X11SelectionReply::AtomName(name) => target(
                std::str::from_utf8(name.as_bytes()).map_err(|_| ClipboardError::InvalidValue)?,
            ),
            _ => Err(ClipboardError::Unavailable),
        }
    }

    fn start_serving(&self) -> Result<(), ClipboardError> {
        if self.0.serving.get() {
            return Ok(());
        }
        let context = live_context(&self.0.context)?;
        self.0.serving.set(true);
        let notices = self.0.worker.notices();
        let backend = Rc::downgrade(&self.0);
        context.spawn_local(async move {
            while let Some(notice) = notices.next().await {
                let Some(state) = backend.upgrade() else {
                    return;
                };
                let backend = X11ClipboardBackend(state);
                match notice {
                    X11SelectionNotice::Request(request) => backend.answer(request).await,
                    X11SelectionNotice::Cleared { selection, offer } => {
                        backend.lost(selection, &offer)
                    }
                }
            }
        });
        Ok(())
    }

    // Runs the provider for each deferred target, like a GTK selection-get; a failed or empty
    // conversion is left out, which the worker reports as a refusal.
    async fn answer(&self, request: X11SelectionDeferredRequest) {
        let claim = self
            .0
            .claims
            .borrow()
            .iter()
            .find(|claim| Arc::ptr_eq(&claim.offer, &request.offer))
            .map(|claim| (claim.targets.clone(), claim.server.clone()));
        let mut values = Vec::new();
        if let Some((targets, server)) = claim {
            for atom in &request.targets {
                let Some((_, name)) = targets.iter().find(|(known, _)| known == atom) else {
                    continue;
                };
                let Ok(data) = (server.get)(name) else {
                    continue;
                };
                if let Ok(value) = self.large_target(*atom, &data).await {
                    values.push(value);
                }
            }
        }
        let serial = request.serial;
        let _ = self
            .operation(X11SelectionOperation::Answer { serial, values })
            .await;
    }

    async fn large_target(
        &self,
        target: X11Atom,
        data: &SelectionData,
    ) -> Result<X11SelectionLargeTarget, ClipboardError> {
        let (Some(datatype), Some(format), Some(payload)) =
            (data.data_type(), data.format(), data.data())
        else {
            return Err(ClipboardError::Unavailable);
        };
        if data.get_length() < 0 {
            return Err(ClipboardError::Unavailable);
        }
        let payload = X11SelectionPayload::new(format, payload).map_err(native)?;
        Ok(X11SelectionLargeTarget {
            target,
            property_type: self.atom(datatype).await?,
            data: payload,
        })
    }

    fn lost(&self, selection: X11Atom, offer: &Arc<X11SelectionOffer>) {
        let lost = {
            let mut claims = self.0.claims.borrow_mut();
            let index = claims
                .iter()
                .position(|claim| claim.selection == selection && Arc::ptr_eq(&claim.offer, offer));
            index.map(|index| claims.remove(index))
        };
        if let Some(claim) = lost {
            (claim.server.lost)();
        }
    }
}

impl ClipboardBackend for X11ClipboardBackend {
    fn owns(&self, selection: SelectionTarget) -> ClipboardFuture<bool> {
        let backend = self.clone();
        Box::pin(async move {
            let atom = backend.atom(&selection).await?;
            match backend.operation(X11SelectionOperation::Owns(atom)).await? {
                X11SelectionReply::Owns(owned) => Ok(owned),
                _ => Err(ClipboardError::Unavailable),
            }
        })
    }

    fn claim(&self, selection: SelectionTarget, server: ClipboardServer) -> ClipboardFuture<bool> {
        let backend = self.clone();
        Box::pin(async move {
            let selection = backend.atom(&selection).await?;
            let atoms = backend.atoms(&server.targets).await?;
            let offer = Arc::new(X11SelectionOffer::new_deferred(atoms.clone()).map_err(native)?);
            backend.start_serving()?;
            let time_ms = backend.time(selection).await?;
            let pending = backend
                .0
                .worker
                .submit(X11SelectionOperation::Claim {
                    selection,
                    offer: offer.clone(),
                    time_ms,
                })
                .map_err(native)?;
            // A refused acquisition (an older time than the current one) is FALSE, as in GTK.
            let reply = match pending.await {
                Err(crate::x11_selection::X11SelectionError::Invalid(_)) => return Ok(false),
                reply => reply.map_err(native)?,
            };
            let X11SelectionReply::Claimed(report) = reply else {
                return Err(ClipboardError::Unavailable);
            };
            if report.confirmed {
                let targets = atoms.into_iter().zip(server.targets.clone()).collect();
                let mut claims = backend.0.claims.borrow_mut();
                claims.retain(|claim| claim.selection != selection);
                claims.push(ServedClaim {
                    selection,
                    offer,
                    targets,
                    server,
                });
            }
            Ok(report.confirmed)
        })
    }

    fn release(&self, selection: SelectionTarget) -> ClipboardFuture<()> {
        let backend = self.clone();
        Box::pin(async move {
            let selection = backend.atom(&selection).await?;
            match backend
                .operation(X11SelectionOperation::ReleaseOwned(selection))
                .await?
            {
                X11SelectionReply::ReleasedOwned(_) => {
                    let mut claims = backend.0.claims.borrow_mut();
                    claims.retain(|claim| claim.selection != selection);
                    Ok(())
                }
                _ => Err(ClipboardError::Unavailable),
            }
        })
    }

    fn set_store_targets(
        &self,
        selection: SelectionTarget,
        targets: Option<Vec<SelectionTarget>>,
    ) -> ClipboardFuture<()> {
        let backend = self.clone();
        Box::pin(async move {
            let selection = backend.atom(&selection).await?;
            let targets = match targets {
                Some(targets) => Some(store_policy(backend.atoms(&targets).await?)),
                None => None,
            };
            match backend
                .operation(X11SelectionOperation::SetStoreTargets { selection, targets })
                .await?
            {
                X11SelectionReply::StoreTargetsSet(_) => Ok(()),
                _ => Err(ClipboardError::Unavailable),
            }
        })
    }

    fn request(
        &self,
        selection: SelectionTarget,
        target: SelectionTarget,
    ) -> ClipboardFuture<SelectionData> {
        let backend = self.clone();
        Box::pin(async move {
            let selection_atom = backend.atom(&selection).await?;
            let target_atom = backend.atom(&target).await?;
            let pending = backend
                .0
                .worker
                .submit(X11SelectionOperation::Read {
                    selection: selection_atom,
                    target: target_atom,
                    time_ms: backend.time(selection_atom).await?,
                    timeout: CLIPBOARD_TIMEOUT,
                })
                .map_err(native)?;
            let value = match pending.await.map_err(clipboard_read_error)? {
                X11SelectionReply::Value(value) => value,
                _ => return Err(ClipboardError::Unavailable),
            };
            let datatype = backend
                .name(X11SelectionOperation::AtomName(value.property_type))
                .await?;
            let format = match value.format {
                8 => SelectionFormat::Bits8,
                16 => SelectionFormat::Bits16,
                32 => SelectionFormat::Bits32,
                _ => return Err(ClipboardError::InvalidValue),
            };
            let mut data = SelectionData::new(selection, target);
            data.set(datatype, format, &value.bytes);
            Ok(data)
        })
    }

    fn targets(&self, selection: SelectionTarget) -> ClipboardFuture<Vec<SelectionTarget>> {
        let backend = self.clone();
        Box::pin(async move {
            let data = backend.request(selection, target("TARGETS")?).await?;
            let ids = data.targets(SelectionByteOrder::Little).map_err(codec)?;
            let mut result = Vec::new();
            for id in ids {
                result.push(backend.name(X11SelectionOperation::AtomNameId(id)).await?);
            }
            Ok(result)
        })
    }

    fn store(&self, targets: Vec<SelectionTarget>) -> ClipboardFuture<()> {
        let backend = self.clone();
        Box::pin(async move {
            let targets = store_policy(backend.atoms(&targets).await?);
            let clipboard = backend.atom(&target(CLIPBOARD_SELECTION_NAME)?).await?;
            match backend
                .operation(X11SelectionOperation::Store {
                    time_ms: backend.time(clipboard).await?,
                    timeout: CLIPBOARD_STORE_TIMEOUT,
                    targets,
                })
                .await?
            {
                // Like GTK, a missing manager or a lost selection leaves nothing to store.
                X11SelectionReply::Stored(report)
                    if matches!(
                        report.outcome,
                        X11SelectionStoreOutcome::Acknowledged
                            | X11SelectionStoreOutcome::ManagerAbsent
                            | X11SelectionStoreOutcome::OwnerChanged
                    ) =>
                {
                    Ok(())
                }
                X11SelectionReply::Stored(report) => Err(ClipboardError::Native(format!(
                    "clipboard manager: {:?}",
                    report.outcome
                ))),
                _ => Err(ClipboardError::Unavailable),
            }
        })
    }
}

// GDK writes the SAVE_TARGETS parameter only for a nonempty list.
fn store_policy(targets: Vec<X11Atom>) -> X11SelectionStoreTargets {
    if targets.is_empty() {
        X11SelectionStoreTargets::All
    } else {
        X11SelectionStoreTargets::Selected(targets)
    }
}

// backend serves every display, else each native display gets a timestamped X11 backend on
// first use. Queued clipboard tasks reach these services: the runtime holds the context.
struct RuntimeServices {
    context: WeakMainContext,
    backend: Option<Rc<dyn ClipboardBackend>>,
    timestamp: Rc<dyn Fn() -> u32>,
    native: RefCell<Vec<(GdkDisplay, Rc<dyn ClipboardBackend>)>>,
    uris: SelectionUriService,
    locale: SelectionTextLocale,
}

struct RuntimeInner {
    context: MainContext,
    services: Rc<RuntimeServices>,
    clipboards: RefCell<Vec<Rc<ClipboardInner>>>,
}

#[derive(Clone)]
pub struct ClipboardRuntime(Rc<RuntimeInner>);

#[cfg(target_os = "linux")]
#[derive(Clone)]
pub(crate) struct WaylandClipboardBackend {
    // Selecting text must never replace the wl_data_device clipboard.
    primary: Rc<RefCell<Option<ClipboardServer>>>,
    worker: crate::x11_worker::X11Worker,
    bridge: crate::wayland::WaylandClipboardBridge,
}

#[cfg(target_os = "linux")]
impl WaylandClipboardBackend {
    fn new(
        worker: crate::x11_worker::X11Worker,
        bridge: crate::wayland::WaylandClipboardBridge,
    ) -> Self {
        Self { worker, bridge, primary: Rc::default() }
    }

    async fn sync_worker(&self) {
        if let Ok(fut) = self.worker.submit(crate::x11_worker::X11Operation::Synchronize) {
            let _ = fut.await;
        }
    }

    fn target_to_wayland_mimes(name: &str) -> Vec<String> {
        match name {
            "UTF8_STRING" | "COMPOUND_TEXT" | "TEXT" | "STRING" => vec![
                "text/plain;charset=utf-8".to_owned(),
                "text/plain".to_owned(),
                name.to_owned(),
            ],
            "text/plain;charset=utf-8" => vec![
                "text/plain;charset=utf-8".to_owned(),
                "text/plain".to_owned(),
                "UTF8_STRING".to_owned(),
            ],
            other => vec![other.to_owned()],
        }
    }

    fn resolve_offer_mime(&self, requested: &str) -> String {
        let mimes = self.bridge.available_mimes();
        for candidate in Self::target_to_wayland_mimes(requested) {
            if mimes.iter().any(|m| m.eq_ignore_ascii_case(&candidate)) {
                return mimes
                    .into_iter()
                    .find(|m| m.eq_ignore_ascii_case(&candidate))
                    .unwrap_or(candidate);
            }
        }
        Self::target_to_wayland_mimes(requested)
            .into_iter()
            .next()
            .unwrap_or_else(|| requested.to_owned())
    }
}

#[cfg(target_os = "linux")]
impl ClipboardBackend for WaylandClipboardBackend {
    fn owns(&self, selection: SelectionTarget) -> ClipboardFuture<bool> {
        if selection.name() == "PRIMARY" {
            let owned = self.primary.borrow().is_some();
            return Box::pin(async move { Ok(owned) });
        }
        let owned = self.bridge.owns_selection();
        Box::pin(async move { Ok(owned) })
    }

    fn claim(&self, selection: SelectionTarget, server: ClipboardServer) -> ClipboardFuture<bool> {
        if selection.name() == "PRIMARY" {
            self.primary.replace(Some(server));
            return Box::pin(async { Ok(true) });
        }
        let backend = self.clone();
        Box::pin(async move {
            let mut entries = std::collections::HashMap::new();
            for tgt in &server.targets {
                if let Ok(data) = (server.get)(tgt) {
                    let Some(raw) = data.data() else {
                        continue;
                    };
                    let bytes = raw.to_vec();
                    let name = tgt.name();
                    for mime in Self::target_to_wayland_mimes(name) {
                        entries.entry(mime).or_insert_with(|| bytes.clone());
                    }
                }
            }
            backend.bridge.set_local_selection(entries);
            backend.sync_worker().await;
            Ok(true)
        })
    }

    fn release(&self, selection: SelectionTarget) -> ClipboardFuture<()> {
        if selection.name() == "PRIMARY" {
            self.primary.take();
            return Box::pin(async { Ok(()) });
        }
        let backend = self.clone();
        Box::pin(async move {
            backend.bridge.release_local_selection();
            backend.sync_worker().await;
            Ok(())
        })
    }

    fn set_store_targets(
        &self,
        _selection: SelectionTarget,
        _targets: Option<Vec<SelectionTarget>>,
    ) -> ClipboardFuture<()> {
        Box::pin(async { Ok(()) })
    }

    fn request(
        &self,
        selection: SelectionTarget,
        target_sel: SelectionTarget,
    ) -> ClipboardFuture<SelectionData> {
        if selection.name() == "PRIMARY" {
            let primary = self.primary.borrow().clone();
            return Box::pin(async move { (primary.ok_or(ClipboardError::Unavailable)?.get)(&target_sel) });
        }
        let backend = self.clone();
        Box::pin(async move {
            backend.sync_worker().await;
            let mime = backend.resolve_offer_mime(target_sel.name());
            let bytes = match backend.bridge.request_read(mime) {
                Ok(local) => local,
                Err(rx) => {
                    backend.sync_worker().await;
                    rx.recv_timeout(CLIPBOARD_TIMEOUT)
                        .ok()
                        .flatten()
                        .ok_or(ClipboardError::Unavailable)?
                }
            };
            let mut data = SelectionData::new(selection, target_sel.clone());
            data.set(target_sel, SelectionFormat::Bits8, &bytes);
            Ok(data)
        })
    }

    fn targets(&self, selection: SelectionTarget) -> ClipboardFuture<Vec<SelectionTarget>> {
        if selection.name() == "PRIMARY" {
            let targets = self.primary.borrow().as_ref().map(|s| s.targets.clone()).unwrap_or_default();
            return Box::pin(async move { Ok(targets) });
        }
        let backend = self.clone();
        Box::pin(async move {
            backend.sync_worker().await;
            let mimes = backend.bridge.available_mimes();
            let mut out = Vec::new();
            let mut has_utf8_text = false;
            for mime in &mimes {
                if mime.eq_ignore_ascii_case("text/plain;charset=utf-8")
                    || mime.eq_ignore_ascii_case("text/plain")
                {
                    has_utf8_text = true;
                }
                if let Ok(sel) = SelectionTarget::new(mime) {
                    if !out.contains(&sel) {
                        out.push(sel);
                    }
                }
            }
            if has_utf8_text {
                for alias in ["UTF8_STRING", "text/plain;charset=utf-8", "STRING"] {
                    if let Ok(sel) = SelectionTarget::new(alias) {
                        if !out.contains(&sel) {
                            out.push(sel);
                        }
                    }
                }
            }
            Ok(out)
        })
    }

    fn store(&self, _targets: Vec<SelectionTarget>) -> ClipboardFuture<()> {
        Box::pin(async { Ok(()) })
    }
}

impl ClipboardRuntime {
    pub fn new(context: MainContext, backend: Rc<dyn ClipboardBackend>) -> Self {
        Self::with_text_locale(context, backend, SelectionTextLocale::default())
    }

    pub fn with_text_locale(
        context: MainContext,
        backend: Rc<dyn ClipboardBackend>,
        locale: SelectionTextLocale,
    ) -> Self {
        let timestamp: Rc<dyn Fn() -> u32> = Rc::new(|| crate::gdk_desktop::GDK_CURRENT_TIME);
        Self::with_services(context, Some(backend), timestamp, locale)
    }

    /// gtk_clipboard_get_for_display's backing: clipboards of an open native display talk to its
    /// X server; timestamp gives the current event time (GDK_CURRENT_TIME asks the server).
    pub fn native(context: MainContext, timestamp: Rc<dyn Fn() -> u32>) -> Self {
        Self::with_services(context, None, timestamp, SelectionTextLocale::default())
    }

    fn with_services(
        context: MainContext,
        backend: Option<Rc<dyn ClipboardBackend>>,
        timestamp: Rc<dyn Fn() -> u32>,
        locale: SelectionTextLocale,
    ) -> Self {
        Self(Rc::new(RuntimeInner {
            services: Rc::new(RuntimeServices {
                context: context.downgrade(),
                backend,
                timestamp,
                native: RefCell::new(Vec::new()),
                uris: SelectionUriService::new(),
                locale,
            }),
            context,
            clipboards: RefCell::new(Vec::new()),
        }))
    }

    // One X11 backend per native display serves all its clipboards.
    fn display_backend(
        &self,
        display: &GdkDisplay,
    ) -> Result<Rc<dyn ClipboardBackend>, ClipboardError> {
        let services = &self.0.services;
        if let Some(backend) = &services.backend {
            return Ok(backend.clone());
        }
        let known = services
            .native
            .borrow()
            .iter()
            .find(|(known, _)| known == display)
            .map(|(_, backend)| backend.clone());
        if let Some(backend) = known {
            return Ok(backend);
        }
        #[cfg(target_os = "linux")]
        let wayland_backend: Option<Rc<dyn ClipboardBackend>> = display
            .native_display()
            .and_then(|native| {
                let worker = native.worker();
                worker
                    .wayland_clipboard()
                    .map(|bridge| Rc::new(WaylandClipboardBackend::new(worker, bridge)) as Rc<dyn ClipboardBackend>)
            });
        #[cfg(not(target_os = "linux"))]
        let wayland_backend: Option<Rc<dyn ClipboardBackend>> = None;
        let backend: Rc<dyn ClipboardBackend> = match wayland_backend {
            Some(backend) => backend,
            None => Rc::new(X11ClipboardBackend::connect(
                self.0.context.clone(),
                display,
                services.timestamp.clone(),
            )?),
        };
        services
            .native
            .borrow_mut()
            .push((display.clone(), backend.clone()));
        Ok(backend)
    }

    pub fn text_locale(&self) -> SelectionTextLocale {
        self.0.services.locale.clone()
    }

    pub fn context(&self) -> MainContext {
        self.0.context.clone()
    }

    /// Dispatches an owner-change event to the known clipboard for its display and selection.
    pub fn handle_owner_change(
        &self,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<(), ClipboardError> {
        let window = event.get_window().ok_or(ClipboardError::InvalidValue)?;
        let selection = owner_change_selection(event)?;
        window
            .display()
            .ensure_open()
            .map_err(|_| ClipboardError::Closed)?;
        let known = self
            .0
            .clipboards
            .borrow()
            .iter()
            .find(|clipboard| {
                &clipboard.display == window.display() && clipboard.selection.name() == selection
            })
            .cloned();
        match known {
            Some(clipboard) => Clipboard(clipboard).emit_owner_change(event),
            None => Ok(()),
        }
    }

    pub fn get_for_display(
        &self,
        display: &GdkDisplay,
        selection: SelectionTarget,
    ) -> Result<Clipboard, ClipboardError> {
        display.ensure_open().map_err(|_| ClipboardError::Closed)?;
        let known = self
            .0
            .clipboards
            .borrow()
            .iter()
            .find(|owner| owner.display == *display && owner.selection == selection)
            .cloned();
        if let Some(owner) = known {
            return Ok(Clipboard(owner));
        }
        let backend = self.display_backend(display)?;
        let clipboard = Clipboard(Rc::new(ClipboardInner {
            services: self.0.services.clone(),
            backend,
            display: display.clone(),
            selection,
            provider: RefCell::new(None),
            busy: Cell::new(false),
            busy_waiters: RefCell::new(Vec::new()),
            provider_changed: Signal::new(),
            owner_changed: Signal::new(),
            owner_changed_after: Signal::new(),
            owner_change_stops: RefCell::new(Vec::new()),
            cached_targets: RefCell::new(None),
            class: RefCell::new(Some(Rc::new(DefaultClipboardClass))),
            storable: RefCell::new(None),
        }));
        self.0.clipboards.borrow_mut().push(clipboard.0.clone());
        // clipboard_display_closed: closing the display unsets the clipboard (clear runs).
        if let Some(native) = display.native_display() {
            let weak = clipboard.downgrade();
            native.connect_closed(move |_| {
                if let Some(clipboard) = weak.upgrade() {
                    clipboard.display_closed();
                }
            });
        }
        Ok(clipboard)
    }

    pub fn get_default(&self, display: &GdkDisplay) -> Result<Clipboard, ClipboardError> {
        self.get_for_display(display, target(CLIPBOARD_SELECTION_NAME)?)
    }

    pub fn get(
        &self,
        display: &GdkDisplay,
        selection: SelectionTarget,
    ) -> Result<Clipboard, ClipboardError> {
        self.get_for_display(display, selection)
    }
}

// Owner-change events name their selection; a missing name means CLIPBOARD.
fn owner_change_selection(event: &crate::gdk_event::GdkEvent) -> Result<&str, ClipboardError> {
    if event.get_event_type() != crate::gdk_event::GdkEventType::OwnerChange {
        return Err(ClipboardError::InvalidValue);
    }
    match event.payload() {
        crate::gdk_event::GdkEventPayload::OwnerChange { selection, .. } => Ok(selection
            .as_ref()
            .map_or(CLIPBOARD_SELECTION_NAME, |selection| selection.as_str())),
        _ => Err(ClipboardError::InvalidValue),
    }
}

struct OwnerInner {
    payload: Box<dyn Any>,
    clipboards: RefCell<Vec<Weak<ClipboardInner>>>,
}

// clipboard_owner_destroyed: dropping the last owner handle detaches its providers at once (no
// more conversions, no clear callback), then releases each selection once pending work ends.
impl Drop for OwnerInner {
    fn drop(&mut self) {
        let identity = self as *const OwnerInner;
        for weak in self.clipboards.get_mut().drain(..) {
            let Some(inner) = weak.upgrade() else {
                continue;
            };
            let clipboard = Clipboard(inner);
            let Some(provider) = clipboard.provider() else {
                continue;
            };
            if !provider
                .owner
                .as_ref()
                .is_some_and(|owner| owner.as_ptr() == identity)
            {
                continue;
            }
            provider.orphaned.set(true);
            clipboard.owner_change_default();
            let expected = Rc::downgrade(&provider);
            // Without a context nothing runs the release; the backend closes with the clipboard.
            let Ok(context) = live_context(&clipboard.0.services.context) else {
                continue;
            };
            context.spawn_local(async move {
                clipboard.wait_available().await;
                let _ = clipboard.clear_provider(Some(expected)).await;
            });
        }
    }
}

#[derive(Clone)]
pub struct ClipboardOwner(Rc<OwnerInner>);

impl ClipboardOwner {
    pub fn new(payload: impl Any) -> Self {
        Self(Rc::new(OwnerInner {
            payload: Box::new(payload),
            clipboards: RefCell::new(Vec::new()),
        }))
    }

    pub fn downcast_ref<T: Any>(&self) -> Option<&T> {
        self.0.payload.downcast_ref()
    }
}

// orphaned marks a provider whose owner died: GTK nulls its get and clear functions.
struct Provider {
    targets: Vec<SelectionTargetEntry>,
    get: ClipboardGet,
    clear: Option<ClipboardClear>,
    owner: Option<Weak<OwnerInner>>,
    orphaned: Cell<bool>,
}

impl Provider {
    fn target_names(&self) -> Vec<SelectionTarget> {
        self.targets
            .iter()
            .map(|entry| entry.target.clone())
            .collect()
    }

    fn offers(&self, target: &SelectionTarget) -> bool {
        self.targets.iter().any(|entry| &entry.target == target)
    }

    // The get function with the info of the first entry for target.
    fn convert(
        &self,
        clipboard: &Clipboard,
        target: &SelectionTarget,
    ) -> Result<SelectionData, ClipboardError> {
        let entry = self
            .targets
            .iter()
            .find(|entry| &entry.target == target)
            .filter(|_| !self.orphaned.get())
            .ok_or(ClipboardError::Unavailable)?;
        (self.get)(clipboard, target, entry.info)
    }
}

/// The event retains native owner/reason/timestamps.
#[derive(Clone)]
pub struct ClipboardOwnerChange {
    pub clipboard: Clipboard,
    pub event: crate::gdk_event::GdkEvent,
}

impl std::fmt::Debug for ClipboardOwnerChange {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ClipboardOwnerChange")
            .field("selection", &self.clipboard.0.selection)
            .finish_non_exhaustive()
    }
}

pub trait ClipboardClass {
    fn owner_change(&self, change: &ClipboardOwnerChange) {
        change.clipboard.owner_change_default();
    }
}

struct DefaultClipboardClass;

impl ClipboardClass for DefaultClipboardClass {}

// provider_changed tells whether this clipboard owns its selection; owner_change_stops stacks
// emission stop flags. storable is None until set_can_store after an owner change.
struct ClipboardInner {
    services: Rc<RuntimeServices>,
    backend: Rc<dyn ClipboardBackend>,
    display: GdkDisplay,
    selection: SelectionTarget,
    provider: RefCell<Option<Rc<Provider>>>,
    busy: Cell<bool>,
    busy_waiters: RefCell<Vec<Waker>>,
    provider_changed: Signal<bool>,
    owner_changed: Signal<ClipboardOwnerChange>,
    owner_changed_after: Signal<ClipboardOwnerChange>,
    owner_change_stops: RefCell<Vec<Rc<Cell<bool>>>>,
    cached_targets: RefCell<Option<Vec<SelectionTarget>>>,
    class: RefCell<Option<Rc<dyn ClipboardClass>>>,
    storable: RefCell<Option<Vec<SelectionTarget>>>,
}

#[derive(Clone)]
pub struct Clipboard(Rc<ClipboardInner>);

#[derive(Clone)]
pub struct WeakClipboard(Weak<ClipboardInner>);

impl WeakClipboard {
    pub fn upgrade(&self) -> Option<Clipboard> {
        self.0.upgrade().map(Clipboard)
    }
}

// Exclusive claim/clear/store section; release wakes every waiter.
struct Busy(Clipboard);

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.0.busy.set(false);
        let waiters = std::mem::take(&mut *self.0.0.busy_waiters.borrow_mut());
        for waker in waiters {
            waker.wake();
        }
    }
}

struct OwnerChangeStop<'a>(&'a RefCell<Vec<Rc<Cell<bool>>>>);

impl Drop for OwnerChangeStop<'_> {
    fn drop(&mut self) {
        self.0.borrow_mut().pop();
    }
}

impl Clipboard {
    pub fn downgrade(&self) -> WeakClipboard {
        WeakClipboard(Rc::downgrade(&self.0))
    }

    /// None disables the run-first class handler, including target-cache invalidation.
    pub fn set_class(&self, class: Option<Rc<dyn ClipboardClass>>) {
        let retired = self.0.class.replace(class);
        drop(retired);
    }

    pub fn owner_change_default(&self) {
        let retired = self.0.cached_targets.borrow_mut().take();
        drop(retired);
    }

    /// Runs the class handler, then normal and after handlers connected before emission,
    /// until stop_owner_change is called.
    pub fn emit_owner_change(
        &self,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<(), ClipboardError> {
        self.ensure_open()?;
        if event
            .get_window()
            .is_none_or(|window| window.display() != &self.0.display)
            || owner_change_selection(event)? != self.0.selection.name()
        {
            return Err(ClipboardError::InvalidValue);
        }
        let stopped = Rc::new(Cell::new(false));
        self.0.owner_change_stops.borrow_mut().push(stopped.clone());
        let _stop = OwnerChangeStop(&self.0.owner_change_stops);
        let normal_ids = self.0.owner_changed.snapshot_ids();
        let after_ids = self.0.owner_changed_after.snapshot_ids();
        let change = ClipboardOwnerChange {
            clipboard: self.clone(),
            event: event.clone(),
        };
        let class = self.0.class.borrow().clone();
        if let Some(class) = class {
            class.owner_change(&change);
        }
        for (signal, ids) in [
            (&self.0.owner_changed, normal_ids),
            (&self.0.owner_changed_after, after_ids),
        ] {
            if stopped.get() {
                break;
            }
            signal.emit_in(&change, &ids, |_, ()| false, || stopped.get());
        }
        Ok(())
    }

    pub fn stop_owner_change(&self) -> bool {
        let active = self.0.owner_change_stops.borrow().last().cloned();
        active.map(|stopped| stopped.set(true)).is_some()
    }

    fn ensure_open(&self) -> Result<(), ClipboardError> {
        self.0
            .display
            .ensure_open()
            .map_err(|_| ClipboardError::Closed)
    }

    fn provider(&self) -> Option<Rc<Provider>> {
        self.0.provider.borrow().clone()
    }

    fn target_cache_supported(&self) -> Result<bool, ClipboardError> {
        self.ensure_open()?;
        Ok(self
            .0
            .backend
            .supports_owner_change_notifications(&self.0.display))
    }

    async fn wait_available(&self) {
        std::future::poll_fn(|cx| {
            if !self.0.busy.get() {
                return Poll::Ready(());
            }
            self.0.busy_waiters.borrow_mut().push(cx.waker().clone());
            Poll::Pending
        })
        .await
    }

    /// The runtime's context; once it is dropped, a detached one whose tasks never run.
    pub(crate) fn main_context(&self) -> MainContext {
        self.0.services.context.upgrade().unwrap_or_default()
    }

    pub(crate) fn shares_identity(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    pub fn get_display(&self) -> GdkDisplay {
        self.0.display.clone()
    }

    pub fn get_selection(&self) -> SelectionTarget {
        self.0.selection.clone()
    }

    /// Synchronously reconciles ownership; failures report no owner, like GTK.
    pub fn get_owner(&self) -> Option<ClipboardOwner> {
        let clipboard = self.clone();
        let owned = self.wait(Box::pin(
            async move { clipboard.reconcile_provider().await },
        ));
        if owned != Ok(true) {
            return None;
        }
        self.current_owner()
    }

    pub fn request_owner(&self) -> ClipboardFuture<Option<ClipboardOwner>> {
        let clipboard = self.clone();
        Box::pin(async move {
            if !clipboard.reconcile_provider().await? {
                return Ok(None);
            }
            Ok(clipboard.current_owner())
        })
    }

    fn current_owner(&self) -> Option<ClipboardOwner> {
        let owner = self.provider()?.owner.as_ref()?.upgrade()?;
        Some(ClipboardOwner(owner))
    }

    // After any in-flight set or clear (GTK sets synchronously), confirms the provider still owns
    // the selection; a lost one or dropped owner retires it; Stale means it changed meanwhile.
    async fn reconcile_provider(&self) -> Result<bool, ClipboardError> {
        self.wait_available().await;
        self.ensure_open()?;
        let Some(source) = self.provider() else {
            return Ok(false);
        };
        let owned = self.0.backend.owns(self.0.selection.clone()).await?;
        if !self
            .provider()
            .is_some_and(|current| Rc::ptr_eq(&current, &source))
        {
            return Err(ClipboardError::Stale);
        }
        if owned
            && source
                .owner
                .as_ref()
                .is_none_or(|owner| owner.strong_count() != 0)
        {
            return Ok(true);
        }
        if owned {
            self.clear_provider(Some(Rc::downgrade(&source))).await?;
            return Ok(false);
        }
        let retired = self.0.provider.borrow_mut().take();
        self.owner_change_default();
        self.retire(retired);
        self.0.provider_changed.emit(&false);
        Ok(false)
    }

    // The native selection went to another client: retire the provider that held it, as
    // GTK's selection-clear handler does, unless a later provider already replaced it.
    fn provider_lost(&self, lost: &Weak<Provider>) {
        if !self
            .provider()
            .is_some_and(|current| std::ptr::eq(Rc::as_ptr(&current), lost.as_ptr()))
        {
            return;
        }
        let retired = self.0.provider.borrow_mut().take();
        self.owner_change_default();
        self.retire(retired);
        self.0.provider_changed.emit(&false);
    }

    // Claims, clears and stores run one at a time: later calls wait for earlier ones, so the
    // last set replaces the earlier providers as GTK's synchronous calls do.
    async fn exclusive(&self) -> Busy {
        loop {
            self.wait_available().await;
            if !self.0.busy.replace(true) {
                return Busy(self.clone());
            }
        }
    }

    /// gtk_clipboard_set_with_data: targets are table entries (a plain target has info 0) and
    /// get receives the info of the requested entry.
    pub fn set_with_data<T: Into<SelectionTargetEntry>>(
        &self,
        targets: impl IntoIterator<Item = T>,
        get: ClipboardGet,
        clear: Option<ClipboardClear>,
    ) -> ClipboardFuture<bool> {
        self.set_provider(
            targets.into_iter().map(Into::into).collect(),
            get,
            clear,
            None,
        )
    }

    pub fn set_with_owner<T: Into<SelectionTargetEntry>>(
        &self,
        targets: impl IntoIterator<Item = T>,
        get: ClipboardGet,
        clear: Option<ClipboardClear>,
        owner: &ClipboardOwner,
    ) -> ClipboardFuture<bool> {
        let targets = targets.into_iter().map(Into::into).collect();
        self.set_provider(targets, get, clear, Some(Rc::downgrade(&owner.0)))
    }

    // The native claim stays lazy (get runs per request); like gtk_clipboard_set_contents, a
    // provider with the same owner skips the clear callback and keeps the storable targets.
    fn set_provider(
        &self,
        targets: Vec<SelectionTargetEntry>,
        get: ClipboardGet,
        clear: Option<ClipboardClear>,
        owner: Option<Weak<OwnerInner>>,
    ) -> ClipboardFuture<bool> {
        let clipboard = self.clone();
        let provider = Rc::new(Provider {
            targets,
            get,
            clear,
            owner,
            orphaned: Cell::new(false),
        });
        Box::pin(async move {
            if provider.targets.is_empty() {
                return Err(ClipboardError::InvalidValue);
            }
            let busy = clipboard.exclusive().await;
            let owner = provider
                .owner
                .as_ref()
                .map(|owner| owner.upgrade().ok_or(ClipboardError::Closed))
                .transpose()?;
            clipboard.ensure_open()?;
            let server = clipboard.server(&provider);
            let accepted = clipboard
                .0
                .backend
                .claim(clipboard.0.selection.clone(), server)
                .await?;
            if !accepted {
                return Ok(false);
            }
            let retired = clipboard.0.provider.replace(Some(provider.clone()));
            clipboard.owner_change_default();
            drop(busy);
            if let Some(owner) = &owner {
                let this = Rc::downgrade(&clipboard.0);
                let mut bindings = owner.clipboards.borrow_mut();
                bindings.retain(|weak| weak.strong_count() != 0);
                if !bindings.iter().any(|weak| weak.ptr_eq(&this)) {
                    bindings.push(this);
                }
            }
            let same_owner =
                retired
                    .as_ref()
                    .is_some_and(|old| match (&old.owner, &provider.owner) {
                        (Some(old), Some(new)) => old.ptr_eq(new),
                        _ => false,
                    });
            if !same_owner {
                clipboard.0.storable.replace(None);
                clipboard.retire(retired);
            }
            clipboard.0.provider_changed.emit(&true);
            Ok(true)
        })
    }

    // The server holds the clipboard and provider weakly; a replaced provider answers nothing.
    fn server(&self, provider: &Rc<Provider>) -> ClipboardServer {
        let clipboard = Rc::downgrade(&self.0);
        let source = Rc::downgrade(provider);
        let get = Rc::new(move |target: &SelectionTarget| {
            let clipboard = clipboard
                .upgrade()
                .map(Clipboard)
                .ok_or(ClipboardError::Closed)?;
            let provider = source.upgrade().ok_or(ClipboardError::Stale)?;
            clipboard.ensure_open()?;
            let data = provider.convert(&clipboard, target)?;
            clipboard.validate_data(data, target)
        });
        let clipboard = Rc::downgrade(&self.0);
        let source = Rc::downgrade(provider);
        let lost = Rc::new(move || {
            if let Some(clipboard) = clipboard.upgrade().map(Clipboard) {
                clipboard.0.storable.replace(None);
                clipboard.provider_lost(&source);
            }
        });
        ClipboardServer {
            targets: provider.target_names(),
            get,
            lost,
        }
    }

    fn retire(&self, provider: Option<Rc<Provider>>) {
        let provider = provider.filter(|provider| !provider.orphaned.get());
        if let Some(clear) = provider.and_then(|provider| provider.clear.clone()) {
            clear(self);
        }
    }

    pub fn clear(&self) -> ClipboardFuture<()> {
        self.clear_provider(None)
    }

    // The display closed: the provider retires at once (clear runs) and, as GTK's selection dies
    // with its connection, the worker (on a connection of its own) releases the selection.
    fn display_closed(&self) {
        let retired = self.0.provider.borrow_mut().take();
        self.owner_change_default();
        self.0.storable.replace(None);
        let owned = retired.is_some();
        self.retire(retired);
        if owned {
            let released = self.0.backend.release(self.0.selection.clone());
            if let Ok(context) = live_context(&self.0.services.context) {
                context.spawn_local(async move {
                    let _ = released.await;
                });
            }
            self.0.provider_changed.emit(&false);
        }
        // GTK frees the clipboard with its display: no handler runs afterwards.
        self.0.owner_changed.disconnect_all();
        self.0.owner_changed_after.disconnect_all();
        self.0.provider_changed.disconnect_all();
    }

    // With an expected provider, clearing is skipped once a different provider replaced it.
    fn clear_provider(&self, expected: Option<Weak<Provider>>) -> ClipboardFuture<()> {
        let clipboard = self.clone();
        Box::pin(async move {
            let busy = clipboard.exclusive().await;
            let current = clipboard.provider();
            // Like GTK, only a clipboard that holds the selection through a provider releases it.
            let Some(current) = current else {
                return Ok(());
            };
            if expected
                .is_some_and(|expected| !std::ptr::eq(Rc::as_ptr(&current), expected.as_ptr()))
            {
                return Ok(());
            }
            clipboard
                .0
                .backend
                .release(clipboard.0.selection.clone())
                .await?;
            let retired = clipboard.0.provider.borrow_mut().take();
            clipboard.owner_change_default();
            clipboard.0.storable.replace(None);
            drop(busy);
            clipboard.retire(retired);
            clipboard.ensure_open()?;
            clipboard.0.provider_changed.emit(&false);
            Ok(())
        })
    }

    pub fn set_text(&self, text: &str) -> ClipboardFuture<bool> {
        let text = text.split('\0').next().unwrap_or_default().to_owned();
        let selection = self.0.selection.clone();
        let get: ClipboardGet = Rc::new(move |_, target, _| {
            let mut data = SelectionData::new(selection.clone(), target.clone());
            data.set_text(&text).map_err(codec)?;
            Ok(data)
        });
        let targets = crate::selection_data::TEXT_ENCODING_TARGETS
            .iter()
            .map(|name| target(name))
            .collect::<Result<Vec<_>, _>>();
        match targets {
            Ok(targets) => self.set_storable(targets, get),
            Err(error) => Box::pin(async move { Err(error) }),
        }
    }

    // set_text and set_image install their provider, then mark every target storable.
    fn set_storable(
        &self,
        targets: Vec<SelectionTarget>,
        get: ClipboardGet,
    ) -> ClipboardFuture<bool> {
        let clipboard = self.clone();
        let installed = self.set_with_data(targets, get, None);
        Box::pin(async move {
            let accepted = installed.await?;
            if accepted {
                clipboard.set_can_store(None)?;
            }
            Ok(accepted)
        })
    }

    pub fn set_image(&self, pixels: Arc<ImagePixels>) -> ClipboardFuture<bool> {
        let selection = self.0.selection.clone();
        let get: ClipboardGet = Rc::new(move |_, target, _| {
            let mut data = SelectionData::new(selection.clone(), target.clone());
            data.set_image_rgba(
                pixels.surface().dimensions(),
                pixels.surface().pixels(),
                pixels.profile(),
            )
            .map_err(codec)?;
            Ok(data)
        });
        match target(SELECTION_PNG) {
            Ok(target) => self.set_storable(vec![target], get),
            Err(error) => Box::pin(async move { Err(error) }),
        }
    }

    /// Serves a locally owned target from the provider, otherwise asks the backend.
    pub fn request_contents(&self, target: SelectionTarget) -> ClipboardFuture<SelectionData> {
        let clipboard = self.clone();
        Box::pin(async move {
            if clipboard.reconcile_provider().await? {
                if let Some(provider) = clipboard.provider() {
                    if provider.offers(&target) {
                        clipboard.ensure_open()?;
                        let data = provider.convert(&clipboard, &target)?;
                        return clipboard.validate_data(data, &target);
                    }
                }
            }
            let data = clipboard
                .0
                .backend
                .request(clipboard.0.selection.clone(), target.clone())
                .await?;
            clipboard.validate_data(data, &target)
        })
    }

    fn validate_data(
        &self,
        data: SelectionData,
        target: &SelectionTarget,
    ) -> Result<SelectionData, ClipboardError> {
        if data.selection() == &self.0.selection && data.target() == target {
            Ok(data)
        } else {
            Err(ClipboardError::InvalidValue)
        }
    }

    pub fn request_targets(&self) -> ClipboardFuture<Vec<SelectionTarget>> {
        let clipboard = self.clone();
        Box::pin(async move {
            if clipboard.target_cache_supported()? {
                let cached = clipboard.0.cached_targets.borrow().clone();
                if let Some(cached) = cached {
                    return Ok(cached);
                }
            }
            clipboard.reconcile_provider().await?;
            clipboard.ensure_open()?;
            let targets = clipboard
                .0
                .backend
                .targets(clipboard.0.selection.clone())
                .await?;
            clipboard.ensure_open()?;
            Ok(targets)
        })
    }

    // Tries each text target in GTK order: any failed or undecodable request advances, as an
    // empty GTK reply does; a closed display or failed main context stops.
    pub fn request_text(&self) -> ClipboardFuture<Option<String>> {
        let clipboard = self.clone();
        Box::pin(async move {
            for name in CLIPBOARD_TEXT_REQUEST_TARGETS {
                match clipboard.request_contents(target(name)?).await {
                    Ok(data) => {
                        if let Ok(text) = data.text() {
                            return Ok(Some(text));
                        }
                    }
                    Err(error @ (ClipboardError::Closed | ClipboardError::Context(_))) => {
                        return Err(error);
                    }
                    Err(_) => {}
                }
            }
            Ok(None)
        })
    }

    pub fn request_uris(&self) -> ClipboardFuture<Option<Vec<String>>> {
        let clipboard = self.clone();
        Box::pin(async move {
            let target = target("text/uri-list")?;
            let data = match clipboard.request_contents(target).await {
                Ok(data) => data,
                Err(ClipboardError::Unavailable) => return Ok(None),
                Err(error) => return Err(error),
            };
            let result = match clipboard.0.services.uris.request(data) {
                Ok(future) => future.await,
                Err(error) => Err(error),
            };
            clipboard.ensure_open()?;
            match result {
                Ok(uris) => Ok(Some(uris)),
                Err(SelectionUriError::Data(
                    crate::selection_data::SelectionDataError::Unavailable
                    | crate::selection_data::SelectionDataError::UnsupportedConversion
                    | crate::selection_data::SelectionDataError::InvalidUtf8,
                )) => Ok(None),
                Err(error) => Err(codec(error)),
            }
        })
    }

    /// Requests image targets in GTK order; a failed request or undecodable payload advances,
    /// a closed display or failed main context stops.
    pub fn request_image(&self) -> ClipboardFuture<Option<Arc<ImagePixels>>> {
        let clipboard = self.clone();
        Box::pin(async move {
            for name in CLIPBOARD_IMAGE_REQUEST_TARGETS {
                let data = match clipboard.request_contents(target(name)?).await {
                    Ok(data) => data,
                    Err(error @ (ClipboardError::Closed | ClipboardError::Context(_))) => {
                        return Err(error);
                    }
                    Err(_) => continue,
                };
                let Ok(decoded) = data.get_image_rgba(Some(crate::color::RgbProfile::Srgb)) else {
                    continue;
                };
                let dimensions = decoded.dimensions();
                let profile = decoded.profile();
                let surface =
                    crate::surface::CpuSurface::from_pixels(dimensions, decoded.into_pixels())
                        .map_err(codec)?;
                return Ok(Some(Arc::new(ImagePixels::new(surface, profile))));
            }
            Ok(None)
        })
    }

    /// Formats are the buffer's deserialize formats in order; the first with a nonempty
    /// payload wins, as in GTK. Failed requests advance; a closed display or context stops.
    pub fn request_rich_text(
        &self,
        formats: Vec<SelectionTarget>,
    ) -> ClipboardFuture<Option<(SelectionTarget, Vec<u8>)>> {
        let clipboard = self.clone();
        Box::pin(async move {
            for format in formats {
                let data = match clipboard.request_contents(format.clone()).await {
                    Ok(data) => data,
                    Err(error @ (ClipboardError::Closed | ClipboardError::Context(_))) => {
                        return Err(error);
                    }
                    Err(_) => continue,
                };
                if let Some(bytes) = data.data().filter(|bytes| !bytes.is_empty()) {
                    return Ok(Some((format, bytes.to_vec())));
                }
            }
            Ok(None)
        })
    }

    /// gtk_clipboard_set_can_store on CLIPBOARD (None or empty stores all targets); the first hint
    /// after an owner change advertises SAVE_TARGETS at once while this clipboard holds it.
    pub fn set_can_store(
        &self,
        targets: Option<Vec<SelectionTarget>>,
    ) -> Result<(), ClipboardError> {
        if self.0.selection.name() != CLIPBOARD_SELECTION_NAME {
            return Ok(());
        }
        let targets = targets.unwrap_or_default();
        let first = self.0.storable.replace(Some(targets.clone())).is_none();
        if first && self.provider().is_some() {
            let advertised = self
                .0
                .backend
                .set_store_targets(self.0.selection.clone(), Some(targets));
            if let Ok(context) = live_context(&self.0.services.context) {
                context.spawn_local(async move {
                    let _ = advertised.await;
                });
            }
        }
        Ok(())
    }

    /// gtk_clipboard_store: without a storable hint, or once another client owns the
    /// selection, there is nothing to store and the future completes at once.
    pub fn store(&self) -> ClipboardFuture<()> {
        let clipboard = self.clone();
        Box::pin(async move {
            let Some(targets) = clipboard.0.storable.borrow().clone() else {
                return Ok(());
            };
            if !clipboard.reconcile_provider().await? {
                return Ok(());
            }
            let _busy = clipboard.exclusive().await;
            clipboard.0.backend.store(targets).await
        })
    }

    pub fn wait_for_contents(
        &self,
        target: SelectionTarget,
    ) -> Result<SelectionData, ClipboardError> {
        self.wait(self.request_contents(target))
    }

    pub fn wait_for_targets(&self) -> Result<Vec<SelectionTarget>, ClipboardError> {
        let targets = self.wait(self.request_targets())?;
        if self.target_cache_supported()? {
            self.0.cached_targets.replace(Some(targets.clone()));
        }
        Ok(targets)
    }

    pub fn wait_for_text(&self) -> Result<Option<String>, ClipboardError> {
        self.wait(self.request_text())
    }

    pub fn wait_for_uris(&self) -> Result<Option<Vec<String>>, ClipboardError> {
        self.wait(self.request_uris())
    }

    pub fn wait_for_image(&self) -> Result<Option<Arc<ImagePixels>>, ClipboardError> {
        self.wait(self.request_image())
    }

    pub fn wait_for_rich_text(
        &self,
        formats: Vec<SelectionTarget>,
    ) -> Result<Option<(SelectionTarget, Vec<u8>)>, ClipboardError> {
        self.wait(self.request_rich_text(formats))
    }

    pub fn wait_is_target_available(
        &self,
        target: &SelectionTarget,
    ) -> Result<bool, ClipboardError> {
        Ok(self.wait_for_advertised_targets()?.contains(target))
    }

    pub fn wait_is_text_available(&self) -> Result<bool, ClipboardError> {
        let targets = self.wait_for_advertised_targets()?;
        crate::selection_data::targets_include_text_for_locale(&targets, &self.0.services.locale)
            .map_err(codec)
    }

    pub fn wait_is_uris_available(&self) -> Result<bool, ClipboardError> {
        Ok(crate::selection_data::targets_include_uri(
            &self.wait_for_advertised_targets()?,
        ))
    }

    pub fn wait_is_image_available(&self) -> Result<bool, ClipboardError> {
        Ok(crate::selection_data::targets_include_image(
            &self.wait_for_advertised_targets()?,
            false,
        ))
    }

    pub fn wait_is_rich_text_available(
        &self,
        formats: &[SelectionTarget],
    ) -> Result<bool, ClipboardError> {
        let targets = self.wait_for_advertised_targets()?;
        Ok(formats.iter().any(|format| targets.contains(format)))
    }

    pub fn wait_is_buffer_rich_text_available(
        &self,
        buffer: &crate::text_buffer::TextBuffer,
    ) -> Result<bool, ClipboardError> {
        Ok(crate::selection_data::targets_include_rich_text(
            &self.wait_for_advertised_targets()?,
            buffer,
        ))
    }

    // Missing/refused TARGETS is an unavailable advertisement, not successful
    // decoding. Transport and stale ownership errors stay errors.
    fn wait_for_advertised_targets(&self) -> Result<Vec<SelectionTarget>, ClipboardError> {
        match self.wait_for_targets() {
            Ok(targets) => Ok(targets),
            Err(ClipboardError::Unavailable) => Ok(Vec::new()),
            Err(error) => Err(error),
        }
    }

    /// Drives the future while iterating the main context, failing after CLIPBOARD_TIMEOUT or
    /// once the display closes.
    pub fn wait<T>(&self, mut future: ClipboardFuture<T>) -> Result<T, ClipboardError> {
        let gate = Arc::new(ClipboardWake {
            notified: Mutex::new(false),
            ready: Condvar::new(),
        });
        let waker = Waker::from(gate.clone());
        let mut context = Context::from_waker(&waker);
        let start = Instant::now();
        loop {
            self.ensure_open()?;
            if let Poll::Ready(result) = future.as_mut().poll(&mut context) {
                self.ensure_open()?;
                return result;
            }
            if start.elapsed() >= CLIPBOARD_TIMEOUT {
                return Err(ClipboardError::Timeout);
            }
            live_context(&self.0.services.context)?
                .nested_iteration()
                .map_err(context_error)?;
            let notified = gate.notified.lock().map_err(|_| ClipboardError::Closed)?;
            let (mut notified, _) = gate
                .ready
                .wait_timeout_while(notified, CLIPBOARD_WAIT_QUANTUM, |notified| !*notified)
                .map_err(|_| ClipboardError::Closed)?;
            *notified = false;
        }
    }

    /// The callback receives whether this clipboard now owns its selection.
    pub fn connect_provider_change(&self, callback: impl Fn(&bool) + 'static) -> HandlerId {
        self.0.provider_changed.connect(callback)
    }

    pub fn connect_owner_change(
        &self,
        callback: impl Fn(&ClipboardOwnerChange) + 'static,
    ) -> HandlerId {
        self.0.owner_changed.connect(callback)
    }

    pub fn connect_owner_change_after(
        &self,
        callback: impl Fn(&ClipboardOwnerChange) + 'static,
    ) -> HandlerId {
        self.0.owner_changed_after.connect(callback)
    }

    pub fn disconnect(&self, id: HandlerId) -> bool {
        self.0.provider_changed.disconnect(id)
            || self.0.owner_changed.disconnect(id)
            || self.0.owner_changed_after.disconnect(id)
    }
}

struct ClipboardWake {
    notified: Mutex<bool>,
    ready: Condvar,
}

impl Wake for ClipboardWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        if let Ok(mut notified) = self.notified.lock() {
            *notified = true;
            self.ready.notify_one();
        }
    }
}

fn clipboard_read_error(error: crate::x11_selection::X11SelectionError) -> ClipboardError {
    use crate::x11_selection::X11SelectionError;
    let mut cause = &error;
    loop {
        match cause {
            X11SelectionError::Refused => return ClipboardError::Unavailable,
            X11SelectionError::TransferFailed { cause: nested, .. } => cause = nested,
            _ => return native(&error),
        }
    }
}

// A dropped main context fails like a closed one.
fn live_context(context: &WeakMainContext) -> Result<MainContext, ClipboardError> {
    context
        .upgrade()
        .ok_or_else(|| context_error(ContextError::Closed))
}

fn context_error(error: ContextError) -> ClipboardError {
    ClipboardError::Context(format!("{error:?}"))
}

fn target(name: &str) -> Result<SelectionTarget, ClipboardError> {
    SelectionTarget::new(name).map_err(codec)
}

fn codec(error: impl std::fmt::Debug) -> ClipboardError {
    ClipboardError::Codec(format!("{error:?}"))
}

fn native(error: impl std::fmt::Debug) -> ClipboardError {
    ClipboardError::Native(format!("{error:?}"))
}
