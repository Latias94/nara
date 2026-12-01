use nara_core::camera::rh::proj::directx;

use super::*;

fn size(width: f32, height: f32) -> PanelSize {
    PanelSize::new(width, height).unwrap()
}

fn point(x: f32, y: f32) -> PanelPoint {
    PanelPoint(Vec2::new(x, y))
}

fn perspective() -> ViewportProjection3D {
    ViewportProjection3D::Perspective {
        fov_y_radians: std::f32::consts::FRAC_PI_2,
        near: 0.5,
    }
}

fn camera() -> ViewportCamera3D {
    ViewportCamera3D::new(size(800.0, 400.0), Vec3::Z * 5.0, Vec3::ZERO, perspective()).unwrap()
}

fn near(actual: f32, expected: f32) {
    assert!((actual - expected).abs() < 1e-4, "{actual} != {expected}");
}

fn near_vec3(actual: Vec3, expected: Vec3) {
    assert!(actual.abs_diff_eq(expected, 1e-5), "{actual} != {expected}");
}

#[test]
fn perspective_ray_and_projection_round_trip_in_logical_pixels() {
    let camera = camera();
    let position = Vec3::new(2.0, 1.0, 0.0);
    let (pixel, depth) = camera.world_to_panel(position).unwrap();
    near(pixel.0.x, 480.0);
    near(pixel.0.y, 160.0);
    near(depth, 5.0);
    near(camera.world_units_per_pixel(position).unwrap(), 0.025);
    near(
        camera.world_units_per_pixel(Vec3::NEG_Z * 5.0).unwrap(),
        0.05,
    );

    let ray = camera.panel_to_ray(pixel).unwrap();
    near_vec3(ray.origin(), Vec3::new(0.2, 0.1, 4.5));
    near_vec3(ray.direction(), (position - camera.position()).normalize());
    assert_eq!(camera.world_to_panel(Vec3::Z * 4.75), None);
    assert_eq!(camera.world_to_panel(Vec3::Z * 6.0), None);

    let outside = point(-30.0, 470.0);
    let ray = camera.panel_to_ray(outside).unwrap();
    let projected = camera.world_to_panel(ray.point_at(3.0)).unwrap().0;
    assert!(projected.0.abs_diff_eq(outside.0, 1e-4));
    assert!(!camera.contains(outside));
    assert!(!camera.contains(point(800.0, 399.0)));
    assert!(camera.contains(point(0.0, 0.0)));
}

#[test]
fn clip_matrix_matches_nara_infinite_reverse_z() {
    let position = Vec3::new(5.0, 3.0, 8.0);
    let focus = Vec3::new(-3.0, 2.0, 1.0);
    let camera = ViewportCamera3D::new(size(800.0, 400.0), position, focus, perspective()).unwrap();
    let authored_view = nara_core::camera::rh::view::look_at_mat4(position, focus, Vec3::Y);
    let authored_clip =
        directx::perspective_infinite_reverse(std::f32::consts::FRAC_PI_2, 2.0, 0.5)
            * authored_view;
    for (a, b) in camera
        .view_matrix()
        .unwrap()
        .to_cols_array()
        .into_iter()
        .zip(authored_view.to_cols_array())
    {
        near(a, b);
    }
    let clip = camera.world_to_clip_matrix().unwrap();
    for (a, b) in clip
        .to_cols_array()
        .into_iter()
        .zip(authored_clip.to_cols_array())
    {
        near(a, b);
    }
    let at_depth = |depth| clip.project_point3(position + camera.forward() * depth).z;
    near(at_depth(0.5), 1.0);
    near(at_depth(1000.0), 0.0005);
    near_vec3(camera.right().cross(camera.up()), -camera.forward());
}

#[test]
fn projection_times_view_matches_the_world_to_clip_matrix_for_both_lenses() {
    for lens in [
        perspective(),
        ViewportProjection3D::Orthographic {
            vertical_size: 12.0,
            near: 1.0,
            far: 100.0,
        },
    ] {
        let camera = ViewportCamera3D::new(
            size(900.0, 400.0),
            Vec3::new(7.0, -3.0, 14.0),
            Vec3::new(-4.0, 3.0, 1.0),
            lens,
        )
        .unwrap();
        let composed = camera.projection_matrix().unwrap() * camera.view_matrix().unwrap();
        assert!(composed.abs_diff_eq(camera.world_to_clip_matrix().unwrap(), 1e-5));
    }
}

#[test]
fn orthographic_rays_are_parallel_and_near_and_far_map_to_one_and_zero() {
    let camera = ViewportCamera3D::new(
        size(800.0, 400.0),
        Vec3::ZERO,
        Vec3::NEG_Z * 5.0,
        ViewportProjection3D::Orthographic {
            vertical_size: 4.0,
            near: 1.0,
            far: 11.0,
        },
    )
    .unwrap();
    let left = camera.panel_to_ray(point(0.0, 0.0)).unwrap();
    let right = camera.panel_to_ray(point(800.0, 400.0)).unwrap();
    assert_eq!(left.origin(), Vec3::new(-4.0, 2.0, -1.0));
    assert_eq!(right.origin(), Vec3::new(4.0, -2.0, -1.0));
    assert_eq!(left.direction(), Vec3::NEG_Z);
    assert_eq!(left.direction(), right.direction());
    assert_eq!(
        camera.world_to_panel(right.origin()),
        Some((point(800.0, 400.0), 1.0))
    );
    assert_eq!(camera.world_to_panel(Vec3::NEG_Z * 12.0), None);
    assert_eq!(camera.world_to_panel(Vec3::Z), None);
    near(camera.world_units_per_pixel(Vec3::NEG_Z).unwrap(), 0.01);
    near(
        camera.world_units_per_pixel(Vec3::NEG_Z * 11.0).unwrap(),
        0.01,
    );
    let clip = camera.world_to_clip_matrix().unwrap();
    near(clip.project_point3(Vec3::NEG_Z).z, 1.0);
    near(clip.project_point3(Vec3::NEG_Z * 11.0).z, 0.0);
}

#[test]
fn orbit_keeps_focus_and_pan_moves_the_scene_by_the_drag_delta() {
    let mut camera = camera();
    let focus = camera.focus();
    let original_position = camera.position();
    camera.orbit(Vec2::new(-130.0, 80.0)).unwrap();
    near_vec3(camera.focus(), focus);
    near(
        (camera.position() - focus).length(),
        (original_position - focus).length(),
    );
    assert!(camera.position().distance(original_position) > 1.0);

    let drag = Vec2::new(27.0, -17.0);
    let before = camera.world_to_panel(focus).unwrap().0;
    let forward = camera.forward();
    camera.pan(drag).unwrap();
    let after = camera.world_to_panel(focus).unwrap().0;
    assert!((after.0 - before.0).abs_diff_eq(drag, 1e-4));
    assert_eq!(camera.forward(), forward);
}

#[test]
fn dolly_and_projection_toggle_preserve_focus_framing() {
    let mut camera = camera();
    let target = Vec3::X;
    let center = point(400.0, 200.0);
    let focus = camera.focus();
    let original_offset = camera.world_to_panel(target).unwrap().0.0 - center.0;
    camera.zoom(2.0).unwrap();
    let offset = camera.world_to_panel(target).unwrap().0.0 - center.0;
    assert!(offset.abs_diff_eq(original_offset * 2.0, 1e-4));
    near_vec3(camera.focus(), focus);
    let dolly_position = camera.position();

    camera
        .set_projection(ViewportProjection3D::Orthographic {
            vertical_size: 50.0,
            near: 1.0,
            far: 30.0,
        })
        .unwrap();
    let ortho_offset = camera.world_to_panel(target).unwrap().0.0 - center.0;
    assert!(ortho_offset.abs_diff_eq(offset, 1e-4));
    near_vec3(camera.focus(), focus);
    near_vec3(camera.position(), dolly_position);
    camera.zoom(2.0).unwrap();
    near_vec3(camera.position(), dolly_position);

    camera.set_projection(perspective()).unwrap();
    let new_offset = camera.world_to_panel(target).unwrap().0.0 - center.0;
    assert!(new_offset.abs_diff_eq(offset * 2.0, 1e-4));
    near_vec3(camera.focus(), focus);
}

#[test]
fn fly_look_and_move_use_camera_axes_and_world_elevation() {
    let mut camera = camera();
    let original_position = camera.position();
    camera.fly_look(Vec2::new(80.0, -40.0)).unwrap();
    assert_eq!(camera.position(), original_position);
    assert!(camera.forward().x > 0.1 && camera.forward().y > 0.1);

    let forward = camera.forward();
    let focus = camera.focus();
    let expected = camera.right() * 0.5 + Vec3::Y * 0.75 + forward;
    camera.fly_move(Vec3::new(2.0, 3.0, -4.0), 0.25).unwrap();
    near_vec3(camera.position() - original_position, expected);
    near_vec3(camera.focus() - focus, expected);
    assert_eq!(camera.forward(), forward);

    camera.fly_look(Vec2::new(0.0, f32::MAX)).unwrap();
    assert!(camera.forward().y < -0.99);
    assert!(camera.right().dot(camera.up()).abs() < 1e-6);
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

#[test]
fn framing_a_point_works_from_a_pole() {
    let mut camera =
        ViewportCamera3D::new(size(100.0, 100.0), Vec3::Y * 8.0, Vec3::ZERO, perspective())
            .unwrap();
    assert_eq!(camera.forward(), Vec3::NEG_Y);
    assert_eq!(camera.right(), Vec3::X);
    let target = Vec3::new(4.0, 3.0, 2.0);
    camera
        .frame_bounds(Aabb3d::new(target, target).unwrap())
        .unwrap();
    assert_eq!(camera.world_to_panel(target).unwrap().0, point(50.0, 50.0));
}

#[test]
fn invalid_camera_inputs_leave_the_last_valid_pose_intact() {
    let reference = camera();
    let mut camera = reference;
    assert!(
        ViewportCamera3D::new(size(10.0, 10.0), Vec3::ZERO, Vec3::ZERO, perspective()).is_none()
    );
    assert!(camera.panel_to_ray(point(f32::NAN, 0.0)).is_none());
    assert!(camera.world_to_panel(Vec3::NAN).is_none());
    assert!(camera.world_units_per_pixel(Vec3::NAN).is_none());
    assert!(camera.orbit(Vec2::NAN).is_none());
    assert!(camera.pan(Vec2::splat(f32::INFINITY)).is_none());
    assert!(camera.fly_look(Vec2::NAN).is_none());
    assert!(camera.fly_move(Vec3::ONE, -1.0).is_none());
    assert!(camera.zoom(0.0).is_none());
    assert!(
        camera
            .set_projection(ViewportProjection3D::Perspective {
                fov_y_radians: f32::NAN,
                near: 0.0
            })
            .is_none()
    );
    assert!(
        camera
            .set_projection(ViewportProjection3D::Perspective {
                fov_y_radians: f32::from_bits(1),
                near: 0.5
            })
            .is_none()
    );
    assert_eq!(camera, reference);

    camera
        .set_projection(ViewportProjection3D::Orthographic {
            vertical_size: 10.0,
            near: 1.0,
            far: 2.0,
        })
        .unwrap();
    let ortho = camera;
    assert!(
        camera
            .frame_bounds(Aabb3d::new(-Vec3::ONE, Vec3::ONE).unwrap())
            .is_none()
    );
    assert_eq!(camera, ortho);
}

#[test]
fn defaults_include_scene_lighting_grid_and_selection_outline() {
    let settings = Viewport3DSettings::default();
    assert_eq!(settings.shading, ViewportShadingMode::Lit);
    assert!(settings.overlays.grid && settings.overlays.selection_outline);
    assert!(!settings.overlays.colliders && !settings.overlays.skeletons);
    assert!(!settings.overlays.navmesh && !settings.overlays.light_frustums);
}
