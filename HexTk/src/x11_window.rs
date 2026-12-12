//! Module: hex_toolkit::x11_window
//! Purpose: Bind one local Window composition to an explicitly created X11 window.
//! Created: 2026-10-06
//! Architecture: Weak Window/HeaderBar hooks schedule real X11Worker operations.
//! Caller polling owns progress; core replies never establish WM adoption or painting.
//! HeaderBar input frames route direct weak child targets at explicit rational scale.
//! Resizable policy merges ICCCM min/max hints using caller initial physical size.

use crate::box_layout::BoxMeasurement;
use crate::check_button::CheckButton;
use crate::entry::Entry;
use crate::geometry::{GeometryError, PixelDimensions, PixelRect};
use crate::header_bar::{HeaderBar, HeaderBarChildId, HeaderBarGeometry, WeakHeaderBar};
use crate::input::InputTargetId;
use crate::radio_button::RadioButton;
use crate::scaling::{ScaleFactor, ScalingError};
use crate::signal::HandlerId;
use crate::spin_button::SpinButton;
use crate::switch::Switch;
use crate::widget::{Button, ToggleButton, WidgetError};
use crate::widget_object::OwnedWidget;
use crate::window::{WeakWindow, Window, WindowControlRequest};
use crate::x11::{
    X11ClientDecoration, X11CloseButtonPolicy, X11Event, X11EventKind, X11EventMask, X11FocusTime,
    X11InputEvent, X11NormalSizeHints, X11Request, X11Window, X11WindowClass, X11WindowControl,
    X11WindowGeometry, X11WindowTitle,
};
use crate::x11_input::{
    X11InputAdapter, X11InputError, X11InputRoutingOutcome, X11InputWindowId, X11KeyAction,
    X11WindowInputMetadata,
};
use crate::x11_keyboard::{X11KeyReleaseDisposition, X11KeyboardMapper};
use crate::x11_worker::{
    X11Operation, X11OperationFuture, X11OperationResult, X11Worker, X11WorkerError,
};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

/// Resize-hint records kept by one binding, oldest first; older records beyond this are dropped.
pub const MAX_RESIZE_HINT_RECORDS: usize = 16;

/// Deferred: worker Backpressure returned the exact hint operation, retained unchanged for retry.
/// Accepted: the original hints written; superseded when policy changed after preparation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11ResizeHintRecord {
    Deferred {
        hints: X11NormalSizeHints,
    },
    Accepted {
        hints: X11NormalSizeHints,
        request: X11Request,
        superseded: bool,
    },
}

/// Native creation policy; the worker must belong exclusively to one connection. Construction
/// submits no requests.
#[derive(Debug)]
pub struct X11WindowConfig {
    /// Initial physical root-relative geometry; its dimensions stay the fixed-size constraint when
    /// resizable is false, even after later Configure; no replacement size is discovered.
    pub geometry: X11WindowGeometry,
    /// Core event interests; reading/routing events remains caller responsibility.
    pub events: X11EventMask,
    /// Validated class written before first mapping.
    pub class: X11WindowClass,
    /// Whether initial setup requests Map after all properties.
    pub map: bool,
    /// Explicit timestamp policy for HeaderBar Close advice.
    pub close_time: X11FocusTime,
}

/// Local coordination state; Ready proves setup processing, not visibility.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11WindowBindingState {
    /// No native work has been requested.
    Idle,
    /// Ordered creation/property work is in progress.
    Starting,
    /// Initial setup completed without observed core rejection.
    Ready,
    /// Setup or a terminal scheduling failure stopped progress; close remains explicit.
    Failed,
    /// Earlier dispatched work is retained before destruction.
    Closing,
    /// Cleanup completed or failed.
    Closed,
}

/// Ordered native stages; title, decoration, close/input policy and size hints reconcile after
/// setup.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11WindowStage {
    /// Allocate and send an unmapped root child.
    Create,
    /// Qualify the original Create request.
    CreateBarrier,
    /// Set WM_CLASS before mapping.
    Class,
    /// Set current nullable local title as native UTF8/Latin1 properties.
    Title,
    /// Preserve/register WM_DELETE_WINDOW.
    DeleteProtocol,
    /// Reconcile current titlebar presence to the Motif decoration override.
    Decoration,
    CloseButtonPolicy,
    AcceptFocusHint,
    NormalSizeHints,
    /// Request initial mapping.
    Map,
    /// Observe processing of earlier setup writes.
    SetupBarrier,
    /// Forward an explicit semantic control request.
    Control,
    /// Send explicit geometry; completion does not confirm the observed position.
    Configure,
    /// Request destruction of this binding's exact native token.
    Destroy,
    /// Qualify the original destruction request.
    DestroyBarrier,
}

#[derive(Debug)]
pub enum X11WindowBindingError {
    /// Local owner is destroyed or unavailable.
    OwnerGone,
    /// start was already called, or this state cannot admit the requested action.
    InvalidState,
    /// Only one driver may poll the binding.
    DriverActive,
    /// Invalid initial native geometry.
    InvalidGeometry,
    Scaling(ScalingError),
    /// Native value-preparation failure; no operation was submitted.
    Preparation(crate::x11::X11Error),
    /// Supplied event token belongs to another resource.
    ForeignWindow,
    /// Event payload does not identify the supplied native window.
    EventMismatch,
    /// A genuine destruction observation prevents fresh native dispatch.
    NativeDestroyed,
    /// Worker admission or completion failed terminally.
    Worker(X11WorkerError),
    /// The server rejected, or the worker could not complete, a setup stage.
    Rejected(X11WindowStage),
}

impl fmt::Display for X11WindowBindingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "X11 window binding: {self:?}")
    }
}

impl std::error::Error for X11WindowBindingError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Preparation(error) => Some(error),
            Self::Worker(error) => Some(error),
            _ => None,
        }
    }
}

/// Literal ConfigureNotify geometry. Position is relative to the native parent,
/// which may be a manager reparenting window; no root-coordinate conversion occurs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11WindowConfigureObservation {
    /// Notification recipient, preserved separately from the configured resource.
    pub event_window: u32,
    /// Server-selected inner geometry.
    pub geometry: X11WindowGeometry,
    /// Reported sibling above this window, or zero.
    pub above_sibling: u32,
    pub border_width: u16,
    pub override_redirect: bool,
}

/// Caller-ingested native state, independent of WidgetState and WM adoption. Dirty damage is
/// intent, not rendering proof.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct X11WindowObservation {
    /// Last genuine map/unmap observation; absent before either was ingested.
    pub mapped: Option<bool>,
    /// Last genuine native configuration.
    pub configuration: Option<X11WindowConfigureObservation>,
    /// Genuine DestroyNotify permanently retired this resource lifetime.
    pub destroyed: bool,
    /// At least one genuine Expose has not been acknowledged by the caller.
    pub dirty: bool,
    /// Count of genuine Expose events, used for exact damage acknowledgement.
    pub exposes: u64,
}

/// Native observation classification. Genuine configure/unmap/destroy/focus loss
/// also retires local HeaderBar input; WM offers never close or grant local focus.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11WindowEventEffect {
    Mapped,
    Unmapped,
    Configured,
    /// Genuine DestroyNotify retired new dispatch.
    Destroyed,
    /// Classified WM_DELETE_WINDOW offer, without sender authentication.
    CloseOffered,
    /// Classified WM_TAKE_FOCUS offer, preserving invalid zero timestamps.
    TakeFocusOffered,
    /// Genuine Expose marked caller-owned rendering dirty.
    Exposed,
    /// Synthetic structural/expose observation was ignored.
    SyntheticObservation,
    Unchanged,
}

/// One direct interactive HeaderBar admission, using consistently snapped physical
/// dispatch bounds. Container descendants and builtin decoration buttons are absent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11HeaderInputTarget {
    pub child: HeaderBarChildId,
    /// Weak local input registration.
    pub target: InputTargetId,
    /// Physical router-space hit rectangle.
    pub bounds: PixelRect,
}

#[derive(Debug)]
pub enum X11HeaderInputError {
    /// No installed frame, or it no longer matches the native window or titlebar.
    StaleFrame,
    /// Input routing accepts only core key/button/motion events.
    NotInputEvent,
    /// Metadata root differs from the root actually used for native creation.
    ForeignRoot,
    /// Physical dispatch geometry lies outside the translated event bounds.
    GeometryOutsideWindow,
    Binding(X11WindowBindingError),
    /// Inherited visibility, sensitivity or parent eligibility rejected input.
    Widget(WidgetError),
    Input(X11InputError),
    Scaling(ScalingError),
    Geometry(GeometryError),
}

impl fmt::Display for X11HeaderInputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "X11 HeaderBar input: {self:?}")
    }
}

impl std::error::Error for X11HeaderInputError {}

struct HeaderInputFrame {
    window: X11Window,
    root: u32,
    source: WeakHeaderBar,
    adapter: X11InputAdapter,
    registration: X11InputWindowId,
    targets: Arc<[X11HeaderInputTarget]>,
}

impl HeaderInputFrame {
    fn retire(&self) {
        self.adapter.remove_window(self.registration);
    }
}

fn translated_event_bounds(metadata: X11WindowInputMetadata) -> Result<PixelRect, GeometryError> {
    let overflow = GeometryError::CoordinateOverflow;
    let x = metadata
        .event_bounds
        .x()
        .checked_add(metadata.router_offset_x)
        .ok_or(overflow)?;
    let y = metadata
        .event_bounds
        .y()
        .checked_add(metadata.router_offset_y)
        .ok_or(overflow)?;
    PixelRect::new(
        x,
        y,
        metadata.event_bounds.width(),
        metadata.event_bounds.height(),
    )
}

fn contains_rect(outer: PixelRect, inner: PixelRect) -> bool {
    inner.x() >= outer.x()
        && inner.y() >= outer.y()
        && inner.right() <= outer.right()
        && inner.bottom() <= outer.bottom()
}

// Registers a supported direct HeaderBar child; other bodies are not input targets.
fn register_header_body(
    adapter: &X11InputAdapter,
    id: X11InputWindowId,
    body: &OwnedWidget,
    bounds: PixelRect,
) -> Option<Result<InputTargetId, X11InputError>> {
    Some(if let Some(body) = body.downcast_ref::<Button>() {
        adapter.register_button(id, body, bounds)
    } else if let Some(body) = body.downcast_ref::<ToggleButton>() {
        adapter.register_toggle(id, body, bounds)
    } else if let Some(body) = body.downcast_ref::<Entry>() {
        adapter.register_entry(id, body, bounds)
    } else if let Some(body) = body.downcast_ref::<Switch>() {
        adapter.register_switch(id, body, bounds)
    } else if let Some(body) = body.downcast_ref::<CheckButton>() {
        adapter.register_check(id, body, bounds)
    } else if let Some(body) = body.downcast_ref::<RadioButton>() {
        adapter.register_radio(id, body, bounds)
    } else if let Some(body) = body.downcast_ref::<SpinButton>() {
        adapter.register_spin(id, body, bounds)
    } else {
        return None;
    })
}

fn event_matches(window: X11Window, kind: &X11EventKind) -> bool {
    match kind {
        X11EventKind::CloseRequested { window: target, .. }
        | X11EventKind::TakeFocusRequested { window: target, .. } => *target == window,
        X11EventKind::Input(input) => input.window == window.id(),
        X11EventKind::Crossing(crossing) => crossing.window == window.id(),
        X11EventKind::Focus { window: target, .. }
        | X11EventKind::Expose { window: target, .. }
        | X11EventKind::Destroy { window: target, .. }
        | X11EventKind::Map { window: target, .. }
        | X11EventKind::Unmap { window: target, .. }
        | X11EventKind::Configure { window: target, .. }
        | X11EventKind::PropertyChanged { window: target, .. }
        | X11EventKind::ClientMessage { window: target, .. } => *target == window.id(),
        _ => false,
    }
}

fn matched(request: X11Request, error: &crate::x11::X11RequestError) -> bool {
    error.sequence == request.sequence as u16 && error.major_opcode == request.opcode
}

struct HeaderHook {
    source: WeakHeaderBar,
    handler: HandlerId,
}

struct Prepared {
    stage: X11WindowStage,
    operation: X11Operation,
}

struct Pending {
    stage: X11WindowStage,
    future: X11OperationFuture,
}

struct State {
    lifecycle: X11WindowBindingState,
    next: Option<X11WindowStage>,
    window: Option<X11Window>,
    root: Option<u32>,
    create: Option<X11Request>,
    destroy: Option<X11Request>,
    class: Option<X11WindowClass>,
    prepared: Option<Prepared>,
    pending: Option<Pending>,
    controls: VecDeque<WindowControlRequest>,
    configures: VecDeque<X11WindowGeometry>,
    blocked: Option<X11WorkerError>,
    failure: Option<X11WindowBindingError>,
    setup_requests: Vec<X11Request>,
    observation: X11WindowObservation,
    title_dirty: bool,
    decoration_dirty: bool,
    resizable: bool,
    normal_hints_dirty: bool,
    deletable: bool,
    close_policy_dirty: bool,
    accept_focus: bool,
    focus_hint_dirty: bool,
    map_admitted: bool,
    closing: bool,
    submitted_hints: Option<X11NormalSizeHints>,
    deferred_hints: bool,
    resize_records: VecDeque<X11ResizeHintRecord>,
    resize_records_dropped: u64,
}

impl State {
    fn record_resize(&mut self, record: X11ResizeHintRecord) {
        if self.resize_records.len() == MAX_RESIZE_HINT_RECORDS {
            self.resize_records.pop_front();
            self.resize_records_dropped = self.resize_records_dropped.saturating_add(1);
        }
        self.resize_records.push_back(record);
    }

    fn pending_policy_stage(&self) -> Option<X11WindowStage> {
        if self.close_policy_dirty {
            Some(X11WindowStage::CloseButtonPolicy)
        } else if self.focus_hint_dirty {
            Some(X11WindowStage::AcceptFocusHint)
        } else if self.normal_hints_dirty {
            Some(X11WindowStage::NormalSizeHints)
        } else {
            None
        }
    }

    fn begin_closing(&mut self) {
        self.closing = true;
        if self.lifecycle != X11WindowBindingState::Closed {
            self.lifecycle = X11WindowBindingState::Closing;
        }
    }

    fn fail(&mut self, error: X11WindowBindingError) {
        self.failure.get_or_insert(error);
        self.lifecycle = if self.closing {
            X11WindowBindingState::Closed
        } else {
            X11WindowBindingState::Failed
        };
        self.next = None;
    }

    fn native(&self) -> Result<X11Window, X11WindowBindingError> {
        self.window.ok_or(X11WindowBindingError::InvalidState)
    }
}

struct Inner {
    owner: WeakWindow,
    worker: X11Worker,
    geometry: X11WindowGeometry,
    events: X11EventMask,
    map: bool,
    close_time: X11FocusTime,
    state: RefCell<State>,
    owner_handler: Cell<Option<HandlerId>>,
    header: RefCell<Option<HeaderHook>>,
    header_input: RefCell<Option<Rc<HeaderInputFrame>>>,
    driver: Cell<bool>,
    waker: RefCell<Option<Waker>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        // A running native operation is not cancelled or rolled back.
        if let Some(frame) = self.header_input.get_mut().take() {
            frame.retire();
        }
        if let (Some(owner), Some(id)) = (self.owner.upgrade(), self.owner_handler.take()) {
            owner.disconnect_changed(id);
        }
        if let Some(hook) = self.header.get_mut().take() {
            if let Some(header) = hook.source.upgrade() {
                header.disconnect_window_request(hook.handler);
            }
        }
    }
}

/// Opt-in local binding; weak callbacks never retain the Window or binding. Drive through close
/// to collect a running Create; dropping all handles mid-work can leave the resource alive.
#[derive(Clone)]
pub struct X11WindowBinding {
    inner: Rc<Inner>,
}

impl X11WindowBinding {
    /// Apply the Window's default size to caller-resolved size requests at the given scale,
    /// keeping the caller's origin and policy. No resize and no Create/Map.
    pub fn new_with_default_size(
        owner: &Window,
        worker: X11Worker,
        mut config: X11WindowConfig,
        requests: BoxMeasurement,
        scale: ScaleFactor,
    ) -> Result<(Self, PixelDimensions), X11WindowBindingError> {
        let size = owner
            .resolve_initial_size(requests)
            .map_err(|_| X11WindowBindingError::InvalidGeometry)?;
        let physical = scale
            .snap_rect(size.bounds())
            .map_err(X11WindowBindingError::Scaling)?;
        let narrow = |value: u32| {
            u16::try_from(value)
                .ok()
                .filter(|value| *value != 0)
                .ok_or(X11WindowBindingError::InvalidGeometry)
        };
        config.geometry.width = narrow(physical.width())?;
        config.geometry.height = narrow(physical.height())?;
        Ok((Self::new(owner, worker, config)?, size))
    }

    /// Install weak local observers only (no Create/Map); resizable and close policy are advisory
    /// hints synced on polls, not proof of WM adoption. Fixed sizes must satisfy PixelDimensions.
    pub fn new(
        owner: &Window,
        worker: X11Worker,
        config: X11WindowConfig,
    ) -> Result<Self, X11WindowBindingError> {
        if owner.widget().is_destroyed() {
            return Err(X11WindowBindingError::OwnerGone);
        }
        let (width, height) = (config.geometry.width, config.geometry.height);
        if width == 0
            || height == 0
            || !owner.resizable()
                && PixelDimensions::new(u32::from(width), u32::from(height)).is_err()
        {
            return Err(X11WindowBindingError::InvalidGeometry);
        }
        let state = State {
            lifecycle: X11WindowBindingState::Idle,
            next: None,
            window: None,
            root: None,
            create: None,
            destroy: None,
            class: Some(config.class),
            prepared: None,
            pending: None,
            controls: VecDeque::new(),
            configures: VecDeque::new(),
            blocked: None,
            failure: None,
            setup_requests: Vec::new(),
            observation: X11WindowObservation::default(),
            title_dirty: true,
            decoration_dirty: true,
            resizable: owner.resizable(),
            normal_hints_dirty: true,
            deletable: owner.deletable(),
            close_policy_dirty: true,
            accept_focus: owner.accept_focus(),
            focus_hint_dirty: true,
            map_admitted: false,
            closing: false,
            submitted_hints: None,
            deferred_hints: false,
            resize_records: VecDeque::new(),
            resize_records_dropped: 0,
        };
        let binding = Self {
            inner: Rc::new(Inner {
                owner: owner.downgrade(),
                worker,
                geometry: config.geometry,
                events: config.events,
                map: config.map,
                close_time: config.close_time,
                state: RefCell::new(state),
                owner_handler: Cell::new(None),
                header: RefCell::new(None),
                header_input: RefCell::new(None),
                driver: Cell::new(false),
                waker: RefCell::new(None),
            }),
        };
        let weak = Rc::downgrade(&binding.inner);
        let handler = owner.connect_changed(move |_| {
            if let Some(inner) = weak.upgrade() {
                X11WindowBinding { inner }.changed();
            }
        });
        binding.inner.owner_handler.set(Some(handler));
        binding.refresh_header();
        Ok(binding)
    }

    /// Opt in to actual native creation on subsequent driver polls. Restarting a
    /// completed/failed lifetime requires a fresh binding and fresh native token.
    pub fn start(&self) -> Result<(), X11WindowBindingError> {
        if self.owner().is_none() {
            return Err(X11WindowBindingError::OwnerGone);
        }
        {
            let mut state = self.inner.state.borrow_mut();
            if state.lifecycle != X11WindowBindingState::Idle {
                return Err(X11WindowBindingError::InvalidState);
            }
            state.lifecycle = X11WindowBindingState::Starting;
            state.next = Some(X11WindowStage::Create);
        }
        self.nudge();
        Ok(())
    }

    /// Acquire the sole driver. Dropping it suspends the binding, retaining its accepted
    /// future; drive again to collect late results and finish cleanup.
    pub fn drive(&self) -> Result<X11WindowDriver, X11WindowBindingError> {
        if self.inner.driver.replace(true) {
            return Err(X11WindowBindingError::DriverActive);
        }
        Ok(X11WindowDriver {
            binding: self.clone(),
            finished: false,
        })
    }

    /// Stop admitting controls; keep in-flight work before Destroy and its barrier.
    /// Semantic Close advice alone never invokes this local cleanup operation.
    pub fn close(&self) {
        {
            let mut state = self.inner.state.borrow_mut();
            if state.lifecycle == X11WindowBindingState::Closed {
                return;
            }
            state.begin_closing();
        }
        self.clear_header_input();
        self.nudge();
    }

    /// Current local state, independent of WM/native visibility.
    pub fn state(&self) -> X11WindowBindingState {
        self.inner.state.borrow().lifecycle
    }

    /// Take the resize-hint records in order, with the count of older records dropped at the
    /// MAX_RESIZE_HINT_RECORDS bound since the previous take.
    pub fn take_resize_hint_records(&self) -> (Vec<X11ResizeHintRecord>, u64) {
        let mut state = self.inner.state.borrow_mut();
        let dropped = std::mem::take(&mut state.resize_records_dropped);
        (state.resize_records.drain(..).collect(), dropped)
    }

    /// The error that moved the binding to Failed or ended cleanup early, if any.
    pub fn take_failure(&self) -> Option<X11WindowBindingError> {
        self.inner.state.borrow_mut().failure.take()
    }

    /// Exact Create token once received. A later Destroy invalidates native use.
    pub fn native_window(&self) -> Option<X11Window> {
        let state = self.inner.state.borrow();
        if state.observation.destroyed || state.destroy.is_some() {
            None
        } else {
            state.window
        }
    }

    /// Root actually selected during Create, without querying or guessing a screen.
    pub fn native_root(&self) -> Option<u32> {
        self.inner.state.borrow().root
    }

    /// Last transient worker backpressure; call nudge after external progress.
    pub fn blocked_reason(&self) -> Option<X11WorkerError> {
        self.inner.state.borrow().blocked.clone()
    }

    /// Read caller-ingested observations; no native query or local widget mutation.
    pub fn observation(&self) -> X11WindowObservation {
        self.inner.state.borrow().observation
    }

    /// Clear dirty damage only when no Expose arrived after the given count was observed.
    pub fn acknowledge_expose(&self, exposes: u64) -> bool {
        let mut state = self.inner.state.borrow_mut();
        let current = state.observation.dirty && state.observation.exposes == exposes;
        if current {
            state.observation.dirty = false;
        }
        current
    }

    /// Wake the driver for a retry; no capacity notification or spinning is fabricated.
    pub fn nudge(&self) {
        let waker = self.inner.waker.borrow_mut().take();
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// Ingest a core event already obtained from this connection; the window token proves local
    /// identity, not sender authenticity. Synthetic structural packets are inert.
    pub fn ingest_event(
        &self,
        window: X11Window,
        event: &X11Event,
    ) -> Result<X11WindowEventEffect, X11WindowBindingError> {
        let mut state = self.inner.state.borrow_mut();
        if state.window != Some(window) {
            return Err(X11WindowBindingError::ForeignWindow);
        }
        if !event_matches(window, &event.kind) {
            return Err(X11WindowBindingError::EventMismatch);
        }
        let observation = &mut state.observation;
        let effect = if observation.destroyed {
            X11WindowEventEffect::Unchanged
        } else {
            match &event.kind {
                X11EventKind::CloseRequested { .. } => X11WindowEventEffect::CloseOffered,
                X11EventKind::TakeFocusRequested { .. } => X11WindowEventEffect::TakeFocusOffered,
                X11EventKind::Map { .. }
                | X11EventKind::Unmap { .. }
                | X11EventKind::Configure { .. }
                | X11EventKind::Destroy { .. }
                | X11EventKind::Expose { .. }
                    if event.synthetic =>
                {
                    X11WindowEventEffect::SyntheticObservation
                }
                X11EventKind::Map { .. } => {
                    observation.mapped = Some(true);
                    X11WindowEventEffect::Mapped
                }
                X11EventKind::Unmap { .. } => {
                    observation.mapped = Some(false);
                    X11WindowEventEffect::Unmapped
                }
                X11EventKind::Configure {
                    event_window,
                    geometry,
                    above_sibling,
                    border_width,
                    override_redirect,
                    ..
                } => {
                    observation.configuration = Some(X11WindowConfigureObservation {
                        event_window: *event_window,
                        geometry: *geometry,
                        above_sibling: *above_sibling,
                        border_width: *border_width,
                        override_redirect: *override_redirect,
                    });
                    X11WindowEventEffect::Configured
                }
                X11EventKind::Destroy { .. } => {
                    observation.destroyed = true;
                    observation.mapped = Some(false);
                    X11WindowEventEffect::Destroyed
                }
                X11EventKind::Expose { .. } => {
                    observation.dirty = true;
                    observation.exposes += 1;
                    X11WindowEventEffect::Exposed
                }
                _ => X11WindowEventEffect::Unchanged,
            }
        };
        if effect == X11WindowEventEffect::Destroyed {
            state.begin_closing();
        }
        drop(state);
        let retire_input = !event.synthetic
            && matches!(
                &event.kind,
                X11EventKind::Configure { .. }
                    | X11EventKind::Unmap { .. }
                    | X11EventKind::Destroy { .. }
                    | X11EventKind::Focus { focused: false, .. }
            );
        if retire_input {
            self.clear_header_input();
        }
        self.nudge();
        Ok(effect)
    }

    /// Queue a native Configure in FIFO order; position is parent-relative.
    /// The request is separate from ConfigureNotify; no WM acceptance is inferred.
    pub fn request_configure(
        &self,
        geometry: X11WindowGeometry,
    ) -> Result<(), X11WindowBindingError> {
        if geometry.width == 0 || geometry.height == 0 {
            return Err(X11WindowBindingError::InvalidGeometry);
        }
        self.admissible()?;
        self.inner.state.borrow_mut().configures.push_back(geometry);
        self.nudge();
        Ok(())
    }

    /// Queue a caller window-control action for native WM advice.
    pub fn request_control(
        &self,
        action: WindowControlRequest,
    ) -> Result<(), X11WindowBindingError> {
        self.admissible()?;
        self.inner.state.borrow_mut().controls.push_back(action);
        self.nudge();
        Ok(())
    }

    fn admissible(&self) -> Result<(), X11WindowBindingError> {
        if self.owner().is_none() {
            return Err(X11WindowBindingError::OwnerGone);
        }
        let state = self.inner.state.borrow();
        if state.observation.destroyed {
            return Err(X11WindowBindingError::NativeDestroyed);
        }
        if state.closing
            || !matches!(
                state.lifecycle,
                X11WindowBindingState::Starting | X11WindowBindingState::Ready
            )
        {
            return Err(X11WindowBindingError::InvalidState);
        }
        Ok(())
    }

    fn owner(&self) -> Option<Window> {
        self.inner
            .owner
            .upgrade()
            .filter(|owner| !owner.widget().is_destroyed())
    }

    fn changed(&self) {
        if self.state() == X11WindowBindingState::Closed {
            return;
        }
        let owner = self.owner();
        {
            let mut state = self.inner.state.borrow_mut();
            state.title_dirty = true;
            state.decoration_dirty = true;
            match &owner {
                Some(owner) => {
                    if state.accept_focus != owner.accept_focus() {
                        state.accept_focus = owner.accept_focus();
                        state.focus_hint_dirty = true;
                    }
                    if state.deletable != owner.deletable() {
                        state.deletable = owner.deletable();
                        state.close_policy_dirty = true;
                    }
                    if state.resizable != owner.resizable() {
                        state.resizable = owner.resizable();
                        state.normal_hints_dirty = true;
                    }
                }
                None => state.begin_closing(),
            }
        }
        let frame = self.inner.header_input.borrow().clone();
        if let Some(frame) = frame {
            self.finish_header_input(&frame);
        }
        self.refresh_header();
        self.nudge();
    }

    fn titlebar_header(&self) -> Option<HeaderBar> {
        let snapshot = self.owner()?.snapshot();
        snapshot
            .titlebar
            .as_ref()?
            .object
            .downcast_ref::<HeaderBar>()
            .cloned()
    }

    // HeaderBar window-control requests are forwarded only from the current titlebar.
    fn refresh_header(&self) {
        let header = self.titlebar_header();
        let current = self
            .inner
            .header
            .borrow()
            .as_ref()
            .and_then(|hook| hook.source.upgrade());
        if let (Some(current), Some(header)) = (&current, &header) {
            if current.widget().shares_state_with(&header.widget()) {
                return;
            }
        }
        let old = self.inner.header.borrow_mut().take();
        if let (Some(old), Some(current)) = (old, current) {
            current.disconnect_window_request(old.handler);
        }
        if let Some(header) = header {
            let weak = Rc::downgrade(&self.inner);
            let handler = header.connect_window_request(move |request| {
                if let Some(inner) = weak.upgrade() {
                    let _ = X11WindowBinding { inner }.request_control(request.action);
                }
            });
            *self.inner.header.borrow_mut() = Some(HeaderHook {
                source: header.downgrade(),
                handler,
            });
        }
    }

    fn detach(&self) {
        self.clear_header_input();
        if let (Some(id), Some(owner)) =
            (self.inner.owner_handler.take(), self.inner.owner.upgrade())
        {
            owner.disconnect_changed(id);
        }
        let hook = self.inner.header.borrow_mut().take();
        if let Some(hook) = hook {
            if let Some(header) = hook.source.upgrade() {
                header.disconnect_window_request(hook.handler);
            }
        }
    }

    /// Register the interactive direct HeaderBar children from the current titlebar geometry,
    /// replacing any earlier frame. Geometry must fit the event bounds; no native requests.
    pub fn install_header_input(
        &self,
        geometry: &HeaderBarGeometry,
        scale: ScaleFactor,
        metadata: X11WindowInputMetadata,
    ) -> Result<Arc<[X11HeaderInputTarget]>, X11HeaderInputError> {
        let (window, root) = self.header_native()?;
        if metadata.root != root {
            return Err(X11HeaderInputError::ForeignRoot);
        }
        let header = self.titlebar_header().ok_or(X11HeaderInputError::Binding(
            X11WindowBindingError::InvalidState,
        ))?;
        header
            .widget()
            .ensure_interactive()
            .map_err(X11HeaderInputError::Widget)?;
        let translated =
            translated_event_bounds(metadata).map_err(X11HeaderInputError::Geometry)?;
        let physical_header = scale
            .snap_rect(geometry.bounds)
            .map_err(X11HeaderInputError::Scaling)?;
        if !contains_rect(translated, physical_header) {
            return Err(X11HeaderInputError::GeometryOutsideWindow);
        }
        let adapter = X11InputAdapter::new();
        let registration = adapter
            .register_window(window, metadata)
            .map_err(X11HeaderInputError::Input)?;
        let captured = header.snapshot();
        let bodies: Vec<_> = captured
            .children
            .iter()
            .map(|child| &child.body)
            .chain(captured.custom_title.iter())
            .collect();
        let mut targets = Vec::new();
        for child in geometry.children.iter().chain(geometry.center.iter()) {
            if !geometry.drawable || !child.drawable {
                continue;
            }
            // The builtin title is a noninteractive container and has no body here.
            let Some(body) = bodies.iter().find(|body| body.id == child.id) else {
                continue;
            };
            let bounds = scale
                .snap_rect(child.rectangle)
                .map_err(X11HeaderInputError::Scaling)?;
            if bounds.is_empty() {
                continue;
            }
            if !contains_rect(physical_header, bounds) || !contains_rect(translated, bounds) {
                return Err(X11HeaderInputError::GeometryOutsideWindow);
            }
            if let Some(target) = register_header_body(&adapter, registration, &body.object, bounds)
            {
                let target = target.map_err(X11HeaderInputError::Input)?;
                targets.push(X11HeaderInputTarget {
                    child: body.id,
                    target,
                    bounds,
                });
            }
        }
        let targets: Arc<[X11HeaderInputTarget]> = targets.into();
        let frame = Rc::new(HeaderInputFrame {
            window,
            root,
            source: header.downgrade(),
            adapter,
            registration,
            targets: targets.clone(),
        });
        let retired = self.inner.header_input.borrow_mut().replace(frame);
        if let Some(retired) = retired {
            retired.retire();
        }
        Ok(targets)
    }

    /// Targets of the installed frame if it still matches the window and titlebar.
    pub fn header_input_targets(&self) -> Option<Arc<[X11HeaderInputTarget]>> {
        self.current_header_input()
            .ok()
            .map(|frame| frame.targets.clone())
    }

    /// Retire local registrations/focus/capture. Held external keyboard mapper state remains
    /// caller-owned and must be reset by it.
    pub fn clear_header_input(&self) -> bool {
        let retired = self.inner.header_input.borrow_mut().take();
        retired.map(|frame| frame.retire()).is_some()
    }

    /// Set explicit local focus in the current frame. This never requests native focus or
    /// interprets a WM focus offer as granted ownership.
    pub fn set_header_input_focus(
        &self,
        target: Option<InputTargetId>,
    ) -> Result<bool, X11HeaderInputError> {
        let frame = self.current_header_input()?;
        frame
            .adapter
            .set_local_focus(frame.registration, target)
            .map_err(X11HeaderInputError::Input)
    }

    /// Route one core input with an explicit key policy; source/synthetic/screen gates run first.
    /// Feed focus-loss events via ingest_event.
    pub fn route_header_input(
        &self,
        source: X11Window,
        event: &X11Event,
        map_key: impl FnOnce(&X11InputEvent) -> X11KeyAction,
    ) -> Result<X11InputRoutingOutcome, X11HeaderInputError> {
        let frame = self.admit_header_event(source, event)?;
        let routing = frame
            .adapter
            .route_event(frame.registration, source, event, map_key);
        self.finish_header_input(&frame);
        routing.map_err(X11HeaderInputError::Input)
    }

    /// Reuse the caller's core mapper and release policy for the current frame; no layout
    /// discovery or native focus synthesis. Retiring a frame cannot reset the mapper.
    pub fn route_header_keyboard(
        &self,
        source: X11Window,
        event: &X11Event,
        mapper: &mut X11KeyboardMapper,
        release: X11KeyReleaseDisposition,
    ) -> Result<X11InputRoutingOutcome, X11HeaderInputError> {
        let frame = self.admit_header_event(source, event)?;
        let routing =
            frame
                .adapter
                .route_with_keyboard(frame.registration, source, event, mapper, release);
        self.finish_header_input(&frame);
        routing.map_err(X11HeaderInputError::Input)
    }

    fn header_native(&self) -> Result<(X11Window, u32), X11HeaderInputError> {
        let state = self.inner.state.borrow();
        let usable = state.lifecycle == X11WindowBindingState::Ready
            && !state.closing
            && !state.observation.destroyed
            && state.destroy.is_none()
            && state.observation.mapped != Some(false);
        match (usable, state.window, state.root) {
            (true, Some(window), Some(root)) => Ok((window, root)),
            _ => Err(X11HeaderInputError::Binding(
                X11WindowBindingError::InvalidState,
            )),
        }
    }

    fn check_header_input(&self, frame: &HeaderInputFrame) -> Result<(), X11HeaderInputError> {
        if self.header_native()? != (frame.window, frame.root) {
            return Err(X11HeaderInputError::StaleFrame);
        }
        let header = self
            .titlebar_header()
            .ok_or(X11HeaderInputError::StaleFrame)?;
        let source = frame
            .source
            .upgrade()
            .ok_or(X11HeaderInputError::StaleFrame)?;
        if !header.widget().shares_state_with(&source.widget()) {
            return Err(X11HeaderInputError::StaleFrame);
        }
        header
            .widget()
            .ensure_interactive()
            .map_err(X11HeaderInputError::Widget)
    }

    fn current_header_input(&self) -> Result<Rc<HeaderInputFrame>, X11HeaderInputError> {
        let frame = self
            .inner
            .header_input
            .borrow()
            .clone()
            .ok_or(X11HeaderInputError::StaleFrame)?;
        match self.check_header_input(&frame) {
            Ok(()) => Ok(frame),
            Err(error) => {
                self.retire_header_input(&frame);
                Err(error)
            }
        }
    }

    // Always retire this exact adapter, including an already replaced in-flight frame.
    fn retire_header_input(&self, frame: &Rc<HeaderInputFrame>) {
        let mut current = self.inner.header_input.borrow_mut();
        if current
            .as_ref()
            .is_some_and(|current| Rc::ptr_eq(current, frame))
        {
            current.take();
        }
        drop(current);
        frame.retire();
    }

    fn finish_header_input(&self, frame: &Rc<HeaderInputFrame>) {
        if self.check_header_input(frame).is_err() {
            self.retire_header_input(frame);
        }
    }

    fn admit_header_event(
        &self,
        source: X11Window,
        event: &X11Event,
    ) -> Result<Rc<HeaderInputFrame>, X11HeaderInputError> {
        let frame = self.current_header_input()?;
        if source != frame.window {
            return Err(X11HeaderInputError::Binding(
                X11WindowBindingError::ForeignWindow,
            ));
        }
        if !matches!(event.kind, X11EventKind::Input(_)) {
            return Err(X11HeaderInputError::NotInputEvent);
        }
        Ok(frame)
    }

    // A prepared operation waiting for worker capacity is dropped once closing makes it moot.
    fn obsolete(&self, stage: X11WindowStage) -> bool {
        let state = self.inner.state.borrow();
        match stage {
            X11WindowStage::DestroyBarrier => false,
            X11WindowStage::Destroy => state.observation.destroyed,
            _ => state.closing,
        }
    }

    fn prepare(&self) -> Result<Option<Prepared>, X11WindowBindingError> {
        let owner = self.owner();
        let mut state = self.inner.state.borrow_mut();
        if owner.is_none() {
            state.begin_closing();
        }
        if state.closing {
            state.controls.clear();
            state.configures.clear();
            state.next = if state.observation.destroyed {
                None
            } else {
                match (state.window, state.destroy) {
                    (Some(_), None) => Some(X11WindowStage::Destroy),
                    (Some(_), Some(_)) => Some(X11WindowStage::DestroyBarrier),
                    (None, _) => None,
                }
            };
            if state.next.is_none() {
                state.lifecycle = X11WindowBindingState::Closed;
            }
        }
        let stage = match state.next {
            Some(stage)
                if state.lifecycle == X11WindowBindingState::Starting
                    && matches!(stage, X11WindowStage::Map | X11WindowStage::SetupBarrier) =>
            {
                state.pending_policy_stage().unwrap_or(stage)
            }
            Some(stage) => stage,
            None if state.lifecycle != X11WindowBindingState::Ready => return Ok(None),
            None if state.title_dirty => X11WindowStage::Title,
            None if state.decoration_dirty => X11WindowStage::Decoration,
            None => match state.pending_policy_stage() {
                Some(stage) => stage,
                None => {
                    let window = state.native()?;
                    let (stage, operation) = if let Some(action) = state.controls.pop_front() {
                        let action = match action {
                            WindowControlRequest::Close => X11WindowControl::Close {
                                time: self.inner.close_time,
                            },
                            WindowControlRequest::Minimize => X11WindowControl::Minimize,
                            WindowControlRequest::Maximize => X11WindowControl::Maximize,
                            WindowControlRequest::Restore => X11WindowControl::Restore,
                        };
                        let operation = X11Operation::RequestWindowControl { window, action };
                        (X11WindowStage::Control, operation)
                    } else if let Some(geometry) = state.configures.pop_front() {
                        (
                            X11WindowStage::Configure,
                            X11Operation::Configure { window, geometry },
                        )
                    } else {
                        return Ok(None);
                    };
                    return Ok(Some(Prepared { stage, operation }));
                }
            },
        };
        let current = || owner.as_ref().ok_or(X11WindowBindingError::OwnerGone);
        let operation = match stage {
            X11WindowStage::Create => X11Operation::Create {
                geometry: self.inner.geometry,
                events: self.inner.events,
            },
            X11WindowStage::CreateBarrier
            | X11WindowStage::SetupBarrier
            | X11WindowStage::DestroyBarrier => X11Operation::Synchronize,
            X11WindowStage::Class => X11Operation::SetWindowClass {
                window: state.native()?,
                class: state
                    .class
                    .take()
                    .ok_or(X11WindowBindingError::InvalidState)?,
            },
            X11WindowStage::Title => {
                let text = current()?
                    .snapshot()
                    .title
                    .as_deref()
                    .unwrap_or("")
                    .to_owned();
                let title =
                    X11WindowTitle::new(text).map_err(X11WindowBindingError::Preparation)?;
                state.title_dirty = false;
                X11Operation::SetTitle {
                    window: state.native()?,
                    title,
                }
            }
            X11WindowStage::DeleteProtocol => X11Operation::RegisterDeleteWindow(state.native()?),
            X11WindowStage::Decoration => {
                let client = current()?.snapshot().client_decorations_requested();
                state.decoration_dirty = false;
                X11Operation::ConfigureClientDecoration {
                    window: state.native()?,
                    policy: if client {
                        X11ClientDecoration::Client
                    } else {
                        X11ClientDecoration::ServerDefault
                    },
                }
            }
            X11WindowStage::CloseButtonPolicy => {
                state.close_policy_dirty = false;
                X11Operation::ConfigureCloseButton {
                    window: state.native()?,
                    policy: if current()?.deletable() {
                        X11CloseButtonPolicy::Enabled
                    } else {
                        X11CloseButtonPolicy::Disabled
                    },
                }
            }
            X11WindowStage::AcceptFocusHint => {
                state.focus_hint_dirty = false;
                X11Operation::ConfigureAcceptFocus {
                    window: state.native()?,
                    accept_focus: current()?.accept_focus(),
                }
            }
            X11WindowStage::NormalSizeHints => {
                let hints = if current()?.resizable() {
                    X11NormalSizeHints::unconstrained()
                } else {
                    let geometry = self.inner.geometry;
                    let fixed =
                        PixelDimensions::new(u32::from(geometry.width), u32::from(geometry.height))
                            .map_err(|_| X11WindowBindingError::InvalidGeometry)?;
                    X11NormalSizeHints::fixed(fixed)
                };
                state.normal_hints_dirty = false;
                X11Operation::SetNormalSizeHints {
                    window: state.native()?,
                    hints,
                }
            }
            X11WindowStage::Map => X11Operation::Map(state.native()?),
            X11WindowStage::Destroy => X11Operation::Destroy(state.native()?),
            X11WindowStage::Control | X11WindowStage::Configure => {
                return Err(X11WindowBindingError::InvalidState);
            }
        };
        Ok(Some(Prepared { stage, operation }))
    }

    fn completed(&self, stage: X11WindowStage, result: Result<X11OperationResult, X11WorkerError>) {
        let mut state = self.inner.state.borrow_mut();
        let starting = state.lifecycle == X11WindowBindingState::Starting;
        let success = match (&result, stage) {
            (
                Ok(X11OperationResult::Created {
                    window,
                    request,
                    screen,
                }),
                X11WindowStage::Create,
            ) => {
                state.window = Some(*window);
                state.root = Some(screen.root);
                state.create = Some(*request);
                true
            }
            (Ok(X11OperationResult::Synchronized(report)), X11WindowStage::CreateBarrier) => {
                !report
                    .errors
                    .iter()
                    .any(|error| state.create.is_some_and(|request| matched(request, error)))
            }
            (Ok(X11OperationResult::WindowClassSet(request)), X11WindowStage::Class)
            | (Ok(X11OperationResult::Mapped(request)), X11WindowStage::Map) => {
                state.setup_requests.push(*request);
                true
            }
            (Ok(X11OperationResult::TitleSet), X11WindowStage::Title) => true,
            (
                Ok(X11OperationResult::DeleteWindowRegistered(request)),
                X11WindowStage::DeleteProtocol,
            )
            | (Ok(X11OperationResult::ClientDecorationSet(request)), X11WindowStage::Decoration)
            | (
                Ok(X11OperationResult::CloseButtonSet(request)),
                X11WindowStage::CloseButtonPolicy,
            )
            | (Ok(X11OperationResult::AcceptFocusSet(request)), X11WindowStage::AcceptFocusHint)
            | (
                Ok(X11OperationResult::NormalSizeHintsSet(request)),
                X11WindowStage::NormalSizeHints,
            ) => {
                // Policy writes are qualified by the setup barrier while starting.
                if starting {
                    state.setup_requests.push(*request);
                }
                if let (X11WindowStage::NormalSizeHints, Some(hints)) =
                    (stage, state.submitted_hints.take())
                {
                    let superseded = state.normal_hints_dirty;
                    state.record_resize(X11ResizeHintRecord::Accepted {
                        hints,
                        request: *request,
                        superseded,
                    });
                }
                true
            }
            (Ok(X11OperationResult::Synchronized(report)), X11WindowStage::SetupBarrier) => {
                !report.errors.iter().any(|error| {
                    state
                        .setup_requests
                        .iter()
                        .any(|request| matched(*request, error))
                })
            }
            (Ok(X11OperationResult::WindowControlSent(_)), X11WindowStage::Control)
            | (Ok(X11OperationResult::Configured(_)), X11WindowStage::Configure) => true,
            (Ok(X11OperationResult::Destroyed(request)), X11WindowStage::Destroy) => {
                state.destroy = Some(*request);
                true
            }
            (Ok(X11OperationResult::Synchronized(report)), X11WindowStage::DestroyBarrier) => {
                !report
                    .errors
                    .iter()
                    .any(|error| state.destroy.is_some_and(|request| matched(request, error)))
            }
            _ => false,
        };
        state.blocked = None;
        let terminal = result.is_err() || self.inner.worker.is_closed();
        if let Err(error) = result {
            state
                .failure
                .get_or_insert(X11WindowBindingError::Worker(error));
        }
        if matches!(
            stage,
            X11WindowStage::Destroy | X11WindowStage::DestroyBarrier
        ) {
            if stage == X11WindowStage::Destroy && success {
                state.next = Some(X11WindowStage::DestroyBarrier);
            } else {
                state.lifecycle = X11WindowBindingState::Closed;
                state.next = None;
            }
            return;
        }
        if state.closing {
            state.next = None;
            return;
        }
        if terminal || !success && starting {
            state.fail(X11WindowBindingError::Rejected(stage));
            return;
        }
        if !starting {
            state.next = None;
            return;
        }
        state.next = match stage {
            X11WindowStage::Create => Some(X11WindowStage::CreateBarrier),
            X11WindowStage::CreateBarrier => Some(X11WindowStage::Class),
            X11WindowStage::Class => Some(X11WindowStage::Title),
            X11WindowStage::Title => Some(X11WindowStage::DeleteProtocol),
            X11WindowStage::DeleteProtocol => Some(X11WindowStage::Decoration),
            X11WindowStage::Decoration
            | X11WindowStage::CloseButtonPolicy
            | X11WindowStage::AcceptFocusHint
            | X11WindowStage::NormalSizeHints => Some(state.pending_policy_stage().unwrap_or(
                if self.inner.map && !state.map_admitted {
                    X11WindowStage::Map
                } else {
                    X11WindowStage::SetupBarrier
                },
            )),
            X11WindowStage::Map => Some(X11WindowStage::SetupBarrier),
            X11WindowStage::SetupBarrier => {
                state.lifecycle = X11WindowBindingState::Ready;
                None
            }
            _ => None,
        };
    }
}

/// Sole caller-driven coordination future; Ready returns the terminal state. No automatic
/// executor, event loop, rendering or WM confirmation.
pub struct X11WindowDriver {
    binding: X11WindowBinding,
    finished: bool,
}

impl Future for X11WindowDriver {
    type Output = X11WindowBindingState;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        if self.finished {
            return Poll::Ready(self.binding.state());
        }
        let binding = self.binding.clone();
        *binding.inner.waker.borrow_mut() = Some(context.waker().clone());
        loop {
            if binding.state() == X11WindowBindingState::Closed {
                binding.detach();
                self.finished = true;
                return Poll::Ready(X11WindowBindingState::Closed);
            }
            let pending = binding.inner.state.borrow_mut().pending.take();
            if let Some(mut pending) = pending {
                match Pin::new(&mut pending.future).poll(context) {
                    Poll::Ready(result) => binding.completed(pending.stage, result),
                    Poll::Pending => {
                        binding.inner.state.borrow_mut().pending = Some(pending);
                        return Poll::Pending;
                    }
                }
                continue;
            }
            let prepared = binding.inner.state.borrow_mut().prepared.take();
            let prepared = match prepared {
                Some(prepared) if binding.obsolete(prepared.stage) => continue,
                Some(prepared) => prepared,
                None => match binding.prepare() {
                    Ok(Some(prepared)) => prepared,
                    Ok(None) if binding.state() == X11WindowBindingState::Closed => continue,
                    Ok(None) => return Poll::Pending,
                    Err(error) => {
                        binding.inner.state.borrow_mut().fail(error);
                        continue;
                    }
                },
            };
            // Accepted operations stay in Pending and retain irreversible progress.
            let stage = prepared.stage;
            let hints = match &prepared.operation {
                X11Operation::SetNormalSizeHints { hints, .. } => Some(*hints),
                _ => None,
            };
            match binding.inner.worker.submit(prepared.operation) {
                Ok(future) => {
                    let mut state = binding.inner.state.borrow_mut();
                    state.submitted_hints = hints;
                    state.deferred_hints = false;
                    state.blocked = None;
                    state.map_admitted |= stage == X11WindowStage::Map;
                    state.pending = Some(Pending { stage, future });
                }
                Err(rejection) if matches!(rejection.error, X11WorkerError::Backpressure) => {
                    let mut state = binding.inner.state.borrow_mut();
                    if let Some(hints) = hints.filter(|_| !state.deferred_hints) {
                        state.deferred_hints = true;
                        state.record_resize(X11ResizeHintRecord::Deferred { hints });
                    }
                    state.blocked = Some(rejection.error);
                    state.prepared = Some(Prepared {
                        stage,
                        operation: rejection.operation,
                    });
                    return Poll::Pending;
                }
                Err(rejection) => {
                    let mut state = binding.inner.state.borrow_mut();
                    state.fail(X11WindowBindingError::Worker(rejection.error));
                }
            }
        }
    }
}

impl Drop for X11WindowDriver {
    fn drop(&mut self) {
        self.binding.inner.driver.set(false);
        self.binding.inner.waker.borrow_mut().take();
    }
}
