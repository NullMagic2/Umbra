//! Module: hex_toolkit.cursor_blink
//! Purpose: Schedule source-compatible caret phases on the actual toolkit event loop.
//! Created: 2026-10-27
//! Architecture: Widgets supply current eligibility/settings and consume phase changes.
//! RuntimeTimingService owns real loop timeouts; dropping a RuntimeTimer removes its source,
//! and timers are armed before the phase callback so reentrant stops win. No timer threads
//! or native display operations are started here. GTK3.24.52 gtktextview.c and
//! gtkentry.c define their distinct initial phases and shared on/off cadence.

use crate::context::{
    ContextError, MainLoop, RuntimeTimer, RuntimeTimingService, WeakRuntimeTimingService,
};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

const CURSOR_PHASE_DIVISOR: u64 = 3;
const CURSOR_ON_MULTIPLIER: u64 = 2;
const CURSOR_OFF_MULTIPLIER: u64 = 1;
const CURSOR_PEND_MULTIPLIER: u64 = 3;
const MILLISECONDS_PER_SECOND: u64 = 1000;
pub const DEFAULT_CURSOR_BLINK_TIME_MS: u64 = 1200;
pub const DEFAULT_CURSOR_BLINK_TIMEOUT_SECONDS: u64 = 10;
pub const MIN_CURSOR_BLINK_TIME_MS: u64 = 100;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CursorBlinkPolicy {
    pub enabled: bool,
    pub cycle_milliseconds: u64,
    pub timeout_seconds: u64,
}

impl Default for CursorBlinkPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            cycle_milliseconds: DEFAULT_CURSOR_BLINK_TIME_MS,
            timeout_seconds: DEFAULT_CURSOR_BLINK_TIMEOUT_SECONDS,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CursorBlinkGate {
    pub visible: bool,
    pub editable: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CursorBlinkSnapshot {
    pub visible: bool,
    pub scheduled: bool,
    pub elapsed_milliseconds: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CursorBlinkError {
    InvalidPolicy,
    Context(ContextError),
}

impl std::fmt::Display for CursorBlinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "caret blink: {self:?}")
    }
}

impl std::error::Error for CursorBlinkError {}

struct Inner {
    timing: WeakRuntimeTimingService,
    owned_timing: Option<RuntimeTimingService>,
    callback: Rc<dyn Fn(CursorBlinkSnapshot)>,
    initial_multiplier: u64,
    policy: Cell<CursorBlinkPolicy>,
    gate: Cell<CursorBlinkGate>,
    timer: RefCell<Option<RuntimeTimer>>,
    visible: Cell<bool>,
    elapsed: Cell<u64>,
    exhausted: Cell<bool>,
    error: Cell<Option<CursorBlinkError>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        drop(self.timer.get_mut().take());
        if let Some(service) = self.owned_timing.take() {
            service.close();
        }
    }
}

#[derive(Clone)]
pub struct CursorBlink(Rc<Inner>);

impl CursorBlink {
    pub fn new(main_loop: MainLoop, callback: impl Fn(CursorBlinkSnapshot) + 'static) -> Self {
        let service = RuntimeTimingService::new(main_loop);
        Self::create(
            service.downgrade(),
            Some(service),
            CURSOR_OFF_MULTIPLIER,
            callback,
        )
    }

    pub fn with_service(
        service: WeakRuntimeTimingService,
        callback: impl Fn(CursorBlinkSnapshot) + 'static,
    ) -> Self {
        Self::create(service, None, CURSOR_OFF_MULTIPLIER, callback)
    }

    pub(crate) fn for_entry(
        main_loop: MainLoop,
        callback: impl Fn(CursorBlinkSnapshot) + 'static,
    ) -> Self {
        let service = RuntimeTimingService::new(main_loop);
        Self::create(
            service.downgrade(),
            Some(service),
            CURSOR_ON_MULTIPLIER,
            callback,
        )
    }

    pub(crate) fn entry_with_service(
        service: WeakRuntimeTimingService,
        callback: impl Fn(CursorBlinkSnapshot) + 'static,
    ) -> Self {
        Self::create(service, None, CURSOR_ON_MULTIPLIER, callback)
    }

    fn create(
        timing: WeakRuntimeTimingService,
        owned_timing: Option<RuntimeTimingService>,
        initial_multiplier: u64,
        callback: impl Fn(CursorBlinkSnapshot) + 'static,
    ) -> Self {
        Self(Rc::new(Inner {
            timing,
            owned_timing,
            callback: Rc::new(callback),
            initial_multiplier,
            policy: Cell::new(CursorBlinkPolicy::default()),
            gate: Cell::new(CursorBlinkGate::default()),
            timer: RefCell::new(None),
            visible: Cell::new(false),
            elapsed: Cell::new(0),
            exhausted: Cell::new(false),
            error: Cell::new(None),
        }))
    }

    pub fn timing_service(&self) -> WeakRuntimeTimingService {
        self.0.timing.clone()
    }

    pub fn snapshot(&self) -> CursorBlinkSnapshot {
        CursorBlinkSnapshot {
            visible: self.0.visible.get(),
            scheduled: self.0.timer.borrow().is_some() && self.0.timing.upgrade().is_some(),
            elapsed_milliseconds: self.0.elapsed.get(),
        }
    }

    /// Returns the last failure of a timer-driven phase change.
    pub fn take_error(&self) -> Option<CursorBlinkError> {
        self.0.error.take()
    }

    fn retire_timer(&self) {
        let retired = self.0.timer.borrow_mut().take();
        drop(retired);
    }

    fn publish(&self, visible: bool) {
        if self.0.visible.replace(visible) != visible {
            let callback = self.0.callback.clone();
            callback(self.snapshot());
        }
    }

    fn schedule(&self, milliseconds: u64) -> Result<(), CursorBlinkError> {
        let timing = self
            .0
            .timing
            .upgrade()
            .ok_or(CursorBlinkError::Context(ContextError::Closed))?;
        let weak = Rc::downgrade(&self.0);
        let timer = timing
            .timeout(milliseconds, move || {
                if let Some(inner) = weak.upgrade() {
                    let blink = CursorBlink(inner);
                    if let Err(error) = blink.fire() {
                        blink.0.error.set(Some(error));
                    }
                }
            })
            .map_err(CursorBlinkError::Context)?;
        let retired = self.0.timer.replace(Some(timer));
        drop(retired);
        Ok(())
    }

    pub fn check(
        &self,
        policy: CursorBlinkPolicy,
        gate: CursorBlinkGate,
    ) -> Result<(), CursorBlinkError> {
        if !(MIN_CURSOR_BLINK_TIME_MS..=i32::MAX as u64).contains(&policy.cycle_milliseconds)
            || policy.timeout_seconds == 0
            || policy.timeout_seconds > i32::MAX as u64
        {
            return Err(CursorBlinkError::InvalidPolicy);
        }
        let changed = self.0.policy.replace(policy) != policy || self.0.gate.get() != gate;
        self.0.gate.set(gate);
        if changed {
            self.retire_timer();
            self.0.exhausted.set(false);
        }
        if !gate.visible {
            self.retire_timer();
            self.publish(false);
            return Ok(());
        }
        if !policy.enabled || !gate.editable {
            self.retire_timer();
            self.publish(true);
            return Ok(());
        }
        if self.0.timing.upgrade().is_none() {
            self.retire_timer();
            self.publish(true);
            return Err(CursorBlinkError::Context(ContextError::Closed));
        }
        if self.0.timer.borrow().is_none() && !self.0.exhausted.get() {
            self.schedule(
                policy.cycle_milliseconds * self.0.initial_multiplier / CURSOR_PHASE_DIVISOR,
            )?;
            self.publish(true);
        }
        Ok(())
    }

    pub fn reset(&self) -> Result<(), CursorBlinkError> {
        self.reset_elapsed();
        self.pend()
    }

    /// Shows the caret and restarts the cycle after the longer pend delay.
    pub fn pend(&self) -> Result<(), CursorBlinkError> {
        let policy = self.0.policy.get();
        let gate = self.0.gate.get();
        if gate.visible && gate.editable && policy.enabled {
            self.retire_timer();
            self.schedule(
                policy.cycle_milliseconds * CURSOR_PEND_MULTIPLIER / CURSOR_PHASE_DIVISOR,
            )?;
            self.publish(true);
        }
        Ok(())
    }

    pub(crate) fn reset_elapsed(&self) {
        self.0.elapsed.set(0);
        self.0.exhausted.set(false);
    }

    pub fn stop(&self) {
        self.0.gate.set(CursorBlinkGate::default());
        self.retire_timer();
        self.publish(false);
    }

    fn fire(&self) -> Result<(), CursorBlinkError> {
        self.retire_timer();
        let policy = self.0.policy.get();
        let gate = self.0.gate.get();
        if !gate.visible {
            self.publish(false);
            return Ok(());
        }
        if !gate.editable || !policy.enabled {
            self.publish(true);
            return Ok(());
        }
        if policy.timeout_seconds < i32::MAX as u64 / MILLISECONDS_PER_SECOND
            && self.0.elapsed.get() > policy.timeout_seconds * MILLISECONDS_PER_SECOND
        {
            self.0.exhausted.set(true);
            self.publish(true);
            return Ok(());
        }
        let visible = !self.0.visible.get();
        let multiplier = if visible {
            CURSOR_ON_MULTIPLIER
        } else {
            CURSOR_OFF_MULTIPLIER
        };
        if visible {
            let elapsed = self.0.elapsed.get();
            self.0
                .elapsed
                .set(elapsed.saturating_add(policy.cycle_milliseconds));
        }
        self.schedule(policy.cycle_milliseconds * multiplier / CURSOR_PHASE_DIVISOR)?;
        self.publish(visible);
        Ok(())
    }
}
