//! Module: hex_toolkit::frame_pacing
//! Purpose: Plan drift-free frame opportunities and drive the GDK frame clock.
//! Created: 2026-10-05
//! Architecture: Uses caller nanoseconds/feedback to own rational cadence, one outstanding
//! opportunity and rolling latency history. Adaptive scheduling accepts qualified display
//! feedback; native clock/driver access remains in the presentation worker. GdkFrameClock
//! runs GTK's frame phases on the caller thread from an explicit scheduler; GdkFrameClockIdle
//! is GDK's main-context scheduler for one clock.

use crate::identity::OwnerId;
use crate::signal::{HandlerId, Signal};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

/// Number of nanoseconds in one second, used for exact rational refresh rates.
pub const NANOSECONDS_PER_SECOND: u64 = 1_000_000_000;

pub const DEFAULT_DISPLAY_RENDER_LEAD_NS: u64 = 2_000_000;
pub const DEFAULT_DISPLAY_SAFETY_MARGIN_NS: u64 = 500_000;
pub const DEFAULT_DISPLAY_MAX_RENDER_LEAD_NS: u64 = 8_000_000;
pub const DEFAULT_DISPLAY_RESPONSE_DIVISOR: u32 = 8;
/// Longest driver-reported refresh cycle accepted as display feedback.
pub const MAX_DISPLAY_REFRESH_DURATION_NS: u64 = NANOSECONDS_PER_SECOND;

/// Rejected pacing configuration, clock input, identity or arithmetic.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FramePacingError {
    ZeroCadence,
    /// The requested period is shorter than one representable nanosecond.
    SubNanosecondCadence,
    /// Render lead must be shorter than the shortest integer cadence interval.
    LeadTooLong,
    InvalidLatencyWindow,
    TimeWentBackwards,
    /// A deadline or index could not be represented by u64 nanoseconds/indices.
    TimeOverflow,
    UnknownOpportunity,
    InvalidAdaptiveConfig,
    MissingRefresh,
    InvalidDisplayFeedback,
    StaleDisplayPlan,
    InvalidRefreshDuration,
}

/// Nanoseconds in the presentation engine's monotonic epoch; feedback needs a native-matched owner.
/// Adjusts render lead at full cadence; does not authenticate timestamps or measure latency.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DisplayPacingFeedback {
    pub generation: u64,
    pub desired_ns: u64,
    pub actual_ns: u64,
    pub earliest_ns: u64,
    pub margin_ns: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AdaptivePacingConfig {
    initial_lead_ns: u64,
    safety_margin_ns: u64,
    maximum_lead_ns: u64,
    response_divisor: u32,
}

impl Default for AdaptivePacingConfig {
    fn default() -> Self {
        Self {
            initial_lead_ns: DEFAULT_DISPLAY_RENDER_LEAD_NS,
            safety_margin_ns: DEFAULT_DISPLAY_SAFETY_MARGIN_NS,
            maximum_lead_ns: DEFAULT_DISPLAY_MAX_RENDER_LEAD_NS,
            response_divisor: DEFAULT_DISPLAY_RESPONSE_DIVISOR,
        }
    }
}

impl AdaptivePacingConfig {
    pub fn new(
        initial_lead_ns: u64,
        safety_margin_ns: u64,
        maximum_lead_ns: u64,
        response_divisor: u32,
    ) -> Result<Self, FramePacingError> {
        if response_divisor == 0
            || safety_margin_ns > initial_lead_ns
            || initial_lead_ns > maximum_lead_ns
        {
            return Err(FramePacingError::InvalidAdaptiveConfig);
        }
        Ok(Self {
            initial_lead_ns,
            safety_margin_ns,
            maximum_lead_ns,
            response_divisor,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DisplayFramePlan {
    pub generation: u64,
    pub deadline_ns: u64,
    pub render_at_ns: u64,
}

/// One worker owns this allocation-free controller; plans stay stable while waiting. New plans skip
/// missed slots, existing ones may run late; generation/refresh changes discard plans.
pub struct AdaptiveFramePacer {
    config: AdaptivePacingConfig,
    /// Display generation and refresh duration in nanoseconds.
    refresh: Option<(u64, u64)>,
    render_lead_ns: u64,
    last_display_ns: Option<u64>,
    anchor_ns: Option<u64>,
    last_now_ns: Option<u64>,
    last_reserved_ns: Option<u64>,
    pending: Option<DisplayFramePlan>,
}

impl AdaptiveFramePacer {
    pub fn new(config: AdaptivePacingConfig) -> Self {
        Self {
            config,
            refresh: None,
            render_lead_ns: 0,
            last_display_ns: None,
            anchor_ns: None,
            last_now_ns: None,
            last_reserved_ns: None,
            pending: None,
        }
    }

    pub fn generation(&self) -> Option<u64> {
        self.refresh.map(|(generation, _)| generation)
    }

    pub fn refresh_duration_ns(&self) -> Option<u64> {
        self.refresh.map(|(_, duration)| duration)
    }

    pub fn render_lead_ns(&self) -> u64 {
        self.render_lead_ns
    }

    pub fn update_refresh(
        &mut self,
        generation: u64,
        duration_ns: u64,
    ) -> Result<(), FramePacingError> {
        if duration_ns == 0 || duration_ns > MAX_DISPLAY_REFRESH_DURATION_NS {
            return Err(FramePacingError::InvalidRefreshDuration);
        }
        if self.refresh == Some((generation, duration_ns)) {
            return Ok(());
        }
        *self = Self::new(self.config);
        self.refresh = Some((generation, duration_ns));
        self.render_lead_ns = self.config.initial_lead_ns.min(duration_ns - 1);
        Ok(())
    }

    /// Adjust the render lead toward the observed margin; feedback older than the last accepted
    /// presentation is ignored.
    pub fn observe(&mut self, feedback: DisplayPacingFeedback) -> Result<(), FramePacingError> {
        let (generation, duration) = self.refresh.ok_or(FramePacingError::MissingRefresh)?;
        if generation != feedback.generation
            || feedback.actual_ns == 0
            || feedback.earliest_ns > feedback.actual_ns
            || (feedback.desired_ns != 0 && feedback.desired_ns > feedback.actual_ns)
        {
            return Err(FramePacingError::InvalidDisplayFeedback);
        }
        if self
            .last_display_ns
            .is_some_and(|last| feedback.actual_ns <= last)
        {
            return Ok(());
        }
        let maximum = self.config.maximum_lead_ns.min(duration - 1);
        let minimum = self.config.safety_margin_ns.min(maximum);
        let lead = self.render_lead_ns;
        let lateness = feedback.actual_ns.saturating_sub(feedback.desired_ns);
        let target = if feedback.desired_ns != 0 && lateness >= duration {
            lead.saturating_add(lateness.min(maximum))
        } else if feedback.margin_ns < minimum {
            lead.saturating_add(minimum - feedback.margin_ns)
        } else {
            lead.saturating_sub(feedback.margin_ns - minimum)
        }
        .clamp(minimum, maximum);
        let step = lead
            .abs_diff(target)
            .div_ceil(u64::from(self.config.response_divisor));
        let lead = if target >= lead {
            lead.saturating_add(step)
        } else {
            lead.saturating_sub(step)
        };
        self.render_lead_ns = lead.clamp(minimum, maximum);
        self.last_display_ns = Some(feedback.actual_ns);
        self.anchor_ns = Some(feedback.actual_ns);
        // A new phase may refine future plans, never a submitted deadline.
        self.pending = None;
        Ok(())
    }

    pub fn plan(&mut self, now_ns: u64) -> Result<DisplayFramePlan, FramePacingError> {
        if self.last_now_ns.is_some_and(|last| now_ns < last) {
            return Err(FramePacingError::TimeWentBackwards);
        }
        let (generation, duration) = self.refresh.ok_or(FramePacingError::MissingRefresh)?;
        if let Some(plan) = self.pending {
            self.last_now_ns = Some(now_ns);
            return Ok(plan);
        }
        let anchor = self.anchor_ns.unwrap_or(now_ns);
        let after = self
            .last_reserved_ns
            .map_or(now_ns, |last| now_ns.max(last));
        let slots = after.saturating_sub(anchor) / duration;
        let deadline_ns = (slots + 1)
            .checked_mul(duration)
            .and_then(|offset| anchor.checked_add(offset))
            .ok_or(FramePacingError::TimeOverflow)?;
        let plan = DisplayFramePlan {
            generation,
            deadline_ns,
            render_at_ns: deadline_ns.saturating_sub(self.render_lead_ns),
        };
        self.anchor_ns = Some(anchor);
        self.last_now_ns = Some(now_ns);
        self.pending = Some(plan);
        Ok(plan)
    }

    pub fn reserve(&mut self, plan: DisplayFramePlan) -> Result<(), FramePacingError> {
        if self.pending != Some(plan) {
            return Err(FramePacingError::StaleDisplayPlan);
        }
        self.last_reserved_ns = Some(plan.deadline_ns);
        self.pending = None;
        Ok(())
    }
}

/// Reduced positive rational period in nanoseconds; deadlines round upward from the original anchor
/// and slot index. Never repeated rounded addition, so fractional rates accumulate no drift.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameCadence {
    numerator_ns: u64,
    denominator: u64,
}

impl FrameCadence {
    pub fn from_interval_ns(interval_ns: u64) -> Result<Self, FramePacingError> {
        Self::ratio(interval_ns, 1)
    }

    /// Construct exact rational Hz, such as 60/1 or 60_000/1_001.
    /// The corresponding nanosecond period must be at least one nanosecond.
    pub fn from_refresh_rate(
        numerator_hz: u32,
        denominator_hz: u32,
    ) -> Result<Self, FramePacingError> {
        if denominator_hz == 0 {
            return Err(FramePacingError::ZeroCadence);
        }
        Self::ratio(
            NANOSECONDS_PER_SECOND * u64::from(denominator_hz),
            u64::from(numerator_hz),
        )
    }

    fn ratio(numerator_ns: u64, denominator: u64) -> Result<Self, FramePacingError> {
        if numerator_ns == 0 || denominator == 0 {
            return Err(FramePacingError::ZeroCadence);
        }
        if numerator_ns < denominator {
            return Err(FramePacingError::SubNanosecondCadence);
        }
        let (mut divisor, mut remainder) = (numerator_ns, denominator);
        while remainder != 0 {
            (divisor, remainder) = (remainder, divisor % remainder);
        }
        Ok(Self {
            numerator_ns: numerator_ns / divisor,
            denominator: denominator / divisor,
        })
    }

    pub const fn numerator_ns(self) -> u64 {
        self.numerator_ns
    }

    pub const fn denominator(self) -> u64 {
        self.denominator
    }

    /// Return the shortest integer interval between consecutive snapped deadlines.
    pub const fn shortest_interval_ns(self) -> u64 {
        self.numerator_ns / self.denominator
    }

    /// Return anchor plus ceil(slot * period), rejecting timestamp overflow.
    /// Slot zero returns the anchor; usable frame opportunities start at slot one.
    pub fn deadline_ns(self, anchor_ns: u64, slot: u64) -> Result<u64, FramePacingError> {
        let product = u128::from(slot) * u128::from(self.numerator_ns);
        let offset = product.div_ceil(u128::from(self.denominator));
        u64::try_from(u128::from(anchor_ns) + offset).map_err(|_| FramePacingError::TimeOverflow)
    }
}

/// Validated immutable cadence, lead and rolling latency window.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FramePacingConfig {
    cadence: FrameCadence,
    render_lead_ns: u64,
    latency_window: usize,
}

impl FramePacingConfig {
    /// A zero render lead is valid; late caller polls still issue just one latest-due slot.
    pub fn new(
        cadence: FrameCadence,
        render_lead_ns: u64,
        latency_window: usize,
    ) -> Result<Self, FramePacingError> {
        if render_lead_ns >= cadence.shortest_interval_ns() {
            return Err(FramePacingError::LeadTooLong);
        }
        if latency_window == 0 {
            return Err(FramePacingError::InvalidLatencyWindow);
        }
        Ok(Self {
            cadence,
            render_lead_ns,
            latency_window,
        })
    }

    pub const fn cadence(self) -> FrameCadence {
        self.cadence
    }

    pub const fn render_lead_ns(self) -> u64 {
        self.render_lead_ns
    }

    pub const fn latency_window(self) -> usize {
        self.latency_window
    }
}

/// A nonreusable opportunity identity scoped to one pacing policy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameOpportunityId {
    owner: OwnerId,
    sequence: u64,
}

/// One allowed frame opportunity, with anchored deadline and explicit skipped slots.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameOpportunity {
    pub id: FrameOpportunityId,
    /// One-based anchored cadence slot represented by this opportunity.
    pub slot: u64,
    /// Intended completion/presentation deadline, not an observed physical timestamp.
    pub deadline_ns: u64,
    pub render_at_ns: u64,
    pub issued_ns: u64,
    pub skipped_intervals: u64,
}

/// One policy decision, without sleeping or submitting renderer work.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PacingDecision {
    Wait { render_at_ns: u64, deadline_ns: u64 },
    Ready(FrameOpportunity),
    Outstanding(FrameOpportunity),
}

/// Caller-provided completion disposition; this policy does not verify presentation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameFeedback {
    Presented,
    Dropped,
}

/// Caller completion in nanoseconds; latency is since issuance and lateness floors at zero.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameCompletionReport {
    pub opportunity: FrameOpportunity,
    pub completed_ns: u64,
    pub latency_ns: u64,
    pub lateness_ns: u64,
    pub feedback: FrameFeedback,
}

/// Recent completion latency summary; the integer mean rounds downward.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LatencySummary {
    pub samples: usize,
    pub minimum_ns: u64,
    pub maximum_ns: u64,
    pub mean_ns: u64,
}

/// Current timeline counters and recent latency, not physical FPS evidence.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FramePacingMetrics {
    pub issued_frames: u64,
    pub completed_frames: u64,
    pub presented_frames: u64,
    pub dropped_frames: u64,
    pub missed_intervals: u64,
    pub late_completions: u64,
    pub last_completion_ns: Option<u64>,
    pub recent_latency: Option<LatencySummary>,
}

/// Caller-clock policy with one outstanding opportunity and exact anchored cadence; time is
/// monotonic. Late polls skip to the latest due slot without bursts; reset returns abandoned work.
pub struct FramePacer {
    owner: OwnerId,
    config: FramePacingConfig,
    anchor_ns: u64,
    last_observed_ns: u64,
    next_slot: u64,
    next_identity: u64,
    outstanding: Option<FrameOpportunity>,
    metrics: FramePacingMetrics,
    latencies: VecDeque<u64>,
}

impl FramePacer {
    /// Start a timeline after validating that its first deadline is representable.
    pub fn new(config: FramePacingConfig, anchor_ns: u64) -> Result<Self, FramePacingError> {
        config.cadence.deadline_ns(anchor_ns, 1)?;
        Ok(Self {
            owner: OwnerId::new(),
            config,
            anchor_ns,
            last_observed_ns: anchor_ns,
            next_slot: 1,
            next_identity: 0,
            outstanding: None,
            metrics: FramePacingMetrics::default(),
            latencies: VecDeque::new(),
        })
    }

    pub const fn config(&self) -> FramePacingConfig {
        self.config
    }

    pub const fn anchor_ns(&self) -> u64 {
        self.anchor_ns
    }

    pub const fn last_observed_ns(&self) -> u64 {
        self.last_observed_ns
    }

    pub const fn outstanding(&self) -> Option<FrameOpportunity> {
        self.outstanding
    }

    /// Read the next anchored slot deadline; a far-future timestamp may overflow explicitly.
    pub fn next_deadline_ns(&self) -> Result<u64, FramePacingError> {
        self.config
            .cadence
            .deadline_ns(self.anchor_ns, self.next_slot)
    }

    /// Observe time and return waiting, existing work, or one latest-due opportunity.
    /// Errors leave clock, outstanding state and metrics unchanged.
    pub fn request(&mut self, now_ns: u64) -> Result<PacingDecision, FramePacingError> {
        if now_ns < self.last_observed_ns {
            return Err(FramePacingError::TimeWentBackwards);
        }
        if let Some(frame) = self.outstanding {
            self.last_observed_ns = now_ns;
            return Ok(PacingDecision::Outstanding(frame));
        }
        let cadence = self.config.cadence;
        let lead = self.config.render_lead_ns;
        let effective = u128::from(now_ns - self.anchor_ns) + u128::from(lead);
        let due = effective * u128::from(cadence.denominator) / u128::from(cadence.numerator_ns);
        if due < u128::from(self.next_slot) {
            let deadline_ns = self.next_deadline_ns()?;
            self.last_observed_ns = now_ns;
            return Ok(PacingDecision::Wait {
                render_at_ns: deadline_ns - lead,
                deadline_ns,
            });
        }
        let slot = u64::try_from(due).map_err(|_| FramePacingError::TimeOverflow)?;
        let next_slot = slot.checked_add(1).ok_or(FramePacingError::TimeOverflow)?;
        let deadline_ns = cadence.deadline_ns(self.anchor_ns, slot)?;
        let skipped_intervals = slot - self.next_slot;
        self.next_identity += 1;
        let opportunity = FrameOpportunity {
            id: FrameOpportunityId {
                owner: self.owner,
                sequence: self.next_identity,
            },
            slot,
            deadline_ns,
            render_at_ns: deadline_ns - lead,
            issued_ns: now_ns,
            skipped_intervals,
        };
        self.next_slot = next_slot;
        self.last_observed_ns = now_ns;
        self.outstanding = Some(opportunity);
        self.metrics.issued_frames += 1;
        self.metrics.missed_intervals = self
            .metrics
            .missed_intervals
            .saturating_add(skipped_intervals);
        Ok(PacingDecision::Ready(opportunity))
    }

    /// Accept one caller completion, release outstanding work, and record metrics.
    /// Foreign/stale/duplicate identities and backward time leave state unchanged.
    pub fn complete(
        &mut self,
        id: FrameOpportunityId,
        completed_ns: u64,
        feedback: FrameFeedback,
    ) -> Result<FrameCompletionReport, FramePacingError> {
        let opportunity = self
            .outstanding
            .filter(|frame| frame.id == id)
            .ok_or(FramePacingError::UnknownOpportunity)?;
        if completed_ns < self.last_observed_ns {
            return Err(FramePacingError::TimeWentBackwards);
        }
        let latency_ns = completed_ns - opportunity.issued_ns;
        let lateness_ns = completed_ns.saturating_sub(opportunity.deadline_ns);
        let metrics = &mut self.metrics;
        metrics.completed_frames += 1;
        match feedback {
            FrameFeedback::Presented => metrics.presented_frames += 1,
            FrameFeedback::Dropped => metrics.dropped_frames += 1,
        }
        if lateness_ns > 0 {
            metrics.late_completions += 1;
        }
        metrics.last_completion_ns = Some(completed_ns);
        if self.latencies.len() == self.config.latency_window {
            self.latencies.pop_front();
        }
        self.latencies.push_back(latency_ns);
        self.outstanding = None;
        self.last_observed_ns = completed_ns;
        Ok(FrameCompletionReport {
            opportunity,
            completed_ns,
            latency_ns,
            lateness_ns,
            feedback,
        })
    }

    pub fn metrics(&self) -> FramePacingMetrics {
        let samples = self.latencies.len();
        let sum: u128 = self
            .latencies
            .iter()
            .map(|latency| u128::from(*latency))
            .sum();
        FramePacingMetrics {
            recent_latency: (samples > 0).then(|| LatencySummary {
                samples,
                minimum_ns: self.latencies.iter().copied().min().unwrap_or_default(),
                maximum_ns: self.latencies.iter().copied().max().unwrap_or_default(),
                mean_ns: (sum / samples as u128) as u64,
            }),
            ..self.metrics
        }
    }

    /// Start a new timeline, returning outstanding work explicitly; identities are never reused.
    /// Invalid first-deadline arithmetic leaves the previous timeline unchanged.
    pub fn reset(&mut self, anchor_ns: u64) -> Result<Option<FrameOpportunity>, FramePacingError> {
        self.config.cadence.deadline_ns(anchor_ns, 1)?;
        self.anchor_ns = anchor_ns;
        self.last_observed_ns = anchor_ns;
        self.next_slot = 1;
        self.metrics = FramePacingMetrics::default();
        self.latencies.clear();
        Ok(self.outstanding.take())
    }
}

pub const GDK_FRAME_HISTORY_LENGTH: usize = 16;
pub const GDK_DEFAULT_REFRESH_INTERVAL_US: i64 = 16_667;
pub const GDK_MAX_REFRESH_HISTORY_AGE_US: i64 = 150_000;
/// GTK repeats the layout phase at most this many times before painting.
pub const GDK_MAX_LAYOUT_PASSES: usize = 4;
const GDK_FRAME_PHASE_COUNT: usize = 7;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum GdkFramePhase {
    FlushEvents,
    BeforePaint,
    Update,
    Layout,
    Paint,
    AfterPaint,
    ResumeEvents,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct GdkFramePhases(u8);

impl GdkFramePhases {
    pub const NONE: Self = Self(0);

    pub fn from_bits(bits: u8) -> Result<Self, GdkFrameClockError> {
        if bits >> GDK_FRAME_PHASE_COUNT != 0 {
            Err(GdkFrameClockError::InvalidPhase)
        } else {
            Ok(Self(bits))
        }
    }

    pub const fn phase(phase: GdkFramePhase) -> Self {
        Self(1 << phase as u8)
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn bits(self) -> u8 {
        self.0
    }

    pub const fn contains(self, phase: GdkFramePhase) -> bool {
        self.0 & (1 << phase as u8) != 0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkFrameClockError {
    InvalidPhase,
    InvalidTime,
    UpdateUnderflow,
    FreezeUnderflow,
    Reentered,
    AlreadyComplete,
}

impl std::fmt::Display for GdkFrameClockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "frame clock: {self:?}")
    }
}

impl std::error::Error for GdkFrameClockError {}

#[derive(Clone, Copy, Default)]
struct TimingState {
    frame_counter: i64,
    frame_time_us: i64,
    predicted_presentation_time_us: i64,
    presentation_time_us: i64,
    refresh_interval_us: i64,
    complete: bool,
}

/// Shared per-frame timing record; complete timings no longer change.
#[derive(Clone)]
pub struct GdkFrameTimings(Rc<Cell<TimingState>>);

impl GdkFrameTimings {
    pub fn get_complete(&self) -> bool {
        self.0.get().complete
    }

    pub fn get_frame_counter(&self) -> i64 {
        self.0.get().frame_counter
    }

    pub fn get_frame_time(&self) -> i64 {
        self.0.get().frame_time_us
    }

    pub fn get_predicted_presentation_time(&self) -> i64 {
        self.0.get().predicted_presentation_time_us
    }

    pub fn get_presentation_time(&self) -> i64 {
        self.0.get().presentation_time_us
    }

    pub fn get_refresh_interval(&self) -> i64 {
        self.0.get().refresh_interval_us
    }

    pub fn ref_timings(&self) -> Self {
        self.clone()
    }

    pub fn unref(self) {}

    fn update(&self, edit: impl FnOnce(&mut TimingState)) -> Result<(), GdkFrameClockError> {
        let mut state = self.0.get();
        if state.complete {
            return Err(GdkFrameClockError::AlreadyComplete);
        }
        edit(&mut state);
        self.0.set(state);
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GdkRefreshInfo {
    pub refresh_interval_us: i64,
    pub predicted_presentation_time_us: i64,
}

struct GdkFrameClockInner {
    output_interval_us: Cell<i64>,
    counter: Cell<i64>,
    history: RefCell<VecDeque<GdkFrameTimings>>,
    requested: Cell<GdkFramePhases>,
    updating: Cell<u32>,
    frozen: Cell<u32>,
    // True until a frame finishes after creation or the last thaw (GDK's sleep serial reset).
    awaiting_first_frame: Cell<bool>,
    resume_phase: Cell<Option<GdkFramePhase>>,
    deadline: Cell<Option<i64>>,
    last_frame_us: Cell<Option<i64>>,
    last_observed_us: Cell<i64>,
    frame_time_us: Cell<Option<i64>>,
    driving: Cell<bool>,
    source: Box<dyn Fn() -> i64>,
    phases: [Signal<GdkFrameClock>; GDK_FRAME_PHASE_COUNT],
    scheduling: Signal<Option<i64>>,
}

/// Caller-thread driver owning callback phases and timing history, fed by an explicit scheduler.
/// Predictions never complete a timing; complete timings stay immutable after history eviction.
#[derive(Clone)]
pub struct GdkFrameClock(Rc<GdkFrameClockInner>);

#[derive(Clone)]
pub struct WeakGdkFrameClock(Weak<GdkFrameClockInner>);

impl WeakGdkFrameClock {
    pub fn upgrade(&self) -> Option<GdkFrameClock> {
        self.0.upgrade().map(GdkFrameClock)
    }
}

impl Default for GdkFrameClock {
    fn default() -> Self {
        Self::new()
    }
}

impl GdkFrameClock {
    pub fn new() -> Self {
        let epoch = std::time::Instant::now();
        Self::with_source(move || i64::try_from(epoch.elapsed().as_micros()).unwrap_or(i64::MAX))
    }

    /// Use a caller monotonic microsecond source; negative readings are rejected.
    pub fn with_source(source: impl Fn() -> i64 + 'static) -> Self {
        Self(Rc::new(GdkFrameClockInner {
            output_interval_us: Cell::new(GDK_DEFAULT_REFRESH_INTERVAL_US),
            counter: Cell::new(-1),
            history: RefCell::new(VecDeque::new()),
            requested: Cell::new(GdkFramePhases::NONE),
            updating: Cell::new(0),
            frozen: Cell::new(0),
            awaiting_first_frame: Cell::new(true),
            resume_phase: Cell::new(None),
            deadline: Cell::new(None),
            last_frame_us: Cell::new(None),
            last_observed_us: Cell::new(0),
            frame_time_us: Cell::new(None),
            driving: Cell::new(false),
            source: Box::new(source),
            phases: std::array::from_fn(|_| Signal::new()),
            scheduling: Signal::new(),
        }))
    }

    pub fn downgrade(&self) -> WeakGdkFrameClock {
        WeakGdkFrameClock(Rc::downgrade(&self.0))
    }

    pub fn same_object(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    /// Read the source, never moving backwards past an earlier observation.
    pub(crate) fn observe_monotonic_time(&self) -> Result<i64, GdkFrameClockError> {
        let now = (self.0.source)();
        if now < 0 {
            return Err(GdkFrameClockError::InvalidTime);
        }
        let now = now.max(self.0.last_observed_us.get());
        self.0.last_observed_us.set(now);
        Ok(now)
    }

    pub fn get_frame_time(&self) -> Result<i64, GdkFrameClockError> {
        match self.0.frame_time_us.get() {
            Some(time) => Ok(time),
            None => self.observe_monotonic_time(),
        }
    }

    pub fn get_frame_counter(&self) -> i64 {
        self.0.counter.get()
    }

    pub fn get_history_start(&self) -> i64 {
        self.0.history.borrow().front().map_or(
            self.get_frame_counter() + 1,
            GdkFrameTimings::get_frame_counter,
        )
    }

    pub fn get_current_timings(&self) -> Option<GdkFrameTimings> {
        self.get_timings(self.get_frame_counter())
    }

    pub fn get_timings(&self, counter: i64) -> Option<GdkFrameTimings> {
        let history = self.0.history.borrow();
        history
            .iter()
            .find(|timing| timing.get_frame_counter() == counter)
            .cloned()
    }

    /// Monitor cadence for clocks without presentation feedback. A zero
    /// rate restores the default, as on virtual outputs with no mode timing.
    pub fn set_output_refresh_millihz(&self, rate: i32) -> Result<(), GdkFrameClockError> {
        const MICROSECONDS_PER_MILLIHERTZ_PERIOD: i64 = 1_000_000_000;
        let rate = i64::from(rate);
        let interval = if rate > 0 {
            ((MICROSECONDS_PER_MILLIHERTZ_PERIOD + rate / 2) / rate).max(1)
        } else {
            GDK_DEFAULT_REFRESH_INTERVAL_US
        };
        if self.0.output_interval_us.replace(interval) != interval {
            self.schedule_unless_driving()?;
        }
        Ok(())
    }

    pub fn get_refresh_info(&self, base_time_us: i64) -> GdkRefreshInfo {
        let mut refresh = self.0.output_interval_us.get();
        for timings in self.0.history.borrow().iter().rev() {
            let timings = timings.0.get();
            if timings.refresh_interval_us != 0 {
                refresh = timings.refresh_interval_us;
            }
            if timings.presentation_time_us == 0 {
                continue;
            }
            let present = i128::from(timings.presentation_time_us);
            let base = i128::from(base_time_us);
            if present > base - i128::from(GDK_MAX_REFRESH_HISTORY_AGE_US) {
                let step = i128::from(refresh);
                let steps = if present < base {
                    (base - present + step - 1) / step
                } else {
                    0
                };
                return GdkRefreshInfo {
                    refresh_interval_us: refresh,
                    predicted_presentation_time_us: i64::try_from(present + steps * step)
                        .unwrap_or(i64::MAX),
                };
            }
            break;
        }
        GdkRefreshInfo {
            refresh_interval_us: refresh,
            predicted_presentation_time_us: 0,
        }
    }

    fn schedule(&self) -> Result<(), GdkFrameClockError> {
        let deadline = if self.work_pending() && !self.is_frozen() {
            let now = self.observe_monotonic_time()?;
            let minimum = match self
                .0
                .last_frame_us
                .get()
                .filter(|_| self.0.resume_phase.get().is_none())
            {
                Some(last) => last.saturating_add(self.get_refresh_info(now).refresh_interval_us),
                None => now,
            };
            let earliest = now.max(minimum);
            Some(
                self.0
                    .deadline
                    .get()
                    .map_or(earliest, |existing| existing.min(earliest)),
            )
        } else {
            None
        };
        self.set_deadline(deadline);
        Ok(())
    }

    /// Bring a pending paint forward after a discrete user action. Never create
    /// extra work, interrupt a frame or advance an animation-only wakeup.
    pub fn flush_input_frame(&self) -> Result<(), GdkFrameClockError> {
        let pending = self.0.requested.get();
        if self.0.driving.get()
            || self.is_frozen()
            || !(pending.contains(GdkFramePhase::Layout) || pending.contains(GdkFramePhase::Paint))
        {
            return Ok(());
        }
        if let Some(deadline) = self.0.deadline.get() {
            let now = self.observe_monotonic_time()?;
            if deadline > now {
                self.set_deadline(Some(now));
            }
        }
        Ok(())
    }

    fn set_deadline(&self, deadline: Option<i64>) {
        if self.0.deadline.replace(deadline) != deadline {
            // A nested reschedule delivers its newer deadline itself, so stale delivery stops.
            let ids = self.0.scheduling.snapshot_ids();
            let changed = || self.0.deadline.get() != deadline;
            self.0
                .scheduling
                .emit_in(&deadline, &ids, |_, ()| false, changed);
        }
    }

    fn schedule_unless_driving(&self) -> Result<(), GdkFrameClockError> {
        if self.0.driving.get() {
            Ok(())
        } else {
            self.schedule()
        }
    }

    fn work_pending(&self) -> bool {
        self.0.updating.get() != 0
            || self.0.requested.get() != GdkFramePhases::NONE
            || self.0.resume_phase.get().is_some()
    }

    /// Drop requested phases, updaters and the wakeup, as GDK disposes a destroyed window's clock.
    pub(crate) fn dispose(&self) {
        self.0.requested.set(GdkFramePhases::NONE);
        self.0.updating.set(0);
        self.0.resume_phase.set(None);
        if self.0.deadline.replace(None).is_some() {
            self.0.scheduling.emit(&None);
        }
    }

    pub(crate) fn is_frozen(&self) -> bool {
        self.0.frozen.get() != 0
    }

    pub(crate) fn freeze_count(&self) -> u32 {
        self.0.frozen.get()
    }

    pub(crate) fn freeze(&self) -> Result<(), GdkFrameClockError> {
        self.0.frozen.set(self.0.frozen.get() + 1);
        self.schedule()
    }

    pub(crate) fn thaw(&self) -> Result<(), GdkFrameClockError> {
        let count = self
            .0
            .frozen
            .get()
            .checked_sub(1)
            .ok_or(GdkFrameClockError::FreezeUnderflow)?;
        self.0.frozen.set(count);
        if count == 0 {
            self.0.awaiting_first_frame.set(true);
        }
        self.schedule_unless_driving()
    }

    /// GDK's slept_before: false for the first frame after creation or a full thaw, when the
    /// idle runs at once; later frames follow a wait for the next frame interval.
    pub(crate) fn slept_before_frame(&self) -> bool {
        !self.0.awaiting_first_frame.get()
    }

    /// Mark the timings complete without presentation feedback, as GDK X11 does at after-paint
    /// when no frame-drawn message will follow; already complete timings stay unchanged.
    pub(crate) fn complete_timings(&self, timings: &GdkFrameTimings) {
        let _ = timings.update(|state| state.complete = true);
    }

    pub fn request_phase(&self, phases: GdkFramePhases) -> Result<(), GdkFrameClockError> {
        // Multiple invalidations before the same deadline only add phase
        // bits. The next drive drains them together, preserving input order.
        self.0.requested.set(self.0.requested.get().union(phases));
        if self.0.deadline.get().is_some() {
            return Ok(());
        }
        self.schedule_unless_driving()
    }

    /// The updater count always increments; an error only reports failed scheduling.
    pub fn begin_updating(&self) -> Result<(), GdkFrameClockError> {
        self.0.updating.set(self.0.updating.get() + 1);
        self.schedule_unless_driving()
    }

    pub fn end_updating(&self) -> Result<(), GdkFrameClockError> {
        let count = self
            .0
            .updating
            .get()
            .checked_sub(1)
            .ok_or(GdkFrameClockError::UpdateUnderflow)?;
        self.0.updating.set(count);
        self.schedule_unless_driving()
    }

    pub fn next_wakeup_us(&self) -> Option<i64> {
        self.0.deadline.get()
    }

    fn consume(&self, phase: GdkFramePhase) -> bool {
        let requested = self.0.requested.get();
        self.0
            .requested
            .set(GdkFramePhases(requested.0 & !(1 << phase as u8)));
        requested.contains(phase)
    }

    fn emit(&self, phase: GdkFramePhase) {
        self.0.phases[phase as usize].emit(self);
    }

    pub fn drive(&self) -> Result<bool, GdkFrameClockError> {
        self.drive_at(self.observe_monotonic_time()?)
    }

    /// Run the due frame phases; returns false when no wakeup is due at this time.
    pub fn drive_at(&self, now_us: i64) -> Result<bool, GdkFrameClockError> {
        if self.0.driving.get() {
            return Err(GdkFrameClockError::Reentered);
        }
        if now_us < 0 || now_us < self.0.last_observed_us.get() {
            return Err(GdkFrameClockError::InvalidTime);
        }
        self.0.last_observed_us.set(now_us);
        if self
            .0
            .deadline
            .get()
            .is_none_or(|deadline| now_us < deadline)
        {
            return Ok(false);
        }
        self.0.driving.set(true);
        self.0.deadline.set(None);
        if !self.is_frozen() && self.consume(GdkFramePhase::FlushEvents) {
            self.emit(GdkFramePhase::FlushEvents);
        }
        let non_frame = GdkFramePhases::phase(GdkFramePhase::FlushEvents)
            .union(GdkFramePhases::phase(GdkFramePhase::ResumeEvents));
        if !self.is_frozen()
            && (self.0.resume_phase.get().is_some()
                || self.0.updating.get() != 0
                || self.0.requested.get().bits() & !non_frame.bits() != 0)
        {
            let resume = self.0.resume_phase.take();
            let frame_time = match (resume, self.0.last_frame_us.get()) {
                (Some(_), Some(last)) => last,
                _ => self.begin_frame(now_us.max(self.0.last_observed_us.get())),
            };
            self.0.frame_time_us.set(Some(frame_time));
            self.dispatch_frame_from(resume.unwrap_or(GdkFramePhase::BeforePaint));
            self.0.frame_time_us.set(None);
        }
        if self.consume(GdkFramePhase::ResumeEvents) {
            self.emit(GdkFramePhase::ResumeEvents);
        }
        self.0.driving.set(false);
        self.schedule()?;
        Ok(true)
    }

    fn begin_frame(&self, now_us: i64) -> i64 {
        let counter = self.get_frame_counter() + 1;
        let timings = GdkFrameTimings(Rc::new(Cell::new(TimingState {
            frame_counter: counter,
            frame_time_us: now_us,
            predicted_presentation_time_us: self
                .get_refresh_info(now_us)
                .predicted_presentation_time_us,
            ..TimingState::default()
        })));
        self.0.counter.set(counter);
        self.0.last_frame_us.set(Some(now_us));
        let mut history = self.0.history.borrow_mut();
        if history.len() == GDK_FRAME_HISTORY_LENGTH {
            history.pop_front();
        }
        history.push_back(timings);
        now_us
    }

    fn dispatch_frame_from(&self, first: GdkFramePhase) {
        let phases = [
            GdkFramePhase::BeforePaint,
            GdkFramePhase::Update,
            GdkFramePhase::Layout,
            GdkFramePhase::Paint,
            GdkFramePhase::AfterPaint,
        ];
        for phase in phases
            .into_iter()
            .filter(|phase| *phase as u8 >= first as u8)
        {
            if self.is_frozen() {
                self.0.resume_phase.set(Some(phase));
                return;
            }
            match phase {
                GdkFramePhase::Update => {
                    if self.consume(phase) || self.0.updating.get() != 0 {
                        self.emit(phase);
                    }
                }
                GdkFramePhase::Layout => {
                    for _ in 0..GDK_MAX_LAYOUT_PASSES {
                        if self.is_frozen() || !self.consume(phase) {
                            break;
                        }
                        self.emit(phase);
                    }
                    if self.is_frozen() {
                        self.0.resume_phase.set(Some(phase));
                        return;
                    }
                }
                GdkFramePhase::Paint => {
                    if self.consume(phase) {
                        self.emit(phase);
                    }
                }
                _ => {
                    self.consume(phase);
                    self.emit(phase);
                }
            }
        }
        self.0.resume_phase.set(None);
        self.0.awaiting_first_frame.set(false);
    }

    /// Record presentation feedback in this clock's epoch; zero denotes unknown.
    /// Complete freezes every value.
    pub fn observe_presentation(
        &self,
        timings: &GdkFrameTimings,
        presentation_time_us: i64,
        refresh_interval_us: i64,
        complete: bool,
    ) -> Result<(), GdkFrameClockError> {
        if presentation_time_us < 0 || refresh_interval_us < 0 {
            return Err(GdkFrameClockError::InvalidTime);
        }
        timings.update(|state| {
            state.presentation_time_us = presentation_time_us;
            state.refresh_interval_us = refresh_interval_us;
            state.complete = complete;
        })
    }

    pub fn set_prediction(
        &self,
        timings: &GdkFrameTimings,
        predicted_us: i64,
    ) -> Result<(), GdkFrameClockError> {
        if predicted_us < 0 {
            return Err(GdkFrameClockError::InvalidTime);
        }
        timings.update(|state| state.predicted_presentation_time_us = predicted_us)
    }

    pub fn connect_phase(
        &self,
        phase: GdkFramePhase,
        callback: impl Fn(&GdkFrameClock) + 'static,
    ) -> HandlerId {
        self.0.phases[phase as usize].connect(callback)
    }

    pub fn connect_schedule(&self, callback: impl Fn(&Option<i64>) + 'static) -> HandlerId {
        self.0.scheduling.connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0
            .phases
            .iter()
            .any(|signal| signal.disconnect(handler))
            || self.0.scheduling.disconnect(handler)
    }
}

/// GDK's frame clock idle: each wakeup arms one context task that awaits it and drives the clock,
/// a cleared one cancels it. Holds clock and context weakly; dropping detaches and cancels.
pub(crate) struct GdkFrameClockIdle(Rc<FrameClockIdleInner>);

struct FrameClockIdleInner {
    clock: WeakGdkFrameClock,
    context: crate::context::WeakMainContext,
    handler: Cell<Option<HandlerId>>,
    task: Cell<Option<crate::context::TaskId>>,
}

impl GdkFrameClockIdle {
    pub(crate) fn attach(clock: &GdkFrameClock, context: &crate::context::MainContext) -> Self {
        let inner = Rc::new(FrameClockIdleInner {
            clock: clock.downgrade(),
            context: context.downgrade(),
            handler: Cell::new(None),
            task: Cell::new(None),
        });
        let weak = Rc::downgrade(&inner);
        let handler = clock.connect_schedule(move |deadline| {
            if let Some(inner) = weak.upgrade() {
                inner.arm(*deadline);
            }
        });
        inner.handler.set(Some(handler));
        // A wakeup scheduled before attachment is not emitted again.
        inner.arm(clock.next_wakeup_us());
        Self(inner)
    }

    pub(crate) fn drives(&self, clock: &GdkFrameClock) -> bool {
        self.0
            .clock
            .upgrade()
            .is_some_and(|own| own.same_object(clock))
    }
}

impl FrameClockIdleInner {
    // The task forgets itself before driving, so the reschedule at the frame's end arms anew.
    fn arm(self: &Rc<Self>, deadline: Option<i64>) {
        let Some(context) = self.context.upgrade() else {
            return;
        };
        if let Some(task) = self.task.take() {
            context.cancel(task);
        }
        let (Some(deadline), Some(clock)) = (deadline, self.clock.upgrade()) else {
            return;
        };
        let wait = clock
            .observe_monotonic_time()
            .map_or(0, |now| deadline.saturating_sub(now));
        let wait = Duration::from_micros(u64::try_from(wait).unwrap_or(0));
        let due = Instant::now()
            .checked_add(wait)
            .unwrap_or_else(Instant::now);
        let timer = context.deadline(due);
        let weak = Rc::downgrade(self);
        let task = context.spawn_local(async move {
            timer.await;
            let Some(inner) = weak.upgrade() else {
                return;
            };
            inner.task.set(None);
            if let Some(clock) = inner.clock.upgrade() {
                let now = clock.observe_monotonic_time().unwrap_or(deadline);
                let _ = clock.drive_at(now.max(deadline));
            }
        });
        self.task.set(Some(task));
    }
}

impl Drop for FrameClockIdleInner {
    fn drop(&mut self) {
        if let (Some(handler), Some(clock)) = (self.handler.take(), self.clock.upgrade()) {
            clock.disconnect(handler);
        }
        if let (Some(task), Some(context)) = (self.task.take(), self.context.upgrade()) {
            context.cancel(task);
        }
    }
}
