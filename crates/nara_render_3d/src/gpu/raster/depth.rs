use super::*;
use crate::gpu::GpuResult;
use crate::gpu::begin_depth_pass_with_load;
use crate::gpu::mesh_replay::MeshReplayExecutor;

pub(in crate::gpu) enum DepthPhase<'a> {
    Main(Option<&'a wgpu::RenderPipeline>),
    Recovery,
    DecalExclusions,
}

impl DeviceData {
    pub(in crate::gpu) fn record_depth(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        graph: ViewPassResources<'_>,
        phase: DepthPhase<'_>,
        features: Option<(
            FeatureViewBase<'_>,
            &mut [FeatureSlice<'_>],
            &mut ViewMetadata,
        )>,
    ) -> GpuResult {
        let batches = record.batches.opaque();
        let recovery = matches!(phase, DepthPhase::Recovery);
        let exclusions_only = matches!(phase, DepthPhase::DecalExclusions);
        let clear = match phase {
            DepthPhase::Main(clear) => clear,
            _ => None,
        };
        let depth = graph
            .write(if matches!(phase, DepthPhase::DecalExclusions) {
                super::texture::DECAL_EXCLUSIONS
            } else {
                super::texture::DEPTH
            })?
            .target;
        let recorded = batches.iter().filter(|batch| {
            (!recovery || batch.indirect.is_some())
                && (!exclusions_only
                    || batch.has_decal_exclusions(record.scene, record.draw_indices))
        });
        let depth_pass = DrawPass::Depth(
            record.samples,
            record.batches.shading == CameraShading3d::Wireframe,
        );
        let views = if exclusions_only {
            self.prepare_camera_replay_filtered(
                context,
                record,
                recorded.clone(),
                depth_pass,
                (None, None),
                |slot| record.scene.instances.draws[slot as usize].no_decal_receiver,
            )?
        } else {
            self.prepare_camera_replay(context, record, recorded.clone(), depth_pass, (None, None))?
        };

        let camera = features
            .as_ref()
            .map(|(base, _, _)| base.build(context.target.format, None, None, None));
        let active = |_: usize, f: &dyn RenderFeature3d| {
            f.descriptor()
                .flags
                .contains(crate::FeatureFlags::DEPTH_PREPASS)
                && schedule::feature_active(
                    f,
                    record.view,
                    record.batches.shadows.cascades.is_some(),
                )
        };
        let mut operation =
            features
                .zip(camera.as_ref())
                .map(|((_, features, metadata), camera)| FeatureOperation {
                    features,
                    metadata,
                    graph,
                    camera,
                });
        if let Some(op) = &mut operation {
            let mut gpu = crate::gpu::record::feature_prepare(context);
            op.visit(FeatureHook::DepthPrepare, active, |f, board| {
                f.prepare_depth_prepass(&mut gpu, board)
            })?;
        }
        let load = if clear.is_some() || recovery {
            wgpu::LoadOp::Load
        } else {
            wgpu::LoadOp::Clear(0.0)
        };
        let label = if recovery {
            "nara_3d_depth_recover"
        } else {
            "nara_3d_depth_prepass"
        };
        let mut pass = begin_depth_pass_with_load(context, label, depth.view, load);
        let executor = MeshReplayExecutor::begin(&mut pass, record, &self.commands, &views);
        let mut draws = 0;
        if let Some(pipeline) = clear {
            pass.set_pipeline(pipeline);
            pass.draw(0..3, 0..1);
            draws += 1;
        }
        draws += executor.draw_with(&mut pass, recorded, |command, state, pass, batch| {
            let mut draws = 0;
            if exclusions_only {
                if let Some(cpu) = &command.cpu {
                    draws += cpu.draw(
                        command,
                        state,
                        pass,
                        &record.scene.instances.draws[batch.draw].mesh.0,
                        &views,
                    )?;
                } else {
                    let slots = batch.slots(record.draw_indices);
                    let excludes =
                        |slot: u32| record.scene.instances.draws[slot as usize].no_decal_receiver;
                    let mut start = batch.instances.start;
                    for run in slots.chunk_by(|&a, &b| excludes(a) == excludes(b)) {
                        let end = start + run.len() as u32;
                        if excludes(run[0]) {
                            draws += command.draw(state, pass, record.scene, start..end);
                        }
                        start = end;
                    }
                }
            } else {
                draws += command.draw_batch(state, pass, record, batch, recovery, &views)?;
            }
            Ok(draws)
        })?;
        if let Some(mut op) = operation {
            op.visit(FeatureHook::DepthDraw, active, |f, board| {
                set_viewport(&mut pass, record.view.viewport);
                f.depth_prepass(&mut pass, board)
            })?;
        }
        drop(pass);
        self.finish_replay(context, draws);
        Ok(())
    }

    pub(in crate::gpu) fn record_outline(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        graph: ViewPassResources<'_>,
        first: bool,
    ) -> GpuResult {
        let batches = &record.batches.outlines;
        let load = if first {
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
        } else {
            wgpu::LoadOp::Load
        };
        let attachments = ColorAttachments::new(
            graph,
            record.samples == MsaaSamples::X4,
            load,
            false,
            super::OpaqueMrt::COLOR,
        )?;
        debug_assert_eq!(
            attachments
                .color
                .view
                .texture()
                .usage()
                .contains(wgpu::TextureUsages::TRANSIENT_ATTACHMENT),
            graph.attachment_eligible_for_memoryless(texture::COLOR),
        );
        let scene_color = graph.read(super::texture::OPAQUE_COLOR).ok();
        let views = self.prepare_camera_replay(
            context,
            record,
            batches,
            DrawPass::Outline(record.samples),
            (scene_color, None),
        )?;

        let mut pass = attachments.begin(context, "nara_3d_outline_mask");
        let executor = MeshReplayExecutor::begin(&mut pass, record, &self.commands, &views);
        let draws = executor.draw_with(&mut pass, batches, |command, state, pass, batch| {
            Ok(command.draw(state, pass, record.scene, batch.instances.clone()))
        })?;
        drop(pass);
        self.finish_replay(context, draws);
        Ok(())
    }

    pub(in crate::gpu) fn record_bloom_mask(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        graph: ViewPassResources<'_>,
        first: bool,
    ) -> GpuResult {
        let batches = &record.batches.bloom_masks;
        let load = if first {
            wgpu::LoadOp::Clear(wgpu::Color::WHITE)
        } else {
            wgpu::LoadOp::Load
        };
        let attachments =
            ColorAttachments::new(graph, false, load, false, super::OpaqueMrt::COLOR)?;
        debug_assert_eq!(
            attachments
                .color
                .view
                .texture()
                .usage()
                .contains(wgpu::TextureUsages::TRANSIENT_ATTACHMENT),
            graph.attachment_eligible_for_memoryless(texture::COLOR),
        );
        let scene_color = graph.read(super::texture::OPAQUE_COLOR).ok();
        let is_outline = |batch: &crate::gpu::batch::DrawBatch| {
            crate::gpu::draw::has_mtoon_outline_draw(record.scene, record.batches.shading, batch)
        };
        let outline_replay = if crate::gpu::batch::draws_mtoon_outlines(record.batches.shading)
            && batches.iter().any(is_outline)
        {
            let views = self.prepare_camera_replay(
                context,
                record,
                batches.iter().filter(|batch| is_outline(batch)),
                DrawPass::BloomMask(record.samples, true),
                (scene_color, None),
            )?;
            Some((std::mem::take(&mut self.commands), views))
        } else {
            None
        };
        let views = self.prepare_camera_replay(
            context,
            record,
            batches,
            DrawPass::BloomMask(record.samples, false),
            (scene_color, None),
        )?;

        let mut pass = attachments.begin(context, "nara_3d_bloom_mask");
        let mut draws = MeshReplayExecutor::begin(&mut pass, record, &self.commands, &views)
            .draw_batches(&mut pass, batches)?;
        if let Some((outline_commands, outline_views)) = &outline_replay {
            draws += MeshReplayExecutor::begin(&mut pass, record, outline_commands, outline_views)
                .draw_batches(&mut pass, batches.iter().filter(|batch| is_outline(batch)))?;
        }
        drop(pass);
        self.finish_replay(context, draws);
        Ok(())
    }
}
