use std::{f32::consts::FRAC_PI_2, sync::Arc};

use nara_core::{Color, Vec2, Vec4};
use nara_reflect::Schema;
use nara_render_data::{
    Aabb2d, AlphaMode2d, CanvasBlendMode2d, CanvasGroup2d, ClipMask2d, MultiMesh2d,
    MultiMesh2dInstance, MultiMesh2dInstances, MultiMesh2dInstancesError, TextureRegion,
    builtin_render_data_schemas,
};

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
        texture_source: Some(nara_asset::AssetProductRef::primary(
            "0193f990-1111-7000-8001-000000000001".parse().unwrap(),
        )),
        blend_mode: AlphaMode2d::Additive,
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
