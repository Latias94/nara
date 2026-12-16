use nara_render_core::gpu::{
    BindGroupKind, GpuAllocationId, GpuEpoch, RenderPassContext, ViewPassResources,
    WgpuRenderError, begin_raster_pass, bind_group_with_kind, color_attachment, depth_attachment,
    texture_binding,
};

use super::schedule::texture;
use crate::MsaaSamples;

use super::{DeviceData, DrawPass, ViewRecord, pipeline::RasterPipeline, set_viewport};

pub(super) const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
pub(super) const FEATURE_NORMALS: super::schedule::SurfaceOutput = (
    crate::FeatureSurfaceOutputs::Normals,
    crate::Render3dShared::NORMAL_LABEL,
    FORMAT,
);
const LABEL: &str = "nara_3d_reflectance";

pub(super) fn reflectance_replay(tier: nara_pbr_shader::MaterialLayoutTier) -> &'static str {
    use nara_pbr_shader::MaterialLayoutTier::*;
    match tier {
        FullPbr => include_str!(concat!(env!("OUT_DIR"), "/reflectance_full.wgsl")),
        LeanPbr => include_str!(concat!(env!("OUT_DIR"), "/reflectance_lean.wgsl")),
        UnlitCustom => include_str!(concat!(env!("OUT_DIR"), "/reflectance_unlit.wgsl")),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum SurfaceReplay {
    Reflectance,
    Normals,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct SurfaceResolveKey {
    epoch: GpuEpoch,
    kind: SurfaceReplay,
    inputs: [Option<GpuAllocationId>; 4],
}

impl SurfaceReplay {
    pub(super) const fn target_count(self) -> usize {
        match self {
            Self::Reflectance => 3,
            Self::Normals => 1,
        }
    }

    fn texture_keys(self) -> &'static [nara_render_core::gpu::GraphResourceKey] {
        match self {
            Self::Reflectance => &[
                texture::SSR_SURFACE,
                texture::SSR_F0,
                texture::SSR_ENVIRONMENT,
            ],
            Self::Normals => &[texture::NORMAL],
        }
    }

    fn load(self, preserve: bool) -> wgpu::LoadOp<wgpu::Color> {
        if self == Self::Normals && preserve {
            wgpu::LoadOp::Load
        } else {
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
        }
    }
}

impl DeviceData {
    pub(super) fn prune_surface_resolve_groups(&mut self, frame: u64) {
        self.surface_resolve_groups.retain(|key| {
            key.epoch == self.epoch && key.inputs.iter().flatten().all(|id| id.is_live())
        });
        self.surface_resolve_groups.prune(frame);
    }

    pub(super) fn record_surface_replay(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        graph: ViewPassResources<'_>,
        output: SurfaceReplay,
    ) -> Result<(), WgpuRenderError> {
        let batches = record.batches.all_opaque();
        let scene_color = super::raster::opaque_scene_color(
            graph,
            !record.batches.scene_color_opaque().is_empty(),
        )?;
        self.prepare_commands(
            context,
            record,
            batches,
            DrawPass::SurfaceReplay(record.samples, output),
            (scene_color, None),
            false,
        )?;
        let bindings = self
            .color_bindings
            .as_mut()
            .ok_or(WgpuRenderError::InvalidTarget(
                "3D surface replay requires its view bindings",
            ))?;
        bindings.prepare(
            context,
            &self.pipelines,
            record,
            self.commands.iter().map(|command| command.view),
        )?;
        let attachments = attachments(
            graph,
            output,
            output.load(record.samples == MsaaSamples::Off),
        )?;
        let mut raster = begin_raster_pass(
            context.encoder,
            LABEL,
            &attachments[..output.target_count()],
            Some(depth_attachment(
                graph.read(texture::DEPTH)?.target.view,
                None,
                wgpu::StoreOp::Store,
            )),
        );
        set_viewport(&mut raster, record.view.viewport);
        raster.set_bind_group(1, &record.data.geometry, &[]);
        let mut draws = 0;
        let mut state = crate::gpu::draw::DrawState::default();
        let mut bound_view = None;
        for (command, batch) in self.commands.iter().zip(batches) {
            if bound_view != Some(command.view) {
                raster.set_bind_group(0, bindings.groups.get(command.view)?, &[]);
                bound_view = Some(command.view);
            }
            draws += command.draw_batch(&mut state, &mut raster, record, batch, false);
        }
        drop(raster);
        self.commands.clear();
        context.record_draw_calls(draws);
        Ok(())
    }

    pub(super) fn resolve_surface_replay(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &nara_render_core::ExtractedView,
        graph: ViewPassResources<'_>,
        output: SurfaceReplay,
        frame: u64,
    ) -> Result<(), WgpuRenderError> {
        let device = context.device;
        let count = output.target_count();
        let pipeline = self.surface_replay_resolve[output as usize].get_or_insert_with(|| {
            let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(LABEL),
                source: wgpu::ShaderSource::Wgsl(crate::shader::builtin::SSR_RESOLVE.into()),
            });
            let targets = [
                Some(FORMAT.into()),
                Some(FORMAT.into()),
                Some(FORMAT.into()),
            ];
            let fragment = match output {
                SurfaceReplay::Reflectance => "fs_main",
                SurfaceReplay::Normals => "fs_normal",
            };
            RasterPipeline {
                vertex: (&shader, "vs_main"),
                ..RasterPipeline::fullscreen(LABEL, &shader, fragment, &targets[..count])
            }
            .create(device)
        });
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
        let epoch = context.epoch;
        let create = || {
            bind_group_with_kind(
                device,
                BindGroupKind::PostProcess,
                LABEL,
                &pipeline.get_bind_group_layout(0),
                &entries[..=count],
            )
        };
        let group = if inputs[..=count].iter().all(Option::is_some) {
            self.surface_resolve_groups
                .get_or_create(
                    &SurfaceResolveKey {
                        epoch,
                        kind: output,
                        inputs,
                    },
                    frame,
                    create,
                )
                .clone()
        } else {
            create()
        };
        let attachments = attachments(graph, output, output.load(true))?;
        let mut pass = begin_raster_pass(context.encoder, LABEL, &attachments[..count], None);
        set_viewport(&mut pass, view.viewport);
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.draw(0..3, 0..1);
        drop(pass);
        context.record_draw_calls(1);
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
