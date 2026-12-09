
use std::{cell::Cell, rc::Rc};

use nara_app::{App, RuntimeInstance};
use nara_asset::allocate_anonymous_handle;
use nara_window::{WindowId, WindowResolution};

use super::*;
use crate::{
    RenderWindowPacket, gpu::GpuContext, runtime_integration::build_window_overlay_frame_packet,
};

#[test]
#[ignore = "requires a native WGPU adapter"]
fn reenabled_effect_reuses_its_active_pipeline_after_cache_pruning() {
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let extent = Extent2d::new(1, 1).unwrap();
    let runtime = RuntimeInstance::start(App::new()).unwrap();
    let frame = build_window_overlay_frame_packet(
        runtime.generation(),
        1,
        RenderWindowPacket {
            id: WindowId::new(1),
            resolution: WindowResolution::new(extent.width, extent.height),
            present_mode: Default::default(),
        },
        None,
    )
    .unwrap();
    let shader = PostProcessShaderAsset::from_wgsl(
        r"
            @group(0) @binding(0) var source: texture_2d<f32>;
            @group(0) @binding(1) var linear_sampler: sampler;
            @fragment fn fs_main(@builtin(position) p: vec4f) -> @location(0) vec4f {
                return vec4f(1.0);
            }",
    )
    .unwrap();
    let handle = allocate_anonymous_handle().unwrap();
    let mut world = World::new();
    world.init_resource::<Assets<PostProcessShaderAsset>>();
    world
        .resource_mut::<Assets<PostProcessShaderAsset>>()
        .insert(handle, shader);
    let enabled = Rc::new(Cell::new(true));
    let filter = Rc::clone(&enabled);
    let mut effect = CustomPostProcess::new(handle).with_target_filter(move |_| filter.get());
    let plans_effect = |effect: &CustomPostProcess| {
        effect
            .plan(&world, &frame, extent, gpu.device())
            .unwrap()
            .is_some()
    };
    assert!(plans_effect(&effect));
    effect.begin_frame();
    let active = effect.state.get_mut().active.as_ref().unwrap();
    let pipeline = active.pipeline.clone();
    enabled.set(false);
    for _ in 0..=PIPELINE_GRACE_FRAMES {
        assert!(!plans_effect(&effect));
        effect.begin_frame();
    }
    enabled.set(true);
    assert!(plans_effect(&effect));
    let active = effect.state.get_mut().active.as_ref().unwrap();
    assert_eq!(active.pipeline, pipeline);
    gpu.check_signal(&mut 0).unwrap();
}
