use crate::gpu::bindings;
use crate::gpu::{GpuResult, Required};
use nara_render_core::gpu::{
    BindGroupKind, RenderPassContext, ViewPassResources, WgpuRenderError, begin_raster_pass,
    color_attachment, depth_attachment, texture_binding,
};

use super::schedule::texture;

use super::{DeviceData, DrawPass, ViewRecord, pso_delivery::Auxiliary, set_viewport};

pub(super) const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
pub(super) const FEATURE_NORMALS: super::schedule::SurfaceOutput = (
    crate::FeatureSurfaceOutputs::Normals,
    crate::Render3dShared::NORMAL_LABEL,
    FORMAT,
);
/// Trace and compose use separate layouts. The replay writes all three HDR
/// attachments atomically, even when depth can alias the main raster depth.
pub(super) fn check(
    gpu: &nara_render_core::gpu::GpuContext,
    limits: &nara_render_core::gpu::DeviceCapabilityLimits,
) -> Result<(), super::pipeline::PipelineSkip3d> {
    use super::binding_budget::{formats, storage};
    check_layout(limits).map_err(super::pipeline::PipelineSkip3d::Layout)?;
    storage(&[output()], |f| formats(gpu, f))
}

pub(super) fn check_layout(
    limits: &nara_render_core::gpu::DeviceCapabilityLimits,
) -> Result<(), nara_render_core::gpu::PipelineRequirementViolation> {
    use super::binding_budget::{compute, raster};
    use nara_render_core::gpu::LayoutEntries as L;
    use wgpu::{ShaderStages as S, TextureViewDimension::D2};
    // Mirror nara_post_process_3d's camera inputs and cs_ssr workgroup.
    let input = L::sampled(
        wgpu::TextureSampleType::Float { filterable: true },
        D2,
        false,
    );
    let inputs = [
        L::uniform::<()>(true),
        input,
        L::FILTERING,
        L::depth(D2, false),
        input,
        input,
        input,
        input,
    ];
    raster(&[FORMAT; 3], &[]).check(limits)?;
    let mut trace = L(S::COMPUTE).sequential(inputs).to_vec();
    trace.push(output());
    compute(&trace, [8, 8, 1], 16).check(limits)?;
    raster(&[FORMAT], &[&L(S::FRAGMENT).sequential(inputs)]).check(limits)
}

fn output() -> wgpu::BindGroupLayoutEntry {
    use nara_render_core::gpu::LayoutEntries as L;
    L(wgpu::ShaderStages::COMPUTE).at(
        8,
        L::storage_texture(
            wgpu::StorageTextureAccess::WriteOnly,
            FORMAT,
            wgpu::TextureViewDimension::D2,
        ),
    )
}

const LABEL: &str = "nara_3d_reflectance";

pub(super) fn reflectance_replay(tier: nara_pbr_shader::MaterialLayoutTier) -> &'static str {
    use nara_pbr_shader::MaterialLayoutTier::*;
    match tier {
        FullPbr => crate::shader::builtin::reflectance_full(),
        LeanPbr => crate::shader::builtin::reflectance_lean(),
        UnlitCustom | MToon => crate::shader::builtin::reflectance_unlit(),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum SurfaceReplay {
    Reflectance,
    Normals,
    Center,
    Reactive,
}

pub(super) struct ResolvePipeline {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
}

impl SurfaceReplay {
    pub(super) fn samples(self, raster: crate::MsaaSamples) -> crate::MsaaSamples {
        if matches!(self, Self::Center | Self::Reactive) {
            crate::MsaaSamples::Off
        } else {
            raster
        }
    }

    pub(super) const fn target_count(self) -> usize {
        match self {
            Self::Reflectance | Self::Center => 3,
            Self::Normals | Self::Reactive => 1,
        }
    }

    pub(super) fn resolve_pipeline<'a>(
        self,
        pipelines: &'a mut [Option<ResolvePipeline>; 2],
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
    ) -> (&'a ResolvePipeline, bool) {
        let slot = &mut pipelines[usize::from(self == Self::Normals)];
        let hit = slot.is_some();
        let pipeline = slot.get_or_insert_with(|| {
            let shader = bindings::shader(device, LABEL, crate::shader::builtin::SSR_RESOLVE());
            let (pipeline, layout) =
                super::pso_delivery::Auxiliary::SurfaceResolve(self).build(device, cache, &shader);
            ResolvePipeline { pipeline, layout }
        });
        (pipeline, hit)
    }

    fn texture_keys(self) -> &'static [nara_render_core::gpu::GraphResourceKey] {
        match self {
            Self::Reflectance | Self::Center => &[
                texture::SSR_SURFACE,
                texture::SSR_F0,
                texture::SSR_ENVIRONMENT,
            ],
            Self::Normals => &[texture::NORMAL],
            Self::Reactive => &[nara_render_core::gpu::REACTIVE_MASK],
        }
    }
}

pub(super) fn delta_targets() -> [wgpu::ColorTargetState; 2] {
    [
        wgpu::BlendOperation::ReverseSubtract,
        wgpu::BlendOperation::Add,
    ]
    .map(|operation| wgpu::ColorTargetState {
        format: FORMAT,
        write_mask: wgpu::ColorWrites::COLOR,
        blend: Some(wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::One,
                operation,
            },
            alpha: wgpu::BlendComponent::REPLACE,
        }),
    })
}

impl super::pipeline::Pipelines {
    pub(super) fn ssr_delta_pipelines(
        &mut self,
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
    ) -> (&[ResolvePipeline; 2], bool) {
        let hit = self.ssr_delta.is_some();
        let pair = self.ssr_delta.get_or_insert_with(|| {
            let shader = bindings::shader(
                device,
                "nara_ssr_delta",
                nara_render_core::shader::builtin::MSAA_DEPTH,
            );
            delta_targets().map(|target| {
                let (pipeline, layout) =
                    Auxiliary::SsrDelta.build_with_target(device, cache, &shader, Some(target));
                ResolvePipeline { layout, pipeline }
            })
        });
        (pair, hit)
    }
}

impl DeviceData {
    // HDR blending permits negative residuals. In one physical pass each sample
    // becomes (sample - opaque_average) + composite. This preserves sample
    // differences and alpha, including when a dark hit replaces bright IBL.
    pub(super) fn apply_ssr_delta(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &nara_render_core::ExtractedView,
        graph: ViewPassResources<'_>,
    ) -> GpuResult {
        let (pair, _) = self
            .pipelines
            .ssr_delta_pipelines(context.device, context.pipeline_cache());
        let device = context.device;
        let mut pass = begin_raster_pass(
            context,
            "nara_ssr_delta",
            &[color_attachment(
                graph.write(texture::COLOR)?.target.view,
                wgpu::LoadOp::Load,
                None,
            )],
            None,
        );
        set_viewport(&mut pass, view.viewport);
        for (pipeline, key) in pair
            .iter()
            .zip([texture::COPY_SOURCE, texture::COPY_DESTINATION])
        {
            let input = graph.read(key)?;
            let group = self.surface_resolve_groups.group(
                device,
                &pipeline.layout,
                (
                    BindGroupKind::PostProcess,
                    "nara_ssr_delta",
                    &[texture_binding(0, input.target.view)],
                ),
                [input.allocation_id],
            );
            pass.set_pipeline(&pipeline.pipeline);
            pass.set_bind_group(0, &group, &[]);
            pass.draw(0..3, 0..1);
        }
        drop(pass);
        context.record_draw_calls(2);
        Ok(())
    }

    pub(super) fn record_surface_replay(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        graph: ViewPassResources<'_>,
        output: SurfaceReplay,
        final_surface: bool,
    ) -> GpuResult {
        // Early SSR cannot see glass or depth-writing transparencies, including equal-depth ties.
        let batches = record
            .batches
            .surface_replay(final_surface, output == SurfaceReplay::Reactive);
        let scene_color =
            super::raster::opaque_scene_color(graph, record.plan.steps.scene_color_opaque)?;
        self.prepare_commands(
            context,
            record,
            batches.clone(),
            DrawPass::SurfaceReplay(output.samples(record.samples), output),
            (scene_color, None),
        )?;
        let mut color = record.recording.color.borrow_mut();
        let bindings = color
            .as_mut()
            .required("3D surface replay requires its view bindings")?;
        bindings.prepare(
            context,
            &self.pipelines,
            record,
            self.commands.iter().flat_map(|command| command.views()),
        )?;
        let attachments = attachments(
            graph,
            output,
            if (output == SurfaceReplay::Normals && record.samples == crate::MsaaSamples::Off)
                || (output == SurfaceReplay::Reactive
                    && graph.has_read(nara_render_core::gpu::REACTIVE_MASK))
            {
                wgpu::LoadOp::Load
            } else {
                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
            },
        )?;
        let mut raster = begin_raster_pass(
            context,
            LABEL,
            &attachments[..output.target_count()],
            Some(depth_attachment(
                if output == SurfaceReplay::Center {
                    graph.write(texture::DEPTH)?
                } else {
                    graph.read(texture::DEPTH)?
                }
                .target
                .view,
                (output == SurfaceReplay::Center).then_some(wgpu::LoadOp::Clear(0.0)),
                wgpu::StoreOp::Store,
            )),
        );
        let draws = super::mesh_replay::MeshReplayExecutor::begin(
            &mut raster,
            record,
            &self.commands,
            &bindings.groups,
        )
        .draw_batches(&mut raster, batches)?;
        drop(raster);
        self.finish_replay(context, draws);
        Ok(())
    }

    pub(super) fn resolve_surface_replay(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &nara_render_core::ExtractedView,
        graph: ViewPassResources<'_>,
        output: SurfaceReplay,
    ) -> GpuResult {
        let device = context.device;
        let count = output.target_count();
        let (pipeline, _) = output.resolve_pipeline(
            &mut self.surface_replay_resolve,
            device,
            context.pipeline_cache(),
        );
        let depth_input = graph.read(texture::DEPTH)?;
        let depth = texture_binding(0, depth_input.target.view);
        let mut entries = [depth.clone(), depth.clone(), depth.clone(), depth];
        let mut inputs = [None; 4];
        inputs[0] = depth_input.allocation_id;
        for (index, (&key, entry)) in output
            .texture_keys()
            .iter()
            .zip(&mut entries[1..])
            .enumerate()
        {
            let input = graph.read(key)?;
            inputs[index + 1] = input.allocation_id;
            *entry = texture_binding(index as u32 + 1, input.target.view);
        }
        let group = self.surface_resolve_groups.group(
            device,
            &pipeline.layout,
            (BindGroupKind::PostProcess, LABEL, &entries[..=count]),
            inputs,
        );
        // The normal resolve discards uncovered samples, preserving reconstructed normals.
        let load = match output {
            SurfaceReplay::Normals | SurfaceReplay::Reactive => wgpu::LoadOp::Load,
            SurfaceReplay::Reflectance | SurfaceReplay::Center => {
                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
            }
        };
        let attachments = attachments(graph, output, load)?;
        bindings::fullscreen(
            context,
            LABEL,
            view.viewport,
            &pipeline.pipeline,
            &group,
            &attachments[..count],
        );
        Ok(())
    }
}

fn attachments(
    graph: ViewPassResources<'_>,
    output: SurfaceReplay,
    load: wgpu::LoadOp<wgpu::Color>,
) -> Result<[Option<wgpu::RenderPassColorAttachment<'_>>; 3], WgpuRenderError> {
    let mut attachments = [None, None, None];
    for (&key, attachment) in output.texture_keys().iter().zip(&mut attachments) {
        *attachment = color_attachment(graph.write(key)?.target.view, load, None);
    }
    Ok(attachments)
}
