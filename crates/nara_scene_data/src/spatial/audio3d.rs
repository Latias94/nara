use bevy_ecs::component::Component;

/// Marks a 3D listener. Audio uses the lowest entity ID with a valid world pose.
/// The listener's transformed local `+X` axis defines the right channel.
#[derive(Component, Clone, Copy, Debug, Default)]
#[cfg_attr(
    any(feature = "authoring", feature = "cooked"),
    derive(nara_reflect::Schema),
    schema(
        crate = "nara_reflect",
        id = "nara.AudioListener3d",
        version = 1,
        alias = "Audio Listener 3D"
    )
)]
pub struct AudioListener3d;

/// Spatial attenuation for an audio player. Sound is silent without valid world poses and
/// attenuates linearly from full gain at `min_distance` to silence at `max_distance`.
#[derive(Component, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(
    any(feature = "authoring", feature = "cooked"),
    derive(nara_reflect::Schema),
    schema(
        crate = "nara_reflect",
        id = "nara.SpatialAudio3d",
        version = 1,
        default,
        alias = "Spatial Audio 3D"
    )
)]
pub struct SpatialAudio3d {
    #[cfg_attr(
        any(feature = "authoring", feature = "cooked"),
        schema(range(min_inclusive = 0.0))
    )]
    pub min_distance: f32,
    #[cfg_attr(
        any(feature = "authoring", feature = "cooked"),
        schema(range(min_exclusive = 0.0))
    )]
    pub max_distance: f32,
}

impl Default for SpatialAudio3d {
    fn default() -> Self {
        Self {
            min_distance: 1.0,
            max_distance: 10.0,
        }
    }
}
