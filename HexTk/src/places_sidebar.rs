//! Module: hex_toolkit.places_sidebar
//! Purpose: Own selectable places, application shortcuts and sidebar action routing.
//! Created: 2026-10-27
//! Architecture: A catalog supplies local/remote locations and bookmarks; DesktopPlaces
//! discovers GTK's defaults (home, XDG user dirs, gtk-3.0 bookmarks, user-visible mounts and
//! unmounted fstab or UDisks2 volumes) and DesktopPlacesMonitor polls their sources. Icon and
//! label Button rows consume visibility and open policy; application handlers own navigation
//! and volume mounting. Drag queries and drop/mount notifications run ordinary then after
//! handlers; automatic native drag negotiation stays external.

use crate::box_layout::BoxOrientation;
use crate::desktop_bus::{BusValue, DesktopBusConnection};
use crate::signal::{HandlerId, Signal};
use crate::widget::{Button, WidgetError, WidgetState};
use crate::widget_box::{WidgetBox, WidgetBoxError};
use crate::widget_object::{OwnedWidget, WidgetObject};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Waker};

const NEW_BOOKMARK_TITLE: &str = "New bookmark";
const NEW_BOOKMARK_ICON: &str = "bookmark-new-symbolic";
const RECENT_URI: &str = "recent:///";
const TRASH_URI: &str = "trash:///";
const TRASH_TITLE: &str = "Trash";
const TRASH_ICON: &str = "user-trash-symbolic";
const FILESYSTEM_ROOT: &str = "/";
const COMPUTER_TITLE: &str = "Computer";
const STARRED_TITLE: &str = "Starred";
const STARRED_ICON: &str = "starred-symbolic";
const ENTER_LOCATION_TITLE: &str = "Enter Location";
const CONNECT_TO_SERVER_TITLE: &str = "Connect to Server";
const NETWORK_SERVER_ICON: &str = "network-server-symbolic";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlaceLocation(String);

impl PlaceLocation {
    pub fn from_uri(uri: &str) -> Result<Self, PlacesError> {
        let scheme = uri
            .split_once(':')
            .map(|(scheme, _)| scheme)
            .ok_or(PlacesError::InvalidLocation)?;
        if uri.chars().any(char::is_control)
            || scheme.is_empty()
            || !scheme.as_bytes()[0].is_ascii_alphabetic()
            || !scheme
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'-' | b'.'))
        {
            return Err(PlacesError::InvalidLocation);
        }
        if scheme.eq_ignore_ascii_case("file") {
            crate::file_chooser::FileLocation::from_uri(uri)
                .map_err(|_| PlacesError::InvalidLocation)?;
        }
        Ok(Self(uri.to_owned()))
    }

    pub fn uri(&self) -> &str {
        &self.0
    }

    pub fn is_local(&self) -> bool {
        self.0
            .get(..5)
            .is_some_and(|value| value.eq_ignore_ascii_case("file:"))
    }
}

/// Kinds are listed in GTK update_places section order; rows sort stably by it.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum PlaceKind {
    Recent,
    Starred,
    Home,
    Desktop,
    UserDirectory,
    EnterLocation,
    Trash,
    Shortcut,
    Volume,
    Root,
    NewBookmark,
    Bookmark,
    ConnectToServer,
    OtherLocations,
}

/// A Volume place without a location is an unmounted volume; activating it asks to mount.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Place {
    pub title: String,
    pub location: Option<PlaceLocation>,
    pub kind: PlaceKind,
    pub icon_name: Option<String>,
    pub volume: Option<DesktopVolume>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PlacesCatalog {
    pub places: Vec<Place>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PlacesOpenFlags(u8);

impl PlacesOpenFlags {
    pub const NORMAL: Self = Self(1);
    pub const NEW_TAB: Self = Self(2);
    pub const NEW_WINDOW: Self = Self(4);

    pub const ALL_BITS: u8 = Self::NORMAL.0 | Self::NEW_TAB.0 | Self::NEW_WINDOW.0;

    pub fn from_bits(bits: u8) -> Result<Self, PlacesError> {
        if bits & !Self::ALL_BITS != 0 {
            return Err(PlacesError::InvalidFlags);
        }
        Ok(Self(bits))
    }

    pub const fn bits(self) -> u8 {
        self.0
    }

    fn choose(self, requested: Self) -> Self {
        if requested == Self::NEW_TAB && self.0 & Self::NEW_TAB.0 != 0 {
            Self::NEW_TAB
        } else if requested == Self::NEW_WINDOW && self.0 & Self::NEW_WINDOW.0 != 0 {
            Self::NEW_WINDOW
        } else {
            Self::NORMAL
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlacesBoolean {
    LocalOnly,
    PopulateAll,
    ShowConnectToServer,
    ShowDesktop,
    ShowEnterLocation,
    ShowOtherLocations,
    ShowRecent,
    ShowStarredLocation,
    ShowTrash,
}

impl PlacesBoolean {
    fn index(self) -> usize {
        self as usize
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::LocalOnly => "local-only",
            Self::PopulateAll => "populate-all",
            Self::ShowConnectToServer => "show-connect-to-server",
            Self::ShowDesktop => "show-desktop",
            Self::ShowEnterLocation => "show-enter-location",
            Self::ShowOtherLocations => "show-other-locations",
            Self::ShowRecent => "show-recent",
            Self::ShowStarredLocation => "show-starred-location",
            Self::ShowTrash => "show-trash",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PlacesPropertyValue {
    Boolean(PlacesBoolean, bool),
    Location(Option<PlaceLocation>),
    OpenFlags(PlacesOpenFlags),
}

#[derive(Clone, Debug)]
pub struct PlacesNotification {
    pub value: PlacesPropertyValue,
}

#[derive(Clone)]
pub enum PlacesAction {
    OpenLocation {
        location: PlaceLocation,
        flags: PlacesOpenFlags,
    },
    ShowConnectToServer,
    ShowEnterLocation,
    ShowOtherLocations,
    ShowOtherLocationsWithFlags(PlacesOpenFlags),
    ShowStarredLocation,
    PopulatePopup {
        menu: crate::menu::Menu,
        location: Option<PlaceLocation>,
    },
    ShowErrorMessage {
        primary: String,
        secondary: String,
    },
    /// An unmounted volume row was activated; the handler mounts it and opens its root.
    MountVolume {
        volume: DesktopVolume,
        flags: PlacesOpenFlags,
    },
    /// A mounted volume row's eject button was clicked; the handler unmounts it.
    UnmountVolume {
        location: PlaceLocation,
    },
}

#[derive(Debug)]
pub enum PlacesError {
    Widget(WidgetError),
    Ownership(WidgetBoxError),
    /// A title or message contains NUL.
    InvalidText,
    InvalidLocation,
    InvalidFlags,
    UnknownPlace,
}

impl From<WidgetError> for PlacesError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<WidgetBoxError> for PlacesError {
    fn from(error: WidgetBoxError) -> Self {
        Self::Ownership(error)
    }
}

impl std::fmt::Display for PlacesError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "places sidebar: {self:?}")
    }
}

impl std::error::Error for PlacesError {}

#[derive(Clone)]
pub struct PlacesDragActionRequest {
    pub sidebar: PlacesSidebar,
    pub context: crate::gdk_drag::GdkDragContext,
    pub destination: PlaceLocation,
    pub source_files: Rc<[PlaceLocation]>,
}

#[derive(Clone)]
pub struct PlacesDragAsk {
    pub sidebar: PlacesSidebar,
    pub actions: i32,
}

#[derive(Clone)]
pub struct PlacesDragDrop {
    pub sidebar: PlacesSidebar,
    pub destination: PlaceLocation,
    pub source_files: Rc<[PlaceLocation]>,
    pub action: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlacesMountKind {
    Mount,
    Unmount,
}

#[derive(Clone)]
pub struct PlacesMountNotification {
    pub sidebar: PlacesSidebar,
    pub kind: PlacesMountKind,
    pub operation: crate::mount_operation::MountOperation,
}

#[derive(Clone)]
pub struct PlaceRow {
    pub place: Place,
    pub button: Button,
    pub selected: bool,
}

// One GTK signal: ordinary handlers, then connect_after handlers.
struct OrderedSignal<T, R = ()> {
    normal: Signal<T, R>,
    after: Signal<T, R>,
}

impl<T, R> OrderedSignal<T, R> {
    fn new() -> Self {
        Self {
            normal: Signal::new(),
            after: Signal::new(),
        }
    }

    fn connect(&self, after: bool, callback: impl Fn(&T) -> R + 'static) -> HandlerId {
        let signal = if after { &self.after } else { &self.normal };
        signal.connect(callback)
    }

    fn disconnect(&self, id: HandlerId) -> bool {
        self.normal.disconnect(id) || self.after.disconnect(id)
    }

    fn disconnect_all(&self) {
        self.normal.disconnect_all();
        self.after.disconnect_all();
    }

    // Membership is fixed when the emission starts; handlers connected during it wait.
    fn emit_each(&self, value: &T, mut each: impl FnMut(R)) {
        let ids = (self.normal.snapshot_ids(), self.after.snapshot_ids());
        let mut record = |_: HandlerId, returned: R| {
            each(returned);
            false
        };
        self.normal.emit_in(value, &ids.0, &mut record, || false);
        self.after.emit_in(value, &ids.1, &mut record, || false);
    }
}

struct PlacesState {
    catalog: PlacesCatalog,
    shortcuts: Vec<PlaceLocation>,
    location: Option<PlaceLocation>,
    flags: PlacesOpenFlags,
    booleans: [bool; 9],
    drop_targets: Option<DropTargets>,
    /// GTK shows the New bookmark row from set_drop_targets_visible until the next rebuild.
    new_bookmark_pending: bool,
}

/// Application-armed drop feedback: rows that may accept the drop stay sensitive.
#[derive(Clone)]
struct DropTargets {
    context: Option<crate::gdk_drag::GdkDragContext>,
}

struct PlacesInner {
    root: WidgetBox,
    scroller: crate::scrolled_window::ScrolledWindow,
    state: RefCell<PlacesState>,
    rows: RefCell<Vec<PlaceRow>>,
    notifications: Signal<PlacesNotification>,
    actions: Signal<PlacesAction>,
    error: RefCell<Option<PlacesError>>,
    drag_action: OrderedSignal<PlacesDragActionRequest, i32>,
    drag_ask: OrderedSignal<PlacesDragAsk, i32>,
    drag_drop: OrderedSignal<PlacesDragDrop>,
    mount: OrderedSignal<PlacesMountNotification>,
    unmount: OrderedSignal<PlacesMountNotification>,
}

#[derive(Clone)]
pub struct PlacesSidebar(Rc<PlacesInner>);

impl WidgetObject for PlacesSidebar {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.root.show_all_children()
    }
}

impl PlacesSidebar {
    pub fn new(catalog: PlacesCatalog) -> Result<Self, PlacesError> {
        use crate::scrolled_window::{
            ScrolledWindow, ScrolledWindowPolicies, ScrolledWindowPolicy,
        };
        validate_catalog(&catalog)?;
        let root = WidgetBox::new(BoxOrientation::Vertical, 0);
        let scroller = ScrolledWindow::new().map_err(|_| PlacesError::Widget(WidgetError::HierarchyUnavailable))?;
        scroller
            .set_policies(ScrolledWindowPolicies {
                horizontal: ScrolledWindowPolicy::Never,
                vertical: ScrolledWindowPolicy::Automatic,
            })
            .map_err(|_| PlacesError::Widget(WidgetError::HierarchyUnavailable))?;
        scroller
            .set_propagate_natural_width(true)
            .map_err(|_| PlacesError::Widget(WidgetError::HierarchyUnavailable))?;
        scroller
            .set_min_content_height(180)
            .map_err(|_| PlacesError::Widget(WidgetError::HierarchyUnavailable))?;
        scroller.widget().set_visible(true)?;
        root.pack_start(OwnedWidget::new(scroller.clone()), true, true, 0)?;
        let sidebar = Self(Rc::new(PlacesInner {
            root,
            scroller,
            state: RefCell::new(PlacesState {
                catalog,
                shortcuts: Vec::new(),
                location: None,
                flags: PlacesOpenFlags::NORMAL,
                booleans: [false, false, false, true, false, false, true, false, true],
                drop_targets: None,
                new_bookmark_pending: false,
            }),
            rows: RefCell::new(Vec::new()),
            notifications: Signal::new(),
            actions: Signal::new(),
            error: RefCell::new(None),
            drag_action: OrderedSignal::new(),
            drag_ask: OrderedSignal::new(),
            drag_drop: OrderedSignal::new(),
            mount: OrderedSignal::new(),
            unmount: OrderedSignal::new(),
        }));
        sidebar
            .widget()
            .set_constructed_type("GtkPlacesSidebar", "placessidebar");
        // gtk_places_sidebar_new returns a shown widget.
        sidebar.widget().set_visible(true)?;
        sidebar.refresh()?;
        let weak = Rc::downgrade(&sidebar.0);
        sidebar.widget().connect_changed(move |change| {
            // As GObject's dispose: destroy drops every handler, also those pending.
            if let (crate::widget::WidgetChange::Destroyed, Some(inner)) = (change, weak.upgrade())
            {
                inner.notifications.disconnect_all();
                inner.actions.disconnect_all();
                for signal in [&inner.mount, &inner.unmount] {
                    signal.disconnect_all();
                }
                inner.drag_action.disconnect_all();
                inner.drag_ask.disconnect_all();
                inner.drag_drop.disconnect_all();
            }
        })?;
        Ok(sidebar)
    }

    pub fn widget(&self) -> WidgetState {
        self.0.root.widget()
    }

    pub fn body(&self) -> WidgetBox {
        self.0.root.clone()
    }

    pub fn rows(&self) -> Vec<PlaceRow> {
        self.0.rows.borrow().clone()
    }

    /// Error from a row activation started by a button click.
    pub fn take_error(&self) -> Option<PlacesError> {
        self.0.error.borrow_mut().take()
    }

    fn live(&self) -> Result<(), PlacesError> {
        Ok(self.widget().ensure_live()?)
    }

    fn notify(&self, value: PlacesPropertyValue) {
        self.0.notifications.emit(&PlacesNotification { value });
    }

    pub fn set_catalog(&self, catalog: PlacesCatalog) -> Result<(), PlacesError> {
        validate_catalog(&catalog)?;
        self.live()?;
        self.0.state.borrow_mut().catalog = catalog;
        self.refresh()
    }

    pub fn get_boolean(&self, property: PlacesBoolean) -> bool {
        self.0.state.borrow().booleans[property.index()]
    }

    /// The boolean properties are not explicit-notify: an equal write still notifies.
    pub fn set_boolean(&self, property: PlacesBoolean, value: bool) -> Result<(), PlacesError> {
        self.live()?;
        if self.get_boolean(property) == value {
            self.notify(PlacesPropertyValue::Boolean(property, value));
            return Ok(());
        }
        self.0.state.borrow_mut().booleans[property.index()] = value;
        self.refresh()?;
        self.notify(PlacesPropertyValue::Boolean(property, value));
        Ok(())
    }

    /// The selected location while a visible row shows it.
    pub fn get_location(&self) -> Option<PlaceLocation> {
        let location = self.0.state.borrow().location.clone()?;
        let rows = self.0.rows.borrow();
        let shown = rows
            .iter()
            .any(|row| row.place.location.as_ref() == Some(&location));
        shown.then_some(location)
    }

    pub fn set_location(&self, location: Option<&PlaceLocation>) -> Result<(), PlacesError> {
        self.live()?;
        self.0.state.borrow_mut().location = location.cloned();
        self.refresh()?;
        self.notify(PlacesPropertyValue::Location(self.get_location()));
        Ok(())
    }

    pub fn get_open_flags(&self) -> PlacesOpenFlags {
        self.0.state.borrow().flags
    }

    pub fn set_open_flags(&self, flags: PlacesOpenFlags) -> Result<(), PlacesError> {
        self.live()?;
        if self.get_open_flags() == flags {
            return Ok(());
        }
        self.0.state.borrow_mut().flags = flags;
        self.notify(PlacesPropertyValue::OpenFlags(flags));
        Ok(())
    }

    pub fn get_nth_bookmark(&self, index: usize) -> Option<PlaceLocation> {
        let state = self.0.state.borrow();
        let bookmarks = state
            .catalog
            .places
            .iter()
            .filter(|place| place.kind == PlaceKind::Bookmark);
        bookmarks
            .filter_map(|place| place.location.clone())
            .nth(index)
    }

    pub fn list_shortcuts(&self) -> Vec<PlaceLocation> {
        self.0.state.borrow().shortcuts.clone()
    }

    /// GTK 3.24 appends without a duplicate check; removal drops the first match.
    pub fn add_shortcut(&self, location: &PlaceLocation) -> Result<(), PlacesError> {
        self.live()?;
        self.0.state.borrow_mut().shortcuts.push(location.clone());
        self.refresh()
    }

    pub fn remove_shortcut(&self, location: &PlaceLocation) -> Result<(), PlacesError> {
        self.live()?;
        let shortcuts = &self.0.state;
        let position = shortcuts
            .borrow()
            .shortcuts
            .iter()
            .position(|value| value == location);
        if let Some(position) = position {
            shortcuts.borrow_mut().shortcuts.remove(position);
            self.refresh()?;
        }
        Ok(())
    }

    /// Arms or clears the permanent drop state: showing reveals the New bookmark row and keeps
    /// only possible drop targets sensitive, asking drag-action-requested when a context exists.
    pub fn set_drop_targets_visible(
        &self,
        visible: bool,
        context: Option<&crate::gdk_drag::GdkDragContext>,
    ) -> Result<(), PlacesError> {
        self.live()?;
        let targets = visible.then(|| DropTargets {
            context: context.cloned(),
        });
        let unchanged = !visible && self.0.state.borrow().drop_targets.is_none();
        {
            let mut state = self.0.state.borrow_mut();
            state.drop_targets = targets;
            state.new_bookmark_pending = visible;
        }
        if unchanged {
            return Ok(());
        }
        self.refresh()?;
        self.update_drop_sensitivity()
    }

    // GTK check_valid_drop_target: Connect to Server and Recent never accept drops; with a drag
    // context a located row needs a nonzero requested action, otherwise every row may accept.
    fn update_drop_sensitivity(&self) -> Result<(), PlacesError> {
        let targets = self.0.state.borrow().drop_targets.clone();
        for row in self.rows() {
            let sensitive = match &targets {
                None => true,
                Some(_) if row.place.kind == PlaceKind::NewBookmark => true,
                Some(_)
                    if row.place.kind == PlaceKind::ConnectToServer
                        || row.place.location.as_ref().map(PlaceLocation::uri)
                            == Some(RECENT_URI) =>
                {
                    false
                }
                Some(DropTargets {
                    context: Some(context),
                }) => match &row.place.location {
                    Some(location) => self.request_drag_action(context, location, &[])? > 0,
                    None => false,
                },
                Some(DropTargets { context: None }) => true,
            };
            row.button.widget().set_sensitive(sensitive)?;
        }
        Ok(())
    }

    pub fn activate(&self, index: usize, requested: PlacesOpenFlags) -> Result<(), PlacesError> {
        self.live()?;
        let row = self.0.rows.borrow().get(index).cloned();
        let row = row.ok_or(PlacesError::UnknownPlace)?;
        row.button.widget().ensure_interactive()?;
        let flags = self.get_open_flags().choose(requested);
        let action = match row.place.kind {
            PlaceKind::ConnectToServer => PlacesAction::ShowConnectToServer,
            PlaceKind::EnterLocation => PlacesAction::ShowEnterLocation,
            // GTK hands show-other-locations-with-flags the requested flags unchosen.
            PlaceKind::OtherLocations => {
                self.0.actions.emit(&PlacesAction::ShowOtherLocations);
                PlacesAction::ShowOtherLocationsWithFlags(requested)
            }
            PlaceKind::Starred => PlacesAction::ShowStarredLocation,
            PlaceKind::NewBookmark => return Ok(()),
            PlaceKind::Volume if row.place.location.is_none() => {
                let volume = row.place.volume.ok_or(PlacesError::UnknownPlace)?;
                if let Some(operation) = self.new_mount_operation() {
                    self.notify_mount_operation(PlacesMountKind::Mount, &operation)?;
                }
                PlacesAction::MountVolume { volume, flags }
            }
            _ => PlacesAction::OpenLocation {
                location: row.place.location.ok_or(PlacesError::UnknownPlace)?,
                flags,
            },
        };
        self.0.actions.emit(&action);
        Ok(())
    }

    /// The eject button of a mounted volume row (GTK's eject_or_unmount_bookmark): "unmount"
    /// gets a new mount operation, then the action handler unmounts the volume.
    pub fn eject(&self, index: usize) -> Result<(), PlacesError> {
        self.live()?;
        let row = self.0.rows.borrow().get(index).cloned();
        let row = row.ok_or(PlacesError::UnknownPlace)?;
        row.button.widget().ensure_interactive()?;
        let location = match (row.place.kind, row.place.location) {
            (PlaceKind::Volume, Some(location)) => location,
            _ => return Err(PlacesError::UnknownPlace),
        };
        if let Some(operation) = self.new_mount_operation() {
            self.notify_mount_operation(PlacesMountKind::Unmount, &operation)?;
        }
        self.0
            .actions
            .emit(&PlacesAction::UnmountVolume { location });
        Ok(())
    }

    // GTK's get_mount_operation: a GtkMountOperation over the toplevel window, on its screen.
    fn new_mount_operation(&self) -> Option<crate::mount_operation::MountOperation> {
        let window = self.widget().containing_window().ok().flatten()?;
        let screen = window.get_screen()?;
        crate::mount_operation::MountOperation::new(Some(&window), &screen).ok()
    }

    pub fn populate_popup(
        &self,
        index: usize,
        menu: &crate::menu::Menu,
    ) -> Result<(), PlacesError> {
        self.live()?;
        let place = self.0.rows.borrow().get(index).map(|row| row.place.clone());
        let place = place.ok_or(PlacesError::UnknownPlace)?;
        if place.location.is_some() || self.get_boolean(PlacesBoolean::PopulateAll) {
            self.0.actions.emit(&PlacesAction::PopulatePopup {
                menu: menu.clone(),
                location: place.location,
            });
        }
        Ok(())
    }

    pub fn show_error_message(&self, primary: &str, secondary: &str) -> Result<(), PlacesError> {
        self.live()?;
        if primary.contains('\0') || secondary.contains('\0') {
            return Err(PlacesError::InvalidText);
        }
        self.0.actions.emit(&PlacesAction::ShowErrorMessage {
            primary: primary.to_owned(),
            secondary: secondary.to_owned(),
        });
        Ok(())
    }

    pub fn connect_action(&self, callback: impl Fn(&PlacesAction) + 'static) -> HandlerId {
        self.0.actions.connect(callback)
    }

    pub fn connect_property_notify(
        &self,
        callback: impl Fn(&PlacesNotification) + 'static,
    ) -> HandlerId {
        self.0.notifications.connect(callback)
    }

    pub fn disconnect(&self, id: HandlerId) -> bool {
        self.0.actions.disconnect(id)
            || self.0.notifications.disconnect(id)
            || self.0.drag_action.disconnect(id)
            || self.0.drag_ask.disconnect(id)
            || self.0.drag_drop.disconnect(id)
            || self.0.mount.disconnect(id)
            || self.0.unmount.disconnect(id)
    }

    // Rebuilds the row buttons into a new body; a click activates the row that still owns its
    // button and records failures for take_error.
    fn refresh(&self) -> Result<(), PlacesError> {
        let (places, selected) = {
            let state = self.0.state.borrow();
            let mut places = state.catalog.places.clone();
            places.extend(state.shortcuts.iter().map(|location| Place {
                title: shortcut_title(location),
                location: Some(location.clone()),
                kind: PlaceKind::Shortcut,
                icon_name: Some(BOOKMARK_ICON.to_owned()),
                volume: None,
            }));
            places.retain(|place| visible_place(place, &state));
            if state.drop_targets.is_some() && state.new_bookmark_pending {
                places.push(Place {
                    title: NEW_BOOKMARK_TITLE.to_owned(),
                    location: None,
                    kind: PlaceKind::NewBookmark,
                    icon_name: Some(NEW_BOOKMARK_ICON.to_owned()),
                    volume: None,
                });
            }
            places.sort_by_key(|place| place.kind);
            (places, state.location.clone())
        };
        self.0.state.borrow_mut().new_bookmark_pending = false;
        let body = WidgetBox::new(BoxOrientation::Vertical, 0);
        body.widget().show()?;
        let mut rows = Vec::new();
        for place in places {
            let button = Button::new(place.title.clone());
            // Rows read as a list: icon and name start at the row's leading edge.
            button
                .set_xalign(0.)
                .map_err(|_| PlacesError::InvalidText)?;
            if let Some(icon_name) = &place.icon_name {
                let image = crate::image::Image::new();
                image
                    .set_from_icon_name(Some(icon_name), crate::icon_set::IconSize::MENU)
                    .map_err(|_| PlacesError::InvalidText)?;
                button.set_image(Some(&image))?;
                button.set_always_show_image(true)?;
            }
            button.widget().show()?;
            let selected = place.location.is_some() && place.location == selected;
            if selected {
                button
                    .widget()
                    .set_state_flags(crate::widget::WidgetStateFlags::SELECTED, false)?;
            }
            let weak = Rc::downgrade(&self.0);
            let source = button.widget().downgrade();
            button.connect_clicked(move |_| {
                let (Some(inner), Some(source)) = (weak.upgrade(), source.upgrade()) else {
                    return;
                };
                let sidebar = PlacesSidebar(inner);
                let index = sidebar
                    .0
                    .rows
                    .borrow()
                    .iter()
                    .position(|row| row.button.widget().shares_state_with(&source));
                if let Some(index) = index {
                    if let Err(error) = sidebar.activate(index, PlacesOpenFlags::NORMAL) {
                        sidebar.0.error.replace(Some(error));
                    }
                }
            })?;
            body.pack_start(OwnedWidget::new(button.clone()), false, true, 0)?;
            rows.push(PlaceRow {
                selected,
                place,
                button,
            });
        }
        // GTK's PlacesSidebar is a ScrolledWindow so long bookmark/mount lists scroll instead of
        // expanding the parent dialog's minimum height past the viewport.
        self.0
            .scroller
            .set_child(Some(OwnedWidget::new(body)))
            .map_err(|_| PlacesError::Widget(WidgetError::HierarchyUnavailable))?;
        self.0.rows.replace(rows);
        Ok(())
    }
}

impl PlacesSidebar {
    /// GTK keeps the last returned action, including zero; with no handler the action is zero.
    pub fn request_drag_action(
        &self,
        context: &crate::gdk_drag::GdkDragContext,
        destination: &PlaceLocation,
        source_files: &[PlaceLocation],
    ) -> Result<i32, PlacesError> {
        self.live()?;
        let event = PlacesDragActionRequest {
            sidebar: self.clone(),
            context: context.clone(),
            destination: destination.clone(),
            source_files: Rc::from(source_files),
        };
        let mut action = 0;
        self.0.drag_action.emit_each(&event, |value| action = value);
        Ok(action)
    }

    pub fn ask_drag_action(&self, actions: i32) -> Result<i32, PlacesError> {
        self.live()?;
        let event = PlacesDragAsk {
            sidebar: self.clone(),
            actions,
        };
        let mut action = 0;
        self.0.drag_ask.emit_each(&event, |value| action = value);
        Ok(action)
    }

    pub fn perform_drag_drop(
        &self,
        destination: &PlaceLocation,
        source_files: &[PlaceLocation],
        action: i32,
    ) -> Result<(), PlacesError> {
        self.live()?;
        let event = PlacesDragDrop {
            sidebar: self.clone(),
            destination: destination.clone(),
            source_files: Rc::from(source_files),
            action,
        };
        self.0.drag_drop.emit_each(&event, drop);
        Ok(())
    }

    pub fn notify_mount(
        &self,
        operation: &crate::mount_operation::MountOperation,
    ) -> Result<(), PlacesError> {
        self.notify_mount_operation(PlacesMountKind::Mount, operation)
    }

    pub fn notify_unmount(
        &self,
        operation: &crate::mount_operation::MountOperation,
    ) -> Result<(), PlacesError> {
        self.notify_mount_operation(PlacesMountKind::Unmount, operation)
    }

    fn mount_signal(&self, kind: PlacesMountKind) -> &OrderedSignal<PlacesMountNotification> {
        match kind {
            PlacesMountKind::Mount => &self.0.mount,
            PlacesMountKind::Unmount => &self.0.unmount,
        }
    }

    fn notify_mount_operation(
        &self,
        kind: PlacesMountKind,
        operation: &crate::mount_operation::MountOperation,
    ) -> Result<(), PlacesError> {
        self.live()?;
        let event = PlacesMountNotification {
            sidebar: self.clone(),
            kind,
            operation: operation.clone(),
        };
        self.mount_signal(kind).emit_each(&event, drop);
        Ok(())
    }

    pub fn connect_mount(
        &self,
        after: bool,
        callback: impl Fn(&PlacesMountNotification) + 'static,
    ) -> HandlerId {
        self.0.mount.connect(after, callback)
    }

    pub fn connect_unmount(
        &self,
        after: bool,
        callback: impl Fn(&PlacesMountNotification) + 'static,
    ) -> HandlerId {
        self.0.unmount.connect(after, callback)
    }

    pub fn connect_drag_action_requested(
        &self,
        after: bool,
        callback: impl Fn(&PlacesDragActionRequest) -> i32 + 'static,
    ) -> HandlerId {
        self.0.drag_action.connect(after, callback)
    }

    pub fn connect_drag_action_ask(
        &self,
        after: bool,
        callback: impl Fn(&PlacesDragAsk) -> i32 + 'static,
    ) -> HandlerId {
        self.0.drag_ask.connect(after, callback)
    }

    pub fn connect_drag_perform_drop(
        &self,
        after: bool,
        callback: impl Fn(&PlacesDragDrop) + 'static,
    ) -> HandlerId {
        self.0.drag_drop.connect(after, callback)
    }
}

fn validate_catalog(catalog: &PlacesCatalog) -> Result<(), PlacesError> {
    for place in &catalog.places {
        if place.title.contains('\0') {
            return Err(PlacesError::InvalidText);
        }
        if !matches!(
            place.kind,
            PlaceKind::OtherLocations
                | PlaceKind::EnterLocation
                | PlaceKind::ConnectToServer
                | PlaceKind::NewBookmark
                | PlaceKind::Starred
        ) && place.location.is_none()
            && !(place.kind == PlaceKind::Volume && place.volume.is_some())
        {
            return Err(PlacesError::InvalidLocation);
        }
    }
    Ok(())
}

// Local-only also hides the network section; the root row yields to Other Locations.
// GTK labels shortcut rows with the file's display name; other schemes keep their URI.
fn shortcut_title(location: &PlaceLocation) -> String {
    let Ok(file) = crate::file_chooser::FileLocation::from_uri(location.uri()) else {
        return location.uri().to_owned();
    };
    file.path().file_name().map_or_else(
        || file.path().to_string_lossy().into_owned(),
        |name| name.to_string_lossy().into_owned(),
    )
}

fn visible_place(place: &Place, state: &PlacesState) -> bool {
    let local_only = state.booleans[PlacesBoolean::LocalOnly.index()];
    let remote = place.kind != PlaceKind::Recent
        && place
            .location
            .as_ref()
            .is_some_and(|location| !location.is_local());
    if local_only && (remote || place.kind == PlaceKind::ConnectToServer) {
        return false;
    }
    if place.kind == PlaceKind::Root && state.booleans[PlacesBoolean::ShowOtherLocations.index()] {
        return false;
    }
    let property = match place.kind {
        PlaceKind::Desktop => Some(PlacesBoolean::ShowDesktop),
        PlaceKind::Recent => Some(PlacesBoolean::ShowRecent),
        PlaceKind::Starred => Some(PlacesBoolean::ShowStarredLocation),
        PlaceKind::Trash => Some(PlacesBoolean::ShowTrash),
        PlaceKind::OtherLocations => Some(PlacesBoolean::ShowOtherLocations),
        PlaceKind::EnterLocation => Some(PlacesBoolean::ShowEnterLocation),
        PlaceKind::ConnectToServer => Some(PlacesBoolean::ShowConnectToServer),
        _ => None,
    };
    property.is_none_or(|property| state.booleans[property.index()])
}

const USER_DIRS_FILE: &str = "user-dirs.dirs";
const DEFAULT_CONFIG_DIRECTORY: &str = ".config";
const USER_DIR_KEY_PREFIX: &str = "XDG_";
const USER_DIR_KEY_SUFFIX: &str = "_DIR";
const USER_DIR_HOME_PREFIX: &str = "$HOME";
const DEFAULT_DESKTOP_NAME: &str = "Desktop";
const GTK_CONFIG_DIRECTORY: &str = "gtk-3.0";
const BOOKMARKS_FILE: &str = "bookmarks";
const LEGACY_BOOKMARKS_FILE: &str = ".gtk-bookmarks";
const MOUNTS_FILE: &str = "/proc/self/mounts";
const FSTAB_FILE: &str = "/etc/fstab";
// The kernel adds and removes block-device links here on hotplug.
const BLOCK_DEVICE_DIRECTORY: &str = "/dev/disk/by-uuid";
const MOUNT_PROGRAM: &str = "mount";
/// GIO's polling file monitor interval.
const PLACES_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
// fstab mount points GLib skips, options that make a volume user-mountable or a loop device,
// and the /vol device prefix it also accepts.
const IGNORED_MOUNT_POINTS: [&str; 3] = ["ignore", "swap", "none"];
const USER_MOUNT_OPTIONS: [&str; 2] = ["user", "users"];
const LOOP_MOUNT_OPTION: &str = "loop";
const VOLUME_DEVICE_PREFIX: &str = "/vol";
const UUID_SPEC_PREFIX: &str = "UUID=";
const LABEL_SPEC_PREFIX: &str = "LABEL=";
const UDISKS_NAME: &str = "org.freedesktop.UDisks2";
const UDISKS_PATH: &str = "/org/freedesktop/UDisks2";
const UDISKS_BLOCK: &str = "org.freedesktop.UDisks2.Block";
const UDISKS_FILESYSTEM: &str = "org.freedesktop.UDisks2.Filesystem";
const UDISKS_DRIVE: &str = "org.freedesktop.UDisks2.Drive";
const UDISKS_FILESYSTEM_USAGE: &str = "filesystem";
const UDISKS_NO_DRIVE: &str = "/";
const UDISKS_USB_BUS: &str = "usb";
const UDISKS_OPTICAL_MEDIA: &str = "optical";
const OBJECT_MANAGER: &str = "org.freedesktop.DBus.ObjectManager";
const BUS_NAME: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";
const SERVICE_STARTED: u32 = 1;
const SERVICE_ALREADY_RUNNING: u32 = 2;
const USB_MEDIA_ICON: &str = "drive-removable-media-usb";
const REMOVABLE_MEDIA_ICON: &str = "drive-removable-media";
const OPTICAL_DRIVE_ICON: &str = "drive-optical";
const HARDDISK_DRIVE_ICON: &str = "drive-harddisk";
const SYMBOLIC_SUFFIX: &str = "-symbolic";
const PASSWD_FILE: &str = "/etc/passwd";
const PROCESS_DIRECTORY: &str = "/proc/self";
const MEDIA_PREFIX: &str = "/media/";
const RUNTIME_MEDIA_PREFIX: &str = "/run/media/";
const ROOT_USER_ID: u32 = 0;
const PASSWD_UID_FIELD: usize = 2;
const MOUNT_ESCAPE_DIGITS: usize = 3;
const OCTAL_RADIX: u32 = 8;
const ROOT_MOUNT_NAME: &str = "Filesystem root";
const HOME_ICON: &str = "user-home-symbolic";
const DESKTOP_ICON: &str = "user-desktop-symbolic";
const RECENT_ICON: &str = "document-open-recent-symbolic";
const OTHER_LOCATIONS_ICON: &str = "list-add-symbolic";
const BOOKMARK_ICON: &str = "folder-symbolic";
const REMOTE_BOOKMARK_ICON: &str = "folder-remote-symbolic";
const HARDDISK_ICON: &str = "drive-harddisk-symbolic";
const OPTICAL_ICON: &str = "media-optical-symbolic";
const FLOPPY_ICON: &str = "media-floppy-symbolic";
const NETWORK_MOUNT_ICON: &str = "folder-remote-symbolic";
const OPTICAL_NAMES: [&str; 4] = ["cdrom", "cdrw", "dvd", "cdwriter"];
const FLOPPY_NAMES: [&str; 3] = ["floppy", "zip", "jaz"];
const NETWORK_FILESYSTEMS: [&str; 6] = ["nfs", "nfs4", "smbfs", "cifs", "ncpfs", "sshfs"];
/// GLib g_unix_is_system_fs_type: filesystems never shown as user mounts.
const SYSTEM_FILESYSTEMS: [&str; 34] = [
    "auto",
    "autofs",
    "bpf",
    "binfmt_misc",
    "cgroup",
    "cgroup2",
    "configfs",
    "cpuset",
    "debugfs",
    "devfs",
    "devpts",
    "devtmpfs",
    "ecryptfs",
    "efivarfs",
    "fdescfs",
    "fusectl",
    "fuse.portal",
    "hugetlbfs",
    "kernfs",
    "linprocfs",
    "linsysfs",
    "mqueue",
    "nfsd",
    "proc",
    "procfs",
    "pstore",
    "ptyfs",
    "rootfs",
    "rpc_pipefs",
    "securityfs",
    "selinuxfs",
    "sysfs",
    "tmpfs",
    "usbfs",
];

/// GLib GUserDirectory, in its order.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum UserDirectory {
    Desktop,
    Documents,
    Download,
    Music,
    Pictures,
    PublicShare,
    Templates,
    Videos,
}

impl UserDirectory {
    pub const ALL: [Self; 8] = [
        Self::Desktop,
        Self::Documents,
        Self::Download,
        Self::Music,
        Self::Pictures,
        Self::PublicShare,
        Self::Templates,
        Self::Videos,
    ];

    // The user-dirs.dirs key between XDG_ and _DIR.
    fn key(self) -> &'static str {
        match self {
            Self::Desktop => "DESKTOP",
            Self::Documents => "DOCUMENTS",
            Self::Download => "DOWNLOAD",
            Self::Music => "MUSIC",
            Self::Pictures => "PICTURES",
            Self::PublicShare => "PUBLICSHARE",
            Self::Templates => "TEMPLATES",
            Self::Videos => "VIDEOS",
        }
    }

    /// GTK special_directory_get_gicon.
    pub fn icon_name(self) -> &'static str {
        match self {
            Self::Desktop => DESKTOP_ICON,
            Self::Documents => "folder-documents-symbolic",
            Self::Download => "folder-download-symbolic",
            Self::Music => "folder-music-symbolic",
            Self::Pictures => "folder-pictures-symbolic",
            Self::PublicShare => "folder-publicshare-symbolic",
            Self::Templates => "folder-templates-symbolic",
            Self::Videos => "folder-videos-symbolic",
        }
    }

    /// GTK _gtk_bookmarks_manager_get_is_xdg_dir_builtin: the sidebar lists these itself.
    pub fn is_builtin(self) -> bool {
        !matches!(self, Self::Desktop | Self::Templates | Self::PublicShare)
    }
}

/// One GtkBookmarksManager line: a URI and its optional label.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DesktopBookmark {
    pub location: PlaceLocation,
    pub label: Option<String>,
}

/// A mounted filesystem that GLib's Unix volume monitor shows to the user.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DesktopMount {
    pub name: String,
    pub path: PathBuf,
    pub icon_name: &'static str,
}

/// How an unmounted volume mounts: GLib's Unix volume monitor runs mount on a user-mountable
/// fstab mount point; the UDisks2 monitor calls Filesystem.Mount on the block object path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DesktopVolumeMount {
    Fstab(PathBuf),
    UDisks2(String),
}

/// An unmounted volume a GIO volume monitor lists, with its g_volume_get_name and symbolic icon.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DesktopVolume {
    pub name: String,
    pub icon_name: String,
    pub mount: DesktopVolumeMount,
}

impl DesktopVolume {
    /// g_volume_mount: blocking (the mount program or a UDisks2 call that may wait for polkit
    /// authorization), so callers run it on a worker. Returns the mounted root folder.
    pub fn mount(&self) -> std::io::Result<PathBuf> {
        match &self.mount {
            DesktopVolumeMount::Fstab(mount_point) => {
                let status = std::process::Command::new(MOUNT_PROGRAM)
                    .arg(mount_point)
                    .stdin(std::process::Stdio::null())
                    .status()?;
                if !status.success() {
                    return Err(std::io::Error::other(format!("{MOUNT_PROGRAM}: {status}")));
                }
                Ok(mount_point.clone())
            }
            DesktopVolumeMount::UDisks2(object) => {
                let bus_error = |error: crate::desktop_bus::DesktopBusError| {
                    std::io::Error::other(error.to_string())
                };
                let mut bus = DesktopBusConnection::connect_system().map_err(bus_error)?;
                let options = BusValue::Array {
                    element_signature: "{sv}".to_owned(),
                    values: Vec::new(),
                };
                let reply = bus
                    .call_timeout(
                        UDISKS_NAME,
                        object,
                        UDISKS_FILESYSTEM,
                        "Mount",
                        vec![options],
                        crate::desktop_bus::MAX_DESKTOP_BUS_TIMEOUT,
                    )
                    .map_err(bus_error)?;
                match reply.body.as_slice() {
                    [BusValue::String(path)]
                        if reply.kind == crate::desktop_bus::BusMessageKind::MethodReturn =>
                    {
                        Ok(PathBuf::from(path))
                    }
                    _ => Err(std::io::Error::other(
                        reply
                            .error_name
                            .unwrap_or_else(|| "UDisks2 Mount".to_owned()),
                    )),
                }
            }
        }
    }
}

/// GTK's places (home, user dirs, bookmarks, mounts, unmounted volumes), read synchronously as
/// GLib does; discovered marks places a DesktopPlacesMonitor may re-discover on change.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DesktopPlaces {
    pub home: Option<PathBuf>,
    pub user_directories: Vec<(UserDirectory, PathBuf)>,
    pub bookmarks: Vec<DesktopBookmark>,
    pub mounts: Vec<DesktopMount>,
    pub volumes: Vec<DesktopVolume>,
    pub bookmarks_file: Option<PathBuf>,
    pub discovered: bool,
}

impl DesktopPlaces {
    /// Discovery from HOME, XDG_CONFIG_HOME, the bookmarks file and the process mount table.
    pub fn discover() -> Self {
        let home = std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .map(PathBuf::from);
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|config| !config.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                home.as_ref()
                    .map(|home| home.join(DEFAULT_CONFIG_DIRECTORY))
            });
        let user_directories = match (&home, &config) {
            (Some(home), Some(config)) => read_user_directories(home, &config.join(USER_DIRS_FILE)),
            _ => Vec::new(),
        };
        let bookmarks_file =
            config.map(|config| config.join(GTK_CONFIG_DIRECTORY).join(BOOKMARKS_FILE));
        let mut places = Self {
            bookmarks: bookmarks_file
                .as_deref()
                .map(read_bookmarks)
                .unwrap_or_default(),
            bookmarks_file,
            ..Self::default()
        };
        // GtkBookmarksManager migrates a legacy HOME/.gtk-bookmarks file to the new location.
        if places.bookmarks.is_empty() {
            let legacy = home
                .as_ref()
                .map(|home| read_bookmarks(&home.join(LEGACY_BOOKMARKS_FILE)))
                .unwrap_or_default();
            if !legacy.is_empty() && places.save_bookmarks(legacy.clone()).is_err() {
                places.bookmarks = legacy;
            }
        }
        let table = std::fs::read_to_string(MOUNTS_FILE).unwrap_or_default();
        let fstab = std::fs::read_to_string(FSTAB_FILE).unwrap_or_default();
        places.mounts = user_mounts(&table, home.as_deref());
        places.volumes = unmounted_volumes(&table, &fstab);
        places.home = home;
        places.user_directories = user_directories;
        places.discovered = true;
        places
    }

    pub fn user_directory(&self, kind: UserDirectory) -> Option<&Path> {
        self.user_directories
            .iter()
            .find(|(candidate, _)| *candidate == kind)
            .map(|(_, path)| path.as_path())
    }

    /// The bookmark label GtkBookmarksManager stores for a location.
    pub fn bookmark_label(&self, location: &PlaceLocation) -> Option<&str> {
        self.bookmarks
            .iter()
            .find(|bookmark| bookmark.location == *location)
            .and_then(|bookmark| bookmark.label.as_deref())
    }

    /// GtkBookmarksManager save_bookmarks: one "URI label" line per bookmark, replacing the
    /// file atomically; the stored list is updated only after the write succeeds.
    pub fn save_bookmarks(&mut self, bookmarks: Vec<DesktopBookmark>) -> std::io::Result<()> {
        let path = self
            .bookmarks_file
            .clone()
            .ok_or(std::io::ErrorKind::NotFound)?;
        let mut text = String::new();
        for bookmark in &bookmarks {
            text.push_str(bookmark.location.uri());
            if let Some(label) = &bookmark.label {
                text.push(' ');
                text.push_str(label);
            }
            text.push('\n');
        }
        let directory = path.parent().ok_or(std::io::ErrorKind::NotFound)?;
        std::fs::create_dir_all(directory)?;
        let temporary = directory.join(format!(".{BOOKMARKS_FILE}.{}", std::process::id()));
        std::fs::write(&temporary, text)?;
        std::fs::rename(&temporary, &path)?;
        self.bookmarks = bookmarks;
        Ok(())
    }

    /// GTK update_places for local sections: Recent, Home, Desktop (when not home), the
    /// builtin XDG folders, mounts, bookmarks other than builtin folders, Other Locations.
    pub fn catalog(&self) -> PlacesCatalog {
        let mut places = Vec::new();
        if let Ok(recent) = PlaceLocation::from_uri(RECENT_URI) {
            places.push(Place {
                title: "Recent".to_owned(),
                location: Some(recent),
                kind: PlaceKind::Recent,
                icon_name: Some(RECENT_ICON.to_owned()),
                volume: None,
            });
        }
        let mut push = |title: String, path: &Path, kind, icon: &str| {
            if let Some(location) = path_location(path) {
                places.push(Place {
                    title,
                    location: Some(location),
                    kind,
                    icon_name: Some(icon.to_owned()),
                    volume: None,
                });
            }
        };
        let home = self.home.as_deref();
        if let Some(home) = home {
            push("Home".to_owned(), home, PlaceKind::Home, HOME_ICON);
        }
        if let Some(desktop) = self
            .user_directory(UserDirectory::Desktop)
            .filter(|desktop| Some(*desktop) != home)
        {
            let title = DEFAULT_DESKTOP_NAME.to_owned();
            push(title, desktop, PlaceKind::Desktop, DESKTOP_ICON);
        }
        let mut shown: Vec<&Path> = Vec::new();
        for (kind, path) in &self.user_directories {
            if !kind.is_builtin() || Some(path.as_path()) == home || shown.contains(&path.as_path())
            {
                continue;
            }
            shown.push(path);
            let title = path_location(path)
                .and_then(|location| self.bookmark_label(&location).map(str::to_owned))
                .unwrap_or_else(|| display_basename(path));
            push(title, path, PlaceKind::UserDirectory, kind.icon_name());
        }
        for mount in &self.mounts {
            push(
                mount.name.clone(),
                &mount.path,
                PlaceKind::Volume,
                mount.icon_name,
            );
        }
        // GTK's places section ends with Trash (hidden by show-trash or local-only), before
        // the mounts just pushed.
        let mounts = self
            .mounts
            .iter()
            .filter(|mount| path_location(&mount.path).is_some())
            .count();
        if let Ok(trash) = PlaceLocation::from_uri(TRASH_URI) {
            let place = Place {
                title: TRASH_TITLE.to_owned(),
                location: Some(trash),
                kind: PlaceKind::Trash,
                icon_name: Some(TRASH_ICON.to_owned()),
                volume: None,
            };
            places.insert(places.len() - mounts, place);
        }
        // GTK update_places shows unmounted volumes so the user can mount them.
        for volume in &self.volumes {
            places.push(Place {
                title: volume.name.clone(),
                location: None,
                kind: PlaceKind::Volume,
                icon_name: Some(volume.icon_name.clone()),
                volume: Some(volume.clone()),
            });
        }
        // The devices section ends with the filesystem root while Other Locations is hidden.
        if let Some(root) = path_location(Path::new(FILESYSTEM_ROOT)) {
            places.push(Place {
                title: COMPUTER_TITLE.to_owned(),
                location: Some(root),
                kind: PlaceKind::Root,
                icon_name: Some(HARDDISK_ICON.to_owned()),
                volume: None,
            });
        }
        for bookmark in &self.bookmarks {
            let file = crate::file_chooser::FileLocation::from_uri(bookmark.location.uri()).ok();
            let builtin = file.as_ref().is_some_and(|file| {
                self.user_directories
                    .iter()
                    .any(|(kind, path)| kind.is_builtin() && path == file.path())
            });
            if builtin || file.as_ref().is_some_and(|file| !file.path().exists()) {
                continue;
            }
            let title = bookmark.label.clone().unwrap_or_else(|| match &file {
                Some(file) => display_basename(file.path()),
                None => bookmark.location.uri().to_owned(),
            });
            let icon = if file.is_some() {
                BOOKMARK_ICON
            } else {
                REMOTE_BOOKMARK_ICON
            };
            places.push(Place {
                title,
                location: Some(bookmark.location.clone()),
                kind: PlaceKind::Bookmark,
                icon_name: Some(icon.to_owned()),
                volume: None,
            });
        }
        // Rows GTK adds only while their show-* property is set (visible_place hides them).
        for (title, kind, icon) in [
            (STARRED_TITLE, PlaceKind::Starred, STARRED_ICON),
            (
                ENTER_LOCATION_TITLE,
                PlaceKind::EnterLocation,
                NETWORK_SERVER_ICON,
            ),
            (
                CONNECT_TO_SERVER_TITLE,
                PlaceKind::ConnectToServer,
                NETWORK_SERVER_ICON,
            ),
        ] {
            places.push(Place {
                title: title.to_owned(),
                location: None,
                kind,
                icon_name: Some(icon.to_owned()),
                volume: None,
            });
        }
        places.push(Place {
            title: "Other Locations".to_owned(),
            location: None,
            kind: PlaceKind::OtherLocations,
            icon_name: Some(OTHER_LOCATIONS_ICON.to_owned()),
            volume: None,
        });
        PlacesCatalog { places }
    }
}

fn path_location(path: &Path) -> Option<PlaceLocation> {
    let file = crate::file_chooser::FileLocation::from_path(path).ok()?;
    PlaceLocation::from_uri(file.uri()).ok()
}

/// g_filename_display_basename: the last component, or the whole path for the root.
fn display_basename(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.to_string_lossy().into_owned(),
        |name| name.to_string_lossy().into_owned(),
    )
}

// GLib load_user_special_dirs: XDG_<NAME>_DIR="$HOME/..." or an absolute quoted path, trailing
// slash removed; a missing Desktop entry falls back to HOME/Desktop.
fn read_user_directories(home: &Path, file: &Path) -> Vec<(UserDirectory, PathBuf)> {
    let mut found: Vec<(UserDirectory, PathBuf)> = Vec::new();
    let text = std::fs::read_to_string(file).unwrap_or_default();
    for line in text.lines() {
        let Some(rest) = line.trim_start().strip_prefix(USER_DIR_KEY_PREFIX) else {
            continue;
        };
        let Some(kind) = UserDirectory::ALL.into_iter().find(|kind| {
            rest.strip_prefix(kind.key())
                .is_some_and(|rest| rest.starts_with(USER_DIR_KEY_SUFFIX))
        }) else {
            continue;
        };
        let rest = &rest[kind.key().len() + USER_DIR_KEY_SUFFIX.len()..];
        let Some(rest) = rest.trim_start().strip_prefix('=') else {
            continue;
        };
        let Some(rest) = rest.trim_start().strip_prefix('"') else {
            continue;
        };
        let (relative, rest) = match rest.strip_prefix(USER_DIR_HOME_PREFIX) {
            Some(rest) => (true, rest),
            None if rest.starts_with('/') => (false, rest),
            None => continue,
        };
        let Some(end) = rest.rfind('"') else {
            continue;
        };
        let value = &rest[..end];
        let value = value.strip_suffix('/').unwrap_or(value);
        let path = if relative {
            home.join(value.trim_start_matches('/'))
        } else {
            PathBuf::from(value)
        };
        found.retain(|(existing, _)| *existing != kind);
        found.push((kind, path));
    }
    if !found
        .iter()
        .any(|(kind, _)| *kind == UserDirectory::Desktop)
    {
        found.push((UserDirectory::Desktop, home.join(DEFAULT_DESKTOP_NAME)));
    }
    found.sort_by_key(|(kind, _)| *kind);
    found
}

// GtkBookmarksManager read_bookmarks: valid UTF-8 lines "URI[ label]"; invalid URIs are skipped.
fn read_bookmarks(file: &Path) -> Vec<DesktopBookmark> {
    let Ok(text) = std::fs::read_to_string(file) else {
        return Vec::new();
    };
    text.lines()
        .filter(|line| !line.is_empty())
        .filter_map(|line| {
            let (uri, label) = match line.split_once(' ') {
                Some((uri, label)) => (uri, Some(label.to_owned())),
                None => (line, None),
            };
            let location = PlaceLocation::from_uri(uri).ok()?;
            Some(DesktopBookmark { location, label })
        })
        .collect()
}

// Mount table fields escape space, tab, newline and backslash as three octal digits.
fn unescape_mount_field(field: &str) -> String {
    let mut bytes = Vec::with_capacity(field.len());
    let raw = field.as_bytes();
    let mut index = 0;
    while index < raw.len() {
        let digits = raw.get(index + 1..index + 1 + MOUNT_ESCAPE_DIGITS);
        let value = digits.and_then(|digits| {
            let text = std::str::from_utf8(digits).ok()?;
            u8::from_str_radix(text, OCTAL_RADIX).ok()
        });
        match (raw[index], value) {
            (b'\\', Some(value)) => {
                bytes.push(value);
                index += 1 + MOUNT_ESCAPE_DIGITS;
            }
            (byte, _) => {
                bytes.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

// The process user id (owner of /proc/self) and its passwd name, else USER.
fn current_user() -> (Option<u32>, Option<String>) {
    use std::os::unix::fs::MetadataExt;
    let uid = std::fs::metadata(PROCESS_DIRECTORY)
        .ok()
        .map(|metadata| metadata.uid());
    let name = uid
        .and_then(|uid| {
            let passwd = std::fs::read_to_string(PASSWD_FILE).ok()?;
            passwd.lines().find_map(|line| {
                let fields: Vec<&str> = line.split(':').collect();
                let owner = fields.get(PASSWD_UID_FIELD)?.parse::<u32>().ok()?;
                (owner == uid).then(|| fields[0].to_owned())
            })
        })
        .or_else(|| std::env::var("USER").ok());
    (uid, name)
}

// GLib g_unix_mount_guess_should_display/name/symbolic_icon: no system or dot mounts; /media,
// the user's /run/media or under HOME; /media parents and block mounts must be accessible.
fn user_mounts(table: &str, home: Option<&Path>) -> Vec<DesktopMount> {
    use std::os::unix::fs::FileTypeExt;
    let (uid, user) = current_user();
    let accessible = |path: &Path| std::fs::read_dir(path).is_ok();
    let mut mounts: Vec<DesktopMount> = Vec::new();
    for line in table.lines() {
        let mut fields = line.split_whitespace();
        let (Some(device), Some(path), Some(filesystem)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let device = unescape_mount_field(device);
        let mount_path = unescape_mount_field(path);
        if SYSTEM_FILESYSTEMS.contains(&filesystem)
            || mount_path.split('/').any(|part| part.starts_with('.'))
        {
            continue;
        }
        let runtime = match (uid, &user) {
            (Some(ROOT_USER_ID), _) => mount_path.starts_with(RUNTIME_MEDIA_PREFIX),
            (_, Some(user)) => mount_path
                .strip_prefix(RUNTIME_MEDIA_PREFIX)
                .and_then(|rest| rest.strip_prefix(user.as_str()))
                .is_some_and(|rest| rest.starts_with('/')),
            _ => false,
        };
        let path = PathBuf::from(&mount_path);
        let shown = if runtime || mount_path.starts_with(MEDIA_PREFIX) {
            let parent = path.parent().unwrap_or(Path::new("/"));
            let parent_ok =
                !parent.to_string_lossy().starts_with(MEDIA_PREFIX) || accessible(parent);
            let block = device.starts_with('/')
                && std::fs::metadata(&device)
                    .is_ok_and(|metadata| metadata.file_type().is_block_device());
            parent_ok && (!block || accessible(&path))
        } else {
            home.is_some_and(|home| path.starts_with(home) && path != home)
        };
        if !shown || mounts.iter().any(|mount| mount.path == path) {
            continue;
        }
        let name = guess_mount_name(&path);
        let icon_name = guess_mount_icon(filesystem, &name);
        mounts.push(DesktopMount {
            name,
            path,
            icon_name,
        });
    }
    mounts
}

// g_unix_mount_guess_symbolic_icon from the filesystem type and the guessed name.
fn guess_mount_icon(filesystem: &str, name: &str) -> &'static str {
    let lower = name.to_lowercase();
    if NETWORK_FILESYSTEMS.contains(&filesystem) {
        NETWORK_MOUNT_ICON
    } else if OPTICAL_NAMES.iter().any(|prefix| lower.starts_with(prefix)) {
        OPTICAL_ICON
    } else if FLOPPY_NAMES.iter().any(|prefix| lower.starts_with(prefix)) {
        FLOPPY_ICON
    } else {
        HARDDISK_ICON
    }
}

// g_unix_mount_point_guess_name: "Filesystem root" for /, else the mount point basename.
fn guess_mount_name(path: &Path) -> String {
    if path == Path::new("/") {
        ROOT_MOUNT_NAME.to_owned()
    } else {
        display_basename(path)
    }
}

// One fstab line: device spec, mount point, filesystem type and options.
struct FstabEntry {
    spec: String,
    mount_point: PathBuf,
    filesystem: String,
    options: Vec<String>,
}

fn read_fstab(fstab: &str) -> Vec<FstabEntry> {
    fstab
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let spec = unescape_mount_field(fields.next()?);
            let mount_point = unescape_mount_field(fields.next()?);
            let filesystem = fields.next()?.to_owned();
            let options = fields
                .next()
                .unwrap_or_default()
                .split(',')
                .map(str::to_owned)
                .collect();
            if IGNORED_MOUNT_POINTS.contains(&mount_point.as_str()) {
                return None;
            }
            Some(FstabEntry {
                spec,
                mount_point: PathBuf::from(mount_point),
                filesystem,
                options,
            })
        })
        .collect()
}

fn mounted_paths(table: &str) -> Vec<PathBuf> {
    table
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1))
        .map(|path| PathBuf::from(unescape_mount_field(path)))
        .collect()
}

/// GIO's volume monitors without mounts: user-mountable, non-loop fstab entries (GUnixVolume),
/// then unmounted UDisks2 filesystems that fstab does not list (the gvfs UDisks2 monitor).
fn unmounted_volumes(table: &str, fstab: &str) -> Vec<DesktopVolume> {
    let mounted = mounted_paths(table);
    let entries = read_fstab(fstab);
    let has_option = |entry: &FstabEntry, names: &[&str]| {
        entry.options.iter().any(|option| {
            let name = option
                .split_once('=')
                .map_or(option.as_str(), |(name, _)| name);
            names.contains(&name)
        })
    };
    let mut volumes: Vec<DesktopVolume> = entries
        .iter()
        .filter(|entry| {
            (has_option(entry, &USER_MOUNT_OPTIONS) || entry.spec.starts_with(VOLUME_DEVICE_PREFIX))
                && !has_option(entry, &[LOOP_MOUNT_OPTION])
                && !mounted.contains(&entry.mount_point)
        })
        .map(|entry| {
            let name = guess_mount_name(&entry.mount_point);
            DesktopVolume {
                icon_name: guess_mount_icon(&entry.filesystem, &name).to_owned(),
                name,
                mount: DesktopVolumeMount::Fstab(entry.mount_point.clone()),
            }
        })
        .collect();
    volumes.extend(udisks_volumes(&entries).unwrap_or_default());
    volumes
}

// Properties of one interface of a UDisks2 object, as received from GetManagedObjects.
type BusProperties = Vec<(String, BusValue)>;

fn property<'a>(properties: &'a BusProperties, name: &str) -> Option<&'a BusValue> {
    properties
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value)
}

fn string_property(properties: &BusProperties, name: &str) -> String {
    match property(properties, name) {
        Some(BusValue::String(text) | BusValue::ObjectPath(text)) => text.clone(),
        _ => String::new(),
    }
}

fn bool_property(properties: &BusProperties, name: &str) -> bool {
    matches!(property(properties, name), Some(BusValue::Bool(true)))
}

// An ay property without its trailing NUL.
fn bytes_property(properties: &BusProperties, name: &str) -> Vec<u8> {
    let mut bytes = match property(properties, name) {
        Some(BusValue::ByteArray(bytes)) => bytes.clone(),
        _ => Vec::new(),
    };
    if bytes.last() == Some(&0) {
        bytes.pop();
    }
    bytes
}

fn array_len(properties: &BusProperties, name: &str) -> usize {
    match property(properties, name) {
        Some(BusValue::Array { values, .. }) => values.len(),
        _ => 0,
    }
}

// a{oa{sa{sv}}} into (object, [(interface, properties)]).
fn managed_objects(body: &[BusValue]) -> Vec<(String, Vec<(String, BusProperties)>)> {
    let entries = |value: &BusValue| match value {
        BusValue::Array { values, .. } => values.clone(),
        _ => Vec::new(),
    };
    let [objects] = body else {
        return Vec::new();
    };
    entries(objects)
        .into_iter()
        .filter_map(|object| {
            let BusValue::DictEntry(path, interfaces) = object else {
                return None;
            };
            let BusValue::ObjectPath(path) = *path else {
                return None;
            };
            let interfaces = entries(&interfaces)
                .into_iter()
                .filter_map(|interface| {
                    let BusValue::DictEntry(name, properties) = interface else {
                        return None;
                    };
                    let BusValue::String(name) = *name else {
                        return None;
                    };
                    let properties = entries(&properties)
                        .into_iter()
                        .filter_map(|entry| match entry {
                            BusValue::DictEntry(key, value) => match (*key, *value) {
                                (BusValue::String(key), BusValue::Variant(value)) => {
                                    Some((key, *value))
                                }
                                _ => None,
                            },
                            _ => None,
                        })
                        .collect();
                    Some((name, properties))
                })
                .collect();
            Some((path, interfaces))
        })
        .collect()
}

/// gvfs UDisks2 monitor volumes: unmounted, unignored filesystem blocks on a drive and not in
/// fstab, named by HintName, IdLabel or "SIZE Volume", iconed by hints or the drive's bus/media.
fn udisks_volumes(
    fstab: &[FstabEntry],
) -> Result<Vec<DesktopVolume>, crate::desktop_bus::DesktopBusError> {
    let mut bus = DesktopBusConnection::connect_system()?;
    let started = bus.call(
        BUS_NAME,
        BUS_PATH,
        BUS_NAME,
        "StartServiceByName",
        vec![BusValue::String(UDISKS_NAME.to_owned()), BusValue::U32(0)],
    )?;
    if !matches!(
        started.body.as_slice(),
        [BusValue::U32(SERVICE_STARTED | SERVICE_ALREADY_RUNNING)]
    ) {
        return Ok(Vec::new());
    }
    let reply = bus.call(
        UDISKS_NAME,
        UDISKS_PATH,
        OBJECT_MANAGER,
        "GetManagedObjects",
        Vec::new(),
    )?;
    let objects = managed_objects(&reply.body);
    let interface = |object: &str, name: &str| {
        objects
            .iter()
            .find(|(path, _)| path == object)
            .and_then(|(_, interfaces)| interfaces.iter().find(|(interface, _)| interface == name))
            .map(|(_, properties)| properties.clone())
    };
    let mut volumes = Vec::new();
    for (path, interfaces) in &objects {
        let find = |name: &str| interfaces.iter().find(|(interface, _)| interface == name);
        let (Some((_, block)), Some((_, filesystem))) =
            (find(UDISKS_BLOCK), find(UDISKS_FILESYSTEM))
        else {
            continue;
        };
        let drive_path = string_property(block, "Drive");
        if bool_property(block, "HintIgnore")
            || string_property(block, "IdUsage") != UDISKS_FILESYSTEM_USAGE
            || array_len(filesystem, "MountPoints") > 0
            || drive_path.is_empty()
            || drive_path == UDISKS_NO_DRIVE
        {
            continue;
        }
        let device =
            PathBuf::from(String::from_utf8_lossy(&bytes_property(block, "Device")).into_owned());
        let uuid = string_property(block, "IdUUID");
        let label = string_property(block, "IdLabel");
        let listed = fstab.iter().any(|entry| {
            entry.spec.strip_prefix(UUID_SPEC_PREFIX) == Some(uuid.as_str()) && !uuid.is_empty()
                || entry.spec.strip_prefix(LABEL_SPEC_PREFIX) == Some(label.as_str())
                    && !label.is_empty()
                || std::fs::canonicalize(&entry.spec).is_ok_and(|spec| spec == device)
        });
        if listed {
            continue;
        }
        let hint_name = string_property(block, "HintName");
        let name = if !hint_name.is_empty() {
            hint_name
        } else if !label.is_empty() {
            label
        } else {
            let size = match property(block, "Size") {
                Some(BusValue::U64(size)) => *size,
                _ => 0,
            };
            format!("{} Volume", crate::file_chooser::format_size(size))
        };
        let symbolic = string_property(block, "HintSymbolicIconName");
        let hint_icon = string_property(block, "HintIconName");
        let drive = interface(&drive_path, UDISKS_DRIVE).unwrap_or_default();
        let optical = match property(&drive, "MediaCompatibility") {
            Some(BusValue::Array { values, .. }) => values.iter().any(|media| {
                matches!(media, BusValue::String(media) if media.starts_with(UDISKS_OPTICAL_MEDIA))
            }),
            _ => false,
        };
        let icon = if !symbolic.is_empty() {
            symbolic
        } else {
            let base = if !hint_icon.is_empty() {
                hint_icon
            } else if optical {
                OPTICAL_DRIVE_ICON.to_owned()
            } else if string_property(&drive, "ConnectionBus") == UDISKS_USB_BUS {
                USB_MEDIA_ICON.to_owned()
            } else if bool_property(&drive, "MediaRemovable") || bool_property(&drive, "Removable")
            {
                REMOVABLE_MEDIA_ICON.to_owned()
            } else {
                HARDDISK_DRIVE_ICON.to_owned()
            };
            format!("{base}{SYMBOLIC_SUFFIX}")
        };
        volumes.push(DesktopVolume {
            name,
            icon_name: icon,
            mount: DesktopVolumeMount::UDisks2(path.clone()),
        });
    }
    Ok(volumes)
}

// A file's identity and change stamp, or None when it is absent.
type FileStamp = Option<(Option<std::time::SystemTime>, u64, u64)>;

fn file_stamp(path: &Path) -> FileStamp {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(path).ok()?;
    Some((metadata.modified().ok(), metadata.len(), metadata.ino()))
}

// What the places depend on: the bookmarks file, fstab, block devices and the mount table.
#[derive(Eq, PartialEq)]
struct PlacesStamp {
    files: Vec<FileStamp>,
    mounts: String,
}

fn places_stamp(bookmarks: Option<&Path>) -> PlacesStamp {
    let mut files: Vec<FileStamp> = [Path::new(FSTAB_FILE), Path::new(BLOCK_DEVICE_DIRECTORY)]
        .into_iter()
        .map(file_stamp)
        .collect();
    files.push(bookmarks.and_then(file_stamp));
    PlacesStamp {
        files,
        mounts: std::fs::read_to_string(MOUNTS_FILE).unwrap_or_default(),
    }
}

#[derive(Default)]
struct MonitorState {
    changed: bool,
    waker: Option<Waker>,
}

struct MonitorShared {
    state: Mutex<MonitorState>,
    stopped: AtomicBool,
}

/// GIO's polling monitor of the bookmarks file, mount table, fstab and block devices: a worker
/// compares them each interval and wakes changed(); dropping the monitor stops the worker.
pub struct DesktopPlacesMonitor {
    shared: Arc<MonitorShared>,
    worker: std::thread::Thread,
}

impl DesktopPlacesMonitor {
    pub fn new(places: &DesktopPlaces) -> std::io::Result<Self> {
        let shared = Arc::new(MonitorShared {
            state: Mutex::new(MonitorState::default()),
            stopped: AtomicBool::new(false),
        });
        let bookmarks = places.bookmarks_file.clone();
        let mut stamp = places_stamp(bookmarks.as_deref());
        let watcher = shared.clone();
        let handle = std::thread::Builder::new()
            .name("hex-places-monitor".to_owned())
            .spawn(move || {
                loop {
                    std::thread::park_timeout(PLACES_POLL_INTERVAL);
                    if watcher.stopped.load(Ordering::Acquire) {
                        return;
                    }
                    let current = places_stamp(bookmarks.as_deref());
                    if current == stamp {
                        continue;
                    }
                    stamp = current;
                    let waker = {
                        let mut state =
                            watcher.state.lock().unwrap_or_else(PoisonError::into_inner);
                        state.changed = true;
                        state.waker.take()
                    };
                    if let Some(waker) = waker {
                        waker.wake();
                    }
                }
            })?;
        Ok(Self {
            shared,
            worker: handle.thread().clone(),
        })
    }

    /// Resolves after the next observed change; changes since the last one are coalesced.
    pub fn changed(&self) -> DesktopPlacesChange {
        DesktopPlacesChange(self.shared.clone())
    }
}

impl Drop for DesktopPlacesMonitor {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Ordering::Release);
        self.worker.unpark();
    }
}

pub struct DesktopPlacesChange(Arc<MonitorShared>);

impl std::future::Future for DesktopPlacesChange {
    type Output = ();

    fn poll(self: std::pin::Pin<&mut Self>, context: &mut Context<'_>) -> Poll<()> {
        let mut state = self.0.state.lock().unwrap_or_else(PoisonError::into_inner);
        if std::mem::take(&mut state.changed) {
            Poll::Ready(())
        } else {
            state.waker = Some(context.waker().clone());
            Poll::Pending
        }
    }
}
