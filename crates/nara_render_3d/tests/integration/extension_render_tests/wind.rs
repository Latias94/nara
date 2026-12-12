use nara_render_3d::{WorldWind3d, WorldWindState3d};
use nara_render_core::gpu::GpuAllocationId;

use super::*;

#[test]
#[ignore = "requires a native WGPU adapter"]
fn custom_vertex_displacement_samples_periodic_world_wind() {
    use nara_render_3d::{Material3d, Material3dOptions, MaterialLayoutTier};

    let gpu = request_gpu();
    let image = image_target(256, 128).with_post_process_mode(PostProcessMode::Disabled);
    let extent = image.extent();
    let readback = ImageReadback::new(&gpu, extent);
    let mut world = scene_world();
    world.insert_resource(WorldWindState3d(WorldWind3d {
        noise_scale: 2.0,
        ..Default::default()
    }));
    let camera = world
        .spawn((Camera3d::default(), HdrSettings::linear()))
        .id();
    let shader = Material3d::from_wgsl_with_options(
        r"
        fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
            let gust = textureSampleLevel(world_wind_noise, world_wind_sampler, input.wind_uv, 0.0).r;
            let offset = vec3f(0.0, gust - 0.5, 0.0);
            return VertexDisplacement(offset, input.world_normal, input.world_tangent);
        }
        ",
        Material3dOptions {
            tier: MaterialLayoutTier::UnlitCustom,
            vertex_bounds_padding: 0.5,
            ..Default::default()
        },
    ).unwrap();
    for x in [-1.0, 0.0, 1.0] {
        world.spawn((
            quad(Vec2::splat(0.12)),
            Transform3d::from_translation(Vec3::new(x, 0.0, -3.25)),
            unlit(Color::WHITE, MaterialAlphaMode::Opaque),
            shader.clone(),
        ));
    }
    propagate_scene(&mut world);
    let packet = single_target(image, [full_view(image, camera, Mat4::IDENTITY)]);
    let mut renderer = renderer(&gpu, Gpu3dPass::default());
    let (output, _) = renderer
        .render_to_image(&world, &RenderInput::capture(&world, packet))
        .unwrap();
    renderer.check_errors().unwrap();
    let pixels = readback.read(&gpu, &output);
    let centers = [64i32, 128, 192].map(|x| {
        let mut sum = 0;
        let mut count = 0;
        for y in 0..extent.height {
            for column in x - 10..=x + 10 {
                if raster_pixel(&pixels, extent, column as u32, y)[0] > 240 {
                    sum += y;
                    count += 1;
                }
            }
        }
        assert!(count > 100);
        sum as f32 / count as f32
    });
    assert!((centers[0] - centers[2]).abs() <= 0.25, "{centers:?}");
    assert!((centers[0] - centers[1]).abs() > 12.0, "{centers:?}");
    if let Some(directory) = std::env::var_os("NARA_TEST_READBACK_DIR") {
        let png = std::path::PathBuf::from(directory).join("custom-spatial-wind.png");
        nara_render_core::gpu::write_rgba8_png(
            png,
            extent.width,
            extent.height,
            bytemuck::cast_slice(&pixels),
        )
        .unwrap();
    }
    println!("Period-matched quad centers and spatially distinct sample: {centers:?}");
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn world_wind_texture_repeats_and_keeps_residency_on_parameter_update() {
    let gpu = request_gpu();
    let image = image_target(16, 4).with_post_process_mode(PostProcessMode::Disabled);
    let readback = ImageReadback::new(&gpu, image.extent());
    let mut world = scene_world();
    let camera = world
        .spawn((Camera3d::default(), HdrSettings::linear()))
        .id();
    let packet = single_target(image, [full_view(image, camera, Mat4::IDENTITY)]);
    let mut pass = Gpu3dPass::default();
    pass.register_feature(WindProbe::default());
    let mut renderer = renderer(&gpu, pass);
    let mut samples = Vec::new();
    for speed in [0.0, 4.0] {
        world.insert_resource(WorldWindState3d(WorldWind3d {
            speed,
            ..Default::default()
        }));
        let input = RenderInput::capture(&world, packet.clone());
        let (output, _) = renderer.render_to_image(&world, &input).unwrap();
        let pixels = readback.read(&gpu, &output);
        let sample = |x| raster_pixel(&pixels, image.extent(), x, 1);
        for x in 0..8 {
            assert_eq!(sample(x), sample(x + 8));
        }
        assert_ne!(sample(0), sample(4));
        samples.push(sample(0));
        renderer.check_errors().unwrap();
    }
    assert_ne!(samples[0], samples[1]);
}

#[derive(Default)]
struct WindProbe {
    pipeline: Option<wgpu::RenderPipeline>,
    group: Option<wgpu::BindGroup>,
    residency: Option<GpuAllocationId>,
}

impl RenderFeature3d for WindProbe {
    fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
        nara_render_3d::FeatureDescriptor::new(nara_render_3d::RenderFeature3dStage::AfterOpaque)
    }

    fn prepare(
        &mut self,
        _frame: &nara_render_3d::ViewFrameContext3d,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        let wind = board
            .get::<nara_render_3d::WindField3d>()
            .expect("wind field published for the view");
        assert_eq!(
            wind.noise.texture().format(),
            wgpu::TextureFormat::Rgba8Unorm
        );
        if let Some(previous) = &self.residency {
            assert_eq!(*previous, wind.noise_residency);
        }
        assert!(wind.noise_residency.is_live());
        self.residency = Some(wind.noise_residency);
        let device = gpu.device();
        let pipeline = self.pipeline.get_or_insert_with(|| {
            pipeline(
                device,
                SHADER,
                view.color_format,
                view.sample_count,
                Some(view.depth_format),
                &[],
            )
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            address_mode_u: wgpu::AddressMode::Repeat,
            address_mode_v: wgpu::AddressMode::Repeat,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let parameters = gpu.upload_buffer(
            "test.wind_parameters",
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&[wind.params.speed, wind.time_seconds, 0.0, 0.0]),
        )?;
        self.group = Some(device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("test.wind"),
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&wind.noise),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: parameters.as_entire_binding(),
                },
            ],
        }));
        Ok(())
    }

    fn draw(
        &mut self,
        _frame: &nara_render_3d::ViewFrameContext3d,
        pass: &mut wgpu::RenderPass<'_>,
        _board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        pass.set_pipeline(self.pipeline.as_ref().unwrap());
        pass.set_bind_group(0, self.group.as_ref().unwrap(), &[]);
        pass.draw(0..3, 0..1);
        Ok(())
    }
}

const SHADER: &str = r"
@group(0) @binding(0) var noise: texture_2d<f32>;
@group(0) @binding(1) var repeat_linear: sampler;
@group(0) @binding(2) var<uniform> parameters: vec4f;

@vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
    return vec4f(vec2f(f32((i << 1u) & 2u), f32(i & 2u)) * 2.0 - 1.0, 0.5, 1.0);
}

@fragment fn fs(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
    let seam = pixel.x - 0.5 + f32(i32(pixel.x) % 2) * 0.015625;
    let uv = vec2f(seam / 8.0 - parameters.x * 0.0625, 0.25 + floor(pixel.x / 8.0));
    return vec4f(textureSampleLevel(noise, repeat_linear, uv, 0.0).rgb, 1.0);
}
";
