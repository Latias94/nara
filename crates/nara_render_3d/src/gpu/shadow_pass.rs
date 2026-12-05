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
        let cameras = record.data.cascades(record.view.id);
        self.prepare_shadow_commands(context, record, cameras)?;
        let mut draws = 0;
        for (layer, camera) in cameras.iter().enumerate() {
            #[cfg(feature = "debug-draw")]
            context.record_shadow_frustum(
                camera.world_to_clip,
                nara_core::Color::rgb(1.0, 0.52, 0.14),
            );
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
                if command.visible_in & (1 << layer) != 0 {
                    draws += command.draw.draw_one(&mut pass, record.scene);
                }
            }
        }
        context.record_draw_calls(draws);
        self.shadow_commands.clear();
        Ok(())
    }

    pub(super) fn record_atlas(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        graph: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let (layout, cameras) =
            record
                .data
                .local_atlas(record.view.id)
                .ok_or(WgpuRenderError::InvalidTarget(
                    "3D shadow atlas requires a tile layout",
                ))?;
        let depth = graph.write(0)?.target;
        let camera_group = shadow_camera(record)?;
        self.prepare_shadow_commands(context, record, cameras)?;
        #[cfg(feature = "debug-draw")]
        for camera in cameras {
            context.record_shadow_frustum(
                camera.world_to_clip,
                nara_core::Color::rgb(0.28, 0.75, 1.0),
            );
        }
        let mut pass = begin_depth_pass(context.encoder, "nara_3d_local_shadow_atlas", depth.view);
        pass.set_bind_group(1, &record.data.geometry, &[]);
        let mut draws = 0;
        for (index, camera) in cameras.iter().enumerate() {
            set_viewport(&mut pass, layout.tile(index as u32));
            pass.set_bind_group(0, camera_group, &[camera.offset]);
            for command in &self.shadow_commands {
                if command.visible_in & (1 << index) != 0 {
                    draws += command.draw.draw_one(&mut pass, record.scene);
                }
            }
        }
        drop(pass);
        context.record_draw_calls(draws);
        self.shadow_commands.clear();
        Ok(())
    }

    fn prepare_shadow_commands(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        cameras: &[ShadowCamera],
    ) -> Result<(), WgpuRenderError> {
        self.shadow_commands.clear();
        for &index in &record.scene.instances.order {
            let draw = &record.scene.instances.draws[index];
            if !record.batches.layers.intersects(draw.layers)
                || !shadows::casts_shadow(record.scene, draw)
            {
                continue;
            }
            let visible_in = shadow_mask(cameras, draw.bounds);
            if visible_in != 0 {
                self.shadow_commands
                    .try_reserve(1)
                    .map_err(|_| WgpuRenderError::Capacity("3D shadow draw commands"))?;
                let draw =
                    self.command(context, record.scene, index, record.frame, DrawPass::Shadow)?;
                self.shadow_commands
                    .push(ShadowCommand { draw, visible_in });
            }
        }
        Ok(())
    }
}

pub(super) struct ShadowCommand {
    draw: DrawCommand,
    visible_in: u64,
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
