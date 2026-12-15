//! Module: hex_toolkit.stack_switcher
//! Purpose: Own actual radio controls for a live Stack's pages and selection.
//! Created: 2026-10-25
//! Architecture: A WidgetBox class wrapper owns generated RadioButtons and the drag-hover switch
//! timer on the runtime timing service; an owning Stack binding uses weak observer callbacks to
//! sync page metadata and selection. Each button holds GTK's Label or named Image bin child, with
//! optional caller-supplied raster caches; theme pixels are the Image's own lookup.
//! Provenance: GTK 3.24.52 gtkstackswitcher.c, Alexander Larsson/Red Hat, LGPL-2.0-or-later.

use crate::box_layout::BoxOrientation;
use crate::geometry::GdkRectangle;
use crate::icon_set::IconSize;
use crate::image::{Image, ImageError, ImagePixels};
use crate::radio_button::{RadioButton, RadioButtonError};
use crate::signal::HandlerId;
use crate::stack::{Stack, StackChangeKind, StackChildId, StackChildSnapshot, StackError};
use crate::style_context::{StyleContext, StyleContextError};
use crate::widget::{
    Label, WidgetChange, WidgetClass, WidgetClassError, WidgetDragDefaults,
    WidgetDragDestinationEvent, WidgetDragLeave, WidgetDraw, WidgetError, WidgetNativeClassFuture,
    WidgetState, WidgetStyleError,
};
use crate::widget_box::{WidgetBox, WidgetBoxChildId, WidgetBoxError};
use crate::widget_layout::{
    WidgetAlignment, WidgetAxisAllocation, WidgetAxisSize, WidgetBaselines, WidgetLayoutAxis,
    WidgetLayoutDirection, WidgetLayoutError, WidgetRequestMode,
};
use crate::widget_object::{OwnedWidget, WidgetObject};
use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::{Rc, Weak};
use std::sync::Arc;

/// GTK_ICON_SIZE_MENU, the switcher's default icon-size.
pub const DEFAULT_STACK_SWITCHER_ICON_SIZE: i32 = 1;
/// GTK TIMEOUT_EXPAND: drag hover time before the hovered page's button is clicked.
pub const STACK_SWITCHER_SWITCH_TIMEOUT_MS: u64 = 500;
const STACK_SWITCHER_PROPERTY_NAMES: [&str; 2] = ["stack", "icon-size"];
const NEEDS_ATTENTION_CLASS: &str = "needs-attention";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StackSwitcherProperty {
    Stack,
    IconSize,
}

impl StackSwitcherProperty {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Stack => "stack",
            Self::IconSize => "icon-size",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StackSwitcherPropertyNotification {
    pub property: StackSwitcherProperty,
    pub icon_size: i32,
}

#[derive(Debug)]
pub enum StackSwitcherError {
    Widget(WidgetError),
    Stack(StackError),
    Radio(RadioButtonError),
    Box(WidgetBoxError),
    Style(StyleContextError),
    WidgetStyle(WidgetStyleError),
    Layout(WidgetLayoutError),
    Drag(crate::widget::WidgetDragError),
    Image(ImageError),
    InvalidIconSize,
    InvalidIconName,
}

impl From<WidgetError> for StackSwitcherError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<StackError> for StackSwitcherError {
    fn from(error: StackError) -> Self {
        Self::Stack(error)
    }
}

impl From<RadioButtonError> for StackSwitcherError {
    fn from(error: RadioButtonError) -> Self {
        Self::Radio(error)
    }
}

impl From<WidgetBoxError> for StackSwitcherError {
    fn from(error: WidgetBoxError) -> Self {
        Self::Box(error)
    }
}

impl From<StyleContextError> for StackSwitcherError {
    fn from(error: StyleContextError) -> Self {
        Self::Style(error)
    }
}

impl From<WidgetStyleError> for StackSwitcherError {
    fn from(error: WidgetStyleError) -> Self {
        Self::WidgetStyle(error)
    }
}

impl From<WidgetLayoutError> for StackSwitcherError {
    fn from(error: WidgetLayoutError) -> Self {
        Self::Layout(error)
    }
}

impl From<crate::widget::WidgetDragError> for StackSwitcherError {
    fn from(error: crate::widget::WidgetDragError) -> Self {
        Self::Drag(error)
    }
}

impl From<ImageError> for StackSwitcherError {
    fn from(error: ImageError) -> Self {
        Self::Image(error)
    }
}

impl fmt::Display for StackSwitcherError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "stack switcher: {self:?}")
    }
}

impl std::error::Error for StackSwitcherError {}

struct Binding {
    stack: Stack,
    changed: HandlerId,
    child_property: HandlerId,
}

impl Drop for Binding {
    fn drop(&mut self) {
        self.stack.disconnect_changed(self.changed);
        self.stack
            .disconnect_child_property_notified(self.child_property);
    }
}

/// Page presentation inputs whose change makes GTK rebuild the button's child.
#[derive(Clone, Default, Eq, PartialEq)]
struct PageContent {
    title: Option<String>,
    icon_name: Option<String>,
    public_visible: bool,
    icon_size: i32,
    pixels: Option<usize>,
}

struct PageButton {
    page: StackChildId,
    button: RadioButton,
    slot: WidgetBoxChildId,
    content: RefCell<Option<PageContent>>,
    clicked: HandlerId,
}

struct IconResource {
    name: String,
    size: i32,
    pixels: Arc<ImagePixels>,
}

struct State {
    binding: Option<Binding>,
    icon_size: i32,
    icon_resources: Vec<IconResource>,
    buttons: Vec<Rc<PageButton>>,
}

struct Inner {
    container: WidgetBox,
    state: RefCell<State>,
    busy: Cell<bool>,
    pending: Cell<bool>,
    rebuild_controls: Cell<bool>,
    base_handler: Cell<Option<HandlerId>>,
    switch_button: Cell<Option<StackChildId>>,
    switch_timer: RefCell<Option<crate::context::RuntimeTimer>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.switch_timer.get_mut().take();
        if let Some(handler) = self.base_handler.take() {
            self.container.widget().disconnect_changed(handler);
        }
        let state = self.state.get_mut();
        state.binding = None;
        for record in state.buttons.drain(..) {
            record.button.disconnect(record.clicked);
        }
    }
}

/// Generated RadioButtons are owned by the underlying Box; the stored Stack is retained until
/// replacement or disposal. Destroying it disconnects observations.
#[derive(Clone)]
pub struct StackSwitcher {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakStackSwitcher {
    inner: Weak<Inner>,
}

impl WeakStackSwitcher {
    pub fn upgrade(&self) -> Option<StackSwitcher> {
        self.inner.upgrade().map(|inner| StackSwitcher { inner })
    }
}

impl WidgetObject for StackSwitcher {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.inner.container.show_all_children()
    }
}

// GtkStackSwitcher class: the GtkBox behavior plus drag_motion/drag_leave switch timers.
struct StackSwitcherClass {
    parent: Rc<dyn WidgetClass>,
    switcher: Weak<Inner>,
}

impl StackSwitcherClass {
    fn switcher(&self) -> Option<StackSwitcher> {
        self.switcher.upgrade().map(|inner| StackSwitcher { inner })
    }
}

impl WidgetClass for StackSwitcherClass {
    fn drag_motion(&self, event: &WidgetDragDestinationEvent) -> bool {
        self.switcher()
            .is_some_and(|switcher| switcher.drag_motion_default(event))
    }

    fn drag_leave(&self, _event: &WidgetDragLeave) {
        if let Some(switcher) = self.switcher() {
            switcher.remove_switch_timer();
        }
    }

    fn draw_checked(&self, draw: &WidgetDraw) -> Result<bool, WidgetClassError> {
        self.parent.draw_checked(draw)
    }

    fn map<'a>(&'a self, widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        self.parent.map(widget)
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        self.parent.unmap(widget)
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
        self.parent.direction_changed(widget, previous)
    }

    fn get_request_mode(&self, widget: &WidgetState) -> WidgetRequestMode {
        self.parent.get_request_mode(widget)
    }

    fn get_preferred_width(&self, widget: &WidgetState) -> WidgetAxisSize {
        self.parent.get_preferred_width(widget)
    }

    fn get_preferred_height(&self, widget: &WidgetState) -> WidgetAxisSize {
        self.parent.get_preferred_height(widget)
    }

    fn get_preferred_width_for_height(&self, widget: &WidgetState, height: i32) -> WidgetAxisSize {
        self.parent.get_preferred_width_for_height(widget, height)
    }

    fn get_preferred_height_for_width(&self, widget: &WidgetState, width: i32) -> WidgetAxisSize {
        self.parent.get_preferred_height_for_width(widget, width)
    }

    fn has_baseline_support(&self, widget: &WidgetState) -> bool {
        self.parent.has_baseline_support(widget)
    }

    fn get_preferred_height_and_baseline_for_width(
        &self,
        widget: &WidgetState,
        width: i32,
    ) -> (WidgetAxisSize, WidgetBaselines) {
        self.parent
            .get_preferred_height_and_baseline_for_width(widget, width)
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: GdkRectangle,
        baseline: i32,
    ) -> Result<(), WidgetClassError> {
        self.parent.size_allocate(widget, allocation, baseline)
    }
}

impl StackSwitcher {
    /// GTK init: horizontal linked box with the stack-switcher class, menu-size icons and a
    /// target-less drag destination tracking motion for the hover switch timer.
    pub fn new() -> Result<Self, StackSwitcherError> {
        let inner = Rc::new_cyclic(|weak: &Weak<Inner>| {
            let switcher = weak.clone();
            let container =
                WidgetBox::with_class_wrapper(BoxOrientation::Horizontal, 0, move |parent| {
                    Rc::new(StackSwitcherClass { parent, switcher })
                });
            Inner {
                container,
                state: RefCell::new(State {
                    binding: None,
                    icon_size: DEFAULT_STACK_SWITCHER_ICON_SIZE,
                    icon_resources: Vec::new(),
                    buttons: Vec::new(),
                }),
                busy: Cell::new(false),
                pending: Cell::new(false),
                rebuild_controls: Cell::new(false),
                base_handler: Cell::new(None),
                switch_button: Cell::new(None),
                switch_timer: RefCell::new(None),
            }
        });
        let switcher = Self { inner };
        let widget = switcher.widget();
        widget.set_constructed_type("GtkStackSwitcher", "stackswitcher");
        let style = widget.get_style_context()?;
        style.add_class("stack-switcher")?;
        style.add_class("linked")?;
        widget.drag_dest_set(
            WidgetDragDefaults::new(0)?,
            None,
            crate::gdk_drag::GdkDragActions::new([]),
        )?;
        widget.drag_dest_set_track_motion(true)?;
        let weak = switcher.downgrade();
        let handler = widget.connect_changed(move |change| {
            if let (WidgetChange::Destroyed, Some(switcher)) = (change, weak.upgrade()) {
                switcher.remove_switch_timer();
                let binding = switcher.inner.state.borrow_mut().binding.take();
                if binding.is_some() {
                    drop(binding);
                    let _ = switcher.reconcile();
                    switcher
                        .widget()
                        .notify_property(StackSwitcherProperty::Stack.name());
                }
            }
        })?;
        switcher.inner.base_handler.set(Some(handler));
        Ok(switcher)
    }

    pub fn widget(&self) -> WidgetState {
        self.inner.container.widget()
    }

    /// The switcher's own canonical style context.
    pub fn style_context(&self) -> Result<StyleContext, StackSwitcherError> {
        Ok(self.widget().get_style_context()?)
    }

    pub fn downgrade(&self) -> WeakStackSwitcher {
        WeakStackSwitcher {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn stack(&self) -> Option<Stack> {
        let state = self.inner.state.borrow();
        state.binding.as_ref().map(|binding| binding.stack.clone())
    }

    pub fn get_stack(&self) -> Option<Stack> {
        self.stack()
    }

    pub fn icon_size(&self) -> i32 {
        self.inner.state.borrow().icon_size
    }

    pub fn button(&self, page: StackChildId) -> Option<RadioButton> {
        self.inner
            .state
            .borrow()
            .buttons
            .iter()
            .find(|record| record.page == page)
            .map(|record| record.button.clone())
    }

    /// Registers exact icon-name/size raster resources that fill a page Image's cache ahead of
    /// its own theme lookup; each page gets its own Image sharing immutable pixels.
    pub fn set_icon_resource(
        &self,
        name: &str,
        size: i32,
        pixels: Option<Arc<ImagePixels>>,
    ) -> Result<(), StackSwitcherError> {
        self.widget().ensure_live()?;
        if name.is_empty() || name.contains('\0') {
            return Err(StackSwitcherError::InvalidIconName);
        }
        if size < 0 {
            return Err(StackSwitcherError::InvalidIconSize);
        }
        let old = {
            let mut state = self.inner.state.borrow_mut();
            let resources = &mut state.icon_resources;
            let position = resources
                .iter()
                .position(|resource| resource.name == name && resource.size == size);
            let same = match (position.map(|index| &resources[index].pixels), &pixels) {
                (Some(old), Some(new)) => Arc::ptr_eq(old, new),
                (None, None) => true,
                _ => false,
            };
            if same {
                return Ok(());
            }
            let old = position.map(|position| resources.remove(position));
            if let Some(pixels) = pixels {
                resources.push(IconResource {
                    name: name.to_owned(),
                    size,
                    pixels,
                });
            }
            old
        };
        drop(old);
        self.inner.container.invalidate_layout()?;
        self.reconcile()
    }

    fn connect_stack(&self, stack: &Stack) -> Binding {
        let weak = self.downgrade();
        let changed = stack.connect_changed(move |kind| {
            let Some(switcher) = weak.upgrade() else {
                return;
            };
            if *kind == StackChangeKind::Destroyed {
                drop(switcher.inner.state.borrow_mut().binding.take());
                let _ = switcher.reconcile();
            } else if matches!(
                kind,
                StackChangeKind::Children
                    | StackChangeKind::ChildMetadata
                    | StackChangeKind::Selection
                    | StackChangeKind::ChildVisibility
            ) {
                let _ = switcher.reconcile();
            }
        });
        let weak = self.downgrade();
        let child_property = stack.connect_child_property_notified(move |_| {
            if let Some(switcher) = weak.upgrade() {
                let _ = switcher.reconcile();
            }
        });
        Binding {
            stack: stack.clone(),
            changed,
            child_property,
        }
    }

    /// GTK set_stack: clear the old buttons, populate one per page, select the visible page's
    /// button, queue a resize and notify stack.
    pub fn set_stack(&self, stack: Option<&Stack>) -> Result<(), StackSwitcherError> {
        self.widget().ensure_live()?;
        let same = match (self.stack(), stack) {
            (None, None) => true,
            (Some(current), Some(stack)) => current.widget().shares_state_with(&stack.widget()),
            _ => false,
        };
        if same {
            return Ok(());
        }
        // Clear the exposed association before releasing the old Stack.
        let previous = self.inner.state.borrow_mut().binding.take();
        drop(previous);
        self.retire_all()?;
        let binding = stack.map(|stack| self.connect_stack(stack));
        self.inner.state.borrow_mut().binding = binding;
        self.reconcile()?;
        self.inner.container.invalidate_layout()?;
        self.widget()
            .notify_property(StackSwitcherProperty::Stack.name());
        Ok(())
    }

    /// GTK set_icon_size: a changed size repopulates the buttons, then notifies icon-size.
    pub fn set_icon_size(&self, icon_size: i32) -> Result<(), StackSwitcherError> {
        self.widget().ensure_live()?;
        if icon_size < 0 {
            return Err(StackSwitcherError::InvalidIconSize);
        }
        if self.inner.state.borrow().icon_size == icon_size {
            return Ok(());
        }
        self.inner.state.borrow_mut().icon_size = icon_size;
        self.inner.rebuild_controls.set(true);
        self.reconcile()?;
        self.inner.container.invalidate_layout()?;
        self.widget()
            .notify_property(StackSwitcherProperty::IconSize.name());
        Ok(())
    }

    pub fn refresh(&self) -> Result<(), StackSwitcherError> {
        self.reconcile()
    }

    pub fn connect_property_notified(
        &self,
        callback: impl Fn(&StackSwitcherPropertyNotification) + 'static,
    ) -> HandlerId {
        let weak = self.downgrade();
        self.widget()
            .connect_notify_details(&STACK_SWITCHER_PROPERTY_NAMES, move |event| {
                let Some(switcher) = weak.upgrade() else {
                    return;
                };
                let property = match event.name {
                    "stack" => StackSwitcherProperty::Stack,
                    "icon-size" => StackSwitcherProperty::IconSize,
                    _ => return,
                };
                callback(&StackSwitcherPropertyNotification {
                    property,
                    icon_size: switcher.icon_size(),
                });
            })
    }

    pub fn disconnect_property_notified(&self, handler: HandlerId) -> bool {
        self.widget().disconnect_notify(handler)
    }

    /// GTK drag_motion: a new hovered button replaces the timer that clicks it after
    /// STACK_SWITCHER_SWITCH_TIMEOUT_MS; returns whether a button contains the point.
    pub fn drag_motion_default(&self, event: &WidgetDragDestinationEvent) -> bool {
        let allocation = self.widget().allocation();
        let x = event.position.x + f64::from(allocation.x);
        let y = event.position.y + f64::from(allocation.y);
        let hit = self
            .inner
            .state
            .borrow()
            .buttons
            .iter()
            .find(|record| {
                let bounds = record.button.widget().allocation();
                x >= f64::from(bounds.x)
                    && x <= f64::from(bounds.x) + f64::from(bounds.width)
                    && y >= f64::from(bounds.y)
                    && y <= f64::from(bounds.y) + f64::from(bounds.height)
            })
            .map(|record| record.page);
        if hit != self.inner.switch_button.get() {
            self.remove_switch_timer();
        }
        self.inner.switch_button.set(hit);
        if hit.is_some() && self.inner.switch_timer.borrow().is_none() {
            let timer = self.schedule_switch_timer();
            self.inner.switch_timer.replace(timer);
        }
        hit.is_some()
    }

    // The timer lives on the timing service of the widget's runtime (the dispatching one, else
    // its window's); a widget outside any runtime has no main loop, so no timer is armed.
    fn schedule_switch_timer(&self) -> Option<crate::context::RuntimeTimer> {
        let service = self
            .widget()
            .timer_event_runtime()
            .ok()
            .flatten()?
            .timing_service()?
            .upgrade()?;
        let weak = self.downgrade();
        service
            .timeout(STACK_SWITCHER_SWITCH_TIMEOUT_MS, move || {
                if let Some(switcher) = weak.upgrade() {
                    switcher.switch_timeout();
                }
            })
            .ok()
    }

    // GTK switch_timeout: forget the timer and hovered button, then click that button.
    fn switch_timeout(&self) {
        let timer = self.inner.switch_timer.take();
        let page = self.inner.switch_button.take();
        let button = page.and_then(|page| self.button(page));
        if let Some(button) = button {
            let _ = button.button().clicked();
        }
        drop(timer);
    }

    fn remove_switch_timer(&self) {
        drop(self.inner.switch_timer.take());
    }

    // Reentrant requests (from button or stack callbacks) rerun after the current pass.
    fn reconcile(&self) -> Result<(), StackSwitcherError> {
        if self.inner.busy.replace(true) {
            self.inner.pending.set(true);
            return Ok(());
        }
        let result = loop {
            self.inner.pending.set(false);
            let result = self.sync_pass();
            if result.is_err() || !self.inner.pending.get() {
                break result;
            }
        };
        self.inner.busy.set(false);
        result
    }

    fn retire_all(&self) -> Result<(), StackSwitcherError> {
        let retired = std::mem::take(&mut self.inner.state.borrow_mut().buttons);
        retired
            .iter()
            .try_for_each(|record| self.retire_button(record))
    }

    fn sync_pass(&self) -> Result<(), StackSwitcherError> {
        if self.widget().is_destroyed() {
            let retired = std::mem::take(&mut self.inner.state.borrow_mut().buttons);
            for record in retired {
                record.button.disconnect(record.clicked);
            }
            return Ok(());
        }
        // Icon-size changes replace the controls, not just the retained image.
        if self.inner.rebuild_controls.replace(false) {
            self.retire_all()?;
        }
        let Some(stack) = self.stack().filter(|stack| !stack.widget().is_destroyed()) else {
            return self.retire_all();
        };
        let source = stack.snapshot();
        let obsolete: Vec<_> = {
            let mut state = self.inner.state.borrow_mut();
            let (keep, obsolete) =
                std::mem::take(&mut state.buttons)
                    .into_iter()
                    .partition(|record| {
                        source.children.iter().any(|child| child.id == record.page)
                            && !record.button.widget().is_destroyed()
                    });
            state.buttons = keep;
            obsolete
        };
        for record in &obsolete {
            self.retire_button(record)?;
        }
        for (position, child) in source.children.iter().enumerate() {
            let existing = self
                .inner
                .state
                .borrow()
                .buttons
                .iter()
                .find(|record| record.page == child.id)
                .cloned();
            let record = match existing {
                Some(record) => {
                    self.update_button(&record, child)?;
                    record
                }
                None => {
                    let record = self.create_button(child)?;
                    self.inner.state.borrow_mut().buttons.push(record.clone());
                    record
                }
            };
            if source.visible_child == Some(child.id) && !record.button.is_active() {
                record.button.set_active(true)?;
            }
            let current = self
                .inner
                .container
                .snapshot()
                .children
                .iter()
                .position(|entry| entry.id == record.slot);
            if current != Some(position) {
                self.inner
                    .container
                    .reorder_child(record.slot, position as i32)?;
            }
        }
        self.inner.state.borrow_mut().buttons.sort_by_key(|record| {
            source
                .children
                .iter()
                .position(|child| child.id == record.page)
        });
        Ok(())
    }

    // GTK add_child: a label-less radio without focus-on-click or indicator, content built
    // before it joins the first switcher child's group and is added; clicks select the page.
    fn create_button(
        &self,
        child: &StackChildSnapshot,
    ) -> Result<Rc<PageButton>, StackSwitcherError> {
        let page = child.id;
        let button = RadioButton::new_in_group(None)?;
        let content = RefCell::new(None);
        let result = (|| {
            button.widget().set_focus_on_click(false)?;
            button.set_draw_indicator(false)?;
            self.rebuild_content(&button, &content, child)?;
            let first = self
                .inner
                .container
                .snapshot()
                .children
                .first()
                .map(|entry| entry.id);
            let anchor = first.and_then(|slot| {
                let state = self.inner.state.borrow();
                state
                    .buttons
                    .iter()
                    .find(|record| record.slot == slot)
                    .map(|record| record.button.clone())
            });
            if let Some(anchor) = anchor {
                button.join_group(Some(&anchor))?;
            }
            let slot = self.inner.container.add(OwnedWidget::new(button.clone()))?;
            let weak = self.downgrade();
            let clicked = button.connect_clicked(move |_| {
                if let Some(switcher) = weak.upgrade() {
                    if !switcher.inner.busy.get() {
                        let _ = switcher.request_page(page);
                    }
                }
            });
            let clicked = match clicked {
                Ok(handler) => handler,
                Err(error) => {
                    let _ = self.inner.container.remove(slot);
                    return Err(error.into());
                }
            };
            Ok(Rc::new(PageButton {
                page,
                button: button.clone(),
                slot,
                content,
                clicked,
            }))
        })();
        if result.is_err() {
            button.widget().destroy();
        }
        result
    }

    fn update_button(
        &self,
        record: &PageButton,
        child: &StackChildSnapshot,
    ) -> Result<(), StackSwitcherError> {
        self.rebuild_content(&record.button, &record.content, child)
    }

    fn icon_resource(&self, name: Option<&str>, size: i32) -> Option<Arc<ImagePixels>> {
        let state = self.inner.state.borrow();
        state
            .icon_resources
            .iter()
            .find(|resource| Some(resource.name.as_str()) == name && resource.size == size)
            .map(|resource| resource.pixels.clone())
    }

    // GTK update_button/rebuild_child: content changes replace the bin child with a centered
    // named Image (title tooltip) or Label; needs-attention only toggles its style class.
    fn rebuild_content(
        &self,
        button: &RadioButton,
        content: &RefCell<Option<PageContent>>,
        child: &StackChildSnapshot,
    ) -> Result<(), StackSwitcherError> {
        let icon_size = self.icon_size();
        let resource = self.icon_resource(child.icon_name.as_deref(), icon_size);
        let wanted = PageContent {
            title: child.title.clone(),
            icon_name: child.icon_name.clone(),
            public_visible: child.public_visible,
            icon_size,
            pixels: resource.as_ref().map(|pixels| Arc::as_ptr(pixels) as usize),
        };
        let widget = button.widget();
        let style = widget.get_style_context()?;
        if content.borrow().as_ref() != Some(&wanted) {
            self.inner.container.invalidate_layout()?;
            widget.set_alignment(WidgetLayoutAxis::Vertical, WidgetAlignment::Center)?;
            let inner_button = button.button();
            if let Some(old) = inner_button.get_child() {
                old.widget_state().destroy();
            }
            let built = if let Some(name) = child.icon_name.as_deref() {
                let image = match resource {
                    Some(pixels) => {
                        Image::new_from_named_resource(name, IconSize(icon_size), Some(pixels))?
                    }
                    None => {
                        let image = Image::new();
                        image.set_from_icon_name(Some(name), IconSize(icon_size))?;
                        image
                    }
                };
                if let Some(title) = child.title.as_deref() {
                    widget.set_tooltip_text(Some(title))?;
                }
                style.remove_class("text-button");
                style.add_class("image-button")?;
                Some(OwnedWidget::new(image))
            } else if let Some(title) = child.title.as_deref() {
                let label = Label::new(title);
                widget.set_tooltip_text(None)?;
                style.remove_class("image-button");
                style.add_class("text-button")?;
                Some(OwnedWidget::new(label))
            } else {
                None
            };
            if let Some(built) = built {
                let state = built.widget_state();
                state.set_alignment(WidgetLayoutAxis::Horizontal, WidgetAlignment::Center)?;
                state.show_all()?;
                inner_button.set_child(Some(&built))?;
            }
            let visible =
                child.public_visible && (child.title.is_some() || child.icon_name.is_some());
            widget.set_visible(visible)?;
            content.replace(Some(wanted));
        }
        if child.needs_attention {
            style.add_class(NEEDS_ATTENTION_CLASS)?;
        } else {
            style.remove_class(NEEDS_ATTENTION_CLASS);
        }
        Ok(())
    }

    fn retire_button(&self, record: &PageButton) -> Result<(), StackSwitcherError> {
        record.button.disconnect(record.clicked);
        if self.inner.switch_button.get() == Some(record.page) {
            self.inner.switch_button.set(None);
        }
        if !self.widget().is_destroyed()
            && self
                .inner
                .container
                .snapshot()
                .children
                .iter()
                .any(|child| child.id == record.slot)
        {
            self.inner.container.remove(record.slot)?;
        }
        record.button.widget().destroy();
        Ok(())
    }

    // GTK on_button_clicked: outside the switcher's own selection sync, select the page.
    fn request_page(&self, page: StackChildId) -> Result<(), StackSwitcherError> {
        let Some(stack) = self.stack() else {
            return Ok(());
        };
        self.inner.busy.set(true);
        let selection = stack.set_visible_child(page);
        self.inner.busy.set(false);
        selection?;
        self.reconcile()
    }
}
