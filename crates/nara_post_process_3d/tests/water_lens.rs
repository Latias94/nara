//! RTX 4090 GPU verification suite for `WaterLensPass3d` & `WaterLensCommits`:
//! - Split-screen curved Catmull-Rom meniscus at 0° and 45° camera roll + exact passthrough outside band
//! - Wet-lens emergence droplets/rivulets decay over time
//! - `CameraLightingCut3d` instant reset to exact dry baseline
//! - `CompactTbdr` auto-off without explicit `WaterLensSettings3d`
//! - 0 steady-state bind-groups / textures + visual PNG captures

#![cfg(not(target_family = "wasm"))]

use std::{f32::consts::FRAC_PI_4, path::PathBuf, time::Duration};

use nara_app::{App, FixedTime};
use nara_asset::AssetPlugin;
use nara_core::{Color, Quat, Vec3};
use nara_ecs::World;
use nara_post_process_3d::{PostProcess3dPlugin, WaterLensBindingStats, WaterLensSettings3d};
use nara_render_3d::{
    AmbientLight, Camera, CameraLightingCut3d, CameraProjection, DirectionalLight, Mesh3d,
    Render3dCorePlugin, RenderLayers, RenderScalePolicy, StandardMaterial, TemporalUpscaler,
    geometry,
};
use nara_render_core::{
    Extent2d, RenderPlugin, RenderTarget, ViewportRect,
    gpu::{
        BloomSettings, GpuContext, RenderBudgetPreset, RenderFrameOutput, RenderMemoryBudget,
        post_process::HdrSettings,
    },
};
use nara_render_data_3d::{Water3d, WaterWaveModel};
use nara_render_host::{
    OffscreenRunner, OffscreenRunnerBuilder, OffscreenRunnerConfig, write_rgba8_png,
};
use nara_scene::spatial::{SpatialPlugin, Transform};

fn capture_dir() -> Option<PathBuf> {
    std::env::var_os("NARA_WATER2A_CAPTURE_DIR").map(PathBuf::from)
}

fn save_capture(name: &str, width: u32, height: u32, rgba: &[u8]) {
    if let Some(dir) = capture_dir() {
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        write_rgba8_png(&path, width, height, rgba).unwrap();
        eprintln!("Saved Water-2A capture: {}", path.display());
    }
}

fn request_gpu() -> GpuContext {
    let backends = match std::env::var("WGPU_BACKEND").as_deref() {
        Ok("dx12") => wgpu::Backends::DX12,
        Ok("metal") => wgpu::Backends::METAL,
        Ok("vulkan") => wgpu::Backends::VULKAN,
        _ if cfg!(target_os = "macos") => wgpu::Backends::METAL,
        _ => wgpu::Backends::VULKAN,
    };
    OffscreenRunner::request_gpu(Some(backends), None).expect("native GPU adapter")
}

fn build_runner(extent: Extent2d) -> OffscreenRunnerBuilder {
    let gpu = request_gpu();
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        RenderPlugin::default(),
        nara_post_process::PostProcessPlugin,
        Render3dCorePlugin,
        PostProcess3dPlugin,
    ))
    .unwrap();
    OffscreenRunner::builder(gpu, app, extent, OffscreenRunnerConfig::default()).unwrap()
}

fn cuboid(
    size: Vec3,
    translation: Vec3,
    color: Color,
    roughness: f32,
) -> (Mesh3d, Transform, StandardMaterial) {
    (
        Mesh3d::from_mesh(geometry::cuboid(size).unwrap()),
        Transform::from_translation(translation),
        StandardMaterial::matte(color, roughness),
    )
}

fn change(runner: &mut OffscreenRunner, f: impl FnOnce(&mut World)) {
    let outcome = runner
        .runtime_mut()
        .with_driver_scope(|scope| scope.with_world_mut(f))
        .unwrap();
    assert!(outcome.post_operation_fault.is_none());
}

fn step_frame(runner: &mut OffscreenRunner, dt: Duration) -> RenderFrameOutput {
    runner.step(dt).unwrap()
}

fn mean_abs_diff(a: &[u8], b: &[u8]) -> f32 {
    assert_eq!(a.len(), b.len());
    let mut sum = 0.0f64;
    let mut count = 0u64;
    for (pa, pb) in a.as_chunks::<4>().0.iter().zip(b.as_chunks::<4>().0.iter()) {
        for c in 0..3 {
            sum += (f64::from(pa[c]) - f64::from(pb[c])).abs() / 255.0;
            count += 1;
        }
    }
    (sum / count.max(1) as f64) as f32
}

fn region_mean_abs_diff(a: &[u8], b: &[u8], width: u32, x0: u32, y0: u32, x1: u32, y1: u32) -> f32 {
    let mut sum = 0.0f64;
    let mut count = 0u64;
    for y in y0..y1 {
        for x in x0..x1 {
            let i = ((y * width + x) * 4) as usize;
            for c in 0..3 {
                sum += (f64::from(a[i + c]) - f64::from(b[i + c])).abs() / 255.0;
                count += 1;
            }
        }
    }
    (sum / count.max(1) as f64) as f32
}

fn region_max_pixel_diff(a: &[u8], b: &[u8], width: u32, x0: u32, y0: u32, x1: u32, y1: u32) -> u8 {
    let mut max_diff = 0u8;
    for y in y0..y1 {
        for x in x0..x1 {
            let i = ((y * width + x) * 4) as usize;
            for c in 0..3 {
                max_diff = max_diff.max(a[i + c].abs_diff(b[i + c]));
            }
        }
    }
    max_diff
}

fn populate_coastal_scene(world: &mut World) {
    world.spawn(AmbientLight {
        color: Color::rgb(0.45, 0.62, 0.85),
        intensity: 0.45,
    });
    world.spawn((
        DirectionalLight {
            color: Color::rgb(1.0, 0.94, 0.82),
            intensity: 4.5,
            shadows_enabled: false,
        },
        Transform::from_rotation(Quat::from_rotation_y(0.35) * Quat::from_rotation_x(-0.65)),
    ));

    // Harbor lighthouse with red/white bands so refraction across meniscus & droplets is unmistakably visible!
    world.spawn(cuboid(
        Vec3::new(1.8, 9.0, 1.8),
        Vec3::new(-3.2, 2.5, -12.0),
        Color::rgb(0.92, 0.90, 0.86),
        0.7,
    ));
    for y in [1.2f32, 3.8, 6.2] {
        world.spawn(cuboid(
            Vec3::new(1.9, 1.2, 1.9),
            Vec3::new(-3.2, y, -12.0),
            Color::rgb(0.82, 0.16, 0.14),
            0.65,
        ));
    }
    // Warm sunlit pier & wooden pilings extending down below waterline.
    world.spawn(cuboid(
        Vec3::new(16.0, 0.6, 3.0),
        Vec3::new(3.5, 0.9, -9.0),
        Color::rgb(0.55, 0.38, 0.24),
        0.8,
    ));
    for x in [-1.5f32, 1.5, 4.5, 7.5] {
        world.spawn(cuboid(
            Vec3::new(0.8, 6.0, 0.8),
            Vec3::new(x, -1.6, -9.0),
            Color::rgb(0.32, 0.24, 0.18),
            0.85,
        ));
    }
    // Turquoise-lit seabed below water.
    world.spawn(cuboid(
        Vec3::new(60.0, 0.5, 60.0),
        Vec3::new(0.0, -3.5, -8.0),
        Color::rgb(0.14, 0.56, 0.52),
        0.9,
    ));
}

#[test]
#[ignore = "requires a native Vulkan or DX12 adapter"]
fn meniscus_split_45_degree_roll_and_exact_passthrough() {
    let extent = Extent2d::new(640, 360).unwrap();
    let mut builder = build_runner(extent);
    let primary = builder.primary_image();
    let cam_id;
    {
        let world = builder.app_mut().world_mut().unwrap();
        populate_coastal_scene(world);
        world.spawn((
            Water3d {
                infinite_ocean: true,
                wave_model: WaterWaveModel::Gerstner,
                wave_amplitude: 0.035,
                wave_frequency: 1.4,
                ..Default::default()
            },
            Transform::IDENTITY,
        ));
        cam_id = world
            .spawn((
                Camera {
                    target: RenderTarget::Image(primary.image()),
                    projection: CameraProjection::Perspective {
                        fov_y: 0.95,
                        near: 0.15,
                        far: Some(120.0),
                    },
                    clear_color: Some(Color::rgb(0.28, 0.56, 0.86)),
                    viewport_clear: true,
                    ..Camera::pbr_3d()
                },
                HdrSettings::default(),
                BloomSettings::default(),
                WaterLensSettings3d {
                    meniscus_thickness_px: 20.0,
                    meniscus_refraction: 0.55,
                    meniscus_chromatic_aberration: 0.45,
                    meniscus_lip_highlight: 1.4,
                    wet_lens_enabled: false,
                    ..Default::default()
                },
                Transform::from_translation(Vec3::new(0.0, 0.0, 0.0))
                    .looking_at(Vec3::new(0.0, 0.0, -10.0), Vec3::Y),
            ))
            .id();
    }

    let mut runner = builder.start().unwrap();
    // 1. Render straddling with meniscus enabled (0° roll) + save visual verification capture!
    let out_on = step_frame(&mut runner, Duration::from_secs_f64(0.8));
    let with_meniscus = runner.readback_target(&out_on, primary.image()).unwrap();
    save_capture(
        "tideport_straddling_meniscus.png",
        extent.width,
        extent.height,
        &with_meniscus,
    );

    // 2. Render identical frame with meniscus disabled as baseline.
    change(&mut runner, |world| {
        world
            .get_mut::<WaterLensSettings3d>(cam_id)
            .unwrap()
            .meniscus_enabled = false;
    });
    let out_off = step_frame(&mut runner, Duration::ZERO);
    let without_meniscus = runner.readback_target(&out_off, primary.image()).unwrap();

    // Center meniscus band must clearly differ (lip highlight + TIR belly + refraction),
    // while far top & far bottom (|m| >= 1) must be exact passthrough!
    let band_diff = region_mean_abs_diff(
        &with_meniscus,
        &without_meniscus,
        extent.width,
        80,
        145,
        560,
        215,
    );
    let far_top_max = region_max_pixel_diff(
        &with_meniscus,
        &without_meniscus,
        extent.width,
        80,
        4,
        560,
        50,
    );
    let far_bot_max = region_max_pixel_diff(
        &with_meniscus,
        &without_meniscus,
        extent.width,
        80,
        310,
        560,
        356,
    );
    eprintln!(
        "Meniscus 0 deg: band_diff={band_diff:.4}, far_top_max={far_top_max}, far_bot_max={far_bot_max}"
    );
    assert!(
        band_diff > 0.025,
        "expected strong meniscus optical band at waterline, got {band_diff:.4}"
    );
    assert_eq!(
        far_top_max, 0,
        "expected exact per-pixel passthrough far above meniscus band (|m| >= 1)"
    );
    assert_eq!(
        far_bot_max, 0,
        "expected exact per-pixel passthrough far below meniscus band (|m| >= 1)"
    );

    // 3. Verify 45° roll: diagonal meniscus runs across center, far corner stays passthrough.
    change(&mut runner, |world| {
        world
            .get_mut::<WaterLensSettings3d>(cam_id)
            .unwrap()
            .meniscus_enabled = true;
        let rolled_up = Quat::from_rotation_z(FRAC_PI_4) * Vec3::Y;
        *world.get_mut::<Transform>(cam_id).unwrap() = Transform::from_translation(Vec3::ZERO)
            .looking_at(Vec3::new(0.0, 0.0, -10.0), rolled_up);
    });
    let out_roll_on = step_frame(&mut runner, Duration::ZERO);
    let roll_on = runner
        .readback_target(&out_roll_on, primary.image())
        .unwrap();
    change(&mut runner, |world| {
        world
            .get_mut::<WaterLensSettings3d>(cam_id)
            .unwrap()
            .meniscus_enabled = false;
    });
    let out_roll_off = step_frame(&mut runner, Duration::ZERO);
    let roll_off = runner
        .readback_target(&out_roll_off, primary.image())
        .unwrap();
    let diag_center_diff =
        region_mean_abs_diff(&roll_on, &roll_off, extent.width, 260, 140, 380, 220);
    let corner_max = region_max_pixel_diff(&roll_on, &roll_off, extent.width, 570, 4, 636, 48);
    eprintln!(
        "Meniscus 45 deg roll: diag_center={diag_center_diff:.4}, far_corner_max={corner_max}"
    );
    assert!(
        diag_center_diff > 0.02,
        "expected 45 deg rolled meniscus along diagonal center, got {diag_center_diff:.4}"
    );
    assert_eq!(
        corner_max, 0,
        "expected exact per-pixel passthrough in far corner outside 45 deg rolled meniscus"
    );
}

#[test]
#[ignore = "requires a native Vulkan or DX12 adapter"]
fn wet_lens_emergence_decay_lighting_cut_instant_reset_and_zero_steady_alloc() {
    let extent = Extent2d::new(640, 360).unwrap();
    let mut builder = build_runner(extent);
    let primary = builder.primary_image();
    let stats = WaterLensBindingStats::default();
    let cam_id;
    {
        let world = builder.app_mut().world_mut().unwrap();
        world.insert_resource(stats.clone());
        populate_coastal_scene(world);
        world.spawn((
            Water3d {
                infinite_ocean: true,
                wave_amplitude: 0.0,
                ..Default::default()
            },
            Transform::IDENTITY,
        ));
        cam_id = world
            .spawn((
                Camera {
                    target: RenderTarget::Image(primary.image()),
                    projection: CameraProjection::Perspective {
                        fov_y: 0.95,
                        near: 0.15,
                        far: Some(120.0),
                    },
                    clear_color: Some(Color::rgb(0.28, 0.56, 0.86)),
                    viewport_clear: true,
                    ..Camera::pbr_3d()
                },
                HdrSettings::default(),
                BloomSettings::default(),
                WaterLensSettings3d {
                    wet_lens_intensity: 1.0,
                    wet_lens_duration_s: 4.0,
                    wet_lens_refraction: 0.55,
                    ..Default::default()
                },
                // Start cleanly dry at y = +2.2 to capture the exact dry baseline!
                Transform::from_translation(Vec3::new(0.0, 2.2, 0.0))
                    .looking_at(Vec3::new(0.0, 1.8, -10.0), Vec3::Y),
            ))
            .id();
    }

    let mut runner = builder.start().unwrap();
    // 1. Clean dry baseline (wetness == 0 -> pass skipped via empty view_scope!).
    let out_dry = step_frame(&mut runner, FixedTime::DEFAULT_TIMESTEP);
    let dry_baseline = runner.readback_target(&out_dry, primary.image()).unwrap();
    assert_eq!(
        stats.created(),
        0,
        "dry view with wetness == 0 must skip WaterLensPass3d completely"
    );

    // 2. Dive underwater (y = -2.0) so WetLensTracker commits was_submerged = true.
    change(&mut runner, |world| {
        *world.get_mut::<Transform>(cam_id).unwrap() =
            Transform::from_translation(Vec3::new(0.0, -2.0, 0.0))
                .looking_at(Vec3::new(0.0, -2.0, -10.0), Vec3::Y);
    });
    let _ = step_frame(&mut runner, Duration::from_secs_f64(0.5));

    // 3. Emerge back to y = +2.2 (same exact pose as dry_baseline!) -> wet-lens droplets & rivulets!
    change(&mut runner, |world| {
        *world.get_mut::<Transform>(cam_id).unwrap() =
            Transform::from_translation(Vec3::new(0.0, 2.2, 0.0))
                .looking_at(Vec3::new(0.0, 1.8, -10.0), Vec3::Y);
    });
    let out_early = step_frame(&mut runner, Duration::from_secs_f64(0.25));
    let wet_early = runner.readback_target(&out_early, primary.image()).unwrap();
    save_capture(
        "tideport_wet_lens_emergence.png",
        extent.width,
        extent.height,
        &wet_early,
    );
    let diff_early = mean_abs_diff(&wet_early, &dry_baseline);

    // 4. Advance time by 1.5s -> wetness decays visibly AND 0 steady bind-groups/textures created!
    let _ = step_frame(&mut runner, Duration::from_secs_f64(0.2));
    let bg_before = stats.created();
    let out_mid = step_frame(&mut runner, Duration::from_secs_f64(1.3));
    let bg_after = stats.created();
    let wet_mid = runner.readback_target(&out_mid, primary.image()).unwrap();
    let diff_mid = mean_abs_diff(&wet_mid, &dry_baseline);

    eprintln!(
        "Wet-lens decay: early_diff={diff_early:.4}, mid_diff={diff_mid:.4}, steady_bg_delta={}, steady_tex={}",
        bg_after - bg_before,
        out_mid.report.work.created_texture_calls
    );
    assert!(
        diff_early > 0.006,
        "expected visible wet-lens refraction/glints upon emergence, got {diff_early:.4}"
    );
    assert!(
        diff_mid < diff_early && diff_mid > 0.0,
        "expected monotonic wet-lens decay over time: early={diff_early:.4}, mid={diff_mid:.4}"
    );
    assert_eq!(
        bg_after - bg_before,
        0,
        "expected 0 steady-state WaterLensPass3d bind groups created"
    );
    assert_eq!(
        out_mid.report.work.created_texture_calls, 0,
        "expected 0 steady-state textures created"
    );

    // 5. Insert CameraLightingCut3d -> instant hard reset to exact dry baseline!
    change(&mut runner, |world| {
        world
            .entity_mut(cam_id)
            .insert(CameraLightingCut3d::default());
    });
    let out_cut = step_frame(&mut runner, Duration::from_secs_f64(0.1));
    let after_cut = runner.readback_target(&out_cut, primary.image()).unwrap();
    let diff_after_cut = mean_abs_diff(&after_cut, &dry_baseline);
    eprintln!("Wet-lens after CameraLightingCut3d: diff={diff_after_cut:.6}");
    assert!(
        diff_after_cut < 1e-3,
        "expected CameraLightingCut3d to instantly reset wet-lens to dry baseline, got {diff_after_cut:.6}"
    );

    // 6. Verify CompactTbdr auto-off without explicit WaterLensSettings3d!
    change(&mut runner, |world| {
        world.insert_resource(RenderMemoryBudget::for_preset(
            RenderBudgetPreset::CompactTbdr,
        ));
        world.entity_mut(cam_id).remove::<WaterLensSettings3d>();
        *world.get_mut::<Transform>(cam_id).unwrap() =
            Transform::from_translation(Vec3::new(0.0, -2.0, 0.0))
                .looking_at(Vec3::new(0.0, -2.0, -10.0), Vec3::Y);
    });
    let _ = step_frame(&mut runner, Duration::from_secs_f64(0.5));
    change(&mut runner, |world| {
        *world.get_mut::<Transform>(cam_id).unwrap() =
            Transform::from_translation(Vec3::new(0.0, 2.2, 0.0))
                .looking_at(Vec3::new(0.0, 1.8, -10.0), Vec3::Y);
    });
    let out_compact = step_frame(&mut runner, Duration::from_secs_f64(0.25));
    let compact_emerge = runner
        .readback_target(&out_compact, primary.image())
        .unwrap();
    let compact_diff = mean_abs_diff(&compact_emerge, &dry_baseline);
    eprintln!("CompactTbdr without explicit settings emergence diff={compact_diff:.6}");
    assert!(
        compact_diff < 1e-3,
        "expected CompactTbdr auto-off without explicit WaterLensSettings3d, got {compact_diff:.6}"
    );
}

#[test]
#[ignore = "requires a native Vulkan or DX12 adapter"]
fn dual_viewport_exclusive_camera_render_layers_and_drs() {
    // P1-10 & P2-12: Two cameras on one target with mutually exclusive Camera.render_layers
    // plus DRS (0.75 render scale). Water exists ONLY on layer 0: Camera A (layer 0) must show
    // the meniscus while Camera B (layer 1) must have exact 0 per-pixel difference!
    let extent = Extent2d::new(640, 360).unwrap();
    // Run two identical runners at Frame 0 (identical TemporalUpscaler Halton jitter phase!)
    // so Camera B (layer 1, excludes water) can be verified for bit-exact `max_pixel_diff == 0`.
    let run_once = |meniscus_on: bool| {
        let mut builder = build_runner(extent);
        let primary = builder.primary_image();
        {
            let world = builder.app_mut().world_mut().unwrap();
            populate_coastal_scene(world);
            world.spawn((
                Water3d {
                    infinite_ocean: true,
                    wave_amplitude: 0.0,
                    render_layers: RenderLayers::layer(0),
                    ..Default::default()
                },
                Transform::IDENTITY,
            ));
            let proj = CameraProjection::Perspective {
                fov_y: 1.0,
                near: 0.2,
                far: Some(120.0),
            };
            world.spawn((
                Camera {
                    target: RenderTarget::Image(primary.image()),
                    viewport: Some(ViewportRect::new(0, 0, 320, 360).unwrap()),
                    order: 0,
                    projection: proj,
                    render_layers: RenderLayers::layer(0),
                    clear_color: Some(Color::rgb(0.28, 0.56, 0.86)),
                    viewport_clear: true,
                    ..Camera::pbr_3d()
                },
                TemporalUpscaler {
                    scale: RenderScalePolicy::Fixed(0.75),
                    ..Default::default()
                },
                HdrSettings::default(),
                WaterLensSettings3d {
                    meniscus_enabled: meniscus_on,
                    meniscus_thickness_px: 16.0,
                    wet_lens_enabled: false,
                    ..Default::default()
                },
                Transform::from_translation(Vec3::ZERO)
                    .looking_at(Vec3::new(0.0, 0.0, -10.0), Vec3::Y),
            ));
            world.spawn((
                Camera {
                    target: RenderTarget::Image(primary.image()),
                    viewport: Some(ViewportRect::new(320, 0, 320, 360).unwrap()),
                    order: 1,
                    projection: proj,
                    render_layers: RenderLayers::layer(1),
                    clear_color: Some(Color::rgb(0.28, 0.56, 0.86)),
                    viewport_clear: true,
                    ..Camera::pbr_3d()
                },
                TemporalUpscaler {
                    scale: RenderScalePolicy::Fixed(0.75),
                    ..Default::default()
                },
                HdrSettings::default(),
                WaterLensSettings3d {
                    meniscus_enabled: true,
                    meniscus_thickness_px: 16.0,
                    wet_lens_enabled: false,
                    ..Default::default()
                },
                Transform::from_translation(Vec3::ZERO)
                    .looking_at(Vec3::new(0.0, 0.0, -10.0), Vec3::Y),
            ));
        }
        let mut runner = builder.start().unwrap();
        let out = step_frame(&mut runner, FixedTime::DEFAULT_TIMESTEP);
        runner.readback_target(&out, primary.image()).unwrap()
    };

    let img_on = run_once(true);
    let img_off = run_once(false);

    let left_band_diff = region_mean_abs_diff(&img_on, &img_off, extent.width, 40, 145, 280, 215);
    let right_max_diff = region_max_pixel_diff(&img_on, &img_off, extent.width, 320, 0, 640, 360);
    eprintln!(
        "Dual-viewport exclusive layers + DRS: left_band_diff={left_band_diff:.4}, right_max_diff={right_max_diff}"
    );
    assert!(
        left_band_diff > 0.02,
        "Camera A (layer 0) must render meniscus under 0.75x DRS, got {left_band_diff:.4}"
    );
    assert_eq!(
        right_max_diff, 0,
        "Camera B (layer 1) must receive zero meniscus/water leak from Camera A"
    );
}
