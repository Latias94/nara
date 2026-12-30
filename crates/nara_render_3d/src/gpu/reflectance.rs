use crate::gpu::bindings;
use crate::gpu::{GpuResult, Required};
use nara_render_core::gpu::{
    BindGroupKind, RenderPassContext, ViewPassResources, WgpuRenderError, begin_raster_pass,
    color_attachment, depth_attachment, texture_binding,
};

use super::schedule::texture;

use super::{DeviceData, DrawPass, ViewRecord, pipeline::RasterPipeline, set_viewport};

pub(super) const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
pub(super) const FEATURE_NORMALS: super::schedule::SurfaceOutput = (
    crate::FeatureSurfaceOutputs::Normals,
    crate::Render3dShared::NORMAL_LABEL,
    FORMAT,
);
/// Trace and compose use separate layouts. The replay writes all three HDR
/// attachments atomically, even when depth can alias the main raster depth.
pub(super) fn check(
    limits: &nara_render_core::gpu::DeviceCapabilityLimits,
) -> Result<(), nara_render_core::gpu::PipelineRequirementViolation> {
    use super::binding_budget::{colors, storage_image};
    colors(&[FORMAT; 3]).check(limits)?;
    let mut trace = storage_image(8, 6);
    trace.compute.samplers = 1;
    trace.dynamic_uniform_buffers = 1;
    trace.check(limits)?;
    let mut compose = colors(&[FORMAT]);
    compose.fragment = trace.compute;
    compose.fragment.writable_storage_textures = 0;
    compose.bind_groups = 1;
    compose.dynamic_uniform_buffers = 1;
    compose.max_binding_index = Some(7);
    compose.check(limits)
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
}

pub(super) struct ResolvePipeline {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
}

impl SurfaceReplay {
    pub(super) fn samples(self, raster: crate::MsaaSamples) -> crate::MsaaSamples {
        if self == Self::Center {
            crate::MsaaSamples::Off
        } else {
            raster
        }
    }

    pub(super) const fn target_count(self) -> usize {
        match self {
            Self::Reflectance | Self::Center => 3,
            Self::Normals => 1,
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
            let targets = [
                Some(FORMAT.into()),
                Some(FORMAT.into()),
                Some(FORMAT.into()),
            ];
            let fragment = match self {
                SurfaceReplay::Reflectance | SurfaceReplay::Center => "fs_main",
                SurfaceReplay::Normals => "fs_normal",
            };
            let pipeline = RasterPipeline {
                vertex: (&shader, "vs_main"),
                cache,
                ..RasterPipeline::fullscreen(
                    LABEL,
                    &shader,
                    fragment,
                    &targets[..self.target_count()],
                )
            }
            .create(device);
            ResolvePipeline {
                layout: pipeline.get_bind_group_layout(0),
                pipeline,
            }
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
                let pipeline = RasterPipeline {
                    samples: 4,
                    cache,
                    ..RasterPipeline::fullscreen(
                        "nara_ssr_delta",
                        &shader,
                        "fs_color",
                        &[Some(target)],
                    )
                }
                .create(device);
                ResolvePipeline {
                    layout: pipeline.get_bind_group_layout(0),
                    pipeline,
                }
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
        let mut pass = begin_raster_pass(
            context.encoder,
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
                context.device,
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
    ) -> GpuResult {
        let mut batches = record.batches.all_opaque();
        if output == SurfaceReplay::Center {
            // Glass has not been drawn yet and must not populate the SSR depth.
            batches = &batches[..batches.len() - record.batches.transmission_opaque().len()];
        }
        let scene_color =
            super::raster::opaque_scene_color(graph, record.plan.steps.scene_color_opaque)?;
        self.prepare_commands(
            context,
            record,
            batches,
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
            self.commands.iter().map(|command| command.view),
        )?;
        let attachments = attachments(
            graph,
            output,
            if output == SurfaceReplay::Normals && record.samples == crate::MsaaSamples::Off {
                wgpu::LoadOp::Load
            } else {
                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
            },
        )?;
        let mut raster = begin_raster_pass(
            context.encoder,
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
            SurfaceReplay::Normals => wgpu::LoadOp::Load,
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
