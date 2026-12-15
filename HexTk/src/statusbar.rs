//! Module: hex_toolkit.statusbar
//! Purpose: Own context-qualified message stacks and an actual status-label body.
//! Created: 2026-10-25
//! Architecture: A spaced WidgetBox owns the template Frame, message area and Label;
//! ordered signals precede overridable text class hooks. Immutable payloads retain
//! GTK's push/pop histories under reentry. Builder XML parsing is external.
//! Provenance: GTK3.24.52 gtkstatusbar.c, GTK contributors, LGPL-2.0-or-later.
//! Stack algorithms and ownership are independently implemented in Rust.

use crate::accessibility::AccessibleRole;
use crate::box_layout::BoxOrientation;
use crate::frame::{Frame, FrameShadowType};
use crate::signal::{HandlerId, Signal};
use crate::text_layout::TextEllipsizeMode;
use crate::widget::{Label, WidgetError, WidgetState};
use crate::widget_box::WidgetBox;
use crate::widget_layout::{WidgetAlignment, WidgetLayoutAxis, WidgetLayoutError};
use crate::widget_object::{OwnedWidget, WidgetObject};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fmt;
use std::rc::{Rc, Weak};

/// Template spacing between the statusbar frame and packed siblings.
pub const STATUSBAR_SPACING: i16 = 2;

/// Template spacing inside the message area.
pub const STATUSBAR_MESSAGE_SPACING: i16 = 4;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StatusbarMessage {
    pub context_id: u32,
    pub message_id: u32,
    pub text: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StatusbarText {
    pub context_id: u32,
    pub text: Option<String>,
}

#[derive(Debug)]
pub enum StatusbarError {
    InvalidText,
    InvalidMessageId,
    Widget(WidgetError),
    Ownership(String),
}

impl fmt::Display for StatusbarError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "statusbar failed: {self:?}")
    }
}

impl std::error::Error for StatusbarError {}

impl From<WidgetError> for StatusbarError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

pub trait StatusbarClass {
    fn text_pushed(
        &self,
        statusbar: &Statusbar,
        event: &StatusbarText,
    ) -> Result<(), StatusbarError> {
        statusbar.update_text(event)
    }

    fn text_popped(
        &self,
        statusbar: &Statusbar,
        event: &StatusbarText,
    ) -> Result<(), StatusbarError> {
        statusbar.update_text(event)
    }
}

struct DefaultStatusbarClass;

impl StatusbarClass for DefaultStatusbarClass {}

struct StatusbarState {
    contexts: BTreeMap<String, u32>,
    messages: Vec<StatusbarMessage>,
    next_context: u32,
    next_message: u32,
}

struct StatusbarInner {
    root: WidgetBox,
    frame: Frame,
    area: WidgetBox,
    label: Label,
    state: RefCell<StatusbarState>,
    class: Rc<dyn StatusbarClass>,
    pushed: Signal<StatusbarText>,
    popped: Signal<StatusbarText>,
    base_handler: Cell<Option<HandlerId>>,
}

impl Drop for StatusbarInner {
    fn drop(&mut self) {
        if let Some(handler) = self.base_handler.take() {
            self.root.widget().disconnect_changed(handler);
        }
        self.root.widget().destroy();
        self.frame.widget().destroy();
        self.area.widget().destroy();
        self.label.widget().destroy();
    }
}

#[derive(Clone)]
pub struct Statusbar(Rc<StatusbarInner>);

#[derive(Clone)]
pub struct WeakStatusbar(Weak<StatusbarInner>);

impl WeakStatusbar {
    pub fn upgrade(&self) -> Option<Statusbar> {
        self.0.upgrade().map(Statusbar)
    }
}

impl WidgetObject for Statusbar {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        Ok(vec![OwnedWidget::new(self.0.frame.clone())])
    }
}

impl Statusbar {
    pub fn new() -> Result<Self, StatusbarError> {
        Self::with_class(Rc::new(DefaultStatusbarClass))
    }

    /// GTK3.24.52 gtkstatusbar.ui: a spaced box holding a shadowless frame around the message
    /// area, whose start-aligned label ellipsizes one paragraph at its end.
    pub fn with_class(class: Rc<dyn StatusbarClass>) -> Result<Self, StatusbarError> {
        let ownership = |error: &dyn fmt::Display| StatusbarError::Ownership(error.to_string());
        let root = WidgetBox::new(BoxOrientation::Horizontal, STATUSBAR_SPACING);
        root.widget()
            .set_constructed_type("GtkStatusbar", "statusbar");
        root.widget()
            .style_class()
            .set_accessible_role(AccessibleRole::STATUSBAR);
        let frame = Frame::new(None).map_err(|error| ownership(&error))?;
        frame
            .set_shadow_type(FrameShadowType::None)
            .map_err(|error| ownership(&error))?;
        let area = WidgetBox::new(BoxOrientation::Horizontal, STATUSBAR_MESSAGE_SPACING);
        let label = Label::new("");
        let layout = |error: WidgetLayoutError| ownership(&error);
        label
            .widget()
            .set_alignment(WidgetLayoutAxis::Horizontal, WidgetAlignment::Start)
            .map_err(layout)?;
        label
            .widget()
            .set_alignment(WidgetLayoutAxis::Vertical, WidgetAlignment::Center)
            .map_err(layout)?;
        label.set_ellipsize(TextEllipsizeMode::End)?;
        label.set_single_line_mode(true)?;
        label.widget().set_visible(true)?;
        area.widget().set_visible(true)?;
        frame.widget().set_visible(true)?;
        area.pack_start(OwnedWidget::new(label.clone()), true, true, 0)
            .map_err(|error| ownership(&error))?;
        frame
            .set_content(Some(OwnedWidget::new(area.clone())))
            .map_err(|error| ownership(&error))?;
        root.pack_start(OwnedWidget::new(frame.clone()), true, true, 0)
            .map_err(|error| ownership(&error))?;
        let bar = Self(Rc::new(StatusbarInner {
            root,
            frame,
            area,
            label,
            state: RefCell::new(StatusbarState {
                contexts: BTreeMap::new(),
                messages: Vec::new(),
                next_context: 1,
                next_message: 1,
            }),
            class,
            pushed: Signal::new(),
            popped: Signal::new(),
            base_handler: Cell::new(None),
        }));
        let weak = bar.downgrade();
        let handler = bar.widget().connect_changed(move |change| {
            if !matches!(change, crate::widget::WidgetChange::Destroyed) {
                return;
            }
            if let Some(bar) = weak.upgrade() {
                // GObject dispose drops every handler, pending ones of an emission included.
                bar.0.pushed.disconnect_all();
                bar.0.popped.disconnect_all();
                {
                    let mut state = bar.0.state.borrow_mut();
                    state.messages.clear();
                    state.contexts.clear();
                }
                bar.0.frame.widget().destroy();
                bar.0.area.widget().destroy();
                bar.0.label.widget().destroy();
            }
        })?;
        bar.0.base_handler.set(Some(handler));
        Ok(bar)
    }

    // Terminal destroy: a destroyed statusbar keeps no messages and emits nothing.
    fn live(&self) -> Result<(), StatusbarError> {
        Ok(self.widget().ensure_live()?)
    }

    pub fn downgrade(&self) -> WeakStatusbar {
        WeakStatusbar(Rc::downgrade(&self.0))
    }

    pub fn widget(&self) -> WidgetState {
        self.0.root.widget()
    }

    pub fn body(&self) -> WidgetBox {
        self.0.root.clone()
    }

    pub fn get_message_area(&self) -> WidgetBox {
        self.0.area.clone()
    }

    pub fn label(&self) -> Label {
        self.0.label.clone()
    }

    pub fn messages(&self) -> Vec<StatusbarMessage> {
        self.0
            .state
            .borrow()
            .messages
            .iter()
            .rev()
            .cloned()
            .collect()
    }

    pub fn get_context_id(&self, description: &str) -> Result<u32, StatusbarError> {
        statusbar_text(description)?;
        let mut state = self.0.state.borrow_mut();
        if let Some(id) = state.contexts.get(description) {
            return Ok(*id);
        }
        let id = state.next_context;
        state.next_context = id.wrapping_add(1);
        state.contexts.insert(description.to_owned(), id);
        Ok(id)
    }

    /// Pushes a message and returns its id after the text-pushed signal and class hook ran.
    pub fn push(&self, context_id: u32, text: &str) -> Result<u32, StatusbarError> {
        self.live()?;
        statusbar_text(text)?;
        let id = {
            let mut state = self.0.state.borrow_mut();
            let id = state.next_message;
            state.next_message = id.wrapping_add(1);
            state.messages.push(StatusbarMessage {
                context_id,
                message_id: id,
                text: text.to_owned(),
            });
            id
        };
        let event = StatusbarText {
            context_id,
            text: Some(text.to_owned()),
        };
        self.emit(&event, true)?;
        Ok(id)
    }

    /// Pop always emits the remaining global top, even if this context had no message; removing
    /// a hidden message emits nothing. Message IDs are independent of contexts.
    pub fn pop(&self, context_id: u32) -> Result<(), StatusbarError> {
        self.live()?;
        let event = {
            let mut state = self.0.state.borrow_mut();
            if let Some(index) = state
                .messages
                .iter()
                .rposition(|message| message.context_id == context_id)
            {
                state.messages.remove(index);
            }
            top_text(&state)
        };
        self.emit(&event, false)
    }

    pub fn remove(&self, context_id: u32, message_id: u32) -> Result<(), StatusbarError> {
        self.live()?;
        if message_id == 0 {
            return Err(StatusbarError::InvalidMessageId);
        }
        let matches = |message: &StatusbarMessage| {
            message.context_id == context_id && message.message_id == message_id
        };
        let top = self.0.state.borrow().messages.last().is_some_and(matches);
        if top {
            return self.pop(context_id);
        }
        self.0
            .state
            .borrow_mut()
            .messages
            .retain(|message| !matches(message));
        Ok(())
    }

    pub fn remove_all(&self, context_id: u32) -> Result<(), StatusbarError> {
        self.live()?;
        let event = {
            let mut state = self.0.state.borrow_mut();
            let top = state
                .messages
                .last()
                .is_some_and(|message| message.context_id == context_id);
            state
                .messages
                .retain(|message| message.context_id != context_id);
            top.then(|| top_text(&state))
        };
        match event {
            Some(event) => self.emit(&event, false),
            None => Ok(()),
        }
    }

    fn emit(&self, event: &StatusbarText, pushed: bool) -> Result<(), StatusbarError> {
        if pushed {
            self.0.pushed.emit(event);
            self.0.class.text_pushed(self, event)
        } else {
            self.0.popped.emit(event);
            self.0.class.text_popped(self, event)
        }
    }

    pub fn update_text(&self, event: &StatusbarText) -> Result<(), StatusbarError> {
        self.0
            .label
            .set_label(event.text.as_deref().unwrap_or_default())?;
        Ok(())
    }

    pub fn connect_text_pushed(&self, callback: impl Fn(&StatusbarText) + 'static) -> HandlerId {
        self.0.pushed.connect(callback)
    }

    pub fn connect_text_popped(&self, callback: impl Fn(&StatusbarText) + 'static) -> HandlerId {
        self.0.popped.connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.pushed.disconnect(handler) || self.0.popped.disconnect(handler)
    }
}

fn top_text(state: &StatusbarState) -> StatusbarText {
    match state.messages.last() {
        Some(message) => StatusbarText {
            context_id: message.context_id,
            text: Some(message.text.clone()),
        },
        None => StatusbarText {
            context_id: 0,
            text: None,
        },
    }
}

fn statusbar_text(text: &str) -> Result<(), StatusbarError> {
    if text.contains('\0') {
        Err(StatusbarError::InvalidText)
    } else {
        Ok(())
    }
}
