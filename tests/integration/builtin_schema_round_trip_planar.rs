use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use nara_post_process_3d::BuiltinReconstruction;
use nara_render_core::gpu::{
    ReconstructionBinding, ReconstructionContext, ReconstructionHistoryBinding, ReconstructionPass,
    ReconstructionRequirements, ResolvedViewPlan, WgpuRenderError,
};

#[path = "builtin_schema_round_trip_planar_support.rs"]
mod support;
#[path = "builtin_schema_round_trip_planar_temporal.rs"]
mod temporal;

struct ObservedReconstruction(BuiltinReconstruction, Arc<AtomicUsize>);

impl ReconstructionPass for ObservedReconstruction {
    fn requirements(
        &self,
        plan: &ResolvedViewPlan,
    ) -> Result<ReconstructionRequirements, WgpuRenderError> {
        self.0.requirements(plan)
    }

    fn record(
        &mut self,
        context: ReconstructionContext<'_>,
        binding: ReconstructionBinding<'_>,
    ) -> Result<(), WgpuRenderError> {
        let ReconstructionHistoryBinding::Builtin {
            previous,
            candidate,
        } = binding.temporal.unwrap().history
        else {
            panic!("expected built-in reconstruction history");
        };
        let frame = self.1.fetch_add(1, Ordering::Relaxed) + 1;
        assert_eq!(
            previous.is_some(),
            frame > 1,
            "stock TAA history on frame {frame}"
        );
        if let Some(prior) = previous {
            assert_ne!(prior.color.allocation_id, candidate.color.allocation_id);
            assert_ne!(prior.depth.allocation_id, candidate.depth.allocation_id);
            assert_eq!(prior.statistics.is_some(), candidate.statistics.is_some());
        }
        self.0.record(context, binding)
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn stock_taa_keeps_history_with_clouds_and_planar_reflection() {
    let recorded = Arc::new(AtomicUsize::new(0));
    temporal::run("planar_reflection_hdr_clouds_taa.png", |passes, view| {
        let projection = view.mapping_3d().unwrap().view_to_clip_matrix().unwrap();
        passes
            .register_reconstruction(ObservedReconstruction(
                BuiltinReconstruction::new(Default::default(), projection),
                Arc::clone(&recorded),
            ))
            .unwrap();
    });
    assert_eq!(recorded.load(Ordering::Relaxed), 16);
}
