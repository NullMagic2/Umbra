//! Module: hex_toolkit.menu_button
//! Purpose: Connect a concrete toggle button to owned menus and anchored popovers.
//! Created: 2026-10-27
//! Architecture: Actual ToggleButton input controls popup visibility. Reverse close,
//! detach and input links are weak; owner identities tell current sources from replaced ones.
//! The default child is a themed arrow Image following the direction. ApplicationMenu
//! bindings build a model Popover or Menu; Menus open through their popup toplevel.
//! Provenance: GTK3.24.52 gtkmenubutton.c, GTK contributors, LGPL-2.0-or-later.

use crate::application::ApplicationMenu;
use crate::geometry::PixelRect;
use crate::identity::OwnerId;
use crate::menu::{Menu, MenuEnvironment, MenuError, MenuId};
use crate::popover::{Popover, PopoverAllocation, PopoverError, PopoverPosition};
use crate::signal::{HandlerId, Signal};
use crate::widget::{ToggleButton, WeakWidgetState, WidgetError, WidgetState};
use crate::widget_object::{OwnedWidget, WidgetObject};
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MenuButtonDirection {
    None,
    Up,
    #[default]
    Down,
    Left,
    Right,
}

impl MenuButtonDirection {
    fn position(self) -> PopoverPosition {
        match self {
            Self::Up => PopoverPosition::Top,
            Self::Down | Self::None => PopoverPosition::Bottom,
            Self::Left => PopoverPosition::Left,
            Self::Right => PopoverPosition::Right,
        }
    }

    /// gtkmenubutton.c set_arrow_type: the themed icon of the default arrow image.
    fn icon_name(self) -> &'static str {
        match self {
            Self::None => "open-menu-symbolic",
            Self::Up => "pan-up-symbolic",
            Self::Down => "pan-down-symbolic",
            Self::Left => "pan-start-symbolic",
            Self::Right => "pan-end-symbolic",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MenuButtonProperty {
    Popup,
    Popover,
    Direction,
    AlignWidget,
    MenuModel,
    UsePopover,
}

#[derive(Clone)]
pub enum MenuButtonValue {
    Popup(Option<Menu>),
    Popover(Option<Popover>),
    Direction(MenuButtonDirection),
    Widget(Option<WidgetState>),
    MenuModel(Option<ApplicationMenu>),
    UsePopover(bool),
}

#[derive(Debug)]
pub enum MenuButtonError {
    Widget(WidgetError),
    Menu(MenuError),
    Popover(PopoverError),
    InvalidAlignment,
    MissingPopup,
    WrongValue,
    Model(String),
    PopoverModel(crate::popover::PopoverModelError),
    Image(crate::image::ImageError),
    Cleanup {
        popover: Option<PopoverError>,
        menu: Option<MenuError>,
    },
}

impl From<WidgetError> for MenuButtonError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<MenuError> for MenuButtonError {
    fn from(error: MenuError) -> Self {
        Self::Menu(error)
    }
}

impl From<PopoverError> for MenuButtonError {
    fn from(error: PopoverError) -> Self {
        Self::Popover(error)
    }
}

impl std::fmt::Display for MenuButtonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "menu button: {self:?}")
    }
}

impl std::error::Error for MenuButtonError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(error) => Some(error),
            Self::Menu(error) => Some(error),
            Self::Popover(error) => Some(error),
            Self::PopoverModel(error) => Some(error),
            Self::Image(error) => Some(error),
            Self::Cleanup {
                popover: Some(error),
                ..
            } => Some(error),
            Self::Cleanup {
                menu: Some(error), ..
            } => Some(error),
            _ => None,
        }
    }
}

/// A popover anchored to this button; identity tells its closed callback whether
/// the popover is still the current source.
struct PopoverBinding {
    source: Popover,
    identity: OwnerId,
    closed: HandlerId,
}

impl PopoverBinding {
    fn release(self) -> Result<(), PopoverError> {
        self.source.disconnect_closed(self.closed);
        self.source.detach_relative_owned(self.identity)
    }
}

struct MenuBinding {
    source: Menu,
    identity: OwnerId,
    deactivate: HandlerId,
}

impl MenuBinding {
    fn release(self) -> Result<(), MenuError> {
        self.source.shell().disconnect(self.deactivate);
        if self.source.attachment_identity() == Some(self.identity) {
            self.source.detach()?;
        }
        Ok(())
    }
}

struct State {
    popup: Option<MenuBinding>,
    popover: Option<PopoverBinding>,
    direction: MenuButtonDirection,
    align: Option<WeakWidgetState>,
    arrow: Option<crate::image::Image>,
    menu_model: Option<ApplicationMenu>,
    use_popover: bool,
}

struct Inner {
    body: ToggleButton,
    state: RefCell<State>,
    changed: Signal<MenuButtonProperty>,
    last_error: RefCell<Option<MenuButtonError>>,
    environment: MenuEnvironment,
    notify_freeze: Cell<usize>,
    pending_notify: RefCell<Vec<MenuButtonProperty>>,
    base_handler: Cell<Option<HandlerId>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(handler) = self.base_handler.take() {
            self.body.widget().disconnect_changed(handler);
        }
        let state = self.state.get_mut();
        if let Some(binding) = state.popover.take() {
            let _ = binding.release();
        }
        if let Some(binding) = state.popup.take() {
            let _ = binding.release();
        }
    }
}

/// Batches property notifications like g_object_freeze_notify; the outermost drop
/// emits each pending property once, most recently queued first.
struct NotifyFreeze<'a>(&'a MenuButton);

impl Drop for NotifyFreeze<'_> {
    fn drop(&mut self) {
        let inner = &self.0.0;
        inner.notify_freeze.set(inner.notify_freeze.get() - 1);
        while inner.notify_freeze.get() == 0 {
            let Some(property) = inner.pending_notify.borrow_mut().pop() else {
                break;
            };
            inner.changed.emit(&property);
        }
    }
}

#[derive(Clone)]
pub struct MenuButton(Rc<Inner>);

#[derive(Clone)]
pub struct WeakMenuButton(Weak<Inner>);

impl WeakMenuButton {
    pub fn upgrade(&self) -> Option<MenuButton> {
        self.0.upgrade().map(MenuButton)
    }
}

impl WidgetObject for MenuButton {
    fn connect_action_activation(
        &self,
        callback: crate::widget_object::WidgetActivationObserver,
    ) -> Result<
        Option<crate::widget_object::WidgetActivationConnection>,
        crate::widget_object::WidgetActivationError,
    > {
        crate::widget_object::WidgetActivationConnection::for_button(
            &self.0.body.button(),
            callback,
        )
        .map(Some)
    }

    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.body.show_all_children()
    }

    fn forall_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.body.forall_children()
    }
}

impl Default for MenuButton {
    fn default() -> Self {
        Self::new()
    }
}

impl MenuButton {
    /// gtk_menu_button_init: a pan-down-symbolic arrow Image child, focus-on-click off,
    /// insensitive until a popup source is set, and the "popup" style class.
    pub fn new() -> Self {
        let button = Self(Rc::new(Inner {
            body: ToggleButton::new_empty(),
            state: RefCell::new(State {
                popup: None,
                popover: None,
                direction: MenuButtonDirection::Down,
                align: None,
                arrow: None,
                menu_model: None,
                use_popover: true,
            }),
            changed: Signal::new(),
            last_error: RefCell::new(None),
            environment: MenuEnvironment::default(),
            notify_freeze: Cell::new(0),
            pending_notify: RefCell::new(Vec::new()),
            base_handler: Cell::new(None),
        }));
        button
            .widget()
            .set_sensitive(false)
            .expect("fresh menu button is live");
        button
            .widget()
            .set_constructed_type("GtkMenuButton", "button");
        button
            .add_arrow()
            .expect("fresh menu button accepts its arrow");
        button
            .0
            .body
            .button()
            .set_focus_on_click(false)
            .expect("fresh menu button is live");
        button
            .widget()
            .get_style_context()
            .expect("fresh menu button style is live")
            .add_class("popup")
            .expect("fresh menu button style accepts its class");
        let weak = button.downgrade();
        button
            .0
            .body
            .connect_toggled(move |change| {
                if let Some(button) = weak.upgrade() {
                    if let Err(error) = button.toggle_popup(change.current) {
                        button.0.last_error.replace(Some(error));
                    }
                }
            })
            .expect("fresh toggle is live");
        let weak = button.downgrade();
        let handler = button
            .widget()
            .connect_changed(move |change| {
                if matches!(change, crate::widget::WidgetChange::Destroyed) {
                    if let Some(button) = weak.upgrade() {
                        button.cleanup_terminal();
                    }
                }
            })
            .expect("fresh menu button is live");
        button.0.base_handler.set(Some(handler));
        button
    }

    fn cleanup_terminal(&self) {
        let (model, popover, menu) = {
            let mut state = self.0.state.borrow_mut();
            state.align = None;
            (
                state.menu_model.take(),
                state.popover.take(),
                state.popup.take(),
            )
        };
        self.0.pending_notify.borrow_mut().clear();
        let popover = popover.and_then(|binding| binding.release().err());
        let menu = menu.and_then(|binding| binding.release().err());
        if popover.is_some() || menu.is_some() {
            self.0
                .last_error
                .replace(Some(MenuButtonError::Cleanup { popover, menu }));
        }
        drop(model);
    }

    pub fn widget(&self) -> WidgetState {
        self.0.body.widget().clone()
    }

    pub fn body(&self) -> ToggleButton {
        self.0.body.clone()
    }

    pub fn downgrade(&self) -> WeakMenuButton {
        WeakMenuButton(Rc::downgrade(&self.0))
    }

    fn notify(&self, property: MenuButtonProperty) {
        if self.0.notify_freeze.get() == 0 {
            self.0.changed.emit(&property);
            return;
        }
        let mut pending = self.0.pending_notify.borrow_mut();
        if !pending.contains(&property) {
            pending.push(property);
        }
    }

    fn freeze_notify(&self) -> NotifyFreeze<'_> {
        self.0.notify_freeze.set(self.0.notify_freeze.get() + 1);
        NotifyFreeze(self)
    }

    fn update_sensitive(&self) -> Result<(), WidgetError> {
        let has_source = {
            let state = self.0.state.borrow();
            state.popover.is_some() || state.popup.is_some()
        };
        self.widget().set_sensitive(has_source)
    }

    fn clear_menu_model(&self) {
        let old = self.0.state.borrow_mut().menu_model.take();
        if old.is_some() {
            drop(old);
            self.notify(MenuButtonProperty::MenuModel);
        }
    }

    pub fn get_menu_model(&self) -> Option<ApplicationMenu> {
        if self.widget().is_destroyed() {
            return None;
        }
        self.0.state.borrow().menu_model.clone()
    }

    pub fn get_use_popover(&self) -> bool {
        self.0.state.borrow().use_popover
    }

    pub fn set_use_popover(&self, value: bool) -> Result<(), MenuButtonError> {
        // Terminal destroy: every setter of a destroyed menu button refuses.
        self.widget().ensure_live()?;
        if self.get_use_popover() == value {
            return Ok(());
        }
        let _freeze = self.freeze_notify();
        self.0.state.borrow_mut().use_popover = value;
        let rebuilt = match self.get_menu_model() {
            Some(model) => self.set_menu_model(Some(&model)),
            None => Ok(()),
        };
        self.notify(MenuButtonProperty::UsePopover);
        rebuilt
    }

    /// Builds a model-bound Popover or Menu (per use-popover) and installs it as the source.
    pub fn set_menu_model(&self, model: Option<&ApplicationMenu>) -> Result<(), MenuButtonError> {
        self.widget().ensure_live()?;
        // One GObject freeze in GTK: menu-model and popover thaw first, then sensitive.
        let widget = self.widget();
        let _widget_freeze = widget.freeze_notify();
        let _freeze = self.freeze_notify();
        match model {
            Some(model) if self.get_use_popover() => {
                let popover = Popover::new(None)?;
                popover
                    .bind_model_with_icons(Some(model), None, self.0.environment.image_provider())
                    .map_err(MenuButtonError::PopoverModel)?;
                self.clear_menu_model();
                self.set_popover_source(Some(&popover))?;
                popover
                    .refresh_model_actions()
                    .map_err(MenuButtonError::PopoverModel)?;
            }
            Some(model) => {
                let menu = model
                    .create_menu(&self.0.environment)
                    .map_err(|error| MenuButtonError::Model(error.to_string()))?;
                OwnedWidget::new(menu.clone()).show_all()?;
                self.clear_menu_model();
                self.set_popup_source(Some(&menu))?;
            }
            None => {
                self.clear_menu_model();
                self.set_popup_source(None)?;
                self.set_popover_source(None)?;
            }
        }
        self.0.state.borrow_mut().menu_model = model.cloned();
        self.notify(MenuButtonProperty::MenuModel);
        Ok(())
    }

    pub fn get_popover(&self) -> Option<Popover> {
        self.0
            .state
            .borrow()
            .popover
            .as_ref()
            .map(|binding| binding.source.clone())
    }

    pub fn get_popup(&self) -> Option<Menu> {
        self.0
            .state
            .borrow()
            .popup
            .as_ref()
            .map(|binding| binding.source.clone())
    }

    pub fn get_direction(&self) -> MenuButtonDirection {
        self.0.state.borrow().direction
    }

    pub fn get_align_widget(&self) -> Option<WidgetState> {
        self.0
            .state
            .borrow()
            .align
            .as_ref()
            .and_then(WeakWidgetState::upgrade)
            .filter(|widget| !widget.is_destroyed())
    }

    // gtkmenubutton.c add_arrow: a shown Image child for the current direction.
    fn add_arrow(&self) -> Result<(), MenuButtonError> {
        let image = crate::image::Image::new();
        image
            .set_from_icon_name(
                Some(self.get_direction().icon_name()),
                crate::icon_set::IconSize::BUTTON,
            )
            .map_err(MenuButtonError::Image)?;
        image.widget().show()?;
        self.0
            .body
            .button()
            .set_child(Some(&OwnedWidget::new(image.clone())))?;
        self.0.state.borrow_mut().arrow = Some(image);
        Ok(())
    }

    /// The arrow Image while it is still the child.
    pub fn arrow_image(&self) -> Option<crate::image::Image> {
        let arrow = self.0.state.borrow().arrow.clone()?;
        let child = self.0.body.button().get_child()?;
        child
            .widget_state()
            .shares_state_with(&arrow.widget())
            .then_some(arrow)
    }

    /// gtk_menu_button_add: a new child replaces the arrow Image.
    pub fn set_child(&self, child: Option<&OwnedWidget>) -> Result<(), MenuButtonError> {
        self.0.state.borrow_mut().arrow = None;
        self.0.body.button().set_child(child)?;
        Ok(())
    }

    pub fn set_caption(&self, caption: &str) -> Result<(), MenuButtonError> {
        self.0.state.borrow_mut().arrow = None;
        self.0.body.set_label(caption)?;
        Ok(())
    }

    /// Restores the default arrow Image child.
    pub fn reset_caption(&self) -> Result<(), MenuButtonError> {
        self.add_arrow()
    }

    pub fn set_direction(&self, direction: MenuButtonDirection) -> Result<(), MenuButtonError> {
        self.widget().ensure_live()?;
        if self.get_direction() == direction {
            return Ok(());
        }
        self.0.state.borrow_mut().direction = direction;
        if let Some(arrow) = self.arrow_image() {
            arrow
                .set_from_icon_name(
                    Some(direction.icon_name()),
                    crate::icon_set::IconSize::BUTTON,
                )
                .map_err(MenuButtonError::Image)?;
        }
        if let Some(popover) = self.get_popover() {
            popover.set_position(direction.position())?;
        }
        self.notify(MenuButtonProperty::Direction);
        Ok(())
    }

    /// The anchor must contain the button: GTK requires gtk_widget_is_ancestor(button, anchor).
    pub fn set_align_widget(&self, widget: Option<&WidgetState>) -> Result<(), MenuButtonError> {
        self.widget().ensure_live()?;
        if let Some(widget) = widget {
            if !self.widget().is_ancestor(widget)? {
                return Err(MenuButtonError::InvalidAlignment);
            }
        }
        let unchanged = match (self.get_align_widget(), widget) {
            (None, None) => true,
            (Some(old), Some(new)) => old.shares_state_with(new),
            _ => false,
        };
        if !unchanged {
            self.0.state.borrow_mut().align = widget.map(WidgetState::downgrade);
            self.notify(MenuButtonProperty::AlignWidget);
        }
        Ok(())
    }

    /// Detaches the current popover and menu, closes them and deactivates the toggle.
    fn retire_sources(&self) -> Result<(), MenuButtonError> {
        let (popover, menu) = {
            let mut state = self.0.state.borrow_mut();
            (state.popover.take(), state.popup.take())
        };
        let mut result = Ok(());
        if let Some(binding) = popover {
            result = binding.release().map_err(MenuButtonError::from);
        }
        if let Some(binding) = menu {
            let closing = binding.source.popdown();
            let detached = binding.release();
            result = result.and(closing.and(detached).map_err(MenuButtonError::from));
        }
        let deactivated = self.0.body.set_active(false);
        let sensitive = self.update_sensitive();
        result.and(deactivated.and(sensitive).map_err(MenuButtonError::from))
    }

    /// gtk_menu_button_set_popover: every call notifies popover and menu-model; replacing a
    /// popup menu first notifies popup, as its nested set_popup (NULL) does.
    pub fn set_popover(&self, popover: Option<&Popover>) -> Result<(), MenuButtonError> {
        self.widget().ensure_live()?;
        let _freeze = self.freeze_notify();
        if popover.is_some() && self.get_popup().is_some() {
            self.notify(MenuButtonProperty::Popup);
            self.notify(MenuButtonProperty::MenuModel);
        }
        self.clear_menu_model();
        self.set_popover_source(popover)?;
        self.notify(MenuButtonProperty::Popover);
        self.notify(MenuButtonProperty::MenuModel);
        Ok(())
    }

    fn set_popover_source(&self, popover: Option<&Popover>) -> Result<(), MenuButtonError> {
        let unchanged = match (self.get_popover(), popover) {
            (None, None) => true,
            (Some(old), Some(new)) => old.widget().shares_state_with(&new.widget()),
            _ => false,
        };
        if unchanged {
            return Ok(());
        }
        self.retire_sources()?;
        if let Some(popover) = popover {
            let identity = OwnerId::new();
            let weak = self.downgrade();
            let closed = popover.connect_closed(move |_| {
                if let Some(button) = weak.upgrade() {
                    let current = button
                        .0
                        .state
                        .borrow()
                        .popover
                        .as_ref()
                        .is_some_and(|binding| binding.identity == identity);
                    if current {
                        let _ = button.0.body.set_active(false);
                    }
                }
            });
            let binding = PopoverBinding {
                source: popover.clone(),
                identity,
                closed,
            };
            let anchored = popover
                .set_relative_owned(Some(&self.widget()), identity, true)
                .and_then(|()| popover.set_position(self.get_direction().position()));
            if let Err(error) = anchored {
                let _ = binding.release();
                return Err(error.into());
            }
            self.0.state.borrow_mut().popover = Some(binding);
        }
        self.update_sensitive()?;
        self.notify(MenuButtonProperty::Popover);
        Ok(())
    }

    /// gtk_menu_button_set_popup: the same menu is a no-op; otherwise popup and menu-model
    /// notify, after popover when an installed popover is replaced.
    pub fn set_popup(&self, menu: Option<&Menu>) -> Result<(), MenuButtonError> {
        self.widget().ensure_live()?;
        let same = match (self.get_popup(), menu) {
            (None, None) => true,
            (Some(old), Some(new)) => old.id() == new.id(),
            _ => false,
        };
        if same {
            return Ok(());
        }
        let _freeze = self.freeze_notify();
        if menu.is_some() && self.get_popover().is_some() {
            self.notify(MenuButtonProperty::Popover);
            self.notify(MenuButtonProperty::MenuModel);
        }
        self.clear_menu_model();
        self.set_popup_source(menu)?;
        self.notify(MenuButtonProperty::Popup);
        self.notify(MenuButtonProperty::MenuModel);
        Ok(())
    }

    fn set_popup_source(&self, menu: Option<&Menu>) -> Result<(), MenuButtonError> {
        let unchanged = match (self.get_popup(), menu) {
            (None, None) => true,
            (Some(old), Some(new)) => old.id() == new.id(),
            _ => false,
        };
        if unchanged {
            return Ok(());
        }
        if menu.is_some_and(|menu| menu.get_attach_widget().is_some()) {
            return Err(MenuError::AlreadyAttached.into());
        }
        self.retire_sources()?;
        if let Some(menu) = menu {
            let weak = self.downgrade();
            let id = menu.id();
            let identity = OwnerId::new();
            let detacher = Rc::new(move |_: &_| {
                if let Some(button) = weak.upgrade() {
                    button.source_detached(id, identity);
                }
            });
            menu.attach_owned(&self.widget(), Some(detacher), identity)?;
            // menu_deactivate_cb: a deactivated menu releases the toggle.
            let weak = self.downgrade();
            let deactivate = menu.shell().connect_deactivate(move |_| {
                if let Some(button) = weak.upgrade() {
                    if let Err(error) = button.0.body.set_active(false) {
                        button.0.last_error.replace(Some(error.into()));
                    }
                }
            });
            let binding = MenuBinding {
                source: menu.clone(),
                identity,
                deactivate,
            };
            if let Err(error) = menu.widget().hide() {
                let _ = binding.release();
                return Err(error.into());
            }
            self.0.state.borrow_mut().popup = Some(binding);
        }
        self.update_sensitive()?;
        self.notify(MenuButtonProperty::Popup);
        Ok(())
    }

    fn source_detached(&self, source: MenuId, identity: OwnerId) {
        let retired = {
            let mut state = self.0.state.borrow_mut();
            let current = state.popup.as_ref().is_some_and(|binding| {
                binding.source.id() == source && binding.identity == identity
            });
            if !current {
                return;
            }
            state.popup.take()
        };
        drop(retired);
        let _ = self.0.body.set_active(false);
        let _ = self.update_sensitive();
        self.notify(MenuButtonProperty::Popup);
    }

    fn toggle_popup(&self, active: bool) -> Result<(), MenuButtonError> {
        if let Some(popover) = self.get_popover() {
            if active {
                popover.popup()?;
            } else {
                popover.popdown()?;
            }
        } else if let Some(menu) = self.get_popup() {
            let visible = menu.widget().is_visible();
            if active && !visible {
                let runtime = self.widget().current_event_runtime()?;
                let event = runtime
                    .as_ref()
                    .and_then(crate::context::EventRuntime::get_current_event);
                self.popup_menu(&menu)?;
                let keyboard = event.as_ref().is_none_or(|event| {
                    matches!(
                        event.get_event_type(),
                        crate::gdk_event::GdkEventType::KeyPress
                            | crate::gdk_event::GdkEventType::KeyRelease
                    )
                });
                if keyboard {
                    menu.shell().select_first(false)?;
                }
            } else if !active && visible {
                menu.popdown()?;
            }
        } else if active {
            self.0.body.set_active(false)?;
            return Err(MenuButtonError::MissingPopup);
        }
        Ok(())
    }

    /// gtkmenubutton.c popup_menu: direction and menu halign or valign pick hints and gravities;
    /// the Menu opens at the align widget or the button through its popup toplevel.
    fn popup_menu(&self, menu: &Menu) -> Result<(), MenuButtonError> {
        use crate::gdk_window::{GdkAnchorHints as H, GdkGravity as G};
        use crate::menu::{MenuProperty, MenuPropertyValue};
        use crate::widget_layout::WidgetAlignment as A;
        let direction = self.get_direction();
        let halign = menu.widget().horizontal_alignment();
        let valign = menu.widget().vertical_alignment();
        let constrain = H::SLIDE.union(H::RESIZE);
        let (hints, anchors) = match direction {
            MenuButtonDirection::Up => (
                Some(H::FLIP_Y.union(constrain)),
                match halign {
                    A::End => (G::NorthEast, G::SouthEast),
                    A::Center => (G::North, G::South),
                    _ => (G::NorthWest, G::SouthWest),
                },
            ),
            MenuButtonDirection::Down => (
                Some(H::FLIP_Y.union(constrain)),
                match halign {
                    A::End => (G::SouthEast, G::NorthEast),
                    A::Center => (G::South, G::North),
                    _ => (G::SouthWest, G::NorthWest),
                },
            ),
            MenuButtonDirection::Left => (
                Some(H::FLIP_X.union(constrain)),
                match valign {
                    A::End => (G::SouthWest, G::SouthEast),
                    A::Center => (G::West, G::East),
                    _ => (G::NorthWest, G::NorthEast),
                },
            ),
            MenuButtonDirection::Right => (
                Some(H::FLIP_X.union(constrain)),
                match valign {
                    A::End => (G::SouthEast, G::SouthWest),
                    A::Center => (G::East, G::West),
                    _ => (G::NorthEast, G::NorthWest),
                },
            ),
            MenuButtonDirection::None => (None, (G::SouthWest, G::NorthWest)),
        };
        if let Some(hints) = hints {
            menu.set_property(
                MenuProperty::AnchorHints,
                MenuPropertyValue::AnchorHints(hints),
            )?;
        }
        if direction == MenuButtonDirection::Down {
            menu.set_property(
                MenuProperty::MenuTypeHint,
                MenuPropertyValue::TypeHint(crate::gdk_window::GdkWindowTypeHint::DropdownMenu),
            )?;
        }
        let anchor = self.get_align_widget().unwrap_or_else(|| self.widget());
        match menu.popup_at_widget(&anchor, anchors.0, anchors.1) {
            // Without any display the menu can only be shown in place.
            Err(MenuError::MissingNativePopup) => menu.widget().show()?,
            result => result?,
        }
        Ok(())
    }

    /// Places the popover against the align widget's bounds when one is set, else the button's.
    pub fn allocate_popover(
        &self,
        button_bounds: PixelRect,
        alignment_bounds: Option<PixelRect>,
        window_bounds: PixelRect,
        width: u32,
        height: u32,
    ) -> Result<PopoverAllocation, MenuButtonError> {
        let popover = self.get_popover().ok_or(MenuButtonError::MissingPopup)?;
        let anchor = if self.get_align_widget().is_some() {
            alignment_bounds.ok_or(MenuButtonError::InvalidAlignment)?
        } else {
            button_bounds
        };
        Ok(popover.allocate(anchor, window_bounds, width, height)?)
    }

    pub fn property(&self, property: MenuButtonProperty) -> MenuButtonValue {
        match property {
            MenuButtonProperty::Popup => MenuButtonValue::Popup(self.get_popup()),
            MenuButtonProperty::Popover => MenuButtonValue::Popover(self.get_popover()),
            MenuButtonProperty::Direction => MenuButtonValue::Direction(self.get_direction()),
            MenuButtonProperty::AlignWidget => MenuButtonValue::Widget(self.get_align_widget()),
            MenuButtonProperty::MenuModel => MenuButtonValue::MenuModel(self.get_menu_model()),
            MenuButtonProperty::UsePopover => MenuButtonValue::UsePopover(self.get_use_popover()),
        }
    }

    pub fn set_property(
        &self,
        property: MenuButtonProperty,
        value: MenuButtonValue,
    ) -> Result<(), MenuButtonError> {
        self.widget().ensure_live()?;
        match (property, value) {
            (MenuButtonProperty::Popup, MenuButtonValue::Popup(value)) => {
                self.set_popup(value.as_ref())
            }
            (MenuButtonProperty::Popover, MenuButtonValue::Popover(value)) => {
                self.set_popover(value.as_ref())
            }
            (MenuButtonProperty::Direction, MenuButtonValue::Direction(value)) => {
                self.set_direction(value)
            }
            (MenuButtonProperty::AlignWidget, MenuButtonValue::Widget(value)) => {
                self.set_align_widget(value.as_ref())
            }
            (MenuButtonProperty::MenuModel, MenuButtonValue::MenuModel(value)) => {
                self.set_menu_model(value.as_ref())
            }
            (MenuButtonProperty::UsePopover, MenuButtonValue::UsePopover(value)) => {
                self.set_use_popover(value)
            }
            _ => Err(MenuButtonError::WrongValue),
        }
    }

    pub fn connect_changed(&self, callback: impl Fn(&MenuButtonProperty) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, id: HandlerId) -> bool {
        self.0.changed.disconnect(id)
    }

    /// Takes the last error from toggle-driven popups or destroy-time cleanup.
    pub fn take_error(&self) -> Option<MenuButtonError> {
        self.0.last_error.borrow_mut().take()
    }
}
