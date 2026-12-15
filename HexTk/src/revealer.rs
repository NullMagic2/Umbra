//! Module: hex_toolkit.revealer
//! Purpose: Own a concrete child and GTK-derived caller-clock reveal transitions.
//! Created: 2026-10-05
//! Architecture: Exclusive child claims and child-visible flags gate input; widget mapping and
//! settings gate transitions, advanced by cancellable ticks or caller nanoseconds. The WidgetClass
//! measures through the layout service, owns view and bin windows and slides the bin window;
//! widget opacity consumes crossfade progress. Independent Rust.
//! Provenance: GTK 3.24.52 gtkrevealer.c (Alexander Larsson/Carlos Soriano, Red Hat,
//! LGPL-2.0-or-later); gtkprogresstracker.c (Matthew Watson/Endless Mobile, LGPL-2.1-or-later;
//! Robert Penner MIT easing); gtkwidget.c opacity (GTK team, LGPL-2.0-or-later).

use crate::geometry::{GdkRectangle, PixelRect};
use crate::identity::OwnerId;
use crate::layout::RequestedSize;
use crate::revealer_layout::{
    RevealerAllocation, RevealerChildMeasureSpec, RevealerLayoutError, RevealerLayoutStyle,
    RevealerMeasureContext, RevealerMeasureError, RevealerMeasureQuery, RevealerPadding,
};
use crate::signal::{HandlerId, Signal};
use crate::widget::{
    PropertyChange, WidgetChange, WidgetClass, WidgetClassError, WidgetDraw, WidgetError,
    WidgetNativeClassFuture, WidgetNativeError, WidgetParentError, WidgetState,
};
use crate::widget_layout::{
    WidgetAxisSize, WidgetLayoutAxis, WidgetLayoutDirection, WidgetRequestMode,
};
use crate::widget_object::{OwnedWidget, WidgetObject};
use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::{Rc, Weak};

/// Source default transition duration, measured in milliseconds.
pub const DEFAULT_REVEALER_DURATION_MS: u32 = 250;
/// Nanoseconds represented by one configured millisecond.
pub const REVEALER_NANOSECONDS_PER_MILLISECOND: u64 = 1_000_000;
/// GTK user opacity is quantized into a full-range unsigned eight-bit value.
pub const REVEALER_OPACITY_STEPS: u8 = u8::MAX;
/// One complete tracker iteration; GTK stops its tick strictly after this value.
const COMPLETE_REVEALER_ITERATION: f64 = 1.0;

/// Source stored transition; effective horizontal slides mirror in RTL.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RevealerTransitionType {
    None,
    Crossfade,
    /// Reveal from the logical left in LTR; translated bin anchors its right edge.
    SlideRight,
    /// Reveal from the logical right in LTR; bin starts at leading padding.
    SlideLeft,
    SlideUp,
    /// Reveal downward from top; source default, bin anchors its bottom edge.
    #[default]
    SlideDown,
}

impl RevealerTransitionType {
    /// Source left/right direction mirroring; other transitions retain their type.
    pub const fn effective(self, direction: WidgetLayoutDirection) -> Self {
        match (self, direction) {
            (Self::SlideLeft, WidgetLayoutDirection::RightToLeft) => Self::SlideRight,
            (Self::SlideRight, WidgetLayoutDirection::RightToLeft) => Self::SlideLeft,
            _ => self,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RevealerProperty {
    TransitionType,
    TransitionDuration,
    RevealChild,
    ChildRevealed,
}

impl RevealerProperty {
    pub const fn name(self) -> &'static str {
        match self {
            Self::TransitionType => "transition-type",
            Self::TransitionDuration => "transition-duration",
            Self::RevealChild => "reveal-child",
            Self::ChildRevealed => "child-revealed",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "transition-type" => Some(Self::TransitionType),
            "transition-duration" => Some(Self::TransitionDuration),
            "reveal-child" => Some(Self::RevealChild),
            "child-revealed" => Some(Self::ChildRevealed),
            _ => None,
        }
    }

    pub const fn is_writable(self) -> bool {
        !matches!(self, Self::ChildRevealed)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RevealerPropertyValue {
    Transition(RevealerTransitionType),
    Milliseconds(u32),
    Boolean(bool),
}

/// Construction applies transition and duration before its reveal target while
/// unmapped. The read-only completion value is derived rather than supplied.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RevealerProperties {
    pub transition_type: RevealerTransitionType,
    pub transition_duration_ms: u32,
    pub reveal_child: bool,
}

impl Default for RevealerProperties {
    fn default() -> Self {
        Self {
            transition_type: RevealerTransitionType::default(),
            transition_duration_ms: DEFAULT_REVEALER_DURATION_MS,
            reveal_child: false,
        }
    }
}

/// Notify payload; completion may repeat an unchanged boolean at exact-end ticks.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RevealerPropertyNotification {
    pub property: RevealerProperty,
    pub previous: RevealerPropertyValue,
    pub current: RevealerPropertyValue,
}

/// Owner-specific nonreused child admission.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RevealerChildId {
    owner: OwnerId,
    sequence: u64,
}

/// The admitted child; base properties remain shared.
#[derive(Clone)]
pub struct RevealerChildSnapshot {
    pub id: RevealerChildId,
    pub object: OwnedWidget,
    pub widget: WidgetState,
}

/// Progress tracker captured when a target starts; later duration/type setters do not restart it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RevealerAnimationSnapshot {
    pub source_position: f64,
    /// Captured full-duration nanoseconds.
    pub duration_ns: u64,
    /// First caller frame, or None until the first explicit advance.
    pub first_frame_ns: Option<u64>,
    pub last_frame_ns: Option<u64>,
    pub iteration: f64,
}

/// Complete control/ownership state. Revision advances on every committed change and lets
/// layout detect changes made by callbacks between measurement and allocation.
#[derive(Clone)]
pub struct RevealerSnapshot {
    pub revision: u64,
    pub child: Option<RevealerChildSnapshot>,
    /// Stored GTK transition type before direction resolution.
    pub transition: RevealerTransitionType,
    pub duration_ms: u32,
    pub direction: WidgetLayoutDirection,
    pub mapped: bool,
    /// Caller animation setting, checked only when a new target starts.
    pub animations_enabled: bool,
    pub position: f64,
    /// Source target, always zero or one.
    pub target_position: f64,
    pub child_visible: bool,
    /// Last GTK-style quantized user opacity; only Crossfade position updates alter it.
    pub opacity: f64,
    /// Active tracker, including the source exact-end extra tick.
    pub animation: Option<RevealerAnimationSnapshot>,
    /// Last completed layout, cleared by geometry-affecting control changes.
    pub allocation: Option<RevealerAllocation>,
}

impl RevealerSnapshot {
    pub fn reveal_child(&self) -> bool {
        self.target_position != 0.0
    }

    /// Source getter formula: during an unfinished conceal this remains true.
    pub fn child_revealed(&self) -> bool {
        (self.position == self.target_position) == self.reveal_child()
    }

    pub fn effective_transition(&self) -> RevealerTransitionType {
        self.transition.effective(self.direction)
    }

    pub fn property(&self, property: RevealerProperty) -> RevealerPropertyValue {
        match property {
            RevealerProperty::TransitionType => RevealerPropertyValue::Transition(self.transition),
            RevealerProperty::TransitionDuration => {
                RevealerPropertyValue::Milliseconds(self.duration_ms)
            }
            RevealerProperty::RevealChild => RevealerPropertyValue::Boolean(self.reveal_child()),
            RevealerProperty::ChildRevealed => {
                RevealerPropertyValue::Boolean(self.child_revealed())
            }
        }
    }

    fn same_values(&self, other: &Self) -> bool {
        self.child.as_ref().map(|child| child.id) == other.child.as_ref().map(|child| child.id)
            && self.transition == other.transition
            && self.duration_ms == other.duration_ms
            && self.direction == other.direction
            && self.mapped == other.mapped
            && self.animations_enabled == other.animations_enabled
            && self.position == other.position
            && self.target_position == other.target_position
            && self.child_visible == other.child_visible
            && self.opacity == other.opacity
            && self.animation == other.animation
            && self.allocation == other.allocation
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RevealerChangeKind {
    Child,
    ChildVisibility,
    Target,
    Progress,
    /// Stored transition changed without restarting an active tracker.
    Transition,
    Duration,
    Direction,
    Mapping,
    /// Animation setting changed, affecting future targets only.
    AnimationPolicy,
    Allocated,
    Destroyed,
}

/// Changed-signal payload with the state before and after the commit.
#[derive(Clone)]
pub struct RevealerChange {
    pub kind: RevealerChangeKind,
    pub before: RevealerSnapshot,
    pub after: RevealerSnapshot,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RevealerError {
    Widget(WidgetError),
    /// Parent-set/hierarchy publication failed outside the widget core.
    ParentTransition,
    /// Exact child handle belongs to a different owner.
    ForeignChild,
    MissingChild,
    /// Caller monotonic nanoseconds precede a previously accepted observation.
    TimeWentBackwards,
    CannotMapHidden,
    ObsoleteSnapshot,
    Layout(RevealerLayoutError),
    ReadOnlyProperty(RevealerProperty),
    PropertyTypeMismatch(RevealerProperty),
    /// A native window operation of the realized Revealer failed.
    Native,
}

impl From<WidgetError> for RevealerError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<WidgetParentError> for RevealerError {
    fn from(error: WidgetParentError) -> Self {
        match error {
            WidgetParentError::Widget(error) => Self::Widget(error),
            _ => Self::ParentTransition,
        }
    }
}

impl From<RevealerLayoutError> for RevealerError {
    fn from(error: RevealerLayoutError) -> Self {
        Self::Layout(error)
    }
}

impl fmt::Display for RevealerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "revealer error: {self:?}")
    }
}

impl std::error::Error for RevealerError {}

const REVEALER_NANOSECONDS_PER_MICROSECOND: u64 = 1000;

struct State {
    owner: OwnerId,
    next_child: u64,
    last_observed_ns: Option<u64>,
    snapshot: RevealerSnapshot,
    child_handler: Option<HandlerId>,
}

struct Inner {
    widget: WidgetState,
    state: RefCell<State>,
    changed: Signal<RevealerChange>,
    property_notified: Signal<RevealerPropertyNotification>,
    base_handler: Cell<Option<HandlerId>>,
    mapping_handler: Cell<Option<HandlerId>>,
    tick: Cell<Option<crate::widget::WidgetTickId>>,
    creating_tick: Cell<bool>,
    bin_window: RefCell<Option<crate::gdk_window::GdkWindow>>,
    class_error: RefCell<Option<WidgetClassError>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(tick) = self.tick.take() {
            self.widget.remove_tick_callback(tick);
        }
        if let Some(handler) = self.mapping_handler.take() {
            self.widget.disconnect_mapping_changed(handler);
        }
        if let Some(handler) = self.base_handler.take() {
            self.widget.disconnect_changed(handler);
        }
        let state = self.state.get_mut();
        if let Some(child) = &state.snapshot.child {
            if let Some(handler) = state.child_handler.take() {
                child.widget.disconnect_changed(handler);
            }
            child.widget.release_container_parent(state.owner);
        }
    }
}

/// Own one child: destruction detaches/destroys it, while last drop only releases it.
/// Widget frame ticks drive transitions; advance_frame also accepts an explicit clock.
#[derive(Clone)]
pub struct Revealer {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakRevealer {
    inner: Weak<Inner>,
}

impl WeakRevealer {
    pub fn upgrade(&self) -> Option<Revealer> {
        self.inner.upgrade().map(|inner| Revealer { inner })
    }
}

impl Default for Revealer {
    fn default() -> Self {
        Self::new()
    }
}

impl WidgetObject for Revealer {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    /// GtkBin add, refused while a child is present.
    fn add_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildAdditionError> {
        if self.child().is_some() {
            return Err(crate::widget_object::WidgetChildAdditionError::Refused);
        }
        self.set_child(Some(child.clone()))
            .map_err(crate::widget_object::WidgetChildAdditionError::class)
    }

    fn remove_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildRemovalError> {
        let id = self
            .child()
            .filter(|entry| entry.widget.shares_state_with(&child.widget_state()))
            .map(|entry| entry.id)
            .ok_or(crate::widget_object::WidgetChildRemovalError::NotChild)?;
        self.remove(id)
            .map_err(crate::widget_object::WidgetChildRemovalError::class)
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        let state = self.inner.state.borrow();
        crate::widget_object::collect_show_all_children(
            state.snapshot.child.iter().map(|child| &child.object),
        )
    }
}

#[derive(Default)]
struct Intents {
    resize: bool,
    draw: bool,
    child_revealed: bool,
    assign_visibility: bool,
}

fn assign_position(snapshot: &mut RevealerSnapshot, position: f64) -> Intents {
    snapshot.position = position;
    snapshot.child_visible =
        snapshot.child.is_some() && (position != 0.0 || snapshot.target_position != 0.0);
    let crossfade = snapshot.effective_transition() == RevealerTransitionType::Crossfade;
    if crossfade {
        let steps = f64::from(REVEALER_OPACITY_STEPS);
        snapshot.opacity = (position * steps).round() / steps;
    }
    snapshot.allocation = None;
    Intents {
        resize: !crossfade,
        draw: crossfade,
        child_revealed: position == snapshot.target_position,
        assign_visibility: true,
    }
}

// Reads the current shared child-visible flag, since observers may have changed it.
fn capture_shared_visibility(snapshot: &mut RevealerSnapshot) {
    let current = snapshot
        .child
        .as_ref()
        .is_some_and(|child| child.widget.is_child_visible());
    if snapshot.child_visible != current {
        snapshot.child_visible = current;
        snapshot.allocation = None;
    }
}

fn same_child(child: Option<&RevealerChildSnapshot>, widget: Option<&WidgetState>) -> bool {
    match (child, widget) {
        (None, None) => true,
        (Some(old), Some(widget)) => old.widget.shares_state_with(widget),
        _ => false,
    }
}

fn commit_visibility(
    owner: OwnerId,
    snapshot: &RevealerSnapshot,
) -> Result<Option<(WidgetState, PropertyChange<bool>)>, RevealerError> {
    match &snapshot.child {
        Some(child) => Ok(child
            .widget
            .commit_child_visible_for_parent(owner, snapshot.child_visible)?
            .map(|change| (child.widget.clone(), change))),
        None => Ok(None),
    }
}

struct RevealerWidgetClass(Weak<Inner>);

impl RevealerWidgetClass {
    fn revealer(&self) -> Option<Revealer> {
        self.0.upgrade().map(|inner| Revealer { inner })
    }

    fn measure(&self, axis: WidgetLayoutAxis, for_size: i32) -> WidgetAxisSize {
        let Some(revealer) = self.revealer() else {
            return WidgetAxisSize {
                minimum: 0,
                natural: 0,
            };
        };
        revealer
            .class_measure(axis, for_size)
            .unwrap_or_else(|error| {
                revealer.inner.class_error.replace(Some(error));
                WidgetAxisSize {
                    minimum: -1,
                    natural: -1,
                }
            })
    }
}

impl WidgetClass for RevealerWidgetClass {
    fn get_request_mode(&self, _widget: &WidgetState) -> WidgetRequestMode {
        let child = self.revealer().and_then(|revealer| revealer.child());
        child
            .and_then(|child| child.widget.request_mode().ok())
            .unwrap_or(WidgetRequestMode::ConstantSize)
    }

    fn get_preferred_width(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal, -1)
    }

    fn get_preferred_height(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical, -1)
    }

    fn get_preferred_width_for_height(&self, _widget: &WidgetState, height: i32) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal, height)
    }

    fn get_preferred_height_for_width(&self, _widget: &WidgetState, width: i32) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical, width)
    }

    fn realize(&self, _widget: &WidgetState) -> Result<(), WidgetNativeError> {
        match self.revealer() {
            Some(revealer) => revealer.realize_native(),
            None => Err(WidgetNativeError::WrongWindow),
        }
    }

    fn map<'a>(&'a self, widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(widget.map_container_default())
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(widget.unmap_container_default())
    }

    fn unrealize<'a>(&'a self, widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let bin = self
                .revealer()
                .and_then(|revealer| revealer.inner.bin_window.take());
            if let Some(bin) = bin {
                crate::container::destroy_widget_child_window(widget, &bin).await?;
            }
            widget.unrealize_default().await
        })
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: GdkRectangle,
        _baseline: i32,
    ) -> Result<(), WidgetClassError> {
        widget.set_allocation(allocation)?;
        let revealer = self.revealer().ok_or(WidgetClassError::StaleOperation)?;
        revealer.allocate_class(allocation).inspect_err(|error| {
            revealer
                .inner
                .class_error
                .replace(Some(WidgetClassError::Drawing(error.to_string().into())));
        })
    }

    // Content draws only into the bin window, through the shared child propagation.
    fn draw_checked(&self, draw: &WidgetDraw) -> Result<bool, WidgetClassError> {
        crate::container::draw_container_children(draw)
    }
}

fn measure_failure(error: impl fmt::Display) -> RevealerMeasureError {
    RevealerMeasureError::ProviderRejected(error.to_string())
}

// Child queries go to the actual child widget with the effective constraint.
fn query_child(query: &RevealerMeasureQuery) -> Result<RequestedSize, RevealerMeasureError> {
    let child = query
        .object
        .upgrade()
        .ok_or(RevealerMeasureError::MissingChild)?;
    let for_size = match query.for_size {
        Some(size) => i32::try_from(size).map_err(measure_failure)?,
        None => -1,
    };
    let size = child
        .widget_state()
        .preferred_axis(query.axis, for_size)
        .map_err(measure_failure)?;
    let natural = u32::try_from(size.natural.max(0)).map_err(measure_failure)?;
    let minimum = u32::try_from(size.minimum.max(0)).map_err(measure_failure)?;
    RequestedSize::new(minimum.min(natural), natural)
        .map_err(|error| RevealerMeasureError::Layout(error.into()))
}

impl Revealer {
    /// Latest failure of a measurement or allocation class callback.
    pub fn take_class_error(&self) -> Option<WidgetClassError> {
        self.inner.class_error.borrow_mut().take()
    }

    // GTK pads the bin with the Revealer's CSS padding and inherits the container border.
    fn class_context(&self) -> Result<RevealerMeasureContext, WidgetClassError> {
        let widget = self.widget();
        let context = widget
            .get_style_context()
            .map_err(|error| WidgetClassError::Style(Box::new(error)))?;
        let padding = context
            .capture()
            .map_err(|error| WidgetClassError::Style(Box::new(error.into())))?
            .computed()
            .padding;
        let edge = |value: u32| u16::try_from(value).map_err(|_| WidgetClassError::InvalidRequest);
        let style = RevealerLayoutStyle {
            padding: RevealerPadding {
                left: edge(padding.left)?,
                right: edge(padding.right)?,
                top: edge(padding.top)?,
                bottom: edge(padding.bottom)?,
            },
            bin_border_width: widget.automatic_container_border_width(),
        };
        let spec = match self.child() {
            Some(child) => Some(RevealerChildMeasureSpec {
                id: child.id,
                mode: child.widget.request_mode()?,
            }),
            None => None,
        };
        RevealerMeasureContext::new(self, spec, style)
            .map_err(|error| WidgetClassError::Drawing(Box::new(error)))
    }

    fn class_measure(
        &self,
        axis: WidgetLayoutAxis,
        for_size: i32,
    ) -> Result<WidgetAxisSize, WidgetClassError> {
        let for_size = u32::try_from(for_size).ok();
        let size = self
            .class_context()?
            .measure(axis, for_size, &mut query_child)
            .map_err(|error| WidgetClassError::Drawing(Box::new(error)))?;
        let extent =
            |value: u32| i32::try_from(value).map_err(|_| WidgetClassError::InvalidRequest);
        Ok(WidgetAxisSize {
            minimum: extent(size.minimum())?,
            natural: extent(size.natural())?,
        })
    }

    fn class_allocation(
        &self,
        allocation: GdkRectangle,
    ) -> Result<RevealerAllocation, WidgetClassError> {
        let extent = |value: i32| u32::try_from(value.max(0)).unwrap_or_default();
        let bounds = PixelRect::new(
            i64::from(allocation.x),
            i64::from(allocation.y),
            extent(allocation.width),
            extent(allocation.height),
        )
        .map_err(|error| WidgetClassError::Drawing(Box::new(error)))?;
        self.class_context()?
            .allocate(bounds, &mut query_child)
            .map_err(|error| WidgetClassError::Drawing(Box::new(error)))
    }

    // GTK realize: the view window at the allocation, then the shown bin window at the
    // transition-dependent child origin; content is parented in the bin window.
    fn realize_native(&self) -> Result<(), WidgetNativeError> {
        let widget = self.widget();
        let class = |error: WidgetClassError| WidgetNativeError::Class(Box::new(error));
        let layout = self.class_allocation(widget.allocation()).map_err(class)?;
        let view = crate::container::realize_own_window(
            &widget,
            crate::gdk_event::GdkEventMask::EXPOSURE,
        )?;
        let bin_geometry = pixel_rectangle(layout.bin).map_err(class)?;
        let bin = crate::container::create_widget_child_window(
            &widget,
            &view,
            bin_geometry,
            crate::gdk_event::GdkEventMask::EXPOSURE,
            false,
        )?;
        self.inner.bin_window.replace(Some(bin.clone()));
        if let Some(child) = self.child().filter(|child| !child.widget.get_realized()) {
            child.widget.set_parent_window(Some(bin.clone()))?;
        }
        crate::container::wait_window(&bin, bin.show())?;
        Ok(())
    }

    // GTK allocation: the child gets its bin-relative size, then a realized Revealer with windows
    // (none below a raster toplevel) shows/hides its view window by emptiness and moves both.
    fn allocate_class(&self, allocation: GdkRectangle) -> Result<(), WidgetClassError> {
        let layout = self.class_allocation(allocation)?;
        if let (Some(child), Some(rectangle)) = (self.child(), layout.child) {
            if child.widget.is_visible() {
                let mut rectangle = pixel_rectangle(rectangle)?;
                rectangle.x = 0;
                rectangle.y = 0;
                child.widget.size_allocate(rectangle)?;
            }
        }
        let widget = self.widget();
        if !widget.get_realized() || widget.in_raster_toplevel() {
            return Ok(());
        }
        let native = |error: WidgetNativeError| WidgetClassError::Native(Box::new(error));
        let view = widget
            .get_window()
            .ok_or_else(|| native(WidgetNativeError::MissingWindow))?;
        if widget.get_mapped() {
            let visible = allocation.width > 0 && allocation.height > 0;
            let shown = crate::container::wait_window(&view, view.is_visible()).map_err(native)?;
            if !visible && shown {
                crate::container::wait_window(&view, view.hide()).map_err(native)?;
            } else if visible && !shown {
                crate::container::wait_window(&view, view.show()).map_err(native)?;
            }
        }
        let geometry = |rectangle: GdkRectangle| {
            [rectangle.x, rectangle.y, rectangle.width, rectangle.height].map(f64::from)
        };
        let [x, y, width, height] = geometry(allocation);
        crate::container::wait_window(&view, view.move_resize(x, y, width, height))
            .map_err(native)?;
        let bin = self.inner.bin_window.borrow().clone();
        if let Some(bin) = bin {
            let [x, y, width, height] = geometry(pixel_rectangle(layout.bin)?);
            crate::container::wait_window(&bin, bin.move_resize(x, y, width, height))
                .map_err(native)?;
        }
        Ok(())
    }
}

fn pixel_rectangle(rectangle: PixelRect) -> Result<GdkRectangle, WidgetClassError> {
    let narrow = |value: i64| i32::try_from(value).map_err(|_| WidgetClassError::InvalidRequest);
    Ok(GdkRectangle {
        x: narrow(rectangle.x())?,
        y: narrow(rectangle.y())?,
        width: narrow(i64::from(rectangle.width()))?,
        height: narrow(i64::from(rectangle.height()))?,
    })
}

impl Revealer {
    /// Create hidden/sensitive empty state, SlideDown/250ms, unrevealed, opacity1,
    /// explicit mapped=false and animations-enabled=true. No clocks/resources open.
    pub fn new() -> Self {
        Self::with_properties(RevealerProperties::default())
    }

    pub fn with_properties(properties: RevealerProperties) -> Self {
        let position = if properties.reveal_child { 1.0 } else { 0.0 };
        let revealer = Self {
            inner: Rc::new_cyclic(|weak| Inner {
                widget: WidgetState::with_builtin_class(
                    Rc::new(RevealerWidgetClass(weak.clone())),
                    "GtkRevealer",
                    "revealer",
                ),
                state: RefCell::new(State {
                    owner: OwnerId::new(),
                    next_child: 0,
                    last_observed_ns: None,
                    child_handler: None,
                    snapshot: RevealerSnapshot {
                        revision: 0,
                        child: None,
                        transition: properties.transition_type,
                        duration_ms: properties.transition_duration_ms,
                        direction: WidgetLayoutDirection::LeftToRight,
                        mapped: false,
                        animations_enabled: true,
                        position,
                        target_position: position,
                        child_visible: false,
                        opacity: 1.0,
                        animation: None,
                        allocation: None,
                    },
                }),
                changed: Signal::new(),
                property_notified: Signal::new(),
                base_handler: Cell::new(None),
                mapping_handler: Cell::new(None),
                tick: Cell::new(None),
                creating_tick: Cell::new(false),
                bin_window: RefCell::new(None),
                class_error: RefCell::new(None),
            }),
        };
        revealer
            .widget()
            .set_has_window(true)
            .expect("fresh unrealized revealer");
        let body_source = revealer.downgrade();
        revealer
            .widget()
            .set_owned_body_capture(move || body_source.upgrade().map(OwnedWidget::new))
            .expect("fresh concrete body capture");
        let weak = revealer.downgrade();
        let handler = revealer
            .inner
            .widget
            .connect_changed(move |change| {
                let Some(revealer) = weak.upgrade() else {
                    return;
                };
                match change {
                    WidgetChange::Destroyed => revealer.destroy_child(),
                    WidgetChange::Visible(change) if !change.current => {
                        let _ = revealer.set_mapped(false);
                    }
                    _ => {}
                }
            })
            .expect("new revealer state is live");
        revealer.inner.base_handler.set(Some(handler));
        let weak = revealer.downgrade();
        let handler = revealer
            .widget()
            .connect_mapping_changed(move |change| {
                if let Some(revealer) = weak.upgrade() {
                    let _ = revealer.set_mapped(change.current);
                }
            })
            .expect("fresh revealer mapping observer");
        revealer.inner.mapping_handler.set(Some(handler));
        revealer
    }

    pub fn widget(&self) -> WidgetState {
        self.inner.widget.clone()
    }

    pub fn downgrade(&self) -> WeakRevealer {
        WeakRevealer {
            inner: Rc::downgrade(&self.inner),
        }
    }

    /// Owned state copy with the current shared child-visible flag.
    pub fn snapshot(&self) -> RevealerSnapshot {
        let mut snapshot = self.inner.state.borrow().snapshot.clone();
        capture_shared_visibility(&mut snapshot);
        snapshot
    }

    pub fn current_revision(&self) -> u64 {
        self.inner.state.borrow().snapshot.revision
    }

    pub fn last_observed_time_ns(&self) -> Option<u64> {
        self.inner.state.borrow().last_observed_ns
    }

    pub fn reveal_child(&self) -> bool {
        self.inner.state.borrow().snapshot.reveal_child()
    }

    pub fn child_revealed(&self) -> bool {
        self.inner.state.borrow().snapshot.child_revealed()
    }

    pub fn transition_type(&self) -> RevealerTransitionType {
        self.inner.state.borrow().snapshot.transition
    }

    pub fn transition_duration(&self) -> u32 {
        self.inner.state.borrow().snapshot.duration_ms
    }

    pub fn child(&self) -> Option<RevealerChildSnapshot> {
        self.inner.state.borrow().snapshot.child.clone()
    }

    pub fn property(&self, property: RevealerProperty) -> RevealerPropertyValue {
        self.inner.state.borrow().snapshot.property(property)
    }

    /// Checked property writes use the ordinary setters; a type mismatch or read-only write
    /// changes nothing and emits no notification.
    pub fn set_property(
        &self,
        property: RevealerProperty,
        value: RevealerPropertyValue,
    ) -> Result<(), RevealerError> {
        // g_object_set freezes notify: each name emits once, newest first, at the end.
        let _freeze = self.widget().freeze_notify();
        match (property, value) {
            (RevealerProperty::TransitionType, RevealerPropertyValue::Transition(value)) => {
                self.set_transition_type(value)
            }
            (RevealerProperty::TransitionDuration, RevealerPropertyValue::Milliseconds(value)) => {
                self.set_transition_duration(value)
            }
            (RevealerProperty::RevealChild, RevealerPropertyValue::Boolean(value)) => {
                self.set_reveal_child(value)
            }
            (RevealerProperty::ChildRevealed, _) => Err(RevealerError::ReadOnlyProperty(property)),
            _ => Err(RevealerError::PropertyTypeMismatch(property)),
        }
    }

    fn live(&self) -> Result<(), RevealerError> {
        if self.inner.widget.is_destroyed() {
            Err(WidgetError::Destroyed.into())
        } else {
            Ok(())
        }
    }

    fn animating(&self) -> bool {
        self.inner.state.borrow().snapshot.animation.is_some()
    }

    fn commit(
        &self,
        kind: RevealerChangeKind,
        edit: impl FnOnce(&mut RevealerSnapshot) -> Intents,
    ) -> Result<(), RevealerError> {
        self.live()?;
        let (change, changed, intents, visibility) = {
            let mut state = self.inner.state.borrow_mut();
            let before = state.snapshot.clone();
            let mut after = before.clone();
            capture_shared_visibility(&mut after);
            let intents = edit(&mut after);
            let changed = !before.same_values(&after);
            if changed {
                after.revision = before.revision.wrapping_add(1);
            }
            let visibility =
                if intents.assign_visibility || before.child_visible != after.child_visible {
                    commit_visibility(state.owner, &after)?
                } else {
                    None
                };
            if changed {
                state.snapshot = after.clone();
            }
            (
                RevealerChange {
                    kind,
                    before,
                    after,
                },
                changed,
                intents,
                visibility,
            )
        };
        self.deliver(change, changed, intents, visibility)
    }

    // Invalidation runs first; notifications follow even when invalidation failed.
    fn deliver(
        &self,
        change: RevealerChange,
        changed: bool,
        intents: Intents,
        visibility: Option<(WidgetState, PropertyChange<bool>)>,
    ) -> Result<(), RevealerError> {
        let widget = self.widget();
        let invalidation = (|| {
            if change.before.opacity != change.after.opacity {
                widget.set_opacity(change.after.opacity)?;
            }
            if intents.resize {
                widget.queue_resize()?;
            }
            if intents.draw {
                widget.queue_draw()?;
            }
            self.synchronize_tick()
        })();
        if change.before.target_position != change.after.target_position {
            self.notify_property(RevealerProperty::RevealChild, &change);
        }
        if let Some((widget, change)) = visibility {
            widget.emit_child_visible_change(change);
        }
        if change.before.transition != change.after.transition {
            self.notify_property(RevealerProperty::TransitionType, &change);
        }
        if change.before.duration_ms != change.after.duration_ms {
            self.notify_property(RevealerProperty::TransitionDuration, &change);
        }
        if intents.child_revealed {
            self.notify_property(RevealerProperty::ChildRevealed, &change);
        }
        if changed {
            self.inner.changed.emit(&change);
        }
        invalidation
    }

    // notify::<name> on the widget, then the typed observers with both values.
    fn notify_property(&self, property: RevealerProperty, change: &RevealerChange) {
        self.widget().notify_property(property.name());
        self.inner
            .property_notified
            .emit(&RevealerPropertyNotification {
                property,
                previous: change.before.property(property),
                current: change.after.property(property),
            });
    }

    fn observe_child_visibility(&self, id: RevealerChildId) -> Result<(), RevealerError> {
        let current = {
            let state = self.inner.state.borrow();
            let child = state.snapshot.child.as_ref().filter(|child| child.id == id);
            child
                .ok_or(RevealerError::MissingChild)?
                .widget
                .is_child_visible()
        };
        self.commit(RevealerChangeKind::ChildVisibility, |snapshot| {
            if snapshot.child_visible != current {
                snapshot.child_visible = current;
                snapshot.allocation = None;
            }
            Intents::default()
        })
    }

    /// Replace optional content; admission must be live, unparented and cycle-safe.
    /// Position/target/tracker stay unchanged; child-visible is initialized from current position.
    pub fn set_child(&self, object: Option<OwnedWidget>) -> Result<(), RevealerError> {
        self.live()?;
        let widget = object.as_ref().map(OwnedWidget::widget_state);
        let current = self.child();
        if same_child(current.as_ref(), widget.as_ref()) {
            return Ok(());
        }
        let mut transitions = Vec::new();
        if let Some(old) = current
            .as_ref()
            .filter(|child| !child.widget.is_destroyed())
        {
            transitions.push(old.widget.prepare_parent_transition(None)?);
        }
        if let Some(widget) = &widget {
            transitions.push(widget.prepare_parent_transition(Some(&self.widget()))?);
        }
        let removed_visible = current
            .as_ref()
            .is_some_and(|child| child.widget.is_visible());
        let (change, detached, handler, visibility) = {
            let mut state = self.inner.state.borrow_mut();
            let sequence = state.next_child + u64::from(object.is_some());
            let child = match (object, widget) {
                (Some(object), Some(widget)) => Some(RevealerChildSnapshot {
                    id: RevealerChildId {
                        owner: state.owner,
                        sequence,
                    },
                    object,
                    widget,
                }),
                _ => None,
            };
            let new_handler = match &child {
                Some(child) => Some(self.adopt(state.owner, child)?),
                None => None,
            };
            let before = state.snapshot.clone();
            let mut after = before.clone();
            after.child_visible = child.is_some() && after.position != 0.0;
            after.child = child;
            // Fail before detaching the old slot; no user code runs between these operations.
            let visibility = commit_visibility(state.owner, &after)?;
            let handler = state.child_handler.take();
            if let Some(old) = &before.child {
                old.widget.release_container_parent(state.owner);
            }
            after.revision = before.revision.wrapping_add(1);
            after.allocation = None;
            state.next_child = sequence;
            state.child_handler = new_handler;
            state.snapshot = after.clone();
            let detached = before.child.clone();
            let change = RevealerChange {
                kind: RevealerChangeKind::Child,
                before,
                after,
            };
            (change, detached, handler, visibility)
        };
        if let (Some(child), Some(handler)) = (&detached, handler) {
            child.widget.disconnect_changed(handler);
        }
        drop(detached);
        // GTK parents content of a realized Revealer in its bin window.
        let bin = self.inner.bin_window.borrow().clone();
        if let (Some(bin), Some(child)) = (bin, &change.after.child) {
            if !child.widget.get_realized() {
                child
                    .widget
                    .set_parent_window(Some(bin))
                    .map_err(|_| RevealerError::Native)?;
            }
        }
        self.publish_parent_change(change, transitions, visibility, removed_visible)
    }

    fn adopt(
        &self,
        owner: OwnerId,
        child: &RevealerChildSnapshot,
    ) -> Result<HandlerId, RevealerError> {
        child
            .widget
            .claim_container_parent(owner, &self.inner.widget)?;
        let id = child.id;
        let weak = self.downgrade();
        let handler = child.widget.connect_changed(move |change| {
            let Some(revealer) = weak.upgrade() else {
                return;
            };
            // Read current shared state rather than event.current: observers may reenter.
            let _ = match change {
                WidgetChange::Destroyed => revealer.remove(id),
                WidgetChange::ChildVisible(_) => revealer.observe_child_visibility(id),
                _ => Ok(()),
            };
        });
        handler.map_err(|error| {
            child.widget.release_container_parent(owner);
            error.into()
        })
    }

    /// Remove an exact admission without destroying its shared state.
    pub fn remove(&self, id: RevealerChildId) -> Result<(), RevealerError> {
        self.live()?;
        let child = {
            let state = self.inner.state.borrow();
            if id.owner != state.owner {
                return Err(RevealerError::ForeignChild);
            }
            let child = state.snapshot.child.as_ref().filter(|child| child.id == id);
            child.ok_or(RevealerError::MissingChild)?.widget.clone()
        };
        let transition = if child.is_destroyed() {
            None
        } else {
            Some(child.prepare_parent_transition(None)?)
        };
        let removed_visible = child.is_visible();
        let (change, handler) = {
            let mut state = self.inner.state.borrow_mut();
            child.release_container_parent(state.owner);
            let handler = state.child_handler.take();
            let before = state.snapshot.clone();
            let mut after = before.clone();
            after.child = None;
            after.child_visible = false;
            after.allocation = None;
            after.revision = before.revision.wrapping_add(1);
            state.snapshot = after.clone();
            let change = RevealerChange {
                kind: RevealerChangeKind::Child,
                before,
                after,
            };
            (change, handler)
        };
        if let Some(handler) = handler {
            child.disconnect_changed(handler);
        }
        self.publish_parent_change(
            change,
            transition.into_iter().collect(),
            None,
            removed_visible,
        )
    }

    fn publish_parent_change(
        &self,
        change: RevealerChange,
        transitions: Vec<crate::widget::WidgetParentTransition>,
        visibility: Option<(WidgetState, PropertyChange<bool>)>,
        removed_visible: bool,
    ) -> Result<(), RevealerError> {
        for transition in transitions {
            transition.publish_now()?;
        }
        if let Some((widget, change)) = visibility {
            widget.emit_child_visible_change(change);
        }
        if removed_visible {
            self.widget().queue_resize()?;
        }
        self.inner.changed.emit(&change);
        Ok(())
    }

    /// Publish the target first, then decide position/tracker work from live state. Animation needs
    /// mapped, enabled policy, nonzero duration and a transition; identical targets do not restart.
    pub fn set_reveal_child(&self, reveal: bool) -> Result<(), RevealerError> {
        self.live()?;
        let target = if reveal { 1.0 } else { 0.0 };
        let change = {
            let mut state = self.inner.state.borrow_mut();
            if state.snapshot.target_position == target {
                return Ok(());
            }
            let before = state.snapshot.clone();
            let mut after = before.clone();
            capture_shared_visibility(&mut after);
            after.target_position = target;
            after.revision = before.revision.wrapping_add(1);
            state.snapshot = after.clone();
            RevealerChange {
                kind: RevealerChangeKind::Target,
                before,
                after,
            }
        };
        self.notify_property(RevealerProperty::RevealChild, &change);
        self.inner.changed.emit(&change);
        let animations = self.widget().setting_boolean("gtk-enable-animations", true);
        self.commit(RevealerChangeKind::Progress, |snapshot| {
            if snapshot.mapped
                && snapshot.animations_enabled
                && animations
                && snapshot.duration_ms != 0
                && snapshot.effective_transition() != RevealerTransitionType::None
            {
                snapshot.allocation = None;
                snapshot.animation = Some(RevealerAnimationSnapshot {
                    source_position: snapshot.position,
                    duration_ns: u64::from(snapshot.duration_ms)
                        * REVEALER_NANOSECONDS_PER_MILLISECOND,
                    first_frame_ns: None,
                    last_frame_ns: None,
                    iteration: 0.0,
                });
                Intents::default()
            } else {
                // Uses the requested target; recursive observers may have changed the stored one.
                assign_position(snapshot, target)
            }
        })
    }

    /// Sample a monotonic caller frame: backwards input is rejected, equal frames are accepted,
    /// zero is a valid first frame. Iteration one reaches target but keeps the tick.
    pub fn advance_frame(&self, now_ns: u64) -> Result<(), RevealerError> {
        self.live()?;
        {
            let mut state = self.inner.state.borrow_mut();
            if state
                .last_observed_ns
                .is_some_and(|previous| now_ns < previous)
            {
                return Err(RevealerError::TimeWentBackwards);
            }
            state.last_observed_ns = Some(now_ns);
        }
        self.commit(RevealerChangeKind::Progress, |after| {
            let Some(mut animation) = after.animation else {
                return Intents::default();
            };
            match animation.last_frame_ns {
                Some(previous) => {
                    animation.iteration +=
                        (now_ns - previous) as f64 / animation.duration_ns.max(1) as f64
                }
                None => animation.first_frame_ns = Some(now_ns),
            }
            animation.last_frame_ns = Some(now_ns);
            // Robert Penner ease-out cubic over the clamped iteration.
            let offset = animation.iteration.clamp(0.0, COMPLETE_REVEALER_ITERATION)
                - COMPLETE_REVEALER_ITERATION;
            let ease = offset * offset * offset + COMPLETE_REVEALER_ITERATION;
            let position = animation.source_position
                + ease * (after.target_position - animation.source_position);
            after.animation =
                (animation.iteration <= COMPLETE_REVEALER_ITERATION).then_some(animation);
            assign_position(after, position)
        })
    }

    /// Store the next-transition duration. A running tracker keeps its captured duration.
    pub fn set_transition_duration(&self, duration_ms: u32) -> Result<(), RevealerError> {
        self.commit(RevealerChangeKind::Duration, |snapshot| {
            snapshot.duration_ms = duration_ms;
            Intents::default()
        })
    }

    /// Store the type and request resize only on change, without restarting a running tracker.
    pub fn set_transition_type(
        &self,
        transition: RevealerTransitionType,
    ) -> Result<(), RevealerError> {
        self.commit(RevealerChangeKind::Transition, |snapshot| {
            let changed = snapshot.transition != transition;
            snapshot.transition = transition;
            if changed {
                snapshot.allocation = None;
            }
            Intents {
                resize: changed,
                ..Intents::default()
            }
        })
    }

    /// Resolve explicit direction without claiming inherited/native Widget direction.
    pub fn set_direction(&self, direction: WidgetLayoutDirection) -> Result<(), RevealerError> {
        self.commit(RevealerChangeKind::Direction, |snapshot| {
            let changed = snapshot.direction != direction;
            snapshot.direction = direction;
            if changed {
                snapshot.allocation = None;
            }
            Intents {
                resize: changed,
                ..Intents::default()
            }
        })
    }

    /// Affects future target starts, leaving a running tracker intact.
    pub fn set_animations_enabled(&self, enabled: bool) -> Result<(), RevealerError> {
        self.commit(RevealerChangeKind::AnimationPolicy, |snapshot| {
            snapshot.animations_enabled = enabled;
            Intents::default()
        })
    }

    /// Mapping a locally hidden owner is rejected. Unmap snaps position to target and removes
    /// the tick; mapping never restarts it.
    pub fn set_mapped(&self, mapped: bool) -> Result<(), RevealerError> {
        self.live()?;
        if mapped && !self.inner.widget.is_visible() {
            return Err(RevealerError::CannotMapHidden);
        }
        self.commit(RevealerChangeKind::Mapping, |snapshot| {
            if snapshot.mapped == mapped {
                return Intents::default();
            }
            snapshot.mapped = mapped;
            snapshot.allocation = None;
            if mapped {
                return Intents::default();
            }
            snapshot.animation = None;
            let target = snapshot.target_position;
            if snapshot.position != target {
                assign_position(snapshot, target)
            } else {
                Intents::default()
            }
        })
    }

    pub(crate) fn commit_allocation(
        &self,
        expected_revision: u64,
        allocation: RevealerAllocation,
    ) -> Result<(), RevealerError> {
        if self.current_revision() != expected_revision {
            return Err(RevealerError::ObsoleteSnapshot);
        }
        self.commit(RevealerChangeKind::Allocated, |snapshot| {
            snapshot.allocation = Some(allocation);
            Intents::default()
        })
    }

    /// Observe committed state changes; capture WeakRevealer to avoid cycles.
    pub fn connect_changed(&self, callback: impl Fn(&RevealerChange) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.inner.changed.disconnect(handler)
    }

    /// Property notifications, including repeated completion without a value change.
    pub fn connect_property_notified(
        &self,
        callback: impl Fn(&RevealerPropertyNotification) + 'static,
    ) -> HandlerId {
        self.inner.property_notified.connect(callback)
    }

    pub fn disconnect_property_notified(&self, handler: HandlerId) -> bool {
        self.inner.property_notified.disconnect(handler)
    }

    fn destroy_child(&self) {
        let (change, handler) = {
            let mut state = self.inner.state.borrow_mut();
            let before = state.snapshot.clone();
            let mut after = before.clone();
            after.child = None;
            after.child_visible = false;
            after.mapped = false;
            after.animation = None;
            after.revision = before.revision.wrapping_add(1);
            let handler = state.child_handler.take();
            if let Some(child) = &before.child {
                child.widget.release_container_parent(state.owner);
            }
            state.snapshot = after.clone();
            let change = RevealerChange {
                kind: RevealerChangeKind::Destroyed,
                before,
                after,
            };
            (change, handler)
        };
        if let Some(child) = &change.before.child {
            if let Some(handler) = handler {
                child.widget.disconnect_changed(handler);
            }
            child.widget.destroy();
        }
        self.inner.changed.emit(&change);
    }

    // The creating flag stops reentrant tick registration while the clock is being attached.
    fn synchronize_tick(&self) -> Result<(), RevealerError> {
        if !self.animating() || self.widget().is_destroyed() {
            if let Some(tick) = self.inner.tick.take() {
                self.widget().remove_tick_callback(tick);
            }
            return Ok(());
        }
        if self.inner.tick.get().is_some() || self.inner.creating_tick.replace(true) {
            return Ok(());
        }
        let weak = self.downgrade();
        let tick = self.widget().add_tick_callback(move |event| {
            let Some(revealer) = weak.upgrade() else {
                return false;
            };
            let time = event.clock.get_frame_time().ok().and_then(|time| {
                u64::try_from(time)
                    .ok()?
                    .checked_mul(REVEALER_NANOSECONDS_PER_MICROSECOND)
            });
            if let Some(time) = time {
                let _ = revealer.advance_frame(time);
            }
            let active = !revealer.widget().is_destroyed() && revealer.animating();
            if !active {
                revealer.inner.tick.set(None);
            }
            active
        });
        self.inner.creating_tick.set(false);
        let tick = tick?;
        if !self.widget().is_destroyed() && self.animating() {
            self.inner.tick.set(Some(tick));
        } else {
            self.widget().remove_tick_callback(tick);
        }
        Ok(())
    }
}
