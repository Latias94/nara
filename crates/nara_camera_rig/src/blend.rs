use std::cmp::Reverse;

use nara_ecs::{Entity, Resource};
use nara_scene::Easing;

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
#[derive(Debug)]
pub struct CameraBlendState<T> {
    active: Option<Entity>,
    current: Option<T>,
    blend: Option<CameraBlendTransition<T>>,
    timeline: Option<(Entity, Option<f32>)>,
    #[cfg(feature = "3d")]
    directed: bool,
}

/// Snapshot of an in-flight blend. Times are measured in seconds.
#[derive(Clone, Copy, Debug)]
pub struct CameraBlendTransition<T> {
    pub from: T,
    pub duration: f64,
    pub elapsed: f64,
    pub easing: Easing,
}

impl<T> Default for CameraBlendState<T> {
    fn default() -> Self {
        Self {
            active: None,
            current: None,
            blend: None,
            timeline: None,
            #[cfg(feature = "3d")]
            directed: false,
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
        self.active = target;
        #[cfg(feature = "3d")]
        {
            self.directed = false;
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
        true
    }

    pub fn advance(&mut self, delta: f64, to: T, mix: impl FnOnce(T, T, f32) -> T) -> T
    where
        T: PartialEq,
    {
        #[cfg(feature = "3d")]
        let before = (self.current, self.progress());
        let current = self.sample(delta, to, mix);
        #[cfg(feature = "3d")]
        if before != (self.current, self.progress()) {
            self.directed = false;
        }
        current
    }

    #[cfg(feature = "3d")]
    pub(crate) fn mark_directed(&mut self) {
        self.directed = true;
    }

    #[cfg(feature = "3d")]
    pub(crate) fn is_directed_blend(&self) -> bool {
        self.directed && self.blend.is_some()
    }

    #[cfg(feature = "3d")]
    pub(crate) fn end_manual_transition(&mut self) {
        if !self.directed {
            self.blend = None;
        }
    }

    pub(crate) fn sample(&mut self, delta: f64, to: T, mix: impl FnOnce(T, T, f32) -> T) -> T {
        let current = if let Some(blend) = &mut self.blend {
            blend.elapsed += delta;
            if blend.elapsed >= blend.duration {
                self.blend = None;
                to
            } else {
                // Bound easing so lens parameters stay inside their authored range.
                let weight = blend
                    .easing
                    .sample((blend.elapsed / blend.duration) as f32)
                    .clamp(0.0, 1.0);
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

/// Eligible shots ordered by channel, then by priority and the entity tie-breaker.
#[derive(Default, Resource)]
pub(crate) struct ShotIndex(Vec<(u32, Reverse<i32>, u64, Entity)>);

impl ShotIndex {
    pub(crate) fn rebuild(&mut self, shots: impl Iterator<Item = (u32, i32, Entity)>) {
        self.0.clear();
        self.0.extend(shots.map(|(channel, priority, entity)| {
            (channel, Reverse(priority), entity.to_bits(), entity)
        }));
        self.0.sort_unstable();
    }

    pub(crate) fn channel(&self, channel: u32) -> impl Iterator<Item = Entity> + '_ {
        let start = self.0.partition_point(|shot| shot.0 < channel);
        self.0[start..]
            .iter()
            .take_while(move |shot| shot.0 == channel)
            .map(|shot| shot.3)
    }
}
