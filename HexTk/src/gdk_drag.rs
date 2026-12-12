//! Module: hex_toolkit.gdk_drag
//! Purpose: Own XDND source/destination negotiation and drag completion.
//! Created: 2026-10-27
//! Architecture: Drag contexts own safe metadata and use the X11 worker for XDND v3-v5 messages
//! and direct selection replies. Callers forward native events and supply owned offers. A managed
//! core grab routes input and cursors through one serial pump; drop completion animates a copied
//! icon on the caller timing service. Destinations send status/finish replies and read data;
//! forwarding sources (GTK proxies) complete conversions through futures.
//! Protocol: https://www.freedesktop.org/wiki/Specifications/XDND/

use crate::gdk_device::GdkDevice;
use crate::gdk_values::GdkAtom;
use crate::gdk_window::{GdkWindow, GdkWindowError};
use crate::signal::{HandlerId, Signal};
use crate::x11::{
    X11Atom, X11AtomName, X11DesktopOperation, X11DesktopResult, X11Event, X11EventKind,
    X11NativeDesktopOperation, X11NativeDesktopResult, X11PeerWindow, X11PropertyData, X11Request,
};
use crate::x11_worker::{X11Operation, X11OperationResult, X11Worker, X11WorkerError};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::rc::Rc;

const DRAG_RETURN_DURATION_US: i64 = 500_000;
const DRAG_RETURN_INTERVAL_MS: u64 = 17;
const DRAG_ICON_EXTENT: u16 = 100;
const MANAGED_CURSOR_ACTIONS: usize = 6;
const XDND_VERSION: u32 = 5;
const XDND_MIN_VERSION: u32 = 3;
const XDND_VERSION_SHIFT: u32 = 24;
const XDND_MORE_TARGETS: u32 = 1;
const XDND_INLINE_TARGETS: usize = 3;
const XDND_MESSAGE_WORDS: usize = 5;
const XDND_MESSAGE_FORMAT: u8 = 32;
const XDND_COORDINATE_SHIFT: u32 = 16;
const XDND_ACCEPT: u32 = 1;
const XDND_WANTS_POSITION: u32 = 2;
/// Word count requested when reading a peer's XdndTypeList property.
const XDND_TYPE_LIST_WORDS: u32 = 1 << 16;
const PREDEFINED_ATOM: u32 = 4;
const ROOT_DROP_TARGETS: [&str; 2] = [
    "application/x-rootwindow-drop",
    "application/x-rootwin-drop",
];
pub const GDK_DRAG_SELECTION_NAME: &str = "XdndSelection";
const DRAG_ATOMS: [&str; 20] = [
    "XdndAware",
    "XdndProxy",
    "XdndEnter",
    "XdndPosition",
    "XdndStatus",
    "XdndLeave",
    "XdndDrop",
    "XdndFinished",
    GDK_DRAG_SELECTION_NAME,
    "XdndTypeList",
    "XdndActionCopy",
    "XdndActionMove",
    "XdndActionLink",
    "XdndActionAsk",
    "XdndActionPrivate",
    "XdndActionList",
    "TARGETS",
    "TIMESTAMP",
    "DELETE",
    "NULL",
];

#[derive(Debug)]
pub enum GdkDragError {
    Presentation(Box<crate::widget::WidgetDragError>),
    Window(GdkWindowError),
    Worker(X11WorkerError),
    Native(crate::x11::X11Error),
    DisplayMismatch,
    InvalidOffer,
    InvalidAction,
    InvalidState,
    UnsupportedProtocol(GdkDragProtocol),
    WrongReply,
    SelectionNotOwned,
    Event(crate::gdk_event::GdkEventError),
    EventQueueUnavailable,
    DeviceQuery(crate::gdk_device::GdkDeviceQueryError),
    Desktop(crate::gdk_desktop::GdkDesktopError),
    Controller(crate::event_controller::ControllerError),
    Scheduling(crate::context::ContextError),
    FrameClock(crate::frame_pacing::GdkFrameClockError),
    Selection(crate::x11_selection::X11SelectionError),
    SelectionData(crate::selection_data::SelectionDataError),
    Keymap(crate::gdk_keymap::GdkKeymapError),
}

impl std::fmt::Display for GdkDragError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "GDK drag: {self:?}")
    }
}

impl std::error::Error for GdkDragError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkDragProtocol {
    None,
    Xdnd,
    RootWindow,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GdkDragProtocolInfo {
    pub protocol: GdkDragProtocol,
    pub target: Option<X11PeerWindow>,
    pub version: Option<u32>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum GdkDragAction {
    Copy = 1 << 1,
    Move = 1 << 2,
    Link = 1 << 3,
    Private = 1 << 4,
    Ask = 1 << 5,
}

impl GdkDragAction {
    const ALL: [Self; 5] = [Self::Copy, Self::Move, Self::Link, Self::Private, Self::Ask];

    fn atom_name(self) -> &'static str {
        match self {
            Self::Copy => "XdndActionCopy",
            Self::Move => "XdndActionMove",
            Self::Link => "XdndActionLink",
            Self::Private => "XdndActionPrivate",
            Self::Ask => "XdndActionAsk",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GdkDragActions(u32);

impl GdkDragActions {
    pub fn new(actions: impl IntoIterator<Item = GdkDragAction>) -> Self {
        Self(
            actions
                .into_iter()
                .fold(0, |bits, action| bits | action as u32),
        )
    }

    pub const fn bits(self) -> u32 {
        self.0
    }

    pub const fn contains(self, action: GdkDragAction) -> bool {
        self.0 & action as u32 != 0
    }
}

#[derive(Clone)]
pub struct GdkDragOffer {
    pub target: GdkAtom,
    pub property_type: GdkAtom,
    pub data: X11PropertyData,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkDragCancelReason {
    User,
    NoTarget,
    SelectionLost,
    Rejected,
    Error,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkDragPhase {
    Dragging,
    DropSent,
    Finished,
    Cancelled,
}

#[derive(Clone)]
pub struct GdkDragPayload {
    pub property_type: GdkAtom,
    pub data: X11PropertyData,
}

#[derive(Clone)]
pub enum GdkDragSelectionRequest {
    Data { target: GdkAtom, time: u32 },
    Delete { time: u32 },
}

pub type GdkDragSelectionProvider = dyn Fn(
    &GdkDragContext,
    &GdkDragSelectionRequest,
) -> Result<Option<GdkDragPayload>, GdkDragError>;

pub type GdkDragSelectionFuture = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<Option<GdkDragPayload>, GdkDragError>>>,
>;

/// Provider whose conversions complete later, such as data read from another drag.
pub type GdkDragSelectionForwarder =
    dyn Fn(&GdkDragContext, &GdkDragSelectionRequest) -> GdkDragSelectionFuture;

#[derive(Clone)]
enum DragSourceProvider {
    Immediate(Rc<GdkDragSelectionProvider>),
    Forwarding(Rc<GdkDragSelectionForwarder>),
}

enum DragSourceOffer {
    Ready(GdkDragOffer),
    Deferred(GdkAtom),
}

impl DragSourceOffer {
    fn target(&self) -> &GdkAtom {
        match self {
            Self::Ready(offer) => &offer.target,
            Self::Deferred(target) => target,
        }
    }
}

struct NativeOffer {
    target: X11Atom,
    property_type: Option<X11Atom>,
    value: DragSourceOffer,
}

#[derive(Clone)]
pub struct WeakGdkDragContext(std::rc::Weak<DragInner>);

impl WeakGdkDragContext {
    pub fn upgrade(&self) -> Option<GdkDragContext> {
        self.0.upgrade().map(GdkDragContext)
    }

    pub fn same_context(&self, context: &GdkDragContext) -> bool {
        self.0.ptr_eq(&Rc::downgrade(&context.0))
    }
}

/// Source window registration in a caller-owned event runtime; no strong runtime is kept.
#[derive(Clone)]
struct DragEventBinding {
    runtime: crate::context::WeakEventRuntime,
    native: crate::gdk_desktop::WeakGdkNativeDisplay,
    widget: crate::widget::WeakWidgetState,
    window: crate::gdk_event::GdkEventWindow,
    root: X11PeerWindow,
    screen: crate::gdk_desktop::GdkScreen,
}

struct DragState {
    device: GdkDevice,
    destination: Option<X11PeerWindow>,
    protocol: GdkDragProtocol,
    proxy: Option<X11PeerWindow>,
    version: u32,
    selected: Option<GdkDragAction>,
    suggested: Option<GdkDragAction>,
    phase: GdkDragPhase,
    awaiting_status: bool,
    find_client: Option<X11PeerWindow>,
    last_position: Option<(i32, i32, u32)>,
    last_sent: Option<(i32, i32, u32, Option<GdkDragAction>)>,
    hotspot: (i16, i16),
    succeeded: Option<bool>,
    start_position: Option<(i32, i32)>,
}

// Source state pins the concrete body while its context lives, until drag-end
// retires the association. Widget/model slots use weak contexts to avoid cycles.
struct DragWidgetSource {
    token: crate::identity::OwnerId,
    display: crate::gdk_desktop::GdkDisplay,
    visible: Rc<Cell<bool>>,
    body: crate::widget_object::OwnedWidget,
    prepare_failure: Option<Box<dyn FnOnce(&GdkDragContext, GdkDragCancelReason)>>,
    finish: Option<Box<dyn FnOnce(&GdkDragContext)>>,
    result_claimed: bool,
    finish_ready: bool,
}

impl Drop for DragWidgetSource {
    fn drop(&mut self) {
        self.visible.set(false);
        self.display.unregister_local_drag_source(self.token);
    }
}

struct DragInner {
    source: GdkWindow,
    source_peer: X11PeerWindow,
    worker: X11Worker,
    offers: Vec<NativeOffer>,
    provider: Option<DragSourceProvider>,
    actions: Cell<GdkDragActions>,
    advertised_actions: Cell<Option<GdkDragActions>>,
    advertised_targets: Cell<bool>,
    event_binding: RefCell<Option<DragEventBinding>>,
    widget_source: RefCell<Option<DragWidgetSource>>,
    widget_source_bound: Cell<bool>,
    widget_icon: crate::widget::WidgetDragIconState,
    managed: RefCell<Option<Rc<DragManagedSession>>>,
    action_cursors: RefCell<[Option<crate::gdk_desktop::GdkCursor>; MANAGED_CURSOR_ACTIONS]>,
    drop_done_started: Cell<bool>,
    drop_done_settled: Cell<bool>,
    drop_failure_handled: Cell<bool>,
    drop_animation: RefCell<std::rc::Weak<DragDropAnimation>>,
    start_time: Cell<u32>,
    atoms: BTreeMap<&'static str, X11Atom>,
    atom_type: X11Atom,
    icon: Option<GdkWindow>,
    owned_icon: RefCell<Option<GdkWindow>>,
    state: RefCell<DragState>,
    action_changed: Signal<Option<GdkDragAction>>,
    cancel: Signal<GdkDragCancelReason>,
    finished: Signal<bool>,
    drop_performed: Signal<()>,
}

impl Drop for DragInner {
    fn drop(&mut self) {
        if let Some(icon) = self.owned_icon.get_mut().take() {
            let _ = icon.destroy_queued();
        }
    }
}

#[derive(Clone)]
pub struct GdkDragContext(Rc<DragInner>);

/// Values captured while constructing a source context.
struct DragSourceInit {
    source: GdkWindow,
    device: GdkDevice,
    source_peer: X11PeerWindow,
    worker: X11Worker,
    offers: Vec<NativeOffer>,
    provider: Option<DragSourceProvider>,
    actions: GdkDragActions,
    advertised: bool,
    start_time: u32,
    atoms: BTreeMap<&'static str, X11Atom>,
    atom_type: X11Atom,
    icon: Option<GdkWindow>,
    owned_icon: Option<GdkWindow>,
    last_position: Option<(i32, i32, u32)>,
}

impl GdkDragContext {
    pub fn downgrade(&self) -> WeakGdkDragContext {
        WeakGdkDragContext(Rc::downgrade(&self.0))
    }

    pub fn same_context(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    pub(crate) fn bind_widget_source(
        &self,
        body: crate::widget_object::OwnedWidget,
        prepare_failure: impl FnOnce(&GdkDragContext, GdkDragCancelReason) + 'static,
        finish: impl FnOnce(&GdkDragContext) + 'static,
    ) -> Result<(), GdkDragError> {
        if self.0.widget_source_bound.get()
            || self.phase() != GdkDragPhase::Dragging
            || body.widget_state().is_destroyed()
        {
            return Err(GdkDragError::InvalidState);
        }
        let token = crate::identity::OwnerId::new();
        let display = self.0.source.get_display();
        let visible = Rc::new(Cell::new(false));
        display.register_local_drag_source(
            token,
            &self.0.source,
            &body,
            visible.clone(),
            self.downgrade(),
        )?;
        let source = DragWidgetSource {
            token,
            display,
            visible: visible.clone(),
            body,
            prepare_failure: Some(Box::new(prepare_failure)),
            finish: Some(Box::new(finish)),
            result_claimed: false,
            finish_ready: false,
        };
        let retired = self.0.widget_source.replace(Some(source));
        self.0.widget_source_bound.set(true);
        visible.set(true);
        drop(retired);
        Ok(())
    }

    pub(crate) fn widget_source(&self) -> Option<crate::widget::WidgetState> {
        self.0
            .widget_source
            .borrow()
            .as_ref()
            .map(|source| source.body.widget_state())
    }

    pub(crate) fn widget_source_registered(&self) -> bool {
        self.0.widget_source_bound.get()
    }

    // Failure handlers run before presentation setup, source end afterward (even for an abandoned
    // drop completion); taking the callback stops nested completion ending the source twice.
    fn finish_widget_source_if_terminal(&self) {
        if !matches!(
            self.phase(),
            GdkDragPhase::Finished | GdkDragPhase::Cancelled
        ) || !self.0.drop_done_settled.get()
        {
            return;
        }
        let finish = {
            let mut source = self.0.widget_source.borrow_mut();
            source
                .as_mut()
                .filter(|source| source.finish_ready)
                .and_then(|source| source.finish.take())
        };
        let Some(finish) = finish else {
            return;
        };
        finish(self);
        let retired = self.0.widget_source.borrow_mut().take();
        drop(retired);
    }

    // One claim serves toolkit cancellation and native cancel/finished observers.
    // Nested drop completion cannot retire the source until preparation returns.
    pub(crate) fn prepare_widget_source_finish(&self, reason: Option<GdkDragCancelReason>) {
        let prepare = {
            let mut source = self.0.widget_source.borrow_mut();
            let Some(source) = source.as_mut().filter(|source| !source.result_claimed) else {
                return;
            };
            source.result_claimed = true;
            source.prepare_failure.take()
        };
        if let (Some(reason), Some(prepare)) = (reason, prepare) {
            prepare(self, reason);
        }
        if let Some(source) = self.0.widget_source.borrow_mut().as_mut() {
            source.finish_ready = true;
        }
        self.finish_widget_source_if_terminal();
    }

    pub async fn begin(
        source: &GdkWindow,
        device: &GdkDevice,
        offers: Vec<GdkDragOffer>,
        actions: GdkDragActions,
        icon: Option<&GdkWindow>,
        time: u32,
    ) -> Result<Self, GdkDragError> {
        let offers = offers.into_iter().map(DragSourceOffer::Ready).collect();
        Self::begin_owned(source, device, offers, None, actions, icon, time).await
    }

    pub async fn begin_deferred(
        source: &GdkWindow,
        device: &GdkDevice,
        targets: Vec<GdkAtom>,
        provider: Rc<GdkDragSelectionProvider>,
        actions: GdkDragActions,
        icon: Option<&GdkWindow>,
        time: u32,
    ) -> Result<Self, GdkDragError> {
        let offers = targets.into_iter().map(DragSourceOffer::Deferred).collect();
        let provider = Some(DragSourceProvider::Immediate(provider));
        Self::begin_owned(source, device, offers, provider, actions, icon, time).await
    }

    /// A deferred source whose conversions and DELETE complete through forwarder futures, as
    /// GTK's proxy source forwards them to the drag it proxies; it has no icon of its own.
    pub async fn begin_forwarding(
        source: &GdkWindow,
        device: &GdkDevice,
        targets: Vec<GdkAtom>,
        forwarder: Rc<GdkDragSelectionForwarder>,
        actions: GdkDragActions,
        time: u32,
    ) -> Result<Self, GdkDragError> {
        let offers = targets.into_iter().map(DragSourceOffer::Deferred).collect();
        let provider = Some(DragSourceProvider::Forwarding(forwarder));
        Self::begin_owned(source, device, offers, provider, actions, None, time).await
    }

    async fn begin_owned(
        source: &GdkWindow,
        device: &GdkDevice,
        offers: Vec<DragSourceOffer>,
        provider: Option<DragSourceProvider>,
        actions: GdkDragActions,
        icon: Option<&GdkWindow>,
        time: u32,
    ) -> Result<Self, GdkDragError> {
        if source.get_display() != device.get_display()
            || icon.is_some_and(|icon| icon.get_display() != source.get_display())
        {
            return Err(GdkDragError::DisplayMismatch);
        }
        if offers.is_empty() || actions.bits() == 0 {
            return Err(GdkDragError::InvalidOffer);
        }
        let worker = source.native_display().worker();
        let source_peer = source
            .get_geometry()
            .await
            .map_err(GdkDragError::Window)?
            .native
            .window;
        let atoms = intern_drag_atoms(&worker).await?;
        let mut native_offers: Vec<NativeOffer> = Vec::new();
        for offer in offers {
            if native_offers
                .iter()
                .any(|current| current.value.target().as_str() == offer.target().as_str())
            {
                return Err(GdkDragError::InvalidOffer);
            }
            let target = intern(&worker, offer.target().as_str()).await?;
            let property_type = match &offer {
                DragSourceOffer::Ready(offer) => {
                    Some(intern(&worker, offer.property_type.as_str()).await?)
                }
                DragSourceOffer::Deferred(_) => None,
            };
            native_offers.push(NativeOffer {
                target,
                property_type,
                value: offer,
            });
        }
        let atom_type = intern(&worker, "ATOM").await?;
        let window = source.native_window();
        let targets = native_offers
            .iter()
            .map(|offer| offer.target.id())
            .collect();
        change_atom_list(&worker, window, atoms["XdndTypeList"], atom_type, targets).await?;
        let actions_list = action_atom_ids(&atoms, actions);
        change_atom_list(
            &worker,
            window,
            atoms["XdndActionList"],
            atom_type,
            actions_list,
        )
        .await?;
        let selection = atoms[GDK_DRAG_SELECTION_NAME];
        native(
            &worker,
            X11NativeDesktopOperation::SelectionOwnerSet {
                selection,
                window: Some(window),
                time,
            },
        )
        .await?;
        if !owns_selection(&worker, selection, source_peer).await? {
            return Err(GdkDragError::SelectionNotOwned);
        }
        let (icon, owned_icon) = match icon {
            Some(icon) => (icon.clone(), None),
            None => {
                let screen = source.get_screen().await.map_err(GdkDragError::Window)?;
                let root = drag_peer(&worker, screen.root).await?;
                let icon = create_drag_icon(source, root).await?;
                (icon.clone(), Some(icon))
            }
        };
        Ok(Self::from_source(DragSourceInit {
            source: source.clone(),
            device: device.clone(),
            source_peer,
            worker,
            offers: native_offers,
            provider,
            actions,
            advertised: true,
            start_time: time,
            atoms,
            atom_type,
            icon: Some(icon),
            owned_icon,
            last_position: None,
        }))
    }

    fn from_source(init: DragSourceInit) -> Self {
        Self(Rc::new(DragInner {
            source: init.source,
            source_peer: init.source_peer,
            worker: init.worker,
            offers: init.offers,
            provider: init.provider,
            actions: Cell::new(init.actions),
            advertised_actions: Cell::new(init.advertised.then_some(init.actions)),
            advertised_targets: Cell::new(init.advertised),
            event_binding: RefCell::new(None),
            widget_source: RefCell::new(None),
            widget_source_bound: Cell::new(false),
            widget_icon: crate::widget::WidgetDragIconState::default(),
            managed: RefCell::new(None),
            action_cursors: RefCell::new(std::array::from_fn(|_| None)),
            drop_done_started: Cell::new(false),
            drop_done_settled: Cell::new(false),
            drop_failure_handled: Cell::new(false),
            drop_animation: RefCell::new(std::rc::Weak::new()),
            start_time: Cell::new(init.start_time),
            atoms: init.atoms,
            atom_type: init.atom_type,
            icon: init.icon,
            owned_icon: RefCell::new(init.owned_icon),
            state: RefCell::new(DragState {
                device: init.device,
                destination: None,
                protocol: GdkDragProtocol::None,
                proxy: None,
                version: XDND_VERSION,
                selected: None,
                suggested: None,
                phase: GdkDragPhase::Dragging,
                awaiting_status: false,
                find_client: None,
                last_position: init.last_position,
                start_position: init.last_position.map(|(x, y, _)| (x, y)),
                last_sent: None,
                hotspot: (0, 0),
                succeeded: None,
            }),
            action_changed: Signal::new(),
            cancel: Signal::new(),
            finished: Signal::new(),
            drop_performed: Signal::new(),
        }))
    }

    /// Queries the controlling device's position, then creates the owned native source.
    pub async fn begin_native_for_device(
        source: &GdkWindow,
        device: &GdkDevice,
        targets: Vec<GdkAtom>,
        provider: Option<Rc<GdkDragSelectionProvider>>,
    ) -> Result<Self, GdkDragError> {
        source.ensure_native().map_err(GdkDragError::Window)?;
        if source.get_display() != device.get_display() {
            return Err(GdkDragError::DisplayMismatch);
        }
        let (x, y) = device
            .query_drag_position(source)
            .await
            .map_err(GdkDragError::DeviceQuery)?;
        Self::begin_native_from_point(source, device, targets, provider, x, y).await
    }

    /// Resolves the display's default-seat pointer, queries it and creates the owned native source.
    pub async fn begin_native(
        source: &GdkWindow,
        native: &crate::gdk_desktop::GdkNativeDisplay,
        targets: Vec<GdkAtom>,
        provider: Option<Rc<GdkDragSelectionProvider>>,
    ) -> Result<Self, GdkDragError> {
        source.ensure_native().map_err(GdkDragError::Window)?;
        if native.is_closed()
            || native.identity() != source.get_display()
            || !native
                .worker()
                .shares_connection_with(&source.native_display().worker())
        {
            return Err(GdkDragError::DisplayMismatch);
        }
        let pointer = native
            .get_default_seat()
            .and_then(|seat| seat.get_pointer())
            .ok_or(GdkDragError::InvalidState)?;
        let (x, y) = pointer
            .query_drag_position(source)
            .await
            .map_err(GdkDragError::DeviceQuery)?;
        Self::begin_native_from_point(source, &pointer, targets, provider, x, y).await
    }

    /// Constructs a source context with a new unmapped icon; targets are copied, selection
    /// ownership is separate as in GDK.
    pub async fn begin_native_from_point(
        source: &GdkWindow,
        device: &GdkDevice,
        targets: Vec<GdkAtom>,
        provider: Option<Rc<GdkDragSelectionProvider>>,
        x_root: i32,
        y_root: i32,
    ) -> Result<Self, GdkDragError> {
        if source.get_display() != device.get_display() {
            return Err(GdkDragError::DisplayMismatch);
        }
        source.ensure_native().map_err(GdkDragError::Window)?;
        let worker = source.native_display().worker();
        let geometry = source.get_geometry().await.map_err(GdkDragError::Window)?;
        let screen = source.get_screen().await.map_err(GdkDragError::Window)?;
        let root = drag_peer(&worker, screen.root).await?;
        let atoms = intern_drag_atoms(&worker).await?;
        let atom_type = intern(&worker, "ATOM").await?;
        let mut offers = Vec::new();
        for target in targets {
            offers.push(NativeOffer {
                target: intern(&worker, target.as_str()).await?,
                property_type: None,
                value: DragSourceOffer::Deferred(target),
            });
        }
        let icon = create_drag_icon(source, root).await?;
        Ok(Self::from_source(DragSourceInit {
            source: source.clone(),
            device: device.clone(),
            source_peer: geometry.native.window,
            worker,
            offers,
            provider: provider.map(DragSourceProvider::Immediate),
            actions: GdkDragActions::new([]),
            advertised: false,
            start_time: 0,
            atoms,
            atom_type,
            icon: Some(icon.clone()),
            owned_icon: Some(icon),
            last_position: Some((x_root, y_root, 0)),
        }))
    }

    /// Claims the XDND selection for the captured targets/provider; it never clears a newer
    /// owner's selection.
    pub async fn claim_selection(&self, time: u32) -> Result<(), GdkDragError> {
        self.require_dragging()?;
        let write = native(
            &self.0.worker,
            X11NativeDesktopOperation::SelectionOwnerSet {
                selection: self.get_selection(),
                window: Some(self.0.source.native_window()),
                time,
            },
        )
        .await?;
        let X11NativeDesktopResult::SelectionOwner(owner) = write else {
            return Err(GdkDragError::WrongReply);
        };
        if owner.window != Some(self.0.source_peer) {
            return Err(GdkDragError::SelectionNotOwned);
        }
        self.0.start_time.set(time);
        Ok(())
    }

    pub fn retire_owned_drag_window(&self) -> bool {
        let Some(icon) = self.0.owned_icon.borrow_mut().take() else {
            return false;
        };
        let _ = icon.destroy_queued();
        true
    }

    pub fn get_actions(&self) -> GdkDragActions {
        self.0.actions.get()
    }

    pub fn get_dest_window(&self) -> Option<X11PeerWindow> {
        self.0.state.borrow().destination
    }

    pub fn get_device(&self) -> GdkDevice {
        self.0.state.borrow().device.clone()
    }

    pub fn get_drag_window(&self) -> Option<GdkWindow> {
        self.0.icon.clone()
    }

    pub fn get_protocol(&self) -> GdkDragProtocol {
        self.0.state.borrow().protocol
    }

    pub fn get_selected_action(&self) -> Option<GdkDragAction> {
        self.0.state.borrow().selected
    }

    pub fn get_source_window(&self) -> GdkWindow {
        self.0.source.clone()
    }

    pub fn get_suggested_action(&self) -> Option<GdkDragAction> {
        self.0.state.borrow().suggested
    }

    pub fn list_targets(&self) -> Vec<GdkAtom> {
        self.0
            .offers
            .iter()
            .map(|offer| offer.value.target().clone())
            .collect()
    }

    pub fn phase(&self) -> GdkDragPhase {
        self.0.state.borrow().phase
    }

    pub fn drop_succeeded(&self) -> Option<bool> {
        self.0.state.borrow().succeeded
    }

    pub fn get_selection(&self) -> X11Atom {
        self.0.atoms[GDK_DRAG_SELECTION_NAME]
    }

    /// GTK's X11 drop-reply hook ignores both arguments and sends no acknowledgement; it accepts no
    /// data and finishes no drop. Action negotiation and completion are distinct.
    pub fn drop_reply(&self, _accepted: bool, _time: u32) {}

    pub fn set_device(&self, device: &GdkDevice) -> Result<(), GdkDragError> {
        self.require_dragging()?;
        if device.get_display() != self.0.source.get_display() {
            return Err(GdkDragError::DisplayMismatch);
        }
        self.retire_managed();
        self.0.state.borrow_mut().device = device.clone();
        Ok(())
    }

    pub async fn set_hotspot(&self, x: i16, y: i16) -> Result<(), GdkDragError> {
        self.require_dragging()?;
        self.0.state.borrow_mut().hotspot = (x, y);
        self.position_icon(false).await
    }

    pub(crate) fn presentation_scale(&self) -> crate::scaling::ScaleFactor {
        self.0.state.borrow().last_position.map_or_else(
            || self.0.source.get_scale_factor(),
            |(x, y, _)| self.0.source.scale_at_root_point(x, y),
        )
    }

    pub(crate) fn widget_icon(&self) -> &crate::widget::WidgetDragIconState {
        &self.0.widget_icon
    }

    /// Paints owned physical pixels on the drag window, sized to the surface.
    pub async fn set_icon_surface(
        &self,
        surface: &crate::surface::CpuSurface,
        hotspot: (i16, i16),
    ) -> Result<(), GdkDragError> {
        self.require_dragging()?;
        let icon = self.get_drag_window().ok_or(GdkDragError::InvalidState)?;
        let dimensions = surface.dimensions();
        if u16::try_from(dimensions.width()).is_err() || u16::try_from(dimensions.height()).is_err()
        {
            return Err(GdkDragError::InvalidOffer);
        }
        let scale = icon.get_scale_factor();
        icon.resize(
            scale.physical_to_logical(i64::from(dimensions.width())),
            scale.physical_to_logical(i64::from(dimensions.height())),
        )
        .await
        .map_err(GdkDragError::Window)?;
        let pattern = crate::gdk_window::GdkBackgroundPattern::surface(
            surface.clone(),
            crate::vector_transform::VectorTransform::IDENTITY,
            crate::gdk_window::GdkPatternExtend::None,
        )
        .map_err(GdkDragError::Window)?;
        icon.set_background_pattern(Some(&pattern))
            .map_err(GdkDragError::Window)?;
        self.require_dragging()?;
        self.0.state.borrow_mut().hotspot = hotspot;
        let moved = self.0.state.borrow().last_position.is_some();
        self.position_icon(moved).await
    }

    /// Moves the icon so its hotspot sits at the last pointer position; with show, the icon is
    /// also mapped (when it has a background) and raised.
    async fn position_icon(&self, show: bool) -> Result<(), GdkDragError> {
        let Some(icon) = &self.0.icon else {
            return Ok(());
        };
        let (position, hotspot) = {
            let state = self.0.state.borrow();
            (state.last_position, state.hotspot)
        };
        let Some((x, y, _)) = position else {
            return Ok(());
        };
        let scale = icon.get_root_scale_factor();
        icon.move_window(
            scale.physical_to_logical(i64::from(x) - i64::from(hotspot.0)),
            scale.physical_to_logical(i64::from(y) - i64::from(hotspot.1)),
        )
        .await
        .map_err(GdkDragError::Window)?;
        if show {
            if icon.get_background_pattern().is_some() {
                icon.show_unraised().await.map_err(GdkDragError::Window)?;
            }
            icon.raise().await.map_err(GdkDragError::Window)?;
        }
        // Mapping and newly exposed parts of a moved X11 window need a fresh upload. Retain
        // the prepared surface across same-density motion, but repaint it after native placement.
        let dimensions = icon.get_background_pattern().and_then(|pattern| {
            pattern
                .surface_source()
                .map(|(surface, _, _)| surface.dimensions())
        });
        if let Some(dimensions) = dimensions {
            let region = crate::gdk_window::GdkWindowRegion::new([dimensions.bounds()]);
            // A frame already painting the icon (an overlapping refresh) paints this background.
            let frame = match icon.begin_draw_frame(&region).await {
                Err(crate::gdk_window::GdkWindowError::InvalidDrawingContext) => return Ok(()),
                result => result.map_err(GdkDragError::Window)?,
            };
            icon.end_draw_frame(frame)
                .await
                .map_err(GdkDragError::Window)?;
        }
        Ok(())
    }

    /// Bind actual source-window registration to a caller-owned event runtime.
    /// No widget/native registration is fabricated and no strong runtime is kept.
    pub async fn bind_event_runtime(
        &self,
        native: &crate::gdk_desktop::GdkNativeDisplay,
        runtime: &crate::context::EventRuntime,
    ) -> Result<(), GdkDragError> {
        self.require_dragging()?;
        self.retire_managed();
        if native.identity() != self.0.source.get_display() || native.is_closed() {
            return Err(GdkDragError::DisplayMismatch);
        }
        let windows = crate::gdk_window::GdkWindowDisplay::from_native(native)
            .map_err(GdkDragError::Window)?;
        if windows
            .lookup_native_window(self.0.source_peer.id())
            .is_none_or(|window| {
                !window
                    .downgrade()
                    .shares_state_with(&self.0.source.downgrade())
            })
        {
            return Err(GdkDragError::DisplayMismatch);
        }
        let observed = self
            .0
            .source
            .get_screen()
            .await
            .map_err(GdkDragError::Window)?;
        let screen = (0..native.get_n_screens())
            .filter_map(|index| native.get_screen(index))
            .find(|screen| screen.get_root_window().id() == observed.root)
            .ok_or(GdkDragError::DisplayMismatch)?;
        let device = self.get_device();
        if device.is_retired() || !device.core_pair_authority() {
            return Err(GdkDragError::InvalidState);
        }
        let window = crate::gdk_device::GdkDeviceWindow::new(
            &native.identity(),
            u64::from(self.0.source_peer.id()),
        )
        .map_err(|error| GdkDragError::Window(GdkWindowError::Device(error)))?;
        let widget = runtime
            .event_coordinates()
            .window_widget(&window)
            .ok_or(GdkDragError::EventQueueUnavailable)?;
        let window = crate::gdk_event::GdkEventWindow::new(
            window,
            screen.identity(),
            Some(device),
            Some(native.native_core_keyboard()),
            0,
        )
        .map_err(GdkDragError::Event)?;
        let binding = DragEventBinding {
            runtime: runtime.downgrade(),
            native: native.downgrade(),
            widget: widget.downgrade(),
            root: screen.get_root_window(),
            screen: screen.identity(),
            window,
        };
        let retired = self.0.event_binding.replace(Some(binding));
        drop(retired);
        Ok(())
    }

    pub fn unbind_event_runtime(&self) {
        self.retire_managed();
        let retired = self.0.event_binding.borrow_mut().take();
        drop(retired);
    }

    /// Posts a DragStatus event for the source window to the bound runtime, if any.
    fn queue_source_status(
        &self,
        time: u32,
        synthetic: bool,
        x: i32,
        y: i32,
    ) -> Result<(), GdkDragError> {
        let Some(binding) = self.0.event_binding.borrow().clone() else {
            return Ok(());
        };
        let runtime = binding
            .runtime
            .upgrade()
            .ok_or(GdkDragError::EventQueueUnavailable)?;
        let device = self.get_device();
        if device.is_retired() || !device.core_pair_authority() {
            return Err(GdkDragError::InvalidState);
        }
        let mut event = crate::gdk_event::GdkEvent::new(crate::gdk_event::GdkEventType::DragStatus);
        event
            .set_window(Some(binding.window.clone()))
            .and_then(|()| event.set_device(Some(device)))
            .map_err(GdkDragError::Event)?;
        event.set_send_event(synthetic);
        // GdkEventDND stores signed 16-bit root fields even though drag_motion
        // accepts gint coordinates. The native icon retains full root integers.
        event
            .set_payload(crate::gdk_event::GdkEventPayload::Drag {
                context: Some(Rc::new(self.clone())),
                time,
                root_x: x as i16,
                root_y: y as i16,
            })
            .map_err(GdkDragError::Event)?;
        let weak = self.downgrade();
        runtime.context().post(move || {
            let (Some(runtime), Some(source)) = (binding.runtime.upgrade(), weak.upgrade()) else {
                return;
            };
            if source.0.event_binding.borrow().is_some() && !source.0.source.is_destroyed() {
                let _ = runtime.main_do_event(&event);
            }
        });
        Ok(())
    }

    pub async fn motion(
        &self,
        destination: Option<X11PeerWindow>,
        x: i16,
        y: i16,
        suggested: GdkDragAction,
        time: u32,
    ) -> Result<(), GdkDragError> {
        if !self.get_actions().contains(suggested) {
            return Err(GdkDragError::InvalidAction);
        }
        self.motion_with_actions(
            destination,
            None,
            i32::from(x),
            i32::from(y),
            Some(suggested),
            self.get_actions(),
            time,
        )
        .await
        .map(drop)
    }

    /// GDK drag-motion: true when the position waits for the destination's pending status, false
    /// once it was sent or no destination exists. Root coordinates are physical pixels.
    pub async fn motion_with_actions(
        &self,
        destination: Option<X11PeerWindow>,
        protocol: Option<GdkDragProtocol>,
        x: i32,
        y: i32,
        suggested: Option<GdkDragAction>,
        possible: GdkDragActions,
        time: u32,
    ) -> Result<bool, GdkDragError> {
        self.require_dragging()?;
        self.0.actions.set(possible);
        let (previous, previous_protocol) = {
            let state = self.0.state.borrow();
            (state.destination, state.protocol)
        };
        let changed = destination != previous;
        let resolved = match destination.filter(|_| changed) {
            Some(destination) => {
                let resolved = self
                    .0
                    .source
                    .native_display()
                    .get_drag_protocol(destination)
                    .await?;
                if let Some(protocol) = protocol.filter(|protocol| *protocol != resolved.protocol) {
                    return Err(GdkDragError::UnsupportedProtocol(protocol));
                }
                if resolved.protocol == GdkDragProtocol::None {
                    return Err(GdkDragError::UnsupportedProtocol(resolved.protocol));
                }
                Some(resolved)
            }
            None => {
                if let Some(protocol) = protocol.filter(|protocol| {
                    !changed && destination.is_some() && *protocol != previous_protocol
                }) {
                    return Err(GdkDragError::UnsupportedProtocol(protocol));
                }
                None
            }
        };
        let next_protocol = resolved.map_or(previous_protocol, |value| value.protocol);
        {
            let mut state = self.0.state.borrow_mut();
            state.suggested = suggested;
            state.last_position = Some((x, y, time));
        }
        if destination.is_some() && next_protocol == GdkDragProtocol::Xdnd {
            self.advertise(possible).await?;
        }
        if changed {
            if let Some(previous) = previous.filter(|_| previous_protocol == GdkDragProtocol::Xdnd)
            {
                let recipient = self.0.state.borrow().proxy.unwrap_or(previous);
                let payload = [self.0.source_peer.id(), 0, 0, 0, 0];
                self.send(recipient, previous, "XdndLeave", payload).await?;
            }
            {
                let mut state = self.0.state.borrow_mut();
                state.destination = None;
                state.proxy = None;
                state.awaiting_status = false;
                state.last_sent = None;
            }
            self.emit_action(None);
            if let (Some(resolved), Some(destination)) = (resolved, destination) {
                let recipient = resolved.target.ok_or(GdkDragError::InvalidState)?;
                let version = resolved.version.unwrap_or(XDND_VERSION).min(XDND_VERSION);
                {
                    let mut state = self.0.state.borrow_mut();
                    state.destination = Some(destination);
                    state.proxy = (recipient != destination).then_some(recipient);
                    state.protocol = resolved.protocol;
                    state.version = version;
                }
                if resolved.protocol == GdkDragProtocol::Xdnd {
                    let mut payload = [0; XDND_MESSAGE_WORDS];
                    payload[0] = self.0.source_peer.id();
                    payload[1] = version << XDND_VERSION_SHIFT;
                    if self.0.offers.len() > XDND_INLINE_TARGETS {
                        payload[1] |= XDND_MORE_TARGETS;
                    }
                    for (slot, offer) in payload[2..].iter_mut().zip(&self.0.offers) {
                        *slot = offer.target.id();
                    }
                    self.send(recipient, destination, "XdndEnter", payload)
                        .await?;
                }
            }
            self.queue_source_status(time, true, x, y)?;
        }
        crate::widget::render_drag_icon_widget(self)
            .map_err(|error| GdkDragError::Presentation(Box::new(error)))?;
        if self.widget_icon().has_image() {
            crate::widget::WidgetDragContext::from_native(self.clone())
                .refresh_icon()
                .await
                .map_err(|error| GdkDragError::Presentation(Box::new(error)))?;
        }
        self.position_icon(true).await?;
        let (destination, proxy, awaiting) = {
            let state = self.0.state.borrow();
            (state.destination, state.proxy, state.awaiting_status)
        };
        let Some(destination) = destination else {
            return Ok(false);
        };
        if awaiting {
            return Ok(true);
        }
        if next_protocol == GdkDragProtocol::RootWindow {
            let supported = self
                .0
                .offers
                .iter()
                .any(|offer| ROOT_DROP_TARGETS.contains(&offer.value.target().as_str()));
            self.emit_action(if supported { suggested } else { None });
            return self.queue_source_status(time, false, x, y).map(|()| false);
        }
        let position = (u32::from(x as u16) << XDND_COORDINATE_SHIFT) | u32::from(y as u16);
        let action = suggested.map_or(0, |action| self.0.atoms[action.atom_name()].id());
        let payload = [self.0.source_peer.id(), 0, position, time, action];
        self.send(
            proxy.unwrap_or(destination),
            destination,
            "XdndPosition",
            payload,
        )
        .await?;
        let mut state = self.0.state.borrow_mut();
        state.awaiting_status = true;
        state.last_sent = Some((x, y, time, suggested));
        Ok(false)
    }

    /// Publishes the full target list (when it does not fit XdndEnter) and the action list.
    async fn advertise(&self, actions: GdkDragActions) -> Result<(), GdkDragError> {
        let window = self.0.source.native_window();
        if !self.0.advertised_targets.get() && self.0.offers.len() > XDND_INLINE_TARGETS {
            let targets = self
                .0
                .offers
                .iter()
                .map(|offer| offer.target.id())
                .collect();
            let property = self.0.atoms["XdndTypeList"];
            change_atom_list(&self.0.worker, window, property, self.0.atom_type, targets).await?;
            self.0.advertised_targets.set(true);
        }
        if self.0.advertised_actions.get() != Some(actions) {
            self.0.advertised_actions.set(None);
            let values = action_atom_ids(&self.0.atoms, actions);
            let property = self.0.atoms["XdndActionList"];
            change_atom_list(&self.0.worker, window, property, self.0.atom_type, values).await?;
            self.0.advertised_actions.set(Some(actions));
        }
        Ok(())
    }

    pub async fn drop(&self, time: u32) -> Result<X11Request, GdkDragError> {
        self.require_dragging()?;
        self.retire_managed();
        let (destination, proxy) = {
            let state = self.0.state.borrow();
            if state.protocol != GdkDragProtocol::Xdnd {
                return Err(GdkDragError::UnsupportedProtocol(state.protocol));
            }
            if state.awaiting_status || state.selected.is_none() {
                return Err(GdkDragError::InvalidState);
            }
            (
                state.destination.ok_or(GdkDragError::InvalidState)?,
                state.proxy,
            )
        };
        let payload = [self.0.source_peer.id(), 0, time, 0, 0];
        let request = self
            .send(
                proxy.unwrap_or(destination),
                destination,
                "XdndDrop",
                payload,
            )
            .await?;
        self.0.state.borrow_mut().phase = GdkDragPhase::DropSent;
        self.0.drop_performed.emit(&());
        Ok(request)
    }

    /// GDK protocol abort selects no completion policy, releases no selection and emits no
    /// cancel/end. XDND Leave has no timestamp; removal commits before sending.
    pub async fn abort_protocol(&self, _time: u32) -> Result<(), GdkDragError> {
        self.leave_destination().await
    }

    async fn leave_destination(&self) -> Result<(), GdkDragError> {
        let (destination, proxy, protocol) = {
            let mut state = self.0.state.borrow_mut();
            (state.destination.take(), state.proxy, state.protocol)
        };
        if let Some(destination) = destination.filter(|_| protocol == GdkDragProtocol::Xdnd) {
            let payload = [self.0.source_peer.id(), 0, 0, 0, 0];
            self.send(
                proxy.unwrap_or(destination),
                destination,
                "XdndLeave",
                payload,
            )
            .await?;
        }
        Ok(())
    }

    /// Ends a forwarding source as GTK destroys a proxy source: XdndLeave to its target, then its
    /// XdndSelection is released; no cancel, finished or drop-done signal is emitted.
    pub async fn end_forwarding(&self, time: u32) -> Result<(), GdkDragError> {
        let left = self.leave_destination().await;
        self.0.state.borrow_mut().phase = GdkDragPhase::Cancelled;
        let released = self.release_selection(time).await;
        left.and(released)
    }

    pub async fn abort(&self, reason: GdkDragCancelReason, time: u32) -> Result<(), GdkDragError> {
        self.abort_complete(Some(reason), time).await
    }

    pub(crate) async fn cancel_widget_source(&self, time: u32) -> Result<(), GdkDragError> {
        self.abort_complete(None, time).await
    }

    async fn abort_complete(
        &self,
        reason: Option<GdkDragCancelReason>,
        time: u32,
    ) -> Result<(), GdkDragError> {
        self.retire_managed();
        let retry_unprepared = reason.is_none()
            && self
                .0
                .widget_source
                .borrow()
                .as_ref()
                .is_some_and(|source| !source.result_claimed);
        if self.phase() == GdkDragPhase::Finished
            || (self.phase() == GdkDragPhase::Cancelled && !retry_unprepared)
        {
            return Err(GdkDragError::InvalidState);
        }
        {
            let mut state = self.0.state.borrow_mut();
            state.phase = GdkDragPhase::Cancelled;
            state.succeeded = Some(false);
        }
        let left = self.leave_destination().await;
        let released = self.release_selection(time).await;
        match reason {
            Some(reason) => self.0.cancel.emit(&reason),
            None => self.prepare_widget_source_finish(Some(GdkDragCancelReason::Error)),
        }
        self.drop_done(false).await;
        left.and(released)
    }

    pub async fn handle_event(&self, event: &X11Event) -> Result<bool, GdkDragError> {
        let selection = self.get_selection();
        let in_progress = matches!(
            self.phase(),
            GdkDragPhase::Dragging | GdkDragPhase::DropSent
        );
        if let X11EventKind::SelectionRequested(request) = &event.kind {
            if request.owner_window != self.0.source_peer.id()
                || request.selection != selection.id()
                || !in_progress
            {
                return Ok(false);
            }
            return self.answer_selection_request(request).await.map(|()| true);
        }
        if let X11EventKind::SelectionCleared {
            owner_window,
            selection: cleared,
            ..
        } = event.kind
        {
            if !event.synthetic
                && in_progress
                && owner_window == self.0.source_peer.id()
                && cleared == selection.id()
            {
                {
                    let mut state = self.0.state.borrow_mut();
                    state.phase = GdkDragPhase::Cancelled;
                    state.succeeded = Some(false);
                }
                self.retire_managed();
                self.0.cancel.emit(&GdkDragCancelReason::SelectionLost);
                self.drop_done(false).await;
                return Ok(true);
            }
        }
        let Some((window, message_type, words)) = drop_message(event) else {
            return Ok(false);
        };
        if window != self.0.source_peer.id() {
            return Ok(false);
        }
        let (destination, protocol) = {
            let state = self.0.state.borrow();
            (state.destination, state.protocol)
        };
        let Some(destination) = destination else {
            return Ok(false);
        };
        if protocol != GdkDragProtocol::Xdnd || words[0] != destination.id() {
            return Ok(false);
        }
        if message_type == self.0.atoms["XdndStatus"].id() {
            if self.phase() != GdkDragPhase::Dragging {
                return Ok(false);
            }
            self.handle_status(destination, words).await?;
            return Ok(true);
        }
        if message_type == self.0.atoms["XdndFinished"].id() {
            let succeeded = {
                let mut state = self.0.state.borrow_mut();
                if state.phase != GdkDragPhase::DropSent {
                    return Ok(false);
                }
                // GDK's XdndFinished filter: v5 failure is only a clear accept flag (the action
                // word is not consulted); earlier versions succeed with the selected action.
                let succeeded = if state.version >= XDND_VERSION {
                    words[1] & XDND_ACCEPT != 0
                } else {
                    state.selected.is_some()
                };
                state.phase = GdkDragPhase::Finished;
                state.succeeded = Some(succeeded);
                succeeded
            };
            self.retire_managed();
            let release = self.release_selection(0).await;
            self.0.finished.emit(&succeeded);
            self.drop_done(succeeded).await;
            release?;
            return Ok(true);
        }
        Ok(false)
    }

    async fn handle_status(
        &self,
        destination: X11PeerWindow,
        words: [u32; XDND_MESSAGE_WORDS],
    ) -> Result<(), GdkDragError> {
        let action = if words[1] & XDND_ACCEPT != 0 {
            self.action_from_atom(words[4])
        } else {
            None
        };
        // As in GDK the status rectangle is ignored: every later motion sends a position.
        self.0.state.borrow_mut().awaiting_status = false;
        self.emit_action(action);
        let (position, suggested, sent) = {
            let state = self.0.state.borrow();
            (state.last_position, state.suggested, state.last_sent)
        };
        if let Some((x, y, time)) =
            position.filter(|&(x, y, time)| sent != Some((x, y, time, suggested)))
        {
            let managed = self.0.managed.borrow().clone();
            match managed {
                Some(session) => session.resume_motion(),
                None => {
                    self.motion_with_actions(
                        Some(destination),
                        Some(GdkDragProtocol::Xdnd),
                        x,
                        y,
                        suggested,
                        self.get_actions(),
                        time,
                    )
                    .await?;
                }
            }
        }
        let (x, y) = position.map_or((0, 0), |(x, y, _)| (x, y));
        self.queue_source_status(0, false, x, y)
    }

    /// Converts one XdndSelection request from the captured offers or the provider and notifies
    /// the requestor; provider failures still notify (with no property) before being returned.
    async fn answer_selection_request(
        &self,
        request: &crate::x11::X11SelectionRequestEvent,
    ) -> Result<(), GdkDragError> {
        let selection = self.get_selection();
        if !owns_selection(&self.0.worker, selection, self.0.source_peer).await? {
            return Err(GdkDragError::SelectionNotOwned);
        }
        let requestor = drag_peer(&self.0.worker, request.requestor_window).await?;
        let offer = self
            .0
            .offers
            .iter()
            .find(|offer| offer.target.id() == request.target);
        let time = request.time_ms;
        let mut provider_failure = None;
        let payload = if request.target == self.0.atoms["DELETE"].id() && self.0.provider.is_some()
        {
            match self
                .invoke_provider(&GdkDragSelectionRequest::Delete { time })
                .await
            {
                Ok(_) => Some((self.0.atoms["NULL"], empty_property()?)),
                Err(error) => {
                    provider_failure = Some(error);
                    None
                }
            }
        } else if let Some(offer) = offer {
            match &offer.value {
                DragSourceOffer::Ready(value) => Some((
                    offer.property_type.ok_or(GdkDragError::WrongReply)?,
                    value.data.clone(),
                )),
                DragSourceOffer::Deferred(target) => {
                    let request = GdkDragSelectionRequest::Data {
                        target: target.clone(),
                        time,
                    };
                    match self.invoke_provider(&request).await {
                        Ok(Some(payload)) => Some((
                            intern(&self.0.worker, payload.property_type.as_str()).await?,
                            payload.data,
                        )),
                        Ok(None) => None,
                        Err(error) => {
                            provider_failure = Some(error);
                            None
                        }
                    }
                }
            }
        } else if request.target == self.0.atoms["TARGETS"].id() {
            Some((
                atom_from_id(&self.0.worker, PREDEFINED_ATOM).await?,
                X11PropertyData::from_words(self.target_ids()).map_err(GdkDragError::Native)?,
            ))
        } else if request.target == self.0.atoms["TIMESTAMP"].id() && self.0.start_time.get() != 0 {
            Some((
                intern(&self.0.worker, "INTEGER").await?,
                X11PropertyData::from_words(vec![self.0.start_time.get()])
                    .map_err(GdkDragError::Native)?,
            ))
        } else {
            None
        };
        if !owns_selection(&self.0.worker, selection, self.0.source_peer).await? {
            return Err(GdkDragError::SelectionNotOwned);
        }
        let property = match payload {
            Some((property_type, data)) => {
                let property =
                    atom_from_id(&self.0.worker, request.property.unwrap_or(request.target))
                        .await?;
                native(
                    &self.0.worker,
                    X11NativeDesktopOperation::PeerPropertyChange {
                        window: requestor,
                        property,
                        property_type,
                        data,
                    },
                )
                .await?;
                Some(property)
            }
            None => None,
        };
        // The worker's selection notify validates peer identity and explicit fields.
        let notification = crate::x11::X11SelectionNotifyEvent {
            time_ms: time,
            requestor_window: request.requestor_window,
            selection: request.selection,
            target: request.target,
            property: property.map(X11Atom::id),
        };
        native(
            &self.0.worker,
            X11NativeDesktopOperation::SelectionNotify {
                window: requestor,
                notification,
            },
        )
        .await?;
        provider_failure.map_or(Ok(()), Err)
    }

    /// Answer to a TARGETS request: the offers, DELETE with a provider, TARGETS and TIMESTAMP.
    fn target_ids(&self) -> Vec<u32> {
        let mut targets: Vec<u32> = self
            .0
            .offers
            .iter()
            .map(|offer| offer.target.id())
            .collect();
        if self.0.provider.is_some() {
            targets.push(self.0.atoms["DELETE"].id());
        }
        targets.extend([self.0.atoms["TARGETS"].id(), self.0.atoms["TIMESTAMP"].id()]);
        targets
    }

    pub fn connect_action_changed(
        &self,
        callback: impl Fn(&Option<GdkDragAction>) + 'static,
    ) -> HandlerId {
        self.0.action_changed.connect(callback)
    }

    pub fn connect_cancel(&self, callback: impl Fn(&GdkDragCancelReason) + 'static) -> HandlerId {
        self.0.cancel.connect(callback)
    }

    pub fn connect_dnd_finished(&self, callback: impl Fn(&bool) + 'static) -> HandlerId {
        self.0.finished.connect(callback)
    }

    pub fn connect_drop_performed(&self, callback: impl Fn(&()) + 'static) -> HandlerId {
        self.0.drop_performed.connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.action_changed.disconnect(handler)
            || self.0.cancel.disconnect(handler)
            || self.0.finished.disconnect(handler)
            || self.0.drop_performed.disconnect(handler)
    }

    async fn invoke_provider(
        &self,
        request: &GdkDragSelectionRequest,
    ) -> Result<Option<GdkDragPayload>, GdkDragError> {
        match self.0.provider.clone() {
            Some(DragSourceProvider::Immediate(provider)) => provider(self, request),
            Some(DragSourceProvider::Forwarding(forwarder)) => forwarder(self, request).await,
            None => Ok(None),
        }
    }

    fn require_dragging(&self) -> Result<(), GdkDragError> {
        self.0
            .source
            .ensure_native()
            .map_err(GdkDragError::Window)?;
        if self.phase() != GdkDragPhase::Dragging {
            return Err(GdkDragError::InvalidState);
        }
        Ok(())
    }

    fn action_from_atom(&self, id: u32) -> Option<GdkDragAction> {
        GdkDragAction::ALL.into_iter().find(|action| {
            self.0.actions.get().contains(*action) && self.0.atoms[action.atom_name()].id() == id
        })
    }

    fn emit_action(&self, action: Option<GdkDragAction>) {
        if self.0.state.borrow().selected == action {
            return;
        }
        self.0.state.borrow_mut().selected = action;
        let session = self.0.managed.borrow().clone();
        if let Some(session) = session {
            session.cursor_dirty.set(true);
            session.ensure_pump();
        }
        self.0.action_changed.emit(&action);
    }

    async fn send(
        &self,
        destination: X11PeerWindow,
        window: X11PeerWindow,
        name: &'static str,
        payload: [u32; XDND_MESSAGE_WORDS],
    ) -> Result<X11Request, GdkDragError> {
        send_client_message(
            &self.0.worker,
            destination,
            window,
            self.0.atoms[name],
            payload,
        )
        .await
    }

    async fn release_selection(&self, time: u32) -> Result<(), GdkDragError> {
        let selection = self.get_selection();
        if owns_selection(&self.0.worker, selection, self.0.source_peer).await? {
            native(
                &self.0.worker,
                X11NativeDesktopOperation::SelectionOwnerSet {
                    selection,
                    window: None,
                    time,
                },
            )
            .await?;
        }
        Ok(())
    }
}

/// Marks drop completion settled when its future finishes or is abandoned.
struct DropDoneSettle<'a>(&'a GdkDragContext);

impl Drop for DropDoneSettle<'_> {
    fn drop(&mut self) {
        self.0.0.drop_done_settled.set(true);
        self.0.finish_widget_source_if_terminal();
    }
}

impl GdkDragContext {
    // Widget failure handlers decide presentation before completion starts.
    // This never changes the protocol outcome or an already started completion.
    pub(crate) fn handle_drop_failure(&self) -> bool {
        if self.0.drop_done_started.get() {
            return false;
        }
        self.0.drop_failure_handled.set(true);
        true
    }

    /// The first call owns completion: a successful or handled drop hides the icon, a failed one
    /// animates it back to the start on the bound runtime's timing service.
    pub async fn drop_done(&self, success: bool) {
        if self.0.drop_done_started.replace(true) {
            if self.0.drop_done_settled.get() {
                self.finish_widget_source_if_terminal();
            }
            return;
        }
        let _settle = DropDoneSettle(self);
        self.retire_managed();
        // GTK's drop-done has no result; an icon that cannot animate simply stays put.
        let _ = self.start_drop_done(success).await;
    }

    async fn start_drop_done(&self, success: bool) -> Result<(), GdkDragError> {
        let icon = self.get_drag_window().ok_or(GdkDragError::InvalidState)?;
        icon.ensure_native().map_err(GdkDragError::Window)?;
        if success || self.0.drop_failure_handled.get() {
            icon.hide().await.map_err(GdkDragError::Window)?;
            return Ok(());
        }
        let binding = self
            .0
            .event_binding
            .borrow()
            .clone()
            .ok_or(GdkDragError::EventQueueUnavailable)?;
        let runtime = binding
            .runtime
            .upgrade()
            .ok_or(GdkDragError::EventQueueUnavailable)?;
        let timing = runtime
            .timing_service()
            .filter(|timing| timing.upgrade().is_some())
            .ok_or(GdkDragError::EventQueueUnavailable)?;
        let clock = icon
            .get_frame_clock()
            .await
            .map_err(GdkDragError::Window)?
            .ok_or(GdkDragError::InvalidState)?;
        let geometry = icon.get_geometry().await.map_err(GdkDragError::Window)?;
        let (width, height) = (
            geometry.native.geometry.width,
            geometry.native.geometry.height,
        );
        if width == 0 || height == 0 {
            return Err(GdkDragError::InvalidState);
        }
        let rectangle = crate::x11::X11WindowGeometry {
            x: 0,
            y: 0,
            width,
            height,
        };
        let surface = icon
            .read_image(rectangle)
            .await
            .map_err(GdkDragError::Window)?;
        let pattern = crate::gdk_window::GdkBackgroundPattern::surface(
            surface,
            crate::vector_transform::VectorTransform::IDENTITY,
            crate::gdk_window::GdkPatternExtend::None,
        )
        .map_err(GdkDragError::Window)?;
        let (start, last) = {
            let state = self.0.state.borrow();
            (
                state.start_position.ok_or(GdkDragError::InvalidState)?,
                state.last_position.ok_or(GdkDragError::InvalidState)?,
            )
        };
        let started = clock.get_frame_time().map_err(GdkDragError::FrameClock)?;
        icon.set_background_pattern(Some(&pattern))
            .map_err(GdkDragError::Window)?;
        let animation = Rc::new(DragDropAnimation {
            context: self.clone(),
            runtime: binding.runtime,
            timing,
            scale: icon.get_root_scale_factor(),
            icon,
            clock,
            started,
            start,
            last: (last.0, last.1),
            timer: RefCell::new(None),
            task: Cell::new(None),
            active: Cell::new(true),
        });
        *self.0.drop_animation.borrow_mut() = Rc::downgrade(&animation);
        animation.schedule()
    }

    /// Stops only this animation's scheduling; issued native requests are not rolled back.
    pub fn cancel_drop_animation(&self) -> bool {
        let animation = self.0.drop_animation.borrow().upgrade();
        let Some(animation) = animation.filter(|animation| animation.active.get()) else {
            return false;
        };
        animation.stop();
        if let (Some(runtime), Some(task)) = (animation.runtime.upgrade(), animation.task.take()) {
            runtime.context().cancel(task);
        }
        true
    }
}

/// Failed-drop animation: the icon eases back to the start position while fading out. Like GDK's
/// animation it keeps its context alive and hides the icon when it ends.
struct DragDropAnimation {
    context: GdkDragContext,
    runtime: crate::context::WeakEventRuntime,
    timing: crate::context::WeakRuntimeTimingService,
    icon: GdkWindow,
    scale: crate::scaling::ScaleFactor,
    clock: crate::frame_pacing::GdkFrameClock,
    started: i64,
    start: (i32, i32),
    last: (i32, i32),
    timer: RefCell<Option<crate::context::RuntimeTimer>>,
    task: Cell<Option<crate::context::TaskId>>,
    active: Cell<bool>,
}

impl DragDropAnimation {
    fn current(&self) -> bool {
        self.active.get() && !self.icon.is_destroyed() && self.timing.upgrade().is_some()
    }

    fn stop(&self) {
        self.active.set(false);
        let retired = self.timer.borrow_mut().take();
        drop(retired);
    }

    fn schedule(self: &Rc<Self>) -> Result<(), GdkDragError> {
        let timing = self
            .timing
            .upgrade()
            .ok_or(GdkDragError::EventQueueUnavailable)?;
        let animation = self.clone();
        let timer = timing
            .timeout(DRAG_RETURN_INTERVAL_MS, move || {
                animation.clone().queue_step()
            })
            .map_err(GdkDragError::Scheduling)?;
        *self.timer.borrow_mut() = Some(timer);
        Ok(())
    }

    fn queue_step(self: Rc<Self>) {
        let retired = self.timer.borrow_mut().take();
        drop(retired);
        let Some(runtime) = self.runtime.upgrade().filter(|_| self.current()) else {
            self.stop();
            return;
        };
        let animation = self.clone();
        let task = runtime.context().spawn_local(async move {
            let next = animation.step().await;
            animation.task.set(None);
            if !matches!(next, Ok(true)) || animation.schedule().is_err() {
                animation.stop();
                let _ = animation.icon.hide().await;
            }
        });
        self.task.set(Some(task));
    }

    /// Shows one frame; false once the animation duration has elapsed.
    async fn step(&self) -> Result<bool, GdkDragError> {
        let now = self
            .clock
            .get_frame_time()
            .map_err(GdkDragError::FrameClock)?;
        let elapsed = now
            .checked_sub(self.started)
            .filter(|elapsed| *elapsed >= 0)
            .ok_or(GdkDragError::FrameClock(
                crate::frame_pacing::GdkFrameClockError::InvalidTime,
            ))?;
        if elapsed >= DRAG_RETURN_DURATION_US || !self.current() {
            return Ok(false);
        }
        let fraction = elapsed as f64 / DRAG_RETURN_DURATION_US as f64;
        let previous = fraction - 1.0;
        let eased = previous * previous * previous + 1.0;
        let coordinate = |last: i32, start: i32, hotspot: i16| {
            let value =
                f64::from(last) - f64::from(hotspot) + (f64::from(start) - f64::from(last)) * eased;
            self.scale.physical_to_logical(value.trunc() as i64)
        };
        let hotspot = self.context.0.state.borrow().hotspot;
        let x = coordinate(self.last.0, self.start.0, hotspot.0);
        let y = coordinate(self.last.1, self.start.1, hotspot.1);
        self.icon
            .show_unraised()
            .await
            .map_err(GdkDragError::Window)?;
        self.icon.raise().await.map_err(GdkDragError::Window)?;
        self.icon
            .move_window(x, y)
            .await
            .map_err(GdkDragError::Window)?;
        self.icon
            .set_opacity(1.0 - fraction)
            .await
            .map_err(GdkDragError::Window)?;
        Ok(self.current())
    }
}

async fn execute(
    worker: &X11Worker,
    operation: X11Operation,
) -> Result<X11OperationResult, GdkDragError> {
    worker
        .submit(operation)
        .map_err(|error| GdkDragError::Worker(error.error))?
        .await
        .map_err(GdkDragError::Worker)
}

async fn native(
    worker: &X11Worker,
    operation: X11NativeDesktopOperation,
) -> Result<X11NativeDesktopResult, GdkDragError> {
    match execute(
        worker,
        X11Operation::Desktop(X11DesktopOperation::Native(operation)),
    )
    .await?
    {
        X11OperationResult::Desktop(X11DesktopResult::Native(result)) => Ok(result),
        _ => Err(GdkDragError::WrongReply),
    }
}

async fn intern(worker: &X11Worker, name: &str) -> Result<X11Atom, GdkDragError> {
    let name = X11AtomName::new(name.as_bytes().to_vec()).map_err(GdkDragError::Native)?;
    match execute(
        worker,
        X11Operation::InternAtom {
            name,
            only_if_exists: false,
        },
    )
    .await?
    {
        X11OperationResult::AtomInterned(atom) => atom.ok_or(GdkDragError::WrongReply),
        _ => Err(GdkDragError::WrongReply),
    }
}

async fn intern_drag_atoms(
    worker: &X11Worker,
) -> Result<BTreeMap<&'static str, X11Atom>, GdkDragError> {
    let mut atoms = BTreeMap::new();
    for name in DRAG_ATOMS {
        atoms.insert(name, intern(worker, name).await?);
    }
    Ok(atoms)
}

pub(crate) async fn drag_peer(worker: &X11Worker, id: u32) -> Result<X11PeerWindow, GdkDragError> {
    match execute(
        worker,
        X11Operation::Desktop(X11DesktopOperation::PeerWindow { id }),
    )
    .await?
    {
        X11OperationResult::Desktop(X11DesktopResult::PeerWindow(peer)) => Ok(peer),
        _ => Err(GdkDragError::WrongReply),
    }
}

async fn atom_from_id(worker: &X11Worker, id: u32) -> Result<X11Atom, GdkDragError> {
    match native(worker, X11NativeDesktopOperation::AtomFromId { id }).await? {
        X11NativeDesktopResult::Atom(atom) => Ok(atom),
        _ => Err(GdkDragError::WrongReply),
    }
}

async fn owns_selection(
    worker: &X11Worker,
    selection: X11Atom,
    owner: X11PeerWindow,
) -> Result<bool, GdkDragError> {
    let result = native(
        worker,
        X11NativeDesktopOperation::SelectionOwnerGet { selection },
    )
    .await?;
    Ok(matches!(
        result,
        X11NativeDesktopResult::SelectionOwner(current) if current.window == Some(owner)
    ))
}

async fn change_atom_list(
    worker: &X11Worker,
    window: crate::x11::X11Window,
    property: X11Atom,
    property_type: X11Atom,
    words: Vec<u32>,
) -> Result<(), GdkDragError> {
    let data = X11PropertyData::from_words(words).map_err(GdkDragError::Native)?;
    execute(
        worker,
        X11Operation::ChangeProperty {
            window,
            property,
            property_type,
            data,
        },
    )
    .await?;
    Ok(())
}

fn action_atom_ids(atoms: &BTreeMap<&'static str, X11Atom>, actions: GdkDragActions) -> Vec<u32> {
    GdkDragAction::ALL
        .into_iter()
        .filter(|action| actions.contains(*action))
        .map(|action| atoms[action.atom_name()].id())
        .collect()
}

async fn send_client_message(
    worker: &X11Worker,
    destination: X11PeerWindow,
    window: X11PeerWindow,
    message_type: X11Atom,
    payload: [u32; XDND_MESSAGE_WORDS],
) -> Result<X11Request, GdkDragError> {
    match execute(
        worker,
        X11Operation::Desktop(X11DesktopOperation::ClientMessage {
            destination,
            window,
            message_type,
            payload,
        }),
    )
    .await?
    {
        X11OperationResult::Desktop(X11DesktopResult::Sent(request)) => Ok(request),
        _ => Err(GdkDragError::WrongReply),
    }
}

fn empty_property() -> Result<X11PropertyData, GdkDragError> {
    X11PropertyData::from_bytes(Vec::new()).map_err(GdkDragError::Native)
}

/// Creates the unmapped DND-typed icon window on the source's root, preferring an RGBA visual.
async fn create_drag_icon(
    source: &GdkWindow,
    root: X11PeerWindow,
) -> Result<GdkWindow, GdkDragError> {
    let display = source.native_display();
    let X11OperationResult::Desktop(X11DesktopResult::Setup {
        mut setup, roots, ..
    }) = execute(
        &display.worker(),
        X11Operation::Desktop(X11DesktopOperation::Setup),
    )
    .await?
    else {
        return Err(GdkDragError::WrongReply);
    };
    let index = roots
        .iter()
        .position(|candidate| *candidate == root)
        .ok_or(GdkDragError::InvalidState)?;
    if setup
        .screens
        .get(index)
        .is_none_or(|screen| screen.root != root.id())
    {
        return Err(GdkDragError::WrongReply);
    }
    let visuals = &mut setup
        .screen_metadata
        .get_mut(index)
        .ok_or(GdkDragError::WrongReply)?
        .visuals;
    crate::x11::order_visuals(visuals, |visual| *visual);
    let rgba = visuals.iter().copied().find(|visual| visual.is_rgba_8888());
    // Native roots use the toolkit's physical root-coordinate scale one;
    // this temporary window is not assigned an output's fractional scale.
    let scale = crate::scaling::ScaleFactor::new(1, 1).expect("unit root scale");
    let geometry = crate::x11::X11WindowGeometry {
        x: 0,
        y: 0,
        width: DRAG_ICON_EXTENT,
        height: DRAG_ICON_EXTENT,
    };
    let events = crate::x11::X11EventMask::STRUCTURE;
    let created = match rgba {
        Some(visual) => {
            display
                .create_output_with_visual(root, geometry, events, scale, visual, true)
                .await
        }
        None => {
            display
                .create_temporary_output(root, geometry, events, scale)
                .await
        }
    }
    .map_err(GdkDragError::Window)?;
    let icon = created.window;
    if let Err(error) = icon
        .set_type_hint(crate::gdk_window::GdkWindowTypeHint::Dnd)
        .await
    {
        let _ = icon.destroy_queued();
        return Err(GdkDragError::Window(error));
    }
    Ok(icon)
}

/// The destination is the unproxied client window from drag_find_window_for_screen; the context
/// resolves XdndProxy itself. True means a status reply is still pending, as in GDK.
pub async fn drag_motion(
    context: &GdkDragContext,
    destination: Option<X11PeerWindow>,
    protocol: GdkDragProtocol,
    x_root: i32,
    y_root: i32,
    suggested: Option<GdkDragAction>,
    possible: GdkDragActions,
    time: u32,
) -> Result<bool, GdkDragError> {
    context
        .motion_with_actions(
            destination,
            Some(protocol),
            x_root,
            y_root,
            suggested,
            possible,
            time,
        )
        .await
}

pub async fn drag_abort(context: &GdkDragContext, time: u32) -> Result<(), GdkDragError> {
    context.abort_protocol(time).await
}

pub async fn drag_drop(context: &GdkDragContext, time: u32) -> Result<X11Request, GdkDragError> {
    context.drop(time).await
}

pub async fn drag_drop_done(context: &GdkDragContext, success: bool) {
    context.drop_done(success).await
}

pub fn drag_drop_succeeded(context: &GdkDragContext) -> bool {
    context.drop_succeeded() == Some(true)
}

pub fn drag_get_selection(context: &GdkDragContext) -> X11Atom {
    context.get_selection()
}

pub fn drop_reply(context: &GdkDragContext, accepted: bool, time: u32) {
    context.drop_reply(accepted, time);
}

/// Resolves the XDND recipient (following XdndProxy) and version for a target window; owned
/// windows answer from their registration, an unaware root falls back to the root protocol.
pub(crate) async fn resolve_drag_protocol(
    windows: &crate::gdk_window::GdkWindowDisplay,
    target: X11PeerWindow,
) -> Result<GdkDragProtocolInfo, GdkDragError> {
    let worker = windows.worker();
    windows
        .display()
        .ensure_open()
        .map_err(|error| GdkDragError::Window(GdkWindowError::Display(error)))?;
    if drag_peer(&worker, target.id()).await? != target {
        return Err(GdkDragError::DisplayMismatch);
    }
    if let Some(window) = windows.lookup_native_window(target.id()) {
        let (kind, registered) = window.drag_registration();
        if kind != crate::gdk_window::GdkNativeWindowType::Foreign {
            return Ok(GdkDragProtocolInfo {
                protocol: if registered {
                    GdkDragProtocol::Xdnd
                } else {
                    GdkDragProtocol::None
                },
                target: registered.then_some(target),
                version: registered.then_some(XDND_VERSION),
            });
        }
    }
    let proxy_atom = intern(&worker, "XdndProxy").await?;
    let aware_atom = intern(&worker, "XdndAware").await?;
    let recipient = match drag_protocol_word(&worker, target, proxy_atom)
        .await?
        .filter(|id| *id != 0)
    {
        Some(id) => drag_peer(&worker, id).await?,
        None => target,
    };
    let version = drag_protocol_word(&worker, recipient, aware_atom).await?;
    if let Some(version) = version.filter(|version| *version >= XDND_MIN_VERSION) {
        return Ok(GdkDragProtocolInfo {
            protocol: GdkDragProtocol::Xdnd,
            target: Some(recipient),
            version: Some(version),
        });
    }
    let X11OperationResult::Desktop(X11DesktopResult::Setup { roots, .. }) =
        execute(&worker, X11Operation::Desktop(X11DesktopOperation::Setup)).await?
    else {
        return Err(GdkDragError::WrongReply);
    };
    let root = roots.contains(&target);
    Ok(GdkDragProtocolInfo {
        protocol: if root {
            GdkDragProtocol::RootWindow
        } else {
            GdkDragProtocol::None
        },
        target: root.then_some(target),
        version: None,
    })
}

async fn drag_protocol_word(
    worker: &X11Worker,
    window: X11PeerWindow,
    property: X11Atom,
) -> Result<Option<u32>, GdkDragError> {
    let X11NativeDesktopResult::Property(reply) = native(
        worker,
        X11NativeDesktopOperation::PropertyGet {
            window,
            property,
            expected_type: None,
            offset: 0,
            length: 1,
            delete: false,
        },
    )
    .await?
    else {
        return Err(GdkDragError::WrongReply);
    };
    if reply.property_type.is_none() || reply.format != 32 {
        return Ok(None);
    }
    Ok(reply.data.as_ref().and_then(|data| {
        let bytes: [u8; 4] = data.encoded().try_into().ok()?;
        Some(u32::from_le_bytes(bytes))
    }))
}

const MANAGED_ESCAPE: u32 = 0xff1b;
const MANAGED_SPACE: u32 = 0x20;
const MANAGED_RETURN: u32 = 0xff0d;
const MANAGED_ISO_ENTER: u32 = 0xfe34;
const MANAGED_KP_SPACE: u32 = 0xff80;
const MANAGED_KP_ENTER: u32 = 0xff8d;
const MANAGED_UP: u32 = 0xff52;
const MANAGED_DOWN: u32 = 0xff54;
const MANAGED_LEFT: u32 = 0xff51;
const MANAGED_RIGHT: u32 = 0xff53;
const MANAGED_KP_UP: u32 = 0xff97;
const MANAGED_KP_DOWN: u32 = 0xff99;
const MANAGED_KP_LEFT: u32 = 0xff96;
const MANAGED_KP_RIGHT: u32 = 0xff98;
const MANAGED_ALT: u16 = crate::accelerator::ACCEL_ALT as u16;
const MANAGED_KEYS: [(u32, u16); crate::x11::drag_grab::MAX_X11_DRAG_KEYS] = [
    (MANAGED_ESCAPE, 0),
    (MANAGED_SPACE, 0),
    (MANAGED_KP_SPACE, 0),
    (MANAGED_RETURN, 0),
    (MANAGED_KP_ENTER, 0),
    (MANAGED_UP, 0),
    (MANAGED_UP, MANAGED_ALT),
    (MANAGED_DOWN, 0),
    (MANAGED_DOWN, MANAGED_ALT),
    (MANAGED_LEFT, 0),
    (MANAGED_LEFT, MANAGED_ALT),
    (MANAGED_RIGHT, 0),
    (MANAGED_RIGHT, MANAGED_ALT),
    (MANAGED_KP_UP, 0),
    (MANAGED_KP_UP, MANAGED_ALT),
    (MANAGED_KP_DOWN, 0),
    (MANAGED_KP_DOWN, MANAGED_ALT),
    (MANAGED_KP_LEFT, 0),
    (MANAGED_KP_LEFT, MANAGED_ALT),
    (MANAGED_KP_RIGHT, 0),
    (MANAGED_KP_RIGHT, MANAGED_ALT),
];
// Themed cursor names in managed_cursor_index order; Private, absent from GDK's table, falls
// through to its final dnd-none entry.
const MANAGED_CURSOR_NAMES: [&str; MANAGED_CURSOR_ACTIONS] = [
    "dnd-none", "dnd-copy", "dnd-move", "dnd-link", "dnd-none", "dnd-ask",
];
const MANAGED_SMALL_STEP: i32 = 1;
const MANAGED_BIG_STEP: i32 = 20;
const SHAPE_INPUT_VERSION: (u32, u32) = (1, 1);
const DRAG_WINDOW_BORDER_EDGES: i32 = 2;

fn managed_cursor_index(action: Option<GdkDragAction>) -> usize {
    match action {
        None => 0,
        Some(GdkDragAction::Copy) => 1,
        Some(GdkDragAction::Move) => 2,
        Some(GdkDragAction::Link) => 3,
        Some(GdkDragAction::Private) => 4,
        Some(GdkDragAction::Ask) => 5,
    }
}

/// Suggested and possible actions for the modifier state, as GTK's managed drag computes them.
fn managed_actions(state: u32, allowed: GdkDragActions) -> (Option<GdkDragAction>, GdkDragActions) {
    let shift = state & crate::accelerator::ACCEL_SHIFT != 0;
    let control = state & crate::accelerator::ACCEL_CONTROL != 0;
    if shift || control {
        let action = match (shift, control) {
            (true, true) => GdkDragAction::Link,
            (false, true) => GdkDragAction::Copy,
            _ => GdkDragAction::Move,
        };
        return if allowed.contains(action) {
            (Some(action), GdkDragActions::new([action]))
        } else {
            (None, GdkDragActions::new([]))
        };
    }
    let preferred =
        if state & crate::accelerator::ACCEL_ALT != 0 && allowed.contains(GdkDragAction::Ask) {
            Some(GdkDragAction::Ask)
        } else {
            [
                GdkDragAction::Copy,
                GdkDragAction::Move,
                GdkDragAction::Link,
            ]
            .into_iter()
            .find(|action| allowed.contains(*action))
        };
    (preferred, allowed)
}

#[derive(Clone, Copy)]
enum DragManagedInput {
    OutputsChanged,
    Motion {
        x: i32,
        y: i32,
        state: u32,
        time: u32,
    },
    Key {
        keyval: u32,
        press: bool,
        state: u32,
        time: u32,
    },
    Terminal {
        reason: Option<GdkDragCancelReason>,
        time: u32,
    },
}

/// A core pointer/keyboard grab on the source window whose input one serial pump turns into
/// motion, drop or cancel; destination discovery uses root stacking, WM_STATE and shapes.
struct DragManagedSession {
    owner: WeakGdkDragContext,
    binding: DragEventBinding,
    seat: crate::gdk_device::GdkSeat,
    keyboard: GdkDevice,
    pointer: GdkDevice,
    worker: X11Worker,
    lease: Cell<Option<crate::x11::drag_grab::X11DragGrabLease>>,
    acquired: std::sync::Arc<crate::x11::drag_grab::X11DragGrabReport>,
    controller: RefCell<Option<crate::event_controller::EventController>>,
    task: Cell<Option<crate::context::TaskId>>,
    active: Cell<bool>,
    terminal_pending: Cell<bool>,
    urgent_cancel: Cell<Option<(GdkDragCancelReason, u32)>>,
    pumping: Cell<bool>,
    cursor_dirty: Cell<bool>,
    cursor_scale: Cell<Option<crate::scaling::ScaleFactor>>,
    output_handler: RefCell<Option<(crate::gdk_desktop::GdkNativeScreen, HandlerId)>>,
    cursor_settings_handler: RefCell<Option<(crate::settings::Settings, HandlerId)>>,
    output_monitors: RefCell<Vec<(crate::gdk_desktop::GdkMonitor, HandlerId)>>,
    pending: RefCell<VecDeque<DragManagedInput>>,
    latest_motion: Cell<Option<DragManagedInput>>,
    allowed: GdkDragActions,
}

impl DragManagedSession {
    fn current(&self) -> Option<GdkDragContext> {
        if !self.active.get() {
            return None;
        }
        let owner = self.owner.upgrade()?;
        let native = self.binding.native.upgrade()?;
        let live = owner.phase() == GdkDragPhase::Dragging
            && !owner.0.source.is_destroyed()
            && !native.is_closed()
            && native.get_default_seat().as_ref() == Some(&self.seat)
            && owner.get_device() == self.pointer
            && !self.pointer.is_retired()
            && !self.keyboard.is_retired();
        live.then_some(owner)
    }

    fn observe_monitor_scales(self: &Rc<Self>, screen: &crate::gdk_desktop::GdkNativeScreen) {
        for (monitor, handler) in self.output_monitors.borrow_mut().drain(..) {
            monitor.disconnect(handler);
        }
        let watches = (0..screen.get_n_monitors())
            .filter_map(|index| screen.get_monitor(index))
            .map(|monitor| {
                let weak = Rc::downgrade(self);
                let handler = monitor.connect_changed(move |_| {
                    if let Some(session) = weak.upgrade() {
                        session.enqueue(DragManagedInput::OutputsChanged);
                    }
                });
                (monitor, handler)
            })
            .collect();
        self.output_monitors.replace(watches);
    }

    fn observe_outputs(self: &Rc<Self>) {
        let screen = self.binding.native.upgrade().and_then(|native| {
            (0..native.get_n_screens())
                .filter_map(|index| native.get_screen(index))
                .find(|screen| screen.get_root_window() == self.binding.root)
        });
        if let Some(screen) = screen {
            self.observe_monitor_scales(&screen);
            let weak = Rc::downgrade(self);
            let handler = screen.connect_monitors_changed(move |screen| {
                if let Some(session) = weak.upgrade() {
                    session.observe_monitor_scales(screen);
                    session.enqueue(DragManagedInput::OutputsChanged);
                }
            });
            if let Ok(settings) = screen.get_settings() {
                let weak = Rc::downgrade(self);
                let handler = settings.connect_changed(move |change| {
                    if matches!(
                        change.name.as_str(),
                        "gtk-cursor-theme-name" | "gtk-cursor-theme-size"
                    ) {
                        if let Some(session) = weak.upgrade() {
                            session.cursor_dirty.set(true);
                            session.ensure_pump();
                        }
                    }
                });
                self.cursor_settings_handler
                    .replace(Some((settings, handler)));
            }
            self.output_handler.replace(Some((screen, handler)));
        }
    }

    /// Current and not interrupted by a pending urgent cancellation.
    fn require_current(&self) -> Result<GdkDragContext, GdkDragError> {
        match self.current() {
            Some(owner) if self.urgent_cancel.get().is_none() => Ok(owner),
            _ => Err(GdkDragError::InvalidState),
        }
    }

    // The first terminal admission wins; cancellation cannot turn an admitted ordered Drop into a
    // cancel. Before Drop, cancel or grab loss invalidates unsent work only.
    fn request_cancel(self: &Rc<Self>, reason: GdkDragCancelReason, time: u32) -> bool {
        if self.terminal_pending.get() || self.current().is_none() {
            return false;
        }
        self.terminal_pending.set(true);
        self.urgent_cancel.set(Some((reason, time)));
        self.pending.borrow_mut().clear();
        self.ensure_pump();
        true
    }

    fn resume_motion(self: &Rc<Self>) {
        if !self.pumping.get() && self.pending.borrow().is_empty() {
            if let Some(input) = self.latest_motion.get() {
                self.enqueue(input);
            }
        }
    }

    fn enqueue(self: &Rc<Self>, input: DragManagedInput) {
        if let DragManagedInput::Terminal {
            reason: Some(reason),
            time,
        } = input
        {
            self.request_cancel(reason, time);
            return;
        }
        if self.terminal_pending.get() {
            return;
        }
        {
            let mut pending = self.pending.borrow_mut();
            // Preserve keyboard/terminal order, replacing only a consecutive
            // not-yet-started motion.
            match pending.back_mut() {
                Some(last @ DragManagedInput::Motion { .. })
                    if matches!(input, DragManagedInput::Motion { .. }) =>
                {
                    *last = input
                }
                Some(DragManagedInput::OutputsChanged)
                    if matches!(input, DragManagedInput::OutputsChanged) =>
                {
                    ()
                }
                _ => pending.push_back(input),
            }
        }
        if matches!(input, DragManagedInput::Terminal { .. }) {
            self.terminal_pending.set(true);
        }
        self.ensure_pump();
    }

    fn ensure_pump(self: &Rc<Self>) {
        if self.pumping.replace(true) {
            return;
        }
        let Some(runtime) = self.binding.runtime.upgrade() else {
            self.pumping.set(false);
            self.retire();
            return;
        };
        let weak = Rc::downgrade(self);
        let task = runtime.context().spawn_local(async move {
            let Some(session) = weak.upgrade() else {
                return;
            };
            session.pump().await;
            session.task.set(None);
            session.pumping.set(false);
        });
        self.task.set(Some(task));
    }

    async fn pump(&self) {
        loop {
            let Some(owner) = self.current() else {
                self.retire();
                return;
            };
            if let Some((reason, time)) = self.urgent_cancel.get() {
                return self.terminal(&owner, Some(reason), time).await;
            }
            if self.cursor_dirty.replace(false) && !self.terminal_pending.get() {
                self.process_cursor(&owner).await;
                continue;
            }
            let input = self.pending.borrow_mut().pop_front();
            let Some(input) = input else {
                return;
            };
            if let DragManagedInput::Terminal { reason, time } = input {
                return self.terminal(&owner, reason, time).await;
            }
            let result = self.process_motion(&owner, input).await;
            // An urgent request is dispatched only after the issued operation completes.
            if let Some((reason, time)) = self.urgent_cancel.get() {
                match self.current() {
                    Some(owner) => self.terminal(&owner, Some(reason), time).await,
                    None => self.retire(),
                }
                return;
            }
            if result.is_err() {
                self.retire();
                return;
            }
        }
    }

    async fn process_cursor(&self, owner: &GdkDragContext) {
        let action = owner.get_selected_action();
        let asset = owner.0.action_cursors.borrow()[managed_cursor_index(action)].clone();
        let (Some(cursor), Some(lease)) = (asset, self.lease.get()) else {
            return;
        };
        let scale = owner.presentation_scale();
        let Ok(image) = cursor.native_first_frame_at_scale(scale) else {
            return;
        };
        if let Ok(pending) = self
            .worker
            .submit(X11Operation::ChangeDragCursor { lease, image })
        {
            if matches!(pending.await, Ok(X11OperationResult::DragCursor(true))) {
                self.cursor_scale.set(Some(scale));
            }
        }
    }

    async fn terminal(
        &self,
        owner: &GdkDragContext,
        reason: Option<GdkDragCancelReason>,
        time: u32,
    ) {
        let reason = reason.or_else(|| {
            (owner.get_selected_action().is_none() || owner.get_dest_window().is_none())
                .then_some(GdkDragCancelReason::NoTarget)
        });
        self.retire();
        if owner.phase() != GdkDragPhase::Dragging || owner.0.source.is_destroyed() {
            return;
        }
        // The managed pump has no caller to report to; failures leave the context state as is.
        let _ = match reason {
            Some(reason) => owner.abort(reason, time).await,
            None => owner.drop(time).await.map(drop),
        };
    }

    async fn query(
        &self,
        operation: X11DesktopOperation,
    ) -> Result<X11DesktopResult, GdkDragError> {
        self.require_current()?;
        let result = execute(&self.worker, X11Operation::Desktop(operation)).await?;
        self.require_current()?;
        match result {
            X11OperationResult::Desktop(result) => Ok(result),
            _ => Err(GdkDragError::WrongReply),
        }
    }

    async fn pick_destination(
        &self,
        owner: &GdkDragContext,
        x: i32,
        y: i32,
    ) -> Result<Option<X11PeerWindow>, GdkDragError> {
        let check = || self.require_current().map(drop);
        let picker = DragWindowPicker {
            worker: &self.worker,
            root: self.binding.root,
            check: &check,
        };
        let ignore = owner
            .get_drag_window()
            .map(|icon| icon.native_window().id());
        let window = picker.client_window_at(ignore, x, y).await?;
        self.supported_destination(owner, window).await
    }

    async fn supported_destination(
        &self,
        owner: &GdkDragContext,
        window: X11PeerWindow,
    ) -> Result<Option<X11PeerWindow>, GdkDragError> {
        self.require_current()?;
        let protocol = owner
            .0
            .source
            .native_display()
            .get_drag_protocol(window)
            .await?;
        self.require_current()?;
        Ok((protocol.protocol != GdkDragProtocol::None).then_some(window))
    }

    async fn process_motion(
        &self,
        owner: &GdkDragContext,
        input: DragManagedInput,
    ) -> Result<(), GdkDragError> {
        self.require_current()?;
        let (x, y, state, time) = match input {
            DragManagedInput::Motion { x, y, state, time } => (x, y, state, time),
            DragManagedInput::OutputsChanged => {
                let root = self.binding.root;
                let pointer = match self
                    .query(X11DesktopOperation::PeerPointer { window: root })
                    .await?
                {
                    X11DesktopResult::Pointer(pointer)
                        if pointer.same_screen && pointer.root == root =>
                    {
                        pointer
                    }
                    _ => return Err(GdkDragError::InvalidState),
                };
                let time = owner
                    .0
                    .state
                    .borrow()
                    .last_position
                    .map_or(0, |(_, _, time)| time);
                (
                    i32::from(pointer.root_x),
                    i32::from(pointer.root_y),
                    u32::from(pointer.modifiers),
                    time,
                )
            }
            DragManagedInput::Key {
                keyval,
                press,
                state,
                time,
            } => {
                let root = self.binding.root;
                let pointer = match self
                    .query(X11DesktopOperation::PeerPointer { window: root })
                    .await?
                {
                    X11DesktopResult::Pointer(pointer)
                        if pointer.same_screen && pointer.root == root =>
                    {
                        pointer
                    }
                    _ => return Err(GdkDragError::InvalidState),
                };
                let (x, y, _) = owner
                    .0
                    .state
                    .borrow()
                    .last_position
                    .ok_or(GdkDragError::InvalidState)?;
                let step = if state & crate::accelerator::ACCEL_ALT != 0 {
                    MANAGED_BIG_STEP
                } else {
                    MANAGED_SMALL_STEP
                };
                let (dx, dy) = match keyval {
                    _ if !press => (0, 0),
                    MANAGED_UP | MANAGED_KP_UP => (0, -step),
                    MANAGED_DOWN | MANAGED_KP_DOWN => (0, step),
                    MANAGED_LEFT | MANAGED_KP_LEFT => (-step, 0),
                    MANAGED_RIGHT | MANAGED_KP_RIGHT => (step, 0),
                    _ => (0, 0),
                };
                let (x, y) = (x + dx, y + dy);
                if dx != 0 || dy != 0 {
                    self.warp_pointer(x, y).await?;
                }
                (x, y, u32::from(pointer.modifiers), time)
            }
            DragManagedInput::Terminal { .. } => return Err(GdkDragError::InvalidState),
        };
        self.latest_motion
            .set(Some(DragManagedInput::Motion { x, y, state, time }));
        let destination = self.pick_destination(owner, x, y).await?;
        self.require_current()?;
        let superseded = matches!(input, DragManagedInput::Motion { .. })
            && matches!(
                self.pending.borrow().front(),
                Some(DragManagedInput::Motion { .. })
            );
        if superseded {
            return Ok(());
        }
        let (suggested, possible) = managed_actions(state, self.allowed);
        owner
            .motion_with_actions(destination, None, x, y, suggested, possible, time)
            .await?;
        if self.cursor_scale.get() != Some(owner.presentation_scale()) {
            self.cursor_dirty.set(true);
        }
        self.require_current()?;
        Ok(())
    }

    async fn warp_pointer(&self, x: i32, y: i32) -> Result<(), GdkDragError> {
        let native = self
            .binding
            .native
            .upgrade()
            .ok_or(GdkDragError::InvalidState)?;
        let screen = (0..native.get_n_screens())
            .filter_map(|index| native.get_screen(index))
            .find(|screen| screen.get_root_window() == self.binding.root)
            .ok_or(GdkDragError::InvalidState)?;
        self.require_current()?;
        self.pointer
            .warp_native(&screen, x, y)
            .await
            .map_err(GdkDragError::DeviceQuery)?;
        self.require_current()?;
        Ok(())
    }

    /// Deactivates the session; the returned future observes the queued native grab release
    /// and releases the logical grabs this lease still holds.
    fn deactivate(&self) -> Option<impl std::future::Future<Output = ()> + 'static> {
        if !self.active.replace(false) {
            return None;
        }
        for (monitor, handler) in self.output_monitors.borrow_mut().drain(..) {
            monitor.disconnect(handler);
        }
        if let Some((screen, handler)) = self.output_handler.borrow_mut().take() {
            screen.disconnect(handler);
        }
        if let Some((settings, handler)) = self.cursor_settings_handler.borrow_mut().take() {
            settings.disconnect(handler);
        }
        self.pending.borrow_mut().clear();
        if let (Some(task), Some(runtime)) = (self.task.take(), self.binding.runtime.upgrade()) {
            if !runtime.context().is_executing_task(task) {
                runtime.context().cancel(task);
            }
        }
        if let Some(controller) = self.controller.borrow_mut().take() {
            let _ = controller.detach();
        }
        let lease = self.lease.take()?;
        // Only a still-observed grant from this lease becomes a pending release.
        let display = self.keyboard.get_display();
        let grants = [
            (&self.pointer, self.acquired.pointer),
            (&self.keyboard, self.acquired.keyboard),
        ];
        let changes: Vec<_> = grants
            .into_iter()
            .filter_map(|(device, grant)| {
                let grant = grant?;
                let snapshot = display.device_grab_snapshot(device).ok()?;
                let held = !snapshot.pending_change
                    && !snapshot.released
                    && snapshot.grab_request == Some(grant.request);
                held.then(|| display.begin_grab_change(device).ok())?
            })
            .collect();
        let ticket = self.worker.retire_drag_grab(lease).ok()?;
        Some(async move {
            if let Ok(X11OperationResult::DragGrabReleased(true)) = ticket.await {
                for change in changes {
                    change.release(None);
                }
            }
        })
    }

    fn retire(&self) {
        if let Some(cleanup) = self.deactivate() {
            if let Some(runtime) = self.binding.runtime.upgrade() {
                runtime.context().spawn_local(cleanup);
            }
        }
    }
}

/// GDK client lookup: the topmost root child (not the icon) containing the point, then its first
/// WM_STATE descendant. check runs around each native read so a retired caller stops early.
struct DragWindowPicker<'a> {
    worker: &'a X11Worker,
    root: X11PeerWindow,
    check: &'a dyn Fn() -> Result<(), GdkDragError>,
}

impl DragWindowPicker<'_> {
    async fn query(
        &self,
        operation: X11DesktopOperation,
    ) -> Result<X11DesktopResult, GdkDragError> {
        (self.check)()?;
        let result = execute(self.worker, X11Operation::Desktop(operation)).await?;
        (self.check)()?;
        match result {
            X11OperationResult::Desktop(result) => Ok(result),
            _ => Err(GdkDragError::WrongReply),
        }
    }

    async fn tree(
        &self,
        window: X11PeerWindow,
    ) -> Result<crate::x11::X11TreeObservation, GdkDragError> {
        match self.query(X11DesktopOperation::PeerTree { window }).await? {
            X11DesktopResult::Tree(tree) if tree.root == self.root => Ok(tree),
            _ => Err(GdkDragError::WrongReply),
        }
    }

    /// Child-relative interior coordinates when the viewable child contains the point.
    async fn mapped_child(
        &self,
        child: X11PeerWindow,
        x: i32,
        y: i32,
        input_output: bool,
    ) -> Result<Option<(i32, i32)>, GdkDragError> {
        let X11DesktopResult::Attributes(attributes) = self
            .query(X11DesktopOperation::PeerAttributes { window: child })
            .await?
        else {
            return Err(GdkDragError::WrongReply);
        };
        if attributes.map_state != crate::x11::X11WindowMapState::Viewable
            || (input_output && attributes.input_only)
        {
            return Ok(None);
        }
        let geometry = match self
            .query(X11DesktopOperation::PeerGeometry { window: child })
            .await?
        {
            X11DesktopResult::Geometry(geometry) if geometry.root == self.root => geometry,
            _ => return Err(GdkDragError::WrongReply),
        };
        // GetGeometry x/y locate the outer border, width/height the interior: hit the outer extent,
        // then translate to interior coordinates. The GTK cache helper dropped border width.
        let border = i32::from(geometry.border_width);
        let width = i32::from(geometry.geometry.width) + border * DRAG_WINDOW_BORDER_EDGES;
        let height = i32::from(geometry.geometry.height) + border * DRAG_WINDOW_BORDER_EDGES;
        let x = x - i32::from(geometry.geometry.x);
        let y = y - i32::from(geometry.geometry.y);
        if x < 0 || y < 0 || x >= width || y >= height {
            return Ok(None);
        }
        Ok(Some((x - border, y - border)))
    }

    async fn has_wm_state(
        &self,
        window: X11PeerWindow,
        atom: X11Atom,
    ) -> Result<bool, GdkDragError> {
        let operation = X11NativeDesktopOperation::PropertyGet {
            window,
            property: atom,
            expected_type: None,
            offset: 0,
            length: 0,
            delete: false,
        };
        match self.query(X11DesktopOperation::Native(operation)).await? {
            X11DesktopResult::Native(X11NativeDesktopResult::Property(property)) => {
                Ok(property.property_type.is_some())
            }
            _ => Err(GdkDragError::WrongReply),
        }
    }

    /// True when the point lies inside the child's bounding and (when supported) input shapes.
    async fn within_shapes(
        &self,
        child: X11PeerWindow,
        x: i32,
        y: i32,
        version: crate::x11::X11NativeVersion,
    ) -> Result<bool, GdkDragError> {
        for kind in [
            crate::x11::X11ShapeKind::Bounding,
            crate::x11::X11ShapeKind::Input,
        ] {
            if kind == crate::x11::X11ShapeKind::Input
                && (version.major, version.minor) < SHAPE_INPUT_VERSION
            {
                continue;
            }
            let operation = X11NativeDesktopOperation::ShapeRectangles {
                window: child,
                kind,
            };
            let X11DesktopResult::Native(X11NativeDesktopResult::ShapeRectangles(rectangles)) =
                self.query(X11DesktopOperation::Native(operation)).await?
            else {
                return Err(GdkDragError::WrongReply);
            };
            if !rectangles.iter().any(|rect: &crate::geometry::PixelRect| {
                (rect.x()..rect.right()).contains(&i64::from(x))
                    && (rect.y()..rect.bottom()).contains(&i64::from(y))
            }) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The client window at the root point, or the root itself when no child contains it.
    async fn client_window_at(
        &self,
        ignore: Option<u32>,
        x: i32,
        y: i32,
    ) -> Result<X11PeerWindow, GdkDragError> {
        let wm_state = intern(self.worker, "WM_STATE").await?;
        let shape = crate::x11::X11NativeExtension::Shape;
        let version = match self
            .query(X11DesktopOperation::Native(
                X11NativeDesktopOperation::Version(shape),
            ))
            .await?
        {
            X11DesktopResult::Native(X11NativeDesktopResult::Version(version)) => version,
            _ => return Err(GdkDragError::WrongReply),
        };
        let roots = self.tree(self.root).await?;
        for child in roots.children.into_iter().rev() {
            if Some(child.id()) == ignore {
                continue;
            }
            let Some((mut local_x, mut local_y)) = self.mapped_child(child, x, y, false).await?
            else {
                continue;
            };
            if let Some(version) = version {
                if !self.within_shapes(child, local_x, local_y, version).await? {
                    continue;
                }
            }
            let mut candidate = child;
            loop {
                if self.has_wm_state(candidate, wm_state).await? {
                    return Ok(candidate);
                }
                let mut next = None;
                for grandchild in self.tree(candidate).await?.children.into_iter().rev() {
                    if let Some(point) = self
                        .mapped_child(grandchild, local_x, local_y, true)
                        .await?
                    {
                        next = Some((grandchild, point));
                        break;
                    }
                }
                let Some((grandchild, (x, y))) = next else {
                    return Ok(child);
                };
                (candidate, local_x, local_y) = (grandchild, x, y);
            }
        }
        Ok(self.root)
    }
}

/// GDK find-window at a physical root point: the unproxied drag client and its protocol, or None.
/// Repeating the last client returns the context's current destination, like GDK's dest_xid.
pub async fn drag_find_window_for_screen(
    context: &GdkDragContext,
    drag_window: Option<&GdkWindow>,
    screen: &crate::gdk_desktop::GdkNativeScreen,
    x_root: i32,
    y_root: i32,
) -> Result<(Option<X11PeerWindow>, GdkDragProtocol), GdkDragError> {
    let display = context.0.source.get_display();
    if screen.get_display() != display
        || drag_window.is_some_and(|window| window.get_display() != display)
    {
        return Err(GdkDragError::DisplayMismatch);
    }
    let check = || display.ensure_open().map_err(GdkDragError::Desktop);
    let picker = DragWindowPicker {
        worker: &context.0.worker,
        root: screen.get_root_window(),
        check: &check,
    };
    let ignore = drag_window.map(|window| window.native_window().id());
    let client = picker.client_window_at(ignore, x_root, y_root).await?;
    let repeated = {
        let mut state = context.0.state.borrow_mut();
        let repeated = state.find_client == Some(client);
        state.find_client = Some(client);
        repeated.then_some((state.destination, state.protocol))
    };
    if let Some(current) = repeated {
        return Ok(current);
    }
    let info = context
        .0
        .source
        .native_display()
        .get_drag_protocol(client)
        .await?;
    Ok(match info.protocol {
        GdkDragProtocol::None => (None, GdkDragProtocol::None),
        protocol => (Some(client), protocol),
    })
}

impl Drop for DragManagedSession {
    fn drop(&mut self) {
        self.retire();
    }
}

struct DragManagedController(std::rc::Weak<DragManagedSession>);

impl crate::event_controller::EventControllerClass for DragManagedController {
    fn handle_event(
        &self,
        _controller: &crate::event_controller::EventController,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<bool, crate::event_controller::ControllerError> {
        use crate::gdk_event::{GdkEventPayload, GdkEventType};
        let Some(session) = self.0.upgrade() else {
            return Ok(false);
        };
        let Some(owner) = session.current() else {
            session.retire();
            return Ok(false);
        };
        // Core grabs route to the actual IPC/source window. This adapter does not
        // redirect events from another registered window or focus target.
        if event.get_window().as_ref() != Some(session.binding.window.window())
            || event
                .get_screen()
                .is_some_and(|screen| screen != session.binding.screen)
            || event.get_seat().is_some_and(|seat| seat != session.seat)
        {
            return Ok(false);
        }
        let device = event.get_device();
        let from_pointer = device.as_ref() == Some(&session.pointer);
        let time = event.get_time();
        let input = match (event.get_event_type(), event.payload()) {
            (GdkEventType::MotionNotify, GdkEventPayload::Motion { pointer, .. })
                if from_pointer =>
            {
                // Root pixels in the core range; XI2 fractions truncate as GDK's gint root does.
                let point = pointer.root;
                let range = f64::from(i16::MIN)..=f64::from(i16::MAX);
                if !range.contains(&point.x) || !range.contains(&point.y) {
                    return Ok(false);
                }
                DragManagedInput::Motion {
                    x: point.x as i32,
                    y: point.y as i32,
                    state: pointer.state,
                    time,
                }
            }
            (GdkEventType::ButtonRelease, _) if from_pointer => {
                DragManagedInput::Terminal { reason: None, time }
            }
            (
                kind @ (GdkEventType::KeyPress | GdkEventType::KeyRelease),
                GdkEventPayload::Key { keyval, state, .. },
            ) if device.as_ref() == Some(&session.keyboard) => {
                let press = kind == GdkEventType::KeyPress;
                match *keyval {
                    MANAGED_ESCAPE if press => DragManagedInput::Terminal {
                        reason: Some(GdkDragCancelReason::User),
                        time,
                    },
                    MANAGED_SPACE | MANAGED_RETURN | MANAGED_ISO_ENTER | MANAGED_KP_ENTER
                    | MANAGED_KP_SPACE
                        if press =>
                    {
                        DragManagedInput::Terminal { reason: None, time }
                    }
                    keyval => DragManagedInput::Key {
                        keyval,
                        press,
                        state: *state,
                        time,
                    },
                }
            }
            (
                GdkEventType::GrabBroken,
                GdkEventPayload::GrabBroken {
                    implicit,
                    grab_window,
                    ..
                },
            ) if from_pointer => {
                let ours = grab_window.as_ref().is_some_and(|window| {
                    window == session.binding.window.window()
                        || owner.get_drag_window().is_some_and(|icon| {
                            window.display() == &icon.get_display()
                                && window.native_id() == u64::from(icon.native_window().id())
                        })
                });
                if *implicit || ours {
                    return Ok(false);
                }
                DragManagedInput::Terminal {
                    reason: Some(GdkDragCancelReason::Error),
                    time,
                }
            }
            _ => return Ok(false),
        };
        session.enqueue(input);
        Ok(true)
    }

    fn reset(
        &self,
        _controller: &crate::event_controller::EventController,
    ) -> Result<(), crate::event_controller::ControllerError> {
        if let Some(session) = self.0.upgrade() {
            session.retire();
        }
        Ok(())
    }
}

impl GdkDragContext {
    fn retire_managed(&self) {
        let session = self.0.managed.borrow_mut().take();
        if let Some(session) = session {
            session.retire();
        }
    }

    /// Binds a resolved cursor for this action (None is the rejected-action slot); clearing never
    /// substitutes a window cursor.
    pub fn set_managed_action_cursor(
        &self,
        action: Option<GdkDragAction>,
        cursor: Option<&crate::gdk_desktop::GdkCursor>,
    ) -> Result<(), GdkDragError> {
        if let Some(cursor) = cursor {
            if cursor.get_display() != &self.0.source.get_display() {
                return Err(GdkDragError::DisplayMismatch);
            }
            cursor
                .native_first_frame_at_scale(self.presentation_scale())
                .map_err(GdkDragError::Window)?;
        }
        let old = std::mem::replace(
            &mut self.0.action_cursors.borrow_mut()[managed_cursor_index(action)],
            cursor.cloned(),
        );
        drop(old);
        let session = self.0.managed.borrow().clone();
        if let Some(session) = session {
            session.cursor_dirty.set(true);
            session.ensure_pump();
        }
        Ok(())
    }

    /// Requests urgent cancellation on the managed pump; true means the reason/time was admitted,
    /// not that cleanup completed. A previously admitted Drop is preserved.
    pub fn request_managed_cancel(&self, reason: GdkDragCancelReason, time: u32) -> bool {
        let session = self.0.managed.borrow().clone();
        session.is_some_and(|session| session.request_cancel(reason, time))
    }

    /// Grabs the core seat on the source window with the keymap's drag keys, routing input through
    /// one serial pump; false when the server refused the grab.
    pub async fn manage_native_core(
        &self,
        keymap: &crate::gdk_keymap::GdkKeymap,
        actions: GdkDragActions,
    ) -> Result<bool, GdkDragError> {
        self.require_dragging()?;
        if self.0.managed.borrow().is_some() {
            return Err(GdkDragError::InvalidState);
        }
        let binding = self
            .0
            .event_binding
            .borrow()
            .clone()
            .ok_or(GdkDragError::EventQueueUnavailable)?;
        let native = binding.native.upgrade().ok_or(GdkDragError::InvalidState)?;
        let widget = binding
            .widget
            .upgrade()
            .ok_or(GdkDragError::EventQueueUnavailable)?;
        if !native.worker().shares_connection_with(&self.0.worker) {
            return Err(GdkDragError::EventQueueUnavailable);
        }
        let pointer = self.get_device();
        let keyboard = native.native_core_keyboard();
        let seat = native
            .get_default_seat()
            .ok_or(GdkDragError::InvalidState)?;
        if !pointer.core_pair_authority()
            || !keyboard.core_pair_authority()
            || pointer != native.native_core_pointer()
            || seat.get_pointer().as_ref() != Some(&pointer)
            || seat.get_keyboard().as_ref() != Some(&keyboard)
            || pointer.get_seat().as_ref() != Some(&seat)
            || keyboard.get_seat().as_ref() != Some(&seat)
        {
            return Err(GdkDragError::InvalidState);
        }
        let mut keys = Vec::new();
        for (keyval, modifiers) in MANAGED_KEYS {
            if let Some(entry) = keymap.get_entries_for_keyval(keyval).first() {
                let key = crate::x11::drag_grab::X11DragKey {
                    keycode: u8::try_from(entry.keycode).map_err(|_| GdkDragError::InvalidState)?,
                    modifiers,
                };
                if !keys.contains(&key) {
                    keys.push(key);
                }
            }
        }
        // XI2-delivered input grabs the ClientPointer master, as GDK's XI2 device grab does.
        let pointer_input = match native.client_master_device(&pointer) {
            Some(master) => match execute(&self.0.worker, X11Operation::QueryInputDetails(master))
                .await?
            {
                X11OperationResult::InputDetails(details) if details.id == master => Some(details),
                _ => return Err(GdkDragError::WrongReply),
            },
            None => None,
        };
        let display = native.identity();
        let pointer_change = display
            .begin_grab_change(&pointer)
            .map_err(GdkDragError::Desktop)?;
        let keyboard_change = match display.begin_grab_change(&keyboard) {
            Ok(change) => change,
            Err(error) => {
                pointer_change.refused();
                return Err(GdkDragError::Desktop(error));
            }
        };
        let acquired = execute(
            &self.0.worker,
            X11Operation::AcquireDragGrab {
                window: self.0.source.native_window(),
                root: binding.root,
                keys,
                pointer_input,
            },
        )
        .await?;
        let X11OperationResult::DragGrabAcquired(acquired) = acquired else {
            return Err(GdkDragError::WrongReply);
        };
        // A refused channel rolls the session back, releasing any channel already granted.
        let released = acquired.lease.is_none();
        for (change, observed) in [
            (&pointer_change, acquired.pointer),
            (&keyboard_change, acquired.keyboard),
        ] {
            match observed {
                Some(observed) if observed.status == crate::x11::X11CoreGrabStatus::Success => {
                    change.grab(
                        u64::from(self.0.source_peer.id()),
                        false,
                        0,
                        Some(observed.request),
                        Some(self.0.source.downgrade()),
                    );
                    if released {
                        change.release(None);
                    }
                }
                // A completed refusal can omit the not-yet-attempted second
                // channel; both are known not to replace an earlier grant.
                _ => change.refused(),
            }
        }
        let Some(lease) = acquired.lease.filter(|_| acquired.accepted()) else {
            return Ok(false);
        };
        let session = Rc::new(DragManagedSession {
            owner: self.downgrade(),
            binding,
            seat,
            keyboard,
            pointer,
            worker: self.0.worker.clone(),
            lease: Cell::new(Some(lease)),
            acquired,
            controller: RefCell::new(None),
            task: Cell::new(None),
            active: Cell::new(true),
            terminal_pending: Cell::new(false),
            urgent_cancel: Cell::new(None),
            pumping: Cell::new(false),
            cursor_dirty: Cell::new(true),
            cursor_scale: Cell::new(None),
            output_handler: RefCell::new(None),
            cursor_settings_handler: RefCell::new(None),
            output_monitors: RefCell::new(Vec::new()),
            pending: RefCell::new(VecDeque::new()),
            latest_motion: Cell::new(None),
            allowed: actions,
        });
        self.0.actions.set(actions);
        self.0.state.borrow_mut().protocol = GdkDragProtocol::Xdnd;
        self.position_icon(true).await?;
        let mask = crate::gdk_event::GdkEventMask::BUTTON_RELEASE
            .union(crate::gdk_event::GdkEventMask::POINTER_MOTION)
            .union(crate::gdk_event::GdkEventMask::KEY_PRESS)
            .union(crate::gdk_event::GdkEventMask::KEY_RELEASE);
        let controller = crate::event_controller::EventController::with_class_mask(
            &widget,
            Rc::new(DragManagedController(Rc::downgrade(&session))),
            mask,
        )
        .map_err(GdkDragError::Controller)?;
        *session.controller.borrow_mut() = Some(controller.clone());
        controller
            .set_propagation_phase(crate::event_controller::PropagationPhase::Target)
            .map_err(GdkDragError::Controller)?;
        if session.current().is_none() {
            return Err(GdkDragError::InvalidState);
        }
        *self.0.managed.borrow_mut() = Some(session.clone());
        session.observe_outputs();
        session.ensure_pump();
        Ok(true)
    }

    /// GDK manage_dnd: false when already managed or the grab was refused. The IPC window is the
    /// runtime-bound source window; empty action slots get GDK's themed dnd cursors first.
    pub async fn manage_dnd(
        &self,
        ipc_window: &GdkWindow,
        actions: GdkDragActions,
    ) -> Result<bool, GdkDragError> {
        if self.0.managed.borrow().is_some() {
            return Ok(false);
        }
        if !ipc_window.shares_object_with(&self.0.source) {
            return Err(GdkDragError::DisplayMismatch);
        }
        let native = self
            .0
            .event_binding
            .borrow()
            .as_ref()
            .ok_or(GdkDragError::EventQueueUnavailable)?
            .native
            .upgrade()
            .ok_or(GdkDragError::InvalidState)?;
        let keymap = crate::gdk_keymap::GdkKeymap::get_for_display(&native)
            .await
            .map_err(GdkDragError::Keymap)?;
        self.load_theme_action_cursors();
        self.manage_native_core(&keymap, actions).await
    }

    // A theme without a name leaves its slot empty, so that action keeps the current cursor.
    fn load_theme_action_cursors(&self) {
        let display = self.0.source.get_display();
        let scale = self.0.source.get_scale_factor();
        let theme = crate::gdk_desktop::GdkCursorTheme::default();
        let mut cursors = self.0.action_cursors.borrow_mut();
        for (slot, name) in cursors.iter_mut().zip(MANAGED_CURSOR_NAMES) {
            if slot.is_none() {
                *slot = crate::gdk_desktop::GdkCursor::new_from_name(&display, name, &theme)
                    .ok()
                    .filter(|cursor| cursor.native_image_at_scale(scale).is_ok());
            }
        }
    }

    /// Queues one root-pointer motion on the managed pump, as GTK's initial drag update does;
    /// false when the context is not managed.
    pub(crate) fn queue_managed_motion(&self, x: i32, y: i32, state: u32, time: u32) -> bool {
        let session = self.0.managed.borrow().clone();
        let Some(session) = session.filter(|session| session.current().is_some()) else {
            return false;
        };
        session.enqueue(DragManagedInput::Motion { x, y, state, time });
        true
    }

    /// Records the root start point used for icon placement and the failed-drop return.
    pub(crate) fn set_start_point(&self, x: i32, y: i32, time: u32) {
        let mut state = self.0.state.borrow_mut();
        state.start_position = Some((x, y));
        state.last_position = Some((x, y, time));
    }

    /// Releases the managed grab and waits for the native release; false when none was active.
    pub async fn unmanage_native_core(&self) -> bool {
        let session = self.0.managed.borrow_mut().take();
        let Some(session) = session else {
            return false;
        };
        if let Some(cleanup) = session.deactivate() {
            cleanup.await;
        }
        true
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkDropPhase {
    Entered,
    Positioned,
    Dropped,
    Left,
    Finished,
}

/// Positions retain signed packed native root pixels. XDND carries no device
/// identity; applications resolve their own output scale and data transfer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GdkDropObservation {
    pub phase: GdkDropPhase,
    pub root_position: Option<[i16; 2]>,
    pub time: u32,
    pub suggested: Option<GdkDragAction>,
}

struct DropDestinationInner {
    destination: GdkWindow,
    worker: X11Worker,
    source: X11PeerWindow,
    local_source: Option<WeakGdkDragContext>,
    atoms: BTreeMap<&'static str, X11Atom>,
    targets: Vec<X11Atom>,
    target_names: Vec<GdkAtom>,
    version: u32,
    observation: Cell<GdkDropObservation>,
    selected: Cell<Option<GdkDragAction>>,
    old_action: Cell<Option<GdkDragAction>>,
}

/// Destination role is admitted from a caller-forwarded XdndEnter; raw public events cannot
/// authenticate another client. Applications decide success; status/finish transfer no data.
#[derive(Clone)]
pub struct GdkDropContext(Rc<DropDestinationInner>);

#[derive(Clone)]
pub struct WeakGdkDropContext(std::rc::Weak<DropDestinationInner>);

impl WeakGdkDropContext {
    pub fn upgrade(&self) -> Option<GdkDropContext> {
        self.0.upgrade().map(GdkDropContext)
    }
}

impl GdkDropContext {
    pub async fn from_enter(
        destination: &GdkWindow,
        event: &X11Event,
    ) -> Result<Self, GdkDragError> {
        Self::from_enter_inner(destination, event, None).await
    }

    pub async fn from_local_enter(
        destination: &GdkWindow,
        event: &X11Event,
        source: &GdkDragContext,
    ) -> Result<Self, GdkDragError> {
        Self::from_enter_inner(destination, event, Some(source)).await
    }

    async fn from_enter_inner(
        destination: &GdkWindow,
        event: &X11Event,
        local_source: Option<&GdkDragContext>,
    ) -> Result<Self, GdkDragError> {
        destination.ensure_native().map_err(GdkDragError::Window)?;
        let (window, message_type, words) = drop_message(event).ok_or(GdkDragError::WrongReply)?;
        if window != destination.native_window().id() || words[0] == 0 {
            return Err(GdkDragError::InvalidOffer);
        }
        let version = words[1] >> XDND_VERSION_SHIFT;
        if version < XDND_MIN_VERSION {
            return Err(GdkDragError::InvalidOffer);
        }
        let worker = destination.native_display().worker();
        let atoms = intern_drag_atoms(&worker).await?;
        if message_type != atoms["XdndEnter"].id() {
            return Err(GdkDragError::WrongReply);
        }
        let source = drag_peer(&worker, words[0]).await?;
        match local_source {
            Some(local) => drop_local_source_current(local, destination, source, &worker)?,
            // Immediate same-process delivery requires its actual source context.
            None if destination
                .native_display()
                .lookup_native_window(source.id())
                .is_some() =>
            {
                return Err(GdkDragError::InvalidState);
            }
            None => {}
        }
        match execute(
            &worker,
            X11Operation::Desktop(X11DesktopOperation::PeerAttributes { window: source }),
        )
        .await?
        {
            X11OperationResult::Desktop(X11DesktopResult::Attributes(attributes))
                if !attributes.input_only => {}
            _ => return Err(GdkDragError::WrongReply),
        }
        let ids = if words[1] & XDND_MORE_TARGETS != 0 {
            let atom_type = atom_from_id(&worker, PREDEFINED_ATOM).await?;
            let operation = X11NativeDesktopOperation::PropertyGet {
                window: source,
                property: atoms["XdndTypeList"],
                expected_type: Some(atom_type),
                offset: 0,
                length: XDND_TYPE_LIST_WORDS,
                delete: false,
            };
            match native(&worker, operation).await? {
                X11NativeDesktopResult::Property(property)
                    if property.property_type == Some(atom_type)
                        && property.format == XDND_MESSAGE_FORMAT
                        && property.bytes_after == 0 =>
                {
                    let data = property.data.ok_or(GdkDragError::InvalidOffer)?;
                    data.encoded()
                        .chunks_exact(std::mem::size_of::<u32>())
                        .map(|word| u32::from_le_bytes(word.try_into().expect("four-byte word")))
                        .collect()
                }
                _ => return Err(GdkDragError::InvalidOffer),
            }
        } else {
            words[2..]
                .iter()
                .copied()
                .filter(|id| *id != 0)
                .collect::<Vec<_>>()
        };
        let mut targets = Vec::with_capacity(ids.len());
        let mut target_names = Vec::with_capacity(ids.len());
        let mut names = crate::gdk_values::GdkAtomTable::new();
        for id in ids {
            if id == 0 {
                return Err(GdkDragError::InvalidOffer);
            }
            targets.push(atom_from_id(&worker, id).await?);
            let X11OperationResult::AtomName(name) =
                execute(&worker, X11Operation::AtomNameId(id)).await?
            else {
                return Err(GdkDragError::WrongReply);
            };
            let name =
                std::str::from_utf8(name.as_bytes()).map_err(|_| GdkDragError::InvalidOffer)?;
            target_names.push(
                names
                    .intern(name, false)
                    .map_err(|_| GdkDragError::InvalidOffer)?,
            );
        }
        destination.ensure_native().map_err(GdkDragError::Window)?;
        if let Some(local) = local_source {
            drop_local_source_current(local, destination, source, &worker)?;
        }
        Ok(Self(Rc::new(DropDestinationInner {
            destination: destination.clone(),
            worker,
            source,
            local_source: local_source.map(GdkDragContext::downgrade),
            atoms,
            targets,
            target_names,
            version,
            observation: Cell::new(GdkDropObservation {
                phase: GdkDropPhase::Entered,
                root_position: None,
                time: 0,
                suggested: None,
            }),
            selected: Cell::new(None),
            old_action: Cell::new(None),
        })))
    }

    pub fn downgrade(&self) -> WeakGdkDropContext {
        WeakGdkDropContext(Rc::downgrade(&self.0))
    }

    pub fn get_source_window(&self) -> X11PeerWindow {
        self.0.source
    }

    pub fn get_dest_window(&self) -> GdkWindow {
        self.0.destination.clone()
    }

    pub fn get_protocol(&self) -> GdkDragProtocol {
        GdkDragProtocol::Xdnd
    }

    pub fn version(&self) -> u32 {
        self.0.version
    }

    pub fn targets(&self) -> &[X11Atom] {
        &self.0.targets
    }

    /// gdk_drag_context_list_targets on the destination side: the offered target names.
    pub fn list_targets(&self) -> Vec<GdkAtom> {
        self.0.target_names.clone()
    }

    /// The same-process source context admitted with from_local_enter, while it lives.
    pub fn local_source(&self) -> Option<GdkDragContext> {
        self.0.local_source.as_ref()?.upgrade()
    }

    pub fn same_context(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    /// gdk_drag_context_get_actions on the destination: a same-process source's actions (GDK's
    /// xdnd_read_actions local branch), else the action suggested by the last XdndPosition.
    pub fn get_actions(&self) -> GdkDragActions {
        if let Some(source) = self.local_source() {
            return source.get_actions();
        }
        GdkDragActions::new(self.0.observation.get().suggested)
    }

    pub fn get_suggested_action(&self) -> Option<GdkDragAction> {
        self.0.observation.get().suggested
    }

    pub fn get_selected_action(&self) -> Option<GdkDragAction> {
        self.0.selected.get()
    }

    pub fn old_action(&self) -> Option<GdkDragAction> {
        self.0.old_action.get()
    }

    pub fn observation(&self) -> GdkDropObservation {
        self.0.observation.get()
    }

    fn phase(&self) -> GdkDropPhase {
        self.0.observation.get().phase
    }

    pub fn observe_event(
        &self,
        event: &X11Event,
    ) -> Result<Option<GdkDropObservation>, GdkDragError> {
        self.0
            .destination
            .ensure_native()
            .map_err(GdkDragError::Window)?;
        let Some((window, message_type, words)) = drop_message(event) else {
            return Ok(None);
        };
        if window != self.0.destination.native_window().id() || words[0] != self.0.source.id() {
            return Ok(None);
        }
        let mut observation = self.observation();
        if matches!(
            observation.phase,
            GdkDropPhase::Finished | GdkDropPhase::Left
        ) {
            return Ok(None);
        }
        let dropped = observation.phase == GdkDropPhase::Dropped;
        if message_type == self.0.atoms["XdndPosition"].id() && !dropped {
            observation.phase = GdkDropPhase::Positioned;
            observation.root_position = Some([
                (words[2] >> XDND_COORDINATE_SHIFT) as u16 as i16,
                words[2] as u16 as i16,
            ]);
            observation.time = words[3];
            observation.suggested = self.action_from_atom(words[4]);
        } else if message_type == self.0.atoms["XdndDrop"].id() && !dropped {
            observation.phase = GdkDropPhase::Dropped;
            observation.time = words[2];
        } else if message_type == self.0.atoms["XdndLeave"].id() {
            observation.phase = GdkDropPhase::Left;
            self.0.selected.set(None);
        } else {
            return Ok(None);
        }
        self.0.observation.set(observation);
        Ok(Some(observation))
    }

    // The pinned GTK table maps incoming Private to Copy; Private has no
    // outgoing atom mapping of its own.
    fn action_from_atom(&self, id: u32) -> Option<GdkDragAction> {
        if id == self.0.atoms["XdndActionPrivate"].id() {
            return Some(GdkDragAction::Copy);
        }
        GdkDragAction::ALL
            .into_iter()
            .find(|action| self.0.atoms[action.atom_name()].id() == id)
    }

    fn action_atom(&self, action: Option<GdkDragAction>) -> u32 {
        match action {
            Some(GdkDragAction::Private) | None => 0,
            Some(action) => self.0.atoms[action.atom_name()].id(),
        }
    }

    /// Sends XdndStatus accepting the action (None rejects) while entered or positioned.
    pub async fn drag_status(
        &self,
        action: Option<GdkDragAction>,
        _time: u32,
    ) -> Result<(), GdkDragError> {
        self.0
            .destination
            .ensure_native()
            .map_err(GdkDragError::Window)?;
        if !matches!(
            self.phase(),
            GdkDropPhase::Entered | GdkDropPhase::Positioned
        ) {
            return Err(GdkDragError::InvalidState);
        }
        self.0.selected.set(action);
        let flags = if action.is_some() {
            XDND_ACCEPT | XDND_WANTS_POSITION
        } else {
            0
        };
        let payload = [
            self.0.destination.native_window().id(),
            flags,
            0,
            0,
            self.action_atom(action),
        ];
        let sent = self.send_reply("XdndStatus", payload).await;
        self.0.old_action.set(action);
        sent
    }

    /// Sends XdndFinished after a drop; success reports the selected action.
    pub async fn drop_finish(&self, success: bool, _time: u32) -> Result<(), GdkDragError> {
        self.ensure_connection()?;
        if self.phase() != GdkDropPhase::Dropped {
            return Err(GdkDragError::InvalidState);
        }
        let action = if success {
            self.action_atom(self.0.selected.get())
        } else {
            0
        };
        let payload = [
            self.0.destination.native_window().id(),
            u32::from(success),
            action,
            0,
            0,
        ];
        self.send_reply("XdndFinished", payload).await?;
        let mut observation = self.observation();
        observation.phase = GdkDropPhase::Finished;
        self.0.observation.set(observation);
        Ok(())
    }

    /// Delivers a reply to a same-process source directly, otherwise as a client message.
    async fn send_reply(
        &self,
        name: &'static str,
        payload: [u32; XDND_MESSAGE_WORDS],
    ) -> Result<(), GdkDragError> {
        self.ensure_connection()?;
        let message_type = self.0.atoms[name];
        let Some(local) = &self.0.local_source else {
            let source = self.0.source;
            send_client_message(&self.0.worker, source, source, message_type, payload).await?;
            return Ok(());
        };
        let local = local.upgrade().ok_or(GdkDragError::InvalidState)?;
        drop_local_source_current(&local, &self.0.destination, self.0.source, &self.0.worker)?;
        let mut data = [0; std::mem::size_of::<u32>() * XDND_MESSAGE_WORDS];
        for (word, bytes) in payload
            .iter()
            .zip(data.chunks_exact_mut(std::mem::size_of::<u32>()))
        {
            bytes.copy_from_slice(&word.to_le_bytes());
        }
        let event = X11Event {
            sequence: None,
            synthetic: true,
            kind: X11EventKind::ClientMessage {
                window: self.0.source.id(),
                message_type: message_type.id(),
                format: XDND_MESSAGE_FORMAT,
                data,
            },
        };
        local.handle_event(&event).await?;
        Ok(())
    }

    // Replies address the source; the retained destination XID remains protocol
    // identity after its window closes. A closed display still invalidates work.
    fn ensure_connection(&self) -> Result<(), GdkDragError> {
        self.0
            .destination
            .get_display()
            .ensure_open()
            .map_err(GdkDragError::Desktop)
    }

    /// Finishes the drop; a successful move first converts DELETE on the source. GTK's DELETE
    /// callback acknowledges completion even when the conversion fails after starting.
    pub async fn finish(
        &self,
        service: &GdkDropSelectionService,
        success: bool,
        delete: bool,
        time: u32,
    ) -> Result<(), GdkDragError> {
        if success && delete {
            if self.phase() != GdkDropPhase::Dropped {
                return Err(GdkDragError::InvalidState);
            }
            let target = crate::selection_data::SelectionTarget::new("DELETE")
                .expect("static selection target");
            service.request(self, target, time).await?;
        }
        self.drop_finish(success, time).await
    }
}

/// XdndEnter admission on an owned window: a same-process source joins its live context; a
/// remote one reads through fresh connections to the display with its Xauthority cookie.
pub async fn accept_drop_enter(
    window: &GdkWindow,
    event: &X11Event,
) -> Result<(GdkDropContext, GdkDropSelectionService), GdkDragError> {
    let (_, _, words) = drop_message(event).ok_or(GdkDragError::WrongReply)?;
    let display = window.get_display();
    if let Some(local) = display.local_drag_context(words[0]) {
        let context = GdkDropContext::from_local_enter(window, event, &local).await?;
        let service = GdkDropSelectionService::for_local(&context)?;
        return Ok((context, service));
    }
    let context = GdkDropContext::from_enter(window, event).await?;
    let name = display.name().to_owned();
    let address = crate::x11::X11Display::parse(&name).map_err(GdkDragError::Native)?;
    let cookie = crate::toolkit_init::xauthority_cookie(&name).map(std::sync::Arc::new);
    let service =
        GdkDropSelectionService::for_x11(&context, address, cookie, DROP_SELECTION_SOCKET_TIMEOUT)?;
    Ok((context, service))
}

/// The XdndEnter atom of the window's display, for routing native client messages.
pub async fn xdnd_enter_atom(window: &GdkWindow) -> Result<u32, GdkDragError> {
    Ok(intern(&window.native_display().worker(), "XdndEnter")
        .await?
        .id())
}

/// The message type of an XDND-shaped (format 32) client message addressed to window.
pub fn drop_message_type(window: &GdkWindow, event: &X11Event) -> Option<u32> {
    let (target, message_type, _) = drop_message(event)?;
    (target == window.native_window().id()).then_some(message_type)
}

fn drop_message(event: &X11Event) -> Option<(u32, u32, [u32; XDND_MESSAGE_WORDS])> {
    let X11EventKind::ClientMessage {
        window,
        message_type,
        format: XDND_MESSAGE_FORMAT,
        data,
    } = &event.kind
    else {
        return None;
    };
    let mut words = [0; XDND_MESSAGE_WORDS];
    for (word, bytes) in words
        .iter_mut()
        .zip(data.chunks_exact(std::mem::size_of::<u32>()))
    {
        *word = u32::from_le_bytes(bytes.try_into().ok()?);
    }
    Some((*window, *message_type, words))
}

pub async fn drag_status(
    context: &GdkDropContext,
    action: Option<GdkDragAction>,
    time: u32,
) -> Result<(), GdkDragError> {
    context.drag_status(action, time).await
}

pub async fn drop_finish(
    context: &GdkDropContext,
    success: bool,
    time: u32,
) -> Result<(), GdkDragError> {
    context.drop_finish(success, time).await
}

pub async fn drag_finish(
    context: &GdkDropContext,
    service: &GdkDropSelectionService,
    success: bool,
    delete: bool,
    time: u32,
) -> Result<(), GdkDragError> {
    context.finish(service, success, delete, time).await
}

fn drop_local_source_current(
    source: &GdkDragContext,
    destination: &GdkWindow,
    peer: X11PeerWindow,
    worker: &X11Worker,
) -> Result<(), GdkDragError> {
    source
        .0
        .source
        .ensure_native()
        .map_err(GdkDragError::Window)?;
    if source.0.source_peer != peer
        || !source.0.worker.shares_connection_with(worker)
        || source.0.source.get_display() != destination.get_display()
        || source.get_protocol() != GdkDragProtocol::Xdnd
        || source.get_dest_window().map(|peer| peer.id()) != Some(destination.native_window().id())
    {
        return Err(GdkDragError::InvalidState);
    }
    Ok(())
}

const DROP_SELECTION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(35);
const DROP_SELECTION_SOCKET_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const DROP_TIME_POLL: std::time::Duration = std::time::Duration::from_millis(10);
const DROP_REQUESTOR_EXTENT: u16 = 1;
const DROP_TIME_PROPERTY: &[u8] = b"_HEX_TOOLKIT_DND_TIME";

#[derive(Clone)]
struct DropSelectionNative {
    address: crate::x11::X11Display,
    cookie: Option<std::sync::Arc<crate::x11::X11Cookie>>,
    socket_timeout: std::time::Duration,
}

struct DropSelectionServiceInner {
    owner: WeakGdkDropContext,
    native: Option<DropSelectionNative>,
}

/// The caller supplies server address/authentication for remote sources. Each conversion uses a
/// fresh requestor and the original timestamp, so requests never alias.
#[derive(Clone)]
pub struct GdkDropSelectionService(Rc<DropSelectionServiceInner>);

impl GdkDropSelectionService {
    pub fn for_local(context: &GdkDropContext) -> Result<Self, GdkDragError> {
        if context.0.local_source.is_none() {
            return Err(GdkDragError::InvalidState);
        }
        Self::create(context, None)
    }

    pub fn for_x11(
        context: &GdkDropContext,
        address: crate::x11::X11Display,
        cookie: Option<std::sync::Arc<crate::x11::X11Cookie>>,
        socket_timeout: std::time::Duration,
    ) -> Result<Self, GdkDragError> {
        if socket_timeout.is_zero() || socket_timeout > crate::x11::MAX_X11_IO_TIMEOUT {
            return Err(GdkDragError::InvalidOffer);
        }
        let native = DropSelectionNative {
            address,
            cookie,
            socket_timeout,
        };
        Self::create(context, Some(native))
    }

    fn create(
        context: &GdkDropContext,
        native: Option<DropSelectionNative>,
    ) -> Result<Self, GdkDragError> {
        context
            .0
            .destination
            .ensure_native()
            .map_err(GdkDragError::Window)?;
        Ok(Self(Rc::new(DropSelectionServiceInner {
            owner: context.downgrade(),
            native,
        })))
    }

    /// Converts the target from the drag source. An error means no conversion was started; a
    /// started conversion that fails yields None, which GTK delivers as empty data.
    pub async fn request(
        &self,
        context: &GdkDropContext,
        target: crate::selection_data::SelectionTarget,
        time: u32,
    ) -> Result<Option<crate::selection_data::SelectionData>, GdkDragError> {
        if self
            .0
            .owner
            .upgrade()
            .is_none_or(|current| !Rc::ptr_eq(&current.0, &context.0))
        {
            return Err(GdkDragError::InvalidState);
        }
        context.ensure_connection()?;
        if matches!(context.phase(), GdkDropPhase::Finished | GdkDropPhase::Left) {
            return Err(GdkDragError::InvalidState);
        }
        match (&context.0.local_source, &self.0.native) {
            (Some(source), _) => {
                let source = source.upgrade().ok_or(GdkDragError::InvalidState)?;
                drop_local_source_current(
                    &source,
                    &context.0.destination,
                    context.0.source,
                    &context.0.worker,
                )?;
                if !matches!(
                    source.phase(),
                    GdkDragPhase::Dragging | GdkDragPhase::DropSent
                ) {
                    return Err(GdkDragError::InvalidState);
                }
                Ok(read_local(&source, &target, time).await.ok())
            }
            (None, Some(config)) => read_native(config.clone(), &target, time).await,
            (None, None) => Err(GdkDragError::InvalidState),
        }
    }
}

/// Converts a target directly from a same-process source, as its selection handler would.
async fn read_local(
    source: &GdkDragContext,
    target: &crate::selection_data::SelectionTarget,
    time: u32,
) -> Result<crate::selection_data::SelectionData, GdkDragError> {
    if !owns_selection(
        &source.0.worker,
        source.get_selection(),
        source.0.source_peer,
    )
    .await?
    {
        return Err(GdkDragError::SelectionNotOwned);
    }
    let name = target.name();
    let offer = source
        .0
        .offers
        .iter()
        .find(|offer| offer.value.target().as_str() == name);
    let has_provider = source.0.provider.is_some();
    let (datatype, data) = match offer.map(|offer| &offer.value) {
        _ if name == "DELETE" && has_provider => {
            source
                .invoke_provider(&GdkDragSelectionRequest::Delete { time })
                .await?;
            ("NULL".to_owned(), empty_property()?)
        }
        Some(DragSourceOffer::Ready(offer)) => {
            (offer.property_type.as_str().to_owned(), offer.data.clone())
        }
        _ if name == "TARGETS" => (
            "ATOM".to_owned(),
            X11PropertyData::from_words(source.target_ids()).map_err(GdkDragError::Native)?,
        ),
        _ if name == "TIMESTAMP" && source.0.start_time.get() != 0 => (
            "INTEGER".to_owned(),
            X11PropertyData::from_words(vec![source.0.start_time.get()])
                .map_err(GdkDragError::Native)?,
        ),
        offer => {
            let target = match offer {
                Some(DragSourceOffer::Deferred(target)) => target.clone(),
                _ => crate::gdk_values::GdkAtomTable::new()
                    .intern(name, false)
                    .map_err(|_| GdkDragError::InvalidOffer)?,
            };
            let payload = source
                .invoke_provider(&GdkDragSelectionRequest::Data { target, time })
                .await?
                .ok_or(GdkDragError::Selection(
                    crate::x11_selection::X11SelectionError::Refused,
                ))?;
            (payload.property_type.as_str().to_owned(), payload.data)
        }
    };
    source
        .0
        .source
        .ensure_native()
        .map_err(GdkDragError::Window)?;
    drop_selection_data(target, &datatype, data.format(), data.encoded())
}

/// Converts on a fresh requestor connection; a zero time is first resolved to server time.
async fn read_native(
    config: DropSelectionNative,
    target: &crate::selection_data::SelectionTarget,
    time: u32,
) -> Result<Option<crate::selection_data::SelectionData>, GdkDragError> {
    use crate::x11_selection::{X11SelectionOperation as Op, X11SelectionReply as Reply};
    use std::sync::atomic::{AtomicU32, Ordering};
    let effective_time = std::sync::Arc::new(AtomicU32::new(time));
    let resolved = effective_time.clone();
    let worker = crate::x11_selection::X11SelectionWorker::with_factory(move || {
        let mut connection = crate::x11::X11Connection::connect(
            config.address,
            config.cookie.as_deref(),
            config.socket_timeout,
        )?;
        let (window, _) = connection.create_window(
            crate::x11::X11WindowGeometry {
                x: 0,
                y: 0,
                width: DROP_REQUESTOR_EXTENT,
                height: DROP_REQUESTOR_EXTENT,
            },
            crate::x11::X11EventMask::PROPERTY_CHANGED,
        )?;
        if time == 0 {
            let server_time =
                drop_selection_server_time(&mut connection, window, config.socket_timeout)?;
            resolved.store(server_time, Ordering::Release);
        }
        crate::x11_selection::X11SelectionSession::new(connection, window)
    })
    .map_err(GdkDragError::Selection)?;
    let selection_name = X11AtomName::new(GDK_DRAG_SELECTION_NAME.as_bytes().to_vec())
        .map_err(GdkDragError::Native)?;
    let target_name =
        X11AtomName::new(target.name().as_bytes().to_vec()).map_err(GdkDragError::Native)?;
    let Reply::Atom(selection) =
        drop_selection_operation(&worker, Op::InternAtom(selection_name)).await?
    else {
        return Err(GdkDragError::WrongReply);
    };
    let Reply::Atom(target_atom) =
        drop_selection_operation(&worker, Op::InternAtom(target_name)).await?
    else {
        return Err(GdkDragError::WrongReply);
    };
    let pending = worker
        .submit(Op::Read {
            selection,
            target: target_atom,
            time_ms: effective_time.load(Ordering::Acquire),
            timeout: DROP_SELECTION_TIMEOUT,
        })
        .map_err(|error| GdkDragError::Selection(error.error))?;
    let converted = async {
        let Reply::Value(value) = pending.await.map_err(GdkDragError::Selection)? else {
            return Err(GdkDragError::WrongReply);
        };
        let Reply::AtomName(name) =
            drop_selection_operation(&worker, Op::AtomName(value.property_type)).await?
        else {
            return Err(GdkDragError::WrongReply);
        };
        let datatype =
            String::from_utf8(name.as_bytes().to_vec()).map_err(|_| GdkDragError::InvalidOffer)?;
        drop_selection_data(target, &datatype, value.format, &value.bytes)
    };
    Ok(converted.await.ok())
}

async fn drop_selection_operation(
    worker: &crate::x11_selection::X11SelectionWorker,
    operation: crate::x11_selection::X11SelectionOperation,
) -> Result<crate::x11_selection::X11SelectionReply, GdkDragError> {
    worker
        .submit(operation)
        .map_err(|error| GdkDragError::Selection(error.error))?
        .await
        .map_err(GdkDragError::Selection)
}

fn drop_selection_data(
    target: &crate::selection_data::SelectionTarget,
    datatype: &str,
    format: u8,
    bytes: &[u8],
) -> Result<crate::selection_data::SelectionData, GdkDragError> {
    use crate::selection_data::{SelectionData, SelectionFormat, SelectionTarget};
    let selection =
        SelectionTarget::new(GDK_DRAG_SELECTION_NAME).map_err(GdkDragError::SelectionData)?;
    let datatype = SelectionTarget::new(datatype).map_err(GdkDragError::SelectionData)?;
    let format = match format {
        8 => SelectionFormat::Bits8,
        16 => SelectionFormat::Bits16,
        32 => SelectionFormat::Bits32,
        _ => return Err(GdkDragError::InvalidOffer),
    };
    let mut data = SelectionData::new(selection, target.clone());
    data.set(datatype, format, bytes);
    Ok(data)
}

/// Reads the server time from a PropertyNotify on the requestor; a wrapped zero time is
/// retried until the timeout elapses.
fn drop_selection_server_time(
    connection: &mut crate::x11::X11Connection,
    window: crate::x11::X11Window,
    timeout: std::time::Duration,
) -> Result<u32, crate::x11_selection::X11SelectionError> {
    use crate::x11_selection::X11SelectionError;
    let name = X11AtomName::new(DROP_TIME_PROPERTY.to_vec())?;
    let atom = connection
        .intern_atom(&name, false)?
        .ok_or(X11SelectionError::Invalid("missing timestamp atom"))?;
    let integer_name = X11AtomName::new(b"INTEGER".to_vec())?;
    let integer = connection
        .intern_atom(&integer_name, false)?
        .ok_or(X11SelectionError::Invalid("missing integer atom"))?;
    let data = X11PropertyData::from_words(vec![1])?;
    let started = std::time::Instant::now();
    loop {
        let request = connection.change_property(window, atom, integer, &data)?;
        let barrier = connection.synchronize()?;
        if let Some(error) = barrier.errors.first() {
            return Err(X11SelectionError::ServerRejected(*error));
        }
        let mut wrapped_zero = false;
        while started.elapsed() < timeout {
            let remaining = timeout.saturating_sub(started.elapsed());
            match connection.poll_message(remaining.min(DROP_TIME_POLL))? {
                Some(crate::x11::X11ServerMessage::Event(X11Event {
                    synthetic: false,
                    sequence: Some(sequence),
                    kind:
                        X11EventKind::PropertyChanged {
                            window: id,
                            atom: property,
                            time_ms,
                            state: crate::x11::X11PropertyState::NewValue,
                        },
                })) if id == window.id()
                    && property == atom.id()
                    && sequence == request.sequence as u16 =>
                {
                    if time_ms != 0 {
                        return Ok(time_ms);
                    }
                    wrapped_zero = true;
                    break;
                }
                Some(crate::x11::X11ServerMessage::Error(error)) => {
                    return Err(X11SelectionError::ServerRejected(error));
                }
                _ => {}
            }
        }
        if !wrapped_zero {
            return Err(X11SelectionError::TimedOut);
        }
    }
}
