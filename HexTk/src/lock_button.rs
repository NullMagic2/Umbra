//! Module: hex_toolkit.lock_button
//! Purpose: Drive a real button from observable asynchronous authorization services.
//! Created: 2026-10-27
//! Architecture: Permission owns service state and cancellation-qualified requests.
//! LockButton observes it weakly, schedules clicks on MainContext, and updates its
//! owned image/label stack, sensitivity, visibility and tooltip. Services own authentication;
//! no PolicyKit, GLib or implicit authorization implementation is bundled.
//! Provenance: GTK3 GtkLockButton reference, GTK authors, LGPL-2.0-or-later.

use crate::context::{MainContext, TaskId};
use crate::image::{Image, ImageGicon, ImageIconProvider};
use crate::signal::{HandlerId, Signal};
use crate::widget::{Button, Label, WidgetError, WidgetState};
use crate::widget_object::{OwnedWidget, WidgetObject};
use std::cell::{Cell, RefCell};
use std::future::Future;
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::sync::Arc;

const LOCK_TEXT_COUNT: usize = 5;
const TEXT_LOCK: usize = 0;
const TEXT_UNLOCK: usize = 1;
const TOOLTIP_LOCK: usize = 2;
const TOOLTIP_UNAVAILABLE: usize = 3;
const TOOLTIP_UNLOCK: usize = 4;
const LOCK_CONTENT_SPACING: i16 = 6;
const LOCK_TEXT_MESSAGES: [&str; LOCK_TEXT_COUNT] = [
    "Lock",
    "Unlock",
    "Dialog is unlocked.\nClick to prevent further changes",
    "System policy prevents changes.\nContact your system administrator",
    "Dialog is locked.\nClick to make changes",
];
const TEXT_PROPERTIES: [&str; LOCK_TEXT_COUNT] = [
    "text-lock",
    "text-unlock",
    "tooltip-lock",
    "tooltip-not-authorized",
    "tooltip-unlock",
];
const LOCK_PAGE: &str = "lock";
const UNLOCK_PAGE: &str = "unlock";

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PermissionState {
    pub allowed: bool,
    pub can_acquire: bool,
    pub can_release: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PermissionAction {
    Acquire,
    Release,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PermissionError {
    Unavailable,
    Busy,
    /// The request was cancelled or the state changed while it was pending.
    Stale,
    Service(String),
    Widget(WidgetError),
}

impl std::fmt::Display for PermissionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "permission: {self:?}")
    }
}

impl std::error::Error for PermissionError {}

impl From<WidgetError> for PermissionError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

pub type PermissionFuture = Pin<Box<dyn Future<Output = Result<PermissionState, PermissionError>>>>;

pub trait PermissionBackend {
    fn request(&self, action: PermissionAction) -> PermissionFuture;
}

struct PermissionInner {
    state: Cell<PermissionState>,
    revision: Cell<u64>,
    busy: Cell<bool>,
    backend: Rc<dyn PermissionBackend>,
    changed: Signal<PermissionState>,
}

#[derive(Clone)]
pub struct Permission(Rc<PermissionInner>);

impl Permission {
    pub fn new(state: PermissionState, backend: Rc<dyn PermissionBackend>) -> Self {
        Self(Rc::new(PermissionInner {
            state: Cell::new(state),
            revision: Cell::new(0),
            busy: Cell::new(false),
            backend,
            changed: Signal::new(),
        }))
    }

    pub fn state(&self) -> PermissionState {
        self.0.state.get()
    }

    pub fn is_busy(&self) -> bool {
        self.0.busy.get()
    }

    pub fn same_object(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    /// Store a new state and notify observers; returns false when unchanged.
    pub fn update(&self, state: PermissionState) -> bool {
        if self.state() == state {
            return false;
        }
        self.0.revision.set(self.0.revision.get() + 1);
        self.0.state.set(state);
        self.0.changed.emit(&state);
        true
    }

    pub fn connect_changed(&self, callback: impl Fn(&PermissionState) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.changed.disconnect(handler)
    }

    pub async fn request(
        &self,
        action: PermissionAction,
    ) -> Result<PermissionState, PermissionError> {
        self.request_cancellable(action, Rc::new(Cell::new(false)))
            .await
    }

    /// One request at a time; the backend result is applied only when the request was not
    /// cancelled and no other update happened meanwhile.
    async fn request_cancellable(
        &self,
        action: PermissionAction,
        cancelled: Rc<Cell<bool>>,
    ) -> Result<PermissionState, PermissionError> {
        if cancelled.get() {
            return Err(PermissionError::Stale);
        }
        let state = self.state();
        let available = match action {
            PermissionAction::Acquire => state.can_acquire,
            PermissionAction::Release => state.can_release,
        };
        if !available {
            return Err(PermissionError::Unavailable);
        }
        if self.0.busy.replace(true) {
            return Err(PermissionError::Busy);
        }
        let _busy = Busy(&self.0.busy);
        let revision = self.0.revision.get();
        let state = self.0.backend.request(action).await?;
        if cancelled.get() || self.0.revision.get() != revision {
            return Err(PermissionError::Stale);
        }
        self.update(state);
        Ok(state)
    }
}

struct Busy<'a>(&'a Cell<bool>);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

struct PermissionBinding {
    permission: Permission,
    handler: HandlerId,
}

impl Drop for PermissionBinding {
    fn drop(&mut self) {
        self.permission.disconnect(self.handler);
    }
}

#[derive(Clone)]
pub enum LockButtonValue {
    Permission(Option<Permission>),
    Text(Option<String>),
}

#[derive(Clone)]
pub struct LockButtonNotification {
    pub name: &'static str,
    pub value: LockButtonValue,
}

/// A scheduled click request: its task and the flag that cancels it.
struct PendingRequest {
    task: TaskId,
    cancelled: Rc<Cell<bool>>,
}

struct LockInner {
    button: Button,
    content: LockContent,
    context: MainContext,
    permission: RefCell<Option<PermissionBinding>>,
    pending: RefCell<Option<PendingRequest>>,
    text: RefCell<[Option<String>; LOCK_TEXT_COUNT]>,
    changed: Signal<LockButtonNotification>,
    clicked: Cell<Option<HandlerId>>,
    last_error: RefCell<Option<PermissionError>>,
}

impl LockInner {
    fn cancel_pending(&self) {
        let pending = self.pending.borrow_mut().take();
        if let Some(pending) = pending {
            pending.cancelled.set(true);
            self.context.cancel(pending.task);
        }
    }
}

struct LockContent {
    container: crate::widget_box::WidgetBox,
    image: Image,
    stack: crate::stack::Stack,
    labels: [Label; 2],
    icons: [Arc<ImageGicon>; 2],
}

impl LockContent {
    fn new(provider: Option<Rc<dyn ImageIconProvider>>) -> Result<Self, PermissionError> {
        let container = crate::widget_box::WidgetBox::new(
            crate::box_layout::BoxOrientation::Horizontal,
            LOCK_CONTENT_SPACING,
        );
        for axis in [
            crate::widget_layout::WidgetLayoutAxis::Horizontal,
            crate::widget_layout::WidgetLayoutAxis::Vertical,
        ] {
            container
                .widget()
                .set_alignment(axis, crate::widget_layout::WidgetAlignment::Center)
                .map_err(presentation_error)?;
        }
        let image = Image::new();
        image
            .set_icon_provider(provider)
            .map_err(presentation_error)?;
        let stack = crate::stack::Stack::new();
        let labels = [
            Label::new(LOCK_TEXT_MESSAGES[TEXT_LOCK]),
            Label::new(LOCK_TEXT_MESSAGES[TEXT_UNLOCK]),
        ];
        for (label, name) in labels.iter().zip([LOCK_PAGE, UNLOCK_PAGE]) {
            label.set_xalign(0.0).map_err(presentation_error)?;
            label.widget().set_visible(true)?;
            stack
                .add_named(OwnedWidget::new(label.clone()), name.to_owned())
                .map_err(presentation_error)?;
        }
        image.widget().set_visible(true)?;
        stack.widget().set_visible(true)?;
        container
            .pack_start(OwnedWidget::new(image.clone()), false, false, 0)
            .map_err(presentation_error)?;
        container
            .pack_start(OwnedWidget::new(stack.clone()), false, true, 0)
            .map_err(presentation_error)?;
        container.widget().set_visible(true)?;
        let themed = |names: [&str; 2]| {
            Arc::new(ImageGicon::Themed(
                names.map(Arc::<str>::from).to_vec().into(),
            ))
        };
        let icons = [
            themed(["changes-prevent-symbolic", "changes-prevent"]),
            themed(["changes-allow-symbolic", "changes-allow"]),
        ];
        Ok(Self {
            container,
            image,
            stack,
            labels,
            icons,
        })
    }
}

fn presentation_error(error: impl std::fmt::Display) -> PermissionError {
    PermissionError::Service(error.to_string())
}

struct LockAccessibleClass(Weak<LockInner>);

impl crate::accessibility::AccessibleClass for LockAccessibleClass {
    fn get_name(
        &self,
        accessible: &crate::accessibility::Accessible,
    ) -> Result<Option<String>, crate::accessibility::CellAccessibleError> {
        let Some(button) = self.0.upgrade() else {
            return Ok(None);
        };
        if !accessible.get_widget().is_some_and(|widget| {
            widget.shares_state_with(button.button.widget()) && !widget.is_destroyed()
        }) {
            return Ok(None);
        }
        let label = match button.content.stack.visible_child_name().as_deref() {
            Some(LOCK_PAGE) => &button.content.labels[TEXT_LOCK],
            Some(UNLOCK_PAGE) => &button.content.labels[TEXT_UNLOCK],
            _ => return Ok(None),
        };
        Ok(Some(label.text()))
    }
}

impl Drop for LockInner {
    fn drop(&mut self) {
        self.cancel_pending();
        if let Some(handler) = self.clicked.take() {
            self.button.disconnect_clicked(handler);
        }
    }
}

#[derive(Clone)]
pub struct LockButton(Rc<LockInner>);

impl WidgetObject for LockButton {
    fn connect_action_activation(
        &self,
        callback: crate::widget_object::WidgetActivationObserver,
    ) -> Result<
        Option<crate::widget_object::WidgetActivationConnection>,
        crate::widget_object::WidgetActivationError,
    > {
        crate::widget_object::WidgetActivationConnection::for_button(&self.button(), callback)
            .map(Some)
    }

    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        Ok(self.0.button.owned_image_children())
    }
}

impl LockButton {
    pub fn new(
        context: &MainContext,
        permission: Option<&Permission>,
    ) -> Result<Self, PermissionError> {
        Self::with_services(context, permission, None, None)
    }

    pub fn with_services(
        context: &MainContext,
        permission: Option<&Permission>,
        translations: Option<&crate::localization::TranslationContext>,
        icon_provider: Option<Rc<dyn ImageIconProvider>>,
    ) -> Result<Self, PermissionError> {
        let mut text = LOCK_TEXT_MESSAGES.map(|message| Some(message.to_owned()));
        if let Some(translations) = translations {
            for (value, message) in text.iter_mut().zip(LOCK_TEXT_MESSAGES) {
                let domain = Some(crate::localization::GTK_COMPAT_TRANSLATION_DOMAIN);
                let translated = translations.translate(domain, message);
                *value = Some(translated.map_err(presentation_error)?);
            }
        }
        let content = LockContent::new(icon_provider)?;
        let result = Self(Rc::new(LockInner {
            button: Button::new_empty(),
            content,
            context: context.clone(),
            permission: RefCell::new(None),
            pending: RefCell::new(None),
            text: RefCell::new(text),
            changed: Signal::new(),
            clicked: Cell::new(None),
            last_error: RefCell::new(None),
        }));
        let widget = result.widget();
        widget.set_constructed_type("GtkLockButton", "button");
        let weak = Rc::downgrade(&result.0);
        widget.set_owned_body_capture(move || {
            weak.upgrade()
                .map(|inner| OwnedWidget::new(LockButton(inner)))
        })?;
        let content = OwnedWidget::new(result.0.content.container.clone());
        result.button().set_child(Some(&content))?;
        widget
            .get_style_context()
            .map_err(presentation_error)?
            .add_class("lock")
            .map_err(presentation_error)?;
        let weak = Rc::downgrade(&result.0);
        let class = widget.style_class();
        let accessible_type = class.accessible_type().derive(move || {
            let class = LockAccessibleClass(weak.clone());
            Ok(crate::accessibility::Accessible::with_class(Rc::new(class)))
        });
        class
            .set_accessible_type(&accessible_type)
            .map_err(presentation_error)?;
        class.set_accessible_role(crate::accessibility::AccessibleRole::PUSH_BUTTON);
        let weak = Rc::downgrade(&result.0);
        let handler = result.0.button.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                let button = LockButton(inner);
                let outcome = button.schedule_permission_request();
                button.record(outcome);
            }
        })?;
        result.0.clicked.set(Some(handler));
        result.set_permission(permission)?;
        result.synchronize()?;
        Ok(result)
    }

    pub fn widget(&self) -> WidgetState {
        self.0.button.widget().clone()
    }

    pub fn button(&self) -> Button {
        self.0.button.clone()
    }

    pub fn image(&self) -> Image {
        self.0.content.image.clone()
    }

    fn record(&self, outcome: Result<(), PermissionError>) {
        if let Err(error) = outcome {
            *self.0.last_error.borrow_mut() = Some(error);
        }
    }

    pub fn get_permission(&self) -> Option<Permission> {
        self.0
            .permission
            .borrow()
            .as_ref()
            .map(|binding| binding.permission.clone())
    }

    /// Replacing the permission cancels a pending request and resynchronizes the button.
    pub fn set_permission(&self, permission: Option<&Permission>) -> Result<(), PermissionError> {
        // Terminal destroy: a destroyed lock button keeps its permission and text.
        self.widget().ensure_live()?;
        let same = match (self.get_permission(), permission) {
            (None, None) => true,
            (Some(old), Some(new)) => old.same_object(new),
            _ => false,
        };
        if same {
            return Ok(());
        }
        let binding = permission.map(|permission| {
            let weak = Rc::downgrade(&self.0);
            let handler = permission.connect_changed(move |_| {
                if let Some(inner) = weak.upgrade() {
                    let button = LockButton(inner);
                    let outcome = button.synchronize();
                    button.record(outcome);
                }
            });
            PermissionBinding {
                permission: permission.clone(),
                handler,
            }
        });
        self.0.cancel_pending();
        let old = self.0.permission.replace(binding);
        drop(old);
        self.synchronize()?;
        self.0.changed.emit(&LockButtonNotification {
            name: "permission",
            value: LockButtonValue::Permission(permission.cloned()),
        });
        Ok(())
    }

    pub fn property(&self, name: &str) -> Option<LockButtonValue> {
        if name == "permission" {
            return Some(LockButtonValue::Permission(self.get_permission()));
        }
        let index = TEXT_PROPERTIES
            .iter()
            .position(|property| *property == name)?;
        Some(LockButtonValue::Text(self.0.text.borrow()[index].clone()))
    }

    pub fn set_property(&self, name: &str, value: LockButtonValue) -> Result<(), PermissionError> {
        self.widget().ensure_live()?;
        if name == "permission" {
            let LockButtonValue::Permission(permission) = value else {
                return Err(PermissionError::Unavailable);
            };
            let changed = match (self.get_permission(), permission.as_ref()) {
                (None, None) => false,
                (Some(old), Some(new)) => !old.same_object(new),
                _ => true,
            };
            self.set_permission(permission.as_ref())?;
            // "permission" has no explicit-notify flag: an equal write still notifies.
            if !changed {
                self.0.changed.emit(&LockButtonNotification {
                    name: "permission",
                    value: LockButtonValue::Permission(permission),
                });
            }
            return Ok(());
        }
        let index = TEXT_PROPERTIES
            .iter()
            .position(|property| *property == name);
        let (Some(index), LockButtonValue::Text(text)) = (index, value) else {
            return Err(PermissionError::Unavailable);
        };
        // The text properties have no explicit-notify flag: an equal write still notifies.
        if self.0.text.borrow()[index] != text {
            self.0.text.borrow_mut()[index] = text.clone();
            self.synchronize()?;
        }
        self.0.changed.emit(&LockButtonNotification {
            name: TEXT_PROPERTIES[index],
            value: LockButtonValue::Text(text),
        });
        Ok(())
    }

    /// Apply GTK's update_state: icon, label page, tooltip, sensitivity and visibility.
    fn synchronize(&self) -> Result<(), PermissionError> {
        let state = self.get_permission().map_or(
            PermissionState {
                allowed: true,
                can_acquire: false,
                can_release: false,
            },
            |permission| permission.state(),
        );
        let text = self.0.text.borrow().clone();
        let (label, tooltip) = if state.allowed {
            (TEXT_LOCK, TOOLTIP_LOCK)
        } else if state.can_acquire {
            (TEXT_UNLOCK, TOOLTIP_UNLOCK)
        } else {
            (TEXT_UNLOCK, TOOLTIP_UNAVAILABLE)
        };
        let content = &self.0.content;
        let icon = Some(content.icons[label].clone());
        content
            .image
            .set_from_gicon(icon, crate::icon_set::IconSize::MENU)
            .map_err(presentation_error)?;
        for index in [TEXT_LOCK, TEXT_UNLOCK] {
            content.labels[index].set_text(text[index].as_deref().unwrap_or_default())?;
        }
        let page = if state.allowed {
            LOCK_PAGE
        } else {
            UNLOCK_PAGE
        };
        content
            .stack
            .set_visible_child_name(page)
            .map_err(presentation_error)?;
        if let Some(accessible) = self.widget().peek_accessible() {
            accessible.notify_name_changed();
        }
        let widget = self.widget();
        widget.set_tooltip_markup(text[tooltip].as_deref())?;
        widget.set_sensitive(state.allowed || state.can_acquire)?;
        widget.set_visible(!(state.allowed && !state.can_release))?;
        widget.queue_resize()?;
        Ok(())
    }

    /// A click acquires or releases the permission on the main context; while a request is
    /// pending further clicks are ignored.
    fn schedule_permission_request(&self) -> Result<(), PermissionError> {
        if self.0.pending.borrow().is_some() {
            return Ok(());
        }
        let Some(permission) = self.get_permission() else {
            return Ok(());
        };
        let state = permission.state();
        let action = if state.allowed {
            PermissionAction::Release
        } else {
            PermissionAction::Acquire
        };
        let possible = if state.allowed {
            state.can_release
        } else {
            state.can_acquire
        };
        if !possible {
            return Ok(());
        }
        let cancelled = Rc::new(Cell::new(false));
        let request = PendingGuard {
            button: Rc::downgrade(&self.0),
            cancelled: cancelled.clone(),
        };
        let task = self.0.context.spawn_local(async move {
            let result = permission
                .request_cancellable(action, request.cancelled.clone())
                .await;
            if let (Err(error), Some(inner)) = (result, request.button.upgrade()) {
                if !request.cancelled.get() {
                    *inner.last_error.borrow_mut() = Some(error);
                }
            }
        });
        *self.0.pending.borrow_mut() = Some(PendingRequest { task, cancelled });
        Ok(())
    }

    pub fn connect_notify(
        &self,
        callback: impl Fn(&LockButtonNotification) + 'static,
    ) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.changed.disconnect(handler)
    }

    /// Take the last error from a click, permission notification or asynchronous request.
    pub fn take_error(&self) -> Option<PermissionError> {
        self.0.last_error.borrow_mut().take()
    }
}

/// Owned by the request task; when the task finishes or is dropped without cancellation the
/// button forgets the pending request and resynchronizes.
struct PendingGuard {
    button: Weak<LockInner>,
    cancelled: Rc<Cell<bool>>,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        if self.cancelled.get() {
            return;
        }
        if let Some(inner) = self.button.upgrade() {
            inner.pending.borrow_mut().take();
            let button = LockButton(inner);
            if !button.widget().is_destroyed() {
                let outcome = button.synchronize();
                button.record(outcome);
            }
        }
    }
}
