//! Module: hex_toolkit::audio_pcm_worker::notified
//! Purpose: Add bounded asynchronous readiness notification to an owned PCM ring.
//! Created: 2026-10-05
//! Architecture: Unique SPSC endpoints use one waiter per direction, registering
//! before reobservation to prevent lost wakes. Wakers run outside notification locks;
//! the raw ring remains allocation/lock/callback free.
use crate::audio::ChannelPosition;
use crate::audio_stream::{
    PcmConsumer, PcmConsumerStats, PcmProducer, PcmProducerStats, PcmRead, PcmStreamError,
    PcmUnderflow, pcm_stream,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

struct Notifications {
    readable: Mutex<Option<Waker>>,
    writable: Mutex<Option<Waker>>,
    changed: AtomicBool,
}

fn register(slot: &Mutex<Option<Waker>>, context: &Context<'_>) {
    let new = context.waker().clone();
    let previous = super::lock(slot).replace(new);
    drop(previous);
}

fn notify(slot: &Mutex<Option<Waker>>) {
    let waker = super::lock(slot).take();
    if let Some(waker) = waker {
        waker.wake();
    }
}

fn clear(slot: &Mutex<Option<Waker>>) {
    let waker = super::lock(slot).take();
    drop(waker);
}

/// Unique producer owning one writable-wait registration.
pub struct PcmNotifiedProducer {
    inner: Option<PcmProducer>,
    notifications: Arc<Notifications>,
}

/// Unique consumer with one exact readable-wait registration owned by this handle.
/// Closure wakes the producer after the underlying ring publishes consumer death.
pub struct PcmNotifiedConsumer {
    inner: Option<PcmConsumer>,
    notifications: Arc<Notifications>,
}

impl std::fmt::Debug for PcmNotifiedProducer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PcmNotifiedProducer")
            .field("channels", &self.channels())
            .field("capacity_frames", &self.capacity_frames())
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for PcmNotifiedConsumer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PcmNotifiedConsumer")
            .field("channels", &self.channels())
            .field("capacity_frames", &self.capacity_frames())
            .finish_non_exhaustive()
    }
}

/// Allocates one bounded raw SPSC ring plus an opt-in notification wrapper pair; bounds match
/// pcm_stream.
pub fn pcm_notified_stream(
    channels: &[ChannelPosition],
    capacity_frames: usize,
) -> Result<(PcmNotifiedProducer, PcmNotifiedConsumer), PcmStreamError> {
    let (producer, consumer) = pcm_stream(channels, capacity_frames)?;
    let notifications = Arc::new(Notifications {
        readable: Mutex::new(None),
        writable: Mutex::new(None),
        changed: AtomicBool::new(false),
    });
    Ok((
        PcmNotifiedProducer {
            inner: Some(producer),
            notifications: notifications.clone(),
        },
        PcmNotifiedConsumer {
            inner: Some(consumer),
            notifications,
        },
    ))
}

impl PcmNotifiedProducer {
    pub fn channels(&self) -> &[ChannelPosition] {
        self.inner.as_ref().expect("owned producer").channels()
    }

    pub fn capacity_frames(&self) -> usize {
        self.inner
            .as_ref()
            .expect("owned producer")
            .capacity_frames()
    }

    pub fn stats(&self) -> PcmProducerStats {
        self.inner.as_ref().expect("owned producer").stats()
    }

    /// Observe free frames without reservation or notification callbacks.
    pub fn writable_frames(&self) -> Result<usize, PcmStreamError> {
        self.inner
            .as_ref()
            .expect("owned producer")
            .writable_frames()
    }

    /// Publish an entire validated request, then wake the registered consumer.
    pub fn push_interleaved(&mut self, samples: &[f32]) -> Result<usize, PcmStreamError> {
        let frames = self
            .inner
            .as_mut()
            .expect("owned producer")
            .push_interleaved(samples)?;
        if frames != 0 {
            self.notifications.changed.store(true, Ordering::Release);
            notify(&self.notifications.readable);
        }
        Ok(frames)
    }

    /// Awaits capacity for a bounded complete request without writing samples; capacity is only an
    /// observation and a later push revalidates. One waiter, replaced on each poll.
    pub fn poll_writable(
        &mut self,
        context: &mut Context<'_>,
        frames: usize,
    ) -> Poll<Result<(), PcmStreamError>> {
        if frames > self.capacity_frames() {
            self.clear_waiter();
            return Poll::Ready(Err(PcmStreamError::RequestTooLarge));
        }
        match self.writable_frames() {
            Ok(available) if available >= frames => {
                self.clear_waiter();
                return Poll::Ready(Ok(()));
            }
            Err(source) => {
                self.clear_waiter();
                return Poll::Ready(Err(source));
            }
            _ => {}
        }
        register(&self.notifications.writable, context);
        match self.writable_frames() {
            Ok(available) if available >= frames => {
                self.clear_waiter();
                Poll::Ready(Ok(()))
            }
            Err(source) => {
                self.clear_waiter();
                Poll::Ready(Err(source))
            }
            _ => Poll::Pending,
        }
    }

    /// Awaits consumer closure, including during an active native capture request; consumption can
    /// also wake it, so a later poll rechecks. Shares the producer's single slot.
    pub fn poll_consumer_closed(&mut self, context: &mut Context<'_>) -> Poll<()> {
        if matches!(self.writable_frames(), Err(PcmStreamError::ConsumerClosed)) {
            self.clear_waiter();
            return Poll::Ready(());
        }
        register(&self.notifications.writable, context);
        if matches!(self.writable_frames(), Err(PcmStreamError::ConsumerClosed)) {
            self.clear_waiter();
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }

    /// Remove this endpoint's current readiness registration outside scheduling hooks.
    pub fn clear_waiter(&mut self) {
        clear(&self.notifications.writable);
    }
}

impl PcmNotifiedConsumer {
    pub(super) fn into_mixer_source(mut self) -> (PcmConsumer, MixerReadiness) {
        self.clear_waiter();
        let inner = self.inner.take().expect("owned consumer");
        let readiness = MixerReadiness {
            notifications: self.notifications.clone(),
        };
        (inner, readiness)
    }

    pub fn channels(&self) -> &[ChannelPosition] {
        self.inner.as_ref().expect("owned consumer").channels()
    }

    pub fn capacity_frames(&self) -> usize {
        self.inner
            .as_ref()
            .expect("owned consumer")
            .capacity_frames()
    }

    pub fn stats(&self) -> PcmConsumerStats {
        self.inner.as_ref().expect("owned consumer").stats()
    }

    /// Read available complete frames, then wake the registered producer.
    pub fn pop_interleaved(
        &mut self,
        output: &mut [f32],
        underflow: PcmUnderflow,
    ) -> Result<PcmRead, PcmStreamError> {
        let read = self
            .inner
            .as_mut()
            .expect("owned consumer")
            .pop_interleaved(output, underflow)?;
        if read.frames_read != 0 {
            notify(&self.notifications.writable);
        }
        Ok(read)
    }

    /// Reads a nonempty output request once frames or final producer closure appear; no synthetic
    /// silence. Attempt, registration and retry close the notification race.
    pub fn poll_pop_interleaved(
        &mut self,
        context: &mut Context<'_>,
        output: &mut [f32],
    ) -> Poll<Result<PcmRead, PcmStreamError>> {
        let first = match self.pop_interleaved(output, PcmUnderflow::LeaveUnfilled) {
            Ok(read) => read,
            Err(source) => {
                self.clear_waiter();
                return Poll::Ready(Err(source));
            }
        };
        if first.frames_read != 0 || first.producer_closed || output.is_empty() {
            self.clear_waiter();
            return Poll::Ready(Ok(first));
        }
        register(&self.notifications.readable, context);
        match self.pop_interleaved(output, PcmUnderflow::LeaveUnfilled) {
            Ok(read) if read.frames_read != 0 || read.producer_closed => {
                self.clear_waiter();
                Poll::Ready(Ok(read))
            }
            Ok(_) => Poll::Pending,
            Err(source) => {
                self.clear_waiter();
                Poll::Ready(Err(source))
            }
        }
    }

    /// Remove the consumer's exact current readiness registration.
    pub fn clear_waiter(&mut self) {
        clear(&self.notifications.readable);
    }
}

// Only the mixer can split/rejoin the exact unique consumer; this sidecar has no public observer or
// raw cursor, and readiness stays in the paired consumer.
pub(super) struct MixerReadiness {
    notifications: Arc<Notifications>,
}

impl MixerReadiness {
    pub(super) fn begin_read(&mut self) {
        clear(&self.notifications.readable);
        self.notifications.changed.swap(false, Ordering::AcqRel);
    }

    pub(super) fn arm_readable(&mut self, context: &Context<'_>) {
        register(&self.notifications.readable, context);
        // Acquire publication/closure before the paired raw readiness recheck; the bit alone is
        // never treated as available audio.
        self.notifications.changed.swap(false, Ordering::AcqRel);
    }

    pub(super) fn clear_readable(&mut self) {
        clear(&self.notifications.readable);
    }

    pub(super) fn consumed(&self) {
        notify(&self.notifications.writable);
    }

    pub(super) fn into_consumer(self, inner: PcmConsumer) -> PcmNotifiedConsumer {
        PcmNotifiedConsumer {
            inner: Some(inner),
            notifications: self.notifications,
        }
    }
}

impl Drop for PcmNotifiedProducer {
    fn drop(&mut self) {
        clear(&self.notifications.writable);
        drop(self.inner.take());
        self.notifications.changed.store(true, Ordering::Release);
        notify(&self.notifications.readable);
    }
}

impl Drop for PcmNotifiedConsumer {
    fn drop(&mut self) {
        clear(&self.notifications.readable);
        if let Some(inner) = self.inner.take() {
            drop(inner);
            notify(&self.notifications.writable);
        }
    }
}
