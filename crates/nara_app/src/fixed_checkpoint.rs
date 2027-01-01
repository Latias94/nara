use std::{any::type_name, num::NonZeroU32, sync::Arc, time::Duration};

use nara_ecs::{
    Component, DetectChangesMut, Entity, Res, ResMut, Resource, World,
    bevy_ecs::{
        message::{Message, Messages},
        world::WorldId,
    },
};
use thiserror::Error;

use crate::{
    App, AppExitRequests, AppFrameOutcome, AppRunError, FixedClockSnapshot, FixedMessageCleanup,
    FixedMessageCommit, FixedRestore, FixedRestorePhase, FixedTime, FixedTimeError, NextState,
    PluginError, PluginId, RealTime, RuntimeFault, RuntimeTimeSettings, State, States,
    fixed_hooks::FixedComponentSnapshot, time,
};
use nara_ecs::IntoScheduleConfigs;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum FixedCheckpointError {
    #[error("the fixed clock resource is missing")]
    MissingClock,
    #[error("fixed checkpoints require a completed fixed boundary")]
    ActiveFrame,
    #[error("the fixed timeline checkpoint belongs to another world")]
    WrongWorld,
    #[error("fixed timeline registrations changed after capture")]
    RegistrationsChanged,
    #[error("fixed timeline restore requires a live runtime with no pending stop")]
    RuntimeUnavailable,
    #[error("the rollback message buffer for {message} is missing")]
    MissingMessageBuffer { message: &'static str },
    #[error("fixed checkpoint could not capture component {component}: {reason}")]
    CaptureFailed {
        component: &'static str,
        reason: &'static str,
    },
    #[error("fixed checkpoint could not capture resource {resource}: {reason}")]
    ResourceCaptureFailed {
        resource: &'static str,
        reason: &'static str,
    },
    #[error("fixed checkpoint could not restore resource {resource}: {reason}")]
    ResourceRestoreMismatch {
        resource: &'static str,
        reason: &'static str,
    },
    #[error("fixed checkpoint could not restore component {component} on entity {entity:?}")]
    ComponentRestoreMismatch {
        entity: Entity,
        component: &'static str,
    },
    #[error("fixed checkpoint entity {entity:?} ({component}) was despawned after capture")]
    DespawnedEntity {
        entity: Entity,
        component: &'static str,
    },
    #[error("same-world rollback is disabled because an earlier restore failed mid-flight")]
    TaintedWorld,
    #[error("invalid portable fixed clock snapshot: {0}")]
    InvalidClockSnapshot(&'static str),
}

/// Evaluates whether the current app configuration admits honest same-world rollback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RollbackAdmission {
    pub admitted: bool,
    pub registered_checkpoints: usize,
    pub world_tainted: bool,
    pub incompatible_plugins: Vec<(PluginId, &'static str)>,
    pub unknown_plugins: Vec<PluginId>,
    pub uncovered_checkpointable_plugins: Vec<PluginId>,
}

/// Attach to a simulation resource with `#[require(...)]` when a rollback driver must provide
/// explicit checkpoint support for that resource.
#[derive(Component, Clone, Copy, Debug)]
pub struct FixedCheckpointRequirement(pub &'static str);

/// Both the published fixed state and the transition scheduled for its next boundary.
#[derive(Clone, Debug)]
pub struct FixedStateSnapshot<S: States> {
    current: State<S>,
    pending: NextState<S>,
}

impl<S: States> FixedStateSnapshot<S> {
    pub const fn current(&self) -> &S {
        self.current.get()
    }

    pub const fn pending(&self) -> Option<&S> {
        self.pending.get()
    }
}

/// The messages committed at the end of the latest fixed tick. Fixed gameplay typically
/// reads `at(time.tick() - 1)` once at a chosen phase. The tick is the read position, so
/// restoring the timeline also restores what the next tick can read.
#[derive(Resource, Clone, Debug)]
pub struct FixedEventLog<M: Message> {
    tick: Option<u64>,
    events: Arc<Vec<M>>,
}

impl<M: Message> FixedEventLog<M> {
    /// Restore a registered log and the pending messages of a portable candidate.
    /// The caller must first import the clock at the same fixed boundary.
    pub fn install(
        world: &mut World,
        tick: u64,
        events: Vec<M>,
        pending: Vec<M>,
    ) -> Result<(), FixedCheckpointError> {
        if world.get_resource::<FixedTime>().map(FixedTime::tick) != Some(tick) {
            return Err(FixedCheckpointError::InvalidClockSnapshot("event log tick"));
        }
        let missing = || FixedCheckpointError::MissingMessageBuffer {
            message: type_name::<M>(),
        };
        if !world.contains_resource::<Self>() {
            return Err(missing());
        }
        let mut messages = world
            .get_resource_mut::<Messages<M>>()
            .ok_or_else(missing)?;
        messages.clear();
        messages.write_batch(pending);
        world.insert_resource(Self {
            tick: Some(tick),
            events: Arc::new(events),
        });
        Ok(())
    }
    pub fn at(&self, tick: u64) -> &[M] {
        if self.tick == Some(tick) {
            &self.events
        } else {
            &[]
        }
    }
}

pub(super) struct RollbackMessage {
    id: std::any::TypeId,
    name: &'static str,
    capture: fn(&World) -> Result<FixedRestore, FixedCheckpointError>,
    validate: fn(&World) -> Result<(), FixedCheckpointError>,
    verify: fn(&World) -> Result<(), FixedCheckpointError>,
}

pub(super) fn capture_state<S: States>(world: &World) -> FixedRestore {
    let current = world.get_resource::<State<S>>().cloned();
    let pending = world.get_resource::<NextState<S>>().cloned();
    Box::new(move |world| {
        restore_resource(world, current.as_ref());
        restore_resource(world, pending.as_ref());
    })
}

fn restore_resource<R: Resource + Clone + PartialEq>(world: &mut World, saved: Option<&R>) {
    if world.get_resource::<R>() == saved {
        return;
    }
    if let Some(value) = saved {
        world.insert_resource(value.clone());
    } else {
        world.remove_resource::<R>();
    }
}

fn rollback_buffers<M: Message>(
    world: &World,
) -> Result<(&FixedEventLog<M>, &Messages<M>), FixedCheckpointError> {
    let missing = || FixedCheckpointError::MissingMessageBuffer {
        message: type_name::<M>(),
    };
    let log = world
        .get_resource::<FixedEventLog<M>>()
        .ok_or_else(missing)?;
    let messages = world.get_resource::<Messages<M>>().ok_or_else(missing)?;
    // A newly registered log has no committed tick. Once published, even an
    // empty tick must match the clock so the next reader sees the right boundary.
    if let Some(tick) = log.tick
        && world.get_resource::<FixedTime>().map(FixedTime::tick) != Some(tick)
    {
        return Err(FixedCheckpointError::InvalidClockSnapshot("event log tick"));
    }
    Ok((log, messages))
}

fn capture_rollback_messages<M: Message + Clone>(
    world: &World,
) -> Result<FixedRestore, FixedCheckpointError> {
    let (log, messages) = rollback_buffers::<M>(world)?;
    let log = log.clone();
    let pending: Vec<_> = messages.iter_current_update_messages().cloned().collect();
    Ok(Box::new(move |world| {
        let unchanged = world
            .get_resource::<FixedEventLog<M>>()
            .is_some_and(|current| {
                current.tick == log.tick && Arc::ptr_eq(&current.events, &log.events)
            });
        if !unchanged {
            world.insert_resource(log.clone());
        }
        if !pending.is_empty() {
            world
                .resource_mut::<Messages<M>>()
                .write_batch(pending.iter().cloned());
        }
    }))
}

// Local playback controls never participate in descriptor coverage or peer digests.
struct LocalTimeSnapshot {
    explicit_paused: bool,
    time_scale: f32,
}

/// Same-world checkpoint of local playback controls, the fixed clock, installed fixed states,
/// registered component and resource groups, tick-keyed event logs and pending messages.
/// Capture it at a completed fixed boundary.
/// The driver must preserve entity lifetimes and checkpoint any other gameplay state.
pub struct FixedTimelineSnapshot {
    world: WorldId,
    registration_generation: u64,
    clock: FixedClockSnapshot,
    local_time: LocalTimeSnapshot,
    resources: Vec<FixedRestore>,
    components: Vec<FixedComponentSnapshot>,
}

/// Present only during simulation-only drives. Host effects must stay outside these ticks.
#[derive(Resource)]
pub struct FixedSimulation(());

struct SimulationGuard<'a>(&'a mut App);

impl<'a> SimulationGuard<'a> {
    fn enter(app: &'a mut App) -> Self {
        let guard = Self(app);
        guard.0.world.insert_resource(FixedSimulation(()));
        guard
    }
}

impl Drop for SimulationGuard<'_> {
    fn drop(&mut self) {
        self.0.world.remove_resource::<FixedSimulation>();
    }
}

/// Monotonic counter incremented each time [`App::restore_fixed_timeline`] succeeds.
///
/// Presentation-only plugins that undo temporary visual transforms before simulation can compare
/// this counter to discard stale presentation undo records after a rollback restore without
/// skipping normal forward [`App::step_fixed_simulation`] restoration.
#[derive(Resource, Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FixedRestoreGeneration(u64);

impl FixedRestoreGeneration {
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }

    pub(crate) fn bump(&mut self) {
        self.0 = self.0.wrapping_add(1);
    }
}

impl App {
    /// Runs after a successful fixed schedule and message commit, including each tick in a batch.
    pub fn on_fixed_commit(&mut self, commit: fn(&mut World)) {
        self.bump_configuration();
        self.fixed_commits.push(commit);
    }

    /// Finishes startup and initial state entry independently of driving a frame or tick.
    pub fn initialize_simulation(&mut self) -> Result<(), AppRunError> {
        self.start().map(|_| ())
    }

    pub fn capture_fixed_clock(&self) -> Result<FixedClockSnapshot, FixedCheckpointError> {
        let time = self
            .world
            .get_resource()
            .ok_or(FixedCheckpointError::MissingClock)?;
        FixedClockSnapshot::capture(time)
    }

    pub fn restore_fixed_clock(
        &mut self,
        snapshot: FixedClockSnapshot,
    ) -> Result<(), FixedCheckpointError> {
        self.capture_fixed_clock()?;
        self.world
            .resource_mut::<FixedTime>()
            .set_if_neq(*snapshot.time());
        Ok(())
    }

    /// Installs a validated portable [`FixedClockSnapshot`] into a fresh or candidate world.
    /// Rejects tainted worlds, missing clocks, and in-progress fixed frames.
    pub fn import_fixed_clock(
        &mut self,
        snapshot: FixedClockSnapshot,
    ) -> Result<(), FixedCheckpointError> {
        if self.checkpoint_tainted {
            return Err(FixedCheckpointError::TaintedWorld);
        }
        self.capture_fixed_clock()?;
        self.world
            .resource_mut::<FixedTime>()
            .set_if_neq(*snapshot.time());
        self.world
            .get_resource_or_insert_with(FixedRestoreGeneration::default)
            .bump();
        Ok(())
    }

    pub fn capture_fixed_state_snapshot<S: States>(&self) -> Option<FixedStateSnapshot<S>> {
        if !self.has_fixed_state::<S>() {
            return None;
        }
        Some(FixedStateSnapshot {
            current: self.world.get_resource::<State<S>>()?.clone(),
            pending: self.world.get_resource::<NextState<S>>()?.clone(),
        })
    }

    pub fn restore_fixed_state_snapshot<S: States>(
        &mut self,
        snapshot: &FixedStateSnapshot<S>,
    ) -> bool {
        if !self.has_fixed_state::<S>() || self.capture_fixed_clock().is_err() {
            return false;
        }
        restore_resource(&mut self.world, Some(&snapshot.current));
        restore_resource(&mut self.world, Some(&snapshot.pending));
        true
    }

    /// Registers a fixed message and its restorable tick-keyed log. Use the log in rollback
    /// gameplay. Bevy's ordinary `MessageReader` has a schedule-local, monotonic cursor and
    /// serves forward-only consumers.
    pub fn add_rollback_message<M: Message + Clone>(&mut self) -> Result<&mut Self, PluginError> {
        self.add_fixed_message::<M>()?;
        if !self.world.contains_resource::<FixedEventLog<M>>() {
            self.world.insert_resource(FixedEventLog::<M> {
                tick: None,
                events: Arc::default(),
            });
            self.fixed_registration_generation += 1;
            self.rollback_messages.push(RollbackMessage {
                id: std::any::TypeId::of::<M>(),
                name: type_name::<M>(),
                capture: capture_rollback_messages::<M>,
                verify: |world| rollback_buffers::<M>(world).map(|_| ()),
                // The restore itself rebuilds a missing or out-of-date log.
                validate: |world| {
                    world
                        .contains_resource::<Messages<M>>()
                        .then_some(())
                        .ok_or(FixedCheckpointError::MissingMessageBuffer {
                            message: type_name::<M>(),
                        })
                },
            });
            self.add_systems(
                FixedMessageCleanup,
                (|time: Res<FixedTime>,
                  messages: Res<Messages<M>>,
                  mut log: ResMut<FixedEventLog<M>>| {
                    log.tick = Some(time.tick());
                    // A checkpoint may still own the previous tick. Reuse unique storage
                    // without cloning messages that will immediately be discarded.
                    let mut current = messages.iter_current_update_messages().peekable();
                    if current.peek().is_some() || !log.events.is_empty() {
                        if let Some(events) = Arc::get_mut(&mut log.events) {
                            events.clear();
                            events.extend(current.cloned());
                        } else {
                            log.events = Arc::new(current.cloned().collect());
                        }
                    }
                })
                .in_set(FixedMessageCommit::Capture),
            )?;
        }
        Ok(self)
    }

    /// Installed timeline slots, for driver admission after all game registrations.
    pub fn rollback_message_types(
        &self,
    ) -> impl Iterator<Item = (std::any::TypeId, &'static str)> + '_ {
        self.rollback_messages.iter().map(|m| (m.id, m.name))
    }
    pub fn fixed_checkpoint_keys(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.simulation_checkpoints()
            .map(|descriptor| descriptor.key)
    }
    pub fn fixed_checkpoint_count(&self) -> usize {
        self.fixed_checkpoint_keys().count()
    }

    pub const fn is_checkpoint_tainted(&self) -> bool {
        self.checkpoint_tainted
    }

    /// Evaluates whether the app's plugin contracts and checkpoint registrations admit
    /// honest same-world simulation rollback via bare [`FixedTimelineSnapshot`].
    /// Checkpointable plugins need an explicit binding via
    /// [Self::register_fixed_checkpoint_for_plugin] or [Self::register_plugin_resource_checkpoint]
    /// for bare timeline restore.
    pub fn rollback_admission(&self) -> RollbackAdmission {
        let report = self.rollback_compatibility_report();
        let incompatible_plugins: Vec<_> = report.incompatible_plugins().collect();
        let unknown_plugins: Vec<_> = report.unknown_plugins().collect();
        let uncovered_checkpointable_plugins: Vec<_> =
            report.uncovered_checkpointable_plugins().collect();
        let registered_checkpoints = self.fixed_checkpoint_keys().count();
        let admitted = !self.checkpoint_tainted
            && incompatible_plugins.is_empty()
            && unknown_plugins.is_empty()
            && uncovered_checkpointable_plugins.is_empty()
            && registered_checkpoints > 0;
        RollbackAdmission {
            admitted,
            registered_checkpoints,
            world_tainted: self.checkpoint_tainted,
            incompatible_plugins,
            unknown_plugins,
            uncovered_checkpointable_plugins,
        }
    }

    /// Captures this world's fixed clock, fixed states, rollback message logs and
    /// registered FixedCheckpoint groups. For a network checkpoint including inputs,
    /// RNG, spatial state and game registrations use nara_net's RollbackWorldRunner.
    pub fn capture_fixed_timeline(&self) -> Result<FixedTimelineSnapshot, FixedCheckpointError> {
        if self.checkpoint_tainted {
            return Err(FixedCheckpointError::TaintedWorld);
        }
        let clock = self.capture_fixed_clock()?;
        let settings = self.world.get_resource::<RuntimeTimeSettings>().ok_or(
            FixedCheckpointError::ResourceCaptureFailed {
                resource: type_name::<RuntimeTimeSettings>(),
                reason: "missing resource",
            },
        )?;
        let mut resources = self
            .state_drivers
            .iter()
            .filter_map(|driver| driver.checkpoint)
            .map(|capture| capture(&self.world))
            .collect::<Vec<_>>();
        for log in &self.rollback_messages {
            resources.push((log.capture)(&self.world)?);
        }
        let components = self
            .fixed_checkpoints
            .values()
            .map(|descriptor| (descriptor.capture)(&self.world))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(FixedTimelineSnapshot {
            local_time: LocalTimeSnapshot {
                explicit_paused: settings.explicit_paused(),
                time_scale: settings.time_scale(),
            },
            world: self.world.id(),
            registration_generation: self.fixed_registration_generation,
            clock,
            resources,
            components,
        })
    }

    /// Restores only the scope of [Self::capture_fixed_timeline] in the original world.
    /// Entity lifetimes and other game state belong to the caller or network runner.
    /// Rewinds the fixed timeline and discards messages from the abandoned execution. Pending
    /// messages are published with fresh, monotonic IDs. Rollback gameplay reads the restored
    /// [`FixedEventLog`] by tick. The system-local cursors of ordinary `MessageReader`s keep
    /// their forward-only semantics, including when a message is produced again on replay.
    /// State resources equal to the checkpoint keep their Bevy change ticks. Missing
    /// registered rollback message buffers, changed fixed registrations and despawned owners
    /// are rejected before any changes. A mid-restore failure taints the world against future restores.
    pub fn restore_fixed_timeline(
        &mut self,
        snapshot: &FixedTimelineSnapshot,
    ) -> Result<(), FixedCheckpointError> {
        if self.checkpoint_tainted {
            return Err(FixedCheckpointError::TaintedWorld);
        }
        if snapshot.world != self.world.id() {
            return Err(FixedCheckpointError::WrongWorld);
        }
        if snapshot.registration_generation != self.fixed_registration_generation {
            return Err(FixedCheckpointError::RegistrationsChanged);
        }
        self.check_rollback_message_buffers()?;
        self.capture_fixed_clock()?;
        let missing_settings = FixedCheckpointError::ResourceRestoreMismatch {
            resource: type_name::<RuntimeTimeSettings>(),
            reason: "missing resource",
        };
        if !self.world.contains_resource::<RuntimeTimeSettings>() {
            return Err(missing_settings);
        }
        for part in &snapshot.components {
            if let Some(entity) = part.first_despawned_owner(&self.world) {
                return Err(FixedCheckpointError::DespawnedEntity {
                    entity,
                    component: part.component_name,
                });
            }
            part.preflight(&self.world)?;
        }
        // Identify live fixed ownership before writing clock or player state.
        let extras: Vec<_> = snapshot
            .components
            .iter()
            .map(|part| part.extra_owners(&self.world))
            .collect();
        self.restore_fixed_clock(snapshot.clock)?;
        for clear in &self.clear_fixed_messages {
            clear(&mut self.world);
        }
        for restore in &snapshot.resources {
            restore(&mut self.world);
        }
        // Inserting a saved component can recreate one of its required components.
        for phase in [
            FixedRestorePhase::Write,
            FixedRestorePhase::Prune,
            FixedRestorePhase::Finalize,
        ] {
            for (part, extra) in snapshot.components.iter().zip(&extras) {
                if let Err(error) = (part.restore)(&mut self.world, phase, extra) {
                    self.checkpoint_tainted = true;
                    return Err(error);
                }
            }
        }
        // Apply after plugin finalizers so a plugin cannot turn policy pause into user intent.
        let Some(mut settings) = self.world.get_resource_mut::<RuntimeTimeSettings>() else {
            self.checkpoint_tainted = true;
            return Err(missing_settings);
        };
        let restored = settings.with_local_controls(
            snapshot.local_time.explicit_paused,
            snapshot.local_time.time_scale,
        );
        settings.set_if_neq(restored);
        // A later finalizer can invalidate a component that an earlier hook restored.
        // Only publish the generation after a read-only pass over the final world.
        let verified = snapshot
            .components
            .iter()
            .try_for_each(|part| part.verify(&self.world))
            .and_then(|()| {
                self.rollback_messages
                    .iter()
                    .try_for_each(|log| (log.verify)(&self.world))
            });
        if let Err(error) = verified {
            self.checkpoint_tainted = true;
            return Err(error);
        }
        self.world
            .get_resource_or_insert_with(FixedRestoreGeneration::default)
            .bump();
        Ok(())
    }

    fn check_rollback_message_buffers(&self) -> Result<(), FixedCheckpointError> {
        self.rollback_messages
            .iter()
            .try_for_each(|log| (log.validate)(&self.world))
    }

    /// Drives one tick through fixed input, fixed state transitions, simulation, and message
    /// commit. The host clocks, display intent, and service schedules stay outside this drive.
    pub fn step_fixed_simulation(
        &mut self,
        delta: Duration,
    ) -> Result<AppFrameOutcome, AppRunError> {
        self.step_fixed_simulation_batch(delta, NonZeroU32::MIN)
    }

    /// Drives an exact batch of fixed simulation ticks. The outcome describes the batch
    /// without publishing a display-frame status.
    pub fn step_fixed_simulation_batch(
        &mut self,
        delta: Duration,
        steps: NonZeroU32,
    ) -> Result<AppFrameOutcome, AppRunError> {
        if delta.is_zero() {
            return Err(FixedTimeError::ZeroStep.into());
        }
        self.start()?;
        if !self.fixed_tick_admitted() {
            return self.blocked_fixed_outcome();
        }
        let result = SimulationGuard::enter(self)
            .0
            .drive_simulation_ticks(delta, steps);
        result.map_err(|error| {
            AppRunError::managed_runtime_fault(&self.reporter.record(RuntimeFault::app(error)))
        })
    }

    pub(super) fn blocked_fixed_outcome(&mut self) -> Result<AppFrameOutcome, AppRunError> {
        let mut clock = *time::get::<FixedTime>(&self.world)?;
        let mut status = clock.finish_simulation(time::get::<RealTime>(&self.world)?.frame);
        status.fixed_steps = 0;
        status.simulation_paused = true;
        *time::get_mut::<crate::RuntimeFrameStatus>(&mut self.world)? = status;
        Ok(AppFrameOutcome { exit: None, status })
    }

    fn drive_simulation_ticks(
        &mut self,
        delta: Duration,
        steps: NonZeroU32,
    ) -> Result<AppFrameOutcome, AppRunError> {
        let frame = time::get::<RealTime>(&self.world)?.frame;
        let mut fixed = *time::get::<FixedTime>(&self.world)?;
        fixed.begin_simulation(delta, steps)?;
        #[cfg(feature = "telemetry")]
        let started_at = bevy_platform::time::Instant::now();
        #[cfg(feature = "telemetry")]
        crate::RuntimeTelemetry::open_fixed(&mut self.world);
        let host_exit = std::mem::take(&mut *time::get_mut::<AppExitRequests>(&mut self.world)?);
        let mut blocked = false;
        let result = (|| {
            for _ in 0..steps.get() {
                if !self.fixed_tick_admitted() {
                    blocked = true;
                    break;
                }
                self.run_fixed_tick(|world| {
                    fixed.advance_tick(delta);
                    *time::get_mut::<FixedTime>(world)? = fixed;
                    Ok(())
                })?;
                if time::get::<AppExitRequests>(&self.world)?
                    .requested()
                    .is_some()
                {
                    break;
                }
            }
            Ok::<_, AppRunError>(())
        })();
        let exit = self
            .world
            .get_resource_mut::<AppExitRequests>()
            .and_then(|mut resource| std::mem::replace(&mut *resource, host_exit).requested());
        let mut status = fixed.finish_simulation(frame);
        status.simulation_paused = blocked;
        #[cfg(feature = "telemetry")]
        crate::RuntimeTelemetry::finish(&mut self.world, started_at);
        let cleanup = time::get_mut::<FixedTime>(&mut self.world).map(|mut clock| *clock = fixed);
        self.world.clear_trackers();
        result?;
        cleanup?;
        Ok(AppFrameOutcome { exit, status })
    }
}
