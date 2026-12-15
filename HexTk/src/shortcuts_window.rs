//! Module: hex_toolkit.shortcuts_window
//! Purpose: Own shortcut sections, filtered search results and Window action hooks.
//! Created: 2026-10-27
//! Architecture: An actual Window owns a Box, SearchBar, SearchEntry and Stack.
//! Section changes update real page metadata and copied shortcut search bodies;
//! explicit runtime/clock services schedule close requests and search deadlines.
//! Native presentation remains the Window adapter's responsibility. Provenance:
//! GTK 3.24.52 gtkshortcutswindow.c, GTK contributors, LGPL-2.0-or-later.

use crate::accelerator::{
    AcceleratorPolicy, ShortcutsSection, ShortcutsSectionValue, ShortcutsShortcut,
    ShortcutsShortcutValue,
};
use crate::box_layout::BoxOrientation;
use crate::context::{EventRuntime, TaskId, WeakEventRuntime};
use crate::event_controller::{
    ControllerError, EventController, EventControllerClass, PropagationPhase,
};
use crate::gdk_event::{GdkEvent, GdkEventType};
use crate::identity::OwnerId;
use crate::search_bar::SearchBar;
use crate::search_entry::{SearchEntry, SearchEntryError};
use crate::signal::{HandlerId, Signal};
use crate::stack::{Stack, StackChildId, StackChildProperty, StackChildPropertyValue};
use crate::widget::{Label, ToggleButton, WidgetChange, WidgetError, WidgetState};
use crate::widget_box::{WidgetBox, WidgetBoxChildId};
use crate::widget_object::{OwnedWidget, WidgetObject};
use crate::window::Window;
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

const INTERNAL_SEARCH: &str = "internal-search";
const EMPTY_SEARCH: &str = "no-search-results";
const DEFAULT_SECTION: &str = "shortcuts";
const SHORTCUTS_WINDOW_SPACING: i16 = 6;

#[derive(Debug)]
pub enum ShortcutsWindowError {
    Widget(WidgetError),
    Service(String),
    WrongProperty,
    ForeignSection,
    RuntimeExpired,
}

impl std::fmt::Display for ShortcutsWindowError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "ShortcutsWindow: {self:?}")
    }
}

impl std::error::Error for ShortcutsWindowError {}

impl From<WidgetError> for ShortcutsWindowError {
    fn from(value: WidgetError) -> Self {
        Self::Widget(value)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShortcutsWindowProperty {
    SectionName,
    ViewName,
}

#[derive(Clone)]
pub struct ShortcutsWindowNotification {
    pub property: ShortcutsWindowProperty,
    pub value: Option<String>,
}

pub trait ShortcutsWindowClass {
    fn close(&self, owner: &ShortcutsWindow) -> Result<Option<TaskId>, ShortcutsWindowError> {
        owner.close_default()
    }

    fn search(&self, owner: &ShortcutsWindow) -> Result<(), ShortcutsWindowError> {
        owner.search_default()
    }
}

struct StandardShortcutsWindowClass;

impl ShortcutsWindowClass for StandardShortcutsWindowClass {}

struct SectionBinding {
    token: OwnerId,
    section: ShortcutsSection,
    page: Cell<Option<StackChildId>>,
    changed: HandlerId,
    terminal: HandlerId,
}

impl Drop for SectionBinding {
    fn drop(&mut self) {
        self.section.disconnect(self.changed);
        self.section.widget().disconnect_changed(self.terminal);
    }
}

struct SearchRow {
    row: ShortcutsShortcut,
    keywords: String,
    child: WidgetBoxChildId,
}

struct ShortcutOwnerWindow {
    window: crate::window::WeakWindow,
    keys_changed: HandlerId,
    terminal: HandlerId,
}

impl Drop for ShortcutOwnerWindow {
    fn drop(&mut self) {
        if let Some(window) = self.window.upgrade() {
            window.disconnect_keys_changed(self.keys_changed);
            window.widget().disconnect_changed(self.terminal);
        }
    }
}

struct Inner {
    window: Window,
    bar: SearchBar,
    entry: SearchEntry,
    search_button: ToggleButton,
    stack: Stack,
    results: WidgetBox,
    policy: AcceleratorPolicy,
    /// None closes through the runtime the realized window is attached to.
    runtime: Option<WeakEventRuntime>,
    class: Rc<dyn ShortcutsWindowClass>,
    rebuilding: Cell<bool>,
    rebuild_dirty: Cell<bool>,
    sections: RefCell<Vec<Rc<SectionBinding>>>,
    rows: RefCell<Vec<SearchRow>>,
    initial_section: RefCell<Option<String>>,
    last_section: RefCell<Option<String>>,
    view: RefCell<Option<String>>,
    close: Signal<ShortcutsWindow>,
    search: Signal<ShortcutsWindow>,
    notify: Signal<ShortcutsWindowNotification>,
    error: RefCell<Option<ShortcutsWindowError>>,
    entry_handler: Cell<Option<HandlerId>>,
    bar_handler: Cell<Option<HandlerId>>,
    button_handler: Cell<Option<HandlerId>>,
    direction_handler: Cell<Option<HandlerId>>,
    owner_window: RefCell<Option<ShortcutOwnerWindow>>,
    root_terminal: Cell<Option<HandlerId>>,
    synchronizing_actions: Cell<bool>,
    actions_dirty: Cell<bool>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(handler) = self.entry_handler.take() {
            self.entry.disconnect_search_changed(handler);
        }
        if let Some(handler) = self.bar_handler.take() {
            self.bar.disconnect_changed(handler);
        }
        if let Some(handler) = self.button_handler.take() {
            self.search_button.disconnect_toggled(handler);
        }
        if let Some(handler) = self.direction_handler.take() {
            self.window.widget().disconnect_direction_changed(handler);
        }
        if let Some(handler) = self.root_terminal.take() {
            self.window.widget().disconnect_changed(handler);
        }
    }
}

#[derive(Clone)]
pub struct ShortcutsWindow(Rc<Inner>);

#[derive(Clone)]
pub struct WeakShortcutsWindow(Weak<Inner>);

impl WeakShortcutsWindow {
    pub fn upgrade(&self) -> Option<ShortcutsWindow> {
        self.0.upgrade().map(ShortcutsWindow)
    }
}

impl WidgetObject for ShortcutsWindow {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        Ok(self.0.window.child().into_iter().collect())
    }

    fn forall_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.show_all_children()
    }
}

// Run a callback-side operation, retaining its failure for take_error.
fn with_owner(
    weak: &WeakShortcutsWindow,
    operation: impl FnOnce(&ShortcutsWindow) -> Result<(), ShortcutsWindowError>,
) {
    if let Some(owner) = weak.upgrade() {
        if let Err(error) = operation(&owner) {
            owner.store_error(error);
        }
    }
}

impl ShortcutsWindow {
    pub fn new(
        runtime: &EventRuntime,
        policy: AcceleratorPolicy,
        clock: impl Fn() -> u64 + 'static,
    ) -> Result<Self, ShortcutsWindowError> {
        Self::with_class(
            runtime,
            policy,
            clock,
            Rc::new(StandardShortcutsWindowClass),
        )
    }

    pub fn with_class(
        runtime: &EventRuntime,
        policy: AcceleratorPolicy,
        clock: impl Fn() -> u64 + 'static,
        class: Rc<dyn ShortcutsWindowClass>,
    ) -> Result<Self, ShortcutsWindowError> {
        Self::build(Some(runtime.downgrade()), policy, clock, class)
    }

    /// g_object_new (GtkBuilder): no explicit runtime; the default close handler uses the
    /// event runtime of the realized native window, as GTK uses its display.
    pub fn new_attached(
        policy: AcceleratorPolicy,
        clock: impl Fn() -> u64 + 'static,
    ) -> Result<Self, ShortcutsWindowError> {
        Self::build(None, policy, clock, Rc::new(StandardShortcutsWindowClass))
    }

    fn build(
        runtime: Option<WeakEventRuntime>,
        policy: AcceleratorPolicy,
        clock: impl Fn() -> u64 + 'static,
        class: Rc<dyn ShortcutsWindowClass>,
    ) -> Result<Self, ShortcutsWindowError> {
        let entry = SearchEntry::new(clock).map_err(service_error)?;
        let window = Window::new();
        window
            .widget()
            .set_constructed_type("GtkShortcutsWindow", "window");
        window.set_resizable(false);
        window
            .set_title(Some("Keyboard Shortcuts"))
            .map_err(service_error)?;
        let body = WidgetBox::new(BoxOrientation::Vertical, SHORTCUTS_WINDOW_SPACING);
        let bar = SearchBar::new().map_err(service_error)?;
        let search_button = ToggleButton::new("Search");
        let stack = Stack::new();
        let results = WidgetBox::new(BoxOrientation::Vertical, SHORTCUTS_WINDOW_SPACING);
        let empty = Label::new("No search results");
        for widget in [
            body.widget(),
            bar.widget(),
            search_button.widget().clone(),
            stack.widget(),
            results.widget(),
            empty.widget().clone(),
            entry.widget(),
        ] {
            widget.show()?;
        }
        bar.content_box()
            .pack_start(OwnedWidget::new(entry.clone()), true, true, 0)
            .map_err(service_error)?;
        bar.connect_search_entry(Some(&entry))
            .map_err(service_error)?;
        stack
            .add_named(
                OwnedWidget::new(results.clone()),
                INTERNAL_SEARCH.to_owned(),
            )
            .map_err(service_error)?;
        stack
            .add_named(OwnedWidget::new(empty), EMPTY_SEARCH.to_owned())
            .map_err(service_error)?;
        for (child, expand) in [
            (OwnedWidget::new(search_button.clone()), false),
            (OwnedWidget::new(bar.clone()), false),
            (OwnedWidget::new(stack.clone()), true),
        ] {
            body.pack_start(child, expand, true, 0)
                .map_err(service_error)?;
        }
        window
            .set_child(Some(&OwnedWidget::new(body)))
            .map_err(service_error)?;
        let owner = Self(Rc::new(Inner {
            window,
            bar,
            entry,
            search_button,
            stack,
            results,
            policy,
            runtime,
            class,
            rebuilding: Cell::new(false),
            rebuild_dirty: Cell::new(false),
            sections: RefCell::new(Vec::new()),
            rows: RefCell::new(Vec::new()),
            initial_section: RefCell::new(None),
            last_section: RefCell::new(None),
            view: RefCell::new(None),
            close: Signal::new(),
            search: Signal::new(),
            notify: Signal::new(),
            error: RefCell::new(None),
            entry_handler: Cell::new(None),
            bar_handler: Cell::new(None),
            button_handler: Cell::new(None),
            direction_handler: Cell::new(None),
            owner_window: RefCell::new(None),
            root_terminal: Cell::new(None),
            synchronizing_actions: Cell::new(false),
            actions_dirty: Cell::new(false),
        }));
        let weak = owner.downgrade();
        owner
            .widget()
            .set_owned_body_capture(move || weak.upgrade().map(OwnedWidget::new))?;
        let weak = owner.downgrade();
        let handler = owner
            .0
            .entry
            .connect_search_changed(move |_| with_owner(&weak, ShortcutsWindow::filter_search));
        owner.0.entry_handler.set(Some(handler));
        let weak = owner.downgrade();
        let handler = owner
            .0
            .bar
            .connect_changed(move |_| with_owner(&weak, ShortcutsWindow::search_mode_changed));
        owner.0.bar_handler.set(Some(handler));
        let weak = owner.downgrade();
        let handler = owner.0.search_button.connect_toggled(move |change| {
            with_owner(&weak, |owner| {
                if owner.0.bar.search_mode() != change.current {
                    owner
                        .0
                        .bar
                        .set_search_mode(change.current)
                        .map_err(service_error)?;
                }
                Ok(())
            })
        })?;
        owner.0.button_handler.set(Some(handler));
        let weak = owner.downgrade();
        let handler = owner.widget().connect_direction_changed(move |_| {
            with_owner(&weak, |owner| {
                if owner.0.bar.search_mode() {
                    owner.filter_search()?;
                }
                Ok(())
            })
        })?;
        owner.0.direction_handler.set(Some(handler));
        let weak = owner.downgrade();
        let handler = owner.widget().connect_changed(move |change| {
            if matches!(change, WidgetChange::Destroyed) {
                if let Some(owner) = weak.upgrade() {
                    owner.retire_owner_window();
                    // GObject dispose: destroy drops every handler, pending ones included.
                    owner.0.close.disconnect_all();
                    owner.0.search.disconnect_all();
                    owner.0.notify.disconnect_all();
                }
            }
        })?;
        owner.0.root_terminal.set(Some(handler));
        for phase in [PropagationPhase::Target, PropagationPhase::Bubble] {
            let controller = EventController::with_class(
                &owner.widget(),
                Rc::new(ShortcutsKeyController(owner.downgrade())),
            )
            .map_err(service_error)?;
            controller
                .set_propagation_phase(phase)
                .map_err(service_error)?;
        }
        Ok(owner)
    }

    pub fn widget(&self) -> WidgetState {
        self.0.window.widget()
    }

    pub fn window(&self) -> Window {
        self.0.window.clone()
    }

    pub fn search_entry(&self) -> SearchEntry {
        self.0.entry.clone()
    }

    pub fn search_bar(&self) -> SearchBar {
        self.0.bar.clone()
    }

    pub fn stack(&self) -> Stack {
        self.0.stack.clone()
    }

    pub fn downgrade(&self) -> WeakShortcutsWindow {
        WeakShortcutsWindow(Rc::downgrade(&self.0))
    }

    pub fn sections(&self) -> Vec<ShortcutsSection> {
        self.0
            .sections
            .borrow()
            .iter()
            .map(|binding| binding.section.clone())
            .collect()
    }

    pub fn set_window(&self, window: Option<&Window>) -> Result<(), ShortcutsWindowError> {
        self.retire_owner_window();
        if let Some(window) = window {
            let weak = self.downgrade();
            let keys_changed = window.connect_keys_changed(move |_| {
                with_owner(&weak, ShortcutsWindow::synchronize_action_accelerators)
            });
            let weak = self.downgrade();
            let terminal = window.widget().connect_changed(move |change| {
                if matches!(change, WidgetChange::Destroyed) {
                    if let Some(owner) = weak.upgrade() {
                        owner.retire_owner_window();
                    }
                }
            });
            let terminal = match terminal {
                Ok(handler) => handler,
                Err(error) => {
                    window.disconnect_keys_changed(keys_changed);
                    return Err(error.into());
                }
            };
            self.0.owner_window.replace(Some(ShortcutOwnerWindow {
                window: window.downgrade(),
                keys_changed,
                terminal,
            }));
        }
        self.synchronize_action_accelerators()
    }

    fn retire_owner_window(&self) {
        let retired = self.0.owner_window.replace(None);
        drop(retired);
    }

    /// Copy the owner Window's application accelerators into every row. A nested request
    /// during synchronization repeats the pass once the current one completes.
    pub fn synchronize_action_accelerators(&self) -> Result<(), ShortcutsWindowError> {
        self.0.actions_dirty.set(true);
        if self.0.synchronizing_actions.replace(true) {
            return Ok(());
        }
        let result = (|| {
            while self.0.actions_dirty.replace(false) {
                let window = self
                    .0
                    .owner_window
                    .borrow()
                    .as_ref()
                    .and_then(|binding| binding.window.upgrade());
                let Some(application) = window.as_ref().and_then(Window::get_application) else {
                    return Ok(());
                };
                let mut changed = false;
                for section in self.sections() {
                    for group in section.groups() {
                        for row in group.rows() {
                            let before = row.shortcut_label().get_accelerator();
                            row.synchronize_action(&application)
                                .map_err(service_error)?;
                            changed |= row.shortcut_label().get_accelerator() != before;
                        }
                    }
                }
                if changed {
                    self.rebuild_search()?;
                }
            }
            Ok(())
        })();
        self.0.synchronizing_actions.set(false);
        result
    }

    pub fn section_name(&self) -> Option<String> {
        self.0.stack.visible_child_name()
    }

    pub fn view_name(&self) -> Option<String> {
        self.0.view.borrow().clone()
    }

    pub fn property(&self, property: ShortcutsWindowProperty) -> Option<String> {
        match property {
            ShortcutsWindowProperty::SectionName => self.section_name(),
            ShortcutsWindowProperty::ViewName => self.view_name(),
        }
    }

    pub fn set_property(
        &self,
        property: ShortcutsWindowProperty,
        value: Option<&str>,
    ) -> Result<(), ShortcutsWindowError> {
        match property {
            ShortcutsWindowProperty::SectionName => self.set_section_name(value),
            ShortcutsWindowProperty::ViewName => self.set_view_name(value),
        }
    }

    /// Terminal destroy: a destroyed window refuses the write and notifies nothing.
    pub fn set_section_name(&self, name: Option<&str>) -> Result<(), ShortcutsWindowError> {
        self.widget().ensure_live()?;
        self.0.initial_section.replace(name.map(str::to_owned));
        if let Some(child) = name.and_then(|name| self.0.stack.child_by_name(name)) {
            self.0
                .stack
                .set_visible_child(child.id)
                .map_err(service_error)?;
        }
        self.notify(ShortcutsWindowProperty::SectionName);
        Ok(())
    }

    pub fn set_view_name(&self, view: Option<&str>) -> Result<(), ShortcutsWindowError> {
        self.widget().ensure_live()?;
        self.0.view.replace(view.map(str::to_owned));
        for section in self.sections() {
            section
                .set_property(
                    "view-name",
                    ShortcutsSectionValue::ViewName(view.map(str::to_owned)),
                )
                .map_err(service_error)?;
        }
        self.notify(ShortcutsWindowProperty::ViewName);
        Ok(())
    }

    pub fn add_section(
        &self,
        section: &ShortcutsSection,
    ) -> Result<StackChildId, ShortcutsWindowError> {
        let name = section_name(section)?;
        let title = section_title(section)?;
        let token = OwnerId::new();
        let weak = self.downgrade();
        let changed = section
            .connect_changed(move |_| with_owner(&weak, |owner| owner.section_changed(token)));
        let weak = self.downgrade();
        let terminal = section.widget().connect_changed(move |change| {
            if matches!(change, WidgetChange::Destroyed) {
                if let Some(owner) = weak.upgrade() {
                    owner.retire_section(token);
                }
            }
        });
        let terminal = match terminal {
            Ok(handler) => handler,
            Err(error) => {
                section.disconnect(changed);
                return Err(error.into());
            }
        };
        let binding = Rc::new(SectionBinding {
            token,
            section: section.clone(),
            page: Cell::new(None),
            changed,
            terminal,
        });
        self.0.sections.borrow_mut().push(binding.clone());
        let page = match self
            .0
            .stack
            .add_titled(OwnedWidget::new(section.clone()), name, title)
        {
            Ok(page) => page,
            Err(error) => {
                self.retire_section(token);
                return Err(service_error(error));
            }
        };
        binding.page.set(Some(page));
        section
            .set_property(
                "view-name",
                ShortcutsSectionValue::ViewName(self.view_name()),
            )
            .map_err(service_error)?;
        section.widget().show()?;
        let visible = self.section_name();
        if visible.as_deref() == Some(INTERNAL_SEARCH)
            || visible.is_some() && *self.0.initial_section.borrow() == visible
        {
            self.0
                .stack
                .set_visible_child(page)
                .map_err(service_error)?;
        }
        self.rebuild_search()?;
        self.synchronize_action_accelerators()?;
        Ok(page)
    }

    pub fn remove_section(&self, section: &ShortcutsSection) -> Result<(), ShortcutsWindowError> {
        let binding = {
            let mut sections = self.0.sections.borrow_mut();
            let index = sections
                .iter()
                .position(|binding| {
                    binding
                        .section
                        .widget()
                        .shares_state_with(&section.widget())
                })
                .ok_or(ShortcutsWindowError::ForeignSection)?;
            sections.remove(index)
        };
        if let Some(page) = binding.page.take() {
            self.0.stack.remove(page).map_err(service_error)?;
        }
        drop(binding);
        self.rebuild_search()
    }

    /// Emit the close keybinding signal, then run the class default; returns the queued task.
    /// Terminal destroy: a destroyed window emits neither close nor search.
    pub fn close(&self) -> Result<Option<TaskId>, ShortcutsWindowError> {
        self.widget().ensure_live()?;
        let close = &self.0.close;
        close.emit_in(self, &close.phase_ids(false), |_, ()| false, || false);
        let task = self.0.class.close(self)?;
        close.emit_in(self, &close.phase_ids(true), |_, ()| false, || false);
        Ok(task)
    }

    /// Emit the search keybinding signal, then run the class default.
    pub fn search(&self) -> Result<(), ShortcutsWindowError> {
        self.widget().ensure_live()?;
        self.0.search.emit(self);
        self.0.class.search(self)
    }

    pub fn close_default(&self) -> Result<Option<TaskId>, ShortcutsWindowError> {
        let Some(runtime) = &self.0.runtime else {
            return self.0.window.close_attached().map_err(service_error);
        };
        let runtime = runtime
            .upgrade()
            .ok_or(ShortcutsWindowError::RuntimeExpired)?;
        self.0.window.close(&runtime).map_err(service_error)
    }

    pub fn search_default(&self) -> Result<(), ShortcutsWindowError> {
        self.0.bar.set_search_mode(true).map_err(service_error)
    }

    /// Deliver a due search debounce; returns whether search-changed ran.
    pub fn advance_search(&self, now_ns: u64) -> Result<bool, SearchEntryError> {
        self.0.entry.advance(now_ns)
    }

    pub fn connect_close(&self, callback: impl Fn(&ShortcutsWindow) + 'static) -> HandlerId {
        self.0.close.connect(callback)
    }

    /// close is G_SIGNAL_RUN_LAST: these handlers run after the class method.
    pub fn connect_close_after(&self, callback: impl Fn(&ShortcutsWindow) + 'static) -> HandlerId {
        self.0.close.connect_after(callback)
    }

    pub fn connect_search(&self, callback: impl Fn(&ShortcutsWindow) + 'static) -> HandlerId {
        self.0.search.connect(callback)
    }

    pub fn connect_notify(
        &self,
        callback: impl Fn(&ShortcutsWindowNotification) + 'static,
    ) -> HandlerId {
        self.0.notify.connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.close.disconnect(handler)
            || self.0.search.disconnect(handler)
            || self.0.notify.disconnect(handler)
    }

    /// Latest failure from a callback-driven update (search, section or accelerator change).
    pub fn take_error(&self) -> Option<ShortcutsWindowError> {
        self.0.error.borrow_mut().take()
    }

    fn search_mode_changed(&self) -> Result<(), ShortcutsWindowError> {
        let mode = self.0.bar.search_mode();
        if self.0.search_button.is_active() != mode {
            self.0.search_button.set_active(mode)?;
        }
        if !mode {
            self.show_last_section()?;
        }
        Ok(())
    }

    // Returns whether the remembered section still exists and is now visible.
    fn show_last_section(&self) -> Result<bool, ShortcutsWindowError> {
        let name = self.0.last_section.borrow().clone();
        let Some(name) = name.filter(|name| self.0.stack.child_by_name(name).is_some()) else {
            return Ok(false);
        };
        self.0
            .stack
            .set_visible_child_name(&name)
            .map_err(service_error)?;
        Ok(true)
    }

    fn section_changed(&self, token: OwnerId) -> Result<(), ShortcutsWindowError> {
        let binding = self
            .0
            .sections
            .borrow()
            .iter()
            .find(|binding| binding.token == token)
            .cloned()
            .ok_or(ShortcutsWindowError::ForeignSection)?;
        let Some(page) = binding.page.get() else {
            return Ok(());
        };
        for (property, value) in [
            (StackChildProperty::Name, section_name(&binding.section)?),
            (StackChildProperty::Title, section_title(&binding.section)?),
        ] {
            self.0
                .stack
                .set_child_property(page, property, StackChildPropertyValue::Text(Some(value)))
                .map_err(service_error)?;
        }
        self.rebuild_search()?;
        self.synchronize_action_accelerators()
    }

    fn retire_section(&self, token: OwnerId) {
        let retired = {
            let mut sections = self.0.sections.borrow_mut();
            sections
                .iter()
                .position(|binding| binding.token == token)
                .map(|index| sections.remove(index))
        };
        drop(retired);
        if let Err(error) = self.rebuild_search() {
            self.store_error(error);
        }
    }

    // Rebuild the copied search rows; a nested request repeats the rebuild afterwards.
    fn rebuild_search(&self) -> Result<(), ShortcutsWindowError> {
        self.0.rebuild_dirty.set(true);
        if self.0.rebuilding.replace(true) {
            return Ok(());
        }
        let mut result = Ok(());
        while result.is_ok() && self.0.rebuild_dirty.replace(false) {
            result = self.rebuild_search_once();
        }
        self.0.rebuilding.set(false);
        result
    }

    fn rebuild_search_once(&self) -> Result<(), ShortcutsWindowError> {
        let mut staged = Vec::new();
        let mut seen = Vec::new();
        let sections = self.0.sections.borrow().clone();
        for binding in sections
            .iter()
            .filter(|binding| binding.page.get().is_some())
        {
            for group in binding.section.groups() {
                for row in group.rows() {
                    let title = match row.property("title").map_err(service_error)? {
                        ShortcutsShortcutValue::Title(value) => value,
                        _ => return Err(ShortcutsWindowError::WrongProperty),
                    };
                    let accelerator = row.shortcut_label().get_accelerator();
                    let kind = match row.property("shortcut-type").map_err(service_error)? {
                        ShortcutsShortcutValue::Kind(value) => value,
                        _ => return Err(ShortcutsWindowError::WrongProperty),
                    };
                    let key = (title.clone(), kind, accelerator.clone());
                    if seen.contains(&key) {
                        continue;
                    }
                    seen.push(key);
                    let keywords =
                        format!("{} {}", accelerator.as_deref().unwrap_or_default(), title)
                            .to_lowercase();
                    staged.push((
                        self.duplicate_row(&row, accelerator.as_deref(), &title)?,
                        keywords,
                    ));
                }
            }
        }
        let old = std::mem::take(&mut *self.0.rows.borrow_mut());
        for row in old {
            self.0.results.remove(row.child).map_err(service_error)?;
        }
        for (row, keywords) in staged {
            row.widget().show()?;
            let child = self
                .0
                .results
                .pack_start(OwnedWidget::new(row.clone()), false, true, 0)
                .map_err(service_error)?;
            self.0.rows.borrow_mut().push(SearchRow {
                row,
                keywords,
                child,
            });
        }
        if self.0.bar.search_mode() {
            self.filter_search()?;
        }
        Ok(())
    }

    fn duplicate_row(
        &self,
        row: &ShortcutsShortcut,
        accelerator: Option<&str>,
        title: &str,
    ) -> Result<ShortcutsShortcut, ShortcutsWindowError> {
        let duplicate = ShortcutsShortcut::new(accelerator, title, self.0.policy.clone())
            .map_err(service_error)?;
        duplicate
            .set_translation_context(&row.translation_context())
            .map_err(service_error)?;
        for name in ["direction", "shortcut-type", "action-name"] {
            duplicate
                .set_property(name, row.property(name).map_err(service_error)?)
                .map_err(service_error)?;
        }
        for (flag, property) in [("icon-set", "icon"), ("subtitle-set", "subtitle")] {
            if !matches!(
                row.property(flag).map_err(service_error)?,
                ShortcutsShortcutValue::Boolean(true)
            ) {
                continue;
            }
            if property == "icon" {
                duplicate
                    .icon_image()
                    .set_icon_provider(row.icon_image().icon_provider())
                    .map_err(service_error)?;
            }
            duplicate
                .set_property(property, row.property(property).map_err(service_error)?)
                .map_err(service_error)?;
        }
        duplicate
            .set_filter_direction(Some(self.widget().direction()))
            .map_err(service_error)?;
        duplicate.widget().set_no_show_all(true)?;
        Ok(duplicate)
    }

    fn filter_search(&self) -> Result<(), ShortcutsWindowError> {
        let query = self
            .0
            .entry
            .entry()
            .get_text()
            .map_err(service_error)?
            .to_lowercase();
        if query.is_empty() && self.show_last_section()? {
            return Ok(());
        }
        let previous = self.section_name();
        if previous
            .as_deref()
            .is_some_and(|name| name != INTERNAL_SEARCH && name != EMPTY_SEARCH)
        {
            self.0.last_section.replace(previous);
        }
        let rows: Vec<_> = self
            .0
            .rows
            .borrow()
            .iter()
            .map(|row| (row.row.clone(), row.keywords.clone()))
            .collect();
        let mut any = false;
        for (row, keywords) in rows {
            row.set_filter_direction(Some(self.widget().direction()))
                .map_err(service_error)?;
            let visible = keywords.contains(&query) && row.widget().is_child_visible();
            row.widget().set_visible(visible)?;
            any |= visible;
        }
        self.0
            .stack
            .set_visible_child_name(if any { INTERNAL_SEARCH } else { EMPTY_SEARCH })
            .map_err(service_error)?;
        Ok(())
    }

    fn notify(&self, property: ShortcutsWindowProperty) {
        self.0.notify.emit(&ShortcutsWindowNotification {
            property,
            value: self.property(property),
        });
    }

    fn store_error(&self, error: ShortcutsWindowError) {
        self.0.error.replace(Some(error));
    }
}

struct ShortcutsKeyController(WeakShortcutsWindow);

impl EventControllerClass for ShortcutsKeyController {
    fn handle_event(
        &self,
        _controller: &EventController,
        event: &GdkEvent,
    ) -> Result<bool, ControllerError> {
        if event.get_event_type() != GdkEventType::KeyPress {
            return Ok(false);
        }
        let Some(owner) = self.0.upgrade() else {
            return Ok(false);
        };
        let modifiers = event.get_state().unwrap_or(0)
            & crate::accelerator::ACCEL_MODIFIER_MASK
            & !(crate::accelerator::ACCEL_LOCK | crate::accelerator::ACCEL_MOD2);
        let keyval = event.get_keyval();
        let result = if keyval == Some(crate::keysym::keyval_from_name("Escape")) && modifiers == 0
        {
            if owner.0.bar.search_mode() {
                owner.0.bar.set_search_mode(false).map_err(service_error)
            } else {
                owner.close().map(drop)
            }
        } else if keyval == Some(crate::keysym::keyval_from_name("f"))
            && modifiers == crate::accelerator::ACCEL_CONTROL
        {
            owner.search()
        } else {
            return Ok(false);
        };
        if let Err(error) = result {
            owner.store_error(error);
        }
        Ok(true)
    }
}

fn service_error(error: impl std::fmt::Display) -> ShortcutsWindowError {
    ShortcutsWindowError::Service(error.to_string())
}

fn section_name(section: &ShortcutsSection) -> Result<String, ShortcutsWindowError> {
    match section.property("section-name").map_err(service_error)? {
        ShortcutsSectionValue::SectionName(value) => {
            Ok(value.unwrap_or_else(|| DEFAULT_SECTION.to_owned()))
        }
        _ => Err(ShortcutsWindowError::WrongProperty),
    }
}

fn section_title(section: &ShortcutsSection) -> Result<String, ShortcutsWindowError> {
    match section.property("title").map_err(service_error)? {
        ShortcutsSectionValue::Title(title) => Ok(title),
        _ => Err(ShortcutsWindowError::WrongProperty),
    }
}
