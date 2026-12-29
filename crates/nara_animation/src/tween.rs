use nara_scene::spatial::{OriginRebaseHandlerSet, SpatialFixedSet};
use std::{borrow::Cow, sync::Arc, time::Duration};

use nara_app::{
    App, CoreStage, FixedSimSet, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId,
    SimClock,
};
use nara_core::Vec3;
use nara_ecs::{
    Component, Entity, IntoScheduleConfigs, Local, Or, Query, QueryState, Res, With, World,
};
use nara_reflect::{ComponentFieldPath, ComponentTypeId, Schema};

use nara_scene::{SpatialRoots, WorldOriginRebase, WorldOriginRebaseEvent, spatial::Transform};

use super::{
    AnimationSet, ClockDeltas, Easing, KeyframeValue, PropertyAnimationError, PropertyAppliers,
    player::{PropertySample, TransformField3d, apply_sample},
};

mod builders;
mod compose;
mod lifecycle;
mod systems;

use lifecycle::{
    Cancellation, DiscardedTweens, SingleTween, TweenLife, discard_concurrent, discard_sequence,
    discard_single,
};
pub use lifecycle::{TweenEvent, TweenId};
use systems::{
    ConcurrentScratch, advance_concurrent_tweens, advance_single, advance_tween_sequences,
};

const ID: PluginId = PluginId::new("nara.tween-2d");
const DECLARATION: PluginDeclaration = PluginDeclaration::new(ID, PluginCategory::Runtime)
    .with_rollback_compatibility(nara_app::RollbackCompatibility::Checkpointable);

/// Controls how a tween behaves when it reaches its duration.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TweenRepeat {
    /// Runs once from start to end and emits [`TweenEvent::Completed`].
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

#[derive(Clone, PartialEq)]
struct TweenTrack {
    component: ComponentTypeId,
    path: ComponentFieldPath,
    from: KeyframeValue,
    to: KeyframeValue,
}

impl TweenTrack {
    fn translation_field(&self) -> Option<TransformField3d> {
        if self.component.as_str() == Transform::COMPONENT_ID
            && let Some(field @ TransformField3d::Translation(_)) =
                TransformField3d::parse(&self.path)
        {
            Some(field)
        } else {
            None
        }
    }

    fn sample(&self, progress: f32, offset: [f64; 3]) -> Cow<'_, KeyframeValue> {
        if offset != [0.0; 3]
            && let Some(TransformField3d::Translation(axis)) = self.translation_field()
        {
            let weight = if progress.is_finite() {
                f64::from(progress)
            } else {
                0.0
            };
            let interpolate = |start: f32, end: f32, axis: usize| {
                let start = f64::from(start) + offset[axis];
                let end = f64::from(end) + offset[axis];
                ((1.0 - weight) * start + weight * end) as f32
            };
            match (&self.from, &self.to, axis) {
                (KeyframeValue::Vec3(start), KeyframeValue::Vec3(end), None) => {
                    return Cow::Owned(KeyframeValue::Vec3(Vec3::from_array(std::array::from_fn(
                        |axis| interpolate(start[axis], end[axis], axis),
                    ))));
                }
                (KeyframeValue::F32(start), KeyframeValue::F32(end), Some(axis)) => {
                    return Cow::Owned(KeyframeValue::F32(interpolate(*start, *end, axis)));
                }
                _ => {}
            }
        }
        self.from.interpolate_unclamped(&self.to, progress)
    }
}

#[derive(Clone, PartialEq)]
struct TweenTracks {
    fields: Option<Arc<Vec<TweenTrack>>>,
    translation_offset: [f64; 3],
}

impl TweenTracks {
    const fn new() -> Self {
        Self {
            fields: None,
            translation_offset: [0.0; 3],
        }
    }

    fn rebase(&mut self, delta: Vec3) {
        if self.fields.iter().any(|fields| {
            fields
                .iter()
                .any(|track| track.translation_field().is_some())
        }) {
            for (offset, delta) in self.translation_offset.iter_mut().zip(delta.to_array()) {
                *offset -= f64::from(delta);
            }
        }
    }

    fn apply(
        &self,
        world: &mut World,
        entity: Entity,
        progress: f32,
        is_current: impl Fn(&mut World) -> bool,
    ) -> Result<bool, PropertyAnimationError> {
        let samples = self
            .fields
            .as_deref()
            .into_iter()
            .flatten()
            .map(|track| PropertySample {
                target: None,
                component: &track.component,
                path: &track.path,
                value: track.sample(progress, self.translation_offset),
            });
        apply_sample(world, entity, samples, is_current)
    }
}

#[derive(Clone, PartialEq)]
struct TweenCore {
    life: TweenLife,
    tracks: TweenTracks,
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
    clock: SimClock,
}

impl TweenCore {
    fn new(duration: Duration, easing: Easing) -> Self {
        Self {
            life: TweenLife::new(),
            tracks: TweenTracks::new(),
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
            clock: SimClock::Fixed,
        }
    }

    fn track(
        &mut self,
        component: &'static str,
        path: ComponentFieldPath,
        from: KeyframeValue,
        to: KeyframeValue,
    ) {
        let path = crate::material::canonical_alias(component, &path).unwrap_or(path);
        let mismatched = component == crate::MATERIAL_ANIMATION_COMPONENT_ID
            && std::mem::discriminant(&from) != std::mem::discriminant(&to);
        if mismatched || !from.is_finite() || !to.is_finite() {
            self.valid = false;
            self.error = Some(if component == crate::MATERIAL_ANIMATION_COMPONENT_ID {
                PropertyAnimationError::WrongValue(path)
            } else {
                PropertyAnimationError::InvalidTweenEndpoints
            });
            return;
        }
        let tracks = self.tracks.fields.get_or_insert_with(Arc::default);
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

    fn reset_progress(&mut self) {
        self.elapsed = Duration::ZERO;
        self.finished = false;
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

    fn sequence_duration(&self) -> Duration {
        let passes = match self.repeat {
            TweenRepeat::Loop(Some(count)) | TweenRepeat::PingPong(Some(count)) => count,
            _ => 1,
        };
        self.delay
            .saturating_add(self.duration.saturating_mul(passes))
    }

    fn unscaled_time(&self, scaled: Duration) -> Option<Duration> {
        if self.speed == 1.0 {
            Some(scaled)
        } else {
            Duration::try_from_secs_f64(scaled.as_secs_f64() / f64::from(self.speed)).ok()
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
}

/// A 2D or generic property tween on this entity. Set up any number of fields and receive
/// [`TweenEvent::Completed`] when it completes. A zero-duration tween writes its final values when its
/// delay ends.
#[derive(Component)]
#[component(on_discard = discard_single::<Tween2d>)]
#[derive(Clone, PartialEq)]
pub struct Tween2d {
    core: TweenCore,
    /// Clock for the next run. An allocated run keeps its original clock until restart.
    pub clock: SimClock,
}

/// A 3D or generic property tween on this entity. Interpolates [`Transform`](nara_scene::spatial::Transform) translation,
/// unit-quaternion rotation (shortest-arc slerp), scale, or any registered property path.
#[derive(Component)]
#[component(on_discard = discard_single::<Tween3d>)]
#[derive(Clone, PartialEq)]
pub struct Tween3d {
    core: TweenCore,
    /// Clock for the next run. An allocated run keeps its original clock until restart.
    pub clock: SimClock,
}

impl SingleTween for Tween2d {
    fn core_mut(&mut self) -> &mut TweenCore {
        &mut self.core
    }
    fn clock(&self) -> SimClock {
        self.core.life.clock(self.clock)
    }
}

impl Tween3d {
    pub(crate) fn run_clock(&self) -> SimClock {
        self.core.life.clock(self.clock)
    }
}

impl SingleTween for Tween3d {
    fn core_mut(&mut self) -> &mut TweenCore {
        &mut self.core
    }
    fn clock(&self) -> SimClock {
        self.run_clock()
    }
}

#[derive(Clone, PartialEq)]
struct ConcurrentSlot {
    name: Option<String>,
    core: TweenCore,
}

/// Runs multiple independent tweens concurrently on one entity (for example, knockback movement
/// alongside a hit-flash tint or scale punch) without overwriting each other.
#[derive(Component, Default)]
#[component(on_discard = discard_concurrent)]
#[derive(Clone)]
pub struct Tweens {
    slots: Vec<ConcurrentSlot>,
    cancellations: Vec<Cancellation>,
}

/// Runs a sequence of tweens back-to-back on one entity (for example, pop-in -> hold -> fade-out).
/// Long runs of non-skippable steps may carry unused time into the next update.
#[derive(Component)]
#[component(on_discard = discard_sequence)]
#[derive(Clone, PartialEq)]
pub struct TweenSequence {
    life: TweenLife,
    steps: Vec<TweenCore>,
    current: usize,
    reverse: bool,
    repeat: TweenRepeat,
    completed_cycles: u128,
    pending_delta: Duration,
    paused: bool,
    finished: bool,
    error: Option<PropertyAnimationError>,
    /// Clock for the next run. An allocated run keeps its original clock until restart.
    pub clock: SimClock,
}

/// Runs code-first 2D, 3D, concurrent, and sequential tweens.
#[derive(Clone, Copy, Debug, Default)]
pub struct TweenPlugin;

impl Plugin for TweenPlugin {
    fn declaration() -> &'static PluginDeclaration {
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.register_fixed_checkpoint::<Tween2d>()?;
        app.register_fixed_checkpoint::<Tween3d>()?;
        app.register_fixed_checkpoint::<Tweens>()?;
        app.register_fixed_checkpoint::<TweenSequence>()?;
        crate::events::register::<TweenEvent>(app)?;
        let rebase_system = rebase_tweens.in_set(OriginRebaseHandlerSet::Animation);
        #[cfg(feature = "skeletal-3d")]
        let rebase_system = rebase_system.after(crate::pose::rebase_ik);
        app.init_resource::<PropertyAppliers>()?
            .init_resource::<crate::AnimationIds>()?
            .init_resource::<DiscardedTweens>()?
            .add_systems(WorldOriginRebase, rebase_system)?
            .configure_sets(
                CoreStage::FixedUpdate,
                AnimationSet::Fixed.in_set(FixedSimSet::AnimationSample),
            )?
            .add_systems(
                CoreStage::FixedUpdate,
                (
                    fixed_single::<Tween2d>,
                    fixed_single::<Tween3d>,
                    fixed_concurrent_tweens,
                    fixed_tween_sequences,
                    fixed_discarded_tweens,
                )
                    .chain()
                    .in_set(AnimationSet::Fixed)
                    .in_set(SpatialFixedSet::Tweens)
                    .after(super::graph::advance_fixed),
            )?
            .add_systems(
                CoreStage::Update,
                (
                    frame_single::<Tween2d>,
                    frame_single::<Tween3d>,
                    frame_concurrent_tweens,
                    frame_tween_sequences,
                    frame_discarded_tweens,
                )
                    .chain()
                    .in_set(AnimationSet::Frame)
                    .after(super::graph::advance_frame),
            )?;
        Ok(())
    }
}

fn fixed_discarded_tweens(world: &mut World) {
    let deltas = ClockDeltas::fixed(world);
    lifecycle::publish_discarded(world, deltas);
}

fn frame_discarded_tweens(world: &mut World) {
    let deltas = ClockDeltas::frame(world);
    lifecycle::publish_discarded(world, deltas);
}

type OriginTweens<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        Option<&'static mut Tween2d>,
        Option<&'static mut Tween3d>,
        Option<&'static mut Tweens>,
        Option<&'static mut TweenSequence>,
    ),
    Or<(
        With<Tween2d>,
        With<Tween3d>,
        With<Tweens>,
        With<TweenSequence>,
    )>,
>;

fn rebase_tweens(
    event: Res<WorldOriginRebaseEvent>,
    mut roots: SpatialRoots,
    mut tweens: OriginTweens,
) {
    for (entity, tween2d, tween3d, concurrent, sequence) in &mut tweens {
        if !roots.contains(entity) {
            continue;
        }
        if let Some(mut tween) = tween2d {
            tween.core.tracks.rebase(event.delta);
        }
        if let Some(mut tween) = tween3d {
            tween.core.tracks.rebase(event.delta);
        }
        if let Some(mut concurrent) = concurrent {
            for slot in &mut concurrent.slots {
                slot.core.tracks.rebase(event.delta);
            }
        }
        if let Some(mut sequence) = sequence {
            for step in &mut sequence.steps {
                step.tracks.rebase(event.delta);
            }
        }
    }
}

type ActiveConcurrentTweens = QueryState<Entity, With<Tweens>>;
type ActiveTweenSequences = QueryState<Entity, With<TweenSequence>>;

fn fixed_single<T: SingleTween>(
    world: &mut World,
    query: &mut QueryState<Entity, With<T>>,
    scratch: Local<Vec<Entity>>,
) {
    let deltas = ClockDeltas::fixed(world);
    advance_single(world, query, scratch, deltas);
}

fn frame_single<T: SingleTween>(
    world: &mut World,
    query: &mut QueryState<Entity, With<T>>,
    scratch: Local<Vec<Entity>>,
) {
    let deltas = ClockDeltas::frame(world);
    advance_single(world, query, scratch, deltas);
}

fn fixed_concurrent_tweens(
    world: &mut World,
    query: &mut ActiveConcurrentTweens,
    scratch: Local<ConcurrentScratch>,
) {
    let deltas = ClockDeltas::fixed(world);
    advance_concurrent_tweens(world, query, scratch, deltas);
}

fn frame_concurrent_tweens(
    world: &mut World,
    query: &mut ActiveConcurrentTweens,
    scratch: Local<ConcurrentScratch>,
) {
    let deltas = ClockDeltas::frame(world);
    advance_concurrent_tweens(world, query, scratch, deltas);
}

fn fixed_tween_sequences(
    world: &mut World,
    query: &mut ActiveTweenSequences,
    scratch: Local<Vec<Entity>>,
) {
    let deltas = ClockDeltas::fixed(world);
    advance_tween_sequences(world, query, scratch, deltas);
}

fn frame_tween_sequences(
    world: &mut World,
    query: &mut ActiveTweenSequences,
    scratch: Local<Vec<Entity>>,
) {
    let deltas = ClockDeltas::frame(world);
    advance_tween_sequences(world, query, scratch, deltas);
}

mod checkpoint;
#[cfg(test)]
#[path = "../tests/unit/animation/tween/tests.rs"]
mod tests;
