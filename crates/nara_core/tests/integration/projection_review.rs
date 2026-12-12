use nara_core::{
    Mat4, Vec3, ViewMapping3d, camera::rh::proj::directx::perspective_infinite_reverse,
};

fn horizontal_error_px(x: f32) -> f32 {
    let projection = perspective_infinite_reverse(60_f32.to_radians(), 16.0 / 9.0, 0.1);
    let origin = Vec3::new(x, 0.0, 0.0);
    let mapping = ViewMapping3d::from_camera(Mat4::from_translation(origin), projection).unwrap();
    let offset = Vec3::new(0.25, 0.0, -2.0);
    let point = origin + offset;
    assert_eq!(point - origin, offset);
    let projected = mapping.project(point).unwrap();
    let relative = mapping.relative_world_to_clip_matrix().unwrap() * (point - origin).extend(1.0);
    (projected.x - relative.x / relative.w).abs() * 960.0
}

#[test]
fn control_projection_at_origin() {
    assert_eq!(horizontal_error_px(0.0), 0.0);
}

#[test]
fn large_translation_preserves_screen_position() {
    let error = horizontal_error_px(1_000_000.0);
    assert!(error <= 1e-4, "horizontal error at 1920 px was {error} px");
}
