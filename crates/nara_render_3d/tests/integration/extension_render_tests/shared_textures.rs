use nara_render_core::gpu::GpuAllocationId;
use std::sync::Mutex;

use nara_render_3d::{
    DirectionalLight, IrradianceProbe3d, Material3dOptions, PointLight, ProjectedLightMask,
    ShaderMaterial3d,
};
use nara_render_core::gpu::PooledTextureDescriptor;
use nara_render_data::RenderLayers;
use nara_scene::WorldWind3d;

use super::*;

#[test]
#[ignore = "requires a native WGPU adapter"]
fn cloud_shadow_shared_texture_attenuates_only_its_light_and_reaches_consumer() {
    let gpu = request_gpu();
    let image = image_target(64, 64).with_post_process_mode(PostProcessMode::Disabled);
    let readback = ImageReadback::new(&gpu, image.extent());
    let mut world = scene_world();
    // The view's default sun is the first directional light in entity order.
    let mut lights = [world.spawn_empty().id(), world.spawn_empty().id()];
    lights.sort_unstable_by_key(|light| light.to_bits());
    let [sun, moon] = lights;
    world.entity_mut(sun).insert((
        DirectionalLight {
            color: Color::rgb(1.0, 0.0, 0.0),
            intensity: 2.0,
            ..Default::default()
        },
        Transform::default(),
    ));
    let moon_rotation = Quat::from_rotation_y(0.5);
    world.entity_mut(moon).insert((
        DirectionalLight {
            color: Color::rgb(0.0, 0.0, 1.0),
            intensity: 1.5,
            ..Default::default()
        },
        Transform {
            rotation: moon_rotation,
            ..Default::default()
        },
    ));
    spawn_quad(
        &mut world,
        Vec2::splat(1.1),
        Vec3::NEG_Z * 3.0,
        StandardMaterial::default(),
    );
    let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
    let packet = single_target(image, [full_view(image, camera, Mat4::IDENTITY)]);
    propagate_scene(&mut world);
    let state = Arc::new(Mutex::new(None));
    let mut pass = Gpu3dPass::default();
    // The consumer registers first, so the shared preparation must sort by dependency.
    pass.register_feature(Consumer {
        state: state.clone(),
        pipeline: None,
        group: None,
    });
    pass.register_feature(Producer {
        state,
        pipeline: None,
        light_direction: Vec3::ZERO,
    });
    let mut baseline = renderer(&gpu, Gpu3dPass::default());
    let input = RenderInput::capture(&world, packet.clone());
    let (output, _) = baseline.render_to_image(&world, &input).unwrap();
    let clear = readback.read(&gpu, &output);
    common::capture_pixels(
        "cloud-shadow-clear",
        MsaaSamples::Off,
        image.extent(),
        &clear,
    );
    baseline.check_errors().unwrap();
    let mut renderer = renderer(&gpu, pass);
    for frame in 0..5 {
        let (output, report) = renderer.render_to_image(&world, &input).unwrap();
        let pixels = readback.read(&gpu, &output);
        let at = |pixels: &[[u8; 4]], x| raster_pixel(pixels, image.extent(), x, 32);
        let left = at(&pixels, 15);
        let right = at(&pixels, 48);
        let clear_left = at(&clear, 15);
        let clear_right = at(&clear, 48);
        assert!(clear_left[0] > 80, "unlit receiver: {clear_left:?}");
        assert!(clear_left[2] > 80, "unlit moon channel: {clear_left:?}");
        assert!(
            left[0].saturating_add(40) < clear_left[0],
            "cloud shadow: {left:?} vs {clear_left:?}"
        );
        assert_eq!(left[2], clear_left[2], "moon was shadowed: {left:?}");
        assert_eq!(right, clear_right, "sunlit half changed");
        assert_eq!(raster_pixel(&pixels, image.extent(), 15, 2), [0, 0, 0, 255]);
        assert_eq!(
            raster_pixel(&pixels, image.extent(), 48, 2),
            [255, 255, 255, 255]
        );
        if frame >= 2 {
            assert_allocation_free(&report);
        }
        if frame == 0 {
            common::capture_pixels(
                "cloud-shadow-sun",
                MsaaSamples::Off,
                image.extent(),
                &pixels,
            );
        }
        renderer.check_errors().unwrap();
    }

    let mut pass = Gpu3dPass::default();
    pass.register_feature(Producer {
        state: Arc::default(),
        pipeline: None,
        light_direction: moon_rotation * Vec3::NEG_Z,
    });
    let mut explicit = self::renderer(&gpu, pass);
    let (output, _) = explicit.render_to_image(&world, &input).unwrap();
    let pixels = readback.read(&gpu, &output);
    common::capture_pixels(
        "cloud-shadow-moon",
        MsaaSamples::Off,
        image.extent(),
        &pixels,
    );
    let clear_left = raster_pixel(&clear, image.extent(), 15, 32);
    let left = raster_pixel(&pixels, image.extent(), 15, 32);
    assert_eq!(left[0], clear_left[0], "sun was shadowed: {left:?}");
    assert!(
        left[2].saturating_add(40) < clear_left[2],
        "moon was lit: {left:?}"
    );
    explicit.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn full_material_samples_wind_and_cloud_with_or_without_a_cloud_producer() {
    let gpu = GpuContext::request_with_requirements(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
        nara_render_core::gpu::GpuDeviceRequirements {
            contract: nara_render_settings::GpuShaderContract::PortableWebGpu,
            required_limits: wgpu::Limits::default(),
            ..Default::default()
        },
    )
    .unwrap();
    let limits = gpu.device().limits();
    assert_eq!(limits.max_sampled_textures_per_shader_stage, 16);
    assert_eq!(limits.max_samplers_per_shader_stage, 16);
    assert_eq!(limits.max_storage_buffers_per_shader_stage, 8);

    let image = image_target(64, 64).with_post_process_mode(PostProcessMode::Disabled);
    let readback = ImageReadback::new(&gpu, image.extent());
    let mut world = scene_world();
    world.spawn(WorldWind3d::default());
    let mesh = spawn_quad(
        &mut world,
        Vec2::splat(1.1),
        Vec3::NEG_Z * 3.0,
        StandardMaterial::default(),
    );
    let material = ShaderMaterial3d::from_wgsl_with_options(
        r"
        fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
            let wind = textureSampleLevel(world_wind_noise, world_wind_sampler, input.wind_uv, 0.0).r;
            let offset = vec3f(0.0, (wind - 0.5) * 0.2, 0.0);
            return VertexDisplacement(offset, input.world_normal, input.world_tangent);
        }
        fn lighting_custom(input: LightingCustomInput) -> vec3f {
            let coverage = textureSample(cloud_shadow_map, ibl_sampler, vec2f(0.25, 0.5)).r;
            return vec3f(coverage, 0.25, 0.0);
        }
        ",
        Material3dOptions {
            vertex_bounds_padding: 0.1,
            ..Default::default()
        },
    )
    .unwrap();
    world.entity_mut(mesh).insert(material);
    let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
    propagate_scene(&mut world);
    let packet = single_target(image, [full_view(image, camera, Mat4::IDENTITY)]);
    let input = RenderInput::capture(&world, packet);
    for cloud in [false, true] {
        let mut pass = Gpu3dPass::default();
        if cloud {
            pass.register_feature(Producer {
                state: Arc::default(),
                pipeline: None,
                light_direction: Vec3::ZERO,
            });
        }
        let mut renderer = renderer(&gpu, pass);
        let (output, _) = renderer.render_to_image(&world, &input).unwrap();
        let pixels = readback.read(&gpu, &output);
        renderer.check_errors().unwrap();
        assert_srgb(
            raster_pixel(&pixels, image.extent(), 32, 32),
            Vec3::new(if cloud { 0.0 } else { 1.0 }, 0.25, 0.0),
            2,
        );
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn late_features_read_their_views_lighting_without_stock_meshes() {
    let gpu = request_gpu();
    let image = image_target(64, 32).with_post_process_mode(PostProcessMode::Disabled);
    let readback = ImageReadback::new(&gpu, image.extent());
    let mut world = scene_world();
    let mut pass = Gpu3dPass::default();
    let views = [
        (RenderFeature3dStage::BeforeTransparent, Vec3::X),
        (RenderFeature3dStage::AfterTransparent, Vec3::Y),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, (stage, channel))| {
        let layers = RenderLayers::layer(index as u8);
        world.spawn((
            DirectionalLight {
                color: Color::rgb(channel.x, channel.y, channel.z),
                intensity: 0.5,
                ..Default::default()
            },
            layers,
        ));
        world.spawn((PointLight::default(), layers));
        let camera = world
            .spawn((
                HdrSettings::linear(),
                Camera::pbr_3d().with_render_layers(layers),
            ))
            .id();
        let viewport = ViewportRect::new(index as u32 * 32, 0, 32, 32).unwrap();
        let view = ExtractedView::from_camera(
            RenderViewId::try_acquire().unwrap(),
            camera,
            world.get::<Camera>(camera).unwrap().render_layers.mask(),
            RenderTarget::Image(image.image()),
            viewport,
            ORTHOGRAPHIC.view_mapping(Mat4::IDENTITY, viewport).unwrap(),
            index as i32,
            (index == 0).then_some(Color::BLACK),
        );
        pass.register_feature(LightingProbe {
            stage,
            view: view.id,
            pipeline: None,
        });
        view
    })
    .collect::<Vec<_>>();
    world.spawn((
        IrradianceProbe3d::default(),
        Transform::from_translation(Vec3::NEG_Z * 2.0),
        RenderLayers::layer(0).union(RenderLayers::layer(1)),
    ));
    propagate_scene(&mut world);
    let input = RenderInput::capture(&world, single_target(image, views));
    let mut renderer = renderer(&gpu, pass);
    let (output, _) = renderer.render_to_image(&world, &input).unwrap();
    let pixels = readback.read(&gpu, &output);
    common::capture_pixels(
        "scene-lighting-late-features",
        MsaaSamples::Off,
        image.extent(),
        &pixels,
    );
    for (x, radiance) in [(16, Vec3::X * 0.5), (48, Vec3::Y * 0.5)] {
        assert_srgb(
            raster_pixel(&pixels, image.extent(), x, 16),
            radiance + Vec3::Z * 0.25,
            2,
        );
    }
    renderer.check_errors().unwrap();
}

struct LightingProbe {
    stage: nara_render_3d::RenderFeature3dStage,
    view: RenderViewId,
    pipeline: Option<wgpu::RenderPipeline>,
}

const CLOUD_LIGHT_MASK: nara_render_core::gpu::GraphResourceKey =
    nara_render_core::gpu::GraphResourceKey::new("test", "light_mask");

impl RenderFeature3d for LightingProbe {
    fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
        nara_render_3d::FeatureDescriptor {
            flags: nara_render_3d::FeatureFlags::SCENE_LIGHTING,
            ..nara_render_3d::FeatureDescriptor::new(self.stage)
        }
    }

    fn is_active_for_view(&self, view: &ExtractedView) -> bool {
        view.id == self.view
    }

    fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        self.pipeline.get_or_insert_with(|| {
            let device = gpu.device();
            let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: None,
                bind_group_layouts: &[Some(gpu.scene_lighting_layout().unwrap())],
                immediate_size: 0,
            });
            let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: None,
                source: wgpu::ShaderSource::Wgsl(LIGHTING_PROBE_SHADER.into()),
            });
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: None,
                layout: Some(&layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some("fs"),
                    compilation_options: Default::default(),
                    targets: &[Some(view.color_format.into())],
                }),
                primitive: Default::default(),
                depth_stencil: Some(wgpu::DepthStencilState {
                    format: view.depth_format,
                    depth_write_enabled: Some(false),
                    depth_compare: Some(wgpu::CompareFunction::Always),
                    stencil: Default::default(),
                    bias: Default::default(),
                }),
                multisample: Default::default(),
                multiview_mask: None,
                cache: None,
            })
        });
        Ok(())
    }

    fn draw(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        pass.set_pipeline(self.pipeline.as_ref().unwrap());
        pass.set_bind_group(0, view.scene_lighting_group.unwrap(), &[]);
        pass.draw(0..3, 0..1);
        Ok(())
    }
}

const LIGHTING_PROBE_SHADER: &str = r"
@group(0) @binding(1) var<storage, read> lights: array<vec4f>;
@group(0) @binding(13) var<storage, read> clusters: array<u32>;
@group(0) @binding(16) var<storage, read> probes: array<u32>;
@vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
    return vec4f(vec2f(f32((i << 1u) & 2u), f32(i & 2u)) * 2.0 - 1.0, 1.0, 1.0);
}
@fragment fn fs() -> @location(0) vec4f {
    // The first light's radiance follows its position and direction. The third probe header
    // word is the count of irradiance probes. An empty cluster list has a one-word buffer.
    let blue = select(0.0, 0.25, arrayLength(&clusters) > 1 && probes[2] == 1u);
    return vec4f(lights[2].rgb + vec3f(0.0, 0.0, blue), 1.0);
}
";

type Residency = Arc<Mutex<Option<GpuAllocationId>>>;

struct Producer {
    state: Residency,
    pipeline: Option<wgpu::RenderPipeline>,
    light_direction: Vec3,
}

impl RenderFeature3d for Producer {
    fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
        nara_render_3d::FeatureDescriptor {
            shared_writes: &[nara_render_3d::FeatureTextureWrite {
                key: CLOUD_LIGHT_MASK,
                hook: nara_render_3d::FeatureHook::Compute,
            }],
            ..nara_render_3d::FeatureDescriptor::new(
                nara_render_3d::RenderFeature3dStage::AfterOpaque,
            )
        }
    }

    fn texture_descriptor(
        &self,
        _: &ExtractedView,
        _: nara_render_core::gpu::GraphResourceKey,
    ) -> Option<PooledTextureDescriptor> {
        Some(PooledTextureDescriptor::target(
            Extent2d::new(64, 64).unwrap(),
            wgpu::TextureFormat::Rgba8Unorm,
        ))
    }

    fn publish_view_metadata(
        &self,
        _: &ExtractedView,
        metadata: &mut nara_render_3d::ViewMetadata,
    ) {
        metadata.insert(ProjectedLightMask {
            texture: CLOUD_LIGHT_MASK,
            origin_xz: Vec2::new(-1.0, -4.0),
            inv_extent: 0.5,
            strength: 1.0,
            light_direction: self.light_direction,
        });
    }

    fn compute(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let (texture, residency) = board.write(CLOUD_LIGHT_MASK)?;
        assert_eq!(board.write(CLOUD_LIGHT_MASK)?.1, residency);
        assert!(residency.is_live());
        let pipeline = self.pipeline.get_or_insert_with(|| {
            pipeline(
                gpu.device(),
                SHADER,
                wgpu::TextureFormat::Rgba8Unorm,
                1,
                None,
                &[],
            )
        });
        let mut pass = self.state.lock().unwrap();
        if let Some(previous) = &*pass {
            assert_eq!(*previous, residency);
        }
        *pass = Some(residency);
        let mut render = begin_color_pass(
            gpu.encoder(),
            texture,
            "test.cloud_shadow",
            wgpu::LoadOp::Clear(wgpu::Color::WHITE),
        );
        render.set_pipeline(pipeline);
        render.draw(0..3, 0..1);
        Ok(())
    }

    fn draw(
        &mut self,
        _: &mut wgpu::RenderPass<'_>,
        _board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        Ok(())
    }
}

struct Consumer {
    state: Residency,
    pipeline: Option<wgpu::RenderPipeline>,
    group: Option<wgpu::BindGroup>,
}

impl RenderFeature3d for Consumer {
    fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
        nara_render_3d::FeatureDescriptor {
            shared_reads: &[
                nara_render_3d::FeatureTextureRead {
                    key: CLOUD_LIGHT_MASK,
                    hook: nara_render_3d::FeatureHook::Compute,
                    optional: false,
                },
                nara_render_3d::FeatureTextureRead {
                    key: CLOUD_LIGHT_MASK,
                    hook: nara_render_3d::FeatureHook::Prepare,
                    optional: false,
                },
                nara_render_3d::FeatureTextureRead {
                    key: CLOUD_LIGHT_MASK,
                    hook: nara_render_3d::FeatureHook::Draw,
                    optional: false,
                },
            ],
            ..nara_render_3d::FeatureDescriptor::new(
                nara_render_3d::RenderFeature3dStage::AfterOpaque,
            )
        }
    }

    fn compute(
        &mut self,
        _gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.check_allocation(board);
        Ok(())
    }

    fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        self.check_allocation(board);
        let device = gpu.device();
        let (map, _) = board.read(CLOUD_LIGHT_MASK).unwrap();
        let pipeline = self.pipeline.get_or_insert_with(|| {
            pipeline(
                device,
                CONSUMER_SHADER,
                view.color_format,
                view.sample_count,
                Some(view.depth_format),
                &[],
            )
        });
        self.group = Some(device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("test.cloud_consumer"),
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(map),
            }],
        }));
        Ok(())
    }

    fn draw(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.check_allocation(board);
        pass.set_scissor_rect(0, 0, 64, 4);
        pass.set_pipeline(self.pipeline.as_ref().unwrap());
        pass.set_bind_group(0, self.group.as_ref().unwrap(), &[]);
        pass.draw(0..3, 0..1);
        Ok(())
    }
}

impl Consumer {
    fn check_allocation(&self, board: &nara_render_3d::ViewBlackboard<'_, '_>) {
        let (_, allocation) = board.read(CLOUD_LIGHT_MASK).unwrap();
        assert_eq!(Some(allocation), *self.state.lock().unwrap());
        assert!(allocation.is_live());
    }
}

const SHADER: &str = r"
@vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
    return vec4f(vec2f(f32((i << 1u) & 2u), f32(i & 2u)) * 2.0 - 1.0, 0.0, 1.0);
}
@fragment fn fs(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
    return vec4f(vec3f(select(0.0, 1.0, pixel.x >= 32.0)), 1.0);
}
";

const CONSUMER_SHADER: &str = r"
@group(0) @binding(0) var map: texture_2d<f32>;
@vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
    return vec4f(vec2f(f32((i << 1u) & 2u), f32(i & 2u)) * 2.0 - 1.0, 1.0, 1.0);
}
@fragment fn fs(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
    return textureLoad(map, vec2i(pixel.xy), 0);
}
";
