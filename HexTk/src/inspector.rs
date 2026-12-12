//! Module: hex_toolkit::inspector
//! Purpose: Own GTK's interactive debugger window and the enable-debugging policy.
//! Created: 2026-11-12
//! Architecture: Each WindowEnvironment owns one InspectorState. Window::set_interactive_debugging
//! and the Window enable-debugging class handler open, toggle or hide its inspector window: a live
//! object list, property editing of the selected widget and a CSS page. The
//! org.gtk.Settings.Debug keys are explicit environment settings; a MessageDialog warns first.
//! Provenance: GTK 3.24.52 gtkwindow.c and inspector/window.c, LGPL-2.0-or-later.

use crate::check_button::CheckButton;
use crate::dialog::{MessageButtons, MessageDialog, MessageType, ResponseId};
use crate::entry::Entry;
use crate::gdk_desktop::GdkScreen;
use crate::list_box::ListBox;
use crate::signal::HandlerId;
use crate::style_context::StyleEnvironment;
use crate::text_view::TextView;
use crate::widget::{Label, WeakWidgetState, WidgetState};
use crate::widget_box::WidgetBox;
use crate::widget_object::OwnedWidget;
use crate::window::Window;
use crate::window_group::WindowEnvironment;
use std::cell::{Cell, RefCell};
use std::fmt::Write as _;
use std::rc::Rc;

pub const INSPECTOR_TITLE: &str = "GTK Inspector";
const INSPECTOR_DEFAULT_WIDTH: i32 = 800;
const INSPECTOR_DEFAULT_HEIGHT: i32 = 600;
const INSPECTOR_SPACING: i16 = 6;
const INSPECTOR_INDENT: &str = "  ";
const INSPECTOR_CHECK_MARGIN: i16 = 10;
const INSPECTOR_OBJECTS_TAB: &str = "Objects";
const INSPECTOR_PROPERTIES_TAB: &str = "Properties";
const INSPECTOR_CSS_TAB: &str = "CSS";
const INSPECTOR_VISIBLE_LABEL: &str = "visible";
const INSPECTOR_SENSITIVE_LABEL: &str = "sensitive";
const INSPECTOR_NAME_LABEL: &str = "name";
const INSPECTOR_TOOLTIP_LABEL: &str = "tooltip-text";
const INSPECTOR_WARNING_PRIMARY: &str = "Do you want to use GTK Inspector?";
const INSPECTOR_WARNING_SECONDARY: &str = "GTK Inspector is an interactive debugger that lets you \
explore and modify the internals of any GTK application. Using it may cause the application to \
break or crash.";
const INSPECTOR_WARNING_CHECK: &str = "Don't show this message again";

/// The environment's debugger: the org.gtk.Settings.Debug keys (schema defaults: keybinding
/// disabled, warning enabled) and the lazily created inspector window.
pub(crate) struct InspectorState {
    keybinding_enabled: Cell<bool>,
    warning_enabled: Cell<bool>,
    window: RefCell<Option<InspectorWindow>>,
}

impl Default for InspectorState {
    fn default() -> Self {
        Self {
            keybinding_enabled: Cell::new(false),
            warning_enabled: Cell::new(true),
            window: RefCell::new(None),
        }
    }
}

/// The inspector: a live Objects list of the environment's widget trees, a Properties page that
/// edits the selected widget, and a CSS page applied at user priority to the inspected screens.
#[derive(Clone)]
pub struct InspectorWindow(Rc<InspectorInner>);

struct InspectorInner {
    window: Window,
    objects: ListBox,
    rows: RefCell<Vec<WeakWidgetState>>,
    hierarchy: RefCell<String>,
    selection: Label,
    selected: RefCell<Option<SelectedObject>>,
    visible: CheckButton,
    sensitive: CheckButton,
    name: Entry,
    tooltip: Entry,
    css_view: TextView,
    css: crate::css::CssProvider,
    css_screens: RefCell<Vec<(GdkScreen, StyleEnvironment)>>,
    watched: RefCell<Vec<(WeakWidgetState, HandlerId)>>,
    watched_windows: RefCell<Vec<(crate::window::WeakWindow, HandlerId)>>,
    registered_handler: Cell<Option<HandlerId>>,
    refresh_pending: Cell<bool>,
    refreshing: Cell<bool>,
    updating: Cell<bool>,
    warning: RefCell<Option<MessageDialog>>,
}

struct SelectedObject {
    widget: WeakWidgetState,
    handler: HandlerId,
}

impl InspectorInner {
    fn release_watches(&self) {
        for (widget, handler) in self.watched.borrow_mut().drain(..) {
            if let Some(widget) = widget.upgrade() {
                widget.disconnect_changed(handler);
            }
        }
        for (window, handler) in self.watched_windows.borrow_mut().drain(..) {
            if let Some(window) = window.upgrade() {
                window.disconnect_changed(handler);
            }
        }
        if let Some(selected) = self.selected.borrow_mut().take() {
            if let Some(widget) = selected.widget.upgrade() {
                widget.disconnect_changed(selected.handler);
            }
        }
    }
}

impl Drop for InspectorInner {
    fn drop(&mut self) {
        self.release_watches();
        if let Some(handler) = self.registered_handler.take() {
            self.window.environment().disconnect_registered(handler);
        }
        for (screen, environment) in self.css_screens.borrow_mut().drain(..) {
            environment.remove_css_provider_for_screen(&screen, &self.css);
        }
    }
}

fn widget_failure<E>(_: E) -> crate::window::WindowError {
    hierarchy_error()
}

fn labeled(text: &str, control: OwnedWidget) -> Result<WidgetBox, crate::window::WindowError> {
    let row = WidgetBox::new(
        crate::box_layout::BoxOrientation::Horizontal,
        INSPECTOR_SPACING,
    );
    let label = Label::new(text);
    label.widget().set_visible(true)?;
    row.pack_start(OwnedWidget::new(label), false, true, 0)
        .map_err(widget_failure)?;
    row.pack_start(control, true, true, 0)
        .map_err(widget_failure)?;
    row.widget().set_visible(true)?;
    Ok(row)
}

impl InspectorWindow {
    fn new(environment: &WindowEnvironment) -> Result<Self, crate::window::WindowError> {
        let window = Window::with_environment(environment)?;
        window.set_title(Some(INSPECTOR_TITLE))?;
        window.set_default_size(INSPECTOR_DEFAULT_WIDTH, INSPECTOR_DEFAULT_HEIGHT)?;
        let objects = ListBox::new();
        let selection = Label::new("");
        selection.set_selectable(true)?;
        let visible = CheckButton::new_with_label(INSPECTOR_VISIBLE_LABEL);
        let sensitive = CheckButton::new_with_label(INSPECTOR_SENSITIVE_LABEL);
        let name = Entry::new("").map_err(widget_failure)?;
        let tooltip = Entry::new("").map_err(widget_failure)?;
        let css_view = TextView::new().map_err(widget_failure)?;
        let properties = WidgetBox::new(
            crate::box_layout::BoxOrientation::Vertical,
            INSPECTOR_SPACING,
        );
        properties
            .pack_start(OwnedWidget::new(selection.clone()), false, true, 0)
            .map_err(widget_failure)?;
        for check in [&visible, &sensitive] {
            properties
                .pack_start(OwnedWidget::new(check.clone()), false, true, 0)
                .map_err(widget_failure)?;
        }
        for (text, entry) in [
            (INSPECTOR_NAME_LABEL, &name),
            (INSPECTOR_TOOLTIP_LABEL, &tooltip),
        ] {
            let row = labeled(text, OwnedWidget::new(entry.clone()))?;
            properties
                .pack_start(OwnedWidget::new(row), false, true, 0)
                .map_err(widget_failure)?;
        }
        let pages = crate::notebook::Notebook::new();
        for (content, tab) in [
            (OwnedWidget::new(objects.clone()), INSPECTOR_OBJECTS_TAB),
            (
                OwnedWidget::new(properties.clone()),
                INSPECTOR_PROPERTIES_TAB,
            ),
            (OwnedWidget::new(css_view.clone()), INSPECTOR_CSS_TAB),
        ] {
            let label = Label::new(tab);
            label.widget().set_visible(true)?;
            pages
                .append_page(&content, &OwnedWidget::new(label))
                .map_err(widget_failure)?;
        }
        for widget in [
            objects.widget(),
            selection.widget().clone(),
            visible.widget(),
            sensitive.widget(),
            name.widget(),
            tooltip.widget(),
            css_view.widget(),
            properties.widget(),
            pages.widget(),
        ] {
            widget.set_visible(true)?;
        }
        window.set_child(Some(&OwnedWidget::new(pages)))?;
        // GTK connects gtk_widget_hide_on_delete: closing the inspector only hides it.
        window
            .widget()
            .connect_specific_event(crate::widget::WidgetEventKind::Delete, |event| {
                event.widget.hide_on_delete().unwrap_or(true)
            })?;
        let inspector = Self(Rc::new(InspectorInner {
            window,
            objects,
            rows: RefCell::new(Vec::new()),
            hierarchy: RefCell::new(String::new()),
            selection,
            selected: RefCell::new(None),
            visible,
            sensitive,
            name,
            tooltip,
            css_view,
            css: crate::css::CssProvider::new(),
            css_screens: RefCell::new(Vec::new()),
            watched: RefCell::new(Vec::new()),
            watched_windows: RefCell::new(Vec::new()),
            registered_handler: Cell::new(None),
            refresh_pending: Cell::new(false),
            refreshing: Cell::new(false),
            updating: Cell::new(false),
            warning: RefCell::new(None),
        }));
        inspector.connect_controls()?;
        Ok(inspector)
    }

    fn connect_controls(&self) -> Result<(), crate::window::WindowError> {
        let inner = &self.0;
        let weak = Rc::downgrade(inner);
        inner.objects.connect_row_selected(move |row| {
            let (Some(inner), Some(row)) = (weak.upgrade(), row) else {
                return;
            };
            let inspector = InspectorWindow(inner);
            let target = usize::try_from(row.index())
                .ok()
                .and_then(|index| inspector.0.rows.borrow().get(index).cloned())
                .and_then(|weak| weak.upgrade());
            if let Some(target) = target {
                let _ = inspector.select_widget(&target);
            }
        });
        for (check, sensitive) in [(&inner.visible, false), (&inner.sensitive, true)] {
            let weak = Rc::downgrade(inner);
            check
                .connect_toggled(move |change| {
                    let Some(inner) = weak.upgrade() else {
                        return;
                    };
                    let target = InspectorWindow(inner.clone()).selected_widget();
                    if let (false, Some(target)) = (inner.updating.get(), target) {
                        let _ = if sensitive {
                            target.set_sensitive(change.current)
                        } else {
                            target.set_visible(change.current)
                        };
                    }
                })
                .map_err(widget_failure)?;
        }
        for (entry, tooltip) in [(&inner.name, false), (&inner.tooltip, true)] {
            let weak = Rc::downgrade(inner);
            let source = entry.clone();
            entry.connect_activate(move |_| {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let inspector = InspectorWindow(inner);
                let (Some(target), Ok(text)) = (inspector.selected_widget(), source.get_text())
                else {
                    return;
                };
                let value = (!text.is_empty()).then_some(text.as_str());
                let _ = if tooltip {
                    target.set_tooltip_text(value)
                } else {
                    target.set_name(value)
                };
                let _ = inspector.update_properties();
            });
        }
        let weak = Rc::downgrade(inner);
        inner.css_view.get_buffer().connect_changed(move |_| {
            if let Some(inner) = weak.upgrade() {
                InspectorWindow(inner).apply_css();
            }
        });
        let weak = Rc::downgrade(inner);
        inner.window.widget().connect_specific_event(
            crate::widget::WidgetEventKind::FocusIn,
            move |_| {
                if let Some(inner) = weak.upgrade() {
                    InspectorWindow(inner).queue_refresh();
                }
                false
            },
        )?;
        let weak = Rc::downgrade(inner);
        let handler = inner.window.environment().connect_registered(move |_| {
            if let Some(inner) = weak.upgrade() {
                InspectorWindow(inner).queue_refresh();
            }
        });
        inner.registered_handler.set(Some(handler));
        Ok(())
    }

    pub fn window(&self) -> Window {
        self.0.window.clone()
    }

    pub fn warning_dialog(&self) -> Option<MessageDialog> {
        self.0.warning.borrow().clone()
    }

    /// The Objects list text: one line per widget, indented by depth.
    pub fn hierarchy_text(&self) -> String {
        self.0.hierarchy.borrow().clone()
    }

    pub fn selected_text(&self) -> String {
        self.0.selection.label()
    }

    pub fn selected_widget(&self) -> Option<WidgetState> {
        let selected = self.0.selected.borrow();
        selected
            .as_ref()
            .and_then(|selected| selected.widget.upgrade())
    }

    pub fn css_buffer(&self) -> crate::text_buffer::TextBuffer {
        self.0.css_view.get_buffer()
    }

    fn excluded(&self, toplevel: &Window) -> bool {
        let id = toplevel.owner_id();
        let warning = self
            .warning_dialog()
            .map(|dialog| dialog.dialog().window().owner_id());
        id == self.0.window.owner_id() || Some(id) == warning
    }

    // Coalesces refresh requests onto the environment's event context, or runs one now.
    fn queue_refresh(&self) {
        if self.0.refresh_pending.replace(true) {
            return;
        }
        let services = self.0.window.environment().native_services();
        let Some(services) = services else {
            self.0.refresh_pending.set(false);
            let _ = self.refresh();
            return;
        };
        let weak = Rc::downgrade(&self.0);
        services.events.context().spawn_local(async move {
            if let Some(inner) = weak.upgrade() {
                inner.refresh_pending.set(false);
                let _ = InspectorWindow(inner).refresh();
            }
        });
    }

    /// Rebuilds the Objects list from every live toplevel except the inspector and its warning,
    /// re-watches the listed widgets and windows, and keeps the selected widget's row selected.
    pub fn refresh(&self) -> Result<(), crate::widget::WidgetError> {
        if self.0.refreshing.replace(true) {
            return Ok(());
        }
        let result = self.rebuild();
        self.0.refreshing.set(false);
        result
    }

    fn rebuild(&self) -> Result<(), crate::widget::WidgetError> {
        let inner = &self.0;
        for (widget, handler) in inner.watched.borrow_mut().drain(..) {
            if let Some(widget) = widget.upgrade() {
                widget.disconnect_changed(handler);
            }
        }
        for (window, handler) in inner.watched_windows.borrow_mut().drain(..) {
            if let Some(window) = window.upgrade() {
                window.disconnect_changed(handler);
            }
        }
        for row in inner.objects.rows() {
            let _ = inner.objects.remove(&row);
        }
        let mut lines = Vec::new();
        for toplevel in inner.window.environment().list_toplevels() {
            if self.excluded(&toplevel) {
                continue;
            }
            let weak = Rc::downgrade(inner);
            let handler = toplevel.connect_changed(move |_| {
                if let Some(inner) = weak.upgrade() {
                    InspectorWindow(inner).queue_refresh();
                }
            });
            inner
                .watched_windows
                .borrow_mut()
                .push((toplevel.downgrade(), handler));
            collect_subtree(&toplevel.widget(), 0, &mut lines)?;
        }
        let selected = self.selected_widget();
        let mut rows = Vec::with_capacity(lines.len());
        let mut text = String::new();
        let mut selected_row = None;
        for (widget, line) in lines {
            text.push_str(&line);
            text.push('\n');
            let label = Label::new(line.as_str());
            label.widget().set_visible(true)?;
            let row = inner
                .objects
                .insert(OwnedWidget::new(label), -1)
                .map_err(|_| crate::widget::WidgetError::HierarchyUnavailable)?;
            row.widget().set_visible(true)?;
            if selected
                .as_ref()
                .is_some_and(|current| current.shares_state_with(&widget))
            {
                selected_row = Some(row);
            }
            let weak = Rc::downgrade(inner);
            let handler = widget.connect_changed(move |_| {
                if let Some(inner) = weak.upgrade() {
                    InspectorWindow(inner).queue_refresh();
                }
            })?;
            inner
                .watched
                .borrow_mut()
                .push((widget.downgrade(), handler));
            rows.push(widget.downgrade());
        }
        inner.rows.replace(rows);
        inner.hierarchy.replace(text);
        if let Some(row) = selected_row {
            inner.updating.set(true);
            let result = inner.objects.select_row(Some(&row));
            inner.updating.set(false);
            result.map_err(|_| crate::widget::WidgetError::HierarchyUnavailable)?;
        }
        self.admit_css();
        Ok(())
    }

    /// GTK select_widget_under_pointer: the deepest widget of the pointer's native window
    /// whose allocation contains the pointer becomes the selected object.
    pub async fn select_widget_under_pointer(&self) -> Result<Option<WidgetState>, InspectorError> {
        let environment = self.0.window.environment();
        let services = environment
            .native_services()
            .ok_or(InspectorError::MissingServices)?;
        let Some(pointer) = services
            .displays
            .window_at_pointer()
            .await
            .map_err(InspectorError::Pointer)?
        else {
            return Ok(None);
        };
        let crate::gdk_window::GdkWindowParent::Window(native) = pointer.window else {
            return Ok(None);
        };
        let Some(widget) = native
            .get_user_data()
            .and_then(|data| data.downcast::<crate::widget::WeakWidgetState>().ok())
            .and_then(|weak| weak.upgrade())
        else {
            return Ok(None);
        };
        let selected = widget_at(&widget, f64::from(pointer.x), f64::from(pointer.y));
        self.select_widget(&selected)?;
        Ok(Some(selected))
    }

    /// Makes the widget the selected object: its Properties page shows and edits its current
    /// state and follows its later changes until another widget is selected.
    pub fn select_widget(&self, widget: &WidgetState) -> Result<(), crate::widget::WidgetError> {
        if self
            .selected_widget()
            .is_some_and(|current| current.shares_state_with(widget))
        {
            return self.update_properties();
        }
        let previous = self.0.selected.borrow_mut().take();
        if let Some(previous) = previous {
            if let Some(widget) = previous.widget.upgrade() {
                widget.disconnect_changed(previous.handler);
            }
        }
        let weak = Rc::downgrade(&self.0);
        let handler = widget.connect_changed(move |_| {
            if let Some(inner) = weak.upgrade() {
                let _ = InspectorWindow(inner).update_properties();
            }
        })?;
        self.0.selected.replace(Some(SelectedObject {
            widget: widget.downgrade(),
            handler,
        }));
        self.update_properties()
    }

    fn update_properties(&self) -> Result<(), crate::widget::WidgetError> {
        let Some(widget) = self.selected_widget() else {
            return self.0.selection.set_text(String::new());
        };
        let mut text = String::new();
        describe_widget(&widget, 0, &mut text);
        let area = widget.allocation();
        let classes = widget
            .get_style_context()
            .map(|context| context.list_classes().join(" "))
            .unwrap_or_default();
        let _ = write!(
            text,
            "allocation {}x{}+{}+{}\nrealized {}\nstyle classes {classes}",
            area.width,
            area.height,
            area.x,
            area.y,
            widget.get_realized(),
        );
        self.0.selection.set_text(text)?;
        self.0.updating.set(true);
        let result = self.sync_controls(&widget);
        self.0.updating.set(false);
        result
    }

    fn sync_controls(&self, widget: &WidgetState) -> Result<(), crate::widget::WidgetError> {
        self.0.visible.set_active(widget.is_visible())?;
        self.0.sensitive.set_active(widget.is_sensitive())?;
        let failure = |_| crate::widget::WidgetError::HierarchyUnavailable;
        self.0.name.set_text(&widget.get_name()).map_err(failure)?;
        let tooltip = widget.get_tooltip_text().unwrap_or_default();
        self.0.tooltip.set_text(&tooltip).map_err(failure)
    }

    // The CSS page provider joins every inspected screen's style environment at user priority.
    fn admit_css(&self) {
        for toplevel in self.0.window.environment().list_toplevels() {
            let Ok(context) = toplevel.widget().get_style_context() else {
                continue;
            };
            let (Some(screen), Some(environment)) =
                (context.get_screen(), context.get_style_environment())
            else {
                continue;
            };
            let mut admitted = self.0.css_screens.borrow_mut();
            if admitted
                .iter()
                .any(|(known, store)| *known == screen && store.same_environment(&environment))
            {
                continue;
            }
            environment.add_css_provider_for_screen(
                &screen,
                &self.0.css,
                crate::settings::STYLE_PROVIDER_PRIORITY_USER,
            );
            admitted.push((screen, environment));
        }
    }

    fn apply_css(&self) {
        self.admit_css();
        let text = self.0.css_view.get_buffer().text();
        self.0
            .css
            .load_from_data_keeping_valid(&text, crate::settings::STYLE_PROVIDER_PRIORITY_USER);
    }
}

#[derive(Debug)]
pub enum InspectorError {
    MissingServices,
    Window(crate::window::WindowError),
    Pointer(crate::gdk_device::GdkDeviceQueryError),
    Widget(crate::widget::WidgetError),
}

impl std::fmt::Display for InspectorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "inspector: {self:?}")
    }
}

impl std::error::Error for InspectorError {}

impl From<crate::widget::WidgetError> for InspectorError {
    fn from(error: crate::widget::WidgetError) -> Self {
        Self::Widget(error)
    }
}

fn hierarchy_error() -> crate::window::WindowError {
    crate::window::WindowError::Widget(crate::widget::WidgetError::HierarchyUnavailable)
}

fn describe_widget(widget: &WidgetState, depth: usize, text: &mut String) {
    let name = widget.get_name();
    let _ = writeln!(
        text,
        "{}{} \"{}\"{}{}",
        INSPECTOR_INDENT.repeat(depth),
        widget.style_class().get_type_name(),
        name,
        if widget.is_visible() { "" } else { " hidden" },
        if widget.get_mapped() { " mapped" } else { "" },
    );
}

/// Depth-first widgets of a tree, each with its indented description line.
fn collect_subtree(
    widget: &WidgetState,
    depth: usize,
    lines: &mut Vec<(WidgetState, String)>,
) -> Result<(), crate::widget::WidgetError> {
    let mut line = String::new();
    describe_widget(widget, depth, &mut line);
    lines.push((widget.clone(), line.trim_end().to_owned()));
    let Some(body) = widget.capture_owned_body()? else {
        return Ok(());
    };
    for child in body.all_children()? {
        collect_subtree(&child.widget_state(), depth + 1, lines)?;
    }
    Ok(())
}

/// Descends through children sharing the parent's window whose allocation holds the point.
fn widget_at(widget: &WidgetState, x: f64, y: f64) -> WidgetState {
    let mut current = widget.clone();
    loop {
        let children = current
            .capture_owned_body()
            .ok()
            .flatten()
            .and_then(|body| body.all_children().ok())
            .unwrap_or_default();
        let next = children
            .iter()
            .rev()
            .map(OwnedWidget::widget_state)
            .find(|child| {
                let area = child.allocation();
                child.get_mapped()
                    && !child.get_has_window()
                    && x >= f64::from(area.x)
                    && y >= f64::from(area.y)
                    && x < f64::from(area.x) + f64::from(area.width)
                    && y < f64::from(area.y) + f64::from(area.height)
            });
        match next {
            Some(child) => current = child,
            None => return current,
        }
    }
}

impl WindowEnvironment {
    /// The org.gtk.Settings.Debug enable-inspector-keybinding key (default false).
    pub fn inspector_keybinding_enabled(&self) -> bool {
        self.debugging().keybinding_enabled.get()
    }

    pub fn set_inspector_keybinding_enabled(&self, enabled: bool) {
        self.debugging().keybinding_enabled.set(enabled);
    }

    /// The org.gtk.Settings.Debug inspector-warning key (default true).
    pub fn inspector_warning(&self) -> bool {
        self.debugging().warning_enabled.get()
    }

    pub fn set_inspector_warning(&self, enabled: bool) {
        self.debugging().warning_enabled.set(enabled);
    }

    pub fn inspector(&self) -> Option<InspectorWindow> {
        self.debugging().window.borrow().clone()
    }
}

/// gtk_window_set_debugging: creates the inspector (and warning) on first use, selecting the
/// widget under the pointer then if asked; enabling refreshes and shows both, disabling hides them.
pub(crate) fn set_debugging(
    environment: &WindowEnvironment,
    enable: bool,
    select: bool,
    warn: bool,
) -> Result<(), InspectorError> {
    let state = environment.debugging();
    let existing = state.window.borrow().clone();
    let (inspector, created) = match existing {
        Some(inspector) => (inspector, false),
        None => {
            let inspector = InspectorWindow::new(environment).map_err(InspectorError::Window)?;
            if warn {
                let dialog = create_warning(environment, &inspector)?;
                inspector.0.warning.replace(Some(dialog));
            }
            state.window.replace(Some(inspector.clone()));
            (inspector, true)
        }
    };
    let dialog = inspector.warning_dialog();
    if !enable {
        if let Some(dialog) = &dialog {
            dialog.dialog().window().widget().hide()?;
        }
        return Ok(inspector.0.window.widget().hide()?);
    }
    inspector.refresh()?;
    inspector.0.window.widget().show()?;
    if let Some(dialog) = &dialog {
        dialog.dialog().window().widget().show()?;
    }
    if select && created {
        if let Some(services) = environment.native_services() {
            let weak = Rc::downgrade(&inspector.0);
            services.events.context().spawn_local(async move {
                if let Some(inner) = weak.upgrade() {
                    let _ = InspectorWindow(inner).select_widget_under_pointer().await;
                }
            });
        }
    }
    Ok(())
}

/// The modal, destroy-with-parent question: Cancel (NO) destroys the inspector; OK (YES) with
/// the check active clears the inspector-warning key.
fn create_warning(
    environment: &WindowEnvironment,
    inspector: &InspectorWindow,
) -> Result<MessageDialog, InspectorError> {
    let failure = |_: crate::dialog::DialogWindowError| InspectorError::Window(hierarchy_error());
    let flags = crate::dialog::DialogFlags {
        modal: true,
        destroy_with_parent: true,
        use_header_bar: false,
    };
    let dialog = MessageDialog::with_flags(
        Some(&inspector.0.window),
        flags,
        MessageType::Question,
        MessageButtons::None,
        INSPECTOR_WARNING_PRIMARY,
    )
    .map_err(failure)?;
    dialog
        .format_secondary_text(Some(INSPECTOR_WARNING_SECONDARY))
        .map_err(failure)?;
    let check = crate::check_button::CheckButton::new_with_label(INSPECTOR_WARNING_CHECK);
    check
        .widget()
        .set_margin_start(INSPECTOR_CHECK_MARGIN)
        .map_err(|_| InspectorError::Window(hierarchy_error()))?;
    check.widget().set_visible(true)?;
    dialog
        .get_message_area()
        .pack_start(OwnedWidget::new(check.clone()), false, true, 0)
        .map_err(|_| InspectorError::Window(hierarchy_error()))?;
    dialog
        .dialog()
        .add_button("_Cancel", ResponseId::NO)
        .map_err(failure)?;
    dialog
        .dialog()
        .add_button("_OK", ResponseId::YES)
        .map_err(failure)?;
    let environment = environment.clone();
    dialog.dialog().connect_response(move |(dialog, response)| {
        let remember = check.is_active();
        dialog.window().widget().destroy();
        let state = environment.debugging();
        let inspector = state.window.borrow().clone();
        if let Some(inspector) = &inspector {
            inspector.0.warning.replace(None);
        }
        if *response == ResponseId::NO {
            let retired = state.window.replace(None);
            if let Some(retired) = retired {
                retired.0.window.widget().destroy();
            }
        } else if remember {
            state.warning_enabled.set(false);
        }
    });
    Ok(dialog)
}

/// GTK gtk_window_enable_debugging: refused (false) unless the keybinding key is enabled; a
/// toggle hides only a visible inspector window or shows it, otherwise it shows and selects.
pub(crate) fn enable_debugging(window: &Window, toggle: bool) -> bool {
    let environment = window.environment();
    if !environment.inspector_keybinding_enabled() {
        return false;
    }
    let warn = environment.inspector_warning();
    let visible = environment
        .inspector()
        .is_some_and(|inspector| inspector.0.window.widget().is_visible());
    let result = if toggle && visible {
        environment
            .inspector()
            .map_or(Ok(()), |inspector| inspector.0.window.widget().hide())
            .map_err(InspectorError::Widget)
    } else if toggle {
        set_debugging(&environment, true, false, warn)
    } else {
        set_debugging(&environment, true, true, warn)
    };
    drop(result);
    true
}
