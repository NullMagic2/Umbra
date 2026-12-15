//! Module: hex_toolkit.notebook
//! Purpose: Own concrete pages and tabs with selection, focus, popup rows and resolved geometry.
//! Created: 2026-10-06
//! Architecture: WidgetObject admissions share WidgetState visibility, identity and layout
//! providers. Independent Rust translation of GTK3.24.52 gtknotebook.c (GTK contributors,
//! LGPL-2.0-or-later). Each mutation installs a copy-on-write snapshot, gates child-visible and
//! drives resize/draw queues, focus and menu rows; a destroyed body removes its pair. The widget
//! class measures, allocates and paints the header/tabs/tab/arrow/stack CSS nodes, owns the
//! header input window, arrow repeat timer, pointer reorder drag, key bindings and popup menu.
use crate::cell_renderer::CellRenderContext;
use crate::context::{RuntimeTimer, WeakRuntimeTimingService};
use crate::gdk_event::{GdkEvent, GdkEventMask, GdkEventType};
use crate::gdk_window::{GdkGravity, GdkWindow, GdkWindowError};
use crate::geometry::{GdkRectangle, GeometryError, PixelRect};
use crate::identity::OwnerId;
use crate::layout::{LayoutError, MAX_PIXEL_COUNT, RequestedSize};
use crate::css_paint::{StylePrimitive, StyleRenderRequest};
use crate::menu::{Menu, MenuEnvironment, MenuItem};
use crate::signal::{HandlerId, Signal};
use crate::style_context::StyleContext;
use crate::vector_render::{VectorClipRect, VectorClippedPaintFill};
use crate::widget::{
    Label, PropertyChange, WidgetChange, WidgetClass, WidgetClassError, WidgetError,
    WidgetFocusDirection, WidgetNativeError, WidgetState,
};
use crate::widget_box::WidgetBoxPack;
use crate::widget_layout::{
    WidgetAxisSize, WidgetLayoutAxis, WidgetLayoutDirection, WidgetLayoutProperties,
    WidgetRequestMode,
};
use crate::widget_object::{OwnedWidget, WeakOwnedWidget, WidgetObject};
use crate::widget_path::WidgetPathState;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fmt;
use std::rc::{Rc, Weak};
use std::sync::Arc;

const BORDER_EDGES: u32 = 2;
const CENTERING_DIVISOR: u32 = 2;
const NOTEBOOK_ACTION_COUNT: usize = 2;
const ACTION_PACKS: [WidgetBoxPack; NOTEBOOK_ACTION_COUNT] =
    [WidgetBoxPack::Start, WidgetBoxPack::End];
const NOTEBOOK_SELECT_BUTTON: u32 = 1;
const NOTEBOOK_MIDDLE_BUTTON: u32 = 2;
const NOTEBOOK_CONTEXT_BUTTON: u32 = 3;
/// GTK arrow slots: two before the tabs, two after; even slots point left (or up).
const NOTEBOOK_ARROW_COUNT: usize = 4;
const NOTEBOOK_ARROW_LEFT_BEFORE: usize = 0;
const NOTEBOOK_ARROW_RIGHT_BEFORE: usize = 1;
const NOTEBOOK_ARROW_LEFT_AFTER: usize = 2;
const NOTEBOOK_ARROW_RIGHT_AFTER: usize = 3;
/// GtkNotebook stepper style properties in arrow-slot order, with GTK defaults.
pub const NOTEBOOK_STEPPER_PROPERTIES: [(&str, bool); NOTEBOOK_ARROW_COUNT] = [
    ("has-backward-stepper", true),
    ("has-secondary-forward-stepper", false),
    ("has-secondary-backward-stepper", false),
    ("has-forward-stepper", true),
];
pub const NOTEBOOK_SCROLL_ARROW_HLENGTH_PROPERTY: &str = "scroll-arrow-hlength";
pub const NOTEBOOK_SCROLL_ARROW_VLENGTH_PROPERTY: &str = "scroll-arrow-vlength";
pub const DEFAULT_NOTEBOOK_SCROLL_ARROW_LENGTH: u32 = 16;
/// GTK scroll timer: initial delay, then the repeat interval times the delay factor.
const NOTEBOOK_TIMEOUT_INITIAL_MS: u64 = 500;
const NOTEBOOK_TIMEOUT_REPEAT_MS: u64 = 50;
const NOTEBOOK_SCROLL_DELAY_FACTOR: u64 = 5;
/// Distance from a header end within which a tab drag scrolls the strip.
const NOTEBOOK_SCROLL_THRESHOLD: u32 = 12;
const NOTEBOOK_REORDERABLE_CLASS: &str = "reorderable-page";
const NOTEBOOK_TAB_TARGET: &str = "GTK_NOTEBOOK_TAB";
const NOTEBOOK_HEADER_EVENTS: GdkEventMask = GdkEventMask::BUTTON_PRESS
    .union(GdkEventMask::BUTTON_RELEASE)
    .union(GdkEventMask::POINTER_MOTION)
    .union(GdkEventMask::ENTER_NOTIFY)
    .union(GdkEventMask::LEAVE_NOTIFY)
    .union(GdkEventMask::SCROLL);

/// Stable nonreused admission; page reordering preserves this identity.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct NotebookPageId {
    owner: OwnerId,
    sequence: u64,
}

/// Caller-selected header edge; RTL exchanges Left and Right in geometry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NotebookTabPosition {
    Top,
    Bottom,
    Left,
    Right,
}

impl NotebookTabPosition {
    fn effective(self, direction: WidgetLayoutDirection) -> Self {
        match (self, direction) {
            (Self::Left, WidgetLayoutDirection::RightToLeft) => Self::Right,
            (Self::Right, WidgetLayoutDirection::RightToLeft) => Self::Left,
            _ => self,
        }
    }

    fn horizontal(self) -> bool {
        matches!(self, Self::Top | Self::Bottom)
    }
}

/// Concrete slot within a page pair.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NotebookSlot {
    Content,
    Tab,
}

/// Strong admission with frozen base policy. Holding a snapshot keeps the concrete body alive
/// after removal; it never restores its parent claim.
#[derive(Clone)]
pub struct NotebookBodySnapshot {
    pub object: OwnedWidget,
    pub widget: WidgetState,
    pub visible: bool,
    pub child_visible: bool,
    pub layout: WidgetLayoutProperties,
    handler: HandlerId,
}

impl NotebookBodySnapshot {
    fn refresh(&mut self) {
        self.visible = self.widget.is_visible() && !self.widget.is_destroyed();
        self.child_visible = self.widget.is_child_visible();
        self.layout = self.widget.layout_properties();
    }

    fn release(&self, owner: OwnerId) {
        self.widget.disconnect_changed(self.handler);
        self.widget.release_container_parent(owner);
    }
}

/// Owned content/tab pair and source packing defaults (expand false, fill true).
#[derive(Clone)]
pub struct NotebookPageSnapshot {
    pub id: NotebookPageId,
    pub content: NotebookBodySnapshot,
    pub tab: NotebookBodySnapshot,
    pub tab_expand: bool,
    /// Fill the assigned slot instead of centering its minimum gadget extent.
    pub tab_fill: bool,
}

impl NotebookPageSnapshot {
    fn body(&self, slot: NotebookSlot) -> &NotebookBodySnapshot {
        match slot {
            NotebookSlot::Content => &self.content,
            NotebookSlot::Tab => &self.tab,
        }
    }
}

/// Immutable committed state. Hidden current content may remain selected when no other
/// public-visible page exists, as in GTK's visibility callback.
#[derive(Clone)]
pub struct NotebookSnapshot {
    pub pages: Vec<NotebookPageSnapshot>,
    pub actions: [Option<NotebookBodySnapshot>; NOTEBOOK_ACTION_COUNT],
    pub current: Option<NotebookPageId>,
    /// Display tabs when any page content is public-visible.
    pub show_tabs: bool,
    /// Notebook frame style class; its CSS border is measured and painted by the class.
    pub show_border: bool,
    pub scrollable: bool,
    pub first_tab: Option<NotebookPageId>,
    pub tab_position: NotebookTabPosition,
    /// Text direction, following the widget direction through the class.
    pub direction: WidgetLayoutDirection,
    pub border_width: u16,
    pub destroyed: bool,
}

impl NotebookSnapshot {
    pub fn selected(&self) -> Option<&NotebookPageSnapshot> {
        self.pages.iter().find(|page| Some(page.id) == self.current)
    }

    /// Selected positional index, including a retained hidden current page.
    pub fn current_page(&self) -> Option<usize> {
        self.pages
            .iter()
            .position(|page| Some(page.id) == self.current)
    }

    fn body(&self, key: BodyKey) -> Option<&NotebookBodySnapshot> {
        match key {
            BodyKey::Page(id, slot) => self
                .pages
                .iter()
                .find(|page| page.id == id)
                .map(|page| page.body(slot)),
            BodyKey::Action(pack) => self.actions[action_index(pack)].as_ref(),
        }
    }

    fn bodies(&self) -> impl Iterator<Item = &NotebookBodySnapshot> {
        self.pages
            .iter()
            .flat_map(|page| [&page.content, &page.tab])
            .chain(self.actions.iter().flatten())
    }

    fn refresh(&mut self) {
        for page in &mut self.pages {
            page.content.refresh();
            page.tab.refresh();
        }
        for body in self.actions.iter_mut().flatten() {
            body.refresh();
        }
    }

    /// GTK arrow sensitivity: a public-visible page exists past the current one in that
    /// direction, or nothing is current.
    fn step_exists(&self, forward: bool) -> bool {
        let Some(index) = self.current_page() else {
            return true;
        };
        let visible = |page: &NotebookPageSnapshot| page.content.visible;
        if forward {
            self.pages[index + 1..].iter().any(visible)
        } else {
            self.pages[..index].iter().any(visible)
        }
    }

    /// Next public-visible page after index, else the nearest one before it.
    fn adjacent_visible(&self, index: usize) -> Option<NotebookPageId> {
        self.pages[index + 1..]
            .iter()
            .chain(self.pages[..index].iter().rev())
            .find(|page| page.content.visible)
            .map(|page| page.id)
    }
}

/// Committed local causes, without GObject pre-default-handler signal sequencing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NotebookChangeKind {
    Added(NotebookPageId),
    /// Pair detached, including terminal child cleanup.
    Removed(NotebookPageId),
    Reordered(NotebookPageId),
    Current,
    TabLabel(NotebookPageId),
    TabPacking(NotebookPageId),
    ActionWidget(WidgetBoxPack),
    Properties,
    ChildState(NotebookPageId, NotebookSlot),
    BaseState,
    Invalidated,
    Destroyed,
}

/// The exact before/after snapshots of one commit, kept even if callbacks install newer state.
#[derive(Clone)]
pub struct NotebookChange {
    pub kind: NotebookChangeKind,
    pub before: Arc<NotebookSnapshot>,
    pub after: Arc<NotebookSnapshot>,
}

impl fmt::Debug for NotebookChange {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NotebookChange")
            .field("kind", &self.kind)
            .field("current", &self.after.current)
            .finish()
    }
}

#[derive(Debug)]
pub enum NotebookError {
    Widget(WidgetError),
    ForeignPage,
    MissingPage,
    InsufficientSpace,
    /// Pixel arithmetic or requested extent is unsupported.
    ArithmeticOverflow,
    Request(LayoutError),
    Geometry(GeometryError),
    ProviderRejected(String),
    InvalidProperty,
    TransferDenied,
    /// Publishing a removed page's parent transition failed after the removal committed.
    Parent(crate::widget::WidgetParentError),
    /// An allocation report no longer describes this notebook: another notebook, a committed
    /// notebook or page change since its capture (also reverted), reparenting or destruction.
    Stale(crate::widget_object::WidgetAncestryError),
}

impl fmt::Display for NotebookError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "notebook rejected: {self:?}")
    }
}

impl std::error::Error for NotebookError {}

impl From<WidgetError> for NotebookError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<crate::widget::WidgetParentError> for NotebookError {
    fn from(error: crate::widget::WidgetParentError) -> Self {
        Self::Parent(error)
    }
}

impl From<LayoutError> for NotebookError {
    fn from(error: LayoutError) -> Self {
        Self::Request(error)
    }
}

impl From<GeometryError> for NotebookError {
    fn from(error: GeometryError) -> Self {
        Self::Geometry(error)
    }
}

fn rejected(error: impl fmt::Display) -> NotebookError {
    NotebookError::ProviderRejected(error.to_string())
}

fn action_index(pack: WidgetBoxPack) -> usize {
    match pack {
        WidgetBoxPack::Start => 0,
        WidgetBoxPack::End => 1,
    }
}

/// Negative or oversized positions select the end.
fn clamp_position(position: i32, last: usize) -> usize {
    usize::try_from(position).map_or(last, |position| position.min(last))
}

fn page_index_value(index: Option<usize>) -> i32 {
    index.map_or(-1, |index| index as i32)
}

fn automatic_text(index: usize) -> String {
    format!("Page {}", index + 1)
}

fn automatic_label(index: usize) -> Result<OwnedWidget, NotebookError> {
    let label = Label::new(automatic_text(index));
    label.widget().show()?;
    Ok(OwnedWidget::new(label))
}

fn same_object(left: Option<&OwnedWidget>, right: Option<&OwnedWidget>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(left), Some(right)) => left.shares_object_with(right),
        _ => false,
    }
}

fn within(focus: &WidgetState, widget: &WidgetState) -> Result<bool, WidgetError> {
    Ok(focus.shares_state_with(widget) || focus.is_ancestor(widget)?)
}

type VisibilityEvent = (WidgetState, PropertyChange<bool>);

fn deliver(events: Vec<VisibilityEvent>) {
    for (widget, change) in events {
        widget.emit_child_visible_change(change);
    }
}

/// Which snapshot slot a body observer belongs to.
#[derive(Clone, Copy)]
enum BodyKey {
    Page(NotebookPageId, NotebookSlot),
    Action(WidgetBoxPack),
}

#[derive(Clone, Default)]
struct PagePolicy {
    reorderable: bool,
    detachable: bool,
    menu_label: Option<OwnedWidget>,
    automatic_tab: bool,
    last_focus: Option<WeakOwnedWidget>,
}

/// Tab and menu labels forwarded from insert_page_menu to the class insert_page handler.
struct PendingInsert {
    content: WidgetState,
    tab: WidgetState,
    automatic: bool,
    menu_label: Option<OwnedWidget>,
}

/// Tab ids shown by the last applied scroll viewport.
#[derive(Clone)]
struct ScrollWindow {
    tabs: Vec<NotebookPageId>,
}

struct Inner {
    owner: OwnerId,
    widget: WidgetState,
    class: Rc<dyn NotebookClass>,
    snapshot: RefCell<Arc<NotebookSnapshot>>,
    next_page: Cell<u64>,
    error: RefCell<Option<NotebookError>>,
    base_handler: Cell<Option<HandlerId>>,
    navigation_handlers: RefCell<Vec<HandlerId>>,
    pending_insert: RefCell<Vec<PendingInsert>>,
    page_policy: RefCell<BTreeMap<NotebookPageId, PagePolicy>>,
    renumbering: Cell<bool>,
    renumber_again: Cell<bool>,
    moving_focus_out: Cell<bool>,
    popup: RefCell<Option<Popup>>,
    nodes: NotebookNodes,
    pointer: Cell<NotebookPointer>,
    timer: RefCell<Option<RuntimeTimer>>,
    drag_timer: RefCell<Option<RuntimeTimer>>,
    drag_scrolled: Cell<bool>,
    event_window: RefCell<Option<GdkWindow>>,
    geometry: RefCell<Option<Arc<NotebookGeometry>>>,
    defer_reorder_event: Cell<bool>,
    scroll_origin: Cell<Option<NotebookPageId>>,
    scroll_window: RefCell<Option<ScrollWindow>>,
    applying_scroll_visibility: Cell<bool>,
    group_name: RefCell<Option<String>>,
    tab_drag: RefCell<Option<Rc<TabDragState>>>,
    changed: Signal<NotebookChange>,
    page_events: Signal<NotebookPageEvent>,
    property_events: Signal<NotebookPropertyChange>,
    switch_requested: Signal<NotebookSwitchRequest>,
    action_requested: Signal<NotebookAction, bool>,
    create_window: Signal<NotebookCreateWindowRequest, Option<Notebook>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(handler) = self.base_handler.take() {
            self.widget.disconnect_changed(handler);
        }
        for handler in self.navigation_handlers.get_mut().drain(..) {
            self.widget.disconnect_navigation(handler);
        }
        if let Some(popup) = self.popup.get_mut().take() {
            retire_popup(popup);
        }
        for body in self.snapshot.get_mut().bodies() {
            body.release(self.owner);
        }
    }
}

/// Concrete owning Notebook; removal and final owner drop detach without destroying bodies, while
/// explicit destruction destroys admitted body states. Signal closures should hold WeakNotebook.
#[derive(Clone)]
pub struct Notebook {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakNotebook {
    inner: Weak<Inner>,
}

impl WeakNotebook {
    pub fn upgrade(&self) -> Option<Notebook> {
        self.inner.upgrade().map(|inner| Notebook { inner })
    }
}

impl Default for Notebook {
    fn default() -> Self {
        Self::new()
    }
}

impl WidgetObject for Notebook {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    /// gtk_notebook_add: a new last page with an automatic tab label.
    fn add_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildAdditionError> {
        self.insert_page(child, NotebookTabLabel::Automatic, -1)
            .map(drop)
            .map_err(crate::widget_object::WidgetChildAdditionError::class)
    }

    /// gtk_notebook_remove: the page whose content is the child.
    fn remove_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildRemovalError> {
        let target = child.widget_state();
        let id = self
            .inner
            .snapshot
            .borrow()
            .pages
            .iter()
            .find(|page| page.content.widget.shares_state_with(&target))
            .map(|page| page.id)
            .ok_or(crate::widget_object::WidgetChildRemovalError::NotChild)?;
        self.remove_page(id)
            .map(drop)
            .map_err(crate::widget_object::WidgetChildRemovalError::class)
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        let snapshot = self.inner.snapshot.borrow();
        // Notebook tab labels are internal in GTK's public foreach traversal.
        crate::widget_object::collect_show_all_children(
            snapshot.pages.iter().map(|page| &page.content.object),
        )
    }

    fn forall_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        let snapshot = self.inner.snapshot.borrow();
        crate::widget_object::collect_show_all_children(snapshot.bodies().map(|body| &body.object))
    }
}

impl Notebook {
    /// Create hidden, sensitive and empty; tabs and border enabled, header Top.
    pub fn new() -> Self {
        Self::with_class(Rc::new(DefaultNotebookClass))
    }

    pub fn with_class(class: Rc<dyn NotebookClass>) -> Self {
        let notebook = Self {
            inner: Rc::new_cyclic(|weak| {
                let widget = WidgetState::with_builtin_class(
                    Rc::new(NotebookWidgetClass(weak.clone())),
                    "GtkNotebook",
                    "notebook",
                );
                let nodes = NotebookNodes::new(&widget).expect("fresh Notebook CSS nodes");
                Inner {
                    owner: OwnerId::new(),
                    class,
                    snapshot: RefCell::new(Arc::new(NotebookSnapshot {
                        pages: Vec::new(),
                        actions: [None, None],
                        current: None,
                        show_tabs: true,
                        show_border: true,
                        scrollable: false,
                        first_tab: None,
                        tab_position: NotebookTabPosition::Top,
                        direction: widget.direction(),
                        border_width: 0,
                        destroyed: false,
                    })),
                    widget,
                    next_page: Cell::new(0),
                    error: RefCell::new(None),
                    base_handler: Cell::new(None),
                    navigation_handlers: RefCell::new(Vec::new()),
                    pending_insert: RefCell::new(Vec::new()),
                    page_policy: RefCell::new(BTreeMap::new()),
                    renumbering: Cell::new(false),
                    renumber_again: Cell::new(false),
                    moving_focus_out: Cell::new(false),
                    popup: RefCell::new(None),
                    nodes,
                    pointer: Cell::new(NotebookPointer::default()),
                    timer: RefCell::new(None),
                    drag_timer: RefCell::new(None),
                    drag_scrolled: Cell::new(false),
                    event_window: RefCell::new(None),
                    geometry: RefCell::new(None),
                    defer_reorder_event: Cell::new(false),
                    scroll_origin: Cell::new(None),
                    scroll_window: RefCell::new(None),
                    applying_scroll_visibility: Cell::new(false),
                    group_name: RefCell::new(None),
                    tab_drag: RefCell::new(None),
                    changed: Signal::new(),
                    page_events: Signal::new(),
                    property_events: Signal::new(),
                    switch_requested: Signal::new(),
                    action_requested: Signal::new(),
                    create_window: Signal::new(),
                }
            }),
        };
        let widget = notebook.widget();
        widget
            .set_has_window(false)
            .expect("fresh windowless Notebook");
        widget
            .get_style_context()
            .expect("fresh Notebook style")
            .add_class("frame")
            .expect("fixed Notebook frame class");
        let weak = notebook.downgrade();
        widget
            .set_owned_body_capture(move || weak.upgrade().map(OwnedWidget::new))
            .expect("fresh Notebook body");
        let target = crate::selection_data::SelectionTargetEntry::new(
            NOTEBOOK_TAB_TARGET,
            crate::selection_data::SelectionTargetFlags::from_bits_retain(u32::from(
                crate::selection_data::SelectionTargetFlags::SAME_APP,
            )),
            0,
        )
        .expect("fixed Notebook tab target");
        widget
            .drag_dest_set(
                crate::widget::WidgetDragDefaults::new(0).expect("empty drag defaults"),
                Some(&[target]),
                crate::gdk_drag::GdkDragActions::new([crate::gdk_drag::GdkDragAction::Move]),
            )
            .expect("fresh Notebook drag destination");
        widget
            .drag_dest_set_track_motion(true)
            .expect("fresh Notebook drag destination");
        let weak = notebook.downgrade();
        let handler = widget
            .connect_changed(move |change| {
                if let Some(notebook) = weak.upgrade() {
                    if matches!(change, WidgetChange::Destroyed) {
                        notebook.destroy_pages();
                    } else {
                        notebook.observe(None);
                    }
                }
            })
            .expect("new Notebook base is live");
        notebook.inner.base_handler.set(Some(handler));
        widget.set_can_focus(true).expect("fresh Notebook is live");
        let weak = notebook.downgrade();
        let popup = widget
            .connect_popup_menu(move |_| {
                weak.upgrade()
                    .is_some_and(|owner| owner.show_popup().is_ok())
            })
            .expect("fresh Notebook popup observer");
        notebook.inner.navigation_handlers.borrow_mut().push(popup);
        notebook.sync_nodes();
        notebook
    }

    pub fn widget(&self) -> WidgetState {
        self.inner.widget.clone()
    }

    pub fn downgrade(&self) -> WeakNotebook {
        WeakNotebook {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn snapshot(&self) -> Arc<NotebookSnapshot> {
        self.inner.snapshot.borrow().clone()
    }

    pub fn n_pages(&self) -> usize {
        self.snapshot().pages.len()
    }

    /// Current positional page or -1 when no admission is selected.
    pub fn current_page(&self) -> i32 {
        page_index_value(self.snapshot().current_page())
    }

    /// Read one positional pair; every negative index selects the last page.
    pub fn nth_page(&self, index: i32) -> Option<NotebookPageSnapshot> {
        let snapshot = self.snapshot();
        let index = match usize::try_from(index) {
            Ok(index) => index,
            Err(_) => snapshot.pages.len().checked_sub(1)?,
        };
        snapshot.pages.get(index).cloned()
    }

    /// Current index of an exact live admission.
    pub fn page_num(&self, id: NotebookPageId) -> Result<usize, NotebookError> {
        self.index(&self.snapshot(), id)
    }

    pub fn show_tabs(&self) -> bool {
        self.snapshot().show_tabs
    }

    pub fn show_border(&self) -> bool {
        self.snapshot().show_border
    }

    pub fn get_scrollable(&self) -> bool {
        self.snapshot().scrollable
    }

    pub fn tab_position(&self) -> NotebookTabPosition {
        self.snapshot().tab_position
    }

    pub fn direction(&self) -> WidgetLayoutDirection {
        self.snapshot().direction
    }

    pub fn border_width(&self) -> u16 {
        self.snapshot().border_width
    }

    /// Take the latest error retained from internal observers or post-commit follow-up steps.
    pub fn take_error(&self) -> Option<NotebookError> {
        self.inner.error.borrow_mut().take()
    }

    fn retain<E: Into<NotebookError>>(&self, result: Result<(), E>) {
        if let Err(error) = result {
            self.inner.error.replace(Some(error.into()));
        }
    }

    fn live(&self) -> Result<(), NotebookError> {
        if self.widget().is_destroyed() {
            Err(WidgetError::Destroyed.into())
        } else {
            Ok(())
        }
    }

    fn index(
        &self,
        snapshot: &NotebookSnapshot,
        id: NotebookPageId,
    ) -> Result<usize, NotebookError> {
        if id.owner != self.inner.owner {
            return Err(NotebookError::ForeignPage);
        }
        snapshot
            .pages
            .iter()
            .position(|page| page.id == id)
            .ok_or(NotebookError::MissingPage)
    }

    /// Claim a body for this owner and observe its state, visibility and destruction.
    fn adopt(
        &self,
        object: &OwnedWidget,
        key: BodyKey,
    ) -> Result<NotebookBodySnapshot, NotebookError> {
        let widget = object.widget_state();
        widget.claim_container_parent(self.inner.owner, &self.widget())?;
        let weak = self.downgrade();
        let source = widget.downgrade();
        let handler = widget.connect_changed(move |change| {
            if let (Some(notebook), Some(source)) = (weak.upgrade(), source.upgrade()) {
                notebook.body_changed(key, &source, change);
            }
        });
        let handler = match handler {
            Ok(handler) => handler,
            Err(error) => {
                widget.release_container_parent(self.inner.owner);
                return Err(error.into());
            }
        };
        let mut body = NotebookBodySnapshot {
            object: object.clone(),
            visible: false,
            child_visible: false,
            layout: widget.layout_properties(),
            widget,
            handler,
        };
        body.refresh();
        Ok(body)
    }

    fn body_changed(&self, key: BodyKey, source: &WidgetState, change: &WidgetChange) {
        let snapshot = self.snapshot();
        let Some(body) = snapshot
            .body(key)
            .filter(|body| body.widget.shares_state_with(source))
        else {
            return;
        };
        // Child-visible commits made by this owner are already recorded in the snapshot.
        if matches!(change, WidgetChange::ChildVisible(_))
            && body.child_visible == source.is_child_visible()
        {
            return;
        }
        let result = match (change, key) {
            (WidgetChange::Destroyed, BodyKey::Page(id, _)) => self.remove_page(id).map(drop),
            (WidgetChange::Destroyed, BodyKey::Action(pack)) => self.set_action_widget(None, pack),
            (_, BodyKey::Page(id, slot)) => {
                self.observe(Some((id, slot)));
                Ok(())
            }
            (_, BodyKey::Action(_)) => {
                self.observe(None);
                Ok(())
            }
        };
        self.retain(result);
    }

    /// Commit one child-visible gate; destroyed bodies are skipped until their handler
    /// removes them.
    fn gate(&self, widget: &WidgetState, visible: bool, events: &mut Vec<VisibilityEvent>) {
        if let Ok(Some(change)) = widget.commit_child_visible_for_parent(self.inner.owner, visible)
        {
            events.push((widget.clone(), change));
        }
    }

    fn gate_children(&self, snapshot: &mut NotebookSnapshot) -> Vec<VisibilityEvent> {
        let mut events = Vec::new();
        let viewport = self.inner.scroll_window.borrow().clone();
        let show_tabs = snapshot.show_tabs;
        let current = snapshot.current;
        for page in &mut snapshot.pages {
            let tab_shown = show_tabs
                && page.content.visible
                && viewport
                    .as_ref()
                    .is_none_or(|view| view.tabs.contains(&page.id));
            let selected = Some(page.id) == current;
            for (body, visible) in [(&mut page.content, selected), (&mut page.tab, tab_shown)] {
                self.gate(&body.widget, visible, &mut events);
                body.refresh();
            }
        }
        for body in snapshot.actions.iter_mut().flatten() {
            self.gate(&body.widget, show_tabs, &mut events);
            body.refresh();
        }
        events
    }

    /// Refresh and gate the new state silently, then install it; events are delivered later.
    fn install(
        &self,
        mut after: NotebookSnapshot,
    ) -> (Arc<NotebookSnapshot>, Vec<VisibilityEvent>) {
        after.refresh();
        let events = self.gate_children(&mut after);
        let after = Arc::new(after);
        self.inner.snapshot.replace(after.clone());
        (after, events)
    }

    /// Deliver visibility, follow-up queues, the change signal, contracts and popup rows.
    /// Follow-up failures do not undo the commit; they are retained for take_error.
    fn publish(
        &self,
        kind: NotebookChangeKind,
        before: Arc<NotebookSnapshot>,
        after: Arc<NotebookSnapshot>,
        events: Vec<VisibilityEvent>,
    ) {
        deliver(events);
        let change = NotebookChange {
            kind,
            before,
            after,
        };
        if !change.after.destroyed {
            let widget = self.widget();
            if change.before.show_tabs != change.after.show_tabs {
                self.retain(widget.set_can_focus(change.after.show_tabs));
            }
            self.retain(self.update_automatic_labels());
            self.sync_nodes();
            self.retain(widget.queue_resize());
            self.retain(widget.queue_draw());
        }
        self.inner.changed.emit(&change);
        self.publish_contracts(&change);
        if !self.widget().is_destroyed() {
            self.retain(self.refresh_popup());
        }
    }

    fn commit(
        &self,
        kind: NotebookChangeKind,
        before: Arc<NotebookSnapshot>,
        after: NotebookSnapshot,
    ) {
        let keep_viewport = self.inner.applying_scroll_visibility.get()
            && matches!(kind, NotebookChangeKind::ChildState(_, NotebookSlot::Tab));
        if !keep_viewport {
            self.inner.scroll_window.take();
        }
        let (after, events) = self.install(after);
        self.publish(kind, before, after, events);
    }

    /// Insert content/tab bodies; negative or oversized positions append. A widget cannot occupy
    /// two slots and page ids are never reused.
    pub fn insert_page(
        &self,
        content: &OwnedWidget,
        tab: impl Into<NotebookTabLabel>,
        position: i32,
    ) -> Result<NotebookPageId, NotebookError> {
        self.insert_page_menu(content, tab, None, position)
    }

    pub fn append_page(
        &self,
        content: &OwnedWidget,
        tab: impl Into<NotebookTabLabel>,
    ) -> Result<NotebookPageId, NotebookError> {
        self.insert_page(content, tab, -1)
    }

    pub fn prepend_page(
        &self,
        content: &OwnedWidget,
        tab: impl Into<NotebookTabLabel>,
    ) -> Result<NotebookPageId, NotebookError> {
        self.insert_page(content, tab, 0)
    }

    pub fn insert_page_menu(
        &self,
        content: &OwnedWidget,
        tab: impl Into<NotebookTabLabel>,
        menu_label: Option<&OwnedWidget>,
        position: i32,
    ) -> Result<NotebookPageId, NotebookError> {
        self.live()?;
        let tab = tab.into();
        let automatic = matches!(tab, NotebookTabLabel::Automatic);
        let tab = match tab {
            NotebookTabLabel::Widget(object) => object,
            NotebookTabLabel::Automatic => {
                automatic_label(clamp_position(position, self.n_pages()))?
            }
        };
        if let Some(menu_label) = menu_label {
            self.validate_menu_label(menu_label)?;
            if menu_label.shares_object_with(content) || menu_label.shares_object_with(&tab) {
                return Err(NotebookError::TransferDenied);
            }
        }
        self.inner.pending_insert.borrow_mut().push(PendingInsert {
            content: content.widget_state(),
            tab: tab.widget_state(),
            automatic,
            menu_label: menu_label.cloned(),
        });
        let result = self.inner.class.insert_page(self, content, &tab, position);
        self.inner.pending_insert.borrow_mut().pop();
        result
    }

    pub fn append_page_menu(
        &self,
        content: &OwnedWidget,
        tab: impl Into<NotebookTabLabel>,
        menu: Option<&OwnedWidget>,
    ) -> Result<NotebookPageId, NotebookError> {
        self.insert_page_menu(content, tab, menu, -1)
    }

    pub fn prepend_page_menu(
        &self,
        content: &OwnedWidget,
        tab: impl Into<NotebookTabLabel>,
        menu: Option<&OwnedWidget>,
    ) -> Result<NotebookPageId, NotebookError> {
        self.insert_page_menu(content, tab, menu, 0)
    }

    /// Class default: parent content (child-invisible until selected) then tab as
    /// gtk_notebook_real_insert_page does, then select it when no visible page is current.
    pub fn insert_page_default(
        &self,
        content: &OwnedWidget,
        tab: &OwnedWidget,
        position: i32,
    ) -> Result<NotebookPageId, NotebookError> {
        self.live()?;
        let before = self.snapshot();
        let id = NotebookPageId {
            owner: self.inner.owner,
            sequence: self.inner.next_page.get() + 1,
        };
        let transitions = [content, tab]
            .into_iter()
            .map(|body| {
                body.widget_state()
                    .prepare_parent_transition(Some(&self.widget()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let content_body = self.adopt(content, BodyKey::Page(id, NotebookSlot::Content))?;
        let tab_body = match self.adopt(tab, BodyKey::Page(id, NotebookSlot::Tab)) {
            Ok(body) => body,
            Err(error) => {
                content_body.release(self.inner.owner);
                return Err(error);
            }
        };
        self.inner.next_page.set(id.sequence);
        let policy = {
            let pending = self.inner.pending_insert.borrow();
            match pending.last().filter(|pending| {
                pending.content.shares_state_with(&content_body.widget)
                    && pending.tab.shares_state_with(&tab_body.widget)
            }) {
                Some(pending) => PagePolicy {
                    automatic_tab: pending.automatic,
                    menu_label: pending.menu_label.clone(),
                    ..PagePolicy::default()
                },
                None => PagePolicy::default(),
            }
        };
        self.inner.page_policy.borrow_mut().insert(id, policy);
        let mut after = (*before).clone();
        let inserted_at = clamp_position(position, before.pages.len());
        after.pages.insert(
            inserted_at,
            NotebookPageSnapshot {
                id,
                content: content_body,
                tab: tab_body,
                tab_expand: false,
                tab_fill: true,
            },
        );
        self.inner.scroll_window.take();
        let (after, events) = self.install(after);
        for transition in transitions {
            self.retain(transition.publish_now());
        }
        // gtk_notebook_real_insert_page freezes the content's child notifications before
        // page-added and the first-page switch, and thaws them after the property notifies.
        let content_widget = content.widget_state();
        content_widget.freeze_child_notify();
        self.publish(NotebookChangeKind::Added(id), before, after, events);
        let current = self.snapshot();
        if !self.widget().is_destroyed()
            && !current.selected().is_some_and(|page| page.content.visible)
            && current
                .pages
                .iter()
                .any(|page| page.id == id && page.content.widget.is_visible())
        {
            self.retain(self.set_current(id));
        }
        for property in ["tab-expand", "tab-fill", "tab-label", "menu-label"] {
            self.retain(content_widget.child_notify(property));
        }
        // GTK walks the page list from the insertion index it computed before page-added, even
        // when a handler inserted pages in front meanwhile.
        let snapshot = self.snapshot();
        if snapshot.pages.iter().any(|page| page.id == id) {
            self.notify_positions(&snapshot, inserted_at);
        }
        self.retain(content_widget.thaw_child_notify());
        Ok(id)
    }

    /// Detach and return a retained pair. Current removal chooses the next public-visible page,
    /// then the previous one. Matching releases restore child-visible.
    pub fn remove_page(&self, id: NotebookPageId) -> Result<NotebookPageSnapshot, NotebookError> {
        self.remove_inner(id, false)
    }

    fn remove_inner(
        &self,
        id: NotebookPageId,
        keep_drag: bool,
    ) -> Result<NotebookPageSnapshot, NotebookError> {
        self.live()?;
        let before = self.snapshot();
        let index = self.index(&before, id)?;
        if !keep_drag {
            let dragged = self
                .inner
                .tab_drag
                .borrow()
                .as_ref()
                .is_some_and(|drag| drag.id == id);
            if dragged {
                self.inner.tab_drag.take();
            }
        }
        let focus_in_page = before.current == Some(id) && self.remember_page_focus(&before)?;
        // gtk_notebook_real_remove unparents the child and then its tab label; each is unmapped
        // and unrealized before the notebook releases it.
        let page = &before.pages[index];
        let transitions = [&page.content.widget, &page.tab.widget]
            .into_iter()
            .filter(|widget| !widget.is_destroyed())
            .map(|widget| widget.prepare_parent_transition(None))
            .collect::<Result<Vec<_>, _>>()?;
        let mut after = (*before).clone();
        after.refresh();
        let mut next = None;
        if after.current == Some(id) {
            next = after.adjacent_visible(index);
            after.current = None;
        }
        let removed = after.pages.remove(index);
        let (_, events) = self.install(after);
        removed.content.release(self.inner.owner);
        removed.tab.release(self.inner.owner);
        for transition in transitions {
            self.retain(transition.publish().map(drop));
        }
        self.inner.page_policy.borrow_mut().remove(&id);
        deliver(events);
        // gtk_notebook_real_remove switches to the next page (unless the notebook is being
        // destroyed), then the later pages notify position before page-removed.
        if let Some(next) = next.filter(|_| !self.widget().is_in_destruction()) {
            self.retain(self.set_current(next));
            if focus_in_page {
                self.retain(self.restore_page_focus(next));
            }
        }
        let after = self.snapshot();
        self.notify_positions(&after, index);
        self.publish(NotebookChangeKind::Removed(id), before, after, Vec::new());
        Ok(removed)
    }

    /// Move to a final index (negative or oversized selects last), child-notify position over
    /// the moved range, then emit page-reordered, as gtk_notebook_reorder_child does.
    pub fn reorder_page(&self, id: NotebookPageId, position: i32) -> Result<(), NotebookError> {
        match self.move_page(id, position)? {
            Some((from, to)) => self.finish_reorder(id, from, to),
            None => Ok(()),
        }
    }

    /// Commit a move without the page-reordered event; returns the old and new indices.
    fn move_page(
        &self,
        id: NotebookPageId,
        position: i32,
    ) -> Result<Option<(usize, usize)>, NotebookError> {
        self.live()?;
        let before = self.snapshot();
        let index = self.index(&before, id)?;
        let target = clamp_position(position, before.pages.len() - 1);
        if index == target {
            return Ok(None);
        }
        let mut after = (*before).clone();
        let page = after.pages.remove(index);
        after.pages.insert(target, page);
        let deferred = self.inner.defer_reorder_event.replace(true);
        self.commit(NotebookChangeKind::Reordered(id), before, after);
        self.inner.defer_reorder_event.set(deferred);
        Ok(Some((index, target)))
    }

    fn finish_reorder(
        &self,
        id: NotebookPageId,
        from: usize,
        to: usize,
    ) -> Result<(), NotebookError> {
        let snapshot = self.snapshot();
        let end = from.max(to).min(snapshot.pages.len().saturating_sub(1));
        let moved: Vec<WidgetState> = snapshot.pages[from.min(to).min(end)..=end]
            .iter()
            .map(|page| page.content.widget.clone())
            .collect();
        let page = snapshot.pages.iter().find(|page| page.id == id);
        let frozen = page.map(|page| page.content.widget.clone());
        if let Some(widget) = &frozen {
            widget.freeze_child_notify();
        }
        let notified = moved
            .iter()
            .try_for_each(|widget| widget.child_notify("position"));
        if let Some(widget) = &frozen {
            widget.thaw_child_notify()?;
        }
        notified?;
        self.emit_page_event(NotebookPageEventKind::Reordered, &self.snapshot(), id);
        Ok(())
    }

    /// Emit switch-page, then run the class handler; hidden content is not selected.
    pub fn set_current(&self, id: NotebookPageId) -> Result<(), NotebookError> {
        self.live()?;
        let snapshot = self.snapshot();
        let index = self.index(&snapshot, id)?;
        if snapshot.current == Some(id) {
            return Ok(());
        }
        let request = NotebookSwitchRequest {
            page: snapshot.pages[index].content.object.clone(),
            id,
            index,
        };
        self.inner.switch_requested.emit(&request);
        self.inner.class.switch_page(self, &request)
    }

    pub fn switch_page_default(&self, id: NotebookPageId) -> Result<(), NotebookError> {
        self.live()?;
        let before = self.snapshot();
        let index = self.index(&before, id)?;
        if before.current == Some(id) || !before.pages[index].content.widget.is_visible() {
            return Ok(());
        }
        let focus_in_page = self.remember_page_focus(&before)?;
        let mut after = (*before).clone();
        after.current = Some(id);
        after.first_tab = None;
        let (after, events) = self.install(after);
        deliver(events);
        // Map the replacement before uncovering the notebook background.
        let previous = before.current.and_then(|old| before.pages.iter().find(|p| p.id == old));
        let switched = std::iter::once(&before.pages[index]).chain(previous);
        for page in switched {
            self.retain(page.content.widget.finish_child_visibility());
        }
        if focus_in_page {
            self.retain(self.restore_page_focus(id));
        }
        self.publish(NotebookChangeKind::Current, before, after, Vec::new());
        Ok(())
    }

    /// Every negative index means last. Nonexistent positive indices are no-ops.
    pub fn set_current_page(&self, index: i32) -> Result<(), NotebookError> {
        self.live()?;
        let switched = match self.nth_page(index) {
            Some(page) => self.set_current(page.id),
            None => Ok(()),
        };
        // gtk_notebook_set_current_page notifies "page" after any switch, even when the index
        // names no page or the current one.
        let before = page_index_value(self.snapshot().current_page());
        self.notify(
            NotebookProperty::Page,
            NotebookPropertyValue::Page(before),
            NotebookPropertyValue::Page(before),
        );
        switched
    }

    pub fn next_page(&self) -> Result<(), NotebookError> {
        self.step_current(true)
    }

    pub fn prev_page(&self) -> Result<(), NotebookError> {
        self.step_current(false)
    }

    fn step_current(&self, forward: bool) -> Result<(), NotebookError> {
        self.live()?;
        let snapshot = self.snapshot();
        let Some(index) = snapshot.current_page() else {
            return Ok(());
        };
        let visible = |page: &&NotebookPageSnapshot| page.content.widget.is_visible();
        let page = if forward {
            snapshot.pages[index + 1..].iter().find(visible)
        } else {
            snapshot.pages[..index].iter().rev().find(visible)
        };
        match page {
            Some(page) => self.set_current(page.id),
            None => Ok(()),
        }
    }

    /// Retain the currently admitted concrete tab body.
    pub fn tab_label(&self, id: NotebookPageId) -> Result<OwnedWidget, NotebookError> {
        let snapshot = self.snapshot();
        Ok(snapshot.pages[self.index(&snapshot, id)?]
            .tab
            .object
            .clone())
    }

    /// The application tab label, or None while the automatic "Page N" label is shown.
    pub fn get_tab_label(&self, id: NotebookPageId) -> Result<Option<OwnedWidget>, NotebookError> {
        let label = self.tab_label(id)?;
        let automatic = self.with_policy(id, |policy| policy.automatic_tab)?;
        Ok((!automatic).then_some(label))
    }

    /// Replace the tab admission atomically, returning the previous body.
    pub fn set_tab_label(
        &self,
        id: NotebookPageId,
        label: impl Into<NotebookTabLabel>,
    ) -> Result<OwnedWidget, NotebookError> {
        self.live()?;
        let before = self.snapshot();
        let index = self.index(&before, id)?;
        let (object, automatic) = match label.into() {
            NotebookTabLabel::Widget(object) => (object, false),
            NotebookTabLabel::Automatic => (automatic_label(index)?, true),
        };
        let old = before.pages[index].tab.clone();
        if old.object.shares_object_with(&object) {
            self.set_automatic_tab(id, automatic);
            return Ok(old.object);
        }
        let tab = self.adopt(&object, BodyKey::Page(id, NotebookSlot::Tab))?;
        self.set_automatic_tab(id, automatic);
        let mut after = (*before).clone();
        after.pages[index].tab = tab;
        let (after, events) = self.install(after);
        old.release(self.inner.owner);
        self.publish(NotebookChangeKind::TabLabel(id), before, after, events);
        self.notify_page_property(id, "tab-label")?;
        Ok(old.object)
    }

    fn set_automatic_tab(&self, id: NotebookPageId, automatic: bool) {
        self.inner
            .page_policy
            .borrow_mut()
            .entry(id)
            .or_default()
            .automatic_tab = automatic;
    }

    pub fn tab_label_text(&self, id: NotebookPageId) -> Result<Option<String>, NotebookError> {
        Ok(self
            .get_tab_label(id)?
            .as_ref()
            .and_then(|label| label.downcast_ref::<Label>().map(Label::text)))
    }

    pub fn set_tab_label_text<'a>(
        &self,
        id: NotebookPageId,
        text: impl Into<Option<&'a str>>,
    ) -> Result<(), NotebookError> {
        let label = text.into().map(|text| OwnedWidget::new(Label::new(text)));
        self.set_tab_label(id, label.as_ref()).map(drop)
    }

    /// Store expand/fill packing used by the tab viewport allocation.
    pub fn set_tab_packing(
        &self,
        id: NotebookPageId,
        expand: bool,
        fill: bool,
    ) -> Result<(), NotebookError> {
        self.live()?;
        let before = self.snapshot();
        let index = self.index(&before, id)?;
        if before.pages[index].tab_expand == expand && before.pages[index].tab_fill == fill {
            return Ok(());
        }
        let mut after = (*before).clone();
        after.pages[index].tab_expand = expand;
        after.pages[index].tab_fill = fill;
        self.commit(NotebookChangeKind::TabPacking(id), before, after);
        Ok(())
    }

    fn property(
        &self,
        update: impl FnOnce(&mut NotebookSnapshot) -> bool,
    ) -> Result<(), NotebookError> {
        self.live()?;
        let before = self.snapshot();
        let mut after = (*before).clone();
        if update(&mut after) {
            self.commit(NotebookChangeKind::Properties, before, after);
        }
        Ok(())
    }

    fn set_field<T: Copy + PartialEq>(
        &self,
        value: T,
        field: fn(&mut NotebookSnapshot) -> &mut T,
    ) -> Result<(), NotebookError> {
        self.property(|after| {
            let slot = field(after);
            let changed = *slot != value;
            *slot = value;
            changed
        })
    }

    /// Gate all tab admissions while preserving application public-visible flags.
    pub fn set_show_tabs(&self, value: bool) -> Result<(), NotebookError> {
        self.set_field(value, |snapshot| &mut snapshot.show_tabs)
    }

    /// Toggle the frame style class, then commit the property.
    pub fn set_show_border(&self, value: bool) -> Result<(), NotebookError> {
        self.live()?;
        if self.show_border() == value {
            return Ok(());
        }
        let context = self.widget().get_style_context().map_err(rejected)?;
        if value {
            context.add_class("frame").map_err(rejected)?;
        } else {
            context.remove_class("frame");
        }
        self.set_field(value, |snapshot| &mut snapshot.show_border)
    }

    pub fn set_scrollable(&self, value: bool) -> Result<(), NotebookError> {
        if self.get_scrollable() != value {
            self.inner.scroll_origin.set(None);
        }
        self.property(|after| {
            let changed = after.scrollable != value;
            after.scrollable = value;
            after.first_tab = None;
            changed
        })
    }

    /// Move the first shown tab by one visible tab in the scrollable viewport.
    pub fn scroll_tabs(&self, forward: bool) -> Result<(), NotebookError> {
        self.widget().ensure_interactive()?;
        let before = self.snapshot();
        if !before.scrollable || !before.show_tabs {
            return Ok(());
        }
        let tabs: Vec<_> = before
            .pages
            .iter()
            .filter(|page| page.content.visible && page.tab.visible)
            .map(|page| page.id)
            .collect();
        let index = before
            .first_tab
            .or(self.inner.scroll_origin.get())
            .or(before.current)
            .and_then(|id| tabs.iter().position(|candidate| *candidate == id))
            .unwrap_or(0);
        let next = if forward {
            Some(index + 1).filter(|index| *index < tabs.len())
        } else {
            index.checked_sub(1)
        };
        let Some(next) = next else {
            return Ok(());
        };
        self.property(|after| {
            after.first_tab = Some(tabs[next]);
            true
        })
    }

    pub fn set_tab_position(&self, value: NotebookTabPosition) -> Result<(), NotebookError> {
        self.set_field(value, |snapshot| &mut snapshot.tab_position)
    }

    /// Set the layout direction (the class follows widget direction changes); horizontal tab
    /// order reverses in RTL.
    pub fn set_direction(&self, value: WidgetLayoutDirection) -> Result<(), NotebookError> {
        self.set_field(value, |snapshot| &mut snapshot.direction)
    }

    /// Set the separate container border inset.
    pub fn set_border_width(&self, value: u16) -> Result<(), NotebookError> {
        self.set_field(value, |snapshot| &mut snapshot.border_width)
    }

    /// Re-read body state; a hidden current page yields to an adjacent visible one, and a newly
    /// visible content is selected when no visible page is current.
    fn observe(&self, child: Option<(NotebookPageId, NotebookSlot)>) {
        let before = self.snapshot();
        if before.destroyed || self.widget().is_destroyed() {
            return;
        }
        let mut after = (*before).clone();
        after.refresh();
        if let Some(index) = after.current_page() {
            if !after.pages[index].content.visible {
                if let Some(next) = after.adjacent_visible(index) {
                    after.current = Some(next);
                }
            }
        }
        if !after.selected().is_some_and(|page| page.content.visible) {
            if let Some((id, NotebookSlot::Content)) = child {
                if after
                    .pages
                    .iter()
                    .any(|page| page.id == id && page.content.visible)
                {
                    after.current = Some(id);
                }
            }
        }
        let kind = child.map_or(NotebookChangeKind::BaseState, |(id, slot)| {
            NotebookChangeKind::ChildState(id, slot)
        });
        self.commit(kind, before, after);
    }

    fn destroy_pages(&self) {
        let before = self.snapshot();
        if before.destroyed {
            return;
        }
        let mut after = (*before).clone();
        after.pages.clear();
        after.actions = [None, None];
        after.current = None;
        after.destroyed = true;
        let after = Arc::new(after);
        self.inner.snapshot.replace(after.clone());
        for body in before.bodies() {
            body.release(self.inner.owner);
        }
        self.stop_scrolling();
        self.inner.pointer.take();
        self.inner.tab_drag.take();
        if let Some(popup) = self.inner.popup.take() {
            retire_popup(popup);
        }
        self.inner.page_policy.take();
        for body in before.bodies() {
            body.widget.destroy();
        }
        self.publish(NotebookChangeKind::Destroyed, before, after, Vec::new());
        // As GObject dispose: the GTK signals lose every handler, pending ones included.
        self.inner.page_events.disconnect_all();
        self.inner.switch_requested.disconnect_all();
        self.inner.action_requested.disconnect_all();
        self.inner.create_window.disconnect_all();
    }

    /// Invalidate caller style/measurement inputs not observable through WidgetState.
    pub fn invalidate_layout(&self) -> Result<(), NotebookError> {
        self.live()?;
        let before = self.snapshot();
        let after = (*before).clone();
        self.commit(NotebookChangeKind::Invalidated, before, after);
        Ok(())
    }

    pub fn connect_changed(&self, callback: impl Fn(&NotebookChange) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.inner.changed.disconnect(handler)
    }

    /// Capture admissions for one measure/allocate pass. Font, theme and provider changes outside
    /// WidgetState require invalidate_layout or a new capture.
    pub fn capture_layout(&self) -> Result<NotebookLayoutCapture, NotebookError> {
        self.live()?;
        let mut snapshot = (*self.snapshot()).clone();
        snapshot.refresh();
        let widgets: Vec<WidgetState> = snapshot
            .pages
            .iter()
            .flat_map(|page| [page.content.widget.clone(), page.tab.widget.clone()])
            .collect();
        // A capture inside a destroyed ancestry still lays out; its report is never current.
        let guard = crate::widget_object::WidgetCapture::new(&self.widget(), &widgets, ()).ok();
        if let Some(guard) = &guard {
            let weak = self.downgrade();
            guard.connect_source(|latch| {
                let handler = self.connect_changed(move |_| latch());
                Box::new(move || {
                    if let Some(notebook) = weak.upgrade() {
                        notebook.disconnect_changed(handler);
                    }
                })
            });
        }
        Ok(NotebookLayoutCapture {
            snapshot: Arc::new(snapshot),
            boxes: self.gadget_boxes()?,
            origin: self.inner.scroll_origin.get(),
            drag: self.drag_position(),
            drawable: self.widget().is_effectively_visible(),
            guard,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NotebookProperty {
    Page,
    ShowTabs,
    ShowBorder,
    Scrollable,
    TabPosition,
    GroupName,
    EnablePopup,
}

impl NotebookProperty {
    /// The GObject property name its widget notify carries.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Page => "page",
            Self::ShowTabs => "show-tabs",
            Self::ShowBorder => "show-border",
            Self::Scrollable => "scrollable",
            Self::TabPosition => "tab-pos",
            Self::GroupName => "group-name",
            Self::EnablePopup => "enable-popup",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NotebookPropertyValue {
    Page(i32),
    Boolean(bool),
    TabPosition(NotebookTabPosition),
    Text(Option<String>),
}

/// Properties stored in NotebookSnapshot, notified in this order after each commit.
const SNAPSHOT_PROPERTIES: [NotebookProperty; 5] = [
    NotebookProperty::Page,
    NotebookProperty::ShowTabs,
    NotebookProperty::ShowBorder,
    NotebookProperty::Scrollable,
    NotebookProperty::TabPosition,
];

fn snapshot_property(
    snapshot: &NotebookSnapshot,
    property: NotebookProperty,
) -> NotebookPropertyValue {
    match property {
        NotebookProperty::Page => {
            NotebookPropertyValue::Page(page_index_value(snapshot.current_page()))
        }
        NotebookProperty::ShowTabs => NotebookPropertyValue::Boolean(snapshot.show_tabs),
        NotebookProperty::ShowBorder => NotebookPropertyValue::Boolean(snapshot.show_border),
        NotebookProperty::Scrollable => NotebookPropertyValue::Boolean(snapshot.scrollable),
        NotebookProperty::TabPosition => NotebookPropertyValue::TabPosition(snapshot.tab_position),
        NotebookProperty::GroupName | NotebookProperty::EnablePopup => {
            unreachable!("owner property outside NotebookSnapshot")
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NotebookPropertyChange {
    pub property: NotebookProperty,
    pub before: NotebookPropertyValue,
    pub after: NotebookPropertyValue,
}

#[derive(Clone)]
pub struct NotebookSwitchRequest {
    pub page: OwnedWidget,
    pub id: NotebookPageId,
    pub index: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NotebookPageEventKind {
    Added,
    Removed,
    Reordered,
}

#[derive(Clone)]
pub struct NotebookPageEvent {
    pub kind: NotebookPageEventKind,
    pub id: NotebookPageId,
    pub page: OwnedWidget,
    pub index: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NotebookAction {
    ChangeCurrentPage(i32),
    FocusTab { last: bool },
    SelectPage { move_focus: bool },
    ReorderTab { forward: bool, to_end: bool },
    MoveFocusOut(WidgetFocusDirection),
}

/// GtkNotebookClass virtual methods; defaults call the matching *_default method.
pub trait NotebookClass {
    fn insert_page(
        &self,
        notebook: &Notebook,
        content: &OwnedWidget,
        tab: &OwnedWidget,
        position: i32,
    ) -> Result<NotebookPageId, NotebookError> {
        notebook.insert_page_default(content, tab, position)
    }

    fn switch_page(
        &self,
        notebook: &Notebook,
        request: &NotebookSwitchRequest,
    ) -> Result<(), NotebookError> {
        notebook.switch_page_default(request.id)
    }

    fn page_added(
        &self,
        _notebook: &Notebook,
        _event: &NotebookPageEvent,
    ) -> Result<(), NotebookError> {
        Ok(())
    }

    fn page_removed(
        &self,
        _notebook: &Notebook,
        _event: &NotebookPageEvent,
    ) -> Result<(), NotebookError> {
        Ok(())
    }

    fn page_reordered(
        &self,
        _notebook: &Notebook,
        _event: &NotebookPageEvent,
    ) -> Result<(), NotebookError> {
        Ok(())
    }

    fn create_window(
        &self,
        _notebook: &Notebook,
        _request: &NotebookCreateWindowRequest,
    ) -> Result<Option<Notebook>, NotebookError> {
        Ok(None)
    }

    fn change_current_page(&self, notebook: &Notebook, offset: i32) -> Result<bool, NotebookError> {
        notebook.change_current_page_default(offset)
    }

    fn focus_tab(&self, notebook: &Notebook, last: bool) -> Result<bool, NotebookError> {
        notebook.focus_tab_default(last)
    }

    fn select_page(&self, notebook: &Notebook, move_focus: bool) -> Result<bool, NotebookError> {
        notebook.select_page_default(move_focus)
    }

    fn move_focus_out(
        &self,
        notebook: &Notebook,
        direction: WidgetFocusDirection,
    ) -> Result<(), NotebookError> {
        notebook.move_focus_out_default(direction)
    }

    fn reorder_tab(
        &self,
        notebook: &Notebook,
        forward: bool,
        to_end: bool,
    ) -> Result<bool, NotebookError> {
        notebook.reorder_tab_default(forward, to_end)
    }
}

struct DefaultNotebookClass;

impl NotebookClass for DefaultNotebookClass {}

impl Notebook {
    fn notify(
        &self,
        property: NotebookProperty,
        before: NotebookPropertyValue,
        after: NotebookPropertyValue,
    ) {
        self.widget().notify_property(property.name());
        self.inner.property_events.emit(&NotebookPropertyChange {
            property,
            before,
            after,
        });
    }

    /// Page signals and class hooks, then notify for each changed property.
    fn publish_contracts(&self, change: &NotebookChange) {
        match change.kind {
            NotebookChangeKind::Added(id) => {
                self.emit_page_event(NotebookPageEventKind::Added, &change.after, id)
            }
            NotebookChangeKind::Reordered(id) if !self.inner.defer_reorder_event.get() => {
                self.emit_page_event(NotebookPageEventKind::Reordered, &change.after, id)
            }
            NotebookChangeKind::Removed(id) => {
                self.emit_page_event(NotebookPageEventKind::Removed, &change.before, id)
            }
            _ => {}
        }
        // GTK notifies "page" from its switch path only: an index shifted by insertion,
        // removal or reordering, or the pages dropped at destroy, notify nothing.
        let switched = matches!(
            change.kind,
            NotebookChangeKind::Current
                | NotebookChangeKind::BaseState
                | NotebookChangeKind::ChildState(..)
        ) && change.before.current != change.after.current;
        for property in SNAPSHOT_PROPERTIES {
            if property == NotebookProperty::Page && !switched {
                continue;
            }
            let before = snapshot_property(&change.before, property);
            let after = snapshot_property(&change.after, property);
            if before != after {
                self.notify(property, before, after);
            }
        }
    }

    /// Emit a page signal for a page of the given snapshot, then run the class hook.
    fn emit_page_event(
        &self,
        kind: NotebookPageEventKind,
        snapshot: &NotebookSnapshot,
        id: NotebookPageId,
    ) {
        let Some(index) = snapshot.pages.iter().position(|page| page.id == id) else {
            return;
        };
        let event = NotebookPageEvent {
            kind,
            id,
            page: snapshot.pages[index].content.object.clone(),
            index,
        };
        self.inner.page_events.emit(&event);
        let class = &self.inner.class;
        self.retain(match event.kind {
            NotebookPageEventKind::Added => class.page_added(self, &event),
            NotebookPageEventKind::Removed => class.page_removed(self, &event),
            NotebookPageEventKind::Reordered => class.page_reordered(self, &event),
        });
    }

    pub fn property_value(&self, property: NotebookProperty) -> NotebookPropertyValue {
        match property {
            NotebookProperty::EnablePopup => NotebookPropertyValue::Boolean(self.popup_enabled()),
            NotebookProperty::GroupName => NotebookPropertyValue::Text(self.group_name()),
            _ => snapshot_property(&self.snapshot(), property),
        }
    }

    pub fn set_property_value(
        &self,
        property: NotebookProperty,
        value: NotebookPropertyValue,
    ) -> Result<(), NotebookError> {
        use NotebookProperty as P;
        use NotebookPropertyValue as V;
        match (property, value) {
            (P::Page, V::Page(value)) => {
                // g_object_set freezes notify: the switch's and the setter's "page" merge.
                let freeze = self.widget().freeze_notify();
                let result = self.set_current_page(value);
                freeze.finish();
                result
            }
            (P::ShowTabs, V::Boolean(value)) => self.set_show_tabs(value),
            (P::ShowBorder, V::Boolean(value)) => self.set_show_border(value),
            (P::Scrollable, V::Boolean(value)) => self.set_scrollable(value),
            (P::TabPosition, V::TabPosition(value)) => self.set_tab_position(value),
            (P::EnablePopup, V::Boolean(true)) => self.popup_enable(),
            (P::EnablePopup, V::Boolean(false)) => self.popup_disable(),
            (P::GroupName, V::Text(value)) => self.set_group_name(value.as_deref()),
            _ => Err(NotebookError::InvalidProperty),
        }
    }

    pub fn connect_property_changed(
        &self,
        callback: impl Fn(&NotebookPropertyChange) + 'static,
    ) -> HandlerId {
        self.inner.property_events.connect(callback)
    }

    pub fn disconnect_property_changed(&self, handler: HandlerId) -> bool {
        self.inner.property_events.disconnect(handler)
    }

    pub fn connect_page_event(&self, callback: impl Fn(&NotebookPageEvent) + 'static) -> HandlerId {
        self.inner.page_events.connect(callback)
    }

    pub fn disconnect_page_event(&self, handler: HandlerId) -> bool {
        self.inner.page_events.disconnect(handler)
    }

    pub fn connect_switch_page(
        &self,
        callback: impl Fn(&NotebookSwitchRequest) + 'static,
    ) -> HandlerId {
        self.inner.switch_requested.connect(callback)
    }

    pub fn disconnect_switch_page(&self, handler: HandlerId) -> bool {
        self.inner.switch_requested.disconnect(handler)
    }

    pub fn connect_action(
        &self,
        callback: impl Fn(&NotebookAction) -> bool + 'static,
    ) -> HandlerId {
        self.inner.action_requested.connect(callback)
    }

    pub fn disconnect_action(&self, handler: HandlerId) -> bool {
        self.inner.action_requested.disconnect(handler)
    }

    pub fn activate_action(&self, action: NotebookAction) -> Result<bool, NotebookError> {
        self.live()?;
        // These RUN_LAST signals have no boolean accumulator: observers do not
        // suppress the class handler by returning true.
        self.inner.action_requested.emit_all(&action);
        let class = &self.inner.class;
        match action {
            NotebookAction::ChangeCurrentPage(offset) => class.change_current_page(self, offset),
            NotebookAction::FocusTab { last } => class.focus_tab(self, last),
            NotebookAction::SelectPage { move_focus } => class.select_page(self, move_focus),
            NotebookAction::ReorderTab { forward, to_end } => {
                class.reorder_tab(self, forward, to_end)
            }
            NotebookAction::MoveFocusOut(direction) => {
                class.move_focus_out(self, direction)?;
                Ok(false)
            }
        }
    }

    /// Indices of pages whose content is public-visible.
    fn visible_indices(snapshot: &NotebookSnapshot) -> Vec<usize> {
        snapshot
            .pages
            .iter()
            .enumerate()
            .filter(|(_, page)| page.content.widget.is_visible())
            .map(|(index, _)| index)
            .collect()
    }

    /// Cycle by offset through visible pages; with none, ring the error bell.
    pub fn change_current_page_default(&self, offset: i32) -> Result<bool, NotebookError> {
        self.live()?;
        let snapshot = self.snapshot();
        if !snapshot.show_tabs {
            return Ok(false);
        }
        let current = snapshot.current_page();
        let target = if offset == 0 {
            current
        } else {
            let visible = Self::visible_indices(&snapshot);
            (!visible.is_empty()).then(|| {
                let first = if offset > 0 {
                    current
                        .and_then(|current| visible.iter().position(|index| *index > current))
                        .unwrap_or(0)
                } else {
                    current
                        .and_then(|current| visible.iter().rposition(|index| *index < current))
                        .unwrap_or(visible.len() - 1)
                };
                let remaining = i64::from(offset) - i64::from(offset.signum());
                visible[(first as i64 + remaining).rem_euclid(visible.len() as i64) as usize]
            })
        };
        match target {
            Some(target) => self.set_current(snapshot.pages[target].id)?,
            None => {
                self.widget().request_error_bell().map_err(|error| {
                    NotebookError::ProviderRejected(format!("notebook page error bell: {error:?}"))
                })?;
            }
        }
        Ok(true)
    }

    fn focus_object(&self) -> Result<Option<OwnedWidget>, NotebookError> {
        Ok(self
            .widget()
            .containing_window()?
            .and_then(|window| window.get_focus()))
    }

    fn has_focus(&self) -> Result<bool, NotebookError> {
        Ok(self
            .focus_object()?
            .is_some_and(|object| object.widget_state().shares_state_with(&self.widget())))
    }

    pub fn focus_tab_default(&self, last: bool) -> Result<bool, NotebookError> {
        self.live()?;
        if !self.has_focus()? || !self.show_tabs() {
            return Ok(false);
        }
        let snapshot = self.snapshot();
        let visible = |page: &&NotebookPageSnapshot| page.content.widget.is_visible();
        let page = if last {
            snapshot.pages.iter().rev().find(visible)
        } else {
            snapshot.pages.iter().find(visible)
        };
        if let Some(page) = page {
            self.set_current(page.id)?;
        }
        Ok(true)
    }

    pub fn select_page_default(&self, move_focus: bool) -> Result<bool, NotebookError> {
        self.live()?;
        if !self.has_focus()? || !self.show_tabs() {
            return Ok(false);
        }
        let snapshot = self.snapshot();
        if let Some(page) = snapshot.selected() {
            self.set_current(page.id)?;
            if move_focus && self.snapshot().current == Some(page.id) {
                let direction = match snapshot.tab_position.effective(snapshot.direction) {
                    NotebookTabPosition::Top => WidgetFocusDirection::Down,
                    NotebookTabPosition::Bottom => WidgetFocusDirection::Up,
                    NotebookTabPosition::Left => WidgetFocusDirection::Right,
                    NotebookTabPosition::Right => WidgetFocusDirection::Left,
                };
                page.content.widget.child_focus(direction)?;
            }
        }
        Ok(true)
    }

    /// Move the focused reorderable current tab past one visible neighbour, or to an end.
    pub fn reorder_tab_default(&self, forward: bool, to_end: bool) -> Result<bool, NotebookError> {
        self.live()?;
        let snapshot = self.snapshot();
        if !self.has_focus()? || !snapshot.show_tabs {
            return Ok(false);
        }
        let Some(current) = snapshot.current else {
            return Ok(false);
        };
        if !self.tab_reorderable(current)? {
            return Ok(false);
        }
        let index = self.index(&snapshot, current)?;
        let visible = Self::visible_indices(&snapshot);
        let forward = forward
            != (snapshot.direction == WidgetLayoutDirection::RightToLeft
                && snapshot.tab_position.horizontal());
        let target = if forward {
            visible
                .iter()
                .copied()
                .filter(|candidate| *candidate > index)
                .nth(if to_end { visible.len() } else { 0 })
                .or_else(|| to_end.then(|| *visible.last().unwrap_or(&index)))
        } else {
            visible
                .iter()
                .rev()
                .copied()
                .filter(|candidate| *candidate < index)
                .nth(if to_end { visible.len() } else { 0 })
                .or_else(|| to_end.then(|| *visible.first().unwrap_or(&index)))
        };
        match target {
            Some(target) if target != index => {
                self.reorder_page(current, target as i32)?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    pub fn group_name(&self) -> Option<String> {
        self.inner.group_name.borrow().clone()
    }

    pub fn set_group_name(&self, name: Option<&str>) -> Result<(), NotebookError> {
        self.live()?;
        let after = name.map(str::to_owned);
        if *self.inner.group_name.borrow() == after {
            return Ok(());
        }
        let before = self.inner.group_name.replace(after.clone());
        self.notify(
            NotebookProperty::GroupName,
            NotebookPropertyValue::Text(before),
            NotebookPropertyValue::Text(after),
        );
        Ok(())
    }

    fn with_policy<T>(
        &self,
        id: NotebookPageId,
        read: impl FnOnce(&PagePolicy) -> T,
    ) -> Result<T, NotebookError> {
        self.index(&self.snapshot(), id)?;
        let policies = self.inner.page_policy.borrow();
        Ok(match policies.get(&id) {
            Some(policy) => read(policy),
            None => read(&PagePolicy::default()),
        })
    }

    fn page_policy(&self, id: NotebookPageId) -> PagePolicy {
        self.inner
            .page_policy
            .borrow()
            .get(&id)
            .cloned()
            .unwrap_or_default()
    }

    /// Update one boolean page policy and child-notify its property when it changes.
    fn set_page_flag(
        &self,
        id: NotebookPageId,
        property: &str,
        value: bool,
        flag: fn(&mut PagePolicy) -> &mut bool,
    ) -> Result<(), NotebookError> {
        self.live()?;
        let snapshot = self.snapshot();
        let page = &snapshot.pages[self.index(&snapshot, id)?];
        {
            let mut policies = self.inner.page_policy.borrow_mut();
            let slot = flag(policies.entry(id).or_default());
            if *slot == value {
                return Ok(());
            }
            *slot = value;
        }
        self.sync_nodes();
        page.content.widget.child_notify(property)?;
        Ok(())
    }

    pub fn tab_reorderable(&self, id: NotebookPageId) -> Result<bool, NotebookError> {
        self.with_policy(id, |policy| policy.reorderable)
    }

    pub fn set_tab_reorderable(
        &self,
        id: NotebookPageId,
        value: bool,
    ) -> Result<(), NotebookError> {
        self.set_page_flag(id, "reorderable", value, |policy| &mut policy.reorderable)
    }

    pub fn tab_detachable(&self, id: NotebookPageId) -> Result<bool, NotebookError> {
        self.with_policy(id, |policy| policy.detachable)
    }

    pub fn set_tab_detachable(&self, id: NotebookPageId, value: bool) -> Result<(), NotebookError> {
        self.set_page_flag(id, "detachable", value, |policy| &mut policy.detachable)
    }

    pub fn menu_label(&self, id: NotebookPageId) -> Result<Option<OwnedWidget>, NotebookError> {
        self.with_policy(id, |policy| policy.menu_label.clone())
    }

    pub fn menu_label_text(&self, id: NotebookPageId) -> Result<Option<String>, NotebookError> {
        Ok(self
            .menu_label(id)?
            .as_ref()
            .and_then(|object| object.downcast_ref::<Label>().map(Label::text)))
    }

    pub fn set_menu_label(
        &self,
        id: NotebookPageId,
        object: Option<&OwnedWidget>,
    ) -> Result<(), NotebookError> {
        self.live()?;
        if same_object(self.menu_label(id)?.as_ref(), object) {
            return Ok(());
        }
        if let Some(object) = object {
            self.validate_menu_label(object)?;
        }
        self.inner
            .page_policy
            .borrow_mut()
            .entry(id)
            .or_default()
            .menu_label = object.cloned();
        self.invalidate_layout()?;
        self.notify_page_property(id, "menu-label")
    }

    pub fn set_menu_label_text(
        &self,
        id: NotebookPageId,
        text: Option<&str>,
    ) -> Result<(), NotebookError> {
        let label = text.map(|text| OwnedWidget::new(Label::new(text)));
        self.set_menu_label(id, label.as_ref())?;
        self.notify_page_property(id, "menu-label")
    }

    fn validate_menu_label(&self, object: &OwnedWidget) -> Result<(), NotebookError> {
        let widget = object.widget_state();
        if widget.is_destroyed()
            || widget.has_container_parent()
            || widget.shares_state_with(&self.widget())
            || self.widget().is_ancestor(&widget)?
        {
            return Err(NotebookError::TransferDenied);
        }
        Ok(())
    }

    /// Child-notifies position for every page from index on, in page order.
    fn notify_positions(&self, snapshot: &NotebookSnapshot, index: usize) {
        for page in snapshot.pages.iter().skip(index) {
            self.retain(page.content.widget.child_notify("position"));
        }
    }

    fn notify_page_property(
        &self,
        id: NotebookPageId,
        property: &str,
    ) -> Result<(), NotebookError> {
        if let Some(page) = self.snapshot().pages.iter().find(|page| page.id == id) {
            page.content.widget.child_notify(property)?;
        }
        Ok(())
    }

    /// Explicit owning transfer uses the same group and detachable gate as DND. On insertion
    /// failure the pair is reinserted at its original index.
    pub fn transfer_page(
        &self,
        id: NotebookPageId,
        target: &Notebook,
        position: i32,
    ) -> Result<NotebookPageId, NotebookError> {
        self.live()?;
        target.live()?;
        if Rc::ptr_eq(&self.inner, &target.inner)
            || !self.tab_detachable(id)?
            || self.group_name().is_none()
            || self.group_name() != target.group_name()
        {
            return Err(NotebookError::TransferDenied);
        }
        let index = self.page_num(id)?;
        let policy = self.page_policy(id);
        let page = self.remove_page(id)?;
        match target.insert_page(&page.content.object, &page.tab.object, position) {
            Ok(new_id) => {
                target.inner.page_policy.borrow_mut().insert(new_id, policy);
                Ok(new_id)
            }
            Err(error) => {
                let _ = self.insert_page(&page.content.object, &page.tab.object, index as i32);
                Err(error)
            }
        }
    }

    fn update_automatic_labels(&self) -> Result<(), NotebookError> {
        if self.inner.renumbering.replace(true) {
            self.inner.renumber_again.set(true);
            return Ok(());
        }
        let result = self.renumber_labels();
        self.inner.renumbering.set(false);
        result
    }

    /// Number automatic tab labels and match tab visibility to content; reentrant commits
    /// restart the pass so the result follows the newest snapshot.
    fn renumber_labels(&self) -> Result<(), NotebookError> {
        loop {
            self.inner.renumber_again.set(false);
            let snapshot = self.snapshot();
            for (index, page) in snapshot.pages.iter().enumerate() {
                if self.inner.renumber_again.get() || self.widget().is_destroyed() {
                    break;
                }
                let automatic = self
                    .inner
                    .page_policy
                    .borrow()
                    .get(&page.id)
                    .is_some_and(|policy| policy.automatic_tab);
                if let Some(label) = page
                    .tab
                    .object
                    .downcast_ref::<Label>()
                    .filter(|_| automatic)
                {
                    label.set_text(automatic_text(index))?;
                }
                page.tab
                    .widget
                    .set_visible(snapshot.show_tabs && page.content.widget.is_visible())?;
            }
            if !self.inner.renumber_again.get() {
                return Ok(());
            }
        }
    }

    fn remember_page_focus(&self, snapshot: &NotebookSnapshot) -> Result<bool, NotebookError> {
        let Some(page) = snapshot.selected() else {
            return Ok(false);
        };
        let Some(focus) = self.focus_object()? else {
            return Ok(false);
        };
        if !within(&focus.widget_state(), &page.content.widget)? {
            return Ok(false);
        }
        self.inner
            .page_policy
            .borrow_mut()
            .entry(page.id)
            .or_default()
            .last_focus = Some(focus.downgrade());
        Ok(true)
    }

    /// Refocus the page's remembered widget, else its first focusable child, else the tabs.
    fn restore_page_focus(&self, id: NotebookPageId) -> Result<(), NotebookError> {
        let snapshot = self.snapshot();
        let page = &snapshot.pages[self.index(&snapshot, id)?];
        let previous = self
            .inner
            .page_policy
            .borrow()
            .get(&id)
            .and_then(|policy| policy.last_focus.as_ref())
            .and_then(WeakOwnedWidget::upgrade);
        if let Some(previous) = previous {
            let widget = previous.widget_state();
            if within(&widget, &page.content.widget)?
                && widget.ensure_interactive().is_ok()
                && widget.grab_focus()?
            {
                return Ok(());
            }
        }
        if !page
            .content
            .widget
            .child_focus(WidgetFocusDirection::TabForward)?
        {
            self.widget().grab_focus()?;
        }
        Ok(())
    }

    /// GTK's effective direction table: map a request onto header-relative movement.
    fn effective_focus_direction(&self, direction: WidgetFocusDirection) -> WidgetFocusDirection {
        use NotebookTabPosition as P;
        use WidgetFocusDirection::{Down, Left, Right, TabBackward, TabForward, Up};
        let rtl = self.direction() == WidgetLayoutDirection::RightToLeft;
        let directions = match (self.tab_position(), rtl) {
            (P::Left, false) | (P::Right, true) => [TabForward, TabBackward, Left, Right, Up, Down],
            (P::Right, false) | (P::Left, true) => [TabBackward, TabForward, Left, Right, Down, Up],
            (P::Top, false) => [TabForward, TabBackward, Up, Down, Left, Right],
            (P::Top, true) => [TabForward, TabBackward, Up, Down, Right, Left],
            (P::Bottom, false) => [TabBackward, TabForward, Down, Up, Left, Right],
            (P::Bottom, true) => [TabBackward, TabForward, Down, Up, Right, Left],
        };
        let index = match direction {
            TabForward => 0,
            TabBackward => 1,
            Up => 2,
            Down => 3,
            Left => 4,
            Right => 5,
        };
        directions[index]
    }

    /// Focus traversal across the leading action, tabs, current content and trailing action.
    pub fn focus(&self, direction: WidgetFocusDirection) -> Result<bool, NotebookError> {
        use WidgetFocusDirection as D;
        if self.inner.moving_focus_out.get() || self.widget().ensure_interactive().is_err() {
            return Ok(false);
        }
        let snapshot = self.snapshot();
        let effective = self.effective_focus_direction(direction);
        let (first, last) = if matches!(
            snapshot.tab_position,
            NotebookTabPosition::Top | NotebookTabPosition::Left
        ) {
            (0, 1)
        } else {
            (1, 0)
        };
        let focus = self.focus_object()?.map(|focus| focus.widget_state());
        let old_action = focus.as_ref().and_then(|focus| {
            snapshot.actions.iter().position(|body| {
                body.as_ref()
                    .is_some_and(|body| within(focus, &body.widget).unwrap_or(false))
            })
        });
        let old_content = match (focus.as_ref(), snapshot.selected()) {
            (Some(focus), Some(page)) => within(focus, &page.content.widget)?,
            _ => false,
        };
        let child = |direction| -> Result<bool, NotebookError> {
            match snapshot.selected() {
                Some(page) => Ok(page.content.widget.child_focus(direction)?),
                None => Ok(false),
            }
        };
        let action = |index: usize, direction| -> Result<bool, NotebookError> {
            match snapshot.actions[index]
                .as_ref()
                .filter(|body| body.widget.is_visible() && body.widget.is_child_visible())
            {
                Some(body) => Ok(body.widget.child_focus(direction)?),
                None => Ok(false),
            }
        };
        let tabs = || -> Result<bool, NotebookError> {
            if !snapshot.show_tabs || snapshot.current.is_none() {
                return Ok(false);
            }
            Ok(self.widget().grab_focus()?)
        };
        if let Some(index) = old_action {
            if let Some(body) = &snapshot.actions[index] {
                if body.widget.child_focus(direction)? {
                    return Ok(true);
                }
            }
            return match (index, effective) {
                (_, D::Down) => child(D::TabForward),
                (0, D::Right) | (1, D::Left) => tabs(),
                (0, D::TabForward) => {
                    if matches!(
                        snapshot.tab_position,
                        NotebookTabPosition::Right | NotebookTabPosition::Bottom
                    ) && child(direction)?
                    {
                        return Ok(true);
                    }
                    tabs()
                }
                (1, D::TabBackward) => {
                    if matches!(
                        snapshot.tab_position,
                        NotebookTabPosition::Top | NotebookTabPosition::Left
                    ) && child(direction)?
                    {
                        return Ok(true);
                    }
                    tabs()
                }
                _ => Ok(false),
            };
        }
        if old_content {
            if child(direction)? {
                return Ok(true);
            }
            return match effective {
                D::TabBackward | D::Up => tabs(),
                D::TabForward => action(last, direction),
                _ => Ok(false),
            };
        }
        if self.has_focus()? {
            return match effective {
                D::TabBackward => action(first, direction),
                D::TabForward => Ok(child(D::TabForward)? || action(last, direction)?),
                D::Down => child(D::TabForward),
                D::Left => self.change_current_page_default(-1),
                D::Right => self.change_current_page_default(1),
                _ => Ok(false),
            };
        }
        match effective {
            D::TabForward | D::Down => Ok(action(first, direction)?
                || tabs()?
                || action(last, direction)?
                || child(direction)?),
            D::TabBackward => Ok(action(last, direction)?
                || child(direction)?
                || tabs()?
                || action(first, direction)?
                || child(direction)?),
            _ => child(direction),
        }
    }

    pub fn move_focus_out_default(
        &self,
        direction: WidgetFocusDirection,
    ) -> Result<(), NotebookError> {
        self.live()?;
        let effective = self.effective_focus_direction(direction);
        let focus_in_page = self.remember_page_focus(&self.snapshot())?;
        if effective == WidgetFocusDirection::Up
            && focus_in_page
            && self.show_tabs()
            && self.widget().grab_focus()?
        {
            return Ok(());
        }
        if effective == WidgetFocusDirection::Down && self.has_focus()? {
            let content = self
                .snapshot()
                .selected()
                .map(|page| page.content.widget.clone());
            if let Some(content) = content {
                if content.child_focus(WidgetFocusDirection::TabForward)? {
                    return Ok(());
                }
            }
        }
        let Some(window) = self.widget().containing_window()? else {
            return Ok(());
        };
        if self.inner.moving_focus_out.replace(true) {
            return Ok(());
        }
        let moved = window.widget().move_focus(direction);
        self.inner.moving_focus_out.set(false);
        Ok(moved?)
    }

    // These two deprecated GTK3 border queries intentionally return zero.
    pub fn get_tab_hborder(&self) -> u16 {
        0
    }

    pub fn get_tab_vborder(&self) -> u16 {
        0
    }
}

#[derive(Clone)]
pub enum NotebookTabLabel {
    Automatic,
    Widget(OwnedWidget),
}

impl From<&OwnedWidget> for NotebookTabLabel {
    fn from(object: &OwnedWidget) -> Self {
        Self::Widget(object.clone())
    }
}

impl From<Option<&OwnedWidget>> for NotebookTabLabel {
    fn from(object: Option<&OwnedWidget>) -> Self {
        object.map_or(Self::Automatic, |object| Self::Widget(object.clone()))
    }
}

#[derive(Clone)]
struct PopupRow {
    item: MenuItem,
    automatic: Label,
}

struct Popup {
    menu: Menu,
    rows: BTreeMap<NotebookPageId, PopupRow>,
}

/// Unparent custom menu labels so callers can reuse them, then detach and destroy the menu.
fn retire_popup(popup: Popup) {
    for row in popup.rows.values() {
        let _ = row.item.button().set_child(None);
    }
    let _ = popup.menu.detach();
    let _ = popup.menu.popdown();
    popup.menu.widget().destroy();
}

impl Notebook {
    pub fn popup_enabled(&self) -> bool {
        self.inner.popup.borrow().is_some()
    }

    pub fn popup_menu(&self) -> Option<Menu> {
        self.inner
            .popup
            .borrow()
            .as_ref()
            .map(|popup| popup.menu.clone())
    }

    /// Build the page menu attached to this notebook; detaching it disables the popup.
    pub fn popup_enable(&self) -> Result<(), NotebookError> {
        self.live()?;
        if self.popup_enabled() {
            return Ok(());
        }
        let menu = Menu::new(&MenuEnvironment::default()).map_err(rejected)?;
        menu.widget()
            .get_style_context()
            .map_err(rejected)?
            .add_class("context-menu")
            .map_err(rejected)?;
        self.inner.popup.replace(Some(Popup {
            menu: menu.clone(),
            rows: BTreeMap::new(),
        }));
        let weak = self.downgrade();
        let attached = self.refresh_popup().and_then(|()| {
            menu.attach_to_widget(
                &self.widget(),
                Some(Rc::new(move |_| {
                    if let Some(owner) = weak.upgrade() {
                        owner.inner.popup.take();
                    }
                })),
            )
            .map_err(rejected)
        });
        if let Err(error) = attached {
            if let Some(popup) = self.inner.popup.take() {
                retire_popup(popup);
            }
            return Err(error);
        }
        self.notify(
            NotebookProperty::EnablePopup,
            NotebookPropertyValue::Boolean(false),
            NotebookPropertyValue::Boolean(true),
        );
        Ok(())
    }

    pub fn popup_disable(&self) -> Result<(), NotebookError> {
        self.live()?;
        let Some(popup) = self.inner.popup.take() else {
            return Ok(());
        };
        retire_popup(popup);
        self.notify(
            NotebookProperty::EnablePopup,
            NotebookPropertyValue::Boolean(true),
            NotebookPropertyValue::Boolean(false),
        );
        Ok(())
    }

    /// GTK gtk_notebook_popup_menu: present the page menu below the current tab label (else
    /// the notebook) through the menu's native popup binding, then select its first row.
    pub fn show_popup(&self) -> Result<Menu, NotebookError> {
        self.widget().ensure_interactive()?;
        self.refresh_popup()?;
        let menu = self.popup_menu().ok_or(NotebookError::InvalidProperty)?;
        let anchor = self
            .snapshot()
            .selected()
            .map(|page| page.tab.widget.clone())
            .filter(|label| label.is_drawable())
            .unwrap_or_else(|| self.widget());
        menu.popup_at_widget(&anchor, GdkGravity::SouthWest, GdkGravity::NorthWest)
            .map_err(rejected)?;
        menu.shell().select_first(false).map_err(rejected)?;
        Ok(menu)
    }

    /// Mirror pages into menu rows: drop removed pages, then label, show and order each row.
    fn refresh_popup(&self) -> Result<(), NotebookError> {
        let Some((menu, rows)) = self
            .inner
            .popup
            .borrow()
            .as_ref()
            .map(|popup| (popup.menu.clone(), popup.rows.clone()))
        else {
            return Ok(());
        };
        let snapshot = self.snapshot();
        for (id, row) in rows {
            if snapshot.pages.iter().any(|page| page.id == id) {
                continue;
            }
            row.item.button().set_child(None)?;
            if menu
                .shell()
                .items()
                .iter()
                .any(|item| item.id() == row.item.id())
            {
                menu.shell().remove(&row.item).map_err(rejected)?;
            }
            if let Some(popup) = self.inner.popup.borrow_mut().as_mut() {
                popup.rows.remove(&id);
            }
        }
        for (index, page) in snapshot.pages.iter().enumerate() {
            let existing = self
                .inner
                .popup
                .borrow()
                .as_ref()
                .and_then(|popup| popup.rows.get(&page.id).cloned());
            let row = match existing {
                Some(row) => row,
                None => self.add_popup_row(&menu, page.id)?,
            };
            let custom = self
                .inner
                .page_policy
                .borrow()
                .get(&page.id)
                .and_then(|policy| policy.menu_label.clone());
            let label = match custom {
                Some(custom) => custom,
                None => {
                    let text = page.tab.object.downcast_ref::<Label>().map(Label::text);
                    row.automatic.set_text(text.unwrap_or_default())?;
                    OwnedWidget::new(row.automatic.clone())
                }
            };
            let button = row.item.button();
            if !button
                .get_child()
                .is_some_and(|child| child.shares_object_with(&label))
            {
                button.set_child(Some(&label))?;
            }
            label.widget_state().show()?;
            row.item.widget().set_visible(page.content.visible)?;
            menu.reorder_child(&row.item, index as i32)
                .map_err(rejected)?;
        }
        Ok(())
    }

    fn add_popup_row(&self, menu: &Menu, id: NotebookPageId) -> Result<PopupRow, NotebookError> {
        let item = MenuItem::new().map_err(rejected)?;
        let weak = self.downgrade();
        item.connect_activate(move |_| {
            if let Some(owner) = weak.upgrade() {
                owner.retain(owner.set_current(id));
            }
        });
        let automatic = Label::new("");
        let alignment = crate::widget_layout::WidgetAlignment::Start;
        automatic
            .widget()
            .set_alignment(WidgetLayoutAxis::Horizontal, alignment)
            .map_err(rejected)?;
        let alignment = crate::widget_layout::WidgetAlignment::Center;
        automatic
            .widget()
            .set_alignment(WidgetLayoutAxis::Vertical, alignment)
            .map_err(rejected)?;
        automatic.widget().show()?;
        let row = PopupRow { item, automatic };
        if let Some(popup) = self.inner.popup.borrow_mut().as_mut() {
            popup.rows.insert(id, row.clone());
        }
        menu.shell().append(&row.item).map_err(rejected)?;
        Ok(row)
    }

    pub fn get_action_widget(&self, pack: WidgetBoxPack) -> Option<OwnedWidget> {
        self.snapshot().actions[action_index(pack)]
            .as_ref()
            .map(|body| body.object.clone())
    }

    /// Admit or clear a header action widget; it is child-visible only while tabs are shown.
    pub fn set_action_widget(
        &self,
        widget: Option<&OwnedWidget>,
        pack: WidgetBoxPack,
    ) -> Result<(), NotebookError> {
        self.live()?;
        let before = self.snapshot();
        let index = action_index(pack);
        let old = before.actions[index].clone();
        if same_object(old.as_ref().map(|body| &body.object), widget) {
            return Ok(());
        }
        let staged = widget
            .map(|object| self.adopt(object, BodyKey::Action(pack)))
            .transpose()?;
        let mut after = (*before).clone();
        after.actions[index] = staged;
        let (after, events) = self.install(after);
        if let Some(old) = &old {
            old.release(self.inner.owner);
        }
        self.publish(
            NotebookChangeKind::ActionWidget(pack),
            before,
            after,
            events,
        );
        Ok(())
    }
}

/// Explicit child request with base adjustments; providers run outside borrows. Tabs use the
/// source width-then-height minimum order.
#[derive(Clone)]
pub struct NotebookMeasureQuery {
    pub id: NotebookPageId,
    pub slot: NotebookSlot,
    pub object: WeakOwnedWidget,
    pub axis: WidgetLayoutAxis,
    pub for_size: Option<u32>,
    pub layout: WidgetLayoutProperties,
}

/// Plain page geometry. Every public-visible content receives the same stack content box,
/// including inactive pages; drawable marks the current page only.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NotebookPageAllocation {
    pub id: NotebookPageId,
    pub content: PixelRect,
    pub drawable: bool,
}

/// Tab node slot (its margin box) and the label allocation inside the tab content box. Fill
/// false centers the label minimum along the header.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NotebookTabAllocation {
    pub id: NotebookPageId,
    pub slot: PixelRect,
    pub label: PixelRect,
    pub selected: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NotebookActionAllocation {
    pub pack: WidgetBoxPack,
    pub bounds: PixelRect,
}

/// GTK arrow slot of a scrolling header: two before the tabs and two after them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NotebookArrow {
    LeftBefore,
    RightBefore,
    LeftAfter,
    RightAfter,
}

impl NotebookArrow {
    pub const ALL: [Self; NOTEBOOK_ARROW_COUNT] = [
        Self::LeftBefore,
        Self::RightBefore,
        Self::LeftAfter,
        Self::RightAfter,
    ];

    fn index(self) -> usize {
        match self {
            Self::LeftBefore => NOTEBOOK_ARROW_LEFT_BEFORE,
            Self::RightBefore => NOTEBOOK_ARROW_RIGHT_BEFORE,
            Self::LeftAfter => NOTEBOOK_ARROW_LEFT_AFTER,
            Self::RightAfter => NOTEBOOK_ARROW_RIGHT_AFTER,
        }
    }

    /// Left-pointing (up-pointing for vertical headers) arrows.
    pub fn points_left(self) -> bool {
        matches!(self, Self::LeftBefore | Self::LeftAfter)
    }

    pub fn before(self) -> bool {
        matches!(self, Self::LeftBefore | Self::RightBefore)
    }

    /// Whether activation steps to a later page; right-to-left horizontal headers swap sides.
    pub fn forward(self, rtl: bool) -> bool {
        self.points_left() == rtl
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NotebookScrollAllocation {
    pub arrow: NotebookArrow,
    pub bounds: PixelRect,
    pub sensitive: bool,
}

/// One CSS node box as GTK gadgets measure it: margin, then border plus padding per side, and
/// the content-box minimum size.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct NotebookGadgetBox {
    pub margin: crate::css::CssInsets,
    pub inner: crate::widget_paint::WidgetPaintPadding,
    pub min_width: u32,
    pub min_height: u32,
}

impl NotebookGadgetBox {
    fn from_style(style: &crate::css::CssComputedStyle) -> Self {
        let border = |width: f64| {
            if width.is_finite() && width > 0.0 {
                (width.round() as u32).min(MAX_PIXEL_COUNT)
            } else {
                0
            }
        };
        let widths = style.border_widths;
        let padding = style.padding;
        Self {
            margin: style.margin,
            inner: crate::widget_paint::WidgetPaintPadding {
                left: padding.left.saturating_add(border(widths.left)),
                top: padding.top.saturating_add(border(widths.top)),
                right: padding.right.saturating_add(border(widths.right)),
                bottom: padding.bottom.saturating_add(border(widths.bottom)),
            },
            min_width: style.minimum_width,
            min_height: style.minimum_height,
        }
    }

    /// Margin, border and padding across one axis.
    fn extra(&self, horizontal: bool) -> u32 {
        let (margin, inner) = (self.margin, self.inner);
        let total = if horizontal {
            margin.horizontal() + i64::from(inner.left) + i64::from(inner.right)
        } else {
            margin.vertical() + i64::from(inner.top) + i64::from(inner.bottom)
        };
        u32::try_from(total.max(0)).unwrap_or(u32::MAX)
    }

    /// Content extent raised to the CSS minimum, then wrapped in the box.
    fn wrap(&self, horizontal: bool, content: u32) -> Result<u32, NotebookError> {
        let minimum = if horizontal {
            self.min_width
        } else {
            self.min_height
        };
        add_extent(content.max(minimum), self.extra(horizontal))
    }

    fn wrap_size(&self, (width, height): (u32, u32)) -> Result<(u32, u32), NotebookError> {
        Ok((self.wrap(true, width)?, self.wrap(false, height)?))
    }

    /// Remove the given sides; undersized rectangles collapse to zero extent.
    fn shrink(
        rect: PixelRect,
        sides: crate::widget_paint::WidgetPaintPadding,
    ) -> Result<PixelRect, NotebookError> {
        let width = rect
            .width()
            .saturating_sub(sides.left.saturating_add(sides.right));
        let height = rect
            .height()
            .saturating_sub(sides.top.saturating_add(sides.bottom));
        Ok(PixelRect::new(
            add_coordinate(rect.x(), sides.left.min(rect.width()))?,
            add_coordinate(rect.y(), sides.top.min(rect.height()))?,
            width,
            height,
        )?)
    }

    /// The border box drawn for a node allocated at rect.
    pub fn border_box(&self, rect: PixelRect) -> Result<PixelRect, NotebookError> {
        Ok(self.margin.inner_box(rect)?)
    }

    /// The content box handed to a node's children.
    pub fn content_box(&self, rect: PixelRect) -> Result<PixelRect, NotebookError> {
        Self::shrink(self.margin.inner_box(rect)?, self.inner)
    }
}

/// Resolved CSS boxes of the notebook node and its header, tabs, stack, per-page tab and
/// arrow nodes. Arrows hold outer sizes of the steppers a scrollable notebook enables.
#[derive(Clone, Debug, Default)]
pub struct NotebookGadgetBoxes {
    pub notebook: NotebookGadgetBox,
    pub header: NotebookGadgetBox,
    pub tabs: NotebookGadgetBox,
    pub stack: NotebookGadgetBox,
    pub tab: BTreeMap<NotebookPageId, NotebookGadgetBox>,
    pub arrow_boxes: [NotebookGadgetBox; NOTEBOOK_ARROW_COUNT],
    pub arrows: [Option<(u32, u32)>; NOTEBOOK_ARROW_COUNT],
}

impl NotebookGadgetBoxes {
    fn tab_box(&self, id: NotebookPageId) -> NotebookGadgetBox {
        self.tab.get(&id).copied().unwrap_or_default()
    }
}

/// Resolved rectangles without widget or callback handles. Header, tabs and stack are node
/// margin boxes; content is the stack content box shared by the pages.
#[derive(Clone, Debug)]
pub struct NotebookGeometry {
    pub bounds: PixelRect,
    pub header: Option<PixelRect>,
    pub tabs_area: Option<PixelRect>,
    pub stack: PixelRect,
    pub content: PixelRect,
    pub pages: Vec<NotebookPageAllocation>,
    /// Header allocations in page order, with RTL physical positions resolved.
    pub tabs: Vec<NotebookTabAllocation>,
    pub actions: Vec<NotebookActionAllocation>,
    pub scroll_arrows: Vec<NotebookScrollAllocation>,
    pub boxes: NotebookGadgetBoxes,
    pub drawable: bool,
}

/// Admissions and CSS boxes captured for one measure/allocate pass. The scroll origin keeps
/// the first shown tab between passes and drag carries a reordering tab's pointer offset.
pub struct NotebookLayoutCapture {
    snapshot: Arc<NotebookSnapshot>,
    boxes: NotebookGadgetBoxes,
    origin: Option<NotebookPageId>,
    drag: Option<(NotebookPageId, i64)>,
    drawable: bool,
    guard: Option<crate::widget_object::WidgetCapture<()>>,
}

/// One tab request: the tab node margin-box size and its label minimum.
struct TabRequest {
    index: usize,
    width: u32,
    height: u32,
    label: (u32, u32),
}

impl TabRequest {
    fn along(&self, horizontal: bool) -> u32 {
        along(horizontal, (self.width, self.height))
    }
}

/// Tab, action and arrow requests plus the header margin-box size. Arrows exist only for a
/// scrollable header with tabs and raise just its cross extent.
struct HeaderRequests {
    tabs: Vec<TabRequest>,
    actions: [Option<(u32, u32)>; NOTEBOOK_ACTION_COUNT],
    arrows: Option<[Option<(u32, u32)>; NOTEBOOK_ARROW_COUNT]>,
    width: u32,
    height: u32,
    minimum_main: u32,
}

impl NotebookLayoutCapture {
    pub fn snapshot(&self) -> &NotebookSnapshot {
        &self.snapshot
    }

    pub fn boxes(&self) -> &NotebookGadgetBoxes {
        &self.boxes
    }

    fn query(
        &self,
        index: usize,
        slot: NotebookSlot,
        axis: WidgetLayoutAxis,
        for_size: Option<u32>,
        provider: &mut impl FnMut(&NotebookMeasureQuery) -> Result<RequestedSize, NotebookError>,
    ) -> Result<RequestedSize, NotebookError> {
        let page = &self.snapshot.pages[index];
        let body = page.body(slot);
        provider(&NotebookMeasureQuery {
            id: page.id,
            slot,
            object: body.object.downgrade(),
            axis,
            for_size,
            layout: body.layout,
        })
    }

    // gtk_notebook_measure_tabs plus the header box: tabs sum along the header, scrollable
    // headers admit one tab plus the enabled arrows as their minimum.
    fn header(
        &self,
        provider: &mut impl FnMut(&NotebookMeasureQuery) -> Result<RequestedSize, NotebookError>,
    ) -> Result<HeaderRequests, NotebookError> {
        let snapshot = &self.snapshot;
        let boxes = &self.boxes;
        let horizontal = snapshot.tab_position.horizontal();
        let mut tabs = Vec::new();
        let mut actions = [None; NOTEBOOK_ACTION_COUNT];
        if snapshot.show_tabs {
            for (index, page) in snapshot.pages.iter().enumerate() {
                if !page.content.visible || !page.tab.visible {
                    continue;
                }
                let axis = WidgetLayoutAxis::Horizontal;
                let width = self.query(index, NotebookSlot::Tab, axis, None, provider)?;
                let axis = WidgetLayoutAxis::Vertical;
                let height = self.query(
                    index,
                    NotebookSlot::Tab,
                    axis,
                    Some(width.minimum()),
                    provider,
                )?;
                let label = (width.minimum(), height.minimum());
                let (width, height) = boxes.tab_box(page.id).wrap_size(label)?;
                tabs.push(TabRequest {
                    index,
                    width,
                    height,
                    label,
                });
            }
            for (request, body) in actions.iter_mut().zip(&snapshot.actions) {
                let Some(body) = body.as_ref().filter(|body| body.visible) else {
                    continue;
                };
                let width = body
                    .widget
                    .preferred_axis(WidgetLayoutAxis::Horizontal, -1)
                    .map_err(rejected)?;
                let height = body
                    .widget
                    .preferred_axis(WidgetLayoutAxis::Vertical, width.minimum)
                    .map_err(rejected)?;
                *request = Some((pixels(width.minimum)?, pixels(height.minimum)?));
            }
        }
        let arrows = (snapshot.scrollable && !tabs.is_empty()).then_some(boxes.arrows);
        let strip = header_size(horizontal, tabs.iter().map(|tab| (tab.width, tab.height)))?;
        let (mut main, mut cross) = (along(horizontal, strip), along(!horizontal, strip));
        let mut minimum_main = main;
        if let Some(arrows) = arrows {
            let enabled = arrows.iter().flatten();
            let arrow_main = extent_sum(enabled.clone().map(|&arrow| along(horizontal, arrow)))?;
            for &arrow in enabled {
                cross = cross.max(along(!horizontal, arrow));
            }
            let single = tabs.iter().map(|tab| tab.along(horizontal)).max();
            minimum_main = add_extent(single.unwrap_or(0), arrow_main)?.min(main);
            main = main.max(minimum_main);
        }
        let wrap = |main: u32, cross: u32| -> Result<(u32, u32), NotebookError> {
            let tabs_main = boxes.tabs.wrap(horizontal, main)?;
            let tabs_cross = boxes.tabs.wrap(!horizontal, cross)?;
            let mut header_main = tabs_main;
            let mut header_cross = tabs_cross;
            for &action in actions.iter().flatten() {
                header_main = add_extent(header_main, along(horizontal, action))?;
                header_cross = header_cross.max(along(!horizontal, action));
            }
            Ok((
                boxes.header.wrap(horizontal, header_main)?,
                boxes.header.wrap(!horizontal, header_cross)?,
            ))
        };
        let (header_main, header_cross) = wrap(main, cross)?;
        let (minimum_main, _) = wrap(minimum_main, cross)?;
        let (width, height) = if horizontal {
            (header_main, header_cross)
        } else {
            (header_cross, header_main)
        };
        Ok(HeaderRequests {
            tabs,
            actions,
            arrows,
            width,
            height,
            minimum_main,
        })
    }

    /// GTK box gadget measure: the header and stack nodes stack across the header axis inside
    /// the notebook node, all wrapped in their CSS boxes and the container border.
    pub fn measure(
        &self,
        axis: WidgetLayoutAxis,
        for_size: Option<u32>,
        mut provider: impl FnMut(&NotebookMeasureQuery) -> Result<RequestedSize, NotebookError>,
    ) -> Result<RequestedSize, NotebookError> {
        let snapshot = &self.snapshot;
        let boxes = &self.boxes;
        let horizontal = snapshot.tab_position.horizontal();
        let measuring_width = matches!(axis, WidgetLayoutAxis::Horizontal);
        let header = self.header(&mut provider)?;
        let border = u32::from(snapshot.border_width) * BORDER_EDGES;
        let header_present = snapshot.show_tabs && !header.tabs.is_empty();
        let body_constraint = for_size.map(|size| {
            let opposite = !measuring_width;
            let mut size = size
                .saturating_sub(border)
                .saturating_sub(boxes.notebook.extra(opposite))
                .saturating_sub(boxes.stack.extra(opposite));
            if header_present && opposite != horizontal {
                size = size.saturating_sub(if horizontal {
                    header.height
                } else {
                    header.width
                });
            }
            size
        });
        let (mut minimum, mut natural) = (0, 0);
        for (index, page) in snapshot.pages.iter().enumerate() {
            if !page.content.visible {
                continue;
            }
            let request = self.query(
                index,
                NotebookSlot::Content,
                axis,
                body_constraint,
                &mut provider,
            )?;
            minimum = minimum.max(request.minimum());
            natural = natural.max(request.natural());
        }
        minimum = boxes.stack.wrap(measuring_width, minimum)?;
        natural = boxes.stack.wrap(measuring_width, natural)?;
        if header_present {
            if measuring_width == horizontal {
                minimum = minimum.max(header.minimum_main);
                natural = natural.max(if horizontal {
                    header.width
                } else {
                    header.height
                });
            } else {
                let cross = if horizontal {
                    header.height
                } else {
                    header.width
                };
                minimum = add_extent(minimum, cross)?;
                natural = add_extent(natural, cross)?;
            }
        }
        let finish = |value: u32| add_extent(boxes.notebook.wrap(measuring_width, value)?, border);
        Ok(RequestedSize::new(finish(minimum)?, finish(natural)?)?)
    }

    /// Allocate the node tree from resolved bounds. Overflowing scrollable headers show the
    /// enabled arrows and whole tabs around the selected one; undersized nodes are clipped.
    pub fn allocate(
        &self,
        bounds: PixelRect,
        mut provider: impl FnMut(&NotebookMeasureQuery) -> Result<RequestedSize, NotebookError>,
    ) -> Result<NotebookAllocationReport, NotebookError> {
        check_bounds(bounds)?;
        let snapshot = &self.snapshot;
        let boxes = &self.boxes;
        let border = u32::from(snapshot.border_width);
        let container = crate::widget_paint::WidgetPaintPadding {
            left: border,
            top: border,
            right: border,
            bottom: border,
        };
        let inside = NotebookGadgetBox::shrink(bounds, container)?;
        let main = boxes.notebook.content_box(inside)?;
        let horizontal = snapshot.tab_position.horizontal();
        let rtl = horizontal && snapshot.direction == WidgetLayoutDirection::RightToLeft;
        let header = self.header(&mut provider)?;
        let header_present = snapshot.show_tabs && !header.tabs.is_empty();
        let (header_rect, stack) = if header_present {
            let total = along_rect(!horizontal, main);
            let size = along(!horizontal, (header.width, header.height)).min(total);
            let leading = matches!(
                snapshot.tab_position.effective(snapshot.direction),
                NotebookTabPosition::Top | NotebookTabPosition::Left
            );
            let (header_offset, stack_offset) = if leading {
                (0, size)
            } else {
                (total - size, 0)
            };
            (
                Some(span(main, !horizontal, header_offset, size)?),
                span(main, !horizontal, stack_offset, total - size)?,
            )
        } else {
            (None, main)
        };
        let content = boxes.stack.content_box(stack)?;
        let pages = snapshot
            .pages
            .iter()
            .filter(|page| page.content.visible)
            .map(|page| NotebookPageAllocation {
                id: page.id,
                content,
                drawable: self.drawable && Some(page.id) == snapshot.current,
            })
            .collect();
        let mut tabs = Vec::new();
        let mut actions = Vec::new();
        let mut scroll_arrows = Vec::new();
        let mut tabs_area = None;
        if let Some(header_rect) = header_rect {
            let header_content = boxes.header.content_box(header_rect)?;
            let (area, action_allocations) =
                allocate_header_actions(header_content, horizontal, rtl, &header.actions)?;
            actions = action_allocations;
            tabs_area = Some(area);
            let mut strip = boxes.tabs.content_box(area)?;
            let mut available = along_rect(horizontal, strip);
            let mut admitted = header.tabs.as_slice();
            let total_required = extent_sum(admitted.iter().map(|tab| tab.along(horizontal)))?;
            if let Some(arrows) = header.arrows.filter(|_| total_required > available) {
                let extent = |slots: &[usize]| {
                    extent_sum(
                        slots
                            .iter()
                            .filter_map(|slot| arrows[*slot])
                            .map(|arrow| along(horizontal, arrow)),
                    )
                };
                let before = [NOTEBOOK_ARROW_LEFT_BEFORE, NOTEBOOK_ARROW_RIGHT_BEFORE];
                let after = [NOTEBOOK_ARROW_LEFT_AFTER, NOTEBOOK_ARROW_RIGHT_AFTER];
                let (before_extent, after_extent) = (extent(&before)?, extent(&after)?);
                let tab_extent = available.saturating_sub(add_extent(before_extent, after_extent)?);
                let (first, end) = self.viewport(&header.tabs, horizontal, tab_extent)?;
                admitted = &header.tabs[first..end];
                let mut offset = 0;
                let mut after_offset = available.saturating_sub(after_extent);
                for arrow in NotebookArrow::ALL {
                    let Some(request) = arrows[arrow.index()] else {
                        continue;
                    };
                    let size = along(horizontal, request).min(available);
                    let position = if arrow.before() {
                        &mut offset
                    } else {
                        &mut after_offset
                    };
                    let start = (*position).min(available - size);
                    scroll_arrows.push(NotebookScrollAllocation {
                        arrow,
                        bounds: span(strip, horizontal, start, size)?,
                        sensitive: snapshot.step_exists(arrow.forward(rtl)),
                    });
                    *position = position.saturating_add(size);
                }
                strip = span(strip, horizontal, before_extent.min(available), tab_extent)?;
                available = tab_extent;
            }
            let required = extent_sum(admitted.iter().map(|tab| tab.along(horizontal)))?;
            let mut remaining = available.saturating_sub(required);
            let mut expanded = admitted
                .iter()
                .filter(|tab| snapshot.pages[tab.index].tab_expand)
                .count() as u32;
            let mut offset = 0u32;
            for request in admitted {
                let page = &snapshot.pages[request.index];
                let minimum = request.along(horizontal);
                let extra = if page.tab_expand {
                    let extra = remaining / expanded;
                    remaining -= extra;
                    expanded -= 1;
                    extra
                } else {
                    0
                };
                let extent = add_extent(minimum, extra)?;
                let mut physical = if rtl {
                    i64::from(available) - i64::from(offset) - i64::from(extent)
                } else {
                    i64::from(offset)
                };
                if let Some((_, position)) = self.drag.filter(|(id, _)| *id == page.id) {
                    let start = position - along_origin(horizontal, strip);
                    let end = i64::from(available) - i64::from(extent);
                    physical = start.min(end).max(0);
                }
                let start = strip_origin(strip, horizontal, physical)?;
                let slot = span(start, horizontal, 0, extent)?;
                let tab_box = boxes.tab_box(page.id);
                let inner = tab_box.content_box(slot)?;
                let label = if page.tab_fill {
                    inner
                } else {
                    let label_along =
                        along(horizontal, request.label).min(along_rect(horizontal, inner));
                    let centered =
                        (along_rect(horizontal, inner) - label_along) / CENTERING_DIVISOR;
                    span(inner, horizontal, centered, label_along)?
                };
                tabs.push(NotebookTabAllocation {
                    id: page.id,
                    slot,
                    label,
                    selected: Some(page.id) == snapshot.current,
                });
                offset = add_extent(offset, extent)?;
            }
        }
        Ok(NotebookAllocationReport {
            guard: self.guard.clone(),
            geometry: Arc::new(NotebookGeometry {
                bounds,
                header: header_rect,
                tabs_area,
                stack,
                content,
                pages,
                tabs,
                actions,
                scroll_arrows,
                boxes: self.boxes.clone(),
                drawable: self.drawable,
            }),
            snapshot: self.snapshot.clone(),
        })
    }

    /// GTK gtk_notebook_calculate_shown_tabs: keep the first shown tab, move it so the selected
    /// tab is shown, and fill remaining space backwards once the last tab is shown.
    fn viewport(
        &self,
        tabs: &[TabRequest],
        horizontal: bool,
        tab_extent: u32,
    ) -> Result<(usize, usize), NotebookError> {
        let snapshot = &self.snapshot;
        let position = |id: Option<NotebookPageId>| {
            id.and_then(|id| {
                tabs.iter()
                    .position(|tab| snapshot.pages[tab.index].id == id)
            })
        };
        let current = position(snapshot.current);
        let mut first = position(snapshot.first_tab)
            .or(position(self.origin))
            .or(current)
            .unwrap_or(0);
        if let Some(current) = current.filter(|current| *current < first) {
            first = current;
        }
        let fit = |first: usize| -> Result<(usize, u32), NotebookError> {
            let (mut end, mut extent) = (first, 0);
            while end < tabs.len() {
                let next = tabs[end].along(horizontal);
                if next > tab_extent.saturating_sub(extent) && end > first {
                    break;
                }
                extent = add_extent(extent, next)?;
                end += 1;
            }
            Ok((end, extent))
        };
        let (mut end, mut extent) = fit(first)?;
        while current.is_some_and(|current| current >= end && first < current) {
            first += 1;
            (end, extent) = fit(first)?;
        }
        if end == tabs.len() {
            while first > 0 {
                let previous = tabs[first - 1].along(horizontal);
                if previous > tab_extent.saturating_sub(extent) {
                    break;
                }
                first -= 1;
                extent = add_extent(extent, previous)?;
            }
        }
        Ok((first, end))
    }
}

fn along(horizontal: bool, (width, height): (u32, u32)) -> u32 {
    if horizontal { width } else { height }
}

fn along_rect(horizontal: bool, rect: PixelRect) -> u32 {
    along(horizontal, (rect.width(), rect.height()))
}

fn along_origin(horizontal: bool, rect: PixelRect) -> i64 {
    if horizontal { rect.x() } else { rect.y() }
}

/// The strip moved to a signed offset along the header axis, keeping its cross extent.
fn strip_origin(
    strip: PixelRect,
    horizontal: bool,
    offset: i64,
) -> Result<PixelRect, NotebookError> {
    let start = along_origin(horizontal, strip)
        .checked_add(offset)
        .ok_or(NotebookError::ArithmeticOverflow)?;
    Ok(if horizontal {
        PixelRect::new(start, strip.y(), strip.width(), strip.height())?
    } else {
        PixelRect::new(strip.x(), start, strip.width(), strip.height())?
    })
}

/// Sub-rectangle at offset with extent along x (horizontal) or y, keeping the cross extent.
fn span(
    rect: PixelRect,
    horizontal: bool,
    offset: u32,
    extent: u32,
) -> Result<PixelRect, NotebookError> {
    Ok(if horizontal {
        PixelRect::new(
            add_coordinate(rect.x(), offset)?,
            rect.y(),
            extent,
            rect.height(),
        )?
    } else {
        PixelRect::new(
            rect.x(),
            add_coordinate(rect.y(), offset)?,
            rect.width(),
            extent,
        )?
    })
}

fn contains(rect: PixelRect, x: i64, y: i64) -> bool {
    x >= rect.x() && x < rect.right() && y >= rect.y() && y < rect.bottom()
}

fn pixels(value: i32) -> Result<u32, NotebookError> {
    u32::try_from(value).map_err(|_| NotebookError::ArithmeticOverflow)
}

fn add_extent(left: u32, right: u32) -> Result<u32, NotebookError> {
    left.checked_add(right)
        .filter(|extent| *extent <= MAX_PIXEL_COUNT)
        .ok_or(NotebookError::ArithmeticOverflow)
}

fn extent_sum(values: impl IntoIterator<Item = u32>) -> Result<u32, NotebookError> {
    values.into_iter().try_fold(0, add_extent)
}

fn add_coordinate(origin: i64, offset: u32) -> Result<i64, NotebookError> {
    origin
        .checked_add(i64::from(offset))
        .ok_or(NotebookError::ArithmeticOverflow)
}

fn check_bounds(bounds: PixelRect) -> Result<(), NotebookError> {
    if bounds.width() > MAX_PIXEL_COUNT
        || bounds.height() > MAX_PIXEL_COUNT
        || [bounds.x(), bounds.y(), bounds.right(), bounds.bottom()]
            .into_iter()
            .any(|value| i32::try_from(value).is_err())
    {
        Err(NotebookError::ArithmeticOverflow)
    } else {
        Ok(())
    }
}

fn gdk_rect(bounds: PixelRect) -> Result<GdkRectangle, NotebookError> {
    let convert = |value: i64| i32::try_from(value).map_err(|_| NotebookError::ArithmeticOverflow);
    Ok(GdkRectangle {
        x: convert(bounds.x())?,
        y: convert(bounds.y())?,
        width: convert(i64::from(bounds.width()))?,
        height: convert(i64::from(bounds.height()))?,
    })
}

/// Sum along the header axis with the cross extent as the maximum.
fn header_size(
    horizontal: bool,
    requests: impl IntoIterator<Item = (u32, u32)>,
) -> Result<(u32, u32), NotebookError> {
    requests
        .into_iter()
        .try_fold((0, 0), |(width, height), (next_width, next_height)| {
            Ok(if horizontal {
                (add_extent(width, next_width)?, height.max(next_height))
            } else {
                (width.max(next_width), add_extent(height, next_height)?)
            })
        })
}

/// Place start/end actions at the logical header ends and return the tabs node area.
fn allocate_header_actions(
    header: PixelRect,
    horizontal: bool,
    rtl: bool,
    requests: &[Option<(u32, u32)>; NOTEBOOK_ACTION_COUNT],
) -> Result<(PixelRect, Vec<NotebookActionAllocation>), NotebookError> {
    let available = along_rect(horizontal, header);
    let extents = requests
        .map(|request| request.map_or(0, |request| along(horizontal, request).min(available)));
    let tabs_extent = available.saturating_sub(extents[0].saturating_add(extents[1]));
    let leading = if rtl { extents[1] } else { extents[0] };
    let tabs = span(header, horizontal, leading.min(available), tabs_extent)?;
    let mut allocations = Vec::new();
    for (index, request) in requests.iter().enumerate() {
        if request.is_none() {
            continue;
        }
        let extent = extents[index];
        let offset = if (index == 0) != rtl {
            0
        } else {
            available - extent
        };
        allocations.push(NotebookActionAllocation {
            pack: ACTION_PACKS[index],
            bounds: span(header, horizontal, offset, extent)?,
        });
    }
    Ok((tabs, allocations))
}

/// Allocation result: geometry plus the captured admissions used for hit testing and dispatch.
pub struct NotebookAllocationReport {
    geometry: Arc<NotebookGeometry>,
    snapshot: Arc<NotebookSnapshot>,
    guard: Option<crate::widget_object::WidgetCapture<()>>,
}

pub enum NotebookPointerOutcome {
    Unhandled,
    Selected,
    Popup(Menu),
}

impl NotebookAllocationReport {
    pub fn geometry(&self) -> &NotebookGeometry {
        &self.geometry
    }

    pub fn owned_geometry(&self) -> Arc<NotebookGeometry> {
        self.geometry.clone()
    }

    /// Ok while the report still describes this exact notebook: no notebook, page or tab
    /// change since its capture (reverted ones included) and the same ancestry.
    pub fn check_current(&self, owner: &Notebook) -> Result<(), NotebookError> {
        let expired = crate::widget_object::WidgetAncestryError::Expired;
        let guard = self.guard.as_ref().ok_or(NotebookError::Stale(expired))?;
        guard.check(&owner.widget()).map_err(NotebookError::Stale)
    }

    /// tab_at, admitted only while the report is current.
    pub fn current_tab_at(
        &self,
        owner: &Notebook,
        x: i64,
        y: i64,
    ) -> Result<Option<NotebookPageId>, NotebookError> {
        self.check_current(owner)?;
        self.tab_at(owner, x, y)
    }

    /// activate_tab, admitted only while the report is current.
    pub fn activate_current_tab(
        &self,
        owner: &Notebook,
        x: i64,
        y: i64,
    ) -> Result<Option<NotebookPageId>, NotebookError> {
        self.check_current(owner)?;
        self.activate_tab(owner, x, y)
    }

    /// Pick an effectively interactive tab in its half-open slot.
    pub fn tab_at(
        &self,
        owner: &Notebook,
        x: i64,
        y: i64,
    ) -> Result<Option<NotebookPageId>, NotebookError> {
        owner.widget().ensure_interactive()?;
        let Some(tab) = self.geometry.tab_at(x, y) else {
            return Ok(None);
        };
        if let Some(page) = self.snapshot.pages.iter().find(|page| page.id == tab) {
            page.tab.widget.ensure_interactive()?;
        }
        Ok(Some(tab))
    }

    /// Select the tab under the point and return its id.
    pub fn activate_tab(
        &self,
        owner: &Notebook,
        x: i64,
        y: i64,
    ) -> Result<Option<NotebookPageId>, NotebookError> {
        let id = self.tab_at(owner, x, y)?;
        if let Some(id) = id {
            owner.set_current(id)?;
        }
        Ok(id)
    }

    /// GTK gtk_notebook_button_press over this allocation's coordinate space: arrows first,
    /// then the context menu, then primary presses on tabs.
    pub fn press(
        &self,
        owner: &Notebook,
        x: i64,
        y: i64,
        button: u32,
    ) -> Result<NotebookPointerOutcome, NotebookError> {
        owner.widget().ensure_interactive()?;
        if let Some(arrow) = self.geometry.arrow_at(x, y) {
            owner.arrow_press(arrow, button)?;
            owner.stop_scrolling();
            return Ok(NotebookPointerOutcome::Selected);
        }
        if button == NOTEBOOK_CONTEXT_BUTTON && owner.popup_enabled() {
            return Ok(NotebookPointerOutcome::Popup(owner.show_popup()?));
        }
        if button != NOTEBOOK_SELECT_BUTTON {
            return Ok(NotebookPointerOutcome::Unhandled);
        }
        let Some(id) = self.tab_at(owner, x, y)? else {
            return Ok(NotebookPointerOutcome::Unhandled);
        };
        owner.select_pressed_tab(id)?;
        Ok(NotebookPointerOutcome::Selected)
    }

    /// Allocate visible pages, shown tab labels and action widgets, after gating tab labels
    /// outside the scroll viewport.
    pub fn allocate_widgets(&self, owner: &Notebook) -> Result<(), NotebookError> {
        self.apply_viewport(owner);
        for page in &self.geometry.pages {
            if let Some(body) = self.snapshot.pages.iter().find(|body| body.id == page.id) {
                body.content
                    .widget
                    .size_allocate(gdk_rect(page.content)?)
                    .map_err(rejected)?;
            }
        }
        for tab in &self.geometry.tabs {
            if let Some(body) = self.snapshot.pages.iter().find(|body| body.id == tab.id) {
                body.tab
                    .widget
                    .size_allocate(gdk_rect(tab.label)?)
                    .map_err(rejected)?;
            }
        }
        self.allocate_action_widgets()
    }

    pub fn allocate_action_widgets(&self) -> Result<(), NotebookError> {
        for action in &self.geometry.actions {
            if let Some(body) = &self.snapshot.actions[action_index(action.pack)] {
                body.widget
                    .size_allocate(gdk_rect(action.bounds)?)
                    .map_err(rejected)?;
            }
        }
        Ok(())
    }

    /// Record this viewport, then gate tab labels: only tabs it shows stay child-visible.
    pub fn apply_viewport(&self, owner: &Notebook) {
        owner.inner.scroll_window.replace(Some(ScrollWindow {
            tabs: self.geometry.tabs.iter().map(|tab| tab.id).collect(),
        }));
        let mut events = Vec::new();
        for page in &self.snapshot.pages {
            let shown = self.geometry.tabs.iter().any(|tab| tab.id == page.id);
            owner.gate(&page.tab.widget, shown, &mut events);
        }
        if !self.geometry.scroll_arrows.is_empty() {
            owner
                .inner
                .scroll_origin
                .set(self.geometry.tabs.first().map(|tab| tab.id));
        }
        let was_applying = owner.inner.applying_scroll_visibility.replace(true);
        deliver(events);
        owner.inner.applying_scroll_visibility.set(was_applying);
    }

    pub fn begin_tab_drag(
        &self,
        owner: &Notebook,
        x: i64,
        y: i64,
    ) -> Result<Option<NotebookTabDrag>, NotebookError> {
        self.tab_at(owner, x, y)?
            .map(|id| owner.begin_tab_drag(id))
            .transpose()
    }
}

impl NotebookGeometry {
    pub fn tab_at(&self, x: i64, y: i64) -> Option<NotebookPageId> {
        self.tabs
            .iter()
            .find(|tab| contains(tab.slot, x, y))
            .map(|tab| tab.id)
    }

    pub fn arrow_at(&self, x: i64, y: i64) -> Option<NotebookArrow> {
        self.scroll_arrows
            .iter()
            .find(|arrow| contains(arrow.bounds, x, y))
            .map(|arrow| arrow.arrow)
    }
}

#[derive(Clone)]
pub struct NotebookCreateWindowRequest {
    pub page: OwnedWidget,
    pub id: NotebookPageId,
    pub x: i32,
    pub y: i32,
}

struct TabDragState {
    id: NotebookPageId,
    source: WeakNotebook,
    page: RefCell<NotebookPageSnapshot>,
    policy: RefCell<PagePolicy>,
    detached: Cell<bool>,
}

/// A local drag keeps its original page through detachment; native DND may hold this ticket.
/// Construction mutates no socket, grab or display; dropping it ends only its own admission.
pub struct NotebookTabDrag(Rc<TabDragState>);

impl NotebookTabDrag {
    pub fn page_id(&self) -> NotebookPageId {
        self.0.id
    }

    pub fn page(&self) -> OwnedWidget {
        self.0.page.borrow().content.object.clone()
    }

    pub fn is_detached(&self) -> bool {
        self.0.detached.get()
    }

    pub fn is_active(&self) -> bool {
        self.0
            .source
            .upgrade()
            .is_some_and(|owner| owner.is_current_drag(&self.0))
    }
}

impl Drop for NotebookTabDrag {
    fn drop(&mut self) {
        if let Some(owner) = self.0.source.upgrade() {
            owner.retire_tab_drag(&self.0);
        }
    }
}

impl Notebook {
    pub fn begin_tab_drag(&self, id: NotebookPageId) -> Result<NotebookTabDrag, NotebookError> {
        self.live()?;
        if !self.tab_detachable(id)? {
            return Err(NotebookError::TransferDenied);
        }
        let snapshot = self.snapshot();
        let page = snapshot.pages[self.index(&snapshot, id)?].clone();
        let drag = Rc::new(TabDragState {
            id,
            source: self.downgrade(),
            page: RefCell::new(page),
            policy: RefCell::new(self.page_policy(id)),
            detached: Cell::new(false),
        });
        self.inner.tab_drag.replace(Some(drag.clone()));
        Ok(NotebookTabDrag(drag))
    }

    fn is_current_drag(&self, drag: &Rc<TabDragState>) -> bool {
        !self.widget().is_destroyed()
            && self
                .inner
                .tab_drag
                .borrow()
                .as_ref()
                .is_some_and(|current| Rc::ptr_eq(current, drag))
    }

    fn retire_tab_drag(&self, drag: &Rc<TabDragState>) {
        if self.is_current_drag(drag) {
            self.inner.tab_drag.take();
        }
    }

    /// Remove a page while keeping an active drag of it; the drag then owns the detached pair.
    pub fn detach_tab(&self, id: NotebookPageId) -> Result<NotebookPageSnapshot, NotebookError> {
        let policy = self.page_policy(id);
        let page = self.remove_inner(id, true)?;
        let drag = self
            .inner
            .tab_drag
            .borrow()
            .clone()
            .filter(|drag| drag.id == id);
        if let Some(drag) = drag {
            *drag.page.borrow_mut() = page.clone();
            *drag.policy.borrow_mut() = policy;
            drag.detached.set(true);
        }
        Ok(page)
    }

    pub fn connect_create_window(
        &self,
        callback: impl Fn(&NotebookCreateWindowRequest) -> Option<Notebook> + 'static,
    ) -> HandlerId {
        self.inner.create_window.connect(callback)
    }

    pub fn disconnect_create_window(&self, handler: HandlerId) -> bool {
        self.inner.create_window.disconnect(handler)
    }

    /// Ask create-window handlers, then the class, for a destination and move the dragged page
    /// there with its policy and packing. Returns the destination and new page id, if any.
    pub fn drop_tab_on_root(
        &self,
        drag: &NotebookTabDrag,
        x: i32,
        y: i32,
    ) -> Result<Option<(Notebook, NotebookPageId)>, NotebookError> {
        self.live()?;
        if !self.is_current_drag(&drag.0) {
            return Err(NotebookError::TransferDenied);
        }
        if !drag.is_detached() && !self.tab_detachable(drag.0.id)? {
            return Err(NotebookError::TransferDenied);
        }
        let request = NotebookCreateWindowRequest {
            page: drag.page(),
            id: drag.0.id,
            x,
            y,
        };
        let destination = match self.inner.create_window.emit_first_some(&request) {
            Some(target) => Some(target),
            None => self.inner.class.create_window(self, &request)?,
        };
        let Some(target) = destination else {
            return Ok(None);
        };
        if Rc::ptr_eq(&self.inner, &target.inner) {
            return Err(NotebookError::TransferDenied);
        }
        target.live()?;
        let page = if drag.is_detached() {
            drag.0.page.borrow().clone()
        } else {
            self.detach_tab(drag.0.id)?
        };
        let id = target.insert_page(&page.content.object, &page.tab.object, -1)?;
        let policy = drag.0.policy.borrow().clone();
        target.inner.page_policy.borrow_mut().insert(id, policy);
        target.retain(target.set_tab_packing(id, page.tab_expand, page.tab_fill));
        target.retain(target.invalidate_layout());
        self.retire_tab_drag(&drag.0);
        Ok(Some((target, id)))
    }
}

/// GTK CSS nodes: header > tabs > (arrow | tab)* and stack, as contexts parented like the
/// nodes and owned by a hidden widget (no notebook sibling position); labels style under tabs.
struct NotebookNodes {
    owner: WidgetState,
    header: StyleContext,
    tabs: StyleContext,
    stack: StyleContext,
    arrows: [StyleContext; NOTEBOOK_ARROW_COUNT],
    pages: RefCell<BTreeMap<NotebookPageId, StyleContext>>,
}

impl NotebookNodes {
    fn new(widget: &WidgetState) -> Result<Self, NotebookError> {
        let root = widget.get_style_context().map_err(rejected)?;
        let owner = WidgetState::new();
        let header = gadget_node(&owner, "header", &root)?;
        let tabs = gadget_node(&owner, "tabs", &header)?;
        let stack = gadget_node(&owner, "stack", &root)?;
        let arrows = [
            gadget_node(&owner, "arrow", &tabs)?,
            gadget_node(&owner, "arrow", &tabs)?,
            gadget_node(&owner, "arrow", &tabs)?,
            gadget_node(&owner, "arrow", &tabs)?,
        ];
        Ok(Self {
            owner,
            header,
            tabs,
            stack,
            arrows,
            pages: RefCell::new(BTreeMap::new()),
        })
    }
}

fn gadget_node(
    widget: &WidgetState,
    name: &str,
    parent: &StyleContext,
) -> Result<StyleContext, NotebookError> {
    let context = StyleContext::new(widget, name, None, &[], crate::css::CssState::default())
        .map_err(rejected)?;
    context.set_parent(Some(parent)).map_err(rejected)?;
    Ok(context)
}

fn debug_rejected(error: impl fmt::Debug) -> NotebookError {
    NotebookError::ProviderRejected(format!("{error:?}"))
}

fn path_state(widget: &WidgetState) -> WidgetPathState {
    WidgetPathState::from_bits(widget.get_state_flags().bits()).unwrap_or_default()
}

fn with_flag(base: WidgetPathState, flag: WidgetPathState, set: bool) -> WidgetPathState {
    let bits = if set {
        base.bits() | flag.bits()
    } else {
        base.bits() & !flag.bits()
    };
    WidgetPathState::from_bits(bits).unwrap_or(base)
}

/// Widget state shared by every gadget node; hover, press, focus and checked are per node.
fn gadget_base(widget: &WidgetState) -> WidgetPathState {
    [
        WidgetPathState::PRELIGHT,
        WidgetPathState::ACTIVE,
        WidgetPathState::FOCUSED,
        WidgetPathState::CHECKED,
        WidgetPathState::SELECTED,
    ]
    .into_iter()
    .fold(path_state(widget), |state, flag| {
        with_flag(state, flag, false)
    })
}

/// Header pointer state as GTK keeps it: arrow under the pointer (in_child), pressed arrow
/// (click_child) and its button, prelit tab, and a pressed tab that may start a reorder drag.
#[derive(Clone, Copy, Default)]
struct NotebookPointer {
    in_arrow: Option<NotebookArrow>,
    click_arrow: Option<NotebookArrow>,
    button: Option<u32>,
    prelight: Option<NotebookPageId>,
    press: Option<TabPress>,
}

/// Absolute press point, pointer position along the header and its offset from the tab start.
#[derive(Clone, Copy)]
struct TabPress {
    id: NotebookPageId,
    index: usize,
    start: (i64, i64),
    offset: i64,
    position: i64,
    dragging: bool,
}

fn header_point(horizontal: bool, (x, y): (i64, i64)) -> i64 {
    if horizontal { x } else { y }
}

fn create_input_window(
    widget: &WidgetState,
    geometry: GdkRectangle,
) -> Result<GdkWindow, WidgetNativeError> {
    let parent = widget
        .get_parent_window()?
        .ok_or(WidgetNativeError::MissingWindow)?;
    let events = widget.get_events().union(NOTEBOOK_HEADER_EVENTS);
    let backend = parent.native_display();
    let created = backend
        .worker()
        .wait_native(backend.create_child_logical(&parent, geometry, events, true))
        .map_err(GdkWindowError::Worker)??;
    widget.register_window(created.window.clone())?;
    Ok(created.window)
}

fn run_native<T>(
    window: &GdkWindow,
    request: impl std::future::Future<Output = Result<T, GdkWindowError>>,
) -> Result<T, WidgetNativeError> {
    Ok(window
        .native_display()
        .worker()
        .wait_native(request)
        .map_err(GdkWindowError::Worker)??)
}

fn child_request(query: &NotebookMeasureQuery) -> Result<RequestedSize, NotebookError> {
    let Some(object) = query.object.upgrade() else {
        return Ok(RequestedSize::new(0, 0)?);
    };
    let for_size = query
        .for_size
        .and_then(|size| i32::try_from(size).ok())
        .unwrap_or(-1);
    let size = object
        .widget_state()
        .preferred_axis(query.axis, for_size)
        .map_err(rejected)?;
    let minimum = pixels(size.minimum.max(0))?;
    Ok(RequestedSize::new(
        minimum,
        pixels(size.natural.max(0))?.max(minimum),
    )?)
}

impl Notebook {
    /// Take the latest failure retained from class measurement, allocation, drawing or input.
    pub fn take_class_error(&self) -> Option<NotebookError> {
        self.take_error()
    }

    fn style_length(&self, name: &str) -> u32 {
        match self.widget().style_get_property(name) {
            Ok(crate::style_values::StyleValue::Number(value))
                if value.is_finite() && value >= 0.0 =>
            {
                (value as u32).min(MAX_PIXEL_COUNT)
            }
            _ => DEFAULT_NOTEBOOK_SCROLL_ARROW_LENGTH,
        }
    }

    fn style_flag(&self, name: &str, default: bool) -> bool {
        match self.widget().style_get_property(name) {
            Ok(crate::style_values::StyleValue::Bool(value)) => value,
            _ => default,
        }
    }

    /// Resolve every node's CSS box; enabled steppers get the scroll-arrow length as content.
    fn gadget_boxes(&self) -> Result<NotebookGadgetBoxes, NotebookError> {
        // Gadget contexts have a detached owner. Bind them to the notebook's
        // live screen before measuring so layout and paint share the theme.
        let root = self.widget().get_style_context().map_err(rejected)?;
        let screen = root.get_screen();
        let environment = root.get_style_environment();
        let computed = |context: &StyleContext| -> Result<NotebookGadgetBox, NotebookError> {
            context.set_screen(screen.as_ref(), environment.as_ref());
            let capture = context.capture().map_err(rejected)?;
            Ok(NotebookGadgetBox::from_style(&capture.computed()))
        };
        let nodes = &self.inner.nodes;
        let horizontal = self.tab_position().horizontal();
        let length = self.style_length(if horizontal {
            NOTEBOOK_SCROLL_ARROW_HLENGTH_PROPERTY
        } else {
            NOTEBOOK_SCROLL_ARROW_VLENGTH_PROPERTY
        });
        let mut arrow_boxes = [NotebookGadgetBox::default(); NOTEBOOK_ARROW_COUNT];
        let mut arrows = [None; NOTEBOOK_ARROW_COUNT];
        for (index, (property, default)) in NOTEBOOK_STEPPER_PROPERTIES.into_iter().enumerate() {
            arrow_boxes[index] = computed(&nodes.arrows[index])?;
            if self.style_flag(property, default) {
                arrows[index] = Some(arrow_boxes[index].wrap_size((length, length))?);
            }
        }
        let pages = nodes.pages.borrow().clone();
        let mut tab = BTreeMap::new();
        for (id, context) in &pages {
            tab.insert(*id, computed(context)?);
        }
        Ok(NotebookGadgetBoxes {
            notebook: computed(&root)?,
            header: computed(&nodes.header)?,
            tabs: computed(&nodes.tabs)?,
            stack: computed(&nodes.stack)?,
            tab,
            arrow_boxes,
            arrows,
        })
    }

    fn drag_position(&self) -> Option<(NotebookPageId, i64)> {
        let press = self.inner.pointer.get().press?;
        press
            .dragging
            .then_some((press.id, press.position - press.offset))
    }

    fn header_rtl(&self, snapshot: &NotebookSnapshot) -> bool {
        snapshot.tab_position.horizontal()
            && snapshot.direction == WidgetLayoutDirection::RightToLeft
    }

    /// Bring node classes and states up to date: header position class, arrow direction and
    /// sensitivity (GTK update_arrow_state), tab checked/hover/reorderable, tab label parents.
    fn sync_nodes(&self) {
        let snapshot = self.snapshot();
        let widget = self.widget();
        if snapshot.destroyed || widget.is_destroyed() {
            return;
        }
        let nodes = &self.inner.nodes;
        let base = gadget_base(&widget);
        let horizontal = snapshot.tab_position.horizontal();
        let position = match snapshot.tab_position.effective(widget.direction()) {
            NotebookTabPosition::Top => "top",
            NotebookTabPosition::Bottom => "bottom",
            NotebookTabPosition::Left => "left",
            NotebookTabPosition::Right => "right",
        };
        self.retain(
            nodes
                .header
                .set_identity("header", None, &[position])
                .map_err(rejected),
        );
        for node in [&nodes.header, &nodes.tabs, &nodes.stack] {
            node.set_state_flags(base);
        }
        let rtl = self.header_rtl(&snapshot);
        let pointer = self.inner.pointer.get();
        for arrow in NotebookArrow::ALL {
            let class = match (horizontal, arrow.points_left()) {
                (true, true) => "left",
                (true, false) => "right",
                (false, true) => "up",
                (false, false) => "down",
            };
            let context = &nodes.arrows[arrow.index()];
            self.retain(
                context
                    .set_identity("arrow", None, &[class])
                    .map_err(rejected),
            );
            let state = if !snapshot.step_exists(arrow.forward(rtl)) {
                with_flag(base, WidgetPathState::INSENSITIVE, true)
            } else if pointer.in_arrow == Some(arrow) {
                let state = with_flag(base, WidgetPathState::PRELIGHT, true);
                with_flag(
                    state,
                    WidgetPathState::ACTIVE,
                    pointer.click_arrow == Some(arrow),
                )
            } else {
                base
            };
            context.set_state_flags(state);
        }
        let retired: Vec<StyleContext> = {
            let mut pages = nodes.pages.borrow_mut();
            let stale: Vec<NotebookPageId> = pages
                .keys()
                .filter(|id| !snapshot.pages.iter().any(|page| page.id == **id))
                .copied()
                .collect();
            stale.iter().filter_map(|id| pages.remove(id)).collect()
        };
        drop(retired);
        for page in &snapshot.pages {
            let existing = nodes.pages.borrow().get(&page.id).cloned();
            let context = match existing {
                Some(context) => context,
                None => match gadget_node(&nodes.owner, "tab", &nodes.tabs) {
                    Ok(context) => {
                        nodes.pages.borrow_mut().insert(page.id, context.clone());
                        context
                    }
                    Err(error) => {
                        self.retain::<NotebookError>(Err(error));
                        continue;
                    }
                },
            };
            let classes: &[&str] = if self.page_policy(page.id).reorderable {
                &[NOTEBOOK_REORDERABLE_CLASS]
            } else {
                &[]
            };
            self.retain(context.set_identity("tab", None, classes).map_err(rejected));
            let state = with_flag(
                base,
                WidgetPathState::CHECKED,
                snapshot.current == Some(page.id),
            );
            let state = with_flag(
                state,
                WidgetPathState::PRELIGHT,
                pointer.prelight == Some(page.id),
            );
            context.set_state_flags(state);
            self.retain(adopt_tab_style(&page.tab.widget, &context));
        }
    }

    fn tab_node(&self, id: NotebookPageId) -> Option<StyleContext> {
        self.inner.nodes.pages.borrow().get(&id).cloned()
    }

    fn set_pointer(&self, update: impl FnOnce(&mut NotebookPointer)) {
        let mut pointer = self.inner.pointer.get();
        update(&mut pointer);
        self.inner.pointer.set(pointer);
    }

    fn measure_class(
        &self,
        axis: WidgetLayoutAxis,
        for_size: i32,
    ) -> Result<RequestedSize, NotebookError> {
        self.capture_layout()?
            .measure(axis, u32::try_from(for_size).ok(), child_request)
    }

    fn allocate_class(&self, allocation: GdkRectangle) -> Result<(), NotebookError> {
        let bounds = PixelRect::new(
            allocation.x.into(),
            allocation.y.into(),
            pixels(allocation.width)?,
            pixels(allocation.height)?,
        )?;
        let report = self.capture_layout()?.allocate(bounds, child_request)?;
        self.inner.geometry.replace(Some(report.owned_geometry()));
        report.allocate_widgets(self)?;
        if self.widget().get_realized() {
            self.configure_event_window().map_err(debug_rejected)?;
        }
        Ok(())
    }

    /// GTK gtk_notebook_get_event_window_position: the header border box while tabs show.
    fn event_window_rect(&self) -> Option<GdkRectangle> {
        let geometry = self.inner.geometry.borrow().clone()?;
        let header = geometry.boxes.header.border_box(geometry.header?).ok()?;
        gdk_rect(header)
            .ok()
            .filter(|rect| rect.width > 0 && rect.height > 0)
    }

    fn realize_event_window(&self) -> Result<(), WidgetNativeError> {
        let widget = self.widget();
        let allocation = widget.allocation();
        let geometry = self.event_window_rect().unwrap_or(GdkRectangle {
            x: allocation.x,
            y: allocation.y,
            width: 1,
            height: 1,
        });
        let window = create_input_window(&widget, geometry)?;
        self.inner.event_window.replace(Some(window));
        Ok(())
    }

    fn configure_event_window(&self) -> Result<(), WidgetNativeError> {
        let Some(window) = self.inner.event_window.borrow().clone() else {
            return Ok(());
        };
        match self.event_window_rect() {
            Some(rect) => {
                run_native(
                    &window,
                    window.move_resize(
                        f64::from(rect.x),
                        f64::from(rect.y),
                        f64::from(rect.width),
                        f64::from(rect.height),
                    ),
                )?;
                if self.widget().get_mapped() {
                    run_native(&window, window.show_unraised())?;
                }
            }
            None => {
                run_native(&window, window.hide())?;
            }
        }
        Ok(())
    }

    /// Allocation coordinates of an event: header-window events are offset by its position,
    /// parent-window events are already absolute and windowless events are widget-relative.
    fn event_point(&self, event: &GdkEvent) -> Option<(i64, i64)> {
        let point = event.get_coords()?;
        if !point.x.is_finite() || !point.y.is_finite() {
            return None;
        }
        let (x, y) = (point.x.floor() as i64, point.y.floor() as i64);
        let allocation = self.widget().allocation();
        let Some(source) = event.get_native_window_owner() else {
            return Some((x + i64::from(allocation.x), y + i64::from(allocation.y)));
        };
        let own = self
            .inner
            .event_window
            .borrow()
            .as_ref()
            .is_some_and(|window| window.shares_object_with(&source));
        if own {
            let rect = self.event_window_rect()?;
            return Some((x + i64::from(rect.x), y + i64::from(rect.y)));
        }
        Some((x, y))
    }

    /// GTK gtk_notebook_do_arrow: step the current page when a page lies that way.
    fn do_arrow(&self, arrow: NotebookArrow) -> Result<(), NotebookError> {
        let snapshot = self.snapshot();
        let forward = arrow.forward(self.header_rtl(&snapshot));
        if snapshot.step_exists(forward) {
            self.change_current_page_default(if forward { 1 } else { -1 })?;
            self.widget().grab_focus()?;
        }
        Ok(())
    }

    /// GTK gtk_notebook_arrow_button_press: primary steps and starts the repeat timer, middle
    /// selects the current page, secondary jumps to the first or last page.
    fn arrow_press(&self, arrow: NotebookArrow, button: u32) -> Result<(), NotebookError> {
        let widget = self.widget();
        if !widget.has_focus() {
            widget.grab_focus()?;
        }
        self.set_pointer(|pointer| {
            pointer.button = Some(button);
            pointer.click_arrow = Some(arrow);
        });
        let result = match button {
            NOTEBOOK_SELECT_BUTTON => {
                let stepped = self.do_arrow(arrow);
                self.start_scroll_timer();
                stepped
            }
            NOTEBOOK_MIDDLE_BUTTON => self.select_page_default(true).map(drop),
            NOTEBOOK_CONTEXT_BUTTON => {
                let snapshot = self.snapshot();
                let visible = |page: &&NotebookPageSnapshot| page.content.widget.is_visible();
                let page = if arrow.points_left() {
                    snapshot.pages.iter().find(visible)
                } else {
                    snapshot.pages.iter().rev().find(visible)
                };
                page.map_or(Ok(()), |page| self.set_current(page.id))
            }
            _ => Ok(()),
        };
        self.sync_nodes();
        self.retain(widget.queue_draw());
        result
    }

    fn start_scroll_timer(&self) {
        if self.inner.timer.borrow().is_some() {
            return;
        }
        let service = self
            .widget()
            .timer_event_runtime()
            .ok()
            .flatten()
            .and_then(|runtime| runtime.timing_service());
        if let Some(service) = service {
            self.arm_timer(service, NOTEBOOK_TIMEOUT_INITIAL_MS);
        }
    }

    fn arm_timer(&self, service: WeakRuntimeTimingService, milliseconds: u64) {
        let Some(timing) = service.upgrade() else {
            return;
        };
        let weak = self.downgrade();
        let timer = timing.timeout_full(
            crate::context::DEFAULT_IDLE_PRIORITY,
            milliseconds,
            move || {
                if let Some(notebook) = weak.upgrade() {
                    notebook.timer_fired(&service);
                }
            },
        );
        self.inner.timer.replace(timer.ok());
    }

    // GTK gtk_notebook_timer: repeat the pressed arrow, then keep repeating at the scroll delay.
    fn timer_fired(&self, service: &WeakRuntimeTimingService) {
        let fired = self.inner.timer.take();
        drop(fired);
        let Some(arrow) = self.inner.pointer.get().click_arrow else {
            return;
        };
        self.retain(self.do_arrow(arrow));
        if self.inner.pointer.get().click_arrow.is_some() && self.inner.timer.borrow().is_none() {
            self.arm_timer(
                service.clone(),
                NOTEBOOK_TIMEOUT_REPEAT_MS * NOTEBOOK_SCROLL_DELAY_FACTOR,
            );
        }
    }

    /// GTK stop_scrolling: cancel the timer and release the pressed arrow.
    fn stop_scrolling(&self) {
        let retired = self.inner.timer.take();
        drop(retired);
        let pressed = self.inner.pointer.get().click_arrow.is_some();
        self.set_pointer(|pointer| {
            pointer.click_arrow = None;
            pointer.button = None;
        });
        if pressed && !self.widget().is_destroyed() {
            self.sync_nodes();
            self.retain(self.widget().queue_draw());
        }
    }

    /// GTK tab press: select, focus the notebook and, for a newly selected page while the
    /// notebook was unfocused, move focus into the page.
    fn select_pressed_tab(&self, id: NotebookPageId) -> Result<(), NotebookError> {
        let had_focus = self.has_focus()?;
        let changed_page = self.snapshot().current != Some(id);
        self.set_current(id)?;
        if self.snapshot().current == Some(id) {
            self.widget().grab_focus()?;
            if changed_page && !had_focus {
                let content = self
                    .snapshot()
                    .selected()
                    .map(|page| page.content.widget.clone());
                if let Some(content) = content {
                    content.child_focus(WidgetFocusDirection::TabForward)?;
                }
            }
        }
        Ok(())
    }

    // gtk_notebook_button_press within the header window: arrows, then the context menu, then
    // primary tab presses that remember the pointer for a reorder drag.
    fn button_press(&self, event: &GdkEvent) -> Result<bool, NotebookError> {
        if event.get_event_type() != GdkEventType::ButtonPress || self.snapshot().pages.is_empty() {
            return Ok(false);
        }
        let (Some(point), Some(geometry)) = (
            self.event_point(event),
            self.inner.geometry.borrow().clone(),
        ) else {
            return Ok(false);
        };
        let in_header = geometry.header.is_some_and(|header| {
            geometry
                .boxes
                .header
                .border_box(header)
                .is_ok_and(|header| contains(header, point.0, point.1))
        });
        if !in_header {
            return Ok(false);
        }
        let button = event.get_button().unwrap_or(0);
        if let Some(arrow) = geometry.arrow_at(point.0, point.1) {
            self.arrow_press(arrow, button)?;
            return Ok(true);
        }
        if self.popup_enabled() && event.triggers_context_menu() {
            self.popup_at_pointer(event)?;
            return Ok(true);
        }
        if button != NOTEBOOK_SELECT_BUTTON {
            return Ok(false);
        }
        self.set_pointer(|pointer| pointer.button = Some(button));
        let Some(id) = geometry.tab_at(point.0, point.1) else {
            return Ok(true);
        };
        self.select_pressed_tab(id)?;
        let policy = self.page_policy(id);
        let index = self.index(&self.snapshot(), id)?;
        let slot = geometry
            .tabs
            .iter()
            .find(|tab| tab.id == id)
            .map(|tab| tab.slot);
        if let Some(slot) = slot.filter(|_| policy.reorderable || policy.detachable) {
            let horizontal = self.tab_position().horizontal();
            let position = header_point(horizontal, point);
            self.set_pointer(|pointer| {
                pointer.press = Some(TabPress {
                    id,
                    index,
                    start: point,
                    offset: position - along_origin(horizontal, slot),
                    position,
                    dragging: false,
                });
            });
        }
        Ok(true)
    }

    // gtk_notebook_motion_notify: arrow and tab prelight, then a reorder drag of the current
    // reorderable tab once the pointer passes the drag threshold.
    fn motion(&self, event: &GdkEvent) -> Result<bool, NotebookError> {
        if self.snapshot().current.is_none() {
            return Ok(false);
        }
        let state = event.get_state().unwrap_or(0);
        if state & crate::gdk_event::GDK_BUTTON1_MASK == 0
            && self.inner.pointer.get().press.is_some()
        {
            self.stop_reorder()?;
            self.stop_scrolling();
        }
        let (Some(point), Some(geometry)) = (
            self.event_point(event),
            self.inner.geometry.borrow().clone(),
        ) else {
            return Ok(false);
        };
        let arrow = geometry.arrow_at(point.0, point.1);
        let prelight = geometry.tab_at(point.0, point.1);
        let pointer = self.inner.pointer.get();
        if pointer.in_arrow != arrow || pointer.prelight != prelight {
            self.set_pointer(|pointer| {
                pointer.in_arrow = arrow;
                pointer.prelight = prelight;
            });
            self.sync_nodes();
            self.retain(self.widget().queue_draw());
        }
        let Some(mut press) = pointer.press else {
            return Ok(false);
        };
        if self.snapshot().current != Some(press.id) || !self.tab_reorderable(press.id)? {
            return Ok(true);
        }
        let (start_x, start_y) = press.start;
        let clamp = |value: i64| value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        if press.dragging
            || self.widget().drag_check_threshold(
                clamp(start_x),
                clamp(start_y),
                clamp(point.0),
                clamp(point.1),
            )?
        {
            press.dragging = true;
            press.position = header_point(self.tab_position().horizontal(), point);
            self.set_pointer(|pointer| pointer.press = Some(press));
            self.update_drag_scroll(&geometry, press.position);
            self.retain(self.widget().queue_allocate());
        }
        Ok(true)
    }

    /// GTK get_pointer_position: within the scroll threshold of a header end that shows
    /// arrows, dragging scrolls toward that end (RTL horizontal headers swap ends).
    fn drag_scroll_direction(&self, geometry: &NotebookGeometry, position: i64) -> Option<bool> {
        let header = geometry.boxes.header.border_box(geometry.header?).ok()?;
        if geometry.scroll_arrows.is_empty() {
            return None;
        }
        let snapshot = self.snapshot();
        let horizontal = snapshot.tab_position.horizontal();
        let rtl = self.header_rtl(&snapshot);
        let offset = position - along_origin(horizontal, header);
        let threshold = i64::from(NOTEBOOK_SCROLL_THRESHOLD);
        if offset > i64::from(along_rect(horizontal, header)) - threshold {
            Some(!rtl)
        } else if offset < threshold {
            Some(rtl)
        } else {
            None
        }
    }

    fn update_drag_scroll(&self, geometry: &NotebookGeometry, position: i64) {
        let direction = self.drag_scroll_direction(geometry, position);
        if direction.is_none() {
            let retired = self.inner.drag_timer.take();
            drop(retired);
            return;
        }
        if self.inner.drag_timer.borrow().is_some() {
            return;
        }
        let service = self
            .widget()
            .timer_event_runtime()
            .ok()
            .flatten()
            .and_then(|runtime| runtime.timing_service())
            .and_then(|service| service.upgrade());
        let Some(timing) = service else {
            return;
        };
        let weak = self.downgrade();
        let timer = timing.timeout_full(
            crate::context::DEFAULT_IDLE_PRIORITY,
            NOTEBOOK_TIMEOUT_REPEAT_MS * NOTEBOOK_SCROLL_DELAY_FACTOR,
            move || {
                if let Some(notebook) = weak.upgrade() {
                    let result = notebook.drag_scroll_tick();
                    notebook.retain(result);
                }
            },
        );
        self.inner.drag_timer.replace(timer.ok());
    }

    /// GTK scroll_notebook_timer: move the dragged tab to its drop position, then shift the
    /// first shown tab one visible page toward the pointer.
    fn drag_scroll_tick(&self) -> Result<(), NotebookError> {
        let Some(press) = self
            .inner
            .pointer
            .get()
            .press
            .filter(|press| press.dragging)
        else {
            let retired = self.inner.drag_timer.take();
            drop(retired);
            return Ok(());
        };
        let Some(geometry) = self.inner.geometry.borrow().clone() else {
            return Ok(());
        };
        let Some(forward) = self.drag_scroll_direction(&geometry, press.position) else {
            return Ok(());
        };
        let position = self.drop_position(&geometry, press)?;
        self.move_page(press.id, position as i32)?;
        self.inner.drag_scrolled.set(true);
        let snapshot = self.snapshot();
        let tabs: Vec<NotebookPageId> = snapshot
            .pages
            .iter()
            .filter(|page| page.content.visible && page.tab.visible)
            .map(|page| page.id)
            .collect();
        let first = self
            .inner
            .scroll_origin
            .get()
            .and_then(|id| tabs.iter().position(|tab| *tab == id))
            .unwrap_or(0);
        let next = if forward {
            Some(first + 1).filter(|next| *next < tabs.len())
        } else {
            first.checked_sub(1)
        };
        if let Some(next) = next {
            self.inner.scroll_origin.set(Some(tabs[next]));
        }
        self.widget().queue_allocate()?;
        Ok(())
    }

    /// GTK get_drop_position: before the first other shown tab whose middle lies past the
    /// pointer in header reading order, else after the last page.
    fn drop_position(
        &self,
        geometry: &NotebookGeometry,
        press: TabPress,
    ) -> Result<usize, NotebookError> {
        let snapshot = self.snapshot();
        let rtl = self.header_rtl(&snapshot);
        let horizontal = snapshot.tab_position.horizontal();
        let target = geometry
            .tabs
            .iter()
            .filter(|tab| tab.id != press.id)
            .find(|tab| {
                let middle = along_origin(horizontal, tab.slot)
                    + i64::from(along_rect(horizontal, tab.slot) / CENTERING_DIVISOR);
                if rtl {
                    press.position > middle
                } else {
                    press.position < middle
                }
            })
            .map(|tab| tab.id);
        let dragged = self.index(&snapshot, press.id)?;
        Ok(match target {
            Some(target) => {
                let target = self.index(&snapshot, target)?;
                if dragged < target { target - 1 } else { target }
            }
            None => snapshot.pages.len() - 1,
        })
    }

    /// GTK gtk_notebook_stop_reorder: drop the dragged tab, then child-notify position and emit
    /// page-reordered once when it moved or the strip scrolled during the drag.
    fn stop_reorder(&self) -> Result<(), NotebookError> {
        let Some(press) = self.inner.pointer.get().press else {
            return Ok(());
        };
        self.set_pointer(|pointer| pointer.press = None);
        let retired = self.inner.drag_timer.take();
        drop(retired);
        let scrolled = self.inner.drag_scrolled.replace(false);
        if !press.dragging {
            return Ok(());
        }
        let geometry = self.inner.geometry.borrow().clone();
        if let Some(geometry) = geometry {
            let position = self.drop_position(&geometry, press)?;
            self.move_page(press.id, position as i32)?;
        }
        let index = self.index(&self.snapshot(), press.id)?;
        if scrolled || index != press.index {
            self.finish_reorder(press.id, press.index, index)?;
        }
        self.widget().queue_resize()?;
        Ok(())
    }

    fn button_release(&self, event: &GdkEvent) -> Result<bool, NotebookError> {
        if event.get_event_type() != GdkEventType::ButtonRelease {
            return Ok(false);
        }
        let button = event.get_button().unwrap_or(0);
        let pointer = self.inner.pointer.get();
        if button == NOTEBOOK_SELECT_BUTTON && pointer.press.is_some() {
            self.stop_reorder()?;
        }
        if pointer.button == Some(button) {
            self.stop_scrolling();
            return Ok(true);
        }
        Ok(false)
    }

    fn leave(&self) {
        let pointer = self.inner.pointer.get();
        if pointer.in_arrow.is_some() || pointer.prelight.is_some() {
            self.set_pointer(|pointer| {
                pointer.in_arrow = None;
                pointer.prelight = None;
            });
            self.sync_nodes();
            self.retain(self.widget().queue_draw());
        }
    }

    /// GtkNotebook key bindings: space, Home/End, Control+Page_Up/Down (also with Alt),
    /// Control+arrows/Tab to move focus out and Alt+arrows/Home/End to reorder the tab.
    fn key_press(&self, event: &GdkEvent) -> Result<Option<bool>, NotebookError> {
        use crate::accelerator::{ACCEL_ALT, ACCEL_CONTROL, ACCEL_SHIFT};
        let Some(name) = event.get_keyval().and_then(crate::keysym::keyval_name) else {
            return Ok(None);
        };
        let modifiers = event.get_state().unwrap_or(0) & (ACCEL_SHIFT | ACCEL_CONTROL | ACCEL_ALT);
        let key = name.strip_prefix("KP_").unwrap_or(&name);
        let horizontal = self.tab_position().horizontal();
        let reorder = |forward: Option<bool>, to_end: bool| {
            forward.map(|forward| NotebookAction::ReorderTab { forward, to_end })
        };
        let (action, signal_result) = match (key, modifiers) {
            ("space" | "Space", 0) => {
                (Some(NotebookAction::SelectPage { move_focus: false }), true)
            }
            ("Home", 0) => (Some(NotebookAction::FocusTab { last: false }), true),
            ("End", 0) => (Some(NotebookAction::FocusTab { last: true }), true),
            ("Page_Up", m) if m == ACCEL_CONTROL || m == ACCEL_CONTROL | ACCEL_ALT => {
                (Some(NotebookAction::ChangeCurrentPage(-1)), true)
            }
            ("Page_Down", m) if m == ACCEL_CONTROL || m == ACCEL_CONTROL | ACCEL_ALT => {
                (Some(NotebookAction::ChangeCurrentPage(1)), true)
            }
            ("Up" | "Down" | "Left" | "Right", ACCEL_CONTROL) => {
                let direction = match key {
                    "Up" => WidgetFocusDirection::Up,
                    "Down" => WidgetFocusDirection::Down,
                    "Left" => WidgetFocusDirection::Left,
                    _ => WidgetFocusDirection::Right,
                };
                (Some(NotebookAction::MoveFocusOut(direction)), false)
            }
            ("Tab", ACCEL_CONTROL) => (
                Some(NotebookAction::MoveFocusOut(
                    WidgetFocusDirection::TabForward,
                )),
                false,
            ),
            ("Tab" | "ISO_Left_Tab", m) if m == ACCEL_CONTROL | ACCEL_SHIFT => (
                Some(NotebookAction::MoveFocusOut(
                    WidgetFocusDirection::TabBackward,
                )),
                false,
            ),
            ("Up" | "Left", ACCEL_ALT) => {
                let along_axis = (key == "Left") == horizontal;
                (reorder(along_axis.then_some(false), false), true)
            }
            ("Down" | "Right", ACCEL_ALT) => {
                let along_axis = (key == "Right") == horizontal;
                (reorder(along_axis.then_some(true), false), true)
            }
            // GTK binds Alt+Home/End to both LEFT/UP and RIGHT/DOWN reorders, so one of the
            // pair runs along the tab axis for every tab position.
            ("Home", ACCEL_ALT) => (reorder(Some(false), true), true),
            ("End", ACCEL_ALT) => (reorder(Some(true), true), true),
            _ => return Ok(None),
        };
        let Some(action) = action else {
            return Ok(Some(false));
        };
        let handled = self.activate_action(action)?;
        Ok(Some(handled || !signal_result))
    }

    fn popup_at_pointer(&self, event: &GdkEvent) -> Result<(), NotebookError> {
        self.refresh_popup()?;
        let menu = self.popup_menu().ok_or(NotebookError::InvalidProperty)?;
        menu.popup_at_pointer(Some(event)).map_err(rejected)
    }

    /// GTK css gadget drawing: notebook, stack, header and tabs nodes, then tabs in page
    /// order with the current and dragged tabs last, the focus ring and the arrows.
    fn paint(&self, draw: &crate::widget::WidgetDraw) -> Result<(), NotebookError> {
        let Some(geometry) = self.inner.geometry.borrow().clone() else {
            return Ok(());
        };
        let Some(visible) = draw.context.clip.intersection(geometry.bounds) else {
            return Ok(());
        };
        let widget = self.widget();
        let style = widget.get_style_context().map_err(rejected)?;
        let host = render_host(&widget, &style, path_state(&widget))?;
        let clip = VectorClipRect::from_rect(visible).map_err(debug_rejected)?;
        let css = |context: &StyleContext,
                   primitive: StylePrimitive,
                   rect: PixelRect,
                   angle: f64|
         -> Result<Vec<VectorClippedPaintFill>, NotebookError> {
            if rect.is_empty() {
                return Ok(Vec::new());
            }
            let mut request = StyleRenderRequest::new(host.clone(), rect);
            request.context.state = context.get_state();
            request.clip = Some(clip);
            request.angle = angle;
            let paint = request
                .paint_default(primitive, Some(context))
                .map_err(debug_rejected)?;
            Ok(paint.clipped_fills)
        };
        let mut fills: Vec<VectorClippedPaintFill> = Vec::new();
        let boxes = &geometry.boxes;
        let nodes = &self.inner.nodes;
        let snapshot = self.snapshot();
        let border = u32::from(snapshot.border_width);
        let container = crate::widget_paint::WidgetPaintPadding {
            left: border,
            top: border,
            right: border,
            bottom: border,
        };
        let frame = boxes
            .notebook
            .border_box(NotebookGadgetBox::shrink(geometry.bounds, container)?)?;
        let node = |context: &StyleContext, rect: PixelRect| {
            let mut paint = css(context, StylePrimitive::Background, rect, 0.0)?;
            paint.extend(css(context, StylePrimitive::Frame, rect, 0.0)?);
            Ok::<_, NotebookError>(paint)
        };
        fills.extend(node(&style, frame)?);
        fills.extend(node(&nodes.stack, boxes.stack.border_box(geometry.stack)?)?);
        if let (Some(header), Some(area)) = (geometry.header, geometry.tabs_area) {
            fills.extend(node(&nodes.header, boxes.header.border_box(header)?)?);
            fills.extend(node(&nodes.tabs, boxes.tabs.border_box(area)?)?);
        }
        let dragged = self.drag_position().map(|(id, _)| id);
        let rank = |tab: &&NotebookTabAllocation| {
            usize::from(tab.selected) + usize::from(Some(tab.id) == dragged) * BORDER_EDGES as usize
        };
        let mut ordered: Vec<&NotebookTabAllocation> = geometry.tabs.iter().collect();
        ordered.sort_by_key(rank);
        let focus = widget.has_visible_focus()?;
        for tab in ordered {
            let Some(context) = self.tab_node(tab.id) else {
                continue;
            };
            fills.extend(node(&context, boxes.tab_box(tab.id).border_box(tab.slot)?)?);
            if focus && tab.selected {
                fills.extend(css(&context, StylePrimitive::Focus, tab.label, 0.0)?);
            }
        }
        for arrow in &geometry.scroll_arrows {
            let index = arrow.arrow.index();
            let context = &nodes.arrows[index];
            let arrow_box = boxes.arrow_boxes[index];
            fills.extend(node(context, arrow_box.border_box(arrow.bounds)?)?);
            let angle = match (
                snapshot.tab_position.horizontal(),
                arrow.arrow.points_left(),
            ) {
                (true, true) => 3.0 * std::f64::consts::FRAC_PI_2,
                (true, false) => std::f64::consts::FRAC_PI_2,
                (false, true) => 0.0,
                (false, false) => std::f64::consts::PI,
            };
            fills.extend(css(
                context,
                StylePrimitive::AngleArrow,
                arrow_box.content_box(arrow.bounds)?,
                angle,
            )?);
        }
        draw.context
            .paint_vector_paints(&fills)
            .map_err(debug_rejected)
    }
}

/// Apply the tab node as CSS parent of a tab label; the label first synchronizes its widget
/// parent link so a later reparent replaces this one.
fn adopt_tab_style(label: &WidgetState, tab: &StyleContext) -> Result<(), NotebookError> {
    if label.is_destroyed() {
        return Ok(());
    }
    let style = label.get_style_context().map_err(rejected)?;
    if style.get_parent().map(|parent| parent.id()) != Some(tab.id()) {
        style.capture().map_err(rejected)?;
        style.set_parent(Some(tab)).map_err(rejected)?;
    }
    Ok(())
}

/// Render host for CSS primitives: the widget's font, palette and flattening services.
fn render_host(
    widget: &WidgetState,
    style: &StyleContext,
    state: WidgetPathState,
) -> Result<CellRenderContext, NotebookError> {
    let missing = |what: &str| NotebookError::ProviderRejected(format!("missing {what}"));
    let services = widget
        .effective_label_render_services()?
        .ok_or_else(|| missing("label render services"))?;
    let map = widget
        .effective_font_map()?
        .ok_or_else(|| missing("font map"))?;
    let description = style
        .get_font_for_render(state)
        .map_err(debug_rejected)?
        .ok_or_else(|| missing("font description"))?;
    let size = f64::from(description.size) / f64::from(crate::text_attributes::TEXT_FONT_SCALE);
    let font = map.resolve(&description).map_err(debug_rejected)?.font();
    let computed = style.computed_for_state(state).map_err(debug_rejected)?;
    let palette = crate::widget_paint::WidgetPaintPalette {
        background: computed.background,
        border: computed.border,
        text: computed.color,
    };
    Ok(CellRenderContext {
        widget: widget.clone(),
        state,
        has_focus: widget.has_focus(),
        direction: widget.direction(),
        font,
        style: crate::widget_paint::WidgetPaintStyle {
            normal: palette,
            disabled: palette,
            active: palette,
            active_disabled: palette,
            border_width: 0,
            padding: Default::default(),
            font_size: size,
            horizontal: crate::widget_paint::WidgetPaintAlignment::Start,
            vertical: crate::widget_paint::WidgetPaintAlignment::Start,
            missing_glyphs: services.missing_glyphs,
            kerning: crate::text_run::TextKerningPolicy::Disabled,
        },
        flatten: services.flatten,
        indicator: Default::default(),
    })
}

// Unhandled pointer events reach the widget's bubble-phase event controllers.
fn default_event(event: &crate::widget::WidgetEvent) -> bool {
    !event.widget.is_destroyed()
        && event.widget.dispatch_event_controllers(
            &event.event,
            crate::event_controller::PropagationPhase::Bubble,
        )
}

struct NotebookWidgetClass(Weak<Inner>);

impl NotebookWidgetClass {
    fn owner(&self) -> Option<Notebook> {
        self.0.upgrade().map(|inner| Notebook { inner })
    }

    fn measure(&self, axis: WidgetLayoutAxis, for_size: i32) -> WidgetAxisSize {
        let empty = WidgetAxisSize {
            minimum: 0,
            natural: 0,
        };
        let Some(owner) = self.owner() else {
            return empty;
        };
        match owner.measure_class(axis, for_size) {
            Ok(size) => WidgetAxisSize {
                minimum: size.minimum() as i32,
                natural: size.natural() as i32,
            },
            Err(error) => {
                owner.retain::<NotebookError>(Err(error));
                empty
            }
        }
    }

    fn handled(&self, result: Option<Result<bool, NotebookError>>) -> bool {
        match (result, self.owner()) {
            (Some(Ok(handled)), _) => handled,
            (Some(Err(error)), Some(owner)) => {
                owner.retain::<NotebookError>(Err(error));
                true
            }
            _ => false,
        }
    }
}

impl WidgetClass for NotebookWidgetClass {
    // gtk_notebook_focus is the class handler, so focus signal handlers run before it.
    fn focus(&self, request: &crate::widget::WidgetFocusRequest) -> Result<bool, WidgetError> {
        Ok(self
            .owner()
            .is_some_and(|owner| owner.focus(request.direction).unwrap_or(false)))
    }

    fn realize(&self, widget: &WidgetState) -> Result<(), WidgetNativeError> {
        widget.realize_default()?;
        match self.owner() {
            Some(owner) => owner.realize_event_window(),
            None => Ok(()),
        }
    }

    // GTK map: children first, then the header window while tabs are shown.
    fn map<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let first = widget.map_container_default().await?;
            if let Some(owner) = self.owner() {
                let window = owner.inner.event_window.borrow().clone();
                if let Some(window) = window.filter(|_| owner.event_window_rect().is_some()) {
                    window.show_unraised().await?;
                }
            }
            Ok(first)
        })
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let mut first = None;
            if let Some(owner) = self.owner() {
                owner.stop_scrolling();
                let window = owner.inner.event_window.borrow().clone();
                if let Some(window) = window {
                    first = Some(window.hide().await?);
                }
            }
            Ok(first.or(widget.unmap_container_default().await?))
        })
    }

    fn unrealize<'a>(
        &'a self,
        widget: &'a WidgetState,
    ) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let mut first = None;
            let window = self
                .owner()
                .and_then(|owner| owner.inner.event_window.take());
            if let Some(window) = window {
                if widget.owns_registered_window(&window) {
                    widget.unregister_window(&window)?;
                }
                first = window.destroy().await?;
            }
            Ok(first.or(widget.unrealize_default().await?))
        })
    }

    fn get_request_mode(&self, _widget: &WidgetState) -> WidgetRequestMode {
        let Some(owner) = self.owner() else {
            return WidgetRequestMode::ConstantSize;
        };
        let (mut height_for_width, mut width_for_height) = (0, 0);
        for body in owner.snapshot().bodies().filter(|body| body.visible) {
            match body.widget.request_mode() {
                Ok(WidgetRequestMode::HeightForWidth) => height_for_width += 1,
                Ok(WidgetRequestMode::WidthForHeight) => width_for_height += 1,
                _ => {}
            }
        }
        if height_for_width == 0 && width_for_height == 0 {
            WidgetRequestMode::ConstantSize
        } else if width_for_height > height_for_width {
            WidgetRequestMode::WidthForHeight
        } else {
            WidgetRequestMode::HeightForWidth
        }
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
        allocation: GdkRectangle,
        _baseline: i32,
    ) -> Result<(), WidgetClassError> {
        widget.set_allocation(allocation)?;
        widget.set_clip(allocation)?;
        match self.owner() {
            Some(owner) => owner
                .allocate_class(allocation)
                .map_err(|error| WidgetClassError::Drawing(Box::new(error))),
            None => Ok(()),
        }
    }

    fn draw_checked(&self, draw: &crate::widget::WidgetDraw) -> Result<bool, WidgetClassError> {
        if let Some(owner) = self.owner() {
            owner
                .paint(draw)
                .map_err(|error| WidgetClassError::Drawing(Box::new(error)))?;
        }
        crate::container::draw_container_children(draw)
    }

    fn direction_changed(&self, widget: &WidgetState, _previous: WidgetLayoutDirection) {
        if let Some(owner) = self.owner() {
            owner.retain(owner.set_direction(widget.direction()));
        }
        let _ = widget.queue_resize();
    }

    fn state_flags_changed(&self, change: &crate::widget::WidgetStateFlagsChange) {
        if let Some(owner) = self.owner() {
            if !change.widget.is_sensitive() {
                owner.stop_scrolling();
            }
            owner.sync_nodes();
        }
    }

    fn grab_notify(&self, _widget: &WidgetState, was_shadowed: bool) {
        if let Some(owner) = self.owner().filter(|_| !was_shadowed) {
            owner.retain(owner.stop_reorder());
            owner.stop_scrolling();
        }
    }

    fn button_press_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        let result = self.owner().map(|owner| owner.button_press(&event.event));
        self.handled(result) || default_event(event)
    }

    fn button_release_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        let result = self.owner().map(|owner| owner.button_release(&event.event));
        self.handled(result) || default_event(event)
    }

    fn motion_notify_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        let result = self.owner().map(|owner| owner.motion(&event.event));
        self.handled(result) || default_event(event)
    }

    fn leave_notify_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        if let Some(owner) = self.owner() {
            owner.leave();
        }
        default_event(event)
    }

    fn key_press_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        let result = self
            .owner()
            .and_then(|owner| owner.key_press(&event.event).transpose());
        match result {
            Some(result) => self.handled(Some(result)),
            None => !event.widget.is_destroyed() && event.widget.key_event_default(event),
        }
    }
}

#[cfg(test)]
mod theme_tests {
    use super::*;
    use crate::gdk_desktop::{GdkDisplay, GdkScreen};
    use crate::style_context::StyleEnvironment;
    use crate::widget::Label;

    #[test]
    fn tab_gadgets_follow_the_screen_and_the_selected_page() {
        let book = Notebook::new();
        let page = |name: &str| {
            let content = Label::new(name);
            content.widget().show().unwrap();
            book.append_page(&OwnedWidget::new(content), &OwnedWidget::new(Label::new(name))).unwrap()
        };
        let first = page("one");
        let second = page("two");
        let display = GdkDisplay::new(":99").unwrap();
        let screen = GdkScreen::new(&display, 0, ":99.0").unwrap();
        let environment = StyleEnvironment::new();
        book.widget().get_style_context().unwrap().set_screen(Some(&screen), Some(&environment));
        book.gadget_boxes().unwrap();
        let style = |id| book.tab_node(id).unwrap().capture().unwrap().computed();
        let active = style(first);
        let inactive = style(second);
        assert!(inactive.background.to_pixel().red < active.background.to_pixel().red);
        assert!(!inactive.border_radii.is_right_angled());
        assert_ne!(inactive.border_radii.top_left, inactive.border_radii.bottom_left);
        book.set_current_page(1).unwrap();
        assert_eq!(style(second).background, active.background);
        assert_eq!(style(first).background, inactive.background);
    }
}
