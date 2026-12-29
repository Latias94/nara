use super::{
    DeviceData, DrawCommand, DrawPass, ViewRecord, batch::DrawBatch,
    custom_bindings::SceneColorViews, draw::DrawState, frame::PbrViewGroups, set_viewport,
};
use nara_render_core::gpu::{RenderPassContext, WgpuRenderError};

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
    ) -> Result<PbrViewGroups, WgpuRenderError> {
        self.prepare_commands(context, record, batches, pass, scene_color)?;
        let mut views = PbrViewGroups::default();
        views.prepare(self.commands.iter().map(|c| c.view), |key| {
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

    pub(super) fn draw_batches(
        self,
        pass: &mut wgpu::RenderPass<'_>,
        batches: &[DrawBatch],
    ) -> Result<usize, WgpuRenderError> {
        let record = self.record;
        self.draw_with(pass, batches, |command, state, pass, batch| {
            command.draw_batch(state, pass, record, batch, false)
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
        ) -> usize,
    ) -> Result<usize, WgpuRenderError> {
        pass.set_bind_group(1, &self.record.data.geometry, &[]);
        let mut state = DrawState::resume(self.record);
        let mut bound_view = None;
        let mut draws = 0;
        let mut batches = batches.into_iter();
        let mut next = 0;
        for command in self.commands {
            let batch = batches
                .nth(command.batch - next)
                .ok_or_else(super::gpu_driven::missing_cull_data)?;
            next = command.batch + 1;
            if bound_view != Some(command.view) {
                pass.set_bind_group(0, self.views.get(command.view)?, &[]);
                bound_view = Some(command.view);
            }
            draws += draw(command, &mut state, pass, batch);
        }
        state.finish(pass, self.record);
        Ok(draws)
    }
}
