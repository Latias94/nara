use nara_core::Vec3;
use nara_ecs::{Component, Entity, Resource, bevy_ecs::entity::EntityHashMap};

use super::Transform;

/// Marks a 3D listener. Audio uses the lowest entity ID with a valid world pose.
/// The listener's transformed local `+X` axis defines the right channel.
#[derive(Component, Clone, Copy, Debug, Default)]
#[cfg_attr(
    feature = "schema",
    derive(nara_reflect::Schema),
    schema(
        crate = "nara_reflect",
        id = "nara.AudioListener3d",
        version = 1,
        alias = "Audio Listener 3D"
    )
)]
#[require(Transform)]
pub struct AudioListener3d;

/// Listener-only presentation poses supplied without changing canonical spatial state.
#[derive(Default, Resource)]
pub struct AudioListenerPoses3d {
    poses: EntityHashMap<super::GlobalTransform>,
}

impl AudioListenerPoses3d {
    pub fn clear(&mut self) {
        self.poses.clear();
    }

    pub fn insert(&mut self, entity: Entity, pose: super::GlobalTransform) {
        if pose.affine().is_finite() {
            self.poses.insert(entity, pose);
        }
    }

    #[must_use]
    pub fn resolve(
        &self,
        entity: Entity,
        canonical: &super::GlobalTransform,
    ) -> super::GlobalTransform {
        self.poses.get(&entity).copied().unwrap_or(*canonical)
    }
}

/// Spatial attenuation for an audio player. Sound is silent without valid world poses and
/// attenuates linearly from full gain at `min_distance` to silence at `max_distance`.
#[derive(Component, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(
    feature = "schema",
    derive(nara_reflect::Schema),
    schema(
        crate = "nara_reflect",
        id = "nara.SpatialAudio3d",
        validate = Self::validate,
        version = 1,
        default,
        authoring_initial,
        alias = "Spatial Audio 3D"
    )
)]
#[require(Transform)]
pub struct SpatialAudio3d {
    #[cfg_attr(feature = "schema", schema(range(min_inclusive = 0.0)))]
    pub min_distance: f32,
    #[cfg_attr(feature = "schema", schema(range(min_exclusive = 0.0)))]
    pub max_distance: f32,
    /// Scales the radial velocities used for Doppler. Zero preserves the player's base pitch.
    #[cfg_attr(feature = "schema", schema(range(min_inclusive = 0.0)))]
    pub doppler_factor: f32,
}

#[cfg(feature = "schema")]
impl SpatialAudio3d {
    fn validate(&self) -> Result<(), nara_reflect::ComponentCodecError> {
        if self.max_distance <= self.min_distance {
            return Err(nara_reflect::ComponentCodecError::invalid_field(
                "max_distance",
                "a distance greater than min_distance",
            ));
        }
        Ok(())
    }
}

impl Default for SpatialAudio3d {
    fn default() -> Self {
        Self {
            min_distance: 1.0,
            max_distance: 10.0,
            doppler_factor: 0.0,
        }
    }
}

/// Spherical reverb send centered at the entity's propagated world position.
///
/// A zone contributes according to the nearer of the active listener and spatial emitter.
/// The highest priority with a positive contribution takes precedence. At equal priority,
/// each return uses its strongest zone, and combined send gain is capped at one.
/// Each voice feeds its sends before bus inserts, with gain from its bus and ancestor buses.
/// Voices sharing a bus can therefore feed different reverb zones independently.
#[derive(Component, Clone, Debug, PartialEq)]
#[cfg_attr(
    feature = "schema",
    derive(nara_reflect::Schema),
    schema(
        crate = "nara_reflect",
        id = "nara.AudioReverbZone3d",
        version = 1,
        default,
        authoring_initial,
        group = "Audio",
        alias = "Audio Reverb Zone 3D",
        validate = Self::validate_schema
    )
)]
#[require(Transform)]
pub struct AudioReverbZone3d {
    /// Name of a configured mixer reverb return. An empty or unconfigured name is silent.
    pub send_track: String,
    /// Radius with full wet gain, in world units.
    #[cfg_attr(feature = "schema", schema(range(min_inclusive = 0.0)))]
    pub inner_radius: f32,
    /// Radius where the smooth falloff reaches zero, in world units.
    #[cfg_attr(feature = "schema", schema(range(min_exclusive = 0.0)))]
    pub outer_radius: f32,
    /// Linear send gain inside the inner radius.
    #[cfg_attr(
        feature = "schema",
        schema(range(min_inclusive = 0.0, max_inclusive = 1.0))
    )]
    pub wet_level: f32,
    pub priority: i32,
    pub enabled: bool,
}

impl Default for AudioReverbZone3d {
    fn default() -> Self {
        Self {
            send_track: String::new(),
            inner_radius: 1.0,
            outer_radius: 10.0,
            wet_level: 0.5,
            priority: 0,
            enabled: true,
        }
    }
}

#[cfg(feature = "schema")]
impl AudioReverbZone3d {
    fn validate_schema(&self) -> Result<(), nara_reflect::ComponentCodecError> {
        if self.outer_radius <= self.inner_radius {
            return Err(nara_reflect::ComponentCodecError::invalid_field(
                "outer_radius",
                "a radius greater than inner_radius",
            ));
        }
        Ok(())
    }
}

/// Explicit listener or emitter velocity in world units per second. An absent velocity is zero.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq)]
#[cfg_attr(
    feature = "schema",
    derive(nara_reflect::Schema),
    schema(
        crate = "nara_reflect",
        id = "nara.AudioVelocity3d",
        version = 1,
        transparent,
        default,
        authoring_initial,
        group = "Audio",
        alias = "Audio Velocity 3D"
    )
)]
pub struct AudioVelocity3d(pub Vec3);

/// Global Doppler settings. Speed is in world units per second, and pitch limits bound the
/// Doppler multiplier before it is applied to the player's pitch. Use finite, positive values
/// and ordered pitch limits. Invalid settings fall back to the defaults.
#[derive(Resource, Clone, Copy, Debug, PartialEq)]
pub struct AudioDopplerSettings {
    pub speed_of_sound: f32,
    pub min_pitch_ratio: f32,
    pub max_pitch_ratio: f32,
}

impl Default for AudioDopplerSettings {
    fn default() -> Self {
        Self {
            speed_of_sound: 343.0,
            min_pitch_ratio: 0.5,
            max_pitch_ratio: 2.0,
        }
    }
}

#[cfg(test)]
mod tests {
    use nara_ecs::World;

    use super::*;

    #[test]
    fn listener_and_emitter_spawn_with_default_transforms() {
        let mut world = World::new();
        let listener = world.spawn(AudioListener3d).id();
        let emitter = world.spawn(SpatialAudio3d::default()).id();
        for entity in [listener, emitter] {
            assert_eq!(world.get::<Transform>(entity), Some(&Transform::default()));
        }
    }
}
