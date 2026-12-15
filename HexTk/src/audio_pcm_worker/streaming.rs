//! Module: hex_toolkit::audio_pcm_worker::streaming
//! Purpose: Feed owned interleaved or planar suffixes using native PCM readiness.
//! Created: 2026-10-05
//! Architecture: The FIFO worker owns buffers and native calls; an interrupt socket
//! wakes readiness waits on cancellation/shutdown. Running is required, with no
//! automatic recovery; accepted frames, valid capture data and audibility differ.
use super::{
    AudioPcmFuture, AudioPcmWorkerError, AudioPcmWorkerReply, AudioPcmWorkerRequest, Shared,
};
use crate::audio_pcm::{
    AudioPcmDirection, AudioPcmError, AudioPcmReadiness, AudioPcmState, AudioPcmStream,
    AudioPcmTransfer,
};
use std::future::Future;
use std::io;
#[cfg(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
))]
use std::io::{Read, Write};
#[cfg(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
))]
use std::os::unix::net::UnixStream;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

/// Why the worker stopped feeding the original sample request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPcmStreamingTermination {
    /// Not yet dispatched; frame counts remain zero.
    Unexecuted,
    /// Every requested frame received a confirmed native transfer count.
    AllTransferred,
    /// Cancellation stopped further calls; previously transferred frames remain committed.
    Cancelled,
    /// Admission shutdown stopped further calls; native buffered data may remain.
    WorkerStopped,
    /// Native error/state/xrun/suspend/disconnect interrupted the request.
    NativeBoundary,
    /// Readiness did not reserve capacity and the next transfer made no progress.
    NoProgressAfterReadiness,
    /// Signal interruption stopped readiness wait without an automatic retry.
    ReadinessInterrupted,
    /// Readiness/interrupt descriptor failed; accepted prefixes remain historical.
    ReadinessFailure,
    /// Scheduling/initialization failed; original worker error stays owned.
    WorkerFailure,
}

/// Native frame accounting for this original buffer, without audibility/xrun inference.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioPcmStreamingProgress {
    pub requested_frames: usize,
    /// Confirmed playback-accepted or capture-consumed native frames, including
    /// captured frames subsequently rejected by float-content validation.
    pub confirmed_frames: usize,
    /// Usable capture prefix before an invalid capture block, or confirmed playback prefix.
    pub validated_frames: usize,
    pub termination: AudioPcmStreamingTermination,
}

/// Original sample storage and last native result plus frame totals. A native Frames count in
/// the reply covers only the last suffix call; progress holds the totals.
#[derive(Debug)]
pub struct AudioPcmStreamingCompletion {
    pub reply: AudioPcmWorkerReply,
    /// An errored capture suffix may be modified beyond the validated prefix.
    pub progress: AudioPcmStreamingProgress,
}

/// Scheduling failure preserving the original owned request/error.
#[derive(Debug)]
pub struct AudioPcmStreamingFailure {
    pub source: AudioPcmWorkerError,
    pub progress: AudioPcmStreamingProgress,
}

/// Cancellation reports request acceptance, never reversal of native transfers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPcmStreamingCancellation {
    /// Removed while queued; no driver dispatch for this request occurred.
    Queued,
    /// Stop flag and readiness wake requested; an in-flight call can still commit.
    StopRequested,
    /// Already requested or completed; this does not certify hardware silence.
    AlreadyRequestedOrComplete,
}

pub(super) struct State {
    cancelled: AtomicBool,
    finished: AtomicBool,
    progress: Mutex<AudioPcmStreamingProgress>,
}

impl State {
    pub(super) fn new(requested_frames: usize) -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            progress: Mutex::new(AudioPcmStreamingProgress {
                requested_frames,
                confirmed_frames: 0,
                validated_frames: 0,
                termination: AudioPcmStreamingTermination::Unexecuted,
            }),
        }
    }

    fn snapshot(&self) -> AudioPcmStreamingProgress {
        *super::lock(&self.progress)
    }

    fn stop(&self, termination: AudioPcmStreamingTermination) {
        super::lock(&self.progress).termination = termination;
        self.finished.store(true, Ordering::Release);
    }

    fn advance(&self, frames: usize, valid: bool) {
        let mut progress = super::lock(&self.progress);
        progress.confirmed_frames += frames;
        if valid {
            progress.validated_frames += frames;
        }
    }
}

pub(super) struct Wake {
    #[cfg(all(
        target_os = "linux",
        target_arch = "x86_64",
        target_pointer_width = "64"
    ))]
    reader: UnixStream,
    #[cfg(all(
        target_os = "linux",
        target_arch = "x86_64",
        target_pointer_width = "64"
    ))]
    writer: Mutex<Option<UnixStream>>,
    armed: AtomicBool,
    failure: Mutex<Option<io::ErrorKind>>,
}

impl Wake {
    pub(super) fn new() -> io::Result<Self> {
        #[cfg(all(
            target_os = "linux",
            target_arch = "x86_64",
            target_pointer_width = "64"
        ))]
        {
            let (reader, writer) = UnixStream::pair()?;
            reader.set_nonblocking(true)?;
            writer.set_nonblocking(true)?;
            Ok(Self {
                reader,
                writer: Mutex::new(Some(writer)),
                armed: AtomicBool::new(false),
                failure: Mutex::new(None),
            })
        }
        #[cfg(not(all(
            target_os = "linux",
            target_arch = "x86_64",
            target_pointer_width = "64"
        )))]
        {
            Ok(Self {
                armed: AtomicBool::new(false),
                failure: Mutex::new(None),
            })
        }
    }

    pub(super) fn signal(&self) {
        if self.armed.swap(true, Ordering::AcqRel) {
            return;
        }
        #[cfg(all(
            target_os = "linux",
            target_arch = "x86_64",
            target_pointer_width = "64"
        ))]
        {
            let mut writer = super::lock(&self.writer);
            let Some(stream) = writer.as_mut() else {
                return;
            };
            let kind = match stream.write(&[1]) {
                Ok(1) => return,
                Err(source) if source.kind() == io::ErrorKind::WouldBlock => return,
                Ok(_) => io::ErrorKind::WriteZero,
                Err(source) => source.kind(),
            };
            // Closing the unique writer wakes the reader with EOF/HUP.
            drop(writer.take());
            super::lock(&self.failure).get_or_insert(kind);
        }
    }

    fn wait(&self, stream: &mut AudioPcmStream) -> Result<AudioPcmReadiness, AudioPcmError> {
        if super::lock(&self.failure).is_some() {
            return Err(self.failure_error("PCM readiness interrupt"));
        }
        #[cfg(all(
            target_os = "linux",
            target_arch = "x86_64",
            target_pointer_width = "64"
        ))]
        {
            stream.wait_readiness(&self.reader)
        }
        #[cfg(not(all(
            target_os = "linux",
            target_arch = "x86_64",
            target_pointer_width = "64"
        )))]
        {
            let _ = stream;
            Err(AudioPcmError::UnsupportedPlatform)
        }
    }

    fn failure_error(&self, operation: &'static str) -> AudioPcmError {
        let kind = super::lock(&self.failure).unwrap_or(io::ErrorKind::BrokenPipe);
        AudioPcmError::Io {
            operation,
            source: io::Error::new(kind, "PCM interrupt descriptor unavailable"),
        }
    }

    fn consume(&self) -> Result<(), AudioPcmError> {
        #[cfg(all(
            target_os = "linux",
            target_arch = "x86_64",
            target_pointer_width = "64"
        ))]
        {
            let mut byte = [0; 1];
            let read = (&self.reader).read(&mut byte);
            // Signals publish stop flags before their swap; a signal after this clear observes
            // false and writes a new byte.
            self.armed.swap(false, Ordering::AcqRel);
            match read {
                Ok(1) => Ok(()),
                Ok(_) => Err(AudioPcmError::Io {
                    operation: "read PCM interrupt",
                    source: io::Error::new(io::ErrorKind::BrokenPipe, "interrupt writer closed"),
                }),
                Err(source) => Err(AudioPcmError::Io {
                    operation: "read PCM interrupt",
                    source,
                }),
            }
        }
        #[cfg(not(all(
            target_os = "linux",
            target_arch = "x86_64",
            target_pointer_width = "64"
        )))]
        {
            Err(AudioPcmError::UnsupportedPlatform)
        }
    }
}

/// Once-delivered streaming observer with weak worker admission ownership. Cancellation wakes the
/// wait and stops later suffix calls, not live native calls.
pub struct AudioPcmStreamingFuture {
    inner: AudioPcmFuture,
    state: Arc<State>,
    taken: bool,
}

impl AudioPcmStreamingFuture {
    pub(super) fn new(inner: AudioPcmFuture, state: Arc<State>) -> Self {
        Self {
            inner,
            state,
            taken: false,
        }
    }

    /// Request queued removal or stop at the next worker boundary. A committed
    /// transfer can win the race; the completion returns actual frame counts.
    pub fn cancel(&self) -> AudioPcmStreamingCancellation {
        if self.state.finished.load(Ordering::Acquire)
            || self.state.cancelled.swap(true, Ordering::AcqRel)
        {
            return AudioPcmStreamingCancellation::AlreadyRequestedOrComplete;
        }
        if self.inner.cancel() {
            return AudioPcmStreamingCancellation::Queued;
        }
        if let Some(shared) = self.inner.shared.upgrade() {
            shared.streaming_wake.signal();
        }
        AudioPcmStreamingCancellation::StopRequested
    }
}

impl Future for AudioPcmStreamingFuture {
    type Output = Result<AudioPcmStreamingCompletion, AudioPcmStreamingFailure>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if this.taken {
            return Poll::Ready(Err(AudioPcmStreamingFailure {
                source: AudioPcmWorkerError::AlreadyTaken,
                progress: this.state.snapshot(),
            }));
        }
        let Poll::Ready(result) = Pin::new(&mut this.inner).poll(context) else {
            return Poll::Pending;
        };
        this.taken = true;
        this.state.finished.store(true, Ordering::Release);
        Poll::Ready(match result {
            Ok(reply) => Ok(AudioPcmStreamingCompletion {
                reply,
                progress: this.state.snapshot(),
            }),
            Err(source) => {
                if this.state.snapshot().termination == AudioPcmStreamingTermination::Unexecuted {
                    this.state.stop(match &source {
                        AudioPcmWorkerError::Cancelled { .. } => {
                            AudioPcmStreamingTermination::Cancelled
                        }
                        _ => AudioPcmStreamingTermination::WorkerFailure,
                    });
                }
                Err(AudioPcmStreamingFailure {
                    source,
                    progress: this.state.snapshot(),
                })
            }
        })
    }
}

impl Drop for AudioPcmStreamingFuture {
    // Cancel first so a panicking caller-waker drop cannot skip queued withdrawal.
    fn drop(&mut self) {
        let waker = super::lock(&self.inner.completion).waker.take();
        self.cancel();
        super::drop_isolated(waker);
    }
}

pub(super) fn request_frames(request: &AudioPcmWorkerRequest, channels: usize) -> Option<usize> {
    use AudioPcmWorkerRequest as R;
    let samples = match request {
        R::WriteFloat(buffer) | R::ReadFloat(buffer) => buffer.len(),
        R::WriteInteger(buffer) | R::ReadInteger(buffer) => buffer.len(),
        R::WriteInteger32(buffer)
        | R::ReadInteger32(buffer)
        | R::WritePadded24(buffer)
        | R::ReadPadded24(buffer) => buffer.len(),
        R::WritePacked24(buffer) | R::ReadPacked24(buffer) => buffer.len(),
        R::WriteFloatPlanar(planes) | R::ReadFloatPlanar(planes) => {
            return planes.first().map(Vec::len);
        }
        R::WriteIntegerPlanar(planes) | R::ReadIntegerPlanar(planes) => {
            return planes.first().map(Vec::len);
        }
        R::WriteInteger32Planar(planes)
        | R::ReadInteger32Planar(planes)
        | R::WritePadded24Planar(planes)
        | R::ReadPadded24Planar(planes) => return planes.first().map(Vec::len),
        R::WritePacked24Planar(planes) | R::ReadPacked24Planar(planes) => {
            return planes.first().map(Vec::len);
        }
        _ => return None,
    };
    Some(samples / channels)
}

fn stop_reason(shared: &Shared, state: &State) -> Option<AudioPcmStreamingTermination> {
    if state.cancelled.load(Ordering::Acquire) {
        return Some(AudioPcmStreamingTermination::Cancelled);
    }
    if super::lock(&shared.queue).failure.is_some() {
        return Some(AudioPcmStreamingTermination::WorkerStopped);
    }
    None
}

fn transfer(
    stream: &mut AudioPcmStream,
    request: &mut AudioPcmWorkerRequest,
    frame_offset: usize,
) -> Result<AudioPcmTransfer, AudioPcmError> {
    use AudioPcmWorkerRequest as R;
    // Planar cursors are per-channel frames; interleaved cursors are scalar slots.
    let offset = frame_offset * stream.config().channels;
    match request {
        R::WriteFloat(buffer) => stream.write_f32(&buffer[offset..]),
        R::WriteInteger(buffer) => stream.write_i16(&buffer[offset..]),
        R::ReadFloat(buffer) => stream.read_f32(&mut buffer[offset..]),
        R::ReadInteger(buffer) => stream.read_i16(&mut buffer[offset..]),
        R::WriteInteger32(buffer) => stream.write_i32(&buffer[offset..]),
        R::ReadInteger32(buffer) => stream.read_i32(&mut buffer[offset..]),
        R::WritePadded24(buffer) => stream.write_s24_le(&buffer[offset..]),
        R::ReadPadded24(buffer) => stream.read_s24_le(&mut buffer[offset..]),
        R::WritePacked24(buffer) => stream.write_s24_3le(&buffer[offset..]),
        R::ReadPacked24(buffer) => stream.read_s24_3le(&mut buffer[offset..]),
        _ => super::transfer_planar(stream, request, frame_offset),
    }
}

fn reply(
    request: &mut AudioPcmWorkerRequest,
    outcome: Result<AudioPcmTransfer, AudioPcmError>,
) -> Result<AudioPcmWorkerReply, AudioPcmError> {
    use AudioPcmDirection::{Capture, Playback};
    use AudioPcmWorkerRequest as R;
    macro_rules! reply {
        ($variant:ident, $direction:expr, $buffer:expr) => {
            Ok(AudioPcmWorkerReply::$variant {
                direction: $direction,
                buffer: std::mem::take($buffer),
                outcome,
            })
        };
    }
    match request {
        R::WriteFloat(buffer) => reply!(FloatTransferred, Playback, buffer),
        R::ReadFloat(buffer) => reply!(FloatTransferred, Capture, buffer),
        R::WriteInteger(buffer) => reply!(IntegerTransferred, Playback, buffer),
        R::ReadInteger(buffer) => reply!(IntegerTransferred, Capture, buffer),
        R::WriteInteger32(buffer) => reply!(Integer32Transferred, Playback, buffer),
        R::ReadInteger32(buffer) => reply!(Integer32Transferred, Capture, buffer),
        R::WritePadded24(buffer) => reply!(Padded24Transferred, Playback, buffer),
        R::ReadPadded24(buffer) => reply!(Padded24Transferred, Capture, buffer),
        R::WritePacked24(buffer) => reply!(Packed24Transferred, Playback, buffer),
        R::ReadPacked24(buffer) => reply!(Packed24Transferred, Capture, buffer),
        _ => super::reply_planar(request, outcome),
    }
}

pub(super) fn execute(
    shared: &Shared,
    state: &State,
    stream: &mut AudioPcmStream,
    request: &mut AudioPcmWorkerRequest,
) -> Result<AudioPcmWorkerReply, AudioPcmError> {
    use AudioPcmStreamingTermination as T;
    let requested = state.snapshot().requested_frames;
    let mut last = Ok(AudioPcmTransfer::Frames {
        frames: 0,
        requested_frames: requested,
    });
    if let Some(reason) = stop_reason(shared, state) {
        state.stop(reason);
        return reply(request, last);
    }
    if requested == 0 {
        state.stop(T::AllTransferred);
        return reply(request, last);
    }
    // STATUS clears native peak/overrange counters; Running can race hardware changes.
    let status = match stream.status() {
        Ok(status) => status,
        Err(source) => {
            state.stop(T::NativeBoundary);
            return Err(source);
        }
    };
    if status.state != AudioPcmState::Running {
        state.stop(T::NativeBoundary);
        return Err(AudioPcmError::InvalidState {
            operation: "stream PCM samples",
            state: status.state,
        });
    }
    let mut needs_wait = false;
    let mut after_readiness = false;
    loop {
        if let Some(reason) = stop_reason(shared, state) {
            state.stop(reason);
            return reply(request, last);
        }
        if needs_wait {
            let (termination, outcome) = match shared.streaming_wake.wait(stream) {
                Ok(AudioPcmReadiness::Native) => {
                    after_readiness = true;
                    needs_wait = false;
                    continue;
                }
                // Recheck flags after clearing the coalesced byte.
                Ok(AudioPcmReadiness::Wake) => match shared.streaming_wake.consume() {
                    Ok(()) => continue,
                    Err(source) => (T::ReadinessFailure, Err(source)),
                },
                Ok(AudioPcmReadiness::Interrupted) => {
                    (T::ReadinessInterrupted, Ok(AudioPcmTransfer::Interrupted))
                }
                Ok(AudioPcmReadiness::WakeClosed) => (
                    T::ReadinessFailure,
                    Err(shared
                        .streaming_wake
                        .failure_error("PCM interrupt descriptor closed")),
                ),
                Err(source) => (T::ReadinessFailure, Err(source)),
            };
            if termination == T::ReadinessFailure {
                if let Some(reason) = stop_reason(shared, state) {
                    state.stop(reason);
                    return reply(request, last);
                }
            }
            state.stop(termination);
            return reply(request, outcome);
        }
        let confirmed = state.snapshot().confirmed_frames;
        let remaining = requested - confirmed;
        last = transfer(stream, request, confirmed);
        match &last {
            Ok(AudioPcmTransfer::Frames {
                frames,
                requested_frames,
            }) if *frames > 0 => {
                if *requested_frames != remaining || *frames > remaining {
                    state.stop(T::NativeBoundary);
                    return reply(request, Err(AudioPcmError::MalformedResponse));
                }
                state.advance(*frames, true);
                if confirmed + frames == requested {
                    state.stop(T::AllTransferred);
                    return reply(request, last);
                }
                needs_wait = true;
                after_readiness = false;
            }
            Ok(AudioPcmTransfer::Frames { frames: 0, .. } | AudioPcmTransfer::WouldBlock) => {
                if after_readiness {
                    state.stop(T::NoProgressAfterReadiness);
                    return reply(request, last);
                }
                needs_wait = true;
            }
            Err(AudioPcmError::InvalidCapturedSamples { frames_transferred })
                if *frames_transferred <= remaining =>
            {
                state.advance(*frames_transferred, false);
                state.stop(T::NativeBoundary);
                return reply(request, last);
            }
            _ => {
                state.stop(T::NativeBoundary);
                return reply(request, last);
            }
        }
    }
}
