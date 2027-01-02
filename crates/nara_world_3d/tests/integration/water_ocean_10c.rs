use nara_core::{Affine3A, Vec2, Vec3};
use nara_world_3d::{OceanSpectrumConfig, Water3d, WaterWaveModel};

#[test]
fn cascade_bands_partition_wavenumbers_and_cpu_swell_tracks_time() {
    for resolution in [64, 128, 256] {
        let spectrum = OceanSpectrumConfig {
            resolution,
            ..Default::default()
        };
        let bands = spectrum.cascade_bands();
        assert_eq!(bands[0].1.start, 0.0);
        for pair in bands.windows(2) {
            assert_eq!(pair[0].1.end, pair[1].1.start);
            assert!(!pair[0].1.contains(&pair[1].1.start));
            assert!(pair[1].1.contains(&pair[0].1.end));
            assert!(pair[1].0 < pair[0].0);
        }
        for (patch, band) in bands {
            assert!(band.end > band.start);
            assert!(band.end < std::f32::consts::PI * resolution as f32 / patch);
        }
    }
    let water = Water3d {
        wave_model: WaterWaveModel::FftSpectrum(OceanSpectrumConfig::default()),
        ..Default::default()
    };
    let xz = Vec2::new(5.25, -7.0);
    let sample = water.sample_surface(xz, 1.0);
    assert_eq!(sample, water.sample_surface(xz, 1.0));
    assert!(sample.velocity.length() > 0.01 && sample.normal.is_normalized());
    assert!((sample.height - water.sample_surface(xz, 1.5).height).abs() > 0.005);
    let translated = water
        .sample_transformed_surface(Affine3A::from_translation(Vec3::Y * 2.0), xz, 1.0)
        .unwrap();
    assert!((translated.height - sample.height - 2.0).abs() < 1e-5);
}

#[cfg(all(feature = "render", not(target_family = "wasm")))]
mod native {
    use std::{
        f32::consts::FRAC_PI_4,
        sync::{Arc, Mutex, mpsc},
        time::Duration,
    };

    use nara_app::{App, RealTime, RenderTime, RuntimeTimeSettings, VirtualTime};
    use nara_asset::{
        AssetPlugin,
        image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
        model::{Material3dAsset, Material3dDescriptor, ShadingModel3d},
    };
    use nara_core::{Color, Quat};
    use nara_ecs::{ChildOf, Entity, World};
    use nara_render_3d::{
        Camera, CameraCut3d, CameraProjection, DirectionalLight, Fog3d, FogMode3d, Gpu3dPass,
        Mesh3d, MsaaSamples, Render3dCorePlugin, RenderFeature3d, RenderFeature3dPrepare,
        StandardMaterial, geometry,
    };
    use nara_render_core::{
        CapturedRenderTime, Extent2d, ExtractedView, ExtractedViews, PostProcessMode,
        RenderFrameBuilder, RenderFramePacket, RenderFrameSourceGeneration, RenderImage2d,
        RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, ViewportRect,
        build_image_render_frame_packet,
        gpu::{
            GpuContext, GpuDeviceErrors, RenderInput, RenderPass, RenderPassContext, Renderer,
            WgpuNativeWorkStats, WgpuRenderError, poll_gpu, readback_rgba8,
        },
        graph::PassId,
    };
    use nara_render_host::write_rgba8_png;
    use nara_scene::WorldWind3d;
    use nara_scene::{
        FloatingOrigin3d, FloatingOriginSettings3d, WorldOriginOffset3d,
        spatial::{GlobalTransform, OriginExempt, SpatialPlugin, Transform},
    };
    use nara_vfx_3d::{GpuParticleSpawnShape3d, Vfx3dSimulationPlugin, install_vfx_3d};
    use nara_world_3d::{
        InteractorShape3d, WaterFeature3d, World3dPlugin, WorldInteractor3d, WorldInteractorState3d,
    };

    use super::*;

    const WIDTH: u32 = 384;
    const HEIGHT: u32 = 216;
    const SKY: Color = Color::rgb(0.27, 0.49, 0.66);
    const TIMEOUT: Duration = Duration::from_secs(15);

    struct HalfReadback {
        buffer: wgpu::Buffer,
        size: wgpu::Extent3d,
        stride: u32,
    }

    impl HalfReadback {
        fn copy(
            gpu: &mut RenderFeature3dPrepare<'_, '_>,
            image: &wgpu::Texture,
            layers: std::ops::Range<u32>,
        ) -> Self {
            Self::copy_mip(gpu, image, 0, layers)
        }

        fn copy_mip(
            gpu: &mut RenderFeature3dPrepare<'_, '_>,
            image: &wgpu::Texture,
            mip_level: u32,
            layers: std::ops::Range<u32>,
        ) -> Self {
            assert_eq!(image.format(), wgpu::TextureFormat::Rgba16Float);
            let base = image.size();
            let size = wgpu::Extent3d {
                width: (base.width >> mip_level).max(1),
                height: (base.height >> mip_level).max(1),
                depth_or_array_layers: layers.len() as u32,
            };
            let stride = (size.width * 8).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
            let buffer = gpu.device().create_buffer(&wgpu::BufferDescriptor {
                label: Some("water_ocean_10c_readback"),
                size: u64::from(stride) * u64::from(size.height * size.depth_or_array_layers),
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            gpu.encoder().copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    mip_level,
                    origin: wgpu::Origin3d {
                        z: layers.start,
                        ..Default::default()
                    },
                    ..image.as_image_copy()
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: &buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(stride),
                        rows_per_image: Some(size.height),
                    },
                },
                size,
            );
            Self {
                buffer,
                size,
                stride,
            }
        }

        fn read(self, gpu: &GpuContext) -> Vec<Vec<[f32; 4]>> {
            let slice = self.buffer.slice(..);
            let (send, receive) = mpsc::channel();
            slice.map_async(wgpu::MapMode::Read, move |result| {
                send.send(result).unwrap()
            });
            poll_gpu(gpu, None, TIMEOUT).unwrap();
            receive.recv_timeout(TIMEOUT).unwrap().unwrap();
            let mapped = slice.get_mapped_range().unwrap();
            let pixels = mapped
                .chunks_exact(self.stride as usize * self.size.height as usize)
                .map(|layer| {
                    layer
                        .chunks_exact(self.stride as usize)
                        .flat_map(|row| {
                            row[..self.size.width as usize * 8]
                                .as_chunks::<8>()
                                .0
                                .iter()
                        })
                        .map(|texel| {
                            std::array::from_fn(|channel| {
                                decode_half(u16::from_le_bytes([
                                    texel[2 * channel],
                                    texel[2 * channel + 1],
                                ]))
                            })
                        })
                        .collect()
                })
                .collect();
            drop(mapped);
            self.buffer.unmap();
            pixels
        }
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

    #[derive(Default)]
    struct Capture {
        requested: Option<Entity>,
        every_target: Option<Entity>,
        ocean_targets: Vec<RenderTarget>,
        check_residency: Vec<Entity>,
        resident_foam: Vec<Entity>,
        resident_oceans: Vec<Entity>,
        ocean: Option<[HalfReadback; 2]>,
        normal_mips: Vec<HalfReadback>,
        normal_mip_count: u32,
        foam: Option<HalfReadback>,
    }

    struct WaterProbe {
        water: WaterFeature3d,
        capture: Arc<Mutex<Capture>>,
    }

    impl RenderFeature3d for WaterProbe {
        fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
            nara_render_3d::FeatureDescriptor {
                flags: nara_render_3d::FeatureFlags::SCENE_COLOR
                    | nara_render_3d::FeatureFlags::OPAQUE_DEPTH
                    | nara_render_3d::FeatureFlags::SCENE_LIGHTING
                    | nara_render_3d::FeatureFlags::SHADOW_CASCADES,
                shared_reads: self.water.descriptor().shared_reads,
                ..nara_render_3d::FeatureDescriptor::new(
                    nara_render_3d::RenderFeature3dStage::BeforeTransparent,
                )
            }
        }

        fn extract(&mut self, world: &World, frames: &[&RenderFramePacket]) {
            self.water.extract(world, frames);
        }

        fn is_active_for_view(&self, view: &ExtractedView) -> bool {
            self.water.is_active_for_view(view)
        }

        fn declare_history(
            &self,
            view: &ExtractedView,
            graph: &mut nara_render_core::gpu::ViewGraph<'_>,
        ) {
            self.water.declare_history(view, graph);
        }

        fn finish_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
            self.water.finish_target(frame, submitted);
        }

        fn finish_frame_extraction(&mut self, submitted: bool) {
            self.water.finish_frame_extraction(submitted);
        }

        fn prepare(
            &mut self,
            gpu: &mut RenderFeature3dPrepare<'_, '_>,
            board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError> {
            self.water.prepare(gpu, board)?;
            let mut capture = self.capture.lock().unwrap();
            if let Some(entity) = capture.requested.take().or(capture.every_target) {
                if capture.every_target.is_some() {
                    capture
                        .ocean_targets
                        .push(gpu.frame_packet().logical_target());
                }
                capture.ocean = self.water.ocean_maps(entity).map(|(displacement, normal)| {
                    let normal_tex = normal.texture();
                    capture.normal_mip_count = normal_tex.mip_level_count();
                    capture.normal_mips = (0..normal_tex.mip_level_count())
                        .map(|level| HalfReadback::copy_mip(gpu, normal_tex, level, 0..3))
                        .collect();
                    [displacement, normal].map(|map| {
                        let texture = map.texture();
                        assert_eq!(texture.depth_or_array_layers(), 3);
                        HalfReadback::copy(gpu, texture, 0..3)
                    })
                });
                let (map, layer) = self.water.foam_history(entity).unwrap();
                assert_eq!((map.texture().width(), map.texture().height()), (256, 256));
                capture.foam = Some(HalfReadback::copy(gpu, map.texture(), layer..layer + 1));
            }
            capture.resident_foam = capture
                .check_residency
                .iter()
                .copied()
                .filter(|&id| self.water.foam_history(id).is_some())
                .collect();
            capture.resident_oceans = capture
                .check_residency
                .iter()
                .copied()
                .filter(|&id| self.water.ocean_maps(id).is_some())
                .collect();
            Ok(())
        }

        fn draw(
            &mut self,
            pass: &mut wgpu::RenderPass<'_>,
            board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError> {
            self.water.draw(pass, board)
        }
    }

    #[derive(Clone, Copy)]
    struct Shot {
        eye: Vec3,
        target: Vec3,
        projection: CameraProjection,
        clear: Color,
    }

    impl Shot {
        fn new(eye: Vec3, target: Vec3) -> Self {
            Self {
                eye,
                target,
                projection: CameraProjection::Perspective {
                    fov_y: FRAC_PI_4,
                    near: 0.1,
                    far: None,
                },
                clear: SKY,
            }
        }

        fn mapping(self, viewport: ViewportRect) -> nara_render_core::ViewMapping3d {
            let pose = Transform::from_translation(self.eye)
                .try_looking_at(self.target, Vec3::Y)
                .unwrap();
            self.projection
                .view_mapping(pose.affine().into(), viewport)
                .unwrap()
        }
    }

    struct Frame {
        rgba: Vec<u8>,
        work: WgpuNativeWorkStats,
    }

    impl Frame {
        fn changed(&self, other: &Self, threshold: u16) -> usize {
            self.rgba
                .as_chunks::<4>()
                .0
                .iter()
                .zip(other.rgba.as_chunks::<4>().0.iter())
                .filter(|&(left, right)| rgb_delta(left, right) > threshold)
                .count()
        }

        fn assert_no_allocations(&self) {
            assert_eq!(self.work.created_buffer_calls, 0, "{:?}", self.work);
            assert_eq!(self.work.created_texture_calls, 0, "{:?}", self.work);
        }

        fn save(&self, name: &str) {
            if let Some(directory) = std::env::var_os("NARA_WATER_10C_CAPTURES") {
                let path = std::path::Path::new(&directory).join(format!("{name}.png"));
                write_rgba8_png(&path, WIDTH, HEIGHT, &self.rgba).unwrap();
            }
        }
    }

    fn rgb_delta(left: &[u8], right: &[u8]) -> u16 {
        left[..3]
            .iter()
            .zip(&right[..3])
            .map(|(left, right)| u16::from(left.abs_diff(*right)))
            .sum()
    }

    struct Harness {
        gpu: GpuContext,
        renderer: Renderer,
        image: RenderImagePacket,
        id: RenderViewId,
        generation: RenderFrameSourceGeneration,
        frame: u64,
        capture: Arc<Mutex<Capture>>,
    }

    impl Harness {
        fn new() -> Self {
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
            .unwrap();
            Self::with_gpu(gpu)
        }

        fn with_gpu(gpu: GpuContext) -> Self {
            let adapter = gpu.adapter().get_info();
            assert_eq!(
                adapter.backend,
                if cfg!(target_os = "macos") {
                    wgpu::Backend::Metal
                } else {
                    wgpu::Backend::Vulkan
                }
            );
            eprintln!("{} ({:?})", adapter.name, adapter.backend);
            let mut renderer = Renderer::new(gpu.clone());
            let capture = Arc::new(Mutex::new(Capture::default()));
            let mut pass = Gpu3dPass::default();
            pass.register_feature(WaterProbe {
                water: WaterFeature3d::default(),
                capture: Arc::clone(&capture),
            });
            install_vfx_3d(&mut pass);
            renderer
                .passes_mut()
                .register_view_pass(nara_render_core::ViewPipelineId::RENDER_3D, pass)
                .unwrap();
            let image = RenderImagePacket::new(
                RenderImage2d::allocate_handle().unwrap(),
                Extent2d::new(WIDTH, HEIGHT).unwrap(),
            )
            .unwrap()
            .with_post_process_mode(PostProcessMode::Disabled);
            Self {
                gpu,
                renderer,
                image,
                capture,
                frame: 0,
                id: RenderViewId::try_acquire().unwrap(),
                generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
            }
        }

        fn viewport(&self) -> ViewportRect {
            ViewportRect::from_extent(self.image.extent()).unwrap()
        }

        fn draw(&mut self, world: &mut World, camera: Entity, shot: Shot, seconds: f32) -> Frame {
            let pose = Transform::from_translation(shot.eye)
                .try_looking_at(shot.target, Vec3::Y)
                .unwrap();
            world
                .entity_mut(camera)
                .insert(GlobalTransform::from_transform(pose));
            let viewport = self.viewport();
            let mut views = vec![ExtractedView {
                view_layers: nara_render_core::RenderLayerMask::DEFAULT,
                id: self.id,
                camera_entity: camera,
                target: RenderTarget::Image(self.image.image()),
                viewport,
                mapping: shot.mapping(viewport).into(),
                order: 0,
                load: ViewLoadOp::Clear(shot.clear),
            }];
            let time = CapturedRenderTime::new(
                RealTime::default(),
                VirtualTime {
                    elapsed: Duration::from_secs_f32(seconds),
                    ..Default::default()
                },
                RenderTime::default(),
                RuntimeTimeSettings::default(),
            );
            let mut extracted = ExtractedViews::default();
            extracted.replace(&mut views, None, &Default::default(), time);
            let packet = build_image_render_frame_packet(
                self.generation,
                self.frame,
                &extracted,
                self.image,
            )
            .unwrap()
            .unwrap();
            self.frame += 1;
            let (output, report) = self
                .renderer
                .render_to_image(world, &RenderInput::capture(world, packet))
                .unwrap();
            let rgba = readback_rgba8(&self.gpu, output.native_texture().unwrap()).unwrap();
            self.renderer.check_errors().unwrap();
            Frame {
                rgba,
                work: report.work,
            }
        }

        fn measure(&self, entity: Entity) {
            self.capture.lock().unwrap().requested = Some(entity);
        }

        fn take_capture(&self) -> Capture {
            std::mem::take(&mut *self.capture.lock().unwrap())
        }
    }

    fn sun(world: &mut World, position: Vec3, intensity: f32) -> Entity {
        let transform = Transform::from_translation(position)
            .try_looking_at(Vec3::ZERO, Vec3::Y)
            .unwrap();
        world
            .spawn((
                DirectionalLight {
                    color: Color::WHITE,
                    intensity,
                    shadows_enabled: false,
                },
                transform,
                GlobalTransform::from_transform(transform),
            ))
            .id()
    }

    fn app() -> App {
        let mut app = App::new();
        app.add_plugins((
            AssetPlugin,
            SpatialPlugin,
            Render3dCorePlugin,
            Vfx3dSimulationPlugin,
            World3dPlugin,
        ))
        .unwrap();
        app
    }

    fn gpu_without_bc() -> GpuContext {
        use std::{
            future::Future,
            pin::pin,
            task::{Context, Poll, Waker},
        };
        struct Errors;
        impl GpuDeviceErrors for Errors {
            fn observe_error(&self, _: &mut u64) -> Option<String> {
                None
            }
            fn on_device_lost(&self, _: &Arc<dyn Fn() + Send + Sync>) {}
        }
        fn ready<T>(future: impl Future<Output = T>) -> T {
            let Poll::Ready(output) = pin!(future).poll(&mut Context::from_waker(Waker::noop()))
            else {
                panic!("native adapter request must complete synchronously");
            };
            output
        }
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: if cfg!(target_os = "macos") {
                wgpu::Backends::METAL
            } else {
                wgpu::Backends::VULKAN
            },
            ..wgpu::InstanceDescriptor::new_without_display_handle_from_env()
        });
        let adapter = ready(instance.request_adapter(&Default::default())).unwrap();
        let (device, queue) = ready(adapter.request_device(&Default::default())).unwrap();
        assert!(
            !device
                .features()
                .contains(wgpu::Features::TEXTURE_COMPRESSION_BC)
        );
        GpuContext::from_shared(instance, adapter, device, queue, Arc::new(Errors))
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn water_ocean_reencodes_after_no_bc_upload_rolls_back_first_target() {
        struct LateUpload(RenderTarget, ImageAsset);
        impl RenderPass for LateUpload {
            fn execute(
                &mut self,
                context: &mut RenderPassContext<'_>,
            ) -> Result<(), WgpuRenderError> {
                if context.frame.logical_target() == self.0 {
                    let result = context.sampled_image(&self.1);
                    assert!(
                        matches!(result, Err(WgpuRenderError::TargetsBusy)),
                        "{result:?}"
                    );
                    result?;
                }
                Ok(())
            }
        }
        let mut test = Harness::with_gpu(gpu_without_bc());
        let mut world = World::new();
        world.insert_resource(nara_render_core::gpu::RenderMemoryBudget {
            staging_bytes_per_frame: Some(4 * 1024 * 1024),
            ..Default::default()
        });
        let fft = OceanSpectrumConfig {
            resolution: 64,
            amplitude_scale: 2.5,
            ..Default::default()
        };
        let water = world
            .spawn((
                Water3d {
                    size: Vec2::splat(25.0),
                    wave_model: WaterWaveModel::FftSpectrum(fft),
                    ..Default::default()
                },
                GlobalTransform::IDENTITY,
            ))
            .id();
        test.capture.lock().unwrap().every_target = Some(water);
        let sibling = RenderImagePacket::new(
            RenderImage2d::allocate_handle().unwrap(),
            test.image.extent(),
        )
        .unwrap()
        .with_post_process_mode(PostProcessMode::Disabled);
        // Exceed this test's 4 MiB decoded BC4 budget by four rows.
        let extent = ImageExtent::new(2048, 2052);
        let compressed = ImageAsset::new(
            extent,
            ImageFormat::Bc4,
            ImageColorSpace::Linear,
            vec![0; (extent.pixel_count() / 2) as usize],
        )
        .unwrap();
        test.renderer
            .passes_mut()
            .register_overlay(
                PassId("test.water.late_upload"),
                LateUpload(RenderTarget::Image(test.image.image()), compressed),
            )
            .unwrap();
        let shot = Shot::new(Vec3::new(0.0, 9.0, 25.0), Vec3::ZERO);
        let viewport = test.viewport();
        let mut views = ExtractedViews::default();
        for image in [test.image, sibling] {
            views.push(ExtractedView {
                view_layers: nara_render_core::RenderLayerMask::DEFAULT,
                id: RenderViewId::try_acquire().unwrap(),
                camera_entity: world.spawn(Camera::pbr_3d()).id(),
                target: RenderTarget::Image(image.image()),
                viewport,
                mapping: shot.mapping(viewport).into(),
                order: 0,
                load: ViewLoadOp::Clear(shot.clear),
            });
        }
        let mut frames = RenderFrameBuilder::new(test.generation, 0, &views);
        frames.add_image(test.image);
        frames.add_image(sibling);
        let output = test
            .renderer
            .render_frame(&world, &frames.build().unwrap(), &[])
            .unwrap();
        assert_eq!(output.images.len(), 1);
        assert_eq!(output.images[0].0, sibling);
        let capture = test.take_capture();
        assert_eq!(
            capture.ocean_targets,
            [
                RenderTarget::Image(test.image.image()),
                RenderTarget::Image(sibling.image())
            ]
        );
        let [displacement, normals] = capture.ocean.expect("sibling encoded water");
        assert!(
            displacement.read(&test.gpu)[0]
                .iter()
                .any(|pixel| pixel[1].abs() > 0.02)
        );
        let normal_layer0 = &normals.read(&test.gpu)[0];
        assert!(normal_layer0.iter().all(|pixel| {
            pixel.iter().all(|value| value.is_finite())
                && pixel[2] >= 0.0
                && pixel[2] + 2e-3 >= pixel[0] * pixel[0] + pixel[1] * pixel[1]
                && pixel[3] > -10.0
                && pixel[3] < 10.0
        }));
        assert!(
            normal_layer0.iter().any(|pixel| pixel[2] > 1e-4),
            "re-encoded LEAN normal map must carry non-zero slope energy"
        );
        assert!(
            normal_layer0
                .iter()
                .any(|pixel| (pixel[3] - 1.0).abs() > 0.01),
            "re-encoded LEAN normal map must carry non-trivial lambda_min"
        );
        test.renderer.check_errors().unwrap();
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn water_ocean_culls_finite_surfaces_and_caps_foam_without_dropping_draws() {
        let mut test = Harness::new();
        let mut world = World::new();
        let camera = world.spawn(Camera::pbr_3d()).id();
        let shot = Shot::new(Vec3::new(0.0, 11.0, 20.0), Vec3::ZERO);
        let config = Water3d {
            size: Vec2::splat(4.0),
            subdivisions: 4,
            ..Default::default()
        };
        test.draw(&mut world, camera, shot, 0.0);
        let empty = test.draw(&mut world, camera, shot, 0.0);
        let distant = world
            .spawn((
                Water3d {
                    wave_model: WaterWaveModel::FftSpectrum(OceanSpectrumConfig::default()),
                    ..config
                },
                GlobalTransform::from_transform(Transform::from_xyz(20_000.0, 0.0, 0.0)),
            ))
            .id();
        let culled = test.draw(&mut world, camera, shot, 0.0);
        assert_eq!(empty.rgba, culled.rgba);
        assert_eq!(
            empty.work.created_buffer_calls,
            culled.work.created_buffer_calls
        );
        assert_eq!(
            empty.work.created_texture_calls,
            culled.work.created_texture_calls
        );
        let mut entities = vec![distant];
        for n in 0..17 {
            entities.push(
                world
                    .spawn((
                        config,
                        GlobalTransform::from_transform(Transform::from_xyz(
                            (n % 5) as f32 * 2.5 - 5.0,
                            0.0,
                            (n / 5) as f32 * 2.5 - 3.0,
                        )),
                    ))
                    .id(),
            );
        }
        test.capture.lock().unwrap().check_residency = entities.clone();
        let drawn = test.draw(&mut world, camera, shot, 0.0);
        let capture = test.take_capture();
        assert!(capture.resident_oceans.is_empty());
        assert!(
            capture.resident_foam.is_empty(),
            "idle ponds use the shared zero texture"
        );
        assert!(drawn.changed(&empty, 24) > 1_000);
        // Exercise the layer cap separately with a moving hull spanning all ponds.
        let mut state = WorldInteractorState3d::default();
        let hull = WorldInteractor3d {
            shape: InteractorShape3d::Sphere { radius: 10.0 },
            wake_strength: 1.0,
            velocity_override: Some(Vec3::NEG_Z * 8.0),
            ..Default::default()
        };
        state.extract(
            0.1,
            WorldOriginOffset3d::default(),
            std::iter::once((
                world.spawn_empty().id(),
                &hull,
                &GlobalTransform::from_transform(Transform::from_xyz(0.0, 0.0, -6.0)),
            )),
        );
        world.insert_resource(state);
        test.capture.lock().unwrap().check_residency = entities.clone();
        let drawn = test.draw(&mut world, camera, shot, 0.0);
        let capture = test.take_capture();
        assert_eq!(capture.resident_foam.len(), 16);
        let unadmitted = entities[1..]
            .iter()
            .find(|entity| !capture.resident_foam.contains(entity))
            .copied()
            .unwrap();
        assert!(world.despawn(unadmitted));
        let without_unadmitted = test.draw(&mut world, camera, shot, 0.0);
        assert!(
            drawn.changed(&without_unadmitted, 24) > 20,
            "water without foam history remains visible"
        );
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn parented_water_reprojects_wake_foam_on_rebase_and_rejects_real_parent_motion() {
        let mut test = Harness::new();
        let mut app = app();
        let world = app.world_mut().unwrap();
        world.resource_mut::<FloatingOriginSettings3d>().enabled = false;
        let base = Vec3::X * 50_000.0;
        let anchor = world
            .spawn((FloatingOrigin3d, Transform::from_translation(base)))
            .id();
        let parent = world.spawn(Transform::from_translation(base)).id();
        let node = world.spawn(ChildOf(parent)).id();
        let camera = world.spawn(Camera::pbr_3d()).id();
        let water = world
            .spawn((
                Water3d {
                    infinite_ocean: true,
                    wave_amplitude: 0.0,
                    use_world_wind: false,
                    ..Default::default()
                },
                Transform::from_xyz(0.126, 0.0, 0.0),
                ChildOf(node),
            ))
            .id();
        let boat = world
            .spawn((
                WorldInteractor3d {
                    shape: InteractorShape3d::Capsule {
                        half_height: 0.85,
                        radius: 0.60,
                        axis: Vec3::Z,
                    },
                    wake_strength: 1.4,
                    velocity_override: Some(Vec3::NEG_Z * 8.0),
                    ..Default::default()
                },
                Transform::from_translation(base + Vec3::new(0.0, 0.1, -6.0)),
            ))
            .id();
        let mut shot = Shot::new(base + Vec3::new(3.0, 8.0, 15.0), base + Vec3::NEG_Z * 3.0);
        let sample = |test: &mut Harness, world: &mut World, shot, seconds| {
            test.measure(water);
            test.draw(world, camera, shot, seconds);
            test.take_capture()
                .foam
                .unwrap()
                .read(&test.gpu)
                .pop()
                .unwrap()
        };
        let step = Duration::from_millis(100);
        app.update_with_delta(step).unwrap();
        let world = app.world_mut().unwrap();
        let before_center = world.get::<GlobalTransform>(water).unwrap().translation();
        test.draw(world, camera, shot, 0.0);
        let before = sample(&mut test, world, shot, 0.35);
        assert!(before.iter().filter(|texel| texel[3] > 0.1).count() > 32);

        world.get_mut::<WorldInteractor3d>(boat).unwrap().enabled = false;
        world.resource_mut::<FloatingOriginSettings3d>().enabled = true;
        app.step_fixed(step).unwrap();
        let second_delta = Vec3::NEG_X * 4096.0;
        app.world_mut()
            .unwrap()
            .get_mut::<Transform>(anchor)
            .unwrap()
            .translation = second_delta;
        app.update_with_delta(step).unwrap();
        let world = app.world_mut().unwrap();
        let origin = *world.resource::<WorldOriginOffset3d>();
        assert_eq!(origin.generation, 2);
        let shift = base + second_delta;
        assert_eq!(origin.accumulated_offset, shift.as_dvec3().to_array());
        let after_center = world.get::<GlobalTransform>(water).unwrap().translation();
        assert_ne!(
            origin.local_to_world_f64(after_center),
            before_center.as_dvec3().to_array()
        );
        shot.eye -= shift;
        shot.target -= shift;
        let after = sample(&mut test, world, shot, 0.35);
        assert!(before.iter().zip(&after).all(|(a, b)| {
            (a[0] - b[0]).abs() < 0.002
                && (a[3] - b[3]).abs() < 0.002
                && b[1].abs() <= 8.0
                && b[2].abs() <= 8.0
        }));

        // A two-metre camera pan advances the 128 m footprint by four texels.
        shot.eye.x += 2.0;
        shot.target.x += 2.0;
        let panned = sample(&mut test, world, shot, 0.35);
        for (old, new) in after
            .as_chunks::<256>()
            .0
            .iter()
            .zip(panned.as_chunks::<256>().0.iter())
        {
            assert!(
                old[4..]
                    .iter()
                    .zip(new)
                    .all(|(a, b)| (a[0] - b[0]).abs() < 0.002 && (a[3] - b[3]).abs() < 0.002)
            );
            assert!(
                new[252..]
                    .iter()
                    .all(|texel| texel[0] == 0.0 && texel[3] == 0.0)
            );
        }

        // An edit on the same frame as another rebase still invalidates history.
        let delta = Vec3::X * 4096.0;
        world.get_mut::<Transform>(anchor).unwrap().translation = delta;
        world.get_mut::<Transform>(parent).unwrap().translation.x += 0.5;
        app.update_with_delta(step).unwrap();
        let world = app.world_mut().unwrap();
        assert_eq!(world.resource::<WorldOriginOffset3d>().last_delta, delta);
        shot.eye -= delta;
        shot.target -= delta;
        test.capture.lock().unwrap().check_residency = vec![water];
        test.draw(world, camera, shot, 0.35);
        assert!(
            test.take_capture().resident_foam.is_empty(),
            "motion invalidates the last wake and returns to idle"
        );
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn exempt_water_preserves_paused_wake_texels_across_multiple_rebases() {
        let mut test = Harness::new();
        let mut app = app();
        let world = app.world_mut().unwrap();
        world
            .resource_mut::<FloatingOriginSettings3d>()
            .rebase_threshold = 1.0;
        let mover = world.spawn(FloatingOrigin3d).id();
        let root = world.spawn((OriginExempt, nara_ecs::Disabled)).id();
        let relay = world.spawn(ChildOf(root)).id();
        let camera = world.spawn((Camera::pbr_3d(), ChildOf(relay))).id();
        let water = world
            .spawn((
                Water3d {
                    infinite_ocean: true,
                    wave_amplitude: 0.0,
                    use_world_wind: false,
                    ..Default::default()
                },
                Transform::from_xyz(0.125, 0.0, 0.0),
                ChildOf(relay),
            ))
            .id();
        let boat = world
            .spawn((
                WorldInteractor3d {
                    shape: InteractorShape3d::Capsule {
                        half_height: 0.85,
                        radius: 0.60,
                        axis: Vec3::Z,
                    },
                    wake_strength: 1.4,
                    velocity_override: Some(Vec3::NEG_Z * 8.0),
                    ..Default::default()
                },
                Transform::from_xyz(0.0, 0.1, -6.0),
                ChildOf(relay),
            ))
            .id();
        let shot = Shot::new(Vec3::new(3.0, 8.0, 15.0), Vec3::NEG_Z * 3.0);
        let sample = |test: &mut Harness, world: &mut World, capture: Option<&str>| {
            test.measure(water);
            test.draw(world, camera, shot, 0.35);
            let readback = test.take_capture().foam.unwrap();
            let size = readback.size;
            let wake = readback.read(&test.gpu).pop().unwrap();
            if let Some(name) = capture
                && let Some(directory) = std::env::var_os("NARA_WATER_10C_CAPTURES")
            {
                let rgba: Vec<_> = wake
                    .iter()
                    .flat_map(|texel| {
                        let value = (texel[3] * 255.0).round() as u8;
                        [value, value, value, 255]
                    })
                    .collect();
                let path = std::path::Path::new(&directory).join(format!("{name}.png"));
                write_rgba8_png(path, size.width, size.height, &rgba).unwrap();
            }
            wake
        };
        let step = Duration::from_millis(100);
        app.update_with_delta(step).unwrap();
        let world = app.world_mut().unwrap();
        test.draw(world, camera, shot, 0.0);
        let before = sample(&mut test, world, Some("exempt-water-before"));
        assert!(before.iter().filter(|texel| texel[3] > 0.1).count() > 32);
        world.get_mut::<WorldInteractor3d>(boat).unwrap().enabled = false;
        app.step_fixed(step).unwrap();
        for delta in [Vec3::X * 16.125, Vec3::NEG_Z * 7.5] {
            app.world_mut()
                .unwrap()
                .entity_mut(mover)
                .insert(Transform::from_translation(delta));
            app.update_with_delta(Duration::ZERO).unwrap();
        }
        let world = app.world_mut().unwrap();
        assert_eq!(world.resource::<WorldOriginOffset3d>().generation, 2);
        let after = sample(&mut test, world, Some("exempt-water-after"));
        assert!(before.iter().zip(&after).all(|(old, new)| {
            (old[0] - new[0]).abs() < 0.002
                && (old[3] - new[3]).abs() < 0.002
                && (old[1] - new[1]).abs() < 0.002
                && (old[2] - new[2]).abs() < 0.002
        }));
        let repeated = sample(&mut test, world, None);
        assert!(after.iter().zip(&repeated).all(|(old, new)| {
            (old[0] - new[0]).abs() < 0.002 && (old[3] - new[3]).abs() < 0.002
        }));
        world.get_mut::<Transform>(water).unwrap().translation.x += 0.5;
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world_mut().unwrap();
        test.capture.lock().unwrap().check_residency = vec![water];
        test.draw(world, camera, shot, 0.35);
        assert!(test.take_capture().resident_foam.is_empty());
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn ocean_residency_obeys_first_frame_overrides_and_live_shrink() {
        use nara_render_core::gpu::{RenderBudgetPreset::*, RenderMemoryBudget};
        let mut test = Harness::new();
        let mut world = World::new();
        let camera = world.spawn(Camera::pbr_3d()).id();
        let shot = Shot::new(Vec3::new(0.0, 11.0, 20.0), Vec3::ZERO);
        let waters = [-4.0, 4.0].map(|x| {
            world
                .spawn((
                    Water3d {
                        size: Vec2::splat(8.0),
                        wave_model: WaterWaveModel::FftSpectrum(OceanSpectrumConfig {
                            resolution: 256,
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    GlobalTransform::from_transform(Transform::from_xyz(x, 0.0, 0.0)),
                ))
                .id()
        });
        // Each three-cascade map costs just over 12 MiB.
        for (preset, cap, expected) in [
            (Desktop, Some(0), 0),
            (Desktop, None, 2),
            (CompactTbdr, None, 1),
            (BalancedUma, None, 2),
            (Desktop, Some(12 << 20), 0),
            (CompactTbdr, Some(32 << 20), 2),
        ] {
            let mut budget = RenderMemoryBudget::for_preset(preset);
            if cap.is_some() {
                budget.ocean_budget_bytes = cap;
            }
            world.insert_resource(budget);
            test.capture.lock().unwrap().check_residency = waters.to_vec();
            test.draw(&mut world, camera, shot, 0.0);
            let resident = test.take_capture().resident_oceans;
            if expected == 1 {
                assert_eq!(resident, [*waters.iter().max().unwrap()]);
            }
            assert_eq!(resident.len(), expected, "{preset:?} {cap:?}");
        }
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn three_cascades_displace_and_evolve_without_steady_allocations() {
        let mut test = Harness::new();
        let mut world = World::new();
        let camera = world.spawn(Camera::pbr_3d()).id();
        sun(&mut world, Vec3::new(5.0, 9.0, -8.0), 1.4);
        let wind = WorldWind3d {
            speed: 0.0,
            ..Default::default()
        };
        let wind_entity = world.spawn(wind).id();
        let water = world
            .spawn((
                Water3d {
                    size: Vec2::splat(24.0),
                    subdivisions: 128,
                    wave_model: WaterWaveModel::FftSpectrum(OceanSpectrumConfig {
                        resolution: 64,
                        wind_speed: 4.0,
                        amplitude_scale: 2.3,
                        ..Default::default()
                    }),
                    use_world_wind: true,
                    ..Default::default()
                },
                GlobalTransform::IDENTITY,
            ))
            .id();
        let shot = Shot::new(Vec3::new(0.0, 9.0, 25.0), Vec3::ZERO);
        test.measure(water);
        let calm = test.draw(&mut world, camera, shot, 0.0);
        let [calm_displacement, _] = test.take_capture().ocean.unwrap();
        assert!(
            calm_displacement
                .read(&test.gpu)
                .iter()
                .flatten()
                .all(|texel| texel[1] == 0.0)
        );

        world.get_mut::<WorldWind3d>(wind_entity).unwrap().speed = 14.0;
        test.measure(water);
        let windy = test.draw(&mut world, camera, shot, 0.0);
        let [displacement, normal] = test.take_capture().ocean.unwrap();
        let energy = displacement
            .read(&test.gpu)
            .into_iter()
            .map(|layer| {
                assert!(layer.iter().flatten().all(|value| value.is_finite()));
                let sum: f32 = layer.iter().map(|texel| texel[1].powi(2)).sum();
                sum / layer.len() as f32
            })
            .collect::<Vec<_>>();
        for layer in normal.read(&test.gpu) {
            assert!(layer.iter().all(|texel| {
                texel.iter().all(|value| value.is_finite())
                    && texel[2] >= 0.0
                    && texel[2] + 2e-3 >= texel[0] * texel[0] + texel[1] * texel[1]
            }));
            assert!(
                layer
                    .iter()
                    .any(|texel| texel[0].abs() > 0.01 && (texel[3] - 1.0).abs() > 0.01)
            );
        }
        eprintln!("cascade height variances {energy:?}");
        assert!(energy[0] > 0.003 && energy[1] > 1e-5 && energy[2] > 1e-7);
        assert!(energy.windows(2).all(|pair| pair[0] > pair[1]));
        assert!(windy.changed(&calm, 18) > 1_000);
        let warm = test.draw(&mut world, camera, shot, 0.15);
        for index in 1..=8 {
            let frame = test.draw(&mut world, camera, shot, 0.15 + index as f32 * 0.16);
            frame.assert_no_allocations();
            assert!(frame.changed(&warm, 14) > 500, "time sample {index}");
            if index == 8 {
                frame.save("jonswap-cascades");
            }
        }
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn clipmap_covers_oblique_horizon_and_reanchors_without_seams() {
        let mut test = Harness::new();
        let mut world = World::new();
        let camera = world
            .spawn((
                Camera {
                    pipeline: nara_render_data::CameraPipeline::Pbr3d(
                        nara_render_data::Pbr3dCameraConfig {
                            msaa: MsaaSamples::X4,
                            ..Default::default()
                        },
                    ),

                    ..Camera::pbr_3d()
                },
                Fog3d {
                    mode: FogMode3d::Linear {
                        start: 180.0,
                        end: 3500.0,
                    },
                    color: SKY,
                    ..Default::default()
                },
            ))
            .id();
        let eye = Vec3::new(319.45, 14.5, -680.73);
        let shot = Shot::new(eye, eye + Vec3::new(0.9, -0.06, -1.0));
        let water = Water3d {
            infinite_ocean: true,
            wave_model: WaterWaveModel::FftSpectrum(OceanSpectrumConfig::default()),
            ..Default::default()
        };
        sun(&mut world, Vec3::new(-12.0, 8.0, -22.0), 1.1);
        let sky = test.draw(&mut world, camera, shot, 0.0);
        world.spawn((water, GlobalTransform::IDENTITY));
        for offset in [
            Vec3::ZERO,
            Vec3::new(0.62, 0.0, -0.45),
            Vec3::new(1.1, 0.0, 0.38),
        ] {
            let shot = Shot {
                eye: shot.eye + offset,
                target: shot.target + offset,
                ..shot
            };
            let frame = test.draw(&mut world, camera, shot, 1.1);
            let clip_to_world = shot
                .mapping(test.viewport())
                .world_to_clip_matrix()
                .inverse();
            let mut far_water = 0;
            for row in 0..HEIGHT {
                for column in 0..WIDTH {
                    let ndc = Vec3::new(
                        2.0 * (column as f32 + 0.5) / WIDTH as f32 - 1.0,
                        1.0 - 2.0 * (row as f32 + 0.5) / HEIGHT as f32,
                        1.0,
                    );
                    let ray = (clip_to_world.project_point3(ndc) - shot.eye).normalize();
                    let distance = -shot.eye.y / ray.y;
                    let index = ((row * WIDTH + column) * 4) as usize;
                    let delta = rgb_delta(&frame.rgba[index..], &sky.rgba[index..]);
                    if (30.0..2500.0).contains(&distance) {
                        assert!(
                            delta > 4,
                            "hole at {column},{row} ({distance:.1} m) with offset {offset:?}"
                        );
                        far_water += usize::from(distance > 700.0);
                    }
                }
            }
            assert!(far_water > WIDTH as usize * 2);
            if offset == Vec3::ZERO {
                frame.save("infinite-ocean-horizon");
            }
        }
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn crest_history_accumulates_decays_and_resets_on_camera_cut() {
        let mut test = Harness::new();
        let mut world = World::new();
        let camera = world.spawn(Camera::pbr_3d()).id();
        let spectrum = OceanSpectrumConfig {
            resolution: 64,
            amplitude_scale: 3.0,
            foam_threshold: 0.65,
            ..Default::default()
        };
        let water = world
            .spawn((
                Water3d {
                    wave_speed: 0.0,
                    wave_model: WaterWaveModel::FftSpectrum(spectrum),
                    foam_decay_rate: 1.0,
                    ..Default::default()
                },
                GlobalTransform::IDENTITY,
            ))
            .id();
        let shot = Shot::new(Vec3::new(0.0, 7.0, 17.0), Vec3::ZERO);
        let sample = |test: &mut Harness, world: &mut World, time: f32| {
            test.measure(water);
            let frame = test.draw(world, camera, shot, time);
            let pixels = test
                .take_capture()
                .foam
                .unwrap()
                .read(&test.gpu)
                .pop()
                .unwrap();
            assert!(pixels.iter().all(|texel| {
                texel.iter().all(|value| value.is_finite())
                    && texel[1].abs() <= 8.0
                    && texel[2].abs() <= 8.0
            }));
            let cap_mean = pixels.iter().map(|texel| texel[0]).sum::<f32>() / pixels.len() as f32;
            let air_mean = pixels.iter().map(|texel| texel[3]).sum::<f32>() / pixels.len() as f32;
            (cap_mean, air_mean, frame)
        };
        let (initial, initial_air, _) = sample(&mut test, &mut world, 0.0);
        let (early, early_air, _) = sample(&mut test, &mut world, 0.18);
        let (built, built_air, following) = sample(&mut test, &mut world, 0.62);
        assert_eq!(initial, 0.0);
        assert_eq!(initial_air, 0.0);
        assert!(
            early > 0.01 && built > early && built_air > early_air * 1.8,
            "foam cap=({initial}, {early}, {built}) air=({initial_air}, {early_air}, {built_air})"
        );
        following.save("crest-foam-accumulated");
        world.get_mut::<Water3d>(water).unwrap().wave_model =
            WaterWaveModel::FftSpectrum(OceanSpectrumConfig {
                wind_speed: 0.0,
                ..spectrum
            });
        let mut prev_cap = built;
        let mut prev_air = built_air;
        for (time, step) in [(0.82_f32, 0.20_f32), (1.12, 0.30), (1.52, 0.40)] {
            let (cap, air, frame) = sample(&mut test, &mut world, time);
            let cap_ratio = cap / prev_cap;
            let air_ratio = air / prev_air;
            assert!(
                (cap_ratio - (-3.36 * step).exp()).abs() < 0.004,
                "fast cap ratio {cap_ratio} vs {} over {step}",
                (-3.36 * step).exp()
            );
            assert!(
                (air_ratio - (-0.49 * step).exp()).abs() < 0.004,
                "slow submerged_air ratio {air_ratio} vs {} over {step}",
                (-0.49 * step).exp()
            );
            assert!(
                air_ratio > cap_ratio * 1.3,
                "submerged_air must outlast fresh_cap: air_ratio={air_ratio} cap_ratio={cap_ratio}"
            );
            prev_cap = cap;
            prev_air = air;
            if time == 1.52 {
                frame.save("crest-foam-decaying");
            }
        }
        assert!(prev_air > 0.01 && prev_air > prev_cap * 3.0);
        world.entity_mut(camera).insert(CameraCut3d::default());
        let (reset_cap, reset_air, _) = sample(&mut test, &mut world, 1.52);
        assert_eq!(reset_cap, 0.0);
        assert_eq!(reset_air, 0.0);
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn crest_transmission_and_contact_ripples_have_separate_visual_signals() {
        let mut test = Harness::new();
        let mut world = World::new();
        // Hold caustics still while measuring the independent contact foam animation.
        world.insert_resource(nara_world_3d::WaterPhase3d::default());
        let camera = world.spawn(Camera::pbr_3d()).id();
        let shot = Shot::new(Vec3::new(0.0, 3.5, 15.0), Vec3::ZERO);
        let light = sun(&mut world, Vec3::new(0.0, 6.0, -24.0), 1.5);
        let water = world
            .spawn((
                Water3d {
                    size: Vec2::splat(30.0),
                    subdivisions: 96,
                    wave_amplitude: 0.42,
                    wave_speed: 0.0,
                    foam_depth: 0.0,
                    subsurface_color: Color::BLACK,
                    ..Default::default()
                },
                GlobalTransform::IDENTITY,
            ))
            .id();
        let opaque = test.draw(&mut world, camera, shot, 0.0);
        world.get_mut::<Water3d>(water).unwrap().subsurface_color =
            Water3d::default().subsurface_color;
        let backlit = test.draw(&mut world, camera, shot, 0.0);
        let green_crests = backlit
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .zip(opaque.rgba.as_chunks::<4>().0.iter())
            .filter(|(lit, base)| {
                lit[1] > base[1].saturating_add(22) && lit[0].abs_diff(base[0]) < 16
            })
            .count();
        assert!(green_crests > 300, "{green_crests} emerald crest pixels");
        backlit.save("backlit-emerald-crests");
        world.despawn(light);
        sun(&mut world, Vec3::new(0.0, 6.0, 24.0), 1.5);
        let facing = test.draw(&mut world, camera, shot, 0.0);
        world.get_mut::<Water3d>(water).unwrap().subsurface_color = Color::BLACK;
        let facing_control = test.draw(&mut world, camera, shot, 0.0);
        assert!(facing.changed(&facing_control, 12) < green_crests / 5);

        let beach = Transform {
            translation: Vec3::new(0.0, -0.22, -3.0),
            rotation: Quat::from_rotation_x(0.18),
            ..Default::default()
        };
        let sand = Material3dAsset::new(Material3dDescriptor {
            base_color: Color::rgb(0.50, 0.38, 0.20),
            shading_model: ShadingModel3d::Unlit,
            ..Default::default()
        })
        .unwrap();
        world.spawn((
            Mesh3d::from_mesh(geometry::cuboid(Vec3::new(25.0, 0.4, 29.0)).unwrap()),
            StandardMaterial::from_asset(Arc::new(sand)),
            GlobalTransform::from_transform(beach),
        ));
        {
            let mut water = world.get_mut::<Water3d>(water).unwrap();
            water.wave_amplitude = 0.0;
            water.foam_depth = 0.56;
        }
        let contact = test.draw(&mut world, camera, shot, 0.0);
        let rolled = test.draw(&mut world, camera, shot, 0.48);
        let animated = rolled.changed(&contact, 16);
        assert!(animated > 140, "{animated} animated contact pixels");
        rolled.save("tropical-shoreline-ripples");
        world.get_mut::<Water3d>(water).unwrap().foam_depth = 0.0;
        let no_ripples = test.draw(&mut world, camera, shot, 0.48);
        let same = test.draw(&mut world, camera, shot, 1.14);
        assert_eq!(no_ripples.rgba, same.rgba);
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn moving_hull_creates_a_kelvin_wake_and_launches_gpu_spray() {
        let mut test = Harness::new();
        let mut app = app();
        let world = app.world_mut().unwrap();
        let camera = world.spawn(Camera::pbr_3d()).id();
        // Foam visibility depends on incident light just like the rest of the water surface.
        sun(world, Vec3::new(-4.0, 12.0, 8.0), 2.8);
        let water_settings = Water3d {
            wave_amplitude: 0.0,
            foam_depth: 0.0,
            subdivisions: 96,
            size: Vec2::splat(40.0),
            ..Default::default()
        };
        let water = world.spawn(water_settings).id();
        let boat = world
            .spawn((
                WorldInteractor3d {
                    shape: InteractorShape3d::Capsule {
                        half_height: 0.85,
                        radius: 0.60,
                        axis: Vec3::Z,
                    },
                    wake_strength: 1.4,
                    velocity_override: Some(Vec3::ZERO),
                    ..Default::default()
                },
                Transform::from_xyz(0.0, 0.1, -6.0),
            ))
            .id();
        let shot = Shot::new(Vec3::new(3.0, 8.0, 15.0), Vec3::new(0.0, 0.0, -3.0));
        let step = Duration::from_millis(100);
        app.update_with_delta(step).unwrap();
        let stationary = test.draw(app.world_mut().unwrap(), camera, shot, 0.0);
        app.world_mut()
            .unwrap()
            .get_mut::<WorldInteractor3d>(boat)
            .unwrap()
            .velocity_override = Some(Vec3::NEG_Z * 8.0);
        app.update_with_delta(step).unwrap();
        test.measure(water);
        let moving = test.draw(app.world_mut().unwrap(), camera, shot, 0.35);
        let foam = test
            .take_capture()
            .foam
            .unwrap()
            .read(&test.gpu)
            .pop()
            .unwrap();
        assert!(foam.iter().filter(|texel| texel[0] > 0.15).count() > 120);
        assert!(foam.iter().filter(|texel| texel[3] > 0.15).count() > 120);
        assert!(moving.changed(&stationary, 20) > 500);
        moving.save("kelvin-boat-wake");

        let world = app.world_mut().unwrap();
        let mut spray = water_settings.default_spray_emitter();
        assert_eq!(spray.spawn_rate, 0.0);
        let wind = WorldWind3d {
            speed: 12.0,
            direction: Vec2::X,
            ..Default::default()
        };
        let emitter_pose = Transform::from_xyz(0.0, 0.0, -5.0);
        let anchor = GlobalTransform::from_transform(emitter_pose);
        water_settings.sync_spray_emitter(
            &anchor,
            &wind,
            world.resource::<WorldInteractorState3d>(),
            &mut spray,
        );
        assert!(spray.spawn_rate > 100.0 && spray.initial_velocity.x > 1.0);
        assert!(
            matches!(spray.spawn_shape, GpuParticleSpawnShape3d::Box { half_extents } if half_extents.y > 0.0)
        );
        let emitter = world.spawn((spray, emitter_pose)).id();
        app.update_with_delta(step).unwrap();
        // Step two frames so the GPU compute pass integrates the virtual-time-driven spray upward
        // above the water depth plane before comparing against the no-spray frame.
        let _ = test.draw(app.world_mut().unwrap(), camera, shot, 0.35);
        app.update_with_delta(step).unwrap();
        let with_spray = test.draw(app.world_mut().unwrap(), camera, shot, 0.45);
        app.world_mut().unwrap().despawn(emitter);
        let no_spray = test.draw(app.world_mut().unwrap(), camera, shot, 0.45);
        assert!(with_spray.changed(&no_spray, 9) > 12);
        with_spray.save("gpu-spray-over-wake");
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn lean_ocean_normal_mips_conserve_slope_variance_and_swell_runs_without_wind() {
        let mut test = Harness::new();
        let mut world = World::new();
        let camera = world.spawn(Camera::pbr_3d()).id();
        sun(&mut world, Vec3::new(8.0, 12.0, -10.0), 1.8);
        let water = world
            .spawn((
                Water3d {
                    size: Vec2::splat(32.0),
                    subdivisions: 64,
                    use_world_wind: false,
                    wave_model: WaterWaveModel::FftSpectrum(OceanSpectrumConfig {
                        resolution: 64,
                        wind_speed: 14.0,
                        amplitude_scale: 1.8,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                GlobalTransform::IDENTITY,
            ))
            .id();
        let shot = Shot::new(Vec3::new(0.0, 10.0, 24.0), Vec3::ZERO);
        test.measure(water);
        let frame = test.draw(&mut world, camera, shot, 1.25);
        frame.save("water1b-lean-ocean");
        let capture = test.take_capture();
        assert_eq!(capture.normal_mip_count, 7);
        assert_eq!(capture.normal_mips.len(), 7);
        let mips: Vec<Vec<Vec<[f32; 4]>>> = capture
            .normal_mips
            .into_iter()
            .map(|rb| rb.read(&test.gpu))
            .collect();
        for cascade in 0..3 {
            let mip0 = &mips[0][cascade];
            let mip3 = &mips[3][cascade];
            let top = &mips[6][cascade];
            assert_eq!(top.len(), 1);
            let stats = |layer: &[[f32; 4]]| {
                let n = layer.len() as f64;
                let mean_s2: f64 = layer.iter().map(|t| f64::from(t[2])).sum::<f64>() / n;
                let mean_resolved: f64 = layer
                    .iter()
                    .map(|t| f64::from(t[0] * t[0] + t[1] * t[1]))
                    .sum::<f64>()
                    / n;
                let mean_var: f64 = layer
                    .iter()
                    .map(|t| f64::from((t[2] - (t[0] * t[0] + t[1] * t[1])).max(0.0)))
                    .sum::<f64>()
                    / n;
                for t in layer {
                    assert!(t.iter().all(|v| v.is_finite()));
                    assert!(
                        t[2] + 3e-3 >= t[0] * t[0] + t[1] * t[1],
                        "LEAN Jensen violation cascade={cascade}: {t:?}"
                    );
                }
                (mean_s2, mean_resolved, mean_var)
            };
            let (s2_0, res_0, var_0) = stats(mip0);
            let (s2_3, res_3, var_3) = stats(mip3);
            let (s2_top, res_top, var_top) = stats(top);
            eprintln!(
                "LEAN cascade {cascade}: mip0(s2={s2_0:.4}, var={var_0:.4}) mip3(s2={s2_3:.4}, var={var_3:.4}) top(s2={s2_top:.4}, var={var_top:.4})"
            );
            assert!(s2_0 > 1e-4, "cascade {cascade} has no slope energy");
            assert!(
                (s2_3 - s2_0).abs() <= s2_0 * 0.02 + 1e-3,
                "LEAN second moment not conserved at mip 3: {s2_0} vs {s2_3}"
            );
            assert!(
                (s2_top - s2_0).abs() <= s2_0 * 0.03 + 1e-3,
                "LEAN second moment not conserved at top mip: {s2_0} vs {s2_top}"
            );
            assert!(
                var_3 > var_0 + 1e-5 && res_3 < res_0,
                "coarser mip must transfer resolved slope into LEAN variance"
            );
            assert!(var_top >= var_3 * 0.95 && res_top < res_0 * 0.25);
        }

        // Crossing swell produces Cascade 0 waves even when wind_speed == 0.
        world.get_mut::<Water3d>(water).unwrap().wave_model =
            WaterWaveModel::FftSpectrum(OceanSpectrumConfig {
                resolution: 64,
                wind_speed: 0.0,
                swell_strength: 1.0,
                swell_wavelength: 32.0,
                ..Default::default()
            });
        test.measure(water);
        let swell_frame = test.draw(&mut world, camera, shot, 1.25);
        swell_frame.save("water1b-crossing-swell-only");
        let [disp, _] = test.take_capture().ocean.unwrap();
        let layers = disp.read(&test.gpu);
        let rms = |layer: &[[f32; 4]]| {
            (layer.iter().map(|t| t[1] * t[1]).sum::<f32>() / layer.len() as f32).sqrt()
        };
        assert!(
            rms(&layers[0]) > 0.05 && rms(&layers[1]) == 0.0 && rms(&layers[2]) == 0.0,
            "crossing swell RMS {:?}",
            [rms(&layers[0]), rms(&layers[1]), rms(&layers[2])]
        );
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn vertex_wave_self_shadow_darkens_troughs_and_transmits_backlit_crests() {
        let mut test = Harness::new();
        let mut world = World::new();
        let camera = world.spawn(Camera::pbr_3d()).id();
        // Low grazing backlight sun so tall waves cast strong shadows across troughs and glow at crests.
        sun(&mut world, Vec3::new(0.0, 5.2, -26.0), 2.8);
        let spectrum = OceanSpectrumConfig {
            resolution: 128,
            patch_size: 48.0,
            wind_speed: 16.0,
            wind_direction: Vec2::new(0.0, 1.0),
            choppiness: 1.35,
            amplitude_scale: 2.2,
            foam_strength: 0.0,
            ..Default::default()
        };
        let water = world
            .spawn((
                Water3d {
                    size: Vec2::splat(48.0),
                    subdivisions: 128,
                    use_world_wind: false,
                    wave_model: WaterWaveModel::FftSpectrum(spectrum),
                    wave_self_shadow: false,
                    roughness: 0.14,
                    foam_depth: 0.0,
                    ..Default::default()
                },
                GlobalTransform::IDENTITY,
            ))
            .id();
        let shot = Shot::new(Vec3::new(0.0, 4.5, 22.0), Vec3::new(0.0, 0.0, -4.0));
        let unshadowed = test.draw(&mut world, camera, shot, 2.4);
        unshadowed.save("water1b-self-shadow-off");
        world.get_mut::<Water3d>(water).unwrap().wave_self_shadow = true;
        let shadowed = test.draw(&mut world, camera, shot, 2.4);
        shadowed.save("water1b-self-shadow-on");

        // Compare lower water rows (avoiding top sky rows).
        let start = ((HEIGHT / 3) * WIDTH * 4) as usize;
        let luma = |px: &[u8]| {
            0.2126 * f32::from(px[0]) + 0.7152 * f32::from(px[1]) + 0.0722 * f32::from(px[2])
        };
        let mut darker = 0usize;
        let mut sum_off = 0.0_f64;
        let mut sum_on = 0.0_f64;
        for (a, b) in unshadowed.rgba[start..]
            .as_chunks::<4>()
            .0
            .iter()
            .zip(shadowed.rgba[start..].as_chunks::<4>().0.iter())
        {
            let la = luma(a);
            let lb = luma(b);
            sum_off += f64::from(la);
            sum_on += f64::from(lb);
            if lb + 6.0 < la {
                darker += 1;
            }
        }
        eprintln!(
            "Self-shadow: darker_px={darker}, mean_luma off={:.2} on={:.2}",
            sum_off / ((HEIGHT - HEIGHT / 3) * WIDTH) as f64,
            sum_on / ((HEIGHT - HEIGHT / 3) * WIDTH) as f64,
        );
        assert!(
            darker > 250 && sum_on < sum_off,
            "vertex self-shadow must darken shadowed troughs: darker={darker} sum_on={sum_on} sum_off={sum_off}"
        );

        // Verify backlit emerald crest translucency remains active with wave_self_shadow enabled.
        world.get_mut::<Water3d>(water).unwrap().subsurface_color = Color::BLACK;
        let no_sss = test.draw(&mut world, camera, shot, 2.4);
        let emerald = shadowed.rgba[start..]
            .as_chunks::<4>()
            .0
            .iter()
            .zip(no_sss.rgba[start..].as_chunks::<4>().0.iter())
            .filter(|(lit, base)| lit[1] > base[1].saturating_add(10) && lit[1] > lit[0])
            .count();
        assert!(
            emerald > 100,
            "Beer-Lambert backlit crests must glow emerald even with self-shadow enabled: {emerald}"
        );
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn pure_swell_preserves_hermitian_symmetry_and_zero_horizontal_displacement_across_time() {
        let mut test = Harness::new();
        let mut world = World::new();
        let camera = world.spawn(Camera::pbr_3d()).id();
        let spectrum = OceanSpectrumConfig {
            resolution: 64,
            wind_speed: 0.0,
            swell_strength: 1.0,
            swell_wavelength: 32.0,
            choppiness: 0.0,
            ..Default::default()
        };
        let water_cfg = Water3d {
            size: Vec2::splat(32.0),
            use_world_wind: false,
            wave_model: WaterWaveModel::FftSpectrum(spectrum),
            ..Default::default()
        };
        let water = world.spawn((water_cfg, GlobalTransform::IDENTITY)).id();
        let shot = Shot::new(Vec3::new(0.0, 10.0, 22.0), Vec3::ZERO);
        for t in [0.0_f32, 1.25, 3.7] {
            test.measure(water);
            test.draw(&mut world, camera, shot, t);
            let [disp, _] = test.take_capture().ocean.unwrap();
            let layer0 = &disp.read(&test.gpu)[0];
            let max_horiz = layer0
                .iter()
                .map(|px| px[0].abs().max(px[2].abs()))
                .fold(0.0_f32, f32::max);
            assert!(
                max_horiz < 1e-4,
                "t={t}: Hermitian asymmetry leaked horizontal displacement {max_horiz} at choppiness=0"
            );
            let gpu_origin_y = layer0[0][1];
            let cpu_origin_y = water_cfg.sample_surface(Vec2::ZERO, t).height;
            assert!(
                (gpu_origin_y - cpu_origin_y).abs() < 0.02,
                "t={t}: GPU origin height {gpu_origin_y} diverged from CPU {cpu_origin_y}"
            );
        }
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn foam_strength_zero_vessel_entry_exit_and_model_switches_keep_wakes_independent() {
        let mut test = Harness::new();
        let mut app = app();
        let world = app.world_mut().unwrap();
        let camera = world.spawn(Camera::pbr_3d()).id();
        sun(world, Vec3::new(-4.0, 12.0, 8.0), 2.2);
        let stormy_no_foam = OceanSpectrumConfig {
            resolution: 64,
            wind_speed: 14.0,
            amplitude_scale: 2.5,
            foam_threshold: 0.65,
            foam_strength: 0.0,
            ..Default::default()
        };
        let water = world
            .spawn((
                Water3d {
                    size: Vec2::splat(64.0),
                    use_world_wind: false,
                    wave_speed: 0.0,
                    wave_model: WaterWaveModel::FftSpectrum(stormy_no_foam),
                    ..Default::default()
                },
                Transform::IDENTITY,
            ))
            .id();
        let boat = world
            .spawn((
                WorldInteractor3d {
                    shape: InteractorShape3d::Capsule {
                        half_height: 0.85,
                        radius: 0.60,
                        axis: Vec3::Z,
                    },
                    wake_strength: 1.4,
                    velocity_override: Some(Vec3::NEG_Z * 8.0),
                    enabled: false,
                    ..Default::default()
                },
                Transform::from_xyz(0.0, 0.1, -6.0),
            ))
            .id();
        let shot = Shot::new(Vec3::new(3.0, 8.0, 15.0), Vec3::NEG_Z * 3.0);
        let step = Duration::from_millis(100);
        let read_foam = |test: &mut Harness, world: &mut World, t: f32| {
            test.measure(water);
            let frame = test.draw(world, camera, shot, t);
            let texels = test
                .take_capture()
                .foam
                .unwrap()
                .read(&test.gpu)
                .pop()
                .unwrap();
            (texels, frame)
        };

        // Part A: foam_strength=0 writes zero crest foam even on stormy FFT waves.
        app.update_with_delta(step).unwrap();
        let (no_boat, _) = read_foam(&mut test, app.world_mut().unwrap(), 0.2);
        assert!(
            no_boat.iter().all(|px| px[0] == 0.0 && px[3] == 0.0),
            "foam_strength=0 must write zero crest foam"
        );

        // Boat enters: wake appears near boat, far corner stays zero (no disabled crests pop in).
        app.world_mut()
            .unwrap()
            .get_mut::<WorldInteractor3d>(boat)
            .unwrap()
            .enabled = true;
        app.update_with_delta(step).unwrap();
        let (with_boat, _) = read_foam(&mut test, app.world_mut().unwrap(), 0.45);
        assert!(with_boat.iter().filter(|px| px[3] > 0.15).count() > 80);
        assert_eq!(with_boat[0][0], 0.0);
        assert_eq!(with_boat[0][3], 0.0);

        // Boat exits: interactor_count drops to 0, wake must persist & decay smoothly without popping out.
        app.world_mut()
            .unwrap()
            .get_mut::<WorldInteractor3d>(boat)
            .unwrap()
            .enabled = false;
        app.update_with_delta(step).unwrap();
        let (after_exit, _) = read_foam(&mut test, app.world_mut().unwrap(), 0.65);
        assert!(
            after_exit.iter().filter(|px| px[3] > 0.10).count() > 60,
            "wake disappeared when last interactor exited"
        );
        assert_eq!(after_exit[0][0], 0.0);
        assert_eq!(after_exit[0][3], 0.0);

        // Part B: Switch FFT(no crests) -> Gerstner while wake is decaying: wake persists.
        app.world_mut()
            .unwrap()
            .get_mut::<Water3d>(water)
            .unwrap()
            .wave_model = WaterWaveModel::Gerstner;
        app.update_with_delta(step).unwrap();
        let (on_gerstner, _) = read_foam(&mut test, app.world_mut().unwrap(), 0.80);
        assert!(
            on_gerstner.iter().filter(|px| px[3] > 0.08).count() > 50,
            "decaying wake dropped on FFT(no crests) -> Gerstner switch"
        );

        // Switch Gerstner -> FFT while wake is still decaying and boat is still gone: wake persists.
        app.world_mut()
            .unwrap()
            .get_mut::<Water3d>(water)
            .unwrap()
            .wave_model = WaterWaveModel::FftSpectrum(stormy_no_foam);
        app.update_with_delta(step).unwrap();
        let (back_to_fft, _) = read_foam(&mut test, app.world_mut().unwrap(), 0.95);
        assert!(
            back_to_fft.iter().filter(|px| px[3] > 0.06).count() > 40,
            "decaying wake dropped on Gerstner -> FFT switch"
        );

        // Switch from FFT with strong crests (foam_strength=0.9) -> Gerstner via budget fallback:
        // stale FFT crests must not leak into Gerstner far from the boat.
        let stormy_with_foam = OceanSpectrumConfig {
            foam_strength: 0.9,
            ..stormy_no_foam
        };
        app.world_mut()
            .unwrap()
            .get_mut::<Water3d>(water)
            .unwrap()
            .wave_model = WaterWaveModel::FftSpectrum(stormy_with_foam);
        app.update_with_delta(step).unwrap();
        let (with_crests, _) = read_foam(&mut test, app.world_mut().unwrap(), 1.25);
        assert!(with_crests.iter().filter(|px| px[0] > 0.1).count() > 1_000);
        app.world_mut()
            .unwrap()
            .insert_resource(nara_render_core::gpu::RenderMemoryBudget {
                ocean_budget_bytes: Some(0),
                ..Default::default()
            });
        app.update_with_delta(step).unwrap();
        let (budget_fallback, _) = read_foam(&mut test, app.world_mut().unwrap(), 1.40);
        assert!(
            budget_fallback
                .iter()
                .all(|px| px[0] == 0.0 && px[3] == 0.0),
            "stale FFT crests leaked after budget fallback to Gerstner"
        );
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn paused_camera_pan_keeps_infinite_ocean_foam_rings_anchored() {
        let mut test = Harness::new();
        let mut app = app();
        let world = app.world_mut().unwrap();
        let camera = world.spawn(Camera::pbr_3d()).id();
        sun(world, Vec3::new(2.0, 20.0, 4.0), 2.5);
        world.spawn((
            Water3d {
                infinite_ocean: true,
                use_world_wind: false,
                wave_amplitude: 0.0,
                wave_speed: 0.0,
                foam_depth: 0.0,
                ssr_strength: 0.0,
                ..Default::default()
            },
            Transform::IDENTITY,
        ));
        world.spawn((
            WorldInteractor3d {
                shape: InteractorShape3d::Capsule {
                    half_height: 1.5,
                    radius: 1.2,
                    axis: Vec3::Z,
                },
                wake_strength: 2.0,
                velocity_override: Some(Vec3::NEG_Z * 10.0),
                ..Default::default()
            },
            Transform::from_xyz(0.0, 0.1, -4.0),
        ));
        let step = Duration::from_millis(100);
        app.update_with_delta(step).unwrap();
        // Orthographic overhead camera: 12 m vertical span over 216 px => 18 px/m.
        // Panning +1.0 m in X shifts fixed world points exactly -18 px in screen X.
        let ortho = CameraProjection::Orthographic {
            zoom: 1.0,
            height: 12.0,
            near: 0.1,
            far: 40.0,
        };
        let make_shot = |x: f32| Shot {
            eye: Vec3::new(x, 12.0, 2.0),
            target: Vec3::new(x, 0.0, 0.0),
            projection: ortho,
            clear: SKY,
        };
        let world = app.world_mut().unwrap();
        // Build foam history at t=0.4s, then pause (delta=0 at same timestamp t=0.4s).
        let _ = test.draw(world, camera, make_shot(0.0), 0.0);
        let before = test.draw(world, camera, make_shot(0.0), 0.4);
        let panned = test.draw(world, camera, make_shot(1.0), 0.4);
        let shift_px = 18usize;
        let mut foam_pixels = 0usize;
        let mut max_delta = 0u16;
        for y in 20..(HEIGHT as usize - 20) {
            for x in (shift_px + 20)..(WIDTH as usize - 20) {
                let a_idx = (y * WIDTH as usize + x) * 4;
                let b_idx = (y * WIDTH as usize + (x - shift_px)) * 4;
                let a = &before.rgba[a_idx..a_idx + 4];
                let b = &panned.rgba[b_idx..b_idx + 4];
                // Sample pixels inside the bright foam wake region.
                if a[1] > 120 {
                    foam_pixels += 1;
                    max_delta = max_delta.max(rgb_delta(a, b));
                }
            }
        }
        assert!(
            foam_pixels > 400 && max_delta <= 9,
            "foam_air_rings slid across paused camera pan: foam_pixels={foam_pixels} max_delta={max_delta}"
        );
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn calm_fft_ocean_loses_zero_light_under_low_sun_self_shadow() {
        let mut test = Harness::new();
        let mut world = World::new();
        let camera = world.spawn(Camera::pbr_3d()).id();
        let elev = 5.0_f32.to_radians();
        sun(
            &mut world,
            Vec3::new(0.0, elev.sin() * 40.0, -elev.cos() * 40.0),
            3.0,
        );
        let calm_spec = OceanSpectrumConfig {
            resolution: 64,
            wind_speed: 0.0,
            swell_strength: 0.0,
            ..Default::default()
        };
        let water = world
            .spawn((
                Water3d {
                    size: Vec2::splat(32.0),
                    subdivisions: 64,
                    use_world_wind: false,
                    wave_model: WaterWaveModel::FftSpectrum(calm_spec),
                    wave_self_shadow: false,
                    foam_depth: 0.0,
                    ..Default::default()
                },
                GlobalTransform::IDENTITY,
            ))
            .id();
        let shot = Shot::new(Vec3::new(0.0, 5.0, 18.0), Vec3::ZERO);
        let off = test.draw(&mut world, camera, shot, 0.5);
        world.get_mut::<Water3d>(water).unwrap().wave_self_shadow = true;
        let on = test.draw(&mut world, camera, shot, 0.5);
        assert_eq!(
            off.rgba, on.rgba,
            "calm zero-displacement FFT ocean must lose 0% direct light under wave_self_shadow"
        );

        // Also exercise the active 14-step shader march on near-flat waves (1e-4 amplitude)
        // to prove one-sided occlusion never steals light when sample_h <= ray_h.
        let near_flat = OceanSpectrumConfig {
            resolution: 64,
            wind_speed: 1.0,
            amplitude_scale: 1e-4,
            ..Default::default()
        };
        {
            let mut w = world.get_mut::<Water3d>(water).unwrap();
            w.wave_model = WaterWaveModel::FftSpectrum(near_flat);
            w.wave_self_shadow = false;
        }
        let flat_off = test.draw(&mut world, camera, shot, 0.5);
        world.get_mut::<Water3d>(water).unwrap().wave_self_shadow = true;
        let flat_on = test.draw(&mut world, camera, shot, 0.5);
        assert_eq!(
            flat_off.changed(&flat_on, 2),
            0,
            "one-sided self-shadow must not darken near-flat waves at 5 deg sun"
        );
    }
}
