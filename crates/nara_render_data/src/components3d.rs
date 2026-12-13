use nara_asset::{
    AssetSlot,
    model::{Material3dAsset, MeshAsset},
};
use nara_core::{Color, InputSeatId, Vec3, Vec4};
use nara_ecs::Component;
use nara_reflect::{ComponentCodecError, Schema, SchemaValue};
use nara_scene::spatial::Transform3d;

/// Four application-defined values available to this mesh instance's material vertex hook.
#[derive(Debug, Default, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.MaterialInstanceData3d",
    version = 1,
    group = "Rendering",
    transparent,
    default,
    authoring_initial
)]
pub struct MaterialInstanceData3d(pub Vec4);

/// Excludes an entity from shadow-map rendering.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Component, Schema)]
#[schema(
    id = "nara.NotShadowCaster",
    version = 1,
    group = "Lighting",
    authoring_initial
)]
pub struct NotShadowCaster;

/// Excludes an entity from receiving shadows.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Component, Schema)]
#[schema(
    id = "nara.NotShadowReceiver",
    version = 1,
    group = "Lighting",
    authoring_initial
)]
pub struct NotShadowReceiver;

/// Includes a mesh or model subtree in the 3D selection mask.
#[derive(Debug, Clone, Copy, Default, PartialEq, Component, Schema)]
#[schema(
    id = "nara.Outline3d",
    version = 1,
    group = "Rendering",
    default,
    authoring_initial
)]
pub struct Outline3d {
    pub occluded: bool,
    /// Overrides the selection outline color for this mesh or model subtree.
    #[schema(default)]
    pub color: Option<Color>,
}

impl Outline3d {
    /// Premultiplied RGBA mask published by the 3D renderer. Alpha stores coverage × opacity.
    pub const MASK_LABEL: &'static str = "3d.outline_mask";
    pub const VISIBLE: Self = Self {
        occluded: false,
        color: None,
    };
    pub const OCCLUDED: Self = Self {
        occluded: true,
        color: None,
    };

    #[must_use]
    pub const fn with_color(mut self, color: Color) -> Self {
        self.color = Some(color);
        self
    }
}

/// Linear sky and ground colors for a camera, with world `+Y` up.
#[derive(Debug, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.ProceduralSky",
    version = 1,
    group = "Lighting",
    default,
    authoring_initial
)]
pub struct ProceduralSky {
    pub zenith: Color,
    pub horizon: Color,
    pub ground: Color,
}

impl Default for ProceduralSky {
    fn default() -> Self {
        let source = nara_scene::components::SkyboxSource::default();
        Self {
            zenith: source.zenith,
            horizon: source.horizon,
            ground: source.ground,
        }
    }
}

impl ProceduralSky {
    #[must_use]
    pub const fn black() -> Self {
        Self {
            zenith: Color::BLACK,
            horizon: Color::BLACK,
            ground: Color::BLACK,
        }
    }
}

/// Screen-space occlusion for the 3D camera on this entity.
#[derive(Component, Clone, Copy, Debug, PartialEq, Schema)]
#[schema(
    id = "nara.GtaoSettings",
    version = 1,
    group = "Lighting",
    default,
    authoring_initial
)]
pub struct GtaoSettings {
    pub radius: f32,
    pub intensity: f32,
}

impl Default for GtaoSettings {
    fn default() -> Self {
        Self {
            radius: 1.0,
            intensity: 1.0,
        }
    }
}

impl GtaoSettings {
    #[must_use]
    pub const fn is_active(self) -> bool {
        self.radius.is_finite()
            && self.radius > 0.0
            && self.intensity.is_finite()
            && self.intensity > 0.0
    }
}

/// Per-camera adjustments for the skybox and image-based lighting.
#[derive(Debug, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.EnvironmentSettings3d",
    version = 1,
    group = "Lighting",
    default,
    authoring_initial
)]
pub struct EnvironmentSettings3d {
    pub intensity: f32,
    pub rotation_y: f32,
}

impl Default for EnvironmentSettings3d {
    fn default() -> Self {
        Self {
            intensity: 1.0,
            rotation_y: 0.0,
        }
    }
}

/// One distance band in a [`LodGroup3d`].
#[derive(Debug, Clone, PartialEq, SchemaValue)]
pub struct LodLevel3d {
    /// A finite nonnegative cutoff. `None` leaves the band unbounded.
    pub max_distance: Option<f32>,
    pub mesh: AssetSlot<MeshAsset>,
    /// `None` uses the entity's authored material.
    pub material: Option<AssetSlot<Material3dAsset>>,
}

/// Determines one caster mesh for all shadow views in a submission.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, SchemaValue)]
pub enum ShadowLodPolicy {
    #[default]
    #[schema(discriminant = 0)]
    HighestDetail,
    #[schema(discriminant = 1)]
    Coarsest,
    /// Uses the selection of the first active primary-window view, falling back to another view.
    #[schema(discriminant = 2)]
    PrimaryView,
    /// Uses an index in the authored level list. A missing level uses the authored draw.
    #[schema(discriminant = 3)]
    FixedLevel { index: u8 },
}

/// Selects a mesh and optional material independently for each 3D view.
/// Add [`LodSettings3d`] to configure dithering and shadow caster selection.
#[derive(Debug, Default, Clone, PartialEq, Component, Schema)]
#[schema(
    id = "nara.LodGroup3d",
    version = 1,
    group = "Rendering",
    default,
    authoring_initial,
    validate = Self::validate_schema
)]
#[require(Transform3d)]
pub struct LodGroup3d {
    /// Uses the nearest applicable cutoff. Equal cutoffs prefer the first entry.
    pub levels: Vec<LodLevel3d>,
    /// Extra travel before crossing a distance boundary, including culling.
    pub hysteresis: f32,
}

impl LodGroup3d {
    fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        for (index, level) in self.levels.iter().enumerate() {
            if level
                .max_distance
                .is_some_and(|distance| !distance.is_finite() || distance < 0.0)
            {
                return Err(ComponentCodecError::invalid_field(
                    format!("levels[{index}].max_distance"),
                    "a finite nonnegative distance or None for an unbounded band",
                ));
            }
        }
        Ok(())
    }
}

/// Presentation settings for the [`LodGroup3d`] on the same entity.
#[derive(Debug, Default, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.LodSettings3d",
    version = 1,
    group = "Rendering",
    default,
    authoring_initial,
    validate = Self::validate_schema
)]
pub struct LodSettings3d {
    /// Uses a complementary screen-space dither over this many world units at a cutoff.
    /// Zero selects one draw without dithering.
    #[schema(default)]
    pub transition_width: f32,
    #[schema(default)]
    pub shadow_lod: ShadowLodPolicy,
}

impl LodSettings3d {
    fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        if !self.transition_width.is_finite() || self.transition_width < 0.0 {
            return Err(ComponentCodecError::invalid_field(
                "transition_width",
                "a finite nonnegative distance",
            ));
        }
        Ok(())
    }
}

/// The authored rest pose and control settings for an orbit camera.
#[derive(Component, Debug, Clone, Copy, PartialEq, Schema)]
#[schema(
    id = "nara.OrbitCamera3d",
    version = 1,
    group = "Camera",
    default,
    authoring_initial,
    validate = Self::validate_schema
)]
#[require(Transform3d)]
pub struct OrbitCamera3d {
    /// Input seat. `None` disables stock controls.
    pub input_seat: Option<InputSeatId>,
    /// A live entity or scene-local target. If unset, the rig orbits `focus` in world space.
    pub target: Option<crate::PoseEntity3d>,
    pub focus: Vec3,
    pub yaw: f32,
    pub pitch: f32,
    pub pitch_limit: f32,
    pub distance: f32,
    pub min_distance: f32,
    pub max_distance: f32,
    pub zoom_damping: f32,
    pub orbit_damping: f32,
    pub pan_damping: f32,
    pub orbit_sensitivity: f32,
    pub pan_sensitivity: f32,
    pub zoom_sensitivity: f32,
    pub grab_cursor_on_drag: bool,
}

impl Default for OrbitCamera3d {
    fn default() -> Self {
        Self {
            input_seat: Some(InputSeatId::PRIMARY),
            target: None,
            focus: Vec3::ZERO,
            yaw: 0.0,
            pitch: 0.0,
            pitch_limit: 89.0_f32.to_radians(),
            distance: 6.0,
            min_distance: 0.5,
            max_distance: 100.0,
            zoom_damping: 12.0,
            orbit_damping: 0.0,
            pan_damping: 0.0,
            orbit_sensitivity: 0.005,
            pan_sensitivity: 0.0025,
            zoom_sensitivity: 0.12,
            grab_cursor_on_drag: false,
        }
    }
}

impl OrbitCamera3d {
    fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        if !self.min_distance.is_finite() || self.min_distance <= 0.0 {
            return Err(ComponentCodecError::invalid_field(
                "min_distance",
                "a positive finite minimum orbit distance",
            ));
        }
        if !self.max_distance.is_finite() || self.max_distance < self.min_distance {
            return Err(ComponentCodecError::invalid_field(
                "max_distance",
                "a finite maximum orbit distance greater than or equal to min_distance",
            ));
        }
        Ok(())
    }
    #[must_use]
    pub const fn with_input_seat(mut self, input_seat: Option<InputSeatId>) -> Self {
        self.input_seat = input_seat;
        self
    }

    #[must_use]
    pub const fn with_distance_range(mut self, min: f32, max: f32) -> Self {
        self.min_distance = min;
        self.max_distance = max;
        self
    }

    #[must_use]
    pub fn with_target(mut self, target: impl Into<crate::PoseEntity3d>) -> Self {
        self.target = Some(target.into());
        self
    }

    #[must_use]
    pub const fn with_focus(mut self, focus: Vec3) -> Self {
        self.focus = focus;
        self
    }

    #[must_use]
    pub const fn with_distance(mut self, distance: f32) -> Self {
        self.distance = distance;
        self
    }

    #[must_use]
    pub const fn with_angles(mut self, yaw: f32, pitch: f32) -> Self {
        self.yaw = yaw;
        self.pitch = pitch;
        self
    }

    #[must_use]
    pub const fn with_zoom_damping(mut self, damping: f32) -> Self {
        self.zoom_damping = damping;
        self
    }

    #[must_use]
    pub const fn with_orbit_damping(mut self, damping: f32) -> Self {
        self.orbit_damping = damping;
        self
    }

    #[must_use]
    pub const fn with_pan_damping(mut self, damping: f32) -> Self {
        self.pan_damping = damping;
        self
    }

    #[must_use]
    pub const fn with_grab_cursor_on_drag(mut self, grab: bool) -> Self {
        self.grab_cursor_on_drag = grab;
        self
    }
}

/// A third-person camera looking back along an arm toward a damped target pivot.
#[derive(Component, Debug, Clone, Copy, PartialEq, Schema)]
#[schema(
    id = "nara.SpringArm3d",
    version = 1,
    group = "Camera",
    default,
    authoring_initial
)]
#[require(Transform3d)]
pub struct SpringArm3d {
    pub target: Option<crate::PoseEntity3d>,
    pub pivot_offset: Vec3,
    pub offset: Vec3,
    pub follow_damping: f32,
    pub extension_damping: f32,
    pub max_lag_distance: Option<f32>,
    pub collision: Option<SpringArmSweep3d>,
}

/// Authored settings for a seeded camera-local presentation offset.
#[derive(Debug, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.CameraShake3d",
    version = 1,
    group = "Camera",
    default,
    authoring_initial
)]
pub struct CameraShake3d {
    #[schema(range = 0.0..=1.0)]
    pub initial_trauma: f32,
    /// Trauma removed per virtual second.
    #[schema(range(min_inclusive = 0.0))]
    pub decay: f32,
    pub max_translation: Vec3,
    /// Maximum pitch, yaw, and roll in radians.
    pub max_rotation: Vec3,
    /// Noise rate in lattice cells per virtual second.
    #[schema(range(min_inclusive = 0.0))]
    pub frequency: f32,
    pub seed: u32,
}

impl Default for CameraShake3d {
    fn default() -> Self {
        Self {
            initial_trauma: 0.0,
            decay: 1.5,
            max_translation: Vec3::splat(0.1),
            max_rotation: Vec3::splat(0.03),
            frequency: 10.0,
            seed: 0,
        }
    }
}

/// Durable sphere-sweep settings. Gameplay can supply a live exclusion and query filter.
#[derive(Debug, Clone, Copy, PartialEq, SchemaValue)]
pub struct SpringArmSweep3d {
    #[schema(range(min_exclusive = 0.0))]
    pub radius: f32,
    #[schema(range(min_inclusive = 0.0))]
    pub padding: f32,
}

impl Default for SpringArmSweep3d {
    fn default() -> Self {
        Self {
            radius: 0.25,
            padding: 0.05,
        }
    }
}

impl Default for SpringArm3d {
    fn default() -> Self {
        Self::new(Vec3::Z * 6.0)
    }
}

impl SpringArm3d {
    #[must_use]
    pub const fn new(offset: Vec3) -> Self {
        Self {
            target: None,
            pivot_offset: Vec3::ZERO,
            offset,
            follow_damping: 10.0,
            extension_damping: 6.0,
            max_lag_distance: None,
            collision: None,
        }
    }

    #[must_use]
    pub fn with_target(mut self, target: impl Into<crate::PoseEntity3d>) -> Self {
        self.target = Some(target.into());
        self
    }

    #[must_use]
    pub const fn with_pivot_offset(mut self, pivot_offset: Vec3) -> Self {
        self.pivot_offset = pivot_offset;
        self
    }

    #[must_use]
    pub const fn with_follow_damping(mut self, follow_damping: f32) -> Self {
        self.follow_damping = follow_damping;
        self
    }

    #[must_use]
    pub const fn with_extension_damping(mut self, extension_damping: f32) -> Self {
        self.extension_damping = extension_damping;
        self
    }

    #[must_use]
    pub const fn with_max_lag_distance(mut self, max_lag_distance: Option<f32>) -> Self {
        self.max_lag_distance = max_lag_distance;
        self
    }

    #[must_use]
    pub const fn with_offset(mut self, offset: Vec3) -> Self {
        self.offset = offset;
        self
    }

    #[must_use]
    pub const fn with_collision(mut self, sweep: SpringArmSweep3d) -> Self {
        self.collision = Some(sweep);
        self
    }
}

#[cfg(test)]
mod lod_tests {
    use nara_reflect::{ComponentValue, validate_component_value};

    use super::*;

    #[test]
    fn authored_lod_rejects_negative_distances_and_uses_none_for_unbounded() {
        let group = |max_distance| LodGroup3d {
            levels: vec![LodLevel3d {
                max_distance,
                mesh: nara_asset::AssetProductRef::primary(
                    "d88675b4-cfe8-43fa-86e6-b37035ea5541".parse().unwrap(),
                )
                .into(),
                material: None,
            }],
            ..Default::default()
        };
        let schema = LodGroup3d::type_schema().unwrap();
        let invalid = group(Some(-1.0));
        let value = ComponentValue::map([("levels", invalid.levels.encode().unwrap())]);
        assert!(
            validate_component_value(&schema, &value)
                .unwrap_err()
                .to_string()
                .contains("max_distance")
        );
        assert!(group(Some(f32::INFINITY)).encode_component().is_err());
        for authored in [group(Some(0.0)), group(None)] {
            let encoded = authored.encode_component().unwrap();
            assert_eq!(
                LodGroup3d::decode_component((&encoded).into()).unwrap(),
                authored
            );
        }
    }

    #[test]
    fn shadow_policy_and_dither_width_round_trip_through_schema_and_postcard() {
        for shadow_lod in [
            ShadowLodPolicy::HighestDetail,
            ShadowLodPolicy::Coarsest,
            ShadowLodPolicy::PrimaryView,
            ShadowLodPolicy::FixedLevel { index: 7 },
        ] {
            let settings = LodSettings3d {
                shadow_lod,
                transition_width: 3.0,
            };
            let value = settings.encode_component().unwrap();
            assert_eq!(
                LodSettings3d::decode_component((&value).into()).unwrap(),
                settings
            );
            let bytes = settings.encode_postcard().unwrap();
            assert_eq!(LodSettings3d::decode_postcard(&bytes).unwrap(), settings);
        }
        for transition_width in [-1.0, f32::INFINITY, f32::NAN] {
            assert!(
                LodSettings3d {
                    transition_width,
                    ..Default::default()
                }
                .encode_component()
                .is_err()
            );
        }
    }
}
