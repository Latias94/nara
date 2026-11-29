use nara_core::Aabb3d;
use nara_render_core::gpu::{GraphPass, RenderPassContext, WgpuRenderError};

use super::{
    DeviceData, DrawCommand, DrawPass, ViewRecord, begin_depth_pass, frame::ShadowCamera,
    local_shadows, set_viewport, shadows,
};

impl DeviceData {
    pub(super) fn record_cascades(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        graph: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let texture = graph.write(0)?.texture.ok_or(WgpuRenderError::DeviceLost)?;
        let camera_group = shadow_camera(record)?;
        self.prepare_shadow_commands(context, record)?;
        for (layer, camera) in record.data.cascades(record.view.id).iter().enumerate() {
            let depth = texture.create_view(&wgpu::TextureViewDescriptor {
                label: Some("nara_3d_shadow_layer"),
                dimension: Some(wgpu::TextureViewDimension::D2),
                aspect: wgpu::TextureAspect::DepthOnly,
                base_array_layer: layer as u32,
                array_layer_count: Some(1),
                ..Default::default()
            });
            let mut pass = begin_depth_pass(context.encoder, "nara_3d_shadow_cascade", &depth);
            pass.set_bind_group(0, camera_group, &[camera.offset]);
            pass.set_bind_group(1, &record.data.geometry, &[]);
            for command in &self.shadow_commands {
                if command.cascade_mask & (1 << layer) != 0 {
                    command.draw.draw_one(&mut pass, record.scene);
                }
            }
        }
        if record.data.local_atlas.is_none() {
            self.shadow_commands.clear();
        }
        Ok(())
    }

    pub(super) fn record_atlas(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        graph: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let layout = record
            .data
            .local_atlas
            .ok_or(WgpuRenderError::InvalidTarget(
                "3D shadow atlas requires a tile layout",
            ))?;
        let depth = graph.write(0)?.target;
        let camera_group = shadow_camera(record)?;
        if record.data.cascades(record.view.id).is_empty() {
            self.prepare_shadow_commands(context, record)?;
        }
        let mut pass = begin_depth_pass(context.encoder, "nara_3d_local_shadow_atlas", depth.view);
        pass.set_bind_group(1, &record.data.geometry, &[]);
        for (index, camera) in record.data.local_shadows().iter().enumerate() {
            set_viewport(&mut pass, layout.tile(index as u32));
            pass.set_bind_group(0, camera_group, &[camera.offset]);
            for command in &self.shadow_commands {
                if command.local_mask & (1 << index) != 0 {
                    command.draw.draw_one(&mut pass, record.scene);
                }
            }
        }
        drop(pass);
        self.shadow_commands.clear();
        Ok(())
    }

    fn prepare_shadow_commands(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
    ) -> Result<(), WgpuRenderError> {
        self.shadow_commands.clear();
        let cascades = record.data.cascades(record.view.id);
        let local = record.data.local_shadows();
        for (index, draw) in record.scene.draws.iter().enumerate() {
            if !shadows::casts_shadow(record.scene, draw) {
                continue;
            }
            let cascade_mask = shadow_mask(cascades, draw.bounds);
            let local_mask = shadow_mask(local, draw.bounds);
            if cascade_mask | local_mask != 0 {
                self.shadow_commands
                    .try_reserve(1)
                    .map_err(|_| WgpuRenderError::Capacity("3D shadow draw commands"))?;
                let draw =
                    self.command(context, record.scene, index, record.frame, DrawPass::Shadow)?;
                self.shadow_commands.push(ShadowCommand {
                    draw,
                    cascade_mask,
                    local_mask,
                });
            }
        }
        Ok(())
    }
}

pub(super) struct ShadowCommand {
    draw: DrawCommand,
    cascade_mask: u64,
    local_mask: u64,
}

fn shadow_camera(record: ViewRecord<'_>) -> Result<&wgpu::BindGroup, WgpuRenderError> {
    record
        .data
        .shadow_camera
        .as_ref()
        .ok_or(WgpuRenderError::InvalidTarget(
            "3D shadow pass requires light camera bindings",
        ))
}

fn shadow_mask(cameras: &[ShadowCamera], bounds: Option<Aabb3d>) -> u64 {
    const _: () = assert!(local_shadows::MAX_TILES <= u64::BITS);
    cameras.iter().enumerate().fold(0, |mask, (index, camera)| {
        if bounds.is_none_or(|bounds| camera.frustum.intersects_aabb(bounds)) {
            mask | (1 << index)
        } else {
            mask
        }
    })
}
