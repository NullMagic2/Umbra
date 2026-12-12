//! Module: hex_toolkit::audio_route_executor
//! Purpose: Execute explicit owned audio route-plan stages through existing futures.
//! Created: 2026-10-05
//! Architecture: Owned route stages reuse session/control futures without rollback.
//! Source retirement awaits cooperative worker shutdown and actual joined completion;
//! local ownership release does not prove kernel close success or physical silence.
use crate::audio_device_worker::AudioDeviceWorker;
use crate::audio_pcm::{AudioPcmDevice, AudioPcmError};
use crate::audio_pcm_worker::{
    AudioPcmWorker, AudioPcmWorkerCompletionError, AudioPcmWorkerJoinError,
};
use crate::audio_route_plan::{
    AudioRoutePlan, AudioRoutePlanAbandonment, AudioRoutePlanAction,
    AudioRoutePlanCompletionRejection, AudioRoutePlanError, AudioRoutePlanOutcome,
    AudioRoutePlanStage, AudioRoutePlanState, AudioRoutePlanStopReason, AudioRouteSourceRelease,
};
use crate::audio_session::{AudioSession, AudioSessionError};
use crate::native_mixer::NativeMixer;
use crate::native_routes::NativeRoutes;
use std::error::Error;
use std::fmt;

/// One explicit target open operation, moved onto the existing PCM worker when polled.
/// Caller code can have its own effects; this executor cannot qualify those effects.
pub type AudioRoutePcmFactory =
    Box<dyn FnOnce() -> Result<AudioPcmDevice, AudioPcmError> + Send + 'static>;

/// Resources for an initial plan. The control worker is required for route, channel-map or
/// mixer stages; the target factory is invoked at most once, on the PCM worker.
pub struct AudioRouteExecutorInputs {
    pub control_worker: Option<AudioDeviceWorker>,
    pub target_factory: AudioRoutePcmFactory,
}

/// Admission rejection returning the plan and every input unchanged.
pub struct AudioRouteExecutorAdmissionError {
    pub plan: AudioRoutePlan,
    pub inputs: AudioRouteExecutorInputs,
    pub reason: AudioRouteExecutorError,
}

impl fmt::Debug for AudioRouteExecutorAdmissionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AudioRouteExecutorAdmissionError")
            .field("reason", &self.reason)
            .finish_non_exhaustive()
    }
}

impl fmt::Display for AudioRouteExecutorAdmissionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.reason, formatter)
    }
}

impl Error for AudioRouteExecutorAdmissionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.reason)
    }
}

/// Executor errors do not reverse effects retained in the owned plan or resources.
#[derive(Clone, Debug)]
pub enum AudioRouteExecutorError {
    /// Only an untouched plan beginning at StopSource can be admitted.
    InvalidInitialPlan,
    MissingControlWorker,
    /// A required executor-owned resource was unavailable; no guessed replacement.
    MissingResource,
    Plan(AudioRoutePlanError),
    /// The plan refused an outcome; the original is kept as the rejected completion.
    CompletionRejected(AudioRoutePlanError),
    /// The shut-down source worker could not be confirmed to have returned normally.
    SourceWorker(AudioPcmWorkerCompletionError),
    /// Executor already stopped on an earlier error; resources remain recoverable.
    Stopped,
}

impl fmt::Display for AudioRouteExecutorError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "audio route executor stopped: {self:?}")
    }
}

impl Error for AudioRouteExecutorError {}

/// One step's local progress; native outcomes live in the plan.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioRouteExecutorProgress {
    /// One ordered action completed; the caller requests the next step.
    Advanced,
    /// All required steps have recorded confirmations, without ongoing hardware proof.
    AllStepsRecorded,
    /// The plan stopped; earlier native effects and actual sessions remain owned.
    Stopped(AudioRoutePlanStopReason),
    /// Source shutdown was requested but the worker has not been seen to finish. Step again
    /// later, or use run, which awaits the join.
    WaitingForSourceWorker,
}

/// Resources retained on stop or explicit recovery. source holds a released source session
/// that another owner still shares; a shut-down source worker may still be running.
pub struct AudioRouteExecutorResources {
    pub source: Option<AudioSession>,
    pub source_worker: Option<AudioPcmWorker>,
    pub control_worker: Option<AudioDeviceWorker>,
    pub target_factory: Option<AudioRoutePcmFactory>,
}

/// Explicit ownership recovery; no resource is silently replaced or rolled back.
pub struct AudioRouteExecutorRecovery {
    pub plan: AudioRoutePlan,
    pub resources: AudioRouteExecutorResources,
    pub rejected_completion: Option<AudioRoutePlanCompletionRejection>,
    pub failure: Option<AudioRouteExecutorError>,
}

/// Non-Clone executor that runs plan stages one at a time; a control-path coordinator only.
/// The plan owns the source and target sessions; releasing tracks an in-flight source release.
pub struct AudioRouteExecutor {
    plan: AudioRoutePlan,
    resources: AudioRouteExecutorResources,
    releasing: bool,
    rejected_completion: Option<AudioRoutePlanCompletionRejection>,
    failure: Option<AudioRouteExecutorError>,
}

impl AudioRouteExecutor {
    /// Admit an untouched plan without native IO. A started plan or a missing control
    /// worker returns every input unchanged.
    pub fn new(
        plan: AudioRoutePlan,
        inputs: AudioRouteExecutorInputs,
    ) -> Result<Self, AudioRouteExecutorAdmissionError> {
        let specification = plan.specification();
        let needs_control = specification.route.is_some()
            || specification.channel_map.is_some()
            || specification.mixer.is_some();
        let reason = if plan.state() != AudioRoutePlanState::Ready
            || !plan.outcomes().is_empty()
            || plan.stage() != Some(AudioRoutePlanStage::StopSource)
        {
            Some(AudioRouteExecutorError::InvalidInitialPlan)
        } else if needs_control && inputs.control_worker.is_none() {
            Some(AudioRouteExecutorError::MissingControlWorker)
        } else {
            None
        };
        if let Some(reason) = reason {
            return Err(AudioRouteExecutorAdmissionError {
                plan,
                inputs,
                reason,
            });
        }
        Ok(Self {
            plan,
            resources: AudioRouteExecutorResources {
                source: None,
                source_worker: None,
                control_worker: inputs.control_worker,
                target_factory: Some(inputs.target_factory),
            },
            releasing: false,
            rejected_completion: None,
            failure: None,
        })
    }

    pub const fn plan(&self) -> &AudioRoutePlan {
        &self.plan
    }

    pub fn failure(&self) -> Option<&AudioRouteExecutorError> {
        self.failure.as_ref()
    }

    pub fn rejected_completion(&self) -> Option<&AudioRoutePlanCompletionRejection> {
        self.rejected_completion.as_ref()
    }

    /// Recover all owned resources and outcomes; an unfinished release is abandoned as OutcomeLost.
    /// The returned shutdown worker may still run; no native close check or hardware action occurs.
    pub fn into_recovery(mut self) -> AudioRouteExecutorRecovery {
        if self.releasing {
            self.retain_abandonment();
        }
        AudioRouteExecutorRecovery {
            plan: self.plan,
            resources: self.resources,
            rejected_completion: self.rejected_completion,
            failure: self.failure,
        }
    }

    /// Drive ordered stages until all are recorded or one stops. Source shutdown is awaited
    /// through the worker's join observer, with no deadline.
    pub async fn run(&mut self) -> Result<AudioRouteExecutorProgress, AudioRouteExecutorError> {
        loop {
            let progress = match self.step().await? {
                AudioRouteExecutorProgress::WaitingForSourceWorker => {
                    self.await_source_release().await?
                }
                progress => progress,
            };
            if progress != AudioRouteExecutorProgress::Advanced {
                return Ok(progress);
            }
        }
    }

    async fn await_source_release(
        &mut self,
    ) -> Result<AudioRouteExecutorProgress, AudioRouteExecutorError> {
        self.releasing = false;
        let mut guard = StepGuard::new(self);
        let Some(worker) = guard.executor.resources.source_worker.as_ref() else {
            return guard.stop(AudioRouteExecutorError::MissingResource);
        };
        // Completion refers to this exact joined worker, so try_join is not polled again.
        match worker.completion().await {
            Ok(()) => guard.finish_source_release(),
            Err(source) => guard.stop(AudioRouteExecutorError::SourceWorker(source)),
        }
    }

    /// Drive exactly one ordered action. Dropping the future after the action issued records
    /// OutcomeLost; dispatched native effects are never undone.
    pub async fn step(&mut self) -> Result<AudioRouteExecutorProgress, AudioRouteExecutorError> {
        if self.failure.is_some() || self.rejected_completion.is_some() {
            return Err(AudioRouteExecutorError::Stopped);
        }
        if self.releasing {
            self.releasing = false;
            return StepGuard::new(self).observe_release();
        }
        let state = self.plan.state();
        if matches!(
            state,
            AudioRoutePlanState::Failed | AudioRoutePlanState::AllStepsRecorded
        ) {
            return Ok(self.progress(state));
        }
        let action = match self.plan.begin() {
            Ok(action) => action,
            Err(source) => return self.fail(AudioRouteExecutorError::Plan(source)),
        };
        let mut guard = StepGuard::new(self);
        let resources = &mut guard.executor.resources;
        let outcome = match action {
            AudioRoutePlanAction::StopSource { session, request } => {
                AudioRoutePlanOutcome::SourceStopped(session.pcm_operation(request).await)
            }
            AudioRoutePlanAction::CallerReleaseSource { session } => {
                return guard.release_source(session);
            }
            AudioRoutePlanAction::SelectRoute {
                card,
                binding,
                mode,
            } => {
                let Some(worker) = resources.control_worker.clone() else {
                    return guard.stop(AudioRouteExecutorError::MissingResource);
                };
                AudioRoutePlanOutcome::RouteSelected(
                    match NativeRoutes::attach(worker, card, binding).await {
                        Ok(routes) => routes.select(mode).await,
                        Err(failure) => Err(failure),
                    },
                )
            }
            AudioRoutePlanAction::ConfigureTarget { proposal } => {
                let Some(factory) = resources.target_factory.take() else {
                    return guard.stop(AudioRouteExecutorError::MissingResource);
                };
                AudioRoutePlanOutcome::TargetConfigured(proposal.open(factory).await)
            }
            AudioRoutePlanAction::PrepareTarget { session, request } => {
                AudioRoutePlanOutcome::TargetPrepared(session.pcm_operation(request).await)
            }
            AudioRoutePlanAction::ObserveCurrentMap {
                session,
                control,
                control_subdevice,
            } => {
                let Some(worker) = resources.control_worker.clone() else {
                    return guard.stop(AudioRouteExecutorError::MissingResource);
                };
                AudioRoutePlanOutcome::ChannelMapObserved(
                    session
                        .observe_channel_map(worker, control, control_subdevice)
                        .await,
                )
            }
            AudioRoutePlanAction::BindMixer {
                session,
                card,
                bindings,
            } => {
                let Some(worker) = resources.control_worker.clone() else {
                    return guard.stop(AudioRouteExecutorError::MissingResource);
                };
                AudioRoutePlanOutcome::MixerBound(
                    match NativeMixer::attach(worker, card, bindings).await {
                        Ok(mixer) => session.bind_mixer(&mixer),
                        Err(source) => Err(AudioSessionError::Mixer(source)),
                    },
                )
            }
            AudioRoutePlanAction::ApplyMixer { session, updates } => {
                AudioRoutePlanOutcome::MixerApplied(session.apply_mixer(updates).await)
            }
        };
        guard.record(outcome)
    }

    fn progress(&self, state: AudioRoutePlanState) -> AudioRouteExecutorProgress {
        match state {
            AudioRoutePlanState::AllStepsRecorded => AudioRouteExecutorProgress::AllStepsRecorded,
            AudioRoutePlanState::Failed => AudioRouteExecutorProgress::Stopped(
                self.plan
                    .stop_reason()
                    .unwrap_or(AudioRoutePlanStopReason::ConfirmationMismatch),
            ),
            _ => AudioRouteExecutorProgress::Advanced,
        }
    }

    fn fail<T>(&mut self, error: AudioRouteExecutorError) -> Result<T, AudioRouteExecutorError> {
        self.failure = Some(error.clone());
        Err(error)
    }

    /// Record the issued action's outcome as unknown; a refused abandonment is retained.
    fn retain_abandonment(&mut self) {
        if let Err(rejection) = self.plan.abandon(AudioRoutePlanAbandonment::OutcomeLost) {
            self.failure = Some(AudioRouteExecutorError::CompletionRejected(
                rejection.reason,
            ));
            self.rejected_completion = Some(rejection);
        }
    }
}

/// Marks one issued plan action; dropping it unresolved (cancellation or an early return)
/// records OutcomeLost, since queued-only cancellation cannot be proven.
struct StepGuard<'a> {
    executor: &'a mut AudioRouteExecutor,
    issued: bool,
}

impl<'a> StepGuard<'a> {
    fn new(executor: &'a mut AudioRouteExecutor) -> Self {
        Self {
            executor,
            issued: true,
        }
    }

    fn record(
        &mut self,
        outcome: AudioRoutePlanOutcome,
    ) -> Result<AudioRouteExecutorProgress, AudioRouteExecutorError> {
        self.issued = false;
        match self.executor.plan.complete(outcome) {
            Ok(state) => Ok(self.executor.progress(state)),
            Err(rejection) => {
                let reason = rejection.reason;
                self.executor.rejected_completion = Some(rejection);
                self.executor
                    .fail(AudioRouteExecutorError::CompletionRejected(reason))
            }
        }
    }

    fn stop(
        &mut self,
        error: AudioRouteExecutorError,
    ) -> Result<AudioRouteExecutorProgress, AudioRouteExecutorError> {
        if std::mem::take(&mut self.issued) {
            self.executor.retain_abandonment();
        }
        self.executor.fail(error)
    }

    /// Hand the sole source owner to worker shutdown; a shared session is an incomplete release.
    fn release_source(
        mut self,
        session: AudioSession,
    ) -> Result<AudioRouteExecutorProgress, AudioRouteExecutorError> {
        match session.into_pcm_worker() {
            Ok(worker) => {
                worker.request_shutdown();
                self.executor.resources.source_worker = Some(worker);
                self.observe_release()
            }
            Err(session) => {
                self.executor.resources.source = Some(session);
                self.record(AudioRoutePlanOutcome::SourceReleased(
                    AudioRouteSourceRelease {
                        known_owners_released: false,
                        local_worker_finished: None,
                    },
                ))
            }
        }
    }

    /// Finish the release when the worker has joined, else keep it in flight for a later step.
    fn observe_release(mut self) -> Result<AudioRouteExecutorProgress, AudioRouteExecutorError> {
        let Some(worker) = self.executor.resources.source_worker.as_ref() else {
            return self.stop(AudioRouteExecutorError::MissingResource);
        };
        match worker.try_join() {
            Ok(true) => self.finish_source_release(),
            Ok(false) | Err(AudioPcmWorkerJoinError::Busy) => {
                self.issued = false;
                self.executor.releasing = true;
                Ok(AudioRouteExecutorProgress::WaitingForSourceWorker)
            }
            Err(source) => self.stop(AudioRouteExecutorError::SourceWorker(
                AudioPcmWorkerCompletionError::Join(source),
            )),
        }
    }

    /// Called only after this worker joined; dropping it reports no native close errors.
    fn finish_source_release(
        &mut self,
    ) -> Result<AudioRouteExecutorProgress, AudioRouteExecutorError> {
        self.executor.resources.source_worker = None;
        self.record(AudioRoutePlanOutcome::SourceReleased(
            AudioRouteSourceRelease {
                known_owners_released: true,
                local_worker_finished: Some(true),
            },
        ))
    }
}

impl Drop for StepGuard<'_> {
    fn drop(&mut self) {
        if self.issued {
            self.executor.retain_abandonment();
        }
    }
}
