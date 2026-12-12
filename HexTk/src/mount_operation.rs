//! Module: hex_toolkit.mount_operation
//! Purpose: Own mount-request prompt widgets and nonblocking user replies.
//! Created: 2026-10-27
//! Architecture: Actual DialogWindow/Entry/Button bodies collect responses while
//! explicit GdkNativeScreen and Window services own presentation identity. The
//! caller performs mounting, authentication and process control; this module
//! never opens devices, kills processes or invokes an ambient desktop service.
//! Provenance: GTK 3.24.52 gtkmountoperation.c, GTK contributors,
//! LGPL-2.0-or-later; independently written safe Rust ownership and callbacks.

use crate::box_layout::BoxOrientation;
use crate::check_button::CheckButton;
use crate::dialog::{DialogOutcome, DialogWindow, ResponseFuture, ResponseId};
use crate::entry::Entry;
use crate::gdk_desktop::GdkNativeScreen;
use crate::identity::OwnerId;
use crate::signal::{HandlerId, Signal};
use crate::widget::{Button, Label, WidgetChange};
use crate::widget_box::WidgetBox;
use crate::widget_object::OwnedWidget;
use crate::window::Window;
use std::cell::{Cell, RefCell};
use std::future::Future;
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::task::{Context, Poll};

const PROMPT_CHILD_PADDING: u16 = 0;
const CHOICE_RESPONSE_BASE: i32 = 0;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MountProperty {
    Parent,
    Screen,
    IsShowing,
}

#[derive(Clone)]
pub enum MountValue {
    Parent(Option<Window>),
    Screen(Option<GdkNativeScreen>),
    Boolean(bool),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MountPasswordFlags {
    pub username: bool,
    pub domain: bool,
    pub password: bool,
    pub anonymous: bool,
    pub saving: bool,
    pub encrypted_volume: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MountPasswordSave {
    #[default]
    Never,
    Session,
    Permanent,
}

#[derive(Clone)]
pub struct MountCredentials {
    pub username: Option<String>,
    pub domain: Option<String>,
    pub password: Option<String>,
    pub anonymous: bool,
    pub save: MountPasswordSave,
    pub hidden_volume: bool,
    pub system_volume: bool,
    pub pim: Option<u32>,
}

#[derive(Clone)]
pub enum MountReply {
    Password(MountCredentials),
    Choice(usize),
    Aborted,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MountError {
    Busy,
    InvalidValue,
    /// The prompt is no longer the active request.
    StaleRequest,
    DisplayClosed,
    ReadOnly,
    WrongProperty,
    ActiveScreenMigration,
    Service(String),
}

impl std::fmt::Display for MountError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "mount prompt: {self:?}")
    }
}

impl std::error::Error for MountError {}

fn service(error: impl std::fmt::Display) -> MountError {
    MountError::Service(error.to_string())
}

/// The parent window plus its destroy handler; token tells the handler whether this
/// binding is still current.
struct ParentBinding {
    window: Window,
    handler: HandlerId,
    token: OwnerId,
}

impl Drop for ParentBinding {
    fn drop(&mut self) {
        self.window.widget().disconnect_changed(self.handler);
    }
}

#[derive(Clone)]
pub struct MountPasswordFields {
    pub username: Option<Entry>,
    pub domain: Option<Entry>,
    pub password: Option<Entry>,
    pub anonymous: Option<CheckButton>,
    pub save_session: Option<CheckButton>,
    pub save_permanent: Option<CheckButton>,
    pub hidden_volume: Option<CheckButton>,
    pub system_volume: Option<CheckButton>,
    pub pim: Option<Entry>,
}

impl MountPasswordFields {
    fn anonymous(&self) -> bool {
        self.anonymous.as_ref().is_some_and(CheckButton::is_active)
    }

    fn entries(&self) -> impl Iterator<Item = &Entry> {
        [&self.username, &self.domain, &self.password, &self.pim]
            .into_iter()
            .flatten()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MountProcess {
    pub pid: u32,
    pub name: String,
    pub command: Option<String>,
}

enum PromptKind {
    Password(MountPasswordFields),
    Question,
    Processes {
        host: WidgetBox,
        current: RefCell<Vec<MountProcess>>,
    },
}

type Completion = Rc<RefCell<Option<Result<Rc<MountReply>, Rc<MountError>>>>>;

struct PromptInner {
    token: OwnerId,
    dialog: DialogWindow,
    kind: PromptKind,
    choices: Vec<String>,
    screen: GdkNativeScreen,
    completion: Completion,
    completing: Cell<bool>,
}

#[derive(Clone)]
pub struct MountPrompt(Rc<PromptInner>);

impl MountPrompt {
    pub fn dialog(&self) -> DialogWindow {
        self.0.dialog.clone()
    }

    pub fn password_fields(&self) -> Option<MountPasswordFields> {
        match &self.0.kind {
            PromptKind::Password(fields) => Some(fields.clone()),
            _ => None,
        }
    }

    pub fn choices(&self) -> &[String] {
        &self.0.choices
    }

    pub fn processes(&self) -> Vec<MountProcess> {
        match &self.0.kind {
            PromptKind::Processes { current, .. } => current.borrow().clone(),
            _ => Vec::new(),
        }
    }
}

struct Inner {
    parent: RefCell<Option<ParentBinding>>,
    screen: RefCell<Option<GdkNativeScreen>>,
    default_screen: GdkNativeScreen,
    active: RefCell<Option<MountPrompt>>,
    changed: Signal<MountProperty>,
    reply: Signal<Rc<MountReply>>,
    terminate: Signal<MountProcess>,
    error: RefCell<Option<MountError>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(prompt) = self.active.get_mut().take() {
            *prompt.0.completion.borrow_mut() = Some(Ok(Rc::new(MountReply::Aborted)));
            prompt.0.dialog.window().widget().destroy();
        }
    }
}

#[derive(Clone)]
pub struct MountOperation(Rc<Inner>);

#[derive(Clone)]
pub struct WeakMountOperation(Weak<Inner>);

impl WeakMountOperation {
    pub fn upgrade(&self) -> Option<MountOperation> {
        self.0.upgrade().map(MountOperation)
    }
}

impl MountOperation {
    pub fn new(
        parent: Option<&Window>,
        default_screen: &GdkNativeScreen,
    ) -> Result<Self, MountError> {
        if default_screen.get_display().is_closed() {
            return Err(MountError::DisplayClosed);
        }
        let owner = Self(Rc::new(Inner {
            parent: RefCell::new(None),
            screen: RefCell::new(None),
            default_screen: default_screen.clone(),
            active: RefCell::new(None),
            changed: Signal::new(),
            reply: Signal::new(),
            terminate: Signal::new(),
            error: RefCell::new(None),
        }));
        owner.set_parent(parent)?;
        Ok(owner)
    }

    pub fn downgrade(&self) -> WeakMountOperation {
        WeakMountOperation(Rc::downgrade(&self.0))
    }

    fn notify(&self, property: MountProperty) {
        self.0.changed.emit(&property);
    }

    pub fn get_parent(&self) -> Option<Window> {
        self.0
            .parent
            .borrow()
            .as_ref()
            .map(|parent| parent.window.clone())
            .filter(|window| !window.widget().is_destroyed())
    }

    /// Tracks the parent until it is destroyed and makes an active prompt transient for it.
    pub fn set_parent(&self, parent: Option<&Window>) -> Result<(), MountError> {
        let unchanged = match (self.get_parent(), parent) {
            (None, None) => true,
            (Some(old), Some(parent)) => old.widget().shares_state_with(&parent.widget()),
            _ => false,
        };
        if unchanged {
            return Ok(());
        }
        let binding = match parent {
            Some(parent) => {
                let token = OwnerId::new();
                let weak = self.downgrade();
                let handler = parent
                    .widget()
                    .connect_changed(move |change| {
                        if !matches!(change, WidgetChange::Destroyed) {
                            return;
                        }
                        let Some(owner) = weak.upgrade() else {
                            return;
                        };
                        let current = owner
                            .0
                            .parent
                            .borrow()
                            .as_ref()
                            .is_some_and(|parent| parent.token == token);
                        if current {
                            let retired = owner.0.parent.borrow_mut().take();
                            drop(retired);
                        }
                    })
                    .map_err(service)?;
                Some(ParentBinding {
                    window: parent.clone(),
                    handler,
                    token,
                })
            }
            None => None,
        };
        let retired = self.0.parent.replace(binding);
        drop(retired);
        if let Some(active) = self.active_prompt() {
            active
                .dialog()
                .window()
                .set_transient_for(parent)
                .map_err(service)?;
        }
        self.notify(MountProperty::Parent);
        Ok(())
    }

    /// The active dialog's screen, else the parent's, else the explicit or default screen.
    pub fn get_screen(&self) -> Result<GdkNativeScreen, MountError> {
        let screen = if let Some(prompt) = self.active_prompt() {
            prompt
                .dialog()
                .window()
                .widget()
                .bound_native_screen()
                .map_err(service)?
                .unwrap_or_else(|| prompt.0.screen.clone())
        } else if let Some(parent) = self.get_parent() {
            parent
                .widget()
                .bound_native_screen()
                .map_err(service)?
                .unwrap_or_else(|| self.0.default_screen.clone())
        } else {
            self.0
                .screen
                .borrow()
                .clone()
                .unwrap_or_else(|| self.0.default_screen.clone())
        };
        if screen.get_display().is_closed() {
            return Err(MountError::DisplayClosed);
        }
        Ok(screen)
    }

    pub fn set_screen(&self, screen: &GdkNativeScreen) -> Result<(), MountError> {
        if screen.get_display().is_closed() {
            return Err(MountError::DisplayClosed);
        }
        if self
            .0
            .screen
            .borrow()
            .as_ref()
            .is_some_and(|old| old.identity() == screen.identity())
        {
            return Ok(());
        }
        self.0.screen.replace(Some(screen.clone()));
        let migration = match self.active_prompt() {
            Some(prompt) => prompt
                .dialog()
                .window()
                .widget()
                .adopt_native_screen(screen)
                .map_err(|_| MountError::ActiveScreenMigration),
            None => Ok(()),
        };
        self.notify(MountProperty::Screen);
        migration
    }

    pub fn is_showing(&self) -> bool {
        self.0.active.borrow().is_some()
    }

    pub fn active_prompt(&self) -> Option<MountPrompt> {
        self.0.active.borrow().clone()
    }

    fn current_prompt(&self, token: OwnerId) -> Option<MountPrompt> {
        self.active_prompt()
            .filter(|prompt| prompt.0.token == token)
    }

    pub fn get_property(&self, property: MountProperty) -> MountValue {
        match property {
            MountProperty::Parent => MountValue::Parent(self.get_parent()),
            MountProperty::Screen => MountValue::Screen(self.0.screen.borrow().clone()),
            MountProperty::IsShowing => MountValue::Boolean(self.is_showing()),
        }
    }

    pub fn set_property(
        &self,
        property: MountProperty,
        value: MountValue,
    ) -> Result<(), MountError> {
        match (property, value) {
            (MountProperty::Parent, MountValue::Parent(parent)) => self.set_parent(parent.as_ref()),
            (MountProperty::Screen, MountValue::Screen(Some(screen))) => self.set_screen(&screen),
            (MountProperty::IsShowing, _) => Err(MountError::ReadOnly),
            _ => Err(MountError::WrongProperty),
        }
    }

    /// Takes the last error raised inside a dialog, entry or button callback.
    pub fn take_error(&self) -> Option<MountError> {
        self.0.error.borrow_mut().take()
    }

    fn retain_error(&self, result: Result<(), MountError>) {
        if let Err(error) = result {
            self.0.error.replace(Some(error));
        }
    }

    pub fn connect_changed(&self, callback: impl Fn(&MountProperty) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn connect_reply(&self, callback: impl Fn(&Rc<MountReply>) + 'static) -> HandlerId {
        self.0.reply.connect(callback)
    }

    /// Process controls only publish an explicit caller request; no PID is killed.
    pub fn connect_terminate_process(
        &self,
        callback: impl Fn(&MountProcess) + 'static,
    ) -> HandlerId {
        self.0.terminate.connect(callback)
    }

    pub fn disconnect(&self, id: HandlerId) -> bool {
        self.0.changed.disconnect(id)
            || self.0.reply.disconnect(id)
            || self.0.terminate.disconnect(id)
    }

    /// Creates the dialog with a primary and optional secondary message line.
    fn prepare(&self, message: &str) -> Result<DialogWindow, MountError> {
        if self.is_showing() {
            return Err(MountError::Busy);
        }
        let dialog = DialogWindow::new(Some(""), false).map_err(service)?;
        dialog.window().set_resizable(false);
        dialog
            .window()
            .set_transient_for(self.get_parent().as_ref())
            .map_err(service)?;
        dialog
            .window()
            .widget()
            .adopt_native_screen(&self.get_screen()?)
            .map_err(service)?;
        let (primary, secondary) = message
            .split_once('\n')
            .map_or((message, None), |(primary, secondary)| {
                (primary, Some(secondary))
            });
        for message in [Some(primary), secondary].into_iter().flatten() {
            pack(
                &dialog.get_content_area(),
                OwnedWidget::new(Label::new(message)),
            )?;
        }
        Ok(dialog)
    }

    fn present(
        &self,
        dialog: DialogWindow,
        kind: PromptKind,
        choices: Vec<String>,
    ) -> Result<MountRequestFuture, MountError> {
        if self.is_showing() {
            return Err(MountError::Busy);
        }
        let response = dialog.response_async(true).map_err(service)?;
        let token = OwnerId::new();
        let prompt = MountPrompt(Rc::new(PromptInner {
            token,
            dialog: dialog.clone(),
            kind,
            choices,
            screen: self.get_screen()?,
            completion: Rc::new(RefCell::new(None)),
            completing: Cell::new(false),
        }));
        let weak = self.downgrade();
        dialog.connect_response(move |(_, response)| {
            if let Some(owner) = weak.upgrade() {
                owner.retain_error(owner.complete(token, Some(*response), true));
            }
        });
        let weak = self.downgrade();
        dialog
            .window()
            .widget()
            .connect_changed(move |change| {
                if matches!(change, WidgetChange::Destroyed) {
                    if let Some(owner) = weak.upgrade() {
                        owner.retain_error(owner.complete(token, None, false));
                    }
                }
            })
            .map_err(service)?;
        self.0.active.replace(Some(prompt.clone()));
        let mut future = MountRequestFuture {
            owner: self.clone(),
            prompt,
            response,
            finished: false,
        };
        if let Some(fields) = future.prompt.password_fields() {
            self.synchronize_password(&fields)?;
            self.bind_password_controls(token, &fields)?;
        }
        self.notify(MountProperty::IsShowing);
        if let Err(error) = dialog.window().widget().show_all() {
            future.finished = true;
            return Err(service(error));
        }
        Ok(future)
    }

    pub fn ask_question(
        &self,
        message: &str,
        choices: &[&str],
    ) -> Result<MountRequestFuture, MountError> {
        let choices = choices
            .iter()
            .map(|choice| (*choice).to_owned())
            .collect::<Vec<_>>();
        let dialog = self.prepare(message)?;
        add_choices(&dialog, &choices)?;
        self.present(dialog, PromptKind::Question, choices)
    }

    /// Builds the GtkMountOperation password form; flags select the visible fields.
    pub fn ask_password(
        &self,
        message: &str,
        username: &str,
        domain: &str,
        flags: MountPasswordFlags,
    ) -> Result<MountRequestFuture, MountError> {
        let dialog = self.prepare(message)?;
        dialog
            .add_button("_Connect", ResponseId::OK)
            .map_err(service)?;
        dialog
            .add_button("_Cancel", ResponseId::CANCEL)
            .map_err(service)?;
        dialog
            .set_default_response(ResponseId::OK)
            .map_err(service)?;
        let content = dialog.get_content_area();
        let entry = |enabled: bool,
                     name: &str,
                     initial: &str,
                     secret: bool|
         -> Result<Option<Entry>, MountError> {
            if !enabled {
                return Ok(None);
            }
            pack(&content, OwnedWidget::new(Label::new(name)))?;
            let entry = Entry::new(initial).map_err(service)?;
            if secret {
                entry.set_visibility(false);
            }
            pack(&content, OwnedWidget::new(entry.clone()))?;
            Ok(Some(entry))
        };
        let check = |enabled: bool, name: &str| -> Result<Option<CheckButton>, MountError> {
            if !enabled {
                return Ok(None);
            }
            let button = CheckButton::new(name);
            pack(&content, OwnedWidget::new(button.clone()))?;
            Ok(Some(button))
        };
        let fields = MountPasswordFields {
            username: entry(flags.username, "Username", username, false)?,
            domain: entry(flags.domain, "Domain", domain, false)?,
            password: entry(flags.password, "Password", "", true)?,
            anonymous: check(flags.anonymous, "Connect anonymously")?,
            save_session: check(flags.saving, "Remember for this session")?,
            save_permanent: check(flags.saving, "Remember permanently")?,
            hidden_volume: check(flags.encrypted_volume, "Hidden volume")?,
            system_volume: check(flags.encrypted_volume, "System volume")?,
            pim: entry(
                flags.encrypted_volume,
                "Personal iterations multiplier",
                "",
                false,
            )?,
        };
        self.present(dialog, PromptKind::Password(fields), Vec::new())
    }

    /// Revalidates the form on every edit; the two remember toggles are mutually exclusive.
    fn bind_password_controls(
        &self,
        token: OwnerId,
        fields: &MountPasswordFields,
    ) -> Result<(), MountError> {
        for entry in fields.entries() {
            let weak = self.downgrade();
            let fields = fields.clone();
            entry.editable().connect_text_changed(move |_| {
                if let Some(owner) = weak.upgrade() {
                    if owner.current_prompt(token).is_some() {
                        owner.retain_error(owner.synchronize_password(&fields));
                    }
                }
            });
        }
        for (button, other) in [
            (fields.anonymous.clone(), None),
            (fields.save_session.clone(), fields.save_permanent.clone()),
            (fields.save_permanent.clone(), fields.save_session.clone()),
        ] {
            let Some(button) = button else {
                continue;
            };
            let weak = self.downgrade();
            let fields = fields.clone();
            button
                .connect_toggled(move |change| {
                    let Some(owner) = weak.upgrade() else {
                        return;
                    };
                    if owner.current_prompt(token).is_none() {
                        return;
                    }
                    let mut result = Ok(());
                    if let Some(other) = other.as_ref().filter(|_| change.current) {
                        result = other.set_active(false).map_err(service);
                    }
                    owner.retain_error(result.and(owner.synchronize_password(&fields)));
                })
                .map_err(service)?;
        }
        Ok(())
    }

    fn synchronize_password(&self, fields: &MountPasswordFields) -> Result<(), MountError> {
        let prompt = self.active_prompt().ok_or(MountError::StaleRequest)?;
        let anonymous = fields.anonymous();
        let valid = anonymous || fields_valid(fields)?;
        for entry in fields.entries() {
            entry.widget().set_sensitive(!anonymous).map_err(service)?;
        }
        prompt
            .dialog()
            .set_response_sensitive(ResponseId::OK, valid)
            .map_err(service)
    }

    pub fn show_processes(
        &self,
        message: &str,
        processes: &[MountProcess],
        choices: &[&str],
    ) -> Result<MountRequestFuture, MountError> {
        let choices = choices
            .iter()
            .map(|choice| (*choice).to_owned())
            .collect::<Vec<_>>();
        let dialog = self.prepare(message)?;
        add_choices(&dialog, &choices)?;
        let host = WidgetBox::new(BoxOrientation::Vertical, 0);
        pack(&dialog.get_content_area(), OwnedWidget::new(host.clone()))?;
        let kind = PromptKind::Processes {
            host,
            current: RefCell::new(Vec::new()),
        };
        let future = self.present(dialog, kind, choices)?;
        self.update_processes(processes)?;
        Ok(future)
    }

    /// Replaces the process list with one label and End process button per process.
    pub fn update_processes(&self, processes: &[MountProcess]) -> Result<(), MountError> {
        let prompt = self.active_prompt().ok_or(MountError::StaleRequest)?;
        let PromptKind::Processes { host, current } = &prompt.0.kind else {
            return Err(MountError::InvalidValue);
        };
        let token = prompt.0.token;
        let body = WidgetBox::new(BoxOrientation::Vertical, 0);
        for process in processes {
            let button = Button::new("End process");
            let weak = self.downgrade();
            let process_for_click = process.clone();
            button
                .connect_clicked(move |_| {
                    if let Some(owner) = weak.upgrade() {
                        if owner.current_prompt(token).is_some() {
                            owner.0.terminate.emit(&process_for_click);
                        }
                    }
                })
                .map_err(service)?;
            pack(&body, OwnedWidget::new(Label::new(process.name.clone())))?;
            pack(&body, OwnedWidget::new(button))?;
        }
        body.widget().show().map_err(service)?;
        host.set_center_widget(Some(&OwnedWidget::new(body)))
            .map_err(service)?;
        *current.borrow_mut() = processes.to_vec();
        Ok(())
    }

    fn reply_for(
        &self,
        prompt: &MountPrompt,
        response: Option<ResponseId>,
    ) -> Result<MountReply, MountError> {
        match (&prompt.0.kind, response) {
            (PromptKind::Password(fields), Some(ResponseId::OK)) => {
                if !fields.anonymous() && !fields_valid(fields)? {
                    return Err(MountError::InvalidValue);
                }
                let read = |entry: &Option<Entry>| {
                    entry
                        .as_ref()
                        .map(|entry| entry.get_text().map_err(service))
                        .transpose()
                };
                let active = |button: &Option<CheckButton>| {
                    button.as_ref().is_some_and(CheckButton::is_active)
                };
                let save = if active(&fields.save_permanent) {
                    MountPasswordSave::Permanent
                } else if active(&fields.save_session) {
                    MountPasswordSave::Session
                } else {
                    MountPasswordSave::Never
                };
                Ok(MountReply::Password(MountCredentials {
                    username: read(&fields.username)?,
                    domain: read(&fields.domain)?,
                    password: read(&fields.password)?,
                    anonymous: fields.anonymous(),
                    save,
                    hidden_volume: active(&fields.hidden_volume),
                    system_volume: active(&fields.system_volume),
                    pim: read(&fields.pim)?
                        .filter(|value| !value.is_empty())
                        .map(|value| value.parse().map_err(|_| MountError::InvalidValue))
                        .transpose()?,
                }))
            }
            (_, Some(response)) if response.value() >= CHOICE_RESPONSE_BASE => {
                let index = (response.value() - CHOICE_RESPONSE_BASE) as usize;
                if index >= prompt.0.choices.len() {
                    return Err(MountError::InvalidValue);
                }
                Ok(MountReply::Choice(index))
            }
            _ => Ok(MountReply::Aborted),
        }
    }

    /// Stores the reply for the future, emits reply (for dialog responses) and destroys the
    /// dialog; nested completions of the same prompt are ignored.
    fn complete(
        &self,
        token: OwnerId,
        response: Option<ResponseId>,
        emit_reply: bool,
    ) -> Result<(), MountError> {
        let Some(prompt) = self.current_prompt(token) else {
            return Ok(());
        };
        if prompt.0.completing.replace(true) {
            return Ok(());
        }
        let reply = self
            .reply_for(&prompt, response)
            .map(Rc::new)
            .map_err(Rc::new);
        *prompt.0.completion.borrow_mut() = Some(reply.clone());
        if let (true, Ok(reply)) = (emit_reply, &reply) {
            self.0.reply.emit(reply);
        }
        let retired = self.0.active.borrow_mut().take();
        self.notify(MountProperty::IsShowing);
        prompt.dialog().window().widget().destroy();
        drop(retired);
        Ok(())
    }

    pub fn abort(&self) -> Result<(), MountError> {
        if let Some(prompt) = self.active_prompt() {
            self.complete(prompt.0.token, None, false)?;
        }
        Ok(())
    }
}

/// Resolves with the reply once the dialog responds or is destroyed; dropping an
/// unfinished future aborts its prompt.
pub struct MountRequestFuture {
    owner: MountOperation,
    prompt: MountPrompt,
    response: ResponseFuture,
    finished: bool,
}

impl MountRequestFuture {
    pub fn prompt(&self) -> MountPrompt {
        self.prompt.clone()
    }

    pub fn cancel(&mut self) -> Result<(), MountError> {
        self.owner.complete(self.prompt.0.token, None, false)
    }
}

impl Future for MountRequestFuture {
    type Output = Result<Rc<MountReply>, Rc<MountError>>;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let cached = self.prompt.0.completion.borrow().clone();
        if let Some(result) = cached {
            self.finished = true;
            return Poll::Ready(result);
        }
        let Poll::Ready(outcome) = Pin::new(&mut self.response).poll(context) else {
            return Poll::Pending;
        };
        let response = match outcome {
            DialogOutcome::Response(response) => Some(response),
            _ => None,
        };
        self.finished = true;
        if let Err(error) = self.owner.complete(self.prompt.0.token, response, true) {
            return Poll::Ready(Err(Rc::new(error)));
        }
        let result = self.prompt.0.completion.borrow().clone();
        Poll::Ready(result.unwrap_or_else(|| Err(Rc::new(MountError::StaleRequest))))
    }
}

impl Drop for MountRequestFuture {
    fn drop(&mut self) {
        if !self.finished && self.prompt.0.completion.borrow().is_none() {
            let _ = self.owner.complete(self.prompt.0.token, None, false);
        }
    }
}

fn pack(target: &WidgetBox, object: OwnedWidget) -> Result<(), MountError> {
    object.widget_state().show().map_err(service)?;
    target
        .pack_start(object, false, true, PROMPT_CHILD_PADDING)
        .map_err(service)?;
    Ok(())
}

fn add_choices(dialog: &DialogWindow, choices: &[String]) -> Result<(), MountError> {
    for (index, choice) in choices.iter().enumerate().rev() {
        dialog
            .add_button(choice, ResponseId::new(CHOICE_RESPONSE_BASE + index as i32))
            .map_err(service)?;
    }
    Ok(())
}

/// Username and domain must be non-empty and a present PIM must parse as u32.
fn fields_valid(fields: &MountPasswordFields) -> Result<bool, MountError> {
    for entry in [&fields.username, &fields.domain].into_iter().flatten() {
        if entry.get_text().map_err(service)?.is_empty() {
            return Ok(false);
        }
    }
    if let Some(pim) = &fields.pim {
        let pim = pim.get_text().map_err(service)?;
        if !pim.is_empty() && pim.parse::<u32>().is_err() {
            return Ok(false);
        }
    }
    Ok(true)
}
