//! Module: hex_toolkit::input
//! Purpose: Route local pointer, activation and focused text input to weak widgets.
//! Created: 2026-10-05
//! Architecture: Caller bounds and explicit events drive local focus/capture and widget
//! activation. Concrete ancestry always gates targets; weak WidgetTree links add logical
//! ancestry. Selectable Labels share focused scalar selection without editable text.
//! Native input/focus is external.
//! Pointer focus gating derives from GTK3.24.52 gtkbutton.c multipress_pressed_cb,
//! GTK contributors, LGPL-2.0-or-later, independently translated for local routing.

use crate::check_button::{CheckButton, WeakCheckButton};
use crate::entry::{
    Entry as TextEntry, EntryClipboardKind, EntryCursorMovement, EntryDeleteType, EntryError,
    EntryMovementStep, WeakEntry,
};
use crate::geometry::PixelRect;
use crate::identity::OwnerId;
use crate::radio_button::{RadioButton, WeakRadioButton};
use crate::spin_button::{SpinButton, SpinButtonError, WeakSpinButton};
use crate::switch::{Switch, WeakSwitch};
use crate::widget::{
    Button, Label, LabelPolicyError, LabelSelectionAction, ToggleButton, WeakButton, WeakLabel,
    WeakToggleButton, WidgetState,
};
use crate::widget_layout::WidgetLayoutDirection;
use crate::widget_tree::{WeakWidgetTree, WidgetNodeId, WidgetTree};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ops::Bound::{Excluded, Unbounded};
use std::rc::Rc;

/// A nonreusable target handle valid only in its issuing router.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct InputTargetId {
    owner: OwnerId,
    sequence: u64,
}

/// Routing rejection, or the error of the widget operation the router dispatched.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InputError {
    UnknownTarget,
    UnavailableTarget,
    CaptureAlreadyActive,
    HierarchyMismatch,
    FocusChanged,
    NotTextTarget,
    Label(LabelPolicyError),
    Entry(EntryError),
    Spin(SpinButtonError),
}

/// Editing actions: Commit follows selection/overwrite policy; cursor and delete run Entry
/// hooks. Selectable Labels admit only Move, SelectAll and BufferEnds; no IME sessions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InputTextAction<'a> {
    Commit(&'a str),
    ToggleOverwrite,
    ToggleDirection,
    DeleteFromCursor {
        kind: EntryDeleteType,
        count: i32,
    },
    MoveCursor {
        step: EntryMovementStep,
        count: i32,
        extend_selection: bool,
        resolved_direction: WidgetLayoutDirection,
    },
    Backspace,
    DeleteForward,
    Move {
        movement: EntryCursorMovement,
        extend: bool,
    },
    SelectAll,
}

/// Registration-order focus traversal wraps and skips ineligible targets.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FocusDirection {
    Forward,
    Backward,
}

/// Supported explicit keyboard activation requests, without native keycodes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ActivationKey {
    Space,
    Enter,
}

/// Local capture/dispatch outcome; cancellation permanently ends the press.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InputOutcome {
    Ignored,
    Captured(InputTargetId),
    CaptureContinues(InputTargetId),
    Cancelled(InputTargetId),
    Activated(InputTargetId),
}

#[derive(Clone)]
enum Target {
    Label(WeakLabel),
    Spin(WeakSpinButton),
    Check(WeakCheckButton),
    Radio(WeakRadioButton),
    Switch(WeakSwitch),
    Entry(WeakEntry),
    Button(WeakButton),
    Toggle(WeakToggleButton),
}

/// A strong handle that keeps one widget alive across user callbacks.
enum LiveTarget {
    Label(Label),
    Spin(SpinButton),
    Check(CheckButton),
    Radio(RadioButton),
    Switch(Switch),
    Entry(TextEntry),
    Button(Button),
    Toggle(ToggleButton),
}

impl LiveTarget {
    fn widget(&self) -> WidgetState {
        match self {
            Self::Label(label) => label.widget().clone(),
            Self::Spin(spin) => spin.widget(),
            Self::Check(check) => check.widget(),
            Self::Radio(radio) => radio.widget(),
            Self::Switch(switch) => switch.widget(),
            Self::Entry(entry) => entry.widget(),
            Self::Button(button) => button.widget().clone(),
            Self::Toggle(toggle) => toggle.widget().clone(),
        }
    }

    fn eligible(&self) -> bool {
        self.widget().ensure_interactive().is_ok()
            && !matches!(self, Self::Label(label) if !label.selectable())
    }

    /// Returns whether an activation was dispatched; Spin activation counts even when it fails.
    fn activate(&self) -> bool {
        match self {
            Self::Label(_) => false,
            Self::Spin(spin) => {
                let _ = spin.activate();
                true
            }
            Self::Check(check) => check.activate().is_ok(),
            Self::Radio(radio) => radio.activate().is_ok(),
            Self::Switch(switch) => switch.activate().is_ok(),
            Self::Entry(entry) => entry.activate().is_ok(),
            Self::Button(button) => button.activate().is_ok(),
            Self::Toggle(toggle) => toggle.activate().is_ok(),
        }
    }

    fn entry(self) -> Result<TextEntry, InputError> {
        match self {
            Self::Entry(entry) => Ok(entry),
            Self::Spin(spin) => Ok(spin.entry()),
            _ => Err(InputError::NotTextTarget),
        }
    }
}

impl Target {
    fn upgrade(&self) -> Option<LiveTarget> {
        match self {
            Self::Label(weak) => weak.upgrade().map(LiveTarget::Label),
            Self::Spin(weak) => weak.upgrade().map(LiveTarget::Spin),
            Self::Check(weak) => weak.upgrade().map(LiveTarget::Check),
            Self::Radio(weak) => weak.upgrade().map(LiveTarget::Radio),
            Self::Switch(weak) => weak.upgrade().map(LiveTarget::Switch),
            Self::Entry(weak) => weak.upgrade().map(LiveTarget::Entry),
            Self::Button(weak) => weak.upgrade().map(LiveTarget::Button),
            Self::Toggle(weak) => weak.upgrade().map(LiveTarget::Toggle),
        }
    }
}

struct Entry {
    target: Target,
    bounds: PixelRect,
    hierarchy: Option<(WeakWidgetTree, WidgetNodeId)>,
}

impl Entry {
    fn eligible(&self) -> bool {
        self.target
            .upgrade()
            .is_some_and(|target| target.eligible())
            && self.hierarchy.as_ref().is_none_or(|(weak, node)| {
                weak.upgrade().is_some_and(|tree| {
                    tree.is_effectively_visible(*node) == Ok(true)
                        && tree.is_effectively_sensitive(*node) == Ok(true)
                })
            })
    }

    fn contains(&self, x: i64, y: i64) -> bool {
        let b = self.bounds;
        x >= b.x() && x < b.right() && y >= b.y() && y < b.bottom()
    }

    fn hit(&self, x: i64, y: i64) -> bool {
        self.contains(x, y) && self.eligible()
    }
}

struct State {
    next_sequence: u64,
    entries: BTreeMap<InputTargetId, Entry>,
    focus: Option<InputTargetId>,
    capture: Option<InputTargetId>,
}

impl State {
    /// Drop focus and capture whose targets died or became ineligible.
    fn sanitize(&mut self) {
        let entries = &self.entries;
        let eligible = |id: &InputTargetId| entries.get(id).is_some_and(Entry::eligible);
        self.focus = self.focus.filter(eligible);
        self.capture = self.capture.filter(eligible);
    }
}

/// Shared weak widget registry: destroyed targets cannot register; last registration wins
/// overlapping hits; focus wraps in registration order. Native keycodes are caller-owned.
#[derive(Clone)]
pub struct InputRouter {
    owner: OwnerId,
    state: Rc<RefCell<State>>,
}

impl Default for InputRouter {
    fn default() -> Self {
        Self::new()
    }
}

impl InputRouter {
    pub fn new() -> Self {
        Self {
            owner: OwnerId::new(),
            state: Rc::new(RefCell::new(State {
                next_sequence: 0,
                entries: BTreeMap::new(),
                focus: None,
                capture: None,
            })),
        }
    }

    /// Borrow the state after dropping stale focus and capture.
    fn state(&self) -> std::cell::RefMut<'_, State> {
        let mut state = self.state.borrow_mut();
        state.sanitize();
        state
    }

    fn register(&self, target: Target, bounds: PixelRect) -> Result<InputTargetId, InputError> {
        if target
            .upgrade()
            .is_none_or(|target| target.widget().is_destroyed())
        {
            return Err(InputError::UnavailableTarget);
        }
        let mut state = self.state();
        state.next_sequence += 1;
        let id = InputTargetId {
            owner: self.owner,
            sequence: state.next_sequence,
        };
        let hierarchy = None;
        state.entries.insert(
            id,
            Entry {
                target,
                bounds,
                hierarchy,
            },
        );
        Ok(id)
    }

    pub fn register_button(
        &self,
        button: &Button,
        bounds: PixelRect,
    ) -> Result<InputTargetId, InputError> {
        self.register(Target::Button(button.downgrade()), bounds)
    }

    pub fn register_toggle(
        &self,
        toggle: &ToggleButton,
        bounds: PixelRect,
    ) -> Result<InputTargetId, InputError> {
        self.register(Target::Toggle(toggle.downgrade()), bounds)
    }

    pub fn register_switch(
        &self,
        switch: &Switch,
        bounds: PixelRect,
    ) -> Result<InputTargetId, InputError> {
        self.register(Target::Switch(switch.downgrade()), bounds)
    }

    pub fn register_check(
        &self,
        check: &CheckButton,
        bounds: PixelRect,
    ) -> Result<InputTargetId, InputError> {
        self.register(Target::Check(check.downgrade()), bounds)
    }

    pub fn register_radio(
        &self,
        radio: &RadioButton,
        bounds: PixelRect,
    ) -> Result<InputTargetId, InputError> {
        self.register(Target::Radio(radio.downgrade()), bounds)
    }

    pub fn register_spin(
        &self,
        spin: &SpinButton,
        bounds: PixelRect,
    ) -> Result<InputTargetId, InputError> {
        self.register(Target::Spin(spin.downgrade()), bounds)
    }

    pub fn register_entry(
        &self,
        entry: &TextEntry,
        bounds: PixelRect,
    ) -> Result<InputTargetId, InputError> {
        self.register(Target::Entry(entry.downgrade()), bounds)
    }

    /// Only selectable Labels get local focus and scalar selection. Presses can focus but do
    /// not guess text positions or activate links.
    pub fn register_label(
        &self,
        label: &Label,
        bounds: PixelRect,
    ) -> Result<InputTargetId, InputError> {
        self.register(Target::Label(label.downgrade()), bounds)
    }

    /// Bind a target to its node in an owned hierarchy without retaining the tree; operations
    /// need visible, sensitive, live ancestors.
    pub fn attach_hierarchy(
        &self,
        id: InputTargetId,
        tree: &WidgetTree,
        node: WidgetNodeId,
    ) -> Result<(), InputError> {
        let snapshot = tree
            .snapshot(node)
            .map_err(|_| InputError::HierarchyMismatch)?;
        let mut state = self.state();
        let entry = state
            .entries
            .get_mut(&id)
            .ok_or(InputError::UnknownTarget)?;
        let live = entry
            .target
            .upgrade()
            .ok_or(InputError::UnavailableTarget)?;
        if !snapshot.widget.shares_state_with(&live.widget()) {
            return Err(InputError::HierarchyMismatch);
        }
        entry.hierarchy = Some((tree.downgrade(), node));
        state.sanitize();
        Ok(())
    }

    /// Remove optional logical ancestry; concrete parent eligibility still applies.
    pub fn detach_hierarchy(&self, id: InputTargetId) -> Result<(), InputError> {
        let mut state = self.state();
        state
            .entries
            .get_mut(&id)
            .ok_or(InputError::UnknownTarget)?
            .hierarchy = None;
        state.sanitize();
        Ok(())
    }

    /// Remove a target and clear its focus/capture. Foreign or removed IDs return false.
    pub fn unregister(&self, id: InputTargetId) -> bool {
        let mut state = self.state();
        let removed = state.entries.remove(&id).is_some();
        state.sanitize();
        removed
    }

    /// Replace bounds without changing hit-test or traversal order.
    pub fn set_bounds(&self, id: InputTargetId, bounds: PixelRect) -> Result<(), InputError> {
        self.state()
            .entries
            .get_mut(&id)
            .ok_or(InputError::UnknownTarget)?
            .bounds = bounds;
        Ok(())
    }

    pub fn hit_test(&self, x: i64, y: i64) -> Option<InputTargetId> {
        let state = self.state();
        state
            .entries
            .iter()
            .rev()
            .find(|(_, entry)| entry.hit(x, y))
            .map(|(id, _)| *id)
    }

    pub fn focused(&self) -> Option<InputTargetId> {
        self.state().focus
    }

    pub fn captured(&self) -> Option<InputTargetId> {
        self.state().capture
    }

    /// Request local focus, returning whether it changed. None clears focus.
    /// Unknown and ineligible target requests leave valid prior focus intact.
    pub fn set_focus(&self, target: Option<InputTargetId>) -> Result<bool, InputError> {
        let mut state = self.state();
        if let Some(id) = target {
            let entry = state.entries.get(&id).ok_or(InputError::UnknownTarget)?;
            if !entry.eligible() {
                return Err(InputError::UnavailableTarget);
            }
        }
        let changed = state.focus != target;
        state.focus = target;
        Ok(changed)
    }

    /// From no valid focus, forward chooses first and backward chooses last.
    pub fn focus_next(&self, direction: FocusDirection) -> Option<InputTargetId> {
        let mut state = self.state();
        let eligible = |(id, entry): (&InputTargetId, &Entry)| entry.eligible().then_some(*id);
        let entries = &state.entries;
        let next = match direction {
            FocusDirection::Forward => state
                .focus
                .and_then(|current| {
                    entries
                        .range((Excluded(current), Unbounded))
                        .find_map(eligible)
                })
                .or_else(|| entries.iter().find_map(eligible)),
            FocusDirection::Backward => state
                .focus
                .and_then(|current| {
                    entries
                        .range((Unbounded, Excluded(current)))
                        .rev()
                        .find_map(eligible)
                })
                .or_else(|| entries.iter().rev().find_map(eligible)),
        };
        state.focus = next;
        next
    }

    /// A repeated press during capture is rejected unchanged. GTK multipress focus policy applies
    /// to every registered base; it does not constrain explicit/tab focus.
    pub fn pointer_press(&self, x: i64, y: i64) -> Result<InputOutcome, InputError> {
        let mut state = self.state();
        if state.capture.is_some() {
            return Err(InputError::CaptureAlreadyActive);
        }
        let Some((id, entry)) = state
            .entries
            .iter()
            .rev()
            .find(|(_, entry)| entry.hit(x, y))
        else {
            return Ok(InputOutcome::Ignored);
        };
        let id = *id;
        let live = entry
            .target
            .upgrade()
            .ok_or(InputError::UnavailableTarget)?;
        let focus_on_click = live.widget().focus_on_click();
        state.capture = Some(id);
        if focus_on_click {
            state.focus = Some(id);
        }
        Ok(InputOutcome::Captured(id))
    }

    pub fn pointer_move(&self, x: i64, y: i64) -> InputOutcome {
        let mut state = self.state();
        let Some(id) = state.capture else {
            return InputOutcome::Ignored;
        };
        if state
            .entries
            .get(&id)
            .is_some_and(|entry| entry.contains(x, y))
        {
            InputOutcome::CaptureContinues(id)
        } else {
            state.capture = None;
            InputOutcome::Cancelled(id)
        }
    }

    pub fn pointer_release(&self, x: i64, y: i64) -> InputOutcome {
        let (id, target) = {
            let mut state = self.state();
            let Some(id) = state.capture.take() else {
                return InputOutcome::Ignored;
            };
            let Some(entry) = state.entries.get(&id) else {
                return InputOutcome::Ignored;
            };
            if !entry.contains(x, y) {
                return InputOutcome::Cancelled(id);
            }
            (id, entry.target.upgrade())
        };
        match target {
            Some(LiveTarget::Entry(_) | LiveTarget::Spin(_) | LiveTarget::Label(_)) | None => {
                InputOutcome::Ignored
            }
            Some(target) => self.activate(id, target),
        }
    }

    /// Activate the focused target; Space does not activate Entry or Spin.
    pub fn key_activate(&self, key: ActivationKey) -> InputOutcome {
        let (id, target) = {
            let state = self.state();
            let Some(id) = state.focus else {
                return InputOutcome::Ignored;
            };
            (
                id,
                state
                    .entries
                    .get(&id)
                    .and_then(|entry| entry.target.upgrade()),
            )
        };
        match target {
            Some(LiveTarget::Entry(_) | LiveTarget::Spin(_)) if key == ActivationKey::Space => {
                InputOutcome::Ignored
            }
            Some(target) => self.activate(id, target),
            None => InputOutcome::Ignored,
        }
    }

    /// Selected text of the exact focused selectable Label; no callbacks or mutation.
    pub fn label_copy(&self, expected: InputTargetId) -> Result<Option<String>, InputError> {
        let LiveTarget::Label(label) = self.focused_target(expected)? else {
            return Err(InputError::NotTextTarget);
        };
        label.selected_text().map_err(InputError::Label)
    }

    /// Run the copy or cut action of the exact focused Entry or Spin body.
    pub fn entry_clipboard(
        &self,
        expected: InputTargetId,
        kind: EntryClipboardKind,
    ) -> Result<(), InputError> {
        let entry = self.focused_target(expected)?.entry()?;
        let result = match kind {
            EntryClipboardKind::Copy => entry.copy_clipboard(),
            EntryClipboardKind::Cut => entry.cut_clipboard(),
        };
        self.state.borrow_mut().sanitize();
        result.map_err(InputError::Entry)
    }

    fn focused_target(&self, expected: InputTargetId) -> Result<LiveTarget, InputError> {
        let state = self.state();
        let entry = state
            .entries
            .get(&expected)
            .ok_or(InputError::UnknownTarget)?;
        if !entry.eligible() {
            return Err(InputError::UnavailableTarget);
        }
        if state.focus != Some(expected) {
            return Err(InputError::FocusChanged);
        }
        entry.target.upgrade().ok_or(InputError::UnavailableTarget)
    }

    /// Dispatch an editing action only to the exact expected focused registration; a strong
    /// handle survives reentrant removal. Spin commits apply its numeric filter.
    pub fn text_action(
        &self,
        expected: InputTargetId,
        action: InputTextAction<'_>,
    ) -> Result<(), InputError> {
        let result = match self.focused_target(expected)? {
            LiveTarget::Label(label) => {
                let action = label_selection_action(action).ok_or(InputError::NotTextTarget)?;
                label.selection_action(action).map_err(InputError::Label)
            }
            LiveTarget::Spin(spin) => match action {
                InputTextAction::Commit(text) => spin
                    .replace_selection(text)
                    .map(drop)
                    .map_err(InputError::Spin),
                _ => entry_text_action(&spin.entry(), action),
            },
            LiveTarget::Entry(entry) => entry_text_action(&entry, action),
            _ => Err(InputError::NotTextTarget),
        };
        self.state.borrow_mut().sanitize();
        result
    }

    fn activate(&self, id: InputTargetId, target: LiveTarget) -> InputOutcome {
        let activated = target.activate();
        self.state.borrow_mut().sanitize();
        if activated {
            InputOutcome::Activated(id)
        } else {
            InputOutcome::Ignored
        }
    }
}

fn label_selection_action(action: InputTextAction<'_>) -> Option<LabelSelectionAction> {
    match action {
        InputTextAction::SelectAll => Some(LabelSelectionAction::SelectAll),
        InputTextAction::Move { movement, extend } => Some(match movement {
            EntryCursorMovement::Backward => LabelSelectionAction::Move { count: -1, extend },
            EntryCursorMovement::Forward => LabelSelectionAction::Move { count: 1, extend },
            EntryCursorMovement::Start => LabelSelectionAction::Start { extend },
            EntryCursorMovement::End => LabelSelectionAction::End { extend },
        }),
        InputTextAction::MoveCursor {
            step: EntryMovementStep::BufferEnds,
            count,
            extend_selection: extend,
            ..
        } => Some(match count.signum() {
            -1 => LabelSelectionAction::Start { extend },
            1 => LabelSelectionAction::End { extend },
            _ => LabelSelectionAction::Move { count: 0, extend },
        }),
        _ => None,
    }
}

fn entry_text_action(entry: &TextEntry, action: InputTextAction<'_>) -> Result<(), InputError> {
    match action {
        InputTextAction::Commit(text) => entry.commit_text(text),
        InputTextAction::ToggleOverwrite => entry.toggle_overwrite(),
        InputTextAction::ToggleDirection => entry.toggle_direction(),
        InputTextAction::DeleteFromCursor { kind, count } => entry.delete_from_cursor(kind, count),
        InputTextAction::MoveCursor {
            step,
            count,
            extend_selection,
            resolved_direction,
        } => entry.move_cursor_action(step, count, extend_selection, resolved_direction),
        InputTextAction::Backspace => entry.backspace(),
        InputTextAction::DeleteForward => entry.delete_forward(),
        InputTextAction::Move { movement, extend } => entry.move_cursor(movement, extend),
        InputTextAction::SelectAll => entry.select_all(),
    }
    .map_err(InputError::Entry)
}
