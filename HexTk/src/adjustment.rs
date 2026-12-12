//! Module: hex_toolkit::adjustment
//! Purpose: Own a finite bounded numeric adjustment and explicit change signals.
//! Created: 2026-10-05
//! Architecture: Layout and range widgets share finite numeric state; Signal dispatches
//! committed callbacks and typed property batches. Class callbacks run before signal
//! handlers; numeric animation follows a caller-owned frame clock.
//! Behavioral provenance: GTK 3.24.52 gtk/gtkadjustment.c, GTK Team, Peter Mattis,
//! Spencer Kimball and Josh MacDonald, LGPL-2.0-or-later. This independently written
//! Rust model follows the reviewed numeric and changed/value-changed sequencing
//! within its documented finite domain.

use crate::frame_pacing::{GdkFrameClock, GdkFrameClockError, GdkFramePhase};
use crate::signal::{HandlerId, Signal};
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

/// Finite numeric properties keep signed increments/page size and crossed raw bounds.
/// Value writes clamp against upper minus page size first, then lower, as GTK does.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AdjustmentSnapshot {
    pub value: f64,
    pub lower: f64,
    pub upper: f64,
    pub step_increment: f64,
    pub page_increment: f64,
    pub page_size: f64,
}

impl AdjustmentSnapshot {
    fn validate_properties(self) -> Result<(), AdjustmentError> {
        if [
            self.value,
            self.lower,
            self.upper,
            self.step_increment,
            self.page_increment,
            self.page_size,
        ]
        .iter()
        .any(|value| !value.is_finite())
        {
            return Err(AdjustmentError::NonFinite);
        }
        Ok(())
    }

    pub(crate) fn clamped_value(self, value: f64) -> f64 {
        // Clamp maximum first, then minimum: oversized pages collapse to lower, and an
        // infinite intermediate from finite subtraction collapses to lower, never stored.
        value.min(self.upper - self.page_size).max(self.lower)
    }
}

/// Invalid inputs refuse before numeric mutation. These errors are additional policy,
/// not GTK warnings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AdjustmentError {
    NonFinite,
    InvertedBounds,
    /// A consumer requires nonnegative page size; raw Adjustment storage permits it.
    NegativePageSize,
    /// clamp_page received a requested lower endpoint greater than its upper.
    InvertedPage,
}

impl std::fmt::Display for AdjustmentError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "adjustment: {self:?}")
    }
}

impl std::error::Error for AdjustmentError {}

const ADJUSTMENT_MICROSECONDS_PER_MILLISECOND: i64 = 1000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AdjustmentAnimationError {
    Adjustment(AdjustmentError),
    Clock(GdkFrameClockError),
    TimeOverflow,
}

impl std::fmt::Display for AdjustmentAnimationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "adjustment animation: {self:?}")
    }
}

impl std::error::Error for AdjustmentAnimationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Adjustment(error) => Some(error),
            Self::Clock(error) => Some(error),
            Self::TimeOverflow => None,
        }
    }
}

impl From<GdkFrameClockError> for AdjustmentAnimationError {
    fn from(error: GdkFrameClockError) -> Self {
        Self::Clock(error)
    }
}

impl From<AdjustmentError> for AdjustmentAnimationError {
    fn from(error: AdjustmentError) -> Self {
        Self::Adjustment(error)
    }
}

#[derive(Clone, Copy)]
struct AnimationTiming {
    source: f64,
    target: f64,
    start_us: i64,
    end_us: i64,
}

/// One running animation: owns its clock update subscription and updating request.
struct AnimationRun {
    clock: GdkFrameClock,
    timing: Cell<AnimationTiming>,
    handler: Cell<Option<HandlerId>>,
    updating: Cell<bool>,
}

impl AnimationRun {
    fn finish(&self) {
        if let Some(handler) = self.handler.take() {
            self.clock.disconnect(handler);
        }
        if self.updating.replace(false) {
            // The counter was raised by this run, so the balancing decrement cannot underflow.
            let _ = self.clock.end_updating();
        }
    }
}

impl Drop for AnimationRun {
    fn drop(&mut self) {
        self.finish();
    }
}

#[derive(Default)]
struct AnimationState {
    clock: Option<GdkFrameClock>,
    duration_ms: u32,
    running: Option<Rc<AnimationRun>>,
}

// Related adjustments share this notification domain, not a process global. Only non-value
// property batches advance the wrapping change stamp.
#[derive(Clone, Default)]
pub struct AdjustmentDomain(Rc<Cell<u64>>);

impl AdjustmentDomain {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn same_object(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    fn stamp(&self) -> u64 {
        self.0.get()
    }

    fn advance(&self) {
        self.0.set(self.0.get().wrapping_add(1));
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AdjustmentProperty {
    Value,
    Lower,
    Upper,
    StepIncrement,
    PageIncrement,
    PageSize,
}

impl AdjustmentProperty {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Value => "value",
            Self::Lower => "lower",
            Self::Upper => "upper",
            Self::StepIncrement => "step-increment",
            Self::PageIncrement => "page-increment",
            Self::PageSize => "page-size",
        }
    }

    pub fn get(self, snapshot: AdjustmentSnapshot) -> f64 {
        match self {
            Self::Value => snapshot.value,
            Self::Lower => snapshot.lower,
            Self::Upper => snapshot.upper,
            Self::StepIncrement => snapshot.step_increment,
            Self::PageIncrement => snapshot.page_increment,
            Self::PageSize => snapshot.page_size,
        }
    }

    fn field(self, snapshot: &mut AdjustmentSnapshot) -> &mut f64 {
        match self {
            Self::Value => &mut snapshot.value,
            Self::Lower => &mut snapshot.lower,
            Self::Upper => &mut snapshot.upper,
            Self::StepIncrement => &mut snapshot.step_increment,
            Self::PageIncrement => &mut snapshot.page_increment,
            Self::PageSize => &mut snapshot.page_size,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AdjustmentNotification {
    pub property: AdjustmentProperty,
    pub value: f64,
}

/// Class handlers run before connected handlers of the matching signal.
pub trait AdjustmentClass {
    fn changed(&self, _adjustment: &Adjustment) {}

    fn value_changed(&self, _adjustment: &Adjustment) {}
}

struct Inner {
    domain: AdjustmentDomain,
    state: RefCell<AdjustmentSnapshot>,
    changed: Signal<AdjustmentSnapshot>,
    value_changed: Signal<AdjustmentSnapshot>,
    class: RefCell<Option<Rc<dyn AdjustmentClass>>>,
    property_notify: Signal<AdjustmentNotification>,
    freeze_depth: Cell<usize>,
    pending: RefCell<Vec<AdjustmentProperty>>,
    // G_SIGNAL_NO_RECURSE: [changed, value-changed] emissions running, and restart requests.
    emitting: [Cell<bool>; 2],
    restart: [Cell<bool>; 2],
    animation: RefCell<AnimationState>,
}

/// Shared finite numeric state; clones share observers (use WeakAdjustment to avoid cycles).
/// Last-owner drop releases callbacks and animation; animation needs a caller-thread frame clock.
#[derive(Clone)]
pub struct Adjustment {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakAdjustment {
    inner: Weak<Inner>,
}

/// One balanced level of the source's property notification freeze; dropping it thaws.
pub struct AdjustmentNotificationFreeze(Adjustment);

impl AdjustmentNotificationFreeze {
    pub fn finish(self) {}
}

impl Drop for AdjustmentNotificationFreeze {
    fn drop(&mut self) {
        self.0.thaw_notify();
    }
}

impl WeakAdjustment {
    pub fn upgrade(&self) -> Option<Adjustment> {
        self.inner.upgrade().map(|inner| Adjustment { inner })
    }
}

impl Adjustment {
    /// Store all finite raw properties before clamping the initial value. Crossed
    /// bounds collapse it to lower; signed page size can extend the upper limit.
    pub fn new(
        value: f64,
        lower: f64,
        upper: f64,
        step_increment: f64,
        page_increment: f64,
        page_size: f64,
    ) -> Result<Self, AdjustmentError> {
        Self::with_domain(
            &AdjustmentDomain::new(),
            value,
            lower,
            upper,
            step_increment,
            page_increment,
            page_size,
        )
    }

    pub fn with_domain(
        domain: &AdjustmentDomain,
        value: f64,
        lower: f64,
        upper: f64,
        step_increment: f64,
        page_increment: f64,
        page_size: f64,
    ) -> Result<Self, AdjustmentError> {
        let mut state = AdjustmentSnapshot {
            value,
            lower,
            upper,
            step_increment,
            page_increment,
            page_size,
        };
        state.validate_properties()?;
        state.value = state.clamped_value(value);
        // GTK initializes stored value to positive zero and skips equal writes.
        if state.value == 0.0 {
            state.value = 0.0;
        }
        Ok(Self {
            inner: Rc::new(Inner {
                domain: domain.clone(),
                state: RefCell::new(state),
                changed: Signal::new(),
                value_changed: Signal::new(),
                class: RefCell::new(None),
                property_notify: Signal::new(),
                freeze_depth: Cell::new(0),
                pending: RefCell::new(Vec::new()),
                emitting: Default::default(),
                restart: Default::default(),
                animation: RefCell::new(AnimationState::default()),
            }),
        })
    }

    pub fn snapshot(&self) -> AdjustmentSnapshot {
        *self.inner.state.borrow()
    }

    pub fn domain(&self) -> AdjustmentDomain {
        self.inner.domain.clone()
    }

    pub fn downgrade(&self) -> WeakAdjustment {
        WeakAdjustment {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn same_owner(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.inner, &other.inner)
    }

    /// Register a changed observer. Payload is the snapshot at emission start.
    /// Connections follow connection order; callbacks may safely read or mutate.
    pub fn connect_changed(&self, callback: impl Fn(&AdjustmentSnapshot) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn connect_changed_after(
        &self,
        callback: impl Fn(&AdjustmentSnapshot) + 'static,
    ) -> HandlerId {
        self.inner.changed.connect_after(callback)
    }

    pub fn connect_value_changed_after(
        &self,
        callback: impl Fn(&AdjustmentSnapshot) + 'static,
    ) -> HandlerId {
        self.inner.value_changed.connect_after(callback)
    }

    /// Remove a changed observer; foreign or already-removed IDs return false.
    pub fn disconnect_changed(&self, id: HandlerId) -> bool {
        self.inner.changed.disconnect(id)
    }

    /// Register a value-changed observer. Payload is the snapshot at emission start.
    pub fn connect_value_changed(
        &self,
        callback: impl Fn(&AdjustmentSnapshot) + 'static,
    ) -> HandlerId {
        self.inner.value_changed.connect(callback)
    }

    /// Remove a value-changed observer; foreign or already-removed IDs return false.
    pub fn disconnect_value_changed(&self, id: HandlerId) -> bool {
        self.inner.value_changed.disconnect(id)
    }

    /// Return the current value, possibly outside bounds after property-only setters.
    pub fn get_value(&self) -> f64 {
        self.snapshot().value
    }

    pub fn get_lower(&self) -> f64 {
        self.snapshot().lower
    }

    pub fn get_upper(&self) -> f64 {
        self.snapshot().upper
    }

    pub fn get_step_increment(&self) -> f64 {
        self.snapshot().step_increment
    }

    pub fn get_page_increment(&self) -> f64 {
        self.snapshot().page_increment
    }

    pub fn get_page_size(&self) -> f64 {
        self.snapshot().page_size
    }

    /// Return the nonzero increment of least absolute magnitude, retaining sign.
    /// If both are zero, return zero. Equal nonzero magnitudes choose page increment.
    pub fn get_minimum_increment(&self) -> f64 {
        let state = self.snapshot();
        if state.step_increment == 0.0 && state.page_increment == 0.0 {
            0.0
        } else if state.step_increment == 0.0 {
            state.page_increment
        } else if state.page_increment == 0.0
            || state.step_increment.abs() < state.page_increment.abs()
        {
            state.step_increment
        } else {
            state.page_increment
        }
    }

    /// Clamp a finite value maximum-first, then minimum, and emit only if different.
    /// A page larger than the range collapses the allowed value to lower. Stops animation.
    pub fn set_value(&self, value: f64) -> Result<(), AdjustmentError> {
        if !value.is_finite() {
            return Err(AdjustmentError::NonFinite);
        }
        self.cancel_running();
        let next = self.snapshot().clamped_value(value);
        self.store_value(next);
        Ok(())
    }

    /// Stores value unclamped and emits value-changed when it differs.
    fn store_value(&self, value: f64) {
        let changed = std::mem::replace(&mut self.inner.state.borrow_mut().value, value) != value;
        if changed {
            self.value_changed();
        }
    }

    fn set_property(
        &self,
        property: AdjustmentProperty,
        value: f64,
    ) -> Result<(), AdjustmentError> {
        let old = self.snapshot();
        let mut next = old;
        *property.field(&mut next) = value;
        next.validate_properties()?;
        if next == old {
            return Ok(());
        }
        *self.inner.state.borrow_mut() = next;
        let queued = self.inner.freeze_depth.get() != 0;
        self.notify_property(property);
        if !queued {
            self.inner.domain.advance();
            self.changed();
        }
        Ok(())
    }

    /// Raw bounds may cross without changing value; observers see the committed
    /// bound before changed. Nonfinite input is rejected before mutation.
    pub fn set_lower(&self, lower: f64) -> Result<(), AdjustmentError> {
        self.set_property(AdjustmentProperty::Lower, lower)
    }

    /// Change only upper and emit changed if different. Existing value is not clamped.
    pub fn set_upper(&self, upper: f64) -> Result<(), AdjustmentError> {
        self.set_property(AdjustmentProperty::Upper, upper)
    }

    /// Change only the signed step increment and emit changed if different.
    pub fn set_step_increment(&self, step_increment: f64) -> Result<(), AdjustmentError> {
        self.set_property(AdjustmentProperty::StepIncrement, step_increment)
    }

    /// Change only the signed page increment and emit changed if different.
    pub fn set_page_increment(&self, page_increment: f64) -> Result<(), AdjustmentError> {
        self.set_property(AdjustmentProperty::PageIncrement, page_increment)
    }

    /// Change only signed page size and emit changed if different.
    /// Existing value remains untouched until set_value, configure or clamp_page.
    pub fn set_page_size(&self, page_size: f64) -> Result<(), AdjustmentError> {
        self.set_property(AdjustmentProperty::PageSize, page_size)
    }

    // Commit all properties and the clamped value before thawing. Force changed only if no
    // non-value batch in the shared domain dispatched, preserving source ordering across reentry.
    pub fn configure(
        &self,
        value: f64,
        lower: f64,
        upper: f64,
        step_increment: f64,
        page_increment: f64,
        page_size: f64,
    ) -> Result<(), AdjustmentError> {
        let old_stamp = self.inner.domain.stamp();
        let mut next = AdjustmentSnapshot {
            value,
            lower,
            upper,
            step_increment,
            page_increment,
            page_size,
        };
        next.validate_properties()?;
        next.value = next.clamped_value(value);
        let value_changed = {
            let mut state = self.inner.state.borrow_mut();
            let value_changed = state.value != next.value;
            if !value_changed {
                next.value = state.value;
            }
            *state = next;
            value_changed
        };
        self.freeze_notify();
        for property in [
            AdjustmentProperty::Lower,
            AdjustmentProperty::Upper,
            AdjustmentProperty::StepIncrement,
            AdjustmentProperty::PageIncrement,
            AdjustmentProperty::PageSize,
        ] {
            self.notify_property(property);
        }
        self.thaw_notify();
        if old_stamp == self.inner.domain.stamp() {
            self.changed();
        }
        if value_changed {
            self.value_changed();
        }
        Ok(())
    }

    /// Move the visible page to contain a finite ordered range clipped to bounds: page end first,
    /// then start. Signals if either step adjusts, even when the value is unchanged.
    pub fn clamp_page(&self, lower: f64, upper: f64) -> Result<(), AdjustmentError> {
        if !lower.is_finite() || !upper.is_finite() {
            return Err(AdjustmentError::NonFinite);
        }
        if lower > upper {
            return Err(AdjustmentError::InvertedPage);
        }
        let needs_emission = {
            let mut state = self.inner.state.borrow_mut();
            let clip = |value: f64| value.min(state.upper).max(state.lower);
            let lower = clip(lower);
            let upper = clip(upper);
            let mut needs_emission = false;
            if state.value + state.page_size < upper {
                state.value = upper - state.page_size;
                needs_emission = true;
            }
            if state.value > lower {
                state.value = lower;
                needs_emission = true;
            }
            needs_emission
        };
        if needs_emission {
            self.value_changed();
        }
        Ok(())
    }

    pub fn set_class(&self, class: Option<Rc<dyn AdjustmentClass>>) {
        let retired = self.inner.class.replace(class);
        drop(retired);
    }

    pub fn property(&self, property: AdjustmentProperty) -> f64 {
        property.get(self.snapshot())
    }

    pub fn set_numeric_property(
        &self,
        property: AdjustmentProperty,
        value: f64,
    ) -> Result<(), AdjustmentError> {
        let _freeze = self.freeze_notifications();
        match property {
            AdjustmentProperty::Value => self.set_value(value),
            _ => self.set_property(property, value),
        }?;
        self.notify_property(property);
        Ok(())
    }

    pub fn connect_property_notify(
        &self,
        callback: impl Fn(&AdjustmentNotification) + 'static,
    ) -> HandlerId {
        self.inner.property_notify.connect(callback)
    }

    pub fn disconnect_property_notify(&self, handler: HandlerId) -> bool {
        self.inner.property_notify.disconnect(handler)
    }

    pub fn freeze_notify(&self) {
        self.inner
            .freeze_depth
            .set(self.inner.freeze_depth.get() + 1);
    }

    pub fn freeze_notifications(&self) -> AdjustmentNotificationFreeze {
        self.freeze_notify();
        AdjustmentNotificationFreeze(self.clone())
    }

    /// Outermost thaw delivers queued notifications, then changed if a non-value one was queued.
    pub fn thaw_notify(&self) {
        let depth = self.inner.freeze_depth.get();
        if depth == 0 {
            return;
        }
        self.inner.freeze_depth.set(depth - 1);
        if depth != 1 {
            return;
        }
        let properties = self.inner.pending.take();
        let changed = properties
            .iter()
            .any(|property| *property != AdjustmentProperty::Value);
        for property in properties.into_iter().rev() {
            self.emit_property(property);
        }
        if changed {
            self.inner.domain.advance();
            self.changed();
        }
    }

    fn notify_property(&self, property: AdjustmentProperty) {
        if self.inner.freeze_depth.get() == 0 {
            self.emit_property(property);
            return;
        }
        let mut pending = self.inner.pending.borrow_mut();
        if !pending.contains(&property) {
            pending.push(property);
        }
    }

    fn emit_property(&self, property: AdjustmentProperty) {
        let event = AdjustmentNotification {
            property,
            value: self.property(property),
        };
        self.inner.property_notify.emit(&event);
    }

    // Both signals are G_SIGNAL_NO_RECURSE: an emission requested while the same signal runs
    // returns at once and restarts the running emission after it finishes.
    fn emit_numeric(&self, is_value: bool) {
        let slot = usize::from(is_value);
        if self.inner.emitting[slot].replace(true) {
            self.inner.restart[slot].set(true);
            return;
        }
        loop {
            self.inner.restart[slot].set(false);
            let class = self.inner.class.borrow().clone();
            if let Some(class) = class {
                if is_value {
                    class.value_changed(self);
                } else {
                    class.changed(self);
                }
            }
            let snapshot = self.snapshot();
            if is_value {
                self.inner.value_changed.emit(&snapshot);
            } else {
                self.inner.changed.emit(&snapshot);
            }
            if !self.inner.restart[slot].get() {
                break;
            }
        }
        self.inner.emitting[slot].set(false);
    }

    pub fn changed(&self) {
        self.emit_numeric(false);
    }

    pub fn value_changed(&self) {
        self.emit_numeric(true);
        self.notify_property(AdjustmentProperty::Value);
    }
}

impl Adjustment {
    fn cancel_running(&self) {
        let run = self.inner.animation.borrow_mut().running.take();
        drop(run);
    }

    fn running(&self) -> Option<Rc<AnimationRun>> {
        self.inner.animation.borrow().running.clone()
    }

    pub fn get_target_value(&self) -> f64 {
        self.running()
            .map_or_else(|| self.get_value(), |run| run.timing.get().target)
    }

    pub fn get_animation_duration(&self) -> u32 {
        self.inner.animation.borrow().duration_ms
    }

    /// Replacing the clock completes a running animation at its target first.
    pub fn enable_animation(&self, clock: Option<&GdkFrameClock>, duration_ms: u32) {
        let same = match (self.inner.animation.borrow().clock.as_ref(), clock) {
            (Some(old), Some(new)) => old.same_object(new),
            (None, None) => true,
            _ => false,
        };
        if !same {
            if let Some(run) = self.running() {
                self.store_value(run.timing.get().target);
                self.finish_if_current(&run);
            }
            let retired =
                std::mem::replace(&mut self.inner.animation.borrow_mut().clock, clock.cloned());
            drop(retired);
        }
        self.inner.animation.borrow_mut().duration_ms = duration_ms;
    }

    /// Without a clock or duration this is set_value; otherwise eases from the current value.
    pub fn animate_to_value(&self, value: f64) -> Result<(), AdjustmentAnimationError> {
        if !value.is_finite() {
            return Err(AdjustmentError::NonFinite.into());
        }
        let snapshot = self.snapshot();
        let target = snapshot.clamped_value(value);
        let (clock, duration) = {
            let state = self.inner.animation.borrow();
            (state.clock.clone(), state.duration_ms)
        };
        let Some(clock) = clock.filter(|_| duration != 0) else {
            return Ok(self.set_value(value)?);
        };
        let running = self.running();
        if running
            .as_ref()
            .is_some_and(|run| run.timing.get().target == target)
        {
            return Ok(());
        }
        let start_us = clock.get_frame_time()?;
        let end_us = start_us
            .checked_add(i64::from(duration) * ADJUSTMENT_MICROSECONDS_PER_MILLISECOND)
            .ok_or(AdjustmentAnimationError::TimeOverflow)?;
        let timing = AnimationTiming {
            source: snapshot.value,
            target,
            start_us,
            end_us,
        };
        if let Some(run) = running {
            run.timing.set(timing);
            return Ok(());
        }
        let run = Rc::new(AnimationRun {
            clock: clock.clone(),
            timing: Cell::new(timing),
            handler: Cell::new(None),
            updating: Cell::new(false),
        });
        let weak_adjustment = self.downgrade();
        let weak_run = Rc::downgrade(&run);
        let handler = clock.connect_phase(GdkFramePhase::Update, move |_| {
            if let (Some(adjustment), Some(run)) = (weak_adjustment.upgrade(), weak_run.upgrade()) {
                adjustment.update_animation(&run);
            }
        });
        run.handler.set(Some(handler));
        self.inner.animation.borrow_mut().running = Some(run.clone());
        run.updating.set(true);
        if let Err(error) = clock.begin_updating() {
            self.finish_if_current(&run);
            return Err(error.into());
        }
        Ok(())
    }

    fn finish_if_current(&self, run: &Rc<AnimationRun>) {
        let retired = {
            let mut state = self.inner.animation.borrow_mut();
            let current = state
                .running
                .as_ref()
                .is_some_and(|current| Rc::ptr_eq(current, run));
            if current { state.running.take() } else { None }
        };
        if retired.is_some() {
            run.finish();
        }
    }

    /// Applies cubic ease-out and stops at the end time or when the clock fails.
    fn update_animation(&self, run: &Rc<AnimationRun>) {
        let Ok(now) = run.clock.get_frame_time() else {
            self.finish_if_current(run);
            return;
        };
        let timing = run.timing.get();
        let completed = now >= timing.end_us;
        let mut value = timing.target;
        if !completed {
            let fraction =
                (now - timing.start_us) as f64 / (timing.end_us - timing.start_us) as f64;
            let shifted = fraction - 1.0;
            let eased = timing.source
                + (shifted * shifted * shifted + 1.0) * (timing.target - timing.source);
            if eased.is_finite() {
                value = eased;
            }
        }
        self.store_value(value);
        if completed {
            self.finish_if_current(run);
        }
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(run) = self.animation.get_mut().running.take() {
            run.finish();
        }
    }
}
