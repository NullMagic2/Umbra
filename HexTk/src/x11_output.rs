//! Module: hex_toolkit.x11_output
//! Purpose: Compose raster upload and prepared GPU scene output with X11.
//! Created: 2026-10-05
//! Architecture: A coordinator thread renders requests on a FrameQueue and uploads them through
//! an X11Worker. On Linux a caller-context GPU pipeline exports vector scenes as DMA-BUFs, imports
//! them with DRI3, presents and frees the pixmaps, and records Present Complete/Idle events per
//! caller serial. Socket writes are not display evidence; there is no swapchain, compositor
//! fence or automatic event loop.

#![deny(unsafe_code)]

use crate::frame_queue::{FrameQueue, FrameQueueError, MAX_IN_FLIGHT_FRAMES, RenderRequest};
use crate::renderer::{RenderReport, RenderSettings, RenderedFrame};
use crate::x11::{X11GraphicsContext, X11ImagePosition, X11Request, X11SyncReport, X11Window};
use crate::x11_worker::{X11Operation, X11OperationResult, X11Worker, X11WorkerError};
use std::fmt;
use std::future::Future;
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SendError, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, JoinHandle, Thread};

/// Maximum unfinished outputs per coordinator, matching the frame queue's in-flight bound.
pub const MAX_X11_OUTPUT_FRAMES: usize = MAX_IN_FLIGHT_FRAMES;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Shared lifecycle of the raster and GPU output futures.
trait Lifecycle: Copy + PartialEq {
    const QUEUED: Self;
    const COMPLETED: Self;
    const TAKEN: Self;
}

struct Completion<S, T> {
    status: S,
    result: Option<T>,
    waker: Option<Waker>,
}

type SharedCompletion<S, T> = Arc<Mutex<Completion<S, T>>>;

fn new_completion<S: Lifecycle, T>() -> SharedCompletion<S, T> {
    Arc::new(Mutex::new(Completion {
        status: S::QUEUED,
        result: None,
        waker: None,
    }))
}

/// Stores a terminal result when allowed by the current status and wakes the observer.
fn finish_if<S: Lifecycle, T>(
    completion: &Mutex<Completion<S, T>>,
    allowed: impl FnOnce(S) -> bool,
    result: T,
) -> bool {
    let waker = {
        let mut state = lock(completion);
        if !allowed(state.status) {
            return false;
        }
        state.status = S::COMPLETED;
        state.result = Some(result);
        state.waker.take()
    };
    if let Some(waker) = waker {
        waker.wake();
    }
    true
}

fn finish<S: Lifecycle, T>(completion: &Mutex<Completion<S, T>>, result: T) {
    finish_if(
        completion,
        |status| status != S::COMPLETED && status != S::TAKEN,
        result,
    );
}

fn cancel_queued<S: Lifecycle, T>(completion: &Mutex<Completion<S, T>>, result: T) -> bool {
    finish_if(completion, |status| status == S::QUEUED, result)
}

/// Moves a queued completion to its first running stage; false when it was cancelled.
fn claim<S: Lifecycle, T>(completion: &Mutex<Completion<S, T>>, running: S) -> bool {
    let mut state = lock(completion);
    let queued = state.status == S::QUEUED;
    if queued {
        state.status = running;
    }
    queued
}

fn advance<S: Lifecycle, T>(completion: &Mutex<Completion<S, T>>, status: S) {
    let mut state = lock(completion);
    if state.status != S::COMPLETED && state.status != S::TAKEN {
        state.status = status;
    }
}

/// Takes the terminal result once; Ready(None) after it was already taken.
fn poll_completion<S: Lifecycle, T>(
    completion: &Mutex<Completion<S, T>>,
    context: &Context<'_>,
) -> Poll<Option<T>> {
    let mut state = lock(completion);
    if state.status == S::TAKEN {
        return Poll::Ready(None);
    }
    match state.result.take() {
        Some(result) => {
            state.status = S::TAKEN;
            state.waker = None;
            Poll::Ready(Some(result))
        }
        None => {
            state.waker = Some(context.waker().clone());
            Poll::Pending
        }
    }
}

/// Core evidence requested after completely writing an upload.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum X11OutputConfirmation {
    /// Complete socket writes only; server errors remain on the native worker.
    #[default]
    Sent,
    /// Await GetInputFocus processing order and keep every observed request error.
    CoreBarrier,
}

/// Caller-owned destination; the X11 worker validates window/context ownership before writes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11OutputTarget {
    pub window: X11Window,
    /// Root-depth Copy context on the same connection.
    pub context: X11GraphicsContext,
    /// Physical destination origin.
    pub position: X11ImagePosition,
    pub confirmation: X11OutputConfirmation,
}

/// Completed output; success establishes transport completion only.
#[derive(Debug)]
pub struct X11OutputFrame {
    pub raster: RenderReport,
    pub settings: RenderSettings,
    /// Last completely written PutImage request, None for an empty surface; server
    /// acceptance is not established.
    pub upload: Option<X11Request>,
    /// Optional core barrier including all observed request errors on the shared connection.
    pub core_barrier: Option<X11SyncReport>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11OutputStage {
    Raster,
    Upload,
    Confirmation,
}

#[derive(Debug)]
pub enum X11OutputError {
    /// All unfinished slots are occupied; nothing was submitted.
    Backpressure,
    Closed,
    /// A queued output was cancelled before the coordinator began it.
    Cancelled,
    AlreadyTaken,
    RendererQueue(FrameQueueError),
    WorkerSpawn(std::io::Error),
    WorkerPanicked,
    Raster(FrameQueueError),
    Native {
        stage: X11OutputStage,
        error: X11WorkerError,
    },
    UnexpectedResult(X11OutputStage),
}

impl fmt::Display for X11OutputError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "X11 output error: {self:?}")
    }
}

impl std::error::Error for X11OutputError {}

/// Rejection returns the caller's request without submitting any raster work.
#[derive(Debug)]
pub struct X11OutputSubmissionError {
    pub error: X11OutputError,
    pub request: RenderRequest,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum X11OutputStatus {
    Queued,
    Rendering,
    Uploading,
    Synchronizing,
    Completed,
    Taken,
}

impl Lifecycle for X11OutputStatus {
    const QUEUED: Self = Self::Queued;
    const COMPLETED: Self = Self::Completed;
    const TAKEN: Self = Self::Taken;
}

type OutputCompletion = SharedCompletion<X11OutputStatus, Result<X11OutputFrame, X11OutputError>>;

struct Shared {
    closing: AtomicBool,
    unfinished: AtomicUsize,
    next_id: AtomicU64,
}

/// Dropping a job, including during coordinator unwinding, releases its slot and reports Closed
/// unless a result was already stored.
struct Job {
    request: Option<RenderRequest>,
    completion: OutputCompletion,
    shared: Arc<Shared>,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.shared.unfinished.fetch_sub(1, Ordering::AcqRel);
        finish(&self.completion, Err(X11OutputError::Closed));
    }
}

struct Handle {
    shared: Arc<Shared>,
    sender: Sender<Option<Job>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Handle {
    fn close(&self) {
        self.shared.closing.store(true, Ordering::Release);
        let _ = self.sender.send(None);
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.close();
    }
}

struct ThreadWake(Thread);

impl Wake for ThreadWake {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

fn wait<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let waker = Waker::from(Arc::new(ThreadWake(thread::current())));
    let mut context = Context::from_waker(&waker);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(result) => return result,
            Poll::Pending => thread::park(),
        }
    }
}

fn native(
    worker: &X11Worker,
    operation: X11Operation,
    stage: X11OutputStage,
) -> Result<X11OperationResult, X11OutputError> {
    let error = |error| X11OutputError::Native { stage, error };
    let future = worker
        .submit(operation)
        .map_err(|rejection| error(rejection.error))?;
    wait(future).map_err(error)
}

fn output(
    request: RenderRequest,
    completion: &OutputCompletion,
    queue: &FrameQueue,
    worker: &X11Worker,
    target: X11OutputTarget,
) -> Result<X11OutputFrame, X11OutputError> {
    let future = queue
        .submit(request)
        .map_err(|rejection| X11OutputError::Raster(rejection.error))?;
    let RenderedFrame {
        surface,
        settings,
        report: raster,
    } = wait(future).map_err(X11OutputError::Raster)?;
    advance(completion, X11OutputStatus::Uploading);
    let operation = X11Operation::UploadSurface {
        window: target.window,
        context: target.context,
        position: target.position,
        surface,
    };
    let X11OperationResult::SurfaceUploaded(upload) =
        native(worker, operation, X11OutputStage::Upload)?
    else {
        return Err(X11OutputError::UnexpectedResult(X11OutputStage::Upload));
    };
    let mut core_barrier = None;
    if target.confirmation == X11OutputConfirmation::CoreBarrier {
        advance(completion, X11OutputStatus::Synchronizing);
        let stage = X11OutputStage::Confirmation;
        let X11OperationResult::Synchronized(report) =
            native(worker, X11Operation::Synchronize, stage)?
        else {
            return Err(X11OutputError::UnexpectedResult(stage));
        };
        core_barrier = Some(report);
    }
    Ok(X11OutputFrame {
        raster,
        settings,
        upload,
        core_barrier,
    })
}

struct CloseOnExit(Arc<Shared>);

impl Drop for CloseOnExit {
    fn drop(&mut self) {
        self.0.closing.store(true, Ordering::Release);
    }
}

fn run(
    shared: Arc<Shared>,
    receiver: Receiver<Option<Job>>,
    queue: FrameQueue,
    worker: X11Worker,
    target: X11OutputTarget,
) {
    let _close = CloseOnExit(shared.clone());
    while let Ok(Some(mut job)) = receiver.recv() {
        if shared.closing.load(Ordering::Acquire)
            || !claim(&job.completion, X11OutputStatus::Rendering)
        {
            continue;
        }
        let request = job.request.take().expect("queued output request");
        let result = output(request, &job.completion, &queue, &worker, target);
        finish(&job.completion, result);
    }
}

/// Output coordinator: one thread renders and uploads accepted requests in FIFO order.
/// Started outputs finish after every handle is dropped.
#[derive(Clone)]
pub struct X11Output {
    handle: Arc<Handle>,
}

impl X11Output {
    /// Uses the default renderer queue (Vulkan with CPU fallback); opens no display.
    pub fn new(worker: X11Worker, target: X11OutputTarget) -> Result<Self, X11OutputError> {
        let queue = FrameQueue::new().map_err(X11OutputError::RendererQueue)?;
        Self::with_queue(queue, worker, target)
    }

    pub fn with_queue(
        queue: FrameQueue,
        worker: X11Worker,
        target: X11OutputTarget,
    ) -> Result<Self, X11OutputError> {
        let (sender, receiver) = channel();
        let shared = Arc::new(Shared {
            closing: AtomicBool::new(false),
            unfinished: AtomicUsize::new(0),
            next_id: AtomicU64::new(0),
        });
        let thread_shared = shared.clone();
        let thread = thread::Builder::new()
            .name("hex-toolkit-x11-output".into())
            .spawn(move || run(thread_shared, receiver, queue, worker, target))
            .map_err(X11OutputError::WorkerSpawn)?;
        let thread = Mutex::new(Some(thread));
        Ok(Self {
            handle: Arc::new(Handle {
                shared,
                sender,
                thread,
            }),
        })
    }

    /// Queues a request FIFO; rejection returns it intact. Dropping a still-queued future
    /// cancels it before any rendering or native write.
    pub fn submit(
        &self,
        request: RenderRequest,
    ) -> Result<X11OutputFuture, X11OutputSubmissionError> {
        let shared = &self.handle.shared;
        if shared.closing.load(Ordering::Acquire) {
            return Err(X11OutputSubmissionError {
                error: X11OutputError::Closed,
                request,
            });
        }
        let admitted =
            shared
                .unfinished
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                    (count < MAX_X11_OUTPUT_FRAMES).then_some(count + 1)
                });
        if admitted.is_err() {
            return Err(X11OutputSubmissionError {
                error: X11OutputError::Backpressure,
                request,
            });
        }
        let id = shared.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let completion = new_completion();
        let job = Job {
            request: Some(request),
            completion: completion.clone(),
            shared: shared.clone(),
        };
        if let Err(SendError(Some(mut job))) = self.handle.sender.send(Some(job)) {
            let request = job.request.take().expect("rejected output request");
            return Err(X11OutputSubmissionError {
                error: X11OutputError::Closed,
                request,
            });
        }
        Ok(X11OutputFuture { id, completion })
    }

    /// Stops queued outputs; the running output keeps ownership and finishes.
    pub fn request_shutdown(&self) {
        self.handle.close();
    }

    pub fn is_closed(&self) -> bool {
        self.handle.shared.closing.load(Ordering::Acquire)
    }

    /// Joins only an already finished coordinator; never waits for rendering or I/O.
    pub fn try_join(&self) -> Result<bool, X11OutputError> {
        let mut thread = lock(&self.handle.thread);
        if thread.as_ref().is_some_and(|handle| !handle.is_finished()) {
            return Ok(false);
        }
        match thread.take() {
            Some(handle) => handle
                .join()
                .map(|_| true)
                .map_err(|_| X11OutputError::WorkerPanicked),
            None => Ok(true),
        }
    }
}

/// Once-only observer; Drop cancels a still-queued output. Running work cannot be undone.
pub struct X11OutputFuture {
    id: u64,
    completion: OutputCompletion,
}

impl X11OutputFuture {
    /// Local pipeline identity, independent of queue and wire sequence numbers.
    pub const fn id(&self) -> u64 {
        self.id
    }

    pub fn status(&self) -> X11OutputStatus {
        lock(&self.completion).status
    }

    /// Cancels a queued output; its slot is released when the coordinator dequeues it.
    pub fn cancel(&self) -> bool {
        cancel_queued(&self.completion, Err(X11OutputError::Cancelled))
    }
}

impl Future for X11OutputFuture {
    type Output = Result<X11OutputFrame, X11OutputError>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        poll_completion(&self.completion, context)
            .map(|result| result.unwrap_or(Err(X11OutputError::AlreadyTaken)))
    }
}

impl Drop for X11OutputFuture {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(target_os = "linux")]
pub use gpu::{
    X11GpuBindRefusal, X11GpuCadence, X11GpuCadenceAssociation, X11GpuCadenceCompletion,
    X11GpuMonitorOutput, X11GpuOutput, X11GpuOutputError, X11GpuOutputFuture, X11GpuOutputStage,
    X11GpuOutputStatus, X11GpuPreparedOutput, X11GpuPresentEventEffect, X11GpuPresentPollReport,
    X11GpuPresentPolledEvent, X11GpuPresentProgress, X11GpuPresentState, X11GpuPresented,
    X11IccChangeRefusal,
};
#[cfg(target_os = "linux")]
pub use gpu::{
    X11GpuInterruptedTask, X11GpuPresentPollFuture, X11GpuPresentPollState, X11GpuRecoveredChild,
    X11GpuRecovery, X11GpuWaitingScene, X11GpuWaitingStatistics, X11IccChange,
    X11IccChangeEvidence, X11IccChangeFuture, X11IccChangeRecovery, X11IccChangeStage,
    X11PreparedIccDiscovery, X11PreparedIccFuture, X11PreparedIccRefusal, X11PresentHistoryClaim,
};

#[cfg(target_os = "linux")]
mod gpu {
    use super::*;
    use crate::context::{MainContext, TaskId};
    use crate::frame_pacing::{
        FrameCompletionReport, FrameFeedback, FrameOpportunity, FramePacer, FramePacingConfig,
        FramePacingError, FramePacingMetrics, PacingDecision,
    };
    use crate::frame_queue::{FrameQueueMode, FrameStatus};
    use crate::vector_queue::{
        VectorAdmissionError, VectorAdmissionFuture, VectorDmaBufFuture, VectorFrameQueue,
        VectorQueueError, waker_hook,
    };
    use crate::vector_render::VectorScene;
    use crate::vector_transform::LogicalVectorScene;
    use crate::vulkan::dma_buf::{
        VulkanDmaBufError, VulkanDmaBufFormat, VulkanDmaBufFrame, VulkanDmaBufIccOutput,
    };
    use crate::x11::outputs::{X11OutputBinding, X11OutputTracker};
    use crate::x11::{
        X11Dri3OutputTarget, X11Dri3Pixmap, X11Error, X11Event, X11EventKind,
        X11PresentCompleteKind, X11PresentEvent, X11PresentEventMask, X11PresentMscSchedule,
        X11PresentObservation, X11PresentSelection, X11Request, X11ScreenIccState,
        X11ScreenIccSubscription, X11ServerMessage,
    };
    use crate::x11_worker::{
        X11AdmissionError, X11MessagePollReport, X11OperationFuture, X11OperationStatus,
    };
    use std::cell::RefCell;
    use std::rc::{Rc, Weak};

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum X11GpuOutputStage {
        /// Target preparation, screen ICC reads and event polls.
        Query,
        Render,
        Import,
        Present,
        Cleanup,
    }

    #[derive(Debug)]
    pub enum X11GpuOutputError {
        Closed,
        /// Unfinished tasks or retained Present histories occupy every slot.
        Backpressure,
        Cancelled,
        AlreadyTaken,
        /// A newer LatestPending scene replaced this unsubmitted one.
        Superseded,
        /// The Present selection lacks Complete or Idle interest.
        InvalidSelection,
        /// Preparation, ICC discovery or a property event did not qualify.
        Unqualified,
        /// The tracker no longer holds the binding, or it belongs to another connection.
        StaleBinding,
        SettingsMismatch,
        /// A profile change needs no unfinished work, waiting scene or retained history.
        NotIdle,
        /// Tracked serials must be nonzero and strictly increasing.
        PresentSerialOrder,
        MissingHistory,
        HistoryPending,
        RenderQueue(VectorQueueError),
        Render(VectorQueueError),
        RenderCapacity(VectorAdmissionError),
        Native {
            stage: X11GpuOutputStage,
            error: X11WorkerError,
        },
        NativeCapacity(X11AdmissionError),
        Unexpected(Box<X11OperationResult>),
        Packing(VulkanDmaBufError),
        Pacing(FramePacingError),
        UnknownOpportunity,
        AlreadySubmitted,
        NoSubmission,
        OutstandingOpportunity,
        /// The context task stopped before its pipeline finished; see take_interrupted.
        Interrupted,
        /// A present-history claim holds this serial's slot.
        HistoryClaimed,
        /// The serial belongs to the waiting scene, which has no tracked slot yet.
        NotPromoted,
        /// Another present-poll observer is active or parked.
        PresentPollBusy,
        NoParkedPresentPoll,
    }

    impl fmt::Display for X11GpuOutputError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(formatter, "X11 GPU output error: {self:?}")
        }
    }

    impl std::error::Error for X11GpuOutputError {}

    type GpuError = X11GpuOutputError;

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum X11GpuOutputStatus {
        Queued,
        Rendering,
        Importing,
        Presenting,
        Freeing,
        Completed,
        Taken,
    }

    impl Lifecycle for X11GpuOutputStatus {
        const QUEUED: Self = Self::Queued;
        const COMPLETED: Self = Self::Completed;
        const TAKEN: Self = Self::Taken;
    }

    /// Completed export/import/Present/free write chain; none of it proves visible output.
    #[derive(Debug)]
    pub struct X11GpuPresented {
        /// Imported server pixmap, already freed; it keeps the frame layout.
        pub pixmap: X11Dri3Pixmap,
        /// Completely written PresentPixmap request.
        pub present: X11Request,
        /// Completely written FreePixmap request.
        pub cleanup: X11Request,
    }

    type GpuResult = Result<X11GpuPresented, GpuError>;
    type GpuCompletion = SharedCompletion<X11GpuOutputStatus, GpuResult>;

    /// Observation progress only; Observed includes Skip/unknown modes.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum X11GpuPresentState {
        Preparing,
        AwaitingBoth,
        AwaitingIdle,
        AwaitingCompletion,
        Observed,
        /// The pipeline ended without a Present job being accepted.
        NotSubmitted,
        /// A Present job was accepted but its complete write is unknown.
        Uncertain,
    }

    /// Present history of one tracked submission; matching is structural, not sender
    /// authentication. Duplicates are counted without replacing the first observation.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct X11GpuPresentProgress {
        pub output_id: u64,
        pub serial: u32,
        pub selection: X11PresentSelection,
        pub pixmap: Option<X11Dri3Pixmap>,
        /// Completely written request, absent for uncollected or failed writes.
        pub request: Option<X11Request>,
        pub complete: Option<X11PresentObservation>,
        /// First matching zero-fence pixmap Idle.
        pub idle: Option<X11PresentObservation>,
        pub duplicates: usize,
        pub pipeline_finished: bool,
        /// The native worker accepted a Present job that may have changed server state.
        pub dispatch_accepted: bool,
    }

    impl X11GpuPresentProgress {
        pub fn state(self) -> X11GpuPresentState {
            if self.request.is_some() {
                match (self.complete.is_some(), self.idle.is_some()) {
                    (true, true) => X11GpuPresentState::Observed,
                    (true, false) => X11GpuPresentState::AwaitingIdle,
                    (false, true) => X11GpuPresentState::AwaitingCompletion,
                    (false, false) => X11GpuPresentState::AwaitingBoth,
                }
            } else if !self.pipeline_finished {
                X11GpuPresentState::Preparing
            } else if self.dispatch_accepted {
                X11GpuPresentState::Uncertain
            } else {
                X11GpuPresentState::NotSubmitted
            }
        }
    }

    fn history_ready(history: &X11GpuPresentProgress) -> bool {
        history.pipeline_finished
            && matches!(
                history.state(),
                X11GpuPresentState::Observed | X11GpuPresentState::NotSubmitted
            )
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum X11GpuPresentEventEffect {
        /// Not a Present event for this selection.
        Unrelated,
        /// Matching namespace with the SendEvent flag; no history changes.
        Synthetic,
        /// No tracked serial/pixmap/kind matched.
        Untracked,
        /// First matching observation; completion is true for Complete, false for Idle.
        Recorded {
            serial: u32,
            completion: bool,
        },
        Duplicate {
            serial: u32,
        },
    }

    #[derive(Debug)]
    pub struct X11GpuPresentPolledEvent {
        pub message_index: usize,
        pub effect: Result<X11GpuPresentEventEffect, X11Error>,
    }

    /// The complete polled message prefix, kept for the application's own routing.
    #[derive(Debug)]
    pub struct X11GpuPresentPollReport {
        pub native: X11MessagePollReport,
        pub events: Vec<X11GpuPresentPolledEvent>,
    }

    /// Original request of the newest waiting scene, which holds no native work yet.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct X11GpuWaitingScene {
        pub output_id: u64,
        pub serial: u32,
        pub schedule: X11PresentMscSchedule,
    }

    /// Waiting input versus promoted task leases (interrupted, quarantined included); saturating
    /// lifetime counters, waker_panics counting contained caller waker clone/wake unwinds.
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub struct X11GpuWaitingStatistics {
        pub waiting: Option<X11GpuWaitingScene>,
        pub promoted: usize,
        pub entered_waiting: u64,
        pub promoted_from_waiting: u64,
        pub superseded: u64,
        pub cancelled_waiting: u64,
        pub closed_waiting: u64,
        pub render_capacity_waits: u64,
        pub waker_panics: u64,
    }

    fn bump(counter: &mut u64) {
        *counter = counter.saturating_add(1);
    }

    struct PendingScene {
        id: u64,
        scene: Arc<VectorScene>,
        serial: u32,
        schedule: X11PresentMscSchedule,
        completion: GpuCompletion,
    }

    struct GpuState {
        closed: bool,
        unfinished: usize,
        next_id: u64,
        mode: FrameQueueMode,
        tracking: bool,
        last_serial: u32,
        histories: Vec<X11GpuPresentProgress>,
        history_wakers: Vec<Waker>,
        waiting: Option<PendingScene>,
        claims: Vec<u64>,
        tasks: Vec<(u64, TaskId)>,
        interrupted: Vec<SharedRecord>,
        quarantined: Vec<SharedRecord>,
        poll: PollSlot,
        statistics: X11GpuWaitingStatistics,
    }

    impl GpuState {
        fn has_capacity(&self) -> bool {
            self.unfinished < MAX_X11_OUTPUT_FRAMES
                && (!self.tracking || self.histories.len() < MAX_X11_OUTPUT_FRAMES)
        }
    }

    struct GpuInner {
        context: MainContext,
        queue: VectorFrameQueue,
        worker: X11Worker,
        selection: X11PresentSelection,
        format: VulkanDmaBufFormat,
        icc: RefCell<Option<VulkanDmaBufIccOutput>>,
        state: RefCell<GpuState>,
    }

    impl GpuInner {
        fn closed(&self) -> bool {
            self.state.borrow().closed
        }

        fn close(&self) {
            let (waiting, wakers) = {
                let mut state = self.state.borrow_mut();
                state.closed = true;
                let waiting = state.waiting.take();
                if waiting.is_some() {
                    bump(&mut state.statistics.closed_waiting);
                }
                (waiting, std::mem::take(&mut state.history_wakers))
            };
            if let Some(job) = waiting {
                finish(&job.completion, Err(GpuError::Closed));
            }
            self.wake(wakers);
        }

        fn update_history(&self, id: u64, update: impl FnOnce(&mut X11GpuPresentProgress)) {
            let wakers = {
                let mut state = self.state.borrow_mut();
                if let Some(slot) = state.histories.iter_mut().find(|slot| slot.output_id == id) {
                    update(slot);
                }
                std::mem::take(&mut state.history_wakers)
            };
            self.wake(wakers);
        }

        /// Wakes outside the state borrow; a panicking waker is contained and counted.
        fn wake(&self, wakers: Vec<Waker>) {
            let panics = wakers
                .into_iter()
                .map(|waker| waker_hook(move || waker.wake()).is_none())
                .filter(|panicked| *panicked)
                .count();
            if panics > 0 {
                let statistics = &mut self.state.borrow_mut().statistics;
                statistics.waker_panics = statistics.waker_panics.saturating_add(panics as u64);
            }
        }

        /// Registers a clone of the context waker for history and closure wakes.
        fn register(&self, context: &Context<'_>) {
            match waker_hook(|| context.waker().clone()) {
                Some(waker) => self.state.borrow_mut().history_wakers.push(waker),
                None => bump(&mut self.state.borrow_mut().statistics.waker_panics),
            }
        }
    }

    /// Removes the first history accepted by the filter, then admits a waiting scene. Claimed
    /// slots are taken only by their claim (claim is its output id), never by manual collectors.
    fn take_history(
        inner: &Rc<GpuInner>,
        claim: Option<u64>,
        accept: impl Fn(&X11GpuPresentProgress) -> bool,
    ) -> Option<X11GpuPresentProgress> {
        let history = {
            let mut state = inner.state.borrow_mut();
            let state = &mut *state;
            let claims = &state.claims;
            let index = state.histories.iter().position(|slot| {
                accept(slot) && claims.contains(&slot.output_id) == (claim == Some(slot.output_id))
            })?;
            state.claims.retain(|id| Some(*id) != claim);
            state.histories.remove(index)
        };
        promote(inner);
        Some(history)
    }

    fn claimed(inner: &GpuInner, accept: impl Fn(&X11GpuPresentProgress) -> bool) -> bool {
        let state = inner.state.borrow();
        state
            .histories
            .iter()
            .any(|slot| accept(slot) && state.claims.contains(&slot.output_id))
    }

    fn promote(inner: &Rc<GpuInner>) {
        let job = {
            let mut state = inner.state.borrow_mut();
            if !state.has_capacity() {
                return;
            }
            let job = state.waiting.take();
            if job.is_some() {
                bump(&mut state.statistics.promoted_from_waiting);
            }
            job
        };
        if let Some(job) = job {
            start(inner, job);
        }
    }

    /// Native work one task accepted: its render job or worker operation.
    enum AcceptedChild {
        Render(VectorDmaBufFuture),
        Native {
            stage: X11GpuOutputStage,
            future: X11OperationFuture,
        },
    }

    /// Everything a task holds for recovery: the accepted child, an operation waiting for worker
    /// capacity (it may own the exported frame), and an imported pixmap until it is freed.
    struct TaskRecord {
        id: u64,
        serial: u32,
        schedule: X11PresentMscSchedule,
        scene: Arc<VectorScene>,
        child: Option<AcceptedChild>,
        unsubmitted: Option<(X11GpuOutputStage, X11Operation)>,
        pixmap: Option<X11Dri3Pixmap>,
        freed: bool,
        finished: bool,
    }

    impl TaskRecord {
        /// The accepted child has not completed, or an imported pixmap is not freed.
        fn unresolved(&self) -> bool {
            let child = match &self.child {
                Some(AcceptedChild::Render(future)) => {
                    matches!(future.status(), FrameStatus::Queued | FrameStatus::Running)
                }
                Some(AcceptedChild::Native { future, .. }) => matches!(
                    future.status(),
                    X11OperationStatus::Queued | X11OperationStatus::Running
                ),
                None => false,
            };
            child || (self.pixmap.is_some() && !self.freed)
        }

        fn holds_native_work(&self) -> bool {
            self.child.is_some()
                || self.unsubmitted.is_some()
                || (self.pixmap.is_some() && !self.freed)
        }
    }

    type SharedRecord = Rc<RefCell<TaskRecord>>;

    /// Releases the slot when the context task ends. A task stopped mid-pipeline that holds
    /// native work keeps its lease and record for take_interrupted instead.
    struct TaskGuard {
        inner: Rc<GpuInner>,
        id: u64,
        completion: GpuCompletion,
        record: SharedRecord,
    }

    impl Drop for TaskGuard {
        fn drop(&mut self) {
            self.inner
                .state
                .borrow_mut()
                .tasks
                .retain(|(id, _)| *id != self.id);
            let interrupted = {
                let record = self.record.borrow();
                !record.finished && record.holds_native_work()
            };
            if interrupted {
                finish(&self.completion, Err(GpuError::Interrupted));
                let record = self.record.clone();
                self.inner.state.borrow_mut().interrupted.push(record);
                return;
            }
            finish(&self.completion, Err(GpuError::Closed));
            release_lease(&self.inner, self.id);
        }
    }

    fn release_lease(inner: &Rc<GpuInner>, id: u64) {
        inner.state.borrow_mut().unfinished -= 1;
        inner.update_history(id, |slot| slot.pipeline_finished = true);
        promote(inner);
    }

    fn start(inner: &Rc<GpuInner>, job: PendingScene) {
        {
            let mut state = inner.state.borrow_mut();
            state.unfinished += 1;
            if state.tracking {
                state.histories.push(X11GpuPresentProgress {
                    output_id: job.id,
                    serial: job.serial,
                    selection: inner.selection,
                    pixmap: None,
                    request: None,
                    complete: None,
                    idle: None,
                    duplicates: 0,
                    pipeline_finished: false,
                    dispatch_accepted: false,
                });
            }
        }
        let PendingScene {
            id,
            scene,
            serial,
            schedule,
            completion,
        } = job;
        let record = Rc::new(RefCell::new(TaskRecord {
            id,
            serial,
            schedule,
            scene: scene.clone(),
            child: None,
            unsubmitted: None,
            pixmap: None,
            freed: false,
            finished: false,
        }));
        let task = TaskGuard {
            inner: inner.clone(),
            id,
            completion,
            record,
        };
        let task_id = inner.context.spawn_local(async move {
            if claim(&task.completion, X11GpuOutputStatus::Rendering) {
                let result = present_scene(&task, scene, serial, schedule).await;
                task.record.borrow_mut().finished = true;
                finish(&task.completion, result);
            }
        });
        inner.state.borrow_mut().tasks.push((id, task_id));
    }

    /// Polls the record's accepted render child, leaving it there until it completes.
    fn await_render(
        record: &RefCell<TaskRecord>,
    ) -> impl Future<Output = Result<VulkanDmaBufFrame, VectorQueueError>> + '_ {
        std::future::poll_fn(move |context| {
            let mut record = record.borrow_mut();
            let Some(AcceptedChild::Render(future)) = record.child.as_mut() else {
                return Poll::Ready(Err(VectorQueueError::AlreadyTaken));
            };
            let result = std::task::ready!(Pin::new(future).poll(context));
            record.child = None;
            Poll::Ready(result)
        })
    }

    /// Polls the record's accepted worker operation, leaving it there until it completes.
    fn await_native(
        record: &RefCell<TaskRecord>,
    ) -> impl Future<Output = Result<X11OperationResult, X11WorkerError>> + '_ {
        std::future::poll_fn(move |context| {
            let mut record = record.borrow_mut();
            let Some(AcceptedChild::Native { future, .. }) = record.child.as_mut() else {
                return Poll::Ready(Err(X11WorkerError::AlreadyTaken));
            };
            let result = std::task::ready!(Pin::new(future).poll(context));
            record.child = None;
            Poll::Ready(result)
        })
    }

    async fn render(
        inner: &GpuInner,
        record: &RefCell<TaskRecord>,
        scene: Arc<VectorScene>,
    ) -> Result<VulkanDmaBufFrame, GpuError> {
        loop {
            let admitted = match &*inner.icc.borrow() {
                Some(output) => {
                    inner
                        .queue
                        .submit_dma_buf_with_icc(scene.clone(), inner.format, output)
                }
                None => inner
                    .queue
                    .submit_dma_buf_with_format(scene.clone(), inner.format),
            };
            match admitted {
                Ok(future) => {
                    record.borrow_mut().child = Some(AcceptedChild::Render(future));
                    return await_render(record).await.map_err(GpuError::Render);
                }
                Err(rejection) if matches!(rejection.error, VectorQueueError::Backpressure) => {
                    bump(&mut inner.state.borrow_mut().statistics.render_capacity_waits);
                    let capacity = inner
                        .queue
                        .wait_for_capacity()
                        .map_err(GpuError::RenderCapacity)?;
                    render_capacity(inner, capacity).await?;
                    if inner.closed() {
                        return Err(GpuError::Closed);
                    }
                }
                Err(rejection) => return Err(GpuError::Render(rejection.error)),
            }
        }
    }

    /// Parks on render capacity; output closure wakes the task through the closing wakers and
    /// ends it Closed, leaving the caller's shared render queue open.
    async fn render_capacity(
        inner: &GpuInner,
        capacity: VectorAdmissionFuture,
    ) -> Result<(), GpuError> {
        let mut capacity = pin!(capacity);
        std::future::poll_fn(|context| {
            if inner.closed() {
                return Poll::Ready(Err(GpuError::Closed));
            }
            match capacity.as_mut().poll(context) {
                Poll::Ready(result) => Poll::Ready(result.map_err(GpuError::RenderCapacity)),
                Poll::Pending => {
                    inner.register(context);
                    Poll::Pending
                }
            }
        })
        .await
    }

    /// Submits one operation, waiting for capacity on Backpressure; accepted runs on admission.
    /// A task record holds the waiting operation and accepted child for interruption.
    async fn native(
        worker: &X11Worker,
        record: Option<&RefCell<TaskRecord>>,
        mut operation: X11Operation,
        stage: X11GpuOutputStage,
        accepted: impl FnOnce(),
    ) -> Result<X11OperationResult, GpuError> {
        loop {
            match worker.submit(operation) {
                Ok(future) => {
                    accepted();
                    let result = match record {
                        Some(record) => {
                            record.borrow_mut().child =
                                Some(AcceptedChild::Native { stage, future });
                            await_native(record).await
                        }
                        None => future.await,
                    };
                    return result.map_err(|error| GpuError::Native { stage, error });
                }
                Err(rejection) if matches!(rejection.error, X11WorkerError::Backpressure) => {
                    let capacity = worker
                        .wait_for_capacity()
                        .map_err(GpuError::NativeCapacity)?;
                    operation = match record {
                        Some(record) => {
                            record.borrow_mut().unsubmitted = Some((stage, rejection.operation));
                            let waited = capacity.await;
                            let retained = record.borrow_mut().unsubmitted.take();
                            waited.map_err(GpuError::NativeCapacity)?;
                            retained.ok_or(GpuError::Interrupted)?.1
                        }
                        None => {
                            capacity.await.map_err(GpuError::NativeCapacity)?;
                            rejection.operation
                        }
                    };
                }
                Err(rejection) => {
                    return Err(GpuError::Native {
                        stage,
                        error: rejection.error,
                    });
                }
            }
        }
    }

    async fn query(
        worker: &X11Worker,
        operation: X11Operation,
    ) -> Result<X11OperationResult, GpuError> {
        native(worker, None, operation, X11GpuOutputStage::Query, || ()).await
    }

    async fn free_pixmap(
        inner: &GpuInner,
        record: Option<&RefCell<TaskRecord>>,
        pixmap: X11Dri3Pixmap,
    ) -> Result<X11Request, GpuError> {
        let operation = X11Operation::FreeDri3Pixmap(pixmap);
        let stage = X11GpuOutputStage::Cleanup;
        match native(&inner.worker, record, operation, stage, || ()).await? {
            X11OperationResult::Dri3PixmapFreed(request) => {
                if let Some(record) = record {
                    record.borrow_mut().freed = true;
                }
                Ok(request)
            }
            other => Err(GpuError::Unexpected(Box::new(other))),
        }
    }

    /// Export, import, present and free one scene; an imported pixmap is always freed.
    async fn present_scene(
        task: &TaskGuard,
        scene: Arc<VectorScene>,
        serial: u32,
        schedule: X11PresentMscSchedule,
    ) -> GpuResult {
        let inner = &task.inner;
        let record = Some(&*task.record);
        if inner.closed() {
            return Err(GpuError::Closed);
        }
        let frame = render(inner, &task.record, scene).await?;
        advance(&task.completion, X11GpuOutputStatus::Importing);
        let window = inner.selection.window();
        let operation = X11Operation::ImportDri3Frame { window, frame };
        let stage = X11GpuOutputStage::Import;
        let pixmap = match native(&inner.worker, record, operation, stage, || ()).await? {
            X11OperationResult::Dri3FrameImported(pixmap) => pixmap,
            other => return Err(GpuError::Unexpected(Box::new(other))),
        };
        task.record.borrow_mut().pixmap = Some(pixmap);
        inner.update_history(task.id, |slot| slot.pixmap = Some(pixmap));
        advance(&task.completion, X11GpuOutputStatus::Presenting);
        let present = if inner.closed() {
            Err(GpuError::Closed)
        } else {
            let selection = inner.selection;
            let operation = X11Operation::PresentDri3Pixmap {
                selection,
                pixmap,
                serial,
                schedule,
            };
            let accepted = || inner.update_history(task.id, |slot| slot.dispatch_accepted = true);
            match native(
                &inner.worker,
                record,
                operation,
                X11GpuOutputStage::Present,
                accepted,
            )
            .await
            {
                Ok(X11OperationResult::Dri3PixmapPresented(request)) => {
                    inner.update_history(task.id, |slot| slot.request = Some(request));
                    Ok(request)
                }
                Ok(other) => Err(GpuError::Unexpected(Box::new(other))),
                Err(error) => Err(error),
            }
        };
        advance(&task.completion, X11GpuOutputStatus::Freeing);
        let cleanup = free_pixmap(inner, record, pixmap).await;
        Ok(X11GpuPresented {
            pixmap,
            present: present?,
            cleanup: cleanup?,
        })
    }

    fn observe_present(
        inner: &GpuInner,
        event: &X11Event,
    ) -> Result<X11GpuPresentEventEffect, X11Error> {
        let Some(observation) = inner.selection.decode_event(event)? else {
            return Ok(X11GpuPresentEventEffect::Unrelated);
        };
        if observation.synthetic {
            return Ok(X11GpuPresentEventEffect::Synthetic);
        }
        let mut effect = X11GpuPresentEventEffect::Untracked;
        let wakers = {
            let mut state = inner.state.borrow_mut();
            for slot in &mut state.histories {
                let Some(pixmap) = slot.pixmap.filter(|_| slot.dispatch_accepted) else {
                    continue;
                };
                if observation.selection != slot.selection {
                    continue;
                }
                let completion = matches!(observation.kind, X11PresentEvent::Complete {
                    kind: X11PresentCompleteKind::Pixmap, serial, .. } if serial == slot.serial);
                let idle = matches!(observation.kind, X11PresentEvent::Idle {
                    serial, pixmap: idle_pixmap, idle_fence: 0 }
                    if serial == slot.serial && idle_pixmap == pixmap.id());
                if !completion && !idle {
                    continue;
                }
                let first = if completion {
                    &mut slot.complete
                } else {
                    &mut slot.idle
                };
                effect = if first.is_some() {
                    slot.duplicates = slot.duplicates.saturating_add(1);
                    X11GpuPresentEventEffect::Duplicate {
                        serial: slot.serial,
                    }
                } else {
                    *first = Some(observation);
                    X11GpuPresentEventEffect::Recorded {
                        serial: slot.serial,
                        completion,
                    }
                };
                break;
            }
            std::mem::take(&mut state.history_wakers)
        };
        inner.wake(wakers);
        Ok(effect)
    }

    /// Attributes every polled event; a worker error or other result is the original failure.
    fn poll_report(
        inner: &GpuInner,
        result: Result<X11OperationResult, X11WorkerError>,
    ) -> Result<X11GpuPresentPollReport, GpuError> {
        let native = match result {
            Ok(X11OperationResult::MessagesPolled(native)) => native,
            Ok(other) => return Err(GpuError::Unexpected(Box::new(other))),
            Err(error) => {
                return Err(GpuError::Native {
                    stage: X11GpuOutputStage::Query,
                    error,
                });
            }
        };
        let events = native
            .messages
            .iter()
            .enumerate()
            .filter_map(|(message_index, message)| match message {
                X11ServerMessage::Event(event) => Some(X11GpuPresentPolledEvent {
                    message_index,
                    effect: observe_present(inner, event),
                }),
                _ => None,
            })
            .collect();
        Ok(X11GpuPresentPollReport { native, events })
    }

    /// Relay waker of a parked poll: it only records readiness, so it is safe on any thread.
    struct PollRelay(AtomicBool);

    impl Wake for PollRelay {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Release);
        }
    }

    /// The accepted PollMessages child of a dropped observer, or its already collected result.
    enum ParkedPoll {
        Pending(X11OperationFuture, Arc<PollRelay>),
        Ready(Result<X11OperationResult, X11WorkerError>),
    }

    enum PollSlot {
        Idle,
        Active,
        Parked(ParkedPoll),
    }

    /// Single present-poll observer state; Parked ready means the worker finished the poll.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum X11GpuPresentPollState {
        Idle,
        Active,
        Parked { ready: bool },
    }

    impl Drop for GpuInner {
        // Unresolved native children of a parked poll or quarantined task are retained forever:
        // forgetting them keeps the worker completion and skips abandonment cancellation.
        fn drop(&mut self) {
            let state = self.state.get_mut();
            if let PollSlot::Parked(ParkedPoll::Pending(child, _)) =
                std::mem::replace(&mut state.poll, PollSlot::Idle)
            {
                std::mem::forget(child);
            }
            for record in state.quarantined.drain(..) {
                std::mem::forget(record.borrow_mut().child.take());
            }
        }
    }

    struct GpuHandle(Rc<GpuInner>);

    impl Drop for GpuHandle {
        fn drop(&mut self) {
            self.0.close();
        }
    }

    /// Caller-context native vector pipeline: MainContext iteration drives the tasks while socket
    /// and Vulkan work runs on workers. Unfinished tasks are bounded; FIFO is the default mode.
    #[derive(Clone)]
    pub struct X11GpuOutput {
        handle: Rc<GpuHandle>,
    }

    impl X11GpuOutput {
        /// Negotiates DRI3/Present for an existing window; bind the result to a context.
        pub async fn prepare_window(
            worker: X11Worker,
            window: X11Window,
        ) -> Result<X11GpuPreparedOutput, GpuError> {
            match query(&worker, X11Operation::PrepareDri3Output(window)).await? {
                X11OperationResult::Dri3OutputPrepared(target) => {
                    Ok(X11GpuPreparedOutput { worker, target })
                }
                other => Err(GpuError::Unexpected(Box::new(other))),
            }
        }

        /// BGRA output for a caller-prepared Complete+Idle selection.
        pub fn new(
            context: MainContext,
            worker: X11Worker,
            selection: X11PresentSelection,
        ) -> Result<Self, GpuError> {
            let queue =
                VectorFrameQueue::new(FrameQueueMode::Fifo).map_err(GpuError::RenderQueue)?;
            Self::with_queue(
                context,
                queue,
                worker,
                selection,
                VulkanDmaBufFormat::Bgra8888,
                None,
            )
        }

        /// Existing render queue, explicit storage order and optional ICC final encoding.
        pub fn with_queue(
            context: MainContext,
            queue: VectorFrameQueue,
            worker: X11Worker,
            selection: X11PresentSelection,
            format: VulkanDmaBufFormat,
            icc: Option<VulkanDmaBufIccOutput>,
        ) -> Result<Self, GpuError> {
            let mask = selection.mask();
            if !mask.contains(X11PresentEventMask::COMPLETE)
                || !mask.contains(X11PresentEventMask::IDLE)
            {
                return Err(GpuError::InvalidSelection);
            }
            let state = GpuState {
                closed: false,
                unfinished: 0,
                next_id: 0,
                mode: FrameQueueMode::Fifo,
                tracking: false,
                last_serial: 0,
                histories: Vec::new(),
                history_wakers: Vec::new(),
                waiting: None,
                claims: Vec::new(),
                tasks: Vec::new(),
                interrupted: Vec::new(),
                quarantined: Vec::new(),
                poll: PollSlot::Idle,
                statistics: X11GpuWaitingStatistics::default(),
            };
            let inner = GpuInner {
                context,
                queue,
                worker,
                selection,
                format,
                icc: RefCell::new(icc),
                state: RefCell::new(state),
            };
            Ok(Self {
                handle: Rc::new(GpuHandle(Rc::new(inner))),
            })
        }

        fn inner(&self) -> &Rc<GpuInner> {
            &self.handle.0
        }

        fn window(&self) -> X11Window {
            self.inner().selection.window()
        }

        /// FIFO rejects a full pipeline; LatestPending keeps one newest waiting scene.
        pub fn configure_queue_mode(&self, mode: FrameQueueMode) {
            self.inner().state.borrow_mut().mode = mode;
        }

        pub fn queue_mode(&self) -> FrameQueueMode {
            self.inner().state.borrow().mode
        }

        /// Keeps a Present history per later submission until taken; histories count against
        /// capacity. Callers own pixmap serials exclusively or late events can alias.
        pub fn enable_present_tracking(&self) {
            self.inner().state.borrow_mut().tracking = true;
        }

        pub fn present_progress(&self, serial: u32) -> Option<X11GpuPresentProgress> {
            let state = self.inner().state.borrow();
            state
                .histories
                .iter()
                .find(|slot| slot.serial == serial)
                .copied()
        }

        /// Waits until the history is finished and Observed or NotSubmitted, then takes it.
        pub async fn wait_present_progress(
            &self,
            serial: u32,
        ) -> Result<X11GpuPresentProgress, GpuError> {
            let inner = self.inner().clone();
            std::future::poll_fn(move |context| {
                if claimed(&inner, |slot| slot.serial == serial) {
                    return Poll::Ready(Err(GpuError::HistoryClaimed));
                }
                if let Some(history) = take_history(&inner, None, |slot| {
                    slot.serial == serial && history_ready(slot)
                }) {
                    return Poll::Ready(Ok(history));
                }
                {
                    let state = inner.state.borrow();
                    if !state.histories.iter().any(|slot| slot.serial == serial) {
                        return Poll::Ready(Err(GpuError::MissingHistory));
                    }
                    if state.closed {
                        return Poll::Ready(Err(GpuError::Closed));
                    }
                }
                inner.register(context);
                Poll::Pending
            })
            .await
        }

        /// Takes a finished Observed or NotSubmitted history, releasing its capacity; a claimed
        /// history is left to its claim.
        pub fn take_present_progress(&self, serial: u32) -> Option<X11GpuPresentProgress> {
            take_history(self.inner(), None, |slot| {
                slot.serial == serial && history_ready(slot)
            })
        }

        /// Takes any finished unclaimed history, including Uncertain ones; serials are not reused.
        pub fn abandon_present_progress(&self, serial: u32) -> Option<X11GpuPresentProgress> {
            take_history(self.inner(), None, |slot| {
                slot.serial == serial && slot.pipeline_finished
            })
        }

        /// Attributes an event from the application's native pump on the selection's connection.
        pub fn observe_present_event(
            &self,
            event: &X11Event,
        ) -> Result<X11GpuPresentEventEffect, X11Error> {
            observe_present(self.inner(), event)
        }

        /// One worker poll of up to maximum messages; every message is returned for routing.
        pub async fn poll_present_events(
            &self,
            maximum: usize,
        ) -> Result<X11GpuPresentPollReport, GpuError> {
            let inner = self.inner().clone();
            let result = query(&inner.worker, X11Operation::PollMessages { maximum }).await?;
            poll_report(&inner, Ok(result))
        }

        /// Claims the existing tracked history of serial; a serial still in the waiting scene is
        /// NotPromoted. While claimed, manual takes and cadence completion refuse that slot.
        pub fn claim_present_history(
            &self,
            serial: u32,
        ) -> Result<X11PresentHistoryClaim, GpuError> {
            let inner = self.inner();
            let mut state = inner.state.borrow_mut();
            let Some(slot) = state.histories.iter().find(|slot| slot.serial == serial) else {
                let waiting = state.waiting.as_ref();
                return Err(if waiting.is_some_and(|job| job.serial == serial) {
                    GpuError::NotPromoted
                } else {
                    GpuError::MissingHistory
                });
            };
            let output_id = slot.output_id;
            if state.claims.contains(&output_id) {
                return Err(GpuError::HistoryClaimed);
            }
            state.claims.push(output_id);
            Ok(X11PresentHistoryClaim {
                inner: Rc::downgrade(inner),
                output_id,
                serial,
                settled: false,
            })
        }

        /// Submits one PollMessages job as the single present-poll observer; a refused admission
        /// returns the original worker error and submits nothing.
        pub fn begin_present_poll(
            &self,
            maximum: usize,
        ) -> Result<X11GpuPresentPollFuture, GpuError> {
            let inner = self.inner();
            if !matches!(inner.state.borrow().poll, PollSlot::Idle) {
                return Err(GpuError::PresentPollBusy);
            }
            let child = inner
                .worker
                .submit(X11Operation::PollMessages { maximum })
                .map_err(|rejection| GpuError::Native {
                    stage: X11GpuOutputStage::Query,
                    error: rejection.error,
                })?;
            inner.state.borrow_mut().poll = PollSlot::Active;
            let relay = Arc::new(PollRelay(AtomicBool::new(false)));
            Ok(X11GpuPresentPollFuture {
                inner: inner.clone(),
                child: Some(ParkedPoll::Pending(child, relay)),
            })
        }

        /// Resumes the exact parked poll child (or its retained result) as the active observer.
        pub fn resume_present_poll(&self) -> Result<X11GpuPresentPollFuture, GpuError> {
            let inner = self.inner();
            let mut state = inner.state.borrow_mut();
            let parked = match std::mem::replace(&mut state.poll, PollSlot::Active) {
                PollSlot::Parked(parked) => parked,
                other => {
                    state.poll = other;
                    return Err(GpuError::NoParkedPresentPoll);
                }
            };
            Ok(X11GpuPresentPollFuture {
                inner: inner.clone(),
                child: Some(parked),
            })
        }

        pub fn present_poll_state(&self) -> X11GpuPresentPollState {
            match &self.inner().state.borrow().poll {
                PollSlot::Idle => X11GpuPresentPollState::Idle,
                PollSlot::Active => X11GpuPresentPollState::Active,
                PollSlot::Parked(ParkedPoll::Ready(_)) => {
                    X11GpuPresentPollState::Parked { ready: true }
                }
                PollSlot::Parked(ParkedPoll::Pending(_, relay)) => X11GpuPresentPollState::Parked {
                    ready: relay.0.load(Ordering::Acquire),
                },
            }
        }

        pub fn waiting_statistics(&self) -> X11GpuWaitingStatistics {
            let state = self.inner().state.borrow();
            X11GpuWaitingStatistics {
                waiting: state.waiting.as_ref().map(|job| X11GpuWaitingScene {
                    output_id: job.id,
                    serial: job.serial,
                    schedule: job.schedule,
                }),
                promoted: state.unfinished,
                ..state.statistics
            }
        }

        /// Tasks whose context task stopped mid-pipeline; each keeps its lease until recovered
        /// or abandoned. Shutdown does not release them.
        pub fn take_interrupted(&self) -> Vec<X11GpuInterruptedTask> {
            let records = std::mem::take(&mut self.inner().state.borrow_mut().interrupted);
            records
                .into_iter()
                .map(|record| X11GpuInterruptedTask {
                    inner: self.inner().clone(),
                    record: Some(record),
                })
                .collect()
        }

        /// Abandoned interrupted tasks whose native work was unresolved; their leases are never
        /// reclaimed (at most MAX_X11_OUTPUT_FRAMES).
        pub fn quarantined(&self) -> usize {
            self.inner().state.borrow().quarantined.len()
        }

        /// Admits a scene with a caller-unique Present serial; tracked and LatestPending outputs
        /// need nonzero strictly increasing serials. A replaced waiting scene ends Superseded.
        pub fn submit(
            &self,
            scene: Arc<VectorScene>,
            serial: u32,
            schedule: X11PresentMscSchedule,
        ) -> Result<X11GpuOutputFuture, GpuError> {
            let inner = self.inner();
            let completion = new_completion();
            let (id, start_now, superseded) = {
                let mut state = inner.state.borrow_mut();
                if state.closed {
                    return Err(GpuError::Closed);
                }
                let latest = state.mode == FrameQueueMode::LatestPending;
                if state.tracking || latest {
                    if serial == 0 || serial <= state.last_serial {
                        return Err(GpuError::PresentSerialOrder);
                    }
                }
                let capacity = state.has_capacity() && state.waiting.is_none();
                if !capacity && !latest {
                    return Err(GpuError::Backpressure);
                }
                if state.tracking || latest {
                    state.last_serial = serial;
                }
                state.next_id += 1;
                let id = state.next_id;
                let job = PendingScene {
                    id,
                    scene,
                    serial,
                    schedule,
                    completion: completion.clone(),
                };
                if capacity {
                    (id, Some(job), None)
                } else {
                    bump(&mut state.statistics.entered_waiting);
                    let superseded = state.waiting.replace(job);
                    if superseded.is_some() {
                        bump(&mut state.statistics.superseded);
                    }
                    (id, None, superseded)
                }
            };
            if let Some(job) = superseded {
                finish(&job.completion, Err(GpuError::Superseded));
            }
            if let Some(job) = start_now {
                start(inner, job);
            }
            Ok(X11GpuOutputFuture {
                id,
                completion,
                inner: Rc::downgrade(inner),
            })
        }

        /// Closes admission and ends a waiting scene; started tasks still finish and free pixmaps.
        pub fn request_shutdown(&self) {
            self.inner().close();
        }

        pub fn is_closed(&self) -> bool {
            self.inner().closed()
        }

        pub fn unfinished(&self) -> usize {
            self.inner().state.borrow().unfinished
        }

        fn is_idle(&self) -> bool {
            let state = self.inner().state.borrow();
            state.unfinished == 0 && state.waiting.is_none() && state.histories.is_empty()
        }
    }

    /// Once-only observer; Drop cancels a scene the context has not started.
    pub struct X11GpuOutputFuture {
        id: u64,
        completion: GpuCompletion,
        inner: Weak<GpuInner>,
    }

    impl X11GpuOutputFuture {
        /// Local identity, unrelated to the Present serial or wire sequence.
        pub const fn id(&self) -> u64 {
            self.id
        }

        pub fn status(&self) -> X11GpuOutputStatus {
            lock(&self.completion).status
        }

        /// Cancels this scene's context task; a task holding native work becomes interrupted
        /// (see take_interrupted) and this future ends Interrupted. False when no task runs.
        pub fn interrupt(&self) -> bool {
            let Some(inner) = self.inner.upgrade() else {
                return false;
            };
            let task = inner
                .state
                .borrow()
                .tasks
                .iter()
                .find(|(id, _)| *id == self.id)
                .map(|(_, task)| *task);
            task.is_some_and(|task| inner.context.cancel(task))
        }

        /// Cancels a waiting or not yet started scene; started tasks keep running.
        pub fn cancel(&self) -> bool {
            if let Some(inner) = self.inner.upgrade() {
                let mut state = inner.state.borrow_mut();
                if state.waiting.as_ref().is_some_and(|job| job.id == self.id) {
                    state.waiting = None;
                    bump(&mut state.statistics.cancelled_waiting);
                }
            }
            cancel_queued(&self.completion, Err(GpuError::Cancelled))
        }
    }

    impl Future for X11GpuOutputFuture {
        type Output = GpuResult;

        fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
            poll_completion(&self.completion, context)
                .map(|result| result.unwrap_or(Err(GpuError::AlreadyTaken)))
        }
    }

    impl Drop for X11GpuOutputFuture {
        fn drop(&mut self) {
            self.cancel();
        }
    }

    /// Weak claim resolving with its finished Observed/NotSubmitted history (winning over closure
    /// while the output exists; Closed once it is gone). Drop releases the claim.
    pub struct X11PresentHistoryClaim {
        inner: Weak<GpuInner>,
        output_id: u64,
        serial: u32,
        settled: bool,
    }

    impl X11PresentHistoryClaim {
        pub fn serial(&self) -> u32 {
            self.serial
        }

        pub fn output_id(&self) -> u64 {
            self.output_id
        }
    }

    impl Future for X11PresentHistoryClaim {
        type Output = Result<X11GpuPresentProgress, GpuError>;

        fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
            if self.settled {
                return Poll::Ready(Err(GpuError::AlreadyTaken));
            }
            let Some(inner) = self.inner.upgrade() else {
                self.settled = true;
                return Poll::Ready(Err(GpuError::Closed));
            };
            let id = self.output_id;
            let taken = take_history(&inner, Some(id), |slot| {
                slot.output_id == id && history_ready(slot)
            });
            let result = match taken {
                Some(history) => Ok(history),
                None if inner.closed() => Err(GpuError::Closed),
                None => {
                    inner.register(context);
                    return Poll::Pending;
                }
            };
            self.settled = true;
            inner.state.borrow_mut().claims.retain(|claim| *claim != id);
            Poll::Ready(result)
        }
    }

    impl Drop for X11PresentHistoryClaim {
        fn drop(&mut self) {
            if let Some(inner) = self.inner.upgrade() {
                let id = self.output_id;
                inner.state.borrow_mut().claims.retain(|claim| *claim != id);
            }
        }
    }

    /// Single present-poll observer; dropped unfinished, it parks the exact child (polled once
    /// with a relay waker) for resume_present_poll. Repolled after its result: AlreadyTaken.
    pub struct X11GpuPresentPollFuture {
        inner: Rc<GpuInner>,
        child: Option<ParkedPoll>,
    }

    impl Future for X11GpuPresentPollFuture {
        type Output = Result<X11GpuPresentPollReport, GpuError>;

        fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
            let result = match self.child.as_mut() {
                None => return Poll::Ready(Err(GpuError::AlreadyTaken)),
                Some(ParkedPoll::Pending(child, _)) => {
                    std::task::ready!(Pin::new(child).poll(context))
                }
                Some(ParkedPoll::Ready(_)) => match self.child.take() {
                    Some(ParkedPoll::Ready(result)) => result,
                    _ => return Poll::Ready(Err(GpuError::AlreadyTaken)),
                },
            };
            self.child = None;
            self.inner.state.borrow_mut().poll = PollSlot::Idle;
            Poll::Ready(poll_report(&self.inner, result))
        }
    }

    impl Drop for X11GpuPresentPollFuture {
        fn drop(&mut self) {
            let parked = match self.child.take() {
                None => return,
                Some(ParkedPoll::Pending(mut child, relay)) => {
                    let waker = Waker::from(relay.clone());
                    match Pin::new(&mut child).poll(&mut Context::from_waker(&waker)) {
                        Poll::Ready(result) => ParkedPoll::Ready(result),
                        Poll::Pending => ParkedPoll::Pending(child, relay),
                    }
                }
                Some(ready) => ready,
            };
            self.inner.state.borrow_mut().poll = PollSlot::Parked(parked);
        }
    }

    /// Original result of an interrupted task's retained child, or its operation that never
    /// reached the worker (returned unexecuted; an Import operation owns the exported frame).
    #[derive(Debug)]
    pub enum X11GpuRecoveredChild {
        Render(Result<VulkanDmaBufFrame, VectorQueueError>),
        Native {
            stage: X11GpuOutputStage,
            result: Result<X11OperationResult, X11WorkerError>,
        },
        Unsubmitted {
            stage: X11GpuOutputStage,
            operation: X11Operation,
        },
    }

    /// Direct recovery of one interrupted task: the scene, the retained child's original result,
    /// the imported pixmap if any and the result of freeing it when it was still held.
    #[derive(Debug)]
    pub struct X11GpuRecovery {
        pub output_id: u64,
        pub serial: u32,
        pub schedule: X11PresentMscSchedule,
        pub scene: Arc<VectorScene>,
        pub child: Option<X11GpuRecoveredChild>,
        pub pixmap: Option<X11Dri3Pixmap>,
        pub cleanup: Option<Result<X11Request, GpuError>>,
    }

    /// Interrupted task with lease, scene and native work: recover awaits the child, frees a held
    /// pixmap, releases the lease; abandon/Drop quarantine it for good if work is unresolved.
    pub struct X11GpuInterruptedTask {
        inner: Rc<GpuInner>,
        record: Option<SharedRecord>,
    }

    impl fmt::Debug for X11GpuInterruptedTask {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter
                .debug_struct("X11GpuInterruptedTask")
                .field("output_id", &self.output_id())
                .field("stage", &self.stage())
                .finish_non_exhaustive()
        }
    }

    impl X11GpuInterruptedTask {
        fn record(&self) -> std::cell::Ref<'_, TaskRecord> {
            self.record.as_ref().expect("held record").borrow()
        }

        pub fn output_id(&self) -> u64 {
            self.record().id
        }

        pub fn serial(&self) -> u32 {
            self.record().serial
        }

        pub fn scene(&self) -> Arc<VectorScene> {
            self.record().scene.clone()
        }

        pub fn pixmap(&self) -> Option<X11Dri3Pixmap> {
            self.record().pixmap.filter(|_| !self.record().freed)
        }

        /// Stage of the retained child or unsubmitted operation; Cleanup for a held pixmap only.
        pub fn stage(&self) -> X11GpuOutputStage {
            let record = self.record();
            match (&record.child, &record.unsubmitted) {
                (Some(AcceptedChild::Render(_)), _) => X11GpuOutputStage::Render,
                (Some(AcceptedChild::Native { stage, .. }), _) | (None, Some((stage, _))) => *stage,
                (None, None) => X11GpuOutputStage::Cleanup,
            }
        }

        pub async fn recover(mut self) -> X11GpuRecovery {
            let shared = self.record.take().expect("held record");
            // An unsubmitted FreePixmap is redone below by the held-pixmap cleanup.
            let child = match shared.borrow_mut().unsubmitted.take() {
                Some((stage, operation)) if stage != X11GpuOutputStage::Cleanup => {
                    Some(X11GpuRecoveredChild::Unsubmitted { stage, operation })
                }
                _ => None,
            };
            let stage = match &shared.borrow().child {
                Some(AcceptedChild::Render(_)) => Some(None),
                Some(AcceptedChild::Native { stage, .. }) => Some(Some(*stage)),
                None => None,
            };
            let child = match stage {
                Some(None) => Some(X11GpuRecoveredChild::Render(await_render(&shared).await)),
                Some(Some(stage)) => {
                    let result = await_native(&shared).await;
                    let mut record = shared.borrow_mut();
                    match &result {
                        Ok(X11OperationResult::Dri3FrameImported(pixmap)) => {
                            record.pixmap = Some(*pixmap);
                        }
                        Ok(X11OperationResult::Dri3PixmapFreed(_)) => record.freed = true,
                        _ => {}
                    }
                    Some(X11GpuRecoveredChild::Native { stage, result })
                }
                None => child,
            };
            let held = {
                let record = shared.borrow();
                record.pixmap.filter(|_| !record.freed)
            };
            let cleanup = match held {
                Some(pixmap) => Some(free_pixmap(&self.inner, Some(&*shared), pixmap).await),
                None => None,
            };
            let record = shared.borrow();
            release_lease(&self.inner, record.id);
            X11GpuRecovery {
                output_id: record.id,
                serial: record.serial,
                schedule: record.schedule,
                scene: record.scene.clone(),
                child,
                pixmap: record.pixmap,
                cleanup,
            }
        }

        /// Whether the retained child is still queued or running, or a pixmap is unfreed.
        pub fn unresolved(&self) -> bool {
            self.record().unresolved()
        }

        /// Returns true when unresolved native work quarantined the task permanently.
        pub fn abandon(mut self) -> bool {
            self.settle()
        }

        fn settle(&mut self) -> bool {
            let Some(record) = self.record.take() else {
                return false;
            };
            let unresolved = record.borrow().unresolved();
            if unresolved {
                self.inner.state.borrow_mut().quarantined.push(record);
            } else {
                let id = record.borrow().id;
                drop(record);
                release_lease(&self.inner, id);
            }
            unresolved
        }
    }

    impl Drop for X11GpuInterruptedTask {
        fn drop(&mut self) {
            self.settle();
        }
    }

    /// A refused prepared binding: the error and the original qualified setup, whose target
    /// and worker stay usable for a retry.
    #[derive(Debug)]
    pub struct X11GpuBindRefusal {
        pub error: GpuError,
        pub prepared: X11GpuPreparedOutput,
    }

    /// A refused or failed screen-profile reread with the caller's subscription and event.
    #[derive(Debug)]
    pub struct X11IccChangeRefusal {
        pub error: GpuError,
        pub subscription: X11ScreenIccSubscription,
        pub event: X11Event,
    }

    /// Consuming ICC discovery refused at worker admission: the original worker error, the exact
    /// rejected operation and the complete prepared setup.
    #[derive(Debug)]
    pub struct X11PreparedIccRefusal {
        pub error: X11WorkerError,
        pub operation: X11Operation,
        pub prepared: X11GpuPreparedOutput,
    }

    /// Discovery outcome with the prepared setup transferred back: a native worker error (the
    /// child's own, including Cancelled) or an unexpected result stays original.
    #[derive(Debug)]
    pub struct X11PreparedIccDiscovery {
        pub prepared: X11GpuPreparedOutput,
        pub result: Result<X11ScreenIccState, GpuError>,
    }

    /// Once-owned root ICC discovery on the setup's worker; cancel stops only a queued read. Drop
    /// loses the setup and cancels a queued read (no rollback); await it to recover the setup.
    pub struct X11PreparedIccFuture {
        prepared: Option<X11GpuPreparedOutput>,
        child: X11OperationFuture,
    }

    impl X11PreparedIccFuture {
        pub fn status(&self) -> X11OperationStatus {
            self.child.status()
        }

        pub fn cancel(&self) -> bool {
            self.child.cancel()
        }
    }

    impl Future for X11PreparedIccFuture {
        type Output = Result<X11PreparedIccDiscovery, GpuError>;

        fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
            if self.prepared.is_none() {
                return Poll::Ready(Err(GpuError::AlreadyTaken));
            }
            let result = std::task::ready!(Pin::new(&mut self.child).poll(context));
            let result = match result {
                Ok(X11OperationResult::ScreenIccProfileRead(state)) => Ok(state),
                Ok(other) => Err(GpuError::Unexpected(Box::new(other))),
                Err(error) => Err(GpuError::Native {
                    stage: X11GpuOutputStage::Query,
                    error,
                }),
            };
            let prepared = self.prepared.take().expect("held prepared setup");
            Poll::Ready(Ok(X11PreparedIccDiscovery { prepared, result }))
        }
    }

    /// Ordered worker stages of one profile change: observe the event, read, observe again.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum X11IccChangeStage {
        ObserveBefore,
        Read,
        ObserveAfter,
    }

    /// Completed stage evidence: each observation's original qualification and the discovery.
    #[derive(Debug, Default)]
    pub struct X11IccChangeEvidence {
        pub before: Option<bool>,
        pub discovery: Option<X11ScreenIccState>,
        pub after: Option<bool>,
    }

    /// A qualified profile change: observed before and after the read on the live subscription.
    #[derive(Debug)]
    pub struct X11IccChange {
        pub subscription: X11ScreenIccSubscription,
        pub event: X11Event,
        pub state: X11ScreenIccState,
    }

    /// Failed or cancelled change, never replayed: ending stage, original error (or Cancelled),
    /// subscription, event and completed evidence; the prepared setup is never consumed.
    #[derive(Debug)]
    pub struct X11IccChangeRecovery {
        pub stage: X11IccChangeStage,
        pub error: GpuError,
        pub subscription: X11ScreenIccSubscription,
        pub event: X11Event,
        pub evidence: X11IccChangeEvidence,
    }

    /// Once-only staged change; a refused submission ends it. cancel stops a queued stage, else
    /// collects the accepted one and suppresses the rest. Drop cancels only a queued stage.
    pub struct X11IccChangeFuture {
        worker: X11Worker,
        subscription: X11ScreenIccSubscription,
        event: X11Event,
        stage: X11IccChangeStage,
        child: Option<X11OperationFuture>,
        evidence: X11IccChangeEvidence,
        cancel: bool,
        done: bool,
    }

    impl X11IccChangeFuture {
        pub fn stage(&self) -> X11IccChangeStage {
            self.stage
        }

        /// Returns true when a queued stage was cancelled; otherwise the remainder after the
        /// running stage is suppressed.
        pub fn cancel(&mut self) -> bool {
            self.cancel = true;
            self.child.as_ref().is_some_and(X11OperationFuture::cancel)
        }

        fn operation(&self) -> X11Operation {
            match self.stage {
                X11IccChangeStage::Read => X11Operation::ReadScreenIccProfile,
                _ => X11Operation::ObserveScreenIccEvent {
                    subscription: self.subscription,
                    event: self.event.clone(),
                },
            }
        }

        fn fail(&mut self, error: GpuError) -> X11IccChangeRecovery {
            self.done = true;
            X11IccChangeRecovery {
                stage: self.stage,
                error,
                subscription: self.subscription,
                event: self.event.clone(),
                evidence: std::mem::take(&mut self.evidence),
            }
        }

        // Records one completed stage; Err ends the change with that stage's failure.
        fn record(
            &mut self,
            result: Result<X11OperationResult, X11WorkerError>,
        ) -> Result<(), GpuError> {
            let cancelled = self.cancel && matches!(result, Err(X11WorkerError::Cancelled));
            match (self.stage, result) {
                (_, Err(_)) if cancelled => Err(GpuError::Cancelled),
                (_, Err(error)) => Err(GpuError::Native {
                    stage: X11GpuOutputStage::Query,
                    error,
                }),
                (X11IccChangeStage::Read, Ok(X11OperationResult::ScreenIccProfileRead(state))) => {
                    self.evidence.discovery = Some(state);
                    Ok(())
                }
                (stage, Ok(X11OperationResult::ScreenIccEventObserved(qualified)))
                    if stage != X11IccChangeStage::Read =>
                {
                    if stage == X11IccChangeStage::ObserveBefore {
                        self.evidence.before = Some(qualified);
                    } else {
                        self.evidence.after = Some(qualified);
                    }
                    if qualified {
                        Ok(())
                    } else {
                        Err(GpuError::Unqualified)
                    }
                }
                (_, Ok(other)) => Err(GpuError::Unexpected(Box::new(other))),
            }
        }
    }

    impl fmt::Debug for X11IccChangeFuture {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter
                .debug_struct("X11IccChangeFuture")
                .field("stage", &self.stage)
                .field("evidence", &self.evidence)
                .finish_non_exhaustive()
        }
    }

    impl Future for X11IccChangeFuture {
        type Output = Result<X11IccChange, X11IccChangeRecovery>;

        fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
            loop {
                if self.done {
                    return Poll::Ready(Err(self.fail(GpuError::AlreadyTaken)));
                }
                let Some(child) = self.child.as_mut() else {
                    return Poll::Ready(Err(self.fail(GpuError::AlreadyTaken)));
                };
                let result = std::task::ready!(Pin::new(child).poll(context));
                self.child = None;
                if let Err(error) = self.record(result) {
                    return Poll::Ready(Err(self.fail(error)));
                }
                let next = match self.stage {
                    X11IccChangeStage::ObserveBefore => X11IccChangeStage::Read,
                    X11IccChangeStage::Read => X11IccChangeStage::ObserveAfter,
                    X11IccChangeStage::ObserveAfter => {
                        self.done = true;
                        let state = self.evidence.discovery.take().expect("read stage result");
                        return Poll::Ready(Ok(X11IccChange {
                            subscription: self.subscription,
                            event: self.event.clone(),
                            state,
                        }));
                    }
                };
                if self.cancel {
                    return Poll::Ready(Err(self.fail(GpuError::Cancelled)));
                }
                self.stage = next;
                match self.worker.submit(self.operation()) {
                    Ok(child) => self.child = Some(child),
                    Err(rejection) => {
                        let error = GpuError::Native {
                            stage: X11GpuOutputStage::Query,
                            error: rejection.error,
                        };
                        return Poll::Ready(Err(self.fail(error)));
                    }
                }
            }
        }
    }

    /// Qualified DRI3/Present target on its worker, not yet bound to a context.
    pub struct X11GpuPreparedOutput {
        worker: X11Worker,
        target: X11Dri3OutputTarget,
    }

    impl fmt::Debug for X11GpuPreparedOutput {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter
                .debug_struct("X11GpuPreparedOutput")
                .field("target", &self.target)
                .finish()
        }
    }

    impl X11GpuPreparedOutput {
        pub fn target(&self) -> X11Dri3OutputTarget {
            self.target
        }

        /// Starts a FIFO vector queue with Present tracking on the caller's context; a refusal
        /// returns this prepared setup for a retry.
        pub fn bind(self, context: MainContext) -> Result<X11GpuOutput, X11GpuBindRefusal> {
            self.bind_with_policy(context, None)
        }

        /// The caller keeps its profile policy; a refusal returns this prepared setup.
        pub fn bind_with_icc(
            self,
            context: MainContext,
            output: &VulkanDmaBufIccOutput,
        ) -> Result<X11GpuOutput, X11GpuBindRefusal> {
            self.bind_with_policy(context, Some(output.clone()))
        }

        fn bind_with_policy(
            self,
            context: MainContext,
            icc: Option<VulkanDmaBufIccOutput>,
        ) -> Result<X11GpuOutput, X11GpuBindRefusal> {
            let queue = match VectorFrameQueue::new(FrameQueueMode::Fifo) {
                Ok(queue) => queue,
                Err(error) => return Err(self.refuse(GpuError::RenderQueue(error))),
            };
            let (selection, format) = (self.target.selection(), self.target.format());
            let worker = self.worker.clone();
            match X11GpuOutput::with_queue(context, queue, worker, selection, format, icc) {
                Ok(output) => {
                    output.enable_present_tracking();
                    Ok(output)
                }
                Err(error) => Err(self.refuse(error)),
            }
        }

        fn refuse(self, error: GpuError) -> X11GpuBindRefusal {
            X11GpuBindRefusal {
                error,
                prepared: self,
            }
        }

        /// Binds with a tracker binding's scale and profile; later submissions must still match it.
        pub fn bind_to_monitor(
            self,
            context: MainContext,
            tracker: &X11OutputTracker,
            binding: &X11OutputBinding,
        ) -> Result<X11GpuMonitorOutput, GpuError> {
            if !tracker.binding_is_current(binding)
                || !binding.belongs_to_window(self.target.window())
            {
                return Err(GpuError::StaleBinding);
            }
            let icc = binding
                .profile
                .as_ref()
                .map(VulkanDmaBufIccOutput::new)
                .transpose();
            let output = self
                .bind_with_policy(context, icc.map_err(GpuError::Packing)?)
                .map_err(|refusal| refusal.error)?;
            Ok(X11GpuMonitorOutput {
                output,
                binding: binding.clone(),
            })
        }

        /// Consumes the setup to submit selected-root ICC discovery on its own retained worker
        /// without waiting for capacity; a refused admission returns everything unchanged.
        pub fn discover_screen_icc(self) -> Result<X11PreparedIccFuture, X11PreparedIccRefusal> {
            match self.worker.submit(X11Operation::ReadScreenIccProfile) {
                Ok(child) => Ok(X11PreparedIccFuture {
                    prepared: Some(self),
                    child,
                }),
                Err(rejection) => Err(X11PreparedIccRefusal {
                    error: rejection.error,
                    operation: rejection.operation,
                    prepared: self,
                }),
            }
        }

        /// Staged change after reread_screen_icc's event checks; refusals before any job or at
        /// first-stage admission return subscription and event. The setup stays with the caller.
        pub fn begin_icc_change(
            &self,
            subscription: X11ScreenIccSubscription,
            event: X11Event,
        ) -> Result<X11IccChangeFuture, X11IccChangeRefusal> {
            if !names_profile(subscription, &event) {
                return Err(X11IccChangeRefusal {
                    error: GpuError::Unqualified,
                    subscription,
                    event,
                });
            }
            let mut change = X11IccChangeFuture {
                worker: self.worker.clone(),
                subscription,
                event,
                stage: X11IccChangeStage::ObserveBefore,
                child: None,
                evidence: X11IccChangeEvidence::default(),
                cancel: false,
                done: false,
            };
            match self.worker.submit(change.operation()) {
                Ok(child) => {
                    change.child = Some(child);
                    Ok(change)
                }
                Err(rejection) => Err(X11IccChangeRefusal {
                    error: GpuError::Native {
                        stage: X11GpuOutputStage::Query,
                        error: rejection.error,
                    },
                    subscription,
                    event: change.event.clone(),
                }),
            }
        }

        /// Reads the selected root's ICC property on this worker.
        pub async fn read_screen_icc(&self) -> Result<X11ScreenIccState, GpuError> {
            match query(&self.worker, X11Operation::ReadScreenIccProfile).await? {
                X11OperationResult::ScreenIccProfileRead(state) => Ok(state),
                other => Err(GpuError::Unexpected(Box::new(other))),
            }
        }

        /// Rereads after a root profile PropertyNotify, refusing other events before any job; the
        /// worker qualifies it around the read. Refusals return the subscription and event.
        pub async fn reread_screen_icc(
            &self,
            subscription: X11ScreenIccSubscription,
            event: X11Event,
        ) -> Result<X11ScreenIccState, X11IccChangeRefusal> {
            let refuse = |error, event| X11IccChangeRefusal {
                error,
                subscription,
                event,
            };
            if !names_profile(subscription, &event) {
                return Err(refuse(GpuError::Unqualified, event));
            }
            let read = async {
                self.observe_icc_event(subscription, &event).await?;
                let state = self.read_screen_icc().await?;
                self.observe_icc_event(subscription, &event).await?;
                Ok(state)
            };
            match read.await {
                Ok(state) => Ok(state),
                Err(error) => Err(refuse(error, event)),
            }
        }

        async fn observe_icc_event(
            &self,
            subscription: X11ScreenIccSubscription,
            event: &X11Event,
        ) -> Result<(), GpuError> {
            let operation = X11Operation::ObserveScreenIccEvent {
                subscription,
                event: event.clone(),
            };
            match query(&self.worker, operation).await? {
                X11OperationResult::ScreenIccEventObserved(true) => Ok(()),
                X11OperationResult::ScreenIccEventObserved(false) => Err(GpuError::Unqualified),
                other => Err(GpuError::Unexpected(Box::new(other))),
            }
        }

        /// Binds with the GPU final-pass encoding of a parsed discovered profile; other states and
        /// packing failures refuse and return this setup. The discovery stays borrowed.
        pub fn bind_with_screen_icc(
            self,
            context: MainContext,
            discovery: &X11ScreenIccState,
        ) -> Result<X11GpuOutput, X11GpuBindRefusal> {
            let X11ScreenIccState::Parsed(profile) = discovery else {
                return Err(self.refuse(GpuError::Unqualified));
            };
            match VulkanDmaBufIccOutput::new(profile) {
                Ok(icc) => self.bind_with_policy(context, Some(icc)),
                Err(error) => Err(self.refuse(GpuError::Packing(error))),
            }
        }
    }

    /// A genuine PropertyNotify for the subscription's root and profile atom.
    fn names_profile(subscription: X11ScreenIccSubscription, event: &X11Event) -> bool {
        !event.synthetic
            && matches!(
                event.kind,
                X11EventKind::PropertyChanged { window, atom, .. }
                    if window == subscription.root().id() && atom == subscription.atom().id()
            )
    }

    /// GPU output pinned to one tracked monitor's scale and profile.
    pub struct X11GpuMonitorOutput {
        output: X11GpuOutput,
        binding: X11OutputBinding,
    }

    impl X11GpuMonitorOutput {
        pub fn binding(&self) -> &X11OutputBinding {
            &self.binding
        }

        pub fn output(&self) -> &X11GpuOutput {
            &self.output
        }

        pub fn into_parts(self) -> (X11GpuOutput, X11OutputBinding) {
            (self.output, self.binding)
        }

        pub fn submit(
            &self,
            tracker: &X11OutputTracker,
            scene: LogicalVectorScene,
            serial: u32,
            schedule: X11PresentMscSchedule,
        ) -> Result<X11GpuOutputFuture, GpuError> {
            if !tracker.binding_is_current(&self.binding) {
                return Err(GpuError::StaleBinding);
            }
            if scene.scale != self.binding.settings.scale
                || scene.scene.output_profile() != self.binding.settings.profile
            {
                return Err(GpuError::SettingsMismatch);
            }
            self.output.submit(Arc::new(scene.scene), serial, schedule)
        }

        /// Adopts a current binding of this connection; a changed scale, profile or bounds
        /// waits for an idle pipeline, and a new profile is repacked for the final pass.
        pub fn rebind(
            &mut self,
            tracker: &X11OutputTracker,
            binding: &X11OutputBinding,
        ) -> Result<(), GpuError> {
            if !tracker.binding_is_current(binding)
                || !binding.belongs_to_window(self.output.window())
            {
                return Err(GpuError::StaleBinding);
            }
            if self.output.is_closed() {
                return Err(GpuError::Closed);
            }
            let same_profile = match (&self.binding.profile, &binding.profile) {
                (None, None) => true,
                (Some(old), Some(new)) => Arc::ptr_eq(old, new),
                _ => false,
            };
            let same = same_profile
                && self.binding.settings == binding.settings
                && self.binding.bounds == binding.bounds;
            if !same && !self.output.is_idle() {
                return Err(GpuError::NotIdle);
            }
            if !same_profile {
                let icc = binding
                    .profile
                    .as_ref()
                    .map(VulkanDmaBufIccOutput::new)
                    .transpose();
                *self.output.inner().icc.borrow_mut() = icc.map_err(GpuError::Packing)?;
            }
            self.binding = binding.clone();
            Ok(())
        }
    }

    /// Accepted paced submission; neither the association nor matching events prove display.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct X11GpuCadenceAssociation {
        pub opportunity: FrameOpportunity,
        pub output_id: u64,
        pub serial: u32,
        pub selection: X11PresentSelection,
        pub schedule: X11PresentMscSchedule,
    }

    #[derive(Debug)]
    pub struct X11GpuCadenceCompletion {
        pub pacing: FrameCompletionReport,
        /// Absent for an opportunity that was never submitted.
        pub association: Option<X11GpuCadenceAssociation>,
        pub history: Option<X11GpuPresentProgress>,
    }

    /// One-opportunity caller-clock adapter over a tracked GPU output; callers drive the context
    /// and the Present event pump. No timers or calibration.
    pub struct X11GpuCadence {
        output: X11GpuOutput,
        pacer: FramePacer,
        association: Option<X11GpuCadenceAssociation>,
    }

    impl X11GpuCadence {
        pub fn new(
            output: &X11GpuOutput,
            config: FramePacingConfig,
            anchor_ns: u64,
        ) -> Result<Self, GpuError> {
            let pacer = FramePacer::new(config, anchor_ns).map_err(GpuError::Pacing)?;
            output.enable_present_tracking();
            Ok(Self {
                output: output.clone(),
                pacer,
                association: None,
            })
        }

        pub fn request(&mut self, now_ns: u64) -> Result<PacingDecision, GpuError> {
            self.pacer.request(now_ns).map_err(GpuError::Pacing)
        }

        pub fn outstanding(&self) -> Option<FrameOpportunity> {
            self.pacer.outstanding()
        }

        pub fn association(&self) -> Option<X11GpuCadenceAssociation> {
            self.association
        }

        pub fn metrics(&self) -> FramePacingMetrics {
            self.pacer.metrics()
        }

        /// Submits the outstanding opportunity's scene; at most one submission per opportunity.
        pub fn submit(
            &mut self,
            opportunity: FrameOpportunity,
            scene: Arc<VectorScene>,
            serial: u32,
            schedule: X11PresentMscSchedule,
        ) -> Result<X11GpuOutputFuture, GpuError> {
            if self.pacer.outstanding() != Some(opportunity) {
                return Err(GpuError::UnknownOpportunity);
            }
            if self.association.is_some() {
                return Err(GpuError::AlreadySubmitted);
            }
            let future = self.output.submit(scene, serial, schedule)?;
            let selection = self.output.inner().selection;
            let output_id = future.id();
            self.association = Some(X11GpuCadenceAssociation {
                opportunity,
                output_id,
                serial,
                selection,
                schedule,
            });
            Ok(future)
        }

        /// Completes the opportunity and takes its finished Observed history.
        pub fn finish_observed(
            &mut self,
            completed_ns: u64,
            feedback: FrameFeedback,
        ) -> Result<X11GpuCadenceCompletion, GpuError> {
            self.finish_history(completed_ns, feedback, X11GpuPresentState::Observed)
        }

        /// Completes the opportunity as Dropped and takes its finished NotSubmitted history.
        pub fn finish_not_submitted(
            &mut self,
            completed_ns: u64,
        ) -> Result<X11GpuCadenceCompletion, GpuError> {
            self.finish_history(
                completed_ns,
                FrameFeedback::Dropped,
                X11GpuPresentState::NotSubmitted,
            )
        }

        fn finish_history(
            &mut self,
            completed_ns: u64,
            feedback: FrameFeedback,
            expected: X11GpuPresentState,
        ) -> Result<X11GpuCadenceCompletion, GpuError> {
            let association = self.association.ok_or(GpuError::NoSubmission)?;
            let matches = |slot: &X11GpuPresentProgress| slot.output_id == association.output_id;
            let history = self
                .output
                .inner()
                .state
                .borrow()
                .histories
                .iter()
                .find(|slot| matches(slot))
                .copied();
            let history = history.ok_or(GpuError::MissingHistory)?;
            if claimed(self.output.inner(), matches) {
                return Err(GpuError::HistoryClaimed);
            }
            if !history.pipeline_finished || history.state() != expected {
                return Err(GpuError::HistoryPending);
            }
            let pacing = self
                .pacer
                .complete(association.opportunity.id, completed_ns, feedback)
                .map_err(GpuError::Pacing)?;
            let history = take_history(self.output.inner(), None, matches);
            self.association = None;
            Ok(X11GpuCadenceCompletion {
                pacing,
                association: Some(association),
                history,
            })
        }

        /// Releases the opportunity as Dropped, taking a finished history if one exists.
        /// Never cancels work or frees images.
        pub fn abandon(&mut self, completed_ns: u64) -> Result<X11GpuCadenceCompletion, GpuError> {
            let opportunity = self
                .pacer
                .outstanding()
                .ok_or(GpuError::UnknownOpportunity)?;
            let held = self.association.is_some_and(|association| {
                claimed(self.output.inner(), |slot| {
                    slot.output_id == association.output_id
                })
            });
            if held {
                return Err(GpuError::HistoryClaimed);
            }
            let pacing = self
                .pacer
                .complete(opportunity.id, completed_ns, FrameFeedback::Dropped)
                .map_err(GpuError::Pacing)?;
            let association = self.association.take();
            let history = association.and_then(|association| {
                take_history(self.output.inner(), None, |slot| {
                    slot.output_id == association.output_id && slot.pipeline_finished
                })
            });
            Ok(X11GpuCadenceCompletion {
                pacing,
                association,
                history,
            })
        }

        /// Starts a new caller-clock timeline after the current opportunity was completed.
        pub fn reset(&mut self, anchor_ns: u64) -> Result<(), GpuError> {
            if self.pacer.outstanding().is_some() || self.association.is_some() {
                return Err(GpuError::OutstandingOpportunity);
            }
            self.pacer.reset(anchor_ns).map_err(GpuError::Pacing)?;
            Ok(())
        }
    }
}
