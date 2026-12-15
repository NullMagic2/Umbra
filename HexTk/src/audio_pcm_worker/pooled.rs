//! Module: hex_toolkit::audio_pcm_worker::pooled
//! Purpose: Submit PcmFramePool leases as native interleaved FLOAT requests and recover their
//! exact storage from the once-owned terminal reports.
//! Created: 2026-12-04
//! Architecture: AudioPcmWorker admits a lease against its declared map, access, format and
//! direction, moves the lease storage into an ordinary or streaming request on the existing
//! FIFO and keeps the detached lease beside the future. Relinquishment reattaches only the
//! original Vec; anything else returns the report intact. No retry, copy or reclamation.

use super::{
    AudioPcmFuture, AudioPcmRejection, AudioPcmStreamingCancellation, AudioPcmStreamingCompletion,
    AudioPcmStreamingFailure, AudioPcmStreamingFuture, AudioPcmWorker, AudioPcmWorkerError,
    AudioPcmWorkerReply, AudioPcmWorkerRequest,
};
use crate::audio_pcm::{AudioPcmAccess, AudioPcmDirection, AudioPcmFormat};
use crate::audio_stream::{PcmFrameLease, PcmFrameLeaseIdentity};
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

/// Why a lease was not admitted; the rejection always returns the exact original lease.
#[derive(Debug)]
pub enum AudioPcmPooledRejectionReason {
    /// The lease storage is already owned by another pooled request.
    DetachedLease,
    /// The lease map differs from the worker's declared positions or their order.
    ChannelMap,
    Access,
    Format,
    /// The existing request validation or FIFO admission refused the request.
    Submission(AudioPcmRejection),
}

#[derive(Debug)]
pub struct AudioPcmPooledRejection {
    pub lease: PcmFrameLease,
    pub reason: AudioPcmPooledRejectionReason,
}

impl AudioPcmWorker {
    fn admit_lease(&self, lease: &PcmFrameLease) -> Result<(), AudioPcmPooledRejectionReason> {
        let shared = &self.owner.shared;
        if lease.is_detached() {
            return Err(AudioPcmPooledRejectionReason::DetachedLease);
        }
        if lease.channels() != shared.positions.as_slice() {
            return Err(AudioPcmPooledRejectionReason::ChannelMap);
        }
        if shared.access != AudioPcmAccess::RwInterleaved {
            return Err(AudioPcmPooledRejectionReason::Access);
        }
        if shared.format != AudioPcmFormat::FloatLe {
            return Err(AudioPcmPooledRejectionReason::Format);
        }
        Ok(())
    }

    // Moves the lease storage into the direction's FLOAT request after the pure lease checks.
    fn lease_request(
        &self,
        mut lease: PcmFrameLease,
    ) -> Result<(PcmFrameLease, AudioPcmWorkerRequest), AudioPcmPooledRejection> {
        if let Err(reason) = self.admit_lease(&lease) {
            return Err(AudioPcmPooledRejection { lease, reason });
        }
        let Some(buffer) = lease.take_buffer() else {
            let reason = AudioPcmPooledRejectionReason::DetachedLease;
            return Err(AudioPcmPooledRejection { lease, reason });
        };
        let request = match self.owner.shared.endpoint.direction {
            AudioPcmDirection::Playback => AudioPcmWorkerRequest::WriteFloat(buffer),
            AudioPcmDirection::Capture => AudioPcmWorkerRequest::ReadFloat(buffer),
        };
        Ok((lease, request))
    }

    /// Submit a lease as one ordinary FLOAT request. Every rejection, including FIFO admission,
    /// restores the storage and returns the exact original lease.
    pub fn submit_pooled_float(
        &self,
        lease: PcmFrameLease,
    ) -> Result<AudioPcmPooledFuture, AudioPcmPooledRejection> {
        let (lease, request) = self.lease_request(lease)?;
        match self.submit(request) {
            Ok(inner) => Ok(AudioPcmPooledFuture {
                lease: Some(lease),
                inner,
            }),
            Err(error) => Err(restore(lease, error.into_parts())),
        }
    }

    /// Submit a lease to the readiness streaming path (explicit Running state required).
    pub fn submit_pooled_streaming(
        &self,
        lease: PcmFrameLease,
    ) -> Result<AudioPcmPooledStreamingFuture, AudioPcmPooledRejection> {
        let (lease, request) = self.lease_request(lease)?;
        match self.submit_streaming(request) {
            Ok(inner) => Ok(AudioPcmPooledStreamingFuture {
                lease: Some(lease),
                inner,
            }),
            Err(error) => Err(restore(lease, error.into_parts())),
        }
    }
}

fn restore(
    mut lease: PcmFrameLease,
    (request, reason): (AudioPcmWorkerRequest, AudioPcmRejection),
) -> AudioPcmPooledRejection {
    if let AudioPcmWorkerRequest::WriteFloat(buffer) | AudioPcmWorkerRequest::ReadFloat(buffer) =
        request
    {
        let _ = lease.restore_buffer(buffer);
    }
    AudioPcmPooledRejection {
        lease,
        reason: AudioPcmPooledRejectionReason::Submission(reason),
    }
}

fn request_storage(request: &mut AudioPcmWorkerRequest) -> Option<&mut Vec<f32>> {
    match request {
        AudioPcmWorkerRequest::WriteFloat(buffer) | AudioPcmWorkerRequest::ReadFloat(buffer) => {
            Some(buffer)
        }
        _ => None,
    }
}

fn reply_storage(reply: &mut AudioPcmWorkerReply) -> Option<&mut Vec<f32>> {
    match reply {
        AudioPcmWorkerReply::FloatTransferred { buffer, .. } => Some(buffer),
        _ => None,
    }
}

// Reattach the storage only when it is exactly the lease's Vec; otherwise nothing moves.
fn reattach(lease: &mut PcmFrameLease, storage: Option<&mut Vec<f32>>) -> bool {
    match storage {
        Some(buffer) if lease.accepts(buffer) => {
            lease.restore_buffer(std::mem::take(buffer)).is_ok()
        }
        _ => false,
    }
}

/// Pooled ordinary request: delegates cancellation and once-only collection to the inner
/// future. Dropping it unclaimed drops the detached lease, which retires the pool slot.
pub struct AudioPcmPooledFuture {
    lease: Option<PcmFrameLease>,
    inner: AudioPcmFuture,
}

impl std::fmt::Debug for AudioPcmPooledFuture {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AudioPcmPooledFuture")
            .field("lease", &self.lease)
            .finish_non_exhaustive()
    }
}

impl AudioPcmPooledFuture {
    /// Queued-only cancellation; the terminal report then returns the unchanged request.
    pub fn cancel(&self) -> bool {
        self.inner.cancel()
    }

    pub fn lease_identity(&self) -> Option<PcmFrameLeaseIdentity> {
        self.lease.as_ref().map(PcmFrameLease::identity)
    }
}

impl Future for AudioPcmPooledFuture {
    type Output = Result<AudioPcmPooledReport, AudioPcmWorkerError>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if this.lease.is_none() {
            return Poll::Ready(Err(AudioPcmWorkerError::AlreadyTaken));
        }
        let Poll::Ready(result) = Pin::new(&mut this.inner).poll(context) else {
            return Poll::Pending;
        };
        let lease = this.lease.take().expect("lease present until completion");
        Poll::Ready(Ok(AudioPcmPooledReport { lease, result }))
    }
}

/// Terminal report of one pooled request: the original reply or worker error with the raw
/// storage it owns, beside the detached lease. Capture contents are not certified.
#[derive(Debug)]
pub struct AudioPcmPooledReport {
    lease: PcmFrameLease,
    pub result: Result<AudioPcmWorkerReply, AudioPcmWorkerError>,
}

impl AudioPcmPooledReport {
    pub fn lease_identity(&self) -> PcmFrameLeaseIdentity {
        self.lease.identity()
    }

    /// Reattach exactly the original pointer, capacity and extent to the lease and return it;
    /// unexpected or missing storage returns the whole report unchanged.
    pub fn relinquish(mut self) -> Result<PcmFrameLease, Self> {
        let storage = match &mut self.result {
            Ok(reply) => reply_storage(reply),
            Err(error) => error.request_mut().and_then(request_storage),
        };
        if reattach(&mut self.lease, storage) {
            Ok(self.lease)
        } else {
            Err(self)
        }
    }
}

/// Pooled streaming request with the same ownership rules as AudioPcmPooledFuture.
pub struct AudioPcmPooledStreamingFuture {
    lease: Option<PcmFrameLease>,
    inner: AudioPcmStreamingFuture,
}

impl std::fmt::Debug for AudioPcmPooledStreamingFuture {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AudioPcmPooledStreamingFuture")
            .field("lease", &self.lease)
            .finish_non_exhaustive()
    }
}

impl AudioPcmPooledStreamingFuture {
    pub fn cancel(&self) -> AudioPcmStreamingCancellation {
        self.inner.cancel()
    }

    pub fn lease_identity(&self) -> Option<PcmFrameLeaseIdentity> {
        self.lease.as_ref().map(PcmFrameLease::identity)
    }
}

impl Future for AudioPcmPooledStreamingFuture {
    type Output = Result<AudioPcmPooledStreamingReport, AudioPcmWorkerError>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if this.lease.is_none() {
            return Poll::Ready(Err(AudioPcmWorkerError::AlreadyTaken));
        }
        let Poll::Ready(result) = Pin::new(&mut this.inner).poll(context) else {
            return Poll::Pending;
        };
        let lease = this.lease.take().expect("lease present until completion");
        Poll::Ready(Ok(AudioPcmPooledStreamingReport { lease, result }))
    }
}

/// Terminal streaming report: completion with native and validated progress counts, or the
/// full failure with its progress, plus the raw storage; nothing is retried or replaced.
#[derive(Debug)]
pub struct AudioPcmPooledStreamingReport {
    lease: PcmFrameLease,
    pub result: Result<AudioPcmStreamingCompletion, AudioPcmStreamingFailure>,
}

impl AudioPcmPooledStreamingReport {
    pub fn lease_identity(&self) -> PcmFrameLeaseIdentity {
        self.lease.identity()
    }

    /// Reattach exactly the original FLOAT storage, else return the whole report unchanged.
    pub fn relinquish(mut self) -> Result<PcmFrameLease, Self> {
        let storage = match &mut self.result {
            Ok(completion) => reply_storage(&mut completion.reply),
            Err(failure) => failure.source.request_mut().and_then(request_storage),
        };
        if reattach(&mut self.lease, storage) {
            Ok(self.lease)
        } else {
            Err(self)
        }
    }
}
