use nara_ecs::Entity;
use nara_scene::Easing;
/// A transition starts from an owned snapshot, independent of the outgoing entity's lifetime.
#[derive(Debug)]
pub struct CameraBlendState<T> {
    active: Option<Entity>,
    current: Option<T>,
    blend: Option<Blend<T>>,
    timeline: Option<(Entity, Option<f32>)>,
}

#[derive(Debug)]
struct Blend<T> {
    from: T,
    duration: f64,
    elapsed: f64,
    easing: Easing,
}

impl<T> Default for CameraBlendState<T> {
    fn default() -> Self {
        Self {
            active: None,
            current: None,
            blend: None,
            timeline: None,
        }
    }
}

impl<T: Copy> CameraBlendState<T> {
    pub const fn active(&self) -> Option<Entity> {
        self.active
    }

    #[cfg(feature = "3d")]
    pub const fn current(&self) -> Option<T> {
        self.current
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
        self.blend = self
            .current
            .or(cut.then_some(fallback))
            .filter(|_| duration.is_finite() && duration > 0.0)
            .map(|from| Blend {
                from,
                duration: f64::from(duration),
                elapsed: 0.0,
                easing,
            });
        true
    }

    pub fn advance(&mut self, delta: f64, to: T, mix: impl FnOnce(T, T, f32) -> T) -> T {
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
