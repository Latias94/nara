use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use nara_app::{RealTime, VirtualTime};
use nara_core::AssetId;
use nara_ecs::{Message, Messages, Resource, World};

use super::{
    SceneError, SceneInstanceId, SceneInstantiateOptions, SceneLoadProgress, SceneManager,
    ScenePreloadId, next_switch_epoch, preload::activate_preload,
};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SceneTransitionKind {
    #[default]
    Immediate,
    Fade {
        out_duration: Duration,
        hold_min_duration: Duration,
        in_duration: Duration,
    },
    /// Uses the same phase timing. Applications can render their own effect from the phase.
    Custom {
        out_duration: Duration,
        in_duration: Duration,
    },
}

impl SceneTransitionKind {
    /// Uses the same duration for the exit and entry fades, with no minimum loading hold.
    #[must_use]
    pub const fn fade(duration: Duration) -> Self {
        Self::Fade {
            out_duration: duration,
            hold_min_duration: Duration::ZERO,
            in_duration: duration,
        }
    }

    fn durations(self) -> (Duration, Duration, Duration) {
        match self {
            Self::Immediate => (Duration::ZERO, Duration::ZERO, Duration::ZERO),
            Self::Fade {
                out_duration,
                hold_min_duration,
                in_duration,
            } => (out_duration, hold_min_duration, in_duration),
            Self::Custom {
                out_duration,
                in_duration,
            } => (out_duration, Duration::ZERO, in_duration),
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SceneTransitionClock {
    #[default]
    Real,
    Virtual,
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub enum SceneTransitionPhase {
    #[default]
    Idle,
    Exiting {
        progress: f32,
    },
    /// Item counts include the target scene and its discovered required products.
    Loading {
        progress: f32,
        loaded: usize,
        total: usize,
    },
    Entering {
        progress: f32,
    },
}

#[derive(Debug, Clone, Copy)]
pub struct SceneTransitionRequest {
    pub scene_id: AssetId,
    pub kind: SceneTransitionKind,
    pub options: SceneInstantiateOptions,
    /// Extends the kind's minimum loading hold when greater than its configured duration.
    pub hold_min_duration: Option<Duration>,
    pub clock: SceneTransitionClock,
}

impl SceneTransitionRequest {
    #[must_use]
    pub fn new(scene_id: AssetId, kind: SceneTransitionKind) -> Self {
        Self {
            scene_id,
            kind,
            options: SceneInstantiateOptions::default(),
            hold_min_duration: None,
            clock: SceneTransitionClock::Real,
        }
    }

    #[must_use]
    pub const fn with_options(mut self, options: SceneInstantiateOptions) -> Self {
        self.options = options;
        self
    }

    #[must_use]
    pub const fn with_hold_min_duration(mut self, duration: Duration) -> Self {
        self.hold_min_duration = Some(duration);
        self
    }

    #[must_use]
    pub const fn with_clock(mut self, clock: SceneTransitionClock) -> Self {
        self.clock = clock;
        self
    }
}

#[derive(Message, Debug, Clone, PartialEq)]
pub enum SceneTransitionEvent {
    Started {
        scene_id: AssetId,
    },
    PhaseChanged {
        scene_id: AssetId,
        phase: SceneTransitionPhase,
    },
    Committed {
        old_instance: Option<SceneInstanceId>,
        new_instance: SceneInstanceId,
        scene_id: AssetId,
    },
    Completed {
        instance: SceneInstanceId,
        scene_id: AssetId,
    },
    Cancelled {
        scene_id: AssetId,
    },
    Failed {
        scene_id: AssetId,
        message: String,
    },
}

struct ActiveTransition {
    request: SceneTransitionRequest,
    step: TransitionStep,
    switch_epoch: u64,
    elapsed: Duration,
    cancelled: bool,
}

#[derive(Clone, Copy)]
enum TransitionStep {
    Queued,
    Preloading(ScenePreloadId),
    Staging,
    Published,
    Entering(SceneInstanceId),
}

/// Controls one replacement at a time. `ScenePlugin` starts the preload and advances the
/// controller at the scene update boundary. Phase messages report stage changes, and `phase`
/// provides current progress between those messages.
#[derive(Default, Resource)]
pub struct SceneTransition {
    switch_epoch: Arc<AtomicU64>,
    phase: SceneTransitionPhase,
    active: Option<ActiveTransition>,
}

impl SceneTransition {
    pub(super) fn with_epoch(switch_epoch: Arc<AtomicU64>) -> Self {
        Self {
            switch_epoch,
            ..Self::default()
        }
    }

    pub fn begin_transition(&mut self, request: SceneTransitionRequest) -> Result<(), SceneError> {
        if self.active.is_some() {
            return Err(SceneError::TransitionInProgress);
        }
        self.active = Some(ActiveTransition {
            request,
            step: TransitionStep::Queued,
            switch_epoch: next_switch_epoch(&self.switch_epoch),
            elapsed: Duration::ZERO,
            cancelled: false,
        });
        self.phase = SceneTransitionPhase::Exiting { progress: 0.0 };
        Ok(())
    }

    /// Requests cancellation and releases the preload at the next scene update boundary.
    /// Staging hooks can cancel until the incoming instance is published.
    pub fn cancel_transition(&mut self) -> bool {
        if let Some(active) = &mut self.active
            && matches!(
                active.step,
                TransitionStep::Queued | TransitionStep::Preloading(_) | TransitionStep::Staging
            )
            && !active.cancelled
        {
            active.cancelled = true;
            return true;
        }
        false
    }

    fn cancelled(&self, active: &ActiveTransition) -> bool {
        active.cancelled || active.switch_epoch != self.switch_epoch.load(Ordering::Relaxed)
    }

    #[must_use]
    pub const fn phase(&self) -> SceneTransitionPhase {
        self.phase
    }

    #[must_use]
    pub fn fade_alpha(&self) -> f32 {
        match self.phase {
            SceneTransitionPhase::Idle => 0.0,
            SceneTransitionPhase::Exiting { progress } => progress,
            SceneTransitionPhase::Loading { .. } => 1.0,
            SceneTransitionPhase::Entering { progress } => 1.0 - progress,
        }
    }
}

pub(super) fn staging_cancelled(world: &World) -> bool {
    let transition = world.resource::<SceneTransition>();
    transition
        .active
        .as_ref()
        .is_none_or(|active| transition.cancelled(active))
}

pub(super) fn mark_published(world: &mut World) {
    world
        .resource_mut::<SceneTransition>()
        .active
        .as_mut()
        .expect("staging transition")
        .step = TransitionStep::Published;
}

pub(super) fn start_or_cancel(world: &mut World) {
    let transition = world.resource::<SceneTransition>();
    let Some(active) = &transition.active else {
        return;
    };
    let request = active.request;
    let scene_id = request.scene_id;
    let cancelled = matches!(
        active.step,
        TransitionStep::Queued | TransitionStep::Preloading(_)
    ) && transition.cancelled(active);
    if matches!(active.step, TransitionStep::Queued) {
        let phase = transition.phase;
        emit(world, SceneTransitionEvent::Started { scene_id });
        emit(
            world,
            SceneTransitionEvent::PhaseChanged { scene_id, phase },
        );
        if !cancelled {
            let preload = world
                .resource_mut::<SceneManager>()
                .preload_with_options(scene_id, request.options);
            world
                .resource_mut::<SceneTransition>()
                .active
                .as_mut()
                .expect("starting transition")
                .step = TransitionStep::Preloading(preload);
        }
    }
    if cancelled {
        finish(world, SceneTransitionEvent::Cancelled { scene_id });
    }
}

pub(super) fn advance(world: &mut World) {
    let transition = world.resource::<SceneTransition>();
    let Some(active) = &transition.active else {
        return;
    };
    if matches!(
        active.step,
        TransitionStep::Queued | TransitionStep::Staging | TransitionStep::Published
    ) {
        return;
    }
    let request = active.request;
    if matches!(active.step, TransitionStep::Preloading(_)) && transition.cancelled(active) {
        finish(
            world,
            SceneTransitionEvent::Cancelled {
                scene_id: request.scene_id,
            },
        );
        return;
    }
    let (out, hold, enter) = request.kind.durations();
    let hold = hold.max(request.hold_min_duration.unwrap_or_default());
    let mut delta = match request.clock {
        SceneTransitionClock::Real => world.resource::<RealTime>().delta,
        SceneTransitionClock::Virtual => world.resource::<VirtualTime>().delta,
    };
    let scene_id = request.scene_id;

    if let TransitionStep::Preloading(preload) = active.step {
        let (loading, ready) =
            match loading_phase(world.resource::<SceneManager>(), preload, scene_id) {
                Ok(status) => status,
                Err(error) => {
                    finish(
                        world,
                        SceneTransitionEvent::Failed {
                            scene_id,
                            message: error.to_string(),
                        },
                    );
                    return;
                }
            };
        if matches!(transition.phase, SceneTransitionPhase::Exiting { .. }) {
            let remaining = out.saturating_sub(active.elapsed);
            if delta < remaining {
                let mut transition = world.resource_mut::<SceneTransition>();
                let active = transition.active.as_mut().expect("exiting transition");
                active.elapsed += delta;
                transition.phase = SceneTransitionPhase::Exiting {
                    progress: fraction(active.elapsed, out),
                };
                return;
            }
            delta -= remaining;
            change_phase(world, scene_id, loading);
        }

        let mut transition = world.resource_mut::<SceneTransition>();
        transition.phase = loading;
        let active = transition.active.as_mut().expect("loading transition");
        active.elapsed = active.elapsed.saturating_add(delta);
        if !ready || active.elapsed < hold {
            return;
        }
        active.step = TransitionStep::Staging;
        match activate_preload(world, preload) {
            Ok((old_instance, new_instance)) => {
                emit(
                    world,
                    SceneTransitionEvent::Committed {
                        old_instance,
                        new_instance,
                        scene_id,
                    },
                );
                if !is_current_instance(world, new_instance) {
                    finish(world, SceneTransitionEvent::Cancelled { scene_id });
                    return;
                }
                world
                    .resource_mut::<SceneTransition>()
                    .active
                    .as_mut()
                    .expect("published transition")
                    .step = TransitionStep::Entering(new_instance);
                change_phase(
                    world,
                    scene_id,
                    SceneTransitionPhase::Entering { progress: 0.0 },
                );
                // The commit happened at this update boundary. Start the entrance clock here.
                delta = Duration::ZERO;
            }
            Err(error) => {
                world.resource_mut::<SceneManager>().cancel_preload(preload);
                let event = if staging_cancelled(world) {
                    SceneTransitionEvent::Cancelled { scene_id }
                } else {
                    SceneTransitionEvent::Failed {
                        scene_id,
                        message: error.to_string(),
                    }
                };
                finish(world, event);
                return;
            }
        }
    }

    let transition = world.resource_mut::<SceneTransition>();
    let active = transition.active.as_ref().expect("entering transition");
    if let TransitionStep::Entering(instance) = active.step {
        if !is_current_instance(world, instance) {
            finish(world, SceneTransitionEvent::Cancelled { scene_id });
            return;
        }
        let mut transition = world.resource_mut::<SceneTransition>();
        let active = transition.active.as_mut().expect("entering transition");
        active.elapsed = active.elapsed.saturating_add(delta);
        if active.elapsed >= enter {
            finish(
                world,
                SceneTransitionEvent::Completed { instance, scene_id },
            );
        } else {
            transition.phase = SceneTransitionPhase::Entering {
                progress: fraction(active.elapsed, enter),
            };
        }
    }
}

fn is_current_instance(world: &World, instance: SceneInstanceId) -> bool {
    let manager = world.resource::<SceneManager>();
    manager.main_instance() == Some(instance)
        && manager.entities(instance).is_some_and(|entities| {
            entities.is_empty()
                || entities.iter().any(|(&entity, &live)| {
                    super::has_live_identity(
                        world,
                        super::LiveEntityAddress { instance, entity },
                        live,
                    )
                })
        })
        && !manager.unload.contains(&instance)
}

fn loading_phase(
    manager: &SceneManager,
    preload: ScenePreloadId,
    scene_id: AssetId,
) -> Result<(SceneTransitionPhase, bool), SceneError> {
    let progress = manager
        .preload_progress(preload)
        .ok_or(SceneError::UnknownPreload { preload })?;
    let (loaded, total, ready) = match progress {
        SceneLoadProgress::LoadingScene => (0, 1, false),
        SceneLoadProgress::LoadingDependencies { loaded, total } => (loaded + 1, total + 1, false),
        SceneLoadProgress::Ready => {
            let total = manager.preload_total(preload);
            (total, total, true)
        }
        SceneLoadProgress::Stale => return Err(SceneError::PreloadStale { scene_id }),
        SceneLoadProgress::Failed(message) => {
            return Err(SceneError::PreloadFailed {
                scene_id,
                message: message.clone(),
            });
        }
    };
    Ok((
        SceneTransitionPhase::Loading {
            progress: progress.fraction(),
            loaded,
            total,
        },
        ready,
    ))
}

fn fraction(elapsed: Duration, duration: Duration) -> f32 {
    (elapsed.as_secs_f64() / duration.as_secs_f64()) as f32
}

fn change_phase(world: &mut World, scene_id: AssetId, phase: SceneTransitionPhase) {
    let mut transition = world.resource_mut::<SceneTransition>();
    transition.phase = phase;
    if let Some(active) = &mut transition.active {
        active.elapsed = Duration::ZERO;
    }
    emit(
        world,
        SceneTransitionEvent::PhaseChanged { scene_id, phase },
    );
}

fn finish(world: &mut World, event: SceneTransitionEvent) {
    if let Some(active) = world.resource_mut::<SceneTransition>().active.take() {
        if let TransitionStep::Preloading(preload) = active.step {
            world.resource_mut::<SceneManager>().cancel_preload(preload);
        }
        change_phase(world, active.request.scene_id, SceneTransitionPhase::Idle);
        emit(world, event);
    }
}

fn emit(world: &mut World, event: SceneTransitionEvent) {
    world
        .resource_mut::<Messages<SceneTransitionEvent>>()
        .write(event);
}
