use std::time::Duration;

use nara_app::{App, VirtualTime};
use nara_core::{Affine3A, Vec2, Vec3};
use nara_ecs::{ChildOf, Disabled, World};
use nara_render_data_3d::world3d::Gerstner;
use nara_scene::{
    FloatingOrigin3d, FloatingOriginSettings3d, WorldOriginOffset3d,
    spatial::{GlobalTransform, OriginExempt, SpatialPlugin, Transform},
};

use crate::gpu::Surface;

use super::{Water3d, foam::FoamPosePath, water_elapsed_from_time};

#[test]
fn water_fragment_variants_take_both_footprints_before_divergence() {
    use crate::shader::builtin::{WATER_3D, WATER_CUSTOM, WATER_REACTIVE};
    use naga::{DerivativeAxis, Expression, ShaderStage, Statement};
    use nara_pbr_shader::binding_budget::assert_webgpu_core;

    // Naga 30 disables fragment uniformity diagnostics. In addition to full
    // validation and binding reflection, inspect the straight-line IR prefix
    // from each fragment entry down to the shared wave sampler.
    fn prefix(function: &naga::Function) -> impl Iterator<Item = &Statement> {
        function.body.iter().take_while(|statement| {
            matches!(
                statement,
                Statement::Emit(_) | Statement::Call { .. } | Statement::Store { .. }
            )
        })
    }

    for (name, source, fragment, expected_entries) in [
        ("water", WATER_3D(), "fs_main", 2),
        ("custom", WATER_CUSTOM(), "fs_main", 2),
        ("reactive", WATER_REACTIVE(), "fs_reactive", 3),
    ] {
        let entries = assert_webgpu_core(name, source, false);
        assert_eq!(entries.len(), expected_entries);
        let module = naga::front::wgsl::parse_str(source).unwrap();
        let mut caller = &module
            .entry_points
            .iter()
            .find(|entry| entry.stage == ShaderStage::Fragment && entry.name == fragment)
            .unwrap()
            .function;
        let path = if fragment == "fs_main" {
            &["sample_water", "sample_water_waves"][..]
        } else {
            &["sample_water_waves"][..]
        };
        for &callee in path {
            caller = prefix(caller)
                .find_map(|statement| match statement {
                    Statement::Call { function, .. }
                        if module.functions[*function].name.as_deref() == Some(callee) =>
                    {
                        Some(&module.functions[*function])
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("{name}: expected unconditional call to {callee}"));
        }
        let mut axes = Vec::new();
        for statement in prefix(caller) {
            if let Statement::Emit(range) = statement {
                for handle in range.clone() {
                    if let Expression::Derivative { axis, .. } = caller.expressions[handle] {
                        axes.push(axis);
                    }
                }
            }
        }
        let total_derivatives = caller
            .expressions
            .iter()
            .filter(|(_, expr)| matches!(expr, Expression::Derivative { .. }))
            .count();
        assert_eq!(
            total_derivatives,
            axes.len(),
            "{name}: derivatives must not appear after divergence in sample_water_waves"
        );
        for axis in [DerivativeAxis::X, DerivativeAxis::Y] {
            assert_eq!(axes.iter().filter(|&&a| a == axis).count(), 2, "{name}");
        }
    }
}

#[test]
fn water_visible_slopes_preserve_overhead_views_and_grazing_transmission() {
    for height in [0.0_f32, 0.04, 0.05, 0.09, 0.15, 0.4, 0.6, 0.75, 0.8, 1.0] {
        let v = Vec3::new(0.0, height, (1.0 - height * height).sqrt());
        let t = ((height - 0.25) / 0.5).clamp(0.0, 1.0);
        let grazing = 1.0 - t * t * (3.0 - 2.0 * t);
        let floor_ndv = (0.2 * height).min(0.05);
        for slope in (-150..=150)
            .map(|step| step as f32 * 0.001)
            .chain([-3.0, -1.5, -1.2, -1.0, 1.0, 1.5, 3.0])
        {
            let n = Vec3::new(0.15, 1.0, slope).normalize();
            let ndv = n.dot(v);
            let deficit = height - ndv;
            let margin = 0.2 * height;
            let mut blend = if grazing > 0.0 && deficit > margin {
                grazing * (1.0 - margin / deficit).powi(2)
            } else {
                0.0
            };
            if ndv < floor_ndv && deficit > 0.0 {
                blend = blend.max((floor_ndv - ndv) / deficit);
            }
            let visible = if blend > 0.0 {
                n.lerp(Vec3::Y, blend.clamp(0.0, 1.0)).normalize()
            } else {
                n
            };
            if height >= 0.75 && ndv >= floor_ndv {
                assert_eq!(visible, n);
            }
            if height > 0.0 {
                assert!(
                    visible.dot(v) >= floor_ndv - 1e-6,
                    "height={height} slope={slope} visible.v={}",
                    visible.dot(v)
                );
            }
            if height <= 0.25 {
                assert!(visible.dot(v) >= 0.6 * height - 1e-6);
            }
            let mut ray = (-v).reflect(visible);
            let clamped = ray.y < 0.0;
            if clamped {
                let horizon_fallback = (-v + height * Vec3::Y).normalize_or(Vec3::Y);
                ray = (ray - ray.y * Vec3::Y).normalize_or(horizon_fallback);
                assert!(
                    ray.y.abs() < 1e-5,
                    "height={height} slope={slope} ray={ray:?}"
                );
            }
            assert!(ray.is_normalized() && ray.y >= -1e-6);
        }
    }
    // Antipodal downward reflection (reflect(-v, n) == -up) must clamp to the horizon, not zenith.
    let v = Vec3::new(0.0, 0.75, (1.0_f32 - 0.75 * 0.75).sqrt());
    let horizon_fallback = (-v + v.y * Vec3::Y).normalize_or(Vec3::Y);
    let ray = Vec3::NEG_Y;
    let clamped = (ray - ray.y * Vec3::Y).normalize_or(horizon_fallback);
    assert!(clamped.is_normalized() && clamped.y.abs() < 1e-6);
}

#[test]
fn river_foam_mean_matches_resolved_crest_coverage() {
    use std::f32::consts::PI;
    for step in 0..=100 {
        let amplitude = 0.32 + 0.68 * step as f32 / 100.0;
        let coverage = |phase: f32| {
            let t = ((amplitude * phase.cos() - 0.64) / 0.32).clamp(0.0, 1.0);
            t * t * (3.0 - 2.0 * t)
        };
        let average = |arc: f32, count: usize| {
            (0..count)
                .map(|i| coverage(arc * (i as f32 + 0.5) / count as f32))
                .sum::<f32>()
                * arc
                / (PI * count as f32)
        };
        let arc = (0.64 / amplitude).min(1.0).acos();
        assert!((average(arc, 4) - average(PI, 4096)).abs() < 0.0005);
    }
}

#[test]
fn water_and_fft_shader_buffer_layouts_match_rust() {
    use crate::shader::builtin::{FFT_OCEAN_3D, WATER_3D};

    fn check(module: &naga::Module, binding: u32, size: usize, offsets: &[u32]) {
        let global = module
            .global_variables
            .iter()
            .map(|(_, global)| global)
            .find(|global| {
                global
                    .binding
                    .is_some_and(|slot| slot.group == 0 && slot.binding == binding)
            })
            .unwrap();
        let mut layout = &module.types[global.ty].inner;
        if let naga::TypeInner::Array { base, stride, .. } = *layout {
            assert_eq!(stride as usize, size);
            layout = &module.types[base].inner;
        }
        let naga::TypeInner::Struct { members, span } = layout else {
            panic!("expected a struct at binding {binding}");
        };
        assert_eq!(*span as usize, size);
        assert!(
            members
                .iter()
                .map(|member| member.offset)
                .eq(offsets.iter().copied())
        );
    }

    let water = naga::front::wgsl::parse_str(WATER_3D()).unwrap();
    let fft = naga::front::wgsl::parse_str(FFT_OCEAN_3D()).unwrap();
    check(
        &water,
        0,
        size_of::<super::WaterUniform>(),
        &[
            0,
            64,
            112,
            160,
            192,
            208,
            224,
            240,
            288,
            448,
            464,
            480,
            496,
            512,
            528,
            544,
            560,
            576,
            592,
            608,
            624,
            640,
            656,
            672,
            688,
            704,
            720,
            736,
            752,
            768,
            784,
            800,
            804,
            808,
            816,
            832,
            848,
            864,
            880,
            std::mem::offset_of!(super::WaterUniform, jitter_pixels) as u32,
            std::mem::offset_of!(super::WaterUniform, planar_region) as u32,
        ],
    );
    check(
        &fft,
        0,
        size_of::<super::ocean::OceanUniform>(),
        &[0, 4, 8, 12, 16, 24, 28, 32, 36, 40, 44, 48, 64],
    );
    check(
        &fft,
        5,
        size_of::<super::foam::FoamUniform>(),
        &[0, 64, 80, 96, 112, 128, 176, 192],
    );
    for (module, binding) in [(&water, 9), (&fft, 11)] {
        check(
            module,
            binding,
            size_of::<crate::interactors::GpuWorldInteractor3d>(),
            &[0, 16, 32, 48],
        );
    }
}

#[test]
fn subpixel_child_edits_invalidate_foam_even_if_the_global_is_unchanged() {
    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let parent = world.spawn(Transform::from_xyz(50_000.0, 0.0, 0.0)).id();
    let node = world.spawn(ChildOf(parent)).id();
    let water = world
        .spawn((
            Water3d::default(),
            ChildOf(node),
            Transform::from_xyz(0.125, 0.0, 0.0),
        ))
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();
    let mut path = FoamPosePath::default();
    let surface = |world: &World| {
        let world_from_local = world.get::<GlobalTransform>(water).unwrap().affine();
        Surface {
            origin_exempt: false,
            entity: water,
            component: Water3d::default(),
            world_from_local,
            local_from_world: world_from_local.inverse(),
        }
    };
    let before = surface(app.world());
    let previous = path.capture(app.world(), &before, WorldOriginOffset3d::default());
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(water)
        .unwrap()
        .translation
        .x += 0.0005;
    app.update_with_delta(Duration::ZERO).unwrap();
    let after = surface(app.world());
    assert_eq!(before.world_from_local, after.world_from_local);
    let current = path.capture(app.world(), &after, WorldOriginOffset3d::default());
    assert!(!previous.matches(current));
}

#[test]
fn paused_foam_under_an_exempt_relay_matches_across_committed_and_skipped_rebases() {
    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<FloatingOriginSettings3d>()
        .rebase_threshold = 1.0;
    let anchor = world.spawn(FloatingOrigin3d).id();
    let relay = world.spawn((OriginExempt, Disabled)).id();
    let water = world
        .spawn((
            Water3d::default(),
            Transform::from_xyz(0.125, 0.0, -2.0),
            ChildOf(relay),
        ))
        .id();
    let mut path = FoamPosePath::default();
    let mut capture = |world: &World| {
        let transform = world.get::<GlobalTransform>(water).unwrap().affine();
        let surface = Surface::new(water, Water3d::default(), transform).unwrap();
        path.capture(world, &surface, *world.resource::<WorldOriginOffset3d>())
    };
    app.update_with_delta(Duration::ZERO).unwrap();
    let first = capture(app.world());
    let mut previous = first;
    for (generation, delta) in [(1, Vec3::X * 16.125), (2, Vec3::NEG_Z * 7.5)] {
        app.world_mut()
            .unwrap()
            .entity_mut(anchor)
            .insert(Transform::from_translation(delta));
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world();
        assert_eq!(world.resource::<VirtualTime>().elapsed, Duration::ZERO);
        assert_eq!(
            world.resource::<WorldOriginOffset3d>().generation,
            generation
        );
        let current = capture(world);
        assert!(previous.matches(current));
        assert!(first.matches(current));
        previous = current;
    }

    app.world_mut()
        .unwrap()
        .entity_mut(relay)
        .remove::<OriginExempt>();
    let movable = capture(app.world());
    assert!(!previous.matches(movable));
}

#[test]
fn sample_recovers_displaced_coordinates_height_normal_and_velocity() {
    let water = Water3d {
        wave_amplitude: 0.3,
        ..Default::default()
    };
    let t = 0.75;
    let xz = Vec2::new(1.3, -0.75);
    let waves = Gerstner::new(&water, t);
    let (point, dx, dz, _) = waves.evaluate(xz);
    let transform = Affine3A::from_translation(Vec3::new(4.0, 3.0, -2.0));
    let world = transform.transform_point3(point);
    let sample = water
        .sample_transformed_surface(transform, Vec2::new(world.x, world.z), t)
        .unwrap();
    assert!((sample.height - world.y).abs() < 1e-5);
    assert!(sample.normal.abs_diff_eq(dz.cross(dx).normalize(), 1e-5));
    let before = Gerstner::new(&water, t - 0.001).evaluate(xz).0;
    let after = Gerstner::new(&water, t + 0.001).evaluate(xz).0;
    assert!(sample.velocity.abs_diff_eq((after - before) / 0.002, 1e-4));
}

#[test]
fn sample_rejects_singular_flattened_transform_and_keeps_extreme_time_finite() {
    let water = Water3d {
        wave_amplitude: 0.3,
        ..Default::default()
    };
    let flattened = Affine3A::from_scale(Vec3::new(1.0, 0.0, 1.0));
    assert!(
        water
            .sample_transformed_surface(flattened, Vec2::ZERO, 1.0)
            .is_none()
    );
    let extreme = water.sample_surface(Vec2::new(2.0, -1.0), f32::MAX);
    assert!(extreme.height.is_finite());
    assert!(extreme.normal.is_finite());
    assert!(extreme.velocity.is_finite());
}

#[test]
fn water_clock_tracks_fixed_time_across_discard_excess_hitches() {
    use std::time::Duration;
    let mut app = nara_app::App::new();
    // Default DiscardExcess drops backlog beyond max_steps_per_frame during a 250ms hitch.
    app.update_with_delta(Duration::from_millis(250)).unwrap();
    let world = app.world();
    let real = *world.resource::<nara_app::RealTime>();
    let fixed = *world.resource::<nara_app::FixedTime>();
    let render = *world.resource::<nara_app::RenderTime>();
    let virtual_time = *world.resource::<nara_app::VirtualTime>();
    let settings = *world.resource::<nara_app::RuntimeTimeSettings>();
    assert!(
        virtual_time.elapsed > fixed.elapsed() + Duration::from_millis(100),
        "expected DiscardExcess hitch gap between virtual and fixed clocks"
    );
    let expected = fixed.elapsed().as_secs_f64() + render.remainder().as_secs_f64();
    let captured = nara_render_core::CapturedRenderTime::new(real, virtual_time, render, settings);
    let actual_captured = water_elapsed_from_time(world, Some(captured));
    let actual_world = water_elapsed_from_time(world, None);
    assert!(
        (actual_captured - expected).abs() < 1e-9,
        "{actual_captured} vs {expected}"
    );
    assert!(
        (actual_world - expected).abs() < 1e-9,
        "{actual_world} vs {expected}"
    );
}

#[test]
fn gerstner_height_matches_periodic_uniform_at_a_million_metres() {
    let waves = Gerstner::new(&Water3d::default(), 5.3);
    let xz = Vec2::new(1_000_000., -915_312.5);
    let mut expected = 0.;
    for (i, direction) in [
        Vec2::new(0.8, 0.6),
        Vec2::new(-0.6, 0.8),
        Vec2::new(0.28, -0.96),
    ]
    .into_iter()
    .enumerate()
    {
        let k = waves.frequency * [1., 1.91, 3.23][i];
        let phase = super::periodic_phase(
            f64::from(waves.phase[i]) - f64::from(k) * direction.as_dvec2().dot(xz.as_dvec2()),
        );
        expected -= phase.sin() * waves.amplitude * [0.55, 0.29, 0.16][i];
    }
    assert!((waves.evaluate(xz).0.y - expected).abs() < 1e-6);
}

#[test]
fn smooth_lee_face_redirection_is_positive_and_preserves_overhead_slopes() {
    let redirect = |n: Vec3, v: Vec3| {
        let nv = n.dot(v);
        (n + v * ((nv * nv + 0.0064).sqrt() - nv)).normalize_or(Vec3::Y)
    };
    let min_ndv = 0.08_f32 / 1.0064_f32.sqrt();
    for height in [0.02_f32, 0.08, 0.25, 0.6, 0.9, 1.0] {
        let v = Vec3::new(0.0, height, (1.0 - height * height).sqrt()).normalize();
        for slope in [-3.0_f32, -1.5, -0.8, -0.2, 0.0, 0.3, 1.2, 3.0] {
            let n = Vec3::new(0.12, 1.0, slope).normalize();
            let redirected = redirect(n, v);
            assert!(redirected.is_normalized());
            assert!(
                redirected.dot(v) >= min_ndv - 1e-5,
                "height={height} slope={slope} ndv={}",
                redirected.dot(v)
            );
            assert!(redirected.y >= -1e-6);
            // Overhead front-facing slopes remain within O(epsilon^2) of the authored normal.
            if height >= 0.9 && n.dot(v) >= 0.85 {
                assert!(
                    redirected.distance(n) < 0.01,
                    "overhead distortion too large: {}",
                    redirected.distance(n)
                );
            }
        }
    }
    // Check C-infinity continuity across the grazing horizon nv = 0.
    let v = Vec3::new(0.0, 0.1, (1.0_f32 - 0.01).sqrt()).normalize();
    let n_neg = Vec3::new(0.0, 0.9949874, -0.1005).normalize();
    let n_pos = Vec3::new(0.0, 0.9949874, -0.0995).normalize();
    assert!(n_neg.dot(v) < 0.0 && n_pos.dot(v) > 0.0);
    assert!(redirect(n_neg, v).distance(redirect(n_pos, v)) < 0.002);
}

#[test]
fn tma_fetch_swell_and_quality_tier_gating() {
    use nara_render_data::RenderQualityTier;
    use nara_render_data_3d::{OceanSpectrumConfig, WaterWaveModel};

    // Shorter fetch raises JONSWAP peak frequency (shorter dominant wavelength).
    let long_fetch = OceanSpectrumConfig {
        fetch_km: 500.0,
        wind_speed: 12.0,
        patch_size: 256.0,
        ..Default::default()
    };
    let short_fetch = OceanSpectrumConfig {
        fetch_km: 5.0,
        ..long_fetch
    };
    let (peak_long, alpha_long) = long_fetch.peak_and_alpha();
    let (peak_short, alpha_short) = short_fetch.peak_and_alpha();
    assert!(
        peak_short > peak_long * 1.5 && alpha_short > alpha_long,
        "fetch must shift peak ({peak_long} -> {peak_short}) and alpha ({alpha_long} -> {alpha_short})"
    );

    // Finite-depth TMA attenuates long swell in shallow water compared to deep ocean.
    let deep =
        Water3d::default().with_wave_model(WaterWaveModel::FftSpectrum(OceanSpectrumConfig {
            water_depth: 1000.0,
            wind_speed: 14.0,
            patch_size: 128.0,
            ..Default::default()
        }));
    let shallow =
        Water3d::default().with_wave_model(WaterWaveModel::FftSpectrum(OceanSpectrumConfig {
            water_depth: 1.5,
            wind_speed: 14.0,
            patch_size: 128.0,
            ..Default::default()
        }));
    let rms = |w: Water3d| {
        let eval = w.prepare_surface(Affine3A::IDENTITY, None).unwrap();
        let sum: f32 = (0..64)
            .map(|i| {
                let p = Vec2::new(i as f32 * 1.7, i as f32 * -1.3);
                eval.evaluate(p, 1.0).unwrap().1.height.powi(2)
            })
            .sum();
        (sum / 64.0).sqrt()
    };
    assert!(
        rms(shallow) < rms(deep) * 0.8,
        "TMA shallow water must attenuate long swell: shallow={} deep={}",
        rms(shallow),
        rms(deep)
    );

    // Secondary remote crossing swell produces waves even at zero local wind.
    let calm_with_swell =
        Water3d::default().with_wave_model(WaterWaveModel::FftSpectrum(OceanSpectrumConfig {
            wind_speed: 0.0,
            swell_strength: 1.0,
            swell_wavelength: 32.0,
            ..Default::default()
        }));
    assert!(
        rms(calm_with_swell) > 0.05,
        "remote crossing swell must displace surface even at wind_speed == 0"
    );

    // Quality tier Low disables vertex wave self-shadowing; higher tiers preserve it.
    assert!(!Water3d::for_quality_tier(RenderQualityTier::Low).wave_self_shadow);
    assert!(Water3d::for_quality_tier(RenderQualityTier::Medium).wave_self_shadow);
    assert!(Water3d::for_quality_tier(RenderQualityTier::High).wave_self_shadow);
    assert!(Water3d::for_quality_tier(RenderQualityTier::Ultra).wave_self_shadow);
}
