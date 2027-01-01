use std::{
    any::{TypeId, type_name},
    fmt::Debug,
    hash::Hash,
};

use nara_ecs::{
    Component, Entity, Res, Resource, World, bevy_ecs::schedule::InternedScheduleLabel,
    query_including_disabled, schedule::ScheduleLabel,
};

use crate::{App, AppRunError, PluginError};

/// A value that can label a game state and its lifecycle schedules.
pub trait States: Clone + Debug + Eq + Hash + Send + Sync + 'static {}

impl<S: Clone + Debug + Eq + Hash + Send + Sync + 'static> States for S {}

/// Required inputs to a derived state. Use `State<S>` for one value or a tuple
/// of state types for multiple values. Missing inputs deactivate the result.
pub trait StateSet {
    type Values;
    fn sources() -> Vec<TypeId>;
    fn read(world: &World) -> Option<Self::Values>;
}

impl<S: States> StateSet for State<S> {
    type Values = S;
    fn sources() -> Vec<TypeId> {
        vec![TypeId::of::<S>()]
    }
    fn read(world: &World) -> Option<S> {
        Some(world.get_resource::<Self>()?.0.clone())
    }
}

macro_rules! state_set {
    ($($s:ident),+) => {
        impl<$($s: States),+> StateSet for ($($s,)+) {
            type Values = Self;
            fn sources() -> Vec<TypeId> { vec![$(TypeId::of::<$s>()),+] }
            fn read(world: &World) -> Option<Self> { Some(($(State::<$s>::read(world)?,)+)) }
        }
    };
}
state_set!(A);
state_set!(A, B);
state_set!(A, B, C);
state_set!(A, B, C, D);

/// A mutable state scoped to its sources. The initial value is used only on entry.
pub trait SubStates: States {
    type SourceStates: StateSet;
    fn should_exist(sources: <Self::SourceStates as StateSet>::Values) -> Option<Self>;
}

/// A read-only state. Its driver never installs or consumes a NextState resource.
pub trait ComputedStates: States {
    type SourceStates: StateSet;
    fn compute(sources: <Self::SourceStates as StateSet>::Values) -> Option<Self>;
}

/// Despawn this entity and its linked descendants after a successful OnExit schedule.
#[derive(Component, Clone, Debug, PartialEq, Eq)]
pub struct DespawnOnExit<S: States>(pub S);

/// Despawn this entity and its linked descendants before OnEnter, including initial entry.
#[derive(Component, Clone, Debug, PartialEq, Eq)]
pub struct DespawnOnEnter<S: States>(pub S);

fn despawn_matching<T: Component>(world: &mut World, matches: impl Fn(&T) -> bool) {
    if world.component_id::<T>().is_none() {
        return;
    }
    let entities: Vec<_> = query_including_disabled::<(Entity, &T), ()>(world)
        .iter(world)
        .filter_map(|(entity, tag)| matches(tag).then_some(entity))
        .collect();
    for entity in entities {
        // An earlier match may already have removed this entity through Children.
        if world.get_entity(entity).is_ok() {
            world.despawn(entity);
        }
    }
}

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
    fn apply(self: Box<Self>, app: &mut App) -> Result<bool, AppRunError>;
    fn restore(self: Box<Self>, world: &mut World);
}

struct StateChange<S>(S);

pub(crate) struct StateDriver {
    pub(super) checkpoint: Option<fn(&World) -> crate::FixedRestore>,
    state_type: TypeId,
    cadence: StateCadence,
    schedule_types: [TypeId; 2],
    sources: Vec<usize>,
    changed: bool,
    derive: Option<DeriveState>,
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
        self.begin_configuration_edit()?;
        if !self
            .state_drivers
            .iter()
            .any(|d| d.state_type == TypeId::of::<S>())
        {
            self.install_state(S::default(), StateCadence::Frame)?;
        }
        Ok(self)
    }

    /// Installs `S::default()` at fixed cadence if this state type is uninitialized.
    pub fn init_fixed_state<S: States + Default>(&mut self) -> Result<&mut Self, PluginError> {
        self.begin_configuration_edit()?;
        if !self
            .state_drivers
            .iter()
            .any(|d| d.state_type == TypeId::of::<S>())
        {
            self.install_state(S::default(), StateCadence::Fixed)?;
        }
        Ok(self)
    }

    /// Installs a state whose pending transition is applied once per unpaused frame.
    /// Reinserting before startup replaces the initial value and clears any queued change.
    /// A state already registered at fixed cadence is rejected.
    pub fn insert_state<S: States>(&mut self, initial: S) -> Result<&mut Self, PluginError> {
        self.begin_configuration_edit()?;
        self.install_state(initial, StateCadence::Frame)?;
        Ok(self)
    }

    /// Installs a state whose pending transition is applied once per fixed tick, after fixed
    /// input publication and before `FixedUpdate`. The initial `OnEnter` runs at startup.
    /// Reinserting before startup replaces the initial value and clears any queued change.
    /// A state already registered at frame cadence is rejected.
    pub fn insert_fixed_state<S: States>(&mut self, initial: S) -> Result<&mut Self, PluginError> {
        self.begin_configuration_edit()?;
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
            if driver.derive.is_some() {
                return Err(invalid_registration::<S>("cannot replace a derived state"));
            }
            if driver.cadence != cadence {
                return Err(PluginError::StateCadenceConflict {
                    state: type_name::<S>(),
                });
            }
        } else {
            self.register_driver::<S>(cadence, Vec::new(), None, true);
        }
        self.world.insert_resource(State(initial));
        self.world.insert_resource(NextState::<S>::default());
        Ok(())
    }

    /// Register after all sources. They must share one cadence, which the sub-state inherits.
    pub fn add_sub_state<S: SubStates>(&mut self) -> Result<&mut Self, PluginError> {
        self.register_derived::<S, S::SourceStates>(
            |app| {
                let initial = S::SourceStates::read(&app.world).and_then(S::should_exist);
                if initial.is_some() && app.world.contains_resource::<State<S>>() {
                    return Ok(false);
                }
                publish(app, initial, true)
            },
            true,
        )
    }

    /// Register after all sources. Recompute once per boundary with changed inputs.
    pub fn add_computed_state<S: ComputedStates>(&mut self) -> Result<&mut Self, PluginError> {
        self.register_derived::<S, S::SourceStates>(
            |app| {
                let value = S::SourceStates::read(&app.world).and_then(S::compute);
                publish(app, value, false)
            },
            false,
        )
    }

    fn register_derived<S: States, T: StateSet>(
        &mut self,
        derive: DeriveState,
        mutable: bool,
    ) -> Result<&mut Self, PluginError> {
        self.begin_configuration_edit()?;
        if self
            .state_drivers
            .iter()
            .any(|d| d.state_type == TypeId::of::<S>())
        {
            return Err(invalid_registration::<S>("state already registered"));
        }
        let mut sources = Vec::new();
        let mut cadence = StateCadence::Frame;
        for source in T::sources() {
            let index = self
                .state_drivers
                .iter()
                .position(|d| d.state_type == source)
                .ok_or_else(|| invalid_registration::<S>("register all source states first"))?;
            let source_cadence = self.state_drivers[index].cadence;
            if !sources.is_empty() && cadence != source_cadence {
                return Err(invalid_registration::<S>(
                    "derived sources must share one state cadence",
                ));
            }
            cadence = source_cadence;
            sources.push(index);
        }
        self.world.remove_resource::<NextState<S>>();
        self.register_driver::<S>(cadence, sources, Some(derive), mutable);
        Ok(self)
    }

    fn register_driver<S: States>(
        &mut self,
        cadence: StateCadence,
        sources: Vec<usize>,
        derive: Option<DeriveState>,
        mutable: bool,
    ) {
        let driver = StateDriver {
            checkpoint: (cadence == StateCadence::Fixed)
                .then_some(crate::fixed_checkpoint::capture_state::<S>),
            state_type: TypeId::of::<S>(),
            cadence,
            sources,
            derive,
            changed: false,
            schedule_types: [TypeId::of::<OnEnter<S>>(), TypeId::of::<OnExit<S>>()],
            enter_initial: enter_initial::<S>,
            snapshot_pending: if mutable {
                snapshot_pending::<S>
            } else {
                |_| None
            },
        };
        for (label, execution) in &mut self.schedule_execution {
            if driver.owns_schedule_type((**label).type_id()) {
                execution.mark_lifecycle();
            }
        }
        if driver.checkpoint.is_some() {
            self.fixed_registration_generation += 1;
        }
        self.state_drivers.push(driver);
    }

    pub(crate) fn enter_initial_states(&mut self) -> Result<(), AppRunError> {
        for index in 0..self.state_drivers.len() {
            if let Some(derive) = self.state_drivers[index].derive {
                derive(self)?;
            } else {
                (self.state_drivers[index].enter_initial)(self)?;
            }
        }
        Ok(())
    }

    pub(crate) fn transition_states(&mut self, cadence: StateCadence) -> Result<(), AppRunError> {
        // Snapshot only real requests. Lifecycle hooks cannot enqueue work for this pass.
        let mut pending = Vec::new();
        for (index, driver) in self.state_drivers.iter_mut().enumerate().rev() {
            driver.changed = false;
            if driver.cadence == cadence
                && let Some(change) = (driver.snapshot_pending)(&mut self.world)
            {
                pending.push((index, change));
            }
        }
        for index in 0..self.state_drivers.len() {
            let driver = &self.state_drivers[index];
            let refresh = driver.derive.filter(|_| {
                driver.cadence == cadence
                    && driver
                        .sources
                        .iter()
                        .any(|&i| self.state_drivers[i].changed)
            });
            let result = if let Some(derive) = refresh {
                derive(self)
            } else {
                Ok(false)
            };
            let result = result.and_then(|changed| {
                if pending.last().is_some_and(|(i, _)| *i == index) {
                    let (_, change) = pending.pop().unwrap();
                    // An exiting sub-state discards its old session's request.
                    if !changed {
                        return change.apply(self);
                    }
                }
                Ok(changed)
            });
            match result {
                Ok(changed) => self.state_drivers[index].changed = changed,
                Err(error) => {
                    for (_, change) in pending {
                        change.restore(&mut self.world);
                    }
                    return Err(error);
                }
            }
        }
        Ok(())
    }
}

type DeriveState = fn(&mut App) -> Result<bool, AppRunError>;

fn invalid_registration<S>(reason: &'static str) -> PluginError {
    PluginError::InvalidStateRegistration {
        state: type_name::<S>(),
        reason,
    }
}

fn publish<S: States>(app: &mut App, next: Option<S>, mutable: bool) -> Result<bool, AppRunError> {
    let current = app.world.get_resource::<State<S>>().map(State::get);
    if current == next.as_ref() {
        return Ok(false);
    }
    if let Some(previous) = current.cloned() {
        app.frame_schedule(OnExit(previous.clone()))?;
        despawn_matching::<DespawnOnExit<S>>(&mut app.world, |tag| tag.0 == previous);
    }
    if let Some(value) = next {
        if mutable {
            app.world.init_resource::<NextState<S>>();
        }
        app.world.insert_resource(State(value.clone()));
        enter_state(app, value)?;
    } else {
        app.world.remove_resource::<State<S>>();
        app.world.remove_resource::<NextState<S>>();
    }
    Ok(true)
}

fn enter_initial<S: States>(app: &mut App) -> Result<(), AppRunError> {
    if let Some(state) = app.world.get_resource::<State<S>>() {
        let initial = state.0.clone();
        enter_state(app, initial)?;
    }
    Ok(())
}

fn enter_state<S: States>(app: &mut App, next: S) -> Result<(), AppRunError> {
    despawn_matching::<DespawnOnEnter<S>>(&mut app.world, |tag| tag.0 == next);
    app.frame_schedule(OnEnter(next))
}

fn snapshot_pending<S: States>(world: &mut World) -> Option<Box<dyn PendingTransition>> {
    let mut pending = world.get_resource_mut::<NextState<S>>()?;
    pending.0.as_ref()?;
    Some(Box::new(StateChange(pending.0.take()?)))
}

impl<S: States> PendingTransition for StateChange<S> {
    fn apply(self: Box<Self>, app: &mut App) -> Result<bool, AppRunError> {
        if !app.world.contains_resource::<State<S>>() {
            self.restore(&mut app.world);
            return Ok(false);
        }
        let result = publish(app, Some(self.0.clone()), true);
        if result.is_err()
            && app
                .world
                .get_resource::<State<S>>()
                .is_some_and(|current| current.0 != self.0)
        {
            self.restore(&mut app.world);
        }
        result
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

    use super::{App, NextState, OnEnter, OnExit, State};
    use crate::prelude::{DespawnOnEnter, DespawnOnExit, in_state};

    #[test]
    fn state_cleanup_includes_disabled_entities_and_linked_descendants() {
        use nara_ecs::{ChildOf, Disabled};

        let mut app = App::new();
        app.insert_state("menu").unwrap();
        let world = app.world_mut().unwrap();
        let initial = world.spawn(DespawnOnEnter("menu")).id();
        let menu = world.spawn(DespawnOnExit("menu")).id();
        let child = world.spawn((ChildOf(menu), DespawnOnExit("menu"))).id();
        let grandchild = world.spawn(ChildOf(child)).id();
        let loading = world.spawn((Disabled, DespawnOnEnter("play"))).id();
        let label = world.spawn(ChildOf(loading)).id();
        let keep = world
            .spawn((DespawnOnEnter("end"), DespawnOnExit("play")))
            .id();
        world.resource_mut::<NextState<&str>>().set("menu");
        app.update_with_delta(Duration::ZERO).unwrap();
        assert!(app.world().get_entity(initial).is_err());
        for id in [menu, child, grandchild, loading, label, keep] {
            assert!(app.world().get_entity(id).is_ok());
        }
        app.world_mut()
            .unwrap()
            .resource_mut::<NextState<&str>>()
            .set("play");
        app.update_with_delta(Duration::ZERO).unwrap();
        for id in [menu, child, grandchild, loading, label] {
            assert!(app.world().get_entity(id).is_err());
        }
        assert!(app.world().get_entity(keep).is_ok());
    }

    #[derive(Default, Resource)]
    struct Runs(u32);

    #[test]
    fn fixed_cleanup_runs_between_exit_and_entry_hooks() {
        let mut app = App::new();
        app.init_fixed_state::<u8>().unwrap();
        let world = app.world_mut().unwrap();
        let exiting = world.spawn(DespawnOnExit(0u8)).id();
        let entering = world.spawn(DespawnOnEnter(1u8)).id();
        world.resource_mut::<NextState<u8>>().set(1);
        app.add_systems(OnExit(0u8), move |world: &mut World| {
            assert!(world.get_entity(exiting).is_ok());
            assert!(world.get_entity(entering).is_ok());
        })
        .unwrap();
        app.add_systems(OnEnter(1u8), move |world: &mut World| {
            assert!(world.get_entity(exiting).is_err());
            assert!(world.get_entity(entering).is_err());
            world.spawn(DespawnOnEnter(1u8));
        })
        .unwrap();
        app.step_fixed(Duration::from_millis(16)).unwrap();
        let world = app.world_mut().unwrap();
        assert_eq!(world.query::<&DespawnOnEnter<u8>>().iter(world).count(), 1);
        assert!(world.get_entity(entering).is_err());
    }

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
        let keep = world.spawn(DespawnOnExit(First(0))).id();
        world.resource_mut::<NextState<First>>().set(First(1));
        world.resource_mut::<NextState<Second>>().set(Second(1));
        assert!(app.step_fixed(Duration::from_millis(16)).is_err());
        let world = app.world();
        assert!(world.get_entity(keep).is_ok());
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

impl App {
    /// Fixed state drivers whose snapshots require canonical network encoders.
    pub fn fixed_state_types(&self) -> impl Iterator<Item = TypeId> + '_ {
        self.state_drivers
            .iter()
            .filter(|d| d.checkpoint.is_some())
            .map(|d| d.state_type)
    }
}

#[cfg(test)]
mod derived_tests;
