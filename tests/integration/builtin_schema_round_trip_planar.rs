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
        GraphPass, PooledTextureDescriptor, RenderPassContext, WgpuRenderError,
        post_process::{PostProcessPass, PostProcessStage, PostProcessViewScope},
    },
    graph::PassId,
};

#[allow(dead_code)]
#[path = "../../crates/nara_world_3d/tests/clouds_reflection/support.rs"]
mod support;
#[path = "../../crates/nara_world_3d/tests/clouds_reflection/temporal.rs"]
mod temporal;

struct ObservedTaa(TaaPass, Arc<AtomicUsize>);

impl PostProcessPass for ObservedTaa {
    fn view_scope(&self, world: &World, frame: &RenderFramePacket) -> PostProcessViewScope {
        self.0.view_scope(world, frame)
    }

    fn required_view_transients(&self) -> &[&'static str] {
        self.0.required_view_transients()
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

    fn begin_frame(&mut self) {
        self.0.begin_frame();
    }

    fn prepare(&mut self, world: &World, frame: &RenderFramePacket) {
        self.0.prepare(world, frame);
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
