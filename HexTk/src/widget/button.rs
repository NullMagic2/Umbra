//! Module: hex_toolkit::widget::button
//! Purpose: Concrete Button and ToggleButton widgets and their class, content and native types.
//! Created: 2026-10-05
//! Architecture: Buttons wrap a WidgetState body in ButtonInner, build caption/image children
//! through widget_object and route activation through actions and focus.
//! GTK3.24.52 gtkwidget, gtklabel, gtkbutton and gtkmnemonichash semantics derive
//! from GTK contributors, LGPL-2.0-or-later. Notification ordering follows GLib
//! 2.84 gobject/gsignal, LGPL-2.1-or-later; no legacy implementation is bundled.

use super::*;
use crate::box_layout::BoxMeasurement;
use crate::geometry::{GdkRectangle, PixelRect};
use crate::image::Image;
use crate::widget_layout::{WidgetAxisSize, WidgetLayoutDirection};

/// Raw finite Button alignment; GTK's direct setter keeps values outside 0..1. Explicit marks a
/// value set by the application, which then overrides the child's own alignment.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ButtonAlignmentSnapshot {
    pub xalign: f32,
    pub yalign: f32,
    pub explicit: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ButtonAlignmentAxis {
    X,
    Y,
}

/// One axis of an accepted alignment write; Y is delivered before X, including equal writes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ButtonAlignmentChange {
    pub axis: ButtonAlignmentAxis,
    pub previous: f32,
    pub current: f32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ButtonAlignmentError {
    NonFinite { axis: ButtonAlignmentAxis },
    Widget(WidgetError),
}

impl std::fmt::Display for ButtonAlignmentError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NonFinite { axis } => {
                write!(formatter, "Button {axis:?} alignment is not finite")
            }
            Self::Widget(source) => std::fmt::Display::fmt(source, formatter),
        }
    }
}

impl std::error::Error for ButtonAlignmentError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(source) => Some(source),
            Self::NonFinite { .. } => None,
        }
    }
}

/// Raw/display caption and mnemonic metadata; underline positions are display scalar indices,
/// not bytes or graphemes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ButtonCaptionSnapshot {
    pub label: String,
    pub text: String,
    pub use_underline: bool,
    pub underline_positions: Vec<usize>,
    pub mnemonic: Option<char>,
    pub mnemonic_keyval: u32,
}

/// GTK3 relief selector: Half is deprecated input resolving to Normal; None and Normal reflect
/// presence/absence of the owned CSS flat class.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ButtonRelief {
    Normal,
    Half,
    None,
}

impl ButtonRelief {
    pub const fn effective(self) -> Self {
        match self {
            Self::Half => Self::Normal,
            relief => relief,
        }
    }

    pub const fn is_flat(self) -> bool {
        matches!(self, Self::None)
    }
}

/// Accepted relief write. GTK compares the getter with the selector before normalizing Half,
/// so Half on a Normal button still notifies; revision advances only with the effective value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ButtonReliefChange {
    pub requested: ButtonRelief,
    pub previous: ButtonRelief,
    pub current: ButtonRelief,
    pub previous_revision: u64,
    pub revision: u64,
}

pub const DEFAULT_BUTTON_IMAGE_SPACING: u32 = 2;
pub(super) const BUTTON_IMAGE_SPACING_STYLE_PROPERTY: &str = "image-spacing";
pub const BUTTON_ACTIVATION_MILLISECONDS: u64 = 250;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ButtonImagePosition {
    #[default]
    Left,
    Right,
    Top,
    Bottom,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ButtonContentChangeKind {
    Image,
    ImageContent,
    ImagePosition,
    AlwaysShowImage,
    DesktopShowImages,
    CaptionVisibility,
    Spacing,
    Caption,
    Alignment,
    Destroyed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ButtonContentChange {
    pub kind: ButtonContentChangeKind,
}

#[derive(Debug)]
pub enum ButtonContentError {
    Widget(WidgetError),
    Box(crate::widget_box::WidgetBoxError),
    Image(crate::image::ImageError),
    SizeOverflow,
    StaleCapture,
    UnsupportedCaptionWidget,
}

impl std::fmt::Display for ButtonContentError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "button content operation rejected: {self:?}")
    }
}

impl std::error::Error for ButtonContentError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(error) => Some(error),
            Self::Box(error) => Some(error),
            _ => None,
        }
    }
}

impl From<WidgetError> for ButtonContentError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<crate::image::ImageError> for ButtonContentError {
    fn from(error: crate::image::ImageError) -> Self {
        Self::Image(error)
    }
}

/// Caption and pixel content in caller coordinates, excluding CSS chrome, shaping and native
/// settings. Non-Image slot bodies paint through their class, not the raster path.
#[derive(Clone)]
pub struct ButtonContentSnapshot {
    pub caption: Rc<ButtonCaptionSnapshot>,
    pub caption_visible: bool,
    pub caption_is_widget: bool,
    pub image: Option<Rc<crate::image::ImageSnapshot>>,
    pub image_is_widget: bool,
    pub image_visible: bool,
    pub image_position: ButtonImagePosition,
    pub always_show_image: bool,
    pub desktop_show_images: bool,
    pub spacing: u32,
    pub alignment: ButtonAlignmentSnapshot,
    pub visible: bool,
}

/// Worker-safe content policy and immutable raster, holding no widget, Rc or callback.
#[derive(Clone, Debug)]
pub struct ButtonContentPaintSnapshot {
    pub caption_visible: bool,
    pub caption_is_widget: bool,
    pub image: Option<std::sync::Arc<crate::image::ImageSnapshot>>,
    pub image_is_widget: bool,
    pub image_visible: bool,
    pub image_position: ButtonImagePosition,
    pub always_show_image: bool,
    pub desktop_show_images: bool,
    pub spacing: u32,
    pub alignment: ButtonAlignmentSnapshot,
    pub visible: bool,
}

impl PartialEq for ButtonContentPaintSnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.caption_visible == other.caption_visible
            && self.caption_is_widget == other.caption_is_widget
            && self.image_is_widget == other.image_is_widget
            && self.image_visible == other.image_visible
            && self.image_position == other.image_position
            && self.always_show_image == other.always_show_image
            && self.desktop_show_images == other.desktop_show_images
            && self.spacing == other.spacing
            && self.alignment == other.alignment
            && self.visible == other.visible
            && match (&self.image, &other.image) {
                (None, None) => true,
                (Some(left), Some(right)) => {
                    left.origin == right.origin
                        && left.pixel_size == right.pixel_size
                        && left.horizontal_alignment == right.horizontal_alignment
                        && left.vertical_alignment == right.vertical_alignment
                        && left.horizontal_padding == right.horizontal_padding
                        && left.vertical_padding == right.vertical_padding
                        && match (left.storage.pixels(), right.storage.pixels()) {
                            (None, None) => true,
                            (Some(left), Some(right)) => std::sync::Arc::ptr_eq(left, right),
                            _ => false,
                        }
                }
                _ => false,
            }
    }
}

impl ButtonContentSnapshot {
    pub fn to_paint_snapshot(&self) -> ButtonContentPaintSnapshot {
        ButtonContentPaintSnapshot {
            caption_visible: self.caption_visible,
            caption_is_widget: self.caption_is_widget,
            image: self
                .image
                .as_ref()
                .map(|image| std::sync::Arc::new((**image).clone())),
            image_is_widget: self.image_is_widget,
            image_visible: self.image_visible,
            image_position: self.image_position,
            always_show_image: self.always_show_image,
            desktop_show_images: self.desktop_show_images,
            spacing: self.spacing,
            alignment: self.alignment,
            visible: self.visible,
        }
    }
}

/// Places caption and image at natural size inside bounds; slots may exceed their allocation.
/// Left/right follow the resolved direction and the caption gap applies only when it is shown.
pub(crate) fn content_geometry(
    bounds: PixelRect,
    caption: BoxMeasurement,
    image: Option<BoxMeasurement>,
    caption_visible: bool,
    position: ButtonImagePosition,
    spacing: u32,
    alignment: (f32, f32),
    direction: WidgetLayoutDirection,
) -> Result<(Option<PixelRect>, Option<PixelRect>), crate::geometry::GeometryError> {
    let spacing = if caption_visible { spacing } else { 0 };
    let caption_size = if caption_visible {
        (caption.horizontal.natural(), caption.vertical.natural())
    } else {
        (0, 0)
    };
    let image_size = image.map(|image| (image.horizontal.natural(), image.vertical.natural()));
    let horizontal = matches!(
        position,
        ButtonImagePosition::Left | ButtonImagePosition::Right
    );
    let (width, height) = match image_size {
        None => caption_size,
        Some((image_width, image_height)) if horizontal => (
            caption_size
                .0
                .saturating_add(image_width)
                .saturating_add(spacing),
            caption_size.1.max(image_height),
        ),
        Some((image_width, image_height)) => (
            caption_size.0.max(image_width),
            caption_size
                .1
                .saturating_add(image_height)
                .saturating_add(spacing),
        ),
    };
    let rtl = direction == WidgetLayoutDirection::RightToLeft;
    let fraction = |value: f32| f64::from(value.clamp(0.0, 1.0));
    let xalign = if rtl {
        1.0 - fraction(alignment.0)
    } else {
        fraction(alignment.0)
    };
    let offset = |available: u32, extent: u32, alignment: f64| {
        ((f64::from(available) - f64::from(extent)) * alignment).floor() as i64
    };
    let x = bounds.x() + offset(bounds.width(), width, xalign);
    let y = bounds.y() + offset(bounds.height(), height, fraction(alignment.1));
    let mut caption_origin = (x, y);
    let mut image_origin = (x, y);
    if let Some((image_width, image_height)) = image_size {
        let leading = matches!(
            position,
            ButtonImagePosition::Left | ButtonImagePosition::Top
        ) ^ (horizontal && rtl);
        let centered =
            |origin: i64, extent: u32, size: u32| origin + i64::from((extent - size) / 2);
        if horizontal {
            image_origin.1 = centered(y, height, image_height);
            caption_origin.1 = centered(y, height, caption_size.1);
            if leading {
                caption_origin.0 = x + i64::from(image_width) + i64::from(spacing);
            } else {
                image_origin.0 = x + i64::from(caption_size.0) + i64::from(spacing);
            }
        } else {
            image_origin.0 = centered(x, width, image_width);
            caption_origin.0 = centered(x, width, caption_size.0);
            if leading {
                caption_origin.1 = y + i64::from(image_height) + i64::from(spacing);
            } else {
                image_origin.1 = y + i64::from(caption_size.1) + i64::from(spacing);
            }
        }
    }
    let caption = caption_visible
        .then(|| {
            PixelRect::new(
                caption_origin.0,
                caption_origin.1,
                caption_size.0,
                caption_size.1,
            )
        })
        .transpose()?;
    let image = image_size
        .map(|(width, height)| PixelRect::new(image_origin.0, image_origin.1, width, height))
        .transpose()?;
    Ok((caption, image))
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum ButtonAction {
    Activate,
    Enter,
    Leave,
    Pressed,
    Released,
}

struct ButtonActionSignal {
    ordinary: Signal<()>,
    after: Signal<()>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ButtonInteraction {
    pub inside: bool,
    pub pressed: bool,
    pub activation_deadline: Option<u64>,
    pub clock_milliseconds: u64,
}

impl ButtonInteraction {
    pub fn paint_active(self) -> bool {
        self.pressed && (self.inside || self.activation_deadline.is_some())
    }
}

#[derive(Clone, Debug)]
pub struct ButtonPropertyNotification {
    pub name: &'static str,
}

#[derive(Clone)]
pub enum ButtonPropertyValue {
    String(String),
    NullableString(Option<String>),
    ActionTarget(Option<crate::action::WidgetActionTarget>),
    Bool(bool),
    Fraction(f32),
    Image(Option<Image>),
    ImageWidget(Option<OwnedWidget>),
    ImagePosition(ButtonImagePosition),
    Relief(ButtonRelief),
}

#[derive(Debug)]
pub enum ButtonPropertyError {
    Widget(WidgetError),
    Alignment(ButtonAlignmentError),
    Stock(ButtonStockError),
    WrongValue,
}

impl std::fmt::Display for ButtonPropertyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "button property: {self:?}")
    }
}

impl std::error::Error for ButtonPropertyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(error) => Some(error),
            Self::Stock(error) => Some(error),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub enum ButtonStockError {
    Widget(WidgetError),
    Image(crate::image::ImageError),
}

impl From<WidgetError> for ButtonStockError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl std::fmt::Display for ButtonStockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "button stock content: {self:?}")
    }
}

impl std::error::Error for ButtonStockError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(error) => Some(error),
            Self::Image(error) => Some(error),
        }
    }
}

// Content construction failures in foreign widget types surface as an unavailable hierarchy.
fn content_error<E>(_: E) -> WidgetError {
    WidgetError::HierarchyUnavailable
}

fn class_error(error: impl std::error::Error + 'static) -> WidgetClassError {
    WidgetClassError::Drawing(Box::new(error))
}

fn is_shown(widget: &WidgetState) -> bool {
    widget.is_visible() && widget.is_child_visible() && !widget.is_destroyed()
}

fn remove_from_container(object: &OwnedWidget) -> Result<(), WidgetError> {
    let _ = object.remove_from_parent();
    if object.widget_state().has_container_parent() {
        return Err(WidgetError::AlreadyParented);
    }
    Ok(())
}

#[derive(Clone)]
struct ButtonStockServices {
    registry: crate::icon_set::StockRegistry,
    provider: Option<Rc<dyn crate::image::ImageIconProvider>>,
}

enum ButtonActivationSource {
    Loop(crate::context::MainLoop, crate::context::MainSourceId),
    // Held only for its drop, which removes the timeout.
    Timer {
        _timer: crate::context::RuntimeTimer,
    },
}

impl Drop for ButtonActivationSource {
    fn drop(&mut self) {
        if let Self::Loop(main_loop, id) = self {
            main_loop.source_remove(*id);
        }
    }
}

pub(super) struct ButtonDeviceGrab {
    group: crate::window_group::WeakWindowGroup,
    id: OwnerId,
    pub(super) device: crate::gdk_device::GdkDevice,
}

impl Drop for ButtonDeviceGrab {
    fn drop(&mut self) {
        if let Some(group) = self.group.upgrade() {
            group.remove_owned_device_grab(self.id, &self.device);
        }
    }
}

const BUTTON_NATIVE_CORE_EVENTS: crate::gdk_event::GdkEventMask =
    crate::gdk_event::GdkEventMask::BUTTON_PRESS
        .union(crate::gdk_event::GdkEventMask::BUTTON_RELEASE)
        .union(crate::gdk_event::GdkEventMask::ENTER_NOTIFY)
        .union(crate::gdk_event::GdkEventMask::LEAVE_NOTIFY);

pub(super) struct ButtonEventWindow {
    window: crate::gdk_window::GdkWindow,
}

impl Drop for ButtonEventWindow {
    fn drop(&mut self) {
        let _ = self.window.destroy_queued();
    }
}

pub(super) struct WidgetNativeTask {
    pub(super) context: crate::context::WeakMainContext,
    pub(super) id: crate::context::TaskId,
}

impl WidgetNativeTask {
    pub(super) fn cancel(self) -> bool {
        self.context
            .upgrade()
            .is_some_and(|context| context.cancel(self.id))
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ButtonCaptionKind {
    Label,
    Accelerator,
}

struct ButtonCaptionChild {
    owner: OwnerId,
    label: Label,
    object: OwnedWidget,
    content: HandlerId,
    base: HandlerId,
}

impl Drop for ButtonCaptionChild {
    fn drop(&mut self) {
        self.label.disconnect_changed(self.content);
        let widget = self.object.widget_state();
        widget.disconnect_changed(self.base);
        widget.release_container_parent(self.owner);
        self.label.clear_mnemonic_registration();
    }
}

struct ButtonImageChild {
    owner: OwnerId,
    image: Option<Image>,
    object: OwnedWidget,
    content: Option<HandlerId>,
    base: HandlerId,
}

impl Drop for ButtonImageChild {
    fn drop(&mut self) {
        if let (Some(handler), Some(image)) = (self.content, self.image.as_ref()) {
            image.disconnect_property_notify(handler);
        }
        let widget = self.object.widget_state();
        widget.disconnect_changed(self.base);
        widget.release_container_parent(self.owner);
    }
}

struct ButtonCustomChild {
    owner: OwnerId,
    object: OwnedWidget,
    handler: HandlerId,
}

impl Drop for ButtonCustomChild {
    fn drop(&mut self) {
        let widget = self.object.widget_state();
        widget.disconnect_changed(self.handler);
        widget.release_container_parent(self.owner);
    }
}

// Managed image content is a real Alignment holding a Box; a retired root may stay owned by
// the application, so reconstruction first detaches the current image from it.
struct ButtonContentTree {
    owner: OwnerId,
    root: crate::alignment::Alignment,
    object: OwnedWidget,
    content_box: crate::widget_box::WidgetBox,
    root_handler: HandlerId,
    box_handler: HandlerId,
}

impl Drop for ButtonContentTree {
    fn drop(&mut self) {
        let root = self.root.widget();
        root.disconnect_changed(self.root_handler);
        root.release_container_parent(self.owner);
        self.content_box.disconnect_changed(self.box_handler);
    }
}

pub(super) struct ButtonInner {
    text: TextState,
    label_present: Cell<bool>,
    use_underline: Cell<bool>,
    use_stock: Cell<bool>,
    stock_services: RefCell<ButtonStockServices>,
    stock_image: RefCell<Option<WeakWidgetState>>,
    caption_kind: Cell<ButtonCaptionKind>,
    caption: RefCell<Option<ButtonCaptionChild>>,
    custom_child: RefCell<Option<ButtonCustomChild>>,
    content_tree: RefCell<Option<Rc<ButtonContentTree>>>,
    content_build: Cell<bool>,
    content_allowed: Cell<bool>,
    child_owner: OwnerId,
    image: RefCell<Option<ButtonImageChild>>,
    image_position: Cell<ButtonImagePosition>,
    always_show_image: Cell<bool>,
    desktop_show_images: Cell<bool>,
    caption_visible: Cell<bool>,
    image_spacing: Cell<u32>,
    image_spacing_override: Cell<Option<u32>>,
    content_changed: Signal<ButtonContentChange>,
    use_underline_changed: Signal<PropertyChange<bool>>,
    clicked: Signal<()>,
    clicked_after: Signal<()>,
    action_clicked_handler: Cell<Option<HandlerId>>,
    class: RefCell<Option<Rc<dyn ButtonClass>>>,
    xalign: Cell<f32>,
    yalign: Cell<f32>,
    alignment_set: Cell<bool>,
    alignment_changed: Signal<ButtonAlignmentChange>,
    relief_changed: Signal<ButtonReliefChange>,
    relief_revision: Cell<u64>,
    interaction: Cell<ButtonInteraction>,
    activation_loop: RefCell<Option<crate::context::MainLoop>>,
    activation_source: RefCell<Option<ButtonActivationSource>>,
    pub(super) activation_grab: RefCell<Option<ButtonDeviceGrab>>,
    key_device: RefCell<Option<crate::gdk_device::GdkDevice>>,
    builtin_input: Cell<bool>,
    pub(super) pointer_owned: Cell<bool>,
    actions: BTreeMap<ButtonAction, ButtonActionSignal>,
    action_emissions: RefCell<Vec<(ButtonAction, Rc<Cell<bool>>)>>,
    pub(super) native_event_window: RefCell<Option<ButtonEventWindow>>,
    native_task: RefCell<Option<WidgetNativeTask>>,
}

impl Drop for ButtonInner {
    fn drop(&mut self) {
        if let Some(task) = self.native_task.get_mut().take() {
            task.cancel();
        }
        if let Some(event) = self.native_event_window.get_mut().take() {
            let widget = &self.text.widget;
            if !widget.is_destroyed() && widget.owns_registered_window(&event.window) {
                let _ = widget.unregister_window(&event.window);
            }
        }
    }
}

/// Button with literal raw label storage and optional mnemonic interpretation; clicks need eligible
/// concrete ancestry. Class action handlers run before ordinary and after handlers.
#[derive(Clone)]
pub struct Button {
    pub(super) inner: Rc<ButtonInner>,
}

pub trait ButtonClass {
    fn clicked(&self, _button: &Button) {}

    fn activate(&self, button: &Button) {
        let _ = button.begin_activation();
    }

    fn enter(&self, button: &Button) {
        let _ = button.widget().queue_draw();
    }

    fn leave(&self, button: &Button) {
        let _ = button.widget().queue_draw();
    }

    fn pressed(&self, button: &Button) {
        button.pressed_default();
    }

    fn released(&self, button: &Button) {
        let _ = button.released_default();
    }
}

#[derive(Clone)]
pub struct WeakButton {
    pub(super) inner: Weak<ButtonInner>,
}

impl WeakButton {
    pub fn upgrade(&self) -> Option<Button> {
        self.inner.upgrade().map(|inner| Button { inner })
    }
}

impl Button {
    /// Own a literal label and construct hidden, sensitive, live button state.
    pub fn new(label: impl Into<String>) -> Self {
        Self::with_optional_label(Some(label.into()), None)
    }

    pub fn new_empty() -> Self {
        Self::with_optional_label(None, None)
    }

    pub fn new_with_label(label: impl Into<String>) -> Self {
        Self::new(label)
    }

    pub fn new_with_mnemonic(label: impl Into<String>) -> Self {
        let button = Self::new(label);
        button
            .set_use_underline(true)
            .expect("fresh Button mnemonic caption");
        button
    }

    pub fn new_from_icon_name(
        name: Option<&str>,
        size: crate::icon_set::IconSize,
        provider: Rc<dyn crate::image::ImageIconProvider>,
    ) -> Result<Self, crate::image::ImageError> {
        let image = Image::new_from_icon_name(name, size, provider)?;
        let button = Self::new_empty();
        button.set_image(Some(&image))?;
        Ok(button)
    }

    pub fn new_from_stock(stock_id: &str) -> Result<Self, ButtonStockError> {
        let button = Self::new(stock_id);
        button.set_use_stock(true)?;
        button.set_use_underline(true)?;
        Ok(button)
    }

    pub(crate) fn with_widget(label: impl Into<String>, widget: WidgetState) -> Self {
        Self::with_optional_label(Some(label.into()), Some(widget))
    }

    /// A Button body whose builtin Button class is wrapped by a derived class (GtkRadioButton
    /// focus); the wrapper must forward the Button class measurement, allocation and drawing.
    pub(crate) fn with_class_wrapper(
        label: impl Into<String>,
        wrap: impl FnOnce(Rc<dyn WidgetClass>) -> Rc<dyn WidgetClass>,
    ) -> Self {
        Self::construct(Some(label.into()), |weak| {
            WidgetState::with_builtin_class(
                wrap(Rc::new(ButtonWidgetClass(weak))),
                "GtkButton",
                "button",
            )
        })
    }

    fn with_optional_label(label: Option<String>, widget: Option<WidgetState>) -> Self {
        Self::construct(label, |weak| {
            widget.unwrap_or_else(|| {
                WidgetState::with_builtin_class(
                    Rc::new(ButtonWidgetClass(weak)),
                    "GtkButton",
                    "button",
                )
            })
        })
    }

    fn construct(
        label: Option<String>,
        widget: impl FnOnce(Weak<ButtonInner>) -> WidgetState,
    ) -> Self {
        let label_present = label.is_some();
        let action = || ButtonActionSignal {
            ordinary: Signal::new(),
            after: Signal::new(),
        };
        let inner = Rc::new_cyclic(|weak: &Weak<ButtonInner>| ButtonInner {
            text: TextState {
                widget: widget(weak.clone()),
                text: RefCell::new(label.unwrap_or_default()),
                changed: Signal::new(),
            },
            label_present: Cell::new(label_present),
            use_underline: Cell::new(false),
            use_stock: Cell::new(false),
            stock_services: RefCell::new(ButtonStockServices {
                registry: crate::icon_set::StockRegistry::new(),
                provider: None,
            }),
            stock_image: RefCell::new(None),
            caption_kind: Cell::new(ButtonCaptionKind::Label),
            caption: RefCell::new(None),
            custom_child: RefCell::new(None),
            content_tree: RefCell::new(None),
            content_build: Cell::new(false),
            content_allowed: Cell::new(true),
            child_owner: OwnerId::new(),
            image: RefCell::new(None),
            image_position: Cell::new(ButtonImagePosition::Left),
            always_show_image: Cell::new(false),
            desktop_show_images: Cell::new(false),
            caption_visible: Cell::new(label_present),
            image_spacing: Cell::new(DEFAULT_BUTTON_IMAGE_SPACING),
            image_spacing_override: Cell::new(None),
            content_changed: Signal::new(),
            use_underline_changed: Signal::new(),
            clicked: Signal::new(),
            clicked_after: Signal::new(),
            action_clicked_handler: Cell::new(None),
            class: RefCell::new(None),
            xalign: Cell::new(BUTTON_CENTER_ALIGNMENT),
            yalign: Cell::new(BUTTON_CENTER_ALIGNMENT),
            alignment_set: Cell::new(false),
            alignment_changed: Signal::new(),
            relief_changed: Signal::new(),
            relief_revision: Cell::new(0),
            interaction: Cell::new(ButtonInteraction::default()),
            activation_loop: RefCell::new(None),
            activation_source: RefCell::new(None),
            activation_grab: RefCell::new(None),
            key_device: RefCell::new(None),
            builtin_input: Cell::new(true),
            pointer_owned: Cell::new(false),
            actions: [
                ButtonAction::Activate,
                ButtonAction::Enter,
                ButtonAction::Leave,
                ButtonAction::Pressed,
                ButtonAction::Released,
            ]
            .into_iter()
            .map(|kind| (kind, action()))
            .collect(),
            action_emissions: RefCell::new(Vec::new()),
            native_event_window: RefCell::new(None),
            native_task: RefCell::new(None),
        });
        let button = Self { inner };
        let widget = button.widget();
        widget.inner.receives_default.set(true);
        widget.inner.can_focus.set(true);
        let weak = button.downgrade();
        widget
            .connect_settings_changed(move |_| {
                if let Some(button) = weak.upgrade() {
                    let _ = button.update_image_visibility();
                }
            })
            .expect("fresh Button is live");
        let weak = button.downgrade();
        widget
            .set_owned_body_capture(move || weak.upgrade().map(OwnedWidget::new))
            .expect("fresh Button is live");
        *widget.inner.styling.button.borrow_mut() = Some(button.downgrade());
        widget.set_button_action_routing(true);
        widget.install_button_subtype_metadata(ButtonSubtype::Button);
        let weak = button.downgrade();
        widget
            .connect_style_updated(move |_| {
                if let Some(button) = weak.upgrade() {
                    button.refresh_style_image_spacing();
                }
            })
            .expect("fresh Button is live");
        let weak = button.downgrade();
        widget
            .set_class_activation_callback(Some(Rc::new(move || {
                let Some(button) = weak.upgrade() else {
                    return Ok(false);
                };
                button.emit_action(ButtonAction::Activate)?;
                Ok(true)
            })))
            .expect("fresh Button is live");
        let weak = button.downgrade();
        widget
            .connect_changed(move |change| {
                if let Some(button) = weak.upgrade() {
                    button.widget_changed(change);
                }
            })
            .expect("fresh Button is live");
        if label_present {
            button
                .install_caption_child()
                .expect("fresh Button caption child");
        }
        button
    }

    // Hiding, desensitizing or destroying cancels activation; destruction also destroys the
    // owned content children after their records are retired.
    fn widget_changed(&self, change: &WidgetChange) {
        if matches!(
            change,
            WidgetChange::Destroyed
                | WidgetChange::Visible(PropertyChange { current: false, .. })
                | WidgetChange::ChildVisible(PropertyChange { current: false, .. })
                | WidgetChange::Sensitive(PropertyChange { current: false, .. })
        ) {
            self.cancel_activation();
        }
        if !matches!(change, WidgetChange::Destroyed) {
            return;
        }
        if let Some(task) = self.inner.native_task.take() {
            task.cancel();
        }
        drop(self.inner.native_event_window.take());
        self.inner.interaction.set(ButtonInteraction::default());
        let caption = self.inner.caption.take();
        let custom = self.inner.custom_child.take();
        let tree = self.inner.content_tree.take();
        let image = self.inner.image.take();
        let objects: Vec<OwnedWidget> = [
            caption.as_ref().map(|child| child.object.clone()),
            custom.as_ref().map(|child| child.object.clone()),
            tree.as_ref().map(|tree| tree.object.clone()),
            image.as_ref().map(|child| child.object.clone()),
        ]
        .into_iter()
        .flatten()
        .collect();
        drop((caption, custom, tree, image));
        for object in objects {
            object.widget_state().destroy();
        }
        self.content_changed(ButtonContentChangeKind::Destroyed);
    }

    pub fn widget(&self) -> &WidgetState {
        &self.inner.text.widget
    }

    pub fn downgrade(&self) -> WeakButton {
        WeakButton {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn label(&self) -> String {
        self.inner.text.get()
    }

    pub fn label_option(&self) -> Option<String> {
        self.inner.label_present.get().then(|| self.label())
    }

    pub fn use_underline(&self) -> bool {
        self.inner.use_underline.get()
    }

    /// Parsed caption using Label underscore and key-symbol rules; no callbacks run.
    pub fn capture_caption(&self) -> ButtonCaptionSnapshot {
        if let Some(label) = self.caption_label() {
            let source = label.snapshot();
            return ButtonCaptionSnapshot {
                label: self.label(),
                text: source.text.to_string(),
                use_underline: source.use_underline,
                underline_positions: source.underline_positions.to_vec(),
                mnemonic: source.mnemonic,
                mnemonic_keyval: source.mnemonic_keyval,
            };
        }
        let label = self.label();
        let use_underline = self.use_underline();
        let (text, underline_positions, mnemonic) = label_parse(&label, use_underline);
        let mnemonic_keyval = mnemonic
            .map(|character| {
                crate::keysym::lower_keyval(crate::keysym::unicode_to_keyval(character))
            })
            .unwrap_or(crate::keysym::KEYVAL_VOID_SYMBOL);
        ButtonCaptionSnapshot {
            label,
            text,
            use_underline,
            underline_positions,
            mnemonic,
            mnemonic_keyval,
        }
    }

    /// Changed-only commit; the caption is rebuilt before the notify and the observers run.
    pub fn set_use_underline(&self, enabled: bool) -> Result<(), WidgetError> {
        self.widget().ensure_live()?;
        let previous = self.use_underline();
        if previous == enabled {
            return Ok(());
        }
        self.inner.use_underline.set(enabled);
        self.install_caption_child()?;
        self.content_changed(ButtonContentChangeKind::Caption);
        self.widget().notify_property("use-underline");
        self.inner.use_underline_changed.emit(&PropertyChange {
            previous,
            current: enabled,
        });
        Ok(())
    }

    pub fn connect_use_underline_changed(
        &self,
        callback: impl Fn(&PropertyChange<bool>) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.widget()
            .connect_live(&self.inner.use_underline_changed, callback)
    }

    pub fn disconnect_use_underline_changed(&self, id: HandlerId) -> bool {
        self.inner.use_underline_changed.disconnect(id)
    }

    pub fn focus_on_click(&self) -> bool {
        self.widget().focus_on_click()
    }

    pub fn set_focus_on_click(&self, focus_on_click: bool) -> Result<(), WidgetError> {
        self.widget().set_focus_on_click(focus_on_click)?;
        Ok(())
    }

    pub fn relief(&self) -> ButtonRelief {
        match self.widget().get_style_context() {
            Ok(context) if context.has_class(crate::css::BUTTON_FLAT_CLASS) => ButtonRelief::None,
            _ => ButtonRelief::Normal,
        }
    }

    /// An effective change advances the checked relief revision before the style class and
    /// every callback see it; an exhausted revision refuses the change before any mutation.
    pub fn set_relief(&self, requested: ButtonRelief) -> Result<(), WidgetError> {
        let context = self.widget().get_style_context().map_err(content_error)?;
        let previous = self.relief();
        if previous == requested {
            return Ok(());
        }
        let previous_revision = self.relief_revision();
        let revision = if requested.effective() == previous {
            previous_revision
        } else {
            previous_revision
                .checked_add(1)
                .ok_or(WidgetError::RevisionExhausted)?
        };
        self.inner.relief_revision.set(revision);
        if requested.is_flat() {
            context
                .add_class(crate::css::BUTTON_FLAT_CLASS)
                .map_err(content_error)?;
        } else {
            context.remove_class(crate::css::BUTTON_FLAT_CLASS);
        }
        self.widget().notify_property("relief");
        self.inner.relief_changed.emit(&ButtonReliefChange {
            requested,
            previous,
            current: requested.effective(),
            previous_revision,
            revision,
        });
        Ok(())
    }

    /// Checked revision of the effective relief; zero by default.
    pub fn relief_revision(&self) -> u64 {
        self.inner.relief_revision.get()
    }

    /// Continue the relief revision from a value persisted elsewhere; it may only move forward.
    /// Returns whether it was accepted.
    pub fn continue_relief_revisions(&self, from: u64) -> bool {
        if from < self.inner.relief_revision.get() {
            return false;
        }
        self.inner.relief_revision.set(from);
        true
    }

    /// Observes setter notifications, including Half requests preserving Normal; direct CSS class
    /// changes affect getter and paint without notify.
    pub fn connect_relief_changed(
        &self,
        callback: impl Fn(&ButtonReliefChange) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.widget()
            .connect_live(&self.inner.relief_changed, callback)
    }

    pub fn disconnect_relief_changed(&self, id: HandlerId) -> bool {
        self.inner.relief_changed.disconnect(id)
    }

    pub fn alignment_snapshot(&self) -> ButtonAlignmentSnapshot {
        ButtonAlignmentSnapshot {
            xalign: self.inner.xalign.get(),
            yalign: self.inner.yalign.get(),
            explicit: self.inner.alignment_set.get(),
        }
    }

    pub fn alignment(&self) -> (f32, f32) {
        (self.inner.xalign.get(), self.inner.yalign.get())
    }

    pub fn xalign(&self) -> f32 {
        self.inner.xalign.get()
    }

    pub fn yalign(&self) -> f32 {
        self.inner.yalign.get()
    }

    /// Like GTK3's direct setter, keeps both finite values and marks alignment explicit, even for
    /// equal writes. Nonfinite input fails before any commit or callback.
    pub fn set_alignment(&self, xalign: f32, yalign: f32) -> Result<(), ButtonAlignmentError> {
        self.widget()
            .ensure_live()
            .map_err(ButtonAlignmentError::Widget)?;
        for (axis, value) in [
            (ButtonAlignmentAxis::X, xalign),
            (ButtonAlignmentAxis::Y, yalign),
        ] {
            if !value.is_finite() {
                return Err(ButtonAlignmentError::NonFinite { axis });
            }
        }
        let (previous_x, previous_y) = self.alignment();
        self.inner.xalign.set(xalign);
        self.inner.yalign.set(yalign);
        self.inner.alignment_set.set(true);
        if let Some(child) = self.get_child() {
            self.apply_child_alignment(&child)
                .map_err(ButtonAlignmentError::Widget)?;
        }
        self.content_changed(ButtonContentChangeKind::Alignment);
        // gtk_button_set_alignment notifies xalign then yalign inside its own freeze, so the
        // queue emits yalign first.
        let freeze = self.widget().freeze_property_notify();
        self.widget().notify_property("xalign");
        self.widget().notify_property("yalign");
        drop(freeze);
        self.inner.alignment_changed.emit(&ButtonAlignmentChange {
            axis: ButtonAlignmentAxis::Y,
            previous: previous_y,
            current: yalign,
        });
        self.inner.alignment_changed.emit(&ButtonAlignmentChange {
            axis: ButtonAlignmentAxis::X,
            previous: previous_x,
            current: xalign,
        });
        Ok(())
    }

    /// Property-domain setters clamp a finite supplied axis to 0..1 before the
    /// same paired commit/notification path, preserving the other raw axis.
    pub fn set_xalign(&self, xalign: f32) -> Result<(), ButtonAlignmentError> {
        let xalign = if xalign.is_finite() {
            xalign.clamp(0.0, 1.0)
        } else {
            xalign
        };
        self.set_alignment(xalign, self.yalign())
    }

    pub fn set_yalign(&self, yalign: f32) -> Result<(), ButtonAlignmentError> {
        let yalign = if yalign.is_finite() {
            yalign.clamp(0.0, 1.0)
        } else {
            yalign
        };
        self.set_alignment(self.xalign(), yalign)
    }

    pub fn connect_alignment_changed(
        &self,
        callback: impl Fn(&ButtonAlignmentChange) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.widget()
            .connect_live(&self.inner.alignment_changed, callback)
    }

    pub fn disconnect_alignment_changed(&self, id: HandlerId) -> bool {
        self.inner.alignment_changed.disconnect(id)
    }

    /// Every accepted write rebuilds content and notifies, including an equal label; raw text
    /// commits before child callbacks.
    pub fn set_label(&self, label: impl Into<String>) -> Result<(), WidgetError> {
        self.set_label_value(Some(label.into()))
    }

    pub fn set_label_option(&self, label: Option<&str>) -> Result<(), WidgetError> {
        self.set_label_value(label.map(str::to_owned))
    }

    fn set_label_value(&self, label: Option<String>) -> Result<(), WidgetError> {
        self.widget().ensure_live()?;
        if label.is_some() && !self.inner.content_allowed.get() {
            return Err(WidgetError::HierarchyUnavailable);
        }
        self.inner.label_present.set(label.is_some());
        let current = label.unwrap_or_default();
        let previous = self.inner.text.text.replace(current.clone());
        self.install_caption_child()?;
        self.content_changed(ButtonContentChangeKind::Caption);
        self.widget().notify_property("label");
        self.inner
            .text
            .changed
            .emit(&PropertyChange { previous, current });
        Ok(())
    }

    pub fn connect_label_changed(
        &self,
        callback: impl Fn(&PropertyChange<String>) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.widget()
            .connect_live(&self.inner.text.changed, callback)
    }

    pub fn disconnect_label_changed(&self, id: HandlerId) -> bool {
        self.inner.text.changed.disconnect(id)
    }

    pub fn connect_clicked(
        &self,
        callback: impl Fn(&()) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.widget().connect_live(&self.inner.clicked, callback)
    }

    pub fn connect_clicked_after(
        &self,
        callback: impl Fn(&()) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.widget()
            .connect_live(&self.inner.clicked_after, callback)
    }

    pub fn disconnect_clicked(&self, id: HandlerId) -> bool {
        self.inner.clicked.disconnect(id) || self.inner.clicked_after.disconnect(id)
    }

    // A bound action runs after ordinary clicked handlers, then the related action.
    pub(crate) fn configure_action_clicked(&self, enabled: bool) {
        if let Some(handler) = self.inner.action_clicked_handler.take() {
            self.inner.clicked_after.disconnect(handler);
        }
        if enabled {
            let weak = self.downgrade();
            let handler = self.inner.clicked_after.connect(move |_| {
                let Some(button) = weak.upgrade() else {
                    return;
                };
                if !button.widget().is_destroyed() {
                    let _ = button.widget().activate_bound_action();
                }
                if !button.widget().is_destroyed() {
                    button.widget().activate_related_action();
                }
            });
            self.inner.action_clicked_handler.set(Some(handler));
        }
    }

    /// Emit one click after checking live visible/child-visible/sensitive ancestry.
    pub fn activate(&self) -> Result<(), WidgetError> {
        self.widget().ensure_interactive()?;
        self.clicked()
    }

    /// Emit an explicit application click: class handler, ordinary, then after handlers, each
    /// over the membership present when the emission started.
    pub fn clicked(&self) -> Result<(), WidgetError> {
        self.widget().ensure_live()?;
        let normal = self.inner.clicked.snapshot_ids();
        let after = self.inner.clicked_after.snapshot_ids();
        let class = self.inner.class.borrow().clone();
        if let Some(class) = class {
            class.clicked(self);
        }
        self.inner
            .clicked
            .emit_in(&(), &normal, |_, _| false, || false);
        self.inner
            .clicked_after
            .emit_in(&(), &after, |_, _| false, || false);
        Ok(())
    }

    pub fn set_class(&self, class: Option<Rc<dyn ButtonClass>>) -> Result<(), WidgetError> {
        self.widget().ensure_live()?;
        self.inner.class.replace(class);
        Ok(())
    }

    pub fn connect_property_notify(
        &self,
        callback: impl Fn(&ButtonPropertyNotification) + 'static,
    ) -> HandlerId {
        self.widget()
            .connect_notify_details(&BUTTON_NOTIFY_DETAILS, move |event| {
                callback(&ButtonPropertyNotification { name: event.name })
            })
    }

    pub fn disconnect_property_notify(&self, handler: HandlerId) -> bool {
        self.widget().disconnect_notify(handler)
    }

    pub fn property(&self, name: &str) -> Option<ButtonPropertyValue> {
        Some(match name {
            "action-name" => ButtonPropertyValue::NullableString(self.widget().get_action_name()),
            "action-target" => {
                ButtonPropertyValue::ActionTarget(self.widget().get_action_target_value())
            }
            "label" => ButtonPropertyValue::NullableString(self.label_option()),
            "use-underline" => ButtonPropertyValue::Bool(self.use_underline()),
            "use-stock" => ButtonPropertyValue::Bool(self.get_use_stock()),
            "image" => match (self.image(), self.image_widget()) {
                (Some(image), _) => ButtonPropertyValue::Image(Some(image)),
                (None, Some(image)) => ButtonPropertyValue::ImageWidget(Some(image)),
                (None, None) => ButtonPropertyValue::Image(None),
            },
            "image-position" => ButtonPropertyValue::ImagePosition(self.image_position()),
            "always-show-image" => ButtonPropertyValue::Bool(self.always_show_image()),
            "relief" => ButtonPropertyValue::Relief(self.relief()),
            "xalign" => ButtonPropertyValue::Fraction(self.xalign()),
            "yalign" => ButtonPropertyValue::Fraction(self.yalign()),
            _ => return None,
        })
    }

    /// Applies one property with property notifications frozen until it finishes.
    pub fn set_property(
        &self,
        name: &str,
        value: ButtonPropertyValue,
    ) -> Result<(), ButtonPropertyError> {
        let freeze = self.widget().freeze_property_notify();
        let result = self.apply_property(name, value);
        drop(freeze);
        result
    }

    fn apply_property(
        &self,
        name: &str,
        value: ButtonPropertyValue,
    ) -> Result<(), ButtonPropertyError> {
        use ButtonPropertyValue as V;
        let widget = ButtonPropertyError::Widget;
        match (name, value) {
            ("action-name", V::NullableString(value)) => {
                self.widget()
                    .set_action_name(value.as_deref())
                    .map_err(widget)?;
                self.widget().notify_property("action-name");
            }
            ("action-name", V::String(value)) => {
                self.widget()
                    .set_action_name(Some(&value))
                    .map_err(widget)?;
                self.widget().notify_property("action-name");
            }
            ("action-target", V::ActionTarget(value)) => {
                self.widget()
                    .set_action_target_value(value)
                    .map_err(widget)?;
                self.widget().notify_property("action-target");
            }
            ("label", V::String(value)) => self.set_label(value).map_err(widget)?,
            ("label", V::NullableString(value)) => self.set_label_value(value).map_err(widget)?,
            ("use-stock", V::Bool(value)) => self
                .set_use_stock(value)
                .map_err(ButtonPropertyError::Stock)?,
            ("use-underline", V::Bool(value)) => self.set_use_underline(value).map_err(widget)?,
            ("image", V::ImageWidget(value)) => {
                self.set_image_widget(value.as_ref()).map_err(widget)?
            }
            ("image", V::Image(value)) => self.set_image(value.as_ref()).map_err(widget)?,
            ("always-show-image", V::Bool(value)) => {
                self.set_always_show_image(value).map_err(widget)?
            }
            ("image-position", V::ImagePosition(value)) => {
                self.set_image_position(value).map_err(widget)?
            }
            ("relief", V::Relief(value)) => self.set_relief(value).map_err(widget)?,
            // GObject refuses a value outside the 0..1 pspec range and changes nothing.
            ("xalign" | "yalign", V::Fraction(value)) if !(0.0..=1.0).contains(&value) => {
                return Err(ButtonPropertyError::WrongValue);
            }
            ("xalign", V::Fraction(value)) => self
                .set_xalign(value)
                .map_err(ButtonPropertyError::Alignment)?,
            ("yalign", V::Fraction(value)) => self
                .set_yalign(value)
                .map_err(ButtonPropertyError::Alignment)?,
            _ => return Err(ButtonPropertyError::WrongValue),
        }
        Ok(())
    }
}

const BUTTON_CROSSING_INFERIOR: u32 = 2;
const BUTTON_INPUT_MODIFIERS: u32 = crate::accelerator::ACCEL_SHIFT
    | crate::accelerator::ACCEL_CONTROL
    | crate::accelerator::ACCEL_ALT
    | crate::accelerator::ACCEL_MOD4
    | crate::accelerator::ACCEL_SUPER
    | crate::accelerator::ACCEL_HYPER
    | crate::accelerator::ACCEL_META;

impl Button {
    pub fn interaction(&self) -> ButtonInteraction {
        self.inner.interaction.get()
    }

    pub(super) fn interaction_changed(&self, state: ButtonInteraction) {
        // A grab elsewhere notifies every button; only one that was pressed changes.
        if self.inner.interaction.replace(state) == state {
            return;
        }
        self.sync_interaction_state_flags(state);
        if !self.widget().is_destroyed() {
            let _ = self.widget().queue_draw();
        }
    }

    fn sync_interaction_state_flags(&self, state: ButtonInteraction) {
        let widget = self.widget();
        if widget.is_destroyed() || widget.menu_item_owner().is_some() {
            return;
        }
        let current = widget.get_state_flags();
        let prelight = state.inside;
        let active = (state.pressed && state.inside) || state.activation_deadline.is_some();
        if prelight != current.contains(WidgetStateFlags::PRELIGHT) {
            let _ = if prelight {
                widget.set_state_flags(WidgetStateFlags::PRELIGHT, false)
            } else {
                widget.unset_state_flags(WidgetStateFlags::PRELIGHT)
            };
        }
        if active != current.contains(WidgetStateFlags::ACTIVE) {
            let _ = if active {
                widget.set_state_flags(WidgetStateFlags::ACTIVE, false)
            } else {
                widget.unset_state_flags(WidgetStateFlags::ACTIVE)
            };
        }
    }

    pub fn pointer_inside(&self, inside: bool) -> Result<(), WidgetError> {
        let mut state = self.interaction();
        if state.inside != inside {
            state.inside = inside;
            self.interaction_changed(state);
        }
        self.emit_action(if inside {
            ButtonAction::Enter
        } else {
            ButtonAction::Leave
        })
    }

    pub fn pressed_default(&self) {
        let mut state = self.interaction();
        if state.activation_deadline.is_none() {
            state.pressed = true;
            self.interaction_changed(state);
        }
    }

    pub fn released_default(&self) -> Result<(), WidgetError> {
        let mut state = self.interaction();
        if !state.pressed {
            return Ok(());
        }
        state.pressed = false;
        let click = state.inside
            && self.widget().is_effectively_sensitive()
            && state.activation_deadline.is_none();
        self.interaction_changed(state);
        if click && !self.widget().is_destroyed() {
            self.clicked()?;
        }
        Ok(())
    }

    // An explicit loop overrides the event runtime's timing service; replacing it cancels the
    // current activation. There is no process-default service.
    pub fn set_activation_main_loop(
        &self,
        main_loop: Option<crate::context::MainLoop>,
    ) -> Result<(), WidgetError> {
        self.widget().ensure_live()?;
        self.cancel_activation();
        self.inner.activation_loop.replace(main_loop);
        self.schedule_native_content();
        Ok(())
    }

    fn cancel_activation(&self) {
        self.inner.pointer_owned.set(false);
        let source = self.inner.activation_source.take();
        let grab = self.inner.activation_grab.take();
        let mut state = self.interaction();
        state.activation_deadline = None;
        state.pressed = false;
        self.inner.interaction.set(state);
        self.sync_interaction_state_flags(state);
        drop((source, grab));
        if !self.widget().is_destroyed() {
            let _ = self.widget().queue_draw();
        }
    }

    pub(super) fn finish_activation(&self, click: bool) {
        if self.interaction().activation_deadline.is_none() {
            return;
        }
        let source = self.inner.activation_source.take();
        let grab = self.inner.activation_grab.take();
        let mut state = self.interaction();
        state.activation_deadline = None;
        state.pressed = false;
        drop((source, grab));
        self.interaction_changed(state);
        if click && !self.widget().is_destroyed() {
            let _ = self.clicked();
        }
    }

    /// GTK keyboard activation: grab the keyboard of the current event and hold the button down
    /// until the timer, a key release or an explicit clock advance finishes it.
    pub fn begin_activation(&self) -> Result<(), WidgetError> {
        self.widget().ensure_live()?;
        if !self.widget().get_realized() || self.interaction().activation_deadline.is_some() {
            return Ok(());
        }
        let result = self.start_activation();
        if result.is_err() {
            self.cancel_activation();
        }
        result
    }

    fn start_activation(&self) -> Result<(), WidgetError> {
        use crate::gdk_device::GdkInputSource;
        let widget = self.widget();
        let runtime = widget.timer_event_runtime()?;
        let device = runtime
            .as_ref()
            .and_then(|runtime| runtime.get_current_event_device())
            .or_else(|| self.inner.key_device.borrow().clone());
        let keyboard = device.and_then(|device| {
            if device.get_source() == GdkInputSource::Keyboard {
                Some(device)
            } else {
                device
                    .get_associated_device()
                    .filter(|device| device.get_source() == GdkInputSource::Keyboard)
            }
        });
        if let Some(device) = keyboard {
            let body = widget
                .capture_owned_body()?
                .ok_or(WidgetError::HierarchyUnavailable)?;
            let group = widget
                .input_window_group()?
                .ok_or(WidgetError::HierarchyUnavailable)?;
            let id = group
                .add_owned_device_grab(&body, &device, true)
                .ok()
                .flatten()
                .ok_or(WidgetError::HierarchyUnavailable)?;
            self.inner.activation_grab.replace(Some(ButtonDeviceGrab {
                group: group.downgrade(),
                id,
                device,
            }));
        }
        let main_loop = self.inner.activation_loop.borrow().clone();
        let weak = self.downgrade();
        let finish = move || {
            if let Some(button) = weak.upgrade() {
                button.finish_activation(true);
            }
        };
        let source = if let Some(main_loop) = main_loop {
            let id = main_loop
                .timeout_add(BUTTON_ACTIVATION_MILLISECONDS, move || {
                    finish();
                    false
                })
                .map_err(content_error)?;
            Some(ButtonActivationSource::Loop(main_loop, id))
        } else if let Some(timing) = runtime
            .as_ref()
            .and_then(|runtime| runtime.timing_service())
            .and_then(|service| service.upgrade())
        {
            let timer = timing
                .timeout(BUTTON_ACTIVATION_MILLISECONDS, finish)
                .map_err(content_error)?;
            Some(ButtonActivationSource::Timer { _timer: timer })
        } else {
            None
        };
        self.inner.activation_source.replace(source);
        let mut state = self.interaction();
        state.activation_deadline = Some(
            state
                .clock_milliseconds
                .saturating_add(BUTTON_ACTIVATION_MILLISECONDS),
        );
        state.pressed = true;
        self.interaction_changed(state);
        Ok(())
    }

    pub fn advance_activation_time(&self, milliseconds: u64) -> Result<(), WidgetError> {
        let mut state = self.interaction();
        if milliseconds < state.clock_milliseconds {
            return Err(WidgetError::HierarchyUnavailable);
        }
        state.clock_milliseconds = milliseconds;
        if state
            .activation_deadline
            .is_some_and(|deadline| milliseconds >= deadline)
        {
            self.inner.interaction.set(state);
            self.finish_activation(true);
        } else {
            self.interaction_changed(state);
        }
        Ok(())
    }

    /// Run the class handler, then ordinary and after handlers over the membership present at
    /// emission start; stop_action ends the innermost emission of that action.
    pub fn emit_action(&self, action: ButtonAction) -> Result<(), WidgetError> {
        self.widget().ensure_live()?;
        let signal = &self.inner.actions[&action];
        let ordinary = signal.ordinary.snapshot_ids();
        let after = signal.after.snapshot_ids();
        let stopped = Rc::new(Cell::new(false));
        self.inner
            .action_emissions
            .borrow_mut()
            .push((action, stopped.clone()));
        self.run_action_class(action);
        for (signal, ids) in [(&signal.ordinary, &ordinary), (&signal.after, &after)] {
            if !stopped.get() {
                signal.emit_in(&(), ids, |_, _| false, || stopped.get());
            }
        }
        self.inner.action_emissions.borrow_mut().pop();
        Ok(())
    }

    fn run_action_class(&self, action: ButtonAction) {
        let class = self.inner.class.borrow().clone();
        let Some(class) = class else {
            match action {
                ButtonAction::Activate => {
                    let _ = self.begin_activation();
                }
                ButtonAction::Pressed => self.pressed_default(),
                ButtonAction::Released => {
                    let _ = self.released_default();
                }
                ButtonAction::Enter | ButtonAction::Leave => {}
            }
            return;
        };
        match action {
            ButtonAction::Activate => class.activate(self),
            ButtonAction::Enter => class.enter(self),
            ButtonAction::Leave => class.leave(self),
            ButtonAction::Pressed => class.pressed(self),
            ButtonAction::Released => class.released(self),
        }
    }

    pub fn enter(&self) -> Result<(), WidgetError> {
        self.emit_action(ButtonAction::Enter)
    }

    pub fn leave(&self) -> Result<(), WidgetError> {
        self.emit_action(ButtonAction::Leave)
    }

    pub fn pressed(&self) -> Result<(), WidgetError> {
        self.emit_action(ButtonAction::Pressed)
    }

    pub fn released(&self) -> Result<(), WidgetError> {
        self.emit_action(ButtonAction::Released)
    }

    pub fn connect_action(
        &self,
        action: ButtonAction,
        callback: impl Fn(&()) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.widget()
            .connect_live(&self.inner.actions[&action].ordinary, callback)
    }

    pub fn connect_action_after(
        &self,
        action: ButtonAction,
        callback: impl Fn(&()) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.widget()
            .connect_live(&self.inner.actions[&action].after, callback)
    }

    pub fn disconnect_action(&self, handler: HandlerId) -> bool {
        self.inner
            .actions
            .values()
            .any(|signal| signal.ordinary.disconnect(handler) || signal.after.disconnect(handler))
    }

    pub fn set_action_handler_blocked(&self, handler: HandlerId, blocked: bool) -> bool {
        self.inner.actions.values().any(|signal| {
            signal.ordinary.set_blocked(handler, blocked)
                || signal.after.set_blocked(handler, blocked)
        })
    }

    pub fn stop_action(&self, action: ButtonAction) -> bool {
        let emissions = self.inner.action_emissions.borrow();
        let active = emissions.iter().rev().find(|(active, _)| *active == action);
        if let Some((_, stopped)) = active {
            stopped.set(true);
        }
        active.is_some()
    }

    // Dispose destroys every handler: clicked handlers still pending in a running emission no
    // longer run once the button is destroyed.
    pub(super) fn retire_action_handlers(&self) {
        self.inner.clicked.disconnect_all();
        self.inner.clicked_after.disconnect_all();
        self.inner.action_clicked_handler.set(None);
        for signal in self.inner.actions.values() {
            signal.ordinary.disconnect_all();
            signal.after.disconnect_all();
        }
    }

    // Composite owners set this before exposing their body. Direct Button
    // actions remain available; physical event defaults belong to the owner.
    pub(crate) fn set_builtin_input_enabled(&self, enabled: bool) {
        self.inner.builtin_input.set(enabled);
    }

    /// Default pointer and keyboard handling; a rejected event is still reported as handled.
    pub(super) fn handle_input(&self, event: &GdkEvent) -> bool {
        if self.widget().is_destroyed() || !self.inner.builtin_input.get() {
            return false;
        }
        self.handle_input_event(event).unwrap_or(true)
    }

    fn window_is_focused_for_input(&self) -> bool {
        if self
            .widget()
            .get_state_flags()
            .contains(WidgetStateFlags::BACKDROP)
        {
            return false;
        }
        self.widget()
            .containing_window()
            .ok()
            .flatten()
            .is_none_or(|window| window.is_focused_for_input())
    }

    fn handle_input_event(&self, event: &GdkEvent) -> Result<bool, WidgetError> {
        let widget = self.widget();
        let primary = event.get_button() == Some(crate::gdk_event::GDK_BUTTON_PRIMARY);
        match event.get_event_type() {
            GdkEventType::ButtonPress if primary => {
                if !self.window_is_focused_for_input() {
                    return Ok(false);
                }
                widget.ensure_interactive()?;
                if widget.focus_on_click() && !widget.has_focus() {
                    widget.grab_focus()?;
                }
                widget.ensure_interactive()?;
                self.inner.pointer_owned.set(true);
                let mut state = self.interaction();
                state.inside = true;
                self.interaction_changed(state);
                self.emit_action(ButtonAction::Pressed)?;
                Ok(true)
            }
            GdkEventType::ButtonRelease if primary && self.inner.pointer_owned.replace(false) => {
                self.track_pointer(event);
                self.emit_action(ButtonAction::Released)?;
                Ok(true)
            }
            GdkEventType::MotionNotify if self.inner.pointer_owned.get() => {
                self.track_pointer(event);
                Ok(true)
            }
            GdkEventType::EnterNotify | GdkEventType::LeaveNotify => {
                let entering = event.get_event_type() == GdkEventType::EnterNotify;
                if entering && !self.window_is_focused_for_input() {
                    return Ok(false);
                }
                if matches!(event.payload(), GdkEventPayload::Crossing { detail, .. } if *detail != BUTTON_CROSSING_INFERIOR)
                {
                    self.pointer_inside(entering)?;
                }
                Ok(false)
            }
            GdkEventType::GrabBroken => {
                self.inner.pointer_owned.set(false);
                let mut state = self.interaction();
                state.pressed = false;
                self.interaction_changed(state);
                Ok(true)
            }
            GdkEventType::KeyPress
                if event.get_state().unwrap_or(0) & BUTTON_INPUT_MODIFIERS == 0
                    && event.get_keyval().is_some_and(|key| {
                        key == crate::keysym::keyval_from_name("space")
                            || key == crate::keysym::keyval_from_name("KP_Space")
                    }) =>
            {
                if !self.window_is_focused_for_input() {
                    return Ok(false);
                }
                widget.ensure_interactive()?;
                let previous = self.inner.key_device.replace(event.get_device());
                let result = self.emit_action(ButtonAction::Activate);
                self.inner.key_device.replace(previous);
                result?;
                Ok(true)
            }
            GdkEventType::KeyRelease if self.interaction().activation_deadline.is_some() => {
                self.finish_activation(true);
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn track_pointer(&self, event: &GdkEvent) {
        if let Some(point) = event.get_coords() {
            let widget = self.widget();
            let mut state = self.interaction();
            state.inside = point.x >= 0.0
                && point.y >= 0.0
                && point.x < f64::from(widget.allocated_width())
                && point.y < f64::from(widget.allocated_height());
            self.interaction_changed(state);
        }
    }
}

impl Button {
    pub fn image(&self) -> Option<Image> {
        self.inner
            .image
            .borrow()
            .as_ref()
            .and_then(|child| child.image.clone())
    }

    // The image slot owns an admitted widget independently of its concrete body; arbitrary bodies
    // paint through their class, never flattened into the raster-only worker API.
    pub fn image_widget(&self) -> Option<OwnedWidget> {
        self.inner
            .image
            .borrow()
            .as_ref()
            .map(|child| child.object.clone())
    }

    pub fn get_image(&self) -> Option<OwnedWidget> {
        self.image_widget()
    }

    pub fn image_position(&self) -> ButtonImagePosition {
        self.inner.image_position.get()
    }

    pub fn always_show_image(&self) -> bool {
        self.inner.always_show_image.get()
    }

    pub fn desktop_show_images(&self) -> bool {
        self.widget()
            .setting_boolean("gtk-button-images", self.inner.desktop_show_images.get())
    }

    pub fn caption_visible(&self) -> bool {
        self.inner.caption_visible.get()
    }

    pub fn image_spacing(&self) -> u32 {
        self.inner.image_spacing.get()
    }

    pub fn image_spacing_override(&self) -> Option<u32> {
        self.inner.image_spacing_override.get()
    }

    fn is_direct_child(&self, widget: &WidgetState) -> bool {
        widget
            .container_parent()
            .is_some_and(|parent| parent.shares_state_with(self.widget()))
    }

    fn owns_image_widget(&self, widget: &WidgetState) -> bool {
        let mut current = widget.container_parent();
        while let Some(parent) = current {
            if parent.shares_state_with(self.widget()) {
                return true;
            }
            current = parent.container_parent();
        }
        false
    }

    /// The bin child plus an image parented directly to the button outside managed content.
    pub(crate) fn owned_image_children(&self) -> Vec<OwnedWidget> {
        let mut children: Vec<OwnedWidget> = self.get_child().into_iter().collect();
        if !self.inner.content_build.get() && self.inner.content_tree.borrow().is_none() {
            if let Some(image) = self.image_widget() {
                let state = image.widget_state();
                if self.is_direct_child(&state)
                    && !children
                        .iter()
                        .any(|child| child.widget_state().shares_state_with(&state))
                {
                    children.push(image);
                }
            }
        }
        children
    }

    pub fn set_image(&self, image: Option<&Image>) -> Result<(), WidgetError> {
        self.widget().ensure_live()?;
        self.inner.stock_image.replace(None);
        let image = image.map(|image| OwnedWidget::new(image.clone()));
        self.set_image_widget_content(image.as_ref(), true)
    }

    // GtkImageMenuItem owns its image beside the bin child and allocates it in the toggle
    // area. Preserve that caption instead of reconstructing a button's Alignment/Box tree.
    pub(crate) fn set_auxiliary_image(&self, image: Option<&Image>) -> Result<(), WidgetError> {
        self.widget().ensure_live()?;
        self.inner.stock_image.replace(None);
        let image = image.map(|image| OwnedWidget::new(image.clone()));
        self.set_image_widget_content(image.as_ref(), false)
    }

    pub fn set_image_widget(&self, image: Option<&OwnedWidget>) -> Result<(), WidgetError> {
        self.widget().ensure_live()?;
        self.inner.stock_image.replace(None);
        self.set_image_widget_content(image, true)
    }

    fn set_image_content(&self, image: Option<&Image>) -> Result<(), WidgetError> {
        let image = image.map(|image| OwnedWidget::new(image.clone()));
        self.set_image_widget_content(image.as_ref(), false)
    }

    fn set_image_widget_content(
        &self,
        image: Option<&OwnedWidget>,
        reconstruct: bool,
    ) -> Result<(), WidgetError> {
        self.widget().ensure_live()?;
        if image.is_some() && !self.inner.content_allowed.get() {
            return Err(WidgetError::HierarchyUnavailable);
        }
        if let Some(image) = image {
            image.widget_state().ensure_live()?;
        }
        let existing = self.image_widget();
        let same = match (&existing, image) {
            (Some(old), Some(new)) => old.widget_state().shares_state_with(&new.widget_state()),
            (None, None) => true,
            _ => false,
        };
        if let Some(old) = &existing {
            let state = old.widget_state();
            if state.has_container_parent() && !self.is_direct_child(&state) {
                remove_from_container(old)?;
            }
        }
        if let Some(new) = image {
            let state = new.widget_state();
            if state.has_container_parent() && (!same || !self.owns_image_widget(&state)) {
                remove_from_container(new)?;
            }
        }
        // Stock caption construction reserves these links until it packs managed content.
        // An auxiliary image is a complete direct child and needs the native lifecycle now.
        let direct = !reconstruct && !self.inner.content_build.get() && !same;
        let removed = if direct {
            existing
                .as_ref()
                .map(|old| old.widget_state().prepare_parent_transition(None))
                .transpose()?
        } else {
            None
        };
        let admitted = if direct {
            image
                .map(|new| {
                    new.widget_state()
                        .prepare_parent_transition(Some(self.widget()))
                })
                .transpose()?
        } else {
            None
        };
        if reconstruct {
            self.detach_managed_content(image.is_none() && !self.inner.label_present.get())?;
        }
        if !same && image.is_some() && self.inner.custom_child.borrow().is_some() {
            self.set_child_content(None)?;
            if self.inner.label_present.get() {
                self.install_caption_child()?;
            }
        }
        if !same {
            let child = image.map(|object| self.admit_image(object)).transpose()?;
            drop(self.inner.image.replace(child));
        }
        if reconstruct {
            self.install_caption_child()?;
        } else {
            self.update_image_visibility()?;
        }
        if let Some(transition) = removed {
            transition.publish_now().map_err(content_error)?;
        }
        if let Some(transition) = admitted {
            transition.publish_now().map_err(content_error)?;
        }
        self.widget().queue_resize()?;
        self.content_changed(if reconstruct {
            ButtonContentChangeKind::Image
        } else {
            ButtonContentChangeKind::ImageContent
        });
        Ok(())
    }

    fn admit_image(&self, object: &OwnedWidget) -> Result<ButtonImageChild, WidgetError> {
        let widget = object.widget_state();
        let owner = self.inner.child_owner;
        widget.claim_container_parent(owner, self.widget())?;
        let image = object.downcast_ref::<Image>().cloned();
        let content = match &image {
            Some(image) => {
                let weak = self.downgrade();
                Some(image.connect_property_notify(move |_| {
                    if let Some(button) = weak.upgrade() {
                        button.content_changed(ButtonContentChangeKind::ImageContent);
                    }
                }))
            }
            None => None,
        };
        let weak = self.downgrade();
        let base = widget
            .connect_changed(move |change| {
                if let Some(button) = weak.upgrade() {
                    button.image_changed(matches!(change, WidgetChange::Destroyed));
                }
            })
            .inspect_err(|_| widget.release_container_parent(owner))?;
        Ok(ButtonImageChild {
            owner,
            image,
            object: object.clone(),
            content,
            base,
        })
    }

    fn image_changed(&self, destroyed: bool) {
        if destroyed {
            drop(self.inner.image.take());
            self.content_changed(ButtonContentChangeKind::Image);
        } else {
            self.content_changed(ButtonContentChangeKind::ImageContent);
        }
    }

    pub fn set_image_position(&self, position: ButtonImagePosition) -> Result<(), WidgetError> {
        self.widget().ensure_live()?;
        if self.image_position() == position {
            return Ok(());
        }
        self.inner.image_position.set(position);
        self.install_caption_child()?;
        self.content_changed(ButtonContentChangeKind::ImagePosition);
        Ok(())
    }

    // Visibility updates precede notification; this setter does not reconstruct children.
    pub fn set_always_show_image(&self, always: bool) -> Result<(), WidgetError> {
        self.widget().ensure_live()?;
        if self.always_show_image() == always {
            return Ok(());
        }
        self.inner.always_show_image.set(always);
        if let Some(image) = self.image_widget() {
            let show = !self.inner.label_present.get() || always || self.desktop_show_images();
            image.widget_state().set_visible(show)?;
        }
        self.content_changed(ButtonContentChangeKind::AlwaysShowImage);
        Ok(())
    }

    // Explicit fallback preference supplements the real gtk-button-images setting.
    // A null source label differs from an empty source label for eligibility.
    pub fn set_desktop_show_images(&self, show: bool) -> Result<(), WidgetError> {
        self.set_content_policy(
            &self.inner.desktop_show_images,
            show,
            ButtonContentChangeKind::DesktopShowImages,
        )
    }

    pub fn set_caption_visible(&self, visible: bool) -> Result<(), WidgetError> {
        self.set_content_policy(
            &self.inner.caption_visible,
            visible,
            ButtonContentChangeKind::CaptionVisibility,
        )
    }

    fn set_content_policy(
        &self,
        policy: &Cell<bool>,
        value: bool,
        kind: ButtonContentChangeKind,
    ) -> Result<(), WidgetError> {
        self.widget().ensure_live()?;
        if policy.replace(value) == value {
            return Ok(());
        }
        self.update_image_visibility()?;
        self.widget().queue_resize()?;
        self.content_changed(kind);
        Ok(())
    }

    // The explicit preference overrides the registered style value; clearing resumes
    // style-driven spacing.
    pub fn set_image_spacing(&self, spacing: u32) -> Result<(), ButtonContentError> {
        self.widget().ensure_live()?;
        self.inner.image_spacing_override.set(Some(spacing));
        self.apply_image_spacing(spacing)
    }

    pub fn clear_image_spacing_override(&self) {
        if self.inner.image_spacing_override.take().is_some() {
            self.refresh_style_image_spacing();
        }
    }

    fn apply_image_spacing(&self, spacing: u32) -> Result<(), ButtonContentError> {
        let stored = i32::try_from(spacing).map_err(|_| ButtonContentError::SizeOverflow)?;
        let tree = self.inner.content_tree.borrow().clone();
        // The managed Box stores signed sixteen-bit spacing and may be edited externally.
        let box_differs = tree
            .as_ref()
            .is_some_and(|tree| tree.content_box.spacing() != stored as i16);
        if self.image_spacing() == spacing && !box_differs {
            return Ok(());
        }
        self.inner.image_spacing.set(spacing);
        if let Some(tree) = tree {
            tree.content_box
                .set_spacing_raw(stored)
                .map_err(ButtonContentError::Box)?;
        }
        self.content_changed(ButtonContentChangeKind::Spacing);
        Ok(())
    }

    fn refresh_style_image_spacing(&self) {
        let spacing = match self.inner.image_spacing_override.get() {
            Some(spacing) => spacing,
            None => match self
                .widget()
                .style_get_property(BUTTON_IMAGE_SPACING_STYLE_PROPERTY)
            {
                Ok(crate::style_values::StyleValue::Number(value))
                    if (0.0..=f64::from(i32::MAX)).contains(&value) && value.fract() == 0.0 =>
                {
                    value as u32
                }
                _ => return,
            },
        };
        let _ = self.apply_image_spacing(spacing);
    }

    fn update_image_visibility(&self) -> Result<(), WidgetError> {
        let Some(image) = self.image_widget() else {
            return Ok(());
        };
        let widget = image.widget_state();
        let show = !self.inner.label_present.get()
            || self.always_show_image()
            || self.desktop_show_images();
        let freeze = widget.freeze_notify();
        widget.set_visible(show)?;
        widget.set_no_show_all(true)?;
        drop(freeze);
        Ok(())
    }

    fn content_changed(&self, kind: ButtonContentChangeKind) {
        let property = match kind {
            ButtonContentChangeKind::Image => Some("image"),
            ButtonContentChangeKind::ImagePosition => Some("image-position"),
            ButtonContentChangeKind::AlwaysShowImage => Some("always-show-image"),
            _ => None,
        };
        if let Some(name) = property {
            self.widget().notify_property(name);
        }
        self.inner
            .content_changed
            .emit(&ButtonContentChange { kind });
    }

    pub fn connect_content_changed(
        &self,
        callback: impl Fn(&ButtonContentChange) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.widget()
            .connect_live(&self.inner.content_changed, callback)
    }

    pub fn disconnect_content_changed(&self, handler: HandlerId) -> bool {
        self.inner.content_changed.disconnect(handler)
    }

    /// Current caption, raster and content policy for painting; destroyed buttons refuse.
    pub fn capture_content(&self) -> Result<ButtonContentSnapshot, ButtonContentError> {
        self.widget().ensure_live()?;
        let image = self.image();
        if let Some(image) = &image {
            image.prepare_snapshot()?;
        }
        let body = self.image_widget();
        let image_visible = body.as_ref().is_some_and(|body| {
            let widget = body.widget_state();
            is_shown(&widget) && self.owns_image_widget(&widget)
        });
        Ok(ButtonContentSnapshot {
            caption: Rc::new(self.capture_caption()),
            caption_visible: self.caption_is_visible(),
            caption_is_widget: self
                .caption_object()
                .is_some_and(|object| object.downcast_ref::<Label>().is_none()),
            image_is_widget: body.is_some() && image.is_none(),
            image: image.map(|image| image.snapshot()),
            image_visible,
            image_position: self.image_position(),
            always_show_image: self.always_show_image(),
            desktop_show_images: self.desktop_show_images(),
            spacing: self.image_spacing(),
            alignment: self.alignment_snapshot(),
            visible: self.widget().is_effectively_visible(),
        })
    }
}

impl Button {
    pub fn get_child(&self) -> Option<OwnedWidget> {
        if self.inner.content_build.get() {
            return None;
        }
        let tree = self.inner.content_tree.borrow().clone();
        if let Some(tree) = tree {
            return Some(tree.object.clone())
                .filter(|root| self.is_direct_child(&root.widget_state()));
        }
        let custom = self
            .inner
            .custom_child
            .borrow()
            .as_ref()
            .map(|child| child.object.clone());
        custom.or_else(|| {
            self.caption_object()
                .filter(|caption| self.is_direct_child(&caption.widget_state()))
        })
    }

    pub fn set_child(
        &self,
        object: Option<&OwnedWidget>,
    ) -> Result<Option<OwnedWidget>, WidgetError> {
        self.widget().ensure_live()?;
        self.inner.content_build.set(false);
        let retired = self.set_child_content(object)?;
        self.schedule_native_content();
        Ok(retired)
    }

    fn set_child_content(
        &self,
        object: Option<&OwnedWidget>,
    ) -> Result<Option<OwnedWidget>, WidgetError> {
        self.widget().ensure_live()?;
        if object.is_some() && !self.inner.content_allowed.get() {
            return Err(WidgetError::HierarchyUnavailable);
        }
        if self
            .get_child()
            .as_ref()
            .zip(object)
            .is_some_and(|(old, new)| old.widget_state().shares_state_with(&new.widget_state()))
        {
            return Ok(None);
        }
        if object.is_some_and(|object| object.widget_state().has_container_parent()) {
            return Err(WidgetError::AlreadyParented);
        }
        let retired_root = self
            .inner
            .content_tree
            .borrow()
            .as_ref()
            .map(|tree| tree.object.clone());
        self.detach_managed_content(false)?;
        let transition = match object {
            Some(object) => {
                self.apply_child_alignment(object)?;
                Some(
                    object
                        .widget_state()
                        .prepare_parent_transition(Some(self.widget()))?,
                )
            }
            None => None,
        };
        let admission = object
            .map(|object| self.admit_custom_child(object))
            .transpose()?;
        let retired_caption = self.inner.caption.take();
        let retired = self.inner.custom_child.replace(admission);
        let returned = retired_root
            .or_else(|| retired.as_ref().map(|child| child.object.clone()))
            .or_else(|| {
                retired_caption
                    .as_ref()
                    .map(|caption| caption.object.clone())
            });
        if object.is_some() {
            drop(self.inner.image.take());
            self.inner.caption_visible.set(false);
        }
        drop((retired, retired_caption));
        if let Some(transition) = transition {
            transition.publish_now().map_err(content_error)?;
        }
        self.content_changed(ButtonContentChangeKind::ImageContent);
        Ok(returned)
    }

    fn admit_custom_child(&self, object: &OwnedWidget) -> Result<ButtonCustomChild, WidgetError> {
        let widget = object.widget_state();
        let owner = self.inner.child_owner;
        widget.claim_container_parent(owner, self.widget())?;
        let weak = self.downgrade();
        let handler = widget
            .connect_changed(move |change| {
                if let Some(button) = weak.upgrade() {
                    if matches!(change, WidgetChange::Destroyed) {
                        drop(button.inner.custom_child.take());
                    }
                    button.content_changed(ButtonContentChangeKind::ImageContent);
                }
            })
            .inspect_err(|_| widget.release_container_parent(owner))?;
        Ok(ButtonCustomChild {
            owner,
            object: object.clone(),
            handler,
        })
    }

    pub fn allocate_child(
        &self,
        allocation: GdkRectangle,
        baseline: i32,
    ) -> Result<(), WidgetClassError> {
        if let Some(child) = self.get_child() {
            let widget = child.widget_state();
            if widget.is_visible() {
                widget.size_allocate_with_baseline(allocation, baseline)?;
            }
        }
        Ok(())
    }

    // Leaf menu subclasses retain the shared action body while prohibiting all
    // caption, image and explicit child admissions through that same body.
    pub(crate) fn disable_content(&self) -> Result<(), WidgetError> {
        self.widget().ensure_live()?;
        if self.get_child().is_some()
            || self.image_widget().is_some()
            || self.inner.label_present.get()
        {
            return Err(WidgetError::HierarchyUnavailable);
        }
        self.inner.content_allowed.set(false);
        Ok(())
    }

    pub(crate) fn clear_caption(&self) -> Result<(), WidgetError> {
        let retired = self.set_child(None)?;
        self.inner.caption_visible.set(false);
        self.inner.label_present.set(false);
        self.inner.text.text.borrow_mut().clear();
        drop(retired);
        self.widget().queue_resize()
    }

    pub(crate) fn use_accelerator_caption(&self) -> Result<(), WidgetError> {
        self.widget().ensure_live()?;
        if self.inner.caption_kind.get() != ButtonCaptionKind::Accelerator {
            self.inner.caption_kind.set(ButtonCaptionKind::Accelerator);
            self.install_caption_child()?;
        }
        Ok(())
    }

    pub(crate) fn caption_object(&self) -> Option<OwnedWidget> {
        self.inner
            .caption
            .borrow()
            .as_ref()
            .map(|caption| caption.object.clone())
    }

    pub fn caption_label(&self) -> Option<Label> {
        self.inner
            .caption
            .borrow()
            .as_ref()
            .map(|caption| caption.label.clone())
    }

    pub(crate) fn caption_is_visible(&self) -> bool {
        self.caption_visible()
            && self
                .caption_object()
                .is_some_and(|object| is_shown(&object.widget_state()))
            && self
                .caption_label()
                .is_some_and(|label| is_shown(label.widget()))
    }

    fn bind_content_direction(&self, widget: &WidgetState) -> Result<(), WidgetError> {
        let defaults = self.widget().inner.direction_defaults.borrow().clone();
        widget.bind_direction_defaults(defaults.as_ref())?;
        Ok(())
    }

    // An explicit Button alignment is forwarded to supported child types, found through the
    // child's class ancestry; other children keep their own alignment.
    fn apply_child_alignment(&self, object: &OwnedWidget) -> Result<(), WidgetError> {
        if !self.inner.alignment_set.get() {
            return Ok(());
        }
        let (x, y) = self.alignment();
        let align_label = |label: &Label| -> Result<(), WidgetError> {
            label.set_xalign(x).map_err(content_error)?;
            label.set_yalign(y).map_err(content_error)
        };
        let mut class = Some(object.widget_state().style_class());
        while let Some(metadata) = class {
            match metadata.get_type_name().as_str() {
                "GtkLabel" => return with_alignment_body::<Label>(object, align_label),
                "GtkAccelLabel" => {
                    return with_alignment_body::<crate::accelerator::AcceleratorLabel>(
                        object,
                        |caption| align_label(&caption.label()),
                    );
                }
                "GtkImage" => {
                    return with_alignment_body::<Image>(object, |image| {
                        let horizontal =
                            crate::image::ImageAlign::from_fraction(x).map_err(content_error)?;
                        let vertical =
                            crate::image::ImageAlign::from_fraction(y).map_err(content_error)?;
                        image
                            .set_alignment(horizontal, vertical)
                            .map(drop)
                            .map_err(content_error)
                    });
                }
                "GtkAlignment" => {
                    return with_alignment_body::<crate::alignment::Alignment>(
                        object,
                        |alignment| {
                            let scale = |name| match alignment.get_property(name) {
                                Ok(crate::alignment::AlignmentValue::Fraction(value)) => Ok(value),
                                _ => Err(WidgetError::HierarchyUnavailable),
                            };
                            alignment
                                .set(x, y, scale("xscale")?, scale("yscale")?)
                                .map_err(content_error)
                        },
                    );
                }
                "GtkArrow" => {
                    return with_alignment_body::<crate::misc::Arrow>(object, |arrow| {
                        arrow
                            .misc()
                            .set_alignment(x, y)
                            .map(drop)
                            .map_err(content_error)
                    });
                }
                "GtkMisc" => {
                    return with_alignment_body::<crate::misc::Misc>(object, |misc| {
                        misc.set_alignment(x, y).map(drop).map_err(content_error)
                    });
                }
                _ => class = metadata.0.parent.clone(),
            }
        }
        Ok(())
    }
}

fn with_alignment_body<T: crate::widget_object::WidgetObject>(
    object: &OwnedWidget,
    operation: impl FnOnce(&T) -> Result<(), WidgetError>,
) -> Result<(), WidgetError> {
    if let Some(typed) = object.downcast_ref::<T>() {
        return operation(typed);
    }
    let body = object
        .widget_state()
        .capture_typed_owned_body::<T>()?
        .ok_or(WidgetError::HierarchyUnavailable)?;
    let typed = body
        .downcast_ref::<T>()
        .ok_or(WidgetError::HierarchyUnavailable)?;
    operation(typed)
}

impl Button {
    fn install_caption_child(&self) -> Result<(), WidgetError> {
        self.try_install_caption_child()
            .map_err(|error| match error {
                ButtonStockError::Widget(error) => error,
                _ => WidgetError::HierarchyUnavailable,
            })
    }

    // gtk_button_construct_child: a label becomes a Label child, an image with a label becomes
    // managed Alignment/Box content, and both absent leave the current child alone.
    fn try_install_caption_child(&self) -> Result<(), ButtonStockError> {
        self.widget().ensure_live()?;
        let has_content = self.inner.label_present.get() || self.inner.image.borrow().is_some();
        if !self.inner.content_allowed.get() {
            return if has_content {
                Err(WidgetError::HierarchyUnavailable.into())
            } else {
                Ok(())
            };
        }
        if !has_content {
            return self.install_managed_content();
        }
        self.inner.content_build.set(true);
        let result = self.build_caption();
        self.inner.content_build.set(false);
        result
    }

    fn build_caption(&self) -> Result<(), ButtonStockError> {
        self.detach_managed_content(false)?;
        if self.inner.custom_child.borrow().is_some() {
            self.set_child_content(None)?;
        }
        let (text, image_error) = self.prepare_stock_caption()?;
        let has_image = self.inner.image.borrow().is_some();
        if !self.inner.label_present.get() && has_image {
            drop(self.inner.caption.take());
            self.inner.caption_visible.set(false);
            self.update_image_visibility()?;
            self.install_managed_content()?;
            self.widget().queue_resize()?;
            return image_error.map_or(Ok(()), Err);
        }
        let underline = self.use_underline() || self.get_use_stock();
        let accelerator = self.inner.caption_kind.get() == ButtonCaptionKind::Accelerator;
        if accelerator {
            let existing = self.caption_object();
            let reused = existing
                .as_ref()
                .and_then(|object| object.downcast_ref::<crate::accelerator::AcceleratorLabel>());
            if let (Some(object), Some(caption)) = (&existing, reused) {
                let label = caption.label();
                if label.label() != text {
                    label.set_label(&text)?;
                }
                if label.use_underline() != underline {
                    label.set_use_underline(underline)?;
                }
                let presentation = object.widget_state();
                let transition = match presentation.container_parent() {
                    None => {
                        let transition = (!has_image)
                            .then(|| presentation.prepare_parent_transition(Some(self.widget())))
                            .transpose()?;
                        presentation
                            .claim_container_parent(self.inner.child_owner, self.widget())?;
                        transition
                    }
                    Some(parent) if parent.shares_state_with(self.widget()) => None,
                    Some(_) => return Err(WidgetError::HierarchyUnavailable.into()),
                };
                self.inner.caption_visible.set(true);
                if let Some(transition) = transition {
                    transition.publish_now().map_err(content_error)?;
                }
                return self.finish_caption_install(image_error);
            }
        }
        let (label, object) = if accelerator {
            let caption = crate::accelerator::AcceleratorLabel::new(
                &text,
                crate::accelerator::AcceleratorPolicy::default(),
            )
            .map_err(content_error)?;
            caption
                .set_accel_widget(Some(self.widget()))
                .map_err(content_error)?;
            (caption.label(), OwnedWidget::new(caption))
        } else {
            let label = Label::new(text);
            (label.clone(), OwnedWidget::new(label))
        };
        let presentation = object.widget_state();
        if accelerator {
            label.set_xalign(0.0).map_err(content_error)?;
            label.set_yalign(0.5).map_err(content_error)?;
            presentation
                .set_alignment(WidgetLayoutAxis::Horizontal, WidgetAlignment::Fill)
                .map_err(content_error)?;
        }
        self.bind_content_direction(&presentation)?;
        if !has_image {
            self.apply_child_alignment(&object)?;
        }
        label.set_use_underline(underline)?;
        label.set_mnemonic_widget(Some(self.widget()))?;
        let vertical = if accelerator {
            WidgetAlignment::Center
        } else {
            WidgetAlignment::Baseline
        };
        presentation
            .set_alignment(WidgetLayoutAxis::Vertical, vertical)
            .map_err(content_error)?;
        presentation.set_visible(true)?;
        let transition = (!has_image)
            .then(|| presentation.prepare_parent_transition(Some(self.widget())))
            .transpose()?;
        let owner = self.inner.child_owner;
        presentation.claim_container_parent(owner, self.widget())?;
        let weak = self.downgrade();
        let content = label.connect_changed(move |_| {
            if let Some(button) = weak.upgrade() {
                button.caption_label_changed();
            }
        });
        let weak = self.downgrade();
        let base = presentation
            .connect_changed(move |change| {
                if let Some(button) = weak.upgrade() {
                    button.caption_widget_changed(matches!(change, WidgetChange::Destroyed));
                }
            })
            .inspect_err(|_| {
                label.disconnect_changed(content);
                presentation.release_container_parent(owner);
            })?;
        let child = ButtonCaptionChild {
            owner,
            label,
            object,
            content,
            base,
        };
        let retired_custom = self.inner.custom_child.take();
        let retired = self.inner.caption.replace(Some(child));
        self.inner.caption_visible.set(true);
        if let Some(transition) = transition {
            transition.publish_now().map_err(content_error)?;
        }
        drop((retired, retired_custom));
        self.finish_caption_install(image_error)
    }

    fn finish_caption_install(
        &self,
        image_error: Option<ButtonStockError>,
    ) -> Result<(), ButtonStockError> {
        if let Some(caption) = self.caption_label() {
            caption.synchronize_mnemonic_registration()?;
        }
        self.update_image_visibility()?;
        self.install_managed_content()?;
        self.widget().queue_resize()?;
        image_error.map_or(Ok(()), Err)
    }

    // Accelerator captions are edited in place by menu code; mirror their text and policy.
    fn caption_label_changed(&self) {
        if self.inner.caption_kind.get() == ButtonCaptionKind::Accelerator {
            if let Some(label) = self.caption_label() {
                if !self.get_use_stock() {
                    *self.inner.text.text.borrow_mut() = label.label();
                }
                self.inner.use_underline.set(label.use_underline());
            }
        }
        self.content_changed(ButtonContentChangeKind::Caption);
        let _ = self.widget().queue_resize();
    }

    fn caption_widget_changed(&self, destroyed: bool) {
        if destroyed {
            self.inner.caption_visible.set(false);
            drop(self.inner.caption.take());
        }
        self.content_changed(ButtonContentChangeKind::Caption);
        if !self.widget().is_destroyed() {
            let _ = self.widget().queue_resize();
        }
    }

    // Retires managed content; keep_root only frees the image from a foreign container.
    fn detach_managed_content(&self, keep_root: bool) -> Result<(), WidgetError> {
        self.widget().ensure_live()?;
        if let Some(image) = self.image_widget() {
            let state = image.widget_state();
            if state.has_container_parent() && !self.is_direct_child(&state) {
                remove_from_container(&image)?;
            }
        }
        let tree = self.inner.content_tree.borrow().clone();
        let Some(tree) = tree.filter(|_| !keep_root) else {
            return Ok(());
        };
        if self.inner.caption_kind.get() == ButtonCaptionKind::Accelerator {
            if let Some(caption) = self.caption_object() {
                let state = caption.widget_state();
                if state.has_container_parent() && !self.is_direct_child(&state) {
                    remove_from_container(&caption)?;
                }
            }
        }
        drop(self.inner.content_tree.take());
        let root = tree.root.widget();
        if self.is_direct_child(&root) {
            let transition = root.prepare_parent_transition(None)?;
            root.release_container_parent(tree.owner);
            transition.publish_now().map_err(content_error)?;
        }
        Ok(())
    }

    fn install_managed_content(&self) -> Result<(), ButtonStockError> {
        self.widget().ensure_live()?;
        let image = self.image_widget();
        if image.is_some() {
            self.refresh_style_image_spacing();
        }
        let context = self.widget().get_style_context().map_err(content_error)?;
        context.remove_class("image-button");
        context.remove_class("text-button");
        let Some(image) = image else {
            self.inner.content_build.set(false);
            if self.inner.label_present.get() {
                context.add_class("text-button").map_err(content_error)?;
            }
            self.schedule_native_content();
            return Ok(());
        };
        let position = self.image_position();
        let orientation = if matches!(
            position,
            ButtonImagePosition::Left | ButtonImagePosition::Right
        ) {
            crate::box_layout::BoxOrientation::Horizontal
        } else {
            crate::box_layout::BoxOrientation::Vertical
        };
        let spacing = i32::try_from(self.image_spacing()).map_err(content_error)?;
        let content_box = crate::widget_box::WidgetBox::new_with_spacing(orientation, spacing)
            .map_err(content_error)?;
        let alignment = self.alignment_snapshot();
        let (x, y) = if alignment.explicit {
            (alignment.xalign, alignment.yalign)
        } else {
            (BUTTON_CENTER_ALIGNMENT, BUTTON_CENTER_ALIGNMENT)
        };
        let root = crate::alignment::Alignment::new(x, y, 0.0, 0.0).map_err(content_error)?;
        let root_widget = root.widget();
        self.bind_content_direction(&root_widget)?;
        self.bind_content_direction(&content_box.widget())?;
        root_widget.hide()?;
        content_box.widget().hide()?;
        let weak = self.downgrade();
        let box_handler = content_box.connect_changed(move |change| {
            if matches!(
                change.kind,
                crate::widget_box::WidgetBoxChangeKind::Allocated
            ) {
                return;
            }
            if let Some(button) = weak.upgrade() {
                let _ = button.widget().queue_resize();
                button.content_changed(ButtonContentChangeKind::ImageContent);
            }
        });
        let weak = self.downgrade();
        let root_handler = root_widget
            .connect_changed(move |change| {
                if let Some(button) = weak.upgrade() {
                    if matches!(change, WidgetChange::Destroyed) {
                        drop(button.inner.content_tree.take());
                    }
                    button.content_changed(ButtonContentChangeKind::ImageContent);
                }
            })
            .inspect_err(|_| {
                content_box.disconnect_changed(box_handler);
            })?;
        let owner = OwnerId::new();
        let tree = Rc::new(ButtonContentTree {
            owner,
            object: OwnedWidget::new(root.clone()),
            root,
            content_box,
            root_handler,
            box_handler,
        });
        drop(self.inner.content_tree.replace(Some(tree.clone())));
        // Hidden parent reservations keep the owning graph acyclic until children are packed.
        let transition = root_widget.prepare_parent_transition(Some(self.widget()))?;
        root_widget.claim_container_parent(owner, self.widget())?;
        transition.publish_now().map_err(content_error)?;
        tree.root
            .set_child(Some(OwnedWidget::new(tree.content_box.clone())))
            .map_err(content_error)?;
        let baseline = |widget: &WidgetState| {
            widget
                .set_alignment(WidgetLayoutAxis::Vertical, WidgetAlignment::Baseline)
                .map(drop)
                .map_err(content_error)
        };
        baseline(&image.widget_state())?;
        baseline(&tree.content_box.widget())?;
        baseline(&root_widget)?;
        let leading = matches!(
            position,
            ButtonImagePosition::Left | ButtonImagePosition::Top
        );
        let pack = |object: &OwnedWidget, start: bool| -> Result<(), WidgetError> {
            object
                .widget_state()
                .release_container_parent(self.inner.child_owner);
            if start {
                tree.content_box.pack_start(object.clone(), false, false, 0)
            } else {
                tree.content_box.pack_end(object.clone(), false, false, 0)
            }
            .map(drop)
            .map_err(content_error)
        };
        pack(&image, leading)?;
        match self.caption_object() {
            Some(caption) => {
                baseline(&caption.widget_state())?;
                pack(&caption, !leading)?;
            }
            None => drop(context.add_class("image-button").map_err(content_error)?),
        }
        self.inner.content_build.set(false);
        root_widget.show_all()?;
        self.widget().queue_resize()?;
        self.schedule_native_content();
        Ok(())
    }
}

impl Button {
    pub fn get_use_stock(&self) -> bool {
        self.inner.use_stock.get()
    }

    pub fn set_use_stock(&self, enabled: bool) -> Result<(), ButtonStockError> {
        self.widget().ensure_live()?;
        if self.get_use_stock() == enabled {
            return Ok(());
        }
        self.inner.use_stock.set(enabled);
        self.try_install_caption_child()?;
        self.content_changed(ButtonContentChangeKind::Caption);
        self.widget().notify_property("use-stock");
        Ok(())
    }

    pub fn set_stock_services(
        &self,
        registry: &crate::icon_set::StockRegistry,
        provider: Option<Rc<dyn crate::image::ImageIconProvider>>,
    ) -> Result<(), ButtonStockError> {
        self.widget().ensure_live()?;
        self.inner.stock_services.replace(ButtonStockServices {
            registry: registry.clone(),
            provider,
        });
        if self.get_use_stock() && self.inner.label_present.get() {
            self.try_install_caption_child()?;
        }
        Ok(())
    }

    // Resolves the stock label and keeps a generated stock image in the image slot; an explicit
    // image wins. Image failures are returned after the caption is built.
    fn prepare_stock_caption(
        &self,
    ) -> Result<(String, Option<ButtonStockError>), ButtonStockError> {
        let raw = self.label();
        let services = self.inner.stock_services.borrow().clone();
        let stock = if self.get_use_stock() && self.inner.label_present.get() {
            services.registry.lookup(&raw)
        } else {
            None
        };
        let generated = self
            .inner
            .stock_image
            .borrow()
            .as_ref()
            .and_then(WeakWidgetState::upgrade);
        let existing = self.image_widget();
        let has_generated = existing
            .as_ref()
            .zip(generated.as_ref())
            .is_some_and(|(image, generated)| image.widget_state().shares_state_with(generated));
        let explicit = existing.is_some() && !has_generated;
        let mut image_error = None;
        if stock.is_some() && !explicit {
            let image = Image::new();
            image
                .set_icon_factories(&services.registry.icon_factories())
                .map_err(ButtonStockError::Image)?;
            image
                .set_icon_provider(services.provider.clone())
                .map_err(ButtonStockError::Image)?;
            match image.set_from_stock(Some(&raw), crate::icon_set::IconSize::BUTTON) {
                Ok(_) => {
                    self.set_image_content(Some(&image))?;
                    self.inner
                        .stock_image
                        .replace(Some(image.widget().downgrade()));
                }
                Err(error) => {
                    image_error = Some(ButtonStockError::Image(error));
                    if has_generated {
                        self.set_image_content(None)?;
                        self.inner.stock_image.replace(None);
                    }
                }
            }
        } else if has_generated {
            self.set_image_content(None)?;
            self.inner.stock_image.replace(None);
        }
        let text = stock.and_then(|item| item.label).unwrap_or(raw);
        Ok((text, image_error))
    }
}

// Native effects for content added while mapped run on the button's work context: newly
// parented visible children are realized and mapped, as gtk_widget_set_parent does.
impl Button {
    fn native_content_context(&self) -> Option<crate::context::MainContext> {
        if let Ok(Some(runtime)) = self.widget().current_event_runtime() {
            return Some(runtime.context());
        }
        if let Some(main_loop) = self.inner.activation_loop.borrow().as_ref() {
            return Some(main_loop.context());
        }
        self.widget()
            .containing_window()
            .ok()
            .flatten()
            .and_then(|window| window.widget_work_context())
    }

    fn schedule_native_content(&self) {
        if self.widget().is_destroyed() || !self.widget().get_mapped() {
            return;
        }
        let children: Vec<OwnedWidget> = self
            .owned_image_children()
            .into_iter()
            .filter(|child| {
                let widget = child.widget_state();
                is_shown(&widget) && !widget.get_mapped()
            })
            .collect();
        if children.is_empty() {
            return;
        }
        let Some(context) = self.native_content_context() else {
            return;
        };
        if let Some(task) = self.inner.native_task.take() {
            task.cancel();
        }
        let weak = self.downgrade();
        let id = context.spawn_local(async move {
            for child in children {
                if !weak
                    .upgrade()
                    .is_some_and(|button| button.widget().get_mapped())
                {
                    return;
                }
                let _ = child.widget_state().map().await;
            }
        });
        self.inner.native_task.replace(Some(WidgetNativeTask {
            context: context.downgrade(),
            id,
        }));
    }

    /// The owned input-only child, separate from the shared drawing window; unrealization
    /// clears it.
    pub fn get_event_window(&self) -> Option<crate::gdk_window::GdkWindow> {
        self.inner
            .native_event_window
            .borrow()
            .as_ref()
            .map(|event| event.window.clone())
    }

    fn event_window(&self) -> Result<crate::gdk_window::GdkWindow, WidgetNativeError> {
        self.get_event_window()
            .ok_or(WidgetNativeError::MissingWindow)
    }

    pub(super) fn realize_event_window(&self) -> Result<(), WidgetNativeError> {
        let widget = self.widget();
        widget.ensure_live()?;
        if widget.get_has_window() || self.inner.native_event_window.borrow().is_some() {
            return Err(WidgetNativeError::WrongWindow);
        }
        let parent = widget
            .get_parent_window()?
            .ok_or(WidgetNativeError::MissingWindow)?;
        widget.set_realized(true)?;
        let result = widget
            .set_window(Some(parent.clone()))
            .and_then(|()| self.create_event_window(&parent));
        if result.is_err() {
            drop(self.inner.native_event_window.take());
            let _ = widget.set_window(None);
            let _ = widget.set_realized(false);
        }
        result
    }

    fn create_event_window(
        &self,
        parent: &crate::gdk_window::GdkWindow,
    ) -> Result<(), WidgetNativeError> {
        let widget = self.widget();
        // Touch interests stay logical without an XI2 subscription; core input is the fallback.
        let events = widget.get_events().union(BUTTON_NATIVE_CORE_EVENTS);
        let backend = parent.native_display();
        let created = backend
            .worker()
            .wait_native(backend.create_child_logical(parent, widget.allocation(), events, true))
            .map_err(crate::gdk_window::GdkWindowError::Worker)??;
        self.inner
            .native_event_window
            .replace(Some(ButtonEventWindow {
                window: created.window.clone(),
            }));
        widget.register_window(created.window)
    }

    pub(super) async fn map_event_window(
        &self,
    ) -> Result<Option<crate::x11::X11Request>, WidgetNativeError> {
        let window = self.event_window()?;
        self.widget().set_mapped(true)?;
        let mut first = None;
        for child in self.owned_image_children() {
            let child = child.widget_state();
            if child.is_visible() && child.is_child_visible() && !child.get_mapped() {
                first = first.or(child.map().await?);
            }
        }
        window.show().await?;
        Ok(first)
    }

    pub(super) async fn unmap_event_window(
        &self,
    ) -> Result<Option<crate::x11::X11Request>, WidgetNativeError> {
        let window = self.event_window()?;
        if let Some(task) = self.inner.native_task.take() {
            task.cancel();
        }
        let request = window.hide().await?;
        let mut state = self.interaction();
        state.inside = false;
        state.pressed = false;
        self.inner.interaction.set(state);
        self.sync_interaction_state_flags(state);
        self.widget().set_mapped(false)?;
        for child in self.owned_image_children() {
            child.widget_state().unmap().await?;
        }
        Ok(Some(request))
    }

    pub(super) async fn unrealize_event_window(
        &self,
    ) -> Result<Option<crate::x11::X11Request>, WidgetNativeError> {
        let window = self.event_window()?;
        self.finish_activation(false);
        let widget = self.widget();
        if widget.owns_registered_window(&window) {
            widget.unregister_window(&window)?;
        }
        let destroyed = window.destroy().await?;
        drop(self.inner.native_event_window.take());
        let request = widget.unrealize_window_default().await?;
        Ok(destroyed.or(request))
    }

    fn configure_event_window(&self, geometry: GdkRectangle) -> Result<(), WidgetNativeError> {
        let window = self.event_window()?;
        window
            .native_display()
            .worker()
            .wait_native(window.move_resize(
                f64::from(geometry.x),
                f64::from(geometry.y),
                f64::from(geometry.width),
                f64::from(geometry.height),
            ))
            .map_err(crate::gdk_window::GdkWindowError::Worker)??;
        Ok(())
    }
}

// The default Button class measures, allocates and draws from the current children and CSS box;
// menu items, model buttons and indicator-drawing check buttons delegate their inner geometry.
struct ButtonWidgetClass(Weak<ButtonInner>);

struct ButtonLayout {
    child: Option<OwnedWidget>,
    child_visible: bool,
    image: Option<OwnedWidget>,
    managed: bool,
    style: crate::css::CssComputedStyle,
    menu_item: Option<crate::menu::MenuItemLayoutCapture>,
    model: Option<crate::model_button::ModelButtonLayout>,
    check: Option<crate::check_button::CheckButtonLayout>,
    position: ButtonImagePosition,
    spacing: u32,
}

impl Button {
    fn layout(&self) -> Result<ButtonLayout, WidgetClassError> {
        let child = self.get_child();
        let managed = self.inner.content_tree.borrow().is_some();
        let style = self
            .widget()
            .get_style_context()
            .map_err(|error| WidgetClassError::Style(Box::new(error)))?
            .capture()
            .map_err(class_error)?
            .computed();
        let custom = self.inner.custom_child.borrow().is_some();
        let child_visible = child.as_ref().is_some_and(|child| {
            let widget = child.widget_state();
            widget.is_visible()
                && widget.is_child_visible()
                && (managed || custom || self.caption_is_visible())
        });
        let image = self.image_widget().filter(|image| {
            let widget = image.widget_state();
            !managed && is_shown(&widget) && self.owns_image_widget(&widget)
        });
        let menu_item = self
            .widget()
            .menu_item_owner()
            .as_ref()
            .map(crate::menu::MenuItemLayoutCapture::capture)
            .transpose()?;
        let model = match self.widget().model_button_owner() {
            Some(owner) => crate::model_button::ModelButtonLayout::capture(&owner)?,
            None => None,
        };
        let check = match (&menu_item, &model, self.widget().check_button_owner()) {
            (None, None, Some(owner)) => crate::check_button::CheckButtonLayout::capture(&owner)?,
            _ => None,
        };
        Ok(ButtonLayout {
            child,
            child_visible,
            image,
            managed,
            style,
            menu_item,
            model,
            check,
            position: self.image_position(),
            spacing: self.image_spacing(),
        })
    }
}

fn pixel_rect(rectangle: GdkRectangle) -> Result<PixelRect, WidgetClassError> {
    let extent = |value: i32| u32::try_from(value).map_err(|_| WidgetClassError::InvalidRequest);
    PixelRect::new(
        i64::from(rectangle.x),
        i64::from(rectangle.y),
        extent(rectangle.width)?,
        extent(rectangle.height)?,
    )
    .map_err(class_error)
}

impl ButtonLayout {
    fn insets(&self) -> Result<[i32; 4], WidgetClassError> {
        let style = &self.style;
        let edges = match &self.menu_item {
            Some(menu_item) => {
                let insets = menu_item.root_insets(style.clone())?;
                [insets.left, insets.top, insets.right, insets.bottom].map(i64::from)
            }
            None => [
                style.padding.left,
                style.padding.top,
                style.padding.right,
                style.padding.bottom,
            ]
            .map(|padding| i64::from(padding) + i64::from(style.border_width)),
        };
        let mut insets = [0; 4];
        for (target, value) in insets.iter_mut().zip(edges) {
            *target = i32::try_from(value).map_err(|_| WidgetClassError::InvalidRequest)?;
        }
        Ok(insets)
    }

    fn horizontal_image(&self) -> bool {
        matches!(
            self.position,
            ButtonImagePosition::Left | ButtonImagePosition::Right
        )
    }

    fn child_measure(
        &self,
        axis: WidgetLayoutAxis,
        for_size: i32,
    ) -> Result<WidgetAxisSize, WidgetClassError> {
        match &self.child {
            Some(child) if self.child_visible => {
                child.widget_state().preferred_axis(axis, for_size)
            }
            _ => Ok(WidgetAxisSize {
                minimum: 0,
                natural: 0,
            }),
        }
    }

    fn image_measurement(&self) -> Result<Option<BoxMeasurement>, WidgetClassError> {
        let Some(image) = &self.image else {
            return Ok(None);
        };
        let (minimum, natural) = image.widget_state().get_preferred_size()?;
        let request = |minimum: i32, natural: i32| {
            let minimum = u32::try_from(minimum).map_err(|_| WidgetClassError::InvalidRequest)?;
            let natural = u32::try_from(natural).map_err(|_| WidgetClassError::InvalidRequest)?;
            RequestedSize::new(minimum, natural).map_err(|_| WidgetClassError::InvalidRequest)
        };
        Ok(Some(BoxMeasurement {
            horizontal: request(minimum.width, natural.width)?,
            vertical: request(minimum.height, natural.height)?,
        }))
    }

    fn measure(
        &self,
        axis: WidgetLayoutAxis,
        for_size: i32,
    ) -> Result<WidgetAxisSize, WidgetClassError> {
        let invalid = || WidgetClassError::InvalidRequest;
        if for_size < -1 {
            return Err(invalid());
        }
        let [left, top, right, bottom] = self.insets()?;
        let horizontal = left.checked_add(right).ok_or_else(invalid)?;
        let vertical = top.checked_add(bottom).ok_or_else(invalid)?;
        let (along, across, css_minimum) = match axis {
            WidgetLayoutAxis::Horizontal => (horizontal, vertical, self.style.minimum_width),
            WidgetLayoutAxis::Vertical => (vertical, horizontal, self.style.minimum_height),
        };
        let css_minimum = i32::try_from(css_minimum).map_err(|_| invalid())?;
        let finish = |value: i32| {
            value
                .max(css_minimum)
                .checked_add(along)
                .ok_or_else(invalid)
        };
        let inner_size = |occupied: i32| {
            if for_size < 0 {
                -1
            } else {
                for_size
                    .saturating_sub(across)
                    .saturating_sub(occupied)
                    .max(0)
            }
        };
        if let Some(menu_item) = &self.menu_item {
            let constraint = menu_item.child_constraint(axis, inner_size(0))?;
            let child = self.child_measure(axis, constraint)?;
            let content = if self.child_visible {
                menu_item.measure(axis, child)?
            } else {
                child
            };
            return Ok(WidgetAxisSize {
                minimum: finish(content.minimum)?,
                natural: finish(content.natural)?,
            });
        }
        if let Some(model) = &self.model {
            let content = model.measure(axis, inner_size(0), self.child_visible, |size| {
                self.child_measure(axis, size)
            })?;
            return Ok(WidgetAxisSize {
                minimum: finish(content.minimum)?,
                natural: finish(content.natural)?,
            });
        }
        if let Some(check) = &self.check {
            let content = check.measure(axis, inner_size(0), self.child_visible, |size| {
                self.child_measure(axis, size)
            })?;
            return Ok(WidgetAxisSize {
                minimum: finish(content.minimum)?,
                natural: finish(content.natural)?,
            });
        }
        let image = self.image_measurement()?;
        let sum_axis = self.horizontal_image() == (axis == WidgetLayoutAxis::Horizontal);
        let gap = if image.is_some() && self.child_visible {
            i32::try_from(self.spacing).map_err(|_| invalid())?
        } else {
            0
        };
        let image_axis = image.as_ref().map(|image| match axis {
            WidgetLayoutAxis::Horizontal => image.horizontal,
            WidgetLayoutAxis::Vertical => image.vertical,
        });
        let occupied = match &image {
            Some(image) if !sum_axis => {
                let cross = match axis {
                    WidgetLayoutAxis::Horizontal => image.vertical.natural(),
                    WidgetLayoutAxis::Vertical => image.horizontal.natural(),
                };
                i32::try_from(cross)
                    .ok()
                    .and_then(|cross| cross.checked_add(gap))
                    .ok_or_else(invalid)?
            }
            _ => 0,
        };
        let child = self.child_measure(axis, inner_size(occupied))?;
        let combine = |child: i32, image: u32| -> Result<i32, WidgetClassError> {
            let image = i32::try_from(image).map_err(|_| invalid())?;
            let value = if sum_axis && image_axis.is_some() {
                child
                    .checked_add(image)
                    .and_then(|value| value.checked_add(gap))
            } else {
                Some(child.max(image))
            };
            finish(value.ok_or_else(invalid)?)
        };
        Ok(WidgetAxisSize {
            minimum: combine(child.minimum, image_axis.map_or(0, |size| size.minimum()))?,
            natural: combine(child.natural, image_axis.map_or(0, |size| size.natural()))?,
        })
    }

    fn allocate(
        &self,
        button: &Button,
        rectangle: GdkRectangle,
        baseline: i32,
    ) -> Result<(), WidgetClassError> {
        let invalid = || WidgetClassError::InvalidRequest;
        let [left, top, right, bottom] = self.insets()?;
        let inner = GdkRectangle {
            x: rectangle.x.checked_add(left).ok_or_else(invalid)?,
            y: rectangle.y.checked_add(top).ok_or_else(invalid)?,
            width: rectangle
                .width
                .saturating_sub(left)
                .saturating_sub(right)
                .max(0),
            height: rectangle
                .height
                .saturating_sub(top)
                .saturating_sub(bottom)
                .max(0),
        };
        if let Some(menu_item) = &self.menu_item {
            if let Some(child) = &self.child {
                let geometry = menu_item.geometry(rectangle, inner)?;
                menu_item.allocate_arrow(&geometry)?;
                child
                    .widget_state()
                    .size_allocate_with_baseline(geometry.child, baseline)?;
            }
            menu_item.allocate_toggle(rectangle, inner)?;
            let child_clip = self
                .child
                .as_ref()
                .filter(|_| self.child_visible)
                .map(|child| child.widget_state().clip());
            let clip = menu_item.allocation_clip(self.style.clone(), rectangle, child_clip)?;
            button.widget().set_allocation_clip(clip)?;
            return Ok(());
        }
        if let Some(model) = &self.model {
            let child = self
                .child
                .as_ref()
                .filter(|_| self.child_visible)
                .map(OwnedWidget::widget_state);
            return model.allocate(&button.widget(), rectangle, inner, baseline, child.as_ref());
        }
        if let Some(check) = &self.check {
            let child = self
                .child
                .as_ref()
                .filter(|_| self.child_visible)
                .map(OwnedWidget::widget_state);
            return check.allocate(button.widget(), rectangle, inner, baseline, child.as_ref());
        }
        // A custom child such as a selector may explicitly request the full
        // content width. Ordinary captions continue to use button alignment.
        let fill_child = self.image.is_none()
            && !button.inner.alignment_set.get()
            && button.inner.custom_child.borrow().is_some()
            && self.child.as_ref().is_some_and(|child| child.widget_state().horizontal_expand());
        if self.managed || fill_child {
            if let Some(child) = self.child.as_ref().filter(|_| self.child_visible) {
                child
                    .widget_state()
                    .size_allocate_with_baseline(inner, baseline)?;
            }
            return Ok(());
        }
        let image = self.image_measurement()?;
        let horizontal = self.child_measure(WidgetLayoutAxis::Horizontal, -1)?;
        let occupied = match &image {
            Some(image) if self.horizontal_image() => {
                let gap = if self.child_visible { self.spacing } else { 0 };
                i32::try_from(image.horizontal.natural().saturating_add(gap))
                    .map_err(|_| invalid())?
            }
            _ => 0,
        };
        let vertical = self.child_measure(
            WidgetLayoutAxis::Vertical,
            inner.width.saturating_sub(occupied).max(0),
        )?;
        let request = |size: WidgetAxisSize| {
            RequestedSize::new(size.minimum as u32, size.natural as u32).map_err(|_| invalid())
        };
        let caption = BoxMeasurement {
            horizontal: request(horizontal)?,
            vertical: request(vertical)?,
        };
        let caption_visible = if button.inner.custom_child.borrow().is_some() {
            self.child.as_ref().is_some_and(|child| {
                let widget = child.widget_state();
                widget.is_visible() && widget.is_child_visible()
            })
        } else {
            button.caption_is_visible()
        };
        let (caption_rect, image_rect) = content_geometry(
            pixel_rect(inner)?,
            caption,
            image,
            caption_visible,
            self.position,
            self.spacing,
            button.alignment(),
            button.widget().direction(),
        )
        .map_err(class_error)?;
        let allocate = |widget: &WidgetState, rect: PixelRect, baseline: i32| {
            let rectangle = GdkRectangle {
                x: i32::try_from(rect.x()).map_err(|_| invalid())?,
                y: i32::try_from(rect.y()).map_err(|_| invalid())?,
                width: i32::try_from(rect.width().max(1)).map_err(|_| invalid())?,
                height: i32::try_from(rect.height().max(1)).map_err(|_| invalid())?,
            };
            widget
                .size_allocate_with_baseline(rectangle, baseline)
                .map(drop)
        };
        if let (Some(image), Some(rect)) = (&self.image, image_rect) {
            allocate(
                &image.widget_state(),
                rect,
                crate::widget_layout::NO_WIDGET_BASELINE,
            )?;
        }
        if let (Some(child), Some(rect)) =
            (&self.child, caption_rect.filter(|_| self.child_visible))
        {
            let child_baseline = if baseline < 0 {
                baseline
            } else {
                let offset =
                    i32::try_from(rect.y() - i64::from(rectangle.y)).map_err(|_| invalid())?;
                baseline.saturating_sub(offset)
            };
            allocate(&child.widget_state(), rect, child_baseline)?;
        }
        Ok(())
    }

    fn draw(&self, button: &Button, draw: &WidgetDraw) -> Result<(), WidgetClassError> {
        let allocation = button.widget().allocation();
        let bounds = pixel_rect(allocation)?;
        let clip_bounds = if self.menu_item.is_some() || self.check.is_some() {
            pixel_rect(button.widget().clip())?
        } else {
            bounds
        };
        let Some(clip) = draw.context.clip.intersection(clip_bounds) else {
            return Ok(());
        };
        if bounds.is_empty() {
            return Ok(());
        }
        let context = WidgetDrawContext {
            clip,
            ..draw.context.clone()
        };
        // Paint the button's CSS box inside its margin so hover/active fill matches the
        // allocated hit area uniformly across rounded corners and borders.
        let frame = event_window_geometry(allocation, self.style.margin)
            .ok()
            .map(pixel_rect)
            .transpose()?;
        if let Some(bounds) = frame {
            self.draw_frame(&context, bounds)?;
        }
        if let Some(menu_item) = &self.menu_item {
            menu_item.draw(&context, allocation)?;
        } else if let Some(model) = &self.model {
            model.draw(&context)?;
        } else if let Some(check) = &self.check {
            check.draw(&context)?;
        } else if let Some(image) = &self.image {
            image.widget_state().draw(&context)?;
        }
        if let Some(child) = self.child.as_ref().filter(|_| self.child_visible) {
            child.widget_state().draw(&context)?;
        }
        Ok(())
    }

    // Paints the CSS background and the uniform border of the box.
    fn draw_frame(
        &self,
        context: &WidgetDrawContext,
        bounds: PixelRect,
    ) -> Result<(), WidgetClassError> {
        crate::css_paint::paint_css_box(&self.style, context, bounds).map_err(class_error)
    }
}

// The event window covers the allocation inside the CSS margin box.
fn event_window_geometry(
    rectangle: GdkRectangle,
    margin: crate::css::CssInsets,
) -> Result<GdkRectangle, WidgetClassError> {
    let edge = |value: i32| Some(value);
    let geometry = (|| {
        let (left, top) = (edge(margin.left)?, edge(margin.top)?);
        let (right, bottom) = (edge(margin.right)?, edge(margin.bottom)?);
        Some(GdkRectangle {
            x: rectangle.x.checked_add(left)?,
            y: rectangle.y.checked_add(top)?,
            width: rectangle
                .width
                .checked_sub(left)?
                .checked_sub(right)
                .filter(|width| *width > 0)?,
            height: rectangle
                .height
                .checked_sub(top)?
                .checked_sub(bottom)
                .filter(|height| *height > 0)?,
        })
    })();
    geometry.ok_or(WidgetClassError::InvalidRequest)
}

impl ButtonWidgetClass {
    fn button(&self) -> Option<Button> {
        self.0.upgrade().map(|inner| Button { inner })
    }

    // Failed measurements report -1 so callers can tell them from an empty request.
    fn measure(&self, axis: WidgetLayoutAxis, for_size: i32) -> WidgetAxisSize {
        let Some(button) = self.button() else {
            return WidgetAxisSize {
                minimum: 0,
                natural: 0,
            };
        };
        button
            .layout()
            .and_then(|layout| layout.measure(axis, for_size))
            .unwrap_or(WidgetAxisSize {
                minimum: -1,
                natural: -1,
            })
    }
}

impl WidgetClass for ButtonWidgetClass {
    fn can_draw_directly(&self) -> bool {
        true
    }

    fn direction_changed(&self, widget: &WidgetState, _previous: WidgetLayoutDirection) {
        if let Some(item) = widget.inner.menu_item.borrow().as_ref() {
            item.direction_changed(widget.direction());
        }
        let _ = widget.queue_resize();
    }

    fn state_flags_changed(&self, change: &WidgetStateFlagsChange) {
        if change.current.contains(WidgetStateFlags::BACKDROP)
            && !change.previous.contains(WidgetStateFlags::BACKDROP)
        {
            if let Some(button) = self.button() {
                button.inner.pointer_owned.set(false);
                let mut state = button.interaction();
                if state.inside || state.pressed {
                    state.inside = false;
                    state.pressed = false;
                    button.interaction_changed(state);
                }
            }
        }
    }

    fn draw(&self, draw: &WidgetDraw) -> bool {
        self.draw_checked(draw).unwrap_or(false)
    }

    fn draw_checked(&self, draw: &WidgetDraw) -> Result<bool, WidgetClassError> {
        if let Some(button) = self.button() {
            button.layout()?.draw(&button, draw)?;
        }
        Ok(false)
    }

    // Menu item bodies route mnemonics through their menu shell.
    fn mnemonic_activate(
        &self,
        widget: &WidgetState,
        group_cycling: bool,
    ) -> Result<bool, WidgetError> {
        match widget.menu_item_owner() {
            Some(item) => item.mnemonic_activate_class(group_cycling),
            None => widget.mnemonic_activate_default(group_cycling),
        }
    }

    fn get_request_mode(&self, _widget: &WidgetState) -> crate::widget_layout::WidgetRequestMode {
        self.button()
            .and_then(|button| button.get_child())
            .and_then(|child| child.widget_state().request_mode().ok())
            .unwrap_or(crate::widget_layout::WidgetRequestMode::ConstantSize)
    }

    fn get_preferred_width(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal, -1)
    }

    fn get_preferred_height(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical, -1)
    }

    fn get_preferred_width_for_height(&self, _widget: &WidgetState, height: i32) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal, height)
    }

    fn get_preferred_height_for_width(&self, _widget: &WidgetState, width: i32) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical, width)
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        rectangle: GdkRectangle,
        baseline: i32,
    ) -> Result<(), WidgetClassError> {
        let button = self.button().ok_or(WidgetClassError::StaleOperation)?;
        let layout = button.layout()?;
        widget.set_allocation(rectangle)?;
        layout.allocate(&button, rectangle, baseline)?;
        if widget.get_realized() && button.inner.native_event_window.borrow().is_some() {
            // A menu item's event window covers its whole allocation (gtk_menu_item_size_allocate).
            let geometry = match layout.menu_item {
                Some(_) => rectangle,
                None => event_window_geometry(rectangle, layout.style.margin)?,
            };
            button
                .configure_event_window(geometry)
                .map_err(|error| WidgetClassError::Native(Box::new(error)))?;
        }
        Ok(())
    }
}

pub trait ToggleButtonClass {
    fn toggled(&self, _toggle: &ToggleButton) {}
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TogglePropertyNotification {
    pub name: &'static str,
    pub value: bool,
}

pub(super) struct ToggleInner {
    button: Button,
    active: Cell<bool>,
    inconsistent: Cell<bool>,
    draw_indicator: Cell<bool>,
    class: RefCell<Option<Rc<dyn ToggleButtonClass>>>,
    property_notify: Signal<TogglePropertyNotification>,
    toggled: Signal<PropertyChange<bool>>,
}

/// Shared toggle with a run-first button click class. Programmatic active assignment
/// uses the same click path; composite click classes control their silent commits.
#[derive(Clone)]
pub struct ToggleButton {
    pub(super) inner: Rc<ToggleInner>,
}

#[derive(Clone)]
pub struct WeakToggleButton {
    pub(super) inner: Weak<ToggleInner>,
}

impl WeakToggleButton {
    pub fn upgrade(&self) -> Option<ToggleButton> {
        self.inner.upgrade().map(|inner| ToggleButton { inner })
    }
}

struct ToggleClickClass(WeakToggleButton);

impl ButtonClass for ToggleClickClass {
    fn clicked(&self, _button: &Button) {
        let Some(toggle) = self.0.upgrade() else {
            return;
        };
        if let Ok(Some(change)) = toggle.commit_active(!toggle.is_active()) {
            toggle.emit_active(&change);
        }
    }
}

fn set_state_flag(widget: &WidgetState, flag: WidgetStateFlags, enabled: bool) {
    let flags = widget.inner.frame.flags.get().0;
    widget.inner.frame.flags.set(WidgetStateFlags(if enabled {
        flags | flag.0
    } else {
        flags & !flag.0
    }));
}

impl ToggleButton {
    /// Own a literal label and begin inactive, hidden, sensitive and live; GtkToggleButton
    /// inherits the Button class measurement, allocation and drawing.
    pub fn new(label: impl Into<String>) -> Self {
        Self::with_button(Button::new(label))
    }

    pub(crate) fn with_widget(label: impl Into<String>, widget: WidgetState) -> Self {
        Self::with_button(Button::with_widget(label, widget))
    }

    pub(crate) fn with_class_wrapper(
        label: impl Into<String>,
        wrap: impl FnOnce(Rc<dyn WidgetClass>) -> Rc<dyn WidgetClass>,
    ) -> Self {
        Self::with_button(Button::with_class_wrapper(label, wrap))
    }

    fn with_button(button: Button) -> Self {
        let toggle = Self {
            inner: Rc::new(ToggleInner {
                button,
                active: Cell::new(false),
                inconsistent: Cell::new(false),
                draw_indicator: Cell::new(false),
                class: RefCell::new(None),
                property_notify: Signal::new(),
                toggled: Signal::new(),
            }),
        };
        toggle
            .inner
            .button
            .set_class(Some(Rc::new(ToggleClickClass(toggle.downgrade()))))
            .expect("fresh ToggleButton is live");
        toggle
            .widget()
            .install_button_subtype_metadata(ButtonSubtype::Toggle);
        // Dispose destroys every toggled handler, including those pending in a running emission.
        let weak = toggle.downgrade();
        toggle
            .widget()
            .connect_changed(move |change| {
                if let (WidgetChange::Destroyed, Some(toggle)) = (change, weak.upgrade()) {
                    toggle.inner.toggled.disconnect_all();
                    toggle.inner.property_notify.disconnect_all();
                }
            })
            .expect("fresh ToggleButton is live");
        let read = toggle.downgrade();
        let write = toggle.downgrade();
        toggle
            .widget()
            .install_action_presentation(Some(Rc::new(
                crate::action::WidgetActionPresentation::toggle(
                    move || {
                        read.upgrade()
                            .map(|toggle| toggle.is_active())
                            .ok_or(crate::action::WidgetActionSyncError::Stale)
                    },
                    move |active| {
                        write
                            .upgrade()
                            .ok_or(crate::action::WidgetActionSyncError::Stale)?
                            .set_active(active)
                            .map_err(crate::action::WidgetActionSyncError::Widget)
                    },
                ),
            )))
            .expect("fresh ToggleButton action projection");
        toggle
    }

    pub fn new_empty() -> Self {
        let toggle = Self::new("");
        toggle
            .button()
            .clear_caption()
            .expect("fresh empty toggle caption");
        toggle
    }

    pub fn new_with_label(label: impl Into<String>) -> Self {
        Self::new(label)
    }

    pub fn new_with_mnemonic(label: impl Into<String>) -> Self {
        let toggle = Self::new(label);
        toggle
            .button()
            .set_use_underline(true)
            .expect("fresh toggle mnemonic policy");
        toggle
    }

    pub fn widget(&self) -> &WidgetState {
        self.inner.button.widget()
    }

    pub fn button(&self) -> Button {
        self.inner.button.clone()
    }

    pub fn downgrade(&self) -> WeakToggleButton {
        WeakToggleButton {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn label(&self) -> String {
        self.inner.button.label()
    }

    pub fn set_label(&self, label: impl Into<String>) -> Result<(), WidgetError> {
        self.inner.button.set_label(label)
    }

    pub fn connect_label_changed(
        &self,
        callback: impl Fn(&PropertyChange<String>) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.inner.button.connect_label_changed(callback)
    }

    pub fn disconnect_label_changed(&self, id: HandlerId) -> bool {
        self.inner.button.disconnect_label_changed(id)
    }

    pub fn is_active(&self) -> bool {
        self.inner.active.get()
    }

    /// Direct assignment emits the real button click path while hidden or insensitive;
    /// the toggle class commits state before ordinary clicked observers.
    pub fn set_active(&self, active: bool) -> Result<(), WidgetError> {
        self.widget().ensure_live()?;
        if self.is_active() != active {
            self.inner.button.clicked()?;
            // gtk_toggle_button_set_active notifies active again after the click's own notify.
            self.notify_active();
        }
        Ok(())
    }

    // Composite owners can synchronize their private toggle without a new click.
    pub(crate) fn synchronize_active(&self, active: bool) -> Result<(), WidgetError> {
        if let Some(change) = self.commit_active(active)? {
            self.emit_active(&change);
        }
        Ok(())
    }

    // Composite click classes commit before their own ordered callback delivery.
    pub(crate) fn commit_active(
        &self,
        active: bool,
    ) -> Result<Option<PropertyChange<bool>>, WidgetError> {
        self.widget().ensure_live()?;
        let previous = self.inner.active.replace(active);
        set_state_flag(self.widget(), WidgetStateFlags::CHECKED, active);
        Ok((previous != active).then_some(PropertyChange {
            previous,
            current: active,
        }))
    }

    fn emit_toggled_signal(&self, change: &PropertyChange<bool>) {
        let _ = self.widget().queue_draw();
        let class = self.inner.class.borrow().clone();
        if let Some(class) = class {
            class.toggled(self);
        }
        self.inner.toggled.emit(change);
    }

    fn notify_toggle_property(&self, name: &'static str, value: bool) {
        self.widget().notify_property(name);
        self.inner
            .property_notify
            .emit(&TogglePropertyNotification { name, value });
    }

    pub(crate) fn notify_active(&self) {
        self.notify_toggle_property("active", self.is_active());
    }

    pub(crate) fn emit_active(&self, change: &PropertyChange<bool>) {
        self.emit_toggled_signal(change);
        self.notify_toggle_property("active", change.current);
    }

    pub fn toggled(&self) -> Result<(), WidgetError> {
        self.widget().ensure_live()?;
        let active = self.is_active();
        self.emit_toggled_signal(&PropertyChange {
            previous: active,
            current: active,
        });
        Ok(())
    }

    pub fn connect_toggled(
        &self,
        callback: impl Fn(&PropertyChange<bool>) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.widget().connect_live(&self.inner.toggled, callback)
    }

    pub fn disconnect_toggled(&self, id: HandlerId) -> bool {
        self.inner.toggled.disconnect(id)
    }

    /// The toggled after phase: runs behind every ordinary toggled handler.
    pub fn connect_toggled_after(
        &self,
        callback: impl Fn(&PropertyChange<bool>) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.widget().ensure_live()?;
        Ok(self.inner.toggled.connect_after(callback))
    }

    /// Observe accepted clicks after active-state callbacks finish.
    pub fn connect_clicked(
        &self,
        callback: impl Fn(&()) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.inner.button.connect_clicked(callback)
    }

    pub fn disconnect_clicked(&self, id: HandlerId) -> bool {
        self.inner.button.disconnect_clicked(id)
    }

    pub fn activate(&self) -> Result<(), WidgetError> {
        self.widget().ensure_interactive()?;
        self.inner.button.clicked()
    }

    pub fn set_class(&self, class: Option<Rc<dyn ToggleButtonClass>>) -> Result<(), WidgetError> {
        self.widget().ensure_live()?;
        self.inner.class.replace(class);
        Ok(())
    }

    pub fn get_inconsistent(&self) -> bool {
        self.inner.inconsistent.get()
    }

    pub fn get_mode(&self) -> bool {
        self.inner.draw_indicator.get()
    }

    pub fn set_inconsistent(&self, value: bool) -> Result<(), WidgetError> {
        self.widget().ensure_live()?;
        if self.inner.inconsistent.replace(value) == value {
            return Ok(());
        }
        set_state_flag(self.widget(), WidgetStateFlags::INCONSISTENT, value);
        self.widget().queue_draw()?;
        self.notify_toggle_property("inconsistent", value);
        Ok(())
    }

    pub fn set_mode(&self, value: bool) -> Result<(), WidgetError> {
        self.widget().ensure_live()?;
        if self.inner.draw_indicator.replace(value) == value {
            return Ok(());
        }
        self.widget().queue_resize()?;
        self.widget().queue_draw()?;
        self.notify_toggle_property("draw-indicator", value);
        Ok(())
    }

    pub fn toggle_property(&self, name: &str) -> Option<bool> {
        match name {
            "active" => Some(self.is_active()),
            "inconsistent" => Some(self.get_inconsistent()),
            "draw-indicator" => Some(self.get_mode()),
            _ => None,
        }
    }

    /// One property write with notifications frozen until it finishes; draw-indicator has no
    /// explicit-notify flag, so GObject notifies it on every accepted write.
    pub fn set_toggle_property(&self, name: &str, value: bool) -> Result<(), WidgetError> {
        let freeze = self.widget().freeze_property_notify();
        let result = match name {
            "active" => self.set_active(value),
            "inconsistent" => self.set_inconsistent(value),
            "draw-indicator" => self
                .set_mode(value)
                .map(|()| self.widget().notify_property("draw-indicator")),
            _ => Err(WidgetError::HierarchyUnavailable),
        };
        drop(freeze);
        result
    }

    pub fn connect_toggle_property_notify(
        &self,
        callback: impl Fn(&TogglePropertyNotification) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.widget()
            .connect_live(&self.inner.property_notify, callback)
    }

    pub fn disconnect_toggle_property_notify(&self, id: HandlerId) -> bool {
        self.inner.property_notify.disconnect(id)
    }
}
