//! Camera culling, depth pyramid construction and occlusion recovery.
use super::*;

fn hiz_output() -> wgpu::BindGroupLayoutEntry {
    use nara_render_core::gpu::LayoutEntries as L;
    L(wgpu::ShaderStages::COMPUTE).at(
        3,
        L::storage_texture(
            wgpu::StorageTextureAccess::WriteOnly,
            wgpu::TextureFormat::R32Float,
            wgpu::TextureViewDimension::D2,
        ),
    )
}

pub(in crate::gpu) fn hiz_storage(
    gpu: &GpuContext,
) -> Result<(), crate::gpu::pipeline::PipelineSkip3d> {
    use crate::gpu::binding_budget::{formats, storage};
    storage(&[hiz_output()], |f| formats(gpu, f))
}

pub(super) fn requirements(index: usize) -> PipelineRequirements {
    use nara_render_core::{gpu::LayoutEntries as L, shader::builtin::*};
    // Mirror core HizPipelines' sparse seed and reduction layouts.
    use wgpu::TextureViewDimension::D2;
    let l = L(wgpu::ShaderStages::COMPUTE);
    let out = hiz_output();
    if index == 6 {
        let input = L::sampled(
            wgpu::TextureSampleType::Float { filterable: false },
            D2,
            false,
        );
        compute(
            &[l.at(2, input), out],
            DEPTH_PYRAMID_REDUCE_WORKGROUP_SIZE,
            0,
        )
    } else {
        let size = [
            DEPTH_PYRAMID_SEED_WORKGROUP_SIZE,
            DEPTH_PYRAMID_SEED_MSAA_WORKGROUP_SIZE,
        ][index - 4];
        compute(
            &[
                l.at((index - 4) as u32, L::depth(D2, index == 5)),
                out,
                l.at(4, L::uniform::<[u32; 2]>(false)),
            ],
            size,
            0,
        )
    }
}

impl GpuDriven {
    /// Runs the first-pass main-view frustum and Hi-Z occlusion cull dispatch.
    pub(in crate::gpu) fn cull_main(
        &mut self,
        context: &mut RenderPassContext<'_>,
        (view, multisampled, camera_origin_exempt): (&ExtractedView, bool, bool),
        fallback_clip: impl FnOnce() -> Mat4,
        fallback_origin: impl FnOnce() -> Vec3,
        fill: impl FnOnce(
            &mut RenderPassContext<'_>,
            &mut CullScratch,
            &mut MeshPool,
            &mut Vec<MegaIndirectRun>,
        ) -> GpuResult,
    ) -> GpuResult {
        let layout = self.command_layout();
        let device = context.device;
        let (cull, hiz) = self.pipelines.get_or_insert_with(|| {
            let cache = context.pipeline_cache();
            (
                CullPipeline::new(device, cache),
                HizPipelines::new(device, cache),
            )
        });
        let key = HistoryKey {
            camera_origin_exempt,
            source: context.frame.source_generation(),
            camera: view.camera_entity,
            viewport: view.viewport,
            extent: context.target.extent,
            multisampled,
        };
        let stamp = context.frame.presentation_stamp();
        let extent = key.viewport.extent();
        let view_key = (context.frame.target().logical_id(), view.id);
        let recorded = self
            .views
            .recording(&view_key)
            .and_then(|entry| entry.recorded);
        let entry = self.views.prepare(
            view_key,
            stamp,
            |entry| entry.pyramid.as_ref().is_some_and(|p| p.extent == extent),
            || CullView {
                recorded,
                ..Default::default()
            },
        );
        let metadata = context.view_frame_context_3d(view.id).copied();
        let basis = if camera_origin_exempt {
            [0.0; 3]
        } else {
            context.frame.world_origin_offset()
        };
        let clip = metadata.map_or_else(fallback_clip, |metadata| metadata.view_proj);
        if entry
            .pyramid
            .as_ref()
            .is_none_or(|pyramid| pyramid.extent != extent)
        {
            entry.history.previous = None;
            entry.lod_history.reset();
            entry.pyramid = Some(DepthPyramid::new(context, hiz, extent));
        }
        let reset_geometry = metadata.is_some_and(|metadata| metadata.temporal.reset_geometry);
        let previous_clip = if reset_geometry {
            None
        } else {
            entry.history.previous_clip(key, basis)
        };
        let pyramid = entry.pyramid.as_ref().ok_or(missing_cull_data())?;
        let camera_origin = metadata.map_or_else(fallback_origin, |data| data.camera_position);
        fill(context, &mut self.scratch, &mut self.pool, &mut entry.runs)?;
        let instance_count = self.scratch.bounds.len() as u32;
        let slot_stride = self.scratch.slot_stride;
        let argument_count = self.scratch.argument_count();
        let layout_signature = self.scratch.layout_signature;
        let (buffers, history_reset) = CullBuffers::fit(
            &mut entry.buffers,
            context,
            instance_count,
            slot_stride,
            argument_count,
            layout,
        )?;
        let buffer_generation = buffers.lod_history_generation;
        if history_reset {
            // Reallocation replaces the GPU buffer with zero-initialized memory immediately,
            // so even if this frame aborts before submission the previous published history is gone.
            entry.lod_history.invalidate_buffer();
        }
        let lod_history_valid = !history_reset
            && !reset_geometry
            && previous_clip.is_some()
            && entry
                .lod_history
                .is_valid(key, layout_signature, buffer_generation);
        buffers.upload(
            context,
            &self.scratch,
            Params::new(
                key.viewport,
                clip,
                (previous_clip, lod_history_valid),
                (self.multi_draw, self.shared_first_instance),
                camera_origin,
                self.config.resolved_min_screen_pixels(),
                (instance_count, argument_count, slot_stride),
            ),
        );
        if layout == CommandLayout::RunCounts && !entry.runs.is_empty() {
            RunBuffer::upload(
                &mut buffers.runs,
                context,
                cull.run_pipeline(device),
                &buffers.params.buffer,
                &buffers.arguments,
                &entry.runs,
                &mut self.run_rows,
            );
        } else {
            buffers.runs = None;
        }
        buffers.bind(device, cull, &pyramid.view);
        context.record_scope("3d.cull.pass1", |context| {
            cull.dispatch(context, buffers, (instance_count, argument_count), false)
        })?;
        entry.instance_count = instance_count;
        entry.slot_stride = slot_stride;
        entry.argument_count = argument_count;
        entry.history.pending = Some((stamp, History { key, clip, basis }));
        entry.lod_history.pending = Some((stamp, key, layout_signature, buffer_generation));
        if let Some((_, stats)) = &mut entry.recorded {
            stats.hiz_pass1_active = previous_clip.is_some();
        }
        Ok(())
    }

    pub(in crate::gpu) fn record_hiz(
        &mut self,
        context: &mut RenderPassContext<'_>,
        id: RenderViewId,
        (depth, residency): (RenderTargetView<'_>, Option<GpuAllocationId>),
        multisampled: bool,
    ) -> GpuResult {
        let entry = self
            .views
            .get_mut(&(context.frame.target().logical_id(), id))
            .ok_or(missing_cull_data())?;
        let (_, hiz) = self.pipelines.as_ref().ok_or(missing_cull_data())?;
        let buffers = entry.buffers.as_ref().ok_or(missing_cull_data())?;
        let pyramid = entry.pyramid.as_mut().ok_or(missing_cull_data())?;
        context.record_scope("3d.hiz.downsample", |context| {
            pyramid.record(
                context,
                hiz,
                (depth.view, residency),
                multisampled,
                &buffers.params.buffer,
            )
        });
        Ok(())
    }

    pub(in crate::gpu) fn recover(
        &mut self,
        context: &mut RenderPassContext<'_>,
        id: RenderViewId,
    ) -> GpuResult {
        let (cull, _) = self.pipelines.as_ref().ok_or(missing_cull_data())?;
        let entry = self
            .views
            .get_mut(&(context.frame.target().logical_id(), id))
            .ok_or(missing_cull_data())?;
        let buffers = entry.buffers.as_ref().ok_or(missing_cull_data())?;
        context.record_scope("3d.cull.recover", |context| {
            cull.dispatch(
                context,
                buffers,
                (entry.instance_count, entry.argument_count),
                true,
            )
        })?;
        if let Some((_, stats)) = &mut entry.recorded {
            stats.hiz_pass2_active = true;
        }
        Ok(())
    }

    pub(in crate::gpu) fn has_previous(
        &self,
        context: &RenderPassContext<'_>,
        id: RenderViewId,
    ) -> bool {
        self.recorded_view(context, id).is_ok_and(|entry| {
            entry
                .recorded
                .is_some_and(|(_, stats)| stats.hiz_pass1_active)
        })
    }

    pub(super) fn recorded_view(
        &self,
        context: &RenderPassContext<'_>,
        id: RenderViewId,
    ) -> GpuResult<&CullView> {
        self.views
            .recording(&(context.frame.target().logical_id(), id))
            .ok_or(missing_cull_data())
    }
}
