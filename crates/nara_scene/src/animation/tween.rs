use std::{sync::Arc, time::Duration};

use bevy_ecs::{
    entity::Entity,
    prelude::{Component, Local, Message, Messages, QueryState, With, World},
    schedule::IntoScheduleConfigs,
};
use nara_app::{
    App, CoreStage, FixedTime, FixedUpdateSet, FrameCleanup, Plugin, PluginCategory,
    PluginDeclaration, PluginError, PluginId, VirtualTime,
};
use nara_reflect::{ComponentFieldPath, ComponentTypeId};

use super::{
    AnimationClock, AnimationSet, Easing, KeyframeValue, PropertyAnimationError, PropertyAppliers,
    player::{PropertySample, apply_sample},
};

mod builders;
mod compose;
mod systems;

use systems::{
    advance_concurrent_tweens, advance_tween_sequences, advance_tweens_2d, advance_tweens_3d,
};

const ID: PluginId = PluginId::new("nara.tween-2d");
const DECLARATION: PluginDeclaration = PluginDeclaration::new(ID, PluginCategory::Runtime);

/// Controls how a tween behaves when it reaches its duration.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TweenRepeat {
    /// Runs once from start to end and emits [`TweenFinished`].
    #[default]
    Once,
    /// Restarts from the beginning after each pass. `None` repeats indefinitely; `Some(n)` runs
    /// `n` total passes (`0` finishes immediately).
    Loop(Option<u32>),
    /// Alternates forward and backward passes. `None` oscillates indefinitely; `Some(n)` runs `n`
    /// total half-cycles (`1` forward, `2` forward + back, etc.).
    PingPong(Option<u32>),
}

impl TweenRepeat {
    #[must_use]
    pub const fn forever() -> Self {
        Self::Loop(None)
    }

    #[must_use]
    pub const fn times(count: u32) -> Self {
        Self::Loop(Some(count))
    }

    #[must_use]
    pub const fn ping_pong_forever() -> Self {
        Self::PingPong(None)
    }

    #[must_use]
    pub const fn ping_pong_times(half_cycles: u32) -> Self {
        Self::PingPong(Some(half_cycles))
    }
}

#[derive(Clone)]
struct TweenTrack {
    component: ComponentTypeId,
    path: ComponentFieldPath,
    from: KeyframeValue,
    to: KeyframeValue,
}

struct TweenCore {
    tracks: Option<Arc<Vec<TweenTrack>>>,
    duration: Duration,
    delay: Duration,
    elapsed: Duration,
    easing: Easing,
    repeat: TweenRepeat,
    speed: f32,
    paused: bool,
    finished: bool,
    valid: bool,
    error: Option<PropertyAnimationError>,
    sampling: bool,
    clock: AnimationClock,
}

impl TweenCore {
    const fn new(duration: Duration, easing: Easing) -> Self {
        Self {
            tracks: None,
            duration,
            delay: Duration::ZERO,
            elapsed: Duration::ZERO,
            easing,
            repeat: TweenRepeat::Once,
            speed: 1.0,
            paused: false,
            finished: false,
            valid: true,
            error: None,
            sampling: false,
            clock: AnimationClock::Fixed,
        }
    }

    fn track(
        &mut self,
        component: &'static str,
        path: ComponentFieldPath,
        from: KeyframeValue,
        to: KeyframeValue,
    ) {
        if !from.is_finite() || !to.is_finite() {
            self.valid = false;
            self.error = Some(PropertyAnimationError::InvalidTweenEndpoints);
            return;
        }
        let tracks = self.tracks.get_or_insert_with(Arc::default);
        Arc::make_mut(tracks).push(TweenTrack {
            component: ComponentTypeId::new(component),
            path,
            from,
            to,
        });
    }

    fn set_speed(&mut self, speed: f32) {
        if speed.is_finite() && speed >= 0.0 {
            self.speed = speed;
        } else {
            self.valid = false;
            self.error = Some(PropertyAnimationError::InvalidSpeed);
        }
    }

    fn restart(&mut self) {
        self.elapsed = Duration::ZERO;
        self.finished = false;
        self.sampling = false;
        if self.valid {
            self.error = None;
        }
    }

    fn scaled_delta(&self, delta: Duration) -> Duration {
        if self.speed == 1.0 {
            delta
        } else if self.speed <= 0.0 {
            Duration::ZERO
        } else {
            let secs = (delta.as_secs_f64() * f64::from(self.speed)).max(0.0);
            Duration::try_from_secs_f64(secs).unwrap_or(Duration::MAX)
        }
    }

    /// Evaluates the normalized eased progress and finished flag for `elapsed` after delay.
    /// Returns `None` while still inside the initial delay.
    fn evaluate(&self, elapsed: Duration) -> Option<(f32, bool)> {
        let active = elapsed.checked_sub(self.delay)?;
        if self.duration.is_zero() {
            let end = match self.repeat {
                TweenRepeat::PingPong(Some(max_halves)) if max_halves.is_multiple_of(2) => 0.0,
                _ => 1.0,
            };
            return Some((end, true));
        }
        let dur_nanos = self.duration.as_nanos();
        let active_nanos = active.as_nanos();
        match self.repeat {
            TweenRepeat::Once => {
                let finished = active >= self.duration;
                let linear = if finished {
                    1.0
                } else {
                    active.div_duration_f32(self.duration)
                };
                Some((self.easing.sample(linear), finished))
            }
            TweenRepeat::Loop(limit) => {
                if let Some(max_passes) = limit {
                    if max_passes == 0 {
                        return Some((1.0, true));
                    }
                    let total_nanos = dur_nanos.saturating_mul(u128::from(max_passes));
                    if active_nanos >= total_nanos {
                        return Some((1.0, true));
                    }
                }
                let phase_nanos = active_nanos % dur_nanos;
                let linear = (phase_nanos as f64 / dur_nanos as f64) as f32;
                Some((self.easing.sample(linear), false))
            }
            TweenRepeat::PingPong(limit) => {
                if let Some(max_halves) = limit {
                    if max_halves == 0 {
                        return Some((0.0, true));
                    }
                    let total_nanos = dur_nanos.saturating_mul(u128::from(max_halves));
                    if active_nanos >= total_nanos {
                        let end = if max_halves % 2 == 1 { 1.0 } else { 0.0 };
                        return Some((end, true));
                    }
                }
                let pass = active_nanos / dur_nanos;
                let phase_nanos = active_nanos % dur_nanos;
                let raw = (phase_nanos as f64 / dur_nanos as f64) as f32;
                let linear = if pass.is_multiple_of(2) {
                    raw
                } else {
                    1.0 - raw
                };
                Some((self.easing.sample(linear), false))
            }
        }
    }

    fn normalized_progress(&self) -> f32 {
        let Some(active) = self.elapsed.checked_sub(self.delay) else {
            return 0.0;
        };
        if self.duration.is_zero() {
            return 1.0;
        }
        (active.as_secs_f64() / self.duration.as_secs_f64()).clamp(0.0, 1.0) as f32
    }

    fn apply_tracks(
        tracks: &Option<Arc<Vec<TweenTrack>>>,
        world: &mut World,
        entity: Entity,
        progress: f32,
    ) -> Result<bool, PropertyAnimationError> {
        let samples = tracks
            .as_deref()
            .into_iter()
            .flatten()
            .map(|track| PropertySample {
                target: None,
                component: &track.component,
                path: &track.path,
                value: track.from.interpolate_unclamped(&track.to, progress),
            });
        apply_sample(world, entity, samples)
    }
}

/// A 2D or generic property tween on this entity. Set up any number of fields and receive
/// [`TweenFinished`] when it completes. A zero-duration tween writes its final values when its
/// delay ends.
#[derive(Component)]
pub struct Tween2d {
    core: TweenCore,
    pub clock: AnimationClock,
}

/// A 3D or generic property tween on this entity. Interpolates [`Transform3d`](crate::spatial::Transform3d) translation,
/// unit-quaternion rotation (shortest-arc slerp), scale, or any registered property path.
#[derive(Component)]
pub struct Tween3d {
    core: TweenCore,
    pub clock: AnimationClock,
}

struct ConcurrentSlot {
    name: Option<String>,
    core: TweenCore,
}

/// Runs multiple independent tweens concurrently on one entity (for example, knockback movement
/// alongside a hit-flash tint or scale punch) without overwriting each other.
#[derive(Component, Default)]
pub struct Tweens {
    slots: Vec<ConcurrentSlot>,
}

/// Runs a sequence of tweens back-to-back on one entity (for example, pop-in -> hold -> fade-out).
#[derive(Component)]
pub struct TweenSequence {
    steps: Vec<TweenCore>,
    current: usize,
    reverse: bool,
    repeat: TweenRepeat,
    completed_cycles: u32,
    paused: bool,
    finished: bool,
    error: Option<PropertyAnimationError>,
    pub clock: AnimationClock,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Message)]
pub struct TweenFinished {
    pub entity: Entity,
}

/// Runs code-first 2D, 3D, concurrent, and sequential tweens on fixed or virtual time.
#[derive(Clone, Copy, Debug, Default)]
pub struct TweenPlugin;

impl Plugin for TweenPlugin {
    fn declaration() -> &'static PluginDeclaration {
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<PropertyAppliers>()?
            .init_resource::<Messages<TweenFinished>>()?
            .configure_sets(
                CoreStage::FixedUpdate,
                AnimationSet::Fixed.in_set(FixedUpdateSet::Prepare),
            )?
            .add_systems(
                CoreStage::FixedUpdate,
                (
                    fixed_tweens_2d,
                    fixed_tweens_3d,
                    fixed_concurrent_tweens,
                    fixed_tween_sequences,
                )
                    .chain()
                    .in_set(AnimationSet::Fixed)
                    .after(super::player::advance_fixed),
            )?
            .add_systems(
                CoreStage::Update,
                (
                    virtual_tweens_2d,
                    virtual_tweens_3d,
                    virtual_concurrent_tweens,
                    virtual_tween_sequences,
                )
                    .chain()
                    .in_set(AnimationSet::Virtual)
                    .after(super::player::advance_virtual),
            )?
            .add_systems(FrameCleanup, |world: &mut World| {
                world.resource_mut::<Messages<TweenFinished>>().update()
            })?;
        Ok(())
    }
}

type ActiveTweens2d = QueryState<Entity, With<Tween2d>>;
type ActiveTweens3d = QueryState<Entity, With<Tween3d>>;
type ActiveConcurrentTweens = QueryState<Entity, With<Tweens>>;
type ActiveTweenSequences = QueryState<Entity, With<TweenSequence>>;

fn fixed_tweens_2d(world: &mut World, query: &mut ActiveTweens2d, scratch: Local<Vec<Entity>>) {
    let delta = world.resource::<FixedTime>().delta();
    advance_tweens_2d(world, query, scratch, AnimationClock::Fixed, delta);
}

fn virtual_tweens_2d(world: &mut World, query: &mut ActiveTweens2d, scratch: Local<Vec<Entity>>) {
    let delta = world.resource::<VirtualTime>().delta;
    advance_tweens_2d(world, query, scratch, AnimationClock::Virtual, delta);
}

fn fixed_tweens_3d(world: &mut World, query: &mut ActiveTweens3d, scratch: Local<Vec<Entity>>) {
    let delta = world.resource::<FixedTime>().delta();
    advance_tweens_3d(world, query, scratch, AnimationClock::Fixed, delta);
}

fn virtual_tweens_3d(world: &mut World, query: &mut ActiveTweens3d, scratch: Local<Vec<Entity>>) {
    let delta = world.resource::<VirtualTime>().delta;
    advance_tweens_3d(world, query, scratch, AnimationClock::Virtual, delta);
}

fn fixed_concurrent_tweens(
    world: &mut World,
    query: &mut ActiveConcurrentTweens,
    scratch: Local<Vec<Entity>>,
) {
    let delta = world.resource::<FixedTime>().delta();
    advance_concurrent_tweens(world, query, scratch, AnimationClock::Fixed, delta);
}

fn virtual_concurrent_tweens(
    world: &mut World,
    query: &mut ActiveConcurrentTweens,
    scratch: Local<Vec<Entity>>,
) {
    let delta = world.resource::<VirtualTime>().delta;
    advance_concurrent_tweens(world, query, scratch, AnimationClock::Virtual, delta);
}

fn fixed_tween_sequences(
    world: &mut World,
    query: &mut ActiveTweenSequences,
    scratch: Local<Vec<Entity>>,
) {
    let delta = world.resource::<FixedTime>().delta();
    advance_tween_sequences(world, query, scratch, AnimationClock::Fixed, delta);
}

fn virtual_tween_sequences(
    world: &mut World,
    query: &mut ActiveTweenSequences,
    scratch: Local<Vec<Entity>>,
) {
    let delta = world.resource::<VirtualTime>().delta;
    advance_tween_sequences(world, query, scratch, AnimationClock::Virtual, delta);
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use nara_app::{App, FixedTime};
    use nara_core::{Quat, Vec2, Vec3};

    use super::{Tween2d, Tween3d, TweenFinished, TweenPlugin, TweenRepeat, TweenSequence, Tweens};
    use crate::animation::{AnimationClock, Easing};
    use crate::spatial::{Transform2d, Transform3d};

    fn test_app() -> App {
        let mut app = App::new();
        app.insert_resource(FixedTime::new(Duration::from_millis(100)).unwrap())
            .unwrap();
        app.add_plugin(TweenPlugin).unwrap();
        app
    }

    #[test]
    fn tween_3d_interpolates_translation_rotation_scale_and_overshoots_on_back_out() {
        let mut app = test_app();
        let target_rot = Quat::from_rotation_y(std::f32::consts::FRAC_PI_2);
        let entity = app
            .world_mut()
            .unwrap()
            .spawn((
                Transform3d::IDENTITY,
                Tween3d::new(Duration::from_millis(400), Easing::BackOut)
                    .with_translation(Vec3::ZERO, Vec3::new(0.0, 10.0, 0.0))
                    .with_rotation(Quat::IDENTITY, target_rot)
                    .with_scale(Vec3::ONE, Vec3::splat(2.0)),
            ))
            .id();

        app.update_with_delta(Duration::from_millis(200)).unwrap();
        let mid = *app.world().get::<Transform3d>(entity).unwrap();
        assert!(
            mid.translation.y > 10.0,
            "BackOut should overshoot above 10.0 at t=0.5, got {}",
            mid.translation.y
        );

        app.update_with_delta(Duration::from_millis(200)).unwrap();
        let end = *app.world().get::<Transform3d>(entity).unwrap();
        assert!((end.translation - Vec3::new(0.0, 10.0, 0.0)).length() < 1e-4);
        assert!(end.rotation.dot(target_rot).abs() > 0.9999);
        assert!((end.scale - Vec3::splat(2.0)).length() < 1e-4);
        assert!(app.world().get::<Tween3d>(entity).unwrap().is_finished());
        assert_eq!(
            app.world()
                .resource::<bevy_ecs::prelude::Messages<TweenFinished>>()
                .len(),
            1
        );
    }

    #[test]
    fn concurrent_tweens_run_independently_and_named_replacement_preserves_siblings() {
        let mut app = test_app();
        let entity = app
            .world_mut()
            .unwrap()
            .spawn((
                Transform2d::IDENTITY,
                Tweens::new()
                    .with_named_2d(
                        "move",
                        Tween2d::new(Duration::from_millis(200), Easing::Linear)
                            .with_translation(Vec2::ZERO, Vec2::new(20.0, 0.0)),
                    )
                    .with_named_2d(
                        "scale",
                        Tween2d::new(Duration::from_millis(400), Easing::Linear)
                            .with_scale(Vec2::ONE, Vec2::splat(3.0)),
                    ),
            ))
            .id();

        app.update_with_delta(Duration::from_millis(100)).unwrap();
        let mid = *app.world().get::<Transform2d>(entity).unwrap();
        assert!((mid.translation.x - 10.0).abs() < 1e-3);
        assert!((mid.scale.x - 1.5).abs() < 1e-3);

        // Replacing "move" keeps "scale" advancing without reset.
        app.world_mut()
            .unwrap()
            .get_mut::<Tweens>(entity)
            .unwrap()
            .set_named_2d(
                "move",
                Tween2d::new(Duration::from_millis(200), Easing::Linear)
                    .with_translation(Vec2::new(10.0, 0.0), Vec2::new(10.0, 10.0)),
            );

        app.update_with_delta(Duration::from_millis(100)).unwrap();
        let after = *app.world().get::<Transform2d>(entity).unwrap();
        assert!((after.translation - Vec2::new(10.0, 5.0)).length() < 1e-3);
        assert!((after.scale.x - 2.0).abs() < 1e-3);
    }

    #[test]
    fn tween_sequence_chains_steps_and_ping_pong_repeats() {
        let mut app = test_app();
        let entity = app
            .world_mut()
            .unwrap()
            .spawn((
                Transform3d::IDENTITY,
                TweenSequence::new()
                    .with_clock(AnimationClock::Fixed)
                    .then_3d(
                        Tween3d::new(Duration::from_millis(100), Easing::Linear)
                            .with_translation(Vec3::ZERO, Vec3::X * 5.0),
                    )
                    .then_3d(
                        Tween3d::new(Duration::from_millis(100), Easing::Linear)
                            .with_translation(Vec3::X * 5.0, Vec3::Y * 3.0),
                    ),
            ))
            .id();

        app.update_with_delta(Duration::from_millis(100)).unwrap();
        assert_eq!(
            app.world().get::<Transform3d>(entity).unwrap().translation,
            Vec3::X * 5.0
        );
        assert_eq!(
            app.world()
                .get::<TweenSequence>(entity)
                .unwrap()
                .current_step(),
            1
        );
        assert!(
            !app.world()
                .get::<TweenSequence>(entity)
                .unwrap()
                .is_finished()
        );

        app.update_with_delta(Duration::from_millis(100)).unwrap();
        assert_eq!(
            app.world().get::<Transform3d>(entity).unwrap().translation,
            Vec3::Y * 3.0
        );
        assert!(
            app.world()
                .get::<TweenSequence>(entity)
                .unwrap()
                .is_finished()
        );

        // PingPong twice: forward -> back to start -> finished
        let pp = app
            .world_mut()
            .unwrap()
            .spawn((
                Transform2d::IDENTITY,
                Tween2d::new(Duration::from_millis(100), Easing::Linear)
                    .with_repeat(TweenRepeat::ping_pong_times(2))
                    .with_translation(Vec2::ZERO, Vec2::new(10.0, 0.0)),
            ))
            .id();
        app.update_with_delta(Duration::from_millis(100)).unwrap();
        assert!(!app.world().get::<Tween2d>(pp).unwrap().is_finished());
        app.update_with_delta(Duration::from_millis(100)).unwrap();
        assert!(app.world().get::<Tween2d>(pp).unwrap().is_finished());
        assert!(
            app.world()
                .get::<Transform2d>(pp)
                .unwrap()
                .translation
                .length()
                < 1e-4
        );

        // Sequence PingPong reverses steps back to A and zero-count finishes immediately.
        let seq_pp = app
            .world_mut()
            .unwrap()
            .spawn((
                Transform3d::IDENTITY,
                TweenSequence::new()
                    .with_clock(AnimationClock::Fixed)
                    .with_repeat(TweenRepeat::ping_pong_times(2))
                    .then_3d(
                        Tween3d::new(Duration::from_millis(100), Easing::Linear)
                            .with_translation(Vec3::ZERO, Vec3::X * 4.0),
                    )
                    .then_3d(
                        Tween3d::new(Duration::from_millis(100), Easing::Linear)
                            .with_translation(Vec3::X * 4.0, Vec3::X * 10.0),
                    ),
            ))
            .id();
        app.update_with_delta(Duration::from_millis(200)).unwrap();
        assert!(
            (app.world().get::<Transform3d>(seq_pp).unwrap().translation - Vec3::X * 10.0).length()
                < 1e-3
        );
        app.update_with_delta(Duration::from_millis(200)).unwrap();
        assert!(
            app.world()
                .get::<TweenSequence>(seq_pp)
                .unwrap()
                .is_finished()
        );
        assert!(
            app.world()
                .get::<Transform3d>(seq_pp)
                .unwrap()
                .translation
                .length()
                < 1e-3
        );

        // Extreme finite speed saturates without panicking.
        let fast = app
            .world_mut()
            .unwrap()
            .spawn((
                Transform2d::IDENTITY,
                Tween2d::new(Duration::from_millis(100), Easing::Linear)
                    .with_speed(f32::MAX)
                    .with_translation(Vec2::ZERO, Vec2::X),
            ))
            .id();
        app.update_with_delta(Duration::from_millis(100)).unwrap();
        assert!(app.world().get::<Tween2d>(fast).unwrap().is_finished());
    }
}
