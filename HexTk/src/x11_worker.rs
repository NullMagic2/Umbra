//! Module: hex_toolkit.x11_worker
//! Purpose: Schedule owned X11 core operations on an explicit worker thread.
//! Created: 2026-10-05
//! Architecture: An explicit connection/factory feeds a bounded FIFO worker. Futures
//! own one result and weak queue references. Reads are explicit jobs; reply waits
//! delay later work. Socket timeouts are per I/O, not total-operation deadlines,
//! and core completion does not establish presentation. Mandatory resource retirements
//! share FIFO order outside the capacity bound; a mapping owner must retire before
//! admitting replacement use of its window. An armed event watch wakes GDK's event source.

#![deny(unsafe_code)]

use crate::surface::CpuSurface;
use crate::x11::{
    X11Atom, X11AtomName, X11ClientDecoration, X11CloseButtonPolicy, X11Connection, X11Error,
    X11Event, X11EventMask, X11FocusDestination, X11FocusRevert, X11FocusTime, X11GpuProtocol,
    X11GpuProtocolVersion, X11GraphicsContext, X11ImagePosition, X11NormalSizeHints,
    X11PresentEventMask, X11PresentMscSchedule, X11PresentSelection, X11PropertyData, X11Request,
    X11Screen, X11ScreenIccSubscription, X11ServerMessage, X11SyncReport, X11Window,
    X11WindowClass, X11WindowControl, X11WindowGeometry, X11WindowTitle, X11WmInputModel,
};
use crate::x11_keyboard::{
    X11CoreKeymap, X11CoreModifierMap, X11KeyboardMappingRequest, X11ModifierMappingRequest,
};
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::task::{Context, Poll, Waker};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Maximum unfinished submitted jobs, counting queued and running work; this bounds the
/// owned payloads (such as surface pixels) a worker holds. Mandatory retirements are extra.
pub const MAX_X11_WORKER_REQUESTS: usize = 8;
/// Maximum complete messages returned by one immediate polling job.
pub const MAX_X11_WORKER_POLL_MESSAGES: usize = 16;
/// While an event watch is armed the idle worker peeks the socket at this period; std offers no
/// wait on both the job channel and the socket, so this bounds input-to-wake latency.
const X11_EVENT_WATCH_INTERVAL: Duration = Duration::from_millis(4);

/// Mandatory native-resource cleanup, queued even when submission capacity is full.
#[derive(Clone, Copy, Debug)]
enum RetirementResource {
    Window(X11Window),
    WindowMapping(X11Window),
    DragGrab(crate::x11::drag_grab::X11DragGrabLease),
    Cursor(crate::x11::X11CursorLease),
}

impl RetirementResource {
    fn operation(self) -> X11Operation {
        match self {
            Self::Window(window) => X11Operation::Destroy(window),
            Self::WindowMapping(window) => X11Operation::WindowCore {
                window,
                operation: crate::x11::X11CoreWindowOperation::Unmap,
            },
            Self::DragGrab(lease) => X11Operation::RetireDragGrab(lease),
            Self::Cursor(cursor) => X11Operation::RetireCursor(cursor),
        }
    }

    // An unissued mandatory unmap or cursor release cannot be recovered by its final owner;
    // closing the connection releases every client grab and server resource instead.
    fn must_close(self, result: &Result<X11OperationResult, X11WorkerError>) -> bool {
        match self {
            Self::WindowMapping(_) => !matches!(
                result,
                Ok(X11OperationResult::WindowCore(
                    crate::x11::X11CoreWindowResult::Sent(_)
                ))
            ),
            Self::Cursor(_) => !matches!(result, Ok(X11OperationResult::CursorRetired)),
            Self::Window(_) | Self::DragGrab(_) => false,
        }
    }
}

/// Why one immediate poll stopped. NoCompleteMessage does not mean the socket is
/// drained: a partial packet or the connection's per-packet read budget may remain.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11MessagePollStop {
    /// No complete message was returned by the last bounded nonblocking poll.
    NoCompleteMessage,
    /// The requested complete-message count was reached, without a further read.
    MessageLimit,
    /// The original terminal connection error is retained in the report.
    Failed,
}

/// Once-owned raw or observed message prefix from bounded immediate polls; the maximum is validated
/// before consuming input. Failure keeps earlier messages; no event pump is installed.
#[derive(Debug)]
pub struct X11MessagePollReport<T = X11ServerMessage> {
    pub maximum: usize,
    pub polls: usize,
    pub messages: Vec<T>,
    pub stop: X11MessagePollStop,
    pub failure: Option<Arc<X11Error>>,
}

pub type X11ObservedMessagePollReport = X11MessagePollReport<crate::x11::X11ObservedMessage>;

/// Owned core operations use connection-bound tokens and explicit native inputs.
/// They borrow no UI objects and establish no automatic event subscriptions.
#[derive(Debug)]
pub enum X11Operation {
    ConfigureCursorPolicy(crate::x11::X11CursorPolicy),
    QueryCursorCapabilities,
    CreateCursor(crate::x11::X11CursorImage),
    CreateGlyphCursor(u16),
    CreateAnimatedCursor(Vec<crate::x11::X11CursorAnimationFrame>),
    RetireCursor(crate::x11::X11CursorLease),
    ReplaceCursor {
        source: crate::x11::X11CursorLease,
        destination: crate::x11::X11CursorLease,
    },
    InstallOwnedCursor {
        window: X11Window,
        cursor: Option<crate::x11::X11CursorLease>,
    },
    QueryInputDevices,
    GrabInputDevice {
        request: crate::x11::input::X11InputGrabRequest,
        image: Option<crate::x11::X11CursorImage>,
    },

    UngrabCurrentInputDevice {
        expected: Arc<crate::x11::input::X11InputDetails>,
        time: crate::x11::X11FocusTime,
    },
    QueryInputDetails(crate::x11::input::X11InputDeviceId),
    /// GDK's Wacom tool reads after an XI property event (property atom, deleted).
    QueryInputTool {
        device: crate::x11::input::X11InputDeviceId,
        property: u32,
        deleted: bool,
    },
    QueryInputPointer {
        device: crate::x11::input::X11InputDeviceId,
        window: crate::x11::X11PeerWindow,
    },
    WarpInputPointer {
        device: crate::x11::input::X11InputDeviceId,
        destination: crate::x11::X11PeerWindow,
        position: [crate::x11::input::X11InputCoordinate; 2],
        expected: Option<Arc<crate::x11::input::X11InputDetails>>,
    },
    AcquireDragGrab {
        window: X11Window,
        root: crate::x11::X11PeerWindow,
        keys: Vec<crate::x11::drag_grab::X11DragKey>,
        pointer_input: Option<Arc<crate::x11::input::X11InputDetails>>,
    },
    RetireDragGrab(crate::x11::drag_grab::X11DragGrabLease),
    ChangeDragCursor {
        lease: crate::x11::drag_grab::X11DragGrabLease,
        image: crate::x11::X11CursorImage,
    },
    GrabPointerWithCursor {
        window: X11Window,
        owner_events: bool,
        events: u16,
        time: crate::x11::X11FocusTime,
        image: crate::x11::X11CursorImage,
    },
    GrabPointerWithCursorConfined {
        window: X11Window,
        owner_events: bool,
        events: u16,
        confine_to: X11Window,
        time: crate::x11::X11FocusTime,
        image: crate::x11::X11CursorImage,
    },
    WindowHint {
        window: X11Window,
        operation: crate::x11::X11WindowHintOperation,
    },
    Desktop(crate::x11::X11DesktopOperation),
    WindowCore {
        window: X11Window,
        operation: crate::x11::X11CoreWindowOperation,
    },
    /// Request an unmapped root-child window.
    Create {
        /// Requested physical position and nonzero dimensions.
        geometry: X11WindowGeometry,
        events: X11EventMask,
    },
    /// Explicit root-child InputOutput creation; the ordinary created-resource
    /// abandonment journal owns cleanup before adoption by a caller.
    CreateOutput {
        parent: crate::x11::X11PeerWindow,
        geometry: X11WindowGeometry,
        events: X11EventMask,
        override_redirect: bool,
    },
    CreateOutputWithVisual {
        parent: crate::x11::X11PeerWindow,
        geometry: X11WindowGeometry,
        events: X11EventMask,
        visual: crate::x11::X11Visual,
        override_redirect: bool,
    },
    CreateChildOutput {
        parent: X11Window,
        geometry: X11WindowGeometry,
        events: X11EventMask,
    },
    CreateChildInput {
        parent: X11Window,
        geometry: X11WindowGeometry,
        events: X11EventMask,
    },
    CreateInput {
        parent: crate::x11::X11PeerWindow,
        geometry: X11WindowGeometry,
        events: X11EventMask,
        override_redirect: bool,
    },
    /// Request window mapping, subject to the window manager.
    Map(X11Window),
    /// Request physical position and dimensions.
    Configure {
        window: X11Window,
        /// Requested physical geometry.
        geometry: X11WindowGeometry,
    },
    /// Request destruction; successful writing invalidates local handle copies.
    Destroy(X11Window),
    /// Process prior requests up to a core GetInputFocus barrier; no compositor fence.
    Synchronize,
    RequestSerialSnapshot,
    ReadImage {
        window: crate::x11::X11PeerWindow,
        rectangle: X11WindowGeometry,
    },
    /// Write explicit native focus, without a core acceptance/state query.
    SetInputFocus {
        /// None explicitly discards native keyboard events; windows require viewability.
        destination: X11FocusDestination,
        /// Server policy if a focus window becomes unviewable.
        revert_to: X11FocusRevert,
        /// Explicit CurrentTime or actual nonzero native event timestamp.
        time: X11FocusTime,
    },

    /// Query actual native focus/core ordering; it does not alter InputRouter focus.
    GetInputFocus,
    /// Read one queued or socket message. This may block subsequent worker jobs.
    ReadNextMessage,
    ReadObservedMessage,
    /// Poll up to the explicit bound without waiting for socket readability. Partial
    /// framing remains in the connection and later jobs can proceed between polls.
    PollMessages {
        /// Nonzero count no greater than MAX_X11_WORKER_POLL_MESSAGES.
        maximum: usize,
    },
    PollObservedMessages {
        maximum: usize,
    },
    /// Query all setup keycodes; explicit reply waits can delay later jobs.
    KeyboardMapping,
    /// Query one validated subset tied to this connection's setup key range.
    GetKeyboardMapping(X11KeyboardMappingRequest),
    /// Query all eight raw core modifier slots, without deriving or installing policy.
    ModifierMapping,
    /// Query modifier slots with explicit setup-range validation metadata.
    GetModifierMapping(X11ModifierMappingRequest),
    /// Discover/query one named GPU extension. No FD transfer or presentation is
    /// performed; explicit reply waits can delay other accepted worker jobs.
    QueryGpuProtocol {
        /// DRI3 or Present, without arbitrary extension request authority.
        protocol: X11GpuProtocol,
        /// Caller-supported version in the admitted 1.0..1.4 query domain.
        offered: X11GpuProtocolVersion,
    },
    /// Query ordered window/screen modifiers after same-connection DRI3 1.2+.
    /// The explicit depth/bpp pair must be advertised by the original setup.
    QueryDri3Modifiers {
        window: X11Window,
        /// Caller-selected drawable depth.
        depth: u8,
        /// Caller-selected storage bits per pixel.
        bits_per_pixel: u8,
    },
    /// Actually select supported Present observations after same-connection negotiation.
    SelectPresentEvents {
        window: X11Window,
        /// Nonempty explicit extension interests.
        mask: X11PresentEventMask,
    },
    /// Actually send zero interests and retire the exact local selection slot.
    DeselectPresentEvents(X11PresentSelection),
    /// Query exact target capability bits after same-connection negotiation.
    QueryPresentCapabilities(X11Window),
    /// Request a raw server-counter completion; this submits no image.
    NotifyPresentMsc {
        /// Active selection with Complete interest.
        selection: X11PresentSelection,
        /// Caller-owned serial, independently distinct while outstanding.
        serial: u32,
        schedule: X11PresentMscSchedule,
    },
    /// Read and qualify only the selected root's bounded ICC property. No monitor
    /// inference, output application, property mutation or profile fallback occurs.
    ReadScreenIccProfile,
    DiscoverOutputs(crate::x11::outputs::X11OutputOptions),
    DiscoverOutputsOnScreen {
        screen: usize,
        options: crate::x11::outputs::X11OutputOptions,
    },
    ObserveDesktopSettings {
        screen: usize,
    },
    WatchOutputs,
    SetOutputScale {
        output: crate::x11::outputs::X11OutputId,
        scale: crate::scaling::ScaleFactor,
    },
    ClearOutputScale(crate::x11::outputs::X11OutputId),
    UnwatchOutputs(crate::x11::outputs::X11OutputWatch),
    CurrentOutputWatch,
    ObserveOutputEvent {
        watch: crate::x11::outputs::X11OutputWatch,
        event: X11Event,
    },
    /// Discover the selected root and explicitly add property interests, retaining
    /// original mask/discovery/barrier progress. No event pump or GPU rebind occurs.
    SubscribeScreenIccProfile,
    /// Explicit conflict-aware restoration for the exact retained observer epoch.
    UnsubscribeScreenIccProfile(X11ScreenIccSubscription),
    /// Pure recovery of the retained cleanup identity after a dropped result.
    CurrentScreenIccSubscription,
    /// Pure classification retaining the caller's original event; supply only
    /// events pumped from this worker. Public fields do not authenticate origin.
    ObserveScreenIccEvent {
        /// Original connection-bound subscription epoch.
        subscription: X11ScreenIccSubscription,
        /// Original core event, including sequence and synthetic provenance.
        event: X11Event,
    },
    /// Resolve a validated atom name on this worker; reply waits delay later jobs.
    InternAtom {
        /// Owned bounded byte-string name.
        name: X11AtomName,
        /// True to return None instead of creating a missing server atom.
        only_if_exists: bool,
    },
    AtomNameId(u32),
    /// Replace a bounded property with validated unit serialization.
    ChangeProperty {
        window: X11Window,
        property: X11Atom,
        property_type: X11Atom,
        /// Owned bounded data with format8/16/32 metadata.
        data: X11PropertyData,
    },
    /// Set exact UTF8 and explicit Latin1 fallback title properties.
    SetTitle {
        window: X11Window,
        /// Validated owned UTF8 title.
        title: X11WindowTitle,
    },
    /// Set the validated two-NUL ASCII class before mapping.
    SetWindowClass {
        window: X11Window,
        /// Validated bounded instance/class representation.
        class: X11WindowClass,
    },
    /// Add WM_DELETE_WINDOW while preserving other bounded protocols.
    RegisterDeleteWindow(X11Window),
    /// Send a WM_DELETE_WINDOW client message to the window.
    DeleteWindowMessage(X11Window),
    /// Preserve/merge actual WM input properties, then qualify core acceptance.
    ConfigureWmInputModel {
        /// Connection-owned window; no implicit focus change occurs.
        window: X11Window,
        /// Explicit ICCCM input advertisement.
        model: X11WmInputModel,
    },
    /// Explicitly preserve/replace the Motif decoration hint; no WM adoption proof.
    ConfigureClientDecoration {
        window: X11Window,
        policy: X11ClientDecoration,
    },
    ConfigureCloseButton {
        window: X11Window,
        policy: X11CloseButtonPolicy,
    },
    ConfigureAcceptFocus {
        window: X11Window,
        accept_focus: bool,
    },
    /// Preserve unrelated WM_NORMAL_HINTS fields and qualify the explicit min/max
    /// write through core barriers; this never confirms WM adoption or geometry.
    SetNormalSizeHints {
        window: X11Window,
        hints: X11NormalSizeHints,
    },
    /// Send explicit WM advice with actual capability/core progress; Move releases
    /// this connection's grabs. Queued cancellation does not dispatch native work.
    RequestWindowControl {
        window: X11Window,
        /// Caller-selected native action, separate from local widget policy.
        action: X11WindowControl,
    },
    /// Create an immutable root-depth Copy context; acceptance remains asynchronous.
    CreateGraphicsContext(X11Window),
    /// Free a context after successful writing, invalidating local token copies.
    FreeGraphicsContext(X11GraphicsContext),
    /// Owns pixels through upload or queued cleanup; MAX_SURFACE_PIXELS bounds each frame, so eight
    /// maximum-size jobs retain up to 512 MiB. No presentation fence.
    UploadSurface {
        /// Connection-owned destination window.
        window: X11Window,
        /// Connection-owned immutable root-depth Copy context.
        context: X11GraphicsContext,
        /// Completed opaque frame, moved rather than cloned on acceptance.
        surface: CpuSurface,
        /// Requested physical destination origin.
        position: X11ImagePosition,
    },
}

/// Owned typed output. Sent window requests are distinct from server acceptance.
#[derive(Debug)]
pub enum X11OperationResult {
    CursorCapabilities(crate::x11::X11CursorCapabilities),
    CursorPolicyChanged {
        previous: crate::x11::X11CursorPolicy,
        current: crate::x11::X11CursorPolicy,
    },
    CursorCreated(crate::x11::X11CursorLease),
    CursorRetired,
    CursorReplaced(bool),
    CursorInstalled,
    InputGrab(crate::x11::input::X11InputGrabObservation),
    InputUngrab(X11Request),
    InputDevices(Arc<crate::x11::input::X11InputDiscovery>),
    InputDetails(Arc<crate::x11::input::X11InputDetails>),
    InputTool(Option<crate::x11::input::X11InputToolReport>),
    InputPointer(crate::x11::input::X11InputPointer),
    InputWarped,
    DragGrabAcquired(Arc<crate::x11::drag_grab::X11DragGrabReport>),
    /// Whether a live drag grab was released.
    DragGrabReleased(bool),
    DragCursor(bool),
    PointerCursorGrab(crate::x11::X11CoreGrabObservation),
    WindowHintSet,
    Desktop(crate::x11::X11DesktopResult),
    WindowCore(crate::x11::X11CoreWindowResult),
    /// A create request was sent. Synchronize or read server errors before assuming acceptance.
    Created {
        window: X11Window,
        request: X11Request,
        /// Root screen and visual used for this window.
        screen: X11Screen,
    },
    InputWindowCreated {
        window: X11Window,
        request: X11Request,
    },
    ChildWindowCreated {
        window: X11Window,
        request: X11Request,
    },
    /// A map request was sent; this is not MapNotify or displayed visibility.
    Mapped(X11Request),
    /// A configure request was sent; actual geometry can differ.
    Configured(X11Request),
    /// A destroy request was sent and local tokens were invalidated.
    Destroyed(X11Request),
    /// Prior core requests were processed; errors observed while waiting are retained.
    Synchronized(X11SyncReport),
    RequestSerial(crate::x11::X11RequestSerial),
    ImageReadback(Box<Result<CpuSurface, crate::x11::X11ImageReadbackError>>),
    /// SetInputFocus was fully written; no acceptance/change is inferred.
    InputFocusSent(X11Request),
    InputFocusObserved(crate::x11::X11FocusState),
    /// One owned event, error or reply, read explicitly.
    Message(X11ServerMessage),
    ObservedMessage(crate::x11::X11ObservedMessage),
    /// Immediate message prefix, retaining any later terminal failure.
    MessagesPolled(X11MessagePollReport),
    ObservedMessagesPolled(X11ObservedMessagePollReport),
    /// Exactly parsed raw core keymap; key symbols do not establish Unicode/IME.
    KeyboardMapped(X11CoreKeymap),
    ModifiersMapped(X11CoreModifierMap),
    /// Negotiated extension version, or None when the extension is absent.
    GpuProtocolQueried(Option<X11GpuProtocolVersion>),
    Dri3ModifiersQueried(crate::x11::X11Dri3Modifiers),
    PresentEventsSelected(X11PresentSelection),
    PresentEventsDeselected(X11Request),
    PresentMscRequested(X11Request),
    PresentCapabilitiesQueried(crate::x11::X11PresentCapabilities),
    ScreenIccProfileRead(crate::x11::X11ScreenIccState),
    ScreenIccSubscribed {
        state: crate::x11::X11ScreenIccState,
        subscription: Option<X11ScreenIccSubscription>,
    },
    ScreenIccUnsubscribed,
    ScreenIccSubscriptionCurrent(Option<X11ScreenIccSubscription>),
    /// Whether the caller event belongs to the current subscription.
    ScreenIccEventObserved(bool),
    OutputsDiscovered(crate::x11::outputs::X11OutputSnapshot),
    DesktopSettings(crate::x11::xsettings::X11DesktopSettings),
    /// A toolkit scale override was changed or cleared.
    OutputScaleSet,
    OutputWatchInstalled(crate::x11::outputs::X11OutputWatch),
    OutputWatchRemoved,
    OutputWatchCurrent(Option<crate::x11::outputs::X11OutputWatch>),
    OutputEventObserved {
        event: X11Event,
        current: bool,
    },
    /// Interned atom, or None for an absent atom with only_if_exists.
    AtomInterned(Option<X11Atom>),
    AtomName(X11AtomName),
    /// A property replacement was sent, without implicit acceptance confirmation.
    PropertyChanged(X11Request),
    /// UTF8 and legacy title properties were sent.
    TitleSet,
    /// The class property request was sent before first mapping.
    WindowClassSet(X11Request),
    /// The WM_PROTOCOLS update was sent; a barrier may confirm no rejection.
    DeleteWindowRegistered(X11Request),
    /// The WM_DELETE_WINDOW message was sent.
    DeleteWindowSent(X11Request),
    WmInputModelSet,
    /// WM hint property writes; a later barrier qualifies server acceptance.
    ClientDecorationSet(X11Request),
    CloseButtonSet(X11Request),
    AcceptFocusSet(X11Request),
    NormalSizeHintsSet(X11Request),
    /// Whether WM advice was sent; WM effects remain unproven.
    WindowControlSent(bool),
    /// A context creation was sent, without implicit server acceptance.
    GraphicsContextCreated {
        context: X11GraphicsContext,
        request: X11Request,
    },
    /// FreeGC was sent and local context tokens were invalidated.
    GraphicsContextFreed(X11Request),
    /// Last tile write, if any; no server acceptance/presentation assurance.
    SurfaceUploaded(Option<X11Request>),
}

/// Worker scheduling, initialization, connection or completion failure.
#[derive(Clone, Debug)]
pub enum X11WorkerError {
    /// The unfinished-request bound is occupied. The operation was not accepted.
    Backpressure,
    /// Queue shutdown was observed or the worker terminated.
    Closed,
    Cancelled,
    AlreadyTaken,
    WouldDeadlock,
    /// Explicit factory initialization or a core operation failed.
    /// Shared errors retain diagnostics without cloning cookie or socket state.
    Connection(Arc<X11Error>),
    WorkerSpawn(Arc<std::io::Error>),
    /// Factory or worker panicked. Accepted completions are terminated exactly once.
    WorkerPanicked,
}

impl fmt::Display for X11WorkerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Backpressure => formatter.write_str("X11 worker capacity occupied"),
            Self::Closed => formatter.write_str("X11 worker closed"),
            Self::Cancelled => formatter.write_str("X11 operation cancelled before execution"),
            Self::AlreadyTaken => formatter.write_str("X11 completion already taken"),
            Self::WouldDeadlock => {
                formatter.write_str("cannot wait for native work on its worker thread")
            }
            Self::Connection(error) => {
                write!(formatter, "X11 connection operation failed: {error}")
            }
            Self::WorkerSpawn(error) => write!(formatter, "X11 worker spawn failed: {error}"),
            Self::WorkerPanicked => formatter.write_str("X11 factory or worker panicked"),
        }
    }
}

impl std::error::Error for X11WorkerError {}

/// Submission rejection returning the original operation intact for caller retry.
#[derive(Debug)]
pub struct X11SubmissionError {
    pub error: X11WorkerError,
    pub operation: X11Operation,
}

/// Local lifecycle independent of protocol success: queued work can be cancelled;
/// running work cannot roll back. Completed holds a result until Taken transfers it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11OperationStatus {
    /// Accepted but not executing; cancellation can suppress it.
    Queued,
    /// Core execution began and cannot be rolled back.
    Running,
    Completed,
    Taken,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Completion {
    status: X11OperationStatus,
    result: Option<Result<X11OperationResult, X11WorkerError>>,
    waker: Option<Waker>,
    abandoned: bool,
    queue: Weak<Shared>,
}

type SharedCompletion = Arc<Mutex<Completion>>;

struct Job {
    id: u64,
    operation: X11Operation,
    completion: SharedCompletion,
    retirement: Option<RetirementResource>,
}

struct QueueState {
    next_id: u64,
    queued: VecDeque<Job>,
    /// Submitted (not retirement) jobs still occupying capacity.
    unfinished: BTreeMap<u64, SharedCompletion>,
    admission: Vec<Waker>,
}

struct Shared {
    state: Mutex<QueueState>,
    closing: AtomicBool,
    sender: SyncSender<()>,
    // One-shot readiness watch of a main-context event source (GDK's X connection poll fd).
    event_watch: Mutex<Option<Waker>>,
}

impl Shared {
    fn push(
        self: &Arc<Self>,
        mut state: MutexGuard<'_, QueueState>,
        operation: X11Operation,
        retirement: Option<RetirementResource>,
    ) -> X11OperationFuture {
        state.next_id += 1;
        let id = state.next_id;
        let completion = Arc::new(Mutex::new(Completion {
            status: X11OperationStatus::Queued,
            result: None,
            waker: None,
            abandoned: false,
            queue: Arc::downgrade(self),
        }));
        if retirement.is_none() {
            state.unfinished.insert(id, Arc::clone(&completion));
        }
        state.queued.push_back(Job {
            id,
            operation,
            completion: Arc::clone(&completion),
            retirement,
        });
        drop(state);
        self.notify();
        X11OperationFuture {
            id,
            queue: Arc::downgrade(self),
            completion,
            cancel_on_drop: retirement.is_none(),
        }
    }

    fn retire_resource(
        self: &Arc<Self>,
        resource: RetirementResource,
    ) -> Result<X11DetachedOperation, X11WorkerError> {
        let state = lock(&self.state);
        if self.closing.load(Ordering::Acquire) {
            return Err(X11WorkerError::Closed);
        }
        Ok(self
            .push(state, resource.operation(), Some(resource))
            .detach())
    }

    fn close(&self) {
        self.closing.store(true, Ordering::Release);
        self.publish_admission();
        // Shutdown wakes the worker but never joins socket operations.
        self.notify();
    }

    // Blocks for the next job wake; an armed event watch bounds the wait so the socket is
    // checked periodically. False once the channel is gone.
    fn wait_for_work(&self, receiver: &Receiver<()>) -> bool {
        if lock(&self.event_watch).is_none() {
            return receiver.recv().is_ok();
        }
        !matches!(
            receiver.recv_timeout(X11_EVENT_WATCH_INTERVAL),
            Err(RecvTimeoutError::Disconnected)
        )
    }

    // Fires the armed watch once the connection holds unread input.
    fn check_event_watch(&self, connection: &mut NativeConnection) {
        if lock(&self.event_watch).is_none() || !connection.has_pending_input() {
            return;
        }
        self.wake_event_watch();
    }

    fn wake_event_watch(&self) {
        let waker = lock(&self.event_watch).take();
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    fn notify(&self) {
        // A full channel already holds a pending wake.
        let _ = self.sender.try_send(());
    }

    fn retire(&self, id: u64) {
        lock(&self.state).unfinished.remove(&id);
        self.publish_admission();
    }

    fn publish_admission(&self) {
        let wakers = {
            let mut state = lock(&self.state);
            if !self.closing.load(Ordering::Acquire)
                && state.unfinished.len() >= MAX_X11_WORKER_REQUESTS
            {
                return;
            }
            std::mem::take(&mut state.admission)
        };
        for waker in wakers {
            waker.wake();
        }
    }
}

/// Capacity-observer refusal, separate from an original operation's native result.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11AdmissionError {
    Closed,
}

impl fmt::Display for X11AdmissionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "X11 capacity observation: {self:?}")
    }
}

impl std::error::Error for X11AdmissionError {}

/// Advisory capacity/closure future; weak ownership keeps no worker alive. Readiness reserves
/// no slot, so another submitter can win: rearm after Backpressure.
pub struct X11AdmissionFuture {
    shared: Weak<Shared>,
}

impl Future for X11AdmissionFuture {
    type Output = Result<(), X11AdmissionError>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let Some(shared) = self.shared.upgrade() else {
            return Poll::Ready(Err(X11AdmissionError::Closed));
        };
        let mut state = lock(&shared.state);
        if shared.closing.load(Ordering::Acquire) {
            return Poll::Ready(Err(X11AdmissionError::Closed));
        }
        if state.unfinished.len() < MAX_X11_WORKER_REQUESTS {
            return Poll::Ready(Ok(()));
        }
        if !state
            .admission
            .iter()
            .any(|waker| waker.will_wake(context.waker()))
        {
            state.admission.push(context.waker().clone());
        }
        Poll::Pending
    }
}

struct WorkerHandle {
    shared: Arc<Shared>,
    thread_id: thread::ThreadId,
    thread: Mutex<Option<JoinHandle<()>>>,
    #[cfg(target_os = "linux")]
    wayland_surfaces: Option<crate::wayland::WaylandSurfaceRegistry>,
    #[cfg(target_os = "linux")]
    wayland_clipboard: Option<crate::wayland::WaylandClipboardBridge>,
}

impl Drop for WorkerHandle {
    fn drop(&mut self) {
        // JoinHandle drop detaches; the worker retains its connection until a
        // running operation finishes. A UI destructor never joins socket I/O.
        self.shared.close();
    }
}

struct NativeFutureWake {
    ready: Mutex<bool>,
    changed: std::sync::Condvar,
}

impl std::task::Wake for NativeFutureWake {
    fn wake(self: Arc<Self>) {
        std::task::Wake::wake_by_ref(&self);
    }

    fn wake_by_ref(self: &Arc<Self>) {
        *lock(&self.ready) = true;
        self.changed.notify_one();
    }
}

fn created_resource(
    result: &Result<X11OperationResult, X11WorkerError>,
) -> Option<RetirementResource> {
    match result {
        Ok(
            X11OperationResult::Created { window, .. }
            | X11OperationResult::InputWindowCreated { window, .. }
            | X11OperationResult::ChildWindowCreated { window, .. },
        ) => Some(RetirementResource::Window(*window)),
        Ok(X11OperationResult::DragGrabAcquired(report)) => {
            report.lease.map(RetirementResource::DragGrab)
        }
        Ok(X11OperationResult::CursorCreated(cursor)) => Some(RetirementResource::Cursor(*cursor)),
        _ => None,
    }
}

// Resources created for an already dropped future are retired instead of leaking.
fn complete(completion: &SharedCompletion, result: Result<X11OperationResult, X11WorkerError>) {
    let (waker, abandoned) = {
        let mut state = lock(completion);
        if matches!(
            state.status,
            X11OperationStatus::Completed | X11OperationStatus::Taken
        ) {
            return;
        }
        if state.abandoned {
            state.status = X11OperationStatus::Taken;
            let abandoned =
                created_resource(&result).map(|resource| (resource, state.queue.clone()));
            (state.waker.take(), abandoned)
        } else {
            state.status = X11OperationStatus::Completed;
            state.result = Some(result);
            (state.waker.take(), None)
        }
    };
    if let Some((resource, queue)) = abandoned {
        if let Some(queue) = queue.upgrade() {
            let _ = queue.retire_resource(resource);
        }
    }
    if let Some(waker) = waker {
        waker.wake();
    }
}

fn terminate(shared: &Shared, error: X11WorkerError) {
    shared.closing.store(true, Ordering::Release);
    shared.wake_event_watch();
    let (unfinished, queued) = {
        let mut state = lock(&shared.state);
        (
            std::mem::take(&mut state.unfinished),
            std::mem::take(&mut state.queued),
        )
    };
    shared.publish_admission();
    for job in queued {
        complete(&job.completion, Err(error.clone()));
    }
    for completion in unfinished.into_values() {
        complete(&completion, Err(error.clone()));
    }
}

fn execute(
    connection: &mut X11Connection,
    operation: X11Operation,
) -> (Result<X11OperationResult, X11WorkerError>, bool) {
    if let Err(error) = connection.drain_abandoned_composites() {
        return (
            Err(X11WorkerError::Connection(Arc::new(error))),
            connection.is_closed(),
        );
    }
    // X11Connection explicitly owns framing/transport termination. Local policy,
    // ownership and matched server request errors remain per-job failures.
    use X11OperationResult as R;
    let result = match operation {
        X11Operation::ConfigureCursorPolicy(current) => Ok(R::CursorPolicyChanged {
            previous: connection.set_cursor_policy(current),
            current,
        }),
        X11Operation::QueryCursorCapabilities => {
            connection.cursor_capabilities().map(R::CursorCapabilities)
        }
        X11Operation::CreateCursor(image) => {
            connection.create_native_cursor(image).map(R::CursorCreated)
        }
        X11Operation::CreateGlyphCursor(glyph) => connection
            .create_native_glyph_cursor(glyph)
            .map(R::CursorCreated),
        X11Operation::CreateAnimatedCursor(frames) => connection
            .create_native_cursor_animation(frames)
            .map(R::CursorCreated),
        X11Operation::RetireCursor(cursor) => connection
            .retire_native_cursor(cursor)
            .map(|()| R::CursorRetired),
        X11Operation::ReplaceCursor {
            source,
            destination,
        } => connection
            .replace_native_cursor(source, destination)
            .map(R::CursorReplaced),
        X11Operation::InstallOwnedCursor { window, cursor } => connection
            .install_owned_window_cursor(window, cursor)
            .map(|()| R::CursorInstalled),
        X11Operation::QueryInputDevices => connection
            .query_input_devices()
            .map(|devices| R::InputDevices(Arc::new(devices))),
        X11Operation::GrabInputDevice { request, image } => connection
            .grab_input_device(request, image)
            .map(R::InputGrab),
        X11Operation::UngrabCurrentInputDevice { expected, time } => connection
            .ungrab_current_input_device(expected, time)
            .map(R::InputUngrab),
        X11Operation::QueryInputDetails(device) => connection
            .query_input_details(device)
            .map(|details| R::InputDetails(Arc::new(details))),
        X11Operation::QueryInputTool {
            device,
            property,
            deleted,
        } => connection
            .query_input_tool(device, property, deleted)
            .map(R::InputTool),
        X11Operation::QueryInputPointer { device, window } => connection
            .query_input_pointer(device, window)
            .map(R::InputPointer),
        X11Operation::WarpInputPointer {
            device,
            destination,
            position,
            expected,
        } => connection
            .warp_input_pointer(device, destination, position, expected)
            .map(|()| R::InputWarped),
        X11Operation::AcquireDragGrab {
            window,
            root,
            keys,
            pointer_input,
        } => {
            // A toolkit drag begun while another is active supersedes it, as in GDK.
            connection.supersede_drag_lease();
            connection
                .acquire_drag_grab(window, root, keys, pointer_input)
                .map(|report| R::DragGrabAcquired(Arc::new(report)))
        }
        X11Operation::RetireDragGrab(lease) => {
            connection.retire_drag_grab(lease).map(R::DragGrabReleased)
        }
        X11Operation::ChangeDragCursor { lease, image } => connection
            .change_drag_cursor(lease, image)
            .map(R::DragCursor),
        X11Operation::GrabPointerWithCursor {
            window,
            owner_events,
            events,
            time,
            image,
        } => connection
            .grab_pointer_with_cursor(window, owner_events, events, time, image)
            .map(R::PointerCursorGrab),
        X11Operation::GrabPointerWithCursorConfined {
            window,
            owner_events,
            events,
            confine_to,
            time,
            image,
        } => connection
            .grab_pointer_with_cursor_confined(
                window,
                owner_events,
                events,
                Some(confine_to),
                time,
                image,
            )
            .map(R::PointerCursorGrab),
        X11Operation::WindowHint { window, operation } => connection
            .window_hint_operation(window, operation)
            .map(|()| R::WindowHintSet),
        X11Operation::Desktop(operation) => connection.desktop_operation(operation).map(R::Desktop),
        X11Operation::WindowCore { window, operation } => connection
            .window_core_operation(window, operation)
            .map(R::WindowCore),
        X11Operation::Create { geometry, events } => connection
            .create_window(geometry, events)
            .map(|(window, request)| R::Created {
                window,
                request,
                screen: connection.screen(),
            }),
        X11Operation::CreateOutput {
            parent,
            geometry,
            events,
            override_redirect,
        } => connection
            .create_output_window(parent, geometry, events, override_redirect)
            .map(|(window, request, screen)| R::Created {
                window,
                request,
                screen,
            }),
        X11Operation::CreateOutputWithVisual {
            parent,
            geometry,
            events,
            visual,
            override_redirect,
        } => connection
            .create_output_window_with_visual(parent, geometry, events, visual, override_redirect)
            .map(|(window, request, screen)| R::Created {
                window,
                request,
                screen,
            }),
        X11Operation::CreateChildOutput {
            parent,
            geometry,
            events,
        } => connection
            .create_child_output_window(parent, geometry, events)
            .map(|(window, request)| R::ChildWindowCreated { window, request }),
        X11Operation::CreateChildInput {
            parent,
            geometry,
            events,
        } => connection
            .create_child_input_window(parent, geometry, events)
            .map(|(window, request)| R::ChildWindowCreated { window, request }),
        X11Operation::CreateInput {
            parent,
            geometry,
            events,
            override_redirect,
        } => connection
            .create_input_window_with_policy(parent, geometry, events, override_redirect)
            .map(|(window, request)| R::InputWindowCreated { window, request }),
        X11Operation::Map(window) => connection.map_window(window).map(R::Mapped),
        X11Operation::Configure { window, geometry } => connection
            .configure_window(window, geometry)
            .map(R::Configured),
        X11Operation::Destroy(window) => connection.destroy_window(window).map(R::Destroyed),
        X11Operation::Synchronize => connection.synchronize().map(R::Synchronized),
        X11Operation::RequestSerialSnapshot => {
            connection.request_serial_snapshot().map(R::RequestSerial)
        }
        X11Operation::ReadImage { window, rectangle } => Ok(R::ImageReadback(Box::new(
            connection.read_image(window, rectangle),
        ))),
        X11Operation::SetInputFocus {
            destination,
            revert_to,
            time,
        } => connection
            .set_input_focus(destination, revert_to, time)
            .map(R::InputFocusSent),
        X11Operation::GetInputFocus => connection.get_input_focus().map(R::InputFocusObserved),
        X11Operation::ReadNextMessage => connection.read_message().map(R::Message),
        X11Operation::ReadObservedMessage => {
            connection.read_observed_message().map(R::ObservedMessage)
        }
        X11Operation::PollObservedMessages { maximum } => {
            poll_messages_with(connection, maximum, X11Connection::poll_observed_message)
                .map(R::ObservedMessagesPolled)
        }
        X11Operation::PollMessages { maximum } => {
            poll_messages_with(connection, maximum, X11Connection::poll_message)
                .map(R::MessagesPolled)
        }
        X11Operation::KeyboardMapping => connection.keyboard_mapping().map(R::KeyboardMapped),
        X11Operation::GetKeyboardMapping(query) => connection
            .get_keyboard_mapping(query)
            .map(R::KeyboardMapped),
        X11Operation::ModifierMapping => connection.modifier_mapping().map(R::ModifiersMapped),
        X11Operation::GetModifierMapping(query) => connection
            .get_modifier_mapping(query)
            .map(R::ModifiersMapped),
        X11Operation::QueryGpuProtocol { protocol, offered } => connection
            .query_gpu_protocol(protocol, offered)
            .map(R::GpuProtocolQueried),
        X11Operation::QueryDri3Modifiers {
            window,
            depth,
            bits_per_pixel,
        } => connection
            .query_dri3_modifiers(window, depth, bits_per_pixel)
            .map(R::Dri3ModifiersQueried),
        X11Operation::SelectPresentEvents { window, mask } => connection
            .select_present_events(window, mask)
            .map(R::PresentEventsSelected),
        X11Operation::DeselectPresentEvents(selection) => connection
            .deselect_present_events(selection)
            .map(R::PresentEventsDeselected),
        X11Operation::QueryPresentCapabilities(window) => connection
            .query_present_capabilities(window)
            .map(R::PresentCapabilitiesQueried),
        X11Operation::NotifyPresentMsc {
            selection,
            serial,
            schedule,
        } => connection
            .notify_present_msc(selection, serial, schedule)
            .map(R::PresentMscRequested),
        X11Operation::DiscoverOutputsOnScreen { screen, options } => connection
            .discover_outputs_for_screen(screen, &options)
            .map(R::OutputsDiscovered),
        X11Operation::DiscoverOutputs(options) => connection
            .discover_outputs(&options)
            .map(R::OutputsDiscovered),
        X11Operation::SetOutputScale { output, scale } => connection
            .set_output_scale(output, scale)
            .map(|()| R::OutputScaleSet),
        X11Operation::ClearOutputScale(output) => connection
            .clear_output_scale(output)
            .map(|()| R::OutputScaleSet),
        X11Operation::ObserveDesktopSettings { screen } => {
            Ok(R::DesktopSettings(connection.desktop_settings(screen)))
        }
        X11Operation::WatchOutputs => connection.watch_outputs().map(R::OutputWatchInstalled),
        X11Operation::UnwatchOutputs(watch) => connection
            .unwatch_outputs(watch)
            .map(|()| R::OutputWatchRemoved),
        X11Operation::CurrentOutputWatch => {
            Ok(R::OutputWatchCurrent(connection.current_output_watch()))
        }
        X11Operation::ObserveOutputEvent { watch, event } => {
            let current = connection.output_event_is_current(watch, &event);
            Ok(R::OutputEventObserved { event, current })
        }
        X11Operation::ReadScreenIccProfile => connection
            .read_screen_icc_profile()
            .map(R::ScreenIccProfileRead),
        X11Operation::SubscribeScreenIccProfile => {
            connection
                .subscribe_screen_icc_profile()
                .map(|(state, subscription)| R::ScreenIccSubscribed {
                    state,
                    subscription,
                })
        }
        X11Operation::UnsubscribeScreenIccProfile(subscription) => connection
            .unsubscribe_screen_icc_profile(subscription)
            .map(|()| R::ScreenIccUnsubscribed),
        X11Operation::CurrentScreenIccSubscription => Ok(R::ScreenIccSubscriptionCurrent(
            connection.current_screen_icc_subscription(),
        )),
        X11Operation::ObserveScreenIccEvent {
            subscription,
            event,
        } => Ok(R::ScreenIccEventObserved(
            connection.observe_screen_icc_event(subscription, &event),
        )),
        X11Operation::InternAtom {
            name,
            only_if_exists,
        } => connection
            .intern_atom(&name, only_if_exists)
            .map(R::AtomInterned),
        X11Operation::AtomNameId(id) => connection
            .observed_atom(id)
            .and_then(|atom| connection.get_atom_name(atom))
            .map(R::AtomName),
        X11Operation::ChangeProperty {
            window,
            property,
            property_type,
            data,
        } => connection
            .change_property(window, property, property_type, &data)
            .map(R::PropertyChanged),
        X11Operation::SetTitle { window, title } => {
            connection.set_title(window, &title).map(|()| R::TitleSet)
        }
        X11Operation::SetWindowClass { window, class } => connection
            .set_window_class(window, &class)
            .map(R::WindowClassSet),
        X11Operation::RegisterDeleteWindow(window) => connection
            .register_delete_window(window)
            .map(R::DeleteWindowRegistered),
        X11Operation::DeleteWindowMessage(window) => connection
            .send_delete_window(window)
            .map(R::DeleteWindowSent),
        X11Operation::ConfigureWmInputModel { window, model } => connection
            .configure_wm_input_model(window, model)
            .map(|()| R::WmInputModelSet),
        X11Operation::ConfigureClientDecoration { window, policy } => connection
            .configure_client_decoration(window, policy)
            .map(R::ClientDecorationSet),
        X11Operation::ConfigureCloseButton { window, policy } => connection
            .configure_close_button(window, policy)
            .map(R::CloseButtonSet),
        X11Operation::ConfigureAcceptFocus {
            window,
            accept_focus,
        } => connection
            .configure_accept_focus(window, accept_focus)
            .map(R::AcceptFocusSet),
        X11Operation::SetNormalSizeHints { window, hints } => connection
            .configure_normal_size_hints(window, hints)
            .map(R::NormalSizeHintsSet),
        X11Operation::RequestWindowControl { window, action } => connection
            .request_window_control(window, action)
            .map(R::WindowControlSent),
        X11Operation::CreateGraphicsContext(window) => connection
            .create_graphics_context(window)
            .map(|(context, request)| R::GraphicsContextCreated { context, request }),
        X11Operation::FreeGraphicsContext(context) => connection
            .free_graphics_context(context)
            .map(R::GraphicsContextFreed),
        X11Operation::UploadSurface {
            window,
            context,
            surface,
            position,
        } => connection
            .upload_surface(window, context, &surface, position)
            .map(R::SurfaceUploaded),
    };
    let terminal = connection.is_closed();
    (
        result.map_err(|error| X11WorkerError::Connection(Arc::new(error))),
        terminal,
    )
}

fn poll_messages_with<T>(
    connection: &mut X11Connection,
    maximum: usize,
    poll: fn(&mut X11Connection, Duration) -> Result<Option<T>, X11Error>,
) -> Result<X11MessagePollReport<T>, X11Error> {
    if maximum == 0 || maximum > MAX_X11_WORKER_POLL_MESSAGES {
        return Err(X11Error::Limit("worker message poll count"));
    }
    let mut report = X11MessagePollReport {
        maximum,
        polls: 0,
        messages: Vec::with_capacity(maximum),
        stop: X11MessagePollStop::MessageLimit,
        failure: None,
    };
    for _ in 0..maximum {
        report.polls += 1;
        match poll(connection, Duration::ZERO) {
            Ok(Some(message)) => report.messages.push(message),
            Ok(None) => {
                report.stop = X11MessagePollStop::NoCompleteMessage;
                break;
            }
            Err(error) => {
                report.stop = X11MessagePollStop::Failed;
                report.failure = Some(Arc::new(error));
                break;
            }
        }
    }
    Ok(report)
}

enum NativeConnection {
    X11(X11Connection),
    #[cfg(target_os = "linux")]
    Wayland(crate::wayland::WaylandConnection),
}

impl NativeConnection {
    fn has_pending_input(&mut self) -> bool {
        match self {
            Self::X11(connection) => connection.has_pending_input(),
            #[cfg(target_os = "linux")]
            Self::Wayland(connection) => connection.has_pending_input(),
        }
    }

    fn execute(
        &mut self,
        operation: X11Operation,
    ) -> (Result<X11OperationResult, X11WorkerError>, bool) {
        match self {
            Self::X11(connection) => execute(connection, operation),
            #[cfg(target_os = "linux")]
            Self::Wayland(connection) => connection.execute(operation),
        }
    }
}

fn run_worker(shared: &Shared, receiver: Receiver<()>, mut connection: NativeConnection) {
    while shared.wait_for_work(&receiver) {
        loop {
            if shared.closing.load(Ordering::Acquire) {
                terminate(shared, X11WorkerError::Closed);
                return;
            }
            let Some(job) = lock(&shared.state).queued.pop_front() else {
                break;
            };
            let execute_job = {
                let mut completion = lock(&job.completion);
                let queued = completion.status == X11OperationStatus::Queued;
                if queued {
                    completion.status = X11OperationStatus::Running;
                }
                queued
            };
            if !execute_job {
                shared.retire(job.id);
                continue;
            }
            let (result, terminal) = connection.execute(job.operation);
            if job
                .retirement
                .is_some_and(|resource| resource.must_close(&result))
            {
                shared.close();
            }
            if terminal {
                shared.closing.store(true, Ordering::Release);
            }
            shared.retire(job.id);
            let terminal_error = if terminal {
                match &result {
                    Err(error) => Some(error.clone()),
                    Ok(X11OperationResult::MessagesPolled(report)) => report
                        .failure
                        .as_ref()
                        .map(|error| X11WorkerError::Connection(Arc::clone(error))),
                    _ => None,
                }
            } else {
                None
            };
            complete(&job.completion, result);
            if let Some(error) = terminal_error {
                terminate(shared, error);
                return;
            }
        }
        shared.check_event_watch(&mut connection);
    }
    terminate(shared, X11WorkerError::Closed);
}

/// Scheduling handle for one worker; accepted jobs are FIFO and queued cancellation skips
/// execution. Last-handle drop requests shutdown; queued work becomes Closed.
#[derive(Clone)]
pub struct X11Worker {
    handle: Arc<WorkerHandle>,
}

impl X11Worker {
    // Only known futures completed by this independent worker may use this synchronous bridge;
    // Widget/custom futures and Context tasks must stay asynchronous (no event loop is pumped).
    pub(crate) fn wait_native<F: Future>(&self, future: F) -> Result<F::Output, X11WorkerError> {
        self.wait_native_until(future, None)
            .map(|result| result.ok_or(X11WorkerError::Cancelled))?
    }

    /// wait_native bounded by a deadline: Ok(None) once it passes with the future unfinished.
    pub(crate) fn wait_native_until<F: Future>(
        &self,
        future: F,
        deadline: Option<std::time::Instant>,
    ) -> Result<Option<F::Output>, X11WorkerError> {
        if thread::current().id() == self.handle.thread_id {
            return Err(X11WorkerError::WouldDeadlock);
        }
        let wake = Arc::new(NativeFutureWake {
            ready: Mutex::new(false),
            changed: std::sync::Condvar::new(),
        });
        let waker = Waker::from(wake.clone());
        let mut context = Context::from_waker(&waker);
        let mut future = std::pin::pin!(future);
        loop {
            *lock(&wake.ready) = false;
            if let Poll::Ready(result) = future.as_mut().poll(&mut context) {
                return Ok(Some(result));
            }
            let ready = lock(&wake.ready);
            match deadline {
                None => drop(
                    wake.changed
                        .wait_while(ready, |ready| !*ready)
                        .unwrap_or_else(PoisonError::into_inner),
                ),
                Some(deadline) => {
                    let Some(remaining) =
                        deadline.checked_duration_since(std::time::Instant::now())
                    else {
                        return Ok(None);
                    };
                    drop(
                        wake.changed
                            .wait_timeout_while(ready, remaining, |ready| !*ready)
                            .unwrap_or_else(PoisonError::into_inner),
                    );
                }
            }
        }
    }

    /// Arms GDK's event-source watch: the waker fires once on unread input or close, replacing
    /// an earlier one; the worker checks at once. False when the worker is already closed.
    pub(crate) fn watch_events(&self, waker: &Waker) -> bool {
        let shared = &self.handle.shared;
        if shared.closing.load(Ordering::Acquire) {
            return false;
        }
        let previous = lock(&shared.event_watch).replace(waker.clone());
        drop(previous);
        // A close that ran before the waker was stored would never wake it.
        if shared.closing.load(Ordering::Acquire) {
            let retired = lock(&shared.event_watch).take();
            drop(retired);
            return false;
        }
        shared.notify();
        true
    }

    pub(crate) fn shares_connection_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.handle, &other.handle)
    }

    /// Spawns using only an explicit factory and returns without waiting for setup; factory failure
    /// becomes the accepted jobs' error and later submissions are rejected Closed.
    pub fn with_factory<F>(factory: F) -> Result<Self, X11WorkerError>
    where
        F: FnOnce() -> Result<X11Connection, X11Error> + Send + 'static,
    {
        let (sender, receiver) = sync_channel(1);
        let shared = Arc::new(Shared {
            state: Mutex::new(QueueState {
                next_id: 0,
                queued: VecDeque::new(),
                unfinished: BTreeMap::new(),
                admission: Vec::new(),
            }),
            closing: AtomicBool::new(false),
            sender,
            event_watch: Mutex::new(None),
        });
        let worker_shared = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("hex-toolkit-x11-core".into())
            .spawn(move || {
                // A worker panic must still complete every accepted future.
                let result = catch_unwind(AssertUnwindSafe(|| match factory() {
                    Ok(connection) => {
                        run_worker(&worker_shared, receiver, NativeConnection::X11(connection))
                    }
                    Err(error) => {
                        terminate(&worker_shared, X11WorkerError::Connection(Arc::new(error)))
                    }
                }));
                if result.is_err() {
                    terminate(&worker_shared, X11WorkerError::WorkerPanicked);
                }
            })
            .map_err(|error| X11WorkerError::WorkerSpawn(Arc::new(error)))?;
        let thread_id = thread.thread().id();
        Ok(Self {
            handle: Arc::new(WorkerHandle {
                shared,
                thread_id,
                thread: Mutex::new(Some(thread)),
                #[cfg(target_os = "linux")]
                wayland_surfaces: None,
                #[cfg(target_os = "linux")]
                wayland_clipboard: None,
            }),
        })
    }

    /// Spawns a native Linux Wayland worker thread, connecting to the compositor synchronously
    /// on the worker thread so connection failures can fall back cleanly to X11.
    #[cfg(target_os = "linux")]
    pub(crate) fn with_wayland(
        display_name: Option<String>,
    ) -> Result<(Self, crate::x11::X11Setup), X11WorkerError> {
        let (sender, receiver) = sync_channel(1);
        let shared = Arc::new(Shared {
            state: Mutex::new(QueueState {
                next_id: 0,
                queued: VecDeque::new(),
                unfinished: BTreeMap::new(),
                admission: Vec::new(),
            }),
            closing: AtomicBool::new(false),
            sender,
            event_watch: Mutex::new(None),
        });
        let surfaces = crate::wayland::WaylandSurfaceRegistry::default();
        let clipboard = crate::wayland::WaylandClipboardBridge::default();
        let worker_shared = Arc::clone(&shared);
        let worker_surfaces = surfaces.clone();
        let worker_clipboard = clipboard.clone();
        let (init_tx, init_rx) = sync_channel::<Result<crate::x11::X11Setup, Arc<X11Error>>>(1);
        let thread = thread::Builder::new()
            .name("hex-toolkit-wayland".into())
            .spawn(move || {
                let result = catch_unwind(AssertUnwindSafe(|| {
                    match crate::wayland::WaylandConnection::connect(
                        display_name.as_deref(),
                        worker_surfaces,
                        worker_clipboard,
                    ) {
                        Ok(connection) => {
                            let setup = connection.setup();
                            let _ = init_tx.send(Ok(setup));
                            run_worker(
                                &worker_shared,
                                receiver,
                                NativeConnection::Wayland(connection),
                            );
                        }
                        Err(error) => {
                            let error = Arc::new(error);
                            let _ = init_tx.send(Err(Arc::clone(&error)));
                            terminate(&worker_shared, X11WorkerError::Connection(error));
                        }
                    }
                }));
                if result.is_err() {
                    terminate(&worker_shared, X11WorkerError::WorkerPanicked);
                }
            })
            .map_err(|error| X11WorkerError::WorkerSpawn(Arc::new(error)))?;
        let setup = match init_rx.recv() {
            Ok(Ok(setup)) => setup,
            Ok(Err(error)) => {
                let _ = thread.join();
                return Err(X11WorkerError::Connection(error));
            }
            Err(_) => {
                let _ = thread.join();
                return Err(X11WorkerError::WorkerPanicked);
            }
        };
        let thread_id = thread.thread().id();
        Ok((
            Self {
                handle: Arc::new(WorkerHandle {
                    shared,
                    thread_id,
                    thread: Mutex::new(Some(thread)),
                    wayland_surfaces: Some(surfaces),
                    wayland_clipboard: Some(clipboard),
                }),
            },
            setup,
        ))
    }

    pub(crate) fn is_wayland(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.handle.wayland_surfaces.is_some()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn begin_wayland_frame(&self) -> Option<crate::wayland::WaylandFrameBatch> {
        self.handle.wayland_surfaces.as_ref()?.begin_frame()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn wayland_surface(&self, window_id: u32) -> Option<crate::wayland::WaylandSurfaceHandles> {
        self.handle.wayland_surfaces.as_ref()?.get(window_id)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn mark_wayland_gpu_bound(&self, window_id: u32) {
        if let Some(surfaces) = self.handle.wayland_surfaces.as_ref() {
            surfaces.mark_gpu_bound(window_id);
        }
    }

    /// True on X11 and on Wayland compositors advertising `zxdg_decoration_manager_v1`.
    /// False on Wayland compositors that require client-side decorations (e.g. GNOME Mutter).
    pub(crate) fn supports_server_decorations(&self) -> bool {
        #[cfg(target_os = "linux")]
        if let Some(surfaces) = self.handle.wayland_surfaces.as_ref() {
            return surfaces.supports_server_decorations();
        }
        true
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn wayland_clipboard(&self) -> Option<crate::wayland::WaylandClipboardBridge> {
        self.handle.wayland_clipboard.clone()
    }

    /// Move an explicitly initialized connection to the worker. This method does
    /// not open a socket; all earlier setup responsibility remains with the caller.
    pub fn from_connection(connection: X11Connection) -> Result<Self, X11WorkerError> {
        Self::with_factory(move || Ok(connection))
    }

    /// Observe unfinished-slot availability or closure; readiness reserves no slot.
    pub fn wait_for_capacity(&self) -> Result<X11AdmissionFuture, X11AdmissionError> {
        if self.is_closed() {
            return Err(X11AdmissionError::Closed);
        }
        Ok(X11AdmissionFuture {
            shared: Arc::downgrade(&self.handle.shared),
        })
    }

    /// Submits without waiting for capacity, returning rejected input intact.
    pub fn submit(
        &self,
        operation: X11Operation,
    ) -> Result<X11OperationFuture, X11SubmissionError> {
        let shared = &self.handle.shared;
        let state = lock(&shared.state);
        let error = if shared.closing.load(Ordering::Acquire) {
            X11WorkerError::Closed
        } else if state.unfinished.len() >= MAX_X11_WORKER_REQUESTS {
            X11WorkerError::Backpressure
        } else {
            return Ok(shared.push(state, operation, None));
        };
        Err(X11SubmissionError { error, operation })
    }

    /// Mandatory owned-window retirement bypasses the capacity bound; dropping the ticket never
    /// cancels cleanup.
    pub fn retire_window(&self, window: X11Window) -> Result<X11DetachedOperation, X11WorkerError> {
        self.handle
            .shared
            .retire_resource(RetirementResource::Window(window))
    }

    // The owner must retire this mapping before admitting a replacement use of the same window;
    // FIFO order places this unmap after submitted grabs and before the replacement.
    pub(crate) fn retire_window_mapping(
        &self,
        window: X11Window,
    ) -> Result<X11DetachedOperation, X11WorkerError> {
        self.handle
            .shared
            .retire_resource(RetirementResource::WindowMapping(window))
    }

    pub fn retire_drag_grab(
        &self,
        lease: crate::x11::drag_grab::X11DragGrabLease,
    ) -> Result<X11DetachedOperation, X11WorkerError> {
        self.handle
            .shared
            .retire_resource(RetirementResource::DragGrab(lease))
    }

    pub fn retire_cursor(
        &self,
        cursor: crate::x11::X11CursorLease,
    ) -> Result<X11DetachedOperation, X11WorkerError> {
        self.handle
            .shared
            .retire_resource(RetirementResource::Cursor(cursor))
    }

    /// Requests cooperative shutdown without joining native work. Running requests may finish;
    /// queued jobs are closed.
    pub fn request_shutdown(&self) {
        self.handle.shared.close();
    }

    /// Whether shutdown or terminal worker failure has been observed.
    pub fn is_closed(&self) -> bool {
        self.handle.shared.closing.load(Ordering::Acquire)
    }

    /// Join only an already finished worker. A running socket operation returns
    /// false immediately. Repeated joins succeed.
    pub fn try_join(&self) -> Result<bool, X11WorkerError> {
        let mut thread = lock(&self.handle.thread);
        if thread.as_ref().is_some_and(|handle| !handle.is_finished()) {
            return Ok(false);
        }
        match thread.take() {
            Some(handle) => handle
                .join()
                .map(|_| true)
                .map_err(|_| X11WorkerError::WorkerPanicked),
            None => Ok(true),
        }
    }
}

/// Owned non-Clone completion with a weak queue reference; Drop requests queued cancellation while
/// running work continues.
pub struct X11OperationFuture {
    id: u64,
    queue: Weak<Shared>,
    completion: SharedCompletion,
    cancel_on_drop: bool,
}

/// Awaitable original completion without queued cancellation on drop; shutdown completes pending
/// work as Closed. A submitted request, not native acceptance.
pub struct X11DetachedOperation {
    inner: X11OperationFuture,
}

impl X11DetachedOperation {
    pub const fn id(&self) -> u64 {
        self.inner.id()
    }

    pub fn status(&self) -> X11OperationStatus {
        self.inner.status()
    }
}

impl fmt::Debug for X11DetachedOperation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("X11DetachedOperation")
            .field("id", &self.id())
            .field("status", &self.status())
            .finish()
    }
}

impl Future for X11DetachedOperation {
    type Output = Result<X11OperationResult, X11WorkerError>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.get_mut().inner).poll(context)
    }
}

impl X11OperationFuture {
    pub fn detach(mut self) -> X11DetachedOperation {
        self.cancel_on_drop = false;
        X11DetachedOperation { inner: self }
    }

    /// Local queue identity, independent of X11's wire request sequence.
    pub const fn id(&self) -> u64 {
        self.id
    }

    pub fn status(&self) -> X11OperationStatus {
        lock(&self.completion).status
    }

    /// Cancels only while Queued; capacity stays occupied until FIFO cleanup. Returns false once
    /// execution or terminal completion begins.
    pub fn cancel(&self) -> bool {
        let waker = {
            let mut state = lock(&self.completion);
            if state.status != X11OperationStatus::Queued {
                return false;
            }
            state.status = X11OperationStatus::Completed;
            state.result = Some(Err(X11WorkerError::Cancelled));
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
        true
    }
}

impl Future for X11OperationFuture {
    type Output = Result<X11OperationResult, X11WorkerError>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        if self.queue.upgrade().is_none() {
            complete(&self.completion, Err(X11WorkerError::Closed));
        }
        let mut state = lock(&self.completion);
        if state.status == X11OperationStatus::Taken {
            return Poll::Ready(Err(X11WorkerError::AlreadyTaken));
        }
        if let Some(result) = state.result.take() {
            state.status = X11OperationStatus::Taken;
            state.waker = None;
            return Poll::Ready(result);
        }
        if !state
            .waker
            .as_ref()
            .is_some_and(|waker| waker.will_wake(context.waker()))
        {
            state.waker = Some(context.waker().clone());
        }
        Poll::Pending
    }
}

impl Drop for X11OperationFuture {
    fn drop(&mut self) {
        let abandoned = {
            let mut state = lock(&self.completion);
            state.abandoned = true;
            state.waker = None;
            let result = state.result.take();
            if result.is_some() {
                state.status = X11OperationStatus::Taken;
            }
            result.as_ref().and_then(created_resource)
        };
        if let (Some(resource), Some(queue)) = (abandoned, self.queue.upgrade()) {
            let _ = queue.retire_resource(resource);
        }
        if self.cancel_on_drop {
            self.cancel();
        }
    }
}
