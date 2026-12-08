use std::sync::{Mutex, Weak};

use nara_render_3d::{CLOUD_SHADOW_LABEL, CloudShadowProjection, DirectionalLight};
use nara_render_core::gpu::PooledTextureDescriptor;

use super::*;

#[test]
#[ignore = "requires a native WGPU adapter"]
fn cloud_shadow_shared_texture_attenuates_full_pbr_and_reaches_consumer() {
    let gpu = request_gpu();
    let image = image_target(64, 64).with_post_process_mode(PostProcessMode::Disabled);
    let readback = ImageReadback::new(&gpu, image.extent());
    let mut world = scene_world();
    world.spawn((
        DirectionalLight {
            intensity: 2.0,
            ..Default::default()
        },
        Transform3d::default(),
    ));
    spawn_quad(
        &mut world,
        Vec2::splat(1.1),
        Vec3::NEG_Z * 3.0,
        StandardMaterial::default(),
    );
    let camera = world.spawn(Camera3d::default()).id();
    let packet = single_target(image, [full_view(image, camera, Mat4::IDENTITY)]);
    propagate_scene(&mut world);
    let state = Arc::new(Mutex::new(None));
    let mut pass = Gpu3dPass::default();
    // The consumer registers first, so the shared preparation must sort by dependency.
    pass.register_feature(
        RenderFeature3dStage::AfterOpaque,
        Consumer {
            state: state.clone(),
            pipeline: None,
            group: None,
        },
    );
    pass.register_feature(
        RenderFeature3dStage::AfterOpaque,
        Producer {
            state,
            pipeline: None,
        },
    );
    let mut baseline = renderer(&gpu, Gpu3dPass::default());
    let input = RenderInput::capture(&world, packet.clone());
    let (output, _) = baseline.render_to_image(&world, &input).unwrap();
    let clear = readback.read(&gpu, &output);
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
        assert!(
            left[0].saturating_add(40) < clear_left[0],
            "cloud shadow: {left:?} vs {clear_left:?}"
        );
        assert_eq!(right, clear_right, "sunlit half changed");
        assert_eq!(raster_pixel(&pixels, image.extent(), 15, 2), [0, 0, 0, 255]);
        assert_eq!(
            raster_pixel(&pixels, image.extent(), 48, 2),
            [255, 255, 255, 255]
        );
        if frame >= 2 {
            assert_allocation_free(&report);
        }
        renderer.check_errors().unwrap();
    }
}

type Residency = Arc<Mutex<Option<Weak<()>>>>;

struct Producer {
    state: Residency,
    pipeline: Option<wgpu::RenderPipeline>,
}

impl RenderFeature3d for Producer {
    fn shared_texture_outputs(
        &self,
        _: &ExtractedView,
    ) -> Vec<(&'static str, PooledTextureDescriptor)> {
        vec![(
            CLOUD_SHADOW_LABEL,
            PooledTextureDescriptor::target(
                Extent2d::new(64, 64).unwrap(),
                wgpu::TextureFormat::Rgba8Unorm,
            ),
        )]
    }

    fn cloud_shadow_projection(&self, _: &ExtractedView) -> Option<CloudShadowProjection> {
        Some(CloudShadowProjection {
            origin_xz: Vec2::new(-1.0, -4.0),
            inv_extent: 0.5,
            strength: 1.0,
        })
    }

    fn prepare_shared_textures(
        &mut self,
        view: &RenderFeature3dView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let (texture, residency) = gpu.shared_texture(CLOUD_SHADOW_LABEL).unwrap();
        assert!(
            view.shared_texture(CLOUD_SHADOW_LABEL)
                .unwrap()
                .1
                .ptr_eq(&residency)
        );
        assert!(residency.upgrade().is_some());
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
            assert!(previous.ptr_eq(&residency));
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

    fn record(
        &mut self,
        _: &RenderFeature3dView<'_>,
        _: &mut wgpu::RenderPass<'_>,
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
    fn shared_texture_inputs(&self) -> &'static [&'static str] {
        &[CLOUD_SHADOW_LABEL]
    }

    fn prepare_shared_textures(
        &mut self,
        view: &RenderFeature3dView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let (_, token) = gpu.shared_texture(CLOUD_SHADOW_LABEL).unwrap();
        assert!(token.ptr_eq(self.state.lock().unwrap().as_ref().unwrap()));
        assert!(token.ptr_eq(&view.shared_texture(CLOUD_SHADOW_LABEL).unwrap().1));
        Ok(())
    }

    fn prepare(
        &mut self,
        view: &RenderFeature3dView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.prepare_token(view);
        let device = gpu.device();
        let (map, _) = gpu.shared_texture(CLOUD_SHADOW_LABEL).unwrap();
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

    fn record(
        &mut self,
        view: &RenderFeature3dView<'_>,
        pass: &mut wgpu::RenderPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        self.prepare_token(view);
        pass.set_scissor_rect(0, 0, 64, 4);
        pass.set_pipeline(self.pipeline.as_ref().unwrap());
        pass.set_bind_group(0, self.group.as_ref().unwrap(), &[]);
        pass.draw(0..3, 0..1);
        Ok(())
    }
}

impl Consumer {
    fn prepare_token(&self, view: &RenderFeature3dView<'_>) {
        let (_, token) = view.shared_texture(CLOUD_SHADOW_LABEL).unwrap();
        assert!(token.ptr_eq(self.state.lock().unwrap().as_ref().unwrap()));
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
