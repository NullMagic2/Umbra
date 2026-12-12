//! Module: hex_toolkit.model_button
//! Purpose: Compose real model-menu content with a class-drawn role indicator gadget.
//! Created: 2026-10-27
//! Architecture: Button owns an actual Image/Label content box; the Button class delegates
//! measure, allocate and draw of the check, radio or arrow builtin-icon node to this module
//! while not iconic, and iconic buttons take the plain Button path under the button node.
//! Parent/body discovery supplies Stack/Popover actions, with weak explicit hosts retained as
//! ancestry-qualified fallbacks; property observers use Widget's notify queue.
//! Provenance: GTK3.24.52 gtkmodelbutton.c, LGPL-2.0-or-later.

use crate::box_layout::BoxOrientation;
use crate::geometry::{GdkRectangle, LogicalRect};
use crate::icon_set::IconSize;
use crate::image::{Image, ImageGicon, ImageIconProvider, ImagePixels, ImageStorageType};
use crate::popover::{Popover, PopoverMenu, WeakPopover};
use crate::signal::HandlerId;
use crate::stack::{Stack, WeakStack};
use crate::style_context::StyleCapture;
use crate::widget::{
    Button, ButtonRelief, Label, WidgetClassError, WidgetDrawContext, WidgetError, WidgetState,
    WidgetStateFlags,
};
use crate::widget_box::WidgetBox;
use crate::widget_layout::{
    WidgetAlignment, WidgetAxisSize, WidgetLayoutAxis, WidgetLayoutDirection,
};
use crate::widget_object::{OwnedWidget, WidgetObject};
use crate::widget_path::WidgetPathState;
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::Arc;

pub const MODEL_BUTTON_CONTENT_GAP: u32 = 6;
/// GtkBuiltinIcon's size when the indicator node sets no CSS min-width or min-height.
const MODEL_BUTTON_INDICATOR_DEFAULT_SIZE: u32 = 16;
const MODEL_BUTTON_ICONIC_NODE: &str = "button";
const MODEL_BUTTON_ICONIC_CLASSES: [&str; 2] = ["model", "image-button"];
const ARROW_LEFT_ANGLE: f64 = 3.0 * std::f64::consts::FRAC_PI_2;
const ARROW_RIGHT_ANGLE: f64 = std::f64::consts::FRAC_PI_2;
const MODEL_BUTTON_NOTIFY_DETAILS: &[&str] = &[
    "role",
    "icon",
    "text",
    "use-markup",
    "active",
    "menu-name",
    "inverted",
    "centered",
    "iconic",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ModelButtonRole {
    Normal,
    Check,
    Radio,
}

#[derive(Clone)]
pub enum ModelButtonValue {
    Bool(bool),
    Text(Option<String>),
    Role(ModelButtonRole),
    Icon(Option<Arc<ImageGicon>>),
}

#[derive(Debug)]
pub enum ModelButtonError {
    Widget(WidgetError),
    Image(crate::image::ImageError),
    Paint(crate::widget_paint::WidgetPaintError),
    Source(String),
    InvalidValue,
    Unsupported(&'static str),
}

impl std::fmt::Display for ModelButtonError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "model button: {self:?}")
    }
}

impl std::error::Error for ModelButtonError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(error) => Some(error),
            Self::Image(error) => Some(error),
            Self::Paint(error) => Some(error),
            _ => None,
        }
    }
}

fn source(error: impl std::fmt::Display) -> ModelButtonError {
    ModelButtonError::Source(error.to_string())
}

#[derive(Clone)]
struct State {
    role: ModelButtonRole,
    active: bool,
    centered: bool,
    iconic: bool,
    inverted: bool,
    menu_name: Option<String>,
}

impl State {
    fn needs_indicator(&self) -> bool {
        self.role != ModelButtonRole::Normal || self.menu_name.is_some()
    }

    // gtk_model_button_update_state: a check or radio node is checked while active, except on a
    // submenu opener.
    fn indicator_checked(&self) -> bool {
        self.role != ModelButtonRole::Normal && self.active && self.menu_name.is_none()
    }

    // update_node_name: the indicator node's name and visibility; iconic buttons hide it.
    fn indicator_node(&self) -> (&'static str, bool) {
        let (name, visible) = match self.role {
            ModelButtonRole::Normal if self.menu_name.is_some() => ("arrow", true),
            ModelButtonRole::Normal => ("check", false),
            ModelButtonRole::Check => ("check", true),
            ModelButtonRole::Radio => ("radio", true),
        };
        (name, visible && !self.iconic)
    }
}

struct Inner {
    button: Button,
    content: WidgetBox,
    label: Label,
    image: Image,
    state: RefCell<State>,
    indicator_allocation: Cell<Option<GdkRectangle>>,
    hosts: RefCell<(Option<WeakStack>, Option<WeakPopover>)>,
    clicked: Cell<Option<HandlerId>>,
    error: RefCell<Option<ModelButtonError>>,
    notify_handlers: RefCell<Vec<HandlerId>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(handler) = self.clicked.take() {
            self.button.disconnect_clicked(handler);
        }
        for handler in self.notify_handlers.get_mut().drain(..) {
            self.button.widget().disconnect_notify(handler);
        }
    }
}

#[derive(Clone)]
pub struct ModelButton(Rc<Inner>);

#[derive(Clone)]
pub struct WeakModelButton(Weak<Inner>);

impl WeakModelButton {
    pub fn upgrade(&self) -> Option<ModelButton> {
        self.0.upgrade().map(ModelButton)
    }
}

impl WidgetObject for ModelButton {
    fn connect_action_activation(
        &self,
        callback: crate::widget_object::WidgetActivationObserver,
    ) -> Result<
        Option<crate::widget_object::WidgetActivationConnection>,
        crate::widget_object::WidgetActivationError,
    > {
        crate::widget_object::WidgetActivationConnection::for_button(&self.0.button, callback)
            .map(Some)
    }

    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.button.show_all_children()
    }

    fn forall_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.button.forall_children()
    }
}

impl ModelButton {
    pub fn new() -> Result<Self, ModelButtonError> {
        let button = Button::new("");
        button
            .widget()
            .set_constructed_type("GtkModelButton", "modelbutton");
        button.set_relief(ButtonRelief::None).map_err(source)?;
        let content = WidgetBox::new(BoxOrientation::Horizontal, MODEL_BUTTON_CONTENT_GAP as i16);
        content.widget().set_visible(true).map_err(source)?;
        let label = Label::new("");
        label.set_xalign(0.0).map_err(source)?;
        label
            .set_mnemonic_widget(Some(button.widget()))
            .map_err(source)?;
        let image = Image::new();
        content
            .pack_start(OwnedWidget::new(image.clone()), false, true, 0)
            .map_err(source)?;
        content
            .pack_start(OwnedWidget::new(label.clone()), false, true, 0)
            .map_err(source)?;
        button
            .set_child(Some(&OwnedWidget::new(content.clone())))
            .map_err(source)?;
        let value = Self(Rc::new(Inner {
            button,
            content,
            label,
            image,
            indicator_allocation: Cell::new(None),
            state: RefCell::new(State {
                role: ModelButtonRole::Normal,
                active: false,
                centered: false,
                iconic: false,
                inverted: false,
                menu_name: None,
            }),
            hosts: RefCell::new((None, None)),
            clicked: Cell::new(None),
            error: RefCell::new(None),
            notify_handlers: RefCell::new(Vec::new()),
        }));
        let weak = Rc::downgrade(&value.0);
        let handler = value
            .button()
            .connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade() {
                    let value = ModelButton(inner);
                    if let Err(error) = value.clicked_default() {
                        value.0.error.replace(Some(error));
                    }
                }
            })
            .map_err(source)?;
        value.0.clicked.set(Some(handler));
        value.widget().tag_model_button(value.downgrade());
        value
            .widget()
            .install_action_presentation(Some(Rc::new(value.action_presentation())))
            .map_err(source)?;
        Ok(value)
    }

    /// Lets an action helper read and write active and assign the role from its state type.
    fn action_presentation(&self) -> crate::action::WidgetActionPresentation {
        use crate::action::{WidgetActionRole, WidgetActionSyncError};
        let upgrade = |weak: &std::rc::Weak<Inner>| {
            weak.upgrade()
                .map(ModelButton)
                .ok_or(WidgetActionSyncError::Stale)
        };
        let sync_error =
            |error: ModelButtonError| WidgetActionSyncError::Source(Some(Box::new(error)));
        let (read, write, role) = (
            Rc::downgrade(&self.0),
            Rc::downgrade(&self.0),
            Rc::downgrade(&self.0),
        );
        crate::action::WidgetActionPresentation::toggle(
            move || Ok(upgrade(&read)?.0.state.borrow().active),
            move |active| {
                upgrade(&write)?
                    .set_property("active", ModelButtonValue::Bool(active))
                    .map_err(sync_error)
            },
        )
        .with_role(move |role_value| {
            let role_value = match role_value {
                WidgetActionRole::Normal => ModelButtonRole::Normal,
                WidgetActionRole::Check => ModelButtonRole::Check,
                WidgetActionRole::Radio => ModelButtonRole::Radio,
            };
            upgrade(&role)?
                .set_property("role", ModelButtonValue::Role(role_value))
                .map_err(sync_error)
        })
    }

    pub fn widget(&self) -> WidgetState {
        self.0.button.widget().clone()
    }

    pub fn downgrade(&self) -> WeakModelButton {
        WeakModelButton(Rc::downgrade(&self.0))
    }

    pub fn button(&self) -> Button {
        self.0.button.clone()
    }

    pub fn content(&self) -> WidgetBox {
        self.0.content.clone()
    }

    pub fn label(&self) -> Label {
        self.0.label.clone()
    }

    pub fn image(&self) -> Image {
        self.0.image.clone()
    }

    /// Takes the last error from the default clicked handler.
    pub fn take_error(&self) -> Option<ModelButtonError> {
        self.0.error.borrow_mut().take()
    }

    /// Applies the iconic node (button.model.image-button, normal relief, checked node state),
    /// centering and icon/label visibility like gtk_model_button_set_iconic and update_state.
    fn synchronize(&self) -> Result<(), ModelButtonError> {
        let state = self.0.state.borrow().clone();
        let widget = self.widget();
        let relief = if state.iconic {
            ButtonRelief::Normal
        } else {
            ButtonRelief::None
        };
        self.button().set_relief(relief).map_err(source)?;
        let node = state.iconic.then_some(MODEL_BUTTON_ICONIC_NODE);
        widget.set_css_node_name(node).map_err(source)?;
        let context = widget.get_style_context().map_err(source)?;
        for class in MODEL_BUTTON_ICONIC_CLASSES {
            if state.iconic {
                context.add_class(class).map_err(source)?;
            } else {
                context.remove_class(class);
            }
        }
        if state.iconic && state.indicator_checked() {
            widget
                .set_state_flags(WidgetStateFlags::CHECKED, false)
                .map_err(source)?;
        } else {
            widget
                .unset_state_flags(WidgetStateFlags::CHECKED)
                .map_err(source)?;
        }
        let alignment = if state.centered {
            WidgetAlignment::Center
        } else {
            WidgetAlignment::Fill
        };
        self.content()
            .widget()
            .set_alignment(WidgetLayoutAxis::Horizontal, alignment)
            .map_err(source)?;
        let has_icon = self.image().storage_type() != ImageStorageType::Empty;
        let has_text = !self.label().text().is_empty();
        self.image()
            .widget()
            .set_visible(has_icon && (state.iconic || !has_text))
            .map_err(source)?;
        self.label()
            .widget()
            .set_visible(has_text && (!state.iconic || !has_icon))
            .map_err(source)
    }

    /// Label parsing can commit the markup flag while keeping the old text; notification
    /// follows the flag, and the parse error is returned after synchronization.
    fn set_markup_property(&self, enabled: bool) -> Result<(), ModelButtonError> {
        let before = self.label().use_markup();
        if before == enabled {
            return Ok(());
        }
        let result = self.label().set_use_markup(enabled);
        self.synchronize()?;
        if result.is_ok()
            || self.label().use_markup() != before
            || matches!(result, Err(WidgetError::InvalidMarkup))
        {
            self.widget().notify_property("use-markup");
        }
        result.map_err(ModelButtonError::Widget)
    }

    pub fn set_property(
        &self,
        name: &str,
        value: ModelButtonValue,
    ) -> Result<(), ModelButtonError> {
        // Terminal destroy: a destroyed model button keeps every property.
        self.widget()
            .ensure_live()
            .map_err(ModelButtonError::Widget)?;
        let property = match (name, value) {
            ("text", ModelButtonValue::Text(value)) => {
                self.label()
                    .set_text_with_mnemonic(value.unwrap_or_default())
                    .map_err(source)?;
                "text"
            }
            ("icon", ModelButtonValue::Icon(value)) => {
                self.image()
                    .set_from_gicon(value, IconSize::MENU)
                    .map_err(ModelButtonError::Image)?;
                "icon"
            }
            ("use-markup", ModelButtonValue::Bool(value)) => {
                return self.set_markup_property(value);
            }
            (name, value) => {
                let mut state = self.0.state.borrow_mut();
                let (property, changed) = match (name, value) {
                    ("role", ModelButtonValue::Role(value)) => {
                        ("role", std::mem::replace(&mut state.role, value) != value)
                    }
                    ("active", ModelButtonValue::Bool(value)) => (
                        "active",
                        std::mem::replace(&mut state.active, value) != value,
                    ),
                    ("centered", ModelButtonValue::Bool(value)) => (
                        "centered",
                        std::mem::replace(&mut state.centered, value) != value,
                    ),
                    ("iconic", ModelButtonValue::Bool(value)) => (
                        "iconic",
                        std::mem::replace(&mut state.iconic, value) != value,
                    ),
                    ("inverted", ModelButtonValue::Bool(value)) => (
                        "inverted",
                        std::mem::replace(&mut state.inverted, value) != value,
                    ),
                    ("menu-name", ModelButtonValue::Text(value)) => {
                        state.menu_name = value;
                        ("menu-name", true)
                    }
                    _ => return Err(ModelButtonError::InvalidValue),
                };
                if !changed {
                    return Ok(());
                }
                property
            }
        };
        self.synchronize()?;
        if property == "active" {
            self.widget().queue_draw().map_err(source)?;
        } else {
            self.widget().queue_resize().map_err(source)?;
        }
        self.widget().notify_property(property);
        Ok(())
    }

    pub fn get_property(&self, name: &str) -> Result<ModelButtonValue, ModelButtonError> {
        let state = self.0.state.borrow().clone();
        Ok(match name {
            "role" => ModelButtonValue::Role(state.role),
            "active" => ModelButtonValue::Bool(state.active),
            "centered" => ModelButtonValue::Bool(state.centered),
            "iconic" => ModelButtonValue::Bool(state.iconic),
            "inverted" => ModelButtonValue::Bool(state.inverted),
            "menu-name" => ModelButtonValue::Text(state.menu_name),
            "text" => ModelButtonValue::Text(Some(self.label().text())),
            "icon" => ModelButtonValue::Icon(self.image().get_gicon().0),
            "use-markup" => ModelButtonValue::Bool(self.label().use_markup()),
            _ => return Err(ModelButtonError::InvalidValue),
        })
    }

    pub fn set_icon_provider(
        &self,
        provider: Option<Rc<dyn ImageIconProvider>>,
    ) -> Result<(), ModelButtonError> {
        self.image().set_icon_provider(provider).map_err(source)?;
        self.synchronize()
    }

    pub fn set_pixels(&self, pixels: Option<Arc<ImagePixels>>) -> Result<(), ModelButtonError> {
        if let Some(pixels) = pixels {
            self.image().set_from_pixels(Some(pixels)).map_err(source)?;
        } else {
            self.image().clear().map_err(source)?;
        }
        self.synchronize()
    }

    pub fn set_menu_hosts(&self, stack: Option<&Stack>, popover: Option<&Popover>) {
        self.0
            .hosts
            .replace((stack.map(Stack::downgrade), popover.map(Popover::downgrade)));
    }

    fn has_ancestor(&self, expected: &WidgetState) -> bool {
        let mut current = self.widget().container_parent();
        while let Some(widget) = current {
            if widget.shares_state_with(expected) {
                return true;
            }
            current = widget.container_parent();
        }
        false
    }

    /// Returns the first container ancestor for which probe finds a host.
    fn find_ancestor<R>(
        &self,
        mut probe: impl FnMut(&WidgetState) -> Result<Option<R>, ModelButtonError>,
    ) -> Result<Option<R>, ModelButtonError> {
        let mut current = self.widget().checked_container_parent().map_err(source)?;
        while let Some(widget) = current {
            if let Some(found) = probe(&widget)? {
                return Ok(Some(found));
            }
            current = widget.checked_container_parent().map_err(source)?;
        }
        Ok(None)
    }

    /// Switches the enclosing Stack to menu-name, or pops down the enclosing Popover for a
    /// plain item; explicit hosts are used only when they are real ancestors.
    fn clicked_default(&self) -> Result<(), ModelButtonError> {
        let (menu_name, role) = {
            let state = self.0.state.borrow();
            (state.menu_name.clone(), state.role)
        };
        let (explicit_stack, explicit_popover) = self.0.hosts.borrow().clone();
        if let Some(name) = menu_name {
            let stack = match self.find_ancestor(|widget| typed_body(widget, Stack::clone))? {
                Some(stack) => Some(stack),
                None => explicit_stack
                    .and_then(|stack| stack.upgrade())
                    .filter(|stack| self.has_ancestor(&stack.widget())),
            };
            if let Some(stack) = stack {
                if stack.child_by_name(&name).is_some() {
                    stack.set_visible_child_name(&name).map_err(source)?;
                }
            }
        } else if role == ModelButtonRole::Normal {
            let found = self.find_ancestor(|widget| {
                if let Some(popover) = typed_body(widget, Popover::clone)? {
                    return Ok(Some(popover));
                }
                typed_body(widget, |menu: &PopoverMenu| Popover::clone(menu))
            })?;
            let popover = match found {
                Some(popover) => Some(popover),
                None => explicit_popover
                    .and_then(|popover| popover.upgrade())
                    .filter(|popover| self.has_ancestor(&popover.widget())),
            };
            if let Some(popover) = popover {
                popover.popdown().map_err(source)?;
            }
        }
        Ok(())
    }

    pub fn connect_changed(&self, callback: impl Fn(&&'static str) + 'static) -> HandlerId {
        let handler = self
            .widget()
            .connect_notify_details(MODEL_BUTTON_NOTIFY_DETAILS, move |event| {
                callback(&event.name)
            });
        self.0.notify_handlers.borrow_mut().push(handler);
        handler
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        let removed = {
            let mut handlers = self.0.notify_handlers.borrow_mut();
            handlers
                .iter()
                .position(|known| *known == handler)
                .map(|index| handlers.remove(index))
        };
        removed.is_some_and(|handler| self.widget().disconnect_notify(handler))
    }
}

fn typed_body<T: WidgetObject, R>(
    widget: &WidgetState,
    map: impl FnOnce(&T) -> R,
) -> Result<Option<R>, ModelButtonError> {
    let body = widget.capture_typed_owned_body::<T>().map_err(source)?;
    Ok(body
        .as_ref()
        .and_then(|body| body.downcast_ref::<T>())
        .map(map))
}

fn class_error(error: impl std::error::Error + 'static) -> WidgetClassError {
    WidgetClassError::Drawing(Box::new(error))
}

/// A non-iconic ModelButton's indicator node (None while hidden) and side for one Button layout
/// pass; the Button class supplies the CSS box and the inner content rectangle around it.
pub(crate) struct ModelButtonLayout {
    button: ModelButton,
    indicator: Option<StyleCapture>,
    state: State,
    left: bool,
}

impl ModelButtonLayout {
    pub(crate) fn capture(button: &ModelButton) -> Result<Option<Self>, WidgetClassError> {
        let state = button.0.state.borrow().clone();
        if state.iconic {
            return Ok(None);
        }
        let widget = button.widget();
        let left = state.inverted ^ (widget.direction() == WidgetLayoutDirection::RightToLeft);
        let (name, visible) = state.indicator_node();
        let indicator = if visible {
            let checked = WidgetPathState::CHECKED.bits();
            let bits = widget.get_state_flags().bits() & !checked;
            let bits = if state.indicator_checked() {
                bits | checked
            } else {
                bits
            };
            let flags = WidgetPathState::from_bits(bits).map_err(class_error)?;
            let context = widget
                .get_style_context()
                .map_err(|error| WidgetClassError::Style(Box::new(error)))?;
            Some(
                context
                    .capture()
                    .and_then(|capture| capture.child(name, &[], flags))
                    .map_err(class_error)?,
            )
        } else {
            None
        };
        Ok(Some(Self {
            button: button.clone(),
            indicator,
            state,
            left,
        }))
    }

    // GtkBuiltinIcon: CSS min-width/min-height, else the default size, plus the gadget box;
    // a hidden node measures nothing.
    fn indicator_size(&self) -> Result<[i32; 2], WidgetClassError> {
        let Some(indicator) = &self.indicator else {
            return Ok([0, 0]);
        };
        let style = indicator.computed();
        let insets = crate::legacy_style::css_gadget_insets(style.clone()).map_err(class_error)?;
        let content = |minimum: u32| {
            if minimum > 0 {
                minimum
            } else {
                MODEL_BUTTON_INDICATOR_DEFAULT_SIZE
            }
        };
        // A negative margin can shrink the gadget, never below zero.
        let extent = |content: u32, start: i32, end: i32| {
            let total = i64::from(content) + i64::from(start) + i64::from(end);
            i32::try_from(total.max(0)).map_err(|_| WidgetClassError::InvalidRequest)
        };
        Ok([
            extent(content(style.minimum_width), insets.left, insets.right)?,
            extent(content(style.minimum_height), insets.top, insets.bottom)?,
        ])
    }

    // Horizontal space kept free beside the child: both sides when centered, else the
    // indicator side when an indicator is needed.
    fn reservation(&self, width: i32) -> (i32, i32) {
        if self.state.centered {
            (width, width)
        } else if !self.state.needs_indicator() {
            (0, 0)
        } else if self.left {
            (width, 0)
        } else {
            (0, width)
        }
    }

    /// gtk_model_button_measure inside the button's CSS box: the child plus the reserved
    /// indicator widths horizontally; vertically the larger of the child and the indicator.
    pub(crate) fn measure(
        &self,
        axis: WidgetLayoutAxis,
        for_size: i32,
        child_visible: bool,
        measure_child: impl Fn(i32) -> Result<WidgetAxisSize, WidgetClassError>,
    ) -> Result<WidgetAxisSize, WidgetClassError> {
        let [width, height] = self.indicator_size()?;
        let (left, right) = self.reservation(width);
        let reserved = left.saturating_add(right);
        let empty = WidgetAxisSize {
            minimum: 0,
            natural: 0,
        };
        if axis == WidgetLayoutAxis::Horizontal {
            let child = if child_visible {
                measure_child(for_size)?
            } else {
                empty
            };
            return Ok(WidgetAxisSize {
                minimum: child.minimum.saturating_add(reserved),
                natural: child.natural.saturating_add(reserved),
            });
        }
        let child = if child_visible {
            let constraint = if for_size > -1 {
                for_size.saturating_sub(reserved).max(0)
            } else {
                for_size
            };
            measure_child(constraint)?
        } else {
            empty
        };
        let floor = if self.state.centered || self.state.needs_indicator() {
            height
        } else {
            0
        };
        Ok(WidgetAxisSize {
            minimum: child.minimum.max(floor),
            natural: child.natural.max(floor),
        })
    }

    /// gtk_model_button_allocate: the indicator at its natural size on its side, vertically
    /// centered; the child gets the rest; the clip covers the child and the indicator gadget.
    pub(crate) fn allocate(
        &self,
        widget: &WidgetState,
        rectangle: GdkRectangle,
        inner: GdkRectangle,
        baseline: i32,
        child: Option<&WidgetState>,
    ) -> Result<(), WidgetClassError> {
        let [width, height] = self.indicator_size()?;
        let indicator = GdkRectangle {
            x: if self.left {
                inner.x
            } else {
                inner.x.saturating_add(inner.width).saturating_sub(width)
            },
            y: inner.y.saturating_add((inner.height - height) / 2),
            width,
            height,
        };
        self.button.0.indicator_allocation.set(Some(indicator));
        let mut clip = rectangle;
        if let Some(child) = child {
            let (left, right) = self.reservation(width);
            let area = GdkRectangle {
                x: inner.x.saturating_add(left),
                y: inner.y,
                width: inner
                    .width
                    .saturating_sub(left)
                    .saturating_sub(right)
                    .max(0),
                height: inner.height,
            };
            child.size_allocate_with_baseline(area, baseline)?;
            clip = clip.union(&child.clip()).map_err(class_error)?;
        }
        if let Some(style) = &self.indicator {
            let gadget = crate::legacy_style::css_gadget_clip(style.computed(), indicator, None)
                .map_err(class_error)?;
            clip = clip.union(&gadget).map_err(class_error)?;
        }
        widget.set_allocation_clip(clip)
    }

    /// gtk_model_button_render's indicator: the node's CSS box, then its builtin check, option
    /// or arrow ink (or -gtk-icon-source image) in the content box.
    pub(crate) fn draw(&self, context: &WidgetDrawContext) -> Result<(), WidgetClassError> {
        let (Some(style), Some(allocation)) =
            (&self.indicator, self.button.0.indicator_allocation.get())
        else {
            return Ok(());
        };
        let computed = style.computed();
        crate::container::draw_css_style_box(computed.clone(), context, allocation)?;
        let content =
            crate::legacy_style::css_gadget_content(computed, allocation).map_err(class_error)?;
        if content.width <= 0 || content.height <= 0 {
            return Ok(());
        }
        let request = crate::legacy_style::CssIconPaintRequest {
            bounds: LogicalRect {
                x: f64::from(content.x),
                y: f64::from(content.y),
                width: f64::from(content.width),
                height: f64::from(content.height),
            },
            clip: None,
            device_scale: context.device_scale(),
            flatten: crate::vector_path::FlattenOptions::default(),
            image_resources: None,
            image_decode_options: crate::png::PngDecodeOptions {
                unmarked_profile: Some(crate::color::RgbProfile::Srgb),
                ..crate::png::PngDecodeOptions::default()
            },
        };
        let paint = if self.state.menu_name.is_some() {
            let angle = if self.left {
                ARROW_LEFT_ANGLE
            } else {
                ARROW_RIGHT_ANGLE
            };
            request.paint_arrow_indicator(style, angle)
        } else {
            request.paint_toggle_indicator(
                style,
                self.state.role == ModelButtonRole::Radio,
                self.state.indicator_checked(),
                false,
            )
        }
        .map_err(class_error)?;
        context
            .paint_vector_paints(&paint.clipped_fills)
            .map_err(class_error)
    }
}
