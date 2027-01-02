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
            let mut flipped = projection;
            flipped.y_axis.y *= -1.;
            assert_eq!(
                coc_radius_scale(flipped, viewport, focal_length, focus, f_stop),
                radius
            );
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
    use super::{DepthOfFieldPass, PostProcessPass};
    let mut pass = DepthOfFieldPass::new([nara_render_3d::Render3dShared::DEPTH_LABEL]);
    assert!(pass.view_demands().contains(&"nara.3d.dof.resolved_depth"));
    assert!(pass.diagnostics().inputs_available(true, true));
    assert_eq!(pass.diagnostics().warnings(), 0);
    assert!(!pass.diagnostics().inputs_available(true, false));
    assert!(!pass.diagnostics().inputs_available(false, true));
    assert!(!pass.diagnostics().inputs_available(false, false));
    assert!(!pass.diagnostics().warn());
    assert_eq!(pass.diagnostics().warnings(), 1);
    let other = DepthOfFieldPass::new(["depth"]);
    assert!(other.diagnostics().warn());
    pass.clear_caches();
    assert!(pass.diagnostics().warn());
    assert!(!pass.diagnostics().warn());
}

#[test]
fn dof_tilt_recovers_projected_plane_depth_across_lenses() {
    use nara_core::{Quat, Vec3};
    use nara_render_data_3d::DepthOfFieldSettings;

    let viewport = ViewportRect::new(7, 11, 960, 540).unwrap();
    for projection in [
        CameraProjection::Perspective {
            fov_y: 0.5,
            near: 0.1,
            far: None,
        },
        CameraProjection::Perspective {
            fov_y: 1.25,
            near: 0.1,
            far: Some(60.0),
        },
        CameraProjection::Orthographic {
            zoom: 1.0,
            height: 4.0,
            near: 0.1,
            far: 40.0,
        },
        CameraProjection::Orthographic {
            zoom: 2.0,
            height: 4.0,
            near: 0.1,
            far: 40.0,
        },
    ] {
        let clip = projection
            .view_mapping(Mat4::IDENTITY, viewport)
            .unwrap()
            .view_to_clip_matrix()
            .unwrap();
        let inverse = clip.inverse();
        for angle in [-0.45, 0.0, 0.45] {
            let settings = DepthOfFieldSettings {
                tilt_angle_radians: angle,
                ..Default::default()
            };
            let ([pitch, ..], _, _) = super::tilt_parameters(settings, None);
            let normal = Vec3::new(0.0, -pitch.sin(), pitch.cos());
            let center = -Vec3::Z * settings.focus_distance;
            for y in [-0.9, 0.0, 0.9] {
                let point = center + Quat::from_rotation_x(angle) * Vec3::new(0.4, y, 0.0);
                let ndc = clip.project_point3(point).truncate();
                let origin = inverse.project_point3(ndc.extend(1.0));
                let direction = (inverse.project_point3(ndc.extend(0.5)) - origin).normalize();
                let t = (center - origin).dot(normal) / direction.dot(normal);
                assert!(t > 0.0 && direction.z < 0.0);
                assert!((origin + direction * t).abs_diff_eq(point, 1e-4));
            }
        }
    }
}

#[test]
fn tilt_shift_full_band_radius_tracks_volume_weight_continuously() {
    let radii = [0.0, 0.001, 0.5, 1.0].map(|weight| {
        let (_, [_, far], packed) =
            super::tilt_parameters(Default::default(), Some((Default::default(), weight)));
        16.0 * packed * far
    });
    assert_eq!(radii, [0.0, 0.016, 8.0, 16.0]);
    assert!(radii.windows(2).all(|w| w[0] < w[1]));
}

#[test]
fn tilt_shift_sanitizes_parameters_and_respects_authored_band() {
    use nara_render_data::TiltShiftHook;
    use nara_render_data_3d::DepthOfFieldSettings;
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
        super::tilt_parameters(invalid, Some((hook, 0.5))),
        ([0.0, 0.25, 0.75, 0.125], [1.0, 1.0], 0.5)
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
        super::tilt_parameters(authored, Some((hook, 0.001))),
        ([-1.2, 1.0, 0.2, 0.35], [0.0, 4.0], 1.0)
    );
}

#[test]
fn temporal_passes_require_hdr_and_only_ssr_requires_a_storage_texture() {
    use nara_render_core::gpu::{GpuCapabilitiesSummary, GpuFeatureTier};

    use super::{HDR_SCENE_FORMAT, Kernel, supports_effect};

    for compute in [false, true] {
        for storage_textures in [0_u32, 1, 2] {
            let capabilities = GpuCapabilitiesSummary {
                tier: if compute {
                    GpuFeatureTier::FullCompute
                } else {
                    GpuFeatureTier::DownlevelNoCompute
                },
                compute_shaders: compute,
                storage_buffers: compute,
                storage_textures: storage_textures > 0,
                max_storage_textures_per_shader_stage: storage_textures,
                msaa_4x: false,
                timestamp_queries: false,
                material_submission: Default::default(),
            };
            for kernel in [Kernel::Rcas, Kernel::MotionBlur, Kernel::Ssr] {
                assert!(!supports_effect(
                    kernel,
                    wgpu::TextureFormat::Rgba8Unorm,
                    capabilities
                ));
                assert_eq!(
                    supports_effect(kernel, HDR_SCENE_FORMAT, capabilities),
                    !matches!(kernel, Kernel::Ssr) || (compute && storage_textures >= 1)
                );
            }
        }
    }
}
