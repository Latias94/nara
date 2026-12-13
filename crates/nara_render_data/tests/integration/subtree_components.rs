use std::{f32::consts::FRAC_PI_2, sync::Arc};

use nara_core::{Color, Vec2, Vec4};
use nara_reflect::{ComponentValue, Schema};
use nara_render_data::{
    Aabb2d, AlphaMode, CanvasBlendMode2d, CanvasGroup2d, ClipMask2d, GpuParticleEmitter2d,
    LightOccluder2d, MultiMesh2d, MultiMesh2dInstance, MultiMesh2dInstances,
    MultiMesh2dInstancesError, TextureRegion, Trail2d, builtin_render_data_schemas,
};

#[test]
fn sparse_authored_values_use_the_default_pixel_scale() {
    let empty = ComponentValue::map(std::iter::empty::<(&str, ComponentValue)>());
    let mesh = MultiMesh2d::decode_component((&empty).into()).unwrap();
    let clip = ClipMask2d::decode_component((&empty).into()).unwrap();
    let particles = GpuParticleEmitter2d::decode_component((&empty).into()).unwrap();
    let trail = Trail2d::decode_component((&empty).into()).unwrap();
    let blocker = LightOccluder2d::decode_component((&empty).into()).unwrap();
    assert_eq!(mesh.size, Vec2::splat(32.0));
    assert_eq!(clip.size, Vec2::splat(64.0));
    assert_eq!(blocker.half_extents, Vec2::splat(16.0));
    assert_eq!(particles, GpuParticleEmitter2d::default());
    assert_eq!([particles.start_size, particles.end_size], [8.0, 2.0]);
    assert_eq!([particles.speed_min, particles.speed_max], [60.0, 140.0]);
    assert_eq!(particles.gravity, Vec2::new(0.0, -240.0));
    assert_eq!(particles.layer, 0);
    assert_eq!(
        [
            trail.min_vertex_distance,
            trail.width_start,
            trail.width_end
        ],
        [4.0, 8.0, 0.0]
    );
}

#[test]
fn clones_share_instances_and_nonuniform_bounds_follow_rotation_and_scale() {
    let instance = MultiMesh2dInstance {
        translation: Vec2::new(4.0, 3.0),
        rotation: FRAC_PI_2,
        scale: Vec2::new(-2.0, 3.0),
        ..Default::default()
    };
    let shared: Arc<[_]> = Arc::new([instance]);
    let instances = MultiMesh2dInstances::new(shared.clone()).unwrap();
    let cloned = instances.clone();
    assert_eq!(instances.revision(), cloned.revision());
    assert!(std::ptr::eq(&*shared, cloned.as_slice()));
    let Aabb2d { min, max } = instances.local_bounds(Vec2::new(2.0, 4.0)).unwrap();
    assert!(min.abs_diff_eq(Vec2::new(-2.0, 1.0), 1e-6));
    assert!(max.abs_diff_eq(Vec2::new(10.0, 5.0), 1e-6));
    let replacement = MultiMesh2dInstances::new(vec![instance, Default::default()]).unwrap();
    assert!(replacement.revision() > instances.revision());
    assert_eq!(instances.as_slice().len(), 1);
    assert!(
        MultiMesh2dInstances::default()
            .local_bounds(Vec2::ONE)
            .is_none()
    );
    assert!(matches!(
        MultiMesh2dInstances::new(vec![
            instance,
            MultiMesh2dInstance {
                uv_rect: TextureRegion::new(Vec2::ONE, Vec2::ONE),
                ..Default::default()
            }
        ]),
        Err(MultiMesh2dInstancesError::InvalidInstance(1))
    ));
}

#[test]
fn subtree_schemas_round_trip_authored_settings_in_the_builtin_catalog() {
    let mesh = MultiMesh2d {
        instances: MultiMesh2dInstances::new(vec![MultiMesh2dInstance {
            translation: Vec2::new(3.0, -2.0),
            rotation: 0.25,
            scale: Vec2::new(0.5, -2.0),
            color: Color::rgba(0.25, 0.5, 1.0, 0.75),
            uv_rect: TextureRegion::new(Vec2::splat(0.25), Vec2::splat(0.5)),
            custom_data: Vec4::new(3.0, 4.0, 5.0, 6.0),
        }])
        .unwrap(),
        texture: Some(nara_asset::TextureRef::product(
            nara_asset::AssetProductRef::primary(
                "0193f990-1111-7000-8001-000000000001".parse().unwrap(),
            ),
        )),
        alpha_mode: AlphaMode::Blend(nara_asset::BlendMode::Additive),
        ..Default::default()
    };
    round_trip(&mesh);
    round_trip(&CanvasGroup2d {
        opacity: 0.3,
        tint: Color::BLACK,
        blend_mode: CanvasBlendMode2d::Multiply,
        clip_rect: Some(Vec2::splat(2.0)),
    });
    round_trip(&ClipMask2d {
        size: Vec2::new(3.0, 4.0),
        inverted: true,
        corner_radius: 0.4,
    });
}

fn round_trip<T: Schema + Default>(component: &T) {
    let schema = T::type_schema().unwrap();
    assert!(builtin_render_data_schemas().unwrap().contains(&schema));
    assert_eq!(
        schema.authoring_initial_value(),
        Some(&T::default().encode_component().unwrap())
    );
    let value = component.encode_component().unwrap();
    assert_eq!(
        T::decode_component((&value).into())
            .unwrap()
            .encode_component()
            .unwrap(),
        value
    );
    #[cfg(feature = "cooked")]
    {
        let bytes = component.encode_postcard().unwrap();
        assert_eq!(
            T::decode_postcard(&bytes)
                .unwrap()
                .encode_component()
                .unwrap(),
            value
        );
    }
}
