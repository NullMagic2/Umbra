//! Module: hex_toolkit::vector_queue
//! Purpose: Schedule automatic Vulkan or Rust CPU vector scenes off the UI thread.
//! Created: 2026-10-05
//! Architecture: One worker owns selected Vulkan/CPU rendering and once-only completions; three
//! unfinished slots include running work, and latest-pending supersedes queued work only. Linux
//! DMA_BUF, GPU ICC readback and managed final jobs share that worker and native owner, without CPU
//! FD fallback. Waker hooks run outside the queue locks; their unwinds set a sticky fault bit.

use crate::frame_queue::{FrameQueueMode, FrameStatus};
use crate::icc::IccProfile;
use crate::managed_renderer::{
    ManagedVectorFinalCache, ManagedVectorFinalError, ManagedVectorFinalFrame,
    ManagedVectorFinalPolicy,
};
#[cfg(target_os = "linux")]
use crate::renderer::{DmaBufRenderError, GpuIccRenderError, GpuIccVectorFrame};
use crate::renderer::{RenderBackend, RenderError, Renderer, VectorRenderedFrame};
use crate::vector_render::VectorScene;
#[cfg(target_os = "linux")]
use crate::vulkan::dma_buf::{VulkanDmaBufFormat, VulkanDmaBufFrame, VulkanDmaBufIccOutput};
use crate::vulkan::{VulkanError, VulkanInfo};
use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::task::{Context, Poll, Waker};
use std::thread::{self, JoinHandle};

/// Maximum queued plus executing vector scenes, reusing toolkit frame capacity.
pub const MAX_VECTOR_FRAMES: usize = crate::frame_queue::MAX_IN_FLIGHT_FRAMES;

/// Owned CPU/native result plus explicit completed native device identity.
#[derive(Debug)]
pub struct VectorFrame {
    pub frame: VectorRenderedFrame,
    pub device: Option<VulkanInfo>,
}

/// Admission, lifecycle, initialization or vector-render failure.
#[derive(Debug)]
pub enum VectorQueueError {
    Backpressure,
    Closed,
    Cancelled,
    Superseded,
    AlreadyTaken,
    Vulkan(Arc<VulkanError>),
    Render(RenderError),
    #[cfg(target_os = "linux")]
    DmaBuf(DmaBufRenderError),
    #[cfg(target_os = "linux")]
    DmaBufBackendUnsupported,
    #[cfg(target_os = "linux")]
    GpuIcc(GpuIccRenderError),
    #[cfg(target_os = "linux")]
    GpuIccBackendUnsupported,
    ManagedIcc(ManagedVectorFinalError),
    ManagedIccBackendUnsupported,
    InitializationFailed(Arc<VectorQueueError>),
    WorkerPanicked,
    WorkerSpawn(std::io::Error),
}

impl fmt::Display for VectorQueueError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Vulkan(source) => write!(formatter, "vector Vulkan operation failed: {source}"),
            Self::Render(source) => write!(formatter, "vector raster failed: {source:?}"),
            #[cfg(target_os = "linux")]
            Self::DmaBuf(source) => write!(formatter, "vector DMA_BUF export failed: {source}"),
            #[cfg(target_os = "linux")]
            Self::GpuIcc(source) => write!(formatter, "vector GPU ICC readback failed: {source}"),
            Self::ManagedIcc(source) => {
                write!(formatter, "vector managed ICC output failed: {source}")
            }
            Self::InitializationFailed(source) => {
                write!(formatter, "vector worker initialization failed: {source}")
            }
            Self::WorkerSpawn(source) => write!(formatter, "vector worker spawn failed: {source}"),
            other => write!(formatter, "vector queue error: {other:?}"),
        }
    }
}

impl std::error::Error for VectorQueueError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Vulkan(source) => Some(source.as_ref()),
            Self::InitializationFailed(source) => Some(source.as_ref()),
            Self::WorkerSpawn(source) => Some(source),
            #[cfg(target_os = "linux")]
            Self::DmaBuf(source) => Some(source),
            #[cfg(target_os = "linux")]
            Self::GpuIcc(source) => Some(source),
            Self::ManagedIcc(source) => Some(source),
            _ => None,
        }
    }
}

/// Rejected admission returns the scene for retry.
#[derive(Debug)]
pub struct VectorSubmissionError {
    pub error: VectorQueueError,
    pub scene: Arc<VectorScene>,
}

impl fmt::Display for VectorSubmissionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error.fmt(formatter)
    }
}

impl std::error::Error for VectorSubmissionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// Run one caller waker hook (clone, wake or drop) outside every lock; an unwind is contained and
/// returned as None so workers, stored results and running work are unaffected.
pub(crate) fn waker_hook<T>(hook: impl FnOnce() -> T) -> Option<T> {
    catch_unwind(AssertUnwindSafe(hook)).ok()
}

/// Wake (or dispose of an unused waker) outside the lock, setting the owner's sticky fault bit
/// when the hook unwinds.
pub(crate) fn retire_waker(fault: &Mutex<impl SchedulingFault>, waker: Option<Waker>, wake: bool) {
    let Some(waker) = waker else {
        return;
    };
    let contained = if wake {
        waker_hook(|| waker.wake())
    } else {
        waker_hook(|| drop(waker))
    };
    if contained.is_none() {
        lock(fault).set_fault();
    }
}

pub(crate) trait SchedulingFault {
    fn set_fault(&mut self);
}

fn wake_all(wakers: Vec<(Arc<Mutex<AdmissionCompletion>>, Waker)>) {
    for (completion, waker) in wakers {
        retire_waker(&completion, Some(waker), true);
    }
}

// Register a waker cloned outside the lock; returns the replaced waker for disposal.
pub(crate) fn register_waker(
    fault: &mut bool,
    slot: &mut Option<Waker>,
    cloned: Option<Waker>,
) -> Option<Waker> {
    match cloned {
        Some(waker) => slot.replace(waker),
        None => {
            *fault = true;
            None
        }
    }
}

struct Completion {
    status: FrameStatus,
    result: Option<Result<VectorOutput, VectorQueueError>>,
    waker: Option<Waker>,
    scheduling_fault: bool,
}

impl SchedulingFault for Completion {
    fn set_fault(&mut self) {
        self.scheduling_fault = true;
    }
}

enum OutputKind {
    Readback,
    ManagedIcc(Arc<IccProfile>, ManagedVectorFinalPolicy),
    #[cfg(target_os = "linux")]
    DmaBuf(VulkanDmaBufFormat, Option<VulkanDmaBufIccOutput>),
    #[cfg(target_os = "linux")]
    GpuIcc(VulkanDmaBufIccOutput),
}

enum VectorOutput {
    Readback(VectorFrame),
    ManagedIcc(ManagedVectorFinalFrame),
    #[cfg(target_os = "linux")]
    DmaBuf(VulkanDmaBufFrame),
    #[cfg(target_os = "linux")]
    GpuIcc(GpuIccVectorFrame),
}

struct Job {
    id: u64,
    scene: Arc<VectorScene>,
    kind: OutputKind,
    completion: Arc<Mutex<Completion>>,
}

struct AdmissionCompletion {
    result: Option<Result<(), VectorAdmissionError>>,
    taken: bool,
    waker: Option<Waker>,
    scheduling_fault: bool,
}

impl SchedulingFault for AdmissionCompletion {
    fn set_fault(&mut self) {
        self.scheduling_fault = true;
    }
}

type AdmissionWakers = Vec<(Arc<Mutex<AdmissionCompletion>>, Waker)>;

struct State {
    next_id: u64,
    queued: VecDeque<Job>,
    running: Option<Arc<Mutex<Completion>>>,
    admission: Vec<Weak<Mutex<AdmissionCompletion>>>,
}

struct Shared {
    state: Mutex<State>,
    ready: Condvar,
    closing: AtomicBool,
    mode: FrameQueueMode,
}

impl Shared {
    fn admission_available(&self, state: &State) -> bool {
        (self.mode == FrameQueueMode::LatestPending && !state.queued.is_empty())
            || state.queued.len() + usize::from(state.running.is_some()) < MAX_VECTOR_FRAMES
    }

    // Resolve capacity observers once a slot frees or the queue closes; wake outside the lock.
    fn release_admission(&self, state: &mut State) -> AdmissionWakers {
        let closed = self.closing.load(Ordering::Acquire);
        if !closed && !self.admission_available(state) {
            return Vec::new();
        }
        let mut wakers = Vec::new();
        for completion in state.admission.drain(..).filter_map(|weak| weak.upgrade()) {
            let mut guard = lock(&completion);
            if guard.result.is_none() && !guard.taken {
                guard.result = Some(if closed {
                    Err(VectorAdmissionError::Closed)
                } else {
                    Ok(())
                });
                if let Some(waker) = guard.waker.take() {
                    drop(guard);
                    wakers.push((completion, waker));
                }
            }
        }
        wakers
    }

    fn shutdown(&self) {
        self.closing.store(true, Ordering::Release);
        // Pair the predicate transition with the wait mutex: no lost shutdown wake.
        let mut state = lock(&self.state);
        let wakers = self.release_admission(&mut state);
        self.ready.notify_one();
        drop(state);
        wake_all(wakers);
    }

    fn terminate(&self, cause: impl Fn() -> VectorQueueError) {
        self.closing.store(true, Ordering::Release);
        let (queued, running, wakers) = {
            let mut state = lock(&self.state);
            let queued = std::mem::take(&mut state.queued);
            let running = state.running.take();
            let wakers = self.release_admission(&mut state);
            (queued, running, wakers)
        };
        wake_all(wakers);
        if let Some(running) = running {
            complete(&running, Err(cause()));
        }
        for job in queued {
            complete(&job.completion, Err(cause()));
        }
    }
}

fn complete(completion: &Mutex<Completion>, outcome: Result<VectorOutput, VectorQueueError>) {
    let waker = {
        let mut guard = lock(completion);
        if matches!(guard.status, FrameStatus::Completed | FrameStatus::Taken) {
            return;
        }
        guard.status = FrameStatus::Completed;
        guard.result = Some(outcome);
        guard.waker.take()
    };
    retire_waker(completion, waker, true);
}

struct Owner {
    shared: Arc<Shared>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for Owner {
    fn drop(&mut self) {
        // Dropping JoinHandle detaches; a UI destructor never joins driver work.
        self.shared.shutdown();
    }
}

type Backend = Box<dyn FnMut(&VectorScene, OutputKind) -> Result<VectorOutput, VectorQueueError>>;

/// Clone-shared vector queue; scene construction stays an explicit caller task.
/// Vulkan selection/dispatch and CPU fallback run on the worker with identical admission limits.
#[derive(Clone)]
pub struct VectorFrameQueue {
    owner: Arc<Owner>,
    renderer_outputs: bool,
}

impl VectorFrameQueue {
    /// Spawn a worker which automatically selects available hardware/software Vulkan.
    /// Driver initialization happens on that worker, never in this method.
    pub fn new(mode: FrameQueueMode) -> Result<Self, VectorQueueError> {
        Self::with_renderer_factory(mode, || Ok(Renderer::new()))
    }

    /// Call the factory once on the worker, keeping its Renderer for all outputs; failure closes
    /// admission, completing accepted jobs with InitializationFailed or WorkerPanicked.
    pub fn with_renderer_factory<F>(
        mode: FrameQueueMode,
        factory: F,
    ) -> Result<Self, VectorQueueError>
    where
        F: FnOnce() -> Result<Renderer, VectorQueueError> + Send + 'static,
    {
        let queue = Self::with_backend_factory(mode, move || {
            let renderer = factory()?;
            let mut icc_cache = ManagedVectorFinalCache::new();
            Ok(Box::new(move |scene: &VectorScene, kind| match kind {
                OutputKind::Readback => {
                    let frame = renderer
                        .render_vector(scene)
                        .map_err(VectorQueueError::Render)?;
                    let device = if frame.report.backend == RenderBackend::Cpu {
                        None
                    } else {
                        renderer.vulkan_info().cloned()
                    };
                    Ok(VectorOutput::Readback(VectorFrame { frame, device }))
                }
                OutputKind::ManagedIcc(profile, policy) => renderer
                    .render_vector_with_icc_final_cached(scene, profile, policy, &mut icc_cache)
                    .map(VectorOutput::ManagedIcc)
                    .map_err(VectorQueueError::ManagedIcc),
                #[cfg(target_os = "linux")]
                OutputKind::DmaBuf(format, icc) => match icc {
                    Some(output) => renderer.render_vector_dma_buf_with_icc(scene, format, &output),
                    None => renderer.render_vector_dma_buf_with_format(scene, format),
                }
                .map(VectorOutput::DmaBuf)
                .map_err(VectorQueueError::DmaBuf),
                #[cfg(target_os = "linux")]
                OutputKind::GpuIcc(output) => renderer
                    .render_vector_gpu_icc(scene, &output)
                    .map(VectorOutput::GpuIcc)
                    .map_err(VectorQueueError::GpuIcc),
            }) as Backend)
        })?;
        Ok(Self {
            renderer_outputs: true,
            ..queue
        })
    }

    /// Construct a worker-local backend; callbacks may block only the worker, return owned data.
    /// Custom backends are readback-only: DMA_BUF, GPU and managed ICC jobs are refused.
    pub fn with_factory<F, R>(mode: FrameQueueMode, factory: F) -> Result<Self, VectorQueueError>
    where
        F: FnOnce() -> Result<R, VectorQueueError> + Send + 'static,
        R: FnMut(&VectorScene) -> Result<VectorFrame, VectorQueueError> + 'static,
    {
        Self::with_backend_factory(mode, move || {
            let mut render = factory()?;
            Ok(Box::new(move |scene: &VectorScene, kind| match kind {
                OutputKind::Readback => render(scene).map(VectorOutput::Readback),
                OutputKind::ManagedIcc(..) => Err(VectorQueueError::ManagedIccBackendUnsupported),
                #[cfg(target_os = "linux")]
                OutputKind::DmaBuf(..) => Err(VectorQueueError::DmaBufBackendUnsupported),
                #[cfg(target_os = "linux")]
                OutputKind::GpuIcc(..) => Err(VectorQueueError::GpuIccBackendUnsupported),
            }) as Backend)
        })
    }

    fn with_backend_factory<F>(mode: FrameQueueMode, factory: F) -> Result<Self, VectorQueueError>
    where
        F: FnOnce() -> Result<Backend, VectorQueueError> + Send + 'static,
    {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                next_id: 0,
                queued: VecDeque::new(),
                running: None,
                admission: Vec::new(),
            }),
            ready: Condvar::new(),
            closing: AtomicBool::new(false),
            mode,
        });
        let worker_shared = shared.clone();
        let worker = thread::Builder::new()
            .name("hex-toolkit-vector-render".into())
            .spawn(move || {
                // A panicking backend must still complete every accepted future.
                let outcome =
                    catch_unwind(AssertUnwindSafe(|| run_worker(&worker_shared, factory)));
                if outcome.is_err() {
                    worker_shared.terminate(|| VectorQueueError::WorkerPanicked);
                }
            })
            .map_err(VectorQueueError::WorkerSpawn)?;
        Ok(Self {
            owner: Arc::new(Owner {
                shared,
                worker: Mutex::new(Some(worker)),
            }),
            renderer_outputs: false,
        })
    }

    /// Nonblocking admission; newest-pending replacement preserves running work.
    /// Scene/result destructors and wakers run after releasing queue locks.
    pub fn submit(
        &self,
        scene: Arc<VectorScene>,
    ) -> Result<VectorFrameFuture, VectorSubmissionError> {
        self.submit_kind(scene, OutputKind::Readback, |output| match output {
            VectorOutput::Readback(frame) => Some(frame),
            _ => None,
        })
    }

    /// Queue explicit final ICC encoding on the worker; custom factories reject before admission.
    /// CpuFinal bypasses GPU packing; FIFO/LatestPending apply.
    pub fn submit_managed_icc(
        &self,
        scene: Arc<VectorScene>,
        output_profile: Arc<IccProfile>,
        policy: ManagedVectorFinalPolicy,
    ) -> Result<VectorManagedIccFuture, VectorSubmissionError> {
        if !self.renderer_outputs {
            return Err(VectorSubmissionError {
                error: VectorQueueError::ManagedIccBackendUnsupported,
                scene,
            });
        }
        let kind = OutputKind::ManagedIcc(output_profile, policy);
        self.submit_kind(scene, kind, |output| match output {
            VectorOutput::ManagedIcc(frame) => Some(frame),
            _ => None,
        })
    }

    /// Queue native-only RGBA export on the selected Renderer; Vulkan errors are typed, never
    /// CPU FD results.
    #[cfg(target_os = "linux")]
    pub fn submit_dma_buf(
        &self,
        scene: Arc<VectorScene>,
    ) -> Result<VectorDmaBufFuture, VectorSubmissionError> {
        self.submit_dma_buf_with_format(scene, VulkanDmaBufFormat::Rgba8888)
    }

    /// Queue export with the exact native byte layout. Custom readback factories reject every
    /// DMA_BUF format when the job runs.
    #[cfg(target_os = "linux")]
    pub fn submit_dma_buf_with_format(
        &self,
        scene: Arc<VectorScene>,
        format: VulkanDmaBufFormat,
    ) -> Result<VectorDmaBufFuture, VectorSubmissionError> {
        self.submit_kind(scene, OutputKind::DmaBuf(format, None), dma_buf_output)
    }

    /// Queue the immutable matrix/TRC final output on the native render worker; no CPU
    /// encoding or FD fallback.
    #[cfg(target_os = "linux")]
    pub fn submit_dma_buf_with_icc(
        &self,
        scene: Arc<VectorScene>,
        format: VulkanDmaBufFormat,
        output: &VulkanDmaBufIccOutput,
    ) -> Result<VectorDmaBufFuture, VectorSubmissionError> {
        let kind = OutputKind::DmaBuf(format, Some(output.clone()));
        self.submit_kind(scene, kind, dma_buf_output)
    }

    /// Queue GPU ICC final encoding with RGBA readback on the Renderer worker; custom factories
    /// reject before admission. No CPU ICC substitution, export or presentation.
    #[cfg(target_os = "linux")]
    pub fn submit_gpu_icc(
        &self,
        scene: Arc<VectorScene>,
        output: VulkanDmaBufIccOutput,
    ) -> Result<VectorIccFuture, VectorSubmissionError> {
        if !self.renderer_outputs {
            return Err(VectorSubmissionError {
                error: VectorQueueError::GpuIccBackendUnsupported,
                scene,
            });
        }
        self.submit_kind(scene, OutputKind::GpuIcc(output), |output| match output {
            VectorOutput::GpuIcc(frame) => Some(frame),
            _ => None,
        })
    }

    fn submit_kind<T>(
        &self,
        scene: Arc<VectorScene>,
        kind: OutputKind,
        extract: fn(VectorOutput) -> Option<T>,
    ) -> Result<VectorJobFuture<T>, VectorSubmissionError> {
        let shared = &self.owner.shared;
        let mut state = lock(&shared.state);
        if shared.closing.load(Ordering::Acquire) {
            return Err(VectorSubmissionError {
                error: VectorQueueError::Closed,
                scene,
            });
        }
        let replacing = shared.mode == FrameQueueMode::LatestPending && !state.queued.is_empty();
        let occupied = state.queued.len() + usize::from(state.running.is_some());
        if !replacing && occupied >= MAX_VECTOR_FRAMES {
            return Err(VectorSubmissionError {
                error: VectorQueueError::Backpressure,
                scene,
            });
        }
        let completion = Arc::new(Mutex::new(Completion {
            status: FrameStatus::Queued,
            result: None,
            waker: None,
            scheduling_fault: false,
        }));
        let retired = if replacing {
            state.queued.pop_front()
        } else {
            None
        };
        state.next_id += 1;
        let id = state.next_id;
        state.queued.push_back(Job {
            id,
            scene,
            kind,
            completion: completion.clone(),
        });
        shared.ready.notify_one();
        drop(state);
        if let Some(retired) = retired {
            complete(&retired.completion, Err(VectorQueueError::Superseded));
        }
        Ok(VectorJobFuture {
            id,
            shared: Arc::downgrade(shared),
            completion,
            extract,
            output: PhantomData,
        })
    }

    /// Observe admission capacity without reserving a slot or retaining the owner.
    /// Later submissions can win; retry on Backpressure.
    pub fn wait_for_capacity(&self) -> Result<VectorAdmissionFuture, VectorAdmissionError> {
        let shared = &self.owner.shared;
        let completion = Arc::new(Mutex::new(AdmissionCompletion {
            result: None,
            taken: false,
            waker: None,
            scheduling_fault: false,
        }));
        let mut state = lock(&shared.state);
        if shared.closing.load(Ordering::Acquire) {
            return Err(VectorAdmissionError::Closed);
        }
        if shared.admission_available(&state) {
            lock(&completion).result = Some(Ok(()));
        } else {
            state.admission.retain(|weak| weak.strong_count() != 0);
            state.admission.push(Arc::downgrade(&completion));
        }
        drop(state);
        Ok(VectorAdmissionFuture {
            shared: Arc::downgrade(shared),
            completion,
        })
    }

    /// Request shutdown; already-running dispatch completes without rollback.
    pub fn request_shutdown(&self) {
        self.owner.shared.shutdown();
    }

    pub fn is_closed(&self) -> bool {
        self.owner.shared.closing.load(Ordering::Acquire)
    }

    /// Join only an already-finished worker; returns false while driver work remains.
    pub fn try_join(&self) -> Result<bool, VectorQueueError> {
        let mut worker = lock(&self.owner.worker);
        if worker.as_ref().is_some_and(|handle| !handle.is_finished()) {
            return Ok(false);
        }
        match worker.take().map(JoinHandle::join) {
            Some(Err(_)) => Err(VectorQueueError::WorkerPanicked),
            _ => Ok(true),
        }
    }
}

#[cfg(target_os = "linux")]
fn dma_buf_output(output: VectorOutput) -> Option<VulkanDmaBufFrame> {
    match output {
        VectorOutput::DmaBuf(frame) => Some(frame),
        _ => None,
    }
}

fn run_worker<F>(shared: &Shared, factory: F)
where
    F: FnOnce() -> Result<Backend, VectorQueueError>,
{
    let mut render = match factory() {
        Ok(render) => render,
        Err(error) => {
            let error = Arc::new(error);
            shared.terminate(|| VectorQueueError::InitializationFailed(error.clone()));
            return;
        }
    };
    loop {
        let job = {
            let mut state = lock(&shared.state);
            while state.queued.is_empty() && !shared.closing.load(Ordering::Acquire) {
                state = shared
                    .ready
                    .wait(state)
                    .unwrap_or_else(|error| error.into_inner());
            }
            if shared.closing.load(Ordering::Acquire) {
                break;
            }
            let Some(job) = state.queued.pop_front() else {
                continue;
            };
            let mut completion = lock(&job.completion);
            if completion.status != FrameStatus::Queued {
                drop(completion);
                let wakers = shared.release_admission(&mut state);
                drop(state);
                wake_all(wakers);
                continue;
            }
            completion.status = FrameStatus::Running;
            drop(completion);
            state.running = Some(job.completion.clone());
            job
        };
        let result = render(&job.scene, job.kind);
        // Retain the admission slot until its once-only result is stored.
        complete(&job.completion, result);
        let wakers = {
            let mut state = lock(&shared.state);
            state.running = None;
            shared.release_admission(&mut state)
        };
        wake_all(wakers);
    }
    shared.terminate(|| VectorQueueError::Closed);
}

/// Capacity-observer failure; no scene or native work was accepted by this API.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VectorAdmissionError {
    Closed,
    AlreadyTaken,
}

impl fmt::Display for VectorAdmissionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "vector admission observation failed: {self:?}")
    }
}

impl std::error::Error for VectorAdmissionError {}

/// Once-owned advisory capacity observation with weak queue ownership; drop unregisters only
/// this observer. Capacity is no reservation; retry on Backpressure.
pub struct VectorAdmissionFuture {
    shared: Weak<Shared>,
    completion: Arc<Mutex<AdmissionCompletion>>,
}

impl VectorAdmissionFuture {
    fn unregister(&self) {
        let Some(shared) = self.shared.upgrade() else {
            return;
        };
        let weak = Arc::downgrade(&self.completion);
        lock(&shared.state)
            .admission
            .retain(|existing| !Weak::ptr_eq(existing, &weak));
    }
}

impl Future for VectorAdmissionFuture {
    type Output = Result<(), VectorAdmissionError>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let mut cloned = None;
        if lock(&self.completion).result.is_none() {
            cloned = Some(waker_hook(|| context.waker().clone()));
        }
        let (result, retired) = {
            let mut completion = lock(&self.completion);
            if completion.taken {
                drop(completion);
                retire_waker(&self.completion, cloned.flatten(), false);
                return Poll::Ready(Err(VectorAdmissionError::AlreadyTaken));
            }
            let Some(result) = completion.result.take() else {
                let AdmissionCompletion {
                    waker,
                    scheduling_fault,
                    ..
                } = &mut *completion;
                let stale = register_waker(scheduling_fault, waker, cloned.flatten());
                drop(completion);
                retire_waker(&self.completion, stale, false);
                return Poll::Pending;
            };
            completion.taken = true;
            let retired = [completion.waker.take(), cloned.flatten()];
            (result, retired)
        };
        for waker in retired {
            retire_waker(&self.completion, waker, false);
        }
        self.unregister();
        Poll::Ready(result)
    }
}

impl VectorAdmissionFuture {
    /// Sticky bit: a waker hook (clone, wake or disposal) of this observer unwound and was
    /// contained; the observation result is unaffected but a lost wake may need a repoll.
    pub fn scheduling_fault(&self) -> bool {
        lock(&self.completion).scheduling_fault
    }
}

impl Drop for VectorAdmissionFuture {
    fn drop(&mut self) {
        self.unregister();
        let waker = lock(&self.completion).waker.take();
        retire_waker(&self.completion, waker, false);
    }
}

/// Once-only owned completion of one queued job; Drop cancels queued execution only.
pub struct VectorJobFuture<T> {
    id: u64,
    shared: Weak<Shared>,
    completion: Arc<Mutex<Completion>>,
    extract: fn(VectorOutput) -> Option<T>,
    output: PhantomData<fn() -> T>,
}

/// Readback completion with the selected backend's frame.
pub type VectorFrameFuture = VectorJobFuture<VectorFrame>;
/// Managed ICC final output; technique and packing status stay in the frame.
pub type VectorManagedIccFuture = VectorJobFuture<ManagedVectorFinalFrame>;
/// Native DMA_BUF completion; ready results keep their FD/image independent of the worker.
#[cfg(target_os = "linux")]
pub type VectorDmaBufFuture = VectorJobFuture<VulkanDmaBufFrame>;
/// GPU ICC readback completion; running GPU work stays worker-owned, with no rollback.
#[cfg(target_os = "linux")]
pub type VectorIccFuture = VectorJobFuture<GpuIccVectorFrame>;

impl<T> VectorJobFuture<T> {
    pub fn status(&self) -> FrameStatus {
        lock(&self.completion).status
    }

    /// Sticky one-bit diagnosis: a caller waker hook of this job (clone, wake, replaced or final
    /// disposal) unwound and was contained. Results and running work are never replaced.
    pub fn scheduling_fault(&self) -> bool {
        lock(&self.completion).scheduling_fault
    }

    /// Cancel queued work only; already running rendering must finish normally.
    pub fn cancel(&self) -> bool {
        let waker = {
            let mut completion = lock(&self.completion);
            if completion.status != FrameStatus::Queued {
                return false;
            }
            completion.status = FrameStatus::Completed;
            completion.result = Some(Err(VectorQueueError::Cancelled));
            completion.waker.take()
        };
        let removed = self.shared.upgrade().and_then(|shared| {
            let mut state = lock(&shared.state);
            let index = state.queued.iter().position(|job| job.id == self.id)?;
            let removed = state.queued.remove(index);
            let wakers = shared.release_admission(&mut state);
            drop(state);
            wake_all(wakers);
            removed
        });
        drop(removed);
        retire_waker(&self.completion, waker, true);
        true
    }
}

impl<T> Future for VectorJobFuture<T> {
    type Output = Result<T, VectorQueueError>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let mut cloned = None;
        if matches!(
            lock(&self.completion).status,
            FrameStatus::Queued | FrameStatus::Running
        ) {
            cloned = Some(waker_hook(|| context.waker().clone()));
        }
        let (result, retired) = {
            let mut completion = lock(&self.completion);
            match completion.status {
                FrameStatus::Taken => {
                    drop(completion);
                    retire_waker(&self.completion, cloned.flatten(), false);
                    return Poll::Ready(Err(VectorQueueError::AlreadyTaken));
                }
                FrameStatus::Completed => {
                    completion.status = FrameStatus::Taken;
                    let retired = [completion.waker.take(), cloned.flatten()];
                    (completion.result.take(), retired)
                }
                _ => {
                    let Completion {
                        waker,
                        scheduling_fault,
                        ..
                    } = &mut *completion;
                    let stale = register_waker(scheduling_fault, waker, cloned.flatten());
                    drop(completion);
                    retire_waker(&self.completion, stale, false);
                    return Poll::Pending;
                }
            }
        };
        for waker in retired {
            retire_waker(&self.completion, waker, false);
        }
        // Each future only receives the output kind it submitted.
        Poll::Ready(match result {
            Some(Ok(output)) => Ok((self.extract)(output).expect("submitted output kind")),
            Some(Err(error)) => Err(error),
            None => Err(VectorQueueError::AlreadyTaken),
        })
    }
}

impl<T> Drop for VectorJobFuture<T> {
    fn drop(&mut self) {
        self.cancel();
        let waker = lock(&self.completion).waker.take();
        retire_waker(&self.completion, waker, false);
    }
}
