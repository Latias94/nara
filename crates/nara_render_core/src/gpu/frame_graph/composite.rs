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
        gpu: &GpuContext,
        passes: &RenderPassRegistry,
    ) {
        if input.packet().world_canvas().is_some()
            || !SceneComposite::supports_fused_composite(&gpu.device().limits())
        {
            return;
        }
        for effect in &self.candidates {
            let Some(index) = effect.view else {
                continue;
            };
            let view = &input.packet().views()[index];
            if effect.stage != PostProcessStage::AfterToneMapping
                || effect.seed
                || matches!(view.load, ViewLoadOp::Load)
                || input.camera_post_process(index).sharpen_strength > 0.
                || effect.history.is_some()
                || !effect.labels.is_empty()
                || effect.optional_label.is_some()
                || !effect.scratch.as_ref().is_ok_and(Vec::is_empty)
                || input.grading.contains_key(&index)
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
                input.grading.insert(
                    index,
                    CompositeInvocation {
                        pass: effect.id,
                        effect_index: effect.index,
                        invocation_index: effect.invocation,
                        parameters,
                    },
                );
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
                    if let Some(lens) = camera.lens_distortion {
                        ops.push(builtin(Params::LensDistortion(lens)));
                    }
                    if let Some(ca) = camera.chromatic_aberration {
                        ops.push(builtin(Params::ChromaticAberration(ca)));
                    }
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
                PostProcessStep::FinishCamera(finish) => finish,
                _ => continue,
            };
            if finish.vignette
                && let Some(v) = camera.vignette
            {
                ops.push(builtin(Params::Vignette(v)));
            }
            if finish.film_grain
                && let Some(g) = camera.film_grain
            {
                ops.push(builtin(Params::FilmGrain(g)));
            }
            if finish.fade
                && let Some(f) = camera.fade
            {
                ops.push(builtin(Params::Fade(f)));
            }
            let output = node.writes[0];
            // Screen overlays version this same attachment. PresentSrgb reads it later.
            let format = self
                .graph
                .slot(output)
                .map_or(format, |slot| self.graph.slot_descriptors()[slot].format);
            if output == self.declaration.composite_target || output == self.declaration.output {
                if matches!(
                    format,
                    wgpu::TextureFormat::Rgba8UnormSrgb | wgpu::TextureFormat::Bgra8UnormSrgb
                ) {
                    ops.push(builtin(Params::Dither {
                        quantization_bits: 8,
                    }));
                }
                ops.push(builtin(Params::OutputTransfer {
                    format,
                    encode_srgb: format.has_srgb_suffix(),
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
