//! Module: hex_toolkit.presentation_worker
//! Purpose: Keep explicit native Vulkan presentation operations on one owned worker.
//! Created: 2026-10-05
//! Architecture: A caller factory creates the native presenter on one persistent worker.
//! Three unfinished requests permit three GPU flights; controls are FIFO retirement
//! barriers. Automatic native timing adapts render lead, with FIFO fallback.
//! Futures cancel queued work; accepted Close survives observer drop. Shutdown detaches.

use crate::color::RgbProfile;
use crate::frame_pacing::{
    AdaptiveFramePacer, AdaptivePacingConfig, DisplayFramePlan, DisplayPacingFeedback,
    FramePacingError, NANOSECONDS_PER_SECOND,
};
use crate::frame_queue::{FrameQueueMode, FrameStatus};
use crate::geometry::PixelDimensions;
use crate::surface::RgbaPixel;
use crate::vector_queue::{SchedulingFault, register_waker, retire_waker, waker_hook};
use crate::vector_render::VectorScene;
use crate::vulkan::presentation::{
    MAX_PENDING_PRESENTATION_TIMINGS, NATIVE_VECTOR_FRAME_SLOTS, NativeIccOutputInfo,
    NativePresentDeadline, NativePresentationRefreshCycle, NativePresentationTimingBatch,
    NativePresentationTimingCloseReport, NativePresentationTimingLifetime,
    NativePresentationTimingMatch, NativePresentationTimingPending, NativeVectorPresentReport,
    NativeVectorTicket, PresentReport, PresentationCompositeAlpha, PresentationDevice,
    PresentationDisplayPlane, PresentationError, PresentationState, PresentationSurfaceKind,
    PresentationTimingCapability, PresentationTransform, VulkanPresenter,
};
use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::task::{Context, Poll, Waker};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Maximum accepted queued plus executing native requests; not GPU frame slots.
pub const MAX_PRESENTATION_REQUESTS: usize = NATIVE_VECTOR_FRAME_SLOTS;
/// Maximum passive wait between native completion polls; queue/shutdown wakes early.
pub const PRESENTATION_COMPLETION_POLL_INTERVAL: Duration = Duration::from_millis(1);
pub const PRESENTATION_TIMING_BUFFER_BATCHES: usize = 8;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PresentationPacingMode {
    Disabled,
    FifoFallback,
    Adaptive,
}

/// Automatic pacing state copied off the worker. Timing is driver feedback, never physical
/// display qualification; native_error and policy_error explain the latest FIFO fallback.
#[derive(Clone, Debug)]
pub struct PresentationPacingSnapshot {
    pub mode: PresentationPacingMode,
    pub render_lead_ns: Option<u64>,
    pub buffered_batches: usize,
    pub native_error: Option<Arc<PresentationError>>,
    pub policy_error: Option<FramePacingError>,
}

struct NativePacing {
    controller: Option<AdaptiveFramePacer>,
    mode: PresentationPacingMode,
    last_refresh_ns: Option<u64>,
    buffered: VecDeque<NativePresentationTimingBatch>,
    native_timing_exhausted: bool,
    native_error: Option<Arc<PresentationError>>,
    policy_error: Option<FramePacingError>,
}

impl NativePacing {
    fn new(config: Option<AdaptivePacingConfig>) -> Self {
        let mut pacing = Self {
            controller: None,
            mode: PresentationPacingMode::Disabled,
            last_refresh_ns: None,
            buffered: VecDeque::with_capacity(PRESENTATION_TIMING_BUFFER_BATCHES),
            native_timing_exhausted: false,
            native_error: None,
            policy_error: None,
        };
        pacing.configure(config);
        pacing
    }

    fn configure(&mut self, config: Option<AdaptivePacingConfig>) {
        self.controller = config.map(AdaptiveFramePacer::new);
        self.native_error = None;
        self.policy_error = None;
        self.reset_surface();
    }

    fn reset_surface(&mut self) {
        self.last_refresh_ns = None;
        self.mode = if self.controller.is_some() {
            PresentationPacingMode::FifoFallback
        } else {
            PresentationPacingMode::Disabled
        };
    }

    fn snapshot(&self) -> PresentationPacingSnapshot {
        PresentationPacingSnapshot {
            mode: self.mode,
            render_lead_ns: self
                .controller
                .as_ref()
                .map(AdaptiveFramePacer::render_lead_ns),
            buffered_batches: self.buffered.len(),
            native_error: self.native_error.clone(),
            policy_error: self.policy_error,
        }
    }

    /// Keeps the newest batches for TakeTimings; the oldest is dropped when the FIFO is full.
    fn retain(&mut self, batch: NativePresentationTimingBatch) {
        if self.buffered.len() == PRESENTATION_TIMING_BUFFER_BATCHES {
            self.buffered.pop_front();
        }
        self.buffered.push_back(batch);
    }

    fn pacer(&mut self) -> &mut AdaptiveFramePacer {
        self.controller.as_mut().expect("configured pacer")
    }

    /// Returns a plan, or None to present with FIFO fallback.
    fn prepare(&mut self, presenter: &mut VulkanPresenter) -> Option<DisplayFramePlan> {
        self.controller.as_ref()?;
        self.mode = PresentationPacingMode::FifoFallback;
        match self.observe_native(presenter) {
            Ok(Some(now)) => self.plan(now),
            Ok(None) => None,
            Err(error) => {
                self.native_error = Some(Arc::new(error));
                None
            }
        }
    }

    /// Refreshes the cycle duration at most once a second and feeds exact timing records to
    /// the pacer. Returns the observation time, or None after a query or policy failure.
    fn observe_native(
        &mut self,
        presenter: &mut VulkanPresenter,
    ) -> Result<Option<u64>, PresentationError> {
        if presenter.presentation_timing_capability() == PresentationTimingCapability::Unavailable {
            return Err(PresentationError::Unsupported(
                "automatic native display timing",
            ));
        }
        let now = VulkanPresenter::monotonic_nanoseconds()?;
        if self
            .last_refresh_ns
            .is_none_or(|last| now.saturating_sub(last) >= NANOSECONDS_PER_SECOND)
        {
            let refresh = presenter.refresh_cycle_duration()?;
            if let Err(error) = self
                .pacer()
                .update_refresh(refresh.generation, refresh.duration_ns)
            {
                self.policy_error = Some(error);
                return Ok(None);
            }
            self.last_refresh_ns = Some(now);
        }
        let batch = presenter.take_presentation_timings()?;
        let now = match VulkanPresenter::monotonic_nanoseconds() {
            Ok(now) => now,
            Err(error) => {
                self.retain(batch);
                return Err(error);
            }
        };
        let failed = batch.failure.is_some();
        let tracking_full = batch
            .unobserved
            .iter()
            .filter(|pending| pending.lifetime == NativePresentationTimingLifetime::Current)
            .count()
            >= MAX_PENDING_PRESENTATION_TIMINGS;
        self.native_timing_exhausted |= batch
            .records
            .iter()
            .any(|record| record.present_id == u32::MAX)
            || batch
                .unobserved
                .iter()
                .any(|pending| pending.id.present_id == u32::MAX);
        if !failed {
            let exact = batch.records.iter().filter(|record| {
                record.request_match == NativePresentationTimingMatch::Exact
                    && record.actual_present_time_ns <= now
            });
            for record in exact {
                let feedback = DisplayPacingFeedback {
                    generation: record.generation,
                    desired_ns: record.desired_present_time_ns,
                    actual_ns: record.actual_present_time_ns,
                    earliest_ns: record.earliest_present_time_ns,
                    margin_ns: record.present_margin_ns,
                };
                if let Err(error) = self.pacer().observe(feedback) {
                    self.policy_error = Some(error);
                }
            }
        }
        self.retain(batch);
        if failed {
            return Ok(None);
        }
        if tracking_full || self.native_timing_exhausted {
            return Err(PresentationError::Capacity(
                "automatic presentation timing tracking unavailable",
            ));
        }
        Ok(Some(now))
    }

    fn plan(&mut self, now: u64) -> Option<DisplayFramePlan> {
        match self.controller.as_mut()?.plan(now) {
            Ok(plan) => {
                self.mode = PresentationPacingMode::Adaptive;
                self.native_error = None;
                Some(plan)
            }
            Err(error) => {
                self.policy_error = Some(error);
                self.mode = PresentationPacingMode::FifoFallback;
                None
            }
        }
    }

    fn reserve(&mut self, plan: DisplayFramePlan) {
        let Some(controller) = &mut self.controller else {
            return;
        };
        if let Err(error) = controller.reserve(plan) {
            self.policy_error = Some(error);
            self.mode = PresentationPacingMode::FifoFallback;
        }
    }
}

/// Owned explicit native operation. No operation is submitted by importing this module.
#[derive(Debug)]
pub enum PresentationRequest {
    /// Copy retained native owner/device metadata; queries no driver and records no commands.
    Info,
    /// Clear a surface using its explicit alpha policy and automatic pacing.
    Clear(RgbaPixel),
    /// Native clear with an explicit caller-qualified monotonic not-before deadline.
    ClearAt {
        pixel: RgbaPixel,
        deadline: NativePresentDeadline,
    },
    /// Render an immutable scene on the selected GPU; the presenter checks dimensions,
    /// capabilities, alpha policy and output format. No readback or CPU fallback.
    Vector(Arc<VectorScene>),
    /// Independent vector GPU flight with a native not-before deadline; zero is immediate.
    VectorAt {
        scene: Arc<VectorScene>,
        deadline: NativePresentDeadline,
    },
    /// Query the current swapchain's native refresh-cycle duration.
    RefreshCycle,
    /// Drain a buffered automatic-query batch first, otherwise query natively.
    TakeTimings,
    /// Discard buffered observations and pending IDs; native work is not cancelled.
    DiscardTimings,
    ConfigurePacing(Option<AdaptivePacingConfig>),
    /// Recreate the same native surface's swapchain with physical pixels.
    Recreate(PixelDimensions),
    /// Retire/release native ownership and permanently close admission.
    Close,
    /// Close returning missing timing provenance and any native retirement error.
    CloseWithTimings,
}

/// Native metadata copied on the presentation worker. dimensions are upright scene pixels;
/// image_dimensions record oriented storage. ICC info proves no monitor profile accuracy.
#[derive(Clone, Debug)]
pub struct PresentationSnapshot {
    pub pacing: PresentationPacingSnapshot,
    pub image_dimensions: Option<PixelDimensions>,
    pub surface_transform: Option<PresentationTransform>,
    pub composite_alpha: Option<PresentationCompositeAlpha>,
    pub display_plane: Option<PresentationDisplayPlane>,
    pub device: Option<PresentationDevice>,
    pub surface_kind: Option<PresentationSurfaceKind>,
    pub dimensions: Option<PixelDimensions>,
    pub output_profile: Option<RgbProfile>,
    pub icc_output: Option<NativeIccOutputInfo>,
    pub color_space: Option<ash::vk::ColorSpaceKHR>,
    pub state: PresentationState,
    pub timing_capability: PresentationTimingCapability,
}

impl PresentationRequest {
    fn is_close(&self) -> bool {
        matches!(self, Self::Close | Self::CloseWithTimings)
    }

    fn vector(&self) -> Option<(&Arc<VectorScene>, NativePresentDeadline)> {
        match self {
            Self::Vector(scene) => Some((scene, NativePresentDeadline::Immediate)),
            Self::VectorAt { scene, deadline } => Some((scene, *deadline)),
            _ => None,
        }
    }
}

/// Once-owned operation outcome. Scheduling completion is separate from display proof.
#[derive(Debug)]
pub enum PresentationReply {
    PacingConfigured,
    Info(PresentationSnapshot),
    Cleared(PresentReport),
    VectorPresented(NativeVectorPresentReport),
    Recreated {
        dimensions: PixelDimensions,
        state: PresentationState,
    },
    Closed,
    /// Close attempt with missing observations; only the report's closed() means success.
    CloseWithTimings(NativePresentationTimingCloseReport),
    RefreshCycle(NativePresentationRefreshCycle),
    Timings(NativePresentationTimingBatch),
    /// Discarded observation identities; native work was not cancelled.
    TimingsDiscarded(Vec<NativePresentationTimingPending>),
}

/// Admission, initialization, scheduling or native lifecycle failure.
#[derive(Debug)]
pub enum PresentationWorkerError {
    /// All unfinished host slots were occupied; ownership is retained.
    Backpressure,
    Closed,
    Cancelled,
    Superseded,
    AlreadyTaken,
    InitializationFailed(Arc<PresentationError>),
    /// Owned presenter operation failed; no rollback is implied for native effects.
    Native {
        error: PresentationError,
        state: PresentationState,
    },
    /// Another operation left the presenter terminal; this queued request did not run.
    LifecycleTerminated(PresentationState),
    WorkerPanicked,
    WorkerSpawn(std::io::Error),
}

impl fmt::Display for PresentationWorkerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InitializationFailed(error) => {
                write!(formatter, "presentation factory failed: {error}")
            }
            Self::Native { error, state } => write!(
                formatter,
                "presentation operation failed in {state:?}: {error}"
            ),
            Self::WorkerSpawn(error) => {
                write!(formatter, "presentation worker spawn failed: {error}")
            }
            error => write!(formatter, "presentation worker rejected: {error:?}"),
        }
    }
}

impl std::error::Error for PresentationWorkerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InitializationFailed(error) => Some(error.as_ref()),
            Self::Native { error, .. } => Some(error),
            Self::WorkerSpawn(error) => Some(error),
            _ => None,
        }
    }
}

/// Rejection retains the exact original operation for retry.
#[derive(Debug)]
pub struct PresentationSubmissionError {
    pub error: PresentationWorkerError,
    pub request: PresentationRequest,
}

type WorkerResult = Result<PresentationReply, PresentationWorkerError>;

struct Completion {
    status: FrameStatus,
    result: Option<WorkerResult>,
    waker: Option<Waker>,
    scheduling_fault: bool,
}

impl SchedulingFault for Completion {
    fn set_fault(&mut self) {
        self.scheduling_fault = true;
    }
}

type CompletionCell = Arc<Mutex<Completion>>;

struct Job {
    id: u64,
    request: PresentationRequest,
    completion: CompletionCell,
}

struct State {
    next_id: u64,
    queued: VecDeque<Job>,
    running: Vec<CompletionCell>,
    terminal: Option<Terminal>,
}

struct Shared {
    state: Mutex<State>,
    retired_timings: Mutex<Option<VecDeque<NativePresentationTimingBatch>>>,
    ready: Condvar,
    accepting: AtomicBool,
    shutdown: AtomicBool,
    mode: FrameQueueMode,
}

struct Owner {
    shared: Arc<Shared>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

/// Locks ignore poisoning: no user code runs while these short critical sections are held.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

impl Shared {
    fn request_shutdown(&self) {
        self.accepting.store(false, Ordering::Release);
        self.shutdown.store(true, Ordering::Release);
        // Pair shutdown/wake under the wait mutex, which native calls never retain.
        let _state = lock(&self.state);
        self.ready.notify_one();
    }

    fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::Acquire)
    }

    fn clear_running(&self, completion: &CompletionCell) {
        lock(&self.state)
            .running
            .retain(|running| !Arc::ptr_eq(running, completion));
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        // JoinHandle destruction detaches. Native ownership stays on the worker.
        self.shared.request_shutdown();
    }
}

#[derive(Clone)]
enum Terminal {
    Shutdown,
    Initialization(Arc<PresentationError>),
    Lifecycle(PresentationState),
    Panic,
}

impl Terminal {
    fn error(&self) -> PresentationWorkerError {
        match self {
            Self::Shutdown => PresentationWorkerError::Closed,
            Self::Initialization(error) => {
                PresentationWorkerError::InitializationFailed(error.clone())
            }
            Self::Lifecycle(state) => PresentationWorkerError::LifecycleTerminated(*state),
            Self::Panic => PresentationWorkerError::WorkerPanicked,
        }
    }
}

fn is_terminal_state(state: PresentationState) -> bool {
    matches!(
        state,
        PresentationState::Quarantined | PresentationState::SurfaceLost | PresentationState::Closed
    )
}

/// Stores the first result and wakes the observer outside the completion lock.
fn complete(completion: &Mutex<Completion>, result: WorkerResult) {
    let waker = {
        let mut guard = lock(completion);
        if matches!(guard.status, FrameStatus::Completed | FrameStatus::Taken) {
            return;
        }
        guard.status = FrameStatus::Completed;
        guard.result = Some(result);
        guard.waker.take()
    };
    retire_waker(completion, waker, true);
}

fn terminate(shared: &Shared, cause: &Terminal) {
    shared.accepting.store(false, Ordering::Release);
    shared.shutdown.store(true, Ordering::Release);
    let (queued, running) = {
        let mut state = lock(&shared.state);
        state.terminal = Some(cause.clone());
        (
            std::mem::take(&mut state.queued),
            std::mem::take(&mut state.running),
        )
    };
    for running in running {
        complete(&running, Err(cause.error()));
    }
    for job in queued {
        complete(&job.completion, Err(cause.error()));
    }
}

/// Moves a queued job to running; false when it was cancelled meanwhile.
fn start(state: &mut State, job: &Job) -> bool {
    let mut completion = lock(&job.completion);
    if completion.status != FrameStatus::Queued {
        return false;
    }
    completion.status = FrameStatus::Running;
    state.running.push(job.completion.clone());
    true
}

enum JobPoll {
    Job(Job),
    Idle,
    Shutdown,
}

fn next_job(shared: &Shared, vectors_pending: bool) -> JobPoll {
    let mut state = lock(&shared.state);
    loop {
        while state.queued.is_empty() && !shared.is_shutdown() && !vectors_pending {
            state = shared
                .ready
                .wait(state)
                .unwrap_or_else(|error| error.into_inner());
        }
        if shared.is_shutdown() {
            return JobPoll::Shutdown;
        }
        // FIFO controls wait for older GPU tickets' result transfers.
        let Some(front) = state.queued.front() else {
            return JobPoll::Idle;
        };
        if vectors_pending && front.request.vector().is_none() {
            return JobPoll::Idle;
        }
        let job = state.queued.pop_front().expect("front job");
        if start(&mut state, &job) {
            return JobPoll::Job(job);
        }
    }
}

struct SubmittedVector {
    ticket: NativeVectorTicket,
    completion: CompletionCell,
}

/// Completes finished GPU tickets in order of discovery; returns whether any finished.
fn poll_vectors(
    shared: &Shared,
    presenter: &mut VulkanPresenter,
    pending: &mut VecDeque<SubmittedVector>,
) -> bool {
    let mut progressed = false;
    for _ in 0..pending.len() {
        let submitted = pending.pop_front().expect("pending vector");
        let result = match presenter.poll_vector(submitted.ticket) {
            Ok(None) => {
                pending.push_back(submitted);
                continue;
            }
            Ok(Some(report)) => Ok(PresentationReply::VectorPresented(report)),
            Err(error) => native_result(presenter, Err(error)),
        };
        complete(&submitted.completion, result);
        shared.clear_running(&submitted.completion);
        progressed = true;
    }
    progressed
}

fn retire_vectors(
    shared: &Shared,
    presenter: &mut VulkanPresenter,
    pending: &mut VecDeque<SubmittedVector>,
) {
    while let Some(submitted) = pending.pop_front() {
        let result = presenter.wait_vector(submitted.ticket);
        complete(
            &submitted.completion,
            native_result(presenter, result).map(PresentationReply::VectorPresented),
        );
        shared.clear_running(&submitted.completion);
    }
}

/// Waits up to the poll interval unless a vector is already queued or shutdown began.
fn wait_briefly(shared: &Shared, limit: Duration) {
    let state = lock(&shared.state);
    if shared.is_shutdown()
        || state
            .queued
            .front()
            .is_some_and(|job| job.request.vector().is_some())
    {
        return;
    }
    let delay = limit.min(PRESENTATION_COMPLETION_POLL_INTERVAL);
    drop(shared.ready.wait_timeout(state, delay));
}

/// Polls GPU completions until the planned render time, then returns the current plan.
fn wait_for_pacing(
    shared: &Shared,
    presenter: &mut VulkanPresenter,
    pending: &mut VecDeque<SubmittedVector>,
    pacing: &mut NativePacing,
) -> Result<Option<DisplayFramePlan>, Terminal> {
    loop {
        if shared.is_shutdown() {
            return Err(Terminal::Shutdown);
        }
        let now = match VulkanPresenter::monotonic_nanoseconds() {
            Ok(now) => now,
            Err(error) => {
                pacing.mode = PresentationPacingMode::FifoFallback;
                pacing.native_error = Some(Arc::new(error));
                return Ok(None);
            }
        };
        let Some(plan) = pacing.plan(now) else {
            return Ok(None);
        };
        if now >= plan.render_at_ns {
            return Ok(Some(plan));
        }
        poll_vectors(shared, presenter, pending);
        if is_terminal_state(presenter.state()) {
            return Err(Terminal::Lifecycle(presenter.state()));
        }
        let state = lock(&shared.state);
        if shared.is_shutdown() {
            return Err(Terminal::Shutdown);
        }
        let delay = Duration::from_nanos(plan.render_at_ns - now)
            .min(PRESENTATION_COMPLETION_POLL_INTERVAL);
        drop(shared.ready.wait_timeout(state, delay));
    }
}

fn native_result<T>(
    presenter: &VulkanPresenter,
    result: Result<T, PresentationError>,
) -> Result<T, PresentationWorkerError> {
    result.map_err(|error| PresentationWorkerError::Native {
        error,
        state: presenter.state(),
    })
}

fn execute(
    presenter: &mut VulkanPresenter,
    request: &PresentationRequest,
    pacing: &mut NativePacing,
) -> WorkerResult {
    match request {
        PresentationRequest::Info => {
            let device = presenter.device().cloned();
            Ok(PresentationReply::Info(PresentationSnapshot {
                pacing: pacing.snapshot(),
                image_dimensions: presenter.image_dimensions(),
                surface_transform: presenter.surface_transform(),
                composite_alpha: presenter.composite_alpha(),
                display_plane: presenter.display_plane(),
                device,
                surface_kind: presenter.surface_kind(),
                dimensions: presenter.dimensions(),
                output_profile: presenter.output_profile(),
                icc_output: presenter.icc_output(),
                color_space: presenter.color_space(),
                state: presenter.state(),
                timing_capability: presenter.presentation_timing_capability(),
            }))
        }
        PresentationRequest::Clear(pixel) => {
            let result = presenter.present_clear(*pixel);
            native_result(presenter, result).map(PresentationReply::Cleared)
        }
        PresentationRequest::ClearAt { pixel, deadline } => {
            let result = presenter.present_clear_at(*pixel, *deadline);
            native_result(presenter, result).map(PresentationReply::Cleared)
        }
        PresentationRequest::Vector(scene) => {
            let result = presenter.present_vector(scene);
            native_result(presenter, result).map(PresentationReply::VectorPresented)
        }
        PresentationRequest::VectorAt { scene, deadline } => {
            let result = presenter.present_vector_at(scene, *deadline);
            native_result(presenter, result).map(PresentationReply::VectorPresented)
        }
        PresentationRequest::RefreshCycle => {
            let result = presenter.refresh_cycle_duration();
            native_result(presenter, result).map(PresentationReply::RefreshCycle)
        }
        PresentationRequest::TakeTimings => {
            if let Some(batch) = pacing.buffered.pop_front() {
                return Ok(PresentationReply::Timings(batch));
            }
            let result = presenter.take_presentation_timings();
            native_result(presenter, result).map(PresentationReply::Timings)
        }
        PresentationRequest::DiscardTimings => {
            pacing.buffered.clear();
            Ok(PresentationReply::TimingsDiscarded(
                presenter.discard_pending_presentation_timings(),
            ))
        }
        PresentationRequest::ConfigurePacing(config) => {
            pacing.configure(*config);
            Ok(PresentationReply::PacingConfigured)
        }
        PresentationRequest::Recreate(dimensions) => {
            let result = presenter.recreate(*dimensions);
            pacing.reset_surface();
            native_result(presenter, result)?;
            Ok(PresentationReply::Recreated {
                dimensions: *dimensions,
                state: presenter.state(),
            })
        }
        PresentationRequest::Close => {
            let result = presenter.close();
            native_result(presenter, result).map(|()| PresentationReply::Closed)
        }
        PresentationRequest::CloseWithTimings => Ok(PresentationReply::CloseWithTimings(
            presenter.close_with_timings(),
        )),
    }
}

/// Fails queued ordinary work and runs an accepted Close, which survives observer drop and
/// shutdown; without one, teardown closes the presenter itself.
fn finish_shutdown(
    shared: &Shared,
    presenter: &mut VulkanPresenter,
    cause: &Terminal,
    pacing: &mut NativePacing,
) {
    shared.accepting.store(false, Ordering::Release);
    shared.shutdown.store(true, Ordering::Release);
    let (close, rejected) = {
        let mut state = lock(&shared.state);
        let (mut close, mut rejected) = (None, Vec::new());
        for job in std::mem::take(&mut state.queued) {
            if job.request.is_close() && start(&mut state, &job) {
                close = Some(job);
            } else {
                rejected.push(job);
            }
        }
        (close, rejected)
    };
    for job in rejected {
        complete(&job.completion, Err(cause.error()));
    }
    match close {
        Some(job) => {
            let result = execute(presenter, &job.request, pacing);
            complete(&job.completion, result);
            shared.clear_running(&job.completion);
        }
        None => drop(presenter.close()),
    }
}

/// Paces plain Vector and Clear requests and submits vectors to independent GPU slots.
/// Returns true when the job was a Close that ended the worker loop.
fn run_job(
    shared: &Shared,
    presenter: &mut VulkanPresenter,
    pending: &mut VecDeque<SubmittedVector>,
    pacing: &mut NativePacing,
    job: Job,
) -> Result<bool, Terminal> {
    let paced = matches!(
        &job.request,
        PresentationRequest::Vector(_) | PresentationRequest::Clear(_)
    );
    let plan = if paced && pacing.prepare(presenter).is_some() {
        wait_for_pacing(shared, presenter, pending, pacing)
    } else {
        Ok(None)
    };
    let plan = plan.and_then(|plan| {
        if is_terminal_state(presenter.state()) {
            Err(Terminal::Lifecycle(presenter.state()))
        } else {
            Ok(plan)
        }
    });
    let plan = match plan {
        Ok(plan) => plan,
        Err(cause) => {
            complete(&job.completion, Err(cause.error()));
            shared.clear_running(&job.completion);
            return Err(cause);
        }
    };
    let paced_deadline =
        plan.map(|plan| NativePresentDeadline::MonotonicNanoseconds(plan.deadline_ns));
    if let Some((scene, deadline)) = job.request.vector() {
        // Independent native slots keep their own GPU inputs; no fence wait occurs here.
        match presenter.submit_vector_at(scene, paced_deadline.unwrap_or(deadline)) {
            Ok(ticket) => {
                if let Some(plan) = plan {
                    pacing.reserve(plan);
                }
                pending.push_back(SubmittedVector {
                    ticket,
                    completion: job.completion,
                });
            }
            Err(error) => {
                complete(&job.completion, native_result(presenter, Err(error)));
                shared.clear_running(&job.completion);
            }
        }
        return Ok(false);
    }
    let result = match (&job.request, paced_deadline) {
        (PresentationRequest::Clear(pixel), Some(deadline)) => {
            let result = presenter.present_clear_at(*pixel, deadline);
            native_result(presenter, result).map(PresentationReply::Cleared)
        }
        _ => execute(presenter, &job.request, pacing),
    };
    if let (Ok(_), Some(plan)) = (&result, plan) {
        pacing.reserve(plan);
    }
    let terminal_state = is_terminal_state(presenter.state());
    if terminal_state {
        shared.accepting.store(false, Ordering::Release);
    }
    complete(&job.completion, result);
    shared.clear_running(&job.completion);
    if job.request.is_close() {
        return Ok(true);
    }
    if terminal_state {
        return Err(Terminal::Lifecycle(presenter.state()));
    }
    Ok(false)
}

fn run_worker<F>(shared: &Shared, config: Option<AdaptivePacingConfig>, factory: F)
where
    F: FnOnce() -> Result<VulkanPresenter, PresentationError>,
{
    let mut pacing = NativePacing::new(config);
    let mut pending = VecDeque::with_capacity(NATIVE_VECTOR_FRAME_SLOTS);
    let mut presenter = match factory() {
        Ok(presenter) => presenter,
        Err(error) => {
            terminate(shared, &Terminal::Initialization(Arc::new(error)));
            return;
        }
    };
    let (cause, closed) = loop {
        let progressed = poll_vectors(shared, &mut presenter, &mut pending);
        if is_terminal_state(presenter.state()) {
            break (Terminal::Lifecycle(presenter.state()), false);
        }
        let job = match next_job(shared, !pending.is_empty()) {
            JobPoll::Job(job) => job,
            JobPoll::Shutdown => break (Terminal::Shutdown, false),
            JobPoll::Idle => {
                if !progressed {
                    wait_briefly(shared, PRESENTATION_COMPLETION_POLL_INTERVAL);
                }
                continue;
            }
        };
        match run_job(shared, &mut presenter, &mut pending, &mut pacing, job) {
            Ok(false) => {}
            Ok(true) => break (Terminal::Shutdown, true),
            Err(cause) => break (cause, false),
        }
    };
    retire_vectors(shared, &mut presenter, &mut pending);
    if !closed {
        finish_shutdown(shared, &mut presenter, &cause, &mut pacing);
    }
    *lock(&shared.retired_timings) = Some(std::mem::take(&mut pacing.buffered));
    terminate(shared, &cause);
}

/// Clone-shared bounded native worker; only caller factories select/open devices. Control order is
/// FIFO; default vector admission keeps the newest trailing waiting scene, never preempting a GPU.
#[derive(Clone)]
pub struct PresentationWorker {
    owner: Arc<Owner>,
}

impl PresentationWorker {
    /// Start a persistent thread running factory initialization and all native calls;
    /// factory failure arrives through operation futures.
    pub fn with_factory<F>(factory: F) -> Result<Self, PresentationWorkerError>
    where
        F: FnOnce() -> Result<VulkanPresenter, PresentationError> + Send + 'static,
    {
        Self::with_factory_mode(FrameQueueMode::LatestPending, factory)
    }

    /// Select FIFO or newest-trailing-vector policy: LatestPending replaces only a waiting tail
    /// Vector; Info/Clear/Recreate/Close stay barriers. Explicit deadlines bypass adaptation.
    pub fn with_factory_mode<F>(
        mode: FrameQueueMode,
        factory: F,
    ) -> Result<Self, PresentationWorkerError>
    where
        F: FnOnce() -> Result<VulkanPresenter, PresentationError> + Send + 'static,
    {
        Self::with_factory_pacing(mode, Some(AdaptivePacingConfig::default()), factory)
    }

    pub fn with_factory_pacing<F>(
        mode: FrameQueueMode,
        config: Option<AdaptivePacingConfig>,
        factory: F,
    ) -> Result<Self, PresentationWorkerError>
    where
        F: FnOnce() -> Result<VulkanPresenter, PresentationError> + Send + 'static,
    {
        let shared = Arc::new(Shared {
            retired_timings: Mutex::new(None),
            state: Mutex::new(State {
                next_id: 0,
                queued: VecDeque::with_capacity(MAX_PRESENTATION_REQUESTS),
                running: Vec::with_capacity(MAX_PRESENTATION_REQUESTS),
                terminal: None,
            }),
            ready: Condvar::new(),
            accepting: AtomicBool::new(true),
            shutdown: AtomicBool::new(false),
            mode,
        });
        let worker_shared = shared.clone();
        // A worker panic must still complete every observer, or their futures never resolve.
        let worker = thread::Builder::new()
            .name("hex-toolkit-native-presentation".into())
            .spawn(move || {
                let run = AssertUnwindSafe(|| run_worker(&worker_shared, config, factory));
                if catch_unwind(run).is_err() {
                    terminate(&worker_shared, &Terminal::Panic);
                }
            })
            .map_err(PresentationWorkerError::WorkerSpawn)?;
        Ok(Self {
            owner: Arc::new(Owner {
                shared,
                worker: Mutex::new(Some(worker)),
            }),
        })
    }

    /// Admits a request, retaining ownership on rejection; an accepted Close closes admission
    /// in the same locked transaction. Host slots include executing work, unlike GPU slots.
    pub fn submit(
        &self,
        request: PresentationRequest,
    ) -> Result<PresentationOperationFuture, PresentationSubmissionError> {
        let shared = &self.owner.shared;
        let mut state = lock(&shared.state);
        if !shared.accepting.load(Ordering::Acquire) || shared.is_shutdown() {
            let error = state
                .terminal
                .as_ref()
                .map_or(PresentationWorkerError::Closed, Terminal::error);
            return Err(PresentationSubmissionError { error, request });
        }
        let replacing = shared.mode == FrameQueueMode::LatestPending
            && request.vector().is_some()
            && state
                .queued
                .back()
                .is_some_and(|job| job.request.vector().is_some());
        if !replacing && state.queued.len() + state.running.len() >= MAX_PRESENTATION_REQUESTS {
            return Err(PresentationSubmissionError {
                error: PresentationWorkerError::Backpressure,
                request,
            });
        }
        state.next_id += 1;
        let id = state.next_id;
        let terminal = request.is_close();
        let completion = Arc::new(Mutex::new(Completion {
            status: FrameStatus::Queued,
            result: None,
            waker: None,
            scheduling_fault: false,
        }));
        let superseded = if replacing {
            state.queued.pop_back()
        } else {
            None
        };
        state.queued.push_back(Job {
            id,
            request,
            completion: completion.clone(),
        });
        if terminal {
            shared.accepting.store(false, Ordering::Release);
        }
        shared.ready.notify_one();
        drop(state);
        if let Some(job) = superseded {
            complete(&job.completion, Err(PresentationWorkerError::Superseded));
        }
        Ok(PresentationOperationFuture {
            id,
            terminal,
            shared: Arc::downgrade(shared),
            completion,
        })
    }

    /// Stop admission, fail queued ordinary requests and close after current work; an
    /// accepted Close still gets its result. Never joins or rolls back driver calls.
    pub fn request_shutdown(&self) {
        self.owner.shared.request_shutdown();
    }

    /// Timing batches still buffered when the worker stopped. None means the worker has not
    /// finished yet or they were already taken; a close future may resolve before publication.
    pub fn take_retired_timings(&self) -> Option<VecDeque<NativePresentationTimingBatch>> {
        lock(&self.owner.shared.retired_timings).take()
    }

    /// Admission closure only; true does not establish finished native teardown.
    pub fn is_closed(&self) -> bool {
        !self.owner.shared.accepting.load(Ordering::Acquire)
    }

    /// Joins an already-finished thread only; false means work or cleanup remains.
    pub fn try_join(&self) -> bool {
        let mut worker = lock(&self.owner.worker);
        if worker.as_ref().is_some_and(|handle| !handle.is_finished()) {
            return false;
        }
        if let Some(handle) = worker.take() {
            // The worker catches its own panics, so join cannot report one.
            drop(handle.join());
        }
        true
    }
}

/// Once-owned result observer with weak queue ownership; dropping it cancels only queued work,
/// never an accepted Close. Waker hooks run outside locks and unwinds set scheduling_fault.
pub struct PresentationOperationFuture {
    id: u64,
    terminal: bool,
    shared: Weak<Shared>,
    completion: CompletionCell,
}

impl PresentationOperationFuture {
    /// Host scheduling state; Running does not identify a graphics/display stage.
    pub fn status(&self) -> FrameStatus {
        lock(&self.completion).status
    }

    /// Sticky one-bit diagnosis: a waker hook of this request (clone, wake, replaced or final
    /// disposal) unwound and was contained; it outlives the taken result and the worker.
    pub fn scheduling_fault(&self) -> bool {
        lock(&self.completion).scheduling_fault
    }

    /// Suppress queued ordinary work only. False for Close, started or completed
    /// work. Cancellation never interrupts native calls or promises rollback.
    pub fn cancel(&self) -> bool {
        if self.terminal {
            return false;
        }
        let waker = {
            let mut completion = lock(&self.completion);
            if completion.status != FrameStatus::Queued {
                return false;
            }
            completion.status = FrameStatus::Completed;
            completion.result = Some(Err(PresentationWorkerError::Cancelled));
            completion.waker.take()
        };
        if let Some(shared) = self.shared.upgrade() {
            lock(&shared.state).queued.retain(|job| job.id != self.id);
        }
        retire_waker(&self.completion, waker, true);
        true
    }
}

impl Future for PresentationOperationFuture {
    type Output = WorkerResult;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let unregistered = {
            let completion = lock(&self.completion);
            matches!(
                completion.status,
                FrameStatus::Queued | FrameStatus::Running
            ) && completion
                .waker
                .as_ref()
                .is_none_or(|waker| !waker.will_wake(context.waker()))
        };
        let cloned = unregistered.then(|| waker_hook(|| context.waker().clone()));
        let mut completion = lock(&self.completion);
        let (poll, retired) = match completion.status {
            FrameStatus::Taken => (
                Poll::Ready(Err(PresentationWorkerError::AlreadyTaken)),
                [cloned.flatten(), None],
            ),
            FrameStatus::Completed => {
                completion.status = FrameStatus::Taken;
                let result = completion.result.take().expect("completed result");
                (
                    Poll::Ready(result),
                    [completion.waker.take(), cloned.flatten()],
                )
            }
            FrameStatus::Queued | FrameStatus::Running => {
                let stale = match cloned {
                    Some(cloned) => {
                        let Completion {
                            waker,
                            scheduling_fault,
                            ..
                        } = &mut *completion;
                        register_waker(scheduling_fault, waker, cloned)
                    }
                    None => None,
                };
                (Poll::Pending, [stale, None])
            }
        };
        drop(completion);
        for waker in retired {
            retire_waker(&self.completion, waker, false);
        }
        poll
    }
}

impl Drop for PresentationOperationFuture {
    fn drop(&mut self) {
        let waker = lock(&self.completion).waker.take();
        retire_waker(&self.completion, waker, false);
        self.cancel();
    }
}
