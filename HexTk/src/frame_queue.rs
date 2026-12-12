//! Module: hex_toolkit::frame_queue
//! Purpose: Bound owned frame work on one persistent rendering thread.
//! Created: 2026-10-05
//! Architecture: One worker renders owned requests; futures cancel queued work only.
//! Scheduling is separate from presentation timing.

use crate::color::ProfiledColor;
use crate::geometry::PixelDimensions;
use crate::renderer::{RenderError, RenderFill, RenderSettings, RenderedFrame, Renderer};
use std::collections::VecDeque;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::task::{Context, Poll, Waker};
use std::thread::{self, JoinHandle};

/// Maximum unfinished frames, counting running and queued work together.
pub const MAX_IN_FLIGHT_FRAMES: usize = 3;

/// Scheduling policy fixed for a queue's lifetime.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum FrameQueueMode {
    /// Preserve every accepted request in submission order, with bounded capacity.
    #[default]
    Fifo,
    /// Keep at most one waiting request and supersede it on the next submission.
    /// Already-running work finishes normally; this mode does not preempt a GPU.
    LatestPending,
}

/// Owned rendering input, without references to UI widgets or caller buffers.
#[derive(Clone, Debug)]
pub struct RenderRequest {
    pub logical_dimensions: PixelDimensions,
    pub background: ProfiledColor,
    pub fills: Vec<RenderFill>,
    pub settings: RenderSettings,
}

/// Queue, worker, rendering or completion failures.
#[derive(Debug)]
pub enum FrameQueueError {
    /// All unfinished frame slots are occupied; no request was accepted.
    Backpressure,
    Closed,
    Cancelled,
    /// A newer request replaced this waiting frame in LatestPending mode before it rendered.
    Superseded,
    AlreadyTaken,
    Render(RenderError),
    WorkerSpawn(std::io::Error),
    WorkerPanicked,
}

/// A rejected submission retaining the exact owned request for caller retry.
#[derive(Debug)]
pub struct FrameSubmissionError {
    pub error: FrameQueueError,
    pub request: RenderRequest,
}

/// Observable progress of one request, separate from render success.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameStatus {
    /// The request has not begun executing; cancellation can prevent it.
    Queued,
    /// Rendering began; cancellation cannot roll it back.
    Running,
    Completed,
    Taken,
}

type FrameResult = Result<RenderedFrame, FrameQueueError>;

struct Completion {
    status: FrameStatus,
    result: Option<FrameResult>,
    waker: Option<Waker>,
}

struct Job {
    id: u64,
    request: RenderRequest,
    completion: Arc<Mutex<Completion>>,
}

struct State {
    next_id: u64,
    queued: VecDeque<Job>,
    running: Option<Arc<Mutex<Completion>>>,
    closing: bool,
}

struct Shared {
    mode: FrameQueueMode,
    state: Mutex<State>,
    ready: Condvar,
}

impl Shared {
    fn close(&self) {
        lock(&self.state).closing = true;
        self.ready.notify_all();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Stores a result unless one exists; queued_only refuses running work. Wakes outside the lock.
fn finish(completion: &Mutex<Completion>, result: FrameResult, queued_only: bool) -> bool {
    let waker = {
        let mut state = lock(completion);
        match state.status {
            FrameStatus::Queued => {}
            FrameStatus::Running if !queued_only => {}
            _ => return false,
        }
        state.status = FrameStatus::Completed;
        state.result = Some(result);
        state.waker.take()
    };
    if let Some(waker) = waker {
        waker.wake();
    }
    true
}

fn terminate(shared: &Shared, error: fn() -> FrameQueueError) {
    let (running, queued) = {
        let mut state = lock(&shared.state);
        state.closing = true;
        (state.running.take(), std::mem::take(&mut state.queued))
    };
    for completion in running
        .into_iter()
        .chain(queued.into_iter().map(|job| job.completion))
    {
        finish(&completion, Err(error()), false);
    }
}

fn run_worker<R>(shared: &Shared, mut render: R)
where
    R: FnMut(RenderRequest) -> Result<RenderedFrame, RenderError>,
{
    loop {
        let job = {
            let mut state = lock(&shared.state);
            loop {
                if state.closing {
                    drop(state);
                    terminate(shared, || FrameQueueError::Closed);
                    return;
                }
                if let Some(job) = state.queued.pop_front() {
                    state.running = Some(job.completion.clone());
                    break job;
                }
                state = shared
                    .ready
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        };
        let execute = {
            let mut completion = lock(&job.completion);
            let queued = completion.status == FrameStatus::Queued;
            if queued {
                completion.status = FrameStatus::Running;
            }
            queued
        };
        let result = execute.then(|| render(job.request).map_err(FrameQueueError::Render));
        // Release the work slot before waking callers that may submit again.
        lock(&shared.state).running = None;
        if let Some(result) = result {
            finish(&job.completion, result, false);
        }
    }
}

struct QueueHandle {
    shared: Arc<Shared>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for QueueHandle {
    fn drop(&mut self) {
        // Detach on UI drop; the worker retains its renderer through exit.
        self.shared.close();
    }
}

/// Cloneable bounded render worker; submit never waits on rendering. LatestPending supersedes
/// waiting snapshots, not running work; shutdown detaches without preemption.
#[derive(Clone)]
pub struct FrameQueue {
    handle: Arc<QueueHandle>,
}

impl FrameQueue {
    /// Spawn a persistent worker; probe/create the default renderer only on that thread.
    pub fn new() -> Result<Self, FrameQueueError> {
        Self::new_with_mode(FrameQueueMode::Fifo)
    }

    /// Spawn the automatic renderer with an immutable scheduling mode.
    pub fn new_with_mode(mode: FrameQueueMode) -> Result<Self, FrameQueueError> {
        Self::with_mode_factory(mode, || {
            let renderer = Renderer::new();
            move |request: RenderRequest| {
                renderer.render(
                    request.logical_dimensions,
                    request.background,
                    &request.fills,
                    request.settings,
                )
            }
        })
    }

    /// Create a worker-local render function; the factory crosses threads, its result need not.
    pub fn with_factory<F, R>(factory: F) -> Result<Self, FrameQueueError>
    where
        F: FnOnce() -> R + Send + 'static,
        R: FnMut(RenderRequest) -> Result<RenderedFrame, RenderError> + 'static,
    {
        Self::with_mode_factory(FrameQueueMode::Fifo, factory)
    }

    /// Create a worker-local render function with an explicit scheduling mode.
    pub fn with_mode_factory<F, R>(
        mode: FrameQueueMode,
        factory: F,
    ) -> Result<Self, FrameQueueError>
    where
        F: FnOnce() -> R + Send + 'static,
        R: FnMut(RenderRequest) -> Result<RenderedFrame, RenderError> + 'static,
    {
        let shared = Arc::new(Shared {
            mode,
            ready: Condvar::new(),
            state: Mutex::new(State {
                next_id: 0,
                queued: VecDeque::new(),
                running: None,
                closing: false,
            }),
        });
        let worker_shared = shared.clone();
        let worker = thread::Builder::new()
            .name("hex-toolkit-frame-render".into())
            .spawn(move || {
                // A panicking renderer must still resolve every pending future.
                let result =
                    catch_unwind(AssertUnwindSafe(|| run_worker(&worker_shared, factory())));
                if result.is_err() {
                    terminate(&worker_shared, || FrameQueueError::WorkerPanicked);
                }
            })
            .map_err(FrameQueueError::WorkerSpawn)?;
        Ok(Self {
            handle: Arc::new(QueueHandle {
                shared,
                worker: Mutex::new(Some(worker)),
            }),
        })
    }

    /// Move a Send render function to the persistent worker, primarily for testing.
    pub fn with_render_function<R>(render: R) -> Result<Self, FrameQueueError>
    where
        R: FnMut(RenderRequest) -> Result<RenderedFrame, RenderError> + Send + 'static,
    {
        Self::with_factory(move || render)
    }

    pub fn mode(&self) -> FrameQueueMode {
        self.handle.shared.mode
    }

    /// Submit without waiting; rejection returns the request. LatestPending replaces the
    /// waiting request, whose future then reports Superseded.
    pub fn submit(&self, request: RenderRequest) -> Result<FrameFuture, FrameSubmissionError> {
        let shared = &self.handle.shared;
        let mut state = lock(&shared.state);
        let in_flight = state.queued.len() + usize::from(state.running.is_some());
        let error = if state.closing {
            Some(FrameQueueError::Closed)
        } else if shared.mode == FrameQueueMode::Fifo && in_flight >= MAX_IN_FLIGHT_FRAMES {
            Some(FrameQueueError::Backpressure)
        } else {
            None
        };
        if let Some(error) = error {
            return Err(FrameSubmissionError { error, request });
        }
        let superseded = if shared.mode == FrameQueueMode::LatestPending {
            state.queued.pop_front()
        } else {
            None
        };
        state.next_id += 1;
        let id = state.next_id;
        let completion = Arc::new(Mutex::new(Completion {
            status: FrameStatus::Queued,
            result: None,
            waker: None,
        }));
        state.queued.push_back(Job {
            id,
            request,
            completion: completion.clone(),
        });
        drop(state);
        shared.ready.notify_all();
        if let Some(job) = superseded {
            finish(&job.completion, Err(FrameQueueError::Superseded), true);
        }
        Ok(FrameFuture {
            id,
            queue: Arc::downgrade(shared),
            completion,
        })
    }

    /// Request cooperative shutdown without joining. Queued work becomes Closed on the
    /// worker; running work may finish normally.
    pub fn request_shutdown(&self) {
        self.handle.shared.close();
    }

    pub fn is_closed(&self) -> bool {
        lock(&self.handle.shared.state).closing
    }

    /// Join only after the worker is already finished; otherwise return false immediately.
    /// Repeated successful joins return true.
    pub fn try_join(&self) -> Result<bool, FrameQueueError> {
        let mut worker = lock(&self.handle.worker);
        match worker.take_if(|handle| handle.is_finished()) {
            Some(handle) => handle
                .join()
                .map(|_| true)
                .map_err(|_| FrameQueueError::WorkerPanicked),
            None => Ok(worker.is_none()),
        }
    }
}

/// Owned non-Clone frame result; the first ready poll moves it out, later polls return
/// AlreadyTaken. Drop and cancel suppress queued work only.
pub struct FrameFuture {
    id: u64,
    queue: Weak<Shared>,
    completion: Arc<Mutex<Completion>>,
}

impl FrameFuture {
    pub fn status(&self) -> FrameStatus {
        lock(&self.completion).status
    }

    /// Cancel only before execution; false for running/completed/taken work.
    pub fn cancel(&self) -> bool {
        if !finish(&self.completion, Err(FrameQueueError::Cancelled), true) {
            return false;
        }
        if let Some(queue) = self.queue.upgrade() {
            let removed = {
                let mut state = lock(&queue.state);
                let position = state.queued.iter().position(|job| job.id == self.id);
                position.and_then(|position| state.queued.remove(position))
            };
            drop(removed);
        }
        true
    }
}

impl Future for FrameFuture {
    type Output = FrameResult;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = lock(&self.completion);
        if state.status == FrameStatus::Taken {
            return Poll::Ready(Err(FrameQueueError::AlreadyTaken));
        }
        if let Some(result) = state.result.take() {
            state.status = FrameStatus::Taken;
            return Poll::Ready(result);
        }
        if state
            .waker
            .as_ref()
            .is_none_or(|waker| !waker.will_wake(context.waker()))
        {
            state.waker = Some(context.waker().clone());
        }
        Poll::Pending
    }
}

impl Drop for FrameFuture {
    fn drop(&mut self) {
        self.cancel();
    }
}
