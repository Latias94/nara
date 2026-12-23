use super::*;
use nara_render_3d::{
    DecalTargets3d, EffectView3d, RenderEffects3d, SortedTransparency3d, ViewVisibility,
};
use nara_render_core::gpu::{GpuAllocationId, RenderTargetView};
use nara_render_data::RenderLayers;
use nara_scene::spatial::Frustum;
use std::sync::atomic::{AtomicUsize, Ordering};

struct EmptyEffect {
    calls: Arc<AtomicUsize>,
    unrelated: wgpu::BindGroup,
}

impl SortedTransparency3d for EmptyEffect {
    fn instance_count(&self) -> usize {
        1
    }

    fn draw_before(&mut self, pass: &mut wgpu::RenderPass<'_>, _: f32) -> usize {
        self.calls.fetch_add(1, Ordering::Relaxed);
        for slot in 0..3 {
            pass.set_bind_group(slot, &self.unrelated, &[]);
        }
        0
    }
}

impl RenderEffects3d for EmptyEffect {
    fn begin_frame(&mut self, _: u64, _: &[&RenderFramePacket]) {}
    fn abort_frame(&mut self) {}
    fn clear_caches(&mut self) {}
    fn extract(
        &mut self,
        _: &World,
        _: RenderTarget,
        _: RenderLayers,
        _: &dyn Fn(nara_ecs::Entity, RenderLayers, Option<nara_core::BoundingSphere>) -> bool,
        _: &mut dyn Iterator<Item = (RenderLayers, Frustum)>,
    ) {
    }
    fn select_target(&mut self, _: RenderTarget) {}
    fn has_decals(&self, _: &ViewVisibility, _: &Frustum) -> bool {
        false
    }
    fn has_transparency(&self, _: &ViewVisibility) -> bool {
        true
    }
    fn record_decals(
        &mut self,
        _: &mut RenderPassContext<'_>,
        _: EffectView3d<'_>,
        _: DecalTargets3d<'_>,
    ) -> Result<(), WgpuRenderError> {
        unreachable!()
    }
    fn prepare_transparency(
        &mut self,
        _: &mut RenderPassContext<'_>,
        _: EffectView3d<'_>,
        _: RenderTargetView<'_>,
        _: RenderTargetView<'_>,
        _: Option<GpuAllocationId>,
    ) -> Result<Option<&mut dyn SortedTransparency3d>, WgpuRenderError> {
        Ok(Some(self))
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn transparent_batches_restore_bindings_after_zero_draw_effect() {
    let gpu = request_gpu();
    let image = image_target(64, 32).with_post_process_mode(PostProcessMode::Disabled);
    let mut world = scene_world();
    let material = unlit(
        Color::WHITE,
        AlphaMode::Blend(nara_asset::BlendMode::Premultiplied),
    );
    for (x, z) in [(-1., -3.), (1., -2.)] {
        spawn_quad(
            &mut world,
            Vec2::splat(0.6),
            Vec3::new(x, 0., z),
            material.clone(),
        );
    }
    let camera = world
        .spawn((
            Camera {
                pipeline: nara_render_data::CameraPipeline::Pbr3d(
                    nara_render_data::Pbr3dCameraConfig {
                        msaa: MsaaSamples::Off,
                        ..Default::default()
                    },
                ),

                ..Camera::pbr_3d()
            },
            HdrSettings::linear(),
        ))
        .id();
    propagate_scene(&mut world);
    let packet = single_target(image, [full_view(image, camera, Mat4::IDENTITY)]);
    let calls = Arc::new(AtomicUsize::new(0));
    let layout = gpu
        .device()
        .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
            entries: &[],
        });
    let unrelated = gpu.device().create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout: &layout,
        entries: &[],
    });
    let mut pass = Gpu3dPass::default();
    pass.set_effects(EmptyEffect {
        calls: calls.clone(),
        unrelated,
    });
    let mut renderer = renderer(&gpu, pass);
    let (output, _) = renderer
        .render_to_image(&world, &RenderInput::capture(&world, packet))
        .unwrap();
    let pixels = common::read_image(&gpu, &output);
    common::capture_pixels(
        "zero-draw-effect",
        MsaaSamples::Off,
        image.extent(),
        &pixels,
    );
    renderer.check_errors().unwrap();
    assert!(calls.load(Ordering::Relaxed) >= 2);
    for x in [16, 48] {
        assert_eq!(raster_pixel(&pixels, image.extent(), x, 16), [255; 4]);
    }
    assert_eq!(
        raster_pixel(&pixels, image.extent(), 32, 16),
        [0, 0, 0, 255]
    );
}
