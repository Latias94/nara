use nara_core::{Vec2, Vec3};
use nara_world_3d::{
    OceanSpectrumConfig, VolumetricClouds3d, VolumetricGodrays3d, Water3d, WaterWaveModel,
};

#[test]
fn ocean_spectrum_sanitizes_resolution_and_wind() {
    assert_eq!(Water3d::default().wave_model, WaterWaveModel::Gerstner);
    let defaults = OceanSpectrumConfig::default();
    assert_eq!(defaults.resolution, 128);
    assert!(defaults.wind_direction.is_normalized());
    let config = OceanSpectrumConfig {
        resolution: 111,
        patch_size: f32::NAN,
        wind_speed: -2.0,
        wind_direction: Vec2::new(3.0, 4.0),
        choppiness: f32::INFINITY,
        amplitude_scale: -1.0,
        foam_threshold: -1.0,
        foam_strength: 2.0,
        caustic_strength: -1.0,
        seed: 42,
        fetch_km: -5.0,
        water_depth: 0.0,
        swell_strength: 5.0,
        swell_direction: Vec2::new(0.0, 0.0),
        swell_wavelength: f32::NAN,
    }
    .sanitized();
    assert_eq!(config.resolution, 128);
    assert_eq!(config.patch_size, defaults.patch_size);
    assert_eq!(config.wind_speed, 0.0);
    assert!(config.wind_direction.abs_diff_eq(Vec2::new(0.6, 0.8), 1e-6));
    assert_eq!(config.choppiness, defaults.choppiness);
    assert_eq!(config.amplitude_scale, 0.0);
    assert_eq!(config.foam_threshold, 0.0);
    assert_eq!(config.foam_strength, 1.0);
    assert_eq!(config.caustic_strength, 0.0);
    assert_eq!(config.seed, 42);
    assert_eq!(config.fetch_km, 0.1);
    assert_eq!(config.water_depth, 0.25);
    assert_eq!(config.swell_strength, 2.0);
    assert_eq!(config.swell_direction, defaults.swell_direction);
    assert_eq!(config.swell_wavelength, defaults.swell_wavelength);
    let large = OceanSpectrumConfig {
        resolution: u32::MAX,
        wind_direction: Vec2::splat(1.0e30),
        ..defaults
    }
    .sanitized();
    assert_eq!(large.resolution, 256);
    assert!(large.wind_direction.is_normalized());
    let small = OceanSpectrumConfig {
        resolution: 0,
        wind_direction: Vec2::ZERO,
        ..defaults
    }
    .sanitized();
    assert_eq!(small.resolution, 64);
    assert_eq!(small.wind_direction, defaults.wind_direction);
}

#[test]
fn clouds_sanitize_layer_density_and_step_counts() {
    let defaults = VolumetricClouds3d::default();
    let clouds = VolumetricClouds3d {
        enabled: false,
        planet_radius: f32::INFINITY,
        base_altitude: f32::NAN,
        layer_thickness: -5.0,
        coverage: 2.0,
        density: -1.0,
        wind_velocity: Vec2::new(f32::NAN, -2.0),
        cloud_scale: 0.0,
        weather_scale: f32::NAN,
        weather_contrast: -0.1,
        anvil_bias: 2.0,
        temporal_blend: -1.0,
        shadow_strength: 1.5,
        shadow_extent: 0.0,
        ray_steps: 0,
        light_steps: 300,
        forward_scattering: 3.0,
        resolution_scale: 0.1,
        ..defaults
    }
    .sanitized();
    assert!(!clouds.enabled);
    assert_eq!(clouds.planet_radius, 500_000.0);
    assert_eq!(clouds.base_altitude, defaults.base_altitude);
    assert_eq!(clouds.weather_scale, defaults.weather_scale);
    assert_eq!(clouds.weather_contrast, 0.0);
    assert_eq!(clouds.anvil_bias, 1.0);
    assert_eq!(clouds.temporal_blend, 0.0);
    assert_eq!(clouds.shadow_strength, 1.0);
    assert!(clouds.shadow_extent > 0.0);
    for (radius, expected) in [(0.0, 10_000.0), (f32::MAX, 100_000_000.0)] {
        assert_eq!(
            VolumetricClouds3d {
                planet_radius: radius,
                ..defaults
            }
            .sanitized()
            .planet_radius,
            expected
        );
    }
    assert!(clouds.layer_thickness > 0.0 && clouds.cloud_scale > 0.0);
    assert_eq!((clouds.coverage, clouds.density), (1.0, 0.0));
    assert_eq!(
        clouds.wind_velocity,
        Vec2::new(defaults.wind_velocity.x, -2.0)
    );
    assert_eq!((clouds.ray_steps, clouds.light_steps), (8, 12));
    assert!(clouds.forward_scattering < 1.0);
    assert_eq!(clouds.resolution_scale, 0.25);
}

#[test]
fn godrays_sanitize_distances_steps_and_radiance() {
    let defaults = VolumetricGodrays3d::default();
    let rays = VolumetricGodrays3d {
        intensity: -2.0,
        density: f32::NAN,
        dust_scale: f32::INFINITY,
        dust_strength: 2.0,
        temporal_blend: f32::NAN,
        anisotropy: -3.0,
        max_distance: -5.0,
        ray_steps: 200,
        tint: nara_core::Color::rgb(f32::INFINITY, -1.0, 2.0),
        resolution_scale: 4.0,
        ..defaults
    }
    .sanitized();
    assert_eq!(rays.intensity, 0.0);
    assert_eq!(rays.density, defaults.density);
    assert!(rays.anisotropy > -1.0);
    assert_eq!(rays.dust_scale, defaults.dust_scale);
    assert_eq!(rays.dust_strength, 1.0);
    assert_eq!(rays.temporal_blend, 0.78);
    assert_eq!(rays.max_distance, 0.0);
    assert_eq!(rays.ray_steps, 48);
    assert_eq!(
        Vec3::new(rays.tint.r, rays.tint.g, rays.tint.b),
        Vec3::Z * 2.0
    );
    assert_eq!(rays.resolution_scale, 1.0);
}

#[cfg(all(feature = "render", not(target_family = "wasm")))]
mod native {
    use std::{f32::consts::FRAC_PI_4, io::Write, sync::Arc, time::Duration};

    use nara_app::VirtualTime;
    use nara_asset::model::{Material3dAsset, Material3dDescriptor, ShadingModel3d};
    use nara_core::{Color, Mat4, ViewMapping3d};
    use nara_ecs::{Entity, World};
    use nara_render_3d::{
        Camera, CameraCut3d, CameraProjection, DirectionalLight, Gpu3dPass, Mesh3d, MsaaSamples,
        NotShadowCaster, ShadowConfig3d, StandardMaterial, TemporalJitter3d, geometry, halton_2_3,
    };
    use nara_render_core::{
        Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
        RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, ViewportRect,
        build_image_render_frame_packet,
        gpu::{GpuContext, RenderInput, Renderer, WgpuNativeWorkStats},
    };
    use nara_scene::WorldWind3d;
    use nara_scene::spatial::{GlobalTransform, Transform};
    use nara_world_3d::install_world_3d_features;

    use super::*;

    struct Frame {
        extent: Extent2d,
        rgba: Vec<[u8; 4]>,
        work: WgpuNativeWorkStats,
        passes: Vec<nara_render_core::graph::PassId>,
    }

    impl Frame {
        fn pixel(&self, x: usize, y: usize) -> [u8; 4] {
            self.rgba[y * self.extent.width as usize + x]
        }

        fn assert_no_allocations(&self) {
            assert_eq!(self.work.created_buffer_calls, 0, "{:?}", self.work);
            assert_eq!(self.work.created_texture_calls, 0, "{:?}", self.work);
        }

        fn capture(&self, name: &str) {
            if let Some(dir) = std::env::var_os("NARA_WORLD_3D_TEST_CAPTURES") {
                let path = std::path::Path::new(&dir).join(format!("{name}.ppm"));
                let mut file = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
                write!(
                    file,
                    "P6\n{} {}\n255\n",
                    self.extent.width, self.extent.height
                )
                .unwrap();
                for pixel in &self.rgba {
                    file.write_all(&pixel[..3]).unwrap();
                }
                file.flush().unwrap();
            }
        }
    }

    struct RenderTest {
        gpu: GpuContext,
        renderer: Renderer,
        image: RenderImagePacket,
        generation: RenderFrameSourceGeneration,
        frame: u64,
        stride: u32,
        readback: wgpu::Buffer,
    }

    impl RenderTest {
        fn new(width: u32, height: u32) -> Self {
            let gpu = GpuContext::request(
                wgpu::Instance::new(
                    wgpu::InstanceDescriptor::new_without_display_handle_from_env(),
                ),
                None,
            )
            .expect("native WGPU adapter");
            eprintln!("Adapter: {:?}", gpu.adapter().get_info());
            let mut renderer = Renderer::new(gpu.clone());
            let mut pass = Gpu3dPass::default();
            install_world_3d_features(&mut pass);
            renderer
                .passes_mut()
                .register_view_pass(nara_render_core::ViewPipelineId::RENDER_3D, pass)
                .unwrap();
            let extent = Extent2d::new(width, height).unwrap();
            let image =
                RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
            let stride = (width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
            let readback = gpu.device().create_buffer(&wgpu::BufferDescriptor {
                label: Some("ocean_volumetrics_readback"),
                size: u64::from(stride * height),
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            Self {
                gpu,
                renderer,
                image,
                generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
                frame: 0,
                stride,
                readback,
            }
        }

        fn view(
            &self,
            camera: Entity,
            viewport: ViewportRect,
            pose: Mat4,
            projection: CameraProjection,
            load: ViewLoadOp,
        ) -> ExtractedView {
            ExtractedView {
                view_layers: nara_render_core::RenderLayerMask::DEFAULT,
                id: RenderViewId::try_acquire().unwrap(),
                camera_entity: camera,
                target: RenderTarget::Image(self.image.image()),
                viewport,
                mapping: projection.view_mapping(pose, viewport).unwrap().into(),
                order: 0,
                load,
            }
        }

        fn draw(&mut self, world: &World, views: &[ExtractedView]) -> Frame {
            self.try_draw(world, views).unwrap()
        }

        fn try_draw(
            &mut self,
            world: &World,
            views: &[ExtractedView],
        ) -> Result<Frame, nara_render_core::gpu::WgpuRenderError> {
            let mut extracted = ExtractedViews::default();
            for (order, &view) in views.iter().enumerate() {
                extracted.push(ExtractedView {
                    order: order as i32,
                    ..view
                });
            }
            let packet = build_image_render_frame_packet(
                self.generation,
                self.frame,
                &extracted,
                self.image,
            )
            .unwrap()
            .unwrap();
            let (output, report) = self
                .renderer
                .render_to_image(world, &RenderInput::capture(world, packet))?;
            self.frame += 1;
            self.renderer.check_errors().unwrap();
            let extent = self.image.extent();
            let mut encoder = self
                .gpu
                .device()
                .create_command_encoder(&Default::default());
            encoder.copy_texture_to_buffer(
                output.native_texture().unwrap().as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &self.readback,
                    layout: wgpu::TexelCopyBufferLayout {
                        bytes_per_row: Some(self.stride),
                        ..Default::default()
                    },
                },
                wgpu::Extent3d {
                    width: extent.width,
                    height: extent.height,
                    depth_or_array_layers: 1,
                },
            );
            let submission = self.gpu.queue().submit([encoder.finish()]);
            let (tx, rx) = std::sync::mpsc::channel();
            let slice = self.readback.slice(..);
            slice.map_async(wgpu::MapMode::Read, move |result| tx.send(result).unwrap());
            let timeout = Duration::from_secs(15);
            self.gpu
                .device()
                .poll(wgpu::PollType::Wait {
                    submission_index: Some(submission),
                    timeout: Some(timeout),
                })
                .unwrap();
            rx.recv_timeout(timeout).unwrap().unwrap();
            let mapped = slice.get_mapped_range().unwrap();
            let rgba = mapped
                .chunks_exact(self.stride as usize)
                .flat_map(|row| {
                    row[..extent.width as usize * 4]
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .copied()
                })
                .collect();
            drop(mapped);
            self.readback.unmap();
            drop(output);
            self.renderer.poll_gpu().unwrap();
            Ok(Frame {
                extent,
                rgba,
                work: report.work,
                passes: report
                    .pass_ids(nara_render_core::RenderFrameTarget::Image(self.image))
                    .to_vec(),
            })
        }
    }

    #[derive(Default)]
    struct HistoryObservations {
        reject: bool,
        cuts: Vec<(bool, bool)>,
    }
    type Observations = Arc<std::sync::Mutex<HistoryObservations>>;
    struct HistoryProbe(Observations);
    impl nara_render_3d::RenderFeature3d for HistoryProbe {
        fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
            nara_render_3d::FeatureDescriptor::new(
                nara_render_3d::RenderFeature3dStage::AfterTransparent,
            )
        }
        fn prepare(
            &mut self,
            _: &mut nara_render_3d::RenderFeature3dPrepare<'_, '_>,
            board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
        ) -> Result<(), nara_render_core::gpu::WgpuRenderError> {
            let temporal = &board.attachments().temporal;
            let mut seen = self.0.lock().unwrap();
            seen.cuts
                .push((temporal.reset_geometry, temporal.reset_lighting));
            if std::mem::take(&mut seen.reject) {
                return Err(nara_render_core::gpu::WgpuRenderError::InvalidTarget(
                    "history probe abort",
                ));
            }
            Ok(())
        }
    }
    fn history_scene() -> (RenderTest, World, ExtractedView, Observations) {
        let mut test = RenderTest::new(64, 64);
        let seen = Observations::default();
        test.renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
            .unwrap()
            .register_feature(HistoryProbe(seen.clone()));
        let mut world = World::new();
        let camera = world.spawn(Camera::pbr_3d()).id();
        let view = test.view(
            camera,
            ViewportRect::new(0, 0, 64, 64).unwrap(),
            camera_pose(Vec3::new(0., 1.6, 6.), Vec3::ZERO),
            CameraProjection::Perspective {
                near: 0.1,
                far: Some(60.),
                fov_y: 0.9,
            },
            ViewLoadOp::Clear(Color::BLACK),
        );
        box_mesh(&mut world, Vec3::ZERO, Vec3::splat(2.), Color::WHITE);
        (test, world, view, seen)
    }

    #[test]
    #[ignore = "requires native GPU"]
    fn msaa_changes_reset_geometry_on_both_edges_even_after_a_failed_submission() {
        let (mut test, mut world, view, seen) = history_scene();
        let old = CameraCut3d::default();
        let latest = CameraCut3d::default();
        world.entity_mut(view.camera_entity).insert(latest);
        for (samples, abort) in [
            (MsaaSamples::Off, false),
            (MsaaSamples::X4, true),
            (MsaaSamples::X4, false),
            (MsaaSamples::Off, false),
            (MsaaSamples::Off, false),
        ] {
            world
                .get_mut::<Camera>(view.camera_entity)
                .unwrap()
                .pbr_mut()
                .unwrap()
                .msaa = samples;
            seen.lock().unwrap().reject = abort;
            let result = test.try_draw(&world, &[view]);
            if abort {
                assert!(matches!(
                    result,
                    Err(nara_render_core::gpu::WgpuRenderError::InvalidTarget(
                        "history probe abort"
                    ))
                ));
            } else {
                result.unwrap();
            }
        }
        world
            .get_mut::<Camera>(view.camera_entity)
            .unwrap()
            .pbr_mut()
            .unwrap()
            .history_cut = Some(old);
        test.draw(&world, &[view]);
        world
            .entity_mut(view.camera_entity)
            .insert(CameraCut3d::default());
        test.draw(&world, &[view]);
        assert_eq!(
            seen.lock()
                .unwrap()
                .cuts
                .iter()
                .map(|c| c.0)
                .collect::<Vec<_>>(),
            [true, true, true, true, false, false, true]
        );
    }

    #[test]
    #[ignore = "requires native GPU"]
    fn godray_history_tracks_admitted_shadows_and_resolution_but_not_intensity() {
        let (mut test, mut world, view, seen) = history_scene();
        world.insert_resource(ShadowConfig3d {
            cascade_resolution: 256,
            shadow_distance: 45.,
            ..Default::default()
        });
        let light = sun(&mut world, Vec3::new(0., 16., -30.), 3., false);
        let rays = world
            .spawn(VolumetricGodrays3d {
                enabled: true,
                intensity: 1.,
                density: 0.04,
                resolution_scale: 0.5,
                ..Default::default()
            })
            .id();
        for (shadows, intensity, scale) in [
            (false, 1., 0.5),
            (true, 1., 0.5),
            (true, 2., 0.5),
            (true, 2., 1.),
            (false, 2., 1.),
            (false, 1., 0.5),
        ] {
            world
                .get_mut::<DirectionalLight>(light)
                .unwrap()
                .shadows_enabled = shadows;
            let mut config = world.get_mut::<VolumetricGodrays3d>(rays).unwrap();
            config.intensity = intensity;
            config.resolution_scale = scale;
            test.draw(&world, &[view]);
        }
        assert_eq!(
            seen.lock().unwrap().cuts,
            [
                (true, true),
                (false, true),
                (false, false),
                (false, true),
                (false, true),
                (false, false)
            ]
        );
    }

    #[test]
    #[ignore = "requires native GPU"]
    fn lut_slot_swap_preserves_lighting_history_while_domain_and_content_changes_reset_it() {
        use nara_render_data::{ColorGradingLut, ColorGradingSettings, LutDomain};
        let (mut test, mut world, view, seen) = history_scene();
        let a = ColorGradingLut::try_new(2, [[0, 0, 0, 255]; 8]).unwrap();
        let mut b = ColorGradingLut::try_new(2, [[255, 0, 0, 255]; 8]).unwrap();
        b.domain = LutDomain::Srgb;
        let mut grading = ColorGradingSettings {
            enabled: true,
            lut: Some(a),
            secondary_lut: Some(b),
            lut_blend: 0.49,
            ..Default::default()
        };
        for step in 0..4 {
            match step {
                1 => {
                    std::mem::swap(&mut grading.lut, &mut grading.secondary_lut);
                    grading.lut_blend = 0.51;
                }
                2 => grading.lut.as_mut().unwrap().domain = LutDomain::Linear,
                3 => {
                    grading.secondary_lut =
                        Some(ColorGradingLut::try_new(2, [[0, 255, 0, 255]; 8]).unwrap())
                }
                _ => {}
            }
            world.entity_mut(view.camera_entity).insert(grading.clone());
            test.draw(&world, &[view]);
        }
        assert_eq!(
            seen.lock().unwrap().cuts,
            [(true, true), (false, false), (false, true), (false, true)]
        );
    }

    fn camera_pose(position: Vec3, target: Vec3) -> Mat4 {
        Transform::from_translation(position)
            .try_looking_at(target, Vec3::Y)
            .unwrap()
            .affine()
            .into()
    }

    fn sun(world: &mut World, position: Vec3, intensity: f32, shadows_enabled: bool) -> Entity {
        let transform = Transform::from_translation(position)
            .try_looking_at(Vec3::ZERO, Vec3::Z)
            .unwrap();
        world
            .spawn((
                DirectionalLight {
                    color: Color::WHITE,
                    intensity,
                    shadows_enabled,
                },
                GlobalTransform::from_transform(transform),
            ))
            .id()
    }

    fn box_mesh(world: &mut World, center: Vec3, size: Vec3, color: Color) -> Entity {
        let transform = Transform::from_translation(center);
        let material = Material3dAsset::new(Material3dDescriptor {
            base_color: color,
            shading_model: ShadingModel3d::Unlit,
            ..Default::default()
        })
        .unwrap();
        world
            .spawn((
                Mesh3d::from_mesh(geometry::cuboid(size).unwrap()),
                StandardMaterial::from_asset(Arc::new(material)),
                transform,
                GlobalTransform::from_transform(transform),
            ))
            .id()
    }

    fn brightness(pixel: [u8; 4]) -> u16 {
        pixel[..3].iter().copied().map(u16::from).sum()
    }

    fn brighter_pixels(lit: &Frame, reference: &Frame, threshold: u16) -> usize {
        lit.rgba
            .iter()
            .zip(&reference.rgba)
            .filter(|(a, b)| brightness(**a) > brightness(**b) + threshold)
            .count()
    }

    fn rgb_delta(a: [u8; 4], b: [u8; 4]) -> u32 {
        (0..3)
            .map(|channel| u32::from(a[channel].abs_diff(b[channel])))
            .sum()
    }

    fn mean_rgb_delta(a: &Frame, b: &Frame) -> f64 {
        let sum: u64 = a
            .rgba
            .iter()
            .zip(&b.rgba)
            .map(|(&a, &b)| u64::from(rgb_delta(a, b)))
            .sum();
        sum as f64 / a.rgba.len() as f64
    }

    fn split_rgb_delta(frame: &Frame) -> f64 {
        let width = frame.extent.width as usize / 2;
        let sum: u64 = frame
            .rgba
            .chunks_exact(2 * width)
            .flat_map(|row| {
                row[..width].iter().zip(&row[width..]).map(|(&a, &b)| {
                    // Independent raster coordinates can round a channel in either direction.
                    a[..3]
                        .iter()
                        .zip(b)
                        .map(|(&a, b)| u64::from(a.abs_diff(b).saturating_sub(2)))
                        .sum::<u64>()
                })
            })
            .sum();
        2.0 * sum as f64 / frame.rgba.len() as f64
    }

    fn split_frame_delta(before: &Frame, after: &Frame, half: usize) -> f64 {
        let width = before.extent.width as usize / 2;
        let range = half * width..(half + 1) * width;
        let sum: u64 = before
            .rgba
            .chunks_exact(2 * width)
            .zip(after.rgba.chunks_exact(2 * width))
            .flat_map(|(before, after)| before[range.clone()].iter().zip(&after[range.clone()]))
            .map(|(&a, &b)| u64::from(rgb_delta(a, b)))
            .sum();
        2.0 * sum as f64 / before.rgba.len() as f64
    }

    fn assert_volume_history(
        test: &mut RenderTest,
        world: &mut World,
        initial_views: &[ExtractedView; 2],
        views: &[ExtractedView; 2],
        capture: &str,
    ) {
        let previous = test.draw(world, initial_views);
        for _ in 0..3 {
            test.draw(world, initial_views);
        }
        let reset = |world: &mut World, index: usize| {
            world
                .entity_mut(views[index].camera_entity)
                .insert(CameraCut3d::default());
        };
        reset(world, 0);
        let mut last = test.draw(world, views);
        if views[0].mapping != initial_views[0].mapping {
            assert!(
                mean_rgb_delta(&last, &previous) > 1.0,
                "{capture}: no visible camera pan"
            );
        }
        let mut smoothed_delta = 0.0;
        let mut unfiltered_delta = 0.0;
        for _ in 0..8 {
            reset(world, 0);
            let frame = test.draw(world, views);
            unfiltered_delta += split_frame_delta(&last, &frame, 0);
            smoothed_delta += split_frame_delta(&last, &frame, 1);
            last = frame;
        }
        assert!(
            smoothed_delta < unfiltered_delta * 0.9,
            "{capture}: smoothed frame delta {smoothed_delta}, unfiltered {unfiltered_delta}"
        );
        last.capture(capture);
        reset(world, 0);
        reset(world, 1);
        let cut_delta = split_rgb_delta(&test.draw(world, views));
        assert!(
            cut_delta < 0.04,
            "{capture}: cut pair differed by {cut_delta}"
        );
        test.draw(world, views);
        for _ in 0..5 {
            test.draw(world, views).assert_no_allocations();
        }
    }

    fn twilight() -> Color {
        Color::rgb(0.008, 0.012, 0.027)
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn fft_ocean_displaces_the_surface_and_forms_whitecaps_without_steady_allocations() {
        let mut test = RenderTest::new(160, 112);
        let mut world = World::new();
        sun(&mut world, Vec3::new(6.0, 12.0, -4.0), 2.5, false);
        world.insert_resource(VirtualTime::default());
        let water = world
            .spawn((
                Water3d {
                    size: Vec2::splat(20.0),
                    subdivisions: 64,
                    wave_amplitude: 0.0,
                    foam_depth: 0.0,
                    ..Default::default()
                },
                Transform::IDENTITY,
                GlobalTransform::IDENTITY,
            ))
            .id();
        let camera = world.spawn(Camera::pbr_3d()).id();
        let view = test.view(
            camera,
            ViewportRect::from_extent(test.image.extent()).unwrap(),
            camera_pose(Vec3::new(0.0, 8.0, 20.0), Vec3::ZERO),
            CameraProjection::Perspective {
                fov_y: FRAC_PI_4,
                near: 0.1,
                far: Some(100.0),
            },
            ViewLoadOp::Clear(twilight()),
        );
        let gerstner = test.draw(&world, &[view]);
        let sky = gerstner.pixel(0, 0);
        let with_foam = OceanSpectrumConfig {
            amplitude_scale: 1.8,
            ..Default::default()
        };
        for resolution in [64, 128, 256] {
            let config = OceanSpectrumConfig {
                resolution,
                ..with_foam
            };
            world.get_mut::<Water3d>(water).unwrap().wave_model =
                WaterWaveModel::FftSpectrum(OceanSpectrumConfig {
                    foam_strength: 0.0,
                    ..config
                });
            let no_foam = test.draw(&world, &[view]);
            let displaced_edge = gerstner
                .rgba
                .iter()
                .zip(&no_foam.rgba)
                .filter(|(calm, moving)| (**calm == sky) != (**moving == sky))
                .count();
            assert!(
                displaced_edge > 35,
                "{resolution}: only {displaced_edge} displaced edge pixels"
            );
            world.get_mut::<Water3d>(water).unwrap().wave_model =
                WaterWaveModel::FftSpectrum(config);
            let breaking = test.draw(&world, &[view]);
            breaking.assert_no_allocations();
            let whitecaps = brighter_pixels(&breaking, &no_foam, 30);
            assert!(
                whitecaps > 20,
                "{resolution}: only {whitecaps} bright whitecap pixels"
            );
            if resolution == 128 {
                breaking.capture("fft-ocean-whitecaps");
            }
        }
        world.get_mut::<Water3d>(water).unwrap().wave_model = WaterWaveModel::Gerstner;
        let switched = test.draw(&world, &[view]);
        switched.assert_no_allocations();
        assert_eq!(switched.rgba, gerstner.rgba);
        world.get_mut::<Water3d>(water).unwrap().wave_model =
            WaterWaveModel::FftSpectrum(OceanSpectrumConfig {
                resolution: 256,
                ..with_foam
            });
        let stationary = test.draw(&world, &[view]);
        stationary.assert_no_allocations();
        for frame in 1..=8 {
            world.resource_mut::<VirtualTime>().elapsed = Duration::from_millis(frame * 230);
            let evolved = test.draw(&world, &[view]);
            evolved.assert_no_allocations();
            assert!(
                brighter_pixels(&evolved, &stationary, 24) > 80,
                "ocean phase did not visibly evolve on frame {frame}"
            );
        }

        // A flat FFT surface over the same shallow bottom isolates the caustic contribution.
        box_mesh(
            &mut world,
            Vec3::new(0.0, -0.85, 0.0),
            Vec3::new(24.0, 0.5, 24.0),
            Color::rgb(0.28, 0.23, 0.14),
        );
        let shallow = OceanSpectrumConfig {
            resolution: 256,
            amplitude_scale: 0.0,
            caustic_strength: 0.0,
            ..with_foam
        };
        world.get_mut::<Water3d>(water).unwrap().wave_model = WaterWaveModel::FftSpectrum(shallow);
        let unlit_bottom = test.draw(&world, &[view]);
        world.get_mut::<Water3d>(water).unwrap().wave_model =
            WaterWaveModel::FftSpectrum(OceanSpectrumConfig {
                caustic_strength: 0.85,
                ..shallow
            });
        let shimmer = test.draw(&world, &[view]);
        assert!(brighter_pixels(&shimmer, &unlit_bottom, 20) > 160);
        shimmer.capture("fft-ocean-shallow-caustics");
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn clouds_light_the_sky_behind_opaque_geometry_in_off_and_x4_split_views() {
        let mut test = RenderTest::new(193, 97);
        let mut world = World::new();
        sun(&mut world, Vec3::new(5.0, 11.0, -9.0), 4.0, false);
        box_mesh(
            &mut world,
            Vec3::new(0.0, 7.4, -12.0),
            Vec3::new(2.8, 5.0, 1.0),
            Color::rgb(0.19, 0.025, 0.02),
        );
        let left = world.spawn(Camera::pbr_3d()).id();
        let right = world.spawn(Camera::pbr_3d()).id();
        let projection = CameraProjection::Perspective {
            fov_y: FRAC_PI_4,
            near: 0.1,
            far: None,
        };
        let views = [
            test.view(
                left,
                ViewportRect::new(0, 0, 95, 97).unwrap(),
                camera_pose(Vec3::new(0.0, 2.0, 0.0), Vec3::new(0.0, 6.5, -10.0)),
                projection,
                ViewLoadOp::Clear(twilight()),
            ),
            test.view(
                right,
                ViewportRect::new(95, 0, 98, 97).unwrap(),
                camera_pose(Vec3::new(20.0, 4.0, 0.0), Vec3::new(20.0, -4.0, -8.0)),
                projection,
                ViewLoadOp::ClearViewport(Color::rgb(0.035, 0.012, 0.009)),
            ),
        ];
        let clouds = world
            .spawn(VolumetricClouds3d {
                enabled: false,
                ..Default::default()
            })
            .id();
        for (samples, capture) in [
            (MsaaSamples::Off, "clouds-off"),
            (MsaaSamples::X4, "clouds-x4"),
        ] {
            for camera in [left, right] {
                world
                    .get_mut::<Camera>(camera)
                    .unwrap()
                    .pbr_mut()
                    .unwrap()
                    .msaa = samples;
            }
            world.get_mut::<VolumetricClouds3d>(clouds).unwrap().enabled = false;
            let clear = test.draw(&world, &views);
            world.get_mut::<VolumetricClouds3d>(clouds).unwrap().enabled = true;
            let cloudy = test.draw(&world, &views);
            cloudy.capture(capture);
            let bright = brighter_pixels(&cloudy, &clear, 36);
            assert!(
                bright > 600,
                "{samples:?}: only {bright} pixels brightened by clouds"
            );
            let obstacle = clear.pixel(47, 48);
            assert!(
                obstacle[0] > obstacle[2].saturating_add(30),
                "foreground marker is missing: {obstacle:?}"
            );
            for y in 38..58 {
                for x in 41..54 {
                    assert_eq!(
                        cloudy.pixel(x, y),
                        clear.pixel(x, y),
                        "{samples:?} leaked onto the foreground at ({x},{y})"
                    );
                }
            }
            for (cloudy_row, clear_row) in cloudy
                .rgba
                .as_chunks::<193>()
                .0
                .iter()
                .zip(clear.rgba.as_chunks::<193>().0.iter())
            {
                assert_eq!(
                    cloudy_row[95..],
                    clear_row[95..],
                    "{samples:?} cloud draw leaked into the downward view"
                );
            }
            for _ in 0..8 {
                let steady = test.draw(&world, &views);
                steady.assert_no_allocations();
                assert_eq!(steady.pixel(47, 48), obstacle);
                assert_eq!(steady.pixel(120, 48), clear.pixel(120, 48));
                assert!(brighter_pixels(&steady, &clear, 36) > 600);
            }
        }
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn curved_cloud_deck_reaches_the_horizon_and_stops_at_the_planet() {
        let mut test = RenderTest::new(258, 81);
        let mut world = World::new();
        sun(&mut world, Vec3::new(5.0, 11.0, -9.0), 4.0, false);
        let eye = Vec3::Y * 2.0;
        let offset = Vec3::new(33_554_432.0, 0.0, -33_554_432.0);
        let cameras = [
            world.spawn(Camera::pbr_3d()).id(),
            world.spawn(Camera::pbr_3d()).id(),
        ];
        let views = [Vec3::ZERO, offset]
            .into_iter()
            .zip(cameras)
            .map(|(offset, camera)| {
                test.view(
                    camera,
                    ViewportRect::new(if offset == Vec3::ZERO { 0 } else { 129 }, 0, 129, 81)
                        .unwrap(),
                    Mat4::from_translation(eye + offset),
                    CameraProjection::Perspective {
                        fov_y: 0.11,
                        near: 0.1,
                        far: None,
                    },
                    ViewLoadOp::ClearViewport(twilight()),
                )
            })
            .collect::<Vec<_>>();
        let clear = test.draw(&world, &views);
        world.spawn(VolumetricClouds3d {
            coverage: 1.0,
            density: 0.09,
            cloud_scale: 1.0 / 512.0,
            weather_scale: 1.0 / 16_384.0,
            shadow_strength: 0.0,
            resolution_scale: 1.0,
            ..Default::default()
        });
        let cloudy = test.draw(&world, &views);
        cloudy.capture("curved-cloud-horizon");
        for y in [39, 40, 41] {
            let visible = (0..129)
                .filter(|&x| brightness(cloudy.pixel(x, y)) > brightness(clear.pixel(x, y)) + 12)
                .count();
            assert!(visible > 100, "row {y}: only {visible} cloudy pixels");
        }
        for x in 0..129 {
            assert_eq!(cloudy.pixel(x, 45), clear.pixel(x, 45));
        }
        let error = split_rgb_delta(&cloudy);
        assert!(error < 0.04, "horizon changed at large world XZ: {error}");

        // Atmospheric distance fog must attenuate horizon cloud opacity alongside cloud radiance
        // so distant clouds dissolve into the bright horizon sky instead of compositing black.
        for cam in cameras {
            world.entity_mut(cam).insert(nara_render_3d::Fog3d {
                mode: nara_render_3d::FogMode3d::Exponential { density: 0.002 },
                height_falloff: 0.02,
                color: Color::rgb(0.45, 0.62, 0.80),
                ..Default::default()
            });
        }
        let fogged = test.draw(&world, &views);
        fogged.capture("curved-cloud-horizon-fogged");
        for y in [38, 39, 40, 41, 42] {
            for x in (8..120).step_by(8) {
                let sky_luma = brightness(clear.pixel(x, y));
                let fog_luma = brightness(fogged.pixel(x, y));
                assert!(
                    fog_luma + 6 >= sky_luma,
                    "horizon pixel ({x}, {y}) darkened under fogged clouds: clear={sky_luma}, fogged={fog_luma}"
                );
            }
        }
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn cloud_shadow_darkens_a_lit_pbr_receiver_and_clears_when_disabled() {
        let mut test = RenderTest::new(129, 97);
        let mut world = World::new();
        sun(&mut world, Vec3::new(4.0, 11.0, -3.0), 2.5, false);
        let pose = Transform::from_translation(Vec3::NEG_Y * 0.5);
        world.spawn((
            Mesh3d::from_mesh(geometry::cuboid(Vec3::new(120.0, 1.0, 120.0)).unwrap()),
            StandardMaterial::default(),
            pose,
            GlobalTransform::from_transform(pose),
        ));
        let camera = world.spawn(Camera::pbr_3d()).id();
        let view = test.view(
            camera,
            ViewportRect::from_extent(test.image.extent()).unwrap(),
            camera_pose(Vec3::new(0.0, 16.0, 18.0), Vec3::ZERO),
            CameraProjection::default(),
            ViewLoadOp::Clear(twilight()),
        );
        let clear = test.draw(&world, &[view]);
        let clouds = world
            .spawn(VolumetricClouds3d {
                coverage: 1.0,
                density: 0.12,
                ..Default::default()
            })
            .id();
        let shadow = test.draw(&world, &[view]);
        clear.capture("cloud-shadow-clear");
        shadow.capture("cloud-shadow-pbr");
        assert!(brightness(clear.pixel(64, 48)) > 180);
        assert!(brightness(shadow.pixel(64, 48)) + 90 < brightness(clear.pixel(64, 48)));
        assert!(
            shadow
                .passes
                .iter()
                .any(|pass| pass.0 == "3d.shared_prepare")
        );
        world.get_mut::<VolumetricClouds3d>(clouds).unwrap().enabled = false;
        let disabled = test.draw(&world, &[view]);
        assert_eq!(disabled.rgba, clear.rgba);
        assert!(
            !disabled
                .passes
                .iter()
                .any(|pass| pass.0 == "3d.shared_prepare")
        );
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn cloud_projection_shadows_its_directional_caster_on_mesh_and_terrain() {
        use nara_render_core::PostProcessMode;
        use nara_world_3d::{Heightfield3dAsset, Terrain3d};

        let mut test = RenderTest::new(129, 97);
        test.image = test.image.with_post_process_mode(PostProcessMode::Disabled);
        let mut world = World::new();
        // The red light is dominant by entity order, but only the blue light projects shadows.
        let mut lights = [world.spawn_empty().id(), world.spawn_empty().id()];
        lights.sort_unstable_by_key(|light| light.to_bits());
        for (entity, color, shadows, position) in [
            (
                lights[0],
                Color::rgb(1.0, 0.0, 0.0),
                false,
                Vec3::new(3.0, 12.0, 0.0),
            ),
            (
                lights[1],
                Color::rgb(0.0, 0.0, 1.0),
                true,
                Vec3::new(-3.0, 12.0, 0.0),
            ),
        ] {
            let transform = Transform::from_translation(position)
                .try_looking_at(Vec3::ZERO, Vec3::Z)
                .unwrap();
            world.entity_mut(entity).insert((
                DirectionalLight {
                    color,
                    intensity: 1.8,
                    shadows_enabled: shadows,
                },
                transform,
                GlobalTransform::from_transform(transform),
            ));
        }
        world.insert_resource(ShadowConfig3d {
            cascade_resolution: 256,
            ..Default::default()
        });
        let mesh_pose = Transform::from_xyz(-3.0, -0.5, 0.0);
        world.spawn((
            Mesh3d::from_mesh(geometry::cuboid(Vec3::new(5.6, 1.0, 8.0)).unwrap()),
            StandardMaterial::default(),
            mesh_pose,
            GlobalTransform::from_transform(mesh_pose),
        ));
        let mut terrain =
            Terrain3d::new(Heightfield3dAsset::flat(17, 17, Vec2::new(5.6, 8.0), 1.0).unwrap());
        terrain.settings.layers[0].base_color = Color::WHITE;
        terrain.settings.layers[0].uv_scale = 0.0;
        let terrain_pose = Transform::from_xyz(3.0, 0.0, 0.0);
        world.spawn((
            terrain,
            terrain_pose,
            GlobalTransform::from_transform(terrain_pose),
        ));
        let camera = world.spawn(Camera::pbr_3d()).id();
        let view = test.view(
            camera,
            ViewportRect::from_extent(test.image.extent()).unwrap(),
            camera_pose(Vec3::new(0.0, 12.0, 0.5), Vec3::ZERO),
            CameraProjection::Orthographic {
                zoom: 1.0,
                height: 8.0,
                near: 0.1,
                far: 50.0,
            },
            ViewLoadOp::Clear(Color::BLACK),
        );
        let clear = test.draw(&world, &[view]);
        world.spawn(VolumetricClouds3d {
            coverage: 1.0,
            density: 0.12,
            temporal_blend: 0.0,
            ..Default::default()
        });
        let shadow = test.draw(&world, &[view]);
        clear.capture("cloud-shadow-two-directionals-clear");
        shadow.capture("cloud-shadow-two-directionals");
        for x in [28, 100] {
            let before = clear.pixel(x, 48);
            let after = shadow.pixel(x, 48);
            assert!(
                before[0] > 80 && before[2] > 80,
                "unlit receiver at {x}: {before:?}"
            );
            assert!(
                after[0].abs_diff(before[0]) <= 3 && after[2].saturating_add(50) < before[2],
                "cloud shadow at {x}: {before:?} -> {after:?}"
            );
        }
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn cloud_history_matches_explicitly_jittered_projection() {
        let mut test = RenderTest::new(128, 64);
        let mut world = World::new();
        sun(&mut world, Vec3::new(4.0, 7.0, -6.0), 3.0, false);
        let clouds = world
            .spawn(VolumetricClouds3d {
                enabled: false,
                coverage: 0.72,
                ray_steps: 8,
                light_steps: 3,
                shadow_strength: 0.0,
                resolution_scale: 1.0,
                ..Default::default()
            })
            .id();
        let jitter = TemporalJitter3d {
            scale: 8.0,
            ..Default::default()
        };
        let jittered = world.spawn((Camera::pbr_3d(), jitter)).id();
        let explicit = world.spawn(Camera::pbr_3d()).id();
        let projection = CameraProjection::default();
        let pose = Mat4::from_translation(Vec3::Y * 2.0);
        let make_view = |x, camera| {
            test.view(
                camera,
                ViewportRect::new(x, 0, 64, 64).unwrap(),
                pose,
                projection,
                ViewLoadOp::ClearViewport(twilight()),
            )
        };
        let left = make_view(0, jittered);
        let right = make_view(64, explicit);
        let stable = projection.projection_matrix(right.viewport).unwrap();
        let views = |index| {
            let pixels = halton_2_3(index, jitter.sample_count) * jitter.scale;
            let ndc = pixels * Vec2::new(2.0 / 64.0, -2.0 / 64.0);
            let raster = Mat4::from_translation(ndc.extend(0.0)) * stable;
            // Insert the same jitter into the reference view's projection and keep its
            // stable projection for the temporal camera-cut check.
            let mapping = ViewMapping3d::from_camera(pose, raster)
                .unwrap()
                .with_projection(stable)
                .unwrap();
            [
                left,
                ExtractedView {
                    mapping: mapping.into(),
                    ..right
                },
            ]
        };
        let clear = test.draw(&world, &views(0));
        world.get_mut::<VolumetricClouds3d>(clouds).unwrap().enabled = true;
        for index in 1..=jitter.sample_count {
            let frame = test.draw(&world, &views(index));
            let delta = split_rgb_delta(&frame);
            assert!(delta < 0.08, "sample {index}: cloud RGB delta {delta}");
            assert!(brighter_pixels(&frame, &clear, 12) > 100);
            if index == jitter.sample_count {
                frame.capture("cloud-raster-jitter-pair");
            }
        }
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn cloud_history_smooths_jitter_and_camera_cuts_discard_it() {
        let mut test = RenderTest::new(258, 81);
        let mut world = World::new();
        sun(&mut world, Vec3::new(4.0, 7.0, -6.0), 3.0, false);
        world.spawn(VolumetricClouds3d {
            coverage: 0.72,
            ray_steps: 8,
            light_steps: 3,
            shadow_strength: 0.0,
            ..Default::default()
        });
        let make_view = |x, camera, dx| {
            test.view(
                camera,
                ViewportRect::new(x, 0, 129, 81).unwrap(),
                camera_pose(Vec3::Y * 2.0, Vec3::new(dx, 5.0, -10.0)),
                CameraProjection::default(),
                ViewLoadOp::ClearViewport(twilight()),
            )
        };
        let cameras = [
            world.spawn(Camera::pbr_3d()).id(),
            world.spawn(Camera::pbr_3d()).id(),
        ];
        let views = [
            make_view(0, cameras[0], 0.0),
            make_view(129, cameras[1], 0.0),
        ];
        let panned = std::array::from_fn::<_, 2, _>(|i| ExtractedView {
            id: views[i].id,
            ..make_view(i as u32 * 129, cameras[i], 0.5)
        });
        assert_volume_history(
            &mut test,
            &mut world,
            &views,
            &panned,
            "cloud-temporal-pair",
        );
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn godray_history_smooths_jitter_and_camera_cuts_discard_it() {
        let mut test = RenderTest::new(258, 81);
        let mut world = World::new();
        world.insert_resource(ShadowConfig3d {
            cascade_resolution: 256,
            shadow_distance: 65.0,
            ..Default::default()
        });
        sun(&mut world, Vec3::new(0.0, 13.0, -20.0), 3.0, true);
        box_mesh(
            &mut world,
            Vec3::new(0.0, 3.9, -13.0),
            Vec3::new(2.5, 7.0, 1.6),
            Color::rgb(0.17, 0.13, 0.10),
        );
        world.spawn(VolumetricGodrays3d {
            intensity: 1.4,
            density: 0.046,
            anisotropy: 0.55,
            max_distance: 35.0,
            ray_steps: 8,
            dust_strength: 0.95,
            dust_scale: 0.14,
            ..Default::default()
        });
        let cameras = [
            world.spawn(Camera::pbr_3d()).id(),
            world.spawn(Camera::pbr_3d()).id(),
        ];
        let views = std::array::from_fn::<_, 2, _>(|i| {
            test.view(
                cameras[i],
                ViewportRect::new(i as u32 * 129, 0, 129, 81).unwrap(),
                camera_pose(Vec3::new(0.0, 1.7, 6.0), Vec3::new(0.0, 1.7, -4.0)),
                CameraProjection::Perspective {
                    fov_y: 0.74,
                    near: 0.1,
                    far: None,
                },
                ViewLoadOp::ClearViewport(twilight()),
            )
        });
        assert_volume_history(
            &mut test,
            &mut world,
            &views,
            &views,
            "godrays-temporal-pair",
        );
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn weather_and_dust_follow_global_wind_when_local_cloud_wind_is_zero() {
        let mut test = RenderTest::new(129, 97);
        let mut world = World::new();
        world.insert_resource(VirtualTime::default());
        world.spawn(WorldWind3d {
            direction: Vec2::new(1.0, 0.3),
            speed: 9.0,
            ..Default::default()
        });
        world.insert_resource(ShadowConfig3d {
            cascade_resolution: 256,
            shadow_distance: 65.0,
            ..Default::default()
        });
        sun(&mut world, Vec3::new(2.0, 9.0, -24.0), 4.0, true);
        box_mesh(
            &mut world,
            Vec3::new(0.0, 4.0, -12.0),
            Vec3::new(2.0, 5.0, 1.1),
            Color::rgb(0.1, 0.07, 0.04),
        );
        let camera = world.spawn(Camera::pbr_3d()).id();
        let view = test.view(
            camera,
            ViewportRect::from_extent(test.image.extent()).unwrap(),
            camera_pose(Vec3::Y * 2.0, Vec3::new(0.0, 6.0, -10.0)),
            CameraProjection::default(),
            ViewLoadOp::Clear(twilight()),
        );
        let clouds = world
            .spawn(VolumetricClouds3d {
                wind_velocity: Vec2::ZERO,
                weather_scale: 0.003,
                weather_contrast: 1.6,
                shadow_strength: 0.0,
                temporal_blend: 0.0,
                ..Default::default()
            })
            .id();
        let before = test.draw(&world, &[view]);
        world.resource_mut::<VirtualTime>().elapsed = Duration::from_secs(37);
        let advected = test.draw(&world, &[view]);
        assert!(mean_rgb_delta(&before, &advected) > 16.0);
        advected.capture("advected-cumulus");
        world
            .get_mut::<VolumetricClouds3d>(clouds)
            .unwrap()
            .coverage = 1.0;
        let overcast = test.draw(&world, &[view]);
        assert!(brighter_pixels(&overcast, &advected, 24) > 800);
        overcast.capture("tall-overcast");
        world
            .get_mut::<VolumetricClouds3d>(clouds)
            .unwrap()
            .coverage = 0.0;
        let clear = test.draw(&world, &[view]);
        assert!(brighter_pixels(&advected, &clear, 24) > 500);
        clear.capture("weather-clear");

        let rays = world
            .spawn(VolumetricGodrays3d {
                intensity: 1.2,
                density: 0.04,
                anisotropy: 0.6,
                max_distance: 30.0,
                dust_strength: 0.95,
                dust_scale: 0.12,
                temporal_blend: 0.0,
                ray_steps: 48,
                ..Default::default()
            })
            .id();
        let dusty = test.draw(&world, &[view]);
        world.resource_mut::<VirtualTime>().elapsed += Duration::from_secs(2);
        let drifted = test.draw(&world, &[view]);
        assert!(mean_rgb_delta(&dusty, &drifted) > 1.8);
        assert!(brighter_pixels(&drifted, &clear, 20) > 600);
        world
            .get_mut::<VolumetricGodrays3d>(rays)
            .unwrap()
            .dust_strength = 0.0;
        let uniform = test.draw(&world, &[view]);
        assert!(mean_rgb_delta(&drifted, &uniform) > 1.8);
        drifted.capture("wind-driven-dust-shafts");
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn disabled_volumes_skip_color_stage_and_snapshots() {
        let mut test = RenderTest::new(64, 64);
        let mut world = World::new();
        world.spawn(VolumetricClouds3d {
            enabled: false,
            ..Default::default()
        });
        let godrays = world
            .spawn(VolumetricGodrays3d {
                enabled: false,
                ..Default::default()
            })
            .id();
        let camera = world.spawn(Camera::pbr_3d()).id();
        let extent = test.image.extent();
        let view = test.view(
            camera,
            ViewportRect::from_extent(extent).unwrap(),
            Mat4::IDENTITY,
            CameraProjection::default(),
            ViewLoadOp::Clear(twilight()),
        );
        for enabled in [false, true] {
            // Even enabled godrays require a camera with directional cascades.
            world
                .get_mut::<VolumetricGodrays3d>(godrays)
                .unwrap()
                .enabled = enabled;
            let frame = test.draw(&world, &[view]);
            assert!(
                !frame.passes.iter().any(|pass| matches!(
                    pass.0,
                    "3d.after_transparent"
                        | "3d.feature_depth_copy"
                        | "3d.feature_depth_resolve"
                        | "3d.scene_color_copy"
                        | "3d.feature_scratch"
                        | "nara.scene_output"
                )),
                "enabled={enabled}: {:?}",
                frame.passes
            );
        }
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn godrays_resolve_the_pillar_shadow_in_off_and_x4_split_views() {
        let mut test = RenderTest::new(193, 97);
        let mut world = World::new();
        world.insert_resource(ShadowConfig3d {
            cascade_resolution: 256,
            shadow_distance: 45.0,
            ..Default::default()
        });
        let sunlight = sun(&mut world, Vec3::new(0.0, 16.0, -30.0), 3.0, false);
        let pillar = box_mesh(
            &mut world,
            Vec3::new(0.0, 5.0, -12.0),
            Vec3::new(2.5, 7.0, 1.6),
            Color::rgb(0.17, 0.13, 0.10),
        );
        // Keep the cascades active when the pillar stops casting its shadow in the control frame.
        box_mesh(
            &mut world,
            Vec3::new(-3.8, 0.5, -12.0),
            Vec3::splat(0.8),
            Color::rgb(0.17, 0.13, 0.10),
        );
        let rays = world
            .spawn(VolumetricGodrays3d {
                intensity: 1.3,
                density: 0.048,
                anisotropy: 0.56,
                max_distance: 28.0,
                ray_steps: 48,
                ..Default::default()
            })
            .id();
        let left = world.spawn(Camera::pbr_3d()).id();
        let right = world.spawn(Camera::pbr_3d()).id();
        let projection = CameraProjection::Orthographic {
            zoom: 1.0,
            height: 10.0,
            near: 0.1,
            far: 60.0,
        };
        let views = [
            test.view(
                left,
                ViewportRect::new(0, 0, 95, 97).unwrap(),
                camera_pose(Vec3::new(0.0, 1.6, 6.0), Vec3::new(0.0, 1.6, -4.0)),
                projection,
                ViewLoadOp::Clear(twilight()),
            ),
            test.view(
                right,
                ViewportRect::new(95, 0, 98, 97).unwrap(),
                camera_pose(Vec3::new(12.0, 1.6, 6.0), Vec3::new(12.0, 1.6, -4.0)),
                projection,
                ViewLoadOp::ClearViewport(twilight()),
            ),
        ];
        for (samples, capture) in [
            (MsaaSamples::Off, "godrays-off"),
            (MsaaSamples::X4, "godrays-x4"),
        ] {
            for camera in [left, right] {
                world
                    .get_mut::<Camera>(camera)
                    .unwrap()
                    .pbr_mut()
                    .unwrap()
                    .msaa = samples;
            }
            world
                .get_mut::<DirectionalLight>(sunlight)
                .unwrap()
                .shadows_enabled = false;
            let no_cascades = test.draw(&world, &views);
            world.get_mut::<VolumetricGodrays3d>(rays).unwrap().enabled = false;
            let disabled = test.draw(&world, &views);
            assert_eq!(disabled.rgba, no_cascades.rgba);
            world.get_mut::<VolumetricGodrays3d>(rays).unwrap().enabled = true;
            world
                .get_mut::<DirectionalLight>(sunlight)
                .unwrap()
                .shadows_enabled = true;
            for frame in [&no_cascades, &disabled] {
                assert!(!frame.passes.iter().any(|pass| matches!(
                    pass.0,
                    "3d.after_transparent"
                        | "3d.feature_depth_copy"
                        | "3d.feature_depth_resolve"
                        | "3d.scene_color_copy"
                )));
            }
            let shadowed = test.draw(&world, &views);
            assert!(
                shadowed
                    .passes
                    .iter()
                    .any(|pass| pass.0 == "3d.after_transparent")
            );
            let brighter = sun(&mut world, Vec3::new(30.0, 5.0, 9.0), 20.0, false);
            world.get_mut::<DirectionalLight>(brighter).unwrap().color = Color::rgb(0.1, 0.3, 1.0);
            let with_brighter_light = test.draw(&world, &views);
            let distractor_delta = mean_rgb_delta(&with_brighter_light, &shadowed);
            assert!(
                distractor_delta < 3.5,
                "a different light changed the shafts: {distractor_delta}"
            );
            assert!(world.despawn(brighter));
            shadowed.capture(capture);
            world.entity_mut(pillar).insert(NotShadowCaster);
            let unshadowed = test.draw(&world, &views);
            world.entity_mut(pillar).remove::<NotShadowCaster>();
            let shadow = brightness(shadowed.pixel(47, 68));
            let lit = brightness(shadowed.pixel(75, 68));
            let same_pixel_unshadowed = brightness(unshadowed.pixel(47, 68));
            assert!(
                rgb_delta(no_cascades.pixel(47, 68), no_cascades.pixel(75, 68)) <= 6,
                "compare equal-depth sky pixels below the pillar"
            );
            assert!(
                lit > brightness(no_cascades.pixel(75, 68)) + 60,
                "{samples:?}: expected visible sunlight, observed {lit}"
            );
            assert!(
                lit > shadow + 40 && same_pixel_unshadowed > shadow + 40,
                "{samples:?}: lit={lit}, shadow={shadow}, same pixel without caster={same_pixel_unshadowed}"
            );
            assert!(
                rgb_delta(shadowed.pixel(120, 68), unshadowed.pixel(120, 68)) <= 8,
                "the adjoining view must remain sunlit"
            );
            let steady = test.draw(&world, &views);
            for _ in 0..8 {
                let frame = test.draw(&world, &views);
                frame.assert_no_allocations();
                assert!(mean_rgb_delta(&frame, &steady) < 3.5);
            }
        }
    }
}
