use std::{
    collections::BTreeSet,
    ops::{Add, Mul, Sub},
};

use nara_ecs::Entity;
use nara_reflect::SchemaValue;

/// How a physics area contributes to one property. Evaluate areas from highest to lowest
/// priority, with ascending entity UUID breaking ties. Areas without a UUID follow in entity order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, SchemaValue)]
pub enum PhysicsAreaOverrideMode {
    /// Add to the property's base and any other combined contributions.
    #[default]
    #[schema(discriminant = 0)]
    Combine,
    /// Supply the base in place of the authored value if no higher-priority area replaced it.
    /// Continue evaluating lower-priority areas for this property.
    #[schema(discriminant = 1)]
    Replace,
    /// Replace the base as in `Replace`, then discard all lower-priority contributions to
    /// this property. Contributions from higher-priority areas still apply.
    #[schema(discriminant = 2)]
    ReplaceAndStop,
}

/// Resolves a single property from contributions submitted in descending priority order.
pub struct AreaProperty<T> {
    base: Option<T>,
    combined: Option<T>,
    stopped: bool,
}

impl<T> Default for AreaProperty<T> {
    fn default() -> Self {
        Self {
            base: None,
            combined: None,
            stopped: false,
        }
    }
}

impl<T: Add<Output = T> + Copy> AreaProperty<T> {
    /// Whether a lower-priority value can still affect the result.
    pub fn accepts(&self, mode: PhysicsAreaOverrideMode) -> bool {
        !self.stopped && (mode != PhysicsAreaOverrideMode::Replace || self.base.is_none())
    }

    pub fn contribute(&mut self, mode: PhysicsAreaOverrideMode, value: T) {
        use PhysicsAreaOverrideMode::{Combine, Replace, ReplaceAndStop};

        if self.stopped {
            return;
        }
        match mode {
            Combine => self.combined = Some(self.combined.map_or(value, |sum| sum + value)),
            Replace | ReplaceAndStop => {
                self.base.get_or_insert(value);
                self.stopped = mode == ReplaceAndStop;
            }
        }
    }

    /// Returns the effective value when at least one area supplied this property.
    pub fn resolve(self, authored: T) -> Option<T> {
        match (self.base, self.combined) {
            (base, Some(sum)) => Some(base.unwrap_or(authored) + sum),
            (base, None) => base,
        }
    }
}

/// The last sampled area/body intersections, used to publish ordered transitions.
#[derive(Clone, Default)]
pub struct AreaOverlaps(BTreeSet<(Entity, Entity)>);

impl AreaOverlaps {
    pub fn pairs(&self) -> impl Iterator<Item = (Entity, Entity)> + '_ {
        self.0.iter().copied()
    }

    pub fn update<K: Ord>(
        &mut self,
        next: BTreeSet<(Entity, Entity)>,
        order: impl Fn(Entity, Entity) -> K,
        mut transition: impl FnMut(Entity, Entity, bool),
    ) {
        let mut changed: Vec<_> = self.0.symmetric_difference(&next).copied().collect();
        changed.sort_by_key(|&(area, body)| order(area, body));
        for (area, body) in changed {
            transition(area, body, next.contains(&(area, body)));
        }
        self.0 = next;
    }
}

/// Vertical fraction of a nonempty world-space AABB below a horizontal fluid surface.
pub fn submerged_fraction(bottom: f32, top: f32, surface: f32) -> f64 {
    if surface <= bottom {
        0.0
    } else if surface >= top {
        1.0
    } else {
        (f64::from(surface) - f64::from(bottom)) / (f64::from(top) - f64::from(bottom))
    }
}

/// Evaluates radial gravity at the center-of-mass distance from the area's gravity source.
pub fn point_acceleration(
    strength: f32,
    unit_distance: f32,
    min_distance: f32,
    distance: f64,
) -> f64 {
    let strength = f64::from(strength);
    if unit_distance == 0.0 {
        strength
    } else {
        let ratio = f64::from(unit_distance) / distance.max(f64::from(min_distance));
        strength * ratio * ratio
    }
}

/// Additive fluid effects accumulated from all overlapping areas using the submerged fraction.
#[derive(Default)]
pub struct FluidEffects {
    density: f64,
    linear_drag: f64,
    angular_drag: f64,
}

impl FluidEffects {
    pub fn contribute(&mut self, fraction: f64, density: f32, linear_drag: f32, angular_drag: f32) {
        self.density += f64::from(density) * fraction;
        self.linear_drag += f64::from(linear_drag) * fraction;
        self.angular_drag += f64::from(angular_drag) * fraction;
    }

    pub fn apply_buoyancy<V>(&self, force: V, gravity: V, volume: impl FnOnce() -> f64) -> V
    where
        V: Sub<Output = V> + Mul<f64, Output = V>,
    {
        if self.density > 0.0 {
            force - gravity * (volume() * self.density)
        } else {
            force
        }
    }

    pub fn resolve_damping(
        &self,
        linear: AreaProperty<f64>,
        angular: AreaProperty<f64>,
        authored: [f32; 2],
    ) -> [f32; 2] {
        [
            damping(linear, authored[0], self.linear_drag),
            damping(angular, authored[1], self.angular_drag),
        ]
    }
}

fn damping(property: AreaProperty<f64>, authored: f32, drag: f64) -> f32 {
    match property.resolve(f64::from(authored)) {
        None if drag == 0.0 => authored,
        effective => (effective.unwrap_or(f64::from(authored)) + drag) as f32,
    }
}
