use super::*;

const SHADOW_RESOLUTION: u32 = 1024;

#[test]
fn cascade_keeps_the_comparison_margin_after_texel_snapping() {
    let texel = 8.0 / (SHADOW_RESOLUTION - 6) as f32;
    let center = Vec3::new(0.49, -0.49, 0.0) * texel;
    let corners = [
        Vec3::X,
        Vec3::NEG_X,
        Vec3::Y,
        Vec3::NEG_Y,
        Vec3::Z,
        Vec3::NEG_Z,
        Vec3::ZERO,
        Vec3::ZERO,
    ]
    .map(|axis| center + axis * 4.0);
    let fit = fit_cascade(
        corners,
        Mat4::IDENTITY,
        &[],
        SHADOW_RESOLUTION,
        3.0,
        [0.0; 3],
    )
    .unwrap();
    let margin = corners
        .iter()
        .map(|&corner| {
            let ndc = fit.matrix.transform_point3(corner);
            (1.0 - ndc.x.abs().max(ndc.y.abs())) * SHADOW_RESOLUTION as f32 * 0.5
        })
        .fold(f32::INFINITY, f32::min);
    assert!((margin - 2.51).abs() < 1e-3, "{margin}");
}

#[test]
fn cascade_depth_span_changes_without_widening_its_texels() {
    let corners = [
        [-2.0, -2.0, -4.0],
        [-2.0, 2.0, -4.0],
        [2.0, -2.0, -4.0],
        [2.0, 2.0, -4.0],
        [-2.0, -2.0, 0.0],
        [-2.0, 2.0, 0.0],
        [2.0, -2.0, 0.0],
        [2.0, 2.0, 0.0],
    ]
    .map(Vec3::from_array);
    let high_caster = Aabb3d::new(Vec3::new(-1.0, -1.0, 90.0), Vec3::new(1.0, 1.0, 100.0)).unwrap();
    let fit = fit_cascade(
        corners,
        Mat4::IDENTITY,
        &[],
        SHADOW_RESOLUTION,
        3.0,
        [0.0; 3],
    )
    .unwrap();
    let extended = fit_cascade(
        corners,
        Mat4::IDENTITY,
        &[high_caster],
        SHADOW_RESOLUTION,
        3.0,
        [0.0; 3],
    )
    .unwrap();
    assert_eq!(fit.texel_size, extended.texel_size);
    assert!(extended.inverse_depth_span < fit.inverse_depth_span);

    for fit in [fit, extended] {
        let footprint = fit.matrix.transform_vector3(Vec3::X * fit.texel_size).x;
        assert!((footprint - 2.0 / SHADOW_RESOLUTION as f32).abs() < 1e-6);
        let projected_depth = fit.matrix.transform_vector3(Vec3::Z).z;
        assert!((projected_depth - fit.inverse_depth_span).abs() < 1e-6);
    }
}

#[test]
fn static_cascade_extreme_low_res_and_large_snap_keeps_all_corners_inside_uv_and_depth() {
    let resolution = 32u32;
    let snap_texels = 64u32;
    let margin = projection_margin(0.6, 3.0, resolution);
    let light_from_world = look_to_mat4(
        Vec3::ZERO,
        Vec3::new(0.45, -0.78, -0.43).normalize(),
        Vec3::Y,
    );
    for guard_band in [0.0f32, 0.15, 0.5] {
        for offset in [
            Vec3::ZERO,
            Vec3::new(0.49, -0.49, 0.13),
            Vec3::new(-1.37, 2.83, -0.91),
            Vec3::new(13.25, -7.75, 4.5),
        ] {
            let corners = [
                [-2.0, -2.0, -4.0],
                [-2.0, 2.0, -4.0],
                [2.0, -2.0, -4.0],
                [2.0, 2.0, -4.0],
                [-2.0, -2.0, 0.0],
                [-2.0, 2.0, 0.0],
                [2.0, -2.0, 0.0],
                [2.0, 2.0, 0.0],
            ]
            .map(|c| Vec3::from_array(c) + offset);
            let center: Vec3 = corners.iter().map(|&c| c * 0.125).sum();
            let raw_radius = corners
                .iter()
                .map(|c| c.distance(center))
                .fold(0.0, f32::max);
            let base_radius =
                ((raw_radius * 16.0).ceil() / 16.0) / (1.0 - 2.0 * margin / resolution as f32);

            let frozen = fit_static_cascade(
                corners,
                light_from_world,
                &[],
                StaticFit {
                    resolution,
                    margin,
                    absolute_origin: [123.45, -67.89, 12.34],
                    guard_band,
                    snap_texels,
                    origin: Vec3::ZERO,
                    world_origin_offset: [0; 3],
                },
            )
            .expect("fit_static_cascade must succeed at resolution=32, snap=64");

            for (idx, &corner) in corners.iter().enumerate() {
                let ndc = frozen.projection.relative.transform_point3(corner);
                let uv = Vec2::new(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5);
                assert!(
                    uv.x >= 0.0 && uv.x <= 1.0 && uv.y >= 0.0 && uv.y <= 1.0,
                    "guard={guard_band} offset={offset:?} corner {idx} escaped UV [0,1]: uv={uv:?} ndc={ndc:?}"
                );
                assert!(
                    ndc.z >= 0.0 && ndc.z <= 1.0,
                    "guard={guard_band} offset={offset:?} corner {idx} escaped depth [0,1]: ndc.z={}",
                    ndc.z
                );
            }
            assert!(
                frozen.contains(corners, Vec3::ZERO, &[], base_radius, [0; 3]),
                "newly fitted static cascade must immediately contain its own receiver frustum (guard={guard_band}, offset={offset:?})"
            );
        }
    }
}

#[test]
fn six_row_cascade_action_table_matches_contract() {
    // Row 1: Invalid, any, !dyn -> Clear + Static draw + Copy.
    assert_eq!(
        CascadeAction::resolve(false, false, false),
        CascadeAction::RedrawStaticThenCopy
    );
    assert_eq!(
        CascadeAction::resolve(false, true, false),
        CascadeAction::RedrawStaticThenCopy
    );
    // Row 2: Invalid, any, dyn -> Clear + Static draw + Copy + Dynamic Load.
    assert_eq!(
        CascadeAction::resolve(false, false, true),
        CascadeAction::RedrawStaticCopyDynamic
    );
    assert_eq!(
        CascadeAction::resolve(false, true, true),
        CascadeAction::RedrawStaticCopyDynamic
    );
    // Row 3: Valid, !prev_dyn, !curr_dyn -> Reuse final depth.
    assert_eq!(
        CascadeAction::resolve(true, false, false),
        CascadeAction::ReuseFinal
    );
    // Row 4: Valid, !prev_dyn, curr_dyn -> Copy + Dynamic Load.
    assert_eq!(
        CascadeAction::resolve(true, false, true),
        CascadeAction::CopyThenDynamic
    );
    // Row 5: Valid, prev_dyn, curr_dyn -> Copy + Dynamic Load.
    assert_eq!(
        CascadeAction::resolve(true, true, true),
        CascadeAction::CopyThenDynamic
    );
    // Row 6: Valid, prev_dyn, !curr_dyn -> Copy static to clear stale dynamic shadow.
    assert_eq!(
        CascadeAction::resolve(true, true, false),
        CascadeAction::CopyStaticOnly
    );
    assert!(!CascadeAction::CopyStaticOnly.needs_static_redraw());
    assert!(CascadeAction::CopyStaticOnly.needs_copy());
    assert!(!CascadeAction::CopyStaticOnly.needs_dynamic_overlay());
}

#[test]
fn exhausted_or_nonfinite_shadow_margins_cannot_fit() {
    let corners = [
        Vec3::X,
        Vec3::NEG_X,
        Vec3::Y,
        Vec3::NEG_Y,
        Vec3::Z,
        Vec3::NEG_Z,
        Vec3::ZERO,
        Vec3::ZERO,
    ];
    let fit = |margin| {
        fit_static_cascade(
            corners,
            Mat4::IDENTITY,
            &[],
            StaticFit {
                resolution: 32,
                margin,
                absolute_origin: [0.; 3],
                guard_band: 0.15,
                snap_texels: 1,
                origin: Vec3::ZERO,
                world_origin_offset: [0; 3],
            },
        )
    };
    assert!(fit(3.).is_some());
    for margin in [
        -4.,
        -0.01,
        15.75,
        16.,
        17.,
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
    ] {
        assert!(fit(margin).is_none(), "margin={margin:?}");
    }
    assert!(
        fit_static_cascade(
            corners,
            Mat4::IDENTITY,
            &[],
            StaticFit {
                resolution: 32,
                margin: 3.,
                absolute_origin: [0.; 3],
                guard_band: 0.15,
                snap_texels: 1,
                origin: Vec3::NAN,
                world_origin_offset: [0; 3],
            },
        )
        .is_none()
    );
}

#[test]
fn static_shadow_keys_ignore_signed_zero_but_preserve_changes() {
    let key = |zero| {
        stable_feature_key(&crate::ShadowStability::Stable {
            revision: 7,
            bounds: Aabb3d::new(Vec3::new(zero, -1., zero), Vec3::new(1., zero, 1.)).unwrap(),
        })
    };
    assert_eq!(key(-0.), key(0.));
    assert_ne!(key(0.), key(0.25));
    assert_eq!(origin_key([-0., 1., -0.]), origin_key([0., 1., 0.]));
    assert_ne!(origin_key([0.; 3]), origin_key([f64::EPSILON; 3]));
}

#[test]
fn e04_static_keys_survive_drs_and_count_real_invalidations() {
    let initial = (9, ViewVisibility::default(), origin_key([0.; 3]));
    for width in [1920, 960, 1440, 960, 1920] {
        let bias = (width as f32 / 1920.).log2() - 1.;
        assert!((width as f32 * (-bias).exp2() - 3840.).abs() < 0.001);
        let reason = static_change(&initial, &initial);
        assert_eq!(reason_counts([reason; CASCADE_COUNT]).iter().sum::<u8>(), 0);
        assert_eq!(
            CascadeAction::resolve(reason.is_none(), false, false),
            CascadeAction::ReuseFinal
        );
    }
    let mut changed = initial.clone();
    changed.0 += 1;
    assert_eq!(
        reason_counts([static_change(&initial, &changed); CASCADE_COUNT])
            [CascadeRedraw::Casters as usize],
        CASCADE_COUNT as u8
    );
    changed.2 = origin_key([50000., 0., 0.]);
    assert_eq!(
        static_change(&initial, &changed),
        Some(CascadeRedraw::Origin)
    );
}

#[test]
fn anchored_cadence_truth_table_preempts_rigid_and_clears_both_departures() {
    use CascadeAction::*;
    for valid in [false, true] {
        for was_rigid in [false, true] {
            for was_anchored in [false, true] {
                for rigid in [false, true] {
                    for anchored in [false, true] {
                        for interval in 1..=8 {
                            for ticks in 0..=8 {
                                let action = CascadeAction::resolve_with_cadence(
                                    valid,
                                    (was_rigid, was_anchored),
                                    (rigid, anchored),
                                    ticks,
                                    interval,
                                );
                                let expected =
                                    match (valid, rigid, anchored, was_rigid, was_anchored) {
                                        (false, false, false, _, _) => RedrawStaticThenCopy,
                                        (false, _, _, _, _) => RedrawStaticCopyDynamic,
                                        (true, false, false, false, false) => ReuseFinal,
                                        (true, false, false, _, _) => CopyStaticOnly,
                                        (true, false, true, false, true)
                                            if ticks < interval - 1 =>
                                        {
                                            ReuseFinal
                                        }
                                        _ => CopyThenDynamic,
                                    };
                                assert_eq!(action, expected);
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn static_environment_tracks_phenology_and_surface_but_excludes_wind() {
    use nara_scene::EnvironmentFrame3d;
    let summer = EnvironmentFrame3d::from_cyclic_phase(1.);
    let key = env_static_key(summer);
    let mut windy = summer;
    windy.wind.speed += 2.;
    windy.wind_phase = nara_scene::WindPhase3d::at_time(&windy.wind, 15.);
    assert_eq!(key, env_static_key(windy));
    assert_ne!(
        key,
        env_static_key(EnvironmentFrame3d::from_cyclic_phase(3.))
    );
    for change in [
        |e: &mut EnvironmentFrame3d| e.surface_targets.snow = 1.,
        |e: &mut EnvironmentFrame3d| e.surface_targets.wetness = 1.,
        |e: &mut EnvironmentFrame3d| e.surface_targets.frost = 1.,
        |e: &mut EnvironmentFrame3d| e.surface_targets.litter = 1.,
        |e: &mut EnvironmentFrame3d| e.moisture = 1.,
        |e: &mut EnvironmentFrame3d| e.precipitation = 1.,
        |e: &mut EnvironmentFrame3d| e.temperature_c = -2.,
        |e: &mut EnvironmentFrame3d| e.cyclic_phase += 0.1,
        |e: &mut EnvironmentFrame3d| e.climate_weights[1] = 0.,
    ] {
        let mut changed = summer;
        change(&mut changed);
        assert_ne!(env_static_key(changed), key);
    }
}
