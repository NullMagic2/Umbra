//! Module: hex_toolkit::dialog_buttons
//! Purpose: Own real dialog buttons and route explicit local input to responses.
//! Created: 2026-10-06
//! Architecture: Dialog supplies action policy; owned Buttons, InputRouter and WidgetPaint
//! provide local interaction and painting. Native windows, modal exclusion, theme metrics and
//! OS events are external.

use crate::dialog::{Dialog, DialogError, DialogResponseRevision, ResponseId, WeakDialog};
use crate::dialog_actions::{
    DialogActionError, DialogActionMetrics, DialogActionPlacement, DialogActions,
};
use crate::geometry::PixelRect;
use crate::identity::OwnerId;
use crate::input::{
    ActivationKey, FocusDirection, InputError, InputOutcome, InputRouter, InputTargetId,
};
use crate::signal::HandlerId;
use crate::widget::{Button, WidgetError, WidgetState};
use crate::widget_object::{OwnedWidget, WidgetObject};
use crate::widget_paint::{WidgetPaintError, WidgetPaintSnapshot};
use std::cell::RefCell;
use std::rc::{Rc, Weak};

/// Explicit local keys; native keycodes, key repeat and mnemonic parsing are absent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DialogButtonsKey {
    /// Activate focused eligible button, otherwise only the explicit default.
    Enter,
    Space,
    /// Activate the unique Cancel-role button, if one exists and is eligible.
    Escape,
    Tab,
    BackTab,
}

#[derive(Debug)]
pub enum DialogButtonsError {
    /// The weak dialog has no owner or has been explicitly destroyed.
    DialogUnavailable,
    /// The dialog's actions differ from those of the last synchronization.
    StaleActions,
    /// No layout has been synchronized yet.
    StaleLayout,
    UnknownResponse,
    Widget(WidgetError),
    Layout(DialogActionError),
    Input(InputError),
    Paint(WidgetPaintError),
    Dialog(DialogError),
}

struct Child {
    owner: OwnerId,
    button: Button,
    placement: DialogActionPlacement,
    target: InputTargetId,
}

impl Drop for Child {
    fn drop(&mut self) {
        self.button.widget().release_container_parent(self.owner);
    }
}

struct State {
    actions: Option<DialogActions>,
    children: Vec<Child>,
    router: InputRouter,
}

struct Inner {
    owner: OwnerId,
    widget: WidgetState,
    dialog: WeakDialog,
    state: RefCell<State>,
}

/// Owning Buttons with weak Dialog ownership; each synchronization replaces buttons, handlers,
/// focus and capture. Model edits need resynchronization; input uses the painting transform.
#[derive(Clone)]
pub struct DialogButtons {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakDialogButtons {
    inner: Weak<Inner>,
}

impl WeakDialogButtons {
    pub fn upgrade(&self) -> Option<DialogButtons> {
        self.inner.upgrade().map(|inner| DialogButtons { inner })
    }
}

impl WidgetObject for DialogButtons {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        let state = self.inner.state.borrow();
        Ok(state
            .children
            .iter()
            .map(|child| OwnedWidget::new(child.button.clone()))
            .collect())
    }
}

impl DialogButtons {
    /// Construct an empty hidden owning area without retaining the dialog.
    pub fn new(dialog: &Dialog) -> Self {
        let area = Self {
            inner: Rc::new(Inner {
                owner: OwnerId::new(),
                widget: WidgetState::new(),
                dialog: dialog.downgrade(),
                state: RefCell::new(State {
                    actions: None,
                    children: Vec::new(),
                    router: InputRouter::new(),
                }),
            }),
        };
        let body_source = area.downgrade();
        area.widget()
            .set_owned_body_capture(move || body_source.upgrade().map(OwnedWidget::new))
            .expect("fresh dialog buttons body capture");
        area
    }

    pub fn widget(&self) -> WidgetState {
        self.inner.widget.clone()
    }

    pub fn downgrade(&self) -> WeakDialogButtons {
        WeakDialogButtons {
            inner: Rc::downgrade(&self.inner),
        }
    }

    fn dialog(&self) -> Result<Dialog, DialogButtonsError> {
        self.inner
            .dialog
            .upgrade()
            .filter(|dialog| !dialog.is_destroyed())
            .ok_or(DialogButtonsError::DialogUnavailable)
    }

    fn check(&self, interactive: bool) -> Result<(), DialogButtonsError> {
        let widget = &self.inner.widget;
        if interactive {
            widget
                .ensure_interactive()
                .map_err(DialogButtonsError::Widget)?;
        } else if widget.is_destroyed() {
            return Err(DialogButtonsError::Widget(WidgetError::Destroyed));
        }
        let current = self.dialog()?.actions();
        match &self.inner.state.borrow().actions {
            None => Err(DialogButtonsError::StaleLayout),
            Some(actions) if *actions != current => Err(DialogButtonsError::StaleActions),
            Some(_) => Ok(()),
        }
    }

    /// Builds all buttons and parent claims before the commit, so errors keep the prior buttons;
    /// then replaced buttons are unparented and new ones parented through parent transitions.
    pub fn synchronize(
        &self,
        bounds: PixelRect,
        metrics: DialogActionMetrics,
    ) -> Result<(), DialogButtonsError> {
        if self.inner.widget.is_destroyed() {
            return Err(DialogButtonsError::Widget(WidgetError::Destroyed));
        }
        let dialog = self.dialog()?;
        let actions = dialog.actions();
        let placements = actions
            .layout(bounds, metrics)
            .map_err(DialogButtonsError::Layout)?;
        let router = InputRouter::new();
        let mut children = Vec::with_capacity(placements.len());
        let mut added = Vec::with_capacity(placements.len());
        for placement in placements {
            let button = Button::new(placement.action.label());
            button
                .widget()
                .set_visible(true)
                .map_err(DialogButtonsError::Widget)?;
            let target = router
                .register_button(&button, placement.bounds)
                .map_err(DialogButtonsError::Input)?;
            let transition = button
                .widget()
                .prepare_parent_transition(Some(&self.inner.widget))
                .map_err(DialogButtonsError::Widget)?;
            button
                .widget()
                .claim_container_parent(self.inner.owner, &self.inner.widget)
                .map_err(DialogButtonsError::Widget)?;
            added.push(transition);
            children.push(Child {
                owner: self.inner.owner,
                button,
                placement,
                target,
            });
        }
        if dialog.is_destroyed() {
            return Err(DialogButtonsError::DialogUnavailable);
        }
        if dialog.actions() != actions {
            return Err(DialogButtonsError::StaleActions);
        }
        let removed = self
            .inner
            .state
            .borrow()
            .children
            .iter()
            .map(|child| child.button.widget())
            .filter(|widget| !widget.is_destroyed())
            .collect::<Vec<_>>()
            .into_iter()
            .map(|widget| widget.prepare_parent_transition(None))
            .collect::<Result<Vec<_>, _>>()
            .map_err(DialogButtonsError::Widget)?;
        let old = std::mem::replace(
            &mut *self.inner.state.borrow_mut(),
            State {
                actions: Some(actions),
                children,
                router,
            },
        );
        // The replaced buttons stay alive until their unparent signals have been published.
        let retired: Vec<Button> = old
            .children
            .iter()
            .map(|child| child.button.clone())
            .collect();
        drop(old);
        let published: Vec<_> = removed
            .into_iter()
            .chain(added)
            .map(|transition| transition.publish_now())
            .collect();
        drop(retired);
        for result in published {
            result.map_err(|error| DialogButtonsError::Widget(error.into_widget_error()))?;
        }
        Ok(())
    }

    fn child(&self, response: ResponseId) -> Result<(Button, InputTargetId), DialogButtonsError> {
        let state = self.inner.state.borrow();
        state
            .children
            .iter()
            .find(|child| child.placement.action.response() == response)
            .map(|child| (child.button.clone(), child.target))
            .ok_or(DialogButtonsError::UnknownResponse)
    }

    fn button_for(&self, target: Option<InputTargetId>) -> Option<Button> {
        let state = self.inner.state.borrow();
        state
            .children
            .iter()
            .find(|child| Some(child.target) == target)
            .map(|child| child.button.clone())
    }

    fn response_of(&self, button: &Button) -> Option<ResponseId> {
        let state = self.inner.state.borrow();
        state
            .children
            .iter()
            .find(|child| child.button.widget().shares_state_with(&button.widget()))
            .map(|child| child.placement.action.response())
    }

    fn router(&self) -> InputRouter {
        self.inner.state.borrow().router.clone()
    }

    /// Clicked callbacks run before the response; synchronizing discards them.
    pub fn connect_clicked(
        &self,
        response: ResponseId,
        callback: impl Fn(&()) + 'static,
    ) -> Result<HandlerId, DialogButtonsError> {
        self.check(false)?;
        let (button, _) = self.child(response)?;
        button
            .connect_clicked(callback)
            .map_err(DialogButtonsError::Widget)
    }

    pub fn disconnect_clicked(&self, response: ResponseId, handler: HandlerId) -> bool {
        self.child(response)
            .is_ok_and(|(button, _)| button.disconnect_clicked(handler))
    }

    pub fn set_response_sensitive(
        &self,
        response: ResponseId,
        sensitive: bool,
    ) -> Result<(), DialogButtonsError> {
        self.check(false)?;
        let (button, _) = self.child(response)?;
        button
            .widget()
            .set_sensitive(sensitive)
            .map_err(DialogButtonsError::Widget)
    }

    pub fn focused_response(&self) -> Result<Option<ResponseId>, DialogButtonsError> {
        self.check(true)?;
        Ok(self
            .button_for(self.router().focused())
            .and_then(|button| self.response_of(&button)))
    }

    pub fn set_focus(&self, response: Option<ResponseId>) -> Result<bool, DialogButtonsError> {
        self.check(true)?;
        let target = response
            .map(|response| self.child(response).map(|(_, target)| target))
            .transpose()?;
        self.router()
            .set_focus(target)
            .map_err(DialogButtonsError::Input)
    }

    /// Captures and focuses a primary press without clicking; returns whether it was handled.
    pub fn pointer_press(&self, x: i64, y: i64) -> Result<bool, DialogButtonsError> {
        self.check(true)?;
        let input = self
            .router()
            .pointer_press(x, y)
            .map_err(DialogButtonsError::Input)?;
        Ok(!matches!(input, InputOutcome::Ignored))
    }

    /// Moving outside button bounds cancels that press permanently, as in InputRouter.
    pub fn pointer_move(&self, x: i64, y: i64) -> Result<bool, DialogButtonsError> {
        self.check(true)?;
        Ok(!matches!(
            self.router().pointer_move(x, y),
            InputOutcome::Ignored
        ))
    }

    pub fn pointer_release(&self, x: i64, y: i64) -> Result<bool, DialogButtonsError> {
        self.check(true)?;
        let revision = self.dialog()?.response_revision();
        let router = self.router();
        let pressed = self.button_for(router.captured());
        let input = router.pointer_release(x, y);
        self.finish_input(revision, pressed, input)
    }

    /// Clicks the response's button without focusing it, then forwards the response.
    pub fn activate(&self, response: ResponseId) -> Result<bool, DialogButtonsError> {
        self.check(true)?;
        let revision = self.dialog()?.response_revision();
        let (button, _) = self.child(response)?;
        button.activate().map_err(DialogButtonsError::Widget)?;
        self.respond_after_click(revision, &button)?;
        Ok(true)
    }

    /// Windows key policy: Tab cycles focus, Enter falls back to the explicit default, and Escape
    /// clicks the unique Cancel response without closing a window.
    pub fn key(&self, key: DialogButtonsKey) -> Result<bool, DialogButtonsError> {
        self.check(true)?;
        let revision = self.dialog()?.response_revision();
        let router = self.router();
        let actions = self.inner.state.borrow().actions.clone();
        let actions = actions.ok_or(DialogButtonsError::StaleLayout)?;
        match key {
            DialogButtonsKey::Tab | DialogButtonsKey::BackTab => {
                let direction = if key == DialogButtonsKey::Tab {
                    FocusDirection::Forward
                } else {
                    FocusDirection::Backward
                };
                Ok(self.button_for(router.focus_next(direction)).is_some())
            }
            DialogButtonsKey::Escape => match actions.cancel_response() {
                Some(response) => self.activate(response),
                None => Ok(false),
            },
            DialogButtonsKey::Enter if router.focused().is_none() => {
                match actions.default_response() {
                    Some(response) => self.activate(response),
                    None => Ok(false),
                }
            }
            DialogButtonsKey::Enter | DialogButtonsKey::Space => {
                let focused = self.button_for(router.focused());
                let activation = if key == DialogButtonsKey::Enter {
                    ActivationKey::Enter
                } else {
                    ActivationKey::Space
                };
                let input = router.key_activate(activation);
                self.finish_input(revision, focused, input)
            }
        }
    }

    fn finish_input(
        &self,
        revision: DialogResponseRevision,
        button: Option<Button>,
        input: InputOutcome,
    ) -> Result<bool, DialogButtonsError> {
        let clicked = matches!(input, InputOutcome::Activated(_));
        if let (true, Some(button)) = (clicked, button) {
            self.respond_after_click(revision, &button)?;
        }
        Ok(!matches!(input, InputOutcome::Ignored))
    }

    /// A clicked callback that replaced the layout or actions, disabled the button, destroyed
    /// the dialog or completed another response suppresses the obsolete response.
    fn respond_after_click(
        &self,
        revision: DialogResponseRevision,
        button: &Button,
    ) -> Result<(), DialogButtonsError> {
        if self.check(true).is_err() || button.widget().ensure_interactive().is_err() {
            return Ok(());
        }
        let (Some(response), Ok(dialog)) = (self.response_of(button), self.dialog()) else {
            return Ok(());
        };
        match dialog.respond_if_revision(response, revision) {
            Ok(()) | Err(DialogError::StaleRequest) => Ok(()),
            Err(error) => Err(DialogButtonsError::Dialog(error)),
        }
    }

    /// Paint captures of the current buttons in action order, without callbacks.
    pub fn capture_paint(&self) -> Result<Vec<WidgetPaintSnapshot>, DialogButtonsError> {
        self.check(false)?;
        let state = self.inner.state.borrow();
        state
            .children
            .iter()
            .map(|child| {
                WidgetPaintSnapshot::capture_button(&child.button, child.placement.bounds)
                    .map_err(DialogButtonsError::Paint)
            })
            .collect()
    }
}
