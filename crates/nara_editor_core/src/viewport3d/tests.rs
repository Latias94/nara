use super::*;

fn size(width: f32, height: f32) -> PanelSize {
    PanelSize::new(width, height).unwrap()
}

fn perspective() -> ViewportProjection3D {
    ViewportProjection3D::Perspective {
        fov_y_radians: std::f32::consts::FRAC_PI_2,
        near: 0.5,
    }
}

fn near_vec3(actual: Vec3, expected: Vec3) {
    assert!(actual.abs_diff_eq(expected, 1e-5), "{actual} != {expected}");
}

#[test]
fn frame_bounds_fits_each_corner_in_a_portrait_pane() {
    let bounds = Aabb3d::new(Vec3::new(-2.0, -1.0, -7.0), Vec3::new(8.0, 4.0, 2.0)).unwrap();
    for projection in [
        perspective(),
        ViewportProjection3D::Orthographic {
            vertical_size: 1.0,
            near: 0.0,
            far: 100.0,
        },
    ] {
        let mut camera = ViewportCamera3D::new(
            size(800.0, 400.0),
            Vec3::new(7.0, 6.0, 10.0),
            Vec3::ZERO,
            projection,
        )
        .unwrap();
        let original_forward = camera.forward();
        camera.resize(size(220.0, 640.0)).unwrap();
        camera.frame_bounds(bounds).unwrap();
        assert_eq!(camera.forward(), original_forward);
        near_vec3(camera.focus(), bounds.center());
        for corner in bounds_corners(bounds) {
            assert!(camera.contains(camera.world_to_panel(corner).unwrap().0));
        }
        assert!(
            camera
                .world_to_panel(bounds.center())
                .unwrap()
                .0
                .0
                .abs_diff_eq(Vec2::new(110.0, 320.0), 1e-4)
        );
    }
}
