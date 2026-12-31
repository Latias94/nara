use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use nara_ecs::World;
use nara_post_process_3d::TaaPass;
use nara_render_3d::Render3dShared;
use nara_render_core::{
    ExtractedView, RenderFramePacket, ViewPipelineId,
    gpu::{
        GpuContext, GraphPass, PooledTextureDescriptor, RenderPassContext, WgpuRenderError,
        post_process::{
            PostProcessInvocation, PostProcessPass, PostProcessStage, PostProcessViewScope,
        },
    },
    graph::PassId,
};

#[path = "builtin_schema_round_trip_planar_support.rs"]
mod support;
#[path = "builtin_schema_round_trip_planar_temporal.rs"]
mod temporal;

struct ObservedTaa(TaaPass, Arc<AtomicUsize>);

impl PostProcessPass for ObservedTaa {
    fn overwrites_viewport(&self) -> bool {
        self.0.overwrites_viewport()
    }

    fn view_scope(&self, world: &World, frame: &RenderFramePacket) -> PostProcessViewScope {
        self.0.view_scope(world, frame)
    }

    fn required_view_transients(&self) -> &[&'static str] {
        self.0.required_view_transients()
    }

    fn optional_view_transient(&self) -> Option<&'static str> {
        self.0.optional_view_transient()
    }

    fn view_demands(&self) -> &'static [&'static str] {
        self.0.view_demands()
    }

    fn history_textures(
        &self,
        view: &ExtractedView,
    ) -> Vec<(&'static str, PooledTextureDescriptor)> {
        self.0.history_textures(view)
    }

    fn plan_view_with_gpu(
        &self,
        world: &World,
        frame: &RenderFramePacket,
        output: PooledTextureDescriptor,
        gpu: &GpuContext,
        invocation: PostProcessInvocation<'_>,
    ) -> Result<Option<Vec<PooledTextureDescriptor>>, WgpuRenderError> {
        self.0
            .plan_view_with_gpu(world, frame, output, gpu, invocation)
    }

    fn begin_planning(&mut self) {
        self.0.begin_planning();
    }

    fn begin_frame(&mut self) {
        self.0.begin_frame();
    }

    fn prepare_view(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        invocation: PostProcessInvocation<'_>,
    ) {
        self.0.prepare_view(world, frame, invocation);
    }

    fn abort_frame(&mut self) {
        self.0.abort_frame();
    }

    fn clear_caches(&mut self) {
        self.0.clear_caches();
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        pass: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        self.0.record(context, pass)?;
        let frame = context.frame.frame_index();
        if frame <= 16 {
            self.1.fetch_add(1, Ordering::Relaxed);
            assert_eq!(
                context.scene_color_dejittered(),
                frame > 1,
                "stock TAA history on frame {frame}"
            );
        }
        Ok(())
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn stock_taa_keeps_history_with_clouds_and_planar_reflection() {
    let recorded = Arc::new(AtomicUsize::new(0));
    temporal::run("planar_reflection_hdr_clouds_taa.png", |passes| {
        passes
            .register_pipeline_post_process(
                ViewPipelineId::RENDER_3D,
                PassId("nara.3d.taa"),
                PostProcessStage::AfterView,
                ObservedTaa(
                    TaaPass::new([
                        Render3dShared::DEPTH_LABEL,
                        Render3dShared::VELOCITY_LABEL,
                        Render3dShared::REACTIVE_MASK_LABEL,
                    ]),
                    Arc::clone(&recorded),
                ),
            )
            .unwrap();
    });
    assert_eq!(recorded.load(Ordering::Relaxed), 16);
}
