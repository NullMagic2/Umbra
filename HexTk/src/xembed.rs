//! Module: hex_toolkit.xembed
//! Purpose: Own GtkPlug and GtkSocket XEMBED embedding over the native X11 display.
//! Created: 2026-11-07
//! Architecture: Plug is a Window body whose automatic native window is created under its
//! socket (else the root) and publishes _XEMBED_INFO; Socket is a windowed widget selecting
//! substructure redirection that reparents, sizes, maps, focuses and forwards keys to its plug.
//! Both read every polled event through the display native filter, as GTK's gdk filters do.
//! The environment XEmbedState registers same-process plugs and sockets and the current
//! message stack. GTK 3.24 gtkplug.c, gtksocket.c and gtkxembed.c define the behavior.

use crate::accelerator::{
    AcceleratorClosure, AcceleratorFlags, AcceleratorGroup, AcceleratorKey, AcceleratorPolicy,
};
use crate::gdk_desktop::{GdkDisplay, GdkNativeDisplay};
use crate::gdk_event::{GdkEvent, GdkEventPayload, GdkEventType};
use crate::scaling::ScaleFactor;
use crate::signal::{HandlerId, Signal};
use crate::widget::{
    WidgetClass, WidgetClassError, WidgetError, WidgetEvent, WidgetFocusDirection,
    WidgetFocusRequest, WidgetNativeError, WidgetNativeLifecycleKind, WidgetParentEvent,
    WidgetState,
};
use crate::widget_layout::WidgetAxisSize;
use crate::widget_object::{OwnedWidget, WidgetObject};
use crate::window::{WeakWindow, Window, WindowNative, WindowPlugRole, WindowType};
use crate::window_group::{WindowEnvironment, WindowGroup};
use crate::x11::{
    X11Atom, X11AtomName, X11DesktopOperation, X11DesktopResult, X11Event, X11EventKind,
    X11EventMask, X11NativeDesktopOperation, X11NativeDesktopResult, X11PeerCoreOperation,
    X11PeerWindow, X11PropertyData, X11Window, X11WindowGeometry, X11WindowMapState,
};
use crate::x11_worker::{X11Operation, X11OperationResult};
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

pub const XEMBED_PROTOCOL_VERSION: u32 = 1;
pub const XEMBED_MAPPED: u32 = 1;
const XEMBED_INFO_ATOM_NAME: &[u8] = b"_XEMBED_INFO";
const XEMBED_MESSAGE_ATOM_NAME: &[u8] = b"_XEMBED";
const WM_NORMAL_HINTS_ATOM_NAME: &[u8] = b"WM_NORMAL_HINTS";
const WM_SIZE_HINTS_ATOM_NAME: &[u8] = b"WM_SIZE_HINTS";
const XEMBED_MESSAGE_FORMAT: u8 = 32;
const XEMBED_INFO_WORDS: u32 = 2;
const WORD_BYTES: usize = 4;

const XEMBED_EMBEDDED_NOTIFY: u32 = 0;
const XEMBED_WINDOW_ACTIVATE: u32 = 1;
const XEMBED_WINDOW_DEACTIVATE: u32 = 2;
const XEMBED_REQUEST_FOCUS: u32 = 3;
const XEMBED_FOCUS_IN: u32 = 4;
const XEMBED_FOCUS_OUT: u32 = 5;
const XEMBED_FOCUS_NEXT: u32 = 6;
const XEMBED_FOCUS_PREV: u32 = 7;
const XEMBED_MODALITY_ON: u32 = 10;
const XEMBED_MODALITY_OFF: u32 = 11;
const XEMBED_GTK_GRAB_KEY: u32 = 108;
const XEMBED_GTK_UNGRAB_KEY: u32 = 109;
const XEMBED_FOCUS_CURRENT: u32 = 0;
const XEMBED_FOCUS_FIRST: u32 = 1;
const XEMBED_FOCUS_LAST: u32 = 2;
const XEMBED_FOCUS_WRAPAROUND: u32 = 1;
// The embedder's -1 version word: the plug published no usable _XEMBED_INFO.
const XEMBED_VERSION_UNKNOWN: u32 = u32::MAX;

const EVENT_CREATE_NOTIFY: u8 = 16;
const EVENT_MAP_REQUEST: u8 = 20;
const EVENT_CONFIGURE_REQUEST: u8 = 23;
const REQUEST_PARENT_OFFSET: usize = 4;
const REQUEST_WINDOW_OFFSET: usize = 8;
const CONFIGURE_REQUEST_MASK_OFFSET: usize = 26;
const CONFIGURE_POSITION_MASK: u16 = 0x0003;
const CONFIGURE_SIZE_MASK: u16 = 0x000c;
// gtksocket-x11.c: NotifyNormal + 20 marks a FocusIn sent by an app that wants focus.
const EMBEDDED_APP_WANTS_FOCUS: u8 = 20;

const WM_SIZE_HINTS_WORDS: u32 = 18;
const WM_SIZE_HINTS_MIN_SIZE: u32 = 1 << 4;
const WM_SIZE_HINTS_BASE_SIZE: u32 = 1 << 8;
const WM_SIZE_HINTS_MIN_WIDTH: usize = 5;
const WM_SIZE_HINTS_MIN_HEIGHT: usize = 6;
const WM_SIZE_HINTS_BASE_WIDTH: usize = 15;
const WM_SIZE_HINTS_BASE_HEIGHT: usize = 16;
const MIN_PLUG_REQUEST: i32 = 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum XEmbedErrorKind {
    Destroyed,
    WrongDisplay,
    WrongNativeWindow,
    WrongReply,
    Busy,
    Stale,
    Context,
    Native,
    /// The socket is not inside a toplevel Window.
    NotAnchored,
}

#[derive(Debug)]
pub struct XEmbedError {
    pub kind: XEmbedErrorKind,
    source: Option<Box<dyn std::error::Error>>,
}

impl XEmbedError {
    fn new(kind: XEmbedErrorKind) -> Self {
        Self { kind, source: None }
    }

    fn source(kind: XEmbedErrorKind, source: impl std::error::Error + 'static) -> Self {
        Self {
            kind,
            source: Some(Box::new(source)),
        }
    }

    fn native(source: impl std::error::Error + 'static) -> Self {
        Self::source(XEmbedErrorKind::Native, source)
    }
}

impl std::fmt::Display for XEmbedError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "XEmbed: {:?}", self.kind)
    }
}

impl std::error::Error for XEmbedError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source.as_deref()
    }
}

fn wrong_reply<T>() -> Result<T, XEmbedError> {
    Err(XEmbedError::new(XEmbedErrorKind::WrongReply))
}

async fn request(
    display: &GdkNativeDisplay,
    operation: X11Operation,
) -> Result<X11OperationResult, XEmbedError> {
    display
        .worker()
        .submit(operation)
        .map_err(|error| XEmbedError::native(error.error))?
        .await
        .map_err(XEmbedError::native)
}

async fn desktop(
    display: &GdkNativeDisplay,
    operation: X11DesktopOperation,
) -> Result<X11DesktopResult, XEmbedError> {
    match request(display, X11Operation::Desktop(operation)).await? {
        X11OperationResult::Desktop(result) => Ok(result),
        _ => wrong_reply(),
    }
}

async fn intern(display: &GdkNativeDisplay, name: &[u8]) -> Result<X11Atom, XEmbedError> {
    let name = X11AtomName::new(name.to_vec()).map_err(XEmbedError::native)?;
    let operation = X11Operation::InternAtom {
        name,
        only_if_exists: false,
    };
    match request(display, operation).await? {
        X11OperationResult::AtomInterned(atom) => atom.map_or_else(wrong_reply, Ok),
        _ => wrong_reply(),
    }
}

// Event handlers issue requests synchronously on the display worker, as Xlib calls block.
fn desktop_now(
    display: &GdkNativeDisplay,
    operation: X11DesktopOperation,
) -> Result<X11DesktopResult, XEmbedError> {
    display
        .worker()
        .wait_native(desktop(display, operation))
        .map_err(XEmbedError::native)?
}

fn intern_now(display: &GdkNativeDisplay, name: &[u8]) -> Result<X11Atom, XEmbedError> {
    display
        .worker()
        .wait_native(intern(display, name))
        .map_err(XEmbedError::native)?
}

fn peer_now(display: &GdkNativeDisplay, id: u32) -> Result<X11PeerWindow, XEmbedError> {
    match desktop_now(display, X11DesktopOperation::PeerWindow { id })? {
        X11DesktopResult::PeerWindow(peer) => Ok(peer),
        _ => wrong_reply(),
    }
}

fn peer_map_state(
    display: &GdkNativeDisplay,
    window: X11PeerWindow,
) -> Result<X11WindowMapState, XEmbedError> {
    match desktop_now(display, X11DesktopOperation::PeerAttributes { window })? {
        X11DesktopResult::Attributes(attributes) if !attributes.input_only => {
            Ok(attributes.map_state)
        }
        X11DesktopResult::Attributes(_) => {
            Err(XEmbedError::new(XEmbedErrorKind::WrongNativeWindow))
        }
        _ => wrong_reply(),
    }
}

fn peer_core(
    display: &GdkNativeDisplay,
    window: X11PeerWindow,
    operation: X11PeerCoreOperation,
) -> Result<(), XEmbedError> {
    let operation = X11NativeDesktopOperation::PeerCore { window, operation };
    match desktop_now(display, X11DesktopOperation::Native(operation))? {
        X11DesktopResult::Native(
            X11NativeDesktopResult::Sent(_) | X11NativeDesktopResult::Done,
        ) => Ok(()),
        _ => wrong_reply(),
    }
}

fn words_of(bytes: &[u8]) -> Vec<u32> {
    bytes
        .chunks_exact(WORD_BYTES)
        .map(|word| u32::from_le_bytes([word[0], word[1], word[2], word[3]]))
        .collect()
}

/// Reads up to length 32-bit words of a property of the given type; None when absent.
fn read_words(
    display: &GdkNativeDisplay,
    window: X11PeerWindow,
    property: X11Atom,
    property_type: X11Atom,
    length: u32,
) -> Result<Option<Vec<u32>>, XEmbedError> {
    let operation = X11NativeDesktopOperation::PropertyGet {
        window,
        property,
        expected_type: Some(property_type),
        offset: 0,
        length,
        delete: false,
    };
    let X11DesktopResult::Native(X11NativeDesktopResult::Property(reply)) =
        desktop_now(display, X11DesktopOperation::Native(operation))?
    else {
        return wrong_reply();
    };
    if reply.property_type != Some(property_type) || reply.format != XEMBED_MESSAGE_FORMAT {
        return Ok(None);
    }
    Ok(reply.data.map(|data| words_of(data.encoded())))
}

/// xembed_get_info: the published protocol version and flags.
fn read_info(
    display: &GdkNativeDisplay,
    window: X11PeerWindow,
    info_atom: X11Atom,
) -> Result<Option<(u32, u32)>, XEmbedError> {
    let words = read_words(display, window, info_atom, info_atom, XEMBED_INFO_WORDS)?;
    Ok(words
        .filter(|words| words.len() >= XEMBED_INFO_WORDS as usize)
        .map(|words| (words[0], words[1])))
}

/// xembed_set_info: writes the protocol version and flags on an owned window.
fn write_info(
    display: &GdkNativeDisplay,
    window: X11Window,
    info_atom: X11Atom,
    flags: u32,
) -> Result<(), XEmbedError> {
    let data = X11PropertyData::from_words(vec![XEMBED_PROTOCOL_VERSION, flags])
        .map_err(XEmbedError::native)?;
    let operation = X11Operation::ChangeProperty {
        window,
        property: info_atom,
        property_type: info_atom,
        data,
    };
    match display
        .worker()
        .wait_native(request(display, operation))
        .map_err(XEmbedError::native)??
    {
        X11OperationResult::PropertyChanged(_) => Ok(()),
        _ => wrong_reply(),
    }
}

/// One _XEMBED client message body after its timestamp.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct XEmbedMessage {
    message: u32,
    detail: u32,
    data1: u32,
    data2: u32,
}

impl XEmbedMessage {
    const fn new(message: u32, detail: u32, data1: u32, data2: u32) -> Self {
        Self {
            message,
            detail,
            data1,
            data2,
        }
    }

    /// The message an event carries when it is an _XEMBED client message to window.
    fn decode(event: &X11Event, window: u32, atom: X11Atom) -> Option<Self> {
        let X11EventKind::ClientMessage {
            window: target,
            message_type,
            format,
            data,
        } = &event.kind
        else {
            return None;
        };
        if *target != window || *message_type != atom.id() || *format != XEMBED_MESSAGE_FORMAT {
            return None;
        }
        let words = words_of(data);
        Some(Self::new(words[1], words[2], words[3], words[4]))
    }
}

/// _gtk_xembed_send_message: a 32-bit _XEMBED client message to recipient with no event mask.
fn send_message(
    display: &GdkNativeDisplay,
    message_atom: X11Atom,
    recipient: X11PeerWindow,
    time: u32,
    message: XEmbedMessage,
) -> Result<(), XEmbedError> {
    let operation = X11DesktopOperation::ClientMessage {
        destination: recipient,
        window: recipient,
        message_type: message_atom,
        payload: [
            time,
            message.message,
            message.detail,
            message.data1,
            message.data2,
        ],
    };
    match desktop_now(display, operation)? {
        X11DesktopResult::Sent(_) => Ok(()),
        _ => wrong_reply(),
    }
}

fn raw_word(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn raw_half(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn event_time(environment: &WindowEnvironment) -> u32 {
    environment
        .native_services()
        .map_or(0, |services| services.events.get_current_event_time())
}

fn widget_error(error: crate::window::WindowError) -> WidgetError {
    match error {
        crate::window::WindowError::Widget(error) => error,
        _ => WidgetError::HierarchyUnavailable,
    }
}

fn backward(direction: WidgetFocusDirection) -> bool {
    matches!(
        direction,
        WidgetFocusDirection::Up | WidgetFocusDirection::Left | WidgetFocusDirection::TabBackward
    )
}

/// A native object registered by display and protocol window ID.
struct XEmbedEntry<T> {
    display: GdkDisplay,
    id: u32,
    object: T,
}

/// Environment-wide XEMBED state: same-process sockets and plugs by window, and the stack of
/// messages being handled, whose focus flags carry wrap-around (gtkxembed.c current messages).
#[derive(Default)]
pub(crate) struct XEmbedState {
    sockets: RefCell<Vec<XEmbedEntry<WeakSocket>>>,
    plugs: RefCell<Vec<XEmbedEntry<WeakPlug>>>,
    current: RefCell<Vec<XEmbedMessage>>,
}

struct XEmbedMessageScope<'a>(&'a XEmbedState);

impl Drop for XEmbedMessageScope<'_> {
    fn drop(&mut self) {
        self.0.current.borrow_mut().pop();
    }
}

impl XEmbedState {
    fn socket(&self, display: &GdkDisplay, id: u32) -> Option<Socket> {
        let mut sockets = self.sockets.borrow_mut();
        sockets.retain(|entry| entry.object.upgrade().is_some());
        sockets
            .iter()
            .find(|entry| entry.id == id && entry.display == *display)
            .and_then(|entry| entry.object.upgrade())
    }

    fn plug(&self, display: &GdkDisplay, id: u32) -> Option<Plug> {
        let mut plugs = self.plugs.borrow_mut();
        plugs.retain(|entry| entry.object.upgrade().is_some());
        plugs
            .iter()
            .find(|entry| entry.id == id && entry.display == *display)
            .and_then(|entry| entry.object.upgrade())
    }

    fn is_plug_window(&self, window: &Window) -> bool {
        self.plugs.borrow().iter().any(|entry| {
            entry
                .object
                .upgrade()
                .is_some_and(|plug| plug.widget().shares_state_with(&window.widget()))
        })
    }

    fn register_socket(&self, display: GdkDisplay, id: u32, socket: &Socket) {
        self.unregister_socket(&display, id);
        let object = socket.downgrade();
        self.sockets.borrow_mut().push(XEmbedEntry {
            display,
            id,
            object,
        });
    }

    fn unregister_socket(&self, display: &GdkDisplay, id: u32) {
        self.sockets
            .borrow_mut()
            .retain(|entry| entry.id != id || entry.display != *display);
    }

    fn register_plug(&self, display: GdkDisplay, id: u32, plug: &Plug) {
        self.unregister_plug(&display, id);
        let object = plug.downgrade();
        self.plugs.borrow_mut().push(XEmbedEntry {
            display,
            id,
            object,
        });
    }

    fn unregister_plug(&self, display: &GdkDisplay, id: u32) {
        self.plugs
            .borrow_mut()
            .retain(|entry| entry.id != id || entry.display != *display);
    }

    fn push(&self, message: XEmbedMessage) -> XEmbedMessageScope<'_> {
        self.current.borrow_mut().push(message);
        XEmbedMessageScope(self)
    }

    /// Wrap-around flags a focus message inherits from the focus message being handled.
    fn focus_flags(&self) -> u32 {
        self.current
            .borrow()
            .last()
            .map_or(0, |current| match current.message {
                XEMBED_FOCUS_IN | XEMBED_FOCUS_NEXT | XEMBED_FOCUS_PREV => {
                    current.data1 & XEMBED_FOCUS_WRAPAROUND
                }
                _ => 0,
            })
    }

    fn focus_wrapped(&self) -> bool {
        self.current
            .borrow()
            .last()
            .is_some_and(|current| current.data1 & XEMBED_FOCUS_WRAPAROUND != 0)
    }

    fn set_focus_wrapped(&self) {
        if let Some(current) = self.current.borrow_mut().last_mut() {
            current.data1 |= XEMBED_FOCUS_WRAPAROUND;
        }
    }
}

fn same_display(native: &WindowNative, display: &GdkNativeDisplay) -> Result<(), XEmbedError> {
    let window = native.native_window();
    if display.is_closed()
        || window.get_display() != display.identity()
        || !window
            .native_display()
            .worker()
            .shares_connection_with(&display.worker())
    {
        return Err(XEmbedError::new(XEmbedErrorKind::WrongDisplay));
    }
    Ok(())
}

#[derive(Clone)]
pub struct XEmbedSocketWindow {
    display: GdkDisplay,
    peer: X11PeerWindow,
}

impl XEmbedSocketWindow {
    pub fn get_display(&self) -> GdkDisplay {
        self.display.clone()
    }

    pub fn get_id(&self) -> u32 {
        self.peer.id()
    }

    pub fn native_peer(&self) -> X11PeerWindow {
        self.peer
    }
}

pub type XEmbedPlugWindow = XEmbedSocketWindow;

pub enum PlugPropertyValue {
    Embedded(bool),
    SocketWindow(Option<XEmbedSocketWindow>),
}

pub trait PlugClass {
    fn embedded(&self, _plug: &Plug) {}
}

/// The realized plug's native window, atoms and display filter, removed on drop.
struct PlugNative {
    display: GdkNativeDisplay,
    window: X11Window,
    root: X11PeerWindow,
    info_atom: X11Atom,
    message_atom: X11Atom,
    filter: HandlerId,
}

impl Drop for PlugNative {
    fn drop(&mut self) {
        self.display.remove_native_filter(self.filter);
    }
}

type PlugFocus = Rc<dyn Fn(&WidgetFocusRequest) -> Result<bool, WidgetError>>;

struct PlugInner {
    window: Window,
    role_focus: Option<PlugFocus>,
    socket: RefCell<Option<XEmbedSocketWindow>>,
    local_socket: RefCell<Option<WeakSocket>>,
    native: RefCell<Option<Rc<PlugNative>>>,
    grabbed_keys: RefCell<Option<Vec<AcceleratorKey>>>,
    modality_group: RefCell<Option<WindowGroup>>,
    modality_window: RefCell<Option<Window>>,
    class: RefCell<Option<Rc<dyn PlugClass>>>,
    embedded: Signal<Plug>,
    embedded_after: Signal<Plug>,
    lifecycle: RefCell<Vec<(WidgetNativeLifecycleKind, HandlerId)>>,
    keys_handler: Cell<Option<HandlerId>>,
    focus_handler: Cell<Option<HandlerId>>,
    failure: RefCell<Option<XEmbedError>>,
    retired: Cell<bool>,
}

impl PlugInner {
    fn disconnect(&self) {
        let widget = self.window.widget();
        for (kind, handler) in self.lifecycle.borrow_mut().drain(..) {
            widget.disconnect_native_lifecycle(kind, handler);
        }
        if let Some(handler) = self.keys_handler.take() {
            self.window.disconnect_keys_changed(handler);
        }
        if let Some(handler) = self.focus_handler.take() {
            self.window.disconnect_set_focus(handler);
        }
    }
}

impl Drop for PlugInner {
    fn drop(&mut self) {
        self.disconnect();
    }
}

/// GtkPlug: a toplevel Window embedded into a socket window of this or another client.
#[derive(Clone)]
pub struct Plug(Rc<PlugInner>);

#[derive(Clone)]
pub struct WeakPlug(Weak<PlugInner>);

impl WeakPlug {
    pub fn upgrade(&self) -> Option<Plug> {
        self.0.upgrade().map(Plug)
    }
}

impl WidgetObject for Plug {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.window().show_all_children()
    }
}

impl Plug {
    /// gtk_plug_new: a plug on the environment's default display inside socket_id; zero leaves
    /// it unplugged until a socket adds it.
    pub fn new(environment: &WindowEnvironment, socket_id: u32) -> Result<Self, XEmbedError> {
        let plug = Self::create(environment)?;
        plug.construct(socket_id)?;
        Ok(plug)
    }

    /// gtk_plug_new_for_display: the plug uses the display's default screen.
    pub fn new_for_display(
        environment: &WindowEnvironment,
        display: &GdkNativeDisplay,
        socket_id: u32,
    ) -> Result<Self, XEmbedError> {
        let plug = Self::create(environment)?;
        plug.widget()
            .bind_native_screen(Some(&display.get_default_screen()))
            .map_err(|error| XEmbedError::source(XEmbedErrorKind::Context, error))?;
        plug.construct_for_display(display, socket_id)?;
        Ok(plug)
    }

    fn create(environment: &WindowEnvironment) -> Result<Self, XEmbedError> {
        let window = Window::with_type_environment(WindowType::Toplevel, environment)
            .map_err(|error| XEmbedError::source(XEmbedErrorKind::Context, error))?;
        let plug = Self(Rc::new_cyclic(|weak: &Weak<PlugInner>| {
            let weak = WeakPlug(weak.clone());
            // gtk_plug_focus: a socket's child plug moves focus as an ordinary container.
            let focus: PlugFocus = Rc::new(move |request| match weak.upgrade() {
                Some(plug) if !plug.widget().has_container_parent() => {
                    plug.focus(request.direction)
                }
                _ => request.widget.focus_default(),
            });
            Self::inner(window, Some(focus))
        }));
        plug.install_role(None);
        plug.connect_window()?;
        Ok(plug)
    }

    fn inner(window: Window, role_focus: Option<PlugFocus>) -> PlugInner {
        PlugInner {
            window,
            role_focus,
            socket: RefCell::new(None),
            local_socket: RefCell::new(None),
            native: RefCell::new(None),
            grabbed_keys: RefCell::new(None),
            modality_group: RefCell::new(None),
            modality_window: RefCell::new(None),
            class: RefCell::new(None),
            embedded: Signal::new(),
            embedded_after: Signal::new(),
            lifecycle: RefCell::new(Vec::new()),
            keys_handler: Cell::new(None),
            focus_handler: Cell::new(None),
            failure: RefCell::new(None),
            retired: Cell::new(false),
        }
    }

    fn install_role(&self, parent: Option<X11PeerWindow>) {
        if let Some(focus) = &self.0.role_focus {
            self.window().set_plug_role(Some(WindowPlugRole {
                parent,
                focus: focus.clone(),
            }));
        }
    }

    /// gtk_plug_construct on the environment's default display.
    pub fn construct(&self, socket_id: u32) -> Result<(), XEmbedError> {
        if socket_id == 0 {
            return Ok(());
        }
        let display = self
            .window()
            .environment()
            .native_services()
            .and_then(|services| services.displays.get_default_display())
            .ok_or(XEmbedError::new(XEmbedErrorKind::WrongDisplay))?;
        self.construct_for_display(&display, socket_id)
    }

    /// A same-process socket adopts the plug as its child widget; a foreign window must exist. A
    /// local window that is not a socket is refused. Success emits embedded, then notifies it.
    pub fn construct_for_display(
        &self,
        display: &GdkNativeDisplay,
        socket_id: u32,
    ) -> Result<(), XEmbedError> {
        if socket_id == 0 {
            return Ok(());
        }
        let identity = display.identity();
        let environment = self.window().environment();
        if let Some(socket) = environment.xembed().socket(&identity, socket_id) {
            return self.join_local_socket(&socket);
        }
        if local_window_has_owner(display, socket_id) {
            return Err(XEmbedError::new(XEmbedErrorKind::WrongNativeWindow));
        }
        let peer = peer_now(display, socket_id)?;
        if peer_map_state(display, peer).is_err() {
            return Ok(());
        }
        *self.0.local_socket.borrow_mut() = None;
        *self.0.socket.borrow_mut() = Some(XEmbedSocketWindow {
            display: identity,
            peer,
        });
        if !self.widget().get_realized() {
            self.install_role(Some(peer));
        }
        self.emit_embedded();
        self.widget().notify_property("embedded");
        Ok(())
    }

    /// Adopts an already realized caller-owned native window as a plug; reparenting observes
    /// embedding without the constructed plug's root-detach deletion.
    pub async fn bind(
        native: &WindowNative,
        display: &GdkNativeDisplay,
    ) -> Result<Self, XEmbedError> {
        same_display(native, display)?;
        let attributes = native
            .native_window()
            .attributes()
            .await
            .map_err(XEmbedError::native)?;
        if attributes.input_only || attributes.your_event_mask & X11EventMask::STRUCTURE.bits() == 0
        {
            return Err(XEmbedError::new(XEmbedErrorKind::WrongNativeWindow));
        }
        let mapped = attributes.map_state != X11WindowMapState::Unmapped;
        let plug = Self(Rc::new(Self::inner(native.owner(), None)));
        plug.connect_window()?;
        plug.attach_native()?;
        plug.publish_mapped(mapped).await?;
        plug.refresh_embedding().await?;
        Ok(plug)
    }

    fn connect_window(&self) -> Result<(), XEmbedError> {
        let widget = self.widget();
        let context = |error| XEmbedError::source(XEmbedErrorKind::Context, error);
        let kinds = [
            (WidgetNativeLifecycleKind::Realize, true),
            (WidgetNativeLifecycleKind::Map, true),
            (WidgetNativeLifecycleKind::Unmap, true),
            (WidgetNativeLifecycleKind::Unrealize, false),
        ];
        for (kind, after) in kinds {
            let weak = self.downgrade();
            let handler = widget
                .connect_native_lifecycle(kind, after, move |_| {
                    if let Some(plug) = weak.upgrade() {
                        plug.lifecycle(kind);
                    }
                })
                .map_err(context)?;
            self.0.lifecycle.borrow_mut().push((kind, handler));
        }
        let weak = self.downgrade();
        let handler = self.window().connect_keys_changed(move |_| {
            if let Some(plug) = weak.upgrade() {
                plug.keys_changed();
            }
        });
        self.0.keys_handler.set(Some(handler));
        let weak = self.downgrade();
        let handler = self.window().connect_set_focus(true, move |request| {
            if let Some(plug) = weak.upgrade() {
                plug.focus_set(request.target.is_some());
            }
        });
        self.0.focus_handler.set(Some(handler));
        Ok(())
    }

    fn lifecycle(&self, kind: WidgetNativeLifecycleKind) {
        // A socket's child plug realizes and maps as an ordinary child widget.
        let child = self.widget().has_container_parent();
        let result = match kind {
            WidgetNativeLifecycleKind::Realize
            | WidgetNativeLifecycleKind::Map
            | WidgetNativeLifecycleKind::Unmap
                if child =>
            {
                Ok(())
            }
            WidgetNativeLifecycleKind::Realize => self.attach_native(),
            WidgetNativeLifecycleKind::Map => self.publish_info(true),
            WidgetNativeLifecycleKind::Unmap => self.publish_info(false),
            WidgetNativeLifecycleKind::Unrealize => {
                self.detach_native();
                Ok(())
            }
        };
        if let Err(error) = result {
            self.0.failure.replace(Some(error));
        }
    }

    pub fn downgrade(&self) -> WeakPlug {
        WeakPlug(Rc::downgrade(&self.0))
    }

    /// Retire the role without destroying the Window or its native window.
    pub fn unbind(&self) {
        if self.0.retired.replace(true) {
            return;
        }
        self.0.disconnect();
        self.detach_native();
    }

    pub fn window(&self) -> Window {
        self.0.window.clone()
    }

    pub fn widget(&self) -> WidgetState {
        self.0.window.widget()
    }

    /// gtk_plug_get_id: realizes the plug when needed and returns its window ID.
    pub fn get_id(&self) -> Result<u32, XEmbedError> {
        if self.0.retired.get() {
            return Err(XEmbedError::new(XEmbedErrorKind::Destroyed));
        }
        let widget = self.widget();
        if !widget.get_realized() {
            widget
                .realize()
                .map_err(|error| XEmbedError::source(XEmbedErrorKind::Native, error))?;
        }
        widget
            .get_window()
            .map(|window| window.native_window().id())
            .ok_or(XEmbedError::new(XEmbedErrorKind::Destroyed))
    }

    /// A destroyed plug (its window died with a foreign socket) reads unembedded, as GTK's.
    pub fn get_embedded(&self) -> bool {
        !self.widget().is_destroyed() && self.0.socket.borrow().is_some()
    }

    pub fn get_socket_window(&self) -> Option<XEmbedSocketWindow> {
        if self.widget().is_destroyed() {
            return None;
        }
        self.0.socket.borrow().clone()
    }

    pub fn property(&self, name: &str) -> Option<PlugPropertyValue> {
        match name {
            "embedded" => Some(PlugPropertyValue::Embedded(self.get_embedded())),
            "socket-window" => Some(PlugPropertyValue::SocketWindow(self.get_socket_window())),
            _ => None,
        }
    }

    pub fn set_class(&self, class: Option<Rc<dyn PlugClass>>) {
        self.0.class.replace(class);
    }

    /// The RUN_LAST embedded signal: normal handlers, the class handler, then after handlers.
    pub fn connect_embedded(&self, after: bool, callback: impl Fn(&Plug) + 'static) -> HandlerId {
        if after {
            self.0.embedded_after.connect(callback)
        } else {
            self.0.embedded.connect(callback)
        }
    }

    pub fn disconnect_embedded(&self, handler: HandlerId) -> bool {
        self.0.embedded.disconnect(handler) || self.0.embedded_after.disconnect(handler)
    }

    /// The last failure of a native request made from an event or lifecycle handler.
    pub fn take_failure(&self) -> Option<XEmbedError> {
        self.0.failure.borrow_mut().take()
    }

    fn emit_embedded(&self) {
        self.0.embedded.emit(self);
        let class = self.0.class.borrow().clone();
        if let Some(class) = class {
            class.embedded(self);
        }
        self.0.embedded_after.emit(self);
    }

    fn native(&self) -> Option<Rc<PlugNative>> {
        self.0.native.borrow().clone()
    }

    /// gtk_plug_set_is_child: a child ends modality and leaves its modality group and the
    /// toplevel role; a toplevel again gets a fresh modality group.
    fn set_is_child(&self, is_child: bool) -> Result<(), XEmbedError> {
        let window = self.window();
        if is_child {
            self.modality_off();
            if let Some(group) = self.0.modality_group.take() {
                let _ = group.remove_window(&window);
            }
            window.set_is_toplevel(false);
            return Ok(());
        }
        window.set_is_toplevel(true);
        self.install_role(None);
        if self.0.modality_group.borrow().is_none() && self.widget().get_realized() {
            let group = WindowGroup::new();
            group
                .add_window(&window)
                .map_err(|error| XEmbedError::source(XEmbedErrorKind::Context, error))?;
            self.0.modality_group.replace(Some(group));
        }
        Ok(())
    }

    /// gtk_plug_construct_for_display with a same-process socket: add_to_socket, then embedded
    /// once more; a realized plug is first unrealized on its work context, then joins.
    fn join_local_socket(&self, socket: &Socket) -> Result<(), XEmbedError> {
        if !self.widget().get_realized() {
            self.add_to_socket(socket)?;
            self.emit_embedded();
            self.widget().notify_property("embedded");
            return Ok(());
        }
        let work = self
            .window()
            .widget_work_context()
            .ok_or(XEmbedError::new(XEmbedErrorKind::Context))?;
        let plug = self.downgrade();
        let socket = socket.downgrade();
        let _ = work.spawn_local(async move {
            let (Some(plug), Some(socket)) = (plug.upgrade(), socket.upgrade()) else {
                return;
            };
            if let Err(error) = plug.widget().unrealize().await {
                plug.0.failure.replace(Some(XEmbedError::native(error)));
                return;
            }
            match plug.add_to_socket(&socket) {
                Ok(()) => {
                    plug.emit_embedded();
                    plug.widget().notify_property("embedded");
                }
                Err(error) => drop(plug.0.failure.replace(Some(error))),
            }
        });
        Ok(())
    }

    /// _gtk_plug_add_to_socket for an unrealized plug: it becomes the realized socket's child
    /// widget, emits embedded and notify::embedded, then the socket emits plug-added.
    fn add_to_socket(&self, socket: &Socket) -> Result<(), XEmbedError> {
        let native = socket.native_state()?;
        let widget = self.widget();
        self.set_is_child(true)?;
        socket.0.plug_widget.replace(Some(self.clone()));
        *self.0.local_socket.borrow_mut() = Some(socket.downgrade());
        *self.0.socket.borrow_mut() = Some(XEmbedSocketWindow {
            display: native.display.identity(),
            peer: native.host,
        });
        self.emit_embedded();
        widget.notify_property("embedded");
        widget
            .set_parent(&socket.widget())
            .map_err(|_| XEmbedError::new(XEmbedErrorKind::Context))?;
        socket.emit_plug_added();
        Ok(())
    }

    /// _gtk_plug_remove_from_socket: the plug leaves unnotified, becomes a toplevel, the socket
    /// emits plug-removed and a plug that had a window gets a delete event.
    async fn remove_from_socket(&self, socket: &Socket) {
        let widget = self.widget();
        let realized = widget.get_realized();
        let was_visible = widget.is_visible();
        self.0.local_socket.replace(None);
        self.0.socket.replace(None);
        let _ = widget.unparent_async().await;
        socket.0.plug_widget.replace(None);
        if let Err(error) = self.set_is_child(false) {
            self.0.failure.replace(Some(error));
        }
        socket.plug_removed();
        if realized {
            self.send_delete_event();
        }
        let socket_widget = socket.widget();
        if was_visible && !socket_widget.is_destroyed() && socket_widget.is_visible() {
            let _ = socket_widget.queue_resize();
        }
    }

    /// gtk_plug_realize: _XEMBED_INFO, the display filter, the modality group and, for a
    /// same-process socket, the socket's adoption of the new child window.
    fn attach_native(&self) -> Result<(), XEmbedError> {
        let native_window = self
            .widget()
            .get_window()
            .ok_or(XEmbedError::new(XEmbedErrorKind::Destroyed))?;
        let display = native_window
            .native_display()
            .native_desktop()
            .ok_or(XEmbedError::new(XEmbedErrorKind::WrongDisplay))?;
        let root = self
            .window()
            .get_screen()
            .ok_or(XEmbedError::new(XEmbedErrorKind::WrongDisplay))?
            .get_root_window();
        let info_atom = intern_now(&display, XEMBED_INFO_ATOM_NAME)?;
        let message_atom = intern_now(&display, XEMBED_MESSAGE_ATOM_NAME)?;
        let weak = self.downgrade();
        let filter = display.add_native_filter(move |event| {
            if let Some(plug) = weak.upgrade() {
                plug.filter_event(event);
            }
        });
        let window = native_window.native_window();
        let native = Rc::new(PlugNative {
            display: display.clone(),
            window,
            root,
            info_atom,
            message_atom,
            filter,
        });
        self.0.native.replace(Some(native));
        let environment = self.window().environment();
        environment
            .xembed()
            .register_plug(display.identity(), window.id(), self);
        if self.0.modality_group.borrow().is_none() {
            let group = WindowGroup::new();
            group
                .add_window(&self.window())
                .map_err(|error| XEmbedError::source(XEmbedErrorKind::Context, error))?;
            self.0.modality_group.replace(Some(group));
        }
        let flags = if self.widget().get_mapped() {
            XEMBED_MAPPED
        } else {
            0
        };
        write_info(&display, window, info_atom, flags)?;
        let local = self
            .0
            .local_socket
            .borrow()
            .as_ref()
            .and_then(WeakSocket::upgrade);
        if let Some(socket) = local {
            if socket.get_plug_window().is_none() {
                socket.add_window(window.id(), false)?;
            }
        }
        Ok(())
    }

    /// gtk_plug_unrealize: the socket window is forgotten (notifying embedded), modality ends
    /// and the plug leaves its modality group; a later realization starts at the root.
    fn detach_native(&self) {
        if self.0.socket.replace(None).is_some() {
            self.0.local_socket.replace(None);
            self.widget().notify_property("embedded");
        }
        self.install_role(None);
        self.modality_off();
        if let Some(group) = self.0.modality_group.take() {
            let _ = group.remove_window(&self.window());
        }
        if let Some(native) = self.0.native.take() {
            let environment = self.window().environment();
            environment
                .xembed()
                .unregister_plug(&native.display.identity(), native.window.id());
        }
    }

    /// gtk_plug_map and unmap: XEMBED_MAPPED tracks the plug's mapped state.
    fn publish_info(&self, mapped: bool) -> Result<(), XEmbedError> {
        let Some(native) = self.native() else {
            return Ok(());
        };
        let flags = if mapped { XEMBED_MAPPED } else { 0 };
        write_info(&native.display, native.window, native.info_atom, flags)?;
        let local = self
            .0
            .local_socket
            .borrow()
            .as_ref()
            .and_then(WeakSocket::upgrade);
        if let Some(socket) = local {
            socket.info_changed();
        }
        Ok(())
    }

    /// Sends _XEMBED_INFO; a sent request is not proof that a peer accepted the flags.
    pub async fn publish_mapped(&self, mapped: bool) -> Result<(), XEmbedError> {
        let native = self
            .native()
            .ok_or(XEmbedError::new(XEmbedErrorKind::Destroyed))?;
        let data = X11PropertyData::from_words(vec![
            XEMBED_PROTOCOL_VERSION,
            if mapped { XEMBED_MAPPED } else { 0 },
        ])
        .map_err(XEmbedError::native)?;
        let operation = X11Operation::ChangeProperty {
            window: native.window,
            property: native.info_atom,
            property_type: native.info_atom,
            data,
        };
        match request(&native.display, operation).await? {
            X11OperationResult::PropertyChanged(_) => Ok(()),
            _ => wrong_reply(),
        }
    }

    /// Queries the server parent and applies it as a ReparentNotify would.
    pub async fn refresh_embedding(&self) -> Result<(), XEmbedError> {
        let native = self
            .native()
            .ok_or(XEmbedError::new(XEmbedErrorKind::Destroyed))?;
        let id = native.window.id();
        let X11DesktopResult::PeerWindow(peer) =
            desktop(&native.display, X11DesktopOperation::PeerWindow { id }).await?
        else {
            return wrong_reply();
        };
        let X11DesktopResult::Tree(tree) = desktop(
            &native.display,
            X11DesktopOperation::PeerTree { window: peer },
        )
        .await?
        else {
            return wrong_reply();
        };
        if tree.root != native.root {
            return Err(XEmbedError::new(XEmbedErrorKind::WrongDisplay));
        }
        let parent = tree.parent.map_or(native.root.id(), |parent| parent.id());
        self.apply_parent(&native, parent)
    }

    fn filter_event(&self, event: &X11Event) {
        let Some(native) = self.native() else {
            return;
        };
        let id = native.window.id();
        if let Some(message) = XEmbedMessage::decode(event, id, native.message_atom) {
            let environment = self.window().environment();
            let _scope = environment.xembed().push(message);
            self.handle_message(message);
            return;
        }
        if let X11EventKind::Reparent { window, parent, .. } = &event.kind {
            if *window == id && !event.synthetic {
                if let Err(error) = self.apply_parent(&native, *parent) {
                    self.0.failure.replace(Some(error));
                }
            }
        }
    }

    /// gtkplug-x11.c ReparentNotify: leaving the socket ends embedding (a constructed plug
    /// moved to the root gets a delete event); a new non-root parent starts it.
    fn apply_parent(&self, native: &PlugNative, parent: u32) -> Result<(), XEmbedError> {
        let was_embedded = self.get_embedded();
        let root = native.root.id();
        if was_embedded {
            if self
                .0
                .socket
                .borrow()
                .as_ref()
                .map(XEmbedSocketWindow::get_id)
                == Some(parent)
            {
                return Ok(());
            }
            self.0.socket.replace(None);
            self.0.local_socket.replace(None);
            if parent == root {
                if self.0.role_focus.is_some() {
                    self.send_delete_event();
                }
                self.widget().notify_property("embedded");
            }
        }
        if parent == root {
            return Ok(());
        }
        let identity = native.display.identity();
        let local = self
            .window()
            .environment()
            .xembed()
            .socket(&identity, parent);
        if local.is_none() && local_window_has_owner(&native.display, parent) {
            return Ok(());
        }
        let peer = peer_now(&native.display, parent)?;
        *self.0.local_socket.borrow_mut() = local.map(|socket| socket.downgrade());
        *self.0.socket.borrow_mut() = Some(XEmbedSocketWindow {
            display: identity,
            peer,
        });
        let keys = self.0.grabbed_keys.borrow().clone().unwrap_or_default();
        for key in keys {
            self.send_to_socket(XEmbedMessage::new(
                XEMBED_GTK_GRAB_KEY,
                0,
                key.keyval,
                key.modifiers,
            ));
        }
        if !was_embedded {
            self.emit_embedded();
        }
        self.widget().notify_property("embedded");
        Ok(())
    }

    /// _gtk_plug_send_delete_event: an unhandled delete event destroys the plug.
    fn send_delete_event(&self) {
        let widget = self.widget();
        let Some(native) = widget.get_window() else {
            return;
        };
        let Ok(window) = native.state_event_window() else {
            return;
        };
        let mut event = GdkEvent::new(GdkEventType::Delete);
        if event.set_window(Some(window)).is_err() {
            return;
        }
        event.set_send_event(false);
        if !widget.event(&event) {
            widget.destroy();
        }
    }

    fn handle_message(&self, message: XEmbedMessage) {
        let window = self.window();
        match message.message {
            XEMBED_WINDOW_ACTIVATE => window.observe_embedded_focus(false, true),
            XEMBED_WINDOW_DEACTIVATE => window.observe_embedded_focus(false, false),
            XEMBED_MODALITY_ON => self.modality_on(),
            XEMBED_MODALITY_OFF => self.modality_off(),
            XEMBED_FOCUS_IN => {
                window.observe_embedded_focus(true, true);
                match message.detail {
                    XEMBED_FOCUS_FIRST => self.focus_first_last(WidgetFocusDirection::TabForward),
                    XEMBED_FOCUS_LAST => self.focus_first_last(WidgetFocusDirection::TabBackward),
                    _ => {}
                }
            }
            XEMBED_FOCUS_OUT => window.observe_embedded_focus(true, false),
            _ => {}
        }
    }

    /// _gtk_plug_handle_modality_on: a hidden popup in the plug's group holds the grab.
    fn modality_on(&self) {
        if self.0.modality_window.borrow().is_some() {
            return;
        }
        let group = self.0.modality_group.borrow().clone();
        let Some(group) = group else {
            return;
        };
        let environment = self.window().environment();
        let Ok(popup) = Window::with_type_environment(WindowType::Popup, &environment) else {
            return;
        };
        if group.add_window(&popup).is_ok() {
            let _ = group.add_grab(&OwnedWidget::new(popup.clone()));
        }
        self.0.modality_window.replace(Some(popup));
    }

    fn modality_off(&self) {
        let Some(popup) = self.0.modality_window.take() else {
            return;
        };
        if let Some(group) = self.0.modality_group.borrow().as_ref() {
            group.remove_grab(&popup.widget());
        }
        popup.widget().destroy();
    }

    /// _gtk_plug_focus_first_last: clears the focus, then moves it in from one end.
    fn focus_first_last(&self, direction: WidgetFocusDirection) {
        let window = self.window();
        if window.get_focus().is_some() {
            let _ = window.set_focus(None);
        }
        let _ = window.widget().child_focus(direction);
    }

    /// gtk_plug_focus: no wrap-around; leaving either end clears the focus and asks the
    /// embedder to move focus with FOCUS_NEXT or FOCUS_PREV.
    fn focus(&self, direction: WidgetFocusDirection) -> Result<bool, WidgetError> {
        let window = self.window();
        let child = window.child().map(|child| child.widget_state());
        if window.get_focus().is_some() {
            if let Some(child) = &child {
                if child.child_focus(direction)? {
                    return Ok(true);
                }
            }
            if window.get_focus().is_some() {
                window.set_focus(None).map_err(widget_error)?;
            }
        } else if let Some(child) = &child {
            if child.child_focus(direction)? {
                return Ok(true);
            }
        }
        if window.get_focus().is_none() {
            let message = if backward(direction) {
                XEMBED_FOCUS_PREV
            } else {
                XEMBED_FOCUS_NEXT
            };
            self.send_focus_message(message, 0);
        }
        Ok(false)
    }

    /// gtk_plug_set_focus: a focus widget without toplevel focus requests it from the socket.
    fn focus_set(&self, has_target: bool) {
        if has_target && !self.window().has_toplevel_focus() {
            self.send_to_socket(XEmbedMessage::new(XEMBED_REQUEST_FOCUS, 0, 0, 0));
        }
    }

    /// gtk_plug_keys_changed: grabs keys new to the window key table, then ungrabs keys it lost.
    fn keys_changed(&self) {
        let Ok(mut keys) = self.window().key_bindings() else {
            return;
        };
        keys.sort();
        keys.dedup();
        let old = self.0.grabbed_keys.replace(Some(keys.clone()));
        if !self.get_embedded() {
            return;
        }
        for key in &keys {
            if old.as_ref().is_none_or(|old| !old.contains(key)) {
                let message = XEmbedMessage::new(XEMBED_GTK_GRAB_KEY, 0, key.keyval, key.modifiers);
                self.send_to_socket(message);
            }
        }
        for key in old.unwrap_or_default() {
            if !keys.contains(&key) {
                let message =
                    XEmbedMessage::new(XEMBED_GTK_UNGRAB_KEY, 0, key.keyval, key.modifiers);
                self.send_to_socket(message);
            }
        }
    }

    fn send_focus_message(&self, message: u32, detail: u32) {
        let flags = self.window().environment().xembed().focus_flags();
        self.send_to_socket(XEmbedMessage::new(message, detail, flags, 0));
    }

    fn send_to_socket(&self, message: XEmbedMessage) {
        let socket = self.0.socket.borrow().as_ref().map(|socket| socket.peer);
        let (Some(native), Some(socket)) = (self.native(), socket) else {
            return;
        };
        let time = event_time(&self.window().environment());
        if let Err(error) =
            send_message(&native.display, native.message_atom, socket, time, message)
        {
            self.0.failure.replace(Some(error));
        }
    }
}

/// Whether the ID names a window of this client that a widget owns.
fn local_window_has_owner(display: &GdkNativeDisplay, id: u32) -> bool {
    crate::gdk_window::GdkWindowDisplay::from_native(display)
        .ok()
        .and_then(|windows| windows.lookup_native_window(id))
        .is_some_and(|window| window.get_user_data().is_some())
}

pub trait SocketClass {
    fn plug_added(&self, _socket: &Socket) {}

    fn plug_removed(&self, _socket: &Socket) -> bool {
        false
    }
}

/// The realized socket's window, environment, atoms and display filter.
struct SocketNative {
    display: GdkNativeDisplay,
    environment: WindowEnvironment,
    host: X11PeerWindow,
    scale: ScaleFactor,
    info_atom: X11Atom,
    message_atom: X11Atom,
    hints_atom: X11Atom,
    size_hints_atom: X11Atom,
    filter: HandlerId,
}

impl Drop for SocketNative {
    fn drop(&mut self) {
        self.display.remove_native_filter(self.filter);
        self.environment
            .xembed()
            .unregister_socket(&self.display.identity(), self.host.id());
    }
}

/// Plug geometry negotiation: the requested logical size read from WM_NORMAL_HINTS, whether
/// it is current, the XEMBED_MAPPED state, a pending map and outstanding resize requests.
#[derive(Clone, Copy, Default)]
struct SocketSize {
    request_width: i32,
    request_height: i32,
    have_size: bool,
    is_mapped: bool,
    need_map: bool,
    resize_count: u32,
}

struct SocketToplevel {
    window: WeakWindow,
    handler: HandlerId,
}

struct SocketInner {
    widget: WidgetState,
    accel_group: AcceleratorGroup,
    native: RefCell<Option<Rc<SocketNative>>>,
    plug: RefCell<Option<XEmbedPlugWindow>>,
    // A same-process plug adopted as this socket's child widget (GtkSocket plug_widget).
    plug_widget: RefCell<Option<Plug>>,
    xembed_version: Cell<u32>,
    size: Cell<SocketSize>,
    focus_in: Cell<bool>,
    active: Cell<bool>,
    toplevel: RefCell<Option<SocketToplevel>>,
    focus_notify: Cell<Option<HandlerId>>,
    class: RefCell<Option<Rc<dyn SocketClass>>>,
    added: Signal<Socket>,
    added_after: Signal<Socket>,
    removed: Signal<Socket, bool>,
    removed_after: Signal<Socket, bool>,
    failure: RefCell<Option<XEmbedError>>,
}

impl SocketInner {
    fn release_toplevel(&self) {
        let Some(toplevel) = self.toplevel.take() else {
            return;
        };
        if let Some(window) = toplevel.window.upgrade() {
            let _ = window.remove_accel_group(&self.accel_group);
            window.disconnect_property_notify(toplevel.handler);
        }
    }
}

impl Drop for SocketInner {
    fn drop(&mut self) {
        if let Some(handler) = self.focus_notify.take() {
            self.widget.disconnect_notify(handler);
        }
        self.release_toplevel();
    }
}

struct SocketWidgetClass(Weak<SocketInner>);

impl SocketWidgetClass {
    fn socket(&self) -> Option<Socket> {
        self.0.upgrade().map(Socket)
    }
}

impl WidgetClass for SocketWidgetClass {
    /// gtk_socket_realize: a child window selecting focus change, then substructure notify and
    /// redirect, synchronized so an embedder sees the redirect before it creates a child.
    fn realize(&self, widget: &WidgetState) -> Result<(), WidgetNativeError> {
        let window = crate::container::realize_own_window(
            widget,
            crate::gdk_event::GdkEventMask::FOCUS_CHANGE,
        )?;
        match self.socket() {
            Some(socket) => socket.realize_native(&window),
            None => Ok(()),
        }
    }

    fn unrealize<'a>(
        &'a self,
        widget: &'a WidgetState,
    ) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            if let Some(socket) = self.socket() {
                if let Some(plug) = socket.plug_widget() {
                    plug.remove_from_socket(&socket).await;
                }
                socket.unrealize_native();
            }
            widget.unrealize_default().await
        })
    }

    /// GtkSocket inherits gtk_container_map and unmap: a same-process plug child maps with it.
    fn map<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(widget.map_container_default())
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(widget.unmap_container_default())
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: crate::geometry::GdkRectangle,
        _baseline: i32,
    ) -> Result<(), WidgetClassError> {
        widget.size_allocate_default(allocation)?;
        if let Some(socket) = self.socket() {
            socket.allocate_plug(allocation);
        }
        Ok(())
    }

    fn get_preferred_width(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.socket()
            .map_or_else(minimum_request, |socket| socket.request(true))
    }

    /// GtkContainer draw of a same-process plug child.
    fn draw(&self, draw: &crate::widget::WidgetDraw) -> bool {
        let plug = self.socket().and_then(|socket| socket.plug_widget());
        if let Some(plug) = plug.filter(|plug| plug.widget().is_drawable()) {
            let _ = plug.widget().draw(&draw.context);
        }
        false
    }

    fn get_preferred_height(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.socket()
            .map_or_else(minimum_request, |socket| socket.request(false))
    }

    fn hierarchy_changed(&self, _event: &WidgetParentEvent) {
        if let Some(socket) = self.socket() {
            socket.update_toplevel();
        }
    }

    /// gtk_socket_grab_notify: modality on when a grab shadows the socket, off when it ends.
    fn grab_notify(&self, _widget: &WidgetState, was_shadowed: bool) {
        if let Some(socket) = self.socket() {
            let message = if was_shadowed {
                XEMBED_MODALITY_OFF
            } else {
                XEMBED_MODALITY_ON
            };
            socket.send_plug(XEmbedMessage::new(message, 0, 0, 0));
        }
    }

    fn key_press_event(&self, event: &WidgetEvent) -> bool {
        self.socket().is_some_and(|socket| socket.key_event(event))
    }

    fn key_release_event(&self, event: &WidgetEvent) -> bool {
        self.socket().is_some_and(|socket| socket.key_event(event))
    }

    /// gtk_socket_focus: a same-process plug child takes focus as a child widget.
    fn focus(&self, request: &WidgetFocusRequest) -> Result<bool, WidgetError> {
        let Some(socket) = self.socket() else {
            return Ok(false);
        };
        match socket.plug_widget() {
            Some(plug) => plug.widget().child_focus(request.direction),
            None => Ok(socket.focus(request.direction)),
        }
    }
}

fn minimum_request() -> WidgetAxisSize {
    WidgetAxisSize {
        minimum: MIN_PLUG_REQUEST,
        natural: MIN_PLUG_REQUEST,
    }
}

/// GtkSocket: a windowed widget that embeds one plug window of this or another client.
#[derive(Clone)]
pub struct Socket(Rc<SocketInner>);

#[derive(Clone)]
pub struct WeakSocket(Weak<SocketInner>);

impl WeakSocket {
    pub fn upgrade(&self) -> Option<Socket> {
        self.0.upgrade().map(Socket)
    }
}

impl WidgetObject for Socket {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }
}

impl Default for Socket {
    fn default() -> Self {
        Self::new()
    }
}

impl Socket {
    /// gtk_socket_new: hidden, with its own window once realized and no plug.
    pub fn new() -> Self {
        let socket = Self(Rc::new_cyclic(|weak| SocketInner {
            widget: WidgetState::with_builtin_class(
                Rc::new(SocketWidgetClass(weak.clone())),
                "GtkSocket",
                "widget",
            ),
            accel_group: AcceleratorGroup::new(&AcceleratorPolicy::default()),
            native: RefCell::new(None),
            plug: RefCell::new(None),
            plug_widget: RefCell::new(None),
            xembed_version: Cell::new(XEMBED_VERSION_UNKNOWN),
            size: Cell::new(SocketSize::default()),
            focus_in: Cell::new(false),
            active: Cell::new(false),
            toplevel: RefCell::new(None),
            focus_notify: Cell::new(None),
            class: RefCell::new(None),
            added: Signal::new(),
            added_after: Signal::new(),
            removed: Signal::new(),
            removed_after: Signal::new(),
            failure: RefCell::new(None),
        }));
        let widget = socket.widget();
        widget
            .set_has_window(true)
            .expect("fresh unrealized socket");
        let body = socket.downgrade();
        widget
            .set_owned_body_capture(move || body.upgrade().map(OwnedWidget::new))
            .expect("fresh socket body");
        let weak = socket.downgrade();
        let handler = widget.connect_notify(Some("is-focus"), move |_| {
            if let Some(socket) = weak.upgrade() {
                socket.update_focus_in();
            }
        });
        socket.0.focus_notify.set(Some(handler));
        socket
    }

    pub fn downgrade(&self) -> WeakSocket {
        WeakSocket(Rc::downgrade(&self.0))
    }

    pub fn widget(&self) -> WidgetState {
        self.0.widget.clone()
    }

    fn anchored_realize(&self) -> Result<(), XEmbedError> {
        let widget = self.widget();
        let anchored = widget
            .containing_window()
            .map_err(|error| XEmbedError::source(XEmbedErrorKind::Destroyed, error))?
            .is_some();
        if !anchored {
            return Err(XEmbedError::new(XEmbedErrorKind::NotAnchored));
        }
        if !widget.get_realized() {
            widget
                .realize()
                .map_err(|error| XEmbedError::source(XEmbedErrorKind::Native, error))?;
        }
        Ok(())
    }

    /// gtk_socket_get_id: an anchored socket realizes when needed and returns its window ID.
    pub fn get_id(&self) -> Result<u32, XEmbedError> {
        self.anchored_realize()?;
        self.native_state().map(|native| native.host.id())
    }

    /// gtk_socket_add_id: reparents an existing window into the anchored, realized socket.
    pub fn add_id(&self, window: u32) -> Result<(), XEmbedError> {
        self.anchored_realize()?;
        self.add_window(window, true)
    }

    pub fn get_plug_window(&self) -> Option<XEmbedPlugWindow> {
        self.0.plug.borrow().clone()
    }

    pub fn set_class(&self, class: Option<Rc<dyn SocketClass>>) {
        self.0.class.replace(class);
    }

    pub fn connect_plug_added(
        &self,
        after: bool,
        callback: impl Fn(&Socket) + 'static,
    ) -> HandlerId {
        if after {
            self.0.added_after.connect(callback)
        } else {
            self.0.added.connect(callback)
        }
    }

    pub fn connect_plug_removed(
        &self,
        after: bool,
        callback: impl Fn(&Socket) -> bool + 'static,
    ) -> HandlerId {
        if after {
            self.0.removed_after.connect(callback)
        } else {
            self.0.removed.connect(callback)
        }
    }

    pub fn disconnect_plug_added(&self, handler: HandlerId) -> bool {
        self.0.added.disconnect(handler) || self.0.added_after.disconnect(handler)
    }

    pub fn disconnect_plug_removed(&self, handler: HandlerId) -> bool {
        self.0.removed.disconnect(handler) || self.0.removed_after.disconnect(handler)
    }

    /// The last failure of a native request made from an event or layout handler.
    pub fn take_failure(&self) -> Option<XEmbedError> {
        self.0.failure.borrow_mut().take()
    }

    fn native_state(&self) -> Result<Rc<SocketNative>, XEmbedError> {
        self.0
            .native
            .borrow()
            .clone()
            .ok_or(XEmbedError::new(XEmbedErrorKind::Destroyed))
    }

    fn plug_peer(&self) -> Option<X11PeerWindow> {
        self.0.plug.borrow().as_ref().map(|plug| plug.peer)
    }

    fn record(&self, result: Result<(), XEmbedError>) {
        if let Err(error) = result {
            self.0.failure.replace(Some(error));
        }
    }

    fn realize_native(
        &self,
        window: &crate::gdk_window::GdkWindow,
    ) -> Result<(), WidgetNativeError> {
        use crate::container::wait_window;
        let current = wait_window(window, window.get_native_events())?;
        let events = X11EventMask::from_bits(
            current.bits()
                | X11EventMask::SUBSTRUCTURE.bits()
                | X11EventMask::SUBSTRUCTURE_REDIRECT.bits(),
        )
        .map_err(crate::gdk_window::GdkWindowError::Native)?;
        wait_window(window, window.set_native_events(events))?;
        let display = window
            .native_display()
            .native_desktop()
            .ok_or(WidgetNativeError::MissingWindow)?;
        let environment = self
            .widget()
            .containing_window()?
            .ok_or(WidgetNativeError::MissingWindow)?
            .environment();
        let stale = |_| WidgetNativeError::StaleOperation;
        let info_atom = intern_now(&display, XEMBED_INFO_ATOM_NAME).map_err(stale)?;
        let message_atom = intern_now(&display, XEMBED_MESSAGE_ATOM_NAME).map_err(stale)?;
        let hints_atom = intern_now(&display, WM_NORMAL_HINTS_ATOM_NAME).map_err(stale)?;
        let size_hints_atom = intern_now(&display, WM_SIZE_HINTS_ATOM_NAME).map_err(stale)?;
        let host = peer_now(&display, window.native_window().id()).map_err(stale)?;
        let weak = self.downgrade();
        let filter = display.add_native_filter(move |event| {
            if let Some(socket) = weak.upgrade() {
                socket.filter_event(event);
            }
        });
        environment
            .xembed()
            .register_socket(display.identity(), host.id(), self);
        self.0.native.replace(Some(Rc::new(SocketNative {
            display,
            environment,
            host,
            scale: window.get_scale_factor(),
            info_atom,
            message_atom,
            hints_atom,
            size_hints_atom,
            filter,
        })));
        wait_window(window, window.synchronize())?;
        Ok(())
    }

    fn unrealize_native(&self) {
        if self.0.plug.borrow().is_some() {
            self.end_embedding();
        }
        self.0.native.take();
    }

    /// _gtk_socket_add_window: select (foreign only), reparent, read _XEMBED_INFO, save-set
    /// (foreign only), EMBEDDED_NOTIFY, focus and activity updates, resize, then plug-added.
    fn add_window(&self, id: u32, need_reparent: bool) -> Result<(), XEmbedError> {
        let native = self.native_state()?;
        if self.0.plug.borrow().is_some() || self.plug_widget().is_some() {
            return Err(XEmbedError::new(XEmbedErrorKind::Busy));
        }
        let display = &native.display;
        let identity = display.identity();
        let local_plug = native.environment.xembed().plug(&identity, id).is_some();
        if !local_plug && local_window_has_owner(display, id) {
            return Err(XEmbedError::new(XEmbedErrorKind::WrongNativeWindow));
        }
        let peer = peer_now(display, id)?;
        let map_state = peer_map_state(display, peer)?;
        if !local_plug {
            let events = X11EventMask::from_bits(
                X11EventMask::STRUCTURE.bits() | X11EventMask::PROPERTY_CHANGED.bits(),
            )
            .map_err(XEmbedError::native)?;
            peer_core(display, peer, X11PeerCoreOperation::SelectEvents(events))?;
        }
        *self.0.plug.borrow_mut() = Some(XEmbedPlugWindow {
            display: identity,
            peer,
        });
        if need_reparent {
            if map_state != X11WindowMapState::Unmapped {
                peer_core(display, peer, X11PeerCoreOperation::Unmap)?;
            }
            let reparent = X11PeerCoreOperation::Reparent {
                parent: native.host,
                x: 0,
                y: 0,
            };
            peer_core(display, peer, reparent)?;
        }
        let mut size = self.0.size.get();
        size.have_size = false;
        match read_info(display, peer, native.info_atom)? {
            Some((version, flags)) => {
                self.0
                    .xembed_version
                    .set(version.min(XEMBED_PROTOCOL_VERSION));
                size.is_mapped = flags & XEMBED_MAPPED != 0;
            }
            None => {
                self.0.xembed_version.set(XEMBED_VERSION_UNKNOWN);
                size.is_mapped = true;
            }
        }
        size.need_map = size.is_mapped;
        self.0.size.set(size);
        if !local_plug {
            peer_core(display, peer, X11PeerCoreOperation::SaveSetInsert)?;
        }
        let notify = XEmbedMessage::new(
            XEMBED_EMBEDDED_NOTIFY,
            0,
            native.host.id(),
            self.0.xembed_version.get(),
        );
        self.send_plug(notify);
        self.update_active();
        self.update_focus_in();
        self.widget()
            .queue_resize()
            .map_err(|error| XEmbedError::source(XEmbedErrorKind::Context, error))?;
        self.emit_plug_added();
        Ok(())
    }

    fn emit_plug_added(&self) {
        self.0.added.emit(self);
        let class = self.0.class.borrow().clone();
        if let Some(class) = class {
            class.plug_added(self);
        }
        self.0.added_after.emit(self);
    }

    /// The same-process plug while it is still this socket's live child widget.
    fn plug_widget(&self) -> Option<Plug> {
        let plug = self.0.plug_widget.borrow().clone()?;
        let widget = plug.widget();
        let parented = widget
            .container_parent()
            .is_some_and(|parent| parent.shares_state_with(&self.widget()));
        (parented && !widget.is_destroyed()).then_some(plug)
    }

    /// _gtk_socket_end_embedding: forgets the plug, its size state and its grabbed keys.
    fn end_embedding(&self) {
        self.0.plug.replace(None);
        let mut size = self.0.size.get();
        size.resize_count = 0;
        self.0.size.set(size);
        self.0.accel_group.disconnect_all();
    }

    // plug-removed runs normal handlers, the class handler, then after handlers until one
    // returns true; an unhandled removal destroys the socket like GTK's default handler.
    fn plug_removed(&self) {
        self.end_embedding();
        let mut handled = self.0.removed.emit_handled(self).is_some();
        if !handled {
            let class = self.0.class.borrow().clone();
            handled = class.is_some_and(|class| class.plug_removed(self));
        }
        if !handled {
            handled = self.0.removed_after.emit_handled(self).is_some();
        }
        if !handled {
            self.widget().destroy();
        }
    }

    /// _gtk_socket_windowing_filter_func over every polled event of the socket's display.
    fn filter_event(&self, event: &X11Event) {
        let Ok(native) = self.native_state() else {
            return;
        };
        let host = native.host.id();
        let plug = self.plug_peer().map(X11PeerWindow::id);
        // A same-process plug child owns its window through the widget tree, not over X.
        if plug.is_none() && self.plug_widget().is_some() {
            return;
        }
        if let Some(message) = XEmbedMessage::decode(event, host, native.message_atom) {
            let _scope = native.environment.xembed().push(message);
            self.handle_message(message);
            return;
        }
        match &event.kind {
            X11EventKind::Opaque { event_type, bytes }
                if raw_word(bytes, REQUEST_PARENT_OFFSET) == host =>
            {
                let window = raw_word(bytes, REQUEST_WINDOW_OFFSET);
                match *event_type {
                    EVENT_CREATE_NOTIFY if plug.is_none() => {
                        let added = self.add_window(window, false);
                        self.record(added);
                    }
                    EVENT_MAP_REQUEST => {
                        if plug.is_none() {
                            let added = self.add_window(window, false);
                            self.record(added);
                        }
                        if self.plug_peer().is_some() {
                            self.handle_map_request();
                        }
                    }
                    EVENT_CONFIGURE_REQUEST => {
                        if plug.is_none() {
                            let added = self.add_window(window, false);
                            self.record(added);
                        }
                        if self.plug_peer().is_some() {
                            self.configure_request(raw_half(bytes, CONFIGURE_REQUEST_MASK_OFFSET));
                        }
                    }
                    _ => {}
                }
            }
            X11EventKind::Destroy { window, .. } if !event.synthetic && plug == Some(*window) => {
                self.plug_removed();
            }
            X11EventKind::Focus {
                window,
                focused: true,
                mode,
                ..
            } if *window == host && *mode == EMBEDDED_APP_WANTS_FOCUS => self.claim_focus(true),
            X11EventKind::PropertyChanged { window, atom, .. } if plug == Some(*window) => {
                if *atom == native.hints_atom.id() {
                    let mut size = self.0.size.get();
                    size.have_size = false;
                    self.0.size.set(size);
                    let _ = self.widget().queue_resize();
                } else if *atom == native.info_atom.id() {
                    self.info_changed();
                }
            }
            X11EventKind::Reparent { window, parent, .. } if !event.synthetic => {
                if plug.is_none() && *parent == host {
                    let added = self.add_window(*window, false);
                    self.record(added);
                } else if plug == Some(*window) && *parent != host {
                    self.plug_removed();
                }
            }
            X11EventKind::Unmap { window, .. } if !event.synthetic && plug == Some(*window) => {
                self.unmap_notify();
            }
            _ => {}
        }
    }

    fn configure_request(&self, mask: u16) {
        if mask & CONFIGURE_SIZE_MASK != 0 {
            let mut size = self.0.size.get();
            size.resize_count += 1;
            self.0.size.set(size);
            let _ = self.widget().queue_resize();
        } else if mask & CONFIGURE_POSITION_MASK != 0 {
            let allocation = self.widget().allocation();
            self.send_configure(allocation.width, allocation.height);
        }
    }

    fn handle_message(&self, message: XEmbedMessage) {
        let key = AcceleratorKey {
            keyval: message.data1,
            modifiers: message.data2,
        };
        match message.message {
            XEMBED_GTK_GRAB_KEY => self.add_grabbed_key(key),
            XEMBED_GTK_UNGRAB_KEY => {
                self.0.accel_group.disconnect_key(key);
            }
            XEMBED_REQUEST_FOCUS => self.claim_focus(true),
            XEMBED_FOCUS_NEXT => self.advance_toplevel_focus(WidgetFocusDirection::TabForward),
            XEMBED_FOCUS_PREV => self.advance_toplevel_focus(WidgetFocusDirection::TabBackward),
            _ => {}
        }
    }

    /// _gtk_socket_add_grabbed_key: a locked accelerator on the toplevel forwards the current
    /// key press to the plug.
    fn add_grabbed_key(&self, key: AcceleratorKey) {
        let weak = self.downgrade();
        let closure = AcceleratorClosure::new(move |_| {
            weak.upgrade()
                .is_some_and(|socket| socket.forward_current_key())
        });
        let _ = self
            .0
            .accel_group
            .connect(key, AcceleratorFlags::LOCKED, &closure);
    }

    fn forward_current_key(&self) -> bool {
        let event = self.native_state().ok().and_then(|native| {
            let services = native.environment.native_services()?;
            services.events.get_current_event()
        });
        match event {
            Some(event) if event.get_event_type() == GdkEventType::KeyPress => {
                self.send_key(&event)
            }
            _ => false,
        }
    }

    /// _gtk_socket_windowing_send_key_event: the key event with its keycode and state goes to
    /// the plug window.
    fn send_key(&self, event: &GdkEvent) -> bool {
        let GdkEventPayload::Key {
            time,
            state,
            hardware_keycode,
            ..
        } = event.payload()
        else {
            return false;
        };
        let (Ok(native), Some(plug)) = (self.native_state(), self.plug_peer()) else {
            return false;
        };
        let Ok(keycode) = u8::try_from(*hardware_keycode) else {
            return false;
        };
        let operation = X11PeerCoreOperation::SendKey {
            press: event.get_event_type() == GdkEventType::KeyPress,
            keycode,
            state: *state as u16,
            time: *time,
        };
        self.record(peer_core(&native.display, plug, operation));
        true
    }

    /// gtk_socket_key_event: a focused socket with a plug forwards its key events.
    fn key_event(&self, event: &WidgetEvent) -> bool {
        self.widget().has_focus() && self.plug_peer().is_some() && self.send_key(&event.event)
    }

    /// gtk_socket_focus: an unfocused socket sends FOCUS_IN from the entered end and takes
    /// the focus; a focused socket lets focus leave.
    fn focus(&self, direction: WidgetFocusDirection) -> bool {
        if self.widget().is_focus() {
            return false;
        }
        let detail = if backward(direction) {
            XEMBED_FOCUS_LAST
        } else {
            XEMBED_FOCUS_FIRST
        };
        self.send_focus_message(XEMBED_FOCUS_IN, detail);
        self.claim_focus(false);
        true
    }

    /// _gtk_socket_claim_focus: grabs focus through a temporary can-focus flag.
    fn claim_focus(&self, send_event: bool) {
        if !send_event {
            self.0.focus_in.set(true);
        }
        let widget = self.widget();
        let _ = widget.set_can_focus(true);
        let _ = widget.grab_focus();
        let _ = widget.set_can_focus(false);
    }

    /// _gtk_socket_advance_toplevel_focus: GtkWindow focus with one allowed wrap-around per
    /// focus message sequence; a plug toplevel passes the move to its own embedder.
    fn advance_toplevel_focus(&self, direction: WidgetFocusDirection) {
        let Some(toplevel) = self.toplevel() else {
            return;
        };
        let environment = toplevel.environment();
        if environment.xembed().is_plug_window(&toplevel) {
            let _ = toplevel.widget().child_focus(direction);
            return;
        }
        let child = toplevel.child().map(|child| child.widget_state());
        if toplevel.get_focus().is_some() {
            if let Some(child) = &child {
                if child.child_focus(direction).unwrap_or(false) {
                    return;
                }
            }
            if environment.xembed().focus_wrapped() {
                return;
            }
            environment.xembed().set_focus_wrapped();
        }
        if toplevel.get_focus().is_some() {
            let _ = toplevel.set_focus(None);
        }
        if let Some(child) = &child {
            let _ = child.child_focus(direction);
        }
    }

    fn toplevel(&self) -> Option<Window> {
        self.widget().containing_window().ok().flatten()
    }

    /// gtk_socket_hierarchy_changed: the accelerator group and focus observers follow the
    /// toplevel Window, then focus and activity are recomputed.
    fn update_toplevel(&self) {
        let toplevel = self.toplevel();
        let current = self
            .0
            .toplevel
            .borrow()
            .as_ref()
            .and_then(|current| current.window.upgrade());
        let same = match (&toplevel, &current) {
            (Some(new), Some(old)) => new.widget().shares_state_with(&old.widget()),
            (None, None) => true,
            _ => false,
        };
        if same {
            return;
        }
        self.0.release_toplevel();
        if let Some(window) = &toplevel {
            let _ = window.add_accel_group(&self.0.accel_group);
            let weak = self.downgrade();
            let handler = window.connect_property_notify(move |notification| {
                let Some(socket) = weak.upgrade() else {
                    return;
                };
                match notification.name {
                    "has-toplevel-focus" => socket.update_focus_in(),
                    "is-active" => socket.update_active(),
                    _ => {}
                }
            });
            self.0.toplevel.replace(Some(SocketToplevel {
                window: window.downgrade(),
                handler,
            }));
        }
        self.update_focus_in();
        self.update_active();
    }

    /// socket_update_focus_in: FOCUS_IN (current) or FOCUS_OUT when the combined toplevel
    /// focus and socket focus of an embedding socket changes.
    fn update_focus_in(&self) {
        let focus_in = self.plug_peer().is_some()
            && self
                .toplevel()
                .is_some_and(|toplevel| toplevel.has_toplevel_focus())
            && self.widget().is_focus();
        if self.0.focus_in.replace(focus_in) == focus_in {
            return;
        }
        if focus_in {
            self.send_focus_message(XEMBED_FOCUS_IN, XEMBED_FOCUS_CURRENT);
        } else {
            self.send_plug(XEmbedMessage::new(XEMBED_FOCUS_OUT, 0, 0, 0));
        }
    }

    /// socket_update_active: WINDOW_ACTIVATE or WINDOW_DEACTIVATE follows the toplevel.
    fn update_active(&self) {
        let active = self.plug_peer().is_some()
            && self.toplevel().is_some_and(|toplevel| toplevel.is_active());
        if self.0.active.replace(active) == active {
            return;
        }
        let message = if active {
            XEMBED_WINDOW_ACTIVATE
        } else {
            XEMBED_WINDOW_DEACTIVATE
        };
        self.send_plug(XEmbedMessage::new(message, 0, 0, 0));
    }

    fn send_focus_message(&self, message: u32, detail: u32) {
        let Ok(native) = self.native_state() else {
            return;
        };
        let flags = native.environment.xembed().focus_flags();
        self.send_plug(XEmbedMessage::new(message, detail, flags, 0));
    }

    fn send_plug(&self, message: XEmbedMessage) {
        let (Ok(native), Some(plug)) = (self.native_state(), self.plug_peer()) else {
            return;
        };
        let time = event_time(&native.environment);
        let sent = send_message(&native.display, native.message_atom, plug, time, message);
        self.record(sent);
    }

    /// _gtk_socket_handle_map_request: a newly mapped plug is shown at the next allocation.
    fn handle_map_request(&self) {
        let mut size = self.0.size.get();
        if size.is_mapped {
            return;
        }
        size.is_mapped = true;
        size.need_map = true;
        self.0.size.set(size);
        let _ = self.widget().queue_resize();
    }

    fn unmap_notify(&self) {
        let mut size = self.0.size.get();
        if !size.is_mapped {
            return;
        }
        size.is_mapped = false;
        self.0.size.set(size);
        let _ = self.widget().queue_resize();
    }

    /// _XEMBED_INFO changes map a plug that set XEMBED_MAPPED and hide one that cleared it.
    fn info_changed(&self) {
        let (Ok(native), Some(plug)) = (self.native_state(), self.plug_peer()) else {
            return;
        };
        let flags = match read_info(&native.display, plug, native.info_atom) {
            Ok(Some((_, flags))) => flags,
            Ok(None) => return,
            Err(error) => {
                self.0.failure.replace(Some(error));
                return;
            }
        };
        let is_mapped = flags & XEMBED_MAPPED != 0;
        if self.0.size.get().is_mapped == is_mapped {
            return;
        }
        if is_mapped {
            self.handle_map_request();
        } else {
            self.record(peer_core(
                &native.display,
                plug,
                X11PeerCoreOperation::Unmap,
            ));
            self.unmap_notify();
        }
    }

    /// _gtk_socket_windowing_size_request: the minimum, else base, WM_NORMAL_HINTS size in
    /// logical pixels, at least one; read errors keep the one-pixel request.
    fn size_request(&self) {
        let mut size = self.0.size.get();
        size.request_width = MIN_PLUG_REQUEST;
        size.request_height = MIN_PLUG_REQUEST;
        if let (Ok(native), Some(plug)) = (self.native_state(), self.plug_peer()) {
            let words = read_words(
                &native.display,
                plug,
                native.hints_atom,
                native.size_hints_atom,
                WM_SIZE_HINTS_WORDS,
            );
            if let Ok(Some(words)) = words {
                let pair = match words.first().copied().unwrap_or(0) {
                    flags if flags & WM_SIZE_HINTS_MIN_SIZE != 0 => {
                        Some((WM_SIZE_HINTS_MIN_WIDTH, WM_SIZE_HINTS_MIN_HEIGHT))
                    }
                    flags if flags & WM_SIZE_HINTS_BASE_SIZE != 0 => {
                        Some((WM_SIZE_HINTS_BASE_WIDTH, WM_SIZE_HINTS_BASE_HEIGHT))
                    }
                    _ => None,
                };
                let logical = |index: usize| {
                    let physical = i64::from(words.get(index).copied().unwrap_or(0));
                    let value = physical * i64::from(native.scale.denominator())
                        / i64::from(native.scale.numerator());
                    i32::try_from(value)
                        .unwrap_or(i32::MAX)
                        .max(MIN_PLUG_REQUEST)
                };
                if let Some((width, height)) = pair {
                    size.request_width = logical(width);
                    size.request_height = logical(height);
                }
            }
        }
        size.have_size = true;
        self.0.size.set(size);
    }

    /// gtk_socket_get_preferred_width/height: the plug's requested size while it is mapped.
    fn request(&self, horizontal: bool) -> WidgetAxisSize {
        if let Some(plug) = self.plug_widget() {
            let widget = plug.widget();
            let request = if horizontal {
                widget.get_preferred_width()
            } else {
                widget.get_preferred_height()
            };
            return request.unwrap_or_else(|_| minimum_request());
        }
        let size = self.0.size.get();
        if size.is_mapped && !size.have_size && self.plug_peer().is_some() {
            self.size_request();
        }
        let size = self.0.size.get();
        let value = if !size.is_mapped || !size.have_size {
            MIN_PLUG_REQUEST
        } else if horizontal {
            size.request_width.max(MIN_PLUG_REQUEST)
        } else {
            size.request_height.max(MIN_PLUG_REQUEST)
        };
        WidgetAxisSize {
            minimum: value,
            natural: value,
        }
    }

    fn physical_extent(native: &SocketNative, logical: i32) -> u16 {
        native
            .scale
            .snap_edge(i64::from(logical))
            .ok()
            .and_then(|value| u16::try_from(value).ok())
            .unwrap_or(u16::MAX)
            .max(1)
    }

    /// gtk_socket_size_allocate: the plug fills the socket window; the synthetic configure
    /// follows the last outstanding resize request and a pending map shows the plug.
    fn allocate_plug(&self, allocation: crate::geometry::GdkRectangle) {
        if let Some(plug) = self.plug_widget() {
            let child = crate::geometry::GdkRectangle {
                x: 0,
                y: 0,
                width: allocation.width,
                height: allocation.height,
            };
            if let Err(error) = plug.widget().size_allocate(child) {
                self.record(Err(XEmbedError::source(XEmbedErrorKind::Context, error)));
            }
            return;
        }
        if !self.widget().get_realized() {
            return;
        }
        let (Ok(native), Some(plug)) = (self.native_state(), self.plug_peer()) else {
            return;
        };
        let width = Self::physical_extent(&native, allocation.width);
        let height = Self::physical_extent(&native, allocation.height);
        let geometry = X11WindowGeometry {
            x: 0,
            y: 0,
            width,
            height,
        };
        self.record(peer_core(
            &native.display,
            plug,
            X11PeerCoreOperation::Configure(geometry),
        ));
        let mut size = self.0.size.get();
        size.resize_count = size.resize_count.saturating_sub(1);
        let configure = size.resize_count == 0;
        let map = std::mem::replace(&mut size.need_map, false);
        self.0.size.set(size);
        if configure {
            self.send_configure(allocation.width, allocation.height);
        }
        if map {
            self.record(peer_core(&native.display, plug, X11PeerCoreOperation::Map));
        }
    }

    /// _gtk_socket_windowing_send_configure_event: a synthetic root-relative ConfigureNotify.
    fn send_configure(&self, width: i32, height: i32) {
        let (Ok(native), Some(plug)) = (self.native_state(), self.plug_peer()) else {
            return;
        };
        let operation = X11PeerCoreOperation::SendConfigure {
            width: Self::physical_extent(&native, width),
            height: Self::physical_extent(&native, height),
        };
        self.record(peer_core(&native.display, plug, operation));
    }
}
