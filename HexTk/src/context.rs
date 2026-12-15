//! Module: hex_toolkit::context
//! Purpose: Own local tasks, main loops, timed callbacks and event contexts.
//! Created: 2026-10-05
//! Architecture: Applications and backends drive iteration; this module owns wake queues, scoped
//! future waits, priority-selected sources and nested event histories. main_do_event follows GTK:
//! settings and owner-change events go to their services, then grab rewriting, modality and
//! per-type capture/bubble routing reach widgets. Registered X11 windows forward core crossings.
//! Context deadlines wake tasks like GLib timeouts; registered toplevels drive their frame
//! clocks here. Rust std supplies scheduling without GTK/GLib or C executors.

use crate::identity::OwnerId;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

/// An opaque identity for one task within a main context.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct TaskId {
    owner: OwnerId,
    sequence: u64,
}

/// Failures scheduling or driving a local context.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContextError {
    ReentrantIteration,
    InvalidTimeout,
    Closed,
    /// The main loop iterates another context.
    ForeignLoop,
}

impl std::fmt::Display for ContextError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "main context: {self:?}")
    }
}

impl std::error::Error for ContextError {}

/// Futures polled and completed by one context turn.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct IterationReport {
    pub polled: usize,
    pub completed: usize,
}

type LocalTask = Pin<Box<dyn Future<Output = ()>>>;

#[derive(Default)]
struct ReadyState {
    tasks: VecDeque<TaskId>,
    // Bumped by cross-thread source admission and removal so blocked waits re-check sources.
    notifications: u64,
}

#[derive(Default)]
struct WakeQueue {
    state: Mutex<ReadyState>,
    changed: Condvar,
}

impl WakeQueue {
    fn lock(&self) -> MutexGuard<'_, ReadyState> {
        self.state.lock().expect("wake queue lock poisoned")
    }

    fn notify_external(&self) {
        let mut ready = self.lock();
        ready.notifications = ready.notifications.wrapping_add(1);
        drop(ready);
        self.changed.notify_all();
    }

    fn notifications(&self) -> u64 {
        self.lock().notifications
    }
}

struct TaskWake {
    id: TaskId,
    ready: Arc<WakeQueue>,
}

impl Wake for TaskWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.ready.lock().tasks.push_back(self.id);
        self.ready.changed.notify_one();
    }
}

struct Inner {
    owner: OwnerId,
    next_id: Cell<u64>,
    running: Cell<bool>,
    polling: RefCell<BTreeSet<TaskId>>,
    poll_cancellations: RefCell<BTreeSet<TaskId>>,
    tasks: RefCell<BTreeMap<TaskId, LocalTask>>,
    ready_batches: RefCell<Vec<Rc<RefCell<VecDeque<TaskId>>>>>,
    ready: Arc<WakeQueue>,
    timers: RefCell<BTreeMap<(Instant, u64), Waker>>,
    next_timer: Cell<u64>,
    // The loop whose sources belong to this context, as GLib sources attach to their context;
    // weak because the loop holds its context.
    default_loop: RefCell<Option<std::rc::Weak<LoopInner>>>,
}

/// Marks a task as executing while it is polled or its future retires.
struct TaskExecution<'a> {
    inner: &'a Inner,
    id: TaskId,
}

impl<'a> TaskExecution<'a> {
    fn enter(inner: &'a Inner, id: TaskId) -> Self {
        inner.polling.borrow_mut().insert(id);
        Self { inner, id }
    }
}

impl Drop for TaskExecution<'_> {
    fn drop(&mut self) {
        self.inner.polling.borrow_mut().remove(&self.id);
        self.inner.poll_cancellations.borrow_mut().remove(&self.id);
    }
}

/// Restores a Cell to its previous value when a scope ends.
struct Restore<'a, T: Copy>(&'a Cell<T>, T);

impl<T: Copy> Drop for Restore<'_, T> {
    fn drop(&mut self) {
        self.0.set(self.1);
    }
}

/// Thread-confined scheduler: cross-thread wakes queue work; the owner polls each ready task once
/// per turn. New wakes wait, plain reentry rejects, nested iteration skips running tasks.
#[derive(Clone)]
pub struct MainContext {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakMainContext {
    inner: std::rc::Weak<Inner>,
}

impl WeakMainContext {
    pub fn upgrade(&self) -> Option<MainContext> {
        self.inner.upgrade().map(|inner| MainContext { inner })
    }
}

impl Default for MainContext {
    fn default() -> Self {
        Self::new()
    }
}

impl MainContext {
    pub fn shares_context(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.inner, &other.inner)
    }

    pub fn downgrade(&self) -> WeakMainContext {
        WeakMainContext {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn new() -> Self {
        Self {
            inner: Rc::new(Inner {
                owner: OwnerId::new(),
                next_id: Cell::new(0),
                running: Cell::new(false),
                polling: RefCell::default(),
                poll_cancellations: RefCell::default(),
                tasks: RefCell::default(),
                ready_batches: RefCell::default(),
                ready: Arc::default(),
                timers: RefCell::default(),
                next_timer: Cell::new(0),
                default_loop: RefCell::new(None),
            }),
        }
    }

    /// The loop gtk_main iterates on this context: its sources also run in every plain
    /// iteration of the context and in every other MainLoop on it, as GLib sources do.
    pub fn default_main_loop(&self) -> Option<MainLoop> {
        let main_loop = self.inner.default_loop.borrow().clone();
        main_loop
            .and_then(|main_loop| main_loop.upgrade())
            .map(MainLoop)
    }

    /// Makes the loop the context's default loop; a loop of another context is refused.
    pub fn set_default_main_loop(&self, main_loop: &MainLoop) -> Result<(), ContextError> {
        if !main_loop.0.context.shares_context(self) {
            return Err(ContextError::ForeignLoop);
        }
        let retired = self
            .inner
            .default_loop
            .replace(Some(Rc::downgrade(&main_loop.0)));
        drop(retired);
        Ok(())
    }

    /// A GLib timeout source on this context as a future: ready once the deadline passes.
    pub fn deadline(&self, due: Instant) -> ContextDeadline {
        ContextDeadline {
            context: self.downgrade(),
            due,
            key: None,
        }
    }

    fn next_timer(&self) -> Option<Instant> {
        self.inner
            .timers
            .borrow()
            .keys()
            .next()
            .map(|(due, _)| *due)
    }

    // Wakes the tasks whose deadlines passed, so this turn polls them.
    fn fire_due_timers(&self) {
        let now = Instant::now();
        let due = {
            let mut timers = self.inner.timers.borrow_mut();
            let later = timers.split_off(&(now, u64::MAX));
            std::mem::replace(&mut *timers, later)
        };
        for waker in due.into_values() {
            waker.wake();
        }
    }

    /// Schedule a non-Send future without polling it immediately.
    pub fn spawn_local(&self, future: impl Future<Output = ()> + 'static) -> TaskId {
        let sequence = self.inner.next_id.get() + 1;
        self.inner.next_id.set(sequence);
        let id = TaskId {
            owner: self.inner.owner,
            sequence,
        };
        self.inner.tasks.borrow_mut().insert(id, Box::pin(future));
        self.inner.ready.lock().tasks.push_back(id);
        id
    }

    /// Schedule a callback for a later turn, without running it inline.
    pub fn post(&self, callback: impl FnOnce() + 'static) -> TaskId {
        self.spawn_local(async move { callback() })
    }

    /// Queued futures retire outside the registry borrow; a polling task gets one deferred
    /// cancellation. Returns true only for a removal or newly recorded request.
    pub fn cancel(&self, id: TaskId) -> bool {
        if id.owner != self.inner.owner {
            return false;
        }
        let task = self.inner.tasks.borrow_mut().remove(&id);
        if let Some(task) = task {
            let _retirement = TaskExecution::enter(&self.inner, id);
            drop(task);
            return true;
        }
        let polling = self.inner.polling.borrow().contains(&id);
        polling && self.inner.poll_cancellations.borrow_mut().insert(id)
    }

    pub(crate) fn is_executing_task(&self, id: TaskId) -> bool {
        id.owner == self.inner.owner && self.inner.polling.borrow().contains(&id)
    }

    /// Number of stored unfinished tasks, excluding a currently polling task.
    pub fn pending_tasks(&self) -> usize {
        self.inner.tasks.borrow().len()
    }

    pub fn has_ready_tasks(&self) -> bool {
        if self.next_timer().is_some_and(|due| due <= Instant::now()) {
            return true;
        }
        let polling = self.inner.polling.borrow();
        self.inner
            .ready
            .lock()
            .tasks
            .iter()
            .any(|id| !polling.contains(id))
            || self
                .inner
                .ready_batches
                .borrow()
                .iter()
                .any(|batch| batch.borrow().iter().any(|id| !polling.contains(id)))
    }

    pub fn iteration(&self) -> Result<IterationReport, ContextError> {
        self.iterate(false)
    }

    pub fn nested_iteration(&self) -> Result<IterationReport, ContextError> {
        self.iterate(true)
    }

    fn iterate(&self, allow_nested: bool) -> Result<IterationReport, ContextError> {
        let previous = self.inner.running.replace(true);
        let _running = Restore(&self.inner.running, previous);
        if previous && !allow_nested {
            return Err(ContextError::ReentrantIteration);
        }
        self.fire_due_timers();
        // A nested turn can consume the unpolled suffix of an outer turn. Those
        // tasks must remain visible while the outer task awaits nested work.
        let mut ready = VecDeque::new();
        for batch in self.inner.ready_batches.borrow().iter() {
            ready.extend(batch.borrow_mut().drain(..));
        }
        ready.extend(self.inner.ready.lock().tasks.drain(..));
        let ready = Rc::new(RefCell::new(ready));
        self.inner.ready_batches.borrow_mut().push(ready.clone());
        struct ReadyBatch<'a>(&'a Inner, Rc<RefCell<VecDeque<TaskId>>>);
        impl Drop for ReadyBatch<'_> {
            fn drop(&mut self) {
                let mut batches = self.0.ready_batches.borrow_mut();
                batches.retain(|batch| !Rc::ptr_eq(batch, &self.1));
                // A task that unwinds out of this turn must not strand the unpolled rest.
                let unpolled = std::mem::take(&mut *self.1.borrow_mut());
                if !unpolled.is_empty() {
                    let mut ready = self.0.ready.lock();
                    for id in unpolled.into_iter().rev() {
                        ready.tasks.push_front(id);
                    }
                }
            }
        }
        let _batch = ReadyBatch(&self.inner, ready.clone());
        let mut seen = BTreeSet::new();
        let mut report = IterationReport::default();
        loop {
            let Some(id) = ready.borrow_mut().pop_front() else {
                break;
            };
            if !seen.insert(id) {
                continue;
            }
            let task = self.inner.tasks.borrow_mut().remove(&id);
            let Some(mut task) = task else {
                if self.inner.polling.borrow().contains(&id) {
                    self.inner.ready.lock().tasks.push_back(id);
                }
                continue;
            };
            // Keep the task marked as executing until its future has retired.
            let _polling = TaskExecution::enter(&self.inner, id);
            let waker = Waker::from(Arc::new(TaskWake {
                id,
                ready: self.inner.ready.clone(),
            }));
            report.polled += 1;
            match task.as_mut().poll(&mut Context::from_waker(&waker)) {
                Poll::Ready(()) => report.completed += 1,
                Poll::Pending => {
                    if !self.inner.poll_cancellations.borrow_mut().remove(&id) {
                        self.inner.tasks.borrow_mut().insert(id, task);
                        continue;
                    }
                }
            }
            drop(task);
        }
        // g_main_context_iteration also dispatches the context's due sources; nested turns
        // (future waits and MainLoop turns) leave them to their loop.
        if !allow_nested {
            if let Some(main_loop) = self.default_main_loop() {
                main_loop.dispatch_due_sources();
            }
        }
        Ok(report)
    }
}

/// Pending on its context until the deadline passes, then ready; a dropped context completes
/// it. Polling registers the latest waker, and dropping the future unregisters it.
pub struct ContextDeadline {
    context: WeakMainContext,
    due: Instant,
    key: Option<u64>,
}

impl ContextDeadline {
    fn unregister(&mut self) {
        let (Some(key), Some(context)) = (self.key.take(), self.context.upgrade()) else {
            return;
        };
        let retired = context.inner.timers.borrow_mut().remove(&(self.due, key));
        drop(retired);
    }
}

impl Future for ContextDeadline {
    type Output = ();

    fn poll(self: Pin<&mut Self>, task: &mut Context<'_>) -> Poll<()> {
        let deadline = self.get_mut();
        let Some(context) = deadline.context.upgrade() else {
            return Poll::Ready(());
        };
        if Instant::now() >= deadline.due {
            deadline.unregister();
            return Poll::Ready(());
        }
        let key = *deadline.key.get_or_insert_with(|| {
            let key = context.inner.next_timer.get().wrapping_add(1);
            context.inner.next_timer.set(key);
            key
        });
        let retired = context
            .inner
            .timers
            .borrow_mut()
            .insert((deadline.due, key), task.waker().clone());
        drop(retired);
        Poll::Pending
    }
}

impl Drop for ContextDeadline {
    fn drop(&mut self) {
        self.unregister();
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContextFutureError {
    Context(ContextError),
    TimedOut,
}

impl std::fmt::Display for ContextFutureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "context future: {self:?}")
    }
}

impl std::error::Error for ContextFutureError {}

struct ScopedFutureWake {
    ready: Arc<WakeQueue>,
    notified: AtomicBool,
}

impl Wake for ScopedFutureWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let guard = self.ready.lock();
        self.notified.store(true, Ordering::Release);
        drop(guard);
        self.ready.changed.notify_all();
    }
}

impl MainContext {
    /// Drives a borrowed future, preserving outer tasks in nested waits. The deadline is
    /// cooperative (checked between polls).
    pub fn wait_future<F: Future>(
        &self,
        future: F,
        timeout: Duration,
    ) -> Result<F::Output, ContextFutureError> {
        let mut future = std::pin::pin!(future);
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(ContextFutureError::TimedOut)?;
        let wake = Arc::new(ScopedFutureWake {
            ready: self.inner.ready.clone(),
            notified: AtomicBool::new(false),
        });
        let waker = Waker::from(wake.clone());
        let mut context = Context::from_waker(&waker);
        loop {
            if Instant::now() >= deadline {
                return Err(ContextFutureError::TimedOut);
            }
            wake.notified.store(false, Ordering::Release);
            let notifications = self.inner.ready.notifications();
            if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
                return Ok(output);
            }
            self.nested_iteration()
                .map_err(ContextFutureError::Context)?;
            self.wait_ready_until(Some(deadline), notifications, || {
                wake.notified.load(Ordering::Acquire)
            });
        }
    }

    fn wait_ready(&self, deadline: Option<Instant>, notifications: u64) {
        if !self.has_ready_tasks() {
            self.wait_ready_until(deadline, notifications, || false);
        }
    }

    // Blocks until an unsuspended task is ready, an external notification arrives, woken() holds
    // or the deadline or the earliest context timer passes.
    fn wait_ready_until(
        &self,
        deadline: Option<Instant>,
        notifications: u64,
        woken: impl Fn() -> bool,
    ) {
        let deadline = match (deadline, self.next_timer()) {
            (Some(deadline), Some(timer)) => Some(deadline.min(timer)),
            (deadline, timer) => deadline.or(timer),
        };
        let mut ready = self.inner.ready.lock();
        let polling = self.inner.polling.borrow();
        while ready.tasks.iter().all(|id| polling.contains(id))
            && ready.notifications == notifications
            && !woken()
        {
            let Some(deadline) = deadline else {
                ready = self
                    .inner
                    .ready
                    .changed
                    .wait(ready)
                    .expect("wake queue lock poisoned");
                continue;
            };
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (guard, timeout) = self
                .inner
                .ready
                .changed
                .wait_timeout(ready, deadline - now)
                .expect("wake queue lock poisoned");
            ready = guard;
            if timeout.timed_out() {
                break;
            }
        }
    }
}

/// Synchronization authority shared by one MainLoop and its handles; inert before initialization,
/// then a nonrecursive mutex unless custom callbacks exist. Custom lock/unlock must pair.
#[derive(Clone)]
pub struct GdkThreadLocks(Arc<GdkThreadLockInner>);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkThreadError {
    AlreadyConfigured,
    ReentrantEnter,
    ForeignLeave,
}

struct GdkThreadLockInner {
    mode: Mutex<GdkThreadMode>,
    owner: Mutex<Option<std::thread::ThreadId>>,
    released: Condvar,
}

type GdkThreadCallback = Box<dyn Fn() + Send + Sync>;

#[derive(Clone)]
enum GdkThreadMode {
    Disabled,
    Default,
    Custom(Arc<(GdkThreadCallback, GdkThreadCallback)>),
}

impl Default for GdkThreadLocks {
    fn default() -> Self {
        Self::new()
    }
}

impl GdkThreadLocks {
    pub fn new() -> Self {
        Self(Arc::new(GdkThreadLockInner {
            mode: Mutex::new(GdkThreadMode::Disabled),
            owner: Mutex::new(None),
            released: Condvar::new(),
        }))
    }

    fn mode_lock(&self) -> MutexGuard<'_, GdkThreadMode> {
        self.0.mode.lock().expect("thread configuration poisoned")
    }

    pub fn threads_init(&self) {
        let mut mode = self.mode_lock();
        if matches!(*mode, GdkThreadMode::Disabled) {
            *mode = GdkThreadMode::Default;
        }
    }

    pub fn threads_set_lock_functions(
        &self,
        enter: impl Fn() + Send + Sync + 'static,
        leave: impl Fn() + Send + Sync + 'static,
    ) -> Result<(), GdkThreadError> {
        let mut mode = self.mode_lock();
        if !matches!(*mode, GdkThreadMode::Disabled) {
            return Err(GdkThreadError::AlreadyConfigured);
        }
        *mode = GdkThreadMode::Custom(Arc::new((Box::new(enter), Box::new(leave))));
        Ok(())
    }

    fn mode(&self) -> GdkThreadMode {
        self.mode_lock().clone()
    }

    pub fn threads_enter(&self) -> Result<(), GdkThreadError> {
        self.enter_mode(&self.mode())
    }

    pub fn threads_leave(&self) -> Result<(), GdkThreadError> {
        self.leave_mode(&self.mode())
    }

    fn enter_mode(&self, mode: &GdkThreadMode) -> Result<(), GdkThreadError> {
        match mode {
            GdkThreadMode::Disabled => {}
            GdkThreadMode::Custom(callbacks) => (callbacks.0)(),
            GdkThreadMode::Default => {
                let current = std::thread::current().id();
                let mut owner = self.0.owner.lock().expect("thread lock poisoned");
                if *owner == Some(current) {
                    return Err(GdkThreadError::ReentrantEnter);
                }
                while owner.is_some() {
                    owner = self.0.released.wait(owner).expect("thread lock poisoned");
                }
                *owner = Some(current);
            }
        }
        Ok(())
    }

    fn leave_mode(&self, mode: &GdkThreadMode) -> Result<(), GdkThreadError> {
        match mode {
            GdkThreadMode::Disabled => {}
            GdkThreadMode::Custom(callbacks) => (callbacks.1)(),
            GdkThreadMode::Default => {
                let current = std::thread::current().id();
                let mut owner = self.0.owner.lock().expect("thread lock poisoned");
                if owner.is_some_and(|owner| owner != current) {
                    return Err(GdkThreadError::ForeignLeave);
                }
                // Upstream explicitly permits leaving an unlocked default lock.
                *owner = None;
                drop(owner);
                self.0.released.notify_one();
            }
        }
        Ok(())
    }
}

pub const DEFAULT_IDLE_PRIORITY: i32 = 200;
pub const DEFAULT_TIMEOUT_PRIORITY: i32 = 0;
pub(crate) const HIGH_TIMEOUT_PRIORITY: i32 = -100;
pub(crate) const HIGH_IDLE_PRIORITY: i32 = 100;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct MainSourceId {
    owner: OwnerId,
    sequence: u64,
}

struct LoopSource {
    thread_locks: Option<GdkThreadLocks>,
    priority: i32,
    interval: Option<Duration>,
    due: Instant,
    callback: Option<Box<dyn FnMut() -> bool>>,
}

struct SendLoopSource {
    priority: i32,
    interval: Option<Duration>,
    due: Instant,
    callback: Box<dyn FnMut() -> bool + Send>,
}

struct SharedLoopSource {
    incoming: Option<SendLoopSource>,
    executing: bool,
    cancelled: bool,
}

struct SharedLoopState {
    next_source: u64,
    closed: bool,
    sources: BTreeMap<MainSourceId, SharedLoopSource>,
}

struct SharedLoop {
    thread_locks: GdkThreadLocks,
    owner: OwnerId,
    state: Mutex<SharedLoopState>,
    ready: Arc<WakeQueue>,
}

impl SharedLoop {
    fn lock(&self) -> MutexGuard<'_, SharedLoopState> {
        self.state.lock().expect("main source lock poisoned")
    }
}

fn due_after(interval: Option<Duration>) -> Result<Instant, ContextError> {
    Instant::now()
        .checked_add(interval.unwrap_or_default())
        .ok_or(ContextError::InvalidTimeout)
}

/// Cross-thread admission and cancellation retain Send callbacks until the MainLoop adopts them.
/// Cancel may race an admitted run but stops repeats.
#[derive(Clone)]
pub struct MainLoopHandle(Arc<SharedLoop>);

impl MainLoopHandle {
    pub fn thread_locks(&self) -> GdkThreadLocks {
        self.0.thread_locks.clone()
    }

    fn reserve(&self, incoming: Option<SendLoopSource>) -> Result<MainSourceId, ContextError> {
        let id = {
            let mut shared = self.0.lock();
            if shared.closed {
                return Err(ContextError::Closed);
            }
            shared.next_source += 1;
            let id = MainSourceId {
                owner: self.0.owner,
                sequence: shared.next_source,
            };
            let source = SharedLoopSource {
                incoming,
                executing: false,
                cancelled: false,
            };
            shared.sources.insert(id, source);
            id
        };
        self.0.ready.notify_external();
        Ok(id)
    }

    fn source(
        &self,
        priority: i32,
        interval: Option<Duration>,
        callback: impl FnMut() -> bool + Send + 'static,
    ) -> Result<MainSourceId, ContextError> {
        self.reserve(Some(SendLoopSource {
            priority,
            interval,
            due: due_after(interval)?,
            callback: Box::new(callback),
        }))
    }

    pub fn idle_add(
        &self,
        callback: impl FnMut() -> bool + Send + 'static,
    ) -> Result<MainSourceId, ContextError> {
        self.source(DEFAULT_IDLE_PRIORITY, None, callback)
    }

    pub fn idle_add_full(
        &self,
        priority: i32,
        callback: impl FnMut() -> bool + Send + 'static,
    ) -> Result<MainSourceId, ContextError> {
        self.source(priority, None, callback)
    }

    pub fn timeout_add(
        &self,
        milliseconds: u64,
        callback: impl FnMut() -> bool + Send + 'static,
    ) -> Result<MainSourceId, ContextError> {
        self.timeout_add_full(DEFAULT_TIMEOUT_PRIORITY, milliseconds, callback)
    }

    pub fn timeout_add_full(
        &self,
        priority: i32,
        milliseconds: u64,
        callback: impl FnMut() -> bool + Send + 'static,
    ) -> Result<MainSourceId, ContextError> {
        self.source(
            priority,
            Some(Duration::from_millis(milliseconds)),
            callback,
        )
    }

    pub fn timeout_add_seconds(
        &self,
        seconds: u64,
        callback: impl FnMut() -> bool + Send + 'static,
    ) -> Result<MainSourceId, ContextError> {
        self.timeout_add_seconds_full(DEFAULT_TIMEOUT_PRIORITY, seconds, callback)
    }

    pub fn timeout_add_seconds_full(
        &self,
        priority: i32,
        seconds: u64,
        callback: impl FnMut() -> bool + Send + 'static,
    ) -> Result<MainSourceId, ContextError> {
        self.source(priority, Some(Duration::from_secs(seconds)), callback)
    }

    pub fn source_remove(&self, id: MainSourceId) -> bool {
        if id.owner != self.0.owner {
            return false;
        }
        let (removed, retired) = {
            let mut shared = self.0.lock();
            match shared.sources.get_mut(&id) {
                None => (false, None),
                Some(source) if source.cancelled => (false, None),
                Some(source) if source.executing => {
                    source.cancelled = true;
                    (true, None)
                }
                Some(_) => (true, shared.sources.remove(&id)),
            }
        };
        drop(retired);
        if removed {
            self.0.ready.notify_external();
        }
        removed
    }

    pub fn is_closed(&self) -> bool {
        self.0.lock().closed
    }

    pub fn close(&self) -> bool {
        let retired = {
            let mut shared = self.0.lock();
            if shared.closed {
                return false;
            }
            shared.closed = true;
            std::mem::take(&mut shared.sources)
        };
        self.0.ready.notify_external();
        drop(retired);
        true
    }
}

struct LoopInner {
    context: MainContext,
    shared: Arc<SharedLoop>,
    sources: RefCell<BTreeMap<MainSourceId, LoopSource>>,
    loops: RefCell<Vec<Rc<Cell<bool>>>>,
}

impl Drop for LoopInner {
    fn drop(&mut self) {
        MainLoopHandle(self.shared.clone()).close();
    }
}

#[derive(Clone)]
pub struct MainLoop(Rc<LoopInner>);

#[derive(Clone)]
pub struct WeakMainLoop(std::rc::Weak<LoopInner>);

impl WeakMainLoop {
    pub fn upgrade(&self) -> Option<MainLoop> {
        self.0.upgrade().map(MainLoop)
    }
}

/// Dialog-style loops share the owner's sources without being main_quit targets; only the
/// caller's active flag ends the wait.
pub(crate) struct NestedMainLoop {
    owner: MainLoop,
}

/// Why a nested loop or nested future wait ended without a result.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum NestedFutureError {
    Context(ContextError),
    Thread(GdkThreadError),
    Interrupted,
}

impl std::fmt::Display for NestedFutureError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "nested main loop: {self:?}")
    }
}

impl std::error::Error for NestedFutureError {}

// The private loop drives an owned context task so wakes between a poll and its blocking wait stay
// visible; the active flag admits external interruption without targeting main_quit.
struct NestedFutureCompletion<T> {
    active: Rc<Cell<bool>>,
    output: RefCell<Option<T>>,
}

struct NestedFutureTask<F: Future> {
    future: Option<Pin<Box<F>>>,
    completion: Rc<NestedFutureCompletion<F::Output>>,
}

impl<F: Future> Future for NestedFutureTask<F> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<()> {
        let task = self.get_mut();
        let Some(future) = task
            .future
            .as_mut()
            .filter(|_| task.completion.active.get())
        else {
            return Poll::Ready(());
        };
        let Poll::Ready(output) = future.as_mut().poll(context) else {
            return Poll::Pending;
        };
        task.completion.output.replace(Some(output));
        task.future = None;
        task.completion.active.set(false);
        Poll::Ready(())
    }
}

impl<F: Future> Drop for NestedFutureTask<F> {
    fn drop(&mut self) {
        self.completion.active.set(false);
    }
}

pub(crate) struct NestedFuture<'a, T> {
    nested: &'a NestedMainLoop,
    context: MainContext,
    task: Option<TaskId>,
    completion: Rc<NestedFutureCompletion<T>>,
}

impl<T> NestedFuture<'_, T> {
    pub(crate) fn active(&self) -> Rc<Cell<bool>> {
        self.completion.active.clone()
    }

    pub(crate) fn wait(&mut self) -> Result<T, NestedFutureError> {
        let result = self.nested.run_while(&self.completion.active);
        if let Some(task) = self.task.take() {
            self.context.cancel(task);
        }
        result?;
        let output = self.completion.output.borrow_mut().take();
        output.ok_or(NestedFutureError::Interrupted)
    }
}

impl<T> Drop for NestedFuture<'_, T> {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            self.context.cancel(task);
        }
    }
}

impl NestedMainLoop {
    pub(crate) fn spawn_future<F: Future + 'static>(&self, future: F) -> NestedFuture<'_, F::Output>
    where
        F::Output: 'static,
    {
        let completion = Rc::new(NestedFutureCompletion {
            active: Rc::new(Cell::new(true)),
            output: RefCell::new(None),
        });
        let context = self.owner.context();
        let task = context.spawn_local(NestedFutureTask {
            future: Some(Box::pin(future)),
            completion: completion.clone(),
        });
        NestedFuture {
            nested: self,
            context,
            task: Some(task),
            completion,
        }
    }

    /// Releases the GDK lock, iterates the owner loop while active, then reacquires the lock.
    pub(crate) fn run_while(&self, active: &Cell<bool>) -> Result<(), NestedFutureError> {
        let locks = self.owner.thread_locks();
        let mode = locks.mode();
        locks.leave_mode(&mode).map_err(NestedFutureError::Thread)?;
        let mut iteration = Ok(());
        while iteration.is_ok() && active.get() {
            iteration = self.owner.main_iteration_do(true).map(drop);
        }
        let reacquire = locks.enter_mode(&mode).map_err(NestedFutureError::Thread);
        iteration.map_err(NestedFutureError::Context)?;
        reacquire
    }
}

impl MainLoop {
    pub fn new(context: MainContext) -> Self {
        Self::with_thread_locks(context, GdkThreadLocks::new())
    }

    pub fn with_thread_locks(context: MainContext, thread_locks: GdkThreadLocks) -> Self {
        let shared = Arc::new(SharedLoop {
            thread_locks,
            owner: OwnerId::new(),
            state: Mutex::new(SharedLoopState {
                next_source: 0,
                closed: false,
                sources: BTreeMap::new(),
            }),
            ready: context.inner.ready.clone(),
        });
        Self(Rc::new(LoopInner {
            context,
            shared,
            sources: RefCell::default(),
            loops: RefCell::default(),
        }))
    }

    pub fn downgrade(&self) -> WeakMainLoop {
        WeakMainLoop(Rc::downgrade(&self.0))
    }

    pub fn thread_locks(&self) -> GdkThreadLocks {
        self.0.shared.thread_locks.clone()
    }

    pub fn handle(&self) -> MainLoopHandle {
        MainLoopHandle(self.0.shared.clone())
    }

    pub fn close(&self) {
        self.handle().close();
        for active in self.0.loops.borrow().iter() {
            active.set(false);
        }
        let retired = self.0.sources.take();
        drop(retired);
    }

    // Adopts cross-thread sources and drops local sources whose shared entry was cancelled.
    fn drain_shared(&self) -> Result<(), ContextError> {
        let (active, incoming, closed) = {
            let mut shared = self.0.shared.lock();
            let active: BTreeSet<_> = shared
                .sources
                .iter()
                .filter(|(_, source)| !source.cancelled)
                .map(|(id, _)| *id)
                .collect();
            let incoming: Vec<_> = shared
                .sources
                .iter_mut()
                .filter_map(|(id, source)| source.incoming.take().map(|incoming| (*id, incoming)))
                .collect();
            (active, incoming, shared.closed)
        };
        let mut retired = Vec::new();
        {
            let mut sources = self.0.sources.borrow_mut();
            let stale: Vec<_> = sources
                .keys()
                .filter(|id| !active.contains(id))
                .copied()
                .collect();
            retired.extend(stale.into_iter().filter_map(|id| sources.remove(&id)));
            for (id, source) in incoming {
                let callback: Box<dyn FnMut() -> bool> = source.callback;
                let source = LoopSource {
                    thread_locks: Some(self.0.shared.thread_locks.clone()),
                    priority: source.priority,
                    interval: source.interval,
                    due: source.due,
                    callback: Some(callback),
                };
                retired.extend(sources.insert(id, source));
            }
        }
        drop(retired);
        if closed {
            Err(ContextError::Closed)
        } else {
            Ok(())
        }
    }

    pub fn context(&self) -> MainContext {
        self.0.context.clone()
    }

    fn source(
        &self,
        priority: i32,
        interval: Option<Duration>,
        callback: impl FnMut() -> bool + 'static,
    ) -> Result<MainSourceId, ContextError> {
        self.drain_shared()?;
        let due = due_after(interval)?;
        let id = self.handle().reserve(None)?;
        let source = LoopSource {
            thread_locks: None,
            priority,
            interval,
            due,
            callback: Some(Box::new(callback)),
        };
        self.0.sources.borrow_mut().insert(id, source);
        Ok(id)
    }

    pub fn idle_add(
        &self,
        callback: impl FnMut() -> bool + 'static,
    ) -> Result<MainSourceId, ContextError> {
        self.source(DEFAULT_IDLE_PRIORITY, None, callback)
    }

    pub fn idle_add_full(
        &self,
        priority: i32,
        callback: impl FnMut() -> bool + 'static,
    ) -> Result<MainSourceId, ContextError> {
        self.source(priority, None, callback)
    }

    pub fn timeout_add(
        &self,
        milliseconds: u64,
        callback: impl FnMut() -> bool + 'static,
    ) -> Result<MainSourceId, ContextError> {
        self.timeout_add_full(DEFAULT_TIMEOUT_PRIORITY, milliseconds, callback)
    }

    pub fn timeout_add_full(
        &self,
        priority: i32,
        milliseconds: u64,
        callback: impl FnMut() -> bool + 'static,
    ) -> Result<MainSourceId, ContextError> {
        self.source(
            priority,
            Some(Duration::from_millis(milliseconds)),
            callback,
        )
    }

    pub fn timeout_add_seconds(
        &self,
        seconds: u64,
        callback: impl FnMut() -> bool + 'static,
    ) -> Result<MainSourceId, ContextError> {
        self.timeout_add_seconds_full(DEFAULT_TIMEOUT_PRIORITY, seconds, callback)
    }

    pub fn timeout_add_seconds_full(
        &self,
        priority: i32,
        seconds: u64,
        callback: impl FnMut() -> bool + 'static,
    ) -> Result<MainSourceId, ContextError> {
        self.source(priority, Some(Duration::from_secs(seconds)), callback)
    }

    pub fn source_remove(&self, id: MainSourceId) -> bool {
        let removed = self.handle().source_remove(id);
        let retired = self.0.sources.borrow_mut().remove(&id);
        drop(retired);
        removed
    }

    pub fn events_pending(&self) -> bool {
        if self.0.shared.lock().closed {
            return false;
        }
        let now = Instant::now();
        self.0.context.has_ready_tasks()
            || self.sources_pending(now)
            || self
                .default_peer()
                .is_some_and(|peer| peer.sources_pending(now))
    }

    // An active source of this loop is due, adopted or still incoming from another thread.
    fn sources_pending(&self, now: Instant) -> bool {
        let (active, incoming) = {
            let shared = self.0.shared.lock();
            if shared.closed {
                return false;
            }
            let active: BTreeSet<_> = shared
                .sources
                .iter()
                .filter(|(_, source)| !source.cancelled)
                .map(|(id, _)| *id)
                .collect();
            let incoming = shared.sources.values().any(|source| {
                source
                    .incoming
                    .as_ref()
                    .is_some_and(|source| source.due <= now)
            });
            (active, incoming)
        };
        incoming
            || self.0.sources.borrow().iter().any(|(id, source)| {
                active.contains(id) && source.callback.is_some() && source.due <= now
            })
    }

    // The context's default loop when it is another loop; its sources are the context's.
    fn default_peer(&self) -> Option<MainLoop> {
        self.0
            .context
            .default_main_loop()
            .filter(|main_loop| !Rc::ptr_eq(&main_loop.0, &self.0))
    }

    fn next_due(&self) -> Option<Instant> {
        let sources = self.0.sources.borrow();
        sources
            .values()
            .filter(|source| source.callback.is_some())
            .map(|source| source.due)
            .min()
    }

    // The due sources, best (lowest) priority first.
    fn due_sources(&self, now: Instant) -> Vec<(i32, MainSourceId)> {
        let mut due: Vec<_> = self
            .0
            .sources
            .borrow()
            .iter()
            .filter(|(_, source)| source.callback.is_some() && source.due <= now)
            .map(|(id, source)| (source.priority, *id))
            .collect();
        due.sort_unstable();
        due
    }

    /// Dispatches the due sources of the best priority without polling context tasks; a closed
    /// loop dispatches nothing. Plain context iterations run the default loop through this.
    fn dispatch_due_sources(&self) {
        if self.drain_shared().is_err() {
            return;
        }
        let mut due = self.due_sources(Instant::now());
        if let Some(&(priority, _)) = due.first() {
            due.retain(|item| item.0 == priority);
        }
        for (_, id) in due {
            self.dispatch_source(id);
        }
    }

    pub fn main_level(&self) -> usize {
        self.0.loops.borrow().len()
    }

    pub fn main_quit(&self) {
        if let Some(active) = self.0.loops.borrow().last() {
            active.set(false);
        }
    }

    pub fn main_iteration(&self) -> Result<bool, ContextError> {
        self.main_iteration_do(true)
    }

    /// Dispatches due sources of the best priority (tasks at default priority), then the context
    /// default loop's due sources; true when the innermost main loop was asked to quit.
    pub fn main_iteration_do(&self, blocking: bool) -> Result<bool, ContextError> {
        let notifications = self.0.context.inner.ready.notifications();
        self.drain_shared()?;
        let peer = self.default_peer();
        let peer = peer.filter(|peer| peer.drain_shared().is_ok());
        if blocking && !self.events_pending() {
            let next = [self.next_due(), peer.as_ref().and_then(MainLoop::next_due)]
                .into_iter()
                .flatten()
                .min();
            self.0.context.wait_ready(next, notifications);
            self.drain_shared()?;
        }
        let mut due = self.due_sources(Instant::now());
        let tasks_ready = self.0.context.has_ready_tasks();
        let task_priority = if tasks_ready {
            DEFAULT_TIMEOUT_PRIORITY
        } else {
            i32::MAX
        };
        let priority = due
            .first()
            .map_or(DEFAULT_TIMEOUT_PRIORITY, |item| item.0)
            .min(task_priority);
        due.retain(|item| item.0 == priority);
        if tasks_ready && priority == DEFAULT_TIMEOUT_PRIORITY {
            self.0.context.nested_iteration()?;
        }
        for (_, id) in due {
            self.dispatch_source(id);
        }
        if let Some(peer) = peer {
            peer.dispatch_due_sources();
        }
        Ok(self
            .0
            .loops
            .borrow()
            .last()
            .is_none_or(|active| !active.get()))
    }

    // Runs one due source; a transferred source runs under the GDK lock and is rechecked after
    // the lock is acquired, as GDK does. A lock failure retires the source.
    fn dispatch_source(&self, id: MainSourceId) {
        {
            let mut shared = self.0.shared.lock();
            match shared.sources.get_mut(&id) {
                Some(source) if !source.cancelled && !source.executing => source.executing = true,
                _ => return,
            }
        }
        let (callback, thread_locks) = {
            let mut sources = self.0.sources.borrow_mut();
            let source = sources.get_mut(&id);
            let thread_locks = source
                .as_ref()
                .and_then(|source| source.thread_locks.clone());
            (
                source.and_then(|source| source.callback.take()),
                thread_locks,
            )
        };
        let Some(mut callback) = callback else {
            let retired = self.0.shared.lock().sources.remove(&id);
            drop(retired);
            return;
        };
        let mode = thread_locks.as_ref().map(GdkThreadLocks::mode);
        let entered = match (&thread_locks, &mode) {
            (Some(locks), Some(mode)) => locks.enter_mode(mode).is_ok(),
            _ => true,
        };
        let current = || {
            let shared = self.0.shared.lock();
            shared
                .sources
                .get(&id)
                .is_some_and(|source| !source.cancelled)
        };
        let mut keep = entered && current() && callback();
        if let (true, Some(locks), Some(mode)) = (entered, &thread_locks, &mode) {
            keep &= locks.leave_mode(mode).is_ok();
        }
        let retired = {
            let mut shared = self.0.shared.lock();
            let mut sources = self.0.sources.borrow_mut();
            let live = keep
                && shared
                    .sources
                    .get(&id)
                    .is_some_and(|source| !source.cancelled);
            let next = sources
                .get(&id)
                .filter(|_| live)
                .and_then(|source| Instant::now().checked_add(source.interval.unwrap_or_default()));
            if let (Some(due), Some(source)) = (next, sources.get_mut(&id)) {
                if let Some(shared_source) = shared.sources.get_mut(&id) {
                    shared_source.executing = false;
                }
                source.due = due;
                source.callback = Some(callback);
                None
            } else {
                Some((sources.remove(&id), shared.sources.remove(&id), callback))
            }
        };
        drop(retired);
    }

    pub fn main(&self) -> Result<(), ContextError> {
        let active = Rc::new(Cell::new(true));
        self.0.loops.borrow_mut().push(active.clone());
        struct Scope<'a>(&'a RefCell<Vec<Rc<Cell<bool>>>>);
        impl Drop for Scope<'_> {
            fn drop(&mut self) {
                self.0.borrow_mut().pop();
            }
        }
        let _scope = Scope(&self.0.loops);
        while active.get() {
            self.main_iteration_do(true)?;
        }
        Ok(())
    }

    pub(crate) fn enter_nested(&self) -> Result<NestedMainLoop, ContextError> {
        if self.0.shared.lock().closed {
            return Err(ContextError::Closed);
        }
        Ok(NestedMainLoop {
            owner: self.clone(),
        })
    }
}

pub fn always_true() -> bool {
    true
}

pub fn always_false() -> bool {
    false
}

#[derive(Clone)]
pub struct RuntimeEvent {
    pub target: crate::widget::WidgetState,
    pub event: crate::gdk_event::GdkEvent,
}

struct EventRuntimeInner {
    context: MainContext,
    coordinates: crate::event_controller::EventCoordinates,
    current: RefCell<Vec<RuntimeEvent>>,
    snoopers: crate::signal::Signal<RuntimeEvent, bool>,
    clipboards: RefCell<Option<crate::clipboard::ClipboardRuntime>>,
    timing: RefCell<Option<RuntimeTimingService>>,
    native_bindings: RefCell<Vec<RuntimeNativeBinding>>,
    tooltips: RefCell<Option<crate::widget::WidgetTooltipService>>,
    // GTK's per-display current tooltip once gtk_init installed it; None before.
    display_tooltips: RefCell<Option<Vec<crate::widget::WidgetTooltipService>>>,
}

impl Drop for EventRuntimeInner {
    fn drop(&mut self) {
        if let Some(service) = self.timing.get_mut().take() {
            service.close();
        }
    }
}

/// A forwarding connection from a registered native window; dropping it disconnects. The first
/// registration of a toplevel's frame clock also drives that clock on the runtime context.
struct RuntimeNativeBinding {
    window: crate::gdk_device::GdkDeviceWindow,
    admission: OwnerId,
    native: crate::gdk_window::WeakGdkWindow,
    handler: crate::signal::HandlerId,
    frame_clock: Option<crate::frame_pacing::GdkFrameClockIdle>,
}

impl Drop for RuntimeNativeBinding {
    fn drop(&mut self) {
        if let Some(native) = self.native.upgrade() {
            native.disconnect_event(self.handler);
        }
    }
}

#[derive(Clone)]
pub struct EventRuntime(Rc<EventRuntimeInner>);

#[derive(Clone)]
pub struct WeakEventRuntime(std::rc::Weak<EventRuntimeInner>);

impl WeakEventRuntime {
    pub fn upgrade(&self) -> Option<EventRuntime> {
        self.0.upgrade().map(EventRuntime)
    }
}

struct CurrentEventScope<'a>(&'a RefCell<Vec<RuntimeEvent>>);

impl Drop for CurrentEventScope<'_> {
    fn drop(&mut self) {
        let retired = self.0.borrow_mut().pop();
        drop(retired);
    }
}

#[derive(Debug)]
pub enum EventRuntimeError {
    Event(crate::gdk_event::GdkEventError),
    NativeWindow(crate::gdk_window::GdkWindowError),
    Widget(crate::widget::WidgetError),
    Context(ContextError),
    MissingTarget,
    DuplicateWindow,
    Coordinates(crate::event_controller::ControllerError),
    TimingContextMismatch,
    Window(crate::window::WindowError),
    Clipboard(crate::clipboard::ClipboardError),
    ClipboardContextMismatch,
    NativeDesktop(Box<crate::gdk_desktop::GdkNativeDesktopError>),
    NativeTimeout,
}

impl std::fmt::Display for EventRuntimeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "event runtime: {self:?}")
    }
}

impl std::error::Error for EventRuntimeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Clipboard(error) => Some(error),
            Self::NativeDesktop(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

impl EventRuntime {
    pub fn new(context: MainContext) -> Self {
        let coordinates = crate::event_controller::EventCoordinates::with_context(&context);
        Self(Rc::new(EventRuntimeInner {
            context,
            coordinates,
            current: RefCell::default(),
            snoopers: crate::signal::Signal::new(),
            clipboards: RefCell::default(),
            timing: RefCell::default(),
            native_bindings: RefCell::default(),
            tooltips: RefCell::default(),
            display_tooltips: RefCell::default(),
        }))
    }

    /// The display tooltip service that receives dispatched events after propagation.
    pub fn set_tooltip_service(&self, service: Option<&crate::widget::WidgetTooltipService>) {
        let retired = self.0.tooltips.replace(service.cloned());
        drop(retired);
    }

    pub fn tooltip_service(&self) -> Option<crate::widget::WidgetTooltipService> {
        self.0.tooltips.borrow().clone()
    }

    /// gtk_init's tooltips: a display's first motion or crossing creates its current tooltip
    /// (_gtk_tooltip_handle_event); a set_tooltip_service service still takes precedence.
    pub fn install_display_tooltips(&self) {
        let mut tooltips = self.0.display_tooltips.borrow_mut();
        if tooltips.is_none() {
            *tooltips = Some(Vec::new());
        }
    }

    /// The display's current tooltip created by the installed tooltip support, if any yet.
    pub fn display_tooltip_service(
        &self,
        display: &crate::gdk_desktop::GdkDisplay,
    ) -> Option<crate::widget::WidgetTooltipService> {
        let mut tooltips = self.0.display_tooltips.borrow_mut();
        let services = tooltips.as_mut()?;
        services.retain(|service| !service.display().is_closed());
        services
            .iter()
            .find(|service| service.display() == display)
            .cloned()
    }

    // The explicit service, else the display's current tooltip; a motion or crossing creates
    // it when the support is installed (a closed display or failed creation gives none).
    fn event_tooltip_service(
        &self,
        event: &crate::gdk_event::GdkEvent,
        event_widget: &crate::widget::WidgetState,
    ) -> Option<crate::widget::WidgetTooltipService> {
        use crate::gdk_event::GdkEventType as T;
        if let Some(service) = self.tooltip_service() {
            return Some(service);
        }
        let display = event_widget.get_display().ok()?;
        if let Some(service) = self.display_tooltip_service(&display) {
            return Some(service);
        }
        let creates = matches!(
            event.get_event_type(),
            T::MotionNotify | T::EnterNotify | T::LeaveNotify
        );
        if !creates {
            return None;
        }
        let environment = event_widget
            .containing_window()
            .ok()
            .flatten()
            .map(|w| w.environment());
        self.create_display_tooltip_service(&display, environment.as_ref())
    }

    /// The display's current tooltip, created with the focus-device position provider when the
    /// installed support has none yet; None without installed support or for a closed display.
    pub(crate) fn create_display_tooltip_service(
        &self,
        display: &crate::gdk_desktop::GdkDisplay,
        environment: Option<&crate::window_group::WindowEnvironment>,
    ) -> Option<crate::widget::WidgetTooltipService> {
        if let Some(service) = self.display_tooltip_service(display) {
            return Some(service);
        }
        self.0.display_tooltips.borrow().as_ref()?;
        let service = crate::widget::WidgetTooltipService::with_environment(
            display,
            self,
            crate::widget::WidgetTooltipService::focus_device_position,
            environment,
        )
        .ok()?;
        if let Some(services) = self.0.display_tooltips.borrow_mut().as_mut() {
            services.push(service.clone());
        }
        Some(service)
    }

    pub fn with_main_loop(main_loop: MainLoop) -> Self {
        let runtime = Self::new(main_loop.context());
        runtime
            .0
            .timing
            .replace(Some(RuntimeTimingService::new(main_loop)));
        runtime
    }

    pub fn context(&self) -> MainContext {
        self.0.context.clone()
    }

    pub fn downgrade(&self) -> WeakEventRuntime {
        WeakEventRuntime(Rc::downgrade(&self.0))
    }

    pub fn set_clipboard_runtime(
        &self,
        runtime: Option<&crate::clipboard::ClipboardRuntime>,
    ) -> Result<(), EventRuntimeError> {
        if runtime.is_some_and(|runtime| !runtime.context().shares_context(&self.0.context)) {
            return Err(EventRuntimeError::ClipboardContextMismatch);
        }
        let retired = self.0.clipboards.replace(runtime.cloned());
        drop(retired);
        Ok(())
    }

    /// Without an installed runtime, clipboards of native displays use their X server, stamped
    /// with this runtime's current event time (gtk_clipboard_get_for_display).
    pub fn clipboard_runtime(&self) -> Option<crate::clipboard::ClipboardRuntime> {
        let mut clipboards = self.0.clipboards.borrow_mut();
        if clipboards.is_none() {
            let runtime = self.downgrade();
            let timestamp: Rc<dyn Fn() -> u32> = Rc::new(move || {
                runtime
                    .upgrade()
                    .map_or(crate::gdk_desktop::GDK_CURRENT_TIME, |runtime| {
                        runtime.get_current_event_time()
                    })
            });
            let native = crate::clipboard::ClipboardRuntime::native(self.context(), timestamp);
            *clipboards = Some(native);
        }
        clipboards.clone()
    }

    /// Makes the event current for the callback; nested calls stack.
    pub fn with_current_event<T>(
        &self,
        target: &crate::widget::WidgetState,
        event: &crate::gdk_event::GdkEvent,
        callback: impl FnOnce() -> T,
    ) -> Result<T, EventRuntimeError> {
        self.0.current.borrow_mut().push(RuntimeEvent {
            target: target.clone(),
            event: event.clone(),
        });
        let _scope = CurrentEventScope(&self.0.current);
        let _runtime_scope = target
            .scope_event_runtime(self)
            .map_err(EventRuntimeError::Widget)?;
        Ok(callback())
    }

    pub fn event_coordinates(&self) -> crate::event_controller::EventCoordinates {
        self.0.coordinates.clone()
    }

    pub fn register_window(
        &self,
        window: crate::gdk_device::GdkDeviceWindow,
        widget: &crate::widget::WidgetState,
    ) -> Result<(), EventRuntimeError> {
        let offset = crate::gdk_event::GdkEventPoint::default();
        self.register_window_at(window, widget, None, offset)
    }

    pub fn register_window_at(
        &self,
        window: crate::gdk_device::GdkDeviceWindow,
        widget: &crate::widget::WidgetState,
        parent: Option<crate::gdk_device::GdkDeviceWindow>,
        offset: crate::gdk_event::GdkEventPoint,
    ) -> Result<(), EventRuntimeError> {
        self.0
            .coordinates
            .register_window(window, widget, parent, offset)
            .map_err(|error| match error {
                crate::event_controller::ControllerError::DuplicateWindow => {
                    EventRuntimeError::DuplicateWindow
                }
                other => EventRuntimeError::Coordinates(other),
            })
    }

    pub async fn register_native_window(
        &self,
        native: &crate::gdk_window::GdkWindow,
        widget: &crate::widget::WidgetState,
    ) -> Result<(), EventRuntimeError> {
        self.0
            .coordinates
            .register_native_window(native, widget)
            .await
            .map_err(EventRuntimeError::Coordinates)?;
        self.finish_native_window_registration(native, widget)
    }

    pub(crate) async fn register_owned_native_window(
        &self,
        native: &crate::gdk_window::GdkWindow,
        widget: &crate::widget::WidgetState,
    ) -> Result<(), EventRuntimeError> {
        self.0
            .coordinates
            .register_owned_native_window(native, widget)
            .await
            .map_err(EventRuntimeError::Coordinates)?;
        self.finish_native_window_registration(native, widget)
    }

    // Binds window decorations and device policy to this runtime and forwards native crossings;
    // a failure rolls back the coordinate registration.
    fn finish_native_window_registration(
        &self,
        native: &crate::gdk_window::GdkWindow,
        widget: &crate::widget::WidgetState,
    ) -> Result<(), EventRuntimeError> {
        let window = crate::gdk_device::GdkDeviceWindow::new(
            &native.get_display(),
            u64::from(native.native_window().id()),
        )
        .map_err(|error| {
            EventRuntimeError::Event(crate::gdk_event::GdkEventError::Device(error))
        })?;
        let admission = self
            .0
            .coordinates
            .registration_identity(&window)
            .map_err(EventRuntimeError::Coordinates)?;
        let decorated = widget
            .containing_window()
            .map_err(EventRuntimeError::Widget)
            .and_then(|owner| match owner {
                Some(owner) => owner
                    .set_decoration_runtime(self)
                    .map_err(EventRuntimeError::Window),
                None => Ok(()),
            });
        if let Err(error) = decorated {
            self.0.coordinates.unregister_admission(&window, admission);
            return Err(error);
        }
        native.bind_device_policy_context(Some(&self.context()));
        let runtime = self.downgrade();
        let weak_native = native.downgrade();
        let handler = native.connect_event(move |event| {
            if !matches!(&event.kind, crate::x11::X11EventKind::Crossing(_)) {
                return;
            }
            if let (Some(runtime), Some(native)) = (runtime.upgrade(), weak_native.upgrade()) {
                let _ = runtime.main_do_x11_crossing(&native, event);
            }
        });
        let frame_clock = self.frame_clock_idle(native);
        self.0
            .native_bindings
            .borrow_mut()
            .push(RuntimeNativeBinding {
                window,
                admission,
                native: native.downgrade(),
                handler,
                frame_clock,
            });
        Ok(())
    }

    // GDK attaches a toplevel's frame clock to the main context: frames requested by layout,
    // paint or ticks then run as the context iterates, with no caller-side driving.
    fn frame_clock_idle(
        &self,
        native: &crate::gdk_window::GdkWindow,
    ) -> Option<crate::frame_pacing::GdkFrameClockIdle> {
        let clock = native.frame_clock_snapshot().ok().flatten()?;
        let driven = self.0.native_bindings.borrow().iter().any(|binding| {
            binding
                .frame_clock
                .as_ref()
                .is_some_and(|idle| idle.drives(&clock))
        });
        if driven {
            return None;
        }
        Some(crate::frame_pacing::GdkFrameClockIdle::attach(
            &clock,
            &self.0.context,
        ))
    }

    pub(crate) fn unregister_native_admission(
        &self,
        window: &crate::gdk_device::GdkDeviceWindow,
        admission: OwnerId,
    ) {
        self.0.coordinates.unregister_admission(window, admission);
        self.remove_binding(|binding| &binding.window == window && binding.admission == admission);
    }

    pub fn unregister_window(&self, window: &crate::gdk_device::GdkDeviceWindow) -> bool {
        let removed = self.0.coordinates.unregister_window(window);
        self.remove_binding(|binding| &binding.window == window);
        removed
    }

    fn remove_binding(&self, matches: impl Fn(&RuntimeNativeBinding) -> bool) {
        let retired = {
            let mut bindings = self.0.native_bindings.borrow_mut();
            let index = bindings.iter().position(matches);
            index.map(|index| bindings.remove(index))
        };
        drop(retired);
    }

    pub fn get_event_widget(
        &self,
        event: &crate::gdk_event::GdkEvent,
    ) -> Option<crate::widget::WidgetState> {
        self.0.coordinates.window_widget(&event.get_window()?)
    }

    pub(crate) fn current_event_target(&self) -> Option<crate::widget::WidgetState> {
        self.0
            .current
            .borrow()
            .last()
            .map(|current| current.target.clone())
    }

    pub fn get_current_event(&self) -> Option<crate::gdk_event::GdkEvent> {
        self.0
            .current
            .borrow()
            .last()
            .map(|current| current.event.clone())
    }

    pub fn get_current_event_time(&self) -> u32 {
        self.get_current_event().map_or(0, |event| event.get_time())
    }

    pub fn get_current_event_state(&self) -> Option<u32> {
        self.get_current_event().and_then(|event| event.get_state())
    }

    pub fn get_current_event_device(&self) -> Option<crate::gdk_device::GdkDevice> {
        self.get_current_event()
            .and_then(|event| event.get_device())
    }

    pub fn key_snooper_install(
        &self,
        callback: impl Fn(&RuntimeEvent) -> bool + 'static,
    ) -> crate::signal::HandlerId {
        self.0.snoopers.connect(callback)
    }

    pub fn key_snooper_remove(&self, id: crate::signal::HandlerId) -> bool {
        self.0.snoopers.disconnect(id)
    }

    /// gtk_propagate_event: key events reach the target first only while it holds the grab, then
    /// its toplevel Window; other events bubble until handled. Snoopers belong to main_do_event.
    pub fn propagate_event(
        &self,
        target: &crate::widget::WidgetState,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<bool, EventRuntimeError> {
        let _scope = target
            .scope_event_runtime(self)
            .map_err(EventRuntimeError::Widget)?;
        self.propagate(target, event, false, None)
    }

    /// gtk_widget_event: target-phase controllers run only on the event window's own widget.
    pub fn widget_event(
        &self,
        widget: &crate::widget::WidgetState,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<bool, EventRuntimeError> {
        self.bind_controller_timing(widget)?;
        let target = self
            .get_event_widget(event)
            .is_some_and(|owner| owner.shares_state_with(widget));
        Ok(widget.emit_event(event, target))
    }

    // Capture-phase delivery; an unrealized widget consumes everything but focus changes.
    fn captured_event(
        &self,
        widget: &crate::widget::WidgetState,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<bool, EventRuntimeError> {
        self.bind_controller_timing(widget)?;
        let phase = crate::event_controller::PropagationPhase::Capture;
        let handled = widget.dispatch_event_controllers(event, phase);
        Ok(handled || !realized_for_event(widget, event))
    }

    fn propagate(
        &self,
        widget: &crate::widget::WidgetState,
        event: &crate::gdk_event::GdkEvent,
        captured: bool,
        topmost: Option<&crate::widget::WidgetState>,
    ) -> Result<bool, EventRuntimeError> {
        let deliver = |widget: &crate::widget::WidgetState| {
            if captured {
                self.captured_event(widget, event)
            } else {
                self.widget_event(widget, event)
            }
        };
        if is_key_event(event) {
            let toplevel = widget
                .containing_window()
                .map_err(EventRuntimeError::Widget)?;
            if let Some(window) = toplevel {
                let window = window.widget();
                let mut handled = false;
                if !widget.shares_state_with(&window)
                    && widget.has_grab().map_err(EventRuntimeError::Widget)?
                {
                    handled = deliver(widget)?;
                }
                if !handled && window.is_effectively_sensitive() {
                    handled = deliver(&window)?;
                }
                return Ok(handled);
            }
        }
        if captured {
            self.propagate_down(widget, event, topmost)
        } else {
            self.propagate_up(widget, event, topmost)
        }
    }

    // Insensitive widgets stop non-scroll events and unrealized widgets consume them, so a
    // scrolled viewport's children never eat the scroll their insensitive parent ignores.
    fn propagate_up(
        &self,
        widget: &crate::widget::WidgetState,
        event: &crate::gdk_event::GdkEvent,
        topmost: Option<&crate::widget::WidgetState>,
    ) -> Result<bool, EventRuntimeError> {
        let scroll = event.get_event_type() == crate::gdk_event::GdkEventType::Scroll;
        let mut current = widget.clone();
        loop {
            let realized = current.get_realized();
            let mut handled = if !current.is_effectively_sensitive() {
                !scroll
            } else if realized {
                self.widget_event(&current, event)?
            } else {
                false
            };
            handled |= !current.get_realized();
            let parent = current.container_parent();
            if handled || topmost.is_some_and(|top| top.shares_state_with(&current)) {
                return Ok(handled);
            }
            match parent {
                Some(parent) => current = parent,
                None => return Ok(false),
            }
        }
    }

    // Capture runs root-down to the widget, starting at topmost when one is given.
    fn propagate_down(
        &self,
        widget: &crate::widget::WidgetState,
        event: &crate::gdk_event::GdkEvent,
        topmost: Option<&crate::widget::WidgetState>,
    ) -> Result<bool, EventRuntimeError> {
        let scroll = event.get_event_type() == crate::gdk_event::GdkEventType::Scroll;
        let mut route = vec![widget.clone()];
        let mut current = widget.clone();
        while !topmost.is_some_and(|top| top.shares_state_with(&current)) {
            let Some(parent) = current.container_parent() else {
                break;
            };
            route.push(parent.clone());
            current = parent;
        }
        let mut handled = false;
        for widget in route.iter().rev() {
            if !widget.is_effectively_sensitive() {
                // Scroll stops unhandled here so it can bubble back up to its handler.
                if scroll {
                    break;
                }
                handled = true;
            } else if widget.get_realized() {
                handled = self.captured_event(widget, event)?;
            }
            handled |= !widget.get_realized();
            if handled {
                break;
            }
        }
        Ok(handled)
    }

    /// Caller-driven native acquisition stays separate from dispatch. Translation failure leaves
    /// the raw event intact; owner changes use the same early-return clipboard branch as GDK.
    pub async fn main_do_x11_owner_change(
        &self,
        display: &crate::gdk_desktop::GdkNativeDisplay,
        event: &crate::x11::X11Event,
    ) -> Result<Option<bool>, EventRuntimeError> {
        let event = display
            .selection_owner_change_event(event)
            .await
            .map_err(|error| EventRuntimeError::NativeDesktop(Box::new(error)))?;
        event
            .as_ref()
            .map(|event| self.main_do_event(event))
            .transpose()
    }

    /// gtk_main_do_event: settings and owner changes go to their services; other events need a
    /// window widget (else false) and follow GTK grab, modality and per-type routing.
    pub fn main_do_event(
        &self,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<bool, EventRuntimeError> {
        use crate::gdk_event::GdkEventType;
        match event.get_event_type() {
            GdkEventType::Setting => return Ok(self.handle_setting_event(event)),
            GdkEventType::OwnerChange => {
                if event.get_window().is_none() {
                    return Err(EventRuntimeError::Clipboard(
                        crate::clipboard::ClipboardError::InvalidValue,
                    ));
                }
                if let Some(runtime) = self.clipboard_runtime() {
                    runtime
                        .handle_owner_change(event)
                        .map_err(EventRuntimeError::Clipboard)?;
                }
                return Ok(true);
            }
            _ => {}
        }
        // Widgetless property notifications only serve INCR selection transfers, which the
        // native selection worker completes itself.
        let Some(event_widget) = self.get_event_widget(event) else {
            return Ok(false);
        };
        let rewritten = self.rewrite_event_for_grabs(event, &event_widget)?;
        let (event, event_widget) = match &rewritten {
            Some(rewritten) => (
                rewritten,
                self.get_event_widget(rewritten)
                    .ok_or(EventRuntimeError::MissingTarget)?,
            ),
            None => (event, event_widget),
        };
        let handled = self.with_current_event(&event_widget, event, || {
            self.dispatch_current(&event_widget, event)
        })?;
        // Complete a discrete action without holding its pending changes for
        // another refresh after painting the pressed state.
        if matches!(
            event.get_event_type(),
            GdkEventType::ButtonRelease | GdkEventType::KeyRelease | GdkEventType::TouchEnd
        ) {
            if let Ok(Some(clock)) = event_widget.bound_frame_clock() {
                let _ = clock.flush_input_frame();
            }
        }
        // gtk_main_do_event hands pointer, key and scroll events to the tooltip afterwards.
        if let Some(service) = self.event_tooltip_service(event, &event_widget) {
            service.handle_event(event);
        }
        handled
    }

    fn dispatch_current(
        &self,
        event_widget: &crate::widget::WidgetState,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<bool, EventRuntimeError> {
        use crate::gdk_event::GdkEventType as T;
        let widget_error = EventRuntimeError::Widget;
        let kind = event.get_event_type();
        let group = event_widget.input_window_group().map_err(widget_error)?;
        let device = event.get_device();
        let grab = group.as_ref().and_then(|group| {
            device
                .as_ref()
                .and_then(|device| group.get_current_device_grab(device))
                .or_else(|| group.get_current_grab())
                .map(|grab| grab.widget_state())
        });
        let topmost = grab.clone();
        // A grab ancestor of the event widget hands the event back: this implements modality.
        let grab_widget = match grab {
            Some(grab)
                if !((event_widget.is_effectively_sensitive() || kind == T::Scroll)
                    && event_widget.is_ancestor(&grab).map_err(widget_error)?) =>
            {
                grab
            }
            _ => event_widget.clone(),
        };
        if let (Some(group), Some(device)) = (&group, &device) {
            if group
                .widget_is_blocked_for_device(&grab_widget, device)
                .map_err(widget_error)?
            {
                return Ok(false);
            }
        }
        // A grab widget in another toplevel of the group resolves this runtime during delivery.
        let _grab_scope = if grab_widget.shares_state_with(event_widget) {
            None
        } else {
            Some(
                grab_widget
                    .scope_event_runtime(self)
                    .map_err(widget_error)?,
            )
        };
        let topmost = topmost.as_ref();
        let propagate = |widget: &crate::widget::WidgetState| {
            if self.propagate(widget, event, true, topmost)? {
                return Ok(true);
            }
            self.propagate(widget, event, false, None)
        };
        match kind {
            T::Nothing => Ok(false),
            T::Delete => {
                let allowed = group
                    .as_ref()
                    .and_then(|group| group.get_current_grab())
                    .is_none_or(|grab| {
                        grab.widget_state()
                            .get_toplevel()
                            .is_ok_and(|toplevel| toplevel.shares_state_with(event_widget))
                    });
                if !allowed {
                    return Ok(false);
                }
                let handled = self.widget_event(event_widget, event)?;
                if !handled {
                    event_widget.destroy();
                }
                Ok(handled)
            }
            T::Destroy => {
                // A foreign destroy of a child window is ignored; toplevels treat it as delete.
                if event_widget.container_parent().is_some() {
                    return Ok(false);
                }
                let handled = self.widget_event(event_widget, event)?;
                if !handled && event_widget.get_realized() {
                    event_widget.destroy();
                }
                Ok(handled)
            }
            T::Expose => {
                if event.get_window().is_none() {
                    return Ok(false);
                }
                // Rendering is native draw work; it runs on this context in arrival order.
                let widget = event_widget.clone();
                let expose = event.clone();
                self.0.context.spawn_local(async move {
                    let _ = widget.send_expose(&expose).await;
                });
                Ok(true)
            }
            T::PropertyNotify
            | T::FocusChange
            | T::Configure
            | T::Map
            | T::Unmap
            | T::SelectionClear
            | T::SelectionRequest
            | T::SelectionNotify
            | T::ClientEvent
            | T::VisibilityNotify
            | T::WindowState
            | T::GrabBroken
            | T::Damage => {
                if self.captured_event(event_widget, event)? {
                    return Ok(true);
                }
                self.widget_event(event_widget, event)
            }
            T::KeyPress | T::KeyRelease => {
                let snooped = RuntimeEvent {
                    target: grab_widget.clone(),
                    event: event.clone(),
                };
                // gtk_key_snooper_install prepends: the newest snooper sees the key first.
                let mut order = self.0.snoopers.phase_ids(false);
                order.reverse();
                let mut snooped_by = false;
                let stop = |_, handled: bool| {
                    snooped_by = handled;
                    handled
                };
                self.0.snoopers.emit_in(&snooped, &order, stop, || false);
                if snooped_by {
                    return Ok(true);
                }
                if let Some(window) = grab_widget.containing_window().map_err(widget_error)? {
                    self.update_key_visibility(&window, &grab_widget, event)?;
                }
                propagate(&grab_widget)
            }
            T::EnterNotify | T::LeaveNotify => {
                if kind == T::EnterNotify && self.try_switch_sibling_widget_menu(event_widget)? {
                    return Ok(true);
                }
                if !grab_widget.is_effectively_sensitive() {
                    return Ok(false);
                }
                if self.propagate(&grab_widget, event, true, topmost)? {
                    return Ok(true);
                }
                self.widget_event(&grab_widget, event)
            }
            // Drag-and-drop events belong to the drag source and destination protocols.
            T::DragEnter
            | T::DragLeave
            | T::DragMotion
            | T::DragStatus
            | T::DropStart
            | T::DropFinished
            | T::Setting
            | T::OwnerChange => Ok(false),
            T::MotionNotify => {
                if self.try_switch_sibling_widget_menu(event_widget)? {
                    return Ok(true);
                }
                propagate(&grab_widget)
            }
            T::Scroll
            | T::ButtonPress
            | T::DoubleButtonPress
            | T::TripleButtonPress
            | T::TouchBegin
            | T::ButtonRelease
            | T::ProximityIn
            | T::ProximityOut
            | T::TouchUpdate
            | T::TouchEnd
            | T::TouchCancel
            | T::TouchpadSwipe
            | T::TouchpadPinch
            | T::PadButtonPress
            | T::PadButtonRelease
            | T::PadRing
            | T::PadStrip
            | T::PadGroupMode => propagate(&grab_widget),
        }
    }

    // When a widget-anchored popup menu is already open (e.g. a clicked menubar button),
    // hovering a sibling control in the same container that owns an attached menu switches
    // straight to that sibling's menu without requiring another click.
    pub(crate) fn try_switch_sibling_widget_menu(
        &self,
        event_widget: &crate::widget::WidgetState,
    ) -> Result<bool, EventRuntimeError> {
        let Some(window) = event_widget
            .containing_window()
            .map_err(EventRuntimeError::Widget)?
        else {
            return Ok(false);
        };
        if !window.is_focused_for_input() {
            return Ok(false);
        }
        let Some(active) = window.active_widget_menu() else {
            return Ok(false);
        };
        let (Some(active_menu), Some(active_anchor)) =
            (active.menu.upgrade(), active.anchor.upgrade())
        else {
            return Ok(false);
        };
        // A submenu belongs to its parent shell. Let normal menu motion
        // select the next row and retire only the old child. Deactivating a
        // child here would propagate up and dismiss the entire popup chain.
        if active_menu.shell().get_parent_shell().is_some() {
            return Ok(false);
        }
        if !active_menu.shell().is_active() {
            return Ok(false);
        }
        let Some(bar) = active_anchor.container_parent() else {
            return Ok(false);
        };
        let mut cursor = Some(event_widget.clone());
        let candidate = loop {
            let Some(widget) = cursor else {
                break None;
            };
            if widget
                .container_parent()
                .is_some_and(|parent| parent.shares_state_with(&bar))
            {
                break Some(widget);
            }
            cursor = widget.container_parent();
        };
        let Some(candidate) = candidate else {
            return Ok(false);
        };
        if candidate.shares_state_with(&active_anchor)
            || !candidate.is_effectively_sensitive()
            || !candidate.is_effectively_visible()
        {
            return Ok(false);
        }
        let Some(next_menu) = candidate.attached_menus().into_iter().find(|menu| {
            !menu.widget().is_destroyed()
                && !menu
                    .widget()
                    .shares_state_with(&active_menu.widget())
        }) else {
            return Ok(false);
        };
        let _ = active_menu.shell().deactivate();
        let _ = active_menu.popdown();
        let _ = next_menu.popup_at_widget(&candidate, active.widget_anchor, active.menu_anchor);
        Ok(true)
    }

    // Key events make focus visible unless gtk-visible-focus is never; a bare Alt press schedules
    // mnemonic display and its release hides them, except inside menu shells.
    fn update_key_visibility(
        &self,
        window: &crate::window::Window,
        grab_widget: &crate::widget::WidgetState,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<(), EventRuntimeError> {
        let policy = grab_widget.setting_integer(VISIBLE_FOCUS_SETTING, VISIBLE_FOCUS_AUTOMATIC);
        if policy != VISIBLE_FOCUS_NEVER {
            window
                .set_focus_visible(true)
                .map_err(EventRuntimeError::Window)?;
        }
        let alt = event
            .get_keyval()
            .is_some_and(|keyval| keyval == KEY_ALT_L || keyval == KEY_ALT_R);
        let mask = window.accelerator_policy().get_default_mod_mask()
            & !(crate::accelerator::ACCEL_RELEASE | crate::accelerator::ACCEL_ALT);
        if !alt || event.get_state().unwrap_or(0) & mask != 0 || is_menu_shell(grab_widget) {
            return Ok(());
        }
        if event.get_event_type() == crate::gdk_event::GdkEventType::KeyPress {
            window.schedule_mnemonic_visibility(self);
        } else {
            window
                .set_mnemonics_visible(false)
                .map_err(EventRuntimeError::Window)?;
        }
        Ok(())
    }

    // A GDK setting event re-reads the native XSETTINGS of a bound display's default screen;
    // the settings object notifies each changed property. Unknown names are ignored.
    fn handle_setting_event(&self, event: &crate::gdk_event::GdkEvent) -> bool {
        let (Some(screen), crate::gdk_event::GdkEventPayload::Setting { name, .. }) =
            (event.get_screen(), event.payload())
        else {
            return false;
        };
        let display = self.bound_native_displays().into_iter().find(|display| {
            !display.is_closed() && display.get_default_screen().identity() == screen
        });
        let Some(display) = display else {
            return false;
        };
        let known = name.as_deref().is_some_and(|name| {
            display
                .get_settings()
                .is_ok_and(|settings| settings.get(name).is_ok())
        });
        if !known {
            return false;
        }
        let screen = display.get_default_screen();
        self.0.context.spawn_local(async move {
            let _ = screen.refresh_native_settings().await;
        });
        true
    }

    fn bound_native_displays(&self) -> Vec<crate::gdk_desktop::GdkNativeDisplay> {
        let mut displays: Vec<crate::gdk_desktop::GdkNativeDisplay> = Vec::new();
        let natives: Vec<_> = self
            .0
            .native_bindings
            .borrow()
            .iter()
            .filter_map(|binding| binding.native.upgrade())
            .collect();
        for native in natives {
            if let Some(display) = native.native_display().native_desktop() {
                if !displays
                    .iter()
                    .any(|known| known.identity() == display.identity())
                {
                    displays.push(display);
                }
            }
        }
        displays
    }

    // The registered native window for an event identity, else any bound display's live window.
    fn native_window_for(
        &self,
        window: &crate::gdk_device::GdkDeviceWindow,
    ) -> Option<crate::gdk_window::GdkWindow> {
        let natives: Vec<_> = self
            .0
            .native_bindings
            .borrow()
            .iter()
            .filter_map(|binding| binding.native.upgrade())
            .collect();
        if let Some(native) = natives.iter().find(|native| {
            u64::from(native.native_window().id()) == window.native_id()
                && &native.get_display() == window.display()
        }) {
            return Some(native.clone());
        }
        let id = u32::try_from(window.native_id()).ok()?;
        natives
            .iter()
            .filter(|native| &native.get_display() == window.display())
            .find_map(|native| native.native_display().lookup_native_window(id))
    }

    // An owner-events GDK grab held by a widget of another window group retargets input events
    // to the grab window, so each window group behaves as a separate application.
    fn rewrite_event_for_grabs(
        &self,
        event: &crate::gdk_event::GdkEvent,
        event_widget: &crate::widget::WidgetState,
    ) -> Result<Option<crate::gdk_event::GdkEvent>, EventRuntimeError> {
        use crate::gdk_event::GdkEventType as T;
        if !matches!(
            event.get_event_type(),
            T::Scroll
                | T::ButtonPress
                | T::DoubleButtonPress
                | T::TripleButtonPress
                | T::ButtonRelease
                | T::MotionNotify
                | T::ProximityIn
                | T::ProximityOut
                | T::KeyPress
                | T::KeyRelease
                | T::TouchBegin
                | T::TouchUpdate
                | T::TouchEnd
                | T::TouchCancel
                | T::TouchpadSwipe
                | T::TouchpadPinch
        ) {
            return Ok(None);
        }
        let Some(device) = event.get_device() else {
            return Ok(None);
        };
        let Ok(Some(info)) = device.grab_info_libgtk_only() else {
            return Ok(None);
        };
        if !info.owner_events {
            return Ok(None);
        }
        let Some(grab_widget) = self.get_event_widget_for_window(&info.window) else {
            return Ok(None);
        };
        let widget_error = EventRuntimeError::Widget;
        let same_group = match (
            grab_widget.input_window_group().map_err(widget_error)?,
            event_widget.input_window_group().map_err(widget_error)?,
        ) {
            (Some(grab), Some(target)) => grab.same_group(&target),
            (None, None) => true,
            _ => false,
        };
        if same_group {
            return Ok(None);
        }
        self.rewrite_event_for_window(event, &info.window).map(Some)
    }

    fn get_event_widget_for_window(
        &self,
        window: &crate::gdk_device::GdkDeviceWindow,
    ) -> Option<crate::widget::WidgetState> {
        self.0.coordinates.window_widget(window)
    }

    // Pointer positions move by the difference of the two window origins, queried synchronously
    // like GDK's round trip; key and proximity events only change window.
    fn rewrite_event_for_window(
        &self,
        event: &crate::gdk_event::GdkEvent,
        window: &crate::gdk_device::GdkDeviceWindow,
    ) -> Result<crate::gdk_event::GdkEvent, EventRuntimeError> {
        use crate::gdk_event::GdkEventPayload as P;
        let target = self
            .native_window_for(window)
            .ok_or(EventRuntimeError::MissingTarget)?;
        let mut payload = event.payload().clone();
        let pointer = match &mut payload {
            P::Button { pointer, .. }
            | P::Motion { pointer, .. }
            | P::Scroll { pointer, .. }
            | P::Touch { pointer, .. }
            | P::TouchpadSwipe { pointer, .. }
            | P::TouchpadPinch { pointer, .. } => Some(pointer),
            _ => None,
        };
        if let Some(pointer) = pointer {
            let source = event
                .get_native_window_owner()
                .or_else(|| {
                    event
                        .get_window()
                        .and_then(|window| self.native_window_for(&window))
                })
                .ok_or(EventRuntimeError::MissingTarget)?;
            let origins = self
                .0
                .context
                .wait_future(
                    async { (source.get_origin().await, target.get_origin().await) },
                    GRAB_REWRITE_ORIGIN_TIMEOUT,
                )
                .map_err(|error| match error {
                    ContextFutureError::Context(error) => EventRuntimeError::Context(error),
                    ContextFutureError::TimedOut => EventRuntimeError::NativeTimeout,
                })?;
            let old = origins.0.map_err(EventRuntimeError::NativeWindow)?;
            let new = origins.1.map_err(EventRuntimeError::NativeWindow)?;
            let source_scale = source.get_scale_factor();
            let target_scale = target.get_scale_factor();
            let translate = |value: f64, old: i16, new: i16| {
                let physical = value * f64::from(source_scale.numerator())
                    / f64::from(source_scale.denominator())
                    + f64::from(old)
                    - f64::from(new);
                physical * f64::from(target_scale.denominator())
                    / f64::from(target_scale.numerator())
            };
            pointer.position.x = translate(pointer.position.x, old.native_x, new.native_x);
            pointer.position.y = translate(pointer.position.y, old.native_y, new.native_y);
        }
        let mut rewritten = event.copy();
        let window = target
            .state_event_window()
            .map_err(EventRuntimeError::NativeWindow)?;
        rewritten
            .set_window(Some(window))
            .and_then(|()| rewritten.set_payload(payload))
            .map_err(EventRuntimeError::Event)?;
        Ok(rewritten)
    }

    /// Accepts only a crossing for this registered native window, keeping the core device and
    /// screen. Filters and pointer observation stay with the original native dispatch.
    pub fn main_do_x11_crossing(
        &self,
        native: &crate::gdk_window::GdkWindow,
        event: &crate::x11::X11Event,
    ) -> Result<Option<bool>, EventRuntimeError> {
        let Some(event) = native
            .translate_crossing_event(event)
            .map_err(EventRuntimeError::NativeWindow)?
        else {
            return Ok(None);
        };
        self.main_do_event(&event).map(Some)
    }

    pub fn queue_event(
        &self,
        event: crate::gdk_event::GdkEvent,
        callback: impl FnOnce(Result<bool, EventRuntimeError>) + 'static,
    ) -> TaskId {
        let runtime = self.downgrade();
        self.0.context.post(move || {
            callback(
                runtime
                    .upgrade()
                    .ok_or(EventRuntimeError::MissingTarget)
                    .and_then(|runtime| runtime.main_do_event(&event)),
            )
        })
    }

    /// Dispatches a raw backend event, then any multi-click it completes (classified before
    /// dispatch); returns whether the original event was handled.
    pub fn main_do_native_event(
        &self,
        display: &crate::gdk_desktop::GdkDisplay,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<bool, EventRuntimeError> {
        let generated = display
            .native_click_event(event)
            .map_err(EventRuntimeError::Event)?;
        let handled = self.main_do_event(event)?;
        if let Some(generated) = generated {
            if display.is_closed() {
                return Err(EventRuntimeError::Event(
                    crate::gdk_event::GdkEventError::DisplayClosed,
                ));
            }
            self.main_do_event(&generated)?;
        }
        Ok(handled)
    }

    pub fn set_main_loop(&self, main_loop: Option<MainLoop>) -> Result<(), EventRuntimeError> {
        if main_loop
            .as_ref()
            .is_some_and(|main_loop| !main_loop.0.context.shares_context(&self.0.context))
        {
            return Err(EventRuntimeError::TimingContextMismatch);
        }
        let unchanged = match (self.0.timing.borrow().as_ref(), main_loop.as_ref()) {
            (None, None) => true,
            (Some(service), Some(main_loop)) => service.uses_main_loop(main_loop),
            _ => false,
        };
        if !unchanged {
            let retired = self
                .0
                .timing
                .replace(main_loop.map(RuntimeTimingService::new));
            if let Some(retired) = retired {
                retired.close();
            }
        }
        Ok(())
    }

    pub fn timing_service(&self) -> Option<WeakRuntimeTimingService> {
        self.0
            .timing
            .borrow()
            .as_ref()
            .map(RuntimeTimingService::downgrade)
    }

    fn bind_controller_timing(
        &self,
        widget: &crate::widget::WidgetState,
    ) -> Result<(), EventRuntimeError> {
        let Some(service) = self.timing_service() else {
            return Ok(());
        };
        for controller in widget.event_controllers() {
            controller
                .bind_runtime_timing(service.clone())
                .map_err(EventRuntimeError::Coordinates)?;
        }
        Ok(())
    }
}

const VISIBLE_FOCUS_SETTING: &str = "gtk-visible-focus";
const VISIBLE_FOCUS_AUTOMATIC: i64 = 1;
const VISIBLE_FOCUS_NEVER: i64 = 2;
const KEY_ALT_L: u32 = 0xffe9;
const KEY_ALT_R: u32 = 0xffea;
const GRAB_REWRITE_ORIGIN_TIMEOUT: Duration = Duration::from_secs(5);
const MENU_SHELL_TYPES: [&str; 4] = [
    "GtkMenuShell",
    "GtkMenu",
    "GtkMenuBar",
    "GtkRecentChooserMenu",
];

fn is_key_event(event: &crate::gdk_event::GdkEvent) -> bool {
    matches!(
        event.get_event_type(),
        crate::gdk_event::GdkEventType::KeyPress | crate::gdk_event::GdkEventType::KeyRelease
    )
}

fn realized_for_event(
    widget: &crate::widget::WidgetState,
    event: &crate::gdk_event::GdkEvent,
) -> bool {
    event.get_event_type() == crate::gdk_event::GdkEventType::FocusChange || widget.get_realized()
}

fn is_menu_shell(widget: &crate::widget::WidgetState) -> bool {
    let class = widget.style_class();
    let named = |name: &str| MENU_SHELL_TYPES.contains(&name);
    named(&class.get_type_name()) || class.parent_type_name().is_some_and(|name| named(&name))
}

impl Drop for Inner {
    fn drop(&mut self) {
        let retired = std::mem::take(self.tasks.get_mut());
        drop(retired);
    }
}

// Explicit MainLoop authority owns timer registrations. Weak borrowers and each
// one-shot timer cannot keep the authority alive; closing it cancels all sources.
#[derive(Clone)]
pub struct RuntimeTimingService(Rc<RuntimeTimingInner>);

#[derive(Clone)]
pub struct WeakRuntimeTimingService(std::rc::Weak<RuntimeTimingInner>);

struct RuntimeTimingInner {
    main_loop: MainLoop,
    closed: Cell<bool>,
    sources: RefCell<Vec<MainSourceId>>,
    waits: RefCell<Vec<std::rc::Weak<Cell<bool>>>>,
}

impl Drop for RuntimeTimingInner {
    fn drop(&mut self) {
        self.closed.set(true);
        for id in self.sources.get_mut().drain(..) {
            self.main_loop.source_remove(id);
        }
    }
}

/// A one-shot timer; dropping it removes the source.
pub(crate) struct RuntimeTimer {
    service: WeakRuntimeTimingService,
    id: MainSourceId,
}

impl Drop for RuntimeTimer {
    fn drop(&mut self) {
        if let Some(service) = self.service.0.upgrade() {
            service.sources.borrow_mut().retain(|id| *id != self.id);
            service.main_loop.source_remove(self.id);
        }
    }
}

impl WeakRuntimeTimingService {
    pub fn upgrade(&self) -> Option<RuntimeTimingService> {
        self.0
            .upgrade()
            .filter(|service| !service.closed.get())
            .map(RuntimeTimingService)
    }

    pub fn same_service(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }
}

impl RuntimeTimingService {
    pub(crate) fn new(main_loop: MainLoop) -> Self {
        Self(Rc::new(RuntimeTimingInner {
            main_loop,
            closed: Cell::new(false),
            sources: RefCell::default(),
            waits: RefCell::default(),
        }))
    }

    pub fn downgrade(&self) -> WeakRuntimeTimingService {
        WeakRuntimeTimingService(Rc::downgrade(&self.0))
    }

    pub fn is_active(&self) -> bool {
        !self.0.closed.get()
    }

    pub(crate) fn uses_main_loop(&self, main_loop: &MainLoop) -> bool {
        self.is_active() && Rc::ptr_eq(&self.0.main_loop.0, &main_loop.0)
    }

    pub(crate) fn uses_context(&self, context: &MainContext) -> bool {
        self.is_active() && self.0.main_loop.0.context.shares_context(context)
    }

    // These waits pump the supplied loop including native sources and timers; closing its runtime
    // interrupts waits before timer removal, so no wait blocks on a lost timer wake.
    pub(crate) fn wait_owned_future<F: Future + 'static>(
        &self,
        future: F,
    ) -> Result<F::Output, NestedFutureError>
    where
        F::Output: 'static,
    {
        if !self.is_active() {
            return Err(NestedFutureError::Context(ContextError::Closed));
        }
        let nested = self
            .0
            .main_loop
            .enter_nested()
            .map_err(NestedFutureError::Context)?;
        let mut task = nested.spawn_future(future);
        let active = Rc::downgrade(&task.active());
        let mut waits = self.0.waits.borrow_mut();
        waits.retain(|wait| wait.strong_count() != 0);
        waits.push(active.clone());
        drop(waits);
        let result = task.wait();
        self.0
            .waits
            .borrow_mut()
            .retain(|wait| !wait.ptr_eq(&active));
        result
    }

    pub(crate) fn close(&self) {
        self.0.closed.set(true);
        let waits = self.0.waits.take();
        for active in waits.into_iter().filter_map(|active| active.upgrade()) {
            active.set(false);
        }
        self.0.main_loop.0.context.inner.ready.notify_external();
        for id in self.0.sources.take() {
            self.0.main_loop.source_remove(id);
        }
    }

    pub(crate) fn timeout(
        &self,
        milliseconds: u64,
        callback: impl FnMut() + 'static,
    ) -> Result<RuntimeTimer, ContextError> {
        self.timeout_full(DEFAULT_TIMEOUT_PRIORITY, milliseconds, callback)
    }

    /// A one-shot idle at priority; dropping the returned timer removes it.
    pub(crate) fn idle_full(
        &self,
        priority: i32,
        mut callback: impl FnMut() + 'static,
    ) -> Result<RuntimeTimer, ContextError> {
        if !self.is_active() {
            return Err(ContextError::Closed);
        }
        let weak = self.downgrade();
        let identity = Rc::new(Cell::new(None));
        let callback_identity = identity.clone();
        let id = self.0.main_loop.idle_add_full(priority, move || {
            let (Some(service), Some(id)) = (weak.upgrade(), callback_identity.get()) else {
                return false;
            };
            service
                .0
                .sources
                .borrow_mut()
                .retain(|current| *current != id);
            callback();
            false
        })?;
        identity.set(Some(id));
        self.0.sources.borrow_mut().push(id);
        Ok(RuntimeTimer {
            service: self.downgrade(),
            id,
        })
    }

    pub(crate) fn timeout_full(
        &self,
        priority: i32,
        milliseconds: u64,
        mut callback: impl FnMut() + 'static,
    ) -> Result<RuntimeTimer, ContextError> {
        if !self.is_active() {
            return Err(ContextError::Closed);
        }
        let weak = self.downgrade();
        let identity = Rc::new(Cell::new(None));
        let callback_identity = identity.clone();
        let id = self
            .0
            .main_loop
            .timeout_add_full(priority, milliseconds, move || {
                let (Some(service), Some(id)) = (weak.upgrade(), callback_identity.get()) else {
                    return false;
                };
                service
                    .0
                    .sources
                    .borrow_mut()
                    .retain(|current| *current != id);
                callback();
                false
            })?;
        identity.set(Some(id));
        self.0.sources.borrow_mut().push(id);
        Ok(RuntimeTimer {
            service: self.downgrade(),
            id,
        })
    }
}
