use std::{num::NonZeroU32, time::Duration};

use nara_ecs::{
    Res, ResMut, Resource, World,
    bevy_ecs::{
        message::{Message, Messages},
        world::WorldId,
    },
};
use thiserror::Error;

use crate::{
    App, AppExitRequests, AppFrameOutcome, AppRunError, FixedClockSnapshot, FixedMessageCleanup,
    FixedMessageCommit, FixedTime, NextState, PluginError, RealTime, RuntimeFault, State, States,
    time,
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
}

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
    events: Vec<M>,
}

impl<M: Message> FixedEventLog<M> {
    pub fn at(&self, tick: u64) -> &[M] {
        if self.tick == Some(tick) {
            &self.events
        } else {
            &[]
        }
    }
}

type RestoreResource = Box<dyn Fn(&mut World) + Send + Sync>;
pub(super) type CaptureResource = fn(&World) -> RestoreResource;

pub(super) fn capture_resource<R: Resource + Clone>(world: &World) -> RestoreResource {
    let saved = world.get_resource::<R>().cloned();
    Box::new(move |world| {
        if let Some(value) = &saved {
            world.insert_resource(value.clone());
        } else {
            world.remove_resource::<R>();
        }
    })
}

/// Same-world checkpoint of the fixed clock, all installed fixed states, and registered
/// tick-keyed event logs. Capture it after the fixed schedule and message commit complete.
pub struct FixedTimelineSnapshot {
    world: WorldId,
    clock: FixedClockSnapshot,
    resources: Vec<RestoreResource>,
}

impl App {
    /// Finishes startup and initial state entry independently of driving a frame or tick.
    pub fn initialize_simulation(&mut self) -> Result<(), AppRunError> {
        self.start().map(|_| ())
    }

    pub fn capture_fixed_clock(&self) -> Result<FixedClockSnapshot, FixedCheckpointError> {
        let time = self
            .world
            .get_resource()
            .ok_or(FixedCheckpointError::MissingClock)?;
        FixedClockSnapshot::capture(time).ok_or(FixedCheckpointError::ActiveFrame)
    }

    pub fn restore_fixed_clock(
        &mut self,
        snapshot: FixedClockSnapshot,
    ) -> Result<(), FixedCheckpointError> {
        self.capture_fixed_clock()?;
        *self.world.resource_mut::<FixedTime>() = *snapshot.time();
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
        self.world.insert_resource(snapshot.current.clone());
        self.world.insert_resource(snapshot.pending.clone());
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
                events: Vec::new(),
            });
            self.fixed_resource_checkpoints
                .push(capture_resource::<FixedEventLog<M>>);
            self.add_systems(
                FixedMessageCleanup,
                (|time: Res<FixedTime>,
                  messages: Res<Messages<M>>,
                  mut log: ResMut<FixedEventLog<M>>| {
                    log.tick = Some(time.tick());
                    log.events.clear();
                    log.events
                        .extend(messages.iter_current_update_messages().cloned());
                })
                .in_set(FixedMessageCommit::Capture),
            )?;
        }
        Ok(self)
    }

    pub fn capture_fixed_timeline(&self) -> Result<FixedTimelineSnapshot, FixedCheckpointError> {
        Ok(FixedTimelineSnapshot {
            world: self.world.id(),
            clock: self.capture_fixed_clock()?,
            resources: self
                .fixed_resource_checkpoints
                .iter()
                .map(|capture| capture(&self.world))
                .collect(),
        })
    }

    /// Rewinds the fixed timeline and discards messages from the abandoned execution. Fixed
    /// message IDs stay monotonic and restorable gameplay reads from [`FixedEventLog`] by tick.
    pub fn restore_fixed_timeline(
        &mut self,
        snapshot: &FixedTimelineSnapshot,
    ) -> Result<(), FixedCheckpointError> {
        if snapshot.world != self.world.id() {
            return Err(FixedCheckpointError::WrongWorld);
        }
        self.restore_fixed_clock(snapshot.clock)?;
        for clear in &self.clear_fixed_messages {
            clear(&mut self.world);
        }
        for restore in &snapshot.resources {
            restore(&mut self.world);
        }
        Ok(())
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
        self.start()?;
        let result = self.drive_simulation_ticks(delta, steps);
        result.map_err(|error| {
            AppRunError::managed_runtime_fault(&self.reporter.record(RuntimeFault::app(error)))
        })
    }

    fn drive_simulation_ticks(
        &mut self,
        delta: Duration,
        steps: NonZeroU32,
    ) -> Result<AppFrameOutcome, AppRunError> {
        let frame = time::get::<RealTime>(&self.world)?.frame;
        let mut fixed = *time::get::<FixedTime>(&self.world)?;
        fixed.begin_simulation(delta, steps)?;
        let host_exit = std::mem::take(&mut *time::get_mut::<AppExitRequests>(&mut self.world)?);
        let result = (|| {
            for _ in 0..steps.get() {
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
        let status = fixed.finish_simulation(frame);
        *time::get_mut::<FixedTime>(&mut self.world)? = fixed;
        self.world.clear_trackers();
        result?;
        Ok(AppFrameOutcome { exit, status })
    }
}
