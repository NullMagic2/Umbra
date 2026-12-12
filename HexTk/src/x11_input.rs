//! Module: hex_toolkit.x11_input
//! Purpose: Adapt explicit decoded X11 events into local input routing.
//! Created: 2026-10-05
//! Architecture: Explicit window tokens and caller coordinate/eligibility/key policy
//! feed per-window InputRouters with weak targets. Structural events remain separate
//! observations. Socket reads, native focus, key-symbol/IME inference and an automatic
//! event loop are outside this adapter.

#![deny(unsafe_code)]

use crate::check_button::CheckButton;
use crate::entry::{Entry, EntryClipboardKind, EntryMovementStep};
use crate::geometry::{GeometryError, PixelRect};
use crate::identity::OwnerId;
use crate::input::{
    ActivationKey, FocusDirection, InputError, InputOutcome, InputRouter, InputTargetId,
    InputTextAction,
};
use crate::radio_button::RadioButton;
use crate::scroll_event::{
    ScrollDirection, ScrollEvent, ScrollEventController, ScrollEventError, ScrollInput,
    WeakScrollEventController,
};
use crate::spin_button::SpinButton;
use crate::switch::Switch;
use crate::widget::{Button, Label, ToggleButton};
use crate::widget_layout::WidgetLayoutDirection;
use crate::widget_tree::{WidgetNodeId, WidgetTree};
use crate::x11::{
    X11Event, X11EventKind, X11InputEvent, X11InputKind, X11Window, X11WindowGeometry,
};
use crate::x11_keyboard::{
    X11CoreTextCommand, X11KeyReleaseDisposition, X11KeyboardError, X11KeyboardMapper,
    X11TextKeyboardMapper,
};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt;
use std::rc::Rc;

const CORE_WHEEL_UP: u8 = 4;
const CORE_WHEEL_DOWN: u8 = 5;
const CORE_WHEEL_LEFT: u8 = 6;
const CORE_WHEEL_RIGHT: u8 = 7;
const WHEEL_DIRECTION_COUNT: usize = 4;

/// Nonreusable adapter registration identity, distinct from an X11 resource ID.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct X11InputWindowId {
    owner: OwnerId,
    sequence: u64,
}

/// Nonreused adapter scroll admission, distinct from a pointer activation target.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct X11ScrollTargetId {
    owner: OwnerId,
    sequence: u64,
}

/// Core button-to-discrete-direction policy: None disables a direction, enabled numbers must be
/// nonzero, distinct and differ from the primary button. No device mapping is queried.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11WheelButtons {
    buttons: [Option<u8>; WHEEL_DIRECTION_COUNT],
}

impl Default for X11WheelButtons {
    fn default() -> Self {
        Self {
            buttons: [
                Some(CORE_WHEEL_UP),
                Some(CORE_WHEEL_DOWN),
                Some(CORE_WHEEL_LEFT),
                Some(CORE_WHEEL_RIGHT),
            ],
        }
    }
}

impl X11WheelButtons {
    /// Validate one explicit direction map. An all-disabled map is permitted.
    pub fn new(
        up: Option<u8>,
        down: Option<u8>,
        left: Option<u8>,
        right: Option<u8>,
    ) -> Result<Self, X11InputError> {
        let buttons = [up, down, left, right];
        for (index, button) in buttons.iter().enumerate() {
            if button.is_some_and(|button| button == 0)
                || button.is_some() && buttons[..index].contains(button)
            {
                return Err(X11InputError::InvalidWheelPolicy);
            }
        }
        Ok(Self { buttons })
    }

    /// Direction order is Up, Down, Left, Right; disabled entries remain None.
    pub const fn buttons(self) -> [Option<u8>; WHEEL_DIRECTION_COUNT] {
        self.buttons
    }

    fn direction(self, button: u8) -> Option<ScrollDirection> {
        self.buttons
            .iter()
            .zip([
                ScrollDirection::Up,
                ScrollDirection::Down,
                ScrollDirection::Left,
                ScrollDirection::Right,
            ])
            .find_map(|(candidate, direction)| (*candidate == Some(button)).then_some(direction))
    }

    fn conflicts(self, primary: u8) -> bool {
        self.buttons.contains(&Some(primary))
    }
}

/// Explicit policy for synthetic SendEvent input. Accepting it does not establish
/// a trusted sender; the caller selects this policy for its application.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum X11SyntheticInputPolicy {
    /// Ignore synthetic key/button/motion input before invoking the key mapper.
    #[default]
    Reject,
    /// Route synthetic input under the same local eligibility and coordinate checks.
    Accept,
}

/// Caller-owned native eligibility and physical coordinate metadata. Configure,
/// map/unmap and focus observations never guess or automatically update this data.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11WindowInputMetadata {
    /// Expected selected root ID. Zero is rejected; mismatched input roots are ignored.
    pub root: u32,
    /// Application-provided eligibility. Disabling clears local focus/capture.
    pub eligible: bool,
    /// Half-open event-window pixel bounds for accepting initial pointer presses.
    /// Motion/release outside these bounds cancel an existing local capture.
    pub event_bounds: PixelRect,
    /// Checked translation from event-window x into router physical coordinates.
    pub router_offset_x: i64,
    /// Checked translation from event-window y into router physical coordinates.
    pub router_offset_y: i64,
    /// Explicit button number that maps to the router's single primary button.
    /// Other buttons, including wheel buttons, remain unsupported.
    pub primary_button: u8,
    /// Application policy for synthetic key/button/motion messages.
    pub synthetic_input: X11SyntheticInputPolicy,
}

impl X11WindowInputMetadata {
    fn validate(self) -> Result<(), X11InputError> {
        if self.root == 0 || self.primary_button == 0 || self.event_bounds.is_empty() {
            return Err(X11InputError::InvalidMetadata);
        }
        for (start, end, offset) in [
            (
                self.event_bounds.x(),
                self.event_bounds.right(),
                self.router_offset_x,
            ),
            (
                self.event_bounds.y(),
                self.event_bounds.bottom(),
                self.router_offset_y,
            ),
        ] {
            start
                .checked_add(offset)
                .ok_or(X11InputError::CoordinateOverflow)?;
            end.checked_add(offset)
                .ok_or(X11InputError::CoordinateOverflow)?;
        }
        Ok(())
    }

    fn point(self, input: &X11InputEvent) -> Result<(i64, i64), X11InputError> {
        Ok((
            i64::from(input.x)
                .checked_add(self.router_offset_x)
                .ok_or(X11InputError::CoordinateOverflow)?,
            i64::from(input.y)
                .checked_add(self.router_offset_y)
                .ok_or(X11InputError::CoordinateOverflow)?,
        ))
    }
}

/// Caller-supplied mapping result for one raw key press or release; each action executes once.
/// Repeat, modifiers, layouts, release policy and text input stay with the caller.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11KeyAction {
    /// No local activation or focus traversal.
    Ignore,
    /// Explicit Space/Enter activation of the eligible locally focused widget.
    Activate(ActivationKey),
    /// Traverse this window's eligible bounded targets in registration order.
    Traverse(FocusDirection),
}

/// Adapter registration, metadata or supported router request failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11InputError {
    /// Adapter registration is foreign, removed or never existed.
    UnknownWindow,
    /// Caller source window does not equal the exact registered owner-scoped token.
    ForeignWindow,
    /// The exact owner-scoped window already has a registration in this adapter.
    DuplicateWindow,
    /// Scroll admission is foreign to this window or has been retired.
    UnknownScrollTarget,
    /// Wheel policy has zero/duplicate enabled buttons or overlaps primary capture.
    InvalidWheelPolicy,
    Scroll(ScrollEventError),
    /// A target is foreign to this registered window or was removed.
    UnknownTarget,
    /// Root/button/viewport metadata is invalid.
    InvalidMetadata,
    /// Translating native coordinates would overflow i64.
    CoordinateOverflow,
    Geometry(GeometryError),
    Router(InputError),
    /// The explicit keyboard mapper belongs to another native window/root.
    Keyboard(X11KeyboardError),
}

impl fmt::Display for X11InputError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "X11 input adapter failed: {self:?}")
    }
}

impl std::error::Error for X11InputError {}

/// Why an event was ignored without local activation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11InputIgnoreReason {
    /// Event resource ID did not match the registered source window.
    OtherWindow,
    /// Application-provided window eligibility is false.
    IneligibleWindow,
    /// Synthetic input was rejected by explicit policy.
    SyntheticInput,
    /// Event belongs to a different root/screen.
    OtherScreen,
    /// Initial pointer press is outside the provided event-window viewport.
    OutsideViewport,
    /// Button number does not match the configured primary button.
    UnsupportedButton,
    /// Caller key mapper returned Ignore.
    UnmappedKey,
    /// Message kind has no supported local routing or observation representation.
    UnsupportedEvent,
}

/// Local routing result or native observation for one sourced event.
#[derive(Debug, Eq, PartialEq)]
pub enum X11InputRoutingOutcome {
    /// Connection-wide mapping observation; the caller refreshes keyboard snapshots.
    MappingChanged(crate::x11::X11MappingChange),
    Routed(InputOutcome),
    /// Explicit caller key action traversed only this window's local target registry.
    Traversed(Option<InputTargetId>),
    /// Native focus notification with uninterpreted core detail and mode.
    Focus {
        focused: bool,
        detail: u8,
        mode: u8,
    },
    /// Expose observation; applications decide redraw/damage scheduling.
    Expose {
        rectangle: PixelRect,
        remaining: u16,
    },
    /// Configure observation; metadata, target bounds and renderer scale remain explicit.
    Configure {
        geometry: X11WindowGeometry,
        border_width: u16,
        override_redirect: bool,
    },
    /// Map observation, without automatically enabling input.
    Mapped {
        override_redirect: bool,
    },
    Unmapped {
        from_configure: bool,
    },
    /// Genuine destruction removes adapter registration; synthetic destruction does not.
    Destroyed {
        registration_removed: bool,
    },
    /// Close request; the timestamp is not an authenticated sender identity.
    CloseRequested {
        time_ms: u32,
    },
    /// Native focus offer; a zero timestamp is invalid and never becomes CurrentTime.
    TakeFocusRequested {
        time_ms: u32,
    },
    Ignored(X11InputIgnoreReason),
}

/// One supplied key event's text route, without activation or traversal fallthrough.
#[derive(Debug, Eq, PartialEq)]
pub enum X11TextRoutingOutcome {
    /// Router admission and widget edit result.
    Routed(Result<(), InputError>),
    Ignored(X11InputIgnoreReason),
    /// Only a press can produce committed text or editing commands here.
    NotKeyPress,
    /// Caller translation chose no text action.
    UnmappedKey,
}

/// One core-text route; no duplicate activation/traversal fallback is implied.
#[derive(Debug, Eq, PartialEq)]
pub enum X11CoreTextRoutingOutcome {
    /// Focused-widget editing result; select-all runs both GTK cursor stages.
    Edited(Result<(), InputError>),
    Ignored(X11InputIgnoreReason),
    /// Translation returned no command or an error.
    MappedWithoutCommand,
    /// Ordinary handling of a non-key event.
    Observation(X11InputRoutingOutcome),
}

/// One key text route kept with the complete original native event and the exact expected
/// registration it was checked against; the outcome never falls through to activation.
#[derive(Debug, Eq, PartialEq)]
pub struct X11TextRoutingReport {
    pub event: X11Event,
    pub expected: InputTargetId,
    pub outcome: X11TextRoutingOutcome,
}

/// One core-text route with the complete original event, the focus mapping ran against and the
/// mapper's own report (None when native gates refused first), beside the editing outcome.
#[derive(Debug, Eq, PartialEq)]
pub struct X11CoreTextRoutingReport {
    pub event: X11Event,
    pub focus: Option<InputTargetId>,
    pub mapping: Option<Result<Option<X11CoreTextCommand>, X11KeyboardError>>,
    pub outcome: X11CoreTextRoutingOutcome,
}

/// Owned-window TakeFocus metadata only (no focus taken): zero (CurrentTime) time is invalid;
/// sequence is the low request sequence for confirmation ordering; synthetic is SendEvent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11TakeFocusOffer {
    pub time_ms: u32,
    pub timestamp_valid: bool,
    pub sequence: Option<u16>,
    pub synthetic: bool,
}

/// One routed event with its complete original event; take_focus is set only when the outcome
/// is an offer addressed to the exact registered window.
#[derive(Debug, Eq, PartialEq)]
pub struct X11WmInputReport {
    pub event: X11Event,
    pub outcome: X11InputRoutingOutcome,
    pub take_focus: Option<X11TakeFocusOffer>,
}

/// Wheel events without a local scroll dispatch remain explicit observations.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11WheelIgnoreReason {
    /// Existing native source, synthetic, screen, eligibility or viewport gate.
    Input(X11InputIgnoreReason),
    /// This window has no explicit enabled wheel button policy.
    NoPolicy,
    /// Only a mapped ButtonPress dispatches a discrete step; releases never do.
    NotWheelPress,
    /// No live interactive weak scroll region covers the translated point.
    NoTarget,
}

#[derive(Debug)]
pub enum X11WheelRoutingOutcome {
    /// Chosen region and its controller result (true when an axis was enabled).
    Routed {
        target: X11ScrollTargetId,
        result: Result<bool, ScrollEventError>,
    },
    Ignored(X11WheelIgnoreReason),
}

/// One sourced event performs either ordinary pointer/key routing or a wheel step.
#[derive(Debug)]
pub enum X11PointerRoutingOutcome {
    Input(X11InputRoutingOutcome),
    Wheel(X11WheelRoutingOutcome),
}

struct ScrollTarget {
    controller: WeakScrollEventController,
    bounds: PixelRect,
}

struct Window {
    native: X11Window,
    metadata: X11WindowInputMetadata,
    router: InputRouter,
    targets: BTreeMap<InputTargetId, PixelRect>,
    scroll_targets: BTreeMap<X11ScrollTargetId, ScrollTarget>,
    wheel_buttons: Option<X11WheelButtons>,
}

#[derive(Clone)]
struct WindowView {
    native: X11Window,
    metadata: X11WindowInputMetadata,
    router: InputRouter,
    wheel_buttons: Option<X11WheelButtons>,
}

struct State {
    next_sequence: u64,
    windows: BTreeMap<X11InputWindowId, Window>,
}

struct Inner {
    owner: OwnerId,
    state: RefCell<State>,
}

/// Local-thread adapter with a weak-target router per owner-scoped window; IDs are never reused.
/// Pair raw messages with the right X11Window (tokens prove local identity, not authenticity).
#[derive(Clone)]
pub struct X11InputAdapter {
    inner: Rc<Inner>,
}

impl Default for X11InputAdapter {
    fn default() -> Self {
        Self::new()
    }
}

fn contains(bounds: PixelRect, x: i64, y: i64) -> bool {
    x >= bounds.x() && x < bounds.right() && y >= bounds.y() && y < bounds.bottom()
}

fn select_all_stage(count: i32) -> InputTextAction<'static> {
    InputTextAction::MoveCursor {
        step: EntryMovementStep::BufferEnds,
        count,
        extend_selection: count > 0,
        resolved_direction: WidgetLayoutDirection::LeftToRight,
    }
}

impl X11InputAdapter {
    pub fn new() -> Self {
        Self {
            inner: Rc::new(Inner {
                owner: OwnerId::new(),
                state: RefCell::new(State {
                    next_sequence: 0,
                    windows: BTreeMap::new(),
                }),
            }),
        }
    }

    fn next_id(&self) -> u64 {
        let mut state = self.inner.state.borrow_mut();
        state.next_sequence += 1;
        state.next_sequence
    }

    /// Register an exact window and validated metadata with an independent router.
    pub fn register_window(
        &self,
        window: X11Window,
        metadata: X11WindowInputMetadata,
    ) -> Result<X11InputWindowId, X11InputError> {
        metadata.validate()?;
        if self
            .inner
            .state
            .borrow()
            .windows
            .values()
            .any(|entry| entry.native == window)
        {
            return Err(X11InputError::DuplicateWindow);
        }
        let id = X11InputWindowId {
            owner: self.inner.owner,
            sequence: self.next_id(),
        };
        self.inner.state.borrow_mut().windows.insert(
            id,
            Window {
                native: window,
                metadata,
                router: InputRouter::new(),
                targets: BTreeMap::new(),
                scroll_targets: BTreeMap::new(),
                wheel_buttons: None,
            },
        );
        Ok(id)
    }

    fn with_window<R>(
        &self,
        id: X11InputWindowId,
        f: impl FnOnce(&mut Window) -> Result<R, X11InputError>,
    ) -> Result<R, X11InputError> {
        let mut state = self.inner.state.borrow_mut();
        f(state
            .windows
            .get_mut(&id)
            .ok_or(X11InputError::UnknownWindow)?)
    }

    // Copies small metadata and shared router ownership; the target registry is not copied.
    fn snapshot(&self, id: X11InputWindowId) -> Result<WindowView, X11InputError> {
        self.with_window(id, |window| {
            Ok(WindowView {
                native: window.native,
                metadata: window.metadata,
                router: window.router.clone(),
                wheel_buttons: window.wheel_buttons,
            })
        })
    }

    fn sourced(
        &self,
        id: X11InputWindowId,
        source: X11Window,
    ) -> Result<WindowView, X11InputError> {
        let window = self.snapshot(id)?;
        if window.native != source {
            return Err(X11InputError::ForeignWindow);
        }
        Ok(window)
    }

    fn has_target(&self, id: X11InputWindowId, target: InputTargetId) -> bool {
        self.inner
            .state
            .borrow()
            .windows
            .get(&id)
            .is_some_and(|window| window.targets.contains_key(&target))
    }

    // Native token, eligibility and registration gates for text and clipboard dispatch.
    fn text_router(
        &self,
        id: X11InputWindowId,
        source: X11Window,
        expected: InputTargetId,
    ) -> Result<InputRouter, X11InputError> {
        let window = self.sourced(id, source)?;
        if !window.metadata.eligible {
            return Err(X11InputError::Router(InputError::UnavailableTarget));
        }
        if !self.has_target(id, expected) {
            return Err(X11InputError::UnknownTarget);
        }
        Ok(window.router)
    }

    /// Remove the exact mapping and its local target registrations, without
    /// destroying widgets or the server window. Foreign/removed IDs return false.
    pub fn remove_window(&self, id: X11InputWindowId) -> bool {
        let Some(removed) = self.inner.state.borrow_mut().windows.remove(&id) else {
            return false;
        };
        if let Some(bounds) = removed
            .router
            .captured()
            .and_then(|t| removed.targets.get(&t))
        {
            // The right edge is outside the half-open bounds: cancels capture without activation.
            removed.router.pointer_move(bounds.right(), bounds.y());
        }
        let _ = removed.router.set_focus(None);
        for target in removed.targets.keys() {
            removed.router.unregister(*target);
        }
        true
    }

    /// Replaces validated metadata; changed metadata cancels any local press before a later release
    /// can reinterpret it. Disabling also clears local focus; enabling requests no native focus.
    pub fn set_metadata(
        &self,
        id: X11InputWindowId,
        metadata: X11WindowInputMetadata,
    ) -> Result<(), X11InputError> {
        metadata.validate()?;
        let (router, changed) = self.with_window(id, |window| {
            if window
                .wheel_buttons
                .is_some_and(|buttons| buttons.conflicts(metadata.primary_button))
            {
                return Err(X11InputError::InvalidWheelPolicy);
            }
            let changed = window.metadata != metadata;
            window.metadata = metadata;
            Ok((window.router.clone(), changed))
        })?;
        if changed {
            self.cancel_local_capture(id)?;
        }
        if !metadata.eligible {
            let _ = router.set_focus(None);
        }
        Ok(())
    }

    /// Enables wheel interpretation or disables it with None; the capture button must stay
    /// distinct. Returns whether the policy changed; later presses use the new policy.
    pub fn set_wheel_buttons(
        &self,
        id: X11InputWindowId,
        buttons: Option<X11WheelButtons>,
    ) -> Result<bool, X11InputError> {
        self.with_window(id, |window| {
            if buttons.is_some_and(|buttons| buttons.conflicts(window.metadata.primary_button)) {
                return Err(X11InputError::InvalidWheelPolicy);
            }
            Ok(std::mem::replace(&mut window.wheel_buttons, buttons) != buttons)
        })
    }

    /// Retains a weak scroll controller over caller physical bounds; the most recently admitted
    /// eligible overlapping region wins, without bubbling. Dead slots need explicit removal.
    pub fn register_scroll(
        &self,
        id: X11InputWindowId,
        controller: &ScrollEventController,
        bounds: PixelRect,
    ) -> Result<X11ScrollTargetId, X11InputError> {
        let widget = controller
            .widget()
            .ok_or(X11InputError::Scroll(ScrollEventError::TargetDropped))?;
        if widget.is_destroyed() {
            return Err(X11InputError::Scroll(ScrollEventError::Widget(
                crate::widget::WidgetError::Destroyed,
            )));
        }
        self.snapshot(id)?;
        let target = X11ScrollTargetId {
            owner: self.inner.owner,
            sequence: self.next_id(),
        };
        let scroll = ScrollTarget {
            controller: controller.downgrade(),
            bounds,
        };
        self.with_window(id, |window| {
            Ok(window.scroll_targets.insert(target, scroll))
        })?;
        Ok(target)
    }

    /// Retire only this window's scroll region, without resetting the caller-owned controller.
    pub fn unregister_scroll(
        &self,
        id: X11InputWindowId,
        target: X11ScrollTargetId,
    ) -> Result<bool, X11InputError> {
        self.with_window(id, |window| {
            Ok(window.scroll_targets.remove(&target).is_some())
        })
    }

    /// Change the region used for subsequent presses. Empty bounds are unpickable.
    pub fn set_scroll_bounds(
        &self,
        id: X11InputWindowId,
        target: X11ScrollTargetId,
        bounds: PixelRect,
    ) -> Result<(), X11InputError> {
        self.with_window(id, |window| {
            let target = window
                .scroll_targets
                .get_mut(&target)
                .ok_or(X11InputError::UnknownScrollTarget)?;
            target.bounds = bounds;
            Ok(())
        })
    }

    /// Dispatches one mapped core ButtonPress to the topmost eligible weak scroll region; a release
    /// never emits a second step. No smooth-device inference or Adjustment mutation.
    pub fn route_wheel_event(
        &self,
        id: X11InputWindowId,
        source: X11Window,
        event: &X11Event,
        timestamp_ns: u64,
    ) -> Result<X11WheelRoutingOutcome, X11InputError> {
        let window = self.sourced(id, source)?;
        let ignored = |reason| Ok(X11WheelRoutingOutcome::Ignored(reason));
        let X11EventKind::Input(input) = &event.kind else {
            return ignored(X11WheelIgnoreReason::NotWheelPress);
        };
        if let Some(reason) = Self::input_gate(&window, source, event.synthetic, input) {
            return ignored(X11WheelIgnoreReason::Input(reason));
        }
        let Some(buttons) = window.wheel_buttons else {
            return ignored(X11WheelIgnoreReason::NoPolicy);
        };
        let Some(direction) = buttons.direction(input.detail) else {
            return ignored(X11WheelIgnoreReason::NotWheelPress);
        };
        if input.kind != X11InputKind::ButtonPress {
            return ignored(X11WheelIgnoreReason::NotWheelPress);
        }
        if !contains(
            window.metadata.event_bounds,
            i64::from(input.x),
            i64::from(input.y),
        ) {
            return ignored(X11WheelIgnoreReason::Input(
                X11InputIgnoreReason::OutsideViewport,
            ));
        }
        let (x, y) = window.metadata.point(input)?;
        let selected = self.with_window(id, |window| {
            Ok(window.scroll_targets.iter().rev().find_map(|(id, target)| {
                if !contains(target.bounds, x, y) {
                    return None;
                }
                let controller = target.controller.upgrade()?;
                controller.widget()?.ensure_interactive().ok()?;
                Some((*id, controller))
            }))
        })?;
        let Some((target, controller)) = selected else {
            return ignored(X11WheelIgnoreReason::NoTarget);
        };
        let result = controller.handle(ScrollEvent {
            input: ScrollInput::Discrete(direction),
            timestamp_ns,
        });
        Ok(X11WheelRoutingOutcome::Routed { target, result })
    }

    /// Interprets wheel presses/releases separately and routes all other events through the
    /// adapter once; no wheel policy is enabled by construction (see X11WheelButtons::default).
    pub fn route_with_wheel(
        &self,
        id: X11InputWindowId,
        source: X11Window,
        event: &X11Event,
        timestamp_ns: u64,
        map_key: impl FnOnce(&X11InputEvent) -> X11KeyAction,
    ) -> Result<X11PointerRoutingOutcome, X11InputError> {
        let window = self.sourced(id, source)?;
        let wheel = matches!(&event.kind, X11EventKind::Input(input)
            if matches!(input.kind, X11InputKind::ButtonPress | X11InputKind::ButtonRelease)
                && window.wheel_buttons.is_some_and(|buttons| buttons.direction(input.detail).is_some()));
        if wheel {
            self.route_wheel_event(id, source, event, timestamp_ns)
                .map(X11PointerRoutingOutcome::Wheel)
        } else {
            self.route_event(id, source, event, map_key)
                .map(X11PointerRoutingOutcome::Input)
        }
    }

    fn register(
        &self,
        id: X11InputWindowId,
        bounds: PixelRect,
        register: impl FnOnce(&InputRouter) -> Result<InputTargetId, InputError>,
    ) -> Result<InputTargetId, X11InputError> {
        self.with_window(id, |window| {
            // Router registration APIs are callback-free.
            let target = register(&window.router).map_err(X11InputError::Router)?;
            window.targets.insert(target, bounds);
            Ok(target)
        })
    }

    /// Register a weak button target with bounds in translated router physical pixels.
    pub fn register_button(
        &self,
        id: X11InputWindowId,
        button: &Button,
        bounds: PixelRect,
    ) -> Result<InputTargetId, X11InputError> {
        self.register(id, bounds, |router| router.register_button(button, bounds))
    }

    pub fn register_toggle(
        &self,
        id: X11InputWindowId,
        toggle: &ToggleButton,
        bounds: PixelRect,
    ) -> Result<InputTargetId, X11InputError> {
        self.register(id, bounds, |router| router.register_toggle(toggle, bounds))
    }

    /// Register a selectable Label for scalar selection actions and copy; pointer routing
    /// provides focus, not text picking.
    pub fn register_label(
        &self,
        id: X11InputWindowId,
        label: &Label,
        bounds: PixelRect,
    ) -> Result<InputTargetId, X11InputError> {
        self.register(id, bounds, |router| router.register_label(label, bounds))
    }

    /// Register an entry. Pointer release/Space do not activate entries; Enter can.
    pub fn register_entry(
        &self,
        id: X11InputWindowId,
        entry: &Entry,
        bounds: PixelRect,
    ) -> Result<InputTargetId, X11InputError> {
        self.register(id, bounds, |router| router.register_entry(entry, bounds))
    }

    pub fn register_switch(
        &self,
        id: X11InputWindowId,
        switch: &Switch,
        bounds: PixelRect,
    ) -> Result<InputTargetId, X11InputError> {
        self.register(id, bounds, |router| router.register_switch(switch, bounds))
    }

    pub fn register_check(
        &self,
        id: X11InputWindowId,
        check: &CheckButton,
        bounds: PixelRect,
    ) -> Result<InputTargetId, X11InputError> {
        self.register(id, bounds, |router| router.register_check(check, bounds))
    }

    /// Register a radio button; routed activation uses its actual exclusive group.
    pub fn register_radio(
        &self,
        id: X11InputWindowId,
        radio: &RadioButton,
        bounds: PixelRect,
    ) -> Result<InputTargetId, X11InputError> {
        self.register(id, bounds, |router| router.register_radio(radio, bounds))
    }

    /// Register a numeric entry; pointer release and Space do not activate it.
    pub fn register_spin(
        &self,
        id: X11InputWindowId,
        spin: &SpinButton,
        bounds: PixelRect,
    ) -> Result<InputTargetId, X11InputError> {
        self.register(id, bounds, |router| router.register_spin(spin, bounds))
    }

    fn target_router(
        &self,
        id: X11InputWindowId,
        target: InputTargetId,
    ) -> Result<InputRouter, X11InputError> {
        let router = self.snapshot(id)?.router;
        if !self.has_target(id, target) {
            return Err(X11InputError::UnknownTarget);
        }
        Ok(router)
    }

    /// Attaches logical ancestry to a target in this window without retaining the tree or changing
    /// focus; a foreign node or one owning another widget leaves prior ancestry unchanged.
    pub fn attach_hierarchy(
        &self,
        id: X11InputWindowId,
        target: InputTargetId,
        tree: &WidgetTree,
        node: WidgetNodeId,
    ) -> Result<(), X11InputError> {
        self.target_router(id, target)?
            .attach_hierarchy(target, tree, node)
            .map_err(X11InputError::Router)
    }

    pub fn detach_hierarchy(
        &self,
        id: X11InputWindowId,
        target: InputTargetId,
    ) -> Result<(), X11InputError> {
        self.target_router(id, target)?
            .detach_hierarchy(target)
            .map_err(X11InputError::Router)
    }

    /// Remove an exact local target, clearing its local focus/capture through InputRouter.
    pub fn unregister_target(
        &self,
        id: X11InputWindowId,
        target: InputTargetId,
    ) -> Result<bool, X11InputError> {
        self.with_window(id, |window| {
            let removed = window.targets.remove(&target).is_some();
            if removed {
                window.router.unregister(target);
            }
            Ok(removed)
        })
    }

    /// Replace owned target bounds without changing routing order or native geometry.
    pub fn set_target_bounds(
        &self,
        id: X11InputWindowId,
        target: InputTargetId,
        bounds: PixelRect,
    ) -> Result<(), X11InputError> {
        self.with_window(id, |window| {
            let current = window
                .targets
                .get_mut(&target)
                .ok_or(X11InputError::UnknownTarget)?;
            window
                .router
                .set_bounds(target, bounds)
                .map_err(X11InputError::Router)?;
            *current = bounds;
            Ok(())
        })
    }

    /// Explicitly change local focus on a target owned by this window; native focus
    /// is untouched. Ineligible windows reject nonempty focus requests.
    pub fn set_local_focus(
        &self,
        id: X11InputWindowId,
        target: Option<InputTargetId>,
    ) -> Result<bool, X11InputError> {
        let window = self.snapshot(id)?;
        if let Some(target) = target {
            if !self.has_target(id, target) {
                return Err(X11InputError::UnknownTarget);
            }
            if !window.metadata.eligible {
                return Err(X11InputError::Router(InputError::UnavailableTarget));
            }
        }
        window
            .router
            .set_focus(target)
            .map_err(X11InputError::Router)
    }

    pub fn focused(&self, id: X11InputWindowId) -> Result<Option<InputTargetId>, X11InputError> {
        Ok(self.snapshot(id)?.router.focused())
    }

    /// Local primary capture, without issuing a native grab.
    pub fn captured(&self, id: X11InputWindowId) -> Result<Option<InputTargetId>, X11InputError> {
        Ok(self.snapshot(id)?.router.captured())
    }

    /// Selected text of the focused Label under native-window, eligibility and registration
    /// gates; clipboard ownership stays a caller decision.
    pub fn label_copy(
        &self,
        id: X11InputWindowId,
        source: X11Window,
        expected: InputTargetId,
    ) -> Result<Option<String>, X11InputError> {
        self.text_router(id, source, expected)?
            .label_copy(expected)
            .map_err(X11InputError::Router)
    }

    /// Routes one local Entry/Spin copy or cut through native and focus gates; no native
    /// clipboard claim is made.
    pub fn entry_clipboard(
        &self,
        id: X11InputWindowId,
        source: X11Window,
        expected: InputTargetId,
        kind: EntryClipboardKind,
    ) -> Result<(), X11InputError> {
        self.text_router(id, source, expected)?
            .entry_clipboard(expected, kind)
            .map_err(X11InputError::Router)
    }

    /// Dispatches a trusted UTF-8 commit or editing intent through the focused Entry/SpinButton or
    /// Label, gated by native token, registration, eligibility and focus. Caller owns IME preedit.
    pub fn text_action(
        &self,
        id: X11InputWindowId,
        source: X11Window,
        expected: InputTargetId,
        action: InputTextAction<'_>,
    ) -> Result<(), X11InputError> {
        self.text_router(id, source, expected)?
            .text_action(expected, action)
            .map_err(X11InputError::Router)
    }

    // Gates rechecked after caller mapping, which may reenter the adapter.
    fn dispatch_text(
        &self,
        id: X11InputWindowId,
        source: X11Window,
        synthetic: bool,
        input: &X11InputEvent,
        expected: InputTargetId,
        actions: &[InputTextAction<'_>],
    ) -> Result<Result<(), InputError>, X11InputIgnoreReason> {
        let current = self
            .snapshot(id)
            .map_err(|_| X11InputIgnoreReason::OtherWindow)?;
        if let Some(reason) = Self::input_gate(&current, source, synthetic, input) {
            return Err(reason);
        }
        if !self.has_target(id, expected) {
            return Ok(Err(InputError::UnknownTarget));
        }
        Ok(actions
            .iter()
            .try_for_each(|action| current.router.text_action(expected, *action)))
    }

    /// Translates one gated native KeyPress into one editing action; mapping may reenter, so
    /// gates are rechecked. Releases never activate.
    pub fn route_key_text<'a>(
        &self,
        id: X11InputWindowId,
        source: X11Window,
        event: &X11Event,
        expected: InputTargetId,
        map_key: impl FnOnce(&X11InputEvent) -> Option<InputTextAction<'a>>,
    ) -> Result<X11TextRoutingOutcome, X11InputError> {
        let window = self.sourced(id, source)?;
        let X11EventKind::Input(input) = &event.kind else {
            return Ok(X11TextRoutingOutcome::NotKeyPress);
        };
        if let Some(reason) = Self::input_gate(&window, source, event.synthetic, input) {
            return Ok(X11TextRoutingOutcome::Ignored(reason));
        }
        if input.kind != X11InputKind::KeyPress {
            return Ok(X11TextRoutingOutcome::NotKeyPress);
        }
        if !self.has_target(id, expected) {
            return Err(X11InputError::UnknownTarget);
        }
        // Stale focus never invokes caller translation.
        if window.router.focused() != Some(expected) {
            return Ok(X11TextRoutingOutcome::Routed(Err(InputError::FocusChanged)));
        }
        let Some(action) = map_key(input) else {
            return Ok(X11TextRoutingOutcome::UnmappedKey);
        };
        Ok(
            match self.dispatch_text(id, source, event.synthetic, input, expected, &[action]) {
                Ok(result) => X11TextRoutingOutcome::Routed(result),
                Err(reason) => X11TextRoutingOutcome::Ignored(reason),
            },
        )
    }

    /// route_key_text retaining the original event and expected registration beside the result.
    pub fn route_key_text_report<'a>(
        &self,
        id: X11InputWindowId,
        source: X11Window,
        event: &X11Event,
        expected: InputTargetId,
        map_key: impl FnOnce(&X11InputEvent) -> Option<InputTextAction<'a>>,
    ) -> Result<X11TextRoutingReport, X11InputError> {
        let outcome = self.route_key_text(id, source, event, expected, map_key)?;
        Ok(X11TextRoutingReport {
            event: event.clone(),
            expected,
            outcome,
        })
    }

    /// Cancels this window's local capture through an outside bounds move; local focus remains and
    /// no native grab/release is issued.
    pub fn cancel_local_capture(
        &self,
        id: X11InputWindowId,
    ) -> Result<Option<InputTargetId>, X11InputError> {
        let window = self.snapshot(id)?;
        let Some(target) = window.router.captured() else {
            return Ok(None);
        };
        let bounds = self.with_window(id, |window| {
            window
                .targets
                .get(&target)
                .copied()
                .ok_or(X11InputError::UnknownTarget)
        })?;
        window.router.pointer_move(bounds.right(), bounds.y());
        Ok(Some(target))
    }

    // Ineligibility, genuine focus loss, unmap, destruction and mapping changes retire held keys.
    fn retire_keys(
        window: &WindowView,
        source: X11Window,
        event: &X11Event,
        mapper: &mut X11KeyboardMapper,
    ) -> Result<(), X11InputError> {
        if mapper.window() != source || mapper.root() != window.metadata.root {
            return Err(X11InputError::Keyboard(X11KeyboardError::ForeignWindow));
        }
        if !window.metadata.eligible {
            mapper.reset_pressed();
        }
        if event.synthetic {
            return Ok(());
        }
        match &event.kind {
            X11EventKind::MappingChanged(change) => {
                mapper
                    .mapping_changed(source, change)
                    .map_err(X11InputError::Keyboard)?;
            }
            X11EventKind::Focus {
                window,
                focused: false,
                ..
            }
            | X11EventKind::Unmap { window, .. }
            | X11EventKind::Destroy { window, .. }
                if *window == source.id() =>
            {
                mapper.reset_pressed();
            }
            _ => {}
        }
        Ok(())
    }

    /// Routes through a window/root keyboard mapper and the local router; a mapper error routes
    /// as an ignored key. No XKB, text/IME or keymap refresh.
    pub fn route_with_keyboard(
        &self,
        id: X11InputWindowId,
        source: X11Window,
        event: &X11Event,
        mapper: &mut X11KeyboardMapper,
        release: X11KeyReleaseDisposition,
    ) -> Result<X11InputRoutingOutcome, X11InputError> {
        let window = self.sourced(id, source)?;
        Self::retire_keys(&window, source, event, mapper)?;
        self.route_event(id, source, event, |input| {
            mapper
                .map_event(source, input, window.router.focused(), release)
                .unwrap_or(X11KeyAction::Ignore)
        })
    }

    /// Translates core Unicode text and scalar editing into the focused Entry/SpinButton;
    /// native input gates precede mapper mutation. Native focus is never synthesized.
    pub fn route_with_text_keyboard(
        &self,
        id: X11InputWindowId,
        source: X11Window,
        event: &X11Event,
        mapper: &mut X11TextKeyboardMapper,
        release: X11KeyReleaseDisposition,
    ) -> Result<X11CoreTextRoutingOutcome, X11InputError> {
        self.route_with_text_keyboard_report(id, source, event, mapper, release)
            .map(|report| report.outcome)
    }

    /// route_with_text_keyboard retaining the original event, the mapped focus and the mapper's
    /// report beside the editing outcome; held-key retirement is unchanged.
    pub fn route_with_text_keyboard_report(
        &self,
        id: X11InputWindowId,
        source: X11Window,
        event: &X11Event,
        mapper: &mut X11TextKeyboardMapper,
        release: X11KeyReleaseDisposition,
    ) -> Result<X11CoreTextRoutingReport, X11InputError> {
        let report = |focus, mapping, outcome| X11CoreTextRoutingReport {
            event: event.clone(),
            focus,
            mapping,
            outcome,
        };
        let window = self.sourced(id, source)?;
        Self::retire_keys(&window, source, event, mapper.core_mut())?;
        let input = match &event.kind {
            X11EventKind::Input(input)
                if matches!(
                    input.kind,
                    X11InputKind::KeyPress | X11InputKind::KeyRelease
                ) =>
            {
                input
            }
            _ => {
                let outcome = self.route_event(id, source, event, |_| X11KeyAction::Ignore)?;
                let outcome = X11CoreTextRoutingOutcome::Observation(outcome);
                return Ok(report(None, None, outcome));
            }
        };
        if let Some(reason) = Self::input_gate(&window, source, event.synthetic, input) {
            return Ok(report(
                None,
                None,
                X11CoreTextRoutingOutcome::Ignored(reason),
            ));
        }
        let focus = window.router.focused();
        let mapping = mapper.map_event(source, input, focus, release);
        let command = mapping.ok().flatten();
        let (Some(expected), Some(command)) = (focus, command) else {
            let outcome = X11CoreTextRoutingOutcome::MappedWithoutCommand;
            return Ok(report(focus, Some(mapping), outcome));
        };
        let mut bytes = [0; char::MAX.len_utf8()];
        let action = match command {
            X11CoreTextCommand::SelectAll => select_all_stage(-1),
            X11CoreTextCommand::Character(character) => {
                InputTextAction::Commit(character.encode_utf8(&mut bytes))
            }
            X11CoreTextCommand::ToggleOverwrite => InputTextAction::ToggleOverwrite,
            X11CoreTextCommand::ToggleDirection => InputTextAction::ToggleDirection,
            X11CoreTextCommand::Backspace => InputTextAction::Backspace,
            X11CoreTextCommand::DeleteForward => InputTextAction::DeleteForward,
            X11CoreTextCommand::Move { movement, extend } => {
                InputTextAction::Move { movement, extend }
            }
        };
        // GTK Entry select-all moves to the buffer start, then extends to the end.
        let end = [action, select_all_stage(1)];
        let actions = if command == X11CoreTextCommand::SelectAll {
            &end[..]
        } else {
            &end[..1]
        };
        let outcome =
            match self.dispatch_text(id, source, event.synthetic, input, expected, actions) {
                Ok(result) => X11CoreTextRoutingOutcome::Edited(result),
                Err(reason) => X11CoreTextRoutingOutcome::Ignored(reason),
            };
        Ok(report(focus, Some(mapping), outcome))
    }

    /// route_event retaining the original event; a TakeFocus offer for the exact registered
    /// window also yields its timestamp validity, sequence and synthetic metadata.
    pub fn route_event_report(
        &self,
        id: X11InputWindowId,
        source: X11Window,
        event: &X11Event,
        map_key: impl FnOnce(&X11InputEvent) -> X11KeyAction,
    ) -> Result<X11WmInputReport, X11InputError> {
        let outcome = self.route_event(id, source, event, map_key)?;
        let take_focus = match outcome {
            X11InputRoutingOutcome::TakeFocusRequested { time_ms } => Some(X11TakeFocusOffer {
                time_ms,
                timestamp_valid: time_ms != 0,
                sequence: event.sequence,
                synthetic: event.synthetic,
            }),
            _ => None,
        };
        Ok(X11WmInputReport {
            event: event.clone(),
            outcome,
            take_focus,
        })
    }

    /// Routes one sourced message; key mapping runs only for accepted raw key input and can
    /// reenter, so registration and eligibility are rechecked. Each action executes once.
    pub fn route_event(
        &self,
        id: X11InputWindowId,
        source: X11Window,
        event: &X11Event,
        map_key: impl FnOnce(&X11InputEvent) -> X11KeyAction,
    ) -> Result<X11InputRoutingOutcome, X11InputError> {
        self.sourced(id, source)?;
        let ours = |window: u32| window == source.id();
        Ok(match &event.kind {
            X11EventKind::MappingChanged(change) => X11InputRoutingOutcome::MappingChanged(*change),
            X11EventKind::Input(input) => {
                self.route_input(id, source, event.synthetic, input, map_key)?
            }
            X11EventKind::Focus {
                window,
                focused,
                detail,
                mode,
            } if ours(*window) => X11InputRoutingOutcome::Focus {
                focused: *focused,
                detail: *detail,
                mode: *mode,
            },
            X11EventKind::Expose {
                window,
                x,
                y,
                width,
                height,
                remaining,
            } if ours(*window) => X11InputRoutingOutcome::Expose {
                rectangle: PixelRect::new(
                    i64::from(*x),
                    i64::from(*y),
                    u32::from(*width),
                    u32::from(*height),
                )
                .map_err(X11InputError::Geometry)?,
                remaining: *remaining,
            },
            X11EventKind::Configure {
                window,
                geometry,
                border_width,
                override_redirect,
                ..
            } if ours(*window) => X11InputRoutingOutcome::Configure {
                geometry: *geometry,
                border_width: *border_width,
                override_redirect: *override_redirect,
            },
            X11EventKind::Map {
                window,
                override_redirect,
                ..
            } if ours(*window) => X11InputRoutingOutcome::Mapped {
                override_redirect: *override_redirect,
            },
            X11EventKind::Unmap {
                window,
                from_configure,
                ..
            } if ours(*window) => X11InputRoutingOutcome::Unmapped {
                from_configure: *from_configure,
            },
            X11EventKind::Destroy { window, .. } if ours(*window) => {
                X11InputRoutingOutcome::Destroyed {
                    registration_removed: !event.synthetic && self.remove_window(id),
                }
            }
            X11EventKind::CloseRequested { window, time_ms } if *window == source => {
                X11InputRoutingOutcome::CloseRequested { time_ms: *time_ms }
            }
            X11EventKind::TakeFocusRequested { window, time_ms } if *window == source => {
                X11InputRoutingOutcome::TakeFocusRequested { time_ms: *time_ms }
            }
            X11EventKind::Focus { .. }
            | X11EventKind::Expose { .. }
            | X11EventKind::Configure { .. }
            | X11EventKind::Map { .. }
            | X11EventKind::Unmap { .. }
            | X11EventKind::Destroy { .. }
            | X11EventKind::CloseRequested { .. }
            | X11EventKind::TakeFocusRequested { .. } => {
                X11InputRoutingOutcome::Ignored(X11InputIgnoreReason::OtherWindow)
            }
            _ => X11InputRoutingOutcome::Ignored(X11InputIgnoreReason::UnsupportedEvent),
        })
    }

    fn input_gate(
        window: &WindowView,
        source: X11Window,
        synthetic: bool,
        input: &X11InputEvent,
    ) -> Option<X11InputIgnoreReason> {
        if window.native != source || input.window != source.id() {
            return Some(X11InputIgnoreReason::OtherWindow);
        }
        if !window.metadata.eligible {
            return Some(X11InputIgnoreReason::IneligibleWindow);
        }
        if synthetic && window.metadata.synthetic_input == X11SyntheticInputPolicy::Reject {
            return Some(X11InputIgnoreReason::SyntheticInput);
        }
        if !input.same_screen || input.root != window.metadata.root {
            return Some(X11InputIgnoreReason::OtherScreen);
        }
        None
    }

    fn route_input(
        &self,
        id: X11InputWindowId,
        source: X11Window,
        synthetic: bool,
        input: &X11InputEvent,
        map_key: impl FnOnce(&X11InputEvent) -> X11KeyAction,
    ) -> Result<X11InputRoutingOutcome, X11InputError> {
        use X11InputRoutingOutcome::{Ignored, Routed};
        let window = self.snapshot(id)?;
        if let Some(reason) = Self::input_gate(&window, source, synthetic, input) {
            return Ok(Ignored(reason));
        }
        let inside = contains(
            window.metadata.event_bounds,
            i64::from(input.x),
            i64::from(input.y),
        );
        match input.kind {
            X11InputKind::KeyPress | X11InputKind::KeyRelease => {
                let action = map_key(input);
                let window = self.snapshot(id)?;
                if let Some(reason) = Self::input_gate(&window, source, synthetic, input) {
                    return Ok(Ignored(reason));
                }
                return Ok(match action {
                    X11KeyAction::Ignore => Ignored(X11InputIgnoreReason::UnmappedKey),
                    X11KeyAction::Activate(key) => Routed(window.router.key_activate(key)),
                    X11KeyAction::Traverse(direction) => {
                        X11InputRoutingOutcome::Traversed(window.router.focus_next(direction))
                    }
                });
            }
            X11InputKind::ButtonPress | X11InputKind::ButtonRelease
                if input.detail != window.metadata.primary_button =>
            {
                return Ok(Ignored(X11InputIgnoreReason::UnsupportedButton));
            }
            X11InputKind::ButtonPress if !inside => {
                return Ok(Ignored(X11InputIgnoreReason::OutsideViewport));
            }
            X11InputKind::Motion | X11InputKind::ButtonRelease if !inside => {
                return Ok(Routed(match self.cancel_local_capture(id)? {
                    Some(target) => InputOutcome::Cancelled(target),
                    None => InputOutcome::Ignored,
                }));
            }
            _ => {}
        }
        let (x, y) = match window.metadata.point(input) {
            Ok(point) => point,
            Err(error) => {
                // An unrepresentable pointer position must not keep a press for a later release.
                self.cancel_local_capture(id)?;
                return Err(error);
            }
        };
        Ok(Routed(match input.kind {
            X11InputKind::ButtonPress => window
                .router
                .pointer_press(x, y)
                .map_err(X11InputError::Router)?,
            X11InputKind::ButtonRelease => window.router.pointer_release(x, y),
            _ => window.router.pointer_move(x, y),
        }))
    }
}
