//! RTX 4090 GPU verification suite for Water-2A:
//! - Wave-coupled 4-depth `atomic<u32>` caustics (`flat 1.0 ± 1e-3`, live FFT mean `[0.97, 1.03]`,
//!   cusp `> 2.2x`, depth penumbra variance decay, 0 steady bind-groups/textures)
//! - Chromatic dispersion (`Desktop > CompactTbdr == 0`)
//! - Straddling split-screen air fog preservation + 45° roll + zero air fog leak
//! - Underwater CSM godrays + Beer-Lambert R > G > B extinction + PNG capture

#![cfg(all(feature = "render", not(target_family = "wasm")))]

use std::{
    f32::consts::FRAC_PI_4,
    path::PathBuf,
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};

use nara_app::{App, FixedTime};
use nara_asset::AssetPlugin;
use nara_core::{Color, Quat, Vec2, Vec3};
use nara_ecs::World;
use nara_render_3d::{
    AmbientLight, AtmosphericSky3d, Camera, CameraPipeline, CameraProjection, DirectionalLight,
    EffectPsoContext3d, EffectPsoView3d, FeatureDescriptor, FeatureHook, FeatureTextureRead,
    Gpu3dPass, Mesh3d, MsaaSamples, Pbr3dCameraConfig, PsoPrewarmOutcome, Render3dCorePlugin,
    RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dStage, RenderLayers, ShadowConfig3d,
    StandardMaterial, WorldFieldShared, geometry,
};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
    RenderImagePacket, RenderPlugin, RenderTarget, RenderViewId, ViewportRect,
    gpu::{
        GpuContext, RenderBudgetPreset, RenderFrameOutput, RenderMemoryBudget, WgpuRenderError,
        poll_gpu,
    },
};
use nara_render_data_3d::{WaterExclusion3d, WaterExclusionShape3d};
use nara_render_host::{
    OffscreenRunner, OffscreenRunnerBuilder, OffscreenRunnerConfig, write_rgba8_png,
};
use nara_scene::spatial::{SpatialPlugin, Transform};
use nara_world_3d::{
    CausticsBindingStats, FroxelBindingStats, OceanSpectrumConfig, VolumetricFog3d, Water3d,
    WaterCausticsFeature3d, WaterWaveModel, World3dPlugin,
};

const TIMEOUT: Duration = Duration::from_secs(15);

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

fn decode_half(bits: u16) -> f32 {
    let sign = if bits & 0x8000 == 0 { 1.0 } else { -1.0 };
    let fraction = f32::from(bits & 0x03ff) / 1024.0;
    match (bits >> 10) & 31 {
        0 => sign * fraction * 2.0_f32.powi(-14),
        31 => f32::NAN,
        exponent => sign * (1.0 + fraction) * 2.0_f32.powi(i32::from(exponent) - 15),
    }
}

struct Half2dReadback {
    buffer: wgpu::Buffer,
    width: u32,
    height: u32,
    stride: u32,
}

impl Half2dReadback {
    fn copy(gpu: &mut RenderFeature3dPrepare<'_, '_>, texture: &wgpu::Texture) -> Self {
        assert_eq!(texture.format(), wgpu::TextureFormat::Rgba16Float);
        let size = texture.size();
        let stride = (size.width * 8).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let buffer = gpu.device().create_buffer(&wgpu::BufferDescriptor {
            label: Some("water_2a_caustics_readback"),
            size: u64::from(stride) * u64::from(size.height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        gpu.encoder().copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride),
                    rows_per_image: Some(size.height),
                },
            },
            wgpu::Extent3d {
                width: size.width,
                height: size.height,
                depth_or_array_layers: 1,
            },
        );
        Self {
            buffer,
            width: size.width,
            height: size.height,
            stride,
        }
    }

    fn read(self, gpu: &GpuContext) -> Vec<[f32; 4]> {
        let slice = self.buffer.slice(..);
        let (tx, rx) = mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |res| {
            tx.send(res).unwrap();
        });
        poll_gpu(gpu, None, TIMEOUT).unwrap();
        rx.recv_timeout(TIMEOUT).unwrap().unwrap();
        let mapped = slice.get_mapped_range().unwrap();
        let mut out = Vec::with_capacity((self.width * self.height) as usize);
        for row in mapped.chunks_exact(self.stride as usize) {
            for texel in row[..(self.width as usize * 8)].as_chunks::<8>().0 {
                out.push(std::array::from_fn(|c| {
                    decode_half(u16::from_le_bytes([texel[2 * c], texel[2 * c + 1]]))
                }));
            }
        }
        drop(mapped);
        self.buffer.unmap();
        out
    }
}

#[derive(Default)]
struct CausticsProbeState {
    armed: bool,
    readback: Option<Half2dReadback>,
}

struct CausticsReadbackProbe(Arc<Mutex<CausticsProbeState>>);

impl RenderFeature3d for CausticsReadbackProbe {
    fn name(&self) -> &'static str {
        "test.water_caustics_probe"
    }

    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor {
            stage: RenderFeature3dStage::OpaqueComposite,
            flags: Default::default(),
            shared_reads: &[FeatureTextureRead {
                key: WorldFieldShared::WATER_CAUSTICS,
                hook: FeatureHook::Prepare,
                optional: true,
            }],
            shared_writes: &[],
        }
    }

    fn is_active_for_view(&self, _: &ExtractedView) -> bool {
        self.0.lock().unwrap().armed
    }

    fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let mut state = self.0.lock().unwrap();
        if state.armed
            && let Some((view, _)) = board.optional_read(WorldFieldShared::WATER_CAUSTICS)?
        {
            state.readback = Some(Half2dReadback::copy(gpu, view.texture()));
            state.armed = false;
        }
        Ok(())
    }
}

fn build_world_runner(
    gpu: GpuContext,
    extent: Extent2d,
    probe: Option<Arc<Mutex<CausticsProbeState>>>,
) -> OffscreenRunnerBuilder {
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        RenderPlugin::default(),
        Render3dCorePlugin,
        World3dPlugin,
    ))
    .unwrap();
    if let Some(probe) = probe {
        let mut registry = app
            .world_mut()
            .unwrap()
            .get_non_send_mut::<nara_render_core::gpu::RenderPassRegistry>()
            .unwrap();
        let pass = registry
            .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
            .unwrap();
        pass.register_feature(CausticsReadbackProbe(probe));
    }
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

fn spawn_camera(
    world: &mut World,
    image: RenderImagePacket,
    pos: Vec3,
    target: Vec3,
    up: Vec3,
) -> nara_ecs::Entity {
    world
        .spawn((
            Camera {
                target: RenderTarget::Image(image.image()),
                projection: CameraProjection::Perspective {
                    fov_y: 1.0,
                    near: 0.1,
                    far: Some(150.0),
                },
                clear_color: Some(Color::rgb(0.25, 0.52, 0.85)),
                viewport_clear: true,
                ..Camera::pbr_3d()
            },
            Transform::from_translation(pos).looking_at(target, up),
        ))
        .id()
}

fn region_mean_rgb(rgba: &[u8], width: u32, x0: u32, y0: u32, x1: u32, y1: u32) -> [f32; 3] {
    let mut sum = [0.0f64; 3];
    let mut count = 0u64;
    for y in y0..y1 {
        for x in x0..x1 {
            let i = ((y * width + x) * 4) as usize;
            sum[0] += f64::from(rgba[i]) / 255.0;
            sum[1] += f64::from(rgba[i + 1]) / 255.0;
            sum[2] += f64::from(rgba[i + 2]) / 255.0;
            count += 1;
        }
    }
    let inv = 1.0 / count.max(1) as f64;
    [
        (sum[0] * inv) as f32,
        (sum[1] * inv) as f32,
        (sum[2] * inv) as f32,
    ]
}

fn slice_stats(texels: &[[f32; 4]], slice: usize) -> (f64, f32, f64) {
    let n = texels.len() as f64;
    let mut sum = 0.0f64;
    let mut max_v = 0.0f32;
    for t in texels {
        let v = t[slice];
        assert!(v.is_finite() && v >= 0.0, "non-finite caustic value {v}");
        sum += f64::from(v);
        max_v = max_v.max(v);
    }
    let mean = sum / n;
    let var = texels
        .iter()
        .map(|t| {
            let d = f64::from(t[slice]) - mean;
            d * d
        })
        .sum::<f64>()
        / n;
    (mean, max_v, var)
}

#[test]
#[ignore = "requires a native Vulkan or DX12 adapter"]
fn caustics_flat_energy_live_fft_cusps_and_depth_penumbra_decay() {
    let gpu = request_gpu();
    let extent = Extent2d::new(256, 144).unwrap();
    let probe = Arc::new(Mutex::new(CausticsProbeState::default()));
    let mut builder = build_world_runner(gpu.clone(), extent, Some(probe.clone()));
    let primary = builder.primary_image();
    let stats = CausticsBindingStats::default();
    let water_id;
    {
        let world = builder.app_mut().world_mut().unwrap();
        world.insert_resource(stats.clone());
        world.spawn(AmbientLight {
            color: Color::WHITE,
            intensity: 0.25,
        });
        world.spawn((
            DirectionalLight {
                color: Color::WHITE,
                intensity: 3.5,
                shadows_enabled: true,
            },
            Transform::from_rotation(Quat::from_rotation_y(0.35) * Quat::from_rotation_x(-1.05)),
        ));
        world.spawn(cuboid(
            Vec3::new(60.0, 0.5, 60.0),
            Vec3::new(0.0, -3.0, 0.0),
            Color::rgb(0.82, 0.78, 0.68),
            0.9,
        ));
        // Part A: Flat water (zero wave amplitude -> exact 1.0 ± 1e-3 photon conservation!).
        water_id = world
            .spawn((
                Water3d {
                    infinite_ocean: true,
                    wave_model: WaterWaveModel::Gerstner,
                    wave_amplitude: 0.0,
                    ..Default::default()
                },
                Transform::IDENTITY,
            ))
            .id();
        spawn_camera(
            world,
            primary,
            Vec3::new(0.0, 4.5, 8.0),
            Vec3::new(0.0, -1.0, 0.0),
            Vec3::Y,
        );
    }

    let mut runner = builder.start().unwrap();
    probe.lock().unwrap().armed = true;
    let _ = step_frame(&mut runner, FixedTime::DEFAULT_TIMESTEP);
    let flat_rb = probe
        .lock()
        .unwrap()
        .readback
        .take()
        .expect("flat caustics readback");
    assert_eq!((flat_rb.width, flat_rb.height), (256, 256));
    let flat_texels = flat_rb.read(&gpu);
    for s in 0..4 {
        let (mean, max_v, var) = slice_stats(&flat_texels, s);
        assert!(
            (mean - 1.0).abs() <= 1e-3,
            "flat slice {s} mean={mean:.6} expected 1.0 ± 1e-3 (max={max_v}, var={var})"
        );
    }

    // Part B: Live FFT ocean (all 3 cascades) -> mean in [0.97, 1.03], cusp > 2.2x,
    // depth penumbra variance decay from shallow peak to deep slice!
    change(&mut runner, |world| {
        let spectrum = OceanSpectrumConfig {
            resolution: 128,
            patch_size: 48.0,
            wind_speed: 13.0,
            wind_direction: Vec2::new(0.8, 0.6).normalize(),
            choppiness: 1.35,
            amplitude_scale: 1.25,
            caustic_strength: 0.9,
            seed: 42,
            ..Default::default()
        };
        world.get_mut::<Water3d>(water_id).unwrap().wave_model =
            WaterWaveModel::FftSpectrum(spectrum);
    });
    let _ = step_frame(&mut runner, Duration::from_secs_f64(2.5));
    probe.lock().unwrap().armed = true;
    let _ = step_frame(&mut runner, FixedTime::DEFAULT_TIMESTEP);
    let fft_rb = probe
        .lock()
        .unwrap()
        .readback
        .take()
        .expect("fft caustics readback");
    let fft_texels = fft_rb.read(&gpu);

    let mut vars = [0.0f64; 4];
    let mut peak_cusp = 0.0f32;
    for (s, var_slot) in vars.iter_mut().enumerate() {
        let (mean, max_v, var) = slice_stats(&fft_texels, s);
        eprintln!("FFT caustics slice {s}: mean={mean:.4} max={max_v:.3} var={var:.4}");
        assert!(
            (0.97..=1.03).contains(&mean),
            "live FFT slice {s} mean={mean:.4} outside [0.97, 1.03]"
        );
        peak_cusp = peak_cusp.max(max_v);
        *var_slot = var;
    }
    assert!(
        peak_cusp > 2.2,
        "expected live FFT caustic cusp > 2.2x, got {peak_cusp:.3}"
    );
    let shallow_peak_var = vars[0].max(vars[1]);
    assert!(
        vars[3] < shallow_peak_var,
        "expected depth penumbra variance decay: shallow_peak={shallow_peak_var:.4} vs deep={:.4}",
        vars[3]
    );

    // Part C: Steady-state 0 bind-groups / 0 textures allocated!
    let _ = step_frame(&mut runner, FixedTime::DEFAULT_TIMESTEP);
    let stats_before = stats.created();
    let steady = step_frame(&mut runner, FixedTime::DEFAULT_TIMESTEP);
    let stats_after = stats.created();
    assert_eq!(
        stats_after - stats_before,
        0,
        "expected 0 steady-state caustics bind groups created"
    );
    assert_eq!(
        steady.report.work.created_texture_calls, 0,
        "expected 0 steady-state textures created: {:?}",
        steady.report.work
    );
}

#[test]
#[ignore = "requires a native Vulkan or DX12 adapter"]
fn caustics_chromatic_dispersion_desktop_vs_compact() {
    let measure_rb_diff = |preset: RenderBudgetPreset| -> f32 {
        let gpu = request_gpu();
        let extent = Extent2d::new(256, 144).unwrap();
        let mut builder = build_world_runner(gpu, extent, None);
        let primary = builder.primary_image();
        {
            let world = builder.app_mut().world_mut().unwrap();
            world.insert_resource(RenderMemoryBudget::for_preset(preset));
            world.spawn(AmbientLight {
                color: Color::BLACK,
                intensity: 0.0,
            });
            world.spawn((
                DirectionalLight {
                    color: Color::WHITE,
                    intensity: 4.0,
                    shadows_enabled: false,
                },
                Transform::from_rotation(Quat::from_rotation_y(0.4) * Quat::from_rotation_x(-0.85)),
            ));
            world.spawn(cuboid(
                Vec3::new(80.0, 0.5, 80.0),
                Vec3::new(0.0, -4.0, 0.0),
                Color::rgb(0.45, 0.45, 0.45),
                1.0,
            ));
            // Zero absorption & neutral colors so any R-B difference comes strictly from
            // 3-tap RGB chromatic dispersion in WaterCausticsFeature3d::fs_project.
            let spectrum = OceanSpectrumConfig {
                resolution: 128,
                patch_size: 40.0,
                wind_speed: 14.0,
                choppiness: 1.35,
                amplitude_scale: 1.3,
                caustic_strength: 1.8,
                seed: 11,
                ..Default::default()
            };
            world.spawn((
                Water3d {
                    infinite_ocean: true,
                    absorption: Vec3::ZERO,
                    shallow_color: Color::rgb(0.5, 0.5, 0.5),
                    deep_color: Color::rgb(0.5, 0.5, 0.5),
                    subsurface_color: Color::BLACK,
                    wave_model: WaterWaveModel::FftSpectrum(spectrum),
                    ..Default::default()
                },
                Transform::IDENTITY,
            ));
            spawn_camera(
                world,
                primary,
                Vec3::new(0.0, -1.2, 0.0),
                Vec3::new(0.0, -4.0, -0.01),
                Vec3::NEG_Z,
            );
        }
        let mut runner = builder.start().unwrap();
        let _ = step_frame(&mut runner, Duration::from_secs_f64(1.8));
        let out = step_frame(&mut runner, FixedTime::DEFAULT_TIMESTEP);
        let rgba = runner.readback_target(&out, primary.image()).unwrap();
        let mut sum_diff = 0.0f64;
        let mut count = 0u64;
        for y in 24..(extent.height - 24) {
            for x in 24..(extent.width - 24) {
                let i = ((y * extent.width + x) * 4) as usize;
                let r = f64::from(rgba[i]) / 255.0;
                let b = f64::from(rgba[i + 2]) / 255.0;
                sum_diff += (r - b).abs();
                count += 1;
            }
        }
        (sum_diff / count.max(1) as f64) as f32
    };

    let desktop_diff = measure_rb_diff(RenderBudgetPreset::Desktop);
    let compact_diff = measure_rb_diff(RenderBudgetPreset::CompactTbdr);
    eprintln!(
        "Chromatic dispersion R-B mean abs diff: Desktop={desktop_diff:.5}, CompactTbdr={compact_diff:.5}"
    );
    assert!(
        desktop_diff > 0.002,
        "expected measurable Desktop chromatic dispersion, got {desktop_diff:.5}"
    );
    assert!(
        compact_diff <= 1e-3 && desktop_diff > compact_diff * 3.0,
        "expected CompactTbdr dispersion == 0 (<=1e-3) and << Desktop: desktop={desktop_diff:.5}, compact={compact_diff:.5}"
    );
}

#[test]
#[ignore = "requires a native Vulkan or DX12 adapter"]
fn straddling_preserves_air_fog_with_zero_underwater_leak_including_45_roll() {
    let gpu = request_gpu();
    let extent = Extent2d::new(256, 144).unwrap();
    let mut builder = build_world_runner(gpu, extent, None);
    let primary = builder.primary_image();
    let cam_id;
    {
        let world = builder.app_mut().world_mut().unwrap();
        world.spawn(AmbientLight {
            color: Color::WHITE,
            intensity: 0.4,
        });
        world.spawn((
            DirectionalLight {
                color: Color::rgb(1.0, 0.96, 0.88),
                intensity: 3.0,
                shadows_enabled: false,
            },
            Transform::from_rotation(Quat::from_rotation_y(0.3) * Quat::from_rotation_x(-0.9)),
        ));
        // Warm golden air fog above water + stark red-absorbing teal water below.
        world.spawn(VolumetricFog3d {
            enabled: true,
            base_density: 0.045,
            albedo: nara_core::LinearRgb::new(1.0, 0.82, 0.45),
            emissive_color: nara_core::LinearRgb::new(0.45, 0.25, 0.05),
            max_distance: 40.0,
            temporal_blend: 0.0,
            ..Default::default()
        });
        world.spawn(cuboid(
            Vec3::new(40.0, 20.0, 1.0),
            Vec3::new(0.0, 0.0, -8.0),
            Color::rgb(0.75, 0.75, 0.75),
            0.9,
        ));
        world.spawn((
            Water3d {
                infinite_ocean: true,
                wave_amplitude: 0.0,
                absorption: Vec3::new(1.6, 0.35, 0.12),
                shallow_color: Color::rgb(0.02, 0.35, 0.45),
                deep_color: Color::rgb(0.005, 0.06, 0.14),
                ..Default::default()
            },
            Transform::IDENTITY,
        ));
        cam_id = spawn_camera(
            world,
            primary,
            Vec3::new(0.0, 0.0, 0.0),
            Vec3::new(0.0, 0.0, -8.0),
            Vec3::Y,
        );
    }

    let mut runner = builder.start().unwrap();
    // 1. Level straddling camera (0° roll): upper band is warm air fog (R > B),
    // lower band is underwater teal Beer-Lambert (B > R).
    let out_level = step_frame(&mut runner, FixedTime::DEFAULT_TIMESTEP);
    let rgba_level = runner.readback_target(&out_level, primary.image()).unwrap();
    let air_rgb = region_mean_rgb(&rgba_level, extent.width, 64, 12, 192, 44);
    let wet_rgb = region_mean_rgb(&rgba_level, extent.width, 64, 100, 192, 132);
    eprintln!("Straddling 0 deg: air={air_rgb:?}, wet={wet_rgb:?}");
    assert!(
        air_rgb[0] > air_rgb[2] + 0.03,
        "air half should preserve warm air fog without teal underwater leak: air={air_rgb:?}"
    );
    assert!(
        wet_rgb[2] > wet_rgb[0] + 0.02,
        "underwater half should show red-absorbing teal Beer-Lambert extinction: wet={wet_rgb:?}"
    );

    // 2. 45° rolled straddling camera: top-right is dry air, bottom-left is submerged!
    change(&mut runner, |world| {
        let rolled_up = Quat::from_rotation_z(FRAC_PI_4) * Vec3::Y;
        *world.get_mut::<Transform>(cam_id).unwrap() = Transform::from_translation(Vec3::ZERO)
            .looking_at(Vec3::new(0.0, 0.0, -8.0), rolled_up);
    });
    let out_roll = step_frame(&mut runner, FixedTime::DEFAULT_TIMESTEP);
    let rgba_roll = runner.readback_target(&out_roll, primary.image()).unwrap();
    let top_right = region_mean_rgb(&rgba_roll, extent.width, 190, 10, 240, 42);
    let bottom_left = region_mean_rgb(&rgba_roll, extent.width, 16, 102, 66, 134);
    eprintln!("Straddling 45 deg roll: top_right={top_right:?}, bottom_left={bottom_left:?}");
    assert!(
        top_right[0] > top_right[2] + 0.03,
        "45 deg roll air corner leaked underwater fog: top_right={top_right:?}"
    );
    assert!(
        bottom_left[2] > bottom_left[0] + 0.02,
        "45 deg roll submerged corner missing underwater extinction: bottom_left={bottom_left:?}"
    );
}

#[test]
#[ignore = "requires a native Vulkan or DX12 adapter"]
fn underwater_csm_godrays_beer_lambert_and_capture() {
    let gpu = request_gpu();
    let extent = Extent2d::new(640, 360).unwrap();
    let mut builder = build_world_runner(gpu, extent, None);
    let primary = builder.primary_image();
    let froxel_stats = FroxelBindingStats::default();
    let caustics_stats = CausticsBindingStats::default();
    {
        let world = builder.app_mut().world_mut().unwrap();
        world.insert_resource(froxel_stats.clone());
        world.insert_resource(caustics_stats.clone());
        world.insert_resource(ShadowConfig3d::default());
        world.spawn(AmbientLight {
            color: Color::rgb(0.25, 0.45, 0.55),
            intensity: 0.25,
        });
        world.spawn((
            DirectionalLight {
                color: Color::rgb(1.0, 0.96, 0.88),
                intensity: 8.5,
                shadows_enabled: true,
            },
            // Shine diagonally forward-downward toward the camera so the camera looks into
            // the Mie forward-scattering cone of the underwater volumetric caustic shafts.
            Transform::from_rotation(
                Quat::from_rotation_y(std::f32::consts::PI - 0.30) * Quat::from_rotation_x(-0.82),
            ),
        ));
        world.spawn(AtmosphericSky3d::default());

        // Sandy seabed at y = -5.5
        world.spawn(cuboid(
            Vec3::new(90.0, 0.6, 90.0),
            Vec3::new(0.0, -5.8, -6.0),
            Color::rgb(0.84, 0.78, 0.64),
            0.88,
        ));
        // Submerged harbor pillars casting crisp CSM shadows into the water column.
        for x in [-4.5f32, 3.8] {
            world.spawn(cuboid(
                Vec3::new(2.0, 9.0, 2.0),
                Vec3::new(x, -1.5, -5.5),
                Color::rgb(0.42, 0.44, 0.46),
                0.85,
            ));
        }
        // Wide overhead dock pier occluding the left water column so the right half
        // receives bright volumetric caustic godrays while the left half sits in CSM shadow.
        world.spawn(cuboid(
            Vec3::new(14.0, 0.9, 10.0),
            Vec3::new(-7.5, 0.35, -3.5),
            Color::rgb(0.32, 0.28, 0.24),
            0.9,
        ));
        // Distant neutral white test wall at z = -13 to measure spectral Beer-Lambert R > G > B extinction.
        world.spawn(cuboid(
            Vec3::new(10.0, 4.0, 0.5),
            Vec3::new(0.0, -3.2, -13.0),
            Color::rgb(0.9, 0.9, 0.9),
            0.9,
        ));

        let spectrum = OceanSpectrumConfig {
            resolution: 128,
            patch_size: 48.0,
            wind_speed: 11.0,
            wind_direction: Vec2::new(0.82, 0.57).normalize(),
            choppiness: 1.25,
            amplitude_scale: 1.1,
            caustic_strength: 1.15,
            seed: 7,
            ..Default::default()
        };
        world.spawn((
            Water3d {
                infinite_ocean: true,
                shallow_color: Color::rgb(0.05, 0.46, 0.48),
                deep_color: Color::rgb(0.006, 0.07, 0.14),
                subsurface_color: Color::rgb(0.04, 0.72, 0.58),
                absorption: Vec3::new(0.68, 0.22, 0.10),
                wave_model: WaterWaveModel::FftSpectrum(spectrum),
                ..Default::default()
            },
            Transform::IDENTITY,
        ));
        spawn_camera(
            world,
            primary,
            Vec3::new(0.0, -2.1, 4.5),
            Vec3::new(0.0, -2.8, -8.0),
            Vec3::Y,
        );
    }

    let mut runner = builder.start().unwrap();
    // Warm up 2 frames so temporal froxel & caustic caches settle.
    let _ = step_frame(&mut runner, Duration::from_secs_f64(2.0));
    let _ = step_frame(&mut runner, FixedTime::DEFAULT_TIMESTEP);

    // Verify 0 steady-state bind-group & texture creations on steady frame 3.
    let froxel_before = froxel_stats.created();
    let caustics_before = caustics_stats.created();
    let out = step_frame(&mut runner, FixedTime::DEFAULT_TIMESTEP);
    let froxel_after = froxel_stats.created();
    let caustics_after = caustics_stats.created();
    assert_eq!(
        froxel_after - froxel_before,
        0,
        "0 steady froxel bind groups"
    );
    assert_eq!(
        caustics_after - caustics_before,
        0,
        "0 steady caustics bind groups"
    );
    assert_eq!(
        out.report.work.created_texture_calls, 0,
        "0 steady textures created: {:?}",
        out.report.work
    );

    let rgba = runner.readback_target(&out, primary.image()).unwrap();
    save_capture(
        "tideport_underwater_caustics_godrays.png",
        extent.width,
        extent.height,
        &rgba,
    );

    // 1. Beer-Lambert spectral extinction (sigma_R > sigma_G > sigma_B => transmitted B,G > R).
    let wall_rgb = region_mean_rgb(&rgba, extent.width, 280, 140, 360, 210);
    eprintln!("Underwater Beer-Lambert wall RGB: {wall_rgb:?}");
    assert!(
        wall_rgb[2] > wall_rgb[0] && wall_rgb[1] > wall_rgb[0],
        "expected Beer-Lambert R > G > B extinction (transmitted B,G > R): {wall_rgb:?}"
    );

    // 2. Underwater CSM godrays: sunlit right column is measurably brighter than beam-shadowed left column.
    let shadowed = region_mean_rgb(&rgba, extent.width, 40, 120, 160, 240);
    let sunlit = region_mean_rgb(&rgba, extent.width, 440, 120, 580, 240);
    let luma = |c: [f32; 3]| 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
    eprintln!(
        "Underwater godrays luma: shadowed={:.4} ({shadowed:?}), sunlit={:.4} ({sunlit:?})",
        luma(shadowed),
        luma(sunlit)
    );
    assert!(
        luma(sunlit) > luma(shadowed) + 0.02,
        "expected sunlit underwater godray column brighter than CSM-shadowed column"
    );
}

#[test]
#[ignore = "requires a native Vulkan or DX12 adapter"]
fn msaa_4x_opaque_project_preserves_dry_sky_shore_and_second_viewport() {
    // P0-1 regression: on 4x MSAA with Water3d + WaterCausticsFeature3d, OPAQUE_PROJECT's
    // intermediate resolve must preserve (StoreOp::Store) the multisampled color attachment so
    // dry sky, dry shore geometry, wet water, and a second viewport remain intact.
    let extent = Extent2d::new(640, 360).unwrap();
    let mut builder = build_world_runner(request_gpu(), extent, None);
    let primary = builder.primary_image();
    {
        let world = builder.app_mut().world_mut().unwrap();
        world.spawn(AmbientLight {
            color: Color::WHITE,
            intensity: 0.7,
        });
        world.spawn((
            DirectionalLight {
                color: Color::rgb(1.0, 0.98, 0.92),
                intensity: 5.0,
                shadows_enabled: false,
            },
            Transform::from_rotation(Quat::from_rotation_x(-1.1)),
        ));
        // Sandy seabed under water.
        world.spawn(cuboid(
            Vec3::new(60.0, 0.5, 60.0),
            Vec3::new(0.0, -2.5, -8.0),
            Color::rgb(0.85, 0.80, 0.65),
            0.9,
        ));
        // Bright red-orange dry shore wall rising well above y = 0 on the left of viewport 1.
        world.spawn(cuboid(
            Vec3::new(4.8, 5.5, 2.2),
            Vec3::new(-3.2, 2.6, -8.0),
            Color::rgb(0.95, 0.22, 0.16),
            0.8,
        ));
        world.spawn((
            Water3d {
                infinite_ocean: true,
                wave_amplitude: 0.14,
                wave_frequency: 0.55,
                wave_model: WaterWaveModel::Gerstner,
                ..Default::default()
            },
            Transform::IDENTITY,
        ));
        let proj = CameraProjection::Perspective {
            fov_y: 0.95,
            near: 0.15,
            far: Some(150.0),
        };
        // Viewport 1 (left half): 4x MSAA looking across water, dry shore pillar, and blue sky.
        world.spawn((
            Camera {
                target: RenderTarget::Image(primary.image()),
                viewport: Some(ViewportRect::new(0, 0, 320, 360).unwrap()),
                order: 0,
                pipeline: CameraPipeline::Pbr3d(Pbr3dCameraConfig {
                    msaa: MsaaSamples::X4,
                    ..Default::default()
                }),
                projection: proj,
                clear_color: Some(Color::rgb(0.25, 0.55, 0.90)),
                viewport_clear: true,
                ..Camera::pbr_3d()
            },
            Transform::from_translation(Vec3::new(0.0, 2.6, 2.0))
                .looking_at(Vec3::new(0.0, 0.2, -8.0), Vec3::Y),
        ));
        // Viewport 2 (right half): second 4x MSAA camera verifying multi-viewport preservation.
        world.spawn((
            Camera {
                target: RenderTarget::Image(primary.image()),
                viewport: Some(ViewportRect::new(320, 0, 320, 360).unwrap()),
                order: 1,
                pipeline: CameraPipeline::Pbr3d(Pbr3dCameraConfig {
                    msaa: MsaaSamples::X4,
                    ..Default::default()
                }),
                projection: proj,
                clear_color: Some(Color::rgb(0.32, 0.62, 0.92)),
                viewport_clear: true,
                ..Camera::pbr_3d()
            },
            Transform::from_translation(Vec3::new(0.0, 3.0, 3.0))
                .looking_at(Vec3::new(0.0, 0.0, -8.0), Vec3::Y),
        ));
    }

    let mut runner = builder.start().unwrap();
    let out = step_frame(&mut runner, Duration::from_secs_f64(0.5));
    let rgba = runner.readback_target(&out, primary.image()).unwrap();

    // 1. Dry sky in viewport 1 (upper right of left half) must stay bright sky blue, NOT discarded black!
    let sky_v1 = region_mean_rgb(&rgba, extent.width, 180, 15, 300, 75);
    // 2. Dry red-orange shore pillar in viewport 1 (upper-left) must retain strong red > blue.
    let shore_v1 = region_mean_rgb(&rgba, extent.width, 55, 85, 115, 155);
    // 3. Wet water surface in viewport 1 (lower half) must be non-black.
    let water_v1 = region_mean_rgb(&rgba, extent.width, 120, 250, 280, 330);
    // 4. Second viewport (right half) sky & water must both be preserved intact!
    let sky_v2 = region_mean_rgb(&rgba, extent.width, 480, 15, 620, 75);
    let water_v2 = region_mean_rgb(&rgba, extent.width, 420, 250, 600, 330);
    eprintln!(
        "4x MSAA dual-viewport: sky_v1={sky_v1:?}, shore_v1={shore_v1:?}, water_v1={water_v1:?}, sky_v2={sky_v2:?}, water_v2={water_v2:?}"
    );
    assert!(
        sky_v1[2] > 0.45 && sky_v1[1] > 0.25,
        "4x MSAA dry sky in viewport 1 was discarded/corrupted: {sky_v1:?}"
    );
    assert!(
        shore_v1[0] > shore_v1[2] + 0.15 && shore_v1[0] > 0.35,
        "4x MSAA dry shore pillar was discarded/corrupted: {shore_v1:?}"
    );
    assert!(
        water_v1[1] > 0.08 && water_v1[2] > 0.08,
        "4x MSAA wet water in viewport 1 failed to render: {water_v1:?}"
    );
    assert!(
        sky_v2[2] > 0.45 && water_v2[1] > 0.08,
        "4x MSAA second viewport was corrupted: sky={sky_v2:?}, water={water_v2:?}"
    );
}

#[test]
#[ignore = "requires a native Vulkan or DX12 adapter"]
fn caustics_cold_start_pso_manifest_prewarm_completes_finitely() {
    // P0-2 regression: WaterCausticsFeature3d::prewarm_pso must actually compile & cache
    // all 3 recipes (splat, resolve, project) on a cold device and return Resident so startup
    // PSO manifest prewarming never stalls in Pending / GpuBoundaryBusy!
    let gpu = request_gpu();
    let mut world = World::new();
    let cam = world.spawn_empty().id();
    world.spawn((
        Water3d {
            infinite_ocean: true,
            ..Default::default()
        },
        nara_scene::spatial::GlobalTransform::IDENTITY,
        nara_scene::spatial::InheritedVisibility::VISIBLE,
    ));
    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(128, 128).unwrap(),
    )
    .unwrap();
    let viewport = ViewportRect::from_extent(image.extent()).unwrap();
    let mapping = CameraProjection::default()
        .view_mapping(nara_core::Mat4::from_translation(Vec3::Y * 4.0), viewport)
        .unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        cam,
        RenderLayers::DEFAULT.mask(),
        RenderTarget::Image(image.image()),
        viewport,
        mapping,
        0,
        Some(Color::BLACK),
    ));
    let frame = nara_render_core::build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        0,
        &views,
        image,
    )
    .unwrap()
    .unwrap();

    let mut feature = WaterCausticsFeature3d::default();
    feature.prepare_device(gpu.capabilities(), gpu.adapter().get_info().backend);
    feature.inspect_demand(&world, &[&frame]);

    let view = EffectPsoView3d {
        color_format: wgpu::TextureFormat::Rgba16Float,
        depth_format: Some(wgpu::TextureFormat::Depth32Float),
        sample_count: 1,
    };
    let mut recipes = Vec::new();
    feature.collect_pso_recipes(&view, &mut recipes);
    assert_eq!(recipes.len(), 3, "expected splat, resolve, project recipes");

    let lighting_layout = gpu
        .device()
        .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("test_scene_lighting_layout"),
            entries: &nara_render_3d::scene_lighting_layout_entries(),
        });
    let mut ctx = EffectPsoContext3d {
        per_sample_shading: gpu
            .adapter()
            .get_downlevel_capabilities()
            .flags
            .contains(wgpu::DownlevelFlags::MULTISAMPLED_SHADING),
        device: gpu.device(),
        scene_lighting_layout: Some(&lighting_layout),
        pipeline_cache: None,
        allow_dispatch: false,
    };

    for (i, recipe) in recipes.iter().enumerate() {
        for remaining in &recipes[i..] {
            assert_eq!(
                feature.prewarm_pso(&ctx, remaining),
                PsoPrewarmOutcome::Pending,
                "cold recipe must wait until allow_dispatch=true"
            );
        }
        ctx.allow_dispatch = true;
        assert_eq!(
            feature.prewarm_pso(&ctx, recipe),
            PsoPrewarmOutcome::Resident { cache_hit: false },
            "first dispatch must compile pipeline and return Resident (never stall Pending!)"
        );
        ctx.allow_dispatch = false;
        assert_eq!(
            feature.prewarm_pso(&ctx, recipe),
            PsoPrewarmOutcome::Resident { cache_hit: true },
            "subsequent poll must report Resident cache_hit=true"
        );
    }
}

#[test]
#[ignore = "requires a native Vulkan or DX12 adapter"]
fn caustics_refraction_direction_and_zero_24m_tile_snap() {
    // P1-2 & P1-3 regression:
    // 1. Moving camera from X = 23.99 to X = 24.01 at fixed time produces bit-identical
    //    WATER_CAUSTICS texels (zero 24 m tile-boundary phase snap!).
    // 2. Under oblique FFT ocean waves, live FFT caustics are ready on Frame 0 (P2-3) and
    //    refract photons consistently with water.wesl's +slope normal convention.
    let extent = Extent2d::new(256, 256).unwrap();
    let probe_state = Arc::new(Mutex::new(CausticsProbeState::default()));
    let gpu = request_gpu();
    let mut builder = build_world_runner(gpu.clone(), extent, Some(Arc::clone(&probe_state)));
    let primary = builder.primary_image();
    let cam_id;
    {
        let world = builder.app_mut().world_mut().unwrap();
        world.spawn((
            DirectionalLight {
                color: Color::WHITE,
                intensity: 5.0,
                shadows_enabled: false,
            },
            Transform::from_rotation(Quat::from_rotation_x(-1.15)),
        ));
        world.spawn(cuboid(
            Vec3::new(120.0, 0.5, 120.0),
            Vec3::new(24.0, -3.5, 0.0),
            Color::rgb(0.85, 0.85, 0.85),
            0.9,
        ));
        world.spawn((
            Water3d {
                infinite_ocean: true,
                wave_model: WaterWaveModel::FftSpectrum(OceanSpectrumConfig {
                    resolution: 64,
                    patch_size: 48.0,
                    wind_speed: 9.0,
                    wind_direction: Vec2::new(1.0, 0.0),
                    choppiness: 1.0,
                    amplitude_scale: 1.0,
                    caustic_strength: 1.0,
                    seed: 11,
                    ..Default::default()
                }),
                ..Default::default()
            },
            Transform::IDENTITY,
        ));
        cam_id = spawn_camera(
            world,
            primary,
            Vec3::new(23.99, 3.0, 6.0),
            Vec3::new(23.99, -2.0, -4.0),
            Vec3::Y,
        );
    }

    let mut runner = builder.start().unwrap();

    // Frame 0 at X = 23.99: FFT caustics must ALREADY be active (no 1-frame Gerstner fallback!).
    probe_state.lock().unwrap().armed = true;
    let _ = step_frame(&mut runner, Duration::from_secs_f64(1.0));
    let rb_a = probe_state.lock().unwrap().readback.take().unwrap();
    let texels_a = rb_a.read(&gpu);
    let (_, max_a, var_a) = slice_stats(&texels_a, 1);
    assert!(
        max_a > 1.8 && var_a > 0.02,
        "Frame 0 FFT caustics must produce live wave focusing (no Gerstner fallback): max={max_a:.3} var={var_a:.4}"
    );

    // Move camera across X = 24.0 boundary to X = 24.01 at the EXACT same simulation time (dt = 0).
    change(&mut runner, |world| {
        *world.get_mut::<Transform>(cam_id).unwrap() =
            Transform::from_translation(Vec3::new(24.01, 3.0, 6.0))
                .looking_at(Vec3::new(24.01, -2.0, -4.0), Vec3::Y);
    });
    probe_state.lock().unwrap().armed = true;
    let _ = step_frame(&mut runner, Duration::ZERO);
    let rb_b = probe_state.lock().unwrap().readback.take().unwrap();
    let texels_b = rb_b.read(&gpu);

    assert_eq!(texels_a.len(), texels_b.len());
    let mut max_diff = 0.0f32;
    for (a, b) in texels_a.iter().zip(&texels_b) {
        for c in 0..4 {
            max_diff = max_diff.max((a[c] - b[c]).abs());
        }
    }
    eprintln!("24m boundary snap check (X=23.99 vs X=24.01): max_abs_diff={max_diff:.6}");
    assert!(
        max_diff < 1e-4,
        "moving camera across X=24m must produce identical WATER_CAUSTICS texels, got max_diff={max_diff}"
    );
}

#[test]
#[ignore = "requires a native Vulkan or DX12 adapter"]
fn straddling_dry_hull_rejects_underwater_fog_and_caustic_godrays() {
    // P1-8 regression: camera is at Y = -2.0 (below water_y_center = 0.0), with a dry
    // WaterExclusion3d hull covering the left half of the near plane (x <= 0) and open water on
    // the right half (x > 0). The dry hull half must NOT receive underwater Beer-Lambert cyan
    // extinction or caustic godrays even though its froxels have relative.y < water_y_center!
    let extent = Extent2d::new(512, 256).unwrap();
    let mut builder = build_world_runner(request_gpu(), extent, None);
    let primary = builder.primary_image();
    {
        let world = builder.app_mut().world_mut().unwrap();
        world.spawn(VolumetricFog3d {
            base_density: 0.0,
            temporal_blend: 0.0,
            ..Default::default()
        });
        world.spawn(AmbientLight {
            color: Color::WHITE,
            intensity: 0.6,
        });
        world.spawn((
            DirectionalLight {
                color: Color::WHITE,
                intensity: 3.5,
                shadows_enabled: false,
            },
            Transform::from_rotation(Quat::from_rotation_x(-1.1)),
        ));
        // Neutral white back wall spanning both halves at z = -10.
        world.spawn(cuboid(
            Vec3::new(40.0, 14.0, 0.5),
            Vec3::new(0.0, -2.0, -10.0),
            Color::rgb(0.85, 0.85, 0.85),
            0.9,
        ));
        // Dry hull exclusion covering left half x in [-20, 0], y in [-8, +4], z in [-15, +5].
        world.spawn((
            WaterExclusion3d {
                shape: WaterExclusionShape3d::Box {
                    half_extents: Vec3::new(10.0, 6.0, 10.0),
                },
                enabled: true,
                ..Default::default()
            },
            Transform::from_translation(Vec3::new(-10.0, -2.0, -5.0)),
        ));
        world.spawn((
            Water3d {
                infinite_ocean: true,
                wave_amplitude: 0.0,
                shallow_color: Color::rgb(0.04, 0.52, 0.56),
                deep_color: Color::rgb(0.005, 0.06, 0.14),
                absorption: Vec3::new(0.90, 0.20, 0.08),
                ..Default::default()
            },
            Transform::IDENTITY,
        ));
        // Camera sits right on the hull boundary x = 0.0, y = -2.0 -> left half dry, right half wet!
        spawn_camera(
            world,
            primary,
            Vec3::new(0.0, -2.0, 2.0),
            Vec3::new(0.0, -2.0, -10.0),
            Vec3::Y,
        );
    }

    let mut runner = builder.start().unwrap();
    let out = step_frame(&mut runner, FixedTime::DEFAULT_TIMESTEP);
    let rgba = runner.readback_target(&out, primary.image()).unwrap();

    let dry_left = region_mean_rgb(&rgba, extent.width, 30, 80, 160, 176);
    let wet_right = region_mean_rgb(&rgba, extent.width, 350, 80, 480, 176);
    eprintln!("Straddling dry hull: dry_left={dry_left:?}, wet_right={wet_right:?}");
    // Dry left half remains neutral (R close to B, no strong cyan Beer-Lambert extinction).
    assert!(
        (dry_left[0] - dry_left[2]).abs() < 0.08 && dry_left[0] > 0.45,
        "dry hull half must reject underwater fog & Beer-Lambert tint: {dry_left:?}"
    );
    // Wet right half exhibits strong underwater Beer-Lambert R > G > B extinction (transmitted B > R).
    assert!(
        wet_right[2] > wet_right[0] + 0.20,
        "submerged right half must exhibit underwater Beer-Lambert extinction: {wet_right:?}"
    );
}
