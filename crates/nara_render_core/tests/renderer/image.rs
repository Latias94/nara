use nara_asset::{AssetPlugin, AssetServer, AssetStates, Assets, Handle};
use nara_render_core::{
    RenderFrameBuilder, RenderFrameSourceGeneration,
    gpu::{RasterPipeline, bind_group, texture_binding},
    image::{
        ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, ImagePreparePlugin,
        PreparedImageSnapshot, PreparedImages, image_resource_key,
    },
};

use super::*;

struct DrawImage {
    handle: Handle<ImageAsset>,
    prepared: Option<PreparedImageSnapshot>,
}

impl RenderPass for DrawImage {
    fn prepare(&mut self, world: &World, _: &RenderFramePacket) {
        self.prepared = world
            .resource::<PreparedImages>()
            .get(image_resource_key(self.handle))
            .cloned();
    }

    fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        let Some(image) = &self.prepared else {
            return Ok(());
        };
        let texture = context.sampled_prepared_image(image.resource())?;
        let shader = context.device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("draw anonymous image"),
            source: wgpu::ShaderSource::Wgsl(r"
                @group(0) @binding(0) var source: texture_2d<f32>;
                @vertex fn vs_fullscreen(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
                    return vec4f(array(vec2f(-1., -1.), vec2f(3., -1.), vec2f(-1., 3.))[index], 0., 1.);
                }
                @fragment fn fs_image() -> @location(0) vec4f {
                    return textureLoad(source, vec2i(0), 0);
                }
            ".into()),
        });
        let pipeline = RasterPipeline::fullscreen(
            "draw anonymous image",
            &shader,
            "fs_image",
            &[Some(context.target.format.into())],
        )
        .create(context.device);
        let group = bind_group(
            context.device,
            "anonymous image",
            &pipeline.get_bind_group_layout(0),
            &[texture_binding(0, &texture)],
        );
        let mut pass = context.begin_color_pass("draw anonymous image", wgpu::LoadOp::Load);
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.draw(0..3, 0..1);
        Ok(())
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn resident_anonymous_image_draws_and_reuploads_after_replacement() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, ImagePreparePlugin)).unwrap();
    let image = |pixel: [u8; 4]| {
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            pixel.to_vec(),
        )
        .unwrap()
    };
    let handle =
        app.world_mut()
            .unwrap()
            .resource_scope(|world, mut server: nara_ecs::Mut<AssetServer>| {
                world
                    .resource_mut::<Assets<ImageAsset>>()
                    .add(&mut server, image([255, 0, 0, 255]))
                    .unwrap()
            });
    let extent = Extent2d::new(8, 8).unwrap();
    let target = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let views = ExtractedViews::default();
    let mut builder = RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
    );
    builder.add_image(target);
    let frame = builder.build().unwrap();
    let mut renderer = gpu();
    renderer
        .passes_mut()
        .register_overlay(
            PassId("test.anonymous_image"),
            DrawImage {
                handle,
                prepared: None,
            },
        )
        .unwrap();
    for expected in [[255, 0, 0, 255], [0, 255, 0, 255]] {
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world();
        assert!(world.resource::<AssetStates>().state(handle.id()).is_none());
        let rendered = renderer.render_frame(world, &frame, &[]).unwrap();
        let gpu = renderer.context();
        let pixels = read(
            gpu.device(),
            gpu.queue(),
            rendered.images[0].1.native_texture().unwrap(),
            extent,
        );
        assert!(pixels.iter().all(|pixel| *pixel == expected));
        app.world_mut()
            .unwrap()
            .resource_mut::<Assets<ImageAsset>>()
            .insert(handle, image([0, 255, 0, 255]));
    }
    renderer.check_errors().unwrap();
}
