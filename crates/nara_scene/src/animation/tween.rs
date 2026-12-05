use std::{sync::Arc, time::Duration};

use bevy_ecs::{
    change_detection::DetectChangesMut,
    entity::Entity,
    prelude::{Component, Local, Message, Messages, QueryState, With, World},
    schedule::IntoScheduleConfigs,
};
use nara_app::{
    App, CoreStage, FixedTime, FixedUpdateSet, FrameCleanup, Plugin, PluginCategory,
    PluginDeclaration, PluginError, PluginId, VirtualTime,
};
use nara_core::{Color, Quat, Vec2, Vec3};
use nara_reflect::{ComponentFieldPath, ComponentTypeId, Schema};

use crate::spatial::{Transform2d, Transform3d};

use super::{
    AnimationClock, AnimationSet, Easing, KeyframeValue, PropertyAnimationError, PropertyAppliers,
    SPRITE_COMPONENT_ID,
    player::{PropertySample, apply_sample},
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
            return Some((1.0, true));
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

impl Tween2d {
    #[must_use]
    pub const fn new(duration: Duration, easing: Easing) -> Self {
        Self {
            core: TweenCore::new(duration, easing),
            clock: AnimationClock::Fixed,
        }
    }

    #[must_use]
    pub const fn with_delay(mut self, delay: Duration) -> Self {
        self.core.delay = delay;
        self
    }

    #[must_use]
    pub const fn with_clock(mut self, clock: AnimationClock) -> Self {
        self.clock = clock;
        self.core.clock = clock;
        self
    }

    #[must_use]
    pub const fn with_repeat(mut self, repeat: TweenRepeat) -> Self {
        self.core.repeat = repeat;
        self
    }

    #[must_use]
    pub fn with_speed(mut self, speed: f32) -> Self {
        self.core.set_speed(speed);
        self
    }

    #[must_use]
    pub fn with_translation(self, from: Vec2, to: Vec2) -> Self {
        self.with_property(
            Transform2d::COMPONENT_ID,
            "translation",
            KeyframeValue::Vec2(from),
            KeyframeValue::Vec2(to),
        )
    }

    #[must_use]
    pub fn with_scale(self, from: Vec2, to: Vec2) -> Self {
        self.with_property(
            Transform2d::COMPONENT_ID,
            "scale",
            KeyframeValue::Vec2(from),
            KeyframeValue::Vec2(to),
        )
    }

    #[must_use]
    pub fn with_rotation(self, from: f32, to: f32) -> Self {
        self.with_property(
            Transform2d::COMPONENT_ID,
            "rotation",
            KeyframeValue::F32(from),
            KeyframeValue::F32(to),
        )
    }

    /// Interpolates the tint of a runtime sprite when its renderer has registered a typed writer.
    #[must_use]
    pub fn with_tint(self, from: Color, to: Color) -> Self {
        self.with_property(
            SPRITE_COMPONENT_ID,
            "tint",
            KeyframeValue::Color(from),
            KeyframeValue::Color(to),
        )
    }

    /// Interpolates any registered component field path supported by [`PropertyAppliers`] or
    /// `SceneRegistry`.
    #[must_use]
    pub fn with_property(
        mut self,
        component: &'static str,
        field: &'static str,
        from: KeyframeValue,
        to: KeyframeValue,
    ) -> Self {
        self.core.track(
            component,
            ComponentFieldPath::from_fields([field]),
            from,
            to,
        );
        self
    }

    /// Interpolates a nested component field path (e.g. `"translation.x"` or `"weights[0]"`).
    #[must_use]
    pub fn with_field_path(
        mut self,
        component: &'static str,
        path: ComponentFieldPath,
        from: KeyframeValue,
        to: KeyframeValue,
    ) -> Self {
        self.core.track(component, path, from, to);
        self
    }

    #[must_use]
    pub const fn is_finished(&self) -> bool {
        self.core.finished
    }

    #[must_use]
    pub const fn paused(&self) -> bool {
        self.core.paused
    }

    pub fn pause(&mut self) {
        self.core.paused = true;
    }

    pub fn resume(&mut self) {
        self.core.paused = false;
    }

    pub fn set_paused(&mut self, paused: bool) {
        self.core.paused = paused;
    }

    #[must_use]
    pub const fn elapsed(&self) -> Duration {
        self.core.elapsed
    }

    #[must_use]
    pub const fn duration(&self) -> Duration {
        self.core.duration
    }

    #[must_use]
    pub fn progress(&self) -> f32 {
        self.core.normalized_progress()
    }

    #[must_use]
    pub const fn error(&self) -> Option<&PropertyAnimationError> {
        self.core.error.as_ref()
    }

    pub fn restart(&mut self) {
        self.core.restart();
    }
}

/// A 3D or generic property tween on this entity. Interpolates [`Transform3d`] translation,
/// unit-quaternion rotation (shortest-arc slerp), scale, or any registered property path.
#[derive(Component)]
pub struct Tween3d {
    core: TweenCore,
    pub clock: AnimationClock,
}

impl Tween3d {
    #[must_use]
    pub const fn new(duration: Duration, easing: Easing) -> Self {
        Self {
            core: TweenCore::new(duration, easing),
            clock: AnimationClock::Fixed,
        }
    }

    #[must_use]
    pub const fn with_delay(mut self, delay: Duration) -> Self {
        self.core.delay = delay;
        self
    }

    #[must_use]
    pub const fn with_clock(mut self, clock: AnimationClock) -> Self {
        self.clock = clock;
        self.core.clock = clock;
        self
    }

    #[must_use]
    pub const fn with_repeat(mut self, repeat: TweenRepeat) -> Self {
        self.core.repeat = repeat;
        self
    }

    #[must_use]
    pub fn with_speed(mut self, speed: f32) -> Self {
        self.core.set_speed(speed);
        self
    }

    #[must_use]
    pub fn with_translation(self, from: Vec3, to: Vec3) -> Self {
        self.with_property(
            Transform3d::COMPONENT_ID,
            "translation",
            KeyframeValue::Vec3(from),
            KeyframeValue::Vec3(to),
        )
    }

    /// Interpolates 3D orientation using shortest-arc spherical linear interpolation.
    #[must_use]
    pub fn with_rotation(self, from: Quat, to: Quat) -> Self {
        let norm = |q: Quat| {
            let channels = nara_core::Vec4::from(q);
            let max = channels.abs().max_element();
            if channels.is_finite() && max > 0.0 {
                Quat::from_array((channels / max).normalize().to_array())
            } else {
                Quat::IDENTITY
            }
        };
        self.with_property(
            Transform3d::COMPONENT_ID,
            "rotation",
            KeyframeValue::Quat(norm(from)),
            KeyframeValue::Quat(norm(to)),
        )
    }

    #[must_use]
    pub fn with_scale(self, from: Vec3, to: Vec3) -> Self {
        self.with_property(
            Transform3d::COMPONENT_ID,
            "scale",
            KeyframeValue::Vec3(from),
            KeyframeValue::Vec3(to),
        )
    }

    #[must_use]
    pub fn with_property(
        mut self,
        component: &'static str,
        field: &'static str,
        from: KeyframeValue,
        to: KeyframeValue,
    ) -> Self {
        self.core.track(
            component,
            ComponentFieldPath::from_fields([field]),
            from,
            to,
        );
        self
    }

    #[must_use]
    pub fn with_field_path(
        mut self,
        component: &'static str,
        path: ComponentFieldPath,
        from: KeyframeValue,
        to: KeyframeValue,
    ) -> Self {
        self.core.track(component, path, from, to);
        self
    }

    #[must_use]
    pub const fn is_finished(&self) -> bool {
        self.core.finished
    }

    #[must_use]
    pub const fn paused(&self) -> bool {
        self.core.paused
    }

    pub fn pause(&mut self) {
        self.core.paused = true;
    }

    pub fn resume(&mut self) {
        self.core.paused = false;
    }

    pub fn set_paused(&mut self, paused: bool) {
        self.core.paused = paused;
    }

    #[must_use]
    pub const fn elapsed(&self) -> Duration {
        self.core.elapsed
    }

    #[must_use]
    pub const fn duration(&self) -> Duration {
        self.core.duration
    }

    #[must_use]
    pub fn progress(&self) -> f32 {
        self.core.normalized_progress()
    }

    #[must_use]
    pub const fn error(&self) -> Option<&PropertyAnimationError> {
        self.core.error.as_ref()
    }

    pub fn restart(&mut self) {
        self.core.restart();
    }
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

impl Tweens {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_2d(mut self, tween: Tween2d) -> Self {
        self.add_2d(tween);
        self
    }

    #[must_use]
    pub fn with_3d(mut self, tween: Tween3d) -> Self {
        self.add_3d(tween);
        self
    }

    #[must_use]
    pub fn with_named_2d(mut self, name: impl Into<String>, tween: Tween2d) -> Self {
        self.set_named_2d(name, tween);
        self
    }

    #[must_use]
    pub fn with_named_3d(mut self, name: impl Into<String>, tween: Tween3d) -> Self {
        self.set_named_3d(name, tween);
        self
    }

    pub fn add_2d(&mut self, mut tween: Tween2d) {
        tween.core.clock = tween.clock;
        self.slots.push(ConcurrentSlot {
            name: None,
            core: tween.core,
        });
    }

    pub fn add_3d(&mut self, mut tween: Tween3d) {
        tween.core.clock = tween.clock;
        self.slots.push(ConcurrentSlot {
            name: None,
            core: tween.core,
        });
    }

    /// Inserts or replaces only the slot matching `name`, leaving other concurrent tweens intact.
    pub fn set_named_2d(&mut self, name: impl Into<String>, mut tween: Tween2d) {
        tween.core.clock = tween.clock;
        self.set_named(name.into(), tween.core);
    }

    /// Inserts or replaces only the slot matching `name`, leaving other concurrent tweens intact.
    pub fn set_named_3d(&mut self, name: impl Into<String>, mut tween: Tween3d) {
        tween.core.clock = tween.clock;
        self.set_named(name.into(), tween.core);
    }

    fn set_named(&mut self, name: String, core: TweenCore) {
        if let Some(slot) = self
            .slots
            .iter_mut()
            .find(|slot| slot.name.as_deref() == Some(name.as_str()))
        {
            slot.core = core;
        } else {
            self.slots.push(ConcurrentSlot {
                name: Some(name),
                core,
            });
        }
    }

    pub fn remove_named(&mut self, name: &str) -> bool {
        let before = self.slots.len();
        self.slots.retain(|slot| slot.name.as_deref() != Some(name));
        self.slots.len() != before
    }

    pub fn clear(&mut self) {
        self.slots.clear();
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    #[must_use]
    pub fn all_finished(&self) -> bool {
        self.slots
            .iter()
            .all(|slot| slot.core.finished || slot.core.error.is_some())
    }

    #[must_use]
    pub fn has_error(&self) -> bool {
        self.slots.iter().any(|slot| slot.core.error.is_some())
    }

    pub fn retain_active(&mut self) {
        self.slots
            .retain(|slot| !slot.core.finished && slot.core.error.is_none());
    }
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

impl Default for TweenSequence {
    fn default() -> Self {
        Self::new()
    }
}

impl TweenSequence {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            steps: Vec::new(),
            current: 0,
            reverse: false,
            repeat: TweenRepeat::Once,
            completed_cycles: 0,
            paused: false,
            finished: false,
            error: None,
            clock: AnimationClock::Fixed,
        }
    }

    #[must_use]
    pub const fn with_clock(mut self, clock: AnimationClock) -> Self {
        self.clock = clock;
        self
    }

    #[must_use]
    pub const fn with_repeat(mut self, repeat: TweenRepeat) -> Self {
        self.repeat = repeat;
        self
    }

    #[must_use]
    pub fn then_2d(mut self, mut tween: Tween2d) -> Self {
        tween.core.clock = self.clock;
        self.steps.push(tween.core);
        self
    }

    #[must_use]
    pub fn then_3d(mut self, mut tween: Tween3d) -> Self {
        tween.core.clock = self.clock;
        self.steps.push(tween.core);
        self
    }

    #[must_use]
    pub const fn current_step(&self) -> usize {
        self.current
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.steps.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }

    #[must_use]
    pub const fn is_finished(&self) -> bool {
        self.finished
    }

    #[must_use]
    pub const fn paused(&self) -> bool {
        self.paused
    }

    pub fn pause(&mut self) {
        self.paused = true;
    }

    pub fn resume(&mut self) {
        self.paused = false;
    }

    pub fn restart(&mut self) {
        self.current = 0;
        self.reverse = false;
        self.completed_cycles = 0;
        self.finished = false;
        self.error = None;
        for step in &mut self.steps {
            step.restart();
        }
    }

    #[must_use]
    pub const fn error(&self) -> Option<&PropertyAnimationError> {
        self.error.as_ref()
    }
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

fn advance_tweens_2d(
    world: &mut World,
    query: &mut ActiveTweens2d,
    mut scratch: Local<Vec<Entity>>,
    clock: AnimationClock,
    delta: Duration,
) {
    scratch.clear();
    scratch.extend(query.iter(world));
    for &entity in scratch.iter() {
        let Some(mut tween) = world.get_mut::<Tween2d>(entity) else {
            continue;
        };
        if tween.clock != clock
            || tween.core.paused
            || tween.core.finished
            || tween.core.error.is_some()
        {
            continue;
        }
        let elapsed = tween
            .core
            .elapsed
            .saturating_add(tween.core.scaled_delta(delta));
        let Some((progress, finished)) = tween.core.evaluate(elapsed) else {
            tween.core.elapsed = elapsed;
            continue;
        };
        let tracks = tween.core.tracks.clone();
        tween.bypass_change_detection().core.sampling = true;
        let applied = TweenCore::apply_tracks(&tracks, world, entity, progress);
        let Some(mut tween) = world.get_mut::<Tween2d>(entity) else {
            continue;
        };
        if !tween.core.sampling {
            continue;
        }
        tween.bypass_change_detection().core.sampling = false;
        match applied {
            Ok(true) => {}
            Ok(false) => continue,
            Err(error) => {
                tween.core.error = Some(error);
                continue;
            }
        }
        tween.core.elapsed = elapsed;
        tween.core.finished = finished;
        if finished {
            world
                .resource_mut::<Messages<TweenFinished>>()
                .write(TweenFinished { entity });
        }
    }
}

fn advance_tweens_3d(
    world: &mut World,
    query: &mut ActiveTweens3d,
    mut scratch: Local<Vec<Entity>>,
    clock: AnimationClock,
    delta: Duration,
) {
    scratch.clear();
    scratch.extend(query.iter(world));
    for &entity in scratch.iter() {
        let Some(mut tween) = world.get_mut::<Tween3d>(entity) else {
            continue;
        };
        if tween.clock != clock
            || tween.core.paused
            || tween.core.finished
            || tween.core.error.is_some()
        {
            continue;
        }
        let elapsed = tween
            .core
            .elapsed
            .saturating_add(tween.core.scaled_delta(delta));
        let Some((progress, finished)) = tween.core.evaluate(elapsed) else {
            tween.core.elapsed = elapsed;
            continue;
        };
        let tracks = tween.core.tracks.clone();
        tween.bypass_change_detection().core.sampling = true;
        let applied = TweenCore::apply_tracks(&tracks, world, entity, progress);
        let Some(mut tween) = world.get_mut::<Tween3d>(entity) else {
            continue;
        };
        if !tween.core.sampling {
            continue;
        }
        tween.bypass_change_detection().core.sampling = false;
        match applied {
            Ok(true) => {}
            Ok(false) => continue,
            Err(error) => {
                tween.core.error = Some(error);
                continue;
            }
        }
        tween.core.elapsed = elapsed;
        tween.core.finished = finished;
        if finished {
            world
                .resource_mut::<Messages<TweenFinished>>()
                .write(TweenFinished { entity });
        }
    }
}

fn advance_concurrent_tweens(
    world: &mut World,
    query: &mut ActiveConcurrentTweens,
    mut scratch: Local<Vec<Entity>>,
    clock: AnimationClock,
    delta: Duration,
) {
    scratch.clear();
    scratch.extend(query.iter(world));
    for &entity in scratch.iter() {
        let slot_count = world.get::<Tweens>(entity).map_or(0, |t| t.slots.len());
        let mut any_finished = false;
        for index in 0..slot_count {
            let (elapsed, progress, finished, tracks) = {
                let Some(mut tweens) = world.get_mut::<Tweens>(entity) else {
                    break;
                };
                let Some(slot) = tweens.slots.get_mut(index) else {
                    break;
                };
                if slot.core.clock != clock
                    || slot.core.paused
                    || slot.core.finished
                    || slot.core.error.is_some()
                {
                    continue;
                }
                let elapsed = slot
                    .core
                    .elapsed
                    .saturating_add(slot.core.scaled_delta(delta));
                let Some((progress, finished)) = slot.core.evaluate(elapsed) else {
                    slot.core.elapsed = elapsed;
                    continue;
                };
                let tracks = slot.core.tracks.clone();
                slot.core.sampling = true;
                (elapsed, progress, finished, tracks)
            };
            let applied = TweenCore::apply_tracks(&tracks, world, entity, progress);
            let Some(mut tweens) = world.get_mut::<Tweens>(entity) else {
                break;
            };
            let Some(slot) = tweens.slots.get_mut(index) else {
                break;
            };
            if !slot.core.sampling {
                continue;
            }
            slot.core.sampling = false;
            match applied {
                Ok(true) => {}
                Ok(false) => continue,
                Err(error) => {
                    slot.core.error = Some(error);
                    continue;
                }
            }
            slot.core.elapsed = elapsed;
            slot.core.finished = finished;
            if finished {
                any_finished = true;
            }
        }
        if any_finished {
            world
                .resource_mut::<Messages<TweenFinished>>()
                .write(TweenFinished { entity });
        }
    }
}

fn advance_tween_sequences(
    world: &mut World,
    query: &mut ActiveTweenSequences,
    mut scratch: Local<Vec<Entity>>,
    clock: AnimationClock,
    delta: Duration,
) {
    scratch.clear();
    scratch.extend(query.iter(world));
    for &entity in scratch.iter() {
        let mut remaining = delta;
        let mut zero_progress_steps = 0usize;
        loop {
            let (step_index, reverse, elapsed, consumed, progress, step_finished, tracks) = {
                let Some(mut seq) = world.get_mut::<TweenSequence>(entity) else {
                    break;
                };
                if seq.clock != clock || seq.paused || seq.finished || seq.error.is_some() {
                    break;
                }
                let zero_limit = matches!(
                    seq.repeat,
                    TweenRepeat::Loop(Some(0)) | TweenRepeat::PingPong(Some(0))
                );
                if seq.steps.is_empty() || zero_limit {
                    seq.finished = true;
                    world
                        .resource_mut::<Messages<TweenFinished>>()
                        .write(TweenFinished { entity });
                    break;
                }
                let step_index = seq.current;
                let reverse = seq.reverse;
                let Some(step) = seq.steps.get_mut(step_index) else {
                    seq.finished = true;
                    break;
                };
                if !step.valid {
                    seq.error = Some(PropertyAnimationError::InvalidTweenEndpoints);
                    break;
                }
                if step.error.is_some() {
                    seq.error = step.error.take();
                    break;
                }
                let scaled = step.scaled_delta(remaining);
                let total_step = step.delay.saturating_add(step.duration);
                let elapsed = step.elapsed.saturating_add(scaled);
                let (clamped_elapsed, consumed) = if elapsed >= total_step && step.speed > 0.0 {
                    let needed_scaled = total_step.saturating_sub(step.elapsed);
                    let consumed_unscaled = if step.speed == 1.0 {
                        needed_scaled
                    } else {
                        Duration::try_from_secs_f64(
                            needed_scaled.as_secs_f64() / f64::from(step.speed),
                        )
                        .unwrap_or(remaining)
                        .min(remaining)
                    };
                    (total_step, consumed_unscaled)
                } else {
                    (elapsed, remaining)
                };
                let Some((raw_progress, step_finished)) = step.evaluate(clamped_elapsed) else {
                    step.elapsed = clamped_elapsed;
                    break;
                };
                let progress = if reverse {
                    if step_finished {
                        0.0
                    } else {
                        let active = clamped_elapsed.saturating_sub(step.delay);
                        let linear = if step.duration.is_zero() {
                            0.0
                        } else {
                            1.0 - active.div_duration_f32(step.duration)
                        };
                        step.easing.sample(linear)
                    }
                } else {
                    raw_progress
                };
                let tracks = step.tracks.clone();
                step.sampling = true;
                (
                    step_index,
                    reverse,
                    clamped_elapsed,
                    consumed,
                    progress,
                    step_finished,
                    tracks,
                )
            };
            let _ = reverse;
            let applied = TweenCore::apply_tracks(&tracks, world, entity, progress);
            let Some(mut seq) = world.get_mut::<TweenSequence>(entity) else {
                break;
            };
            let Some(step) = seq.steps.get_mut(step_index) else {
                break;
            };
            if !step.sampling {
                break;
            }
            step.sampling = false;
            match applied {
                Ok(true) => {}
                Ok(false) => break,
                Err(error) => {
                    seq.error = Some(error);
                    break;
                }
            }
            step.elapsed = elapsed;
            step.finished = step_finished;
            remaining = remaining.saturating_sub(consumed);
            if consumed.is_zero() {
                zero_progress_steps += 1;
            } else {
                zero_progress_steps = 0;
            }
            if !step_finished {
                break;
            }
            let next_step = if seq.reverse {
                seq.current.checked_sub(1)
            } else if seq.current + 1 < seq.steps.len() {
                Some(seq.current + 1)
            } else {
                None
            };
            if let Some(next) = next_step {
                seq.current = next;
                seq.steps[next].restart();
            } else {
                seq.completed_cycles = seq.completed_cycles.saturating_add(1);
                let repeat_again = match seq.repeat {
                    TweenRepeat::Once => false,
                    TweenRepeat::Loop(None) | TweenRepeat::PingPong(None) => true,
                    TweenRepeat::Loop(Some(max)) | TweenRepeat::PingPong(Some(max)) => {
                        seq.completed_cycles < max
                    }
                };
                if repeat_again {
                    if matches!(seq.repeat, TweenRepeat::PingPong(_)) {
                        seq.reverse = !seq.reverse;
                    }
                    seq.current = if seq.reverse { seq.steps.len() - 1 } else { 0 };
                    for s in &mut seq.steps {
                        s.restart();
                    }
                } else {
                    seq.finished = true;
                    world
                        .resource_mut::<Messages<TweenFinished>>()
                        .write(TweenFinished { entity });
                    break;
                }
            }
            if remaining.is_zero() || zero_progress_steps > seq.steps.len() {
                break;
            }
        }
    }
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
