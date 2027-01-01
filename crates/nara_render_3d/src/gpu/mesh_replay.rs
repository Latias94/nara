use super::{
    DeviceData, DrawCommand, DrawPass, ViewRecord, batch::DrawBatch,
    custom_bindings::SceneColorViews, draw::DrawState, frame::PbrViewGroups, set_viewport,
};
use crate::gpu::GpuResult;
use nara_render_core::gpu::RenderPassContext;

/// One command per direct batch or indirect run head. Interleaved transparency keeps its own cursor and binding resets.
pub(super) struct MeshReplayExecutor<'a> {
    record: ViewRecord<'a>,
    commands: &'a [DrawCommand],
    views: &'a PbrViewGroups,
}

impl DeviceData {
    pub(super) fn prepare_camera_replay<'a>(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        batches: impl IntoIterator<Item = &'a DrawBatch>,
        pass: DrawPass,
        scene_color: SceneColorViews<'_>,
    ) -> GpuResult<PbrViewGroups> {
        self.prepare_camera_replay_filtered(context, record, batches, pass, scene_color, |_| true)
    }

    pub(super) fn prepare_camera_replay_filtered<'a>(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        batches: impl IntoIterator<Item = &'a DrawBatch>,
        pass: DrawPass,
        scene_color: SceneColorViews<'_>,
        keep_cpu_slot: impl Fn(u32) -> bool,
    ) -> GpuResult<PbrViewGroups> {
        self.prepare_commands_filtered(context, record, batches, pass, scene_color, keep_cpu_slot)?;
        let mut views = PbrViewGroups::default();
        views.prepare(self.commands.iter().flat_map(|c| c.views()), |key| {
            record
                .data
                .camera_view(context.device, &self.pipelines, record.view.id, key)
        })?;
        Ok(views)
    }

    pub(super) fn finish_replay(&mut self, context: &mut RenderPassContext<'_>, draws: usize) {
        self.commands.clear();
        context.record_draw_calls(draws);
    }
}

impl<'a> MeshReplayExecutor<'a> {
    pub(super) fn begin(
        pass: &mut wgpu::RenderPass<'_>,
        record: ViewRecord<'a>,
        commands: &'a [DrawCommand],
        views: &'a PbrViewGroups,
    ) -> Self {
        set_viewport(pass, record.view.viewport);
        Self {
            record,
            commands,
            views,
        }
    }

    pub(super) fn draw_batches<'b>(
        self,
        pass: &mut wgpu::RenderPass<'_>,
        batches: impl IntoIterator<Item = &'b DrawBatch>,
    ) -> GpuResult<usize> {
        let record = self.record;
        let views = self.views;
        self.draw_with(pass, batches, |command, state, pass, batch| {
            command.draw_batch(state, pass, record, batch, false, views)
        })
    }

    pub(super) fn draw_with<'b>(
        self,
        pass: &mut wgpu::RenderPass<'_>,
        batches: impl IntoIterator<Item = &'b DrawBatch>,
        mut draw: impl FnMut(
            &'a DrawCommand,
            &mut DrawState<'a>,
            &mut wgpu::RenderPass<'_>,
            &DrawBatch,
        ) -> GpuResult<usize>,
    ) -> GpuResult<usize> {
        pass.set_bind_group(1, self.record.data.geometry.as_ref(), &[]);
        let mut state = DrawState::resume(self.record);
        let mut draws = 0;
        let mut batches = batches.into_iter();
        let mut next = 0;
        for command in self.commands {
            let batch = batches
                .nth(command.batch - next)
                .ok_or_else(super::gpu_driven::missing_cull_data)?;
            next = command.batch + 1;
            if let Some(view_key) = command.view(0) {
                state.bind_view(pass, self.views, view_key)?;
            }
            draws += draw(command, &mut state, pass, batch)?;
        }
        state.finish(pass, self.record);
        Ok(draws)
    }
}
