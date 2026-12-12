//! Module: hex_toolkit::link_button
//! Purpose: Own a concrete Button's URI, visited state and activate-link URI launches.
//! Created: 2026-10-07
//! Architecture: The shared Button supplies input/paint/base ownership; clicked emits
//! activate-link, whose run-last class closure opens the URI through the portal launcher.
//! GTK3.24.52 gtklinkbutton.c, Emmanuele Bassi and GTK contributors, LGPL-2.0-or-later,
//! informs labels, URI notifications, visited reset, run-last activation, the URI tooltip and
//! the URI drag source. The copy-URL context menu is absent.

use crate::signal::{HandledSignal, HandlerId};
use crate::uri_launcher::{UriLaunchError, UriLaunchFuture};
use crate::widget::{Button, ButtonRelief, WidgetError, WidgetState, WidgetStateFlags};
use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::{Rc, Weak};
use std::sync::Arc;

const LINK_BUTTON_NOTIFY_DETAILS: [&str; 2] = ["uri", "visited"];
const LINK_BUTTON_DRAG_TARGETS: [&str; 2] = ["text/uri-list", "_NETSCAPE_URL"];
const LINK_BUTTON_DRAG_LINE_END: &str = "\r\n";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LinkButtonProperty {
    Uri,
    Visited,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LinkButtonPropertyValue {
    Uri(Option<Arc<str>>),
    Visited(bool),
}

#[derive(Clone, Debug)]
pub struct LinkButtonPropertyNotification {
    pub property: LinkButtonProperty,
    pub value: LinkButtonPropertyValue,
}

/// Overridable GtkLinkButton class closure for activate-link; it runs after connected handlers
/// and only when none handled the emission. The default opens the URI.
pub trait LinkButtonClass {
    fn activate_link(&self, link: &LinkButton) -> bool {
        link.activate_link_default()
    }
}

struct DefaultLinkButtonClass;

impl LinkButtonClass for DefaultLinkButtonClass {}

#[derive(Debug)]
pub enum LinkButtonError {
    /// A null URI was assigned through the property interface.
    InvalidUri,
    WrongProperty,
    Widget(WidgetError),
    Style(crate::widget::WidgetStyleError),
    Drag(crate::widget::WidgetDragError),
    /// An open intent of another link button.
    ForeignIntent,
    /// The intent was completed, or a newer begin_open replaced it.
    RetiredIntent,
    /// The URI was set since the intent began; the intent is retired.
    UriChanged,
}

/// A caller-declared open in progress: the exact link body (weak), its request generation and
/// the URI generation and value it opens.
#[derive(Clone, Debug)]
pub struct LinkButtonOpenIntent {
    link: WeakLinkButton,
    request: u64,
    uri_generation: u64,
    uri: Arc<str>,
}

impl LinkButtonOpenIntent {
    pub fn uri(&self) -> &str {
        &self.uri
    }
}

impl fmt::Debug for WeakLinkButton {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("WeakLinkButton")
    }
}

impl From<crate::widget::WidgetDragError> for LinkButtonError {
    fn from(error: crate::widget::WidgetDragError) -> Self {
        Self::Drag(error)
    }
}

impl From<crate::selection_data::SelectionDataError> for LinkButtonError {
    fn from(error: crate::selection_data::SelectionDataError) -> Self {
        Self::Drag(crate::widget::WidgetDragError::Targets(error))
    }
}

impl fmt::Display for LinkButtonError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "link button refusal: {self:?}")
    }
}

impl std::error::Error for LinkButtonError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(source) => Some(source),
            Self::Style(source) => Some(source),
            _ => None,
        }
    }
}

impl From<WidgetError> for LinkButtonError {
    fn from(source: WidgetError) -> Self {
        Self::Widget(source)
    }
}

impl From<crate::widget::WidgetStyleError> for LinkButtonError {
    fn from(source: crate::widget::WidgetStyleError) -> Self {
        Self::Style(source)
    }
}

struct Inner {
    button: Button,
    uri: RefCell<Arc<str>>,
    visited: Cell<bool>,
    class: Rc<dyn LinkButtonClass>,
    launch: RefCell<Option<UriLaunchFuture>>,
    open_error: RefCell<Option<UriLaunchError>>,
    activate_link: HandledSignal<LinkButton>,
    click_handler: Cell<Option<HandlerId>>,
    uri_generation: Cell<u64>,
    open_requests: Cell<u64>,
    open_pending: Cell<Option<u64>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(handler) = self.click_handler.take() {
            self.button.disconnect_clicked(handler);
        }
    }
}

/// Concrete link body sharing its Button with input, painting and containers; Button clones keep
/// the base alive and dropping the link detaches weak forwarding without destroying it.
#[derive(Clone)]
pub struct LinkButton {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakLinkButton {
    inner: Weak<Inner>,
}

impl WeakLinkButton {
    pub fn upgrade(&self) -> Option<LinkButton> {
        self.inner.upgrade().map(|inner| LinkButton { inner })
    }
}

impl LinkButton {
    /// Construct a hidden, sensitive Button whose literal caption is the URI.
    pub fn new(uri: &str) -> Result<Self, LinkButtonError> {
        Self::new_with_label(uri, None)
    }

    /// Construct with an explicit caption; None uses the URI.
    pub fn new_with_label(uri: &str, label: Option<&str>) -> Result<Self, LinkButtonError> {
        Self::with_class(uri, label, Rc::new(DefaultLinkButtonClass))
    }

    /// Construct with an application class closure for activate-link.
    pub fn with_class(
        uri: &str,
        label: Option<&str>,
        class: Rc<dyn LinkButtonClass>,
    ) -> Result<Self, LinkButtonError> {
        let link = Self {
            inner: Rc::new(Inner {
                button: Button::new(label.unwrap_or(uri).to_owned()),
                uri: RefCell::new(Arc::from(uri)),
                visited: Cell::new(false),
                class,
                launch: RefCell::new(None),
                open_error: RefCell::new(None),
                activate_link: HandledSignal::new(),
                click_handler: Cell::new(None),
                uri_generation: Cell::new(0),
                open_requests: Cell::new(0),
                open_pending: Cell::new(None),
            }),
        };
        link.widget()
            .set_constructed_type("GtkLinkButton", "button");
        link.button().set_relief(ButtonRelief::None)?;
        link.widget()
            .set_state_flags(WidgetStateFlags::LINK, false)?;
        let context = link.widget().get_style_context()?;
        context
            .add_class("link")
            .map_err(crate::widget::WidgetStyleError::from)?;
        let weak = link.downgrade();
        let handler = link.button().connect_clicked(move |_| {
            if let Some(link) = weak.upgrade() {
                let _ = link.activate_link();
            }
        })?;
        link.inner.click_handler.set(Some(handler));
        link.install_uri_tooltip()?;
        link.install_uri_drag_source()?;
        Ok(link)
    }

    // The URI is the tooltip when no tooltip text or markup is set and the caption differs.
    fn install_uri_tooltip(&self) -> Result<(), LinkButtonError> {
        self.widget().set_has_tooltip(true)?;
        let weak = self.downgrade();
        self.widget().connect_query_tooltip(move |query| {
            let Some(link) = weak.upgrade() else {
                return false;
            };
            let widget = link.widget();
            let label = link.button().label_option().unwrap_or_default();
            let uri = link.get_uri();
            if widget.get_tooltip_text().is_some()
                || widget.get_tooltip_markup().is_some()
                || label.is_empty()
                || label == *uri
            {
                return false;
            }
            query.tooltip.set_text(Some(&uri)).is_ok()
        })?;
        Ok(())
    }

    // Button-1 copy drags offer the URI plus a line end in the requested target.
    fn install_uri_drag_source(&self) -> Result<(), LinkButtonError> {
        let targets = LINK_BUTTON_DRAG_TARGETS
            .iter()
            .map(|name| {
                crate::selection_data::SelectionTargetEntry::new(
                    name,
                    crate::selection_data::SelectionTargetFlags::default(),
                    0,
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        self.widget().drag_source_set(
            crate::gdk_event::GDK_BUTTON1_MASK,
            &targets,
            crate::gdk_drag::GdkDragActions::new([crate::gdk_drag::GdkDragAction::Copy]),
        )?;
        let weak = self.downgrade();
        self.widget().connect_drag_data_get(move |request| {
            let Some(link) = weak.upgrade() else {
                return;
            };
            let Ok(mut data) = request.data() else {
                return;
            };
            let payload = format!("{}{LINK_BUTTON_DRAG_LINE_END}", link.get_uri());
            let target = data.target().clone();
            data.set(
                target,
                crate::selection_data::SelectionFormat::Bits8,
                payload.as_bytes(),
            );
            let _ = request.set_data(data);
        })?;
        Ok(())
    }

    /// Actual inherited Button for existing input registration and paint captures.
    pub fn button(&self) -> &Button {
        &self.inner.button
    }

    pub fn widget(&self) -> &WidgetState {
        self.button().widget()
    }

    pub fn downgrade(&self) -> WeakLinkButton {
        WeakLinkButton {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn get_uri(&self) -> Arc<str> {
        self.inner.uri.borrow().clone()
    }

    pub fn get_visited(&self) -> bool {
        self.inner.visited.get()
    }

    pub fn get_property(&self, property: LinkButtonProperty) -> LinkButtonPropertyValue {
        match property {
            LinkButtonProperty::Uri => LinkButtonPropertyValue::Uri(Some(self.get_uri())),
            LinkButtonProperty::Visited => LinkButtonPropertyValue::Visited(self.get_visited()),
        }
    }

    pub fn set_property(
        &self,
        property: LinkButtonProperty,
        value: LinkButtonPropertyValue,
    ) -> Result<(), LinkButtonError> {
        self.widget().ensure_live()?;
        let _freeze = self.widget().freeze_property_notify();
        let result = match (property, value) {
            (LinkButtonProperty::Uri, LinkButtonPropertyValue::Uri(Some(uri))) => {
                self.set_uri(&uri)
            }
            (LinkButtonProperty::Uri, LinkButtonPropertyValue::Uri(None)) => {
                Err(LinkButtonError::InvalidUri)
            }
            (LinkButtonProperty::Visited, LinkButtonPropertyValue::Visited(visited)) => {
                return self.set_visited(visited);
            }
            _ => return Err(LinkButtonError::WrongProperty),
        };
        // URI lacks EXPLICIT_NOTIFY upstream, so even a refused null input notifies.
        self.widget().notify_property("uri");
        result
    }

    pub fn connect_property_notify(
        &self,
        callback: impl Fn(&LinkButtonPropertyNotification) + 'static,
    ) -> HandlerId {
        let weak = self.downgrade();
        self.widget()
            .connect_notify_details(&LINK_BUTTON_NOTIFY_DETAILS, move |event| {
                let property = match event.name {
                    "uri" => LinkButtonProperty::Uri,
                    "visited" => LinkButtonProperty::Visited,
                    _ => return,
                };
                if let Some(link) = weak.upgrade() {
                    callback(&LinkButtonPropertyNotification {
                        property,
                        value: link.get_property(property),
                    });
                }
            })
    }

    pub fn disconnect_property_notify(&self, handler: HandlerId) -> bool {
        self.widget().disconnect_notify(handler)
    }

    /// Assigns and notifies even an equal URI, then resets visited.
    pub fn set_uri(&self, uri: &str) -> Result<(), LinkButtonError> {
        // Terminal destroy: a destroyed link keeps its last URI and visited state.
        self.widget().ensure_live()?;
        *self.inner.uri.borrow_mut() = Arc::from(uri);
        let generation = &self.inner.uri_generation;
        generation.set(generation.get().wrapping_add(1));
        self.widget().notify_property("uri");
        self.set_visited(false)
    }

    /// Changed-only visited assignment; swaps the LINK/VISITED state flags before notifying.
    pub fn set_visited(&self, visited: bool) -> Result<(), LinkButtonError> {
        self.widget().ensure_live()?;
        if self.inner.visited.replace(visited) == visited {
            return Ok(());
        }
        let (unset, set) = if visited {
            (WidgetStateFlags::LINK, WidgetStateFlags::VISITED)
        } else {
            (WidgetStateFlags::VISITED, WidgetStateFlags::LINK)
        };
        self.widget().unset_state_flags(unset)?;
        self.widget().set_state_flags(set, false)?;
        self.widget().notify_property("visited");
        Ok(())
    }

    /// Handlers run before the class closure; the first true stops the emission.
    pub fn connect_activate_link(
        &self,
        callback: impl Fn(&LinkButton) -> bool + 'static,
    ) -> HandlerId {
        self.inner.activate_link.connect(callback)
    }

    pub fn disconnect_activate_link(&self, handler: HandlerId) -> bool {
        self.inner.activate_link.disconnect(handler)
    }

    pub fn activate(&self) -> Result<(), WidgetError> {
        self.button().activate()
    }

    /// Emits activate-link (handlers, then the class closure unless handled) and returns whether
    /// it was handled; like gtk_link_button_clicked it needs only a live link.
    pub fn activate_link(&self) -> Result<bool, LinkButtonError> {
        self.widget().ensure_live()?;
        if self.inner.activate_link.emit_handled(self).is_some() {
            return Ok(true);
        }
        self.widget().ensure_live()?;
        let class = self.inner.class.clone();
        Ok(class.activate_link(self))
    }

    /// GTK default: open the URI over the containing window; a refused launch is kept for
    /// take_open_error (false), a started one marks the link visited (true).
    pub fn activate_link_default(&self) -> bool {
        let parent = self.widget().containing_window().ok().flatten();
        let uri = self.get_uri();
        let launch = match crate::uri_launcher::show_uri_on_window(
            parent.as_ref(),
            &uri,
            crate::gdk_desktop::GDK_CURRENT_TIME,
        ) {
            Ok(launch) => launch,
            Err(error) => {
                self.inner.open_error.replace(Some(error));
                return false;
            }
        };
        match self.widget().native_work_context().ok().flatten() {
            Some(context) => {
                context.spawn_local(async move {
                    let _ = launch.await;
                });
            }
            None => {
                self.inner.launch.replace(Some(launch));
            }
        }
        let _ = self.set_visited(true);
        true
    }

    /// Declare that the caller opens the current URI itself (an activate-link handler that
    /// returned true); a newer declaration retires this one.
    pub fn begin_open(&self) -> Result<LinkButtonOpenIntent, LinkButtonError> {
        self.widget().ensure_live()?;
        let request = self.inner.open_requests.get().wrapping_add(1);
        self.inner.open_requests.set(request);
        self.inner.open_pending.set(Some(request));
        Ok(LinkButtonOpenIntent {
            link: self.downgrade(),
            request,
            uri_generation: self.inner.uri_generation.get(),
            uri: self.get_uri(),
        })
    }

    /// Complete this link's pending intent once for the unchanged URI, retiring it before any
    /// callback; only success marks the link visited (returned).
    pub fn complete_open(
        &self,
        intent: &LinkButtonOpenIntent,
        success: bool,
    ) -> Result<bool, LinkButtonError> {
        let owner = intent
            .link
            .upgrade()
            .ok_or(LinkButtonError::ForeignIntent)?;
        if !Rc::ptr_eq(&owner.inner, &self.inner) {
            return Err(LinkButtonError::ForeignIntent);
        }
        self.widget().ensure_live()?;
        if self.inner.open_pending.get() != Some(intent.request) {
            return Err(LinkButtonError::RetiredIntent);
        }
        self.inner.open_pending.set(None);
        if self.inner.uri_generation.get() != intent.uri_generation {
            return Err(LinkButtonError::UriChanged);
        }
        if !success {
            return Ok(false);
        }
        self.set_visited(true)?;
        Ok(true)
    }

    /// Latest refused default launch.
    pub fn take_open_error(&self) -> Option<UriLaunchError> {
        self.inner.open_error.borrow_mut().take()
    }
}
