use std::time::Duration;

use nara_app::App;
use nara_asset::AssetPlugin;
use nara_core::{Color, Vec3};
use nara_render_3d::{
    AmbientLight, AtmosphericSky3d, Camera3d, DayNightCycle3d, DayNightMoonLight, DayNightSunLight,
    DirectionalLight, Fog3d, Render3dPlugin,
};
use nara_render_core::RenderPlugin;
use nara_scene::spatial::{GlobalTransform3d, Spatial3dPlugin, Transform3d};

#[test]
fn solar_path_crosses_east_and_west_at_the_equinox() {
    let cycle = DayNightCycle3d {
        day_of_year: 172.0 - 365.2422 * 0.25,
        ..Default::default()
    };
    let [dawn, noon, sunset, midnight] = [6.0, 12.0, 18.0, 0.0].map(|time_of_day_hours| {
        DayNightCycle3d {
            time_of_day_hours,
            ..cycle
        }
        .evaluate()
    });
    assert!(dawn.sun_direction.abs_diff_eq(Vec3::X, 1e-5));
    assert!(sunset.sun_direction.abs_diff_eq(Vec3::NEG_X, 1e-5));
    assert!((noon.sun_elevation_rad.to_degrees() - 55.0).abs() < 0.001);
    assert!((midnight.sun_elevation_rad.to_degrees() + 55.0).abs() < 0.001);
    assert!(noon.sun_intensity > sunset.sun_intensity);
    assert_eq!(midnight.sun_intensity, 0.0);
    assert_eq!(noon.star_visibility, 0.0);
    assert_eq!(midnight.star_visibility, 1.0);
    assert!(noon.ambient_intensity > midnight.ambient_intensity);
    assert!(sunset.horizon_fog_color.r > sunset.horizon_fog_color.b);
}

#[test]
fn orbit_wraps_and_full_moon_is_opposite_the_sun() {
    let cycle = DayNightCycle3d {
        time_of_day_hours: 0.0,
        lunar_day: 29.53059 * 0.5,
        ..Default::default()
    };
    let full = cycle.evaluate();
    assert_eq!(full.moon_phase, 0.5);
    assert!(full.moon_direction.abs_diff_eq(-full.sun_direction, 1e-5));
    assert!(full.moon_intensity > 0.0);
    for time_of_day_hours in [-24.0, 24.0, 48.0] {
        assert_eq!(
            DayNightCycle3d {
                time_of_day_hours,
                ..cycle
            }
            .evaluate(),
            full
        );
    }
    let new = DayNightCycle3d {
        lunar_day: 29.53059,
        ..cycle
    }
    .evaluate();
    assert_eq!(new.moon_phase, 0.0);
    assert_eq!(new.moon_intensity, 0.0);
    assert!(new.moon_direction.abs_diff_eq(new.sun_direction, 1e-5));
    let quarter = DayNightCycle3d {
        lunar_day: -29.53059 * 0.25,
        ..cycle
    }
    .evaluate();
    assert!((quarter.moon_phase - 0.75).abs() < 1e-6);

    let mut sky = AtmosphericSky3d::noon();
    cycle.apply_to_sky(&mut sky);
    assert_eq!(sky.sun_direction, full.sun_direction);
    assert_eq!(sky.moon_direction, full.moon_direction);
    assert_eq!(sky.moon_phase, full.moon_phase);
    assert_eq!(sky.star_intensity, full.star_visibility);
}

#[test]
fn nonfinite_orbital_and_atmospheric_inputs_have_finite_fallbacks() {
    let cycle = DayNightCycle3d {
        time_of_day_hours: f32::NAN,
        day_length_seconds: f32::NEG_INFINITY,
        latitude_deg: f32::INFINITY,
        axial_tilt_deg: f32::NAN,
        day_of_year: f32::NEG_INFINITY,
        lunar_day: f32::INFINITY,
        ..Default::default()
    };
    assert_eq!(cycle.evaluate(), DayNightCycle3d::default().evaluate());

    let sky = AtmosphericSky3d {
        sun_direction: Vec3::ZERO,
        moon_direction: Vec3::splat(f32::NAN),
        sun_color: Color::rgb(f32::INFINITY, 0.5, f32::NAN),
        moon_phase: f32::NEG_INFINITY,
        rayleigh_scattering: Vec3::splat(f32::INFINITY),
        mie_scattering: f32::NEG_INFINITY,
        mie_anisotropy: f32::NAN,
        ozone_absorption: Vec3::splat(f32::NAN),
        turbidity: f32::MAX,
        exposure: f32::NAN,
        ..Default::default()
    };
    let (horizon, zenith) = sky.sample_horizon_zenith();
    for sample in [horizon, zenith] {
        assert!(sample.is_finite());
        assert!(sample.min_element() >= 0.0);
    }
    let (horizon, zenith) = AtmosphericSky3d::sunset().sample_horizon_zenith();
    assert!(horizon.x > horizon.z, "{horizon}");
    assert!(zenith.is_finite());
}

#[test]
fn plugin_advances_and_drives_camera_and_lights_before_extraction() {
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        Spatial3dPlugin,
        RenderPlugin::default(),
        Render3dPlugin,
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    let camera = world
        .spawn((
            Camera3d::default(),
            AtmosphericSky3d::noon(),
            Fog3d::default(),
            DayNightCycle3d {
                time_of_day_hours: 23.5,
                day_length_seconds: 6.0,
                ..Default::default()
            },
        ))
        .id();
    let sun = world
        .spawn((DayNightSunLight, DirectionalLight::default()))
        .id();
    let moon = world
        .spawn((DayNightMoonLight, DirectionalLight::default()))
        .id();
    let ambient = world.spawn(AmbientLight::default()).id();

    app.update_with_delta(Duration::from_millis(250)).unwrap();
    let world = app.world();
    let cycle = world.get::<DayNightCycle3d>(camera).unwrap();
    assert_eq!(cycle.time_of_day_hours, 0.5);
    let sample = cycle.evaluate();
    let sky = world.get::<AtmosphericSky3d>(camera).unwrap();
    assert_eq!(sky.sun_direction, sample.sun_direction);
    assert_eq!(sky.moon_direction, sample.moon_direction);
    assert_eq!(
        world.get::<Fog3d>(camera).unwrap().color,
        sample.horizon_fog_color
    );
    assert_eq!(
        world.get::<AmbientLight>(ambient).unwrap().color,
        sample.ambient_color
    );
    for (entity, direction, intensity) in [
        (sun, sample.sun_direction, sample.sun_intensity),
        (moon, sample.moon_direction, sample.moon_intensity),
    ] {
        assert_eq!(
            world.get::<DirectionalLight>(entity).unwrap().intensity,
            intensity
        );
        assert!(
            world
                .get::<Transform3d>(entity)
                .unwrap()
                .translation
                .abs_diff_eq(direction, 1e-5)
        );
        assert!(
            world
                .get::<GlobalTransform3d>(entity)
                .unwrap()
                .forward()
                .abs_diff_eq(-direction, 1e-5)
        );
    }

    let world = app.world_mut().unwrap();
    let mut cycle = world.get_mut::<DayNightCycle3d>(camera).unwrap();
    cycle.paused = true;
    cycle.drive_fog = false;
    cycle.drive_ambient = false;
    cycle.time_of_day_hours = 12.0;
    app.update_with_delta(Duration::from_millis(250)).unwrap();
    let world = app.world();
    assert_eq!(
        world
            .get::<DayNightCycle3d>(camera)
            .unwrap()
            .time_of_day_hours,
        12.0
    );
    assert_eq!(
        world.get::<Fog3d>(camera).unwrap().color,
        sample.horizon_fog_color
    );
    assert_eq!(
        world.get::<AmbientLight>(ambient).unwrap().color,
        sample.ambient_color
    );
    assert!(world.get::<DirectionalLight>(sun).unwrap().intensity > 0.0);
}

#[cfg(not(target_family = "wasm"))]
mod gpu_tests {
    use std::sync::{Arc, Mutex, mpsc};

    use nara_asset::model::{Material3dAsset, Material3dDescriptor};
    use nara_ecs::{Entity, World};
    use nara_render_3d::{
        Gpu3dPass, Mesh3d, MsaaSamples, ProceduralSky, Projection3d, RenderFeature3d,
        RenderFeature3dLighting, RenderFeature3dStage, RenderFeature3dView, Skybox,
        StandardMaterial, geometry,
    };
    use nara_render_core::{
        Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderFrameTarget,
        RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId, ViewDimension, ViewLoadOp,
        ViewportRect, build_image_render_frame_packet,
        gpu::{
            GpuContext, GpuDeviceRequirements, RenderInput, RenderReport, Renderer,
            WgpuImageOutput, WgpuRenderError, post_process::HdrSettings,
        },
        graph::PassId,
    };
    use nara_scene::spatial::InheritedVisibility;

    use super::*;

    const SIDE: u32 = 129;
    const TIMEOUT: Duration = Duration::from_secs(30);
    const BAKE: PassId = PassId("3d.ibl_bake");
    const REJECTED: &str = "test rejected the atmospheric update";

    #[derive(Default)]
    struct LightingProbe {
        samples: Vec<RenderFeature3dLighting>,
        reject: bool,
    }

    struct SkyProbe(Arc<Mutex<LightingProbe>>);

    impl RenderFeature3d for SkyProbe {
        fn record(
            &mut self,
            view: &RenderFeature3dView<'_>,
            _pass: &mut wgpu::RenderPass<'_>,
        ) -> Result<(), WgpuRenderError> {
            assert_eq!(view.color_format, wgpu::TextureFormat::Rgba16Float);
            let mut probe = self.0.lock().unwrap();
            probe.samples.push(view.lighting);
            if std::mem::take(&mut probe.reject) {
                return Err(WgpuRenderError::InvalidTarget(REJECTED));
            }
            Ok(())
        }
    }

    struct Offscreen {
        gpu: GpuContext,
        renderer: Renderer,
        image: RenderImagePacket,
        generation: RenderFrameSourceGeneration,
        frame: u64,
    }

    impl Offscreen {
        fn new(width: u32, pass: Gpu3dPass) -> Self {
            let gpu = GpuContext::request_with_requirements(
                wgpu::Instance::new(
                    wgpu::InstanceDescriptor::new_without_display_handle_from_env(),
                ),
                None,
                GpuDeviceRequirements {
                    required_limits: wgpu::Limits::default(),
                    ..Default::default()
                },
            )
            .unwrap();
            eprintln!("Adapter: {:?}", gpu.adapter().get_info());
            let mut renderer = Renderer::new(gpu.clone());
            renderer
                .passes_mut()
                .register_view_pass(ViewDimension::ThreeD, pass)
                .unwrap();
            let extent = Extent2d::new(width, SIDE).unwrap();
            Self {
                gpu,
                renderer,
                image: RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent)
                    .unwrap(),
                generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
                frame: 0,
            }
        }

        fn camera(
            &self,
            entity: Entity,
            order: i32,
            direction: Vec3,
            eye: Vec3,
            fov_y: f32,
        ) -> ExtractedView {
            let viewport = ViewportRect::new(order as u32 * SIDE, 0, SIDE, SIDE).unwrap();
            let up = if direction.y.abs() > 0.999 {
                Vec3::Z
            } else {
                Vec3::Y
            };
            let pose = Transform3d::looking_to(eye, direction, up).unwrap();
            let projection = Projection3d::Perspective {
                fov_y,
                near: 0.1,
                far: None,
            };
            ExtractedView {
                id: RenderViewId::try_acquire().unwrap(),
                camera_entity: entity,
                target: RenderTarget::Image(self.image.image()),
                order,
                viewport,
                mapping: projection
                    .view_mapping(pose.matrix(), viewport)
                    .unwrap()
                    .into(),
                load: if order == 0 {
                    ViewLoadOp::Clear(Color::BLACK)
                } else {
                    ViewLoadOp::Load
                },
            }
        }

        fn render(
            &mut self,
            world: &World,
            views: &[ExtractedView],
        ) -> Result<(WgpuImageOutput, RenderReport), WgpuRenderError> {
            let mut extracted = ExtractedViews::default();
            for &view in views {
                extracted.push(view);
            }
            self.frame += 1;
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
            self.wait(report.submission.clone());
            self.renderer.check_errors()?;
            Ok((output, report))
        }

        fn wait(&self, submission: wgpu::SubmissionIndex) {
            self.gpu
                .device()
                .poll(wgpu::PollType::Wait {
                    submission_index: Some(submission),
                    timeout: Some(TIMEOUT),
                })
                .unwrap();
        }

        fn pixels(&self, output: &WgpuImageOutput) -> Vec<[u8; 4]> {
            let extent = output.extent();
            let stride = (extent.width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
            let buffer = self.gpu.device().create_buffer(&wgpu::BufferDescriptor {
                label: Some("atmosphere_readback"),
                size: u64::from(stride) * u64::from(extent.height),
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            let mut encoder = self
                .gpu
                .device()
                .create_command_encoder(&Default::default());
            encoder.copy_texture_to_buffer(
                output.native_texture().unwrap().as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        bytes_per_row: Some(stride),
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
            let (send, receive) = mpsc::channel();
            let slice = buffer.slice(..);
            slice.map_async(wgpu::MapMode::Read, move |result| {
                send.send(result).unwrap()
            });
            self.wait(submission);
            receive.recv_timeout(TIMEOUT).unwrap().unwrap();
            let data = slice.get_mapped_range().unwrap();
            let pixels = data
                .chunks_exact(stride as usize)
                .flat_map(|row| {
                    bytemuck::cast_slice::<_, [u8; 4]>(&row[..extent.width as usize * 4])
                })
                .copied()
                .collect();
            drop(data);
            buffer.unmap();
            pixels
        }
    }

    fn center(pixels: &[[u8; 4]], width: u32, view: u32) -> [u8; 4] {
        pixels[(SIDE / 2 * width + view * SIDE + SIDE / 2) as usize]
    }

    fn record_sky() -> (Gpu3dPass, Arc<Mutex<LightingProbe>>) {
        let probe = Arc::new(Mutex::new(LightingProbe::default()));
        let mut pass = Gpu3dPass::default();
        pass.register_feature(RenderFeature3dStage::AfterOpaque, SkyProbe(probe.clone()));
        (pass, probe)
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn split_view_sky_is_blue_at_noon_and_warm_at_sunset_with_off_and_x4() {
        let (pass, probe) = record_sky();
        let mut render = Offscreen::new(2 * SIDE, pass);
        let mut world = World::new();
        world.insert_resource(HdrSettings::default());
        let noon = AtmosphericSky3d::noon();
        let dusk = AtmosphericSky3d::sunset();
        let gradient = ProceduralSky {
            horizon: Color::rgb(0.0, 1.0, 0.0),
            zenith: Color::rgb(0.0, 1.0, 0.0),
            ground: Color::rgb(0.0, 1.0, 0.0),
        };
        let a = world.spawn((Camera3d::default(), noon, gradient)).id();
        let b = world
            .spawn((
                Camera3d {
                    msaa: MsaaSamples::X4,
                    ..Default::default()
                },
                dusk,
                gradient,
                Skybox {
                    color: Color::rgb(1.0, 0.0, 1.0),
                    ..Default::default()
                },
            ))
            .id();
        let clear_sky = Vec3::new(-noon.sun_direction.x, 0.5, -noon.sun_direction.z).normalize();
        let views = [
            render.camera(a, 0, clear_sky, Vec3::ZERO, 0.85),
            render.camera(
                b,
                1,
                Vec3::new(dusk.sun_direction.x, 0.035, dusk.sun_direction.z).normalize(),
                Vec3::ZERO,
                0.85,
            ),
        ];
        let (output, report) = render.render(&world, &views).unwrap();
        let target = RenderFrameTarget::Image(render.image);
        assert_eq!(
            report
                .pass_ids(target)
                .iter()
                .filter(|&&id| id == BAKE)
                .count(),
            1
        );
        let pixels = render.pixels(&output);
        let blue = center(&pixels, 2 * SIDE, 0);
        let warm = center(&pixels, 2 * SIDE, 1);
        assert!(blue[2] > blue[0] + 20 && blue[3] == 255, "noon: {blue:?}");
        assert!(warm[0] > warm[2] + 20 && warm[3] == 255, "sunset: {warm:?}");
        let probe = probe.lock().unwrap();
        assert_eq!(probe.samples.len(), 2);
        for (sample, sky) in probe.samples.iter().zip([noon, dusk]) {
            let (horizon, zenith) = sky.sample_horizon_zenith();
            assert!(sample.sky_horizon.abs_diff_eq(horizon, 1e-6));
            assert!(sample.sky_zenith.abs_diff_eq(zenith, 1e-6));
        }
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn midnight_is_dark_with_stars_and_a_phased_moon() {
        let mut render = Offscreen::new(SIDE, Gpu3dPass::default());
        let mut world = World::new();
        world.insert_resource(HdrSettings::default());
        let midnight = AtmosphericSky3d {
            moon_phase: 0.5,
            ..AtmosphericSky3d::midnight()
        };
        let camera = world.spawn((Camera3d::default(), midnight)).id();
        let views = [render.camera(camera, 0, midnight.moon_direction, Vec3::ZERO, 0.7)];
        let (output, _) = render.render(&world, &views).unwrap();
        let full = render.pixels(&output);
        drop(output);
        {
            let mut sky = world.get_mut::<AtmosphericSky3d>(camera).unwrap();
            sky.moon_phase = 0.0;
            sky.star_intensity = 0.0;
        }
        let (output, _) = render.render(&world, &views).unwrap();
        let dark = render.pixels(&output);
        let moon = center(&full, SIDE, 0)[2];
        assert!(moon > center(&dark, SIDE, 0)[2] + 60, "moon: {moon}");
        let mut stars = 0;
        let mut sum = 0u64;
        for (i, (&lit, unlit)) in full.iter().zip(dark).enumerate() {
            sum += u64::from(lit[0]) + u64::from(lit[1]) + u64::from(lit[2]);
            let x = i as u32 % SIDE;
            let y = i as u32 / SIDE;
            if (x.abs_diff(SIDE / 2) > 20 || y.abs_diff(SIDE / 2) > 20) && lit[2] > unlit[2] + 14 {
                stars += 1;
            }
        }
        assert!(stars >= 8, "bright stars: {stars}");
        assert!(
            sum < u64::from(SIDE * SIDE * 3 * 32),
            "mean night RGB is too high: {sum}"
        );
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn metal_reflections_update_in_place_and_steady_frames_allocate_nothing() {
        let (pass, probe) = record_sky();
        let mut render = Offscreen::new(SIDE, pass);
        let mut world = World::new();
        world.insert_resource(HdrSettings::default());
        let noon = AtmosphericSky3d::noon();
        let dusk = AtmosphericSky3d::sunset();
        let camera = world.spawn((Camera3d::default(), noon)).id();
        let material = Material3dAsset::new(Material3dDescriptor {
            base_color: Color::WHITE,
            metallic: 1.0,
            roughness: 0.05,
            ..Default::default()
        })
        .unwrap();
        world.spawn((
            Mesh3d(geometry::sphere(1.0, 64, 32).unwrap()),
            StandardMaterial(Arc::new(material)),
            GlobalTransform3d::IDENTITY,
            InheritedVisibility::VISIBLE,
        ));
        let reflection = Vec3::new(dusk.sun_direction.x, 0.055, dusk.sun_direction.z).normalize();
        let views = [render.camera(camera, 0, -reflection, reflection * 3.0, 0.85)];
        let target = RenderFrameTarget::Image(render.image);
        let (output, first) = render.render(&world, &views).unwrap();
        assert!(first.pass_ids(target).contains(&BAKE));
        assert_eq!(first.world_instances(target), 1);
        let cool = center(&render.pixels(&output), SIDE, 0);
        assert!(cool[2] > cool[0] + 10, "cool noon reflection: {cool:?}");
        drop(output);
        world.entity_mut(camera).insert(dusk);
        for _ in 0..7 {
            let (_, report) = render.render(&world, &views).unwrap();
            assert!(!report.pass_ids(target).contains(&BAKE));
        }
        probe.lock().unwrap().reject = true;
        assert!(matches!(
            render.render(&world, &views),
            Err(WgpuRenderError::InvalidTarget(REJECTED))
        ));
        let (output, update) = render.render(&world, &views).unwrap();
        assert!(update.pass_ids(target).contains(&BAKE));
        let warm = center(&render.pixels(&output), SIDE, 0);
        assert!(warm[0] > warm[2] + 20, "warm sunset reflection: {warm:?}");
        drop(output);
        let mut sky = world.get_mut::<AtmosphericSky3d>(camera).unwrap();
        sky.sun_direction = nara_core::Quat::from_rotation_y(0.01) * sky.sun_direction;
        for _ in 0..8 {
            let (_, report) = render.render(&world, &views).unwrap();
            assert!(!report.pass_ids(target).contains(&BAKE));
        }
        for _ in 0..8 {
            let (_, report) = render.render(&world, &views).unwrap();
            assert!(!report.pass_ids(target).contains(&BAKE));
            assert_eq!(report.work.created_buffer_calls, 0);
            assert_eq!(report.work.created_texture_calls, 0);
        }
        let mut sky = world.get_mut::<AtmosphericSky3d>(camera).unwrap();
        sky.sun_direction = nara_core::Quat::from_rotation_y(0.035) * sky.sun_direction;
        let (_, report) = render.render(&world, &views).unwrap();
        assert!(report.pass_ids(target).contains(&BAKE));
        assert_eq!(report.work.created_buffer_calls, 0);
        assert_eq!(report.work.created_texture_calls, 0);
    }
}
