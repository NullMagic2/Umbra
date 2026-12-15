//! Module: hex_toolkit.window
//! Purpose: Own window content and custom titlebar widgets with chrome geometry.
//! Created: 2026-10-06
//! Architecture: WidgetObject slots claim their children and publish copy-on-write composition
//! values; caller-resolved titlebar height feeds geometry and X11 adapters handle decoration
//! hints. HeaderBar titles sync both ways; default/focus activation selects weak bodies.
//! Placement uses root coordinates and an explicit MainContext. With environment native
//! services a shown or realized window creates, binds and presents its own native window,
//! allocated at GTK's configure request and resized by the layout phase (move_resize).
//! Source provenance: GTK 3.24.52 gtkwindow.c, GTK contributors, LGPL-2.0-or-later.

use crate::accelerator::{
    ACCEL_ALT, ACCEL_MODIFIER_MASK, AcceleratorGroup, AcceleratorKey, AcceleratorPolicy,
    AcceleratorTarget,
};
use crate::box_layout::BoxMeasurement;
use crate::geometry::{GeometryError, PixelDimensions, PixelRect};
use crate::header_bar::{HeaderBar, HeaderBarError, WeakHeaderBar};
use crate::identity::OwnerId;
use crate::signal::{HandlerId, Signal};
use crate::widget::{
    Button, WeakButton, WeakWidgetState, WidgetChange, WidgetError, WidgetFocusDirection,
    WidgetState,
};
use crate::widget_object::{OwnedWidget, WeakOwnedWidget, WidgetObject};
use crate::window_group::{WindowEnvironment, WindowGroup};
use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::{Rc, Weak};
use std::sync::Arc;

pub const UNSET_WINDOW_DEFAULT_SIZE: i32 = -1;
const WINDOW_GEOMETRY_RADIX: i32 = 10;
const WINDOW_GEOMETRY_AXES: usize = 2;
const WINDOW_SLOT_COUNT: usize = 2;
const WINDOW_EMPTY_CONTENT_NATURAL: i32 = 200;
const WINDOW_MNEMONIC_DELAY_MILLISECONDS: u64 = 300;
const WINDOW_ACTION_EXTRA_MODIFIERS: u32 = crate::accelerator::ACCEL_SUPER
    | crate::accelerator::ACCEL_HYPER
    | crate::accelerator::ACCEL_META
    | crate::accelerator::ACCEL_MOD4;
const WINDOW_ACTIVATE_FOCUS_KEYS: [u32; 2] = [0x20, 0xff80];
const WINDOW_ACTIVATE_DEFAULT_KEYS: [u32; 3] = [0xff0d, 0xfe34, 0xff8d];
/// The enable-debugging bindings: Control+Shift with I (select, false) or D (toggle, true).
const WINDOW_DEBUGGING_MODIFIERS: u32 =
    crate::accelerator::ACCEL_CONTROL | crate::accelerator::ACCEL_SHIFT;
const WINDOW_KEY_UPPER_I: u32 = 0x049;
const WINDOW_KEY_LOWER_I: u32 = 0x069;
const WINDOW_KEY_UPPER_D: u32 = 0x044;
const WINDOW_KEY_LOWER_D: u32 = 0x064;
/// GtkWindow move-focus bindings: Tab and KP_Tab (Shift backward, Control allowed); ISO_Left_Tab
/// is the shifted Tab. Arrows and keypad arrows, plain or with Control, move their way.
const WINDOW_TAB_KEYS: [u32; 2] = [0xff09, 0xff89];
const WINDOW_ISO_LEFT_TAB_KEY: u32 = 0xfe20;
const WINDOW_ARROW_KEYS: [(u32, WidgetFocusDirection); 8] = [
    (0xff51, WidgetFocusDirection::Left),
    (0xff52, WidgetFocusDirection::Up),
    (0xff53, WidgetFocusDirection::Right),
    (0xff54, WidgetFocusDirection::Down),
    (0xff96, WidgetFocusDirection::Left),
    (0xff97, WidgetFocusDirection::Up),
    (0xff98, WidgetFocusDirection::Right),
    (0xff99, WidgetFocusDirection::Down),
];
const WINDOW_MENU_BAR_ACCEL_SETTING: &str = "gtk-menu-bar-accel";
const WINDOW_MENU_BAR_ACCEL_DEFAULT: &str = "F10";
const WINDOW_CSD_STYLE_CLASS: &str = "csd";
const WINDOW_SOLID_CSD_STYLE_CLASS: &str = "solid-csd";
const WINDOW_TITLEBAR_STYLE_CLASS: &str = "titlebar";

/// Semantic requests shared by titlebar controls and application native adapters.
/// Emitting one does not establish window-manager acceptance or a changed state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowControlRequest {
    Close,
    Minimize,
    Maximize,
    Restore,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WindowType {
    #[default]
    Toplevel,
    Popup,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WindowPosition {
    #[default]
    None,
    Center,
    Mouse,
    CenterAlways,
    CenterOnParent,
}

/// Nullable original UTF8 identity: creation sends exact bytes when name is present; an absent
/// class encodes an empty second component. Later setters never rewrite a realized resource.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WindowWmClass {
    pub name: Option<Arc<str>>,
    pub class: Option<Arc<str>>,
}

/// One XParseGeometry result: present fields are the mask bits; from_right and from_bottom are
/// XNegative and YNegative. Width and height keep C read_int signs (a signed height parses).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WindowGeometrySpec {
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub from_right: bool,
    pub from_bottom: bool,
}

/// C read_int: an optional sign, then decimal digits with wrapping int arithmetic; the cursor
/// advances past a lone sign, so a sign without digits reads as zero.
fn read_geometry_int(bytes: &[u8], index: &mut usize) -> i32 {
    let negative = match bytes.get(*index) {
        Some(b'+') => {
            *index += 1;
            false
        }
        Some(b'-') => {
            *index += 1;
            true
        }
        _ => false,
    };
    let mut value = 0_i32;
    while let Some(byte @ b'0'..=b'9') = bytes.get(*index).copied() {
        value = value
            .wrapping_mul(WINDOW_GEOMETRY_RADIX)
            .wrapping_add(i32::from(byte - b'0'));
        *index += 1;
    }
    if negative {
        value.wrapping_neg()
    } else {
        value
    }
}

impl WindowGeometrySpec {
    /// gtk_XParseGeometry: an optional leading '=', width, 'x' or 'X' and height, then signed
    /// x and y offsets; trailing text or a field without progress yields None (mask zero).
    pub fn parse(text: &str) -> Option<Self> {
        let bytes = text.as_bytes();
        let mut index = usize::from(bytes.first() == Some(&b'='));
        let mut result = Self::default();
        let field = |index: &mut usize| {
            let start = *index;
            let value = read_geometry_int(bytes, index);
            (*index != start).then_some(value)
        };
        if !matches!(bytes.get(index), Some(b'+' | b'-' | b'x')) {
            result.width = Some(field(&mut index)?);
        }
        if matches!(bytes.get(index), Some(b'x' | b'X')) {
            index += 1;
            result.height = Some(field(&mut index)?);
        }
        for axis in 0..WINDOW_GEOMETRY_AXES {
            let Some(sign @ (b'+' | b'-')) = bytes.get(index).copied() else {
                break;
            };
            index += 1;
            let value = field(&mut index)?;
            let negative = sign == b'-';
            let value = if negative {
                value.wrapping_neg()
            } else {
                value
            };
            if axis == 0 {
                result.x = Some(value);
                result.from_right = negative;
            } else {
                result.y = Some(value);
                result.from_bottom = negative;
            }
        }
        let empty = result == Self::default();
        (index == bytes.len() && !empty).then_some(result)
    }
}

/// Concrete child role; an arbitrary widget can occupy the custom titlebar slot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowSlot {
    Titlebar,
    Content,
}

impl WindowSlot {
    fn index(self) -> usize {
        match self {
            Self::Titlebar => 0,
            Self::Content => 1,
        }
    }
}

/// Logical client defaults: -1 selects natural size, zero setters normalize to one, positive values
/// stay literal. They do not resize a mapped native window.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WindowDefaultSize {
    pub width: i32,
    pub height: i32,
}

impl Default for WindowDefaultSize {
    fn default() -> Self {
        Self {
            width: UNSET_WINDOW_DEFAULT_SIZE,
            height: UNSET_WINDOW_DEFAULT_SIZE,
        }
    }
}

/// Rejected ownership, lifetime or geometry operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowError {
    /// Title contains an embedded NUL.
    InvalidTitle,
    Widget(WidgetError),
    Geometry(GeometryError),
    ObsoleteSnapshot,
    /// Empty, oversized or signed-unrepresentable allocation.
    InvalidBounds,
    InvalidTitlebarHeight,
    InvalidDefaultSize,
    MissingHeaderBar,
    CannotDefault,
    InvalidFocus,
    InvalidModifier,
    InvalidTransientParent,
    InvalidAttachment,
    InvalidWmClass,
    KeySchedulingFailed,
    KeyLookupFailed,
}

impl From<WidgetError> for WindowError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<GeometryError> for WindowError {
    fn from(error: GeometryError) -> Self {
        Self::Geometry(error)
    }
}

impl fmt::Display for WindowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "window composition rejected: {self:?}")
    }
}

impl std::error::Error for WindowError {}

#[derive(Clone)]
pub enum WindowPolicyChange {
    DestroyWithParent(bool),
    TransientFor(Option<Window>),
    MnemonicModifier(u32),
}

#[derive(Clone)]
pub enum WindowPropertyValue {
    Bool(bool),
    Integer(i32),
    Text(Option<Arc<str>>),
    Window(Option<Window>),
    Image(Option<Arc<crate::image::ImagePixels>>),
    Application(Option<crate::application::Application>),
    Type(WindowType),
    Position(WindowPosition),
    Widget(Option<WidgetState>),
    Screen(Option<crate::gdk_desktop::GdkNativeScreen>),
}

#[derive(Clone)]
pub struct WindowPropertyNotification {
    pub name: &'static str,
    pub value: WindowPropertyValue,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowPropertyError {
    WrongValue,
    UnknownProperty,
    Window(WindowError),
}

impl From<WindowError> for WindowPropertyError {
    fn from(error: WindowError) -> Self {
        Self::Window(error)
    }
}

struct Inner {
    widget: WidgetState,
    owner: OwnerId,
    window_type: WindowType,
    environment: WindowEnvironment,
    state: RefCell<State>,
    base_handler: Cell<Option<HandlerId>>,
    changed: Signal<WindowChange>,
    policy_changed: Signal<WindowPolicyChange>,
    keys_queue: WindowKeysQueue,
    key_table: RefCell<Option<Rc<Vec<WindowKeyEntry>>>>,
    keys_changed: Signal<Window>,
    keys_changed_after: Signal<Window>,
    accelerator_policy: AcceleratorPolicy,
    accelerator_target: AcceleratorTarget,
    accelerator_groups: RefCell<Vec<WindowAcceleratorBinding>>,
    mnemonic_modifier: Cell<u32>,
    mnemonics_visible: Cell<bool>,
    mnemonics: WindowMnemonicState,
    set_focus: Signal<WindowFocusRequest>,
    set_focus_after: Signal<WindowFocusRequest>,
    default_activated: Signal<Window>,
    default_activated_after: Signal<Window>,
    focus_activated: Signal<Window>,
    focus_activated_after: Signal<Window>,
    activation_emissions: RefCell<Vec<(WindowActivationKind, Rc<Cell<bool>>)>>,
    next_default: Cell<u64>,
    next_focus: Cell<u64>,
    default_hook: RefCell<Option<SelectionHook>>,
    focus_hook: RefCell<Option<SelectionHook>>,
    initial_focus: RefCell<Option<WindowFocusBinding>>,
    focus_visible: Cell<bool>,
    focus_state: WindowFocusState,
    active_widget_menu: RefCell<Option<ActiveWidgetMenu>>,
    gpu_preference: Cell<Option<crate::gpu::GpuPreference>>,
    focus_on_map: Cell<bool>,
    position: Cell<WindowPosition>,
    position_pending: Cell<bool>,
    wm_class: RefCell<WindowWmClass>,
    wm_class_explicit: Cell<bool>,
    maximized: Cell<bool>,
    fullscreen: Cell<bool>,
    csd_rgba: Cell<bool>,
    csd_requested: Cell<bool>,
    startup_id: RefCell<Option<Arc<str>>>,
    geometry_hints: Cell<crate::gdk_window::GdkGeometryHints>,
    hide_titlebar_when_maximized: Cell<bool>,
    icon_source: RefCell<WindowIconSource>,
    application: RefCell<Option<crate::application::WeakApplication>>,
    transient_parent: RefCell<Option<TransientParent>>,
    destroy_with_parent: Cell<bool>,
    explicit_group: RefCell<Option<WindowGroup>>,
    attachment: RefCell<Option<WindowAttachment>>,
    children_destroying: Signal<Window>,
    children_destroying_announced: Cell<bool>,
    native_bridge: RefCell<Weak<WindowNativeInner>>,
    popup_creation: Cell<bool>,
    owned_presentation: WindowOwnedPresentation,
    decoration_context: RefCell<Option<crate::context::WeakMainContext>>,
    decoration_runtime: RefCell<Option<crate::context::WeakEventRuntime>>,
    automatic_native: RefCell<Option<WindowAutomaticNative>>,
    native_failure: RefCell<Option<crate::widget::WidgetNativeError>>,
    initial_hints: Cell<WindowInitialHints>,
    fullscreen_monitor: Cell<Option<usize>>,
    initial_position: Cell<Option<(i32, i32)>>,
    // The last logical size sent to the native window (GTK's info->last.configure_request), and
    // GTK's need_default_size: set until the first map and again by unrealization.
    configure_request: Cell<Option<(i32, i32)>>,
    need_default_size: Cell<bool>,
    has_user_ref_count: Cell<bool>,
    debugging: WindowDebuggingSignals,
    plug_role: RefCell<Option<WindowPlugRole>>,
    /// GTK's info->using_default_icon: the native icon came from a non-empty default list.
    using_default_icon: Cell<bool>,
    subclass_map: RefCell<Option<WindowSubclassMapStep>>,
    dialog_action_area: RefCell<Option<WeakWidgetState>>,
    offscreen: Cell<bool>,
    raster_scale: Cell<crate::scaling::ScaleFactor>,
    // GtkWindowPrivate popovers, and whether a size_allocate pass places them right now.
    popovers: RefCell<Vec<WindowPopover>>,
    allocating: Cell<bool>,
    // Composition revision, title-forwarding ordinals with their completion watermark, and the
    // gate of reported default activation.
    revision: Cell<u64>,
    title_ordinal: Cell<u64>,
    title_watermark: Cell<u64>,
    title_exhausted: Cell<bool>,
    title_outcome: RefCell<Option<WindowTitleForwarding>>,
    default_gate: Cell<DefaultGate>,
}

/// GtkWindowPopover: a popover child with its last side and pointed rectangle (window space).
/// Weak: dropping the popover's last owner drops it; stale entries are pruned later.
struct WindowPopover {
    popover: crate::popover::WeakPopover,
    widget: WeakWidgetState,
    position: crate::popover::PopoverPosition,
    pointing: crate::geometry::GdkRectangle,
    clamp: bool,
}

/// A concrete subclass's own map (true) or unmap (false) step, run before the window class.
pub(crate) type WindowSubclassMapStep = Rc<dyn Fn(&Window, bool)>;

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(handler) = self.base_handler.take() {
            self.widget.disconnect_changed(handler);
        }
        self.state.get_mut().release(self.owner);
    }
}

/// Concrete top-level composition body. Native creation, mapping, modality,
/// focus, resize negotiation and client shadows remain adapter responsibilities.
#[derive(Clone)]
pub struct Window {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakWindow {
    inner: Weak<Inner>,
}

impl WeakWindow {
    pub fn upgrade(&self) -> Option<Window> {
        self.inner.upgrade().map(|inner| Window { inner })
    }
}

#[derive(Debug)]
pub enum WindowKeyPropagationError {
    Runtime(crate::context::EventRuntimeError),
    WrongEvent,
}

struct WindowWidgetClass(WeakWindow);

/// gtk_plug_realize event mask of a plug realized as a child widget.
const CHILD_PLUG_EVENTS: crate::gdk_event::GdkEventMask = crate::gdk_event::GdkEventMask::EXPOSURE
    .union(crate::gdk_event::GdkEventMask::KEY_PRESS)
    .union(crate::gdk_event::GdkEventMask::KEY_RELEASE)
    .union(crate::gdk_event::GdkEventMask::ENTER_NOTIFY)
    .union(crate::gdk_event::GdkEventMask::LEAVE_NOTIFY)
    .union(crate::gdk_event::GdkEventMask::STRUCTURE);
/// gtk_window_realize event mask of a toplevel, added to the widget's own events.
const TOPLEVEL_REALIZE_EVENTS: crate::gdk_event::GdkEventMask =
    crate::gdk_event::GdkEventMask::EXPOSURE
        .union(crate::gdk_event::GdkEventMask::BUTTON_PRESS)
        .union(crate::gdk_event::GdkEventMask::BUTTON_RELEASE)
        .union(crate::gdk_event::GdkEventMask::BUTTON_MOTION)
        .union(crate::gdk_event::GdkEventMask::KEY_PRESS)
        .union(crate::gdk_event::GdkEventMask::KEY_RELEASE)
        .union(crate::gdk_event::GdkEventMask::ENTER_NOTIFY)
        .union(crate::gdk_event::GdkEventMask::LEAVE_NOTIFY)
        .union(crate::gdk_event::GdkEventMask::FOCUS_CHANGE)
        .union(crate::gdk_event::GdkEventMask::STRUCTURE);

impl WindowWidgetClass {
    /// The owning window when the class callback targets its own widget state.
    fn owner_of(&self, widget: &WidgetState) -> Option<Window> {
        self.0
            .upgrade()
            .filter(|owner| owner.widget().shares_state_with(widget))
    }
}

impl crate::widget::WidgetClass for WindowWidgetClass {
    fn can_draw_directly(&self) -> bool {
        true
    }

    // Runs inside the destroy emission, before GtkContainer's destroy removes the content, so
    // children-destroying observers (a tearoff menu) still find their admissions.
    fn destroy(&self, widget: &WidgetState) {
        if let Some(owner) = self.owner_of(widget) {
            owner.announce_children_destroying();
        }
    }

    fn focus_in_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        if let Some(owner) = self.owner_of(&event.widget) {
            if owner.widget().is_visible() {
                owner.observe_focus_state(true);
            }
        }
        false
    }

    fn focus_out_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        if let Some(owner) = self.owner_of(&event.widget) {
            owner.observe_focus_state(false);
        }
        false
    }

    fn window_state_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        if let Some(owner) = self.owner_of(&event.widget) {
            if let crate::gdk_event::GdkEventPayload::WindowState {
                changed_mask,
                new_window_state,
            } = event.event.payload()
            {
                let maximized = crate::gdk_window::GDK_WINDOW_STATE_MAXIMIZED;
                let fullscreen = crate::gdk_window::GDK_WINDOW_STATE_FULLSCREEN;
                let focused = crate::gdk_window::GDK_WINDOW_STATE_FOCUSED;
                if *changed_mask & fullscreen != 0 {
                    owner
                        .inner
                        .fullscreen
                        .set(*new_window_state & fullscreen != 0);
                }
                if *changed_mask & maximized != 0 {
                    owner.observe_maximized(*new_window_state & maximized != 0);
                }
                if *changed_mask & focused != 0 {
                    owner.observe_wm_focus_state(*new_window_state & focused != 0);
                }
                // gtk_window_state_event: window buttons and the titlebar follow both states.
                if *changed_mask & (maximized | fullscreen) != 0 {
                    let _ = owner.update_titlebar();
                    owner.sync_dialog_shape();
                }
            }
        }
        false
    }

    /// A toplevel without an adopted native window creates one through its environment's native
    /// services; popups keep their owners' create_popup path, adopted windows realize directly.
    fn realize(&self, widget: &WidgetState) -> Result<(), crate::widget::WidgetNativeError> {
        let owner = self
            .owner_of(widget)
            .ok_or(crate::widget::WidgetNativeError::WrongWindow)?;
        // gtk_plug_realize for a plug that is a socket's child: a child window of its parent.
        // A GtkWindow always has a window, also before any native one was adopted.
        if widget.has_container_parent() {
            widget.set_has_window(true)?;
            crate::container::realize_own_window(widget, CHILD_PLUG_EVENTS)?;
            return Ok(());
        }
        if owner.creates_own_native() {
            return owner.realize_native_toplevel();
        }
        // An offscreen window's GDK window is its Rust raster target, not a native window.
        if owner.inner.offscreen.get() {
            return widget.set_realized(true);
        }
        widget.realize_adopted_window()
    }

    fn unrealize<'a>(
        &'a self,
        widget: &'a WidgetState,
    ) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            if let Some(owner) = self.owner_of(widget) {
                owner.release_automatic_native(false);
                owner.inner.need_default_size.set(true);
            }
            widget.unrealize_default().await
        })
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let Some(owner) = self.owner_of(widget) else {
                return widget.unmap_default().await;
            };
            owner.run_subclass_map_step(false);
            // gtk_window_unmap: the window hides, then its shown child unmaps.
            widget.unmap_container_default().await
        })
    }

    fn map<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let owner = self
                .owner_of(widget)
                .ok_or(crate::widget::WidgetNativeError::WrongWindow)?;
            // gtk_window_map, also for a socket's child plug: the shown child maps first. The
            // default size no longer applies once the window maps.
            owner.inner.need_default_size.set(false);
            if widget.has_container_parent() {
                return widget.map_container_default().await;
            }
            owner.run_subclass_map_step(true);
            let startup = owner.prepare_startup_map().await?;
            // gtk_plug_map marks a toplevel plug mapped; its embedder maps the native window.
            let request = if owner.inner.plug_role.borrow().is_some() {
                widget.set_mapped(true)?;
                None
            } else {
                // gtk_window_map maps its shown child, then shows its window.
                widget.map_container_default().await?
            };
            if let Some(job) = startup {
                job.complete().await?;
            }
            let committed = crate::widget::WidgetNativeError::Window;
            if !owner.inner.mnemonics.explicit.get() {
                owner.set_mnemonics_visible(false).map_err(committed)?;
            }
            let focus_visible = owner
                .transient_for()
                .is_some_and(|parent| parent.get_focus_visible());
            owner.set_focus_visible(focus_visible).map_err(committed)?;
            // gtk_offscreen_window_show replaces gtk_window_show, which moves the initial focus.
            if !owner.inner.offscreen.get() {
                owner.initialize_focus_after_map().map_err(committed)?;
            }
            Ok(request)
        })
    }

    fn focus(&self, request: &crate::widget::WidgetFocusRequest) -> Result<bool, WidgetError> {
        let Some(owner) = self.owner_of(&request.widget) else {
            return request.widget.focus_default();
        };
        let role = owner.inner.plug_role.borrow().clone();
        match role {
            Some(role) => (role.focus)(request),
            None => owner.focus_toplevel(request.direction),
        }
    }

    fn move_focus(&self, request: &crate::widget::WidgetFocusRequest) -> Result<(), WidgetError> {
        match self.owner_of(&request.widget) {
            Some(owner) if request.widget.is_toplevel() => owner.move_focus_toplevel(request),
            _ => request.widget.move_focus_default(request.direction),
        }
    }

    fn get_preferred_width(&self, _widget: &WidgetState) -> crate::widget_layout::WidgetAxisSize {
        self.measure(crate::widget_layout::WidgetLayoutAxis::Horizontal, -1)
    }

    fn get_preferred_height(&self, _widget: &WidgetState) -> crate::widget_layout::WidgetAxisSize {
        self.measure(crate::widget_layout::WidgetLayoutAxis::Vertical, -1)
    }

    fn get_preferred_width_for_height(
        &self,
        _widget: &WidgetState,
        height: i32,
    ) -> crate::widget_layout::WidgetAxisSize {
        self.measure(crate::widget_layout::WidgetLayoutAxis::Horizontal, height)
    }

    fn get_preferred_height_for_width(
        &self,
        _widget: &WidgetState,
        width: i32,
    ) -> crate::widget_layout::WidgetAxisSize {
        self.measure(crate::widget_layout::WidgetLayoutAxis::Vertical, width)
    }

    // The window places its border itself, so its own allocation keeps the whole client area.
    fn adjust_size_request(
        &self,
        widget: &WidgetState,
        axis: crate::widget_layout::WidgetLayoutAxis,
        request: crate::widget_layout::WidgetAxisSize,
    ) -> Result<crate::widget_layout::WidgetAxisSize, crate::widget_layout::WidgetLayoutError> {
        widget
            .layout_properties()
            .adjust_size_request(axis, request)
    }

    fn adjust_size_allocation(
        &self,
        widget: &WidgetState,
        axis: crate::widget_layout::WidgetLayoutAxis,
        allocation: crate::widget_layout::WidgetAxisAllocation,
    ) -> Result<crate::widget_layout::WidgetAxisAllocation, crate::widget_layout::WidgetLayoutError>
    {
        widget
            .layout_properties()
            .adjust_size_allocation(axis, widget.direction(), allocation)
    }

    fn adjust_baseline_request(
        &self,
        widget: &WidgetState,
        baselines: crate::widget_layout::WidgetBaselines,
    ) -> Result<crate::widget_layout::WidgetBaselines, crate::widget_layout::WidgetLayoutError>
    {
        widget
            .layout_properties()
            .adjust_baseline_request(baselines)
    }

    fn adjust_baseline_allocation(
        &self,
        widget: &WidgetState,
        baseline: i32,
    ) -> Result<i32, crate::widget_layout::WidgetLayoutError> {
        widget
            .layout_properties()
            .adjust_baseline_allocation(baseline)
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: crate::geometry::GdkRectangle,
        _baseline: i32,
    ) -> Result<(), crate::widget::WidgetClassError> {
        widget.set_allocation(allocation)?;
        let owner = self
            .0
            .upgrade()
            .ok_or(crate::widget::WidgetClassError::StaleOperation)?;
        // gtk_window_size_allocate: the content first, then every popover's placement.
        let reentered = owner.inner.allocating.replace(true);
        let allocated = owner.allocate_children(allocation);
        if allocated.is_ok() {
            owner.allocate_popovers();
            owner.sync_dialog_shape();
        }
        owner.inner.allocating.set(reentered);
        allocated
    }

    fn check_resize(&self, _widget: &WidgetState) -> Result<bool, crate::widget::WidgetClassError> {
        match self.0.upgrade() {
            Some(owner) => owner.toplevel_check_resize(),
            None => Ok(false),
        }
    }

    fn button_press_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        if event.widget.dispatch_event_controllers(
            &event.event,
            crate::event_controller::PropagationPhase::Bubble,
        ) {
            return true;
        }
        self.0
            .upgrade()
            .and_then(|owner| owner.inner.native_bridge.borrow().upgrade())
            .is_some_and(|adapter| WindowNative(adapter).queue_titlebar_input(&event.event))
    }

    fn key_press_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        self.key_event(event)
    }

    fn key_release_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        self.key_event(event)
    }

    // gtk_window_draw: the CSS background and border unless app-paintable, then GtkContainer's
    // draw of the content, titlebar and popovers. An OffscreenWindow's handler draws its child.
    fn draw_checked(
        &self,
        draw: &crate::widget::WidgetDraw,
    ) -> Result<bool, crate::widget::WidgetClassError> {
        let Some(owner) = self.owner_of(&draw.widget) else {
            return Ok(false);
        };
        if owner.inner.offscreen.get() {
            return Ok(false);
        }
        if !draw.widget.get_app_paintable() {
            crate::container::draw_css_box(&draw.widget, &draw.context, draw.widget.allocation())?;
        }
        crate::container::draw_container_children(draw)
    }
}

impl WindowWidgetClass {
    fn measure(
        &self,
        axis: crate::widget_layout::WidgetLayoutAxis,
        constraint: i32,
    ) -> crate::widget_layout::WidgetAxisSize {
        self.0
            .upgrade()
            .and_then(|owner| owner.measure_children(axis, constraint).ok())
            .unwrap_or(crate::widget_layout::WidgetAxisSize {
                minimum: -1,
                natural: -1,
            })
    }

    /// GTK key order: accelerators and mnemonics, the focus chain (whichever X window got the key),
    /// then the widget default and key bindings. A failed lookup stops delivery like a handled key.
    fn key_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        let Some(window) = self.0.upgrade() else {
            return false;
        };
        let pressed = event.event.get_event_type() == crate::gdk_event::GdkEventType::KeyPress;
        if pressed && window.activate_key(&event.event) != Ok(false) {
            return true;
        }
        if window.propagate_key_current(&event.event) {
            return true;
        }
        if event.widget.key_event_default(event) {
            return true;
        }
        if !pressed || window.widget().is_destroyed() {
            return false;
        }
        event.event.get_keyval().is_some_and(|keyval| {
            let state = event.event.get_state().unwrap_or(0);
            window.handle_key_binding(keyval, state) != Ok(false)
        })
    }
}

fn window_widget_error(error: WindowError) -> WidgetError {
    match error {
        WindowError::Widget(error) => error,
        _ => WidgetError::HierarchyUnavailable,
    }
}

/// The move-focus direction bound to a key with the given default-mask modifiers, if any.
fn move_focus_binding(keyval: u32, modifiers: u32) -> Option<WidgetFocusDirection> {
    let control = crate::accelerator::ACCEL_CONTROL;
    let shift = crate::accelerator::ACCEL_SHIFT;
    let plain = modifiers & !control == 0;
    if WINDOW_TAB_KEYS.contains(&keyval) && modifiers & !(control | shift) == 0 {
        return Some(if modifiers & shift == 0 {
            WidgetFocusDirection::TabForward
        } else {
            WidgetFocusDirection::TabBackward
        });
    }
    if keyval == WINDOW_ISO_LEFT_TAB_KEY && modifiers & !(control | shift) == 0 {
        return Some(WidgetFocusDirection::TabBackward);
    }
    WINDOW_ARROW_KEYS
        .iter()
        .find(|(key, _)| *key == keyval && plain)
        .map(|(_, direction)| *direction)
}

impl Window {
    pub fn activate_key(&self, event: &crate::gdk_event::GdkEvent) -> Result<bool, WindowError> {
        if event.get_event_type() != crate::gdk_event::GdkEventType::KeyPress {
            return Ok(false);
        }
        let screen = self
            .widget()
            .bound_native_screen()
            .map_err(|_| WindowError::KeyLookupFailed)?;
        if let Some(screen) = screen {
            let keymap = screen
                .get_prepared_keymap()
                .map_err(|_| WindowError::KeyLookupFailed)?;
            if let Some(keymap) = keymap {
                return self.activate_key_with_keymap(event, &keymap);
            }
        }
        let Some(keyval) = event.get_keyval() else {
            return Ok(false);
        };
        let modifiers = event.get_state().unwrap_or(0)
            & (self.inner.accelerator_policy.get_default_mod_mask()
                | WINDOW_ACTION_EXTRA_MODIFIERS);
        let entries = self.key_table()?;
        let keyval = crate::keysym::lower_keyval(keyval);
        let matches = entries.iter().copied().filter(|entry| {
            crate::keysym::lower_keyval(entry.key.keyval) == keyval
                && entry.key.modifiers == modifiers
        });
        self.activate_key_or_menubar(matches, event)
    }

    /// A found mnemonic answers alone; an accelerator that does not activate, or no entry,
    /// falls back to the gtk-menu-bar-accel menubar activation.
    fn activate_key_or_menubar(
        &self,
        matches: impl IntoIterator<Item = WindowKeyEntry>,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<bool, WindowError> {
        if let Some(entry) = self.first_enabled_entry(matches) {
            if entry.mnemonic {
                return self.mnemonic_activate(entry.key.keyval, entry.key.modifiers);
            }
            if self.activate_accelerator(entry.key)? {
                return Ok(true);
            }
        }
        Ok(self.activate_menubar(event))
    }

    /// gtk_window_activate_menubar: the gtk-menu-bar-accel key (default F10) first moves focus
    /// into the titlebar, else selects the first item of the first viewable menubar.
    fn activate_menubar(&self, event: &crate::gdk_event::GdkEvent) -> bool {
        let setting = self
            .widget()
            .bound_settings()
            .ok()
            .flatten()
            .and_then(|settings| settings.get(WINDOW_MENU_BAR_ACCEL_SETTING).ok());
        let accelerator = match setting {
            Some(crate::settings::SettingValue::Text(Some(text))) => text,
            Some(_) => return false,
            None => WINDOW_MENU_BAR_ACCEL_DEFAULT.to_owned(),
        };
        let policy = &self.inner.accelerator_policy;
        let Ok(key) = policy.parse(&accelerator) else {
            return false;
        };
        let mask = policy.get_default_mod_mask();
        let state = event.get_state().unwrap_or(0);
        if key.keyval == 0
            || event.get_keyval() != Some(key.keyval)
            || state & mask != key.modifiers & mask
        {
            return false;
        }
        let focus = self.get_focus().map(|focus| focus.widget_state());
        if let Some(titlebar) = self.snapshot().titlebar.as_ref() {
            let inside = focus
                .as_ref()
                .is_some_and(|focus| focus.is_ancestor(&titlebar.widget).unwrap_or(false));
            let direction = crate::widget::WidgetFocusDirection::TabForward;
            if !inside && titlebar.widget.child_focus(direction).unwrap_or(false) {
                return true;
            }
        }
        let mut menubars = Vec::new();
        self.collect_viewable_menubars(&self.widget(), &mut menubars);
        menubars.sort_by_key(|menubar| {
            let area = menubar.widget().allocation();
            (area.y, area.x)
        });
        let Some(first) = menubars.first() else {
            return false;
        };
        let shell = first.shell();
        shell.set_keyboard_mode(true);
        let _ = shell.select_first(false);
        true
    }

    /// _gtk_menu_bar_get_viewable_menu_bars: menubars whose ancestors are all mapped.
    fn collect_viewable_menubars(
        &self,
        widget: &WidgetState,
        menubars: &mut Vec<crate::menu::MenuBar>,
    ) {
        let Some(body) = widget.capture_owned_body().ok().flatten() else {
            return;
        };
        if let Some(menubar) = body.downcast_ref::<crate::menu::MenuBar>() {
            let mut viewable = true;
            let mut current = Some(widget.clone());
            while let Some(node) = current {
                viewable &= node.get_mapped();
                current = node.container_parent();
            }
            if viewable {
                menubars.push(menubar.clone());
            }
        }
        for child in body.all_children().unwrap_or_default() {
            self.collect_viewable_menubars(&child.widget_state(), menubars);
        }
    }

    /// Delivers a key event along the focus chain inside the runtime's current-event scope.
    pub fn propagate_key_event(
        &self,
        runtime: &crate::context::EventRuntime,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<bool, WindowKeyPropagationError> {
        if !matches!(
            event.get_event_type(),
            crate::gdk_event::GdkEventType::KeyPress | crate::gdk_event::GdkEventType::KeyRelease
        ) {
            return Err(WindowKeyPropagationError::WrongEvent);
        }
        runtime
            .with_current_event(&self.widget(), event, || self.propagate_key_current(event))
            .map_err(WindowKeyPropagationError::Runtime)
    }

    /// Walks from the focus widget toward this window, delivering to sensitive widgets until one
    /// handles the event. Only the focus widget itself receives target delivery.
    fn propagate_key_current(&self, event: &crate::gdk_event::GdkEvent) -> bool {
        let window = self.widget();
        // GTK walks priv->focus_widget: a hidden window's pending initial focus gets nothing.
        let mut current = self.selected_focus().map(|focus| focus.widget_state());
        let mut target = true;
        while let Some(focus) = current {
            if focus.shares_state_with(&window)
                || focus.is_destroyed()
                || !focus
                    .get_toplevel()
                    .is_ok_and(|root| root.shares_state_with(&window))
            {
                break;
            }
            if focus.is_effectively_sensitive() && focus.emit_event(event, target) {
                return true;
            }
            target = false;
            current = focus.container_parent();
        }
        false
    }
}

// GTK's CLAMP: the high bound wins when the bounds cross (a popover larger than its window).
fn clamp_popover_axis(value: i32, low: i32, high: i32) -> i32 {
    if value > high {
        high
    } else if value < low {
        low
    } else {
        value
    }
}

/// gtkwindow.c popover management: anchored popovers are internal children with their own
/// child GdkWindow, placed by the allocation pass; client-side shadow borders count as zero.
impl Window {
    /// _gtk_window_add_popover: tracks a popover its caller has just claimed as a child; clamp
    /// keeps the placement inside the window (GTK passes TRUE).
    pub(crate) fn add_popover(&self, popover: &crate::popover::Popover, clamp: bool) {
        let widget = popover.widget();
        let mut popovers = self.inner.popovers.borrow_mut();
        popovers.retain(|entry| entry.widget.upgrade().is_some());
        if popovers.iter().any(|entry| entry.holds(&widget)) {
            return;
        }
        popovers.push(WindowPopover {
            popover: popover.downgrade(),
            widget: widget.downgrade(),
            position: popover.get_position(),
            pointing: crate::geometry::GdkRectangle::default(),
            clamp,
        });
    }

    /// _gtk_window_remove_popover's bookkeeping; the caller unparents the popover.
    pub(crate) fn remove_popover(&self, widget: &WidgetState) {
        let retired: Vec<WindowPopover> = {
            let mut popovers = self.inner.popovers.borrow_mut();
            let (retired, kept) = std::mem::take(&mut *popovers)
                .into_iter()
                .partition(|entry| entry.holds(widget) || entry.widget.upgrade().is_none());
            *popovers = kept;
            retired
        };
        drop(retired);
    }

    pub(crate) fn has_popover(&self, widget: &WidgetState) -> bool {
        self.inner
            .popovers
            .borrow()
            .iter()
            .any(|entry| entry.holds(widget))
    }

    /// _gtk_window_set_popover_position: records the side and the pointed rectangle in window
    /// coordinates; false for a widget that is not a popover of this window (GTK warns).
    pub(crate) fn set_popover_position(
        &self,
        widget: &WidgetState,
        position: crate::popover::PopoverPosition,
        pointing: crate::geometry::GdkRectangle,
    ) -> bool {
        let mut popovers = self.inner.popovers.borrow_mut();
        let Some(entry) = popovers.iter_mut().find(|entry| entry.holds(widget)) else {
            return false;
        };
        entry.position = position;
        entry.pointing = pointing;
        true
    }

    // The live popover bodies, in the order they were added.
    fn popover_children(&self) -> Vec<OwnedWidget> {
        let widgets: Vec<WidgetState> = self
            .inner
            .popovers
            .borrow()
            .iter()
            .filter_map(|entry| entry.widget.upgrade())
            .filter(|widget| !widget.is_destroyed())
            .collect();
        widgets
            .iter()
            .filter_map(|widget| widget.capture_owning_body().ok())
            .collect()
    }

    /// popover_get_rect: the natural size beside the recorded rectangle on its side (left/right
    /// swap in RTL), centered and clamped on the other axis, or stretched when expanding there.
    pub(crate) fn popover_rect(
        &self,
        widget: &WidgetState,
    ) -> Result<crate::geometry::GdkRectangle, crate::widget::WidgetClassError> {
        use crate::popover::PopoverPosition;
        use crate::widget_layout::{WidgetLayoutAxis, WidgetLayoutDirection};
        let (position, pointing, clamp) = {
            let popovers = self.inner.popovers.borrow();
            let entry = popovers
                .iter()
                .find(|entry| entry.holds(widget))
                .ok_or(crate::widget::WidgetClassError::InvalidRequest)?;
            (entry.position, entry.pointing, entry.clamp)
        };
        let (_, request) = widget.get_preferred_size()?;
        let area = self.widget().allocation();
        let mut rect = crate::geometry::GdkRectangle {
            x: 0,
            y: 0,
            width: request.width,
            height: request.height,
        };
        let centered = |start: i32, extent: i32, size: i32| start + extent / 2 - size / 2;
        if matches!(position, PopoverPosition::Left | PopoverPosition::Right) {
            if request.height < area.height && widget.compute_expand(WidgetLayoutAxis::Vertical)? {
                rect.y = area.y;
                rect.height = area.height;
            } else {
                let start = centered(pointing.y, pointing.height, request.height);
                rect.y = clamp_popover_axis(start, 0, area.y + area.height - request.height);
            }
            let left_to_right = widget.direction() == WidgetLayoutDirection::LeftToRight;
            if (position == PopoverPosition::Left) == left_to_right {
                rect.x = pointing.x - request.width;
            } else {
                rect.x = pointing.x + pointing.width;
                if clamp {
                    rect.x = rect.x.min(area.width - request.width);
                }
            }
        } else {
            if request.width < area.width && widget.compute_expand(WidgetLayoutAxis::Horizontal)? {
                rect.x = area.x;
                rect.width = area.width;
            } else {
                let start = centered(pointing.x, pointing.width, request.width);
                rect.x = clamp_popover_axis(start, 0, area.x + area.width - request.width);
            }
            if position == PopoverPosition::Top {
                rect.y = pointing.y - request.height;
            } else {
                rect.y = pointing.y + pointing.height;
                if clamp {
                    rect.y = rect.y.min(area.height - request.height);
                }
            }
        }
        Ok(rect)
    }

    /// The popover pass of gtk_window_size_allocate: every shown popover is placed again. A
    /// popover's failure is kept on that popover (Popover::take_error), not on the window.
    fn allocate_popovers(&self) {
        let popovers: Vec<crate::popover::Popover> = self
            .inner
            .popovers
            .borrow()
            .iter()
            .filter_map(|entry| entry.popover.upgrade())
            .collect();
        for popover in popovers {
            popover.place_in_window_keeping_error(self);
        }
    }

    /// True while gtk_window_size_allocate runs, whose popover pass places every popover.
    pub(crate) fn allocating_popovers(&self) -> bool {
        self.inner.allocating.get()
    }
}

impl WindowPopover {
    fn holds(&self, widget: &WidgetState) -> bool {
        self.widget
            .upgrade()
            .is_some_and(|tracked| tracked.shares_state_with(widget))
    }
}

impl Default for Window {
    fn default() -> Self {
        Self::new()
    }
}

impl WidgetObject for Window {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        // gtk_window_forall without internals visits the bin child, then the custom titlebar
        // (title_box), so foreach and show_all reach it too (hex2-h06 showall probe).
        let snapshot = self.snapshot();
        crate::widget_object::collect_show_all_children(
            snapshot
                .content
                .iter()
                .chain(snapshot.titlebar.iter())
                .map(|child| &child.object),
        )
    }

    // gtk_container_add on a GtkBin: only an empty window takes a child.
    fn add_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildAdditionError> {
        if self.child().is_some() {
            return Err(crate::widget_object::WidgetChildAdditionError::Refused);
        }
        self.set_child(Some(child))
            .map(drop)
            .map_err(crate::widget_object::WidgetChildAdditionError::class)
    }

    // gtk_window_remove: the custom titlebar, else GtkBin's removal of the content child.
    fn remove_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildRemovalError> {
        let snapshot = self.snapshot();
        let holds = |slot: WindowSlot| {
            snapshot
                .child(slot)
                .is_some_and(|entry| entry.widget.shares_state_with(&child.widget_state()))
        };
        let slot = if holds(WindowSlot::Content) {
            WindowSlot::Content
        } else if holds(WindowSlot::Titlebar) {
            WindowSlot::Titlebar
        } else {
            return Err(crate::widget_object::WidgetChildRemovalError::NotChild);
        };
        self.replace(slot, None)
            .map(drop)
            .map_err(crate::widget_object::WidgetChildRemovalError::class)
    }

    // gtk_window_forall with internals also visits the popovers (here after the content).
    fn forall_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        let snapshot = self.snapshot();
        let mut children = crate::widget_object::collect_show_all_children(
            snapshot
                .content
                .iter()
                .chain(snapshot.titlebar.iter())
                .map(|child| &child.object),
        )?;
        children.extend(self.popover_children());
        Ok(children)
    }
}

impl Window {
    /// Construct hidden, sensitive composition with no native resources or children.
    pub fn new() -> Self {
        Self::with_environment(&WindowEnvironment::new())
            .expect("fresh window environment accepts its first window")
    }

    pub fn with_environment(environment: &WindowEnvironment) -> Result<Self, WindowError> {
        Self::with_type_environment(WindowType::Toplevel, environment)
    }

    pub fn new_with_type(window_type: WindowType) -> Self {
        Self::with_type_environment(window_type, &WindowEnvironment::new())
            .expect("fresh window environment accepts its first window")
    }

    pub fn with_type_environment(
        window_type: WindowType,
        environment: &WindowEnvironment,
    ) -> Result<Self, WindowError> {
        let window = Self {
            inner: Rc::new_cyclic(|owner| Inner {
                widget: WidgetState::with_builtin_class(
                    Rc::new(WindowWidgetClass(WeakWindow {
                        inner: owner.clone(),
                    })),
                    "GtkWindow",
                    "window",
                ),
                owner: OwnerId::new(),
                window_type,
                environment: environment.clone(),
                state: RefCell::new(State::default()),
                base_handler: Cell::new(None),
                changed: Signal::new(),
                policy_changed: Signal::new(),
                keys_queue: WindowKeysQueue::default(),
                key_table: RefCell::new(None),
                keys_changed: Signal::new(),
                keys_changed_after: Signal::new(),
                accelerator_policy: AcceleratorPolicy::default(),
                accelerator_target: AcceleratorTarget::new(OwnerId::new()),
                accelerator_groups: RefCell::new(Vec::new()),
                mnemonic_modifier: Cell::new(ACCEL_ALT),
                mnemonics_visible: Cell::new(true),
                mnemonics: WindowMnemonicState::default(),
                set_focus: Signal::new(),
                set_focus_after: Signal::new(),
                default_activated: Signal::new(),
                default_activated_after: Signal::new(),
                focus_activated: Signal::new(),
                focus_activated_after: Signal::new(),
                activation_emissions: RefCell::new(Vec::new()),
                next_default: Cell::new(0),
                next_focus: Cell::new(0),
                default_hook: RefCell::new(None),
                focus_hook: RefCell::new(None),
                initial_focus: RefCell::new(None),
                focus_visible: Cell::new(true),
                focus_state: WindowFocusState::default(),
                active_widget_menu: RefCell::new(None),
                gpu_preference: Cell::new(None),
                focus_on_map: Cell::new(true),
                position: Cell::new(WindowPosition::None),
                position_pending: Cell::new(false),
                wm_class: RefCell::new(WindowWmClass::default()),
                wm_class_explicit: Cell::new(false),
                maximized: Cell::new(false),
                fullscreen: Cell::new(false),
                csd_rgba: Cell::new(false),
                csd_requested: Cell::new(false),
                startup_id: RefCell::new(None),
                geometry_hints: Cell::new(crate::gdk_window::GdkGeometryHints::default()),
                hide_titlebar_when_maximized: Cell::new(false),
                icon_source: RefCell::new(WindowIconSource::Default),
                application: RefCell::new(None),
                transient_parent: RefCell::new(None),
                destroy_with_parent: Cell::new(false),
                explicit_group: RefCell::new(None),
                attachment: RefCell::new(None),
                children_destroying: Signal::new(),
                children_destroying_announced: Cell::new(false),
                native_bridge: RefCell::new(Weak::new()),
                popup_creation: Cell::new(false),
                owned_presentation: WindowOwnedPresentation::default(),
                decoration_context: RefCell::new(None),
                decoration_runtime: RefCell::new(None),
                automatic_native: RefCell::new(None),
                native_failure: RefCell::new(None),
                initial_hints: Cell::new(WindowInitialHints::default()),
                fullscreen_monitor: Cell::new(None),
                initial_position: Cell::new(None),
                configure_request: Cell::new(None),
                need_default_size: Cell::new(true),
                has_user_ref_count: Cell::new(false),
                debugging: WindowDebuggingSignals::default(),
                plug_role: RefCell::new(None),
                using_default_icon: Cell::new(false),
                subclass_map: RefCell::new(None),
                dialog_action_area: RefCell::new(None),
                offscreen: Cell::new(false),
                raster_scale: Cell::new(crate::scaling::ScaleFactor::default()),
                popovers: RefCell::new(Vec::new()),
                allocating: Cell::new(false),
                revision: Cell::new(0),
                title_ordinal: Cell::new(0),
                title_watermark: Cell::new(0),
                title_exhausted: Cell::new(false),
                title_outcome: RefCell::new(None),
                default_gate: Cell::new(DefaultGate::Open),
            }),
        };
        let body_source = window.downgrade();
        window
            .widget()
            .set_owned_body_capture(move || body_source.upgrade().map(OwnedWidget::new))
            .expect("fresh window body capture");
        window.widget().tag_window(window.downgrade());
        register_live_window(&window.inner);
        let weak = window.downgrade();
        let handler = window
            .widget()
            .connect_changed(move |change| {
                let Some(owner) = weak.upgrade() else {
                    return;
                };
                if matches!(change, WidgetChange::Destroyed) {
                    owner.retire_on_destroy();
                }
                // gtk_window_show realizes a shown toplevel and maps it, gtk_window_hide unmaps it,
                // both before the show or hide handlers run.
                if let WidgetChange::Visible(visible) = change {
                    if visible.current {
                        owner.realize_on_show();
                    }
                    owner.present_visibility_now();
                }
                owner.observe_base_change(change);
            })
            .expect("fresh window base state is live");
        window.inner.base_handler.set(Some(handler));
        let weak = window.downgrade();
        window.inner.changed.connect(move |change| {
            if let Some(window) = weak.upgrade() {
                window.forward_properties(change);
            }
        });
        let weak = window.downgrade();
        window.inner.policy_changed.connect(move |change| {
            if let Some(window) = weak.upgrade() {
                match change {
                    WindowPolicyChange::DestroyWithParent(_) => {
                        window.notify_property("destroy-with-parent")
                    }
                    WindowPolicyChange::TransientFor(_) => window.notify_property("transient-for"),
                    WindowPolicyChange::MnemonicModifier(_) => {}
                }
            }
        });
        window
            .inner
            .accelerator_target
            .bind_window(window.downgrade());
        environment.register(&window);
        Ok(window)
    }

    fn notify_property(&self, name: &'static str) {
        self.widget().notify_property(name);
    }

    pub fn connect_property_notify(
        &self,
        callback: impl Fn(&WindowPropertyNotification) + 'static,
    ) -> HandlerId {
        let weak = self.downgrade();
        self.widget().connect_notify(None, move |event| {
            let Some(owner) = weak.upgrade() else {
                return;
            };
            // The typed extension exposes the requested startup policy; the ordinary public
            // property remains write-only.
            let value = owner.property(event.name).or_else(|| {
                (event.name == "startup-id")
                    .then(|| WindowPropertyValue::Text(owner.inner.startup_id.borrow().clone()))
            });
            if let Some(value) = value {
                callback(&WindowPropertyNotification {
                    name: event.name,
                    value,
                });
            }
        })
    }

    pub fn disconnect_property_notify(&self, handler: HandlerId) -> bool {
        self.widget().disconnect_notify(handler)
    }

    pub fn property(&self, name: &str) -> Option<WindowPropertyValue> {
        use WindowPropertyValue as V;
        Some(match name {
            "title" => V::Text(self.title()),
            "type" => V::Type(self.get_window_type()),
            "window-position" => V::Position(self.get_position_policy()),
            "focus-visible" => V::Bool(self.get_focus_visible()),
            "is-active" => V::Bool(self.is_active()),
            "has-toplevel-focus" => V::Bool(self.has_toplevel_focus()),
            "mnemonics-visible" => V::Bool(self.get_mnemonics_visible()),
            "attached-to" => V::Widget(self.get_attached_to()),
            "default-width" => V::Integer(self.default_size().width),
            "default-height" => V::Integer(self.default_size().height),
            "resizable" => V::Bool(self.resizable()),
            "deletable" => V::Bool(self.deletable()),
            "accept-focus" => V::Bool(self.accept_focus()),
            "is-maximized" => V::Bool(self.is_maximized()),
            "focus-on-map" => V::Bool(self.get_focus_on_map()),
            "hide-titlebar-when-maximized" => V::Bool(self.get_hide_titlebar_when_maximized()),
            "decorated" => V::Bool(self.get_decorated()),
            "has-resize-grip" | "resize-grip-visible" => V::Bool(false),
            "destroy-with-parent" => V::Bool(self.destroy_with_parent()),
            "transient-for" => V::Window(self.transient_for()),
            "icon" => V::Image(self.get_icon()),
            "application" => V::Application(self.get_application()),
            "icon-name" => V::Text(self.get_icon_name()),
            "modal" => V::Bool(self.get_modal()),
            "screen" => V::Screen(self.get_screen()),
            _ => return None,
        })
    }

    pub fn set_property(
        &self,
        name: &str,
        value: WindowPropertyValue,
    ) -> Result<(), WindowPropertyError> {
        use WindowPropertyValue as V;
        match (name, value) {
            ("decorated", V::Bool(value)) => self.request_decorated(value)?,
            ("window-position", V::Position(value)) => self.set_position(value)?,
            ("focus-visible", V::Bool(value)) => self.set_focus_visible(value)?,
            ("mnemonics-visible", V::Bool(value)) => self.set_mnemonics_visible(value)?,
            ("attached-to", V::Widget(value)) => self
                .set_attached_to(value.as_ref())
                .map_err(|_| WindowError::InvalidAttachment)?,
            ("title", V::Text(value)) => self.set_title(value.as_deref())?,
            ("default-width", V::Integer(value)) => self.set_default_width(value)?,
            ("default-height", V::Integer(value)) => self.set_default_height(value)?,
            ("resizable", V::Bool(value)) => self.set_resizable(value),
            ("deletable", V::Bool(value)) => self.set_deletable(value),
            ("accept-focus", V::Bool(value)) => self.set_accept_focus(value),
            ("application", V::Application(value)) => self
                .set_application(value.as_ref())
                .map_err(|_| WindowError::ObsoleteSnapshot)?,
            ("has-resize-grip", V::Bool(_)) => {}
            ("destroy-with-parent", V::Bool(value)) => self.set_destroy_with_parent(value),
            ("transient-for", V::Window(value)) => self
                .set_transient_for(value.as_ref())
                .map_err(|_| WindowError::InvalidTransientParent)?,
            ("modal", V::Bool(value)) => self.set_modal(value)?,
            ("screen", V::Screen(Some(screen))) => self
                .request_screen(&screen)
                .map_err(|_| WindowError::ObsoleteSnapshot)?,
            (name, _) if self.property(name).is_some() => {
                return Err(WindowPropertyError::WrongValue);
            }
            _ => return Err(WindowPropertyError::UnknownProperty),
        }
        Ok(())
    }
}

/// Attached accelerator group; dropping it detaches the window target and its change handler.
struct WindowAcceleratorBinding {
    group: AcceleratorGroup,
    target: AcceleratorTarget,
    handler: HandlerId,
}

impl Drop for WindowAcceleratorBinding {
    fn drop(&mut self) {
        self.group.disconnect_changed(self.handler);
        self.group.detach_target(&self.target);
    }
}

#[derive(Debug)]
pub enum WindowTransientError {
    Window(WindowError),
    Group(crate::window_group::WindowGroupError),
}

impl From<WindowError> for WindowTransientError {
    fn from(error: WindowError) -> Self {
        Self::Window(error)
    }
}

impl From<WidgetError> for WindowTransientError {
    fn from(error: WidgetError) -> Self {
        Self::Window(WindowError::Widget(error))
    }
}

impl From<crate::window_group::WindowGroupError> for WindowTransientError {
    fn from(error: crate::window_group::WindowGroupError) -> Self {
        Self::Group(error)
    }
}

impl fmt::Display for WindowTransientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "window transient: {self:?}")
    }
}

impl std::error::Error for WindowTransientError {}

const WINDOW_TRANSIENT_NATIVE_EVENTS: &[crate::widget::WidgetNativeLifecycleKind] = &[
    crate::widget::WidgetNativeLifecycleKind::Realize,
    crate::widget::WidgetNativeLifecycleKind::Unrealize,
];

/// Weak transient parent link; dropping it disconnects the parent's destroy and native
/// lifecycle handlers. An inherited explicit group is a real group admission.
struct TransientParent {
    parent: WeakWindow,
    widget: WeakWidgetState,
    handler: Option<HandlerId>,
    screen_handler: Option<HandlerId>,
    native_handlers: Vec<(crate::widget::WidgetNativeLifecycleKind, HandlerId)>,
    inherited_group: Option<WindowGroup>,
}

impl Drop for TransientParent {
    fn drop(&mut self) {
        if let Some(widget) = self.widget.upgrade() {
            if let Some(handler) = self.handler {
                widget.disconnect_changed(handler);
            }
            if let Some(handler) = self.screen_handler {
                widget.disconnect_notify(handler);
            }
            for (kind, handler) in &self.native_handlers {
                widget.disconnect_native_lifecycle(*kind, *handler);
            }
        }
    }
}

struct WindowAttachment {
    widget: WeakWidgetState,
    handler: HandlerId,
    registration: OwnerId,
}

impl Drop for WindowAttachment {
    fn drop(&mut self) {
        if let Some(widget) = self.widget.upgrade() {
            widget.disconnect_changed(self.handler);
            widget.unregister_attached_window(self.registration);
        }
    }
}

#[derive(Debug)]
pub enum WindowAttachmentError {
    Window(WindowError),
    Style(crate::widget::WidgetStyleError),
}

impl From<WindowError> for WindowAttachmentError {
    fn from(error: WindowError) -> Self {
        Self::Window(error)
    }
}

impl From<crate::widget::WidgetStyleError> for WindowAttachmentError {
    fn from(error: crate::widget::WidgetStyleError) -> Self {
        Self::Style(error)
    }
}

impl fmt::Display for WindowAttachmentError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "window attachment: {self:?}")
    }
}

impl std::error::Error for WindowAttachmentError {}

#[derive(Debug)]
pub enum WindowCloseError {
    Window(WindowError),
    Event(crate::gdk_event::GdkEventError),
    Device(crate::gdk_device::GdkDeviceError),
    Native(crate::gdk_window::GdkWindowError),
    Runtime(crate::context::EventRuntimeError),
    MissingNativeAdapter,
    Stale,
}

impl fmt::Display for WindowCloseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "window close: {self:?}")
    }
}

impl std::error::Error for WindowCloseError {}

#[derive(Clone, Copy)]
struct WindowKeyEntry {
    key: AcceleratorKey,
    mnemonic: bool,
}

/// Key mutations coalesce into one idle on the bound MainLoop, else the window runtime's default
/// loop; without either the request stays pending and nothing is delivered synchronously.
#[derive(Default)]
struct WindowKeysQueue {
    main_loop: RefCell<Option<crate::context::MainLoop>>,
    pending: Cell<bool>,
    // The scheduled idle and the loop holding it.
    source: RefCell<Option<(crate::context::MainLoop, crate::context::MainSourceId)>>,
}

impl WindowKeysQueue {
    fn remove_source(&self) {
        let scheduled = self.source.take();
        if let Some((main_loop, source)) = scheduled {
            main_loop.source_remove(source);
        }
    }

    fn cancel(&self) {
        self.pending.set(false);
        self.remove_source();
    }
}

impl Drop for WindowKeysQueue {
    fn drop(&mut self) {
        self.remove_source();
    }
}

#[derive(Debug)]
pub enum WindowFocusStateError {
    Window(WindowError),
    Display(Box<crate::widget::WidgetNativeError>),
    Native(crate::gdk_window::GdkWindowError),
    Event(crate::gdk_event::GdkEventError),
    MissingNativeDisplay,
}

impl fmt::Display for WindowFocusStateError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(output, "Window focus state: {self:?}")
    }
}

impl std::error::Error for WindowFocusStateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Window(error) => Some(error),
            Self::Display(error) => Some(error.as_ref()),
            Self::Native(error) => Some(error),
            Self::Event(error) => Some(error),
            _ => None,
        }
    }
}

/// Event-maintained toplevel focus flags; focused is their conjunction as last propagated.
#[derive(Default)]
struct WindowFocusState {
    active: Cell<bool>,
    toplevel: Cell<bool>,
    focused: Cell<bool>,
    wm_focused: Cell<Option<bool>>,
    ever_observed: Cell<bool>,
}

#[derive(Clone)]
pub(crate) struct ActiveWidgetMenu {
    pub(crate) menu: crate::menu::WeakMenu,
    pub(crate) anchor: WeakWidgetState,
    pub(crate) widget_anchor: crate::gdk_window::GdkGravity,
    pub(crate) menu_anchor: crate::gdk_window::GdkGravity,
}

struct WindowMnemonicQuery {
    identity: OwnerId,
    context: crate::context::WeakMainContext,
    task: crate::context::TaskId,
}

impl WindowMnemonicQuery {
    fn cancel(self) {
        if let Some(context) = self.context.upgrade() {
            context.cancel(self.task);
        }
    }
}

/// Mnemonic visibility work: a seat modifier query started on focus-in and the delayed
/// visibility timer. Explicit records whether visibility was set since the last map.
#[derive(Default)]
struct WindowMnemonicState {
    explicit: Cell<bool>,
    focused: Cell<bool>,
    observed: Cell<bool>,
    query: RefCell<Option<WindowMnemonicQuery>>,
    timer: RefCell<Option<crate::context::RuntimeTimer>>,
}

impl Drop for WindowMnemonicState {
    fn drop(&mut self) {
        if let Some(query) = self.query.get_mut().take() {
            query.cancel();
        }
    }
}

/// True when any seat pointer reports the mnemonic modifier held over the native window.
/// Failed reads count as not held.
async fn mnemonic_modifier_held(
    native: &crate::gdk_window::GdkWindow,
    modifier: u32,
    mask: u32,
) -> bool {
    let Some(display) = native.native_display().native_desktop() else {
        return false;
    };
    for seat in display.list_seats() {
        let Some(pointer) = seat.get_pointer() else {
            return false;
        };
        match pointer.query_window_pointer(native).await {
            Ok(queried) if queried.modifiers & mask == modifier => return true,
            Ok(_) => {}
            Err(_) => return false,
        }
    }
    false
}

impl Window {
    pub fn connect_keys_changed(&self, callback: impl Fn(&Window) + 'static) -> HandlerId {
        self.inner.keys_changed.connect(callback)
    }

    pub fn connect_keys_changed_after(&self, callback: impl Fn(&Window) + 'static) -> HandlerId {
        self.inner.keys_changed_after.connect(callback)
    }

    pub fn disconnect_keys_changed(&self, handler: HandlerId) -> bool {
        self.inner.keys_changed.disconnect(handler)
            || self.inner.keys_changed_after.disconnect(handler)
    }

    /// Rebuilds the cached table: mnemonics first, then accelerator group keys in group order.
    fn rebuild_key_table(&self) -> Result<Rc<Vec<WindowKeyEntry>>, WindowError> {
        self.inner.key_table.borrow_mut().take();
        let modifiers = self.mnemonic_modifier();
        let mut entries: Vec<WindowKeyEntry> = self
            .widget()
            .mnemonic_key_snapshot()?
            .into_iter()
            .map(|keyval| WindowKeyEntry {
                key: AcceleratorKey { keyval, modifiers },
                mnemonic: true,
            })
            .collect();
        let groups: Vec<AcceleratorGroup> = self
            .inner
            .accelerator_groups
            .borrow()
            .iter()
            .map(|binding| binding.group.clone())
            .collect();
        for group in groups {
            entries.extend(group.key_snapshot().into_iter().map(|key| WindowKeyEntry {
                key,
                mnemonic: false,
            }));
        }
        let table = Rc::new(entries);
        *self.inner.key_table.borrow_mut() = Some(table.clone());
        Ok(table)
    }

    fn key_table(&self) -> Result<Rc<Vec<WindowKeyEntry>>, WindowError> {
        let cached = self.inner.key_table.borrow().clone();
        match cached {
            Some(table) => Ok(table),
            None => self.rebuild_key_table(),
        }
    }

    /// GTK picks the first enabled mnemonic, otherwise the first enabled accelerator.
    fn first_enabled_entry(
        &self,
        entries: impl IntoIterator<Item = WindowKeyEntry>,
    ) -> Option<WindowKeyEntry> {
        let mnemonics = self.widget().setting_boolean("gtk-enable-mnemonics", true);
        let accelerators = self.widget().setting_boolean("gtk-enable-accels", true);
        let mut found = None;
        for entry in entries {
            if entry.mnemonic {
                if mnemonics {
                    return Some(entry);
                }
            } else if accelerators && found.is_none() {
                found = Some(entry);
            }
        }
        found
    }

    /// Physical lookup through the keymap: exact matches shadow fuzzy ones, fuzzy matches sort
    /// by symbol, and fewer modifiers win. Display mismatches reject the lookup.
    pub fn activate_key_with_keymap(
        &self,
        event: &crate::gdk_event::GdkEvent,
        keymap: &crate::gdk_keymap::GdkKeymap,
    ) -> Result<bool, WindowError> {
        if event.get_event_type() != crate::gdk_event::GdkEventType::KeyPress {
            return Ok(false);
        }
        let crate::gdk_event::GdkEventPayload::Key {
            hardware_keycode,
            state,
            group,
            ..
        } = event.payload()
        else {
            return Ok(false);
        };
        let display = keymap.get_display();
        if event
            .get_screen()
            .is_some_and(|screen| *screen.display() != display)
            || event
                .get_device()
                .is_some_and(|device| device.get_display() != display)
        {
            return Err(WindowError::KeyLookupFailed);
        }
        match self.widget().get_display() {
            Ok(current) if current == display => {}
            Err(crate::widget::WidgetNativeError::MissingWindow) => {}
            _ => return Err(WindowError::KeyLookupFailed),
        }
        let lookup = crate::accelerator::AcceleratorPhysicalLookup::new(
            keymap,
            u32::from(*hardware_keycode),
            *state,
            *group,
            self.inner.accelerator_policy.get_default_mod_mask(),
        )
        .map_err(|_| WindowError::KeyLookupFailed)?;
        let Some(lookup) = lookup else {
            return Ok(self.activate_menubar(event));
        };
        let entries = self.key_table()?;
        let matches = physical_key_matches(&lookup, &entries);
        self.activate_key_or_menubar(matches, event)
    }

    /// Rebuilds the key table, then emits keys-changed and its after phase; emission still
    /// happens when the rebuild fails.
    pub fn keys_changed(&self) -> Result<(), WindowError> {
        self.live()?;
        let rebuilt = self.rebuild_key_table();
        self.inner.keys_changed.emit(self);
        if !self.widget().is_destroyed() {
            self.inner.keys_changed_after.emit(self);
        }
        rebuilt.map(drop)
    }

    /// Rebinding cancels the old idle source and reschedules a pending request.
    pub fn set_keys_main_loop(
        &self,
        main_loop: Option<crate::context::MainLoop>,
    ) -> Result<(), WindowError> {
        let queue = &self.inner.keys_queue;
        let retired = queue.main_loop.replace(main_loop);
        drop(retired);
        queue.remove_source();
        if queue.pending.get() {
            self.schedule_keys_changed()?;
        }
        Ok(())
    }

    pub fn keys_changed_pending(&self) -> bool {
        self.inner.keys_queue.pending.get()
    }

    pub(crate) fn invalidate_mnemonic_registry(&self) -> Result<(), WindowError> {
        self.queue_keys_changed()
    }

    pub(crate) fn invalidate_application_accels(&self) -> Result<(), WindowError> {
        self.queue_keys_changed()
    }

    fn queue_keys_changed(&self) -> Result<(), WindowError> {
        self.inner.keys_queue.pending.set(true);
        self.schedule_keys_changed()
    }

    fn schedule_keys_changed(&self) -> Result<(), WindowError> {
        let queue = &self.inner.keys_queue;
        if queue.source.borrow().is_some() {
            return Ok(());
        }
        let explicit = queue.main_loop.borrow().clone();
        // GTK queues keys-changed on the default main context before any realize, so an
        // unrealized window uses its environment's event runtime.
        let Some(main_loop) = explicit.or_else(|| {
            self.decoration_runtime()
                .or_else(|| {
                    self.environment()
                        .native_services()
                        .map(|services| services.events)
                })
                .and_then(|runtime| runtime.context().default_main_loop())
        }) else {
            return Ok(());
        };
        let weak = self.downgrade();
        let source = main_loop
            .idle_add(move || {
                if let Some(window) = weak.upgrade() {
                    let queue = &window.inner.keys_queue;
                    let retired = queue.source.take();
                    drop(retired);
                    if queue.pending.replace(false) && !window.widget().is_destroyed() {
                        let _ = window.keys_changed();
                    }
                }
                false
            })
            .map_err(|_| WindowError::KeySchedulingFailed)?;
        queue.source.replace(Some((main_loop, source)));
        Ok(())
    }

    pub fn get_window_type(&self) -> WindowType {
        self.inner.window_type
    }

    pub fn get_position_policy(&self) -> WindowPosition {
        self.inner.position.get()
    }

    /// Entering or leaving CenterAlways requests placement reconciliation through a resize.
    pub fn set_position(&self, position: WindowPosition) -> Result<(), WindowError> {
        self.live()?;
        let previous = self.inner.position.replace(position);
        if previous == WindowPosition::CenterAlways || position == WindowPosition::CenterAlways {
            self.inner.position_pending.set(true);
            self.widget().queue_resize_no_redraw()?;
        }
        if previous != position {
            self.notify_property("window-position");
        }
        let native = self.inner.native_bridge.borrow().upgrade();
        if let Some(native) = native {
            WindowNative(native).queue_placement();
        }
        Ok(())
    }

    pub fn get_wmclass(&self) -> WindowWmClass {
        self.inner.wm_class.borrow().clone()
    }

    /// Components are X11 class strings and must not contain NUL.
    pub fn set_wmclass(&self, name: Option<&str>, class: Option<&str>) -> Result<(), WindowError> {
        if [name, class]
            .into_iter()
            .flatten()
            .any(|value| value.contains('\0'))
        {
            return Err(WindowError::InvalidWmClass);
        }
        *self.inner.wm_class.borrow_mut() = WindowWmClass {
            name: name.map(Arc::from),
            class: class.map(Arc::from),
        };
        self.inner.wm_class_explicit.set(true);
        Ok(())
    }

    pub fn is_maximized(&self) -> bool {
        self.inner.maximized.get()
    }

    /// Records native maximized state and notifies is-maximized when it changed.
    fn observe_maximized(&self, maximized: bool) {
        if self.inner.maximized.replace(maximized) != maximized {
            self.notify_property("is-maximized");
        }
    }

    /// Queues a delete request on the runtime context; realized windows only.
    pub fn close(
        &self,
        runtime: &crate::context::EventRuntime,
    ) -> Result<Option<crate::context::TaskId>, WindowCloseError> {
        if !self.widget().get_realized() {
            return Ok(None);
        }
        let weak = self.downgrade();
        let weak_runtime = runtime.downgrade();
        let task = runtime.context().spawn_local(async move {
            let window = weak
                .upgrade()
                .filter(|window| !window.widget().is_destroyed());
            if let Some(window) = window {
                let _ = window.dispatch_close(&weak_runtime).await;
            }
        });
        Ok(Some(task))
    }

    pub(crate) fn close_attached(
        &self,
    ) -> Result<Option<crate::context::TaskId>, WindowCloseError> {
        if !self.widget().get_realized() {
            return Ok(None);
        }
        let runtime = self
            .decoration_runtime()
            .ok_or(WindowCloseError::MissingNativeAdapter)?;
        self.close(&runtime)
    }

    /// Delivers a synthesized delete event; when unhandled the window and its native resource
    /// are destroyed. A grab held by another window blocks the request.
    async fn dispatch_close(
        &self,
        runtime: &crate::context::WeakEventRuntime,
    ) -> Result<(), WindowCloseError> {
        let native = self.widget().get_window();
        let Some(native) = native.filter(|native| !native.is_destroyed()) else {
            return Ok(());
        };
        if !self.widget().get_realized() {
            return Ok(());
        }
        if let Some(grab) = self.get_group().get_current_grab() {
            let owner = grab
                .widget_state()
                .containing_window()
                .map_err(|error| WindowCloseError::Window(error.into()))?;
            if owner.is_none_or(|owner| owner.owner_id() != self.owner_id()) {
                return Ok(());
            }
        }
        let adapter = self
            .inner
            .native_bridge
            .borrow()
            .upgrade()
            .ok_or(WindowCloseError::MissingNativeAdapter)?;
        let identity = crate::gdk_device::GdkDeviceWindow::new(
            &native.get_display(),
            u64::from(native.native_window().id()),
        )
        .map_err(WindowCloseError::Device)?;
        let window = crate::gdk_event::GdkEventWindow::new(
            identity,
            adapter.screen.identity(),
            None,
            None,
            0,
        )
        .map_err(WindowCloseError::Event)?;
        let mut event = crate::gdk_event::GdkEvent::new(crate::gdk_event::GdkEventType::Delete);
        event
            .set_window(Some(window))
            .map_err(WindowCloseError::Event)?;
        event.set_send_event(true);
        let runtime = runtime.upgrade().ok_or(WindowCloseError::Stale)?;
        let handled = runtime
            .propagate_event(&self.widget(), &event)
            .map_err(WindowCloseError::Runtime)?;
        if !handled && !self.widget().is_destroyed() {
            self.widget().destroy();
        }
        if self.widget().is_destroyed() {
            native.destroy().await.map_err(WindowCloseError::Native)?;
        }
        Ok(())
    }

    pub fn get_attached_to(&self) -> Option<WidgetState> {
        self.inner
            .attachment
            .borrow()
            .as_ref()
            .and_then(|binding| binding.widget.upgrade())
            .filter(|widget| !widget.is_destroyed())
    }

    /// Attaches the window's style to a widget and follows its destruction. Attachments that
    /// would reach this window through parents or other attachments are rejected.
    pub fn set_attached_to(
        &self,
        widget: Option<&WidgetState>,
    ) -> Result<(), WindowAttachmentError> {
        self.live()?;
        let current = self
            .inner
            .attachment
            .borrow()
            .as_ref()
            .map(|binding| binding.widget.upgrade());
        match (&current, widget) {
            (None, None) => return Ok(()),
            (Some(Some(current)), Some(widget)) if current.shares_state_with(widget) => {
                return Ok(());
            }
            _ => {}
        }
        let mut ancestor = widget.cloned();
        while let Some(candidate) = ancestor {
            if candidate.shares_state_with(&self.widget()) {
                return Err(WindowError::InvalidAttachment.into());
            }
            ancestor = match candidate.container_parent() {
                Some(parent) => Some(parent),
                None => candidate
                    .containing_window()
                    .map_err(WindowError::from)?
                    .filter(|owner| owner.widget().shares_state_with(&candidate))
                    .and_then(|owner| owner.get_attached_to()),
            };
        }
        let binding = match widget {
            Some(widget) => {
                let registration = widget
                    .register_attached_window(self)
                    .map_err(WindowError::from)?;
                let weak = self.downgrade();
                let handler = widget
                    .connect_changed(move |change| {
                        if matches!(change, WidgetChange::Destroyed) {
                            if let Some(window) = weak.upgrade() {
                                let _ = window.set_attached_to(None);
                            }
                        }
                    })
                    .map_err(|error| {
                        widget.unregister_attached_window(registration);
                        WindowError::from(error)
                    })?;
                Some(WindowAttachment {
                    widget: widget.downgrade(),
                    handler,
                    registration,
                })
            }
            None => None,
        };
        let retired = self.inner.attachment.replace(binding);
        drop(retired);
        let context = self.widget().get_style_context()?;
        let parent = widget.map(WidgetState::get_style_context).transpose()?;
        context
            .set_parent(parent.as_ref())
            .map_err(crate::widget::WidgetStyleError::from)?;
        self.widget().queue_draw().map_err(WindowError::from)?;
        self.notify_property("attached-to");
        Ok(())
    }

    /// Called when the attached widget retires its registration; falls back to dropping the
    /// link and the owned style parent when the ordinary detach fails.
    pub(crate) fn retire_attached_source(&self, registration: OwnerId) {
        let current = self
            .inner
            .attachment
            .borrow()
            .as_ref()
            .is_some_and(|binding| binding.registration == registration);
        if current && self.set_attached_to(None).is_err() {
            let retired = self.inner.attachment.take();
            drop(retired);
            if !self.widget().is_destroyed() {
                let _ = self.widget().clear_owned_style_parent();
            }
        }
    }

    pub fn get_focus_visible(&self) -> bool {
        self.inner.focus_visible.get()
    }

    pub fn set_focus_visible(&self, visible: bool) -> Result<(), WindowError> {
        self.live()?;
        if self.inner.focus_visible.replace(visible) != visible {
            self.notify_property("focus-visible");
            if !self.widget().is_destroyed() {
                self.widget().queue_draw()?;
            }
        }
        Ok(())
    }

    pub fn is_active(&self) -> bool {
        self.inner.focus_state.active.get()
    }

    pub fn has_toplevel_focus(&self) -> bool {
        self.inner.focus_state.toplevel.get()
    }

    /// Sets a per-window hardware acceleration preference (`Some(Auto | Vulkan | OpenGl | Cpu)`),
    /// or clears it (`None`) so this window follows the global [`crate::gpu::set_gpu_preference`].
    /// Takes effect immediately on the next frame, cleanly releasing any previous GPU surface.
    pub fn set_gpu_preference(&self, preference: Option<crate::gpu::GpuPreference>) {
        self.inner.gpu_preference.set(preference);
        if let Some(native) = self.widget().get_window() {
            native.set_gpu_preference(preference);
        }
        let _ = self.widget().queue_draw();
    }

    /// Returns this window's effective hardware acceleration preference
    /// (per-window override if set, otherwise the global [`crate::gpu::gpu_preference`]).
    pub fn gpu_preference(&self) -> crate::gpu::GpuPreference {
        self.inner
            .gpu_preference
            .get()
            .unwrap_or_else(crate::gpu::gpu_preference)
    }

    /// Returns this window's explicit per-window hardware acceleration override, if any.
    pub fn gpu_preference_override(&self) -> Option<crate::gpu::GpuPreference> {
        self.inner.gpu_preference.get()
    }

    /// Returns the currently active rendering backend for this window (`Vulkan`, `OpenGl`, or `Cpu`).
    pub fn active_gpu_backend(&self) -> crate::gpu::GpuBackendKind {
        self.widget()
            .get_window()
            .and_then(|native| native.active_gpu_backend())
            .unwrap_or(crate::gpu::GpuBackendKind::Cpu)
    }

    /// Returns full hardware device info if this window is currently GPU-accelerated.
    pub fn gpu_device_info(&self) -> Option<crate::gpu::GpuDeviceInfo> {
        self.widget()
            .get_window()
            .and_then(|native| native.gpu_device_info())
    }

    pub(crate) fn set_active_widget_menu(&self, active: Option<ActiveWidgetMenu>) {
        self.inner.active_widget_menu.replace(active);
    }

    pub(crate) fn active_widget_menu(&self) -> Option<ActiveWidgetMenu> {
        self.inner.active_widget_menu.borrow().clone()
    }

    pub(crate) fn clear_active_widget_menu_for(&self, menu: &crate::menu::Menu) {
        let mut slot = self.inner.active_widget_menu.borrow_mut();
        if slot
            .as_ref()
            .and_then(|active| active.menu.upgrade())
            .is_some_and(|current| current.widget().shares_state_with(&menu.widget()))
        {
            *slot = None;
        }
    }

    pub(crate) fn popdown_active_widget_menu(&self) {
        let active = self.inner.active_widget_menu.borrow_mut().take();
        if let Some(menu) = active.and_then(|active| active.menu.upgrade()) {
            let _ = menu.shell().deactivate();
            let _ = menu.popdown();
        }
    }

    /// True while this window (or a popup's transient parent) is focused for interactive input.
    /// Headless or unmapped test windows with no observed focus events remain interactive.
    pub(crate) fn is_focused_for_input(&self) -> bool {
        if self.inner.window_type == WindowType::Popup {
            return self
                .transient_for()
                .is_none_or(|parent| parent.is_focused_for_input());
        }
        if self
            .widget()
            .get_state_flags()
            .contains(crate::widget::WidgetStateFlags::BACKDROP)
        {
            return false;
        }
        let state = &self.inner.focus_state;
        if let Some(wm) = state.wm_focused.get() {
            return wm || self.is_active();
        }
        if state.ever_observed.get() {
            let native_focused = self
                .widget()
                .get_window()
                .is_some_and(|native| native.has_toplevel_focus_window());
            return self.is_active() || native_focused;
        }
        if let Some(native) = self.widget().get_window() {
            let (mapped, focused) = native.mapped_focus_state();
            if mapped {
                return self.is_active() || focused;
            }
        }
        true
    }

    fn observe_wm_focus_state(&self, focused: bool) {
        let state = &self.inner.focus_state;
        state.ever_observed.set(true);
        state.wm_focused.set(Some(focused));
        // FocusIn/Out and _NET_WM_STATE arrive independently. A delayed
        // property notification must not briefly restyle the entire tree.
        let active = focused || state.active.get();
        self.sync_backdrop_state(!active);
        if !active {
            self.popdown_active_widget_menu();
        }
    }

    #[cfg(test)]
    pub(crate) fn observe_wm_focus_state_for_test(&self, focused: bool) {
        self.observe_wm_focus_state(focused);
    }

    fn sync_backdrop_state(&self, backdrop: bool) {
        let widget = self.widget();
        if widget.is_destroyed() {
            return;
        }
        let has_backdrop = widget
            .get_state_flags()
            .contains(crate::widget::WidgetStateFlags::BACKDROP);
        if backdrop != has_backdrop {
            let _ = if backdrop {
                widget.set_state_flags(crate::widget::WidgetStateFlags::BACKDROP, false)
            } else {
                widget.unset_state_flags(crate::widget::WidgetStateFlags::BACKDROP)
            };
        }
    }

    /// Updates has-toplevel-focus then is-active, propagating combined focus to the selected
    /// widget before each notification. Focus-in starts the mnemonic query; focus-out hides them.
    fn observe_focus_state(&self, focused: bool) {
        let state = &self.inner.focus_state;
        state.ever_observed.set(true);
        for (flag, name) in [
            (&state.toplevel, "has-toplevel-focus"),
            (&state.active, "is-active"),
        ] {
            if flag.replace(focused) == focused {
                continue;
            }
            let combined = state.toplevel.get() && state.active.get();
            if state.focused.replace(combined) != combined {
                let _ = self.propagate_focus_state(combined);
            }
            self.notify_property(name);
        }
        if focused {
            self.sync_backdrop_state(false);
            self.queue_mnemonic_focus();
        } else {
            self.inner.mnemonics.focused.set(false);
            let _ = self.set_mnemonics_visible(false);
            // A grab by our own popup sends FocusOut(NotifyGrab) while has_focus_window remains
            // true; only real deactivation puts the window into backdrop and closes popups.
            let still_focus_window = self
                .widget()
                .get_window()
                .is_some_and(|native| native.has_toplevel_focus_window());
            if !still_focus_window {
                self.sync_backdrop_state(true);
                self.popdown_active_widget_menu();
            }
        }
    }

    fn propagate_focus_state(&self, focused: bool) -> Result<(), WindowFocusStateError> {
        let Some(target) = self.selected_focus() else {
            return Ok(());
        };
        let widget = target.widget_state();
        if widget.shares_state_with(&self.widget()) || widget.has_focus() == focused {
            return Ok(());
        }
        self.deliver_focus_change(&widget, focused)
    }

    /// Sends a focus-change event per keyboard device in master, slave, floating order. Slave
    /// and floating keyboards need enabled device events on the widget's native window.
    fn deliver_focus_change(
        &self,
        widget: &WidgetState,
        focused: bool,
    ) -> Result<(), WindowFocusStateError> {
        use crate::gdk_device::{GdkDeviceType, GdkInputSource};
        if focused && widget.is_destroyed() {
            return Ok(());
        }
        let identity = if self.widget().is_destroyed() {
            self.widget()
                .retained_native_display()
                .ok_or(WindowFocusStateError::MissingNativeDisplay)?
        } else {
            self.widget()
                .get_display()
                .map_err(|error| WindowFocusStateError::Display(Box::new(error)))?
        };
        let display = identity
            .native_display()
            .ok_or(WindowFocusStateError::MissingNativeDisplay)?;
        let manager = display.get_device_manager();
        let native = widget.get_window();
        for kind in [
            GdkDeviceType::Master,
            GdkDeviceType::Slave,
            GdkDeviceType::Floating,
        ] {
            for device in &manager.list_devices(kind) {
                if device.get_source() != GdkInputSource::Keyboard {
                    continue;
                }
                let event = match &native {
                    Some(native) => {
                        if device.get_device_type() != GdkDeviceType::Master
                            && native
                                .get_device_events(device)
                                .map_err(WindowFocusStateError::Native)?
                                .bits()
                                == 0
                        {
                            continue;
                        }
                        crate::gdk_event::GdkEvent::native_focus(
                            native,
                            Some(device.clone()),
                            focused,
                        )
                        .map_err(WindowFocusStateError::Native)?
                    }
                    None => {
                        let mut event = crate::gdk_event::GdkEvent::new(
                            crate::gdk_event::GdkEventType::FocusChange,
                        );
                        event
                            .set_payload(crate::gdk_event::GdkEventPayload::Focus { in_: focused })
                            .map_err(WindowFocusStateError::Event)?;
                        event
                            .set_device(Some(device.clone()))
                            .map_err(WindowFocusStateError::Event)?;
                        event
                    }
                };
                widget.send_window_focus_change(&event);
            }
        }
        Ok(())
    }

    pub fn get_mnemonics_visible(&self) -> bool {
        self.inner.mnemonics_visible.get()
    }

    /// GTK cancels pending mnemonic work after notification, even for a repeated value, and
    /// marks visibility as explicitly set.
    pub fn set_mnemonics_visible(&self, visible: bool) -> Result<(), WindowError> {
        self.live()?;
        let changed = self.inner.mnemonics_visible.replace(visible) != visible;
        if changed {
            self.notify_property("mnemonics-visible");
        }
        self.retire_mnemonic_work();
        self.inner.mnemonics.explicit.set(true);
        if changed && !self.widget().is_destroyed() {
            self.widget().queue_draw()?;
        }
        Ok(())
    }

    fn retire_mnemonic_work(&self) {
        let query = self.inner.mnemonics.query.take();
        if let Some(query) = query {
            query.cancel();
        }
        let timer = self.inner.mnemonics.timer.take();
        drop(timer);
    }

    fn retire_on_destroy(&self) {
        self.release_automatic_native(true);
        if self.inner.has_user_ref_count.replace(false) {
            self.environment().hold_toolkit_reference(self, false);
        }
        self.inner.mnemonics.focused.set(false);
        self.retire_mnemonic_work();
        let attachment = self.inner.attachment.take();
        drop(attachment);
        // As GTK's dispose, a destroyed window detaches its accel groups.
        let groups = std::mem::take(&mut *self.inner.accelerator_groups.borrow_mut());
        drop(groups);
    }

    /// Focus-in starts an asynchronous seat query; a held mnemonic modifier schedules the
    /// delayed visibility timer. Focus-out, destruction or a visibility write cancels the work.
    fn queue_mnemonic_focus(&self) {
        let state = &self.inner.mnemonics;
        state.focused.set(true);
        let previous = state.query.take();
        if let Some(previous) = previous {
            previous.cancel();
        }
        let modifier = self.mnemonic_modifier();
        if modifier == 0 {
            return;
        }
        let runtime = self
            .widget()
            .current_event_runtime()
            .ok()
            .flatten()
            .or_else(|| self.decoration_runtime());
        let (Some(runtime), Some(native)) = (runtime, self.widget().get_window()) else {
            return;
        };
        let mask = self.inner.accelerator_policy.get_default_mod_mask();
        let identity = OwnerId::new();
        let context = runtime.context();
        let weak = self.downgrade();
        let weak_runtime = runtime.downgrade();
        let task = context.spawn_local(async move {
            let held = mnemonic_modifier_held(&native, modifier, mask).await;
            let Some(owner) = weak.upgrade() else {
                return;
            };
            {
                // Completion clears its own slot without cancelling the task being polled.
                let mut slot = owner.inner.mnemonics.query.borrow_mut();
                if slot
                    .as_ref()
                    .is_some_and(|query| query.identity == identity)
                {
                    *slot = None;
                }
            }
            if let (true, Some(runtime)) = (held, weak_runtime.upgrade()) {
                owner.schedule_mnemonic_visibility(&runtime);
            }
        });
        *state.query.borrow_mut() = Some(WindowMnemonicQuery {
            identity,
            context: context.downgrade(),
            task,
        });
    }

    /// Starts the mnemonic display delay unless one is already running.
    pub(crate) fn schedule_mnemonic_visibility(&self, runtime: &crate::context::EventRuntime) {
        if self.inner.mnemonics.timer.borrow().is_some() {
            return;
        }
        let Some(timing) = runtime.timing_service().and_then(|timing| timing.upgrade()) else {
            return;
        };
        let weak = self.downgrade();
        let timer = timing.timeout(WINDOW_MNEMONIC_DELAY_MILLISECONDS, move || {
            let Some(owner) = weak.upgrade() else {
                return;
            };
            let fired = owner.inner.mnemonics.timer.take();
            if !owner.widget().is_destroyed() {
                let _ = owner.set_mnemonics_visible(true);
            }
            drop(fired);
        });
        if let Ok(timer) = timer {
            *self.inner.mnemonics.timer.borrow_mut() = Some(timer);
        }
    }

    /// Installed once when a Label first joins this window; label visibility follows the
    /// canonical mnemonics-visible notification.
    pub(crate) fn ensure_mnemonic_visibility_observer(&self) {
        if self.inner.mnemonics.observed.replace(true) {
            return;
        }
        let weak = self.downgrade();
        self.widget()
            .connect_notify(Some("mnemonics-visible"), move |_| {
                if let Some(owner) = weak.upgrade() {
                    let current = || !owner.widget().is_destroyed();
                    let _ = owner
                        .widget()
                        .apply_label_mnemonics_visible(owner.get_mnemonics_visible(), &current);
                }
            });
    }

    pub fn connect_policy_changed(
        &self,
        callback: impl Fn(&WindowPolicyChange) + 'static,
    ) -> HandlerId {
        self.inner.policy_changed.connect(callback)
    }

    pub fn disconnect_policy_changed(&self, handler: HandlerId) -> bool {
        self.inner.policy_changed.disconnect(handler)
    }

    pub fn accelerator_target(&self) -> AcceleratorTarget {
        self.inner.accelerator_target.clone()
    }

    /// Movement keys and this window's mnemonics are never accelerators.
    pub(crate) fn query_nonaccelerator(&self, key: AcceleratorKey) -> bool {
        if self.widget().is_destroyed() {
            return false;
        }
        const MOVEMENT_KEYS: &[&str] = &[
            "space",
            "KP_Space",
            "Return",
            "ISO_Enter",
            "KP_Enter",
            "Up",
            "KP_Up",
            "Down",
            "KP_Down",
            "Left",
            "KP_Left",
            "Right",
            "KP_Right",
            "Tab",
            "KP_Tab",
            "ISO_Left_Tab",
        ];
        if key.modifiers == 0
            && MOVEMENT_KEYS
                .iter()
                .any(|name| crate::keysym::keyval_from_name(name) == key.keyval)
        {
            return true;
        }
        key.modifiers == self.mnemonic_modifier() && self.widget().has_mnemonic_target(key.keyval)
    }

    pub fn accelerator_policy(&self) -> AcceleratorPolicy {
        self.inner.accelerator_policy.clone()
    }

    /// Newest groups are consulted first; adding an attached group again is a no-op.
    pub fn add_accel_group(&self, group: &AcceleratorGroup) -> Result<(), WindowError> {
        let attached = self
            .inner
            .accelerator_groups
            .borrow()
            .iter()
            .any(|binding| binding.group.same_group(group));
        if attached {
            return Ok(());
        }
        let _ = group.attach_target(&self.inner.accelerator_target);
        let weak = self.downgrade();
        let handler = group.connect_changed(move |_| {
            let window = weak
                .upgrade()
                .filter(|window| !window.widget().is_destroyed());
            if let Some(window) = window {
                let _ = window.queue_keys_changed();
            }
        });
        self.inner.accelerator_groups.borrow_mut().insert(
            0,
            WindowAcceleratorBinding {
                group: group.clone(),
                target: self.inner.accelerator_target.clone(),
                handler,
            },
        );
        self.queue_keys_changed()
    }

    pub fn remove_accel_group(&self, group: &AcceleratorGroup) -> Result<(), WindowError> {
        let retired = {
            let mut groups = self.inner.accelerator_groups.borrow_mut();
            groups
                .iter()
                .position(|binding| binding.group.same_group(group))
                .map(|position| groups.remove(position))
        };
        drop(retired);
        self.queue_keys_changed()
    }

    /// Logical key dispatch stops after the first handled group. Hardware keymap translation
    /// belongs to activate_key_with_keymap.
    pub fn activate_accelerator(&self, key: AcceleratorKey) -> Result<bool, WindowError> {
        self.widget().ensure_interactive()?;
        Ok(crate::accelerator::accel_groups_activate(
            &self.inner.accelerator_target,
            key,
            &self.inner.accelerator_policy,
        ))
    }

    /// Unmodified space/enter keys emit the activate-focus and activate-default actions.
    fn handle_key_binding(&self, keyval: u32, state: u32) -> Result<bool, WindowError> {
        let modifiers =
            self.inner.accelerator_policy.get_default_mod_mask() | WINDOW_ACTION_EXTRA_MODIFIERS;
        if state & modifiers == WINDOW_DEBUGGING_MODIFIERS {
            let toggle = match keyval {
                WINDOW_KEY_UPPER_I | WINDOW_KEY_LOWER_I => Some(false),
                WINDOW_KEY_UPPER_D | WINDOW_KEY_LOWER_D => Some(true),
                _ => None,
            };
            if let Some(toggle) = toggle {
                return Ok(self.emit_enable_debugging(toggle));
            }
        }
        if let Some(direction) = move_focus_binding(keyval, state & modifiers) {
            self.widget().move_focus(direction)?;
            return Ok(true);
        }
        if state & modifiers != 0 {
            return Ok(false);
        }
        let kind = if WINDOW_ACTIVATE_FOCUS_KEYS.contains(&keyval) {
            WindowActivationKind::Focus
        } else if WINDOW_ACTIVATE_DEFAULT_KEYS.contains(&keyval) {
            WindowActivationKind::Default
        } else {
            return Ok(false);
        };
        self.emit_activate_action(kind);
        Ok(true)
    }

    pub fn mnemonic_modifier(&self) -> u32 {
        self.inner.mnemonic_modifier.get()
    }

    pub fn set_mnemonic_modifier(&self, modifier: u32) -> Result<(), WindowError> {
        if modifier & !ACCEL_MODIFIER_MASK != 0 {
            return Err(WindowError::InvalidModifier);
        }
        self.inner.mnemonic_modifier.set(modifier);
        self.inner
            .policy_changed
            .emit(&WindowPolicyChange::MnemonicModifier(modifier));
        if !self.widget().is_destroyed() {
            self.queue_keys_changed()?;
        }
        Ok(())
    }

    pub fn destroy_with_parent(&self) -> bool {
        self.inner.destroy_with_parent.get()
    }

    /// Terminal destroy: a destroyed window keeps its last policy and notifies nothing.
    pub fn set_destroy_with_parent(&self, value: bool) {
        if self.widget().is_destroyed() {
            return;
        }
        if self.inner.destroy_with_parent.replace(value) != value {
            self.inner
                .policy_changed
                .emit(&WindowPolicyChange::DestroyWithParent(value));
        }
    }

    pub fn transient_for(&self) -> Option<Window> {
        self.inner
            .transient_parent
            .borrow()
            .as_ref()
            .and_then(|binding| binding.parent.upgrade())
            .filter(|parent| !parent.widget().is_destroyed())
    }

    /// Weak transient ownership follows parent destruction (destroying this window when
    /// destroy-with-parent is set) and joins the parent's explicit group.
    pub fn set_transient_for(&self, parent: Option<&Window>) -> Result<(), WindowTransientError> {
        if parent.is_some_and(|parent| parent.owner_id() == self.owner_id()) {
            return Err(WindowError::InvalidTransientParent.into());
        }
        let retired = self.inner.transient_parent.borrow_mut().take();
        if let Some(group) = retired
            .as_ref()
            .and_then(|binding| binding.inherited_group.clone())
        {
            if self
                .explicit_group()
                .is_some_and(|current| current.same_group(&group))
            {
                group.remove_window(self)?;
            }
        }
        drop(retired);
        if let Some(parent) = parent {
            let mut binding = TransientParent {
                parent: parent.downgrade(),
                widget: parent.widget().downgrade(),
                handler: None,
                screen_handler: None,
                native_handlers: Vec::new(),
                inherited_group: None,
            };
            let weak = self.downgrade();
            binding.handler = Some(parent.widget().connect_changed(move |change| {
                if !matches!(change, WidgetChange::Destroyed) {
                    return;
                }
                let Some(window) = weak.upgrade() else {
                    return;
                };
                let retired = window.inner.transient_parent.borrow_mut().take();
                if retired.is_none() {
                    return;
                }
                drop(retired);
                if window.destroy_with_parent() {
                    window.widget().destroy();
                } else {
                    window
                        .inner
                        .policy_changed
                        .emit(&WindowPolicyChange::TransientFor(None));
                }
            })?);
            for &kind in WINDOW_TRANSIENT_NATIVE_EVENTS {
                let weak = self.downgrade();
                let handler = parent
                    .widget()
                    .connect_native_lifecycle(kind, true, move |_| {
                        if let Some(window) = weak.upgrade() {
                            window.mark_owned_presentation_changed();
                        }
                    })?;
                binding.native_handlers.push((kind, handler));
            }
            // GTK follows the parent's screen now and on each later notify::screen.
            let weak = self.downgrade();
            let weak_parent = parent.downgrade();
            binding.screen_handler =
                Some(parent.widget().connect_notify(Some("screen"), move |_| {
                    let (Some(window), Some(parent)) = (weak.upgrade(), weak_parent.upgrade())
                    else {
                        return;
                    };
                    if let Some(screen) = parent.get_screen() {
                        if let Err(error) = window.request_screen(&screen) {
                            window.inner.native_failure.replace(Some(error.into()));
                        }
                    }
                }));
            if let Some(screen) = parent.get_screen() {
                if let Err(error) = self.request_screen(&screen) {
                    self.inner.native_failure.replace(Some(error.into()));
                }
            }
            if let Some(group) = parent.explicit_group() {
                group.add_window(self)?;
                binding.inherited_group = Some(group);
            }
            *self.inner.transient_parent.borrow_mut() = Some(binding);
        }
        self.inner
            .policy_changed
            .emit(&WindowPolicyChange::TransientFor(parent.cloned()));
        Ok(())
    }
}

/// Classifies key table entries against a physical lookup: any exact match discards fuzzy ones,
/// shadowed fuzzy sets yield nothing, fuzzy matches sort by symbol, then fewer modifiers first.
fn physical_key_matches(
    lookup: &crate::accelerator::AcceleratorPhysicalLookup<'_>,
    entries: &[WindowKeyEntry],
) -> Vec<WindowKeyEntry> {
    let mut matches = Vec::new();
    let mut exact = false;
    for entry in entries {
        match lookup.classify(entry.key) {
            Some(true) => {
                if !exact {
                    matches.clear();
                }
                exact = true;
            }
            Some(false) if !exact => {}
            _ => continue,
        }
        matches.push(*entry);
    }
    if !exact {
        if lookup.fuzzy_shadowed(matches.iter().map(|entry| entry.key)) {
            return Vec::new();
        }
        matches
            .sort_by_key(|entry| crate::accelerator::AcceleratorPhysicalLookup::symbol(entry.key));
    }
    matches.sort_by_key(|entry| entry.key.modifiers.count_ones());
    matches
}

/// Slot child: the caller's object record and its base widget state.
#[derive(Clone)]
pub struct WindowChildSnapshot {
    pub object: OwnedWidget,
    pub widget: WidgetState,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WindowDefaultButtonId(u64);

pub type WindowDefaultId = WindowDefaultButtonId;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WindowFocusId(u64);

/// One default authority: generic targets keep the caller's object record, the Button setter
/// keeps its class body. Both are held weakly by the window.
#[derive(Clone)]
pub enum WindowDefaultTarget {
    Widget(OwnedWidget),
    Button(Button),
}

impl WindowDefaultTarget {
    pub fn widget_state(&self) -> WidgetState {
        match self {
            Self::Widget(object) => object.widget_state(),
            Self::Button(button) => button.widget().clone(),
        }
    }

    pub fn as_button(&self) -> Option<Button> {
        match self {
            Self::Widget(object) => object.downcast_ref::<Button>().cloned(),
            Self::Button(button) => Some(button.clone()),
        }
    }

    fn downgrade(&self) -> WeakDefaultTarget {
        match self {
            Self::Widget(object) => WeakDefaultTarget::Widget(object.downgrade()),
            Self::Button(button) => WeakDefaultTarget::Button(button.downgrade()),
        }
    }
}

#[derive(Clone)]
enum WeakDefaultTarget {
    Widget(WeakOwnedWidget),
    Button(WeakButton),
}

/// Recovers the real current body of a weak selection, never a base-state replacement.
fn current_body(object: &WeakOwnedWidget) -> Option<OwnedWidget> {
    object.capture_current_body().ok().flatten()
}

/// Selected default widget. Descendant selections retire when the widget leaves the window.
#[derive(Clone)]
pub struct WindowDefaultBinding {
    id: WindowDefaultId,
    target: WeakDefaultTarget,
    descendant: bool,
}

impl WindowDefaultBinding {
    pub fn id(&self) -> WindowDefaultId {
        self.id
    }

    pub fn target(&self) -> Option<WindowDefaultTarget> {
        match &self.target {
            WeakDefaultTarget::Widget(object) => {
                current_body(object).map(WindowDefaultTarget::Widget)
            }
            WeakDefaultTarget::Button(button) => button.upgrade().map(WindowDefaultTarget::Button),
        }
    }

    pub fn widget_state(&self) -> Option<WidgetState> {
        match &self.target {
            WeakDefaultTarget::Widget(object) => object.base_state(),
            WeakDefaultTarget::Button(button) => {
                button.upgrade().map(|button| button.widget().clone())
            }
        }
    }
}

impl fmt::Debug for WindowDefaultBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WindowDefaultBinding")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl PartialEq for WindowDefaultBinding {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for WindowDefaultBinding {}

/// Button-only view of the default selection; non-Button classes have no view.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WindowDefaultButtonBinding {
    binding: WindowDefaultBinding,
}

impl WindowDefaultButtonBinding {
    pub fn id(&self) -> WindowDefaultButtonId {
        self.binding.id
    }

    pub fn target(&self) -> Option<Button> {
        self.binding.target()?.as_button()
    }
}

/// Selected focus descendant; acquires no native focus.
#[derive(Clone)]
pub struct WindowFocusBinding {
    id: WindowFocusId,
    target: WeakOwnedWidget,
}

impl WindowFocusBinding {
    pub fn id(&self) -> WindowFocusId {
        self.id
    }

    pub fn target(&self) -> Option<OwnedWidget> {
        current_body(&self.target)
    }

    pub fn widget_state(&self) -> Option<WidgetState> {
        self.target.base_state()
    }
}

impl fmt::Debug for WindowFocusBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WindowFocusBinding")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl PartialEq for WindowFocusBinding {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for WindowFocusBinding {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowActivationKind {
    Default,
    Focus,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DefaultGate {
    Open,
    Running,
    Panicked,
}

// Closes the reported-activation gate for one attempt; unwinding leaves it Panicked.
struct DefaultGateGuard<'a>(&'a Cell<DefaultGate>);

impl Drop for DefaultGateGuard<'_> {
    fn drop(&mut self) {
        let next = if std::thread::panicking() {
            DefaultGate::Panicked
        } else {
            DefaultGate::Open
        };
        self.0.set(next);
    }
}

/// Why a reported activation made no click attempt, or why its target was stale after one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowDefaultInterruption {
    /// Another reported activation of this window is still running.
    Recursive,
    /// A handler unwound through an earlier reported activation; the gate stays closed.
    Panicked,
    Destroyed,
    /// The target is no longer inside this window.
    Ancestry,
    /// The target is destroyed or not effectively sensitive.
    Ineligible,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowDefaultSelection {
    Default,
    Focus,
    Nothing,
}

/// Copy of a reported activation's history, taken once when it completes; it holds no widget,
/// so later changes never alter it. attempts counts exact click (activate) calls.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WindowDefaultSummary {
    pub kind: WindowActivationKind,
    pub selection: WindowDefaultSelection,
    pub attempts: u32,
    pub accepted: bool,
    pub interrupted: Option<WindowDefaultInterruption>,
    pub stale: Option<WindowDefaultInterruption>,
}

/// One reported activation: the accepted unit selected before the attempt and its summary.
#[derive(Clone)]
pub struct WindowDefaultActivation {
    pub target: Option<WidgetState>,
    pub summary: WindowDefaultSummary,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowTitleDirection {
    ToTitlebar,
    FromTitlebar,
}

/// One completed automatic title forwarding between the Window and its HeaderBar titlebar,
/// with its checked ordinal and whether the receiving side accepted the title.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WindowTitleForwarding {
    pub ordinal: u64,
    pub direction: WindowTitleDirection,
    pub title: Option<Arc<str>>,
    pub accepted: bool,
}

/// Why a titlebar control plan no longer matches its Window.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowTitlebarStaleness {
    /// The plan belongs to another Window, or its Window is gone or destroyed.
    Owner,
    Revision,
    /// The admitted HeaderBar is no longer this Window's titlebar.
    Titlebar,
    /// The chain of transient parents changed.
    Transient,
}

/// Window and HeaderBar control plan: the bar's desired controls stay readable while the
/// Window revision, admitted titlebar and transient ancestry captured with it are checked.
pub struct WindowTitlebarControlPlan {
    controls: crate::header_bar::HeaderBarDecorationPlan,
    window: WeakWindow,
    revision: u64,
    titlebar: WeakWidgetState,
    transients: Vec<OwnerId>,
}

impl WindowTitlebarControlPlan {
    pub fn controls(&self) -> &crate::header_bar::HeaderBarDecorationPlan {
        &self.controls
    }

    pub const fn revision(&self) -> u64 {
        self.revision
    }
}

/// Payload of the set-focus signal.
#[derive(Clone)]
pub struct WindowFocusRequest {
    pub window: Window,
    pub target: Option<OwnedWidget>,
}

/// Copy-on-write window composition; native resources and WM state are not inferred.
/// None and an empty title remain distinct; a hidden custom titlebar stays installed.
#[derive(Clone)]
pub struct WindowSnapshot {
    pub default_size: WindowDefaultSize,
    pub resizable: bool,
    pub deletable: bool,
    pub accept_focus: bool,
    pub decorated: bool,
    pub default_widget: Option<WindowDefaultBinding>,
    pub focus: Option<WindowFocusBinding>,
    pub title: Option<Arc<str>>,
    pub titlebar: Option<WindowChildSnapshot>,
    pub content: Option<WindowChildSnapshot>,
}

impl WindowSnapshot {
    pub fn child(&self, slot: WindowSlot) -> Option<&WindowChildSnapshot> {
        match slot {
            WindowSlot::Titlebar => self.titlebar.as_ref(),
            WindowSlot::Content => self.content.as_ref(),
        }
    }

    pub fn client_decorations_requested(&self) -> bool {
        self.titlebar.is_some()
    }

    fn set_child(&mut self, slot: WindowSlot, child: Option<WindowChildSnapshot>) {
        match slot {
            WindowSlot::Titlebar => self.titlebar = child,
            WindowSlot::Content => self.content = child,
        }
    }
}

/// One committed composition transition.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowChangeKind {
    Title,
    DefaultSize,
    Resizable,
    Deletable,
    AcceptFocus,
    Decorated,
    DefaultButton,
    Focus,
    Slot(WindowSlot),
    ChildState(WindowSlot),
    BaseState,
    Invalidated,
    Destroyed,
}

/// Composition before and after one transition, delivered outside owner borrows.
#[derive(Clone)]
pub struct WindowChange {
    pub kind: WindowChangeKind,
    pub before: Rc<WindowSnapshot>,
    pub after: Rc<WindowSnapshot>,
}

impl fmt::Debug for WindowChange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WindowChange")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

struct TitlebarHook {
    source: WeakHeaderBar,
    handler: HandlerId,
}

impl TitlebarHook {
    fn disconnect(self) {
        if let Some(header) = self.source.upgrade() {
            header.disconnect_changed(self.handler);
        }
    }
}

struct State {
    snapshot: Rc<WindowSnapshot>,
    handlers: [Option<HandlerId>; WINDOW_SLOT_COUNT],
    titlebar_hook: Option<TitlebarHook>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            snapshot: Rc::new(WindowSnapshot {
                default_size: WindowDefaultSize::default(),
                resizable: true,
                deletable: true,
                accept_focus: true,
                decorated: true,
                default_widget: None,
                focus: None,
                title: None,
                titlebar: None,
                content: None,
            }),
            handlers: [None; WINDOW_SLOT_COUNT],
            titlebar_hook: None,
        }
    }
}

impl State {
    /// Disconnects child observers and releases the slot parent claims of the current children.
    fn release(&mut self, owner: OwnerId) {
        if let Some(hook) = self.titlebar_hook.take() {
            hook.disconnect();
        }
        for slot in [WindowSlot::Titlebar, WindowSlot::Content] {
            if let Some(child) = self.snapshot.child(slot) {
                if let Some(handler) = self.handlers[slot.index()].take() {
                    child.widget.disconnect_changed(handler);
                }
                child.widget.release_container_parent(owner);
            }
        }
    }
}

/// Observers of a selected widget, its ancestors below the window and the window itself; any
/// change rechecks whether the selection is still valid.
struct SelectionHook {
    owner: WeakWindow,
    owner_handler: HandlerId,
    observed: Vec<(WeakWidgetState, HandlerId)>,
}

impl Drop for SelectionHook {
    fn drop(&mut self) {
        if let Some(owner) = self.owner.upgrade() {
            owner.disconnect_changed(self.owner_handler);
        }
        for (source, handler) in &self.observed {
            if let Some(widget) = source.upgrade() {
                widget.disconnect_changed(*handler);
            }
        }
    }
}

struct ActivationEmission<'a>(&'a RefCell<Vec<(WindowActivationKind, Rc<Cell<bool>>)>>);

impl Drop for ActivationEmission<'_> {
    fn drop(&mut self) {
        self.0.borrow_mut().pop();
    }
}

// GTK redraw is a no-op for unrealized or unmapped widgets, so disposed defaults stay quiet.
fn queue_default_redraw(widget: &WidgetState) {
    if widget.get_realized() && widget.get_mapped() {
        let _ = widget.queue_draw();
    }
}

/// GTK dispose unsets has-default on the default widget and on a focus widget showing it.
fn clear_default_visuals(snapshot: &WindowSnapshot) {
    let selected = snapshot
        .default_widget
        .as_ref()
        .and_then(WindowDefaultBinding::widget_state);
    let focused = snapshot
        .focus
        .as_ref()
        .and_then(WindowFocusBinding::widget_state);
    if let Some(focused) = focused {
        if focused.receives_default()
            && selected
                .as_ref()
                .is_none_or(|selected| !selected.shares_state_with(&focused))
        {
            focused.set_default_state(false);
            queue_default_redraw(&focused);
        }
    }
    if let Some(selected) = selected {
        selected.set_default_state(false);
        queue_default_redraw(&selected);
        selected.notify_property("has-default");
    }
}

/// Activates a widget through its declared activation channel; false when it is not activatable.
fn activate_widget(widget: &WidgetState) -> bool {
    widget.activate().unwrap_or(false)
}

#[derive(Clone, Copy)]
enum SelectionKind {
    Default,
    Focus,
}

impl Window {
    fn forward_properties(&self, change: &WindowChange) {
        let before = &change.before;
        let after = &change.after;
        for (name, previous, current) in [
            ("accept-focus", before.accept_focus, after.accept_focus),
            ("deletable", before.deletable, after.deletable),
            ("resizable", before.resizable, after.resizable),
        ] {
            if previous != current {
                self.notify_property(name);
            }
        }
        if before.title != after.title {
            self.notify_property("title");
        }
        // gtk_window_set_default_size_internal notifies width then height inside a notify
        // freeze, whose thaw emits them in reverse: default-height first.
        if before.default_size.height != after.default_size.height {
            self.notify_property("default-height");
        }
        if before.default_size.width != after.default_size.width {
            self.notify_property("default-width");
        }
    }

    pub(crate) fn owner_id(&self) -> OwnerId {
        self.inner.owner
    }

    pub fn environment(&self) -> WindowEnvironment {
        self.inner.environment.clone()
    }

    pub fn get_group(&self) -> WindowGroup {
        self.explicit_group()
            .unwrap_or_else(|| self.inner.environment.default_group())
    }

    pub fn has_group(&self) -> bool {
        self.inner.explicit_group.borrow().is_some()
    }

    pub(crate) fn explicit_group(&self) -> Option<WindowGroup> {
        self.inner.explicit_group.borrow().clone()
    }

    pub(crate) fn replace_explicit_group(&self, group: Option<WindowGroup>) -> Option<WindowGroup> {
        self.inner.explicit_group.replace(group)
    }

    pub fn widget(&self) -> WidgetState {
        self.inner.widget.clone()
    }

    pub fn downgrade(&self) -> WeakWindow {
        WeakWindow {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn snapshot(&self) -> Rc<WindowSnapshot> {
        self.inner.state.borrow().snapshot.clone()
    }

    pub fn title(&self) -> Option<Arc<str>> {
        self.snapshot().title.clone()
    }

    pub fn default_size(&self) -> WindowDefaultSize {
        self.snapshot().default_size
    }

    pub fn resizable(&self) -> bool {
        self.snapshot().resizable
    }

    pub fn deletable(&self) -> bool {
        self.snapshot().deletable
    }

    pub fn accept_focus(&self) -> bool {
        self.snapshot().accept_focus
    }

    /// Current custom titlebar body, including hidden widgets.
    pub fn titlebar(&self) -> Option<OwnedWidget> {
        self.snapshot()
            .titlebar
            .as_ref()
            .map(|child| child.object.clone())
    }

    pub fn child(&self) -> Option<OwnedWidget> {
        self.snapshot()
            .content
            .as_ref()
            .map(|child| child.object.clone())
    }

    fn live(&self) -> Result<(), WindowError> {
        if self.widget().is_destroyed() {
            return Err(WidgetError::Destroyed.into());
        }
        Ok(())
    }

    /// Installs an edited copy of the composition and returns the before and after values.
    fn install(
        &self,
        update: impl FnOnce(&mut WindowSnapshot),
    ) -> (Rc<WindowSnapshot>, Rc<WindowSnapshot>) {
        let before = self.snapshot();
        let mut next = (*before).clone();
        update(&mut next);
        let after = Rc::new(next);
        self.inner.state.borrow_mut().snapshot = after.clone();
        self.advance_revision();
        (before, after)
    }

    fn advance_revision(&self) {
        self.inner
            .revision
            .set(self.inner.revision.get().wrapping_add(1));
    }

    /// Advances on every committed composition, title, policy or default/focus selection change.
    pub fn revision(&self) -> u64 {
        self.inner.revision.get()
    }

    fn publish(
        &self,
        kind: WindowChangeKind,
        before: Rc<WindowSnapshot>,
        after: Rc<WindowSnapshot>,
    ) {
        self.inner.changed.emit(&WindowChange {
            kind,
            before,
            after,
        });
    }

    /// Installs an edited composition and notifies change observers.
    fn commit(&self, kind: WindowChangeKind, update: impl FnOnce(&mut WindowSnapshot)) {
        let (before, after) = self.install(update);
        self.publish(kind, before, after);
    }

    /// Republishes the unchanged composition so observers recheck derived state.
    fn observe(&self, kind: WindowChangeKind) {
        let snapshot = self.snapshot();
        self.publish(kind, snapshot.clone(), snapshot);
    }

    /// Depth-first search of the owned hierarchy for the object record of source.
    pub fn find_owned_widget(
        &self,
        source: &WidgetState,
    ) -> Result<Option<OwnedWidget>, WidgetError> {
        let mut pending = vec![OwnedWidget::new(self.clone())];
        while let Some(object) = pending.pop() {
            if object.widget_state().shares_state_with(source) {
                return Ok(Some(object));
            }
            pending.extend(object.all_children()?.into_iter().rev());
        }
        Ok(None)
    }

    fn selection_valid(&self, widget: &WidgetState, descendant: bool) -> bool {
        !widget.is_destroyed()
            && (!descendant || widget.is_ancestor(&self.widget()).unwrap_or(false))
    }

    fn is_descendant(&self, widget: &WidgetState) -> Result<bool, WindowError> {
        Ok(!widget.shares_state_with(&self.widget()) && widget.is_ancestor(&self.widget())?)
    }

    /// Observes widget, its ancestors below this window and the window composition.
    fn selection_hook(
        &self,
        widget: &WidgetState,
        kind: SelectionKind,
    ) -> Result<SelectionHook, WindowError> {
        let reconcile = move |owner: &Window| match kind {
            SelectionKind::Default => {
                owner.reconcile_default_widget();
            }
            SelectionKind::Focus => {
                owner.reconcile_focus();
            }
        };
        let window = self.widget();
        let mut observed = Vec::new();
        let mut current = Some(widget.clone());
        while let Some(member) = current.take() {
            if member.shares_state_with(&window) || member.is_destroyed() {
                break;
            }
            let weak = self.downgrade();
            let handler = member.connect_changed(move |_| {
                if let Some(owner) = weak.upgrade() {
                    reconcile(&owner);
                }
            })?;
            observed.push((member.downgrade(), handler));
            current = member.container_parent();
        }
        let weak = self.downgrade();
        let owner_handler = self.connect_changed(move |_| {
            if let Some(owner) = weak.upgrade() {
                reconcile(&owner);
            }
        });
        Ok(SelectionHook {
            owner: self.downgrade(),
            owner_handler,
            observed,
        })
    }

    fn default_state(&self, binding: &WindowDefaultBinding) -> Option<WidgetState> {
        binding
            .widget_state()
            .filter(|widget| self.selection_valid(widget, binding.descendant))
    }

    fn default_widget_state(&self) -> Option<WidgetState> {
        let snapshot = self.snapshot();
        snapshot
            .default_widget
            .as_ref()
            .and_then(|binding| self.default_state(binding))
    }

    pub fn get_default_widget(&self) -> Option<WindowDefaultTarget> {
        self.get_default_widget_binding()?.target()
    }

    pub fn get_default_widget_binding(&self) -> Option<WindowDefaultBinding> {
        self.snapshot()
            .default_widget
            .clone()
            .filter(|binding| self.default_state(binding).is_some())
    }

    pub fn get_default_button(&self) -> Option<Button> {
        self.get_default_widget()?.as_button()
    }

    pub fn get_default_binding(&self) -> Option<WindowDefaultButtonBinding> {
        let binding = self.get_default_widget_binding()?;
        binding.target()?.as_button()?;
        Some(WindowDefaultButtonBinding { binding })
    }

    /// Select a widget without owning or reparenting it; can-default is required even for an equal
    /// setter. Hidden targets stay selected but activation needs stricter eligibility.
    pub fn set_default_widget(&self, object: Option<&OwnedWidget>) -> Result<(), WindowError> {
        self.live()?;
        self.set_default_target(object.cloned().map(WindowDefaultTarget::Widget))
    }

    pub fn set_default_button(&self, button: Option<&Button>) -> Result<(), WindowError> {
        self.live()?;
        self.set_default_target(button.cloned().map(WindowDefaultTarget::Button))
    }

    /// GTK set_default: retire the old has-default flag unless focus still shows it, flag the new
    /// default unless the focus widget receives default, then notify both widgets.
    fn set_default_target(
        &self,
        requested: Option<WindowDefaultTarget>,
    ) -> Result<(), WindowError> {
        if requested
            .as_ref()
            .is_some_and(|target| !target.widget_state().can_default())
        {
            return Err(WindowError::CannotDefault);
        }
        let current = self.snapshot().default_widget.clone();
        let same = match (&requested, &current) {
            (None, None) => true,
            (Some(requested), Some(binding)) => self
                .default_state(binding)
                .is_some_and(|current| current.shares_state_with(&requested.widget_state())),
            _ => false,
        };
        if same {
            return Ok(());
        }
        let old_widget = current
            .as_ref()
            .and_then(WindowDefaultBinding::widget_state);
        let new_widget = requested.as_ref().map(WindowDefaultTarget::widget_state);
        let (binding, hook) = match (&requested, &new_widget) {
            (Some(target), Some(widget)) => {
                let hook = self.selection_hook(widget, SelectionKind::Default)?;
                let id = self.inner.next_default.get() + 1;
                self.inner.next_default.set(id);
                let binding = WindowDefaultBinding {
                    id: WindowDefaultButtonId(id),
                    target: target.downgrade(),
                    descendant: self.is_descendant(widget)?,
                };
                (Some(binding), Some(hook))
            }
            _ => (None, None),
        };
        let (before, after) = self.install(|snapshot| snapshot.default_widget = binding);
        let retired = self.inner.default_hook.replace(hook);
        drop(retired);
        let focus = self.focused_widget_state();
        if let Some(old) = &old_widget {
            if focus
                .as_ref()
                .is_none_or(|focus| !focus.shares_state_with(old))
                || !old.receives_default()
            {
                old.set_default_state(false);
            }
            queue_default_redraw(old);
        }
        if let Some(new) = &new_widget {
            if focus.as_ref().is_none_or(|focus| !focus.receives_default()) {
                new.set_default_state(true);
            }
            queue_default_redraw(new);
        }
        for widget in old_widget.iter().chain(new_widget.iter()) {
            widget.notify_property("has-default");
        }
        self.publish(WindowChangeKind::DefaultButton, before, after);
        Ok(())
    }

    /// Clears a default selection whose widget left the window; returns whether it was cleared.
    pub fn reconcile_default_widget(&self) -> bool {
        let snapshot = self.snapshot();
        let Some(binding) = snapshot.default_widget.as_ref() else {
            return false;
        };
        if self.default_state(binding).is_some() {
            return false;
        }
        self.set_default_target(None).is_ok()
    }

    fn focus_target(&self, binding: &WindowFocusBinding) -> Option<OwnedWidget> {
        binding
            .target()
            .filter(|target| self.selection_valid(&target.widget_state(), true))
    }

    fn focused_widget_state(&self) -> Option<WidgetState> {
        let snapshot = self.snapshot();
        snapshot
            .focus
            .as_ref()
            .and_then(WindowFocusBinding::widget_state)
            .filter(|widget| self.selection_valid(widget, true))
    }

    /// The pending initial focus of an unmapped window, else the selected focus widget.
    pub fn get_focus(&self) -> Option<OwnedWidget> {
        let initial = self.inner.initial_focus.borrow().clone();
        if let Some(initial) = initial {
            if let Some(target) = self.focus_target(&initial) {
                return Some(target);
            }
            self.inner.initial_focus.borrow_mut().take();
        }
        self.selected_focus()
    }

    fn selected_focus(&self) -> Option<OwnedWidget> {
        let snapshot = self.snapshot();
        snapshot
            .focus
            .as_ref()
            .and_then(|binding| self.focus_target(binding))
    }

    pub fn get_focus_binding(&self) -> Option<WindowFocusBinding> {
        self.snapshot().focus.clone().filter(|binding| {
            binding
                .widget_state()
                .is_some_and(|widget| self.selection_valid(&widget, true))
        })
    }

    fn new_focus_binding(&self, object: &OwnedWidget) -> WindowFocusBinding {
        let id = self.inner.next_focus.get() + 1;
        self.inner.next_focus.set(id);
        WindowFocusBinding {
            id: WindowFocusId(id),
            target: object.downgrade(),
        }
    }

    /// Focusable descendants of a hidden Window become weak initial requests; visible requests
    /// use the Widget grab-focus path. Clearing resets ancestor focus children first.
    pub fn set_focus(&self, object: Option<&OwnedWidget>) -> Result<(), WindowError> {
        self.live()?;
        let Some(object) = object else {
            if let Some(focused) = self.selected_focus() {
                focused.widget_state().clear_window_focus_ancestors(self)?;
            }
            return self.set_focus_from_widget(None);
        };
        let widget = object.widget_state();
        if widget.is_destroyed() || !widget.can_focus() || !self.is_descendant(&widget)? {
            return Err(WindowError::InvalidFocus);
        }
        if self.widget().is_visible() {
            widget.grab_focus()?;
        } else {
            let binding = self.new_focus_binding(object);
            self.inner.initial_focus.replace(Some(binding));
        }
        Ok(())
    }

    /// Widget focus entry point: emits set-focus unless the widget already holds focus.
    pub(crate) fn set_focus_from_widget(
        &self,
        object: Option<&OwnedWidget>,
    ) -> Result<(), WindowError> {
        self.live()?;
        self.inner.initial_focus.borrow_mut().take();
        let same = match (object, self.focused_widget_state()) {
            (Some(object), Some(current)) => {
                current.shares_state_with(&object.widget_state())
                    && object.widget_state().has_focus()
            }
            (None, None) => true,
            _ => false,
        };
        if same {
            return Ok(());
        }
        self.emit_set_focus(object)
    }

    /// GTK set-focus: ordinary handlers, the window's focus switch, then after handlers.
    fn emit_set_focus(&self, object: Option<&OwnedWidget>) -> Result<(), WindowError> {
        let request = WindowFocusRequest {
            window: self.clone(),
            target: object.cloned(),
        };
        self.inner.set_focus.emit(&request);
        if object.is_some() {
            self.live()?;
        }
        let result = self.set_focus_internal(object, true);
        self.inner.set_focus_after.emit(&request);
        result
    }

    /// gtk_window_focus: the remembered focus child continues; then arrows fail and Tab wraps by
    /// clearing the focus chain and entering again (titlebar first unless moving back, up, left).
    fn focus_toplevel(&self, direction: WidgetFocusDirection) -> Result<bool, WidgetError> {
        let widget = self.widget();
        if let Some(old) = widget.get_focus_child() {
            if old.child_focus(direction)? {
                return Ok(true);
            }
        }
        if self.selected_focus().is_some() {
            if !matches!(
                direction,
                WidgetFocusDirection::TabForward | WidgetFocusDirection::TabBackward
            ) {
                return Ok(false);
            }
            self.set_focus(None).map_err(window_widget_error)?;
        }
        let snapshot = self.snapshot();
        let titlebar = snapshot.titlebar.as_ref().map(|child| child.widget.clone());
        let content = snapshot.content.as_ref().map(|child| child.widget.clone());
        let titlebar_last = matches!(
            direction,
            WidgetFocusDirection::TabBackward
                | WidgetFocusDirection::Up
                | WidgetFocusDirection::Left
        );
        let order = if titlebar_last {
            [content, titlebar]
        } else {
            [titlebar, content]
        };
        for child in order.into_iter().flatten() {
            if child.child_focus(direction)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// gtk_window_move_focus: child_focus on the window, and no focus once nothing holds it.
    fn move_focus_toplevel(
        &self,
        request: &crate::widget::WidgetFocusRequest,
    ) -> Result<(), WidgetError> {
        request.widget.child_focus(request.direction)?;
        if request.widget.get_focus_child().is_none() && self.selected_focus().is_some() {
            self.set_focus(None).map_err(window_widget_error)?;
        }
        Ok(())
    }

    fn initialize_focus_after_map(&self) -> Result<(), WindowError> {
        if !self.widget().is_visible() || self.snapshot().focus.is_some() {
            return Ok(());
        }
        let initial = self.inner.initial_focus.borrow().clone();
        if let Some(target) = initial.and_then(|initial| self.focus_target(&initial)) {
            return self.set_focus(Some(&target));
        }
        self.inner.initial_focus.borrow_mut().take();
        let area = self.inner.dialog_action_area.borrow().clone();
        if let Some(area) = area.and_then(|area| area.upgrade()) {
            self.dialog_initial_focus(&area)?;
            if self.snapshot().focus.is_some() {
                return Ok(());
            }
        }
        // gtk_window_show: gtk_window_move_focus (TAB_FORWARD) when nothing holds the focus.
        self.widget()
            .child_focus(crate::widget::WidgetFocusDirection::TabForward)?;
        Ok(())
    }

    /// gtk_dialog_map: move-focus forward past labels (unselecting them) until it cycles; an unset
    /// focus or one on an action-area child other than the default goes to the default widget.
    fn dialog_initial_focus(&self, area: &WidgetState) -> Result<(), WindowError> {
        let mut first: Option<WidgetState> = None;
        loop {
            self.widget()
                .move_focus(crate::widget::WidgetFocusDirection::TabForward)?;
            let focus = self.focused_widget_state();
            let label = focus.as_ref().and_then(WidgetState::attached_label);
            if let Some(label) = &label {
                if label.get_current_uri().is_none() {
                    let _ = label.select_region(0, 0);
                }
            }
            match (&first, &focus) {
                (None, _) => first = focus.clone(),
                (Some(first), Some(focus)) if first.shares_state_with(focus) => break,
                _ => {}
            }
            if label.is_none() {
                break;
            }
        }
        let focus = self.focused_widget_state();
        let Some(default) = self.default_widget_state() else {
            return Ok(());
        };
        let Some(body) = area.owned_body() else {
            return Ok(());
        };
        for child in body.children()? {
            let child = child.widget_state();
            let on_child = focus
                .as_ref()
                .is_none_or(|focus| focus.shares_state_with(&child));
            if on_child && !child.shares_state_with(&default) {
                default.grab_focus()?;
                break;
            }
        }
        Ok(())
    }

    fn dispose_focus(&self) {
        if self.snapshot().focus.is_some() {
            let _ = self.emit_set_focus(None);
        }
    }

    pub fn connect_set_focus(
        &self,
        after: bool,
        callback: impl Fn(&WindowFocusRequest) + 'static,
    ) -> HandlerId {
        if after {
            self.inner.set_focus_after.connect(callback)
        } else {
            self.inner.set_focus.connect(callback)
        }
    }

    pub fn disconnect_set_focus(&self, handler: HandlerId) -> bool {
        self.inner.set_focus.disconnect(handler) || self.inner.set_focus_after.disconnect(handler)
    }

    /// GTK real_set_focus: moves the has-default flag between focus and default widgets, delivers
    /// focus-out and focus-in while the window has focus, and redraws widgets whose flag changed.
    fn set_focus_internal(
        &self,
        object: Option<&OwnedWidget>,
        refresh_same: bool,
    ) -> Result<(), WindowError> {
        let before = self.snapshot();
        let old = before
            .focus
            .as_ref()
            .and_then(WindowFocusBinding::widget_state);
        let new = object.map(OwnedWidget::widget_state);
        let same = match (&new, &before.focus) {
            (None, None) => true,
            (Some(new), Some(_)) => self
                .focused_widget_state()
                .is_some_and(|current| current.shares_state_with(new)),
            _ => false,
        };
        if same && !(refresh_same && object.is_some()) {
            return Ok(());
        }
        let selection = match (object, &new) {
            (Some(object), Some(widget)) => {
                if !self.is_descendant(widget)? {
                    return Err(WindowError::InvalidFocus);
                }
                let hook = self.selection_hook(widget, SelectionKind::Focus)?;
                Some((self.new_focus_binding(object), hook))
            }
            _ => None,
        };
        let focused = || self.inner.focus_state.focused.get();
        let old_flag = old.as_ref().is_some_and(WidgetState::has_default);
        let new_flag = new.as_ref().is_some_and(WidgetState::has_default);
        let default_flag = self
            .default_widget_state()
            .is_some_and(|widget| widget.has_default());
        let old_freeze = old
            .as_ref()
            .and_then(|widget| widget.freeze_property_notify());
        let new_freeze = new
            .as_ref()
            .and_then(|widget| widget.freeze_property_notify());
        let mut committed = before.clone();
        if let Some(old) = &old {
            let selected = self.default_widget_state();
            if old.receives_default()
                && selected
                    .as_ref()
                    .is_none_or(|selected| !selected.shares_state_with(old))
            {
                old.set_default_state(false);
                queue_default_redraw(old);
                if let Some(selected) = &selected {
                    selected.set_default_state(true);
                }
            }
        }
        if before.focus.is_some() {
            committed = self.install(|snapshot| snapshot.focus = None).1;
            let retired = self.inner.focus_hook.borrow_mut().take();
            drop(retired);
            if let Some(old) = &old {
                if focused() {
                    // GTK focus-out delivery is void; the selection commit below must finish.
                    let _ = self.deliver_focus_change(old, false);
                }
                old.notify_focus_selection();
            }
        }
        if let Some((binding, hook)) = selection {
            committed = self.install(|snapshot| snapshot.focus = Some(binding)).1;
            let retired = self.inner.focus_hook.replace(Some(hook));
            drop(retired);
            if let Some(new) = &new {
                let selected = self.default_widget_state();
                if new.receives_default()
                    && selected
                        .as_ref()
                        .is_none_or(|selected| !selected.shares_state_with(new))
                {
                    if new.can_default() {
                        new.set_default_state(true);
                    }
                    if let Some(selected) = &selected {
                        selected.set_default_state(false);
                    }
                }
                if focused() {
                    // GTK focus-in delivery is void; redraw and thaw work below must finish.
                    let _ = self.deliver_focus_change(new, true);
                }
                new.notify_focus_selection();
            }
        }
        if !same {
            self.publish(WindowChangeKind::Focus, before, committed);
        }
        // GTK finishes redraw and thaw work even when focus callbacks chose another widget.
        if let Some(widget) = self.default_widget_state() {
            if default_flag != widget.has_default() {
                queue_default_redraw(&widget);
            }
        }
        for (widget, previous, freeze) in [(old, old_flag, old_freeze), (new, new_flag, new_freeze)]
        {
            if let Some(widget) = widget {
                if previous != widget.has_default() {
                    queue_default_redraw(&widget);
                }
                if let Some(freeze) = freeze {
                    freeze.finish();
                }
            }
        }
        Ok(())
    }

    /// Clears a focus selection whose widget left the window; returns whether it was cleared.
    pub fn reconcile_focus(&self) -> bool {
        let snapshot = self.snapshot();
        if snapshot.focus.is_none() || self.focused_widget_state().is_some() {
            return false;
        }
        self.set_focus_internal(None, false).is_ok()
    }

    /// GTK activation choice: the sensitive default unless the focus widget receives default,
    /// otherwise the sensitive focus widget. Returns whether a widget accepted activation.
    fn activate_selected(&self, kind: WindowActivationKind) -> bool {
        if self.widget().is_destroyed() {
            return false;
        }
        let focus = self.focused_widget_state();
        if kind == WindowActivationKind::Default {
            let default = self
                .default_widget_state()
                .filter(WidgetState::is_effectively_sensitive);
            if let Some(default) = default {
                if !focus.as_ref().is_some_and(WidgetState::receives_default) {
                    return activate_widget(&default);
                }
            }
        }
        focus
            .filter(WidgetState::is_effectively_sensitive)
            .is_some_and(|focus| activate_widget(&focus))
    }

    /// Activate the current sensitive selection directly; emits no Window action signal.
    pub fn activate_default(&self) -> bool {
        self.activate_selected(WindowActivationKind::Default)
    }

    /// activate_default or activate_focus behind gates: a running reported activation of this
    /// Window (recursion) or an earlier one a handler unwound through refuses without an attempt.
    pub fn activate_reported(&self, kind: WindowActivationKind) -> WindowDefaultActivation {
        let mut summary = WindowDefaultSummary {
            kind,
            selection: WindowDefaultSelection::Nothing,
            attempts: 0,
            accepted: false,
            interrupted: None,
            stale: None,
        };
        let gate = match self.inner.default_gate.get() {
            _ if self.widget().is_destroyed() => Some(WindowDefaultInterruption::Destroyed),
            DefaultGate::Running => Some(WindowDefaultInterruption::Recursive),
            DefaultGate::Panicked => Some(WindowDefaultInterruption::Panicked),
            DefaultGate::Open => None,
        };
        if gate.is_some() {
            summary.interrupted = gate;
            return WindowDefaultActivation {
                target: None,
                summary,
            };
        }
        let (selection, target) = self.activation_target(kind);
        summary.selection = selection;
        if let Some(target) = &target {
            self.inner.default_gate.set(DefaultGate::Running);
            let guard = DefaultGateGuard(&self.inner.default_gate);
            summary.interrupted = self.activation_staleness(target);
            if summary.interrupted.is_none() {
                summary.attempts = 1;
                summary.accepted = activate_widget(target);
                summary.stale = self.activation_staleness(target);
            }
            drop(guard);
        }
        WindowDefaultActivation { target, summary }
    }

    // The selection activate_selected would activate, without activating it.
    fn activation_target(
        &self,
        kind: WindowActivationKind,
    ) -> (WindowDefaultSelection, Option<WidgetState>) {
        let focus = self.focused_widget_state();
        if kind == WindowActivationKind::Default {
            let default = self
                .default_widget_state()
                .filter(WidgetState::is_effectively_sensitive);
            if let Some(default) = default {
                if !focus.as_ref().is_some_and(WidgetState::receives_default) {
                    return (WindowDefaultSelection::Default, Some(default));
                }
            }
        }
        match focus.filter(WidgetState::is_effectively_sensitive) {
            Some(focus) => (WindowDefaultSelection::Focus, Some(focus)),
            None => (WindowDefaultSelection::Nothing, None),
        }
    }

    fn activation_staleness(&self, target: &WidgetState) -> Option<WindowDefaultInterruption> {
        if self.widget().is_destroyed() {
            Some(WindowDefaultInterruption::Destroyed)
        } else if target.is_destroyed() || !target.is_effectively_sensitive() {
            Some(WindowDefaultInterruption::Ineligible)
        } else if !target.is_ancestor(&self.widget()).unwrap_or(false) {
            Some(WindowDefaultInterruption::Ancestry)
        } else {
            None
        }
    }

    pub fn activate_focus(&self) -> bool {
        self.activate_selected(WindowActivationKind::Focus)
    }

    /// Emit the run-last Window action used by key bindings: ordinary handlers, the window's own
    /// activation, then after handlers. stop_activate_action ends the emission.
    pub fn emit_activate_action(&self, kind: WindowActivationKind) {
        let (ordinary, after) = self.activate_action_signals(kind);
        let ordinary_ids = ordinary.snapshot_ids();
        let after_ids = after.snapshot_ids();
        let stopped = Rc::new(Cell::new(false));
        self.inner
            .activation_emissions
            .borrow_mut()
            .push((kind, stopped.clone()));
        let _emission = ActivationEmission(&self.inner.activation_emissions);
        ordinary.emit_in(self, &ordinary_ids, |_, ()| false, || stopped.get());
        if stopped.get() {
            return;
        }
        self.activate_selected(kind);
        if !stopped.get() && !self.widget().is_destroyed() {
            after.emit_in(self, &after_ids, |_, ()| false, || stopped.get());
        }
    }

    pub fn stop_activate_action(&self, kind: WindowActivationKind) -> bool {
        let stopped = self
            .inner
            .activation_emissions
            .borrow()
            .iter()
            .rev()
            .find(|(active, _)| *active == kind)
            .map(|(_, stopped)| stopped.clone());
        stopped.map(|stopped| stopped.set(true)).is_some()
    }

    pub fn connect_activate_default(&self, callback: impl Fn(&Window) + 'static) -> HandlerId {
        self.inner.default_activated.connect(callback)
    }

    pub fn connect_activate_default_after(
        &self,
        callback: impl Fn(&Window) + 'static,
    ) -> HandlerId {
        self.inner.default_activated_after.connect(callback)
    }

    pub fn disconnect_activate_default(&self, handler: HandlerId) -> bool {
        self.inner.default_activated.disconnect(handler)
            || self.inner.default_activated_after.disconnect(handler)
    }

    pub fn connect_activate_focus(&self, callback: impl Fn(&Window) + 'static) -> HandlerId {
        self.inner.focus_activated.connect(callback)
    }

    pub fn connect_activate_focus_after(&self, callback: impl Fn(&Window) + 'static) -> HandlerId {
        self.inner.focus_activated_after.connect(callback)
    }

    pub fn disconnect_activate_focus(&self, handler: HandlerId) -> bool {
        self.inner.focus_activated.disconnect(handler)
            || self.inner.focus_activated_after.disconnect(handler)
    }

    fn activate_action_signals(
        &self,
        kind: WindowActivationKind,
    ) -> (&Signal<Window>, &Signal<Window>) {
        match kind {
            WindowActivationKind::Default => (
                &self.inner.default_activated,
                &self.inner.default_activated_after,
            ),
            WindowActivationKind::Focus => (
                &self.inner.focus_activated,
                &self.inner.focus_activated_after,
            ),
        }
    }

    pub fn set_activate_action_handler_blocked(
        &self,
        kind: WindowActivationKind,
        handler: HandlerId,
        blocked: bool,
    ) -> bool {
        let (ordinary, after) = self.activate_action_signals(kind);
        ordinary.set_blocked(handler, blocked) || after.set_blocked(handler, blocked)
    }

    /// Advertises WM input acceptance only; it does not acquire focus or gate key dispatch.
    /// A destroyed window keeps its last policy and notifies nothing (terminal destroy).
    pub fn set_accept_focus(&self, accept_focus: bool) {
        if !self.widget().is_destroyed() && self.accept_focus() != accept_focus {
            self.commit(WindowChangeKind::AcceptFocus, |snapshot| {
                snapshot.accept_focus = accept_focus
            });
        }
    }

    /// Disabling the close control does not prohibit close. Destroyed windows keep the policy.
    pub fn set_deletable(&self, deletable: bool) {
        if !self.widget().is_destroyed() && self.deletable() != deletable {
            self.commit(WindowChangeKind::Deletable, |snapshot| {
                snapshot.deletable = deletable
            });
        }
    }

    /// Destroyed windows keep their last resizable policy and notify nothing.
    pub fn set_resizable(&self, resizable: bool) {
        if !self.widget().is_destroyed() && self.resizable() != resizable {
            self.commit(WindowChangeKind::Resizable, |snapshot| {
                snapshot.resizable = resizable
            });
        }
    }

    pub fn set_default_width(&self, width: i32) -> Result<(), WindowError> {
        self.set_default_size(width, self.default_size().height)
    }

    pub fn set_default_height(&self, height: i32) -> Result<(), WindowError> {
        self.set_default_size(self.default_size().width, height)
    }

    /// Values below -1 are rejected and zero normalizes to one, as in GTK. A destroyed window
    /// refuses with Destroyed and keeps its last size (terminal destroy).
    pub fn set_default_size(&self, width: i32, height: i32) -> Result<(), WindowError> {
        if width < UNSET_WINDOW_DEFAULT_SIZE || height < UNSET_WINDOW_DEFAULT_SIZE {
            return Err(WindowError::InvalidDefaultSize);
        }
        self.live()?;
        let size = WindowDefaultSize {
            width: if width == 0 { 1 } else { width },
            height: if height == 0 { 1 } else { height },
        };
        if self.default_size() != size {
            self.commit(WindowChangeKind::DefaultSize, |snapshot| {
                snapshot.default_size = size
            });
            // gtk_window_set_default_size_internal queues a resize without redraw.
            self.widget().queue_resize_no_redraw()?;
        }
        Ok(())
    }

    /// Claims a new slot child and connects its observers; nothing stays claimed on failure.
    fn adopt(
        &self,
        slot: WindowSlot,
        object: &OwnedWidget,
    ) -> Result<(WindowChildSnapshot, HandlerId, Option<TitlebarHook>), WindowError> {
        let owner = self.inner.owner;
        let widget = object.widget_state();
        widget.claim_container_parent(owner, &self.widget())?;
        let weak = self.downgrade();
        let watched = widget.downgrade();
        let handler = widget.connect_changed(move |change| {
            let (Some(window), Some(watched)) = (weak.upgrade(), watched.upgrade()) else {
                return;
            };
            let current = window
                .snapshot()
                .child(slot)
                .is_some_and(|child| child.widget.shares_state_with(&watched));
            if !current {
                return;
            }
            if matches!(change, WidgetChange::Destroyed) {
                let _ = window.replace(slot, None);
            } else {
                window.observe(WindowChangeKind::ChildState(slot));
            }
        });
        let handler = match handler {
            Ok(handler) => handler,
            Err(error) => {
                widget.release_container_parent(owner);
                return Err(error.into());
            }
        };
        let header = object
            .downcast_ref::<HeaderBar>()
            .filter(|_| slot == WindowSlot::Titlebar);
        let hook = match header {
            Some(header) => {
                let weak = self.downgrade();
                let source = header.downgrade();
                let callback_source = source.clone();
                let handler = header.connect_changed(move |change| {
                    if change.kind != crate::header_bar::HeaderBarChangeKind::Title {
                        return;
                    }
                    if let (Some(window), Some(header)) =
                        (weak.upgrade(), callback_source.upgrade())
                    {
                        window.forward_titlebar(&header);
                    }
                });
                Some(TitlebarHook { source, handler })
            }
            None => None,
        };
        let child = WindowChildSnapshot {
            object: object.clone(),
            widget,
        };
        Ok((child, handler, hook))
    }

    /// Replaces one slot child and returns the detached body undestroyed. Parent transitions
    /// publish after the composition commit; a HeaderBar titlebar contributes its title.
    fn replace(
        &self,
        slot: WindowSlot,
        object: Option<&OwnedWidget>,
    ) -> Result<Option<OwnedWidget>, WindowError> {
        let old = self.snapshot().child(slot).cloned();
        match (&old, object) {
            (None, None) => return Ok(None),
            (Some(old), Some(object)) if old.object.shares_object_with(object) => return Ok(None),
            _ => {}
        }
        let mut transitions = Vec::new();
        if let Some(old) = old.as_ref().filter(|child| !child.widget.is_destroyed()) {
            transitions.push(old.widget.prepare_parent_transition(None)?);
        }
        if let Some(object) = object {
            transitions.push(
                object
                    .widget_state()
                    .prepare_parent_transition(Some(&self.widget()))?,
            );
        }
        let (child, handler, hook) = match object {
            Some(object) => {
                let (child, handler, hook) = self.adopt(slot, object)?;
                (Some(child), Some(handler), hook)
            }
            None => (None, None, None),
        };
        let header = hook.as_ref().and_then(|hook| hook.source.upgrade());
        let (before, after) = self.install(|snapshot| snapshot.set_child(slot, child));
        let (old_handler, old_hook) = {
            let mut state = self.inner.state.borrow_mut();
            let old_handler = std::mem::replace(&mut state.handlers[slot.index()], handler);
            let old_hook = match slot {
                WindowSlot::Titlebar => std::mem::replace(&mut state.titlebar_hook, hook),
                WindowSlot::Content => None,
            };
            (old_handler, old_hook)
        };
        if let Some(hook) = old_hook {
            hook.disconnect();
        }
        if let Some(old) = &old {
            if let Some(handler) = old_handler {
                old.widget.disconnect_changed(handler);
            }
            old.widget.release_container_parent(self.inner.owner);
        }
        // Every transition publishes for the committed composition; the first failure returns.
        let published: Vec<_> = transitions
            .into_iter()
            .map(|transition| transition.publish_now())
            .collect();
        if let Some(header) = header {
            self.forward_titlebar(&header);
        }
        self.publish(WindowChangeKind::Slot(slot), before, after);
        for result in published {
            result.map_err(|error| match error {
                crate::widget::WidgetParentError::Widget(error) => error,
                _ => WidgetError::HierarchyUnavailable,
            })?;
        }
        Ok(old.map(|child| child.object))
    }

    /// HeaderBar-to-Window title forwarding for the installed titlebar; never echoes back.
    fn forward_titlebar(&self, header: &HeaderBar) {
        let current = self
            .snapshot()
            .titlebar
            .as_ref()
            .is_some_and(|child| child.widget.shares_state_with(&header.widget()));
        if !current || header.widget().is_destroyed() {
            return;
        }
        let Some(ordinal) = self.begin_title_forwarding() else {
            return;
        };
        let title = header.title();
        let accepted = self.set_title_internal(title.as_deref(), false).is_ok();
        self.complete_title_forwarding(WindowTitleForwarding {
            ordinal,
            direction: WindowTitleDirection::FromTitlebar,
            title,
            accepted,
        });
    }

    // Each automatic forwarding takes the next checked ordinal; once none is left, forwarding
    // stops for good.
    fn begin_title_forwarding(&self) -> Option<u64> {
        if self.inner.title_exhausted.get() {
            return None;
        }
        let next = self.inner.title_ordinal.get().checked_add(1);
        match next {
            Some(ordinal) => self.inner.title_ordinal.set(ordinal),
            None => self.inner.title_exhausted.set(true),
        }
        next
    }

    // Only an outcome newer than every completed one is published and raises the watermark.
    fn complete_title_forwarding(&self, outcome: WindowTitleForwarding) {
        if outcome.ordinal <= self.inner.title_watermark.get() {
            return;
        }
        self.inner.title_watermark.set(outcome.ordinal);
        self.inner.title_outcome.replace(Some(outcome));
    }

    /// The newest completed title forwarding; an older outer one finishing later never replaces it.
    pub fn last_title_forwarding(&self) -> Option<WindowTitleForwarding> {
        self.inner.title_outcome.borrow().clone()
    }

    /// Highest completed forwarding ordinal; it never moves back.
    pub fn title_forwarding_watermark(&self) -> u64 {
        self.inner.title_watermark.get()
    }

    pub fn title_ordinals_exhausted(&self) -> bool {
        self.inner.title_exhausted.get()
    }

    /// Continue the forwarding ordinal sequence from a value persisted elsewhere; it may only
    /// move forward. Returns whether it was accepted.
    pub fn continue_title_ordinals(&self, from: u64) -> bool {
        if from < self.inner.title_ordinal.get() {
            return false;
        }
        self.inner.title_ordinal.set(from);
        true
    }

    /// Commit a nullable title; equal values skip synchronization. An installed HeaderBar
    /// gets None as an empty string before change observers run.
    pub fn set_title(&self, title: Option<&str>) -> Result<(), WindowError> {
        self.set_title_internal(title, true)
    }

    fn set_title_internal(
        &self,
        title: Option<&str>,
        update_titlebar: bool,
    ) -> Result<(), WindowError> {
        self.live()?;
        if title.is_some_and(|text| text.contains('\0')) {
            return Err(WindowError::InvalidTitle);
        }
        if self.snapshot().title.as_deref() == title {
            return Ok(());
        }
        let (before, after) = self.install(|snapshot| snapshot.title = title.map(Arc::from));
        let header = after
            .titlebar
            .as_ref()
            .and_then(|child| child.object.downcast_ref::<HeaderBar>())
            .filter(|_| update_titlebar);
        let ordinal = header.and_then(|_| self.begin_title_forwarding());
        if let (Some(header), Some(ordinal)) = (header, ordinal) {
            let title: Arc<str> = after.title.clone().unwrap_or_else(|| Arc::from(""));
            let accepted = header.set_title(Some(&*title)).is_ok();
            self.complete_title_forwarding(WindowTitleForwarding {
                ordinal,
                direction: WindowTitleDirection::ToTitlebar,
                title: Some(title),
                accepted,
            });
        }
        self.publish(WindowChangeKind::Title, before, after);
        Ok(())
    }

    /// gtk_window_set_titlebar: custom chrome with titlebar and csd (solid-csd) classes, old body
    /// returned; gaining or losing one while realized re-realizes and re-maps on the work context.
    pub fn set_titlebar(
        &self,
        object: Option<&OwnedWidget>,
    ) -> Result<Option<OwnedWidget>, WindowError> {
        self.live()?;
        let had_titlebar = self.snapshot().client_decorations_requested();
        let widget = self.widget();
        let style = widget
            .get_style_context()
            .map_err(|_| WidgetError::HierarchyUnavailable)?;
        let old = self.replace(WindowSlot::Titlebar, object)?;
        match object {
            None => {
                style.remove_class(WINDOW_CSD_STYLE_CLASS);
                style.remove_class(WINDOW_SOLID_CSD_STYLE_CLASS);
                self.inner.csd_rgba.set(false);
            }
            Some(titlebar) => {
                let shadow = self.get_screen().is_some_and(|screen| {
                    screen.is_composited() && screen.get_rgba_visual().is_some()
                });
                self.inner.csd_rgba.set(shadow);
                let class = if shadow {
                    WINDOW_CSD_STYLE_CLASS
                } else {
                    WINDOW_SOLID_CSD_STYLE_CLASS
                };
                style
                    .add_class(class)
                    .map_err(|_| WidgetError::HierarchyUnavailable)?;
                titlebar
                    .widget_state()
                    .get_style_context()
                    .map_err(|_| WidgetError::HierarchyUnavailable)?
                    .add_class(WINDOW_TITLEBAR_STYLE_CLASS)
                    .map_err(|_| WidgetError::HierarchyUnavailable)?;
            }
        }
        if let Some(adapter) = self
            .inner
            .native_bridge
            .borrow()
            .upgrade()
            .map(WindowNative)
        {
            adapter.queue_chrome();
        }
        self.update_titlebar()?;
        if had_titlebar != object.is_some() && widget.get_realized() {
            let was_mapped = widget.get_mapped();
            if let Some(context) = self.window_work_context() {
                let weak = self.downgrade();
                context.spawn_local(async move {
                    if let Some(window) = weak.upgrade() {
                        if let Err(error) = window.rerealize(was_mapped).await {
                            window.inner.native_failure.replace(Some(error.into()));
                        }
                    }
                });
            }
        }
        Ok(old)
    }

    /// _gtk_window_request_csd: the window uses client-side decoration whatever its type.
    pub(crate) fn request_csd(&self) {
        self.inner.csd_requested.set(true);
    }

    /// create_decoration for a requested window before its native window exists: a composited
    /// screen with an RGBA visual gives the csd class and that visual; otherwise nothing changes.
    pub(crate) fn enable_requested_csd(
        &self,
        screen: &crate::gdk_desktop::GdkNativeScreen,
    ) -> Result<Option<crate::gdk_desktop::GdkVisual>, WindowError> {
        if !self.inner.csd_requested.get() {
            return Ok(None);
        }
        let visual = screen.get_rgba_visual().filter(|_| screen.is_composited());
        self.inner.csd_rgba.set(visual.is_some());
        if visual.is_some() {
            self.widget()
                .get_style_context()
                .map_err(|_| WidgetError::HierarchyUnavailable)?
                .add_class(WINDOW_CSD_STYLE_CLASS)
                .map_err(|_| WidgetError::HierarchyUnavailable)?;
        }
        Ok(visual)
    }

    /// Replace application content, returning any detached body.
    pub fn set_child(
        &self,
        object: Option<&OwnedWidget>,
    ) -> Result<Option<OwnedWidget>, WindowError> {
        self.live()?;
        self.replace(WindowSlot::Content, object)
    }

    /// Base widget observer: destruction retires focus, children and activation handlers;
    /// other base changes republish the composition.
    fn observe_base_change(&self, change: &WidgetChange) {
        if !matches!(change, WidgetChange::Destroyed) {
            self.observe(WindowChangeKind::BaseState);
            return;
        }
        self.inner.initial_focus.borrow_mut().take();
        self.dispose_focus();
        self.destroy_children();
        self.inner.default_activated.disconnect_all();
        self.inner.default_activated_after.disconnect_all();
        self.inner.focus_activated.disconnect_all();
        self.inner.focus_activated_after.disconnect_all();
        // GObject dispose destroys the remaining handlers, so a destroying emission stops.
        self.inner.keys_changed.disconnect_all();
        self.inner.keys_changed_after.disconnect_all();
        self.inner.set_focus.disconnect_all();
        self.inner.set_focus_after.disconnect_all();
        self.inner.debugging.ordinary.disconnect_all();
        self.inner.debugging.after.disconnect_all();
    }

    /// GTK destroy: notify children-destroying, clear the composition and selections, release
    /// and destroy both slot children, then publish the terminal change.
    fn destroy_children(&self) {
        self.announce_children_destroying();
        let before = self.snapshot();
        let after = Rc::new(WindowSnapshot {
            titlebar: None,
            content: None,
            default_widget: None,
            focus: None,
            ..(*before).clone()
        });
        let mut retired = {
            let mut state = self.inner.state.borrow_mut();
            let retired = State {
                snapshot: before.clone(),
                handlers: std::mem::take(&mut state.handlers),
                titlebar_hook: state.titlebar_hook.take(),
            };
            state.snapshot = after.clone();
            retired
        };
        self.advance_revision();
        clear_default_visuals(&before);
        self.inner.keys_queue.cancel();
        // Destruction cannot be refused; a grab sweep failure leaves nothing to roll back.
        let _ = self.get_group().cleanup_window(self);
        let retired_default = self.inner.default_hook.borrow_mut().take();
        drop(retired_default);
        let retired_focus = self.inner.focus_hook.borrow_mut().take();
        drop(retired_focus);
        retired.release(self.inner.owner);
        for slot in [WindowSlot::Titlebar, WindowSlot::Content] {
            if let Some(child) = before.child(slot) {
                child.widget.destroy();
            }
        }
        self.publish(WindowChangeKind::Destroyed, before, after);
    }

    fn announce_children_destroying(&self) {
        if !self.inner.children_destroying_announced.replace(true) {
            self.inner.children_destroying.emit(self);
        }
    }

    /// Invalidate geometry after external style or measurement changes.
    pub fn invalidate_layout(&self) {
        self.observe(WindowChangeKind::Invalidated);
    }

    /// Observe composition changes outside owner borrows; capture the window weakly.
    pub fn connect_changed(&self, callback: impl Fn(&WindowChange) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.inner.changed.disconnect(handler)
    }
}

/// Client-area split between a custom titlebar and content in caller pixel coordinates.
/// It carries no widget body and can cross threads.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WindowChromeGeometry {
    pub bounds: PixelRect,
    pub titlebar: Option<PixelRect>,
    pub content: Option<PixelRect>,
}

impl Window {
    /// Visible body in a slot; the titlebar only takes part in layout while decorated.
    fn layout_child(&self, slot: WindowSlot) -> Option<WidgetState> {
        let snapshot = self.snapshot();
        let child = match slot {
            WindowSlot::Titlebar => snapshot.titlebar.as_ref().filter(|_| snapshot.decorated),
            WindowSlot::Content => snapshot.content.as_ref(),
        }?;
        let widget = child.object.widget_state();
        (widget.is_visible() && widget.is_child_visible()).then_some(widget)
    }

    fn measure_child(
        &self,
        slot: WindowSlot,
        axis: crate::widget_layout::WidgetLayoutAxis,
        constraint: i32,
    ) -> Result<crate::widget_layout::WidgetAxisSize, crate::widget::WidgetClassError> {
        use crate::widget_layout::WidgetLayoutAxis::{Horizontal, Vertical};
        let Some(widget) = self.layout_child(slot) else {
            return Ok(crate::widget_layout::WidgetAxisSize {
                minimum: 0,
                natural: 0,
            });
        };
        Ok(match (axis, constraint) {
            (Horizontal, -1) => widget.get_preferred_width(),
            (Vertical, -1) => widget.get_preferred_height(),
            (Horizontal, height) => widget.get_preferred_width_for_height(height),
            (Vertical, width) => widget.get_preferred_height_for_width(width),
        }?)
    }

    /// Measure content and custom titlebar through their WidgetClass consumers in logical client
    /// space; CSS shadows and WM negotiation are separate.
    pub fn measure_children(
        &self,
        axis: crate::widget_layout::WidgetLayoutAxis,
        constraint: i32,
    ) -> Result<crate::widget_layout::WidgetAxisSize, crate::widget::WidgetClassError> {
        use crate::widget::WidgetClassError;
        use crate::widget_layout::{WidgetAxisSize, WidgetLayoutAxis};
        if constraint < -1 {
            return Err(WidgetClassError::InvalidRequest);
        }
        // gtk_window_get_preferred_*: the container border surrounds the content, not the titlebar.
        let padding = i32::from(self.widget().container_border_width())
            * crate::container::CONTAINER_BORDER_EDGES as i32;
        let (title, child_constraint) = if axis == WidgetLayoutAxis::Horizontal && constraint >= 0 {
            let height = self
                .measure_child(WindowSlot::Titlebar, WidgetLayoutAxis::Vertical, -1)?
                .natural;
            (
                self.measure_child(WindowSlot::Titlebar, axis, height)?,
                constraint
                    .saturating_sub(height)
                    .saturating_sub(padding)
                    .max(0),
            )
        } else {
            let inner = if constraint >= 0 {
                constraint.saturating_sub(padding).max(0)
            } else {
                constraint
            };
            (
                self.measure_child(WindowSlot::Titlebar, axis, constraint)?,
                inner,
            )
        };
        let mut content = self.measure_child(WindowSlot::Content, axis, child_constraint)?;
        let (requested_width, requested_height) = self.widget().size_request().as_signed();
        let has_request = requested_width >= 0 || requested_height >= 0;
        if !has_request
            && (self.layout_child(WindowSlot::Content).is_none()
                || content.natural == 0 && child_constraint <= 0)
        {
            content.natural = WINDOW_EMPTY_CONTENT_NATURAL;
        }
        if self.layout_child(WindowSlot::Content).is_some() {
            content.minimum = content
                .minimum
                .checked_add(padding)
                .ok_or(WidgetClassError::InvalidRequest)?;
            content.natural = content
                .natural
                .checked_add(padding)
                .ok_or(WidgetClassError::InvalidRequest)?;
        }
        Ok(match axis {
            WidgetLayoutAxis::Horizontal => WidgetAxisSize {
                minimum: title.minimum.max(content.minimum),
                natural: title.natural.max(content.natural),
            },
            WidgetLayoutAxis::Vertical => WidgetAxisSize {
                minimum: title
                    .minimum
                    .checked_add(content.minimum)
                    .ok_or(WidgetClassError::InvalidRequest)?,
                natural: title
                    .natural
                    .checked_add(content.natural)
                    .ok_or(WidgetClassError::InvalidRequest)?,
            },
        })
    }

    /// Allocate titlebar then content in window-local client coordinates.
    pub fn allocate_children(
        &self,
        bounds: crate::geometry::GdkRectangle,
    ) -> Result<(), crate::widget::WidgetClassError> {
        use crate::geometry::GdkRectangle;
        use crate::widget_layout::WidgetLayoutAxis;
        if bounds.width <= 0 || bounds.height <= 0 {
            return Err(crate::widget::WidgetClassError::InvalidRequest);
        }
        let title_height = self
            .measure_child(
                WindowSlot::Titlebar,
                WidgetLayoutAxis::Vertical,
                bounds.width,
            )?
            .natural;
        if let Some(titlebar) = self.layout_child(WindowSlot::Titlebar) {
            titlebar.size_allocate(GdkRectangle {
                x: 0,
                y: 0,
                width: bounds.width,
                height: title_height.max(1),
            })?;
        }
        if let Some(content) = self.layout_child(WindowSlot::Content) {
            let border = i32::from(self.widget().container_border_width());
            let padding = border * crate::container::CONTAINER_BORDER_EDGES as i32;
            content.size_allocate(GdkRectangle {
                x: border,
                y: title_height.saturating_add(border),
                width: bounds.width.saturating_sub(padding).max(1),
                height: bounds
                    .height
                    .saturating_sub(title_height)
                    .saturating_sub(padding)
                    .max(1),
            })?;
        }
        Ok(())
    }

    /// Initial logical client size from caller-resolved requests: default sizes respect minimum
    /// requests and unset axes use natural requests. WM hints and decoration extents are outside.
    pub fn resolve_initial_size(
        &self,
        requests: BoxMeasurement,
    ) -> Result<PixelDimensions, WindowError> {
        let axis = |requested: i32, size: crate::layout::RequestedSize| {
            if requested == UNSET_WINDOW_DEFAULT_SIZE {
                size.natural().max(1)
            } else {
                size.minimum().max(requested as u32).max(1)
            }
        };
        let defaults = self.default_size();
        Ok(PixelDimensions::new(
            axis(defaults.width, requests.horizontal),
            axis(defaults.height, requests.vertical),
        )?)
    }

    /// Split a client rectangle by a measured titlebar height. A hidden titlebar needs zero
    /// height and visible content keeps at least one row; native resize stays caller-owned.
    pub fn chrome_geometry(
        &self,
        bounds: PixelRect,
        titlebar_height: u32,
    ) -> Result<WindowChromeGeometry, WindowError> {
        if bounds.width() == 0
            || bounds.height() == 0
            || bounds.width() > crate::layout::MAX_PIXEL_COUNT
            || bounds.height() > crate::layout::MAX_PIXEL_COUNT
            || i32::try_from(bounds.x()).is_err()
            || i32::try_from(bounds.y()).is_err()
            || i32::try_from(bounds.right()).is_err()
            || i32::try_from(bounds.bottom()).is_err()
        {
            return Err(WindowError::InvalidBounds);
        }
        let titlebar = self.layout_child(WindowSlot::Titlebar).is_some();
        let content = self.layout_child(WindowSlot::Content).is_some();
        if titlebar != (titlebar_height != 0)
            || titlebar_height > bounds.height()
            || content && titlebar_height == bounds.height()
        {
            return Err(WindowError::InvalidTitlebarHeight);
        }
        let titlebar = titlebar
            .then(|| PixelRect::new(bounds.x(), bounds.y(), bounds.width(), titlebar_height))
            .transpose()?;
        let content = content
            .then(|| {
                PixelRect::new(
                    bounds.x(),
                    bounds.y() + i64::from(titlebar_height),
                    bounds.width(),
                    bounds.height() - titlebar_height,
                )
            })
            .transpose()?;
        Ok(WindowChromeGeometry {
            bounds,
            titlebar,
            content,
        })
    }

    /// Eligible direct role at a point in half-open client coordinates; titlebar descendants
    /// need their own dispatch, and a hit never becomes a native move.
    pub fn pick_chrome(
        &self,
        geometry: &WindowChromeGeometry,
        x: i64,
        y: i64,
    ) -> Option<WindowSlot> {
        let window = self.widget();
        if !window.is_effectively_visible() || !window.is_effectively_sensitive() {
            return None;
        }
        let snapshot = self.snapshot();
        [
            (WindowSlot::Titlebar, geometry.titlebar, &snapshot.titlebar),
            (WindowSlot::Content, geometry.content, &snapshot.content),
        ]
        .into_iter()
        .find_map(|(slot, bounds, child)| {
            let bounds = bounds?;
            let widget = child.as_ref()?.object.widget_state();
            (widget.is_effectively_visible()
                && widget.is_effectively_sensitive()
                && x >= bounds.x()
                && x < bounds.right()
                && y >= bounds.y()
                && y < bounds.bottom())
            .then_some(slot)
        })
    }

    /// _gtk_window_titlebar_shows_app_menu: a HeaderBar titlebar currently showing the
    /// application menu control.
    pub(crate) fn titlebar_shows_app_menu(&self) -> bool {
        self.titlebar_header()
            .is_ok_and(|header| header.shows_app_menu())
    }

    fn titlebar_header(&self) -> Result<HeaderBar, WindowError> {
        self.snapshot()
            .titlebar
            .as_ref()
            .and_then(|child| child.object.downcast_ref::<HeaderBar>().cloned())
            .ok_or(WindowError::MissingHeaderBar)
    }

    /// Merge window close/resize policy into caller native observations for the HeaderBar
    /// titlebar; later changes need a new plan.
    pub fn capture_titlebar_decorations(
        &self,
        mut context: crate::header_bar::HeaderBarDecorationContext,
        fallback: Option<&str>,
    ) -> Result<crate::header_bar::HeaderBarDecorationPlan, WindowTitlebarDecorationError> {
        let header = self.titlebar_header()?;
        context.resizable = self.resizable();
        context.deletable = self.deletable();
        Ok(header.capture_decorations(context, fallback))
    }

    pub fn request_titlebar_decoration_action(
        &self,
        plan: &crate::header_bar::HeaderBarDecorationPlan,
        index: usize,
    ) -> Result<(), WindowTitlebarDecorationError> {
        self.titlebar_header()?
            .request_decoration_action(plan, index)?;
        Ok(())
    }

    /// Like capture_titlebar_decorations, also capturing this Window's revision, the admitted
    /// HeaderBar and the transient-parent chain that requests check first.
    pub fn capture_titlebar_controls(
        &self,
        context: crate::header_bar::HeaderBarDecorationContext,
        fallback: Option<&str>,
    ) -> Result<WindowTitlebarControlPlan, WindowTitlebarDecorationError> {
        self.live()?;
        let header = self.titlebar_header()?;
        let controls = self.capture_titlebar_decorations(context, fallback)?;
        Ok(WindowTitlebarControlPlan {
            controls,
            window: self.downgrade(),
            revision: self.revision(),
            titlebar: header.widget().downgrade(),
            transients: self.transient_chain(),
        })
    }

    /// Refuse a stale plan before any request (owner, titlebar, transients, then revision);
    /// otherwise dispatch like request_titlebar_decoration_action. Controls stay readable.
    pub fn request_titlebar_control(
        &self,
        plan: &WindowTitlebarControlPlan,
        index: usize,
    ) -> Result<(), WindowTitlebarDecorationError> {
        let stale = |reason| Err(WindowTitlebarDecorationError::Stale(reason));
        let owner = plan.window.upgrade();
        if !owner.is_some_and(|owner| owner.owner_id() == self.owner_id())
            || self.widget().is_destroyed()
        {
            return stale(WindowTitlebarStaleness::Owner);
        }
        let header = self.titlebar_header()?;
        if !plan
            .titlebar
            .upgrade()
            .is_some_and(|titlebar| titlebar.shares_state_with(&header.widget()))
        {
            return stale(WindowTitlebarStaleness::Titlebar);
        }
        if plan.transients != self.transient_chain() {
            return stale(WindowTitlebarStaleness::Transient);
        }
        if plan.revision != self.revision() {
            return stale(WindowTitlebarStaleness::Revision);
        }
        header.request_decoration_action(&plan.controls, index)?;
        Ok(())
    }

    // Owners of the transient parents from the nearest outward, stopping at a repeat.
    fn transient_chain(&self) -> Vec<OwnerId> {
        let mut chain = Vec::new();
        let mut current = self.transient_for();
        while let Some(parent) = current {
            if parent.owner_id() == self.owner_id() || chain.contains(&parent.owner_id()) {
                break;
            }
            chain.push(parent.owner_id());
            current = parent.transient_for();
        }
        chain
    }
}

#[derive(Debug)]
pub enum WindowTitlebarDecorationError {
    Window(WindowError),
    HeaderBar(HeaderBarError),
    Stale(WindowTitlebarStaleness),
}

impl From<WindowError> for WindowTitlebarDecorationError {
    fn from(error: WindowError) -> Self {
        Self::Window(error)
    }
}

impl From<HeaderBarError> for WindowTitlebarDecorationError {
    fn from(error: HeaderBarError) -> Self {
        Self::HeaderBar(error)
    }
}

impl fmt::Display for WindowTitlebarDecorationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "window titlebar decoration rejected: {self:?}")
    }
}

impl std::error::Error for WindowTitlebarDecorationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Window(error) => Some(error),
            Self::HeaderBar(error) => Some(error),
            Self::Stale(_) => None,
        }
    }
}

#[derive(Debug)]
pub enum WindowNativeError {
    Window(WindowError),
    Widget(crate::widget::WidgetNativeError),
    Native(crate::gdk_window::GdkWindowError),
    Stale,
    Rejected,
    WrongProperty,
    TransientDisplayMigrationRequired,
    TransientScreenMigrationRequired {
        current: crate::x11::X11PeerWindow,
        requested: crate::x11::X11PeerWindow,
    },
    Group(crate::window_group::WindowGroupError),
    Desktop(crate::gdk_desktop::GdkNativeDesktopError),
    Layout(crate::widget::WidgetClassError),
    Settings(crate::settings::SettingsError),
    HeaderBar(HeaderBarError),
}

impl fmt::Display for WindowNativeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "native window: {self:?}")
    }
}

impl std::error::Error for WindowNativeError {}

/// Widget native lifecycle errors keep window, widget and GDK causes; adapter-only failures
/// surface as a stale operation.
impl From<WindowNativeError> for crate::widget::WidgetNativeError {
    fn from(error: WindowNativeError) -> Self {
        match error {
            WindowNativeError::Window(error) => Self::Window(error),
            WindowNativeError::Widget(error) => error,
            WindowNativeError::Native(error) => Self::Native(error),
            _ => Self::StaleOperation,
        }
    }
}

impl From<WindowError> for WindowNativeError {
    fn from(error: WindowError) -> Self {
        Self::Window(error)
    }
}

impl From<crate::widget::WidgetNativeError> for WindowNativeError {
    fn from(error: crate::widget::WidgetNativeError) -> Self {
        Self::Widget(error)
    }
}

impl From<crate::gdk_window::GdkWindowError> for WindowNativeError {
    fn from(error: crate::gdk_window::GdkWindowError) -> Self {
        Self::Native(error)
    }
}

#[derive(Clone, Debug)]
pub enum WindowNativeValue {
    Boolean(bool),
    Integer(i32),
    Number(f64),
    Text(Option<String>),
    TypeHint(crate::gdk_window::GdkWindowTypeHint),
    Gravity(crate::gdk_window::GdkGravity),
    Image(Option<Arc<crate::image::ImagePixels>>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct WindowNativePropertyChange {
    pub name: &'static str,
    pub value: WindowNativeValue,
}

struct WindowNativeInner {
    owner: Window,
    native: crate::gdk_window::GdkWindow,
    screen: crate::gdk_desktop::GdkNativeScreen,
    display: crate::gdk_desktop::GdkNativeDisplay,
    maximized_ready: Cell<bool>,
    maximized_pending: Cell<bool>,
    initial_size_applied: Cell<bool>,
    initial_position_applied: Cell<bool>,
    resize_restore: RefCell<Option<crate::x11::X11NormalSizeHints>>,
    forced_size: Cell<bool>,
    physical_bounds: Cell<Option<crate::geometry::PixelRect>>,
    notify: Signal<WindowNativePropertyChange>,
    event_handler: Cell<Option<HandlerId>>,
    scale_handler: Cell<Option<HandlerId>>,
    widget_handler: Cell<Option<HandlerId>>,
    mapping_handler: Cell<Option<HandlerId>>,
    modal_requested: Cell<bool>,
    modal_hint_requested: Cell<Option<bool>>,
    skip_taskbar_requested: Cell<bool>,
    skip_pager_requested: Cell<bool>,
    modal_group: RefCell<Option<(WindowGroup, OwnerId)>>,
    chrome: WindowChromeQueue,
    system_menu: RefCell<Option<WindowSystemMenu>>,
    keep_above_requested: Cell<Option<bool>>,
    placement_context: RefCell<Option<crate::context::MainContext>>,
    placement_task: Cell<Option<crate::context::TaskId>>,
    icon_theme_handler: RefCell<Option<(crate::icon_theme::IconTheme, HandlerId)>>,
    // The timestamp of a gtk_window_present that shows a hidden window; the show's synchronous
    // presentation activates with it instead of the current time.
    show_time: Cell<Option<crate::x11::X11FocusTime>>,
}

impl Drop for WindowNativeInner {
    fn drop(&mut self) {
        if let Some((theme, handler)) = self.icon_theme_handler.get_mut().take() {
            theme.disconnect_changed(handler);
        }
        self.chrome.release(&self.owner);
        let owner = &self.owner.inner;
        if let Some(menu) = self.system_menu.get_mut().take() {
            menu.retire();
        }
        if let (Some(context), Some(task)) = (
            self.placement_context.get_mut().take(),
            self.placement_task.take(),
        ) {
            context.cancel(task);
        }
        if let Some(handler) = self.event_handler.take() {
            self.native.disconnect_event(handler);
        }
        if let Some(handler) = self.scale_handler.take() {
            self.native.disconnect_scale_changed(handler);
        }
        if let Some(handler) = self.widget_handler.take() {
            owner.widget.disconnect_changed(handler);
        }
        if let Some(handler) = self.mapping_handler.take() {
            owner.widget.disconnect_mapping_changed(handler);
        }
        if let Some((group, token)) = self.modal_group.get_mut().take() {
            group.remove_owned_grab(token);
        }
    }
}

/// Binds the owning Window body to the Widget native lifecycle and one X11 display/screen.
/// Async mutations commit local policy after the native write succeeds.
#[derive(Clone)]
pub struct WindowNative(Rc<WindowNativeInner>);

#[derive(Debug)]
pub enum WindowNativePopupError {
    AlreadyCreating,
    InvalidOwner,
    UnsupportedParent,
    Window(WindowError),
    Native(crate::gdk_window::GdkWindowError),
    Binding(WindowNativeError),
}

impl fmt::Display for WindowNativePopupError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "native popup creation: {self:?}")
    }
}

impl std::error::Error for WindowNativePopupError {}

/// Releases the owner's single popup-creation claim when creation finishes or is dropped.
struct WindowPopupAdmission(WeakWindow);

impl Drop for WindowPopupAdmission {
    fn drop(&mut self) {
        if let Some(owner) = self.0.upgrade() {
            owner.inner.popup_creation.set(false);
        }
    }
}

/// Destroys the owner while it still uses this native window, then queues native destruction.
struct WindowPopupResource {
    owner: Window,
    native: crate::gdk_window::GdkWindow,
}

impl Drop for WindowPopupResource {
    fn drop(&mut self) {
        let owns_native = self.owner.widget().get_window().is_some_and(|current| {
            current.native_window() == self.native.native_window()
                && current.get_display() == self.native.get_display()
        });
        if owns_native {
            self.owner.widget().destroy();
        }
        let _ = self.native.destroy_queued();
    }
}

/// A bound native popup; the adapter drops before the resource that retires its window.
pub struct WindowNativePopup {
    adapter: WindowNative,
    _resource: WindowPopupResource,
}

impl WindowNativePopup {
    pub fn adapter(&self) -> &WindowNative {
        &self.adapter
    }
}

impl WindowNative {
    /// Create and bind an override-redirect window for a hidden, unrealized Popup owner. Only
    /// one creation per owner runs at a time; requests do not prove visible pixels.
    pub async fn create_popup(
        owner: &Window,
        parent: &crate::gdk_window::GdkWindow,
        geometry: crate::x11::X11WindowGeometry,
        events: crate::x11::X11EventMask,
    ) -> Result<WindowNativePopup, WindowNativePopupError> {
        if owner.inner.popup_creation.replace(true) {
            return Err(WindowNativePopupError::AlreadyCreating);
        }
        let _admission = WindowPopupAdmission(owner.downgrade());
        owner.live().map_err(WindowNativePopupError::Window)?;
        if owner.get_window_type() != WindowType::Popup
            || owner.widget().get_realized()
            || owner.widget().get_window().is_some()
            || owner.inner.native_bridge.borrow().upgrade().is_some()
        {
            return Err(WindowNativePopupError::InvalidOwner);
        }
        let display = parent
            .native_display()
            .native_desktop()
            .ok_or(WindowNativePopupError::UnsupportedParent)?;
        let root = parent
            .get_geometry()
            .await
            .map_err(WindowNativePopupError::Native)?
            .native
            .root;
        let created = parent
            .native_display()
            .create_temporary_output(root, geometry, events, parent.get_scale_factor())
            .await
            .map_err(WindowNativePopupError::Native)?;
        let resource = WindowPopupResource {
            owner: owner.clone(),
            native: created.window,
        };
        let adapter = Self::bind(owner, &resource.native, &display)
            .await
            .map_err(WindowNativePopupError::Binding)?;
        resource
            .native
            .set_follow_output_scale(true)
            .await
            .map_err(WindowNativePopupError::Native)?;
        Ok(WindowNativePopup {
            adapter,
            _resource: resource,
        })
    }

    /// Adopt an existing native window for the owner: matching screen and settings, Widget
    /// window registration, realization, WM_CLASS before first map, and native observers.
    pub async fn bind(
        owner: &Window,
        native: &crate::gdk_window::GdkWindow,
        display: &crate::gdk_desktop::GdkNativeDisplay,
    ) -> Result<Self, WindowNativeError> {
        if native.get_display() != display.identity() || display.is_closed() {
            return Err(WindowNativeError::Stale);
        }
        let root = native.get_geometry().await?.native.root;
        let modal = native.get_modal_hint().await?;
        let skip_taskbar = native
            .state_hint(crate::x11::X11WmStateHint::SkipTaskbar)
            .await?;
        let skip_pager = native
            .state_hint(crate::x11::X11WmStateHint::SkipPager)
            .await?;
        let attributes = native.attributes().await?;
        if attributes.override_redirect != (owner.get_window_type() == WindowType::Popup) {
            return Err(WindowNativeError::WrongProperty);
        }
        let screen = (0..display.get_n_screens())
            .filter_map(|index| display.get_screen(index))
            .find(|screen| screen.get_root_window() == root)
            .ok_or(WindowNativeError::Stale)?;
        if let Some(bound) = owner.widget().bound_native_screen()? {
            if bound.get_display() != screen.get_display()
                || bound.get_root_window() != screen.get_root_window()
            {
                return Err(WindowNativeError::WrongProperty);
            }
        }
        owner.widget().adopt_native_screen(&screen)?;
        if owner
            .widget()
            .bound_settings()
            .map_err(WindowError::from)?
            .is_none()
        {
            let settings = screen.get_settings().map_err(WindowNativeError::Settings)?;
            owner
                .widget()
                .set_settings(Some(settings))
                .map_err(WindowError::from)?;
        }
        owner.live()?;
        if let Some(existing) = owner.inner.native_bridge.borrow().upgrade() {
            if existing.native.native_window() == native.native_window() {
                return Ok(Self(existing));
            }
            return Err(WindowNativeError::Stale);
        }
        if let Some(data) = native.get_user_data() {
            let same = data
                .downcast::<WeakWidgetState>()
                .ok()
                .and_then(|weak| weak.upgrade())
                .is_some_and(|widget| widget.shares_state_with(&owner.widget()));
            if !same {
                return Err(WindowNativeError::Stale);
            }
        }
        if let Some(current) = owner.widget().get_window() {
            if current.native_window() != native.native_window()
                || owner.widget().get_realized() && !owner.widget().get_has_window()
            {
                return Err(WindowNativeError::Stale);
            }
            if !owner.widget().get_realized() {
                owner.widget().set_has_window(true)?;
            }
        } else {
            owner.widget().set_has_window(true)?;
            owner.widget().set_window(Some(native.clone()))?;
        }
        if native.get_user_data().is_none() {
            owner.widget().register_window(native.clone())?;
        }
        if let Some(pref) = owner.inner.gpu_preference.get() {
            native.set_gpu_preference(Some(pref));
        }
        let mapped = attributes.map_state != crate::x11::X11WindowMapState::Unmapped;
        if !owner.widget().get_realized() && !mapped {
            Self::initialize_wm_class(owner, native, display).await?;
        }
        owner.widget().realize()?;
        owner.widget().set_mapped(mapped)?;
        let presentation = &owner.inner.owned_presentation;
        if presentation.modal.get().is_none() {
            presentation.modal.set(Some(modal));
        }
        let adapter = Self(Rc::new(WindowNativeInner {
            owner: owner.clone(),
            native: native.clone(),
            screen,
            display: display.clone(),
            maximized_ready: Cell::new(false),
            maximized_pending: Cell::new(false),
            initial_size_applied: Cell::new(mapped),
            initial_position_applied: Cell::new(mapped),
            resize_restore: RefCell::new(None),
            forced_size: Cell::new(false),
            physical_bounds: Cell::new(None),
            notify: Signal::new(),
            event_handler: Cell::new(None),
            scale_handler: Cell::new(None),
            widget_handler: Cell::new(None),
            mapping_handler: Cell::new(None),
            modal_requested: Cell::new(presentation.modal.get().unwrap_or(modal)),
            modal_hint_requested: Cell::new(Some(modal)),
            skip_taskbar_requested: Cell::new(skip_taskbar),
            skip_pager_requested: Cell::new(skip_pager),
            modal_group: RefCell::new(None),
            chrome: WindowChromeQueue::default(),
            system_menu: RefCell::new(None),
            keep_above_requested: Cell::new(None),
            placement_context: RefCell::new(None),
            placement_task: Cell::new(None),
            icon_theme_handler: RefCell::new(None),
            show_time: Cell::new(None),
        }));
        let cursor = crate::gdk_desktop::GdkCursor::new_for_display(
            &native.get_display(),
            crate::gdk_desktop::GdkCursorType::LEFT_PTR,
            &crate::gdk_desktop::GdkCursorTheme::default(),
        )
        .map_err(|error| crate::gdk_window::GdkWindowError::CursorNative(Rc::new(error)))?;
        native.set_inherited_cursor(&cursor).await?;
        adapter.connect_observers()?;
        *owner.inner.native_bridge.borrow_mut() = Rc::downgrade(&adapter.0);
        adapter.initialize_maximized_observer().await?;
        let server_decorated = owner.get_decorated() && owner.snapshot().titlebar.is_none();
        adapter.0.native.set_decorated(server_decorated).await?;
        adapter.current()?;
        adapter.queue_owned_presentation()?;
        adapter.queue_chrome();
        Ok(adapter)
    }

    /// Native events drive destruction, mapping, maximized and placement state; Widget and
    /// Window changes drive modal grabs, owned presentation and titlebar chrome.
    fn connect_observers(&self) -> Result<(), WindowNativeError> {
        let owner = &self.0.owner;
        let weak = Rc::downgrade(&self.0);
        let handler = self.0.native.connect_event(move |event| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let adapter = WindowNative(inner);
            let owner = &adapter.0.owner;
            match event.kind {
                crate::x11::X11EventKind::Destroy { .. } if !event.synthetic => {
                    let current = owner.widget().get_window().is_some_and(|window| {
                        window.native_window() == adapter.0.native.native_window()
                    });
                    if current {
                        owner.widget().destroy();
                    }
                }
                crate::x11::X11EventKind::Unmap { .. } if !event.synthetic => {
                    let _ = owner.widget().set_mapped(false);
                    adapter.retire_modal_grab();
                }
                crate::x11::X11EventKind::Map { .. } if !event.synthetic => {
                    if owner.widget().set_mapped(true).is_ok() {
                        let _ = adapter.synchronize_modal_grab();
                    }
                }
                crate::x11::X11EventKind::PropertyChanged { .. } if !event.synthetic => {
                    if adapter.0.maximized_ready.get() {
                        let worker = adapter.0.native.native_display().worker();
                        let _ = worker.wait_native(adapter.observe_maximized());
                    } else {
                        adapter.0.maximized_pending.set(true);
                    }
                    adapter.queue_chrome();
                }
                crate::x11::X11EventKind::Configure { geometry, .. } => {
                    let _ = adapter.allocate_configured(geometry);
                    if owner.get_position_policy() == WindowPosition::CenterAlways {
                        owner.inner.position_pending.set(true);
                        adapter.queue_placement();
                    }
                }
                _ => (),
            }
        });
        self.0.event_handler.set(Some(handler));
        let weak = Rc::downgrade(&self.0);
        let handler = self.0.native.connect_scale_changed(move |_| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let adapter = WindowNative(inner);
            let worker = adapter.0.native.native_display().worker();
            let result = worker.wait_native(adapter.reconcile_backing_scale());
            let error = match result {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(error.into()),
                Err(_) => Some(crate::widget::WidgetNativeError::StaleOperation),
            };
            if let Some(error) = error {
                adapter.0.owner.inner.native_failure.replace(Some(error));
            }
            adapter.queue_chrome();
        });
        self.0.scale_handler.set(Some(handler));
        self.connect_icon_theme();
        let weak = Rc::downgrade(&self.0);
        let handler = owner
            .widget()
            .connect_changed(move |change| {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let adapter = WindowNative(inner);
                if matches!(change, WidgetChange::Destroyed) {
                    if let Some(menu) = adapter.0.system_menu.borrow_mut().take() {
                        menu.retire();
                    }
                }
                // Show and hide reconcile the presentation synchronously (Window's base handler).
                if matches!(change, WidgetChange::Visible(_) | WidgetChange::Destroyed) {
                    let _ = adapter.synchronize_modal_grab();
                }
            })
            .map_err(WindowError::from)?;
        self.0.widget_handler.set(Some(handler));
        let weak = Rc::downgrade(&self.0);
        let handler = owner
            .widget()
            .connect_mapping_changed(move |change| {
                if let Some(inner) = weak.upgrade() {
                    inner.initial_position_applied.set(change.current);
                    if !change.current {
                        inner.owner.inner.position_pending.set(true);
                    }
                }
            })
            .map_err(WindowError::from)?;
        self.0.mapping_handler.set(Some(handler));
        self.current()?;
        self.synchronize_modal_grab()?;
        let weak = Rc::downgrade(&self.0);
        let handler = owner.inner.changed.connect(move |change| {
            let (before, after) = (&change.before, &change.after);
            let titlebar_changed = match (&before.titlebar, &after.titlebar) {
                (Some(old), Some(new)) => !old
                    .object
                    .widget_state()
                    .shares_state_with(&new.object.widget_state()),
                (old, new) => old.is_some() != new.is_some(),
            };
            if before.resizable != after.resizable
                || before.deletable != after.deletable
                || before.decorated != after.decorated
                || titlebar_changed
            {
                if let Some(inner) = weak.upgrade() {
                    WindowNative(inner).queue_chrome();
                }
            }
            if before.title != after.title {
                if let Some(inner) = weak.upgrade() {
                    WindowNative(inner).queue_native_title();
                }
            }
        });
        self.0.chrome.handler.set(Some(handler));
        let weak = Rc::downgrade(&self.0);
        let handler = owner.inner.policy_changed.connect(move |_| {
            if let Some(inner) = weak.upgrade() {
                let adapter = WindowNative(inner);
                adapter.queue_chrome();
                adapter.0.owner.mark_owned_presentation_changed();
            }
        });
        self.0.chrome.policy_handler.set(Some(handler));
        Ok(())
    }

    async fn initialize_wm_class(
        owner: &Window,
        native: &crate::gdk_window::GdkWindow,
        display: &crate::gdk_desktop::GdkNativeDisplay,
    ) -> Result<(), WindowNativeError> {
        let requested = if owner.inner.wm_class_explicit.get() {
            owner.get_wmclass()
        } else {
            let defaults = display.program().snapshot();
            WindowWmClass {
                name: defaults.program_name.map(Arc::from),
                class: defaults.program_class.map(Arc::from),
            }
        };
        // GTK's creation mask admits WM_CLASS only when the nullable name pointer is present;
        // XSetClassHint encodes a null class as empty.
        if let Some(name) = requested.name.as_deref() {
            native
                .set_window_class(name, requested.class.as_deref().unwrap_or(""))
                .await?;
        }
        Ok(())
    }

    // Preserve floating logical size on monitor transitions. Maximized, fullscreen and snapped
    // windows keep the WM's physical bounds. Child layout and size hints use the new scale.
    async fn reconcile_backing_scale(&self) -> Result<(), WindowNativeError> {
        self.current()?;
        if self.0.physical_bounds.get().is_some() {
            self.reconcile_physical_bounds().await?;
            self.0.native.refresh_scaled_cursors().await?;
            return Ok(());
        }
        let native = &self.0.native;
        let constrained = native.get_cached_state_flags()
            & (crate::gdk_window::GDK_WINDOW_STATE_MAXIMIZED
                | crate::gdk_window::GDK_WINDOW_STATE_FULLSCREEN)
            != 0;
        let widget = self.0.owner.widget();
        let mut allocation = widget.allocation();
        if constrained {
            let geometry = native.get_geometry().await?;
            allocation.width = geometry.width.round().max(1.0) as i32;
            allocation.height = geometry.height.round().max(1.0) as i32;
        } else if allocation.width > 0 && allocation.height > 0 {
            native
                .resize(f64::from(allocation.width), f64::from(allocation.height))
                .await?;
        }
        self.current()?;
        native
            .set_geometry_hints(self.0.owner.inner.geometry_hints.get())
            .await?;
        native.refresh_scaled_cursors().await?;
        widget
            .size_allocate(allocation)
            .map_err(WindowNativeError::Layout)?;
        widget.queue_draw().map_err(WindowError::from)?;
        Ok(())
    }

    fn allocate_configured(
        &self,
        geometry: crate::x11::X11WindowGeometry,
    ) -> Result<(), WindowNativeError> {
        self.current()?;
        if self.0.physical_bounds.get().is_some() {
            let bounds = crate::geometry::PixelRect::new(
                0,
                0,
                u32::from(geometry.width),
                u32::from(geometry.height),
            )
            .map_err(|_| WindowNativeError::Rejected)?;
            let allocation = Self::physical_allocation(bounds, self.0.native.get_scale_factor())?;
            self.0
                .owner
                .widget()
                .size_allocate(allocation)
                .map_err(WindowNativeError::Layout)?;
            return Ok(());
        }
        let scale = self.0.native.get_scale_factor();
        let extent = |value| {
            scale
                .unscale_edge(i64::from(value))
                .ok()
                .and_then(|logical| i32::try_from(logical).ok())
                .filter(|logical| *logical > 0)
                .ok_or(WindowNativeError::Window(WindowError::InvalidBounds))
        };
        let allocation = crate::geometry::GdkRectangle {
            x: 0,
            y: 0,
            width: extent(geometry.width)?,
            height: extent(geometry.height)?,
        };
        self.0
            .owner
            .widget()
            .size_allocate(allocation)
            .map_err(WindowNativeError::Layout)?;
        Ok(())
    }

    pub fn owner(&self) -> Window {
        self.0.owner.clone()
    }

    pub fn native_window(&self) -> crate::gdk_window::GdkWindow {
        self.0.native.clone()
    }

    pub fn get_screen(&self) -> crate::gdk_desktop::GdkNativeScreen {
        self.0.screen.clone()
    }

    /// The binding is usable while the owner lives and still uses this open native window.
    fn current(&self) -> Result<(), WindowNativeError> {
        self.0.owner.live()?;
        if self.0.display.is_closed()
            || self.0.native.is_destroyed()
            || !self
                .0
                .owner
                .widget()
                .get_window()
                .is_some_and(|current| current.native_window() == self.0.native.native_window())
        {
            return Err(WindowNativeError::Stale);
        }
        Ok(())
    }

    /// Announce a committed native property while the binding is still current.
    fn notify_native(
        &self,
        name: &'static str,
        value: WindowNativeValue,
    ) -> Result<(), WindowNativeError> {
        self.current()?;
        self.0
            .notify
            .emit(&WindowNativePropertyChange { name, value });
        Ok(())
    }

    pub async fn set_title(&self, title: Option<&str>) -> Result<(), WindowNativeError> {
        self.current()?;
        self.0.native.set_title(title.unwrap_or("")).await?;
        self.0.owner.set_title(title)?;
        self.notify_native("title", WindowNativeValue::Text(title.map(str::to_owned)))
    }

    pub async fn set_accept_focus(&self, value: bool) -> Result<(), WindowNativeError> {
        self.current()?;
        self.0.native.set_accept_focus(value).await?;
        self.0.owner.set_accept_focus(value);
        self.notify_native("accept-focus", WindowNativeValue::Boolean(value))
    }

    pub async fn set_deletable(&self, value: bool) -> Result<(), WindowNativeError> {
        self.current()?;
        self.0.native.set_deletable(value).await?;
        self.0.owner.set_deletable(value);
        self.notify_native("deletable", WindowNativeValue::Boolean(value))
    }

    /// Non-resizable windows pin min/max hints to the current size; the previous hints are kept
    /// and restored when resizing is allowed again.
    pub async fn set_resizable(&self, value: bool) -> Result<(), WindowNativeError> {
        self.current()?;
        let previous = if value || self.0.forced_size.get() {
            None
        } else {
            Some(self.0.native.normal_size_hints().await?)
        };
        let hints = if value {
            let saved = *self.0.resize_restore.borrow();
            match saved {
                Some(saved) => saved,
                None => self.0.native.normal_size_hints().await?,
            }
        } else {
            let size = self.0.native.get_geometry().await?.native.geometry;
            let size = PixelDimensions::new(u32::from(size.width), u32::from(size.height))
                .map_err(WindowError::from)?;
            crate::x11::X11NormalSizeHints::fixed(size)
        };
        self.0.native.apply_normal_size_hints(hints).await?;
        if value {
            self.0.resize_restore.take();
        } else if previous.is_some() {
            self.0.resize_restore.replace(previous);
        }
        self.0.forced_size.set(!value);
        self.0.owner.set_resizable(value);
        self.notify_native("resizable", WindowNativeValue::Boolean(value))
    }

    /// Server decorations are requested only without a custom titlebar; the window policy then
    /// commits and the chrome is reconciled.
    pub async fn set_decorated(&self, value: bool) -> Result<(), WindowNativeError> {
        self.current()?;
        let server_decorated = value && self.0.owner.snapshot().titlebar.is_none();
        self.0.native.set_decorated(server_decorated).await?;
        self.0.owner.request_decorated(value)?;
        self.synchronize_decorations().await?;
        self.queue_chrome();
        Ok(())
    }

    pub async fn set_role(&self, value: Option<&str>) -> Result<(), WindowNativeError> {
        self.current()?;
        self.0.native.set_role(value).await?;
        // gtk_window_set_role notifies role on every call.
        self.0.owner.notify_property("role");
        self.notify_native("role", WindowNativeValue::Text(value.map(str::to_owned)))
    }

    /// gtk_window_set_opacity is gtk_widget_set_opacity: the widget keeps the byte-rounded
    /// value and notifies opacity when it changes.
    pub async fn set_opacity(&self, value: f64) -> Result<(), WindowNativeError> {
        self.current()?;
        // CLAMP keeps NaN and the widget's byte conversion turns it into 0.
        let value = if value.is_nan() {
            0.0
        } else {
            value.clamp(0.0, 1.0)
        };
        self.0.native.set_opacity(value).await?;
        self.0
            .owner
            .widget()
            .set_opacity(value)
            .map_err(|error| WindowNativeError::Window(WindowError::Widget(error)))?;
        self.notify_native("opacity", WindowNativeValue::Number(value))
    }

    pub async fn set_urgency_hint(&self, value: bool) -> Result<(), WindowNativeError> {
        self.current()?;
        let before = self.0.native.urgency_hint().await?;
        self.0.native.set_urgency_hint(value).await?;
        if before != value {
            self.0.owner.notify_property("urgency-hint");
        }
        self.notify_native("urgency-hint", WindowNativeValue::Boolean(value))
    }

    pub async fn set_type_hint(
        &self,
        value: crate::gdk_window::GdkWindowTypeHint,
    ) -> Result<(), WindowNativeError> {
        self.current()?;
        let before = self.0.native.get_type_hint().await?;
        self.0.native.set_type_hint(value).await?;
        if before != value {
            self.0.owner.notify_property("type-hint");
        }
        let mut hints = self.0.owner.inner.initial_hints.get();
        hints.type_hint = Some(value);
        self.0.owner.inner.initial_hints.set(hints);
        self.queue_chrome();
        self.notify_native("type-hint", WindowNativeValue::TypeHint(value))
    }

    pub async fn set_modal(&self, value: bool) -> Result<(), WindowNativeError> {
        self.current()?;
        // An interrupted write can still reach the driver; the last native hint stays unknown
        // until this write commits.
        self.0.modal_hint_requested.set(None);
        self.0.native.set_modal_hint(value).await?;
        self.current()?;
        self.0.modal_requested.set(value);
        self.0.modal_hint_requested.set(Some(value));
        let policy = &self.0.owner.inner.owned_presentation;
        if policy.modal.get() != Some(value) {
            policy.modal.set(Some(value));
            policy.pending.set(true);
        }
        self.queue_chrome();
        self.synchronize_modal_grab()?;
        self.notify_native("modal", WindowNativeValue::Boolean(value))
    }

    pub async fn set_skip_taskbar_hint(&self, value: bool) -> Result<(), WindowNativeError> {
        self.current()?;
        self.0.native.set_skip_taskbar_hint(value).await?;
        if self.0.skip_taskbar_requested.replace(value) != value {
            self.0.owner.notify_property("skip-taskbar-hint");
        }
        self.notify_native("skip-taskbar-hint", WindowNativeValue::Boolean(value))
    }

    pub async fn set_skip_pager_hint(&self, value: bool) -> Result<(), WindowNativeError> {
        self.current()?;
        self.0.native.set_skip_pager_hint(value).await?;
        if self.0.skip_pager_requested.replace(value) != value {
            self.0.owner.notify_property("skip-pager-hint");
        }
        self.notify_native("skip-pager-hint", WindowNativeValue::Boolean(value))
    }

    pub async fn set_startup_id(&self, value: Option<&str>) -> Result<(), WindowNativeError> {
        self.current()?;
        self.0.owner.set_startup_id(value).await?;
        self.notify_native(
            "startup-id",
            WindowNativeValue::Text(value.map(str::to_owned)),
        )
    }

    pub async fn get_role(&self) -> Result<Option<String>, WindowNativeError> {
        self.current()?;
        Ok(self.0.native.native_role().await?)
    }

    pub async fn get_decorated(&self) -> Result<bool, WindowNativeError> {
        self.current()?;
        Ok(self.0.native.decorated().await?)
    }

    pub async fn get_modal(&self) -> Result<bool, WindowNativeError> {
        self.current()?;
        Ok(self.0.modal_requested.get())
    }

    /// gtk_window_get_opacity is gtk_widget_get_opacity: the byte-rounded widget value.
    pub async fn get_opacity(&self) -> Result<f64, WindowNativeError> {
        self.current()?;
        Ok(self.0.owner.widget().get_opacity())
    }

    pub async fn get_type_hint(
        &self,
    ) -> Result<crate::gdk_window::GdkWindowTypeHint, WindowNativeError> {
        self.current()?;
        Ok(self.0.native.get_type_hint().await?)
    }

    pub async fn get_urgency_hint(&self) -> Result<bool, WindowNativeError> {
        self.current()?;
        Ok(self.0.native.urgency_hint().await?)
    }

    pub async fn get_skip_taskbar_hint(&self) -> Result<bool, WindowNativeError> {
        self.current()?;
        Ok(self.0.skip_taskbar_requested.get())
    }

    pub async fn get_skip_pager_hint(&self) -> Result<bool, WindowNativeError> {
        self.current()?;
        Ok(self.0.skip_pager_requested.get())
    }

    pub async fn is_active(&self) -> Result<bool, WindowNativeError> {
        self.current()?;
        Ok(self.0.native.active().await?)
    }

    pub async fn is_maximized(&self) -> Result<bool, WindowNativeError> {
        self.observe_maximized().await
    }

    /// Query the native maximized state and record it on the owner. A withdrawn window's state
    /// is GDK's client-side flags (its _NET_WM_STATE is only published at the next map).
    pub async fn observe_maximized(&self) -> Result<bool, WindowNativeError> {
        self.current()?;
        let flags = self.0.native.get_cached_state_flags();
        let maximized = if flags & crate::gdk_window::GDK_WINDOW_STATE_WITHDRAWN != 0 {
            flags & crate::gdk_window::GDK_WINDOW_STATE_MAXIMIZED != 0
        } else {
            self.0.native.maximized().await?
        };
        self.current()?;
        self.0.owner.observe_maximized(maximized);
        Ok(maximized)
    }

    /// Select PropertyNotify and take the first reading; PropertyNotify events arriving earlier
    /// are replayed once the first reading lands.
    async fn initialize_maximized_observer(&self) -> Result<(), WindowNativeError> {
        self.0
            .native
            .merge_event_mask(crate::gdk_event::GdkEventMask::PROPERTY_CHANGE)
            .await?;
        self.observe_maximized().await?;
        self.0.maximized_ready.set(true);
        if self.0.maximized_pending.replace(false) {
            self.observe_maximized().await?;
        }
        Ok(())
    }

    pub async fn has_toplevel_focus(&self) -> Result<bool, WindowNativeError> {
        self.current()?;
        Ok(self.0.native.has_toplevel_focus().await?)
    }

    pub async fn get_position(&self) -> Result<(f64, f64), WindowNativeError> {
        self.current()?;
        Ok(self.0.native.get_root_origin().await?)
    }

    pub async fn get_size(&self) -> Result<(f64, f64), WindowNativeError> {
        self.current()?;
        let geometry = self.0.native.get_geometry().await?;
        Ok((geometry.width, geometry.height))
    }

    /// CenterAlways overrides explicit moves with the reconciled placement.
    pub async fn move_window(&self, x: f64, y: f64) -> Result<(), WindowNativeError> {
        self.current()?;
        if self.0.owner.get_position_policy() == WindowPosition::CenterAlways {
            return self.reconcile_placement().await;
        }
        self.0.native.move_window(x, y).await?;
        Ok(())
    }

    /// Pin a component's client viewport to physical root bounds, independently of logical
    /// content requests. Desktop/panel owners update these bounds when output layout changes.
    /// Logical allocation covers every physical pixel; native clipping handles fractional edges.
    /// Clearing the policy restores ordinary toplevel sizing without restoring an old size.
    pub async fn set_physical_bounds(
        &self,
        bounds: Option<crate::geometry::PixelRect>,
    ) -> Result<(), WindowNativeError> {
        self.current()?;
        if let Some(bounds) = bounds {
            if bounds.width() == 0
                || bounds.height() == 0
                || u16::try_from(bounds.width()).is_err()
                || u16::try_from(bounds.height()).is_err()
                || i32::try_from(bounds.x()).is_err()
                || i32::try_from(bounds.y()).is_err()
            {
                return Err(WindowNativeError::Rejected);
            }
            Self::physical_allocation(bounds, self.0.native.get_scale_factor())?;
        }
        self.0.physical_bounds.set(bounds);
        self.0.owner.inner.need_default_size.set(false);
        self.0.owner.inner.configure_request.set(None);
        if bounds.is_some() {
            self.0.initial_size_applied.set(true);
            self.0.initial_position_applied.set(true);
            self.reconcile_physical_bounds().await
        } else {
            self.0
                .owner
                .widget()
                .queue_resize()
                .map_err(WindowError::from)?;
            Ok(())
        }
    }

    fn physical_allocation(
        bounds: crate::geometry::PixelRect,
        scale: crate::scaling::ScaleFactor,
    ) -> Result<crate::geometry::GdkRectangle, WindowNativeError> {
        let extent = |physical: u32| {
            let numerator = u64::from(physical) * u64::from(scale.denominator());
            let denominator = u64::from(scale.numerator());
            i32::try_from(numerator.div_ceil(denominator).max(1))
                .map_err(|_| WindowNativeError::Rejected)
        };
        Ok(crate::geometry::GdkRectangle {
            x: 0,
            y: 0,
            width: extent(bounds.width())?,
            height: extent(bounds.height())?,
        })
    }

    async fn reconcile_physical_bounds(&self) -> Result<(), WindowNativeError> {
        self.current()?;
        let Some(bounds) = self.0.physical_bounds.get() else {
            return Ok(());
        };
        let scale = self.0.native.get_scale_factor();
        let current = || {
            self.current().is_ok()
                && self.0.physical_bounds.get() == Some(bounds)
                && self.0.native.get_scale_factor() == scale
        };
        let geometry = self.0.native.get_geometry().await?.native.geometry;
        let origin = self.0.native.get_origin().await?;
        if !current() {
            return Ok(());
        }
        if !origin.same_screen {
            return Err(WindowNativeError::Stale);
        }
        if i64::from(origin.native_x) != bounds.x()
            || i64::from(origin.native_y) != bounds.y()
            || u32::from(geometry.width) != bounds.width()
            || u32::from(geometry.height) != bounds.height()
        {
            self.0
                .native
                .move_resize(
                    bounds.x() as f64,
                    bounds.y() as f64,
                    scale.physical_to_logical(i64::from(bounds.width())),
                    scale.physical_to_logical(i64::from(bounds.height())),
                )
                .await?;
        }
        if !current() {
            return Ok(());
        }
        let allocation = Self::physical_allocation(bounds, scale)?;
        self.0
            .owner
            .inner
            .configure_request
            .set(Some((allocation.width, allocation.height)));
        self.0
            .owner
            .widget()
            .size_allocate(allocation)
            .map_err(WindowNativeError::Layout)?;
        self.0
            .owner
            .widget()
            .queue_draw()
            .map_err(WindowError::from)?;
        Ok(())
    }

    /// gtk_window_resize: a size below one pixel (or NaN) is refused, as GTK's width > 0 and
    /// height > 0 guards.
    pub async fn resize(&self, width: f64, height: f64) -> Result<(), WindowNativeError> {
        self.current()?;
        if self.0.physical_bounds.get().is_some() {
            return self.reconcile_physical_bounds().await;
        }
        if !(width > 0.0 && height > 0.0) {
            return Err(WindowNativeError::Rejected);
        }
        self.0.native.resize(width, height).await?;
        if self.0.owner.get_position_policy() == WindowPosition::CenterAlways {
            self.0.owner.inner.position_pending.set(true);
            self.queue_placement();
        }
        Ok(())
    }

    pub async fn begin_move_drag(
        &self,
        button: u8,
        root_x: f64,
        root_y: f64,
        time: crate::x11::X11FocusTime,
    ) -> Result<(), WindowNativeError> {
        self.current()?;
        self.visible_for_drag()?;
        self.0
            .native
            .begin_move_drag(root_x, root_y, button, time)
            .await?;
        Ok(())
    }

    pub async fn begin_resize_drag(
        &self,
        edge: crate::x11::X11ResizeEdge,
        button: u8,
        root_x: f64,
        root_y: f64,
        time: crate::x11::X11FocusTime,
    ) -> Result<(), WindowNativeError> {
        self.current()?;
        self.visible_for_drag()?;
        self.0
            .native
            .begin_resize_drag(edge, button, root_x, root_y, time)
            .await?;
        Ok(())
    }

    // gtk_window_begin_move_drag and begin_resize_drag return early on a window that is not
    // visible (g_return_if_fail), so a hidden window starts no emulated drag or grab.
    fn visible_for_drag(&self) -> Result<(), WindowNativeError> {
        if self.0.owner.widget().is_visible() {
            Ok(())
        } else {
            Err(WindowNativeError::Rejected)
        }
    }

    pub async fn set_keep_above(&self, value: bool) -> Result<(), WindowNativeError> {
        self.current()?;
        self.0.keep_above_requested.set(Some(value));
        self.0.native.set_keep_above(value).await?;
        Ok(())
    }

    pub async fn set_keep_below(&self, value: bool) -> Result<(), WindowNativeError> {
        self.current()?;
        self.0.native.set_keep_below(value).await?;
        Ok(())
    }

    pub async fn fullscreen(&self) -> Result<(), WindowNativeError> {
        self.current()?;
        self.0.owner.inner.fullscreen_monitor.set(None);
        self.0.native.fullscreen().await?;
        Ok(())
    }

    pub async fn unfullscreen(&self) -> Result<(), WindowNativeError> {
        self.current()?;
        self.0.owner.inner.fullscreen_monitor.set(None);
        self.0.native.unfullscreen().await?;
        Ok(())
    }

    pub async fn stick(&self) -> Result<(), WindowNativeError> {
        self.current()?;
        self.0.native.stick().await?;
        Ok(())
    }

    pub async fn unstick(&self) -> Result<(), WindowNativeError> {
        self.current()?;
        self.0.native.unstick().await?;
        Ok(())
    }

    pub async fn maximize(&self) -> Result<(), WindowNativeError> {
        self.current()?;
        self.0.native.maximize().await?;
        Ok(())
    }

    pub async fn unmaximize(&self) -> Result<(), WindowNativeError> {
        self.current()?;
        self.0.native.unmaximize().await?;
        Ok(())
    }

    pub async fn set_icon(
        &self,
        image: Option<Arc<crate::image::ImagePixels>>,
    ) -> Result<(), WindowNativeError> {
        self.set_icon_list(&image.into_iter().collect::<Vec<_>>())
            .await
    }

    pub async fn set_icon_list(
        &self,
        images: &[Arc<crate::image::ImagePixels>],
    ) -> Result<(), WindowNativeError> {
        let source = if images.is_empty() {
            WindowIconSource::Default
        } else {
            WindowIconSource::Pixels(images.to_vec())
        };
        self.apply_icon_source(source).await
    }

    pub fn connect_property_notify(
        &self,
        callback: impl Fn(&WindowNativePropertyChange) + 'static,
    ) -> HandlerId {
        self.0.notify.connect(callback)
    }

    pub fn disconnect_property_notify(&self, handler: HandlerId) -> bool {
        self.0.notify.disconnect(handler)
    }
}

/// Rounds a finite root-window coordinate inside the signed 32-bit X protocol range.
fn root_coordinate(value: f64) -> Result<i64, WindowNativeError> {
    if !value.is_finite() || value < f64::from(i32::MIN) || value > f64::from(i32::MAX) {
        return Err(WindowNativeError::Window(WindowError::InvalidBounds));
    }
    Ok(value.round() as i64)
}

/// One placement pass for the owner's position policy, captured from the native binding.
/// Initial placement applies once per mapping; CenterAlways reapplies on every pass.
struct WindowPlacementJob {
    owner: Weak<WindowNativeInner>,
    native: crate::gdk_window::GdkWindow,
    screen: crate::gdk_desktop::GdkNativeScreen,
    policy: WindowPosition,
    initial: bool,
}

impl WindowPlacementJob {
    fn capture(owner: &WindowNative) -> Result<Self, WindowNativeError> {
        owner.current()?;
        Ok(Self {
            owner: Rc::downgrade(&owner.0),
            native: owner.0.native.clone(),
            screen: owner.0.screen.clone(),
            policy: owner.0.owner.get_position_policy(),
            initial: !owner.0.initial_position_applied.get(),
        })
    }

    fn current(&self) -> Result<(), WindowNativeError> {
        WindowNative(self.owner.upgrade().ok_or(WindowNativeError::Stale)?).current()
    }

    /// Nearest valid monitor to a physical root point.
    fn monitor_at(&self, x: i64, y: i64) -> Option<crate::gdk_desktop::GdkMonitor> {
        (0..self.screen.get_n_monitors())
            .filter_map(|index| self.screen.get_monitor(index))
            .filter(crate::gdk_desktop::GdkMonitor::is_valid)
            .min_by_key(|monitor| {
                let bounds = monitor.snapshot().native_bounds;
                let dx = if x < bounds.x() {
                    i128::from(bounds.x()) - i128::from(x)
                } else {
                    (i128::from(x) - i128::from(bounds.right())).max(0)
                };
                let dy = if y < bounds.y() {
                    i128::from(bounds.y()) - i128::from(y)
                } else {
                    (i128::from(y) - i128::from(bounds.bottom())).max(0)
                };
                dx * dx + dy * dy
            })
    }

    /// Monitor with the largest overlap, falling back to the one nearest the rectangle centre.
    fn monitor_for_window(
        &self,
        x: i64,
        y: i64,
        width: i64,
        height: i64,
    ) -> Option<crate::gdk_desktop::GdkMonitor> {
        let mut best = None;
        let mut largest = 0_i128;
        for monitor in (0..self.screen.get_n_monitors())
            .filter_map(|index| self.screen.get_monitor(index))
            .filter(crate::gdk_desktop::GdkMonitor::is_valid)
        {
            let bounds = monitor.snapshot().native_bounds;
            let overlap_width = (x + width).min(bounds.right()) - x.max(bounds.x());
            let overlap_height = (y + height).min(bounds.bottom()) - y.max(bounds.y());
            let area = i128::from(overlap_width.max(0)) * i128::from(overlap_height.max(0));
            if area > largest {
                largest = area;
                best = Some(monitor);
            }
        }
        best.or_else(|| self.monitor_at(x + width / 2, y + height / 2))
    }

    /// GTK placement: center on the transient parent, at the pointer, or in the pointer
    /// monitor's work area; mouse and parent placement are clamped to the chosen monitor.
    async fn run(self) -> Result<(), WindowNativeError> {
        self.current()?;
        if self.policy == WindowPosition::None
            || !self.initial && self.policy != WindowPosition::CenterAlways
        {
            return Ok(());
        }
        let geometry = self.native.get_geometry().await?;
        self.current()?;
        let width = i64::from(geometry.native.geometry.width);
        let height = i64::from(geometry.native.geometry.height);
        let (mut x, mut y, monitor) = if self.policy == WindowPosition::CenterOnParent {
            let parent = self
                .owner
                .upgrade()
                .and_then(|owner| owner.owner.transient_for())
                .filter(|parent| parent.widget().get_mapped());
            let Some(parent) = parent else {
                return Ok(());
            };
            let native = parent
                .widget()
                .get_window()
                .ok_or(WindowNativeError::Stale)?;
            drop(parent);
            let origin = native.get_origin().await?;
            let parent_geometry = native.get_geometry().await?;
            self.current()?;
            if parent_geometry.native.root != geometry.native.root || !origin.same_screen {
                return Err(WindowNativeError::Stale);
            }
            let px = i64::from(origin.native_x);
            let py = i64::from(origin.native_y);
            let parent_width = i64::from(parent_geometry.native.geometry.width);
            let parent_height = i64::from(parent_geometry.native.geometry.height);
            let monitor = self.monitor_for_window(px, py, parent_width, parent_height);
            (
                px + (parent_width - width) / 2,
                py + (parent_height - height) / 2,
                monitor,
            )
        } else {
            let pointer = self.native.get_pointer().await?;
            self.current()?;
            let px = root_coordinate(pointer.root_x)?;
            let py = root_coordinate(pointer.root_y)?;
            let monitor = if pointer.device.same_screen {
                self.monitor_at(px, py)
            } else {
                self.screen.get_monitor(self.screen.get_n_monitors() / 2)
            };
            if self.policy == WindowPosition::Mouse {
                (px - width / 2, py - height / 2, monitor)
            } else {
                let monitor = monitor.ok_or(WindowNativeError::Stale)?;
                let area = monitor.snapshot().workarea;
                let left = root_coordinate(area.x)?;
                let top = root_coordinate(area.y)?;
                let x = (left + (root_coordinate(area.width)? - width) / 2).max(left);
                let y = (top + (root_coordinate(area.height)? - height) / 2).max(top);
                (x, y, Some(monitor))
            }
        };
        if matches!(
            self.policy,
            WindowPosition::Mouse | WindowPosition::CenterOnParent
        ) {
            if let Some(monitor) = &monitor {
                let bounds = monitor.snapshot().native_bounds;
                let clamp = |position: i64, extent: i64, base: i64, limit: i64| {
                    if extent > limit {
                        base + limit / 2 - extent / 2
                    } else {
                        position.clamp(base, base + limit - extent)
                    }
                };
                x = clamp(x, width, bounds.x(), i64::from(bounds.width()));
                y = clamp(y, height, bounds.y(), i64::from(bounds.height()));
            }
        }
        let origin = self.native.get_origin().await?;
        self.current()?;
        if !origin.same_screen {
            return Err(WindowNativeError::Stale);
        }
        if (i64::from(origin.native_x), i64::from(origin.native_y)) != (x, y) {
            self.native
                .move_window(
                    self.screen.get_root_scale_factor().physical_to_logical(x),
                    self.screen.get_root_scale_factor().physical_to_logical(y),
                )
                .await?;
        }
        Ok(())
    }
}

impl WindowNative {
    /// gtk_window_parse_geometry on a bound window, awaiting the native hints and move.
    pub async fn parse_geometry(&self, text: &str) -> Result<bool, WindowNativeError> {
        self.current()?;
        let Some(plan) = self.0.owner.plan_geometry(text)? else {
            return Ok(false);
        };
        self.apply_geometry_plan(plan).await?;
        Ok(true)
    }

    /// Writes the planned hints, then moves the window; CenterAlways keeps policy placement.
    async fn apply_geometry_plan(&self, plan: WindowGeometryPlan) -> Result<(), WindowNativeError> {
        self.current()?;
        self.set_geometry_hints(plan.hints).await?;
        if let Some((x, y)) = plan.position {
            if self.0.owner.get_position_policy() == WindowPosition::CenterAlways {
                self.reconcile_placement().await?;
            } else {
                self.0
                    .native
                    .move_window(f64::from(x), f64::from(y))
                    .await?;
            }
        }
        Ok(())
    }

    /// Drives CenterAlways reconciliation after native Configure events on the given context;
    /// replacing the context cancels its queued placement.
    pub fn set_placement_context(
        &self,
        context: Option<crate::context::MainContext>,
    ) -> Result<(), WindowNativeError> {
        self.current()?;
        let old_context = self.0.placement_context.replace(context);
        if let (Some(context), Some(task)) = (old_context, self.0.placement_task.take()) {
            context.cancel(task);
        }
        self.queue_placement();
        Ok(())
    }

    fn queue_placement(&self) {
        if self.current().is_err()
            || !self.0.owner.inner.position_pending.get()
            || self.0.placement_task.get().is_some()
        {
            return;
        }
        let context = self.0.placement_context.borrow().clone();
        let Some(context) = context else { return };
        let Ok(job) = WindowPlacementJob::capture(self) else {
            return;
        };
        let weak = Rc::downgrade(&self.0);
        let task = context.spawn_local(async move {
            let result = job.run().await;
            if let Some(owner) = weak.upgrade() {
                owner.placement_task.set(None);
                if result.is_ok() {
                    owner.owner.inner.position_pending.set(false);
                }
            }
        });
        self.0.placement_task.set(Some(task));
    }

    pub async fn reconcile_placement(&self) -> Result<(), WindowNativeError> {
        let context = self.0.placement_context.borrow().clone();
        if let (Some(context), Some(task)) = (context, self.0.placement_task.take()) {
            context.cancel(task);
        }
        if self.0.physical_bounds.get().is_some() {
            self.reconcile_physical_bounds().await?;
        } else {
            WindowPlacementJob::capture(self)?.run().await?;
        }
        self.0.owner.inner.position_pending.set(false);
        Ok(())
    }

    pub fn set_default_size(&self, width: i32, height: i32) -> Result<(), WindowNativeError> {
        self.current()?;
        self.0.owner.set_default_size(width, height)?;
        Ok(())
    }

    // gtk_widget_map after a re-realize (set_screen, set_titlebar): no activation.
    async fn remap(&self) -> Result<(), WindowNativeError> {
        self.current()?;
        self.map_shown(crate::x11::X11FocusTime::current_time(), false)
            .await
    }

    pub async fn present(&self) -> Result<(), WindowNativeError> {
        self.present_with_time(crate::x11::X11FocusTime::current_time())
            .await
    }

    /// gtk_window_present_with_time: a hidden window is only shown (its map carries the time);
    /// a shown one, once any pending map finished, is mapped if needed, raised and activated.
    pub async fn present_with_time(
        &self,
        time: crate::x11::X11FocusTime,
    ) -> Result<(), WindowNativeError> {
        self.current()?;
        self.owned_presentation_settled().await;
        self.current()?;
        let owner = &self.0.owner;
        if !owner.widget().is_visible() {
            self.0.show_time.set(Some(time));
            let shown = owner.widget().show();
            self.0.show_time.set(None);
            shown.map_err(WindowError::from)?;
            if owner.widget().get_mapped() || !owner.widget().is_visible() {
                return Ok(());
            }
            return self.map_shown(time, false).await;
        }
        if !owner.widget().get_mapped() {
            return self.map_shown(time, true).await;
        }
        // A shown, mapped window: gdk_window_show (raise) then gdk_window_focus, nothing else.
        self.0.native.raise().await?;
        self.activate_native(time).await
    }

    /// gdk_window_focus: _NET_ACTIVE_WINDOW when the WM supports it, else raise and set the
    /// input focus directly.
    async fn activate_native(
        &self,
        time: crate::x11::X11FocusTime,
    ) -> Result<(), WindowNativeError> {
        if !self.0.native.request_activation(time).await? {
            self.0.native.focus(time).await?;
        }
        Ok(())
    }

    /// GTK's map order: initial size, title and WM hints, icons, placement, map and raise. Only
    /// a present of a shown window activates, focusing directly when the WM cannot activate.
    async fn map_shown(
        &self,
        time: crate::x11::X11FocusTime,
        activate: bool,
    ) -> Result<(), WindowNativeError> {
        let owner = &self.0.owner;
        let attributes = self.0.native.attributes().await?;
        let unmapped = attributes.map_state == crate::x11::X11WindowMapState::Unmapped;
        if self.0.physical_bounds.get().is_some() {
            self.reconcile_physical_bounds().await?;
        } else if !self.0.initial_size_applied.get() && unmapped {
            let defaults = owner.default_size();
            let geometry = self.0.native.get_geometry().await?;
            let width = if defaults.width > 0 {
                f64::from(defaults.width)
            } else {
                geometry.width
            };
            let height = if defaults.height > 0 {
                f64::from(defaults.height)
            } else {
                geometry.height
            };
            self.0.native.resize(width, height).await?;
        }
        let title = owner.title();
        self.0
            .native
            .set_title(title.as_deref().unwrap_or(""))
            .await?;
        self.0.native.set_accept_focus(owner.accept_focus()).await?;
        self.0.native.set_deletable(owner.deletable()).await?;
        if !owner.resizable() && !self.0.forced_size.get() {
            let previous = self.0.native.normal_size_hints().await?;
            let geometry = self.0.native.get_geometry().await?.native.geometry;
            let dimensions =
                PixelDimensions::new(u32::from(geometry.width), u32::from(geometry.height))
                    .map_err(WindowError::from)?;
            self.0
                .native
                .apply_normal_size_hints(crate::x11::X11NormalSizeHints::fixed(dimensions))
                .await?;
            *self.0.resize_restore.borrow_mut() = Some(previous);
            self.0.forced_size.set(true);
        }
        let focus_on_map = owner.get_focus_on_map();
        self.0.native.set_focus_on_map(focus_on_map).await?;
        if time.value() != 0 && focus_on_map {
            self.0.native.set_user_time(time).await?;
        }
        self.synchronize_icons()
            .await
            .map_err(|_| WindowNativeError::Rejected)?;
        if !self.0.initial_position_applied.get()
            || owner.inner.position_pending.get()
            || owner.get_position_policy() == WindowPosition::CenterAlways
        {
            self.reconcile_placement().await?;
        }
        owner
            .widget()
            .sync_window_background_from_css(&self.0.native);
        let current_alloc = owner.widget().allocation();
        if current_alloc.width <= 0 || current_alloc.height <= 0 {
            if let Ok(geometry) = self.0.native.get_geometry().await {
                let w = geometry.width.round() as i32;
                let h = geometry.height.round() as i32;
                if w > 0 && h > 0 {
                    let rect = crate::geometry::GdkRectangle {
                        x: 0,
                        y: 0,
                        width: w,
                        height: h,
                    };
                    let _ = owner.widget().size_allocate_with_baseline(rect, -1);
                }
            }
        }
        owner.widget().map().await?;
        self.0.initial_size_applied.set(true);
        self.synchronize_modal_grab()?;
        // A map handler may have hidden the window again (gtk_window_hide unmaps at once).
        if !owner.widget().get_mapped() {
            return Ok(());
        }
        // Paint and present the initial frame immediately on map so the compositor never
        // fades in an unpainted or black window/child widget.
        self.0.native.mark_tree_full_damage();
        let _ = self.0.native.process_updates(true).await;
        self.0.native.raise().await?;
        if !activate || (!focus_on_map && unmapped) {
            return Ok(());
        }
        // Without _NET_ACTIVE_WINDOW support GTK sets the input focus directly.
        self.activate_native(time).await
    }

    /// Unmapped windows are flagged iconic and map iconic; mapped ones ask the WM to iconify.
    pub async fn iconify(&self) -> Result<(), WindowNativeError> {
        self.current()?;
        self.0.native.iconify().await?;
        Ok(())
    }

    /// gtk_window_deiconify is gdk_window_deiconify: a mapped window is shown again, a
    /// withdrawn one only loses its iconified flag (the widget is not shown).
    pub async fn deiconify(&self) -> Result<(), WindowNativeError> {
        self.current()?;
        self.0.native.deiconify().await?;
        Ok(())
    }

    pub async fn reshow_with_initial_size(&self) -> Result<(), WindowNativeError> {
        self.current()?;
        self.0.owner.widget().unmap().await?;
        self.0.initial_size_applied.set(false);
        // gtk_window_reshow_with_initial_size hides and shows again: a map, no activation (a
        // present of a hidden window only shows it).
        let time = crate::x11::X11FocusTime::current_time();
        if !self.0.owner.widget().is_visible() {
            return self.present_with_time(time).await;
        }
        self.map_shown(time, false).await
    }

    pub async fn set_property(
        &self,
        name: &str,
        value: WindowNativeValue,
    ) -> Result<(), WindowNativeError> {
        use WindowNativeValue as V;
        match (name, value) {
            ("title", V::Text(value)) => self.set_title(value.as_deref()).await?,
            ("accept-focus", V::Boolean(value)) => self.set_accept_focus(value).await?,
            ("deletable", V::Boolean(value)) => self.set_deletable(value).await?,
            ("resizable", V::Boolean(value)) => self.set_resizable(value).await?,
            ("decorated", V::Boolean(value)) => self.set_decorated(value).await?,
            ("modal", V::Boolean(value)) => self.set_modal(value).await?,
            ("role", V::Text(value)) => self.set_role(value.as_deref()).await?,
            ("opacity", V::Number(value)) => self.set_opacity(value).await?,
            ("urgency-hint", V::Boolean(value)) => self.set_urgency_hint(value).await?,
            ("type-hint", V::TypeHint(value)) => self.set_type_hint(value).await?,
            ("skip-taskbar-hint", V::Boolean(value)) => self.set_skip_taskbar_hint(value).await?,
            ("skip-pager-hint", V::Boolean(value)) => self.set_skip_pager_hint(value).await?,
            ("icon", V::Image(value)) => self.set_icon(value).await?,
            ("icon-name", V::Text(value)) => self.set_icon_name(value.as_deref()).await?,
            ("gravity", V::Gravity(value)) => self.set_gravity(value).await?,
            ("focus-on-map", V::Boolean(value)) => self.set_focus_on_map(value).await?,
            ("hide-titlebar-when-maximized", V::Boolean(value)) => {
                self.set_hide_titlebar_when_maximized(value).await?
            }
            ("startup-id", V::Text(value)) => self.set_startup_id(value.as_deref()).await?,
            ("default-width", V::Integer(value)) => {
                self.current()?;
                self.0.owner.set_default_width(value)?
            }
            ("default-height", V::Integer(value)) => {
                self.current()?;
                self.0.owner.set_default_height(value)?
            }
            _ => return Err(WindowNativeError::WrongProperty),
        }
        Ok(())
    }

    pub async fn property(&self, name: &str) -> Result<WindowNativeValue, WindowNativeError> {
        use WindowNativeValue as V;
        self.current()?;
        let owner = &self.0.owner;
        Ok(match name {
            "title" => V::Text(owner.title().map(|title| title.to_string())),
            "accept-focus" => V::Boolean(self.0.native.get_accept_focus().await?),
            "deletable" => V::Boolean(self.0.native.deletable().await?),
            "resizable" => V::Boolean(owner.resizable()),
            "decorated" => V::Boolean(self.get_decorated().await?),
            "modal" => V::Boolean(self.get_modal().await?),
            "role" => V::Text(self.get_role().await?),
            "opacity" => V::Number(self.get_opacity().await?),
            "urgency-hint" => V::Boolean(self.get_urgency_hint().await?),
            "type-hint" => V::TypeHint(self.get_type_hint().await?),
            "skip-taskbar-hint" => V::Boolean(self.get_skip_taskbar_hint().await?),
            "skip-pager-hint" => V::Boolean(self.get_skip_pager_hint().await?),
            "default-width" => V::Integer(owner.default_size().width),
            "default-height" => V::Integer(owner.default_size().height),
            "is-active" => V::Boolean(self.is_active().await?),
            "is-maximized" => V::Boolean(self.is_maximized().await?),
            "has-toplevel-focus" => V::Boolean(self.has_toplevel_focus().await?),
            "icon" => V::Image(owner.get_icon()),
            "gravity" => V::Gravity(owner.get_gravity()),
            "focus-on-map" => V::Boolean(owner.get_focus_on_map()),
            "hide-titlebar-when-maximized" => V::Boolean(owner.get_hide_titlebar_when_maximized()),
            "has-resize-grip" | "resize-grip-visible" => V::Boolean(false),
            "icon-name" => V::Text(owner.get_icon_name().map(|name| name.to_string())),
            _ => return Err(WindowNativeError::WrongProperty),
        })
    }

    fn retire_modal_grab(&self) {
        let group = self.0.modal_group.borrow_mut().take();
        if let Some((group, token)) = group {
            group.remove_owned_grab(token);
        }
    }

    /// Holds a group grab while a modal window is visible and mapped; otherwise releases it.
    fn synchronize_modal_grab(&self) -> Result<(), WindowNativeError> {
        let widget = self.0.owner.widget();
        if !self.0.modal_requested.get()
            || widget.is_destroyed()
            || !widget.is_visible()
            || !widget.get_mapped()
        {
            self.retire_modal_grab();
            return Ok(());
        }
        let group = self.0.owner.get_group();
        if self
            .0
            .modal_group
            .borrow()
            .as_ref()
            .is_some_and(|(current, token)| {
                current.same_group(&group) && current.has_owned_grab(*token)
            })
        {
            return Ok(());
        }
        self.retire_modal_grab();
        if let Some(token) = group
            .add_owned_grab(&OwnedWidget::new(self.0.owner.clone()))
            .map_err(WindowNativeError::Group)?
        {
            *self.0.modal_group.borrow_mut() = Some((group, token));
        }
        Ok(())
    }
}

const WINDOW_ICON_FALLBACK_SIZE: u32 = 48;

#[derive(Clone)]
pub(crate) enum WindowIconSource {
    Default,
    Pixels(Vec<Arc<crate::image::ImagePixels>>),
    Name(Arc<str>),
}

#[derive(Debug)]
pub enum WindowIconError {
    Native(WindowNativeError),
    Theme(crate::icon_theme::IconThemeError),
    Image(crate::image::ImageError),
    InvalidName,
}

impl fmt::Display for WindowIconError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "window icon: {self:?}")
    }
}

impl std::error::Error for WindowIconError {}

impl From<WindowNativeError> for WindowIconError {
    fn from(error: WindowNativeError) -> Self {
        Self::Native(error)
    }
}

/// gdk_pixbuf_new_from_file for icons: every registered loader format (PNG, GdkPixdata, JPEG,
/// GIF first frame, XPM, SVG); a failure leaves the current icon unchanged.
pub(crate) fn load_window_icon_file(
    path: &std::path::Path,
) -> Result<Arc<crate::image::ImagePixels>, WindowIconError> {
    crate::image::load_image_file_pixels(path, crate::png::PngDecodeOptions::pixbuf())
        .map_err(WindowIconError::Image)
}

impl WindowIconSource {
    /// Loads every themed size of a named icon; Default yields no images of its own.
    pub(crate) fn images(
        &self,
        theme: &crate::icon_theme::IconTheme,
    ) -> Result<Vec<Arc<crate::image::ImagePixels>>, WindowIconError> {
        match self {
            Self::Default => Ok(Vec::new()),
            Self::Pixels(images) => Ok(images.clone()),
            Self::Name(name) => {
                if name.contains('\0') {
                    return Err(WindowIconError::InvalidName);
                }
                // GTK stores an empty name; it names no theme icon, so the list stays empty.
                if name.is_empty() {
                    return Ok(Vec::new());
                }
                let mut sizes = theme.get_icon_sizes(name);
                sizes.sort_unstable();
                sizes.dedup();
                sizes
                    .into_iter()
                    .map(|size| {
                        let size = if size <= 0 {
                            WINDOW_ICON_FALLBACK_SIZE
                        } else {
                            size as u32
                        };
                        theme
                            .load_icon(name, size, crate::icon_theme::IconLookupFlags::default())
                            .map_err(WindowIconError::Theme)
                    })
                    .collect()
            }
        }
    }
}

impl Window {
    pub fn get_icon(&self) -> Option<Arc<crate::image::ImagePixels>> {
        self.get_icon_list().first().cloned()
    }

    pub fn get_icon_list(&self) -> Vec<Arc<crate::image::ImagePixels>> {
        match &*self.inner.icon_source.borrow() {
            WindowIconSource::Pixels(images) => images.clone(),
            _ => Vec::new(),
        }
    }

    pub fn get_icon_name(&self) -> Option<Arc<str>> {
        match &*self.inner.icon_source.borrow() {
            WindowIconSource::Name(name) => Some(name.clone()),
            _ => None,
        }
    }

    /// Images for the given source, resolving Default through the environment's default icon.
    fn resolve_icon_images(
        &self,
        source: &WindowIconSource,
    ) -> Result<Vec<Arc<crate::image::ImagePixels>>, WindowIconError> {
        let environment = self.environment();
        let theme = environment.icon_theme();
        match source {
            WindowIconSource::Default => environment.default_icon_source().images(&theme),
            source => source.images(&theme),
        }
    }

    fn commit_icon_source(&self, source: WindowIconSource) {
        // gtk_window_set_icon_list compares GList pointers and set_icon builds a new list, so
        // every non-empty image list notifies icon, even with the same images.
        let changed = match (&*self.inner.icon_source.borrow(), &source) {
            (WindowIconSource::Default, WindowIconSource::Default) => false,
            (WindowIconSource::Name(old), WindowIconSource::Name(new)) => old != new,
            _ => true,
        };
        if changed {
            let named = matches!(source, WindowIconSource::Name(_))
                || (matches!(source, WindowIconSource::Default)
                    && matches!(*self.inner.icon_source.borrow(), WindowIconSource::Name(_)));
            self.inner.icon_source.replace(source);
            if named {
                // gtk_window_set_icon_name notifies icon-name in update_themed_icon and again
                // after it; gtk_window_set_icon_list notifies icon alone.
                self.notify_property("icon-name");
                self.notify_property("icon-name");
            } else {
                self.notify_property("icon");
            }
        }
    }

    /// The live native adapter while the body is bound to a native window.
    pub fn native_adapter(&self) -> Option<WindowNative> {
        self.inner
            .native_bridge
            .borrow()
            .upgrade()
            .map(WindowNative)
    }

    fn uses_themed_icon(&self) -> bool {
        match &*self.inner.icon_source.borrow() {
            WindowIconSource::Name(_) => true,
            WindowIconSource::Default => matches!(
                self.environment().default_icon_source(),
                WindowIconSource::Name(_)
            ),
            WindowIconSource::Pixels(_) => false,
        }
    }

    pub(crate) fn inherits_default_icon(&self) -> bool {
        matches!(*self.inner.icon_source.borrow(), WindowIconSource::Default)
    }

    /// gtk_window_set_default_icon_list re-realizes the icon only of windows whose native icon
    /// already came from the default list; one realized without a default keeps none.
    pub(crate) async fn refresh_default_icon(&self) -> Result<(), WindowIconError> {
        if !self.inherits_default_icon()
            || self.widget().is_destroyed()
            || !self.inner.using_default_icon.get()
        {
            return Ok(());
        }
        let native = self.inner.native_bridge.borrow().upgrade();
        if let Some(native) = native {
            WindowNative(native).synchronize_icons().await?;
        }
        Ok(())
    }

    pub fn get_focus_on_map(&self) -> bool {
        self.inner.focus_on_map.get()
    }

    pub fn get_hide_titlebar_when_maximized(&self) -> bool {
        self.inner.hide_titlebar_when_maximized.get()
    }

    // GTK 3.14 removed corner resize grips; these deprecated APIs keep GTK 3.24's
    // false/empty/no-op behavior rather than storing a flag.
    pub fn get_has_resize_grip(&self) -> bool {
        false
    }

    pub fn resize_grip_is_visible(&self) -> bool {
        false
    }

    pub fn get_resize_grip_area(&self) -> Option<PixelRect> {
        None
    }

    pub fn set_has_resize_grip(&self, _enabled: bool) {}

    pub fn add_mnemonic(&self, keyval: u32, target: &WidgetState) -> Result<bool, WindowError> {
        let changed = self.widget().add_mnemonic_target(keyval, target)?;
        self.queue_keys_changed()?;
        Ok(changed)
    }

    pub fn remove_mnemonic(&self, keyval: u32, target: &WidgetState) -> bool {
        let changed = self.widget().remove_mnemonic_target(keyval, target);
        let _ = self.queue_keys_changed();
        changed
    }

    pub fn mnemonic_activate(&self, keyval: u32, modifiers: u32) -> Result<bool, WindowError> {
        if modifiers != self.mnemonic_modifier() {
            return Ok(false);
        }
        Ok(self.widget().activate_mnemonic_target(keyval)?)
    }

    pub fn get_gravity(&self) -> crate::gdk_window::GdkGravity {
        self.inner
            .geometry_hints
            .get()
            .gravity
            .unwrap_or(crate::gdk_window::GdkGravity::NorthWest)
    }

    /// Default size in geometry-hint units; negative axes keep natural size.
    /// gtk_window_set_default_geometry: below -1 is refused (GTK's width >= -1 guard).
    pub fn set_default_geometry(&self, width: i32, height: i32) -> Result<(), WindowNativeError> {
        if width < UNSET_WINDOW_DEFAULT_SIZE || height < UNSET_WINDOW_DEFAULT_SIZE {
            return Err(WindowNativeError::Rejected);
        }
        let hints = self.inner.geometry_hints.get();
        let (converted_width, converted_height) =
            hints.geometry_units(width.max(0), height.max(0))?;
        self.set_default_size(
            if width < 0 { -1 } else { converted_width },
            if height < 0 { -1 } else { converted_height },
        )?;
        Ok(())
    }

    async fn set_own_icon_source(&self, source: WindowIconSource) -> Result<(), WindowIconError> {
        // Terminal destroy: a destroyed window keeps its last icon and notifies nothing.
        self.live().map_err(WindowNativeError::from)?;
        let native = self.inner.native_bridge.borrow().upgrade();
        if let Some(native) = native {
            WindowNative(native).apply_icon_source(source).await?;
        } else {
            source.images(&self.environment().icon_theme())?;
            self.commit_icon_source(source);
        }
        Ok(())
    }

    pub async fn set_icon(
        &self,
        image: Option<Arc<crate::image::ImagePixels>>,
    ) -> Result<(), WindowIconError> {
        self.set_icon_list(&image.into_iter().collect::<Vec<_>>())
            .await
    }

    pub async fn set_icon_list(
        &self,
        images: &[Arc<crate::image::ImagePixels>],
    ) -> Result<(), WindowIconError> {
        self.set_own_icon_source(if images.is_empty() {
            WindowIconSource::Default
        } else {
            WindowIconSource::Pixels(images.to_vec())
        })
        .await
    }

    pub async fn set_icon_name(&self, name: Option<&str>) -> Result<(), WindowIconError> {
        self.set_own_icon_source(match name {
            None => WindowIconSource::Default,
            Some(name) => WindowIconSource::Name(Arc::from(name)),
        })
        .await
    }

    pub async fn set_icon_from_file(&self, path: &std::path::Path) -> Result<(), WindowIconError> {
        let image = load_window_icon_file(path)?;
        self.set_icon(Some(image)).await
    }

    pub fn get_application(&self) -> Option<crate::application::Application> {
        if self.widget().is_destroyed() {
            return None;
        }
        self.inner
            .application
            .borrow()
            .as_ref()
            .and_then(crate::application::WeakApplication::upgrade)
    }

    /// Moves the window between applications; the applications call back into bind/clear.
    pub fn set_application(
        &self,
        application: Option<&crate::application::Application>,
    ) -> Result<(), crate::application::ApplicationError> {
        let current = self.get_application();
        let same = match (&current, application) {
            (Some(current), Some(next)) => current.same_application(next),
            (None, None) => true,
            _ => false,
        };
        if same {
            return Ok(());
        }
        // GTK notifies application once for a move between applications.
        let _freeze = self.widget().freeze_property_notify();
        if let Some(current) = current {
            current.remove_window(self)?;
        }
        if let Some(application) = application {
            application.add_window(self)?;
        }
        Ok(())
    }

    pub(crate) fn bind_application(&self, application: &crate::application::Application) {
        if self
            .get_application()
            .is_some_and(|current| current.same_application(application))
        {
            return;
        }
        *self.inner.application.borrow_mut() = Some(application.downgrade());
        self.notify_property("application");
        self.widget().notify_action_groups_changed();
    }

    pub(crate) fn clear_application_if(&self, application: &crate::application::WeakApplication) {
        let matches = self
            .inner
            .application
            .borrow()
            .as_ref()
            .is_some_and(|current| current.same_weak(application));
        if matches {
            self.clear_application();
        }
    }

    pub(crate) fn clear_application_inner(
        &self,
        application: &crate::application::ApplicationInner,
    ) {
        let matches = self
            .inner
            .application
            .borrow()
            .as_ref()
            .is_some_and(|current| current.points_to(application));
        if matches {
            self.clear_application();
        }
    }

    fn clear_application(&self) {
        let retired = self.inner.application.borrow_mut().take();
        drop(retired);
        self.notify_property("application");
        self.widget().notify_action_groups_changed();
    }
}

impl WindowNative {
    /// While realized, a themed icon (own or inherited default name) follows icon theme
    /// changes: icon is notified and the native icon list is reloaded synchronously, as in GTK.
    fn connect_icon_theme(&self) {
        let theme = self.0.owner.environment().icon_theme();
        let weak = Rc::downgrade(&self.0);
        let handler = theme.connect_changed(move |_| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let adapter = WindowNative(inner);
            if !adapter.0.owner.uses_themed_icon() || adapter.current().is_err() {
                return;
            }
            adapter.0.owner.notify_property("icon");
            let worker = adapter.0.native.native_display().worker();
            let _ = worker.wait_native(adapter.synchronize_icons());
        });
        self.0.icon_theme_handler.replace(Some((theme, handler)));
    }

    async fn synchronize_icons(&self) -> Result<(), WindowIconError> {
        self.current()?;
        let source = self.0.owner.inner.icon_source.borrow().clone();
        let images = self.0.owner.resolve_icon_images(&source)?;
        self.0
            .native
            .set_icon_list(&images)
            .await
            .map_err(WindowNativeError::from)?;
        self.record_default_icon_use(&source, &images);
        Ok(())
    }

    fn record_default_icon_use(
        &self,
        source: &WindowIconSource,
        images: &[Arc<crate::image::ImagePixels>],
    ) {
        let using = matches!(source, WindowIconSource::Default) && !images.is_empty();
        self.0.owner.inner.using_default_icon.set(using);
    }

    async fn apply_icon_source(&self, source: WindowIconSource) -> Result<(), WindowNativeError> {
        self.current()?;
        let images = self
            .0
            .owner
            .resolve_icon_images(&source)
            .map_err(|_| WindowNativeError::Rejected)?;
        self.0.native.set_icon_list(&images).await?;
        self.record_default_icon_use(&source, &images);
        self.0.owner.commit_icon_source(source);
        Ok(())
    }

    pub async fn set_icon_name(&self, name: Option<&str>) -> Result<(), WindowNativeError> {
        self.apply_icon_source(match name {
            Some(name) => WindowIconSource::Name(Arc::from(name)),
            None => WindowIconSource::Default,
        })
        .await
    }

    pub async fn set_focus_on_map(&self, enabled: bool) -> Result<(), WindowNativeError> {
        self.current()?;
        self.0.native.set_focus_on_map(enabled).await?;
        let owner = &self.0.owner;
        if owner.inner.focus_on_map.replace(enabled) != enabled {
            owner.notify_property("focus-on-map");
            self.notify_native("focus-on-map", WindowNativeValue::Boolean(enabled))?;
        }
        Ok(())
    }

    pub async fn set_hide_titlebar_when_maximized(
        &self,
        enabled: bool,
    ) -> Result<(), WindowNativeError> {
        self.current()?;
        self.0
            .native
            .set_hide_titlebar_when_maximized(enabled)
            .await?;
        let owner = &self.0.owner;
        let changed = owner.inner.hide_titlebar_when_maximized.replace(enabled) != enabled;
        if changed {
            owner.update_titlebar()?;
            owner.notify_property("hide-titlebar-when-maximized");
        }
        self.queue_chrome();
        if changed {
            self.notify_native(
                "hide-titlebar-when-maximized",
                WindowNativeValue::Boolean(enabled),
            )?;
        }
        Ok(())
    }

    pub async fn set_geometry_hints(
        &self,
        hints: crate::gdk_window::GdkGeometryHints,
    ) -> Result<(), WindowNativeError> {
        self.current()?;
        let gravity = hints
            .gravity
            .unwrap_or(crate::gdk_window::GdkGravity::NorthWest);
        let changed = self.0.owner.get_gravity() != gravity;
        self.0.native.set_geometry_hints(hints).await?;
        self.0.owner.inner.geometry_hints.set(hints);
        // GTK constrains its own configure request to the hints (gtk_window_constrain_size),
        // mapped or withdrawn, whether or not a window manager honours WM_NORMAL_HINTS.
        if self.0.physical_bounds.get().is_none() {
            let geometry = self.0.native.get_geometry().await?;
            let current = (
                geometry.width.round() as i32,
                geometry.height.round() as i32,
            );
            let constrained = hints.constrain_size(current.0, current.1)?;
            if constrained != current && constrained.0 > 0 && constrained.1 > 0 {
                self.0
                    .native
                    .resize(f64::from(constrained.0), f64::from(constrained.1))
                    .await?;
            }
        }
        if changed {
            self.0.owner.notify_property("gravity");
            self.notify_native("gravity", WindowNativeValue::Gravity(gravity))?;
        }
        Ok(())
    }

    pub async fn set_gravity(
        &self,
        gravity: crate::gdk_window::GdkGravity,
    ) -> Result<(), WindowNativeError> {
        let mut hints = self.0.owner.inner.geometry_hints.get();
        hints.gravity = Some(gravity);
        self.set_geometry_hints(hints).await
    }

    /// gtk_window_resize_to_geometry has done nothing since GTK 3.20 beyond its argument guards:
    /// the window keeps its size whatever the geometry hints.
    pub async fn resize_to_geometry(
        &self,
        width: i32,
        height: i32,
    ) -> Result<(), WindowNativeError> {
        self.current()?;
        if width <= 0 || height <= 0 {
            return Err(WindowNativeError::Rejected);
        }
        Ok(())
    }

    /// Requests fullscreen on one valid monitor of this window's own screen.
    pub async fn fullscreen_on_monitor(
        &self,
        screen: &crate::gdk_desktop::GdkNativeScreen,
        index: usize,
    ) -> Result<(), WindowNativeError> {
        self.current()?;
        if screen.get_display() != self.0.screen.get_display()
            || screen.get_root_window() != self.0.screen.get_root_window()
        {
            return Err(WindowNativeError::WrongProperty);
        }
        if !screen
            .get_monitor(index)
            .is_some_and(|monitor| monitor.is_valid())
        {
            return Err(WindowNativeError::WrongProperty);
        }
        self.0.native.fullscreen_on_monitor(screen, index).await?;
        self.0.owner.inner.fullscreen_monitor.set(Some(index));
        Ok(())
    }
}

impl PartialEq for WindowNativeValue {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Boolean(a), Self::Boolean(b)) => a == b,
            (Self::Integer(a), Self::Integer(b)) => a == b,
            (Self::Number(a), Self::Number(b)) => a == b,
            (Self::Text(a), Self::Text(b)) => a == b,
            (Self::TypeHint(a), Self::TypeHint(b)) => a == b,
            (Self::Gravity(a), Self::Gravity(b)) => a == b,
            (Self::Image(None), Self::Image(None)) => true,
            (Self::Image(Some(a)), Self::Image(Some(b))) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

const WINDOW_STARTUP_TIME_MARKER: &str = "_TIME";
const WINDOW_STARTUP_DECIMAL_RADIX: u32 = 10;
const WINDOW_STARTUP_OCTAL_RADIX: u32 = 8;
const WINDOW_STARTUP_HEX_RADIX: u32 = 16;

/// The strtoul-style timestamp after the last _TIME marker, or zero when absent or malformed.
fn startup_timestamp(identifier: Option<&str>) -> u32 {
    let Some(identifier) = identifier else {
        return 0;
    };
    let Some(marker) = identifier.rfind(WINDOW_STARTUP_TIME_MARKER) else {
        return 0;
    };
    let bytes = identifier[marker + WINDOW_STARTUP_TIME_MARKER.len()..].as_bytes();
    let mut index = 0;
    while bytes.get(index).is_some_and(u8::is_ascii_whitespace) {
        index += 1;
    }
    let negative = bytes.get(index) == Some(&b'-');
    if negative || bytes.get(index) == Some(&b'+') {
        index += 1;
    }
    let radix = if bytes.get(index) == Some(&b'0') {
        if matches!(bytes.get(index + 1), Some(b'x' | b'X'))
            && bytes.get(index + 2).is_some_and(u8::is_ascii_hexdigit)
        {
            index += 2;
            WINDOW_STARTUP_HEX_RADIX
        } else {
            WINDOW_STARTUP_OCTAL_RADIX
        }
    } else {
        WINDOW_STARTUP_DECIMAL_RADIX
    };
    let first = index;
    let mut value = 0_u64;
    while let Some(digit) = bytes
        .get(index)
        .and_then(|byte| char::from(*byte).to_digit(radix))
    {
        let Some(next) = value
            .checked_mul(u64::from(radix))
            .and_then(|value| value.checked_add(u64::from(digit)))
        else {
            return 0;
        };
        value = next;
        index += 1;
    }
    if index == first {
        return 0;
    }
    if negative {
        value = value.wrapping_neg();
    }
    value as u32
}

/// Startup work around one map: server decorations and user time before mapping, startup
/// notification completion after it.
pub(crate) struct WindowStartupMap {
    adapter: WindowNative,
    identifier: Option<Arc<str>>,
}

impl WindowStartupMap {
    fn capture(adapter: &WindowNative) -> Self {
        Self {
            adapter: adapter.clone(),
            identifier: adapter.0.owner.inner.startup_id.borrow().clone(),
        }
    }

    async fn prepare_decorations(&self) -> Result<(), WindowNativeError> {
        let owner = &self.adapter.0.owner;
        let decorated = owner.get_decorated() && owner.snapshot().titlebar.is_none();
        self.adapter.0.native.set_decorated(decorated).await?;
        Ok(())
    }

    async fn prepare(&self) -> Result<(), WindowNativeError> {
        let timestamp = startup_timestamp(self.identifier.as_deref());
        if timestamp != 0 {
            let time = crate::x11::X11FocusTime::timestamp(timestamp)
                .map_err(crate::gdk_window::GdkWindowError::Native)?;
            self.adapter.0.native.set_user_time(time).await?;
        }
        Ok(())
    }

    /// Publishes the startup id and completes startup notification; consume clears the stored
    /// id after the initial map.
    async fn notify_mapped(&self, consume: bool) -> Result<(), WindowNativeError> {
        self.adapter.current()?;
        let owner = &self.adapter.0.owner;
        if !owner.environment().auto_startup_notification()
            || (consume && owner.get_window_type() == WindowType::Popup)
        {
            return Ok(());
        }
        let identifier = self.identifier.as_deref();
        if identifier.is_none_or(|id| !id.starts_with(WINDOW_STARTUP_TIME_MARKER)) {
            self.adapter.0.native.set_startup_id(identifier).await?;
            let display = &self.adapter.0.display;
            match identifier {
                Some(identifier) => {
                    display
                        .notify_startup_complete(identifier)
                        .await
                        .map_err(WindowNativeError::Desktop)?;
                }
                None => {
                    display
                        .complete_initial_startup()
                        .await
                        .map_err(WindowNativeError::Desktop)?;
                }
            }
        }
        if consume && self.identifier.is_some() {
            owner.inner.startup_id.borrow_mut().take();
        }
        Ok(())
    }

    pub(crate) async fn complete(self) -> Result<(), crate::widget::WidgetNativeError> {
        Ok(self.notify_mapped(true).await?)
    }
}

impl Window {
    pub(crate) async fn prepare_startup_map(
        &self,
    ) -> Result<Option<WindowStartupMap>, crate::widget::WidgetNativeError> {
        let adapter = self
            .inner
            .native_bridge
            .borrow()
            .upgrade()
            .map(WindowNative);
        let Some(adapter) = adapter else {
            return Ok(None);
        };
        let job = WindowStartupMap::capture(&adapter);
        let prepared = async {
            adapter.current()?;
            job.prepare_decorations().await?;
            job.prepare().await
        }
        .await;
        prepared?;
        Ok(Some(job))
    }

    /// Stores the startup id; realized windows also publish user time, presenting for _TIME ids
    /// or completing notification when mapped. The notification follows even if native work fails.
    pub async fn set_startup_id(&self, value: Option<&str>) -> Result<(), WindowNativeError> {
        if value.is_some_and(|id| id.is_empty() || id.contains('\0')) {
            return Err(WindowError::InvalidBounds.into());
        }
        let identifier = value.map(Arc::<str>::from);
        *self.inner.startup_id.borrow_mut() = identifier.clone();
        let adapter = self
            .inner
            .native_bridge
            .borrow()
            .upgrade()
            .map(WindowNative);
        // gtk_window_set_startup_id emits no notify for the write-only startup-id.
        match adapter.filter(|_| self.widget().get_realized()) {
            Some(adapter) => self.publish_startup_id(&adapter, identifier).await,
            None => Ok(()),
        }
    }

    async fn publish_startup_id(
        &self,
        adapter: &WindowNative,
        identifier: Option<Arc<str>>,
    ) -> Result<(), WindowNativeError> {
        adapter.current()?;
        let job = WindowStartupMap::capture(adapter);
        job.prepare().await?;
        if identifier
            .as_deref()
            .is_some_and(|id| id.starts_with(WINDOW_STARTUP_TIME_MARKER))
        {
            let timestamp = startup_timestamp(identifier.as_deref());
            let time = if timestamp == 0 {
                crate::x11::X11FocusTime::current_time()
            } else {
                crate::x11::X11FocusTime::timestamp(timestamp)
                    .map_err(crate::gdk_window::GdkWindowError::Native)?
            };
            adapter.present_with_time(time).await
        } else if self.widget().get_mapped() && self.environment().auto_startup_notification() {
            job.notify_mapped(false).await
        } else {
            Ok(())
        }
    }

    pub async fn set_property_async(
        &self,
        name: &str,
        value: WindowPropertyValue,
    ) -> Result<(), WindowNativeError> {
        match (name, value) {
            ("decorated", WindowPropertyValue::Bool(value)) => self.set_decorated(value).await,
            ("startup-id", WindowPropertyValue::Text(value)) => {
                self.set_startup_id(value.as_deref()).await
            }
            (name, value) => self.set_property(name, value).map_err(|error| match error {
                WindowPropertyError::Window(error) => WindowNativeError::Window(error),
                _ => WindowNativeError::WrongProperty,
            }),
        }
    }

    /// gtk_window_set_decorated: commits the flag, queues the native decoration request, then
    /// updates window buttons and titlebar visibility, queues a resize and notifies decorated.
    pub fn request_decorated(&self, value: bool) -> Result<(), WindowError> {
        self.live()?;
        if self.get_decorated() == value {
            return Ok(());
        }
        self.commit(WindowChangeKind::Decorated, |snapshot| {
            snapshot.decorated = value
        });
        let adapter = self
            .inner
            .native_bridge
            .borrow()
            .upgrade()
            .map(WindowNative);
        if let Some(adapter) = &adapter {
            adapter.queue_chrome();
        }
        self.update_titlebar()?;
        self.notify_property("decorated");
        Ok(())
    }

    /// The one titlebar policy: shown while decorated, not fullscreen and not maximized with
    /// hide-titlebar-when-maximized; window states come from window-state events.
    pub fn titlebar_policy_visible(&self) -> bool {
        self.get_decorated()
            && !self.inner.fullscreen.get()
            && !(self.inner.maximized.get() && self.get_hide_titlebar_when_maximized())
    }

    pub fn is_fullscreen(&self) -> bool {
        self.inner.fullscreen.get()
    }

    // GTK update_window_buttons plus titlebar child visibility, then a resize; every decorated,
    // titlebar, window-state and hide-titlebar change runs through here.
    fn update_titlebar(&self) -> Result<(), WindowError> {
        let snapshot = self.snapshot();
        if let Some(titlebar) = snapshot.titlebar.as_ref() {
            if let Some(header) = titlebar.object.downcast_ref::<HeaderBar>() {
                header
                    .update_window_buttons()
                    .map_err(|error| match error {
                        HeaderBarError::Widget(error) => WindowError::Widget(error),
                        _ => WindowError::MissingHeaderBar,
                    })?;
            }
            let visible = self.titlebar_policy_visible();
            if titlebar.widget.is_child_visible() != visible {
                titlebar.widget.set_child_visible(visible)?;
            }
        }
        self.widget().queue_resize()?;
        Ok(())
    }

    pub fn get_decorated(&self) -> bool {
        self.snapshot().decorated
    }

    /// Commits the policy before native work. A custom titlebar keeps its child identity but is
    /// hidden while fullscreen, or maximized with hide-titlebar-when-maximized.
    pub async fn set_decorated(&self, value: bool) -> Result<(), WindowNativeError> {
        // Terminal destroy: a destroyed window keeps its last decoration policy.
        self.live().map_err(WindowNativeError::from)?;
        if self.get_decorated() == value {
            return Ok(());
        }
        self.commit(WindowChangeKind::Decorated, |snapshot| {
            snapshot.decorated = value
        });
        let adapter = self
            .inner
            .native_bridge
            .borrow()
            .upgrade()
            .map(WindowNative);
        let result = self.apply_decorated(adapter.as_ref(), value).await;
        if !self.widget().is_destroyed() {
            self.notify_property("decorated");
        }
        if let Some(adapter) = &adapter {
            adapter.queue_chrome();
        }
        result
    }

    // Client-decorated windows ask the server for no decorations, as gdk_window_set_decorations
    // (window, 0) does in GTK; the titlebar then follows the shared policy.
    async fn apply_decorated(
        &self,
        adapter: Option<&WindowNative>,
        value: bool,
    ) -> Result<(), WindowNativeError> {
        if let Some(adapter) = adapter {
            let server = value && !self.snapshot().client_decorations_requested();
            adapter.set_decorated(server).await?;
        }
        Ok(self.update_titlebar()?)
    }
}

/// Application-owned modal and visibility policy, reconciled by a task on the decoration context.
#[derive(Default)]
struct WindowOwnedPresentation {
    enabled: Cell<bool>,
    modal: Cell<Option<bool>>,
    pending: Cell<bool>,
    task: Cell<Option<crate::context::TaskId>>,
    running: Cell<bool>,
    /// A show or hide reconcile that outran the synchronous bound and finishes on the context.
    resuming: Cell<bool>,
    /// Presents waiting for the resumed reconcile, woken when it finishes.
    settled: RefCell<Vec<std::task::Waker>>,
}

impl WindowOwnedPresentation {
    fn wake_settled(&self) {
        for waker in self.settled.take() {
            waker.wake();
        }
    }
}

impl Window {
    /// Copies the parent's modality, as GTK's chooser buttons do, through its main context.
    pub(crate) fn inherit_modality(&self, parent: &Window) -> Result<(), WindowNativeError> {
        let context = parent
            .inner
            .decoration_context
            .borrow()
            .as_ref()
            .and_then(crate::context::WeakMainContext::upgrade);
        match context {
            Some(context) => self.configure_owned_presentation(&context, parent.get_modal()),
            None => Ok(()),
        }
    }

    /// Applies a dialog MODAL flag through the parent's, else this window's, main context;
    /// without either the request is only recorded for get_modal.
    pub(crate) fn request_owned_modal(
        &self,
        parent: Option<&Window>,
        modal: bool,
    ) -> Result<(), WindowNativeError> {
        let context = parent
            .into_iter()
            .chain(std::iter::once(self))
            .find_map(|window| {
                let bound = window.inner.decoration_context.borrow();
                bound
                    .as_ref()
                    .and_then(crate::context::WeakMainContext::upgrade)
            });
        match context {
            Some(context) => self.configure_owned_presentation(&context, modal),
            None => {
                self.inner.owned_presentation.modal.set(Some(modal));
                Ok(())
            }
        }
    }

    pub(crate) fn configure_owned_presentation(
        &self,
        context: &crate::context::MainContext,
        modal: bool,
    ) -> Result<(), WindowNativeError> {
        let bound = self
            .inner
            .decoration_context
            .borrow()
            .as_ref()
            .and_then(crate::context::WeakMainContext::upgrade);
        if bound.is_none() {
            self.set_decoration_context(Some(context.clone()))?;
        }
        let policy = &self.inner.owned_presentation;
        policy.enabled.set(true);
        policy.modal.set(Some(modal));
        let adapter = self
            .inner
            .native_bridge
            .borrow()
            .upgrade()
            .map(WindowNative);
        if let Some(adapter) = adapter {
            adapter.0.modal_requested.set(modal);
            adapter.synchronize_modal_grab()?;
            adapter.queue_owned_presentation()?;
        }
        Ok(())
    }

    /// Requeues owned presentation after transient, group or visibility changes.
    fn mark_owned_presentation_changed(&self) {
        if !self.inner.owned_presentation.enabled.get() {
            return;
        }
        let adapter = self
            .inner
            .native_bridge
            .borrow()
            .upgrade()
            .map(WindowNative);
        if let Some(adapter) = adapter {
            let _ = adapter
                .synchronize_modal_grab()
                .and_then(|()| adapter.queue_owned_presentation());
        }
    }

    pub fn get_modal(&self) -> bool {
        self.inner.owned_presentation.modal.get().unwrap_or(false)
    }

    pub fn retry_owned_presentation(&self) -> Result<(), WindowNativeError> {
        let adapter = self
            .inner
            .native_bridge
            .borrow()
            .upgrade()
            .map(WindowNative);
        if let Some(adapter) = adapter {
            adapter.queue_owned_presentation()?;
        }
        Ok(())
    }
}

impl WindowNative {
    /// Schedules one owned-presentation reconcile on the decoration context; requests made while
    /// a run is queued set pending and rerun it once that run finishes.
    fn queue_owned_presentation(&self) -> Result<(), WindowNativeError> {
        let owner = &self.0.owner;
        let policy = &owner.inner.owned_presentation;
        if !policy.enabled.get() {
            return Ok(());
        }
        policy.pending.set(true);
        if policy.task.get().is_some() || policy.resuming.get() {
            return Ok(());
        }
        let context = owner
            .widget_work_context()
            .ok_or(WindowNativeError::Rejected)?;
        policy.pending.set(false);
        let adapter = Rc::downgrade(&self.0);
        let window = owner.downgrade();
        let task = context.spawn_local(async move {
            if let Some(inner) = adapter.upgrade() {
                inner.owner.inner.owned_presentation.running.set(true);
                let _ = WindowNative(inner).reconcile_owned_presentation().await;
            }
            let Some(owner) = window.upgrade() else {
                return;
            };
            let policy = &owner.inner.owned_presentation;
            policy.running.set(false);
            policy.task.set(None);
            policy.wake_settled();
            if policy.pending.get() {
                let adapter = owner.inner.native_bridge.borrow().upgrade();
                if let Some(inner) = adapter {
                    let _ = WindowNative(inner).queue_owned_presentation();
                }
            }
        });
        policy.task.set(Some(task));
        Ok(())
    }

    /// gtk_window_show/hide: the reconcile runs now, bounded, dropping an unstarted queued run;
    /// past the bound it finishes on the context (never half done), later ones run after it.
    fn reconcile_owned_presentation_now(&self) -> Result<(), WindowNativeError> {
        let owner = &self.0.owner;
        let policy = &owner.inner.owned_presentation;
        if !policy.enabled.get() {
            return Ok(());
        }
        if policy.resuming.get() {
            policy.pending.set(true);
            return Ok(());
        }
        if !policy.running.get() {
            if let Some(task) = policy.task.take() {
                if let Some(context) = owner.widget_work_context() {
                    context.cancel(task);
                }
            }
            policy.pending.set(false);
        }
        let adapter = self.clone();
        let run = Box::pin(async move { adapter.reconcile_owned_presentation().await });
        match crate::widget::drive_resumable_native_phase(run) {
            Ok(result) => result,
            Err(rest) => self.resume_owned_presentation(rest),
        }
    }

    /// Finishes a reconcile that outran the synchronous bound on the decoration context (GTK's
    /// map is synchronous, so its X map request always precedes a later present's focus).
    fn resume_owned_presentation(
        &self,
        rest: crate::widget::ResumableNativePhase<Result<(), WindowNativeError>>,
    ) -> Result<(), WindowNativeError> {
        let owner = &self.0.owner;
        let context = owner
            .widget_work_context()
            .ok_or(WindowNativeError::Rejected)?;
        owner.inner.owned_presentation.resuming.set(true);
        let window = owner.downgrade();
        context.spawn_local(async move {
            let result = rest.await;
            let Some(owner) = window.upgrade() else {
                return;
            };
            if let Err(error) = result {
                owner.inner.native_failure.replace(Some(error.into()));
            }
            let policy = &owner.inner.owned_presentation;
            policy.resuming.set(false);
            policy.wake_settled();
            if policy.pending.get() {
                let adapter = owner.inner.native_bridge.borrow().upgrade();
                if let Some(inner) = adapter {
                    let _ = WindowNative(inner).queue_owned_presentation();
                }
            }
        });
        Ok(())
    }

    /// Waits until no show or hide reconcile is still finishing on the context.
    async fn owned_presentation_settled(&self) {
        std::future::poll_fn(|context| {
            let policy = &self.0.owner.inner.owned_presentation;
            if policy.resuming.get() {
                policy.settled.borrow_mut().push(context.waker().clone());
                std::task::Poll::Pending
            } else {
                std::task::Poll::Ready(())
            }
        })
        .await;
    }

    /// Applies the owner's transient parent, modal hint and visibility to the native window.
    /// A parent on another display or screen is rejected rather than migrated.
    async fn reconcile_owned_presentation(&self) -> Result<(), WindowNativeError> {
        let owner = &self.0.owner;
        let parent_native = owner
            .transient_for()
            .and_then(|parent| parent.widget().get_window())
            .filter(|native| !native.is_destroyed());
        if let Some(parent_native) = &parent_native {
            if parent_native.get_display() != self.0.native.get_display() {
                return Err(WindowNativeError::TransientDisplayMigrationRequired);
            }
            let parent_geometry = parent_native.get_geometry().await?;
            if parent_geometry.native.root != self.0.screen.get_root_window() {
                return Err(WindowNativeError::TransientScreenMigrationRequired {
                    current: self.0.screen.get_root_window(),
                    requested: parent_geometry.native.root,
                });
            }
        }
        let observed = self.0.native.native_transient_for().await?;
        if observed
            != parent_native
                .as_ref()
                .map(|native| native.native_window().id())
        {
            self.0
                .native
                .set_transient_for(parent_native.as_ref())
                .await?;
        }
        if let Some(modal) = owner.inner.owned_presentation.modal.get() {
            if self.0.modal_hint_requested.get() != Some(modal) {
                self.set_modal(modal).await?;
            }
        }
        let visible = owner.widget().is_visible();
        let mapped = owner.widget().get_mapped();
        if visible && !mapped && owner.inner.plug_role.borrow().is_some() {
            owner.widget().map().await?;
        } else if visible && !mapped {
            let time = self
                .0
                .show_time
                .get()
                .unwrap_or_else(crate::x11::X11FocusTime::current_time);
            self.map_shown(time, false).await?;
        } else if !visible && mapped {
            owner.widget().unmap().await?;
        }
        self.synchronize_modal_grab()
    }
}

/// Coalesced decoration synchronization: one task at a time on the decoration context, with
/// requests during a run rerunning it afterwards. Handlers watch the owner and its HeaderBar.
#[derive(Default)]
struct WindowChromeQueue {
    task: Cell<Option<crate::context::TaskId>>,
    pending: Cell<bool>,
    handler: Cell<Option<HandlerId>>,
    policy_handler: Cell<Option<HandlerId>>,
    header: RefCell<Option<WindowChromeHeader>>,
}

impl WindowChromeQueue {
    /// Cancels queued work and disconnects owner and header hooks; the adapter drop calls it.
    fn release(&mut self, owner: &Window) {
        if let (Some(task), Some(context)) = (self.task.take(), owner.widget_work_context()) {
            context.cancel(task);
        }
        if let Some(handler) = self.handler.take() {
            owner.disconnect_changed(handler);
        }
        if let Some(handler) = self.policy_handler.take() {
            owner.disconnect_policy_changed(handler);
        }
        self.header.get_mut().take();
    }
}

impl Window {
    pub(crate) fn widget_work_context(&self) -> Option<crate::context::MainContext> {
        let source = self.inner.decoration_context.borrow().clone();
        source.and_then(|context| context.upgrade())
    }

    /// Moves chrome and owned-presentation work to a new context: tasks queued on the old one
    /// are cancelled and requeued. Clearing the context also forgets the decoration runtime.
    pub fn set_decoration_context(
        &self,
        context: Option<crate::context::MainContext>,
    ) -> Result<(), WindowError> {
        self.live()?;
        self.inner.decoration_runtime.borrow_mut().take();
        let retired = self
            .inner
            .decoration_context
            .replace(context.as_ref().map(crate::context::MainContext::downgrade))
            .and_then(|context| context.upgrade());
        let adapter = self
            .inner
            .native_bridge
            .borrow()
            .upgrade()
            .map(WindowNative);
        if let Some(adapter) = adapter {
            let presentation = &self.inner.owned_presentation;
            let tasks = [adapter.0.chrome.task.take(), presentation.task.take()];
            if let Some(retired) = &retired {
                for task in tasks.into_iter().flatten() {
                    retired.cancel(task);
                }
            }
            presentation.pending.set(true);
            adapter.queue_chrome();
            if context.is_some() {
                let _ = adapter.queue_owned_presentation();
            }
        }
        Ok(())
    }

    /// Whether header is the body in this window's titlebar slot.
    fn has_titlebar_header(&self, header: &HeaderBar) -> bool {
        self.snapshot().titlebar.as_ref().is_some_and(|child| {
            child
                .object
                .widget_state()
                .shares_state_with(&header.widget())
        })
    }
}

impl WindowNative {
    fn queue_chrome(&self) {
        let chrome = &self.0.chrome;
        chrome.pending.set(true);
        if chrome.task.get().is_some() {
            return;
        }
        let Some(context) = self.0.owner.widget_work_context() else {
            return;
        };
        chrome.pending.set(false);
        let weak = Rc::downgrade(&self.0);
        let task = context.spawn_local(async move {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let adapter = WindowNative(inner);
            let _ = adapter.synchronize_decorations().await;
            adapter.0.chrome.task.set(None);
            if adapter.0.chrome.pending.get() {
                adapter.queue_chrome();
            }
        });
        chrome.task.set(Some(task));
    }

    /// Requests server decorations only without a custom titlebar, then syncs HeaderBar window
    /// controls and hides the titlebar when fullscreen, or maximized if the policy asks.
    pub async fn synchronize_decorations(&self) -> Result<(), WindowNativeError> {
        let owner = &self.0.owner;
        let native = &self.0.native;
        let source = owner.snapshot();
        let requested = source.decorated;
        let server = requested && source.titlebar.is_none();
        if native.decorated().await? != server {
            native.set_decorated(server).await?;
        }
        let Some(titlebar) = source.titlebar.as_ref() else {
            self.0.chrome.header.replace(None);
            return Ok(());
        };
        match titlebar.object.downcast_ref::<HeaderBar>() {
            Some(header) => self.bind_chrome_header(header)?,
            None => drop(self.0.chrome.header.replace(None)),
        }
        Ok(owner.update_titlebar()?)
    }

    /// Callback source for header hooks: the adapter and header while it is still the titlebar.
    fn chrome_header_source(
        &self,
        header: &HeaderBar,
    ) -> impl Fn() -> Option<(WindowNative, HeaderBar)> + 'static {
        let adapter = Rc::downgrade(&self.0);
        let header = header.downgrade();
        move || {
            let adapter = WindowNative(adapter.upgrade()?);
            let header = header.upgrade()?;
            adapter
                .0
                .owner
                .has_titlebar_header(&header)
                .then_some((adapter, header))
        }
    }

    /// Routes HeaderBar changes and settings changes of the titlebar header to chrome
    /// synchronization, replacing any binding to a previous header.
    fn bind_chrome_header(&self, header: &HeaderBar) -> Result<(), WindowNativeError> {
        let bound = self
            .0
            .chrome
            .header
            .borrow()
            .as_ref()
            .and_then(|binding| binding.header.upgrade())
            .is_some_and(|old| old.widget().shares_state_with(&header.widget()));
        if bound {
            return Ok(());
        }
        self.0.chrome.header.replace(None);
        let source = self.chrome_header_source(header);
        let changed = header.connect_changed(move |_| {
            if let Some((adapter, _)) = source() {
                adapter.queue_chrome();
            }
        });
        let source = self.chrome_header_source(header);
        let settings = header.widget().connect_settings_changed(move |_| {
            if let Some((adapter, _)) = source() {
                adapter.queue_chrome();
            }
        });
        let settings = match settings {
            Ok(handler) => handler,
            Err(error) => {
                header.disconnect_changed(changed);
                return Err(WindowNativeError::Window(error.into()));
            }
        };
        self.0.chrome.header.replace(Some(WindowChromeHeader {
            header: header.downgrade(),
            changed,
            settings,
        }));
        Ok(())
    }

    /// gtk_window_set_title on a realized window: the native title follows the stored one, an
    /// unset title as an empty string. The queued write reads the title current when it runs.
    fn queue_native_title(&self) {
        let Some(context) = self.0.owner.widget_work_context() else {
            return;
        };
        let adapter = Rc::downgrade(&self.0);
        let _ = context.spawn_local(async move {
            let Some(adapter) = adapter.upgrade().map(WindowNative) else {
                return;
            };
            if adapter.current().is_err() {
                return;
            }
            let title = adapter.0.owner.title();
            let _ = adapter
                .0
                .native
                .set_title(title.as_deref().unwrap_or(""))
                .await;
        });
    }

    /// Runs a title-button action on the decoration context: Close takes the window close path,
    /// the others are native WM requests. Failures have no observer and are dropped.
    fn queue_control_action(&self, action: WindowControlRequest) {
        let Some(context) = self.0.owner.widget_work_context() else {
            return;
        };
        let adapter = Rc::downgrade(&self.0);
        let _ = context.spawn_local(async move {
            let Some(adapter) = adapter.upgrade().map(WindowNative) else {
                return;
            };
            match action {
                WindowControlRequest::Close => {
                    let _ = adapter.0.owner.close_attached();
                }
                WindowControlRequest::Minimize => {
                    let _ = adapter.iconify().await;
                }
                WindowControlRequest::Maximize => {
                    let _ = adapter.maximize().await;
                }
                WindowControlRequest::Restore => {
                    let _ = adapter.unmaximize().await;
                }
            }
        });
    }
}

struct WindowChromeHeader {
    header: WeakHeaderBar,
    changed: HandlerId,
    settings: HandlerId,
}

impl Drop for WindowChromeHeader {
    fn drop(&mut self) {
        if let Some(header) = self.header.upgrade() {
            header.disconnect_changed(self.changed);
            header.widget().disconnect_settings_changed(self.settings);
        }
    }
}

impl Window {
    pub(crate) fn decoration_runtime(&self) -> Option<crate::context::EventRuntime> {
        self.inner
            .decoration_runtime
            .borrow()
            .as_ref()
            .and_then(crate::context::WeakEventRuntime::upgrade)
    }

    /// _gtk_window_set_is_toplevel: a plug joined to a same-process socket stops being a
    /// toplevel so it can be parented; leaving the socket makes it a toplevel again.
    pub(crate) fn set_is_toplevel(&self, toplevel: bool) {
        if toplevel {
            self.widget().tag_window(self.downgrade());
        } else {
            self.widget().untag_window();
        }
    }

    /// Title buttons of any HeaderBar inside this window, as GTK connects them: close runs
    /// gtk_window_close, minimize iconifies and maximize toggles the is-maximized state.
    pub(crate) fn run_title_button(&self, action: WindowControlRequest, toggle_maximized: bool) {
        let action = match (toggle_maximized, self.is_maximized()) {
            (true, true) => WindowControlRequest::Restore,
            (true, false) => WindowControlRequest::Maximize,
            (false, _) => action,
        };
        if let Some(adapter) = self.native_adapter() {
            adapter.queue_control_action(action);
        }
    }

    // Terminal owners may release borrowed content before the remaining child
    // graph is destroyed. The Window is already terminal during this delivery.
    pub(crate) fn connect_children_destroying(
        &self,
        callback: impl Fn(&Window) + 'static,
    ) -> Result<HandlerId, WindowError> {
        self.live()?;
        Ok(self.inner.children_destroying.connect(callback))
    }

    pub(crate) fn disconnect_children_destroying(&self, handler: HandlerId) -> bool {
        self.inner.children_destroying.disconnect(handler)
    }

    pub(crate) fn set_decoration_runtime(
        &self,
        runtime: &crate::context::EventRuntime,
    ) -> Result<(), WindowError> {
        self.set_decoration_context(Some(runtime.context()))?;
        self.inner
            .decoration_runtime
            .replace(Some(runtime.downgrade()));
        Ok(())
    }
}

const WINDOW_SYSTEM_MENU_KEYBOARD_POINT: [f64; 2] = [0.0, 0.0];
const WINDOW_SYSTEM_MENU_ANCHOR_EXTENT: i32 = 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowSystemMenuAction {
    Restore,
    Move,
    Resize,
    Minimize,
    Maximize,
    ToggleAbove,
    Close,
}

const WINDOW_SYSTEM_MENU_ROWS: &[(WindowSystemMenuAction, &str)] = &[
    (WindowSystemMenuAction::Restore, "Restore"),
    (WindowSystemMenuAction::Move, "Move"),
    (WindowSystemMenuAction::Resize, "Resize"),
    (WindowSystemMenuAction::Minimize, "Minimize"),
    (WindowSystemMenuAction::Maximize, "Maximize"),
    (WindowSystemMenuAction::ToggleAbove, "Always on Top"),
    (WindowSystemMenuAction::Close, "Close"),
];

/// Native state and window policy read when the menu was built; they set row sensitivity.
/// Activation reads fresh native state.
#[derive(Clone, Debug)]
pub struct WindowSystemMenuState {
    pub native: crate::gdk_window::GdkWindowState,
    pub type_hint: crate::gdk_window::GdkWindowTypeHint,
    pub visible: bool,
    pub resizable: bool,
    pub deletable: bool,
    pub above_requested: bool,
}

impl WindowSystemMenuState {
    fn sensitive(&self, action: WindowSystemMenuAction) -> bool {
        let iconified = self.native.iconified;
        let maximized = self.native.maximized && !iconified;
        let normal = self.type_hint == crate::gdk_window::GdkWindowTypeHint::Normal;
        match action {
            WindowSystemMenuAction::Restore => {
                (!self.visible || maximized || iconified) && (iconified || self.resizable) && normal
            }
            WindowSystemMenuAction::Move => !maximized && !iconified,
            WindowSystemMenuAction::Resize => self.resizable && !maximized && !iconified,
            WindowSystemMenuAction::Minimize => !iconified && normal,
            WindowSystemMenuAction::Maximize => !maximized && self.resizable && normal,
            WindowSystemMenuAction::ToggleAbove => !maximized,
            WindowSystemMenuAction::Close => self.deletable,
        }
    }
}

#[derive(Debug)]
pub enum WindowSystemMenuError {
    Window(WindowError),
    Transient(WindowTransientError),
    Class(Box<crate::widget::WidgetClassError>),
    Create(Box<crate::gdk_window::GdkWindowError>),
    Runtime(Box<crate::context::EventRuntimeError>),
    Scaling(crate::scaling::ScalingError),
    Geometry(GeometryError),
    PopupAlreadyPrepared,
    ForeignEvent,
    InvalidSize,
    Style(crate::widget::WidgetStyleError),
    Native(WindowNativeError),
    Menu(crate::menu::MenuError),
    Widget(WidgetError),
    Close(WindowCloseError),
    MissingRuntime,
    /// The menu was retired or the popup closed while it was being prepared.
    Stale,
}

impl fmt::Display for WindowSystemMenuError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "window system menu: {self:?}")
    }
}

impl std::error::Error for WindowSystemMenuError {}

struct WindowSystemMenuInner {
    adapter: Weak<WindowNativeInner>,
    menu: crate::menu::Menu,
    rows: Vec<(WindowSystemMenuAction, crate::menu::MenuItem, HandlerId)>,
    state: WindowSystemMenuState,
    context: crate::context::WeakMainContext,
    runtime: crate::context::WeakEventRuntime,
    active: Cell<bool>,
    popup: RefCell<Option<WindowSystemMenuPopup>>,
}

impl WindowSystemMenuInner {
    /// Deactivates once: closes the popup and destroys the menu widget.
    fn retire(&self) {
        if self.active.replace(false) {
            let popup = self.popup.borrow_mut().take();
            if let Some(popup) = popup {
                popup.close();
            }
            self.menu.widget().destroy();
        }
    }
}

impl Drop for WindowSystemMenuInner {
    fn drop(&mut self) {
        self.retire();
        for (_, item, handler) in &self.rows {
            item.disconnect(*handler);
        }
    }
}

/// Fallback window menu attached to the owner widget; detaching or rebuilding retires it.
#[derive(Clone)]
pub struct WindowSystemMenu(Rc<WindowSystemMenuInner>);

impl WindowSystemMenu {
    pub fn menu(&self) -> crate::menu::Menu {
        self.0.menu.clone()
    }

    pub fn state(&self) -> &WindowSystemMenuState {
        &self.0.state
    }

    pub fn item(&self, action: WindowSystemMenuAction) -> Option<crate::menu::MenuItem> {
        self.0
            .rows
            .iter()
            .find(|(kind, _, _)| *kind == action)
            .map(|(_, item, _)| item.clone())
    }

    pub fn popup(&self) -> Option<WindowSystemMenuPopup> {
        self.0.popup.borrow().clone()
    }

    fn retire(&self) {
        self.0.retire();
    }

    /// Shows the menu in a new popup window at the event's pointer. Only one popup is prepared
    /// per menu; a failed preparation closes its popup and returns the error.
    pub async fn popup_at_event(
        &self,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<WindowSystemMenuPopup, WindowSystemMenuError> {
        let parent = self
            .0
            .adapter
            .upgrade()
            .filter(|_| self.0.active.get())
            .map(WindowNative)
            .ok_or(WindowSystemMenuError::Stale)?;
        if !event.get_window().is_some_and(|window| {
            window.display() == &parent.0.native.get_display()
                && window.native_id() == u64::from(parent.0.native.native_window().id())
        }) {
            return Err(WindowSystemMenuError::ForeignEvent);
        }
        if self.0.popup.borrow().is_some() {
            return Err(WindowSystemMenuError::PopupAlreadyPrepared);
        }
        let runtime = self
            .0
            .runtime
            .upgrade()
            .ok_or(WindowSystemMenuError::MissingRuntime)?;
        let owner = Window::with_type_environment(WindowType::Popup, &parent.0.owner.environment())
            .map_err(WindowSystemMenuError::Window)?;
        let popup = WindowSystemMenuPopup(Rc::new(WindowSystemMenuPopupInner {
            owner,
            runtime: runtime.downgrade(),
            created: RefCell::new(None),
            adapter: RefCell::new(None),
            binding: RefCell::new(None),
            registration: RefCell::new(None),
            queued: Cell::new(false),
            closed: Cell::new(false),
            native_retired: Cell::new(false),
        }));
        self.0.popup.replace(Some(popup.clone()));
        if let Err(error) = popup.prepare(self, &parent, &runtime, event).await {
            popup.close();
            self.0.popup.replace(None);
            return Err(error);
        }
        Ok(popup)
    }
}

struct WindowSystemMenuPopupInner {
    owner: Window,
    runtime: crate::context::WeakEventRuntime,
    created: RefCell<Option<crate::gdk_window::GdkNativeWindowCreated>>,
    adapter: RefCell<Option<WindowNative>>,
    binding: RefCell<Option<crate::menu::MenuNativePopup>>,
    registration: RefCell<Option<(crate::gdk_device::GdkDeviceWindow, OwnerId)>>,
    queued: Cell<bool>,
    closed: Cell<bool>,
    native_retired: Cell<bool>,
}

impl WindowSystemMenuPopupInner {
    /// Releases whatever preparation has created so far; safe to repeat as resources appear.
    fn close(&self) {
        if !self.closed.replace(true) {
            self.owner.widget().destroy();
        }
        let binding = self.binding.borrow_mut().take();
        drop(binding);
        let registration = self.registration.borrow_mut().take();
        if let (Some((window, admission)), Some(runtime)) = (registration, self.runtime.upgrade()) {
            runtime.unregister_native_admission(&window, admission);
        }
        let window = self
            .created
            .borrow()
            .as_ref()
            .map(|created| created.window.clone());
        if let Some(window) = window.filter(|_| !self.native_retired.replace(true)) {
            let _ = window.destroy_queued();
        }
    }
}

impl Drop for WindowSystemMenuPopupInner {
    fn drop(&mut self) {
        self.close();
    }
}

/// Popup window hosting the system menu; queued means native mapping work was admitted.
#[derive(Clone)]
pub struct WindowSystemMenuPopup(Rc<WindowSystemMenuPopupInner>);

impl WindowSystemMenuPopup {
    pub fn queued(&self) -> bool {
        self.0.queued.get()
    }

    pub fn closed(&self) -> bool {
        self.0.closed.get()
    }

    pub fn window(&self) -> Option<crate::gdk_window::GdkWindow> {
        self.0
            .created
            .borrow()
            .as_ref()
            .map(|created| created.window.clone())
    }

    pub fn creation_request(&self) -> Option<crate::x11::X11Request> {
        self.0
            .created
            .borrow()
            .as_ref()
            .map(|created| created.request)
    }

    pub fn close(&self) {
        self.0.close();
    }

    /// Builds the popup window from the parent's rendering services, sizes it to the menu,
    /// creates and binds its native window and queues the menu at the event pointer.
    async fn prepare(
        &self,
        menu: &WindowSystemMenu,
        parent: &WindowNative,
        runtime: &crate::context::EventRuntime,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<(), WindowSystemMenuError> {
        use WindowSystemMenuError as E;
        let open = || {
            if self.0.closed.get() {
                Err(E::Stale)
            } else {
                Ok(())
            }
        };
        let owner = &self.0.owner;
        let menu_widget = menu.menu().widget();
        let parent_widget = parent.0.owner.widget();
        owner.set_decoration_runtime(runtime).map_err(E::Window)?;
        owner
            .set_transient_for(Some(&parent.0.owner))
            .map_err(E::Transient)?;
        let services = parent_widget
            .effective_label_render_services()
            .map_err(E::Widget)?;
        owner
            .widget()
            .set_label_render_services(services.clone())
            .map_err(E::Widget)?;
        menu_widget
            .set_label_render_services(services)
            .map_err(E::Widget)?;
        owner
            .widget()
            .set_font_map(parent_widget.get_font_map().as_ref())
            .map_err(E::Widget)?;
        owner
            .widget()
            .set_font_options(parent_widget.get_font_options().as_ref())
            .map_err(E::Widget)?;
        owner
            .widget()
            .set_direction(Some(parent_widget.direction()))
            .map_err(E::Widget)?;
        menu.menu().adopt_popup_window(owner).map_err(E::Menu)?;
        menu_widget.show().map_err(E::Widget)?;
        let width = menu_widget
            .get_preferred_width()
            .map_err(|error| E::Class(Box::new(error)))?;
        let height = menu_widget
            .get_preferred_height_for_width(width.natural)
            .map_err(|error| E::Class(Box::new(error)))?;
        if width.natural <= 0 || height.natural <= 0 {
            return Err(E::InvalidSize);
        }
        owner
            .set_default_size(width.natural, height.natural)
            .map_err(E::Window)?;
        let logical = PixelRect::new(0, 0, width.natural as u32, height.natural as u32)
            .map_err(E::Geometry)?;
        let scale = parent.0.native.get_scale_factor();
        let physical = scale.damage_rect(logical).map_err(E::Scaling)?;
        let geometry = crate::x11::X11WindowGeometry {
            x: 0,
            y: 0,
            width: u16::try_from(physical.width()).map_err(|_| E::InvalidSize)?,
            height: u16::try_from(physical.height()).map_err(|_| E::InvalidSize)?,
        };
        // Keyboard-triggered menus open at the associated pointer.
        let device = event.get_device().ok_or(E::ForeignEvent)?;
        let associated = if device.get_source() == crate::gdk_device::GdkInputSource::Keyboard {
            device.get_associated_device()
        } else {
            None
        };
        let device = associated.unwrap_or(device);
        let pointer = parent
            .0
            .native
            .get_device_position(&device)
            .await
            .map_err(|error| E::Native(error.into()))?;
        open()?;
        let anchor = crate::menu::MenuNativePopupAnchor {
            rect: crate::geometry::GdkRectangle {
                x: pointer.x,
                y: pointer.y,
                width: WINDOW_SYSTEM_MENU_ANCHOR_EXTENT,
                height: WINDOW_SYSTEM_MENU_ANCHOR_EXTENT,
            },
            rect_anchor: crate::gdk_window::GdkGravity::SouthEast,
            menu_anchor: crate::gdk_window::GdkGravity::NorthWest,
        };
        let display = crate::gdk_window::GdkWindowDisplay::from_native(&parent.0.display)
            .map_err(|error| E::Native(error.into()))?;
        let created = display
            .create_temporary_output(
                parent.0.screen.get_root_window(),
                geometry,
                crate::x11::X11EventMask::DEFAULT,
                scale,
            )
            .await
            .map_err(|error| E::Create(Box::new(error)))?;
        let native = created.window.clone();
        self.0.created.replace(Some(created));
        open()?;
        native
            .set_transient_for(Some(&parent.0.native))
            .await
            .map_err(|error| E::Native(error.into()))?;
        open()?;
        let adapter = WindowNative::bind(owner, &native, &parent.0.display)
            .await
            .map_err(E::Native)?;
        self.0.adapter.replace(Some(adapter.clone()));
        open()?;
        runtime
            .register_native_window(&native, &owner.widget())
            .await
            .map_err(|error| E::Runtime(Box::new(error)))?;
        open()?;
        let window = crate::gdk_device::GdkDeviceWindow::new(
            &native.get_display(),
            u64::from(native.native_window().id()),
        )
        .map_err(|error| {
            E::Native(WindowNativeError::Native(
                crate::gdk_window::GdkWindowError::Device(error),
            ))
        })?;
        let admission = runtime
            .event_coordinates()
            .registration_identity(&window)
            .map_err(|error| {
                E::Runtime(Box::new(crate::context::EventRuntimeError::Coordinates(
                    error,
                )))
            })?;
        self.0.registration.replace(Some((window, admission)));
        let binding =
            crate::menu::MenuNativePopup::bind(&menu.menu(), &adapter, &runtime.context())
                .map_err(E::Menu)?;
        self.0.binding.replace(Some(binding.clone()));
        binding.popup_at_rect(anchor).map_err(E::Menu)?;
        self.0.queued.set(true);
        Ok(())
    }
}

impl WindowNative {
    pub fn system_menu(&self) -> Option<WindowSystemMenu> {
        self.0.system_menu.borrow().clone()
    }

    /// Builds the fallback window menu from current native state and window policy, attaches it
    /// to the owner widget and makes it this adapter's system menu, retiring any previous one.
    pub async fn build_system_menu(
        &self,
        runtime: &crate::context::EventRuntime,
    ) -> Result<WindowSystemMenu, WindowSystemMenuError> {
        use crate::menu::{CheckMenuItem, Menu, MenuEnvironment, MenuItem, SeparatorMenuItem};
        use WindowSystemMenuError as E;
        let native = self
            .0
            .native
            .get_state()
            .await
            .map_err(|error| E::Native(error.into()))?;
        let type_hint = self.get_type_hint().await.map_err(E::Native)?;
        let owner = &self.0.owner;
        let snapshot = owner.snapshot();
        let state = WindowSystemMenuState {
            above_requested: self.0.keep_above_requested.get().unwrap_or(native.above),
            native,
            type_hint,
            visible: owner.widget().is_visible(),
            resizable: snapshot.resizable,
            deletable: snapshot.deletable,
        };
        let menu = Menu::new(&MenuEnvironment::default()).map_err(E::Menu)?;
        menu.widget()
            .set_settings(owner.widget().bound_settings().map_err(E::Widget)?)
            .map_err(E::Widget)?;
        let adapter = Rc::downgrade(&self.0);
        menu.attach_to_widget(
            &owner.widget(),
            Some(Rc::new(move |event: &crate::menu::MenuDetach| {
                let Some(adapter) = adapter.upgrade() else {
                    return;
                };
                let retired = {
                    let mut current = adapter.system_menu.borrow_mut();
                    if current
                        .as_ref()
                        .is_some_and(|menu| menu.menu().id() == event.menu)
                    {
                        current.take()
                    } else {
                        None
                    }
                };
                if let Some(menu) = retired {
                    menu.retire();
                }
            })),
        )
        .map_err(E::Menu)?;
        menu.widget()
            .get_style_context()
            .map_err(E::Style)?
            .add_class("context-menu")
            .map_err(|error| E::Style(error.into()))?;
        let mut rows = Vec::new();
        for &(action, label) in WINDOW_SYSTEM_MENU_ROWS {
            if matches!(
                action,
                WindowSystemMenuAction::ToggleAbove | WindowSystemMenuAction::Close
            ) {
                let separator = SeparatorMenuItem::new().map_err(E::Menu)?;
                menu.shell()
                    .append(&separator.menu_item())
                    .map_err(E::Menu)?;
                separator.widget().show().map_err(E::Widget)?;
            }
            let item = if action == WindowSystemMenuAction::ToggleAbove {
                let check = CheckMenuItem::new_with_label(label).map_err(E::Menu)?;
                check.set_active(state.above_requested).map_err(E::Menu)?;
                check.item().clone()
            } else {
                MenuItem::new_with_label(label).map_err(E::Menu)?
            };
            item.widget()
                .set_sensitive(state.sensitive(action))
                .map_err(E::Widget)?;
            item.widget().show().map_err(E::Widget)?;
            menu.shell().append(&item).map_err(E::Menu)?;
            let weak = Rc::downgrade(&self.0);
            let handler = item.connect_activate(move |item| {
                if let Some(inner) = weak.upgrade() {
                    WindowNative(inner).queue_system_menu_action(action, item);
                }
            });
            rows.push((action, item, handler));
        }
        let menu = WindowSystemMenu(Rc::new(WindowSystemMenuInner {
            adapter: Rc::downgrade(&self.0),
            menu,
            rows,
            state,
            context: runtime.context().downgrade(),
            runtime: runtime.downgrade(),
            active: Cell::new(true),
            popup: RefCell::new(None),
        }));
        let retired = self.0.system_menu.replace(Some(menu.clone()));
        if let Some(old) = retired {
            old.retire();
        }
        Ok(menu)
    }

    /// Runs an activated row of the current system menu on its context. Toggling keep-above
    /// records the requested state at once so a rebuilt menu shows it.
    fn queue_system_menu_action(
        &self,
        action: WindowSystemMenuAction,
        item: &crate::menu::MenuItem,
    ) {
        let Some(menu) = self.system_menu() else {
            return;
        };
        if !menu.0.active.get()
            || !menu
                .0
                .rows
                .iter()
                .any(|(kind, row, _)| *kind == action && row.id() == item.id())
        {
            return;
        }
        let Some(context) = menu.0.context.upgrade() else {
            return;
        };
        let above = (action == WindowSystemMenuAction::ToggleAbove).then(|| {
            !self
                .0
                .keep_above_requested
                .get()
                .unwrap_or(menu.0.state.above_requested)
        });
        let adapter = Rc::downgrade(&self.0);
        let source = Rc::downgrade(&menu.0);
        context.spawn_local(async move {
            let (Some(adapter), Some(menu)) = (adapter.upgrade(), source.upgrade()) else {
                return;
            };
            if menu.active.get() {
                let menu = WindowSystemMenu(menu);
                let _ = WindowNative(adapter)
                    .execute_system_menu_action(&menu, action, above)
                    .await;
            }
        });
        if let Some(above) = above {
            self.0.keep_above_requested.set(Some(above));
        }
    }

    /// Performs a system-menu action against fresh native state, stopping at the first failure.
    async fn execute_system_menu_action(
        &self,
        menu: &WindowSystemMenu,
        action: WindowSystemMenuAction,
        above: Option<bool>,
    ) -> Result<(), WindowSystemMenuError> {
        use WindowSystemMenuError as E;
        let state = self
            .0
            .native
            .get_state()
            .await
            .map_err(|error| E::Native(error.into()))?;
        let [x, y] = WINDOW_SYSTEM_MENU_KEYBOARD_POINT;
        let button = crate::x11::X11_KEYBOARD_DRAG_BUTTON;
        let time = crate::x11::X11FocusTime::current_time();
        match action {
            WindowSystemMenuAction::Restore => {
                if state.maximized {
                    self.unmaximize().await.map_err(E::Native)?;
                } else if state.iconified {
                    self.deiconify().await.map_err(E::Native)?;
                }
            }
            WindowSystemMenuAction::Move => {
                self.begin_move_drag(button, x, y, time)
                    .await
                    .map_err(E::Native)?;
            }
            WindowSystemMenuAction::Resize => {
                let edge = crate::x11::X11ResizeEdge::NorthWest;
                self.begin_resize_drag(edge, button, x, y, time)
                    .await
                    .map_err(E::Native)?;
            }
            WindowSystemMenuAction::Minimize => {
                if state.maximized {
                    self.unmaximize().await.map_err(E::Native)?;
                }
                self.iconify().await.map_err(E::Native)?;
            }
            WindowSystemMenuAction::Maximize => {
                if state.iconified {
                    self.deiconify().await.map_err(E::Native)?;
                }
                self.maximize().await.map_err(E::Native)?;
            }
            WindowSystemMenuAction::ToggleAbove => {
                if let Some(above) = above {
                    self.0
                        .native
                        .set_keep_above(above)
                        .await
                        .map_err(|error| E::Native(error.into()))?;
                }
            }
            WindowSystemMenuAction::Close => {
                let runtime = menu.0.runtime.upgrade().ok_or(E::MissingRuntime)?;
                self.0.owner.close(&runtime).map_err(E::Close)?;
            }
        }
        Ok(())
    }
}

const WINDOW_TITLEBAR_DOUBLE_CLICK_COUNT: u32 = 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowTitlebarGesture {
    DoubleClick,
    MiddleClick,
    RightClick,
}

impl WindowTitlebarGesture {
    pub const fn setting_name(self) -> &'static str {
        match self {
            Self::DoubleClick => "gtk-titlebar-double-click",
            Self::MiddleClick => "gtk-titlebar-middle-click",
            Self::RightClick => "gtk-titlebar-right-click",
        }
    }

    fn from_event(event: &crate::gdk_event::GdkEvent) -> Option<Self> {
        use crate::gdk_event::GdkEventType;
        if !matches!(
            event.get_event_type(),
            GdkEventType::ButtonPress
                | GdkEventType::DoubleButtonPress
                | GdkEventType::TripleButtonPress
        ) {
            return None;
        }
        match event.get_button()? {
            crate::gdk_event::GDK_BUTTON_PRIMARY
                if event.get_click_count() == Some(WINDOW_TITLEBAR_DOUBLE_CLICK_COUNT) =>
            {
                Some(Self::DoubleClick)
            }
            crate::gdk_event::GDK_BUTTON_MIDDLE => Some(Self::MiddleClick),
            crate::gdk_event::GDK_BUTTON_SECONDARY => Some(Self::RightClick),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WindowTitlebarAction {
    None,
    ToggleMaximize,
    Minimize,
    Lower,
    Menu,
    Unsupported(String),
}

impl WindowTitlebarAction {
    fn from_setting(value: Option<&str>) -> Self {
        match value {
            None | Some("none") => Self::None,
            Some(value) if value.starts_with("toggle-maximize") => Self::ToggleMaximize,
            Some("minimize") => Self::Minimize,
            Some("lower") => Self::Lower,
            Some("menu") => Self::Menu,
            Some(value) => Self::Unsupported(value.to_owned()),
        }
    }
}

#[derive(Debug)]
pub enum WindowTitlebarActionError {
    SystemMenu(Box<WindowSystemMenuError>),
    Coordinates(crate::event_controller::ControllerError),
    Desktop(crate::gdk_desktop::GdkDesktopError),
    MissingDevice,
    MissingRuntime,
    Widget(WidgetError),
    Settings(crate::settings::SettingsError),
    Native(WindowNativeError),
    MissingSettings,
    WrongType,
    ForeignEvent,
}

impl fmt::Display for WindowTitlebarActionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "titlebar action: {self:?}")
    }
}

impl std::error::Error for WindowTitlebarActionError {}

impl Window {
    /// Reads the configured action for a titlebar gesture from the bound settings.
    pub fn titlebar_policy(
        &self,
        gesture: WindowTitlebarGesture,
    ) -> Result<WindowTitlebarAction, WindowTitlebarActionError> {
        let settings = self
            .widget()
            .bound_settings()
            .map_err(WindowTitlebarActionError::Widget)?
            .ok_or(WindowTitlebarActionError::MissingSettings)?;
        let value = settings
            .get(gesture.setting_name())
            .map_err(WindowTitlebarActionError::Settings)?;
        let crate::settings::SettingValue::Text(value) = value else {
            return Err(WindowTitlebarActionError::WrongType);
        };
        Ok(WindowTitlebarAction::from_setting(value.as_deref()))
    }

    /// Renders the live window subtree (including child native subwindows) directly into an
    /// offscreen straight-RGBA `CpuSurface` at the window's current allocation and scale factor.
    pub fn capture_surface(&self) -> Result<crate::surface::CpuSurface, WidgetError> {
        let widget = self.widget();
        widget.ensure_live()?;
        let alloc = widget.allocation();
        if alloc.width <= 0 || alloc.height <= 0 {
            return Err(WidgetError::HierarchyUnavailable);
        }
        let scale = widget
            .get_window()
            .map(|window| window.get_scale_factor())
            .unwrap_or_else(|| self.inner.raster_scale.get());
        let logical = PixelDimensions::new(alloc.width as u32, alloc.height as u32)
            .map_err(|_| WidgetError::HierarchyUnavailable)?;
        let phys_rect = scale
            .snap_rect(logical.bounds())
            .map_err(|_| WidgetError::HierarchyUnavailable)?;
        let physical = PixelDimensions::new(phys_rect.width(), phys_rect.height())
            .map_err(|_| WidgetError::HierarchyUnavailable)?;
        let background = widget
            .get_style_context()
            .ok()
            .and_then(|ctx| ctx.capture().ok())
            .map(|snap| {
                let c = snap.computed().background.to_pixel();
                crate::surface::RgbaPixel::new(c.red, c.green, c.blue, 255)
            })
            .unwrap_or(crate::surface::RgbaPixel::WHITE);
        let staged = Rc::new(RefCell::new(
            crate::surface::CpuSurface::new(physical, background)
                .map_err(|_| WidgetError::HierarchyUnavailable)?,
        ));
        let context = crate::widget::WidgetDrawContext::new(staged.clone(), logical.bounds())
            .with_scale(scale)?
            .with_direct_surface(true);
        widget.draw(&context)?;
        let surface = staged.borrow().clone();
        Ok(surface)
    }
}

impl WindowNative {
    /// Claims a configured gesture on the visible, sensitive titlebar background and queues its
    /// action on the event runtime's context. Grabbed devices and other targets are not claimed.
    fn queue_titlebar_input(&self, event: &crate::gdk_event::GdkEvent) -> bool {
        self.admit_titlebar_input(event).unwrap_or(false)
    }

    fn admit_titlebar_input(
        &self,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<bool, WindowTitlebarActionError> {
        let owner = &self.0.owner;
        let snapshot = owner.snapshot();
        let Some(child) = snapshot.titlebar.as_ref().filter(|_| snapshot.decorated) else {
            return Ok(false);
        };
        let Some(runtime) = owner
            .widget()
            .current_event_runtime()
            .map_err(WindowTitlebarActionError::Widget)?
        else {
            return Ok(false);
        };
        let Some(target) = runtime.current_event_target() else {
            return Ok(false);
        };
        let device = event
            .get_device()
            .ok_or(WindowTitlebarActionError::MissingDevice)?;
        if self
            .0
            .display
            .identity()
            .device_is_grabbed(&device)
            .map_err(WindowTitlebarActionError::Desktop)?
        {
            return Ok(false);
        }

        // Single primary button press on a CSD window: edge resize on outer 5px border of a
        // resizable non-maximized window, or interactive move drag on the titlebar background.
        let is_single_primary_press = event.get_event_type()
            == crate::gdk_event::GdkEventType::ButtonPress
            && event.get_button() == Some(crate::gdk_event::GDK_BUTTON_PRIMARY)
            && event.get_click_count().unwrap_or(1) == 1;
        let edge = if is_single_primary_press
            && owner.resizable()
            && !owner.is_maximized()
            && !owner.is_fullscreen()
        {
            let alloc = owner.widget().allocation();
            runtime
                .event_coordinates()
                .point(event, &owner.widget())
                .ok()
                .and_then(|p| csd_resize_edge(p.x, p.y, alloc.width, alloc.height))
        } else {
            None
        };

        let gesture = WindowTitlebarGesture::from_event(event);
        if !is_single_primary_press && gesture.is_none() {
            return Ok(false);
        }
        if edge.is_none() {
            let titlebar = child.object.widget_state();
            if !titlebar.is_effectively_visible() || !titlebar.is_effectively_sensitive() {
                return Ok(false);
            }
            let point = runtime
                .event_coordinates()
                .point(event, &titlebar)
                .map_err(WindowTitlebarActionError::Coordinates)?;
            let allocation = titlebar.allocation();
            if point.x < 0.0
                || point.y < 0.0
                || point.x >= f64::from(allocation.width)
                || point.y >= f64::from(allocation.height)
            {
                return Ok(false);
            }

            // The built-in bar and its label are windowless. The native event can
            // therefore target the toplevel itself. Exclude the controls box even
            // when a disabled button lets a press reach the window.
            if target.shares_state_with(&owner.widget()) {
                if !titlebar.get_style_context().is_ok_and(|ctx| ctx.has_class("default-decoration")) {
                    return Ok(false);
                }
                for item in titlebar.direct_children().map_err(WindowTitlebarActionError::Widget)? {
                    let widget = item.widget_state();
                    if !widget.get_mapped() || widget.get_style_context().is_ok_and(|ctx| ctx.has_class("title")) {
                        continue;
                    }
                    let local = runtime.event_coordinates().point(event, &widget)
                        .map_err(WindowTitlebarActionError::Coordinates)?;
                    let bounds = widget.allocation();
                    if local.x >= 0.0 && local.y >= 0.0
                        && local.x < f64::from(bounds.width) && local.y < f64::from(bounds.height)
                    {
                        return Ok(false);
                    }
                }
            } else if !titlebar_background(&target, &child.object)? {
                return Ok(false);
            }
        }

        if is_single_primary_press {
            let root = event.get_root_coords().map(|p| (p.x, p.y)).unwrap_or_default();
            let time = crate::x11::X11FocusTime::timestamp(event.get_time())
                .unwrap_or_else(|_| crate::x11::X11FocusTime::current_time());
            let adapter = Rc::downgrade(&self.0);
            runtime.context().spawn_local(async move {
                if let Some(adapter) = adapter.upgrade() {
                    let window = WindowNative(adapter);
                    let button = crate::gdk_event::GDK_BUTTON_PRIMARY as u8;
                    let _ = match edge {
                        Some(edge) => window.begin_resize_drag(edge, button, root.0, root.1, time).await,
                        None => window.begin_move_drag(button, root.0, root.1, time).await,
                    };
                }
            });
            return Ok(true);
        }

        let Some(gesture) = gesture else {
            return Ok(false);
        };
        if matches!(
            owner.titlebar_policy(gesture)?,
            WindowTitlebarAction::None | WindowTitlebarAction::Unsupported(_)
        ) {
            return Ok(false);
        }
        let adapter = Rc::downgrade(&self.0);
        let weak_runtime = runtime.downgrade();
        let event = event.clone();
        runtime.context().spawn_local(async move {
            if let Some(adapter) = adapter.upgrade() {
                let runtime = weak_runtime.upgrade();
                let _ = WindowNative(adapter)
                    .execute_titlebar_action(&event, runtime)
                    .await;
            }
        });
        Ok(true)
    }

    /// Runs the configured action for a titlebar-background press and returns whether it was
    /// handled. Native replies do not prove window-manager presentation.
    pub async fn titlebar_action(
        &self,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<bool, WindowTitlebarActionError> {
        self.execute_titlebar_action(event, None).await
    }

    async fn execute_titlebar_action(
        &self,
        event: &crate::gdk_event::GdkEvent,
        runtime: Option<crate::context::EventRuntime>,
    ) -> Result<bool, WindowTitlebarActionError> {
        let Some(gesture) = WindowTitlebarGesture::from_event(event) else {
            return Ok(false);
        };
        if !event.get_window().is_some_and(|window| {
            window.display() == &self.0.native.get_display()
                && window.native_id() == u64::from(self.0.native.native_window().id())
        }) {
            return Err(WindowTitlebarActionError::ForeignEvent);
        }
        match self.0.owner.titlebar_policy(gesture)? {
            WindowTitlebarAction::None | WindowTitlebarAction::Unsupported(_) => Ok(false),
            WindowTitlebarAction::ToggleMaximize => {
                if self.0.owner.resizable()
                    && self
                        .get_type_hint()
                        .await
                        .map_err(WindowTitlebarActionError::Native)?
                        == crate::gdk_window::GdkWindowTypeHint::Normal
                {
                    if self
                        .is_maximized()
                        .await
                        .map_err(WindowTitlebarActionError::Native)?
                    {
                        self.unmaximize()
                            .await
                            .map_err(WindowTitlebarActionError::Native)?;
                    } else {
                        self.maximize()
                            .await
                            .map_err(WindowTitlebarActionError::Native)?;
                    }
                }
                Ok(true)
            }
            WindowTitlebarAction::Minimize => {
                self.iconify()
                    .await
                    .map_err(WindowTitlebarActionError::Native)?;
                Ok(true)
            }
            WindowTitlebarAction::Lower => {
                self.0
                    .native
                    .lower()
                    .await
                    .map_err(|error| WindowTitlebarActionError::Native(error.into()))?;
                Ok(true)
            }
            WindowTitlebarAction::Menu => {
                let shown = self
                    .0
                    .native
                    .show_window_menu(event)
                    .await
                    .map_err(|error| WindowTitlebarActionError::Native(error.into()))?;
                if shown {
                    return Ok(true);
                }
                // The window manager offered no menu, so the toolkit system menu replaces it.
                let runtime = match runtime.or_else(|| self.0.owner.decoration_runtime()) {
                    Some(runtime) => runtime,
                    None => self
                        .0
                        .owner
                        .widget()
                        .current_event_runtime()
                        .map_err(WindowTitlebarActionError::Widget)?
                        .ok_or(WindowTitlebarActionError::MissingRuntime)?,
                };
                let system_menu = |error| WindowTitlebarActionError::SystemMenu(Box::new(error));
                let menu = self
                    .build_system_menu(&runtime)
                    .await
                    .map_err(system_menu)?;
                menu.popup_at_event(event).await.map_err(system_menu)?;
                Ok(true)
            }
        }
    }
}

/// Whether target is the titlebar itself or a built-in `.title` label inside it.
fn titlebar_background(
    target: &WidgetState,
    titlebar: &OwnedWidget,
) -> Result<bool, WindowTitlebarActionError> {
    let tb = titlebar.widget_state();
    if target.shares_state_with(&tb) {
        return Ok(true);
    }
    let is_title_label = target
        .get_style_context()
        .ok()
        .is_some_and(|ctx| ctx.has_class("title"));
    if is_title_label && target.is_ancestor(&tb).unwrap_or(false) {
        return Ok(true);
    }
    Ok(false)
}

fn csd_resize_edge(x: f64, y: f64, width: i32, height: i32) -> Option<crate::x11::X11ResizeEdge> {
    use crate::x11::X11ResizeEdge as E;
    const BORDER: f64 = 5.0;
    let w = f64::from(width);
    let h = f64::from(height);
    if w <= BORDER * 2.0 || h <= BORDER * 2.0 || x < 0.0 || y < 0.0 || x >= w || y >= h {
        return None;
    }
    let left = x < BORDER;
    let right = x >= w - BORDER;
    let top = y < BORDER;
    let bottom = y >= h - BORDER;
    match (left, right, top, bottom) {
        (true, false, true, false) => Some(E::NorthWest),
        (false, true, true, false) => Some(E::NorthEast),
        (true, false, false, true) => Some(E::SouthWest),
        (false, true, false, true) => Some(E::SouthEast),
        (true, false, false, false) => Some(E::West),
        (false, true, false, false) => Some(E::East),
        (false, false, true, false) => Some(E::North),
        (false, false, false, true) => Some(E::South),
        _ => None,
    }
}

#[derive(Debug)]
pub enum OffscreenWindowError {
    Window(WindowError),
    Widget(WidgetError),
    Native(crate::widget::WidgetNativeError),
    Class(crate::widget::WidgetClassError),
    Raster(crate::gdk_cairo::GdkRasterError),
    Surface(crate::surface::SurfaceError),
    Geometry(GeometryError),
    Offscreen(crate::gdk_offscreen::GdkOffscreenError),
    Reentrant,
    NativeWindowBound,
    NestedToplevel,
    NotRealized,
    NativePending,
}

impl fmt::Display for OffscreenWindowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "offscreen window: {self:?}")
    }
}

impl std::error::Error for OffscreenWindowError {}

#[derive(Clone)]
struct OffscreenTarget {
    pixels: Rc<RefCell<crate::surface::CpuSurface>>,
    surface: crate::gdk_cairo::GdkRasterSurface,
    dimensions: PixelDimensions,
    logical_dimensions: PixelDimensions,
}

/// The frame clock that repaints the offscreen surface, with this owner's phase hooks.
struct OffscreenClock {
    clock: crate::frame_pacing::GdkFrameClock,
    handlers: Vec<HandlerId>,
}

impl Drop for OffscreenClock {
    fn drop(&mut self) {
        for handler in self.handlers.drain(..) {
            self.clock.disconnect(handler);
        }
    }
}

struct OffscreenInner {
    window: Window,
    // The GDK_WINDOW_OFFSCREEN window while realized; its surface is the target's raster surface.
    gdk_window: RefCell<Option<crate::gdk_offscreen::GdkOffscreenWindow>>,
    target: RefCell<Option<OffscreenTarget>>,
    clock: RefCell<Option<OffscreenClock>>,
    draw_handler: Cell<Option<HandlerId>>,
    change_handler: Cell<Option<HandlerId>>,
    rendering: Cell<bool>,
    painted: Cell<bool>,
    drive_pending: Rc<Cell<bool>>,
    damaged: Signal<OffscreenDamage>,
}

impl Drop for OffscreenInner {
    fn drop(&mut self) {
        let widget = self.window.widget();
        if let Some(handler) = self.draw_handler.take() {
            widget.disconnect_frame_handler(handler);
        }
        if let Some(handler) = self.change_handler.take() {
            widget.disconnect_changed(handler);
        }
        widget.detach_frame_clock();
    }
}

#[derive(Clone, Copy, Debug)]
pub struct OffscreenDamage {
    pub dimensions: PixelDimensions,
}

struct OffscreenRenderScope<'a>(&'a Cell<bool>);

impl Drop for OffscreenRenderScope<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

/// Display identity of an offscreen GdkWindow when the process has no native display.
const OFFSCREEN_DISPLAY_NAME: &str = "offscreen";

// Lifecycle work below a raster toplevel touches no native window, so it completes in one poll.
fn drive_raster<T>(
    future: impl std::future::Future<Output = Result<T, crate::widget::WidgetNativeError>>,
) -> Result<T, OffscreenWindowError> {
    let mut future = std::pin::pin!(future);
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    match std::future::Future::poll(future.as_mut(), &mut context) {
        std::task::Poll::Ready(result) => result.map_err(OffscreenWindowError::Native),
        std::task::Poll::Pending => Err(OffscreenWindowError::NativePending),
    }
}

/// GtkOffscreenWindow: a Window (see window()) drawn into a Rust raster target; showing sizes,
/// realizes, maps and paints it, then its frame clock repaints and follows resize requests.
#[derive(Clone)]
pub struct OffscreenWindow(Rc<OffscreenInner>);

impl WidgetObject for OffscreenWindow {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        crate::widget_object::collect_show_all_children(self.0.window.child().iter())
    }

    fn add_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildAdditionError> {
        if child.widget_state().is_toplevel() {
            return Err(crate::widget_object::WidgetChildAdditionError::Refused);
        }
        self.0.window.add_child(child)?;
        let _ = self.widget().queue_resize();
        Ok(())
    }

    fn remove_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildRemovalError> {
        self.0.window.remove_child(child)
    }
}

impl OffscreenWindow {
    pub fn new() -> Result<Self, OffscreenWindowError> {
        Self::with_environment(&WindowEnvironment::new())
    }

    pub fn with_environment(environment: &WindowEnvironment) -> Result<Self, OffscreenWindowError> {
        let window = Window::with_environment(environment).map_err(OffscreenWindowError::Window)?;
        window.inner.offscreen.set(true);
        window
            .widget()
            .set_constructed_type("GtkOffscreenWindow", "window");
        let owner = Self(Rc::new(OffscreenInner {
            window,
            gdk_window: RefCell::new(None),
            target: RefCell::new(None),
            clock: RefCell::new(None),
            draw_handler: Cell::new(None),
            change_handler: Cell::new(None),
            rendering: Cell::new(false),
            painted: Cell::new(false),
            drive_pending: Rc::new(Cell::new(false)),
            damaged: Signal::new(),
        }));
        let weak = Rc::downgrade(&owner.0);
        owner
            .widget()
            .set_owned_body_capture(move || {
                weak.upgrade()
                    .map(|inner| OwnedWidget::new(OffscreenWindow(inner)))
            })
            .map_err(OffscreenWindowError::Widget)?;
        let weak = Rc::downgrade(&owner.0);
        let handler = owner
            .widget()
            .connect_draw(move |event| {
                if let Some(inner) = weak.upgrade() {
                    let owner = OffscreenWindow(inner);
                    owner.0.painted.set(true);
                    let _ = owner.draw_child(event);
                }
                false
            })
            .map_err(OffscreenWindowError::Widget)?;
        owner.0.draw_handler.set(Some(handler));
        let weak = Rc::downgrade(&owner.0);
        let handler = owner
            .widget()
            .connect_changed(move |change| {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let owner = OffscreenWindow(inner);
                match change {
                    WidgetChange::Destroyed => owner.unrealize(),
                    WidgetChange::Visible(visible) if visible.current => {
                        if !owner.0.rendering.get() {
                            let _ = owner.render();
                        }
                    }
                    // gtk_offscreen_window_hide unmaps the widget, its children and its GdkWindow.
                    WidgetChange::Visible(_) => {
                        let _ = drive_raster(owner.widget().unmap());
                        if let Some(window) = owner.get_window() {
                            window.set_mapped(false);
                        }
                    }
                    _ => {}
                }
            })
            .map_err(OffscreenWindowError::Widget)?;
        owner.0.change_handler.set(Some(handler));
        Ok(owner)
    }

    pub fn window(&self) -> Window {
        self.0.window.clone()
    }

    pub fn widget(&self) -> WidgetState {
        self.0.window.widget()
    }

    pub fn child(&self) -> Option<OwnedWidget> {
        self.0.window.child()
    }

    pub fn set_child(&self, child: Option<&OwnedWidget>) -> Result<(), OffscreenWindowError> {
        if child.is_some_and(|child| child.widget_state().is_toplevel()) {
            return Err(OffscreenWindowError::NestedToplevel);
        }
        self.0
            .window
            .set_child(child)
            .map_err(OffscreenWindowError::Window)?;
        let _ = self.widget().queue_resize();
        Ok(())
    }

    /// gtk_widget_get_window for this toplevel: the GDK_WINDOW_OFFSCREEN window while realized.
    pub fn get_window(&self) -> Option<crate::gdk_offscreen::GdkOffscreenWindow> {
        self.0.gdk_window.borrow().clone()
    }

    /// gdk_offscreen_window_get_surface of the realized offscreen GdkWindow.
    pub fn get_surface(&self) -> Option<crate::gdk_cairo::GdkRasterSurface> {
        self.get_window()?.get_surface().ok()
    }

    pub fn get_pixbuf(
        &self,
    ) -> Result<Option<Arc<crate::image::ImagePixels>>, OffscreenWindowError> {
        self.get_surface()
            .map(|surface| surface.snapshot().map_err(OffscreenWindowError::Raster))
            .transpose()
    }

    pub fn is_realized(&self) -> bool {
        self.0.target.borrow().is_some()
    }

    /// gtk_widget_unrealize: the window unmaps and unrealizes with its descendants (unmap and
    /// unrealize signals and class handlers), then its GdkWindow, surface and clock are released.
    pub fn unrealize(&self) {
        if !self.widget().is_destroyed() {
            let _ = drive_raster(self.widget().unrealize());
        }
        if let Some(window) = self.0.gdk_window.replace(None) {
            window.destroy();
        }
        let retired = self.0.target.replace(None);
        self.widget().detach_frame_clock();
        let clock = self.0.clock.replace(None);
        drop((retired, clock));
    }

    pub fn connect_damage(&self, callback: impl Fn(&OffscreenDamage) + 'static) -> HandlerId {
        self.0.damaged.connect(callback)
    }

    pub fn disconnect_damage(&self, handler: HandlerId) -> bool {
        self.0.damaged.disconnect(handler)
    }

    fn minimum_dimensions(&self) -> Result<PixelDimensions, OffscreenWindowError> {
        let width = self
            .widget()
            .get_preferred_width()
            .map_err(OffscreenWindowError::Class)?;
        let height = self
            .widget()
            .get_preferred_height()
            .map_err(OffscreenWindowError::Class)?;
        PixelDimensions::new(width.minimum.max(1) as u32, height.minimum.max(1) as u32)
            .map_err(OffscreenWindowError::Geometry)
    }

    /// gtk_offscreen_window_show: renders at the window's minimum requested size, at least one
    /// pixel per axis.
    pub fn render(&self) -> Result<(), OffscreenWindowError> {
        let dimensions = self.minimum_dimensions()?;
        self.render_at_size(dimensions)
    }

    /// Render the same logical widget layout at an exact output density. Subsequent renders
    /// and frame-clock paints retain this density; pixel buffers and surfaces expose native size.
    pub fn render_at_scale(
        &self,
        scale: crate::scaling::ScaleFactor,
    ) -> Result<(), OffscreenWindowError> {
        if self.0.rendering.get() {
            return Err(OffscreenWindowError::Reentrant);
        }
        if self.0.window.inner.raster_scale.replace(scale) != scale {
            self.widget().detach_frame_clock();
            self.0.target.borrow_mut().take();
            if let Some(window) = self.0.gdk_window.borrow_mut().take() {
                window.destroy();
            }
        }
        self.render()
    }

    pub(crate) fn logical_dimensions(&self) -> Option<PixelDimensions> {
        self.0
            .target
            .borrow()
            .as_ref()
            .map(|target| target.logical_dimensions)
    }

    /// Shows and allocates; gtk_widget_map realizes and maps the window and its shown children,
    /// then it draws into a staging surface published into the target and emits damage.
    pub fn render_at_size(&self, dimensions: PixelDimensions) -> Result<(), OffscreenWindowError> {
        if self.widget().get_window().is_some() {
            return Err(OffscreenWindowError::NativeWindowBound);
        }
        if self.0.rendering.replace(true) {
            return Err(OffscreenWindowError::Reentrant);
        }
        let _rendering = OffscreenRenderScope(&self.0.rendering);
        self.widget()
            .set_visible(true)
            .map_err(OffscreenWindowError::Widget)?;
        self.allocate(dimensions)?;
        let target = self.realize_cpu(dimensions)?;
        let widget = self.widget();
        drive_raster(widget.map())?;
        drive_raster(widget.sync_raster_descendants())?;
        if let Some(window) = self.get_window() {
            window.set_mapped(true);
        }
        self.widget()
            .refresh_scale_subtree()
            .map_err(OffscreenWindowError::Native)?;
        let scale = self.0.window.inner.raster_scale.get();
        let staged = Rc::new(RefCell::new(
            crate::surface::CpuSurface::new(
                target.dimensions,
                crate::surface::RgbaPixel::TRANSPARENT,
            )
            .map_err(OffscreenWindowError::Surface)?,
        ));
        self.widget()
            .draw(
                &crate::widget::WidgetDrawContext::new(staged.clone(), dimensions.bounds())
                    .with_scale(scale)
                    .map_err(OffscreenWindowError::Widget)?
                    .with_direct_surface(true),
            )
            .map_err(OffscreenWindowError::Widget)?;
        let completed = staged.borrow().clone();
        *target.pixels.borrow_mut() = completed;
        self.0.painted.set(false);
        if self.0.clock.borrow().is_none() {
            self.install_clock(crate::frame_pacing::GdkFrameClock::new(), true)?;
        } else {
            self.bind_clock_target()?;
        }
        self.0.damaged.emit(&OffscreenDamage {
            dimensions: target.dimensions,
        });
        Ok(())
    }

    fn allocate(&self, dimensions: PixelDimensions) -> Result<(), OffscreenWindowError> {
        let bounds = |value: u32| {
            i32::try_from(value)
                .map_err(|_| OffscreenWindowError::Window(WindowError::InvalidBounds))
        };
        self.widget()
            .size_allocate(crate::geometry::GdkRectangle {
                x: 0,
                y: 0,
                width: bounds(dimensions.width())?,
                height: bounds(dimensions.height())?,
            })
            .map_err(OffscreenWindowError::Class)
    }

    /// Replaces the repaint clock with a caller-driven one; queued draws then paint into the
    /// surface whenever the caller drives it.
    pub fn attach_frame_clock(
        &self,
        clock: &crate::frame_pacing::GdkFrameClock,
    ) -> Result<(), OffscreenWindowError> {
        if self.0.target.borrow().is_none() {
            return Err(OffscreenWindowError::NotRealized);
        }
        self.install_clock(clock.clone(), false)
    }

    // Layout first follows a changed minimum request (gtk_offscreen_window_check_resize), the
    // widget phases then paint into the target, and after-paint emits damage for a paint.
    fn install_clock(
        &self,
        clock: crate::frame_pacing::GdkFrameClock,
        owned: bool,
    ) -> Result<(), OffscreenWindowError> {
        self.widget().detach_frame_clock();
        self.0.clock.replace(None);
        let weak = Rc::downgrade(&self.0);
        let layout = clock.connect_phase(crate::frame_pacing::GdkFramePhase::Layout, move |_| {
            if let Some(inner) = weak.upgrade() {
                let _ = OffscreenWindow(inner).follow_request();
            }
        });
        let weak = Rc::downgrade(&self.0);
        let after =
            clock.connect_phase(crate::frame_pacing::GdkFramePhase::AfterPaint, move |_| {
                if let Some(inner) = weak.upgrade() {
                    let owner = OffscreenWindow(inner);
                    let target = owner.0.target.borrow().clone();
                    if let (true, Some(target)) = (owner.0.painted.replace(false), target) {
                        owner.0.damaged.emit(&OffscreenDamage {
                            dimensions: target.dimensions,
                        });
                    }
                }
            });
        let mut handlers = vec![layout, after];
        if owned {
            if let Some(context) = self.0.window.window_work_context() {
                let pending = self.0.drive_pending.clone();
                let source = clock.downgrade();
                handlers.push(clock.connect_schedule(move |deadline| {
                    if pending.replace(true) {
                        return;
                    }
                    let pending = pending.clone();
                    let source = source.clone();
                    let deadline = *deadline;
                    context.spawn_local(async move {
                        pending.set(false);
                        if let Some(clock) = source.upgrade() {
                            let now = clock.observe_monotonic_time().unwrap_or(0);
                            let _ = clock.drive_at(deadline.map_or(now, |due| due.max(now)));
                        }
                    });
                }));
            }
        }
        self.0
            .clock
            .replace(Some(OffscreenClock { clock, handlers }));
        self.bind_clock_target()
    }

    fn bind_clock_target(&self) -> Result<(), OffscreenWindowError> {
        let target = self
            .0
            .target
            .borrow()
            .clone()
            .ok_or(OffscreenWindowError::NotRealized)?;
        let clock = self
            .0
            .clock
            .borrow()
            .as_ref()
            .map(|clock| clock.clock.clone())
            .ok_or(OffscreenWindowError::NotRealized)?;
        self.widget()
            .attach_frame_clock(
                &clock,
                Some(
                    crate::widget::WidgetDrawContext::new(
                        target.pixels,
                        target.logical_dimensions.bounds(),
                    )
                    .with_scale(target.surface.device_scale())
                    .map_err(OffscreenWindowError::Widget)?,
                ),
            )
            .map_err(OffscreenWindowError::Widget)
    }

    // Children shown, hidden or added since the last frame are mapped or unmapped first.
    fn follow_request(&self) -> Result<(), OffscreenWindowError> {
        if !self.widget().is_visible() || self.0.rendering.get() {
            return Ok(());
        }
        if self.widget().get_mapped() {
            drive_raster(self.widget().sync_raster_descendants())?;
        }
        let dimensions = self.minimum_dimensions()?;
        let current = self
            .0
            .target
            .borrow()
            .as_ref()
            .map(|target| target.logical_dimensions);
        if current == Some(dimensions) {
            return Ok(());
        }
        self.allocate(dimensions)?;
        self.realize_cpu(dimensions)?;
        self.bind_clock_target()?;
        self.widget()
            .queue_draw()
            .map_err(OffscreenWindowError::Widget)
    }

    /// Reuses a target of equal size; otherwise replaces it with a cleared one and creates or
    /// resizes the offscreen GdkWindow, which keeps its old pixels as gdk_window_resize does.
    fn realize_cpu(
        &self,
        dimensions: PixelDimensions,
    ) -> Result<OffscreenTarget, OffscreenWindowError> {
        let logical_dimensions = dimensions;
        let scale = self.0.window.inner.raster_scale.get();
        let physical = scale
            .damage_rect(dimensions.bounds())
            .map_err(|_| OffscreenWindowError::Window(WindowError::InvalidBounds))?;
        let dimensions = PixelDimensions::new(physical.width(), physical.height())
            .map_err(OffscreenWindowError::Geometry)?;
        if let Some(target) = self.0.target.borrow().as_ref().filter(|target| {
            target.dimensions == dimensions
                && target.logical_dimensions == logical_dimensions
                && target.surface.device_scale() == scale
        }) {
            return Ok(target.clone());
        }
        let pixels = Rc::new(RefCell::new(
            crate::surface::CpuSurface::new(dimensions, crate::surface::RgbaPixel::TRANSPARENT)
                .map_err(OffscreenWindowError::Surface)?,
        ));
        let surface = crate::gdk_cairo::GdkRasterSurface::from_shared_pixels(
            pixels.clone(),
            scale,
            [0.0; 2],
            crate::color::RgbProfile::Srgb,
        )
        .map_err(OffscreenWindowError::Raster)?;
        let target = OffscreenTarget {
            pixels,
            surface,
            dimensions,
            logical_dimensions,
        };
        let retired = self.0.target.replace(Some(target.clone()));
        drop(retired);
        let window = match self.get_window() {
            Some(window) => {
                window
                    .resize(logical_dimensions)
                    .map_err(OffscreenWindowError::Offscreen)?;
                window
            }
            None => self.create_gdk_window(logical_dimensions)?,
        };
        window
            .get_surface()
            .map_err(OffscreenWindowError::Offscreen)?;
        Ok(target)
    }

    // gtk_offscreen_window_realize: a root-parented offscreen window on the widget's display
    // (its screen, else the environment's default screen), whose surface is the CPU target.
    fn create_gdk_window(
        &self,
        dimensions: PixelDimensions,
    ) -> Result<crate::gdk_offscreen::GdkOffscreenWindow, OffscreenWindowError> {
        let widget = self.widget();
        let screen = widget
            .bound_native_screen()
            .map_err(OffscreenWindowError::Native)?
            .or_else(|| self.0.window.environment().default_screen());
        let display = match screen {
            Some(screen) => screen.get_display(),
            None => crate::gdk_desktop::GdkDisplay::new(OFFSCREEN_DISPLAY_NAME)
                .map_err(|_| OffscreenWindowError::NotRealized)?,
        };
        let window = crate::gdk_offscreen::GdkOffscreenWindow::new_at_root(
            &display,
            dimensions,
            self.0.window.inner.raster_scale.get(),
            crate::color::RgbProfile::Srgb,
        )
        .map_err(OffscreenWindowError::Offscreen)?;
        let weak = Rc::downgrade(&self.0);
        window.connect_create_surface(move |query| {
            let inner = weak.upgrade()?;
            let target = inner.target.borrow();
            target
                .as_ref()
                .filter(|target| target.logical_dimensions == query.dimensions)
                .map(|target| target.surface.clone())
        });
        self.0.gdk_window.replace(Some(window.clone()));
        Ok(window)
    }

    fn draw_child(&self, event: &crate::widget::WidgetDraw) -> Result<(), OffscreenWindowError> {
        let Some(child) = self.0.window.child() else {
            return Ok(());
        };
        child
            .widget_state()
            .draw(&event.context)
            .map_err(OffscreenWindowError::Widget)?;
        Ok(())
    }
}

/// Relative resize refusal before the native request task is queued.
#[derive(Debug)]
pub enum WindowRelativeResizeError {
    Native(WindowNativeError),
    MissingContext,
    MissingNative,
    ObsoleteSource,
}

impl Window {
}

/// A native window the body created for itself, with the adapter binding it and the event
/// runtime it was registered with. Release drops the adapter before any native destruction.
struct WindowAutomaticNative {
    adapter: WindowNative,
    native: crate::gdk_window::GdkWindow,
    events: crate::context::EventRuntime,
}

/// A parsed geometry committed to window state: hints with user flags and gravity, and the
/// clamped root position when the string set one.
#[derive(Clone, Copy)]
struct WindowGeometryPlan {
    hints: crate::gdk_window::GdkGeometryHints,
    position: Option<(i32, i32)>,
}

/// Window manager hints requested before realization and written to a created native window.
#[derive(Clone, Copy, Default)]
struct WindowInitialHints {
    type_hint: Option<crate::gdk_window::GdkWindowTypeHint>,
    skip_taskbar: Option<bool>,
}

/// GtkPlug overrides of the GtkWindow class: realization under the socket window (else the
/// root), mapping left to the embedder, and the plug focus handler replacing window focus.
#[derive(Clone)]
pub(crate) struct WindowPlugRole {
    pub(crate) parent: Option<crate::x11::X11PeerWindow>,
    pub(crate) focus: Rc<dyn Fn(&crate::widget::WidgetFocusRequest) -> Result<bool, WidgetError>>,
}

impl Window {
    pub(crate) fn set_plug_role(&self, role: Option<WindowPlugRole>) {
        let retired = self.inner.plug_role.replace(role);
        drop(retired);
    }

    /// XEMBED WINDOW_(DE)ACTIVATE sets is-active and FOCUS_IN/OUT has-toplevel-focus, each
    /// alone, propagating the combined focus to the focus widget like a native focus change.
    pub(crate) fn observe_embedded_focus(&self, toplevel: bool, focused: bool) {
        let state = &self.inner.focus_state;
        let (flag, name) = if toplevel {
            (&state.toplevel, "has-toplevel-focus")
        } else {
            (&state.active, "is-active")
        };
        if flag.replace(focused) == focused {
            return;
        }
        let combined = state.toplevel.get() && state.active.get();
        if state.focused.replace(combined) != combined {
            let _ = self.propagate_focus_state(combined);
        }
        self.notify_property(name);
    }

    /// The (keyval, modifiers) pairs of the window key table: mnemonics, then group accelerators.
    pub(crate) fn key_bindings(&self) -> Result<Vec<AcceleratorKey>, WindowError> {
        Ok(self.key_table()?.iter().map(|entry| entry.key).collect())
    }
}

/// One enable-debugging emission: the window and whether the request toggles.
#[derive(Clone)]
pub struct WindowDebuggingRequest {
    pub window: Window,
    pub toggle: bool,
}

/// The enable-debugging action signal and its replaceable class handler (the virtual method).
#[derive(Default)]
struct WindowDebuggingSignals {
    ordinary: Signal<WindowDebuggingRequest, bool>,
    after: Signal<WindowDebuggingRequest, bool>,
    class: RefCell<Option<Rc<dyn Fn(&Window, bool) -> bool>>>,
}

fn same_native_screen(
    a: &crate::gdk_desktop::GdkNativeScreen,
    b: &crate::gdk_desktop::GdkNativeScreen,
) -> bool {
    a.get_display() == b.get_display() && a.get_root_window() == b.get_root_window()
}

impl Window {

    pub fn connect_enable_debugging(
        &self,
        callback: impl Fn(&WindowDebuggingRequest) -> bool + 'static,
    ) -> HandlerId {
        self.inner.debugging.ordinary.connect(callback)
    }

    pub fn connect_enable_debugging_after(
        &self,
        callback: impl Fn(&WindowDebuggingRequest) -> bool + 'static,
    ) -> HandlerId {
        self.inner.debugging.after.connect(callback)
    }

    pub fn disconnect_enable_debugging(&self, handler: HandlerId) -> bool {
        self.inner.debugging.ordinary.disconnect(handler)
            || self.inner.debugging.after.disconnect(handler)
    }

    pub fn set_enable_debugging_handler(&self, handler: Option<Rc<dyn Fn(&Window, bool) -> bool>>) {
        let retired = self.inner.debugging.class.replace(handler);
        drop(retired);
    }

    pub fn emit_enable_debugging(&self, toggle: bool) -> bool {
        let request = WindowDebuggingRequest {
            window: self.clone(),
            toggle,
        };
        let signals = &self.inner.debugging;
        signals.ordinary.emit_until(&request, |_, _| false);
        let class = signals.class.borrow().clone();
        let mut result = match class {
            Some(handler) => handler(self, toggle),
            None => false,
        };
        signals.after.emit_until(&request, |_, value| {
            result = value;
            false
        });
        result
    }

    /// A GtkDialog's action area, whose buttons gtk_dialog_map consults for the initial focus.
    pub(crate) fn set_dialog_action_area(&self, area: &WidgetState) {
        self.inner
            .dialog_action_area
            .replace(Some(area.downgrade()));
    }


    fn run_subclass_map_step(&self, mapped: bool) {
        let step = self.inner.subclass_map.borrow().clone();
        if let Some(step) = step {
            step(self, mapped);
        }
    }

    pub fn set_has_user_ref_count(&self, setting: bool) {
        if self.widget().is_destroyed() {
            return;
        }
        if self.inner.has_user_ref_count.replace(setting) != setting {
            self.environment().hold_toolkit_reference(self, setting);
        }
    }

    /// gtk_window_set_modal: stores the policy and notifies modal; a bound native window then
    /// reconciles its modal hint and group grab on the window's work context.
    pub fn set_modal(&self, modal: bool) -> Result<(), WindowError> {
        self.live()?;
        let changed = self.get_modal() != modal;
        let context = self.window_work_context();
        match (context, self.native_adapter()) {
            (Some(context), Some(_)) => self
                .configure_owned_presentation(&context, modal)
                .map_err(|_| WindowError::ObsoleteSnapshot)?,
            _ => self.inner.owned_presentation.modal.set(Some(modal)),
        }
        if changed {
            self.notify_property("modal");
        }
        Ok(())
    }


    pub(crate) fn requested_skip_taskbar(&self) -> Option<bool> {
        self.inner.initial_hints.get().skip_taskbar
    }

    /// Type and taskbar hints written to a native window this body creates for itself.
    pub(crate) fn request_initial_hints(
        &self,
        type_hint: Option<crate::gdk_window::GdkWindowTypeHint>,
        skip_taskbar: Option<bool>,
    ) {
        self.inner.initial_hints.set(WindowInitialHints {
            type_hint,
            skip_taskbar,
        });
    }

    /// The decoration context, else the event context of the environment's native services.
    fn window_work_context(&self) -> Option<crate::context::MainContext> {
        self.widget_work_context().or_else(|| {
            self.environment()
                .native_services()
                .map(|services| services.events.context())
        })
    }

    /// GTK's screen property: the bound screen, else the environment's default screen.
    pub fn get_screen(&self) -> Option<crate::gdk_desktop::GdkNativeScreen> {
        self.widget()
            .bound_native_screen()
            .ok()
            .flatten()
            .or_else(|| self.environment().default_screen())
    }

    /// Unmaps and unrealizes, binds the screen, emits screen-changed and notifies screen; a
    /// window that was mapped is realized again through the native services and presented.
    pub async fn set_screen(
        &self,
        screen: &crate::gdk_desktop::GdkNativeScreen,
    ) -> Result<(), WindowNativeError> {
        self.live()?;
        let previous = self.get_screen();
        if previous
            .as_ref()
            .is_some_and(|current| same_native_screen(current, screen))
        {
            return Ok(());
        }
        if screen.get_display().is_closed() {
            return Err(WindowNativeError::Stale);
        }
        let widget = self.widget();
        let was_mapped = widget.get_mapped();
        if was_mapped {
            widget.unmap().await?;
        }
        if widget.get_realized() {
            widget.unrealize().await?;
        }
        self.commit_screen(screen, previous)?;
        if was_mapped {
            widget.realize()?;
            match self.native_adapter() {
                Some(adapter) => adapter.remap().await?,
                None => drop(widget.map().await?),
            }
        }
        Ok(())
    }

    fn commit_screen(
        &self,
        screen: &crate::gdk_desktop::GdkNativeScreen,
        previous: Option<crate::gdk_desktop::GdkNativeScreen>,
    ) -> Result<(), WindowNativeError> {
        self.widget().bind_native_screen(Some(screen))?;
        self.publish_screen(previous)
    }

    // gtk_window_set_screen after the screen is stored: the fullscreen monitor is relative to
    // the old screen, the key hash is rebuilt, then screen-changed and notify::screen run.
    fn publish_screen(
        &self,
        previous: Option<crate::gdk_desktop::GdkNativeScreen>,
    ) -> Result<(), WindowNativeError> {
        self.inner.fullscreen_monitor.set(None);
        self.queue_keys_changed()?;
        self.widget()
            .propagate_screen_changed(previous)
            .map_err(WindowError::from)?;
        self.notify_property("screen");
        Ok(())
    }

    /// Synchronous screen request: get_screen, screen-changed and notify::screen take effect now;
    /// a realized window then re-realizes (re-mapping if it was mapped) on the new screen.
    fn request_screen(
        &self,
        screen: &crate::gdk_desktop::GdkNativeScreen,
    ) -> Result<(), WindowNativeError> {
        let previous = self.get_screen();
        if previous
            .as_ref()
            .is_some_and(|current| same_native_screen(current, screen))
        {
            return Ok(());
        }
        let widget = self.widget();
        if !widget.get_realized() {
            return self.commit_screen(screen, previous);
        }
        if screen.get_display().is_closed() {
            return Err(WindowNativeError::Stale);
        }
        let context = self
            .window_work_context()
            .ok_or(WindowNativeError::Rejected)?;
        let was_mapped = widget.get_mapped();
        widget.retarget_native_screen(screen)?;
        self.publish_screen(previous)?;
        let weak = self.downgrade();
        context.spawn_local(async move {
            if let Some(window) = weak.upgrade() {
                if let Err(error) = window.rerealize(was_mapped).await {
                    window.inner.native_failure.replace(Some(error.into()));
                }
            }
        });
        Ok(())
    }

    // Leaves the current native window and realizes again (mapping if it was mapped), as GTK's
    // unrealize/map pairs in set_screen and set_titlebar.
    async fn rerealize(&self, was_mapped: bool) -> Result<(), WindowNativeError> {
        let widget = self.widget();
        widget.unmap().await?;
        widget.unrealize().await?;
        if was_mapped && widget.is_visible() && !widget.is_destroyed() {
            widget.realize()?;
            match self.native_adapter() {
                Some(adapter) => adapter.remap().await?,
                None => drop(widget.map().await?),
            }
        }
        Ok(())
    }

    /// gtk_window_fullscreen_on_monitor: the monitor must exist on the screen; the window moves
    /// to that screen and requests fullscreen there now, or when it is next realized.
    pub async fn fullscreen_on_monitor(
        &self,
        screen: &crate::gdk_desktop::GdkNativeScreen,
        monitor: usize,
    ) -> Result<(), WindowNativeError> {
        if !screen
            .get_monitor(monitor)
            .is_some_and(|current| current.is_valid())
        {
            return Err(WindowNativeError::WrongProperty);
        }
        self.set_screen(screen).await?;
        self.inner.fullscreen_monitor.set(Some(monitor));
        if let Some(adapter) = self.native_adapter() {
            adapter.fullscreen_on_monitor(screen, monitor).await?;
        }
        Ok(())
    }

    /// The last automatic realization failure of show or a queued screen migration, which have
    /// no error return of their own.
    pub fn take_native_error(&self) -> Option<crate::widget::WidgetNativeError> {
        self.inner.native_failure.borrow_mut().take()
    }

    /// True for a GtkOffscreenWindow's window.
    pub(crate) fn is_offscreen(&self) -> bool {
        self.inner.offscreen.get()
    }

    pub(crate) fn raster_scale_factor(&self) -> crate::scaling::ScaleFactor {
        self.inner.raster_scale.get()
    }

    /// An unrealized toplevel without an adopted window in an environment with services.
    fn creates_own_native(&self) -> bool {
        let widget = self.widget();
        self.get_window_type() == WindowType::Toplevel
            && !widget.has_container_parent()
            && !widget.get_realized()
            && widget.get_window().is_none()
            && self.native_adapter().is_none()
            && !self.inner.offscreen.get()
            && self.environment().native_services().is_some()
    }

    /// Allocates the toplevel at a configure request and remembers it as the last one sent.
    fn allocate_configure_request(
        &self,
        (width, height): (i32, i32),
    ) -> Result<(), crate::widget::WidgetClassError> {
        self.inner.configure_request.set(Some((width, height)));
        self.widget().size_allocate(crate::geometry::GdkRectangle {
            x: 0,
            y: 0,
            width,
            height,
        })
    }

    /// gtk_window_check_resize for a realized toplevel with a bound native window; others keep
    /// the generic reallocation.
    fn toplevel_check_resize(&self) -> Result<bool, crate::widget::WidgetClassError> {
        let widget = self.widget();
        let applies = widget.get_realized()
            && widget.is_visible()
            && !widget.has_container_parent()
            && !self.inner.offscreen.get()
            && self.inner.plug_role.borrow().is_none();
        let Some(adapter) = self.native_adapter().filter(|_| applies) else {
            return Ok(false);
        };
        self.move_resize(&adapter)?;
        Ok(true)
    }

    // gtk_window_move_resize: requests the default size until mapped, then the size grown to the
    // minimum; a new request resizes and allocates at once, else the current size is reallocated.
    fn move_resize(&self, adapter: &WindowNative) -> Result<(), crate::widget::WidgetClassError> {
        let widget = self.widget();
        if let Some(bounds) = adapter.0.physical_bounds.get() {
            let allocation =
                WindowNative::physical_allocation(bounds, adapter.0.native.get_scale_factor())
                    .map_err(|error| crate::widget::WidgetClassError::Drawing(Box::new(error)))?;
            self.inner
                .configure_request
                .set(Some((allocation.width, allocation.height)));
            return widget.size_allocate(allocation);
        }
        let current = widget.allocation();
        let request = if !self.inner.need_default_size.get() {
            let (minimum, _) = widget.get_preferred_size()?;
            (
                current.width.max(minimum.width),
                current.height.max(minimum.height),
            )
        } else {
            self.requested_size()
        };
        let resend = self.inner.configure_request.get() != Some(request);
        if !resend || request == (current.width, current.height) {
            self.inner.configure_request.set(Some(request));
            return widget.size_allocate(current);
        }
        let Some(context) = self.widget_work_context() else {
            return widget.size_allocate(current);
        };
        let (width, height) = request;
        let resized = adapter.clone();
        let weak = self.downgrade();
        context.spawn_local(async move {
            if let Err(error) = resized.resize(f64::from(width), f64::from(height)).await {
                if let Some(window) = weak.upgrade() {
                    window.inner.native_failure.replace(Some(error.into()));
                }
            }
        });
        self.allocate_configure_request(request)
    }

    // The owned presentation of a toplevel show or hide, driven before returning; a failure is
    // kept for take_native_error.
    fn present_visibility_now(&self) {
        let widget = self.widget();
        if widget.is_destroyed() || widget.has_container_parent() {
            return;
        }
        if let Some(adapter) = self.native_adapter() {
            if let Err(error) = adapter.reconcile_owned_presentation_now() {
                self.inner.native_failure.replace(Some(error.into()));
            }
        }
    }

    fn realize_on_show(&self) {
        let widget = self.widget();
        if widget.is_destroyed() || !self.creates_own_native() || self.get_screen().is_none() {
            return;
        }
        if let Err(error) = widget.realize() {
            self.inner.native_failure.replace(Some(error));
        }
    }

    /// GTK's configure request size: the default size raised to the minimum request on set
    /// axes, the natural request on unset ones, in logical pixels.
    fn requested_size(&self) -> (i32, i32) {
        let defaults = self.default_size();
        let unset = crate::widget_layout::Requisition {
            width: 1,
            height: 1,
        };
        let (minimum, natural) = self.widget().get_preferred_size().unwrap_or((unset, unset));
        let axis = |default: i32, minimum: i32, natural: i32| {
            if default > 0 {
                default.max(minimum)
            } else {
                natural
            }
            .max(1)
        };
        (
            axis(defaults.width, minimum.width, natural.width),
            axis(defaults.height, minimum.height, natural.height),
        )
    }

    /// gtk_window_get_size: the mapped allocation, else the configure request size.
    fn current_size(&self) -> (i32, i32) {
        let widget = self.widget();
        if widget.get_mapped() {
            let allocation = widget.allocation();
            return (allocation.width, allocation.height);
        }
        self.requested_size()
    }

    /// The created window's physical geometry: requested size at a position set before
    /// realization (gtk_window_move or parse_geometry), else the root origin.
    fn initial_native_geometry(
        &self,
        scale: crate::scaling::ScaleFactor,
        (width, height): (i32, i32),
    ) -> Result<crate::x11::X11WindowGeometry, crate::widget::WidgetNativeError> {
        let invalid = || crate::widget::WidgetNativeError::Window(WindowError::InvalidBounds);
        let physical = |logical: i32| scale.snap_edge(i64::from(logical)).map_err(|_| invalid());
        let edge = |logical: i32| {
            physical(logical)?
                .try_into()
                .ok()
                .filter(|extent: &u16| *extent > 0)
                .ok_or_else(invalid)
        };
        let coordinate = |logical: i32| -> Result<i16, crate::widget::WidgetNativeError> {
            physical(logical)?.try_into().map_err(|_| invalid())
        };
        let (x, y) = self.inner.initial_position.get().unwrap_or((0, 0));
        Ok(crate::x11::X11WindowGeometry {
            x: coordinate(x)?,
            y: coordinate(y)?,
            width: edge(width)?,
            height: edge(height)?,
        })
    }

    /// Size becomes the default size; negative offsets pick gravity and measure from the far
    /// screen edges. Realized windows move on the work context, others at creation.
    pub fn parse_geometry(&self, text: &str) -> bool {
        let plan = match self.plan_geometry(text) {
            Ok(Some(plan)) => plan,
            Ok(None) => return false,
            Err(error) => {
                self.inner.native_failure.replace(Some(error.into()));
                return true;
            }
        };
        let adapter = self
            .native_adapter()
            .filter(|_| self.widget().get_realized());
        let Some(adapter) = adapter else {
            if plan.position.is_some() {
                self.inner.initial_position.set(plan.position);
            }
            return true;
        };
        let Some(context) = self.window_work_context() else {
            self.inner
                .native_failure
                .replace(Some(WindowNativeError::Rejected.into()));
            return true;
        };
        let weak = self.downgrade();
        context.spawn_local(async move {
            if let Err(error) = adapter.apply_geometry_plan(plan).await {
                if let Some(window) = weak.upgrade() {
                    window.inner.native_failure.replace(Some(error.into()));
                }
            }
        });
        true
    }

    fn plan_geometry(&self, text: &str) -> Result<Option<WindowGeometryPlan>, WindowNativeError> {
        use crate::gdk_window::GdkGravity;
        let Some(specification) = WindowGeometrySpec::parse(text) else {
            return Ok(None);
        };
        let size_set = specification.width.is_some() || specification.height.is_some();
        let width = specification.width.unwrap_or(UNSET_WINDOW_DEFAULT_SIZE);
        let height = specification.height.unwrap_or(UNSET_WINDOW_DEFAULT_SIZE);
        // GTK's internal setter refuses values below -1 without changing either axis.
        if size_set && width >= UNSET_WINDOW_DEFAULT_SIZE && height >= UNSET_WINDOW_DEFAULT_SIZE {
            self.set_default_size(width, height)?;
        }
        let (current_width, current_height) = self.current_size();
        let (screen_width, screen_height) = self.get_screen().map_or((0, 0), |screen| {
            (screen.get_width() as i32, screen.get_height() as i32)
        });
        let mut x = specification.x.unwrap_or(0);
        let mut y = specification.y.unwrap_or(0);
        if specification.from_bottom {
            y = screen_height.wrapping_sub(current_height).wrapping_add(y);
        }
        if specification.from_right {
            x = screen_width.wrapping_sub(current_width).wrapping_add(x);
        }
        let position_set = specification.x.is_some() || specification.y.is_some();
        let mut hints = self.inner.geometry_hints.get();
        if position_set {
            let gravity = match (specification.from_right, specification.from_bottom) {
                (false, false) => GdkGravity::NorthWest,
                (true, false) => GdkGravity::NorthEast,
                (false, true) => GdkGravity::SouthWest,
                (true, true) => GdkGravity::SouthEast,
            };
            let changed = self.get_gravity() != gravity;
            hints.gravity = Some(gravity);
            hints.user_position = true;
            if changed {
                self.inner.geometry_hints.set(hints);
                self.notify_property("gravity");
            }
        }
        if size_set {
            hints.user_size = true;
        }
        self.inner.geometry_hints.set(hints);
        Ok(Some(WindowGeometryPlan {
            hints,
            position: position_set.then_some((x.max(0), y.max(0))),
        }))
    }

    fn is_dialog_window(&self) -> bool {
        self.inner.dialog_action_area.borrow().is_some()
            || self.requested_type_hint() == crate::gdk_window::GdkWindowTypeHint::Dialog
            || (self.get_modal() && self.transient_for().is_some())
    }

    // The bounding shape clips native child surfaces as well as the title bar.
    fn sync_dialog_shape(&self) {
        if !self.is_dialog_window() || self.inner.offscreen.get() {
            return;
        }
        let Some(native) = self.widget().get_window() else {
            return;
        };
        let bounds = self.widget().allocation();
        if bounds.width <= 0 || bounds.height <= 0 {
            return;
        }
        let radius = if self.get_decorated() && !self.is_maximized() && !self.is_fullscreen() {
            12.0
        } else {
            0.0
        };
        let _ = native.queue_rounded_bounding_shape(
            bounds.width as u32,
            bounds.height as u32,
            [radius; 4],
        );
    }

    fn title_icon(&self) -> Option<Arc<crate::image::ImagePixels>> {
        let theme = self.environment().icon_theme();
        let name = match self.widget().style_path_type().name() {
            "GtkFileChooserDialog" => "folder",
            "GtkMessageDialog" => "dialog-information",
            "GtkColorChooserDialog" => "applications-graphics",
            "GtkFontChooserDialog" => "preferences-desktop-font",
            "GtkPrintUnixDialog" => "printer",
            _ => "application-x-executable",
        };
        let pixels = self
            .get_icon()
            .or_else(|| {
                self.get_icon_name()
                    .and_then(|name| theme.load_icon(&name, 20, Default::default()).ok())
            })
            .or_else(|| theme.load_icon(name, 20, Default::default()).ok())
            .or_else(|| self.transient_for()?.get_icon())?;
        crate::image::scale_icon_pixels(pixels, 20, 20).ok()
    }

    fn install_default_csd_titlebar(&self) -> Result<(), WindowError> {
        let bar =
            crate::widget_box::WidgetBox::new(crate::box_layout::BoxOrientation::Horizontal, 6);
        let bar_widget = bar.widget();
        let _ = bar_widget.set_size_request(-1, 34);
        // A translucent bevel follows the application's light or dark background.
        bar_widget.connect_draw(|draw| {
            use crate::surface::RgbaPixel;
            let a = draw.widget.allocation();
            let (x, y) = (i64::from(a.x), i64::from(a.y));
            for (offset, color) in [
                (0, RgbaPixel::new(255, 255, 255, 160)),
                (1, RgbaPixel::new(255, 255, 255, 55)),
                (a.height - 3, RgbaPixel::new(0, 0, 0, 8)),
                (a.height - 2, RgbaPixel::new(0, 0, 0, 16)),
                (a.height - 1, RgbaPixel::new(0, 0, 0, 56)),
            ] {
                if let Ok(line) = PixelRect::new(x, y + i64::from(offset), a.width.max(0) as u32, 1)
                {
                    let _ = draw.context.fill(line, color);
                }
            }
            false
        })?;
        if let Some(pixels) = self.title_icon() {
            let icon = crate::image::Image::new_from_pixels(pixels);
            let _ = icon.widget().set_margin_start(9);
            icon.widget().set_visible(true)?;
            let _ = bar.pack_start(OwnedWidget::new(icon), false, false, 0);
        }
        if let Ok(style) = bar_widget.get_style_context() {
            let _ = style.add_class("default-decoration");
        }
        let initial_title = self
            .snapshot()
            .title
            .as_deref()
            .unwrap_or("")
            .to_owned();
        let title_label = crate::widget::Label::new(initial_title);
        let title_widget = title_label.widget();
        let _ = title_widget.set_alignment(
            crate::widget_layout::WidgetLayoutAxis::Horizontal,
            crate::widget_layout::WidgetAlignment::Center,
        );
        let _ = title_widget.set_alignment(
            crate::widget_layout::WidgetLayoutAxis::Vertical,
            crate::widget_layout::WidgetAlignment::Center,
        );
        if let Ok(style) = title_widget.get_style_context() {
            let _ = style.add_class("title");
        }
        let _ = title_widget.set_visible(true);
        let _ = bar.pack_start(OwnedWidget::new(title_label.clone()), true, true, 0);

        let weak_label = title_label.downgrade();
        let _ = self.connect_changed(move |change| {
            if change.kind == WindowChangeKind::Title {
                if let Some(label) = weak_label.upgrade() {
                    let text = change.after.title.as_deref().unwrap_or("");
                    let _ = label.set_text(text);
                }
            }
        });

        let make_button = |glyph: &str, extra_class: &str| -> crate::widget::Button {
            let btn = crate::widget::Button::new_with_label(glyph);
            let w = btn.widget();
            let _ = w.set_can_focus(false);
            let _ = w.set_size_request(24, 24);
            let _ = w.set_alignment(
                crate::widget_layout::WidgetLayoutAxis::Vertical,
                crate::widget_layout::WidgetAlignment::Center,
            );
            if let Ok(style) = w.get_style_context() {
                let _ = style.add_class("titlebutton");
                let _ = style.add_class(extra_class);
            }
            let _ = w.set_visible(true);
            btn
        };

        let controls = crate::widget_box::WidgetBox::new(
            crate::box_layout::BoxOrientation::Horizontal,
            6,
        );
        let _ = controls.widget().set_margin_end(6);
        let _ = controls.widget().set_visible(true);

        // Minimize button
        let min_btn = make_button("−", "minimize");
        let weak_win = self.downgrade();
        let _ = min_btn.connect_clicked(move |_| {
            let Some(win) = weak_win.upgrade() else {
                return;
            };
            let Some(adapter) = win.native_adapter() else {
                return;
            };
            let Some(ctx) = win.window_work_context() else {
                return;
            };
            ctx.spawn_local(async move {
                let _ = adapter.iconify().await;
            });
        });
        let _ = controls.pack_start(OwnedWidget::new(min_btn), false, false, 0);

        // Maximize / Restore button (resizable windows only)
        if self.resizable() {
            let max_btn = make_button("□", "maximize");
            let weak_win = self.downgrade();
            let _ = max_btn.connect_clicked(move |_| {
                let Some(win) = weak_win.upgrade() else {
                    return;
                };
                let Some(adapter) = win.native_adapter() else {
                    return;
                };
                let Some(ctx) = win.window_work_context() else {
                    return;
                };
                ctx.spawn_local(async move {
                    if adapter.is_maximized().await.unwrap_or(false) {
                        let _ = adapter.unmaximize().await;
                    } else {
                        let _ = adapter.maximize().await;
                    }
                });
            });
            let _ = controls.pack_start(OwnedWidget::new(max_btn), false, false, 0);
        }

        // Close button
        if self.deletable() {
            let close_btn = make_button("×", "close");
            let weak_win = self.downgrade();
            let _ = close_btn.connect_clicked(move |_| {
                if let Some(win) = weak_win.upgrade() {
                    let _ = win.close_attached();
                }
            });
            let _ = controls.pack_start(OwnedWidget::new(close_btn), false, false, 0);
        }

        let _ = bar.pack_end(OwnedWidget::new(controls), false, false, 0);
        let _ = bar_widget.set_visible(true);
        let _ = self.set_titlebar(Some(&OwnedWidget::new(bar)))?;
        Ok(())
    }

    fn realize_native_toplevel(&self) -> Result<(), crate::widget::WidgetNativeError> {
        use crate::widget::WidgetNativeError as E;
        let services = self
            .environment()
            .native_services()
            .ok_or(E::MissingWindow)?;
        let screen = match self.widget().bound_native_screen()? {
            Some(screen) => screen,
            None => services
                .displays
                .get_default_screen()
                .ok_or(E::MissingWindow)?,
        };
        let display = services
            .displays
            .list_displays()
            .into_iter()
            .find(|display| display.identity() == screen.get_display())
            .ok_or(E::StaleOperation)?;
        let windows = crate::gdk_window::GdkWindowDisplay::from_native(&display)?;
        let scale = screen.get_root_scale_factor();
        // gtk_window_realize: allocate the tree, measured on its screen, at the configure request
        // and create the window at that size; a failed allocation stays queued for layout.
        self.widget().adopt_native_screen(&screen)?;
        // The native binding below adopts the screen's settings. Bound here, the tree is
        // measured once with them instead of again after their announcement.
        if self.widget().bound_settings()?.is_none() {
            if let Ok(settings) = screen.get_settings() {
                self.widget().set_settings(Some(settings))?;
            }
        }
        // On Wayland compositors without server-side decorations (e.g. GNOME Mutter),
        // automatically install a built-in CSD titlebar for normal decorated toplevels so the
        // window has title text, drag-to-move, edge resize, and minimize/maximize/close controls.
        if (self.is_dialog_window() || !display.worker().supports_server_decorations())
            && self.get_window_type() == WindowType::Toplevel
            && self.get_decorated()
            && self.inner.plug_role.borrow().is_none()
            && self.snapshot().titlebar.is_none()
        {
            let _ = self.install_default_csd_titlebar();
        }
        let request = self.requested_size();
        let _ = self.allocate_configure_request(request);
        let geometry = self.initial_native_geometry(scale, request)?;
        self.enable_requested_csd(&screen)
            .map_err(|_| E::StaleOperation)?;
        let events = self.toplevel_realize_events();
        // gtk_window_enable_csd selects the RGBA visual for client-side shadows.
        let visual = match screen.get_rgba_visual().filter(|_| {
            self.inner.csd_rgba.get() || (self.is_dialog_window() && display.worker().is_wayland())
        }) {
            Some(visual) => visual.native_description(),
            None => screen.get_system_visual().native_description(),
        };
        let parent = self
            .inner
            .plug_role
            .borrow()
            .as_ref()
            .and_then(|role| role.parent);
        let owner = self.clone();
        let worker = display.worker();
        worker
            .wait_native(async move {
                let created = windows
                    .create_output_with_events(
                        parent.unwrap_or_else(|| screen.get_root_window()),
                        geometry,
                        events,
                        scale,
                        visual,
                        false,
                    )
                    .await?;
                let native = created.window;
                let result = owner
                    .adopt_automatic_native(&native, &screen, &display, &services)
                    .await;
                if result.is_err() {
                    owner.rollback_automatic_native(&native);
                }
                result
            })
            .map_err(|_| E::StaleOperation)?
    }

    /// gtk_window_realize's mask (gtk_plug_realize's for a plug) over the widget's events; a
    /// decorated client-side decorated window also selects pointer motion.
    fn toplevel_realize_events(&self) -> crate::gdk_event::GdkEventMask {
        let events = self.widget().get_events();
        if self.inner.plug_role.borrow().is_some() {
            return events.union(CHILD_PLUG_EVENTS);
        }
        let client_decorated =
            self.inner.csd_requested.get() || self.snapshot().client_decorations_requested();
        let events = events.union(TOPLEVEL_REALIZE_EVENTS);
        if self.get_decorated() && client_decorated {
            return events.union(crate::gdk_event::GdkEventMask::POINTER_MOTION);
        }
        events
    }

    async fn adopt_automatic_native(
        &self,
        native: &crate::gdk_window::GdkWindow,
        screen: &crate::gdk_desktop::GdkNativeScreen,
        display: &crate::gdk_desktop::GdkNativeDisplay,
        services: &crate::window_group::WindowNativeServices,
    ) -> Result<(), crate::widget::WidgetNativeError> {
        if self.inner.plug_role.borrow().is_none() {
            native.register_delete_protocol().await?;
        }
        let widget = self.widget();
        widget.adopt_native_screen(screen)?;
        widget.set_has_window(true)?;
        widget.set_window(Some(native.clone()))?;
        widget.register_window(native.clone())?;
        self.sync_dialog_shape();
        WindowNative::initialize_wm_class(self, native, display).await?;
        let hints = self.inner.initial_hints.get();
        if let Some(hint) = hints.type_hint {
            native.set_type_hint(hint).await?;
        }
        if let Some(skip) = hints.skip_taskbar {
            native.set_skip_taskbar_hint(skip).await?;
        }
        if let Some(monitor) = self.inner.fullscreen_monitor.get() {
            native.fullscreen_on_monitor(screen, monitor).await?;
        }
        widget.set_realized(true)?;
        let adapter = WindowNative::bind(self, native, display).await?;
        let geometry = self.inner.geometry_hints.get();
        if geometry.gravity.is_some() || geometry.user_position || geometry.user_size {
            adapter.set_geometry_hints(geometry).await?;
        }
        self.inner
            .automatic_native
            .replace(Some(WindowAutomaticNative {
                adapter,
                native: native.clone(),
                events: services.events.clone(),
            }));
        services
            .events
            .register_owned_native_window(native, &widget)
            .await
            .map_err(|_| crate::widget::WidgetNativeError::StaleOperation)?;
        if display
            .get_monitor(0)
            .is_some_and(|monitor| monitor.native_output().native_id() != 0)
        {
            display
                .watch_output_changes()
                .await
                .map_err(|_| crate::widget::WidgetNativeError::StaleOperation)?;
        }
        native.set_follow_output_scale(true).await?;
        self.configure_owned_presentation(&services.events.context(), self.get_modal())?;
        Ok(())
    }

    fn rollback_automatic_native(&self, native: &crate::gdk_window::GdkWindow) {
        self.release_automatic_native(false);
        let widget = self.widget();
        let current = widget
            .get_window()
            .is_some_and(|window| window.native_window() == native.native_window());
        if current {
            let _ = widget.set_realized(false);
            let _ = widget.unregister_window(native);
            let _ = widget.set_window(None);
        }
        let _ = native.destroy_queued();
    }

    /// Drops the self-created adapter and event registration; destruction also queues the
    /// native window's retirement, which unrealization performs itself.
    fn release_automatic_native(&self, destroy: bool) {
        let retired = self.inner.automatic_native.borrow_mut().take();
        let Some(WindowAutomaticNative {
            adapter,
            native,
            events,
        }) = retired
        else {
            return;
        };
        drop(adapter);
        if let Ok(window) = crate::gdk_device::GdkDeviceWindow::new(
            &native.get_display(),
            u64::from(native.native_window().id()),
        ) {
            events.unregister_window(&window);
        }
        if destroy && !native.is_destroyed() {
            let _ = native.destroy_queued();
        }
    }
}

thread_local! {
    static LIVE_WINDOWS: RefCell<Vec<Weak<Inner>>> = const { RefCell::new(Vec::new()) };
}

fn register_live_window(inner: &Rc<Inner>) {
    LIVE_WINDOWS.with(|slot| {
        let mut windows = slot.borrow_mut();
        windows.retain(|weak| weak.strong_count() > 0);
        windows.push(Rc::downgrade(inner));
    });
}

pub(crate) fn notify_global_gpu_preference_changed() {
    let windows: Vec<Window> = LIVE_WINDOWS.with(|slot| {
        let mut list = slot.borrow_mut();
        list.retain(|weak| weak.strong_count() > 0);
        list.iter()
            .filter_map(|weak| weak.upgrade().map(|inner| Window { inner }))
            .collect()
    });
    for window in windows {
        if window.inner.gpu_preference.get().is_some() {
            continue;
        }
        if let Some(native) = window.widget().get_window() {
            if native.gpu_preference_override().is_none() {
                native.reset_gpu_presenter();
            }
        }
        let _ = window.widget().queue_draw();
    }
}

#[cfg(test)]
mod csd_tests {
    use super::{Window, csd_resize_edge};
    use crate::x11::X11ResizeEdge;

    #[test]
    fn default_csd_titlebar_installs_and_syncs_title() {
        let win = Window::new();
        win.set_title(Some("Initial Title")).expect("set_title");
        assert!(win.snapshot().titlebar.is_none());
        win.install_default_csd_titlebar()
            .expect("install default CSD titlebar");
        assert!(win.snapshot().titlebar.is_some());
        assert!(win.snapshot().client_decorations_requested());
        let tb = win
            .snapshot()
            .titlebar
            .as_ref()
            .expect("titlebar present")
            .object
            .widget_state();
        assert!(tb.get_style_context().expect("style").has_class("default-decoration"));
        assert!(tb.get_style_context().expect("style").has_class("titlebar"));
        win.set_title(Some("Updated Title")).expect("update title");
        assert_eq!(win.snapshot().title.as_deref(), Some("Updated Title"));
    }

    #[test]
    fn csd_resize_edge_detects_corners_edges_and_interior() {
        assert_eq!(csd_resize_edge(2.0, 2.0, 800, 600), Some(X11ResizeEdge::NorthWest));
        assert_eq!(csd_resize_edge(798.0, 2.0, 800, 600), Some(X11ResizeEdge::NorthEast));
        assert_eq!(csd_resize_edge(2.0, 598.0, 800, 600), Some(X11ResizeEdge::SouthWest));
        assert_eq!(csd_resize_edge(798.0, 598.0, 800, 600), Some(X11ResizeEdge::SouthEast));
        assert_eq!(csd_resize_edge(2.0, 300.0, 800, 600), Some(X11ResizeEdge::West));
        assert_eq!(csd_resize_edge(798.0, 300.0, 800, 600), Some(X11ResizeEdge::East));
        assert_eq!(csd_resize_edge(400.0, 2.0, 800, 600), Some(X11ResizeEdge::North));
        assert_eq!(csd_resize_edge(400.0, 598.0, 800, 600), Some(X11ResizeEdge::South));
        assert_eq!(csd_resize_edge(400.0, 300.0, 800, 600), None);
    }
}
impl Window {
    pub(crate) fn set_subclass_map_step(&self, step: Option<WindowSubclassMapStep>) {
        let retired = self.inner.subclass_map.replace(step);
        drop(retired);
    }
    pub(crate) fn requested_type_hint(&self) -> crate::gdk_window::GdkWindowTypeHint {
        let hints = self.inner.initial_hints.get();
        hints
            .type_hint
            .unwrap_or(crate::gdk_window::GdkWindowTypeHint::Normal)
    }
}
