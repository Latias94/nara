use super::*;
use crate::gpu::bindings;
use crate::gpu::{GpuResult, Required};

pub(in crate::gpu) struct FeatureSurfaceInputs<'a> {
    pub(in crate::gpu) depth: GraphTexture<'a>,
    pub(in crate::gpu) prior_depth: GraphTexture<'a>,
    pub(in crate::gpu) normal: Option<RenderTargetView<'a>>,
    pub(in crate::gpu) velocity: Option<RenderTargetView<'a>>,
    pub(in crate::gpu) motion: Option<(wgpu::BindGroupEntry<'a>, GpuAllocationId)>,
}

#[cfg(test)]
#[test]
fn webgpu_core_feature_surface_shader_layout() {
    nara_pbr_shader::binding_budget::assert_webgpu_core(
        "feature_surfaces",
        crate::shader::builtin::FEATURE_SURFACES(),
        false,
    );
}

pub(in crate::gpu) struct FeaturePipeline<'a> {
    variant: &'a mut RasterVariant,
    groups: &'a mut PassBindings,
    pub(in crate::gpu) cache_hit: bool,
}

impl NormalPipelines {
    pub(in crate::gpu) fn ensure_feature(
        &mut self,
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
        normal: bool,
        velocity: bool,
    ) -> GpuResult<FeaturePipeline<'_>> {
        let index = match (normal, velocity) {
            (true, true) => 0,
            (true, false) => 1,
            (false, true) => 2,
            _ => {
                return Err(WgpuRenderError::InvalidTarget(
                    "missing feature surface targets",
                ));
            }
        };
        let label = "nara_3d_feature_depth_surfaces";
        let hit = self.feature[index].is_some();
        let variant = self.feature[index].get_or_insert_with(|| {
            let shader =
                bindings::shader(device, label, crate::shader::builtin::FEATURE_SURFACES());
            Auxiliary::FeatureSurface(normal, velocity).build(device, cache, &shader)
        });
        Ok(FeaturePipeline {
            variant,
            groups: &mut self.groups,
            cache_hit: hit,
        })
    }

    pub(in crate::gpu) fn feature_surfaces(
        &mut self,
        context: &mut RenderPassContext<'_>,
        (view, jitter): (&ExtractedView, ViewJitter3d),
        inputs: FeatureSurfaceInputs<'_>,
    ) -> GpuResult {
        let normal = inputs.normal.is_some();
        let velocity = inputs.velocity.is_some();
        let label = "nara_3d_feature_depth_surfaces";
        let FeaturePipeline {
            variant: (pipeline, layout),
            groups,
            ..
        } = self.ensure_feature(context.device, context.pipeline_cache(), normal, velocity)?;
        let depth = inputs.depth;
        let prior = inputs.prior_depth;
        let mut ids = [depth.allocation_id, prior.allocation_id, None, None];
        let mut entries = vec![
            texture_binding(1, depth.target.view),
            texture_binding(8, prior.target.view),
        ];
        let mut targets = Vec::new();
        let uniform;
        if let Some(normal) = inputs.normal {
            let (buffer, id) = normal_uniform(context, view, jitter)?;
            uniform = buffer;
            ids[2] = Some(id);
            entries.push(buffer_binding(0, &uniform, 0, VIEW_SIZE));
            targets.push(color_attachment(normal.view, wgpu::LoadOp::Load, None));
        }
        if let Some(velocity) = inputs.velocity {
            let (view_binding, residency) =
                inputs.motion.required("missing feature motion view")?;
            ids[3] = Some(residency);
            entries.push(view_binding);
            targets.push(color_attachment(velocity.view, wgpu::LoadOp::Load, None));
        }
        let group = groups.group(
            context.device,
            layout,
            (BindGroupKind::PostProcess, label, &entries),
            ids,
        );
        fullscreen(context, label, view.viewport, pipeline, &group, &targets);
        Ok(())
    }
}
