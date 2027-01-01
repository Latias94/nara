use std::cmp::Reverse;

use nara_core::Vec3;
use nara_ecs::{Entity, Resource};
use nara_scene::{Easing, SpatialRoots, WorldOriginRebasePoses3d};
use {crate::follow::FramingOrigin2d, nara_core::Vec2, std::sync::Arc};

/// Determines how a virtual camera takes over from the current shot.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum CameraTransition {
    /// Uses the authored blend settings or the brain's default.
    #[default]
    Inherit,
    Cut,
    Blend {
        duration: f32,
        easing: Easing,
    },
}

impl CameraTransition {
    pub(crate) fn resolve(self, authored: (f32, Easing), default: (f32, Easing)) -> (f32, Easing) {
        match self {
            Self::Inherit if authored.0.is_finite() && authored.0 > 0.0 => authored,
            Self::Inherit => default,
            Self::Cut => (0.0, default.1),
            Self::Blend { duration, easing } => (duration, easing),
        }
    }
}

/// A transition starts from an owned snapshot, independent of the outgoing entity's lifetime.
#[derive(Debug, Clone, PartialEq)]
pub struct CameraBlendState<T> {
    active: Option<Entity>,
    current: Option<T>,
    blend: Option<CameraBlendTransition<T>>,
    timeline: Option<(Entity, Option<f32>)>,
    shot_origin: Option<ShotOrigin>,
    blend_origins: Vec<(ShotOrigin, f64)>,
    directed: bool,
    transition_generation: u64,
    pub(crate) fixed_cut_frame: Option<u64>,
}

/// Snapshot of an in-flight blend. Times are measured in seconds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CameraBlendTransition<T> {
    pub from: T,
    pub duration: f64,
    pub elapsed: f64,
    pub easing: Easing,
}

impl<T> CameraBlendTransition<T> {
    fn weight(&self) -> f32 {
        self.easing
            .sample((self.elapsed / self.duration) as f32)
            .clamp(0.0, 1.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EntityOrigin {
    entity: Entity,
    exempt: bool,
}

impl EntityOrigin {
    pub(crate) fn new(entity: Entity, roots: &mut SpatialRoots) -> Self {
        Self::with_domain(entity, roots.is_exempt(entity))
    }

    pub(crate) const fn with_domain(entity: Entity, exempt: bool) -> Self {
        Self { entity, exempt }
    }

    pub(crate) fn translate(
        self,
        pose: Vec3,
        poses: &WorldOriginRebasePoses3d,
        shift: Vec3,
    ) -> Vec3 {
        poses.translate_position(
            self.entity,
            pose,
            if self.exempt { Vec3::ZERO } else { shift },
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ShotOrigin {
    Entity(EntityOrigin),
    World { exempt: bool },
    Framing(Arc<FramingOrigin2d>),
}

impl ShotOrigin {
    pub(crate) fn new(entity: Entity, roots: &mut SpatialRoots) -> Self {
        Self::Entity(EntityOrigin::new(entity, roots))
    }

    fn rebase(&mut self, poses: &WorldOriginRebasePoses3d, shift: Vec3) -> RebasedShotOrigin {
        match self {
            Self::Entity(origin) => RebasedShotOrigin::Entity(*origin),
            Self::World { exempt } => RebasedShotOrigin::World { exempt: *exempt },
            Self::Framing(origin) => {
                RebasedShotOrigin::Framing(Arc::make_mut(origin).rebase(poses, shift))
            }
        }
    }

    pub(crate) fn rebase_point(
        &mut self,
        point: Vec3,
        poses: &WorldOriginRebasePoses3d,
        shift: Vec3,
    ) -> Vec3 {
        self.rebase(poses, shift).translate(point, poses, shift)
    }
}

enum RebasedShotOrigin {
    Entity(EntityOrigin),
    World { exempt: bool },
    Framing(Vec2),
}

impl RebasedShotOrigin {
    fn translate(&self, point: Vec3, poses: &WorldOriginRebasePoses3d, shift: Vec3) -> Vec3 {
        match self {
            Self::Entity(origin) => origin.translate(point, poses, shift),
            Self::World { exempt } => {
                if *exempt {
                    point
                } else {
                    point + shift
                }
            }
            Self::Framing(displacement) => point + displacement.extend(0.0),
        }
    }
}

impl<T> Default for CameraBlendState<T> {
    fn default() -> Self {
        Self {
            active: None,
            current: None,
            blend: None,
            timeline: None,
            shot_origin: None,
            blend_origins: Vec::new(),
            directed: false,
            transition_generation: 0,
            fixed_cut_frame: None,
        }
    }
}

impl<T: Copy> CameraBlendState<T> {
    pub const fn active(&self) -> Option<Entity> {
        self.active
    }

    pub const fn current(&self) -> Option<T> {
        self.current
    }

    #[must_use]
    pub const fn transition(&self) -> Option<CameraBlendTransition<T>> {
        self.blend
    }

    /// Moves the displayed shot and the frozen blend origin into a new coordinate basis.
    pub fn rebase(&mut self, mut translate: impl FnMut(T) -> T) {
        self.current = self.current.map(&mut translate);
        if let Some(blend) = &mut self.blend {
            blend.from = translate(blend.from);
        }
    }

    pub(crate) fn set_shot_origin(&mut self, destination: ShotOrigin, fallback: ShotOrigin) {
        self.shot_origin = Some(destination);
        if self.blend.is_some() && self.blend_origins.is_empty() {
            self.blend_origins.push((fallback, 1.0));
        }
    }

    pub(crate) fn rebase_shots(
        &mut self,
        fallback: EntityOrigin,
        poses: &WorldOriginRebasePoses3d,
        shift: Vec3,
        endpoint: Option<Vec3>,
        mut translate: impl FnMut(T, &dyn Fn(Vec3) -> Vec3) -> T,
    ) -> Option<Vec3> {
        let to = self
            .shot_origin
            .as_mut()
            .map_or(RebasedShotOrigin::Entity(fallback), |origin| {
                origin.rebase(poses, shift)
            });
        if let Some(blend) = &mut self.blend {
            let origins: Vec<_> = self
                .blend_origins
                .iter_mut()
                .map(|(origin, weight)| (origin.rebase(poses, shift), *weight))
                .collect();
            let from = |point: Vec3| {
                if origins.is_empty() {
                    return fallback.translate(point, poses, shift).as_dvec3();
                }
                origins
                    .iter()
                    .fold(Vec3::ZERO.as_dvec3(), |sum, (origin, weight)| {
                        sum + origin.translate(point, poses, shift).as_dvec3() * *weight
                    })
            };
            blend.from = translate(blend.from, &|point| from(point).as_vec3());
            let weight = f64::from(blend.weight());
            self.current = self.current.map(|shot| {
                translate(shot, &|point| {
                    from(point)
                        .lerp(to.translate(point, poses, shift).as_dvec3(), weight)
                        .as_vec3()
                })
            });
        } else {
            self.current = self
                .current
                .map(|shot| translate(shot, &|point| to.translate(point, poses, shift)));
        }
        endpoint.map(|point| to.translate(point, poses, shift))
    }

    pub(crate) fn constrain(&mut self, apply: impl FnOnce(T) -> T) {
        self.current = self.current.map(apply);
    }
    pub fn progress(&self) -> f32 {
        self.blend
            .as_ref()
            .map_or(1.0, |blend| (blend.elapsed / blend.duration) as f32)
    }

    pub fn queue_cut(&mut self, entity: Entity, seconds: f32) {
        self.timeline = Some((entity, Some(seconds)));
    }

    pub fn clear_timeline_override(&mut self) {
        self.timeline = None;
    }

    pub(crate) fn has_pending_cut(&self) -> bool {
        self.timeline
            .is_some_and(|(_, duration)| duration.is_some())
    }

    pub fn timeline_shot<C>(
        &mut self,
        read: impl FnOnce(Entity) -> Option<C>,
    ) -> Option<(C, Option<f32>)> {
        let (entity, duration) = self.timeline?;
        let shot = read(entity);
        self.timeline = shot.as_ref().map(|_| (entity, None));
        shot.map(|shot| (shot, duration))
    }

    /// Begins a transition and reports whether this frame presents its origin.
    pub fn retarget(
        &mut self,
        target: Option<Entity>,
        fallback: T,
        duration: f32,
        easing: Easing,
        cut: bool,
    ) -> bool {
        if self.active == target && !cut {
            return false;
        }
        // A new transition owns the displayed shot, including its origin contributions if it
        // interrupted an earlier blend. Keep those contributions independent of entity lifetime.
        let weight = self
            .blend
            .as_ref()
            .map_or(1.0, CameraBlendTransition::weight);
        if weight == 1.0 {
            self.blend_origins.clear();
        } else {
            for (_, share) in &mut self.blend_origins {
                *share *= 1.0 - f64::from(weight);
            }
        }
        if weight > 0.0
            && let Some(origin) = &self.shot_origin
        {
            if let Some((_, share)) = self
                .blend_origins
                .iter_mut()
                .find(|(source, _)| source == origin)
            {
                *share += f64::from(weight);
            } else {
                self.blend_origins.push((origin.clone(), f64::from(weight)));
            }
        }
        self.active = target;
        {
            self.directed = false;
            self.transition_generation = self.transition_generation.wrapping_add(1);
        }
        self.blend = self
            .current
            .or(cut.then_some(fallback))
            .filter(|_| duration.is_finite() && duration > 0.0)
            .map(|from| CameraBlendTransition {
                from,
                duration: f64::from(duration),
                elapsed: 0.0,
                easing,
            });
        if self.blend.is_none() {
            self.blend_origins.clear();
        }
        true
    }

    pub fn advance(&mut self, delta: f64, to: T, mix: impl FnOnce(T, T, f32) -> T) -> T {
        let before = self.blend.map(|blend| blend.elapsed);
        let current = self.sample(delta, to, mix);
        if before != self.blend.map(|blend| blend.elapsed) {
            self.directed = false;
        }
        current
    }

    pub(crate) fn mark_directed(&mut self) {
        self.directed = true;
    }

    pub(crate) fn is_directed_blend(&self) -> bool {
        self.directed && self.blend.is_some()
    }

    pub(crate) const fn transition_generation(&self) -> u64 {
        self.transition_generation
    }

    pub(crate) fn end_manual_transition(&mut self) {
        if !self.directed {
            self.blend = None;
            self.blend_origins.clear();
        }
    }

    pub(crate) fn sample(&mut self, delta: f64, to: T, mix: impl FnOnce(T, T, f32) -> T) -> T {
        let current = if let Some(blend) = &mut self.blend {
            blend.elapsed += crate::elapsed_step(delta);
            if blend.elapsed >= blend.duration {
                self.blend = None;
                self.blend_origins.clear();
                to
            } else {
                // Bound easing so lens parameters stay inside their authored range.
                let weight = blend.weight();
                if weight == 0.0 {
                    blend.from
                } else {
                    mix(blend.from, to, weight)
                }
            }
        } else {
            to
        };
        self.current = Some(current);
        current
    }
}

type IndexEntry = ((crate::ShotKind, u32), Reverse<i32>, u64, Entity);
/// Eligible shots ordered by channel, then by priority and the entity tie-breaker.
#[derive(Default, Resource)]
pub(crate) struct ShotIndex(Vec<IndexEntry>);

impl ShotIndex {
    pub(crate) fn rebuild(
        &mut self,
        shots: impl Iterator<Item = ((crate::ShotKind, u32), i32, Entity)>,
    ) {
        self.0.clear();
        self.0.extend(shots.map(|(channel, priority, entity)| {
            (channel, Reverse(priority), entity.to_bits(), entity)
        }));
        self.0.sort_unstable();
    }

    pub(crate) fn channel(
        &self,
        channel: (crate::ShotKind, u32),
    ) -> impl Iterator<Item = Entity> + '_ {
        let start = self.0.partition_point(|shot| shot.0 < channel);
        self.0[start..]
            .iter()
            .take_while(move |shot| shot.0 == channel)
            .map(|shot| shot.3)
    }
}

#[test]
fn malformed_steps_neither_rewind_nor_poison_a_live_blend() {
    let mut state = CameraBlendState::default();
    assert!(state.retarget(None, 0.0, 1.0, Easing::Linear, true));
    let mix = |_: f32, _: f32, w| w;
    assert_eq!(state.advance(0.25, 1., mix), 0.25);
    for delta in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1., 0.] {
        assert_eq!(state.advance(delta, 1., mix), 0.25);
        assert_eq!(state.progress(), 0.25);
    }
    assert_eq!(state.advance(f64::MAX, 1., mix), 1.);
    assert!(state.transition().is_none());
}
