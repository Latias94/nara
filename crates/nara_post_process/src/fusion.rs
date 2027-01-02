//! Stock effect snapshots and the renderer's shared composite ABI.
pub use nara_render_core::gpu::composite_run::{
    CompositeUniform, FusedRun, grading_parameters, layout_entries, supports_fused_composite,
};
use nara_render_core::{
    RenderFramePacket,
    gpu::{CompositeInvocation, PostProcessInvocation, PostProcessPass},
    graph::PassId,
};
/// Preserve registration identity even for repeated invocations of the same pass.
/// A missing snapshot ends the current run (including custom passes and FXAA).
pub fn capture_invocation(
    pass: &dyn PostProcessPass,
    id: PassId,
    effect_index: usize,
    world: &nara_ecs::World,
    frame: &RenderFramePacket,
    invocation: PostProcessInvocation<'_>,
) -> Option<CompositeInvocation> {
    Some(CompositeInvocation {
        pass: id,
        effect_index,
        invocation_index: invocation.index,
        parameters: pass.composite_parameters(world, frame, invocation)?,
    })
}

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../tests/unit/fusion.rs"]
mod tests;
