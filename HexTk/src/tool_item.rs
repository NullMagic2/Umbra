//! Module: hex_toolkit::tool_item
//! Purpose: Own toolbar items, concrete controls, overflow proxies and shell policies.
//! Created: 2026-10-25
//! Architecture: WidgetBox owns children; Button/ToggleButton/RadioButton bodies provide input
//! and paint. Toolbar wraps its Box class with GTK's homogeneous/overflow measurement and
//! allocation, an internal arrow and an attached overflow Menu popped up through the menu's
//! native binding, plus GTK's timed drop-highlight sliding. Item groups lay items out in
//! homogeneous rows with a timed collapse; ToolPalette stacks groups and binds drag sources.
//! Provenance: GTK3.24.52 toolitem/toolbutton/toggletoolbutton/radiotoolbutton, menutoolbutton,
//! separatortoolitem, toolbar and toolpalette sources, LGPL-2.0-or-later.

use crate::action::{Action, ActionActivationBlock, ActionError, ActionProperty};
use crate::box_layout::BoxOrientation;
use crate::gdk_event::GdkEventMask;
use crate::gdk_window::{GdkGravity, GdkWindow, GdkWindowError};
use crate::geometry::{GdkRectangle, PixelRect};
use crate::icon_set::IconSize;
use crate::identity::OwnerId;
use crate::image::{Image, ImagePixels};
use crate::menu::{CheckMenuItem, Menu, MenuEnvironment, MenuError, MenuItem};
use crate::radio_button::{RadioButton, RadioButtonError};
use crate::signal::{HandlerId, Signal};
use crate::text_layout::TextEllipsizeMode;
use crate::widget::{
    Button, ButtonRelief, ToggleButton, WidgetChange, WidgetClassError, WidgetError,
    WidgetFocusDirection, WidgetNativeError, WidgetState,
};
use crate::widget_box::{WidgetBox, WidgetBoxChangeKind, WidgetBoxChildId, WidgetBoxError};
use crate::widget_layout::{
    WidgetAlignment, WidgetAxisSize, WidgetLayoutAxis, WidgetLayoutDirection, WidgetLayoutError,
};
use crate::widget_object::{OwnedWidget, WidgetObject};
use crate::widget_paint::{WidgetPaintError, WidgetPaintSnapshot};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::{Rc, Weak};
use std::sync::Arc;

const TOOL_BUTTON_PROXY_ID: &str = "gtk-tool-button-menu-id";
const TOGGLE_TOOL_BUTTON_PROXY_ID: &str = "gtk-toggle-tool-button-menu-id";
const TOOL_SEPARATOR_PROXY_ID: &str = "gtk-separator-menu-item";
const TOOL_ACTION_PROXY_ID: &str = "gtk-action-menu-item";
const SEPARATOR_MENU_ITEM_TYPE: &str = "GtkSeparatorMenuItem";
const MENU_TOOL_BUTTON_STYLE_CLASS: &str = "menu-tool-button";
const SEPARATOR_INVISIBLE_STYLE_CLASS: &str = "invisible";
const TOOLBAR_ARROW_ICON_HORIZONTAL: &str = "pan-down-symbolic";
const TOOLBAR_ARROW_ICON_VERTICAL: &str = "pan-end-symbolic";
pub(crate) const TOOLBAR_MAX_CHILD_EXPAND_PROPERTY: &str = "max-child-expand";
pub(crate) const DEFAULT_TOOLBAR_MAX_CHILD_EXPAND: i32 = i32::MAX;
const PRIMARY_BUTTON: u32 = 1;
const TOOLBAR_CONTEXT_BUTTON: u32 = 3;
const TOOLBAR_SHIFT_MASK: u32 = 1;
const TOOLBAR_LOCK_MASK: u32 = 1 << 1;
const TOOLBAR_CONTROL_MASK: u32 = 1 << 2;
const TOOL_TEXT_ALIGNMENT: f32 = 0.5;
pub(crate) const TOOL_ICON_SPACING_PROPERTY: &str = "icon-spacing";
pub(crate) const DEFAULT_TOOL_ICON_SPACING: i32 = 3;
const TOOL_ALIGNMENT_START_THRESHOLD: f32 = 0.4;
const TOOL_ALIGNMENT_END_THRESHOLD: f32 = 0.6;
const TOOL_VERTICAL_LABEL_ANGLE: f64 = 90.0;
const TOOLBAR_HOMOGENEOUS_CHARACTERS: u32 = 13;
const TOOLBAR_SLIDE_SPEED: f64 = 600.0;
const TOOLBAR_SLIDE_ACCEL_THRESHOLD: f64 = 0.18;
const ANIMATION_SETTING: &str = "gtk-enable-animations";
/// GTK 3.24 gtktoolpalette.c defaults, distinct from the toolbar's large icons beside text.
pub const DEFAULT_TOOL_PALETTE_ICON_SIZE: IconSize = IconSize::SMALL_TOOLBAR;
pub const DEFAULT_TOOL_PALETTE_STYLE: ToolbarStyle = ToolbarStyle::Icons;

#[derive(Debug)]
pub enum ToolError {
    Widget(WidgetError),
    Box(WidgetBoxError),
    Menu(MenuError),
    Radio(RadioButtonError),
    Separator(crate::separator::SeparatorError),
    LabelPolicy(crate::widget::LabelPolicyError),
    Layout(WidgetLayoutError),
    Style(crate::widget::WidgetStyleError),
    StyleContext(crate::style_context::StyleContextError),
    ChildRemoval(crate::widget_object::WidgetChildRemovalError),
    Accessibility(crate::widget::WidgetAccessibleError),
    SizeGroup(crate::size_group::SizeGroupError),
    GroupAlignment(crate::alignment::AlignmentError),
    Scrolled(crate::scrolled_window::ScrolledWindowError),
    Image(crate::image::ImageError),
    Action(ActionError),
    Class(crate::widget::WidgetClassError),
    Drag(crate::widget::WidgetDragError),
    Selection(crate::selection_data::SelectionDataError),
    Native(Box<WidgetNativeError>),
    InvalidSize,
    WrongKind,
    WrongPropertyValue,
    MissingItem,
    AlreadyParented,
    MissingFontMetrics,
    UnsupportedLayout(&'static str),
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "tool item: {self:?}")
    }
}

impl std::error::Error for ToolError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Radio(error) => Some(error),
            _ => None,
        }
    }
}

macro_rules! tool_error_from {
    ($($source:ty => $variant:ident),* $(,)?) => {
        $(impl From<$source> for ToolError {
            fn from(error: $source) -> Self {
                Self::$variant(error)
            }
        })*
    };
}

tool_error_from! {
    WidgetError => Widget,
    crate::widget::WidgetClassError => Class,
    WidgetBoxError => Box,
    MenuError => Menu,
    RadioButtonError => Radio,
    crate::separator::SeparatorError => Separator,
    crate::widget::LabelPolicyError => LabelPolicy,
    crate::size_group::SizeGroupError => SizeGroup,
    crate::image::ImageError => Image,
    WidgetLayoutError => Layout,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToolbarStyle {
    Icons,
    Text,
    Both,
    BothHorizontal,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToolItemKind {
    Plain,
    Button,
    Toggle,
    Radio,
    Menu,
    Separator,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToolProperty {
    Expand,
    Homogeneous,
    Important,
    VisibleHorizontal,
    VisibleVertical,
    Label,
    UseUnderline,
    IconName,
    StockId,
    IconWidget,
    LabelWidget,
    Proxy,
    Active,
    Menu,
    Draw,
    Tooltip,
    ArrowTooltip,
    DragWindow,
}

impl ToolProperty {
    fn content_notification(self) -> Option<&'static str> {
        match self {
            Self::Label => Some("label"),
            Self::UseUnderline => Some("use-underline"),
            Self::IconName => Some("icon-name"),
            Self::StockId => Some("stock-id"),
            Self::IconWidget => Some("icon-widget"),
            Self::LabelWidget => Some("label-widget"),
            Self::Important => Some("is-important"),
            _ => None,
        }
    }
}

#[derive(Clone)]
pub struct ToolChange {
    pub item: ToolItem,
    pub property: ToolProperty,
}

#[derive(Clone)]
pub struct ToolStockItem {
    pub label: String,
    pub icon: Option<Arc<ImagePixels>>,
}

struct EnvironmentInner {
    menus: MenuEnvironment,
    stock: RefCell<BTreeMap<String, ToolStockItem>>,
    icons: RefCell<BTreeMap<String, Arc<ImagePixels>>>,
    default_style: Cell<ToolbarStyle>,
    default_icon_size: Cell<IconSize>,
    stock_registry: crate::icon_set::StockRegistry,
    icon_provider: RefCell<Option<Rc<dyn crate::image::ImageIconProvider>>>,
    toolbar_font_metrics: Cell<Option<ToolbarFontMetrics>>,
}

#[derive(Clone)]
pub struct ToolEnvironment(Rc<EnvironmentInner>);

impl Default for ToolEnvironment {
    fn default() -> Self {
        Self::with_stock_registry(&crate::icon_set::StockRegistry::new())
    }
}

impl ToolEnvironment {
    pub fn with_stock_registry(registry: &crate::icon_set::StockRegistry) -> Self {
        Self(Rc::new(EnvironmentInner {
            menus: MenuEnvironment::default(),
            stock: RefCell::new(BTreeMap::new()),
            icons: RefCell::new(BTreeMap::new()),
            default_style: Cell::new(ToolbarStyle::BothHorizontal),
            default_icon_size: Cell::new(IconSize::LARGE_TOOLBAR),
            stock_registry: registry.clone(),
            icon_provider: RefCell::new(None),
            toolbar_font_metrics: Cell::new(None),
        }))
    }

    pub fn set_toolbar_font_metrics_default(&self, metrics: Option<ToolbarFontMetrics>) {
        self.0.toolbar_font_metrics.set(metrics);
    }

    pub fn stock_registry(&self) -> crate::icon_set::StockRegistry {
        self.0.stock_registry.clone()
    }

    pub fn set_icon_provider(&self, provider: Option<Rc<dyn crate::image::ImageIconProvider>>) {
        let retired = self.0.icon_provider.replace(provider);
        drop(retired);
    }

    // Locally registered stock items shadow the shared registry, whose items carry no pixels.
    fn stock(&self, id: &str) -> Option<ToolStockItem> {
        if let Some(stock) = self.0.stock.borrow().get(id).cloned() {
            return Some(stock);
        }
        self.0.stock_registry.lookup(id).map(|stock| ToolStockItem {
            label: stock.label.unwrap_or_default(),
            icon: None,
        })
    }

    pub fn menus(&self) -> &MenuEnvironment {
        &self.0.menus
    }

    pub fn register_stock(&self, id: &str, item: ToolStockItem) {
        let retired = self.0.stock.borrow_mut().insert(id.to_owned(), item);
        drop(retired);
    }

    pub fn register_icon(&self, name: &str, pixels: Arc<ImagePixels>) {
        let retired = self.0.icons.borrow_mut().insert(name.to_owned(), pixels);
        drop(retired);
    }

    pub fn set_defaults(&self, style: ToolbarStyle, size: IconSize) -> Result<(), ToolError> {
        if size == IconSize::INVALID {
            return Err(ToolError::InvalidSize);
        }
        self.0.default_style.set(style);
        self.0.default_icon_size.set(size);
        Ok(())
    }
}

pub trait ToolItemClass {
    fn create_menu_proxy(&self, item: &ToolItem) -> Result<bool, ToolError> {
        item.create_menu_proxy_default()
    }

    fn toolbar_reconfigured(&self, item: &ToolItem) -> Result<(), ToolError> {
        item.reconfigured_default()
    }

    fn clicked(&self, _item: &ToolButton) -> Result<(), ToolError> {
        Ok(())
    }

    fn toggled(&self, _item: &ToggleToolButton) -> Result<(), ToolError> {
        Ok(())
    }

    fn show_menu(&self, _item: &MenuToolButton) -> Result<(), ToolError> {
        Ok(())
    }
}

struct StandardToolClass;

impl ToolItemClass for StandardToolClass {}

enum Control {
    Plain,
    Button(Button),
    Toggle(ToggleButton),
    Radio(RadioButton),
}

impl Control {
    fn button(&self) -> Option<Button> {
        match self {
            Self::Button(button) => Some(button.clone()),
            Self::Toggle(button) => Some(button.button()),
            Self::Radio(button) => Some(button.button()),
            _ => None,
        }
    }

    fn owned(&self) -> Option<OwnedWidget> {
        match self {
            Self::Plain => None,
            Self::Button(button) => Some(OwnedWidget::new(button.clone())),
            Self::Toggle(button) => Some(OwnedWidget::new(button.clone())),
            Self::Radio(button) => Some(OwnedWidget::new(button.clone())),
        }
    }

    fn active(&self) -> bool {
        match self {
            Self::Toggle(button) => button.is_active(),
            Self::Radio(button) => button.is_active(),
            _ => false,
        }
    }
}

type TextGroup = (
    crate::size_group::SizeGroup,
    crate::size_group::SizeGroupWidgetId,
    WidgetState,
);

struct ToolState {
    expand: bool,
    homogeneous: bool,
    important: bool,
    visible_horizontal: bool,
    visible_vertical: bool,
    use_drag_window: bool,
    tooltip: Option<(String, bool)>,
    arrow_tooltip: Option<(String, bool)>,
    label: Option<String>,
    use_underline: bool,
    icon_name: Option<String>,
    stock_id: Option<String>,
    icon_widget: Option<OwnedWidget>,
    label_widget: Option<OwnedWidget>,
    child: Option<(OwnedWidget, WidgetBoxChildId)>,
    proxy: Option<(String, MenuItem)>,
    proxy_active_handler: Option<HandlerId>,
    proxy_check: Option<CheckMenuItem>,
    toolbar: Weak<ToolbarInner>,
    menu: Option<Menu>,
    menu_handler: Option<HandlerId>,
    menu_deactivate: Option<HandlerId>,
    action: Option<Action>,
    draw: bool,
    text_group: Option<TextGroup>,
}

struct ToolActionBinding {
    action: Action,
    handler: HandlerId,
    proxy: Rc<crate::action::ActionWidgetProxy>,
}

impl Drop for ToolActionBinding {
    fn drop(&mut self) {
        self.action.disconnect(self.handler);
        let _ = self.proxy.retire();
    }
}

struct ToolInner {
    kind: ToolItemKind,
    ui_separator_mode: Cell<crate::menu::UiSeparatorMode>,
    environment: ToolEnvironment,
    body: WidgetBox,
    menu_content: Option<WidgetBox>,
    control: Control,
    arrow: Option<(ToggleButton, Image)>,
    class: Rc<dyn ToolItemClass>,
    state: RefCell<ToolState>,
    changed: Signal<ToolChange>,
    create_proxy: Signal<ToolItem, bool>,
    reconfigured: Signal<ToolItem>,
    clicked: Signal<ToolButton>,
    toggled: Signal<ToggleToolButton>,
    show_menu: Signal<MenuToolButton>,
    button_handler: Cell<Option<HandlerId>>,
    toggle_handler: Cell<Option<HandlerId>>,
    proxy_sync: Cell<bool>,
    base_handler: Cell<Option<HandlerId>>,
    arrow_handlers: Cell<Option<(HandlerId, HandlerId)>>,
    body_handler: Cell<Option<HandlerId>>,
    style_handler: Cell<Option<HandlerId>>,
    contents_invalid: Cell<bool>,
    action_binding: RefCell<Option<ToolActionBinding>>,
    use_action_appearance: Cell<bool>,
    drag_window: RefCell<Option<GdkWindow>>,
}

impl Drop for ToolInner {
    fn drop(&mut self) {
        self.action_binding.get_mut().take();
        if let (Some(button), Some(handler)) = (self.control.button(), self.button_handler.take()) {
            button.disconnect_clicked(handler);
        }
        if let Some(handler) = self.toggle_handler.take() {
            match &self.control {
                Control::Toggle(button) => {
                    button.disconnect_toggled(handler);
                }
                Control::Radio(button) => {
                    button.disconnect(handler);
                }
                _ => {}
            }
        }
        if let Some(handler) = self.base_handler.take() {
            self.body.widget().disconnect_changed(handler);
        }
        if let Some(handler) = self.body_handler.take() {
            self.body.disconnect_changed(handler);
        }
        if let Some(handler) = self.style_handler.take() {
            self.body.widget().disconnect_style(handler);
        }
        if let (Some((arrow, _)), Some((press, toggled))) =
            (&self.arrow, self.arrow_handlers.take())
        {
            arrow.widget().disconnect_event(press);
            arrow.disconnect_toggled(toggled);
        }
        let state = self.state.get_mut();
        if let Some((group, id, _)) = state.text_group.take() {
            let _ = group.remove_widget(id);
        }
        if let Some(menu) = &state.menu {
            if let Some(handler) = state.menu_handler.take() {
                menu.widget().disconnect_changed(handler);
            }
            if let Some(handler) = state.menu_deactivate.take() {
                menu.shell().disconnect(handler);
            }
            let _ = menu.detach();
        }
        if let (Some((_, proxy)), Some(handler)) = (&state.proxy, state.proxy_active_handler.take())
        {
            proxy.disconnect(handler);
        }
    }
}

/// Base and derived handles retain one body; reverse links to the toolbar are weak.
#[derive(Clone)]
pub struct ToolItem(Rc<ToolInner>);

#[derive(Clone)]
pub struct WeakToolItem(Weak<ToolInner>);

impl WeakToolItem {
    pub fn upgrade(&self) -> Option<ToolItem> {
        self.0.upgrade().map(ToolItem)
    }
}

impl WidgetObject for ToolItem {
    fn activatable(&self) -> Option<&dyn crate::action::Activatable> {
        Some(self)
    }

    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.body.show_all_children()
    }
}

fn alignment_for(alignment: f32, vertical: bool, reversed: bool) -> WidgetAlignment {
    let (low, high) = if vertical != reversed {
        (WidgetAlignment::End, WidgetAlignment::Start)
    } else {
        (WidgetAlignment::Start, WidgetAlignment::End)
    };
    if alignment < TOOL_ALIGNMENT_START_THRESHOLD {
        low
    } else if alignment > TOOL_ALIGNMENT_END_THRESHOLD {
        high
    } else {
        WidgetAlignment::Center
    }
}

fn layout_axis(vertical: bool) -> WidgetLayoutAxis {
    if vertical {
        WidgetLayoutAxis::Vertical
    } else {
        WidgetLayoutAxis::Horizontal
    }
}

// Wraps the item box class so realization owns GTK's optional input-only drag window, which
// covers the item above its children while use-drag-window is set.
struct ToolItemWidgetClass {
    owner: Rc<std::cell::OnceCell<Weak<ToolInner>>>,
    parent: Rc<dyn crate::widget::WidgetClass>,
}

impl ToolItemWidgetClass {
    fn item(&self) -> Option<ToolItem> {
        self.owner.get().and_then(Weak::upgrade).map(ToolItem)
    }

    // A separator item is one empty CSS gadget: its request is the node's CSS box.
    fn separator(&self) -> Option<ToolItem> {
        self.item()
            .filter(|item| item.kind() == ToolItemKind::Separator)
    }

    fn separator_request(&self, widget: &WidgetState, axis: WidgetLayoutAxis) -> WidgetAxisSize {
        crate::container::CssBoxExtents::of(widget)
            .and_then(|extents| extents.request(axis, EMPTY_REQUEST))
            .unwrap_or(WidgetAxisSize {
                minimum: -1,
                natural: -1,
            })
    }

    // GTK separator button and motion handlers consume events only while the line is drawn.
    fn separator_event(&self) -> Option<bool> {
        self.separator().map(|item| item.0.state.borrow().draw)
    }
}

impl crate::widget::WidgetClass for ToolItemWidgetClass {
    fn draw_checked(&self, draw: &crate::widget::WidgetDraw) -> Result<bool, WidgetClassError> {
        if let Some(item) = self.separator() {
            if item.0.state.borrow().draw {
                crate::container::draw_css_box(
                    &draw.widget,
                    &draw.context,
                    draw.widget.allocation(),
                )?;
            }
            return Ok(false);
        }
        self.parent.draw_checked(draw)
    }

    fn realize(&self, widget: &WidgetState) -> Result<(), WidgetNativeError> {
        self.parent.realize(widget)?;
        match self.item() {
            Some(item) if item.get_use_drag_window() || item.kind() == ToolItemKind::Separator => {
                item.create_drag_window()
            }
            _ => Ok(()),
        }
    }

    fn button_press_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        self.separator_event()
            .unwrap_or_else(|| self.parent.button_press_event(event))
    }

    fn button_release_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        self.separator_event()
            .unwrap_or_else(|| self.parent.button_release_event(event))
    }

    fn motion_notify_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        self.separator_event()
            .unwrap_or_else(|| self.parent.motion_notify_event(event))
    }

    fn map<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let first = self.parent.map(widget).await?;
            let window = self.item().and_then(|item| item.drag_window());
            if let Some(window) = window {
                window.show().await?;
            }
            Ok(first)
        })
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let window = self.item().and_then(|item| item.drag_window());
            let hidden = match window {
                Some(window) => Some(window.hide().await?),
                None => None,
            };
            Ok(hidden.or(self.parent.unmap(widget).await?))
        })
    }

    fn unrealize<'a>(
        &'a self,
        widget: &'a WidgetState,
    ) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let retired = self
                .item()
                .and_then(|item| item.0.drag_window.borrow_mut().take());
            let mut first = None;
            if let Some(window) = retired {
                if widget.owns_registered_window(&window) {
                    widget.unregister_window(&window)?;
                }
                first = window.destroy().await?;
            }
            Ok(first.or(self.parent.unrealize(widget).await?))
        })
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        bounds: GdkRectangle,
        baseline: i32,
    ) -> Result<(), WidgetClassError> {
        self.parent.size_allocate(widget, bounds, baseline)?;
        let window = self.item().and_then(|item| item.drag_window());
        if let Some(window) = window {
            let geometry = drag_geometry(bounds);
            let moved = window
                .native_display()
                .worker()
                .wait_native(window.move_resize(
                    f64::from(geometry.x),
                    f64::from(geometry.y),
                    f64::from(geometry.width),
                    f64::from(geometry.height),
                ))
                .map_err(GdkWindowError::Worker)
                .and_then(|moved| moved.map(drop));
            moved.map_err(|error| WidgetClassError::Native(Box::new(error.into())))?;
        }
        Ok(())
    }

    fn direction_changed(&self, widget: &WidgetState, previous: WidgetLayoutDirection) {
        self.parent.direction_changed(widget, previous)
    }

    fn get_request_mode(&self, widget: &WidgetState) -> crate::widget_layout::WidgetRequestMode {
        match self.separator() {
            Some(_) => crate::widget_layout::WidgetRequestMode::ConstantSize,
            None => self.parent.get_request_mode(widget),
        }
    }

    fn get_preferred_width(&self, widget: &WidgetState) -> WidgetAxisSize {
        match self.separator() {
            Some(_) => self.separator_request(widget, WidgetLayoutAxis::Horizontal),
            None => self.parent.get_preferred_width(widget),
        }
    }

    fn get_preferred_height(&self, widget: &WidgetState) -> WidgetAxisSize {
        match self.separator() {
            Some(_) => self.separator_request(widget, WidgetLayoutAxis::Vertical),
            None => self.parent.get_preferred_height(widget),
        }
    }

    fn get_preferred_width_for_height(&self, widget: &WidgetState, height: i32) -> WidgetAxisSize {
        match self.separator() {
            Some(_) => self.separator_request(widget, WidgetLayoutAxis::Horizontal),
            None => self.parent.get_preferred_width_for_height(widget, height),
        }
    }

    fn get_preferred_height_for_width(&self, widget: &WidgetState, width: i32) -> WidgetAxisSize {
        match self.separator() {
            Some(_) => self.separator_request(widget, WidgetLayoutAxis::Vertical),
            None => self.parent.get_preferred_height_for_width(widget, width),
        }
    }

    fn has_baseline_support(&self, widget: &WidgetState) -> bool {
        self.parent.has_baseline_support(widget)
    }

    fn get_preferred_height_and_baseline_for_width(
        &self,
        widget: &WidgetState,
        width: i32,
    ) -> (WidgetAxisSize, crate::widget_layout::WidgetBaselines) {
        self.parent
            .get_preferred_height_and_baseline_for_width(widget, width)
    }

    fn adjust_size_request(
        &self,
        widget: &WidgetState,
        axis: WidgetLayoutAxis,
        request: WidgetAxisSize,
    ) -> Result<WidgetAxisSize, WidgetLayoutError> {
        self.parent.adjust_size_request(widget, axis, request)
    }

    fn adjust_size_allocation(
        &self,
        widget: &WidgetState,
        axis: WidgetLayoutAxis,
        allocation: crate::widget_layout::WidgetAxisAllocation,
    ) -> Result<crate::widget_layout::WidgetAxisAllocation, WidgetLayoutError> {
        self.parent.adjust_size_allocation(widget, axis, allocation)
    }

    fn adjust_baseline_request(
        &self,
        widget: &WidgetState,
        baselines: crate::widget_layout::WidgetBaselines,
    ) -> Result<crate::widget_layout::WidgetBaselines, WidgetLayoutError> {
        self.parent.adjust_baseline_request(widget, baselines)
    }

    fn adjust_baseline_allocation(
        &self,
        widget: &WidgetState,
        baseline: i32,
    ) -> Result<i32, WidgetLayoutError> {
        self.parent.adjust_baseline_allocation(widget, baseline)
    }
}

// Native windows need a positive extent; GDK raises empty requests to one pixel.
fn drag_geometry(allocation: GdkRectangle) -> GdkRectangle {
    GdkRectangle {
        width: allocation.width.max(1),
        height: allocation.height.max(1),
        ..allocation
    }
}

impl ToolItem {
    /// The internal button of a tool button, which carries its Actionable binding.
    pub(crate) fn control_button(&self) -> Option<Button> {
        self.0.control.button()
    }

    pub fn new(environment: &ToolEnvironment) -> Result<Self, ToolError> {
        Self::construct(
            environment,
            ToolItemKind::Plain,
            None,
            Rc::new(StandardToolClass),
        )
    }

    pub fn with_class(
        environment: &ToolEnvironment,
        class: Rc<dyn ToolItemClass>,
    ) -> Result<Self, ToolError> {
        Self::construct(environment, ToolItemKind::Plain, None, class)
    }

    fn construct(
        environment: &ToolEnvironment,
        kind: ToolItemKind,
        label: Option<&str>,
        class: Rc<dyn ToolItemClass>,
    ) -> Result<Self, ToolError> {
        let owner = Rc::new(std::cell::OnceCell::new());
        let class_owner = owner.clone();
        let body = WidgetBox::with_class_wrapper(BoxOrientation::Horizontal, 0, move |parent| {
            Rc::new(ToolItemWidgetClass {
                owner: class_owner,
                parent,
            })
        });
        let (name, css) = match kind {
            ToolItemKind::Plain => ("GtkToolItem", "widget"),
            ToolItemKind::Button => ("GtkToolButton", "toolbutton"),
            ToolItemKind::Toggle => ("GtkToggleToolButton", "togglebutton"),
            ToolItemKind::Radio => ("GtkRadioToolButton", "toolbutton"),
            ToolItemKind::Menu => ("GtkMenuToolButton", "toolbutton"),
            ToolItemKind::Separator => ("GtkSeparatorToolItem", "separator"),
        };
        body.widget().set_constructed_type(name, css);
        let menu_content = if kind == ToolItemKind::Menu {
            let content = WidgetBox::new(BoxOrientation::Horizontal, 0);
            content.widget().set_visible(true)?;
            body.pack_start(OwnedWidget::new(content.clone()), true, true, 0)?;
            Some(content)
        } else {
            None
        };
        let contents = menu_content.as_ref().unwrap_or(&body);
        let control = match kind {
            ToolItemKind::Toggle => Control::Toggle(ToggleButton::new("")),
            ToolItemKind::Radio => {
                // GTK radio tool buttons are radio buttons in button mode, without indicators.
                let radio = RadioButton::new("");
                radio.set_draw_indicator(false)?;
                Control::Radio(radio)
            }
            ToolItemKind::Plain | ToolItemKind::Separator => Control::Plain,
            _ => Control::Button(Button::new("")),
        };
        if let Some(object) = control.owned() {
            object.widget_state().set_visible(true)?;
            contents.pack_start(object, true, true, 0)?;
        }
        let arrow = if kind == ToolItemKind::Menu {
            let button = ToggleButton::new("");
            let image = Image::new();
            image.set_icon_provider(environment.0.icon_provider.borrow().clone())?;
            image.set_from_icon_name(Some(TOOLBAR_ARROW_ICON_HORIZONTAL), IconSize::BUTTON)?;
            image.widget().set_visible(true)?;
            drop(
                button
                    .button()
                    .set_child(Some(&OwnedWidget::new(image.clone())))?,
            );
            button.widget().set_visible(true)?;
            button.widget().set_sensitive(false)?;
            contents.pack_end(OwnedWidget::new(button.clone()), false, true, 0)?;
            Some((button, image))
        } else {
            None
        };
        let item = Self(Rc::new(ToolInner {
            kind,
            ui_separator_mode: Cell::new(crate::menu::UiSeparatorMode::Smart),
            environment: environment.clone(),
            body,
            menu_content,
            control,
            arrow,
            class,
            state: RefCell::new(ToolState {
                expand: false,
                homogeneous: !matches!(
                    kind,
                    ToolItemKind::Plain | ToolItemKind::Separator | ToolItemKind::Menu
                ),
                important: false,
                visible_horizontal: true,
                visible_vertical: true,
                use_drag_window: false,
                tooltip: None,
                arrow_tooltip: None,
                label: label.map(str::to_owned),
                use_underline: false,
                icon_name: None,
                stock_id: None,
                icon_widget: None,
                label_widget: None,
                child: None,
                proxy: None,
                proxy_active_handler: None,
                proxy_check: None,
                toolbar: Weak::new(),
                menu: None,
                menu_handler: None,
                menu_deactivate: None,
                action: None,
                draw: true,
                text_group: None,
            }),
            changed: Signal::new(),
            create_proxy: Signal::new(),
            reconfigured: Signal::new(),
            clicked: Signal::new(),
            toggled: Signal::new(),
            show_menu: Signal::new(),
            button_handler: Cell::new(None),
            toggle_handler: Cell::new(None),
            proxy_sync: Cell::new(false),
            base_handler: Cell::new(None),
            arrow_handlers: Cell::new(None),
            body_handler: Cell::new(None),
            style_handler: Cell::new(None),
            contents_invalid: Cell::new(false),
            action_binding: RefCell::new(None),
            use_action_appearance: Cell::new(true),
            drag_window: RefCell::new(None),
        }));
        // The class wrapper reaches the item only after construction publishes it.
        let _ = owner.set(Rc::downgrade(&item.0));
        let body_source = item.downgrade();
        item.widget()
            .set_owned_body_capture(move || body_source.upgrade().map(OwnedWidget::new))?;
        // Callbacks cannot return errors (failures keep the previous state); a radio keeps its
        // click class, which selects it and releases the active peer before the item handler.
        if let Some(button) = item.0.control.button() {
            if !matches!(item.0.control, Control::Radio(_)) {
                button.set_class(None)?;
            }
            button.set_focus_on_click(false)?;
            let weak = item.downgrade();
            let handler = button.connect_clicked(move |_| {
                if let Some(item) = weak.upgrade() {
                    let _ = item.clicked_default();
                }
            })?;
            item.0.button_handler.set(Some(handler));
        }
        let weak = item.downgrade();
        let active_forward = move |_: &crate::widget::PropertyChange<bool>| {
            if let Some(item) = weak.upgrade() {
                let _ = item.active_changed();
            }
        };
        let handler = match &item.0.control {
            Control::Toggle(button) => Some(button.connect_toggled(active_forward)?),
            Control::Radio(button) => Some(button.connect_toggled(active_forward)?),
            _ => None,
        };
        item.0.toggle_handler.set(handler);
        if let Some((arrow, _)) = &item.0.arrow {
            item.widget()
                .get_style_context()
                .map_err(ToolError::Style)?
                .add_class(MENU_TOOL_BUTTON_STYLE_CLASS)
                .map_err(ToolError::StyleContext)?;
            let weak = item.downgrade();
            let press = arrow.widget().connect_specific_event(
                crate::widget::WidgetEventKind::ButtonPress,
                move |event| {
                    let Some(item) = weak.upgrade() else {
                        return false;
                    };
                    if event.event.get_button() != Some(PRIMARY_BUTTON) {
                        return false;
                    }
                    let button = MenuToolButton(item);
                    let _ = button.popup_menu_under_arrow();
                    let _ = button.arrow_button().set_active(true);
                    true
                },
            )?;
            let weak = item.downgrade();
            let toggled = arrow.connect_toggled(move |_| {
                if let Some(item) = weak.upgrade() {
                    let _ = MenuToolButton(item).arrow_toggled();
                }
            })?;
            item.0.arrow_handlers.set(Some((press, toggled)));
        }
        let weak = item.downgrade();
        let handler = item.widget().connect_changed(move |change| {
            if let Some(item) = weak.upgrade() {
                item.base_changed(change);
            }
        })?;
        item.0.base_handler.set(Some(handler));
        let weak = item.downgrade();
        let handler = item.0.body.connect_changed(move |change| {
            if let WidgetBoxChangeKind::Removed(id) = change.kind {
                if let Some(item) = weak.upgrade() {
                    item.retire_owned(id);
                }
            }
        });
        item.0.body_handler.set(Some(handler));
        if item.0.control.button().is_some() {
            let weak = item.downgrade();
            item.widget().set_notify_class(Some(Rc::new(move |event| {
                if let Some(item) = weak.upgrade() {
                    let _ = item.notify_contents(event.name);
                }
            })))?;
            let weak = item.downgrade();
            let handler = item
                .widget()
                .connect_style_updated(move |_| {
                    if let Some(item) = weak.upgrade() {
                        let _ = item.refresh_icon_spacing();
                    }
                })
                .map_err(ToolError::Style)?;
            item.0.style_handler.set(Some(handler));
        }
        if let Control::Radio(radio) = &item.0.control {
            radio.button().widget().tag_tool_item(item.downgrade());
        }
        if let Some(label) = label {
            item.update_accessible_label(label)
                .map_err(ToolError::Accessibility)?;
        }
        item.refresh_contents()?;
        Ok(item)
    }

    pub fn widget(&self) -> WidgetState {
        self.0.body.widget()
    }

    pub fn kind(&self) -> ToolItemKind {
        self.0.kind
    }

    fn same_item(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    pub(crate) fn set_ui_separator_mode(&self, mode: crate::menu::UiSeparatorMode) {
        self.0.ui_separator_mode.set(mode);
    }

    pub fn downgrade(&self) -> WeakToolItem {
        WeakToolItem(Rc::downgrade(&self.0))
    }

    pub fn capture_layout(&self) -> Result<crate::widget_box::WidgetBoxLayoutCapture, ToolError> {
        Ok(self.0.body.capture_layout()?)
    }

    // Content properties notify and let the notify class rebuild the button contents, as GTK
    // does; other properties rebuild immediately.
    fn change(
        &self,
        property: ToolProperty,
        update: impl FnOnce(&mut ToolState),
    ) -> Result<(), ToolError> {
        self.widget().ensure_live()?;
        update(&mut self.0.state.borrow_mut());
        if let Some(name) = property.content_notification() {
            let label = if property == ToolProperty::Label {
                self.0.state.borrow().label.clone()
            } else {
                None
            };
            self.0.contents_invalid.set(true);
            let accessible = label.map_or(Ok(()), |label| self.update_accessible_label(&label));
            let resize = if property == ToolProperty::Important {
                self.widget().queue_resize()
            } else {
                Ok(())
            };
            self.widget().notify_property(name);
            accessible.map_err(ToolError::Accessibility)?;
            resize?;
        } else {
            self.refresh_contents()?;
            let name = match property {
                ToolProperty::VisibleHorizontal => Some("visible-horizontal"),
                ToolProperty::VisibleVertical => Some("visible-vertical"),
                _ => None,
            };
            if let Some(name) = name {
                self.widget().notify_property(name);
            }
        }
        self.0.changed.emit(&ToolChange {
            item: self.clone(),
            property,
        });
        Ok(())
    }

    pub(crate) fn toolbar(&self) -> Option<Toolbar> {
        self.0.state.borrow().toolbar.upgrade().map(Toolbar)
    }

    fn update_accessible_label(
        &self,
        label: &str,
    ) -> Result<(), crate::widget::WidgetAccessibleError> {
        if let Some(button) = self.0.control.button() {
            let name = elide_underscores(label);
            button.widget().get_accessible()?.set_name(Some(&name));
        }
        Ok(())
    }

    pub fn get_expand(&self) -> bool {
        self.0.state.borrow().expand
    }

    pub fn get_homogeneous(&self) -> bool {
        self.0.state.borrow().homogeneous
    }

    pub fn get_is_important(&self) -> bool {
        self.0.state.borrow().important
    }

    pub fn get_visible_horizontal(&self) -> bool {
        self.0.state.borrow().visible_horizontal
    }

    pub fn get_visible_vertical(&self) -> bool {
        self.0.state.borrow().visible_vertical
    }

    pub fn get_use_drag_window(&self) -> bool {
        self.0.state.borrow().use_drag_window
    }

    pub fn get_orientation(&self) -> BoxOrientation {
        self.toolbar().map_or(BoxOrientation::Horizontal, |bar| {
            bar.0.class.get_orientation(&bar)
        })
    }

    pub fn get_toolbar_style(&self) -> ToolbarStyle {
        self.toolbar()
            .map_or(ToolbarStyle::Icons, |bar| bar.0.class.get_style(&bar))
    }

    pub fn get_icon_size(&self) -> IconSize {
        self.toolbar().map_or(IconSize::LARGE_TOOLBAR, |bar| {
            bar.0.class.get_icon_size(&bar)
        })
    }

    pub fn get_relief_style(&self) -> ButtonRelief {
        self.toolbar()
            .map_or(ButtonRelief::None, |bar| bar.0.class.get_relief_style(&bar))
    }

    pub fn get_text_orientation(&self) -> BoxOrientation {
        self.toolbar().map_or(BoxOrientation::Horizontal, |bar| {
            bar.0.class.get_text_orientation(&bar)
        })
    }

    pub fn get_text_alignment(&self) -> f32 {
        self.toolbar().map_or(TOOL_TEXT_ALIGNMENT, |bar| {
            bar.0.class.get_text_alignment(&bar)
        })
    }

    pub fn get_ellipsize_mode(&self) -> TextEllipsizeMode {
        self.toolbar().map_or(TextEllipsizeMode::None, |bar| {
            bar.0.class.get_ellipsize_mode(&bar)
        })
    }

    pub fn get_text_size_group(&self) -> Option<crate::size_group::SizeGroup> {
        self.toolbar()
            .and_then(|bar| bar.0.class.get_text_size_group(&bar))
    }

    pub fn set_expand(&self, value: bool) -> Result<(), ToolError> {
        self.set_packing_flag(ToolProperty::Expand, value)
    }

    pub fn set_homogeneous(&self, value: bool) -> Result<(), ToolError> {
        self.set_packing_flag(ToolProperty::Homogeneous, value)
    }

    // GTK requests a resize after child-notify even when the notification fails.
    fn set_packing_flag(&self, property: ToolProperty, value: bool) -> Result<(), ToolError> {
        self.widget().ensure_live()?;
        let name = {
            let mut state = self.0.state.borrow_mut();
            let (name, slot) = match property {
                ToolProperty::Expand => ("expand", &mut state.expand),
                _ => ("homogeneous", &mut state.homogeneous),
            };
            if std::mem::replace(slot, value) == value {
                return Ok(());
            }
            name
        };
        let notified = self.widget().child_notify(name);
        let resized = self.widget().queue_resize();
        self.0.changed.emit(&ToolChange {
            item: self.clone(),
            property,
        });
        notified?;
        Ok(resized?)
    }

    fn set_flag(
        &self,
        property: ToolProperty,
        value: bool,
        slot: impl Fn(&mut ToolState) -> &mut bool,
    ) -> Result<(), ToolError> {
        self.widget().ensure_live()?;
        if *slot(&mut self.0.state.borrow_mut()) == value {
            return Ok(());
        }
        self.change(property, |state| *slot(state) = value)
    }

    pub fn set_is_important(&self, value: bool) -> Result<(), ToolError> {
        self.set_flag(ToolProperty::Important, value, |state| &mut state.important)
    }

    pub fn set_visible_horizontal(&self, value: bool) -> Result<(), ToolError> {
        self.set_flag(ToolProperty::VisibleHorizontal, value, |state| {
            &mut state.visible_horizontal
        })
    }

    pub fn set_visible_vertical(&self, value: bool) -> Result<(), ToolError> {
        self.set_flag(ToolProperty::VisibleVertical, value, |state| {
            &mut state.visible_vertical
        })
    }

    /// GTK use-drag-window: enabling on a realized item creates the input-only window, shown when
    /// mapped; disabling destroys it, except a separator's own event window. No notification.
    pub fn set_use_drag_window(&self, value: bool) -> Result<(), ToolError> {
        self.widget().ensure_live()?;
        if std::mem::replace(&mut self.0.state.borrow_mut().use_drag_window, value) == value {
            return Ok(());
        }
        let widget = self.widget();
        let result = if self.kind() == ToolItemKind::Separator {
            Ok(())
        } else if !value {
            self.destroy_drag_window()
        } else if self.drag_window().is_none() && widget.get_realized() {
            self.create_drag_window()
                .and_then(|()| match self.drag_window() {
                    Some(window) if widget.get_mapped() => window
                        .native_display()
                        .worker()
                        .wait_native(window.show())
                        .map_err(GdkWindowError::Worker)?
                        .map_err(WidgetNativeError::from),
                    _ => Ok(()),
                })
        } else {
            Ok(())
        };
        self.0.changed.emit(&ToolChange {
            item: self.clone(),
            property: ToolProperty::DragWindow,
        });
        result.map_err(|error| ToolError::Native(Box::new(error)))
    }

    pub fn drag_window(&self) -> Option<GdkWindow> {
        self.0.drag_window.borrow().clone()
    }

    // GTK create_drag_window: an input-only child over the allocation selecting button events;
    // a separator item's event window exists whenever realized and also selects motion.
    fn create_drag_window(&self) -> Result<(), WidgetNativeError> {
        let widget = self.widget();
        let parent = widget
            .get_parent_window()?
            .ok_or(WidgetNativeError::MissingWindow)?;
        let mut events = widget
            .get_events()
            .union(GdkEventMask::BUTTON_PRESS)
            .union(GdkEventMask::BUTTON_RELEASE);
        if self.kind() == ToolItemKind::Separator {
            events = events.union(GdkEventMask::POINTER_MOTION);
        }
        let backend = parent.native_display();
        let created = backend
            .worker()
            .wait_native(backend.create_child_logical(
                &parent,
                drag_geometry(widget.allocation()),
                events,
                true,
            ))
            .map_err(GdkWindowError::Worker)??;
        widget.register_window(created.window.clone())?;
        *self.0.drag_window.borrow_mut() = Some(created.window);
        Ok(())
    }

    fn destroy_drag_window(&self) -> Result<(), WidgetNativeError> {
        let Some(window) = self.0.drag_window.borrow_mut().take() else {
            return Ok(());
        };
        let widget = self.widget();
        if widget.owns_registered_window(&window) {
            widget.unregister_window(&window)?;
        }
        window
            .native_display()
            .worker()
            .wait_native(window.destroy())
            .map_err(GdkWindowError::Worker)??;
        Ok(())
    }

    pub fn set_tooltip_text(&self, text: Option<&str>) -> Result<(), ToolError> {
        self.widget().ensure_live()?;
        self.set_tooltip(text, false, false)
    }

    pub fn set_tooltip_markup(&self, text: Option<&str>) -> Result<(), ToolError> {
        self.widget().ensure_live()?;
        self.set_tooltip(text, true, false)
    }

    fn set_tooltip(&self, text: Option<&str>, markup: bool, arrow: bool) -> Result<(), ToolError> {
        let target = if arrow {
            self.0
                .arrow
                .as_ref()
                .map(|(arrow, _)| arrow.widget().clone())
        } else {
            self.tooltip_child()
        };
        {
            let mut state = self.0.state.borrow_mut();
            let slot = if arrow {
                &mut state.arrow_tooltip
            } else {
                &mut state.tooltip
            };
            *slot = text.map(|text| (text.to_owned(), markup));
        }
        if let Some(target) = target {
            if markup {
                target.set_tooltip_markup(text)?;
            } else {
                target.set_tooltip_text(text)?;
            }
        }
        self.0.changed.emit(&ToolChange {
            item: self.clone(),
            property: if arrow {
                ToolProperty::ArrowTooltip
            } else {
                ToolProperty::Tooltip
            },
        });
        Ok(())
    }

    // GTK forwards to the current bin child only; stored requests are never replayed.
    fn tooltip_child(&self) -> Option<WidgetState> {
        if let Some(content) = &self.0.menu_content {
            return Some(content.widget());
        }
        match self.kind() {
            ToolItemKind::Plain => self
                .0
                .state
                .borrow()
                .child
                .as_ref()
                .map(|(child, _)| child.widget_state()),
            ToolItemKind::Separator => None,
            _ => self.0.control.owned().map(|child| child.widget_state()),
        }
    }

    pub fn tooltip(&self) -> Option<(String, bool)> {
        self.0.state.borrow().tooltip.clone()
    }

    pub fn set_child(&self, child: Option<OwnedWidget>) -> Result<(), ToolError> {
        if self.kind() != ToolItemKind::Plain {
            return Err(ToolError::WrongKind);
        }
        self.set_owned(child, ToolProperty::LabelWidget)
    }

    // A custom body that is the button's whole content (icon-only or text-only style) is the
    // button's own child, which only the button can release.
    fn remove_content_widget(&self, object: &OwnedWidget) -> Result<(), ToolError> {
        let widget = object.widget_state();
        if !widget.has_container_parent() {
            return Ok(());
        }
        if let Some(button) = self.0.control.button() {
            let root = button
                .get_child()
                .is_some_and(|child| child.widget_state().shares_state_with(&widget));
            if root {
                drop(button.set_child(None)?);
                return Ok(());
            }
        }
        object.remove_from_parent().map_err(ToolError::ChildRemoval)
    }

    // Plain items pack the child into their body; buttons keep icon/label widgets as content
    // properties consumed by the next contents rebuild.
    fn set_owned(
        &self,
        object: Option<OwnedWidget>,
        property: ToolProperty,
    ) -> Result<(), ToolError> {
        self.widget().ensure_live()?;
        let plain = self.kind() == ToolItemKind::Plain;
        let previous = {
            let state = self.0.state.borrow();
            match property {
                ToolProperty::IconWidget => state.icon_widget.clone(),
                ToolProperty::LabelWidget if !plain => state.label_widget.clone(),
                _ => state.child.as_ref().map(|(object, _)| object.clone()),
            }
        };
        let unchanged = match (&previous, &object) {
            (None, None) => true,
            (Some(old), Some(new)) => old.widget_state().shares_state_with(&new.widget_state()),
            _ => false,
        };
        if unchanged {
            return Ok(());
        }
        if let Some(object) = &object {
            object.widget_state().ensure_live()?;
        }
        if let Some(previous) = &previous {
            self.remove_content_widget(previous)?;
        }
        // As GTK's bin allocation, the plain child fills the whole item allocation.
        let admitted = match (&object, plain) {
            (Some(object), true) => Some((
                object.clone(),
                self.0.body.pack_start(object.clone(), true, true, 0)?,
            )),
            _ => None,
        };
        let retired = {
            let mut state = self.0.state.borrow_mut();
            match property {
                ToolProperty::IconWidget => std::mem::replace(&mut state.icon_widget, object),
                ToolProperty::LabelWidget if !plain => {
                    std::mem::replace(&mut state.label_widget, object)
                }
                _ => std::mem::replace(&mut state.child, admitted).map(|(object, _)| object),
            }
        };
        drop(retired);
        if plain {
            self.refresh_contents()?;
        } else {
            self.0.contents_invalid.set(true);
            let name = property
                .content_notification()
                .ok_or(ToolError::WrongKind)?;
            self.widget().notify_property(name);
        }
        self.0.changed.emit(&ToolChange {
            item: self.clone(),
            property,
        });
        Ok(())
    }

    pub fn get_proxy_menu_item(&self, id: &str) -> Option<MenuItem> {
        self.0
            .state
            .borrow()
            .proxy
            .as_ref()
            .filter(|(stored, _)| stored == id)
            .map(|(_, item)| item.clone())
    }

    pub fn set_proxy_menu_item(&self, id: &str, proxy: Option<&MenuItem>) -> Result<(), ToolError> {
        if let Some(proxy) = proxy {
            proxy.widget().set_sensitive(self.widget().is_sensitive())?;
        }
        let (old, handler, old_check) = {
            let mut state = self.0.state.borrow_mut();
            (
                std::mem::replace(
                    &mut state.proxy,
                    proxy.map(|proxy| (id.to_owned(), proxy.clone())),
                ),
                state.proxy_active_handler.take(),
                state.proxy_check.take(),
            )
        };
        if let (Some((_, proxy)), Some(handler)) = (&old, handler) {
            proxy.disconnect(handler);
        }
        drop((old, old_check));
        self.0.changed.emit(&ToolChange {
            item: self.clone(),
            property: ToolProperty::Proxy,
        });
        Ok(())
    }

    /// Emit create-menu-proxy; when no handler claims it, the class default builds the proxy.
    /// Terminal destroy: a destroyed item emits nothing and answers its last proxy.
    pub fn retrieve_proxy_menu_item(&self) -> Result<Option<MenuItem>, ToolError> {
        if !self.widget().is_destroyed() && self.0.create_proxy.emit_handled(self).is_none() {
            self.0.class.create_menu_proxy(self)?;
        }
        Ok(self
            .0
            .state
            .borrow()
            .proxy
            .as_ref()
            .map(|(_, item)| item.clone()))
    }

    /// Class create-menu-proxy defaults: a related action supplies the proxy first; separators
    /// get a separator item, toggles a check item and buttons an image item with a menu-size icon.
    pub fn create_menu_proxy_default(&self) -> Result<bool, ToolError> {
        if self.kind() == ToolItemKind::Separator {
            let separator = crate::menu::SeparatorMenuItem::new()?;
            self.set_proxy_menu_item(TOOL_SEPARATOR_PROXY_ID, Some(&separator.menu_item()))?;
            return Ok(true);
        }
        if self.create_action_proxy()? {
            return Ok(true);
        }
        if self.kind() == ToolItemKind::Plain {
            return Ok(false);
        }
        let button = ToolButton(self.clone());
        let (label, use_mnemonic) = button.proxy_label();
        let toggle = matches!(self.kind(), ToolItemKind::Toggle | ToolItemKind::Radio);
        let mut proxy_check = None;
        let (id, proxy) = if toggle {
            let check = CheckMenuItem::new_with_label(&label)?;
            check.set_draw_as_radio(self.kind() == ToolItemKind::Radio)?;
            check.set_active(self.0.control.active())?;
            let item = check.item().clone();
            proxy_check = Some(check);
            (TOGGLE_TOOL_BUTTON_PROXY_ID, item)
        } else {
            let environment = crate::menu::ImageMenuEnvironment::new(
                self.0.environment.stock_registry(),
                self.0.environment.0.icon_provider.borrow().clone(),
            );
            let item = crate::menu::ImageMenuItem::with_environment(
                Some(&label),
                use_mnemonic,
                &environment,
            )?;
            if let Some(image) = button.proxy_image()? {
                item.set_image(Some(&image))?;
            }
            (TOOL_BUTTON_PROXY_ID, item.item())
        };
        proxy.set_use_underline(use_mnemonic)?;
        let weak = self.downgrade();
        let handler = proxy.connect_activate(move |_| {
            if let Some(item) = weak.upgrade() {
                if !item.0.proxy_sync.get() {
                    if let Some(button) = item.0.control.button() {
                        let _ = button.clicked();
                    }
                }
            }
        });
        self.set_proxy_menu_item(id, Some(&proxy))?;
        let mut state = self.0.state.borrow_mut();
        state.proxy_active_handler = Some(handler);
        state.proxy_check = proxy_check;
        Ok(true)
    }

    // GTK _gtk_tool_item_create_menu_proxy: an action that is visible when overflown creates
    // the proxy; a hidden one leaves none. Without an action nothing is handled.
    fn create_action_proxy(&self) -> Result<bool, ToolError> {
        let action = self.0.state.borrow().action.clone();
        let Some(action) = action else {
            return Ok(false);
        };
        if !action.get_visible_overflown() {
            self.set_proxy_menu_item(TOOL_ACTION_PROXY_ID, None)?;
            return Ok(true);
        }
        let created = action.create_menu_item().map_err(ToolError::Action)?;
        let item = if let Some(item) = created.downcast_ref::<MenuItem>() {
            item.clone()
        } else if let Some(item) = created.downcast_ref::<CheckMenuItem>() {
            item.item().clone()
        } else if let Some(item) = created.downcast_ref::<crate::menu::RadioMenuItem>() {
            item.item().clone()
        } else if let Some(item) = created.downcast_ref::<crate::menu::ImageMenuItem>() {
            item.item()
        } else {
            return Err(ToolError::WrongKind);
        };
        self.set_proxy_menu_item(TOOL_ACTION_PROXY_ID, Some(&item))?;
        Ok(true)
    }

    pub fn rebuild_menu(&self) -> Result<(), ToolError> {
        match self.toolbar() {
            Some(toolbar) => toolbar.0.class.rebuild_menu(&toolbar),
            None => Ok(()),
        }
    }

    pub fn toolbar_reconfigured(&self) -> Result<(), ToolError> {
        self.widget().ensure_live()?;
        self.0.reconfigured.emit(self);
        self.0.class.toolbar_reconfigured(self)?;
        Ok(self.0.body.invalidate_layout()?)
    }

    pub fn reconfigured_default(&self) -> Result<(), ToolError> {
        self.refresh_contents()
    }

    fn retire_owned(&self, id: WidgetBoxChildId) {
        let retired = {
            let mut state = self.0.state.borrow_mut();
            if state
                .child
                .as_ref()
                .is_some_and(|(_, admitted)| *admitted == id)
            {
                state.child.take()
            } else {
                None
            }
        };
        drop(retired);
    }

    fn update_text_group(
        &self,
        group: Option<crate::size_group::SizeGroup>,
        widget: Option<WidgetState>,
    ) -> Result<(), ToolError> {
        let desired = group.zip(widget);
        let current = self.0.state.borrow().text_group.clone();
        if let (Some((old_group, old_id, old_widget)), Some((group, widget))) = (&current, &desired)
        {
            if old_group.id() == group.id()
                && old_widget.shares_state_with(widget)
                && old_group.members()?.contains(old_id)
            {
                return Ok(());
            }
        }
        if let Some((group, id, _)) = self.0.state.borrow_mut().text_group.take() {
            match group.remove_widget(id) {
                Ok(())
                | Err(
                    crate::size_group::SizeGroupError::NotMember
                    | crate::size_group::SizeGroupError::UnknownGroup
                    | crate::size_group::SizeGroupError::UnknownWidget,
                ) => {}
                Err(error) => return Err(error.into()),
            }
        }
        if let Some((group, widget)) = desired {
            let id = group.add_widget(&widget)?;
            self.0.state.borrow_mut().text_group = Some((group, id, widget));
        }
        Ok(())
    }

    fn notify_contents(&self, property: &str) -> Result<(), ToolError> {
        if property == "is-important" {
            self.0.contents_invalid.set(true);
        }
        if self.0.contents_invalid.get() {
            self.refresh_contents()?;
        }
        Ok(())
    }

    // Local pixels win; otherwise, as GTK, a stock id known to the factories makes a stock Image
    // and an icon name a named Image at the shell icon size, resolved by any installed provider.
    fn resolve_icon(
        &self,
        stock: Option<&ToolStockItem>,
        stock_id: Option<&str>,
        icon_name: Option<&str>,
    ) -> Result<Option<Image>, ToolError> {
        let environment = &self.0.environment.0;
        let pixels = stock
            .and_then(|stock| stock.icon.clone())
            .or_else(|| icon_name.and_then(|name| environment.icons.borrow().get(name).cloned()));
        if let Some(pixels) = pixels {
            return Ok(Some(Image::new_from_pixels(pixels)));
        }
        let factories = environment.stock_registry.icon_factories();
        let stock_id = stock_id.filter(|id| factories.lookup_default(id).is_some());
        if stock_id.is_none() && icon_name.is_none() {
            return Ok(None);
        }
        let image = Image::new();
        image.set_icon_factories(&factories)?;
        image.set_icon_provider(environment.icon_provider.borrow().clone())?;
        match stock_id {
            Some(id) => image.set_from_stock(Some(id), self.get_icon_size())?,
            None => image.set_from_icon_name(icon_name, self.get_icon_size())?,
        }
        Ok(Some(image))
    }

    // Rebuild the button child from the toolbar style, as GTK's construct_contents does.
    fn refresh_contents(&self) -> Result<(), ToolError> {
        self.0.contents_invalid.set(false);
        let orientation = self.get_orientation();
        let in_toolbar = self.toolbar().is_some();
        let (important, label, underline, stock_id, icon_name, icon_widget, label_widget) = {
            let state = self.0.state.borrow();
            (
                state.important,
                state.label.clone(),
                state.use_underline,
                state.stock_id.clone(),
                state.icon_name.clone(),
                state.icon_widget.clone(),
                state.label_widget.clone(),
            )
        };
        // Inside a toolbar its allocation owns child visibility, as GTK's item states do.
        if !in_toolbar {
            self.widget().set_child_visible(true)?;
        }
        if let Some(button) = self.0.control.button() {
            let stock = stock_id
                .as_deref()
                .and_then(|id| self.0.environment.stock(id));
            let resolved = if icon_widget.is_none() {
                self.resolve_icon(stock.as_ref(), stock_id.as_deref(), icon_name.as_deref())?
            } else {
                None
            };
            let text_orientation = self.get_text_orientation();
            let mut style = self.get_toolbar_style();
            let mut show_icon = style != ToolbarStyle::Text;
            let mut show_label = matches!(style, ToolbarStyle::Text | ToolbarStyle::Both)
                || style == ToolbarStyle::BothHorizontal
                    && (important
                        || orientation == BoxOrientation::Vertical
                        || text_orientation == BoxOrientation::Vertical);
            if style != ToolbarStyle::Text
                && icon_widget.is_none()
                && stock_id.is_none()
                && icon_name.is_none()
            {
                show_icon = false;
                show_label = true;
                style = ToolbarStyle::Text;
            }
            if style == ToolbarStyle::Text
                && label.is_none()
                && label_widget.is_none()
                && stock_id.is_none()
            {
                show_icon = true;
                show_label = false;
                style = ToolbarStyle::Icons;
            }
            // Property-owned custom bodies survive; detach them before generated content dies.
            for custom in [&icon_widget, &label_widget].into_iter().flatten() {
                self.remove_content_widget(custom)?;
            }
            if let Some(root) = button.set_child(None)? {
                root.widget_state().destroy();
            }
            let label = if !show_label {
                None
            } else if let Some(label) = label_widget {
                Some(label)
            } else {
                let elide = if label.is_some() {
                    underline
                } else {
                    stock.is_some()
                };
                let text = label
                    .or_else(|| stock.as_ref().map(|stock| stock.label.clone()))
                    .unwrap_or_default();
                let label = crate::widget::Label::new(if elide {
                    elide_underscores(&text)
                } else {
                    text
                });
                label.widget().set_visible(true)?;
                Some(OwnedWidget::new(label))
            };
            let alignment = self.get_text_alignment();
            let mut content_orientation = BoxOrientation::Horizontal;
            if let Some(label) = label
                .as_ref()
                .and_then(|label| label.downcast_ref::<crate::widget::Label>())
            {
                content_orientation = text_orientation;
                let vertical = text_orientation == BoxOrientation::Vertical;
                label.set_ellipsize(if vertical {
                    TextEllipsizeMode::None
                } else {
                    self.get_ellipsize_mode()
                })?;
                let angle = match (vertical, self.widget().direction()) {
                    (false, _) => 0.0,
                    (true, WidgetLayoutDirection::RightToLeft) => -TOOL_VERTICAL_LABEL_ANGLE,
                    (true, _) => TOOL_VERTICAL_LABEL_ANGLE,
                };
                label.set_angle(angle)?;
                label.widget().set_alignment(
                    layout_axis(vertical),
                    alignment_for(alignment, vertical, false),
                )?;
            }
            let generated_icon = icon_widget.is_none();
            let icon = if show_icon {
                icon_widget.or_else(|| resolved.map(OwnedWidget::new))
            } else {
                None
            };
            if let Some(icon) = &icon {
                if let Some(image) = icon.downcast_ref::<Image>() {
                    image.set_icon_size(self.get_icon_size())?;
                }
                let vertical = content_orientation == BoxOrientation::Vertical;
                icon.widget_state().set_alignment(
                    layout_axis(vertical),
                    alignment_for(alignment, vertical, true),
                )?;
                if generated_icon {
                    icon.widget_state().set_visible(true)?;
                }
            }
            self.update_text_group(
                self.get_text_size_group(),
                icon.as_ref().map(OwnedWidget::widget_state),
            )?;
            let root = match style {
                ToolbarStyle::Icons => icon,
                ToolbarStyle::Text => label,
                ToolbarStyle::Both | ToolbarStyle::BothHorizontal => {
                    Some(self.pack_contents(style, content_orientation, icon, label)?)
                }
            };
            drop(button.set_child(root.as_ref())?);
            let context = button
                .widget()
                .get_style_context()
                .map_err(ToolError::Style)?;
            for (class, present) in [
                ("image-button", style != ToolbarStyle::Text),
                ("text-button", style != ToolbarStyle::Icons),
            ] {
                if present {
                    context.add_class(class).map_err(ToolError::StyleContext)?;
                } else {
                    context.remove_class(class);
                }
            }
            button.set_relief(self.get_relief_style())?;
            if let Some(contents) = &self.0.menu_content {
                contents.set_orientation(orientation)?;
            }
            if let Some((_, image)) = &self.0.arrow {
                image.set_from_icon_name(Some(arrow_icon(orientation)), IconSize::BUTTON)?;
            }
        }
        self.rebuild_menu()?;
        Ok(self.widget().queue_resize()?)
    }

    fn pack_contents(
        &self,
        style: ToolbarStyle,
        content_orientation: BoxOrientation,
        icon: Option<OwnedWidget>,
        label: Option<OwnedWidget>,
    ) -> Result<OwnedWidget, ToolError> {
        let horizontal = content_orientation == BoxOrientation::Horizontal;
        let box_orientation = if (style == ToolbarStyle::Both) == horizontal {
            BoxOrientation::Vertical
        } else {
            BoxOrientation::Horizontal
        };
        let stacked = style == ToolbarStyle::BothHorizontal && !horizontal;
        let contents = WidgetBox::new(box_orientation, 0);
        contents.set_spacing_raw(self.icon_spacing()?)?;
        let has_label = label.is_some();
        if let Some(icon) = icon {
            if stacked {
                contents.pack_end(icon, !has_label, true, 0)?;
            } else {
                contents.pack_start(icon, style == ToolbarStyle::Both || !has_label, true, 0)?;
            }
        }
        if let Some(label) = label {
            if stacked {
                contents.pack_start(label, true, true, 0)?;
            } else {
                contents.pack_end(label, style == ToolbarStyle::BothHorizontal, true, 0)?;
            }
        }
        contents.widget().set_visible(true)?;
        Ok(OwnedWidget::new(contents))
    }

    fn icon_spacing(&self) -> Result<i32, ToolError> {
        let value = self
            .widget()
            .style_get_property(TOOL_ICON_SPACING_PROPERTY)
            .map_err(ToolError::Style)?;
        match value {
            crate::style_values::StyleValue::Number(value)
                if value.is_finite()
                    && value >= 0.0
                    && value <= f64::from(i32::MAX)
                    && value.fract() == 0.0 =>
            {
                Ok(value as i32)
            }
            _ => Err(ToolError::InvalidSize),
        }
    }

    fn refresh_icon_spacing(&self) -> Result<(), ToolError> {
        let root = self
            .0
            .control
            .button()
            .and_then(|button| button.get_child());
        if let Some(contents) = root
            .as_ref()
            .and_then(|root| root.downcast_ref::<WidgetBox>())
        {
            contents.set_spacing_raw(self.icon_spacing()?)?;
        }
        Ok(())
    }

    // Mirror the related action's properties, as gtk_activatable_sync_action_properties does.
    fn sync_action(
        &self,
        action: &Action,
        property: Option<ActionProperty>,
    ) -> Result<(), ToolError> {
        let snapshot = action.snapshot();
        let includes = |properties: &[ActionProperty]| {
            property.is_none_or(|value| properties.contains(&value))
        };
        if includes(&[ActionProperty::Visible, ActionProperty::ActionGroup]) {
            self.widget().set_visible(action.is_visible())?;
        }
        if includes(&[ActionProperty::Sensitive, ActionProperty::ActionGroup]) {
            self.widget().set_sensitive(action.is_sensitive())?;
        }
        if includes(&[ActionProperty::Tooltip]) {
            self.set_tooltip_text(snapshot.tooltip.as_deref())?;
        }
        if includes(&[ActionProperty::VisibleHorizontal]) {
            self.set_visible_horizontal(snapshot.visible_horizontal)?;
        }
        if includes(&[ActionProperty::VisibleVertical]) {
            self.set_visible_vertical(snapshot.visible_vertical)?;
        }
        if self.0.use_action_appearance.get() {
            if includes(&[ActionProperty::IsImportant]) {
                self.set_is_important(snapshot.is_important)?;
            }
            if self.0.control.button().is_some() {
                let button = ToolButton(self.clone());
                if includes(&[ActionProperty::ShortLabel]) {
                    button.set_label(snapshot.short_label.as_deref())?;
                }
                if property.is_none() {
                    button.set_use_underline(true)?;
                }
                if includes(&[ActionProperty::StockId]) {
                    button.set_stock_id(snapshot.stock_id.as_deref())?;
                }
                if includes(&[ActionProperty::IconName]) {
                    button.set_icon_name(snapshot.icon_name.as_deref())?;
                }
                if includes(&[
                    ActionProperty::StockId,
                    ActionProperty::IconName,
                    ActionProperty::Gicon,
                ]) {
                    let image = action
                        .create_icon_at_size(self.get_icon_size())
                        .map_err(ToolError::Action)?;
                    if let Some(image) = &image {
                        image.widget().set_visible(true)?;
                    }
                    button.set_icon_widget(image.map(OwnedWidget::new))?;
                }
            }
        }
        if let (true, Some(active)) = (includes(&[ActionProperty::Active]), snapshot.active) {
            let _block = ActionActivationBlock::new(action);
            match &self.0.control {
                Control::Toggle(toggle) => toggle.synchronize_active(active)?,
                Control::Radio(radio) => radio.set_active(active)?,
                _ => {}
            }
        }
        Ok(())
    }

    // Toggle controls flip first (a radio already did in its click class), then the related
    // action activates and clicked is emitted.
    fn clicked_default(&self) -> Result<(), ToolError> {
        if let Control::Toggle(button) = &self.0.control {
            button.synchronize_active(!button.is_active())?;
        }
        self.synchronize_proxy()?;
        let action = self.0.state.borrow().action.clone();
        if let Some(action) = action {
            let _ = action.activate();
        }
        let button = ToolButton(self.clone());
        self.0.class.clicked(&button)?;
        self.0.clicked.emit(&button);
        Ok(())
    }

    // The proxy activation handler checks proxy_sync, so syncing does not click back.
    fn synchronize_proxy(&self) -> Result<(), ToolError> {
        if self.0.proxy_sync.replace(true) {
            return Ok(());
        }
        let proxy = self.0.state.borrow().proxy_check.clone();
        let active = self.0.control.active();
        let result = match proxy {
            Some(proxy) if proxy.get_active() != active => proxy.set_active(active),
            _ => Ok(()),
        };
        self.0.proxy_sync.set(false);
        Ok(result?)
    }

    fn active_changed(&self) -> Result<(), ToolError> {
        self.synchronize_proxy()?;
        self.widget().notify_property("active");
        let toggle = ToggleToolButton(self.clone());
        self.0.class.toggled(&toggle)?;
        self.0.toggled.emit(&toggle);
        self.0.changed.emit(&ToolChange {
            item: self.clone(),
            property: ToolProperty::Active,
        });
        Ok(())
    }

    fn base_changed(&self, change: &WidgetChange) {
        let proxy = self
            .0
            .state
            .borrow()
            .proxy
            .as_ref()
            .map(|(_, proxy)| proxy.clone());
        if let Some(proxy) = proxy {
            let _ = proxy.widget().set_sensitive(self.widget().is_sensitive());
        }
        if matches!(change, WidgetChange::Visible(_)) && self.kind() != ToolItemKind::Separator {
            if let Some(toolbar) = self.toolbar() {
                let _ = toolbar.synchronize_ui_content();
            }
        }
        if matches!(change, WidgetChange::Destroyed) {
            self.retire_destroyed();
        }
    }

    // Destruction releases the action, menu, proxy and content owners outside state borrows and,
    // as GObject dispose, every handler (pending ones of a running emission included).
    fn retire_destroyed(&self) {
        self.0.changed.disconnect_all();
        self.0.create_proxy.disconnect_all();
        self.0.reconfigured.disconnect_all();
        self.0.clicked.disconnect_all();
        self.0.toggled.disconnect_all();
        self.0.show_menu.disconnect_all();
        let binding = self.0.action_binding.take();
        drop(binding);
        let (action, menu, handlers, proxy, proxy_handler, proxy_check, group, children) = {
            let mut state = self.0.state.borrow_mut();
            (
                state.action.take(),
                state.menu.take(),
                (state.menu_handler.take(), state.menu_deactivate.take()),
                state.proxy.take(),
                state.proxy_active_handler.take(),
                state.proxy_check.take(),
                state.text_group.take(),
                (
                    state.icon_widget.take(),
                    state.label_widget.take(),
                    state.child.take(),
                ),
            )
        };
        drop((action, proxy_check, children));
        if let Some((group, id, _)) = group {
            let _ = group.remove_widget(id);
        }
        if let Some(menu) = menu {
            if let Some(handler) = handlers.0 {
                menu.widget().disconnect_changed(handler);
            }
            if let Some(handler) = handlers.1 {
                menu.shell().disconnect(handler);
            }
            menu.widget().destroy();
        }
        if let (Some((_, proxy)), Some(handler)) = (&proxy, proxy_handler) {
            proxy.disconnect(handler);
        }
        if let Some(toolbar) = self.toolbar() {
            toolbar.retire_destroyed(self);
        }
    }

    pub fn connect_changed(&self, callback: impl Fn(&ToolChange) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn connect_create_menu_proxy(
        &self,
        callback: impl Fn(&ToolItem) -> bool + 'static,
    ) -> HandlerId {
        self.0.create_proxy.connect(callback)
    }

    pub fn connect_toolbar_reconfigured(
        &self,
        callback: impl Fn(&ToolItem) + 'static,
    ) -> HandlerId {
        self.0.reconfigured.connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.changed.disconnect(handler)
            || self.0.create_proxy.disconnect(handler)
            || self.0.reconfigured.disconnect(handler)
            || self.0.clicked.disconnect(handler)
            || self.0.toggled.disconnect(handler)
            || self.0.show_menu.disconnect(handler)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToolButtonProperty {
    Label,
    UseUnderline,
    IconName,
    StockId,
    IconWidget,
    LabelWidget,
}

impl ToolButtonProperty {
    pub fn name(self) -> &'static str {
        match self {
            Self::Label => "label",
            Self::UseUnderline => "use-underline",
            Self::IconName => "icon-name",
            Self::StockId => "stock-id",
            Self::IconWidget => "icon-widget",
            Self::LabelWidget => "label-widget",
        }
    }
}

#[derive(Clone)]
pub enum ToolButtonValue {
    Text(Option<String>),
    Boolean(bool),
    Widget(Option<OwnedWidget>),
}

macro_rules! tool_item_wrapper {
    ($($name:ident),*) => {
        $(#[derive(Clone)]
        pub struct $name(ToolItem);

        impl WidgetObject for $name {
            fn activatable(&self) -> Option<&dyn crate::action::Activatable> {
                Some(&self.0)
            }

            fn widget_state(&self) -> WidgetState {
                self.0.widget()
            }

            fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
                self.0.show_all_children()
            }
        }

        impl $name {
            pub fn item(&self) -> &ToolItem {
                &self.0
            }
        })*
    };
}

tool_item_wrapper!(
    ToolButton,
    ToggleToolButton,
    RadioToolButton,
    MenuToolButton,
    SeparatorToolItem
);

impl crate::action::Activatable for ToolItem {
    fn get_related_action(&self) -> Option<Action> {
        ToolButton(self.clone()).get_related_action()
    }

    fn set_related_action(&self, action: Option<&Action>) -> Result<(), ActionError> {
        ToolButton(self.clone())
            .set_related_action(action.cloned())
            .map_err(crate::action::action_proxy_failure)
    }

    fn get_use_action_appearance(&self) -> bool {
        self.0.use_action_appearance.get()
    }

    fn set_use_action_appearance(&self, enabled: bool) -> Result<(), ActionError> {
        ToolButton(self.clone())
            .set_use_action_appearance(enabled)
            .map_err(crate::action::action_proxy_failure)
    }
}

impl ToolButton {
    pub fn property(&self, property: ToolButtonProperty) -> ToolButtonValue {
        match property {
            ToolButtonProperty::Label => ToolButtonValue::Text(self.get_label()),
            ToolButtonProperty::UseUnderline => ToolButtonValue::Boolean(self.get_use_underline()),
            ToolButtonProperty::IconName => ToolButtonValue::Text(self.get_icon_name()),
            ToolButtonProperty::StockId => ToolButtonValue::Text(self.get_stock_id()),
            ToolButtonProperty::IconWidget => ToolButtonValue::Widget(self.get_icon_widget()),
            ToolButtonProperty::LabelWidget => ToolButtonValue::Widget(self.get_label_widget()),
        }
    }

    pub fn set_property(
        &self,
        property: ToolButtonProperty,
        value: ToolButtonValue,
    ) -> Result<(), ToolError> {
        match (property, value) {
            (ToolButtonProperty::Label, ToolButtonValue::Text(value)) => {
                self.set_label(value.as_deref())
            }
            (ToolButtonProperty::UseUnderline, ToolButtonValue::Boolean(value)) => {
                self.set_use_underline(value)
            }
            (ToolButtonProperty::IconName, ToolButtonValue::Text(value)) => {
                self.set_icon_name(value.as_deref())
            }
            (ToolButtonProperty::StockId, ToolButtonValue::Text(value)) => {
                self.set_stock_id(value.as_deref())
            }
            (ToolButtonProperty::IconWidget, ToolButtonValue::Widget(value)) => {
                self.set_icon_widget(value)
            }
            (ToolButtonProperty::LabelWidget, ToolButtonValue::Widget(value)) => {
                self.set_label_widget(value)
            }
            _ => Err(ToolError::WrongPropertyValue),
        }
    }

    pub fn new(
        environment: &ToolEnvironment,
        icon: Option<OwnedWidget>,
        label: Option<&str>,
    ) -> Result<Self, ToolError> {
        Self::with_class(environment, icon, label, Rc::new(StandardToolClass))
    }

    pub fn with_class(
        environment: &ToolEnvironment,
        icon: Option<OwnedWidget>,
        label: Option<&str>,
        class: Rc<dyn ToolItemClass>,
    ) -> Result<Self, ToolError> {
        let button = Self(ToolItem::construct(
            environment,
            ToolItemKind::Button,
            label,
            class,
        )?);
        if icon.is_some() {
            button.set_icon_widget(icon)?;
        }
        Ok(button)
    }

    pub fn new_from_stock(environment: &ToolEnvironment, id: &str) -> Result<Self, ToolError> {
        let button = Self::new(environment, None, None)?;
        button.set_stock_id(Some(id))?;
        Ok(button)
    }

    pub fn button(&self) -> Button {
        self.0
            .0
            .control
            .button()
            .expect("tool button has concrete button")
    }

    pub fn get_label(&self) -> Option<String> {
        self.0.0.state.borrow().label.clone()
    }

    pub fn get_stock_id(&self) -> Option<String> {
        self.0.0.state.borrow().stock_id.clone()
    }

    pub fn get_icon_name(&self) -> Option<String> {
        self.0.0.state.borrow().icon_name.clone()
    }

    pub fn get_use_underline(&self) -> bool {
        self.0.0.state.borrow().use_underline
    }

    pub fn get_icon_widget(&self) -> Option<OwnedWidget> {
        self.0.0.state.borrow().icon_widget.clone()
    }

    pub fn get_label_widget(&self) -> Option<OwnedWidget> {
        self.0.0.state.borrow().label_widget.clone()
    }

    // GTK proxy caption: a Label label widget with its own underline flag, then the label
    // property with use-underline, then the stock label as a mnemonic, else an empty mnemonic.
    fn proxy_label(&self) -> (String, bool) {
        if let Some(label) = self
            .get_label_widget()
            .as_ref()
            .and_then(|widget| widget.downcast_ref::<crate::widget::Label>())
        {
            return (label.label(), label.use_underline());
        }
        if let Some(label) = self.get_label() {
            return (label, self.get_use_underline());
        }
        let stock = self
            .get_stock_id()
            .and_then(|id| self.0.0.environment.stock(&id))
            .map(|stock| stock.label);
        (stock.unwrap_or_default(), true)
    }

    // GTK clone_image_menu_size: an icon-based Image icon widget is recreated at menu size;
    // otherwise a stock id supplies a menu-size stock Image.
    fn proxy_image(&self) -> Result<Option<Image>, ToolError> {
        let menu_image = |source: Option<&Image>| -> Result<Image, ToolError> {
            let image = Image::new();
            let environment = &self.0.0.environment.0;
            let factories = source.map_or_else(
                || environment.stock_registry.icon_factories(),
                Image::icon_factories,
            );
            image.set_icon_factories(&factories)?;
            let provider = source.map_or_else(
                || environment.icon_provider.borrow().clone(),
                Image::icon_provider,
            );
            image.set_icon_provider(provider)?;
            Ok(image)
        };
        let icon_widget = self.get_icon_widget();
        if let Some(source) = icon_widget
            .as_ref()
            .and_then(|widget| widget.downcast_ref::<Image>())
        {
            let image = menu_image(Some(source))?;
            let size = IconSize::MENU;
            match source.storage_type() {
                crate::image::ImageStorageType::Stock => {
                    image.set_from_stock(source.get_stock().0.as_deref(), size)?
                }
                crate::image::ImageStorageType::IconName => {
                    image.set_from_icon_name(source.get_icon_name().0.as_deref(), size)?
                }
                crate::image::ImageStorageType::Gicon => {
                    image.set_from_gicon(source.get_gicon().0, size)?
                }
                crate::image::ImageStorageType::IconSet => {
                    image.set_from_icon_set(source.get_icon_set().0, size)?
                }
                _ => return Ok(None),
            }
            return Ok(Some(image));
        }
        let Some(stock_id) = self.get_stock_id() else {
            return Ok(None);
        };
        let image = menu_image(None)?;
        image.set_from_stock(Some(&stock_id), IconSize::MENU)?;
        Ok(Some(image))
    }

    pub fn set_label(&self, label: Option<&str>) -> Result<(), ToolError> {
        self.0.change(ToolProperty::Label, |state| {
            state.label = label.map(str::to_owned)
        })
    }

    pub fn set_stock_id(&self, id: Option<&str>) -> Result<(), ToolError> {
        self.0.change(ToolProperty::StockId, |state| {
            state.stock_id = id.map(str::to_owned)
        })
    }

    pub fn set_icon_name(&self, name: Option<&str>) -> Result<(), ToolError> {
        self.0.change(ToolProperty::IconName, |state| {
            state.icon_name = name.map(str::to_owned)
        })
    }

    pub fn set_use_underline(&self, value: bool) -> Result<(), ToolError> {
        self.0.set_flag(ToolProperty::UseUnderline, value, |state| {
            &mut state.use_underline
        })
    }

    pub fn set_icon_widget(&self, object: Option<OwnedWidget>) -> Result<(), ToolError> {
        self.0.set_owned(object, ToolProperty::IconWidget)
    }

    pub fn set_label_widget(&self, object: Option<OwnedWidget>) -> Result<(), ToolError> {
        self.0.set_owned(object, ToolProperty::LabelWidget)
    }

    pub fn get_related_action(&self) -> Option<Action> {
        self.0.0.state.borrow().action.clone()
    }

    pub fn get_use_action_appearance(&self) -> bool {
        self.0.0.use_action_appearance.get()
    }

    pub fn set_use_action_appearance(&self, enabled: bool) -> Result<(), ToolError> {
        if self.0.0.use_action_appearance.replace(enabled) == enabled {
            return Ok(());
        }
        match self.get_related_action() {
            Some(action) => self.0.sync_action(&action, None),
            None => Ok(()),
        }
    }

    /// Bind the item to an action: the binding follows action property changes, syncs once and
    /// then announces the proxy. The previous binding is released before syncing.
    pub fn set_related_action(&self, action: Option<Action>) -> Result<(), ToolError> {
        let same = match (self.get_related_action(), &action) {
            (None, None) => true,
            (Some(old), Some(new)) => old.same_action(new),
            _ => false,
        };
        if same {
            return Ok(());
        }
        let binding = action.as_ref().map(|action| {
            let proxy = crate::action::ActionWidgetProxy::prepare(action, &self.0.widget());
            let weak = self.0.downgrade();
            let handler = action.connect_changed(move |change| {
                if let Some(item) = weak.upgrade() {
                    let current = item.0.state.borrow().action.clone();
                    if current.is_some_and(|action| action.same_action(&change.action)) {
                        let _ = item.sync_action(&change.action, Some(change.property));
                    }
                }
            });
            ToolActionBinding {
                action: action.clone(),
                handler,
                proxy,
            }
        });
        let proxy = binding.as_ref().map(|binding| binding.proxy.clone());
        let retired = std::mem::replace(&mut self.0.0.state.borrow_mut().action, action.clone());
        let old_binding = self.0.0.action_binding.replace(binding);
        drop((old_binding, retired));
        if let Some(action) = &action {
            self.0.sync_action(action, None)?;
        }
        if let Some(proxy) = proxy {
            proxy.announce().map_err(ToolError::Action)?;
        }
        Ok(())
    }

    pub fn clicked(&self) -> Result<(), ToolError> {
        self.0.widget().ensure_live()?;
        Ok(self.button().clicked()?)
    }

    pub fn activate(&self) -> Result<(), ToolError> {
        Ok(self.button().activate()?)
    }

    pub fn capture_paint(
        &self,
        bounds: PixelRect,
        direction: WidgetLayoutDirection,
    ) -> Result<WidgetPaintSnapshot, WidgetPaintError> {
        match &self.0.0.control {
            Control::Toggle(button) => {
                WidgetPaintSnapshot::capture_toggle_with_direction(button, bounds, direction)
            }
            Control::Radio(button) => WidgetPaintSnapshot::capture_button_state(
                &button.button(),
                bounds,
                button.is_active(),
                direction,
            ),
            _ => WidgetPaintSnapshot::capture_button_with_direction(
                &self.button(),
                bounds,
                direction,
            ),
        }
    }

    pub fn connect_clicked(&self, callback: impl Fn(&ToolButton) + 'static) -> HandlerId {
        self.0.0.clicked.connect(callback)
    }

    /// An after-phase clicked handler: it runs after every ordinary clicked handler.
    pub fn connect_clicked_after(&self, callback: impl Fn(&ToolButton) + 'static) -> HandlerId {
        self.0.0.clicked.connect_after(callback)
    }
}

impl ToggleToolButton {
    pub fn new(environment: &ToolEnvironment) -> Result<Self, ToolError> {
        Self::with_class(environment, Rc::new(StandardToolClass))
    }

    pub fn with_class(
        environment: &ToolEnvironment,
        class: Rc<dyn ToolItemClass>,
    ) -> Result<Self, ToolError> {
        Ok(Self(ToolItem::construct(
            environment,
            ToolItemKind::Toggle,
            None,
            class,
        )?))
    }

    pub fn new_from_stock(environment: &ToolEnvironment, id: &str) -> Result<Self, ToolError> {
        let button = Self::new(environment)?;
        button.tool_button().set_stock_id(Some(id))?;
        Ok(button)
    }

    pub fn tool_button(&self) -> ToolButton {
        ToolButton(self.0.clone())
    }

    pub fn get_active(&self) -> bool {
        self.0.0.control.active()
    }

    /// gtk_toggle_tool_button_set_active: the click toggles (notify active, toggled), then
    /// active is notified once more.
    pub fn set_active(&self, value: bool) -> Result<(), ToolError> {
        self.0.widget().ensure_live()?;
        if self.get_active() == value {
            return Ok(());
        }
        self.tool_button().clicked()?;
        self.0.widget().notify_property("active");
        Ok(())
    }

    pub fn toggled(&self) -> Result<(), ToolError> {
        self.0.widget().ensure_live()?;
        self.0.0.class.toggled(self)?;
        self.0.0.toggled.emit(self);
        Ok(())
    }

    pub fn connect_toggled(&self, callback: impl Fn(&ToggleToolButton) + 'static) -> HandlerId {
        self.0.0.toggled.connect(callback)
    }

    /// An after-phase toggled handler: it runs after every ordinary toggled handler.
    pub fn connect_toggled_after(
        &self,
        callback: impl Fn(&ToggleToolButton) + 'static,
    ) -> HandlerId {
        self.0.0.toggled.connect_after(callback)
    }
}

impl RadioToolButton {
    pub fn new(environment: &ToolEnvironment, member: Option<&Self>) -> Result<Self, ToolError> {
        let radio = Self(ToolItem::construct(
            environment,
            ToolItemKind::Radio,
            None,
            Rc::new(StandardToolClass),
        )?);
        if member.is_some() {
            radio.set_group(member)?;
        }
        Ok(radio)
    }

    pub fn new_from_widget(member: &Self) -> Result<Self, ToolError> {
        Self::new(&member.0.0.environment, Some(member))
    }

    pub fn new_from_stock(
        environment: &ToolEnvironment,
        member: Option<&Self>,
        stock: &str,
    ) -> Result<Self, ToolError> {
        let radio = Self::new(environment, member)?;
        radio.tool_button().set_stock_id(Some(stock))?;
        Ok(radio)
    }

    pub fn new_with_stock_from_widget(member: &Self, stock: &str) -> Result<Self, ToolError> {
        Self::new_from_stock(&member.0.0.environment, Some(member), stock)
    }

    pub fn tool_button(&self) -> ToolButton {
        ToolButton(self.0.clone())
    }

    pub fn toggle(&self) -> ToggleToolButton {
        ToggleToolButton(self.0.clone())
    }

    fn radio(&self) -> &RadioButton {
        match &self.0.0.control {
            Control::Radio(radio) => radio,
            _ => unreachable!("radio body"),
        }
    }

    /// Group members whose radio body belongs to a RadioToolButton.
    pub fn get_group(&self) -> Result<Vec<RadioToolButton>, ToolError> {
        let mut result = Vec::new();
        for member in self
            .radio()
            .members()?
            .iter()
            .filter_map(|weak| weak.upgrade())
        {
            if let Some(item) = member.widget().tool_item_owner() {
                if matches!(&item.0.control, Control::Radio(radio) if radio.id() == member.id()) {
                    result.push(Self(item));
                }
            }
        }
        Ok(result)
    }

    pub fn set_group(&self, member: Option<&Self>) -> Result<(), ToolError> {
        Ok(self.radio().join_group(member.map(Self::radio))?)
    }

    /// GTK's writable group property is not explicit-notify: equal writes still notify.
    pub fn set_group_property(&self, member: Option<&Self>) -> Result<(), ToolError> {
        self.set_group(member)?;
        self.0.widget().notify_property("group");
        Ok(())
    }
}

impl MenuToolButton {
    pub fn new(
        environment: &ToolEnvironment,
        icon: Option<OwnedWidget>,
        label: Option<&str>,
    ) -> Result<Self, ToolError> {
        Self::with_class(environment, icon, label, Rc::new(StandardToolClass))
    }

    pub fn with_class(
        environment: &ToolEnvironment,
        icon: Option<OwnedWidget>,
        label: Option<&str>,
        class: Rc<dyn ToolItemClass>,
    ) -> Result<Self, ToolError> {
        let button = Self(ToolItem::construct(
            environment,
            ToolItemKind::Menu,
            label,
            class,
        )?);
        if icon.is_some() {
            button.tool_button().set_icon_widget(icon)?;
        }
        Ok(button)
    }

    pub fn new_from_stock(environment: &ToolEnvironment, stock: &str) -> Result<Self, ToolError> {
        let button = Self::new(environment, None, None)?;
        button.tool_button().set_stock_id(Some(stock))?;
        Ok(button)
    }

    pub fn tool_button(&self) -> ToolButton {
        ToolButton(self.0.clone())
    }

    /// The arrow is a ToggleButton holding the pan arrow image; it stays active while the menu
    /// popped up from it is shown.
    pub fn arrow_button(&self) -> ToggleButton {
        self.0.0.arrow.as_ref().expect("menu arrow").0.clone()
    }

    pub fn get_menu(&self) -> Option<Menu> {
        self.0.0.state.borrow().menu.clone()
    }

    /// GTK set_menu: a changed menu deactivates and detaches the old one, attaches the new one
    /// to this tool button and sets arrow sensitivity; menu always notifies.
    pub fn set_menu(&self, menu: Option<&Menu>) -> Result<(), ToolError> {
        let current = self.get_menu();
        let same = match (&current, menu) {
            (None, None) => true,
            (Some(old), Some(new)) => old.id() == new.id(),
            _ => false,
        };
        if !same {
            if let Some(old) = &current {
                if old.widget().is_visible() {
                    old.shell().deactivate()?;
                }
                let (handler, deactivate) = {
                    let mut state = self.0.0.state.borrow_mut();
                    (state.menu_handler.take(), state.menu_deactivate.take())
                };
                if let Some(handler) = handler {
                    old.widget().disconnect_changed(handler);
                }
                if let Some(handler) = deactivate {
                    old.shell().disconnect(handler);
                }
                old.detach()?;
                self.0.0.state.borrow_mut().menu = None;
            }
            let arrow = self.arrow_button();
            match menu {
                Some(menu) => self.attach_menu(menu)?,
                None => arrow.widget().set_sensitive(false)?,
            }
        }
        self.0.widget().notify_property("menu");
        self.0.0.changed.emit(&ToolChange {
            item: self.0.clone(),
            property: ToolProperty::Menu,
        });
        Ok(())
    }

    fn attach_menu(&self, menu: &Menu) -> Result<(), ToolError> {
        let source = menu.id();
        let weak = self.0.downgrade();
        let detacher: crate::menu::MenuDetacher = Rc::new(move |detach| {
            if let Some(item) = weak.upgrade() {
                MenuToolButton(item).retire_menu(detach.menu);
            }
        });
        menu.attach_to_widget(&self.0.widget(), Some(detacher))?;
        let weak = self.0.downgrade();
        let destroyed = menu.widget().connect_changed(move |change| {
            if matches!(change, WidgetChange::Destroyed) {
                if let Some(item) = weak.upgrade() {
                    MenuToolButton(item).retire_menu(source);
                }
            }
        })?;
        let weak = self.0.downgrade();
        let deactivate = menu.shell().connect_deactivate(move |_| {
            if let Some(item) = weak.upgrade() {
                let _ = MenuToolButton(item).arrow_button().set_active(false);
            }
        });
        {
            let mut state = self.0.0.state.borrow_mut();
            state.menu = Some(menu.clone());
            state.menu_handler = Some(destroyed);
            state.menu_deactivate = Some(deactivate);
        }
        Ok(self.arrow_button().widget().set_sensitive(true)?)
    }

    // GTK's menu detacher only forgets the menu; arrow sensitivity is left unchanged.
    fn retire_menu(&self, source: crate::menu::MenuId) {
        let retired = {
            let mut state = self.0.0.state.borrow_mut();
            if !state.menu.as_ref().is_some_and(|menu| menu.id() == source) {
                return;
            }
            (
                state.menu.take(),
                state.menu_handler.take(),
                state.menu_deactivate.take(),
            )
        };
        if let Some(menu) = &retired.0 {
            if let Some(handler) = retired.1 {
                menu.widget().disconnect_changed(handler);
            }
            if let Some(handler) = retired.2 {
                menu.shell().disconnect(handler);
            }
        }
    }

    /// Emit show-menu: the class handler runs first, then connected handlers. Terminal destroy:
    /// a destroyed button emits nothing.
    pub fn show_menu(&self) -> Result<Option<Menu>, ToolError> {
        self.0.widget().ensure_live()?;
        self.0.0.class.show_menu(self)?;
        self.0.0.show_menu.emit(self);
        Ok(self.get_menu().filter(|menu| !menu.widget().is_destroyed()))
    }

    /// Emit show-menu, then pop up the menu below a horizontal arrow or beside a vertical one
    /// through the menu's native popup binding.
    pub fn popup_menu_under_arrow(&self) -> Result<(), ToolError> {
        let Some(menu) = self.show_menu()? else {
            return Ok(());
        };
        let (anchor, menu_anchor) = match self.0.get_orientation() {
            BoxOrientation::Horizontal => (GdkGravity::SouthWest, GdkGravity::NorthWest),
            BoxOrientation::Vertical => (GdkGravity::NorthEast, GdkGravity::NorthWest),
        };
        menu.popup_at_widget(self.arrow_button().widget(), anchor, menu_anchor)?;
        Ok(())
    }

    // Keyboard activation toggles the arrow on; the menu pops up with its first item selected.
    fn arrow_toggled(&self) -> Result<(), ToolError> {
        let Some(menu) = self.get_menu() else {
            return Ok(());
        };
        if self.arrow_button().is_active() && !menu.widget().is_visible() {
            self.popup_menu_under_arrow()?;
            menu.shell().select_first(false)?;
        }
        Ok(())
    }

    pub fn set_arrow_tooltip_text(&self, text: Option<&str>) -> Result<(), ToolError> {
        self.0.set_tooltip(text, false, true)
    }

    pub fn set_arrow_tooltip_markup(&self, text: Option<&str>) -> Result<(), ToolError> {
        self.0.set_tooltip(text, true, true)
    }

    pub fn arrow_tooltip(&self) -> Option<(String, bool)> {
        self.0.0.state.borrow().arrow_tooltip.clone()
    }

    pub fn connect_show_menu(&self, callback: impl Fn(&MenuToolButton) + 'static) -> HandlerId {
        self.0.0.show_menu.connect(callback)
    }
}

impl SeparatorToolItem {
    pub fn new(environment: &ToolEnvironment) -> Result<Self, ToolError> {
        Ok(Self(ToolItem::construct(
            environment,
            ToolItemKind::Separator,
            None,
            Rc::new(StandardToolClass),
        )?))
    }

    pub fn get_draw(&self) -> bool {
        self.0.0.state.borrow().draw
    }

    /// GTK set_draw: the separator node keeps its space; a hidden line carries the invisible
    /// style class, is not drawn and lets button and motion events pass through.
    pub fn set_draw(&self, draw: bool) -> Result<(), ToolError> {
        self.0.widget().ensure_live()?;
        if std::mem::replace(&mut self.0.0.state.borrow_mut().draw, draw) == draw {
            return Ok(());
        }
        let widget = self.0.widget();
        let context = widget.get_style_context().map_err(ToolError::Style)?;
        let styled = if draw {
            context.remove_class(SEPARATOR_INVISIBLE_STYLE_CLASS);
            Ok(())
        } else {
            context
                .add_class(SEPARATOR_INVISIBLE_STYLE_CLASS)
                .map_err(ToolError::StyleContext)
        };
        let queued = widget.queue_draw();
        widget.notify_property("draw");
        self.0.0.changed.emit(&ToolChange {
            item: self.0.clone(),
            property: ToolProperty::Draw,
        });
        styled?;
        Ok(queued?)
    }
}

#[derive(Clone)]
pub struct ToolbarPolicyChange<T> {
    pub toolbar: Toolbar,
    pub value: T,
}

#[derive(Clone)]
pub struct ToolbarPopupRequest {
    pub toolbar: Toolbar,
    pub x: i32,
    pub y: i32,
    pub button: i32,
}

/// GTK toolbar class and tool shell virtual functions; items query their shell through these.
pub trait ToolbarClass {
    fn get_icon_size(&self, toolbar: &Toolbar) -> IconSize {
        toolbar.get_icon_size()
    }

    fn get_orientation(&self, toolbar: &Toolbar) -> BoxOrientation {
        toolbar.orientation()
    }

    fn get_style(&self, toolbar: &Toolbar) -> ToolbarStyle {
        toolbar.get_style()
    }

    fn get_relief_style(&self, toolbar: &Toolbar) -> ButtonRelief {
        toolbar.get_relief_style()
    }

    fn get_text_orientation(&self, _toolbar: &Toolbar) -> BoxOrientation {
        BoxOrientation::Horizontal
    }

    fn get_text_alignment(&self, _toolbar: &Toolbar) -> f32 {
        TOOL_TEXT_ALIGNMENT
    }

    fn get_ellipsize_mode(&self, _toolbar: &Toolbar) -> TextEllipsizeMode {
        TextEllipsizeMode::None
    }

    fn get_text_size_group(&self, _toolbar: &Toolbar) -> Option<crate::size_group::SizeGroup> {
        None
    }

    fn rebuild_menu(&self, toolbar: &Toolbar) -> Result<(), ToolError> {
        toolbar.rebuild_menu_default()
    }

    fn orientation_changed(
        &self,
        toolbar: &Toolbar,
        orientation: BoxOrientation,
    ) -> Result<(), ToolError> {
        toolbar.orientation_default(orientation)
    }

    fn style_changed(&self, toolbar: &Toolbar, style: ToolbarStyle) -> Result<(), ToolError> {
        toolbar.style_default(style)
    }

    fn popup_context_menu(&self, _request: &ToolbarPopupRequest) -> bool {
        false
    }
}

struct StandardToolbarClass;

impl ToolbarClass for StandardToolbarClass {}

/// Placement committed by the last toolbar allocation, as GTK's item states without sliding.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToolbarItemPlacement {
    Unallocated,
    Normal,
    Hidden,
    Overflown,
}

// Allocation is the last Normal goal rectangle; start and goal drive GTK's sliding animation.
struct ToolContentLayout {
    placement: Cell<ToolbarItemPlacement>,
    allocation: Cell<Option<GdkRectangle>>,
    start: Cell<GdkRectangle>,
    goal: Cell<GdkRectangle>,
}

struct ToolAdmission {
    item: ToolItem,
    id: WidgetBoxChildId,
    has_menu: Cell<Option<bool>>,
    layout: Rc<ToolContentLayout>,
}

impl ToolAdmission {
    fn new(item: &ToolItem, id: WidgetBoxChildId) -> Self {
        Self {
            item: item.clone(),
            id,
            has_menu: Cell::new(None),
            layout: Rc::new(ToolContentLayout {
                placement: Cell::new(ToolbarItemPlacement::Unallocated),
                allocation: Cell::new(None),
                start: Cell::new(GdkRectangle::default()),
                goal: Cell::new(GdkRectangle::default()),
            }),
        }
    }
}

// Drop-highlight placeholder separators sit before a logical index, outside item queries and
// menus; disappearing ones request no space and slide closed until sliding stops.
struct ToolPlaceholder {
    content: ToolAdmission,
    index: usize,
    disappearing: Cell<bool>,
}

// One physical toolbar content entry in layout order.
#[derive(Clone)]
struct ToolContent {
    item: ToolItem,
    placeholder: bool,
    disappearing: bool,
    layout: Rc<ToolContentLayout>,
}

struct ToolRequest {
    content: ToolContent,
    visible: bool,
    requisition: crate::widget_layout::Requisition,
    homogeneous: bool,
}

// Minimum requests with GTK's homogeneous button maxima; index 0 is width, 1 is height.
struct ToolbarRequests {
    entries: Vec<ToolRequest>,
    button_max: [i32; 2],
    child_max: [i32; 2],
    arrow: Option<crate::widget_layout::Requisition>,
}

impl ToolbarRequests {
    fn item_size(&self, entry: &ToolRequest, horizontal: bool) -> i64 {
        let size = if entry.homogeneous {
            self.button_max[usize::from(!horizontal)]
        } else if horizontal {
            entry.requisition.width
        } else {
            entry.requisition.height
        };
        i64::from(size)
    }
}

/// Approximate character width in Pango units; GTK gives homogeneous size to items no wider
/// than thirteen such characters.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ToolbarFontMetrics {
    approximate_character_width: u32,
    homogeneous_limit: u32,
}

impl ToolbarFontMetrics {
    pub fn new(approximate_character_width: i32) -> Result<Self, ToolError> {
        let width =
            u32::try_from(approximate_character_width).map_err(|_| ToolError::InvalidSize)?;
        let scale = crate::text_attributes::TEXT_FONT_SCALE as u32;
        let limit = width
            .checked_mul(TOOLBAR_HOMOGENEOUS_CHARACTERS)
            .and_then(|value| value.checked_add(scale / 2))
            .map(|value| value / scale)
            .filter(|value| *value <= crate::layout::MAX_PIXEL_COUNT)
            .ok_or(ToolError::InvalidSize)?;
        Ok(Self {
            approximate_character_width: width,
            homogeneous_limit: limit,
        })
    }

    pub fn approximate_character_width(self) -> u32 {
        self.approximate_character_width
    }
}

const UNMEASURED: WidgetAxisSize = WidgetAxisSize {
    minimum: -1,
    natural: -1,
};

const EMPTY_REQUEST: WidgetAxisSize = WidgetAxisSize {
    minimum: 0,
    natural: 0,
};

// Wraps the box class with the toolbar policy and its CSS gadget box; a group's item shell
// instead uses the GTK tool item group layout and clips items to its allocation.
struct ToolbarWidgetClass {
    owner: Weak<ToolbarInner>,
    parent: Rc<dyn crate::widget::WidgetClass>,
}

impl ToolbarWidgetClass {
    fn measure(&self, widget: &WidgetState, axis: WidgetLayoutAxis) -> WidgetAxisSize {
        let Some(toolbar) = self.toolbar() else {
            return UNMEASURED;
        };
        let request = match toolbar.group() {
            Some(group) => group.measure_items(axis, -1),
            None => toolbar.measure_axis(axis).and_then(|content| {
                Ok(crate::container::CssBoxExtents::of(widget)?.request(axis, content)?)
            }),
        };
        request.unwrap_or(UNMEASURED)
    }

    fn measure_for(
        &self,
        widget: &WidgetState,
        axis: WidgetLayoutAxis,
        for_size: i32,
    ) -> WidgetAxisSize {
        match self.toolbar().and_then(|toolbar| toolbar.group()) {
            Some(group) => group.measure_items(axis, for_size).unwrap_or(UNMEASURED),
            None => self.measure(widget, axis),
        }
    }

    fn toolbar(&self) -> Option<Toolbar> {
        self.owner.upgrade().map(Toolbar)
    }
}

impl crate::widget::WidgetClass for ToolbarWidgetClass {
    fn draw_checked(&self, draw: &crate::widget::WidgetDraw) -> Result<bool, WidgetClassError> {
        let allocation = draw.widget.allocation();
        if self.toolbar().and_then(|toolbar| toolbar.group()).is_none() {
            crate::container::draw_css_box(&draw.widget, &draw.context, allocation)?;
            return self.parent.draw_checked(draw);
        }
        let bounds = PixelRect::new(
            i64::from(allocation.x),
            i64::from(allocation.y),
            allocation.width.max(0) as u32,
            allocation.height.max(0) as u32,
        )
        .map_err(|error| WidgetClassError::Drawing(Box::new(error)))?;
        let Some(clip) = draw.context.clip.intersection(bounds) else {
            return Ok(false);
        };
        let mut context = draw.context.clone();
        context.clip = clip;
        self.parent.draw_checked(&crate::widget::WidgetDraw {
            widget: draw.widget.clone(),
            context,
        })
    }

    // GTK toolbar realize: an input-only event window over the allocation receives button,
    // motion and crossing events for empty toolbar space; group item shells have none.
    fn realize(&self, widget: &WidgetState) -> Result<(), WidgetNativeError> {
        self.parent.realize(widget)?;
        let Some(toolbar) = self.toolbar().filter(|toolbar| toolbar.group().is_none()) else {
            return Ok(());
        };
        let parent = widget
            .get_parent_window()?
            .ok_or(WidgetNativeError::MissingWindow)?;
        let events = GdkEventMask::BUTTON_PRESS
            .union(GdkEventMask::BUTTON_RELEASE)
            .union(GdkEventMask::POINTER_MOTION)
            .union(GdkEventMask::ENTER_NOTIFY)
            .union(GdkEventMask::LEAVE_NOTIFY);
        let window = crate::container::create_widget_child_window(
            widget,
            &parent,
            drag_geometry(widget.allocation()),
            events,
            true,
        )?;
        *toolbar.0.event_window.borrow_mut() = Some(window);
        Ok(())
    }

    fn map<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let first = self.parent.map(widget).await?;
            let window = self
                .toolbar()
                .and_then(|toolbar| toolbar.0.event_window.borrow().clone());
            if let Some(window) = window {
                window.show().await?;
            }
            Ok(first)
        })
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let window = self
                .toolbar()
                .and_then(|toolbar| toolbar.0.event_window.borrow().clone());
            let hidden = match window {
                Some(window) => Some(window.hide().await?),
                None => None,
            };
            Ok(hidden.or(self.parent.unmap(widget).await?))
        })
    }

    fn unrealize<'a>(
        &'a self,
        widget: &'a WidgetState,
    ) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let retired = self
                .toolbar()
                .and_then(|toolbar| toolbar.0.event_window.borrow_mut().take());
            let first = match retired {
                Some(window) => {
                    crate::container::destroy_widget_child_window(widget, &window).await?
                }
                None => None,
            };
            Ok(first.or(self.parent.unrealize(widget).await?))
        })
    }

    fn direction_changed(&self, widget: &WidgetState, previous: WidgetLayoutDirection) {
        self.parent.direction_changed(widget, previous)
    }

    fn get_request_mode(&self, _widget: &WidgetState) -> crate::widget_layout::WidgetRequestMode {
        match self.toolbar().and_then(|toolbar| toolbar.group()) {
            Some(_) => crate::widget_layout::WidgetRequestMode::HeightForWidth,
            None => crate::widget_layout::WidgetRequestMode::ConstantSize,
        }
    }

    fn get_preferred_width(&self, widget: &WidgetState) -> WidgetAxisSize {
        self.measure(widget, WidgetLayoutAxis::Horizontal)
    }

    fn get_preferred_height(&self, widget: &WidgetState) -> WidgetAxisSize {
        self.measure(widget, WidgetLayoutAxis::Vertical)
    }

    fn get_preferred_width_for_height(&self, widget: &WidgetState, height: i32) -> WidgetAxisSize {
        self.measure_for(widget, WidgetLayoutAxis::Horizontal, height)
    }

    fn get_preferred_height_for_width(&self, widget: &WidgetState, width: i32) -> WidgetAxisSize {
        self.measure_for(widget, WidgetLayoutAxis::Vertical, width)
    }

    fn adjust_size_request(
        &self,
        widget: &WidgetState,
        axis: WidgetLayoutAxis,
        request: WidgetAxisSize,
    ) -> Result<WidgetAxisSize, WidgetLayoutError> {
        self.parent.adjust_size_request(widget, axis, request)
    }

    fn adjust_size_allocation(
        &self,
        widget: &WidgetState,
        axis: WidgetLayoutAxis,
        allocation: crate::widget_layout::WidgetAxisAllocation,
    ) -> Result<crate::widget_layout::WidgetAxisAllocation, WidgetLayoutError> {
        self.parent.adjust_size_allocation(widget, axis, allocation)
    }

    fn adjust_baseline_request(
        &self,
        widget: &WidgetState,
        baselines: crate::widget_layout::WidgetBaselines,
    ) -> Result<crate::widget_layout::WidgetBaselines, WidgetLayoutError> {
        self.parent.adjust_baseline_request(widget, baselines)
    }

    fn adjust_baseline_allocation(
        &self,
        widget: &WidgetState,
        baseline: i32,
    ) -> Result<i32, WidgetLayoutError> {
        self.parent.adjust_baseline_allocation(widget, baseline)
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        bounds: GdkRectangle,
        _baseline: i32,
    ) -> Result<(), crate::widget::WidgetClassError> {
        widget.set_allocation(bounds)?;
        let owner = self
            .toolbar()
            .ok_or(crate::widget::WidgetClassError::StaleOperation)?;
        let window = owner.0.event_window.borrow().clone();
        if let Some(window) = window {
            let geometry = drag_geometry(bounds);
            crate::container::wait_window(
                &window,
                window.move_resize(
                    f64::from(geometry.x),
                    f64::from(geometry.y),
                    f64::from(geometry.width),
                    f64::from(geometry.height),
                ),
            )
            .map_err(|error| WidgetClassError::Native(Box::new(error)))?;
        }
        let allocated = match owner.group() {
            Some(group) => group.allocate_items(bounds),
            None => {
                let content = crate::container::CssBoxExtents::of(widget)?.content_box(bounds);
                owner.allocate_layout(content)
            }
        };
        allocated.map_err(|_| crate::widget::WidgetClassError::InvalidRequest)
    }

    fn focus(&self, request: &crate::widget::WidgetFocusRequest) -> Result<bool, WidgetError> {
        match self.toolbar() {
            Some(toolbar) => toolbar.focus_default(request.direction),
            None => Ok(false),
        }
    }

    fn key_press_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        self.toolbar()
            .is_some_and(|toolbar| toolbar.key_action(&event.event))
            || self.parent.key_press_event(event)
    }

    // A secondary-button press emits popup-context-menu at root coordinates, as GTK does.
    fn button_press_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        let context = event.event.get_event_type() == crate::gdk_event::GdkEventType::ButtonPress
            && event.event.get_button() == Some(TOOLBAR_CONTEXT_BUTTON);
        match self.toolbar() {
            Some(toolbar) if context => {
                let point = event.event.get_root_coords();
                let (x, y) = point.map_or((0.0, 0.0), |point| (point.x, point.y));
                toolbar.popup_context_menu(x as i32, y as i32, TOOLBAR_CONTEXT_BUTTON as i32)
            }
            _ => self.parent.button_press_event(event),
        }
    }

    fn move_focus(&self, request: &crate::widget::WidgetFocusRequest) -> Result<(), WidgetError> {
        match self.toolbar() {
            Some(toolbar) => toolbar.move_focus_default(request.direction),
            None => Ok(()),
        }
    }

    fn popup_menu(&self, _widget: &WidgetState) -> Result<bool, WidgetError> {
        Ok(self
            .toolbar()
            .is_some_and(|toolbar| toolbar.popup_context_menu(-1, -1, -1)))
    }
}

// GTK sliding state: the timer restarts with each slide; prev_allocation detects resizes,
// which stop sliding, and content_area is the last allocated CSS content box.
#[derive(Default)]
struct ToolbarSlide {
    sliding: bool,
    started: Option<std::time::Instant>,
    tick: Option<crate::widget::WidgetTickId>,
    prev_allocation: Option<GdkRectangle>,
    content_area: Option<GdkRectangle>,
}

struct ToolbarState {
    items: Vec<ToolAdmission>,
    placeholders: Vec<ToolPlaceholder>,
    style: ToolbarStyle,
    style_set: bool,
    icon_size: IconSize,
    icon_size_set: bool,
    show_arrow: bool,
    relief: ButtonRelief,
    highlight: Option<(ToolItem, i32)>,
}

struct ToolbarInner {
    body: WidgetBox,
    environment: ToolEnvironment,
    state: RefCell<ToolbarState>,
    class: Rc<dyn ToolbarClass>,
    arrow: ToggleButton,
    arrow_image: Image,
    arrow_handlers: Cell<Option<(HandlerId, HandlerId)>>,
    ui_separators: Cell<bool>,
    ui_syncing: Cell<bool>,
    ui_sync_pending: Cell<bool>,
    menu_dirty: Cell<bool>,
    overflow_menu: RefCell<Option<(Menu, HandlerId)>>,
    orientation_changed: Signal<ToolbarPolicyChange<BoxOrientation>>,
    style_changed: Signal<ToolbarPolicyChange<ToolbarStyle>>,
    popup: Signal<ToolbarPopupRequest, bool>,
    focus: Signal<ToolbarPolicyChange<bool>, bool>,
    base_handler: Cell<Option<HandlerId>>,
    font_metrics: Cell<Option<ToolbarFontMetrics>>,
    slide: RefCell<ToolbarSlide>,
    group: RefCell<Weak<ToolItemGroupInner>>,
    event_window: RefCell<Option<GdkWindow>>,
}

impl Drop for ToolbarInner {
    fn drop(&mut self) {
        if let Some(handler) = self.base_handler.take() {
            self.body.widget().disconnect_changed(handler);
        }
        if let Some((press, clicked)) = self.arrow_handlers.take() {
            self.arrow.widget().disconnect_event(press);
            self.arrow.disconnect_clicked(clicked);
        }
        if let Some((menu, handler)) = self.overflow_menu.get_mut().take() {
            menu.shell().disconnect(handler);
        }
        let state = self.state.get_mut();
        for admission in &state.items {
            admission.item.0.state.borrow_mut().toolbar = Weak::new();
        }
        for placeholder in &state.placeholders {
            placeholder.content.item.0.state.borrow_mut().toolbar = Weak::new();
        }
    }
}

/// GTK property names owned by Toolbar; property writes always notify, as GObject does.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToolbarProperty {
    Orientation,
    ToolbarStyle,
    ShowArrow,
    IconSize,
    IconSizeSet,
}

impl ToolbarProperty {
    pub fn name(self) -> &'static str {
        match self {
            Self::Orientation => "orientation",
            Self::ToolbarStyle => "toolbar-style",
            Self::ShowArrow => "show-arrow",
            Self::IconSize => "icon-size",
            Self::IconSizeSet => "icon-size-set",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToolbarPropertyValue {
    Orientation(BoxOrientation),
    Style(ToolbarStyle),
    Boolean(bool),
    IconSize(IconSize),
}

#[derive(Clone)]
pub struct Toolbar(Rc<ToolbarInner>);

impl WidgetObject for Toolbar {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        let items: Vec<_> = self.items().into_iter().map(OwnedWidget::new).collect();
        crate::widget_object::collect_show_all_children(&items)
    }
}

fn arrow_icon(orientation: BoxOrientation) -> &'static str {
    match orientation {
        BoxOrientation::Horizontal => TOOLBAR_ARROW_ICON_HORIZONTAL,
        BoxOrientation::Vertical => TOOLBAR_ARROW_ICON_VERTICAL,
    }
}

fn rect_within(inner: &GdkRectangle, outer: &GdkRectangle) -> bool {
    let end = |start: i32, extent: i32| i64::from(start) + i64::from(extent);
    inner.x >= outer.x
        && end(inner.x, inner.width) <= end(outer.x, outer.width)
        && inner.y >= outer.y
        && end(inner.y, inner.height) <= end(outer.y, outer.height)
}

fn is_separator_proxy(item: &MenuItem) -> bool {
    item.widget().style_class().get_type_name() == SEPARATOR_MENU_ITEM_TYPE
}

impl Toolbar {
    pub fn new(environment: &ToolEnvironment) -> Self {
        Self::with_class(environment, Rc::new(StandardToolbarClass))
    }

    /// The internal overflow arrow is a hidden ToggleButton packed outside the item list; it is
    /// shown only by an allocation that overflows a proxy-bearing item.
    pub fn with_class(environment: &ToolEnvironment, class: Rc<dyn ToolbarClass>) -> Self {
        let arrow = ToggleButton::new("");
        let arrow_image = Image::new();
        let toolbar = Self(Rc::new_cyclic(|weak: &Weak<ToolbarInner>| ToolbarInner {
            body: WidgetBox::with_internal_class_wrapper(BoxOrientation::Horizontal, 0, |parent| {
                Rc::new(ToolbarWidgetClass {
                    owner: weak.clone(),
                    parent,
                })
            }),
            environment: environment.clone(),
            class,
            arrow,
            arrow_image,
            arrow_handlers: Cell::new(None),
            state: RefCell::new(ToolbarState {
                items: Vec::new(),
                placeholders: Vec::new(),
                style: environment.0.default_style.get(),
                style_set: false,
                icon_size: environment.0.default_icon_size.get(),
                icon_size_set: false,
                show_arrow: true,
                relief: ButtonRelief::None,
                highlight: None,
            }),
            ui_separators: Cell::new(false),
            ui_syncing: Cell::new(false),
            ui_sync_pending: Cell::new(false),
            menu_dirty: Cell::new(true),
            overflow_menu: RefCell::new(None),
            orientation_changed: Signal::new(),
            style_changed: Signal::new(),
            popup: Signal::new(),
            focus: Signal::new(),
            base_handler: Cell::new(None),
            font_metrics: Cell::new(environment.0.toolbar_font_metrics.get()),
            slide: RefCell::new(ToolbarSlide::default()),
            group: RefCell::new(Weak::new()),
            event_window: RefCell::new(None),
        }));
        toolbar
            .widget()
            .set_constructed_type("GtkToolbar", "toolbar");
        toolbar.build_arrow().expect("fresh toolbar arrow");
        let weak = Rc::downgrade(&toolbar.0);
        let handler = toolbar
            .widget()
            .connect_changed(move |change| {
                if matches!(change, WidgetChange::Destroyed) {
                    if let Some(inner) = weak.upgrade() {
                        // GObject dispose drops every handler, pending ones included.
                        inner.orientation_changed.disconnect_all();
                        inner.style_changed.disconnect_all();
                        inner.popup.disconnect_all();
                        inner.focus.disconnect_all();
                        let (items, placeholders, highlight) = {
                            let mut state = inner.state.borrow_mut();
                            (
                                std::mem::take(&mut state.items),
                                std::mem::take(&mut state.placeholders),
                                state.highlight.take(),
                            )
                        };
                        for admission in &items {
                            admission.item.0.state.borrow_mut().toolbar = Weak::new();
                        }
                        let tick = inner.slide.borrow_mut().tick.take();
                        if let Some(tick) = tick {
                            inner.body.widget().remove_tick_callback(tick);
                        }
                        drop((items, placeholders, highlight));
                    }
                }
            })
            .expect("fresh toolbar body");
        toolbar.0.base_handler.set(Some(handler));
        toolbar
    }

    fn build_arrow(&self) -> Result<(), ToolError> {
        let arrow = &self.0.arrow;
        let button = arrow.button();
        button.set_focus_on_click(false)?;
        button.set_relief(self.get_relief_style())?;
        let image = &self.0.arrow_image;
        image.set_icon_provider(self.0.environment.0.icon_provider.borrow().clone())?;
        image.set_from_icon_name(Some(arrow_icon(self.orientation())), IconSize::BUTTON)?;
        image.widget().set_visible(true)?;
        drop(button.set_child(Some(&OwnedWidget::new(image.clone())))?);
        self.0
            .body
            .pack_end(OwnedWidget::new(arrow.clone()), false, false, 0)?;
        let weak = Rc::downgrade(&self.0);
        let press = arrow.widget().connect_specific_event(
            crate::widget::WidgetEventKind::ButtonPress,
            move |event| {
                let Some(toolbar) = weak.upgrade().map(Toolbar) else {
                    return false;
                };
                let _ = toolbar.show_overflow_menu();
                let _ = toolbar.0.arrow.set_active(true);
                event.target
            },
        )?;
        let weak = Rc::downgrade(&self.0);
        let clicked = arrow.connect_clicked(move |_| {
            if let Some(toolbar) = weak.upgrade().map(Toolbar) {
                let _ = toolbar.arrow_clicked();
            }
        })?;
        self.0.arrow_handlers.set(Some((press, clicked)));
        Ok(())
    }

    pub fn widget(&self) -> WidgetState {
        self.0.body.widget()
    }

    pub fn arrow_button(&self) -> ToggleButton {
        self.0.arrow.clone()
    }

    // The group whose item shell this toolbar is, if any.
    fn group(&self) -> Option<ToolItemGroup> {
        self.0.group.borrow().upgrade().map(ToolItemGroup)
    }

    pub fn set_font_metrics(&self, metrics: Option<ToolbarFontMetrics>) -> Result<(), ToolError> {
        if self.0.font_metrics.replace(metrics) == metrics {
            return Ok(());
        }
        Ok(self.widget().queue_resize()?)
    }

    // GTK's approximate character width of the toolbar font: service metrics matching its face
    // and size, else measured from the face as Entry does; None without a font or face.
    fn inherited_font_metrics(&self) -> Result<Option<ToolbarFontMetrics>, ToolError> {
        let widget = self.widget();
        let Some(services) = widget.effective_text_render_services()? else {
            return Ok(None);
        };
        let Some(font_map) = widget.effective_font_map()? else {
            return Ok(None);
        };
        widget.ensure_computed_style().map_err(ToolError::Style)?;
        let context = widget.get_style_context().map_err(ToolError::Style)?;
        let description = context
            .get_font_for_render(context.get_state())
            .map_err(ToolError::StyleContext)?;
        let Some(description) = description else {
            return Ok(None);
        };
        let Ok(face) = font_map.resolve(&description) else {
            return Ok(None);
        };
        let scale = f64::from(crate::text_attributes::TEXT_FONT_SCALE);
        let size = f64::from(description.size) / scale;
        let font = face.font();
        let explicit = services
            .width_metrics
            .as_ref()
            .filter(|widths| Arc::ptr_eq(&widths.font, &font) && widths.font_size == size);
        let metrics = match explicit {
            Some(widths) => widths.metrics,
            None => crate::widget::LabelWidthMetrics::from_font(
                font,
                size,
                &services.shaping,
                services.missing_glyphs,
            )
            .map_err(|_| ToolError::MissingFontMetrics)?,
        };
        let width = metrics.approximate_character_width * scale;
        if !width.is_finite() || width < 0.0 || width > f64::from(i32::MAX) {
            return Err(ToolError::InvalidSize);
        }
        ToolbarFontMetrics::new(width.round() as i32).map(Some)
    }

    fn max_homogeneous_pixels(&self) -> Result<i32, ToolError> {
        let metrics = match self.0.font_metrics.get() {
            Some(metrics) => metrics,
            None => self
                .inherited_font_metrics()?
                .ok_or(ToolError::MissingFontMetrics)?,
        };
        i32::try_from(metrics.homogeneous_limit).map_err(|_| ToolError::InvalidSize)
    }

    fn max_child_expand(&self) -> Result<i64, ToolError> {
        let value = self
            .widget()
            .style_get_property(TOOLBAR_MAX_CHILD_EXPAND_PROPERTY)
            .map_err(ToolError::Style)?;
        match value {
            crate::style_values::StyleValue::Number(value)
                if value.is_finite() && value >= 0.0 && value <= f64::from(i32::MAX) =>
            {
                Ok(value as i64)
            }
            _ => Err(ToolError::InvalidSize),
        }
    }

    fn contents(&self) -> Vec<ToolContent> {
        let state = self.0.state.borrow();
        let mut contents = Vec::with_capacity(state.items.len() + state.placeholders.len());
        for index in 0..=state.items.len() {
            let last = index == state.items.len();
            for placeholder in &state.placeholders {
                if placeholder.index == index || (last && placeholder.index > index) {
                    contents.push(ToolContent {
                        item: placeholder.content.item.clone(),
                        placeholder: true,
                        disappearing: placeholder.disappearing.get(),
                        layout: placeholder.content.layout.clone(),
                    });
                }
            }
            if let Some(admission) = state.items.get(index) {
                contents.push(ToolContent {
                    item: admission.item.clone(),
                    placeholder: false,
                    disappearing: false,
                    layout: admission.layout.clone(),
                });
            }
        }
        contents
    }

    fn content_visible(&self, item: &ToolItem) -> bool {
        item.widget().is_visible()
            && match self.orientation() {
                BoxOrientation::Horizontal => item.get_visible_horizontal(),
                BoxOrientation::Vertical => item.get_visible_vertical(),
            }
    }

    // GTK homogeneity: homogeneous non-separator items at most thirteen characters wide, except
    // important items of a horizontal both-horizontal toolbar.
    fn layout_requests(&self) -> Result<ToolbarRequests, ToolError> {
        let horizontal = self.orientation() == BoxOrientation::Horizontal;
        let style = self.get_style();
        let mut limit = None;
        let mut requests = ToolbarRequests {
            entries: Vec::new(),
            button_max: [0; 2],
            child_max: [0; 2],
            arrow: None,
        };
        for content in self.contents() {
            let item = &content.item;
            let visible = self.content_visible(item);
            let requisition = if visible && !content.disappearing {
                item.widget().get_requisition()?
            } else {
                crate::widget_layout::Requisition::default()
            };
            let eligible = visible
                && item.get_homogeneous()
                && item.kind() != ToolItemKind::Separator
                && !(item.get_is_important()
                    && style == ToolbarStyle::BothHorizontal
                    && horizontal);
            let homogeneous = eligible && {
                let limit = match limit {
                    Some(limit) => limit,
                    None => *limit.insert(self.max_homogeneous_pixels()?),
                };
                requisition.width <= limit
            };
            if visible {
                let sizes = [requisition.width, requisition.height];
                for axis in 0..sizes.len() {
                    requests.child_max[axis] = requests.child_max[axis].max(sizes[axis]);
                    if homogeneous {
                        requests.button_max[axis] = requests.button_max[axis].max(sizes[axis]);
                    }
                }
            }
            requests.entries.push(ToolRequest {
                content,
                visible,
                requisition,
                homogeneous,
            });
        }
        if self.get_show_arrow() {
            let arrow = self.0.arrow.widget().get_requisition()?;
            requests.child_max[0] = requests.child_max[0].max(arrow.width);
            requests.child_max[1] = requests.child_max[1].max(arrow.height);
            requests.arrow = Some(arrow);
        }
        Ok(requests)
    }

    /// GTK toolbar request: the main axis needs every visible item, or with the overflow arrow
    /// only the smaller of the arrow and all items; the cross axis takes the largest child.
    pub fn measure_axis(&self, axis: WidgetLayoutAxis) -> Result<WidgetAxisSize, ToolError> {
        let requests = self.layout_requests()?;
        let horizontal = self.orientation() == BoxOrientation::Horizontal;
        let main = matches!(
            (axis, horizontal),
            (WidgetLayoutAxis::Horizontal, true) | (WidgetLayoutAxis::Vertical, false)
        );
        let size = if main {
            let pack_front: i64 = requests
                .entries
                .iter()
                .filter(|entry| entry.visible)
                .map(|entry| requests.item_size(entry, horizontal))
                .sum();
            match requests.arrow {
                Some(arrow) => {
                    let arrow = if horizontal {
                        arrow.width
                    } else {
                        arrow.height
                    };
                    pack_front.min(i64::from(arrow))
                }
                None => pack_front,
            }
        } else {
            i64::from(requests.child_max[usize::from(horizontal)])
        };
        let size = i32::try_from(size).map_err(|_| ToolError::InvalidSize)?;
        Ok(WidgetAxisSize {
            minimum: size,
            natural: size,
        })
    }

    /// GTK toolbar allocation: items that do not fit overflow behind the arrow and expanding items
    /// share leftover space only without overflow; vertical and RTL toolbars map the main axis.
    pub fn allocate_layout(&self, bounds: GdkRectangle) -> Result<(), ToolError> {
        if bounds.width < 0 || bounds.height < 0 {
            return Err(ToolError::InvalidSize);
        }
        let size_changed = {
            let mut slide = self.0.slide.borrow_mut();
            slide.content_area = Some(bounds);
            slide.prev_allocation.replace(bounds) != Some(bounds)
        };
        if size_changed {
            self.stop_sliding(false)?;
        }
        let requests = self.layout_requests()?;
        let horizontal = self.orientation() == BoxOrientation::Horizontal;
        let (available, short) = if horizontal {
            (i64::from(bounds.width), i64::from(bounds.height))
        } else {
            (i64::from(bounds.height), i64::from(bounds.width))
        };
        let arrow_size = requests.arrow.map_or(0, |arrow| {
            i64::from(if horizontal {
                arrow.width
            } else {
                arrow.height
            })
        });
        let mut needed = 0;
        let mut need_arrow = false;
        for entry in requests.entries.iter().filter(|entry| entry.visible) {
            needed += requests.item_size(entry, horizontal);
            if needed > available
                && !need_arrow
                && requests.arrow.is_some()
                && !entry.content.placeholder
                && self.has_proxy_menu_item(&entry.content.item)?
                && entry.content.item.kind() != ToolItemKind::Separator
            {
                need_arrow = true;
            }
        }
        let mut size = if need_arrow {
            available - arrow_size
        } else {
            available
        };
        let mut overflowing = false;
        let mut slots = Vec::with_capacity(requests.entries.len());
        for entry in &requests.entries {
            if !entry.visible {
                slots.push((ToolbarItemPlacement::Hidden, 0));
                continue;
            }
            let item_size = requests.item_size(entry, horizontal);
            if item_size <= size && !overflowing {
                size -= item_size;
                slots.push((ToolbarItemPlacement::Normal, item_size));
            } else {
                overflowing = true;
                slots.push((ToolbarItemPlacement::Overflown, item_size));
            }
        }
        // GTK slides the remaining items when one leaves normal placement without a resize.
        let leaving = requests
            .entries
            .iter()
            .zip(&slots)
            .any(|(entry, (placement, _))| {
                entry.content.layout.placement.get() == ToolbarItemPlacement::Normal
                    && *placement != ToolbarItemPlacement::Normal
            });
        if leaving && !size_changed {
            self.begin_sliding()?;
        }
        if !overflowing {
            let max_expand = self.max_child_expand()?;
            let expanding = |entry: &ToolRequest, placement| {
                placement == ToolbarItemPlacement::Normal && entry.content.item.get_expand()
            };
            let mut remaining = requests
                .entries
                .iter()
                .zip(&slots)
                .filter(|(entry, (placement, _))| expanding(entry, *placement))
                .count() as i64;
            for (entry, slot) in requests.entries.iter().zip(&mut slots) {
                if expanding(entry, slot.0) {
                    let mut extra = size / remaining + i64::from(size % remaining != 0);
                    extra = extra.min(max_expand);
                    slot.1 += extra;
                    size -= extra;
                    remaining -= 1;
                }
            }
        }
        let place = |position: i64, extent: i64, cross: i64| -> Result<GdkRectangle, ToolError> {
            let main_start =
                if horizontal && self.widget().direction() == WidgetLayoutDirection::RightToLeft {
                    available - extent - position
                } else {
                    position
                };
            let narrow = |value: i64| i32::try_from(value).map_err(|_| ToolError::InvalidSize);
            Ok(if horizontal {
                GdkRectangle {
                    x: narrow(i64::from(bounds.x) + main_start)?,
                    y: bounds.y,
                    width: narrow(extent)?,
                    height: narrow(cross)?,
                }
            } else {
                GdkRectangle {
                    x: bounds.x,
                    y: narrow(i64::from(bounds.y) + main_start)?,
                    width: narrow(cross)?,
                    height: narrow(extent)?,
                }
            })
        };
        let mut position = 0;
        let mut rectangles = Vec::with_capacity(slots.len());
        for (placement, extent) in &slots {
            if *placement == ToolbarItemPlacement::Hidden {
                rectangles.push(None);
                continue;
            }
            rectangles.push(Some(place(position, *extent, short)?));
            position += extent;
        }
        let arrow_rectangle = if need_arrow {
            Some(place(available - arrow_size, arrow_size, short.max(1))?)
        } else {
            None
        };
        let item_area = place(
            0,
            available - if need_arrow { arrow_size } else { 0 },
            short,
        )?;
        // Overflown items keep an allocation outside the item area but are not child-visible;
        // while sliding each item moves from its start toward its goal rectangle.
        let sliding = self.is_sliding();
        for ((entry, (placement, _)), goal) in requests.entries.iter().zip(&slots).zip(rectangles) {
            let layout = &entry.content.layout;
            layout.allocation.set(None);
            if sliding {
                layout.goal.set(goal.unwrap_or_default());
            }
            let widget = entry.content.item.widget();
            let rectangle = match goal {
                Some(goal) if sliding => {
                    Some(self.intermediate_allocation(layout.start.get(), goal))
                }
                other => other,
            };
            layout.placement.set(*placement);
            match rectangle {
                Some(rectangle) if rectangle.width > 0 && rectangle.height > 0 => {
                    widget.set_child_visible(rect_within(&rectangle, &item_area))?;
                    widget.size_allocate(rectangle)?;
                    if *placement == ToolbarItemPlacement::Normal {
                        layout.allocation.set(goal);
                    }
                }
                _ => widget.set_child_visible(false)?,
            }
        }
        if self.overflow_menu().is_some() && self.0.menu_dirty.get() {
            self.rebuild_overflow_menu()?;
        }
        let arrow = self.0.arrow.widget();
        match arrow_rectangle {
            Some(rectangle) => {
                arrow.size_allocate(rectangle)?;
                if !arrow.is_visible() {
                    arrow.set_visible(true)?;
                }
            }
            None => {
                if arrow.is_visible() {
                    arrow.set_visible(false)?;
                }
                if let Some(menu) = self.overflow_menu() {
                    if menu.widget().is_visible() {
                        menu.shell().deactivate()?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Placement committed for an item by the last allocation.
    pub fn item_placement(&self, item: &ToolItem) -> Option<ToolbarItemPlacement> {
        self.0
            .state
            .borrow()
            .items
            .iter()
            .find(|admission| admission.item.same_item(item))
            .map(|admission| admission.layout.placement.get())
    }

    pub fn capture_layout(&self) -> Result<crate::widget_box::WidgetBoxLayoutCapture, ToolError> {
        Ok(self.0.body.capture_layout()?)
    }

    pub fn orientation(&self) -> BoxOrientation {
        self.0.body.orientation()
    }

    pub fn get_style(&self) -> ToolbarStyle {
        self.0.state.borrow().style
    }

    pub fn get_icon_size(&self) -> IconSize {
        self.0.state.borrow().icon_size
    }

    pub fn icon_size_set(&self) -> bool {
        self.0.state.borrow().icon_size_set
    }

    pub fn get_show_arrow(&self) -> bool {
        self.0.state.borrow().show_arrow
    }

    pub fn get_relief_style(&self) -> ButtonRelief {
        self.0.state.borrow().relief
    }

    pub fn set_button_relief(&self, relief: ButtonRelief) -> Result<(), ToolError> {
        if self.get_relief_style() == relief.effective() {
            return Ok(());
        }
        self.0.state.borrow_mut().relief = relief.effective();
        self.0.arrow.button().set_relief(relief.effective())?;
        self.reconfigure()
    }

    /// Mark the overflow menu stale and drop cached proxy availability.
    pub fn rebuild_menu_default(&self) -> Result<(), ToolError> {
        self.0.menu_dirty.set(true);
        for content in &self.0.state.borrow().items {
            content.has_menu.set(None);
        }
        Ok(self.widget().queue_resize()?)
    }

    pub fn has_proxy_menu_item(&self, item: &ToolItem) -> Result<bool, ToolError> {
        let cached = {
            let state = self.0.state.borrow();
            let content = state
                .items
                .iter()
                .find(|content| content.item.same_item(item))
                .ok_or(ToolError::MissingItem)?;
            content.has_menu.get()
        };
        if let Some(cached) = cached {
            return Ok(cached);
        }
        let available = !item.widget().is_destroyed() && item.retrieve_proxy_menu_item()?.is_some();
        if let Some(content) = self
            .0
            .state
            .borrow()
            .items
            .iter()
            .find(|content| content.item.same_item(item))
        {
            content.has_menu.set(Some(available));
        }
        Ok(available)
    }

    pub fn overflow_menu(&self) -> Option<Menu> {
        self.0
            .overflow_menu
            .borrow()
            .as_ref()
            .map(|(menu, _)| menu.clone())
    }

    // The overflow menu is attached to the toolbar; its deactivation releases the arrow.
    fn ensure_overflow_menu(&self) -> Result<Menu, ToolError> {
        if let Some(menu) = self.overflow_menu() {
            return Ok(menu);
        }
        let menu = Menu::new(self.0.environment.menus())?;
        let weak = Rc::downgrade(&self.0);
        let source = menu.id();
        let detacher: crate::menu::MenuDetacher = Rc::new(move |detach| {
            if let Some(inner) = weak.upgrade() {
                if detach.menu == source {
                    let retired = inner.overflow_menu.borrow_mut().take();
                    if let Some((menu, handler)) = retired {
                        menu.shell().disconnect(handler);
                    }
                }
            }
        });
        menu.attach_to_widget(&self.widget(), Some(detacher))?;
        let weak = Rc::downgrade(&self.0);
        let handler = menu.shell().connect_deactivate(move |_| {
            if let Some(inner) = weak.upgrade() {
                let _ = inner.arrow.set_active(false);
            }
        });
        *self.0.overflow_menu.borrow_mut() = Some((menu.clone(), handler));
        Ok(menu)
    }

    /// Refill the owned overflow menu with proxies of overflown items in toolbar order, then
    /// trim leading and trailing separator proxies, as GTK's rebuild_menu does.
    pub fn rebuild_overflow_menu(&self) -> Result<Menu, ToolError> {
        let menu = self.ensure_overflow_menu()?;
        let shell = menu.shell();
        for old in shell.items() {
            shell.remove(&old)?;
        }
        for content in self.contents() {
            if content.placeholder
                || content.layout.placement.get() != ToolbarItemPlacement::Overflown
                || content.item.widget().is_destroyed()
            {
                continue;
            }
            if let Some(proxy) = content.item.retrieve_proxy_menu_item()? {
                shell.append(&proxy)?;
            }
        }
        while let Some(first) = shell
            .items()
            .first()
            .filter(|item| is_separator_proxy(item))
        {
            shell.remove(first)?;
        }
        while let Some(last) = shell.items().last().filter(|item| is_separator_proxy(item)) {
            shell.remove(last)?;
        }
        self.0.menu_dirty.set(false);
        Ok(menu)
    }

    pub fn needs_menu_rebuild(&self) -> bool {
        self.0.menu_dirty.get()
    }

    /// Rebuild, show and pop up the overflow menu under the arrow through the menu's native
    /// popup binding.
    pub fn show_overflow_menu(&self) -> Result<(), ToolError> {
        let menu = self.rebuild_overflow_menu()?;
        menu.widget().show_all()?;
        let (anchor, menu_anchor) = match self.orientation() {
            BoxOrientation::Horizontal => (GdkGravity::SouthWest, GdkGravity::NorthWest),
            BoxOrientation::Vertical => (GdkGravity::NorthEast, GdkGravity::NorthWest),
        };
        menu.popup_at_widget(self.0.arrow.widget(), anchor, menu_anchor)?;
        Ok(())
    }

    // Keyboard activation of the arrow pops up the menu and selects its first item.
    fn arrow_clicked(&self) -> Result<(), ToolError> {
        let visible = self
            .overflow_menu()
            .is_some_and(|menu| menu.widget().is_visible());
        if self.0.arrow.is_active() && !visible {
            self.show_overflow_menu()?;
            if let Some(menu) = self.overflow_menu() {
                menu.shell().select_first(false)?;
            }
        }
        Ok(())
    }

    pub fn get_n_items(&self) -> usize {
        self.0.state.borrow().items.len()
    }

    pub fn get_nth_item(&self, index: usize) -> Option<ToolItem> {
        self.0
            .state
            .borrow()
            .items
            .get(index)
            .map(|entry| entry.item.clone())
    }

    pub fn get_item_index(&self, item: &ToolItem) -> Option<usize> {
        self.0
            .state
            .borrow()
            .items
            .iter()
            .position(|entry| entry.item.same_item(item))
    }

    pub fn items(&self) -> Vec<ToolItem> {
        self.0
            .state
            .borrow()
            .items
            .iter()
            .map(|entry| entry.item.clone())
            .collect()
    }

    pub(crate) fn enable_ui_separators(&self) {
        self.0.ui_separators.set(true);
    }

    // UI-manager separators follow content visibility; a nested change during a pass reruns it.
    pub(crate) fn synchronize_ui_content(&self) -> Result<(), ToolError> {
        if !self.0.ui_separators.get() || self.widget().is_destroyed() {
            return Ok(());
        }
        self.0.ui_sync_pending.set(true);
        if self.0.ui_syncing.replace(true) {
            return Ok(());
        }
        let mut result = Ok(());
        for _ in 0..crate::menu::MAX_UI_SEPARATOR_PASSES {
            self.0.ui_sync_pending.set(false);
            let children: Vec<_> = self
                .items()
                .iter()
                .map(|item| crate::menu::UiSeparatorChild {
                    widget: item.widget(),
                    mode: (item.kind() == ToolItemKind::Separator)
                        .then(|| item.0.ui_separator_mode.get()),
                    content: true,
                })
                .collect();
            result = crate::menu::synchronize_ui_separators(&children, || {
                !self.0.ui_sync_pending.get() && !self.widget().is_destroyed()
            })
            .map_err(ToolError::Menu);
            if !self.0.ui_sync_pending.get() || self.widget().is_destroyed() {
                break;
            }
        }
        self.0.ui_syncing.set(false);
        result
    }

    // Box children also hold the arrow, so physical order is set relative to a sibling item.
    fn place_content(
        &self,
        id: WidgetBoxChildId,
        before: Option<WidgetBoxChildId>,
    ) -> Result<(), ToolError> {
        let Some(before) = before else {
            return Ok(());
        };
        let position = self
            .0
            .body
            .snapshot()
            .children
            .iter()
            .position(|child| child.id == before)
            .ok_or(ToolError::MissingItem)?;
        let position = i32::try_from(position).map_err(|_| ToolError::InvalidSize)?;
        Ok(self.0.body.reorder_child(id, position)?)
    }

    // The box child that currently occupies a physical content position.
    fn content_id_at(&self, physical: usize) -> Option<WidgetBoxChildId> {
        let ids: Vec<_> = {
            let state = self.0.state.borrow();
            let admissions = state.items.iter().chain(
                state
                    .placeholders
                    .iter()
                    .map(|placeholder| &placeholder.content),
            );
            admissions
                .map(|admission| (admission.item.clone(), admission.id))
                .collect()
        };
        let contents = self.contents();
        let item = &contents.get(physical)?.item;
        ids.iter()
            .find(|(candidate, _)| candidate.same_item(item))
            .map(|(_, id)| *id)
    }

    // GTK logical_to_physical: placeholders at or before the logical slot precede it.
    fn physical_index(&self, logical: usize) -> usize {
        let state = self.0.state.borrow();
        let before = state
            .placeholders
            .iter()
            .filter(|placeholder| placeholder.index <= logical)
            .count();
        logical + before
    }

    pub fn insert(&self, item: &ToolItem, position: i32) -> Result<(), ToolError> {
        if item.toolbar().is_some() || item.widget().has_container_parent() {
            return Err(ToolError::AlreadyParented);
        }
        let id = self
            .0
            .body
            .pack_start(OwnedWidget::new(item.clone()), false, true, 0)?;
        let count = self.get_n_items();
        let index = usize::try_from(position).map_or(count, |position| position.min(count));
        let before = self.content_id_at(self.physical_index(index));
        if let Err(error) = self.place_content(id, before) {
            let _ = self.0.body.remove(id);
            return Err(error);
        }
        item.0.state.borrow_mut().toolbar = Rc::downgrade(&self.0);
        {
            let mut state = self.0.state.borrow_mut();
            state.items.insert(index, ToolAdmission::new(item, id));
            for placeholder in &mut state.placeholders {
                if placeholder.index > index {
                    placeholder.index += 1;
                }
            }
        }
        item.toolbar_reconfigured()?;
        // GTK toolbar_content_new_tool_item stops sliding for real items.
        self.stop_sliding(true)?;
        self.synchronize_ui_content()
    }

    /// Move an item to a logical position, clamping past-the-end positions to the last slot.
    pub fn reorder_item(&self, item: &ToolItem, position: usize) -> Result<(), ToolError> {
        let current = self.get_item_index(item).ok_or(ToolError::MissingItem)?;
        let last = self.get_n_items() - 1;
        let position = position.min(last);
        if current == position {
            return Ok(());
        }
        let admission = self.0.state.borrow_mut().items.remove(current);
        let id = admission.id;
        let before = {
            let state = self.0.state.borrow();
            state.items.get(position).map(|entry| entry.id)
        };
        self.0.state.borrow_mut().items.insert(position, admission);
        match before {
            Some(before) => self.place_content(id, Some(before)),
            None => {
                let end = self.0.body.snapshot().children.len().saturating_sub(1);
                let end = i32::try_from(end).map_err(|_| ToolError::InvalidSize)?;
                Ok(self.0.body.reorder_child(id, end)?)
            }
        }?;
        Ok(self.widget().queue_resize()?)
    }

    pub fn remove(&self, item: &ToolItem) -> Result<ToolItem, ToolError> {
        let index = self.get_item_index(item).ok_or(ToolError::MissingItem)?;
        let admission = {
            let mut state = self.0.state.borrow_mut();
            let admission = state.items.remove(index);
            for placeholder in &mut state.placeholders {
                if placeholder.index > index {
                    placeholder.index -= 1;
                }
            }
            admission
        };
        admission.item.0.state.borrow_mut().toolbar = Weak::new();
        self.0.body.remove(admission.id)?;
        // GtkToolItem reconfigures only when it gains a parent (parent_set), not on removal.
        self.synchronize_ui_content()?;
        Ok(admission.item)
    }

    fn retire_destroyed(&self, item: &ToolItem) {
        let retired = {
            let mut state = self.0.state.borrow_mut();
            let index = state
                .items
                .iter()
                .position(|entry| entry.item.same_item(item));
            if let Some(index) = index {
                for placeholder in &mut state.placeholders {
                    if placeholder.index > index {
                        placeholder.index -= 1;
                    }
                }
            }
            index.map(|index| state.items.remove(index))
        };
        if let Some(admission) = retired {
            admission.item.0.state.borrow_mut().toolbar = Weak::new();
            let _ = self.0.body.remove(admission.id);
        }
        let _ = self.synchronize_ui_content();
    }

    fn reconfigure(&self) -> Result<(), ToolError> {
        for item in self.items() {
            if self.get_item_index(&item).is_some() && !item.widget().is_destroyed() {
                item.toolbar_reconfigured()?;
            }
        }
        let placeholders: Vec<_> = self
            .0
            .state
            .borrow()
            .placeholders
            .iter()
            .map(|placeholder| placeholder.content.item.clone())
            .collect();
        for placeholder in placeholders {
            placeholder.toolbar_reconfigured()?;
        }
        Ok(())
    }

    /// gtk_orientable_set_orientation: orientation-changed runs (class handler first), then
    /// GObject delivers the orientation notify.
    pub fn set_orientation(&self, orientation: BoxOrientation) -> Result<(), ToolError> {
        self.widget().ensure_live()?;
        let freeze = self.widget().freeze_notify();
        let result = self.0.class.orientation_changed(self, orientation);
        if result.is_ok() {
            self.0.orientation_changed.emit(&ToolbarPolicyChange {
                toolbar: self.clone(),
                value: orientation,
            });
        }
        freeze.finish();
        result
    }

    pub fn orientation_default(&self, orientation: BoxOrientation) -> Result<(), ToolError> {
        if self.orientation() == orientation {
            return Ok(());
        }
        self.0.body.set_orientation(orientation)?;
        self.0
            .arrow_image
            .set_from_icon_name(Some(arrow_icon(orientation)), IconSize::BUTTON)?;
        self.reconfigure()?;
        Ok(self.widget().queue_resize()?)
    }

    pub fn set_style(&self, style: ToolbarStyle) -> Result<(), ToolError> {
        self.widget().ensure_live()?;
        self.0.state.borrow_mut().style_set = true;
        self.emit_style_changed(style)
    }

    fn emit_style_changed(&self, style: ToolbarStyle) -> Result<(), ToolError> {
        self.0.class.style_changed(self, style)?;
        self.0.style_changed.emit(&ToolbarPolicyChange {
            toolbar: self.clone(),
            value: style,
        });
        Ok(())
    }

    /// Default style-changed handler: a changed style reconfigures items, queues a resize and
    /// notifies toolbar-style.
    pub fn style_default(&self, style: ToolbarStyle) -> Result<(), ToolError> {
        if self.get_style() == style {
            return Ok(());
        }
        self.0.state.borrow_mut().style = style;
        let reconfigured = self.reconfigure();
        let resized = self.widget().queue_resize();
        self.widget()
            .notify_property(ToolbarProperty::ToolbarStyle.name());
        reconfigured?;
        Ok(resized?)
    }

    pub fn unset_style(&self) -> Result<(), ToolError> {
        self.widget().ensure_live()?;
        if !self.0.state.borrow().style_set {
            return Ok(());
        }
        let style = self.0.environment.0.default_style.get();
        if style != self.get_style() {
            self.emit_style_changed(style)?;
        }
        self.0.state.borrow_mut().style_set = false;
        Ok(())
    }

    /// GTK notifies icon-size-set when the flag is first raised, then icon-size, reconfigures
    /// and queues a resize only for a changed size.
    pub fn set_icon_size(&self, size: IconSize) -> Result<(), ToolError> {
        self.widget().ensure_live()?;
        if size == IconSize::INVALID {
            return Err(ToolError::InvalidSize);
        }
        if !std::mem::replace(&mut self.0.state.borrow_mut().icon_size_set, true) {
            self.widget()
                .notify_property(ToolbarProperty::IconSizeSet.name());
        }
        if self.get_icon_size() == size {
            return Ok(());
        }
        self.0.state.borrow_mut().icon_size = size;
        self.widget()
            .notify_property(ToolbarProperty::IconSize.name());
        self.reconfigure()?;
        Ok(self.widget().queue_resize()?)
    }

    /// Restore the default size; as in GTK a changed size notifies icon-size twice.
    pub fn unset_icon_size(&self) -> Result<(), ToolError> {
        self.widget().ensure_live()?;
        if !self.icon_size_set() {
            return Ok(());
        }
        let size = self.0.environment.0.default_icon_size.get();
        if size != self.get_icon_size() {
            self.set_icon_size(size)?;
            self.widget()
                .notify_property(ToolbarProperty::IconSize.name());
        }
        self.0.state.borrow_mut().icon_size_set = false;
        self.widget()
            .notify_property(ToolbarProperty::IconSizeSet.name());
        Ok(())
    }

    pub fn set_show_arrow(&self, show: bool) -> Result<(), ToolError> {
        self.widget().ensure_live()?;
        if std::mem::replace(&mut self.0.state.borrow_mut().show_arrow, show) == show {
            return Ok(());
        }
        let hidden = if show {
            Ok(())
        } else {
            self.0.arrow.widget().set_visible(false)
        };
        let resized = self.widget().queue_resize();
        self.widget()
            .notify_property(ToolbarProperty::ShowArrow.name());
        hidden?;
        Ok(resized?)
    }

    pub fn property(&self, property: ToolbarProperty) -> ToolbarPropertyValue {
        match property {
            ToolbarProperty::Orientation => ToolbarPropertyValue::Orientation(self.orientation()),
            ToolbarProperty::ToolbarStyle => ToolbarPropertyValue::Style(self.get_style()),
            ToolbarProperty::ShowArrow => ToolbarPropertyValue::Boolean(self.get_show_arrow()),
            ToolbarProperty::IconSize => ToolbarPropertyValue::IconSize(self.get_icon_size()),
            ToolbarProperty::IconSizeSet => ToolbarPropertyValue::Boolean(self.icon_size_set()),
        }
    }

    /// GObject property write: notifications are frozen and the property always notifies.
    pub fn set_property(
        &self,
        property: ToolbarProperty,
        value: ToolbarPropertyValue,
    ) -> Result<(), ToolError> {
        use ToolbarPropertyValue as V;
        let _freeze = self.widget().freeze_notify();
        match (property, value) {
            (ToolbarProperty::Orientation, V::Orientation(value)) => self.set_orientation(value),
            (ToolbarProperty::ToolbarStyle, V::Style(value)) => self.set_style(value),
            (ToolbarProperty::ShowArrow, V::Boolean(value)) => self.set_show_arrow(value),
            (ToolbarProperty::IconSize, V::IconSize(value)) => self.set_icon_size(value),
            (ToolbarProperty::IconSizeSet, V::Boolean(true)) => {
                self.0.state.borrow_mut().icon_size_set = true;
                Ok(())
            }
            (ToolbarProperty::IconSizeSet, V::Boolean(false)) => self.unset_icon_size(),
            _ => return Err(ToolError::WrongPropertyValue),
        }?;
        self.widget().notify_property(property.name());
        Ok(())
    }

    /// GTK drop highlight: a placeholder sized like the (unpacked) item slides open before the
    /// logical index; None marks every placeholder disappearing and slides them closed.
    pub fn set_drop_highlight_item(
        &self,
        item: Option<&ToolItem>,
        index: i32,
    ) -> Result<(), ToolError> {
        let Some(item) = item else {
            let highlight = self.0.state.borrow_mut().highlight.take();
            if let Some((item, _)) = &highlight {
                item.0.state.borrow_mut().toolbar = Weak::new();
            }
            for placeholder in &self.0.state.borrow().placeholders {
                placeholder.disappearing.set(true);
            }
            return self.begin_sliding();
        };
        let current = self.drop_highlight().map(|(item, _)| item);
        if !current
            .as_ref()
            .is_some_and(|current| current.same_item(item))
        {
            if item.toolbar().is_some() || item.widget().has_container_parent() {
                return Err(ToolError::AlreadyParented);
            }
            if let Some(previous) = &current {
                previous.0.state.borrow_mut().toolbar = Weak::new();
            }
            item.0.state.borrow_mut().toolbar = Rc::downgrade(&self.0);
            item.toolbar_reconfigured()?;
        }
        let count = self.get_n_items();
        let index = usize::try_from(index)
            .ok()
            .filter(|index| *index <= count)
            .unwrap_or(count);
        self.0.state.borrow_mut().highlight = Some((item.clone(), index as i32));
        let existing = self
            .0
            .state
            .borrow()
            .placeholders
            .iter()
            .rposition(|placeholder| placeholder.index == index);
        let position = match existing {
            Some(position) => position,
            None => self.add_placeholder(index)?,
        };
        let (placeholder, was_disappearing) = {
            let state = self.0.state.borrow();
            let entry = &state.placeholders[position];
            (entry.content.item.clone(), entry.disappearing.get())
        };
        let requisition = item.widget().get_requisition()?;
        placeholder.set_expand(item.get_expand())?;
        let old = placeholder.widget().get_requisition()?;
        let horizontal = self.orientation() == BoxOrientation::Horizontal;
        let restart = was_disappearing
            || if horizontal {
                requisition.width != old.width
            } else {
                requisition.height != old.height
            };
        for (other, entry) in self.0.state.borrow().placeholders.iter().enumerate() {
            entry.disappearing.set(other != position);
        }
        if horizontal {
            placeholder
                .widget()
                .set_size_request(requisition.width, -1)?;
        } else {
            placeholder
                .widget()
                .set_size_request(-1, requisition.height)?;
        }
        if restart {
            self.begin_sliding()
        } else {
            Ok(self.widget().queue_resize()?)
        }
    }

    // New placeholders follow existing ones at the same logical slot, as GTK creates them at
    // the physical position after those placeholders.
    fn add_placeholder(&self, index: usize) -> Result<usize, ToolError> {
        let separator = SeparatorToolItem::new(&self.0.environment)?;
        let item = separator.item().clone();
        item.widget().set_visible(true)?;
        let before = self.content_id_at(self.physical_index(index));
        let id = self
            .0
            .body
            .pack_start(OwnedWidget::new(item.clone()), false, true, 0)?;
        item.0.state.borrow_mut().toolbar = Rc::downgrade(&self.0);
        match before {
            Some(before) => self.place_content(id, Some(before))?,
            None => {
                let end = self.0.body.snapshot().children.len().saturating_sub(1);
                let end = i32::try_from(end).map_err(|_| ToolError::InvalidSize)?;
                self.0.body.reorder_child(id, end)?;
            }
        }
        let position = {
            let mut state = self.0.state.borrow_mut();
            state.placeholders.push(ToolPlaceholder {
                content: ToolAdmission::new(&item, id),
                index,
                disappearing: Cell::new(false),
            });
            state.placeholders.len() - 1
        };
        item.toolbar_reconfigured()?;
        Ok(position)
    }

    /// Whether a drop-highlight slide is running.
    pub fn is_sliding(&self) -> bool {
        self.0.slide.borrow().sliding
    }

    // GTK begin_sliding: every content records its current rectangle as the slide start, or a
    // zero-length rectangle at the running cursor when it was not normally placed.
    fn begin_sliding(&self) -> Result<(), ToolError> {
        let widget = self.widget();
        let area = self
            .0
            .slide
            .borrow()
            .content_area
            .unwrap_or_else(|| widget.allocation());
        let horizontal = self.orientation() == BoxOrientation::Horizontal;
        let rtl = horizontal && widget.direction() == WidgetLayoutDirection::RightToLeft;
        let (mut x, mut y) = if rtl {
            (area.x.saturating_add(area.width), area.y)
        } else {
            (area.x, area.y)
        };
        for content in self.contents() {
            let state = content.layout.placement.get();
            let current = content.item.widget().allocation();
            let start = if (state == ToolbarItemPlacement::Normal && rect_within(&current, &area))
                || state == ToolbarItemPlacement::Overflown
            {
                current
            } else if horizontal {
                GdkRectangle {
                    x,
                    y,
                    width: 0,
                    height: area.height,
                }
            } else {
                GdkRectangle {
                    x,
                    y,
                    width: area.width,
                    height: 0,
                }
            };
            if !horizontal {
                y = start.y.saturating_add(start.height);
            } else if rtl {
                x = start.x;
            } else {
                x = start.x.saturating_add(start.width);
            }
            content.layout.start.set(start);
        }
        let needs_tick = {
            let mut slide = self.0.slide.borrow_mut();
            slide.sliding = true;
            slide.started = Some(std::time::Instant::now());
            slide.tick.is_none()
        };
        if needs_tick {
            let weak = Rc::downgrade(&self.0);
            let tick = widget.add_tick_callback(move |_| {
                weak.upgrade()
                    .is_some_and(|inner| Toolbar(inner).slide_tick())
            })?;
            self.0.slide.borrow_mut().tick = Some(tick);
        }
        Ok(widget.queue_resize_no_redraw()?)
    }

    // GTK slide_idle_handler: continue while an item is unallocated, off its goal, or a
    // disappearing placeholder is still child-visible; otherwise end sliding.
    fn slide_tick(&self) -> bool {
        let pending = self.contents().iter().any(|content| {
            let state = content.layout.placement.get();
            let goal = content.layout.goal.get();
            let widget = content.item.widget();
            let visible = widget.is_child_visible();
            state == ToolbarItemPlacement::Unallocated
                || (matches!(
                    state,
                    ToolbarItemPlacement::Normal | ToolbarItemPlacement::Overflown
                ) && ((goal.width != 0 && goal.height != 0) || visible)
                    && goal != widget.allocation())
                || (content.disappearing && visible)
        });
        let _ = self.widget().queue_resize_no_redraw();
        if !pending {
            let mut slide = self.0.slide.borrow_mut();
            slide.sliding = false;
            slide.tick = None;
        }
        pending
    }

    // GTK stop_sliding: end the slide and free disappearing placeholders. Allocation passes
    // queue no resize because they lay out the remaining contents themselves.
    fn stop_sliding(&self, queue: bool) -> Result<(), ToolError> {
        let tick = {
            let mut slide = self.0.slide.borrow_mut();
            if !slide.sliding {
                return Ok(());
            }
            slide.sliding = false;
            slide.tick.take()
        };
        if let Some(tick) = tick {
            self.widget().remove_tick_callback(tick);
        }
        let retired: Vec<_> = {
            let mut state = self.0.state.borrow_mut();
            let (gone, kept) = std::mem::take(&mut state.placeholders)
                .into_iter()
                .partition(|placeholder| placeholder.disappearing.get());
            state.placeholders = kept;
            gone
        };
        for placeholder in retired {
            placeholder.content.item.0.state.borrow_mut().toolbar = Weak::new();
            self.0.body.remove(placeholder.content.id)?;
        }
        if queue {
            self.widget().queue_resize_no_redraw()?;
        }
        Ok(())
    }

    // GTK compute_intermediate_allocation: each edge moves toward its goal by the distance the
    // slide covered, linear up to the acceleration threshold and quadratic after it.
    fn intermediate_allocation(&self, start: GdkRectangle, goal: GdkRectangle) -> GdkRectangle {
        if !self.widget().setting_boolean(ANIMATION_SETTING, true) {
            return goal;
        }
        let elapsed = self
            .0
            .slide
            .borrow()
            .started
            .map_or(0.0, |started| started.elapsed().as_secs_f64());
        let pixels = if elapsed <= TOOLBAR_SLIDE_ACCEL_THRESHOLD {
            TOOLBAR_SLIDE_SPEED * elapsed
        } else {
            (TOOLBAR_SLIDE_SPEED / TOOLBAR_SLIDE_ACCEL_THRESHOLD) * elapsed * elapsed
                - TOOLBAR_SLIDE_SPEED * elapsed
                + TOOLBAR_SLIDE_SPEED * TOOLBAR_SLIDE_ACCEL_THRESHOLD
        };
        let position = |from: i32, to: i32| -> i32 {
            let (from, to) = (f64::from(from), f64::from(to));
            let value = if to > from {
                (from + pixels).min(to)
            } else {
                (from - pixels).max(to)
            };
            value as i32
        };
        let x = position(start.x, goal.x);
        let y = position(start.y, goal.y);
        GdkRectangle {
            x,
            y,
            width: position(
                start.x.saturating_add(start.width),
                goal.x.saturating_add(goal.width),
            )
            .saturating_sub(x),
            height: position(
                start.y.saturating_add(start.height),
                goal.y.saturating_add(goal.height),
            )
            .saturating_sub(y),
        }
    }
    pub fn drop_highlight(&self) -> Option<(ToolItem, i32)> {
        self.0.state.borrow().highlight.clone()
    }

    /// GTK drop index: the logical index after the item whose far edge is nearest the pointer
    /// along the toolbar axis, mirrored for RTL; only normally placed items take part.
    pub fn get_drop_index(&self, x: i32, y: i32) -> Result<usize, ToolError> {
        let horizontal = self.orientation() == BoxOrientation::Horizontal;
        let rtl = horizontal && self.widget().direction() == WidgetLayoutDirection::RightToLeft;
        let cursor = i64::from(if horizontal { x } else { y });
        let contents = self.contents();
        let interesting: Vec<_> = contents
            .iter()
            .enumerate()
            .filter(|(_, content)| content.layout.placement.get() == ToolbarItemPlacement::Normal)
            .filter_map(|(index, content)| Some((index, content.layout.allocation.get()?)))
            .collect();
        let Some((_, first)) = interesting.first() else {
            return Ok(0);
        };
        let edge = |rectangle: &GdkRectangle, far: bool| {
            let (start, extent) = if horizontal {
                (rectangle.x, rectangle.width)
            } else {
                (rectangle.y, rectangle.height)
            };
            if far != rtl {
                i64::from(start) + i64::from(extent)
            } else {
                i64::from(start)
            }
        };
        let mut best_distance = (edge(first, false) - cursor).abs();
        let mut best = None;
        for (index, rectangle) in &interesting {
            let distance = (edge(rectangle, true) - cursor).abs();
            if distance < best_distance {
                best_distance = distance;
                best = Some(*index);
            }
        }
        Ok(best.map_or(0, |index| {
            contents[..=index]
                .iter()
                .filter(|content| !content.placeholder)
                .count()
        }))
    }

    pub fn set_direction(&self, direction: WidgetLayoutDirection) -> Result<(), ToolError> {
        Ok(self.0.body.set_direction(direction)?)
    }

    pub fn popup_context_menu(&self, x: i32, y: i32, button: i32) -> bool {
        let request = ToolbarPopupRequest {
            toolbar: self.clone(),
            x,
            y,
            button,
        };
        self.0.popup.emit_handled(&request).is_some() || self.0.class.popup_context_menu(&request)
    }

    /// Emit focus-home-or-end; connected handlers run first and the class handler always
    /// handles the signal, as GTK's run-last handler returns TRUE.
    pub fn focus_home_or_end(&self, first: bool) -> Result<bool, ToolError> {
        let request = ToolbarPolicyChange {
            toolbar: self.clone(),
            value: first,
        };
        if self.0.focus.emit_handled(&request).is_some() {
            return Ok(true);
        }
        self.focus_home_or_end_default(first)?;
        Ok(true)
    }

    // Children and the arrow in GTK's focus order for a direction.
    fn children_in_focus_order(&self, direction: WidgetFocusDirection) -> Vec<WidgetState> {
        let mut children: Vec<_> = self
            .contents()
            .iter()
            .rev()
            .map(|content| content.item.widget())
            .collect();
        children.insert(0, self.0.arrow.widget().clone());
        let rtl = self.widget().direction() == WidgetLayoutDirection::RightToLeft;
        use WidgetFocusDirection as D;
        let logical = direction == D::TabForward
            || (rtl && matches!(direction, D::Up | D::Left))
            || (!rtl && matches!(direction, D::Down | D::Right));
        if logical {
            children.reverse();
        }
        children
    }

    fn focus_child(&self) -> Option<WidgetState> {
        let focus = self
            .widget()
            .containing_window()
            .ok()
            .flatten()?
            .get_focus()?
            .widget_state();
        self.children_in_focus_order(WidgetFocusDirection::TabForward)
            .into_iter()
            .find(|child| {
                child.shares_state_with(&focus) || focus.is_ancestor(child).unwrap_or(false)
            })
    }

    /// GTK focus-home-or-end class handler: walk the children toward the requested end and
    /// focus the first mapped one that accepts focus, stopping at the current focus child.
    pub fn focus_home_or_end_default(&self, first: bool) -> Result<(), ToolError> {
        let mut direction = if first {
            WidgetFocusDirection::Right
        } else {
            WidgetFocusDirection::Left
        };
        let mut children = self.children_in_focus_order(direction);
        if self.widget().direction() == WidgetLayoutDirection::RightToLeft {
            children.reverse();
            direction = if first {
                WidgetFocusDirection::Left
            } else {
                WidgetFocusDirection::Right
            };
        }
        let focused = self.focus_child();
        for child in children {
            if focused
                .as_ref()
                .is_some_and(|focused| focused.shares_state_with(&child))
            {
                break;
            }
            if child.get_mapped() && child.child_focus(direction)? {
                break;
            }
        }
        Ok(())
    }

    /// GTK focus: focus never enters through this handler while a child holds it; otherwise the
    /// first mapped child in direction order that accepts focus receives it.
    pub fn focus_default(&self, direction: WidgetFocusDirection) -> Result<bool, WidgetError> {
        if self.focus_child().is_some() {
            return Ok(false);
        }
        for child in self.children_in_focus_order(direction) {
            if child.get_mapped() && child.child_focus(direction)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    // GTK toolbar bindings: arrows move focus, Control-Tab leaves the toolbar, and Home or End
    // emit focus-home-or-end; keypad variants share each binding.
    fn key_action(&self, event: &crate::gdk_event::GdkEvent) -> bool {
        let Some(key) = event.get_keyval() else {
            return false;
        };
        let modifiers = event.get_state().unwrap_or(0) & !TOOLBAR_LOCK_MASK;
        let named = |names: &[&str]| {
            names
                .iter()
                .any(|name| key == crate::keysym::keyval_from_name(name))
        };
        use WidgetFocusDirection as D;
        let control = TOOLBAR_CONTROL_MASK;
        let direction = if modifiers == 0 && named(&["Left", "KP_Left"]) {
            Some(D::Left)
        } else if modifiers == 0 && named(&["Right", "KP_Right"]) {
            Some(D::Right)
        } else if modifiers == 0 && named(&["Up", "KP_Up"]) {
            Some(D::Up)
        } else if modifiers == 0 && named(&["Down", "KP_Down"]) {
            Some(D::Down)
        } else if modifiers == control && named(&["Tab", "KP_Tab"]) {
            Some(D::TabForward)
        } else if modifiers == control | TOOLBAR_SHIFT_MASK
            && named(&["Tab", "KP_Tab", "ISO_Left_Tab"])
        {
            Some(D::TabBackward)
        } else {
            None
        };
        if let Some(direction) = direction {
            let _ = self.widget().move_focus(direction);
            return true;
        }
        if modifiers != 0 {
            false
        } else if named(&["Home", "KP_Home"]) {
            self.focus_home_or_end(true).unwrap_or(false)
        } else if named(&["End", "KP_End"]) {
            self.focus_home_or_end(false).unwrap_or(false)
        } else {
            false
        }
    }

    /// GTK move-focus override: the focus child moves first, then later children in direction
    /// order are offered focus.
    pub fn move_focus_default(&self, direction: WidgetFocusDirection) -> Result<(), WidgetError> {
        let focused = self.focus_child();
        if let Some(focused) = &focused {
            if focused.child_focus(direction)? {
                return Ok(());
            }
        }
        let mut try_focus = false;
        for child in self.children_in_focus_order(direction) {
            if try_focus && child.get_mapped() && child.child_focus(direction)? {
                break;
            }
            if focused
                .as_ref()
                .is_some_and(|focused| focused.shares_state_with(&child))
            {
                try_focus = true;
            }
        }
        Ok(())
    }

    pub fn connect_orientation_changed(
        &self,
        callback: impl Fn(&ToolbarPolicyChange<BoxOrientation>) + 'static,
    ) -> HandlerId {
        self.0.orientation_changed.connect(callback)
    }

    pub fn connect_style_changed(
        &self,
        callback: impl Fn(&ToolbarPolicyChange<ToolbarStyle>) + 'static,
    ) -> HandlerId {
        self.0.style_changed.connect(callback)
    }

    pub fn connect_popup_context_menu(
        &self,
        callback: impl Fn(&ToolbarPopupRequest) -> bool + 'static,
    ) -> HandlerId {
        self.0.popup.connect(callback)
    }

    pub fn connect_focus_home_or_end(
        &self,
        callback: impl Fn(&ToolbarPolicyChange<bool>) -> bool + 'static,
    ) -> HandlerId {
        self.0.focus.connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.orientation_changed.disconnect(handler)
            || self.0.style_changed.disconnect(handler)
            || self.0.popup.disconnect(handler)
            || self.0.focus.disconnect(handler)
    }
}

/// GTK mnemonic elision: drop single underscores and CJK-style "(_X)" suffix markers.
fn elide_underscores(value: &str) -> String {
    let source = value.as_bytes();
    let mut result = Vec::with_capacity(source.len());
    let mut previous_underscore = false;
    let mut index = 0;
    while index < source.len() {
        let byte = source[index];
        if !previous_underscore && byte == b'_' {
            previous_underscore = true;
        } else {
            previous_underscore = false;
            if index >= 2
                && source[index - 2] == b'('
                && source[index - 1] == b'_'
                && byte != b'_'
                && source.get(index + 1) == Some(&b')')
            {
                result.pop();
                index += 1;
            } else {
                result.push(byte);
            }
        }
        index += 1;
    }
    if previous_underscore {
        result.push(b'_');
    }
    // Only ASCII escapes are removed; complete original UTF-8 sequences remain.
    String::from_utf8(result).expect("ASCII mnemonic elision preserves UTF-8")
}

const TOOL_GROUP_SPACING: i16 = 0;
pub(crate) const TOOL_GROUP_EXPANDER_SIZE_PROPERTY: &str = "expander-size";
pub(crate) const DEFAULT_TOOL_GROUP_EXPANDER_SIZE: i32 = 16;
pub(crate) const TOOL_GROUP_HEADER_SPACING_PROPERTY: &str = "header-spacing";
pub(crate) const DEFAULT_TOOL_GROUP_HEADER_SPACING: i32 = 2;
const TOOL_GROUP_ANIMATION_TIMEOUT_MS: u64 = 50;
const TOOL_GROUP_ANIMATION_STEPS: u64 = 4;
const TOOL_GROUP_ANIMATION_DURATION_MS: u64 =
    TOOL_GROUP_ANIMATION_TIMEOUT_MS * TOOL_GROUP_ANIMATION_STEPS;
const TOOL_GROUP_ARROW_NODE: &str = "arrow";
const VERTICAL_STYLE_CLASS: &str = "vertical";
// GTK's vertical size query counts the last row index plus two rows.
const GROUP_SPARE_ROWS: i32 = 2;
const MAX_PIXEL_EXTENT: u32 = crate::layout::MAX_PIXEL_COUNT;
const TOOL_DRAG_MAGIC: &[u8; 8] = b"HXTPDND1";
const TOOL_DRAG_PAYLOAD_BYTES: usize = 24;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ToolPaletteDragTargets(u8);

impl ToolPaletteDragTargets {
    pub const ITEMS: Self = Self(1);
    pub const GROUPS: Self = Self(2);
    pub const ALL: Self = Self(3);

    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

impl std::ops::BitOr for ToolPaletteDragTargets {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

#[derive(Clone)]
pub enum ToolPaletteDragItem {
    Item(ToolItem),
    Group(ToolItemGroup),
}

impl ToolPaletteDragItem {
    pub fn widget(&self) -> WidgetState {
        match self {
            Self::Item(item) => item.widget(),
            Self::Group(group) => group.widget(),
        }
    }

    fn target(&self) -> ToolDragTarget {
        match self {
            Self::Item(_) => TOOL_PALETTE_ITEM_TARGET,
            Self::Group(_) => TOOL_PALETTE_GROUP_TARGET,
        }
    }

    fn downgrade(&self) -> WeakToolPaletteDragItem {
        match self {
            Self::Item(item) => WeakToolPaletteDragItem::Item(item.downgrade()),
            Self::Group(group) => WeakToolPaletteDragItem::Group(Rc::downgrade(&group.0)),
        }
    }
}

#[derive(Clone)]
enum WeakToolPaletteDragItem {
    Item(WeakToolItem),
    Group(Weak<ToolItemGroupInner>),
}

impl WeakToolPaletteDragItem {
    fn upgrade(&self) -> Option<ToolPaletteDragItem> {
        match self {
            Self::Item(item) => item.upgrade().map(ToolPaletteDragItem::Item),
            Self::Group(group) => group
                .upgrade()
                .map(|group| ToolPaletteDragItem::Group(ToolItemGroup(group))),
        }
    }
}

// One drag source registration; the token identifies it inside this palette's payloads.
struct ToolPaletteDragBinding {
    source: crate::widget::WeakWidgetState,
    item: WeakToolPaletteDragItem,
    token: OwnerId,
    data_get: Vec<HandlerId>,
    configuration: ToolPaletteDragTargets,
}

impl Drop for ToolPaletteDragBinding {
    fn drop(&mut self) {
        if let Some(source) = self.source.upgrade() {
            for handler in self.data_get.drain(..) {
                source.disconnect_drag_handler(handler);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ToolDragTarget {
    pub mime_type: &'static str,
    pub same_application: bool,
    pub info: u32,
}

pub const TOOL_PALETTE_ITEM_TARGET: ToolDragTarget = ToolDragTarget {
    mime_type: "application/x-gtk-tool-palette-item",
    same_application: true,
    info: 0,
};

pub const TOOL_PALETTE_GROUP_TARGET: ToolDragTarget = ToolDragTarget {
    mime_type: "application/x-gtk-tool-palette-group",
    same_application: true,
    info: 0,
};

fn same_app_entry(
    target: ToolDragTarget,
) -> Result<crate::selection_data::SelectionTargetEntry, ToolError> {
    crate::selection_data::SelectionTargetEntry::new(
        target.mime_type,
        crate::selection_data::SelectionTargetFlags::from_bits_retain(u32::from(
            crate::selection_data::SelectionTargetFlags::SAME_APP,
        )),
        target.info,
    )
    .map_err(ToolError::Selection)
}

/// GTK tool item group child properties; new items are homogeneous, filling, not expanding and
/// continue the current row.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ToolItemGroupPacking {
    pub homogeneous: bool,
    pub expand: bool,
    pub fill: bool,
    pub new_row: bool,
}

impl Default for ToolItemGroupPacking {
    fn default() -> Self {
        Self {
            homogeneous: true,
            expand: false,
            fill: true,
            new_row: false,
        }
    }
}

// GTK animation_timeout and animation_start: the group animates while a timer is pending.
#[derive(Default)]
struct GroupAnimation {
    started: Option<std::time::Instant>,
    timer: Option<crate::context::RuntimeTimer>,
}

// Maximum item width and height plus the requested row count, as GTK item size requests.
#[derive(Clone, Copy, Default)]
struct GroupItemSize {
    width: i32,
    height: i32,
    rows: i32,
}

struct ToolItemGroupInner {
    body: WidgetBox,
    header: Button,
    label: crate::alignment::Alignment,
    toolbar: Toolbar,
    collapsed: Cell<bool>,
    ellipsize: Cell<TextEllipsizeMode>,
    palette: RefCell<Weak<ToolPaletteInner>>,
    child_packing: RefCell<BTreeMap<WidgetBoxChildId, ToolItemGroupPacking>>,
    animation: RefCell<GroupAnimation>,
    changed: Signal<&'static str>,
}

#[derive(Clone)]
pub struct ToolItemGroup(Rc<ToolItemGroupInner>);

impl WidgetObject for ToolItemGroup {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn forall_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.body.forall_children()
    }

    // The header is internal; public traversal reaches the items, as GTK's foreach does.
    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.toolbar.show_all_children()
    }
}

// The group's item shell: GTK text alignment is leading for text and both-horizontal styles,
// and labels follow the group's ellipsize mode.
struct GroupToolbarClass;

impl ToolbarClass for GroupToolbarClass {
    fn get_text_alignment(&self, toolbar: &Toolbar) -> f32 {
        match toolbar.get_style() {
            ToolbarStyle::Text | ToolbarStyle::BothHorizontal => 0.0,
            _ => TOOL_TEXT_ALIGNMENT,
        }
    }

    fn get_ellipsize_mode(&self, toolbar: &Toolbar) -> TextEllipsizeMode {
        toolbar
            .group()
            .map_or(TextEllipsizeMode::None, |group| group.get_ellipsize())
    }

    fn get_text_size_group(&self, toolbar: &Toolbar) -> Option<crate::size_group::SizeGroup> {
        let palette = toolbar.group()?.palette()?;
        Some(palette.0.text_size_group.clone())
    }
}

fn ceil_div(value: i32, divisor: i32) -> i32 {
    let divisor = divisor.max(1);
    (value.max(0) + divisor - 1) / divisor
}

impl ToolItemGroup {
    /// GTK group: a header button whose alignment holds the label beside a drawn expander arrow,
    /// and the items laid out in rows of homogeneous columns below it.
    pub fn new(label: Option<&str>, environment: &ToolEnvironment) -> Result<Self, ToolError> {
        let body = WidgetBox::new(BoxOrientation::Vertical, TOOL_GROUP_SPACING);
        body.widget()
            .set_constructed_type("GtkToolItemGroup", "toolitemgroup");
        // The header keeps GtkButton's normal relief (gtk_tool_item_group_get_header_relief).
        let header = Button::new("");
        header.set_focus_on_click(false)?;
        let label_slot = crate::alignment::Alignment::new(0.0, 0.5, 1.0, 0.0)
            .map_err(ToolError::GroupAlignment)?;
        label_slot.widget().set_visible(true)?;
        drop(header.set_child(Some(&OwnedWidget::new(label_slot.clone())))?);
        header.widget().set_visible(false)?;
        let toolbar = Toolbar::with_class(environment, Rc::new(GroupToolbarClass));
        // A group outside any palette reports GTK's group defaults to its items.
        toolbar.set_style(ToolbarStyle::Icons)?;
        toolbar.set_icon_size(IconSize::SMALL_TOOLBAR)?;
        toolbar.set_show_arrow(false)?;
        toolbar.set_orientation(BoxOrientation::Vertical)?;
        toolbar.widget().set_visible(true)?;
        body.add(OwnedWidget::new(header.clone()))?;
        body.pack_start(OwnedWidget::new(toolbar.clone()), true, true, 0)?;
        let group = Self(Rc::new(ToolItemGroupInner {
            body,
            header,
            label: label_slot,
            toolbar,
            collapsed: Cell::new(false),
            ellipsize: Cell::new(TextEllipsizeMode::None),
            palette: RefCell::new(Weak::new()),
            child_packing: RefCell::new(BTreeMap::new()),
            animation: RefCell::new(GroupAnimation::default()),
            changed: Signal::new(),
        }));
        *group.0.toolbar.0.group.borrow_mut() = Rc::downgrade(&group.0);
        group.adjust_header_style()?;
        group.set_label(label)?;
        let weak = Rc::downgrade(&group.0);
        group.0.header.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                let _ = ToolItemGroup(inner).header_clicked();
            }
        })?;
        let weak = Rc::downgrade(&group.0);
        group.0.label.widget().connect_draw(move |draw| {
            if let Some(inner) = weak.upgrade() {
                let _ = ToolItemGroup(inner).draw_expander(draw);
            }
            false
        })?;
        let weak = Rc::downgrade(&group.0);
        group
            .widget()
            .connect_style_updated(move |_| {
                if let Some(inner) = weak.upgrade() {
                    let _ = ToolItemGroup(inner).adjust_header_style();
                }
            })
            .map_err(ToolError::Style)?;
        Ok(group)
    }

    pub fn widget(&self) -> WidgetState {
        self.0.body.widget()
    }

    pub fn header_button(&self) -> Button {
        self.0.header.clone()
    }

    pub fn capture_layout(&self) -> Result<crate::widget_box::WidgetBoxLayoutCapture, ToolError> {
        Ok(self.0.body.capture_layout()?)
    }

    pub fn capture_item_layout(
        &self,
    ) -> Result<crate::widget_box::WidgetBoxLayoutCapture, ToolError> {
        self.0.toolbar.capture_layout()
    }

    fn palette(&self) -> Option<ToolPalette> {
        self.0.palette.borrow().upgrade().map(ToolPalette)
    }

    fn style_number(&self, property: &str) -> Result<i32, ToolError> {
        match self
            .widget()
            .style_get_property(property)
            .map_err(ToolError::Style)?
        {
            crate::style_values::StyleValue::Number(value)
                if value.is_finite() && value >= 0.0 && value <= f64::from(MAX_PIXEL_EXTENT) =>
            {
                Ok(value as i32)
            }
            _ => Err(ToolError::InvalidSize),
        }
    }

    fn expander_size(&self) -> Result<i32, ToolError> {
        self.style_number(TOOL_GROUP_EXPANDER_SIZE_PROPERTY)
    }

    // GTK header_adjust_style for the vertical shell: the label alignment is at least one
    // expander tall and leaves expander plus header spacing before the label.
    fn adjust_header_style(&self) -> Result<(), ToolError> {
        let expander = self.expander_size()?;
        let spacing = self.style_number(TOOL_GROUP_HEADER_SPACING_PROPERTY)?;
        self.0.label.widget().set_size_request(-1, expander)?;
        let indent =
            u32::try_from(expander.saturating_add(spacing)).map_err(|_| ToolError::InvalidSize)?;
        self.0
            .label
            .set_padding(0, 0, indent, 0)
            .map_err(ToolError::GroupAlignment)?;
        if let Some(object) = self.get_label_widget() {
            if let Some(label) = object.downcast_ref::<crate::widget::Label>() {
                label.set_ellipsize(self.get_ellipsize())?;
            }
        }
        Ok(())
    }

    // GTK header_draw_cb: the expander is centered vertically at the leading edge of the label
    // alignment, painted with the color of the header's arrow node, checked while expanded.
    fn draw_expander(&self, draw: &crate::widget::WidgetDraw) -> Result<(), ToolError> {
        use crate::vector_path::{FlattenOptions, PathCommand, PathPoint};
        let size = self.expander_size()?;
        let allocation = self.0.label.widget().allocation();
        if size <= 0 || allocation.width <= 0 || allocation.height <= 0 {
            return Ok(());
        }
        let rtl = self.widget().direction() == WidgetLayoutDirection::RightToLeft;
        let left = if rtl {
            allocation.x + allocation.width - size
        } else {
            allocation.x
        };
        let top = allocation.y + allocation.height / 2 - size / 2;
        let bounds = PixelRect::new(left.into(), top.into(), size as u32, size as u32)
            .map_err(|error| ToolError::Class(WidgetClassError::Drawing(Box::new(error))))?;
        let Some(clip) = draw.context.clip.intersection(bounds) else {
            return Ok(());
        };
        let button = self.0.header.widget();
        let state = crate::widget_path::WidgetPathState::from_bits(button.get_state_flags().bits())
            .unwrap_or(crate::widget_path::WidgetPathState::NORMAL);
        let checked = crate::widget_path::WidgetPathState::CHECKED;
        let expanded = !self.get_collapsed();
        let state = if expanded {
            state.union(checked)
        } else {
            crate::widget_path::WidgetPathState::from_bits(state.bits() & !checked.bits())
                .unwrap_or(state)
        };
        let color = button
            .get_style_context()
            .map_err(ToolError::Style)?
            .capture()
            .and_then(|capture| {
                capture.child(TOOL_GROUP_ARROW_NODE, &[VERTICAL_STYLE_CLASS], state)
            })
            .map_err(ToolError::StyleContext)?
            .computed()
            .color;
        let (x0, y0) = (f64::from(left), f64::from(top));
        let (x1, y1) = (x0 + f64::from(size), y0 + f64::from(size));
        let (cx, cy) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0);
        let points = if expanded {
            [(x0, y0), (x1, y0), (cx, y1)]
        } else if rtl {
            [(x1, y0), (x1, y1), (x0, cy)]
        } else {
            [(x0, y0), (x0, y1), (x1, cy)]
        };
        let drawing =
            |error: Box<dyn std::error::Error>| ToolError::Class(WidgetClassError::Drawing(error));
        let mut builder = crate::vector_path::PathBuilder::new();
        for (index, (x, y)) in points.into_iter().enumerate() {
            let point = PathPoint::new(x, y).map_err(|error| drawing(Box::new(error)))?;
            let command = if index == 0 {
                PathCommand::Move(point)
            } else {
                PathCommand::Line(point)
            };
            builder
                .push(command)
                .map_err(|error| drawing(Box::new(error)))?;
        }
        builder
            .push(PathCommand::Close)
            .map_err(|error| drawing(Box::new(error)))?;
        let path = builder
            .snapshot()
            .flatten(FlattenOptions::default())
            .map_err(|error| drawing(Box::new(error)))?;
        let fill = crate::vector_render::VectorClippedFill {
            fill: crate::vector_render::VectorFill {
                path: Arc::new(path),
                color,
                rule: crate::vector_path::PathFillRule::NonZero,
            },
            clip: Some(
                crate::vector_render::VectorClipRect::from_rect(clip)
                    .map_err(|error| drawing(Box::new(error)))?,
            ),
        };
        draw.context
            .paint_vector_fills(&[fill])
            .map_err(|error| drawing(Box::new(error)))
    }

    pub fn get_collapsed(&self) -> bool {
        self.0.collapsed.get()
    }

    // GTK header_clicked_cb: an expanded exclusive palette group stays expanded.
    fn header_clicked(&self) -> Result<(), ToolError> {
        let collapsed = self.get_collapsed();
        let exclusive = match self.palette() {
            Some(palette) => palette.get_exclusive(self)?,
            None => false,
        };
        if collapsed || !exclusive {
            self.set_collapsed(!collapsed)?;
        }
        Ok(())
    }

    /// GTK set_collapsed: expanding marks the palette's expanding child; a change animates in
    /// 50 ms steps over 200 ms when animations and a runtime timer exist, then notifies.
    pub fn set_collapsed(&self, collapsed: bool) -> Result<(), ToolError> {
        self.widget().ensure_live()?;
        if !collapsed {
            if let Some(palette) = self.palette() {
                palette.set_expanding_child(self);
            }
        }
        if self.0.collapsed.get() == collapsed {
            return Ok(());
        }
        let animated = self.widget().setting_boolean(ANIMATION_SETTING, true) && {
            let timer = self.schedule_animation_step();
            let mut animation = self.0.animation.borrow_mut();
            animation.started = Some(std::time::Instant::now());
            animation.timer = timer;
            animation.timer.is_some()
        };
        self.0.collapsed.set(collapsed);
        let resized = if animated {
            Ok(())
        } else {
            self.widget().queue_resize()
        };
        let redrawn = self.0.header.widget().queue_draw();
        self.notify("collapsed");
        resized?;
        Ok(redrawn?)
    }

    fn schedule_animation_step(&self) -> Option<crate::context::RuntimeTimer> {
        let service = self
            .widget()
            .timer_event_runtime()
            .ok()??
            .timing_service()?
            .upgrade()?;
        let weak = Rc::downgrade(&self.0);
        service
            .timeout(TOOL_GROUP_ANIMATION_TIMEOUT_MS, move || {
                if let Some(inner) = weak.upgrade() {
                    ToolItemGroup(inner).animation_step();
                }
            })
            .ok()
    }

    // GTK animation_cb: each step relayouts and redraws the group; the step reaching the
    // duration ends the animation, so the following layout uses the final size.
    fn animation_step(&self) {
        let finished = self.animation_elapsed_ms() >= TOOL_GROUP_ANIMATION_DURATION_MS;
        let next = if finished {
            None
        } else {
            self.schedule_animation_step()
        };
        let retired = std::mem::replace(&mut self.0.animation.borrow_mut().timer, next);
        let _ = self.widget().queue_resize_no_redraw();
        let _ = self.widget().queue_draw();
        drop(retired);
    }

    fn animation_elapsed_ms(&self) -> u64 {
        self.0
            .animation
            .borrow()
            .started
            .map_or(0, |started| started.elapsed().as_millis() as u64)
    }

    /// Whether a collapse or expand animation step is pending.
    pub fn is_animating(&self) -> bool {
        self.0.animation.borrow().timer.is_some()
    }

    pub fn get_ellipsize(&self) -> TextEllipsizeMode {
        self.0.ellipsize.get()
    }

    pub fn set_ellipsize(&self, ellipsize: TextEllipsizeMode) -> Result<(), ToolError> {
        self.widget().ensure_live()?;
        if self.0.ellipsize.replace(ellipsize) == ellipsize {
            return Ok(());
        }
        self.adjust_header_style()?;
        self.notify("ellipsize");
        self.0.toolbar.reconfigure()?;
        Ok(())
    }

    pub fn get_header_relief(&self) -> ButtonRelief {
        self.0.header.relief()
    }

    pub fn set_header_relief(&self, relief: ButtonRelief) -> Result<(), ToolError> {
        self.widget().ensure_live()?;
        if self.get_header_relief() == relief {
            return Ok(());
        }
        self.0.header.set_relief(relief)?;
        self.notify("header-relief");
        Ok(())
    }

    pub fn get_label_widget(&self) -> Option<OwnedWidget> {
        self.0.label.child()
    }

    pub fn get_label(&self) -> Option<String> {
        self.get_label_widget().and_then(|object| {
            object
                .downcast_ref::<crate::widget::Label>()
                .map(crate::widget::Label::label)
        })
    }

    /// gtk_tool_item_group_set_label: a text always sets a new shown Label (equal text too), None
    /// clears it; set_label_widget notifies label and label-widget, then label again.
    pub fn set_label(&self, label: Option<&str>) -> Result<(), ToolError> {
        self.widget().ensure_live()?;
        let widget = match label {
            Some(text) => {
                let widget = crate::widget::Label::new(text);
                widget.widget().set_visible(true)?;
                Some(OwnedWidget::new(widget))
            }
            None => None,
        };
        self.set_label_widget(widget)?;
        self.notify("label");
        Ok(())
    }

    pub fn set_label_widget(&self, label: Option<OwnedWidget>) -> Result<(), ToolError> {
        self.widget().ensure_live()?;
        let unchanged = match (self.get_label_widget(), &label) {
            (None, None) => true,
            (Some(old), Some(new)) => old.shares_object_with(new),
            _ => false,
        };
        if unchanged {
            return Ok(());
        }
        self.0
            .label
            .set_child(label)
            .map_err(ToolError::GroupAlignment)?;
        self.adjust_header_style()?;
        self.update_header()?;
        // GTK notifies label-widget and label frozen; the thaw delivers label first.
        self.notify("label");
        self.notify("label-widget");
        Ok(())
    }

    // GObject notify on the group widget, then the group's own changed signal.
    fn notify(&self, property: &'static str) {
        self.widget().notify_property(property);
        self.0.changed.emit(&property);
    }

    // GTK shows the header only for a group with a label widget and at least one item.
    fn update_header(&self) -> Result<(), ToolError> {
        self.0
            .header
            .widget()
            .set_visible(self.get_label_widget().is_some() && self.get_n_items() != 0)?;
        Ok(())
    }

    pub fn get_n_items(&self) -> usize {
        self.0.toolbar.get_n_items()
    }

    pub fn get_nth_item(&self, position: usize) -> Option<ToolItem> {
        self.0.toolbar.get_nth_item(position)
    }

    pub fn get_item_position(&self, item: &ToolItem) -> Option<usize> {
        self.0.toolbar.get_item_index(item)
    }

    /// GTK refuses positions below -1 (g_return_if_fail); -1 and positions past the end append.
    pub fn insert(&self, item: &ToolItem, position: i32) -> Result<(), ToolError> {
        self.widget().ensure_live()?;
        if position < -1 {
            return Err(ToolError::WrongPropertyValue);
        }
        self.0.toolbar.insert(item, position)?;
        self.update_header()?;
        match self.palette() {
            Some(palette) => palette.refresh_drag_sources(),
            None => Ok(()),
        }
    }

    pub fn remove(&self, item: &ToolItem) -> Result<ToolItem, ToolError> {
        let admission = self.item_admission(item)?;
        let item = self.0.toolbar.remove(item)?;
        self.0.child_packing.borrow_mut().remove(&admission);
        self.update_header()?;
        Ok(item)
    }

    pub fn set_item_position(&self, item: &ToolItem, position: i32) -> Result<(), ToolError> {
        self.widget().ensure_live()?;
        let current = self.get_item_position(item).ok_or(ToolError::MissingItem)?;
        let last = self.get_n_items() - 1;
        let position = usize::try_from(position).map_or(last, |position| position.min(last));
        if current == position {
            return Ok(());
        }
        self.0.toolbar.reorder_item(item, position)?;
        // gtk_tool_item_group_set_item_position child-notifies the moved item's position.
        group_child_notify(item, "position")
    }

    fn item_admission(&self, item: &ToolItem) -> Result<WidgetBoxChildId, ToolError> {
        self.0
            .toolbar
            .0
            .state
            .borrow()
            .items
            .iter()
            .find(|entry| entry.item.same_item(item))
            .map(|entry| entry.id)
            .ok_or(ToolError::MissingItem)
    }

    fn packing_of(&self, admission: WidgetBoxChildId) -> ToolItemGroupPacking {
        self.0
            .child_packing
            .borrow()
            .get(&admission)
            .copied()
            .unwrap_or_default()
    }

    pub fn get_item_packing(&self, item: &ToolItem) -> Result<ToolItemGroupPacking, ToolError> {
        Ok(self.packing_of(self.item_admission(item)?))
    }

    pub fn get_item_homogeneous(&self, item: &ToolItem) -> Result<bool, ToolError> {
        Ok(self.get_item_packing(item)?.homogeneous)
    }

    /// GTK set_child_packing: each changed child property notifies, then a visible item of a
    /// visible group queues a resize.
    pub fn set_item_packing(
        &self,
        item: &ToolItem,
        packing: ToolItemGroupPacking,
    ) -> Result<(), ToolError> {
        let admission = self.item_admission(item)?;
        let previous = self.packing_of(admission);
        if previous == packing {
            return Ok(());
        }
        self.0.child_packing.borrow_mut().insert(admission, packing);
        let widget = item.widget();
        let changes = [
            (previous.new_row != packing.new_row, "new-row"),
            (previous.expand != packing.expand, "expand"),
            (previous.fill != packing.fill, "fill"),
            (previous.homogeneous != packing.homogeneous, "homogeneous"),
        ];
        for (changed, name) in changes {
            if changed {
                group_child_notify(item, name)?;
            }
        }
        if self.widget().is_visible() && widget.is_visible() {
            self.widget().queue_resize()?;
        }
        Ok(())
    }

    pub fn set_item_homogeneous(&self, item: &ToolItem, value: bool) -> Result<(), ToolError> {
        let packing = self.get_item_packing(item)?;
        self.set_item_packing(
            item,
            ToolItemGroupPacking {
                homogeneous: value,
                ..packing
            },
        )
    }

    // GTK is_item_visible for the vertical shell: visible-vertical items that are visible.
    fn item_visible(&self, item: &ToolItem, packing: ToolItemGroupPacking) -> bool {
        let horizontal = self.0.toolbar.orientation() == BoxOrientation::Horizontal;
        let hidden_text =
            !packing.homogeneous && horizontal && self.0.toolbar.get_style() == ToolbarStyle::Text;
        !hidden_text
            && item.widget().is_visible()
            && if horizontal {
                item.get_visible_horizontal()
            } else {
                item.get_visible_vertical()
            }
    }

    fn layout_items(&self) -> Vec<(ToolItem, ToolItemGroupPacking)> {
        let admissions: Vec<_> = self
            .0
            .toolbar
            .0
            .state
            .borrow()
            .items
            .iter()
            .map(|entry| (entry.item.clone(), entry.id))
            .collect();
        admissions
            .into_iter()
            .map(|(item, id)| (item, self.packing_of(id)))
            .collect()
    }

    // GTK _gtk_tool_item_group_item_size_request: maxima over visible items and the rows
    // implied by new-row items and non-homogeneous expanding items.
    fn own_item_size(&self, homogeneous_only: bool) -> Result<GroupItemSize, ToolError> {
        let mut size = GroupItemSize::default();
        let mut new_row = true;
        for (item, packing) in self.layout_items() {
            if !self.item_visible(&item, packing) {
                continue;
            }
            if packing.new_row || new_row {
                size.rows += 1;
                new_row = false;
            }
            if !packing.homogeneous && packing.expand {
                new_row = true;
            }
            let requisition = item.widget().get_preferred_size()?.0;
            if !homogeneous_only || packing.homogeneous {
                size.width = size.width.max(requisition.width);
            }
            size.height = size.height.max(requisition.height);
        }
        Ok(size)
    }

    // GTK get_item_size: a palette shares the maxima of all its groups.
    fn item_size(&self, homogeneous_only: bool) -> Result<GroupItemSize, ToolError> {
        let Some(palette) = self.palette() else {
            return self.own_item_size(homogeneous_only);
        };
        let mut size = GroupItemSize::default();
        for group in palette.groups() {
            let own = group.own_item_size(homogeneous_only)?;
            size.width = size.width.max(own.width);
            size.height = size.height.max(own.height);
            size.rows = size.rows.max(own.rows);
        }
        Ok(size)
    }

    // GTK real_size_query for the vertical shell: count rows of homogeneous columns at the
    // given width; GTK reserves one row beyond the last occupied row.
    fn items_area_height(&self, width: i32) -> Result<i32, ToolError> {
        let size = self.item_size(true)?;
        let item_width = size.width.min(width).max(1);
        let item_height = size.height.max(1);
        let columns = (width / item_width).max(1);
        let mut row = -1;
        let mut column = 0;
        let mut new_row = false;
        for (item, packing) in self.layout_items() {
            if !self.item_visible(&item, packing) {
                continue;
            }
            if new_row || packing.new_row {
                new_row = false;
                row += 1;
                column = 0;
            }
            row = row.max(0);
            if packing.expand {
                new_row = true;
            }
            if packing.homogeneous {
                column += 1;
                if column >= columns {
                    new_row = true;
                }
            } else {
                let requisition = item.widget().get_preferred_size()?.0;
                let span = ceil_div(requisition.width, item_width);
                column += span;
                if column > columns {
                    row += 1;
                }
                column = span;
                if column >= columns {
                    new_row = true;
                }
            }
        }
        item_height
            .checked_mul(row + GROUP_SPARE_ROWS)
            .ok_or(ToolError::InvalidSize)
    }

    /// GTK _gtk_tool_item_group_get_size_for_limit for the item area: zero while collapsed,
    /// otherwise the rows needed at the width, scaled linearly over the animation.
    pub fn items_height_for_width(&self, width: i32, animation: bool) -> Result<i32, ToolError> {
        let animating = self.is_animating();
        if self.get_collapsed() && !animating {
            return Ok(0);
        }
        let extra = self.items_area_height(width)?;
        if !(animating && animation) {
            return Ok(extra);
        }
        let duration = TOOL_GROUP_ANIMATION_DURATION_MS;
        let mut elapsed = self.animation_elapsed_ms().min(duration);
        if self.get_collapsed() {
            elapsed = duration - elapsed;
        }
        let scaled = i64::from(extra) * elapsed as i64 / duration as i64;
        i32::try_from(scaled).map_err(|_| ToolError::InvalidSize)
    }

    // Item shell requests: the widest item across the shell, and the animated item area height
    // for a width (the widest item when unconstrained).
    fn measure_items(
        &self,
        axis: WidgetLayoutAxis,
        for_size: i32,
    ) -> Result<WidgetAxisSize, ToolError> {
        let width = self.item_size(false)?.width;
        let size = match axis {
            WidgetLayoutAxis::Horizontal => width,
            WidgetLayoutAxis::Vertical => {
                let limit = if for_size < 0 { width } else { for_size };
                let animation = self.widget().setting_boolean(ANIMATION_SETTING, true);
                self.items_height_for_width(limit, animation)?
            }
        };
        Ok(WidgetAxisSize {
            minimum: size,
            natural: size,
        })
    }

    /// GTK real_size_allocate (vertical): homogeneous items take one stretched column, others
    /// span needed or remaining columns; rows wrap at the width or new-row items, RTL mirrored.
    fn allocate_items(&self, bounds: GdkRectangle) -> Result<(), ToolError> {
        let items = self.layout_items();
        if self.get_collapsed() && !self.is_animating() {
            for (item, _) in &items {
                item.widget().set_child_visible(false)?;
            }
            return Ok(());
        }
        let size = self.item_size(true)?;
        let item_width = size.width.min(bounds.width).max(1);
        let item_height = size.height.max(1);
        let columns = (bounds.width / item_width).max(1);
        let item_width = bounds.width.max(0) / columns;
        let rtl = self.widget().direction() == WidgetLayoutDirection::RightToLeft;
        let mut column = 0;
        let mut y = bounds.y;
        for (item, packing) in items {
            let widget = item.widget();
            if !self.item_visible(&item, packing) {
                widget.set_child_visible(false)?;
                continue;
            }
            let requested = if packing.homogeneous {
                0
            } else {
                widget.get_preferred_size()?.0.width.min(bounds.width)
            };
            let overflow = i64::from(column) * i64::from(item_width)
                + i64::from(requested.max(item_width))
                > i64::from(bounds.width);
            if column > 0 && (packing.new_row || overflow) {
                column = 0;
                y = y.saturating_add(item_height);
            }
            let (span, fill) = if packing.homogeneous {
                (1, true)
            } else if packing.expand {
                (columns - column, packing.fill)
            } else {
                (ceil_div(requested, item_width), packing.fill)
            };
            let slot = if rtl { columns - column - span } else { column };
            let slot_x = bounds.x.saturating_add(slot.saturating_mul(item_width));
            let slot_width = span.saturating_mul(item_width);
            let (x, width) = if fill {
                (slot_x, slot_width)
            } else {
                (
                    slot_x.saturating_add((slot_width - requested) / 2),
                    requested,
                )
            };
            column += span;
            widget.size_allocate(GdkRectangle {
                x,
                y,
                width,
                height: item_height,
            })?;
            widget.set_child_visible(true)?;
        }
        Ok(())
    }

    /// Visible item under a group-local point, honoring palette orientation and style.
    pub fn get_drop_item(&self, x: i32, y: i32) -> Result<Option<ToolItem>, ToolError> {
        let outer = self.widget().allocation();
        if x < 0 || y < 0 || x >= outer.width || y >= outer.height {
            return Ok(None);
        }
        let x = i64::from(outer.x) + i64::from(x);
        let y = i64::from(outer.y) + i64::from(y);
        for (item, packing) in self.layout_items() {
            if item.widget().is_destroyed() || !self.item_visible(&item, packing) {
                continue;
            }
            if rectangle_contains(item.widget().allocation(), x, y) {
                return Ok(Some(item));
            }
        }
        Ok(None)
    }

    pub fn connect_changed(&self, callback: impl Fn(&&'static str) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, id: HandlerId) -> bool {
        self.0.changed.disconnect(id)
    }
}

fn rectangle_contains(bounds: GdkRectangle, x: i64, y: i64) -> bool {
    let (left, top) = (i64::from(bounds.x), i64::from(bounds.y));
    left <= x
        && x < left + i64::from(bounds.width)
        && top <= y
        && y < top + i64::from(bounds.height)
}

struct PaletteAdmission {
    group: ToolItemGroup,
    id: WidgetBoxChildId,
    destroyed: HandlerId,
    collapsed: Option<HandlerId>,
    expand: bool,
    exclusive: bool,
}

struct ToolPaletteInner {
    scrolled: crate::scrolled_window::ScrolledWindow,
    body: WidgetBox,
    groups: RefCell<Vec<PaletteAdmission>>,
    style: Cell<ToolbarStyle>,
    style_set: Cell<bool>,
    icon_size: Cell<IconSize>,
    icon_size_set: Cell<bool>,
    changed: Signal<&'static str>,
    drag_owner: OwnerId,
    drag_source: Cell<ToolPaletteDragTargets>,
    drag_bindings: RefCell<Vec<ToolPaletteDragBinding>>,
    expanding_child: RefCell<Weak<ToolItemGroupInner>>,
    scroll_hint: Cell<Option<(f64, f64)>>,
    scroll_timer: RefCell<Option<crate::context::RuntimeTimer>>,
    text_size_group: crate::size_group::SizeGroup,
}

// The palette content box: GTK tool palette request and allocation over its groups.
struct ToolPaletteBodyClass {
    owner: Rc<std::cell::OnceCell<Weak<ToolPaletteInner>>>,
    parent: Rc<dyn crate::widget::WidgetClass>,
}

impl ToolPaletteBodyClass {
    fn palette(&self) -> Option<ToolPalette> {
        self.owner.get().and_then(Weak::upgrade).map(ToolPalette)
    }

    fn measure(&self, axis: WidgetLayoutAxis, for_size: i32) -> WidgetAxisSize {
        let Some(palette) = self.palette() else {
            return UNMEASURED;
        };
        let size = match axis {
            WidgetLayoutAxis::Horizontal => palette.measure_width(),
            WidgetLayoutAxis::Vertical => palette.measure_height(for_size),
        };
        size.map_or(UNMEASURED, |size| WidgetAxisSize {
            minimum: size,
            natural: size,
        })
    }
}

impl crate::widget::WidgetClass for ToolPaletteBodyClass {
    fn draw_checked(&self, draw: &crate::widget::WidgetDraw) -> Result<bool, WidgetClassError> {
        self.parent.draw_checked(draw)
    }

    fn map<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        self.parent.map(widget)
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        self.parent.unmap(widget)
    }

    fn direction_changed(&self, widget: &WidgetState, previous: WidgetLayoutDirection) {
        self.parent.direction_changed(widget, previous)
    }

    fn get_request_mode(&self, _widget: &WidgetState) -> crate::widget_layout::WidgetRequestMode {
        crate::widget_layout::WidgetRequestMode::HeightForWidth
    }

    fn get_preferred_width(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal, -1)
    }

    fn get_preferred_height(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical, -1)
    }

    fn get_preferred_width_for_height(
        &self,
        _widget: &WidgetState,
        _height: i32,
    ) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal, -1)
    }

    fn get_preferred_height_for_width(&self, _widget: &WidgetState, width: i32) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical, width)
    }

    fn adjust_size_request(
        &self,
        widget: &WidgetState,
        axis: WidgetLayoutAxis,
        request: WidgetAxisSize,
    ) -> Result<WidgetAxisSize, WidgetLayoutError> {
        self.parent.adjust_size_request(widget, axis, request)
    }

    fn adjust_size_allocation(
        &self,
        widget: &WidgetState,
        axis: WidgetLayoutAxis,
        allocation: crate::widget_layout::WidgetAxisAllocation,
    ) -> Result<crate::widget_layout::WidgetAxisAllocation, WidgetLayoutError> {
        self.parent.adjust_size_allocation(widget, axis, allocation)
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        bounds: GdkRectangle,
        _baseline: i32,
    ) -> Result<(), WidgetClassError> {
        widget.set_allocation(bounds)?;
        let palette = self.palette().ok_or(WidgetClassError::StaleOperation)?;
        palette
            .allocate_groups(bounds)
            .map_err(|_| WidgetClassError::InvalidRequest)
    }
}

impl Drop for ToolPaletteInner {
    fn drop(&mut self) {
        self.drag_bindings.get_mut().clear();
        for entry in self.groups.get_mut() {
            entry.group.widget().disconnect_changed(entry.destroyed);
            if let Some(handler) = entry.collapsed {
                entry.group.widget().disconnect_notify(handler);
            }
            *entry.group.0.palette.borrow_mut() = Weak::new();
        }
    }
}

#[derive(Clone)]
pub struct ToolPalette(Rc<ToolPaletteInner>);

impl WidgetObject for ToolPalette {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn forall_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.scrolled.forall_children()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.scrolled.show_all_children()
    }
}

/// Child-notify of a GtkToolItemGroup child property: the item sits in the group's internal
/// toolbar, so the group's own child properties are dispatched on the item directly.
fn group_child_notify(item: &ToolItem, property: &str) -> Result<(), ToolError> {
    Ok(item
        .widget()
        .dispatch_child_properties_changed(&[Rc::from(property)])?)
}

impl ToolPalette {
    pub fn new() -> Result<Self, ToolError> {
        let scrolled =
            crate::scrolled_window::ScrolledWindow::new().map_err(ToolError::Scrolled)?;
        let owner = Rc::new(std::cell::OnceCell::new());
        let class_owner = owner.clone();
        let body = WidgetBox::with_class_wrapper(BoxOrientation::Vertical, 0, move |parent| {
            Rc::new(ToolPaletteBodyClass {
                owner: class_owner,
                parent,
            })
        });
        body.widget()
            .set_constructed_type("GtkToolPalette", "toolpalette");
        // The body stands for the GtkToolPalette widget itself, so showing the palette shows it.
        body.widget().set_visible(true)?;
        scrolled
            .set_child(Some(OwnedWidget::new(body.clone())))
            .map_err(ToolError::Scrolled)?;
        let text_size_group = crate::size_group::SizeGroupRegistry::new()
            .create_group(crate::size_group::SizeGroupMode::Both)?;
        let palette = Self(Rc::new(ToolPaletteInner {
            scrolled,
            body,
            groups: RefCell::new(Vec::new()),
            style: Cell::new(DEFAULT_TOOL_PALETTE_STYLE),
            style_set: Cell::new(false),
            icon_size: Cell::new(DEFAULT_TOOL_PALETTE_ICON_SIZE),
            icon_size_set: Cell::new(false),
            changed: Signal::new(),
            drag_owner: OwnerId::new(),
            drag_source: Cell::new(ToolPaletteDragTargets::default()),
            drag_bindings: RefCell::new(Vec::new()),
            expanding_child: RefCell::new(Weak::new()),
            scroll_hint: Cell::new(None),
            scroll_timer: RefCell::new(None),
            text_size_group,
        }));
        let _ = owner.set(Rc::downgrade(&palette.0));
        // Destroying the palette destroys its groups, as GtkContainer's destroy does.
        let weak = Rc::downgrade(&palette.0);
        palette.widget().connect_changed(move |change| {
            if let (WidgetChange::Destroyed, Some(inner)) = (change, weak.upgrade()) {
                let palette = ToolPalette(inner);
                for group in palette.groups() {
                    palette.forget_group(&group);
                    group.widget().destroy();
                }
            }
        })?;
        Ok(palette)
    }

    fn set_expanding_child(&self, group: &ToolItemGroup) {
        *self.0.expanding_child.borrow_mut() = Rc::downgrade(&group.0);
    }

    // Groups without items take no space; others take their animated height for the width.
    fn group_size(&self, group: &ToolItemGroup, width: i32) -> Result<i32, ToolError> {
        if group.get_n_items() == 0 || !group.widget().is_visible() {
            return Ok(0);
        }
        Ok(group
            .widget()
            .preferred_axis(WidgetLayoutAxis::Vertical, width)?
            .minimum)
    }

    // GTK size request: the widest group, as minimum and natural width.
    fn measure_width(&self) -> Result<i32, ToolError> {
        let mut width = 0;
        for group in self.groups() {
            if group.widget().is_visible() {
                let request = group
                    .widget()
                    .preferred_axis(WidgetLayoutAxis::Horizontal, -1)?;
                width = width.max(request.minimum);
            }
        }
        Ok(width)
    }

    // The summed group sizes for a width; GTK configures its adjustment from the same total,
    // here the viewport derives the scroll range from this request.
    fn measure_height(&self, width: i32) -> Result<i32, ToolError> {
        let width = if width < 0 {
            self.measure_width()?
        } else {
            width
        };
        self.groups().iter().try_fold(0i32, |sum, group| {
            sum.checked_add(self.group_size(group, width)?)
                .ok_or(ToolError::InvalidSize)
        })
    }

    // The unanimated size a group reaches at a width: header plus its full item area.
    fn final_group_size(&self, group: &ToolItemGroup, width: i32) -> Result<i32, ToolError> {
        if group.get_n_items() == 0 || !group.widget().is_visible() {
            return Ok(0);
        }
        let header = group.0.header.widget();
        let header = if header.is_visible() {
            header
                .preferred_axis(WidgetLayoutAxis::Vertical, width)?
                .minimum
        } else {
            0
        };
        header
            .checked_add(group.items_height_for_width(width, false)?)
            .ok_or(ToolError::InvalidSize)
    }

    /// GTK size_allocate: groups stack with animated sizes, expanded expand groups share the
    /// leftover, empty groups are hidden and the expanding child is scrolled into view.
    fn allocate_groups(&self, bounds: GdkRectangle) -> Result<(), ToolError> {
        let width = bounds.width.max(0);
        let expanding = self.0.expanding_child.borrow().upgrade();
        let entries: Vec<_> = self
            .0
            .groups
            .borrow()
            .iter()
            .map(|entry| (entry.group.clone(), entry.expand))
            .collect();
        // gtk_tool_palette_size_allocate shows every group with items and hides empty ones.
        for (group, _) in &entries {
            group.widget().set_visible(group.get_n_items() > 0)?;
        }
        let mut remaining = i64::from(bounds.height);
        let mut sizes = Vec::with_capacity(entries.len());
        let mut expanders = 0;
        let mut hint = None;
        for (group, expand) in &entries {
            let size = self.group_size(group, width)?;
            remaining -= i64::from(size);
            if size > 0 && *expand && !group.get_collapsed() {
                expanders += 1;
            }
            if expanding
                .as_ref()
                .is_some_and(|child| Rc::ptr_eq(child, &group.0))
            {
                let start: i64 = sizes.iter().map(|size: &i32| i64::from(*size)).sum();
                hint = Some((start as f64, (start + i64::from(size)) as f64));
                if size == self.final_group_size(group, width)? {
                    *self.0.expanding_child.borrow_mut() = Weak::new();
                }
            }
            sizes.push(size);
        }
        let share = if expanders > 0 {
            remaining.max(0) / expanders
        } else {
            0
        };
        let mut y = i64::from(bounds.y);
        for ((group, expand), size) in entries.iter().zip(sizes) {
            let widget = group.widget();
            if group.get_n_items() == 0 || !widget.is_visible() {
                widget.set_child_visible(false)?;
                continue;
            }
            let mut height = i64::from(size);
            if *expand && !group.get_collapsed() {
                height += share.min(remaining.max(0));
                remaining -= share;
            }
            let narrow = |value: i64| i32::try_from(value).map_err(|_| ToolError::InvalidSize);
            widget.set_child_visible(true)?;
            widget.size_allocate(GdkRectangle {
                x: bounds.x,
                y: narrow(y)?,
                width,
                height: narrow(height)?,
            })?;
            y += height;
        }
        if let Some(hint) = hint {
            self.schedule_expanding_scroll(hint);
        }
        Ok(())
    }

    // The viewport owns the scroll offset, so the expanding-child clamp runs right after the
    // allocation pass through the runtime timer instead of inside it.
    fn schedule_expanding_scroll(&self, hint: (f64, f64)) {
        self.0.scroll_hint.set(Some(hint));
        if self.0.scroll_timer.borrow().is_some() {
            return;
        }
        let service = self
            .widget()
            .timer_event_runtime()
            .ok()
            .flatten()
            .and_then(|runtime| runtime.timing_service())
            .and_then(|service| service.upgrade());
        let Some(service) = service else {
            return;
        };
        let weak = Rc::downgrade(&self.0);
        let timer = service.timeout(0, move || {
            if let Some(inner) = weak.upgrade() {
                let timer = inner.scroll_timer.borrow_mut().take();
                ToolPalette(inner).apply_expanding_scroll();
                drop(timer);
            }
        });
        *self.0.scroll_timer.borrow_mut() = timer.ok();
    }

    // GTK offset clamp: keep the group's end in view while preferring its start.
    fn apply_expanding_scroll(&self) {
        let Some((start, end)) = self.0.scroll_hint.take() else {
            return;
        };
        let adjustment = self.0.scrolled.vadjustment();
        let value = adjustment.get_value();
        let target = value.max(end - adjustment.get_page_size()).min(start);
        if target != value {
            let _ = adjustment.set_value(target);
        }
    }

    pub fn widget(&self) -> WidgetState {
        self.0.scrolled.widget()
    }

    pub fn capture_layout(&self) -> Result<crate::widget_box::WidgetBoxLayoutCapture, ToolError> {
        Ok(self.0.body.capture_layout()?)
    }

    /// Add a group, applying the palette style and icon size; destroyed groups are removed.
    pub fn add_group(&self, group: &ToolItemGroup) -> Result<(), ToolError> {
        self.widget().ensure_live()?;
        if self.get_group_position(group).is_some() {
            return Ok(());
        }
        if group.widget().container_parent().is_some() {
            return Err(ToolError::AlreadyParented);
        }
        group.0.toolbar.set_style(self.get_style())?;
        group.0.toolbar.set_icon_size(self.get_icon_size())?;
        let id = self.0.body.add(OwnedWidget::new(group.clone()))?;
        let weak = Rc::downgrade(&self.0);
        let target = Rc::downgrade(&group.0);
        let destroyed = group.widget().connect_changed(move |event| {
            if matches!(event, WidgetChange::Destroyed) {
                if let (Some(inner), Some(group)) = (weak.upgrade(), target.upgrade()) {
                    let (palette, group) = (ToolPalette(inner), ToolItemGroup(group));
                    // A destroyed palette cannot unpack; its disposed groups are dropped anyway.
                    if palette.remove_group(&group).is_err() {
                        palette.forget_group(&group);
                    }
                }
            }
        });
        let destroyed = match destroyed {
            Ok(handler) => handler,
            Err(error) => {
                let _ = self.0.body.remove(id);
                return Err(error.into());
            }
        };
        *group.0.palette.borrow_mut() = Rc::downgrade(&self.0);
        self.0.groups.borrow_mut().push(PaletteAdmission {
            group: group.clone(),
            id,
            destroyed,
            collapsed: None,
            expand: false,
            exclusive: false,
        });
        group.0.toolbar.reconfigure()?;
        self.refresh_drag_sources()
    }

    pub fn remove_group(&self, group: &ToolItemGroup) -> Result<ToolItemGroup, ToolError> {
        let position = self
            .get_group_position(group)
            .ok_or(ToolError::MissingItem)?;
        let id = self.0.groups.borrow()[position].id;
        self.0.body.remove(id)?;
        let entry = self.0.groups.borrow_mut().remove(position);
        entry.group.widget().disconnect_changed(entry.destroyed);
        if let Some(handler) = entry.collapsed {
            entry.group.widget().disconnect_notify(handler);
        }
        *entry.group.0.palette.borrow_mut() = Weak::new();
        entry.group.0.toolbar.set_style(ToolbarStyle::Icons)?;
        entry
            .group
            .0
            .toolbar
            .set_icon_size(IconSize::SMALL_TOOLBAR)?;
        entry.group.0.toolbar.reconfigure()?;
        Ok(entry.group)
    }

    // Drops a group's admission without unpacking it (the palette body is gone).
    fn forget_group(&self, group: &ToolItemGroup) {
        let Some(position) = self.get_group_position(group) else {
            return;
        };
        let entry = self.0.groups.borrow_mut().remove(position);
        entry.group.widget().disconnect_changed(entry.destroyed);
        if let Some(handler) = entry.collapsed {
            entry.group.widget().disconnect_notify(handler);
        }
        *entry.group.0.palette.borrow_mut() = Weak::new();
    }

    pub fn groups(&self) -> Vec<ToolItemGroup> {
        self.0
            .groups
            .borrow()
            .iter()
            .map(|entry| entry.group.clone())
            .collect()
    }

    pub fn get_group_position(&self, group: &ToolItemGroup) -> Option<usize> {
        self.0
            .groups
            .borrow()
            .iter()
            .position(|entry| Rc::ptr_eq(&entry.group.0, &group.0))
    }

    pub fn set_group_position(
        &self,
        group: &ToolItemGroup,
        position: i32,
    ) -> Result<(), ToolError> {
        self.widget().ensure_live()?;
        let count = self.0.groups.borrow().len();
        // gtk_tool_palette_set_group_position guards -1 <= position < groups, then sorts the
        // groups by positions it set to their current indexes: GTK 3.24 never reorders.
        let position = match position {
            -1 => count.saturating_sub(1),
            _ => usize::try_from(position)
                .ok()
                .filter(|position| *position < count)
                .ok_or(ToolError::MissingItem)?,
        };
        let current = self
            .get_group_position(group)
            .ok_or(ToolError::MissingItem)?;
        if current != position {
            self.widget().queue_resize()?;
        }
        Ok(())
    }

    fn position(&self, group: &ToolItemGroup) -> Result<usize, ToolError> {
        self.get_group_position(group).ok_or(ToolError::MissingItem)
    }

    pub fn get_exclusive(&self, group: &ToolItemGroup) -> Result<bool, ToolError> {
        Ok(self.0.groups.borrow()[self.position(group)?].exclusive)
    }

    /// An exclusive group collapses its siblings whenever it expands.
    pub fn set_exclusive(&self, group: &ToolItemGroup, exclusive: bool) -> Result<(), ToolError> {
        self.widget().ensure_live()?;
        let position = self.position(group)?;
        if self.0.groups.borrow()[position].exclusive == exclusive {
            return Ok(());
        }
        let handler = exclusive.then(|| {
            let weak = Rc::downgrade(&self.0);
            let target = Rc::downgrade(&group.0);
            group.widget().connect_notify(Some("collapsed"), move |_| {
                if let (Some(inner), Some(target)) = (weak.upgrade(), target.upgrade()) {
                    let _ = ToolPalette(inner).group_expanded(&ToolItemGroup(target), false);
                }
            })
        });
        let retired = {
            let mut groups = self.0.groups.borrow_mut();
            groups[position].exclusive = exclusive;
            std::mem::replace(&mut groups[position].collapsed, handler)
        };
        if let Some(handler) = retired {
            group.widget().disconnect_notify(handler);
        }
        self.group_expanded(group, true)?;
        self.child_notify(group, "exclusive")
    }

    fn group_expanded(&self, group: &ToolItemGroup, force: bool) -> Result<(), ToolError> {
        let position = self.position(group)?;
        if group.get_collapsed() || (!force && !self.0.groups.borrow()[position].exclusive) {
            return Ok(());
        }
        for other in self.groups() {
            if !Rc::ptr_eq(&group.0, &other.0) && self.get_group_position(&other).is_some() {
                other.set_collapsed(true)?;
            }
        }
        Ok(())
    }

    pub fn get_expand(&self, group: &ToolItemGroup) -> Result<bool, ToolError> {
        Ok(self.0.groups.borrow()[self.position(group)?].expand)
    }

    pub fn set_expand(&self, group: &ToolItemGroup, expand: bool) -> Result<(), ToolError> {
        self.widget().ensure_live()?;
        let position = self.position(group)?;
        if self.0.groups.borrow()[position].expand == expand {
            return Ok(());
        }
        let id = self.0.groups.borrow()[position].id;
        let mut packing = self.0.body.query_child_packing(id)?;
        packing.expand = expand;
        self.0.body.set_child_packing(id, packing)?;
        // The body's packing change already child-notifies expand on the group, once.
        self.0.groups.borrow_mut()[position].expand = expand;
        self.0.changed.emit(&"expand");
        Ok(self.0.body.widget().queue_resize()?)
    }

    pub fn scrolled_window(&self) -> crate::scrolled_window::ScrolledWindow {
        self.0.scrolled.clone()
    }

    pub fn get_hadjustment(&self) -> crate::adjustment::Adjustment {
        self.0.scrolled.hadjustment()
    }

    pub fn get_vadjustment(&self) -> crate::adjustment::Adjustment {
        self.0.scrolled.vadjustment()
    }

    pub fn get_icon_size(&self) -> IconSize {
        self.0.icon_size.get()
    }

    pub fn icon_size_set(&self) -> bool {
        self.0.icon_size_set.get()
    }

    pub fn get_style(&self) -> ToolbarStyle {
        self.0.style.get()
    }

    /// GTK notifies icon-size-set when the flag is first raised, then icon-size and the groups'
    /// reconfiguration only for a changed size.
    pub fn set_icon_size(&self, size: IconSize) -> Result<(), ToolError> {
        self.widget().ensure_live()?;
        if size == IconSize::INVALID {
            return Err(ToolError::InvalidSize);
        }
        if !self.0.icon_size_set.replace(true) {
            self.notify("icon-size-set");
        }
        if self.get_icon_size() == size {
            return Ok(());
        }
        self.0.icon_size.set(size);
        self.notify("icon-size");
        for group in self.groups() {
            group.0.toolbar.set_icon_size(size)?;
        }
        Ok(())
    }

    /// Restore the palette default size; as in GTK a changed size notifies icon-size twice.
    pub fn unset_icon_size(&self) -> Result<(), ToolError> {
        self.widget().ensure_live()?;
        if !self.icon_size_set() {
            return Ok(());
        }
        if self.get_icon_size() != DEFAULT_TOOL_PALETTE_ICON_SIZE {
            self.set_icon_size(DEFAULT_TOOL_PALETTE_ICON_SIZE)?;
            self.notify("icon-size");
        }
        self.0.icon_size_set.set(false);
        self.notify("icon-size-set");
        Ok(())
    }

    // GTK change_style: only a changed style reconfigures the groups and notifies.
    fn change_style(&self, style: ToolbarStyle) -> Result<(), ToolError> {
        if self.0.style.replace(style) == style {
            return Ok(());
        }
        for group in self.groups() {
            group.0.toolbar.set_style(style)?;
        }
        self.notify("toolbar-style");
        Ok(())
    }

    pub fn set_style(&self, style: ToolbarStyle) -> Result<(), ToolError> {
        self.widget().ensure_live()?;
        self.0.style_set.set(true);
        self.change_style(style)
    }

    pub fn unset_style(&self) -> Result<(), ToolError> {
        self.widget().ensure_live()?;
        if !self.0.style_set.get() {
            return Ok(());
        }
        self.change_style(DEFAULT_TOOL_PALETTE_STYLE)?;
        self.0.style_set.set(false);
        Ok(())
    }

    pub fn get_drag_source(&self) -> ToolPaletteDragTargets {
        self.0.drag_source.get()
    }

    /// Targets accumulate, as in GTK; every current group and item becomes a drag source.
    pub fn set_drag_source(&self, targets: ToolPaletteDragTargets) -> Result<(), ToolError> {
        self.0.drag_source.set(self.0.drag_source.get() | targets);
        self.refresh_drag_sources()
    }

    fn refresh_drag_sources(&self) -> Result<(), ToolError> {
        let targets = self.0.drag_source.get();
        if targets == ToolPaletteDragTargets::default() {
            return Ok(());
        }
        self.0.drag_bindings.borrow_mut().retain(|binding| {
            binding.source.upgrade().is_some() && binding.item.upgrade().is_some()
        });
        for group in self.groups() {
            if targets.contains(ToolPaletteDragTargets::GROUPS) {
                self.install_drag_binding(
                    group.0.header.widget(),
                    ToolPaletteDragItem::Group(group.clone()),
                )?;
            }
            if targets.contains(ToolPaletteDragTargets::ITEMS) {
                for item in group.0.toolbar.items() {
                    let source = item
                        .0
                        .control
                        .button()
                        .map_or_else(|| item.widget(), |button| button.widget().clone());
                    self.install_drag_binding(&source, ToolPaletteDragItem::Item(item))?;
                }
            }
        }
        Ok(())
    }

    // A reconfigured source keeps its token and appends another encoder, preserving GTK's
    // handler position relative to user handlers until the registration retires.
    fn install_drag_binding(
        &self,
        source: &WidgetState,
        item: ToolPaletteDragItem,
    ) -> Result<(), ToolError> {
        let target = item.target();
        let item_widget = item.widget();
        let configuration = self.0.drag_source.get();
        let existing = self.0.drag_bindings.borrow().iter().position(|binding| {
            binding
                .source
                .upgrade()
                .is_some_and(|bound| bound.shares_state_with(source))
                && binding.item.upgrade().is_some_and(|bound| {
                    bound.target().mime_type == target.mime_type
                        && bound.widget().shares_state_with(&item_widget)
                })
        });
        if let Some(index) = existing {
            if self.0.drag_bindings.borrow()[index].configuration == configuration {
                return Ok(());
            }
        }
        source
            .drag_source_set(
                crate::gdk_event::GDK_BUTTON1_MASK | crate::gdk_event::GDK_BUTTON3_MASK,
                std::slice::from_ref(&same_app_entry(target)?),
                crate::gdk_drag::GdkDragActions::new([
                    crate::gdk_drag::GdkDragAction::Copy,
                    crate::gdk_drag::GdkDragAction::Move,
                ]),
            )
            .map_err(ToolError::Drag)?;
        let token = existing.map_or_else(OwnerId::new, |index| {
            self.0.drag_bindings.borrow()[index].token
        });
        let weak_item = item.downgrade();
        let owner = Rc::downgrade(&self.0);
        let drag_item = weak_item.clone();
        let data_get = source
            .connect_drag_data_get(move |request| {
                if let Some(owner) = owner.upgrade() {
                    let _ = ToolPalette(owner).write_drag_selection(request, &drag_item, token);
                }
            })
            .map_err(ToolError::Drag)?;
        let mut bindings = self.0.drag_bindings.borrow_mut();
        match existing.and_then(|index| bindings.get_mut(index)) {
            Some(binding) => {
                binding.data_get.push(data_get);
                binding.configuration = configuration;
            }
            None => bindings.push(ToolPaletteDragBinding {
                source: source.downgrade(),
                item: weak_item,
                token,
                data_get: vec![data_get],
                configuration,
            }),
        }
        Ok(())
    }

    // Payloads contain process-local identities, never native pointers; consumers resolve
    // only weak registrations from this palette, so bytes cannot create an object.
    fn write_drag_selection(
        &self,
        request: &crate::widget::WidgetDragDataRequest,
        item: &WeakToolPaletteDragItem,
        token: OwnerId,
    ) -> Result<(), ToolError> {
        let item = item.upgrade().ok_or(ToolError::MissingItem)?;
        let mut data = request.data().map_err(ToolError::Selection)?;
        if data.target().name() != item.target().mime_type {
            return Ok(());
        }
        let mut bytes = [0; TOOL_DRAG_PAYLOAD_BYTES];
        bytes[..8].copy_from_slice(TOOL_DRAG_MAGIC);
        bytes[8..16].copy_from_slice(&self.0.drag_owner.opaque_bytes());
        bytes[16..].copy_from_slice(&token.opaque_bytes());
        data.set(
            data.target().clone(),
            crate::selection_data::SelectionFormat::Bits8,
            &bytes,
        );
        request.set_data(data).map_err(ToolError::Selection)
    }

    /// Terminal destroy: a destroyed palette resolves no payload (GTK's finalized one is gone).
    pub fn get_drag_item(
        &self,
        data: &crate::selection_data::SelectionData,
    ) -> Option<ToolPaletteDragItem> {
        if self.widget().is_destroyed() {
            return None;
        }
        if data.format() != Some(crate::selection_data::SelectionFormat::Bits8) {
            return None;
        }
        let target = data.target().name();
        if target != TOOL_PALETTE_ITEM_TARGET.mime_type
            && target != TOOL_PALETTE_GROUP_TARGET.mime_type
        {
            return None;
        }
        let bytes = data.data()?;
        if bytes.len() != TOOL_DRAG_PAYLOAD_BYTES
            || bytes[..8] != TOOL_DRAG_MAGIC[..]
            || bytes[8..16] != self.0.drag_owner.opaque_bytes()
        {
            return None;
        }
        self.0.drag_bindings.borrow().iter().find_map(|binding| {
            if bytes[16..] != binding.token.opaque_bytes() {
                return None;
            }
            binding
                .item
                .upgrade()
                .filter(|item| item.target().mime_type == target)
        })
    }

    pub fn add_drag_dest(
        &self,
        widget: &WidgetState,
        flags: crate::widget::WidgetDragDefaults,
        targets: ToolPaletteDragTargets,
        actions: crate::gdk_drag::GdkDragActions,
    ) -> Result<(), ToolError> {
        self.set_drag_source(targets)?;
        let mut entries = Vec::new();
        for (flag, target) in [
            (ToolPaletteDragTargets::ITEMS, TOOL_PALETTE_ITEM_TARGET),
            (ToolPaletteDragTargets::GROUPS, TOOL_PALETTE_GROUP_TARGET),
        ] {
            if targets.contains(flag) {
                entries.push(same_app_entry(target)?);
            }
        }
        widget
            .drag_dest_set(flags, Some(&entries), actions)
            .map_err(ToolError::Drag)
    }

    pub fn get_drag_target_item() -> ToolDragTarget {
        TOOL_PALETTE_ITEM_TARGET
    }

    pub fn get_drag_target_group() -> ToolDragTarget {
        TOOL_PALETTE_GROUP_TARGET
    }

    // Input starts in the palette widget; the live viewport owns clipping and integer scroll
    // translation. Group/item rectangles stay in content space.
    fn drop_content_point(
        &self,
        x: i32,
        y: i32,
    ) -> Result<Option<crate::viewport::ViewportPoint>, ToolError> {
        let owner = self.widget().allocation();
        if x < 0 || y < 0 || x >= owner.width || y >= owner.height {
            return Ok(None);
        }
        let Some(layout) = self.0.scrolled.allocation().map_err(ToolError::Scrolled)? else {
            return Ok(None);
        };
        let Some(viewport) = layout.viewport else {
            return Ok(None);
        };
        viewport
            .content_point(
                i64::from(owner.x) + i64::from(x),
                i64::from(owner.y) + i64::from(y),
            )
            .map_err(|error| ToolError::Scrolled(error.into()))
    }

    fn drop_group_at_content_point(
        &self,
        point: crate::viewport::ViewportPoint,
    ) -> Option<(ToolItemGroup, i32, i32)> {
        self.groups().into_iter().find_map(|group| {
            let bounds = group.widget().allocation();
            if group.widget().is_destroyed() || !rectangle_contains(bounds, point.x, point.y) {
                return None;
            }
            let x = i32::try_from(point.x - i64::from(bounds.x)).ok()?;
            let y = i32::try_from(point.y - i64::from(bounds.y)).ok()?;
            Some((group, x, y))
        })
    }

    pub fn get_drop_group(&self, x: i32, y: i32) -> Result<Option<ToolItemGroup>, ToolError> {
        Ok(self
            .drop_content_point(x, y)?
            .and_then(|point| self.drop_group_at_content_point(point))
            .map(|(group, _, _)| group))
    }

    pub fn get_drop_item(&self, x: i32, y: i32) -> Result<Option<ToolItem>, ToolError> {
        let point = self.drop_content_point(x, y)?;
        match point.and_then(|point| self.drop_group_at_content_point(point)) {
            Some((group, x, y)) => group.get_drop_item(x, y),
            None => Ok(None),
        }
    }

    // GObject notify on the palette widget, then the palette's own changed signal.
    fn notify(&self, property: &'static str) {
        self.widget().notify_property(property);
        self.0.changed.emit(&property);
    }

    // exclusive and expand are GtkToolPalette child properties: GTK child-notifies the group.
    fn child_notify(&self, group: &ToolItemGroup, property: &'static str) -> Result<(), ToolError> {
        let notified = group.widget().child_notify(property);
        self.0.changed.emit(&property);
        Ok(notified?)
    }

    pub fn connect_changed(&self, callback: impl Fn(&&'static str) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, id: HandlerId) -> bool {
        self.0.changed.disconnect(id)
    }
}
