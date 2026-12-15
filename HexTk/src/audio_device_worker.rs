//! Module: hex_toolkit::audio_device_worker
//! Purpose: Own asynchronous requests for one native control descriptor.
//! Created: 2026-10-05
//! Architecture: Caller factory and serialized AudioControlDevice calls run on
//! one worker thread; futures retain owned results and weak queue references.
use crate::audio_device::{
    AudioControlCurrentChannelMap, AudioControlDevice, AudioControlEnumeratedItem,
    AudioControlEventRead, AudioControlEventReport, AudioControlId, AudioControlInfo,
    AudioControlLockAction, AudioControlPcmAssociation, AudioControlPcmEndpointId,
    AudioControlPcmEndpointInfo, AudioControlPcmProbe, AudioControlProtocol, AudioControlTlv,
    AudioControlValues, AudioDeviceCard, AudioDeviceError,
};
use std::collections::VecDeque;
use std::error::Error;
use std::fmt;
use std::future::Future;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::task::{Context, Poll, Waker};
use std::thread;

/// Queued plus running requests admitted by one control worker; completed replies hold no slot.
pub const MAX_AUDIO_DEVICE_REQUESTS: usize = 16;

/// A complete owned request, serialized on the native control worker. Each variant runs the
/// AudioControlDevice method of the same name; a dispatched lock change cannot be undone.
#[derive(Debug)]
pub enum AudioDeviceRequest {
    ChangeControlLock {
        id: AudioControlId,
        action: AudioControlLockAction,
    },
    SubscribeEvents(bool),
    ReadEvents {
        limit: usize,
    },
    /// AudioControlDevice::read_event_report; the reply forwards the original owned report.
    ReadEventReport {
        limit: usize,
    },
    /// Return card/protocol metadata cached when the descriptor opened.
    CardInfo,
    ListControls,
    ListPcmEndpoints,
    PcmEndpointInfo {
        id: AudioControlPcmEndpointId,
        subdevice: u32,
    },
    ControlInfo(AudioControlId),
    EnumeratedItem {
        id: AudioControlId,
        index: u32,
    },
    ReadControl(AudioControlId),
    ReadControlTlv(AudioControlId),
    ReadChannelMapTlv(AudioControlId),
    ReadChannelMap {
        id: AudioControlId,
        association: AudioControlPcmAssociation,
    },
    WriteControl {
        id: AudioControlId,
        values: AudioControlValues,
    },
}

/// Owned response transferred to a future consumer exactly once. ControlLock carries the
/// metadata read back after the lock change; Values carries reads or write readback.
#[derive(Debug)]
pub enum AudioDeviceReply {
    ControlLock(AudioControlInfo),
    EventsSubscribed(bool),
    Events(AudioControlEventRead),
    EventReport(AudioControlEventReport),
    CardInfo {
        card: AudioDeviceCard,
        protocol: AudioControlProtocol,
    },
    Controls(Vec<AudioControlId>),
    PcmEndpoints(Vec<AudioControlPcmProbe>),
    PcmEndpointInfo(AudioControlPcmEndpointInfo),
    ControlInfo(AudioControlInfo),
    EnumeratedItem(AudioControlEnumeratedItem),
    Values(AudioControlValues),
    ControlTlv(AudioControlTlv),
    CurrentChannelMap(AudioControlCurrentChannelMap),
}

/// Terminal request outcome errors, distinct from submission rejection.
#[derive(Debug)]
pub enum AudioDeviceWorkerError {
    /// Native failure; WriteIndeterminate is preserved without claiming rollback.
    Device(AudioDeviceError),
    /// Cancellation removed the request before the worker dispatched it.
    Cancelled,
    /// The last owning queue handle dropped before dispatch.
    WorkerDropped,
    /// The caller factory failed; one owned error is shared with waiting requests.
    InitializationFailed(Arc<AudioDeviceError>),
    /// The factory or a worker operation panicked; a dispatched write may have changed
    /// external hardware state.
    WorkerPanicked,
}

impl fmt::Display for AudioDeviceWorkerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Device(source) => write!(formatter, "native audio request failed: {source}"),
            Self::InitializationFailed(source) => {
                write!(formatter, "audio device initialization failed: {source}")
            }
            other => write!(formatter, "audio control worker error: {other:?}"),
        }
    }
}

impl Error for AudioDeviceWorkerError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Device(source) => Some(source),
            Self::InitializationFailed(source) => Some(source.as_ref()),
            _ => None,
        }
    }
}

/// Why an owned request was not admitted to the queue.
#[derive(Clone, Debug)]
pub enum AudioDeviceRejection {
    /// Owning handles have closed the queue.
    Closed,
    /// Queued plus running requests already fill MAX_AUDIO_DEVICE_REQUESTS.
    Backpressure,
    InitializationFailed(Arc<AudioDeviceError>),
    WorkerPanicked,
}

/// Rejection preserving the complete unexecuted request for its caller.
#[derive(Debug)]
pub struct AudioDeviceSubmissionError {
    request: AudioDeviceRequest,
    reason: AudioDeviceRejection,
}

impl AudioDeviceSubmissionError {
    pub fn request(&self) -> &AudioDeviceRequest {
        &self.request
    }

    pub fn reason(&self) -> &AudioDeviceRejection {
        &self.reason
    }

    pub fn into_parts(self) -> (AudioDeviceRequest, AudioDeviceRejection) {
        (self.request, self.reason)
    }
}

type CompletionResult = Result<AudioDeviceReply, AudioDeviceWorkerError>;

#[derive(Default)]
struct Completion {
    result: Option<CompletionResult>,
    waker: Option<Waker>,
}

type SharedCompletion = Arc<Mutex<Completion>>;

struct WorkItem {
    id: u64,
    request: AudioDeviceRequest,
    completion: SharedCompletion,
}

#[derive(Clone)]
enum Failure {
    OwnerDropped,
    Initialization(Arc<AudioDeviceError>),
    Panicked,
}

impl Failure {
    fn outcome(&self) -> AudioDeviceWorkerError {
        match self {
            Self::OwnerDropped => AudioDeviceWorkerError::WorkerDropped,
            Self::Initialization(source) => {
                AudioDeviceWorkerError::InitializationFailed(source.clone())
            }
            Self::Panicked => AudioDeviceWorkerError::WorkerPanicked,
        }
    }

    fn rejection(&self) -> AudioDeviceRejection {
        match self {
            Self::OwnerDropped => AudioDeviceRejection::Closed,
            Self::Initialization(source) => {
                AudioDeviceRejection::InitializationFailed(source.clone())
            }
            Self::Panicked => AudioDeviceRejection::WorkerPanicked,
        }
    }
}

#[derive(Default)]
struct Queue {
    pending: VecDeque<WorkItem>,
    running: bool,
    next_id: u64,
    failure: Option<Failure>,
}

#[derive(Default)]
struct Shared {
    queue: Mutex<Queue>,
    ready: Condvar,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Store the terminal result and wake the waiting task outside the completion lock.
fn finish(completion: &SharedCompletion, result: CompletionResult) {
    let waker = {
        let mut completion = lock(completion);
        completion.result = Some(result);
        completion.waker.take()
    };
    if let Some(waker) = waker {
        waker.wake();
    }
}

/// Close the queue with failure (the first failure wins) and complete all pending requests.
fn stop(shared: &Shared, failure: Failure) {
    let (pending, failure) = {
        let mut queue = lock(&shared.queue);
        let failure = queue.failure.get_or_insert(failure).clone();
        (std::mem::take(&mut queue.pending), failure)
    };
    shared.ready.notify_all();
    for item in pending {
        finish(&item.completion, Err(failure.outcome()));
    }
}

struct Owner {
    shared: Arc<Shared>,
}

impl Drop for Owner {
    fn drop(&mut self) {
        stop(&self.shared, Failure::OwnerDropped);
    }
}

/// Shared admission owner of one serialized native control worker; the worker never owns it.
/// Last-owner drop rejects queued work and detaches without joining; dispatched work is not undone.
#[derive(Clone)]
pub struct AudioDeviceWorker {
    owner: Arc<Owner>,
}

/// Weak admission reference for UI callbacks without retaining queue ownership.
#[derive(Clone)]
pub struct WeakAudioDeviceWorker {
    owner: Weak<Owner>,
}

impl WeakAudioDeviceWorker {
    pub fn upgrade(&self) -> Option<AudioDeviceWorker> {
        self.owner
            .upgrade()
            .map(|owner| AudioDeviceWorker { owner })
    }
}

impl AudioDeviceWorker {
    /// Start a worker running the caller's factory on its own thread; requests wait for its
    /// outcome. Dropping all owners cannot interrupt a running factory.
    pub fn new(
        factory: impl FnOnce() -> Result<AudioControlDevice, AudioDeviceError> + Send + 'static,
    ) -> io::Result<Self> {
        let shared = Arc::new(Shared::default());
        let owner = Arc::new(Owner {
            shared: shared.clone(),
        });
        thread::Builder::new()
            .name("hex-toolkit-audio-control".to_owned())
            .spawn(move || run_worker(shared, factory))?;
        Ok(Self { owner })
    }

    pub fn downgrade(&self) -> WeakAudioDeviceWorker {
        WeakAudioDeviceWorker {
            owner: Arc::downgrade(&self.owner),
        }
    }

    /// Admit an owned request, or return it unexecuted when the queue is closed.
    pub fn submit(
        &self,
        request: AudioDeviceRequest,
    ) -> Result<AudioDeviceFuture, AudioDeviceSubmissionError> {
        let completion = SharedCompletion::default();
        let id = {
            let mut queue = lock(&self.owner.shared.queue);
            if let Some(failure) = &queue.failure {
                return Err(AudioDeviceSubmissionError {
                    request,
                    reason: failure.rejection(),
                });
            }
            if queue.pending.len() + usize::from(queue.running) >= MAX_AUDIO_DEVICE_REQUESTS {
                return Err(AudioDeviceSubmissionError {
                    request,
                    reason: AudioDeviceRejection::Backpressure,
                });
            }
            queue.next_id += 1;
            let id = queue.next_id;
            queue.pending.push_back(WorkItem {
                id,
                request,
                completion: completion.clone(),
            });
            id
        };
        self.owner.shared.ready.notify_one();
        Ok(AudioDeviceFuture {
            id,
            shared: Arc::downgrade(&self.owner.shared),
            completion,
        })
    }
}

fn execute(
    device: &mut AudioControlDevice,
    request: AudioDeviceRequest,
) -> Result<AudioDeviceReply, AudioDeviceError> {
    use AudioDeviceReply as Reply;
    use AudioDeviceRequest as Request;
    match request {
        Request::ChangeControlLock { id, action } => device
            .change_control_lock(&id, action)
            .map(Reply::ControlLock),
        Request::SubscribeEvents(enabled) => {
            device.set_events_subscribed(enabled)?;
            Ok(Reply::EventsSubscribed(device.events_subscribed()))
        }
        Request::ReadEvents { limit } => device.read_events(limit).map(Reply::Events),
        Request::ReadEventReport { limit } => {
            device.read_event_report(limit).map(Reply::EventReport)
        }
        Request::CardInfo => Ok(Reply::CardInfo {
            card: device.card_info().clone(),
            protocol: device.protocol(),
        }),
        Request::ListControls => device.list_controls().map(Reply::Controls),
        Request::ListPcmEndpoints => device.list_pcm_endpoints().map(Reply::PcmEndpoints),
        Request::PcmEndpointInfo { id, subdevice } => device
            .pcm_endpoint_info(&id, subdevice)
            .map(Reply::PcmEndpointInfo),
        Request::ControlInfo(id) => device.control_info(&id).map(Reply::ControlInfo),
        Request::EnumeratedItem { id, index } => device
            .enumerated_item(&id, index)
            .map(Reply::EnumeratedItem),
        Request::ReadControl(id) => device.read_control(&id).map(Reply::Values),
        Request::ReadControlTlv(id) => device.read_control_tlv(&id).map(Reply::ControlTlv),
        Request::ReadChannelMapTlv(id) => device.read_channel_map_tlv(&id).map(Reply::ControlTlv),
        Request::ReadChannelMap { id, association } => device
            .read_channel_map(&id, association)
            .map(Reply::CurrentChannelMap),
        Request::WriteControl { id, values } => {
            device.write_control(&id, &values).map(Reply::Values)
        }
    }
}

/// Worker thread body. Factory and request panics are caught here so that waiting futures
/// complete with WorkerPanicked instead of hanging on a dead thread.
fn run_worker(
    shared: Arc<Shared>,
    factory: impl FnOnce() -> Result<AudioControlDevice, AudioDeviceError>,
) {
    if lock(&shared.queue).failure.is_some() {
        return;
    }
    let mut device = match catch_unwind(AssertUnwindSafe(factory)) {
        Ok(Ok(device)) => device,
        Ok(Err(source)) => return stop(&shared, Failure::Initialization(Arc::new(source))),
        Err(_) => return stop(&shared, Failure::Panicked),
    };
    loop {
        let item = {
            let mut queue = lock(&shared.queue);
            loop {
                if queue.failure.is_some() {
                    return;
                }
                if let Some(item) = queue.pending.pop_front() {
                    queue.running = true;
                    break item;
                }
                queue = shared
                    .ready
                    .wait(queue)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        };
        let outcome = catch_unwind(AssertUnwindSafe(|| execute(&mut device, item.request)));
        lock(&shared.queue).running = false;
        match outcome {
            Ok(result) => finish(
                &item.completion,
                result.map_err(AudioDeviceWorkerError::Device),
            ),
            Err(_) => {
                finish(
                    &item.completion,
                    Err(AudioDeviceWorkerError::WorkerPanicked),
                );
                return stop(&shared, Failure::Panicked);
            }
        }
    }
}

/// Completion future with weak queue ownership; the terminal response transfers once.
/// Drop cancels only while queued; after dispatch it just relinquishes the result.
pub struct AudioDeviceFuture {
    id: u64,
    shared: Weak<Shared>,
    completion: SharedCompletion,
}

impl AudioDeviceFuture {
    /// Remove queued work before dispatch, completing it with Cancelled; running or completed
    /// requests return false.
    pub fn cancel(&self) -> bool {
        let Some(shared) = self.shared.upgrade() else {
            return false;
        };
        let item = {
            let mut queue = lock(&shared.queue);
            let index = queue.pending.iter().position(|item| item.id == self.id);
            index.and_then(|index| queue.pending.remove(index))
        };
        let Some(item) = item else { return false };
        finish(&item.completion, Err(AudioDeviceWorkerError::Cancelled));
        true
    }
}

impl Future for AudioDeviceFuture {
    type Output = CompletionResult;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let mut completion = lock(&self.completion);
        if let Some(result) = completion.result.take() {
            return Poll::Ready(result);
        }
        if completion
            .waker
            .as_ref()
            .is_none_or(|waker| !waker.will_wake(context.waker()))
        {
            completion.waker = Some(context.waker().clone());
        }
        Poll::Pending
    }
}

impl Drop for AudioDeviceFuture {
    fn drop(&mut self) {
        self.cancel();
    }
}
