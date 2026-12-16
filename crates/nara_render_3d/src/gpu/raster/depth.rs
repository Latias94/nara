use super::*;
use crate::gpu::begin_depth_pass_with_load;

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
        self.prepare_commands(
            context,
            record,
            recorded.clone(),
            DrawPass::Depth(
                record.samples,
                record.batches.shading == CameraShading3d::Wireframe,
            ),
            (None, None),
        )?;
        let views = self.depth_view_groups(context.device, record)?;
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
        set_viewport(&mut pass, record.view.viewport);
        let mut draws = 0;
        if let Some(pipeline) = clear {
            pass.set_pipeline(pipeline);
            pass.draw(0..3, 0..1);
            draws += 1;
        }
        pass.set_bind_group(1, &record.data.geometry, &[]);

        let mut state = crate::gpu::draw::DrawState::default();
        let mut bound_view = None;
        for (command, batch) in self.commands.iter().zip(recorded) {
            if bound_view != Some(command.view) {
                pass.set_bind_group(0, views.get(command.view)?, &[]);
                bound_view = Some(command.view);
            }
            if exclusions_only {
                let slots = &record.draw_indices
                    [batch.instances.start as usize..batch.instances.end as usize];
                let excludes =
                    |slot: u32| record.scene.instances.draws[slot as usize].no_decal_receiver;
                let mut start = batch.instances.start;
                for run in slots.chunk_by(|&a, &b| excludes(a) == excludes(b)) {
                    let end = start + run.len() as u32;
                    if excludes(run[0]) {
                        draws += command.draw(&mut state, &mut pass, record.scene, start..end);
                    }
                    start = end;
                }
            } else {
                draws += command.draw_batch(&mut state, &mut pass, record, batch, recovery);
            }
        }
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
        context.record_draw_calls(draws);
        self.commands.clear();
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
        self.prepare_commands(
            context,
            record,
            batches,
            DrawPass::Outline(record.samples),
            (scene_color, None),
        )?;
        let views = self.depth_view_groups(context.device, record)?;
        let mut pass = attachments.begin(context.encoder, "nara_3d_outline_mask");
        set_viewport(&mut pass, record.view.viewport);
        pass.set_bind_group(1, &record.data.geometry, &[]);
        let mut draws = 0;
        let mut state = crate::gpu::draw::DrawState::default();
        let mut bound_view = None;
        for (command, batch) in self.commands.iter().zip(batches) {
            if bound_view != Some(command.view) {
                pass.set_bind_group(0, views.get(command.view)?, &[]);
                bound_view = Some(command.view);
            }
            draws += command.draw(&mut state, &mut pass, record.scene, batch.instances.clone());
        }
        drop(pass);
        context.record_draw_calls(draws);
        self.commands.clear();
        Ok(())
    }

    fn depth_view_groups(
        &self,
        device: &wgpu::Device,
        record: ViewRecord<'_>,
    ) -> Result<PbrViewGroups, WgpuRenderError> {
        let mut views = PbrViewGroups::default();
        views.prepare(self.commands.iter().map(|command| command.view), |key| {
            record
                .data
                .camera_view(device, &self.pipelines, record.view.id, key)
        })?;
        Ok(views)
    }
}
