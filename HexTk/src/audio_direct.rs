//! Module: hex_toolkit::audio_direct
//! Purpose: Bind explicit native device selection, channel routing and owned streams.
//! Created: 2026-10-24
//! Architecture: Inventory evidence qualifies paired control/PCM factories on the
//! existing native worker. One local operation runs at a time per session; native
//! operations remain explicit. Identity checks cannot reserve hardware across hotplug.

use crate::audio::{ChannelControl, ChannelPosition, SoundMode, Volume};
use crate::audio_channel_map::{AudioChannelMapPosition, AudioChannelMapStandardPosition};
use crate::audio_device::{
    AUDIO_CONTROL_CARD_ID_BYTES, AUDIO_CONTROL_ID_NAME_BYTES, AudioControlDevice,
    AudioControlEventRead, AudioControlEventSource, AudioControlId, AudioControlInfo,
    AudioControlInterface, AudioControlOpenMode, AudioControlValues, AudioDeviceCard,
    AudioDeviceError,
};
use crate::audio_inventory::{
    AudioActivityConflict, AudioActivityPolicy, AudioActivityScope, AudioCardActivity,
    AudioCardActivityProbe, AudioInventory, AudioInventoryCard, AudioInventoryEndpointToken,
    AudioInventoryError, AudioInventoryKernelEvent, AudioInventoryMonitor, AudioOwnedSubstream,
};
use crate::audio_pcm::{
    AUDIO_PCM_PACKED24_SAMPLE_BYTES, AudioPcmAcceptedConfig, AudioPcmAccess, AudioPcmDelayOutcome,
    AudioPcmDelayUnavailable, AudioPcmDevice, AudioPcmDirection, AudioPcmDrainOutcome,
    AudioPcmEndpoint, AudioPcmError, AudioPcmFormat, AudioPcmPauseOutcome, AudioPcmRequest,
    AudioPcmResumeOutcome, AudioPcmState, AudioPcmStatus, AudioPcmTimestampClock,
    AudioPcmTimestampOutcome, AudioPcmTimestampUnavailable, AudioPcmTransfer,
};
use crate::audio_pcm_worker::{
    AudioPcmWorker, AudioPcmWorkerCompletionError, AudioPcmWorkerCompletionFuture,
    AudioPcmWorkerDeviceFactoryError, AudioPcmWorkerDevices, AudioPcmWorkerError,
    AudioPcmWorkerReply, AudioPcmWorkerRequest, AudioPcmWorkerState,
};
use crate::audio_policy::{AudioPolicyIdentityConsent, AudioPolicyRecord};
use crate::audio_process::{
    PcmIntegerEncoder, PcmMixInput, PcmMixOutputPolicy, PcmMixSourcePlan, PcmMixer, PcmMixingPlan,
    PcmProcessingPlan, PcmRampProcessor, PcmRampSnapshot, PcmRampTransactionError,
    PcmRoutingMatrix,
};
use crate::audio_session::{
    AudioSession, AudioSessionError, AudioSessionPcmFailure, AudioSessionProposal,
    AudioSessionRecoveryOutcome, AudioSessionRecoveryPolicy,
};
use crate::native_mixer::{NativeMixerBinding, NativeMixerUpdate};
use crate::pulse_audio as pulse;
use std::error::Error;
use std::fmt;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};

const PLAYBACK_MAP_NAME: &[u8] = b"Playback Channel Map";
const CAPTURE_MAP_NAME: &[u8] = b"Capture Channel Map";
const RECEIVER_ELD_CONTROL_NAME: &[u8] = b"ELD";
const REGISTRY_INVENTORY_EVENTS: usize = 256;
pub const DEFAULT_DIRECT_AUDIO_ACTIVITY_MAX_AGE: std::time::Duration =
    std::time::Duration::from_secs(1);
const AUDIO_DRIVER_ID_BYTES: usize = 16;
#[cfg(target_os = "linux")]
const ERRNO_BAD_DESCRIPTOR: i32 = 9;
#[cfg(target_os = "linux")]
const ERRNO_NO_DEVICE: i32 = 19;
#[cfg(target_os = "linux")]
const ERRNO_NO_ADDRESS: i32 = 6;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DirectAudioMapPolicy {
    RequireNativeReadback,
    /// Prepare the owned PCM before initial map readback without starting playback/capture or
    /// writing map controls. Processed writes never reprepare implicitly.
    PrepareNativeReadback,
    ConfigureNativeMap,
    CallerDeclared,
}

/// Opt-in integer conversion: software controls first, then quantize f32 to the reported
/// significant bits. Nearest rounding, ties away from zero; no dither or clipping.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DirectAudioSamplePolicy {
    NativeFloat,
    IntegerNearest,
}

impl DirectAudioSamplePolicy {
    fn encoder(
        self,
        format: AudioPcmFormat,
        significant_bits: u32,
    ) -> Result<Option<PcmIntegerEncoder>, DirectAudioError> {
        match self {
            Self::NativeFloat if format == AudioPcmFormat::FloatLe => Ok(None),
            Self::IntegerNearest => PcmIntegerEncoder::new(format, significant_bits)
                .map(Some)
                .ok_or(DirectAudioError::WrongFormat),
            _ => Err(DirectAudioError::WrongFormat),
        }
    }
}

/// Descriptor-owned PCM substream access and explicit shared-control permissions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DirectAudioOwnership {
    pub endpoint: AudioPcmEndpoint,
    pub subdevice: u32,
    pub hardware_controls_writable: bool,
}

/// Shape and joint hardware support are checked separately from speaker evidence.
/// CallerDeclared is an explicit caller assertion, never negotiated route proof.
#[derive(Clone, Debug)]
pub struct DirectAudioOpenRequest {
    pub selection: AudioInventoryEndpointToken,
    pub mode: SoundMode,
    pub pcm: AudioPcmRequest,
    pub access: AudioPcmAccess,
    pub map_policy: DirectAudioMapPolicy,
    pub control_access: AudioControlOpenMode,
    pub timestamps: Option<AudioPcmTimestampClock>,
}

impl DirectAudioOpenRequest {
    pub fn from_policy(
        inventory: &AudioInventory,
        record: &AudioPolicyRecord,
        consent: AudioPolicyIdentityConsent,
        map_policy: DirectAudioMapPolicy,
    ) -> Result<Self, DirectAudioError> {
        let control_access = if map_policy == DirectAudioMapPolicy::ConfigureNativeMap {
            AudioControlOpenMode::ReadWrite
        } else {
            AudioControlOpenMode::ReadOnly
        };
        Ok(Self {
            selection: record
                .resolve(inventory, consent)
                .map_err(DirectAudioError::Policy)?,
            mode: record.mode,
            pcm: record.pcm_request().map_err(DirectAudioError::Policy)?,
            access: record.access,
            map_policy,
            control_access,
            timestamps: Some(AudioPcmTimestampClock::Monotonic),
        })
    }
}

/// Opening route evidence. Processed writes read native maps again before admission;
/// external writers can still change hardware after that observation.
#[derive(Clone, Debug)]
pub enum DirectAudioRouteEvidence {
    NativeMap {
        control: AudioControlId,
        positions: Vec<AudioChannelMapPosition>,
        receiver: Option<crate::audio_receiver::AudioReceiverObservation>,
        /// The session's route binding predicates held before and after the map readback.
        bound_route: bool,
    },
    CallerDeclared,
}

/// A recipe supplies the PCM-to-jack association; native reads establish only its declared
/// predicates. Jack presence may be phantom and never proves receiver capability or a lease.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirectAudioRouteBinding {
    endpoint: AudioPcmEndpoint,
    subdevice: u32,
    driver: String,
    card_id: String,
    jack: Option<DirectAudioControlSelector>,
    configuration: Option<DirectAudioRouteConfiguration>,
    controls: Vec<DirectAudioRouteRequirement>,
}

/// Exact recipe scope from a validated request; format, rate, slot order, access and buffer
/// geometry must match again after negotiation. No jack is fabricated.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirectAudioRouteConfiguration {
    mode: SoundMode,
    positions: Vec<ChannelPosition>,
    format: AudioPcmFormat,
    rate: u32,
    access: AudioPcmAccess,
    period_frames: usize,
    buffer_frames: usize,
}

impl DirectAudioRouteConfiguration {
    pub fn from_request(request: &DirectAudioOpenRequest) -> Result<Self, DirectAudioError> {
        request
            .pcm
            .validate()
            .map_err(|source| DirectAudioError::Session(AudioSessionError::Pcm(source)))?;
        if !request.mode.accepts_positions(&request.pcm.positions) {
            return Err(DirectAudioError::InvalidMode);
        }
        Ok(Self {
            mode: request.mode,
            positions: request.pcm.positions.clone(),
            format: request.pcm.format,
            rate: request.pcm.rate,
            access: request.access,
            period_frames: request.pcm.period_frames,
            buffer_frames: request.pcm.buffer_frames,
        })
    }

    pub fn mode(&self) -> SoundMode {
        self.mode
    }

    pub fn positions(&self) -> &[ChannelPosition] {
        &self.positions
    }

    pub fn format(&self) -> AudioPcmFormat {
        self.format
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    pub fn access(&self) -> AudioPcmAccess {
        self.access
    }

    fn matches_request(&self, request: &DirectAudioOpenRequest) -> bool {
        self.mode == request.mode
            && self.positions == request.pcm.positions
            && self.format == request.pcm.format
            && self.rate == request.pcm.rate
            && self.access == request.access
            && self.period_frames == request.pcm.period_frames
            && self.buffer_frames == request.pcm.buffer_frames
    }

    fn matches_accepted(&self, config: &AudioPcmAcceptedConfig) -> bool {
        self.mode.accepts_positions(&config.positions)
            && self.positions == config.positions
            && self.format == config.format
            && self.rate == config.rate
            && self.access == config.access
            && self.period_frames == config.period_frames
            && self.buffer_frames == config.buffer_frames
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirectAudioControlSelector {
    pub interface: AudioControlInterface,
    pub device: u32,
    pub subdevice: u32,
    pub index: u32,
    pub name: Vec<u8>,
}

impl DirectAudioControlSelector {
    pub fn from_control(id: &AudioControlId) -> Self {
        Self {
            interface: id.interface(),
            device: id.device(),
            subdevice: id.subdevice(),
            index: id.index(),
            name: id.name_bytes().to_vec(),
        }
    }

    fn valid(&self) -> bool {
        !self.name.is_empty()
            && self.name.len() < AUDIO_CONTROL_ID_NAME_BYTES
            && !self.name.contains(&0)
    }

    fn matches(&self, id: &AudioControlId) -> bool {
        id.interface() == self.interface
            && id.device() == self.device
            && id.subdevice() == self.subdevice
            && id.index() == self.index
            && id.name_bytes() == self.name
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirectAudioRouteRequirement {
    pub control: DirectAudioControlSelector,
    pub expected: AudioControlValues,
}

impl DirectAudioRouteBinding {
    pub fn new(
        endpoint: AudioPcmEndpoint,
        subdevice: u32,
        driver: String,
        card_id: String,
        jack: DirectAudioControlSelector,
        controls: Vec<DirectAudioRouteRequirement>,
    ) -> Result<Self, DirectAudioError> {
        let jack = Some(jack);
        let result = Self {
            endpoint,
            subdevice,
            driver,
            card_id,
            jack,
            configuration: None,
            controls,
        };
        result.validate()?;
        Ok(result)
    }

    pub fn fixed(
        endpoint: AudioPcmEndpoint,
        subdevice: u32,
        driver: String,
        card_id: String,
        configuration: DirectAudioRouteConfiguration,
        controls: Vec<DirectAudioRouteRequirement>,
    ) -> Result<Self, DirectAudioError> {
        let configuration = Some(configuration);
        let result = Self {
            endpoint,
            subdevice,
            driver,
            card_id,
            jack: None,
            configuration,
            controls,
        };
        result.validate()?;
        Ok(result)
    }

    pub fn with_configuration(mut self, configuration: DirectAudioRouteConfiguration) -> Self {
        self.configuration = Some(configuration);
        self
    }

    pub fn endpoint(&self) -> AudioPcmEndpoint {
        self.endpoint
    }

    pub fn subdevice(&self) -> u32 {
        self.subdevice
    }

    pub fn driver(&self) -> &str {
        &self.driver
    }

    pub fn card_id(&self) -> &str {
        &self.card_id
    }

    pub fn jack(&self) -> Option<&DirectAudioControlSelector> {
        self.jack.as_ref()
    }

    pub fn configuration(&self) -> Option<&DirectAudioRouteConfiguration> {
        self.configuration.as_ref()
    }

    pub fn controls(&self) -> &[DirectAudioRouteRequirement] {
        &self.controls
    }

    fn validate(&self) -> Result<(), DirectAudioError> {
        let bad_text =
            |text: &str, limit| text.is_empty() || text.len() >= limit || text.contains('\0');
        let bad_jack = self.jack.as_ref().is_some_and(|jack| {
            !jack.valid()
                || jack.interface != AudioControlInterface::Card
                || !jack.name.ends_with(b" Jack")
        });
        if self.endpoint.direction != AudioPcmDirection::Playback
            || bad_text(&self.driver, AUDIO_DRIVER_ID_BYTES)
            || bad_text(&self.card_id, AUDIO_CONTROL_CARD_ID_BYTES)
            || bad_jack
            || (self.jack.is_none() && (self.configuration.is_none() || self.controls.is_empty()))
        {
            return Err(DirectAudioError::InvalidRouteBinding);
        }
        for (index, requirement) in self.controls.iter().enumerate() {
            let length = match &requirement.expected {
                AudioControlValues::Boolean(values) => values.len(),
                AudioControlValues::Integer(values) => values.len(),
                AudioControlValues::Enumerated(values) => values.len(),
            };
            if !requirement.control.valid()
                || requirement.control.interface != AudioControlInterface::Mixer
                || length == 0
                || length > crate::audio_device::MAX_AUDIO_CONTROL_VALUES
                || self.controls[..index]
                    .iter()
                    .any(|prior| prior.control == requirement.control)
            {
                return Err(DirectAudioError::InvalidRouteBinding);
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct DirectAudioControls {
    pub master_volume: Volume,
    pub master_muted: bool,
    pub channels: Vec<ChannelControl>,
}

impl DirectAudioControls {
    pub fn unity(positions: &[ChannelPosition]) -> Self {
        let channels = positions
            .iter()
            .map(|position| ChannelControl {
                position: *position,
                volume: Volume::FULL,
                muted: false,
            })
            .collect();
        Self {
            master_volume: Volume::FULL,
            master_muted: false,
            channels,
        }
    }

    pub fn from_policy(record: &AudioPolicyRecord) -> Self {
        let channels = record
            .channels
            .iter()
            .map(|channel| ChannelControl {
                position: channel.position,
                volume: channel.volume,
                muted: channel.muted,
            })
            .collect();
        Self {
            master_volume: record.master_volume,
            master_muted: record.master_muted,
            channels,
        }
    }

    /// Orders one control per declared slot; every position needs exactly one control.
    fn plan(&self, positions: &[ChannelPosition]) -> Result<PcmProcessingPlan, DirectAudioError> {
        if self.channels.len() != positions.len() || positions.is_empty() {
            return Err(DirectAudioError::InvalidControls);
        }
        let mut ordered = Vec::with_capacity(positions.len());
        for position in positions {
            let mut matches = self
                .channels
                .iter()
                .filter(|channel| channel.position == *position);
            ordered.push(*matches.next().ok_or(DirectAudioError::InvalidControls)?);
            if matches.next().is_some() {
                return Err(DirectAudioError::InvalidControls);
            }
        }
        let master = if self.master_muted {
            Volume::SILENT
        } else {
            self.master_volume
        };
        PcmProcessingPlan::new(master, &ordered).map_err(|_| DirectAudioError::InvalidControls)
    }
}

#[derive(Debug)]
pub enum DirectAudioError {
    Inventory(AudioInventoryError),
    Policy(crate::audio_policy::AudioPolicyError),
    Service(crate::audio_service::AudioServiceError),
    Pulse(pulse::PulseError),
    Device(AudioDeviceError),
    Session(AudioSessionError),
    Operation(Box<AudioSessionPcmFailure>),
    UnexpectedReply(Box<AudioPcmWorkerReply>),
    InvalidMode,
    InvalidControls,
    Mixing(crate::audio_process::PcmMixingError),
    InvalidMixOutputPolicy,
    InvalidAccess,
    MissingChannelMap,
    AmbiguousChannelMap,
    ChannelMapMismatch,
    MapWriteRefused,
    Busy,
    StaleSnapshot,
    WrongDirection,
    WrongFormat,
    LostTransferOutcome,
    Ramp(PcmRampTransactionError),
    AlreadyTaken,
    DeviceRetired,
    SourceNotRetired,
    SameBackend,
    BackendClosed,
    NotDirectBackend,
    InvalidModeProbe,
    ProbeNotAttempted,
    Teardown(AudioPcmWorkerCompletionError),
    ReceiverFormat {
        observation: Box<crate::audio_receiver::AudioReceiverObservation>,
        configuration: Box<AudioPcmAcceptedConfig>,
        source: crate::audio_receiver::AudioReceiverError,
    },
    ReceiverQualification {
        observation: Box<crate::audio_receiver::AudioReceiverObservation>,
        source: crate::audio_receiver::AudioReceiverError,
    },
    AmbiguousReceiver,
    MissingReceiver,
    InvalidRouteBinding,
    BoundControlMissing(DirectAudioControlSelector),
    BoundControlAmbiguous(DirectAudioControlSelector),
    RoutePredicateMismatch,
    SharedHardwareAccessRefused,
    Activity(AudioActivityConflict),
    ActivityMonitoringUnavailable,
    ActivityObservationRequired,
    InvalidModeSelection,
    ModeNotSelectable(DirectAudioModeAvailability),
    UnsupportedRequest(Box<AudioPcmWorkerRequest>),
    /// Local admission refused the request, which is returned unexecuted.
    Admission {
        request: Box<AudioPcmWorkerRequest>,
        source: Box<DirectAudioError>,
    },
}

impl fmt::Display for DirectAudioError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "direct audio: {self:?}")
    }
}

impl Error for DirectAudioError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Inventory(source) => Some(source),
            Self::Mixing(source) => Some(source),
            Self::Activity(source) => Some(source),
            Self::Policy(source) => Some(source),
            Self::Service(source) => Some(source),
            Self::Pulse(source) => Some(source),
            Self::Device(source) => Some(source),
            Self::Session(source) => Some(source),
            Self::Operation(source) => Some(source.as_ref()),
            Self::Ramp(source) => Some(source),
            Self::Teardown(source) => Some(source),
            Self::ReceiverFormat { source, .. } | Self::ReceiverQualification { source, .. } => {
                Some(source)
            }
            Self::Admission { source, .. } => Some(source.as_ref()),
            _ => None,
        }
    }
}

pub struct DirectAudioModeObservation {
    pub request: DirectAudioOpenRequest,
    pub result: Result<DirectAudioRouteEvidence, DirectAudioError>,
    binding: Option<DirectAudioRouteBinding>,
}

#[derive(Clone, Debug)]
pub struct DirectAudioModeCandidate {
    pub request: DirectAudioOpenRequest,
    pub binding: Option<DirectAudioRouteBinding>,
}

/// A catalog selection keeps its exact request/recipe; opening repeats native qualification under
/// the original inventory token. Selecting writes no route.
#[derive(Clone, Debug)]
pub struct DirectAudioModeSelection {
    request: DirectAudioOpenRequest,
    binding: Option<DirectAudioRouteBinding>,
}

impl DirectAudioModeSelection {
    pub fn request(&self) -> &DirectAudioOpenRequest {
        &self.request
    }

    pub fn route_binding(&self) -> Option<&DirectAudioRouteBinding> {
        self.binding.as_ref()
    }

    pub fn open(
        self,
        inventory: &AudioInventory,
    ) -> Result<DirectAudioFuture<DirectAudioSession>, DirectAudioError> {
        DirectAudioSession::open_non_disruptive(inventory, self.request, self.binding)
    }
}

/// A native configuration without supported receiver evidence is not offered as
/// receiver-qualified playback. Caller-declared routes remain explicit assertions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DirectAudioModeAvailability {
    Supported,
    ReceiverUnknown,
    BoundRouteObserved,
    CallerDeclared,
    Unavailable,
    NotProbed,
}

impl DirectAudioModeObservation {
    pub fn route_binding(&self) -> Option<&DirectAudioRouteBinding> {
        self.binding.as_ref()
    }

    pub fn is_selectable(&self) -> bool {
        matches!(
            self.availability(),
            DirectAudioModeAvailability::Supported
                | DirectAudioModeAvailability::BoundRouteObserved
        )
    }

    pub fn availability(&self) -> DirectAudioModeAvailability {
        use DirectAudioRouteEvidence::{CallerDeclared, NativeMap};
        match &self.result {
            Err(DirectAudioError::ProbeNotAttempted) => DirectAudioModeAvailability::NotProbed,
            Err(_) => DirectAudioModeAvailability::Unavailable,
            Ok(CallerDeclared) => DirectAudioModeAvailability::CallerDeclared,
            Ok(NativeMap {
                receiver: None,
                bound_route: true,
                ..
            }) => DirectAudioModeAvailability::BoundRouteObserved,
            Ok(NativeMap { receiver: None, .. })
                if self.request.selection.endpoint().direction == AudioPcmDirection::Playback =>
            {
                DirectAudioModeAvailability::ReceiverUnknown
            }
            Ok(NativeMap { .. }) => DirectAudioModeAvailability::Supported,
        }
    }
}

/// Temporary negotiated sessions qualify candidates without playback or control writes.
/// Availability is transient. A failed native open halts later attempts; the rest are unprobed.
pub struct DirectAudioModeCatalog {
    selection: AudioInventoryEndpointToken,
    entries: Vec<DirectAudioModeObservation>,
}

impl DirectAudioModeCatalog {
    pub fn entries(&self) -> &[DirectAudioModeObservation] {
        &self.entries
    }

    pub fn route_binding(&self) -> Option<&DirectAudioRouteBinding> {
        let binding = self.entries.first()?.binding.as_ref()?;
        self.entries
            .iter()
            .all(|entry| entry.binding.as_ref() == Some(binding))
            .then_some(binding)
    }

    pub fn supported_modes(&self) -> impl Iterator<Item = &DirectAudioModeObservation> {
        self.entries
            .iter()
            .filter(|entry| entry.availability() == DirectAudioModeAvailability::Supported)
    }

    /// Includes fixed/jack-bound native routes; their mixer/map readbacks remain
    /// distinct from receiver-qualified ELD evidence and physical speaker tests.
    pub fn selectable_modes(&self) -> impl Iterator<Item = &DirectAudioModeObservation> {
        self.entries.iter().filter(|entry| entry.is_selectable())
    }

    pub fn select(
        &self,
        inventory: &AudioInventory,
        index: usize,
    ) -> Result<DirectAudioModeSelection, DirectAudioError> {
        inventory
            .resolve_endpoint(&self.selection)
            .map_err(DirectAudioError::Inventory)?;
        let entry = self
            .entries
            .get(index)
            .ok_or(DirectAudioError::InvalidModeSelection)?;
        if !entry.is_selectable() {
            return Err(DirectAudioError::ModeNotSelectable(entry.availability()));
        }
        Ok(DirectAudioModeSelection {
            request: entry.request.clone(),
            binding: entry.binding.clone(),
        })
    }

    pub fn is_current(&self, inventory: &AudioInventory) -> bool {
        inventory.resolve_endpoint(&self.selection).is_ok()
    }
}

/// Poll and deliver on the supplied UI context after the native future commits. Cancellation
/// drops the observer, never native work.
pub fn dispatch_audio_on_context<T: 'static, F, C>(
    context: &crate::context::MainContext,
    future: F,
    callback: C,
) -> crate::context::TaskId
where
    F: Future<Output = Result<T, DirectAudioError>> + 'static,
    C: FnOnce(Result<T, DirectAudioError>) + 'static,
{
    context.spawn_local(async move { callback(future.await) })
}

type DirectOperation<T> = dyn Future<Output = Result<T, DirectAudioError>> + Send + 'static;

pub struct DirectAudioFuture<T> {
    operation: Option<Pin<Box<DirectOperation<T>>>>,
}

impl<T> DirectAudioFuture<T> {
    fn new(operation: impl Future<Output = Result<T, DirectAudioError>> + Send + 'static) -> Self {
        Self {
            operation: Some(Box::pin(operation)),
        }
    }
}

impl<T> Future for DirectAudioFuture<T> {
    type Output = Result<T, DirectAudioError>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let Some(operation) = this.operation.as_mut() else {
            return Poll::Ready(Err(DirectAudioError::AlreadyTaken));
        };
        let result = operation.as_mut().poll(context);
        if result.is_ready() {
            this.operation = None;
        }
        result
    }
}

#[derive(Clone, Debug)]
pub struct DirectAudioSnapshot {
    pub in_flight: bool,
    pub lost_transfer_outcome: bool,
    pub device_retired: bool,
    pub controls: DirectAudioControls,
    pub ramp: PcmRampSnapshot,
    pub route: DirectAudioRouteEvidence,
}

#[derive(Clone)]
struct DirectActivityMonitor {
    probe: AudioCardActivityProbe,
    policy: AudioActivityPolicy,
}

struct DirectState {
    in_flight: bool,
    lost_transfer_outcome: bool,
    device_retired: bool,
    activity_observation: Option<Arc<AudioCardActivity>>,
    controls: DirectAudioControls,
    ramp: PcmRampProcessor,
}

struct DirectInner {
    state: Mutex<DirectState>,
    session: AudioSession,
    card: AudioDeviceCard,
    selection: AudioInventoryCard,
    route: DirectAudioRouteEvidence,
    control_access: AudioControlOpenMode,
    route_binding: Option<DirectAudioRouteBinding>,
    activity: Option<DirectActivityMonitor>,
}

/// Exclusive local admission for one operation; dropping it unfinished releases admission,
/// aborts a pending ramp preview and records the lost transfer outcome.
struct DirectGuard {
    inner: Arc<DirectInner>,
    finished: bool,
    preview: bool,
    retire_if_abandoned: bool,
}

impl DirectGuard {
    fn acquire(inner: Arc<DirectInner>) -> Result<Self, DirectAudioError> {
        {
            let mut state = lock(&inner.state);
            if state.device_retired {
                return Err(DirectAudioError::DeviceRetired);
            }
            if state.in_flight {
                return Err(DirectAudioError::Busy);
            }
            state.in_flight = true;
        }
        Ok(Self {
            inner,
            finished: false,
            preview: false,
            retire_if_abandoned: false,
        })
    }

    fn finish(mut self) -> DirectAudioSnapshot {
        lock(&self.inner.state).in_flight = false;
        self.finished = true;
        snapshot(&self.inner)
    }
}

impl Drop for DirectGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        {
            let mut state = lock(&self.inner.state);
            if self.preview {
                let _ = state.ramp.abort_preview();
                state.lost_transfer_outcome = true;
            }
            state.in_flight = false;
        }
        if self.retire_if_abandoned {
            retire_direct_inner(&self.inner);
        }
    }
}

/// Native devices open only when the future is polled; commands run on the paired worker (not
/// realtime). Running sessions own their descriptors; track them in DirectAudioRegistry.
#[derive(Clone)]
pub struct DirectAudioSession {
    inner: Arc<DirectInner>,
}

impl DirectAudioSession {
    /// Require read-only shared controls and fresh card activity checks around PCM negotiation
    /// (default age one second). Cannot exclude intervening opens; no server is stopped.
    pub fn open_non_disruptive(
        inventory: &AudioInventory,
        request: DirectAudioOpenRequest,
        binding: Option<DirectAudioRouteBinding>,
    ) -> Result<DirectAudioFuture<Self>, DirectAudioError> {
        let policy = AudioActivityPolicy {
            scope: AudioActivityScope::VisibleCardPcm,
            maximum_age: DEFAULT_DIRECT_AUDIO_ACTIVITY_MAX_AGE,
        };
        Self::open_activity_checked(inventory, request, policy, binding)
    }

    /// Observe the policy scope before negotiation and again while the descriptor is owned, on
    /// metadata threads. A failed post-open check retires the session without rollback.
    pub fn open_activity_checked(
        inventory: &AudioInventory,
        request: DirectAudioOpenRequest,
        policy: AudioActivityPolicy,
        binding: Option<DirectAudioRouteBinding>,
    ) -> Result<DirectAudioFuture<Self>, DirectAudioError> {
        if request.control_access != AudioControlOpenMode::ReadOnly
            || request.map_policy == DirectAudioMapPolicy::ConfigureNativeMap
        {
            return Err(DirectAudioError::SharedHardwareAccessRefused);
        }
        policy
            .validate_for_endpoint(request.selection.endpoint())
            .map_err(DirectAudioError::Activity)?;
        let probe = inventory
            .card_activity_probe(&request.selection.card())
            .map_err(DirectAudioError::Inventory)?;
        let monitor = DirectActivityMonitor {
            probe: probe.clone(),
            policy: policy.clone(),
        };
        let opening = Self::open_inner(inventory, request, binding, Some(monitor))?;
        Ok(DirectAudioFuture::new(async move {
            let before = observe_activity(&probe).await?;
            before
                .qualify(&policy, None)
                .map_err(DirectAudioError::Activity)?;
            let session = opening.await?;
            let result = async {
                let after = observe_activity(&probe).await?;
                after
                    .qualify(&policy, Some(session.owned_substream()))
                    .map_err(DirectAudioError::Activity)?;
                lock(&session.inner.state).activity_observation = Some(Arc::new(after));
                Ok(())
            }
            .await;
            if let Err(error) = result {
                session.retire();
                return Err(error);
            }
            Ok(session)
        }))
    }

    /// Probe requests sharing one optional route binding; see probe_modes_with_routes.
    pub fn probe_modes(
        inventory: &AudioInventory,
        candidates: &[DirectAudioOpenRequest],
        binding: Option<DirectAudioRouteBinding>,
    ) -> Result<DirectAudioFuture<DirectAudioModeCatalog>, DirectAudioError> {
        let candidates: Vec<_> = candidates
            .iter()
            .map(|request| DirectAudioModeCandidate {
                request: request.clone(),
                binding: binding.clone(),
            })
            .collect();
        Self::probe_modes_with_routes(inventory, &candidates)
    }

    /// Candidates observe only the current route; predicates needing an enum or mixer change stay
    /// unavailable until the caller records that route transaction. No route is guessed.
    pub fn probe_modes_with_routes(
        inventory: &AudioInventory,
        candidates: &[DirectAudioModeCandidate],
    ) -> Result<DirectAudioFuture<DirectAudioModeCatalog>, DirectAudioError> {
        let selection = candidates
            .first()
            .ok_or(DirectAudioError::InvalidModeProbe)?
            .request
            .selection;
        let mut opening = Vec::with_capacity(candidates.len());
        for candidate in candidates {
            validate_mode_probe_request(&candidate.request)?;
            if let Some(binding) = &candidate.binding {
                validate_binding_request(binding, &candidate.request)?;
            }
            if candidate.request.selection != selection {
                return Err(DirectAudioError::InvalidModeProbe);
            }
            let attempt = Self::open_non_disruptive(
                inventory,
                candidate.request.clone(),
                candidate.binding.clone(),
            );
            opening.push((candidate.clone(), attempt));
        }
        Ok(DirectAudioFuture::new(async move {
            let mut halted = false;
            let mut entries = Vec::with_capacity(opening.len());
            for (candidate, attempt) in opening {
                let result = match attempt {
                    _ if halted => Err(DirectAudioError::ProbeNotAttempted),
                    Err(error) => Err(error),
                    Ok(attempt) => match attempt.await {
                        Err(error) => {
                            halted = true;
                            Err(error)
                        }
                        Ok(session) => {
                            let route = session.snapshot().route;
                            let completion =
                                session.shutdown().map_err(|_| DirectAudioError::Busy)?;
                            completion.await.map_err(DirectAudioError::Teardown)?;
                            Ok(route)
                        }
                    },
                };
                let DirectAudioModeCandidate { request, binding } = candidate;
                entries.push(DirectAudioModeObservation {
                    request,
                    result,
                    binding,
                });
            }
            Ok(DirectAudioModeCatalog { selection, entries })
        }))
    }

    /// Resolve and renegotiate before applying saved software controls. Opening
    /// never starts capture or playback, and does not write saved hardware gains.
    pub fn open_policy(
        inventory: &AudioInventory,
        record: &AudioPolicyRecord,
        consent: AudioPolicyIdentityConsent,
        map_policy: DirectAudioMapPolicy,
    ) -> Result<DirectAudioFuture<Self>, DirectAudioError> {
        let request = DirectAudioOpenRequest::from_policy(inventory, record, consent, map_policy)?;
        let controls = DirectAudioControls::from_policy(record);
        let opening = Self::open(inventory, request, None)?;
        Ok(DirectAudioFuture::new(async move {
            let session = opening.await?;
            session.set_controls(controls, 0)?;
            Ok(session)
        }))
    }

    /// Open without activity checks, optionally qualifying a caller route binding.
    pub fn open(
        inventory: &AudioInventory,
        request: DirectAudioOpenRequest,
        binding: Option<DirectAudioRouteBinding>,
    ) -> Result<DirectAudioFuture<Self>, DirectAudioError> {
        Self::open_inner(inventory, request, binding, None)
    }

    fn open_inner(
        inventory: &AudioInventory,
        request: DirectAudioOpenRequest,
        route_binding: Option<DirectAudioRouteBinding>,
        activity: Option<DirectActivityMonitor>,
    ) -> Result<DirectAudioFuture<Self>, DirectAudioError> {
        if let Some(binding) = &route_binding {
            validate_binding_request(binding, &request)?;
        }
        let selected = inventory
            .resolve_card(&request.selection.card())
            .map_err(DirectAudioError::Inventory)?
            .clone();
        let admission = inventory
            .admission(&request.selection)
            .map_err(DirectAudioError::Inventory)?;
        if !request.mode.accepts_positions(&request.pcm.positions) {
            return Err(DirectAudioError::InvalidMode);
        }
        if request.map_policy == DirectAudioMapPolicy::ConfigureNativeMap
            && request.control_access != AudioControlOpenMode::ReadWrite
        {
            return Err(DirectAudioError::MapWriteRefused);
        }
        let endpoint = request.selection.endpoint();
        let mut proposal =
            AudioSessionProposal::new_with_access(endpoint, request.pcm, request.access)
                .map_err(DirectAudioError::Session)?;
        if let Some(clock) = request.timestamps {
            proposal = proposal.with_timestamps(clock);
        }
        let factory_card = selected.clone();
        let control_access = request.control_access;
        Ok(DirectAudioFuture::new(async move {
            admission.check().map_err(DirectAudioError::Inventory)?;
            let factory_admission = admission.clone();
            let session = proposal
                .open_with_controls(move || {
                    open_qualified_devices(
                        &factory_admission,
                        &factory_card,
                        endpoint,
                        control_access,
                    )
                })
                .await
                .map_err(DirectAudioError::Session)?;
            admission.check().map_err(DirectAudioError::Inventory)?;
            let reply = execute(&session, AudioPcmWorkerRequest::ControlCardInfo).await?;
            let AudioPcmWorkerReply::ControlCardInfo { card, .. } = reply else {
                return Err(DirectAudioError::UnexpectedReply(Box::new(reply)));
            };
            let route = qualify_route(&session, request.map_policy, route_binding.as_ref()).await?;
            admission.check().map_err(DirectAudioError::Inventory)?;
            let positions = session.declared_positions().to_vec();
            let controls = DirectAudioControls::unity(&positions);
            let ramp = PcmRampProcessor::new(controls.plan(&positions)?);
            let state = DirectState {
                in_flight: false,
                lost_transfer_outcome: false,
                device_retired: false,
                activity_observation: None,
                controls,
                ramp,
            };
            Ok(Self {
                inner: Arc::new(DirectInner {
                    state: Mutex::new(state),
                    session,
                    card,
                    selection: selected,
                    route,
                    control_access,
                    route_binding,
                    activity,
                }),
            })
        }))
    }

    pub fn snapshot(&self) -> DirectAudioSnapshot {
        snapshot(&self.inner)
    }

    /// The paired native session, for its negotiated configuration and declared positions.
    pub fn native(&self) -> &AudioSession {
        &self.inner.session
    }

    pub fn selected_card(&self) -> &AudioInventoryCard {
        &self.inner.selection
    }

    pub fn activity_policy(&self) -> Option<&AudioActivityPolicy> {
        self.inner.activity.as_ref().map(|monitor| &monitor.policy)
    }

    fn owned_substream(&self) -> AudioOwnedSubstream {
        AudioOwnedSubstream::from_info(self.inner.session.configuration().info())
    }

    /// Requalify the retained observation without filesystem IO: checks inventory generation and
    /// age, local admission and substream identity. Expired evidence needs requalify_activity.
    pub fn current_activity(&self) -> Result<(), DirectAudioError> {
        let monitor = self
            .inner
            .activity
            .as_ref()
            .ok_or(DirectAudioError::ActivityMonitoringUnavailable)?;
        require_idle(&self.inner)?;
        let observation = lock(&self.inner.state)
            .activity_observation
            .clone()
            .ok_or(DirectAudioError::ActivityObservationRequired)?;
        observation
            .qualify(&monitor.policy, Some(self.owned_substream()))
            .map_err(DirectAudioError::Activity)
    }

    /// Repeat the acquisition policy off-thread without changing the PCM; the inventory must remain
    /// current. Failure or abandonment after admission retires the session.
    pub fn requalify_activity(&self) -> DirectAudioFuture<DirectAudioSnapshot> {
        let session = self.clone();
        DirectAudioFuture::new(async move {
            let inner = &session.inner;
            let monitor = inner
                .activity
                .clone()
                .ok_or(DirectAudioError::ActivityMonitoringUnavailable)?;
            let mut guard = DirectGuard::acquire(inner.clone())?;
            guard.retire_if_abandoned = true;
            lock(&inner.state).activity_observation = None;
            let observed = observe_activity(&monitor.probe).await?;
            observed
                .qualify(&monitor.policy, Some(session.owned_substream()))
                .map_err(DirectAudioError::Activity)?;
            lock(&inner.state).activity_observation = Some(Arc::new(observed));
            Ok(guard.finish())
        })
    }

    pub fn ownership(&self) -> DirectAudioOwnership {
        let info = self.inner.session.configuration().info();
        DirectAudioOwnership {
            endpoint: info.endpoint,
            subdevice: info.subdevice,
            hardware_controls_writable: self.inner.control_access
                == AudioControlOpenMode::ReadWrite,
        }
    }

    /// Preserve actual PCM slot order separately from named software controls.
    /// No physical identity is inferred when the selected card lacks one.
    pub fn policy(&self) -> Result<AudioPolicyRecord, DirectAudioError> {
        let source = self.snapshot();
        if source.device_retired {
            return Err(DirectAudioError::DeviceRetired);
        }
        if source.in_flight {
            return Err(DirectAudioError::Busy);
        }
        let config = self.inner.session.configuration().accepted();
        let mode = AudioPolicyRecord::mode_for_positions(&config.positions)
            .map_err(DirectAudioError::Policy)?;
        let identity = self
            .inner
            .selection
            .identity
            .clone()
            .ok_or(DirectAudioError::Policy(
                crate::audio_policy::AudioPolicyError::InvalidPreference,
            ))?;
        let endpoint = self.inner.session.configuration().info().endpoint;
        let channels = source
            .controls
            .channels
            .iter()
            .map(|channel| crate::audio_policy::AudioPolicyChannel {
                position: channel.position,
                volume: channel.volume,
                muted: channel.muted,
            })
            .collect();
        let record = AudioPolicyRecord {
            identity,
            device_index: endpoint.device_index,
            direction: endpoint.direction,
            mode,
            positions: config.positions.clone(),
            format: config.format,
            access: config.access,
            rate: config.rate,
            period_frames: config.period_frames,
            buffer_frames: config.buffer_frames,
            master_volume: source.controls.master_volume,
            master_muted: source.controls.master_muted,
            channels,
        };
        record.validate().map_err(DirectAudioError::Policy)?;
        Ok(record)
    }

    pub fn set_controls(
        &self,
        controls: DirectAudioControls,
        ramp_frames: u64,
    ) -> Result<DirectAudioSnapshot, DirectAudioError> {
        let plan = controls.plan(self.inner.session.declared_positions())?;
        let guard = DirectGuard::acquire(self.inner.clone())?;
        {
            let mut state = lock(&self.inner.state);
            state
                .ramp
                .retarget(plan, ramp_frames)
                .map_err(|_| DirectAudioError::InvalidControls)?;
            state.controls = controls;
        }
        Ok(guard.finish())
    }

    /// The complete worker request/reply retains raw sample and failure ownership.
    /// Raw operations deliberately do not apply software gain or resubmit data.
    pub fn pcm_operation(
        &self,
        request: AudioPcmWorkerRequest,
    ) -> DirectAudioFuture<DirectAudioPcmResult> {
        let inner = self.inner.clone();
        DirectAudioFuture::new(async move {
            if matches!(
                &request,
                AudioPcmWorkerRequest::SetChannelMap { .. }
                    | AudioPcmWorkerRequest::WriteMixerControl { .. }
                    | AudioPcmWorkerRequest::ChangeControlLock { .. }
            ) {
                return Err(DirectAudioError::UnsupportedRequest(Box::new(request)));
            }
            let guard = match DirectGuard::acquire(inner.clone()) {
                Ok(guard) => guard,
                Err(source) => {
                    let (request, source) = (Box::new(request), Box::new(source));
                    return Err(DirectAudioError::Admission { request, source });
                }
            };
            let reply = execute_direct(&inner, request).await?;
            Ok(DirectAudioPcmResult {
                reply,
                snapshot: guard.finish(),
            })
        })
    }

    pub fn attach_mixer(
        &self,
        bindings: Vec<NativeMixerBinding>,
        writable: bool,
    ) -> DirectAudioFuture<DirectAudioSnapshot> {
        let inner = self.inner.clone();
        DirectAudioFuture::new(async move {
            let guard = DirectGuard::acquire(inner.clone())?;
            let card = inner.card.clone();
            let result = inner
                .session
                .attach_paired_mixer(card, bindings, writable)
                .await;
            let result = result.map_err(DirectAudioError::Session);
            retire_direct_on_error(&inner, &result);
            result?;
            Ok(guard.finish())
        })
    }

    /// Lock a Mixer element on the paired descriptor without writing its value. Abandonment or a
    /// lost response retires all clones; only close releases native locks.
    pub fn change_control_lock(
        &self,
        id: AudioControlId,
        action: crate::audio_device::AudioControlLockAction,
    ) -> DirectAudioFuture<DirectAudioPcmResult> {
        let inner = self.inner.clone();
        DirectAudioFuture::new(async move {
            if inner.control_access != AudioControlOpenMode::ReadWrite {
                return Err(DirectAudioError::SharedHardwareAccessRefused);
            }
            let mut guard = DirectGuard::acquire(inner.clone())?;
            guard.retire_if_abandoned = true;
            let reply = execute_direct(
                &inner,
                AudioPcmWorkerRequest::ChangeControlLock { id, action },
            )
            .await?;
            if !matches!(&reply, AudioPcmWorkerReply::ControlLock { id: returned, action: requested, .. }
                if *returned == id && *requested == action)
            {
                return Err(DirectAudioError::UnexpectedReply(Box::new(reply)));
            }
            Ok(DirectAudioPcmResult {
                reply,
                snapshot: guard.finish(),
            })
        })
    }

    pub fn apply_mixer(
        &self,
        updates: Vec<NativeMixerUpdate>,
    ) -> DirectAudioFuture<crate::native_mixer::NativeMixerApplyReport> {
        let inner = self.inner.clone();
        DirectAudioFuture::new(async move {
            let guard = DirectGuard::acquire(inner.clone())?;
            let result = inner
                .session
                .apply_mixer(updates)
                .await
                .map_err(DirectAudioError::Session);
            retire_direct_on_error(&inner, &result);
            let result = result?;
            guard.finish();
            Ok(result)
        })
    }

    pub fn recover(
        &self,
        policy: AudioSessionRecoveryPolicy,
    ) -> DirectAudioFuture<DirectAudioRecovery> {
        let inner = self.inner.clone();
        DirectAudioFuture::new(async move {
            let guard = DirectGuard::acquire(inner.clone())?;
            let result = inner.session.recover_pcm(policy).await;
            let result = result.map_err(|error| DirectAudioError::Operation(Box::new(error)));
            retire_direct_on_error(&inner, &result);
            let outcome = result?;
            if outcome == AudioSessionRecoveryOutcome::Disconnected {
                retire_direct_inner(&inner);
            }
            Ok(DirectAudioRecovery {
                outcome,
                snapshot: guard.finish(),
            })
        })
    }

    /// Render once and commit gain-ramp progress only for confirmed native frames; source samples
    /// survive in the result. Dropping after preview blocks later processed writes.
    pub fn write_processed(&self, input: Vec<f32>) -> DirectAudioFuture<DirectAudioWrite> {
        self.write_processed_encoded(input, DirectAudioSamplePolicy::NativeFloat)
    }

    pub fn write_processed_encoded(
        &self,
        input: Vec<f32>,
        policy: DirectAudioSamplePolicy,
    ) -> DirectAudioFuture<DirectAudioWrite> {
        let session = self.clone();
        DirectAudioFuture::new(async move {
            let result = session.write_processed_inner(&input, policy).await;
            Ok(DirectAudioWrite { input, result })
        })
    }

    async fn write_processed_inner(
        &self,
        input: &[f32],
        policy: DirectAudioSamplePolicy,
    ) -> Result<DirectAudioPcmResult, DirectAudioError> {
        let mut guard = DirectGuard::acquire(self.inner.clone())?;
        let native = self.inner.session.configuration();
        let config = native.accepted();
        if native.info().endpoint.direction != AudioPcmDirection::Playback {
            return Err(DirectAudioError::WrongDirection);
        }
        let format = config.format;
        let encoder = policy.encoder(format, config.significant_bits)?;
        if !matches!(
            config.access,
            AudioPcmAccess::RwInterleaved | AudioPcmAccess::MmapInterleaved
        ) {
            return Err(DirectAudioError::InvalidAccess);
        }
        let channels = config.channels;
        if input.len() % channels != 0 || input.len() / channels > crate::audio::MAX_PCM_FRAMES {
            return Err(DirectAudioError::Session(AudioSessionError::Pcm(
                AudioPcmError::InvalidBuffer,
            )));
        }
        let mut observed_route = None;
        if matches!(
            &self.inner.route,
            DirectAudioRouteEvidence::NativeMap { .. }
        ) {
            let result = qualify_route(
                &self.inner.session,
                DirectAudioMapPolicy::RequireNativeReadback,
                self.inner.route_binding.as_ref(),
            )
            .await;
            retire_direct_on_error(&self.inner, &result);
            observed_route = Some(result?);
        }
        let mut rendered = vec![0.0; input.len()];
        {
            let mut state = lock(&self.inner.state);
            if state.lost_transfer_outcome {
                return Err(DirectAudioError::LostTransferOutcome);
            }
            state
                .ramp
                .preview_into(input, &mut rendered)
                .map_err(DirectAudioError::Ramp)?;
        }
        guard.preview = true;
        let abort = |guard: &mut DirectGuard| -> Result<(), DirectAudioError> {
            lock(&self.inner.state)
                .ramp
                .abort_preview()
                .map_err(DirectAudioError::Ramp)?;
            guard.preview = false;
            Ok(())
        };
        let request = match processed_request(rendered, format, encoder) {
            Ok(request) => request,
            Err(error) => {
                abort(&mut guard)?;
                return Err(error);
            }
        };
        let reply = match execute_direct(&self.inner, request).await {
            Ok(reply) => reply,
            Err(error) => {
                if pcm_definitely_unexecuted(&error) {
                    abort(&mut guard)?;
                }
                return Err(error);
            }
        };
        let Some(confirmed) = processed_confirmed_frames(&reply, format) else {
            return Err(DirectAudioError::UnexpectedReply(Box::new(reply)));
        };
        if confirmed != 0 {
            let mut state = lock(&self.inner.state);
            state
                .ramp
                .confirm_prefix(confirmed)
                .map_err(DirectAudioError::Ramp)?;
        }
        abort(&mut guard)?;
        let mut snapshot = guard.finish();
        if let Some(route) = observed_route {
            snapshot.route = route;
        }
        Ok(DirectAudioPcmResult { reply, snapshot })
    }

    /// Consuming handoff preserves the original worker for existing ring, mixing,
    /// resampling, planar/integer and readiness bridges. Outstanding owners refuse.
    pub fn into_pcm_worker(self) -> Result<AudioPcmWorker, Self> {
        let inner = Arc::try_unwrap(self.inner).map_err(|inner| Self { inner })?;
        let DirectInner {
            state,
            session,
            card,
            selection,
            route,
            control_access,
            route_binding,
            activity,
        } = inner;
        session.into_pcm_worker().map_err(|session| Self {
            inner: Arc::new(DirectInner {
                state,
                session,
                card,
                selection,
                route,
                control_access,
                route_binding,
                activity,
            }),
        })
    }

    pub fn shutdown(self) -> Result<AudioPcmWorkerCompletionFuture, Self> {
        let worker = self.into_pcm_worker()?;
        worker.request_shutdown();
        Ok(worker.completion())
    }

    /// Close all clone admissions and cancel queued work. In-flight driver calls
    /// may finish; retirement never claims that samples or control writes undo.
    pub fn retire(&self) {
        retire_direct_inner(&self.inner);
    }
}

async fn observe_activity(
    probe: &AudioCardActivityProbe,
) -> Result<AudioCardActivity, DirectAudioError> {
    probe
        .observe_async()
        .map_err(DirectAudioError::Inventory)?
        .await
        .map_err(DirectAudioError::Inventory)
}

/// Factory body run on the worker: revalidates admission and the selected card, opens the
/// control and PCM nodes, and requires their descriptor metadata to match the inventory.
fn open_qualified_devices(
    admission: &crate::audio_inventory::AudioInventoryAdmission,
    card: &AudioInventoryCard,
    endpoint: AudioPcmEndpoint,
    control_access: AudioControlOpenMode,
) -> Result<AudioPcmWorkerDevices, AudioPcmWorkerDeviceFactoryError> {
    use AudioPcmWorkerDeviceFactoryError::{Control, Pcm};
    admission.check().map_err(inventory_factory_error)?;
    qualify_selection(card, endpoint)?;
    let control = AudioControlDevice::open(endpoint.card_index, control_access).map_err(Control)?;
    card.qualify_opened_control(&control.node_metadata().map_err(Control)?)
        .map_err(inventory_factory_error)?;
    if card
        .driver_card_id
        .as_ref()
        .is_some_and(|id| id != &control.card_info().id)
    {
        return Err(Control(AudioDeviceError::MetadataChanged));
    }
    let pcm = AudioPcmDevice::open(endpoint).map_err(Pcm)?;
    let pcm_node = pcm.node_metadata().map_err(Pcm)?;
    card.endpoints
        .iter()
        .find(|node| node.endpoint == endpoint)
        .ok_or_else(|| inventory_factory_error(AudioInventoryError::MissingNode))?
        .qualify_opened_node(&pcm_node)
        .map_err(inventory_factory_error)?;
    qualify_selection(card, endpoint)?;
    admission.check().map_err(inventory_factory_error)?;
    Ok(AudioPcmWorkerDevices { pcm, control })
}

fn validate_mode_probe_request(request: &DirectAudioOpenRequest) -> Result<(), DirectAudioError> {
    if !matches!(
        request.map_policy,
        DirectAudioMapPolicy::RequireNativeReadback | DirectAudioMapPolicy::PrepareNativeReadback
    ) || request.control_access != AudioControlOpenMode::ReadOnly
        || request.pcm.validate().is_err()
        || !request.mode.accepts_positions(&request.pcm.positions)
    {
        return Err(DirectAudioError::InvalidModeProbe);
    }
    Ok(())
}

fn validate_binding_request(
    binding: &DirectAudioRouteBinding,
    request: &DirectAudioOpenRequest,
) -> Result<(), DirectAudioError> {
    binding.validate()?;
    if binding.endpoint != request.selection.endpoint()
        || request.map_policy == DirectAudioMapPolicy::CallerDeclared
        || binding
            .configuration
            .as_ref()
            .is_some_and(|scope| !scope.matches_request(request))
    {
        return Err(DirectAudioError::InvalidRouteBinding);
    }
    Ok(())
}

/// Control-worker rescans retire changed or unrefreshable sessions; monitor activity or loss
/// retires every tracked session. In-flight native calls keep their old descriptor.
pub struct DirectAudioRegistry {
    inventory: AudioInventory,
    sessions: Vec<std::sync::Weak<DirectInner>>,
}

impl Default for DirectAudioRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl DirectAudioRegistry {
    pub fn new() -> Self {
        Self {
            inventory: AudioInventory::new(REGISTRY_INVENTORY_EVENTS),
            sessions: Vec::new(),
        }
    }

    pub fn inventory(&self) -> &AudioInventory {
        &self.inventory
    }

    fn retire_sessions(&mut self, keep: impl Fn(&DirectInner) -> bool) {
        for inner in self.sessions.iter().filter_map(std::sync::Weak::upgrade) {
            if !keep(&inner) {
                retire_direct_inner(&inner);
            }
        }
        self.sessions.retain(|session| session.strong_count() != 0);
    }

    pub fn pump_monitor(
        &mut self,
        monitor: &mut AudioInventoryMonitor,
        limit: usize,
    ) -> Result<Vec<AudioInventoryKernelEvent>, DirectAudioError> {
        let result = monitor.pump(&mut self.inventory, limit);
        let current = self.inventory.snapshot().current;
        self.retire_sessions(|_| current);
        result.map_err(DirectAudioError::Inventory)
    }

    pub fn track(&mut self, session: &DirectAudioSession) {
        self.sessions.retain(|session| session.strong_count() != 0);
        if !self
            .sessions
            .iter()
            .any(|tracked| std::ptr::eq(tracked.as_ptr(), Arc::as_ptr(&session.inner)))
        {
            self.sessions.push(Arc::downgrade(&session.inner));
        }
    }

    pub fn rescan(
        &mut self,
    ) -> Result<&crate::audio_inventory::AudioInventorySnapshot, DirectAudioError> {
        let result = self
            .inventory
            .rescan()
            .map(|_| ())
            .map_err(DirectAudioError::Inventory);
        let cards = if result.is_ok() {
            self.inventory.snapshot().cards.clone()
        } else {
            Vec::new()
        };
        self.retire_sessions(|inner| cards.iter().any(|card| card == &inner.selection));
        result?;
        Ok(self.inventory.snapshot())
    }
}

#[derive(Debug)]
pub struct DirectAudioPcmResult {
    pub reply: AudioPcmWorkerReply,
    pub snapshot: DirectAudioSnapshot,
}

#[derive(Debug)]
pub struct DirectAudioRecovery {
    pub outcome: AudioSessionRecoveryOutcome,
    pub snapshot: DirectAudioSnapshot,
}

#[derive(Debug)]
pub struct DirectAudioWrite {
    pub input: Vec<f32>,
    pub result: Result<DirectAudioPcmResult, DirectAudioError>,
}

async fn execute(
    session: &AudioSession,
    request: AudioPcmWorkerRequest,
) -> Result<AudioPcmWorkerReply, DirectAudioError> {
    session
        .pcm_operation(request)
        .await
        .map_err(|error| DirectAudioError::Operation(Box::new(error)))
}

async fn execute_direct(
    inner: &Arc<DirectInner>,
    request: AudioPcmWorkerRequest,
) -> Result<AudioPcmWorkerReply, DirectAudioError> {
    let result = execute(&inner.session, request).await;
    let terminal = match &result {
        Err(error) => fatal_device_error(error),
        Ok(reply) => fatal_device_reply(reply),
    };
    if terminal {
        retire_direct_inner(inner);
    }
    result
}

fn retire_direct_inner(inner: &DirectInner) {
    lock(&inner.state).device_retired = true;
    inner.session.request_shutdown();
}

fn require_direct_worker_idle(inner: &DirectInner) -> Result<(), DirectAudioError> {
    let status = inner.session.worker_status();
    if status.state != AudioPcmWorkerState::Ready {
        return Err(DirectAudioError::BackendClosed);
    }
    if status.outstanding != 0 || status.queued != 0 || status.running != 0 {
        return Err(DirectAudioError::Busy);
    }
    Ok(())
}

/// No local operation, retirement or lost transfer outcome, and an idle ready worker.
fn require_idle(inner: &DirectInner) -> Result<(), DirectAudioError> {
    {
        let state = lock(&inner.state);
        if state.device_retired {
            return Err(DirectAudioError::DeviceRetired);
        }
        if state.in_flight {
            return Err(DirectAudioError::Busy);
        }
        if state.lost_transfer_outcome {
            return Err(DirectAudioError::LostTransferOutcome);
        }
    }
    require_direct_worker_idle(inner)
}

fn retire_direct_on_error<T>(inner: &DirectInner, result: &Result<T, DirectAudioError>) {
    if result
        .as_ref()
        .err()
        .is_some_and(|error| fatal_device_error(error))
    {
        retire_direct_inner(inner);
    }
}

fn disconnected_status(status: &AudioPcmStatus) -> bool {
    status.state == AudioPcmState::Disconnected
}

fn fatal_native_result<T, E: Error + 'static>(result: &Result<T, E>) -> bool {
    result
        .as_ref()
        .err()
        .is_some_and(|error| fatal_device_error(error))
}

fn fatal_io_error(error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::PermissionDenied {
        return true;
    }
    #[cfg(target_os = "linux")]
    if matches!(
        error.raw_os_error(),
        Some(ERRNO_BAD_DESCRIPTOR | ERRNO_NO_DEVICE | ERRNO_NO_ADDRESS)
    ) {
        return true;
    }
    false
}

/// Walks the error chain for disconnection, invalid-descriptor or permission evidence.
fn fatal_device_error(error: &(dyn Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(error) = current {
        if error
            .downcast_ref::<io::Error>()
            .is_some_and(fatal_io_error)
            || matches!(
                error.downcast_ref::<AudioPcmError>(),
                Some(AudioPcmError::InvalidState {
                    state: AudioPcmState::Disconnected,
                    ..
                })
            )
            || matches!(error.downcast_ref::<DirectAudioError>(),
                Some(DirectAudioError::UnexpectedReply(reply)) if fatal_device_reply(reply))
        {
            return true;
        }
        current = error.source();
    }
    false
}

// Only disconnection, invalid-descriptor and permission evidence retires admission;
// xrun, suspension and would-block stay recoverable.
fn fatal_device_reply(reply: &AudioPcmWorkerReply) -> bool {
    use AudioPcmWorkerReply as Reply;
    let transfer = |outcome: &Result<AudioPcmTransfer, AudioPcmError>| {
        matches!(outcome, Ok(AudioPcmTransfer::Disconnected)) || fatal_native_result(outcome)
    };
    match reply {
        Reply::FloatTransferred { outcome, .. }
        | Reply::IntegerTransferred { outcome, .. }
        | Reply::Integer32Transferred { outcome, .. }
        | Reply::Padded24Transferred { outcome, .. }
        | Reply::Packed24Transferred { outcome, .. }
        | Reply::FloatPlanarTransferred { outcome, .. }
        | Reply::IntegerPlanarTransferred { outcome, .. }
        | Reply::Integer32PlanarTransferred { outcome, .. }
        | Reply::Padded24PlanarTransferred { outcome, .. }
        | Reply::Packed24PlanarTransferred { outcome, .. } => transfer(outcome),
        Reply::Controls(outcome) => fatal_native_result(outcome),
        Reply::PcmEndpoints { outcome, .. } => fatal_native_result(outcome),
        Reply::PcmEndpointInfo { outcome, .. } => fatal_native_result(outcome),
        Reply::ControlInfo { outcome, .. } | Reply::ControlLock { outcome, .. } => {
            fatal_native_result(outcome)
        }
        Reply::EnumeratedItem { outcome, .. } => fatal_native_result(outcome),
        Reply::ControlTlv { outcome, .. }
        | Reply::ChannelMapTlv { outcome, .. }
        | Reply::AssociatedChannelMapTlv { outcome, .. } => fatal_native_result(outcome),
        Reply::ControlRead { outcome, .. } | Reply::MixerControlWritten { outcome, .. } => {
            fatal_native_result(outcome)
        }
        Reply::EventsSubscribed { outcome, .. } => fatal_native_result(outcome),
        Reply::EventsRead { outcome, .. } => {
            matches!(outcome, Ok(AudioControlEventRead::Disconnected))
                || fatal_native_result(outcome)
        }
        Reply::ChannelMapObserved(outcome) => fatal_native_result(outcome),
        Reply::PcmEldObserved(outcome) => fatal_native_result(outcome),
        Reply::JackObserved { outcome, .. } => fatal_native_result(outcome),
        Reply::ChannelMapWritten { outcome, .. } => fatal_native_result(outcome),
        Reply::StatusObserved(status) => disconnected_status(status),
        Reply::DelayObserved(outcome) => {
            matches!(
                outcome,
                AudioPcmDelayOutcome::Unavailable(AudioPcmDelayUnavailable::Disconnected)
            )
        }
        Reply::TimestampObserved(outcome) => match outcome {
            AudioPcmTimestampOutcome::Unavailable(AudioPcmTimestampUnavailable::Disconnected) => {
                true
            }
            AudioPcmTimestampOutcome::Observed(snapshot) => disconnected_status(&snapshot.status),
            _ => false,
        },
        Reply::DrainObserved(outcome) => *outcome == AudioPcmDrainOutcome::Disconnected,
        Reply::ResumeObserved(outcome) => *outcome == AudioPcmResumeOutcome::Disconnected,
        Reply::PauseObserved(outcome) => *outcome == AudioPcmPauseOutcome::Disconnected,
        Reply::PointersObserved(snapshot) => snapshot.state == AudioPcmState::Disconnected,
        _ => false,
    }
}

fn pcm_definitely_unexecuted(error: &DirectAudioError) -> bool {
    let DirectAudioError::Operation(error) = error else {
        return false;
    };
    match error.as_ref() {
        AudioSessionPcmFailure::Preflight { .. }
        | AudioSessionPcmFailure::CancelledBeforeAdmission { .. }
        | AudioSessionPcmFailure::Submission(_) => true,
        AudioSessionPcmFailure::Worker(source) => match source {
            AudioPcmWorkerError::Cancelled { .. }
            | AudioPcmWorkerError::WorkerDropped { .. }
            | AudioPcmWorkerError::InitializationFailed { .. }
            | AudioPcmWorkerError::ControlInitializationFailed { .. } => true,
            AudioPcmWorkerError::WorkerPanicked { dispatched, .. } => !dispatched,
            AudioPcmWorkerError::Device { .. } | AudioPcmWorkerError::AlreadyTaken => false,
        },
        AudioSessionPcmFailure::AlreadyTaken => false,
    }
}

/// Compared before and after map readback; any metadata or value change fails the binding.
#[derive(Debug, PartialEq)]
struct BoundControl {
    source: AudioControlEventSource,
    info: AudioControlInfo,
    values: AudioControlValues,
}

async fn qualify_route(
    session: &AudioSession,
    policy: DirectAudioMapPolicy,
    binding: Option<&DirectAudioRouteBinding>,
) -> Result<DirectAudioRouteEvidence, DirectAudioError> {
    let Some(binding) = binding else {
        return qualify_native_route(session, policy).await;
    };
    binding.validate()?;
    if policy == DirectAudioMapPolicy::CallerDeclared {
        return Err(DirectAudioError::InvalidRouteBinding);
    }
    let configuration = session.configuration();
    let info = configuration.info();
    if info.endpoint != binding.endpoint
        || info.subdevice != binding.subdevice
        || binding
            .configuration
            .as_ref()
            .is_some_and(|scope| !scope.matches_accepted(configuration.accepted()))
    {
        return Err(DirectAudioError::InvalidRouteBinding);
    }
    let reply = execute(session, AudioPcmWorkerRequest::ControlCardInfo).await?;
    let AudioPcmWorkerReply::ControlCardInfo { card, .. } = reply else {
        return Err(DirectAudioError::UnexpectedReply(Box::new(reply)));
    };
    if card.card_index != binding.endpoint.card_index
        || card.driver != binding.driver
        || card.id != binding.card_id
    {
        return Err(DirectAudioError::InvalidRouteBinding);
    }
    let before = observe_bound_route(session, binding).await?;
    let mut route = qualify_native_route(session, policy).await?;
    if observe_bound_route(session, binding).await? != before {
        return Err(DirectAudioError::RoutePredicateMismatch);
    }
    if let DirectAudioRouteEvidence::NativeMap { bound_route, .. } = &mut route {
        *bound_route = true;
    }
    Ok(route)
}

macro_rules! expect_reply {
    ($reply:expr, $pattern:pat => $value:expr) => {
        match $reply {
            $pattern => $value,
            reply => return Err(DirectAudioError::UnexpectedReply(Box::new(reply))),
        }
    };
}

async fn list_controls(session: &AudioSession) -> Result<Vec<AudioControlId>, DirectAudioError> {
    let reply = execute(session, AudioPcmWorkerRequest::ListControls).await?;
    expect_reply!(reply, AudioPcmWorkerReply::Controls(outcome) => outcome.map_err(DirectAudioError::Device))
}

async fn read_control_info(
    session: &AudioSession,
    id: AudioControlId,
) -> Result<AudioControlInfo, DirectAudioError> {
    let reply = execute(session, AudioPcmWorkerRequest::ControlInfo(id)).await?;
    expect_reply!(reply, AudioPcmWorkerReply::ControlInfo { outcome, .. } => outcome.map_err(DirectAudioError::Device))
}

async fn observe_bound_route(
    session: &AudioSession,
    binding: &DirectAudioRouteBinding,
) -> Result<Vec<BoundControl>, DirectAudioError> {
    let controls = list_controls(session).await?;
    let reply = execute(session, AudioPcmWorkerRequest::ControlCardInfo).await?;
    let source =
        expect_reply!(reply, AudioPcmWorkerReply::ControlCardInfo { source, .. } => source);
    let mut observed = Vec::with_capacity(binding.controls.len() + 1);
    if let Some(selector) = &binding.jack {
        let id = resolve_bound_control(&controls, selector)?;
        let reply = execute(session, AudioPcmWorkerRequest::ReadJack(id)).await?;
        let jack = expect_reply!(reply, AudioPcmWorkerReply::JackObserved { outcome, .. } =>
            outcome.map_err(DirectAudioError::Device)?);
        if source != jack.source() {
            return Err(DirectAudioError::InvalidRouteBinding);
        }
        if !jack.present() {
            return Err(DirectAudioError::RoutePredicateMismatch);
        }
        let values = AudioControlValues::Boolean(vec![true]);
        observed.push(BoundControl {
            source,
            info: jack.info().clone(),
            values,
        });
    }
    for requirement in &binding.controls {
        let id = resolve_bound_control(&controls, &requirement.control)?;
        let info = read_control_info(session, id).await?;
        let reply = execute(session, AudioPcmWorkerRequest::ReadControl(id)).await?;
        let values = expect_reply!(reply, AudioPcmWorkerReply::ControlRead { outcome, .. } =>
            outcome.map_err(DirectAudioError::Device)?);
        if read_control_info(session, id).await? != info || values != requirement.expected {
            return Err(DirectAudioError::RoutePredicateMismatch);
        }
        observed.push(BoundControl {
            source,
            info,
            values,
        });
    }
    Ok(observed)
}

fn resolve_bound_control(
    controls: &[AudioControlId],
    selector: &DirectAudioControlSelector,
) -> Result<AudioControlId, DirectAudioError> {
    let mut matches = controls.iter().copied().filter(|id| selector.matches(id));
    let id = matches
        .next()
        .ok_or_else(|| DirectAudioError::BoundControlMissing(selector.clone()))?;
    if matches.next().is_some() {
        return Err(DirectAudioError::BoundControlAmbiguous(selector.clone()));
    }
    Ok(id)
}

async fn qualify_native_route(
    session: &AudioSession,
    policy: DirectAudioMapPolicy,
) -> Result<DirectAudioRouteEvidence, DirectAudioError> {
    if policy == DirectAudioMapPolicy::CallerDeclared {
        return Ok(DirectAudioRouteEvidence::CallerDeclared);
    }
    let source = session.configuration();
    let info = source.info();
    let name = match info.endpoint.direction {
        AudioPcmDirection::Playback => PLAYBACK_MAP_NAME,
        AudioPcmDirection::Capture => CAPTURE_MAP_NAME,
    };
    let mut matches = list_controls(session).await?.into_iter().filter(|id| {
        id.interface() == AudioControlInterface::Pcm
            && id.name_bytes() == name
            && id.device() == info.endpoint.device_index
            && id.index() == info.subdevice
    });
    let id = matches.next().ok_or(DirectAudioError::MissingChannelMap)?;
    if matches.next().is_some() {
        return Err(DirectAudioError::AmbiguousChannelMap);
    }
    if matches!(
        policy,
        DirectAudioMapPolicy::ConfigureNativeMap | DirectAudioMapPolicy::PrepareNativeReadback
    ) {
        let reply = execute(session, AudioPcmWorkerRequest::Prepare).await?;
        expect_reply!(reply, AudioPcmWorkerReply::Prepared => ());
    }
    let expected: Vec<u32> = session
        .declared_positions()
        .iter()
        .map(|p| native_position(*p) as u32)
        .collect();
    if policy == DirectAudioMapPolicy::ConfigureNativeMap {
        let positions = expected
            .iter()
            .map(|raw| AudioChannelMapPosition::from_raw(*raw))
            .collect();
        let control_subdevice = id.subdevice();
        let request = AudioPcmWorkerRequest::SetChannelMap {
            id,
            control_subdevice,
            positions,
        };
        let reply = execute(session, request).await?;
        expect_reply!(reply, AudioPcmWorkerReply::ChannelMapWritten { outcome: Ok(_), .. } => ());
    }
    let request = AudioPcmWorkerRequest::ReadChannelMap {
        id,
        control_subdevice: id.subdevice(),
    };
    let reply = execute(session, request).await?;
    let observed = expect_reply!(reply, AudioPcmWorkerReply::ChannelMapObserved(outcome) =>
        outcome.map_err(DirectAudioError::Device)?);
    let positions = observed.positions();
    if positions.len() < expected.len()
        || positions
            .iter()
            .zip(&expected)
            .any(|(native, raw)| native.raw() != *raw)
        || positions[expected.len()..]
            .iter()
            .any(|position| position.raw() != 0)
    {
        return Err(DirectAudioError::ChannelMapMismatch);
    }
    let positions = positions.to_vec();
    let receiver = qualify_receiver(session).await?;
    Ok(DirectAudioRouteEvidence::NativeMap {
        control: id,
        positions,
        receiver,
        bound_route: false,
    })
}

async fn qualify_receiver(
    session: &AudioSession,
) -> Result<Option<crate::audio_receiver::AudioReceiverObservation>, DirectAudioError> {
    let source = session.configuration();
    let info = source.info();
    if info.endpoint.direction != AudioPcmDirection::Playback {
        return Ok(None);
    }
    let controls = list_controls(session).await?;
    let mut candidates = controls.iter().filter(|id| {
        id.interface() == AudioControlInterface::Pcm
            && id.name_bytes() == RECEIVER_ELD_CONTROL_NAME
            && id.device() == info.endpoint.device_index
    });
    let selected = candidates.next().copied();
    if candidates.next().is_some() {
        return Err(DirectAudioError::AmbiguousReceiver);
    }
    let Some(id) = selected else {
        let jack = if info.endpoint.device_index == 0 {
            "HDMI/DP Jack".to_owned()
        } else {
            format!("HDMI/DP,pcm={} Jack", info.endpoint.device_index)
        };
        if controls.iter().any(|control| {
            control.interface() == AudioControlInterface::Card
                && control.name_bytes() == jack.as_bytes()
        }) {
            return Err(DirectAudioError::MissingReceiver);
        }
        return Ok(None);
    };
    let request = AudioPcmWorkerRequest::ReadPcmEld {
        id,
        control_subdevice: id.subdevice(),
    };
    let reply = execute(session, request).await?;
    let control = expect_reply!(reply, AudioPcmWorkerReply::PcmEldObserved(outcome) =>
        outcome.map_err(DirectAudioError::Device)?);
    let receiver = crate::audio_receiver::AudioReceiverObservation::from_control(control);
    let config = source.accepted();
    let format = match crate::audio_receiver::AudioReceiverFormat::from_pcm(config) {
        Ok(format) => format,
        Err(source) => {
            return Err(DirectAudioError::ReceiverFormat {
                observation: Box::new(receiver),
                configuration: Box::new(config.clone()),
                source,
            });
        }
    };
    if let Err(source) = receiver.qualify_format(&format) {
        return Err(DirectAudioError::ReceiverQualification {
            observation: Box::new(receiver),
            source,
        });
    }
    Ok(Some(receiver))
}

/// Rescans a private inventory and requires the selected card to be unchanged.
fn qualify_selection(
    expected: &AudioInventoryCard,
    endpoint: AudioPcmEndpoint,
) -> Result<(), AudioPcmWorkerDeviceFactoryError> {
    let inspect = || -> Result<(), AudioInventoryError> {
        let mut inventory = AudioInventory::new(1);
        inventory.rescan()?;
        let token = inventory.select_endpoint(endpoint)?;
        let card = inventory.resolve_card(&token.card())?;
        let node = inventory.resolve_endpoint(&token)?;
        if card != expected || card.control.is_none() || node.node.is_none() {
            return Err(AudioInventoryError::MetadataChanged);
        }
        Ok(())
    };
    inspect().map_err(inventory_factory_error)
}

fn inventory_factory_error(source: AudioInventoryError) -> AudioPcmWorkerDeviceFactoryError {
    AudioPcmWorkerDeviceFactoryError::Control(AudioDeviceError::Io {
        operation: "qualify selected audio device",
        source: io::Error::other(source),
    })
}

fn native_position(position: ChannelPosition) -> AudioChannelMapStandardPosition {
    use AudioChannelMapStandardPosition as Native;
    match position {
        ChannelPosition::FrontLeft => Native::FrontLeft,
        ChannelPosition::FrontRight => Native::FrontRight,
        ChannelPosition::FrontCenter => Native::FrontCenter,
        ChannelPosition::LowFrequency => Native::LowFrequency,
        ChannelPosition::RearLeft => Native::RearLeft,
        ChannelPosition::RearRight => Native::RearRight,
        ChannelPosition::SideLeft => Native::SideLeft,
        ChannelPosition::SideRight => Native::SideRight,
        ChannelPosition::RearLeftCenter => Native::RearLeftCenter,
        ChannelPosition::RearRightCenter => Native::RearRightCenter,
    }
}

fn snapshot(inner: &DirectInner) -> DirectAudioSnapshot {
    let state = lock(&inner.state);
    DirectAudioSnapshot {
        in_flight: state.in_flight,
        lost_transfer_outcome: state.lost_transfer_outcome,
        device_retired: state.device_retired,
        controls: state.controls.clone(),
        ramp: state.ramp.snapshot(),
        route: inner.route.clone(),
    }
}

fn processed_request(
    samples: Vec<f32>,
    format: AudioPcmFormat,
    encoder: Option<PcmIntegerEncoder>,
) -> Result<AudioPcmWorkerRequest, DirectAudioError> {
    let Some(encoder) = encoder else {
        return Ok(AudioPcmWorkerRequest::WriteFloat(samples));
    };
    let encode = |value: &f32| encoder.encode(*value);
    Ok(match format {
        AudioPcmFormat::Signed16Le => AudioPcmWorkerRequest::WriteInteger(
            samples.iter().map(|value| encode(value) as i16).collect(),
        ),
        AudioPcmFormat::Signed32Le => {
            AudioPcmWorkerRequest::WriteInteger32(samples.iter().map(encode).collect())
        }
        AudioPcmFormat::Signed24Le => {
            AudioPcmWorkerRequest::WritePadded24(samples.iter().map(encode).collect())
        }
        AudioPcmFormat::Signed24PackedLe => AudioPcmWorkerRequest::WritePacked24(
            samples
                .iter()
                .map(|value| {
                    let mut bytes = [0; AUDIO_PCM_PACKED24_SAMPLE_BYTES];
                    bytes.copy_from_slice(
                        &encode(value).to_le_bytes()[..AUDIO_PCM_PACKED24_SAMPLE_BYTES],
                    );
                    bytes
                })
                .collect(),
        ),
        AudioPcmFormat::FloatLe => return Err(DirectAudioError::WrongFormat),
    })
}

/// Confirmed playback frames of a processed write; None for a mismatched reply or an
/// indeterminate transfer, whose ramp progress cannot be committed.
fn processed_confirmed_frames(
    reply: &AudioPcmWorkerReply,
    format: AudioPcmFormat,
) -> Option<usize> {
    use AudioPcmDirection::Playback;
    use AudioPcmWorkerReply as Reply;
    let outcome = match (format, reply) {
        (
            AudioPcmFormat::FloatLe,
            Reply::FloatTransferred {
                direction: Playback,
                outcome,
                ..
            },
        )
        | (
            AudioPcmFormat::Signed16Le,
            Reply::IntegerTransferred {
                direction: Playback,
                outcome,
                ..
            },
        )
        | (
            AudioPcmFormat::Signed32Le,
            Reply::Integer32Transferred {
                direction: Playback,
                outcome,
                ..
            },
        )
        | (
            AudioPcmFormat::Signed24Le,
            Reply::Padded24Transferred {
                direction: Playback,
                outcome,
                ..
            },
        )
        | (
            AudioPcmFormat::Signed24PackedLe,
            Reply::Packed24Transferred {
                direction: Playback,
                outcome,
                ..
            },
        ) => outcome,
        _ => return None,
    };
    match outcome {
        Ok(AudioPcmTransfer::Frames { frames, .. }) => Some(*frames),
        Err(
            AudioPcmError::TransferIndeterminate { .. }
            | AudioPcmError::MappingCommitIndeterminate { .. }
            | AudioPcmError::MalformedResponse,
        ) => None,
        _ => Some(0),
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Control-side service-to-device pump keeping each mixed block until its confirmed native prefix
/// is accepted; WouldBlock never pulls another block. Allocates and locks; not the realtime path.
pub struct DirectAudioServicePump {
    session: DirectAudioSession,
    mixer: crate::audio_service::AudioServiceMixer,
    source_buffer: Vec<f32>,
    buffer: Vec<f32>,
    routing: PcmMixer,
    routed: bool,
    sample_policy: DirectAudioSamplePolicy,
    channels: usize,
    consumed_frames: usize,
    pending: bool,
    mixing: crate::audio_service::AudioServiceMixReport,
}

#[derive(Debug)]
pub struct DirectAudioPumpStep {
    pub transfer: DirectAudioWrite,
    pub block_frames: usize,
    pub accepted_frames: usize,
    pub remaining_frames: usize,
    pub mixing: crate::audio_service::AudioServiceMixReport,
}

/// Both sample domains survive a consuming handoff, including a dequeued block whose routing
/// failed; consumed_frames counts native acceptance only. Release is a discard, not rollback.
pub struct DirectAudioServicePumpParts {
    pub session: DirectAudioSession,
    pub mixer: crate::audio_service::AudioServiceMixer,
    pub source_samples: Vec<f32>,
    pub output_samples: Vec<f32>,
    pub routing: PcmMixer,
    pub routed: bool,
    pub sample_policy: DirectAudioSamplePolicy,
    pub consumed_frames: usize,
    pub pending: bool,
    pub mixing: crate::audio_service::AudioServiceMixReport,
}

/// Replacement is a new-stream discontinuity: keep controls on the replacement or copy the retired
/// session's controls with a new ramp; ramp phase and native mixer settings do not migrate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DirectAudioPumpReplacementControls {
    KeepReplacement,
    CopySoftware { ramp_frames: u64 },
}

/// Failure preserves the pump and returns the replacement owner.
pub struct DirectAudioPumpReplacementError {
    pub replacement: DirectAudioSession,
    pub reason: DirectAudioError,
}

impl fmt::Debug for DirectAudioPumpReplacementError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DirectAudioPumpReplacementError")
            .field("replacement", &self.replacement.snapshot())
            .field("reason", &self.reason)
            .finish()
    }
}

impl fmt::Display for DirectAudioPumpReplacementError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.reason, formatter)
    }
}

impl Error for DirectAudioPumpReplacementError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.reason)
    }
}

fn check_session_usable(snapshot: &DirectAudioSnapshot) -> Result<(), DirectAudioError> {
    if snapshot.device_retired {
        return Err(DirectAudioError::DeviceRetired);
    }
    if snapshot.lost_transfer_outcome {
        return Err(DirectAudioError::LostTransferOutcome);
    }
    Ok(())
}

fn check_interleaved_playback(session: &DirectAudioSession) -> Result<(), DirectAudioError> {
    let configuration = session.inner.session.configuration();
    if configuration.info().endpoint.direction != AudioPcmDirection::Playback {
        return Err(DirectAudioError::WrongDirection);
    }
    let access = configuration.accepted().access;
    if !matches!(
        access,
        AudioPcmAccess::RwInterleaved | AudioPcmAccess::MmapInterleaved
    ) {
        return Err(DirectAudioError::InvalidAccess);
    }
    Ok(())
}

impl DirectAudioServicePump {
    pub fn new(
        session: DirectAudioSession,
        mixer: crate::audio_service::AudioServiceMixer,
        block_frames: usize,
    ) -> Result<Self, DirectAudioError> {
        let channels = mixer.format().mode.channels();
        let mut coefficients = vec![0.0; channels.len() * channels.len()];
        for index in 0..channels.len() {
            coefficients[index * channels.len() + index] = 1.0;
        }
        let routing = PcmRoutingMatrix::new(channels, channels, &coefficients)
            .map_err(DirectAudioError::Mixing)?;
        let policy = DirectAudioSamplePolicy::NativeFloat;
        Self::new_with_routing(
            session,
            mixer,
            block_frames,
            routing,
            PcmMixOutputPolicy::RejectClipping,
            policy,
        )
    }

    /// Matrix input must match the service slots and output the native order exactly; mapping side
    /// speakers to HDA rear-center needs explicit coefficients. Blocks survive short writes.
    pub fn new_with_routing(
        session: DirectAudioSession,
        mixer: crate::audio_service::AudioServiceMixer,
        block_frames: usize,
        routing: PcmRoutingMatrix,
        output_policy: PcmMixOutputPolicy,
        sample_policy: DirectAudioSamplePolicy,
    ) -> Result<Self, DirectAudioError> {
        let source = session.snapshot();
        check_session_usable(&source)?;
        check_interleaved_playback(&session)?;
        let config = session.inner.session.configuration().accepted().clone();
        let format = mixer.format();
        sample_policy.encoder(config.format, config.significant_bits)?;
        if config.rate != format.sample_rate
            || block_frames == 0
            || block_frames > config.buffer_frames
            || block_frames > crate::audio::MAX_PCM_FRAMES
        {
            return Err(DirectAudioError::InvalidMode);
        }
        let plan = service_routing_plan(
            routing,
            format.mode.channels(),
            &config.positions,
            output_policy,
        )?;
        let routing = PcmMixer::new(plan, block_frames).map_err(DirectAudioError::Mixing)?;
        Ok(Self {
            channels: config.channels,
            source_buffer: vec![0.0; block_frames * format.mode.channels().len()],
            buffer: vec![0.0; block_frames * config.channels],
            session,
            mixer,
            routing,
            routed: false,
            sample_policy,
            consumed_frames: 0,
            pending: false,
            mixing: crate::audio_service::AudioServiceMixReport::default(),
        })
    }

    pub fn session(&self) -> &DirectAudioSession {
        &self.session
    }

    pub fn pending_samples(&self) -> &[f32] {
        if self.pending && self.routed {
            &self.buffer[self.consumed_frames * self.channels..]
        } else {
            &[]
        }
    }

    pub fn pending_source_samples(&self) -> &[f32] {
        if self.pending {
            &self.source_buffer
        } else {
            &[]
        }
    }

    pub fn routing(&self) -> &PcmMixer {
        &self.routing
    }

    /// Replace an explicitly retired, quiescent source with known progress and return the retired
    /// session; needs fresh acquisition, map evidence and exact rate/slot order. No native write.
    pub fn replace_retired_session(
        &mut self,
        replacement: DirectAudioSession,
        sample_policy: DirectAudioSamplePolicy,
        controls: DirectAudioPumpReplacementControls,
    ) -> Result<DirectAudioSession, DirectAudioPumpReplacementError> {
        if let Err(reason) = self.prepare_replacement(&replacement, sample_policy, controls) {
            return Err(DirectAudioPumpReplacementError {
                replacement,
                reason,
            });
        }
        self.sample_policy = sample_policy;
        Ok(std::mem::replace(&mut self.session, replacement))
    }

    fn prepare_replacement(
        &self,
        replacement: &DirectAudioSession,
        sample_policy: DirectAudioSamplePolicy,
        controls: DirectAudioPumpReplacementControls,
    ) -> Result<(), DirectAudioError> {
        if Arc::ptr_eq(&self.session.inner, &replacement.inner) {
            return Err(DirectAudioError::SameBackend);
        }
        let source = self.session.snapshot();
        if !source.device_retired {
            return Err(DirectAudioError::SourceNotRetired);
        }
        if source.lost_transfer_outcome {
            return Err(DirectAudioError::LostTransferOutcome);
        }
        let status = self.session.inner.session.worker_status();
        if source.in_flight
            || status.outstanding != 0
            || status.queued != 0
            || status.running != 0
            || status.state == AudioPcmWorkerState::Starting
        {
            return Err(DirectAudioError::Busy);
        }
        let target = replacement.snapshot();
        check_interleaved_playback(replacement)?;
        if !matches!(&target.route, DirectAudioRouteEvidence::NativeMap { .. }) {
            return Err(DirectAudioError::MissingChannelMap);
        }
        let config = replacement.inner.session.configuration().accepted();
        if config.rate != self.mixer.format().sample_rate
            || !self.routing.plan().matches_output_map(&config.positions)
            || config.channels != self.channels
            || self.buffer.len() / self.channels > config.buffer_frames
        {
            return Err(DirectAudioError::InvalidMode);
        }
        sample_policy.encoder(config.format, config.significant_bits)?;
        let copied = match controls {
            DirectAudioPumpReplacementControls::KeepReplacement => None,
            DirectAudioPumpReplacementControls::CopySoftware { ramp_frames } => {
                if ramp_frames > crate::audio_process::MAX_PCM_RAMP_FRAMES {
                    return Err(DirectAudioError::InvalidControls);
                }
                Some((source.controls.plan(&config.positions)?, ramp_frames))
            }
        };
        replacement.current_activity()?;
        require_idle(&replacement.inner)?;
        if let Some((plan, ramp_frames)) = copied {
            let mut state = lock(&replacement.inner.state);
            state
                .ramp
                .retarget(plan, ramp_frames)
                .map_err(|_| DirectAudioError::InvalidControls)?;
            state.controls = source.controls;
        }
        Ok(())
    }

    /// Replace routing before any frame of the current block is accepted; a failed routing block is
    /// retried from its retained source. Partial native acceptance refuses replacement.
    pub fn replace_routing(
        &mut self,
        routing: PcmRoutingMatrix,
        output_policy: PcmMixOutputPolicy,
    ) -> Result<PcmMixingPlan, DirectAudioError> {
        if self.pending && self.consumed_frames != 0 {
            return Err(DirectAudioError::Busy);
        }
        let input = self.mixer.format().mode.channels();
        let plan = service_routing_plan(
            routing,
            input,
            self.routing.plan().output_channels(),
            output_policy,
        )?;
        let previous = self
            .routing
            .replace_plan(plan)
            .map_err(|error| DirectAudioError::Mixing(error.reason))?;
        self.routed = false;
        Ok(previous)
    }

    pub async fn step(&mut self) -> Result<DirectAudioPumpStep, DirectAudioError> {
        let source = self.session.snapshot();
        check_session_usable(&source)?;
        if source.in_flight {
            return Err(DirectAudioError::Busy);
        }
        if !self.pending {
            self.mixing = self
                .mixer
                .render_into(&mut self.source_buffer)
                .map_err(DirectAudioError::Service)?;
            self.consumed_frames = 0;
            self.pending = true;
            self.routed = false;
        }
        let block_frames = self.buffer.len() / self.channels;
        if !self.routed {
            let input = PcmMixInput {
                channels: self.mixer.format().mode.channels(),
                samples: &self.source_buffer,
            };
            let report = self
                .routing
                .process_into(&[input], block_frames, &mut self.buffer);
            report.map_err(DirectAudioError::Mixing)?;
            self.routed = true;
        }
        let owned = self.pending_samples().to_vec();
        let transfer = self
            .session
            .write_processed_encoded(owned, self.sample_policy)
            .await?;
        let format = self.session.inner.session.configuration().accepted().format;
        let accepted = match &transfer.result {
            Ok(result) => processed_confirmed_frames(&result.reply, format).unwrap_or(0),
            Err(_) => 0,
        };
        self.consumed_frames += accepted;
        let remaining = block_frames
            .checked_sub(self.consumed_frames)
            .ok_or(DirectAudioError::LostTransferOutcome)?;
        if remaining == 0 {
            self.pending = false;
        }
        Ok(DirectAudioPumpStep {
            transfer,
            accepted_frames: accepted,
            block_frames,
            remaining_frames: remaining,
            mixing: self.mixing,
        })
    }

    pub fn into_parts(self) -> DirectAudioServicePumpParts {
        DirectAudioServicePumpParts {
            session: self.session,
            mixer: self.mixer,
            source_samples: self.source_buffer,
            output_samples: self.buffer,
            routing: self.routing,
            routed: self.routed,
            sample_policy: self.sample_policy,
            consumed_frames: self.consumed_frames,
            pending: self.pending,
            mixing: self.mixing,
        }
    }
}

fn service_routing_plan(
    routing: PcmRoutingMatrix,
    input: &[ChannelPosition],
    output: &[ChannelPosition],
    policy: PcmMixOutputPolicy,
) -> Result<PcmMixingPlan, DirectAudioError> {
    use crate::audio_process::PcmMixingError;
    if policy == PcmMixOutputPolicy::PreserveFinite {
        return Err(DirectAudioError::InvalidMixOutputPolicy);
    }
    if !routing.matches_input_map(input) {
        return Err(DirectAudioError::Mixing(PcmMixingError::InputMapMismatch {
            stream: 0,
        }));
    }
    if !routing.matches_output_map(output) {
        return Err(DirectAudioError::Mixing(PcmMixingError::OutputMapMismatch));
    }
    let sources = [PcmMixSourcePlan {
        routing,
        gain: Volume::FULL,
    }];
    PcmMixingPlan::new(output, &sources, Volume::FULL, policy).map_err(DirectAudioError::Mixing)
}

pub enum AudioBackendResource {
    Virtual(crate::audio::VirtualMixer),
    Pulse {
        adapter: pulse::PulseAudioAdapter,
        snapshot: pulse::PulseSnapshot,
    },
    Direct(DirectAudioSession),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioBackendKind {
    Virtual,
    Pulse,
    Direct,
}

impl AudioBackendResource {
    pub fn kind(&self) -> AudioBackendKind {
        match self {
            Self::Virtual(_) => AudioBackendKind::Virtual,
            Self::Pulse { .. } => AudioBackendKind::Pulse,
            Self::Direct(_) => AudioBackendKind::Direct,
        }
    }

    fn request_retirement(&self) {
        match self {
            Self::Direct(session) => session.retire(),
            Self::Pulse { adapter, .. } => adapter.request_shutdown(),
            Self::Virtual(_) => {}
        }
    }
}

/// Switchboard generation; it advances on every commit so late faults cannot reach a successor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioBackendRevision(u64);

pub struct PreparedAudioBackend {
    expected: AudioBackendRevision,
    target: AudioBackendResource,
    migration: Option<PreparedAudioMigration>,
}

impl PreparedAudioBackend {
    pub fn target(&self) -> &AudioBackendResource {
        &self.target
    }

    /// Refresh a prepared direct target without changing the active backend; an existing
    /// migration is checked again at commit.
    pub fn requalify_direct_activity(
        &self,
    ) -> Result<DirectAudioFuture<DirectAudioSnapshot>, DirectAudioError> {
        match &self.target {
            AudioBackendResource::Direct(session) => Ok(session.requalify_activity()),
            _ => Err(DirectAudioError::NotDirectBackend),
        }
    }

    pub fn is_migrated(&self) -> bool {
        self.migration.is_some()
    }

    /// Remove migration guards before an explicit refresh/remigration. Applied target
    /// controls remain applied.
    pub fn clear_migration(&mut self) {
        self.migration = None;
    }

    pub fn into_target(self) -> AudioBackendResource {
        self.target
    }
}

/// Both endpoints are explicitly selected by the caller. Pairing these tokens
/// asserts an intended migration destination, never equal physical hardware.
#[derive(Clone, Debug)]
pub enum AudioBackendMigrationEndpoint {
    Virtual(crate::audio::AudioSelection),
    Pulse(pulse::PulseEndpointId),
    Direct(DirectAudioSnapshot),
}

#[derive(Clone, Debug)]
pub struct AudioBackendMigrationMapping {
    pub source: AudioBackendMigrationEndpoint,
    pub target: AudioBackendMigrationEndpoint,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioBackendGainPolicy {
    PreserveControls,
    EffectiveGains,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioBackendRouteConsent {
    RequireObserved,
    AllowCallerDeclared,
}

/// EffectiveGains folds master gain/mute into channel controls; PreserveControls refuses
/// unavailable semantics. max_linear_error bounds PulseAudio quantization.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AudioBackendMigrationOptions {
    pub gain_policy: AudioBackendGainPolicy,
    pub route_consent: AudioBackendRouteConsent,
    pub max_linear_error: f32,
    pub ramp_frames: u64,
}

#[derive(Debug)]
pub enum AudioBackendMigrationError {
    Direct(DirectAudioError),
    Pulse(pulse::PulseError),
    Virtual(crate::audio::AudioError),
    WrongEndpoint,
    WrongDirection,
    LayoutMismatch,
    RouteUnobserved,
    UnsupportedDecomposition,
    AmplificationUnsupported,
    InvalidTolerance,
    ReadbackMismatch,
    StaleSource,
    StaleTarget,
    AlreadyMigrated,
}

impl fmt::Display for AudioBackendMigrationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "audio backend migration: {self:?}")
    }
}

impl Error for AudioBackendMigrationError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Direct(source) => Some(source),
            Self::Pulse(source) => Some(source),
            _ => None,
        }
    }
}

pub struct AudioBackendMigrationFailure {
    pub prepared: PreparedAudioBackend,
    pub reason: AudioBackendMigrationError,
}

type BackendMigrationOperation = dyn Future<Output = Result<PreparedAudioBackend, AudioBackendMigrationFailure>>
    + Send
    + 'static;

/// Dropping an in-progress migration releases its observations and target owner but does not undo
/// dispatched changes. Failed preparation returns the target; external writers can race.
pub struct AudioBackendMigrationFuture {
    operation: Option<Pin<Box<BackendMigrationOperation>>>,
}

impl Future for AudioBackendMigrationFuture {
    type Output = Result<PreparedAudioBackend, AudioBackendMigrationFailure>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let operation = this
            .operation
            .as_mut()
            .expect("completed migration must not be polled again");
        let result = operation.as_mut().poll(context);
        if result.is_ready() {
            this.operation = None;
        }
        result
    }
}

enum MigrationResourceView {
    Virtual(crate::audio::AudioSnapshot),
    Pulse {
        adapter: pulse::PulseAudioAdapter,
        session: pulse::PulseServerSession,
    },
    Direct(DirectAudioSession),
}

enum MigrationGuard {
    Virtual(crate::audio::AudioSnapshot),
    Pulse {
        adapter: pulse::PulseAudioAdapter,
        session: pulse::PulseServerSession,
        revision: u64,
    },
    Direct {
        session: DirectAudioSession,
        snapshot: DirectAudioSnapshot,
    },
}

struct MigrationCapture {
    controls: DirectAudioControls,
    positions: Vec<ChannelPosition>,
    guard: MigrationGuard,
}

struct PreparedAudioMigration {
    source: MigrationGuard,
    target: MigrationGuard,
    expected_health: AudioBackendHealth,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioBackendFault {
    DirectDeviceRetired,
    DirectWorkerClosed,
    TransferOutcomeLost,
    PulseAdmissionClosed,
    PulseServerChanged,
    ExternalFailure,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioBackendHealth {
    Ready,
    Faulted {
        revision: AudioBackendRevision,
        reason: AudioBackendFault,
    },
}

/// Preparation retains the old owner; commit is a local ownership swap and old native calls may
/// still finish. Starts no playback, stops no server; a busy target refuses preparation.
pub struct AudioBackendSwitchboard {
    revision: AudioBackendRevision,
    active: AudioBackendResource,
    health: AudioBackendHealth,
}

pub struct AudioBackendDirectPreparationError {
    pub session: DirectAudioSession,
    pub reason: DirectAudioError,
}

pub struct AudioBackendCommitError {
    pub prepared: PreparedAudioBackend,
    pub reason: DirectAudioError,
}

fn pulse_available(
    adapter: &pulse::PulseAudioAdapter,
    snapshot: &pulse::PulseSnapshot,
) -> Option<AudioBackendFault> {
    if !matches!(
        adapter.status().state,
        pulse::PulseWorkerState::Dormant | pulse::PulseWorkerState::Running
    ) {
        Some(AudioBackendFault::PulseAdmissionClosed)
    } else if !adapter.session_is_current(&snapshot.server_session) {
        Some(AudioBackendFault::PulseServerChanged)
    } else {
        None
    }
}

impl AudioBackendSwitchboard {
    pub fn new(active: AudioBackendResource) -> Self {
        Self {
            revision: AudioBackendRevision(0),
            active,
            health: AudioBackendHealth::Ready,
        }
    }

    pub const fn revision(&self) -> AudioBackendRevision {
        self.revision
    }

    pub fn active(&self) -> &AudioBackendResource {
        &self.active
    }

    /// Only the current backend generation can publish a failure; late replies from retired owners
    /// cannot fault a replacement. Recovery uses prepare/commit.
    pub fn report_fault(
        &mut self,
        revision: AudioBackendRevision,
        reason: AudioBackendFault,
    ) -> Result<AudioBackendHealth, DirectAudioError> {
        if revision != self.revision {
            return Err(DirectAudioError::StaleSnapshot);
        }
        self.health = AudioBackendHealth::Faulted { revision, reason };
        Ok(self.health)
    }

    pub fn health(&self) -> AudioBackendHealth {
        self.health
    }

    pub fn refresh_health(&mut self) -> AudioBackendHealth {
        let fault = match &self.active {
            AudioBackendResource::Direct(session) => {
                let snapshot = session.snapshot();
                if snapshot.device_retired {
                    Some(AudioBackendFault::DirectDeviceRetired)
                } else if snapshot.lost_transfer_outcome {
                    Some(AudioBackendFault::TransferOutcomeLost)
                } else if session.inner.session.worker_status().state != AudioPcmWorkerState::Ready
                {
                    Some(AudioBackendFault::DirectWorkerClosed)
                } else {
                    None
                }
            }
            AudioBackendResource::Pulse { adapter, snapshot } => pulse_available(adapter, snapshot),
            AudioBackendResource::Virtual(_) => None,
        };
        if let Some(reason) = fault {
            self.health = AudioBackendHealth::Faulted {
                revision: self.revision,
                reason,
            };
        }
        self.health
    }

    fn prepared(&self, target: AudioBackendResource) -> PreparedAudioBackend {
        PreparedAudioBackend {
            expected: self.revision,
            target,
            migration: None,
        }
    }

    pub fn prepare_virtual(
        &self,
        cards: Vec<crate::audio::AudioCard>,
    ) -> Result<PreparedAudioBackend, crate::audio::AudioError> {
        Ok(self.prepared(AudioBackendResource::Virtual(
            crate::audio::VirtualMixer::new(cards)?,
        )))
    }

    pub fn prepare_pulse(
        &self,
        adapter: pulse::PulseAudioAdapter,
    ) -> DirectAudioFuture<PreparedAudioBackend> {
        let expected = self.revision;
        let same_owner = matches!(&self.active, AudioBackendResource::Pulse { adapter: current, .. }
            if current.same_owner(&adapter));
        DirectAudioFuture::new(async move {
            if same_owner {
                return Err(DirectAudioError::SameBackend);
            }
            let snapshot = adapter
                .discover_async()
                .map_err(DirectAudioError::Pulse)?
                .await
                .map_err(DirectAudioError::Pulse)?;
            let target = AudioBackendResource::Pulse { adapter, snapshot };
            Ok(PreparedAudioBackend {
                expected,
                target,
                migration: None,
            })
        })
    }

    pub fn prepare_direct_selection(
        &self,
        inventory: &AudioInventory,
        selection: DirectAudioModeSelection,
    ) -> Result<DirectAudioFuture<PreparedAudioBackend>, DirectAudioError> {
        self.prepare_direct(inventory, selection.request, selection.binding)
    }

    /// Open with the default activity checks; the session becomes the prepared target.
    pub fn prepare_direct(
        &self,
        inventory: &AudioInventory,
        request: DirectAudioOpenRequest,
        binding: Option<DirectAudioRouteBinding>,
    ) -> Result<DirectAudioFuture<PreparedAudioBackend>, DirectAudioError> {
        let expected = self.revision;
        let opening = DirectAudioSession::open_non_disruptive(inventory, request, binding)?;
        Ok(DirectAudioFuture::new(async move {
            let target = AudioBackendResource::Direct(opening.await?);
            Ok(PreparedAudioBackend {
                expected,
                target,
                migration: None,
            })
        }))
    }

    pub fn prepare_direct_session(
        &self,
        session: DirectAudioSession,
    ) -> Result<PreparedAudioBackend, AudioBackendDirectPreparationError> {
        let snapshot = session.snapshot();
        let reason = if matches!(&self.active, AudioBackendResource::Direct(current)
            if Arc::ptr_eq(&current.inner, &session.inner))
        {
            Some(DirectAudioError::SameBackend)
        } else if let Err(reason) = check_session_usable(&snapshot) {
            Some(reason)
        } else if snapshot.in_flight {
            Some(DirectAudioError::Busy)
        } else {
            session.current_activity().err()
        };
        if let Some(reason) = reason {
            return Err(AudioBackendDirectPreparationError { session, reason });
        }
        Ok(self.prepared(AudioBackendResource::Direct(session)))
    }

    pub fn migrate_prepared(
        &self,
        mut prepared: PreparedAudioBackend,
        mapping: AudioBackendMigrationMapping,
        options: AudioBackendMigrationOptions,
    ) -> AudioBackendMigrationFuture {
        let expected = self.revision;
        let expected_health = self.health;
        let source = migration_view(&self.active);
        let same_owner = backend_same_owner(&self.active, &prepared.target);
        AudioBackendMigrationFuture {
            operation: Some(Box::pin(async move {
                let result = migrate(
                    &mut prepared,
                    expected,
                    same_owner,
                    &source,
                    mapping,
                    options,
                )
                .await;
                match result {
                    Ok((source, target)) => {
                        prepared.migration = Some(PreparedAudioMigration {
                            source,
                            target,
                            expected_health,
                        });
                        Ok(prepared)
                    }
                    Err(reason) => Err(AudioBackendMigrationFailure { prepared, reason }),
                }
            })),
        }
    }

    pub fn commit(
        &mut self,
        prepared: PreparedAudioBackend,
    ) -> Result<AudioBackendResource, AudioBackendCommitError> {
        if let Err(reason) = self.check_commit(&prepared) {
            return Err(AudioBackendCommitError { prepared, reason });
        }
        let retired = std::mem::replace(&mut self.active, prepared.target);
        self.revision.0 += 1;
        self.health = AudioBackendHealth::Ready;
        retired.request_retirement();
        Ok(retired)
    }

    fn check_commit(&self, prepared: &PreparedAudioBackend) -> Result<(), DirectAudioError> {
        if prepared.expected != self.revision {
            return Err(DirectAudioError::StaleSnapshot);
        }
        if let Some(migration) = &prepared.migration {
            if migration.expected_health != self.health
                || !migration_guard_matches(&migration.source, &self.active)
                || !migration_guard_matches(&migration.target, &prepared.target)
            {
                return Err(DirectAudioError::StaleSnapshot);
            }
            if let MigrationGuard::Direct { session, .. } = &migration.source {
                require_idle(&session.inner)?;
            }
        }
        if backend_same_owner(&self.active, &prepared.target) {
            return Err(DirectAudioError::SameBackend);
        }
        match &prepared.target {
            AudioBackendResource::Direct(session) => {
                session.current_activity()?;
                require_idle(&session.inner)
            }
            AudioBackendResource::Pulse { adapter, snapshot } => {
                match pulse_available(adapter, snapshot) {
                    Some(_) => Err(DirectAudioError::BackendClosed),
                    None => Ok(()),
                }
            }
            AudioBackendResource::Virtual(_) => Ok(()),
        }
    }
}

/// Captures source and target controls, applies the converted controls to the target and
/// verifies readback; the returned guards are checked again at commit.
async fn migrate(
    prepared: &mut PreparedAudioBackend,
    expected: AudioBackendRevision,
    same_owner: bool,
    source: &MigrationResourceView,
    mapping: AudioBackendMigrationMapping,
    options: AudioBackendMigrationOptions,
) -> Result<(MigrationGuard, MigrationGuard), AudioBackendMigrationError> {
    if prepared.expected != expected {
        return Err(AudioBackendMigrationError::StaleSource);
    }
    if prepared.migration.is_some() {
        return Err(AudioBackendMigrationError::AlreadyMigrated);
    }
    if same_owner || migration_same_pulse_endpoint(&mapping) {
        return Err(AudioBackendMigrationError::Direct(
            DirectAudioError::SameBackend,
        ));
    }
    if !options.max_linear_error.is_finite() || !(0.0..=1.0).contains(&options.max_linear_error) {
        return Err(AudioBackendMigrationError::InvalidTolerance);
    }
    let consent = options.route_consent;
    let source_capture = capture_migration(source, &mapping.source, consent).await?;
    if let (
        AudioBackendResource::Virtual(target),
        AudioBackendMigrationEndpoint::Virtual(selection),
    ) = (&mut prepared.target, &mapping.target)
    {
        crate::audio::AudioBackend::apply(target, crate::audio::AudioCommand::Select(*selection))
            .map_err(AudioBackendMigrationError::Virtual)?;
    }
    let target_capture =
        capture_migration(&migration_view(&prepared.target), &mapping.target, consent).await?;
    if source_capture.positions.len() != target_capture.positions.len()
        || source_capture
            .positions
            .iter()
            .any(|position| !target_capture.positions.contains(position))
    {
        return Err(AudioBackendMigrationError::LayoutMismatch);
    }
    let controls = migration_controls(
        &source_capture.controls,
        prepared.target.kind(),
        options.gain_policy,
    )?;
    apply_migration(
        &mut prepared.target,
        &target_capture,
        &mapping.target,
        &controls,
        options.ramp_frames,
    )
    .await?;
    let target_view = migration_view(&prepared.target);
    let final_endpoint = match &target_view {
        MigrationResourceView::Direct(session) => {
            AudioBackendMigrationEndpoint::Direct(session.snapshot())
        }
        _ => mapping.target,
    };
    let after = capture_migration(&target_view, &final_endpoint, consent).await?;
    if !migration_controls_match(&controls, &after.controls, options.max_linear_error) {
        return Err(AudioBackendMigrationError::ReadbackMismatch);
    }
    if !migration_guard_current(&source_capture.guard) {
        return Err(AudioBackendMigrationError::StaleSource);
    }
    if !migration_guard_current(&after.guard) {
        return Err(AudioBackendMigrationError::StaleTarget);
    }
    Ok((source_capture.guard, after.guard))
}

fn migration_view(resource: &AudioBackendResource) -> MigrationResourceView {
    match resource {
        AudioBackendResource::Virtual(mixer) => {
            MigrationResourceView::Virtual(crate::audio::AudioBackend::snapshot(mixer))
        }
        AudioBackendResource::Pulse { adapter, snapshot } => MigrationResourceView::Pulse {
            adapter: adapter.clone(),
            session: snapshot.server_session.clone(),
        },
        AudioBackendResource::Direct(session) => MigrationResourceView::Direct(session.clone()),
    }
}

fn backend_same_owner(first: &AudioBackendResource, second: &AudioBackendResource) -> bool {
    match (first, second) {
        (
            AudioBackendResource::Pulse { adapter: first, .. },
            AudioBackendResource::Pulse {
                adapter: second, ..
            },
        ) => first.same_owner(second),
        (AudioBackendResource::Direct(first), AudioBackendResource::Direct(second)) => {
            Arc::ptr_eq(&first.inner, &second.inner)
        }
        _ => false,
    }
}

fn migration_same_pulse_endpoint(mapping: &AudioBackendMigrationMapping) -> bool {
    match (&mapping.source, &mapping.target) {
        (
            AudioBackendMigrationEndpoint::Pulse(first),
            AudioBackendMigrationEndpoint::Pulse(second),
        ) => {
            first.server_session().identity() == second.server_session().identity()
                && first.direction() == second.direction()
                && first.index() == second.index()
                && first.name() == second.name()
        }
        _ => false,
    }
}

/// The session is idle and usable with the same controls and native session revision.
fn direct_migration_snapshot_matches(
    current: &DirectAudioSnapshot,
    expected: &DirectAudioSnapshot,
) -> bool {
    !current.in_flight
        && !current.device_retired
        && !current.lost_transfer_outcome
        && current.controls == expected.controls
}

fn migration_guard_current(guard: &MigrationGuard) -> bool {
    match guard {
        MigrationGuard::Virtual(_) => true,
        MigrationGuard::Pulse {
            adapter,
            session,
            revision,
        } => {
            adapter.session_is_current(session)
                && adapter.control_is_idle()
                && adapter.control_revision() == *revision
        }
        MigrationGuard::Direct { session, snapshot } => {
            direct_migration_snapshot_matches(&session.snapshot(), snapshot)
        }
    }
}

fn migration_guard_matches(guard: &MigrationGuard, resource: &AudioBackendResource) -> bool {
    migration_guard_current(guard)
        && match (guard, resource) {
            (MigrationGuard::Virtual(expected), AudioBackendResource::Virtual(mixer)) => {
                crate::audio::AudioBackend::snapshot(mixer) == *expected
            }
            (
                MigrationGuard::Pulse {
                    adapter: expected,
                    session,
                    ..
                },
                AudioBackendResource::Pulse { adapter, snapshot },
            ) => expected.same_owner(adapter) && session == &snapshot.server_session,
            (
                MigrationGuard::Direct {
                    session: expected, ..
                },
                AudioBackendResource::Direct(session),
            ) => Arc::ptr_eq(&expected.inner, &session.inner),
            _ => false,
        }
}

async fn capture_migration(
    resource: &MigrationResourceView,
    endpoint: &AudioBackendMigrationEndpoint,
    consent: AudioBackendRouteConsent,
) -> Result<MigrationCapture, AudioBackendMigrationError> {
    match (resource, endpoint) {
        (
            MigrationResourceView::Virtual(snapshot),
            AudioBackendMigrationEndpoint::Virtual(selection),
        ) => {
            if snapshot.selection != Some(*selection) {
                return Err(AudioBackendMigrationError::WrongEndpoint);
            }
            let positions = selection.mode.channels().to_vec();
            let controls = DirectAudioControls {
                master_volume: snapshot.global_volume,
                master_muted: false,
                channels: snapshot.channels.clone(),
            };
            controls
                .plan(&positions)
                .map_err(AudioBackendMigrationError::Direct)?;
            Ok(MigrationCapture {
                controls,
                positions,
                guard: MigrationGuard::Virtual(snapshot.clone()),
            })
        }
        (
            MigrationResourceView::Pulse { adapter, session },
            AudioBackendMigrationEndpoint::Pulse(endpoint),
        ) => capture_pulse(adapter, session, endpoint).await,
        (
            MigrationResourceView::Direct(session),
            AudioBackendMigrationEndpoint::Direct(expected),
        ) => capture_direct(session, expected, consent).await,
        _ => Err(AudioBackendMigrationError::WrongEndpoint),
    }
}

async fn capture_pulse(
    adapter: &pulse::PulseAudioAdapter,
    session: &pulse::PulseServerSession,
    endpoint: &pulse::PulseEndpointId,
) -> Result<MigrationCapture, AudioBackendMigrationError> {
    use AudioBackendMigrationError::Pulse;
    if endpoint.direction() != pulse::PulseEndpointDirection::Playback {
        return Err(AudioBackendMigrationError::WrongDirection);
    }
    if endpoint.server_session() != session || !adapter.session_is_current(session) {
        return Err(Pulse(pulse::PulseError::ServerSessionInvalidated));
    }
    if !adapter.control_is_idle() {
        return Err(AudioBackendMigrationError::Direct(DirectAudioError::Busy));
    }
    let revision = adapter.control_revision();
    let observed = adapter
        .observe_endpoint_async(endpoint)
        .map_err(Pulse)?
        .await
        .map_err(Pulse)?;
    if adapter.control_revision() != revision || !adapter.control_is_idle() {
        return Err(AudioBackendMigrationError::StaleSource);
    }
    let mut positions = Vec::new();
    let mut channels = Vec::new();
    for channel in &observed.channels {
        let position = channel
            .position
            .ok_or(AudioBackendMigrationError::LayoutMismatch)?;
        positions.push(position);
        let restore = observed
            .software_mutes
            .iter()
            .find(|saved| saved.channel_name == channel.name);
        let raw = restore.map_or(channel.raw_volume, |saved| saved.restore_raw_volume);
        channels.push(ChannelControl {
            position,
            volume: migration_pulse_raw(raw)?,
            muted: restore.is_some(),
        });
    }
    AudioPolicyRecord::mode_for_positions(&positions)
        .map_err(|_| AudioBackendMigrationError::LayoutMismatch)?;
    let controls = DirectAudioControls {
        master_volume: Volume::FULL,
        master_muted: observed.muted,
        channels,
    };
    let guard = MigrationGuard::Pulse {
        adapter: adapter.clone(),
        session: session.clone(),
        revision,
    };
    Ok(MigrationCapture {
        controls,
        positions,
        guard,
    })
}

async fn capture_direct(
    session: &DirectAudioSession,
    expected: &DirectAudioSnapshot,
    consent: AudioBackendRouteConsent,
) -> Result<MigrationCapture, AudioBackendMigrationError> {
    use AudioBackendMigrationError::Direct;
    let before = session.snapshot();
    if !direct_migration_snapshot_matches(&before, expected) {
        return Err(AudioBackendMigrationError::StaleSource);
    }
    if session
        .inner
        .session
        .configuration()
        .info()
        .endpoint
        .direction
        != AudioPcmDirection::Playback
    {
        return Err(AudioBackendMigrationError::WrongDirection);
    }
    let after = match &before.route {
        DirectAudioRouteEvidence::NativeMap { .. } => {
            let guard = DirectGuard::acquire(session.inner.clone()).map_err(Direct)?;
            let binding = session.inner.route_binding.as_ref();
            let outcome = qualify_route(
                &session.inner.session,
                DirectAudioMapPolicy::RequireNativeReadback,
                binding,
            )
            .await;
            retire_direct_on_error(&session.inner, &outcome);
            let mut after = guard.finish();
            after.route = outcome.map_err(Direct)?;
            after
        }
        DirectAudioRouteEvidence::CallerDeclared
            if consent == AudioBackendRouteConsent::AllowCallerDeclared =>
        {
            before.clone()
        }
        DirectAudioRouteEvidence::CallerDeclared => {
            return Err(AudioBackendMigrationError::RouteUnobserved);
        }
    };
    if !direct_migration_snapshot_matches(&session.snapshot(), &after) {
        return Err(AudioBackendMigrationError::StaleSource);
    }
    let positions = session.inner.session.declared_positions().to_vec();
    after.controls.plan(&positions).map_err(Direct)?;
    let controls = after.controls.clone();
    Ok(MigrationCapture {
        controls,
        positions,
        guard: MigrationGuard::Direct {
            session: session.clone(),
            snapshot: after,
        },
    })
}

fn migration_pulse_raw(raw: u32) -> Result<Volume, AudioBackendMigrationError> {
    if raw > pulse::PULSE_NORMAL_VOLUME {
        return Err(AudioBackendMigrationError::AmplificationUnsupported);
    }
    let normalized = f64::from(raw) / f64::from(pulse::PULSE_NORMAL_VOLUME);
    Volume::new((normalized * normalized * normalized) as f32)
        .map_err(AudioBackendMigrationError::Virtual)
}

fn migration_controls(
    source: &DirectAudioControls,
    target: AudioBackendKind,
    policy: AudioBackendGainPolicy,
) -> Result<DirectAudioControls, AudioBackendMigrationError> {
    if policy == AudioBackendGainPolicy::PreserveControls {
        if target == AudioBackendKind::Virtual && source.master_muted
            || target == AudioBackendKind::Pulse && source.master_volume != Volume::FULL
        {
            return Err(AudioBackendMigrationError::UnsupportedDecomposition);
        }
        return Ok(source.clone());
    }
    let channels = source
        .channels
        .iter()
        .map(|channel| {
            let gain = f64::from(source.master_volume.value()) * f64::from(channel.volume.value());
            Ok(ChannelControl {
                position: channel.position,
                volume: Volume::new(gain as f32).map_err(AudioBackendMigrationError::Virtual)?,
                muted: source.master_muted || channel.muted,
            })
        })
        .collect::<Result<Vec<_>, AudioBackendMigrationError>>()?;
    Ok(DirectAudioControls {
        master_volume: Volume::FULL,
        master_muted: false,
        channels,
    })
}

fn migration_controls_match(
    expected: &DirectAudioControls,
    actual: &DirectAudioControls,
    tolerance: f32,
) -> bool {
    expected.master_muted == actual.master_muted
        && (expected.master_volume.value() - actual.master_volume.value()).abs() <= tolerance
        && expected.channels.len() == actual.channels.len()
        && expected.channels.iter().all(|expected| {
            actual
                .channels
                .iter()
                .find(|actual| actual.position == expected.position)
                .is_some_and(|actual| {
                    actual.muted == expected.muted
                        && (actual.volume.value() - expected.volume.value()).abs() <= tolerance
                })
        })
}

async fn migration_pulse_apply(
    adapter: &pulse::PulseAudioAdapter,
    endpoint: &pulse::PulseEndpointId,
    command: pulse::PulseEndpointCommand,
) -> Result<(), AudioBackendMigrationError> {
    use AudioBackendMigrationError::Pulse;
    adapter
        .apply_endpoint_async(endpoint, &command)
        .map_err(Pulse)?
        .await
        .map_err(Pulse)
}

async fn apply_migration(
    resource: &mut AudioBackendResource,
    captured: &MigrationCapture,
    endpoint: &AudioBackendMigrationEndpoint,
    controls: &DirectAudioControls,
    ramp_frames: u64,
) -> Result<(), AudioBackendMigrationError> {
    if !migration_guard_current(&captured.guard) {
        return Err(AudioBackendMigrationError::StaleTarget);
    }
    match (resource, endpoint) {
        (AudioBackendResource::Virtual(mixer), AudioBackendMigrationEndpoint::Virtual(_)) => {
            use crate::audio::AudioCommand;
            let mut commands = vec![AudioCommand::SetGlobalVolume(controls.master_volume)];
            for channel in &controls.channels {
                let (position, volume, muted) = (channel.position, channel.volume, channel.muted);
                commands.push(AudioCommand::SetChannelVolume {
                    channel: position,
                    volume,
                });
                commands.push(AudioCommand::SetChannelMuted {
                    channel: position,
                    muted,
                });
            }
            for command in commands {
                crate::audio::AudioBackend::apply(mixer, command)
                    .map_err(AudioBackendMigrationError::Virtual)?;
            }
            Ok(())
        }
        (
            AudioBackendResource::Pulse { adapter, .. },
            AudioBackendMigrationEndpoint::Pulse(endpoint),
        ) => {
            use pulse::PulseEndpointCommand as Command;
            for channel in &controls.channels {
                let volume = linear_gain_to_pulse(channel.volume)
                    .map_err(AudioBackendMigrationError::Pulse)?;
                let position = channel.position;
                migration_pulse_apply(
                    adapter,
                    endpoint,
                    Command::SetChannelVolume {
                        channel: position,
                        volume,
                    },
                )
                .await?;
                let muted = channel.muted;
                migration_pulse_apply(
                    adapter,
                    endpoint,
                    Command::SetChannelMuted {
                        channel: position,
                        muted,
                    },
                )
                .await?;
            }
            migration_pulse_apply(adapter, endpoint, Command::SetMuted(controls.master_muted)).await
        }
        (AudioBackendResource::Direct(session), AudioBackendMigrationEndpoint::Direct(_)) => {
            session
                .set_controls(controls.clone(), ramp_frames)
                .map_err(AudioBackendMigrationError::Direct)?;
            Ok(())
        }
        _ => Err(AudioBackendMigrationError::WrongEndpoint),
    }
}

/// PulseAudio v17.0 software volume uses a cubic amplitude mapping; hardware curves may differ. See
/// https://github.com/pulseaudio/pulseaudio/blob/v17.0/src/pulse/volume.c.
pub fn linear_gain_to_pulse(
    volume: Volume,
) -> Result<pulse::PulseVolumePercent, pulse::PulseError> {
    pulse::PulseVolumePercent::new(
        f64::from(volume.value()).cbrt() * pulse::MAX_PULSE_VOLUME_PERCENT,
    )
}

pub fn pulse_to_linear_gain(volume: pulse::PulseVolumePercent) -> Volume {
    let normalized = volume.value() / pulse::MAX_PULSE_VOLUME_PERCENT;
    Volume::new((normalized * normalized * normalized) as f32)
        .expect("bounded PulseAudio software volume converts to a unit gain")
}
