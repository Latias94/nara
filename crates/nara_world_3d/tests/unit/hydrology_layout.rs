use super::*;

#[test]
fn webgpu_core_hydrology_layout() {
    nara_render_3d::assert_webgpu_core_layout(
        "Hydrology field",
        &[&super::hydrology_layout_entries()],
    );
}

#[test]
fn ocean_field_covers_matrix_only_cameras_independently_of_view_order() {
    use nara_core::{Mat4, ViewMapping3d};
    use nara_scene::spatial::InheritedVisibility;

    let mut world = World::new();
    let layers = RenderLayers::layer(5);
    world.spawn((
        Water3d {
            infinite_ocean: true,
            render_layers: layers,
            ..Default::default()
        },
        GlobalTransform3d::IDENTITY,
        InheritedVisibility::VISIBLE,
    ));
    let views = [0.0, 300.0].map(|x| {
        (
            world.spawn((layers, GlobalTransform3d::IDENTITY)).id(),
            ViewMapping3d::new(Mat4::from_translation(-Vec3::X * x)).unwrap(),
        )
    });
    let unrelated = (
        world.spawn(RenderLayers::layer(2)).id(),
        ViewMapping3d::new(Mat4::from_translation(-Vec3::X * 50_000.0)).unwrap(),
    );
    let mut feature = HydrologyFeature3d::default();
    for [a, b] in [views, [views[1], views[0]]] {
        let frame = crate::gpu::test_frame([a, b, unrelated]);
        feature.extract(&world, &[&frame]);
        for view in frame.views() {
            let mut metadata = ViewMetadata::default();
            feature.publish_view_metadata(view, &mut metadata);
            let actual = metadata.get::<WorldHydrologyFieldMetadata>();
            if view.camera_entity == unrelated.0 {
                assert!(actual.is_none());
            } else {
                let actual = actual.unwrap();
                assert_eq!(actual.render_layers, layers);
                assert_eq!(actual.bounds.min_xz, [-128.0, -128.0]);
                assert_eq!(actual.bounds.extent_xz, [556.0, 256.0]);
            }
        }
    }
    let distant = [[-4000.0, 0.0, 0.0], [8000.0, 0.0, 0.0]];
    assert_eq!(ocean_bounds(distant), [[976.0, -128.0], [3024.0, 128.0]]);
}

#[test]
fn world_field_scope_preserves_disjoint_and_excluded_hydrology_in_either_order() {
    use nara_core::{Mat4, ViewMapping3d};
    use nara_render_3d::CameraEntityExclusions3d;
    use std::collections::HashSet;

    let mut world = World::new();
    let river_layers = RenderLayers::layer(3);
    let water_layers = RenderLayers::layer(5);
    let both = river_layers.union(water_layers);
    world.spawn(River3d {
        render_layers: river_layers,
        ..Default::default()
    });
    let water = world
        .spawn((
            Water3d {
                render_layers: water_layers,
                ..Default::default()
            },
            GlobalTransform3d::IDENTITY,
            InheritedVisibility::VISIBLE,
        ))
        .id();
    let mapping = ViewMapping3d::new(Mat4::IDENTITY).unwrap();
    let [river_camera, water_camera, combined_camera] =
        [river_layers, water_layers, both].map(|layers| (world.spawn(layers).id(), mapping));
    let excluded_camera = (
        world
            .spawn((both, CameraEntityExclusions3d(HashSet::from([water]))))
            .id(),
        mapping,
    );
    let mut feature = HydrologyFeature3d::default();

    let frame =
        crate::gpu::test_frame([river_camera, water_camera, combined_camera, excluded_camera]);
    feature.extract(&world, &[&frame]);
    for view in frame.views() {
        let mut metadata = ViewMetadata::default();
        feature.publish_view_metadata(view, &mut metadata);
        assert_eq!(
            metadata
                .get::<WorldHydrologyFieldMetadata>()
                .map(|field| field.render_layers),
            Some(if view.camera_entity == combined_camera.0 {
                both
            } else if view.camera_entity == water_camera.0 {
                water_layers
            } else {
                river_layers
            }),
        );
    }

    let mut expected = None;
    for cameras in [[river_camera, water_camera], [water_camera, river_camera]] {
        let disjoint = crate::gpu::test_frame(cameras);
        feature.extract(&world, &[&disjoint]);
        let keys: Vec<_> = feature.scopes.keys().copied().collect();
        assert_eq!(keys.len(), 2);
        assert_eq!(expected.get_or_insert(keys.clone()), &keys);
        for view in disjoint.views() {
            let mut metadata = ViewMetadata::default();
            feature.publish_view_metadata(view, &mut metadata);
            assert_eq!(
                metadata
                    .get::<WorldHydrologyFieldMetadata>()
                    .unwrap()
                    .render_layers,
                *world.get::<RenderLayers>(view.camera_entity).unwrap()
            );
        }
    }
    let river_only = crate::gpu::test_frame([river_camera]);
    feature.extract(&world, &[&river_only]);
    let mut metadata = ViewMetadata::default();
    feature.publish_view_metadata(&river_only.views()[0], &mut metadata);
    assert_eq!(
        metadata
            .get::<WorldHydrologyFieldMetadata>()
            .unwrap()
            .render_layers,
        river_layers
    );
}
