use super::*;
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
    ) -> Result<(), WgpuRenderError> {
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
        let views = self.prepare_camera_replay(
            context,
            record,
            recorded.clone(),
            DrawPass::Depth(
                record.samples,
                record.batches.shading == CameraShading3d::Wireframe,
            ),
            (None, None),
        )?;

        let mut features = features.map(|(base, features, metadata)| {
            let view = base.build(context.target.format, None, None, None);
            (base.active_cascades.is_some(), view, features, metadata)
        });
        if let Some((has_csm, view, features, metadata)) = &mut features {
            let mut gpu = RenderFeature3dPrepare {
                context,
                scratch: None,
                scene_lighting_layout: None,
            };
            for (index, feature) in features
                .iter_mut()
                .flat_map(|stage| stage.iter_mut().enumerate())
                .filter(|(_, f)| {
                    f.descriptor()
                        .flags
                        .contains(crate::FeatureFlags::DEPTH_PREPASS)
                        && schedule::feature_active(f.as_ref(), view.view, *has_csm)
                })
            {
                let mut board = ViewBlackboard::new(
                    metadata,
                    graph,
                    view,
                    feature.as_ref(),
                    index,
                    FeatureHook::DepthPrepare,
                );
                feature.prepare_depth_prepass(&mut gpu, &mut board)?;
            }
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
        let mut pass = begin_depth_pass_with_load(context.encoder, label, depth.view, load);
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
                let slots = &record.draw_indices
                    [batch.instances.start as usize..batch.instances.end as usize];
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
            } else {
                draws += command.draw_batch(state, pass, record, batch, recovery);
            }
            draws
        })?;
        if let Some((has_csm, view, features, metadata)) = features {
            for (index, feature) in features
                .iter_mut()
                .flat_map(|stage| stage.iter_mut().enumerate())
                .filter(|(_, f)| {
                    f.descriptor()
                        .flags
                        .contains(crate::FeatureFlags::DEPTH_PREPASS)
                        && schedule::feature_active(f.as_ref(), view.view, has_csm)
                })
            {
                set_viewport(&mut pass, view.viewport);
                let mut board = ViewBlackboard::new(
                    metadata,
                    graph,
                    &view,
                    feature.as_ref(),
                    index,
                    FeatureHook::DepthDraw,
                );
                feature.depth_prepass(&mut pass, &mut board)?;
            }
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
    ) -> Result<(), WgpuRenderError> {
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
        let scene_color = graph.read(super::texture::OPAQUE_COLOR).ok();
        let views = self.prepare_camera_replay(
            context,
            record,
            batches,
            DrawPass::Outline(record.samples),
            (scene_color, None),
        )?;

        let mut pass = attachments.begin(context.encoder, "nara_3d_outline_mask");
        let executor = MeshReplayExecutor::begin(&mut pass, record, &self.commands, &views);
        let draws = executor.draw_with(&mut pass, batches, |command, state, pass, batch| {
            command.draw(state, pass, record.scene, batch.instances.clone())
        })?;
        drop(pass);
        self.finish_replay(context, draws);
        Ok(())
    }
}
