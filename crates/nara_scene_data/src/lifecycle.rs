use std::{
    collections::{BTreeSet, btree_set},
    fmt,
    iter::Map,
    time::Duration,
};

use nara_app::{App, CoreStage, FixedTime, PluginError, RealTime, VirtualTime};
use nara_core::{Timer, TimerMode};
use nara_ecs::{
    Commands, Component, Entity, IntoScheduleConfigs, Query, Res, Resource, SystemParam,
};

use crate::spatial::{SpatialFixedSet, SpatialRestoreSet};

/// Rollback drivers install this policy to preserve entity identities across restores.
/// Fixed timers still advance and publish completion. Recycle expired entities only once
/// they are outside the retained checkpoint window.
#[derive(Resource, Default)]
pub struct RetainExpiredFixedEntities;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
enum DespawnClock {
    Virtual,
    Real,
    Fixed,
}

/// Despawns the entity automatically once its countdown expires.
/// With [`RetainExpiredFixedEntities`], fixed expiry only marks the timer finished.
///
/// Uses [`VirtualTime`] by default so gameplay lifetimes pause with the simulation clock.
/// Call [`Self::with_fixed_time`] for lifetimes driven by fixed simulation ticks.
/// Call [`Self::with_real_time`] for UI or menu lifetimes that should keep ticking while paused.
#[derive(Component, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct DespawnAfter {
    timer: Timer,
    clock: DespawnClock,
}

impl DespawnAfter {
    #[must_use]
    pub const fn new(duration: Duration) -> Self {
        Self {
            timer: Timer::new(duration, TimerMode::Once),
            clock: DespawnClock::Virtual,
        }
    }

    #[must_use]
    pub fn from_seconds(seconds: f32) -> Self {
        Self {
            timer: Timer::from_seconds(seconds, TimerMode::Once),
            clock: DespawnClock::Virtual,
        }
    }

    /// Selects real time when enabled. Disabling the selected real clock restores virtual time.
    #[must_use]
    pub const fn with_real_time(mut self, use_real_time: bool) -> Self {
        if use_real_time {
            self.clock = DespawnClock::Real;
        } else if self.uses_real_time() {
            self.clock = DespawnClock::Virtual;
        }
        self
    }

    #[must_use]
    pub const fn uses_real_time(&self) -> bool {
        matches!(self.clock, DespawnClock::Real)
    }

    /// Selects fixed time when enabled. Disabling the selected fixed clock restores virtual time.
    #[must_use]
    pub const fn with_fixed_time(mut self, use_fixed_time: bool) -> Self {
        if use_fixed_time {
            self.clock = DespawnClock::Fixed;
        } else if self.uses_fixed_time() {
            self.clock = DespawnClock::Virtual;
        }
        self
    }

    #[must_use]
    pub const fn uses_fixed_time(&self) -> bool {
        matches!(self.clock, DespawnClock::Fixed)
    }

    #[must_use]
    pub fn remaining(&self) -> Duration {
        self.timer.remaining()
    }

    #[must_use]
    pub const fn timer(&self) -> &Timer {
        &self.timer
    }

    pub fn timer_mut(&mut self) -> &mut Timer {
        &mut self.timer
    }
}

impl nara_app::FixedCheckpoint for DespawnAfter {
    const KEY: &'static str = "nara.despawn-after.v1";
    fn same_fixed_state(&self, saved: &Self) -> bool {
        self == saved
    }
    fn fixed(&self) -> bool {
        self.uses_fixed_time()
    }
    fn encode(&self, _: &nara_ecs::World, _: Entity, out: &mut nara_app::FixedBytes<'_>) {
        out.duration(self.timer.duration());
        out.duration(self.timer.elapsed());
        out.flag(self.timer.mode() == TimerMode::Repeating);
        out.flag(self.timer.paused());
        out.flag(self.timer.finished());
        out.u64(self.timer.times_finished_this_tick().into());
    }
}

#[derive(Resource, Default)]
struct DespawnSystems;

pub(crate) fn install_despawn_systems(app: &mut App) -> Result<(), PluginError> {
    if app.world().contains_resource::<DespawnSystems>() {
        return Ok(());
    }
    app.register_fixed_checkpoint::<DespawnAfter>()?
        .add_systems(CoreStage::First, despawn_real)?
        .add_systems(
            CoreStage::FixedUpdate,
            despawn_fixed.in_set(SpatialFixedSet::Despawn),
        )?
        .add_systems(
            CoreStage::PostUpdate,
            despawn_virtual.in_set(SpatialRestoreSet::Despawn),
        )?
        .init_resource::<DespawnSystems>()?;
    Ok(())
}

#[derive(SystemParam)]
struct Lifetimes<'w, 's> {
    retain: Option<Res<'w, RetainExpiredFixedEntities>>,
    commands: Commands<'w, 's>,
    query: Query<'w, 's, (Entity, &'static mut DespawnAfter)>,
}

impl Lifetimes<'_, '_> {
    fn tick(&mut self, delta: Duration, uses_clock: impl Fn(&DespawnAfter) -> bool) {
        for (entity, mut lifetime) in &mut self.query {
            if uses_clock(&lifetime)
                && lifetime.timer.tick(delta).finished()
                && !(lifetime.uses_fixed_time() && self.retain.is_some())
            {
                self.commands.entity(entity).despawn();
            }
        }
    }
}

fn despawn_real(time: Res<RealTime>, mut lifetimes: Lifetimes) {
    lifetimes.tick(time.delta, DespawnAfter::uses_real_time);
}

fn despawn_fixed(time: Res<FixedTime>, mut lifetimes: Lifetimes) {
    lifetimes.tick(time.delta(), DespawnAfter::uses_fixed_time);
}

fn despawn_virtual(time: Res<VirtualTime>, mut lifetimes: Lifetimes) {
    lifetimes.tick(time.delta, |lifetime| {
        !lifetime.uses_real_time() && !lifetime.uses_fixed_time()
    });
}

/// Lightweight set of string tags attached to an entity for gameplay grouping and queries.
#[derive(Component, Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(nara_reflect::Schema))]
#[cfg_attr(
    feature = "schema",
    schema(
        id = "nara.Tags",
        version = 1,
        group = "Gameplay",
        transparent,
        default,
        authoring_initial
    )
)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Tags(BTreeSet<String>);

impl Tags {
    #[must_use]
    pub fn new() -> Self {
        Self(BTreeSet::new())
    }

    #[must_use]
    pub fn single(tag: impl Into<String>) -> Self {
        let mut tags = Self::new();
        tags.insert(tag);
        tags
    }

    #[must_use]
    pub fn with_tag(mut self, tag: impl Into<String>) -> Self {
        self.insert(tag);
        self
    }

    pub fn insert(&mut self, tag: impl Into<String>) -> bool {
        self.0.insert(tag.into())
    }

    pub fn remove(&mut self, tag: &str) -> bool {
        self.0.remove(tag)
    }

    #[must_use]
    pub fn contains(&self, tag: &str) -> bool {
        self.0.contains(tag)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }

    pub fn iter(&self) -> impl Iterator<Item = &str> {
        self.into_iter()
    }
}

impl IntoIterator for Tags {
    type Item = String;
    type IntoIter = btree_set::IntoIter<String>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl<'a> IntoIterator for &'a Tags {
    type Item = &'a str;
    type IntoIter = Map<btree_set::Iter<'a, String>, fn(&String) -> &str>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter().map(String::as_str)
    }
}

impl From<&[&str]> for Tags {
    fn from(tags: &[&str]) -> Self {
        tags.iter().copied().collect()
    }
}

impl fmt::Display for Tags {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut tags = self.iter();
        if let Some(first) = tags.next() {
            formatter.write_str(first)?;
            for tag in tags {
                write!(formatter, ", {tag}")?;
            }
        }
        Ok(())
    }
}

impl<S: Into<String>> FromIterator<S> for Tags {
    fn from_iter<T: IntoIterator<Item = S>>(iter: T) -> Self {
        Self(iter.into_iter().map(Into::into).collect())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use nara_app::{
        App, RuntimeControl, RuntimeControlRequestResult, RuntimeInstance, RuntimeState,
        RuntimeTimeSettings,
    };

    use super::{DespawnAfter, Tags};
    use crate::SpatialPlugin;

    #[test]
    fn tags_iterate_and_display_in_deduplicated_order() {
        let tags = Tags::from(["player", "friendly", "player"].as_slice());
        assert_eq!(
            (&tags).into_iter().collect::<Vec<_>>(),
            ["friendly", "player"]
        );
        assert_eq!(tags.to_string(), "friendly, player");
        assert_eq!(tags.into_iter().collect::<Vec<_>>(), ["friendly", "player"]);
    }

    #[test]
    fn despawn_after_respects_virtual_and_real_clocks() {
        let mut app = App::new();
        app.add_plugin(SpatialPlugin).unwrap();
        let virtual_entity = app
            .world_mut()
            .unwrap()
            .spawn(DespawnAfter::from_seconds(0.5))
            .id();
        let real_entity = app
            .world_mut()
            .unwrap()
            .spawn(DespawnAfter::from_seconds(0.5).with_real_time(true))
            .id();

        app.world_mut()
            .unwrap()
            .resource_mut::<RuntimeTimeSettings>()
            .set_paused(true);
        for _ in 0..3 {
            app.update_with_delta(Duration::from_millis(200)).unwrap();
        }

        assert!(app.world().get_entity(virtual_entity).is_ok());
        assert!(app.world().get_entity(real_entity).is_err());

        app.world_mut()
            .unwrap()
            .resource_mut::<RuntimeTimeSettings>()
            .set_paused(false);
        for _ in 0..3 {
            app.update_with_delta(Duration::from_millis(200)).unwrap();
        }
        assert!(app.world().get_entity(virtual_entity).is_err());
    }

    #[test]
    fn fixed_lifetime_expires_during_exact_headless_steps() {
        let mut app = App::new();
        app.add_plugin(SpatialPlugin).unwrap();
        let step = Duration::from_millis(20);
        let entity = app
            .world_mut()
            .unwrap()
            .spawn(DespawnAfter::new(step * 2).with_fixed_time(true))
            .id();

        app.step_fixed(step).unwrap();
        assert_eq!(
            app.world().get::<DespawnAfter>(entity).unwrap().remaining(),
            step
        );
        app.step_fixed(step).unwrap();
        assert!(app.world().get_entity(entity).is_err());
    }

    #[test]
    fn real_lifetime_expires_while_the_runtime_is_paused() {
        let mut app = App::new();
        app.add_plugin(SpatialPlugin).unwrap();
        let delta = Duration::from_millis(25);
        let lifetime = DespawnAfter::new(delta * 2);
        let world = app.world_mut().unwrap();
        let virtual_entity = world.spawn(lifetime.clone()).id();
        let fixed_entity = world.spawn(lifetime.clone().with_fixed_time(true)).id();
        let real_entity = world.spawn(lifetime.with_real_time(true)).id();

        let mut runtime = RuntimeInstance::start(app).unwrap();
        assert!(matches!(
            runtime.request_control(RuntimeControl::Pause),
            RuntimeControlRequestResult::Accepted(_)
        ));
        assert_eq!(runtime.drive(delta).unwrap().state(), RuntimeState::Paused);
        assert_eq!(
            runtime
                .world()
                .get::<DespawnAfter>(real_entity)
                .unwrap()
                .remaining(),
            delta
        );
        assert_eq!(runtime.drive(delta).unwrap().state(), RuntimeState::Paused);
        assert!(runtime.world().get_entity(real_entity).is_err());
        for entity in [virtual_entity, fixed_entity] {
            assert_eq!(
                runtime
                    .world()
                    .get::<DespawnAfter>(entity)
                    .unwrap()
                    .remaining(),
                delta * 2
            );
        }
        runtime.finish().unwrap();
    }

    #[test]
    fn spatial_plugin_ticks_each_lifetime_once() {
        let mut app = App::new();
        app.add_plugin(SpatialPlugin).unwrap();
        let step = Duration::from_millis(20);
        app.insert_resource(nara_app::FixedTime::new(step).unwrap())
            .unwrap();
        let lifetime = DespawnAfter::new(step * 2);
        let entities = [
            lifetime.clone(),
            lifetime.clone().with_fixed_time(true),
            lifetime.with_real_time(true),
        ]
        .map(|lifetime| app.world_mut().unwrap().spawn(lifetime).id());

        app.update_with_delta(step).unwrap();
        for entity in entities {
            assert_eq!(
                app.world().get::<DespawnAfter>(entity).unwrap().remaining(),
                step
            );
        }
        app.update_with_delta(step).unwrap();
        assert!(
            entities
                .iter()
                .all(|&entity| app.world().get_entity(entity).is_err())
        );
    }

    #[cfg(feature = "serde")]
    #[test]
    fn lifetimes_deserialize_without_a_fixed_clock_field() {
        for real in [false, true] {
            let original = DespawnAfter::from_seconds(1.0).with_real_time(real);
            let value = serde_json::to_value(&original).unwrap();
            assert!(value.get("use_fixed_time").is_none());
            assert_eq!(
                serde_json::from_value::<DespawnAfter>(value).unwrap(),
                original
            );
        }
    }

    #[cfg(feature = "serde")]
    #[test]
    fn lifetime_clock_is_exclusive() {
        let fixed = DespawnAfter::from_seconds(1.0)
            .with_real_time(true)
            .with_fixed_time(true)
            .with_real_time(false);
        assert!(fixed.uses_fixed_time() && !fixed.uses_real_time());
        let mut value = serde_json::to_value(&fixed).unwrap();
        assert_eq!(
            serde_json::from_value::<DespawnAfter>(value.clone()).unwrap(),
            fixed
        );
        value["use_fixed_time"] = true.into();
        value["use_real_time"] = true.into();
        assert!(serde_json::from_value::<DespawnAfter>(value.clone()).is_err());
        value.as_object_mut().unwrap().remove("clock");
        assert!(serde_json::from_value::<DespawnAfter>(value).is_err());
    }

    #[test]
    fn tags_insert_query_and_remove() {
        let mut tags = Tags::single("enemy").with_tag("boss");
        assert!(tags.contains("enemy"));
        assert!(tags.contains("boss"));
        assert_eq!(tags.len(), 2);
        assert!(tags.remove("enemy"));
        assert!(!tags.contains("enemy"));
        assert_eq!(tags.iter().collect::<Vec<_>>(), vec!["boss"]);
    }
}
