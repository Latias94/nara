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

/// CPU mirror of `depth_pyramid.wesl::reduce_nearest` for verifying odd-dimension and DRS folding.
fn build_nearest_hiz_pyramid_drs(
    alloc_w: u32,
    alloc_h: u32,
    active_w: u32,
    active_h: u32,
    active_level0: &[f32],
    poison: f32,
) -> Vec<(u32, u32, Vec<f32>)> {
    assert_eq!(active_level0.len(), (active_w * active_h) as usize);
    assert!(active_w <= alloc_w && active_h <= alloc_h);
    let levels = alloc_w.max(alloc_h).ilog2() + 1;
    let mut mips = Vec::with_capacity(levels as usize);
    let mut mip0 = vec![poison; (alloc_w * alloc_h) as usize];
    for y in 0..active_h {
        for x in 0..active_w {
            mip0[(y * alloc_w + x) as usize] = active_level0[(y * active_w + x) as usize];
        }
    }
    mips.push((alloc_w, alloc_h, mip0));
    let mut cur_active_w = active_w;
    let mut cur_active_h = active_h;
    for level in 1..levels {
        let (in_phys_w, _, ref src) = mips[(level - 1) as usize];
        let out_phys_w = (alloc_w >> level).max(1);
        let out_phys_h = (alloc_h >> level).max(1);
        let mut dst = vec![poison; (out_phys_w * out_phys_h) as usize];
        if cur_active_w > 1 || cur_active_h > 1 {
            let out_active_w = (cur_active_w / 2).max(1);
            let out_active_h = (cur_active_h / 2).max(1);
            for y in 0..out_active_h {
                let start_y = y * 2;
                let end_y = if y == out_active_h - 1 {
                    cur_active_h
                } else {
                    (start_y + 2).min(cur_active_h)
                };
                for x in 0..out_active_w {
                    let start_x = x * 2;
                    let end_x = if x == out_active_w - 1 {
                        cur_active_w
                    } else {
                        (start_x + 2).min(cur_active_w)
                    };
                    let mut nearest = 0.0_f32;
                    for sy in start_y..end_y {
                        for sx in start_x..end_x {
                            nearest = nearest.max(src[(sy * in_phys_w + sx) as usize]);
                        }
                    }
                    dst[(y * out_phys_w + x) as usize] = nearest;
                }
            }
            cur_active_w = out_active_w;
            cur_active_h = out_active_h;
        }
        mips.push((out_phys_w, out_phys_h, dst));
    }
    mips
}

fn build_nearest_hiz_pyramid(width: u32, height: u32, level0: &[f32]) -> Vec<(u32, u32, Vec<f32>)> {
    build_nearest_hiz_pyramid_drs(width, height, width, height, level0, 0.0)
}

fn hiz_cell_index(p: f32, positive: bool, mip_dim: i32, cell_scale: f32) -> i32 {
    let raw = if positive {
        (p / cell_scale).floor() as i32
    } else {
        (p / cell_scale).ceil() as i32 - 1
    };
    raw.clamp(0, mip_dim - 1)
}

fn hiz_cell_span(cell: i32, mip_dim: i32, cell_scale: f32, extent: f32) -> (f32, f32) {
    let lo = cell as f32 * cell_scale;
    let hi = if cell == mip_dim - 1 {
        extent
    } else {
        (cell + 1) as f32 * cell_scale
    };
    (lo, hi)
}

#[test]
fn reverse_z_nearest_hiz_folded_odd_dimensions_bound_every_pixel() {
    for (width, height) in [
        (192, 144),
        (193, 145),
        (93, 141),
        (17, 1),
        (1, 19),
        (7, 5),
        (3, 3),
    ] {
        // Place distinct reverse-Z spikes at interior, odd right edge, odd bottom edge,
        // and the odd-odd corner so every folded tail texel is exercised.
        let mut level0 = vec![0.0_f32; (width * height) as usize];
        let set = |grid: &mut [f32], x: u32, y: u32, value: f32| {
            grid[(y * width + x) as usize] = value;
        };
        set(&mut level0, 0, 0, 0.125);
        set(&mut level0, width - 1, 0, 0.5);
        set(&mut level0, 0, height - 1, 0.625);
        set(&mut level0, width - 1, height - 1, 0.875);
        set(&mut level0, width / 2, height / 2, 0.375);

        let mips = build_nearest_hiz_pyramid(width, height, &level0);
        for (level, (mip_w, mip_h, data)) in mips.iter().enumerate() {
            let cell_scale = (1u32 << level) as f32;
            let mut covered = vec![0u32; (width * height) as usize];
            for cy in 0..*mip_h {
                let (y0, y1) = hiz_cell_span(cy as i32, *mip_h as i32, cell_scale, height as f32);
                for cx in 0..*mip_w {
                    let (x0, x1) =
                        hiz_cell_span(cx as i32, *mip_w as i32, cell_scale, width as f32);
                    let (xi0, xi1) = (x0 as u32, x1 as u32);
                    let (yi0, yi1) = (y0 as u32, y1 as u32);
                    assert!(xi0 < xi1 && xi1 <= width);
                    assert!(yi0 < yi1 && yi1 <= height);
                    let mut expected_max = 0.0_f32;
                    for py in yi0..yi1 {
                        for px in xi0..xi1 {
                            covered[(py * width + px) as usize] += 1;
                            expected_max = expected_max.max(level0[(py * width + px) as usize]);
                        }
                    }
                    let actual = data[(cy * mip_w + cx) as usize];
                    assert_eq!(
                        actual, expected_max,
                        "{width}x{height} mip {level} cell ({cx},{cy})"
                    );
                }
            }
            assert!(
                covered.iter().all(|&count| count == 1),
                "{width}x{height} mip {level} must partition every pixel exactly once"
            );
            // Verify boundary lookup consistency for both ray directions.
            for positive in [true, false] {
                for px in 0..width {
                    let sample = px as f32 + 0.5;
                    let cell = hiz_cell_index(sample, positive, *mip_w as i32, cell_scale);
                    let (lo, hi) = hiz_cell_span(cell, *mip_w as i32, cell_scale, width as f32);
                    assert!(sample >= lo && sample <= hi);
                }
                if *mip_w > 1 {
                    let boundary = cell_scale;
                    assert_eq!(hiz_cell_index(boundary, true, *mip_w as i32, cell_scale), 1);
                    assert_eq!(
                        hiz_cell_index(boundary, false, *mip_w as i32, cell_scale),
                        0
                    );
                }
            }
        }
    }
}

/// CPU mirror of `ssr.wesl` slab clipping, `[t_start, t_limit] -> [0, 1]` re-parameterization,
/// and DRS-aware `trace_reflection_hiz` under an infinite reverse-Z projection with `near = 0.1`.
fn trace_hiz_dda_in_region(
    mips: &[(u32, u32, Vec<f32>)],
    active_extent: [u32; 2],
    start_ss: [f32; 3],
    end_ss: [f32; 3],
    max_steps: u32,
    thickness: f32,
) -> (Option<(i32, i32, f32)>, u32) {
    let near = 0.1_f32;
    let linear_depth = |z: f32| (near / z.max(1e-12)).clamp(1e-5, 1e8);
    let extent = [active_extent[0] as f32, active_extent[1] as f32];
    let raw_dir = [
        end_ss[0] - start_ss[0],
        end_ss[1] - start_ss[1],
        end_ss[2] - start_ss[2],
    ];
    let pixel_length = raw_dir[0].abs().max(raw_dir[1].abs());
    if pixel_length <= 2.0 {
        return (None, 0);
    }
    let raw_moving = [raw_dir[0].abs() > 1e-8, raw_dir[1].abs() > 1e-8];
    if (!raw_moving[0] && (start_ss[0] < 0.0 || start_ss[0] >= extent[0]))
        || (!raw_moving[1] && (start_ss[1] < 0.0 || start_ss[1] >= extent[1]))
    {
        return (None, 0);
    }
    let raw_inv = [
        if raw_moving[0] { 1.0 / raw_dir[0] } else { 0.0 },
        if raw_moving[1] { 1.0 / raw_dir[1] } else { 0.0 },
    ];
    let mut t_min_axes = [0.0_f32; 2];
    let mut t_max_axes = [1.0_f32; 2];
    for axis in 0..2 {
        if raw_moving[axis] {
            let t0 = (0.0 - start_ss[axis]) * raw_inv[axis];
            let t1 = (extent[axis] - start_ss[axis]) * raw_inv[axis];
            t_min_axes[axis] = t0.min(t1);
            t_max_axes[axis] = t0.max(t1);
        }
    }
    let t_start = (1.5 / pixel_length).max(t_min_axes[0].max(t_min_axes[1]));
    let t_limit = 1.0_f32.min(t_max_axes[0].min(t_max_axes[1]));
    if t_start.partial_cmp(&t_limit) != Some(std::cmp::Ordering::Less) || max_steps == 0 {
        return (None, 0);
    }

    // Re-parameterize the clipped screen-space segment into [0.0, 1.0].
    let span = t_limit - t_start;
    let start = [
        start_ss[0] + raw_dir[0] * t_start,
        start_ss[1] + raw_dir[1] * t_start,
        start_ss[2] + raw_dir[2] * t_start,
    ];
    let dir = [raw_dir[0] * span, raw_dir[1] * span, raw_dir[2] * span];

    let moving = [dir[0].abs() > 1e-8, dir[1].abs() > 1e-8];
    let positive = [dir[0] >= 0.0, dir[1] >= 0.0];
    let inv_dir = [
        if moving[0] { 1.0 / dir[0] } else { 0.0 },
        if moving[1] { 1.0 / dir[1] } else { 0.0 },
    ];
    let step_dir = [
        if positive[0] { 1 } else { -1 },
        if positive[1] { 1 } else { -1 },
    ];
    let clipped_length = dir[0].abs().max(dir[1].abs());
    let t_eps = 2e-6_f32.max(0.001 / clipped_length.max(1.0));
    let active_max_mip = active_extent[0].max(active_extent[1]).max(1).ilog2() as i32;
    let max_mip = (mips.len() as i32 - 1).min(active_max_mip).min(6);
    let mut t = 0.0_f32;
    let mut level = 0_i32;
    let mut steps = 0_u32;
    let mut pending: Option<(i32, i32, f32)> = None;

    for step in 0..max_steps {
        if t >= 1.0 {
            break;
        }
        steps = step + 1;
        let p_xy = [start[0] + dir[0] * t, start[1] + dir[1] * t];
        let (phys_w, phys_h, ref data) = mips[level as usize];
        let mip_dim = [
            (active_extent[0] >> level as u32).max(1) as i32,
            (active_extent[1] >> level as u32).max(1) as i32,
        ];
        assert!(mip_dim[0] <= phys_w as i32 && mip_dim[1] <= phys_h as i32);
        let scale = (1u32 << level as u32) as f32;
        let mut cell = [
            hiz_cell_index(p_xy[0], positive[0], mip_dim[0], scale),
            hiz_cell_index(p_xy[1], positive[1], mip_dim[1], scale),
        ];
        let compute_t_axes = |cell: [i32; 2]| {
            let mut out = [1e8_f32; 2];
            for axis in 0..2 {
                if moving[axis] {
                    let (lo, hi) = hiz_cell_span(cell[axis], mip_dim[axis], scale, extent[axis]);
                    let edge = if positive[axis] { hi } else { lo };
                    out[axis] = (edge - start[axis]) * inv_dir[axis];
                }
            }
            out
        };
        let mut t_axes = compute_t_axes(cell);
        let stalled = [moving[0] && t_axes[0] <= t, moving[1] && t_axes[1] <= t];
        if stalled[0] || stalled[1] {
            for axis in 0..2 {
                if stalled[axis] {
                    cell[axis] = (cell[axis] + step_dir[axis]).clamp(0, mip_dim[axis] - 1);
                }
            }
            t_axes = compute_t_axes(cell);
        }
        let t_exit = t.max(1.0_f32.min(t_axes[0].min(t_axes[1])));
        let z_enter = start[2] + dir[2] * t;
        let z_exit = start[2] + dir[2] * t_exit;
        let cell_z = data[(cell[1] as u32 * phys_w + cell[0] as u32) as usize];

        if cell_z <= 0.0 {
            if let Some(best) = pending {
                return (Some(best), steps);
            }
            let prev_t = t;
            t = t_exit + t_eps;
            assert!(t > prev_t, "Hi-Z sky skip must advance strictly");
            level = (level + 1).min(max_mip);
        } else if dir[2] <= 0.0 {
            if z_exit > cell_z {
                let prev_t = t;
                t = t_exit + t_eps;
                assert!(t > prev_t, "Hi-Z skip must advance strictly");
                level = (level + 1).min(max_mip);
            } else if level > 0 {
                if z_enter > cell_z && dir[2].abs() > 1e-7 {
                    let t_plane = (cell_z - start[2]) / dir[2];
                    t = t.max(t_plane.min(t_exit) - t_eps);
                }
                level -= 1;
            } else {
                let mut t_hit = 0.5 * (t + t_exit);
                let mut ray_z = z_enter;
                if z_enter >= cell_z {
                    if dir[2].abs() > 1e-7 {
                        t_hit = ((cell_z - start[2]) / dir[2]).clamp(t, t_exit);
                    }
                    ray_z = cell_z;
                }
                let sep = linear_depth(ray_z) - linear_depth(cell_z);
                assert!(t_hit.is_finite() && sep.is_finite());
                if (0.0..=thickness).contains(&sep) {
                    return (Some((cell[0], cell[1], sep)), steps);
                }
                t = t_exit + t_eps;
            }
        } else if z_enter > cell_z {
            if let Some(best) = pending {
                return (Some(best), steps);
            }
            let prev_t = t;
            t = t_exit + t_eps;
            assert!(t > prev_t, "Hi-Z skip must advance strictly");
            level = (level + 1).min(max_mip);
        } else if level > 0 {
            level -= 1;
        } else {
            if z_exit >= cell_z {
                let mut t_hit = 0.5 * (t + t_exit);
                if dir[2] > 1e-7 {
                    t_hit = ((cell_z - start[2]) / dir[2]).clamp(t, t_exit);
                }
                assert!(t_hit.is_finite());
                return (Some((cell[0], cell[1], 0.0)), steps);
            }
            let sep = linear_depth(z_exit) - linear_depth(cell_z);
            assert!(sep.is_finite());
            if (0.0..=thickness).contains(&sep) {
                if pending.is_none_or(|(_, _, best_sep)| sep < best_sep) {
                    pending = Some((cell[0], cell[1], sep));
                }
            } else if let Some(best) = pending {
                return (Some(best), steps);
            }
            t = t_exit + t_eps;
        }
    }
    (pending, steps)
}

fn trace_hiz_dda(
    mips: &[(u32, u32, Vec<f32>)],
    start_ss: [f32; 3],
    end_ss: [f32; 3],
    max_steps: u32,
    thickness: f32,
) -> (Option<(i32, i32, f32)>, u32) {
    trace_hiz_dda_in_region(
        mips,
        [mips[0].0, mips[0].1],
        start_ss,
        end_ss,
        max_steps,
        thickness,
    )
}

#[test]
fn hiz_dda_stepping_hits_thin_strip_and_never_stalls_on_tiny_slopes() {
    let near = 0.1_f32;
    let linear_depth = |z: f32| (near / z.max(1e-12)).clamp(1e-5, 1e8);
    let rev_z = |d: f32| near / d;

    // 1. Thin 1-pixel strip at x = 160 in an odd 193x145 viewport, hit within 16 steps.
    let (w, h) = (193, 145);
    let start_1 = [10.5_f32, 72.5, rev_z(2.0)];
    let end_1 = [185.5_f32, 72.5, rev_z(8.0)];
    let t_strip = (160.5 - start_1[0]) / (end_1[0] - start_1[0]);
    let z_strip = start_1[2] + t_strip * (end_1[2] - start_1[2]);
    let mut depth = vec![0.0_f32; (w * h) as usize];
    for y in 0..h {
        depth[(y * w + 160) as usize] = z_strip;
    }
    let mips = build_nearest_hiz_pyramid(w, h, &depth);
    let (hit, steps) = trace_hiz_dda(&mips, start_1, end_1, 16, 0.24);
    let (hx, hy, _) = hit.expect("Hi-Z DDA must hit a 1px strip at max_steps=16");
    assert_eq!((hx, hy), (160, 72));
    assert!(steps <= 16, "steps={steps}");

    // 2. Tiny non-dominant negative slope crossing exact integer x = 64.0 must never stall.
    let start_2 = [64.0005_f32, 10.5, rev_z(2.0)];
    let end_2 = [63.9905_f32, 130.5, rev_z(6.0)];
    let t_strip_y = (120.5 - start_2[1]) / (end_2[1] - start_2[1]);
    let z_strip_y = start_2[2] + t_strip_y * (end_2[2] - start_2[2]);
    let mut depth_strip_y = vec![0.0_f32; (w * h) as usize];
    for x in 0..w {
        depth_strip_y[(120 * w + x) as usize] = z_strip_y;
    }
    let mips_y = build_nearest_hiz_pyramid(w, h, &depth_strip_y);
    let (hit_tiny_slope, _) = trace_hiz_dda(&mips_y, start_2, end_2, 32, 0.24);
    assert_eq!(hit_tiny_slope.map(|(_, y, _)| y), Some(120));

    // 3. Ray moving toward camera skips foreground occluder beyond thickness and hits side wall.
    let start_3 = [20.5_f32, 72.5, rev_z(6.0)];
    let end_3 = [180.5_f32, 72.5, rev_z(3.5)];
    let t_wall = (140.0 - start_3[0]) / (end_3[0] - start_3[0]);
    let d_wall_ray = linear_depth(start_3[2] + t_wall * (end_3[2] - start_3[2]));
    let mut depth_toward = vec![0.0_f32; (w * h) as usize];
    for y in 0..h {
        depth_toward[(y * w + 80) as usize] = rev_z(1.5); // foreground pillar (too close)
        depth_toward[(y * w + 140) as usize] = rev_z(d_wall_ray - 0.08); // side wall within thickness
    }
    let mips_toward = build_nearest_hiz_pyramid(w, h, &depth_toward);
    let (hit_toward, _) = trace_hiz_dda(&mips_toward, start_3, end_3, 48, 0.24);
    assert_eq!(hit_toward.map(|(x, y, _)| (x, y)), Some((140, 72)));

    // 4. Grazing floor: ray strictly in front of floor across the entire span never self-intersects.
    let floor_depth = vec![rev_z(6.0); (w * h) as usize];
    let mips_floor = build_nearest_hiz_pyramid(w, h, &floor_depth);
    let (self_hit, _) = trace_hiz_dda(
        &mips_floor,
        [96.5, 130.5, rev_z(4.0)],
        [96.5, 10.5, rev_z(5.8)],
        64,
        0.24,
    );
    assert_eq!(self_hit, None);
}

#[test]
fn hiz_dda_toward_camera_hits_thin_wall_crossing_and_nearest_exit_without_tunneling() {
    let near = 0.1_f32;
    let rev_z = |d: f32| near / d;
    let (w, h) = (193, 145);

    // Steep toward-camera ray: across pixel x = 24, linear depth drops from 1.939m to 1.576m
    // (0.363m > thickness 0.24m). Checking only z_enter tunnels straight through the wall.
    let start = [20.5_f32, 72.5, rev_z(10.0)];
    let end = [36.5_f32, 72.5, rev_z(0.5)];
    let thickness = 0.24_f32;

    // 1. Continuous thin foreground wall at d = 1.60m crossed inside pixel x = 24.
    let mut continuous_wall = vec![0.0_f32; (w * h) as usize];
    for y in 0..h {
        for x in 24..36 {
            continuous_wall[(y * w + x) as usize] = rev_z(1.60);
        }
    }
    let mips_continuous = build_nearest_hiz_pyramid(w, h, &continuous_wall);
    let (hit_cross, _) = trace_hiz_dda(&mips_continuous, start, end, 48, thickness);
    let (hx, hy, sep) = hit_cross.expect("toward-camera ray must not tunnel through thin wall");
    assert_eq!((hx, hy), (24, 72));
    assert_eq!(sep, 0.0, "exact crossing must report zero separation");

    // 1b. Grazing back-side slab tail at pixel k must NOT prematurely exit with near-zero
    //     confidence when pixel k + 1 crosses the wall front face at sep == 0.0.
    let mut slab_wall = vec![0.0_f32; (w * h) as usize];
    for y in 0..h {
        for x in 22..36 {
            slab_wall[(y * w + x) as usize] = rev_z(1.40);
        }
    }
    let mips_slab = build_nearest_hiz_pyramid(w, h, &slab_wall);
    let (hit_slab, _) = trace_hiz_dda(&mips_slab, start, end, 48, 0.24);
    let (hx, hy, sep) = hit_slab.expect("toward-camera ray must advance to exact front crossing");
    assert_eq!((hx, hy), (25, 72));
    assert_eq!(
        sep, 0.0,
        "must not stop early in pixel 24's back-side thickness tail"
    );

    // 2. Single-pixel thin wall at x = 24, d = 1.45m: stays behind cell_z across pixel 24,
    //    with d_enter - 1.45 = 0.489 > thickness but d_exit - 1.45 = 0.126 <= thickness.
    //    Also place an unrelated foreground occluder at x = 23 (d = 0.5m) that must be skipped.
    let mut thin_wall = vec![0.0_f32; (w * h) as usize];
    for y in 0..h {
        thin_wall[(y * w + 23) as usize] = rev_z(0.50);
        thin_wall[(y * w + 24) as usize] = rev_z(1.45);
    }
    let mips_thin = build_nearest_hiz_pyramid(w, h, &thin_wall);
    let (hit_exit, _) = trace_hiz_dda(&mips_thin, start, end, 48, thickness);
    let (hx, hy, sep) =
        hit_exit.expect("toward-camera ray must test z_exit closest approach against thickness");
    assert_eq!((hx, hy), (24, 72));
    assert!(sep > 0.0 && sep <= thickness, "sep={sep}");
}

#[test]
fn hiz_dda_near_plane_clipped_huge_ray_hits_1px_strip_and_skips_sky_early() {
    let near = 0.1_f32;
    let rev_z = |d: f32| near / d;
    let (w, h) = (193, 145);

    // Near-plane-clipped toward-camera rays with |dir_ss.xy| >= 300_000 pixels.
    // Without [t_start, t_limit] -> [0, 1] re-parameterization, a 1e-5 t_eps leaps 3.6-36px.
    for pixel_length in [360_000.0_f32, 3_600_000.0_f32] {
        let start = [10.5_f32, 72.5, rev_z(6.0)];
        let end = [10.5 + pixel_length, 72.5, 1.0];
        for strip_x in [13_u32, 14, 15, 64, 128, 150, 191] {
            let t_strip = (strip_x as f32 + 0.5 - start[0]) / (end[0] - start[0]);
            let z_strip = start[2] + t_strip * (end[2] - start[2]);
            let mut depth = vec![0.0_f32; (w * h) as usize];
            for y in 0..h {
                depth[(y * w + strip_x) as usize] = z_strip;
            }
            let mips = build_nearest_hiz_pyramid(w, h, &depth);
            let (hit, steps) = trace_hiz_dda(&mips, start, end, 48, 0.24);
            assert_eq!(
                hit.map(|(x, y, _)| (x, y)),
                Some((strip_x as i32, 72)),
                "pixel_length={pixel_length}, strip_x={strip_x}"
            );
            assert!(steps <= 48, "steps={steps}");
        }
    }

    // Constant-depth ray (dir_ss.z == 0.0) must never divide by zero or produce NaN.
    let z_const = rev_z(4.0);
    let mut flat_strip = vec![0.0_f32; (w * h) as usize];
    for y in 0..h {
        flat_strip[(y * w + 120) as usize] = z_const;
    }
    let mips_flat = build_nearest_hiz_pyramid(w, h, &flat_strip);
    let (hit_flat, _) = trace_hiz_dda(
        &mips_flat,
        [10.5, 72.5, z_const],
        [185.5, 72.5, z_const],
        32,
        0.24,
    );
    assert_eq!(hit_flat.map(|(x, y, _)| (x, y)), Some((120, 72)));

    // Pure empty sky ray ending on the far plane (z_exit == 0.0) must early-out without
    // descending 6 mip levels.
    let sky = vec![0.0_f32; (w * h) as usize];
    let mips_sky = build_nearest_hiz_pyramid(w, h, &sky);
    let (sky_hit, sky_steps) = trace_hiz_dda(
        &mips_sky,
        [2.5, 72.5, rev_z(2.0)],
        [191.5, 72.5, 0.0],
        64,
        0.24,
    );
    assert_eq!(sky_hit, None);
    assert!(
        sky_steps <= 12,
        "sky early-out should traverse across 193px in <= 12 steps, got {sky_steps}"
    );
}

#[test]
fn hiz_dda_negative_direction_traverses_odd_dimension_folded_mip_tail() {
    let near = 0.1_f32;
    let rev_z = |d: f32| near / d;

    for (w, h) in [(193_u32, 145_u32), (195, 147), (93, 141), (17, 13)] {
        // Test both away-from-camera (dir.z < 0) and toward-camera (dir.z > 0) rays
        // starting inside the odd folded tail and marching negatively in both X and Y.
        for (z_start, z_end) in [(rev_z(2.0), rev_z(8.0)), (rev_z(8.0), rev_z(2.0))] {
            let start = [w as f32 - 0.5, h as f32 - 0.5, z_start];
            let end = [1.5_f32, 1.5_f32, z_end];
            // Targets: inside the level-1/2 folded tail (w - 3), just past the folded tail,
            // mid-viewport, and near the origin (all strictly beyond the 1.5px t_start bias).
            let targets = [w - 3, w.saturating_sub(6).max(3), w / 2, 3];
            for px in targets {
                let t_target = ((px as f32 + 0.5 - start[0]) / (end[0] - start[0])).clamp(0.0, 1.0);
                let z_target = start[2] + t_target * (end[2] - start[2]);
                let mut depth = vec![0.0_f32; (w * h) as usize];
                for y in 0..h {
                    depth[(y * w + px) as usize] = z_target;
                }
                let mips = build_nearest_hiz_pyramid(w, h, &depth);
                let (hit, steps) = trace_hiz_dda(&mips, start, end, 48, 0.24);
                assert_eq!(
                    hit.map(|(x, _, _)| x),
                    Some(px as i32),
                    "{w}x{h} z=({z_start}->{z_end}) target_x={px} hit={hit:?}"
                );
                assert!(steps <= 48, "{w}x{h} steps={steps}");
            }

            // Also march steeply in -Y with small -X across the final odd pixel column (w - 1)
            // so the 1.5px t_start bias along Y leaves X inside the last folded odd column.
            let steep_start = [w as f32 - 0.2, h as f32 - 0.5, z_start];
            let steep_end = [w as f32 - 3.2, 1.5_f32, z_end];
            let target_y = h - 4;
            let t_y = ((target_y as f32 + 0.5 - steep_start[1]) / (steep_end[1] - steep_start[1]))
                .clamp(0.0, 1.0);
            let z_y = steep_start[2] + t_y * (steep_end[2] - steep_start[2]);
            let mut row_depth = vec![0.0_f32; (w * h) as usize];
            for x in 0..w {
                row_depth[(target_y * w + x) as usize] = z_y;
            }
            let mips_row = build_nearest_hiz_pyramid(w, h, &row_depth);
            let (hit_row, steps_row) = trace_hiz_dda(&mips_row, steep_start, steep_end, 48, 0.24);
            assert_eq!(
                hit_row.map(|(_, y, _)| y),
                Some(target_y as i32),
                "{w}x{h} steep -Y folded tail target_y={target_y} hit={hit_row:?}"
            );
            assert!(steps_row <= 48, "{w}x{h} steps_row={steps_row}");
        }
    }
}

#[test]
fn hiz_dda_drs_sub_extent_ignores_allocation_padding_and_folds_active_edge() {
    let near = 0.1_f32;
    let rev_z = |d: f32| near / d;

    // Exercise DRS active extents strictly smaller than the allocated pyramid texture,
    // including cases whose active_max_mip < allocated_levels - 1 (leaving higher mips
    // unwritten and poisoned with 1.0) and odd active edges inside larger even allocations.
    for ((alloc_w, alloc_h), (active_w, active_h)) in [
        ((256_u32, 192_u32), (193_u32, 145_u32)),
        ((256, 192), (145, 109)),
        ((192, 144), (93, 71)),
        ((192, 144), (49, 37)),
        ((192, 144), (25, 19)),
    ] {
        // 1. Pure sky inside the active DRS rect must skip cleanly without reading poisoned
        //    padding texels or climbing into unwritten physical mip levels > active_max_mip.
        let sky = vec![0.0_f32; (active_w * active_h) as usize];
        let mips_sky =
            build_nearest_hiz_pyramid_drs(alloc_w, alloc_h, active_w, active_h, &sky, 1.0);
        let (sky_hit, sky_steps) = trace_hiz_dda_in_region(
            &mips_sky,
            [active_w, active_h],
            [1.5, active_h as f32 * 0.5, rev_z(2.0)],
            [active_w as f32 - 0.5, active_h as f32 * 0.5, rev_z(8.0)],
            64,
            0.24,
        );
        assert_eq!(
            sky_hit, None,
            "DRS {active_w}x{active_h} in {alloc_w}x{alloc_h} sky ray must ignore poison padding"
        );
        assert!(sky_steps <= 16, "sky_steps={sky_steps}");

        // 2. Positive and negative rays (away and toward camera) must hit 1px strips near
        //    the folded odd active edge without touching poisoned padding.
        for (z_start, z_end) in [(rev_z(2.0), rev_z(8.0)), (rev_z(8.0), rev_z(2.0))] {
            let pos_start = [1.5_f32, active_h as f32 * 0.5, z_start];
            let pos_end = [active_w as f32 - 0.5, active_h as f32 * 0.5, z_end];
            for strip_x in [active_w - 3, active_w - 1] {
                let t = ((strip_x as f32 + 0.5 - pos_start[0]) / (pos_end[0] - pos_start[0]))
                    .clamp(0.0, 1.0);
                let z = pos_start[2] + t * (pos_end[2] - pos_start[2]);
                let mut depth = vec![0.0_f32; (active_w * active_h) as usize];
                for y in 0..active_h {
                    depth[(y * active_w + strip_x) as usize] = z;
                }
                let mips = build_nearest_hiz_pyramid_drs(
                    alloc_w, alloc_h, active_w, active_h, &depth, 1.0,
                );
                let (hit, steps) = trace_hiz_dda_in_region(
                    &mips,
                    [active_w, active_h],
                    pos_start,
                    pos_end,
                    48,
                    0.24,
                );
                assert_eq!(
                    hit.map(|(x, _, _)| x),
                    Some(strip_x as i32),
                    "DRS +dir {active_w}x{active_h} in {alloc_w}x{alloc_h} strip_x={strip_x}"
                );
                assert!(steps <= 48, "steps={steps}");
            }

            let neg_start = [active_w as f32 - 0.5, active_h as f32 - 0.5, z_start];
            let neg_end = [1.5_f32, 1.5_f32, z_end];
            for strip_x in [active_w - 3, active_w / 2, 3] {
                let t = ((strip_x as f32 + 0.5 - neg_start[0]) / (neg_end[0] - neg_start[0]))
                    .clamp(0.0, 1.0);
                let z = neg_start[2] + t * (neg_end[2] - neg_start[2]);
                let mut depth = vec![0.0_f32; (active_w * active_h) as usize];
                for y in 0..active_h {
                    depth[(y * active_w + strip_x) as usize] = z;
                }
                let mips = build_nearest_hiz_pyramid_drs(
                    alloc_w, alloc_h, active_w, active_h, &depth, 1.0,
                );
                let (hit, steps) = trace_hiz_dda_in_region(
                    &mips,
                    [active_w, active_h],
                    neg_start,
                    neg_end,
                    48,
                    0.24,
                );
                assert_eq!(
                    hit.map(|(x, _, _)| x),
                    Some(strip_x as i32),
                    "DRS -dir {active_w}x{active_h} in {alloc_w}x{alloc_h} strip_x={strip_x}"
                );
                assert!(steps <= 48, "steps={steps}");
            }
        }
    }
}
