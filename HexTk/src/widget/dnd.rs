//! Module: hex_toolkit::widget::dnd
//! Purpose: WidgetState selections, drag sources, drag destinations and drop data.
//! Created: 2026-10-05
//! Architecture: Selection owners and drag state attach to WidgetInner and route through
//! gdk_drag contexts and event controllers; toplevels with destination sites register XdndAware
//! and dispatch native drops. Signals run normal handlers, the class handler, then after ones.
//! GTK3.24.52 gtkwidget, gtklabel, gtkbutton and gtkmnemonichash semantics derive
//! from GTK contributors, LGPL-2.0-or-later. Notification ordering follows GLib
//! 2.84 gobject/gsignal, LGPL-2.1-or-later; no legacy implementation is bundled.

use super::*;

impl WidgetState {
    pub fn drag_check_threshold(
        &self,
        start_x: i32,
        start_y: i32,
        current_x: i32,
        current_y: i32,
    ) -> Result<bool, WidgetError> {
        self.ensure_live()?;
        let threshold = self
            .bound_settings()?
            .and_then(|settings| settings.get("gtk-dnd-drag-threshold").ok())
            .and_then(|value| match value {
                crate::settings::SettingValue::Integer(value) => Some(value),
                _ => None,
            })
            .unwrap_or(crate::settings::DEFAULT_DND_DRAG_THRESHOLD);
        Ok(
            (i64::from(current_x) - i64::from(start_x)).abs() > threshold
                || (i64::from(current_y) - i64::from(start_y)).abs() > threshold,
        )
    }
}

// GTK reports a native retrieval as failed after thirty seconds without progress.
const SELECTION_RETRIEVAL_TIMEOUT_MS: u64 = 30_000;
pub(super) const SELECTION_PROPERTY: &str = "GDK_SELECTION";
pub(super) const SELECTION_INCR: &str = "INCR";
const SELECTION_MULTIPLE: &str = "MULTIPLE";
const SELECTION_TARGETS: &str = "TARGETS";
const SELECTION_TIMESTAMP: &str = "TIMESTAMP";
const SELECTION_SAVE_TARGETS: &str = "SAVE_TARGETS";
const SELECTION_INTEGER: &str = "INTEGER";
const SELECTION_NULL: &str = "NULL";
const SELECTION_WORD_BYTES: usize = std::mem::size_of::<u32>();
const SELECTION_SHORT_BYTES: usize = std::mem::size_of::<u16>();
const SELECTION_PAIR_WORDS: usize = 2;
// MULTIPLE requests read at most this many 32-bit words of target/property pairs.
const SELECTION_MULTIPLE_WORDS: u32 = 1 << 12;

// GDK button masks cover buttons one through five.
const WIDGET_DRAG_MAX_BUTTON: u32 = 5;
const WIDGET_DRAG_DEFAULT_MOTION: u8 = 1;
const WIDGET_DRAG_DEFAULT_HIGHLIGHT: u8 = 1 << 1;
const WIDGET_DRAG_DEFAULT_DROP: u8 = 1 << 2;
// GTK's default and site drag icons place the pointer two pixels outside the top-left corner.
const WIDGET_DRAG_ICON_HOTSPOT: (i16, i16) = (-2, -2);
const WIDGET_DRAG_DEFAULT_ICON: &str = "text-x-generic";
// gtk_drag_begin_with_coordinates uses -1 for an unspecified start coordinate.
const WIDGET_DRAG_UNSET_COORDINATE: i32 = -1;
/// gtk_drag_dest_motion's fallback when the suggested action is not allowed: lowest bit first.
const WIDGET_DRAG_ACTION_ORDER: [crate::gdk_drag::GdkDragAction; 5] = [
    crate::gdk_drag::GdkDragAction::Copy,
    crate::gdk_drag::GdkDragAction::Move,
    crate::gdk_drag::GdkDragAction::Link,
    crate::gdk_drag::GdkDragAction::Private,
    crate::gdk_drag::GdkDragAction::Ask,
];

// Normal handlers, the class handler, then after handlers. The after membership is
// taken before delivery starts, so handlers connected during emission wait.
fn emit_notification<T>(normal: &Signal<T>, after: &Signal<T>, value: &T, class: impl FnOnce()) {
    let after_ids = after.snapshot_ids();
    normal.emit(value);
    class();
    after.emit_in(value, &after_ids, |_, ()| false, || false);
}

// Like emit_notification, but a true result from any phase stops the later phases.
fn emit_decision<T>(
    normal: &Signal<T, bool>,
    after: &Signal<T, bool>,
    value: &T,
    class: impl FnOnce() -> bool,
) -> bool {
    let after_ids = after.snapshot_ids();
    if normal.emit_handled(value).is_some() || class() {
        return true;
    }
    let mut handled = false;
    after.emit_in(
        value,
        &after_ids,
        |_, result| {
            handled = result;
            result
        },
        || false,
    );
    handled
}

#[derive(Debug)]
pub enum WidgetSelectionError {
    Widget(WidgetError),
    Data(crate::selection_data::SelectionDataError),
    Native(Box<WidgetNativeError>),
    Desktop(Box<crate::gdk_desktop::GdkNativeDesktopError>),
    Worker(crate::x11_worker::X11WorkerError),
    Submission(Box<crate::x11_worker::X11SubmissionError>),
    Event(crate::gdk_event::GdkEventError),
    ForeignDisplay,
    InvalidSelection,
    Stale,
    WrongReply,
    UnregisteredTarget,
}

impl std::fmt::Display for WidgetSelectionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "widget selection: {self:?}")
    }
}

impl std::error::Error for WidgetSelectionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(error) => Some(error),
            Self::Data(error) => Some(error),
            Self::Native(error) => Some(error.as_ref()),
            Self::Desktop(error) => Some(error.as_ref()),
            Self::Worker(error) => Some(error),
            Self::Submission(error) => Some(&error.error),
            Self::Event(error) => Some(error),
            _ => None,
        }
    }
}

// One caller-owned application context replaces the process-global selection owner list; claims
// keep native identities, and widget bodies are weak, pinned only across operations.
#[derive(Clone)]
pub struct WidgetSelectionContext(Rc<WidgetSelectionContextInner>);

struct WidgetSelectionContextInner {
    default_display: crate::gdk_desktop::GdkNativeDisplay,
    owners: RefCell<Vec<WidgetSelectionOwner>>,
}

struct WidgetSelectionOwner {
    widget: WeakWidgetState,
    display: crate::gdk_desktop::GdkNativeDisplay,
    window: crate::gdk_window::GdkWindow,
    selection: crate::gdk_values::GdkAtom,
    native_selection: crate::x11::X11Atom,
    time: u32,
    filter: HandlerId,
}

impl WidgetSelectionOwner {
    fn owned_by(&self, widget: &WidgetState) -> bool {
        self.widget
            .upgrade()
            .is_some_and(|owner| owner.shares_state_with(widget))
    }
}

impl Drop for WidgetSelectionOwner {
    fn drop(&mut self) {
        self.window.remove_filter(self.filter);
    }
}

// One-shot result of a claim that continues on the widget's runtime after its waiter is gone.
#[derive(Default)]
struct WidgetSelectionClaimSlot {
    result: RefCell<Option<Result<bool, WidgetSelectionError>>>,
    waker: RefCell<Option<std::task::Waker>>,
}

struct WidgetSelectionClaimWait(Rc<WidgetSelectionClaimSlot>);

impl std::future::Future for WidgetSelectionClaimWait {
    type Output = Result<bool, WidgetSelectionError>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        match self.0.result.borrow_mut().take() {
            Some(result) => std::task::Poll::Ready(result),
            None => {
                self.0.waker.replace(Some(context.waker().clone()));
                std::task::Poll::Pending
            }
        }
    }
}

// A native retrieval started by selection_convert; INCR transfers accumulate in incr.
struct WidgetSelectionRetrieval {
    window: crate::gdk_window::GdkWindow,
    filter: HandlerId,
    timer: Option<crate::context::RuntimeTimer>,
    selection: crate::selection_data::SelectionTarget,
    target: crate::selection_data::SelectionTarget,
    incr: Option<WidgetSelectionPayload>,
}

#[derive(Clone)]
struct WidgetSelectionPayload {
    data_type: crate::selection_data::SelectionTarget,
    format: crate::selection_data::SelectionFormat,
    bytes: Vec<u8>,
    time: u32,
}

impl Drop for WidgetSelectionRetrieval {
    fn drop(&mut self) {
        self.window.remove_filter(self.filter);
    }
}

async fn selection_worker_op(
    worker: &crate::x11_worker::X11Worker,
    operation: crate::x11_worker::X11Operation,
) -> Result<crate::x11_worker::X11OperationResult, WidgetSelectionError> {
    worker
        .submit(operation)
        .map_err(|error| WidgetSelectionError::Submission(Box::new(error)))?
        .await
        .map_err(WidgetSelectionError::Worker)
}

async fn selection_native_op(
    worker: &crate::x11_worker::X11Worker,
    operation: crate::x11::X11NativeDesktopOperation,
) -> Result<crate::x11::X11NativeDesktopResult, WidgetSelectionError> {
    let operation = crate::x11_worker::X11Operation::Desktop(
        crate::x11::X11DesktopOperation::Native(operation),
    );
    match selection_worker_op(worker, operation).await? {
        crate::x11_worker::X11OperationResult::Desktop(crate::x11::X11DesktopResult::Native(
            result,
        )) => Ok(result),
        _ => Err(WidgetSelectionError::WrongReply),
    }
}

pub(super) async fn selection_intern(
    worker: &crate::x11_worker::X11Worker,
    name: &str,
) -> Result<crate::x11::X11Atom, WidgetSelectionError> {
    let name = crate::x11::X11AtomName::new(name.as_bytes().to_vec()).map_err(|error| {
        WidgetSelectionError::Desktop(Box::new(crate::gdk_desktop::GdkNativeDesktopError::Native(
            error,
        )))
    })?;
    let operation = crate::x11_worker::X11Operation::InternAtom {
        name,
        only_if_exists: false,
    };
    match selection_worker_op(worker, operation).await? {
        crate::x11_worker::X11OperationResult::AtomInterned(atom) => {
            atom.ok_or(WidgetSelectionError::InvalidSelection)
        }
        _ => Err(WidgetSelectionError::WrongReply),
    }
}

pub(super) async fn selection_atom_name(
    worker: &crate::x11_worker::X11Worker,
    id: u32,
) -> Result<crate::selection_data::SelectionTarget, WidgetSelectionError> {
    let operation = crate::x11_worker::X11Operation::AtomNameId(id);
    match selection_worker_op(worker, operation).await? {
        crate::x11_worker::X11OperationResult::AtomName(name) => {
            let name = std::str::from_utf8(name.as_bytes())
                .map_err(|_| WidgetSelectionError::InvalidSelection)?;
            crate::selection_data::SelectionTarget::new(name).map_err(WidgetSelectionError::Data)
        }
        _ => Err(WidgetSelectionError::WrongReply),
    }
}

async fn selection_atom_from_id(
    worker: &crate::x11_worker::X11Worker,
    id: u32,
) -> Result<crate::x11::X11Atom, WidgetSelectionError> {
    let operation = crate::x11::X11NativeDesktopOperation::AtomFromId { id };
    match selection_native_op(worker, operation).await? {
        crate::x11::X11NativeDesktopResult::Atom(atom) => Ok(atom),
        _ => Err(WidgetSelectionError::WrongReply),
    }
}

async fn selection_peer(
    worker: &crate::x11_worker::X11Worker,
    id: u32,
) -> Result<crate::x11::X11PeerWindow, WidgetSelectionError> {
    let operation =
        crate::x11_worker::X11Operation::Desktop(crate::x11::X11DesktopOperation::PeerWindow {
            id,
        });
    match selection_worker_op(worker, operation).await? {
        crate::x11_worker::X11OperationResult::Desktop(
            crate::x11::X11DesktopResult::PeerWindow(peer),
        ) => Ok(peer),
        _ => Err(WidgetSelectionError::WrongReply),
    }
}

/// Native property units for answered selection data; None for an unanswered request. 16 and
/// 32-bit payloads hold little-endian host units, as SelectionData stores them.
pub(super) fn native_selection_payload(
    data: &crate::selection_data::SelectionData,
) -> Result<
    Option<(
        crate::selection_data::SelectionTarget,
        crate::x11::X11PropertyData,
    )>,
    crate::x11::X11Error,
> {
    let (Some(data_type), Some(format), Some(bytes)) =
        (data.data_type(), data.format(), data.data())
    else {
        return Ok(None);
    };
    let payload = match format {
        crate::selection_data::SelectionFormat::Bits8 => {
            crate::x11::X11PropertyData::from_bytes(bytes.to_vec())
        }
        crate::selection_data::SelectionFormat::Bits16 => crate::x11::X11PropertyData::from_shorts(
            bytes
                .chunks_exact(SELECTION_SHORT_BYTES)
                .map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]))
                .collect(),
        ),
        crate::selection_data::SelectionFormat::Bits32 => crate::x11::X11PropertyData::from_words(
            bytes
                .chunks_exact(SELECTION_WORD_BYTES)
                .map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
                .collect(),
        ),
    }?;
    Ok(Some((data_type.clone(), payload)))
}

fn selection_format(bits: u8) -> Option<crate::selection_data::SelectionFormat> {
    match bits {
        8 => Some(crate::selection_data::SelectionFormat::Bits8),
        16 => Some(crate::selection_data::SelectionFormat::Bits16),
        32 => Some(crate::selection_data::SelectionFormat::Bits32),
        _ => None,
    }
}

// Writes answered data to the requestor property; false when there is nothing to write or the
// server refused it, which GTK reports as a refused conversion.
async fn write_selection_property(
    worker: &crate::x11_worker::X11Worker,
    requestor: crate::x11::X11PeerWindow,
    property: crate::x11::X11Atom,
    data: &crate::selection_data::SelectionData,
) -> Result<bool, WidgetSelectionError> {
    let Ok(Some((data_type, payload))) = native_selection_payload(data) else {
        return Ok(false);
    };
    let property_type = selection_intern(worker, data_type.name()).await?;
    let operation = crate::x11::X11NativeDesktopOperation::PeerPropertyChange {
        window: requestor,
        property,
        property_type,
        data: payload,
    };
    Ok(selection_native_op(worker, operation).await.is_ok())
}

pub struct WidgetSelectionOwnership {
    pub widget: Option<WidgetState>,
    pub display: crate::gdk_desktop::GdkDisplay,
    pub selection: crate::gdk_values::GdkAtom,
    pub time: u32,
}

// Submitted cleanup cannot be cancelled by dropping its waiter. This handle
// retains the exact native display and window while the release completes.
pub struct WidgetSelectionCleanup {
    display: crate::gdk_desktop::GdkNativeDisplay,
    window: crate::gdk_window::GdkWindow,
    future: crate::x11_worker::X11DetachedOperation,
}

impl WidgetSelectionCleanup {
    pub async fn wait(self) -> Result<crate::x11::X11SelectionOwner, WidgetSelectionError> {
        let Self {
            display: _display,
            window: _window,
            future,
        } = self;
        match future.await.map_err(WidgetSelectionError::Worker)? {
            crate::x11_worker::X11OperationResult::Desktop(
                crate::x11::X11DesktopResult::Native(
                    crate::x11::X11NativeDesktopResult::SelectionOwner(owner),
                ),
            ) => Ok(owner),
            _ => Err(WidgetSelectionError::WrongReply),
        }
    }
}

impl WidgetSelectionContext {
    pub fn new(default_display: &crate::gdk_desktop::GdkNativeDisplay) -> Self {
        Self(Rc::new(WidgetSelectionContextInner {
            default_display: default_display.clone(),
            owners: RefCell::new(Vec::new()),
        }))
    }

    pub fn selection_owner(
        &self,
        display: &crate::gdk_desktop::GdkDisplay,
        selection: &crate::gdk_values::GdkAtom,
    ) -> Option<WidgetSelectionOwnership> {
        self.0
            .owners
            .borrow()
            .iter()
            .find(|owner| {
                owner.display.identity() == *display
                    && owner.selection.as_str() == selection.as_str()
            })
            .map(|owner| WidgetSelectionOwnership {
                widget: owner.widget.upgrade(),
                display: owner.display.identity(),
                selection: owner.selection.clone(),
                time: owner.time,
            })
    }

    fn observe_clear(&self, widget: &WidgetState, selection: &crate::gdk_values::GdkAtom) {
        let retired: Vec<_> = {
            let mut owners = self.0.owners.borrow_mut();
            let (cleared, kept) = std::mem::take(&mut *owners).into_iter().partition(|owner| {
                owner.selection.as_str() == selection.as_str() && owner.owned_by(widget)
            });
            *owners = kept;
            cleared
        };
        drop(retired);
    }

    pub async fn selection_owner_set(
        &self,
        widget: Option<&WidgetState>,
        selection: &crate::gdk_values::GdkAtom,
        time: u32,
    ) -> Result<bool, WidgetSelectionError> {
        let display = match widget {
            Some(widget) => widget
                .get_window()
                .ok_or(WidgetSelectionError::InvalidSelection)?
                .native_display()
                .native_desktop()
                .ok_or(WidgetSelectionError::ForeignDisplay)?,
            None => self.0.default_display.clone(),
        };
        self.selection_owner_set_for_display(&display, widget, selection, time)
            .await
    }

    /// Whether the server accepted the claim; the previous owner gets SelectionClear. A claim runs
    /// on the widget runtime when present, so dropping this future still records accepted owners.
    pub async fn selection_owner_set_for_display(
        &self,
        display: &crate::gdk_desktop::GdkNativeDisplay,
        widget: Option<&WidgetState>,
        selection: &crate::gdk_values::GdkAtom,
        time: u32,
    ) -> Result<bool, WidgetSelectionError> {
        let runtime = widget.and_then(|widget| widget.current_event_runtime().ok().flatten());
        let Some(runtime) = runtime else {
            return self.claim(display, widget, selection, time).await;
        };
        let slot = Rc::new(WidgetSelectionClaimSlot::default());
        let task_slot = slot.clone();
        let context = self.clone();
        let display = display.clone();
        let widget = widget.cloned();
        let selection = selection.clone();
        runtime.context().spawn_local(async move {
            let result = context
                .claim(&display, widget.as_ref(), &selection, time)
                .await;
            task_slot.result.replace(Some(result));
            if let Some(waker) = task_slot.waker.take() {
                waker.wake();
            }
        });
        WidgetSelectionClaimWait(slot).await
    }

    async fn claim(
        &self,
        display: &crate::gdk_desktop::GdkNativeDisplay,
        widget: Option<&WidgetState>,
        selection: &crate::gdk_values::GdkAtom,
        time: u32,
    ) -> Result<bool, WidgetSelectionError> {
        if selection.as_str().is_empty() {
            return Err(WidgetSelectionError::InvalidSelection);
        }
        let _body = widget
            .map(WidgetState::capture_owning_body)
            .transpose()
            .map_err(WidgetSelectionError::Widget)?;
        let window = match widget {
            Some(widget) => {
                widget.ensure_live().map_err(WidgetSelectionError::Widget)?;
                if !widget.get_realized() {
                    return Err(WidgetSelectionError::Native(Box::new(
                        WidgetNativeError::NotRealized,
                    )));
                }
                let window = widget
                    .get_window()
                    .ok_or(WidgetSelectionError::InvalidSelection)?;
                if window.is_destroyed() || window.get_display() != display.identity() {
                    return Err(WidgetSelectionError::ForeignDisplay);
                }
                widget.register_selection_context(self);
                Some(window)
            }
            None => None,
        };
        let native_selection = selection_intern(&display.worker(), selection.as_str()).await?;
        let native_window = window
            .as_ref()
            .map(crate::gdk_window::GdkWindow::native_window);
        let owner = display
            .selection_owner_set(native_selection, native_window, time)
            .await
            .map_err(|error| WidgetSelectionError::Desktop(Box::new(error)))?;
        let accepted =
            owner.window.map(|window| window.id()) == native_window.map(|window| window.id());
        if !accepted {
            return Ok(false);
        }
        if let (Some(widget), Some(window)) = (widget, &window) {
            if widget.is_destroyed()
                || !widget
                    .get_window()
                    .is_some_and(|current| current.shares_object_with(window))
            {
                drop(Self::queue_release(display, window, native_selection)?);
                return Err(WidgetSelectionError::Stale);
            }
        }
        let retired = {
            let mut owners = self.0.owners.borrow_mut();
            let index = owners.iter().position(|owner| {
                owner.display.identity() == display.identity()
                    && owner.selection.as_str() == selection.as_str()
            });
            let retired = index.map(|index| owners.remove(index));
            if let (Some(widget), Some(window)) = (widget, window) {
                let filter = self.install_owner_filter(widget, &window, display, native_selection);
                owners.insert(
                    0,
                    WidgetSelectionOwner {
                        widget: widget.downgrade(),
                        display: display.clone(),
                        window,
                        selection: selection.clone(),
                        native_selection,
                        time,
                        filter,
                    },
                );
            }
            retired
        };
        if let Some(old) = retired.and_then(|old| old.widget.upgrade()).filter(|old| {
            !old.is_destroyed() && widget.is_none_or(|next| !old.shares_state_with(next))
        }) {
            Self::send_selection_clear(&old, selection, time).await?;
        }
        Ok(true)
    }

    // Forwarded SelectionRequest events run selection-get and a current SelectionClear becomes
    // selection-clear-event on the owner's runtime; a clear older than the claim is dropped.
    fn install_owner_filter(
        &self,
        widget: &WidgetState,
        window: &crate::gdk_window::GdkWindow,
        display: &crate::gdk_desktop::GdkNativeDisplay,
        native_selection: crate::x11::X11Atom,
    ) -> HandlerId {
        use crate::gdk_window::GdkWindowFilterResult;
        let owner = widget.downgrade();
        let context = Rc::downgrade(&self.0);
        let display = display.downgrade();
        let window_id = window.native_window().id();
        let selection_id = native_selection.id();
        window.add_filter(move |frame| {
            let (Some(widget), Some(context), Some(display)) =
                (owner.upgrade(), context.upgrade(), display.upgrade())
            else {
                return GdkWindowFilterResult::Continue;
            };
            let Some(runtime) = widget.current_event_runtime().ok().flatten() else {
                return GdkWindowFilterResult::Continue;
            };
            let context = WidgetSelectionContext(context);
            match &frame.event.kind {
                crate::x11::X11EventKind::SelectionRequested(request)
                    if request.selection == selection_id && request.owner_window == window_id =>
                {
                    let request = request.clone();
                    runtime.context().spawn_local(async move {
                        let _ = widget
                            .deliver_selection_event(
                                &display,
                                GdkEventType::SelectionRequest,
                                request.selection,
                                request.target,
                                request.property,
                                request.time_ms,
                                request.requestor_window,
                            )
                            .await;
                    });
                    GdkWindowFilterResult::Remove
                }
                crate::x11::X11EventKind::SelectionCleared {
                    time_ms,
                    owner_window,
                    selection,
                } if !frame.event.synthetic
                    && *owner_window == window_id
                    && *selection == selection_id =>
                {
                    let Some((atom, time)) = context.owned_selection(&widget, &display, *selection)
                    else {
                        return GdkWindowFilterResult::Remove;
                    };
                    if time != crate::gdk_desktop::GDK_CURRENT_TIME && *time_ms < time {
                        return GdkWindowFilterResult::Remove;
                    }
                    let time = *time_ms;
                    runtime.context().spawn_local(async move {
                        let _ = Self::send_selection_clear(&widget, &atom, time).await;
                    });
                    GdkWindowFilterResult::Remove
                }
                _ => GdkWindowFilterResult::Continue,
            }
        })
    }

    // The selection and claim time this widget currently owns for a native selection.
    fn owned_selection(
        &self,
        widget: &WidgetState,
        display: &crate::gdk_desktop::GdkNativeDisplay,
        native_selection: u32,
    ) -> Option<(crate::gdk_values::GdkAtom, u32)> {
        self.0
            .owners
            .borrow()
            .iter()
            .find(|owner| {
                owner.display.identity() == display.identity()
                    && owner.native_selection.id() == native_selection
                    && owner.owned_by(widget)
            })
            .map(|owner| (owner.selection.clone(), owner.time))
    }

    /// GTK's selection request handling: TARGETS, TIMESTAMP, MULTIPLE and SAVE_TARGETS have
    /// default answers, other targets run selection-get; a refused conversion notifies None.
    pub(super) async fn serve_request(
        &self,
        widget: &WidgetState,
        display: &crate::gdk_desktop::GdkNativeDisplay,
        request: crate::x11::X11SelectionRequestEvent,
    ) -> Result<(), WidgetSelectionError> {
        let worker = display.worker();
        let requestor = selection_peer(&worker, request.requestor_window).await?;
        let property_id = request.property.unwrap_or(request.target);
        let answered = match self.owned_selection(widget, display, request.selection) {
            Some((_, owner_time)) => self
                .answer_request(widget, &worker, requestor, &request, owner_time)
                .await
                .unwrap_or(false),
            None => false,
        };
        let notification = crate::x11::X11SelectionNotifyEvent {
            time_ms: request.time_ms,
            requestor_window: request.requestor_window,
            selection: request.selection,
            target: request.target,
            property: answered.then_some(property_id),
        };
        let operation = crate::x11::X11NativeDesktopOperation::SelectionNotify {
            window: requestor,
            notification,
        };
        selection_native_op(&worker, operation).await.map(drop)
    }

    async fn answer_request(
        &self,
        widget: &WidgetState,
        worker: &crate::x11_worker::X11Worker,
        requestor: crate::x11::X11PeerWindow,
        request: &crate::x11::X11SelectionRequestEvent,
        owner_time: u32,
    ) -> Result<bool, WidgetSelectionError> {
        let selection = selection_atom_name(worker, request.selection).await?;
        let target = selection_atom_name(worker, request.target).await?;
        let property =
            selection_atom_from_id(worker, request.property.unwrap_or(request.target)).await?;
        if target.name() == SELECTION_MULTIPLE && request.property.is_some() {
            return self
                .answer_multiple(widget, worker, requestor, property, request, owner_time)
                .await;
        }
        let data = widget
            .selection_payload(worker, selection, target, request.time_ms, owner_time)
            .await?;
        write_selection_property(worker, requestor, property, &data).await
    }

    // Each target/property pair is converted in order; a refused pair has its property replaced
    // by None before the pair list is written back.
    async fn answer_multiple(
        &self,
        widget: &WidgetState,
        worker: &crate::x11_worker::X11Worker,
        requestor: crate::x11::X11PeerWindow,
        property: crate::x11::X11Atom,
        request: &crate::x11::X11SelectionRequestEvent,
        owner_time: u32,
    ) -> Result<bool, WidgetSelectionError> {
        let selection = selection_atom_name(worker, request.selection).await?;
        let operation = crate::x11::X11NativeDesktopOperation::PropertyGet {
            window: requestor,
            property,
            expected_type: None,
            offset: 0,
            length: SELECTION_MULTIPLE_WORDS,
            delete: false,
        };
        let crate::x11::X11NativeDesktopResult::Property(reply) =
            selection_native_op(worker, operation).await?
        else {
            return Err(WidgetSelectionError::WrongReply);
        };
        let (Some(pair_type), Some(data)) = (reply.property_type, reply.data) else {
            return Ok(false);
        };
        if reply.format != crate::selection_data::SelectionFormat::Bits32.bits() {
            return Ok(false);
        }
        let mut words: Vec<u32> = data
            .encoded()
            .chunks_exact(SELECTION_WORD_BYTES)
            .map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
            .collect();
        for pair in words.chunks_exact_mut(SELECTION_PAIR_WORDS) {
            let target = selection_atom_name(worker, pair[0]).await?;
            let destination = selection_atom_from_id(worker, pair[1]).await?;
            let data = widget
                .selection_payload(
                    worker,
                    selection.clone(),
                    target,
                    request.time_ms,
                    owner_time,
                )
                .await?;
            if !write_selection_property(worker, requestor, destination, &data).await? {
                pair[1] = 0;
            }
        }
        let data = crate::x11::X11PropertyData::from_words(words).map_err(|error| {
            WidgetSelectionError::Desktop(Box::new(
                crate::gdk_desktop::GdkNativeDesktopError::Native(error),
            ))
        })?;
        let operation = crate::x11::X11NativeDesktopOperation::PeerPropertyChange {
            window: requestor,
            property,
            property_type: pair_type,
            data,
        };
        Ok(selection_native_op(worker, operation).await.is_ok())
    }

    /// gtk_selection_convert: false during another retrieval. A local owner answers at once, else
    /// forwarded SelectionNotify/INCR events finish it; failure or 30 s idle reports length -1.
    pub async fn selection_convert(
        &self,
        widget: &WidgetState,
        selection: &crate::gdk_values::GdkAtom,
        target: &crate::gdk_values::GdkAtom,
        time: u32,
    ) -> Result<bool, WidgetSelectionError> {
        if selection.as_str().is_empty() {
            return Err(WidgetSelectionError::InvalidSelection);
        }
        widget.ensure_live().map_err(WidgetSelectionError::Widget)?;
        if !widget.get_realized() {
            return Err(WidgetSelectionError::Native(Box::new(
                WidgetNativeError::NotRealized,
            )));
        }
        if widget.inner.selection.retrieval.borrow().is_some() {
            return Ok(false);
        }
        let window = widget
            .get_window()
            .ok_or(WidgetSelectionError::InvalidSelection)?;
        let display = window
            .native_display()
            .native_desktop()
            .ok_or(WidgetSelectionError::ForeignDisplay)?;
        let worker = display.worker();
        let selection_name = crate::selection_data::SelectionTarget::new(selection.as_str())
            .map_err(WidgetSelectionError::Data)?;
        let target_name = crate::selection_data::SelectionTarget::new(target.as_str())
            .map_err(WidgetSelectionError::Data)?;
        let local = self
            .0
            .owners
            .borrow()
            .iter()
            .find(|owner| {
                owner.display.identity() == display.identity()
                    && owner.selection.as_str() == selection.as_str()
            })
            .and_then(|owner| {
                owner
                    .widget
                    .upgrade()
                    .filter(|owner| !owner.is_destroyed())
                    .map(|widget| (widget, owner.time))
            });
        if let Some((owner, owner_time)) = local {
            let data = owner
                .selection_payload(&worker, selection_name, target_name, time, owner_time)
                .await?;
            widget.dispatch_selection_received(data, time)?;
            return Ok(true);
        }
        let native_selection = selection_intern(&worker, selection.as_str()).await?;
        let native_target = selection_intern(&worker, target.as_str()).await?;
        let property = selection_intern(&worker, SELECTION_PROPERTY).await?;
        if widget.inner.selection.retrieval.borrow().is_some() {
            return Ok(false);
        }
        let filter = Self::install_retrieval_filter(
            widget,
            &window,
            &display,
            native_selection.id(),
            property,
        );
        widget
            .inner
            .selection
            .retrieval
            .replace(Some(WidgetSelectionRetrieval {
                window: window.clone(),
                filter,
                timer: None,
                selection: selection_name,
                target: target_name,
                incr: None,
            }));
        if let Err(error) = display
            .selection_convert(
                window.native_window(),
                native_selection,
                native_target,
                time,
            )
            .await
        {
            widget.inner.selection.retrieval.take();
            return Err(WidgetSelectionError::Desktop(Box::new(error)));
        }
        widget.arm_retrieval_timeout();
        Ok(true)
    }

    fn install_retrieval_filter(
        widget: &WidgetState,
        window: &crate::gdk_window::GdkWindow,
        display: &crate::gdk_desktop::GdkNativeDisplay,
        native_selection: u32,
        property: crate::x11::X11Atom,
    ) -> HandlerId {
        use crate::gdk_window::GdkWindowFilterResult;
        let owner = widget.downgrade();
        let display = display.downgrade();
        let window_id = window.native_window().id();
        window.add_filter(move |frame| {
            let (Some(widget), Some(display)) = (owner.upgrade(), display.upgrade()) else {
                return GdkWindowFilterResult::Continue;
            };
            let Some(runtime) = widget.current_event_runtime().ok().flatten() else {
                return GdkWindowFilterResult::Continue;
            };
            match &frame.event.kind {
                crate::x11::X11EventKind::SelectionNotified(reply)
                    if reply.requestor_window == window_id
                        && reply.selection == native_selection =>
                {
                    let reply = reply.clone();
                    runtime.context().spawn_local(async move {
                        let _ = widget
                            .deliver_selection_event(
                                &display,
                                GdkEventType::SelectionNotify,
                                reply.selection,
                                reply.target,
                                reply.property,
                                reply.time_ms,
                                reply.requestor_window,
                            )
                            .await;
                    });
                    GdkWindowFilterResult::Remove
                }
                crate::x11::X11EventKind::PropertyChanged {
                    window,
                    atom,
                    state: crate::x11::X11PropertyState::NewValue,
                    ..
                } if *window == window_id && *atom == property.id() => {
                    let incr_active = widget
                        .inner
                        .selection
                        .retrieval
                        .borrow()
                        .as_ref()
                        .is_some_and(|retrieval| retrieval.incr.is_some());
                    if incr_active {
                        runtime.context().spawn_local(async move {
                            widget.receive_selection_chunk(&display, property).await;
                        });
                    }
                    GdkWindowFilterResult::Continue
                }
                _ => GdkWindowFilterResult::Continue,
            }
        })
    }

    async fn send_selection_clear(
        widget: &WidgetState,
        selection: &crate::gdk_values::GdkAtom,
        time: u32,
    ) -> Result<(), WidgetSelectionError> {
        let _body = widget
            .capture_owning_body()
            .map_err(WidgetSelectionError::Widget)?;
        let window = widget.get_window().ok_or(WidgetSelectionError::Stale)?;
        let display = window
            .native_display()
            .native_desktop()
            .ok_or(WidgetSelectionError::ForeignDisplay)?;
        let event_window = Self::event_window(&display, &window).await?;
        let mut clear = GdkEvent::new(GdkEventType::SelectionClear);
        clear
            .set_window(Some(event_window))
            .map_err(WidgetSelectionError::Event)?;
        clear
            .set_payload(GdkEventPayload::Selection {
                selection: Some(selection.clone()),
                target: None,
                property: None,
                time,
                requestor: None,
            })
            .map_err(WidgetSelectionError::Event)?;
        widget.emit_event(&clear, true);
        Ok(())
    }

    /// Releases every claim owned by widget with CurrentTime, as GTK remove-all does.
    pub fn queue_remove_all(
        &self,
        widget: &WidgetState,
    ) -> Result<Vec<WidgetSelectionCleanup>, WidgetSelectionError> {
        let removed: Vec<_> = {
            let mut owners = self.0.owners.borrow_mut();
            let (removed, kept) = std::mem::take(&mut *owners)
                .into_iter()
                .partition(|owner| owner.owned_by(widget));
            *owners = kept;
            removed
        };
        removed
            .iter()
            .map(|owner| Self::queue_release(&owner.display, &owner.window, owner.native_selection))
            .collect()
    }

    pub(super) async fn event_window(
        display: &crate::gdk_desktop::GdkNativeDisplay,
        window: &crate::gdk_window::GdkWindow,
    ) -> Result<crate::gdk_event::GdkEventWindow, WidgetSelectionError> {
        if window.is_destroyed() || window.get_display() != display.identity() {
            return Err(WidgetSelectionError::ForeignDisplay);
        }
        let screen = window
            .get_screen()
            .await
            .map_err(|error| WidgetSelectionError::Native(Box::new(error.into())))?;
        let screen = (0..display.get_n_screens())
            .filter_map(|index| display.get_screen(index))
            .find(|candidate| candidate.get_root_window().id() == screen.root)
            .ok_or(WidgetSelectionError::ForeignDisplay)?;
        let device_window = crate::gdk_device::GdkDeviceWindow::new(
            &display.identity(),
            u64::from(window.native_window().id()),
        )
        .map_err(|error| {
            WidgetSelectionError::Native(Box::new(WidgetNativeError::Native(
                crate::gdk_window::GdkWindowError::Device(error),
            )))
        })?;
        crate::gdk_event::GdkEventWindow::new(device_window, screen.identity(), None, None, 0)
            .map_err(WidgetSelectionError::Event)
    }

    fn queue_release(
        display: &crate::gdk_desktop::GdkNativeDisplay,
        window: &crate::gdk_window::GdkWindow,
        selection: crate::x11::X11Atom,
    ) -> Result<WidgetSelectionCleanup, WidgetSelectionError> {
        let future = display
            .worker()
            .submit(crate::x11_worker::X11Operation::Desktop(
                crate::x11::X11DesktopOperation::Native(
                    crate::x11::X11NativeDesktopOperation::SelectionOwnerSet {
                        selection,
                        window: None,
                        time: crate::gdk_desktop::GDK_CURRENT_TIME,
                    },
                ),
            ))
            .map_err(|error| WidgetSelectionError::Submission(Box::new(error)))?
            .detach();
        Ok(WidgetSelectionCleanup {
            display: display.clone(),
            window: window.clone(),
            future,
        })
    }
}

struct WidgetSelectionTargets {
    selection: crate::selection_data::SelectionTarget,
    list: crate::selection_data::SelectionTargetList,
}

#[derive(Default)]
pub(super) struct WidgetSelectionState {
    targets: RefCell<Vec<WidgetSelectionTargets>>,
    pub(super) contexts: RefCell<Vec<WidgetSelectionContext>>,
    retrieval: RefCell<Option<WidgetSelectionRetrieval>>,
    get: Signal<WidgetSelectionGet>,
    get_after: Signal<WidgetSelectionGet>,
    received: Signal<WidgetSelectionReceived>,
    received_after: Signal<WidgetSelectionReceived>,
}

/// All three phases observe one mutable payload with fixed selection/target identities; a handler
/// can copy or replace its owned data and no borrow spans handlers. Native ownership is separate.
pub struct WidgetSelectionGet {
    pub widget: WidgetState,
    pub info: u32,
    pub time: u32,
    data: RefCell<crate::selection_data::SelectionData>,
}

impl WidgetSelectionGet {
    pub fn data(
        &self,
    ) -> Result<crate::selection_data::SelectionData, crate::selection_data::SelectionDataError>
    {
        Ok(self.data.borrow().copy())
    }

    pub fn set_data(
        &self,
        data: crate::selection_data::SelectionData,
    ) -> Result<(), crate::selection_data::SelectionDataError> {
        replace_selection_payload(&self.data, data)
    }
}

// Handlers may replace the payload but not its selection or target.
fn replace_selection_payload(
    slot: &RefCell<crate::selection_data::SelectionData>,
    data: crate::selection_data::SelectionData,
) -> Result<(), crate::selection_data::SelectionDataError> {
    let mut current = slot.borrow_mut();
    if current.selection() != data.selection() || current.target() != data.target() {
        return Err(crate::selection_data::SelectionDataError::InvalidTarget);
    }
    *current = data;
    Ok(())
}

pub struct WidgetSelectionReceived {
    pub widget: WidgetState,
    pub data: crate::selection_data::SelectionData,
    pub time: u32,
}

impl WidgetState {
    pub fn selection_clear_event_default(&self, event: &WidgetEvent) -> bool {
        if let GdkEventPayload::Selection {
            selection: Some(selection),
            ..
        } = event.event.payload()
        {
            let contexts = self.inner.selection.contexts.borrow().clone();
            for context in &contexts {
                context.observe_clear(self, selection);
            }
        }
        true
    }

    // Selection of the native retrieval selection_convert started, while it is pending.
    pub(super) fn pending_retrieval_selection(
        &self,
    ) -> Option<crate::selection_data::SelectionTarget> {
        let retrieval = self.inner.selection.retrieval.borrow();
        retrieval
            .as_ref()
            .map(|retrieval| retrieval.selection.clone())
    }

    /// Abandons a pending retrieval without reporting it, releases every claim and removes the
    /// target lists, as gtk_selection_remove_all does.
    pub fn selection_remove_all(
        &self,
    ) -> Result<Vec<WidgetSelectionCleanup>, WidgetSelectionError> {
        let retired = self.inner.selection.retrieval.take();
        drop(retired);
        let contexts = self.inner.selection.contexts.borrow().clone();
        let mut cleanups = Vec::new();
        for context in &contexts {
            cleanups.extend(context.queue_remove_all(self)?);
        }
        self.inner.selection.targets.replace(Vec::new());
        Ok(cleanups)
    }

    fn register_selection_context(&self, context: &WidgetSelectionContext) {
        let mut contexts = self.inner.selection.contexts.borrow_mut();
        if !contexts.iter().any(|old| Rc::ptr_eq(&old.0, &context.0)) {
            contexts.push(context.clone());
        }
    }

    pub fn selection_add_target(
        &self,
        selection: &crate::selection_data::SelectionTarget,
        target: &crate::selection_data::SelectionTarget,
        info: u32,
    ) -> Result<(), WidgetSelectionError> {
        let entry = crate::selection_data::SelectionTargetEntry::new(
            target.name(),
            crate::selection_data::SelectionTargetFlags::default(),
            info,
        )
        .map_err(WidgetSelectionError::Data)?;
        self.update_selection_targets(selection, std::slice::from_ref(&entry), false)
    }

    pub fn selection_add_targets(
        &self,
        selection: &crate::selection_data::SelectionTarget,
        entries: &[crate::selection_data::SelectionTargetEntry],
    ) -> Result<(), WidgetSelectionError> {
        self.update_selection_targets(selection, entries, true)
    }

    // GTK_IS_WIDGET admits retained disposed objects for local target metadata.
    // Registration never revives native windows or claims selection ownership.
    fn update_selection_targets(
        &self,
        selection: &crate::selection_data::SelectionTarget,
        entries: &[crate::selection_data::SelectionTargetEntry],
        prepend: bool,
    ) -> Result<(), WidgetSelectionError> {
        let mut registrations = self.inner.selection.targets.borrow_mut();
        if let Some(registration) = registrations
            .iter_mut()
            .find(|registration| &registration.selection == selection)
        {
            if prepend {
                registration.list.add_table(entries);
            } else {
                registration.list.append_table(entries);
            }
            return Ok(());
        }
        let selection = crate::selection_data::SelectionTarget::new(selection.name())
            .map_err(WidgetSelectionError::Data)?;
        let list = crate::selection_data::SelectionTargetList::from_table(entries);
        registrations.insert(0, WidgetSelectionTargets { selection, list });
        Ok(())
    }

    pub fn selection_targets(
        &self,
        selection: &crate::selection_data::SelectionTarget,
    ) -> Vec<crate::selection_data::SelectionTargetEntry> {
        self.inner
            .selection
            .targets
            .borrow()
            .iter()
            .find(|registration| &registration.selection == selection)
            .map_or_else(Vec::new, |registration| registration.list.to_table())
    }

    pub fn selection_clear_targets(&self, selection: &crate::selection_data::SelectionTarget) {
        self.inner
            .selection
            .targets
            .borrow_mut()
            .retain(|registration| &registration.selection != selection);
    }

    // Native releases continue in the background; destruction has no caller to report to.
    pub(super) fn clear_selection_registrations(&self) {
        if self.inner.selection.contexts.borrow().is_empty()
            && self.inner.selection.targets.borrow().is_empty()
            && self.inner.selection.retrieval.borrow().is_none()
        {
            return;
        }
        drop(self.selection_remove_all());
    }

    pub fn request_selection(
        &self,
        selection: crate::selection_data::SelectionTarget,
        target: crate::selection_data::SelectionTarget,
        time: u32,
    ) -> Result<crate::selection_data::SelectionData, WidgetSelectionError> {
        self.ensure_live().map_err(WidgetSelectionError::Widget)?;
        let info = if target.name() == "SAVE_TARGETS" {
            None
        } else {
            self.inner
                .selection
                .targets
                .borrow()
                .iter()
                .find(|registration| registration.selection == selection)
                .and_then(|registration| registration.list.find(target.name()))
        }
        .ok_or(WidgetSelectionError::UnregisteredTarget)?;
        let data = crate::selection_data::SelectionData::new(selection, target);
        self.dispatch_selection_get(data, info, time)
    }

    // gtk_selection_invoke_handler: registered targets run selection-get, others get GTK's
    // default answers. ATOM and INTEGER payloads carry this display's native atom numbers.
    async fn selection_payload(
        &self,
        worker: &crate::x11_worker::X11Worker,
        selection: crate::selection_data::SelectionTarget,
        target: crate::selection_data::SelectionTarget,
        time: u32,
        owner_time: u32,
    ) -> Result<crate::selection_data::SelectionData, WidgetSelectionError> {
        match self.request_selection(selection.clone(), target.clone(), time) {
            Err(WidgetSelectionError::UnregisteredTarget) => {}
            result => return result,
        }
        let mut data = crate::selection_data::SelectionData::new(selection.clone(), target.clone());
        let words = match target.name() {
            SELECTION_TIMESTAMP => Some((SELECTION_INTEGER, vec![owner_time])),
            SELECTION_TARGETS => {
                let mut names = vec![
                    SELECTION_TIMESTAMP.to_owned(),
                    SELECTION_TARGETS.to_owned(),
                    SELECTION_MULTIPLE.to_owned(),
                ];
                names.extend(
                    self.selection_targets(&selection)
                        .into_iter()
                        .map(|entry| entry.target.name().to_owned()),
                );
                let mut atoms = Vec::with_capacity(names.len());
                for name in names {
                    atoms.push(selection_intern(worker, &name).await?.id());
                }
                Some((crate::selection_data::SELECTION_ATOM, atoms))
            }
            SELECTION_SAVE_TARGETS => Some((SELECTION_NULL, Vec::new())),
            _ => None,
        };
        if let Some((data_type, words)) = words {
            let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
            let data_type = crate::selection_data::SelectionTarget::new(data_type)
                .map_err(WidgetSelectionError::Data)?;
            data.set(
                data_type,
                crate::selection_data::SelectionFormat::Bits32,
                &bytes,
            );
        }
        Ok(data)
    }

    fn arm_retrieval_timeout(&self) {
        let timer = self
            .timer_event_runtime()
            .ok()
            .flatten()
            .and_then(|runtime| runtime.timing_service())
            .and_then(|timing| timing.upgrade())
            .and_then(|timing| {
                let owner = self.downgrade();
                timing
                    .timeout(SELECTION_RETRIEVAL_TIMEOUT_MS, move || {
                        if let Some(widget) = owner.upgrade() {
                            widget.finish_retrieval(None);
                        }
                    })
                    .ok()
            });
        if let Some(retrieval) = self.inner.selection.retrieval.borrow_mut().as_mut() {
            retrieval.timer = timer;
        }
    }

    // Ends the retrieval and emits selection-received; None reports GTK's failed length -1.
    fn finish_retrieval(&self, payload: Option<WidgetSelectionPayload>) {
        let Some(retrieval) = self.inner.selection.retrieval.take() else {
            return;
        };
        let mut data = crate::selection_data::SelectionData::new(
            retrieval.selection.clone(),
            retrieval.target.clone(),
        );
        let time = match payload {
            Some(payload) => {
                data.set(payload.data_type, payload.format, &payload.bytes);
                payload.time
            }
            None => crate::gdk_desktop::GDK_CURRENT_TIME,
        };
        drop(retrieval);
        let _ = self.dispatch_selection_received(data, time);
    }

    // Reads and deletes the window's selection property, as gdk_selection_property_get does.
    async fn take_selection_property(
        &self,
        display: &crate::gdk_desktop::GdkNativeDisplay,
        property: crate::x11::X11Atom,
        time: u32,
    ) -> Option<(WidgetSelectionPayload, crate::x11::X11Atom)> {
        let window = self
            .inner
            .selection
            .retrieval
            .borrow()
            .as_ref()?
            .window
            .clone();
        let reply = display
            .selection_property_get(window.native_window())
            .await
            .ok()?;
        let worker = display.worker();
        let peer = selection_peer(&worker, window.native_window().id())
            .await
            .ok()?;
        let _ = display.property_delete(peer, property).await;
        let native_type = reply.property_type?;
        let payload = WidgetSelectionPayload {
            data_type: selection_atom_name(&worker, native_type.id()).await.ok()?,
            format: selection_format(reply.format)?,
            bytes: reply
                .data
                .map(|data| data.encoded().to_vec())
                .unwrap_or_default(),
            time,
        };
        Some((payload, native_type))
    }

    pub(super) async fn receive_selection_notify(
        &self,
        display: &crate::gdk_desktop::GdkNativeDisplay,
        reply: crate::x11::X11SelectionNotifyEvent,
        property: crate::x11::X11Atom,
        incr: crate::x11::X11Atom,
    ) {
        if self.inner.selection.retrieval.borrow().is_none() {
            return;
        }
        if reply.property.is_none() {
            return self.finish_retrieval(None);
        }
        let Some((payload, native_type)) = self
            .take_selection_property(display, property, reply.time_ms)
            .await
        else {
            return self.finish_retrieval(None);
        };
        if native_type != incr {
            return self.finish_retrieval(Some(payload));
        }
        if let Some(retrieval) = self.inner.selection.retrieval.borrow_mut().as_mut() {
            retrieval.incr = Some(WidgetSelectionPayload {
                bytes: Vec::new(),
                ..payload
            });
        }
        self.arm_retrieval_timeout();
    }

    // One INCR chunk; the empty chunk completes the transfer with the last chunk's type.
    async fn receive_selection_chunk(
        &self,
        display: &crate::gdk_desktop::GdkNativeDisplay,
        property: crate::x11::X11Atom,
    ) {
        let time = crate::gdk_desktop::GDK_CURRENT_TIME;
        let Some((chunk, _)) = self.take_selection_property(display, property, time).await else {
            return self.finish_retrieval(None);
        };
        let finished = {
            let mut retrieval = self.inner.selection.retrieval.borrow_mut();
            let Some(incr) = retrieval
                .as_mut()
                .and_then(|retrieval| retrieval.incr.as_mut())
            else {
                return;
            };
            if chunk.bytes.is_empty() {
                Some(WidgetSelectionPayload {
                    bytes: std::mem::take(&mut incr.bytes),
                    ..incr.clone()
                })
            } else {
                incr.data_type = chunk.data_type;
                incr.format = chunk.format;
                incr.bytes.extend_from_slice(&chunk.bytes);
                None
            }
        };
        match finished {
            Some(payload) => self.finish_retrieval(Some(payload)),
            None => self.arm_retrieval_timeout(),
        }
    }

    /// Runs selection-get and returns the payload as the handlers left it.
    pub fn dispatch_selection_get(
        &self,
        data: crate::selection_data::SelectionData,
        info: u32,
        time: u32,
    ) -> Result<crate::selection_data::SelectionData, WidgetSelectionError> {
        self.ensure_live().map_err(WidgetSelectionError::Widget)?;
        let request = WidgetSelectionGet {
            widget: self.clone(),
            data: RefCell::new(data),
            info,
            time,
        };
        let signals = &self.inner.selection;
        emit_notification(&signals.get, &signals.get_after, &request, || {
            self.inner.class.selection_get(&request)
        });
        Ok(request.data.into_inner())
    }

    pub fn dispatch_selection_received(
        &self,
        data: crate::selection_data::SelectionData,
        time: u32,
    ) -> Result<(), WidgetSelectionError> {
        self.ensure_live().map_err(WidgetSelectionError::Widget)?;
        let event = WidgetSelectionReceived {
            widget: self.clone(),
            data,
            time,
        };
        let signals = &self.inner.selection;
        emit_notification(&signals.received, &signals.received_after, &event, || {
            self.inner.class.selection_received(&event)
        });
        Ok(())
    }

    pub fn connect_selection_get(
        &self,
        after: bool,
        callback: impl Fn(&WidgetSelectionGet) + 'static,
    ) -> Result<HandlerId, WidgetSelectionError> {
        self.ensure_live().map_err(WidgetSelectionError::Widget)?;
        let state = &self.inner.selection;
        let signal = if after { &state.get_after } else { &state.get };
        Ok(signal.connect(callback))
    }

    pub fn disconnect_selection_get(&self, handler: HandlerId) -> bool {
        self.inner.selection.get.disconnect(handler)
            || self.inner.selection.get_after.disconnect(handler)
    }

    pub fn connect_selection_received(
        &self,
        after: bool,
        callback: impl Fn(&WidgetSelectionReceived) + 'static,
    ) -> Result<HandlerId, WidgetSelectionError> {
        self.ensure_live().map_err(WidgetSelectionError::Widget)?;
        let state = &self.inner.selection;
        let signal = if after {
            &state.received_after
        } else {
            &state.received
        };
        Ok(signal.connect(callback))
    }

    pub fn disconnect_selection_received(&self, handler: HandlerId) -> bool {
        self.inner.selection.received.disconnect(handler)
            || self.inner.selection.received_after.disconnect(handler)
    }
}

#[derive(Debug)]
pub enum WidgetDragError {
    Widget(WidgetError),
    Controller(crate::event_controller::ControllerError),
    Targets(crate::selection_data::SelectionDataError),
    Native(WidgetNativeError),
    Drag(crate::gdk_drag::GdkDragError),
    Image(crate::image::ImageError),
    MissingSource,
    MissingDestination,
    InvalidPolicy,
    InvalidOffer,
    StaleRequest,
    StaleNativeBegin,
    SourceBinding(crate::gdk_drag::GdkDragError),
    AlreadyStarted,
    GrabFailed,
    IconWidget(crate::window::OffscreenWindowError),
}

impl std::fmt::Display for WidgetDragError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "widget drag: {self:?}")
    }
}

impl std::error::Error for WidgetDragError {}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WidgetDragDefaults(u8);

impl WidgetDragDefaults {
    pub const MOTION: Self = Self(WIDGET_DRAG_DEFAULT_MOTION);
    pub const HIGHLIGHT: Self = Self(WIDGET_DRAG_DEFAULT_HIGHLIGHT);
    pub const DROP: Self = Self(WIDGET_DRAG_DEFAULT_DROP);
    pub const ALL: Self =
        Self(WIDGET_DRAG_DEFAULT_MOTION | WIDGET_DRAG_DEFAULT_HIGHLIGHT | WIDGET_DRAG_DEFAULT_DROP);

    pub fn new(bits: u8) -> Result<Self, WidgetDragError> {
        if bits & !Self::ALL.0 != 0 {
            return Err(WidgetDragError::InvalidPolicy);
        }
        Ok(Self(bits))
    }

    pub const fn bits(self) -> u8 {
        self.0
    }

    pub const fn contains(self, value: Self) -> bool {
        self.0 & value.0 == value.0
    }
}

// The epoch identifies one source configuration; requests made under an older one are stale.
#[derive(Clone)]
struct WidgetDragSource {
    epoch: OwnerId,
    buttons: u32,
    targets: Option<crate::selection_data::SharedTargetList>,
    actions: crate::gdk_drag::GdkDragActions,
    icon: Option<crate::image::Image>,
}

/// Toolkit-owned icon state is shared by every wrapper of one native context.
/// A source definition is copied only if drag-begin has not installed an override.
#[derive(Default)]
pub(crate) struct WidgetDragIconState {
    image: RefCell<Option<crate::image::Image>>,
    hotspot: Cell<(i16, i16)>,
    presented: RefCell<Option<WidgetDragIconPresentation>>,
    widget: RefCell<Option<WidgetDragIconWidget>>,
}

struct WidgetDragIconPresentation {
    snapshot: Rc<crate::image::ImageSnapshot>,
    scale: crate::scaling::ScaleFactor,
    hotspot: (i16, i16),
}

impl WidgetDragIconState {
    pub(crate) fn has_image(&self) -> bool {
        self.image.borrow().is_some()
    }
}

/// A drag icon widget inside its offscreen icon window; dropping it removes the widget from
/// that window, as gtk_drag_remove_icon does.
struct WidgetDragIconWidget {
    window: Rc<crate::window::OffscreenWindow>,
    damage: HandlerId,
}

impl Drop for WidgetDragIconWidget {
    fn drop(&mut self) {
        self.window.disconnect_damage(self.damage);
        let _ = self.window.set_child(None);
        self.window.unrealize();
    }
}

// GTK resolves drag icons with the icon theme of the source; without an explicit provider the
// source widget's window environment supplies it.
fn source_icon_provider(
    source: Option<&WidgetState>,
) -> Option<Rc<dyn crate::image::ImageIconProvider>> {
    let window = source?.containing_window().ok()??;
    Some(Rc::new(window.environment().icon_theme()))
}

fn context_icon_provider(
    context: &crate::gdk_drag::GdkDragContext,
    provider: Option<Rc<dyn crate::image::ImageIconProvider>>,
) -> Option<Rc<dyn crate::image::ImageIconProvider>> {
    provider.or_else(|| {
        let source = context
            .widget_source()
            .or_else(|| drag_get_source_widget(context).map(|body| body.widget_state()));
        source_icon_provider(source.as_ref())
    })
}

fn drag_icon_image(
    provider: Option<Rc<dyn crate::image::ImageIconProvider>>,
    factories: Option<&crate::icon_set::IconFactories>,
) -> Result<crate::image::Image, WidgetDragError> {
    let image = crate::image::Image::new();
    image
        .set_icon_provider(provider)
        .map_err(WidgetDragError::Image)?;
    if let Some(factories) = factories {
        image
            .set_icon_factories(factories)
            .map_err(WidgetDragError::Image)?;
    }
    Ok(image)
}

// Every icon setter replaces an icon widget installed earlier.
async fn set_context_icon(
    context: &crate::gdk_drag::GdkDragContext,
    image: &crate::image::Image,
    hotspot: (i16, i16),
) -> Result<(), WidgetDragError> {
    let retired = context.widget_icon().widget.borrow_mut().take();
    drop(retired);
    let context = WidgetDragContext::from_native(context.clone());
    context.set_icon(image, hotspot)?;
    context.refresh_icon().await
}

/// gtk_drag_set_icon_widget: a non-toplevel widget shown in an offscreen icon window, rendered
/// as the icon at the hotspot before every move until replaced; the widget is not destroyed.
pub async fn drag_set_icon_widget(
    context: &crate::gdk_drag::GdkDragContext,
    widget: &OwnedWidget,
    hotspot: (i16, i16),
) -> Result<(), WidgetDragError> {
    let state = widget.widget_state();
    if state.is_toplevel() {
        return Err(WidgetDragError::InvalidPolicy);
    }
    let window =
        Rc::new(crate::window::OffscreenWindow::new().map_err(WidgetDragError::IconWidget)?);
    window
        .set_child(Some(widget))
        .map_err(WidgetDragError::IconWidget)?;
    state.show().map_err(WidgetDragError::Widget)?;
    window
        .render_at_scale(context.presentation_scale())
        .map_err(WidgetDragError::IconWidget)?;
    let pixels = window
        .get_pixbuf()
        .map_err(WidgetDragError::IconWidget)?
        .ok_or(WidgetDragError::InvalidPolicy)?;
    let logical = window
        .logical_dimensions()
        .ok_or(WidgetDragError::InvalidPolicy)?;
    let image = crate::image::Image::new_from_scaled_pixels(pixels, logical)
        .map_err(WidgetDragError::Image)?;
    set_context_icon(context, &image, hotspot).await?;
    let source = context.downgrade();
    let rendered = Rc::downgrade(&window);
    let damage = window.connect_damage(move |_| {
        let (Some(native), Some(window)) = (source.upgrade(), rendered.upgrade()) else {
            return;
        };
        let Ok(Some(pixels)) = window.get_pixbuf() else {
            return;
        };
        let current = native.widget_icon().image.borrow().clone();
        if current
            .and_then(|image| image.get_pixbuf())
            .is_some_and(|shown| {
                shown.dimensions() == pixels.dimensions()
                    && shown.surface().pixels() == pixels.surface().pixels()
            })
        {
            return;
        }
        let context = WidgetDragContext::from_native(native.clone());
        let hotspot = native.widget_icon().hotspot.get();
        let Some(logical) = window.logical_dimensions() else {
            return;
        };
        let Ok(image) = crate::image::Image::new_from_scaled_pixels(pixels, logical) else {
            return;
        };
        if context.set_icon(&image, hotspot).is_err() {
            return;
        }
        let runtime = native
            .widget_source()
            .and_then(|source| source.current_event_runtime().ok().flatten());
        if let Some(runtime) = runtime {
            runtime.context().spawn_local(async move {
                let _ = context.refresh_icon().await;
            });
        }
    });
    let retired = context
        .widget_icon()
        .widget
        .replace(Some(WidgetDragIconWidget { window, damage }));
    drop(retired);
    Ok(())
}

// Called before the drag icon moves: the icon widget's window renders its current appearance.
pub(crate) fn render_drag_icon_widget(
    context: &crate::gdk_drag::GdkDragContext,
) -> Result<(), WidgetDragError> {
    let window = context
        .widget_icon()
        .widget
        .borrow()
        .as_ref()
        .map(|icon| icon.window.clone());
    if let Some(window) = window {
        window
            .render_at_scale(context.presentation_scale())
            .map_err(WidgetDragError::IconWidget)?;
    }
    Ok(())
}

pub async fn drag_set_icon_pixbuf(
    context: &crate::gdk_drag::GdkDragContext,
    pixels: std::sync::Arc<crate::image::ImagePixels>,
    hotspot: (i16, i16),
) -> Result<(), WidgetDragError> {
    set_context_icon(
        context,
        &crate::image::Image::new_from_pixels(pixels),
        hotspot,
    )
    .await
}

/// A missing provider uses the source widget's icon theme; an unknown name shows image-missing.
pub async fn drag_set_icon_name(
    context: &crate::gdk_drag::GdkDragContext,
    name: &str,
    provider: Option<Rc<dyn crate::image::ImageIconProvider>>,
    hotspot: (i16, i16),
) -> Result<(), WidgetDragError> {
    let image = drag_icon_image(context_icon_provider(context, provider), None)?;
    image
        .set_from_icon_name(Some(name), crate::icon_set::IconSize::DRAG_AND_DROP)
        .map_err(WidgetDragError::Image)?;
    set_context_icon(context, &image, hotspot).await
}

pub async fn drag_set_icon_gicon(
    context: &crate::gdk_drag::GdkDragContext,
    icon: std::sync::Arc<crate::image::ImageGicon>,
    provider: Option<Rc<dyn crate::image::ImageIconProvider>>,
    hotspot: (i16, i16),
) -> Result<(), WidgetDragError> {
    let image = drag_icon_image(context_icon_provider(context, provider), None)?;
    image
        .set_from_gicon(Some(icon), crate::icon_set::IconSize::DRAG_AND_DROP)
        .map_err(WidgetDragError::Image)?;
    set_context_icon(context, &image, hotspot).await
}

pub async fn drag_set_icon_stock(
    context: &crate::gdk_drag::GdkDragContext,
    stock: &str,
    factories: &crate::icon_set::IconFactories,
    provider: Option<Rc<dyn crate::image::ImageIconProvider>>,
    hotspot: (i16, i16),
) -> Result<(), WidgetDragError> {
    let image = drag_icon_image(context_icon_provider(context, provider), Some(factories))?;
    image
        .set_from_stock(Some(stock), crate::icon_set::IconSize::DRAG_AND_DROP)
        .map_err(WidgetDragError::Image)?;
    set_context_icon(context, &image, hotspot).await
}

pub async fn drag_set_icon_default(
    context: &crate::gdk_drag::GdkDragContext,
    provider: Option<Rc<dyn crate::image::ImageIconProvider>>,
) -> Result<(), WidgetDragError> {
    drag_set_icon_name(
        context,
        WIDGET_DRAG_DEFAULT_ICON,
        provider,
        WIDGET_DRAG_ICON_HOTSPOT,
    )
    .await
}

/// gtk_drag_set_icon_surface: the surface pixels become the icon and its negated device offset
/// (in surface pixels) the hotspot.
pub async fn drag_set_icon_surface(
    context: &crate::gdk_drag::GdkDragContext,
    surface: &crate::surface::CpuSurface,
    device_offset: (f64, f64),
) -> Result<(), WidgetDragError> {
    let hotspot = |offset: f64| {
        let value = (-offset).round();
        if value.is_finite() && value >= f64::from(i16::MIN) && value <= f64::from(i16::MAX) {
            Ok(value as i16)
        } else {
            Err(WidgetDragError::InvalidPolicy)
        }
    };
    let hotspot = (hotspot(device_offset.0)?, hotspot(device_offset.1)?);
    let pixels = crate::image::ImagePixels::new(surface.clone(), crate::color::RgbProfile::Srgb);
    let image = crate::image::Image::new_from_pixels(std::sync::Arc::new(pixels));
    set_context_icon(context, &image, hotspot).await
}

// The default drag icon, resolved with the source widget's icon theme.
fn default_drag_icon(source: &WidgetState) -> Result<crate::image::Image, WidgetDragError> {
    let image = drag_icon_image(source_icon_provider(Some(source)), None)?;
    image
        .set_from_icon_name(
            Some(WIDGET_DRAG_DEFAULT_ICON),
            crate::icon_set::IconSize::DRAG_AND_DROP,
        )
        .map_err(WidgetDragError::Image)?;
    Ok(image)
}

#[derive(Clone)]
struct WidgetDragDestination {
    targets: Option<crate::selection_data::SharedTargetList>,
    actions: crate::gdk_drag::GdkDragActions,
    defaults: WidgetDragDefaults,
    track_motion: bool,
    have_drag: bool,
    proxy: Option<WidgetDragProxy>,
}

/// gtk_drag_dest_set_proxy's forwarding target: a fixed window and protocol, or None to find
/// the client window under the pointer.
#[derive(Clone, Copy)]
struct WidgetDragProxy {
    window: Option<crate::x11::X11PeerWindow>,
    protocol: crate::gdk_drag::GdkDragProtocol,
}

#[derive(Default)]
pub(super) struct WidgetDragState {
    source: RefCell<Option<WidgetDragSource>>,
    destination: RefCell<Option<WidgetDragDestination>>,
    controller: RefCell<Option<crate::event_controller::EventController>>,
    requested: Signal<WidgetDragRequest>,
    begin: Signal<WidgetDragSourceEvent>,
    begin_after: Signal<WidgetDragSourceEvent>,
    end: Signal<WidgetDragSourceEvent>,
    end_after: Signal<WidgetDragSourceEvent>,
    data_delete: Signal<WidgetDragSourceEvent>,
    data_delete_after: Signal<WidgetDragSourceEvent>,
    data_get: Signal<WidgetDragDataRequest>,
    data_get_after: Signal<WidgetDragDataRequest>,
    failure: Signal<WidgetDragFailure, bool>,
    failure_after: Signal<WidgetDragFailure, bool>,
    motion: Signal<WidgetDragMotion>,
    motion_decision: Signal<WidgetDragDestinationEvent, bool>,
    motion_decision_after: Signal<WidgetDragDestinationEvent, bool>,
    drop_decision: Signal<WidgetDragDestinationEvent, bool>,
    drop_decision_after: Signal<WidgetDragDestinationEvent, bool>,
    leave: Signal<WidgetDragContext>,
    leave_notification: Signal<WidgetDragLeave>,
    leave_notification_after: Signal<WidgetDragLeave>,
    data_received: Signal<WidgetDragDataReceived>,
    data_received_after: Signal<WidgetDragDataReceived>,
    last_motion: RefCell<Option<WeakWidgetDragContext>>,
    // The drag this source site began itself; as GTK's source info it lives until drag-end.
    site_drag: RefCell<Option<WidgetDragContext>>,
    dest_hooks: RefCell<Option<WidgetDragDestHooks>>,
    drop_tracker: RefCell<Option<Rc<WidgetDropTracker>>>,
}

// The realize and hierarchy-changed handlers of a destination site, as gtk_drag_dest_set
// connects them to keep the toplevel registered for XDND.
struct WidgetDragDestHooks {
    realize: HandlerId,
    hierarchy: HandlerId,
}

struct WidgetDragPress {
    button: u32,
    point: crate::gdk_event::GdkEventPoint,
    epoch: OwnerId,
    device: Option<crate::gdk_device::WeakGdkDevice>,
}

// Records a qualifying press, then publishes a drag request once motion passes the threshold.
struct WidgetDragController {
    owner: WeakWidgetState,
    press: RefCell<Option<WidgetDragPress>>,
}

impl crate::event_controller::EventControllerClass for WidgetDragController {
    fn handle_event(
        &self,
        _controller: &crate::event_controller::EventController,
        event: &GdkEvent,
    ) -> Result<bool, crate::event_controller::ControllerError> {
        use crate::event_controller::ControllerError;
        let Some(widget) = self.owner.upgrade().filter(|widget| !widget.is_destroyed()) else {
            return Ok(false);
        };
        let source = widget.inner.drag.source.borrow().clone();
        let Some(source) = source.filter(|_| widget.is_sensitive() && widget.is_visible()) else {
            self.press.take();
            return Ok(false);
        };
        let button_mask = |button: u32| crate::gdk_event::GDK_BUTTON1_MASK << (button - 1);
        match event.get_event_type() {
            GdkEventType::ButtonPress => {
                let (Some(button), Some(point)) = (event.get_button(), event.get_coords()) else {
                    return Ok(false);
                };
                if button == 0
                    || button > WIDGET_DRAG_MAX_BUTTON
                    || source.buttons & button_mask(button) == 0
                    || !point.x.is_finite()
                    || !point.y.is_finite()
                {
                    self.press.take();
                    return Ok(false);
                }
                self.press.replace(Some(WidgetDragPress {
                    button,
                    point,
                    epoch: source.epoch,
                    device: event.get_device().map(|device| device.downgrade()),
                }));
            }
            GdkEventType::ButtonRelease | GdkEventType::GrabBroken => {
                self.press.take();
            }
            GdkEventType::MotionNotify => {
                let Some(point) = event.get_coords() else {
                    return Ok(false);
                };
                let press = self.press.borrow().as_ref().map(|press| {
                    (
                        press.button,
                        press.point,
                        press.epoch,
                        press.device.as_ref().and_then(|device| device.upgrade()),
                    )
                });
                let Some((button, start, epoch, device)) = press else {
                    return Ok(false);
                };
                if source.epoch != epoch
                    || device != event.get_device()
                    || event.get_state().unwrap_or(0) & button_mask(button) == 0
                    || !point.x.is_finite()
                    || !point.y.is_finite()
                {
                    self.press.take();
                    return Ok(false);
                }
                let in_range =
                    |value: f64| value >= f64::from(i32::MIN) && value <= f64::from(i32::MAX);
                if ![start.x, start.y, point.x, point.y]
                    .into_iter()
                    .all(in_range)
                {
                    return Err(ControllerError::InvalidEvent);
                }
                if widget.drag_check_threshold(
                    start.x as i32,
                    start.y as i32,
                    point.x as i32,
                    point.y as i32,
                )? {
                    self.press.take();
                    let request = widget
                        .drag_request(event, button, start)
                        .map_err(|_| ControllerError::StaleOperation)?;
                    widget.inner.drag.requested.emit(&request);
                    widget.spawn_drag_begin(&request);
                    return Ok(true);
                }
            }
            _ => {}
        }
        Ok(false)
    }

    fn reset(
        &self,
        _controller: &crate::event_controller::EventController,
    ) -> Result<(), crate::event_controller::ControllerError> {
        self.press.take();
        Ok(())
    }
}

struct WidgetDragRequestInner {
    source: WeakWidgetState,
    epoch: OwnerId,
    targets: Vec<crate::selection_data::SelectionTargetEntry>,
    actions: crate::gdk_drag::GdkDragActions,
    event: GdkEvent,
    button: u32,
    start: crate::gdk_event::GdkEventPoint,
    started: Cell<bool>,
    admission: Option<Rc<dyn Fn() -> bool>>,
    origin: Option<(i32, i32)>,
    site_icon: bool,
}

#[derive(Clone)]
pub struct WidgetDragRequest(Rc<WidgetDragRequestInner>);

impl WidgetDragRequest {
    // Custom requests ask their owner; ordinary ones require the same source configuration.
    fn policy_current(&self, source: &WidgetState) -> Result<(), WidgetDragError> {
        let current = match &self.0.admission {
            Some(admission) => admission(),
            None => {
                source
                    .inner
                    .drag
                    .source
                    .borrow()
                    .as_ref()
                    .ok_or(WidgetDragError::MissingSource)?
                    .epoch
                    == self.0.epoch
            }
        };
        if current {
            Ok(())
        } else {
            Err(WidgetDragError::StaleRequest)
        }
    }

    pub fn targets(&self) -> &[crate::selection_data::SelectionTargetEntry] {
        &self.0.targets
    }

    pub fn actions(&self) -> crate::gdk_drag::GdkDragActions {
        self.0.actions
    }

    pub fn button(&self) -> u32 {
        self.0.button
    }

    pub fn start(&self) -> crate::gdk_event::GdkEventPoint {
        self.0.start
    }

    pub fn event(&self) -> &GdkEvent {
        &self.0.event
    }

    pub async fn begin(
        &self,
        offers: Vec<crate::gdk_drag::GdkDragOffer>,
        icon: Option<&crate::gdk_window::GdkWindow>,
    ) -> Result<WidgetDragContext, WidgetDragError> {
        self.begin_source(Some(offers), icon).await
    }

    pub async fn begin_with_callbacks(
        &self,
        icon: Option<&crate::gdk_window::GdkWindow>,
    ) -> Result<WidgetDragContext, WidgetDragError> {
        self.begin_source(None, icon).await
    }

    // Without explicit offers the targets are served lazily through drag-data-get. As in GTK the
    // grab precedes drag-begin; a refused grab ends the drag before any source signal.
    async fn begin_source(
        &self,
        offers: Option<Vec<crate::gdk_drag::GdkDragOffer>>,
        icon: Option<&crate::gdk_window::GdkWindow>,
    ) -> Result<WidgetDragContext, WidgetDragError> {
        let source = self
            .0
            .source
            .upgrade()
            .ok_or(WidgetDragError::StaleRequest)?;
        source.ensure_live().map_err(WidgetDragError::Widget)?;
        let body = source
            .capture_owning_body()
            .map_err(WidgetDragError::Widget)?;
        self.policy_current(&source)?;
        if offers.as_ref().is_some_and(|offers| {
            offers.is_empty()
                || offers.iter().any(|offer| {
                    !self
                        .0
                        .targets
                        .iter()
                        .any(|target| target.target.name() == offer.target.as_str())
                })
        }) {
            return Err(WidgetDragError::InvalidOffer);
        }
        if self.0.started.replace(true) {
            return Err(WidgetDragError::AlreadyStarted);
        }
        let window = source
            .native_or_parent_window()
            .map_err(WidgetDragError::Native)?
            .ok_or(WidgetDragError::Native(WidgetNativeError::MissingWindow))?;
        // A drag begun after the event's dispatch (an awaited begin) still grabs through the
        // runtime its window was realized with, as GTK's synchronous gtk_drag_begin does.
        let runtime = source.timer_event_runtime().ok().flatten();
        let device = match self.0.event.get_device() {
            Some(device) => device,
            None => default_drag_pointer(&window)?,
        };
        let time = match self.0.event.get_time() {
            crate::gdk_desktop::GDK_CURRENT_TIME => runtime
                .as_ref()
                .map_or(crate::gdk_desktop::GDK_CURRENT_TIME, |runtime| {
                    runtime.get_current_event_time()
                }),
            time => time,
        };
        // GTK resets the source's controllers as the drag begins.
        source.reset_controllers();
        let start = self.start_point(&source, &window, &device).await?;
        let native = match offers {
            Some(offers) => {
                crate::gdk_drag::GdkDragContext::begin(
                    &window,
                    &device,
                    offers,
                    self.0.actions,
                    icon,
                    time,
                )
                .await
            }
            None => {
                let mut atoms = crate::gdk_values::GdkAtomTable::new();
                let mut targets: Vec<crate::gdk_values::GdkAtom> = Vec::new();
                for entry in &self.0.targets {
                    if !targets
                        .iter()
                        .any(|target| target.as_str() == entry.target.name())
                    {
                        targets.push(
                            atoms
                                .intern(entry.target.name(), false)
                                .map_err(|_| WidgetDragError::InvalidOffer)?,
                        );
                    }
                }
                crate::gdk_drag::GdkDragContext::begin_deferred(
                    &window,
                    &device,
                    targets,
                    self.selection_provider(&source),
                    self.0.actions,
                    icon,
                    time,
                )
                .await
            }
        }
        .map_err(WidgetDragError::Drag)?;
        native.set_start_point(start.0, start.1, time);
        let managed = match &runtime {
            Some(runtime) => self.manage(&native, &window, runtime).await,
            None => Ok(false),
        };
        let managed = match managed {
            Ok(managed) if self.policy_current(&source).is_ok() => managed,
            failed => {
                let _ = native
                    .abort(crate::gdk_drag::GdkDragCancelReason::Error, time)
                    .await;
                return Err(failed.err().unwrap_or(WidgetDragError::StaleNativeBegin));
            }
        };
        if let Err(error) = source.bind_drag_source_lifecycle(&native, body) {
            let _ = native
                .abort(crate::gdk_drag::GdkDragCancelReason::Error, time)
                .await;
            return Err(WidgetDragError::SourceBinding(error));
        }
        let context = WidgetDragContext {
            native,
            source: Some(source.downgrade()),
        };
        source.dispatch_drag_source(WidgetDragSourceKind::Begin, &context);
        let icon_state = context.native.widget_icon();
        if icon_state.image.borrow().is_none()
            && context.native.phase() == crate::gdk_drag::GdkDragPhase::Dragging
        {
            let site = self
                .0
                .site_icon
                .then(|| {
                    source
                        .inner
                        .drag
                        .source
                        .borrow()
                        .as_ref()
                        .and_then(|site| site.icon.clone())
                })
                .flatten();
            let image = match site {
                Some(image) => {
                    if image.icon_provider().is_none() {
                        image
                            .set_icon_provider(source_icon_provider(Some(&source)))
                            .map_err(WidgetDragError::Image)?;
                    }
                    image
                }
                None => default_drag_icon(&source)?,
            };
            context.set_icon(&image, WIDGET_DRAG_ICON_HOTSPOT)?;
        }
        if icon_state.image.borrow().is_some() {
            // Presentation failure leaves the created drag live; callers may retry refresh_icon.
            let _ = context.refresh_icon().await;
        }
        if managed {
            let state = self.0.event.get_state().unwrap_or(0);
            context
                .native
                .queue_managed_motion(start.0, start.1, state, time);
        }
        Ok(context)
    }

    // Binds the source window to the widget's runtime and grabs through GDK's managed drag.
    async fn manage(
        &self,
        native: &crate::gdk_drag::GdkDragContext,
        window: &crate::gdk_window::GdkWindow,
        runtime: &crate::context::EventRuntime,
    ) -> Result<bool, WidgetDragError> {
        let display = window
            .native_display()
            .native_desktop()
            .ok_or(WidgetDragError::Native(WidgetNativeError::MissingWindow))?;
        native
            .bind_event_runtime(&display, runtime)
            .await
            .map_err(WidgetDragError::Drag)?;
        if native
            .manage_dnd(window, self.0.actions)
            .await
            .map_err(WidgetDragError::Drag)?
        {
            Ok(true)
        } else {
            Err(WidgetDragError::GrabFailed)
        }
    }

    // Root start in physical pixels: explicit widget coordinates through the toplevel window,
    // else a motion event's root position, else the pointer's current position.
    async fn start_point(
        &self,
        source: &WidgetState,
        window: &crate::gdk_window::GdkWindow,
        device: &crate::gdk_device::GdkDevice,
    ) -> Result<(i32, i32), WidgetDragError> {
        if let Some((x, y)) = self.0.origin {
            let toplevel = source.get_toplevel().map_err(WidgetDragError::Widget)?;
            let (x, y) = source
                .translate_coordinates(&toplevel, x, y)
                .map_err(WidgetDragError::Widget)?
                .ok_or(WidgetDragError::InvalidPolicy)?;
            let top_window = toplevel
                .get_window()
                .ok_or(WidgetDragError::Native(WidgetNativeError::MissingWindow))?;
            let point = top_window
                .get_root_coords(f64::from(x), f64::from(y))
                .await
                .map_err(|error| WidgetDragError::Native(WidgetNativeError::Native(error)))?;
            return Ok((i32::from(point.native_x), i32::from(point.native_y)));
        }
        let root = self
            .0
            .event
            .get_root_coords()
            .filter(|_| self.0.event.get_event_type() == GdkEventType::MotionNotify)
            .filter(|root| root.x.is_finite() && root.y.is_finite());
        if let Some(root) = root {
            return Ok((root.x as i32, root.y as i32));
        }
        device.query_drag_position(window).await.map_err(|error| {
            WidgetDragError::Drag(crate::gdk_drag::GdkDragError::DeviceQuery(error))
        })
    }

    fn selection_provider(
        &self,
        source: &WidgetState,
    ) -> Rc<
        dyn Fn(
            &crate::gdk_drag::GdkDragContext,
            &crate::gdk_drag::GdkDragSelectionRequest,
        )
            -> Result<Option<crate::gdk_drag::GdkDragPayload>, crate::gdk_drag::GdkDragError>,
    > {
        let owner = source.downgrade();
        let entries = self.0.targets.clone();
        Rc::new(move |native, request| {
            let owner = owner
                .upgrade()
                .ok_or(crate::gdk_drag::GdkDragError::InvalidState)?;
            let context = WidgetDragContext {
                native: native.clone(),
                source: Some(owner.downgrade()),
            };
            match request {
                crate::gdk_drag::GdkDragSelectionRequest::Data { target, time } => {
                    let entry = entries
                        .iter()
                        .find(|entry| entry.target.name() == target.as_str())
                        .ok_or(crate::gdk_drag::GdkDragError::InvalidOffer)?;
                    owner.dispatch_drag_data(&context, entry, *time)
                }
                crate::gdk_drag::GdkDragSelectionRequest::Delete { .. } => {
                    owner.dispatch_drag_source(WidgetDragSourceKind::DataDelete, &context);
                    Ok(None)
                }
            }
        })
    }
}

#[derive(Clone)]
pub struct WidgetDragContext {
    native: crate::gdk_drag::GdkDragContext,
    source: Option<WeakWidgetState>,
}

/// Observes an exact drag without keeping its protocol or source body alive.
/// Callers retain an owning WidgetDragContext while an interaction is active.
#[derive(Clone)]
pub struct WeakWidgetDragContext {
    native: crate::gdk_drag::WeakGdkDragContext,
    source: Option<WeakWidgetState>,
}

/// The local source registered for this drag (GTK's per-drag IPC window), else the newest one on
/// its source window; a retained body survives cleanup, retired sources return None.
pub fn drag_get_source_widget(
    context: &crate::gdk_drag::GdkDragContext,
) -> Option<crate::widget_object::OwnedWidget> {
    let window = context.get_source_window();
    window.get_display().local_drag_source(&window, context)
}

/// Contexts without toolkit source state are a no-op returning None. The time is the
/// source's current event time, or GDK_CURRENT_TIME when none is available.
pub async fn drag_cancel(
    context: &crate::gdk_drag::GdkDragContext,
) -> Option<Result<(), crate::gdk_drag::GdkDragError>> {
    let source = context.widget_source()?;
    let time = source
        .current_event_runtime()
        .ok()
        .flatten()
        .map_or(crate::gdk_desktop::GDK_CURRENT_TIME, |runtime| {
            runtime.get_current_event_time()
        });
    drag_cancel_at(context, time).await
}

pub async fn drag_cancel_at(
    context: &crate::gdk_drag::GdkDragContext,
    time: u32,
) -> Option<Result<(), crate::gdk_drag::GdkDragError>> {
    context.widget_source()?;
    Some(context.cancel_widget_source(time).await)
}

impl WeakWidgetDragContext {
    pub fn upgrade(&self) -> Option<WidgetDragContext> {
        self.native.upgrade().map(|native| WidgetDragContext {
            native,
            source: self.source.clone(),
        })
    }

    pub fn same_context(&self, native: &crate::gdk_drag::GdkDragContext) -> bool {
        self.native.same_context(native)
    }
}

impl WidgetDragContext {
    /// Install a toolkit icon request synchronously, including from drag-begin.
    /// An active caller awaits refresh_icon to observe native presentation.
    pub fn set_icon(
        &self,
        image: &crate::image::Image,
        hotspot: (i16, i16),
    ) -> Result<(), WidgetDragError> {
        if self.native.phase() != crate::gdk_drag::GdkDragPhase::Dragging {
            return Err(WidgetDragError::StaleRequest);
        }
        let state = self.native.widget_icon();
        state.presented.borrow_mut().take();
        state.image.replace(Some(image.clone()));
        state.hotspot.set(hotspot);
        Ok(())
    }

    pub async fn refresh_icon(&self) -> Result<(), WidgetDragError> {
        let state = self.native.widget_icon();
        let image = state
            .image
            .borrow()
            .clone()
            .ok_or(WidgetDragError::InvalidPolicy)?;
        let scale = self.native.presentation_scale();
        let before = image.snapshot();
        let hotspot = state.hotspot.get();
        if state.presented.borrow().as_ref().is_some_and(|shown| {
            Rc::ptr_eq(&shown.snapshot, &before) && shown.scale == scale && shown.hotspot == hotspot
        }) {
            return Ok(());
        }
        let snapshot = image
            .prepare_snapshot_at_scale(scale)
            .map_err(WidgetDragError::Image)?;
        let logical = snapshot
            .logical_dimensions
            .or_else(|| snapshot.storage.pixels().map(|p| p.dimensions()))
            .ok_or(WidgetDragError::InvalidPolicy)?;
        let edge = |value: i64| {
            scale
                .snap_edge(value)
                .map_err(|_| WidgetDragError::InvalidPolicy)
        };
        let width = u16::try_from(edge(i64::from(logical.width()))?)
            .ok()
            .filter(|v| *v > 0)
            .ok_or(WidgetDragError::InvalidPolicy)?;
        let height = u16::try_from(edge(i64::from(logical.height()))?)
            .ok()
            .filter(|v| *v > 0)
            .ok_or(WidgetDragError::InvalidPolicy)?;
        let dimensions = crate::geometry::PixelDimensions::new(u32::from(width), u32::from(height))
            .map_err(crate::image::ImageError::from)
            .map_err(WidgetDragError::Image)?;
        let mut surface =
            crate::surface::CpuSurface::new(dimensions, crate::surface::RgbaPixel::TRANSPARENT)
                .map_err(crate::image::ImageError::from)
                .map_err(WidgetDragError::Image)?;
        // Paint native-resolution named assets directly, without a logical-size downsample.
        let mut native = (*snapshot).clone();
        native.logical_dimensions = Some(dimensions);
        native
            .paint(
                &mut surface,
                dimensions.bounds(),
                dimensions.bounds(),
                crate::color::RgbProfile::Srgb,
            )
            .map_err(WidgetDragError::Image)?;
        let scaled = |value: i16| {
            i16::try_from(edge(i64::from(value))?).map_err(|_| WidgetDragError::InvalidPolicy)
        };
        self.native
            .set_icon_surface(&surface, (scaled(hotspot.0)?, scaled(hotspot.1)?))
            .await
            .map_err(WidgetDragError::Drag)?;
        // An awaited upload may have been superseded by a new icon request.
        if Rc::ptr_eq(&image.snapshot(), &snapshot)
            && state.hotspot.get() == hotspot
            && self.native.presentation_scale() == scale
        {
            state.presented.replace(Some(WidgetDragIconPresentation {
                snapshot,
                scale,
                hotspot,
            }));
        }
        Ok(())
    }

    pub fn downgrade(&self) -> WeakWidgetDragContext {
        WeakWidgetDragContext {
            native: self.native.downgrade(),
            source: self.source.clone(),
        }
    }

    pub fn from_native(native: crate::gdk_drag::GdkDragContext) -> Self {
        Self {
            native,
            source: None,
        }
    }

    pub fn native(&self) -> &crate::gdk_drag::GdkDragContext {
        &self.native
    }

    pub fn source_widget(&self) -> Option<WidgetState> {
        if let Some(body) = drag_get_source_widget(&self.native) {
            return Some(body.widget_state());
        }
        if self.native.widget_source_registered() {
            return None;
        }
        self.source
            .as_ref()
            .and_then(WeakWidgetState::upgrade)
            .filter(|source| !source.is_destroyed())
    }
}

#[derive(Clone)]
pub struct WidgetDragMotion {
    pub context: WidgetDragContext,
    pub position: crate::gdk_event::GdkEventPoint,
    pub time: u32,
    pub target: Option<crate::selection_data::SelectionTargetEntry>,
    pub suggested: Option<crate::gdk_drag::GdkDragAction>,
    pub default_highlight: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum WidgetDragResult {
    Success = 0,
    NoTarget = 1,
    UserCancelled = 2,
    TimeoutExpired = 3,
    GrabBroken = 4,
    Error = 5,
}

impl From<crate::gdk_drag::GdkDragCancelReason> for WidgetDragResult {
    fn from(reason: crate::gdk_drag::GdkDragCancelReason) -> Self {
        match reason {
            crate::gdk_drag::GdkDragCancelReason::User => Self::UserCancelled,
            crate::gdk_drag::GdkDragCancelReason::NoTarget => Self::NoTarget,
            crate::gdk_drag::GdkDragCancelReason::SelectionLost
            | crate::gdk_drag::GdkDragCancelReason::Rejected
            | crate::gdk_drag::GdkDragCancelReason::Error => Self::Error,
        }
    }
}

#[derive(Clone)]
pub struct WidgetDragFailure {
    pub widget: WidgetState,
    pub context: WidgetDragContext,
    pub result: WidgetDragResult,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WidgetDragDestinationKind {
    Motion,
    Drop,
}

/// Destination signals carry the native drop context of an XDND drag, or the source context
/// for an in-process dispatch.
#[derive(Clone)]
pub struct WidgetDragDestinationEvent {
    pub widget: WidgetState,
    pub context: WidgetDragDataContext,
    pub position: crate::gdk_event::GdkEventPoint,
    pub time: u32,
}

#[derive(Clone)]
pub struct WidgetDragLeave {
    pub widget: WidgetState,
    pub context: WidgetDragDataContext,
    pub time: u32,
}

#[derive(Clone)]
pub enum WidgetDragDataContext {
    Source(WidgetDragContext),
    Destination(crate::gdk_drag::GdkDropContext),
}

impl From<WidgetDragContext> for WidgetDragDataContext {
    fn from(context: WidgetDragContext) -> Self {
        Self::Source(context)
    }
}

impl WidgetDragDataContext {
    /// gdk_drag_context_get_suggested_action for either side of the drag.
    pub fn get_suggested_action(&self) -> Option<crate::gdk_drag::GdkDragAction> {
        match self {
            Self::Source(context) => context.native().get_suggested_action(),
            Self::Destination(context) => context.get_suggested_action(),
        }
    }

    /// gdk_drag_context_get_actions for either side of the drag.
    pub fn get_actions(&self) -> crate::gdk_drag::GdkDragActions {
        match self {
            Self::Source(context) => context.native().get_actions(),
            Self::Destination(context) => context.get_actions(),
        }
    }

    /// The in-process source context, when the drag has one.
    pub fn source(&self) -> Option<WidgetDragContext> {
        match self {
            Self::Source(context) => Some(context.clone()),
            Self::Destination(context) => {
                context.local_source().map(WidgetDragContext::from_native)
            }
        }
    }

    /// gtk_drag_get_source_widget for either side: the widget of this process the drag left.
    pub fn source_widget(&self) -> Option<WidgetState> {
        self.source().and_then(|context| context.source_widget())
    }
}

#[derive(Clone)]
pub struct WidgetDragDataEvent {
    pub widget: WidgetState,
    pub context: WidgetDragDataContext,
    pub position: crate::gdk_event::GdkEventPoint,
    pub time: u32,
}

pub struct WidgetDragDataReceived {
    pub event: WidgetDragDataEvent,
    pub info: u32,
    data: RefCell<crate::selection_data::SelectionData>,
}

impl WidgetDragDataReceived {
    pub fn data(
        &self,
    ) -> Result<crate::selection_data::SelectionData, crate::selection_data::SelectionDataError>
    {
        Ok(self.data.borrow().copy())
    }

    pub fn set_data(
        &self,
        data: crate::selection_data::SelectionData,
    ) -> Result<(), crate::selection_data::SelectionDataError> {
        replace_selection_payload(&self.data, data)
    }
}

// A converted SelectionData as an XdndSelection reply payload; no data type means none.
fn drag_payload(
    data: &crate::selection_data::SelectionData,
) -> Result<Option<crate::gdk_drag::GdkDragPayload>, crate::gdk_drag::GdkDragError> {
    use crate::gdk_drag::GdkDragError;
    let Some(data_type) = data.data_type() else {
        return Ok(None);
    };
    let bytes = data.data().ok_or(GdkDragError::InvalidOffer)?;
    let payload = match data.format().ok_or(GdkDragError::InvalidOffer)? {
        crate::selection_data::SelectionFormat::Bits8 => {
            crate::x11::X11PropertyData::from_bytes(bytes.to_vec())
        }
        crate::selection_data::SelectionFormat::Bits16 => crate::x11::X11PropertyData::from_shorts(
            bytes
                .chunks_exact(std::mem::size_of::<u16>())
                .map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]))
                .collect(),
        ),
        crate::selection_data::SelectionFormat::Bits32 => crate::x11::X11PropertyData::from_words(
            bytes
                .chunks_exact(std::mem::size_of::<u32>())
                .map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
                .collect(),
        ),
    }
    .map_err(GdkDragError::Native)?;
    let property_type = crate::gdk_values::GdkAtomTable::new()
        .intern(data_type.name(), false)
        .map_err(|_| GdkDragError::InvalidOffer)?;
    Ok(Some(crate::gdk_drag::GdkDragPayload {
        property_type,
        data: payload,
    }))
}

fn drag_selection_data(
    target: &crate::selection_data::SelectionTarget,
) -> Result<crate::selection_data::SelectionData, crate::selection_data::SelectionDataError> {
    let selection =
        crate::selection_data::SelectionTarget::new(crate::gdk_drag::GDK_DRAG_SELECTION_NAME)?;
    Ok(crate::selection_data::SelectionData::new(
        selection,
        target.clone(),
    ))
}

fn require_finite(position: crate::gdk_event::GdkEventPoint) -> Result<(), WidgetDragError> {
    if position.x.is_finite() && position.y.is_finite() {
        Ok(())
    } else {
        Err(WidgetDragError::InvalidPolicy)
    }
}

// GTK's pointer for a drag begun without an event: the display's default seat pointer.
fn default_drag_pointer(
    window: &crate::gdk_window::GdkWindow,
) -> Result<crate::gdk_device::GdkDevice, WidgetDragError> {
    window
        .native_display()
        .native_desktop()
        .and_then(|display| display.get_default_seat())
        .and_then(|seat| seat.get_pointer())
        .ok_or(WidgetDragError::Native(WidgetNativeError::MissingWindow))
}

fn target_list_or_empty(
    list: Option<crate::selection_data::SharedTargetList>,
) -> crate::selection_data::SharedTargetList {
    list.unwrap_or_else(|| crate::selection_data::SharedTargetList::new(&[]))
}

impl WidgetState {
    /// Requests drop data; the returned future completes the read, delivers drag-data-received
    /// and, for DROP defaults, finishes the drop. Dropping the future abandons pending stages.
    pub fn drag_get_data(
        &self,
        context: &crate::gdk_drag::GdkDropContext,
        service: &crate::gdk_drag::GdkDropSelectionService,
        target: crate::selection_data::SelectionTarget,
        position: crate::gdk_event::GdkEventPoint,
        time: u32,
    ) -> Result<
        impl std::future::Future<Output = Result<(), WidgetDragError>> + 'static,
        WidgetDragError,
    > {
        self.ensure_live().map_err(WidgetDragError::Widget)?;
        require_finite(position)?;
        let body = self
            .capture_owning_body()
            .map_err(WidgetDragError::Widget)?;
        let widget = self.clone();
        let context = context.clone();
        let service = service.clone();
        Ok(async move {
            let read = service
                .request(&context, target.clone(), time)
                .await
                .map_err(WidgetDragError::Drag)?;
            let finish = match target.name() {
                "DELETE" => Some(context.finish(&service, true, false, time)),
                "XmTRANSFER_SUCCESS" | "XmTRANSFER_FAILURE" => None,
                _ => {
                    widget.ensure_live().map_err(WidgetDragError::Widget)?;
                    let data = read.unwrap_or_else(|| {
                        crate::selection_data::SelectionData::new(
                            crate::selection_data::SelectionTarget::new("XdndSelection")
                                .expect("static drag selection"),
                            target.clone(),
                        )
                    });
                    let site = widget.inner.drag.destination.borrow().clone();
                    let default_drop = site
                        .as_ref()
                        .is_some_and(|site| site.defaults.contains(WidgetDragDefaults::DROP));
                    let info = match site.as_ref().and_then(|site| site.targets.as_ref()) {
                        Some(targets) => targets.find(target.name()),
                        None => Some(0),
                    };
                    let mut success = data.get_length() >= 0;
                    if let Some(info) = info.filter(|_| !default_drop || success) {
                        let data = widget
                            .dispatch_drop_data_received(&context, position, data, info, time)?;
                        success = data.get_length() >= 0;
                    }
                    let delete =
                        context.get_selected_action() == Some(crate::gdk_drag::GdkDragAction::Move);
                    default_drop.then(|| context.finish(&service, success, delete, time))
                }
            };
            drop(body);
            if let Some(finish) = finish {
                finish.await.map_err(WidgetDragError::Drag)?;
            }
            Ok(())
        })
    }

    /// Returns whether a drag-failed handler handled the failure.
    pub fn dispatch_drag_failed(
        &self,
        context: &WidgetDragContext,
        result: WidgetDragResult,
    ) -> Result<bool, WidgetDragError> {
        self.ensure_live().map_err(WidgetDragError::Widget)?;
        let event = WidgetDragFailure {
            widget: self.clone(),
            context: context.clone(),
            result,
        };
        let state = &self.inner.drag;
        Ok(emit_decision(
            &state.failure,
            &state.failure_after,
            &event,
            || self.inner.class.drag_failed(&event),
        ))
    }

    pub fn connect_drag_failed(
        &self,
        after: bool,
        callback: impl Fn(&WidgetDragFailure) -> bool + 'static,
    ) -> Result<HandlerId, WidgetDragError> {
        self.ensure_live().map_err(WidgetDragError::Widget)?;
        let state = &self.inner.drag;
        let signal = if after {
            &state.failure_after
        } else {
            &state.failure
        };
        Ok(signal.connect(callback))
    }

    pub fn dispatch_drag_leave(
        &self,
        context: &WidgetDragContext,
        time: u32,
    ) -> Result<(), WidgetDragError> {
        self.emit_drag_leave(WidgetDragDataContext::Source(context.clone()), time)
    }

    fn emit_drag_leave(
        &self,
        context: WidgetDragDataContext,
        time: u32,
    ) -> Result<(), WidgetDragError> {
        self.ensure_live().map_err(WidgetDragError::Widget)?;
        let event = WidgetDragLeave {
            widget: self.clone(),
            context,
            time,
        };
        let state = &self.inner.drag;
        emit_notification(
            &state.leave_notification,
            &state.leave_notification_after,
            &event,
            || self.inner.class.drag_leave(&event),
        );
        Ok(())
    }

    pub fn dispatch_drag_data_received(
        &self,
        context: &WidgetDragContext,
        position: crate::gdk_event::GdkEventPoint,
        data: crate::selection_data::SelectionData,
        info: u32,
        time: u32,
    ) -> Result<crate::selection_data::SelectionData, WidgetDragError> {
        self.dispatch_data_received(
            WidgetDragDataContext::Source(context.clone()),
            position,
            data,
            info,
            time,
        )
    }

    pub fn dispatch_drop_data_received(
        &self,
        context: &crate::gdk_drag::GdkDropContext,
        position: crate::gdk_event::GdkEventPoint,
        data: crate::selection_data::SelectionData,
        info: u32,
        time: u32,
    ) -> Result<crate::selection_data::SelectionData, WidgetDragError> {
        self.dispatch_data_received(
            WidgetDragDataContext::Destination(context.clone()),
            position,
            data,
            info,
            time,
        )
    }

    // Returns the payload as the handlers left it.
    fn dispatch_data_received(
        &self,
        context: WidgetDragDataContext,
        position: crate::gdk_event::GdkEventPoint,
        data: crate::selection_data::SelectionData,
        info: u32,
        time: u32,
    ) -> Result<crate::selection_data::SelectionData, WidgetDragError> {
        self.ensure_live().map_err(WidgetDragError::Widget)?;
        require_finite(position)?;
        let event = WidgetDragDataReceived {
            event: WidgetDragDataEvent {
                widget: self.clone(),
                context,
                position,
                time,
            },
            info,
            data: RefCell::new(data),
        };
        let state = &self.inner.drag;
        emit_notification(
            &state.data_received,
            &state.data_received_after,
            &event,
            || self.inner.class.drag_data_received(&event),
        );
        Ok(event.data.into_inner())
    }

    pub fn connect_drag_leave(
        &self,
        after: bool,
        callback: impl Fn(&WidgetDragLeave) + 'static,
    ) -> Result<HandlerId, WidgetDragError> {
        self.ensure_live().map_err(WidgetDragError::Widget)?;
        let state = &self.inner.drag;
        let signal = if after {
            &state.leave_notification_after
        } else {
            &state.leave_notification
        };
        Ok(signal.connect(callback))
    }

    pub fn connect_drag_data_received(
        &self,
        after: bool,
        callback: impl Fn(&WidgetDragDataReceived) + 'static,
    ) -> Result<HandlerId, WidgetDragError> {
        self.ensure_live().map_err(WidgetDragError::Widget)?;
        let state = &self.inner.drag;
        let signal = if after {
            &state.data_received_after
        } else {
            &state.data_received
        };
        Ok(signal.connect(callback))
    }

    fn drag_decision_signals(
        &self,
        kind: WidgetDragDestinationKind,
    ) -> (
        &Signal<WidgetDragDestinationEvent, bool>,
        &Signal<WidgetDragDestinationEvent, bool>,
    ) {
        let state = &self.inner.drag;
        match kind {
            WidgetDragDestinationKind::Motion => {
                (&state.motion_decision, &state.motion_decision_after)
            }
            WidgetDragDestinationKind::Drop => (&state.drop_decision, &state.drop_decision_after),
        }
    }

    /// A true normal handler stops the class and after phases, a true class result stops after
    /// handlers; a handled decision is not data-transfer success, drop completion or deletion.
    pub fn dispatch_drag_destination(
        &self,
        kind: WidgetDragDestinationKind,
        context: &WidgetDragContext,
        position: crate::gdk_event::GdkEventPoint,
        time: u32,
    ) -> Result<bool, WidgetDragError> {
        let context = WidgetDragDataContext::Source(context.clone());
        self.emit_drag_destination(kind, context, position, time)
    }

    fn emit_drag_destination(
        &self,
        kind: WidgetDragDestinationKind,
        context: WidgetDragDataContext,
        position: crate::gdk_event::GdkEventPoint,
        time: u32,
    ) -> Result<bool, WidgetDragError> {
        self.ensure_live().map_err(WidgetDragError::Widget)?;
        require_finite(position)?;
        let event = WidgetDragDestinationEvent {
            widget: self.clone(),
            context,
            position,
            time,
        };
        let (normal, after) = self.drag_decision_signals(kind);
        Ok(emit_decision(normal, after, &event, || match kind {
            WidgetDragDestinationKind::Motion => self.inner.class.drag_motion(&event),
            WidgetDragDestinationKind::Drop => self.inner.class.drag_drop(&event),
        }))
    }

    fn connect_drag_destination_decision(
        &self,
        kind: WidgetDragDestinationKind,
        after: bool,
        callback: impl Fn(&WidgetDragDestinationEvent) -> bool + 'static,
    ) -> Result<HandlerId, WidgetDragError> {
        self.ensure_live().map_err(WidgetDragError::Widget)?;
        let (normal, after_signal) = self.drag_decision_signals(kind);
        let signal = if after { after_signal } else { normal };
        Ok(signal.connect(callback))
    }

    pub fn connect_drag_motion(
        &self,
        after: bool,
        callback: impl Fn(&WidgetDragDestinationEvent) -> bool + 'static,
    ) -> Result<HandlerId, WidgetDragError> {
        self.connect_drag_destination_decision(WidgetDragDestinationKind::Motion, after, callback)
    }

    pub fn connect_drag_drop(
        &self,
        after: bool,
        callback: impl Fn(&WidgetDragDestinationEvent) -> bool + 'static,
    ) -> Result<HandlerId, WidgetDragError> {
        self.connect_drag_destination_decision(WidgetDragDestinationKind::Drop, after, callback)
    }

    pub fn drag_source_set(
        &self,
        buttons: u32,
        targets: &[crate::selection_data::SelectionTargetEntry],
        actions: crate::gdk_drag::GdkDragActions,
    ) -> Result<(), WidgetDragError> {
        self.ensure_live().map_err(WidgetDragError::Widget)?;
        let list = crate::selection_data::SharedTargetList::new(targets);
        if self.inner.drag.controller.borrow().is_none() {
            // GTK adds button press, release and button motion events to a drag source.
            let mask = crate::gdk_event::GdkEventMask::BUTTON_PRESS
                .union(crate::gdk_event::GdkEventMask::BUTTON_RELEASE)
                .union(crate::gdk_event::GdkEventMask::BUTTON_MOTION);
            let controller = crate::event_controller::EventController::with_class_mask(
                self,
                Rc::new(WidgetDragController {
                    owner: self.downgrade(),
                    press: RefCell::new(None),
                }),
                mask,
            )
            .map_err(WidgetDragError::Controller)?;
            // gtk_drag_source_set connects event signal handlers, which precede the class
            // handler and so every bubble controller; starting a drag stops the event.
            controller
                .run_as_class_handler(crate::event_controller::ClassHandlerSlot::BeforeChainUp);
            self.inner.drag.controller.replace(Some(controller));
        }
        let mut source = self.inner.drag.source.borrow_mut();
        let icon = source.as_ref().and_then(|site| site.icon.clone());
        *source = Some(WidgetDragSource {
            epoch: OwnerId::new(),
            buttons,
            targets: Some(list),
            actions,
            icon,
        });
        drop(source);
        // gtk_drag_source_set adds the button events through gtk_widget_add_events, which
        // notifies "events" on every call.
        self.notify_property("events");
        Ok(())
    }

    pub fn drag_source_unset(&self) -> Result<(), WidgetDragError> {
        self.ensure_live().map_err(WidgetDragError::Widget)?;
        self.inner.drag.source.take();
        let controller = self.inner.drag.controller.take();
        if let Some(controller) = controller {
            controller.detach().map_err(WidgetDragError::Controller)?;
        }
        Ok(())
    }

    fn store_drag_source_icon(
        &self,
        image: Option<crate::image::Image>,
    ) -> Result<(), WidgetDragError> {
        self.ensure_live().map_err(WidgetDragError::Widget)?;
        let retired = {
            let mut source = self.inner.drag.source.borrow_mut();
            let source = source.as_mut().ok_or(WidgetDragError::MissingSource)?;
            std::mem::replace(&mut source.icon, image)
        };
        drop(retired);
        Ok(())
    }

    pub fn drag_source_set_icon_pixbuf(
        &self,
        pixels: std::sync::Arc<crate::image::ImagePixels>,
    ) -> Result<(), WidgetDragError> {
        self.store_drag_source_icon(Some(crate::image::Image::new_from_pixels(pixels)))
    }

    pub fn drag_source_set_icon_name(
        &self,
        name: &str,
        provider: Option<Rc<dyn crate::image::ImageIconProvider>>,
    ) -> Result<(), WidgetDragError> {
        if name.is_empty() {
            return self.store_drag_source_icon(None);
        }
        let image = drag_icon_image(provider, None)?;
        image
            .set_from_icon_name(Some(name), crate::icon_set::IconSize::DRAG_AND_DROP)
            .map_err(WidgetDragError::Image)?;
        self.store_drag_source_icon(Some(image))
    }

    pub fn drag_source_set_icon_gicon(
        &self,
        icon: std::sync::Arc<crate::image::ImageGicon>,
        provider: Option<Rc<dyn crate::image::ImageIconProvider>>,
    ) -> Result<(), WidgetDragError> {
        let image = drag_icon_image(provider, None)?;
        image
            .set_from_gicon(Some(icon), crate::icon_set::IconSize::DRAG_AND_DROP)
            .map_err(WidgetDragError::Image)?;
        self.store_drag_source_icon(Some(image))
    }

    pub fn drag_source_set_icon_stock(
        &self,
        stock: &str,
        factories: &crate::icon_set::IconFactories,
        provider: Option<Rc<dyn crate::image::ImageIconProvider>>,
    ) -> Result<(), WidgetDragError> {
        if stock.is_empty() {
            return self.store_drag_source_icon(None);
        }
        let image = drag_icon_image(provider, Some(factories))?;
        image
            .set_from_stock(Some(stock), crate::icon_set::IconSize::DRAG_AND_DROP)
            .map_err(WidgetDragError::Image)?;
        self.store_drag_source_icon(Some(image))
    }

    pub fn drag_source_get_target_list(&self) -> Option<crate::selection_data::SharedTargetList> {
        self.inner
            .drag
            .source
            .borrow()
            .as_ref()
            .and_then(|source| source.targets.clone())
    }

    pub fn drag_source_set_target_list(
        &self,
        list: Option<&crate::selection_data::SharedTargetList>,
    ) -> Result<(), WidgetDragError> {
        self.ensure_live().map_err(WidgetDragError::Widget)?;
        let mut source = self.inner.drag.source.borrow_mut();
        let source = source.as_mut().ok_or(WidgetDragError::MissingSource)?;
        source.targets = list.cloned();
        source.epoch = OwnerId::new();
        Ok(())
    }

    fn extend_drag_source_targets(
        &self,
        add: impl FnOnce(
            &crate::selection_data::SharedTargetList,
        ) -> Result<(), crate::selection_data::SelectionDataError>,
    ) -> Result<(), WidgetDragError> {
        let list = target_list_or_empty(self.drag_source_get_target_list());
        add(&list).map_err(WidgetDragError::Targets)?;
        self.drag_source_set_target_list(Some(&list))
    }

    pub fn drag_source_add_text_targets(
        &self,
        locale: Option<&crate::selection_data::SelectionTarget>,
    ) -> Result<(), WidgetDragError> {
        self.extend_drag_source_targets(|list| list.add_text_targets(0, locale))
    }

    pub fn drag_source_add_image_targets(&self) -> Result<(), WidgetDragError> {
        self.extend_drag_source_targets(|list| {
            list.add_image_targets(0, true);
            Ok(())
        })
    }

    pub fn drag_source_add_uri_targets(&self) -> Result<(), WidgetDragError> {
        self.extend_drag_source_targets(|list| {
            list.add_uri_targets(0, false);
            Ok(())
        })
    }

    pub fn drag_request(
        &self,
        event: &GdkEvent,
        button: u32,
        start: crate::gdk_event::GdkEventPoint,
    ) -> Result<WidgetDragRequest, WidgetDragError> {
        self.ensure_live().map_err(WidgetDragError::Widget)?;
        require_finite(start)?;
        let source = self
            .inner
            .drag
            .source
            .borrow()
            .clone()
            .ok_or(WidgetDragError::MissingSource)?;
        let targets = source
            .targets
            .as_ref()
            .map(|list| list.to_table())
            .unwrap_or_default();
        Ok(WidgetDragRequest(Rc::new(WidgetDragRequestInner {
            source: self.downgrade(),
            epoch: source.epoch,
            targets,
            actions: source.actions,
            event: event.clone(),
            button,
            start,
            started: Cell::new(false),
            admission: None,
            origin: None,
            site_icon: true,
        })))
    }

    // admission decides whether the custom request is still current when it begins.
    pub(crate) fn custom_drag_request(
        &self,
        event: &GdkEvent,
        button: u32,
        start: crate::gdk_event::GdkEventPoint,
        targets: Vec<crate::selection_data::SelectionTargetEntry>,
        actions: crate::gdk_drag::GdkDragActions,
        admission: Rc<dyn Fn() -> bool>,
    ) -> Result<WidgetDragRequest, WidgetDragError> {
        self.ensure_live().map_err(WidgetDragError::Widget)?;
        if button == 0 || button > WIDGET_DRAG_MAX_BUTTON {
            return Err(WidgetDragError::InvalidPolicy);
        }
        require_finite(start)?;
        Ok(WidgetDragRequest(Rc::new(WidgetDragRequestInner {
            source: self.downgrade(),
            epoch: OwnerId::new(),
            targets,
            actions,
            event: event.clone(),
            button,
            start,
            started: Cell::new(false),
            admission: Some(admission),
            origin: None,
            site_icon: false,
        })))
    }

    /// gtk_drag_begin_with_coordinates with drag-data-get targets; -1 coordinates use the motion
    /// root, then the pointer. The widget runtime then owns grab, motion, drop and cancel.
    pub async fn drag_begin_with_coordinates(
        &self,
        targets: Option<&crate::selection_data::SharedTargetList>,
        actions: crate::gdk_drag::GdkDragActions,
        button: u32,
        event: Option<&GdkEvent>,
        x: i32,
        y: i32,
    ) -> Result<WidgetDragContext, WidgetDragError> {
        self.ensure_live().map_err(WidgetDragError::Widget)?;
        let origin = (x != WIDGET_DRAG_UNSET_COORDINATE && y != WIDGET_DRAG_UNSET_COORDINATE)
            .then_some((x, y));
        let event = event
            .cloned()
            .unwrap_or_else(|| GdkEvent::new(GdkEventType::Nothing));
        let start = event
            .get_coords()
            .unwrap_or(crate::gdk_event::GdkEventPoint {
                x: f64::from(x),
                y: f64::from(y),
            });
        let request = WidgetDragRequest(Rc::new(WidgetDragRequestInner {
            source: self.downgrade(),
            epoch: OwnerId::new(),
            targets: targets.map(|list| list.to_table()).unwrap_or_default(),
            actions,
            event,
            button,
            start,
            started: Cell::new(false),
            admission: Some(Rc::new(|| true)),
            origin,
            site_icon: false,
        }));
        request.begin_with_callbacks(None).await
    }

    pub async fn drag_begin(
        &self,
        targets: Option<&crate::selection_data::SharedTargetList>,
        actions: crate::gdk_drag::GdkDragActions,
        button: u32,
        event: Option<&GdkEvent>,
    ) -> Result<WidgetDragContext, WidgetDragError> {
        self.drag_begin_with_coordinates(
            targets,
            actions,
            button,
            event,
            WIDGET_DRAG_UNSET_COORDINATE,
            WIDGET_DRAG_UNSET_COORDINATE,
        )
        .await
    }

    fn reset_controllers(&self) {
        let controllers = self.inner.controllers.borrow().clone();
        for controller in controllers {
            let _ = controller.reset();
        }
    }

    // GTK's source event handler begins the drag itself once the threshold is passed; requested
    // handlers observe first and may begin the request themselves.
    fn spawn_drag_begin(&self, request: &WidgetDragRequest) {
        let Ok(Some(runtime)) = self.current_event_runtime() else {
            return;
        };
        let request = request.clone();
        let source = self.downgrade();
        runtime.context().spawn_local(async move {
            if request.0.started.get() {
                return;
            }
            let Ok(context) = request.begin_with_callbacks(None).await else {
                return;
            };
            let Some(source) = source.upgrade() else {
                return;
            };
            if !source.is_destroyed()
                && context.native.phase() == crate::gdk_drag::GdkDragPhase::Dragging
            {
                source.inner.drag.site_drag.replace(Some(context));
            }
        });
    }

    pub fn connect_drag_requested(
        &self,
        callback: impl Fn(&WidgetDragRequest) + 'static,
    ) -> Result<HandlerId, WidgetDragError> {
        self.ensure_live().map_err(WidgetDragError::Widget)?;
        Ok(self.inner.drag.requested.connect(callback))
    }

    pub fn drag_dest_set(
        &self,
        defaults: WidgetDragDefaults,
        targets: Option<&[crate::selection_data::SelectionTargetEntry]>,
        actions: crate::gdk_drag::GdkDragActions,
    ) -> Result<(), WidgetDragError> {
        self.ensure_live().map_err(WidgetDragError::Widget)?;
        let targets = targets.map(crate::selection_data::SharedTargetList::new);
        let track_motion = self.drag_dest_get_track_motion();
        self.inner
            .drag
            .destination
            .replace(Some(WidgetDragDestination {
                targets,
                actions,
                defaults,
                track_motion,
                have_drag: false,
                proxy: None,
            }));
        self.watch_drag_dest_toplevel()
    }

    /// gtk_drag_dest_set_proxy: drags are forwarded to window (or the client under the pointer);
    /// use_coordinates is unused as in GTK 3, and an earlier site's track-motion survives.
    pub fn drag_dest_set_proxy(
        &self,
        window: Option<crate::x11::X11PeerWindow>,
        protocol: crate::gdk_drag::GdkDragProtocol,
        _use_coordinates: bool,
    ) -> Result<(), WidgetDragError> {
        self.ensure_live().map_err(WidgetDragError::Widget)?;
        let track_motion = self.drag_dest_get_track_motion();
        self.inner
            .drag
            .destination
            .replace(Some(WidgetDragDestination {
                targets: None,
                actions: crate::gdk_drag::GdkDragActions::new([]),
                defaults: WidgetDragDefaults(0),
                track_motion,
                have_drag: false,
                proxy: Some(WidgetDragProxy { window, protocol }),
            }));
        self.watch_drag_dest_toplevel()
    }

    /// Removes the site and its realize/hierarchy hooks; as in GTK the toplevel stays XdndAware.
    pub fn drag_dest_unset(&self) -> Result<(), WidgetDragError> {
        self.ensure_live().map_err(WidgetDragError::Widget)?;
        self.unwatch_drag_dest_toplevel();
        self.inner.drag.destination.take();
        self.inner.drag.last_motion.take();
        Ok(())
    }

    // gtk_drag_dest_set_internal: register now when realized, and again on realize or when the
    // widget moves to another toplevel.
    fn watch_drag_dest_toplevel(&self) -> Result<(), WidgetDragError> {
        self.unwatch_drag_dest_toplevel();
        if self.get_realized() {
            self.register_drop_toplevel();
        }
        let weak = self.downgrade();
        let realize = self
            .connect_native_lifecycle(WidgetNativeLifecycleKind::Realize, true, move |_| {
                if let Some(widget) = weak.upgrade() {
                    widget.register_drop_toplevel();
                }
            })
            .map_err(WidgetDragError::Widget)?;
        let weak = self.downgrade();
        let hierarchy = self.connect_parent_lifecycle(
            WidgetParentLifecycleKind::HierarchyChanged,
            true,
            move |_| {
                if let Some(widget) = weak.upgrade() {
                    widget.register_drop_toplevel();
                }
            },
        );
        let hierarchy = match hierarchy {
            Ok(hierarchy) => hierarchy,
            Err(error) => {
                self.disconnect_native_lifecycle(WidgetNativeLifecycleKind::Realize, realize);
                return Err(WidgetDragError::Widget(error));
            }
        };
        self.inner
            .drag
            .dest_hooks
            .replace(Some(WidgetDragDestHooks { realize, hierarchy }));
        Ok(())
    }

    fn unwatch_drag_dest_toplevel(&self) {
        let Some(hooks) = self.inner.drag.dest_hooks.take() else {
            return;
        };
        self.disconnect_native_lifecycle(WidgetNativeLifecycleKind::Realize, hooks.realize);
        self.disconnect_parent_lifecycle(
            WidgetParentLifecycleKind::HierarchyChanged,
            hooks.hierarchy,
        );
    }

    // gtk_drag_dest_realized: a realized toplevel publishes XdndAware and routes its XDND messages
    // to its tracker, on the work context (realize runs outside any event dispatch).
    fn register_drop_toplevel(&self) {
        let Ok(toplevel) = self.get_toplevel() else {
            return;
        };
        if !toplevel.is_toplevel() || !toplevel.get_realized() {
            return;
        }
        let (Some(window), Ok(Some(context))) =
            (toplevel.get_window(), toplevel.native_work_context())
        else {
            return;
        };
        WidgetDropTracker::install(&toplevel, &window, &context);
        context.spawn_local(async move {
            let _ = window.register_dnd().await;
        });
    }

    pub fn drag_dest_get_target_list(&self) -> Option<crate::selection_data::SharedTargetList> {
        self.inner
            .drag
            .destination
            .borrow()
            .as_ref()
            .and_then(|destination| destination.targets.clone())
    }

    fn update_drag_destination(
        &self,
        update: impl FnOnce(&mut WidgetDragDestination),
    ) -> Result<(), WidgetDragError> {
        self.ensure_live().map_err(WidgetDragError::Widget)?;
        let mut destination = self.inner.drag.destination.borrow_mut();
        update(
            destination
                .as_mut()
                .ok_or(WidgetDragError::MissingDestination)?,
        );
        Ok(())
    }

    pub fn drag_dest_set_target_list(
        &self,
        list: Option<&crate::selection_data::SharedTargetList>,
    ) -> Result<(), WidgetDragError> {
        self.update_drag_destination(|destination| destination.targets = list.cloned())
    }

    fn extend_drag_dest_targets(
        &self,
        add: impl FnOnce(
            &crate::selection_data::SharedTargetList,
        ) -> Result<(), crate::selection_data::SelectionDataError>,
    ) -> Result<(), WidgetDragError> {
        let list = target_list_or_empty(self.drag_dest_get_target_list());
        add(&list).map_err(WidgetDragError::Targets)?;
        self.drag_dest_set_target_list(Some(&list))
    }

    pub fn drag_dest_add_text_targets(
        &self,
        locale: Option<&crate::selection_data::SelectionTarget>,
    ) -> Result<(), WidgetDragError> {
        self.extend_drag_dest_targets(|list| list.add_text_targets(0, locale))
    }

    pub fn drag_dest_add_image_targets(&self) -> Result<(), WidgetDragError> {
        self.extend_drag_dest_targets(|list| {
            list.add_image_targets(0, false);
            Ok(())
        })
    }

    pub fn drag_dest_add_uri_targets(&self) -> Result<(), WidgetDragError> {
        self.extend_drag_dest_targets(|list| {
            list.add_uri_targets(0, false);
            Ok(())
        })
    }

    pub fn drag_dest_set_track_motion(&self, track: bool) -> Result<(), WidgetDragError> {
        self.update_drag_destination(|destination| destination.track_motion = track)
    }

    pub fn drag_dest_get_track_motion(&self) -> bool {
        self.inner
            .drag
            .destination
            .borrow()
            .as_ref()
            .is_some_and(|destination| destination.track_motion)
    }

    /// gtk_drag_dest_find_target for an in-process source context or a native drop context.
    pub fn drag_dest_find_target<C: Clone + Into<WidgetDragDataContext>>(
        &self,
        context: &C,
        list: Option<&crate::selection_data::SharedTargetList>,
    ) -> Result<Option<crate::selection_data::SelectionTargetEntry>, WidgetDragError> {
        let context = match context.clone().into() {
            WidgetDragDataContext::Source(context) => context,
            WidgetDragDataContext::Destination(drop) => {
                return self.drop_dest_find_target(&drop, list);
            }
        };
        self.ensure_live().map_err(WidgetDragError::Widget)?;
        let Some(list) = list.cloned().or_else(|| self.drag_dest_get_target_list()) else {
            return Ok(None);
        };
        let source = context.source_widget();
        let same_widget = source
            .as_ref()
            .is_some_and(|source| source.shares_state_with(self));
        let offered = context.native.list_targets();
        Ok(list.to_table().into_iter().find(|entry| {
            entry.flags.permits(source.is_some(), same_widget)
                && offered
                    .iter()
                    .any(|offered| offered.as_str() == entry.target.name())
        }))
    }

    /// gtk_drag_dest_motion for an in-process source context: highlights an accepted drag and
    /// emits motion; true when MOTION defaults own the site, otherwise the handlers' result.
    pub fn drag_dest_motion(
        &self,
        context: &WidgetDragContext,
        position: crate::gdk_event::GdkEventPoint,
        time: u32,
    ) -> Result<bool, WidgetDragError> {
        self.ensure_live().map_err(WidgetDragError::Widget)?;
        require_finite(position)?;
        let policy = self
            .inner
            .drag
            .destination
            .borrow()
            .clone()
            .ok_or(WidgetDragError::MissingDestination)?;
        let target = self.drag_dest_find_target(context, None)?;
        let allowed = |action| {
            policy.actions.contains(action) && context.native.get_actions().contains(action)
        };
        let action = context
            .native
            .get_suggested_action()
            .filter(|action| allowed(*action))
            .or_else(|| {
                WIDGET_DRAG_ACTION_ORDER
                    .into_iter()
                    .find(|action| allowed(*action))
            });
        let accepted = target.is_some() && action.is_some();
        let default_motion = policy.defaults.contains(WidgetDragDefaults::MOTION);
        if accepted && (policy.track_motion || default_motion) && !policy.have_drag {
            if let Some(destination) = self.inner.drag.destination.borrow_mut().as_mut() {
                destination.have_drag = true;
            }
            if policy.defaults.contains(WidgetDragDefaults::HIGHLIGHT) {
                self.drag_highlight().map_err(WidgetDragError::Widget)?;
            }
        }
        if !(policy.track_motion || !default_motion || accepted) {
            return Ok(true);
        }
        self.inner.drag.motion.emit(&WidgetDragMotion {
            context: context.clone(),
            position,
            time,
            target,
            suggested: action,
            default_highlight: accepted && policy.defaults.contains(WidgetDragDefaults::HIGHLIGHT),
        });
        let handled = self.dispatch_drag_destination(
            WidgetDragDestinationKind::Motion,
            context,
            position,
            time,
        )?;
        self.inner
            .drag
            .last_motion
            .replace(Some(context.downgrade()));
        Ok(default_motion || handled)
    }

    pub fn drag_dest_leave(&self) -> Result<(), WidgetDragError> {
        self.drag_dest_leave_at(crate::gdk_desktop::GDK_CURRENT_TIME)
    }

    /// The compatibility helper uses GDK_CURRENT_TIME. Native event bridges
    /// supply their actual leave timestamp through this entry point.
    pub fn drag_dest_leave_at(&self, time: u32) -> Result<(), WidgetDragError> {
        self.ensure_live().map_err(WidgetDragError::Widget)?;
        let policy = self
            .inner
            .drag
            .destination
            .borrow()
            .clone()
            .ok_or(WidgetDragError::MissingDestination)?;
        let previous = self
            .inner
            .drag
            .last_motion
            .take()
            .and_then(|context| context.upgrade());
        if policy.have_drag && policy.defaults.contains(WidgetDragDefaults::HIGHLIGHT) {
            self.drag_unhighlight().map_err(WidgetDragError::Widget)?;
        }
        let emitted = !policy.defaults.contains(WidgetDragDefaults::MOTION)
            || policy.have_drag
            || policy.track_motion;
        if let Some(context) = previous.filter(|_| emitted) {
            self.inner.drag.leave.emit(&context);
            self.dispatch_drag_leave(&context, time)?;
        }
        if let Some(destination) = self.inner.drag.destination.borrow_mut().as_mut() {
            destination.have_drag = false;
        }
        Ok(())
    }

    pub fn drag_highlight(&self) -> Result<(), WidgetError> {
        self.set_state_flags(WidgetStateFlags::DROP_ACTIVE, false)
    }

    pub fn drag_unhighlight(&self) -> Result<(), WidgetError> {
        self.unset_state_flags(WidgetStateFlags::DROP_ACTIVE)
    }

    pub fn connect_drag_destination_motion(
        &self,
        callback: impl Fn(&WidgetDragMotion) + 'static,
    ) -> Result<HandlerId, WidgetDragError> {
        self.ensure_live().map_err(WidgetDragError::Widget)?;
        Ok(self.inner.drag.motion.connect(callback))
    }

    pub fn connect_drag_destination_leave(
        &self,
        callback: impl Fn(&WidgetDragContext) + 'static,
    ) -> Result<HandlerId, WidgetDragError> {
        self.ensure_live().map_err(WidgetDragError::Widget)?;
        Ok(self.inner.drag.leave.connect(callback))
    }

    /// GObject dispose: every drag and selection signal handler is retired with the widget,
    /// including handlers still pending in a running emission.
    pub(super) fn retire_drag_handlers(&self) {
        let drag = &self.inner.drag;
        drag.requested.disconnect_all();
        drag.motion.disconnect_all();
        drag.motion_decision.disconnect_all();
        drag.motion_decision_after.disconnect_all();
        drag.drop_decision.disconnect_all();
        drag.drop_decision_after.disconnect_all();
        drag.leave_notification.disconnect_all();
        drag.leave_notification_after.disconnect_all();
        drag.data_received.disconnect_all();
        drag.data_received_after.disconnect_all();
        drag.failure.disconnect_all();
        drag.failure_after.disconnect_all();
        drag.leave.disconnect_all();
        drag.begin.disconnect_all();
        drag.begin_after.disconnect_all();
        drag.end.disconnect_all();
        drag.end_after.disconnect_all();
        drag.data_delete.disconnect_all();
        drag.data_delete_after.disconnect_all();
        drag.data_get.disconnect_all();
        drag.data_get_after.disconnect_all();
        let site = drag.site_drag.take();
        drop(site);
        let selection = &self.inner.selection;
        selection.get.disconnect_all();
        selection.get_after.disconnect_all();
        selection.received.disconnect_all();
        selection.received_after.disconnect_all();
    }

    pub fn disconnect_drag_handler(&self, handler: HandlerId) -> bool {
        let drag = &self.inner.drag;
        drag.requested.disconnect(handler)
            || drag.motion.disconnect(handler)
            || drag.motion_decision.disconnect(handler)
            || drag.motion_decision_after.disconnect(handler)
            || drag.drop_decision.disconnect(handler)
            || drag.drop_decision_after.disconnect(handler)
            || drag.leave_notification.disconnect(handler)
            || drag.leave_notification_after.disconnect(handler)
            || drag.data_received.disconnect(handler)
            || drag.data_received_after.disconnect(handler)
            || drag.failure.disconnect(handler)
            || drag.failure_after.disconnect(handler)
            || drag.leave.disconnect(handler)
            || drag.begin.disconnect(handler)
            || drag.begin_after.disconnect(handler)
            || drag.end.disconnect(handler)
            || drag.end_after.disconnect(handler)
            || drag.data_delete.disconnect(handler)
            || drag.data_delete_after.disconnect(handler)
            || drag.data_get.disconnect(handler)
            || drag.data_get_after.disconnect(handler)
    }
}

/// The XDND drag a toplevel currently receives (GTK's GtkDragDestInfo): its native context,
/// selection service and the destination widget that last took it.
#[derive(Clone)]
struct WidgetDropInfo {
    context: crate::gdk_drag::GdkDropContext,
    service: crate::gdk_drag::GdkDropSelectionService,
    widget: Option<WeakWidgetState>,
    dropped: bool,
    proxy: Option<WidgetDropProxy>,
}

/// GTK's proxy source: a forwarding drag from an IPC window that offers the drop's targets to
/// the proxied window; drop_wait holds a drop until its target answers a status.
#[derive(Clone)]
struct WidgetDropProxy {
    source: crate::gdk_drag::GdkDragContext,
    widget: WeakWidgetState,
    ipc: Rc<WidgetDropIpc>,
    drop_wait: bool,
    drop_time: u32,
}

/// gtk_drag_get_ipc_widget: the hidden input-only GtkInvisible window a forwarding drag runs
/// from; its XDND replies and selection traffic are queued to the toplevel's tracker.
struct WidgetDropIpc {
    window: crate::gdk_window::GdkWindow,
    handler: HandlerId,
    _invisible: crate::invisible::Invisible,
}

impl Drop for WidgetDropIpc {
    fn drop(&mut self) {
        self.window.disconnect_event(self.handler);
    }
}

// The window an XDND reply or selection event of the drag protocol concerns.
fn drop_traffic_window(
    window: &crate::gdk_window::GdkWindow,
    event: &crate::x11::X11Event,
) -> bool {
    let own = window.native_window().id();
    match &event.kind {
        crate::x11::X11EventKind::SelectionRequested(request) => request.owner_window == own,
        crate::x11::X11EventKind::SelectionCleared { owner_window, .. } => *owner_window == own,
        _ => crate::gdk_drag::drop_message_type(window, event).is_some(),
    }
}

/// gtk_drag_dest_handle_event for one toplevel: XDND client messages on its native window are
/// queued and handled in arrival order by one task on the toplevel's work context.
struct WidgetDropTracker {
    this: std::rc::Weak<WidgetDropTracker>,
    toplevel: WeakWidgetState,
    window: crate::gdk_window::WeakGdkWindow,
    context: crate::context::WeakMainContext,
    handler: Cell<Option<HandlerId>>,
    pending: RefCell<std::collections::VecDeque<crate::x11::X11Event>>,
    running: Cell<bool>,
    enter_atom: Cell<Option<u32>>,
    drop: RefCell<Option<WidgetDropInfo>>,
}

impl Drop for WidgetDropTracker {
    fn drop(&mut self) {
        if let (Some(window), Some(handler)) = (self.window.upgrade(), self.handler.take()) {
            window.disconnect_event(handler);
        }
    }
}

impl WidgetDropTracker {
    // One tracker per toplevel native window; a new window or context replaces it.
    fn install(
        toplevel: &WidgetState,
        window: &crate::gdk_window::GdkWindow,
        context: &crate::context::MainContext,
    ) {
        let current = toplevel.inner.drag.drop_tracker.borrow().clone();
        if current.is_some_and(|tracker| {
            tracker.window.shares_state_with(&window.downgrade())
                && tracker
                    .context
                    .upgrade()
                    .is_some_and(|bound| bound.shares_context(context))
        }) {
            return;
        }
        let tracker = Rc::new_cyclic(|this| Self {
            this: this.clone(),
            toplevel: toplevel.downgrade(),
            window: window.downgrade(),
            context: context.downgrade(),
            handler: Cell::new(None),
            pending: RefCell::new(std::collections::VecDeque::new()),
            running: Cell::new(false),
            enter_atom: Cell::new(None),
            drop: RefCell::new(None),
        });
        let weak = Rc::downgrade(&tracker);
        let source = window.downgrade();
        let handler = window.connect_event(move |event| {
            let (Some(tracker), Some(window)) = (weak.upgrade(), source.upgrade()) else {
                return;
            };
            if crate::gdk_drag::drop_message_type(&window, event).is_some() {
                tracker.queue(event.clone());
            }
        });
        tracker.handler.set(Some(handler));
        let retired = toplevel.inner.drag.drop_tracker.replace(Some(tracker));
        drop(retired);
    }

    fn queue(self: &Rc<Self>, event: crate::x11::X11Event) {
        self.pending.borrow_mut().push_back(event);
        if self.running.replace(true) {
            return;
        }
        let Some(context) = self.context.upgrade() else {
            self.running.set(false);
            self.pending.borrow_mut().clear();
            return;
        };
        let tracker = self.clone();
        context.spawn_local(async move {
            loop {
                let next = tracker.pending.borrow_mut().pop_front();
                let Some(event) = next else {
                    break;
                };
                tracker.process(&event).await;
            }
            tracker.running.set(false);
        });
    }

    async fn process(&self, event: &crate::x11::X11Event) {
        let (Some(window), Some(toplevel)) = (self.window.upgrade(), self.toplevel.upgrade())
        else {
            return;
        };
        if self.forward_to_proxy(event).await {
            return;
        }
        let Some(message_type) = crate::gdk_drag::drop_message_type(&window, event) else {
            return;
        };
        let enter = match self.enter_atom.get() {
            Some(atom) => atom,
            None => match crate::gdk_drag::xdnd_enter_atom(&window).await {
                Ok(atom) => {
                    self.enter_atom.set(Some(atom));
                    atom
                }
                Err(_) => return,
            },
        };
        if message_type == enter {
            // A new drag replaces an unfinished one, whose widget is left first.
            let previous = self.drop.borrow().clone();
            if let Some(previous) = previous.filter(|previous| !previous.dropped) {
                self.leave_widget(&previous, event_time(&previous.context))
                    .await;
            }
            self.drop.replace(None);
            if let Ok((context, service)) = crate::gdk_drag::accept_drop_enter(&window, event).await
            {
                self.drop.replace(Some(WidgetDropInfo {
                    context,
                    service,
                    widget: None,
                    dropped: false,
                    proxy: None,
                }));
            }
            return;
        }
        let Some(info) = self.drop.borrow().clone() else {
            return;
        };
        let Ok(Some(observation)) = info.context.observe_event(event) else {
            return;
        };
        let time = observation.time;
        match observation.phase {
            crate::gdk_drag::GdkDropPhase::Left => {
                self.leave_widget(&info, time).await;
                self.drop.replace(None);
            }
            phase @ (crate::gdk_drag::GdkDropPhase::Positioned
            | crate::gdk_drag::GdkDropPhase::Dropped) => {
                let dropped = phase == crate::gdk_drag::GdkDropPhase::Dropped;
                if dropped {
                    // Leave first so the widget unhighlights, as GTK does on DROP_START.
                    self.update(|info| info.dropped = true);
                    let current = self.drop.borrow().clone();
                    if let Some(current) = current {
                        self.leave_widget(&current, time).await;
                    }
                    self.update(|info| info.widget = None);
                }
                let Some(root) = observation.root_position else {
                    return;
                };
                let Some(point) = drop_point(&window, root).await else {
                    return;
                };
                let kind = if dropped {
                    WidgetDragDestinationKind::Drop
                } else {
                    WidgetDragDestinationKind::Motion
                };
                let found = self.find_widget(&toplevel, point, root, kind, time).await;
                if !found {
                    let current = self.drop.borrow().clone();
                    if let Some(current) = current {
                        self.leave_widget(&current, time).await;
                    }
                    self.update(|info| info.widget = None);
                }
                // XDND has no drop reply; an unclaimed position is answered with no action.
                if !dropped && !found {
                    let _ = info.context.drag_status(None, time).await;
                }
            }
            _ => {}
        }
    }

    fn update(&self, change: impl FnOnce(&mut WidgetDropInfo)) {
        if let Some(info) = self.drop.borrow_mut().as_mut() {
            change(info);
        }
    }

    // gtk_drag_dest_leave: a proxy site ends its forwarding drag unless the drop happened.
    async fn leave_widget(&self, info: &WidgetDropInfo, time: u32) {
        let Some(widget) = info.widget.as_ref().and_then(WeakWidgetState::upgrade) else {
            return;
        };
        if widget_drop_proxy(&widget).is_none() {
            let _ = widget.drop_dest_leave(&info.context, time);
            return;
        }
        let proxy = info.proxy.as_ref().filter(|proxy| {
            proxy
                .widget
                .upgrade()
                .is_some_and(|owner| owner.shares_state_with(&widget))
        });
        if let Some(proxy) = proxy.filter(|_| !info.dropped) {
            let _ = proxy.source.end_forwarding(time).await;
            self.update(|info| info.proxy = None);
        }
    }

    // gtk_drag_source_handle_event for the proxy source: IPC window replies and selection traffic
    // go to the forwarding drag; statuses and the result reach the drop.
    async fn forward_to_proxy(&self, event: &crate::x11::X11Event) -> bool {
        let Some(info) = self.drop.borrow().clone() else {
            return false;
        };
        let Some(proxy) = info.proxy.clone() else {
            return false;
        };
        if !drop_traffic_window(&proxy.ipc.window, event) {
            return false;
        }
        if !matches!(proxy.source.handle_event(event).await, Ok(true)) {
            return true;
        }
        let status = crate::gdk_drag::drop_message_type(&proxy.ipc.window, event).is_some();
        let finish = |success: bool| {
            info.context
                .finish(&info.service, success, false, proxy.drop_time)
        };
        match proxy.source.phase() {
            crate::gdk_drag::GdkDragPhase::Finished => {
                let success = proxy.source.drop_succeeded().unwrap_or(false);
                self.update(|info| info.proxy = None);
                let _ = finish(success).await;
            }
            crate::gdk_drag::GdkDragPhase::Dragging if status && proxy.drop_wait => {
                self.update(|info| {
                    if let Some(proxy) = info.proxy.as_mut() {
                        proxy.drop_wait = false;
                    }
                });
                let accepted = proxy.source.get_selected_action().is_some()
                    && proxy.source.drop(proxy.drop_time).await.is_ok();
                if !accepted {
                    let _ = finish(false).await;
                }
            }
            crate::gdk_drag::GdkDragPhase::Dragging if status => {
                let selected = proxy.source.get_selected_action();
                let _ = info
                    .context
                    .drag_status(selected, event_time(&info.context))
                    .await;
            }
            _ => {}
        }
        true
    }

    // gtk_drag_proxy_begin: the forwarding drag of this widget, begun on first use after an
    // earlier proxy of another widget ends; its conversions are read from the drop.
    async fn proxy_source(
        &self,
        widget: &WidgetState,
        time: u32,
    ) -> Option<crate::gdk_drag::GdkDragContext> {
        let info = self.drop.borrow().clone()?;
        if let Some(proxy) = &info.proxy {
            if proxy
                .widget
                .upgrade()
                .is_some_and(|owner| owner.shares_state_with(widget))
            {
                return Some(proxy.source.clone());
            }
            let _ = proxy.source.end_forwarding(time).await;
            self.update(|info| info.proxy = None);
        }
        let toplevel_window = self.window.upgrade()?;
        let ipc = self.ipc_window(widget, &toplevel_window).await?;
        let device = default_drag_pointer(&ipc.window).ok()?;
        let (context, service) = (info.context.clone(), info.service.clone());
        let owner = widget.downgrade();
        let forwarder: Rc<crate::gdk_drag::GdkDragSelectionForwarder> =
            Rc::new(move |source, request| {
                let (context, service) = (context.clone(), service.clone());
                let (owner, source, request) = (owner.clone(), source.clone(), request.clone());
                Box::pin(async move {
                    forward_drop_request(&context, &service, &owner, &source, request).await
                })
            });
        let actions = crate::gdk_drag::GdkDragActions::new(WIDGET_DRAG_ACTION_ORDER);
        let targets = info.context.list_targets();
        let source = crate::gdk_drag::GdkDragContext::begin_forwarding(
            &ipc.window,
            &device,
            targets,
            forwarder,
            actions,
            time,
        )
        .await
        .ok()?;
        // The proxy widget is the drag's source widget for in-process targets, as in GTK.
        if let Ok(body) = widget.capture_owning_body() {
            let _ = source.bind_widget_source(body, |_, _| {}, |_| {});
        }
        let proxy = WidgetDropProxy {
            source: source.clone(),
            widget: widget.downgrade(),
            ipc,
            drop_wait: false,
            drop_time: 0,
        };
        self.update(|info| info.proxy = Some(proxy));
        Some(source)
    }

    // gtk_drag_get_ipc_widget: a shown GtkInvisible on the proxy widget's screen whose window
    // events are queued here like the toplevel's own XDND messages.
    async fn ipc_window(
        &self,
        widget: &WidgetState,
        toplevel: &crate::gdk_window::GdkWindow,
    ) -> Option<Rc<WidgetDropIpc>> {
        let display = toplevel.native_display().native_desktop()?;
        let invisible = match widget.bound_native_screen().ok().flatten() {
            Some(screen) => crate::invisible::Invisible::new_for_screen(&display, &screen).await,
            None => crate::invisible::Invisible::new(&display).await,
        }
        .ok()?;
        let _ = invisible.show().await;
        let window = invisible.widget().get_window()?;
        let (tracker, source) = (self.this.clone(), window.downgrade());
        let handler = window.connect_event(move |event| {
            let (Some(tracker), Some(window)) = (tracker.upgrade(), source.upgrade()) else {
                return;
            };
            if drop_traffic_window(&window, event) {
                tracker.queue(event.clone());
            }
        });
        Some(Rc::new(WidgetDropIpc {
            window,
            handler,
            _invisible: invisible,
        }))
    }

    // gtk_drag_dest_motion for a proxy site: the forwarding drag moves to the fixed window or
    // the client window under the pointer with the drop's suggested action.
    async fn proxy_motion(
        &self,
        widget: &WidgetState,
        proxy: WidgetDragProxy,
        root: [i16; 2],
        time: u32,
    ) -> bool {
        let Some(info) = self.drop.borrow().clone() else {
            return false;
        };
        let Some(source) = self.proxy_source(widget, time).await else {
            return true;
        };
        let (x, y) = (i32::from(root[0]), i32::from(root[1]));
        let (destination, protocol) = match proxy.window {
            Some(window) => (Some(window), proxy.protocol),
            None => {
                let screen = widget.bound_native_screen().ok().flatten();
                let found = match screen {
                    Some(screen) => {
                        crate::gdk_drag::drag_find_window_for_screen(&source, None, &screen, x, y)
                            .await
                            .ok()
                    }
                    None => None,
                };
                found.unwrap_or((None, crate::gdk_drag::GdkDragProtocol::None))
            }
        };
        let suggested = info.context.get_suggested_action();
        let possible = info.context.get_actions();
        let protocol = destination.is_some().then_some(protocol);
        let moved =
            source.motion_with_actions(destination, protocol, x, y, suggested, possible, time);
        let _ = moved.await;
        true
    }

    // gtk_drag_dest_drop for a proxy site: an existing forwarding drag drops at once; otherwise
    // its motion is synthesized and the drop waits for the target's status.
    async fn proxy_drop(
        &self,
        widget: &WidgetState,
        proxy: WidgetDragProxy,
        root: [i16; 2],
        time: u32,
    ) -> bool {
        let Some(info) = self.drop.borrow().clone() else {
            return false;
        };
        let Some(current) = info.proxy.clone() else {
            self.proxy_motion(widget, proxy, root, time).await;
            self.update(|info| {
                if let Some(proxy) = info.proxy.as_mut() {
                    proxy.drop_wait = true;
                    proxy.drop_time = time;
                }
            });
            return true;
        };
        self.update(|info| {
            if let Some(proxy) = info.proxy.as_mut() {
                proxy.drop_time = time;
            }
        });
        if current.source.drop(time).await.is_err() {
            let _ = info.context.finish(&info.service, false, false, time).await;
        }
        true
    }

    // gtk_drag_find_widget: sensitive sites from the deepest mapped widget under the point up
    // are offered the drag until one takes it; a new taker makes the previous one leave.
    async fn find_widget(
        &self,
        toplevel: &WidgetState,
        point: crate::gdk_event::GdkEventPoint,
        root: [i16; 2],
        kind: WidgetDragDestinationKind,
        time: u32,
    ) -> bool {
        let Some((mut widget, mut x, mut y)) = drop_widget_at(toplevel, point.x, point.y) else {
            return false;
        };
        loop {
            if !widget.get_mapped() {
                return false;
            }
            let Some(info) = self.drop.borrow().clone() else {
                return false;
            };
            let has_site = widget.inner.drag.destination.borrow().is_some();
            let position = crate::gdk_event::GdkEventPoint {
                x: f64::from(x),
                y: f64::from(y),
            };
            let proxy = widget_drop_proxy(&widget);
            let found = has_site
                && widget.is_sensitive()
                && match (kind, proxy) {
                    (WidgetDragDestinationKind::Motion, Some(proxy)) => {
                        self.proxy_motion(&widget, proxy, root, time).await
                    }
                    (WidgetDragDestinationKind::Drop, Some(proxy)) => {
                        self.proxy_drop(&widget, proxy, root, time).await
                    }
                    (WidgetDragDestinationKind::Motion, None) => widget
                        .drop_dest_motion(&info.context, position, time)
                        .await
                        .unwrap_or(false),
                    (WidgetDragDestinationKind::Drop, None) => widget
                        .drop_dest_drop(&info.context, &info.service, position, time)
                        .unwrap_or(false),
                };
            if found {
                let info = self.drop.borrow().clone().unwrap_or(info);
                let current = info.widget.as_ref().and_then(WeakWidgetState::upgrade);
                if current
                    .as_ref()
                    .is_none_or(|current| !current.shares_state_with(&widget))
                {
                    if current.is_some() {
                        self.leave_widget(&info, time).await;
                    }
                    let taker = widget.downgrade();
                    self.update(|info| info.widget = Some(taker));
                }
                return true;
            }
            let Ok(Some(parent)) = widget.checked_container_parent() else {
                return false;
            };
            if let Ok(Some((parent_x, parent_y))) = widget.translate_coordinates(&parent, x, y) {
                (x, y) = (parent_x, parent_y);
            }
            widget = parent;
        }
    }
}

fn event_time(context: &crate::gdk_drag::GdkDropContext) -> u32 {
    context.observation().time
}

fn widget_drop_proxy(widget: &WidgetState) -> Option<WidgetDragProxy> {
    widget
        .inner
        .drag
        .destination
        .borrow()
        .as_ref()
        .and_then(|site| site.proxy)
}

// gtk_drag_selection_get for a proxy: conversions are read from the drop, and DELETE emits
// drag-data-delete on the proxy widget; the drop finishes once, when the forwarding drag does.
async fn forward_drop_request(
    context: &crate::gdk_drag::GdkDropContext,
    service: &crate::gdk_drag::GdkDropSelectionService,
    widget: &WeakWidgetState,
    source: &crate::gdk_drag::GdkDragContext,
    request: crate::gdk_drag::GdkDragSelectionRequest,
) -> Result<Option<crate::gdk_drag::GdkDragPayload>, crate::gdk_drag::GdkDragError> {
    match request {
        crate::gdk_drag::GdkDragSelectionRequest::Data { target, time } => {
            let target = crate::selection_data::SelectionTarget::new(target.as_str())
                .map_err(|_| crate::gdk_drag::GdkDragError::InvalidOffer)?;
            match service.request(context, target, time).await? {
                Some(data) => drag_payload(&data),
                None => Ok(None),
            }
        }
        crate::gdk_drag::GdkDragSelectionRequest::Delete { .. } => {
            if let Some(widget) = widget.upgrade() {
                let context = WidgetDragContext {
                    native: source.clone(),
                    source: Some(widget.downgrade()),
                };
                widget.dispatch_drag_source(WidgetDragSourceKind::DataDelete, &context);
            }
            Ok(None)
        }
    }
}

// XDND positions are physical root pixels; widgets use logical toplevel coordinates.
async fn drop_point(
    window: &crate::gdk_window::GdkWindow,
    [root_x, root_y]: [i16; 2],
) -> Option<crate::gdk_event::GdkEventPoint> {
    let origin = window.get_origin().await.ok()?;
    let scale = window.get_scale_factor();
    Some(crate::gdk_event::GdkEventPoint {
        x: scale.physical_to_logical(i64::from(root_x) - i64::from(origin.native_x)),
        y: scale.physical_to_logical(i64::from(root_y) - i64::from(origin.native_y)),
    })
}

// _gtk_widget_find_at_coords: the deepest mapped widget whose allocation holds the point, with
// the point in its own coordinates; None outside the toplevel.
fn drop_widget_at(toplevel: &WidgetState, x: f64, y: f64) -> Option<(WidgetState, i32, i32)> {
    let contains = |widget: &WidgetState, x: i32, y: i32| {
        let allocation = widget.allocation();
        x >= 0 && x < allocation.width && y >= 0 && y < allocation.height
    };
    let (mut widget, mut x, mut y) = (toplevel.clone(), x.floor() as i32, y.floor() as i32);
    if !contains(&widget, x, y) {
        return None;
    }
    loop {
        let children = widget
            .capture_owning_body()
            .ok()
            .and_then(|body| body.all_children().ok())
            .unwrap_or_default();
        let child = children.iter().find_map(|child| {
            let child = child.widget_state();
            if !child.get_mapped() {
                return None;
            }
            let (child_x, child_y) = widget.translate_coordinates(&child, x, y).ok()??;
            contains(&child, child_x, child_y).then_some((child, child_x, child_y))
        });
        let Some(next) = child else {
            return Some((widget, x, y));
        };
        (widget, x, y) = next;
    }
}

impl WidgetState {
    /// The selection service of the XDND drop this widget's toplevel is receiving when context
    /// is that drop (the GtkDragDestInfo lookup of gtk_drag_get_data and gtk_drag_finish).
    pub fn drop_selection_service(
        &self,
        context: &crate::gdk_drag::GdkDropContext,
    ) -> Option<crate::gdk_drag::GdkDropSelectionService> {
        let toplevel = self.get_toplevel().ok()?;
        let tracker = toplevel.inner.drag.drop_tracker.borrow().clone()?;
        let info = tracker.drop.borrow().clone()?;
        info.context.same_context(context).then_some(info.service)
    }

    /// gtk_drag_dest_find_target for a native drop: the first entry of list (or the site's
    /// list) whose flags admit the source and whose target the drag offers.
    pub fn drop_dest_find_target(
        &self,
        context: &crate::gdk_drag::GdkDropContext,
        list: Option<&crate::selection_data::SharedTargetList>,
    ) -> Result<Option<crate::selection_data::SelectionTargetEntry>, WidgetDragError> {
        self.ensure_live().map_err(WidgetDragError::Widget)?;
        let Some(list) = list.cloned().or_else(|| self.drag_dest_get_target_list()) else {
            return Ok(None);
        };
        let source = context
            .local_source()
            .and_then(|source| drag_get_source_widget(&source))
            .map(|body| body.widget_state());
        let same_widget = source
            .as_ref()
            .is_some_and(|source| source.shares_state_with(self));
        let offered = context.list_targets();
        Ok(list.to_table().into_iter().find(|entry| {
            entry.flags.permits(source.is_some(), same_widget)
                && offered
                    .iter()
                    .any(|offered| offered.as_str() == entry.target.name())
        }))
    }

    /// gtk_drag_dest_motion for a native drop: MOTION defaults (or track-motion) answer XdndStatus
    /// before drag-motion, ending an unacceptable drag unless tracked; true when the site took it.
    pub async fn drop_dest_motion(
        &self,
        context: &crate::gdk_drag::GdkDropContext,
        position: crate::gdk_event::GdkEventPoint,
        time: u32,
    ) -> Result<bool, WidgetDragError> {
        self.ensure_live().map_err(WidgetDragError::Widget)?;
        require_finite(position)?;
        let Some(site) = self.inner.drag.destination.borrow().clone() else {
            return Ok(false);
        };
        let default_motion = site.defaults.contains(WidgetDragDefaults::MOTION);
        let mut target = None;
        let mut action = None;
        if site.track_motion || default_motion {
            action = context
                .get_suggested_action()
                .filter(|action| site.actions.contains(*action))
                .or_else(|| {
                    WIDGET_DRAG_ACTION_ORDER.into_iter().find(|action| {
                        site.actions.contains(*action) && context.get_actions().contains(*action)
                    })
                });
            target = self.drop_dest_find_target(context, None)?;
            if action.is_some() && target.is_some() {
                if !site.have_drag {
                    if let Some(destination) = self.inner.drag.destination.borrow_mut().as_mut() {
                        destination.have_drag = true;
                    }
                    if site.defaults.contains(WidgetDragDefaults::HIGHLIGHT) {
                        self.drag_highlight().map_err(WidgetDragError::Widget)?;
                    }
                }
                context
                    .drag_status(action, time)
                    .await
                    .map_err(WidgetDragError::Drag)?;
            } else {
                context
                    .drag_status(None, time)
                    .await
                    .map_err(WidgetDragError::Drag)?;
                if !site.track_motion {
                    return Ok(true);
                }
            }
        }
        if let Some(source) = context.local_source() {
            self.inner.drag.motion.emit(&WidgetDragMotion {
                context: WidgetDragContext::from_native(source),
                position,
                time,
                target,
                suggested: action,
                default_highlight: action.is_some()
                    && site.defaults.contains(WidgetDragDefaults::HIGHLIGHT),
            });
        }
        let handled = self.emit_drag_destination(
            WidgetDragDestinationKind::Motion,
            WidgetDragDataContext::Destination(context.clone()),
            position,
            time,
        )?;
        Ok(default_motion || handled)
    }

    /// gtk_drag_dest_drop for a native drop: DROP defaults request the first acceptable target on
    /// the event runtime, or finish as failed, before drag-drop; true when the site took it.
    pub fn drop_dest_drop(
        &self,
        context: &crate::gdk_drag::GdkDropContext,
        service: &crate::gdk_drag::GdkDropSelectionService,
        position: crate::gdk_event::GdkEventPoint,
        time: u32,
    ) -> Result<bool, WidgetDragError> {
        self.ensure_live().map_err(WidgetDragError::Widget)?;
        require_finite(position)?;
        let Some(site) = self.inner.drag.destination.borrow().clone() else {
            return Ok(false);
        };
        let default_drop = site.defaults.contains(WidgetDragDefaults::DROP);
        if default_drop {
            let runtime = self
                .current_event_runtime()
                .map_err(WidgetDragError::Widget)?
                .ok_or(WidgetDragError::Native(WidgetNativeError::MissingWindow))?;
            match self.drop_dest_find_target(context, None)? {
                None => {
                    let (context, service) = (context.clone(), service.clone());
                    runtime.context().spawn_local(async move {
                        let _ = context.finish(&service, false, false, time).await;
                    });
                    return Ok(true);
                }
                Some(entry) => {
                    let transfer =
                        self.drag_get_data(context, service, entry.target, position, time)?;
                    runtime.context().spawn_local(async move {
                        let _ = transfer.await;
                    });
                }
            }
        }
        let handled = self.emit_drag_destination(
            WidgetDragDestinationKind::Drop,
            WidgetDragDataContext::Destination(context.clone()),
            position,
            time,
        )?;
        Ok(default_drop || handled)
    }

    /// gtk_drag_dest_leave for a native drop: unhighlights a highlighted site and emits
    /// drag-leave unless MOTION defaults never accepted the drag.
    pub fn drop_dest_leave(
        &self,
        context: &crate::gdk_drag::GdkDropContext,
        time: u32,
    ) -> Result<(), WidgetDragError> {
        self.ensure_live().map_err(WidgetDragError::Widget)?;
        let Some(site) = self.inner.drag.destination.borrow().clone() else {
            return Ok(());
        };
        if site.have_drag && site.defaults.contains(WidgetDragDefaults::HIGHLIGHT) {
            self.drag_unhighlight().map_err(WidgetDragError::Widget)?;
        }
        if !site.defaults.contains(WidgetDragDefaults::MOTION)
            || site.have_drag
            || site.track_motion
        {
            if let Some(source) = context.local_source() {
                self.inner
                    .drag
                    .leave
                    .emit(&WidgetDragContext::from_native(source));
            }
            self.emit_drag_leave(WidgetDragDataContext::Destination(context.clone()), time)?;
        }
        if let Some(destination) = self.inner.drag.destination.borrow_mut().as_mut() {
            destination.have_drag = false;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WidgetDragSourceKind {
    Begin,
    End,
    DataDelete,
}

#[derive(Clone)]
pub struct WidgetDragSourceEvent {
    pub widget: WidgetState,
    pub context: WidgetDragContext,
}

pub struct WidgetDragDataRequest {
    pub event: WidgetDragSourceEvent,
    pub info: u32,
    pub time: u32,
    data: RefCell<crate::selection_data::SelectionData>,
}

impl WidgetDragDataRequest {
    pub fn data(
        &self,
    ) -> Result<crate::selection_data::SelectionData, crate::selection_data::SelectionDataError>
    {
        Ok(self.data.borrow().copy())
    }

    pub fn set_data(
        &self,
        data: crate::selection_data::SelectionData,
    ) -> Result<(), crate::selection_data::SelectionDataError> {
        replace_selection_payload(&self.data, data)
    }
}

impl WidgetState {
    fn drag_source_signals(
        &self,
        kind: WidgetDragSourceKind,
    ) -> (
        &Signal<WidgetDragSourceEvent>,
        &Signal<WidgetDragSourceEvent>,
    ) {
        let drag = &self.inner.drag;
        match kind {
            WidgetDragSourceKind::Begin => (&drag.begin, &drag.begin_after),
            WidgetDragSourceKind::End => (&drag.end, &drag.end_after),
            WidgetDragSourceKind::DataDelete => (&drag.data_delete, &drag.data_delete_after),
        }
    }

    fn dispatch_drag_source(&self, kind: WidgetDragSourceKind, context: &WidgetDragContext) {
        // Terminal destroy: a drag ending after its source was destroyed emits nothing there.
        if self.is_destroyed() {
            return;
        }
        let event = WidgetDragSourceEvent {
            widget: self.clone(),
            context: context.clone(),
        };
        let (normal, after) = self.drag_source_signals(kind);
        emit_notification(normal, after, &event, || match kind {
            WidgetDragSourceKind::Begin => self.inner.class.drag_begin(&event),
            WidgetDragSourceKind::End => self.inner.class.drag_end(&event),
            WidgetDragSourceKind::DataDelete => self.inner.class.drag_data_delete(&event),
        });
    }

    // Runs drag-data-get and converts the resulting selection data into an X11 property.
    fn dispatch_drag_data(
        &self,
        context: &WidgetDragContext,
        entry: &crate::selection_data::SelectionTargetEntry,
        time: u32,
    ) -> Result<Option<crate::gdk_drag::GdkDragPayload>, crate::gdk_drag::GdkDragError> {
        let data = drag_selection_data(&entry.target)
            .map_err(|_| crate::gdk_drag::GdkDragError::InvalidOffer)?;
        drag_payload(&self.emit_drag_data_get(context, entry, time, data))
    }

    fn emit_drag_data_get(
        &self,
        context: &WidgetDragContext,
        entry: &crate::selection_data::SelectionTargetEntry,
        time: u32,
        data: crate::selection_data::SelectionData,
    ) -> crate::selection_data::SelectionData {
        let request = WidgetDragDataRequest {
            event: WidgetDragSourceEvent {
                widget: self.clone(),
                context: context.clone(),
            },
            info: entry.info,
            time,
            data: RefCell::new(data),
        };
        let drag = &self.inner.drag;
        emit_notification(&drag.data_get, &drag.data_get_after, &request, || {
            self.inner.class.drag_data_get(&request)
        });
        request.data.into_inner()
    }

    /// gtk_drag_selection_get for an in-process source context: drag-data-get on this source
    /// widget converts target with the info of its site entry; other targets stay empty.
    pub fn drag_source_get_data(
        &self,
        context: &WidgetDragContext,
        target: &crate::selection_data::SelectionTarget,
        time: u32,
    ) -> Result<crate::selection_data::SelectionData, WidgetDragError> {
        self.ensure_live().map_err(WidgetDragError::Widget)?;
        let data = drag_selection_data(target).map_err(|_| WidgetDragError::InvalidOffer)?;
        let entry = self.drag_source_get_target_list().and_then(|list| {
            list.to_table()
                .into_iter()
                .find(|entry| entry.target.name() == target.name())
        });
        Ok(match entry {
            Some(entry) => self.emit_drag_data_get(context, &entry, time, data),
            None => data,
        })
    }

    /// The DELETE conversion of an in-process drag: drag-data-delete on this source widget.
    pub fn dispatch_drag_data_delete(
        &self,
        context: &WidgetDragContext,
    ) -> Result<(), WidgetDragError> {
        self.ensure_live().map_err(WidgetDragError::Widget)?;
        self.dispatch_drag_source(WidgetDragSourceKind::DataDelete, context);
        Ok(())
    }

    fn bind_drag_source_lifecycle(
        &self,
        native: &crate::gdk_drag::GdkDragContext,
        body: crate::widget_object::OwnedWidget,
    ) -> Result<(), crate::gdk_drag::GdkDragError> {
        let failure_owner = self.downgrade();
        let owner = self.downgrade();
        native.bind_widget_source(
            body,
            move |native, reason| {
                if let Some(owner) = failure_owner.upgrade() {
                    owner.handle_drag_source_failure(native.clone(), reason.into());
                }
            },
            move |native| {
                if let Some(owner) = owner.upgrade() {
                    owner.finish_drag_source(native.clone());
                }
            },
        )?;
        let context = native.downgrade();
        native.connect_cancel(move |reason| {
            if let Some(native) = context.upgrade() {
                native.prepare_widget_source_finish(Some(*reason));
            }
        });
        let context = native.downgrade();
        // gtk_drag_context_dnd_finished_cb: a finished drop ends the source (drag-data-delete
        // for a move, then drag-end) without drag-failed, successful or not (probe finish5).
        native.connect_dnd_finished(move |_| {
            if let Some(native) = context.upgrade() {
                native.prepare_widget_source_finish(None);
            }
        });
        Ok(())
    }

    // A handled drag-failed suppresses the default failure animation.
    fn handle_drag_source_failure(
        &self,
        native: crate::gdk_drag::GdkDragContext,
        result: WidgetDragResult,
    ) {
        let context = WidgetDragContext {
            native: native.clone(),
            source: Some(self.downgrade()),
        };
        if let Ok(true) = self.dispatch_drag_failed(&context, result) {
            native.handle_drop_failure();
        }
    }

    fn finish_drag_source(&self, native: crate::gdk_drag::GdkDragContext) {
        let same_motion = self
            .inner
            .drag
            .last_motion
            .borrow()
            .as_ref()
            .is_some_and(|context| context.same_context(&native));
        if same_motion {
            self.inner.drag.last_motion.take();
        }
        self.dispatch_drag_source(
            WidgetDragSourceKind::End,
            &WidgetDragContext {
                native: native.clone(),
                source: Some(self.downgrade()),
            },
        );
        let ended = self
            .inner
            .drag
            .site_drag
            .borrow()
            .as_ref()
            .is_some_and(|site| site.native.same_context(&native));
        if ended {
            let site = self.inner.drag.site_drag.take();
            drop(site);
        }
    }

    fn connect_drag_source_signal(
        &self,
        kind: WidgetDragSourceKind,
        after: bool,
        callback: impl Fn(&WidgetDragSourceEvent) + 'static,
    ) -> Result<HandlerId, WidgetDragError> {
        self.ensure_live().map_err(WidgetDragError::Widget)?;
        let (normal, after_signal) = self.drag_source_signals(kind);
        let signal = if after { after_signal } else { normal };
        Ok(signal.connect(callback))
    }

    pub fn connect_drag_begin(
        &self,
        callback: impl Fn(&WidgetDragSourceEvent) + 'static,
    ) -> Result<HandlerId, WidgetDragError> {
        self.connect_drag_source_signal(WidgetDragSourceKind::Begin, false, callback)
    }

    pub fn connect_drag_begin_after(
        &self,
        callback: impl Fn(&WidgetDragSourceEvent) + 'static,
    ) -> Result<HandlerId, WidgetDragError> {
        self.connect_drag_source_signal(WidgetDragSourceKind::Begin, true, callback)
    }

    pub fn connect_drag_end(
        &self,
        callback: impl Fn(&WidgetDragSourceEvent) + 'static,
    ) -> Result<HandlerId, WidgetDragError> {
        self.connect_drag_source_signal(WidgetDragSourceKind::End, false, callback)
    }

    pub fn connect_drag_end_after(
        &self,
        callback: impl Fn(&WidgetDragSourceEvent) + 'static,
    ) -> Result<HandlerId, WidgetDragError> {
        self.connect_drag_source_signal(WidgetDragSourceKind::End, true, callback)
    }

    pub fn connect_drag_data_delete(
        &self,
        callback: impl Fn(&WidgetDragSourceEvent) + 'static,
    ) -> Result<HandlerId, WidgetDragError> {
        self.connect_drag_source_signal(WidgetDragSourceKind::DataDelete, false, callback)
    }

    pub fn connect_drag_data_delete_after(
        &self,
        callback: impl Fn(&WidgetDragSourceEvent) + 'static,
    ) -> Result<HandlerId, WidgetDragError> {
        self.connect_drag_source_signal(WidgetDragSourceKind::DataDelete, true, callback)
    }

    pub fn connect_drag_data_get(
        &self,
        callback: impl Fn(&WidgetDragDataRequest) + 'static,
    ) -> Result<HandlerId, WidgetDragError> {
        self.ensure_live().map_err(WidgetDragError::Widget)?;
        Ok(self.inner.drag.data_get.connect(callback))
    }

    pub fn connect_drag_data_get_after(
        &self,
        callback: impl Fn(&WidgetDragDataRequest) + 'static,
    ) -> Result<HandlerId, WidgetDragError> {
        self.ensure_live().map_err(WidgetDragError::Widget)?;
        Ok(self.inner.drag.data_get_after.connect(callback))
    }
}
