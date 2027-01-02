use nara_core::Vec3;
use nara_world_3d::{FogVolume3d, FogVolumeBlend3d, FogVolumeShape3d, VolumetricFog3d};

#[test]
fn volumetric_fog_defaults_bound_the_froxel_grid() {
    let fog = VolumetricFog3d::default();

    assert!(fog.enabled);
    assert_eq!(fog.max_distance, 160.0);
    assert_eq!(fog.near_plane, 0.25);
    assert_eq!(fog.temporal_blend, 0.88);
    assert_eq!(fog.grid_dimensions.0, [128, 72, 64]);
    assert!(
        fog.sanitized()
            .grid_dimensions
            .0
            .into_iter()
            .product::<u32>()
            <= 1_048_576
    );
}

#[test]
fn volumetric_fog_replaces_nonfinite_settings_and_clamps_limits() {
    let defaults = VolumetricFog3d::default();
    let fog = VolumetricFog3d {
        base_density: f32::INFINITY,
        height_falloff: f32::NAN,
        base_height: f32::NEG_INFINITY,
        albedo: nara_core::LinearRgb::new(-1.0, f32::NAN, 2.0),
        anisotropy: 4.0,
        max_distance: f32::INFINITY,
        near_plane: 0.0,
        depth_distribution: -1.0,
        temporal_blend: 1.0,
        grid_dimensions: nara_world_3d::FogGridDimensions([u32::MAX; 3]),
        extinction_scale: f32::NAN,
        emissive_color: nara_core::LinearRgb::new(-1.0, f32::INFINITY, 3.0),
        sky_coupling: -1.0,
        ..defaults
    }
    .sanitized();

    assert_eq!(fog.base_density, defaults.base_density);
    assert_eq!(fog.height_falloff, defaults.height_falloff);
    assert_eq!(fog.base_height, defaults.base_height);
    assert_eq!(
        fog.albedo,
        nara_core::LinearRgb::new(0.0, defaults.albedo.g, 1.0)
    );
    assert_eq!(fog.anisotropy, 0.9);
    assert_eq!(fog.max_distance, defaults.max_distance);
    assert!(fog.near_plane > 0.0);
    assert!(fog.depth_distribution > 0.0);
    assert_eq!(fog.temporal_blend, 0.95);
    assert!(
        fog.grid_dimensions
            .0
            .into_iter()
            .all(|dimension| dimension <= 256)
    );
    assert!(fog.grid_dimensions.0.into_iter().product::<u32>() <= 1_048_576);
    assert_eq!(fog.extinction_scale, defaults.extinction_scale);
    assert_eq!(fog.emissive_color, nara_core::LinearRgb::new(0.0, 0.0, 3.0));
    assert_eq!(fog.sky_coupling, 0.0);
}

#[test]
fn fog_volume_sanitizes_shapes_scattering_and_anisotropy() {
    let defaults = FogVolume3d::default();
    let volume = FogVolume3d {
        shape: FogVolumeShape3d::Ellipsoid,
        half_extents: Vec3::new(-2.0, f32::NAN, f32::INFINITY),
        density: f32::INFINITY,
        albedo: nara_core::LinearRgb::new(-1.0, 0.5, 2.0),
        emissive: nara_core::LinearRgb::new(1.0, -1.0, f32::NAN),
        edge_falloff: 2.0,
        blend_mode: FogVolumeBlend3d::Max,
        anisotropy_override: Some(-2.0),
        noise: None,
    }
    .sanitized();

    assert_eq!(volume.shape, FogVolumeShape3d::Ellipsoid);
    assert_eq!(volume.half_extents.x, 2.0);
    assert_eq!(volume.half_extents.y, defaults.half_extents.y);
    assert_eq!(volume.half_extents.z, defaults.half_extents.z);
    assert_eq!(volume.density, defaults.density);
    assert_eq!(volume.albedo, nara_core::LinearRgb::new(0.0, 0.5, 1.0));
    assert_eq!(volume.emissive, nara_core::LinearRgb::new(1.0, 0.0, 0.0));
    assert_eq!(volume.edge_falloff, 1.0);
    assert_eq!(volume.blend_mode, FogVolumeBlend3d::Max);
    assert_eq!(volume.anisotropy_override, Some(-0.9));
}

#[cfg(all(feature = "render", not(target_family = "wasm")))]
mod native {
    mod gpu_native;
    mod injection;
    use std::{ops::Range, path::Path};

    use nara_app::{App, FixedTime};
    use nara_asset::AssetPlugin;
    use nara_asset::model::{AlphaMode, Material3dAsset, Material3dDescriptor, ShadingModel3d};
    use nara_core::{Color, Quat, Vec2};
    use nara_ecs::{Entity, World};
    use nara_render_3d::{
        Camera, CameraCut3d, CameraProjection, DirectionalLight, Gpu3dPass, Mesh3d, MsaaSamples,
        NotShadowCaster, PointLight, Render3dCorePlugin, ShadowConfig3d, SpotLight,
        StandardMaterial, TemporalJitter3d, geometry,
    };
    use nara_render_core::{
        Extent2d, ExtractedView, ExtractedViews, PostProcessMode, RenderFrameBuilder,
        RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket, RenderPlugin, RenderTarget,
        RenderViewId, ViewLoadOp, ViewportRect,
        gpu::{
            GpuContext, RenderInput, RenderPass, RenderPassContext, Renderer, WgpuNativeWorkStats,
            WgpuRenderError, readback_rgba8,
        },
        graph::PassId,
    };
    use nara_render_data::RenderLayers;
    use nara_render_host::write_rgba8_png;
    use nara_scene::spatial::{GlobalTransform, InheritedVisibility, SpatialPlugin, Transform};
    use nara_vfx_3d::{GpuParticleEmitter3d, Vfx3dSimulationPlugin, install_vfx_3d};
    use nara_world_3d::{VolumetricClouds3d, install_world_3d_features};

    use super::*;

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn monochromatic_step_drop_rejects_stale_radiance() {
        let mut world = World::new();
        let cameras = [TestView::orthographic(
            world.spawn(Camera::pbr_3d()).id(),
            4.0,
        )];
        let mut render = FogRenderTest::new(64, 64);
        world.spawn(VolumetricFog3d {
            base_density: 0.0,
            max_distance: 8.0,
            temporal_blend: 0.95,
            grid_dimensions: nara_world_3d::FogGridDimensions([9, 7, 8]),
            ..atmosphere()
        });
        let id = volume(
            &mut world,
            FogVolume3d {
                half_extents: Vec3::splat(10.0),
                density: 0.01,
                albedo: nara_core::LinearRgb::BLACK,
                emissive: (Vec3::X * 100.0).into(),
                edge_falloff: 0.0,
                ..Default::default()
            },
            Transform::from_translation(Vec3::NEG_Z * 4.0),
            RenderLayers::DEFAULT,
        );
        let bright = render.draw(&world, &cameras);
        world.get_mut::<FogVolume3d>(id).unwrap().emissive = Vec3::X.into();
        let step = render.draw(&world, &cameras);
        step.save("fog-monochromatic-step");
        let reference = FogRenderTest::new(64, 64).draw(&world, &cameras);
        assert!(bright.pixel(32, 32)[0] > reference.pixel(32, 32)[0].saturating_add(50));
        step.assert_region_within_1lsb(&reference, 12..52, 12..52);
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn equal_density_hue_flip_rejects_history_immediately() {
        let mut world = World::new();
        let cameras = [TestView::orthographic(
            world.spawn(Camera::pbr_3d()).id(),
            4.0,
        )];
        let mut render = FogRenderTest::new(64, 64);
        world.spawn(VolumetricFog3d {
            base_density: 0.0,
            max_distance: 8.0,
            temporal_blend: 0.95,
            grid_dimensions: nara_world_3d::FogGridDimensions([9, 7, 8]),
            ..atmosphere()
        });
        let id = volume(
            &mut world,
            FogVolume3d {
                half_extents: Vec3::splat(10.0),
                density: 0.4,
                albedo: nara_core::LinearRgb::BLACK,
                emissive: Vec3::X.into(),
                edge_falloff: 0.0,
                ..Default::default()
            },
            Transform::from_translation(Vec3::NEG_Z * 4.0),
            RenderLayers::DEFAULT,
        );
        let red = render.draw(&world, &cameras);
        world.get_mut::<FogVolume3d>(id).unwrap().emissive = Vec3::Y.into();
        let green = render.draw(&world, &cameras);
        for x in [0, 32, 63] {
            assert!(red.pixel(x, 32)[0] > 180);
            let pixel = green.pixel(x, 32);
            assert!(pixel[0] < 8 && pixel[1] > 180, "{pixel:?}");
        }
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn noise_without_clouds_is_periodic_and_reuses_resources() {
        use nara_world_3d::{FogNoiseSpace3d, FogVolumeNoise3d};
        let mut world = World::new();
        let cameras = [TestView::orthographic(
            world.spawn(Camera::pbr_3d()).id(),
            4.0,
        )];
        let mut render = FogRenderTest::new(192, 128);
        let bindings = nara_world_3d::FroxelBindingStats::default();
        world.insert_resource(bindings.clone());
        world.spawn(VolumetricFog3d {
            base_density: 0.0,
            max_distance: 8.0,
            ..atmosphere()
        });
        let id = volume(
            &mut world,
            FogVolume3d {
                half_extents: Vec3::new(3.0, 2.0, 0.6),
                density: 1.0,
                albedo: nara_core::LinearRgb::BLACK,
                emissive: Vec3::new(0.25, 0.7, 1.0).into(),
                edge_falloff: 0.25,
                ..Default::default()
            },
            Transform::from_translation(Vec3::NEG_Z * 4.0),
            RenderLayers::DEFAULT,
        );
        for _ in 0..4 {
            render.draw(&world, &cameras);
        }
        let clear = render.draw(&world, &cameras);
        let mut noise = FogVolumeNoise3d {
            scale: Vec3::new(0.31, 0.25, 0.12),
            contrast: 2.5,
            ..Default::default()
        };
        world.get_mut::<FogVolume3d>(id).unwrap().noise = Some(noise);
        // The first encoder contains generation but is never submitted.
        reject_fog(&mut render, &world, &cameras);
        let noisy = render.draw(&world, &cameras);
        noisy.save("local-noise-without-clouds");
        assert!(noisy.channel(24..168, 24..104, 2) < clear.channel(24..168, 24..104, 2) - 10.0);
        assert!(noisy.channel(24..168, 24..104, 2) > 20.0);
        noise.offset = Vec3::new(1.0, -2.0, 3.0);
        world.get_mut::<FogVolume3d>(id).unwrap().noise = Some(noise);
        let repeated = render.draw(&world, &cameras);
        assert_eq!(repeated.pixels, noisy.pixels);
        // Express the very same camera and volume on either side of a rebase.
        let shift = Vec3::new(50001.0, -50002.0, 50003.0);
        let mut cameras = cameras;
        let pose = |offset| {
            GlobalTransform::from_transform(Transform::from_translation(Vec3::NEG_Z * 4.0 + offset))
        };
        cameras[0].pose.translation = shift;
        *world.get_mut::<GlobalTransform>(id).unwrap() = pose(shift);
        let before = render.draw(&world, &cameras);
        world.insert_resource(nara_scene::WorldOriginOffset3d {
            accumulated_offset: shift.as_dvec3().to_array(),
            ..Default::default()
        });
        cameras[0].pose.translation = Vec3::ZERO;
        *world.get_mut::<GlobalTransform>(id).unwrap() = pose(Vec3::ZERO);
        let after = render.draw(&world, &cameras);
        assert_ne!(before.pixels, noisy.pixels);
        before.assert_region_equals(&after, 0..192, 0..128);
        noise.space = FogNoiseSpace3d::LocalAnchored;
        world.get_mut::<FogVolume3d>(id).unwrap().noise = Some(noise);
        let local = render.draw(&world, &cameras);
        assert_ne!(local.pixels, noisy.pixels);
        assert_eq!(local.work.created_buffer_calls, 0);
        assert_eq!(local.work.created_texture_calls, 0);
        assert_eq!(local.work.created_pipeline_calls, 0);
        // The whole renderer currently creates one unrelated group per frame.
        // Require zero froxel creations independently of that baseline.
        let warmed = bindings.created();
        assert!(warmed >= 4);
        for _ in 0..4 {
            let steady = render.draw(&world, &cameras);
            assert_eq!(steady.work.created_buffer_calls, 0);
            assert_eq!(steady.work.created_texture_calls, 0);
            assert_eq!(steady.work.created_pipeline_calls, 0);
            assert_eq!(
                steady.work.total_bind_group_calls(),
                clear.work.total_bind_group_calls()
            );
            assert_eq!(steady.fog_passes, 1);
            assert_eq!(bindings.created() - warmed, 0);
            assert!(
                steady.work.total_bind_group_calls() <= 1,
                "{:?}",
                steady.work
            );
        }
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn enabling_local_noise_reuses_the_cloud_field() {
        let mut world = World::new();
        let cameras = [TestView::orthographic(
            world.spawn(Camera::pbr_3d()).id(),
            4.0,
        )];
        world.spawn(VolumetricClouds3d {
            coverage: 1.0,
            density: 0.1,
            ..Default::default()
        });
        world.spawn(VolumetricFog3d {
            base_density: 0.0,
            max_distance: 8.0,
            ..atmosphere()
        });
        let id = volume(
            &mut world,
            FogVolume3d {
                half_extents: Vec3::splat(1.5),
                density: 0.45,
                emissive: Vec3::X.into(),
                ..Default::default()
            },
            Transform::from_translation(Vec3::NEG_Z * 4.0),
            RenderLayers::DEFAULT,
        );
        let mut render = FogRenderTest::new(96, 64);
        for _ in 0..4 {
            render.draw(&world, &cameras);
        }
        let plain = render.draw(&world, &cameras);
        world.get_mut::<FogVolume3d>(id).unwrap().noise = Some(Default::default());
        let noisy = render.draw(&world, &cameras);
        assert_eq!(noisy.work.created_texture_calls, 0);
        assert_eq!(noisy.work.created_pipeline_calls, 0);
        assert!(plain.channel(32..64, 16..48, 0) - noisy.channel(32..64, 16..48, 0) > 10.0);
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn cold_prewarm_is_one_recipe_per_slot_and_recovers_after_device_change() {
        use nara_render_3d::{
            EffectPsoContext3d, EffectPsoView3d, PsoPrewarmOutcome, RenderFeature3d,
        };
        use nara_world_3d::{VolumetricCloudsFeature3d, VolumetricFogFeature3d};
        let mut fog = VolumetricFogFeature3d::default();
        let mut clouds = VolumetricCloudsFeature3d::default();
        let mut water = nara_world_3d::WaterFeature3d::default();
        let mut world = World::new();
        world.spawn(VolumetricFog3d::default());
        world.spawn(VolumetricClouds3d::default());
        world.spawn((
            nara_world_3d::Water3d {
                wave_model: nara_world_3d::WaterWaveModel::FftSpectrum(Default::default()),
                ..Default::default()
            },
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ));
        world.spawn(nara_world_3d::River3d::default());
        let camera = TestView::orthographic(world.spawn_empty().id(), 32.0);
        let image = FogRenderTest::image(RenderImage2d::allocate_handle().unwrap(), 32, 32);
        let viewport = ViewportRect::from_extent(image.extent()).unwrap();
        let mut views = ExtractedViews::default();
        views.push(ExtractedView::from_camera(
            camera.id,
            camera.camera,
            RenderLayers::DEFAULT.mask(),
            RenderTarget::Image(image.image()),
            viewport,
            camera
                .projection
                .view_mapping(nara_core::Mat4::from_translation(Vec3::Z * 8.0), viewport)
                .unwrap(),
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
        let instance = || {
            wgpu::Instance::new(wgpu::InstanceDescriptor {
                backends: if cfg!(target_os = "macos") {
                    wgpu::Backends::METAL
                } else {
                    wgpu::Backends::VULKAN
                },
                ..wgpu::InstanceDescriptor::new_without_display_handle_from_env()
            })
        };
        let first = instance();
        for (index, instance) in [first.clone(), first, instance()].into_iter().enumerate() {
            if index == 2 {
                // Gpu3dPass clears all owners when changing epochs across instances.
                fog.clear_caches();
                clouds.clear_caches();
                water.clear_caches();
            }
            let gpu = GpuContext::request(instance, None).unwrap();
            let device = gpu.device();
            let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: None,
                entries: &nara_render_3d::scene_lighting_layout_entries(),
            });
            let mut ctx = EffectPsoContext3d {
                per_sample_shading: false,
                device,
                scene_lighting_layout: Some(&layout),
                pipeline_cache: None,
                allow_dispatch: false,
            };
            for (feature, expected, masks) in [
                (&mut fog as &mut dyn RenderFeature3d, 6, 0),
                (&mut clouds, 7, 0),
                // River and ocean each replay both single-sample and MSAA depth (4 raster),
                // plus foam compute (1) and 6 FFT OceanCompute stages (incl. downsample_ocean_normal).
                (&mut water, 11, 4),
            ] {
                feature.extract(&world, &[&frame]);
                let mut recipes = Vec::new();
                for sample_count in [1, 4] {
                    feature.collect_pso_recipes(
                        &EffectPsoView3d {
                            color_format: wgpu::TextureFormat::Rgba16Float,
                            depth_format: Some(wgpu::TextureFormat::Depth32Float),
                            sample_count,
                        },
                        &mut recipes,
                    );
                }
                let reactive = recipes
                    .iter()
                    .filter(|key| key.pass == nara_render_3d::EffectPsoPassKind::ReactiveMask)
                    .count();
                assert_eq!(reactive, masks);
                assert_eq!(recipes.len() - reactive, expected);
                for (i, recipe) in recipes.iter().enumerate() {
                    ctx.allow_dispatch = false;
                    for other in &recipes[i..] {
                        assert_eq!(
                            feature.prewarm_pso(&ctx, other),
                            PsoPrewarmOutcome::Pending,
                            "device {index}, recipe {other:?}"
                        );
                    }
                    ctx.allow_dispatch = true;
                    assert_eq!(
                        feature.prewarm_pso(&ctx, recipe),
                        PsoPrewarmOutcome::Resident { cache_hit: false }
                    );
                    ctx.allow_dispatch = false;
                    assert_eq!(
                        feature.prewarm_pso(&ctx, recipe),
                        PsoPrewarmOutcome::Resident { cache_hit: true }
                    );
                }
            }
        }
    }

    fn reject_fog(render: &mut FogRenderTest, world: &World, cameras: &[TestView]) {
        struct RejectFrame;
        impl RenderPass for RejectFrame {
            fn execute(&mut self, _: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
                Err(WgpuRenderError::InvalidTarget(
                    "test rejects fog submission",
                ))
            }
        }

        let reject = PassId("test.reject_fog");
        render
            .renderer
            .passes_mut()
            .register_overlay(reject, RejectFrame)
            .unwrap();
        let input = render.input(world, cameras, Color::BLACK);
        assert!(matches!(
            render.renderer.render_to_image(world, &input),
            Err(WgpuRenderError::InvalidTarget(
                "test rejects fog submission"
            ))
        ));
        render.renderer.passes_mut().remove_overlay(reject).unwrap();
    }

    struct FogFrame {
        extent: Extent2d,
        pixels: Vec<u8>,
        work: WgpuNativeWorkStats,
        fog_passes: usize,
    }

    impl FogFrame {
        fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
            self.pixels.as_chunks::<4>().0[(y * self.extent.width + x) as usize]
        }

        fn channel(&self, x: Range<u32>, y: Range<u32>, channel: usize) -> f32 {
            let count = x.len() * y.len();
            y.flat_map(|row| {
                x.clone()
                    .map(move |column| f32::from(self.pixel(column, row)[channel]))
            })
            .sum::<f32>()
                / count as f32
        }

        fn assert_region_equals(&self, other: &Self, x: Range<u32>, y: Range<u32>) {
            for row in y {
                for column in x.clone() {
                    assert_eq!(
                        self.pixel(column, row),
                        other.pixel(column, row),
                        "({column}, {row})"
                    );
                }
            }
        }

        fn assert_region_within_1lsb(&self, other: &Self, x: Range<u32>, y: Range<u32>) {
            for row in y {
                for column in x.clone() {
                    let actual = self.pixel(column, row);
                    let expected = other.pixel(column, row);
                    for channel in 0..3 {
                        assert!(
                            actual[channel].abs_diff(expected[channel]) <= 1,
                            "({column}, {row}) channel {channel}: left {actual:?} vs right {expected:?}"
                        );
                    }
                    assert_eq!(actual[3], expected[3], "({column}, {row}) alpha");
                }
            }
        }

        fn save(&self, name: &str) {
            if let Some(directory) = std::env::var_os("NARA_WORLD_3D_TEST_CAPTURES") {
                let path = Path::new(&directory).join(format!("{name}.png"));
                write_rgba8_png(path, self.extent.width, self.extent.height, &self.pixels).unwrap();
            }
        }
    }

    struct TestView {
        id: RenderViewId,
        camera: Entity,
        pose: Transform,
        projection: CameraProjection,
    }

    impl TestView {
        fn new(camera: Entity, projection: CameraProjection) -> Self {
            Self {
                id: RenderViewId::try_acquire().unwrap(),
                camera,
                pose: Transform::IDENTITY,
                projection,
            }
        }

        fn orthographic(camera: Entity, viewport_height: f32) -> Self {
            Self::new(
                camera,
                CameraProjection::Orthographic {
                    zoom: 1.0,
                    height: viewport_height,
                    near: 0.1,
                    far: 80.0,
                },
            )
        }
    }

    struct FogRenderTest {
        gpu: GpuContext,
        renderer: Renderer,
        image: RenderImagePacket,
        source: RenderFrameSourceGeneration,
        frame_index: u64,
    }

    impl FogRenderTest {
        fn new(width: u32, height: u32) -> Self {
            let gpu = GpuContext::request(
                wgpu::Instance::new(wgpu::InstanceDescriptor {
                    backends: if cfg!(target_os = "macos") {
                        wgpu::Backends::METAL
                    } else {
                        wgpu::Backends::VULKAN
                    },
                    ..wgpu::InstanceDescriptor::new_without_display_handle_from_env()
                }),
                None,
            )
            .expect("native Vulkan adapter");
            let info = gpu.adapter().get_info();
            assert_eq!(
                info.backend,
                if cfg!(target_os = "macos") {
                    wgpu::Backend::Metal
                } else {
                    wgpu::Backend::Vulkan
                }
            );
            eprintln!("Froxel fog adapter: {} ({:?})", info.name, info.backend);
            let mut renderer = Renderer::new(gpu.clone());
            let mut pass = Gpu3dPass::default();
            install_vfx_3d(&mut pass);
            install_world_3d_features(&mut pass);
            renderer
                .passes_mut()
                .register_view_pass(nara_render_core::ViewPipelineId::RENDER_3D, pass)
                .unwrap();
            Self {
                gpu,
                renderer,
                image: Self::image(RenderImage2d::allocate_handle().unwrap(), width, height),
                source: RenderFrameSourceGeneration::try_acquire().unwrap(),
                frame_index: 0,
            }
        }

        fn image(
            handle: nara_asset::Handle<RenderImage2d>,
            width: u32,
            height: u32,
        ) -> RenderImagePacket {
            RenderImagePacket::new(handle, Extent2d::new(width, height).unwrap())
                .unwrap()
                .with_post_process_mode(PostProcessMode::Disabled)
        }

        fn draw(&mut self, world: &World, cameras: &[TestView]) -> FogFrame {
            self.draw_with_clear(world, cameras, Color::rgb(0.004, 0.006, 0.01))
        }

        fn draw_with_clear(
            &mut self,
            world: &World,
            cameras: &[TestView],
            clear: Color,
        ) -> FogFrame {
            let extent = self.image.extent();
            let input = self.input(world, cameras, clear);
            let target = input.packet().target();
            let (output, report) = self
                .renderer
                .render_to_image(world, &input)
                .expect("render fog frame");
            let pixels = readback_rgba8(&self.gpu, output.native_texture().unwrap()).unwrap();
            drop(output);
            self.renderer.poll_gpu().unwrap();
            self.renderer.check_errors().unwrap();
            let fog_passes = report
                .pass_ids(target)
                .iter()
                .filter(|pass| pass.0 == "3d.opaque_composite")
                .count();
            FogFrame {
                extent,
                pixels,
                work: report.work,
                fog_passes,
            }
        }

        fn input(&mut self, world: &World, cameras: &[TestView], clear: Color) -> RenderInput {
            let extent = self.image.extent();
            let width = extent.width / cameras.len().max(1) as u32;
            let mut views = ExtractedViews::default();
            for (index, camera) in cameras.iter().enumerate() {
                let viewport =
                    ViewportRect::new(index as u32 * width, 0, width, extent.height).unwrap();
                views.push(ExtractedView {
                    view_layers: world
                        .get::<Camera>(camera.camera)
                        .map_or(nara_render_core::RenderLayerMask::DEFAULT, |c| {
                            c.render_layers.mask()
                        }),
                    id: camera.id,
                    camera_entity: camera.camera,
                    target: RenderTarget::Image(self.image.image()),
                    viewport,
                    mapping: camera
                        .projection
                        .view_mapping(camera.pose.affine().into(), viewport)
                        .unwrap()
                        .into(),
                    order: index as i32,
                    load: if index == 0 {
                        ViewLoadOp::Clear(clear)
                    } else {
                        ViewLoadOp::ClearViewport(clear)
                    },
                });
            }
            let mut builder = RenderFrameBuilder::new(self.source, self.frame_index, &views);
            builder.add_image(self.image);
            let frame = builder.build().unwrap();
            self.frame_index += 1;
            let offset = world
                .get_resource::<nara_scene::WorldOriginOffset3d>()
                .map_or([0.0; 3], |origin| origin.accumulated_offset);
            RenderInput::capture(
                world,
                frame.packets()[0].clone().with_world_origin_offset(offset),
            )
        }
    }

    fn cuboid(world: &mut World, position: Vec3, size: Vec3) -> Entity {
        let transform = Transform::from_translation(position);
        world
            .spawn((
                Mesh3d::from_mesh(geometry::cuboid(size).unwrap()),
                StandardMaterial::unlit(Color::rgb(0.035, 0.05, 0.075)),
                transform,
                GlobalTransform::from_transform(transform),
            ))
            .id()
    }

    fn volume(
        world: &mut World,
        fog: FogVolume3d,
        pose: Transform,
        layers: RenderLayers,
    ) -> Entity {
        world
            .spawn((fog, pose, GlobalTransform::from_transform(pose), layers))
            .id()
    }

    #[test]
    #[ignore = "requires a native GPU adapter"]
    fn aerial_only_preserves_sky_and_attenuates_both_sides_of_grid_for_both_sample_counts() {
        for msaa in [MsaaSamples::Off, MsaaSamples::X4] {
            let mut world = World::new();
            let camera = world
                .spawn((
                    Camera {
                        pipeline: nara_render_data::CameraPipeline::Pbr3d(
                            nara_render_data::Pbr3dCameraConfig {
                                msaa,
                                ..Default::default()
                            },
                        ),
                        ..Camera::pbr_3d()
                    },
                    nara_render_3d::AtmosphericSky3d::CLEAR,
                ))
                .id();
            let views = [TestView::orthographic(camera, 6.)];
            let mut render = FogRenderTest::new(96, 96);
            for (x, d) in [(-1.5, 4.), (1.5, 40.)] {
                cuboid(&mut world, Vec3::new(x, 0., -d), Vec3::new(2., 3., 1.));
            }
            let clear = render.draw(&world, &views);
            let mut fog = VolumetricFog3d {
                base_density: 0.,
                max_distance: 8.,
                grid_dimensions: nara_world_3d::FogGridDimensions([8, 8, 4]),
                ..atmosphere()
            };
            fog.aerial_perspective.enabled = true;
            fog.aerial_perspective.rayleigh_extinction_per_meter = nara_core::LinearRgb::BLACK;
            fog.aerial_perspective.mie_extinction_per_meter = 0.;
            let entity = world.spawn(fog).id();
            let zero = render.draw(&world, &views);
            zero.assert_region_within_1lsb(&clear, 0..96, 0..96);
            fog.aerial_perspective.mie_extinction_per_meter = 0.1;
            world.entity_mut(entity).insert(fog);
            let hazy = render.draw(&world, &views);
            hazy.save(&format!("aerial-{msaa:?}"));
            assert_ne!(hazy.pixel(24, 48), clear.pixel(24, 48));
            hazy.assert_region_within_1lsb(&clear, 8..88, 4..14);
            assert_ne!(hazy.pixel(72, 48), clear.pixel(72, 48));
        }
    }

    #[test]
    #[ignore = "requires a native GPU adapter"]
    fn aerial_oblique_infinite_projection_uses_longer_paths_without_atmospheric_sky() {
        let mut world = World::new();
        let projection = CameraProjection::Perspective {
            fov_y: std::f32::consts::FRAC_PI_2,
            near: 0.1,
            far: None,
        };
        let camera = world
            .spawn(Camera::pbr_3d().try_with_projection(projection).unwrap())
            .id();
        let views = [TestView::new(camera, projection)];
        let mut render = FogRenderTest::new(97, 97);
        let wall = cuboid(
            &mut world,
            Vec3::new(0., 0., -20.5),
            Vec3::new(48., 24., 1.),
        );
        world
            .entity_mut(wall)
            .insert(StandardMaterial::unlit(Color::WHITE));
        let clear = render.draw(&world, &views);
        let mut fog = VolumetricFog3d {
            base_density: 0.,
            max_distance: 8.,
            grid_dimensions: nara_world_3d::FogGridDimensions([8, 8, 4]),
            ..atmosphere()
        };
        fog.aerial_perspective.enabled = true;
        fog.aerial_perspective.rayleigh_extinction_per_meter = nara_core::LinearRgb::BLACK;
        fog.aerial_perspective.mie_extinction_per_meter = 0.06;
        fog.aerial_perspective.horizon_blend_strength = 0.;
        world.spawn(fog);
        let hazy = render.draw(&world, &views);
        hazy.save("aerial-infinite-perspective");
        assert_eq!(clear.pixel(48, 48), clear.pixel(84, 48));
        let center = hazy.pixel(48, 48)[0];
        let edge = hazy.pixel(84, 48)[0];
        assert!(
            edge < center && center < clear.pixel(48, 48)[0],
            "center={center}, edge={edge}"
        );
        hazy.assert_region_within_1lsb(&clear, 5..90, 0..10);
    }

    fn atmosphere() -> VolumetricFog3d {
        VolumetricFog3d {
            base_density: 0.07,
            height_falloff: 0.16,
            albedo: nara_core::LinearRgb::WHITE,
            ambient_inscatter: nara_core::LinearRgb::BLACK,
            anisotropy: 0.0,
            max_distance: 32.0,
            temporal_blend: 0.0,
            grid_dimensions: nara_world_3d::FogGridDimensions([112, 72, 64]),
            sky_coupling: 0.0,
            ..Default::default()
        }
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn fog_history_survives_rollback_and_releases_an_empty_batch() {
        let mut world = World::new();
        let cameras = [TestView::orthographic(
            world.spawn(Camera::pbr_3d()).id(),
            4.0,
        )];
        let mut render = FogRenderTest::new(64, 64);
        world.spawn(VolumetricFog3d {
            base_density: 0.0,
            max_distance: 8.0,
            temporal_blend: 0.9,
            grid_dimensions: nara_world_3d::FogGridDimensions([8, 8, 4]),
            ..atmosphere()
        });
        let medium = volume(
            &mut world,
            FogVolume3d {
                half_extents: Vec3::splat(10.0),
                density: 0.4,
                albedo: nara_core::LinearRgb::BLACK,
                emissive: nara_core::LinearRgb::new(1.0, 0.0, 0.0),
                edge_falloff: 0.0,
                ..Default::default()
            },
            Transform::from_translation(Vec3::NEG_Z * 4.0),
            RenderLayers::default(),
        );
        let initial = render.draw(&world, &cameras).pixel(32, 32);
        assert!(initial[0] > 180 && initial[1] < 25, "{initial:?}");
        world.get_mut::<FogVolume3d>(medium).unwrap().emissive.r = 0.4;

        reject_fog(&mut render, &world, &cameras);
        let blended = render.draw(&world, &cameras).pixel(32, 32);
        assert!(
            blended[0] > 180 && blended[0] < initial[0] && blended[1] < 25,
            "{initial:?} -> {blended:?}"
        );

        let views = ExtractedViews::default();
        let empty = RenderFrameBuilder::new(render.source, render.frame_index, &views)
            .build()
            .unwrap();
        render.frame_index += 1;
        render.renderer.render_frame(&world, &empty, &[]).unwrap();
        let restarted = render.draw(&world, &cameras);
        let fresh = restarted.pixel(32, 32);
        assert!(
            blended[0] > fresh[0] + 35 && fresh[0] > 70,
            "{blended:?} vs {fresh:?}"
        );
        assert!(
            restarted.work.created_texture_calls >= 3,
            "medium and both history volumes must be rebuilt"
        );

        let empty_view_target = render.draw(&world, &[]);
        assert_eq!(empty_view_target.fog_passes, 0);
        let restarted = render.draw(&world, &cameras);
        assert!(restarted.work.created_texture_calls >= 3);
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn directional_cascades_cast_visible_volumetric_light_shafts() {
        let mut world = World::new();
        world.spawn(atmosphere());
        world.insert_resource(ShadowConfig3d {
            cascade_resolution: 512,
            shadow_distance: 36.0,
            ..Default::default()
        });
        let sun_pose = Transform::from_looking_to(Vec3::ZERO, Vec3::NEG_Y, Vec3::Z).unwrap();
        world.spawn((
            DirectionalLight {
                color: Color::rgb(1.0, 0.83, 0.63),
                intensity: 6.0,
                shadows_enabled: true,
            },
            sun_pose,
            GlobalTransform::from_transform(sun_pose),
        ));
        let blocker = cuboid(
            &mut world,
            Vec3::new(0.0, 3.5, -15.0),
            Vec3::new(2.4, 0.55, 25.5),
        );
        let camera = TestView::orthographic(world.spawn(Camera::pbr_3d()).id(), 5.4);
        let mut render = FogRenderTest::new(256, 160);

        let shadowed = render.draw(&world, std::slice::from_ref(&camera));
        world.entity_mut(blocker).insert(NotShadowCaster);
        let unshadowed = render.draw(&world, std::slice::from_ref(&camera));
        shadowed.save("directional-csm");
        unshadowed.save("directional-unoccluded");

        let shadow = shadowed.channel(119..137, 82..122, 0);
        let lit = shadowed.channel(43..68, 82..122, 0);
        let no_caster = unshadowed.channel(119..137, 82..122, 0);
        eprintln!(
            "Directional red in the shaft: {shadow:.1}, beside: {lit:.1}, unoccluded: {no_caster:.1}"
        );
        assert!(lit - shadow > 24.0 && no_caster - shadow > 24.0);
        assert!((lit - no_caster).abs() < 5.0);

        let clouds = world
            .spawn(VolumetricClouds3d {
                base_altitude: 48.0,
                layer_thickness: 112.0,
                coverage: 1.0,
                density: 0.09,
                cloud_scale: 0.014,
                wind_velocity: Vec2::ZERO,
                temporal_blend: 0.0,
                shadow_strength: 0.0,
                shadow_extent: 96.0,
                ..Default::default()
            })
            .id();
        let clouds_without_shadows = render.draw(&world, std::slice::from_ref(&camera));
        world
            .get_mut::<VolumetricClouds3d>(clouds)
            .unwrap()
            .shadow_strength = 1.0;
        let cloud_shadow = render.draw(&world, &[camera]);
        cloud_shadow.save("directional-cloud-shadow");
        let shadow_drop = clouds_without_shadows.channel(43..213, 82..122, 0)
            - cloud_shadow.channel(43..213, 82..122, 0);
        eprintln!("Cloud projection reduced mean red by {shadow_drop:.1}");
        assert!(shadow_drop > 20.0);
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn perspective_clustered_froxel_fog_matches_origin_at_large_world_coordinates() {
        const WIDTH: u32 = 192;
        const HEIGHT: u32 = 120;
        let mut render = FogRenderTest::new(WIDTH, HEIGHT);
        let mut draw = |shift: Vec3, far| {
            let mut world = World::new();
            world.spawn(VolumetricFog3d {
                height_falloff: 0.0,
                ..atmosphere()
            });
            world.insert_resource(ShadowConfig3d {
                cascade_resolution: 512,
                shadow_distance: 32.0,
                local_shadow_resolution: 256,
                local_shadow_budget: 8,
                ..Default::default()
            });
            // Dyadic offsets survive the authored f32 transform even at 1,000 km.
            let point = Transform::from_translation(shift + Vec3::new(-0.375, 0.0, -0.5625));
            world.spawn((
                PointLight {
                    color: Color::rgb(1.0, 0.0, 0.0),
                    intensity: 2.0,
                    range: 0.75,
                    shadows_enabled: false,
                },
                point,
                GlobalTransform::from_transform(point),
            ));
            let spot =
                Transform::from_looking_to(shift + Vec3::new(3.0, 2.0, -8.0), Vec3::NEG_Y, Vec3::Z)
                    .unwrap();
            world.spawn((
                SpotLight {
                    color: Color::rgb(0.0, 0.0, 1.0),
                    intensity: 64.0,
                    range: 6.0,
                    inner_angle: 0.43,
                    outer_angle: 0.68,
                    shadows_enabled: true,
                },
                spot,
                GlobalTransform::from_transform(spot),
            ));
            let sun = Transform::from_looking_to(shift, Vec3::NEG_Y, Vec3::Z).unwrap();
            world.spawn((
                DirectionalLight {
                    color: Color::WHITE,
                    intensity: 0.35,
                    shadows_enabled: true,
                },
                sun,
                GlobalTransform::from_transform(sun),
            ));
            cuboid(
                &mut world,
                shift + Vec3::new(3.5, 0.75, -8.0),
                Vec3::new(0.5, 0.25, 2.0),
            );
            volume(
                &mut world,
                FogVolume3d {
                    half_extents: Vec3::new(2.0, 1.5, 1.5),
                    density: 0.12,
                    edge_falloff: 0.2,
                    ..Default::default()
                },
                Transform::from_translation(shift + Vec3::new(2.5, 0.0, -8.0)),
                RenderLayers::DEFAULT,
            );
            let mut camera = TestView::new(
                world.spawn(Camera::pbr_3d()).id(),
                CameraProjection::Perspective {
                    fov_y: 1.0,
                    near: 0.05,
                    far,
                },
            );
            camera.pose = Transform::from_translation(shift);
            render.draw_with_clear(&world, &[camera], Color::BLACK)
        };
        for far in [Some(64.0), None] {
            let reference = draw(Vec3::ZERO, far);
            let red = reference.channel(18..32, 54..66, 0);
            let blue = reference.channel(125..134, 58..72, 2);
            assert!(
                red > reference.channel(18..32, 54..66, 2) + 25.0,
                "point red={red}"
            );
            assert!(
                blue > reference.channel(125..134, 58..72, 0) + 25.0,
                "spot blue={blue}"
            );
            reference.save(if far.is_some() {
                "froxel-finite"
            } else {
                "froxel-infinite"
            });
            for shift in [
                Vec3::new(100_000.0, 250.25, -100_000.0),
                Vec3::new(1_000_000.0, 0.0, 1_000_000.0),
            ] {
                let distant = draw(shift, far);
                distant.save(&format!("froxel-{}-{}", shift.x, far.is_some()));
                reference.assert_region_within_1lsb(&distant, 0..WIDTH, 0..HEIGHT);
            }
        }
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn clustered_point_and_spot_lights_cast_colored_fog() {
        let mut world = World::new();
        world.spawn(VolumetricFog3d {
            height_falloff: 0.0,
            ..atmosphere()
        });
        world.insert_resource(ShadowConfig3d {
            local_shadow_resolution: 256,
            local_shadow_budget: 8,
            ..Default::default()
        });
        let point_pose = Transform::from_xyz(-2.55, 1.55, -8.0);
        let point = world
            .spawn((
                PointLight {
                    color: Color::rgb(1.0, 0.025, 0.01),
                    intensity: 22.0,
                    range: 4.4,
                    shadows_enabled: true,
                },
                point_pose,
                GlobalTransform::from_transform(point_pose),
            ))
            .id();
        let spot_pose =
            Transform::from_looking_to(Vec3::new(2.55, 1.65, -8.0), Vec3::NEG_Y, Vec3::Z).unwrap();
        let spot = world
            .spawn((
                SpotLight {
                    color: Color::rgb(0.01, 0.06, 1.0),
                    intensity: 42.0,
                    range: 4.4,
                    inner_angle: 0.43,
                    outer_angle: 0.68,
                    shadows_enabled: true,
                },
                spot_pose,
                GlobalTransform::from_transform(spot_pose),
            ))
            .id();
        for x in [-2.55, 2.55] {
            cuboid(
                &mut world,
                Vec3::new(x, 0.65, -8.0),
                Vec3::new(1.08, 0.20, 3.1),
            );
        }
        let camera = TestView::orthographic(world.spawn(Camera::pbr_3d()).id(), 6.0);
        let mut render = FogRenderTest::new(288, 160);
        let shadowed = render.draw(&world, std::slice::from_ref(&camera));
        world.get_mut::<PointLight>(point).unwrap().shadows_enabled = false;
        world.get_mut::<SpotLight>(spot).unwrap().shadows_enabled = false;
        let lit = render.draw(&world, &[camera]);
        shadowed.save("clustered-local-shadows");
        lit.save("clustered-local-unoccluded");

        let red = lit.channel(66..86, 94..114, 0);
        let blue = lit.channel(202..222, 94..114, 2);
        let red_shadow = shadowed.channel(66..86, 94..114, 0);
        let blue_shadow = shadowed.channel(202..222, 94..114, 2);
        eprintln!("Point red {red:.1} → {red_shadow:.1}, spot blue {blue:.1} → {blue_shadow:.1}");
        assert!(red - lit.channel(66..86, 94..114, 2) > 35.0);
        assert!(blue - lit.channel(202..222, 94..114, 0) > 35.0);
        assert!(red - lit.channel(130..155, 94..114, 0) > 25.0);
        assert!(blue - lit.channel(130..155, 94..114, 2) > 25.0);
        assert!(red - red_shadow > 12.0 && blue - blue_shadow > 12.0);
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn transformed_fog_volumes_respect_geometry_and_render_layers() {
        let mut world = World::new();
        let layers = RenderLayers::layer(3);
        let cameras = [layers, RenderLayers::layer(4)].map(|layer| {
            TestView::orthographic(
                world.spawn(Camera::pbr_3d().with_render_layers(layer)).id(),
                4.0,
            )
        });
        let mut render = FogRenderTest::new(384, 128);
        let clear = render.draw(&world, &cameras);
        assert_eq!(clear.fog_passes, 0);
        let box_pose = Transform::from_xyz(-1.35, 0.0, -7.0)
            .with_rotation(Quat::from_rotation_z(0.15))
            .with_scale(Vec3::new(1.1, 0.9, 1.0));
        let box_id = volume(
            &mut world,
            FogVolume3d {
                half_extents: Vec3::new(0.83, 0.98, 0.9),
                density: 0.55,
                emissive: nara_core::LinearRgb::new(0.75, 0.14, 0.03),
                edge_falloff: 0.07,
                ..Default::default()
            },
            box_pose,
            layers,
        );
        let ellipsoid_id = volume(
            &mut world,
            FogVolume3d {
                shape: FogVolumeShape3d::Ellipsoid,
                half_extents: Vec3::new(0.89, 0.77, 1.17),
                density: 0.58,
                emissive: nara_core::LinearRgb::new(0.025, 0.55, 0.69),
                edge_falloff: 0.18,
                ..Default::default()
            },
            Transform::from_xyz(1.35, 0.0, -8.0).with_scale(Vec3::new(1.0, 1.18, 1.2)),
            layers,
        );
        for (position, visible) in [
            (Vec3::new(0.0, 0.0, 12.0), true),
            (Vec3::new(0.0, 0.0, -124.0), true),
            (Vec3::new(18.0, 0.0, -5.0), true),
            (Vec3::new(0.0, 0.0, -5.0), false),
        ] {
            let entity = volume(
                &mut world,
                FogVolume3d {
                    half_extents: Vec3::splat(3.0),
                    emissive: nara_core::LinearRgb::WHITE,
                    ..Default::default()
                },
                Transform::from_translation(position),
                layers,
            );
            if !visible {
                world.entity_mut(entity).insert(InheritedVisibility::HIDDEN);
            }
        }

        let fog = render.draw(&world, &cameras);
        fog.save("local-volumes-layer-isolation");
        assert_eq!(fog.fog_passes, 1);
        assert!(fog.pixel(53, 64)[0] > 100 && fog.pixel(139, 64)[2] > 100);
        assert!(fog.pixel(37, 45)[0] > 80);
        assert_eq!(fog.pixel(160, 42), clear.pixel(160, 42)); // Ellipsoid bounding-box corner.
        let is_cpu_adapter = render.gpu.adapter().get_info().device_type == wgpu::DeviceType::Cpu;
        let assert_clean = |actual: &FogFrame, x: Range<u32>, y: Range<u32>| {
            if is_cpu_adapter {
                actual.assert_region_within_1lsb(&clear, x, y);
            } else {
                actual.assert_region_equals(&clear, x, y);
            }
        };
        assert_clean(&fog, 0..192, 0..27);
        assert_clean(&fog, 86..107, 0..128);
        assert_clean(&fog, 192..384, 0..128);
        world.entity_mut(box_id).insert(InheritedVisibility::HIDDEN);
        let hidden = render.draw(&world, &cameras);
        assert_clean(&hidden, 0..90, 0..128);
        world.despawn(ellipsoid_id);
        let inactive = render.draw(&world, &cameras);
        assert_eq!(inactive.fog_passes, 0);
        assert_eq!(inactive.pixels, clear.pixels);
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn temporal_history_resets_and_split_view_grids_are_isolated() {
        let mut world = World::new();
        let layers = [RenderLayers::layer(3), RenderLayers::layer(4)];
        let mut cameras = layers.map(|layer| {
            TestView::orthographic(
                world
                    .spawn((
                        Camera::pbr_3d().with_render_layers(layer),
                        TemporalJitter3d::default(),
                    ))
                    .id(),
                5.0,
            )
        });
        let settings = VolumetricFog3d {
            base_density: 0.0,
            max_distance: 18.0,
            grid_dimensions: nara_world_3d::FogGridDimensions([64, 48, 32]),
            temporal_blend: 0.88,
            ..atmosphere()
        };
        world.spawn((settings, layers[0]));
        world.spawn((
            VolumetricFog3d {
                grid_dimensions: nara_world_3d::FogGridDimensions([43, 31, 24]),
                depth_distribution: 1.45,
                ..settings
            },
            layers[1],
        ));
        let [left, _right] = layers
            .into_iter()
            .zip([Vec3::new(0.7, 0.055, 0.02), Vec3::new(0.02, 0.15, 0.7)])
            .map(|(layers, emissive)| {
                volume(
                    &mut world,
                    FogVolume3d {
                        half_extents: Vec3::splat(24.0),
                        density: 0.15,
                        emissive: emissive.into(),
                        ..Default::default()
                    },
                    Transform::from_xyz(0.0, 0.0, -8.0),
                    layers,
                )
            })
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();
        let mut render = FogRenderTest::new(320, 128);
        let initial = render.draw(&world, &cameras);
        for _ in 0..4 {
            render.draw(&world, &cameras);
        }
        assert_eq!(initial.fog_passes, 2);
        assert!(initial.pixel(80, 64)[0] > initial.pixel(80, 64)[2] + 60);
        assert!(initial.pixel(240, 64)[2] > initial.pixel(240, 64)[0] + 60);

        world.get_mut::<FogVolume3d>(left).unwrap().emissive.r = 0.12;
        cameras[0].pose.translation.x += 1.6;
        let moved = render.draw(&world, &cameras);
        let overlap = moved.channel(60..100, 50..77, 0);
        let uncovered = moved.channel(148..158, 50..77, 0);
        eprintln!("Reprojected red {overlap:.1}, newly revealed red {uncovered:.1}");
        assert!(overlap - uncovered > 35.0);
        moved.save("temporal-reprojection-split-view");
        let mut last = overlap;
        for _ in 0..18 {
            let frame = render.draw(&world, &cameras);
            let now = frame.channel(60..100, 50..77, 0);
            assert!(
                now > 50.0 && now <= last + 1.0 && last - now < 18.0,
                "{last:.1} → {now:.1}"
            );
            assert!(
                (frame.channel(211..261, 50..77, 2) - initial.channel(211..261, 50..77, 2)).abs()
                    <= 1.0
            );
            last = now;
        }
        assert!(overlap - last > 30.0 && last - uncovered < 24.0);

        world.get_mut::<FogVolume3d>(left).unwrap().emissive.r = 0.4;
        world
            .entity_mut(cameras[0].camera)
            .insert(CameraCut3d::default());
        let cut = render.draw(&world, &cameras);
        cut.save("temporal-camera-cut");
        assert!(cut.channel(60..100, 50..77, 0) - last > 40.0);
        assert!((cut.channel(60..100, 50..77, 0) - cut.channel(148..158, 50..77, 0)).abs() < 1.0);
        cut.assert_region_equals(&initial, 180..310, 30..100);

        world.get_mut::<FogVolume3d>(left).unwrap().emissive.r = 0.12;
        render.image = FogRenderTest::image(render.image.image(), 352, 128);
        let resized = render.draw(&world, &cameras);
        assert!((resized.channel(60..100, 50..77, 0) - uncovered).abs() < 2.0);
        world.get_mut::<FogVolume3d>(left).unwrap().emissive.r = 0.4;
        render.image = FogRenderTest::image(RenderImage2d::allocate_handle().unwrap(), 352, 128);
        let switched = render.draw(&world, &cameras);
        assert!(
            (switched.channel(60..100, 50..77, 0) - cut.channel(60..100, 50..77, 0)).abs() < 2.0
        );
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn steady_frames_reuse_froxel_textures_and_buffers_under_msaa() {
        for msaa in [MsaaSamples::Off, MsaaSamples::X4] {
            let mut world = World::new();
            let camera = TestView::new(
                world
                    .spawn(Camera {
                        pipeline: nara_render_data::CameraPipeline::Pbr3d(
                            nara_render_data::Pbr3dCameraConfig {
                                msaa,
                                ..Default::default()
                            },
                        ),

                        ..Camera::pbr_3d()
                    })
                    .id(),
                CameraProjection::default(),
            );
            let cameras = [camera];
            let mut render = FogRenderTest::new(256, 144);
            let slab = cuboid(
                &mut world,
                Vec3::new(0.0, 0.0, -3.75),
                Vec3::new(1.0, 0.6, 0.5),
            );
            world.entity_mut(slab).insert(NotShadowCaster);
            let clear = render.draw(&world, &cameras);
            volume(
                &mut world,
                FogVolume3d {
                    half_extents: Vec3::new(3.1, 1.45, 2.2),
                    density: 0.4,
                    emissive: nara_core::LinearRgb::new(0.18, 0.57, 0.92),
                    edge_falloff: 0.35,
                    ..Default::default()
                },
                Transform::from_xyz(0.0, 0.0, -9.0),
                RenderLayers::DEFAULT,
            );
            for _ in 0..4 {
                render.draw(&world, &cameras);
            }
            let is_cpu_adapter =
                render.gpu.adapter().get_info().device_type == wgpu::DeviceType::Cpu;
            let mut steady_baseline: Option<FogFrame> = None;
            for frame in 0..8 {
                let fog = render.draw(&world, &cameras);
                assert_eq!(fog.work.created_buffer_calls, 0, "{msaa:?} frame {frame}");
                assert_eq!(fog.work.created_texture_calls, 0, "{msaa:?} frame {frame}");
                assert_eq!(fog.fog_passes, 1);
                if is_cpu_adapter {
                    // On Mesa llvmpipe, opening the LoadOp::Load + StoreOp::Store OpaqueComposite
                    // pass on a 64x64 tile that also contains fogged background pixels flushes the
                    // whole Rgba8UnormSrgb tile back through linear->sRGB (1-LSB RGB round-trip
                    // drift even when zero-fog slab pixels discard). Alpha and steady fog frames
                    // remain bit-exact, and hardware GPUs stay bit-exact against clear.
                    fog.assert_region_within_1lsb(&clear, 116..140, 63..81);
                    if let Some(baseline) = &steady_baseline {
                        fog.assert_region_equals(baseline, 116..140, 63..81);
                    } else {
                        steady_baseline = Some(FogFrame {
                            extent: fog.extent,
                            pixels: fog.pixels.clone(),
                            work: fog.work,
                            fog_passes: fog.fog_passes,
                        });
                    }
                } else {
                    fog.assert_region_equals(&clear, 116..140, 63..81);
                }
                assert!(fog.pixel(98, 74)[2] > clear.pixel(98, 74)[2] + 55);
                if frame == 7 {
                    fog.save(&format!("depth-composite-{}x-msaa", msaa.count()));
                }
            }
        }
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn transparent_mesh_and_gpu_particles_use_their_own_froxel_depth() {
        for msaa in [MsaaSamples::Off, MsaaSamples::X4] {
            let mut app = App::new();
            app.add_plugins((
                AssetPlugin,
                SpatialPlugin,
                RenderPlugin::default(),
                Render3dCorePlugin,
                Vfx3dSimulationPlugin,
            ))
            .unwrap();
            let world = app.world_mut().unwrap();
            let camera = TestView::orthographic(
                world
                    .spawn(Camera {
                        pipeline: nara_render_data::CameraPipeline::Pbr3d(
                            nara_render_data::Pbr3dCameraConfig {
                                msaa,
                                ..Default::default()
                            },
                        ),

                        ..Camera::pbr_3d()
                    })
                    .id(),
                4.0,
            );
            let material = Material3dAsset::new(Material3dDescriptor {
                base_color: Color::rgba(0.0, 1.0, 0.0, 0.96),
                alpha_mode: AlphaMode::Blend(nara_asset::BlendMode::Premultiplied),
                shading_model: ShadingModel3d::Unlit,
                ..Default::default()
            })
            .unwrap();
            world.spawn((
                Mesh3d::from_mesh(geometry::cuboid(Vec3::new(0.9, 0.9, 0.035)).unwrap()),
                StandardMaterial::from_asset(std::sync::Arc::new(material)),
                Transform::from_xyz(-1.0, 0.0, -1.4),
            ));
            world.spawn((
                GpuParticleEmitter3d {
                    max_particles: 1,
                    spawn_rate: 0.0,
                    initial_burst: 1,
                    lifetime_range: Vec2::splat(4.0),
                    initial_velocity: Vec3::ZERO,
                    velocity_spread: Vec3::ZERO,
                    gravity: Vec3::ZERO,
                    wind_influence: 0.0,
                    start_size: 1.0,
                    end_size: 1.0,
                    start_color: Color::rgb(0.0, 0.0, 1.0),
                    end_color: Color::rgb(0.0, 0.0, 1.0),
                    soft_depth: 0.0,
                    ..Default::default()
                },
                Transform::from_xyz(1.0, 0.0, -5.0),
            ));
            app.update_with_delta(FixedTime::DEFAULT_TIMESTEP).unwrap();
            let mut render = FogRenderTest::new(192, 128);
            let clear = render.draw(app.world(), std::slice::from_ref(&camera));

            volume(
                app.world_mut().unwrap(),
                FogVolume3d {
                    half_extents: Vec3::new(2.8, 1.7, 2.0),
                    density: 0.8,
                    emissive: nara_core::LinearRgb::new(0.7, 0.0, 0.0),
                    edge_falloff: 0.0,
                    ..Default::default()
                },
                Transform::from_xyz(0.0, 0.0, -5.0),
                RenderLayers::DEFAULT,
            );
            let fog = render.draw(app.world(), &[camera]);
            fog.save(&format!("transparent-mesh-and-particles-{}x", msaa.count()));
            let mesh = fog.pixel(64, 64);
            let particle = fog.pixel(128, 64);
            let background = fog.pixel(96, 45);
            eprintln!(
                "{msaa:?}: foreground {mesh:?}, particle {particle:?}, background {background:?}"
            );
            assert_eq!(fog.fog_passes, 1);
            assert!(background[0] > 150 && mesh[0] < 60 && mesh[1] > 230);
            assert!(clear.pixel(128, 64)[2] > 230);
            assert!(
                particle[2] > 85 && particle[2] < 160,
                "blue light must traverse half the fog volume"
            );
        }
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn transparent_clear_keeps_fog_coverage_and_respects_camera_far_plane() {
        for msaa in [MsaaSamples::Off, MsaaSamples::X4] {
            let mut world = World::new();
            let camera = TestView::new(
                world
                    .spawn(Camera {
                        pipeline: nara_render_data::CameraPipeline::Pbr3d(
                            nara_render_data::Pbr3dCameraConfig {
                                msaa,
                                ..Default::default()
                            },
                        ),

                        ..Camera::pbr_3d()
                    })
                    .id(),
                CameraProjection::Orthographic {
                    zoom: 1.0,
                    height: 4.0,
                    near: 1.0,
                    far: 5.0,
                },
            );
            let mut render = FogRenderTest::new(96, 64);
            let atmosphere = world
                .spawn(VolumetricFog3d {
                    near_plane: 0.25,
                    max_distance: 20.0,
                    base_density: 0.3,
                    height_falloff: 0.0,
                    ambient_inscatter: nara_core::LinearRgb::BLACK,
                    emissive_color: nara_core::LinearRgb::new(0.8, 0.15, 0.04),
                    sky_coupling: 0.0,
                    temporal_blend: 0.0,
                    grid_dimensions: nara_world_3d::FogGridDimensions([8, 8, 1]),
                    ..Default::default()
                })
                .id();
            let clear = Color::rgba(0.0, 0.0, 0.0, 0.0);
            let fog = render.draw_with_clear(&world, std::slice::from_ref(&camera), clear);
            let pixel = fog.pixel(48, 32);
            let expected_alpha = ((1.0 - (-0.3_f32 * 4.0).exp()) * 255.0).round() as u8;
            assert!(
                pixel[3].abs_diff(expected_alpha) <= 2,
                "fog coverage {pixel:?}"
            );
            assert!(pixel[0] > 100 && pixel[0] > pixel[1] && pixel[1] > pixel[2]);
            fog.save(&format!("transparent-clear-{}x", msaa.count()));

            world
                .get_mut::<VolumetricFog3d>(atmosphere)
                .unwrap()
                .base_height = -100.0;
            world
                .get_mut::<VolumetricFog3d>(atmosphere)
                .unwrap()
                .height_falloff = 16.0;
            let vacuum = render.draw_with_clear(&world, &[camera], clear);
            assert_eq!(vacuum.fog_passes, 1);
            assert_eq!(vacuum.pixel(48, 32), [0; 4]);
        }
    }
}
