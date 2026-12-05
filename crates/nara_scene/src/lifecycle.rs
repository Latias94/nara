use std::{collections::BTreeSet, time::Duration};

use bevy_ecs::prelude::{Commands, Component, Entity, Query, Res};
use nara_app::{RealTime, VirtualTime};
use nara_core::{Timer, TimerMode};

/// Despawns the entity automatically once its countdown expires.
///
/// Uses [`VirtualTime`] by default so gameplay lifetimes pause with the simulation clock.
/// Call [`Self::with_real_time`] for UI or menu lifetimes that should keep ticking while paused.
#[derive(Component, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct DespawnAfter {
    timer: Timer,
    use_real_time: bool,
}

impl DespawnAfter {
    #[must_use]
    pub const fn new(duration: Duration) -> Self {
        Self {
            timer: Timer::new(duration, TimerMode::Once),
            use_real_time: false,
        }
    }

    #[must_use]
    pub fn from_seconds(seconds: f32) -> Self {
        Self {
            timer: Timer::from_seconds(seconds, TimerMode::Once),
            use_real_time: false,
        }
    }

    #[must_use]
    pub const fn with_real_time(mut self, use_real_time: bool) -> Self {
        self.use_real_time = use_real_time;
        self
    }

    #[must_use]
    pub const fn uses_real_time(&self) -> bool {
        self.use_real_time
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

pub(crate) fn despawn_expired_entities(
    mut commands: Commands,
    virtual_time: Option<Res<VirtualTime>>,
    real_time: Option<Res<RealTime>>,
    mut query: Query<(Entity, &mut DespawnAfter)>,
) {
    let virtual_delta = virtual_time.map_or(Duration::ZERO, |t| t.delta);
    let real_delta = real_time.map_or(Duration::ZERO, |t| t.delta);
    for (entity, mut lifetime) in &mut query {
        let delta = if lifetime.use_real_time {
            real_delta
        } else {
            virtual_delta
        };
        if lifetime.timer.tick(delta).finished() {
            commands.entity(entity).despawn();
        }
    }
}

/// Lightweight set of string tags attached to an entity for gameplay grouping and queries.
#[derive(Component, Clone, Debug, Default, PartialEq, Eq)]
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
        self.0.iter().map(String::as_str)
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

    use nara_app::{App, RuntimeTimeSettings};

    use super::{DespawnAfter, Tags};
    use crate::SpatialPlugin;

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
