//! Module: hex_toolkit::audio_stream
//! Purpose: Transport bounded PCM rings and own reusable native FLOAT frame blocks.
//! Created: 2026-10-05
//! Architecture: Unique producer/consumer cursors publish preallocated atomic
//! samples with Release/Acquire ordering. A separate pool manages owned initialized
//! blocks outside sample processing; no native device or deadline guarantee.
//! Ring transfers never acquire pool management locks.
use crate::audio::{ChannelPosition, MAX_PCM_FRAMES, SoundMode};
use crate::identity::OwnerId;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
/// Maximum channel-map length supported by this transport, derived from 7.1.
pub const MAX_PCM_STREAM_CHANNELS: usize = SoundMode::Surround71.channels().len();
/// Number of capacity-sized ranges distinguishing full from empty cursors.
const CURSOR_RANGES: usize = 2;
const NORMALIZED_SAMPLE_MIN: f32 = -1.0;
const NORMALIZED_SAMPLE_MAX: f32 = 1.0;
/// Maximum preallocated blocks in one PcmFramePool.
pub const MAX_PCM_FRAME_POOL_BLOCKS: usize = 16;

/// Rejected stream configuration or complete-frame transfer request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PcmStreamError {
    /// Capacity must be nonzero and at most MAX_PCM_FRAMES.
    InvalidCapacity,
    /// The channel map must be nonempty, bounded and free of duplicates.
    InvalidChannelMap,
    /// A transfer buffer contains an incomplete interleaved frame.
    InvalidFrameShape,
    /// One transfer exceeds the configured frame capacity.
    RequestTooLarge,
    /// An input sample was nonfinite or outside the normalized sample interval.
    InvalidSample,
    /// Available capacity cannot accept the entire validated request.
    Full,
    /// The consumer has been dropped; no new request can be accepted.
    ConsumerClosed,
}

impl fmt::Display for PcmStreamError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "PCM stream rejected: {self:?}")
    }
}

impl std::error::Error for PcmStreamError {}

/// Explicit handling of caller output not filled from published frames.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PcmUnderflow {
    /// Preserve every output sample after the returned frames_read prefix.
    LeaveUnfilled,
    /// Fill every unavailable complete frame in the caller buffer with zero.
    Silence,
}

/// A read result; synthetic silence never counts as received audio frames.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PcmRead {
    pub frames_read: usize,
    /// Complete frames filled with synthetic silence under the caller's policy.
    pub frames_silenced: usize,
    /// The producer has closed and no published frames remain after this read.
    /// False is a point-in-time observation, not a promise of future production.
    pub producer_closed: bool,
}

/// Nonconsuming ring observation, not a reservation or hardware readiness result.
/// Producer closure includes its final publication, even when frames remain to drain.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PcmConsumerReadiness {
    /// Complete currently published frames after the exact local consumer cursor.
    pub frames_available: usize,
    /// Producer endpoint has been dropped; retained frames may still be available.
    pub producer_closed: bool,
}

/// Saturating local producer counters, independent of hardware xrun events.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PcmProducerStats {
    /// Complete frames published by successful nonempty pushes.
    pub frames_published: u64,
    /// Nonempty validated requests rejected for insufficient capacity.
    pub backpressure_events: u64,
}

/// Saturating local consumer counters; underflow is a transport observation.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PcmConsumerStats {
    pub frames_read: u64,
    /// Nonempty requests that observed fewer available frames than requested.
    pub underflow_events: u64,
    /// Synthetic silence frames emitted under the explicit Silence policy.
    pub frames_silenced: u64,
}

struct Shared {
    samples: Vec<AtomicU32>,
    channels: Vec<ChannelPosition>,
    capacity: usize,
    cursor_modulus: usize,
    published: AtomicUsize,
    consumed: AtomicUsize,
    producer_alive: AtomicBool,
    consumer_alive: AtomicBool,
}

impl Shared {
    fn advance(&self, cursor: usize, frames: usize) -> usize {
        (cursor + frames) % self.cursor_modulus
    }

    fn distance(&self, newer: usize, older: usize) -> usize {
        if newer >= older {
            newer - older
        } else {
            self.cursor_modulus - older + newer
        }
    }

    fn frame_count(&self, sample_count: usize) -> Result<usize, PcmStreamError> {
        if sample_count % self.channels.len() != 0 {
            return Err(PcmStreamError::InvalidFrameShape);
        }
        let frames = sample_count / self.channels.len();
        if frames > self.capacity {
            return Err(PcmStreamError::RequestTooLarge);
        }
        Ok(frames)
    }
}

/// Unique sender of a preallocated complete-frame SPSC transport; push needs mutable ownership. May
/// move to a worker; outside synchronization is the caller's duty. Drop publishes producer closure.
pub struct PcmProducer {
    shared: Arc<Shared>,
    cursor: usize,
    stats: PcmProducerStats,
}

/// Unique receiver of a preallocated complete-frame SPSC transport; pop needs mutable ownership.
/// Drop publishes consumer closure; allocation is reclaimed on final drop, off the hot path.
pub struct PcmConsumer {
    shared: Arc<Shared>,
    cursor: usize,
    stats: PcmConsumerStats,
}

fn valid_channel_map(channels: &[ChannelPosition]) -> bool {
    !channels.is_empty()
        && channels.len() <= MAX_PCM_STREAM_CHANNELS
        && channels
            .iter()
            .enumerate()
            .all(|(index, channel)| !channels[..index].contains(channel))
}

/// Allocate a complete-frame SPSC stream; capacity is 1..=MAX_PCM_FRAMES, cursors wrap at 2x
/// capacity. Channel positions must be unique and are kept as given.
pub fn pcm_stream(
    channels: &[ChannelPosition],
    capacity_frames: usize,
) -> Result<(PcmProducer, PcmConsumer), PcmStreamError> {
    if capacity_frames == 0 || capacity_frames > MAX_PCM_FRAMES {
        return Err(PcmStreamError::InvalidCapacity);
    }
    if !valid_channel_map(channels) {
        return Err(PcmStreamError::InvalidChannelMap);
    }
    let samples = (0..capacity_frames * channels.len())
        .map(|_| AtomicU32::new(0.0_f32.to_bits()))
        .collect();
    let shared = Arc::new(Shared {
        samples,
        channels: channels.to_vec(),
        capacity: capacity_frames,
        cursor_modulus: capacity_frames * CURSOR_RANGES,
        published: AtomicUsize::new(0),
        consumed: AtomicUsize::new(0),
        producer_alive: AtomicBool::new(true),
        consumer_alive: AtomicBool::new(true),
    });
    Ok((
        PcmProducer {
            shared: shared.clone(),
            cursor: 0,
            stats: PcmProducerStats::default(),
        },
        PcmConsumer {
            shared,
            cursor: 0,
            stats: PcmConsumerStats::default(),
        },
    ))
}

impl PcmProducer {
    pub fn channels(&self) -> &[ChannelPosition] {
        &self.shared.channels
    }

    pub fn capacity_frames(&self) -> usize {
        self.shared.capacity
    }

    pub fn stats(&self) -> PcmProducerStats {
        self.stats
    }

    /// Writable complete frames now, without reserving capacity; a concurrent consumer drop can
    /// race, so a later push rechecks. No allocation, locks or callbacks.
    pub fn writable_frames(&self) -> Result<usize, PcmStreamError> {
        if !self.shared.consumer_alive.load(Ordering::Acquire) {
            return Err(PcmStreamError::ConsumerClosed);
        }
        let consumed = self.shared.consumed.load(Ordering::Acquire);
        Ok(self.shared.capacity - self.shared.distance(self.cursor, consumed))
    }

    /// Publish all input frames or reject the request unwritten; shape and finite samples are
    /// validated first. Frame-atomic, no allocation or locks; ConsumerClosed beats Full.
    pub fn push_interleaved(&mut self, samples: &[f32]) -> Result<usize, PcmStreamError> {
        let frames = self.shared.frame_count(samples.len())?;
        if samples.iter().any(|sample| {
            !sample.is_finite() || !(NORMALIZED_SAMPLE_MIN..=NORMALIZED_SAMPLE_MAX).contains(sample)
        }) {
            return Err(PcmStreamError::InvalidSample);
        }
        if !self.shared.consumer_alive.load(Ordering::Acquire) {
            return Err(PcmStreamError::ConsumerClosed);
        }
        let consumed = self.shared.consumed.load(Ordering::Acquire);
        let occupied = self.shared.distance(self.cursor, consumed);
        if frames > self.shared.capacity - occupied {
            self.stats.backpressure_events = self.stats.backpressure_events.saturating_add(1);
            return Err(PcmStreamError::Full);
        }
        if frames == 0 {
            return Ok(0);
        }
        let channels = self.shared.channels.len();
        for (frame_index, frame) in samples.chunks_exact(channels).enumerate() {
            let slot = (self.cursor + frame_index) % self.shared.capacity;
            for (channel_index, sample) in frame.iter().enumerate() {
                self.shared.samples[slot * channels + channel_index]
                    .store(sample.to_bits(), Ordering::Relaxed);
            }
        }
        self.cursor = self.shared.advance(self.cursor, frames);
        self.shared.published.store(self.cursor, Ordering::Release);
        self.stats.frames_published = self.stats.frames_published.saturating_add(frames as u64);
        Ok(frames)
    }
}

impl Drop for PcmProducer {
    fn drop(&mut self) {
        self.shared.producer_alive.store(false, Ordering::Release);
    }
}

impl PcmConsumer {
    pub fn channels(&self) -> &[ChannelPosition] {
        &self.shared.channels
    }

    pub fn capacity_frames(&self) -> usize {
        self.shared.capacity
    }

    pub fn stats(&self) -> PcmConsumerStats {
        self.stats
    }

    /// Published frames and producer lifetime without consuming, allocating, locking or callbacks.
    /// On observed closure publication is re-read; an open result may change immediately.
    pub fn readiness(&self) -> PcmConsumerReadiness {
        let mut published = self.shared.published.load(Ordering::Acquire);
        let producer_closed = !self.shared.producer_alive.load(Ordering::Acquire);
        if producer_closed {
            published = self.shared.published.load(Ordering::Acquire);
        }
        PcmConsumerReadiness {
            frames_available: self.shared.distance(published, self.cursor),
            producer_closed,
        }
    }

    /// Copy whole frames under the underflow policy; invalid shape or oversize output changes
    /// nothing. Silence writes zeros without consuming input; no allocation or locks.
    pub fn pop_interleaved(
        &mut self,
        output: &mut [f32],
        underflow: PcmUnderflow,
    ) -> Result<PcmRead, PcmStreamError> {
        let requested = self.shared.frame_count(output.len())?;
        let mut published = self.shared.published.load(Ordering::Acquire);
        let producer_alive = self.shared.producer_alive.load(Ordering::Acquire);
        if !producer_alive {
            // Closure synchronizes after the producer's final publication.
            // Reload prevents a prior cursor observation hiding the last frames.
            published = self.shared.published.load(Ordering::Acquire);
        }
        let available = self.shared.distance(published, self.cursor);
        let frames_read = requested.min(available);
        let channels = self.shared.channels.len();
        for (frame_index, frame) in output[..frames_read * channels]
            .chunks_exact_mut(channels)
            .enumerate()
        {
            let slot = (self.cursor + frame_index) % self.shared.capacity;
            for (channel_index, sample) in frame.iter_mut().enumerate() {
                *sample = f32::from_bits(
                    self.shared.samples[slot * channels + channel_index].load(Ordering::Relaxed),
                );
            }
        }
        if frames_read != 0 {
            self.cursor = self.shared.advance(self.cursor, frames_read);
            self.shared.consumed.store(self.cursor, Ordering::Release);
        }
        let missing = requested - frames_read;
        let frames_silenced = match underflow {
            PcmUnderflow::LeaveUnfilled => 0,
            PcmUnderflow::Silence => {
                output[frames_read * channels..].fill(0.0);
                missing
            }
        };
        self.stats.frames_read = self.stats.frames_read.saturating_add(frames_read as u64);
        self.stats.frames_silenced = self
            .stats
            .frames_silenced
            .saturating_add(frames_silenced as u64);
        if missing != 0 {
            self.stats.underflow_events = self.stats.underflow_events.saturating_add(1);
        }
        Ok(PcmRead {
            frames_read,
            frames_silenced,
            producer_closed: !producer_alive && frames_read == available,
        })
    }
}

impl Drop for PcmConsumer {
    fn drop(&mut self) {
        self.shared.consumer_alive.store(false, Ordering::Release);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PcmFramePoolError {
    InvalidCapacity,
    InvalidChannelMap,
    Closed,
    Unavailable,
    InvalidExtent,
}

impl fmt::Display for PcmFramePoolError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "PCM frame pool rejected: {self:?}")
    }
}

impl std::error::Error for PcmFramePoolError {}

/// Slots hold storage and the last generation; a detached, foreign-storage or exhausted slot
/// is retired: it stays empty and never acquires replacement storage.
struct PoolState {
    slots: Vec<Option<Vec<f32>>>,
    generations: Vec<u64>,
    retired: Vec<bool>,
    closed: bool,
}

struct FramePoolShared {
    owner: OwnerId,
    channels: Vec<ChannelPosition>,
    capacity_frames: usize,
    state: Mutex<PoolState>,
}

fn pool_lock(shared: &FramePoolShared) -> MutexGuard<'_, PoolState> {
    shared
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Pool of 1..=MAX_PCM_FRAME_POOL_BLOCKS interleaved FLOAT blocks. A mutex guards
/// acquire/recycle/drop only; drop closes acquisition while leases keep storage until released.
pub struct PcmFramePool {
    shared: Arc<FramePoolShared>,
}

impl PcmFramePool {
    pub fn new(
        channels: &[ChannelPosition],
        blocks: usize,
        capacity_frames: usize,
    ) -> Result<Self, PcmFramePoolError> {
        if blocks == 0
            || blocks > MAX_PCM_FRAME_POOL_BLOCKS
            || capacity_frames == 0
            || capacity_frames > MAX_PCM_FRAMES
        {
            return Err(PcmFramePoolError::InvalidCapacity);
        }
        if !valid_channel_map(channels) {
            return Err(PcmFramePoolError::InvalidChannelMap);
        }
        let samples = capacity_frames * channels.len();
        let slots = (0..blocks).map(|_| Some(vec![0.0; samples])).collect();
        let state = Mutex::new(PoolState {
            slots,
            generations: vec![0; blocks],
            retired: vec![false; blocks],
            closed: false,
        });
        Ok(Self {
            shared: Arc::new(FramePoolShared {
                owner: OwnerId::new(),
                channels: channels.to_vec(),
                capacity_frames,
                state,
            }),
        })
    }

    pub fn channels(&self) -> &[ChannelPosition] {
        &self.shared.channels
    }

    pub fn capacity_frames(&self) -> usize {
        self.shared.capacity_frames
    }

    pub fn available_blocks(&self) -> usize {
        pool_lock(&self.shared)
            .slots
            .iter()
            .filter(|slot| slot.is_some())
            .count()
    }

    pub fn close(&self) {
        pool_lock(&self.shared).closed = true;
    }

    /// Slots permanently retired by detached, foreign-storage or exhausted generations.
    pub fn retired_blocks(&self) -> usize {
        pool_lock(&self.shared)
            .retired
            .iter()
            .filter(|retired| **retired)
            .count()
    }

    /// Requested extent is independent of block capacity; selected samples stay initialized.
    /// The reused prefix keeps old values and growth zeros new ones.
    pub fn acquire(&self, requested_frames: usize) -> Result<PcmFrameLease, PcmFramePoolError> {
        if requested_frames > self.shared.capacity_frames {
            return Err(PcmFramePoolError::InvalidExtent);
        }
        let mut state = pool_lock(&self.shared);
        if state.closed {
            return Err(PcmFramePoolError::Closed);
        }
        let (slot, generation, buffer) = loop {
            let slot = state
                .slots
                .iter()
                .position(Option::is_some)
                .ok_or(PcmFramePoolError::Unavailable)?;
            let buffer = state.slots[slot].take();
            match (state.generations[slot].checked_add(1), buffer) {
                (Some(generation), Some(buffer)) => {
                    state.generations[slot] = generation;
                    break (slot, generation, buffer);
                }
                _ => state.retired[slot] = true,
            }
        };
        let mut buffer = buffer;
        buffer.resize(requested_frames * self.shared.channels.len(), 0.0);
        Ok(PcmFrameLease {
            shared: self.shared.clone(),
            slot,
            generation,
            requested_frames,
            address: buffer.as_ptr() as usize,
            capacity: buffer.capacity(),
            buffer: Some(buffer),
        })
    }
}

impl Drop for PcmFramePool {
    fn drop(&mut self) {
        self.close();
    }
}

/// Unique initialized block owner, movable between workers; its storage returns to the pool on
/// drop. Pooled native requests keep it until the terminal reply returns the Vec.
pub struct PcmFrameLease {
    shared: Arc<FramePoolShared>,
    slot: usize,
    generation: u64,
    requested_frames: usize,
    address: usize,
    capacity: usize,
    buffer: Option<Vec<f32>>,
}

impl fmt::Debug for PcmFrameLease {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PcmFrameLease")
            .field("slot", &self.slot)
            .field("generation", &self.generation)
            .field("requested_frames", &self.requested_frames)
            .field("local", &self.buffer.is_some())
            .finish()
    }
}

impl PcmFrameLease {
    pub fn channels(&self) -> &[ChannelPosition] {
        &self.shared.channels
    }

    pub fn requested_frames(&self) -> usize {
        self.requested_frames
    }

    pub fn capacity_frames(&self) -> usize {
        self.shared.capacity_frames
    }

    pub fn samples(&self) -> Option<&[f32]> {
        self.buffer.as_deref()
    }

    pub fn samples_mut(&mut self) -> Option<&mut [f32]> {
        self.buffer.as_deref_mut()
    }

    /// Sealed pool owner, slot and the slot's nonreused generation for this acquisition.
    pub fn identity(&self) -> PcmFrameLeaseIdentity {
        PcmFrameLeaseIdentity {
            owner: self.shared.owner,
            slot: self.slot,
            generation: self.generation,
        }
    }

    /// True while a pooled native request owns the storage; dropping a detached lease retires
    /// its slot instead of recycling.
    pub fn is_detached(&self) -> bool {
        self.buffer.is_none()
    }

    pub(crate) fn take_buffer(&mut self) -> Option<Vec<f32>> {
        self.buffer.take()
    }

    /// True for exactly this lease's pointer, capacity and requested extent.
    pub(crate) fn accepts(&self, buffer: &Vec<f32>) -> bool {
        self.buffer.is_none() && self.accepts_buffer(buffer)
    }

    /// Reattach the original storage; any other Vec is handed back unchanged.
    pub(crate) fn restore_buffer(&mut self, buffer: Vec<f32>) -> Result<(), Vec<f32>> {
        if !self.accepts(&buffer) {
            return Err(buffer);
        }
        self.buffer = Some(buffer);
        Ok(())
    }

    pub fn recycle(self) -> Result<(), Self> {
        if self.buffer.is_none() {
            return Err(self);
        }
        drop(self);
        Ok(())
    }

    fn accepts_buffer(&self, buffer: &Vec<f32>) -> bool {
        buffer.as_ptr() as usize == self.address
            && buffer.capacity() == self.capacity
            && buffer.len() == self.requested_frames * self.shared.channels.len()
    }
}

impl Drop for PcmFrameLease {
    fn drop(&mut self) {
        let buffer = self
            .buffer
            .take()
            .filter(|buffer| self.accepts_buffer(buffer));
        let mut state = pool_lock(&self.shared);
        state.retired[self.slot] |= buffer.is_none();
        state.slots[self.slot] = buffer;
    }
}

/// Lease identity: equal only for the same pool owner, slot and generation, so a recycled slot
/// never matches an earlier acquisition.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PcmFrameLeaseIdentity {
    owner: OwnerId,
    slot: usize,
    generation: u64,
}

impl PcmFrameLeaseIdentity {
    pub const fn slot(&self) -> usize {
        self.slot
    }

    pub const fn generation(&self) -> u64 {
        self.generation
    }

    pub fn same_pool(&self, other: &Self) -> bool {
        self.owner == other.owner
    }
}
