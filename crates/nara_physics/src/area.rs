use std::{collections::BTreeSet, ops::Add};

use nara_ecs::{
    Entity,
    bevy_ecs::{self, message::Message},
};
use nara_reflect::SchemaValue;

/// How a physics area contributes to one property. Evaluate areas from highest to lowest
/// priority, with ascending Bevy entity order breaking ties.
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

macro_rules! area_event {
    ($name:ident, $dimension:literal) => {
        #[doc = concat!("A dynamic body entered or left an enabled ", $dimension, " physics area.")]
        /// Transitions at each fixed-step boundary are ordered by area and body entity. Exit
        /// events can refer to entities that have already been despawned.
        #[derive(Message, Clone, Copy, Debug, PartialEq, Eq)]
        pub enum $name {
            Entered { area: Entity, body: Entity },
            Exited { area: Entity, body: Entity },
        }
    };
}

area_event!(PhysicsAreaEvent2d, "2D");
area_event!(PhysicsAreaEvent3d, "3D");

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
#[derive(Default)]
pub struct AreaOverlaps(BTreeSet<(Entity, Entity)>);

impl AreaOverlaps {
    pub fn update(
        &mut self,
        next: BTreeSet<(Entity, Entity)>,
        mut transition: impl FnMut(Entity, Entity, bool),
    ) {
        for &(area, body) in self.0.symmetric_difference(&next) {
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
