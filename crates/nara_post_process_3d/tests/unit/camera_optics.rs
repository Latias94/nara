use nara_render_data::CameraProjection;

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
            let projection = CameraProjection::Perspective {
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
    let projection = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 5.0,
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

#[test]
fn dof_graph_candidate_reports_missing_linear_color_or_resolved_depth_once() {
    use super::{DOF_DIAGNOSTICS, DOF_WARNING_COUNT, DepthOfFieldPass, PostProcessPass};
    let pass = DepthOfFieldPass::new([nara_render_3d::Render3dShared::DEPTH_LABEL]);
    assert!(pass.view_demands().contains(&DOF_DIAGNOSTICS.demand));
    assert!(DOF_DIAGNOSTICS.inputs_available(true, true));
    assert!(!DOF_DIAGNOSTICS.inputs_available(true, false));
    assert!(!DOF_DIAGNOSTICS.inputs_available(false, true));
    assert!(!DOF_DIAGNOSTICS.inputs_available(false, false));
    assert_eq!(
        DOF_WARNING_COUNT.load(std::sync::atomic::Ordering::Relaxed),
        1
    );
}

#[test]
fn tilt_shift_sanitizes_parameters_and_respects_authored_band() {
    use nara_render_data::{DepthOfFieldSettings, TiltShiftHook};
    let hook = TiltShiftHook {
        center_y: 0.25,
        half_width: 0.75,
        feather: 0.125,
    };
    let invalid = DepthOfFieldSettings {
        tilt_angle_radians: f32::NAN,
        focus_band_center_y: f32::INFINITY,
        focus_band_height: -1.0,
        near_blur_scale: f32::NAN,
        far_blur_scale: f32::INFINITY,
        ..Default::default()
    };
    assert_eq!(
        super::tilt_parameters(invalid, None),
        super::tilt_parameters(Default::default(), None)
    );
    assert_eq!(
        super::tilt_parameters(invalid, Some(hook)),
        ([0.0, 0.25, 0.5, 0.125], [1.0, 1.0])
    );
    let authored = DepthOfFieldSettings {
        tilt_angle_radians: -2.0,
        focus_band_height: 0.4,
        focus_band_center_y: 2.0,
        near_blur_scale: -2.0,
        far_blur_scale: 7.0,
        ..Default::default()
    };
    assert_eq!(
        super::tilt_parameters(authored, Some(hook)),
        ([(-1.2f32).tan(), 1.0, 0.2, 0.35], [0.0, 4.0])
    );
}
