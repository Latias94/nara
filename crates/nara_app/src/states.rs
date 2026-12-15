use std::{
    any::{TypeId, type_name},
    fmt::Debug,
    hash::Hash,
};

use nara_ecs::{
    Res, Resource, World, bevy_ecs::schedule::InternedScheduleLabel, schedule::ScheduleLabel,
};

use crate::{App, AppRunError, PluginError};

/// A value that can label a game state and its lifecycle schedules.
pub trait States: Clone + Debug + Eq + Hash + Send + Sync + 'static {}

impl<S: Clone + Debug + Eq + Hash + Send + Sync + 'static> States for S {}

/// The published state for one state type.
#[derive(Debug, Clone, PartialEq, Eq, Resource)]
pub struct State<S: States>(S);

impl<S: States> State<S> {
    #[must_use]
    pub const fn get(&self) -> &S {
        &self.0
    }
}

/// Runs a system only when the published state matches. An uninstalled state never matches.
pub fn in_state<S: States>(state: S) -> impl Fn(Option<Res<State<S>>>) -> bool + Clone {
    move |current| current.is_some_and(|current| *current.get() == state)
}

/// A pending change applied at the next state transition boundary.
#[derive(Debug, Clone, PartialEq, Eq, Resource)]
pub struct NextState<S: States>(Option<S>);

impl<S: States> Default for NextState<S> {
    fn default() -> Self {
        Self(None)
    }
}

impl<S: States> NextState<S> {
    /// The requested value, if a transition is pending.
    pub const fn get(&self) -> Option<&S> {
        self.0.as_ref()
    }

    /// Replaces the pending state change.
    pub fn set(&mut self, next: S) {
        self.0 = Some(next);
    }

    /// Cancels a pending state change.
    pub fn clear(&mut self) {
        self.0 = None;
    }
}

/// Runs after startup for the initial value and after `State` changes to this value.
#[derive(Clone, Debug, PartialEq, Eq, Hash, ScheduleLabel)]
pub struct OnEnter<S: States>(pub S);

/// Runs before `State` changes away from this value.
#[derive(Clone, Debug, PartialEq, Eq, Hash, ScheduleLabel)]
pub struct OnExit<S: States>(pub S);

/// Prepares state changes before fixed simulation on unpaused frames and exact steps.
/// After this schedule, the app snapshots all pending frame changes and applies them in state
/// registration order. Changes queued by `OnExit` or `OnEnter` wait for the next boundary of
/// their state's cadence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, ScheduleLabel)]
pub struct StateTransition;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum StateCadence {
    Frame,
    Fixed,
}

trait PendingTransition {
    fn apply(self: Box<Self>, app: &mut App) -> Result<(), AppRunError>;
    fn restore(self: Box<Self>, world: &mut World);
}

struct StateChange<S>(S);

pub(crate) struct StateDriver {
    pub(super) checkpoint: Option<fn(&World) -> crate::FixedRestore>,
    state_type: TypeId,
    cadence: StateCadence,
    schedule_types: [TypeId; 2],
    enter_initial: fn(&mut App) -> Result<(), AppRunError>,
    snapshot_pending: fn(&mut World) -> Option<Box<dyn PendingTransition>>,
}

impl StateDriver {
    pub(crate) fn owns_schedule_type(&self, label_type: TypeId) -> bool {
        self.schedule_types.contains(&label_type)
    }
}

pub(super) fn is_state_schedule(drivers: &[StateDriver], label: InternedScheduleLabel) -> bool {
    let label_type = (*label).type_id();
    drivers
        .iter()
        .any(|driver| driver.owns_schedule_type(label_type))
}

impl App {
    pub(super) fn has_fixed_state<S: States>(&self) -> bool {
        self.state_drivers.iter().any(|driver| {
            driver.state_type == TypeId::of::<S>() && driver.cadence == StateCadence::Fixed
        })
    }

    pub(crate) fn is_state_schedule(&self, label: InternedScheduleLabel) -> bool {
        is_state_schedule(&self.state_drivers, label)
    }

    /// Installs `S::default()` at frame cadence unless this state type is already initialized.
    /// An existing state keeps its value, queued change, and cadence.
    pub fn init_state<S: States + Default>(&mut self) -> Result<&mut Self, PluginError> {
        self.check_configuration()?;
        if !self.world.contains_resource::<State<S>>() {
            self.install_state(S::default(), StateCadence::Frame)?;
        }
        Ok(self)
    }

    /// Installs `S::default()` at fixed cadence if this state type is uninitialized.
    pub fn init_fixed_state<S: States + Default>(&mut self) -> Result<&mut Self, PluginError> {
        self.check_configuration()?;
        if !self.world.contains_resource::<State<S>>() {
            self.install_state(S::default(), StateCadence::Fixed)?;
        }
        Ok(self)
    }

    /// Installs a state whose pending transition is applied once per unpaused frame.
    /// Reinserting before startup replaces the initial value and clears any queued change.
    /// A state already registered at fixed cadence is rejected.
    pub fn insert_state<S: States>(&mut self, initial: S) -> Result<&mut Self, PluginError> {
        self.check_configuration()?;
        self.install_state(initial, StateCadence::Frame)?;
        Ok(self)
    }

    /// Installs a state whose pending transition is applied once per fixed tick, after fixed
    /// input publication and before `FixedUpdate`. The initial `OnEnter` runs at startup.
    /// Reinserting before startup replaces the initial value and clears any queued change.
    /// A state already registered at frame cadence is rejected.
    pub fn insert_fixed_state<S: States>(&mut self, initial: S) -> Result<&mut Self, PluginError> {
        self.check_configuration()?;
        self.install_state(initial, StateCadence::Fixed)?;
        Ok(self)
    }

    fn install_state<S: States>(
        &mut self,
        initial: S,
        cadence: StateCadence,
    ) -> Result<(), PluginError> {
        let state_type = TypeId::of::<S>();
        if let Some(driver) = self
            .state_drivers
            .iter()
            .find(|driver| driver.state_type == state_type)
        {
            if driver.cadence != cadence {
                return Err(PluginError::StateCadenceConflict {
                    state: type_name::<S>(),
                });
            }
        } else {
            let driver = StateDriver {
                checkpoint: (cadence == StateCadence::Fixed)
                    .then_some(crate::fixed_checkpoint::capture_state::<S>),
                state_type,
                cadence,
                schedule_types: [TypeId::of::<OnEnter<S>>(), TypeId::of::<OnExit<S>>()],
                enter_initial: enter_initial::<S>,
                snapshot_pending: snapshot_pending::<S>,
            };
            for (label, execution) in &mut self.schedule_execution {
                if driver.owns_schedule_type((**label).type_id()) {
                    execution.mark_lifecycle();
                }
            }
            self.state_drivers.push(driver);
        }
        self.world.insert_resource(State(initial));
        self.world.insert_resource(NextState::<S>::default());
        Ok(())
    }

    pub(crate) fn enter_initial_states(&mut self) -> Result<(), AppRunError> {
        for index in 0..self.state_drivers.len() {
            (self.state_drivers[index].enter_initial)(self)?;
        }
        Ok(())
    }

    pub(crate) fn transition_states(&mut self, cadence: StateCadence) -> Result<(), AppRunError> {
        let pending: Vec<_> = self
            .state_drivers
            .iter()
            .filter(|driver| driver.cadence == cadence)
            .filter_map(|driver| (driver.snapshot_pending)(&mut self.world))
            .collect();
        let mut pending = pending.into_iter();
        while let Some(change) = pending.next() {
            if let Err(error) = change.apply(self) {
                for unattempted in pending {
                    unattempted.restore(&mut self.world);
                }
                return Err(error);
            }
        }
        Ok(())
    }
}

fn enter_initial<S: States>(app: &mut App) -> Result<(), AppRunError> {
    if let Some(state) = app.world.get_resource::<State<S>>() {
        app.frame_schedule(OnEnter(state.0.clone()))?;
    }
    Ok(())
}

fn snapshot_pending<S: States>(world: &mut World) -> Option<Box<dyn PendingTransition>> {
    let mut pending = world.get_resource_mut::<NextState<S>>()?;
    pending.0.as_ref()?;
    Some(Box::new(StateChange(pending.0.take()?)))
}

impl<S: States> PendingTransition for StateChange<S> {
    fn apply(self: Box<Self>, app: &mut App) -> Result<(), AppRunError> {
        let Some(current) = app.world.get_resource::<State<S>>() else {
            self.restore(&mut app.world);
            return Ok(());
        };
        if current.0 == self.0 {
            return Ok(());
        }
        if let Err(error) = app.frame_schedule(OnExit(current.0.clone())) {
            self.restore(&mut app.world);
            return Err(error);
        }
        app.world.insert_resource(State(self.0.clone()));
        app.frame_schedule(OnEnter(self.0))
    }

    fn restore(self: Box<Self>, world: &mut World) {
        // Hooks may already have replaced this request with a newer one.
        if let Some(mut pending) = world.get_resource_mut::<NextState<S>>()
            && pending.0.is_none()
        {
            pending.0 = Some(self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use nara_ecs::{
        IntoScheduleConfigs, ResMut, Resource, Schedule, World, bevy_ecs::error::BevyError,
    };

    use super::{App, NextState, OnExit, State};
    use crate::prelude::in_state;

    #[derive(Default, Resource)]
    struct Runs(u32);

    #[test]
    fn in_state_skips_missing_and_different_states() {
        let mut world = World::new();
        world.init_resource::<Runs>();
        let mut schedule = Schedule::default();
        schedule.add_systems((|mut runs: ResMut<Runs>| runs.0 += 1).run_if(in_state("play")));
        schedule.run(&mut world);
        assert_eq!(world.resource::<Runs>().0, 0);
        world.insert_resource(State("menu"));
        schedule.run(&mut world);
        assert_eq!(world.resource::<Runs>().0, 0);
        world.insert_resource(State("play"));
        schedule.run(&mut world);
        assert_eq!(world.resource::<Runs>().0, 1);
    }

    #[test]
    fn failed_exit_preserves_the_unapplied_snapshot() {
        #[derive(Clone, Debug, Hash, PartialEq, Eq)]
        struct First(u8);
        #[derive(Clone, Debug, Hash, PartialEq, Eq)]
        struct Second(u8);

        let mut app = App::new();
        app.insert_fixed_state(First(0)).unwrap();
        app.insert_fixed_state(Second(0)).unwrap();
        app.add_systems(OnExit(First(0)), || -> Result<(), BevyError> {
            Err(BevyError::error(std::io::Error::other("exit hook failed")))
        })
        .unwrap();
        let world = app.world_mut().unwrap();
        world.resource_mut::<NextState<First>>().set(First(1));
        world.resource_mut::<NextState<Second>>().set(Second(1));
        assert!(app.step_fixed(Duration::from_millis(16)).is_err());
        let world = app.world();
        assert_eq!(world.resource::<State<First>>().get(), &First(0));
        assert_eq!(world.resource::<State<Second>>().get(), &Second(0));
        assert_eq!(
            world.resource::<NextState<First>>().0.as_ref(),
            Some(&First(1))
        );
        assert_eq!(
            world.resource::<NextState<Second>>().0.as_ref(),
            Some(&Second(1))
        );
    }
}
