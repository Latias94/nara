use super::*;

/// Optional automatic traversal of small steps.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlatformerAutostep {
    /// Maximum step height in scene units, greater than zero.
    pub max_height: f32,
    /// Minimum clear width on top of the step, in scene units.
    pub min_width: f32,
    /// Allow stepping onto dynamic bodies.
    pub include_dynamic_bodies: bool,
}

/// Movement configuration for a [`PlatformerCharacter`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlatformerConfig {
    /// World-space up direction. The constructor normalizes this vector.
    pub up: Vec2,
    /// Separation from obstacles in scene units, greater than zero.
    pub margin: f32,
    /// Maximum climb angle measured from up to the surface normal, in radians.
    pub max_slope_climb_angle: f32,
    /// Slope angle at which descending starts to slide along the surface, in radians.
    pub min_slope_slide_angle: f32,
    /// Maximum downward snap distance in scene units when moving from support.
    pub snap_to_ground: Option<f32>,
    /// Automatic step traversal, disabled by default.
    pub autostep: Option<PlatformerAutostep>,
}

impl Default for PlatformerConfig {
    fn default() -> Self {
        Self::for_pixels_per_meter(1.0)
    }
}

impl PlatformerConfig {
    pub(crate) fn validate_distances(self, unit: f32) -> Result<(), PhysicsError2d> {
        let valid = |d: f32| nonnegative_finite(d) && (d * d).is_finite();
        if !positive_finite(self.margin) {
            return Err(PhysicsError2d::InvalidMargin);
        }
        if !valid(self.margin + NORMAL_NUDGE * unit)
            || !valid(nara_physics::GROUND_PREDICTION * unit)
            || self
                .snap_to_ground
                .is_some_and(|d| !valid(d) || !valid(d + self.margin))
            || self.autostep.is_some_and(|s| {
                !positive_finite(s.max_height)
                    || !nonnegative_finite(s.min_width)
                    || !valid(s.max_height + self.margin)
                    || !valid(s.min_width + self.margin)
            })
        {
            return Err(PhysicsError2d::InvalidCharacterDistance);
        }
        Ok(())
    }

    // Posture probes have zero target separation, but still need the same front-face
    // tolerance as movement and support probes for this controller.
    pub(crate) fn one_way_epsilon(self, length_unit: f32) -> f32 {
        self.margin.min(ONE_WAY_EPSILON * length_unit)
    }

    /// Expresses the default 1 cm separation margin in scene units. Angles are unchanged.
    #[must_use]
    pub const fn for_pixels_per_meter(pixels_per_meter: f32) -> Self {
        Self {
            up: Vec2::Y,
            margin: 0.01 * pixels_per_meter,
            max_slope_climb_angle: FRAC_PI_4,
            min_slope_slide_angle: FRAC_PI_4,
            snap_to_ground: None,
            autostep: None,
        }
    }
}

/// A reusable shape and configuration for sweeps with slope, step, and ground handling.
///
/// The caller owns the character's pose, gravity, and velocity. Use a shape overlap query to
/// check placement when starting inside geometry is possible.
#[derive(Component, Clone, Debug)]
pub struct PlatformerCharacter {
    pub(crate) inner: PlatformerCharacterInner,
    pub(crate) config: PlatformerConfig,
}

impl PartialEq for PlatformerCharacter {
    fn eq(&self, other: &Self) -> bool {
        self.config == other.config && self.inner.shape.source == other.inner.shape.source
    }
}

impl PlatformerCharacter {
    /// Validated shape and sweep parameters from which the native controller was built.
    pub fn definition(&self) -> (&Collider2d, PlatformerConfig) {
        (&self.inner.shape.source, self.config)
    }

    pub(crate) const fn config(&self) -> PlatformerConfig {
        self.config
    }

    /// Validates the character shape and settings. Slope angles are in `[0, π/2]`.
    pub fn new(source: Collider2d, mut config: PlatformerConfig) -> Result<Self, PhysicsError2d> {
        if !positive_finite(config.margin) {
            return Err(PhysicsError2d::InvalidMargin);
        }
        config.up = crate::character::normalized_direction(config.up)
            .ok_or(PhysicsError2d::InvalidCharacterUp)?;
        if !(0.0..=FRAC_PI_2).contains(&config.max_slope_climb_angle)
            || !(0.0..=FRAC_PI_2).contains(&config.min_slope_slide_angle)
        {
            return Err(PhysicsError2d::InvalidSlopeAngle);
        }
        if config
            .snap_to_ground
            .is_some_and(|distance| !nonnegative_finite(distance))
            || config.autostep.is_some_and(|step| {
                !positive_finite(step.max_height) || !nonnegative_finite(step.min_width)
            })
        {
            return Err(PhysicsError2d::InvalidCharacterDistance);
        }
        let inner = PlatformerCharacterInner::new(source)?;
        Ok(Self { inner, config })
    }
}

/// The outcome of a platformer movement query.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PlatformerMovement {
    /// World displacement in scene units. Apply once to the authored pose.
    pub translation: Vec2,
    /// The character is supported at the returned position.
    pub grounded: bool,
    /// A contact during movement had a downward-facing normal.
    pub hit_ceiling: bool,
    /// Normal of the first wall or unclimbable slope hit during movement.
    pub wall_normal: Option<Vec2>,
    /// Angle of the supporting surface, in radians from the configured up direction.
    pub slope_angle: Option<f32>,
    /// Counts solid movement contacts and one-way landings. Repeated hits may occur.
    pub collision_count: u32,
}

impl PhysicsWorld2d {
    /// Sweeps a platformer against the latest committed colliders.
    pub fn move_platformer(
        &self,
        character: &PlatformerCharacter,
        pose: PhysicsPose2d,
        displacement: Vec2,
        delta: Duration,
        filter: PhysicsQueryFilter2d,
    ) -> Result<PlatformerMovement, PhysicsError2d> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => {
                world.move_platformer(character, pose, displacement, delta, filter)
            }
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => world
                .move_platformer(character, pose, displacement, delta, filter.into(), None)
                .map(|(movement, _, _)| movement),
        }
    }

    /// Sweeps and queues bounded central impulses on dynamic obstacles for the next physics step.
    pub fn move_platformer_and_push(
        &mut self,
        character: &PlatformerCharacter,
        pose: PhysicsPose2d,
        displacement: Vec2,
        delta: Duration,
        filter: PhysicsQueryFilter2d,
        push: crate::CharacterPush,
    ) -> Result<PlatformerMovement, PhysicsError2d> {
        let mut filter = crate::query::QueryPolicy::from(filter);
        filter.push = push.push_dynamic_bodies.then_some(push);
        self.sweep_platformer_with_pass(character, pose, displacement, delta, filter, None)
    }

    /// Sweeps a platformer with optional drop-through state and records its executed path.
    pub fn move_platformer_with_pass(
        &mut self,
        character: &PlatformerCharacter,
        pose: PhysicsPose2d,
        displacement: Vec2,
        delta: Duration,
        filter: PhysicsQueryFilter2d,
        pass: Option<&OneWayPassThrough2d>,
    ) -> Result<PlatformerMovement, PhysicsError2d> {
        self.sweep_platformer_with_pass(character, pose, displacement, delta, filter.into(), pass)
    }

    pub(crate) fn sweep_platformer_with_pass(
        &mut self,
        character: &PlatformerCharacter,
        pose: PhysicsPose2d,
        displacement: Vec2,
        delta: Duration,
        filter: crate::query::QueryPolicy,
        pass: Option<&OneWayPassThrough2d>,
    ) -> Result<PlatformerMovement, PhysicsError2d> {
        match &mut self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => {
                world.sweep_platformer_with_pass(character, pose, displacement, delta, filter, pass)
            }
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => {
                world.sweep_platformer_with_pass(character, pose, displacement, delta, filter, pass)
            }
        }
    }

    pub(crate) fn posture_blocked_collider(
        &self,
        collider: &Collider2d,
        origin: PhysicsPose2d,
        travel: Vec2,
        config: PlatformerConfig,
        filter: crate::query::QueryPolicy,
        pass: Option<&OneWayPassThrough2d>,
    ) -> Result<bool, PhysicsError2d> {
        match &self.inner {
            #[cfg(feature = "rapier")]
            WorldInner2d::Rapier(world) => {
                let shape = collider.native_shape()?;
                let pose = validate_sweep(&shape, origin, travel)?;
                Ok(world.posture_blocked(
                    &shape,
                    &pose,
                    native_vector(travel),
                    config,
                    filter,
                    pass,
                ))
            }
            #[cfg(feature = "baryx")]
            WorldInner2d::Baryx(world) => {
                world.posture_blocked(collider, origin, travel, config, filter, pass)
            }
        }
    }
}
