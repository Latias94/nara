use nara_ecs::Component;
use nara_reflect::Schema;

/// Dimensionless, finite, nonnegative coefficients for an entity's collider.
#[derive(Component, Clone, Copy, Debug, PartialEq, Schema)]
#[schema(
    id = "nara.PhysicsMaterial",
    version = 1,
    group = "Physics",
    default,
    authoring_initial
)]
#[component(summary_tick)]
pub struct PhysicsMaterial {
    /// Resistance to sliding.
    #[schema(range(min_inclusive = 0.0))]
    pub friction: f32,
    /// Resilience on impact. A value of zero is inelastic.
    #[schema(range(min_inclusive = 0.0))]
    pub restitution: f32,
}

impl Default for PhysicsMaterial {
    fn default() -> Self {
        Self::new(0.5, 0.0)
    }
}

impl PhysicsMaterial {
    #[must_use]
    pub const fn new(friction: f32, restitution: f32) -> Self {
        Self {
            friction,
            restitution,
        }
    }

    #[must_use]
    pub fn is_valid(self) -> bool {
        [self.friction, self.restitution]
            .into_iter()
            .all(|v| v.is_finite() && v >= 0.0)
    }
}
