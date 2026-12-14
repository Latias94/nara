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
    let distant = [(layers, [-4000.0, 0.0, 0.0]), (layers, [8000.0, 0.0, 0.0])];
    assert_eq!(
        ocean_bounds(&distant, layers),
        [[976.0, -128.0], [3024.0, 128.0]]
    );
}
