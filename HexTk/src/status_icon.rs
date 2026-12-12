//! Module: hex_toolkit.status_icon
//! Purpose: Own tray icon state, class callbacks and asynchronous host updates.
//! Created: 2026-10-27
//! Architecture: Validated status snapshots feed the StatusNotifier worker; caller-thread polling
//! delivers replies and host input without state borrows. Pointer/tooltip/geometry observations
//! are explicit; the native tray role reuses Plug on the caller's WindowNative and opens no
//! service at construction. Invalid tooltip markup stays verbatim; its plain-text getter is None.
//! Provenance: GTK3.24.52 gtkstatusicon.c, LGPL-2.0-or-later; independent Rust API.

use crate::color::{ProfiledColor, RgbProfile};
use crate::gdk_desktop::GdkLaunchIcon;
use crate::gdk_event::GdkEvent;
use crate::geometry::GdkRectangle;
use crate::image::ImagePixels;
use crate::signal::{HandlerId, Signal};
use crate::system_tray::{
    TrayFuture, TrayIconPixmap, TrayInfo, TrayInput, TrayProperties, TrayRegistration, TrayReply,
    TrayRequest, TraySnapshot, TrayStatus, TrayToolTip, TrayWorker,
};
use crate::x11_worker::{X11Operation, X11OperationResult};
use std::cell::{Cell, RefCell};
use std::future::Future;
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::task::{Context, Poll};

const TRAY_PROPERTY_WORD_FORMAT: u8 = 32;

/// The GtkStatusIcon property holding a source; an empty source has none.
fn source_property(source: &StatusIconSource) -> Option<&'static str> {
    match source {
        StatusIconSource::Empty => None,
        StatusIconSource::IconName(_) => Some("icon-name"),
        StatusIconSource::Stock(_) => Some("stock"),
        StatusIconSource::Pixels(_) => Some("pixbuf"),
        StatusIconSource::Gicon(_) => Some("gicon"),
    }
}
const TRAY_REQUEST_DOCK: u32 = 0;

#[derive(Debug)]
pub enum StatusIconError {
    InvalidText,
    InvalidValue,
    Native(String),
    Image(String),
    WrongProperty,
    Destroyed,
    /// The native tray binding was retired, replaced or its display closed.
    StaleNative,
    XEmbed(crate::xembed::XEmbedError),
    Window(crate::gdk_window::GdkWindowError),
    Worker(crate::x11_worker::X11WorkerError),
    X11(crate::x11::X11Error),
    Body(crate::window::WindowError),
    ImageData(crate::image::ImageError),
    /// Realizing, unrealizing or moving the tray window failed.
    Lifecycle(crate::window::WindowNativeError),
    WrongNativeReply,
}

impl std::fmt::Display for StatusIconError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "status icon: {self:?}")
    }
}

impl std::error::Error for StatusIconError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::XEmbed(error) => Some(error),
            Self::Window(error) => Some(error),
            Self::Worker(error) => Some(error),
            Self::X11(error) => Some(error),
            Self::Body(error) => Some(error),
            Self::ImageData(error) => Some(error),
            Self::Lifecycle(error) => Some(error),
            _ => None,
        }
    }
}

#[derive(Clone)]
pub enum StatusIconSource {
    Empty,
    IconName(String),
    Pixels(Arc<ImagePixels>),
    Gicon(Rc<GdkLaunchIcon>),
    Stock(String),
}

impl StatusIconSource {
    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Empty, Self::Empty) => true,
            (Self::IconName(a), Self::IconName(b)) | (Self::Stock(a), Self::Stock(b)) => a == b,
            (Self::Pixels(a), Self::Pixels(b)) => Arc::ptr_eq(a, b),
            (Self::Gicon(a), Self::Gicon(b)) => Rc::ptr_eq(a, b),
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StatusIconStorage {
    Empty,
    IconName,
    Pixbuf,
    Gicon,
    Stock,
}

#[derive(Clone, Debug)]
pub struct StatusIconGeometry {
    pub display_name: String,
    pub rectangle: GdkRectangle,
    pub horizontal: bool,
    pub size: i32,
    pub x11_window: Option<u32>,
}

#[derive(Clone)]
struct StatusState {
    source: StatusIconSource,
    title: String,
    name: String,
    tooltip_text: Option<String>,
    tooltip_markup: Option<String>,
    has_tooltip: bool,
    visible: bool,
    geometry: Option<StatusIconGeometry>,
    native_size: i32,
    native_horizontal: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StatusIconEventKind {
    Activate,
    ButtonPress,
    ButtonRelease,
    PopupMenu,
    QueryTooltip,
    Scroll,
    SizeChanged,
}

#[derive(Clone)]
pub enum StatusIconEvent {
    Activate,
    ButtonPress(GdkEvent),
    ButtonRelease(GdkEvent),
    PopupMenu {
        button: Option<u32>,
        timestamp: Option<u32>,
        x: i32,
        y: i32,
    },
    QueryTooltip {
        x: i32,
        y: i32,
        keyboard: bool,
        tooltip: crate::tooltip::Tooltip,
    },
    Scroll(GdkEvent),
    HostScroll {
        delta: i32,
        orientation: crate::system_tray::TrayScrollOrientation,
    },
    SizeChanged(i32),
}

impl StatusIconEvent {
    pub fn kind(&self) -> StatusIconEventKind {
        match self {
            Self::Activate => StatusIconEventKind::Activate,
            Self::ButtonPress(_) => StatusIconEventKind::ButtonPress,
            Self::ButtonRelease(_) => StatusIconEventKind::ButtonRelease,
            Self::PopupMenu { .. } => StatusIconEventKind::PopupMenu,
            Self::QueryTooltip { .. } => StatusIconEventKind::QueryTooltip,
            Self::Scroll(_) | Self::HostScroll { .. } => StatusIconEventKind::Scroll,
            Self::SizeChanged(_) => StatusIconEventKind::SizeChanged,
        }
    }
}

pub trait StatusIconClass {
    fn activate(&self, _icon: &StatusIcon) -> Result<(), StatusIconError> {
        Ok(())
    }

    fn popup_menu(
        &self,
        _icon: &StatusIcon,
        _event: &StatusIconEvent,
    ) -> Result<(), StatusIconError> {
        Ok(())
    }

    fn button_press_event(
        &self,
        _icon: &StatusIcon,
        _event: &GdkEvent,
    ) -> Result<bool, StatusIconError> {
        Ok(false)
    }

    fn button_release_event(
        &self,
        _icon: &StatusIcon,
        _event: &GdkEvent,
    ) -> Result<bool, StatusIconError> {
        Ok(false)
    }

    fn query_tooltip(
        &self,
        _icon: &StatusIcon,
        _x: i32,
        _y: i32,
        _keyboard: bool,
        _tooltip: &crate::tooltip::Tooltip,
    ) -> Result<bool, StatusIconError> {
        Ok(false)
    }

    fn scroll_event(&self, _icon: &StatusIcon, _event: &GdkEvent) -> Result<bool, StatusIconError> {
        Ok(false)
    }

    fn host_scroll(
        &self,
        _icon: &StatusIcon,
        _delta: i32,
        _orientation: crate::system_tray::TrayScrollOrientation,
    ) -> Result<bool, StatusIconError> {
        Ok(false)
    }

    fn size_changed(&self, _icon: &StatusIcon, _size: i32) -> Result<bool, StatusIconError> {
        Ok(false)
    }
}

struct DefaultStatusClass;

impl StatusIconClass for DefaultStatusClass {}

#[derive(Clone)]
pub enum StatusIconValue {
    Text(Option<String>),
    Bool(bool),
    Source(StatusIconSource),
    Storage(StatusIconStorage),
    Number(i32),
    Screen(Option<crate::gdk_desktop::GdkScreen>),
    Orientation(crate::box_layout::BoxOrientation),
}

/// Property name carried by the notify signal.
#[derive(Clone, Debug)]
pub struct StatusIconNotification {
    pub name: &'static str,
}

struct Inner {
    id: String,
    state: RefCell<StatusState>,
    class: Rc<dyn StatusIconClass>,
    worker: RefCell<Option<Rc<TrayWorker>>>,
    pending: RefCell<Vec<TrayFuture>>,
    info: RefCell<Option<TrayInfo>>,
    xembed: RefCell<Option<StatusIconXEmbed>>,
    default_screen: RefCell<Option<crate::gdk_desktop::GdkScreen>>,
    /// The tray window create_tray_window made; the icon owns and destroys it, as GTK
    /// destroys its tray plug when the status icon is finalized.
    owned_tray: RefCell<Option<crate::window::Window>>,
    /// The tray window a hide unrealized (GTK unrealizes its tray plug), rebound when shown.
    hidden_tray: RefCell<Option<(crate::window::Window, TrayBindingParts)>>,
    notify: Signal<StatusIconNotification>,
    events: Signal<StatusIconEvent, bool>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(native) = self.xembed.get_mut().take() {
            native.retire();
        }
        if let Some(window) = self.owned_tray.get_mut().take() {
            window.widget().destroy();
        }
    }
}

#[derive(Clone)]
pub struct StatusIcon(Rc<Inner>);

#[derive(Clone)]
pub struct WeakStatusIcon(Weak<Inner>);

impl WeakStatusIcon {
    pub fn upgrade(&self) -> Option<StatusIcon> {
        self.0.upgrade().map(StatusIcon)
    }
}

fn native_error(error: impl std::fmt::Debug) -> StatusIconError {
    StatusIconError::Native(format!("{error:?}"))
}

fn lifecycle(error: impl Into<crate::widget::WidgetNativeError>) -> StatusIconError {
    StatusIconError::Lifecycle(crate::window::WindowNativeError::Widget(error.into()))
}

impl StatusIcon {
    pub fn new(id: &str) -> Result<Self, StatusIconError> {
        Self::with_class(id, Rc::new(DefaultStatusClass))
    }

    pub fn with_class(id: &str, class: Rc<dyn StatusIconClass>) -> Result<Self, StatusIconError> {
        text(id)?;
        if id.is_empty() {
            return Err(StatusIconError::InvalidText);
        }
        Ok(Self(Rc::new(Inner {
            id: id.to_owned(),
            state: RefCell::new(StatusState {
                source: StatusIconSource::Empty,
                title: String::new(),
                name: String::new(),
                tooltip_text: None,
                tooltip_markup: None,
                has_tooltip: false,
                visible: true,
                geometry: None,
                native_size: 0,
                native_horizontal: true,
            }),
            class,
            worker: RefCell::new(None),
            pending: RefCell::new(Vec::new()),
            info: RefCell::new(None),
            xembed: RefCell::new(None),
            default_screen: RefCell::new(None),
            owned_tray: RefCell::new(None),
            hidden_tray: RefCell::new(None),
            notify: Signal::new(),
            events: Signal::new(),
        })))
    }

    pub fn new_from_icon_name(id: &str, name: &str) -> Result<Self, StatusIconError> {
        let icon = Self::new(id)?;
        icon.set_from_icon_name(name)?;
        Ok(icon)
    }

    pub fn new_for_display(
        id: &str,
        display: &crate::gdk_desktop::GdkNativeDisplay,
    ) -> Result<Self, StatusIconError> {
        if display.is_closed() {
            return Err(StatusIconError::StaleNative);
        }
        let icon = Self::new(id)?;
        icon.0
            .default_screen
            .replace(Some(display.get_default_screen().identity()));
        Ok(icon)
    }

    pub fn new_from_pixbuf(id: &str, pixels: Arc<ImagePixels>) -> Result<Self, StatusIconError> {
        let icon = Self::new(id)?;
        icon.set_from_pixbuf(Some(pixels))?;
        Ok(icon)
    }

    pub fn new_from_gicon(id: &str, gicon: Rc<GdkLaunchIcon>) -> Result<Self, StatusIconError> {
        let icon = Self::new(id)?;
        icon.set_from_gicon(gicon)?;
        Ok(icon)
    }

    pub fn new_from_stock(id: &str, stock: &str) -> Result<Self, StatusIconError> {
        let icon = Self::new(id)?;
        icon.set_from_stock(stock)?;
        Ok(icon)
    }

    /// GTK constructs through the file property, so an unreadable file leaves an empty pixbuf.
    pub fn new_from_file(id: &str, path: &std::path::Path) -> Result<Self, StatusIconError> {
        let icon = Self::new(id)?;
        let _ = icon.set_from_file(path);
        Ok(icon)
    }

    pub fn downgrade(&self) -> WeakStatusIcon {
        WeakStatusIcon(Rc::downgrade(&self.0))
    }

    fn snapshot_from(&self, state: &StatusState) -> Result<Arc<TraySnapshot>, StatusIconError> {
        let mut properties = TrayProperties::new(self.0.id.clone(), state.title.clone());
        properties.status = if state.visible {
            TrayStatus::Active
        } else {
            TrayStatus::Passive
        };
        match &state.source {
            StatusIconSource::Empty => {}
            StatusIconSource::IconName(name) | StatusIconSource::Stock(name) => {
                properties.icon_name = name.clone()
            }
            StatusIconSource::Pixels(pixels) => properties.icon_pixmaps.push(pixmap(pixels)?),
            StatusIconSource::Gicon(icon) => match icon.as_ref() {
                GdkLaunchIcon::Themed(names) => {
                    properties.icon_name = names.first().cloned().unwrap_or_default()
                }
                _ => {
                    return Err(StatusIconError::Image(
                        "this GIcon needs an explicit image resolver".to_owned(),
                    ));
                }
            },
        }
        if state.has_tooltip {
            properties.tooltip = TrayToolTip {
                icon_name: String::new(),
                pixmaps: Vec::new(),
                title: String::new(),
                description: state.tooltip_markup.clone().unwrap_or_default(),
            };
        }
        TraySnapshot::new(properties)
            .map(Arc::new)
            .map_err(native_error)
    }

    pub fn snapshot(&self) -> Result<Arc<TraySnapshot>, StatusIconError> {
        self.snapshot_from(&self.0.state.borrow())
    }

    pub fn connect_session(&self) -> Result<(), StatusIconError> {
        let worker = TrayWorker::connect_session(self.snapshot()?).map_err(native_error)?;
        self.attach_worker(Rc::new(worker))
    }

    pub fn attach_worker(&self, worker: Rc<TrayWorker>) -> Result<(), StatusIconError> {
        let future = worker
            .submit(TrayRequest::Update(self.snapshot()?))
            .map_err(|_| StatusIconError::Native("tray worker closed".to_owned()))?;
        self.0.worker.replace(Some(worker));
        self.0.pending.borrow_mut().push(future);
        Ok(())
    }

    fn emit_notify(&self, name: &'static str) {
        self.0.notify.emit(&StatusIconNotification { name });
    }

    // A rejected tray snapshot leaves state untouched; a closed worker drops the update.
    fn change(
        &self,
        names: &[&'static str],
        edit: impl FnOnce(&mut StatusState),
    ) -> Result<(), StatusIconError> {
        let mut next = self.0.state.borrow().clone();
        edit(&mut next);
        let worker = self.0.worker.borrow().clone();
        let snapshot = match worker {
            Some(_) => Some(self.snapshot_from(&next)?),
            None => None,
        };
        self.0.state.replace(next);
        if let (Some(worker), Some(snapshot)) = (worker, snapshot) {
            if let Ok(future) = worker.submit(TrayRequest::Update(snapshot)) {
                self.0.pending.borrow_mut().push(future);
            }
        }
        let native = self.0.xembed.borrow().clone();
        if let Some(native) = native {
            native.queue_refresh();
        }
        for name in names {
            self.emit_notify(name);
        }
        Ok(())
    }

    /// An empty name installs no image, as GTK's image definition refuses empty icon names.
    pub fn set_from_icon_name(&self, name: &str) -> Result<(), StatusIconError> {
        text(name)?;
        if name.is_empty() {
            return self.change_source(StatusIconSource::Empty);
        }
        self.change_source(StatusIconSource::IconName(name.to_owned()))
    }

    pub fn set_from_pixbuf(&self, pixels: Option<Arc<ImagePixels>>) -> Result<(), StatusIconError> {
        self.change_source(pixels.map_or(StatusIconSource::Empty, StatusIconSource::Pixels))
    }

    pub fn set_from_gicon(&self, icon: Rc<GdkLaunchIcon>) -> Result<(), StatusIconError> {
        self.change_source(StatusIconSource::Gicon(icon))
    }

    pub fn set_from_stock(&self, stock: &str) -> Result<(), StatusIconError> {
        text(stock)?;
        self.change_source(StatusIconSource::Stock(stock.to_owned()))
    }

    /// gtk_status_icon_set_image (frozen) queues the old source's property, storage-type, then
    /// the new source's property, each once; GObject's thaw emits the queue newest first.
    fn change_source(&self, source: StatusIconSource) -> Result<(), StatusIconError> {
        let old = source_property(&self.0.state.borrow().source);
        let mut names: Vec<&'static str> = Vec::new();
        for name in old
            .into_iter()
            .chain(["storage-type"])
            .chain(source_property(&source))
        {
            if !names.contains(&name) {
                names.push(name);
            }
        }
        names.reverse();
        self.change(&names, |state| state.source = source)
    }

    /// GTK set_from_file: gdk_pixbuf_new_from_file then set_from_pixbuf, so any decodable
    /// format loads its first frame and a failure installs no pixbuf; the cause is returned.
    pub fn set_from_file(&self, path: &std::path::Path) -> Result<(), StatusIconError> {
        let loaded =
            crate::image::load_image_file_pixels(path, crate::png::PngDecodeOptions::pixbuf());
        match loaded {
            Ok(pixels) => self.set_from_pixbuf(Some(pixels)),
            Err(error) => {
                self.set_from_pixbuf(None)?;
                Err(StatusIconError::ImageData(error))
            }
        }
    }

    /// Writable GTK properties; file is write-only and pixbuf/gicon take StatusIconValue::Source.
    pub fn set_property(&self, name: &str, value: StatusIconValue) -> Result<(), StatusIconError> {
        use StatusIconValue as V;
        match (name, value) {
            ("file", V::Text(Some(path))) => self.set_from_file(std::path::Path::new(&path)),
            // gtk_status_icon_set_from_file refuses a NULL file name: nothing changes.
            ("file", V::Text(None)) => Err(StatusIconError::InvalidValue),
            ("icon-name", V::Text(name)) => self.set_from_icon_name(name.as_deref().unwrap_or("")),
            ("stock", V::Text(stock)) => self.set_from_stock(stock.as_deref().unwrap_or("")),
            ("pixbuf", V::Source(StatusIconSource::Pixels(pixels))) => {
                self.set_from_pixbuf(Some(pixels))
            }
            ("pixbuf", V::Source(StatusIconSource::Empty)) => self.set_from_pixbuf(None),
            ("gicon", V::Source(StatusIconSource::Gicon(icon))) => self.set_from_gicon(icon),
            ("title", V::Text(title)) => self.set_title(title.as_deref().unwrap_or("")),
            ("visible", V::Bool(visible)) => self.set_visible(visible),
            ("has-tooltip", V::Bool(enabled)) => self.set_has_tooltip(enabled),
            ("tooltip-text", V::Text(text)) => self.set_tooltip_text(text.as_deref()),
            ("tooltip-markup", V::Text(markup)) => self.set_tooltip_markup(markup.as_deref()),
            ("screen", V::Screen(Some(screen))) => self.request_screen(&screen),
            _ => Err(StatusIconError::WrongProperty),
        }
    }

    pub fn get_pixbuf(&self) -> Option<Arc<ImagePixels>> {
        match &self.0.state.borrow().source {
            StatusIconSource::Pixels(pixels) => Some(pixels.clone()),
            _ => None,
        }
    }

    pub fn get_icon_name(&self) -> Option<String> {
        match &self.0.state.borrow().source {
            StatusIconSource::IconName(name) => Some(name.clone()),
            _ => None,
        }
    }

    pub fn get_stock(&self) -> Option<String> {
        match &self.0.state.borrow().source {
            StatusIconSource::Stock(name) => Some(name.clone()),
            _ => None,
        }
    }

    pub fn get_gicon(&self) -> Option<Rc<GdkLaunchIcon>> {
        match &self.0.state.borrow().source {
            StatusIconSource::Gicon(icon) => Some(icon.clone()),
            _ => None,
        }
    }

    pub fn get_storage_type(&self) -> StatusIconStorage {
        match &self.0.state.borrow().source {
            StatusIconSource::Empty => StatusIconStorage::Empty,
            StatusIconSource::IconName(_) => StatusIconStorage::IconName,
            StatusIconSource::Pixels(_) => StatusIconStorage::Pixbuf,
            StatusIconSource::Gicon(_) => StatusIconStorage::Gicon,
            StatusIconSource::Stock(_) => StatusIconStorage::Stock,
        }
    }

    pub fn get_title(&self) -> String {
        self.0.state.borrow().title.clone()
    }

    pub fn set_title(&self, title: &str) -> Result<(), StatusIconError> {
        text(title)?;
        self.change(&["title"], |state| state.title = title.to_owned())
    }

    /// gtk_status_icon_set_name: WM_CLASS of the tray window; a realized one is hidden,
    /// unrealized, renamed, shown and realized again, then docks anew, as GTK does.
    pub async fn set_name(&self, name: &str) -> Result<(), StatusIconError> {
        text(name)?;
        self.0.state.borrow_mut().name = name.to_owned();
        let binding = self.0.xembed.borrow().clone();
        let Some(binding) = binding else {
            return Ok(());
        };
        let window = binding.0.native.owner();
        let widget = window.widget();
        if !widget.get_realized() {
            return window
                .set_wmclass(Some(name), Some(name))
                .map_err(StatusIconError::Body);
        }
        let (window, parts) = self.release_binding(binding)?;
        // GTK re-realizes the tray plug keeping its allocation; the socket's size becomes the
        // default, so the window is never allocated smaller first (probe r02 status_tray).
        let kept = widget.allocation();
        widget.hide().map_err(lifecycle)?;
        widget.unrealize().await.map_err(lifecycle)?;
        window
            .set_wmclass(Some(name), Some(name))
            .map_err(StatusIconError::Body)?;
        if kept.width > 0 && kept.height > 0 {
            window
                .set_default_size(kept.width, kept.height)
                .map_err(StatusIconError::Body)?;
        }
        widget.show().map_err(lifecycle)?;
        self.bind_parts(&window, parts).await.map(drop)
    }

    pub fn get_visible(&self) -> bool {
        self.0.state.borrow().visible
    }

    /// gtk_status_icon_set_visible: hiding unrealizes the tray plug (embedded notifies before
    /// visible); showing realizes it and docks again (embedded after visible).
    pub fn set_visible(&self, visible: bool) -> Result<(), StatusIconError> {
        if visible == self.get_visible() {
            return Ok(());
        }
        if !visible {
            let binding = self.0.xembed.borrow().clone();
            let realized =
                binding.filter(|binding| binding.0.native.owner().widget().get_realized());
            if let Some(binding) = realized {
                let (window, parts) = self.release_binding(binding)?;
                window.widget().hide().map_err(lifecycle)?;
                if let Some(context) = parts.context.upgrade() {
                    let weak = self.downgrade();
                    let hidden = window.clone();
                    context.spawn_local(async move {
                        let still_hidden = weak.upgrade().is_some_and(|icon| !icon.get_visible());
                        if still_hidden {
                            let _ = hidden.widget().unrealize().await;
                        }
                    });
                }
                self.0.hidden_tray.replace(Some((window, parts)));
            }
            return self.change(&["visible"], |state| state.visible = false);
        }
        self.change(&["visible"], |state| state.visible = true)?;
        let hidden = self.0.hidden_tray.take();
        if let Some((window, parts)) = hidden {
            window.widget().show().map_err(lifecycle)?;
            let context = parts.context.upgrade().ok_or(StatusIconError::Destroyed)?;
            let weak = self.downgrade();
            context.spawn_local(async move {
                if let Some(icon) = weak.upgrade() {
                    let _ = icon.bind_parts(&window, parts).await;
                }
            });
        }
        Ok(())
    }

    pub fn get_has_tooltip(&self) -> bool {
        self.0.state.borrow().has_tooltip
    }

    pub fn set_has_tooltip(&self, enabled: bool) -> Result<(), StatusIconError> {
        if enabled == self.get_has_tooltip() {
            return Ok(());
        }
        self.change(&["has-tooltip"], |state| state.has_tooltip = enabled)?;
        self.apply_tray_tooltip()
    }

    // GTK keeps the tooltip on its tray icon widget, whose tooltip machinery shows it; the bound
    // tray window widget receives the same text or markup and has-tooltip.
    fn apply_tray_tooltip(&self) -> Result<(), StatusIconError> {
        let binding = self.0.xembed.borrow().clone();
        let Some(binding) = binding else {
            return Ok(());
        };
        let widget = binding.0.native.owner().widget();
        let (literal, markup, enabled) = {
            let state = self.0.state.borrow();
            (
                state.tooltip_text.clone(),
                state.tooltip_markup.clone(),
                state.has_tooltip,
            )
        };
        match literal {
            Some(literal) => widget.set_tooltip_text(Some(&literal)),
            None => widget.set_tooltip_markup(markup.as_deref()),
        }
        .map_err(lifecycle)?;
        widget.set_has_tooltip(enabled).map_err(lifecycle)
    }

    pub fn get_tooltip_markup(&self) -> Option<String> {
        self.0.state.borrow().tooltip_markup.clone()
    }

    pub fn get_tooltip_text(&self) -> Option<String> {
        let (literal, markup) = {
            let state = self.0.state.borrow();
            (state.tooltip_text.clone(), state.tooltip_markup.clone())
        };
        literal.or_else(|| {
            markup.as_deref().and_then(|markup| {
                crate::text_markup::TextMarkup::parse_for_text(markup)
                    .ok()
                    .map(crate::text_markup::TextMarkup::into_text)
            })
        })
    }

    pub fn set_tooltip_text(&self, value: Option<&str>) -> Result<(), StatusIconError> {
        if let Some(value) = value {
            text(value)?;
        }
        let value = value.filter(|value| !value.is_empty());
        let literal = value.map(|value| value.replace("\r\n", "\n").replace('\r', "\n"));
        let markup = value.map(crate::text_markup::escape_text);
        // GTK sets the tooltip on its tray widget: the status icon itself notifies nothing.
        self.change(&[], |state| {
            state.tooltip_text = literal;
            state.tooltip_markup = markup;
            state.has_tooltip = value.is_some();
        })?;
        self.apply_tray_tooltip()
    }

    pub fn set_tooltip_markup(&self, value: Option<&str>) -> Result<(), StatusIconError> {
        if let Some(value) = value {
            text(value)?;
        }
        let value = value.filter(|value| !value.is_empty());
        self.change(&[], |state| {
            state.tooltip_text = None;
            state.tooltip_markup = value.map(str::to_owned);
            state.has_tooltip = value.is_some();
        })?;
        self.apply_tray_tooltip()
    }

    /// The tray icon's query-tooltip relay: the status icon signal runs first (handlers, then
    /// the class); when unhandled, the widget default shows the tooltip markup if has-tooltip.
    pub fn query_tooltip(
        &self,
        x: i32,
        y: i32,
        keyboard: bool,
        tooltip: &crate::tooltip::Tooltip,
    ) -> Result<bool, StatusIconError> {
        let event = StatusIconEvent::QueryTooltip {
            x,
            y,
            keyboard,
            tooltip: tooltip.clone(),
        };
        if self.emit(event)? {
            return Ok(true);
        }
        let markup = {
            let state = self.0.state.borrow();
            state.tooltip_markup.clone().filter(|_| state.has_tooltip)
        };
        let Some(markup) = markup else {
            return Ok(false);
        };
        tooltip
            .set_markup(Some(&markup))
            .map_err(|_| StatusIconError::InvalidValue)?;
        Ok(true)
    }

    pub fn is_embedded(&self) -> bool {
        if let Some(native) = self.0.xembed.borrow().as_ref() {
            return native.0.plug.get_embedded();
        }
        self.0.info.borrow().as_ref().is_some_and(|info| {
            matches!(
                info.registration,
                TrayRegistration::Registered {
                    host_available: Some(true),
                    ..
                }
            )
        })
    }

    pub fn get_geometry(&self) -> Option<StatusIconGeometry> {
        let native = self.0.xembed.borrow().clone();
        match native {
            Some(native) => native.geometry().ok(),
            None => self.0.state.borrow().geometry.clone(),
        }
    }

    /// The last embedded size; a tray plug that left the tray (hidden, renamed) keeps it, as
    /// GTK's status icon keeps its size until the tray allocates it again.
    pub fn get_size(&self) -> i32 {
        let state = self.0.state.borrow();
        if self.0.xembed.borrow().is_some() {
            return state.native_size;
        }
        state
            .geometry
            .as_ref()
            .map_or(state.native_size, |geometry| geometry.size)
    }

    /// gtk_status_icon_get_x11_window_id: the tray window is realized first; when that creates a
    /// new native window the tray role is rebound on the main context. Returns its XID.
    pub fn get_x11_window_id(&self) -> Option<u32> {
        let binding = self.0.xembed.borrow().clone();
        if let Some(binding) = binding {
            let window = binding.0.native.owner();
            let realized = window.widget().get_realized();
            if !realized {
                window.widget().realize().ok()?;
            }
            let native = window.native_adapter()?;
            let id = native.native_window().native_window().id();
            if !realized || id != binding.0.native.native_window().native_window().id() {
                self.queue_rebind(&binding);
            }
            return Some(id);
        }
        let hidden = self
            .0
            .hidden_tray
            .borrow()
            .as_ref()
            .map(|(window, _)| window.clone());
        if let Some(window) = hidden {
            // GTK realizes the hidden tray plug to answer its XID.
            if !window.widget().get_realized() {
                window.widget().realize().ok()?;
            }
            let native = window.native_adapter()?;
            return Some(native.native_window().native_window().id());
        }
        self.0
            .state
            .borrow()
            .geometry
            .as_ref()
            .and_then(|geometry| geometry.x11_window)
    }

    pub fn observe_geometry(&self, geometry: StatusIconGeometry) -> Result<(), StatusIconError> {
        if geometry.size < 0 || geometry.rectangle.width < 0 || geometry.rectangle.height < 0 {
            return Err(StatusIconError::InvalidValue);
        }
        let size = geometry.size;
        self.change(&["size", "orientation"], |state| {
            state.geometry = Some(geometry)
        })?;
        self.emit(StatusIconEvent::SizeChanged(size))?;
        Ok(())
    }

    /// Activate and popup-menu run the class handler first and report handled; other
    /// events run connected handlers first and fall back to the class handler.
    pub fn emit(&self, event: StatusIconEvent) -> Result<bool, StatusIconError> {
        let class = self.0.class.clone();
        match &event {
            StatusIconEvent::Activate => {
                class.activate(self)?;
                self.0.events.emit_all(&event);
                return Ok(true);
            }
            StatusIconEvent::PopupMenu { .. } => {
                class.popup_menu(self, &event)?;
                self.0.events.emit_all(&event);
                return Ok(true);
            }
            _ => {}
        }
        if self.0.events.emit_handled(&event).is_some() {
            return Ok(true);
        }
        match &event {
            StatusIconEvent::ButtonPress(event) => class.button_press_event(self, event),
            StatusIconEvent::ButtonRelease(event) => class.button_release_event(self, event),
            StatusIconEvent::Scroll(event) => class.scroll_event(self, event),
            StatusIconEvent::HostScroll { delta, orientation } => {
                class.host_scroll(self, *delta, *orientation)
            }
            StatusIconEvent::QueryTooltip {
                x,
                y,
                keyboard,
                tooltip,
            } => class.query_tooltip(self, *x, *y, *keyboard, tooltip),
            StatusIconEvent::SizeChanged(size) => class.size_changed(self, *size),
            _ => Ok(false),
        }
    }

    /// Delivers completed host replies, then queued host input; returns completed replies.
    pub fn poll(&self, context: &mut Context<'_>) -> Result<usize, StatusIconError> {
        let pending = self.0.pending.take();
        let mut remaining = Vec::new();
        let mut completed = 0;
        let mut failure = None;
        for mut future in pending {
            match Pin::new(&mut future).poll(context) {
                Poll::Pending => remaining.push(future),
                Poll::Ready(reply) => {
                    completed += 1;
                    match reply {
                        Ok(
                            TrayReply::Updated { info, .. }
                            | TrayReply::Registration(info)
                            | TrayReply::Info(info),
                        ) => {
                            let embedded = self.is_embedded();
                            self.0.info.replace(Some(info));
                            if embedded != self.is_embedded() {
                                self.emit_notify("embedded");
                            }
                        }
                        Ok(TrayReply::Closed) => {
                            self.0.info.take();
                        }
                        Err(error) => failure = Some(native_error(error)),
                    }
                }
            }
        }
        remaining.append(&mut self.0.pending.borrow_mut());
        self.0.pending.replace(remaining);
        let worker = self.0.worker.borrow().clone();
        if let Some(worker) = worker {
            for event in worker.take_events() {
                if !self.get_visible() {
                    continue;
                }
                let event = match event.input {
                    TrayInput::Activate { .. } | TrayInput::SecondaryActivate { .. } => {
                        StatusIconEvent::Activate
                    }
                    TrayInput::ContextMenu { x, y } => StatusIconEvent::PopupMenu {
                        button: None,
                        timestamp: None,
                        x,
                        y,
                    },
                    TrayInput::Scroll { delta, orientation } => {
                        StatusIconEvent::HostScroll { delta, orientation }
                    }
                };
                self.emit(event)?;
            }
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(completed),
        }
    }

    pub fn connect_notify(
        &self,
        callback: impl Fn(&StatusIconNotification) + 'static,
    ) -> HandlerId {
        self.0.notify.connect(callback)
    }

    pub fn connect_event(
        &self,
        callback: impl Fn(&StatusIconEvent) -> bool + 'static,
    ) -> HandlerId {
        self.0.events.connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.events.disconnect(handler) || self.0.notify.disconnect(handler)
    }

    // GTK ignores size jitter of one pixel; a handled size-changed skips the default image update.
    fn native_metadata(
        &self,
        native: &StatusIconXEmbed,
        horizontal: Option<bool>,
        embedded_changed: bool,
        allocated: bool,
    ) -> Result<(), StatusIconError> {
        if !native.attached_to(self) {
            return Err(StatusIconError::StaleNative);
        }
        let allocation = native.0.native.owner().widget().allocation();
        // GTK's tray icon is only allocated by the socket: sizes follow allocations while
        // embedded; an unembedded window keeps the last embedded size (zero before any).
        let embedded = native.0.plug.get_embedded() && allocated;
        let (orientation_changed, size) = {
            let mut state = self.0.state.borrow_mut();
            let horizontal = horizontal.unwrap_or(state.native_horizontal);
            let orientation_changed = horizontal != state.native_horizontal;
            let size = if horizontal {
                allocation.height
            } else {
                allocation.width
            };
            if size < 0 {
                return Err(StatusIconError::InvalidValue);
            }
            let size_changed = embedded && state.native_size.abs_diff(size) > 1;
            if !orientation_changed && !size_changed && !embedded_changed {
                return Ok(());
            }
            state.native_horizontal = horizontal;
            if size_changed {
                state.native_size = size;
            }
            (orientation_changed, size_changed.then_some(size))
        };
        // GTK relays the tray plug's embedded notify at once; the size follows from the
        // socket's later allocation.
        for (name, changed) in [
            ("embedded", embedded_changed),
            ("orientation", orientation_changed),
            ("size", size.is_some()),
        ] {
            if changed {
                self.emit_notify(name);
            }
        }
        if let Some(size) = size {
            if self.emit(StatusIconEvent::SizeChanged(size))? {
                let source = self.0.state.borrow().source.clone();
                native.0.image_applied.replace(Some((source, size)));
            }
        }
        native.update_image()
    }

    /// gtk_window_get_screen of the tray window, else the screen recorded without one.
    pub fn get_screen(&self) -> Option<crate::gdk_desktop::GdkScreen> {
        self.0
            .xembed
            .borrow()
            .as_ref()
            .and_then(|native| native.0.native.owner().get_screen())
            .or_else(|| {
                // A hidden icon keeps its unrealized tray window and that window's screen.
                let hidden = self.0.hidden_tray.borrow();
                let (window, parts) = hidden.as_ref()?;
                Some(
                    window
                        .get_screen()
                        .unwrap_or_else(|| parts.display.get_default_screen()),
                )
            })
            .map(|screen| screen.identity())
            .or_else(|| self.0.default_screen.borrow().clone())
    }

    /// gtk_status_icon_set_screen: gtk_window_set_screen on the tray window, which a visible icon
    /// realizes and docks again on the new screen; notifies screen once when it changed.
    pub async fn set_screen(
        &self,
        screen: &crate::gdk_desktop::GdkNativeScreen,
    ) -> Result<(), StatusIconError> {
        let previous = self.get_screen();
        // gtk_window_set_screen returns at once for the window's own screen.
        if previous.as_ref() == Some(&screen.identity()) {
            return Ok(());
        }
        let binding = self.0.xembed.borrow().clone();
        match binding {
            None => {
                self.0.default_screen.replace(Some(screen.identity()));
            }
            Some(binding) => {
                let visible = self.get_visible();
                let (window, parts) = self.release_binding(binding)?;
                window
                    .set_screen(screen)
                    .await
                    .map_err(StatusIconError::Lifecycle)?;
                if visible {
                    self.bind_parts(&window, parts).await?;
                }
            }
        }
        if previous != self.get_screen() {
            self.emit_notify("screen");
        }
        Ok(())
    }

    // The screen property setter: resolves the screen through the tray window's native
    // services and moves the window on its main context.
    fn request_screen(
        &self,
        screen: &crate::gdk_desktop::GdkScreen,
    ) -> Result<(), StatusIconError> {
        let binding = self.0.xembed.borrow().clone();
        let Some(binding) = binding else {
            let previous = self.get_screen();
            self.0.default_screen.replace(Some(screen.clone()));
            if previous != self.get_screen() {
                self.emit_notify("screen");
            }
            return Ok(());
        };
        let services = binding
            .0
            .native
            .owner()
            .environment()
            .native_services()
            .ok_or(StatusIconError::StaleNative)?;
        let native = services
            .displays
            .list_displays()
            .into_iter()
            .find(|display| display.identity() == *screen.display())
            .and_then(|display| display.screen_numbered(screen.number()))
            .ok_or(StatusIconError::InvalidValue)?;
        let context = binding
            .0
            .context
            .upgrade()
            .ok_or(StatusIconError::Destroyed)?;
        let weak = self.downgrade();
        context.spawn_local(async move {
            if let Some(icon) = weak.upgrade() {
                let _ = icon.set_screen(&native).await;
            }
        });
        Ok(())
    }

    /// GTK's X11 tray icon window: an owned toplevel in the environment, named and placed on
    /// the recorded screen, realized through its native services and bound as the tray role.
    pub async fn create_tray_window(
        &self,
        environment: &crate::window_group::WindowEnvironment,
        time: u32,
    ) -> Result<StatusIconXEmbed, StatusIconError> {
        let services = environment
            .native_services()
            .ok_or(StatusIconError::StaleNative)?;
        let window =
            crate::window::Window::with_environment(environment).map_err(StatusIconError::Body)?;
        let name = self.0.state.borrow().name.clone();
        if !name.is_empty() {
            window
                .set_wmclass(Some(&name), Some(&name))
                .map_err(StatusIconError::Body)?;
        }
        let recorded = self.0.default_screen.borrow().clone();
        if let Some(screen) = recorded {
            let native = services
                .displays
                .list_displays()
                .into_iter()
                .find(|display| display.identity() == *screen.display())
                .and_then(|display| display.screen_numbered(screen.number()))
                .ok_or(StatusIconError::StaleNative)?;
            window
                .set_screen(&native)
                .await
                .map_err(StatusIconError::Lifecycle)?;
        }
        window.widget().realize().map_err(lifecycle)?;
        let native = window
            .native_adapter()
            .ok_or(StatusIconError::StaleNative)?;
        let screen = native.get_screen();
        let display = services
            .displays
            .list_displays()
            .into_iter()
            .find(|display| display.identity() == screen.get_display())
            .ok_or(StatusIconError::StaleNative)?;
        let context = services.events.context();
        let bound = self.bind_xembed(&native, &display, &context, time).await;
        if bound.is_ok() {
            if let Some(replaced) = self.0.owned_tray.replace(Some(window)) {
                replaced.widget().destroy();
            }
        }
        bound
    }

    // Retires a binding (out of the icon when current) and returns what rebinding its window
    // needs; dropping it releases the window adapter so a new native window can realize.
    fn release_binding(
        &self,
        binding: StatusIconXEmbed,
    ) -> Result<(crate::window::Window, TrayBindingParts), StatusIconError> {
        let current = self
            .0
            .xembed
            .borrow()
            .as_ref()
            .is_some_and(|slot| Rc::ptr_eq(&slot.0, &binding.0));
        if current {
            self.0.xembed.borrow_mut().take();
        }
        let window = binding.0.native.owner();
        let parts = TrayBindingParts {
            display: binding.0.display.clone(),
            context: binding.0.context.clone(),
            time: binding.0.time.get(),
        };
        let was_embedded = current && binding.0.embedded.get();
        binding.retire();
        // GTK unrealizes the tray plug, which leaves the tray: embedded turns false.
        if was_embedded {
            self.emit_notify("embedded");
        }
        Ok((window, parts))
    }

    // Realizes the tray window and binds the tray role to its current native window, keeping a
    // released binding's display services, context and docking time.
    async fn bind_parts(
        &self,
        window: &crate::window::Window,
        parts: TrayBindingParts,
    ) -> Result<StatusIconXEmbed, StatusIconError> {
        window.widget().realize().map_err(lifecycle)?;
        let native = window
            .native_adapter()
            .ok_or(StatusIconError::StaleNative)?;
        let screen = native.get_screen();
        let display = match window.environment().native_services() {
            Some(services) => services
                .displays
                .list_displays()
                .into_iter()
                .find(|display| display.identity() == screen.get_display()),
            None => None,
        }
        .or_else(|| {
            (parts.display.identity() == screen.get_display()).then(|| parts.display.clone())
        })
        .ok_or(StatusIconError::StaleNative)?;
        let context = parts.context.upgrade().ok_or(StatusIconError::Destroyed)?;
        self.bind_xembed(&native, &display, &context, parts.time)
            .await
    }

    // Binds a previous binding's tray window anew (its realized native window may differ).
    async fn rebind_tray(
        &self,
        previous: StatusIconXEmbed,
    ) -> Result<StatusIconXEmbed, StatusIconError> {
        let (window, parts) = self.release_binding(previous)?;
        self.bind_parts(&window, parts).await
    }

    fn queue_rebind(&self, binding: &StatusIconXEmbed) {
        let Some(context) = binding.0.context.upgrade() else {
            return;
        };
        let weak = self.downgrade();
        let binding = binding.clone();
        context.spawn_local(async move {
            if let Some(icon) = weak.upgrade() {
                let _ = icon.rebind_tray(binding).await;
            }
        });
    }

    pub fn get_orientation(&self) -> crate::box_layout::BoxOrientation {
        let horizontal = if self.0.xembed.borrow().is_some() {
            self.0.state.borrow().native_horizontal
        } else {
            self.0
                .state
                .borrow()
                .geometry
                .as_ref()
                .is_none_or(|geometry| geometry.horizontal)
        };
        if horizontal {
            crate::box_layout::BoxOrientation::Horizontal
        } else {
            crate::box_layout::BoxOrientation::Vertical
        }
    }

    pub fn property(&self, name: &str) -> Option<StatusIconValue> {
        match name {
            "embedded" => Some(StatusIconValue::Bool(self.is_embedded())),
            "size" => Some(StatusIconValue::Number(self.get_size())),
            "orientation" => Some(StatusIconValue::Orientation(self.get_orientation())),
            "screen" => Some(StatusIconValue::Screen(self.get_screen())),
            "visible" => Some(StatusIconValue::Bool(self.get_visible())),
            "title" => Some(StatusIconValue::Text(Some(self.get_title()))),
            "has-tooltip" => Some(StatusIconValue::Bool(self.get_has_tooltip())),
            "tooltip-markup" => Some(StatusIconValue::Text(self.get_tooltip_markup())),
            "tooltip-text" => Some(StatusIconValue::Text(self.get_tooltip_text())),
            "storage-type" => Some(StatusIconValue::Storage(self.get_storage_type())),
            _ => None,
        }
    }
}

struct StatusXEmbedInner {
    owner: WeakStatusIcon,
    plug: crate::xembed::Plug,
    native: crate::window::WindowNative,
    image: crate::image::Image,
    /// Source and size last rendered into the image, or handled by a size-changed callback.
    image_applied: RefCell<Option<(StatusIconSource, i32)>>,
    native_visible: Cell<Option<bool>>,
    display: crate::gdk_desktop::GdkNativeDisplay,
    context: crate::context::WeakMainContext,
    selection: crate::x11::X11Atom,
    opcode: crate::x11::X11Atom,
    manager_atom: crate::x11::X11Atom,
    orientation: crate::x11::X11Atom,
    cardinal: crate::x11::X11Atom,
    manager: Cell<Option<crate::x11::X11PeerWindow>>,
    embedded: Cell<bool>,
    retired: Cell<bool>,
    busy: Cell<bool>,
    dirty: Cell<bool>,
    task: Cell<Option<crate::context::TaskId>>,
    event_handler: Cell<Option<HandlerId>>,
    embedded_handler: Cell<Option<HandlerId>>,
    allocation_handler: Cell<Option<HandlerId>>,
    tooltip_handler: Cell<Option<HandlerId>>,
    time: Cell<u32>,
}

impl Drop for StatusXEmbedInner {
    fn drop(&mut self) {
        self.disconnect();
    }
}

impl StatusXEmbedInner {
    fn disconnect(&self) {
        if let Some(handler) = self.event_handler.take() {
            self.native.native_window().disconnect_event(handler);
        }
        if let Some(handler) = self.embedded_handler.take() {
            self.plug.widget().disconnect_notify(handler);
        }
        if let Some(handler) = self.allocation_handler.take() {
            self.native
                .owner()
                .widget()
                .disconnect_size_allocate(handler);
        }
        if let Some(handler) = self.tooltip_handler.take() {
            self.native
                .owner()
                .widget()
                .disconnect_query_tooltip(handler);
        }
        if let (Some(context), Some(task)) = (self.context.upgrade(), self.task.take()) {
            context.cancel(task);
        }
        self.plug.unbind();
    }
}

/// A tray role on the caller's real WindowNative. The caller retains native
/// creation/retirement ownership and forwards root/manager events to observe_event.
#[derive(Clone)]
pub struct StatusIconXEmbed(Rc<StatusXEmbedInner>);

impl StatusIconXEmbed {
    async fn execute(
        &self,
        operation: X11Operation,
    ) -> Result<X11OperationResult, StatusIconError> {
        let pending = self
            .0
            .display
            .worker()
            .submit(operation)
            .map_err(|error| StatusIconError::Worker(error.error))?;
        pending.await.map_err(StatusIconError::Worker)
    }

    async fn desktop(
        &self,
        operation: crate::x11::X11NativeDesktopOperation,
    ) -> Result<crate::x11::X11NativeDesktopResult, StatusIconError> {
        use crate::x11::{X11DesktopOperation, X11DesktopResult};
        let operation = X11Operation::Desktop(X11DesktopOperation::Native(operation));
        match self.execute(operation).await? {
            X11OperationResult::Desktop(X11DesktopResult::Native(result)) => Ok(result),
            _ => Err(StatusIconError::WrongNativeReply),
        }
    }

    async fn selection_owner(&self) -> Result<crate::x11::X11SelectionOwner, StatusIconError> {
        let operation = crate::x11::X11NativeDesktopOperation::SelectionOwnerGet {
            selection: self.0.selection,
        };
        match self.desktop(operation).await? {
            crate::x11::X11NativeDesktopResult::SelectionOwner(owner) => Ok(owner),
            _ => Err(StatusIconError::WrongNativeReply),
        }
    }

    /// Docks with the current tray manager, then publishes mapping, embedding,
    /// orientation, size, image and native visibility.
    pub async fn refresh(&self) -> Result<(), StatusIconError> {
        if self.0.busy.replace(true) {
            self.0.dirty.set(true);
            return Ok(());
        }
        self.0.dirty.set(false);
        let result = self.refresh_inner().await;
        self.0.busy.set(false);
        if self.0.dirty.get() {
            self.queue_refresh();
        }
        result
    }

    async fn refresh_inner(&self) -> Result<(), StatusIconError> {
        let owner = self.current()?;
        let manager = self.selection_owner().await?;
        self.current()?;
        let mut horizontal = None;
        if let Some(manager_window) = manager.window {
            let operation = crate::x11::X11NativeDesktopOperation::PropertyGet {
                window: manager_window,
                property: self.0.orientation,
                expected_type: Some(self.0.cardinal),
                offset: 0,
                length: 1,
                delete: false,
            };
            let property = match self.desktop(operation).await? {
                crate::x11::X11NativeDesktopResult::Property(property) => property,
                _ => return Err(StatusIconError::WrongNativeReply),
            };
            self.current()?;
            if property.property_type == Some(self.0.cardinal)
                && property.format == TRAY_PROPERTY_WORD_FORMAT
                && property.bytes_after == 0
            {
                if let Some(data) = property.data.as_ref().filter(|data| data.units() == 1) {
                    let word = data
                        .encoded()
                        .try_into()
                        .map_err(|_| StatusIconError::InvalidValue)?;
                    horizontal = Some(u32::from_le_bytes(word) == 0);
                }
            }
            let confirmed = self.selection_owner().await?;
            self.current()?;
            if confirmed.window != manager.window {
                return Err(StatusIconError::StaleNative);
            }
            if self.0.manager.get() != manager.window {
                let operation =
                    X11Operation::Desktop(crate::x11::X11DesktopOperation::ClientMessage {
                        destination: manager_window,
                        window: manager_window,
                        message_type: self.0.opcode,
                        payload: [
                            self.0.time.get(),
                            TRAY_REQUEST_DOCK,
                            self.0.plug.get_id().map_err(StatusIconError::XEmbed)?,
                            0,
                            0,
                        ],
                    });
                match self.execute(operation).await? {
                    X11OperationResult::Desktop(crate::x11::X11DesktopResult::Sent(_)) => {}
                    _ => return Err(StatusIconError::WrongNativeReply),
                }
                self.current()?;
            }
        }
        self.0.manager.set(manager.window);
        let mapped = self.0.plug.publish_mapped(owner.get_visible()).await;
        self.current()?;
        mapped.map_err(StatusIconError::XEmbed)?;
        let embedding = self.0.plug.refresh_embedding().await;
        self.current()?;
        embedding.map_err(StatusIconError::XEmbed)?;
        let embedded = self.0.plug.get_embedded();
        let embedded_changed = self.0.embedded.replace(embedded) != embedded;
        owner.native_metadata(self, horizontal, embedded_changed, false)?;
        let visible = owner.get_visible();
        self.0
            .native
            .owner()
            .widget()
            .set_visible(visible)
            .map_err(|error| StatusIconError::ImageData(error.into()))?;
        let mapped = visible && embedded;
        if self.0.native_visible.get() != Some(mapped) {
            let window = self.0.native.native_window();
            let result = if mapped {
                window.show_unraised().await
            } else {
                window.hide().await
            };
            result.map_err(StatusIconError::Window)?;
            self.current()?;
            self.0.native_visible.set(Some(mapped));
        }
        Ok(())
    }

    fn update_image(&self) -> Result<(), StatusIconError> {
        let owner = self.current()?;
        let source = owner.0.state.borrow().source.clone();
        let size = owner.get_size();
        let applied = self
            .0
            .image_applied
            .borrow()
            .as_ref()
            .is_some_and(|(old, old_size)| *old_size == size && old.same(&source));
        if applied {
            return Ok(());
        }
        let image = &self.0.image;
        let (semantic_size, pixel_size) = tray_icon_size(image, size);
        let result = match source.clone() {
            _ if size <= 0 => image.clear(),
            StatusIconSource::Empty => image.clear(),
            StatusIconSource::Pixels(pixels) => {
                let dimensions = pixels.dimensions();
                let longest = dimensions.width().max(dimensions.height());
                let side = u32::try_from(pixel_size).map_err(|_| StatusIconError::InvalidValue)?;
                let pixels = if longest > side {
                    let scaled = |value: u32| {
                        ((u64::from(value) * u64::from(side)) / u64::from(longest)).max(1) as u32
                    };
                    crate::image::scale_icon_pixels(
                        pixels,
                        scaled(dimensions.width()),
                        scaled(dimensions.height()),
                    )
                    .map_err(StatusIconError::ImageData)?
                } else {
                    pixels
                };
                image.set_from_pixbuf(Some(pixels))
            }
            StatusIconSource::IconName(name) => {
                image
                    .set_pixel_size(pixel_size)
                    .map_err(StatusIconError::ImageData)?;
                image.set_from_icon_name(Some(&name), semantic_size)
            }
            StatusIconSource::Gicon(icon) => {
                let icon = crate::image::ImageGicon::from_launch_icon(&icon)
                    .map_err(StatusIconError::ImageData)?;
                image
                    .set_pixel_size(pixel_size)
                    .map_err(StatusIconError::ImageData)?;
                image.set_from_gicon(Some(Arc::new(icon)), semantic_size)
            }
            StatusIconSource::Stock(stock) => image.set_from_stock(Some(&stock), semantic_size),
        };
        result.map_err(StatusIconError::ImageData)?;
        self.0.image_applied.replace(Some((source, size)));
        Ok(())
    }

    fn attached_to(&self, owner: &StatusIcon) -> bool {
        !self.0.retired.get()
            && owner
                .0
                .xembed
                .borrow()
                .as_ref()
                .is_some_and(|native| Rc::ptr_eq(&native.0, &self.0))
    }

    // The binding is usable while attached to a live icon on an open display.
    fn current(&self) -> Result<StatusIcon, StatusIconError> {
        let owner = self.0.owner.upgrade().ok_or(StatusIconError::Destroyed)?;
        if !self.attached_to(&owner) || self.0.display.is_closed() {
            return Err(StatusIconError::StaleNative);
        }
        Ok(owner)
    }

    fn geometry(&self) -> Result<StatusIconGeometry, StatusIconError> {
        let owner = self.current()?;
        let window = self.0.native.native_window();
        let origin = self
            .0
            .display
            .worker()
            .wait_native(window.get_origin())
            .map_err(StatusIconError::Worker)?
            .map_err(StatusIconError::Window)?;
        let coordinate = |value: f64| {
            let value = value.trunc();
            if !value.is_finite() || value < f64::from(i32::MIN) || value > f64::from(i32::MAX) {
                Err(StatusIconError::InvalidValue)
            } else {
                Ok(value as i32)
            }
        };
        // Only the tray's socket allocates GTK's plug: unembedded, it keeps its initial 1x1.
        let allocation = if self.0.plug.get_embedded() {
            self.0.native.owner().widget().allocation()
        } else {
            UNEMBEDDED_TRAY_ALLOCATION
        };
        Ok(StatusIconGeometry {
            display_name: self.0.native.get_screen().make_display_name(),
            rectangle: GdkRectangle {
                x: coordinate(origin.x)?,
                y: coordinate(origin.y)?,
                width: allocation.width,
                height: allocation.height,
            },
            horizontal: owner.get_orientation() == crate::box_layout::BoxOrientation::Horizontal,
            size: owner.get_size(),
            x11_window: Some(self.0.plug.get_id().map_err(StatusIconError::XEmbed)?),
        })
    }

    fn retire(&self) {
        if self.0.retired.replace(true) {
            return;
        }
        self.0.dirty.set(false);
        self.0.disconnect();
    }

    pub fn observe_event(&self, event: &crate::x11::X11Event) {
        use crate::x11::X11EventKind as Kind;
        if self.0.retired.get() {
            return;
        }
        let id = self.0.native.native_window().native_window().id();
        let is_manager = |window: &u32| {
            self.0
                .manager
                .get()
                .is_some_and(|manager| manager.id() == *window)
        };
        let relevant = match &event.kind {
            Kind::Configure { window, .. }
            | Kind::Reparent { window, .. }
            | Kind::Destroy { window, .. } => *window == id || is_manager(window),
            Kind::PropertyChanged { window, atom, .. } => {
                is_manager(window) && *atom == self.0.orientation.id()
            }
            Kind::SelectionOwnerChanged(change) => {
                change.is_for(self.0.native.native_window().native_window())
                    && change.selection == self.0.selection
            }
            Kind::ClientMessage {
                message_type,
                format,
                data,
                ..
            } => {
                *message_type == self.0.manager_atom.id()
                    && *format == TRAY_PROPERTY_WORD_FORMAT
                    && u32::from_le_bytes(
                        data[4..8].try_into().expect("selection announcement word"),
                    ) == self.0.selection.id()
            }
            _ => false,
        };
        if !relevant {
            return;
        }
        match &event.kind {
            Kind::PropertyChanged { time_ms, .. } => self.0.time.set(*time_ms),
            Kind::SelectionOwnerChanged(change) => self.0.time.set(change.time_ms),
            Kind::ClientMessage { data, .. } => self.0.time.set(u32::from_le_bytes(
                data[..4].try_into().expect("selection announcement time"),
            )),
            _ => {}
        }
        self.queue_refresh();
    }

    // Coalesces refresh requests into one main-context task that reruns while dirty.
    fn queue_refresh(&self) {
        if self.0.retired.get() {
            return;
        }
        self.0.dirty.set(true);
        if self.0.busy.get() || self.0.task.get().is_some() {
            return;
        }
        let Some(context) = self.0.context.upgrade() else {
            return;
        };
        let weak = Rc::downgrade(&self.0);
        let task = context.spawn_local(async move {
            while let Some(inner) = weak.upgrade() {
                let native = StatusIconXEmbed(inner);
                if native.0.retired.get() || native.0.busy.get() || !native.0.dirty.get() {
                    native.0.task.set(None);
                    return;
                }
                let _ = native.refresh().await;
            }
        });
        self.0.task.set(Some(task));
    }
}

impl StatusIcon {
    /// Attach a native tray role to an already realized caller-owned body. The
    /// timestamp is caller/server event time, never a fabricated fresh server time.
    pub async fn bind_xembed(
        &self,
        native: &crate::window::WindowNative,
        display: &crate::gdk_desktop::GdkNativeDisplay,
        context: &crate::context::MainContext,
        time: u32,
    ) -> Result<StatusIconXEmbed, StatusIconError> {
        let plug = crate::xembed::Plug::bind(native, display)
            .await
            .map_err(StatusIconError::XEmbed)?;
        let image = match native.owner().child() {
            Some(child) => child
                .downcast_ref::<crate::image::Image>()
                .cloned()
                .ok_or(StatusIconError::InvalidValue)?,
            None => {
                let image = crate::image::Image::new();
                native
                    .owner()
                    .set_child(Some(&crate::widget_object::OwnedWidget::new(image.clone())))
                    .map_err(StatusIconError::Body)?;
                image
            }
        };
        image
            .widget()
            .set_visible(true)
            .map_err(|error| StatusIconError::ImageData(error.into()))?;
        if image.icon_provider().is_none() {
            image
                .set_icon_provider(Some(Rc::new(native.owner().environment().icon_theme())))
                .map_err(StatusIconError::ImageData)?;
        }
        let names = [
            format!("_NET_SYSTEM_TRAY_S{}", native.get_screen().get_number()),
            "_NET_SYSTEM_TRAY_OPCODE".to_owned(),
            "_NET_SYSTEM_TRAY_ORIENTATION".to_owned(),
            "CARDINAL".to_owned(),
            "MANAGER".to_owned(),
        ];
        let mut atoms = Vec::new();
        for name in names {
            let name =
                crate::x11::X11AtomName::new(name.into_bytes()).map_err(StatusIconError::X11)?;
            let pending = display
                .worker()
                .submit(X11Operation::InternAtom {
                    name,
                    only_if_exists: false,
                })
                .map_err(|error| StatusIconError::Worker(error.error))?;
            let atom = match pending.await.map_err(StatusIconError::Worker)? {
                X11OperationResult::AtomInterned(atom) => {
                    atom.ok_or(StatusIconError::WrongNativeReply)?
                }
                _ => return Err(StatusIconError::WrongNativeReply),
            };
            atoms.push(atom);
        }
        let embedded = plug.get_embedded();
        let binding = StatusIconXEmbed(Rc::new(StatusXEmbedInner {
            owner: self.downgrade(),
            plug,
            native: native.clone(),
            image,
            image_applied: RefCell::new(None),
            native_visible: Cell::new(None),
            display: display.clone(),
            context: context.downgrade(),
            selection: atoms[0],
            opcode: atoms[1],
            orientation: atoms[2],
            cardinal: atoms[3],
            manager_atom: atoms[4],
            manager: Cell::new(None),
            embedded: Cell::new(embedded),
            retired: Cell::new(false),
            busy: Cell::new(false),
            dirty: Cell::new(false),
            task: Cell::new(None),
            event_handler: Cell::new(None),
            embedded_handler: Cell::new(None),
            allocation_handler: Cell::new(None),
            tooltip_handler: Cell::new(None),
            time: Cell::new(time),
        }));
        let weak = Rc::downgrade(&binding.0);
        let handler = native.native_window().connect_event(move |event| {
            if let Some(inner) = weak.upgrade() {
                StatusIconXEmbed(inner).observe_event(event);
            }
        });
        binding.0.event_handler.set(Some(handler));
        let weak = Rc::downgrade(&binding.0);
        let handler = binding
            .0
            .plug
            .widget()
            .connect_notify(Some("embedded"), move |_| {
                let Some(native) = weak.upgrade().map(StatusIconXEmbed) else {
                    return;
                };
                let embedded = native.0.plug.get_embedded();
                let changed = native.0.embedded.replace(embedded) != embedded;
                if let Ok(owner) = native.current() {
                    let _ = owner.native_metadata(&native, None, changed, false);
                }
            });
        binding.0.embedded_handler.set(Some(handler));
        let weak = Rc::downgrade(&binding.0);
        let handler = native
            .owner()
            .widget()
            .connect_size_allocate(move |_| {
                let Some(native) = weak.upgrade().map(StatusIconXEmbed) else {
                    return;
                };
                if let Ok(owner) = native.current() {
                    let _ = owner.native_metadata(&native, None, false, true);
                    native.queue_refresh();
                }
            })
            .map_err(|_| StatusIconError::Destroyed)?;
        binding.0.allocation_handler.set(Some(handler));
        // The tray widget's query-tooltip runs the status icon signal first, as GTK connects it.
        let weak = self.downgrade();
        let handler = native
            .owner()
            .widget()
            .connect_query_tooltip(move |query| {
                weak.upgrade().is_some_and(|icon| {
                    icon.emit(StatusIconEvent::QueryTooltip {
                        x: query.x,
                        y: query.y,
                        keyboard: query.keyboard,
                        tooltip: query.tooltip.clone(),
                    })
                    .unwrap_or(false)
                })
            })
            .map_err(|_| StatusIconError::Destroyed)?;
        binding.0.tooltip_handler.set(Some(handler));
        let was_embedded = self.is_embedded();
        let previous_screen = self.get_screen();
        let previous_size = self.get_size();
        let previous_horizontal =
            self.get_orientation() == crate::box_layout::BoxOrientation::Horizontal;
        {
            let mut state = self.0.state.borrow_mut();
            state.native_size = previous_size;
            state.native_horizontal = previous_horizontal;
        }
        let previous = self.0.xembed.replace(Some(binding.clone()));
        if let Some(previous) = previous {
            previous.retire();
        }
        let name = self.0.state.borrow().name.clone();
        if !name.is_empty() {
            native
                .owner()
                .set_wmclass(Some(&name), Some(&name))
                .map_err(StatusIconError::Body)?;
        }
        self.apply_tray_tooltip()?;
        self.native_metadata(&binding, None, was_embedded != embedded, false)?;
        if previous_screen != self.get_screen() {
            self.emit_notify("screen");
        }
        // Refresh failures leave the binding usable; a tray manager may appear later.
        let _ = binding.refresh().await;
        if !binding.attached_to(self) {
            return Err(StatusIconError::StaleNative);
        }
        Ok(binding)
    }
}

/// What a released tray binding hands to the next binding of the same tray window.
/// GTK's never-allocated widget allocation, the geometry of a tray plug no tray embedded.
const UNEMBEDDED_TRAY_ALLOCATION: GdkRectangle = GdkRectangle {
    x: -1,
    y: -1,
    width: 1,
    height: 1,
};

struct TrayBindingParts {
    display: crate::gdk_desktop::GdkNativeDisplay,
    context: crate::context::WeakMainContext,
    time: u32,
}

/// Menu origin chosen by StatusIcon::position_menu, with GTK's push-in result.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StatusIconMenuPosition {
    pub x: i32,
    pub y: i32,
    pub push_in: bool,
}

impl StatusIcon {
    /// GTK position_menu: move the menu to the tray's screen and monitor, then place it after the
    /// icon or flip before it to fit the work area (mirrored for RTL); needs the XEmbed tray.
    pub async fn position_menu(
        &self,
        menu: &crate::menu::Menu,
    ) -> Result<StatusIconMenuPosition, StatusIconError> {
        let native = self
            .0
            .xembed
            .borrow()
            .clone()
            .ok_or(StatusIconError::StaleNative)?;
        let geometry = native.geometry()?;
        let screen = native.0.native.get_screen();
        let menu_error =
            |error: crate::menu::MenuError| StatusIconError::Native(format!("{error:?}"));
        menu.set_screen(Some(&screen.identity()))
            .map_err(menu_error)?;
        let window = native.0.native.native_window();
        let monitor = screen
            .get_monitor_at_window(&window)
            .await
            .ok()
            .flatten()
            .unwrap_or(0);
        let monitor_number = i32::try_from(monitor).map_err(|_| StatusIconError::InvalidValue)?;
        menu.set_monitor(monitor_number).map_err(menu_error)?;
        let workarea = screen
            .get_monitor_workarea(monitor)
            .ok_or(StatusIconError::InvalidValue)?;
        let (request, _) = menu
            .widget()
            .get_preferred_size()
            .map_err(|error| StatusIconError::Native(format!("{error:?}")))?;
        let rtl = native.0.native.owner().widget().direction()
            == crate::widget_layout::WidgetLayoutDirection::RightToLeft;
        let area = GdkRectangle {
            x: workarea.x as i32,
            y: workarea.y as i32,
            width: workarea.width as i32,
            height: workarea.height as i32,
        };
        Ok(place_tray_menu(
            &geometry,
            (request.width, request.height),
            rtl,
            area,
        ))
    }
}

// The flip rules of gtkstatusicon.c: try after the icon, then before it, then whichever side
// has more room; vertical panels offset horizontally, horizontal panels vertically.
fn place_tray_menu(
    geometry: &StatusIconGeometry,
    menu: (i32, i32),
    rtl: bool,
    monitor: GdkRectangle,
) -> StatusIconMenuPosition {
    let icon = geometry.rectangle;
    let (width, height, x_offset, y_offset) = if geometry.horizontal {
        (icon.width, 0, 0, icon.height)
    } else {
        (0, icon.height, icon.width, 0)
    };
    let (menu_width, menu_height) = menu;
    let right = monitor.x + monitor.width;
    let bottom = monitor.y + monitor.height;
    let (x, y) = (icon.x, icon.y);
    let after_x = x + x_offset;
    let before_x = x - (menu_width - width);
    let x = if rtl {
        if before_x >= monitor.x {
            before_x
        } else if after_x + menu_width < right || right - after_x >= x {
            after_x
        } else {
            before_x
        }
    } else if after_x + menu_width < right {
        after_x
    } else if before_x >= monitor.x || right - after_x <= x {
        before_x
    } else {
        after_x
    };
    let after_y = y + y_offset;
    let before_y = y - (menu_height - height);
    let y = if after_y + menu_height < bottom {
        after_y
    } else if before_y >= monitor.y || bottom - after_y <= y {
        before_y
    } else {
        after_y
    };
    StatusIconMenuPosition {
        x,
        y,
        push_in: false,
    }
}

fn tray_icon_size(image: &crate::image::Image, size: i32) -> (crate::icon_set::IconSize, i32) {
    use crate::icon_set::IconSize;
    let sizes = image.icon_sizes();
    let mut chosen = (IconSize::SMALL_TOOLBAR, 0);
    let mut distance = u32::MAX;
    for semantic in [
        IconSize::MENU,
        IconSize::SMALL_TOOLBAR,
        IconSize::LARGE_TOOLBAR,
        IconSize::BUTTON,
        IconSize::DRAG_AND_DROP,
        IconSize::DIALOG,
    ] {
        if let Some((width, height)) = sizes.lookup(semantic) {
            let candidate = size.abs_diff(width).max(size.abs_diff(height));
            if candidate < distance {
                distance = candidate;
                chosen = (semantic, width.max(height));
            }
        }
    }
    chosen
}

// Tray properties travel as D-Bus strings, which cannot contain NUL.
fn text(value: &str) -> Result<(), StatusIconError> {
    if value.contains('\0') {
        Err(StatusIconError::InvalidText)
    } else {
        Ok(())
    }
}

fn pixmap(pixels: &ImagePixels) -> Result<TrayIconPixmap, StatusIconError> {
    let surface = pixels.surface();
    let dimensions = surface.dimensions();
    let mut argb = Vec::with_capacity(surface.pixels().len() * 4);
    for pixel in surface.pixels() {
        let pixel = ProfiledColor::from_pixel(*pixel, pixels.profile())
            .convert(RgbProfile::Srgb)
            .color
            .to_pixel();
        argb.extend_from_slice(&[pixel.alpha, pixel.red, pixel.green, pixel.blue]);
    }
    TrayIconPixmap::new(dimensions.width(), dimensions.height(), argb).map_err(native_error)
}
