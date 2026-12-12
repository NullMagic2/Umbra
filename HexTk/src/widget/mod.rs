//! Module: hex_toolkit::widget
//! Purpose: Own base widget state, lifecycle, class construction and shared widget types.
//! Created: 2026-10-05
//! Architecture: Parent claims and Signal dispatch connect owning bodies to explicit
//! input, text, rendering and native services. Child modules add Label, Button and
//! grouped WidgetState behavior; widget_object owns owning-body traversal.
//! GTK3.24.52 gtkwidget, gtklabel, gtkbutton and gtkmnemonichash semantics derive
//! from GTK contributors, LGPL-2.0-or-later. Notification ordering follows GLib
//! 2.84 gobject/gsignal, LGPL-2.1-or-later; no legacy implementation is bundled.
//! Complete automatic native bootstrap, class lifecycle and painting remain partial.

use crate::box_layout::BoxOrientation;
use crate::event_controller::PropagationPhase;
use crate::gdk_event::{GdkEvent, GdkEventPayload, GdkEventType};
use crate::identity::OwnerId;
use crate::layout::{MAX_PIXEL_COUNT, RequestedSize};
use crate::signal::{HandlerId, Signal};
use crate::text_layout::TextEllipsizeMode;
use crate::widget_layout::{
    WidgetAlignment, WidgetExpansion, WidgetLayoutAxis, WidgetLayoutError, WidgetLayoutProperties,
    WidgetMargins, WidgetSizeRequest,
};
use crate::widget_object::{OwnedWidget, WeakOwnedWidget};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::{Rc, Weak};
use std::sync::Arc;

mod button;
mod dnd;
mod focus;
mod frame;
mod label;
mod native;
mod signals;
mod state;
mod style;
mod tooltip;

pub(crate) use button::content_geometry;
pub use button::*;
pub use dnd::*;
pub use focus::*;
pub use frame::*;
pub use label::*;
pub use native::*;
pub use signals::*;
pub use state::*;
pub use style::*;
pub use tooltip::*;

const WIDGET_NATIVE_LIFECYCLE_COUNT: usize = 4;
const WIDGET_BASE_TYPE_NAME: &str = "GtkWidget";
const WIDGET_HELP_F1_KEYVAL: u32 = 0xffbe;
const WIDGET_HELP_KP_F1_KEYVAL: u32 = 0xff91;
const KEYNAV_CURSOR_ONLY_SETTING: &str = "gtk-keynav-cursor-only";
const LABEL_CENTER_ALIGNMENT: f32 = 0.5;
const BUTTON_CENTER_ALIGNMENT: f32 = 0.5;
const BUTTON_NOTIFY_DETAILS: [&str; 11] = [
    "label",
    "use-underline",
    "use-stock",
    "image",
    "image-position",
    "always-show-image",
    "relief",
    "xalign",
    "yalign",
    "action-name",
    "action-target",
];
const LABEL_DEFAULT_LINES: i32 = -1;
const LABEL_DEFAULT_WIDTH_CHARS: i32 = -1;
const LABEL_ACTIVATE_LINK_KEYS: [u32; 3] = [0xff0d, 0xfe34, 0xff8d];
pub const WIDGET_DEFAULT_STYLE_CLASS: &str = "default";

/// Previous and committed values of one property transition, delivered to change observers.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PropertyChange<T> {
    pub previous: T,
    pub current: T,
}

/// Shared base property and terminal changes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WidgetChange {
    Visible(PropertyChange<bool>),
    ChildVisible(PropertyChange<bool>),
    Sensitive(PropertyChange<bool>),
    FocusOnClick(PropertyChange<bool>),
    CanDefault(PropertyChange<bool>),
    ReceivesDefault(PropertyChange<bool>),
    /// Base layout policy committed; does not imply a native resize/allocation.
    Layout(PropertyChange<WidgetLayoutProperties>),
    /// Explicit destruction occurred for the first time.
    Destroyed,
}

/// Why a mutation or user activation was refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WidgetError {
    InvalidMarkup,
    /// A local container already owns this state as its child.
    AlreadyParented,
    ToplevelParent,
    /// Container attachment would make a widget its own ancestor.
    ParentCycle,
    /// An internal container mutation did not match the exact admission owner.
    ParentMismatch,
    /// A required ancestor, owner body or service is no longer available.
    HierarchyUnavailable,
    Destroyed,
    Hidden,
    Insensitive,
    /// A checked widget revision or epoch cannot advance; nothing was changed.
    RevisionExhausted,
}

impl std::fmt::Display for WidgetError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::InvalidMarkup => "label markup could not be decoded",
            Self::AlreadyParented => "widget already has a concrete parent",
            Self::ToplevelParent => "a top-level widget cannot become a container child",
            Self::ParentCycle => "widget parenting would create an ancestor cycle",
            Self::ParentMismatch => "widget parent claim belongs to another owner",
            Self::HierarchyUnavailable => "widget ancestor, owner or service is unavailable",
            Self::Destroyed => "widget destruction is terminal",
            Self::Hidden => "widget or concrete ancestor is concealed",
            Self::Insensitive => "widget or concrete ancestor is insensitive",
            Self::RevisionExhausted => "widget revision or epoch cannot advance",
        };
        formatter.write_str(message)
    }
}

impl std::error::Error for WidgetError {}

// Epoch steps a claim needs: its own and its later release.
const PARENT_EPOCH_CLAIM_STEPS: u64 = 2;

/// Why a parent capture no longer matches its widget.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WidgetParentEpochError {
    Foreign,
    /// The widget was dropped or destroyed.
    Expired,
    /// A container claimed or released the widget since the capture, even back to the same parent.
    Reparented,
}

/// A widget's container parent and parent epoch at one moment. Checking compares epochs, so a
/// transient remove and re-add is detected with no observer or callback.
#[derive(Clone)]
pub struct WidgetParentCapture {
    widget: WeakWidgetState,
    parent: Option<WeakWidgetState>,
    epoch: u64,
}

impl WidgetParentCapture {
    pub fn capture(widget: &WidgetState) -> Self {
        Self {
            widget: widget.downgrade(),
            parent: widget.container_parent().map(|parent| parent.downgrade()),
            epoch: widget.parent_epoch(),
        }
    }

    pub const fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn parent(&self) -> Option<WidgetState> {
        self.parent.as_ref().and_then(WeakWidgetState::upgrade)
    }

    pub fn check(&self, widget: &WidgetState) -> Result<(), WidgetParentEpochError> {
        let owner = self
            .widget
            .upgrade()
            .ok_or(WidgetParentEpochError::Expired)?;
        if !owner.shares_state_with(widget) {
            return Err(WidgetParentEpochError::Foreign);
        }
        if owner.is_destroyed() {
            return Err(WidgetParentEpochError::Expired);
        }
        if owner.parent_epoch() != self.epoch {
            return Err(WidgetParentEpochError::Reparented);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum WidgetEventKind {
    ButtonPress,
    ButtonRelease,
    Motion,
    Scroll,
    Touch,
    Delete,
    Destroy,
    KeyPress,
    KeyRelease,
    Enter,
    Leave,
    FocusIn,
    FocusOut,
    Configure,
    Map,
    Unmap,
    WindowState,
    Property,
    SelectionClear,
    SelectionRequest,
    SelectionNotify,
    ProximityIn,
    ProximityOut,
    Visibility,
    GrabBroken,
    Damage,
}

#[derive(Clone)]
pub struct WidgetEvent {
    pub widget: WidgetState,
    pub event: GdkEvent,
    pub target: bool,
}

pub enum WidgetClassError {
    Widget(WidgetError),
    Layout(WidgetLayoutError),
    SizeGroup(Box<crate::size_group::SizeGroupError>),
    Native(Box<WidgetNativeError>),
    ContainerDraw(Box<crate::container::ContainerDrawFailure>),
    ContainerResize(Box<crate::container::ContainerError>),
    Style(Box<WidgetStyleError>),
    LabelRender(Box<LabelRenderError>),
    Popover(Box<crate::popover::PopoverError>),
    Menu(Box<crate::menu::MenuError>),
    Drawing(Box<dyn std::error::Error>),
    StaleOperation,
    InvalidRequest,
}

impl std::fmt::Debug for WidgetClassError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Widget(error) => error.fmt(f),
            Self::Layout(error) => error.fmt(f),
            Self::SizeGroup(error) => error.fmt(f),
            Self::Native(error) => error.fmt(f),
            Self::ContainerDraw(error) => error.fmt(f),
            Self::ContainerResize(error) => error.fmt(f),
            Self::Style(error) => error.fmt(f),
            Self::LabelRender(error) => error.fmt(f),
            Self::Popover(error) => error.fmt(f),
            Self::Menu(error) => error.fmt(f),
            Self::Drawing(error) => write!(f, "widget drawing: {error}"),
            Self::StaleOperation => f.write_str("widget class source changed"),
            Self::InvalidRequest => f.write_str("widget class returned an invalid size"),
        }
    }
}

impl std::fmt::Display for WidgetClassError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for WidgetClassError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(error) => Some(error),
            Self::Layout(error) => Some(error),
            Self::SizeGroup(error) => Some(error.as_ref()),
            Self::Native(error) => Some(error.as_ref()),
            Self::ContainerDraw(error) => Some(error.as_ref()),
            Self::ContainerResize(error) => Some(error.as_ref()),
            Self::Style(error) => Some(error.as_ref()),
            Self::LabelRender(error) => Some(error.as_ref()),
            Self::Popover(error) => Some(error.as_ref()),
            Self::Menu(error) => Some(error.as_ref()),
            Self::Drawing(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

impl From<WidgetError> for WidgetClassError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<WidgetLayoutError> for WidgetClassError {
    fn from(error: WidgetLayoutError) -> Self {
        Self::Layout(error)
    }
}

impl From<crate::menu::MenuError> for WidgetClassError {
    fn from(error: crate::menu::MenuError) -> Self {
        Self::Menu(Box::new(error))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WidgetLifecycleKind {
    Show,
    Hide,
    Destroy,
    GrabFocus,
}

#[derive(Clone)]
pub struct WidgetLifecycle {
    pub widget: WidgetState,
    pub kind: WidgetLifecycleKind,
}

pub type WidgetNativeClassFuture<'a> = std::pin::Pin<
    Box<
        dyn std::future::Future<Output = Result<Option<crate::x11::X11Request>, WidgetNativeError>>
            + 'a,
    >,
>;

/// Integer position of a child window inside its parent window, in logical pixels.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WidgetWindowOrigin {
    pub x: i32,
    pub y: i32,
}

pub trait WidgetClass {
    fn parent_set(&self, _event: &WidgetParentEvent) {}

    fn hierarchy_changed(&self, _event: &WidgetParentEvent) {}

    fn screen_changed(&self, _event: &WidgetParentEvent) {}

    fn composited_changed(&self, _widget: &WidgetState) -> Result<(), WidgetNativeError> {
        Ok(())
    }

    fn realize(&self, widget: &WidgetState) -> Result<(), WidgetNativeError> {
        widget.realize_default()
    }

    fn map<'a>(&'a self, widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(widget.map_default())
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(widget.unmap_default())
    }

    fn unrealize<'a>(&'a self, widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(widget.unrealize_default())
    }

    fn get_accessible(
        &self,
        widget: &WidgetState,
    ) -> Result<crate::accessibility::Accessible, WidgetAccessibleError> {
        widget.get_accessible_default()
    }

    fn drag_begin(&self, _event: &WidgetDragSourceEvent) {}

    fn drag_end(&self, _event: &WidgetDragSourceEvent) {}

    fn drag_data_delete(&self, _event: &WidgetDragSourceEvent) {}

    fn drag_data_get(&self, _request: &WidgetDragDataRequest) {}

    fn drag_motion(&self, _event: &WidgetDragDestinationEvent) -> bool {
        false
    }

    fn drag_drop(&self, _event: &WidgetDragDestinationEvent) -> bool {
        false
    }

    fn drag_failed(&self, _event: &WidgetDragFailure) -> bool {
        false
    }

    fn drag_leave(&self, _event: &WidgetDragLeave) {}

    fn drag_data_received(&self, _event: &WidgetDragDataReceived) {}

    fn selection_get(&self, _request: &WidgetSelectionGet) {}

    fn selection_received(&self, _event: &WidgetSelectionReceived) {}

    fn style_updated(&self, _widget: &WidgetState) {}

    fn style_set(
        &self,
        _widget: &WidgetState,
        _previous: Option<&crate::legacy_style::LegacyStyle>,
    ) {
    }

    fn compute_expand(
        &self,
        widget: &WidgetState,
        horizontal: &mut bool,
        vertical: &mut bool,
    ) -> Result<(), WidgetClassError> {
        widget.compute_expand_default(horizontal, vertical)
    }

    fn focus(&self, request: &WidgetFocusRequest) -> Result<bool, WidgetError> {
        request.widget.focus_class_default(request.direction)
    }

    fn move_focus(&self, request: &WidgetFocusRequest) -> Result<(), WidgetError> {
        request.widget.move_focus_default(request.direction)
    }

    /// gtk_widget_real_keynav_failed: Tab never stops; arrows ring the bell and stop unless
    /// gtk-keynav-cursor-only asks arrows to move on like Tab.
    fn keynav_failed(&self, request: &WidgetFocusRequest) -> Result<bool, WidgetError> {
        if matches!(
            request.direction,
            WidgetFocusDirection::TabForward | WidgetFocusDirection::TabBackward
        ) || request
            .widget
            .setting_boolean(KEYNAV_CURSOR_ONLY_SETTING, false)
        {
            return Ok(false);
        }
        if let Err(error) = request.widget.request_error_bell() {
            *request.widget.inner.navigation.bell_error.borrow_mut() = Some(error);
        }
        Ok(true)
    }

    fn popup_menu(&self, _widget: &WidgetState) -> Result<bool, WidgetError> {
        Ok(false)
    }

    fn can_activate_accel(&self, request: &WidgetAccelRequest) -> Result<bool, WidgetError> {
        request.widget.can_activate_accel_default()
    }

    /// Opt in when the class can draw into a clipped parent without an
    /// isolated group. Custom classes and linear-light images keep isolation.
    fn can_draw_directly(&self) -> bool {
        false
    }

    fn draw(&self, _draw: &WidgetDraw) -> bool {
        false
    }

    fn draw_checked(&self, draw: &WidgetDraw) -> Result<bool, WidgetClassError> {
        Ok(self.draw(draw))
    }

    fn state_flags_changed(&self, _change: &WidgetStateFlagsChange) {}

    fn state_changed(&self, _widget: &WidgetState, _previous: WidgetLegacyState) {}

    fn mnemonic_activate(
        &self,
        widget: &WidgetState,
        group_cycling: bool,
    ) -> Result<bool, WidgetError> {
        widget.mnemonic_activate_default(group_cycling)
    }

    fn show_help(&self, request: &WidgetHelpRequest) -> Result<bool, WidgetTooltipError> {
        request.widget.show_help_default(request.kind)
    }

    fn query_tooltip(&self, query: &WidgetTooltipQuery) -> Result<bool, WidgetTooltipError> {
        query.widget.query_tooltip_default(query)
    }

    fn child_notify(&self, _notification: &WidgetChildNotification) {}

    fn dispatch_child_properties_changed(
        &self,
        widget: &WidgetState,
        properties: &[Rc<str>],
    ) -> Result<(), WidgetError> {
        widget.dispatch_child_notifications_default(properties)
    }

    fn show(&self, widget: &WidgetState) -> Result<(), WidgetError> {
        widget.commit_visibility(true)
    }

    /// False selects the concrete body's inherited recursive policy. An override
    /// returns true after handling the operation, including any chosen children.
    fn show_all(&self, _widget: &WidgetState) -> Result<bool, WidgetError> {
        Ok(false)
    }

    fn hide(&self, widget: &WidgetState) -> Result<(), WidgetError> {
        widget.commit_visibility(false)
    }

    fn destroy(&self, _widget: &WidgetState) {}

    // Parent disposal retires class-owned user registries after destroy delivery.
    fn retire_signal_handlers(&self, _widget: &WidgetState) {}

    fn grab_focus(&self, widget: &WidgetState) -> Result<bool, WidgetError> {
        widget.grab_focus_default()
    }

    fn grab_notify(&self, widget: &WidgetState, was_shadowed: bool) {
        widget.button_grab_notify_default(was_shadowed);
    }

    fn direction_changed(
        &self,
        widget: &WidgetState,
        _previous: crate::widget_layout::WidgetLayoutDirection,
    ) {
        let _ = widget.queue_resize();
    }

    fn event(&self, _event: &WidgetEvent) -> bool {
        false
    }

    fn button_press_event(&self, event: &WidgetEvent) -> bool {
        event.widget.button_event_default(event)
    }

    fn button_release_event(&self, event: &WidgetEvent) -> bool {
        event.widget.button_event_default(event)
    }

    fn motion_notify_event(&self, event: &WidgetEvent) -> bool {
        event.widget.button_event_default(event)
    }

    fn scroll_event(&self, event: &WidgetEvent) -> bool {
        event
            .widget
            .dispatch_event_controllers(&event.event, PropagationPhase::Bubble)
    }

    fn touch_event(&self, event: &WidgetEvent) -> bool {
        event.widget.touch_event_default(event)
    }

    fn delete_event(&self, _event: &WidgetEvent) -> bool {
        false
    }

    fn destroy_event(&self, _event: &WidgetEvent) -> bool {
        false
    }

    fn key_press_event(&self, event: &WidgetEvent) -> bool {
        event.widget.key_event_default(event)
    }

    fn key_release_event(&self, event: &WidgetEvent) -> bool {
        event.widget.key_event_default(event)
    }

    fn enter_notify_event(&self, event: &WidgetEvent) -> bool {
        event.widget.button_event_default(event)
    }

    fn leave_notify_event(&self, event: &WidgetEvent) -> bool {
        event.widget.button_event_default(event)
    }

    fn focus_in_event(&self, event: &WidgetEvent) -> bool {
        let _ = event.widget.queue_draw();
        false
    }

    fn focus_out_event(&self, event: &WidgetEvent) -> bool {
        let _ = event.widget.queue_draw();
        false
    }

    fn configure_event(&self, _event: &WidgetEvent) -> bool {
        false
    }

    fn map_event(&self, _event: &WidgetEvent) -> bool {
        false
    }

    fn unmap_event(&self, _event: &WidgetEvent) -> bool {
        false
    }

    fn window_state_event(&self, _event: &WidgetEvent) -> bool {
        false
    }

    fn property_notify_event(&self, _event: &WidgetEvent) -> bool {
        false
    }

    fn selection_clear_event(&self, event: &WidgetEvent) -> bool {
        event.widget.selection_clear_event_default(event)
    }

    fn selection_request_event(&self, event: &WidgetEvent) -> bool {
        event.widget.selection_request_event_default(event)
    }

    fn selection_notify_event(&self, event: &WidgetEvent) -> bool {
        event.widget.selection_notify_event_default(event)
    }

    fn proximity_in_event(&self, _event: &WidgetEvent) -> bool {
        false
    }

    fn proximity_out_event(&self, _event: &WidgetEvent) -> bool {
        false
    }

    fn visibility_notify_event(&self, _event: &WidgetEvent) -> bool {
        false
    }

    fn grab_broken_event(&self, event: &WidgetEvent) -> bool {
        event.widget.button_event_default(event)
    }

    fn damage_event(&self, _event: &WidgetEvent) -> bool {
        false
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: crate::geometry::GdkRectangle,
        _baseline: i32,
    ) -> Result<(), WidgetClassError> {
        widget.size_allocate_default(allocation)
    }

    /// Raster stand-in for gdk_window_get_position: where, in its own window, the parent keeps
    /// the window holding this child (scrolled bin, border, header); None if not expressible.
    fn raster_child_window_origin(
        &self,
        _widget: &WidgetState,
        _child: &WidgetState,
    ) -> Option<WidgetWindowOrigin> {
        Some(WidgetWindowOrigin::default())
    }

    /// GtkContainer check_resize for a widget that is not a tagged Container, run by the layout
    /// phase when it needs allocation. False lets the phase reallocate its current allocation.
    fn check_resize(&self, _widget: &WidgetState) -> Result<bool, WidgetClassError> {
        Ok(false)
    }

    fn get_request_mode(&self, _widget: &WidgetState) -> crate::widget_layout::WidgetRequestMode {
        crate::widget_layout::WidgetRequestMode::ConstantSize
    }

    fn get_preferred_width(&self, _widget: &WidgetState) -> crate::widget_layout::WidgetAxisSize {
        crate::widget_layout::WidgetAxisSize {
            minimum: 0,
            natural: 0,
        }
    }

    fn get_preferred_height(&self, _widget: &WidgetState) -> crate::widget_layout::WidgetAxisSize {
        crate::widget_layout::WidgetAxisSize {
            minimum: 0,
            natural: 0,
        }
    }

    fn get_preferred_width_for_height(
        &self,
        widget: &WidgetState,
        _height: i32,
    ) -> crate::widget_layout::WidgetAxisSize {
        self.get_preferred_width(widget)
    }

    fn get_preferred_height_for_width(
        &self,
        widget: &WidgetState,
        _width: i32,
    ) -> crate::widget_layout::WidgetAxisSize {
        self.get_preferred_height(widget)
    }

    // Classes with a combined baseline measurement opt in here; delegating classes keep their
    // parent's capability, legacy-only overrides do not inherit it.
    fn has_baseline_support(&self, _widget: &WidgetState) -> bool {
        false
    }

    fn get_preferred_height_and_baseline_for_width(
        &self,
        widget: &WidgetState,
        width: i32,
    ) -> (
        crate::widget_layout::WidgetAxisSize,
        crate::widget_layout::WidgetBaselines,
    ) {
        (
            if width < 0 {
                self.get_preferred_height(widget)
            } else {
                self.get_preferred_height_for_width(widget, width)
            },
            crate::widget_layout::WidgetBaselines {
                minimum: crate::widget_layout::NO_WIDGET_BASELINE,
                natural: crate::widget_layout::NO_WIDGET_BASELINE,
            },
        )
    }

    fn adjust_size_request(
        &self,
        widget: &WidgetState,
        axis: WidgetLayoutAxis,
        request: crate::widget_layout::WidgetAxisSize,
    ) -> Result<crate::widget_layout::WidgetAxisSize, WidgetLayoutError> {
        crate::container::adjust_container_size_request(widget, axis, request)
    }

    fn adjust_size_allocation(
        &self,
        widget: &WidgetState,
        axis: WidgetLayoutAxis,
        allocation: crate::widget_layout::WidgetAxisAllocation,
    ) -> Result<crate::widget_layout::WidgetAxisAllocation, WidgetLayoutError> {
        crate::container::adjust_container_size_allocation(widget, axis, allocation)
    }

    fn adjust_baseline_request(
        &self,
        widget: &WidgetState,
        baselines: crate::widget_layout::WidgetBaselines,
    ) -> Result<crate::widget_layout::WidgetBaselines, WidgetLayoutError> {
        crate::container::adjust_container_baseline_request(widget, baselines)
    }

    fn adjust_baseline_allocation(
        &self,
        widget: &WidgetState,
        baseline: i32,
    ) -> Result<i32, WidgetLayoutError> {
        crate::container::adjust_container_baseline_allocation(widget, baseline)
    }
}

struct StandardWidgetClass;

impl WidgetClass for StandardWidgetClass {}

struct ContainerParent {
    owner: OwnerId,
    parent: WeakWidgetState,
}

struct WidgetInner {
    size_group_owner: RefCell<Option<crate::size_group::SizeGroupWidgetOwner>>,
    input_policy: WidgetInputPolicy,
    event_coordinates: RefCell<Option<crate::event_controller::WeakEventCoordinates>>,
    drag: WidgetDragState,
    selection: WidgetSelectionState,
    grab_notifications: WidgetGrabNotifications,
    navigation: WidgetNavigation,
    frame: WidgetFrameState,
    styling: WidgetStyling,
    composite: WidgetCompositeState,
    class: Rc<dyn WidgetClass>,
    size_group: RefCell<
        Option<(
            crate::size_group::WeakSizeGroupRegistry,
            crate::size_group::SizeGroupWidgetId,
        )>,
    >,
    generic_event: Signal<WidgetEvent, bool>,
    specific_events: RefCell<BTreeMap<WidgetEventKind, Signal<WidgetEvent, bool>>>,
    after_event: Signal<WidgetEvent>,
    direction: Cell<Option<crate::widget_layout::WidgetLayoutDirection>>,
    direction_defaults: RefCell<Option<WidgetDirectionDefaults>>,
    direction_changed: Signal<PropertyChange<crate::widget_layout::WidgetLayoutDirection>>,
    lifecycle: WidgetLifecycleSignal<WidgetLifecycle>,
    grab_focus: Signal<WidgetState>,
    grab_focus_after: Signal<WidgetState>,
    grab_focus_active: RefCell<Vec<Rc<Cell<bool>>>>,
    mapping_changed: Signal<PropertyChange<bool>>,
    notifications: WidgetNotifications,
    name: RefCell<Option<Rc<str>>>,
    layout_notification_policy: Cell<Option<LayoutNotificationPolicy>>,
    can_focus: Cell<bool>,
    has_focus: Cell<bool>,
    mnemonic_labels: RefCell<Vec<WeakLabel>>,
    mnemonic_target_watchers: RefCell<Vec<WeakLabel>>,
    child_notifications: Signal<WidgetChildNotification>,
    child_notify_emissions: RefCell<BTreeMap<Rc<str>, Rc<ChildNotifyEmission>>>,
    child_notify_freezes: Cell<usize>,
    child_notify_pending: RefCell<Vec<PendingChildNotification>>,
    window: RefCell<Option<crate::window::WeakWindow>>,
    // The GtkWindow this widget is the body of; kept while a plug joins a socket as a child.
    window_body: RefCell<Option<crate::window::WeakWindow>>,
    parent_lifecycle: WidgetParentLifecycleState,
    container_parent: RefCell<Option<ContainerParent>>,
    parent_epoch: Cell<u64>,
    container_children: RefCell<Vec<WeakWidgetState>>,
    direct_child_owner: OwnerId,
    visible: Cell<bool>,
    no_show_all: Cell<bool>,
    no_show_all_changed: Signal<PropertyChange<bool>>,
    child_visible: Cell<bool>,
    child_visibility: WidgetChildVisibilityState,
    sensitive: Cell<bool>,
    focus_on_click: Cell<bool>,
    can_default: Cell<bool>,
    receives_default: Cell<bool>,
    has_default: Cell<bool>,
    destroyed: Cell<bool>,
    in_destruction: Cell<bool>,
    disposing: Cell<bool>,
    layout: Cell<WidgetLayoutProperties>,
    layout_revision: Cell<u64>,
    allocation_needed: Cell<bool>,
    allocation: Cell<crate::geometry::GdkRectangle>,
    clip: Cell<crate::geometry::GdkRectangle>,
    allocated_baseline: Cell<i32>,
    allocated_size: Cell<crate::geometry::GdkRectangle>,
    allocated_size_baseline: Cell<i32>,
    allocated: Signal<crate::geometry::GdkRectangle>,
    changed: Signal<WidgetChange>,
    controllers: RefCell<Vec<crate::event_controller::EventController>>,
    native: RefCell<WidgetNativeState>,
    native_lifecycle: WidgetNativeLifecycleState,
    compositing: WidgetCompositingState,
    scale_observation: WidgetScaleObservation,
    action_groups: RefCell<BTreeMap<String, crate::action::WidgetActionGroup>>,
    action_binding: RefCell<WidgetActionBinding>,
    action_binding_changed: Signal<WidgetActionChange>,
    mnemonic_action: Signal<bool, bool>,
    activation: RefCell<Option<Rc<WidgetActivationCallback>>>,
    activation_is_class: Cell<bool>,
    label_body: RefCell<Option<WeakLabel>>,
    tool_item: RefCell<Option<crate::tool_item::WeakToolItem>>,
    menu_item: RefCell<Option<crate::menu::MenuItemWidgetTag>>,
    model_button: RefCell<Option<crate::model_button::WeakModelButton>>,
    check_button: RefCell<Option<crate::check_button::WeakCheckButton>>,
    attached_menus: WidgetAttachedMenus,
    mnemonic_targets: RefCell<BTreeMap<u32, Vec<WidgetMnemonicMember>>>,
    tooltip: RefCell<WidgetTooltipState>,
    query_tooltip: Signal<WidgetTooltipQuery, bool>,
}

// Weak target finalization is independent of the public reverse label list.
// Pointer identity is compared only; the finalizing target cannot be upgraded.
impl Drop for WidgetInner {
    fn drop(&mut self) {
        let identity = self as *const WidgetInner;
        let watchers = std::mem::take(self.mnemonic_target_watchers.get_mut());
        for label in watchers.iter().filter_map(WeakLabel::upgrade) {
            let current = label
                .inner
                .mnemonic_widget
                .borrow()
                .as_ref()
                .is_some_and(|target| target.inner.as_ptr() == identity);
            if current {
                label.inner.mnemonic_widget.replace(None);
                let _ = label.notify_mnemonic_widget();
            }
        }
    }
}

/// Shared state starts hidden, child-visible, sensitive, focus-on-click. Detach silently restores
/// child visibility. Destruction hides once, keeps values readable, rejects later mutation.
#[derive(Clone)]
pub struct WidgetState {
    inner: Rc<WidgetInner>,
}

struct WidgetAttachedMenu {
    identity: OwnerId,
    menu: crate::menu::Menu,
}

#[derive(Default)]
struct WidgetAttachedMenus {
    entries: RefCell<Vec<WidgetAttachedMenu>>,
    finalizing: Cell<bool>,
}

impl Drop for WidgetState {
    fn drop(&mut self) {
        if Rc::strong_count(&self.inner) != 1
            || self.inner.attached_menus.finalizing.get()
            || self.inner.attached_menus.entries.borrow().is_empty()
        {
            return;
        }
        // Rc weak upgrades fail inside WidgetInner::drop. Deliver this owned
        // relation's final destruction before losing the final strong anchor.
        self.inner.attached_menus.finalizing.set(true);
        self.destroy();
        self.retire_attached_menus();
    }
}

impl WidgetState {
    pub(crate) fn register_attached_menu(
        &self,
        menu: &crate::menu::Menu,
        identity: OwnerId,
    ) -> Result<(), WidgetError> {
        self.ensure_live()?;
        menu.widget().ensure_live()?;
        let mut entries = self.inner.attached_menus.entries.borrow_mut();
        // Reattachment from the old detacher keeps the existing list slot.
        // The old operation may remove only its own registration identity.
        match entries
            .iter_mut()
            .find(|entry| entry.menu.id() == menu.id())
        {
            Some(entry) => entry.identity = identity,
            None => entries.insert(
                0,
                WidgetAttachedMenu {
                    identity,
                    menu: menu.clone(),
                },
            ),
        }
        Ok(())
    }

    pub(crate) fn unregister_attached_menu(&self, menu: crate::menu::MenuId, identity: OwnerId) {
        let _retired = {
            let mut entries = self.inner.attached_menus.entries.borrow_mut();
            let position = entries
                .iter()
                .position(|entry| entry.identity == identity && entry.menu.id() == menu);
            position.map(|position| entries.remove(position))
        };
    }

    pub(crate) fn attached_menus(&self) -> Vec<crate::menu::Menu> {
        let entries = self.inner.attached_menus.entries.borrow();
        entries.iter().map(|entry| entry.menu.clone()).collect()
    }

    fn retire_attached_menus(&self) {
        let entries = std::mem::take(&mut *self.inner.attached_menus.entries.borrow_mut());
        for entry in entries {
            entry.menu.destroy_attached(entry.identity);
        }
    }
}

#[derive(Clone)]
pub struct WeakWidgetState {
    inner: Weak<WidgetInner>,
}

impl WeakWidgetState {
    /// Return shared state while at least one owner remains, even if destroyed.
    pub fn upgrade(&self) -> Option<WidgetState> {
        self.inner.upgrade().map(|inner| WidgetState { inner })
    }
}

impl Default for WidgetState {
    fn default() -> Self {
        Self::new()
    }
}

impl WidgetState {
    pub(crate) fn shares_state_with(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.inner, &other.inner)
    }
}

impl WidgetState {
    pub(crate) fn has_style_type(&self, expected: &str) -> bool {
        let mut metadata = Some(self.style_class());
        while let Some(current) = metadata {
            if current.0.type_.name() == expected {
                return true;
            }
            metadata = current.0.parent.clone();
        }
        false
    }

    // Only Window construction installs this weak class authority. Discovery
    // follows the actual final root, never the closest tagged ancestor. A toplevel is anchored.
    pub(crate) fn tag_window(&self, window: crate::window::WeakWindow) {
        *self.inner.window_body.borrow_mut() = Some(window.clone());
        *self.inner.window.borrow_mut() = Some(window);
        self.inner.parent_lifecycle.anchored.set(true);
    }

    // _gtk_window_set_is_toplevel (FALSE): a plug joined to a same-process socket is a child,
    // anchored again only when its new parent's hierarchy propagation reaches it.
    pub(crate) fn untag_window(&self) {
        self.inner.window.borrow_mut().take();
        self.inner.parent_lifecycle.anchored.set(false);
    }

    // A concrete tool control identifies its actual owner without retaining it
    // or depending on an icon environment's inventory of unrelated controls.
    pub(crate) fn tag_tool_item(&self, item: crate::tool_item::WeakToolItem) {
        *self.inner.tool_item.borrow_mut() = Some(item);
    }

    pub(crate) fn tool_item_owner(&self) -> Option<crate::tool_item::ToolItem> {
        let owner = self.inner.tool_item.borrow().clone();
        owner.and_then(|owner| owner.upgrade())
    }

    pub(crate) fn tag_menu_item(&self, item: crate::menu::MenuItemWidgetTag) {
        item.parent_changed(
            self.container_parent()
                .is_some_and(|parent| parent.has_style_type("GtkMenuBar")),
        );
        *self.inner.menu_item.borrow_mut() = Some(item);
    }

    pub(crate) fn menu_item_owner(&self) -> Option<crate::menu::MenuItem> {
        let owner = self.inner.menu_item.borrow().clone();
        owner.and_then(|owner| owner.owner())
    }

    pub(crate) fn tag_model_button(&self, button: crate::model_button::WeakModelButton) {
        *self.inner.model_button.borrow_mut() = Some(button);
    }

    pub(crate) fn model_button_owner(&self) -> Option<crate::model_button::ModelButton> {
        let owner = self.inner.model_button.borrow().clone();
        owner.and_then(|owner| owner.upgrade())
    }

    pub(crate) fn tag_check_button(&self, button: crate::check_button::WeakCheckButton) {
        *self.inner.check_button.borrow_mut() = Some(button);
    }

    pub(crate) fn check_button_owner(&self) -> Option<crate::check_button::CheckButton> {
        let owner = self.inner.check_button.borrow().clone();
        owner.and_then(|owner| owner.upgrade())
    }

    pub(crate) fn containing_window(&self) -> Result<Option<crate::window::Window>, WidgetError> {
        let mut root = self.clone();
        loop {
            root.ensure_live()?;
            match root.checked_container_parent()? {
                Some(parent) => root = parent,
                None => break,
            }
        }
        let tagged = root.inner.window.borrow().clone();
        Ok(tagged.and_then(|window| window.upgrade()))
    }

    /// gtk_widget_get_ancestor (widget, GTK_TYPE_WINDOW): the nearest GtkWindow from this widget
    /// up, including a window nested as a child (a plug in a same-process socket).
    pub(crate) fn nearest_window(&self) -> Result<Option<crate::window::Window>, WidgetError> {
        let mut current = Some(self.clone());
        while let Some(widget) = current {
            widget.ensure_live()?;
            let body = widget.inner.window_body.borrow().clone();
            if let Some(window) = body.and_then(|window| window.upgrade()) {
                if window.widget().shares_state_with(&widget) {
                    return Ok(Some(window));
                }
            }
            current = widget.checked_container_parent()?;
        }
        Ok(None)
    }

    pub(crate) fn claim_container_parent(
        &self,
        owner: OwnerId,
        parent: &Self,
    ) -> Result<(), WidgetError> {
        self.validate_container_parent(parent)?;
        {
            let mut children = parent.inner.container_children.borrow_mut();
            children.retain(|child| child.inner.strong_count() != 0);
            children.push(self.downgrade());
        }
        *self.inner.container_parent.borrow_mut() = Some(ContainerParent {
            owner,
            parent: parent.downgrade(),
        });
        self.advance_parent_epoch();
        if let Some(item) = self.inner.menu_item.borrow().as_ref() {
            item.parent_changed(parent.has_style_type("GtkMenuBar"));
        }
        Ok(())
    }

    pub(crate) fn validate_container_parent(&self, parent: &Self) -> Result<(), WidgetError> {
        self.ensure_live()?;
        parent.ensure_live()?;
        if self.is_toplevel() {
            return Err(WidgetError::ToplevelParent);
        }
        if self.has_container_parent() {
            return Err(WidgetError::AlreadyParented);
        }
        if self
            .inner
            .parent_epoch
            .get()
            .checked_add(PARENT_EPOCH_CLAIM_STEPS)
            .is_none()
        {
            return Err(WidgetError::RevisionExhausted);
        }
        let mut ancestor = Some(parent.clone());
        while let Some(candidate) = ancestor {
            if candidate.shares_state_with(self) {
                return Err(WidgetError::ParentCycle);
            }
            ancestor = candidate.checked_container_parent()?;
        }
        Ok(())
    }

    pub(crate) fn release_container_parent(&self, owner: OwnerId) {
        let matches = self
            .inner
            .container_parent
            .borrow()
            .as_ref()
            .is_some_and(|claim| claim.owner == owner);
        if !matches {
            return;
        }
        let parent = self
            .inner
            .container_parent
            .borrow_mut()
            .take()
            .and_then(|claim| claim.parent.upgrade());
        self.advance_parent_epoch();
        // Detaching silently restores child visibility before the parent capture retires.
        self.inner.child_visible.set(true);
        if let Some(item) = self.inner.menu_item.borrow().as_ref() {
            item.parent_changed(false);
        }
        if let Some(parent) = parent {
            let weak = Rc::downgrade(&self.inner);
            parent
                .inner
                .container_children
                .borrow_mut()
                .retain(|child| !Weak::ptr_eq(&child.inner, &weak));
        }
    }

    pub fn is_ancestor(&self, ancestor: &WidgetState) -> Result<bool, WidgetError> {
        let mut node = self.checked_container_parent()?;
        while let Some(current) = node {
            if current.shares_state_with(ancestor) {
                return Ok(true);
            }
            node = current.checked_container_parent()?;
        }
        Ok(false)
    }

    pub fn get_toplevel(&self) -> Result<WidgetState, WidgetError> {
        let mut node = self.clone();
        while let Some(parent) = node.checked_container_parent()? {
            node = parent;
        }
        Ok(node)
    }

    pub fn is_toplevel(&self) -> bool {
        self.inner
            .window
            .borrow()
            .as_ref()
            .and_then(|window| window.upgrade())
            .is_some_and(|window| window.widget().shares_state_with(self))
            || self
                .inner
                .native
                .borrow()
                .invisible_root
                .as_ref()
                .is_some_and(|owner| owner.matches(self))
    }

    pub(crate) fn tag_invisible_root(
        &self,
        owner: crate::invisible::WeakInvisible,
    ) -> Result<(), WidgetError> {
        self.ensure_live()?;
        if !owner.matches(self)
            || self.has_container_parent()
            || self.inner.window.borrow().is_some()
        {
            return Err(WidgetError::HierarchyUnavailable);
        }
        self.inner.native.borrow_mut().invisible_root = Some(owner);
        self.inner.parent_lifecycle.anchored.set(true);
        Ok(())
    }

    pub(crate) fn ensure_ancestry_live(&self) -> Result<(), WidgetError> {
        self.check_ancestry(false, false)
    }

    // A non-Window root retains weak default-group authority. Rebinding refuses
    // existing grab records; an actual Window keeps its own environment.
    pub fn bind_window_environment(
        &self,
        environment: &crate::window_group::WindowEnvironment,
    ) -> Result<(), crate::window_group::WindowGroupError> {
        self.ensure_ancestry_live()?;
        let root = self.get_toplevel()?;
        let group = environment.default_group();
        if let Some(window) = root.containing_window()? {
            if !window.environment().default_group().same_group(&group) {
                return Err(crate::window_group::WindowGroupError::NotMember);
            }
            return Ok(());
        }
        let previous = root
            .inner
            .navigation
            .default_input_group
            .borrow()
            .clone()
            .and_then(|group| group.upgrade());
        if let Some(previous) = previous {
            if previous.same_group(&group) {
                return Ok(());
            }
            if !previous.capture_root_grabs(&root, None)?.is_empty() {
                return Err(crate::window_group::WindowGroupError::StaleOperation);
            }
        }
        *root.inner.navigation.default_input_group.borrow_mut() = Some(group.downgrade());
        Ok(())
    }

    pub(crate) fn input_window_group(
        &self,
    ) -> Result<Option<crate::window_group::WindowGroup>, WidgetError> {
        self.ensure_ancestry_live()?;
        if let Some(window) = self.containing_window()? {
            return Ok(Some(window.get_group()));
        }
        let root = self.get_toplevel()?;
        let group = root.inner.navigation.default_input_group.borrow().clone();
        Ok(group.and_then(|group| group.upgrade()))
    }

    pub(crate) fn ordinary_grab_id(&self) -> Option<OwnerId> {
        self.inner.navigation.ordinary_grab.get()
    }

    pub(crate) fn set_ordinary_grab_id(&self, id: Option<OwnerId>) {
        self.inner.navigation.ordinary_grab.set(id);
    }

    pub fn event_is_shadowed(
        &self,
        device: Option<&crate::gdk_device::GdkDevice>,
    ) -> Result<bool, WidgetError> {
        self.ensure_live()?;
        match self.input_window_group()? {
            Some(group) => group.widget_is_shadowed(self, device),
            None => Ok(false),
        }
    }

    // An unbound non-Window root uses the caller's default-group authority.
    // Device shadowing excludes the separate event-routing block-others policy.
    pub fn device_is_shadowed(
        &self,
        device: &crate::gdk_device::GdkDevice,
        environment: &crate::window_group::WindowEnvironment,
    ) -> Result<bool, WidgetError> {
        self.ensure_live()?;
        if !self.get_realized() {
            return Ok(true);
        }
        let group = match self.input_window_group()? {
            Some(group) => group,
            None => environment.default_group(),
        };
        group.widget_device_is_shadowed(self, device)
    }

    pub fn has_grab(&self) -> Result<bool, WidgetError> {
        Ok(self.ordinary_grab_id().is_some())
    }

    pub fn grab_add(&self) -> Result<bool, crate::window_group::WindowGroupError> {
        self.ensure_live()?;
        if self.ordinary_grab_id().is_some() || !self.is_effectively_sensitive() {
            return Ok(false);
        }
        let group = self
            .input_window_group()?
            .ok_or(crate::window_group::WindowGroupError::NotMember)?;
        group.add_grab(&self.capture_owning_body()?)
    }

    pub fn grab_remove(&self) -> Result<bool, WidgetError> {
        if self.ordinary_grab_id().is_none() {
            return Ok(false);
        }
        let group = self
            .input_window_group()?
            .ok_or(WidgetError::HierarchyUnavailable)?;
        group.remove_grab_checked(self)
    }

    pub fn has_container_parent(&self) -> bool {
        self.inner.container_parent.borrow().is_some()
    }

    // A claim is admitted only with headroom for its own release, so this never overflows.
    fn advance_parent_epoch(&self) {
        let epoch = self.inner.parent_epoch.get();
        self.inner.parent_epoch.set(epoch.saturating_add(1));
    }

    /// Checked count of container claims and releases of this widget; it starts at zero.
    pub fn parent_epoch(&self) -> u64 {
        self.inner.parent_epoch.get()
    }

    /// Continue the parent epoch from a value persisted elsewhere; it may only move forward.
    /// Returns whether it was accepted.
    pub fn continue_parent_epochs(&self, from: u64) -> bool {
        if from < self.inner.parent_epoch.get() {
            return false;
        }
        self.inner.parent_epoch.set(from);
        true
    }

    /// Upgrade the current weak container-parent state, without retaining a cycle.
    /// The owning container releases this claim when removing/dropping the child.
    pub fn container_parent(&self) -> Option<WidgetState> {
        let weak = self
            .inner
            .container_parent
            .borrow()
            .as_ref()
            .map(|claim| claim.parent.clone());
        weak.and_then(|parent| parent.upgrade())
    }

    /// Construct hidden, child-visible, sensitive, live widget state.
    pub fn new() -> Self {
        Self::with_class(Rc::new(StandardWidgetClass))
    }

    pub fn with_class(class: Rc<dyn WidgetClass>) -> Self {
        let widget = Self {
            inner: Rc::new(WidgetInner {
                size_group_owner: RefCell::new(None),
                input_policy: WidgetInputPolicy::default(),
                event_coordinates: RefCell::new(None),
                navigation: WidgetNavigation::default(),
                drag: WidgetDragState::default(),
                selection: WidgetSelectionState::default(),
                grab_notifications: WidgetGrabNotifications::default(),
                frame: WidgetFrameState::default(),
                styling: WidgetStyling::default(),
                composite: WidgetCompositeState {
                    child: Cell::new(WidgetConstructionContext::get_default().active()),
                    ..WidgetCompositeState::default()
                },
                class,
                size_group: RefCell::new(None),
                generic_event: Signal::new(),
                specific_events: RefCell::new(BTreeMap::new()),
                after_event: Signal::new(),
                direction: Cell::new(None),
                direction_defaults: RefCell::new(None),
                direction_changed: Signal::new(),
                lifecycle: WidgetLifecycleSignal::default(),
                grab_focus: Signal::new(),
                grab_focus_after: Signal::new(),
                grab_focus_active: RefCell::new(Vec::new()),
                mapping_changed: Signal::new(),
                notifications: WidgetNotifications::default(),
                name: RefCell::new(None),
                layout_notification_policy: Cell::new(None),
                can_focus: Cell::new(false),
                has_focus: Cell::new(false),
                mnemonic_labels: RefCell::new(Vec::new()),
                mnemonic_target_watchers: RefCell::new(Vec::new()),
                child_notifications: Signal::new(),
                child_notify_emissions: RefCell::new(BTreeMap::new()),
                child_notify_freezes: Cell::new(0),
                child_notify_pending: RefCell::new(Vec::new()),
                window: RefCell::new(None),
                window_body: RefCell::new(None),
                parent_lifecycle: WidgetParentLifecycleState::default(),
                container_parent: RefCell::new(None),
                parent_epoch: Cell::new(0),
                container_children: RefCell::new(Vec::new()),
                direct_child_owner: OwnerId::new(),
                visible: Cell::new(false),
                no_show_all: Cell::new(false),
                no_show_all_changed: Signal::new(),
                child_visible: Cell::new(true),
                child_visibility: WidgetChildVisibilityState::default(),
                sensitive: Cell::new(true),
                focus_on_click: Cell::new(true),
                can_default: Cell::new(false),
                receives_default: Cell::new(false),
                has_default: Cell::new(false),
                destroyed: Cell::new(false),
                in_destruction: Cell::new(false),
                disposing: Cell::new(false),
                layout: Cell::new(WidgetLayoutProperties::default()),
                layout_revision: Cell::new(0),
                allocation_needed: Cell::new(true),
                allocation: Cell::new(crate::geometry::GdkRectangle {
                    x: -1,
                    y: -1,
                    width: 1,
                    height: 1,
                }),
                clip: Cell::new(crate::geometry::GdkRectangle {
                    x: 0,
                    y: 0,
                    width: 0,
                    height: 0,
                }),
                allocated_baseline: Cell::new(0),
                allocated_size: Cell::new(crate::geometry::GdkRectangle {
                    x: 0,
                    y: 0,
                    width: 0,
                    height: 0,
                }),
                allocated_size_baseline: Cell::new(0),
                allocated: Signal::new(),
                changed: Signal::new(),
                controllers: RefCell::new(Vec::new()),
                native: RefCell::new(WidgetNativeState::default()),
                native_lifecycle: WidgetNativeLifecycleState::default(),
                compositing: WidgetCompositingState::default(),
                scale_observation: WidgetScaleObservation::default(),
                action_groups: RefCell::new(BTreeMap::new()),
                action_binding: RefCell::new(WidgetActionBinding::default()),
                action_binding_changed: Signal::new(),
                mnemonic_action: Signal::new(),
                activation: RefCell::new(None),
                activation_is_class: Cell::new(false),
                label_body: RefCell::new(None),
                tool_item: RefCell::new(None),
                menu_item: RefCell::new(None),
                model_button: RefCell::new(None),
                check_button: RefCell::new(None),
                attached_menus: WidgetAttachedMenus::default(),
                mnemonic_targets: RefCell::new(BTreeMap::new()),
                tooltip: RefCell::new(WidgetTooltipState::default()),
                query_tooltip: Signal::new(),
            }),
        };
        let weak = widget.downgrade();
        widget.inner.changed.connect(move |change| {
            if let Some(widget) = weak.upgrade() {
                widget.forward_property_change(change);
            }
        });
        widget
    }
}

impl WidgetState {
    /// Obtain a reference that does not keep the widget alive.
    pub fn downgrade(&self) -> WeakWidgetState {
        WeakWidgetState {
            inner: Rc::downgrade(&self.inner),
        }
    }
}

impl WidgetState {
    pub fn is_destroyed(&self) -> bool {
        self.inner.destroyed.get()
    }

    pub fn is_in_destruction(&self) -> bool {
        self.inner.in_destruction.get()
    }

    pub(crate) fn ensure_live(&self) -> Result<(), WidgetError> {
        if self.is_destroyed() {
            Err(WidgetError::Destroyed)
        } else {
            Ok(())
        }
    }
}

impl WidgetState {
    /// gtk_widget_dispose: parent removal or hide, then unmap and unrealize, precede destroy.
    /// The widget stays live while destroy handlers run; real_destroy cleanup follows them.
    pub fn destroy(&self) {
        if self.is_destroyed() || self.is_in_destruction() || self.inner.disposing.replace(true) {
            return;
        }
        self.release_direct_parent_on_destroy();
        self.dispose_parent_and_native();
        self.inner.disposing.set(false);
        if self.is_destroyed() || self.inner.in_destruction.replace(true) {
            return;
        }
        self.inner.visible.set(false);
        // destroy is RUN_CLEANUP: ordinary and after handlers precede the class closure.
        self.emit_lifecycle(WidgetLifecycleKind::Destroy, false);
        self.inner.class.destroy(self);
        self.destroy_public_children();
        self.real_destroy();
        self.inner.destroyed.set(true);
        self.inner.changed.emit(&WidgetChange::Destroyed);
        self.retire_templates();
        self.retire_attached_menus();
        // Parent disposal retires user input/notify handlers after destruction
        // callbacks. Retained focus updates may still invoke their class hooks.
        self.inner.lifecycle.disconnect_all();
        self.inner.grab_focus.disconnect_all();
        self.inner.grab_focus_after.disconnect_all();
        self.inner.generic_event.disconnect_all();
        self.inner.after_event.disconnect_all();
        let specific = std::mem::take(&mut *self.inner.specific_events.borrow_mut());
        for (_, signal) in specific {
            signal.disconnect_all();
        }
        self.disconnect_all_notify();
        self.retire_navigation_handlers();
        self.retire_drag_handlers();
        self.inner.frame.state_changed.disconnect_all();
        self.inner.frame.state_changed_after.disconnect_all();
        self.inner.frame.flags_changed.disconnect_all();
        self.inner.frame.flags_changed_after.disconnect_all();
        self.inner.styling.changed.disconnect_all();
        self.inner.styling.set.disconnect_all();
        self.inner.query_tooltip.disconnect_all();
        let activation = self.inner.activation.replace(None);
        self.inner.activation_is_class.set(false);
        drop(activation);
        let button = self
            .inner
            .styling
            .button
            .borrow()
            .as_ref()
            .and_then(WeakButton::upgrade);
        if let Some(button) = button {
            button.retire_action_handlers();
        }
        self.inner.class.retire_signal_handlers(self);
        self.inner.in_destruction.set(false);
    }

    // gtk_container_destroy: public children die in foreach order while this widget is in
    // destruction, so each dispose removes the child here (remove, parent-set) before its destroy.
    fn destroy_public_children(&self) {
        let Ok(Some(body)) = self.capture_owned_body() else {
            return;
        };
        let Ok(children) = body.children() else {
            return;
        };
        for child in children {
            child.widget_state().destroy();
        }
    }

    // gtk_widget_real_destroy plus finalize-time releases: mnemonic labels, accelerators, tick
    // callbacks, the frame clock, controllers and registered native windows.
    fn real_destroy(&self) {
        self.inner.visible.set(false);
        self.inner.child_visibility.retire();
        self.inner.frame.opacity_native.reset();
        self.inner.mnemonic_labels.borrow_mut().clear();
        self.clear_accelerators();
        self.clear_selection_registrations();
        let retired_bell = self.inner.navigation.bell.borrow_mut().take();
        drop(retired_bell);
        let retired_native = {
            let mut native = self.inner.native.borrow_mut();
            native.mapped = false;
            native.realized = false;
            std::mem::take(&mut native.registered)
        };
        retire_widget_windows(retired_native);
        self.detach_frame_clock();
        let clock = self.inner.frame.realized_clock.borrow_mut().take();
        if let Some(context) = self.retained_style_context() {
            context.retire_widget_frame_clock();
        }
        drop(clock);
        let ticks = std::mem::take(&mut *self.inner.frame.ticks.borrow_mut());
        drop(ticks);
        let controllers = self.inner.controllers.replace(Vec::new());
        for controller in controllers {
            controller.widget_destroyed();
        }
    }

    // Parent removal uses the parent's own container removal; a parent that cannot remove the
    // child keeps it until the destroyed notification. Hide runs only for unparented widgets.
    fn dispose_parent_and_native(&self) {
        if self.has_container_parent() {
            if let Ok(body) = self.capture_owning_body() {
                let _ = body.remove_from_parent();
            }
        } else if self.is_visible() {
            let _ = self.hide();
        }
        if self.is_destroyed() || !self.get_realized() {
            return;
        }
        // gtk_widget_destroy unrealizes synchronously, through the same teardown as unparent.
        self.finish_native_teardown(self.unrealize());
    }

    /// Registers a typed observer on a live widget in connection order; callbacks may mutate or
    /// destroy the widget. Recursive emissions run depth first on committed snapshots.
    pub fn connect_changed(
        &self,
        callback: impl Fn(&WidgetChange) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.ensure_live()?;
        Ok(self.connect_retained_changed(callback))
    }

    // A retained widget can gain an accessibility object after destroy or during delivery; the
    // association observer must not reject it or replay a past destroy.
    pub(crate) fn connect_retained_changed(
        &self,
        callback: impl Fn(&WidgetChange) + 'static,
    ) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    /// Disconnect an observer; absent identities return false.
    pub fn disconnect_changed(&self, id: HandlerId) -> bool {
        self.inner.changed.disconnect(id)
    }

    pub fn destroyed(&self, slot: Option<&mut Option<WidgetState>>) {
        if let Some(slot) = slot {
            slot.take();
        }
    }
}

impl WidgetState {
    pub fn name(&self) -> Option<Rc<str>> {
        self.inner.name.borrow().clone()
    }

    pub fn get_name(&self) -> Rc<str> {
        self.name()
            .unwrap_or_else(|| Rc::from(self.style_class().0.type_.name()))
    }

    pub fn set_name(&self, value: Option<&str>) -> Result<(), WidgetError> {
        self.ensure_live()?;
        let changed = self.inner.name.borrow().as_deref() != value;
        if changed {
            self.bump_layout_revision();
        }
        self.inner.name.replace(value.map(Rc::<str>::from));
        let context = self.inner.styling.context.borrow().clone();
        let mut result = Ok(());
        if let Some(context) = context {
            if let Err(error) = context.set_widget_id(self.name().as_deref()) {
                self.inner.styling.error.replace(Some(error.into()));
                result = Err(WidgetError::HierarchyUnavailable);
            }
        } else if changed {
            result = self
                .queue_resize()
                .and_then(|_| self.queue_draw())
                .map(|_| ());
        }
        self.notify_property("name");
        result
    }
}

fn is_base_body(body: &OwnedWidget) -> bool {
    body.downcast_ref::<WidgetState>().is_some()
}

impl WidgetState {
    pub(crate) fn register_owned_body(&self, body: WeakOwnedWidget) {
        let mut bodies = self.inner.navigation.bodies.borrow_mut();
        bodies.retain(WeakOwnedWidget::is_alive);
        bodies.push(body);
    }

    /// Install a weak concrete-owner factory for unwrapped roots. It must return
    /// the actual body for this base; a strong owner capture would create a cycle.
    pub fn set_owned_body_capture(
        &self,
        capture: impl Fn() -> Option<OwnedWidget> + 'static,
    ) -> Result<(), WidgetError> {
        self.ensure_live()?;
        let capture = Rc::new(capture) as Rc<dyn Fn() -> Option<OwnedWidget>>;
        let retired = self.inner.navigation.body_capture.replace(Some(capture));
        drop(retired);
        self.queue_resize()?;
        Ok(())
    }

    pub(crate) fn capture_owned_body(&self) -> Result<Option<OwnedWidget>, WidgetError> {
        self.ensure_live()?;
        let alias = self
            .inner
            .navigation
            .bodies
            .borrow()
            .iter()
            .find_map(WeakOwnedWidget::upgrade);
        match alias {
            Some(body) => Ok(Some(body)),
            None => self.capture_registered_owned_body(),
        }
    }

    // Parent admissions and grabs pin concrete class bodies. A historical base
    // alias cannot replace a derived owner; only the bare Widget has a fallback.
    pub(crate) fn capture_owning_body(&self) -> Result<OwnedWidget, WidgetError> {
        let derived = self.style_class().0.type_.name() != WIDGET_BASE_TYPE_NAME;
        let mut body = self.capture_owned_body()?;
        if derived && body.as_ref().is_some_and(is_base_body) {
            let aliases = self.inner.navigation.bodies.borrow().clone();
            body = aliases
                .iter()
                .filter_map(WeakOwnedWidget::upgrade)
                .find(|body| !is_base_body(body));
            if body.is_none() {
                body = self.capture_registered_owned_body()?;
            }
        }
        match body {
            Some(body) if derived && is_base_body(&body) => Err(WidgetError::HierarchyUnavailable),
            Some(body) => Ok(body),
            None if derived || self.inner.navigation.body_capture.borrow().is_some() => {
                Err(WidgetError::HierarchyUnavailable)
            }
            None => Ok(OwnedWidget::new(self.clone())),
        }
    }

    pub(crate) fn capture_retained_owning_body(&self) -> Result<OwnedWidget, WidgetError> {
        let derived = self.style_class().0.type_.name() != WIDGET_BASE_TYPE_NAME;
        let aliases = self.inner.navigation.bodies.borrow().clone();
        if let Some(body) = aliases
            .iter()
            .filter_map(WeakOwnedWidget::upgrade)
            .find(|body| !derived || !is_base_body(body))
        {
            return Ok(body);
        }
        match self.capture_registered_owned_body()? {
            Some(body) if derived && is_base_body(&body) => Err(WidgetError::HierarchyUnavailable),
            Some(body) => Ok(body),
            None if derived => Err(WidgetError::HierarchyUnavailable),
            None => Ok(OwnedWidget::new(self.clone())),
        }
    }

    pub(crate) fn capture_typed_owned_body<T: crate::widget_object::WidgetObject>(
        &self,
    ) -> Result<Option<OwnedWidget>, WidgetError> {
        self.ensure_live()?;
        let aliases = self.inner.navigation.bodies.borrow().clone();
        if let Some(body) = aliases
            .iter()
            .filter_map(WeakOwnedWidget::upgrade)
            .find(|body| body.downcast_ref::<T>().is_some())
        {
            return Ok(Some(body));
        }
        if self.inner.navigation.body_capture.borrow().is_none() {
            return Ok(None);
        }
        Ok(self
            .capture_registered_owned_body()?
            .filter(|body| body.downcast_ref::<T>().is_some()))
    }

    pub(crate) fn capture_container_body(&self) -> Result<Option<OwnedWidget>, WidgetError> {
        self.ensure_live()?;
        let registered = self.inner.navigation.body_capture.borrow().is_some();
        if registered {
            self.capture_registered_owned_body()
        } else {
            self.capture_owned_body()
        }
    }

    fn capture_registered_owned_body(&self) -> Result<Option<OwnedWidget>, WidgetError> {
        let capture = self.inner.navigation.body_capture.borrow().clone();
        let Some(capture) = capture else {
            // Without a registered body only set_parent children can be enumerated, by the base.
            let (live, direct) = self.claimed_child_counts();
            if live != direct {
                return Err(WidgetError::HierarchyUnavailable);
            }
            if direct == 0 {
                return Ok(None);
            }
            return Ok(Some(OwnedWidget::new(self.clone())));
        };
        let body = capture().ok_or(WidgetError::HierarchyUnavailable)?;
        if !body.widget_state().shares_state_with(self) {
            return Err(WidgetError::ParentMismatch);
        }
        Ok(Some(body))
    }

    fn claimed_child_counts(&self) -> (usize, usize) {
        let children: Vec<WidgetState> = self
            .inner
            .container_children
            .borrow()
            .iter()
            .filter_map(WeakWidgetState::upgrade)
            .collect();
        let direct = children
            .iter()
            .filter(|child| child.has_direct_parent_claim(self))
            .count();
        (children.len(), direct)
    }

    fn has_direct_parent_claim(&self, parent: &WidgetState) -> bool {
        self.inner
            .container_parent
            .borrow()
            .as_ref()
            .is_some_and(|claim| claim.owner == parent.inner.direct_child_owner)
    }

    /// Children attached with set_parent, in attachment order, as their owning bodies.
    pub(crate) fn direct_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        let children: Vec<WidgetState> = self
            .inner
            .container_children
            .borrow()
            .iter()
            .filter_map(WeakWidgetState::upgrade)
            .collect();
        children
            .iter()
            .filter(|child| child.has_direct_parent_claim(self) && !child.is_destroyed())
            .map(WidgetState::capture_owning_body)
            .collect()
    }

    pub fn owned_body(&self) -> Option<crate::widget_object::OwnedWidget> {
        self.capture_owned_body().ok().flatten()
    }

    pub fn get_ancestor<T: crate::widget_object::WidgetObject>(
        &self,
    ) -> Result<Option<crate::widget_object::OwnedWidget>, WidgetError> {
        self.ensure_ancestry_live()?;
        let mut current = Some(self.clone());
        while let Some(widget) = current {
            if let Some(body) = widget
                .owned_body()
                .filter(|body| body.downcast_ref::<T>().is_some())
            {
                return Ok(Some(body));
            }
            current = widget.checked_container_parent()?;
        }
        Ok(None)
    }

    pub fn get_ancestor_of_class(
        &self,
        class: &WidgetStyleClass,
    ) -> Result<Option<WidgetState>, WidgetError> {
        self.ensure_ancestry_live()?;
        let mut current = Some(self.clone());
        while let Some(widget) = current {
            if widget.style_class().is_a(class) {
                return Ok(Some(widget));
            }
            current = widget.checked_container_parent()?;
        }
        Ok(None)
    }
}

// Composite construction depth: the thread default is GTK's composite child stack, read by
// every widget constructor; separate contexts mark only the widgets they construct.
#[derive(Clone, Default)]
pub struct WidgetConstructionContext(Rc<Cell<u32>>);

thread_local! {
    static DEFAULT_CONSTRUCTION_CONTEXT: WidgetConstructionContext =
        WidgetConstructionContext::new();
}

impl WidgetConstructionContext {
    pub fn new() -> Self {
        Self::default()
    }

    /// The thread's context, which gtk_widget_push_composite_child and pop adjust.
    pub fn get_default() -> Self {
        DEFAULT_CONSTRUCTION_CONTEXT.with(Clone::clone)
    }

    fn active(&self) -> bool {
        self.0.get() != 0
    }

    pub fn push_composite_child(&self) {
        self.0.set(self.0.get() + 1);
    }

    pub fn pop_composite_child(&self) {
        self.0.set(self.0.get().saturating_sub(1));
    }

    pub fn new_widget(&self) -> WidgetState {
        self.new_widget_with_class(Rc::new(StandardWidgetClass))
    }

    pub fn new_widget_with_class(&self, class: Rc<dyn WidgetClass>) -> WidgetState {
        let widget = WidgetState::with_class(class);
        widget.mark_composite_child(self.active());
        widget
    }

    pub fn new_widget_with_style_class(
        &self,
        class: Rc<dyn WidgetClass>,
        metadata: WidgetStyleClass,
    ) -> WidgetState {
        let widget = WidgetState::with_style_class(class, metadata);
        widget.mark_composite_child(self.active());
        widget
    }

    pub fn new_button(&self, label: impl Into<String>) -> Button {
        let label = label.into();
        let active = self.active();
        let button = Button::new(label);
        button.widget().mark_composite_child(active);
        button.widget().set_constructed_type("GtkButton", "button");
        if let Some(caption) = button.caption_label() {
            caption.widget().mark_composite_child(active);
            caption.widget().set_constructed_type("GtkLabel", "label");
        }
        button
    }

    pub fn new_label(&self, text: impl Into<String>) -> Label {
        let text = text.into();
        let active = self.0.get() != 0;
        let label = Label::new(text);
        label.widget().mark_composite_child(active);
        label.widget().set_constructed_type("GtkLabel", "label");
        label
    }
}

#[derive(Default)]
struct WidgetCompositeState {
    child: Cell<bool>,
    name: RefCell<Option<Rc<str>>>,
    container: RefCell<Option<crate::container::WeakContainer>>,
    border: Cell<u16>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WidgetLegacyPath {
    pub path: String,
    pub reversed: Vec<u8>,
}

impl WidgetLegacyPath {
    pub fn length(&self) -> usize {
        self.path.len()
    }
}

impl WidgetState {
    pub(crate) fn new_builtin(name: &str, css_name: &str) -> Self {
        Self::with_builtin_class(Rc::new(StandardWidgetClass), name, css_name)
    }

    pub(crate) fn with_builtin_class(
        class: Rc<dyn WidgetClass>,
        name: &str,
        css_name: &str,
    ) -> Self {
        let widget = Self::with_class(class);
        widget.set_constructed_type(name, css_name);
        widget
    }

    pub(crate) fn set_constructed_type(&self, name: &str, css_name: &str) {
        assert_eq!(
            builtin_widget_css_name(name),
            css_name,
            "fixed GTK class CSS identity"
        );
        let previous = self.inner.styling.class.borrow().clone();
        if let Some(previous) = &previous {
            if !self.inner.styling.builtin_class.get() {
                return;
            }
            let mut current = Some(previous.clone());
            while let Some(metadata) = current {
                if metadata.0.type_.name() == name {
                    return;
                }
                current = metadata.0.parent.clone();
            }
        }
        let mut ancestry = Vec::new();
        let mut current = Some(name);
        while let Some(name) = current {
            ancestry.push(name);
            current = builtin_widget_parent(name);
        }
        let types = crate::widget_path::WidgetPathTypes::new();
        let mut parent = None;
        for name in ancestry.into_iter().rev() {
            let metadata =
                WidgetStyleClass::new(&types, name, builtin_widget_css_name(name), parent.as_ref())
                    .expect("fixed builtin GTK class identity");
            metadata.0.type_.mark_builtin_nominal();
            parent = Some(metadata);
        }
        let metadata = parent.expect("builtin GTK widget ancestry");
        metadata.0.frozen.set(true);
        metadata.0.instantiated.set(true);
        self.inner.styling.class.replace(Some(metadata));
        self.inner.styling.builtin_class.set(true);
    }

    pub fn composite_child(&self) -> bool {
        self.inner.composite.child.get()
    }

    // A context that is constructing composite children marks the widget; one that is not
    // leaves the thread default's mark in place.
    fn mark_composite_child(&self, active: bool) {
        if active {
            self.inner.composite.child.set(true);
        }
    }

    /// gtk_widget_push_composite_child: widgets constructed on this thread until the matching
    /// pop are composite children.
    pub fn push_composite_child() {
        WidgetConstructionContext::get_default().push_composite_child();
    }

    /// gtk_widget_pop_composite_child: ends one push; extra pops are ignored, as in GTK.
    pub fn pop_composite_child() {
        WidgetConstructionContext::get_default().pop_composite_child();
    }

    pub fn set_composite_name(&self, name: &str) -> Result<(), WidgetError> {
        self.ensure_live()?;
        if !self.composite_child() {
            return Err(WidgetError::HierarchyUnavailable);
        }
        let retired = self.inner.composite.name.replace(Some(Rc::from(name)));
        drop(retired);
        Ok(())
    }

    pub(crate) fn explicit_composite_name(&self) -> Option<Rc<str>> {
        self.inner.composite.name.borrow().clone()
    }

    pub(crate) fn automatic_container_border_width(&self) -> u16 {
        self.tagged_container()
            .map_or(0, |container| container.automatic_border_width())
    }

    /// GtkContainer border-width: a tagged Container component owns it, else the widget does.
    pub(crate) fn container_border_width(&self) -> u16 {
        self.tagged_container()
            .map_or(self.inner.composite.border.get(), |container| {
                container.border_width()
            })
    }

    /// The border the automatic size adjustment applies: a tagged component's when its class
    /// handles border width, else the widget-owned value.
    pub(crate) fn layout_container_border_width(&self) -> u16 {
        match self.tagged_container() {
            Some(container) => container.automatic_border_width(),
            None => self.inner.composite.border.get(),
        }
    }

    /// gtk_container_set_border_width: notify, then queue a resize when realized.
    pub(crate) fn set_container_border_width(&self, width: u16) -> Result<(), WidgetError> {
        if let Some(container) = self.tagged_container() {
            return container
                .set_border_width(width)
                .map_err(|_| WidgetError::HierarchyUnavailable);
        }
        if self.inner.composite.border.replace(width) == width {
            return Ok(());
        }
        self.notify_property("border-width");
        if self.get_realized() {
            self.queue_resize()?;
        }
        Ok(())
    }

    pub(crate) fn tag_container(&self, container: crate::container::WeakContainer) {
        *self.inner.composite.container.borrow_mut() = Some(container);
    }

    pub(crate) fn tagged_container(&self) -> Option<crate::container::Container> {
        let weak = self.inner.composite.container.borrow().clone();
        weak.and_then(|container| container.upgrade())
    }

    pub fn get_composite_name(&self) -> Result<Option<String>, WidgetError> {
        if !self.composite_child() {
            return Ok(None);
        }
        self.ensure_live()?;
        let Some(parent) = self.checked_container_parent()? else {
            return Ok(None);
        };
        parent.ensure_live()?;
        if let Some(name) = self.explicit_composite_name() {
            return Ok(Some(name.to_string()));
        }
        if let Some(container) = parent.tagged_container() {
            return container
                .child_composite_name(self)
                .map_err(|_| WidgetError::HierarchyUnavailable);
        }
        let body = parent
            .capture_owned_body()?
            .ok_or(WidgetError::HierarchyUnavailable)?;
        let children = body
            .all_children()
            .map_err(|_| WidgetError::HierarchyUnavailable)?;
        // gtk_container_child_default_composite_name: the 1-based forall position, or no name
        // when the parent's forall does not reach the child.
        let index = children
            .iter()
            .position(|child| child.widget_state().shares_state_with(self));
        Ok(index.map(|index| format!("{}-{}", self.style_class().0.type_.name(), index + 1)))
    }

    pub fn path(&self) -> Result<WidgetLegacyPath, WidgetError> {
        self.legacy_path(false)
    }

    pub fn class_path(&self) -> Result<WidgetLegacyPath, WidgetError> {
        self.legacy_path(true)
    }

    fn legacy_path(&self, class_names: bool) -> Result<WidgetLegacyPath, WidgetError> {
        let mut names: Vec<Rc<str>> = Vec::new();
        let mut current = Some(self.clone());
        while let Some(widget) = current {
            names.push(if class_names {
                Rc::from(widget.style_class().0.type_.name())
            } else {
                widget.get_name()
            });
            current = widget.checked_container_parent()?;
        }
        names.reverse();
        let path = names.join(".");
        let reversed = path.bytes().rev().collect();
        Ok(WidgetLegacyPath { path, reversed })
    }
}

pub type WidgetTemplateCallback = Rc<dyn Fn(&WidgetState, &crate::builder::BuilderSignalEvent)>;
pub type WidgetTemplateChildSetter = Rc<
    dyn Fn(
        &WidgetState,
        Option<&crate::builder::BuilderObject>,
    ) -> Result<(), crate::builder::BuilderError>,
>;
pub type WidgetTemplateConnect = Rc<
    dyn for<'a> Fn(
        &WidgetState,
        &crate::builder::BuilderSignalDescription<'a>,
    ) -> Result<crate::builder::BuilderCallback, crate::builder::BuilderError>,
>;

#[derive(Clone)]
struct WidgetTemplateChildBinding {
    name: String,
    internal: bool,
    setter: Option<WidgetTemplateChildSetter>,
}

#[derive(Clone)]
struct WidgetTemplateDefinition {
    xml: Rc<str>,
    callbacks: Vec<(String, WidgetTemplateCallback)>,
    children: Vec<WidgetTemplateChildBinding>,
    connect: Option<WidgetTemplateConnect>,
}

struct WidgetTemplateInstance {
    class: WidgetStyleClass,
    children: BTreeMap<String, crate::builder::BuilderObject>,
    assignments: Vec<WidgetTemplateChildBinding>,
    connections: WidgetTemplateConnections,
    initialized: bool,
}

struct WidgetTemplateConnections(Vec<crate::builder::BuilderConnection>);

impl WidgetTemplateConnections {
    fn clear(&mut self) {
        for connection in std::mem::take(&mut self.0) {
            connection.disconnect();
        }
    }
}

impl Drop for WidgetTemplateConnections {
    fn drop(&mut self) {
        self.clear();
    }
}

impl WidgetStyleClass {
    pub fn is_a(&self, parent: &Self) -> bool {
        self.0.type_.is_a(&parent.0.type_)
    }

    pub(crate) fn parent_type_name(&self) -> Option<String> {
        self.0.type_.parent().map(|parent| parent.name().to_owned())
    }

    pub fn set_template(&self, xml: &str) -> Result<(), crate::builder::BuilderError> {
        if self.0.frozen.get() {
            return Err(template_error("template class is frozen"));
        }
        let mut template = self.0.template.borrow_mut();
        if template.is_some() {
            return Err(template_error("class already has a template"));
        }
        *template = Some(WidgetTemplateDefinition {
            xml: Rc::from(xml),
            callbacks: Vec::new(),
            children: Vec::new(),
            connect: None,
        });
        Ok(())
    }

    pub fn set_template_from_resource(
        &self,
        resource: &str,
        resources: &crate::builder::BuilderResources,
    ) -> Result<(), crate::builder::BuilderError> {
        let xml = resources
            .get(resource)
            .ok_or_else(|| template_error("missing template resource"))?;
        self.set_template(&xml)
    }

    pub fn bind_template_callback_full(
        &self,
        name: &str,
        callback: WidgetTemplateCallback,
    ) -> Result<(), crate::builder::BuilderError> {
        crate::builder::valid_name(name)?;
        self.with_open_template(|template| template.callbacks.push((name.to_owned(), callback)))
    }

    pub fn bind_template_child_full(
        &self,
        name: &str,
        internal_child: bool,
        setter: Option<WidgetTemplateChildSetter>,
    ) -> Result<(), crate::builder::BuilderError> {
        crate::builder::valid_name(name)?;
        self.with_open_template(|template| {
            template.children.push(WidgetTemplateChildBinding {
                name: name.to_owned(),
                internal: internal_child,
                setter,
            })
        })
    }

    pub fn set_connect_func(
        &self,
        connect: Option<WidgetTemplateConnect>,
    ) -> Result<(), crate::builder::BuilderError> {
        let mut retired = None;
        self.with_open_template(|template| {
            retired = std::mem::replace(&mut template.connect, connect);
        })?;
        drop(retired);
        Ok(())
    }

    fn with_open_template(
        &self,
        update: impl FnOnce(&mut WidgetTemplateDefinition),
    ) -> Result<(), crate::builder::BuilderError> {
        if self.0.frozen.get() {
            return Err(template_error("template class is frozen"));
        }
        let mut template = self.0.template.borrow_mut();
        update(
            template
                .as_mut()
                .ok_or_else(|| template_error("class has no template"))?,
        );
        Ok(())
    }
}

fn template_error(message: &str) -> crate::builder::BuilderError {
    crate::builder::BuilderError::Construction(message.to_owned())
}

impl WidgetState {
    pub fn init_template(&self) -> Result<(), crate::builder::BuilderError> {
        let body = self
            .capture_owned_body()
            .map_err(|error| template_error(&error.to_string()))?
            .ok_or_else(|| template_error("template needs an actual owned widget body"))?;
        let buildable = crate::builder::Buildable::new(body);
        self.init_template_with_buildable(&self.style_class(), &buildable)
    }

    pub fn init_template_with_buildable(
        &self,
        class: &WidgetStyleClass,
        object: &crate::builder::Buildable,
    ) -> Result<(), crate::builder::BuilderError> {
        self.ensure_live()
            .map_err(|error| template_error(&error.to_string()))?;
        if !object.object().widget_state().shares_state_with(self)
            || !self.style_class().is_a(class)
        {
            return Err(template_error("template object or class mismatch"));
        }
        if self.inner.styling.creating_template.replace(true) {
            return Err(template_error("recursive template initialization"));
        }
        let _creating = WidgetStyleCreation(&self.inner.styling.creating_template);
        let definition = class
            .0
            .template
            .borrow()
            .clone()
            .ok_or_else(|| template_error("class has no template"))?;
        {
            let mut instances = self.inner.styling.templates.borrow_mut();
            if instances
                .iter()
                .any(|instance| Rc::ptr_eq(&instance.class.0, &class.0))
            {
                return Err(template_error(
                    "template class already initialized or partially committed",
                ));
            }
            instances.push(WidgetTemplateInstance {
                class: class.clone(),
                children: BTreeMap::new(),
                assignments: Vec::new(),
                connections: WidgetTemplateConnections(Vec::new()),
                initialized: false,
            });
        }
        let builder = crate::builder::Builder::new();
        for (name, callback) in definition.callbacks.iter().rev() {
            let weak = self.downgrade();
            let callback = callback.clone();
            builder.add_callback_symbol(
                name,
                Rc::new(move |event| {
                    if let Some(widget) = weak.upgrade().filter(|widget| !widget.is_destroyed()) {
                        callback(&widget, event);
                    }
                }),
            )?;
        }
        builder.extend_with_template(object, class, &definition.xml)?;
        self.ensure_live()
            .map_err(|error| template_error(&error.to_string()))?;
        for binding in definition.children.iter().rev() {
            let child = builder.get_object(&binding.name).ok_or_else(|| {
                template_error(&format!(
                    "missing automatic template child {}",
                    binding.name
                ))
            })?;
            if child
                .widget()
                .is_some_and(|widget| widget.widget_state().shares_state_with(self))
            {
                return Err(template_error(
                    "automatic child cannot retain its own template instance",
                ));
            }
            let retired = self.with_template_instance(class, |instance| {
                instance.assignments.push(binding.clone());
                instance
                    .children
                    .insert(binding.name.clone(), child.clone())
            })?;
            drop(retired);
            if let Some(setter) = &binding.setter {
                setter(self, Some(&child))?;
            }
        }
        let connected = match &definition.connect {
            Some(connect) => {
                builder.connect_signals_full(|description| connect(self, description))?
            }
            None => builder.connect_signals()?,
        };
        let connections = WidgetTemplateConnections(connected);
        let retired = self.with_template_instance(class, |instance| {
            instance.initialized = true;
            std::mem::replace(&mut instance.connections, connections)
        })?;
        drop(retired);
        Ok(())
    }

    // Destruction during a template callback retires the instance being built.
    fn with_template_instance<T>(
        &self,
        class: &WidgetStyleClass,
        update: impl FnOnce(&mut WidgetTemplateInstance) -> T,
    ) -> Result<T, crate::builder::BuilderError> {
        let mut instances = self.inner.styling.templates.borrow_mut();
        instances
            .iter_mut()
            .find(|instance| Rc::ptr_eq(&instance.class.0, &class.0))
            .map(update)
            .ok_or_else(|| template_error("template source retired"))
    }

    pub fn template_initialized(&self, class: &WidgetStyleClass) -> bool {
        self.inner
            .styling
            .templates
            .borrow()
            .iter()
            .any(|instance| Rc::ptr_eq(&instance.class.0, &class.0) && instance.initialized)
    }

    pub fn get_template_child(
        &self,
        class: &WidgetStyleClass,
        name: &str,
    ) -> Result<Option<crate::builder::BuilderObject>, crate::builder::BuilderError> {
        crate::builder::valid_name(name)?;
        Ok(self
            .inner
            .styling
            .templates
            .borrow()
            .iter()
            .find(|instance| Rc::ptr_eq(&instance.class.0, &class.0))
            .and_then(|instance| instance.children.get(name))
            .cloned())
    }

    pub(crate) fn template_internal_child(
        &self,
        name: &str,
    ) -> Result<Option<OwnedWidget>, crate::builder::BuilderError> {
        crate::builder::valid_name(name)?;
        let mut class = Some(self.style_class());
        while let Some(current) = class {
            let internal = current
                .0
                .template
                .borrow()
                .as_ref()
                .is_some_and(|template| {
                    template
                        .children
                        .iter()
                        .any(|child| child.name == name && child.internal)
                });
            if internal {
                let child = self.get_template_child(&current, name)?;
                return Ok(child.and_then(|child| child.widget().cloned()));
            }
            class = current.0.parent.clone();
        }
        Ok(None)
    }

    pub fn take_template_error(&self) -> Option<crate::builder::BuilderError> {
        self.inner.styling.template_error.borrow_mut().take()
    }

    fn retire_templates(&self) {
        let instances = self.inner.styling.templates.replace(Vec::new());
        for mut instance in instances {
            instance.connections.clear();
            for binding in &instance.assignments {
                if let Some(setter) = &binding.setter {
                    if let Err(error) = setter(self, None) {
                        self.inner.styling.template_error.replace(Some(error));
                    }
                }
            }
        }
    }
}

// GTK 3.24.52 class-local child-property declarations. Inherited declarations
// are resolved through the same nominal class links as CSS/type metadata.
fn builtin_widget_child_properties(name: &str) -> &'static [&'static str] {
    match name {
        "GtkBox" => &["expand", "fill", "padding", "pack-type", "position"],
        "GtkButtonBox" => &["secondary", "non-homogeneous"],
        "GtkGrid" => &["left-attach", "top-attach", "width", "height"],
        "GtkTable" => &[
            "left-attach",
            "right-attach",
            "top-attach",
            "bottom-attach",
            "x-options",
            "y-options",
            "x-padding",
            "y-padding",
        ],
        "GtkFixed" | "GtkLayout" => &["x", "y"],
        "GtkOverlay" => &["pass-through", "index"],
        "GtkNotebook" => &[
            "tab-label",
            "menu-label",
            "position",
            "tab-expand",
            "tab-fill",
            "reorderable",
            "detachable",
        ],
        "GtkHeaderBar" | "GtkActionBar" => &["pack-type", "position"],
        "GtkPaned" => &["resize", "shrink"],
        "GtkStack" => &["name", "title", "icon-name", "position", "needs-attention"],
        "GtkPopoverMenu" => &["submenu", "position"],
        "GtkMenu" => &["left-attach", "right-attach", "top-attach", "bottom-attach"],
        "GtkToolbar" => &["expand", "homogeneous"],
        "GtkToolItemGroup" => &["homogeneous", "expand", "fill", "new-row", "position"],
        "GtkToolPalette" => &["exclusive", "expand"],
        "GtkAssistant" => &[
            "page-type",
            "title",
            "header-image",
            "sidebar-image",
            "complete",
            "has-padding",
        ],
        _ => &[],
    }
}

// Primary GTK3 class metadata only. Missing CSS overrides inherit exactly from
// their actual parent; explicit application metadata bypasses this builtin table.
fn builtin_widget_parent(name: &str) -> Option<&'static str> {
    match name {
        "GtkWidget" => None,
        "GtkLinkButton" => Some("GtkButton"),
        "GtkContainer" => Some("GtkWidget"),
        "GtkBin" => Some("GtkContainer"),
        "GtkSocket" => Some("GtkContainer"),
        "GtkMisc" => Some("GtkWidget"),
        "GtkWindow" => Some("GtkBin"),
        "GtkOffscreenWindow" => Some("GtkWindow"),
        "GtkTooltipWindow" => Some("GtkWindow"),
        "GtkHSeparator" | "GtkVSeparator" => Some("GtkSeparator"),
        "GtkBox" => Some("GtkContainer"),
        "GtkHBox" | "GtkVBox" => Some("GtkBox"),
        "GtkButton" => Some("GtkBin"),
        "GtkToggleButton" => Some("GtkButton"),
        "GtkCheckButton" => Some("GtkToggleButton"),
        "GtkRadioButton" => Some("GtkCheckButton"),
        "GtkLabel" => Some("GtkMisc"),
        "GtkAlignment" => Some("GtkBin"),
        "GtkAspectFrame" => Some("GtkFrame"),
        "GtkFrame" => Some("GtkBin"),
        "GtkButtonBox" => Some("GtkBox"),
        "GtkHButtonBox" | "GtkVButtonBox" => Some("GtkButtonBox"),
        "GtkRange" => Some("GtkWidget"),
        "GtkScale" => Some("GtkRange"),
        "GtkHScale" | "GtkVScale" => Some("GtkScale"),
        "GtkScrollbar" => Some("GtkRange"),
        "GtkHScrollbar" | "GtkVScrollbar" => Some("GtkScrollbar"),
        "GtkPaned" => Some("GtkContainer"),
        "GtkHPaned" | "GtkVPaned" => Some("GtkPaned"),
        "GtkGrid" => Some("GtkContainer"),
        "GtkTable" => Some("GtkContainer"),
        "GtkRevealer" => Some("GtkBin"),
        "GtkEventBox" => Some("GtkBin"),
        "GtkFixed" => Some("GtkContainer"),
        "GtkLayout" => Some("GtkContainer"),
        "GtkOverlay" => Some("GtkBin"),
        "GtkStack" => Some("GtkContainer"),
        "GtkViewport" => Some("GtkBin"),
        "GtkSeparator" => Some("GtkWidget"),
        "GtkDrawingArea" => Some("GtkWidget"),
        "GtkGLArea" => Some("GtkWidget"),
        "GtkProgressBar" => Some("GtkWidget"),
        "GtkLevelBar" => Some("GtkWidget"),
        "GtkSpinButton" => Some("GtkEntry"),
        "GtkScrolledWindow" => Some("GtkBin"),
        "GtkEntry" => Some("GtkWidget"),
        "GtkSearchEntry" => Some("GtkEntry"),
        "GtkSearchBar" => Some("GtkBin"),
        "GtkCalendar" => Some("GtkWidget"),
        "GtkImage" => Some("GtkMisc"),
        "GtkSpinner" => Some("GtkWidget"),
        "GtkSwitch" => Some("GtkWidget"),
        "GtkComboBox" => Some("GtkBin"),
        "GtkComboBoxText" => Some("GtkComboBox"),
        "GtkMenu" => Some("GtkMenuShell"),
        "GtkMenuShell" => Some("GtkContainer"),
        "GtkMenuBar" => Some("GtkMenuShell"),
        "GtkMenuItem" => Some("GtkBin"),
        "GtkCheckMenuItem" => Some("GtkMenuItem"),
        "GtkRadioMenuItem" => Some("GtkCheckMenuItem"),
        "GtkSeparatorMenuItem" => Some("GtkMenuItem"),
        "GtkTearoffMenuItem" => Some("GtkMenuItem"),
        "GtkHeaderBar" => Some("GtkContainer"),
        "GtkDialog" => Some("GtkWindow"),
        "GtkInfoBar" => Some("GtkBox"),
        "GtkActionBar" => Some("GtkBin"),
        "GtkExpander" => Some("GtkBin"),
        "GtkColorChooserWidget" => Some("GtkBox"),
        "GtkColorSwatch" => Some("GtkWidget"),
        "GtkColorEditor" => Some("GtkBox"),
        "GtkColorPlane" => Some("GtkDrawingArea"),
        // The editor draws its scales as images, so the class keeps the plain widget node.
        "GtkColorScale" => Some("GtkWidget"),
        "GtkColorChooserDialog" => Some("GtkDialog"),
        "GtkPageSetupUnixDialog" => Some("GtkDialog"),
        "GtkColorButton" => Some("GtkButton"),
        "GtkColorSelection" => Some("GtkBox"),
        "GtkColorSelectionDialog" => Some("GtkDialog"),
        "GtkFontChooserWidget" => Some("GtkBox"),
        "GtkFontChooserDialog" => Some("GtkDialog"),
        "GtkFontButton" => Some("GtkButton"),
        "GtkFileChooserWidget" => Some("GtkBox"),
        "GtkFileChooserDialog" => Some("GtkDialog"),
        "GtkFileChooserButton" => Some("GtkBox"),
        "GtkAboutDialog" => Some("GtkDialog"),
        "GtkToolItem" => Some("GtkBin"),
        "GtkToolButton" => Some("GtkToolItem"),
        "GtkToggleToolButton" => Some("GtkToolButton"),
        "GtkRadioToolButton" => Some("GtkToggleToolButton"),
        "GtkMenuToolButton" => Some("GtkToolButton"),
        "GtkToolbar" => Some("GtkContainer"),
        "GtkToolItemGroup" => Some("GtkContainer"),
        "GtkToolPalette" => Some("GtkContainer"),
        "GtkMenuButton" => Some("GtkToggleButton"),
        "GtkPopover" => Some("GtkBin"),
        "GtkPopoverMenu" => Some("GtkPopover"),
        "GtkNotebook" => Some("GtkContainer"),
        "GtkTextView" => Some("GtkContainer"),
        "GtkTreeView" => Some("GtkContainer"),
        "GtkIconView" => Some("GtkContainer"),
        "GtkCellView" => Some("GtkWidget"),
        "GtkListBox" => Some("GtkContainer"),
        "GtkListBoxRow" => Some("GtkBin"),
        "GtkFlowBox" => Some("GtkContainer"),
        "GtkFlowBoxChild" => Some("GtkBin"),
        "GtkHandleBox" => Some("GtkBin"),
        "GtkShortcutsWindow" => Some("GtkWindow"),
        "GtkShortcutsSection" => Some("GtkBox"),
        "GtkShortcutsGroup" => Some("GtkBox"),
        "GtkShortcutsShortcut" => Some("GtkBox"),
        "GtkInvisible" => Some("GtkWidget"),
        "GtkRecentChooserWidget" => Some("GtkBox"),
        "GtkRecentChooserDialog" => Some("GtkDialog"),
        "GtkRecentChooserMenu" => Some("GtkMenu"),
        "GtkAppChooserWidget" => Some("GtkBox"),
        "GtkAppChooserDialog" => Some("GtkDialog"),
        "GtkAppChooserButton" => Some("GtkComboBox"),
        "GtkVolumeButton" => Some("GtkScaleButton"),
        "GtkScaleButton" => Some("GtkButton"),
        "GtkArrow" => Some("GtkMisc"),
        "GtkAssistant" => Some("GtkWindow"),
        "GtkPlacesSidebar" => Some("GtkScrolledWindow"),
        "GtkStatusbar" => Some("GtkBox"),
        "GtkApplicationWindow" => Some("GtkWindow"),
        "GtkStackSwitcher" => Some("GtkBox"),
        "GtkStackSidebar" => Some("GtkBin"),
        "GtkLockButton" => Some("GtkButton"),
        "GtkModelButton" => Some("GtkButton"),
        "GtkImageMenuItem" => Some("GtkMenuItem"),
        "GtkSeparatorToolItem" => Some("GtkToolItem"),
        "GtkFontSelection" => Some("GtkBox"),
        "GtkFontSelectionDialog" => Some("GtkDialog"),
        "GtkHSV" => Some("GtkWidget"),
        "GtkAccelLabel" => Some("GtkLabel"),
        "GtkShortcutLabel" => Some("GtkBox"),
        "GtkMessageDialog" => Some("GtkDialog"),
        _ => panic!("unregistered builtin GTK widget class"),
    }
}

fn builtin_widget_css_name(name: &str) -> &'static str {
    match name {
        "GtkStatusbar" => "statusbar",
        "GtkAppChooserWidget" => "appchooser",
        "GtkShortcutsShortcut" => "shortcut",
        "GtkWidget" => "widget",
        "GtkWindow" => "window",
        "GtkTooltipWindow" => "tooltip",
        "GtkMessageDialog" => "messagedialog",
        "GtkBox" | "GtkHBox" | "GtkVBox" => "box",
        "GtkButton" => "button",
        "GtkCheckButton" => "checkbutton",
        "GtkRadioButton" => "radiobutton",
        "GtkLabel" => "label",
        "GtkFrame" => "frame",
        "GtkButtonBox" => "buttonbox",
        "GtkScale" | "GtkHScale" | "GtkVScale" => "scale",
        "GtkScrollbar" | "GtkHScrollbar" | "GtkVScrollbar" => "scrollbar",
        "GtkPaned" | "GtkHPaned" | "GtkVPaned" => "paned",
        "GtkGrid" => "grid",
        "GtkRevealer" => "revealer",
        "GtkOverlay" => "overlay",
        "GtkStack" => "stack",
        "GtkViewport" => "viewport",
        "GtkSeparator" | "GtkHSeparator" | "GtkVSeparator" => "separator",
        "GtkProgressBar" => "progressbar",
        "GtkLevelBar" => "levelbar",
        "GtkSpinButton" => "spinbutton",
        "GtkScrolledWindow" => "scrolledwindow",
        "GtkEntry" => "entry",
        "GtkSearchBar" => "searchbar",
        "GtkCalendar" => "calendar",
        "GtkImage" => "image",
        "GtkSpinner" => "spinner",
        "GtkSwitch" => "switch",
        "GtkComboBox" => "combobox",
        "GtkMenu" => "menu",
        "GtkMenuBar" => "menubar",
        "GtkMenuItem" => "menuitem",
        "GtkSeparatorMenuItem" => "separator",
        "GtkTearoffMenuItem" => "menuitem",
        "GtkHeaderBar" => "headerbar",
        "GtkInfoBar" => "infobar",
        "GtkActionBar" => "actionbar",
        "GtkExpander" => "expander",
        "GtkColorChooserWidget" => "colorchooser",
        "GtkColorSwatch" => "colorswatch",
        "GtkFontChooserWidget" => "fontchooser",
        "GtkFileChooserWidget" => "filechooser",
        "GtkFileChooserButton" => "filechooserbutton",
        "GtkToolButton" => "toolbutton",
        "GtkToggleToolButton" => "togglebutton",
        "GtkRadioToolButton" => "toolbutton",
        "GtkToolbar" => "toolbar",
        "GtkToolItemGroup" => "toolitemgroup",
        "GtkToolPalette" => "toolpalette",
        "GtkPopover" => "popover",
        "GtkNotebook" => "notebook",
        "GtkTextView" => "textview",
        "GtkTreeView" => "treeview",
        "GtkIconView" => "iconview",
        "GtkCellView" => "cellview",
        "GtkListBox" => "list",
        "GtkListBoxRow" => "row",
        "GtkFlowBox" => "flowbox",
        "GtkFlowBoxChild" => "flowboxchild",
        "GtkAssistant" => "assistant",
        "GtkPlacesSidebar" => "placessidebar",
        "GtkStackSwitcher" => "stackswitcher",
        "GtkStackSidebar" => "stacksidebar",
        "GtkModelButton" => "modelbutton",
        "GtkSeparatorToolItem" => "separator",
        _ => builtin_widget_css_name(builtin_widget_parent(name).expect("builtin CSS ancestor")),
    }
}
