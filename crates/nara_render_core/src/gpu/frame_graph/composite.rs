use super::*;
use crate::{
    ImageRegion,
    gpu::{
        CompositeBloom, CompositeFusionPlan, CompositeInvocation, CompositeParameters as Params,
        RegionTexture,
    },
};

impl FrameRequirements {
    // Keep snapshots outside the structural graph cache. Two identical graphs can
    // have completely different LUTs, viewport exposures and animated parameters.
    pub(in crate::gpu) fn capture_grading(
        &self,
        world: &World,
        input: &mut RenderInput,
        passes: &RenderPassRegistry,
    ) {
        if input.packet().world_canvas().is_some() {
            return;
        }
        for effect in &self.candidates {
            let Some(index) = effect.view else {
                continue;
            };
            let view = &input.packet().views()[index];
            if effect.stage != PostProcessStage::AfterToneMapping
                || effect.id != COLOR_GRADING_PASS
                || effect.seed
                || matches!(view.load, ViewLoadOp::Load)
                || input.camera_post_process(index).sharpen_strength > 0.
            {
                continue;
            }
            let Some((_, _, _, _, pass)) = passes.post_processes().nth(effect.index) else {
                continue;
            };
            let invocation = PostProcessInvocation {
                view: Some(view),
                index: effect.invocation,
            };
            if let Some(parameters @ Params::ColorGrading(_)) =
                pass.composite_parameters(world, input.packet(), invocation)
            {
                input.grading.entry(index).or_insert(CompositeInvocation {
                    pass: effect.id,
                    effect_index: effect.index,
                    invocation_index: effect.invocation,
                    parameters,
                });
            }
        }
    }
}
impl FramePlan {
    /// Compile from scheduled nodes. The post chain already split every nonlocal
    /// invocation, scope seed, load, camera merge, presentation and overlay.
    pub(in crate::gpu) fn compile_fusion(
        &self,
        input: &mut RenderInput,
        format: wgpu::TextureFormat,
    ) {
        for (i, node) in self.graph.passes().iter().enumerate() {
            let FrameNode::PostProcess {
                step,
                view: Some(index),
            } = node.node
            else {
                continue;
            };
            let view = input.packet().views()[index];
            let camera = input.camera_post_process(index);
            let Some(plan) = input.view_plan(view.id) else {
                continue;
            };
            let region = ImageRegion {
                active: view.viewport,
                allocation: plan.resolution.display_allocation,
            };
            let bound = |resource, region| RegionTexture {
                texture: GraphTextureHandle {
                    resource,
                    key: GraphResourceKey::SCENE_COLOR,
                },
                region,
            };
            let mut ops = Vec::new();
            let builtin = |parameters| CompositeInvocation {
                pass: node.id,
                effect_index: usize::MAX,
                invocation_index: 0,
                parameters,
            };
            let finish = match step {
                PostProcessStep::Composite { bloom, finish }
                | PostProcessStep::Graded { bloom, finish } => {
                    let bloom = bloom.and(camera.bloom).map(|settings| {
                        let extent =
                            crate::gpu::post_process::bloom::bloom_extent(view.viewport.extent());
                        CompositeBloom::capture(
                            bound(
                                node.reads[1],
                                ImageRegion::full(extent).expect("nonempty bloom"),
                            ),
                            settings,
                        )
                    });
                    ops.push(builtin(Params::Tonemap {
                        mapping: camera.tone_mapping,
                        exposure: self
                            .declaration
                            .extras
                            .exposures
                            .iter()
                            .find(|(v, _)| *v == index)
                            .map(|(_, t)| *t),
                        bloom,
                    }));
                    if matches!(step, PostProcessStep::Graded { .. }) {
                        ops.push(input.grading[&index].clone());
                    }
                    finish
                }
                PostProcessStep::Finish => true,
                _ => continue,
            };
            if finish {
                if let Some(v) = camera.vignette {
                    ops.push(builtin(Params::Vignette(v)));
                }
                if let Some(f) = camera.fade {
                    ops.push(builtin(Params::Fade(f)));
                }
            }
            let output = node.writes[0];
            // Screen overlays version this same attachment. PresentSrgb reads it later.
            let format = self
                .graph
                .slot(output)
                .map_or(format, |slot| self.graph.slot_descriptors()[slot].format);
            if output == self.declaration.composite_target || output == self.declaration.output {
                if matches!(
                    format.remove_srgb_suffix(),
                    wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Bgra8Unorm
                ) {
                    ops.push(builtin(Params::Dither {
                        quantization_bits: 8,
                    }));
                }
                ops.push(builtin(Params::OutputTransfer {
                    format,
                    encode_srgb: format.is_srgb(),
                }));
            }
            input.fusion.insert(
                i,
                CompositeFusionPlan {
                    target: input.packet().temporal_target(),
                    view: Some(view.id),
                    load: view.load,
                    input: bound(node.reads[0], region),
                    output: bound(output, region),
                    invocations: ops.into(),
                },
            );
        }
    }
}
