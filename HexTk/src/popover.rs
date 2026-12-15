//! Module: hex_toolkit.popover
//! Purpose: Own anchored popup content, logical placement and explicit dismissal.
//! Created: 2026-10-27
//! Architecture: A WidgetBox owns content; the anchor is weak and parent claims connect it to
//! the Window group. Menu models are tracked incrementally as GtkMenuSectionBox pages of a Stack
//! with ModelButton rows; PopoverMenu owns named pages and submenu forwarding. Show/hide drive
//! modality; a frame-clock tick runs the fade/slide transition.
//! Provenance: GTK3.24.52 gtkpopover.c/gtkpopovermenu.c, GTK contributors,
//! LGPL-2.0-or-later; independently implemented Rust ownership.

use crate::box_layout::BoxOrientation;
use crate::geometry::{GdkRectangle, PixelRect};
use crate::identity::OwnerId;
use crate::signal::{HandlerId, Signal};
use crate::vector_path::PathFillRule;
use crate::widget::{
    WeakWidgetState, WidgetChange, WidgetClass, WidgetClassError, WidgetDraw, WidgetError,
    WidgetNativeClassFuture, WidgetNativeError, WidgetParentLifecycleKind, WidgetParentTransition,
    WidgetState,
};
use crate::widget_box::{WidgetBox, WidgetBoxChildId, WidgetBoxError};
use crate::widget_layout::{
    WidgetAlignment, WidgetAxisAllocation, WidgetAxisSize, WidgetBaselines, WidgetLayoutAxis,
    WidgetLayoutDirection, WidgetLayoutError, WidgetMargins, WidgetRequestMode,
};
use crate::widget_object::{OwnedWidget, WidgetObject};
use crate::window::{WeakWindow, WindowDefaultTarget};
use crate::window_group::WindowGroup;
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

const POPOVER_MAIN_PAGE: &str = "main";
const POPOVER_TRANSITION_DIFF: f64 = 20.0;
const POPOVER_TRANSITION_DURATION_US: f64 = 150_000.0;
const POPOVER_ANIMATION_SETTING: &str = "gtk-enable-animations";
const POPOVER_OPAQUE: f64 = 1.0;
/// GtkPositionType order; it breaks overshoot ties in gtk_popover_update_position.
const POPOVER_POSITIONS: [PopoverPosition; 4] = [
    PopoverPosition::Left,
    PopoverPosition::Right,
    PopoverPosition::Top,
    PopoverPosition::Bottom,
];
/// Events of the popover's own window: gtk_popover_realize's mask plus the widget's events.
const POPOVER_WINDOW_EVENTS: crate::gdk_event::GdkEventMask =
    crate::gdk_event::GdkEventMask::EXPOSURE
        .union(crate::gdk_event::GdkEventMask::BUTTON_PRESS)
        .union(crate::gdk_event::GdkEventMask::BUTTON_RELEASE)
        .union(crate::gdk_event::GdkEventMask::BUTTON_MOTION)
        .union(crate::gdk_event::GdkEventMask::ENTER_NOTIFY)
        .union(crate::gdk_event::GdkEventMask::LEAVE_NOTIFY);

#[derive(Debug)]
pub enum PopoverModelError {
    Popover(PopoverError),
    Widget(WidgetError),
    Box(WidgetBoxError),
    Stack(crate::stack::StackError),
    Button(crate::model_button::ModelButtonError),
    Action(crate::action::ActionError),
    WidgetStyle(crate::widget::WidgetStyleError),
    Style(crate::style_context::StyleContextError),
    Label(crate::widget::LabelPolicyError),
    Layout(WidgetLayoutError),
    InvalidNamespace,
    DetachedStack,
}

impl std::fmt::Display for PopoverModelError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "popover model: {self:?}")
    }
}

impl std::error::Error for PopoverModelError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Popover(error) => Some(error),
            Self::Widget(error) => Some(error),
            Self::Box(error) => Some(error),
            Self::Stack(error) => Some(error),
            Self::Button(error) => Some(error),
            Self::Action(error) => Some(error),
            Self::WidgetStyle(error) => Some(error),
            Self::Style(error) => Some(error),
            Self::Label(error) => Some(error),
            Self::Layout(error) => Some(error),
            _ => None,
        }
    }
}

macro_rules! model_error_from {
    ($($variant:ident($source:ty)),* $(,)?) => {
        $(impl From<$source> for PopoverModelError {
            fn from(error: $source) -> Self {
                Self::$variant(error)
            }
        })*
    };
}

model_error_from!(
    Popover(PopoverError),
    Widget(WidgetError),
    Box(WidgetBoxError),
    Stack(crate::stack::StackError),
    Button(crate::model_button::ModelButtonError),
    Action(crate::action::ActionError),
    WidgetStyle(crate::widget::WidgetStyleError),
    Style(crate::style_context::StyleContextError),
    Label(crate::widget::LabelPolicyError),
    Layout(WidgetLayoutError),
);

struct PopoverModelWatch {
    model: crate::application::ApplicationMenu,
    handler: HandlerId,
}

impl Drop for PopoverModelWatch {
    fn drop(&mut self) {
        self.model.disconnect_changed(self.handler);
    }
}

// Dropping a binding disconnects every model and action watch it installed.
struct PopoverModelBinding {
    model: crate::application::ApplicationMenu,
    namespace: Option<String>,
    icon_provider: Option<Rc<dyn crate::image::ImageIconProvider>>,
    stack: RefCell<Option<crate::stack::Stack>>,
    main: RefCell<Option<Rc<PopoverSection>>>,
    action_watches: RefCell<PopoverModelActionWatches>,
    refreshing_actions: Cell<bool>,
    actions_dirty: Cell<bool>,
    separator_sync: RefCell<Option<crate::context::RuntimeTimer>>,
}

impl PopoverModelBinding {
    // Every tracked row: the rows of the main page and, recursively, of its submenu pages.
    fn items(&self) -> Vec<Rc<PopoverModelItem>> {
        let mut items = Vec::new();
        if let Some(main) = self.main.borrow().as_ref() {
            main.collect_items(&mut items);
        }
        items
    }

    fn pages(&self) -> Vec<Rc<PopoverSection>> {
        let mut pages = Vec::new();
        if let Some(main) = self.main.borrow().as_ref() {
            pages.push(main.clone());
            main.collect_pages(&mut pages);
        }
        pages
    }
}

#[derive(Default)]
struct PopoverModelActionWatches {
    widgets: Vec<PopoverModelWidgetWatch>,
    groups: Vec<(crate::action::WidgetActionGroup, HandlerId)>,
    legacy: Vec<(crate::action::Action, HandlerId)>,
}

impl Drop for PopoverModelActionWatches {
    fn drop(&mut self) {
        for (group, handler) in self.groups.drain(..) {
            group.disconnect(handler);
        }
        for (action, handler) in self.legacy.drain(..) {
            action.disconnect(handler);
        }
    }
}

struct PopoverModelWidgetWatch {
    widget: WeakWidgetState,
    binding: HandlerId,
    parent: HandlerId,
    hierarchy: HandlerId,
}

impl Drop for PopoverModelWidgetWatch {
    fn drop(&mut self) {
        if let Some(widget) = self.widget.upgrade() {
            widget.disconnect_action_binding_changed(self.binding);
            widget.disconnect_parent_lifecycle(WidgetParentLifecycleKind::ParentSet, self.parent);
            widget.disconnect_parent_lifecycle(
                WidgetParentLifecycleKind::HierarchyChanged,
                self.hierarchy,
            );
        }
    }
}

// A model item's resolved action binding: name, target and the group found from its ancestry.
struct PopoverModelItemAction {
    item: Rc<PopoverModelItem>,
    ancestry: Vec<WidgetState>,
    name: Option<String>,
    target: Option<crate::action::WidgetActionTarget>,
    group: Option<crate::action::WidgetActionGroup>,
}

impl PopoverModelItemAction {
    fn resolve(item: &Rc<PopoverModelItem>) -> Result<Self, PopoverModelError> {
        let widget = item.button.widget();
        let mut ancestry = Vec::new();
        let mut node = Some(widget.clone());
        while let Some(widget) = node {
            node = widget.checked_container_parent()?;
            ancestry.push(widget);
        }
        let name = widget.get_action_name();
        let prefix = name.as_deref().and_then(|name| name.split_once('.'));
        let group = match prefix {
            Some((prefix, _)) => widget.get_action_group(prefix)?,
            None => None,
        };
        Ok(Self {
            item: item.clone(),
            ancestry,
            name,
            target: widget.get_action_target_value(),
            group,
        })
    }
}

struct PopoverModelItem {
    button: crate::model_button::ModelButton,
    legacy: Option<crate::action::Action>,
    hidden_when: crate::application::ApplicationMenuHideWhen,
    submenu: bool,
}

// The opener row of a submenu page being built and what the page tracks.
struct PopoverSubmenu<'a> {
    stack: &'a crate::stack::Stack,
    parent: &'a PopoverSection,
    opener: &'a crate::model_button::ModelButton,
    label: &'a str,
    icon: Option<&'a std::sync::Arc<crate::image::ImageGicon>>,
    model: &'a crate::application::ApplicationMenu,
    action: Option<String>,
    namespace: Option<String>,
}

// A submenu page of the model Stack and its Stack child.
struct PopoverPage {
    section: Rc<PopoverSection>,
    child: crate::stack::StackChildId,
}

enum PopoverNode {
    Row {
        item: Rc<PopoverModelItem>,
        child: WidgetBoxChildId,
        page: Option<PopoverPage>,
    },
    Section {
        section: Rc<PopoverSection>,
        child: WidgetBoxChildId,
    },
}

impl PopoverNode {
    fn child(&self) -> WidgetBoxChildId {
        match self {
            Self::Row { child, .. } | Self::Section { child, .. } => *child,
        }
    }
}

/// GtkMenuSectionBox: rows and nested sections in the item box, a nested separator or heading at
/// the start; rows use namespace, and a collapsible box hides while it shows no item.
struct PopoverSection {
    outer: WidgetBox,
    namespace: Option<String>,
    collapsible: bool,
    item_box: WidgetBox,
    separator: Option<OwnedWidget>,
    separator_child: Cell<Option<WidgetBoxChildId>>,
    labeled: bool,
    depth: usize,
    iconic: bool,
    page_name: String,
    nodes: RefCell<Vec<PopoverNode>>,
    watch: RefCell<Option<PopoverModelWatch>>,
}

impl PopoverSection {
    // A page passes no separator; a nested section passes its separator and whether it is
    // labeled.
    fn new(
        page_name: &str,
        depth: usize,
        iconic: bool,
        separator: Option<(OwnedWidget, bool)>,
        namespace: Option<String>,
    ) -> Result<Rc<Self>, PopoverModelError> {
        let outer = WidgetBox::new(BoxOrientation::Vertical, 0);
        let item_box = WidgetBox::new(BoxOrientation::Vertical, 0);
        outer.pack_end(OwnedWidget::new(item_box.clone()), false, false, 0)?;
        item_box.widget().show()?;
        outer.widget().show()?;
        let labeled = separator.as_ref().is_some_and(|(_, labeled)| *labeled);
        Ok(Rc::new(Self {
            outer,
            namespace,
            collapsible: depth > 0 || page_name == POPOVER_MAIN_PAGE,
            item_box,
            separator: separator.map(|(widget, _)| widget),
            separator_child: Cell::new(None),
            labeled,
            depth,
            iconic,
            page_name: page_name.to_owned(),
            nodes: RefCell::new(Vec::new()),
            watch: RefCell::new(None),
        }))
    }

    // Toplevel page boxes carry GTK's ten-pixel margin on every side. The main page is the
    // separator-synced toplevel box and collapses when empty; submenu pages always stay shown.
    fn new_page(page_name: &str, namespace: Option<String>) -> Result<Rc<Self>, PopoverModelError> {
        let page = Self::new(page_name, 0, false, None, namespace)?;
        page.outer.widget().set_margins(WidgetMargins {
            left: POPOVER_SECTION_MARGIN,
            right: POPOVER_SECTION_MARGIN,
            top: POPOVER_SECTION_MARGIN,
            bottom: POPOVER_SECTION_MARGIN,
        })?;
        Ok(page)
    }

    // An iconic item box gives every child an equal expanding share.
    fn pack_node(&self, child: OwnedWidget) -> Result<WidgetBoxChildId, PopoverModelError> {
        if self.iconic {
            Ok(self.item_box.pack_start(child, true, true, 0)?)
        } else {
            Ok(self.item_box.add(child)?)
        }
    }

    fn collect_items(&self, items: &mut Vec<Rc<PopoverModelItem>>) {
        for node in self.nodes.borrow().iter() {
            match node {
                PopoverNode::Row { item, page, .. } => {
                    items.push(item.clone());
                    if let Some(page) = page {
                        page.section.collect_items(items);
                    }
                }
                PopoverNode::Section { section, .. } => section.collect_items(items),
            }
        }
    }

    fn collect_pages(&self, pages: &mut Vec<Rc<PopoverSection>>) {
        for node in self.nodes.borrow().iter() {
            match node {
                PopoverNode::Row {
                    page: Some(page), ..
                } => {
                    pages.push(page.section.clone());
                    page.section.collect_pages(pages);
                }
                PopoverNode::Section { section, .. } => section.collect_pages(pages),
                PopoverNode::Row { page: None, .. } => {}
            }
        }
    }

    /// gtk_menu_section_box_sync_separators: empty boxes hide; separators need items and a label
    /// or earlier items at depth one or less, else iconic or shallow boxes get a top margin.
    fn sync_separators(&self, counted: &mut usize) -> Result<(), PopoverModelError> {
        let before = *counted;
        let nodes: Vec<_> = self
            .nodes
            .borrow()
            .iter()
            .map(|node| match node {
                PopoverNode::Row { item, .. } => Err(item.button.widget()),
                PopoverNode::Section { section, .. } => Ok(section.clone()),
            })
            .collect();
        for node in nodes {
            match node {
                Err(widget) => *counted += usize::from(widget.is_visible()),
                Ok(section) => section.sync_separators(counted)?,
            }
        }
        let filled = *counted > before;
        if self.collapsible && self.outer.widget().is_visible() != filled {
            self.outer.widget().set_visible(filled)?;
        }
        let Some(separator) = &self.separator else {
            return Ok(());
        };
        let condition = self.labeled || (before > 0 && self.depth <= 1);
        let wanted = condition && filled;
        let margin = !wanted && (self.depth <= 1 || self.iconic) && before > 0 && filled;
        let top = if margin { POPOVER_SECTION_MARGIN } else { 0 };
        if self.item_box.widget().margin_top() != top {
            self.item_box.widget().set_margin_top(top)?;
        }
        match (wanted, self.separator_child.get()) {
            (true, None) => {
                let child = self.outer.pack_start(separator.clone(), false, false, 0)?;
                self.separator_child.set(Some(child));
            }
            (false, Some(child)) => {
                self.outer.remove(child)?;
                self.separator_child.set(None);
            }
            _ => {}
        }
        Ok(())
    }
}

// Removes a node's widget from its box and destroys it; a submenu row also retires its page.
fn retire_popover_node(
    stack: Option<&crate::stack::Stack>,
    item_box: &WidgetBox,
    node: PopoverNode,
) -> Result<(), PopoverModelError> {
    item_box.remove(node.child())?;
    match node {
        PopoverNode::Row { item, page, .. } => {
            item.button.widget().destroy();
            if let Some(page) = page {
                retire_popover_page(stack, page)?;
            }
        }
        PopoverNode::Section { section, .. } => {
            section.watch.borrow_mut().take();
            let nodes = std::mem::take(&mut *section.nodes.borrow_mut());
            for node in nodes {
                retire_popover_node(stack, &section.item_box, node)?;
            }
            section.outer.widget().destroy();
        }
    }
    Ok(())
}

fn retire_popover_page(
    stack: Option<&crate::stack::Stack>,
    page: PopoverPage,
) -> Result<(), PopoverModelError> {
    let section = page.section;
    section.watch.borrow_mut().take();
    let nodes = std::mem::take(&mut *section.nodes.borrow_mut());
    for node in nodes {
        retire_popover_node(stack, &section.item_box, node)?;
    }
    if let Some(stack) = stack {
        stack.remove(page.child)?;
    }
    section.outer.widget().destroy();
    Ok(())
}

const POPOVER_SECTION_MARGIN: i16 = 10;
const POPOVER_SEPARATOR_MARGIN: i16 = 3;
const POPOVER_HORIZONTAL_BUTTONS: &str = "horizontal-buttons";

impl Popover {
    pub fn new_from_model(
        relative: Option<&WidgetState>,
        model: &crate::application::ApplicationMenu,
    ) -> Result<Self, PopoverModelError> {
        let popover = Self::new(relative)?;
        popover.bind_model(Some(model), None)?;
        Ok(popover)
    }

    fn model_binding(&self) -> Option<Rc<PopoverModelBinding>> {
        self.0.model_binding.borrow().clone()
    }

    pub fn bound_model(&self) -> Option<crate::application::ApplicationMenu> {
        self.model_binding().map(|binding| binding.model.clone())
    }

    /// The model's Stack while it is still the popover content.
    pub fn model_stack(&self) -> Option<crate::stack::Stack> {
        let stack = self.model_binding()?.stack.borrow().clone()?;
        let child = self.child()?;
        child
            .widget_state()
            .shares_state_with(&stack.widget())
            .then_some(stack)
    }

    /// Error from a model refresh or menu action run by a signal handler.
    pub fn take_model_error(&self) -> Option<PopoverModelError> {
        self.0.model_error.borrow_mut().take()
    }

    fn store_model_error(&self, error: PopoverModelError) {
        self.0.model_error.replace(Some(error));
    }

    pub fn bind_model(
        &self,
        model: Option<&crate::application::ApplicationMenu>,
        action_namespace: Option<&str>,
    ) -> Result<(), PopoverModelError> {
        self.bind_model_with_icons(model, action_namespace, None)
    }

    /// gtk_popover_bind_model: destroys the child, then a Stack whose "main" page tracks the
    /// model; items-changed of any tracked level edits only that level's rows.
    pub fn bind_model_with_icons(
        &self,
        model: Option<&crate::application::ApplicationMenu>,
        action_namespace: Option<&str>,
        icon_provider: Option<Rc<dyn crate::image::ImageIconProvider>>,
    ) -> Result<(), PopoverModelError> {
        self.live()?;
        if action_namespace.is_some_and(|namespace| {
            namespace.is_empty()
                || !namespace
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.'))
        }) {
            return Err(PopoverModelError::InvalidNamespace);
        }
        let binding = model.map(|model| {
            Rc::new(PopoverModelBinding {
                model: model.clone(),
                namespace: action_namespace.map(str::to_owned),
                icon_provider,
                stack: RefCell::new(None),
                main: RefCell::new(None),
                action_watches: RefCell::new(PopoverModelActionWatches::default()),
                refreshing_actions: Cell::new(false),
                actions_dirty: Cell::new(false),
                separator_sync: RefCell::new(None),
            })
        });
        drop(self.0.model_binding.replace(binding));
        self.refresh_model()
    }

    /// Rebuilds the bound model's Stack from scratch, as binding again does; it retries a
    /// build that failed. The previous child is destroyed first.
    pub fn refresh_model(&self) -> Result<(), PopoverModelError> {
        self.live()?;
        let previous = self.child();
        self.set_child_body(None)?;
        if let Some(previous) = previous {
            previous.widget_state().destroy();
        }
        let context = self.widget().get_style_context()?;
        let Some(binding) = self.model_binding() else {
            context.remove_class("menu");
            return Ok(());
        };
        drop(binding.main.borrow_mut().take());
        let stack = crate::stack::Stack::new();
        stack.set_axis_homogeneous(WidgetLayoutAxis::Vertical, false)?;
        stack.set_transition_type(crate::stack::StackTransitionType::SlideLeftRight)?;
        stack.set_interpolate_size(true)?;
        stack.widget().show()?;
        self.set_child_body(Some(&OwnedWidget::new(stack.clone())))?;
        binding.stack.replace(Some(stack.clone()));
        let main = PopoverSection::new_page(POPOVER_MAIN_PAGE, binding.namespace.clone())?;
        stack.add_named(
            OwnedWidget::new(main.outer.clone()),
            POPOVER_MAIN_PAGE.to_owned(),
        )?;
        binding.main.replace(Some(main.clone()));
        self.track_section(&binding, &main, &binding.model)?;
        self.add_model_items(&binding, &main, &binding.model, 0, binding.model.n_items())?;
        stack.set_visible_child_name(POPOVER_MAIN_PAGE)?;
        context.add_class("menu")?;
        self.refresh_model_actions()?;
        self.widget().queue_resize()?;
        Ok(())
    }

    fn reset_model_page(&self) -> Result<(), PopoverModelError> {
        if let Some(stack) = self.model_stack() {
            stack.set_visible_child_name(POPOVER_MAIN_PAGE)?;
        }
        Ok(())
    }

    fn track_section(
        &self,
        binding: &Rc<PopoverModelBinding>,
        section: &Rc<PopoverSection>,
        model: &crate::application::ApplicationMenu,
    ) -> Result<(), PopoverModelError> {
        let weak = self.downgrade();
        let source = Rc::downgrade(binding);
        let tracked = Rc::downgrade(section);
        let handler = model.connect_changed(move |change| {
            let (Some(popover), Some(binding), Some(section)) =
                (weak.upgrade(), source.upgrade(), tracked.upgrade())
            else {
                return;
            };
            let current = popover
                .model_binding()
                .is_some_and(|bound| Rc::ptr_eq(&bound, &binding));
            if !current {
                return;
            }
            if let Err(error) = popover.model_items_changed(&binding, &section, change) {
                popover.store_model_error(error);
            }
        });
        section.watch.replace(Some(PopoverModelWatch {
            model: model.clone(),
            handler,
        }));
        Ok(())
    }

    // gtk_menu_section_box_remove_func and insert_func for one items-changed.
    fn model_items_changed(
        &self,
        binding: &Rc<PopoverModelBinding>,
        section: &Rc<PopoverSection>,
        change: &crate::application::ApplicationMenuChange,
    ) -> Result<(), PopoverModelError> {
        let stack = binding.stack.borrow().clone();
        let length = section.nodes.borrow().len();
        let position = change.position.min(length);
        let removed = change.removed.min(length - position);
        let retired: Vec<PopoverNode> = section
            .nodes
            .borrow_mut()
            .drain(position..position + removed)
            .collect();
        for node in retired {
            retire_popover_node(stack.as_ref(), &section.item_box, node)?;
        }
        self.add_model_items(binding, section, &change.model, position, change.added)?;
        self.refresh_model_actions()?;
        self.widget().queue_resize()?;
        Ok(())
    }

    /// gtk_menu_section_box_schedule_separator_sync: one high-priority idle per binding syncs the
    /// pages after inserts, removals and visibility changes; with no main loop it syncs at once.
    fn schedule_model_separator_sync(
        &self,
        binding: &Rc<PopoverModelBinding>,
    ) -> Result<(), PopoverModelError> {
        if binding.separator_sync.borrow().is_some() {
            return Ok(());
        }
        let service = self
            .widget()
            .timer_event_runtime()
            .ok()
            .flatten()
            .and_then(|runtime| runtime.timing_service())
            .and_then(|service| service.upgrade());
        let Some(service) = service else {
            return self.sync_model_separators(binding);
        };
        let weak = self.downgrade();
        let source = Rc::downgrade(binding);
        let idle = service.idle_full(crate::context::HIGH_IDLE_PRIORITY, move || {
            let (Some(popover), Some(binding)) = (weak.upgrade(), source.upgrade()) else {
                return;
            };
            let finished = binding.separator_sync.borrow_mut().take();
            drop(finished);
            let current = popover
                .model_binding()
                .is_some_and(|bound| Rc::ptr_eq(&bound, &binding));
            if current {
                if let Err(error) = popover.sync_model_separators(&binding) {
                    popover.store_model_error(error);
                }
            }
        });
        match idle {
            Ok(idle) => {
                binding.separator_sync.replace(Some(idle));
                Ok(())
            }
            Err(_) => self.sync_model_separators(binding),
        }
    }

    fn sync_model_separators(
        &self,
        binding: &PopoverModelBinding,
    ) -> Result<(), PopoverModelError> {
        for page in binding.pages() {
            let mut counted = 0;
            page.sync_separators(&mut counted)?;
        }
        Ok(())
    }

    fn add_model_items(
        &self,
        binding: &Rc<PopoverModelBinding>,
        section: &Rc<PopoverSection>,
        model: &crate::application::ApplicationMenu,
        position: usize,
        count: usize,
    ) -> Result<(), PopoverModelError> {
        for index in position..position + count {
            let Some(entry) = model.entry(index) else {
                break;
            };
            let node = self.build_model_node(binding, section, &entry)?;
            let slot = i32::try_from(index).map_err(|_| PopoverModelError::DetachedStack)?;
            section.item_box.reorder_child(node.child(), slot)?;
            section.nodes.borrow_mut().insert(index, node);
        }
        Ok(())
    }

    // gtk_menu_section_box_new_section: depth one deeper, horizontal-buttons makes the item box
    // a linked horizontal iconic row in the requested text direction; a label heads it.
    fn build_model_section(
        &self,
        binding: &Rc<PopoverModelBinding>,
        parent: &PopoverSection,
        entry: &crate::application::ApplicationMenuEntry,
        label: Option<&str>,
        model: &crate::application::ApplicationMenu,
    ) -> Result<Rc<PopoverSection>, PopoverModelError> {
        use crate::application::ApplicationMenuAttribute;
        let hint = entry.attribute(|attribute| match attribute {
            ApplicationMenuAttribute::DisplayHint(hint) => Some(hint.clone()),
            _ => None,
        });
        let direction = entry.attribute(|attribute| match attribute {
            ApplicationMenuAttribute::TextDirection(direction) => Some(*direction),
            _ => None,
        });
        let iconic = hint.as_deref() == Some(POPOVER_HORIZONTAL_BUTTONS);
        let separator = match label {
            Some(label) => {
                let heading = WidgetBox::new(BoxOrientation::Horizontal, 0);
                let title = crate::widget::Label::new(label);
                title.widget().get_style_context()?.add_class("separator")?;
                title
                    .widget()
                    .set_alignment(WidgetLayoutAxis::Horizontal, WidgetAlignment::Start)?;
                heading.pack_start(OwnedWidget::new(title.clone()), false, false, 0)?;
                let line = crate::separator::Separator::new(BoxOrientation::Horizontal);
                line.widget()
                    .set_alignment(WidgetLayoutAxis::Vertical, WidgetAlignment::Center)?;
                heading.pack_start(OwnedWidget::new(line.clone()), true, true, 0)?;
                title.widget().show()?;
                line.widget().show()?;
                heading.widget().show()?;
                OwnedWidget::new(heading)
            }
            None => {
                let line = crate::separator::Separator::new(BoxOrientation::Horizontal);
                line.widget().set_margin_top(POPOVER_SEPARATOR_MARGIN)?;
                line.widget().set_margin_bottom(POPOVER_SEPARATOR_MARGIN)?;
                line.widget().show()?;
                OwnedWidget::new(line)
            }
        };
        let separator = Some((separator, label.is_some()));
        let namespace = crate::menu::linked_namespace(parent.namespace.as_deref(), entry);
        let section = PopoverSection::new(
            &parent.page_name,
            parent.depth + 1,
            iconic,
            separator,
            namespace,
        )?;
        if iconic {
            let item_box = &section.item_box;
            item_box.set_orientation(BoxOrientation::Horizontal)?;
            item_box.widget().get_style_context()?.add_class("linked")?;
            if let Some(direction) = direction {
                item_box.widget().set_direction(direction)?;
            }
        }
        self.track_section(binding, &section, model)?;
        self.add_model_items(binding, &section, model, 0, model.n_items())?;
        Ok(section)
    }

    // gtk_menu_section_box_insert_func for one model entry of the section.
    fn build_model_node(
        &self,
        binding: &Rc<PopoverModelBinding>,
        section: &Rc<PopoverSection>,
        entry: &crate::application::ApplicationMenuEntry,
    ) -> Result<PopoverNode, PopoverModelError> {
        use crate::application::{
            ApplicationMenuAttribute, ApplicationMenuEntry, ApplicationMenuHideWhen,
        };
        use crate::model_button::{ModelButton, ModelButtonValue};
        let (inner, icon) = entry.presented_entry();
        if let ApplicationMenuEntry::Section { label, model } = inner {
            let nested =
                self.build_model_section(binding, section, entry, label.as_deref(), model)?;
            let child = section.pack_node(OwnedWidget::new(nested.outer.clone()))?;
            return Ok(PopoverNode::Section {
                section: nested,
                child,
            });
        }
        let (label, legacy, named, target, submenu, hidden_when) = match inner {
            ApplicationMenuEntry::Item(item) => (
                item.label.as_str(),
                item.action.as_ref(),
                None,
                None,
                item.submenu.as_ref(),
                ApplicationMenuHideWhen::Never,
            ),
            ApplicationMenuEntry::NamedAction {
                label,
                action,
                target,
                submenu,
                hidden_when,
            } => (
                label.as_str(),
                None,
                Some(action.as_str()),
                target.clone(),
                submenu.as_ref(),
                *hidden_when,
            ),
            _ => return Err(PopoverModelError::DetachedStack),
        };
        let namespaced = |name: &str| match &section.namespace {
            Some(namespace) => format!("{namespace}.{name}"),
            None => name.to_owned(),
        };
        let stack = binding
            .stack
            .borrow()
            .clone()
            .ok_or(PopoverModelError::DetachedStack)?;
        let button = ModelButton::new()?;
        button.set_property("text", ModelButtonValue::Text(Some(label.to_owned())))?;
        button.set_menu_hosts(Some(&stack), Some(self));
        button.set_icon_provider(binding.icon_provider.clone())?;
        let iconic = section.iconic && submenu.is_none();
        let shown_icon = if iconic {
            entry.attribute(|attribute| match attribute {
                ApplicationMenuAttribute::VerbIcon(icon) => Some(icon.clone()),
                _ => None,
            })
        } else {
            icon.cloned()
        };
        if let Some(icon) = shown_icon {
            button.set_property("icon", ModelButtonValue::Icon(Some(icon)))?;
        }
        if iconic {
            button.set_property("iconic", ModelButtonValue::Bool(true))?;
            button.set_property("centered", ModelButtonValue::Bool(true))?;
        }
        if let Some(name) = named {
            // A submenu opener shows its page instead of activating the action.
            let activate = submenu.is_none();
            let widget = button.widget();
            widget.set_action_activation_guard(Rc::new(move || activate));
            widget.set_action_name(Some(&namespaced(name)))?;
            widget.set_action_target_value(target)?;
        }
        if let Some(action) = legacy.filter(|_| submenu.is_none()) {
            let action = action.clone();
            let weak = self.downgrade();
            button.button().connect_clicked(move |_| {
                let Some(popover) = weak.upgrade() else {
                    return;
                };
                if let Err(error) = action.activate() {
                    popover.store_model_error(PopoverModelError::Action(error));
                }
            })?;
        }
        let page = match submenu {
            Some(model) => {
                button.set_property("menu-name", ModelButtonValue::Text(Some(label.to_owned())))?;
                let action = entry
                    .attribute(|attribute| match attribute {
                        ApplicationMenuAttribute::SubmenuAction(action) => Some(action.clone()),
                        _ => None,
                    })
                    .map(|action| namespaced(&action));
                let submenu = PopoverSubmenu {
                    stack: &stack,
                    parent: section,
                    opener: &button,
                    label,
                    icon,
                    model,
                    action,
                    namespace: crate::menu::linked_namespace(section.namespace.as_deref(), entry),
                };
                Some(self.build_model_page(binding, submenu)?)
            }
            None => None,
        };
        button.widget().show()?;
        let child = section.pack_node(OwnedWidget::new(button.clone()))?;
        let item = Rc::new(PopoverModelItem {
            button,
            legacy: legacy.cloned(),
            hidden_when,
            submenu: submenu.is_some(),
        });
        Ok(PopoverNode::Row { item, child, page })
    }

    /// gtk_menu_section_box_new_submenu: a page named by the label with a back button; opening
    /// requests submenu-shown and focuses back, going back withdraws it and focuses the opener.
    fn build_model_page(
        &self,
        binding: &Rc<PopoverModelBinding>,
        submenu: PopoverSubmenu<'_>,
    ) -> Result<PopoverPage, PopoverModelError> {
        use crate::model_button::{ModelButton, ModelButtonValue};
        let PopoverSubmenu {
            stack,
            parent,
            opener,
            label,
            icon,
            model,
            action: submenu_action,
            namespace,
        } = submenu;
        let section = PopoverSection::new_page(label, namespace)?;
        let back = ModelButton::new()?;
        back.set_property("text", ModelButtonValue::Text(Some(label.to_owned())))?;
        let parent_name = ModelButtonValue::Text(Some(parent.page_name.clone()));
        back.set_property("menu-name", parent_name)?;
        back.set_property("inverted", ModelButtonValue::Bool(true))?;
        back.set_property("centered", ModelButtonValue::Bool(true))?;
        back.set_icon_provider(binding.icon_provider.clone())?;
        if let Some(icon) = icon {
            back.set_property("icon", ModelButtonValue::Icon(Some(icon.clone())))?;
        }
        back.set_menu_hosts(Some(stack), Some(self));
        back.widget().show()?;
        section
            .outer
            .pack_start(OwnedWidget::new(back.clone()), false, false, 0)?;
        let child = stack.add_named(OwnedWidget::new(section.outer.clone()), label.to_owned())?;
        for (from, to, shown) in [(opener, &back, true), (&back, opener, false)] {
            let weak = self.downgrade();
            let source = from.widget().downgrade();
            let focus = to.widget().downgrade();
            let action = submenu_action.clone();
            from.button().connect_clicked(move |_| {
                let (Some(popover), Some(source), Some(focus)) =
                    (weak.upgrade(), source.upgrade(), focus.upgrade())
                else {
                    return;
                };
                let result = (|| {
                    if let Some(action) = &action {
                        request_popover_submenu_shown(&source, action, shown)?;
                    }
                    focus.grab_focus()?;
                    Ok(())
                })();
                if let Err(error) = result {
                    popover.store_model_error(error);
                }
            })?;
        }
        self.track_section(binding, &section, model)?;
        self.add_model_items(binding, &section, model, 0, model.n_items())?;
        Ok(PopoverPage { section, child })
    }

    /// Reapply role, state, sensitivity and visibility from each item's action, then schedule the
    /// separator sync. A change seen during a refresh reruns it after the current pass.
    pub fn refresh_model_actions(&self) -> Result<(), PopoverModelError> {
        self.live()?;
        let Some(binding) = self.model_binding() else {
            return Ok(());
        };
        binding.actions_dirty.set(true);
        if binding.refreshing_actions.replace(true) {
            return Ok(());
        }
        let mut result = Ok(());
        while result.is_ok() && binding.actions_dirty.replace(false) {
            result = self.refresh_model_actions_once(&binding);
        }
        binding.refreshing_actions.set(false);
        result
    }

    fn refresh_model_actions_once(
        &self,
        binding: &Rc<PopoverModelBinding>,
    ) -> Result<(), PopoverModelError> {
        use crate::application::ApplicationMenuHideWhen;
        use crate::model_button::{ModelButtonRole, ModelButtonValue};
        if self.model_stack().is_none() {
            return Err(PopoverModelError::DetachedStack);
        }
        let items = binding.items();
        let actions = items
            .iter()
            .map(PopoverModelItemAction::resolve)
            .collect::<Result<Vec<_>, _>>()?;
        // Every source is observed before the first state write or presentation callback.
        let watches = self.observe_model_actions(&actions)?;
        binding.action_watches.replace(watches);
        for action in &actions {
            let item = &action.item;
            let named = action.name.as_deref().and_then(|name| name.split_once('.'));
            let info = named.and_then(|(_, name)| action.group.as_ref()?.action_info(name));
            let state = info.as_ref().and_then(|info| info.state.as_ref());
            let (mut role, mut active) = match (state, action.target.as_deref()) {
                (Some(state), None) if state.value().is::<bool>() => (
                    ModelButtonRole::Check,
                    state.value().downcast_ref::<bool>() == Some(&true),
                ),
                (Some(state), Some(target)) => (ModelButtonRole::Radio, state.matches(target)?),
                _ => (ModelButtonRole::Normal, false),
            };
            if let Some(legacy) = &item.legacy {
                let state = legacy.snapshot();
                if let Some(value) = state.active {
                    role = if state.draw_as_radio {
                        ModelButtonRole::Radio
                    } else {
                        ModelButtonRole::Check
                    };
                    active = value;
                }
            }
            let enabled = match &item.legacy {
                Some(legacy) => legacy.is_sensitive(),
                None if named.is_some() => info.as_ref().is_some_and(|info| {
                    info.enabled && info.parameter.accepts(action.target.as_deref())
                }),
                None => true,
            };
            let visible = match &item.legacy {
                Some(legacy) => legacy.is_visible(),
                None => match item.hidden_when {
                    ApplicationMenuHideWhen::Never => true,
                    ApplicationMenuHideWhen::ActionMissing => info.is_some(),
                    ApplicationMenuHideWhen::ActionDisabled => enabled,
                },
            };
            if !item.submenu {
                item.button
                    .set_property("role", ModelButtonValue::Role(role))?;
                item.button
                    .set_property("active", ModelButtonValue::Bool(active))?;
            }
            let widget = item.button.widget();
            widget.set_sensitive(enabled)?;
            widget.set_visible(visible)?;
        }
        self.schedule_model_separator_sync(binding)
    }

    // Handler that refreshes item actions after any watched change.
    fn refresh_actions_on<T>(weak: WeakPopover) -> impl Fn(&T) + 'static {
        move |_| {
            if let Some(popover) = weak.upgrade() {
                if let Err(error) = popover.refresh_model_actions() {
                    popover.store_model_error(error);
                }
            }
        }
    }

    // Watches each ancestor's action bindings and parenting, every action group and every
    // legacy action an item depends on; any change refreshes the item actions.
    fn observe_model_actions(
        &self,
        actions: &[PopoverModelItemAction],
    ) -> Result<PopoverModelActionWatches, PopoverModelError> {
        let mut watches = PopoverModelActionWatches::default();
        for action in actions {
            for widget in &action.ancestry {
                if watches.widgets.iter().any(|watch| {
                    watch
                        .widget
                        .upgrade()
                        .is_some_and(|existing| existing.shares_state_with(widget))
                }) {
                    continue;
                }
                let lifecycle = |kind| {
                    widget.connect_parent_lifecycle(
                        kind,
                        true,
                        Self::refresh_actions_on(self.downgrade()),
                    )
                };
                watches.widgets.push(PopoverModelWidgetWatch {
                    widget: widget.downgrade(),
                    binding: widget.connect_action_binding_changed(Self::refresh_actions_on(
                        self.downgrade(),
                    ))?,
                    parent: lifecycle(WidgetParentLifecycleKind::ParentSet)?,
                    hierarchy: lifecycle(WidgetParentLifecycleKind::HierarchyChanged)?,
                });
            }
            if let Some(group) = &action.group {
                if !watches.groups.iter().any(|(old, _)| old.same_group(group)) {
                    let handler = group.connect_changed(Self::refresh_actions_on(self.downgrade()));
                    watches.groups.push((group.clone(), handler));
                }
            }
            if let Some(legacy) = &action.item.legacy {
                if !watches
                    .legacy
                    .iter()
                    .any(|(old, _)| old.same_action(legacy))
                {
                    let handler =
                        legacy.connect_changed(Self::refresh_actions_on(self.downgrade()));
                    watches.legacy.push((legacy.clone(), handler));
                }
            }
        }
        Ok(watches)
    }
}

/// gtk_menu_tracker_item_request_submenu_shown for a popover submenu: the submenu-action, looked
/// up from the opener, takes the requested state when it has a boolean state.
fn request_popover_submenu_shown(
    opener: &WidgetState,
    action: &str,
    shown: bool,
) -> Result<(), PopoverModelError> {
    let (group, name) = match action.split_once('.') {
        Some((prefix, name)) => (opener.get_action_group(prefix)?, name),
        None => (None, action),
    };
    let Some(group) = group else {
        return Ok(());
    };
    let boolean = group
        .action_info(name)
        .and_then(|info| info.state)
        .is_some_and(|state| state.value().is::<bool>());
    if boolean {
        group.set_state(name, crate::action::WidgetActionState::new(shown))?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PopoverPosition {
    Left,
    Right,
    #[default]
    Top,
    Bottom,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PopoverConstraint {
    None,
    #[default]
    Window,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PopoverProperty {
    RelativeTo,
    PointingTo,
    Position,
    Modal,
    ConstrainTo,
    TransitionsEnabled,
}

#[derive(Clone)]
pub enum PopoverValue {
    Widget(Option<WidgetState>),
    Rectangle(Option<GdkRectangle>),
    Position(PopoverPosition),
    Constraint(PopoverConstraint),
    Bool(bool),
}

#[derive(Clone)]
pub struct PopoverChange {
    pub popover: Popover,
    pub property: PopoverProperty,
}

#[derive(Debug)]
pub enum PopoverError {
    Widget(WidgetError),
    Window(crate::window::WindowError),
    Box(WidgetBoxError),
    MissingAnchor,
    MissingWindow,
    InvalidGeometry,
    InvalidDefault,
    WrongValue,
    /// Pointer dismissal needs a current allocation.
    Unallocated,
    /// The window's placement pass could not measure or allocate the popover.
    Placement(Box<crate::widget::WidgetClassError>),
}

// gtk_widget_set_parent/unparent signals of the popover against its relative-to widget.
fn publish_parent(transition: WidgetParentTransition) -> Result<(), PopoverError> {
    transition
        .publish_now()
        .map_err(|error| PopoverError::Widget(error.into_widget_error()))
}

impl From<WidgetError> for PopoverError {
    fn from(value: WidgetError) -> Self {
        Self::Widget(value)
    }
}

impl From<WidgetBoxError> for PopoverError {
    fn from(value: WidgetBoxError) -> Self {
        Self::Box(value)
    }
}

impl From<crate::window::WindowError> for PopoverError {
    fn from(value: crate::window::WindowError) -> Self {
        Self::Window(value)
    }
}

impl std::fmt::Display for PopoverError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "popover: {self:?}")
    }
}

impl std::error::Error for PopoverError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(error) => Some(error),
            Self::Window(error) => Some(error),
            Self::Box(error) => Some(error),
            Self::Placement(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

fn placement_error(error: crate::widget::WidgetClassError) -> PopoverError {
    PopoverError::Placement(Box::new(error))
}

// The identity names the owner of this anchoring (see set_relative_owned). The observers of a
// live anchor drive the popover as in gtkpopover.c; a widget destroyed when anchored has none.
struct Anchor {
    identity: OwnerId,
    widget: WeakWidgetState,
    observers: Option<AnchorObservers>,
}

struct AnchorObservers {
    handler: HandlerId,
    hierarchy: HandlerId,
    mapping: HandlerId,
    allocated: HandlerId,
}

impl Drop for Anchor {
    fn drop(&mut self) {
        if let (Some(widget), Some(observers)) = (self.widget.upgrade(), self.observers.as_ref()) {
            widget.disconnect_changed(observers.handler);
            widget.disconnect_parent_lifecycle(
                WidgetParentLifecycleKind::HierarchyChanged,
                observers.hierarchy,
            );
            widget.disconnect_mapping_changed(observers.mapping);
            widget.disconnect_size_allocate(observers.allocated);
        }
    }
}

struct State {
    relative: Option<Anchor>,
    // gtk_popover priv->window: the window this popover is a child of, if any.
    home: Option<WeakWindow>,
    pointing: Option<GdkRectangle>,
    position: PopoverPosition,
    constraint: PopoverConstraint,
    modal: bool,
    transitions: bool,
    child: Option<(WidgetBoxChildId, OwnedWidget)>,
    default: Option<OwnedWidget>,
    previous_default: Option<(WeakWindow, Option<WindowDefaultTarget>)>,
    group: Option<WindowGroup>,
    allocation: Option<PopoverAllocation>,
    // Set while modality is applied: the window focus saved on entry, if any.
    previous_focus: Option<Option<WeakWidgetState>>,
    // gtk_popover priv->visible: shown and not yet closed by popdown or hide.
    open: bool,
    // priv->final_position: the side gtk_popover_update_position last chose (None: preferred).
    final_position: Option<PopoverPosition>,
    // priv->parent_scrollable: the anchor's GtkScrollable ancestor and its adjustment watches.
    scrollable: Option<PopoverScrollWatch>,
    transition: PopoverTransitionState,
    transition_diff: f64,
    tracker: PopoverProgressTracker,
}

/// The GTK popover show/hide state machine; Showing and Hiding run the fade/slide transition.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PopoverTransitionState {
    #[default]
    Hidden,
    Showing,
    Shown,
    Hiding,
}

// gtkprogresstracker.c for one iteration: the first sampled frame only records its time.
#[derive(Clone, Copy, Default)]
struct PopoverProgressTracker {
    running: bool,
    first_frame_skipped: bool,
    last_frame_us: Option<i64>,
    iteration: f64,
}

impl PopoverProgressTracker {
    fn start() -> Self {
        Self {
            running: true,
            ..Self::default()
        }
    }

    fn advance(&mut self, frame_us: i64) {
        if !self.running {
            return;
        }
        match self.last_frame_us {
            Some(last) if frame_us >= last => {
                self.iteration += (frame_us - last) as f64 / POPOVER_TRANSITION_DURATION_US;
                self.last_frame_us = Some(frame_us);
            }
            Some(_) => {}
            None => self.last_frame_us = Some(frame_us),
        }
    }

    fn finished(&self) -> bool {
        !self.running || self.iteration > 1.0
    }

    // Ease-out cubic over the clamped iteration progress.
    fn ease_out_cubic(&self) -> f64 {
        let progress = if self.running {
            self.iteration.clamp(0.0, 1.0)
        } else {
            1.0
        };
        let offset = progress - 1.0;
        offset * offset * offset + 1.0
    }
}

// Window and anchor observers that exist while the popover is shown (GTK gates them on that).
struct PopoverWindowWatch {
    window: WeakWindow,
    relative: Option<WeakWidgetState>,
    set_focus: HandlerId,
    active: HandlerId,
    grab_notify: Option<HandlerId>,
}

impl Drop for PopoverWindowWatch {
    fn drop(&mut self) {
        if let Some(window) = self.window.upgrade() {
            window.disconnect_set_focus(self.set_focus);
            window.widget().disconnect_notify(self.active);
        }
        let relative = self.relative.as_ref().and_then(WeakWidgetState::upgrade);
        if let (Some(relative), Some(handler)) = (relative, self.grab_notify) {
            relative.disconnect_grab_notify(handler);
        }
    }
}

// The anchor's scrollable ancestor: its adjustments' value-changed place the popover again.
struct PopoverScrollWatch {
    scrollable: WeakWidgetState,
    adjustments: Vec<(crate::adjustment::Adjustment, HandlerId)>,
}

impl Drop for PopoverScrollWatch {
    fn drop(&mut self) {
        for (adjustment, handler) in self.adjustments.drain(..) {
            adjustment.disconnect_value_changed(handler);
        }
    }
}

struct Inner {
    owner: OwnerId,
    body: WidgetBox,
    body_object: OwnedWidget,
    state: RefCell<State>,
    base_handler: Cell<Option<HandlerId>>,
    changed: Signal<PopoverChange>,
    closed: Signal<Popover>,
    last_error: RefCell<Option<PopoverError>>,
    button_pressed: Cell<bool>,
    model_binding: RefCell<Option<Rc<PopoverModelBinding>>>,
    model_error: RefCell<Option<PopoverModelError>>,
    tick: Cell<Option<crate::widget::WidgetTickId>>,
    window_watch: RefCell<Option<PopoverWindowWatch>>,
    // Emitted after the body maps (true) and before it unmaps (false); used by PopoverMenu.
    map_changed: Signal<bool>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(handler) = self.base_handler.take() {
            self.body.widget().disconnect_changed(handler);
        }
        if let Some(tick) = self.tick.take() {
            self.body.widget().remove_tick_callback(tick);
        }
        drop(self.window_watch.get_mut().take());
        let state = self.state.get_mut();
        let default = state.default.take();
        let _ = restore_popover_default(state.previous_default.take(), default.as_ref());
        if let Some(group) = state.group.take() {
            group.remove_grab(&self.body.widget());
        }
        let widget = self.body.widget();
        // A dropped realized popover takes its own native window along.
        if widget.get_realized() && widget.get_has_window() {
            if let Some(window) = widget.get_window() {
                drop(window.destroy_queued());
            }
        }
        widget.release_container_parent(self.owner);
        if let Some(window) = state.home.take().and_then(|window| window.upgrade()) {
            window.remove_popover(&widget);
        }
    }
}

#[derive(Clone)]
pub struct Popover(Rc<Inner>);

#[derive(Clone)]
pub struct WeakPopover(Weak<Inner>);

impl WeakPopover {
    pub fn upgrade(&self) -> Option<Popover> {
        self.0.upgrade().map(Popover)
    }
}

impl WidgetObject for Popover {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.body.show_all_children()
    }

    fn forall_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.body.forall_children()
    }
}

/// Last placement in caller-resolved window coordinates; property changes clear it. Native
/// placement is not implied.
#[derive(Clone, Debug)]
pub struct PopoverAllocation {
    pub bounds: PixelRect,
    pub pointing_to: PixelRect,
    pub effective_position: PopoverPosition,
}

// Wraps the box class: own child GdkWindow (gtk_popover_realize); map places it, swaps the
// window default and raises the window; unmap restores the default; the rest forwards.
struct PopoverWidgetClass {
    owner: Weak<Inner>,
    parent: Rc<dyn WidgetClass>,
}

fn popover_native_error(error: PopoverError) -> WidgetNativeError {
    WidgetNativeError::Class(Box::new(WidgetClassError::Popover(Box::new(error))))
}

impl PopoverWidgetClass {
    fn owner(&self) -> Result<Popover, WidgetNativeError> {
        self.owner
            .upgrade()
            .map(Popover)
            .ok_or(WidgetNativeError::StaleOperation)
    }

    /// gtk_popover_get_preferred_*: the child (at least the minimal size) plus border, padding,
    /// margin and the tail's depth on its axis; a for-size first drops the other axis's extras.
    fn measure(
        &self,
        widget: &WidgetState,
        axis: WidgetLayoutAxis,
        for_size: i32,
    ) -> WidgetAxisSize {
        let style = PopoverFrameStyle::capture(widget)
            .map(|(style, _)| style)
            .unwrap_or_default();
        let owner = self.owner.upgrade().map(Popover);
        let (final_position, preferred) =
            owner
                .as_ref()
                .map_or((PopoverPosition::Top, PopoverPosition::Top), |owner| {
                    (
                        owner.final_position(),
                        owner.effective_position(owner.get_position()),
                    )
                });
        let (frame, extra) = style.axis_extras(axis, final_position);
        let child = match (axis, for_size) {
            (WidgetLayoutAxis::Horizontal, -1) => self.parent.get_preferred_width(widget),
            (WidgetLayoutAxis::Vertical, -1) => self.parent.get_preferred_height(widget),
            (WidgetLayoutAxis::Horizontal, height) => {
                let (frame, extra) = style.axis_extras(WidgetLayoutAxis::Vertical, final_position);
                let height = (height - frame - extra).max(0);
                self.parent.get_preferred_width_for_height(widget, height)
            }
            (WidgetLayoutAxis::Vertical, width) => {
                let (frame, extra) =
                    style.axis_extras(WidgetLayoutAxis::Horizontal, final_position);
                let width = (width - frame - extra).max(0);
                self.parent.get_preferred_height_for_width(widget, width)
            }
        };
        let minimal = style.minimal_size(axis, preferred);
        let size = |value: i32| value.max(minimal).saturating_add(frame + extra);
        WidgetAxisSize {
            minimum: size(child.minimum),
            natural: size(child.natural),
        }
    }
}

impl WidgetClass for PopoverWidgetClass {
    fn realize(&self, widget: &WidgetState) -> Result<(), crate::widget::WidgetNativeError> {
        crate::container::realize_own_window(widget, POPOVER_WINDOW_EVENTS).map(drop)
    }

    fn map<'a>(&'a self, widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let owner = self.owner()?;
            owner
                .capture_previous_default()
                .map_err(popover_native_error)?;
            if let Some(window) = owner.home_window() {
                owner
                    .place_in_window(&window)
                    .map_err(popover_native_error)?;
            }
            let request = self.parent.map(widget).await?;
            // popover_map shows the window raised above the window's other children.
            if let Some(window) = widget.get_window().filter(|_| widget.get_has_window()) {
                window.raise().await?;
            }
            owner.install_default().map_err(popover_native_error)?;
            owner.focus_modal_child().map_err(popover_native_error)?;
            owner.0.map_changed.emit(&true);
            Ok(request)
        })
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let owner = self.owner()?;
            owner.0.map_changed.emit(&false);
            let request = self.parent.unmap(widget).await;
            if !widget.get_mapped() || widget.is_destroyed() {
                owner.restore_default().map_err(popover_native_error)?;
            }
            request
        })
    }

    // gtk_popover_draw: the frame with its gap and the tail, then the child.
    fn draw_checked(&self, draw: &WidgetDraw) -> Result<bool, WidgetClassError> {
        if let Some(owner) = self.owner.upgrade().map(Popover) {
            owner.draw_frame(draw)?;
        }
        self.parent.draw_checked(draw)
    }

    fn adjust_size_request(
        &self,
        widget: &WidgetState,
        axis: WidgetLayoutAxis,
        request: WidgetAxisSize,
    ) -> Result<WidgetAxisSize, WidgetLayoutError> {
        self.parent.adjust_size_request(widget, axis, request)
    }

    fn adjust_size_allocation(
        &self,
        widget: &WidgetState,
        axis: WidgetLayoutAxis,
        allocation: WidgetAxisAllocation,
    ) -> Result<WidgetAxisAllocation, WidgetLayoutError> {
        self.parent.adjust_size_allocation(widget, axis, allocation)
    }

    fn adjust_baseline_request(
        &self,
        widget: &WidgetState,
        baselines: WidgetBaselines,
    ) -> Result<WidgetBaselines, WidgetLayoutError> {
        self.parent.adjust_baseline_request(widget, baselines)
    }

    fn adjust_baseline_allocation(
        &self,
        widget: &WidgetState,
        baseline: i32,
    ) -> Result<i32, WidgetLayoutError> {
        self.parent.adjust_baseline_allocation(widget, baseline)
    }

    fn direction_changed(&self, widget: &WidgetState, previous: WidgetLayoutDirection) {
        self.parent.direction_changed(widget, previous);
    }

    fn get_request_mode(&self, widget: &WidgetState) -> WidgetRequestMode {
        self.parent.get_request_mode(widget)
    }

    fn get_preferred_width(&self, widget: &WidgetState) -> WidgetAxisSize {
        self.measure(widget, WidgetLayoutAxis::Horizontal, -1)
    }

    fn get_preferred_height(&self, widget: &WidgetState) -> WidgetAxisSize {
        self.measure(widget, WidgetLayoutAxis::Vertical, -1)
    }

    fn get_preferred_width_for_height(&self, widget: &WidgetState, height: i32) -> WidgetAxisSize {
        self.measure(widget, WidgetLayoutAxis::Horizontal, height)
    }

    fn get_preferred_height_for_width(&self, widget: &WidgetState, width: i32) -> WidgetAxisSize {
        self.measure(widget, WidgetLayoutAxis::Vertical, width)
    }

    // GtkPopover keeps GtkWidget's baseline-less height request.
    fn has_baseline_support(&self, _widget: &WidgetState) -> bool {
        false
    }

    fn get_preferred_height_and_baseline_for_width(
        &self,
        widget: &WidgetState,
        width: i32,
    ) -> (WidgetAxisSize, WidgetBaselines) {
        let unset = WidgetBaselines {
            minimum: crate::widget_layout::NO_WIDGET_BASELINE,
            natural: crate::widget_layout::NO_WIDGET_BASELINE,
        };
        (
            self.measure(widget, WidgetLayoutAxis::Vertical, width),
            unset,
        )
    }

    // gtk_popover_size_allocate: the window-space allocation moves the own window; the child fills
    // the frame inside border and padding from that window's origin; a realized one is reshaped.
    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: GdkRectangle,
        baseline: i32,
    ) -> Result<(), WidgetClassError> {
        let owner = self.owner.upgrade().map(Popover);
        let position = owner
            .as_ref()
            .map_or(PopoverPosition::Top, Popover::effective_final_position);
        let (style, _) = PopoverFrameStyle::capture(widget)?;
        let rect = style.rect(allocation.width, allocation.height, position);
        let content = style.frame.inner_rectangle(rect);
        self.parent.size_allocate(widget, content, baseline)?;
        widget.size_allocate_default(allocation)?;
        match owner {
            Some(owner) => owner.update_shape(),
            None => Ok(()),
        }
    }

    // gtk_popover_button_press: a single press arms dismissal for the matching release.
    fn button_press_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        let handled = self.parent.button_press_event(event);
        if event.event.get_event_type() == crate::gdk_event::GdkEventType::ButtonPress {
            if let Some(owner) = self.owner.upgrade() {
                owner.button_pressed.set(true);
            }
        }
        handled
    }

    fn button_release_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        let handled = self.parent.button_release_event(event);
        if let Some(popover) = self.owner.upgrade().map(Popover) {
            if let Err(error) = popover.release_outside(&event.event) {
                popover.0.last_error.replace(Some(error));
            }
        }
        handled
    }

    // gtk_popover_key_press: Escape pops down; a modal popover forwards other keys to the window
    // focus when it lies inside the popover.
    fn key_press_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        let Some(popover) = self.owner.upgrade().map(Popover) else {
            return self.parent.key_press_event(event);
        };
        let escape = crate::keysym::keyval_from_name("Escape");
        if event.event.get_keyval() == Some(escape) {
            if let Err(error) = popover.popdown() {
                popover.0.last_error.replace(Some(error));
            }
            return true;
        }
        if popover.get_modal() && event.target {
            match popover.forward_key(&event.event) {
                Ok(Some(handled)) => return handled,
                Ok(None) => {}
                Err(error) => {
                    popover.0.last_error.replace(Some(error));
                }
            }
        }
        self.parent.key_press_event(event)
    }
}

/// gtkpopover.c TAIL_GAP_WIDTH and TAIL_HEIGHT: the arrow's base width and its depth.
const POPOVER_TAIL_GAP_WIDTH: i32 = 24;
const POPOVER_TAIL_HEIGHT: i32 = 12;
/// GTK reads the legacy border-radius as the top-left horizontal radius against 100 px.
const POPOVER_RADIUS_REFERENCE: f64 = 100.0;
/// A pixel joins the window shape when its center is inside the frame (cairo's A1 threshold).
const POPOVER_PIXEL_CENTER: f64 = 0.5;

fn vertical_position(position: PopoverPosition) -> bool {
    matches!(position, PopoverPosition::Top | PopoverPosition::Bottom)
}

// GTK's CLAMP: the high bound wins when the bounds cross.
fn gtk_clamp(value: i32, low: i32, high: i32) -> i32 {
    if value > high {
        high
    } else if value < low {
        low
    } else {
        value
    }
}

fn style_error(error: impl std::error::Error + 'static) -> WidgetClassError {
    WidgetClassError::Drawing(Box::new(error))
}

/// The popover node's CSS box in whole pixels: the margin around the frame (get_margin), the
/// border widths, border plus padding (get_padding_and_border) and GTK's border radius.
#[derive(Clone, Copy, Debug, Default)]
struct PopoverFrameStyle {
    margin: crate::css::CssInsets,
    border: crate::css::CssInsets,
    frame: crate::css::CssInsets,
    radius: i32,
}

impl PopoverFrameStyle {
    fn of(css: &crate::css::CssComputedStyle) -> Self {
        let width = |value: f64| {
            if value.is_finite() && value > 0.0 {
                value.round() as i32
            } else {
                0
            }
        };
        let widths = &css.border_widths;
        let border = crate::css::CssInsets {
            left: width(widths.left),
            top: width(widths.top),
            right: width(widths.right),
            bottom: width(widths.bottom),
        };
        let padding = |value: u32| i32::try_from(value).unwrap_or(i32::MAX);
        let frame = crate::css::CssInsets {
            left: border.left.saturating_add(padding(css.padding.left)),
            top: border.top.saturating_add(padding(css.padding.top)),
            right: border.right.saturating_add(padding(css.padding.right)),
            bottom: border.bottom.saturating_add(padding(css.padding.bottom)),
        };
        let radius = css
            .border_radii
            .top_left
            .x
            .resolve(POPOVER_RADIUS_REFERENCE);
        Self {
            margin: css.margin,
            border,
            frame,
            radius: width(radius),
        }
    }

    fn capture(
        widget: &WidgetState,
    ) -> Result<(Self, crate::css::CssComputedStyle), WidgetClassError> {
        let css = widget
            .get_style_context()
            .map_err(|error| WidgetClassError::Style(Box::new(error)))?
            .capture()
            .map_err(style_error)?
            .computed();
        Ok((Self::of(&css), css))
    }

    // Sizes along one axis: border plus padding, then margin plus the tail when it lies there.
    fn axis_extras(&self, axis: WidgetLayoutAxis, final_position: PopoverPosition) -> (i32, i32) {
        let (frame, margin, tail) = match axis {
            WidgetLayoutAxis::Horizontal => (
                self.frame.left + self.frame.right,
                self.margin.left + self.margin.right,
                !vertical_position(final_position),
            ),
            WidgetLayoutAxis::Vertical => (
                self.frame.top + self.frame.bottom,
                self.margin.top + self.margin.bottom,
                vertical_position(final_position),
            ),
        };
        (frame, margin + if tail { POPOVER_TAIL_HEIGHT } else { 0 })
    }

    /// get_minimal_size: room for both rounded corners, and the tail's base across its side.
    fn minimal_size(&self, axis: WidgetLayoutAxis, preferred: PopoverPosition) -> i32 {
        let across = match axis {
            WidgetLayoutAxis::Horizontal => vertical_position(preferred),
            WidgetLayoutAxis::Vertical => !vertical_position(preferred),
        };
        2 * self.radius + if across { POPOVER_TAIL_GAP_WIDTH } else { 0 }
    }

    /// gtk_popover_get_rect_coords: the frame inside the margin, short of the tail's depth on
    /// the side facing the pointed rectangle; coordinates are the popover window's.
    fn rect(&self, width: i32, height: i32, position: PopoverPosition) -> GdkRectangle {
        let mut rect = GdkRectangle {
            x: self.margin.left,
            y: self.margin.top,
            width: width - self.margin.left - self.margin.right,
            height: height - self.margin.top - self.margin.bottom,
        };
        match position {
            PopoverPosition::Top => rect.height -= POPOVER_TAIL_HEIGHT,
            PopoverPosition::Bottom => {
                rect.y += POPOVER_TAIL_HEIGHT;
                rect.height -= POPOVER_TAIL_HEIGHT;
            }
            PopoverPosition::Left => rect.width -= POPOVER_TAIL_HEIGHT,
            PopoverPosition::Right => {
                rect.x += POPOVER_TAIL_HEIGHT;
                rect.width -= POPOVER_TAIL_HEIGHT;
            }
        }
        rect
    }

    /// gtk_popover_get_gap_coords in popover window coordinates: the tip on the edge facing the
    /// pointed rectangle, the base corners on the frame's border, clear of rounded corners.
    fn tail(
        &self,
        width: i32,
        height: i32,
        pointing: GdkRectangle,
        position: PopoverPosition,
    ) -> PopoverTail {
        let (base, tip) = match position {
            PopoverPosition::Bottom => (self.margin.top + POPOVER_TAIL_HEIGHT + self.border.top, 0),
            PopoverPosition::Right => {
                (self.margin.left + POPOVER_TAIL_HEIGHT + self.border.left, 0)
            }
            PopoverPosition::Top => (
                height - self.margin.bottom - POPOVER_TAIL_HEIGHT - self.border.bottom,
                height,
            ),
            PopoverPosition::Left => (
                width - self.margin.right - POPOVER_TAIL_HEIGHT - self.border.right,
                width,
            ),
        };
        let half_gap = POPOVER_TAIL_GAP_WIDTH / 2;
        let along = |tip_position: i32, start_margin: i32, end_margin: i32, extent: i32| {
            let low = self.radius + start_margin + POPOVER_TAIL_HEIGHT;
            let high_limit = extent - end_margin - self.radius - POPOVER_TAIL_HEIGHT;
            let initial = gtk_clamp(
                tip_position - half_gap,
                low,
                (high_limit - POPOVER_TAIL_GAP_WIDTH).max(0),
            );
            let tip = gtk_clamp(tip_position, 0, extent);
            let last = gtk_clamp(
                tip_position + half_gap,
                low + POPOVER_TAIL_GAP_WIDTH,
                high_limit.max(0),
            );
            (initial, tip, last)
        };
        if vertical_position(position) {
            let center = pointing.x + pointing.width / 2;
            let (initial, tip_x, last) = along(center, self.margin.left, self.margin.right, width);
            PopoverTail {
                initial: (initial, base),
                tip: (tip_x, tip),
                last: (last, base),
                position,
            }
        } else {
            let center = pointing.y + pointing.height / 2;
            let (initial, tip_y, last) = along(center, self.margin.top, self.margin.bottom, height);
            PopoverTail {
                initial: (base, initial),
                tip: (tip, tip_y),
                last: (base, last),
                position,
            }
        }
    }
}

/// The arrow: base corners and tip in popover window coordinates, for an effective position.
#[derive(Clone, Copy, Debug)]
struct PopoverTail {
    initial: (i32, i32),
    tip: (i32, i32),
    last: (i32, i32),
    position: PopoverPosition,
}

impl PopoverTail {
    fn points(&self, offset: (i32, i32)) -> [(f64, f64); 3] {
        let at = |point: (i32, i32)| (f64::from(point.0 + offset.0), f64::from(point.1 + offset.1));
        [at(self.initial), at(self.tip), at(self.last)]
    }

    // The frame gap of gtk_render_frame_gap: the side the tail leaves through and its span.
    fn gap(&self, rect: GdkRectangle) -> (PopoverPosition, i32, i32) {
        let side = match self.position {
            PopoverPosition::Top => PopoverPosition::Bottom,
            PopoverPosition::Bottom => PopoverPosition::Top,
            PopoverPosition::Left => PopoverPosition::Right,
            PopoverPosition::Right => PopoverPosition::Left,
        };
        if vertical_position(side) {
            (side, self.initial.0 - rect.x, self.last.0 - rect.x)
        } else {
            (side, self.initial.1 - rect.y, self.last.1 - rect.y)
        }
    }

    fn contains(&self, x: f64, y: f64) -> bool {
        let [a, b, c] = self.points((0, 0));
        let cross =
            |p: (f64, f64), q: (f64, f64)| (q.0 - p.0) * (y - p.1) - (q.1 - p.1) * (x - p.0);
        let (first, second, third) = (cross(a, b), cross(b, c), cross(c, a));
        let negative = first < 0.0 || second < 0.0 || third < 0.0;
        let positive = first > 0.0 || second > 0.0 || third > 0.0;
        !(negative && positive)
    }

    /// The tail border of gtk_popover_draw: a stroke of the given width along both slanted
    /// edges, clipped to the tail, as an even-odd ring between the tail and its inset copy.
    fn border_ring(&self, offset: (i32, i32), width: f64) -> Vec<(f64, f64)> {
        let [initial, tip, last] = self.points(offset);
        let inset = width / 2.0;
        // The inward normal of an edge points toward the opposite corner.
        let shifted = |from: (f64, f64), to: (f64, f64), toward: (f64, f64)| {
            let (dx, dy) = (to.0 - from.0, to.1 - from.1);
            let length = dx.hypot(dy);
            if length == 0.0 {
                return (from, to);
            }
            let mut normal = (-dy / length, dx / length);
            if (toward.0 - from.0) * normal.0 + (toward.1 - from.1) * normal.1 < 0.0 {
                normal = (-normal.0, -normal.1);
            }
            let move_by =
                |point: (f64, f64)| (point.0 + normal.0 * inset, point.1 + normal.1 * inset);
            (move_by(from), move_by(to))
        };
        let intersect = |a: ((f64, f64), (f64, f64)), b: ((f64, f64), (f64, f64))| {
            let (p, r) = (a.0, (a.1.0 - a.0.0, a.1.1 - a.0.1));
            let (q, s) = (b.0, (b.1.0 - b.0.0, b.1.1 - b.0.1));
            let denominator = r.0 * s.1 - r.1 * s.0;
            if denominator == 0.0 {
                return None;
            }
            let t = ((q.0 - p.0) * s.1 - (q.1 - p.1) * s.0) / denominator;
            Some((p.0 + t * r.0, p.1 + t * r.1))
        };
        let first = shifted(initial, tip, last);
        let second = shifted(tip, last, initial);
        let base = (initial, last);
        let inner = [
            intersect(first, base),
            intersect(first, second),
            intersect(second, base),
        ];
        let mut ring = vec![initial, tip, last];
        if let [Some(a), Some(b), Some(c)] = inner {
            if self.contains(b.0 - f64::from(offset.0), b.1 - f64::from(offset.1)) {
                ring.extend([a, b, c]);
            }
        }
        ring
    }
}

/// The frame's rounded box (_gtk_rounded_box_apply_border_radius_for_style): corner radii
/// resolved against the box and scaled down together when adjacent corners overlap.
struct PopoverRoundedBox {
    rect: GdkRectangle,
    // Horizontal and vertical radii: top-left, top-right, bottom-right, bottom-left.
    radii: [(f64, f64); 4],
}

impl PopoverRoundedBox {
    fn new(rect: GdkRectangle, css: &crate::css::CssComputedStyle) -> Self {
        let (width, height) = (f64::from(rect.width.max(0)), f64::from(rect.height.max(0)));
        let corner = |radius: crate::css::CssCornerRadius| {
            (
                radius.x.resolve(width).max(0.0),
                radius.y.resolve(height).max(0.0),
            )
        };
        let radii = &css.border_radii;
        let mut corners = [
            corner(radii.top_left),
            corner(radii.top_right),
            corner(radii.bottom_right),
            corner(radii.bottom_left),
        ];
        let ratio = |extent: f64, sum: f64| if sum > extent { extent / sum } else { 1.0 };
        let factor = ratio(width, corners[0].0 + corners[1].0)
            .min(ratio(width, corners[3].0 + corners[2].0))
            .min(ratio(height, corners[0].1 + corners[3].1))
            .min(ratio(height, corners[1].1 + corners[2].1));
        for corner in &mut corners {
            *corner = (corner.0 * factor, corner.1 * factor);
        }
        Self {
            rect,
            radii: corners,
        }
    }

    fn contains(&self, x: f64, y: f64) -> bool {
        let rect = self.rect;
        let (left, top) = (f64::from(rect.x), f64::from(rect.y));
        let (right, bottom) = (left + f64::from(rect.width), top + f64::from(rect.height));
        if x < left || x >= right || y < top || y >= bottom {
            return false;
        }
        let centers = [
            (left, top, 1.0, 1.0),
            (right, top, -1.0, 1.0),
            (right, bottom, -1.0, -1.0),
            (left, bottom, 1.0, -1.0),
        ];
        self.radii
            .iter()
            .zip(centers)
            .all(|(&(rx, ry), (cx, cy, sx, sy))| {
                if rx <= 0.0 || ry <= 0.0 {
                    return true;
                }
                let (ox, oy) = (cx + sx * rx, cy + sy * ry);
                let inside_corner = (x - ox) * sx < 0.0 && (y - oy) * sy < 0.0;
                if !inside_corner {
                    return true;
                }
                let (nx, ny) = ((x - ox) / rx, (y - oy) / ry);
                nx * nx + ny * ny <= 1.0
            })
    }
}

/// gtk_popover_update_shape's region: pixels whose centers lie in the tail or the rounded
/// frame, as row runs merged across equal rows.
fn popover_shape_region(
    width: i32,
    height: i32,
    tail: Option<&PopoverTail>,
    frame: &PopoverRoundedBox,
) -> Vec<PixelRect> {
    let mut rows: Vec<(i32, i32, Vec<(i32, i32)>)> = Vec::new();
    for y in 0..height.max(0) {
        let center_y = f64::from(y) + POPOVER_PIXEL_CENTER;
        let mut runs = Vec::new();
        let mut start = None;
        for x in 0..=width.max(0) {
            let inside = x < width && {
                let center_x = f64::from(x) + POPOVER_PIXEL_CENTER;
                frame.contains(center_x, center_y)
                    || tail.is_some_and(|tail| tail.contains(center_x, center_y))
            };
            match (inside, start) {
                (true, None) => start = Some(x),
                (false, Some(first)) => {
                    runs.push((first, x - first));
                    start = None;
                }
                _ => {}
            }
        }
        match rows.last_mut() {
            Some((_, rows_height, last)) if *last == runs => *rows_height += 1,
            _ => rows.push((y, 1, runs)),
        }
    }
    rows.into_iter()
        .flat_map(|(y, rows_height, runs)| {
            runs.into_iter().filter_map(move |(x, run)| {
                PixelRect::new(
                    i64::from(x),
                    i64::from(y),
                    u32::try_from(run).ok()?,
                    u32::try_from(rows_height).ok()?,
                )
                .ok()
            })
        })
        .collect()
}

impl Popover {
    pub fn new(relative: Option<&WidgetState>) -> Result<Self, PopoverError> {
        let popover = Self(Rc::new_cyclic(|owner: &Weak<Inner>| {
            let body =
                WidgetBox::with_internal_class_wrapper(BoxOrientation::Vertical, 0, |parent| {
                    Rc::new(PopoverWidgetClass {
                        owner: owner.clone(),
                        parent,
                    })
                });
            body.widget().set_constructed_type("GtkPopover", "popover");
            body.widget()
                .set_has_window(true)
                .expect("a fresh popover is unrealized");
            Inner {
                owner: OwnerId::new(),
                body_object: OwnedWidget::new(body.clone()),
                body,
                state: RefCell::new(State {
                    relative: None,
                    home: None,
                    pointing: None,
                    position: PopoverPosition::Top,
                    constraint: PopoverConstraint::Window,
                    modal: true,
                    transitions: true,
                    child: None,
                    default: None,
                    previous_default: None,
                    group: None,
                    allocation: None,
                    previous_focus: None,
                    open: false,
                    final_position: None,
                    scrollable: None,
                    transition: PopoverTransitionState::Hidden,
                    transition_diff: 0.0,
                    tracker: PopoverProgressTracker::default(),
                }),
                base_handler: Cell::new(None),
                changed: Signal::new(),
                closed: Signal::new(),
                last_error: RefCell::new(None),
                button_pressed: Cell::new(false),
                model_binding: RefCell::new(None),
                model_error: RefCell::new(None),
                tick: Cell::new(None),
                window_watch: RefCell::new(None),
                map_changed: Signal::new(),
            }
        }));
        let body = popover.downgrade();
        popover
            .widget()
            .set_owned_body_capture(move || body.upgrade().map(OwnedWidget::new))
            .expect("fresh concrete body capture");
        let weak = popover.downgrade();
        let handler = popover.widget().connect_changed(move |change| {
            let Some(popover) = weak.upgrade() else {
                return;
            };
            match change {
                WidgetChange::Destroyed => popover.cleanup_terminal(),
                WidgetChange::Visible(visible) => {
                    let shown = if visible.current {
                        popover.shown()
                    } else {
                        popover.hidden()
                    };
                    if let Err(error) = shown {
                        popover.0.last_error.replace(Some(error));
                    }
                    if let Err(error) = popover.reset_model_page() {
                        popover.store_model_error(error);
                    }
                }
                _ => {}
            }
        })?;
        popover.0.base_handler.set(Some(handler));
        popover.set_relative_to(relative)?;
        Ok(popover)
    }

    fn cleanup_terminal(&self) {
        // GObject dispose drops every handler; pending ones of a running emission do not run.
        self.0.closed.disconnect_all();
        self.0.changed.disconnect_all();
        drop(self.0.model_binding.borrow_mut().take());
        drop(self.0.window_watch.borrow_mut().take());
        if let Some(tick) = self.0.tick.take() {
            self.widget().remove_tick_callback(tick);
        }
        let (group, relative, default) = {
            let mut state = self.0.state.borrow_mut();
            state.child = None;
            drop(state.scrollable.take());
            (
                state.group.take(),
                state.relative.take(),
                state.default.take(),
            )
        };
        if let Some(group) = group {
            group.remove_grab(&self.widget());
        }
        if let Err(error) = self.restore_default_for(default.as_ref()) {
            self.0.last_error.replace(Some(error));
        }
        self.widget().release_container_parent(self.0.owner);
        let home = self.0.state.borrow_mut().home.take();
        if let Some(window) = home.and_then(|window| window.upgrade()) {
            window.remove_popover(&self.widget());
        }
        drop(relative);
    }

    pub fn widget(&self) -> WidgetState {
        self.0.body.widget()
    }

    pub fn downgrade(&self) -> WeakPopover {
        WeakPopover(Rc::downgrade(&self.0))
    }

    fn live(&self) -> Result<(), PopoverError> {
        Ok(self.widget().ensure_live()?)
    }

    // Any property change invalidates the last allocation before observers run.
    fn notify(&self, property: PopoverProperty) {
        self.0.state.borrow_mut().allocation = None;
        self.widget().notify_property(match property {
            PopoverProperty::RelativeTo => "relative-to",
            PopoverProperty::PointingTo => "pointing-to",
            PopoverProperty::Position => "position",
            PopoverProperty::Modal => "modal",
            PopoverProperty::ConstrainTo => "constrain-to",
            PopoverProperty::TransitionsEnabled => "transitions-enabled",
        });
        self.0.changed.emit(&PopoverChange {
            popover: self.clone(),
            property,
        });
    }

    /// gtk_popover_get_relative_to: the anchor as set, kept after it is destroyed (probe
    /// fin-last popanchor); internal placement uses only a live anchor.
    pub fn get_relative_to(&self) -> Option<WidgetState> {
        let state = self.0.state.borrow();
        state.relative.as_ref()?.widget.upgrade()
    }

    fn live_relative(&self) -> Option<WidgetState> {
        self.get_relative_to()
            .filter(|widget| !widget.is_destroyed())
    }

    pub fn set_relative_to(&self, relative: Option<&WidgetState>) -> Result<(), PopoverError> {
        self.set_relative_owned(relative, OwnerId::new(), false)
    }

    pub(crate) fn anchor_identity(&self) -> Option<OwnerId> {
        let state = self.0.state.borrow();
        state.relative.as_ref().map(|anchor| anchor.identity)
    }

    /// Anchors under an owner identity (transfer rebinds it for an unchanged anchor). Rebinding
    /// preserves visibility while moving native parenting, defaults, focus and grabs.
    pub(crate) fn set_relative_owned(
        &self,
        relative: Option<&WidgetState>,
        identity: OwnerId,
        transfer: bool,
    ) -> Result<(), PopoverError> {
        self.live()?;
        let unchanged = match (self.get_relative_to(), relative) {
            (None, None) => self.0.state.borrow().relative.is_none(),
            (Some(old), Some(new)) => old.shares_state_with(new),
            _ => false,
        };
        if unchanged {
            if let (true, Some(anchor)) = (transfer, self.0.state.borrow_mut().relative.as_mut()) {
                anchor.identity = identity;
            }
            return Ok(());
        }
        // GTK accepts a destroyed widget as anchor; it is stored without observers or window.
        if let Some(relative) = relative.filter(|relative| !relative.is_destroyed()) {
            if relative.shares_state_with(&self.widget()) || relative.is_ancestor(&self.widget())? {
                return Err(WidgetError::ParentCycle.into());
            }
        }
        let had_anchor = self.0.state.borrow().relative.is_some();
        // Unparenting unmaps/unrealizes the native child without closing the logical popup.
        // Retire old window observers before restoring focus so that restoration cannot hide it.
        drop(self.0.window_watch.borrow_mut().take());
        self.apply_modality(false)?;
        self.restore_default()?;
        let removed = self.leave_window()?;
        drop(self.0.state.borrow_mut().relative.take());
        let mut published = removed.map(publish_parent).transpose().map(drop);
        match relative {
            Some(relative) if relative.is_destroyed() => {
                self.0.state.borrow_mut().relative = Some(Anchor {
                    identity,
                    widget: relative.downgrade(),
                    observers: None,
                });
                self.update_scrollable();
                self.widget().set_action_parent(None)?
            }
            Some(relative) => {
                let anchor = self.connect_anchor(relative, identity)?;
                self.0.state.borrow_mut().relative = Some(anchor);
                self.widget().set_action_parent(Some(relative))?;
                published = published.and(self.enter_window(relative));
            }
            None => {
                self.update_scrollable();
                self.widget().set_action_parent(None)?
            }
        }
        if self.widget().is_visible() {
            self.watch_window()?;
            if self.get_modal() && self.0.state.borrow().open {
                published = published.and(self.apply_modality(true));
            }
        }
        // gtk_popover_set_relative_to notifies once in update_relative_to, and once more when it
        // replaces or clears an earlier anchor (probes gtk2-r08 popedge, fin-last popanchor).
        self.notify(PopoverProperty::RelativeTo);
        if had_anchor {
            self.notify(PopoverProperty::RelativeTo);
        }
        published
    }

    // Observes the anchor: destroy drops it, hierarchy-changed moves the popover to the anchor's
    // new window, unmap pops it down and size-allocate places it again.
    fn connect_anchor(
        &self,
        relative: &WidgetState,
        identity: OwnerId,
    ) -> Result<Anchor, PopoverError> {
        let keep = |popover: &Popover, result: Result<(), PopoverError>| {
            if let Err(error) = result {
                popover.0.last_error.replace(Some(error));
            }
        };
        let weak = self.downgrade();
        let handler = relative.connect_changed(move |change| {
            if let (WidgetChange::Destroyed, Some(popover)) = (change, weak.upgrade()) {
                keep(&popover, popover.relative_destroyed());
            }
        });
        let weak = self.downgrade();
        let hierarchy = relative.connect_parent_lifecycle(
            WidgetParentLifecycleKind::HierarchyChanged,
            false,
            move |_| {
                if let Some(popover) = weak.upgrade() {
                    keep(&popover, popover.relative_hierarchy_changed());
                }
            },
        );
        let weak = self.downgrade();
        let mapping = relative.connect_mapping_changed(move |change| {
            if let (false, Some(popover)) = (change.current, weak.upgrade()) {
                keep(&popover, popover.relative_unmapped());
            }
        });
        let weak = self.downgrade();
        let allocated = relative.connect_size_allocate(move |_| {
            if let Some(popover) = weak.upgrade() {
                keep(&popover, popover.relative_allocated());
            }
        });
        if let (Ok(handler), Ok(hierarchy), Ok(mapping), Ok(allocated)) =
            (&handler, &hierarchy, &mapping, &allocated)
        {
            return Ok(Anchor {
                identity,
                widget: relative.downgrade(),
                observers: Some(AnchorObservers {
                    handler: *handler,
                    hierarchy: *hierarchy,
                    mapping: *mapping,
                    allocated: *allocated,
                }),
            });
        }
        // A dead anchor refuses connections; undo the ones that were made.
        if let Ok(id) = handler {
            relative.disconnect_changed(id);
        }
        if let Ok(id) = hierarchy {
            relative.disconnect_parent_lifecycle(WidgetParentLifecycleKind::HierarchyChanged, id);
        }
        if let Ok(id) = mapping {
            relative.disconnect_mapping_changed(id);
        }
        if let Ok(id) = allocated {
            relative.disconnect_size_allocate(id);
        }
        Err(WidgetError::HierarchyUnavailable.into())
    }

    fn home_window(&self) -> Option<crate::window::Window> {
        let home = self.0.state.borrow().home.clone();
        home.and_then(|window| window.upgrade())
    }

    /// _gtk_window_add_popover + gtk_widget_set_parent: the anchor's nearest GtkWindow ancestor
    /// (a nested window or plug included) adopts the popover, realizing or mapping it as needed.
    fn enter_window(&self, relative: &WidgetState) -> Result<(), PopoverError> {
        self.update_scrollable();
        let Some(window) = relative.nearest_window()? else {
            return Ok(());
        };
        let parent = window.widget();
        let transition = self.widget().prepare_parent_transition(Some(&parent))?;
        self.widget()
            .claim_container_parent(self.0.owner, &parent)?;
        window.add_popover(self, true);
        self.0.state.borrow_mut().home = Some(window.downgrade());
        publish_parent(transition)
    }

    /// _gtk_window_remove_popover: the popover is unmapped, unrealized and released by its
    /// window; the returned transition publishes the unparent signals.
    fn leave_window(&self) -> Result<Option<WidgetParentTransition>, PopoverError> {
        let removed = self.prepare_unparent();
        let home = self.0.state.borrow_mut().home.take();
        self.widget().release_container_parent(self.0.owner);
        if let Some(window) = home.and_then(|window| window.upgrade()) {
            window.remove_popover(&self.widget());
        }
        removed
    }

    // _gtk_popover_parent_hierarchy_changed: a popover whose anchor moved to another window (or
    // out of any) releases its grab and moves along.
    fn relative_hierarchy_changed(&self) -> Result<(), PopoverError> {
        let Some(relative) = self.live_relative() else {
            return Ok(());
        };
        self.update_scrollable();
        let target = relative.nearest_window()?;
        let same = match (self.home_window(), &target) {
            (None, None) => true,
            (Some(current), Some(target)) => current.widget().shares_state_with(&target.widget()),
            _ => false,
        };
        if same {
            return Ok(());
        }
        let group = self.0.state.borrow_mut().group.take();
        if let Some(group) = group {
            group.remove_grab(&self.widget());
        }
        if let Some(transition) = self.leave_window()? {
            publish_parent(transition)?;
        }
        self.enter_window(&relative)
    }

    // _gtk_popover_parent_unmap: the anchor unmapping closes a showing or shown popover.
    fn relative_unmapped(&self) -> Result<(), PopoverError> {
        match self.transition_state() {
            PopoverTransitionState::Showing | PopoverTransitionState::Shown => self.popdown(),
            _ => Ok(()),
        }
    }

    // _gtk_popover_parent_size_allocate: a shown popover follows its anchor, unless the
    // window's own allocation pass is about to place every popover anyway.
    fn relative_allocated(&self) -> Result<(), PopoverError> {
        let Some(window) = self.home_window() else {
            return Ok(());
        };
        if window.allocating_popovers() || !self.widget().is_visible() {
            return Ok(());
        }
        self.place_in_window(&window)
    }

    // GTK hides the popover (closed, modality released) when its relative widget unmaps during
    // destroy and the window drops it; relative-to keeps the dead anchor without a notify.
    fn relative_destroyed(&self) -> Result<(), PopoverError> {
        if self.0.state.borrow().relative.is_none() {
            return Ok(());
        }
        let group = self.0.state.borrow_mut().group.take();
        if let Some(group) = group {
            group.remove_grab(&self.widget());
        }
        let previous = self.0.state.borrow_mut().previous_focus.take();
        let hidden = self.widget().hide().map_err(PopoverError::from);
        if std::mem::replace(&mut self.0.state.borrow_mut().open, false) {
            self.0.closed.emit(self);
        }
        let removed = self.leave_window();
        self.update_scrollable();
        let unparented = removed.and_then(|removed| removed.map(publish_parent).transpose());
        let refocus = previous
            .flatten()
            .and_then(|widget| widget.upgrade())
            .filter(WidgetState::is_drawable)
            .map_or(Ok(()), |widget| widget.grab_focus().map(drop));
        let detached = self.widget().set_action_parent(None);
        hidden
            .and(unparented.map(drop))
            .and(refocus.map_err(PopoverError::from))
            .and(detached.map_err(PopoverError::from))
    }

    // _gtk_window_remove_popover's gtk_widget_unparent: the anchored popover is unmapped and
    // unrealized while its window claim still holds.
    fn prepare_unparent(&self) -> Result<Option<WidgetParentTransition>, PopoverError> {
        let widget = self.widget();
        let anchored = matches!(widget.checked_container_parent(), Ok(Some(_)));
        if !anchored || widget.is_destroyed() {
            return Ok(None);
        }
        Ok(Some(widget.prepare_parent_transition(None)?))
    }

    /// Releases the anchor only while identity still owns it.
    pub(crate) fn detach_relative_owned(&self, identity: OwnerId) -> Result<(), PopoverError> {
        if self.anchor_identity() != Some(identity) {
            return Ok(());
        }
        let closing = self.popdown_now();
        let restoration = self.restore_default();
        if self.anchor_identity() != Some(identity) {
            return closing.and(restoration);
        }
        let removed = self.leave_window();
        let retired = self.0.state.borrow_mut().relative.take();
        let unparented = removed.and_then(|removed| removed.map(publish_parent).transpose());
        let group = self.0.state.borrow_mut().group.take();
        if let Some(group) = group {
            group.remove_grab(&self.widget());
        }
        drop(retired);
        let detached = self.widget().set_action_parent(None);
        self.notify(PopoverProperty::RelativeTo);
        closing
            .and(restoration)
            .and(unparented.map(drop))
            .and(detached.map_err(PopoverError::from))
    }

    pub fn get_pointing_to(&self) -> Option<GdkRectangle> {
        self.0.state.borrow().pointing
    }

    /// gtk_popover_set_pointing_to takes any rectangle (no size guard) and notifies on every
    /// call, an equal rectangle included.
    pub fn set_pointing_to(&self, rectangle: Option<GdkRectangle>) -> Result<(), PopoverError> {
        self.live()?;
        self.0.state.borrow_mut().pointing = rectangle;
        self.notify(PopoverProperty::PointingTo);
        Ok(())
    }

    pub fn get_position(&self) -> PopoverPosition {
        self.0.state.borrow().position
    }

    pub fn set_position(&self, value: PopoverPosition) -> Result<(), PopoverError> {
        self.live()?;
        if std::mem::replace(&mut self.0.state.borrow_mut().position, value) != value {
            self.notify(PopoverProperty::Position);
        }
        Ok(())
    }

    pub fn get_constrain_to(&self) -> PopoverConstraint {
        self.0.state.borrow().constraint
    }

    pub fn set_constrain_to(&self, value: PopoverConstraint) -> Result<(), PopoverError> {
        self.live()?;
        if std::mem::replace(&mut self.0.state.borrow_mut().constraint, value) != value {
            self.notify(PopoverProperty::ConstrainTo);
        }
        Ok(())
    }

    pub fn get_modal(&self) -> bool {
        self.0.state.borrow().modal
    }

    /// A visible popover takes or releases its window-group grab immediately.
    pub fn set_modal(&self, value: bool) -> Result<(), PopoverError> {
        self.live()?;
        if std::mem::replace(&mut self.0.state.borrow_mut().modal, value) == value {
            return Ok(());
        }
        if self.widget().is_visible() {
            self.apply_modality(value)?;
        }
        self.notify(PopoverProperty::Modal);
        Ok(())
    }

    pub fn get_transitions_enabled(&self) -> bool {
        self.0.state.borrow().transitions
    }

    pub fn set_transitions_enabled(&self, value: bool) -> Result<(), PopoverError> {
        self.live()?;
        if std::mem::replace(&mut self.0.state.borrow_mut().transitions, value) != value {
            self.notify(PopoverProperty::TransitionsEnabled);
        }
        Ok(())
    }

    pub fn child(&self) -> Option<OwnedWidget> {
        let state = self.0.state.borrow();
        state.child.as_ref().map(|(_, child)| child.clone())
    }

    /// Replace the content; this also drops any bound menu model.
    pub fn set_child(&self, child: Option<&OwnedWidget>) -> Result<(), PopoverError> {
        if !self.is_child(child) {
            drop(self.0.model_binding.borrow_mut().take());
        }
        self.set_child_body(child)
    }

    fn is_child(&self, child: Option<&OwnedWidget>) -> bool {
        match (self.child(), child) {
            (None, None) => true,
            (Some(old), Some(new)) => old.shares_object_with(new),
            _ => false,
        }
    }

    fn set_child_body(&self, child: Option<&OwnedWidget>) -> Result<(), PopoverError> {
        self.live()?;
        if self.is_child(child) {
            return Ok(());
        }
        if let Some(child) = child {
            child.widget_state().ensure_live()?;
            if child.widget_state().has_container_parent() {
                return Err(WidgetError::AlreadyParented.into());
            }
        }
        let old = self.0.state.borrow_mut().child.take();
        self.0.state.borrow_mut().allocation = None;
        if let Some((id, object)) = old {
            if let Err(error) = self.0.body.remove(id) {
                self.0.state.borrow_mut().child = Some((id, object));
                return Err(error.into());
            }
        }
        if let Some(child) = child {
            let id = self.0.body.add(child.clone())?;
            self.0.state.borrow_mut().child = Some((id, child.clone()));
        }
        Ok(())
    }

    pub fn get_default_widget(&self) -> Option<OwnedWidget> {
        self.0.state.borrow().default.clone()
    }

    /// While mapped, the new default is installed in the window immediately.
    pub fn set_default_widget(&self, object: Option<&OwnedWidget>) -> Result<(), PopoverError> {
        self.live()?;
        if object.is_some_and(|object| !object.widget_state().can_default()) {
            return Err(PopoverError::InvalidDefault);
        }
        let same = match (self.0.state.borrow().default.as_ref(), object) {
            (None, None) => true,
            (Some(old), Some(new)) => old.widget_state().shares_state_with(&new.widget_state()),
            _ => false,
        };
        if same {
            return Ok(());
        }
        self.0.state.borrow_mut().default = object.cloned();
        if self.widget().get_mapped() {
            self.install_default()?;
        }
        Ok(())
    }

    // priv->window: the GtkWindow the popover is a child of.
    fn window(&self) -> Result<crate::window::Window, PopoverError> {
        let window = self.widget().nearest_window()?;
        window.ok_or(PopoverError::MissingWindow)
    }

    fn install_default(&self) -> Result<(), PopoverError> {
        let window = self.window()?;
        if self.0.state.borrow().previous_default.is_none() {
            self.capture_previous_default()?;
        }
        let default = self.get_default_widget();
        window.set_default_widget(default.as_ref())?;
        Ok(())
    }

    fn capture_previous_default(&self) -> Result<(), PopoverError> {
        let window = self.window()?;
        let captured = (window.downgrade(), window.get_default_widget());
        self.0.state.borrow_mut().previous_default = Some(captured);
        Ok(())
    }

    fn restore_default(&self) -> Result<(), PopoverError> {
        let default = self.get_default_widget();
        self.restore_default_for(default.as_ref())
    }

    fn restore_default_for(&self, default: Option<&OwnedWidget>) -> Result<(), PopoverError> {
        let previous = self.0.state.borrow_mut().previous_default.take();
        restore_popover_default(previous, default)
    }

    // gtk_popover_button_release: after an armed press, a release on the popover outside its
    // child, or on a widget outside the popover, pops it down.
    fn release_outside(&self, event: &crate::gdk_event::GdkEvent) -> Result<(), PopoverError> {
        if !self.0.button_pressed.get() {
            return Ok(());
        }
        let widget = self.widget();
        let runtime = widget.current_event_runtime()?;
        let source = runtime
            .as_ref()
            .and_then(|runtime| runtime.get_event_widget(event));
        let outside = match (source, self.child()) {
            (Some(source), Some(child)) if source.shares_state_with(&widget) => {
                let child = child.widget_state();
                let point = runtime
                    .as_ref()
                    .map(|runtime| runtime.event_coordinates().point(event, &child))
                    .transpose()
                    .map_err(|_| PopoverError::InvalidGeometry)?;
                let allocation = child.allocation();
                point.is_some_and(|point| {
                    point.x < 0.0
                        || point.y < 0.0
                        || point.x > f64::from(allocation.width)
                        || point.y > f64::from(allocation.height)
                })
            }
            (Some(source), _) => !source.is_ancestor(&widget)?,
            (None, _) => true,
        };
        if outside {
            self.popdown()?;
        }
        Ok(())
    }

    // Delivers a redirected key to the window focus when it is inside the popover.
    fn forward_key(
        &self,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<Option<bool>, PopoverError> {
        let window = self.window()?;
        let Some(focus) = window.get_focus().map(|focus| focus.widget_state()) else {
            return Ok(None);
        };
        if !focus.is_ancestor(&self.widget())? {
            return Ok(None);
        }
        let Some(runtime) = self.widget().current_event_runtime()? else {
            return Ok(None);
        };
        let handled = runtime
            .widget_event(&focus, event)
            .map_err(|_| PopoverError::MissingWindow)?;
        Ok(Some(handled))
    }

    // gtk_popover_apply_modality: entering saves the window focus, takes the group grab and focuses
    // the first child; leaving refocuses the saved widget while drawable, else the window.
    fn apply_modality(&self, modal: bool) -> Result<(), PopoverError> {
        // gtk_popover_apply_modality does nothing for a popover outside any window.
        let Ok(window) = self.window() else {
            return Ok(());
        };
        if modal {
            let previous = window
                .get_focus()
                .map(|focus| focus.widget_state().downgrade());
            self.0.state.borrow_mut().previous_focus = Some(previous);
            self.reconcile_grab()?;
            window.set_focus(None)?;
            self.widget()
                .child_focus(crate::widget::WidgetFocusDirection::TabForward)?;
            return Ok(());
        }
        let group = self.0.state.borrow_mut().group.take();
        if let Some(group) = group {
            group.remove_grab(&self.widget());
        }
        let Some(previous) = self.0.state.borrow_mut().previous_focus.take() else {
            return Ok(());
        };
        let previous = previous
            .and_then(|widget| widget.upgrade())
            .filter(WidgetState::is_drawable);
        match previous {
            Some(widget) => widget.grab_focus()?,
            None => window.widget().grab_focus()?,
        };
        Ok(())
    }

    // GTK maps a shown popover before gtk_popover_apply_modality focuses its first child; a
    // popover shown unmapped focuses it here once mapped, unless the window focus was set.
    fn focus_modal_child(&self) -> Result<(), PopoverError> {
        if !self.get_modal() || !self.0.state.borrow().open || self.window()?.get_focus().is_some()
        {
            return Ok(());
        }
        self.widget()
            .child_focus(crate::widget::WidgetFocusDirection::TabForward)?;
        Ok(())
    }

    fn reconcile_grab(&self) -> Result<(), PopoverError> {
        let old = self.0.state.borrow_mut().group.take();
        if let Some(group) = old {
            group.remove_grab(&self.widget());
        }
        if self.get_modal() && self.widget().is_visible() {
            let group = self.window()?.get_group();
            group
                .add_grab(&self.0.body_object)
                .map_err(|_| PopoverError::MissingWindow)?;
            self.0.state.borrow_mut().group = Some(group);
        }
        Ok(())
    }
}

fn invalid<E>(_: E) -> PopoverError {
    PopoverError::InvalidGeometry
}

fn opposite_position(position: PopoverPosition) -> PopoverPosition {
    match position {
        PopoverPosition::Top => PopoverPosition::Bottom,
        PopoverPosition::Bottom => PopoverPosition::Top,
        PopoverPosition::Left => PopoverPosition::Right,
        PopoverPosition::Right => PopoverPosition::Left,
    }
}

// Restores the saved window default only while the window still shows this popover's default.
fn restore_popover_default(
    previous: Option<(WeakWindow, Option<WindowDefaultTarget>)>,
    default: Option<&OwnedWidget>,
) -> Result<(), PopoverError> {
    let Some((window, previous)) = previous else {
        return Ok(());
    };
    let Some(window) = window
        .upgrade()
        .filter(|window| !window.widget().is_destroyed())
    else {
        return Ok(());
    };
    let same = match (window.get_default_widget(), default) {
        (None, None) => true,
        (Some(current), Some(default)) => current
            .widget_state()
            .shares_state_with(&default.widget_state()),
        _ => false,
    };
    if !same {
        return Ok(());
    }
    match previous {
        Some(WindowDefaultTarget::Widget(object)) => window.set_default_widget(Some(&object))?,
        Some(WindowDefaultTarget::Button(button)) => window.set_default_button(Some(&button))?,
        None => window.set_default_widget(None)?,
    }
    Ok(())
}

impl Popover {
    /// gtk_popover_popup: show (applying modality), then fade and slide in when transitions run;
    /// an unanchored popover is shown too (never mapped); a failed show hides it again.
    pub fn popup(&self) -> Result<(), PopoverError> {
        self.live()?;
        if matches!(
            self.transition_state(),
            PopoverTransitionState::Showing | PopoverTransitionState::Shown
        ) {
            return Ok(());
        }
        let earlier = self.0.last_error.take();
        self.widget().show()?;
        if let Some(error) = self.0.last_error.replace(earlier) {
            let _ = self.widget().hide();
            return Err(error);
        }
        if self.transitions_active() {
            self.set_transition_state(PopoverTransitionState::Showing)?;
        }
        Ok(())
    }

    /// gtk_popover_popdown: hide now, or fade out when transitions run; closed is emitted and
    /// modality released immediately either way.
    pub fn popdown(&self) -> Result<(), PopoverError> {
        self.live()?;
        if matches!(
            self.transition_state(),
            PopoverTransitionState::Hiding | PopoverTransitionState::Hidden
        ) {
            return Ok(());
        }
        // GTK emits closed (and releases modality) while the popover is still shown, then hides
        // it or starts the hiding transition.
        let closed = self.hide_internal();
        if self.transitions_active() {
            self.set_transition_state(PopoverTransitionState::Hiding)?;
        } else {
            self.widget().hide()?;
        }
        closed
    }

    // Anchor changes remove the popover at once, without a hiding transition.
    fn popdown_now(&self) -> Result<(), PopoverError> {
        let closed = self.popdown();
        self.widget().hide()?;
        closed
    }

    pub fn transition_state(&self) -> PopoverTransitionState {
        self.0.state.borrow().transition
    }

    /// The current slide offset away from the pointed rectangle, in pixels.
    pub fn transition_offset(&self) -> f64 {
        self.0.state.borrow().transition_diff
    }

    // transitions_enabled(): the property and the gtk-enable-animations setting.
    fn transitions_active(&self) -> bool {
        self.get_transitions_enabled()
            && self
                .widget()
                .setting_boolean(POPOVER_ANIMATION_SETTING, true)
    }

    // gtk_popover_show: any show marks the popover open and applies modality.
    fn shown(&self) -> Result<(), PopoverError> {
        {
            let mut state = self.0.state.borrow_mut();
            state.open = true;
            state.transition = PopoverTransitionState::Shown;
        }
        self.watch_window()?;
        if self.get_modal() {
            self.apply_modality(true)
        } else {
            self.reconcile_grab()
        }
    }

    // gtk_popover_hide: closes like popdown, stops a transition and restores full opacity.
    fn hidden(&self) -> Result<(), PopoverError> {
        let closed = self.hide_internal();
        self.stop_transition();
        {
            let mut state = self.0.state.borrow_mut();
            state.transition = PopoverTransitionState::Hidden;
            state.transition_diff = 0.0;
            state.tracker = PopoverProgressTracker::default();
        }
        self.0.button_pressed.set(false);
        drop(self.0.window_watch.borrow_mut().take());
        let group = self.0.state.borrow_mut().group.take();
        if let Some(group) = group {
            group.remove_grab(&self.widget());
        }
        self.widget().set_opacity(POPOVER_OPAQUE)?;
        if !self.widget().get_mapped() {
            self.restore_default()?;
        }
        closed
    }

    // gtk_popover_hide_internal: the first close emits closed and releases modality.
    fn hide_internal(&self) -> Result<(), PopoverError> {
        if !std::mem::replace(&mut self.0.state.borrow_mut().open, false) {
            return Ok(());
        }
        self.0.closed.emit(self);
        if self.get_modal() {
            self.apply_modality(false)?;
        }
        Ok(())
    }

    // gtk_popover_set_state: unrealized popovers or disabled transitions jump to the end state.
    fn set_transition_state(&self, mut target: PopoverTransitionState) -> Result<(), PopoverError> {
        if !self.transitions_active() || !self.widget().get_realized() {
            target = match target {
                PopoverTransitionState::Showing => PopoverTransitionState::Shown,
                PopoverTransitionState::Hiding => PopoverTransitionState::Hidden,
                other => other,
            };
        }
        self.0.state.borrow_mut().transition = target;
        match target {
            PopoverTransitionState::Showing | PopoverTransitionState::Hiding => {
                self.start_transition()
            }
            PopoverTransitionState::Shown | PopoverTransitionState::Hidden => {
                self.stop_transition();
                self.widget()
                    .set_visible(target == PopoverTransitionState::Shown)?;
                Ok(())
            }
        }
    }

    fn start_transition(&self) -> Result<(), PopoverError> {
        if self.0.tick.get().is_some() {
            return Ok(());
        }
        self.0.state.borrow_mut().tracker = PopoverProgressTracker::start();
        let weak = self.downgrade();
        let tick = self.widget().add_tick_callback(move |tick| {
            let Some(popover) = weak.upgrade() else {
                return false;
            };
            let frame = tick.clock.get_frame_time().ok();
            match popover.animate(frame) {
                Ok(running) => running,
                Err(error) => {
                    popover.0.tick.set(None);
                    popover.0.last_error.replace(Some(error));
                    false
                }
            }
        })?;
        self.0.tick.set(Some(tick));
        Ok(())
    }

    fn stop_transition(&self) {
        if let Some(tick) = self.0.tick.take() {
            self.widget().remove_tick_callback(tick);
        }
    }

    // show_animate_cb: skip the first frame, then ease opacity and the slide offset; at the end
    // Showing settles to Shown (or starts Hiding when closed meanwhile), Hiding hides.
    fn animate(&self, frame_us: Option<i64>) -> Result<bool, PopoverError> {
        let (state, t, finished) = {
            let mut state = self.0.state.borrow_mut();
            let tracker = &mut state.tracker;
            if tracker.first_frame_skipped {
                if let Some(frame) = frame_us {
                    tracker.advance(frame);
                }
            } else {
                tracker.first_frame_skipped = true;
            }
            let t = tracker.ease_out_cubic();
            let finished = tracker.finished();
            match state.transition {
                PopoverTransitionState::Showing => {
                    state.transition_diff = POPOVER_TRANSITION_DIFF - POPOVER_TRANSITION_DIFF * t
                }
                PopoverTransitionState::Hiding => {
                    state.transition_diff = -POPOVER_TRANSITION_DIFF * t
                }
                _ => {}
            }
            (state.transition, t, finished)
        };
        match state {
            PopoverTransitionState::Showing => self.widget().set_opacity(t)?,
            PopoverTransitionState::Hiding => self.widget().set_opacity(POPOVER_OPAQUE - t)?,
            _ => {}
        }
        self.0.state.borrow_mut().allocation = None;
        match self.home_window() {
            Some(window) => self.place_in_window(&window)?,
            None => self.widget().queue_allocate()?,
        }
        if !finished {
            return Ok(true);
        }
        self.0.tick.set(None);
        if state == PopoverTransitionState::Showing {
            self.set_transition_state(PopoverTransitionState::Shown)?;
            if !self.0.state.borrow().open {
                self.set_transition_state(PopoverTransitionState::Hiding)?;
            }
        } else {
            self.widget().hide()?;
        }
        Ok(false)
    }

    // Connects window set-focus, window is-active and anchor grab-notify for this showing.
    fn watch_window(&self) -> Result<(), PopoverError> {
        if self.0.window_watch.borrow().is_some() {
            return Ok(());
        }
        let Ok(window) = self.window() else {
            return Ok(());
        };
        let weak = self.downgrade();
        let set_focus = window.connect_set_focus(false, move |request| {
            if let Some(popover) = weak.upgrade() {
                popover.window_set_focus(request.target.as_ref());
            }
        });
        let blocked = Rc::new(Cell::new(false));
        let weak = self.downgrade();
        let flag = blocked.clone();
        let active = window.widget().connect_notify(Some("is-active"), move |_| {
            if let Some(popover) = weak.upgrade() {
                popover.window_active_changed(&flag);
            }
        });
        let relative = self.live_relative();
        let grab_notify = match &relative {
            Some(relative) => {
                let weak = self.downgrade();
                let flag = blocked.clone();
                Some(relative.connect_grab_notify(false, move |_| {
                    if let (Some(popover), false) = (weak.upgrade(), flag.get()) {
                        popover.parent_grab_notify();
                    }
                })?)
            }
            None => None,
        };
        self.0.window_watch.replace(Some(PopoverWindowWatch {
            window: window.downgrade(),
            relative: relative.as_ref().map(WidgetState::downgrade),
            set_focus,
            active,
            grab_notify,
        }));
        Ok(())
    }

    // window_set_focus: focus moving outside a modal popover (and the popovers nested in it
    // through their anchors) hides it.
    fn window_set_focus(&self, target: Option<&OwnedWidget>) {
        let Some(target) = target.map(OwnedWidget::widget_state) else {
            return;
        };
        if !self.get_modal() || !self.widget().is_drawable() {
            return;
        }
        let widget = self.widget();
        if target.shares_state_with(&widget) || target.is_ancestor(&widget).unwrap_or(false) {
            return;
        }
        self.0.state.borrow_mut().previous_focus = None;
        if let Err(error) = self.widget().hide() {
            self.0.last_error.replace(Some(error.into()));
        }
    }

    // window_active_changed: an active window regains the grab and focus, an inactive one
    // releases the grab and blocks anchor grab-notify until reactivation.
    fn window_active_changed(&self, grab_notify_blocked: &Cell<bool>) {
        if !self.get_modal() || !self.widget().is_drawable() {
            return;
        }
        let result = (|| -> Result<(), PopoverError> {
            let window = self.window()?;
            if window.is_active() {
                self.reconcile_grab()?;
                let widget = self.widget();
                let inside = window.get_focus().is_some_and(|focus| {
                    focus.widget_state().is_ancestor(&widget).unwrap_or(false)
                });
                if !inside {
                    widget.grab_focus()?;
                }
                grab_notify_blocked.set(false);
            } else {
                grab_notify_blocked.set(true);
                let group = self.0.state.borrow_mut().group.take();
                if let Some(group) = group {
                    group.remove_grab(&self.widget());
                }
            }
            Ok(())
        })();
        if let Err(error) = result {
            self.0.last_error.replace(Some(error));
        }
    }

    // _gtk_popover_parent_grab_notify: a modal popover that lost its grab to a non-popover
    // grab (or to none) pops down.
    fn parent_grab_notify(&self) {
        if !self.get_modal() || !self.widget().is_visible() {
            return;
        }
        let Ok(window) = self.window() else {
            return;
        };
        let group = window.get_group();
        if group.has_grab(&self.widget()) {
            return;
        }
        let current = group.get_current_grab();
        let popover_grab = current
            .is_some_and(|grab| grab.widget_state().style_class().get_css_name() == "popover");
        if !popover_grab {
            if let Err(error) = self.popdown() {
                self.0.last_error.replace(Some(error));
            }
        }
    }

    /// A modal popover closes on a press outside its last allocation.
    pub fn dismiss_pointer(&self, x: i64, y: i64) -> Result<bool, PopoverError> {
        if !self.get_modal() || !self.widget().is_visible() {
            return Ok(false);
        }
        let allocation = self.allocation().ok_or(PopoverError::Unallocated)?;
        let bounds = allocation.bounds;
        if x >= bounds.x() && x < bounds.right() && y >= bounds.y() && y < bounds.bottom() {
            return Ok(false);
        }
        self.popdown()?;
        Ok(true)
    }

    pub fn dismiss_escape(&self) -> Result<bool, PopoverError> {
        if !self.get_modal() || !self.widget().is_visible() {
            return Ok(false);
        }
        self.popdown()?;
        Ok(true)
    }

    /// Place the popover beside its pointing rectangle, flipping to the opposite side when only
    /// that side fits the window and clamping into the window under the Window constraint.
    pub fn allocate(
        &self,
        anchor_bounds: PixelRect,
        window_bounds: PixelRect,
        width: u32,
        height: u32,
    ) -> Result<PopoverAllocation, PopoverError> {
        self.live()?;
        self.live_relative().ok_or(PopoverError::MissingAnchor)?;
        if width == 0 || height == 0 {
            return Err(PopoverError::InvalidGeometry);
        }
        let (pointing, requested, constraint) = {
            let state = self.0.state.borrow();
            (state.pointing, state.position, state.constraint)
        };
        let pointing = match pointing {
            Some(rectangle) => PixelRect::new(
                anchor_bounds
                    .x()
                    .checked_add(i64::from(rectangle.x))
                    .ok_or(invalid(()))?,
                anchor_bounds
                    .y()
                    .checked_add(i64::from(rectangle.y))
                    .ok_or(invalid(()))?,
                rectangle.width as u32,
                rectangle.height as u32,
            )
            .map_err(invalid)?,
            None => anchor_bounds,
        };
        let (width_64, height_64) = (i64::from(width), i64::from(height));
        let fits = |position| match position {
            PopoverPosition::Top => pointing.y() - window_bounds.y() >= height_64,
            PopoverPosition::Bottom => window_bounds.bottom() - pointing.bottom() >= height_64,
            PopoverPosition::Left => pointing.x() - window_bounds.x() >= width_64,
            PopoverPosition::Right => window_bounds.right() - pointing.right() >= width_64,
        };
        let opposite = match requested {
            PopoverPosition::Top => PopoverPosition::Bottom,
            PopoverPosition::Bottom => PopoverPosition::Top,
            PopoverPosition::Left => PopoverPosition::Right,
            PopoverPosition::Right => PopoverPosition::Left,
        };
        let constrained = constraint == PopoverConstraint::Window;
        let position = if constrained && !fits(requested) && fits(opposite) {
            opposite
        } else {
            requested
        };
        // gtk_popover_update_position shifts the pointed rectangle by the transition offset.
        let diff = self.0.state.borrow().transition_diff.round() as i64;
        let (shift_x, shift_y) = match position {
            PopoverPosition::Top => (0, diff),
            PopoverPosition::Bottom => (0, -diff),
            PopoverPosition::Left => (diff, 0),
            PopoverPosition::Right => (-diff, 0),
        };
        let pointing = PixelRect::new(
            pointing.x().checked_add(shift_x).ok_or(invalid(()))?,
            pointing.y().checked_add(shift_y).ok_or(invalid(()))?,
            pointing.width(),
            pointing.height(),
        )
        .map_err(invalid)?;
        let centered_x = pointing
            .x()
            .checked_add((i64::from(pointing.width()) - width_64) / 2);
        let centered_y = pointing
            .y()
            .checked_add((i64::from(pointing.height()) - height_64) / 2);
        let (x, y) = match position {
            PopoverPosition::Top => (centered_x, pointing.y().checked_sub(height_64)),
            PopoverPosition::Bottom => (centered_x, Some(pointing.bottom())),
            PopoverPosition::Left => (pointing.x().checked_sub(width_64), centered_y),
            PopoverPosition::Right => (Some(pointing.right()), centered_y),
        };
        let (mut x, mut y) = (x.ok_or(invalid(()))?, y.ok_or(invalid(()))?);
        if constrained {
            if width > window_bounds.width() || height > window_bounds.height() {
                return Err(PopoverError::InvalidGeometry);
            }
            x = x.clamp(window_bounds.x(), window_bounds.right() - width_64);
            y = y.clamp(window_bounds.y(), window_bounds.bottom() - height_64);
        }
        let bounds = PixelRect::new(x, y, width, height).map_err(invalid)?;
        let narrow = |value: i64| i32::try_from(value).map_err(invalid);
        let (width_32, height_32) = (narrow(width_64)?, narrow(height_64)?);
        self.widget()
            .size_allocate(GdkRectangle {
                x: narrow(x)?,
                y: narrow(y)?,
                width: width_32,
                height: height_32,
            })
            .map_err(invalid)?;
        if let Some(child) = self.child() {
            child
                .widget_state()
                .size_allocate(GdkRectangle {
                    x: 0,
                    y: 0,
                    width: width_32,
                    height: height_32,
                })
                .map_err(invalid)?;
        }
        let allocation = PopoverAllocation {
            bounds,
            pointing_to: pointing,
            effective_position: position,
        };
        self.0.state.borrow_mut().allocation = Some(allocation.clone());
        Ok(allocation)
    }

    pub fn allocation(&self) -> Option<PopoverAllocation> {
        self.0.state.borrow().allocation.clone()
    }

    // get_effective_position: left and right swap in right-to-left.
    fn effective_position(&self, position: PopoverPosition) -> PopoverPosition {
        let mirrored = self.widget().direction() == WidgetLayoutDirection::RightToLeft;
        match position {
            PopoverPosition::Left if mirrored => PopoverPosition::Right,
            PopoverPosition::Right if mirrored => PopoverPosition::Left,
            other => other,
        }
    }

    /// gtk_popover_update_position + popover_size_allocate for a shown popover: preferred side if
    /// it fits, else the fitting opposite, else the least overshoot; the window then places it.
    pub(crate) fn place_in_window(
        &self,
        window: &crate::window::Window,
    ) -> Result<(), PopoverError> {
        let widget = self.widget();
        if !widget.is_visible() || !window.has_popover(&widget) {
            return Ok(());
        }
        let Some(relative) = self.live_relative() else {
            return Ok(());
        };
        self.set_final_position(self.get_position());
        let (_, request) = widget.get_preferred_size().map_err(placement_error)?;
        let area = window.widget().allocation();
        let mut pointing = self.get_pointing_to().unwrap_or_else(|| {
            let allocation = relative.allocation();
            GdkRectangle {
                x: 0,
                y: 0,
                width: allocation.width,
                height: allocation.height,
            }
        });
        if let Some((x, y)) =
            relative.translate_coordinates(&window.widget(), pointing.x, pointing.y)?
        {
            pointing.x = x;
            pointing.y = y;
        }
        let overshoot = |side: PopoverPosition| match side {
            PopoverPosition::Top => request.height - pointing.y,
            PopoverPosition::Bottom => pointing.y + pointing.height + request.height - area.height,
            PopoverPosition::Left => request.width - pointing.x,
            PopoverPosition::Right => pointing.x + pointing.width + request.width - area.width,
        };
        let preferred = self.get_position();
        let side = self.effective_position(preferred);
        let chosen = if overshoot(side) <= 0 {
            preferred
        } else if overshoot(opposite_position(side)) <= 0 {
            opposite_position(preferred)
        } else {
            POPOVER_POSITIONS
                .into_iter()
                .min_by_key(|position| overshoot(self.effective_position(*position)))
                .unwrap_or(preferred)
        };
        // GTK keeps the slide offset in an integer, so the fraction is dropped.
        let diff = self.0.state.borrow().transition_diff as i32;
        match chosen {
            PopoverPosition::Top => pointing.y += diff,
            PopoverPosition::Bottom => pointing.y -= diff,
            PopoverPosition::Left => pointing.x += diff,
            PopoverPosition::Right => pointing.x -= diff,
        }
        self.set_final_position(chosen);
        self.update_child_visible()?;
        window.set_popover_position(&widget, chosen, pointing);
        let rect = window.popover_rect(&widget).map_err(placement_error)?;
        let unchanged = widget.allocation() == rect;
        widget.size_allocate(rect).map_err(placement_error)?;
        // An unchanged allocation still moves the tail (a pointed rectangle moved under a
        // clamped popover): reshape and repaint as gtk_popover_update_position does.
        if unchanged {
            self.update_shape().map_err(placement_error)?;
            widget.queue_draw()?;
        }
        let pixel = |rect: GdkRectangle| {
            let width = u32::try_from(rect.width.max(0)).map_err(invalid)?;
            let height = u32::try_from(rect.height.max(0)).map_err(invalid)?;
            PixelRect::new(i64::from(rect.x), i64::from(rect.y), width, height).map_err(invalid)
        };
        let allocation = PopoverAllocation {
            bounds: pixel(rect)?,
            pointing_to: pixel(pointing)?,
            effective_position: chosen,
        };
        self.0.state.borrow_mut().allocation = Some(allocation);
        Ok(())
    }

    /// place_in_window for the window's allocation pass: a failure stays on the popover.
    pub(crate) fn place_in_window_keeping_error(&self, window: &crate::window::Window) {
        if let Err(error) = self.place_in_window(window) {
            self.0.last_error.replace(Some(error));
        }
    }

    pub fn property(&self, property: PopoverProperty) -> PopoverValue {
        match property {
            PopoverProperty::RelativeTo => PopoverValue::Widget(self.get_relative_to()),
            PopoverProperty::PointingTo => PopoverValue::Rectangle(self.get_pointing_to()),
            PopoverProperty::Position => PopoverValue::Position(self.get_position()),
            PopoverProperty::Modal => PopoverValue::Bool(self.get_modal()),
            PopoverProperty::ConstrainTo => PopoverValue::Constraint(self.get_constrain_to()),
            PopoverProperty::TransitionsEnabled => {
                PopoverValue::Bool(self.get_transitions_enabled())
            }
        }
    }

    pub fn set_property(
        &self,
        property: PopoverProperty,
        value: PopoverValue,
    ) -> Result<(), PopoverError> {
        match (property, value) {
            (PopoverProperty::RelativeTo, PopoverValue::Widget(value)) => {
                self.set_relative_to(value.as_ref())
            }
            (PopoverProperty::PointingTo, PopoverValue::Rectangle(value)) => {
                self.set_pointing_to(value)
            }
            (PopoverProperty::Position, PopoverValue::Position(value)) => self.set_position(value),
            (PopoverProperty::Modal, PopoverValue::Bool(value)) => self.set_modal(value),
            (PopoverProperty::ConstrainTo, PopoverValue::Constraint(value)) => {
                self.set_constrain_to(value)
            }
            (PopoverProperty::TransitionsEnabled, PopoverValue::Bool(value)) => {
                self.set_transitions_enabled(value)
            }
            _ => Err(PopoverError::WrongValue),
        }
    }

    pub fn connect_changed(&self, callback: impl Fn(&PopoverChange) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, id: HandlerId) -> bool {
        self.0.changed.disconnect(id)
    }

    pub fn connect_closed(&self, callback: impl Fn(&Popover) + 'static) -> HandlerId {
        self.0.closed.connect(callback)
    }

    pub fn disconnect_closed(&self, id: HandlerId) -> bool {
        self.0.closed.disconnect(id)
    }

    /// Error from anchor-destruction or terminal cleanup run by a signal handler.
    pub fn take_error(&self) -> Option<PopoverError> {
        self.0.last_error.borrow_mut().take()
    }
}

/// gtkpopover.c tail, shape and parent_scrollable support.
impl Popover {
    /// The side last chosen by placement, else the preferred side (not mirrored for RTL).
    fn final_position(&self) -> PopoverPosition {
        let state = self.0.state.borrow();
        state.final_position.unwrap_or(state.position)
    }

    fn effective_final_position(&self) -> PopoverPosition {
        self.effective_position(self.final_position())
    }

    // A tail moving to the other axis changes the request without a resize, as in GTK.
    fn set_final_position(&self, position: PopoverPosition) {
        let previous = self.final_position();
        self.0.state.borrow_mut().final_position = Some(position);
        if vertical_position(previous) != vertical_position(position) {
            self.widget().discard_request_cache();
        }
    }

    /// The pointed rectangle (the whole anchor without pointing-to) in popover window
    /// coordinates; None without an anchor inside the popover's window.
    fn pointing_in_popover(&self) -> Option<GdkRectangle> {
        let relative = self.live_relative()?;
        let window = self.home_window()?;
        let allocation = relative.allocation();
        let mut rect = self.get_pointing_to().unwrap_or(GdkRectangle {
            x: 0,
            y: 0,
            width: allocation.width,
            height: allocation.height,
        });
        let (x, y) = relative
            .translate_coordinates(&window.widget(), rect.x, rect.y)
            .ok()??;
        let own = self.widget().allocation();
        rect.x = x - own.x;
        rect.y = y - own.y;
        Some(rect)
    }

    fn frame_geometry(
        &self,
        style: &PopoverFrameStyle,
        width: i32,
        height: i32,
    ) -> (GdkRectangle, Option<PopoverTail>) {
        let position = self.effective_final_position();
        let rect = style.rect(width, height, position);
        let tail = self
            .pointing_in_popover()
            .map(|pointing| style.tail(width, height, pointing, position));
        (rect, tail)
    }

    /// gtk_popover_draw's frame: background, border open over the tail (gtk_render_frame_gap), the
    /// tail in the background and the inner half of a border-bottom + 1 stroke along its edges.
    fn draw_frame(&self, draw: &WidgetDraw) -> Result<(), WidgetClassError> {
        use crate::vector_render::{VectorClipRect, VectorClippedPaintFill};
        let widget = self.widget();
        let allocation = widget.allocation();
        let (style, css) = PopoverFrameStyle::capture(&widget)?;
        let (rect, tail) = self.frame_geometry(&style, allocation.width, allocation.height);
        let offset = (allocation.x, allocation.y);
        let clip = VectorClipRect::from_rect(draw.context.clip).map_err(style_error)?;
        let clipped = |fill: crate::vector_render::VectorPaintFill| VectorClippedPaintFill {
            fill,
            clip: Some(clip),
        };
        let pixel = |x: i32, y: i32, width: i32, height: i32| {
            let width = u32::try_from(width).ok().filter(|width| *width > 0)?;
            let height = u32::try_from(height).ok().filter(|height| *height > 0)?;
            PixelRect::new(
                i64::from(x + offset.0),
                i64::from(y + offset.1),
                width,
                height,
            )
            .ok()
        };
        let mut paints = Vec::new();
        if let Some(frame) = pixel(rect.x, rect.y, rect.width, rect.height) {
            paints.extend(
                css.background_fills(frame, Some(clip))
                    .map_err(style_error)?,
            );
        }
        let border = style.border;
        let middle = rect.height - border.top - border.bottom;
        let sides = [
            (
                PopoverPosition::Top,
                rect.x,
                rect.y,
                rect.width,
                border.top,
                css.border,
            ),
            (
                PopoverPosition::Bottom,
                rect.x,
                rect.y + rect.height - border.bottom,
                rect.width,
                border.bottom,
                css.border_bottom,
            ),
            (
                PopoverPosition::Left,
                rect.x,
                rect.y + border.top,
                border.left,
                middle,
                css.border_left,
            ),
            (
                PopoverPosition::Right,
                rect.x + rect.width - border.right,
                rect.y + border.top,
                border.right,
                middle,
                css.border_right,
            ),
        ];
        let gap = tail.map(|tail| tail.gap(rect));
        for (side, x, y, width, height, color) in sides {
            let mut pieces = vec![(x, y, width, height)];
            if let Some((_, start, end)) = gap.filter(|gap| gap.0 == side) {
                pieces = if vertical_position(side) {
                    let start = (rect.x + start).clamp(x, x + width);
                    let end = (rect.x + end).clamp(start, x + width);
                    vec![(x, y, start - x, height), (end, y, x + width - end, height)]
                } else {
                    let start = (rect.y + start).clamp(y, y + height);
                    let end = (rect.y + end).clamp(start, y + height);
                    vec![(x, y, width, start - y), (x, end, width, y + height - end)]
                };
            }
            for (x, y, width, height) in pieces {
                if let Some(piece) = pixel(x, y, width, height) {
                    let flatten = crate::vector_path::FlattenOptions::default();
                    let fill = crate::widget_paint::rectangle_fill(piece, color, flatten)
                        .map_err(style_error)?;
                    paints.push(clipped(fill.into()));
                }
            }
        }
        if let Some(tail) = tail {
            let points = tail.points(offset);
            let fill = popover_polygons(&[&points], css.background, PathFillRule::NonZero)?;
            paints.push(clipped(fill));
            if border.bottom > 0 {
                let ring = tail.border_ring(offset, f64::from(border.bottom + 1));
                let (outer, inner) = ring.split_at(ring.len().min(points.len()));
                let rule = PathFillRule::EvenOdd;
                let fill = popover_polygons(&[outer, inner], css.border, rule)?;
                paints.push(clipped(fill));
            }
        }
        draw.context
            .paint_vector_paints(&paints)
            .map_err(style_error)
    }

    /// gtk_popover_update_shape: a realized popover's window takes the frame and tail as its
    /// bounding shape, which also bounds its input; no shape without a native window.
    fn update_shape(&self) -> Result<(), WidgetClassError> {
        let widget = self.widget();
        if !widget.get_realized() || !widget.get_has_window() {
            return Ok(());
        }
        let Some(window) = widget.get_window() else {
            return Ok(());
        };
        let allocation = widget.allocation();
        let (style, css) = PopoverFrameStyle::capture(&widget)?;
        let (rect, tail) = self.frame_geometry(&style, allocation.width, allocation.height);
        let frame = PopoverRoundedBox::new(rect, &css);
        let region =
            popover_shape_region(allocation.width, allocation.height, tail.as_ref(), &frame);
        let queued =
            window.queue_shape(crate::x11::X11ShapeKind::Bounding, Some(&region), 0.0, 0.0);
        queued
            .map(drop)
            .map_err(|error| WidgetClassError::Native(Box::new(WidgetNativeError::Native(error))))
    }

    /// gtk_popover_update_scrollable: the anchor's nearest GtkScrollable ancestor; scrolling it
    /// places a shown popover again, hiding it while the pointed rectangle is scrolled away.
    fn update_scrollable(&self) {
        let found = self.live_relative().and_then(|relative| {
            let mut current = Some(relative);
            while let Some(widget) = current {
                if let Some(body) = widget.owned_body() {
                    if let Some(scrollable) = body.scrollable() {
                        let adjustments =
                            [WidgetLayoutAxis::Horizontal, WidgetLayoutAxis::Vertical]
                                .map(|axis| scrollable.scroll_adjustment(axis));
                        return Some((widget, adjustments));
                    }
                }
                current = widget.checked_container_parent().ok().flatten();
            }
            None
        });
        let unchanged = {
            let state = self.0.state.borrow();
            match (&state.scrollable, &found) {
                (Some(watch), Some((widget, _))) => watch
                    .scrollable
                    .upgrade()
                    .is_some_and(|current| current.shares_state_with(widget)),
                (None, None) => true,
                _ => false,
            }
        };
        if unchanged {
            return;
        }
        let watch = found.map(|(widget, adjustments)| {
            let adjustments = adjustments
                .into_iter()
                .map(|adjustment| {
                    let weak = self.downgrade();
                    let handler = adjustment.connect_value_changed(move |_| {
                        if let Some(popover) = weak.upgrade() {
                            popover.scrollable_changed();
                        }
                    });
                    (adjustment, handler)
                })
                .collect();
            PopoverScrollWatch {
                scrollable: widget.downgrade(),
                adjustments,
            }
        });
        let retired = std::mem::replace(&mut self.0.state.borrow_mut().scrollable, watch);
        drop(retired);
    }

    fn scrollable_changed(&self) {
        let Some(window) = self.home_window() else {
            return;
        };
        if let Err(error) = self.place_in_window(&window) {
            self.0.last_error.replace(Some(error));
        }
    }

    /// _gtk_popover_update_child_visible: with a scrollable ancestor the popover is not child
    /// visible while the pointed rectangle lies wholly outside the scrollable's parent.
    fn update_child_visible(&self) -> Result<(), PopoverError> {
        let scrollable = {
            let state = self.0.state.borrow();
            state
                .scrollable
                .as_ref()
                .and_then(|watch| watch.scrollable.upgrade())
        };
        let parent = scrollable.and_then(|widget| widget.checked_container_parent().ok().flatten());
        let (Some(parent), Some(relative)) = (parent, self.live_relative()) else {
            return self.set_child_visible(true);
        };
        let allocation = relative.allocation();
        let rect = self.get_pointing_to().unwrap_or(GdkRectangle {
            x: 0,
            y: 0,
            width: allocation.width,
            height: allocation.height,
        });
        let visible = match relative.translate_coordinates_exact(
            &parent,
            f64::from(rect.x),
            f64::from(rect.y),
        )? {
            Some((x, y)) => {
                let area = parent.allocation();
                // GTK retains edge contact. Keep native fractional offsets through this
                // comparison and widen rectangle arithmetic before adding coordinates.
                !(x + f64::from(rect.width) < 0.0
                    || x > f64::from(area.width)
                    || y + f64::from(rect.height) < 0.0
                    || y > f64::from(area.height))
            }
            None => true,
        };
        self.set_child_visible(visible)
    }

    // Only a change reaches the widget: an equal value would reconcile the mapping again from
    // inside the map that placed the popover.
    fn set_child_visible(&self, visible: bool) -> Result<(), PopoverError> {
        let widget = self.widget();
        if widget.is_child_visible() != visible {
            widget.set_child_visible(visible)?;
        }
        Ok(())
    }
}

// One path of closed polygons painted with a solid color under the given fill rule.
fn popover_polygons(
    contours: &[&[(f64, f64)]],
    color: crate::color::ProfiledColor,
    rule: PathFillRule,
) -> Result<crate::vector_render::VectorPaintFill, WidgetClassError> {
    use crate::vector_path::{PathBuilder, PathCommand, PathPoint};
    let mut builder = PathBuilder::new();
    for contour in contours.iter().filter(|contour| !contour.is_empty()) {
        for (index, &(x, y)) in contour.iter().enumerate() {
            let point = PathPoint::new(x, y).map_err(style_error)?;
            let command = if index == 0 {
                PathCommand::Move(point)
            } else {
                PathCommand::Line(point)
            };
            builder.push(command).map_err(style_error)?;
        }
        builder.push(PathCommand::Close).map_err(style_error)?;
    }
    let path = builder
        .snapshot()
        .flatten(crate::vector_path::FlattenOptions::default())
        .map_err(style_error)?;
    Ok(crate::vector_render::VectorPaintFill {
        path: std::sync::Arc::new(path),
        paint: crate::vector_render::VectorPaint::Solid(color),
        rule,
    })
}

#[derive(Debug)]
pub enum PopoverMenuError {
    Popover(PopoverError),
    Stack(crate::stack::StackError),
    Widget(WidgetError),
    /// The page Stack is no longer the popover content.
    DetachedStack,
    InvalidName,
    Style(crate::widget::WidgetStyleError),
    StyleContext(crate::style_context::StyleContextError),
}

impl std::fmt::Display for PopoverMenuError {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(output, "popover menu failure: {self:?}")
    }
}

impl std::error::Error for PopoverMenuError {}

impl From<PopoverError> for PopoverMenuError {
    fn from(error: PopoverError) -> Self {
        Self::Popover(error)
    }
}

impl From<crate::stack::StackError> for PopoverMenuError {
    fn from(error: crate::stack::StackError) -> Self {
        Self::Stack(error)
    }
}

impl From<WidgetError> for PopoverMenuError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PopoverMenuValue {
    VisibleSubmenu(Option<String>),
}

#[derive(Clone)]
pub struct PopoverMenuChange {
    pub menu: PopoverMenu,
    pub visible_submenu: Option<String>,
}

struct PopoverMenuInner {
    popover: Popover,
    stack: crate::stack::Stack,
    // Nonzero while set_visible_submenu runs; it notifies once itself.
    suppress_notify: Cell<usize>,
    stack_handler: Cell<Option<HandlerId>>,
    base_handler: Cell<Option<HandlerId>>,
    changed: Signal<PopoverMenuChange>,
    error: RefCell<Option<PopoverMenuError>>,
}

impl Drop for PopoverMenuInner {
    fn drop(&mut self) {
        if let Some(handler) = self.stack_handler.take() {
            self.stack.disconnect_property_notified(handler);
        }
        if let Some(handler) = self.base_handler.take() {
            self.popover.0.map_changed.disconnect(handler);
        }
    }
}

/// Named Stack pages share Popover content, anchor and dismissal authority; getters read
/// the Stack. Native scheduling and model expansion are separate.
#[derive(Clone)]
pub struct PopoverMenu(Rc<PopoverMenuInner>);

impl std::ops::Deref for PopoverMenu {
    type Target = Popover;

    fn deref(&self) -> &Popover {
        &self.0.popover
    }
}

impl WidgetObject for PopoverMenu {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.stack.show_all_children()
    }

    fn forall_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        let mut children = vec![OwnedWidget::new(self.0.stack.clone())];
        children.extend(self.0.stack.forall_children()?);
        Ok(children)
    }
}

impl PopoverMenu {
    pub fn new() -> Result<Self, PopoverMenuError> {
        let popover = Popover::new(None)?;
        popover
            .widget()
            .set_constructed_type("GtkPopoverMenu", "popover");
        let stack = crate::stack::Stack::new();
        stack.set_axis_homogeneous(WidgetLayoutAxis::Vertical, false)?;
        stack.set_transition_type(crate::stack::StackTransitionType::SlideLeftRight)?;
        stack.set_interpolate_size(true)?;
        stack.widget().show()?;
        popover.set_child(Some(&OwnedWidget::new(stack.clone())))?;
        let context = popover
            .widget()
            .get_style_context()
            .map_err(PopoverMenuError::Style)?;
        context
            .add_class("menu")
            .map_err(PopoverMenuError::StyleContext)?;
        let menu = Self(Rc::new(PopoverMenuInner {
            popover,
            stack,
            suppress_notify: Cell::new(0),
            stack_handler: Cell::new(None),
            base_handler: Cell::new(None),
            changed: Signal::new(),
            error: RefCell::new(None),
        }));
        let weak = Rc::downgrade(&menu.0);
        menu.widget().set_owned_body_capture(move || {
            weak.upgrade()
                .map(|inner| OwnedWidget::new(PopoverMenu(inner)))
        })?;
        let weak = Rc::downgrade(&menu.0);
        let handler = menu.0.stack.connect_property_notified(move |change| {
            if change.property != crate::stack::StackProperty::VisibleChildName {
                return;
            }
            let Some(menu) = weak.upgrade().map(PopoverMenu) else {
                return;
            };
            if menu.0.suppress_notify.get() == 0 {
                if let Err(error) = menu.notify_visible_submenu() {
                    menu.store_error(error);
                }
            }
        });
        menu.0.stack_handler.set(Some(handler));
        // gtk_popover_menu_map/unmap: both return to the main page.
        let weak = Rc::downgrade(&menu.0);
        let handler = menu.0.popover.0.map_changed.connect(move |_| {
            if let Some(menu) = weak.upgrade().map(PopoverMenu) {
                if let Err(error) = menu.open_submenu(POPOVER_MAIN_PAGE) {
                    menu.store_error(error);
                }
            }
        });
        menu.0.base_handler.set(Some(handler));
        Ok(menu)
    }

    fn menu_live(&self) -> Result<(), PopoverMenuError> {
        self.widget().ensure_live()?;
        let child = self.0.popover.child();
        let stack = self.0.stack.widget();
        if !child.is_some_and(|child| child.widget_state().shares_state_with(&stack)) {
            return Err(PopoverMenuError::DetachedStack);
        }
        Ok(())
    }

    fn store_error(&self, error: PopoverMenuError) {
        self.0.error.replace(Some(error));
    }

    /// Error from a submenu switch or notification run by a signal handler.
    pub fn take_menu_error(&self) -> Option<PopoverMenuError> {
        self.0.error.borrow_mut().take()
    }

    pub fn stack(&self) -> crate::stack::Stack {
        self.0.stack.clone()
    }

    pub fn visible_submenu(&self) -> Option<String> {
        self.0.stack.visible_child_name()
    }

    pub fn property(&self) -> PopoverMenuValue {
        PopoverMenuValue::VisibleSubmenu(self.visible_submenu())
    }

    pub fn set_property(&self, value: PopoverMenuValue) -> Result<(), PopoverMenuError> {
        match value {
            PopoverMenuValue::VisibleSubmenu(name) => self.set_visible_submenu(name.as_deref()),
        }
    }

    /// Show the named page; an unknown name is ignored as in GTK.
    pub fn open_submenu(&self, name: &str) -> Result<(), PopoverMenuError> {
        self.menu_live()?;
        if name.contains('\0') {
            return Err(PopoverMenuError::InvalidName);
        }
        if self.0.stack.child_by_name(name).is_some() {
            self.0.stack.set_visible_child_name(name)?;
        }
        Ok(())
    }

    pub fn set_visible_submenu(&self, name: Option<&str>) -> Result<(), PopoverMenuError> {
        self.menu_live()?;
        let suppress = &self.0.suppress_notify;
        suppress.set(suppress.get() + 1);
        let result = name.map_or(Ok(()), |name| self.open_submenu(name));
        suppress.set(suppress.get() - 1);
        if suppress.get() == 0 {
            self.notify_visible_submenu()?;
        }
        result
    }

    fn notify_visible_submenu(&self) -> Result<(), PopoverMenuError> {
        self.menu_live()?;
        self.widget().notify_property("visible-submenu");
        self.0.changed.emit(&PopoverMenuChange {
            menu: self.clone(),
            visible_submenu: self.visible_submenu(),
        });
        Ok(())
    }

    /// The first page becomes "main"; later pages are named "submenu".
    pub fn add(&self, child: OwnedWidget) -> Result<crate::stack::StackChildId, PopoverMenuError> {
        self.menu_live()?;
        let name = if self.0.stack.child_by_name(POPOVER_MAIN_PAGE).is_some() {
            "submenu"
        } else {
            POPOVER_MAIN_PAGE
        };
        Ok(self.0.stack.add_named(child, name.to_owned())?)
    }

    pub fn remove_page(&self, page: crate::stack::StackChildId) -> Result<(), PopoverMenuError> {
        self.menu_live()?;
        self.0.stack.remove(page)?;
        Ok(())
    }

    pub fn set_page_submenu(
        &self,
        page: crate::stack::StackChildId,
        name: Option<&str>,
    ) -> Result<(), PopoverMenuError> {
        self.menu_live()?;
        self.0.stack.set_child_name(page, name.map(str::to_owned))?;
        Ok(())
    }

    pub fn set_page_position(
        &self,
        page: crate::stack::StackChildId,
        position: i32,
    ) -> Result<(), PopoverMenuError> {
        self.menu_live()?;
        self.0.stack.set_child_position(page, position)?;
        Ok(())
    }

    pub fn connect_visible_submenu_changed(
        &self,
        callback: impl Fn(&PopoverMenuChange) + 'static,
    ) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect_visible_submenu_changed(&self, handler: HandlerId) -> bool {
        self.0.changed.disconnect(handler)
    }
}
