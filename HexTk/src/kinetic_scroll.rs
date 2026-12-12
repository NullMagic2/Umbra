//! Module: hex_toolkit.kinetic_scroll
//! Purpose: Evolve one fractional scrolling axis from explicit caller time.
//! Created: 2026-10-06
//! Architecture: Caller monotonic time advances owned axis motion with no clocks, widgets,
//! callbacks or host I/O; coordinates and velocity stay fractional.
//! Provenance: GTK 3.24.52 gtkkineticscrolling.c/.h, Lieven van der Heide and GTK contributors,
//! LGPL-2.0-or-later. Independent Rust model: keeps exponential decay and critically damped
//! edge return; keeps fractional stops, drops the one-pixel cutoff, honors overshoot width,
//! fixes the overshoot clamp mismatch; equilibrium crossing ends return, resize rebases motion.

use crate::adjustment::AdjustmentSnapshot;
use crate::frame_pacing::NANOSECONDS_PER_SECOND;
use std::fmt;

/// Maximum absolute coordinate, including the overshoot band.
pub const MAX_KINETIC_POSITION: f64 = i32::MAX as f64;
/// Maximum absolute initial or evaluated velocity, in logical units per second.
pub const MAX_KINETIC_VELOCITY: f64 = 1_000_000_000.0;
/// Source-inspired decay friction, in inverse seconds.
pub const DEFAULT_KINETIC_DECAY_FRICTION: f64 = 4.0;
/// Source-inspired edge-return friction; spring frequency is half this value.
pub const DEFAULT_KINETIC_EDGE_FRICTION: f64 = 20.0;
/// ScrolledWindow's requested overshoot width, actually honored by this model.
pub const DEFAULT_KINETIC_OVERSHOOT: f64 = 100.0;
/// Fractional position and velocity stop tolerance used by default.
pub const DEFAULT_KINETIC_STOP_TOLERANCE: f64 = 0.01;
const ROOT_ITERATIONS: usize = 48;

/// Invalid inputs or an unrepresentable motion operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KineticError {
    NonFinite,
    /// Lower exceeds upper, or coordinates exceed the finite coordinate domain.
    InvalidBounds,
    /// Friction or stop tolerance is not positive, or overshoot width is negative.
    InvalidParameters,
    /// Position is outside the overshoot band or velocity exceeds its cap.
    InvalidMotion,
    /// Supplied time precedes the last accepted caller observation.
    TimeWentBackwards,
    /// A computed quantity exceeds the finite coordinate/velocity domain.
    ArithmeticOverflow,
}

impl fmt::Display for KineticError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "kinetic scrolling rejected: {self:?}")
    }
}

impl std::error::Error for KineticError {}

/// Inclusive minimum and page-adjusted maximum scroll positions, in logical units.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct KineticBounds {
    lower: f64,
    upper: f64,
}

impl KineticBounds {
    /// Equal bounds represent one fixed edge.
    pub fn new(lower: f64, upper: f64) -> Result<Self, KineticError> {
        finite(lower)?;
        finite(upper)?;
        if lower > upper || lower.abs() > MAX_KINETIC_POSITION || upper.abs() > MAX_KINETIC_POSITION
        {
            return Err(KineticError::InvalidBounds);
        }
        Ok(Self { lower, upper })
    }

    /// Lower and max(lower, upper - page_size); negative page size or reversed fields reject.
    pub fn from_adjustment(snapshot: AdjustmentSnapshot) -> Result<Self, KineticError> {
        for value in [snapshot.lower, snapshot.upper, snapshot.page_size] {
            finite(value)?;
        }
        if snapshot.page_size < 0.0 || snapshot.upper < snapshot.lower {
            return Err(KineticError::InvalidBounds);
        }
        let upper = snapshot.upper - snapshot.page_size;
        Self::new(snapshot.lower, upper.max(snapshot.lower))
    }

    pub fn lower(self) -> f64 {
        self.lower
    }

    pub fn upper(self) -> f64 {
        self.upper
    }

    fn clamp(self, position: f64) -> f64 {
        position.clamp(self.lower, self.upper)
    }
}

/// Motion policy; values are immutable after construction.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct KineticParameters {
    decay_friction: f64,
    edge_friction: f64,
    overshoot_width: f64,
    stop_velocity: f64,
    stop_distance: f64,
}

impl Default for KineticParameters {
    fn default() -> Self {
        Self {
            decay_friction: DEFAULT_KINETIC_DECAY_FRICTION,
            edge_friction: DEFAULT_KINETIC_EDGE_FRICTION,
            overshoot_width: DEFAULT_KINETIC_OVERSHOOT,
            stop_velocity: DEFAULT_KINETIC_STOP_TOLERANCE,
            stop_distance: DEFAULT_KINETIC_STOP_TOLERANCE,
        }
    }
}

impl KineticParameters {
    /// Frictions are inverse seconds, width/distance logical units and stop velocity
    /// logical units per second. Zero width disables overshooting and stops at an edge.
    pub fn new(
        decay_friction: f64,
        edge_friction: f64,
        overshoot_width: f64,
        stop_velocity: f64,
        stop_distance: f64,
    ) -> Result<Self, KineticError> {
        let positive = [decay_friction, edge_friction, stop_velocity, stop_distance];
        for value in positive.into_iter().chain([overshoot_width]) {
            finite(value)?;
        }
        if positive.iter().any(|value| *value <= 0.0) || overshoot_width < 0.0 {
            return Err(KineticError::InvalidParameters);
        }
        Ok(Self {
            decay_friction,
            edge_friction,
            overshoot_width,
            stop_velocity,
            stop_distance,
        })
    }
}

/// The edge targeted by critically damped return.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KineticEdge {
    Lower,
    Upper,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KineticPhase {
    /// Exponential velocity decay inside the normal range.
    Decelerating,
    Returning(KineticEdge),
    /// Settled or explicitly stopped; later ticks only advance caller time.
    Finished,
}

/// Owned axis motion. Failed operations leave the state unchanged.
#[derive(Clone, Copy, Debug)]
pub struct KineticScroll {
    bounds: KineticBounds,
    parameters: KineticParameters,
    timestamp_ns: u64,
    position: f64,
    velocity: f64,
    phase: KineticPhase,
}

impl KineticScroll {
    /// Out-of-bounds position begins return; low interior velocity finishes without snapping.
    pub fn new(
        bounds: KineticBounds,
        parameters: KineticParameters,
        position: f64,
        velocity: f64,
        timestamp_ns: u64,
    ) -> Result<Self, KineticError> {
        validate_band(bounds, parameters)?;
        validate_motion(bounds, parameters, position, velocity)?;
        let mut motion = Self {
            bounds,
            parameters,
            timestamp_ns,
            position,
            velocity,
            phase: KineticPhase::Finished,
        };
        motion.rebase();
        Ok(motion)
    }

    pub fn bounds(&self) -> KineticBounds {
        self.bounds
    }

    pub fn parameters(&self) -> KineticParameters {
        self.parameters
    }

    pub fn timestamp_ns(&self) -> u64 {
        self.timestamp_ns
    }

    /// Fractional coordinate, potentially outside the normal bounds.
    pub fn position(&self) -> f64 {
        self.position
    }

    /// Normal-range value suitable for a clamping Adjustment.
    pub fn clamped_position(&self) -> f64 {
        self.bounds.clamp(self.position)
    }

    /// Logical units per second; exactly zero after finishing.
    pub fn velocity(&self) -> f64 {
        self.velocity
    }

    pub fn phase(&self) -> KineticPhase {
        self.phase
    }

    /// Evolve through the whole caller interval, including time after an edge hit.
    pub fn advance_to(&mut self, timestamp_ns: u64) -> Result<(), KineticError> {
        let mut next = *self;
        next.advance(timestamp_ns)?;
        *self = next;
        Ok(())
    }

    /// Replace the trajectory at a nondecreasing timestamp; velocity is not accumulated.
    pub fn restart(
        &mut self,
        position: f64,
        velocity: f64,
        timestamp_ns: u64,
    ) -> Result<(), KineticError> {
        interval(self.timestamp_ns, timestamp_ns)?;
        *self = Self::new(
            self.bounds,
            self.parameters,
            position,
            velocity,
            timestamp_ns,
        )?;
        Ok(())
    }

    /// Advance under old bounds, then rebase on new ones; a position outside the new overshoot
    /// band is clamped and loses velocity. Finished positions stay fractional.
    pub fn resize(&mut self, bounds: KineticBounds, timestamp_ns: u64) -> Result<(), KineticError> {
        validate_band(bounds, self.parameters)?;
        let mut next = *self;
        next.advance(timestamp_ns)?;
        if next.bounds != bounds {
            next.bounds = bounds;
            let width = next.parameters.overshoot_width;
            let position = next
                .position
                .clamp(bounds.lower - width, bounds.upper + width);
            if position != next.position {
                next.position = position;
                next.velocity = 0.0;
            }
            next.rebase();
        }
        *self = next;
        Ok(())
    }

    /// Stop at the position clamped to normal bounds without evolving the old trajectory.
    pub fn stop(&mut self, timestamp_ns: u64) -> Result<(), KineticError> {
        interval(self.timestamp_ns, timestamp_ns)?;
        self.position = self.clamped_position();
        self.velocity = 0.0;
        self.phase = KineticPhase::Finished;
        self.timestamp_ns = timestamp_ns;
        Ok(())
    }

    fn rebase(&mut self) {
        self.phase = if self.position < self.bounds.lower {
            KineticPhase::Returning(KineticEdge::Lower)
        } else if self.position > self.bounds.upper {
            KineticPhase::Returning(KineticEdge::Upper)
        } else if self.velocity.abs() <= self.parameters.stop_velocity {
            self.velocity = 0.0;
            KineticPhase::Finished
        } else {
            KineticPhase::Decelerating
        };
    }

    fn finish(&mut self, position: f64) {
        self.position = position;
        self.velocity = 0.0;
        self.phase = KineticPhase::Finished;
    }

    fn advance(&mut self, timestamp_ns: u64) -> Result<(), KineticError> {
        let mut remaining = interval(self.timestamp_ns, timestamp_ns)?;
        while remaining > 0.0 {
            remaining = match self.phase {
                KineticPhase::Decelerating => self.decay(remaining),
                KineticPhase::Returning(edge) => self.edge_return(edge, remaining),
                KineticPhase::Finished => break,
            };
        }
        validate_motion(self.bounds, self.parameters, self.position, self.velocity)
            .map_err(|_| KineticError::ArithmeticOverflow)?;
        self.timestamp_ns = timestamp_ns;
        Ok(())
    }

    fn edge_position(&self, edge: KineticEdge) -> f64 {
        match edge {
            KineticEdge::Lower => self.bounds.lower,
            KineticEdge::Upper => self.bounds.upper,
        }
    }

    fn decay(&mut self, duration: f64) -> f64 {
        let friction = self.parameters.decay_friction;
        if self.velocity.abs() <= self.parameters.stop_velocity {
            self.finish(self.position);
            return 0.0;
        }
        let stop_time = (self.velocity.abs() / self.parameters.stop_velocity).ln() / friction;
        let edge = if self.velocity < 0.0 {
            KineticEdge::Lower
        } else {
            KineticEdge::Upper
        };
        let target = self.edge_position(edge);
        let ratio = (target - self.position) * friction / self.velocity;
        // An asymptote exactly at the edge never crosses it in finite time.
        let hit_time = if (0.0..1.0).contains(&ratio) {
            -(-ratio).ln_1p() / friction
        } else {
            f64::INFINITY
        };
        let elapsed = duration.min(stop_time).min(hit_time);
        let position = self.position + self.velocity * -(-friction * elapsed).exp_m1() / friction;
        let velocity = self.velocity * (-friction * elapsed).exp();
        if hit_time <= duration && hit_time <= stop_time {
            if self.parameters.overshoot_width == 0.0 {
                self.finish(target);
                return 0.0;
            }
            self.position = target;
            self.velocity = velocity;
            self.phase = KineticPhase::Returning(edge);
            return (duration - hit_time).max(0.0);
        }
        let position = self.bounds.clamp(position);
        if stop_time <= duration {
            self.finish(position);
        } else {
            self.position = position;
            self.velocity = velocity;
        }
        0.0
    }

    fn edge_return(&mut self, edge: KineticEdge, duration: f64) -> f64 {
        let target = self.edge_position(edge);
        let sign = match edge {
            KineticEdge::Lower => -1.0,
            KineticEdge::Upper => 1.0,
        };
        let frequency = self.parameters.edge_friction / 2.0;
        let width = self.parameters.overshoot_width;
        // Add/subtract can differ by an ulp at large origins; rebuild the relative band
        // instead of treating the rounding as a second cap event.
        let displacement = ((self.position - target) * sign).clamp(0.0, width);
        let velocity = self.velocity * sign;
        let slope = velocity + frequency * displacement;
        // Return is absorbing at equilibrium, avoiding an inward high-speed bounce.
        let crossing = if displacement > 0.0 && slope < 0.0 {
            -displacement / slope
        } else if displacement == 0.0 && velocity <= 0.0 {
            0.0
        } else {
            f64::INFINITY
        };
        let peak = if slope > 0.0 && velocity > 0.0 {
            velocity / (frequency * slope)
        } else {
            0.0
        };
        let monotone_end = duration.min(crossing).min(peak);
        if spring(displacement, velocity, frequency, monotone_end).0 > width {
            // Bisect for the overshoot cap; motion then rests at the cap with zero velocity.
            let (mut lower, mut upper) = (0.0, monotone_end);
            for _ in 0..ROOT_ITERATIONS {
                let middle = lower + (upper - lower) / 2.0;
                if spring(displacement, velocity, frequency, middle).0 >= width {
                    upper = middle;
                } else {
                    lower = middle;
                }
            }
            if width == 0.0 {
                self.finish(target);
                return 0.0;
            }
            self.position = target + sign * width;
            self.velocity = 0.0;
            return (duration - upper).max(0.0);
        }
        if crossing <= duration {
            self.finish(target);
            return 0.0;
        }
        let (distance, new_velocity) = spring(displacement, velocity, frequency, duration);
        self.position = target + sign * distance;
        self.velocity = sign * new_velocity;
        if distance.abs() <= self.parameters.stop_distance
            && new_velocity.abs() <= self.parameters.stop_velocity
        {
            self.finish(target);
        }
        0.0
    }
}

fn spring(displacement: f64, velocity: f64, frequency: f64, time: f64) -> (f64, f64) {
    let slope = velocity + frequency * displacement;
    let decay = (-frequency * time).exp();
    (
        (displacement + slope * time) * decay,
        (velocity - frequency * slope * time) * decay,
    )
}

fn finite(value: f64) -> Result<(), KineticError> {
    if value.is_finite() {
        Ok(())
    } else {
        Err(KineticError::NonFinite)
    }
}

fn interval(before: u64, after: u64) -> Result<f64, KineticError> {
    let elapsed = after
        .checked_sub(before)
        .ok_or(KineticError::TimeWentBackwards)?;
    Ok(elapsed as f64 / NANOSECONDS_PER_SECOND as f64)
}

fn validate_band(bounds: KineticBounds, parameters: KineticParameters) -> Result<(), KineticError> {
    let width = parameters.overshoot_width;
    if bounds.lower - width < -MAX_KINETIC_POSITION || bounds.upper + width > MAX_KINETIC_POSITION {
        return Err(KineticError::InvalidBounds);
    }
    Ok(())
}

fn validate_motion(
    bounds: KineticBounds,
    parameters: KineticParameters,
    position: f64,
    velocity: f64,
) -> Result<(), KineticError> {
    finite(position)?;
    finite(velocity)?;
    let width = parameters.overshoot_width;
    if position < bounds.lower - width
        || position > bounds.upper + width
        || velocity.abs() > MAX_KINETIC_VELOCITY
    {
        return Err(KineticError::InvalidMotion);
    }
    Ok(())
}
