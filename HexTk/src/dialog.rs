//! Module: hex_toolkit::dialog
//! Purpose: Own response futures, recursive dialog waits and native action routing.
//! Created: 2026-10-05
//! Architecture: Signal notifies response observers and MainContext owns their futures.
//! Supplied MainLoop, EventRuntime and WindowNative services drive recursive waits,
//! modality and actual window operations.
//! Header actions share one explicit size-group domain and follow Window defaults;
//! supplied settings select construction-time headers and remain inherited by children.

use crate::context::{NestedFutureError, NestedMainLoop};
use crate::dialog_actions::DialogActions;
use crate::identity::OwnerId;
use crate::signal::{HandlerId, Signal};
use crate::widget::{WidgetChange, WidgetError, WidgetState};
use crate::widget_object::OwnedWidget;
use std::cell::{Cell, RefCell};
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::task::{Context, Poll, Waker};

/// A response identifier preserving GTK3's signed integer response contract.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ResponseId(i32);

impl ResponseId {
    pub const NONE: Self = Self(-1);
    pub const REJECT: Self = Self(-2);
    pub const ACCEPT: Self = Self(-3);
    pub const DELETE_EVENT: Self = Self(-4);
    pub const OK: Self = Self(-5);
    pub const CANCEL: Self = Self(-6);
    pub const CLOSE: Self = Self(-7);
    pub const YES: Self = Self(-8);
    pub const NO: Self = Self(-9);
    pub const APPLY: Self = Self(-10);
    pub const HELP: Self = Self(-11);

    /// Preserve any application-defined identifier, including unknown values.
    pub const fn new(value: i32) -> Self {
        Self(value)
    }

    pub const fn value(self) -> i32 {
        self.0
    }
}

/// A terminal outcome of one asynchronous response request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DialogOutcome {
    Response(ResponseId),
    Cancelled,
    /// The dialog was destroyed or its last owner was dropped.
    Destroyed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DialogError {
    Destroyed,
    AlreadyPending,
    /// A response request started or completed since the caller's revision was captured.
    StaleRequest,
}

/// Saturating counts of contained scheduling panics: a panicking waker wake, a panicking waker
/// drop, and panic payloads whose own drop panicked again (those are retained, never dropped).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DialogSchedulingDiagnostics {
    pub wake_panics: u64,
    pub waker_drop_panics: u64,
    pub payload_cleanup_panics: u64,
}

type SchedulingDiagnostics = Rc<Cell<DialogSchedulingDiagnostics>>;

#[derive(Clone, Copy)]
enum SchedulingPanic {
    Wake,
    WakerDrop,
}

// Waker calls are the scheduling boundary: their panics are counted and contained, so the
// committed outcome and the response callbacks are unaffected.
fn contain(diagnostics: &SchedulingDiagnostics, kind: SchedulingPanic, action: impl FnOnce()) {
    let Err(payload) = catch_unwind(AssertUnwindSafe(action)) else {
        return;
    };
    let mut counts = diagnostics.get();
    match kind {
        SchedulingPanic::Wake => counts.wake_panics = counts.wake_panics.saturating_add(1),
        SchedulingPanic::WakerDrop => {
            counts.waker_drop_panics = counts.waker_drop_panics.saturating_add(1)
        }
    }
    diagnostics.set(counts);
    if let Err(secondary) = catch_unwind(AssertUnwindSafe(move || drop(payload))) {
        let mut counts = diagnostics.get();
        counts.payload_cleanup_panics = counts.payload_cleanup_panics.saturating_add(1);
        diagnostics.set(counts);
        // Dropping a payload whose drop already failed could fail recursively; retain it.
        std::mem::forget(secondary);
    }
}

struct Completion {
    outcome: Option<DialogOutcome>,
    waker: Option<Waker>,
    diagnostics: SchedulingDiagnostics,
}

impl Completion {
    fn new(diagnostics: SchedulingDiagnostics) -> Self {
        Self {
            outcome: None,
            waker: None,
            diagnostics,
        }
    }
}

impl Drop for Completion {
    fn drop(&mut self) {
        if let Some(waker) = self.waker.take() {
            contain(&self.diagnostics, SchedulingPanic::WakerDrop, move || {
                drop(waker)
            });
        }
    }
}

fn finish(completion: &Rc<RefCell<Completion>>, outcome: DialogOutcome) {
    let (waker, diagnostics) = {
        let mut state = completion.borrow_mut();
        if state.outcome.is_some() {
            return;
        }
        state.outcome = Some(outcome);
        (state.waker.take(), state.diagnostics.clone())
    };
    if let Some(waker) = waker {
        contain(&diagnostics, SchedulingPanic::Wake, move || waker.wake());
    }
}

struct Pending {
    id: u64,
    completion: Rc<RefCell<Completion>>,
}

struct State {
    destroyed: bool,
    modal: bool,
    next_request: u64,
    pending: Option<Pending>,
    actions: DialogActions,
}

struct Inner {
    state: RefCell<State>,
    response: Signal<ResponseId>,
    diagnostics: SchedulingDiagnostics,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(pending) = self.state.get_mut().pending.take() {
            finish(&pending.completion, DialogOutcome::Destroyed);
        }
    }
}

/// Shared nonblocking response state. Each request completes once; later responses still
/// notify observers without altering that result. Native windows/modal routing are absent.
#[derive(Clone)]
pub struct Dialog {
    inner: Rc<Inner>,
}

/// Response registration state; any request start or completion in between fails comparison.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DialogResponseRevision {
    generation: u64,
    pending: Option<u64>,
}

#[derive(Clone)]
pub struct WeakDialog {
    inner: Weak<Inner>,
}

impl WeakDialog {
    pub fn upgrade(&self) -> Option<Dialog> {
        self.inner.upgrade().map(|inner| Dialog { inner })
    }
}

impl Default for Dialog {
    fn default() -> Self {
        Self::new()
    }
}

impl Dialog {
    /// Live dialog state with Windows-ordered OK/Cancel actions.
    pub fn new() -> Self {
        Self {
            inner: Rc::new(Inner {
                state: RefCell::new(State {
                    destroyed: false,
                    modal: false,
                    next_request: 0,
                    pending: None,
                    actions: DialogActions::default(),
                }),
                response: Signal::new(),
                diagnostics: Rc::new(Cell::new(DialogSchedulingDiagnostics::default())),
            }),
        }
    }

    /// Owned action model; editing it does not alter the dialog.
    pub fn actions(&self) -> DialogActions {
        self.inner.state.borrow().actions.clone()
    }

    pub fn downgrade(&self) -> WeakDialog {
        WeakDialog {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn response_revision(&self) -> DialogResponseRevision {
        let state = self.inner.state.borrow();
        DialogResponseRevision {
            generation: state.next_request,
            pending: state.pending.as_ref().map(|pending| pending.id),
        }
    }

    /// Replaces the action model without responding; destroyed dialogs reject changes.
    pub fn set_actions(&self, actions: DialogActions) -> Result<(), DialogError> {
        let mut state = self.inner.state.borrow_mut();
        if state.destroyed {
            return Err(DialogError::Destroyed);
        }
        state.actions = actions;
        Ok(())
    }

    pub fn connect_response(&self, callback: impl Fn(&ResponseId) + 'static) -> HandlerId {
        self.inner.response.connect(callback)
    }

    pub fn disconnect_response(&self, id: HandlerId) -> bool {
        self.inner.response.disconnect(id)
    }

    /// Starts one response request without a nested loop; registration is immediate so an early
    /// response is retained. The modal flag is the desired input policy.
    pub fn response_async(&self, modal: bool) -> Result<ResponseFuture, DialogError> {
        let mut state = self.inner.state.borrow_mut();
        if state.destroyed {
            return Err(DialogError::Destroyed);
        }
        if state.pending.is_some() {
            return Err(DialogError::AlreadyPending);
        }
        let id = state.next_request + 1;
        let diagnostics = self.inner.diagnostics.clone();
        let completion = Rc::new(RefCell::new(Completion::new(diagnostics)));
        state.next_request = id;
        state.modal = modal;
        state.pending = Some(Pending {
            id,
            completion: completion.clone(),
        });
        Ok(ResponseFuture {
            dialog: Rc::downgrade(&self.inner),
            id,
            completion,
        })
    }

    /// Completes a pending request and notifies callbacks; completion is stored and modal state
    /// cleared first, so a callback can start another request.
    pub fn respond(&self, response: ResponseId) -> Result<(), DialogError> {
        self.respond_inner(response, None)
    }

    /// Responds only if the captured registration still matches; a mismatch changes nothing.
    pub fn respond_if_revision(
        &self,
        response: ResponseId,
        revision: DialogResponseRevision,
    ) -> Result<(), DialogError> {
        self.respond_inner(response, Some(revision))
    }

    fn respond_inner(
        &self,
        response: ResponseId,
        revision: Option<DialogResponseRevision>,
    ) -> Result<(), DialogError> {
        if self.is_destroyed() {
            return Err(DialogError::Destroyed);
        }
        if revision.is_some_and(|revision| revision != self.response_revision()) {
            return Err(DialogError::StaleRequest);
        }
        let pending = {
            let mut state = self.inner.state.borrow_mut();
            state.modal = false;
            state.pending.take()
        };
        if let Some(pending) = pending {
            finish(&pending.completion, DialogOutcome::Response(response));
        }
        self.inner.response.emit(&response);
        Ok(())
    }

    pub fn cancel(&self) -> bool {
        self.end_pending(false, DialogOutcome::Cancelled)
    }

    /// Destroys dialog state and releases any pending waiter. Safe to repeat.
    pub fn destroy(&self) {
        self.end_pending(true, DialogOutcome::Destroyed);
    }

    fn end_pending(&self, destroy: bool, outcome: DialogOutcome) -> bool {
        let pending = {
            let mut state = self.inner.state.borrow_mut();
            state.destroyed |= destroy;
            state.modal = false;
            state.pending.take()
        };
        let ended = pending.is_some();
        if let Some(pending) = pending {
            finish(&pending.completion, outcome);
        }
        ended
    }

    pub fn is_modal(&self) -> bool {
        self.inner.state.borrow().modal
    }

    pub fn has_pending_response(&self) -> bool {
        self.inner.state.borrow().pending.is_some()
    }

    pub fn is_destroyed(&self) -> bool {
        self.inner.state.borrow().destroyed
    }

    /// Contained scheduling panics of this dialog's response futures so far.
    pub fn scheduling_diagnostics(&self) -> DialogSchedulingDiagnostics {
        self.inner.diagnostics.get()
    }
}

/// Local response future, cancelling on drop: it unregisters only its own request, so a
/// completed one cannot cancel a newer one. Repeated polls repeat the outcome.
pub struct ResponseFuture {
    dialog: Weak<Inner>,
    id: u64,
    completion: Rc<RefCell<Completion>>,
}

impl Future for ResponseFuture {
    type Output = DialogOutcome;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = self.completion.borrow_mut();
        if let Some(outcome) = state.outcome {
            return Poll::Ready(outcome);
        }
        if !state
            .waker
            .as_ref()
            .is_some_and(|waker| waker.will_wake(context.waker()))
        {
            let replaced = state.waker.replace(context.waker().clone());
            let diagnostics = state.diagnostics.clone();
            drop(state);
            if let Some(replaced) = replaced {
                contain(&diagnostics, SchedulingPanic::WakerDrop, move || {
                    drop(replaced)
                });
            }
        }
        Poll::Pending
    }
}

impl Drop for ResponseFuture {
    fn drop(&mut self) {
        let pending = self.dialog.upgrade().and_then(|dialog| {
            let mut state = dialog.state.borrow_mut();
            if state
                .pending
                .as_ref()
                .is_some_and(|pending| pending.id == self.id)
            {
                state.modal = false;
                state.pending.take()
            } else {
                None
            }
        });
        drop(pending);
    }
}

const MESSAGE_PRIMARY_WEIGHT: i32 = 700;
/// ATK's alert role, which a message type assigns to the dialog's accessible.
const MESSAGE_ACCESSIBLE_ROLE_ALERT: crate::accessibility::AccessibleRole =
    crate::accessibility::AccessibleRole(2);
const MESSAGE_PRIMARY_SECONDARY_SCALE: f64 = 1.2;
const MESSAGE_DIALOG_STYLE_CLASS: &str = "message-dialog";
/// GtkMessageDialog template geometry: content spacing, message row and area spacing and
/// margins, label width in characters and the header-preference titlebar height.
const MESSAGE_CONTENT_SPACING: i16 = 20;
const MESSAGE_ROW_SPACING: i16 = 30;
const MESSAGE_ROW_MARGIN: i16 = 30;
const MESSAGE_AREA_SPACING: i16 = 10;
const MESSAGE_LABEL_MAX_WIDTH_CHARS: i32 = 60;
const MESSAGE_SECONDARY_MARGIN_BOTTOM: i16 = 2;
const MESSAGE_TITLEBAR_HEIGHT: i32 = 16;

/// GtkDialogFlags as named switches.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DialogFlags {
    pub modal: bool,
    pub destroy_with_parent: bool,
    pub use_header_bar: bool,
}

#[derive(Debug)]
pub enum DialogWindowError {
    State(DialogError),
    Widget(WidgetError),
    Source(String),
    InvalidValue,
    Stale,
    Group(crate::window_group::WindowGroupError),
}

impl std::fmt::Display for DialogWindowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "dialog window: {self:?}")
    }
}

impl std::error::Error for DialogWindowError {}

impl From<DialogError> for DialogWindowError {
    fn from(error: DialogError) -> Self {
        Self::State(error)
    }
}

impl From<WidgetError> for DialogWindowError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

fn window_error(error: impl std::fmt::Debug) -> DialogWindowError {
    DialogWindowError::Source(format!("{error:?}"))
}

fn dialog_header_preference(widget: &WidgetState) -> Result<bool, DialogWindowError> {
    match widget.bound_settings()? {
        Some(settings) => match settings
            .get("gtk-dialogs-use-header")
            .map_err(window_error)?
        {
            crate::settings::SettingValue::Boolean(header) => Ok(header),
            _ => Err(DialogWindowError::InvalidValue),
        },
        None => Ok(false),
    }
}

fn validate_text(text: Option<&str>) -> Result<(), DialogWindowError> {
    if text.is_some_and(|text| text.contains('\0')) {
        Err(DialogWindowError::InvalidValue)
    } else {
        Ok(())
    }
}

pub trait DialogClass {
    fn response(
        &self,
        _dialog: &DialogWindow,
        _response: ResponseId,
    ) -> Result<(), DialogWindowError> {
        Ok(())
    }

    fn close(&self, dialog: &DialogWindow) -> Result<(), DialogWindowError> {
        dialog.close_default()
    }
}

struct DefaultDialogClass;

impl DialogClass for DefaultDialogClass {}

/// Normal close handlers precede the class action, then after handlers; stopping skips the rest
/// without a response. Default schedules Window close; delete gives DELETE_EVENT, app may veto.
pub struct DialogCloseRequest {
    pub dialog: DialogWindow,
    stopped: Cell<bool>,
}

impl DialogCloseRequest {
    pub fn stop_emission(&self) {
        self.stopped.set(true);
    }
}

/// An action widget and its response; it counts only while parented by the action area.
struct WindowAction {
    object: OwnedWidget,
    response: ResponseId,
    _activation: Option<crate::widget_object::WidgetActivationConnection>,
}

struct DialogWindowInner {
    window: crate::window::Window,
    model: Dialog,
    body: crate::widget_box::WidgetBox,
    content: crate::widget_box::WidgetBox,
    button_box: crate::button_box::ButtonBox,
    actions: crate::widget_box::WidgetBox,
    header: Option<crate::header_bar::HeaderBar>,
    header_size_group: Option<crate::size_group::SizeGroup>,
    class: Rc<dyn DialogClass>,
    items: RefCell<Vec<Rc<WindowAction>>>,
    close: Signal<DialogCloseRequest>,
    close_after: Signal<DialogCloseRequest>,
    destroy_handler: Cell<Option<HandlerId>>,
    delete_handler: Cell<Option<HandlerId>>,
    default_handler: Cell<Option<HandlerId>>,
    key_controller: RefCell<Option<crate::event_controller::EventController>>,
    response_guards: Signal<(DialogWindow, ResponseId), Option<()>>,
    response: Signal<(DialogWindow, ResponseId)>,
    error: RefCell<Option<DialogWindowError>>,
}

impl Drop for DialogWindowInner {
    fn drop(&mut self) {
        if let Some(handler) = self.destroy_handler.take() {
            self.window.widget().disconnect_changed(handler);
        }
        if let Some(handler) = self.delete_handler.take() {
            self.window.widget().disconnect_event(handler);
        }
        if let Some(handler) = self.default_handler.take() {
            self.window.disconnect_changed(handler);
        }
        if let Some(controller) = self.key_controller.get_mut().take() {
            let _ = controller.detach();
        }
        drop(std::mem::take(self.items.get_mut()));
        self.model.destroy();
        self.window.widget().destroy();
    }
}

#[derive(Clone)]
pub struct DialogWindow(Rc<DialogWindowInner>);

/// Non-owning handle for callbacks stored inside the dialog's own children.
#[derive(Clone)]
pub struct WeakDialogWindow(Weak<DialogWindowInner>);

impl WeakDialogWindow {
    pub fn upgrade(&self) -> Option<DialogWindow> {
        self.0.upgrade().map(DialogWindow)
    }
}

impl DialogWindow {
    pub fn downgrade(&self) -> WeakDialogWindow {
        WeakDialogWindow(Rc::downgrade(&self.0))
    }
}

/// One recursive run; ending it also interrupts the native phase currently being awaited.
struct RunState {
    active: Cell<bool>,
    response: Cell<ResponseId>,
    hidden: Cell<bool>,
    modal_attempted: Cell<bool>,
    phase: RefCell<Option<Rc<Cell<bool>>>>,
}

impl RunState {
    fn end(&self) {
        self.active.set(false);
        if let Some(phase) = self.phase.borrow().as_ref() {
            phase.set(false);
        }
    }
}

/// Run observers connected so far; dropping disconnects them.
struct RunObservers {
    dialog: DialogWindow,
    response: Option<HandlerId>,
    delete: Option<HandlerId>,
    base: Option<HandlerId>,
    mapping: Option<HandlerId>,
    unmap: Option<HandlerId>,
}

impl Drop for RunObservers {
    fn drop(&mut self) {
        let widget = self.dialog.window().widget();
        if let Some(handler) = self.response {
            self.dialog.disconnect(handler);
        }
        if let Some(handler) = self.delete {
            widget.disconnect_event(handler);
        }
        if let Some(handler) = self.base {
            widget.disconnect_changed(handler);
        }
        if let Some(handler) = self.mapping {
            widget.disconnect_mapping_changed(handler);
        }
        if let Some(handler) = self.unmap {
            use crate::widget::WidgetNativeLifecycleKind::Unmap;
            widget.disconnect_native_lifecycle(Unmap, handler);
        }
    }
}

/// Awaits one native phase on the nested loop; None means the run ended first.
fn drive<T: 'static>(
    nested: &NestedMainLoop,
    run: Option<&RunState>,
    future: impl Future<Output = Result<T, DialogWindowError>> + 'static,
) -> Result<Option<T>, DialogWindowError> {
    if run.is_some_and(|run| !run.active.get()) {
        return Ok(None);
    }
    let mut task = nested.spawn_future(future);
    if let Some(run) = run {
        run.phase.replace(Some(task.active()));
    }
    let result = task.wait();
    if let Some(run) = run {
        run.phase.take();
    }
    match result {
        Ok(value) => value.map(Some),
        Err(NestedFutureError::Interrupted) => Ok(None),
        Err(error) => Err(window_error(error)),
    }
}

impl crate::widget_object::WidgetObject for DialogWindow {
    fn widget_state(&self) -> WidgetState {
        self.window().widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        crate::widget_object::WidgetObject::show_all_children(&self.0.window)
    }
}

impl DialogWindow {
    pub fn new(title: Option<&str>, use_header_bar: bool) -> Result<Self, DialogWindowError> {
        Self::with_class(title, use_header_bar, Rc::new(DefaultDialogClass))
    }

    pub fn with_class(
        title: Option<&str>,
        use_header_bar: bool,
        class: Rc<dyn DialogClass>,
    ) -> Result<Self, DialogWindowError> {
        Self::with_window(title, use_header_bar, class, crate::window::Window::new())
    }

    pub fn with_environment(
        title: Option<&str>,
        use_header_bar: bool,
        environment: &crate::window_group::WindowEnvironment,
    ) -> Result<Self, DialogWindowError> {
        let window = crate::window::Window::with_environment(environment).map_err(window_error)?;
        Self::with_window(title, use_header_bar, Rc::new(DefaultDialogClass), window)
    }

    /// An explicit header choice overrides the constructor-only desktop preference.
    /// Bound settings remain inherited by actual content and titlebar widgets.
    pub fn with_settings(
        title: Option<&str>,
        use_header_bar: Option<bool>,
        settings: &crate::settings::Settings,
    ) -> Result<Self, DialogWindowError> {
        Self::with_preferences(title, use_header_bar, None, Some(settings))
    }

    pub(crate) fn with_preferences(
        title: Option<&str>,
        use_header_bar: Option<bool>,
        environment: Option<&crate::window_group::WindowEnvironment>,
        settings: Option<&crate::settings::Settings>,
    ) -> Result<Self, DialogWindowError> {
        let window = match environment {
            Some(environment) => {
                crate::window::Window::with_environment(environment).map_err(window_error)?
            }
            None => crate::window::Window::new(),
        };
        if let Some(settings) = settings {
            window.widget().set_settings(Some(settings.clone()))?;
        }
        let header = match use_header_bar {
            Some(header) => header,
            None => dialog_header_preference(&window.widget())?,
        };
        Self::with_window(title, header, Rc::new(DefaultDialogClass), window)
    }

    fn with_window(
        title: Option<&str>,
        use_header_bar: bool,
        class: Rc<dyn DialogClass>,
        window: crate::window::Window,
    ) -> Result<Self, DialogWindowError> {
        use crate::box_layout::BoxOrientation;
        use crate::widget_box::WidgetBox;
        let gap = crate::dialog_actions::DEFAULT_DIALOG_ACTION_GAP as i16;
        window.widget().set_constructed_type("GtkDialog", "window");
        window.set_title(title).map_err(window_error)?;
        let body = WidgetBox::new(BoxOrientation::Vertical, gap);
        let content = WidgetBox::new(BoxOrientation::Vertical, 0);
        // gtkdialog.ui: an end-laid GtkButtonBox packed at the end of the dialog vbox.
        let button_box = crate::button_box::ButtonBox::horizontal();
        button_box
            .set_layout(crate::button_box::ButtonBoxStyle::End)
            .map_err(window_error)?;
        let actions = button_box.body();
        actions.set_spacing(gap).map_err(window_error)?;
        body.pack_start(OwnedWidget::new(content.clone()), true, true, 0)
            .map_err(window_error)?;
        body.pack_end(OwnedWidget::new(button_box.clone()), false, true, 0)
            .map_err(window_error)?;
        for widget in [body.widget(), content.widget(), actions.widget()] {
            widget.set_visible(true)?;
        }
        actions.widget().set_visible(!use_header_bar)?;
        window
            .set_child(Some(&OwnedWidget::new(body.clone())))
            .map_err(window_error)?;
        window.set_dialog_action_area(&actions.widget());
        let (header, header_size_group) = if use_header_bar {
            let header = crate::header_bar::HeaderBar::new().map_err(window_error)?;
            header.set_title(title).map_err(window_error)?;
            header.set_show_close_button(true);
            header.widget().set_visible(true)?;
            window
                .set_titlebar(Some(&OwnedWidget::new(header.clone())))
                .map_err(window_error)?;
            let group = crate::size_group::SizeGroupRegistry::new()
                .create_group(crate::size_group::SizeGroupMode::Horizontal)
                .map_err(window_error)?;
            (Some(header), Some(group))
        } else {
            (None, None)
        };
        let owner = Self(Rc::new(DialogWindowInner {
            window,
            model: Dialog::new(),
            body,
            content,
            button_box,
            actions,
            header,
            header_size_group,
            class,
            items: RefCell::new(Vec::new()),
            close: Signal::new(),
            close_after: Signal::new(),
            destroy_handler: Cell::new(None),
            delete_handler: Cell::new(None),
            default_handler: Cell::new(None),
            key_controller: RefCell::new(None),
            response_guards: Signal::new(),
            response: Signal::new(),
            error: RefCell::new(None),
        }));
        let weak = Rc::downgrade(&owner.0);
        let handler = owner.window().widget().connect_changed(move |change| {
            if let (WidgetChange::Destroyed, Some(owner)) = (change, weak.upgrade()) {
                owner.model.destroy();
                // GObject dispose destroys the user handlers: a destroying emission stops.
                owner.response.disconnect_all();
                owner.close.disconnect_all();
                owner.close_after.disconnect_all();
            }
        })?;
        owner.0.destroy_handler.set(Some(handler));
        if use_header_bar {
            let weak = Rc::downgrade(&owner.0);
            let handler = owner.window().connect_changed(move |change| {
                if change.kind == crate::window::WindowChangeKind::DefaultButton {
                    if let Some(inner) = weak.upgrade() {
                        let dialog = DialogWindow(inner);
                        let result = dialog.update_suggested_actions();
                        dialog.record(result);
                    }
                }
            });
            owner.0.default_handler.set(Some(handler));
        }
        owner.install_close_inputs()?;
        Ok(owner)
    }

    fn record(&self, result: Result<(), DialogWindowError>) {
        if let Err(error) = result {
            self.0.error.replace(Some(error));
        }
    }

    fn install_close_inputs(&self) -> Result<(), DialogWindowError> {
        let weak = Rc::downgrade(&self.0);
        let handler = self.window().widget().connect_specific_event(
            crate::widget::WidgetEventKind::Delete,
            move |_| {
                let Some(inner) = weak.upgrade() else {
                    return false;
                };
                let dialog = DialogWindow(inner);
                let result = dialog.response(ResponseId::DELETE_EVENT);
                let failed = result.is_err();
                dialog.record(result);
                failed
            },
        )?;
        self.0.delete_handler.set(Some(handler));
        // Window dispatch first offers the key to accelerators and its focused
        // child. A target-phase controller would steal Escape from that child.
        let controller = crate::event_controller::EventController::with_class(
            &self.window().widget(),
            Rc::new(DialogCloseKeys(Rc::downgrade(&self.0))),
        )
        .map_err(window_error)?;
        self.0.key_controller.replace(Some(controller.clone()));
        controller.set_event_mask(crate::gdk_event::GdkEventMask::KEY_PRESS);
        controller
            .set_propagation_phase(crate::event_controller::PropagationPhase::Bubble)
            .map_err(window_error)?;
        // Escape is GtkDialog's "close" binding, run after the bubble controllers.
        controller.run_as_class_handler(crate::event_controller::ClassHandlerSlot::AfterChainUp);
        Ok(())
    }

    pub fn new_with_buttons(
        title: Option<&str>,
        use_header_bar: bool,
        buttons: &[(&str, ResponseId)],
    ) -> Result<Self, DialogWindowError> {
        let dialog = Self::new(title, use_header_bar)?;
        dialog.add_buttons(buttons)?;
        Ok(dialog)
    }

    pub fn window(&self) -> crate::window::Window {
        self.0.window.clone()
    }

    pub fn model(&self) -> Dialog {
        self.0.model.clone()
    }

    pub fn get_action_area(&self) -> crate::widget_box::WidgetBox {
        self.0.actions.clone()
    }

    /// The GtkButtonBox behind the action area, for its layout-style.
    pub fn get_action_button_box(&self) -> crate::button_box::ButtonBox {
        self.0.button_box.clone()
    }

    /// The dialog vbox holding the content area and the end-packed action area.
    pub fn get_vbox(&self) -> crate::widget_box::WidgetBox {
        self.0.body.clone()
    }

    pub fn get_content_area(&self) -> crate::widget_box::WidgetBox {
        self.0.content.clone()
    }

    pub fn get_header_bar(&self) -> Option<crate::header_bar::HeaderBar> {
        self.0.header.clone()
    }

    pub fn use_header_bar(&self) -> bool {
        self.0.header.is_some()
    }

    fn action_parent(&self) -> WidgetState {
        self.0.header.as_ref().map_or_else(
            || self.0.actions.widget(),
            crate::header_bar::HeaderBar::widget,
        )
    }

    /// GTK finds action widgets among the action area's children, so a destroyed or
    /// reparented widget no longer answers for its response.
    fn is_admitted(&self, item: &WindowAction) -> bool {
        let widget = item.object.widget_state();
        let parent = self.action_parent();
        !widget.is_destroyed()
            && widget
                .container_parent()
                .is_some_and(|current| current.shares_state_with(&parent))
    }

    fn admitted_items(&self) -> Vec<Rc<WindowAction>> {
        let items = self.0.items.borrow().clone();
        items
            .into_iter()
            .filter(|item| self.is_admitted(item))
            .collect()
    }

    /// Packs the widget into the action area (or header bar) and routes its activation to the
    /// response; visibility and default eligibility are left as the caller set them.
    pub fn add_action_widget(
        &self,
        object: OwnedWidget,
        response: ResponseId,
    ) -> Result<(), DialogWindowError> {
        let admitted = self.admitted_items();
        *self.0.items.borrow_mut() = admitted;
        let widget = object.widget_state();
        if widget.has_container_parent() {
            return Err(WidgetError::AlreadyParented.into());
        }
        self.route_action_widget(&object, response)?;
        if let (Some(header), Some(group)) = (&self.0.header, &self.0.header_size_group) {
            let child = header.pack_end(&object).map_err(window_error)?;
            group.add_widget(&widget).map_err(window_error)?;
            let pack = if response == ResponseId::CANCEL || response == ResponseId::HELP {
                crate::header_bar::HeaderBarPack::Start
            } else {
                crate::header_bar::HeaderBarPack::End
            };
            header.set_child_pack(child, pack).map_err(window_error)?;
            if response == ResponseId::CANCEL || response == ResponseId::CLOSE {
                header.set_show_close_button(false);
            }
            self.update_suggested_actions()?;
        } else {
            // GTK packs action children unexpanded and filled; Help is a secondary child.
            let child = self
                .0
                .actions
                .pack_start(object, false, true, 0)
                .map_err(window_error)?;
            if response == ResponseId::HELP {
                self.0
                    .button_box
                    .set_child_secondary(child, true)
                    .map_err(window_error)?;
            }
        }
        Ok(())
    }

    /// The action-widgets element for a widget the definition already placed: it gets the
    /// response and activation routing; a Help child of the action area becomes secondary.
    pub(crate) fn register_action_widget(
        &self,
        object: OwnedWidget,
        response: ResponseId,
    ) -> Result<(), DialogWindowError> {
        let admitted = self.admitted_items();
        *self.0.items.borrow_mut() = admitted;
        self.route_action_widget(&object, response)?;
        let widget = object.widget_state();
        let child = self
            .0
            .actions
            .snapshot()
            .children
            .iter()
            .find(|child| child.widget.shares_state_with(&widget))
            .map(|child| child.id);
        if let (Some(child), true) = (child, response == ResponseId::HELP) {
            self.0
                .button_box
                .set_child_secondary(child, true)
                .map_err(window_error)?;
        }
        Ok(())
    }

    // Routes the widget's activation to its response and records it as an action item.
    fn route_action_widget(
        &self,
        object: &OwnedWidget,
        response: ResponseId,
    ) -> Result<(), DialogWindowError> {
        let widget = object.widget_state();
        let weak = Rc::downgrade(&self.0);
        let target = widget.downgrade();
        let activation = object
            .connect_action_activation(Rc::new(move || {
                let (Some(inner), Some(target)) = (weak.upgrade(), target.upgrade()) else {
                    return;
                };
                let dialog = DialogWindow(inner);
                if let Some(response) = dialog.get_response_for_widget(&target) {
                    let result = dialog.response(response);
                    dialog.record(result);
                }
            }))
            .map_err(window_error)?;
        let alignment = if self.use_header_bar() {
            crate::widget_layout::WidgetAlignment::Center
        } else {
            crate::widget_layout::WidgetAlignment::Baseline
        };
        widget
            .set_alignment(crate::widget_layout::WidgetLayoutAxis::Vertical, alignment)
            .map_err(window_error)?;
        self.0.items.borrow_mut().push(Rc::new(WindowAction {
            object: object.clone(),
            response,
            _activation: activation,
        }));
        Ok(())
    }

    /// Adds a mnemonic Button that can be the default.
    pub fn add_button(
        &self,
        label: &str,
        response: ResponseId,
    ) -> Result<crate::widget::Button, DialogWindowError> {
        validate_text(Some(label))?;
        let button = crate::widget::Button::new_with_mnemonic(label);
        button.widget().set_can_default(true)?;
        button.widget().show()?;
        self.add_action_widget(OwnedWidget::new(button.clone()), response)?;
        Ok(button)
    }

    pub fn add_buttons(
        &self,
        buttons: &[(&str, ResponseId)],
    ) -> Result<Vec<crate::widget::Button>, DialogWindowError> {
        buttons
            .iter()
            .map(|(label, response)| self.add_button(label, *response))
            .collect()
    }

    /// The response list ends at the first NONE, as in the C varargs form. As in GTK, nothing
    /// changes unless the dialog screen's gtk-alternative-button-order setting is true.
    pub fn set_alternative_button_order(
        &self,
        responses: &[ResponseId],
    ) -> Result<(), DialogWindowError> {
        if !self.alternative_button_order()? {
            return Ok(());
        }
        let end = responses
            .iter()
            .position(|response| *response == ResponseId::NONE)
            .unwrap_or(responses.len());
        self.set_alternative_button_order_from_array(&responses[..end])
    }

    /// Applies only when the screen's gtk-alternative-button-order is true. Moves each listed
    /// response's widget to its index in the action Box; missing responses are skipped.
    pub fn set_alternative_button_order_from_array(
        &self,
        responses: &[ResponseId],
    ) -> Result<(), DialogWindowError> {
        if self.use_header_bar() || !self.alternative_button_order()? {
            return Ok(());
        }
        for (position, response) in responses.iter().copied().enumerate() {
            let widgets: Vec<WidgetState> = self
                .admitted_items()
                .iter()
                .filter(|item| item.response == response)
                .map(|item| item.object.widget_state())
                .collect();
            let snapshot = self.0.actions.snapshot();
            let is_center = |child: &crate::widget_box::WidgetBoxChildSnapshot| {
                Some(child.id) == snapshot.center
            };
            let packed = |pack| {
                move |child: &&crate::widget_box::WidgetBoxChildSnapshot| {
                    !is_center(child) && child.packing.pack == pack
                }
            };
            let child = snapshot
                .children
                .iter()
                .filter(packed(crate::widget_box::WidgetBoxPack::Start))
                .chain(
                    snapshot
                        .children
                        .iter()
                        .rev()
                        .filter(packed(crate::widget_box::WidgetBoxPack::End)),
                )
                .chain(snapshot.children.iter().filter(|child| is_center(child)))
                .find(|child| {
                    widgets
                        .iter()
                        .any(|widget| child.widget.shares_state_with(widget))
                })
                .map(|child| child.id);
            if let Some(child) = child {
                self.0
                    .actions
                    .reorder_child(child, position as i32)
                    .map_err(window_error)?;
            }
        }
        Ok(())
    }

    /// gtk_alternative_dialog_button_order for the dialog's screen: its bound Settings, else
    /// its native screen, else the environment's default screen, else the GtkSettings default.
    fn alternative_button_order(&self) -> Result<bool, DialogWindowError> {
        let widget = self.0.window.widget();
        if let Some(settings) = widget.bound_settings()? {
            return Ok(crate::dialog_actions::settings_alternative_button_order(
                &settings,
            ));
        }
        let screen = match widget.bound_native_screen().map_err(window_error)? {
            Some(screen) => Some(screen),
            None => self.0.window.environment().default_screen(),
        };
        Ok(crate::dialog_actions::alternative_dialog_button_order(
            screen.as_ref(),
        ))
    }

    /// Header-bar children that are or own the default get the suggested-action style.
    fn update_suggested_actions(&self) -> Result<(), DialogWindowError> {
        let Some(header) = &self.0.header else {
            return Ok(());
        };
        let parent = header.widget();
        for child in &header.snapshot().children {
            let widget = &child.body.widget;
            if widget.is_destroyed()
                || !widget
                    .container_parent()
                    .is_some_and(|current| current.shares_state_with(&parent))
            {
                continue;
            }
            let context = widget.get_style_context().map_err(window_error)?;
            if widget.has_default() || context.has_class("default") {
                context
                    .add_class("suggested-action")
                    .map_err(window_error)?;
            } else {
                context.remove_class("suggested-action");
            }
        }
        Ok(())
    }

    pub fn get_response_for_widget(&self, widget: &WidgetState) -> Option<ResponseId> {
        self.admitted_items()
            .iter()
            .find(|item| item.object.widget_state().shares_state_with(widget))
            .map(|item| item.response)
    }

    /// gtk_dialog_get_widget_for_response: the first action child, in the action area's child
    /// order (which the alternative button order rearranges), with the response.
    pub fn get_widget_for_response(&self, response: ResponseId) -> Option<OwnedWidget> {
        let items = self.admitted_items();
        let answering = |widget: &WidgetState| {
            items
                .iter()
                .find(|item| {
                    item.response == response
                        && item.object.widget_state().shares_state_with(widget)
                })
                .map(|item| item.object.clone())
        };
        if self.0.header.is_none() {
            return self
                .0
                .actions
                .snapshot()
                .children
                .iter()
                .find_map(|child| answering(&child.widget));
        }
        items
            .iter()
            .find(|item| item.response == response)
            .map(|item| item.object.clone())
    }

    pub fn set_response_sensitive(
        &self,
        response: ResponseId,
        sensitive: bool,
    ) -> Result<(), DialogWindowError> {
        for item in self.admitted_items() {
            if item.response == response {
                item.object.widget_state().set_sensitive(sensitive)?;
            }
        }
        Ok(())
    }

    pub fn set_default_response(&self, response: ResponseId) -> Result<(), DialogWindowError> {
        if let Some(object) = self.get_widget_for_response(response) {
            self.0
                .window
                .set_default_widget(Some(&object))
                .map_err(window_error)?;
        }
        self.update_suggested_actions()
    }

    pub fn response(&self, response: ResponseId) -> Result<(), DialogWindowError> {
        self.response_inner(response, None)
    }

    pub(crate) fn response_if_revision(
        &self,
        response: ResponseId,
        request: DialogResponseRevision,
    ) -> Result<(), DialogWindowError> {
        self.response_inner(response, Some(request))
    }

    /// A response guard returning true defers the response and keeps the pending request;
    /// otherwise the request completes, observers run, then the class handler.
    fn response_inner(
        &self,
        response: ResponseId,
        request: Option<DialogResponseRevision>,
    ) -> Result<(), DialogWindowError> {
        let current = self.0.model.response_revision();
        if request.is_some_and(|request| request != current) {
            return Err(DialogError::StaleRequest.into());
        }
        let event = (self.clone(), response);
        if self.0.response_guards.emit_first_some(&event).is_some() {
            return Ok(());
        }
        if self.window().widget().is_destroyed() {
            return Err(DialogWindowError::Stale);
        }
        self.0.model.respond_if_revision(response, current)?;
        self.0.response.emit(&event);
        self.0.class.response(self, response)
    }

    /// Ordinary close handlers, the class close action, then after handlers; a stop or the
    /// window's destruction ends the sequence.
    pub fn close(&self) -> Result<(), DialogWindowError> {
        let ordinary = self.0.close.snapshot_ids();
        let after = self.0.close_after.snapshot_ids();
        let request = DialogCloseRequest {
            dialog: self.clone(),
            stopped: Cell::new(false),
        };
        let stopped = || request.stopped.get() || self.window().widget().is_destroyed();
        self.0
            .close
            .emit_in(&request, &ordinary, |_, ()| false, stopped);
        if !stopped() {
            self.0.class.close(self)?;
        }
        if !stopped() {
            self.0
                .close_after
                .emit_in(&request, &after, |_, ()| false, stopped);
        }
        Ok(())
    }

    pub fn close_default(&self) -> Result<(), DialogWindowError> {
        self.window()
            .close_attached()
            .map(drop)
            .map_err(window_error)
    }

    fn check_run_native(
        &self,
        native: &crate::window::WindowNative,
    ) -> Result<(), DialogWindowError> {
        let window = self.window();
        window.widget().ensure_live()?;
        let expected = native.native_window();
        if native.owner().owner_id() != window.owner_id()
            || expected.is_destroyed()
            || window.widget().get_window().is_none_or(|current| {
                current.native_window() != expected.native_window()
                    || current.get_display() != expected.get_display()
            })
        {
            return Err(DialogWindowError::Stale);
        }
        Ok(())
    }

    fn install_run_observers(
        &self,
        state: &Rc<RunState>,
    ) -> Result<RunObservers, DialogWindowError> {
        let widget = self.window().widget();
        let mut observers = RunObservers {
            dialog: self.clone(),
            response: None,
            delete: None,
            base: None,
            mapping: None,
            unmap: None,
        };
        let run = state.clone();
        observers.response = Some(self.connect_response(move |(_, value)| {
            run.response.set(*value);
            run.end();
        }));
        let run = state.clone();
        observers.delete = Some(widget.connect_specific_event(
            crate::widget::WidgetEventKind::Delete,
            move |_| {
                run.end();
                true
            },
        )?);
        let run = state.clone();
        observers.base = Some(widget.connect_changed(move |change| match change {
            WidgetChange::Destroyed => run.end(),
            WidgetChange::Visible(change) if !change.current => {
                run.hidden.set(true);
                run.end();
            }
            _ => {}
        })?);
        let run = state.clone();
        observers.mapping = Some(widget.connect_mapping_changed(move |change| {
            if !change.current {
                run.end();
            }
        })?);
        let run = state.clone();
        observers.unmap = Some(widget.connect_native_lifecycle(
            crate::widget::WidgetNativeLifecycleKind::Unmap,
            false,
            move |_| run.end(),
        )?);
        Ok(observers)
    }

    /// Nested loop until a response, delete, hide, unmap or destruction (NONE); the adapter must
    /// be this dialog's, and modality set here is restored and a hidden window unmapped after.
    pub fn run(
        &self,
        native: &crate::window::WindowNative,
        events: &crate::context::EventRuntime,
        main_loop: &crate::context::MainLoop,
    ) -> Result<ResponseId, DialogWindowError> {
        self.check_run_native(native)?;
        if !main_loop.context().shares_context(&events.context()) {
            return Err(DialogWindowError::InvalidValue);
        }
        let nested = main_loop.enter_nested().map_err(window_error)?;
        let state = Rc::new(RunState {
            active: Cell::new(true),
            response: Cell::new(ResponseId::NONE),
            hidden: Cell::new(false),
            modal_attempted: Cell::new(false),
            phase: RefCell::new(None),
        });
        // GTK order: modality and show come first; response, unmap, delete and destroy
        // handlers are connected only around the nested loop itself.
        let result = self
            .run_phases(native, events, &nested, &state)
            .and_then(|()| {
                if self.window().widget().is_destroyed() {
                    return Ok(());
                }
                let observers = self.install_run_observers(&state)?;
                let looped = nested.run_while(&state.active).map_err(window_error);
                drop(observers);
                looped
            });
        let widget = self.window().widget();
        let mut cleanup = Ok(None);
        if !widget.is_destroyed()
            && state.hidden.get()
            && !widget.is_visible()
            && widget.get_mapped()
        {
            let widget = widget.clone();
            cleanup = drive(&nested, None, async move {
                widget.unmap().await.map(drop).map_err(window_error)
            });
        }
        if !widget.is_destroyed() && state.modal_attempted.get() {
            let adapter = native.clone();
            let restored = drive(&nested, None, async move {
                adapter.set_modal(false).await.map_err(window_error)
            });
            cleanup = cleanup.and(restored);
        }
        result?;
        cleanup?;
        Ok(state.response.get())
    }

    fn run_phases(
        &self,
        native: &crate::window::WindowNative,
        events: &crate::context::EventRuntime,
        nested: &NestedMainLoop,
        state: &Rc<RunState>,
    ) -> Result<(), DialogWindowError> {
        let adapter = native.clone();
        let Some(modal_before) = drive(nested, Some(state), async move {
            adapter.get_modal().await.map_err(window_error)
        })?
        else {
            return Ok(());
        };
        self.check_run_native(native)?;
        self.window().widget().realize().map_err(window_error)?;
        let owner = self.window();
        let source = native.native_window();
        let runtime = events.clone();
        let registration = drive(nested, Some(state), async move {
            let identity = crate::gdk_device::GdkDeviceWindow::new(
                &source.get_display(),
                u64::from(source.native_window().id()),
            )
            .map_err(window_error)?;
            match runtime.event_coordinates().window_widget(&identity) {
                Some(widget) if widget.shares_state_with(&owner.widget()) => {
                    owner
                        .set_decoration_runtime(&runtime)
                        .map_err(window_error)?;
                    source.bind_device_policy_context(Some(&runtime.context()));
                    Ok(())
                }
                Some(_) => Err(DialogWindowError::Stale),
                None => runtime
                    .register_native_window(&source, &owner.widget())
                    .await
                    .map_err(window_error),
            }
        })?;
        if registration.is_none() || !state.active.get() {
            return Ok(());
        }
        self.check_run_native(native)?;
        if !modal_before {
            let adapter = native.clone();
            let attempted = state.clone();
            let write = drive(nested, Some(state), async move {
                attempted.modal_attempted.set(true);
                adapter.set_modal(true).await.map_err(window_error)
            })?;
            if write.is_none() || !state.active.get() {
                return Ok(());
            }
            self.check_run_native(native)?;
        }
        let shown = !self.window().widget().is_visible();
        if shown {
            self.window().widget().show()?;
            if !state.active.get() {
                return Ok(());
            }
            self.check_run_native(native)?;
            let widget = self.window().widget();
            let mapping = drive(nested, Some(state), async move {
                widget.map().await.map(drop).map_err(window_error)
            })?;
            if mapping.is_none() || !state.active.get() {
                return Ok(());
            }
            self.check_run_native(native)?;
        }
        let widget = self.window().widget();
        if widget.get_mapped()
            && widget.is_effectively_sensitive()
            && !self.window().get_group().has_grab(&widget)
        {
            return Err(DialogWindowError::Source(
                "modal input grab was not established".to_owned(),
            ));
        }
        Ok(())
    }

    /// gtk_dialog_run through the environment's native services: the dialog realizes itself
    /// and a fresh nested loop on their event context runs it as run does.
    pub fn run_default(&self) -> Result<ResponseId, DialogWindowError> {
        let window = self.window();
        let services = window
            .environment()
            .native_services()
            .ok_or(DialogWindowError::InvalidValue)?;
        window.widget().realize().map_err(window_error)?;
        let native = window.native_adapter().ok_or(DialogWindowError::Stale)?;
        let main_loop = crate::context::MainLoop::new(services.events.context());
        self.run(&native, &services.events, &main_loop)
    }

    pub fn response_async(&self, modal: bool) -> Result<ResponseFuture, DialogWindowError> {
        Ok(self.0.model.response_async(modal)?)
    }

    // Embedded chooser validation must defer acceptance before completing the
    // response future or notifying applications. True retains the pending reply.
    pub(crate) fn connect_response_guard(
        &self,
        callback: impl Fn(&(DialogWindow, ResponseId)) -> bool + 'static,
    ) -> HandlerId {
        self.0
            .response_guards
            .connect(move |request| callback(request).then_some(()))
    }

    pub fn connect_response(
        &self,
        callback: impl Fn(&(DialogWindow, ResponseId)) + 'static,
    ) -> HandlerId {
        self.0.response.connect(callback)
    }

    pub fn connect_response_after(
        &self,
        callback: impl Fn(&(DialogWindow, ResponseId)) + 'static,
    ) -> HandlerId {
        self.0.response.connect_after(callback)
    }

    pub fn connect_close(&self, callback: impl Fn(&DialogWindow) + 'static) -> HandlerId {
        self.0
            .close
            .connect(move |request| callback(&request.dialog))
    }

    pub fn connect_close_phase(
        &self,
        after: bool,
        callback: impl Fn(&DialogCloseRequest) + 'static,
    ) -> HandlerId {
        if after {
            self.0.close_after.connect(callback)
        } else {
            self.0.close.connect(callback)
        }
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.response_guards.disconnect(handler)
            || self.0.response.disconnect(handler)
            || self.0.close.disconnect(handler)
            || self.0.close_after.disconnect(handler)
    }

    /// Returns the last failure of a signal-driven response or style update.
    pub fn take_error(&self) -> Option<DialogWindowError> {
        self.0.error.borrow_mut().take()
    }
}

struct DialogCloseKeys(Weak<DialogWindowInner>);

impl crate::event_controller::EventControllerClass for DialogCloseKeys {
    fn handle_event(
        &self,
        _controller: &crate::event_controller::EventController,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<bool, crate::event_controller::ControllerError> {
        if event.get_event_type() != crate::gdk_event::GdkEventType::KeyPress
            || event.get_keyval() != Some(crate::keysym::keyval_from_name("Escape"))
        {
            return Ok(false);
        }
        let modifiers = event.get_state().unwrap_or(0)
            & crate::accelerator::ACCEL_MODIFIER_MASK
            & !(crate::accelerator::ACCEL_LOCK | crate::accelerator::ACCEL_MOD2);
        if modifiers != 0 {
            return Ok(false);
        }
        let Some(inner) = self.0.upgrade() else {
            return Ok(false);
        };
        let dialog = DialogWindow(inner);
        let result = dialog.close();
        dialog.record(result);
        Ok(true)
    }
}

pub trait NativeDialogClass {
    fn show(&self, dialog: &NativeDialog) -> Result<(), DialogWindowError> {
        dialog.window().widget().set_visible(true)?;
        Ok(())
    }

    fn hide(&self, dialog: &NativeDialog) -> Result<(), DialogWindowError> {
        dialog.window().widget().set_visible(false)?;
        Ok(())
    }

    fn response(
        &self,
        _dialog: &NativeDialog,
        _response: ResponseId,
    ) -> Result<(), DialogWindowError> {
        Ok(())
    }
}

struct DefaultNativeDialogClass;

impl NativeDialogClass for DefaultNativeDialogClass {}

#[derive(Clone)]
pub enum NativeDialogValue {
    Text(Option<String>),
    Bool(bool),
    Window(Option<crate::window::Window>),
}

struct NativeDialogRun {
    active: Cell<bool>,
    response: Cell<ResponseId>,
}

struct NativeInner {
    window: crate::window::Window,
    model: Dialog,
    class: Rc<dyn NativeDialogClass>,
    visible: Cell<bool>,
    modal: Cell<bool>,
    modal_grab: RefCell<Option<(crate::window_group::WindowGroup, OwnerId)>>,
    error: RefCell<Option<DialogWindowError>>,
    destroyed: Cell<bool>,
    run: RefCell<Option<Rc<NativeDialogRun>>>,
    base_hook: Cell<Option<HandlerId>>,
    response: Signal<(NativeDialog, ResponseId)>,
    notify: Signal<&'static str>,
}

impl Drop for NativeInner {
    fn drop(&mut self) {
        if let Some(handler) = self.base_hook.take() {
            self.window.widget().disconnect_changed(handler);
        }
        if let Some((group, token)) = self.modal_grab.get_mut().take() {
            group.remove_owned_grab(token);
        }
        self.model.destroy();
    }
}

/// Portable native-dialog fallback over an ordinary Window; modality is a WindowGroup grab.
#[derive(Clone)]
pub struct NativeDialog(Rc<NativeInner>);

impl NativeDialog {
    pub fn new(window: crate::window::Window) -> Self {
        Self::with_class(window, Rc::new(DefaultNativeDialogClass))
    }

    pub fn with_class(window: crate::window::Window, class: Rc<dyn NativeDialogClass>) -> Self {
        let dialog = Self(Rc::new(NativeInner {
            window,
            model: Dialog::new(),
            class,
            visible: Cell::new(false),
            modal: Cell::new(false),
            modal_grab: RefCell::new(None),
            error: RefCell::new(None),
            destroyed: Cell::new(false),
            run: RefCell::new(None),
            base_hook: Cell::new(None),
            response: Signal::new(),
            notify: Signal::new(),
        }));
        let weak = Rc::downgrade(&dialog.0);
        let hook = dialog.window().widget().connect_changed(move |change| {
            let Some(owner) = weak.upgrade() else { return };
            let dialog = NativeDialog(owner);
            match change {
                WidgetChange::Destroyed => {
                    dialog.end_run();
                    dialog.0.destroyed.set(true);
                    dialog.0.visible.set(false);
                    dialog.retire_modal_grab();
                    dialog.0.model.destroy();
                }
                WidgetChange::Visible(_) => {
                    if let Err(error) = dialog.synchronize_modal_grab() {
                        dialog.0.error.replace(Some(error));
                    }
                }
                _ => {}
            }
        });
        match hook {
            Ok(handler) => dialog.0.base_hook.set(Some(handler)),
            Err(_) => {
                dialog.0.destroyed.set(true);
                dialog.0.model.destroy();
            }
        }
        dialog
    }

    pub fn window(&self) -> crate::window::Window {
        self.0.window.clone()
    }

    pub fn get_title(&self) -> Option<std::sync::Arc<str>> {
        self.window().title()
    }

    pub fn get_modal(&self) -> bool {
        self.0.modal.get()
    }

    pub fn get_visible(&self) -> bool {
        self.0.visible.get()
    }

    pub fn get_transient_for(&self) -> Option<crate::window::Window> {
        self.window().transient_for()
    }

    fn end_run(&self) {
        if let Some(state) = self.0.run.borrow().as_ref() {
            state.active.set(false);
        }
    }

    fn live(&self) -> Result<(), DialogWindowError> {
        if self.0.destroyed.get() {
            Err(DialogError::Destroyed.into())
        } else {
            Ok(())
        }
    }

    pub fn set_title(&self, title: Option<&str>) -> Result<(), DialogWindowError> {
        self.live()?;
        self.window().set_title(title).map_err(window_error)?;
        self.0.notify.emit(&"title");
        Ok(())
    }

    pub fn set_modal(&self, modal: bool) -> Result<(), DialogWindowError> {
        self.live()?;
        if self.0.modal.replace(modal) == modal {
            return Ok(());
        }
        self.synchronize_modal_grab()?;
        self.0.notify.emit(&"modal");
        Ok(())
    }

    fn retire_modal_grab(&self) {
        let retired = self.0.modal_grab.borrow_mut().take();
        if let Some((group, token)) = retired {
            group.remove_owned_grab(token);
        }
    }

    fn wants_modal_grab(&self) -> bool {
        let widget = self.window().widget();
        self.0.modal.get()
            && self.0.visible.get()
            && !self.0.destroyed.get()
            && widget.is_visible()
            && !widget.is_destroyed()
    }

    /// Holds a WindowGroup input grab while modal and visible, separate from native WM hints;
    /// retiring removes only this dialog's own grab token.
    pub fn synchronize_modal_grab(&self) -> Result<(), DialogWindowError> {
        if !self.wants_modal_grab() {
            self.retire_modal_grab();
            return Ok(());
        }
        let group = self.window().get_group();
        let held = self
            .0
            .modal_grab
            .borrow()
            .as_ref()
            .is_some_and(|(current, token)| {
                current.same_group(&group) && current.has_owned_grab(*token)
            });
        if held {
            return Ok(());
        }
        self.retire_modal_grab();
        let token = group
            .add_owned_grab(&OwnedWidget::new(self.window()))
            .map_err(DialogWindowError::Group)?;
        let Some(token) = token else { return Ok(()) };
        // A grab callback may have changed the policy or installed a newer grab.
        if !self.wants_modal_grab() || self.0.modal_grab.borrow().is_some() {
            group.remove_owned_grab(token);
        } else {
            *self.0.modal_grab.borrow_mut() = Some((group, token));
        }
        Ok(())
    }

    pub fn take_error(&self) -> Option<DialogWindowError> {
        self.0.error.borrow_mut().take()
    }

    pub fn get_property(&self, name: &str) -> Result<NativeDialogValue, DialogWindowError> {
        match name {
            "title" => Ok(NativeDialogValue::Text(
                self.get_title().map(|text| text.to_string()),
            )),
            "modal" => Ok(NativeDialogValue::Bool(self.get_modal())),
            "visible" => Ok(NativeDialogValue::Bool(self.get_visible())),
            "transient-for" => Ok(NativeDialogValue::Window(self.get_transient_for())),
            _ => Err(DialogWindowError::InvalidValue),
        }
    }

    pub fn set_property(
        &self,
        name: &str,
        value: NativeDialogValue,
    ) -> Result<(), DialogWindowError> {
        match (name, value) {
            ("title", NativeDialogValue::Text(title)) => self.set_title(title.as_deref()),
            ("modal", NativeDialogValue::Bool(modal)) => self.set_modal(modal),
            ("visible", NativeDialogValue::Bool(visible)) => self.set_visible(visible),
            ("transient-for", NativeDialogValue::Window(parent)) => {
                self.set_transient_for(parent.as_ref())
            }
            _ => Err(DialogWindowError::InvalidValue),
        }
    }

    pub fn set_transient_for(
        &self,
        parent: Option<&crate::window::Window>,
    ) -> Result<(), DialogWindowError> {
        self.live()?;
        // transient-for is explicit-notify: an equal parent is silent.
        let same = match (self.get_transient_for(), parent) {
            (None, None) => true,
            (Some(current), Some(parent)) => current.widget().shares_state_with(&parent.widget()),
            _ => false,
        };
        if same {
            return Ok(());
        }
        self.window()
            .set_transient_for(parent)
            .map_err(window_error)?;
        self.0.notify.emit(&"transient-for");
        Ok(())
    }

    pub fn show(&self) -> Result<(), DialogWindowError> {
        self.set_visible(true)
    }

    pub fn hide(&self) -> Result<(), DialogWindowError> {
        self.set_visible(false)
    }

    /// A failed class presentation reverts the flag and drops the modal grab.
    fn set_visible(&self, visible: bool) -> Result<(), DialogWindowError> {
        self.live()?;
        if self.0.visible.replace(visible) == visible {
            return Ok(());
        }
        let result = if visible {
            self.0.class.show(self)
        } else {
            self.0.class.hide(self)
        };
        if self.0.destroyed.get() {
            return result;
        }
        if let Err(error) = result {
            self.0.visible.set(!visible);
            self.retire_modal_grab();
            return Err(error);
        }
        if !visible {
            self.end_run();
        }
        self.synchronize_modal_grab()?;
        self.0.notify.emit(&"visible");
        Ok(())
    }

    pub fn response(&self, response: ResponseId) -> Result<(), DialogWindowError> {
        self.live()?;
        self.hide()?;
        self.0.model.respond(response)?;
        self.0.response.emit(&(self.clone(), response));
        self.0.class.response(self, response)
    }

    pub fn response_async(&self) -> Result<ResponseFuture, DialogWindowError> {
        let future = self.0.model.response_async(self.get_modal())?;
        self.show()?;
        Ok(future)
    }

    /// Dispatches the owning loop until response, hide or destruction; the dialog must start
    /// hidden and idle. Modality set here is restored afterwards.
    pub fn run(
        &self,
        main_loop: &crate::context::MainLoop,
    ) -> Result<ResponseId, DialogWindowError> {
        if self.0.destroyed.get() || self.window().widget().is_destroyed() {
            return Err(DialogError::Destroyed.into());
        }
        if self.get_visible() || self.0.run.borrow().is_some() {
            return Err(DialogError::AlreadyPending.into());
        }
        let nested = main_loop.enter_nested().map_err(window_error)?;
        let state = Rc::new(NativeDialogRun {
            active: Cell::new(true),
            response: Cell::new(ResponseId::NONE),
        });
        self.0.run.replace(Some(state.clone()));
        let restore_modal = !self.get_modal();
        let completion = state.clone();
        let handler = self.connect_response(move |(_, response)| {
            completion.response.set(*response);
            completion.active.set(false);
        });
        let result = (|| {
            self.set_modal(true)?;
            if self.0.destroyed.get() {
                return Ok(ResponseId::NONE);
            }
            self.show()?;
            nested.run_while(&state.active).map_err(window_error)?;
            Ok(state.response.get())
        })();
        state.active.set(false);
        self.disconnect(handler);
        let owned = self
            .0
            .run
            .borrow()
            .as_ref()
            .is_some_and(|current| Rc::ptr_eq(current, &state));
        if owned {
            self.0.run.take();
        }
        let cleanup = if owned && restore_modal && !self.0.destroyed.get() {
            self.set_modal(false)
        } else {
            Ok(())
        };
        match (result, cleanup) {
            (Ok(response), cleanup) => cleanup.map(|()| response),
            (Err(error), cleanup) => {
                if let Err(cleanup) = cleanup {
                    self.0.error.replace(Some(cleanup));
                }
                Err(error)
            }
        }
    }

    pub fn destroy(&self) -> Result<(), DialogWindowError> {
        if self.0.destroyed.replace(true) {
            return Ok(());
        }
        self.end_run();
        self.retire_modal_grab();
        // gtk_native_dialog_dispose drops every handler, those pending in a running emission too.
        self.0.response.disconnect_all();
        self.0.notify.disconnect_all();
        let visible = self.0.visible.replace(false);
        self.0.model.destroy();
        let result = if visible {
            self.0.class.hide(self)
        } else {
            Ok(())
        };
        self.window().widget().destroy();
        result
    }

    pub fn connect_response(
        &self,
        callback: impl Fn(&(NativeDialog, ResponseId)) + 'static,
    ) -> HandlerId {
        self.0.response.connect(callback)
    }

    pub fn connect_notify(&self, callback: impl Fn(&&'static str) + 'static) -> HandlerId {
        self.0.notify.connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.response.disconnect(handler) || self.0.notify.disconnect(handler)
    }
}

pub use crate::info_bar::InfoBarMessageType as MessageType;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MessageButtons {
    None,
    Ok,
    Close,
    Cancel,
    YesNo,
    OkCancel,
}

#[derive(Clone)]
pub enum MessageValue {
    Text(Option<String>),
    Bool(bool),
    Type(MessageType),
    Buttons(MessageButtons),
    Image(Option<OwnedWidget>),
    Area(crate::widget_box::WidgetBox),
}

#[derive(Clone)]
pub struct MessageNotification {
    pub dialog: MessageDialog,
    pub name: &'static str,
}

struct MessageState {
    has_primary_markup: bool,
    has_secondary_text: bool,
    kind: MessageType,
    image: Option<OwnedWidget>,
    image_admission: Option<crate::widget_box::WidgetBoxChildId>,
}

struct MessageInner {
    dialog: DialogWindow,
    row: crate::widget_box::WidgetBox,
    area: crate::widget_box::WidgetBox,
    primary: crate::widget::Label,
    secondary: crate::widget::Label,
    buttons: MessageButtons,
    state: RefCell<MessageState>,
    notify: Signal<MessageNotification>,
}

#[derive(Clone)]
pub struct MessageDialog(Rc<MessageInner>);

impl crate::widget_object::WidgetObject for MessageDialog {
    fn widget_state(&self) -> WidgetState {
        self.0.dialog.window().widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        crate::widget_object::WidgetObject::show_all_children(&self.0.dialog)
    }
}

impl MessageDialog {
    pub fn new(
        parent: Option<&crate::window::Window>,
        kind: MessageType,
        buttons: MessageButtons,
        text: &str,
    ) -> Result<Self, DialogWindowError> {
        Self::with_flags(parent, DialogFlags::default(), kind, buttons, text)
    }

    /// gtk_message_dialog_new: the header bar flag is ignored (message dialogs never use one),
    /// the text is set, then transient parent, modal and destroy-with-parent are applied.
    pub fn with_flags(
        parent: Option<&crate::window::Window>,
        flags: DialogFlags,
        kind: MessageType,
        buttons: MessageButtons,
        text: &str,
    ) -> Result<Self, DialogWindowError> {
        let dialog = Self::with_settings(parent, kind, buttons, text, None)?;
        let window = dialog.dialog().window();
        if flags.modal {
            window.set_modal(true).map_err(window_error)?;
        }
        if flags.destroy_with_parent {
            window.set_destroy_with_parent(true);
        }
        Ok(dialog)
    }

    /// The GtkMessageDialog template: fixed-size, taskbar-skipping dialog; a header preference
    /// installs an empty 16 pixel titlebar box. Settings default to the parent's.
    pub fn with_settings(
        parent: Option<&crate::window::Window>,
        kind: MessageType,
        buttons: MessageButtons,
        text: &str,
        settings: Option<&crate::settings::Settings>,
    ) -> Result<Self, DialogWindowError> {
        use crate::widget_layout::{WidgetAlignment, WidgetLayoutAxis};
        validate_text(Some(text))?;
        let settings = match settings {
            Some(settings) => Some(settings.clone()),
            None => parent
                .map(|parent| parent.widget().bound_settings())
                .transpose()?
                .flatten(),
        };
        let environment = parent.map(crate::window::Window::environment);
        let dialog = DialogWindow::with_preferences(
            None,
            Some(false),
            environment.as_ref(),
            settings.as_ref(),
        )?;
        let window = dialog.window();
        window
            .widget()
            .set_constructed_type("GtkMessageDialog", "messagedialog");
        window.set_resizable(false);
        window.request_initial_hints(
            Some(crate::gdk_window::GdkWindowTypeHint::Dialog),
            Some(true),
        );
        window
            .widget()
            .get_style_context()
            .map_err(window_error)?
            .add_class(MESSAGE_DIALOG_STYLE_CLASS)
            .map_err(window_error)?;
        if dialog_header_preference(&window.widget())? {
            let titlebar =
                crate::widget_box::WidgetBox::new(crate::box_layout::BoxOrientation::Horizontal, 0);
            titlebar
                .widget()
                .set_size_request(-1, MESSAGE_TITLEBAR_HEIGHT)
                .map_err(window_error)?;
            titlebar.widget().set_visible(true)?;
            window
                .set_titlebar(Some(&OwnedWidget::new(titlebar)))
                .map_err(window_error)?;
        }
        window.set_transient_for(parent).map_err(window_error)?;
        // gtkmessagedialog.ui spaces the dialog vbox by 20 and init expands the action area;
        // the Rust content area is a vbox child, so it carries the same spacing.
        for vbox in [dialog.get_vbox(), dialog.get_content_area()] {
            vbox.set_spacing(MESSAGE_CONTENT_SPACING)
                .map_err(window_error)?;
        }
        dialog
            .get_action_button_box()
            .set_layout(crate::button_box::ButtonBoxStyle::Expand)
            .map_err(window_error)?;
        let row = crate::widget_box::WidgetBox::new(
            crate::box_layout::BoxOrientation::Horizontal,
            MESSAGE_ROW_SPACING,
        );
        row.widget()
            .set_margin_start(MESSAGE_ROW_MARGIN)
            .map_err(window_error)?;
        row.widget()
            .set_margin_end(MESSAGE_ROW_MARGIN)
            .map_err(window_error)?;
        let area = crate::widget_box::WidgetBox::new(
            crate::box_layout::BoxOrientation::Vertical,
            MESSAGE_AREA_SPACING,
        );
        let primary = crate::widget::Label::new(text);
        let secondary = crate::widget::Label::new("");
        for label in [&primary, &secondary] {
            label.set_line_wrap(true)?;
            label.set_selectable(true)?;
            label.set_max_width_chars(MESSAGE_LABEL_MAX_WIDTH_CHARS)?;
            let widget = label.widget();
            widget
                .set_alignment(WidgetLayoutAxis::Horizontal, WidgetAlignment::Center)
                .map_err(window_error)?;
            widget
                .set_alignment(WidgetLayoutAxis::Vertical, WidgetAlignment::Start)
                .map_err(window_error)?;
        }
        secondary
            .widget()
            .set_margin_bottom(MESSAGE_SECONDARY_MARGIN_BOTTOM)
            .map_err(window_error)?;
        secondary.widget().set_no_show_all(true)?;
        area.pack_start(OwnedWidget::new(primary.clone()), false, true, 0)
            .map_err(window_error)?;
        area.pack_start(OwnedWidget::new(secondary.clone()), true, true, 0)
            .map_err(window_error)?;
        row.pack_start(OwnedWidget::new(area.clone()), true, true, 0)
            .map_err(window_error)?;
        dialog
            .get_content_area()
            .pack_start(OwnedWidget::new(row.clone()), false, false, 0)
            .map_err(window_error)?;
        for widget in [primary.widget().clone(), area.widget(), row.widget()] {
            widget.set_visible(true)?;
        }
        // gtk_message_dialog_add_buttons: GTK insertion order, then the alternative order that
        // applies only when gtk-alternative-button-order is set.
        let actions: &[(&str, ResponseId)] = match buttons {
            MessageButtons::None => &[],
            MessageButtons::Ok => &[("_OK", ResponseId::OK)],
            MessageButtons::Close => &[("_Close", ResponseId::CLOSE)],
            MessageButtons::Cancel => &[("_Cancel", ResponseId::CANCEL)],
            MessageButtons::YesNo => &[("_No", ResponseId::NO), ("_Yes", ResponseId::YES)],
            MessageButtons::OkCancel => &[("_Cancel", ResponseId::CANCEL), ("_OK", ResponseId::OK)],
        };
        let translations = crate::localization::TranslationContext::new();
        for (label, response) in actions {
            let label = translations
                .translate(
                    Some(crate::localization::GTK_COMPAT_TRANSLATION_DOMAIN),
                    label,
                )
                .unwrap_or_else(|_| (*label).to_owned());
            dialog.add_button(&label, *response)?;
        }
        match buttons {
            MessageButtons::YesNo => {
                dialog.set_alternative_button_order(&[ResponseId::YES, ResponseId::NO])?
            }
            MessageButtons::OkCancel => {
                dialog.set_alternative_button_order(&[ResponseId::OK, ResponseId::CANCEL])?
            }
            _ => {}
        }
        // gtkmessagedialog.ui holds a hidden GtkImage before the message area; get_image and the
        // image property return it until set_image replaces it.
        let image = OwnedWidget::new(crate::image::Image::new());
        let image_admission = Self::admit_image(&row, &image)?;
        let dialog = Self(Rc::new(MessageInner {
            dialog,
            row,
            area,
            primary,
            secondary,
            buttons,
            state: RefCell::new(MessageState {
                has_primary_markup: false,
                has_secondary_text: false,
                kind: MessageType::Other,
                image: Some(image),
                image_admission: Some(image_admission),
            }),
            notify: Signal::new(),
        }));
        dialog.changed("buttons");
        dialog.set_message_type(kind)?;
        dialog.setup_primary_label_font()?;
        Ok(dialog)
    }

    pub fn new_with_markup(
        parent: Option<&crate::window::Window>,
        kind: MessageType,
        buttons: MessageButtons,
        markup: Option<&str>,
    ) -> Result<Self, DialogWindowError> {
        Self::with_markup_flags(parent, DialogFlags::default(), kind, buttons, markup)
    }

    /// gtk_message_dialog_new_with_markup: Rust callers pass finished markup and escape any text
    /// they interpolate, where the C varargs form escapes its printf arguments.
    pub fn with_markup_flags(
        parent: Option<&crate::window::Window>,
        flags: DialogFlags,
        kind: MessageType,
        buttons: MessageButtons,
        markup: Option<&str>,
    ) -> Result<Self, DialogWindowError> {
        validate_text(markup)?;
        let dialog = Self::with_flags(parent, flags, kind, buttons, "")?;
        if let Some(markup) = markup {
            dialog.set_markup(markup)?;
        }
        Ok(dialog)
    }

    pub fn dialog(&self) -> DialogWindow {
        self.0.dialog.clone()
    }

    pub fn get_message_area(&self) -> crate::widget_box::WidgetBox {
        self.0.area.clone()
    }

    /// The dialog's image; a destroyed dialog's template children are gone, as in GTK.
    pub fn get_image(&self) -> Option<OwnedWidget> {
        if self.is_destroyed() {
            return None;
        }
        self.0.state.borrow().image.clone()
    }

    fn is_destroyed(&self) -> bool {
        self.0.dialog.window().widget().is_destroyed()
    }

    /// Terminal destroy: a destroyed message dialog refuses every write.
    fn live(&self) -> Result<(), DialogWindowError> {
        if self.is_destroyed() {
            return Err(DialogWindowError::Stale);
        }
        Ok(())
    }

    /// Packs an image first in the message row, centered and top-aligned, as GTK's image.
    fn admit_image(
        row: &crate::widget_box::WidgetBox,
        image: &OwnedWidget,
    ) -> Result<crate::widget_box::WidgetBoxChildId, DialogWindowError> {
        use crate::widget_layout::{WidgetAlignment, WidgetLayoutAxis};
        let widget = image.widget_state();
        widget
            .set_alignment(WidgetLayoutAxis::Horizontal, WidgetAlignment::Center)
            .map_err(window_error)?;
        widget
            .set_alignment(WidgetLayoutAxis::Vertical, WidgetAlignment::Start)
            .map_err(window_error)?;
        let id = row
            .pack_start(image.clone(), false, false, 0)
            .map_err(window_error)?;
        row.reorder_child(id, 0).map_err(window_error)?;
        Ok(id)
    }

    pub fn primary_label(&self) -> crate::widget::Label {
        self.0.primary.clone()
    }

    pub fn secondary_label(&self) -> crate::widget::Label {
        self.0.secondary.clone()
    }

    fn changed(&self, name: &'static str) {
        self.0.notify.emit(&MessageNotification {
            dialog: self.clone(),
            name,
        });
    }

    /// Plain primary text is bold, and scaled up while secondary text is shown.
    fn setup_primary_label_font(&self) -> Result<(), DialogWindowError> {
        let (markup, secondary) = {
            let state = self.0.state.borrow();
            (state.has_primary_markup, state.has_secondary_text)
        };
        if markup {
            self.0.primary.set_attributes(None)?;
            return Ok(());
        }
        use crate::text_attributes::TextTagValue;
        let mut style = crate::text_attributes::TextTagStyle::default();
        style
            .set_property("weight", TextTagValue::I32(MESSAGE_PRIMARY_WEIGHT))
            .map_err(window_error)?;
        if secondary {
            style
                .set_property("scale", TextTagValue::F64(MESSAGE_PRIMARY_SECONDARY_SCALE))
                .map_err(window_error)?;
        }
        let attributes = crate::widget::LabelAttributes::new(&[crate::widget::LabelAttribute {
            start_byte: 0,
            end_byte: usize::MAX,
            style,
        }]);
        self.0.primary.set_attributes(Some(&attributes))?;
        Ok(())
    }

    /// gtk_message_dialog_set_text; the label of a destroyed dialog is gone, so the write is
    /// refused.
    pub fn set_text(&self, value: Option<&str>) -> Result<(), DialogWindowError> {
        validate_text(value)?;
        if self.0.primary.widget().is_destroyed() {
            return Err(DialogWindowError::Stale);
        }
        if self.0.state.borrow().has_primary_markup {
            self.0.primary.set_markup(value.unwrap_or(""))?;
        } else {
            self.0.primary.set_text(value.unwrap_or(""))?;
        }
        self.changed("text");
        Ok(())
    }

    pub fn set_markup(&self, markup: &str) -> Result<(), DialogWindowError> {
        validate_text(Some(markup))?;
        self.live()?;
        self.0.state.borrow_mut().has_primary_markup = true;
        self.0.primary.set_markup(markup)?;
        Ok(())
    }

    pub fn set_use_markup(&self, enabled: bool) -> Result<(), DialogWindowError> {
        self.live()?;
        let changed = self.0.state.borrow().has_primary_markup != enabled;
        if changed {
            self.0.state.borrow_mut().has_primary_markup = enabled;
            self.0.primary.set_use_markup(enabled)?;
            self.changed("use-markup");
        }
        self.setup_primary_label_font()
    }

    pub fn set_secondary_use_markup(&self, enabled: bool) -> Result<(), DialogWindowError> {
        self.live()?;
        if self.0.secondary.use_markup() != enabled {
            self.0.secondary.set_use_markup(enabled)?;
            self.changed("secondary-use-markup");
        }
        Ok(())
    }

    fn format_secondary(&self, value: Option<&str>, markup: bool) -> Result<(), DialogWindowError> {
        validate_text(value)?;
        self.live()?;
        self.0.state.borrow_mut().has_secondary_text = value.is_some();
        self.0.secondary.widget().set_visible(value.is_some())?;
        match value {
            Some(value) if markup => self.0.secondary.set_markup(value)?,
            Some(value) => self.0.secondary.set_text(value)?,
            None => {}
        }
        self.setup_primary_label_font()
    }

    pub fn format_secondary_text(&self, value: Option<&str>) -> Result<(), DialogWindowError> {
        self.format_secondary(value, false)
    }

    pub fn format_secondary_markup(&self, value: Option<&str>) -> Result<(), DialogWindowError> {
        self.format_secondary(value, true)
    }

    pub fn set_secondary_text(&self, value: Option<&str>) -> Result<(), DialogWindowError> {
        validate_text(value)?;
        self.live()?;
        if self.0.secondary.use_markup() {
            self.0.secondary.set_markup(value.unwrap_or(""))?;
        } else {
            self.0.secondary.set_text(value.unwrap_or(""))?;
        }
        self.0.state.borrow_mut().has_secondary_text = value.is_some();
        self.0.secondary.widget().set_visible(value.is_some())?;
        self.setup_primary_label_font()?;
        self.changed("secondary-text");
        Ok(())
    }

    /// Replaces (and destroys) the previous image, packs the new one first in the row and sets
    /// the message type to Other; None leaves no image (GTK's get_image then reads NULL).
    pub fn set_image(&self, image: Option<OwnedWidget>) -> Result<(), DialogWindowError> {
        self.live()?;
        let (old, old_id) = {
            let mut state = self.0.state.borrow_mut();
            let old = std::mem::replace(&mut state.image, image.clone());
            (old, state.image_admission.take())
        };
        if let Some(id) = old_id {
            self.0.row.remove(id).map_err(window_error)?;
        }
        if let Some(old) = old {
            old.widget_state().destroy();
        }
        if let Some(image) = image {
            let id = Self::admit_image(&self.0.row, &image)?;
            self.0.state.borrow_mut().image_admission = Some(id);
        }
        self.0.state.borrow_mut().kind = MessageType::Other;
        self.changed("image");
        self.changed("message-type");
        Ok(())
    }

    pub fn get_message_type(&self) -> MessageType {
        self.0.state.borrow().kind
    }

    /// GTK setup_type: a changed type gives the dialog's accessible the alert role and the
    /// type's name (none for Other), then notifies message-type.
    pub fn set_message_type(&self, kind: MessageType) -> Result<(), DialogWindowError> {
        self.live()?;
        if self.0.state.borrow().kind == kind {
            return Ok(());
        }
        self.0.state.borrow_mut().kind = kind;
        let name = match kind {
            MessageType::Info => Some("Information"),
            MessageType::Question => Some("Question"),
            MessageType::Warning => Some("Warning"),
            MessageType::Error => Some("Error"),
            MessageType::Other => None,
        };
        if let Ok(accessible) = self.0.dialog.window().widget().get_accessible() {
            accessible.set_role(MESSAGE_ACCESSIBLE_ROLE_ALERT);
            if let Some(name) = name {
                accessible.set_name(Some(name));
            }
        }
        self.changed("message-type");
        Ok(())
    }

    pub fn set_property(&self, name: &str, value: MessageValue) -> Result<(), DialogWindowError> {
        match (name, value) {
            ("message-type", MessageValue::Type(kind)) => self.set_message_type(kind),
            ("text", MessageValue::Text(value)) => self.set_text(value.as_deref()),
            ("secondary-text", MessageValue::Text(value)) => {
                self.set_secondary_text(value.as_deref())
            }
            ("use-markup", MessageValue::Bool(enabled)) => self.set_use_markup(enabled),
            ("secondary-use-markup", MessageValue::Bool(enabled)) => {
                self.set_secondary_use_markup(enabled)
            }
            ("image", MessageValue::Image(image)) => self.set_image(image),
            _ => Err(DialogWindowError::InvalidValue),
        }
    }

    pub fn property(&self, name: &str) -> Option<MessageValue> {
        let state = self.0.state.borrow();
        Some(match name {
            // A destroyed dialog's label is gone and reads NULL, as in GTK.
            "text" => MessageValue::Text(
                (!self.0.primary.widget().is_destroyed()).then(|| self.0.primary.label()),
            ),
            "secondary-text" => {
                MessageValue::Text(state.has_secondary_text.then(|| self.0.secondary.label()))
            }
            "use-markup" => MessageValue::Bool(state.has_primary_markup),
            "secondary-use-markup" => {
                MessageValue::Bool(state.has_secondary_text && self.0.secondary.use_markup())
            }
            "message-type" => MessageValue::Type(state.kind),
            "buttons" => MessageValue::Buttons(self.0.buttons),
            "image" => MessageValue::Image(state.image.clone().filter(|_| !self.is_destroyed())),
            "message-area" => MessageValue::Area(self.get_message_area()),
            _ => return None,
        })
    }

    pub fn connect_notify(&self, callback: impl Fn(&MessageNotification) + 'static) -> HandlerId {
        self.0.notify.connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.notify.disconnect(handler)
    }
}

#[derive(Debug)]
pub enum AboutDialogShowError {
    About(crate::about_dialog::AboutError),
    Window(crate::window::WindowError),
    Transient(crate::window::WindowTransientError),
    Native(crate::window::WindowNativeError),
    Widget(WidgetError),
}

impl std::fmt::Display for AboutDialogShowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "show about dialog: {self:?}")
    }
}

impl std::error::Error for AboutDialogShowError {}

#[derive(Default)]
struct AboutDialogEntries {
    global: Option<crate::about_dialog::AboutDialog>,
    per_parent: Vec<(crate::window::WeakWindow, crate::about_dialog::AboutDialog)>,
}

/// GTK's show_about_dialog memory: one parentless dialog and one dialog per parent window, kept
/// until the dialog or its parent is destroyed.
#[derive(Clone, Default)]
pub struct AboutDialogRegistry(Rc<RefCell<AboutDialogEntries>>);

impl AboutDialogRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    fn existing(
        &self,
        parent: Option<&crate::window::Window>,
    ) -> Option<crate::about_dialog::AboutDialog> {
        let mut entries = self.0.borrow_mut();
        let live = |dialog: &crate::about_dialog::AboutDialog| !dialog.widget().is_destroyed();
        if entries.global.as_ref().is_some_and(|dialog| !live(dialog)) {
            entries.global = None;
        }
        entries.per_parent.retain(|(owner, dialog)| {
            live(dialog)
                && owner
                    .upgrade()
                    .is_some_and(|owner| !owner.widget().is_destroyed())
        });
        match parent {
            None => entries.global.clone(),
            Some(parent) => entries.per_parent.iter().find_map(|(owner, dialog)| {
                owner
                    .upgrade()
                    .filter(|owner| owner.widget().shares_state_with(&parent.widget()))
                    .map(|_| dialog.clone())
            }),
        }
    }
}

/// gtk_show_about_dialog: reuse or create (hide on delete/response, configure; a parent makes it
/// transient, destroyed with it and modal), then present it, natively when bound.
pub fn show_about_dialog(
    registry: &AboutDialogRegistry,
    context: &crate::context::MainContext,
    parent: Option<&crate::window::Window>,
    configure: impl FnOnce(
        &crate::about_dialog::AboutDialog,
    ) -> Result<(), crate::about_dialog::AboutError>,
) -> Result<crate::about_dialog::AboutDialog, AboutDialogShowError> {
    let dialog = match registry.existing(parent) {
        Some(dialog) => dialog,
        None => create_shown_about_dialog(registry, context, parent, configure)?,
    };
    let window = dialog.window();
    window
        .widget()
        .show()
        .map_err(AboutDialogShowError::Widget)?;
    if let Some(adapter) = window.native_adapter() {
        context.spawn_local(async move {
            let _ = adapter.present().await;
        });
    }
    Ok(dialog)
}

fn create_shown_about_dialog(
    registry: &AboutDialogRegistry,
    context: &crate::context::MainContext,
    parent: Option<&crate::window::Window>,
    configure: impl FnOnce(
        &crate::about_dialog::AboutDialog,
    ) -> Result<(), crate::about_dialog::AboutError>,
) -> Result<crate::about_dialog::AboutDialog, AboutDialogShowError> {
    use crate::about_dialog::{AboutDefaults, AboutDialog};
    let dialog = match parent {
        Some(parent) => {
            AboutDialog::new_with_environment(AboutDefaults::default(), None, &parent.environment())
        }
        None => AboutDialog::new(),
    }
    .map_err(AboutDialogShowError::About)?;
    let widget = dialog.widget().downgrade();
    dialog
        .widget()
        .connect_specific_event(crate::widget::WidgetEventKind::Delete, move |_| {
            widget
                .upgrade()
                .is_some_and(|widget| widget.hide_on_delete().unwrap_or(false))
        })
        .map_err(AboutDialogShowError::Widget)?;
    let weak = dialog.downgrade();
    dialog.dialog().connect_response(move |_| {
        if let Some(dialog) = weak.upgrade() {
            if let Some(content) = dialog.content() {
                let _ = content.stack.set_visible_child_name(ABOUT_MAIN_PAGE);
            }
            let _ = dialog.widget().hide();
        }
    });
    configure(&dialog).map_err(AboutDialogShowError::About)?;
    let window = dialog.window();
    let mut entries = registry.0.borrow_mut();
    match parent {
        Some(parent) => {
            window
                .set_transient_for(Some(parent))
                .map_err(AboutDialogShowError::Transient)?;
            window.set_destroy_with_parent(true);
            window
                .configure_owned_presentation(context, true)
                .map_err(AboutDialogShowError::Native)?;
            entries
                .per_parent
                .push((parent.downgrade(), dialog.clone()));
        }
        None => entries.global = Some(dialog.clone()),
    }
    Ok(dialog)
}

/// The About dialog's main stack page, restored whenever a shown dialog closes.
const ABOUT_MAIN_PAGE: &str = "main";
