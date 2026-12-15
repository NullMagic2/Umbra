//! Module: hex_toolkit::audio_pcm_worker::admission
//! Purpose: Notify observers as soon as PCM admission closes.
//! Created: 2026-10-05
//! Architecture: Waiters observe admission closure independently of native completion;
//! wakers run outside the notification mutex and a panicking waker is contained.
use super::AudioPcmRejection;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

struct State {
    reason: Option<AudioPcmRejection>,
    next_id: u64,
    waiters: Vec<(u64, Waker)>,
}

pub(super) struct Admission {
    state: Mutex<State>,
}

impl Admission {
    pub(super) fn new() -> Self {
        Self {
            state: Mutex::new(State {
                reason: None,
                next_id: 0,
                waiters: Vec::new(),
            }),
        }
    }

    pub(super) fn close(&self, reason: AudioPcmRejection) {
        let waiters = {
            let mut state = super::lock(&self.state);
            if state.reason.is_some() {
                return;
            }
            state.reason = Some(reason);
            std::mem::take(&mut state.waiters)
        };
        for (_, waker) in waiters {
            super::wake_isolated(waker);
        }
    }
}

/// Polling an admission-closure future again after it resolved.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioPcmWorkerClosedError {
    /// The terminal reason already transferred once.
    AlreadyTaken,
}

impl std::fmt::Display for AudioPcmWorkerClosedError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "PCM admission-closure observer failed: {self:?}")
    }
}

impl std::error::Error for AudioPcmWorkerClosedError {}

/// Lazy once-only admission-closure future; no worker ownership or join.
/// Resolves to the first rejection reason; Closed means shutdown closure, not descriptor death.
pub struct AudioPcmWorkerClosedFuture {
    admission: Arc<Admission>,
    id: Option<u64>,
    taken: bool,
}

impl AudioPcmWorkerClosedFuture {
    pub(super) fn new(admission: Arc<Admission>) -> Self {
        Self {
            admission,
            id: None,
            taken: false,
        }
    }

    pub(super) fn unregister(&mut self) {
        let Some(id) = self.id.take() else {
            return;
        };
        let removed = {
            let mut state = super::lock(&self.admission.state);
            state
                .waiters
                .iter()
                .position(|(waiter, _)| *waiter == id)
                .map(|index| state.waiters.remove(index))
        };
        super::drop_isolated(removed);
    }
}

impl Future for AudioPcmWorkerClosedFuture {
    type Output = Result<AudioPcmRejection, AudioPcmWorkerClosedError>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if this.taken {
            return Poll::Ready(Err(AudioPcmWorkerClosedError::AlreadyTaken));
        }
        let mut state = super::lock(&this.admission.state);
        if let Some(reason) = state.reason.clone() {
            drop(state);
            this.taken = true;
            this.unregister();
            return Poll::Ready(Ok(reason));
        }
        let waker = context.waker().clone();
        let previous = match this
            .id
            .and_then(|id| state.waiters.iter_mut().find(|(waiter, _)| *waiter == id))
        {
            Some((_, slot)) => Some(std::mem::replace(slot, waker)),
            None => {
                let id = state.next_id;
                state.next_id += 1;
                state.waiters.push((id, waker));
                this.id = Some(id);
                None
            }
        };
        drop(state);
        super::drop_isolated(previous);
        Poll::Pending
    }
}

impl Drop for AudioPcmWorkerClosedFuture {
    fn drop(&mut self) {
        self.unregister();
    }
}
