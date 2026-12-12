//! Module: hex_toolkit::audio_route_plan
//! Purpose: Prepare explicit route changes and retain ordered native outcomes.
//! Created: 2026-10-05
//! Architecture: A pure ordered plan hands existing session/route/mixer payloads to an
//! executor and checks each returned outcome against the recipe; it performs no native
//! operations or rollback. Local release, native close and hardware quiescence remain
//! distinct facts.
use crate::audio::SoundMode;
use crate::audio_channel_map::AudioChannelMapPosition;
use crate::audio_device::{
    AudioControlCurrentChannelMap, AudioControlId, AudioControlInfo, AudioControlInterface,
    AudioControlType, AudioControlValues, AudioDeviceCard, MAX_AUDIO_CONTROL_VALUES,
};
use crate::audio_pcm::{AudioPcmAccess, AudioPcmEndpoint, AudioPcmRequest};
use crate::audio_pcm_worker::{AudioPcmWorkerError, AudioPcmWorkerReply, AudioPcmWorkerRequest};
use crate::audio_session::{
    AudioSession, AudioSessionError, AudioSessionPcmFailure, AudioSessionProposal,
};
use crate::identity::OwnerId;
use crate::native_mixer::{
    NativeMixerApplyReport, NativeMixerBinding, NativeMixerControlRole, NativeMixerError,
    NativeMixerGain, NativeMixerUpdate,
};
use crate::native_routes::{
    NativeRouteBinding, NativeRouteError, NativeRouteFailure, NativeRouteSelection,
};
use std::error::Error;
use std::fmt;

/// Separately declared expected native position words, including all driver flags.
#[derive(Clone, Debug)]
pub struct AudioRouteChannelMapRequirement {
    pub control: AudioControlInfo,
    /// Independently expected control subdevice field, not the assigned PCM substream.
    pub control_subdevice: u32,
    /// Exact expected active native prefix in configured sample order; no mode inference.
    pub expected_native_positions: Vec<AudioChannelMapPosition>,
}

/// Complete explicit target mixer bindings and optional post-setup gain/mute updates.
#[derive(Clone, Debug)]
pub struct AudioRouteMixerRecipe {
    pub bindings: Vec<NativeMixerBinding>,
    /// Named updates; empty means attachment only, with no native writes.
    pub updates: Vec<NativeMixerUpdate>,
}

/// Caller-selected change recipe; it does not discover or certify physical routes.
/// ALSA card numbers and presentation strings are not persistent physical identity.
#[derive(Debug)]
pub struct AudioRoutePlanSpecification {
    pub target_card: AudioDeviceCard,
    /// Explicit replacement PCM card/device/direction, without automatic card fallback.
    pub target_endpoint: AudioPcmEndpoint,
    /// Caller-declared semantic mode; exact allowed position sets are checked, not routing.
    pub mode: SoundMode,
    /// Exact format/rate/buffer request with separately declared named sample order.
    pub pcm: AudioPcmRequest,
    /// Optional explicit enum slot/choice recipe; omission performs no mode-control write.
    pub route: Option<NativeRouteBinding>,
    /// Optional read-only exact native-map requirement; map writes are unsupported here.
    pub channel_map: Option<AudioRouteChannelMapRequirement>,
    pub mixer: Option<AudioRouteMixerRecipe>,
}

/// Preparing is explicit since it can change native buffer/codec state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioRouteTargetPreparation {
    LeaveConfigured,
    Prepare,
}

/// Required source retirement precedes any target route/configuration changes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioRoutePlanStage {
    /// Explicit source DropStream; acknowledgement does not undo prior transfers.
    StopSource,
    /// Caller releases source owners and separately reports any local worker join.
    CallerReleaseSource,
    SelectRoute,
    /// The proposal opens/refines/configures the target descriptor on a new worker.
    ConfigureTarget,
    PrepareTarget,
    /// Reads the selected current-map control; no map write is planned.
    ObserveCurrentMap,
    /// NativeMixer attachment and session bind, without mixer writes.
    BindMixer,
    /// Explicit full-vector native mixer updates applied sequentially.
    ApplyMixer,
}

/// Local plan progress; no state is a guarantee of continuing hardware configuration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioRoutePlanState {
    Ready,
    /// One action is issued; only its matching outcome can advance the plan.
    InFlight,
    /// A failed, mismatched or abandoned action stopped further actions.
    Failed,
    /// Every outcome was accepted, without hardware proof.
    AllStepsRecorded,
}

/// Owned payloads directly consumable by existing asynchronous APIs; no method runs IO.
pub enum AudioRoutePlanAction {
    /// Pass request to the source session's pcm_operation.
    StopSource {
        session: AudioSession,
        request: AudioPcmWorkerRequest,
    },
    /// The plan hands over its source session so the caller can release every owner; a
    /// sole-owner worker handoff plus join can observe local thread return.
    CallerReleaseSource { session: AudioSession },
    /// Pass card/binding to NativeRoutes::attach, then explicitly select mode.
    SelectRoute {
        card: AudioDeviceCard,
        binding: NativeRouteBinding,
        mode: SoundMode,
    },
    /// Pass proposal to its open(factory) and report the replacement session.
    ConfigureTarget { proposal: AudioSessionProposal },
    PrepareTarget {
        session: AudioSession,
        request: AudioPcmWorkerRequest,
    },
    /// Pass control/subdevice to the target's observe_channel_map.
    ObserveCurrentMap {
        session: AudioSession,
        control: AudioControlId,
        control_subdevice: u32,
    },
    /// Attach with NativeMixer::attach, then bind through the target session.
    BindMixer {
        session: AudioSession,
        card: AudioDeviceCard,
        bindings: Vec<NativeMixerBinding>,
    },
    /// Pass updates to the target's apply_mixer.
    ApplyMixer {
        session: AudioSession,
        updates: Vec<NativeMixerUpdate>,
    },
}

/// Caller-reported release facts, never synthesized native retirement confirmation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioRouteSourceRelease {
    pub known_owners_released: bool,
    /// Caller-reported worker return: False stops this plan, None is an unobserved gap.
    pub local_worker_finished: Option<bool>,
}

/// Caller classification when an issued action loses its awaited native outcome.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioRoutePlanAbandonment {
    /// Caller reports no native operation was dispatched; no automatic cancellation.
    NotDispatched,
    /// Dispatch/result may be lost; native effects must be treated conservatively.
    OutcomeLost,
}

/// Owned operation outputs supplied by the executor in stage order.
#[derive(Debug)]
pub enum AudioRoutePlanOutcome {
    SourceStopped(Result<AudioPcmWorkerReply, AudioSessionPcmFailure>),
    SourceReleased(AudioRouteSourceRelease),
    RouteSelected(Result<NativeRouteSelection, NativeRouteFailure>),
    TargetConfigured(Result<AudioSession, AudioSessionError>),
    TargetPrepared(Result<AudioPcmWorkerReply, AudioSessionPcmFailure>),
    ChannelMapObserved(Result<AudioControlCurrentChannelMap, AudioSessionError>),
    MixerBound(Result<(), AudioSessionError>),
    MixerApplied(Result<NativeMixerApplyReport, AudioSessionError>),
    /// Explicitly end an issued stage without pretending its effects were reversed.
    Abandoned {
        stage: AudioRoutePlanStage,
        disposition: AudioRoutePlanAbandonment,
    },
}

impl AudioRoutePlanOutcome {
    pub fn stage(&self) -> AudioRoutePlanStage {
        match self {
            Self::SourceStopped(_) => AudioRoutePlanStage::StopSource,
            Self::SourceReleased(_) => AudioRoutePlanStage::CallerReleaseSource,
            Self::RouteSelected(_) => AudioRoutePlanStage::SelectRoute,
            Self::TargetConfigured(_) => AudioRoutePlanStage::ConfigureTarget,
            Self::TargetPrepared(_) => AudioRoutePlanStage::PrepareTarget,
            Self::ChannelMapObserved(_) => AudioRoutePlanStage::ObserveCurrentMap,
            Self::MixerBound(_) => AudioRoutePlanStage::BindMixer,
            Self::MixerApplied(_) => AudioRoutePlanStage::ApplyMixer,
            Self::Abandoned { stage, .. } => *stage,
        }
    }
}

/// Why an accepted outcome stopped the plan; earlier effects remain in place.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioRoutePlanStopReason {
    /// An existing typed operation returned its original terminal error.
    OperationFailed,
    /// Reported native/session data did not match the explicit recipe.
    ConfirmationMismatch,
    /// Caller did not report release of known owners, or observed an unfinished worker.
    SourceReleaseIncomplete,
    /// Caller ended an issued action; dispatch uncertainty remains.
    Abandoned,
}

/// Pure construction/transition rejection; no rejection executes a native operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioRoutePlanError {
    /// Target endpoint/card, supported request or caller-declared mode cardinality differs.
    InvalidConfiguration,
    /// Route recipe does not explicitly map this requested mode.
    UnmappedMode,
    /// Explicit map/binding/update shape or named position is incompatible with this plan.
    InvalidMapping,
    /// Selected target controls belong to different open-card owners.
    ForeignControls,
    /// A numid appears in more than one selected role/control.
    DuplicateControl,
    /// A caller update or same mixer role repeats a named position.
    DuplicateChannel,
    /// No action can be issued or completed in the current state.
    InvalidState,
    /// The outcome belongs to a different stage than the issued one.
    WrongStage,
    /// The ticket was issued by another plan.
    ForeignTicket,
    /// The ticket is not the one currently in flight (replayed, completed or superseded).
    StaleTicket,
    /// A reply or recovered request owns raw sample vectors; plan metadata never retains them.
    RawSamplePayload,
    /// Paired route transport/read-only causes or session route-only errors are not standalone
    /// write-route evidence.
    PairedRouteEvidence,
    /// Paired mixer transport, reply or read-only causes are not standalone mixer evidence.
    PairedMixerEvidence,
}

impl fmt::Display for AudioRoutePlanError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "audio route plan rejected: {self:?}")
    }
}

impl Error for AudioRoutePlanError {}

/// Rejected completion hands the complete original outcome back to the caller.
#[derive(Debug)]
pub struct AudioRoutePlanCompletionRejection {
    pub outcome: AudioRoutePlanOutcome,
    pub reason: AudioRoutePlanError,
}

/// Opaque issued-action ticket: the issuing plan's owner, the issue revision and the stage.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioRoutePlanTicket {
    owner: OwnerId,
    revision: u64,
    stage: AudioRoutePlanStage,
}

impl AudioRoutePlanTicket {
    pub const fn stage(&self) -> AudioRoutePlanStage {
        self.stage
    }

    pub const fn revision(&self) -> u64 {
        self.revision
    }
}

/// Rejected ticketed completion: the unchanged ticket and the complete original outcome.
#[derive(Debug)]
pub struct AudioRoutePlanTicketRejection {
    pub ticket: AudioRoutePlanTicket,
    pub outcome: AudioRoutePlanOutcome,
    pub reason: AudioRoutePlanError,
}

/// Which side owns the failure of the last retained failed outcome.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioRoutePlanFailureOwner {
    /// Paired control factory or descriptor association failed before PCM dispatch.
    ControlInitialization,
    /// PCM worker, admission or device failure.
    Pcm,
    /// Standalone route selection failure.
    Route,
    /// Session, mixer or channel-map observation failure.
    Session,
    /// Caller abandoned the issued action.
    Caller,
}

/// Pure ordered plan and owned outcome list for an explicit executor.
pub struct AudioRoutePlan {
    owner: OwnerId,
    ticket_revision: u64,
    issued: Option<u64>,
    revision: u64,
    specification: AudioRoutePlanSpecification,
    steps: Vec<AudioRoutePlanStage>,
    index: usize,
    state: AudioRoutePlanState,
    stop_reason: Option<AudioRoutePlanStopReason>,
    source: Option<AudioSession>,
    target: Option<AudioSession>,
    outcomes: Vec<AudioRoutePlanOutcome>,
}

impl AudioRoutePlan {
    /// Validates caller intent and target control associations without IO; capabilities are
    /// snapshots that native operations revalidate, and modes never imply hardware support.
    pub fn new(
        source: AudioSession,
        specification: AudioRoutePlanSpecification,
    ) -> Result<Self, AudioRoutePlanError> {
        Self::new_with_target_preparation(
            source,
            specification,
            AudioRouteTargetPreparation::LeaveConfigured,
        )
    }

    pub fn new_with_target_preparation(
        source: AudioSession,
        specification: AudioRoutePlanSpecification,
        preparation: AudioRouteTargetPreparation,
    ) -> Result<Self, AudioRoutePlanError> {
        validate_specification(&specification)?;
        let mut steps = vec![
            AudioRoutePlanStage::StopSource,
            AudioRoutePlanStage::CallerReleaseSource,
        ];
        if specification.route.is_some() {
            steps.push(AudioRoutePlanStage::SelectRoute);
        }
        steps.push(AudioRoutePlanStage::ConfigureTarget);
        if preparation == AudioRouteTargetPreparation::Prepare {
            steps.push(AudioRoutePlanStage::PrepareTarget);
        }
        if specification.channel_map.is_some() {
            steps.push(AudioRoutePlanStage::ObserveCurrentMap);
        }
        if let Some(mixer) = &specification.mixer {
            steps.push(AudioRoutePlanStage::BindMixer);
            if !mixer.updates.is_empty() {
                steps.push(AudioRoutePlanStage::ApplyMixer);
            }
        }
        Ok(Self {
            owner: OwnerId::new(),
            ticket_revision: 0,
            issued: None,
            revision: 0,
            specification,
            steps,
            index: 0,
            state: AudioRoutePlanState::Ready,
            stop_reason: None,
            source: Some(source),
            target: None,
            outcomes: Vec::new(),
        })
    }

    pub const fn specification(&self) -> &AudioRoutePlanSpecification {
        &self.specification
    }

    pub fn stages(&self) -> &[AudioRoutePlanStage] {
        &self.steps
    }

    pub const fn state(&self) -> AudioRoutePlanState {
        self.state
    }

    /// Next/in-flight/failed stage; None only after all steps were recorded.
    pub fn stage(&self) -> Option<AudioRoutePlanStage> {
        self.steps.get(self.index).copied()
    }

    pub const fn stop_reason(&self) -> Option<AudioRoutePlanStopReason> {
        self.stop_reason
    }

    /// Source session until the CallerReleaseSource action hands it over.
    pub fn source_session(&self) -> Option<&AudioSession> {
        self.source.as_ref()
    }

    pub fn target_session(&self) -> Option<&AudioSession> {
        self.target.as_ref()
    }

    pub fn outcomes(&self) -> &[AudioRoutePlanOutcome] {
        &self.outcomes
    }

    pub fn into_outcomes(self) -> Vec<AudioRoutePlanOutcome> {
        self.outcomes
    }

    /// Issues exactly the next owned action; no IO is dispatched. Any earlier ticket is stale.
    pub fn begin(&mut self) -> Result<AudioRoutePlanAction, AudioRoutePlanError> {
        let stage = self
            .stage()
            .filter(|_| self.state == AudioRoutePlanState::Ready)
            .ok_or(AudioRoutePlanError::InvalidState)?;
        let action = self.action(stage)?;
        self.state = AudioRoutePlanState::InFlight;
        self.issued = None;
        Ok(action)
    }

    /// Ledger revision: the number of accepted (retained) outcomes.
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// begin plus an opaque ticket that complete_ticketed requires; tickets never repeat.
    pub fn begin_ticketed(
        &mut self,
    ) -> Result<(AudioRoutePlanTicket, AudioRoutePlanAction), AudioRoutePlanError> {
        let revision = self
            .ticket_revision
            .checked_add(1)
            .ok_or(AudioRoutePlanError::InvalidState)?;
        let action = self.begin()?;
        self.ticket_revision = revision;
        self.issued = Some(revision);
        let ticket = AudioRoutePlanTicket {
            owner: self.owner,
            revision,
            stage: action_stage(&action),
        };
        Ok((ticket, action))
    }

    /// complete for the in-flight ticket only; foreign, stale, replayed, wrong-stage or refused
    /// evidence returns ticket and outcome before any revision, receipt or target change.
    pub fn complete_ticketed(
        &mut self,
        ticket: AudioRoutePlanTicket,
        outcome: AudioRoutePlanOutcome,
    ) -> Result<AudioRoutePlanState, AudioRoutePlanTicketRejection> {
        let reason = if ticket.owner != self.owner {
            Some(AudioRoutePlanError::ForeignTicket)
        } else if self.issued != Some(ticket.revision) {
            Some(AudioRoutePlanError::StaleTicket)
        } else if outcome.stage() != ticket.stage {
            Some(AudioRoutePlanError::WrongStage)
        } else {
            None
        };
        if let Some(reason) = reason {
            return Err(AudioRoutePlanTicketRejection {
                ticket,
                outcome,
                reason,
            });
        }
        self.complete(outcome)
            .map_err(|rejection| AudioRoutePlanTicketRejection {
                ticket,
                outcome: rejection.outcome,
                reason: rejection.reason,
            })
    }

    /// Bounded evidence admission by variant only: raw sample payloads, paired route causes
    /// (also inside item qualification), session route-only errors and paired mixer causes.
    pub fn admit_outcome(outcome: &AudioRoutePlanOutcome) -> Result<(), AudioRoutePlanError> {
        use AudioRoutePlanOutcome as Outcome;
        match outcome {
            Outcome::SourceStopped(result) | Outcome::TargetPrepared(result) => match result {
                Ok(reply) if reply.carries_samples() => Err(AudioRoutePlanError::RawSamplePayload),
                Err(failure) if failure_carries_samples(failure) => {
                    Err(AudioRoutePlanError::RawSamplePayload)
                }
                _ => Ok(()),
            },
            Outcome::RouteSelected(Err(failure)) if paired_route_cause(&failure.cause) => {
                Err(AudioRoutePlanError::PairedRouteEvidence)
            }
            Outcome::TargetConfigured(Err(error))
            | Outcome::ChannelMapObserved(Err(error))
            | Outcome::MixerBound(Err(error))
            | Outcome::MixerApplied(Err(error)) => session_evidence(error),
            _ => Ok(()),
        }
    }

    /// Owner of the last retained failure; None while no failed outcome stopped the plan.
    pub fn failure_owner(&self) -> Option<AudioRoutePlanFailureOwner> {
        use AudioRoutePlanOutcome as Outcome;
        self.stop_reason?;
        Some(match self.outcomes.last()? {
            Outcome::SourceStopped(Err(failure)) | Outcome::TargetPrepared(Err(failure)) => {
                pcm_failure_owner(failure)
            }
            Outcome::RouteSelected(Err(_)) => AudioRoutePlanFailureOwner::Route,
            Outcome::TargetConfigured(Err(error))
            | Outcome::ChannelMapObserved(Err(error))
            | Outcome::MixerBound(Err(error))
            | Outcome::MixerApplied(Err(error)) => session_failure_owner(error),
            Outcome::Abandoned { .. } => AudioRoutePlanFailureOwner::Caller,
            _ => AudioRoutePlanFailureOwner::Session,
        })
    }

    fn action(
        &mut self,
        stage: AudioRoutePlanStage,
    ) -> Result<AudioRoutePlanAction, AudioRoutePlanError> {
        let missing = AudioRoutePlanError::InvalidState;
        let source = self.source.clone().ok_or(missing);
        let target = self.target.clone().ok_or(missing);
        let specification = &self.specification;
        Ok(match stage {
            AudioRoutePlanStage::StopSource => AudioRoutePlanAction::StopSource {
                session: source?,
                request: AudioPcmWorkerRequest::DropStream,
            },
            AudioRoutePlanStage::CallerReleaseSource => AudioRoutePlanAction::CallerReleaseSource {
                session: self.source.take().ok_or(missing)?,
            },
            AudioRoutePlanStage::SelectRoute => AudioRoutePlanAction::SelectRoute {
                card: specification.target_card.clone(),
                binding: specification.route.clone().ok_or(missing)?,
                mode: specification.mode,
            },
            AudioRoutePlanStage::ConfigureTarget => AudioRoutePlanAction::ConfigureTarget {
                proposal: AudioSessionProposal::new(
                    specification.target_endpoint,
                    specification.pcm.clone(),
                )
                .map_err(|_| AudioRoutePlanError::InvalidConfiguration)?,
            },
            AudioRoutePlanStage::PrepareTarget => AudioRoutePlanAction::PrepareTarget {
                session: target?,
                request: AudioPcmWorkerRequest::Prepare,
            },
            AudioRoutePlanStage::ObserveCurrentMap => {
                let map = specification.channel_map.as_ref().ok_or(missing)?;
                AudioRoutePlanAction::ObserveCurrentMap {
                    session: target?,
                    control: *map.control.id(),
                    control_subdevice: map.control_subdevice,
                }
            }
            AudioRoutePlanStage::BindMixer => AudioRoutePlanAction::BindMixer {
                session: target?,
                card: specification.target_card.clone(),
                bindings: specification
                    .mixer
                    .as_ref()
                    .ok_or(missing)?
                    .bindings
                    .clone(),
            },
            AudioRoutePlanStage::ApplyMixer => AudioRoutePlanAction::ApplyMixer {
                session: target?,
                updates: specification.mixer.as_ref().ok_or(missing)?.updates.clone(),
            },
        })
    }

    /// Accepts the issued stage's owned outcome; a wrong stage or state hands it back unchanged.
    /// A failed or mismatched outcome is retained and stops the plan; nothing is rolled back.
    pub fn complete(
        &mut self,
        outcome: AudioRoutePlanOutcome,
    ) -> Result<AudioRoutePlanState, AudioRoutePlanCompletionRejection> {
        let reason = if self.state != AudioRoutePlanState::InFlight {
            Some(AudioRoutePlanError::InvalidState)
        } else if self.stage() != Some(outcome.stage()) {
            Some(AudioRoutePlanError::WrongStage)
        } else {
            None
        };
        if let Some(reason) = reason.or_else(|| Self::admit_outcome(&outcome).err()) {
            return Err(AudioRoutePlanCompletionRejection { outcome, reason });
        }
        self.issued = None;
        self.revision += 1;
        self.stop_reason = self.confirmation(&outcome);
        if let AudioRoutePlanOutcome::TargetConfigured(Ok(session)) = &outcome {
            if self.stop_reason.is_none() {
                self.target = Some(session.clone());
            }
        }
        self.outcomes.push(outcome);
        self.state = if self.stop_reason.is_some() {
            AudioRoutePlanState::Failed
        } else {
            self.index += 1;
            if self.index == self.steps.len() {
                AudioRoutePlanState::AllStepsRecorded
            } else {
                AudioRoutePlanState::Ready
            }
        };
        Ok(self.state)
    }

    /// Explicitly stop an issued action whose native outcome will not be retained;
    /// this performs no worker/future cancellation.
    pub fn abandon(
        &mut self,
        disposition: AudioRoutePlanAbandonment,
    ) -> Result<AudioRoutePlanState, AudioRoutePlanCompletionRejection> {
        let stage = self.stage().unwrap_or(AudioRoutePlanStage::StopSource);
        self.complete(AudioRoutePlanOutcome::Abandoned { stage, disposition })
    }

    fn confirmation(&self, outcome: &AudioRoutePlanOutcome) -> Option<AudioRoutePlanStopReason> {
        use AudioRoutePlanOutcome as Outcome;
        use AudioRoutePlanStopReason as Stop;
        let matches = match outcome {
            Outcome::SourceStopped(Ok(reply)) => {
                matches!(reply, AudioPcmWorkerReply::StreamDropped)
            }
            Outcome::SourceReleased(release) => {
                if !release.known_owners_released || release.local_worker_finished == Some(false) {
                    return Some(Stop::SourceReleaseIncomplete);
                }
                true
            }
            Outcome::RouteSelected(Ok(selection)) => self.route_matches(selection),
            Outcome::TargetConfigured(Ok(session)) => self.configuration_matches(session),
            Outcome::TargetPrepared(Ok(reply)) => matches!(reply, AudioPcmWorkerReply::Prepared),
            Outcome::ChannelMapObserved(Ok(map)) => self.map_matches(map),
            Outcome::MixerBound(Ok(())) => true,
            Outcome::MixerApplied(Ok(report)) => self.mixer_matches(report),
            Outcome::SourceStopped(Err(_))
            | Outcome::TargetPrepared(Err(_))
            | Outcome::RouteSelected(Err(_))
            | Outcome::TargetConfigured(Err(_))
            | Outcome::ChannelMapObserved(Err(_))
            | Outcome::MixerBound(Err(_))
            | Outcome::MixerApplied(Err(_)) => return Some(Stop::OperationFailed),
            Outcome::Abandoned { .. } => return Some(Stop::Abandoned),
        };
        (!matches).then_some(Stop::ConfirmationMismatch)
    }

    fn route_matches(&self, selection: &NativeRouteSelection) -> bool {
        let Some(binding) = &self.specification.route else {
            return false;
        };
        let Some(choice) = binding
            .choices()
            .iter()
            .find(|choice| choice.mode == self.specification.mode)
        else {
            return false;
        };
        let Some(choice_count) = binding.control_info().enumerated_item_count() else {
            return false;
        };
        let observation = &selection.observation;
        selection.requested == self.specification.mode
            && selection.matches_requested
            && observation.control == *binding.control_info().id()
            && observation.values.len() == binding.control_info().value_count()
            && observation.values.get(binding.slot()) == Some(&choice.item_index)
            && observation.item_index == choice.item_index
            && observation.mode == Some(self.specification.mode)
            && observation.values.iter().all(|value| *value < choice_count)
    }

    fn configuration_matches(&self, session: &AudioSession) -> bool {
        let configuration = session.configuration();
        let subdevice_matches = self
            .specification
            .channel_map
            .as_ref()
            .is_none_or(|map| map.control.id().index() == configuration.info().subdevice);
        configuration.info().endpoint == self.specification.target_endpoint
            && configuration.requested() == &self.specification.pcm
            && configuration.requested_access() == AudioPcmAccess::RwInterleaved
            && subdevice_matches
    }

    fn map_matches(&self, observed: &AudioControlCurrentChannelMap) -> bool {
        let (Some(expected), Some(target)) = (&self.specification.channel_map, &self.target) else {
            return false;
        };
        let association = observed.association();
        observed.control_info() == &expected.control
            && association.endpoint == self.specification.target_endpoint
            && association.subdevice == target.configuration().info().subdevice
            && association.control_subdevice == expected.control_subdevice
            && observed
                .positions()
                .get(..expected.expected_native_positions.len())
                == Some(expected.expected_native_positions.as_slice())
    }

    fn mixer_matches(&self, report: &NativeMixerApplyReport) -> bool {
        let Some(recipe) = &self.specification.mixer else {
            return false;
        };
        let expected_controls = recipe
            .bindings
            .iter()
            .filter(|binding| recipe.updates.iter().any(|update| affects(binding, update)))
            .count();
        report.confirmed.len() == expected_controls
            && report.confirmed.iter().all(|confirmed| {
                confirmed.matches_requested
                    && recipe.bindings.iter().any(|binding| {
                        *binding.control_info().id() == confirmed.control
                            && recipe.updates.iter().any(|update| affects(binding, update))
                            && values_match_binding(&confirmed.readback, binding)
                            && requested_values_match(&confirmed.readback, binding, &recipe.updates)
                    })
            })
            && report
                .confirmed
                .iter()
                .enumerate()
                .all(|(index, confirmed)| {
                    !report.confirmed[..index]
                        .iter()
                        .any(|earlier| earlier.control == confirmed.control)
                })
    }
}

fn action_stage(action: &AudioRoutePlanAction) -> AudioRoutePlanStage {
    match action {
        AudioRoutePlanAction::StopSource { .. } => AudioRoutePlanStage::StopSource,
        AudioRoutePlanAction::CallerReleaseSource { .. } => {
            AudioRoutePlanStage::CallerReleaseSource
        }
        AudioRoutePlanAction::SelectRoute { .. } => AudioRoutePlanStage::SelectRoute,
        AudioRoutePlanAction::ConfigureTarget { .. } => AudioRoutePlanStage::ConfigureTarget,
        AudioRoutePlanAction::PrepareTarget { .. } => AudioRoutePlanStage::PrepareTarget,
        AudioRoutePlanAction::ObserveCurrentMap { .. } => AudioRoutePlanStage::ObserveCurrentMap,
        AudioRoutePlanAction::BindMixer { .. } => AudioRoutePlanStage::BindMixer,
        AudioRoutePlanAction::ApplyMixer { .. } => AudioRoutePlanStage::ApplyMixer,
    }
}

fn failure_carries_samples(failure: &AudioSessionPcmFailure) -> bool {
    let request = match failure {
        AudioSessionPcmFailure::Preflight { request, .. }
        | AudioSessionPcmFailure::CancelledBeforeAdmission { request } => Some(request),
        AudioSessionPcmFailure::Submission(error) => Some(error.request()),
        AudioSessionPcmFailure::Worker(error) => error.request(),
        AudioSessionPcmFailure::AlreadyTaken => None,
    };
    request.is_some_and(AudioPcmWorkerRequest::carries_samples)
}

// The six paired route transport/read-only causes, also inside enumerated-item qualification.
fn paired_route_cause(cause: &NativeRouteError) -> bool {
    match cause {
        NativeRouteError::PairedSubmission(_)
        | NativeRouteError::PairedWorker(_)
        | NativeRouteError::PairedControlOperation { .. }
        | NativeRouteError::UnexpectedPairedReply(_)
        | NativeRouteError::ReadOnlyPairedAttachment { .. }
        | NativeRouteError::UnsupportedPairedRequest { .. } => true,
        NativeRouteError::EnumeratedItemQualification { source, .. } => paired_route_cause(source),
        _ => false,
    }
}

fn paired_mixer_cause(cause: &NativeMixerError) -> bool {
    matches!(
        cause,
        NativeMixerError::PairedSubmission(_)
            | NativeMixerError::PairedWorker(_)
            | NativeMixerError::UnexpectedPairedReply(_)
            | NativeMixerError::ReadOnlyPairedAttachment { .. }
            | NativeMixerError::UnsupportedPairedRequest { .. }
            | NativeMixerError::PairedControlWrite { .. }
    )
}

fn session_evidence(error: &AudioSessionError) -> Result<(), AudioRoutePlanError> {
    match error {
        AudioSessionError::Route(_)
        | AudioSessionError::RoutesNotBound
        | AudioSessionError::InvalidRouteBinding => Err(AudioRoutePlanError::PairedRouteEvidence),
        AudioSessionError::Mixer(failure) if paired_mixer_cause(&failure.cause) => {
            Err(AudioRoutePlanError::PairedMixerEvidence)
        }
        _ => Ok(()),
    }
}

fn pcm_failure_owner(failure: &AudioSessionPcmFailure) -> AudioRoutePlanFailureOwner {
    match failure {
        AudioSessionPcmFailure::Worker(AudioPcmWorkerError::ControlInitializationFailed {
            ..
        }) => AudioRoutePlanFailureOwner::ControlInitialization,
        _ => AudioRoutePlanFailureOwner::Pcm,
    }
}

fn session_failure_owner(error: &AudioSessionError) -> AudioRoutePlanFailureOwner {
    match error {
        AudioSessionError::PcmWorker(AudioPcmWorkerError::ControlInitializationFailed {
            ..
        }) => AudioRoutePlanFailureOwner::ControlInitialization,
        AudioSessionError::Pcm(_)
        | AudioSessionError::PcmWorkerCreate(_)
        | AudioSessionError::PcmSubmission(_)
        | AudioSessionError::PcmWorker(_) => AudioRoutePlanFailureOwner::Pcm,
        _ => AudioRoutePlanFailureOwner::Session,
    }
}

fn validate_specification(
    specification: &AudioRoutePlanSpecification,
) -> Result<(), AudioRoutePlanError> {
    if specification.target_card.card_index != specification.target_endpoint.card_index
        || !specification
            .mode
            .accepts_positions(&specification.pcm.positions)
    {
        return Err(AudioRoutePlanError::InvalidConfiguration);
    }
    AudioSessionProposal::new(specification.target_endpoint, specification.pcm.clone())
        .map_err(|_| AudioRoutePlanError::InvalidConfiguration)?;
    let mut controls = Vec::new();
    if let Some(route) = &specification.route {
        if !route
            .choices()
            .iter()
            .any(|choice| choice.mode == specification.mode)
        {
            return Err(AudioRoutePlanError::UnmappedMode);
        }
        add_control(&mut controls, *route.control_info().id())?;
    }
    if let Some(map) = &specification.channel_map {
        let info = &map.control;
        if info.id().interface() != AudioControlInterface::Pcm
            || info.control_type() != AudioControlType::Integer
            || !info.is_readable()
            || !info.is_tlv_readable()
            || info.is_inactive()
            || info.value_count() == 0
            || info.value_count() > MAX_AUDIO_CONTROL_VALUES
            || info.value_count() < specification.pcm.positions.len()
            || info.id().device() != specification.target_endpoint.device_index
            || info.id().subdevice() != map.control_subdevice
            || map.expected_native_positions.len() != specification.pcm.positions.len()
        {
            return Err(AudioRoutePlanError::InvalidMapping);
        }
        add_control(&mut controls, *info.id())?;
    }
    if let Some(mixer) = &specification.mixer {
        if mixer.bindings.is_empty() {
            return Err(AudioRoutePlanError::InvalidMapping);
        }
        for (index, binding) in mixer.bindings.iter().enumerate() {
            if binding
                .channel_map()
                .positions()
                .iter()
                .any(|position| !specification.pcm.positions.contains(position))
            {
                return Err(AudioRoutePlanError::InvalidMapping);
            }
            for earlier in &mixer.bindings[..index] {
                if same_mixer_role(binding.role(), earlier.role())
                    && binding
                        .channel_map()
                        .positions()
                        .iter()
                        .any(|position| earlier.channel_map().positions().contains(position))
                {
                    return Err(AudioRoutePlanError::DuplicateChannel);
                }
            }
            add_control(&mut controls, *binding.control_info().id())?;
        }
        for (index, update) in mixer.updates.iter().enumerate() {
            if (update.gain.is_none() && update.muted.is_none())
                || !specification.pcm.positions.contains(&update.position)
                || mixer.updates[..index]
                    .iter()
                    .any(|earlier| earlier.position == update.position)
            {
                return Err(AudioRoutePlanError::InvalidMapping);
            }
            if update.gain.is_some()
                && !mixer.bindings.iter().any(|binding| {
                    binding.role() == NativeMixerControlRole::Volume
                        && binding.channel_map().slot(update.position).is_some()
                })
                || update.muted.is_some()
                    && !mixer.bindings.iter().any(|binding| {
                        matches!(binding.role(), NativeMixerControlRole::Mute { .. })
                            && binding.channel_map().slot(update.position).is_some()
                    })
            {
                return Err(AudioRoutePlanError::InvalidMapping);
            }
        }
    }
    Ok(())
}

fn add_control(
    controls: &mut Vec<AudioControlId>,
    control: AudioControlId,
) -> Result<(), AudioRoutePlanError> {
    for earlier in controls.iter() {
        if earlier.owner != control.owner {
            return Err(AudioRoutePlanError::ForeignControls);
        }
        if earlier.numid() == control.numid() {
            return Err(AudioRoutePlanError::DuplicateControl);
        }
    }
    controls.push(control);
    Ok(())
}

fn same_mixer_role(left: NativeMixerControlRole, right: NativeMixerControlRole) -> bool {
    matches!(
        (left, right),
        (
            NativeMixerControlRole::Volume,
            NativeMixerControlRole::Volume
        ) | (
            NativeMixerControlRole::Mute { .. },
            NativeMixerControlRole::Mute { .. }
        )
    )
}

fn affects(binding: &NativeMixerBinding, update: &NativeMixerUpdate) -> bool {
    binding.channel_map().slot(update.position).is_some()
        && match binding.role() {
            NativeMixerControlRole::Volume => update.gain.is_some(),
            NativeMixerControlRole::Mute { .. } => update.muted.is_some(),
        }
}

fn values_match_binding(values: &AudioControlValues, binding: &NativeMixerBinding) -> bool {
    match (values, binding.role()) {
        (AudioControlValues::Integer(values), NativeMixerControlRole::Volume) => {
            let Some(range) = binding.control_info().integer_range() else {
                return false;
            };
            values.len() == binding.control_info().value_count()
                && values.iter().all(|value| {
                    *value >= range.minimum
                        && *value <= range.maximum
                        && (range.step == 0
                            || (i128::from(*value) - i128::from(range.minimum))
                                % i128::from(range.step)
                                == 0)
                })
        }
        (AudioControlValues::Boolean(values), NativeMixerControlRole::Mute { .. }) => {
            values.len() == binding.control_info().value_count()
        }
        _ => false,
    }
}

fn requested_values_match(
    values: &AudioControlValues,
    binding: &NativeMixerBinding,
    updates: &[NativeMixerUpdate],
) -> bool {
    for update in updates {
        if !affects(binding, update) {
            continue;
        }
        let Some(slot) = binding.channel_map().slot(update.position) else {
            return false;
        };
        match (values, binding.role()) {
            (AudioControlValues::Integer(values), NativeMixerControlRole::Volume) => {
                if let Some(NativeMixerGain::RawStep(expected)) = update.gain {
                    if values.get(slot) != Some(&expected) {
                        return false;
                    }
                }
                // dB interpretation requires the executor's fresh TLV metadata.
                // Its original matches_requested flag is retained separately.
            }
            (AudioControlValues::Boolean(values), NativeMixerControlRole::Mute { muted_value }) => {
                if let Some(muted) = update.muted {
                    let expected = if muted { muted_value } else { !muted_value };
                    if values.get(slot) != Some(&expected) {
                        return false;
                    }
                }
            }
            _ => return false,
        }
    }
    true
}
