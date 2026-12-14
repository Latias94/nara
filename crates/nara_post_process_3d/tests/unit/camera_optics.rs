use nara_render_data::Projection3d;

use super::{Mat4, ViewportRect, coc_radius_scale};

#[test]
fn perspective_dof_radius_uses_sensor_height_across_aspect_ratios() {
    let focal_length = 0.07_f32;
    let focus = 6.0;
    let f_stop = 2.0;
    for sensor_height in [0.012, 0.024, 0.048] {
        for width in [360, 720, 1280] {
            let height = 720;
            let viewport = ViewportRect::new(7, 11, width, height).unwrap();
            let projection = Projection3d::Perspective {
                fov_y: 2.0 * (sensor_height / (2.0 * focal_length)).atan(),
                near: 0.1,
                far: None,
            }
            .view_mapping(Mat4::IDENTITY, viewport)
            .unwrap()
            .view_to_clip_matrix()
            .unwrap();
            let radius = coc_radius_scale(projection, viewport, focal_length, focus, f_stop);
            let expected = (height as f32 / sensor_height) * focal_length.powi(2)
                / (2.0 * f_stop * (focus - focal_length));
            assert!((radius - expected).abs() < 1e-5, "{radius} vs {expected}");
        }
    }
}

#[test]
fn orthographic_dof_radius_uses_the_fallback_sensor_width() {
    let viewport = ViewportRect::new(0, 0, 960, 540).unwrap();
    let projection = Projection3d::Orthographic {
        viewport_height: 5.0,
        near: 0.1,
        far: 100.0,
    }
    .view_mapping(Mat4::IDENTITY, viewport)
    .unwrap()
    .view_to_clip_matrix()
    .unwrap();
    let radius = coc_radius_scale(projection, viewport, 0.05, 5.0, 2.0);
    let expected = (960.0 / 0.036) * 0.05_f32.powi(2) / (2.0 * 2.0 * (5.0 - 0.05));
    assert!((radius - expected).abs() < 1e-5);
}
