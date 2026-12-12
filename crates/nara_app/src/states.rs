use std::{
    any::{TypeId, type_name},
    fmt::Debug,
    hash::Hash,
};

use nara_ecs::{Res, Resource, bevy_ecs::schedule::InternedScheduleLabel, schedule::ScheduleLabel};

use crate::{App, AppRunError, PluginError};

/// A value that can label a game state and its lifecycle schedules.
pub trait States: Clone + Debug + Eq + Hash + Send + Sync + 'static {}

impl<S: Clone + Debug + Eq + Hash + Send + Sync + 'static> States for S {}

/// The published state for one state type.
#[derive(Debug, Clone, Resource)]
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
#[derive(Debug, Clone, Resource)]
pub struct NextState<S: States>(Option<S>);

impl<S: States> Default for NextState<S> {
    fn default() -> Self {
        Self(None)
    }
}

impl<S: States> NextState<S> {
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
/// After this schedule, the app applies pending changes in state registration order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, ScheduleLabel)]
pub struct StateTransition;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum StateCadence {
    Frame,
    Fixed,
}

pub(crate) struct StateDriver {
    state_type: TypeId,
    cadence: StateCadence,
    schedule_types: [TypeId; 2],
    enter_initial: fn(&mut App) -> Result<(), AppRunError>,
    apply_pending: fn(&mut App) -> Result<(), AppRunError>,
}

impl StateDriver {
    pub(crate) fn owns_schedule_type(&self, label_type: TypeId) -> bool {
        self.schedule_types.contains(&label_type)
    }
}

impl App {
    pub(crate) fn is_state_schedule(&self, label: InternedScheduleLabel) -> bool {
        self.state_drivers
            .iter()
            .any(|driver| driver.owns_schedule_type((*label).type_id()))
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
                state_type,
                cadence,
                schedule_types: [TypeId::of::<OnEnter<S>>(), TypeId::of::<OnExit<S>>()],
                enter_initial: enter_initial::<S>,
                apply_pending: apply_pending::<S>,
            };
            for (label, execution) in &self.schedule_execution {
                if driver.owns_schedule_type((**label).type_id()) {
                    execution.protect_lifecycle();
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
        for index in 0..self.state_drivers.len() {
            let driver = &self.state_drivers[index];
            if driver.cadence == cadence {
                (driver.apply_pending)(self)?;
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

fn apply_pending<S: States>(app: &mut App) -> Result<(), AppRunError> {
    let Some(next) = app
        .world
        .get_resource_mut::<NextState<S>>()
        .and_then(|mut pending| {
            pending.0.as_ref()?;
            pending.0.take()
        })
    else {
        return Ok(());
    };
    let Some(current) = app.world.get_resource::<State<S>>() else {
        return Ok(());
    };
    if current.0 == next {
        return Ok(());
    }
    app.frame_schedule(OnExit(current.0.clone()))?;
    app.world.insert_resource(State(next.clone()));
    app.frame_schedule(OnEnter(next))
}

#[cfg(test)]
mod tests {
    use nara_ecs::{IntoScheduleConfigs, ResMut, Resource, Schedule, World};

    use super::State;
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
}
