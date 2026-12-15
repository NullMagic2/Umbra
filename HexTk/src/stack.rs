//! Module: hex_toolkit.stack
//! Purpose: Own ordered pages and source-derived caller-frame switching policy.
//! Created: 2026-10-05
//! Architecture: Owned pages use exclusive parent claims and child-visible gates; property
//! notifications run outside borrows, then transitions start as in GTK. The class measures
//! and paints the CSS box, realizes view/bin windows, allocates pages in bin coordinates,
//! restores page focus, reports the visible page to accessibility and composes rasters.
//! Source provenance: GTK3.24.52 gtkstack.c, Alexander Larsson/Red Hat,
//! LGPL-2.0-or-later; gtkprogresstracker.c, Matthew Watson/Endless Mobile,
//! LGPL-2.1-or-later. Independent Rust translation.

use crate::geometry::{GeometryError, PixelRect};
use crate::identity::OwnerId;
use crate::layout::{LayoutError, MAX_PIXEL_COUNT, RequestedSize};
use crate::signal::{HandlerId, Signal};
use crate::widget::{
    PropertyChange, WeakWidgetState, WidgetChange, WidgetClassError, WidgetError,
    WidgetParentError, WidgetState,
};
use crate::widget_layout::{WidgetAlignment, WidgetLayoutAxis, WidgetLayoutDirection};
use crate::widget_object::{OwnedWidget, WidgetObject};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fmt;
use std::rc::{Rc, Weak};
use std::sync::Arc;

/// GTK's configured default switch duration in milliseconds.
pub const DEFAULT_STACK_DURATION_MS: u32 = 200;
/// GTK's initial widget allocation extent; a placeholder until caller allocation.
pub const DEFAULT_STACK_CHILD_EXTENT: u32 = 1;
pub const STACK_NANOSECONDS_PER_MILLISECOND: u64 = 1_000_000;
pub const STACK_APPEND_POSITION: i32 = -1;
const STACK_NS_PER_MICROSECOND: u64 = 1000;
const STACK_CENTER_DIVISOR: i64 = 2;
const COMPLETE_STACK_ITERATION: f64 = 1.0;

/// Complete upstream transition vocabulary; these values describe policy only.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum StackTransitionType {
    #[default]
    None,
    /// Additive premultiplied fade between incoming and frozen outgoing images.
    Crossfade,
    SlideRight,
    SlideLeft,
    SlideUp,
    SlideDown,
    SlideLeftRight,
    SlideUpDown,
    OverUp,
    OverDown,
    OverLeft,
    OverRight,
    UnderUp,
    UnderDown,
    UnderLeft,
    UnderRight,
    OverUpDown,
    OverDownUp,
    OverLeftRight,
    OverRightLeft,
}

impl StackTransitionType {
    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Crossfade => "crossfade",
            Self::SlideRight => "slide-right",
            Self::SlideLeft => "slide-left",
            Self::SlideUp => "slide-up",
            Self::SlideDown => "slide-down",
            Self::SlideLeftRight => "slide-left-right",
            Self::SlideUpDown => "slide-up-down",
            Self::OverUp => "over-up",
            Self::OverDown => "over-down",
            Self::OverLeft => "over-left",
            Self::OverRight => "over-right",
            Self::UnderUp => "under-up",
            Self::UnderDown => "under-down",
            Self::UnderLeft => "under-left",
            Self::UnderRight => "under-right",
            Self::OverUpDown => "over-up-down",
            Self::OverDownUp => "over-down-up",
            Self::OverLeftRight => "over-left-right",
            Self::OverRightLeft => "over-right-left",
        }
    }

    fn resolve(self, earlier: Option<bool>, direction: WidgetLayoutDirection) -> Self {
        let pick = |before: Self, after: Self| match earlier {
            Some(true) => before,
            Some(false) => after,
            None => Self::None,
        };
        let simple = match self {
            Self::SlideLeftRight => pick(Self::SlideRight, Self::SlideLeft),
            Self::SlideUpDown => pick(Self::SlideDown, Self::SlideUp),
            Self::OverUpDown => pick(Self::UnderDown, Self::OverUp),
            Self::OverDownUp => pick(Self::UnderUp, Self::OverDown),
            Self::OverLeftRight => pick(Self::UnderRight, Self::OverLeft),
            Self::OverRightLeft => pick(Self::UnderLeft, Self::OverRight),
            other => other,
        };
        if direction != WidgetLayoutDirection::RightToLeft {
            return simple;
        }
        match simple {
            Self::SlideLeft => Self::SlideRight,
            Self::SlideRight => Self::SlideLeft,
            Self::OverLeft => Self::OverRight,
            Self::OverRight => Self::OverLeft,
            Self::UnderLeft => Self::UnderRight,
            Self::UnderRight => Self::UnderLeft,
            other => other,
        }
    }
}

/// Upstream enum-value order used by UI definition numeric transition values.
pub const STACK_TRANSITION_TYPES: &[StackTransitionType] = &[
    StackTransitionType::None,
    StackTransitionType::Crossfade,
    StackTransitionType::SlideRight,
    StackTransitionType::SlideLeft,
    StackTransitionType::SlideUp,
    StackTransitionType::SlideDown,
    StackTransitionType::SlideLeftRight,
    StackTransitionType::SlideUpDown,
    StackTransitionType::OverUp,
    StackTransitionType::OverDown,
    StackTransitionType::OverLeft,
    StackTransitionType::OverRight,
    StackTransitionType::UnderUp,
    StackTransitionType::UnderDown,
    StackTransitionType::UnderLeft,
    StackTransitionType::UnderRight,
    StackTransitionType::OverUpDown,
    StackTransitionType::OverDownUp,
    StackTransitionType::OverLeftRight,
    StackTransitionType::OverRightLeft,
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StackProperty {
    Homogeneous,
    HorizontalHomogeneous,
    VerticalHomogeneous,
    VisibleChild,
    VisibleChildName,
    TransitionDuration,
    TransitionType,
    TransitionRunning,
    InterpolateSize,
}

impl StackProperty {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Homogeneous => "homogeneous",
            Self::HorizontalHomogeneous => "hhomogeneous",
            Self::VerticalHomogeneous => "vhomogeneous",
            Self::VisibleChild => "visible-child",
            Self::VisibleChildName => "visible-child-name",
            Self::TransitionDuration => "transition-duration",
            Self::TransitionType => "transition-type",
            Self::TransitionRunning => "transition-running",
            Self::InterpolateSize => "interpolate-size",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "homogeneous" => Some(Self::Homogeneous),
            "hhomogeneous" => Some(Self::HorizontalHomogeneous),
            "vhomogeneous" => Some(Self::VerticalHomogeneous),
            "visible-child" => Some(Self::VisibleChild),
            "visible-child-name" => Some(Self::VisibleChildName),
            "transition-duration" => Some(Self::TransitionDuration),
            "transition-type" => Some(Self::TransitionType),
            "transition-running" => Some(Self::TransitionRunning),
            "interpolate-size" => Some(Self::InterpolateSize),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StackPropertyValue {
    Boolean(bool),
    Milliseconds(u32),
    Transition(StackTransitionType),
    Child(Option<StackChildId>),
    Text(Option<String>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StackChildProperty {
    Name,
    Title,
    IconName,
    Position,
    NeedsAttention,
}

impl StackChildProperty {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Title => "title",
            Self::IconName => "icon-name",
            Self::Position => "position",
            Self::NeedsAttention => "needs-attention",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "name" => Some(Self::Name),
            "title" => Some(Self::Title),
            "icon-name" => Some(Self::IconName),
            "position" => Some(Self::Position),
            "needs-attention" => Some(Self::NeedsAttention),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StackChildPropertyValue {
    Text(Option<String>),
    Position(i32),
    Boolean(bool),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StackPropertyNotification {
    pub property: StackProperty,
    pub previous: StackPropertyValue,
    pub current: StackPropertyValue,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StackChildPropertyNotification {
    pub child: StackChildId,
    pub property: StackChildProperty,
    pub previous: StackChildPropertyValue,
    pub current: StackChildPropertyValue,
}

/// Nonreused page admission; moving or renaming a page preserves its identity.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct StackChildId {
    owner: OwnerId,
    sequence: u64,
}

/// Local pixel allocation dimensions recorded for a page.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StackChildSize {
    pub width: u32,
    pub height: u32,
}

impl Default for StackChildSize {
    fn default() -> Self {
        Self {
            width: DEFAULT_STACK_CHILD_EXTENT,
            height: DEFAULT_STACK_CHILD_EXTENT,
        }
    }
}

/// Page metadata and child flags; name lookup finds the first duplicate in order.
#[derive(Clone)]
pub struct StackChildSnapshot {
    pub id: StackChildId,
    pub object: OwnedWidget,
    pub widget: WidgetState,
    pub name: Option<String>,
    pub title: Option<String>,
    pub icon_name: Option<String>,
    pub needs_attention: bool,
    pub public_visible: bool,
    pub child_visible: bool,
    /// Most recent allocation, initially the GTK-style 1x1 placeholder.
    pub allocated_size: StackChildSize,
}

/// Active caller-clock tracker. Configured property changes never restart it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StackAnimationSnapshot {
    /// Resolved order/RTL transition captured when switching.
    pub transition: StackTransitionType,
    pub duration_ns: u64,
    pub first_frame_skipped: bool,
    /// Anchor/latest sampled frame; None until the second caller tick.
    pub last_frame_ns: Option<u64>,
    pub iteration: f64,
}

impl StackAnimationSnapshot {
    /// Source ease-out cubic over the clamped iteration.
    pub fn eased_progress(self) -> f64 {
        let offset = self.iteration.clamp(0.0, COMPLETE_STACK_ITERATION) - COMPLETE_STACK_ITERATION;
        offset * offset * offset + COMPLETE_STACK_ITERATION
    }
}

/// Stack control and page state, cloned for readers.
#[derive(Clone)]
pub struct StackSnapshot {
    pub children: Vec<StackChildSnapshot>,
    /// Selected incoming/current page; absent when no public-visible page exists.
    pub visible_child: Option<StackChildId>,
    /// Outgoing page remains child-visible until transition completion, as GTK does.
    pub outgoing_child: Option<StackChildId>,
    /// Outgoing allocation captured at switching.
    pub outgoing_size: Option<StackChildSize>,
    pub horizontal_homogeneous: bool,
    pub vertical_homogeneous: bool,
    pub interpolate_size: bool,
    /// Configured next-switch transition, before order/RTL resolution.
    pub transition: StackTransitionType,
    pub duration_ms: u32,
    pub direction: WidgetLayoutDirection,
    pub mapped: bool,
    pub animations_enabled: bool,
    pub animation: Option<StackAnimationSnapshot>,
}

impl StackSnapshot {
    pub fn selected(&self) -> Option<&StackChildSnapshot> {
        self.child(self.visible_child?)
    }

    fn child(&self, id: StackChildId) -> Option<&StackChildSnapshot> {
        self.children.iter().find(|child| child.id == id)
    }

    /// First matching named page in current order, including hidden pages.
    pub fn child_by_name(&self, name: &str) -> Option<&StackChildSnapshot> {
        self.children
            .iter()
            .find(|child| child.name.as_deref() == Some(name))
    }

    pub fn property(&self, property: StackProperty) -> StackPropertyValue {
        use StackPropertyValue as V;
        match property {
            StackProperty::Homogeneous => {
                V::Boolean(self.horizontal_homogeneous && self.vertical_homogeneous)
            }
            StackProperty::HorizontalHomogeneous => V::Boolean(self.horizontal_homogeneous),
            StackProperty::VerticalHomogeneous => V::Boolean(self.vertical_homogeneous),
            StackProperty::VisibleChild => V::Child(self.visible_child),
            StackProperty::VisibleChildName => {
                V::Text(self.selected().and_then(|child| child.name.clone()))
            }
            StackProperty::TransitionDuration => V::Milliseconds(self.duration_ms),
            StackProperty::TransitionType => V::Transition(self.transition),
            StackProperty::TransitionRunning => V::Boolean(self.animation.is_some()),
            StackProperty::InterpolateSize => V::Boolean(self.interpolate_size),
        }
    }

    pub fn child_property(
        &self,
        id: StackChildId,
        property: StackChildProperty,
    ) -> Result<StackChildPropertyValue, StackError> {
        let index = self
            .children
            .iter()
            .position(|child| child.id == id)
            .ok_or(StackError::MissingChild)?;
        let child = &self.children[index];
        Ok(match property {
            StackChildProperty::Name => StackChildPropertyValue::Text(child.name.clone()),
            StackChildProperty::Title => StackChildPropertyValue::Text(child.title.clone()),
            StackChildProperty::IconName => StackChildPropertyValue::Text(child.icon_name.clone()),
            StackChildProperty::Position => StackChildPropertyValue::Position(index as i32),
            StackChildProperty::NeedsAttention => {
                StackChildPropertyValue::Boolean(child.needs_attention)
            }
        })
    }

    /// Aggregates requests with homogeneous/page filtering and truncating outgoing-size
    /// interpolation. Every counted page needs exactly one request.
    pub fn preferred_request(
        &self,
        axis: WidgetLayoutAxis,
        requests: &[StackChildRequest],
    ) -> Result<RequestedSize, StackError> {
        let homogeneous = match axis {
            WidgetLayoutAxis::Horizontal => self.horizontal_homogeneous,
            WidgetLayoutAxis::Vertical => self.vertical_homogeneous,
        };
        for (index, request) in requests.iter().enumerate() {
            if self.child(request.id).is_none() {
                return Err(StackError::MissingChild);
            }
            if requests[..index].iter().any(|other| other.id == request.id) {
                return Err(StackError::DuplicateRequest);
            }
        }
        let mut minimum = 0;
        let mut natural = 0;
        for child in &self.children {
            if !child.public_visible || (!homogeneous && Some(child.id) != self.visible_child) {
                continue;
            }
            let request = requests
                .iter()
                .find(|request| request.id == child.id)
                .ok_or(StackError::MissingRequest)?
                .request;
            minimum = minimum.max(request.minimum());
            natural = natural.max(request.natural());
        }
        if !homogeneous && self.outgoing_child.is_some() {
            let size = self.outgoing_size.ok_or(StackError::MissingAllocation)?;
            let previous = f64::from(match axis {
                WidgetLayoutAxis::Horizontal => size.width,
                WidgetLayoutAxis::Vertical => size.height,
            });
            let progress = match self.animation {
                Some(animation) if self.interpolate_size => animation.eased_progress(),
                _ => COMPLETE_STACK_ITERATION,
            };
            let blend = |value: u32| {
                (f64::from(value)
                    + (previous - f64::from(value)) * (COMPLETE_STACK_ITERATION - progress))
                    as u32
            };
            minimum = blend(minimum);
            natural = blend(natural);
        }
        RequestedSize::new(minimum, natural).map_err(StackError::Layout)
    }

    fn same_values(&self, other: &Self) -> bool {
        self.visible_child == other.visible_child
            && self.outgoing_child == other.outgoing_child
            && self.outgoing_size == other.outgoing_size
            && self.horizontal_homogeneous == other.horizontal_homogeneous
            && self.vertical_homogeneous == other.vertical_homogeneous
            && self.interpolate_size == other.interpolate_size
            && self.transition == other.transition
            && self.duration_ms == other.duration_ms
            && self.direction == other.direction
            && self.mapped == other.mapped
            && self.animations_enabled == other.animations_enabled
            && self.animation == other.animation
            && self.children.len() == other.children.len()
            && self
                .children
                .iter()
                .zip(&other.children)
                .all(|(left, right)| {
                    left.id == right.id
                        && left.name == right.name
                        && left.title == right.title
                        && left.icon_name == right.icon_name
                        && left.needs_attention == right.needs_attention
                        && left.public_visible == right.public_visible
                        && left.child_visible == right.child_visible
                        && left.allocated_size == right.allocated_size
                })
    }
}

/// One size request keyed to an exact page admission.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StackChildRequest {
    pub id: StackChildId,
    pub request: RequestedSize,
}

/// Reason carried by the changed signal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StackChangeKind {
    Children,
    ChildMetadata,
    Selection,
    ChildVisibility,
    Policy,
    Progress,
    Allocation,
    Destroyed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StackError {
    Widget(WidgetError),
    MissingChild,
    /// A name or title contains NUL.
    InvalidText,
    TimeWentBackwards,
    /// Caller attempted mapping without visible concrete ancestry.
    CannotMapHidden,
    DuplicateRequest,
    MissingRequest,
    MissingAllocation,
    Layout(LayoutError),
    ReadOnlyProperty(StackProperty),
    PropertyTypeMismatch(StackProperty),
    ChildPropertyTypeMismatch(StackChildProperty),
    InvalidChildPosition,
}

impl From<WidgetError> for StackError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl fmt::Display for StackError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "stack error: {self:?}")
    }
}

impl std::error::Error for StackError {}

struct State {
    owner: OwnerId,
    next_child: u64,
    last_observed_ns: Option<u64>,
    snapshot: StackSnapshot,
    handlers: BTreeMap<StackChildId, HandlerId>,
}

struct Inner {
    tick: Cell<Option<crate::widget::WidgetTickId>>,
    widget: WidgetState,
    state: RefCell<State>,
    changed: Signal<StackChangeKind>,
    property_notified: Signal<StackPropertyNotification>,
    child_property_notified: Signal<StackChildPropertyNotification>,
    base_handler: Cell<Option<HandlerId>>,
    focus_history: RefCell<BTreeMap<StackChildId, WeakWidgetState>>,
    outgoing_raster: RefCell<Option<StackPageRaster>>,
    /// Pages whose child notifications are frozen, with the queued (first-previous) entries.
    frozen_children: RefCell<Vec<(StackChildId, Vec<StackChildPropertyNotification>)>>,
    native: RefCell<Option<StackNativeWindows>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(tick) = self.tick.take() {
            self.widget.remove_tick_callback(tick);
        }
        if let Some(handler) = self.base_handler.take() {
            self.widget.disconnect_changed(handler);
        }
        let state = self.state.get_mut();
        for child in &state.snapshot.children {
            if let Some(handler) = state.handlers.remove(&child.id) {
                child.widget.disconnect_changed(handler);
            }
            child.widget.release_container_parent(state.owner);
        }
        state.snapshot.children.clear();
    }
}

/// Owning page container: dropping the last owner releases claims without destruction;
/// explicit destruction detaches and destroys pages. Use WeakStack in observers.
#[derive(Clone)]
pub struct Stack {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakStack {
    inner: Weak<Inner>,
}

impl WeakStack {
    pub fn upgrade(&self) -> Option<Stack> {
        self.inner.upgrade().map(|inner| Stack { inner })
    }
}

impl Default for Stack {
    fn default() -> Self {
        Self::new()
    }
}

impl WidgetObject for Stack {
    fn add_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildAdditionError> {
        self.add(child.clone())
            .map(|_| ())
            .map_err(crate::widget_object::WidgetChildAdditionError::class)
    }

    fn remove_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildRemovalError> {
        let id = self
            .snapshot()
            .children
            .iter()
            .find(|page| page.widget.shares_state_with(&child.widget_state()))
            .map(|page| page.id)
            .ok_or(crate::widget_object::WidgetChildRemovalError::NotChild)?;
        self.remove(id)
            .map_err(crate::widget_object::WidgetChildRemovalError::class)
    }

    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        let state = self.inner.state.borrow();
        Ok(state
            .snapshot
            .children
            .iter()
            .map(|child| child.object.clone())
            .collect())
    }
}

#[derive(Default)]
struct Intents {
    resize: bool,
    allocate: bool,
    draw: bool,
    homogeneous_notify: bool,
    child_notification: Option<(StackChildId, StackChildProperty)>,
    /// Resolved switch transition and call-time duration, started after the selection notifies.
    transition: Option<(StackTransitionType, u32)>,
}

struct Delivery {
    kind: StackChangeKind,
    changed: bool,
    before: StackSnapshot,
    after: StackSnapshot,
    visibility: Vec<(WidgetState, PropertyChange<bool>)>,
    /// An added page's child-visible flag, committed after its position child-notify.
    deferred: Option<(WidgetState, OwnerId, bool)>,
    intents: Intents,
    notifications: Vec<StackPropertyNotification>,
    child_notifications: Vec<StackChildPropertyNotification>,
    focus: Option<WidgetState>,
}

fn capture_flags(snapshot: &mut StackSnapshot) {
    for child in &mut snapshot.children {
        child.public_visible = child.widget.is_visible() && !child.widget.is_destroyed();
        child.child_visible = child.widget.is_child_visible();
    }
}

fn set_flag(snapshot: &mut StackSnapshot, id: Option<StackChildId>, visible: bool) {
    if let Some(child) = snapshot
        .children
        .iter_mut()
        .find(|child| Some(child.id) == id)
    {
        child.child_visible = visible;
    }
}

fn finish_transition(snapshot: &mut StackSnapshot) {
    let outgoing = snapshot.outgoing_child;
    set_flag(snapshot, outgoing, false);
    snapshot.outgoing_child = None;
    snapshot.outgoing_size = None;
    snapshot.animation = None;
}

fn switch_page(
    snapshot: &mut StackSnapshot,
    requested: Option<StackChildId>,
    transition: StackTransitionType,
    owner_visible: bool,
) -> Intents {
    let next = requested.or_else(|| {
        snapshot
            .children
            .iter()
            .find(|child| child.public_visible)
            .map(|child| child.id)
    });
    if next == snapshot.visible_child {
        return Intents::default();
    }
    // GTK conceals the previous outgoing page here but keeps the running tracker until
    // start_transition, so transition-running is unchanged during the selection notifies.
    let earlier_outgoing = snapshot.outgoing_child.take();
    set_flag(snapshot, earlier_outgoing, false);
    snapshot.outgoing_size = None;
    let previous = snapshot
        .selected()
        .map(|child| (child.id, child.allocated_size));
    if owner_visible {
        snapshot.outgoing_child = previous.map(|(id, _)| id);
        snapshot.outgoing_size = previous.map(|(_, size)| size);
    } else {
        let visible = snapshot.visible_child;
        set_flag(snapshot, visible, false);
    }
    snapshot.visible_child = next;
    set_flag(snapshot, next, true);
    let position = |id: Option<StackChildId>| {
        id.and_then(|id| snapshot.children.iter().position(|child| child.id == id))
    };
    let earlier = position(next)
        .zip(position(snapshot.outgoing_child))
        .map(|(new, old)| new < old);
    let active = transition.resolve(earlier, snapshot.direction);
    let homogeneous = snapshot.horizontal_homogeneous && snapshot.vertical_homogeneous;
    Intents {
        resize: !homogeneous,
        allocate: homogeneous,
        draw: true,
        transition: Some((active, snapshot.duration_ms)),
        ..Intents::default()
    }
}

// GTK start_transition: animate only when mapped with animations enabled, a real type, a nonzero
// call-time duration and an outgoing page; the tracker uses the current configured duration.
fn start_transition(
    snapshot: &mut StackSnapshot,
    transition: StackTransitionType,
    duration_ms: u32,
    animations_enabled: bool,
) -> Intents {
    if snapshot.mapped
        && snapshot.animations_enabled
        && animations_enabled
        && transition != StackTransitionType::None
        && duration_ms != 0
        && snapshot.outgoing_child.is_some()
    {
        snapshot.animation = Some(StackAnimationSnapshot {
            transition,
            duration_ns: u64::from(snapshot.duration_ms) * STACK_NANOSECONDS_PER_MILLISECOND,
            first_frame_skipped: false,
            last_frame_ns: None,
            iteration: 0.0,
        });
    } else {
        finish_transition(snapshot);
    }
    Intents {
        draw: true,
        resize: !snapshot.horizontal_homogeneous || !snapshot.vertical_homogeneous,
        ..Intents::default()
    }
}

fn collect_notifications(
    before: &StackSnapshot,
    after: &StackSnapshot,
    kind: StackChangeKind,
    intents: &Intents,
) -> Result<
    (
        Vec<StackPropertyNotification>,
        Vec<StackChildPropertyNotification>,
    ),
    StackError,
> {
    let mut notifications = Vec::new();
    let mut child_notifications = Vec::new();
    if kind == StackChangeKind::Destroyed {
        return Ok((notifications, child_notifications));
    }
    if let Some((child, property)) = intents.child_notification {
        child_notifications.push(StackChildPropertyNotification {
            child,
            property,
            previous: before
                .child_property(child, property)
                .or_else(|_| after.child_property(child, property))?,
            current: after.child_property(child, property)?,
        });
    }
    let mut notify = |property| {
        notifications.push(StackPropertyNotification {
            property,
            previous: before.property(property),
            current: after.property(property),
        })
    };
    if intents.homogeneous_notify {
        notify(StackProperty::Homogeneous);
    }
    if before.vertical_homogeneous != after.vertical_homogeneous {
        notify(StackProperty::VerticalHomogeneous);
    }
    if before.horizontal_homogeneous != after.horizontal_homogeneous {
        notify(StackProperty::HorizontalHomogeneous);
    }
    if before.visible_child != after.visible_child {
        notify(StackProperty::VisibleChild);
        notify(StackProperty::VisibleChildName);
    } else if intents.child_notification.is_some_and(|(child, property)| {
        property == StackChildProperty::Name && Some(child) == after.visible_child
    }) {
        notify(StackProperty::VisibleChildName);
    }
    if before.duration_ms != after.duration_ms {
        notify(StackProperty::TransitionDuration);
    }
    if before.transition != after.transition {
        notify(StackProperty::TransitionType);
    }
    if before.interpolate_size != after.interpolate_size {
        notify(StackProperty::InterpolateSize);
    }
    if before.animation.is_some() != after.animation.is_some() {
        notify(StackProperty::TransitionRunning);
    }
    Ok((notifications, child_notifications))
}

fn validate_text(text: &Option<String>) -> Result<(), StackError> {
    if text.as_ref().is_some_and(|text| text.contains('\0')) {
        Err(StackError::InvalidText)
    } else {
        Ok(())
    }
}

impl Stack {
    /// Construct hidden/sensitive empty state; both homogeneous=true, None/200ms,
    /// interpolate-size=false, caller mapped=false and animations-enabled=true.
    pub fn new() -> Self {
        let stack = Self {
            inner: Rc::new_cyclic(|weak| Inner {
                tick: Cell::new(None),
                widget: WidgetState::with_class(Rc::new(StackWidgetClass(weak.clone()))),
                state: RefCell::new(State {
                    owner: OwnerId::new(),
                    next_child: 0,
                    last_observed_ns: None,
                    handlers: BTreeMap::new(),
                    snapshot: StackSnapshot {
                        children: Vec::new(),
                        visible_child: None,
                        outgoing_child: None,
                        outgoing_size: None,
                        horizontal_homogeneous: true,
                        vertical_homogeneous: true,
                        interpolate_size: false,
                        transition: StackTransitionType::None,
                        duration_ms: DEFAULT_STACK_DURATION_MS,
                        direction: WidgetLayoutDirection::LeftToRight,
                        mapped: false,
                        animations_enabled: true,
                        animation: None,
                    },
                }),
                changed: Signal::new(),
                property_notified: Signal::new(),
                child_property_notified: Signal::new(),
                base_handler: Cell::new(None),
                focus_history: RefCell::new(BTreeMap::new()),
                outgoing_raster: RefCell::new(None),
                frozen_children: RefCell::new(Vec::new()),
                native: RefCell::new(None),
            }),
        };
        stack.widget().set_constructed_type("GtkStack", "stack");
        let metadata = stack.widget().style_class();
        let source = stack.downgrade();
        let accessible_type = metadata.accessible_type().derive(move || {
            let class = Rc::new(StackAccessibleClass(source.clone()));
            Ok(crate::accessibility::Accessible::with_class(class))
        });
        metadata
            .set_accessible_type(&accessible_type)
            .expect("fresh Stack accessible class");
        metadata.set_accessible_role(crate::accessibility::AccessibleRole::PANEL);
        stack
            .widget()
            .set_has_window(false)
            .expect("fresh windowless Stack");
        let body_source = stack.downgrade();
        stack
            .widget()
            .set_owned_body_capture(move || body_source.upgrade().map(OwnedWidget::new))
            .expect("fresh concrete body capture");
        let weak = stack.downgrade();
        let handler = stack
            .inner
            .widget
            .connect_changed(move |change| {
                if let Some(stack) = weak.upgrade() {
                    match change {
                        WidgetChange::Destroyed => stack.destroy_children(),
                        WidgetChange::Visible(change) if !change.current => {
                            let _ = stack.set_mapped(false);
                        }
                        _ => {}
                    }
                }
            })
            .expect("new stack base state is live");
        stack.inner.base_handler.set(Some(handler));
        stack
    }

    pub fn widget(&self) -> WidgetState {
        self.inner.widget.clone()
    }

    pub fn downgrade(&self) -> WeakStack {
        WeakStack {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn snapshot(&self) -> StackSnapshot {
        let mut snapshot = self.inner.state.borrow().snapshot.clone();
        capture_flags(&mut snapshot);
        snapshot
    }

    fn read<T>(&self, read: impl FnOnce(&StackSnapshot) -> T) -> T {
        read(&self.inner.state.borrow().snapshot)
    }

    pub fn homogeneous(&self) -> bool {
        self.read(|state| state.horizontal_homogeneous && state.vertical_homogeneous)
    }

    pub fn horizontal_homogeneous(&self) -> bool {
        self.read(|state| state.horizontal_homogeneous)
    }

    pub fn vertical_homogeneous(&self) -> bool {
        self.read(|state| state.vertical_homogeneous)
    }

    pub fn interpolate_size(&self) -> bool {
        self.read(|state| state.interpolate_size)
    }

    pub fn transition_type(&self) -> StackTransitionType {
        self.read(|state| state.transition)
    }

    pub fn transition_duration(&self) -> u32 {
        self.read(|state| state.duration_ms)
    }

    pub fn transition_running(&self) -> bool {
        self.read(|state| state.animation.is_some())
    }

    pub fn visible_child(&self) -> Option<StackChildSnapshot> {
        self.snapshot().selected().cloned()
    }

    pub fn visible_child_name(&self) -> Option<String> {
        self.visible_child().and_then(|child| child.name)
    }

    pub fn child_by_name(&self, name: &str) -> Option<StackChildSnapshot> {
        self.snapshot().child_by_name(name).cloned()
    }

    pub fn property(&self, property: StackProperty) -> Result<StackPropertyValue, StackError> {
        self.live()?;
        Ok(self.read(|state| state.property(property)))
    }

    /// Property dispatch through the owning operations; null child/name writes cannot
    /// clear selection, and read-only or mismatched values reject before any mutation.
    pub fn set_property(
        &self,
        property: StackProperty,
        value: StackPropertyValue,
    ) -> Result<(), StackError> {
        use StackPropertyValue as V;
        self.live()?;
        // g_object_set freezes notify: names emit once each, newest first, at the end. The
        // homogeneous setter already notifies its three names frozen, so its order stands.
        let _freeze =
            (property != StackProperty::Homogeneous).then(|| self.inner.widget.freeze_notify());
        match (property, value) {
            (StackProperty::Homogeneous, V::Boolean(value)) => self.set_homogeneous(value),
            (StackProperty::HorizontalHomogeneous, V::Boolean(value)) => {
                self.set_axis_homogeneous(WidgetLayoutAxis::Horizontal, value)
            }
            (StackProperty::VerticalHomogeneous, V::Boolean(value)) => {
                self.set_axis_homogeneous(WidgetLayoutAxis::Vertical, value)
            }
            (StackProperty::VisibleChild, V::Child(Some(value))) => self.set_visible_child(value),
            (StackProperty::VisibleChild, V::Child(None)) => Err(StackError::MissingChild),
            (StackProperty::VisibleChildName, V::Text(Some(value))) => {
                self.set_visible_child_name(&value)
            }
            (StackProperty::VisibleChildName, V::Text(None)) => Err(StackError::InvalidText),
            (StackProperty::TransitionDuration, V::Milliseconds(value)) => {
                self.set_transition_duration(value)
            }
            (StackProperty::TransitionType, V::Transition(value)) => {
                self.set_transition_type(value)
            }
            (StackProperty::InterpolateSize, V::Boolean(value)) => self.set_interpolate_size(value),
            (StackProperty::TransitionRunning, _) => Err(StackError::ReadOnlyProperty(property)),
            _ => Err(StackError::PropertyTypeMismatch(property)),
        }
    }

    pub fn child_property(
        &self,
        id: StackChildId,
        property: StackChildProperty,
    ) -> Result<StackChildPropertyValue, StackError> {
        self.live()?;
        self.read(|state| state.child_property(id, property))
    }

    pub fn set_child_property(
        &self,
        id: StackChildId,
        property: StackChildProperty,
        value: StackChildPropertyValue,
    ) -> Result<(), StackError> {
        use StackChildPropertyValue as V;
        self.live()?;
        match (property, value) {
            (StackChildProperty::Name, V::Text(value)) => self.set_child_name(id, value),
            (StackChildProperty::Title, V::Text(value)) => self.set_child_title(id, value),
            (StackChildProperty::IconName, V::Text(value)) => self.set_child_icon_name(id, value),
            (StackChildProperty::Position, V::Position(value))
                if value >= STACK_APPEND_POSITION =>
            {
                // gtk_container_child_set_property notifies even when the page stays put.
                let before = self.child_property(id, StackChildProperty::Position)?;
                self.set_child_position(id, value)?;
                let after = self.child_property(id, StackChildProperty::Position)?;
                if after == before {
                    self.emit_child_notification(StackChildPropertyNotification {
                        child: id,
                        property: StackChildProperty::Position,
                        previous: before,
                        current: after,
                    });
                }
                Ok(())
            }
            (StackChildProperty::Position, V::Position(_)) => Err(StackError::InvalidChildPosition),
            (StackChildProperty::NeedsAttention, V::Boolean(value)) => {
                self.set_child_needs_attention(id, value)
            }
            _ => Err(StackError::ChildPropertyTypeMismatch(property)),
        }
    }

    fn live(&self) -> Result<(), StackError> {
        if self.inner.widget.is_destroyed() {
            Err(WidgetError::Destroyed.into())
        } else {
            Ok(())
        }
    }

    fn owner_visible(&self) -> bool {
        self.inner.widget.is_effectively_visible()
    }

    fn ensure_child(&self, id: StackChildId) -> Result<(), StackError> {
        self.read(|state| state.child(id).map(|_| ()))
            .ok_or(StackError::MissingChild)
    }

    fn focused_widget(&self) -> Option<WidgetState> {
        let window = self.widget().containing_window().ok().flatten()?;
        let target = window.get_focus_binding()?.target()?;
        Some(target.widget_state())
    }

    fn finish_locked(
        state: &mut State,
        before: StackSnapshot,
        after: StackSnapshot,
        kind: StackChangeKind,
        intents: Intents,
        focus: Option<WidgetState>,
        defer: Option<StackChildId>,
    ) -> Result<Delivery, StackError> {
        let changed = kind == StackChangeKind::Destroyed || !before.same_values(&after);
        let (notifications, child_notifications) =
            collect_notifications(&before, &after, kind, &intents)?;
        let mut visibility = Vec::new();
        let mut deferred = None;
        if changed {
            for child in &after.children {
                if child.widget.is_destroyed() {
                    continue;
                }
                if defer == Some(child.id) {
                    deferred = Some((child.widget.clone(), state.owner, child.child_visible));
                    continue;
                }
                if let Some(change) = child
                    .widget
                    .commit_child_visible_for_parent(state.owner, child.child_visible)?
                {
                    visibility.push((child.widget.clone(), change));
                }
            }
            state.snapshot = after.clone();
        }
        Ok(Delivery {
            kind,
            changed,
            before,
            after,
            visibility,
            deferred,
            intents,
            notifications,
            child_notifications,
            focus,
        })
    }

    // GTK set_visible_child order: outgoing flags, accessible child replacement, incoming flag,
    // focus, queues, child then property notifications, changed, then start_transition.
    fn deliver(&self, delivery: Delivery) {
        let Delivery {
            kind,
            changed,
            before,
            after,
            mut visibility,
            deferred,
            intents,
            notifications,
            child_notifications,
            focus,
        } = delivery;
        let (kind, before, after) = (&kind, &before, &after);
        // An added page child-notifies position before the first-page selection runs.
        let (early_child_notifications, child_notifications): (Vec<_>, Vec<_>) =
            child_notifications
                .into_iter()
                .partition(|_| *kind == StackChangeKind::Children);
        for notification in early_child_notifications {
            self.emit_child_notification(notification);
        }
        if let Some((widget, owner, visible)) = deferred {
            if let Ok(Some(change)) = widget.commit_child_visible_for_parent(owner, visible) {
                visibility.push((widget, change));
            }
        }
        let mut focus_page = None;
        if changed {
            if before.visible_child != after.visible_child || after.outgoing_child.is_none() {
                self.inner.outgoing_raster.borrow_mut().take();
            }
            focus_page = self.remember_focus(*kind, before, after, focus);
        }
        let incoming = after.selected().map(|child| child.widget.clone());
        let selection_changed =
            *kind != StackChangeKind::Destroyed && before.visible_child != after.visible_child;
        let (incoming_flags, other_flags): (Vec<_>, Vec<_>) =
            visibility.into_iter().partition(|(widget, _)| {
                incoming
                    .as_ref()
                    .is_some_and(|incoming| incoming.shares_state_with(widget))
            });
        for (widget, change) in other_flags {
            widget.emit_child_visible_change(change);
        }
        if selection_changed {
            self.update_accessible_child(before, after);
        }
        for (widget, change) in incoming_flags {
            widget.emit_child_visible_change(change);
        }
        if let Some((id, page)) = focus_page {
            self.restore_focus(id, &page);
        }
        if !self.widget().is_destroyed() {
            let _ = if intents.resize {
                self.widget().queue_resize()
            } else if intents.allocate {
                self.widget().queue_allocate()
            } else {
                Ok(())
            };
            if intents.draw {
                let _ = self.widget().queue_draw();
            }
            let _ = self.synchronize_frame_tick();
            if *kind == StackChangeKind::Progress {
                let _ = self.move_native_bin();
            }
        }
        for notification in child_notifications {
            self.emit_child_notification(notification);
        }
        // Handlers observe live state (a reentrant switch is visible to later ones); each name
        // reaches the widget's notify first, then the typed observers.
        for mut notification in notifications {
            self.widget().notify_property(notification.property.name());
            notification.current = self.read(|state| state.property(notification.property));
            self.inner.property_notified.emit(&notification);
        }
        if changed {
            self.inner.changed.emit(kind);
        }
        if let Some((transition, duration_ms)) = intents.transition {
            if !self.widget().is_destroyed() {
                let animations = self.widget().setting_boolean("gtk-enable-animations", true);
                let _ = self.commit(StackChangeKind::Progress, |snapshot| {
                    Ok(start_transition(
                        snapshot,
                        transition,
                        duration_ms,
                        animations,
                    ))
                });
            }
        }
    }

    fn emit_child_notification(&self, notification: StackChildPropertyNotification) {
        // gtk_widget_child_notify on the page itself; a frozen page queues it.
        let page = self.read(|state| state.child(notification.child).map(|c| c.widget.clone()));
        if let Some(page) = page {
            let _ = page.child_notify(notification.property.name());
        }
        let mut frozen = self.inner.frozen_children.borrow_mut();
        if let Some((_, queue)) = frozen.iter_mut().find(|(id, _)| *id == notification.child) {
            if !queue
                .iter()
                .any(|queued| queued.property == notification.property)
            {
                queue.push(notification);
            }
            return;
        }
        drop(frozen);
        self.inner.child_property_notified.emit(&notification);
    }

    // GTK gtk_widget_thaw_child_notify: queued child-notify entries run once each, reading the
    // live value; a page no longer admitted here is skipped.
    fn thaw_child_notify(&self, id: StackChildId) {
        let queue = {
            let mut frozen = self.inner.frozen_children.borrow_mut();
            let Some(index) = frozen.iter().position(|(child, _)| *child == id) else {
                return;
            };
            frozen.remove(index).1
        };
        for mut notification in queue {
            let current = self.read(|state| state.child_property(id, notification.property));
            if let Ok(current) = current {
                notification.current = current;
                self.inner.child_property_notified.emit(&notification);
            }
        }
    }

    // GtkStackAccessible exposes only the visible page: replacement removes a still-admitted old
    // page's accessible at index 0, then adds the new one, each after an accessible-parent notify.
    fn update_accessible_child(&self, before: &StackSnapshot, after: &StackSnapshot) {
        use crate::accessibility::AccessibleChildChangeKind as Kind;
        let Some(stack) = self.widget().peek_accessible() else {
            return;
        };
        let changes = [
            (
                before
                    .selected()
                    .filter(|child| after.child(child.id).is_some())
                    .map(|child| &child.widget),
                Kind::Removed,
            ),
            (after.selected().map(|child| &child.widget), Kind::Added),
        ];
        for (widget, kind) in changes {
            let accessible = widget.and_then(|widget| widget.get_accessible().ok());
            if let Some(accessible) = accessible {
                stack.emit_child_change(&accessible, 0, kind);
            }
        }
    }

    // Records focus inside the outgoing page and returns the incoming page to refocus.
    fn remember_focus(
        &self,
        kind: StackChangeKind,
        before: &StackSnapshot,
        after: &StackSnapshot,
        focus: Option<WidgetState>,
    ) -> Option<(StackChildId, WidgetState)> {
        let mut history = self.inner.focus_history.borrow_mut();
        history.retain(|id, _| after.child(*id).is_some());
        if kind == StackChangeKind::Destroyed || before.visible_child == after.visible_child {
            return None;
        }
        let previous = before.selected()?;
        let focus = focus?;
        if !focus.is_ancestor(&previous.widget).unwrap_or(false) {
            return None;
        }
        if after.child(previous.id).is_some() {
            history.insert(previous.id, focus.downgrade());
        }
        after.selected().map(|page| (page.id, page.widget.clone()))
    }

    fn restore_focus(&self, id: StackChildId, page: &WidgetState) {
        let cached = self
            .inner
            .focus_history
            .borrow()
            .get(&id)
            .and_then(WeakWidgetState::upgrade);
        let _ = match cached {
            Some(target) if target.is_ancestor(page).unwrap_or(false) => target.grab_focus(),
            _ => page.child_focus(crate::widget::WidgetFocusDirection::TabForward),
        };
    }

    fn commit(
        &self,
        kind: StackChangeKind,
        edit: impl FnOnce(&mut StackSnapshot) -> Result<Intents, StackError>,
    ) -> Result<(), StackError> {
        self.live()?;
        let focus = self.focused_widget();
        let delivery = {
            let mut state = self.inner.state.borrow_mut();
            let before = state.snapshot.clone();
            let mut after = before.clone();
            capture_flags(&mut after);
            let intents = edit(&mut after)?;
            Self::finish_locked(&mut state, before, after, kind, intents, focus, None)?
        };
        self.deliver(delivery);
        Ok(())
    }

    /// Append an unnamed/untitled page; a first public-visible page is selected automatically.
    pub fn add(&self, object: OwnedWidget) -> Result<StackChildId, StackError> {
        self.add_page(object, false)
    }

    /// GTK gtk_container_add_with_properties: child notify is frozen from before the add until
    /// the name is set; duplicate names retain GTK's first-match lookup policy.
    pub fn add_named(&self, object: OwnedWidget, name: String) -> Result<StackChildId, StackError> {
        self.add_with_properties(object, name, None)
    }

    /// As add_named, then sets title before the frozen child notifications are released.
    pub fn add_titled(
        &self,
        object: OwnedWidget,
        name: String,
        title: String,
    ) -> Result<StackChildId, StackError> {
        self.add_with_properties(object, name, Some(title))
    }

    // The page is added unnamed, so a first automatic selection notifies a null visible name
    // before the name setter notifies visible-child-name again, exactly as GTK does.
    fn add_with_properties(
        &self,
        object: OwnedWidget,
        name: String,
        title: Option<String>,
    ) -> Result<StackChildId, StackError> {
        let name = Some(name);
        validate_text(&name)?;
        validate_text(&title)?;
        let page = object.widget_state();
        page.freeze_child_notify();
        let id = match self.add_page(object, true) {
            Ok(id) => id,
            Err(error) => {
                let _ = page.thaw_child_notify();
                return Err(error);
            }
        };
        let mut result = self.set_child_name(id, name);
        if let (Ok(()), Some(title)) = (&result, title) {
            result = self.set_child_title(id, Some(title));
        }
        self.thaw_child_notify(id);
        let _ = page.thaw_child_notify();
        result.map(|()| id)
    }

    // GTK add: child-visible false, bin parent window, set_parent (realize), position child-notify
    // (queued when frozen), then first visible page selection (map, visible-child notifies).
    fn add_page(&self, object: OwnedWidget, frozen: bool) -> Result<StackChildId, StackError> {
        self.live()?;
        let focus = self.focused_widget();
        let widget = object.widget_state();
        let transition = widget.prepare_parent_transition(Some(&self.inner.widget))?;
        if let Some(bin) = self.get_bin_window() {
            widget
                .set_parent_window(Some(bin))
                .map_err(|_| StackError::Widget(WidgetError::HierarchyUnavailable))?;
        }
        let owner_visible = self.owner_visible();
        let (id, delivery) = {
            let mut state = self.inner.state.borrow_mut();
            let id = StackChildId {
                owner: state.owner,
                sequence: state.next_child + 1,
            };
            widget.claim_container_parent(state.owner, &self.inner.widget)?;
            // GTK hides the page from its parent before set_parent, so the parent transition
            // realizes it without mapping; a selected page maps after its position notify.
            if let Err(error) = widget.commit_child_visible_for_parent(state.owner, false) {
                widget.release_container_parent(state.owner);
                return Err(error.into());
            }
            let weak = self.downgrade();
            let handler = match widget.connect_changed(move |change| {
                let Some(stack) = weak.upgrade() else {
                    return;
                };
                let _ = match change {
                    WidgetChange::Destroyed => stack.remove(id),
                    WidgetChange::Visible(_) => stack.child_visibility_changed(id, true),
                    WidgetChange::ChildVisible(_) => stack.child_visibility_changed(id, false),
                    _ => Ok(()),
                };
            }) {
                Ok(handler) => handler,
                Err(error) => {
                    widget.release_container_parent(state.owner);
                    return Err(error.into());
                }
            };
            let before = state.snapshot.clone();
            let mut after = before.clone();
            capture_flags(&mut after);
            after.children.push(StackChildSnapshot {
                id,
                object: object.clone(),
                widget: widget.clone(),
                name: None,
                title: None,
                icon_name: None,
                needs_attention: false,
                public_visible: widget.is_visible(),
                child_visible: false,
                allocated_size: StackChildSize::default(),
            });
            let any_homogeneous = after.horizontal_homogeneous || after.vertical_homogeneous;
            let mut intents = Intents {
                resize: any_homogeneous,
                ..Intents::default()
            };
            if after.visible_child.is_none() && widget.is_visible() {
                let transition = after.transition;
                intents = switch_page(&mut after, Some(id), transition, owner_visible);
                intents.resize |= any_homogeneous;
            }
            intents.child_notification = Some((id, StackChildProperty::Position));
            let delivery = Self::finish_locked(
                &mut state,
                before,
                after,
                StackChangeKind::Children,
                intents,
                focus,
                Some(id),
            )?;
            if frozen {
                self.inner
                    .frozen_children
                    .borrow_mut()
                    .push((id, Vec::new()));
            }
            state.next_child = id.sequence;
            state.handlers.insert(id, handler);
            (id, delivery)
        };
        let published = transition.publish_now();
        self.deliver(delivery);
        published.map_err(WidgetParentError::into_widget_error)?;
        Ok(id)
    }

    /// Unparent (unmap, unrealize) an exact page without destroying it. Selected removal falls
    /// back to the first current public-visible page. Detach restores child-visible true.
    pub fn remove(&self, id: StackChildId) -> Result<(), StackError> {
        self.live()?;
        let focus = self.focused_widget();
        let owner_visible = self.owner_visible();
        let transition = {
            let state = self.inner.state.borrow();
            let child = state.snapshot.children.iter().find(|child| child.id == id);
            child.map(|child| child.widget.clone())
        }
        .filter(|widget| !widget.is_destroyed())
        .map(|widget| widget.prepare_parent_transition(None))
        .transpose()?;
        let (delivery, detached, handler) = {
            let mut state = self.inner.state.borrow_mut();
            let index = state
                .snapshot
                .children
                .iter()
                .position(|child| child.id == id)
                .ok_or(StackError::MissingChild)?;
            let before = state.snapshot.clone();
            let mut after = before.clone();
            capture_flags(&mut after);
            let detached = after.children.remove(index);
            let mut intents = Intents {
                resize: (after.horizontal_homogeneous || after.vertical_homogeneous)
                    && detached.public_visible,
                ..Intents::default()
            };
            if after.outgoing_child == Some(id) {
                after.outgoing_child = None;
                after.outgoing_size = None;
            }
            if after.visible_child == Some(id) {
                let transition = after.transition;
                let selected = switch_page(&mut after, None, transition, owner_visible);
                intents.resize |= selected.resize;
                intents.allocate = selected.allocate;
                intents.draw = selected.draw;
                intents.transition = selected.transition;
            }
            detached.widget.release_container_parent(state.owner);
            let handler = state.handlers.remove(&id);
            let delivery = Self::finish_locked(
                &mut state,
                before,
                after,
                StackChangeKind::Children,
                intents,
                focus,
                None,
            )?;
            (delivery, detached, handler)
        };
        if let Some(handler) = handler {
            detached.widget.disconnect_changed(handler);
        }
        let _ = self.release_bin_parent(&detached.widget, self.get_bin_window().as_ref());
        let published = transition.map(|transition| transition.publish_now());
        drop(detached);
        self.deliver(delivery);
        published
            .transpose()
            .map_err(WidgetParentError::into_widget_error)?;
        Ok(())
    }

    fn child_visibility_changed(
        &self,
        id: StackChildId,
        public_notification: bool,
    ) -> Result<(), StackError> {
        let owner_visible = self.owner_visible();
        self.ensure_child(id)?;
        self.commit(StackChangeKind::ChildVisibility, |snapshot| {
            let public_visible = snapshot
                .child(id)
                .ok_or(StackError::MissingChild)?
                .public_visible;
            let mut intents = Intents::default();
            if public_notification
                && ((snapshot.visible_child.is_none() && public_visible)
                    || (snapshot.visible_child == Some(id) && !public_visible))
            {
                let transition = snapshot.transition;
                let requested = public_visible.then_some(id);
                intents = switch_page(snapshot, requested, transition, owner_visible);
            }
            // GTK's notify::visible path clears an outgoing page even when its
            // new public value is true. Shared-flag reconciliation does not.
            if public_notification && snapshot.outgoing_child == Some(id) {
                set_flag(snapshot, Some(id), false);
                snapshot.outgoing_child = None;
                snapshot.outgoing_size = None;
            }
            Ok(intents)
        })
    }

    /// Select an exact public-visible page. Hidden pages are a source-like no-op.
    pub fn set_visible_child(&self, id: StackChildId) -> Result<(), StackError> {
        self.select(id, self.transition_type())
    }

    fn select(&self, id: StackChildId, transition: StackTransitionType) -> Result<(), StackError> {
        self.ensure_child(id)?;
        let owner_visible = self.owner_visible();
        self.commit(StackChangeKind::Selection, |snapshot| {
            if !snapshot.child(id).is_some_and(|child| child.public_visible) {
                return Ok(Intents::default());
            }
            Ok(switch_page(snapshot, Some(id), transition, owner_visible))
        })
    }

    /// Select the first matching name; absent name is an explicit error.
    pub fn set_visible_child_name(&self, name: &str) -> Result<(), StackError> {
        self.set_visible_child_full(name, self.transition_type())
    }

    /// Select using an explicit transition for this switch; stored policy remains.
    pub fn set_visible_child_full(
        &self,
        name: &str,
        transition: StackTransitionType,
    ) -> Result<(), StackError> {
        let id = self.child_by_name(name).ok_or(StackError::MissingChild)?.id;
        self.select(id, transition)
    }

    /// Explicit first-public-visible fallback; this cannot clear a nonempty stack.
    pub fn select_first_available(&self) -> Result<(), StackError> {
        let owner_visible = self.owner_visible();
        self.commit(StackChangeKind::Selection, |snapshot| {
            let transition = snapshot.transition;
            Ok(switch_page(snapshot, None, transition, owner_visible))
        })
    }

    pub fn set_child_name(&self, id: StackChildId, name: Option<String>) -> Result<(), StackError> {
        validate_text(&name)?;
        self.edit_child(id, StackChildProperty::Name, move |child| child.name = name)
    }

    pub fn set_child_title(
        &self,
        id: StackChildId,
        title: Option<String>,
    ) -> Result<(), StackError> {
        validate_text(&title)?;
        self.edit_child(id, StackChildProperty::Title, move |child| {
            child.title = title
        })
    }

    pub fn set_child_icon_name(
        &self,
        id: StackChildId,
        icon_name: Option<String>,
    ) -> Result<(), StackError> {
        validate_text(&icon_name)?;
        self.edit_child(id, StackChildProperty::IconName, move |child| {
            child.icon_name = icon_name
        })
    }

    pub fn set_child_needs_attention(
        &self,
        id: StackChildId,
        needs_attention: bool,
    ) -> Result<(), StackError> {
        self.edit_child(id, StackChildProperty::NeedsAttention, move |child| {
            child.needs_attention = needs_attention
        })
    }

    // Metadata setters notify even for identical values, as GTK does.
    fn edit_child(
        &self,
        id: StackChildId,
        property: StackChildProperty,
        edit: impl FnOnce(&mut StackChildSnapshot),
    ) -> Result<(), StackError> {
        self.ensure_child(id)?;
        self.commit(StackChangeKind::ChildMetadata, |snapshot| {
            edit(
                snapshot
                    .children
                    .iter_mut()
                    .find(|child| child.id == id)
                    .ok_or(StackError::MissingChild)?,
            );
            Ok(Intents {
                child_notification: Some((id, property)),
                ..Intents::default()
            })
        })
    }

    /// Inserts before the page at the original index; negative or out-of-range means append. GTK's
    /// anchor behavior shifts the index by one moving forward; active transitions keep direction.
    pub fn set_child_position(&self, id: StackChildId, position: i32) -> Result<(), StackError> {
        self.ensure_child(id)?;
        self.commit(StackChangeKind::ChildMetadata, |snapshot| {
            let old = snapshot
                .children
                .iter()
                .position(|child| child.id == id)
                .ok_or(StackError::MissingChild)?;
            let target = usize::try_from(position)
                .ok()
                .filter(|index| *index < snapshot.children.len());
            if target == Some(old) || (target.is_none() && old + 1 == snapshot.children.len()) {
                return Ok(Intents::default());
            }
            let page = snapshot.children.remove(old);
            let index = target
                .map(|index| if index > old { index - 1 } else { index })
                .unwrap_or(snapshot.children.len());
            snapshot.children.insert(index, page);
            Ok(Intents {
                child_notification: Some((id, StackChildProperty::Position)),
                ..Intents::default()
            })
        })
    }

    /// Set both axes using GTK's conjunction guard: requesting false when either
    /// axis is already false is a no-op, even if the other axis remains true.
    pub fn set_homogeneous(&self, homogeneous: bool) -> Result<(), StackError> {
        let visible = self.inner.widget.is_visible();
        self.commit(StackChangeKind::Policy, |snapshot| {
            if (snapshot.horizontal_homogeneous && snapshot.vertical_homogeneous) == homogeneous {
                return Ok(Intents::default());
            }
            snapshot.horizontal_homogeneous = homogeneous;
            snapshot.vertical_homogeneous = homogeneous;
            Ok(Intents {
                resize: visible,
                homogeneous_notify: true,
                ..Intents::default()
            })
        })
    }

    /// Change one homogeneous axis; a locally visible owner requests resize.
    pub fn set_axis_homogeneous(
        &self,
        axis: WidgetLayoutAxis,
        homogeneous: bool,
    ) -> Result<(), StackError> {
        let visible = self.inner.widget.is_visible();
        self.commit(StackChangeKind::Policy, |snapshot| {
            let slot = match axis {
                WidgetLayoutAxis::Horizontal => &mut snapshot.horizontal_homogeneous,
                WidgetLayoutAxis::Vertical => &mut snapshot.vertical_homogeneous,
            };
            let changed = *slot != homogeneous;
            *slot = homogeneous;
            Ok(Intents {
                resize: changed && visible,
                ..Intents::default()
            })
        })
    }

    fn set_policy(&self, edit: impl FnOnce(&mut StackSnapshot)) -> Result<(), StackError> {
        self.commit(StackChangeKind::Policy, |snapshot| {
            edit(snapshot);
            Ok(Intents::default())
        })
    }

    /// Store interpolation policy without queuing a source resize.
    pub fn set_interpolate_size(&self, interpolate: bool) -> Result<(), StackError> {
        self.set_policy(|snapshot| snapshot.interpolate_size = interpolate)
    }

    /// Store next-switch transition without restarting the captured active type.
    pub fn set_transition_type(&self, transition: StackTransitionType) -> Result<(), StackError> {
        self.set_policy(|snapshot| snapshot.transition = transition)
    }

    pub fn set_transition_duration(&self, duration_ms: u32) -> Result<(), StackError> {
        self.set_policy(|snapshot| snapshot.duration_ms = duration_ms)
    }

    /// A running transition retains its captured RTL resolution.
    pub fn set_direction(&self, direction: WidgetLayoutDirection) -> Result<(), StackError> {
        self.set_policy(|snapshot| snapshot.direction = direction)
    }

    /// Animation preference for future switches, without stopping a tick.
    pub fn set_animations_enabled(&self, enabled: bool) -> Result<(), StackError> {
        self.set_policy(|snapshot| snapshot.animations_enabled = enabled)
    }

    /// Unmap completes and conceals outgoing content immediately; GTK completes on its next tick.
    pub fn set_mapped(&self, mapped: bool) -> Result<(), StackError> {
        self.live()?;
        if mapped && !self.inner.widget.is_effectively_visible() {
            return Err(StackError::CannotMapHidden);
        }
        self.set_policy(|snapshot| {
            snapshot.mapped = mapped;
            if !mapped {
                finish_transition(snapshot);
            }
        })
    }

    /// Advances a monotonic frame: first tick skips, second anchors, later ticks add
    /// delta/duration. Backwards timestamps are rejected.
    pub fn advance_frame(&self, now_ns: u64) -> Result<(), StackError> {
        self.live()?;
        if self
            .inner
            .state
            .borrow()
            .last_observed_ns
            .is_some_and(|previous| now_ns < previous)
        {
            return Err(StackError::TimeWentBackwards);
        }
        let animations_enabled = self.widget().setting_boolean("gtk-enable-animations", true);
        self.commit(StackChangeKind::Progress, |after| {
            let running = after.animation.is_some();
            if let Some(animation) = after.animation.as_mut() {
                if !animation.first_frame_skipped {
                    animation.first_frame_skipped = true;
                } else {
                    if let Some(previous) = animation.last_frame_ns {
                        animation.iteration +=
                            (now_ns - previous) as f64 / animation.duration_ns as f64;
                    }
                    animation.last_frame_ns = Some(now_ns);
                }
                if !after.mapped
                    || !animations_enabled
                    || animation.iteration > COMPLETE_STACK_ITERATION
                {
                    finish_transition(after);
                }
            }
            Ok(Intents {
                draw: running,
                resize: running && (!after.horizontal_homogeneous || !after.vertical_homogeneous),
                ..Intents::default()
            })
        })?;
        self.inner.state.borrow_mut().last_observed_ns = Some(now_ns);
        Ok(())
    }

    pub fn connect_changed(&self, callback: impl Fn(&StackChangeKind) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.inner.changed.disconnect(handler)
    }

    /// Renaming the selected page also notifies visible-child-name.
    pub fn connect_property_notified(
        &self,
        callback: impl Fn(&StackPropertyNotification) + 'static,
    ) -> HandlerId {
        self.inner.property_notified.connect(callback)
    }

    pub fn disconnect_property_notified(&self, handler: HandlerId) -> bool {
        self.inner.property_notified.disconnect(handler)
    }

    pub fn connect_child_property_notified(
        &self,
        callback: impl Fn(&StackChildPropertyNotification) + 'static,
    ) -> HandlerId {
        self.inner.child_property_notified.connect(callback)
    }

    pub fn disconnect_child_property_notified(&self, handler: HandlerId) -> bool {
        self.inner.child_property_notified.disconnect(handler)
    }

    fn destroy_children(&self) {
        let (delivery, handlers) = {
            let mut state = self.inner.state.borrow_mut();
            let before = state.snapshot.clone();
            let mut after = before.clone();
            after.children.clear();
            after.visible_child = None;
            after.outgoing_child = None;
            after.outgoing_size = None;
            after.animation = None;
            after.mapped = false;
            for child in &before.children {
                child.widget.release_container_parent(state.owner);
            }
            let handlers = std::mem::take(&mut state.handlers);
            let delivery = Self::finish_locked(
                &mut state,
                before,
                after,
                StackChangeKind::Destroyed,
                Intents::default(),
                None,
                None,
            )
            .expect("empty stack cleanup has no fallible child flags");
            (delivery, handlers)
        };
        for child in &delivery.before.children {
            if let Some(handler) = handlers.get(&child.id) {
                child.widget.disconnect_changed(*handler);
            }
            child.widget.destroy();
        }
        self.deliver(delivery);
    }
}

#[derive(Debug)]
pub enum StackLayoutError {
    Stack(StackError),
    Widget(WidgetError),
    Class(WidgetClassError),
    Surface(crate::surface::SurfaceError),
    Composition(StackCompositionError),
    Request(LayoutError),
    Geometry(GeometryError),
    Style(crate::style_context::StyleContextError),
    Native(crate::widget::WidgetNativeError),
    InvalidConstraint,
    ArithmeticOverflow,
}

impl From<crate::style_context::StyleContextError> for StackLayoutError {
    fn from(error: crate::style_context::StyleContextError) -> Self {
        Self::Style(error)
    }
}

impl From<crate::widget::WidgetStyleError> for StackLayoutError {
    fn from(error: crate::widget::WidgetStyleError) -> Self {
        Self::Class(WidgetClassError::Style(Box::new(error)))
    }
}

impl From<crate::widget::WidgetNativeError> for StackLayoutError {
    fn from(error: crate::widget::WidgetNativeError) -> Self {
        Self::Native(error)
    }
}

impl From<StackError> for StackLayoutError {
    fn from(error: StackError) -> Self {
        Self::Stack(error)
    }
}

impl From<WidgetError> for StackLayoutError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<WidgetClassError> for StackLayoutError {
    fn from(error: WidgetClassError) -> Self {
        Self::Class(error)
    }
}

impl From<LayoutError> for StackLayoutError {
    fn from(error: LayoutError) -> Self {
        Self::Request(error)
    }
}

impl From<GeometryError> for StackLayoutError {
    fn from(error: GeometryError) -> Self {
        Self::Geometry(error)
    }
}

impl fmt::Display for StackLayoutError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "stack layout rejected: {self:?}")
    }
}

impl std::error::Error for StackLayoutError {}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct StackTranslation {
    pub x: i32,
    pub y: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StackPageRole {
    Outgoing,
    Incoming,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StackComposition {
    IncomingOnly,
    OutgoingThenIncoming,
    IncomingThenOutgoing,
    AdditiveCrossfade,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StackSurfaceOrigin {
    CapturedAllocation,
    ContentOrigin,
}

/// Slide/over offsets are relative to the outgoing image's allocation, under offsets to the
/// content origin.
#[derive(Clone, Debug, PartialEq)]
pub struct StackTransitionGeometry {
    pub transition: StackTransitionType,
    pub progress: f64,
    pub eased_progress: f64,
    pub bin_translation: StackTranslation,
    pub outgoing_translation: StackTranslation,
    pub outgoing_origin: StackSurfaceOrigin,
    pub incoming_clip: Option<PixelRect>,
    pub incoming_opacity: f64,
    pub outgoing_opacity: f64,
    pub composition: StackComposition,
}

/// Pages are allocated at dispatch, in bin-window coordinates as GTK does; parent bounds are
/// stack-window bounds including bin movement, and clips are intersections.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StackPageAllocation {
    pub child: StackChildId,
    pub role: StackPageRole,
    pub dispatch: PixelRect,
    pub parent_bounds: PixelRect,
    pub clip: Option<PixelRect>,
    pub drawable: bool,
}

/// Logical-pixel content and page rectangles of the last allocation.
#[derive(Clone, Debug, PartialEq)]
pub struct StackGeometry {
    pub content: PixelRect,
    pub bin: PixelRect,
    pub pages: Vec<StackPageAllocation>,
    pub transition: StackTransitionGeometry,
    pub drawable: bool,
}

fn narrow(value: i64) -> Result<i32, StackLayoutError> {
    i32::try_from(value).map_err(|_| StackLayoutError::ArithmeticOverflow)
}

fn widget_request(
    widget: &WidgetState,
    axis: WidgetLayoutAxis,
    for_size: Option<u32>,
) -> Result<RequestedSize, StackLayoutError> {
    let request = match (axis, for_size) {
        (WidgetLayoutAxis::Horizontal, None) => widget.get_preferred_width(),
        (WidgetLayoutAxis::Vertical, None) => widget.get_preferred_height(),
        (WidgetLayoutAxis::Horizontal, Some(height)) => {
            widget.get_preferred_width_for_height(height as i32)
        }
        (WidgetLayoutAxis::Vertical, Some(width)) => {
            widget.get_preferred_height_for_width(width as i32)
        }
    }?;
    let size = |value: i32| u32::try_from(value).map_err(|_| StackLayoutError::InvalidConstraint);
    Ok(RequestedSize::new(
        size(request.minimum)?,
        size(request.natural)?,
    )?)
}

fn transition_geometry(
    snapshot: &StackSnapshot,
    content: PixelRect,
) -> Result<StackTransitionGeometry, StackLayoutError> {
    let animation = snapshot.animation;
    let transition = animation.map_or(StackTransitionType::None, |animation| animation.transition);
    let progress = animation.map_or(COMPLETE_STACK_ITERATION, |animation| {
        animation.iteration.clamp(0.0, COMPLETE_STACK_ITERATION)
    });
    let eased_progress = animation.map_or(
        COMPLETE_STACK_ITERATION,
        StackAnimationSnapshot::eased_progress,
    );
    let remaining = COMPLETE_STACK_ITERATION - eased_progress;
    let width = i64::from(content.width());
    let height = i64::from(content.height());
    let (mut bin_x, mut bin_y, mut outgoing_x, mut outgoing_y) = (0, 0, 0, 0);
    let mut reveal = content;
    let mut outgoing_origin = StackSurfaceOrigin::CapturedAllocation;
    let mut incoming_opacity = 1.0;
    let mut outgoing_opacity = 1.0;
    let mut composition = StackComposition::OutgoingThenIncoming;
    let under = StackComposition::IncomingThenOutgoing;
    use StackTransitionType as T;
    match transition {
        T::Crossfade => {
            composition = StackComposition::AdditiveCrossfade;
            incoming_opacity = progress;
            outgoing_opacity = COMPLETE_STACK_ITERATION - progress;
        }
        T::SlideLeft | T::OverLeft => {
            bin_x = (width as f64 * remaining) as i64;
            if transition == T::SlideLeft {
                outgoing_x = bin_x - width;
            }
        }
        T::SlideRight | T::OverRight => {
            bin_x = (-width as f64 * remaining) as i64;
            if transition == T::SlideRight {
                outgoing_x = bin_x + width;
            }
        }
        T::SlideUp | T::OverUp => {
            bin_y = (height as f64 * remaining) as i64;
            if transition == T::SlideUp {
                outgoing_y = bin_y - height;
            }
        }
        T::SlideDown | T::OverDown => {
            bin_y = (-height as f64 * remaining) as i64;
            if transition == T::SlideDown {
                outgoing_y = bin_y + height;
            }
        }
        T::UnderDown => {
            let extent = (height as f64 * eased_progress) as u32;
            reveal = PixelRect::new(content.x(), content.y(), content.width(), extent)?;
            outgoing_y = i64::from(extent);
            outgoing_origin = StackSurfaceOrigin::ContentOrigin;
            composition = under;
        }
        T::UnderUp => {
            let offset = (height as f64 * remaining) as i64;
            let (y, extent) = (content.y() + offset, (height - offset) as u32);
            reveal = PixelRect::new(content.x(), y, content.width(), extent)?;
            outgoing_y = offset - height;
            outgoing_origin = StackSurfaceOrigin::ContentOrigin;
            composition = under;
        }
        T::UnderLeft => {
            let offset = (width as f64 * remaining) as i64;
            let (x, extent) = (content.x() + offset, (width - offset) as u32);
            reveal = PixelRect::new(x, content.y(), extent, content.height())?;
            outgoing_x = offset - width;
            outgoing_origin = StackSurfaceOrigin::ContentOrigin;
            composition = under;
        }
        T::UnderRight => {
            let extent = (width as f64 * eased_progress) as u32;
            reveal = PixelRect::new(content.x(), content.y(), extent, content.height())?;
            outgoing_x = i64::from(extent);
            outgoing_origin = StackSurfaceOrigin::ContentOrigin;
            composition = under;
        }
        // Compound types are resolved when switching; None draws only the incoming page.
        _ => {
            composition = StackComposition::IncomingOnly;
            outgoing_opacity = 0.0;
        }
    }
    if composition == StackComposition::OutgoingThenIncoming {
        if let (Some(id), Some(size)) = (snapshot.outgoing_child, snapshot.outgoing_size) {
            let child = snapshot.child(id).ok_or(StackError::MissingChild)?;
            let difference = i64::from(size.height) - height;
            match child.widget.vertical_alignment_with_baseline() {
                WidgetAlignment::End if difference > 0 => outgoing_y -= difference,
                WidgetAlignment::Center => outgoing_y -= difference / STACK_CENTER_DIVISOR,
                _ => {}
            }
        }
    }
    Ok(StackTransitionGeometry {
        transition,
        progress,
        eased_progress,
        bin_translation: StackTranslation {
            x: narrow(bin_x)?,
            y: narrow(bin_y)?,
        },
        outgoing_translation: StackTranslation {
            x: narrow(outgoing_x)?,
            y: narrow(outgoing_y)?,
        },
        outgoing_origin,
        incoming_clip: (!reveal.is_empty()).then_some(reveal),
        incoming_opacity,
        outgoing_opacity,
        composition,
    })
}

// GtkStackAccessible: only the visible page is a child, and container add/remove are not
// reported; visible-page replacement is emitted by the switch delivery.
struct StackAccessibleClass(WeakStack);

impl crate::accessibility::AccessibleClass for StackAccessibleClass {
    fn n_children(
        &self,
        _accessible: &crate::accessibility::Accessible,
    ) -> Result<usize, crate::accessibility::CellAccessibleError> {
        let visible = self
            .0
            .upgrade()
            .is_some_and(|stack| stack.read(|state| state.visible_child.is_some()));
        Ok(usize::from(visible))
    }

    fn ref_child(
        &self,
        _accessible: &crate::accessibility::Accessible,
        index: i32,
    ) -> Result<Option<crate::accessibility::Accessible>, crate::accessibility::CellAccessibleError>
    {
        let page =
            self.0.upgrade().filter(|_| index == 0).and_then(|stack| {
                stack.read(|state| state.selected().map(|page| page.widget.clone()))
            });
        page.map(|page| page.get_accessible())
            .transpose()
            .map_err(|error| crate::accessibility::CellAccessibleError::Widget(Box::new(error)))
    }
}

struct StackWidgetClass(Weak<Inner>);

impl StackWidgetClass {
    fn owner(&self) -> Result<Stack, WidgetClassError> {
        self.0
            .upgrade()
            .map(|inner| Stack { inner })
            .ok_or(WidgetClassError::StaleOperation)
    }

    fn native_owner(&self) -> Result<Stack, crate::widget::WidgetNativeError> {
        self.owner()
            .map_err(|_| crate::widget::WidgetNativeError::StaleOperation)
    }

    fn measure(
        &self,
        axis: WidgetLayoutAxis,
        constraint: i32,
    ) -> crate::widget_layout::WidgetAxisSize {
        let result = self.owner().ok().and_then(|owner| {
            let for_size = u32::try_from(constraint).ok();
            owner.measure(axis, for_size).ok()
        });
        match result {
            Some(size) => crate::widget_layout::WidgetAxisSize {
                minimum: size.minimum() as i32,
                natural: size.natural() as i32,
            },
            None => crate::widget_layout::WidgetAxisSize {
                minimum: -1,
                natural: -1,
            },
        }
    }
}

impl crate::widget::WidgetClass for StackWidgetClass {
    fn get_request_mode(&self, _widget: &WidgetState) -> crate::widget_layout::WidgetRequestMode {
        use crate::widget_layout::WidgetRequestMode as M;
        let Ok(owner) = self.owner() else {
            return M::ConstantSize;
        };
        let mut height_for_width = 0;
        let mut width_for_height = 0;
        for child in &owner.snapshot().children {
            match child.widget.request_mode() {
                Ok(M::HeightForWidth) => height_for_width += 1,
                Ok(M::WidthForHeight) => width_for_height += 1,
                Ok(M::ConstantSize) => {}
                Err(_) => return M::ConstantSize,
            }
        }
        if height_for_width == 0 && width_for_height == 0 {
            M::ConstantSize
        } else if width_for_height > height_for_width {
            M::WidthForHeight
        } else {
            M::HeightForWidth
        }
    }

    fn get_preferred_width(&self, _widget: &WidgetState) -> crate::widget_layout::WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal, -1)
    }

    fn get_preferred_height(&self, _widget: &WidgetState) -> crate::widget_layout::WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical, -1)
    }

    fn get_preferred_width_for_height(
        &self,
        _widget: &WidgetState,
        height: i32,
    ) -> crate::widget_layout::WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal, height)
    }

    fn get_preferred_height_for_width(
        &self,
        _widget: &WidgetState,
        width: i32,
    ) -> crate::widget_layout::WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical, width)
    }

    fn adjust_size_request(
        &self,
        widget: &WidgetState,
        axis: WidgetLayoutAxis,
        request: crate::widget_layout::WidgetAxisSize,
    ) -> Result<crate::widget_layout::WidgetAxisSize, crate::widget_layout::WidgetLayoutError> {
        crate::container::adjust_container_size_request(widget, axis, request)
    }

    fn adjust_size_allocation(
        &self,
        widget: &WidgetState,
        axis: WidgetLayoutAxis,
        allocation: crate::widget_layout::WidgetAxisAllocation,
    ) -> Result<crate::widget_layout::WidgetAxisAllocation, crate::widget_layout::WidgetLayoutError>
    {
        crate::container::adjust_container_size_allocation(widget, axis, allocation)
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        rectangle: crate::geometry::GdkRectangle,
        _baseline: i32,
    ) -> Result<(), WidgetClassError> {
        let owner = self.owner()?;
        widget.set_allocation(rectangle)?;
        owner
            .allocate_widgets(rectangle)
            .map_err(|error| WidgetClassError::Drawing(Box::new(error)))
    }

    fn realize(&self, _widget: &WidgetState) -> Result<(), crate::widget::WidgetNativeError> {
        self.native_owner()?.realize_native()
    }

    // GTK map: the container maps its pages, then the view window is shown.
    fn map<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let request = widget.map_container_default().await?;
            let owner = self.native_owner()?;
            if let Some((view, _)) = owner.native_windows() {
                view.show().await?;
            }
            owner.set_mapped(true).map_err(|_| {
                crate::widget::WidgetNativeError::Widget(WidgetError::HierarchyUnavailable)
            })?;
            widget.queue_allocate()?;
            widget.queue_draw()?;
            Ok(request)
        })
    }

    // GTK unmap: the view window is hidden before the container unmaps its pages.
    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let owner = self.native_owner()?;
            let mut first = None;
            if let Some((view, _)) = owner.native_windows() {
                first = Some(view.hide().await?);
            }
            owner.set_mapped(false).map_err(|_| {
                crate::widget::WidgetNativeError::Widget(WidgetError::HierarchyUnavailable)
            })?;
            Ok(first.or(widget.unmap_container_default().await?))
        })
    }

    fn unrealize<'a>(
        &'a self,
        _widget: &'a WidgetState,
    ) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(async move { self.native_owner()?.unrealize_native().await })
    }

    fn direction_changed(&self, widget: &WidgetState, _previous: WidgetLayoutDirection) {
        if let Ok(owner) = self.owner() {
            let _ = owner.set_direction(widget.direction());
        }
        let _ = widget.queue_resize();
    }

    // GTK css gadget draw: background and border of the stack node, then the pages clipped to the
    // content box (the view window), composed from the live tracker while a transition runs.
    fn draw_checked(&self, draw: &crate::widget::WidgetDraw) -> Result<bool, WidgetClassError> {
        let owner = self.owner()?;
        let drawing = |error: StackLayoutError| WidgetClassError::Drawing(Box::new(error));
        owner.draw_box(&draw.context).map_err(drawing)?;
        let content = owner
            .content_box(owner.widget().allocation())
            .map_err(drawing)?;
        if owner.transition_running() {
            let geometry = owner
                .plan_geometry(&owner.snapshot(), content)
                .map_err(drawing)?;
            return owner
                .draw_transition(draw, &geometry)
                .map(|()| false)
                .map_err(drawing);
        }
        let Some(clip) = draw.context.clip.intersection(content) else {
            return Ok(false);
        };
        let mut clipped = draw.clone();
        clipped.context.clip = clip;
        crate::container::draw_container_children(&clipped)
    }
}

impl Stack {
    // GTK css gadget measure: the opposite constraint loses its extents, the content request is
    // raised to the CSS minimum, then margin, border and padding are added.
    fn measure(
        &self,
        axis: WidgetLayoutAxis,
        for_size: Option<u32>,
    ) -> Result<RequestedSize, StackLayoutError> {
        let extents = self.box_extents()?;
        let (extra, opposite, minimum) = match axis {
            WidgetLayoutAxis::Horizontal => (
                extents.insets.left + extents.insets.right,
                extents.insets.top + extents.insets.bottom,
                extents.minimum_width,
            ),
            WidgetLayoutAxis::Vertical => (
                extents.insets.top + extents.insets.bottom,
                extents.insets.left + extents.insets.right,
                extents.minimum_height,
            ),
        };
        let content =
            self.measure_content(axis, for_size.map(|size| size.saturating_sub(opposite)))?;
        let finish = |value: u32| {
            value
                .max(minimum)
                .checked_add(extra)
                .filter(|value| *value <= MAX_PIXEL_COUNT)
                .ok_or(StackLayoutError::ArithmeticOverflow)
        };
        Ok(RequestedSize::new(
            finish(content.minimum())?,
            finish(content.natural())?,
        )?)
    }

    fn measure_content(
        &self,
        axis: WidgetLayoutAxis,
        for_size: Option<u32>,
    ) -> Result<RequestedSize, StackLayoutError> {
        let snapshot = self.snapshot();
        let homogeneous = match axis {
            WidgetLayoutAxis::Horizontal => snapshot.horizontal_homogeneous,
            WidgetLayoutAxis::Vertical => snapshot.vertical_homogeneous,
        };
        let mut requests = Vec::new();
        for child in &snapshot.children {
            if !child.public_visible || (!homogeneous && Some(child.id) != snapshot.visible_child) {
                continue;
            }
            requests.push(StackChildRequest {
                id: child.id,
                request: widget_request(&child.widget, axis, for_size)?,
            });
        }
        Ok(snapshot.preferred_request(axis, &requests)?)
    }

    // Outgoing page: minimum width, then height-for-width; incoming page fills the content.
    fn plan_geometry(
        &self,
        snapshot: &StackSnapshot,
        content: PixelRect,
    ) -> Result<StackGeometry, StackLayoutError> {
        let transition = transition_geometry(snapshot, content)?;
        let bin = content.translated(
            i64::from(transition.bin_translation.x),
            i64::from(transition.bin_translation.y),
        )?;
        let drawable = snapshot.mapped && self.widget().is_effectively_visible();
        let page =
            |child: &StackChildSnapshot, role, dispatch: PixelRect, viewport: Option<PixelRect>| {
                let parent_bounds = dispatch.translated(bin.x(), bin.y())?;
                Ok::<_, StackLayoutError>(StackPageAllocation {
                    child: child.id,
                    role,
                    dispatch,
                    parent_bounds,
                    clip: viewport.and_then(|viewport| parent_bounds.intersection(viewport)),
                    drawable: drawable && child.public_visible && child.child_visible,
                })
            };
        let mut pages = Vec::new();
        if let Some(child) = snapshot.outgoing_child.and_then(|id| snapshot.child(id)) {
            let horizontal = WidgetLayoutAxis::Horizontal;
            let width = widget_request(&child.widget, horizontal, None)?
                .minimum()
                .max(content.width());
            let height = widget_request(&child.widget, WidgetLayoutAxis::Vertical, Some(width))?
                .minimum()
                .max(content.height());
            let dispatch = PixelRect::new(0, 0, width, height)?;
            pages.push(page(
                child,
                StackPageRole::Outgoing,
                dispatch,
                Some(content),
            )?);
        }
        if let Some(child) = snapshot.selected() {
            let request = widget_request(
                &child.widget,
                WidgetLayoutAxis::Vertical,
                Some(content.width()),
            )?;
            let height = if snapshot.interpolate_size {
                request.natural().max(content.height())
            } else {
                content.height()
            };
            let excess = i64::from(height) - i64::from(content.height());
            let y = match child.widget.vertical_alignment_with_baseline() {
                WidgetAlignment::End => -excess,
                WidgetAlignment::Center => -excess / STACK_CENTER_DIVISOR,
                _ => 0,
            };
            let dispatch = PixelRect::new(0, y, content.width(), height)?;
            let clip = transition
                .incoming_clip
                .and_then(|clip| clip.intersection(content));
            pages.push(page(child, StackPageRole::Incoming, dispatch, clip)?);
        }
        Ok(StackGeometry {
            content,
            bin,
            pages,
            transition,
            drawable,
        })
    }

    fn allocate_widgets(
        &self,
        rectangle: crate::geometry::GdkRectangle,
    ) -> Result<(), StackLayoutError> {
        let content = self.content_box(rectangle)?;
        let snapshot = self.snapshot();
        let geometry = self.plan_geometry(&snapshot, content)?;
        let mut sizes = Vec::new();
        for page in &geometry.pages {
            let child = snapshot.child(page.child).ok_or(StackError::MissingChild)?;
            let bounds = page.dispatch;
            child.widget.size_allocate(crate::geometry::GdkRectangle {
                x: narrow(bounds.x())?,
                y: narrow(bounds.y())?,
                width: bounds.width() as i32,
                height: bounds.height() as i32,
            })?;
            let actual = child.widget.allocation();
            let width = (actual.width.max(0) as u32).min(MAX_PIXEL_COUNT);
            let height = (actual.height.max(0) as u32).min(MAX_PIXEL_COUNT);
            sizes.push((child.id, StackChildSize { width, height }));
        }
        self.commit(StackChangeKind::Allocation, |snapshot| {
            for (id, size) in &sizes {
                if let Some(child) = snapshot.children.iter_mut().find(|child| child.id == *id) {
                    child.allocated_size = *size;
                }
            }
            Ok(Intents::default())
        })?;
        self.configure_native()?;
        Ok(())
    }

    fn capture_page_raster(
        &self,
        child: &StackChildSnapshot,
        draw: &crate::widget::WidgetDraw,
    ) -> Result<StackPageRaster, StackLayoutError> {
        let allocation = child.widget.allocation();
        let logical = PixelRect::new(
            0,
            0,
            u32::try_from(allocation.width).map_err(|_| StackLayoutError::InvalidConstraint)?,
            u32::try_from(allocation.height).map_err(|_| StackLayoutError::InvalidConstraint)?,
        )?;
        let scale = draw.context.device_scale();
        let physical = scale
            .snap_rect(logical)
            .map_err(|_| StackLayoutError::ArithmeticOverflow)?;
        let dimensions =
            crate::geometry::PixelDimensions::new(physical.width(), physical.height())?;
        let target = Rc::new(RefCell::new(
            crate::surface::CpuSurface::new(dimensions, crate::surface::RgbaPixel::TRANSPARENT)
                .map_err(StackLayoutError::Surface)?,
        ));
        let transform = crate::vector_transform::VectorTransform::translation(
            -f64::from(allocation.x),
            -f64::from(allocation.y),
        )
        .and_then(|transform| {
            transform.then(crate::vector_transform::VectorTransform::from_scale(scale))
        })
        .map_err(|_| StackLayoutError::ArithmeticOverflow)?;
        let context = crate::widget::WidgetDrawContext::from_device_transform(
            target.clone(),
            dimensions.bounds(),
            transform,
            scale,
            draw.context.output_profile(),
            None,
        )
        .map_err(|_| StackLayoutError::ArithmeticOverflow)?
        .with_widget_renderer(&self.widget());
        let result = child.widget.draw_checked(&context);
        drop(context);
        result?;
        let surface = Rc::try_unwrap(target)
            .map_err(|_| StackLayoutError::InvalidConstraint)?
            .into_inner();
        Ok(StackPageRaster {
            surface: StackPageSurface {
                child: child.id,
                image: Arc::new(crate::image::ImagePixels::new(
                    surface,
                    draw.context.output_profile(),
                )),
                captured_x: i64::from(allocation.x),
                captured_y: i64::from(allocation.y),
            },
            scale,
        })
    }

    // The outgoing raster is captured once per transition and reused on later frames.
    fn draw_transition(
        &self,
        draw: &crate::widget::WidgetDraw,
        geometry: &StackGeometry,
    ) -> Result<(), StackLayoutError> {
        if geometry.content.is_empty() || !geometry.drawable {
            return Ok(());
        }
        let snapshot = self.snapshot();
        let mut rasters = Vec::new();
        for page in geometry.pages.iter().filter(|page| page.drawable) {
            let outgoing = page.role == StackPageRole::Outgoing;
            let cached = self
                .inner
                .outgoing_raster
                .borrow()
                .clone()
                .filter(|raster| outgoing && raster.surface.child == page.child);
            let raster = match cached {
                Some(raster) => raster,
                None => {
                    let child = snapshot.child(page.child).ok_or(StackError::MissingChild)?;
                    let raster = self.capture_page_raster(child, draw)?;
                    if outgoing {
                        self.inner.outgoing_raster.replace(Some(raster.clone()));
                    }
                    raster
                }
            };
            rasters.push(raster);
        }
        let x = geometry.content.x();
        let y = geometry.content.y();
        let mut local = geometry.clone();
        local.content = local.content.translated(-x, -y)?;
        local.bin = local.bin.translated(-x, -y)?;
        local.transition.incoming_clip = local
            .transition
            .incoming_clip
            .map(|clip| clip.translated(-x, -y))
            .transpose()?;
        for page in &mut local.pages {
            page.parent_bounds = page.parent_bounds.translated(-x, -y)?;
            page.clip = page.clip.map(|clip| clip.translated(-x, -y)).transpose()?;
        }
        let scale = draw.context.device_scale();
        let physical = scale
            .snap_rect(local.content)
            .map_err(|_| StackLayoutError::ArithmeticOverflow)?;
        let dimensions =
            crate::geometry::PixelDimensions::new(physical.width(), physical.height())?;
        let mut target =
            crate::surface::CpuSurface::new(dimensions, crate::surface::RgbaPixel::TRANSPARENT)
                .map_err(StackLayoutError::Surface)?;
        local
            .compose_scaled(&rasters, &mut target, draw.context.output_profile(), scale)
            .map_err(StackLayoutError::Composition)?;
        let pixels = crate::image::ImagePixels::new(target, draw.context.output_profile());
        draw.context
            .paint_scaled_pixels(&pixels, geometry.content, geometry.content)
            .map(|_| ())
            .map_err(|error| StackLayoutError::Composition(StackCompositionError::Image(error)))
    }

    fn synchronize_frame_tick(&self) -> Result<(), WidgetError> {
        if self.widget().is_destroyed() || !self.transition_running() {
            if let Some(tick) = self.inner.tick.take() {
                self.widget().remove_tick_callback(tick);
            }
            return Ok(());
        }
        if self.inner.tick.get().is_some() {
            return Ok(());
        }
        let weak = self.downgrade();
        let tick = self.widget().add_tick_callback(move |event| {
            let Some(stack) = weak.upgrade() else {
                return false;
            };
            if !stack.transition_running() {
                stack.inner.tick.set(None);
                return false;
            }
            let time = event.clock.get_frame_time().ok().and_then(|time| {
                u64::try_from(time)
                    .ok()?
                    .checked_mul(STACK_NS_PER_MICROSECOND)
            });
            if let Some(time) = time {
                let _ = stack.advance_frame(time);
            }
            stack.transition_running()
        })?;
        self.inner.tick.set(Some(tick));
        Ok(())
    }
}

// GtkStack realize: the stack keeps its parent's window; a view window over the content box clips
// the pages and a bin window inside it parents them and moves during slide and over transitions.
struct StackNativeWindows {
    view: crate::gdk_window::GdkWindow,
    bin: crate::gdk_window::GdkWindow,
}

impl Drop for StackNativeWindows {
    fn drop(&mut self) {
        let _ = self.bin.destroy_queued();
        let _ = self.view.destroy_queued();
    }
}

// CSS gadget box of the stack node: margin, border and padding per side and content minimums.
#[derive(Clone, Copy)]
struct StackBoxExtents {
    insets: crate::widget_paint::WidgetPaintPadding,
    minimum_width: u32,
    minimum_height: u32,
}

const STACK_OPPOSITE_EDGES: u32 = 2;

impl Stack {
    fn box_extents(&self) -> Result<StackBoxExtents, StackLayoutError> {
        let style = self.widget().get_style_context()?.capture()?;
        let computed = style.computed();
        let inset = |margin: i32, padding: u32| {
            u32::try_from(
                (i64::from(margin) + i64::from(padding) + i64::from(computed.border_width)).max(0),
            )
            .ok()
            .filter(|value| *value <= MAX_PIXEL_COUNT)
            .ok_or(StackLayoutError::ArithmeticOverflow)
        };
        Ok(StackBoxExtents {
            insets: crate::widget_paint::WidgetPaintPadding {
                left: inset(computed.margin.left, computed.padding.left)?,
                right: inset(computed.margin.right, computed.padding.right)?,
                top: inset(computed.margin.top, computed.padding.top)?,
                bottom: inset(computed.margin.bottom, computed.padding.bottom)?,
            },
            minimum_width: computed.minimum_width,
            minimum_height: computed.minimum_height,
        })
    }

    // Content box in the stack's window coordinates; undersized allocations clamp to empty.
    fn content_box(
        &self,
        allocation: crate::geometry::GdkRectangle,
    ) -> Result<PixelRect, StackLayoutError> {
        let insets = self.box_extents()?.insets;
        let size =
            |value: i32| u32::try_from(value).map_err(|_| StackLayoutError::InvalidConstraint);
        Ok(PixelRect::new(
            i64::from(allocation.x) + i64::from(insets.left),
            i64::from(allocation.y) + i64::from(insets.top),
            size(allocation.width)?.saturating_sub(insets.left + insets.right),
            size(allocation.height)?.saturating_sub(insets.top + insets.bottom),
        )?)
    }

    // Background color and gradient over the border box, then a uniform square border. Rounded,
    // shadowed or image borders belong to the shared CSS box renderer and are not painted here.
    fn draw_box(&self, context: &crate::widget::WidgetDrawContext) -> Result<(), StackLayoutError> {
        use crate::vector_path::FlattenOptions;
        use crate::vector_render::{VectorClipRect, VectorPaint, VectorPaintFill};
        let style = self.widget().get_style_context()?.capture()?;
        let style = style.computed();
        if !style.border_radii.is_right_angled() || style.check_uniform_border_paint().is_err() {
            return Ok(());
        }
        let allocation = self.widget().allocation();
        let margin = style.margin;
        let size =
            |value: i32| u32::try_from(value).map_err(|_| StackLayoutError::InvalidConstraint);
        let border_box = margin.inner_box(PixelRect::new(
            i64::from(allocation.x),
            i64::from(allocation.y),
            size(allocation.width)?,
            size(allocation.height)?,
        )?)?;
        let Some(clip) = context.clip.intersection(border_box) else {
            return Ok(());
        };
        let clip =
            VectorClipRect::from_rect(clip).map_err(|_| StackLayoutError::InvalidConstraint)?;
        let mut paints = style
            .background_fills(border_box, Some(clip))
            .map_err(|_| StackLayoutError::InvalidConstraint)?;
        let mut add = |rectangle: PixelRect, paint: VectorPaint| -> Result<(), StackLayoutError> {
            if rectangle.is_empty() {
                return Ok(());
            }
            let fill = crate::widget_paint::rectangle_fill(
                rectangle,
                style.background,
                FlattenOptions::default(),
            )
            .map_err(|_| StackLayoutError::InvalidConstraint)?;
            let mut fill = VectorPaintFill::from(fill);
            fill.paint = paint;
            paints.push(fill.with_clip(clip));
            Ok(())
        };
        let border = style
            .border_width
            .min(border_box.width() / STACK_OPPOSITE_EDGES)
            .min(border_box.height() / STACK_OPPOSITE_EDGES);
        if border != 0 {
            let (x, y) = (border_box.x(), border_box.y());
            let (width, height) = (border_box.width(), border_box.height());
            let side = height - border * STACK_OPPOSITE_EDGES;
            let edge = i64::from(border);
            for (x, y, width, height) in [
                (x, y, width, border),
                (x, border_box.bottom() - edge, width, border),
                (x, y + edge, border, side),
                (border_box.right() - edge, y + edge, border, side),
            ] {
                add(
                    PixelRect::new(x, y, width, height)?,
                    VectorPaint::Solid(style.border),
                )?;
            }
        }
        if paints.is_empty() {
            return Ok(());
        }
        context
            .paint_vector_paints(&paints)
            .map_err(|error| StackLayoutError::Class(WidgetClassError::Drawing(Box::new(error))))
    }

    // View and bin windows while realized.
    fn native_windows(
        &self,
    ) -> Option<(crate::gdk_window::GdkWindow, crate::gdk_window::GdkWindow)> {
        let native = self.inner.native.borrow();
        native
            .as_ref()
            .map(|windows| (windows.view.clone(), windows.bin.clone()))
    }

    /// The bin window parenting realized pages, as GTK's private bin_window.
    pub fn get_bin_window(&self) -> Option<crate::gdk_window::GdkWindow> {
        let native = self.inner.native.borrow();
        native.as_ref().map(|windows| windows.bin.clone())
    }

    /// The view window clipping pages to the content box, as GTK's private view_window.
    pub fn get_view_window(&self) -> Option<crate::gdk_window::GdkWindow> {
        let native = self.inner.native.borrow();
        native.as_ref().map(|windows| windows.view.clone())
    }

    // View rectangle in the parent window and bin rectangle in the view: GTK get_bin_window_x/y
    // offsets for left/right/up/down slide and over transitions, content-sized.
    fn native_geometry(
        &self,
    ) -> Result<(crate::geometry::GdkRectangle, crate::geometry::GdkRectangle), StackLayoutError>
    {
        let content = self.content_box(self.widget().allocation())?;
        let translation = transition_geometry(&self.snapshot(), content)?.bin_translation;
        let width = narrow(i64::from(content.width()))?;
        let height = narrow(i64::from(content.height()))?;
        Ok((
            crate::geometry::GdkRectangle {
                x: narrow(content.x())?,
                y: narrow(content.y())?,
                width,
                height,
            },
            crate::geometry::GdkRectangle {
                x: translation.x,
                y: translation.y,
                width,
                height,
            },
        ))
    }

    fn configure_native(&self) -> Result<(), StackLayoutError> {
        let Some((view_window, bin_window)) = self.native_windows() else {
            return Ok(());
        };
        let (view, bin) = self.native_geometry()?;
        let worker = view_window.native_display().worker();
        worker
            .wait_native(async {
                for (window, geometry) in [(&view_window, view), (&bin_window, bin)] {
                    window
                        .move_resize(
                            f64::from(geometry.x),
                            f64::from(geometry.y),
                            f64::from(geometry.width.max(1)),
                            f64::from(geometry.height.max(1)),
                        )
                        .await?;
                }
                Ok::<_, crate::gdk_window::GdkWindowError>(())
            })
            .map_err(crate::gdk_window::GdkWindowError::Worker)
            .and_then(|result| result)
            .map_err(|error| StackLayoutError::Native(error.into()))
    }

    // GTK progress_updated moves the bin window for window-moving transitions.
    fn move_native_bin(&self) -> Result<(), StackLayoutError> {
        let Some((_, bin_window)) = self.native_windows() else {
            return Ok(());
        };
        let (_, bin) = self.native_geometry()?;
        let (x, y) = (f64::from(bin.x), f64::from(bin.y));
        bin_window
            .native_display()
            .worker()
            .wait_native(async {
                if bin_window.get_position().await? != (x, y) {
                    bin_window.move_window(x, y).await?;
                }
                Ok::<_, crate::gdk_window::GdkWindowError>(())
            })
            .map_err(crate::gdk_window::GdkWindowError::Worker)
            .and_then(|result| result)
            .map_err(|error| StackLayoutError::Native(error.into()))
    }

    fn realize_native(&self) -> Result<(), crate::widget::WidgetNativeError> {
        use crate::gdk_window::GdkWindowError;
        use crate::widget::WidgetNativeError;
        let widget = self.widget();
        widget.ensure_live()?;
        if widget.get_realized() || self.inner.native.borrow().is_some() {
            return Err(WidgetNativeError::AlreadyRealized);
        }
        let parent = widget
            .get_parent_window()?
            .ok_or(WidgetNativeError::MissingWindow)?;
        // Both windows select exactly the widget's events (the core selection reports scroll
        // as wheel presses natively).
        let events = widget.get_events();
        let (view_geometry, mut bin_geometry) = self.native_geometry().map_err(native_layout)?;
        for child in &self.snapshot().children {
            let class = |error| WidgetNativeError::Class(Box::new(error));
            let width = child.widget.get_preferred_width().map_err(class)?.minimum;
            let height = child.widget.get_preferred_height().map_err(class)?.minimum;
            bin_geometry.width = bin_geometry.width.max(width);
            bin_geometry.height = bin_geometry.height.max(height);
        }
        let backend = parent.native_display();
        let windows = backend
            .worker()
            .wait_native(async {
                if widget.get_visual().await? != parent.get_visual().await? {
                    return Err(GdkWindowError::UnsupportedVisual.into());
                }
                let view = backend
                    .create_child_logical(&parent, view_geometry, events, false)
                    .await?
                    .window;
                let bin = backend
                    .create_child_logical(&view, bin_geometry, events, false)
                    .await?
                    .window;
                Ok::<_, WidgetNativeError>(StackNativeWindows { view, bin })
            })
            .map_err(GdkWindowError::Worker)??;
        let all = [windows.view.clone(), windows.bin.clone()];
        self.inner.native.replace(Some(windows));
        let result = (|| -> Result<(), WidgetNativeError> {
            widget.realize_default()?;
            for window in &all {
                widget.register_window(window.clone())?;
            }
            for child in &self.snapshot().children {
                if !child.widget.get_realized() {
                    child.widget.set_parent_window(Some(all[1].clone()))?;
                }
            }
            backend
                .worker()
                .wait_native(all[1].show())
                .map_err(GdkWindowError::Worker)??;
            Ok(())
        })();
        if result.is_err() {
            for window in &all {
                if widget.owns_registered_window(window) {
                    let _ = widget.unregister_window(window);
                }
            }
            drop(self.inner.native.take());
            let _ = widget.set_window(None);
            let _ = widget.set_realized(false);
        }
        result
    }

    // Pages unrealize first and leave the bin, then the bin and view windows are destroyed.
    async fn unrealize_native(
        &self,
    ) -> Result<Option<crate::x11::X11Request>, crate::widget::WidgetNativeError> {
        let widget = self.widget();
        if widget.get_mapped() {
            return Err(crate::widget::WidgetNativeError::AlreadyMapped);
        }
        let mut first = None;
        let bin = self.get_bin_window();
        for child in &self.snapshot().children {
            first = first.or(child.widget.unrealize().await?);
            self.release_bin_parent(&child.widget, bin.as_ref())?;
        }
        if let Some((view, bin)) = self.native_windows() {
            for window in [bin, view] {
                if widget.owns_registered_window(&window) {
                    widget.unregister_window(&window)?;
                }
                first = first.or(window.destroy().await?);
            }
        }
        drop(self.inner.native.take());
        Ok(first.or(widget.unrealize_default().await?))
    }

    fn release_bin_parent(
        &self,
        page: &WidgetState,
        bin: Option<&crate::gdk_window::GdkWindow>,
    ) -> Result<(), crate::widget::WidgetNativeError> {
        let current = page.get_parent_window()?;
        if let (Some(current), Some(bin)) = (current, bin) {
            if current.shares_object_with(bin) && !page.get_realized() {
                page.set_parent_window(None)?;
            }
        }
        Ok(())
    }
}

fn native_layout(error: StackLayoutError) -> crate::widget::WidgetNativeError {
    match error {
        StackLayoutError::Native(error) => error,
        other => crate::widget::WidgetNativeError::Class(Box::new(WidgetClassError::Drawing(
            Box::new(other),
        ))),
    }
}

#[derive(Clone)]
pub struct StackPageSurface {
    pub child: StackChildId,
    pub image: Arc<crate::image::ImagePixels>,
    pub captured_x: i64,
    pub captured_y: i64,
}

#[derive(Clone)]
pub struct StackPageRaster {
    pub surface: StackPageSurface,
    pub scale: crate::scaling::ScaleFactor,
}

#[derive(Debug)]
pub enum StackCompositionError {
    MissingSurface,
    ForeignSurface,
    InvalidDimensions,
    Surface(crate::surface::SurfaceError),
    Geometry(GeometryError),
    Image(crate::image::ImageError),
}

impl std::fmt::Display for StackCompositionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "stack composition: {self:?}")
    }
}

impl std::error::Error for StackCompositionError {}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct StackCompositionReport {
    pub pixels: usize,
    pub gamut_clipped_pixels: usize,
}

// Composes immutable page images: slide/over/under or additive crossfade in the
// destination's linear profile. Worker-safe; presents nothing.
impl StackGeometry {
    pub fn compose(
        &self,
        surfaces: &[StackPageSurface],
        target: &mut crate::surface::CpuSurface,
        profile: crate::color::RgbProfile,
    ) -> Result<StackCompositionReport, StackCompositionError> {
        let rasters: Vec<_> = surfaces
            .iter()
            .cloned()
            .map(|surface| StackPageRaster {
                surface,
                scale: crate::scaling::ScaleFactor::default(),
            })
            .collect();
        let scale = crate::scaling::ScaleFactor::default();
        self.compose_scaled(&rasters, target, profile, scale)
    }

    pub fn compose_scaled(
        &self,
        rasters: &[StackPageRaster],
        target: &mut crate::surface::CpuSurface,
        profile: crate::color::RgbProfile,
        output_scale: crate::scaling::ScaleFactor,
    ) -> Result<StackCompositionReport, StackCompositionError> {
        use crate::color::ProfiledColor;
        use crate::surface::RgbaPixel;
        for (i, raster) in rasters.iter().enumerate() {
            let child = raster.surface.child;
            if rasters[..i]
                .iter()
                .any(|other| other.surface.child == child)
                || !self.pages.iter().any(|page| page.child == child)
            {
                return Err(StackCompositionError::ForeignSurface);
            }
        }
        if !self.drawable {
            return Ok(StackCompositionReport::default());
        }
        let find = |role| self.pages.iter().find(|page| page.role == role);
        let incoming = find(StackPageRole::Incoming);
        let outgoing = find(StackPageRole::Outgoing);
        let transparent = ProfiledColor::from_pixel(RgbaPixel::TRANSPARENT, profile);
        let sample = |page: Option<&StackPageAllocation>,
                      x: f64,
                      y: f64|
         -> Result<ProfiledColor, StackCompositionError> {
            let Some(page) = page.filter(|page| page.drawable) else {
                return Ok(transparent);
            };
            let raster = rasters
                .iter()
                .find(|raster| raster.surface.child == page.child)
                .ok_or(StackCompositionError::MissingSurface)?;
            let surface = &raster.surface;
            let (origin_x, origin_y, clip) = if page.role == StackPageRole::Incoming {
                (page.parent_bounds.x(), page.parent_bounds.y(), page.clip)
            } else {
                let (base_x, base_y) = match self.transition.outgoing_origin {
                    StackSurfaceOrigin::CapturedAllocation => {
                        (surface.captured_x, surface.captured_y)
                    }
                    StackSurfaceOrigin::ContentOrigin => (self.content.x(), self.content.y()),
                };
                let offset = self.transition.outgoing_translation;
                (
                    base_x + i64::from(offset.x),
                    base_y + i64::from(offset.y),
                    Some(self.content),
                )
            };
            if clip.is_none_or(|clip| {
                x < clip.x() as f64
                    || x >= clip.right() as f64
                    || y < clip.y() as f64
                    || y >= clip.bottom() as f64
            }) {
                return Ok(transparent);
            }
            let factor =
                f64::from(raster.scale.numerator()) / f64::from(raster.scale.denominator());
            let x = (x - origin_x as f64) * factor;
            let y = (y - origin_y as f64) * factor;
            let dimensions = surface.image.dimensions();
            if x < 0.0
                || y < 0.0
                || x >= f64::from(dimensions.width())
                || y >= f64::from(dimensions.height())
            {
                return Ok(transparent);
            }
            let sample = surface
                .image
                .sample_linear(x, y, profile)
                .map_err(StackCompositionError::Image)?;
            let channels = sample.premultiplied.map(|channel| {
                if sample.alpha == 0.0 {
                    0.0
                } else {
                    channel / sample.alpha
                }
            });
            Ok(ProfiledColor::encode_output(channels, sample.alpha, profile).color)
        };
        let physical = output_scale
            .snap_rect(self.content)
            .map_err(|_| StackCompositionError::InvalidDimensions)?;
        let Some(clip) = physical.intersection(target.dimensions().bounds()) else {
            return Ok(StackCompositionReport::default());
        };
        // Validate required images before the first destination write.
        for page in self.pages.iter().filter(|page| page.drawable) {
            if !rasters
                .iter()
                .any(|raster| raster.surface.child == page.child)
            {
                return Err(StackCompositionError::MissingSurface);
            }
        }
        let factor = f64::from(output_scale.denominator()) / f64::from(output_scale.numerator());
        let mut report = StackCompositionReport::default();
        for y in clip.y()..clip.bottom() {
            for x in clip.x()..clip.right() {
                let logical_x = (x as f64 + 0.5) * factor;
                let logical_y = (y as f64 + 0.5) * factor;
                let new = sample(incoming, logical_x, logical_y)?;
                let old = sample(outgoing, logical_x, logical_y)?;
                let background =
                    ProfiledColor::from_pixel(target.pixel(x as u32, y as u32).unwrap(), profile);
                let group = match self.transition.composition {
                    StackComposition::IncomingOnly => new.convert(profile),
                    StackComposition::OutgoingThenIncoming => new.source_over(old, profile),
                    StackComposition::IncomingThenOutgoing => old.source_over(new, profile),
                    StackComposition::AdditiveCrossfade => {
                        let new_weight = new.alpha() * self.transition.incoming_opacity;
                        let old_weight = old.alpha() * self.transition.outgoing_opacity;
                        let alpha = new_weight + old_weight;
                        let new = new.linear_in(profile);
                        let old = old.linear_in(profile);
                        let channels = std::array::from_fn(|index| {
                            if alpha == 0.0 {
                                0.0
                            } else {
                                (new[index] * new_weight + old[index] * old_weight) / alpha
                            }
                        });
                        ProfiledColor::encode_output(channels, alpha.clamp(0.0, 1.0), profile)
                    }
                };
                let output = group.color.source_over(background, profile);
                report.gamut_clipped_pixels +=
                    usize::from(group.gamut_clipped || output.gamut_clipped);
                target
                    .set_pixel(x as u32, y as u32, output.color.to_pixel())
                    .map_err(StackCompositionError::Surface)?;
                report.pixels += 1;
            }
        }
        Ok(report)
    }
}
