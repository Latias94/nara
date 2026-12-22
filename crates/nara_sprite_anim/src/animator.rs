use std::time::Duration;

use nara_app::{
    App, CoreStage, FixedTime, FixedUpdateSet, FrameCleanup, Plugin, PluginCategory,
    PluginDeclaration, PluginError, PluginId, VirtualTime,
};
use nara_asset::{ASSET_PLUGIN_ID, AssetAppExt, AssetLoadSet, Assets, Handle};
use nara_ecs::{
    Component, Entity, IntoScheduleConfigs, Mut, Query, Res, ResMut, SystemSet,
    bevy_ecs::message::{Message, Messages},
};
use nara_scene::spatial::SpatialFixedSet;
use thiserror::Error;

use super::{Clip, FrameSample, SpriteAnimationLoader, SpriteAnimationSet};
use crate::{FrameLayout, TextureRegion};
use nara_core::Vec2;
use std::sync::Arc;

/// The last sampled frame, shared by presentation systems in any dimension.
#[derive(Component, Debug, Clone, Default, PartialEq)]
pub struct SpriteFrameState {
    pub region: Option<TextureRegion>,
    pub layout: Option<Arc<FrameLayout>>,
    pub frame_index: u32,
}
impl SpriteFrameState {
    /// Local Y-up point for a named socket, using the full canvas size and normalized anchor.
    #[must_use]
    pub fn socket_local_point(
        &self,
        name: &str,
        size: Vec2,
        anchor: Vec2,
        flip_x: bool,
        flip_y: bool,
    ) -> Option<Vec2> {
        let layout = self.layout.as_ref()?;
        Some(layout.local_point(
            Vec2::from_array(*layout.sockets.get(name)?),
            size,
            anchor,
            flip_x,
            flip_y,
        ))
    }
}

/// Entities sampled in this stage, including resident sets with a missing clip.
#[derive(nara_ecs::Resource, Default)]
pub struct SampledSpriteFrames(Vec<Entity>);

impl SampledSpriteFrames {
    pub fn entities(&self) -> &[Entity] {
        &self.0
    }
}

/// Presentation fields coupled to fixed rollback and authored animator removal.
#[derive(nara_ecs::Resource)]
pub struct SpriteProjectionHooks {
    pub capture: fn(&nara_ecs::World, &[Entity]) -> nara_app::FixedComponentRestore,
    pub reset: fn(&mut nara_ecs::EntityWorldMut<'_>),
}

/// Publishes CPU samples before presentation in TaskUpdate, Update and FixedUpdate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub struct SpriteFrameSampleSet;

/// Time source and schedule for a [`SpriteAnimator`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SpriteAnimationClock {
    /// Advance once in `Update` using [`VirtualTime::delta`].
    #[default]
    Virtual,
    /// Advance once per tick in `FixedUpdate` using [`FixedTime::delta`].
    Fixed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlaybackState {
    Playing,
    Paused,
    WaitingForClip,
    Completed,
}

/// Samples a named sprite animation and publishes a local frame state.
///
/// Playback waits for the animation set to be available. If a resident set
/// lacks the selected clip, the region is cleared and active playback waits for its return.
/// A paused or completed animator holds its elapsed time. Looping and ping-pong elapsed time
/// accumulates across cycles up to [`Duration::MAX`].
#[derive(Debug, Clone, Component)]
#[require(SpriteFrameState)]
pub struct SpriteAnimator {
    set: Handle<SpriteAnimationSet>,
    clip: String,
    elapsed: Option<Duration>,
    speed: f32,
    fractional_nanos: f64,
    state: PlaybackState,
    clock: SpriteAnimationClock,
    #[cfg(feature = "scene")]
    pub(super) generated_by_source: bool,
}

impl SpriteAnimator {
    /// Starts the named clip from zero with virtual time at normal speed.
    #[must_use]
    pub fn new(set: Handle<SpriteAnimationSet>, clip: impl Into<String>) -> Self {
        Self {
            set,
            clip: clip.into(),
            elapsed: None,
            speed: 1.0,
            fractional_nanos: 0.0,
            state: PlaybackState::Playing,
            clock: SpriteAnimationClock::Virtual,
            #[cfg(feature = "scene")]
            generated_by_source: false,
        }
    }

    #[must_use]
    pub const fn with_clock(mut self, clock: SpriteAnimationClock) -> Self {
        self.clock = clock;
        self
    }

    #[must_use]
    pub const fn clock(&self) -> SpriteAnimationClock {
        self.clock
    }

    #[must_use]
    pub const fn set(&self) -> Handle<SpriteAnimationSet> {
        self.set
    }

    #[must_use]
    pub fn clip(&self) -> &str {
        &self.clip
    }

    #[must_use]
    pub fn elapsed(&self) -> Duration {
        self.elapsed.unwrap_or_default()
    }

    #[must_use]
    pub const fn speed(&self) -> f32 {
        self.speed
    }

    #[must_use]
    pub fn is_playing(&self) -> bool {
        self.state == PlaybackState::Playing
    }

    /// Selects a clip and starts playback. Selecting the current clip resumes it if paused
    /// and starts it over if completed. Use [`Self::restart`] to reset an active clip.
    pub fn play(&mut self, clip: impl AsRef<str>) {
        let clip = clip.as_ref();
        if self.clip != clip {
            self.clip.clear();
            self.clip.push_str(clip);
            self.restart();
        } else if self.state == PlaybackState::Completed {
            self.restart();
        } else {
            self.resume();
        }
    }

    /// Starts the current clip from zero, including its first frame's marker.
    pub fn restart(&mut self) {
        self.elapsed = None;
        self.fractional_nanos = 0.0;
        self.state = PlaybackState::Playing;
    }

    /// Holds the current playback time.
    pub fn pause(&mut self) {
        if matches!(
            self.state,
            PlaybackState::Playing | PlaybackState::WaitingForClip
        ) {
            self.state = PlaybackState::Paused;
        }
    }

    /// Continues paused playback. Completed clips can be started again with [`Self::play`].
    pub fn resume(&mut self) {
        if self.state == PlaybackState::Paused {
            self.state = PlaybackState::Playing;
        }
    }

    /// Sets a finite, nonnegative scale for subsequent time deltas.
    pub fn set_speed(&mut self, speed: f32) -> Result<(), SpriteAnimationSpeedError> {
        if !speed.is_finite() || speed < 0.0 {
            return Err(SpriteAnimationSpeedError(speed));
        }
        self.speed = speed;
        Ok(())
    }

    #[cfg(feature = "scene")]
    pub(super) fn apply_source(&mut self, set: Handle<SpriteAnimationSet>, clip: &str) {
        if self.set != set {
            self.set = set;
            self.clip.clear();
            self.clip.push_str(clip);
            self.restart();
        } else if self.clip != clip {
            self.play(clip);
        }
    }

    fn advance(
        &mut self,
        clip: &Clip,
        entity: Entity,
        delta: Duration,
        events: &mut impl FnMut(SpriteAnimationEvent),
    ) -> FrameSample {
        let previous = self.elapsed;
        let elapsed = self.elapsed().saturating_add(self.scale_delta(delta));
        let sample = clip.sample(elapsed);
        let elapsed = if sample.finished {
            clip.duration()
        } else {
            elapsed
        };
        clip.visit_markers(previous, elapsed, |marker| {
            events(SpriteAnimationEvent::FrameMarker {
                entity,
                clip: self.clip.clone(),
                marker: marker.to_owned(),
            });
        });
        self.elapsed = Some(elapsed);
        if sample.finished {
            self.state = PlaybackState::Completed;
            events(SpriteAnimationEvent::Completed {
                entity,
                clip: self.clip.clone(),
            });
        }
        sample
    }

    fn scale_delta(&mut self, delta: Duration) -> Duration {
        if self.speed == 0.0 || delta.is_zero() {
            return Duration::ZERO;
        }
        if self.speed == 1.0 {
            return delta;
        }
        let scaled = delta.as_nanos() as f64 * f64::from(self.speed) + self.fractional_nanos;
        self.fractional_nanos = scaled.fract();
        let nanos = (scaled as u128).min(Duration::MAX.as_nanos());
        Duration::new(
            (nanos / 1_000_000_000) as u64,
            (nanos % 1_000_000_000) as u32,
        )
    }
}

/// An invalid sprite animation playback speed.
#[derive(Debug, Clone, Copy, PartialEq, Error)]
#[error("sprite animation speed must be finite and nonnegative, got {0}")]
pub struct SpriteAnimationSpeedError(pub f32);

/// A marker crossed or a clip completed by a [`SpriteAnimator`].
///
/// Markers are sent in playback order on entering a frame, including the initial frame and
/// cycle wraps. Each step sends up to [`super::MAX_MARKERS_PER_STEP`] markers per animator;
/// the elapsed time and sampled frame include the entire step. `Once` sends one completion after
/// its final frame's duration, after that step's markers. Read messages after
/// [`SpriteAnimationUpdateSet`] within the animator's schedule, or in a later schedule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpriteAnimationEvent {
    FrameMarker {
        entity: Entity,
        clip: String,
        marker: String,
    },
    Completed {
        entity: Entity,
        clip: String,
    },
}

impl Message for SpriteAnimationEvent {}

/// Advances animators and writes sprite regions and messages in `Update` and `FixedUpdate`.
/// In `FixedUpdate`, this set runs in [`SpatialFixedSet::SpriteAnimation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub struct SpriteAnimationUpdateSet;

/// Registers sprite animation assets and updates sprites before extraction.
#[derive(Debug, Default, Clone, Copy)]
pub struct SpriteAnimationPlugin;

/// Stable ID for the sprite animation plugin in Nara plugin groups.
pub const SPRITE_ANIMATION_PLUGIN_ID: PluginId = PluginId::new("nara.sprite-animation");
const DECLARATION: PluginDeclaration =
    PluginDeclaration::new(SPRITE_ANIMATION_PLUGIN_ID, PluginCategory::Runtime)
        .with_rollback_compatibility(nara_app::RollbackCompatibility::Checkpointable)
        .requires_plugins(&[ASSET_PLUGIN_ID]);

impl Plugin for SpriteAnimationPlugin {
    fn declaration() -> &'static PluginDeclaration {
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.register_fixed_checkpoint::<SpriteAnimator>()?;
        app.register_asset_loader(SpriteAnimationLoader)?
            .add_rollback_message::<nara_app::FixedMessage<SpriteAnimationEvent>>()?
            .init_resource::<Messages<SpriteAnimationEvent>>()?
            .init_resource::<SampledSpriteFrames>()?
            .configure_sets(
                CoreStage::FixedUpdate,
                (
                    SpatialFixedSet::SpriteAnimation.in_set(FixedUpdateSet::Finalize),
                    SpriteAnimationUpdateSet.in_set(SpatialFixedSet::SpriteAnimation),
                ),
            )?
            .add_systems(
                CoreStage::FixedUpdate,
                advance_fixed
                    .in_set(SpriteFrameSampleSet)
                    .in_set(SpriteAnimationUpdateSet),
            )?
            .add_systems(
                CoreStage::Update,
                advance_virtual
                    .in_set(SpriteFrameSampleSet)
                    .in_set(SpriteAnimationUpdateSet),
            )?
            .add_systems(
                FrameCleanup,
                |mut events: ResMut<Messages<SpriteAnimationEvent>>| events.update(),
            )?;
        let resample = resample_animations
            .in_set(nara_scene::spatial::SpatialTaskSet::SpriteSample)
            .in_set(SpriteFrameSampleSet)
            .after(AssetLoadSet::Publish);
        #[cfg(feature = "scene")]
        let resample = {
            super::hydration::install(app)?;
            resample.after(super::hydration::SpriteAnimationHydrationSet)
        };
        app.add_systems(CoreStage::TaskUpdate, resample)?;
        Ok(())
    }
}

fn sync_clip_state(animator: &mut Mut<'_, SpriteAnimator>, available: bool) {
    let state = match (animator.state, available) {
        (PlaybackState::Playing, false) => PlaybackState::WaitingForClip,
        (PlaybackState::WaitingForClip, true) => PlaybackState::Playing,
        (state, _) => state,
    };
    if animator.state != state {
        animator.state = state;
    }
}

type AnimatedFrames<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static mut SpriteAnimator,
        &'static mut SpriteFrameState,
    ),
>;

fn apply_frame(mut state: Mut<'_, SpriteFrameState>, sample: Option<(&Clip, usize)>) {
    let frame = sample.map(|(clip, index)| &clip.frames()[index]);
    let region = frame.map(super::Frame::region);
    let layout = frame.and_then(super::Frame::layout);
    let frame_index = sample.map_or(0, |(_, index)| index as u32);
    let changed = match (state.layout.as_ref(), layout) {
        (Some(old), Some(next)) => !Arc::ptr_eq(old, next),
        (None, None) => false,
        _ => true,
    };
    if changed || state.region != region || state.frame_index != frame_index {
        *state = SpriteFrameState {
            region,
            layout: layout.cloned(),
            frame_index,
        };
    }
}

fn resample_animations(
    assets: Res<Assets<SpriteAnimationSet>>,
    mut animators: AnimatedFrames,
    mut sampled: ResMut<SampledSpriteFrames>,
) {
    sampled.0.clear();
    for (entity, mut animator, state) in &mut animators {
        // A resident set can remove a clip. An evicted set can still be reloading.
        let Some(set) = assets.get(animator.set) else {
            continue;
        };
        let clip = set.get(&animator.clip);
        sync_clip_state(&mut animator, clip.is_some());
        let frame = clip.map(|clip| (clip, clip.sample(animator.elapsed()).index));
        apply_frame(state, frame);
        sampled.0.push(entity);
    }
}

fn advance_virtual(
    time: Res<VirtualTime>,
    assets: Res<Assets<SpriteAnimationSet>>,
    frames: AnimatedFrames,
    mut sampled: ResMut<SampledSpriteFrames>,
    mut events: ResMut<Messages<SpriteAnimationEvent>>,
) {
    advance_animations(
        SpriteAnimationClock::Virtual,
        time.delta,
        &assets,
        frames,
        &mut sampled,
        &mut |event| {
            events.write(event);
        },
    );
}

fn advance_fixed(
    time: Res<FixedTime>,
    simulation: Option<Res<nara_app::FixedSimulation>>,
    mut fixed: ResMut<Messages<nara_app::FixedMessage<SpriteAnimationEvent>>>,
    assets: Res<Assets<SpriteAnimationSet>>,
    frames: AnimatedFrames,
    mut sampled: ResMut<SampledSpriteFrames>,
    mut events: ResMut<Messages<SpriteAnimationEvent>>,
) {
    advance_animations(
        SpriteAnimationClock::Fixed,
        time.delta(),
        &assets,
        frames,
        &mut sampled,
        &mut |event| {
            if simulation.is_none() {
                events.write(event.clone());
            }
            fixed.write(nara_app::FixedMessage(event));
        },
    );
}

fn advance_animations(
    clock: SpriteAnimationClock,
    delta: Duration,
    assets: &Assets<SpriteAnimationSet>,
    mut frames: AnimatedFrames,
    sampled: &mut SampledSpriteFrames,
    events: &mut impl FnMut(SpriteAnimationEvent),
) {
    sampled.0.clear();
    for (entity, mut animator, state) in &mut frames {
        if animator.clock != clock {
            continue;
        }
        let Some(set) = assets.get(animator.set) else {
            continue;
        };
        let clip = set.get(&animator.clip);
        sync_clip_state(&mut animator, clip.is_some());
        let frame = clip.map(|clip| {
            let sample = if animator.is_playing() {
                animator.advance(clip, entity, delta, events)
            } else {
                clip.sample(animator.elapsed())
            };
            (clip, sample.index)
        });
        apply_frame(state, frame);
        sampled.0.push(entity);
    }
}

impl nara_app::FixedCheckpoint for SpriteAnimator {
    const KEY: &'static str = "nara.sprite-animator.v1";
    fn same_fixed_state(&self, saved: &Self) -> bool {
        #[cfg(feature = "scene")]
        if self.generated_by_source != saved.generated_by_source {
            return false;
        }
        self.clock == saved.clock
            && self.set == saved.set
            && self.clip == saved.clip
            && self.elapsed == saved.elapsed
            && self.state == saved.state
            && (self.speed + 0.0).to_bits() == (saved.speed + 0.0).to_bits()
            && (self.fractional_nanos + 0.0).to_bits() == (saved.fractional_nanos + 0.0).to_bits()
    }
    fn fixed(&self) -> bool {
        self.clock == SpriteAnimationClock::Fixed
    }
    fn encode(&self, w: &nara_ecs::World, e: Entity, out: &mut nara_app::FixedBytes<'_>) {
        out.option(w.get::<SpriteFrameState>(e), |o, sprite| {
            o.u64(sprite.frame_index.into());
            o.option(sprite.layout.as_deref(), |o, layout| {
                for pair in [
                    layout.source_size,
                    layout.sprite_source_offset,
                    layout.trimmed_size,
                ] {
                    for v in pair {
                        o.u64(v.into());
                    }
                }
                o.option(layout.pivot, |o, pivot| o.floats(pivot));
                o.len_prefix(layout.sockets.len());
                for (name, point) in &layout.sockets {
                    o.text(name);
                    o.floats(*point);
                }
            });
            o.option(sprite.region, |o, region| {
                o.floats(region.min.to_array());
                o.floats(region.size.to_array());
            });
        });
        out.option(
            w.get_resource::<nara_asset::AssetServer>()
                .and_then(|s| s.product(self.set.id())),
            |o, id| o.bytes(&id.to_bytes()),
        );
        out.option(
            w.resource::<Assets<SpriteAnimationSet>>().get(self.set),
            |o, set| {
                let id = self.set.id();
                let revision = w
                    .get_resource::<nara_asset::AssetStates>()
                    .and_then(|states| states.version(id))
                    .map_or(0, |v| v.raw());
                let key = nara_app::AssetDigestKey::new::<SpriteAnimationSet>(id.raw(), revision);
                o.cached_asset_bytes(key, |o| {
                    o.bytes(&set.encode_cooked().expect("validated sprite set"))
                });
            },
        );
        out.text(&self.clip);
        out.option(self.elapsed, |o, v| o.duration(v));
        out.f32(self.speed);
        out.f64(self.fractional_nanos);
        out.tag(self.state as u8);
        #[cfg(feature = "scene")]
        out.flag(self.generated_by_source);
    }
    fn capture_related_restore(
        w: &nara_ecs::World,
        owners: &[Entity],
    ) -> nara_app::FixedComponentRestore {
        // An entity may gain a fixed animator after capture. Preserve any frame it
        // already owned, including on disabled entities, without rewinding other clocks.
        let mut frames = std::collections::HashMap::new();
        if let Some(mut query) = w
            .try_query_filtered::<(Entity, &SpriteFrameState), nara_ecs::Allow<nara_ecs::Disabled>>(
            )
        {
            frames.extend(query.iter(w).map(|(e, state)| (e, state.clone())));
        }
        let projected = w
            .get_resource::<SpriteProjectionHooks>()
            .map(|hook| (hook.capture)(w, owners));
        let owners = owners.to_vec();
        Box::new(move |w, phase, extra| {
            if phase == nara_app::FixedRestorePhase::Finalize {
                for &e in owners.iter().chain(extra) {
                    let Some(saved) = frames.get(&e) else {
                        if let Ok(mut row) = w.get_entity_mut(e) {
                            row.remove::<SpriteFrameState>();
                        }
                        continue;
                    };
                    if w.get::<SpriteFrameState>(e) != Some(saved)
                        && let Ok(mut row) = w.get_entity_mut(e)
                    {
                        row.insert(saved.clone());
                    }
                }
            }
            if let Some(restore) = &projected {
                restore(w, phase, extra)?;
            }
            Ok(())
        })
    }
}
