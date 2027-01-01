use super::*;
use nara_render_core::{
    gpu::{
        GraphPass, PostProcessPass, PostProcessStage, RenderPassContext, RenderPassRegistry,
        WgpuRenderError, begin_color_pass,
    },
    graph::PassId,
};
use nara_render_host::OffscreenRunner;
use std::time::Duration;

pub const WIDTH: u32 = 256;
pub const HEIGHT: u32 = 256;
pub struct Scene {
    pub runner: OffscreenRunner,
    pub sprite: Entity,
    pub camera: Entity,
    probe: Option<wgpu::Buffer>,
    pub samples: [f32; 4],
}
struct Probe(wgpu::Buffer);
impl PostProcessPass for Probe {
    fn render_domain(&self) -> Option<nara_render_core::gpu::RenderDomain> {
        Some(nara_render_core::gpu::RenderDomain::Display)
    }

    fn required_view_transients(&self) -> &[&'static str] {
        &[
            Render3dShared::NORMAL_LABEL,
            Render3dShared::VELOCITY_LABEL,
            Render3dShared::REACTIVE_MASK_LABEL,
            Render3dShared::DEPTH_LABEL,
        ]
    }
    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        graph: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        for (i, format) in [
            wgpu::TextureFormat::Rgba16Float,
            wgpu::TextureFormat::Rgba16Float,
            wgpu::TextureFormat::R8Unorm,
        ]
        .into_iter()
        .enumerate()
        {
            let texture = graph.read(i + 1)?.texture.unwrap();
            assert_eq!(texture.format(), format);
            assert_eq!(texture.sample_count(), 1);
            let mut src = texture.as_image_copy();
            src.origin = wgpu::Origin3d {
                x: WIDTH / 2,
                y: HEIGHT / 2,
                z: 0,
            };
            context.encoder.copy_texture_to_buffer(
                src,
                wgpu::TexelCopyBufferInfo {
                    buffer: &self.0,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: i as u64 * 256,
                        ..Default::default()
                    },
                },
                wgpu::Extent3d {
                    width: 1,
                    height: 1,
                    depth_or_array_layers: 1,
                },
            );
        }
        let depth = graph.read(4)?.texture.unwrap();
        assert_eq!(depth.format(), wgpu::TextureFormat::Depth32Float);
        context.encoder.copy_texture_to_buffer(
            depth.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &self.0,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 768,
                    bytes_per_row: Some(WIDTH * 4),
                    rows_per_image: None,
                },
            },
            depth.size(),
        );
        drop(begin_color_pass(
            context.encoder,
            context.target.view,
            "sprite surface probe",
            wgpu::LoadOp::Clear(wgpu::Color::BLACK),
        ));
        Ok(())
    }
}
fn half(bytes: &[u8]) -> f32 {
    let bits = u16::from_le_bytes([bytes[0], bytes[1]]);
    let mantissa = f32::from(bits & 1023);
    let exp = i32::from((bits >> 10) & 31);
    let value = match exp {
        0 => mantissa * 2f32.powi(-24),
        31 => f32::NAN,
        _ => (1. + mantissa / 1024.) * 2f32.powi(exp - 15),
    };
    if bits & 32768 == 0 { value } else { -value }
}
pub fn image(size: u32, pixels: Vec<u8>) -> ImageAsset {
    ImageAsset::new(
        ImageExtent::new(size, size),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        pixels,
    )
    .unwrap()
}
pub fn white() -> Sprite3d {
    Sprite3d::new(image(1, vec![255; 4]))
        .with_pivot(Vec2::ZERO)
        .with_facing_mode(Sprite3dFacingMode::Fixed)
}
fn character() -> Sprite3d {
    // A little hooded scout with a copper lantern and a feathered cap.
    let rows = [
        "................",
        "...........rr...",
        "..........rr....",
        "......gggr......",
        ".....gggggg.....",
        "....gggggggg....",
        "....geeeeeeg....",
        "....gebeekeg....",
        "....geeeeeeg....",
        ".....rrrrrr..y..",
        "....tgggggt.oyy.",
        "....tgggggt.ooo.",
        "....eccccce..o..",
        ".....ggggg......",
        ".....bb.bb......",
        "................",
    ];
    let mut pixels = Vec::new();
    let mut normals = Vec::new();
    for row in rows {
        for (x, c) in row.bytes().enumerate() {
            let color = match c {
                b'g' => [12, 118, 87, 255],
                b'r' => [235, 43, 9, 255],
                b'e' => [255, 161, 86, 255],
                b't' => [13, 54, 56, 255],
                b'c' => [91, 44, 12, 255],
                b'y' => [255, 241, 86, 255],
                b'o' => [225, 88, 6, 255],
                b'b' | b'k' => [7, 8, 18, 255],
                _ => [0; 4],
            };
            pixels.extend(color);
            normals.extend([64 + x as u8 * 8, 150, 245, 255]);
        }
    }
    Sprite3d::new(image(16, pixels))
        .with_normal_map(image(16, normals))
        .with_size(Vec2::splat(2.5))
        .with_pivot(Vec2::new(0., -0.4375))
        .with_outline(Color::rgba(0.012, 0.006, 0.03, 1.), 1.)
        .with_flash_white(0.035)
        .with_normal_bend(0.35)
        .with_wrap_diffuse(0.38)
        .with_rim(LinearRgb::new(1., 0.46, 0.12), 0.35)
}
impl Scene {
    pub fn new(samples: MsaaSamples, probe: bool, ground: bool) -> Self {
        Self::with_projection(samples, probe, ground, None)
    }
    pub fn with_projection(
        samples: MsaaSamples,
        probe: bool,
        ground: bool,
        projection: Option<nara_core::Mat4>,
    ) -> Self {
        let mut app = App::new();
        app.add_plugins((
            AssetPlugin,
            SpatialPlugin,
            RenderPlugin::default(),
            Render3dCorePlugin,
            Sprite3dSimulationPlugin,
            Sprite3dRenderPlugin,
            nara_post_process_3d::PostProcess3dPlugin,
        ))
        .unwrap();
        if let Some(projection) = projection {
            use nara_ecs::{IntoScheduleConfigs, ResMut};
            use nara_render_core::{
                ViewDimension, ViewMapping3d,
                view::{AdditionalViews, RenderExtractSet},
            };
            // CameraProjection rejects negative near distances. Supply a custom
            // reverse-Z mapping at the same point as other view producers.
            let override_view = move |mut views: ResMut<AdditionalViews>| {
                let kind = ViewDimension::ThreeD;
                let mut view = views.views(kind).unwrap()[0];
                let eye = view.mapping_3d().unwrap().camera_world_position().unwrap();
                view.mapping =
                    ViewMapping3d::from_camera(nara_core::Mat4::from_translation(eye), projection)
                        .unwrap()
                        .into();
                views
                    .capture(kind, |out| {
                        out.push(view);
                        Ok::<_, ()>(())
                    })
                    .unwrap();
            };
            app.add_systems(
                nara_app::CoreStage::Extract,
                override_view
                    .after(nara_render_3d::PbrViewSet::ExtractViews)
                    .in_set(RenderExtractSet::AdditionalViews),
            )
            .unwrap();
        }
        let gpu = OffscreenRunner::request_gpu(
            Some(if cfg!(target_os = "macos") {
                wgpu::Backends::METAL
            } else {
                wgpu::Backends::VULKAN
            }),
            None,
        )
        .unwrap();
        let info = gpu.adapter().get_info();
        eprintln!("{:?} adapter {}", info.backend, info.name);
        let probe = probe.then(|| {
            gpu.device().create_buffer(&wgpu::BufferDescriptor {
                label: Some("surface readback"),
                size: 768 + u64::from(WIDTH * HEIGHT * 4),
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        });
        let mut builder = OffscreenRunner::builder(
            gpu,
            app,
            Extent2d::new(WIDTH, HEIGHT).unwrap(),
            Default::default(),
        )
        .unwrap();
        let target = RenderTarget::Image(builder.primary_image().image());
        let world = builder.app_mut().world_mut().unwrap();
        world.insert_resource(ShadowConfig3d {
            shadow_distance: 16.,
            cascade_resolution: 512,
            local_shadow_budget: 12,
            local_shadow_resolution: 256,
            softness: 0.,
            ..Default::default()
        });
        let pose = if ground {
            Transform::from_xyz(0., 4., 6.).looking_at(Vec3::Y, Vec3::Y)
        } else {
            Transform::from_xyz(0., 0., 6.)
        };
        let camera = world
            .spawn((
                Camera {
                    target,
                    pipeline: nara_render_data::CameraPipeline::Pbr3d(
                        nara_render_data::Pbr3dCameraConfig {
                            msaa: samples,
                            ..Default::default()
                        },
                    ),
                    projection: CameraProjection::Orthographic {
                        zoom: 1.,
                        height: 4.,
                        near: 0.1,
                        far: 24.,
                    },
                    ..Camera::pbr_3d()
                }
                .with_clear_color(Color::rgba(0.03, 0.05, 0.11, 1.)),
                pose,
            ))
            .id();
        if let Some(buffer) = &probe {
            world
                .entity_mut(camera)
                .insert(MotionVectors3d { enabled: true });
            if samples == MsaaSamples::Off {
                world.entity_mut(camera).insert(TaaSettings::default());
            }
            world
                .non_send_mut::<RenderPassRegistry>()
                .register_post_process(
                    PassId("test.sprite3d"),
                    PostProcessStage::AfterToneMapping,
                    Probe(buffer.clone()),
                )
                .unwrap();
        }
        world.spawn(AmbientLight {
            intensity: 0.25,
            ..Default::default()
        });
        if ground {
            world.spawn((
                Mesh3d::from_mesh(geometry::plane(Vec2::splat(12.)).unwrap()),
                StandardMaterial::default(),
                Transform::IDENTITY,
            ));
        }
        let sprite = world
            .spawn((
                if ground {
                    character()
                } else {
                    white().with_size(Vec2::splat(2.))
                },
                Transform::IDENTITY,
            ))
            .id();
        Self {
            runner: builder.start().unwrap(),
            sprite,
            camera,
            probe,
            samples: [0.; 4],
        }
    }
    pub fn probe_raster_depth(&mut self) {
        self.runner
            .renderer_mut()
            .passes_mut()
            .view_pass_mut::<nara_render_3d::Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
            .unwrap()
            .register_feature(SampleDepth(self.probe.clone().unwrap()));
    }
    pub fn change(&mut self, f: impl FnOnce(&mut World)) {
        let result = self
            .runner
            .runtime_mut()
            .with_driver_scope(|scope| scope.with_world_mut(f))
            .unwrap();
        assert!(result.post_operation_fault.is_none());
    }
    pub fn frame(&mut self) -> RenderFrameOutput {
        let device = self.runner.renderer().context().device().clone();
        nara_render_core::gpu::validate_custom_pipeline(&device, || {
            self.runner.step(Duration::from_secs_f64(1. / 60.))
        })
        .unwrap()
        .unwrap()
    }
    pub fn render(&mut self, name: &str) -> Vec<u8> {
        let frame = self.frame();
        if let Some(dir) = std::env::var_os("NARA_VISUAL_OUT_DIR") {
            std::fs::create_dir_all(&dir).unwrap();
            self.runner
                .write_primary_png(
                    &frame,
                    std::path::PathBuf::from(dir).join(format!("{name}.png")),
                )
                .unwrap();
        }
        self.runner.readback_primary(&frame).unwrap()
    }
    pub fn surfaces(&mut self) -> ([f32; 4], Vec2, u8) {
        let (normal, motion, mask, _) = self.surface_sample();
        (normal, Vec2::new(motion[0], motion[1]), mask)
    }
    pub fn surface_sample(&mut self) -> ([f32; 4], [f32; 4], u8, f32) {
        self.frame();
        let buffer = self.probe.as_ref().unwrap();
        let slice = buffer.slice(..);
        let (send, receive) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |r| send.send(r).unwrap());
        self.runner
            .renderer()
            .context()
            .device()
            .poll(wgpu::PollType::wait_indefinitely())
            .unwrap();
        receive
            .recv_timeout(Duration::from_secs(20))
            .unwrap()
            .unwrap();
        let bytes = slice.get_mapped_range().unwrap();
        let normal = std::array::from_fn(|i| half(&bytes[i * 2..]));
        let velocity = std::array::from_fn(|i| half(&bytes[256 + 2 * i..]));
        let offset = 768 + 4 * ((HEIGHT / 2) * WIDTH + WIDTH / 2) as usize;
        let depth = f32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap());
        let mask = bytes[512];
        self.samples = std::array::from_fn(|i| {
            f32::from_le_bytes(bytes[528 + i * 4..532 + i * 4].try_into().unwrap())
        });
        drop(bytes);
        buffer.unmap();
        (normal, velocity, mask, depth)
    }
}

/// Opaque steel helmet, gold visor, plume, shield and sword, with a transparent margin.
pub fn knight() -> Sprite3d {
    let rows = [
        "....................",
        "....................",
        "..........rrr.......",
        ".........rr..r......",
        ".......ssssss.......",
        "......swwwwsss......",
        "......sssssdds......",
        "......dyyyyyyd..w...",
        "......ssssssss..w...",
        ".......dssssd...w...",
        "....rrrsswwssr..w...",
        "...yyyyysswsss..w...",
        "...yrwrysssssddyyy..",
        "...ywwwyddyddd..d...",
        "...yrwrysssssr......",
        "....yrydd..ddr......",
        ".....ysss..sss......",
        "....................",
        "....................",
        "....................",
    ];
    let pixels = rows
        .iter()
        .flat_map(|row| row.bytes())
        .flat_map(|c| match c {
            b's' => [85, 125, 167, 255],
            b'w' => [191, 231, 255, 255],
            b'd' => [12, 22, 41, 255],
            b'y' => [255, 164, 31, 255],
            b'r' => [200, 25, 13, 255],
            _ => [0; 4],
        })
        .collect();
    Sprite3d::new(image(20, pixels))
        .with_size(Vec2::splat(2.5))
        .with_pivot(Vec2::ZERO)
        .with_facing_mode(Sprite3dFacingMode::Fixed)
}

// Read the four raster depths before resolve into unused padding of the probe.
struct SampleDepth(wgpu::Buffer);
impl nara_render_3d::RenderFeature3d for SampleDepth {
    fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
        nara_render_3d::FeatureDescriptor {
            flags: nara_render_3d::FeatureFlags::WRITE_SURFACE_VELOCITY,
            ..nara_render_3d::FeatureDescriptor::new(
                nara_render_3d::RenderFeature3dStage::AfterOpaque,
            )
        }
    }
    fn prepare_surface_output(
        &mut self,
        _: nara_render_3d::FeatureSurfaceOutputs,
        gpu: &mut nara_render_3d::RenderFeature3dPrepare<'_, '_>,
        view: &nara_render_3d::RenderFeature3dView<'_>,
    ) -> Result<(), WgpuRenderError> {
        if view.sample_count != 4 {
            return Ok(());
        }
        let device = gpu.device();
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("E12 sample depths"),
            source: wgpu::ShaderSource::Wgsl(
                r"
            @group(0) @binding(0) var depth: texture_depth_multisampled_2d;
            @group(0) @binding(1) var<storage,read_write> result: array<f32,4>;
            @compute @workgroup_size(4)
            fn probe(@builtin(local_invocation_index) i:u32) {
                result[i]=textureLoad(depth,vec2i(128,128),i32(i));
            }"
                .into(),
            ),
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("E12 depth"),
            layout: None,
            module: &module,
            entry_point: Some("probe"),
            compilation_options: Default::default(),
            cache: None,
        });
        let result = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: 16,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let group = nara_render_core::gpu::bind_group(
            device,
            "E12 depth",
            &pipeline.get_bind_group_layout(0),
            &[
                nara_render_core::gpu::texture_binding(0, view.raster_depth.unwrap()),
                nara_render_core::gpu::binding(1, result.as_entire_binding()),
            ],
        );
        {
            let mut pass = gpu.begin_compute_pass(&Default::default());
            pass.set_pipeline(&pipeline);
            pass.set_bind_group(0, &group, &[]);
            pass.dispatch_workgroups(1, 1, 1);
        }
        gpu.encoder()
            .copy_buffer_to_buffer(&result, 0, &self.0, 528, 16);
        Ok(())
    }
}
