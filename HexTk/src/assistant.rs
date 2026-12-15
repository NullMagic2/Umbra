//! Module: hex_toolkit.assistant
//! Purpose: Own wizard pages, flow callbacks and concrete action controls.
//! Created: 2026-10-27
//! Architecture: A real Window owns Notebook, WidgetBox, Label and Button bodies.
//! Caller-thread flow mirrors GTK3.24.52 gtkassistant.c, GTK contributors,
//! LGPL-2.0-or-later. Page preparation is reentrant; a newer selection wins. Mapping
//! drives initial-page/history policy, sidebar titles share width, focus falls back to actions.
//! Theme discovery/accessibility and image painting remain separate.

use crate::box_layout::BoxOrientation;
use crate::header_bar::{HeaderBar, HeaderBarChildId};
use crate::identity::OwnerId;
use crate::image::ImagePixels;
use crate::notebook::{Notebook, NotebookError, NotebookPageId, NotebookTabLabel};
use crate::signal::{HandlerId, Signal};
use crate::size_group::{SizeGroup, SizeGroupMode, SizeGroupRegistry, SizeGroupWidgetId};
use crate::widget::{Button, Label, WidgetChange, WidgetError, WidgetState};
use crate::widget_box::{WidgetBox, WidgetBoxChangeKind, WidgetBoxChildId, WidgetBoxError};
use crate::widget_layout::{WidgetLayoutError, WidgetMargins};
use crate::widget_object::{OwnedWidget, WidgetObject};
use crate::window::{Window, WindowError};
use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::{Rc, Weak};
use std::sync::Arc;

pub const DEFAULT_ASSISTANT_PAGE_PADDING: u32 = 12;
/// Padding is applied as an i16 widget margin.
pub const MAX_ASSISTANT_PAGE_PADDING: u32 = i16::MAX as u32;
const ASSISTANT_HIGHLIGHT_CLASS: &str = "highlight";
const ASSISTANT_SIDEBAR_CLASS: &str = "sidebar";
const ASSISTANT_ACTION_SPACING: i32 = 6;
const ASSISTANT_BASE_ACTIONS: i32 = 2;
const ASSISTANT_UNSET_SIZE_REQUEST: i32 = -1;

#[derive(Debug)]
pub enum AssistantError {
    Widget(WidgetError),
    Window(WindowError),
    Notebook(NotebookError),
    Ownership(WidgetBoxError),
    Layout(WidgetLayoutError),
    InvalidPage,
    InvalidText,
    /// Page padding exceeds MAX_ASSISTANT_PAGE_PADDING.
    Capacity,
    /// No next or previous page exists for the requested flow step.
    FlowBroken,
    Chrome(String),
}

impl fmt::Display for AssistantError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "assistant: {self:?}")
    }
}

impl std::error::Error for AssistantError {}

macro_rules! assistant_from {
    ($type:ty, $variant:ident) => {
        impl From<$type> for AssistantError {
            fn from(error: $type) -> Self {
                Self::$variant(error)
            }
        }
    };
}

assistant_from!(WidgetError, Widget);
assistant_from!(WindowError, Window);
assistant_from!(NotebookError, Notebook);
assistant_from!(WidgetBoxError, Ownership);
assistant_from!(WidgetLayoutError, Layout);

fn chrome(error: impl fmt::Display) -> AssistantError {
    AssistantError::Chrome(error.to_string())
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct AssistantPageId {
    owner: OwnerId,
    sequence: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AssistantPageType {
    Intro,
    Content,
    Confirm,
    Summary,
    Progress,
    Custom,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AssistantAction {
    Back,
    Forward,
    Apply,
    Close,
    Cancel,
    Last,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AssistantEventKind {
    Apply,
    Cancel,
    Close,
    Prepare,
}

#[derive(Clone)]
pub struct AssistantEvent {
    pub kind: AssistantEventKind,
    pub page: Option<OwnedWidget>,
    pub id: Option<AssistantPageId>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AssistantPageProperty {
    Type,
    Title,
    Complete,
    HasPadding,
    HeaderImage,
    SideImage,
}

#[derive(Clone)]
pub struct AssistantPageNotification {
    pub page: OwnedWidget,
    pub id: AssistantPageId,
    pub property: AssistantPageProperty,
}

/// Padding is an outer margin up to MAX_ASSISTANT_PAGE_PADDING (default twelve). A None header
/// is GTK's construct default of -1, reading gtk-dialogs-use-header from the settings.
#[derive(Clone, Copy, Debug)]
pub struct AssistantOptions {
    pub use_header_bar: Option<bool>,
    pub page_padding: u32,
}

impl Default for AssistantOptions {
    fn default() -> Self {
        Self {
            use_header_bar: None,
            page_padding: DEFAULT_ASSISTANT_PAGE_PADDING,
        }
    }
}

/// One page with its child properties, sidebar title labels and attachment identities.
#[derive(Clone)]
struct Page {
    id: AssistantPageId,
    page: OwnedWidget,
    page_type: AssistantPageType,
    title: Option<String>,
    complete: bool,
    complete_set: bool,
    has_padding: bool,
    header_image: Option<Arc<ImagePixels>>,
    side_image: Option<Arc<ImagePixels>>,
    wrapper: WidgetBox,
    page_slot: WidgetBoxChildId,
    wrapper_handler: HandlerId,
    source_handler: HandlerId,
    notebook_id: Option<NotebookPageId>,
    title_label: Label,
    current_title_label: Label,
    title_members: [SizeGroupWidgetId; 2],
    sidebar_ids: [WidgetBoxChildId; 2],
}

impl Page {
    fn disconnect(&self) {
        self.page
            .widget_state()
            .disconnect_changed(self.source_handler);
        self.wrapper.disconnect_changed(self.wrapper_handler);
    }
}

#[derive(Clone)]
enum ActionAdmission {
    Box(WidgetBoxChildId),
    Header(HeaderBarChildId),
}

#[derive(Clone)]
struct ActionWidget {
    object: OwnedWidget,
    admission: ActionAdmission,
    button_member: Option<SizeGroupWidgetId>,
}

pub type AssistantForwardFunction = Rc<dyn Fn(&Assistant, i32) -> i32>;

#[derive(Default)]
struct AssistantState {
    sequence: u64,
    pages: Vec<Page>,
    current: Option<AssistantPageId>,
    visited: Vec<AssistantPageId>,
    committed: bool,
    actions: Vec<ActionWidget>,
}

impl AssistantState {
    fn index(&self, id: AssistantPageId) -> Result<usize, AssistantError> {
        self.pages
            .iter()
            .position(|page| page.id == id)
            .ok_or(AssistantError::InvalidPage)
    }

    fn page(&self, id: AssistantPageId) -> Result<&Page, AssistantError> {
        Ok(&self.pages[self.index(id)?])
    }

    fn current_page(&self) -> Option<&Page> {
        self.pages.iter().find(|page| Some(page.id) == self.current)
    }
}

/// Overridable apply, cancel, close and prepare class handlers.
pub trait AssistantClass {
    fn apply(&self, _assistant: &Assistant) -> Result<(), AssistantError> {
        Ok(())
    }

    fn cancel(&self, _assistant: &Assistant) -> Result<(), AssistantError> {
        Ok(())
    }

    fn close(&self, _assistant: &Assistant) -> Result<(), AssistantError> {
        Ok(())
    }

    fn prepare(&self, _assistant: &Assistant, _page: &OwnedWidget) -> Result<(), AssistantError> {
        Ok(())
    }
}

struct DefaultAssistantClass;

impl AssistantClass for DefaultAssistantClass {}

struct AssistantInner {
    owner: OwnerId,
    window: Window,
    content: Notebook,
    sidebar: WidgetBox,
    title_group: SizeGroup,
    button_group: SizeGroup,
    action_area: WidgetBox,
    header: Option<HeaderBar>,
    buttons: Vec<(AssistantAction, Button)>,
    options: AssistantOptions,
    use_header_bar: bool,
    state: RefCell<AssistantState>,
    class: Rc<dyn AssistantClass>,
    forward: RefCell<Option<AssistantForwardFunction>>,
    event: Signal<AssistantEvent>,
    page_notify: Signal<AssistantPageNotification>,
    buttons_busy: Cell<bool>,
    titles_busy: Cell<bool>,
    actions_busy: Cell<bool>,
    source_error: RefCell<Option<AssistantError>>,
    base_handler: Cell<Option<HandlerId>>,
}

impl Drop for AssistantInner {
    fn drop(&mut self) {
        if let Some(handler) = self.base_handler.take() {
            self.window.widget().disconnect_changed(handler);
        }
        self.window.set_subclass_map_step(None);
        for page in &self.state.get_mut().pages {
            page.disconnect();
        }
    }
}

#[derive(Clone)]
pub struct Assistant(Rc<AssistantInner>);

#[derive(Clone)]
pub struct WeakAssistant(Weak<AssistantInner>);

impl WeakAssistant {
    pub fn upgrade(&self) -> Option<Assistant> {
        self.0.upgrade().map(Assistant)
    }
}

impl WidgetObject for Assistant {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.window.show_all_children()
    }

    fn forall_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.window.forall_children()
    }
}

/// Clears a reentrancy flag when a synchronization pass ends, including on error.
struct BusyGuard<'a>(&'a Cell<bool>);

impl<'a> BusyGuard<'a> {
    /// Enter the pass, or return None when it is already running.
    fn enter(flag: &'a Cell<bool>) -> Option<Self> {
        (!flag.replace(true)).then_some(Self(flag))
    }
}

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

impl Assistant {
    pub fn new() -> Result<Self, AssistantError> {
        Self::with_class(AssistantOptions::default(), Rc::new(DefaultAssistantClass))
    }

    pub fn with_class(
        options: AssistantOptions,
        class: Rc<dyn AssistantClass>,
    ) -> Result<Self, AssistantError> {
        Self::with_environment(options, class, None, None)
    }

    /// Builds the window in the environment with explicit or default-screen settings, resolves
    /// the header, then packs sidebar, notebook and template buttons and observes the window.
    pub fn with_environment(
        options: AssistantOptions,
        class: Rc<dyn AssistantClass>,
        environment: Option<&crate::window_group::WindowEnvironment>,
        settings: Option<&crate::settings::Settings>,
    ) -> Result<Self, AssistantError> {
        if options.page_padding > MAX_ASSISTANT_PAGE_PADDING {
            return Err(AssistantError::Capacity);
        }
        let window = match environment {
            Some(environment) => Window::with_environment(environment)?,
            None => Window::new(),
        };
        let settings = match settings {
            Some(settings) => Some(settings.clone()),
            None => match window.get_screen() {
                Some(screen) => Some(screen.get_settings().map_err(chrome)?),
                None => None,
            },
        };
        if let Some(settings) = &settings {
            window.widget().set_settings(Some(settings.clone()))?;
        }
        let use_header_bar = match (options.use_header_bar, &settings) {
            (Some(explicit), _) => explicit,
            (None, Some(settings)) => matches!(
                settings.get("gtk-dialogs-use-header").map_err(chrome)?,
                crate::settings::SettingValue::Boolean(true)
            ),
            (None, None) => false,
        };
        window
            .widget()
            .set_constructed_type("GtkAssistant", "assistant");
        let root = WidgetBox::new(BoxOrientation::Vertical, 0);
        let middle = WidgetBox::new(BoxOrientation::Horizontal, 0);
        let content = Notebook::new();
        content.set_show_tabs(false)?;
        content.set_show_border(false)?;
        let sidebar = WidgetBox::new(BoxOrientation::Vertical, 0);
        sidebar
            .widget()
            .get_style_context()
            .map_err(chrome)?
            .add_class(ASSISTANT_SIDEBAR_CLASS)
            .map_err(chrome)?;
        let groups = SizeGroupRegistry::new();
        let title_group = groups
            .create_group(SizeGroupMode::Horizontal)
            .map_err(chrome)?;
        let button_group = groups
            .create_group(SizeGroupMode::Horizontal)
            .map_err(chrome)?;
        let action_area =
            WidgetBox::new(BoxOrientation::Horizontal, ASSISTANT_ACTION_SPACING as i16);
        Self::set_box_margin(&action_area, ASSISTANT_ACTION_SPACING as u32)?;
        action_area.widget().set_alignment(
            crate::widget_layout::WidgetLayoutAxis::Horizontal,
            crate::widget_layout::WidgetAlignment::End,
        )?;
        middle.pack_start(OwnedWidget::new(sidebar.clone()), false, true, 0)?;
        middle.pack_start(OwnedWidget::new(content.clone()), true, true, 0)?;
        root.pack_start(OwnedWidget::new(middle.clone()), true, true, 0)?;
        root.pack_end(OwnedWidget::new(action_area.clone()), false, true, 0)?;
        window.set_child(Some(&OwnedWidget::new(root.clone())))?;
        let header = if use_header_bar {
            let header = HeaderBar::new().map_err(chrome)?;
            header.set_show_close_button(false);
            window.set_titlebar(Some(&OwnedWidget::new(header.clone())))?;
            Some(header)
        } else {
            None
        };
        let mut buttons = Vec::new();
        let translations = crate::localization::TranslationContext::new();
        // End packing reverses the insertion list into Back/Next/Apply/Close/Cancel; labels
        // and mnemonics are the gtkassistant.ui template's, translated in the gtk30 domain.
        for (action, label) in [
            (AssistantAction::Cancel, "_Cancel"),
            (AssistantAction::Close, "_Close"),
            (AssistantAction::Apply, "_Apply"),
            (AssistantAction::Last, "_Finish"),
            (AssistantAction::Forward, "_Next"),
            (AssistantAction::Back, "_Back"),
        ] {
            let label = translations
                .translate(
                    Some(crate::localization::GTK_COMPAT_TRANSLATION_DOMAIN),
                    label,
                )
                .unwrap_or_else(|_| label.to_owned());
            let button = Button::new_with_mnemonic(&label);
            button.widget().set_can_default(true)?;
            button.widget().set_no_show_all(true)?;
            // gtkassistant.ui: Back, Next and Cancel start visible; update_buttons_state sets
            // the real set once a page is current.
            let initially_visible = matches!(
                action,
                AssistantAction::Back | AssistantAction::Forward | AssistantAction::Cancel
            );
            button.widget().set_visible(initially_visible)?;
            button_group.add_widget(&button.widget()).map_err(chrome)?;
            let object = OwnedWidget::new(button.clone());
            match &header {
                Some(header) => {
                    header.pack_end(&object).map_err(chrome)?;
                }
                None => {
                    action_area.pack_end(object, false, true, 0)?;
                }
            }
            buttons.push((action, button));
        }
        for widget in [
            root.widget(),
            middle.widget(),
            content.widget(),
            sidebar.widget(),
        ] {
            widget.set_visible(true)?;
        }
        action_area.widget().set_visible(true)?;
        if let Some(header) = &header {
            header.widget().set_visible(true)?;
        }
        let assistant = Self(Rc::new(AssistantInner {
            owner: OwnerId::new(),
            window,
            content,
            sidebar,
            title_group,
            button_group,
            action_area,
            header,
            buttons,
            options,
            use_header_bar,
            state: RefCell::default(),
            class,
            forward: RefCell::new(None),
            event: Signal::new(),
            page_notify: Signal::new(),
            buttons_busy: Cell::new(false),
            titles_busy: Cell::new(false),
            actions_busy: Cell::new(false),
            source_error: RefCell::new(None),
            base_handler: Cell::new(None),
        }));
        for (action, button) in &assistant.0.buttons {
            let action = *action;
            let weak = assistant.downgrade();
            button.connect_clicked(move |_| {
                if let Some(assistant) = weak.upgrade() {
                    let result = assistant.activate_action(action);
                    assistant.retain_result(result);
                }
            })?;
        }
        let weak = assistant.downgrade();
        let handler = assistant.widget().connect_changed(move |change| {
            let Some(assistant) = weak.upgrade() else {
                return;
            };
            if matches!(change, WidgetChange::Destroyed) {
                assistant.retire_pages();
                // GObject dispose destroys the user handlers: a destroying emission stops.
                assistant.0.event.disconnect_all();
            } else {
                let result = assistant.update_buttons_state();
                assistant.retain_result(result);
            }
        })?;
        assistant.0.base_handler.set(Some(handler));
        // gtk_assistant_map/unmap run their own step before chaining to the GtkWindow class.
        let weak = assistant.downgrade();
        assistant
            .0
            .window
            .set_subclass_map_step(Some(Rc::new(move |_, mapped| {
                if let Some(assistant) = weak.upgrade() {
                    let result = assistant.mapping_changed(mapped);
                    assistant.retain_result(result);
                }
            })));
        Ok(assistant)
    }

    fn set_box_margin(wrapper: &WidgetBox, padding: u32) -> Result<(), AssistantError> {
        let padding = i16::try_from(padding).map_err(|_| AssistantError::Capacity)?;
        let margins = WidgetMargins {
            left: padding,
            right: padding,
            top: padding,
            bottom: padding,
        };
        wrapper.widget().set_margins(margins)?;
        Ok(())
    }

    pub fn window(&self) -> Window {
        self.0.window.clone()
    }

    pub fn widget(&self) -> WidgetState {
        self.0.window.widget()
    }

    pub fn downgrade(&self) -> WeakAssistant {
        WeakAssistant(Rc::downgrade(&self.0))
    }

    pub fn use_header_bar(&self) -> bool {
        self.0.use_header_bar
    }

    pub fn content(&self) -> Notebook {
        self.0.content.clone()
    }

    /// Runs before the window class: unmap clears page and history; map selects the first visible
    /// page when none is current, then refreshes buttons, action width and titles.
    fn mapping_changed(&self, mapped: bool) -> Result<(), AssistantError> {
        if !mapped {
            let mut state = self.0.state.borrow_mut();
            state.current = None;
            state.visited.clear();
            return Ok(());
        }
        let first = {
            let state = self.0.state.borrow();
            let visible = state
                .pages
                .iter()
                .find(|page| page.page.widget_state().is_visible());
            visible
                .filter(|_| state.current.is_none())
                .map(|page| page.id)
        };
        if let Some(first) = first {
            self.select(first, false)?;
        }
        self.update_buttons_state()?;
        self.update_actions_size()?;
        self.update_title_state()
    }

    /// Show one sidebar title per run of equal titles, highlighting the current page's label,
    /// and hide the sidebar when no title is visible.
    fn update_title_state(&self) -> Result<(), AssistantError> {
        let Some(_guard) = BusyGuard::enter(&self.0.titles_busy) else {
            return Ok(());
        };
        let (pages, current) = {
            let state = self.0.state.borrow();
            (state.pages.clone(), state.current)
        };
        let mut any_visible = false;
        for (index, page) in pages.iter().enumerate() {
            let title = page.title.as_deref().unwrap_or("");
            let selected = Some(page.id) == current;
            let mut visible = !title.is_empty() && page.page.widget_state().is_visible();
            if !selected && !title.is_empty() {
                if index > 0 && pages[index - 1].title.as_deref() == Some(title) {
                    visible = false;
                }
                let mut run = pages[index + 1..]
                    .iter()
                    .take_while(|next| next.title.as_deref() == Some(title));
                if run.any(|next| Some(next.id) == current) {
                    visible = false;
                }
            }
            any_visible |= visible;
            for (label, show) in [
                (&page.title_label, visible && !selected),
                (&page.current_title_label, visible && selected),
            ] {
                if label.label() != title {
                    label.set_text(title)?;
                }
                label.widget().set_visible(show)?;
            }
        }
        self.0.sidebar.widget().set_visible(any_visible)?;
        Ok(())
    }

    fn retain_result(&self, result: Result<(), AssistantError>) {
        if let Err(error) = result {
            let retired = self.0.source_error.replace(Some(error));
            drop(retired);
        }
    }

    pub fn take_source_error(&self) -> Option<AssistantError> {
        self.0.source_error.take()
    }

    fn retire_pages(&self) {
        let pages = {
            let mut state = self.0.state.borrow_mut();
            state.current = None;
            state.visited.clear();
            std::mem::take(&mut state.pages)
        };
        for page in &pages {
            page.disconnect();
        }
    }

    pub fn n_pages(&self) -> usize {
        self.0.state.borrow().pages.len()
    }

    pub fn current_page(&self) -> i32 {
        let state = self.0.state.borrow();
        let index = state
            .pages
            .iter()
            .position(|page| Some(page.id) == state.current);
        index.map_or(-1, |index| index as i32)
    }

    pub fn nth_page(&self, index: i32) -> Option<OwnedWidget> {
        let state = self.0.state.borrow();
        let index = if index == -1 {
            state.pages.len().checked_sub(1)?
        } else {
            usize::try_from(index).ok()?
        };
        state.pages.get(index).map(|page| page.page.clone())
    }

    fn page_field<T>(
        &self,
        id: AssistantPageId,
        field: impl FnOnce(&Page) -> T,
    ) -> Result<T, AssistantError> {
        Ok(field(self.0.state.borrow().page(id)?))
    }

    pub fn append_page(&self, page: &OwnedWidget) -> Result<AssistantPageId, AssistantError> {
        self.insert_page(page, -1)
    }

    pub fn prepend_page(&self, page: &OwnedWidget) -> Result<AssistantPageId, AssistantError> {
        self.insert_page(page, 0)
    }

    /// Insert a page (negative or past-the-end positions append) with two sidebar titles and a
    /// padded wrapper; page metadata is registered before the notebook insertion, as in GTK.
    pub fn insert_page(
        &self,
        page: &OwnedWidget,
        position: i32,
    ) -> Result<AssistantPageId, AssistantError> {
        let widget = page.widget_state();
        widget.ensure_live()?;
        if widget.is_toplevel() || widget.has_container_parent() {
            return Err(AssistantError::InvalidPage);
        }
        let (id, index) = {
            let mut state = self.0.state.borrow_mut();
            state.sequence += 1;
            let index = usize::try_from(position)
                .ok()
                .filter(|index| *index <= state.pages.len());
            let id = AssistantPageId {
                owner: self.0.owner,
                sequence: state.sequence,
            };
            (id, index.unwrap_or(state.pages.len()))
        };
        let title_label = Label::new("");
        let current_title_label = Label::new("");
        for title in [&title_label, &current_title_label] {
            title.widget().set_no_show_all(true)?;
            title.set_xalign(0.0).map_err(chrome)?;
        }
        title_label.widget().set_visible(true)?;
        let style = current_title_label
            .widget()
            .get_style_context()
            .map_err(chrome)?;
        style.add_class(ASSISTANT_HIGHLIGHT_CLASS).map_err(chrome)?;
        let title_members = [
            self.0
                .title_group
                .add_widget(&title_label.widget())
                .map_err(chrome)?,
            self.0
                .title_group
                .add_widget(&current_title_label.widget())
                .map_err(chrome)?,
        ];
        let mut sidebar_ids = Vec::new();
        for (offset, label) in [&title_label, &current_title_label].into_iter().enumerate() {
            let child =
                self.0
                    .sidebar
                    .pack_start(OwnedWidget::new(label.clone()), false, false, 0)?;
            self.0
                .sidebar
                .reorder_child(child, (index * 2 + offset) as i32)?;
            sidebar_ids.push(child);
        }
        let wrapper = WidgetBox::new(BoxOrientation::Horizontal, 0);
        wrapper.widget().set_visible(true)?;
        let page_slot = wrapper.pack_start(page.clone(), true, true, 0)?;
        Self::set_box_margin(&wrapper, self.0.options.page_padding)?;
        let weak = self.downgrade();
        let source_handler = widget.connect_changed(move |change| {
            let Some(assistant) = weak
                .upgrade()
                .filter(|assistant| assistant.page_is_observed(id))
            else {
                return;
            };
            let result = match change {
                WidgetChange::Destroyed => assistant.remove_page(id).map(drop),
                WidgetChange::Visible(_) => assistant.observe_page(id),
                _ => Ok(()),
            };
            assistant.retain_result(result);
        })?;
        let weak = self.downgrade();
        let wrapper_handler = wrapper.connect_changed(move |change| {
            if change.kind != WidgetBoxChangeKind::Removed(page_slot) {
                return;
            }
            if let Some(assistant) = weak
                .upgrade()
                .filter(|assistant| assistant.page_is_observed(id))
            {
                let result = assistant.remove_page(id).map(drop);
                assistant.retain_result(result);
            }
        });
        let record = Page {
            id,
            page: page.clone(),
            page_type: AssistantPageType::Content,
            title: None,
            complete: false,
            complete_set: false,
            has_padding: true,
            header_image: None,
            side_image: None,
            wrapper: wrapper.clone(),
            page_slot,
            wrapper_handler,
            source_handler,
            notebook_id: None,
            title_label,
            current_title_label,
            title_members,
            sidebar_ids: [sidebar_ids[0], sidebar_ids[1]],
        };
        self.0.state.borrow_mut().pages.insert(index, record);
        let notebook_id = self.0.content.insert_page(
            &OwnedWidget::new(wrapper),
            NotebookTabLabel::Automatic,
            index as i32,
        )?;
        if let Some(page) = self
            .0
            .state
            .borrow_mut()
            .pages
            .iter_mut()
            .find(|page| page.id == id)
        {
            page.notebook_id = Some(notebook_id);
        }
        if self.widget().get_mapped() {
            self.update_buttons_state()?;
            self.update_actions_size()?;
        }
        Ok(id)
    }

    fn page_is_observed(&self, id: AssistantPageId) -> bool {
        !self.widget().is_destroyed() && self.0.state.borrow().index(id).is_ok()
    }

    /// Remove a page and its sidebar titles; when it is current, advance or select the first
    /// remaining visible page. FlowBroken reports a forward function that reselects the page.
    pub fn remove_page(&self, id: AssistantPageId) -> Result<OwnedWidget, AssistantError> {
        let page = self.0.state.borrow().page(id)?.clone();
        page.disconnect();
        if page
            .wrapper
            .snapshot()
            .children
            .iter()
            .any(|child| child.id == page.page_slot)
        {
            page.wrapper.remove(page.page_slot)?;
        }
        let mut self_loop = false;
        if self.0.state.borrow().current == Some(id) {
            let advanced = match self.next_page() {
                Ok(()) => {
                    self_loop = self.0.state.borrow().current == Some(id);
                    !self_loop
                }
                Err(AssistantError::FlowBroken) => false,
                Err(error) => return Err(error),
            };
            if !advanced {
                let mut state = self.0.state.borrow_mut();
                let index = state
                    .pages
                    .iter()
                    .position(|page| page.page.widget_state().is_visible());
                let replacement = index.and_then(|index| {
                    let skip = usize::from(state.pages[index].id == id);
                    state.pages.get(index + skip).map(|page| page.id)
                });
                state.current = replacement;
            }
        }
        let members = self.0.title_group.members().map_err(chrome)?;
        for member in page
            .title_members
            .into_iter()
            .filter(|member| members.contains(member))
        {
            self.0.title_group.remove_widget(member).map_err(chrome)?;
        }
        for title in page.sidebar_ids {
            if self
                .0
                .sidebar
                .snapshot()
                .children
                .iter()
                .any(|child| child.id == title)
            {
                self.0.sidebar.remove(title)?;
            }
        }
        {
            let mut state = self.0.state.borrow_mut();
            let index = state.index(id)?;
            state.visited.retain(|entry| *entry != id);
            if state.current == Some(id) {
                state.current = None;
            }
            state.pages.remove(index);
        }
        // The original wrapper alone is removed; a callback's new page parent is untouched.
        if let Some(notebook_id) = page.notebook_id {
            if self
                .0
                .content
                .snapshot()
                .pages
                .iter()
                .any(|admitted| admitted.id == notebook_id)
            {
                self.0.content.remove_page(notebook_id)?;
            }
        }
        if self.widget().get_mapped() {
            self.update_buttons_state()?;
            self.update_actions_size()?;
        }
        if self_loop {
            Err(AssistantError::FlowBroken)
        } else {
            Ok(page.page)
        }
    }

    fn observe_page(&self, id: AssistantPageId) -> Result<(), AssistantError> {
        self.0.state.borrow().index(id)?;
        if self.widget().get_mapped() {
            self.update_buttons_state()?;
            self.update_title_state()?;
        }
        Ok(())
    }

    /// Emit the event to observers, then run the class handler.
    fn emit(&self, kind: AssistantEventKind, page: Option<&Page>) -> Result<(), AssistantError> {
        let event = AssistantEvent {
            kind,
            page: page.map(|page| page.page.clone()),
            id: page.map(|page| page.id),
        };
        self.0.event.emit(&event);
        let class = &self.0.class;
        match kind {
            AssistantEventKind::Apply => class.apply(self),
            AssistantEventKind::Cancel => class.cancel(self),
            AssistantEventKind::Close => class.close(self),
            AssistantEventKind::Prepare => event
                .page
                .as_ref()
                .map_or(Ok(()), |page| class.prepare(self, page)),
        }
    }

    fn is_current(&self, id: AssistantPageId) -> bool {
        self.0.state.borrow().current == Some(id)
    }

    /// Make a page current (optionally remembering history) and emit prepare; unless a callback
    /// selected another page, show it and focus it or the first usable action button.
    fn select(&self, id: AssistantPageId, remember: bool) -> Result<(), AssistantError> {
        let page = {
            let mut state = self.0.state.borrow_mut();
            let page = state.page(id)?.clone();
            if remember {
                if let Some(old) = state.current {
                    state.visited.push(old);
                }
            }
            state.current = Some(id);
            page
        };
        self.emit(AssistantEventKind::Prepare, Some(&page))?;
        if !self.is_current(id) {
            return Ok(());
        }
        let (title, notebook_id, index) = {
            let state = self.0.state.borrow();
            let index = state.index(id)?;
            let page = &state.pages[index];
            (page.title.clone(), page.notebook_id, index)
        };
        self.update_title_state()?;
        self.window().set_title(title.as_deref())?;
        match notebook_id {
            Some(notebook_id) => self.0.content.set_current(notebook_id)?,
            None => self.0.content.set_current_page(index as i32)?,
        };
        if !self.is_current(id) {
            return Ok(());
        }
        if self.widget().get_mapped() {
            self.update_buttons_state()?;
        }
        let focused = page
            .page
            .widget_state()
            .child_focus(crate::widget::WidgetFocusDirection::TabForward)?;
        if focused || !self.is_current(id) {
            return Ok(());
        }
        for action in [
            AssistantAction::Apply,
            AssistantAction::Close,
            AssistantAction::Forward,
            AssistantAction::Back,
            AssistantAction::Cancel,
            AssistantAction::Last,
        ] {
            let button = self.button(action);
            if button.widget().is_visible() && button.widget().is_sensitive() {
                button.widget().grab_focus()?;
                break;
            }
        }
        Ok(())
    }

    pub fn set_current_page(&self, index: i32) -> Result<(), AssistantError> {
        let id = {
            let state = self.0.state.borrow();
            let index = if index < 0 {
                state.pages.len().checked_sub(1)
            } else {
                Some(index as usize)
            };
            let page = index.and_then(|index| state.pages.get(index));
            page.map(|page| page.id)
                .ok_or(AssistantError::InvalidPage)?
        };
        if self.is_current(id) {
            return Ok(());
        }
        self.select(id, self.widget().get_mapped())
    }

    /// Next page index from the forward function, or the next visible page; -1 means none.
    fn next_index(&self, current: i32) -> Result<i32, AssistantError> {
        let callback = self.0.forward.borrow().clone();
        if let Some(callback) = callback {
            return Ok(callback(self, current));
        }
        let state = self.0.state.borrow();
        let first = usize::try_from(current.saturating_add(1)).unwrap_or(0);
        let next = state
            .pages
            .iter()
            .enumerate()
            .skip(first)
            .find(|(_, page)| page.page.widget_state().is_visible());
        Ok(next.map_or(-1, |(index, _)| index as i32))
    }

    pub fn set_forward_page_func(
        &self,
        callback: Option<AssistantForwardFunction>,
    ) -> Result<(), AssistantError> {
        let retired = self.0.forward.replace(callback);
        drop(retired);
        self.update_buttons_state()
    }

    pub fn next_page(&self) -> Result<(), AssistantError> {
        let next = self.next_index(self.current_page())?;
        let id = {
            let state = self.0.state.borrow();
            let page = usize::try_from(next)
                .ok()
                .and_then(|index| state.pages.get(index));
            page.map(|page| page.id).ok_or(AssistantError::FlowBroken)?
        };
        self.select(id, true)
    }

    /// Return to the most recent visited page that still exists, is visible and is not a
    /// progress page.
    pub fn previous_page(&self) -> Result<(), AssistantError> {
        let id = {
            let mut state = self.0.state.borrow_mut();
            loop {
                let id = state.visited.pop().ok_or(AssistantError::FlowBroken)?;
                let usable = state.pages.iter().any(|page| {
                    page.id == id
                        && page.page_type != AssistantPageType::Progress
                        && page.page.widget_state().is_visible()
                });
                if usable {
                    break id;
                }
            }
        };
        self.select(id, false)
    }

    pub fn commit(&self) -> Result<(), AssistantError> {
        {
            let mut state = self.0.state.borrow_mut();
            state.visited.clear();
            state.committed = true;
        }
        self.update_buttons_state()
    }

    pub fn page_complete(&self, id: AssistantPageId) -> Result<bool, AssistantError> {
        self.page_field(id, |page| page.complete)
    }

    pub fn page_type(&self, id: AssistantPageId) -> Result<AssistantPageType, AssistantError> {
        self.page_field(id, |page| page.page_type)
    }

    pub fn page_title(&self, id: AssistantPageId) -> Result<Option<String>, AssistantError> {
        self.page_field(id, |page| page.title.clone())
    }

    pub fn page_has_padding(&self, id: AssistantPageId) -> Result<bool, AssistantError> {
        self.page_field(id, |page| page.has_padding)
    }

    pub fn page_header_image(
        &self,
        id: AssistantPageId,
    ) -> Result<Option<Arc<ImagePixels>>, AssistantError> {
        self.page_field(id, |page| page.header_image.clone())
    }

    pub fn page_side_image(
        &self,
        id: AssistantPageId,
    ) -> Result<Option<Arc<ImagePixels>>, AssistantError> {
        self.page_field(id, |page| page.side_image.clone())
    }

    fn notify_page(&self, id: AssistantPageId, page: OwnedWidget, property: AssistantPageProperty) {
        self.0
            .page_notify
            .emit(&AssistantPageNotification { page, id, property });
    }

    /// Apply change to the page; when it reports a change, refresh buttons and titles and
    /// notify property.
    fn change_page(
        &self,
        id: AssistantPageId,
        property: AssistantPageProperty,
        change: impl FnOnce(&mut Page) -> bool,
    ) -> Result<(), AssistantError> {
        let page = {
            let mut state = self.0.state.borrow_mut();
            let index = state.index(id)?;
            if !change(&mut state.pages[index]) {
                return Ok(());
            }
            state.pages[index].page.clone()
        };
        self.update_buttons_state()?;
        self.update_title_state()?;
        self.notify_page(id, page, property);
        Ok(())
    }

    pub fn set_page_complete(
        &self,
        id: AssistantPageId,
        complete: bool,
    ) -> Result<(), AssistantError> {
        self.change_page(id, AssistantPageProperty::Complete, |page| {
            if page.complete == complete {
                return false;
            }
            page.complete = complete;
            page.complete_set = true;
            true
        })
    }

    /// Change the page type; a Summary page whose completeness was never set becomes complete.
    pub fn set_page_type(
        &self,
        id: AssistantPageId,
        page_type: AssistantPageType,
    ) -> Result<(), AssistantError> {
        let before = self.page_complete(id)?;
        self.change_page(id, AssistantPageProperty::Type, |page| {
            if page.page_type == page_type {
                return false;
            }
            page.page_type = page_type;
            if page_type == AssistantPageType::Summary && !page.complete_set {
                page.complete = true;
            }
            true
        })?;
        let (complete, page) = self.page_field(id, |page| (page.complete, page.page.clone()))?;
        if before != complete {
            self.notify_page(id, page, AssistantPageProperty::Complete);
        }
        Ok(())
    }

    pub fn set_page_title(
        &self,
        id: AssistantPageId,
        title: Option<&str>,
    ) -> Result<(), AssistantError> {
        if title.is_some_and(|title| title.contains('\0')) {
            return Err(AssistantError::InvalidText);
        }
        let title = title.map(str::to_owned);
        self.change_page(id, AssistantPageProperty::Title, |page| {
            page.title != title && {
                page.title = title;
                true
            }
        })
    }

    pub fn set_page_has_padding(
        &self,
        id: AssistantPageId,
        has_padding: bool,
    ) -> Result<(), AssistantError> {
        let (wrapper, page) = {
            let mut state = self.0.state.borrow_mut();
            let index = state.index(id)?;
            let page = &mut state.pages[index];
            if std::mem::replace(&mut page.has_padding, has_padding) == has_padding {
                return Ok(());
            }
            (page.wrapper.clone(), page.page.clone())
        };
        let padding = if has_padding {
            self.0.options.page_padding
        } else {
            0
        };
        Self::set_box_margin(&wrapper, padding)?;
        self.notify_page(id, page, AssistantPageProperty::HasPadding);
        Ok(())
    }

    pub fn set_page_header_image(
        &self,
        id: AssistantPageId,
        image: Option<Arc<ImagePixels>>,
    ) -> Result<(), AssistantError> {
        self.set_page_image(id, image, true)
    }

    pub fn set_page_side_image(
        &self,
        id: AssistantPageId,
        image: Option<Arc<ImagePixels>>,
    ) -> Result<(), AssistantError> {
        self.set_page_image(id, image, false)
    }

    fn set_page_image(
        &self,
        id: AssistantPageId,
        image: Option<Arc<ImagePixels>>,
        header: bool,
    ) -> Result<(), AssistantError> {
        let (old, page) = {
            let mut state = self.0.state.borrow_mut();
            let index = state.index(id)?;
            let page = &mut state.pages[index];
            let slot = if header {
                &mut page.header_image
            } else {
                &mut page.side_image
            };
            let same = match (&*slot, &image) {
                (None, None) => true,
                (Some(old), Some(new)) => Arc::ptr_eq(old, new),
                _ => false,
            };
            if same {
                return Ok(());
            }
            (std::mem::replace(slot, image), page.page.clone())
        };
        drop(old);
        let property = if header {
            AssistantPageProperty::HeaderImage
        } else {
            AssistantPageProperty::SideImage
        };
        self.notify_page(id, page, property);
        Ok(())
    }

    fn is_button_object(&self, object: &OwnedWidget) -> bool {
        let button_class = self.button(AssistantAction::Cancel).widget().style_class();
        object.widget_state().style_class().is_a(&button_class)
    }

    fn detach_action(&self, admission: &ActionAdmission) -> Result<(), AssistantError> {
        match (admission, &self.0.header) {
            (ActionAdmission::Box(id), _) => self.0.action_area.remove(*id)?,
            (ActionAdmission::Header(id), Some(header)) => {
                header.remove(*id).map_err(chrome)?;
            }
            (ActionAdmission::Header(_), None) => {}
        }
        Ok(())
    }

    /// Pack an extra action widget into the header bar or action area; buttons join the
    /// shared button size group.
    pub fn add_action_widget(&self, object: &OwnedWidget) -> Result<(), AssistantError> {
        let widget = object.widget_state();
        widget.ensure_live()?;
        if widget.is_toplevel() || widget.has_container_parent() {
            return Err(AssistantError::InvalidPage);
        }
        let admission = if let Some(header) = &self.0.header {
            ActionAdmission::Header(header.pack_start(object).map_err(chrome)?)
        } else {
            widget.set_alignment(
                crate::widget_layout::WidgetLayoutAxis::Vertical,
                crate::widget_layout::WidgetAlignment::Baseline,
            )?;
            ActionAdmission::Box(
                self.0
                    .action_area
                    .pack_end(object.clone(), false, false, 0)?,
            )
        };
        let button_member = if self.is_button_object(object) {
            Some(self.0.button_group.add_widget(&widget).map_err(chrome)?)
        } else {
            None
        };
        let action = ActionWidget {
            object: object.clone(),
            admission,
            button_member,
        };
        self.0.state.borrow_mut().actions.push(action);
        if self.widget().get_mapped() {
            self.update_actions_size()?;
        }
        Ok(())
    }

    pub fn remove_action_widget(
        &self,
        object: &OwnedWidget,
    ) -> Result<OwnedWidget, AssistantError> {
        let action = {
            let mut state = self.0.state.borrow_mut();
            let shares = |action: &ActionWidget| {
                action
                    .object
                    .widget_state()
                    .shares_state_with(&object.widget_state())
            };
            let index = state
                .actions
                .iter()
                .position(shares)
                .ok_or(AssistantError::InvalidPage)?;
            state.actions.remove(index)
        };
        if let Some(member) = action.button_member {
            self.0.button_group.remove_widget(member).map_err(chrome)?;
        }
        self.detach_action(&action.admission)?;
        if self.widget().get_mapped() {
            self.update_actions_size()?;
        }
        Ok(action.object)
    }

    pub fn button(&self, action: AssistantAction) -> Button {
        let buttons = &self.0.buttons;
        let (_, button) = buttons
            .iter()
            .find(|(candidate, _)| *candidate == action)
            .expect("all assistant actions are constructed");
        button.clone()
    }

    fn last_target(&self) -> Result<Option<AssistantPageId>, AssistantError> {
        self.last_target_from(self.current_page())
    }

    /// Follow complete content pages from index; return the confirm or summary page reached
    /// after at least one step, which the Last button jumps to.
    fn last_target_from(&self, mut index: i32) -> Result<Option<AssistantPageId>, AssistantError> {
        let page_at = |index: i32| {
            let state = self.0.state.borrow();
            let page = usize::try_from(index)
                .ok()
                .and_then(|index| state.pages.get(index));
            page.map(|page| (page.id, page.page_type, page.complete))
        };
        for transition in 0..self.n_pages() {
            let Some((_, page_type, complete)) = page_at(index) else {
                return Ok(None);
            };
            if page_type != AssistantPageType::Content || transition > 0 && !complete {
                return Ok(None);
            }
            index = self.next_index(index)?;
            match page_at(index) {
                Some((id, AssistantPageType::Confirm | AssistantPageType::Summary, _)) => {
                    return Ok((transition > 0).then_some(id));
                }
                None => return Ok(None),
                Some(_) => {}
            }
        }
        Ok(None)
    }

    /// Size the action area for the widest button set any visible page can show.
    fn update_actions_size(&self) -> Result<(), AssistantError> {
        let Some(_guard) = BusyGuard::enter(&self.0.actions_busy) else {
            return Ok(());
        };
        let (pages, actions) = {
            let state = self.0.state.borrow();
            if state.current.is_none() {
                return Ok(());
            }
            let pages: Vec<_> = state
                .pages
                .iter()
                .map(|page| page.page.widget_state())
                .collect();
            (pages, state.actions.clone())
        };
        let mut count = 0;
        for (index, page) in pages.iter().enumerate() {
            if !page.is_visible() {
                continue;
            }
            let mut page_buttons = ASSISTANT_BASE_ACTIONS + i32::from(index > 0);
            if self.last_target_from(index as i32)?.is_some() {
                page_buttons += 1;
            }
            count = count.max(page_buttons);
        }
        count += actions
            .iter()
            .filter(|action| self.is_button_object(&action.object))
            .count() as i32;
        let button_width = self
            .button(AssistantAction::Cancel)
            .widget()
            .allocation()
            .width;
        let width = count * button_width + (count - 1) * ASSISTANT_ACTION_SPACING;
        self.0
            .action_area
            .widget()
            .set_size_request(width, ASSISTANT_UNSET_SIZE_REQUEST)?;
        Ok(())
    }

    fn set_action_visible(
        &self,
        action: AssistantAction,
        visible: bool,
    ) -> Result<(), AssistantError> {
        self.button(action).widget().set_visible(visible)?;
        Ok(())
    }

    /// Apply GTK's per-page-type sensitivity, default button and visibility of the actions.
    fn apply_button_policy(
        &self,
        page: &Page,
        committed: bool,
        has_history: bool,
    ) -> Result<(), AssistantError> {
        use AssistantAction as A;
        use AssistantPageType as P;
        let sensitive: &[A] = match page.page_type {
            P::Intro => &[A::Cancel, A::Forward],
            P::Content | P::Progress => &[A::Cancel, A::Back, A::Forward],
            P::Confirm => &[A::Cancel, A::Back, A::Apply],
            P::Summary => &[A::Close],
            P::Custom => &[],
        };
        for action in sensitive {
            let always = matches!(action, A::Cancel | A::Back) && page.page_type != P::Progress;
            self.button(*action)
                .widget()
                .set_sensitive(always || page.complete)?;
        }
        let default = match page.page_type {
            P::Confirm => Some(A::Apply),
            P::Summary => Some(A::Close),
            P::Custom => None,
            _ => Some(A::Forward),
        };
        if let Some(default) = default {
            self.window()
                .set_default_button(Some(&self.button(default)))?;
        }
        let visibility: &[(A, bool)] = match page.page_type {
            P::Intro => &[
                (A::Forward, true),
                (A::Back, false),
                (A::Apply, false),
                (A::Close, false),
            ],
            P::Content => &[
                (A::Back, true),
                (A::Forward, true),
                (A::Apply, false),
                (A::Close, false),
            ],
            P::Confirm => &[
                (A::Back, true),
                (A::Apply, true),
                (A::Forward, false),
                (A::Close, false),
                (A::Last, false),
            ],
            P::Summary => &[
                (A::Close, true),
                (A::Back, false),
                (A::Forward, false),
                (A::Apply, false),
                (A::Last, false),
            ],
            P::Progress => &[
                (A::Back, true),
                (A::Apply, false),
                (A::Close, false),
                (A::Last, false),
            ],
            P::Custom => &[
                (A::Cancel, false),
                (A::Back, false),
                (A::Forward, false),
                (A::Apply, false),
                (A::Last, false),
                (A::Close, false),
            ],
        };
        for (action, visible) in visibility {
            self.set_action_visible(*action, *visible)?;
        }
        if matches!(page.page_type, P::Intro | P::Content) {
            self.button(A::Last).widget().set_sensitive(page.complete)?;
            let visible = self.last_target()?.is_some();
            self.set_action_visible(A::Last, visible)?;
        } else if page.page_type == P::Progress {
            let next = self.next_index(self.current_page())?;
            let visible = next >= 0 && (next as usize) < self.n_pages();
            self.set_action_visible(A::Forward, visible)?;
        }
        let cancel = !committed && !matches!(page.page_type, P::Summary | P::Custom);
        self.set_action_visible(A::Cancel, cancel)?;
        if !has_history {
            self.set_action_visible(A::Back, false)?;
        }
        Ok(())
    }

    pub fn update_buttons_state(&self) -> Result<(), AssistantError> {
        let Some(_guard) = BusyGuard::enter(&self.0.buttons_busy) else {
            return Ok(());
        };
        let (page, committed, history) = {
            let state = self.0.state.borrow();
            (
                state.current_page().cloned(),
                state.committed,
                !state.visited.is_empty(),
            )
        };
        match page {
            Some(page) => self.apply_button_policy(&page, committed, history),
            None => Ok(()),
        }
    }

    pub fn activate_action(&self, action: AssistantAction) -> Result<(), AssistantError> {
        match action {
            AssistantAction::Back => self.previous_page(),
            AssistantAction::Forward => self.next_page(),
            AssistantAction::Cancel => self.emit(AssistantEventKind::Cancel, None),
            AssistantAction::Close => self.emit(AssistantEventKind::Close, None),
            AssistantAction::Apply => {
                self.emit(AssistantEventKind::Apply, None)?;
                match self.next_page() {
                    Err(AssistantError::FlowBroken) => self.emit(AssistantEventKind::Close, None),
                    result => result,
                }
            }
            AssistantAction::Last => loop {
                let advance = {
                    let state = self.0.state.borrow();
                    let page = state.current_page();
                    page.is_some_and(|page| {
                        page.page_type == AssistantPageType::Content && page.complete
                    })
                };
                if !advance {
                    return Ok(());
                }
                self.next_page()?;
            },
        }
    }

    /// GTK's private RUN_FIRST escape action suppresses ordinary escape handlers.
    /// Cancellation is allowed except while an incomplete progress page is active.
    pub fn escape(&self) -> Result<bool, AssistantError> {
        let cancel = {
            let state = self.0.state.borrow();
            let page = state.current_page();
            page.is_some_and(|page| page.page_type != AssistantPageType::Progress || page.complete)
        };
        if cancel {
            self.emit(AssistantEventKind::Cancel, None)?;
        }
        Ok(true)
    }

    pub fn connect_event(&self, callback: impl Fn(&AssistantEvent) + 'static) -> HandlerId {
        self.0.event.connect(callback)
    }

    pub fn disconnect_event(&self, handler: HandlerId) -> bool {
        self.0.event.disconnect(handler)
    }

    pub fn connect_page_notify(
        &self,
        callback: impl Fn(&AssistantPageNotification) + 'static,
    ) -> HandlerId {
        self.0.page_notify.connect(callback)
    }

    pub fn disconnect_page_notify(&self, handler: HandlerId) -> bool {
        self.0.page_notify.disconnect(handler)
    }
}
