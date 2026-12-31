use std::{collections::HashSet, time::Duration};

use nara_app::SimClock;
use nara_asset::{Assets, Handle};
use nara_ecs::{Entity, World};

use super::{
    MarkerBudget, MarkerTracks, PropertyAnimationClip, PropertyAnimationError,
    PropertyAnimationEvent, PropertyPlaybackMode, PropertySample, apply_sample, blend::apply_blend,
    sample_time, scan_markers,
};

#[derive(Clone, PartialEq)]
pub(super) enum Playback {
    Single(ClipState),
    Blended(Blend),
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct ClipState {
    clip: Handle<PropertyAnimationClip>,
    elapsed: Duration,
    sampled: bool,
    completed: bool,
}

impl ClipState {
    const fn new(clip: Handle<PropertyAnimationClip>) -> Self {
        Self {
            clip,
            elapsed: Duration::ZERO,
            sampled: false,
            completed: false,
        }
    }
}

#[derive(Clone, PartialEq)]
pub(super) struct Blend {
    clips: Vec<WeightedClip>,
    fade: Option<Fade>,
}

#[derive(Clone, PartialEq)]
struct WeightedClip {
    state: ClipState,
    weight: f64,
}

#[derive(Clone, Copy, PartialEq)]
struct Fade {
    destination: usize,
    duration: Duration,
    elapsed: Duration,
}

impl Fade {
    fn weight_at(self, index: usize, base: f64, offset_ns: u128) -> f64 {
        let duration = self.duration.as_nanos();
        let elapsed = (self.elapsed.as_nanos() + offset_ns).min(duration);
        let weighted_base = base * ((duration - elapsed) as f64 / duration as f64);
        if index == self.destination {
            weighted_base + elapsed as f64 / duration as f64
        } else {
            weighted_base
        }
    }
}

impl Playback {
    pub(super) const fn new(clip: Handle<PropertyAnimationClip>) -> Self {
        Self::Single(ClipState::new(clip))
    }

    pub(super) fn weighted(
        clips: impl IntoIterator<Item = (Handle<PropertyAnimationClip>, f32)>,
    ) -> Result<Self, PropertyAnimationError> {
        let mut handles = HashSet::new();
        let mut weighted = Vec::new();
        for (clip, weight) in clips {
            if !weight.is_finite() || weight < 0.0 {
                return Err(PropertyAnimationError::InvalidWeight);
            }
            if weight == 0.0 {
                continue;
            }
            if !handles.insert(clip) {
                return Err(PropertyAnimationError::DuplicateBlendClip);
            }
            weighted.push(WeightedClip {
                state: ClipState::new(clip),
                weight: f64::from(weight),
            });
        }
        match weighted.as_slice() {
            [] => return Err(PropertyAnimationError::EmptyBlend),
            [only] => return Ok(Self::Single(only.state)),
            _ => {}
        }
        let total: f64 = weighted.iter().map(|clip| clip.weight).sum();
        for clip in &mut weighted {
            clip.weight /= total;
        }
        Ok(Self::Blended(Blend {
            clips: weighted,
            fade: None,
        }))
    }

    pub(super) fn cross_fade_to(
        &mut self,
        clip: Handle<PropertyAnimationClip>,
        duration: Duration,
    ) -> bool {
        let already_selected = match self {
            Self::Single(state) => state.clip == clip,
            Self::Blended(blend) => blend
                .fade
                .is_some_and(|fade| blend.clips[fade.destination].state.clip == clip),
        };
        if already_selected {
            return false;
        }

        let mut clips = match std::mem::replace(self, Self::new(clip)) {
            Self::Single(state) => vec![WeightedClip { state, weight: 1.0 }],
            Self::Blended(mut blend) => {
                if let Some(fade) = blend.fade {
                    for (index, clip) in blend.clips.iter_mut().enumerate() {
                        clip.weight = fade.weight_at(index, clip.weight, 0);
                    }
                    blend.clips.retain(|clip| clip.weight > 0.0);
                }
                blend.clips
            }
        };
        if let [only] = clips.as_slice()
            && only.state.clip == clip
        {
            *self = Self::Single(only.state);
            return true;
        }
        let destination = clips
            .iter()
            .position(|entry| entry.state.clip == clip)
            .unwrap_or_else(|| {
                clips.push(WeightedClip {
                    state: ClipState::new(clip),
                    weight: 0.0,
                });
                clips.len() - 1
            });
        *self = Self::Blended(Blend {
            clips,
            fade: Some(Fade {
                destination,
                duration,
                elapsed: Duration::ZERO,
            }),
        });
        true
    }

    pub(super) fn restart(&mut self) {
        match self {
            Self::Single(state) => *state = ClipState::new(state.clip),
            Self::Blended(blend) => {
                for clip in &mut blend.clips {
                    clip.state = ClipState::new(clip.state.clip);
                }
                if let Some(fade) = &mut blend.fade {
                    fade.elapsed = Duration::ZERO;
                }
            }
        }
    }

    pub(super) fn seek(&mut self, time: Duration) {
        match self {
            Self::Single(state) => {
                state.elapsed = time;
                state.sampled = false;
                state.completed = false;
            }
            Self::Blended(blend) => {
                for clip in &mut blend.clips {
                    clip.state.elapsed = time;
                    clip.state.sampled = false;
                    clip.state.completed = false;
                }
            }
        }
    }

    const fn primary(&self) -> &ClipState {
        match self {
            Self::Single(state) => state,
            Self::Blended(blend) => {
                let index = match blend.fade {
                    Some(fade) => fade.destination,
                    None => 0,
                };
                &blend.clips.as_slice()[index].state
            }
        }
    }

    pub(super) const fn clip(&self) -> Handle<PropertyAnimationClip> {
        self.primary().clip
    }

    pub(super) const fn elapsed(&self) -> Duration {
        self.primary().elapsed
    }

    pub(super) fn is_single_clip(&self, clip: Handle<PropertyAnimationClip>) -> bool {
        matches!(self, Self::Single(state) if state.clip == clip)
    }

    pub(super) fn completed(&self) -> bool {
        match self {
            Self::Single(state) => state.completed,
            Self::Blended(blend) => {
                blend.fade.is_none() && blend.clips.iter().all(|clip| clip.state.completed)
            }
        }
    }

    pub(super) fn step(
        &self,
        assets: &Assets<PropertyAnimationClip>,
        scaled: Option<Duration>,
    ) -> Option<PlaybackStep> {
        let Self::Blended(blend) = self else {
            let step = ClipStep::new(*self.primary(), assets, scaled)?;
            return step.changed().then_some(PlaybackStep::Single(step));
        };
        let fade = blend.fade;
        // The fade has a finite endpoint even if a cyclic clip cannot represent this step.
        let delta = scaled.unwrap_or(Duration::MAX);
        let mut changed = fade.is_some() && !delta.is_zero();
        let mut clips = Vec::with_capacity(blend.clips.len());
        for (index, clip) in blend.clips.iter().enumerate() {
            if delta.is_zero() && fade.is_some_and(|f| f.weight_at(index, clip.weight, 0) == 0.0) {
                continue;
            }
            // A source can cross markers up to the fade boundary even if it
            // contributes nothing to the final pose. Only the destination runs on.
            let remaining = fade
                .filter(|f| index != f.destination)
                .map(|f| f.duration - f.elapsed);
            let clip_delta = remaining.map(|time| time.min(delta)).or(scaled);
            let Some(step) = ClipStep::new(clip.state, assets, clip_delta) else {
                // An unloaded source cannot emit events, but must not stall the destination.
                if remaining.is_some_and(|time| delta >= time) {
                    continue;
                }
                return None;
            };
            changed |= step.changed();
            clips.push(WeightedStep {
                index,
                weight: clip.weight,
                step,
            });
        }
        changed.then_some(PlaybackStep::Blended(BlendStep { clips, fade, delta }))
    }
}

pub(super) enum PlaybackStep {
    Single(ClipStep),
    Blended(BlendStep),
}

pub(super) struct BlendStep {
    clips: Vec<WeightedStep>,
    // Keep the start of the fade for event crossings, even after committing the pose.
    fade: Option<Fade>,
    delta: Duration,
}

struct WeightedStep {
    index: usize,
    weight: f64,
    step: ClipStep,
}

impl WeightedStep {
    fn weight_at(&self, fade: Option<Fade>, offset_ns: u128) -> f64 {
        fade.map_or(self.weight, |f| {
            f.weight_at(self.index, self.weight, offset_ns)
        })
    }
}

impl PlaybackStep {
    pub(super) fn apply(
        &self,
        world: &mut World,
        entity: Entity,
        is_current: impl Fn(&mut World) -> bool,
    ) -> Result<bool, PropertyAnimationError> {
        match self {
            Self::Single(step) => apply_sample(world, entity, step.samples(), is_current),
            Self::Blended(step) => apply_blend(
                world,
                entity,
                step.clips.iter().filter_map(|clip| {
                    let weight = clip.weight_at(step.fade, step.delta.as_nanos());
                    (weight > 0.0).then_some((weight, &clip.step))
                }),
                is_current,
            ),
        }
    }

    pub(super) fn commit(&self, playback: &mut Playback) {
        match (self, &mut *playback) {
            (Self::Single(step), _) => *playback = Playback::Single(step.after),
            (Self::Blended(step), Playback::Blended(blend)) => {
                for clip in &step.clips {
                    blend.clips[clip.index].state = clip.step.after;
                }
                if let Some(fade) = &mut blend.fade {
                    fade.elapsed = fade.elapsed.saturating_add(step.delta);
                    if fade.elapsed >= fade.duration {
                        *playback = Playback::Single(blend.clips[fade.destination].state);
                    }
                }
            }
            (Self::Blended(_), Playback::Single(_)) => {}
        }
    }

    pub(super) fn write_events(&self, world: &mut World, entity: Entity, clock: SimClock) {
        match self {
            Self::Single(step) => step.write_events(world, entity, clock, |_| true),
            Self::Blended(step) => {
                for clip in &step.clips {
                    clip.step.write_events(world, entity, clock, |offset| {
                        clip.weight_at(step.fade, offset) > 0.0
                    });
                }
            }
        }
    }
}

pub(super) struct ClipStep {
    clip: PropertyAnimationClip,
    before: ClipState,
    after: ClipState,
}

impl ClipStep {
    fn new(
        mut before: ClipState,
        assets: &Assets<PropertyAnimationClip>,
        delta: Option<Duration>,
    ) -> Option<Self> {
        let clip = assets.get(before.clip)?.clone();
        let (start, mut elapsed) =
            super::playback_interval(before.elapsed, delta, clip.duration(), clip.mode());
        before.elapsed = start;
        let once = clip.mode() == PropertyPlaybackMode::Once;
        if once {
            elapsed = elapsed.min(clip.duration());
        }
        let after = ClipState {
            elapsed,
            sampled: true,
            completed: once && elapsed == clip.duration(),
            ..before
        };
        Some(Self {
            clip,
            before,
            after,
        })
    }

    fn changed(&self) -> bool {
        !self.before.sampled
            || self.before.elapsed != self.after.elapsed
            || self.before.completed != self.after.completed
    }

    pub(super) fn samples(&self) -> impl Iterator<Item = PropertySample<'_>> {
        let phase = sample_time(self.after.elapsed, self.clip.duration(), self.clip.mode());
        self.clip.tracks().iter().map(move |track| PropertySample {
            target: track.target_child,
            component: &track.component,
            path: &track.path,
            value: track.sample(phase),
        })
    }

    fn write_events(
        &self,
        world: &mut World,
        entity: Entity,
        clock: SimClock,
        active: impl Fn(u128) -> bool,
    ) {
        if !self.changed() {
            return;
        }
        let mut emit = |event| crate::events::emit(world, clock, event);
        scan_markers(
            MarkerTracks {
                clip: &self.clip,
                overlay: &[],
            },
            self.clip.mode(),
            !self.before.sampled,
            self.before.elapsed,
            self.after.elapsed,
            &mut MarkerBudget::new(super::markers::MARKER_LIMIT_PER_TICK, 16384),
            |offset, marker| {
                if !active(offset.saturating_sub(self.before.elapsed.as_nanos())) {
                    return std::ops::ControlFlow::Continue(false);
                }
                emit(PropertyAnimationEvent::Marker {
                    entity,
                    clip: self.before.clip,
                    clock,
                    name: marker.name.clone(),
                });
                std::ops::ControlFlow::Continue(true)
            },
        );
        if self.after.completed
            && !self.before.completed
            && active(
                self.after
                    .elapsed
                    .saturating_sub(self.before.elapsed)
                    .as_nanos(),
            )
        {
            emit(PropertyAnimationEvent::Completed {
                entity,
                clip: self.before.clip,
                clock,
            });
        }
    }
}

impl nara_app::FixedCheckpoint for super::AnimationPlayer {
    const KEY: &'static str = "nara.clip.v1";
    fn same_fixed_state(&self, saved: &Self) -> bool {
        self.clock == saved.clock
            && (self.speed + 0.0).to_bits() == (saved.speed + 0.0).to_bits()
            && self.playing == saved.playing
            && self.release_materials == saved.release_materials
            && self.sampling == saved.sampling
            && self.generated_by_source == saved.generated_by_source
            && self.following_source == saved.following_source
            && self.asset_revision == saved.asset_revision
            && self.error == saved.error
            && self.playback == saved.playback
    }
    fn fixed(&self) -> bool {
        self.clock == SimClock::Fixed
    }
    fn related(&self, w: &World, e: Entity, out: &mut Vec<Entity>) {
        crate::checkpoint::targets(w, e, out);
        match &self.playback {
            Playback::Single(s) => crate::checkpoint::clip_targets(w, e, s.clip, out),
            Playback::Blended(b) => {
                for clip in &b.clips {
                    crate::checkpoint::clip_targets(w, e, clip.state.clip, out);
                }
            }
        }
    }
    fn capture_related_restore(w: &World, owners: &[Entity]) -> nara_app::FixedComponentRestore {
        let requests = crate::checkpoint::save_components::<super::AnimationRequest>(w, owners);
        let targets =
            crate::checkpoint::save_components::<crate::AnimationTargetEntities>(w, owners);
        Box::new(move |world, phase, extra| {
            // A source may have created its first fixed player after capture. Its
            // hydration cache must disappear together with that generated player.
            if phase == nara_app::FixedRestorePhase::Prune {
                for &owner in extra {
                    if let Ok(mut row) = world.get_entity_mut(owner)
                        && !row.contains::<super::AnimationPlayer>()
                    {
                        row.remove::<super::AnimationRequest>();
                    }
                }
            }
            targets(world, phase);
            requests(world, phase);
            Ok(())
        })
    }
    fn encode(&self, w: &World, e: Entity, out: &mut nara_app::FixedBytes<'_>) {
        crate::checkpoint::encode_targets(w, e, out);
        out.option(w.get::<super::AnimationRequest>(e), |out, request| {
            out.option(request.applied_clip, |out, handle| {
                crate::checkpoint::clip(w, handle, out);
                out.flag(handle == self.clip());
            });
        });
        out.f32(self.speed);
        for b in [
            self.playing,
            self.release_materials,
            self.sampling,
            self.generated_by_source,
            self.following_source,
        ] {
            out.flag(b);
        }
        out.option(self.asset_revision, |out, revision| {
            out.flag(
                w.get_resource::<Assets<PropertyAnimationClip>>()
                    .is_some_and(|a| a.slot_revision(self.clip()) == revision),
            );
        });
        out.option(
            self.error.as_ref(),
            crate::checkpoint::encode_property_error,
        );
        let clip = |out: &mut nara_app::FixedBytes<'_>, s: &ClipState| {
            crate::checkpoint::clip(w, s.clip, out);
            out.duration(s.elapsed);
            out.flag(s.sampled);
            out.flag(s.completed);
        };
        match &self.playback {
            Playback::Single(s) => {
                out.tag(0);
                clip(out, s);
            }
            Playback::Blended(b) => {
                out.tag(1);
                out.len_prefix(b.clips.len());
                for c in &b.clips {
                    clip(out, &c.state);
                    out.f64(c.weight);
                }
                out.option(b.fade, |out, f| {
                    out.len_prefix(f.destination);
                    out.duration(f.duration);
                    out.duration(f.elapsed);
                });
            }
        }
    }
}
