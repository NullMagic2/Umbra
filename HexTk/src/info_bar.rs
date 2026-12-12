//! Module: hex_toolkit::info_bar
//! Purpose: Own revealed content, response actions and explicit InfoBar close behavior.
//! Created: 2026-10-25
//! Architecture: WidgetObject activation signals feed typed response/class callbacks through
//! weak bar connections. Revealer owns visibility; the Window owns default activation.
//! Reveal setters publish changed-only parent notifications; native theme transport, rendering
//! and reveal presentation remain separate services.
//! Reference: GTK3.24.52 GtkInfoBar API and gtkinfobar.c, GTK authors, LGPL-2.0-or-later.

use crate::box_layout::BoxOrientation;
use crate::dialog::ResponseId;
use crate::identity::OwnerId;
use crate::revealer::{Revealer, RevealerError, RevealerTransitionType};
use crate::signal::{HandlerId, Signal};
use crate::widget::{Button, WidgetError, WidgetState};
use crate::widget_box::{WidgetBox, WidgetBoxChildId, WidgetBoxError};
use crate::widget_object::{
    OwnedWidget, WidgetActivationConnection, WidgetActivationError, WidgetObject,
};
use crate::window::{WeakWindow, Window, WindowError};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

pub const INFO_BAR_SPACING: i16 = 6;
const NO_INFO_BAR_DEFAULT_RESPONSE: ResponseId = ResponseId::new(0);

// gtkinfobar.ui template and GtkInfoBar style-property defaults: content area spacing and border,
// vertical end-packed button box spacing (button-spacing) and border (action-area-border).
pub const INFO_BAR_CONTENT_SPACING: i16 = 16;
pub const INFO_BAR_CONTENT_BORDER: i16 = 8;
pub const INFO_BAR_BUTTON_SPACING: i16 = 6;
pub const INFO_BAR_ACTION_BORDER: i16 = 5;
const INFO_BAR_CLOSE_ICON: &str = "window-close-symbolic";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InfoBarMessageType {
    Info,
    Warning,
    Question,
    Error,
    Other,
}

impl InfoBarMessageType {
    fn css_class(self) -> Option<&'static str> {
        match self {
            Self::Info => Some("info"),
            Self::Warning => Some("warning"),
            Self::Question => Some("question"),
            Self::Error => Some("error"),
            Self::Other => None,
        }
    }

    fn accessible_name(self) -> Option<&'static str> {
        match self {
            Self::Info => Some("Information"),
            Self::Warning => Some("Warning"),
            Self::Question => Some("Question"),
            Self::Error => Some("Error"),
            Self::Other => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InfoBarActionId(OwnerId);

#[derive(Debug)]
pub enum InfoBarError {
    Activation(WidgetActivationError),
    Widget(WidgetError),
    Box(WidgetBoxError),
    Revealer(RevealerError),
    Window(WindowError),
    InvalidText,
    Style(crate::style_context::StyleContextError),
    WidgetStyle(crate::widget::WidgetStyleError),
    Accessible(crate::widget::WidgetAccessibleError),
    Locale(crate::localization::LocaleError),
    Gesture(crate::event_controller::ControllerError),
    ButtonStock(crate::widget::ButtonStockError),
    Layout(crate::widget_layout::WidgetLayoutError),
    ButtonBox(crate::button_box::ButtonBoxError),
    Image(crate::image::ImageError),
}

impl From<crate::widget_layout::WidgetLayoutError> for InfoBarError {
    fn from(error: crate::widget_layout::WidgetLayoutError) -> Self {
        Self::Layout(error)
    }
}

impl From<WidgetError> for InfoBarError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<WidgetBoxError> for InfoBarError {
    fn from(error: WidgetBoxError) -> Self {
        Self::Box(error)
    }
}

impl From<RevealerError> for InfoBarError {
    fn from(error: RevealerError) -> Self {
        Self::Revealer(error)
    }
}

impl From<WindowError> for InfoBarError {
    fn from(error: WindowError) -> Self {
        Self::Window(error)
    }
}

#[derive(Clone)]
pub struct InfoBarResponse {
    pub response: ResponseId,
    pub action: Option<InfoBarActionId>,
}

pub trait InfoBarClass {
    fn close(&self, _bar: &InfoBar) -> bool {
        false
    }

    fn response(&self, _bar: &InfoBar, _response: &InfoBarResponse) {}
}

/// One registered response widget; dropping it disconnects its activation signal.
struct Action {
    id: InfoBarActionId,
    response: ResponseId,
    object: OwnedWidget,
    _activation: Option<WidgetActivationConnection>,
}

struct InfoBarInner {
    root: WidgetBox,
    revealer: Revealer,
    body: WidgetBox,
    content: WidgetBox,
    actions: WidgetBox,
    action_box: crate::button_box::ButtonBox,
    close_button: Button,
    close_handler: Cell<Option<HandlerId>>,
    press: crate::gesture::GestureMultiPress,
    records: RefCell<Vec<Rc<Action>>>,
    message_type: Cell<InfoBarMessageType>,
    translations: RefCell<crate::localization::TranslationContext>,
    stock_registry: RefCell<crate::icon_set::StockRegistry>,
    stock_provider: RefCell<Option<Rc<dyn crate::image::ImageIconProvider>>>,
    show_close_button: Cell<bool>,
    default_response: Cell<ResponseId>,
    default_sensitive: Cell<bool>,
    class: RefCell<Option<Rc<dyn InfoBarClass>>>,
    default_window: RefCell<Option<WeakWindow>>,
    response: Signal<InfoBarResponse>,
    close: Signal<()>,
    last_error: RefCell<Option<InfoBarError>>,
}

impl Drop for InfoBarInner {
    fn drop(&mut self) {
        if let Some(handler) = self.close_handler.take() {
            self.close_button.disconnect_clicked(handler);
        }
        let _ = self.press.controller().detach();
    }
}

#[derive(Clone)]
pub struct InfoBar(Rc<InfoBarInner>);

impl WidgetObject for InfoBar {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.root.show_all_children()
    }
}

// Border-width of a template box child: the box is packed without expansion, so equal margins
// give the same request and content placement.
fn set_border(widget: &WidgetState, border: i16) -> Result<(), InfoBarError> {
    let margins = crate::widget_layout::WidgetMargins {
        left: border,
        right: border,
        top: border,
        bottom: border,
    };
    Ok(widget.set_margins(margins)?)
}

impl InfoBar {
    /// Build the gtkinfobar.ui template: a horizontal infobar box holding a slide-down revealer
    /// over content area, vertical end-layout action button box and the hidden close button.
    pub fn new() -> Result<Self, InfoBarError> {
        let root = WidgetBox::new(BoxOrientation::Horizontal, 0);
        root.widget().set_constructed_type("GtkInfoBar", "infobar");
        let revealer = Revealer::new();
        revealer.set_transition_type(RevealerTransitionType::SlideDown)?;
        revealer.widget().set_visible(true)?;
        let body = WidgetBox::new(BoxOrientation::Horizontal, INFO_BAR_SPACING);
        let content = WidgetBox::new(BoxOrientation::Horizontal, INFO_BAR_CONTENT_SPACING);
        set_border(&content.widget(), INFO_BAR_CONTENT_BORDER)?;
        let action_box = crate::button_box::ButtonBox::vertical();
        action_box
            .set_layout(crate::button_box::ButtonBoxStyle::End)
            .map_err(InfoBarError::ButtonBox)?;
        let actions = action_box.body();
        actions.set_spacing(INFO_BAR_BUTTON_SPACING)?;
        set_border(&actions.widget(), INFO_BAR_ACTION_BORDER)?;
        let close_button = Button::new_empty();
        let close_image = crate::image::Image::new_from_named_resource(
            INFO_BAR_CLOSE_ICON,
            crate::icon_set::IconSize::MENU,
            None,
        )
        .map_err(InfoBarError::Image)?;
        close_image.widget().set_visible(true)?;
        close_button.set_image(Some(&close_image))?;
        close_button.set_relief(crate::widget::ButtonRelief::None)?;
        let close = close_button.widget();
        close.set_alignment(
            crate::widget_layout::WidgetLayoutAxis::Vertical,
            crate::widget_layout::WidgetAlignment::Center,
        )?;
        close.set_receives_default(true)?;
        close.set_no_show_all(true)?;
        body.widget().set_visible(true)?;
        content.widget().set_visible(true)?;
        actions.widget().set_visible(true)?;
        body.pack_start(OwnedWidget::new(content.clone()), true, true, 0)?;
        body.pack_start(OwnedWidget::new(action_box.clone()), false, true, 0)?;
        body.pack_start(OwnedWidget::new(close_button.clone()), false, true, 0)?;
        revealer.set_child(Some(OwnedWidget::new(body.clone())))?;
        revealer.set_reveal_child(true)?;
        root.pack_start(OwnedWidget::new(revealer.clone()), true, true, 0)?;
        let press = crate::gesture::GestureMultiPress::new(&root.widget())
            .map_err(InfoBarError::Gesture)?;
        press.set_button(crate::gdk_event::GDK_BUTTON_PRIMARY);
        let result = Self(Rc::new(InfoBarInner {
            root,
            revealer,
            body,
            content,
            actions,
            action_box,
            close_button,
            close_handler: Cell::new(None),
            press,
            records: RefCell::new(Vec::new()),
            message_type: Cell::new(InfoBarMessageType::Other),
            translations: RefCell::new(crate::localization::TranslationContext::new()),
            stock_registry: RefCell::new(crate::icon_set::StockRegistry::new()),
            stock_provider: RefCell::new(None),
            default_response: Cell::new(NO_INFO_BAR_DEFAULT_RESPONSE),
            default_sensitive: Cell::new(false),
            class: RefCell::new(None),
            show_close_button: Cell::new(false),
            default_window: RefCell::new(None),
            response: Signal::new(),
            close: Signal::new(),
            last_error: RefCell::new(None),
        }));
        let weak = Rc::downgrade(&result.0);
        let handler = result.0.close_button.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                let bar = InfoBar(inner);
                let response = InfoBarResponse {
                    response: ResponseId::CLOSE,
                    action: None,
                };
                bar.keep_error(bar.emit_response(response, true));
            }
        })?;
        result.0.close_handler.set(Some(handler));
        // GObject dispose destroys the user handlers: a destroying emission stops.
        let weak = Rc::downgrade(&result.0);
        result.widget().connect_changed(move |change| {
            if let (crate::widget::WidgetChange::Destroyed, Some(inner)) = (change, weak.upgrade())
            {
                inner.response.disconnect_all();
                inner.close.disconnect_all();
            }
        })?;
        let weak = Rc::downgrade(&result.0);
        result.0.press.connect_pressed(move |_| {
            if let Some(inner) = weak.upgrade() {
                let bar = InfoBar(inner);
                bar.keep_error(bar.activate_default_response());
            }
        });
        result.set_message_type(InfoBarMessageType::Info)?;
        Ok(result)
    }

    pub fn new_with_buttons(buttons: &[(&str, ResponseId)]) -> Result<Self, InfoBarError> {
        let bar = Self::new()?;
        bar.add_buttons(buttons)?;
        Ok(bar)
    }

    /// Store a failure from a signal callback for take_source_error.
    fn keep_error(&self, result: Result<(), InfoBarError>) {
        if let Err(error) = result {
            self.0.last_error.replace(Some(error));
        }
    }

    pub fn widget(&self) -> WidgetState {
        self.0.root.widget()
    }

    pub fn revealer(&self) -> Revealer {
        self.0.revealer.clone()
    }

    pub fn body(&self) -> WidgetBox {
        self.0.body.clone()
    }

    pub fn close_button(&self) -> Button {
        self.0.close_button.clone()
    }

    pub fn get_content_area(&self) -> WidgetBox {
        self.0.content.clone()
    }

    pub fn get_action_area(&self) -> WidgetBox {
        self.0.actions.clone()
    }

    /// The action area as its GtkButtonBox, for layout and secondary-child policy.
    pub fn action_button_box(&self) -> crate::button_box::ButtonBox {
        self.0.action_box.clone()
    }

    pub fn get_message_type(&self) -> InfoBarMessageType {
        self.0.message_type.get()
    }

    pub fn set_message_type(&self, message: InfoBarMessageType) -> Result<(), InfoBarError> {
        let previous = self.0.message_type.replace(message);
        if previous == message {
            return Ok(());
        }
        let context = self
            .widget()
            .get_style_context()
            .map_err(InfoBarError::WidgetStyle)?;
        if let Some(class) = previous.css_class() {
            context.remove_class(class);
        }
        self.widget().queue_draw()?;
        self.refresh_message_accessible()?;
        if let Some(class) = message.css_class() {
            context.add_class(class).map_err(InfoBarError::Style)?;
        }
        self.widget().notify_property("message-type");
        Ok(())
    }

    fn refresh_message_accessible(&self) -> Result<(), InfoBarError> {
        let message = self.0.message_type.get();
        let name = message
            .accessible_name()
            .map(|name| {
                self.0.translations.borrow().translate(
                    Some(crate::localization::GTK_COMPAT_TRANSLATION_DOMAIN),
                    name,
                )
            })
            .transpose()
            .map_err(InfoBarError::Locale)?;
        let accessible = self
            .widget()
            .get_accessible()
            .map_err(InfoBarError::Accessible)?;
        accessible.set_role(crate::accessibility::AccessibleRole::INFO_BAR);
        if let Some(name) = name {
            accessible.set_name(Some(&name));
        }
        Ok(())
    }

    pub fn set_translation_context(
        &self,
        translations: &crate::localization::TranslationContext,
    ) -> Result<(), InfoBarError> {
        self.0.translations.replace(translations.clone());
        self.refresh_message_accessible()
    }

    pub fn get_show_close_button(&self) -> bool {
        self.0.show_close_button.get()
    }

    pub fn set_show_close_button(&self, show: bool) -> Result<(), InfoBarError> {
        if self.0.show_close_button.replace(show) == show {
            return Ok(());
        }
        let close = self.0.close_button.widget();
        let visibility = if close.is_destroyed() {
            Ok(())
        } else {
            close.set_visible(show)
        };
        self.widget().notify_property("show-close-button");
        Ok(visibility?)
    }

    /// The revealer's reveal-child; a destroyed bar's revealer is gone and reads false.
    pub fn get_revealed(&self) -> bool {
        !self.widget().is_destroyed() && self.0.revealer.reveal_child()
    }

    pub fn set_revealed(&self, reveal: bool) -> Result<(), InfoBarError> {
        if self.get_revealed() == reveal {
            return Ok(());
        }
        self.0.revealer.set_reveal_child(reveal)?;
        self.widget().notify_property("revealed");
        Ok(())
    }

    pub fn set_class(&self, class: Option<Rc<dyn InfoBarClass>>) {
        self.0.class.replace(class);
    }

    /// Registered actions whose widget is still a child of the action area, in insertion order.
    fn attached_actions(&self) -> Vec<(Rc<Action>, WidgetBoxChildId)> {
        let children = self.0.actions.snapshot().children;
        self.0
            .records
            .borrow()
            .iter()
            .filter_map(|action| {
                let widget = action.object.widget_state();
                children
                    .iter()
                    .find(|child| child.widget.shares_state_with(&widget))
                    .map(|child| (action.clone(), child.id))
            })
            .collect()
    }

    fn attached(&self, id: InfoBarActionId) -> Option<Rc<Action>> {
        self.attached_actions()
            .into_iter()
            .find_map(|(action, _)| (action.id == id).then_some(action))
    }

    /// Activatable objects emit their response through a weak bar callback; others keep only
    /// response metadata. Records of widgets removed from the action area are dropped.
    pub fn add_action_widget(
        &self,
        object: OwnedWidget,
        response: ResponseId,
    ) -> Result<InfoBarActionId, InfoBarError> {
        let child = self.0.actions.pack_start(object.clone(), false, false, 0)?;
        if response == ResponseId::HELP {
            self.0
                .action_box
                .set_child_secondary(child, true)
                .map_err(InfoBarError::ButtonBox)?;
        }
        self.route_action_widget(object, response)
    }

    /// The action-widgets element for a child the definition already put in the action area: it
    /// gets the response and activation routing without being packed again.
    pub(crate) fn register_action_widget(
        &self,
        object: OwnedWidget,
        response: ResponseId,
    ) -> Result<InfoBarActionId, InfoBarError> {
        self.route_action_widget(object, response)
    }

    fn route_action_widget(
        &self,
        object: OwnedWidget,
        response: ResponseId,
    ) -> Result<InfoBarActionId, InfoBarError> {
        let kept: Vec<_> = self
            .attached_actions()
            .into_iter()
            .map(|(a, _)| a)
            .collect();
        let retired = self.0.records.replace(kept);
        drop(retired);
        let id = InfoBarActionId(OwnerId::new());
        let weak = Rc::downgrade(&self.0);
        let activation = object
            .connect_action_activation(Rc::new(move || {
                let Some(bar) = weak.upgrade().map(InfoBar) else {
                    return;
                };
                if let Some(action) = bar.attached(id) {
                    let response = InfoBarResponse {
                        response: action.response,
                        action: Some(id),
                    };
                    bar.keep_error(bar.emit_response(response, false));
                }
            }))
            .map_err(InfoBarError::Activation)?;
        self.0.records.borrow_mut().push(Rc::new(Action {
            id,
            response,
            object,
            _activation: activation,
        }));
        Ok(id)
    }

    /// Registered actions still in the action area, as (id, response, widget).
    pub fn action_widgets(&self) -> Vec<(InfoBarActionId, ResponseId, OwnedWidget)> {
        self.attached_actions()
            .into_iter()
            .map(|(action, _)| (action.id, action.response, action.object.clone()))
            .collect()
    }

    pub fn add_button(
        &self,
        label: &str,
        response: ResponseId,
    ) -> Result<(InfoBarActionId, Button), InfoBarError> {
        if label.contains('\0') {
            return Err(InfoBarError::InvalidText);
        }
        let registry = self.0.stock_registry.borrow().clone();
        let provider = self.0.stock_provider.borrow().clone();
        let button = Button::new_with_mnemonic(label);
        button
            .set_stock_services(&registry, provider)
            .map_err(InfoBarError::ButtonStock)?;
        if registry.lookup(label).is_some() {
            button
                .set_use_stock(true)
                .map_err(InfoBarError::ButtonStock)?;
        }
        button.widget().set_can_default(true)?;
        button.widget().set_visible(true)?;
        let id = self.add_action_widget(OwnedWidget::new(button.clone()), response)?;
        Ok((id, button))
    }

    /// Future buttons use this registry and optional image resolver. Existing buttons keep
    /// their original services, which can be changed on Button itself.
    pub fn set_stock_services(
        &self,
        registry: &crate::icon_set::StockRegistry,
        provider: Option<Rc<dyn crate::image::ImageIconProvider>>,
    ) {
        self.0.stock_registry.replace(registry.clone());
        self.0.stock_provider.replace(provider);
    }

    /// Add buttons in order, stopping at the first failure.
    pub fn add_buttons(
        &self,
        buttons: &[(&str, ResponseId)],
    ) -> Result<Vec<(InfoBarActionId, Button)>, InfoBarError> {
        buttons
            .iter()
            .map(|(label, response)| self.add_button(label, *response))
            .collect()
    }

    pub fn set_response_sensitive(
        &self,
        response: ResponseId,
        sensitive: bool,
    ) -> Result<(), InfoBarError> {
        for (action, _) in self.attached_actions() {
            if action.response == response {
                action.object.widget_state().set_sensitive(sensitive)?;
            }
        }
        if self.0.default_response.get() == response {
            self.0.default_sensitive.set(sensitive);
            self.sync_default_style()?;
        }
        Ok(())
    }

    pub fn bind_default_window(&self, window: Option<&Window>) {
        self.0.default_window.replace(window.map(Window::downgrade));
    }

    /// Keyboard default uses the bound Window or the containing one; without a Window only
    /// body-click activation is set. Sensitivity follows the last matching action.
    pub fn set_default_response(&self, response: ResponseId) -> Result<(), InfoBarError> {
        let explicit = self
            .0
            .default_window
            .borrow()
            .as_ref()
            .and_then(WeakWindow::upgrade);
        let window = match explicit {
            Some(window) => Some(window),
            None => self.widget().containing_window()?,
        };
        let records = self.0.records.borrow().clone();
        let mut sensitive = true;
        for child in self.0.actions.snapshot().children {
            let Some(action) = records.iter().find(|action| {
                action.response == response
                    && child
                        .widget
                        .shares_state_with(&action.object.widget_state())
            }) else {
                continue;
            };
            if let Some(window) = window.as_ref().filter(|_| child.widget.can_default()) {
                window.set_default_widget(Some(&action.object))?;
            }
            sensitive = child.widget.is_sensitive();
        }
        self.0.default_response.set(response);
        self.0.default_sensitive.set(sensitive);
        self.sync_default_style()
    }

    fn sync_default_style(&self) -> Result<(), InfoBarError> {
        let context = self
            .widget()
            .get_style_context()
            .map_err(InfoBarError::WidgetStyle)?;
        if self.0.default_response.get() != NO_INFO_BAR_DEFAULT_RESPONSE
            && self.0.default_sensitive.get()
        {
            context.add_class("action").map_err(InfoBarError::Style)?;
        } else {
            context.remove_class("action");
        }
        Ok(())
    }

    pub fn get_default_response(&self) -> ResponseId {
        self.0.default_response.get()
    }

    /// Emit the default response when one is set and sensitive.
    pub fn activate_default_response(&self) -> Result<(), InfoBarError> {
        let response = self.0.default_response.get();
        if response == NO_INFO_BAR_DEFAULT_RESPONSE || !self.0.default_sensitive.get() {
            return Ok(());
        }
        self.emit_response(
            InfoBarResponse {
                response,
                action: None,
            },
            true,
        )
    }

    pub fn response(&self, response: ResponseId) -> Result<(), InfoBarError> {
        self.emit_response(
            InfoBarResponse {
                response,
                action: None,
            },
            false,
        )
    }

    /// Run response handlers, then the class handler; user responses need an interactive bar.
    fn emit_response(&self, response: InfoBarResponse, user: bool) -> Result<(), InfoBarError> {
        if user {
            self.widget().ensure_interactive()?;
        }
        self.0.response.emit(&response);
        let class = self.0.class.borrow().clone();
        if let Some(class) = class {
            class.response(self, &response);
        }
        Ok(())
    }

    /// Close action differs from the close button: emit CANCEL only if close is
    /// exposed or a still-admitted CANCEL action exists. It does not hide the bar.
    pub fn close(&self) -> Result<(), InfoBarError> {
        self.0.close.emit(&());
        let class = self.0.class.borrow().clone();
        if class.is_some_and(|class| class.close(self)) {
            return Ok(());
        }
        let cancel = self
            .attached_actions()
            .iter()
            .any(|(action, _)| action.response == ResponseId::CANCEL);
        if self.get_show_close_button() || cancel {
            self.response(ResponseId::CANCEL)?;
        }
        Ok(())
    }

    pub fn close_user(&self) -> Result<(), InfoBarError> {
        self.widget().ensure_interactive()?;
        self.close()
    }

    pub fn connect_response(&self, callback: impl Fn(&InfoBarResponse) + 'static) -> HandlerId {
        self.0.response.connect(callback)
    }

    pub fn connect_close(&self, callback: impl Fn(&()) + 'static) -> HandlerId {
        self.0.close.connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.response.disconnect(handler) || self.0.close.disconnect(handler)
    }

    pub fn take_source_error(&self) -> Option<InfoBarError> {
        self.0.last_error.borrow_mut().take()
    }
}
