use nara_reflect::ComponentCodecError;

pub(crate) fn nonnegative_field(
    field: &'static str,
    value: f32,
) -> Result<(), ComponentCodecError> {
    require(
        field,
        value.is_finite() && value >= 0.0,
        "a finite nonnegative number",
    )
}

pub(crate) fn require(
    field: &'static str,
    valid: bool,
    expected: &'static str,
) -> Result<(), ComponentCodecError> {
    if valid {
        Ok(())
    } else {
        Err(ComponentCodecError::invalid_field(field, expected))
    }
}

pub(crate) fn positive(field: &'static str, value: f32) -> Result<(), ComponentCodecError> {
    require(
        field,
        value.is_finite() && value > 0.0,
        "a finite positive number",
    )
}

pub(crate) fn unit(field: &'static str, value: f32) -> Result<(), ComponentCodecError> {
    require(field, (0.0..=1.0).contains(&value), "a number in 0..=1")
}

pub(crate) fn color(
    field: &'static str,
    value: nara_core::Color,
) -> Result<(), ComponentCodecError> {
    require(
        field,
        value.a.is_finite()
            && [value.r, value.g, value.b]
                .into_iter()
                .all(|c| c.is_finite() && c >= 0.0),
        "finite nonnegative RGB and finite alpha",
    )
}

#[cfg(test)]
mod tests {
    use crate::*;
    use nara_core::{Color, Vec2, Vec3};
    use nara_reflect::Schema;

    #[test]
    fn hard_domains_reject_invalid_authored_data_before_publication() {
        macro_rules! reject {
            ($ty:ident, $($field:ident: $invalid:expr),+ $(,)?) => {{
                assert!($ty::default().encode_component().is_ok());
                $(assert!($ty { $field: $invalid, ..Default::default() }.encode_component().is_err(),
                    "{} accepted {}", stringify!($ty), stringify!($field));)+
            }};
        }
        reject!(GpuParticleEmitter3d, collision_friction: 1.01, lifetime_range: Vec2::new(2.,1.),
            spawn_shape: GpuParticleSpawnShape3d::Ring {inner_radius: 3., outer_radius: 2.},
            gravity: Vec3::NAN, spawn_rate: -0.1, drag: -1., soft_depth: -0.1);
        reject!(AutoExposure3d, min_ev: 16., high_percentile: 0., adaptation_speed_down: 0.);
        reject!(CloudWeatherMap3d, world_origin: Vec2::NAN);
        reject!(LodGroup3d, hysteresis: -1.);
        reject!(AreaLight3d, color: Color::rgb(0., -1., 0.), color: Color::rgba(1.,1.,1., f32::NAN));
        reject!(CameraOcclusionFade3d, fade_speed: 0.);
        reject!(WorldUi3d, resolution: WorldUiResolution {width: 1, height: u32::MAX});
        reject!(IrradianceProbe3d, half_extents: Vec3::ZERO, intensity: -1., blend_distance: -1.);
        reject!(SurfaceAccumulation3d, wet_darkening: 1.1, slope_falloff: -1.);
        reject!(DdgiVolume3d, hysteresis: 1.1, normal_bias: -1., intensity: -1.);
        reject!(FoliageField3dSource, settings: FoliageSettings3d {splat_channel: Some(4), ..Default::default()});
        reject!(Terrain3dSource, settings: TerrainSettings3d {slope_end: 0., ..Default::default()});
        let mut set = TerrainMaterialSet3d::default();
        set.layers[0].roughness = -0.1;
        assert!(set.validate().is_err());
        assert!(
            TerrainSettings3d::default()
                .with_material_set(set)
                .validate()
                .is_err()
        );
        assert!(
            TerrainSettings3d {
                lod_rings: u32::MAX,
                ..Default::default()
            }
            .validate()
            .is_ok()
        );
    }

    #[test]
    fn authored_particle_round_trip_omits_runtime_camera() {
        let emitter = GpuParticleEmitter3d {
            collision_camera: Some(nara_ecs::Entity::PLACEHOLDER),
            ..Default::default()
        };
        let encoded = emitter.encode_component().unwrap();
        let decoded = GpuParticleEmitter3d::decode_component((&encoded).into()).unwrap();
        assert!(decoded.collision_camera.is_none());
        assert_eq!(decoded.encode_component().unwrap(), encoded);
    }

    #[test]
    fn public_page_and_row_access_rejects_invalid_offsets() {
        let atlas = LightmapAtlas3d::default();
        assert_eq!(atlas.half_pixels(0), &[[0x3c00; 4]]);
        assert!(atlas.half_pixels(u32::MAX).is_empty());
        let pixels = DecalPixels {
            width: u32::MAX,
            height: u32::MAX,
            pixels: Vec::new(),
        };
        assert_eq!(pixels.rows(2..u32::MAX).count(), 0);
    }
}
