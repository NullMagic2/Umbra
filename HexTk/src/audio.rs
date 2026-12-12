//! Module: hex_toolkit::audio
//! Purpose: Own virtual audio profiles, channel gain and deferred control results.
//! Created: 2026-10-05
//! Architecture: Virtual controls and PCM processing; weak AudioController tasks run on
//! MainContext without native device or service access.
use crate::context::{MainContext, TaskId};
use crate::signal::{HandlerId, Signal};
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::task::{Context, Poll, Waker};

/// Maximum frames accepted by one virtual PCM rendering request.
pub const MAX_PCM_FRAMES: usize = 65_536;

/// Explicit application/backend identity for one catalog card.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct AudioCardId(u64);

impl AudioCardId {
    /// Preserve a backend-assigned identifier; no value denotes a default card.
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    pub const fn value(self) -> u64 {
        self.0
    }
}

/// A named position in the virtual interleaved PCM frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChannelPosition {
    FrontLeft,
    FrontRight,
    FrontCenter,
    /// Low-frequency effects channel.
    LowFrequency,
    RearLeft,
    RearRight,
    SideLeft,
    SideRight,
    RearLeftCenter,
    RearRightCenter,
}

use ChannelPosition::{
    FrontCenter, FrontLeft, FrontRight, LowFrequency, RearLeft, RearLeftCenter, RearRight,
    RearRightCenter, SideLeft, SideRight,
};

const STEREO_CHANNELS: [ChannelPosition; 2] = [FrontLeft, FrontRight];
const SURROUND_51_CHANNELS: [ChannelPosition; 6] = [
    FrontLeft,
    FrontRight,
    FrontCenter,
    LowFrequency,
    RearLeft,
    RearRight,
];
const SURROUND_71_CHANNELS: [ChannelPosition; 8] = [
    FrontLeft,
    FrontRight,
    FrontCenter,
    LowFrequency,
    RearLeft,
    RearRight,
    SideLeft,
    SideRight,
];
const SIDE_51_CHANNELS: [ChannelPosition; 6] = [
    FrontLeft,
    FrontRight,
    FrontCenter,
    LowFrequency,
    SideLeft,
    SideRight,
];

/// Linux HDA HDMI eight-channel layout (CEA rear-center plus rear pairs), distinct from
/// the side/rear virtual 7.1 layout; matching it does not establish a device's real map.
pub const HDA_SURROUND_71_CHANNELS: [ChannelPosition; 8] = [
    FrontLeft,
    FrontRight,
    RearLeftCenter,
    RearRightCenter,
    FrontCenter,
    LowFrequency,
    RearLeft,
    RearRight,
];

pub const HDA_SURROUND_51_CHANNELS: [ChannelPosition; 6] = [
    FrontLeft,
    FrontRight,
    RearLeft,
    RearRight,
    FrontCenter,
    LowFrequency,
];

/// Explicit virtual channel layouts, independent of native PCM format conventions.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum SoundMode {
    /// Two channels: front left and front right.
    Stereo,
    /// Six channels: front left/right, center, LFE, rear left/right.
    Surround51,
    /// Eight channels: 5.1 positions followed by side left/right.
    Surround71,
}

impl SoundMode {
    /// Return the exact interleaved order used by VirtualMixer for this mode.
    pub const fn channels(self) -> &'static [ChannelPosition] {
        match self {
            Self::Stereo => &STEREO_CHANNELS,
            Self::Surround51 => &SURROUND_51_CHANNELS,
            Self::Surround71 => &SURROUND_71_CHANNELS,
        }
    }

    /// Linux HDA's explicit default PCM slot order. Callers must still qualify
    /// the selected device's actual map and receiver before using these slots.
    pub const fn hda_channels(self) -> &'static [ChannelPosition] {
        match self {
            Self::Stereo => &STEREO_CHANNELS,
            Self::Surround51 => &HDA_SURROUND_51_CHANNELS,
            Self::Surround71 => &HDA_SURROUND_71_CHANNELS,
        }
    }

    /// Whether positions is a duplicate-free permutation of this mode's channels, or of the
    /// side 5.1 or HDA 7.1 alternatives for the matching mode.
    pub fn accepts_positions(self, positions: &[ChannelPosition]) -> bool {
        let duplicate = positions
            .iter()
            .enumerate()
            .any(|(index, position)| positions[..index].contains(position));
        if positions.len() != self.channels().len() || duplicate {
            return false;
        }
        let covers = |layout: &[ChannelPosition]| layout.iter().all(|p| positions.contains(p));
        covers(self.channels())
            || (self == Self::Surround51 && covers(&SIDE_51_CHANNELS))
            || (self == Self::Surround71 && covers(&HDA_SURROUND_71_CHANNELS))
    }
}

/// A validated finite normalized volume, without amplification above unity.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Volume(f32);

impl Volume {
    pub const SILENT: Self = Self(0.0);
    pub const FULL: Self = Self(1.0);

    /// Validate a finite gain in the inclusive unit interval.
    pub fn new(value: f32) -> Result<Self, AudioError> {
        if (0.0..=1.0).contains(&value) {
            Ok(Self(value))
        } else {
            Err(AudioError::InvalidVolume)
        }
    }

    pub const fn value(self) -> f32 {
        self.0
    }
}

/// Explicit failures of owned audio catalog, controls or virtual PCM input.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioError {
    /// A card name was empty or whitespace-only.
    EmptyCardName,
    /// A card advertised no profiles.
    EmptyProfiles,
    /// A card advertised one profile more than once.
    DuplicateProfiles,
    /// The catalog contains duplicate card identifiers.
    DuplicateCard,
    UnknownCard,
    /// The selected card does not advertise the requested mode.
    UnsupportedMode,
    /// No card/mode has been selected for channel controls or PCM processing.
    NoSelection,
    /// A selected mode does not contain this channel position.
    UnsupportedChannel,
    /// A volume was nonfinite or outside the unit interval.
    InvalidVolume,
    /// PCM data was not a whole number of interleaved frames.
    InvalidPcmShape,
    /// A normalized PCM sample was nonfinite or outside minus one through one.
    InvalidSample,
    /// The request exceeded MAX_PCM_FRAMES.
    BufferTooLarge,
}

/// An owned validated virtual card capability descriptor.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioCard {
    id: AudioCardId,
    name: String,
    modes: Vec<SoundMode>,
}

impl AudioCard {
    /// Validate a readable name and a nonempty, nonduplicate mode list.
    pub fn new(
        id: AudioCardId,
        name: impl Into<String>,
        modes: Vec<SoundMode>,
    ) -> Result<Self, AudioError> {
        let name = name.into();
        if name.trim().is_empty() {
            return Err(AudioError::EmptyCardName);
        }
        if modes.is_empty() {
            return Err(AudioError::EmptyProfiles);
        }
        if modes.iter().collect::<BTreeSet<_>>().len() != modes.len() {
            return Err(AudioError::DuplicateProfiles);
        }
        Ok(Self { id, name, modes })
    }

    pub const fn id(&self) -> AudioCardId {
        self.id
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn modes(&self) -> &[SoundMode] {
        &self.modes
    }
}

/// An explicit card and supported profile selection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioSelection {
    pub card: AudioCardId,
    pub mode: SoundMode,
}

/// One owned channel setting; muting does not discard its volume.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChannelControl {
    pub position: ChannelPosition,
    pub volume: Volume,
    pub muted: bool,
}

/// Owned control state. Without a selection channels is empty; otherwise it holds one
/// setting per profile position in interleaved frame order.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioSnapshot {
    pub selection: Option<AudioSelection>,
    pub global_volume: Volume,
    pub channels: Vec<ChannelControl>,
}

/// A typed control command, with volume validated before construction. Select keeps global
/// volume; channel commands change volume or mute without touching the other setting.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AudioCommand {
    Select(AudioSelection),
    SetGlobalVolume(Volume),
    SetChannelVolume {
        channel: ChannelPosition,
        volume: Volume,
    },
    SetChannelMuted {
        channel: ChannelPosition,
        muted: bool,
    },
}

/// Nonblocking control contract returning owned capabilities/state; apply validates before
/// mutation and errors preserve state. Getters read local state, never block on hardware.
pub trait AudioBackend {
    fn cards(&self) -> Vec<AudioCard>;

    fn snapshot(&self) -> AudioSnapshot;

    fn apply(&mut self, command: AudioCommand) -> Result<AudioSnapshot, AudioError>;
}

/// Rust-owned virtual catalog and per-channel PCM gain/mute processor; no hardware I/O.
/// Card/mode change resets channel controls; input is finite interleaved f32 in SoundMode order.
pub struct VirtualMixer {
    cards: Vec<AudioCard>,
    snapshot: AudioSnapshot,
}

impl VirtualMixer {
    /// Own a validated catalog; an empty catalog is valid but cannot select cards.
    pub fn new(cards: Vec<AudioCard>) -> Result<Self, AudioError> {
        let identities: BTreeSet<_> = cards.iter().map(AudioCard::id).collect();
        if identities.len() != cards.len() {
            return Err(AudioError::DuplicateCard);
        }
        let snapshot = AudioSnapshot {
            selection: None,
            global_volume: Volume::FULL,
            channels: Vec::new(),
        };
        Ok(Self { cards, snapshot })
    }

    /// Return a new processed PCM buffer, validating all samples first.
    /// Empty input is valid after selection. Errors leave all input/state unchanged.
    pub fn render_interleaved(&self, samples: &[f32]) -> Result<Vec<f32>, AudioError> {
        let selection = self.snapshot.selection.ok_or(AudioError::NoSelection)?;
        let count = selection.mode.channels().len();
        if samples.len() % count != 0 {
            return Err(AudioError::InvalidPcmShape);
        }
        if samples.len() / count > MAX_PCM_FRAMES {
            return Err(AudioError::BufferTooLarge);
        }
        if samples.iter().any(|sample| !(-1.0..=1.0).contains(sample)) {
            return Err(AudioError::InvalidSample);
        }
        let global = f64::from(self.snapshot.global_volume.value());
        let rendered = samples.chunks_exact(count).flat_map(|frame| {
            frame
                .iter()
                .zip(&self.snapshot.channels)
                .map(move |(sample, control)| {
                    if control.muted {
                        0.0
                    } else {
                        (f64::from(*sample) * f64::from(control.volume.value()) * global) as f32
                    }
                })
        });
        Ok(rendered.collect())
    }

    fn channel_mut(&mut self, channel: ChannelPosition) -> Result<&mut ChannelControl, AudioError> {
        if self.snapshot.selection.is_none() {
            return Err(AudioError::NoSelection);
        }
        let channels = &mut self.snapshot.channels;
        channels
            .iter_mut()
            .find(|control| control.position == channel)
            .ok_or(AudioError::UnsupportedChannel)
    }
}

impl AudioBackend for VirtualMixer {
    fn cards(&self) -> Vec<AudioCard> {
        self.cards.clone()
    }

    fn snapshot(&self) -> AudioSnapshot {
        self.snapshot.clone()
    }

    fn apply(&mut self, command: AudioCommand) -> Result<AudioSnapshot, AudioError> {
        match command {
            AudioCommand::Select(selection) => {
                let card = self.cards.iter().find(|card| card.id == selection.card);
                let card = card.ok_or(AudioError::UnknownCard)?;
                if !card.modes.contains(&selection.mode) {
                    return Err(AudioError::UnsupportedMode);
                }
                if self.snapshot.selection != Some(selection) {
                    self.snapshot.selection = Some(selection);
                    self.snapshot.channels = selection
                        .mode
                        .channels()
                        .iter()
                        .map(|&position| ChannelControl {
                            position,
                            volume: Volume::FULL,
                            muted: false,
                        })
                        .collect();
                }
            }
            AudioCommand::SetGlobalVolume(volume) => self.snapshot.global_volume = volume,
            AudioCommand::SetChannelVolume { channel, volume } => {
                self.channel_mut(channel)?.volume = volume;
            }
            AudioCommand::SetChannelMuted { channel, muted } => {
                self.channel_mut(channel)?.muted = muted;
            }
        }
        Ok(self.snapshot())
    }
}

/// One terminal deferred control result, retained across repeated future polls.
#[derive(Clone, Debug, PartialEq)]
pub enum AudioOutcome {
    /// The command succeeded and returned the backend's committed snapshot.
    Applied(AudioSnapshot),
    /// The command failed without changing backend state.
    Failed(AudioError),
    /// The queued request was cancelled before execution.
    Cancelled,
    /// The controller's last owner disappeared before execution.
    ControllerDropped,
}

/// An owned committed control transition, emitted only when snapshots differ.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioChange {
    pub previous: AudioSnapshot,
    pub current: AudioSnapshot,
}

#[derive(Default)]
struct Completion {
    outcome: Option<AudioOutcome>,
    waker: Option<Waker>,
}

type SharedCompletion = Rc<RefCell<Completion>>;

/// Record the first terminal outcome and return the waker to wake after borrows end.
fn commit(completion: &SharedCompletion, outcome: AudioOutcome) -> Option<Waker> {
    let mut completion = completion.borrow_mut();
    if completion.outcome.is_some() {
        return None;
    }
    completion.outcome = Some(outcome);
    completion.waker.take()
}

fn finish(completion: &SharedCompletion, outcome: AudioOutcome) {
    if let Some(waker) = commit(completion, outcome) {
        waker.wake();
    }
}

/// Completes the request as Cancelled when its queued task is dropped without running.
struct CompletionGuard(SharedCompletion);

impl Drop for CompletionGuard {
    fn drop(&mut self) {
        finish(&self.0, AudioOutcome::Cancelled);
    }
}

struct ControllerInner<B> {
    context: MainContext,
    backend: RefCell<B>,
    pending: RefCell<Vec<Weak<RefCell<Completion>>>>,
    changed: Signal<AudioChange>,
}

impl<B> Drop for ControllerInner<B> {
    fn drop(&mut self) {
        for completion in self
            .pending
            .get_mut()
            .drain(..)
            .filter_map(|weak| weak.upgrade())
        {
            finish(&completion, AudioOutcome::ControllerDropped);
        }
    }
}

/// Local async orchestration for AudioBackend controls on a later MainContext turn.
/// Closures hold the controller weakly; each command completes once, cancel cannot undo a run.
pub struct AudioController<B: AudioBackend + 'static> {
    inner: Rc<ControllerInner<B>>,
}

/// A controller reference that can be captured by callbacks without an ownership cycle.
pub struct WeakAudioController<B: AudioBackend + 'static> {
    inner: Weak<ControllerInner<B>>,
}

impl<B: AudioBackend + 'static> Clone for WeakAudioController<B> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<B: AudioBackend + 'static> WeakAudioController<B> {
    pub fn upgrade(&self) -> Option<AudioController<B>> {
        self.inner.upgrade().map(|inner| AudioController { inner })
    }
}

impl<B: AudioBackend + 'static> Clone for AudioController<B> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<B: AudioBackend + 'static> AudioController<B> {
    pub fn new(backend: B, context: &MainContext) -> Self {
        let inner = ControllerInner {
            context: context.clone(),
            backend: RefCell::new(backend),
            pending: RefCell::new(Vec::new()),
            changed: Signal::new(),
        };
        Self {
            inner: Rc::new(inner),
        }
    }

    pub fn cards(&self) -> Vec<AudioCard> {
        self.inner.backend.borrow().cards()
    }

    pub fn snapshot(&self) -> AudioSnapshot {
        self.inner.backend.borrow().snapshot()
    }

    pub fn downgrade(&self) -> WeakAudioController<B> {
        WeakAudioController {
            inner: Rc::downgrade(&self.inner),
        }
    }

    /// Observe committed changes after the backend borrow is released and the request's
    /// outcome is recorded. Callbacks may read snapshots and schedule new requests.
    pub fn connect_changed(&self, callback: impl Fn(&AudioChange) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.inner.changed.disconnect(handler)
    }

    /// Schedule a command for a later context turn without applying it inline.
    pub fn request(&self, command: AudioCommand) -> AudioFuture {
        let completion = SharedCompletion::default();
        let guard = CompletionGuard(completion.clone());
        let controller = Rc::downgrade(&self.inner);
        let task = self.inner.context.post(move || {
            let Some(controller) = controller.upgrade() else {
                finish(&guard.0, AudioOutcome::ControllerDropped);
                return;
            };
            let result = {
                let mut backend = controller.backend.borrow_mut();
                let previous = backend.snapshot();
                backend.apply(command).map(|current| (previous, current))
            };
            let (outcome, change) = match result {
                Ok((previous, current)) => {
                    let change = (previous != current).then(|| AudioChange {
                        previous,
                        current: current.clone(),
                    });
                    (AudioOutcome::Applied(current), change)
                }
                Err(error) => (AudioOutcome::Failed(error), None),
            };
            let waker = commit(&guard.0, outcome);
            if let Some(change) = change {
                controller.changed.emit(&change);
            }
            if let Some(waker) = waker {
                waker.wake();
            }
        });
        let mut pending = self.inner.pending.borrow_mut();
        pending.retain(|weak| weak.upgrade().is_some_and(|c| c.borrow().outcome.is_none()));
        pending.push(Rc::downgrade(&completion));
        AudioFuture {
            context: self.inner.context.clone(),
            task,
            completion,
        }
    }
}

impl AudioController<VirtualMixer> {
    /// Process virtual PCM against current committed settings, without hardware I/O.
    pub fn render_interleaved(&self, samples: &[f32]) -> Result<Vec<f32>, AudioError> {
        self.inner.backend.borrow().render_interleaved(samples)
    }
}

/// Owned local request future with latest-waker registration and queued cancellation.
/// It retains completion/context, but never retains its controller/backend.
pub struct AudioFuture {
    context: MainContext,
    task: TaskId,
    completion: SharedCompletion,
}

impl AudioFuture {
    /// Cancel only a queued request; completed or currently running requests return false.
    pub fn cancel(&self) -> bool {
        self.completion.borrow().outcome.is_none() && self.context.cancel(self.task)
    }
}

impl Future for AudioFuture {
    type Output = AudioOutcome;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let mut completion = self.completion.borrow_mut();
        if let Some(outcome) = &completion.outcome {
            return Poll::Ready(outcome.clone());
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

impl Drop for AudioFuture {
    fn drop(&mut self) {
        self.cancel();
    }
}
