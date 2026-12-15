//! Module: hex_toolkit::action_bar
//! Purpose: Own start/end/center action widgets in a revealed action container.
//! Created: 2026-10-25
//! Architecture: An actionbar root box holds the slide-up Revealer around the packing
//! WidgetBox, matching GTK's actionbar > revealer > box nodes. Show and hide drive the
//! Revealer; caller frames advance its transition. Reference: GTK3.24.52 gtkactionbar.c,
//! GTK contributors, LGPL-2.0-or-later; independently translated.

use crate::box_layout::BoxOrientation;
use crate::geometry::GdkRectangle;
use crate::revealer::{
    Revealer, RevealerError, RevealerProperty, RevealerTransitionType, WeakRevealer,
};
use crate::signal::HandlerId;
use crate::widget::{
    WidgetClass, WidgetClassError, WidgetDraw, WidgetError, WidgetNativeClassFuture, WidgetState,
};
use crate::widget_box::{WidgetBox, WidgetBoxChildId, WidgetBoxError};
use crate::widget_layout::{
    WidgetAxisAllocation, WidgetAxisSize, WidgetBaselines, WidgetLayoutAxis, WidgetLayoutDirection,
    WidgetLayoutError, WidgetRequestMode,
};
use crate::widget_object::{OwnedWidget, WidgetObject};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

#[derive(Debug)]
pub enum ActionBarError {
    Widget(WidgetError),
    Box(WidgetBoxError),
    Revealer(RevealerError),
}

impl From<WidgetError> for ActionBarError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<WidgetBoxError> for ActionBarError {
    fn from(error: WidgetBoxError) -> Self {
        Self::Box(error)
    }
}

impl From<RevealerError> for ActionBarError {
    fn from(error: RevealerError) -> Self {
        Self::Revealer(error)
    }
}

// Revealer failures inside show/hide class handlers, kept for ActionBar::take_error.
type ActionBarErrorSlot = Rc<RefCell<Option<ActionBarError>>>;

// The actionbar root's box class with GTK's show/hide overrides: show reveals the bar, and
// hiding a mapped bar conceals it first, completing the hide on the next child-revealed notify.
struct ActionBarClass {
    parent: Rc<dyn WidgetClass>,
    revealer: WeakRevealer,
    pending_hide: Rc<Cell<Option<HandlerId>>>,
    error: ActionBarErrorSlot,
}

impl ActionBarClass {
    fn keep(&self, result: Result<(), RevealerError>) {
        if let Err(error) = result {
            self.error.replace(Some(error.into()));
        }
    }
}

impl WidgetClass for ActionBarClass {
    fn show(&self, widget: &WidgetState) -> Result<(), WidgetError> {
        self.parent.show(widget)?;
        if let Some(revealer) = self.revealer.upgrade() {
            self.keep(revealer.set_reveal_child(true));
        }
        Ok(())
    }

    fn hide(&self, widget: &WidgetState) -> Result<(), WidgetError> {
        let Some(revealer) = self.revealer.upgrade() else {
            return self.parent.hide(widget);
        };
        if !revealer.widget().get_mapped() {
            return self.parent.hide(widget);
        }
        if self.pending_hide.get().is_none() {
            let parent = self.parent.clone();
            let bar = widget.downgrade();
            let source = revealer.downgrade();
            let pending = self.pending_hide.clone();
            let error = self.error.clone();
            let handler = revealer.connect_property_notified(move |notification| {
                if notification.property != RevealerProperty::ChildRevealed {
                    return;
                }
                if let (Some(handler), Some(revealer)) = (pending.take(), source.upgrade()) {
                    revealer.disconnect_property_notified(handler);
                }
                if let Some(bar) = bar.upgrade() {
                    match parent.hide(&bar) {
                        Ok(()) => bar.notify_property("visible"),
                        Err(failure) => {
                            error.replace(Some(failure.into()));
                        }
                    }
                }
            });
            self.pending_hide.set(Some(handler));
        }
        self.keep(revealer.set_reveal_child(false));
        Ok(())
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

#[derive(Clone)]
pub struct ActionBar {
    root: WidgetBox,
    revealer: Revealer,
    body: WidgetBox,
    error: ActionBarErrorSlot,
}

impl WidgetObject for ActionBar {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.root.show_all_children()
    }
}

impl ActionBar {
    /// GTK3.24.52 gtk_action_bar_init: a shown horizontal box inside a shown, revealed
    /// slide-up Revealer; the bar itself starts hidden, with the panel accessible role.
    pub fn new() -> Result<Self, ActionBarError> {
        let revealer = Revealer::new();
        let error: ActionBarErrorSlot = Rc::new(RefCell::new(None));
        let weak = revealer.downgrade();
        let slot = error.clone();
        let root = WidgetBox::with_class_wrapper(BoxOrientation::Horizontal, 0, move |parent| {
            Rc::new(ActionBarClass {
                parent,
                revealer: weak,
                pending_hide: Rc::new(Cell::new(None)),
                error: slot,
            })
        });
        root.widget()
            .set_constructed_type("GtkActionBar", "actionbar");
        root.widget()
            .style_class()
            .set_accessible_role(crate::accessibility::AccessibleRole::PANEL);
        let body = WidgetBox::new(BoxOrientation::Horizontal, 0);
        body.widget().set_visible(true)?;
        revealer.set_transition_type(RevealerTransitionType::SlideUp)?;
        revealer.set_child(Some(OwnedWidget::new(body.clone())))?;
        revealer.set_reveal_child(true)?;
        revealer.widget().set_visible(true)?;
        root.pack_start(OwnedWidget::new(revealer.clone()), true, true, 0)?;
        Ok(Self {
            root,
            revealer,
            body,
            error,
        })
    }

    pub fn widget(&self) -> WidgetState {
        self.root.widget()
    }

    pub fn revealer(&self) -> Revealer {
        self.revealer.clone()
    }

    pub fn body(&self) -> WidgetBox {
        self.body.clone()
    }

    /// Revealer failure from the last show or hide class handler.
    pub fn take_error(&self) -> Option<ActionBarError> {
        self.error.borrow_mut().take()
    }

    pub fn get_center_widget(&self) -> Option<OwnedWidget> {
        self.body.center_widget()
    }

    pub fn set_center_widget(
        &self,
        child: Option<&OwnedWidget>,
    ) -> Result<Option<WidgetBoxChildId>, ActionBarError> {
        Ok(self.body.set_center_widget(child)?)
    }

    pub fn pack_start(&self, child: OwnedWidget) -> Result<WidgetBoxChildId, ActionBarError> {
        Ok(self.body.pack_start(child, false, true, 0)?)
    }

    pub fn pack_end(&self, child: OwnedWidget) -> Result<WidgetBoxChildId, ActionBarError> {
        Ok(self.body.pack_end(child, false, true, 0)?)
    }

    pub fn set_revealed(&self, reveal: bool) -> Result<(), ActionBarError> {
        self.revealer.set_reveal_child(reveal)?;
        Ok(())
    }
}
