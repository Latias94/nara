use super::*;
use nara_core::Mat4;

#[test]
fn reverse_z_perspective_projects_physical_pixels_and_unprojects_infinite_rays() {
    let projection =
        nara_core::camera::rh::proj::directx::perspective_infinite_reverse(1.0, 2.0, 0.25);
    let mapping = ViewMapping3d::new(projection).unwrap();
    let view = ExtractedView {
        view_layers: Default::default(),
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: Entity::PLACEHOLDER,
        target: RenderTarget::PrimaryWindow,
        viewport: ViewportRect::new(25, 30, 200, 100).unwrap(),
        mapping: mapping.into(),
        order: 0,
        load: ViewLoadOp::Clear(Color::BLACK),
    };
    let pixel = view
        .world_to_viewport_3d(Vec3::new(0.0, 0.0, -0.25))
        .unwrap();
    assert_eq!(pixel, Vec3::new(125.0, 80.0, 1.0));
    let ray = view.viewport_to_ray(pixel.truncate()).unwrap();
    assert_eq!(ray.origin(), Vec3::new(0.0, 0.0, -0.25));
    assert_eq!(ray.direction(), Vec3::NEG_Z);
    assert!(view.world_to_viewport(Vec2::ZERO).is_none());
    assert!(view.world_to_viewport_3d(Vec3::Z).is_none());
    assert!(ViewMapping3d::new(Mat4::ZERO).is_none());
}

#[test]
fn orthographic_ray_at_2_pow_26_preserves_direction_and_distance() {
    let origin = Vec3::new(0.0, 0.0, 67_108_864.0);
    let world_from_camera = Mat4::from_translation(origin);
    // Reverse-Z orthographic projection with near = 0.0 and far = 1.0 (ULP at 2^26 is 4.0).
    // Maps camera-space z = 0 -> clip.z = 1.0 (near) and z = -1.0 -> clip.z = 0.0 (far).
    let projection = Mat4::from_cols(
        nara_core::Vec4::new(0.1, 0.0, 0.0, 0.0),
        nara_core::Vec4::new(0.0, 0.1, 0.0, 0.0),
        nara_core::Vec4::new(0.0, 0.0, 1.0, 0.0),
        nara_core::Vec4::new(0.0, 0.0, 1.0, 1.0),
    );
    let mapping = ViewMapping3d::from_camera(world_from_camera, projection).unwrap();
    let (ray, distance) = mapping.ray_range(Vec2::ZERO).unwrap();
    assert_eq!(ray.origin(), origin);
    assert!(
        ray.direction().abs_diff_eq(Vec3::NEG_Z, 1e-6),
        "expected -Z ray direction at Z=2^26, got {:?}",
        ray.direction()
    );
    assert!(
        (distance.unwrap() - 1.0).abs() < 1e-5,
        "expected distance 1.0, got {distance:?}"
    );
}

#[test]
fn normalized_viewport_from_edges_partitions_odd_extents_without_gap_or_overlap() {
    assert!(NormalizedViewport::from_edges(-0.1, 0.0, 0.5, 1.0).is_none());
    assert!(NormalizedViewport::from_edges(0.5, 0.0, 0.5, 1.0).is_none());
    assert!(NormalizedViewport::from_edges(0.0, 0.0, 1.1, 1.0).is_none());
    assert!(NormalizedViewport::from_edges(0.0, f32::NAN, 1.0, 1.0).is_none());

    for (width, height) in [(101, 77), (127, 99), (1919, 1079), (1366, 768)] {
        let extent = Extent2d::new(width, height).unwrap();
        for count in 2..=7u32 {
            let mut cursor = 0u32;
            for index in 0..count {
                let vp = NormalizedViewport::horizontal_split(index, count)
                    .unwrap()
                    .resolve(extent)
                    .unwrap();
                assert_eq!(
                    vp.physical_x, cursor,
                    "gap/overlap at {width}x{height} split {index}/{count}"
                );
                assert_eq!(vp.physical_y, 0);
                assert_eq!(vp.physical_height, height);
                cursor += vp.physical_width;
            }
            assert_eq!(cursor, width);
        }

        let left = NormalizedViewport::from_edges(0.0, 0.0, 0.3, 1.0)
            .unwrap()
            .resolve(extent)
            .unwrap();
        let mid = NormalizedViewport::from_edges(0.3, 0.0, 0.7, 1.0)
            .unwrap()
            .resolve(extent)
            .unwrap();
        let right = NormalizedViewport::from_edges(0.7, 0.0, 1.0, 1.0)
            .unwrap()
            .resolve(extent)
            .unwrap();
        assert_eq!(left.physical_x, 0);
        assert_eq!(left.physical_width, mid.physical_x);
        assert_eq!(mid.physical_x + mid.physical_width, right.physical_x);
        assert_eq!(right.physical_x + right.physical_width, width);
    }
}
