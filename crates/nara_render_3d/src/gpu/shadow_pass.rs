use std::ops::Range;

use super::schedule::texture;
use crate::{FeatureHook, RenderFeature3dPrepare, RenderFeature3dShadowCasterView};
use nara_core::Aabb3d;
use nara_render_core::gpu::{RenderPassContext, ViewPassResources, WgpuRenderError};

use super::{
    DeviceData, DrawCommand, DrawPass, FeatureSlice, FeatureViewBase, ViewRecord, begin_depth_pass,
    frame::{PbrViewGroups, ShadowCamera},
    local_shadows, set_viewport, shadows,
};

impl DeviceData {
    pub(super) fn record_cascades(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        graph: ViewPassResources<'_>,
        feature_base: FeatureViewBase<'_>,
        features: &mut [FeatureSlice<'_>],
        metadata: &mut crate::ViewMetadata,
    ) -> Result<(), WgpuRenderError> {
        let texture = graph
            .write(texture::CSM)?
            .texture
            .ok_or(WgpuRenderError::DeviceLost)?;
        let cameras = record.data.cascades(record.view.id);
        self.prepare_shadow_commands(context, record, cameras)?;
        let views = self.shadow_view_groups(context.device, record)?;
        let mut draws = 0;
        for (layer, camera) in cameras.iter().enumerate() {
            #[cfg(feature = "debug-draw")]
            context.record_shadow_frustum(
                camera.projection.relative_to(nara_core::Vec3::ZERO),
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
            let mut feature_view = feature_base.build(context.target.format, None, None, None);
            feature_view.sample_count = 1;
            let cascade = RenderFeature3dShadowCasterView {
                camera: feature_view,
                cascade_index: layer,
                projection: camera.projection,
                resolution: texture.width(),
            };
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
                        .contains(crate::FeatureFlags::CAST_SHADOWS)
                        && f.is_active_for_view(record.view)
                })
            {
                let mut board = crate::ViewBlackboard::new(
                    metadata,
                    graph,
                    &cascade.camera,
                    feature.as_ref(),
                    index,
                    FeatureHook::ShadowPrepare,
                );
                feature.prepare_shadow_cascade(&cascade, &mut gpu, &mut board)?;
            }
            let mut pass = begin_depth_pass(context.encoder, "nara_3d_shadow_cascade", &depth);
            pass.set_bind_group(1, &record.data.geometry, &[]);
            let mut bound_view = None;
            for command in &self.shadow_commands {
                if command.visible_in & (1 << layer) != 0 {
                    let key = command.draw.view;
                    if bound_view != Some(key) {
                        pass.set_bind_group(0, views.get(key)?, &[camera.offset]);
                        bound_view = Some(key);
                    }
                    draws += command
                        .draw
                        .draw(&mut pass, record.scene, command.slots.clone());
                }
            }
            for (index, feature) in features
                .iter_mut()
                .flat_map(|stage| stage.iter_mut().enumerate())
                .filter(|(_, f)| {
                    f.descriptor()
                        .flags
                        .contains(crate::FeatureFlags::CAST_SHADOWS)
                        && f.is_active_for_view(record.view)
                })
            {
                let size = cascade.resolution;
                pass.set_viewport(0.0, 0.0, size as f32, size as f32, 0.0, 1.0);
                pass.set_scissor_rect(0, 0, size, size);
                let mut board = crate::ViewBlackboard::new(
                    metadata,
                    graph,
                    &cascade.camera,
                    feature.as_ref(),
                    index,
                    FeatureHook::ShadowDraw,
                );
                feature.shadow_cascade(&cascade, &mut pass, &mut board)?;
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
        graph: ViewPassResources<'_>,
    ) -> Result<(), WgpuRenderError> {
        let (layout, cameras) =
            record
                .data
                .local_atlas(record.view.id)
                .ok_or(WgpuRenderError::InvalidTarget(
                    "3D shadow atlas requires a tile layout",
                ))?;
        let depth = graph.write(texture::ATLAS)?.target;
        self.prepare_shadow_commands(context, record, cameras)?;
        let views = self.shadow_view_groups(context.device, record)?;
        #[cfg(feature = "debug-draw")]
        for camera in cameras {
            context.record_shadow_frustum(
                camera.projection.relative_to(nara_core::Vec3::ZERO),
                nara_core::Color::rgb(0.28, 0.75, 1.0),
            );
        }
        let mut pass = begin_depth_pass(context.encoder, "nara_3d_local_shadow_atlas", depth.view);
        pass.set_bind_group(1, &record.data.geometry, &[]);
        let mut draws = 0;
        for (index, camera) in cameras.iter().enumerate() {
            set_viewport(&mut pass, layout.tile(index as u32));
            let mut bound_view = None;
            for command in &self.shadow_commands {
                if command.visible_in & (1 << index) != 0 {
                    let key = command.draw.view;
                    if bound_view != Some(key) {
                        pass.set_bind_group(0, views.get(key)?, &[camera.offset]);
                        bound_view = Some(key);
                    }
                    draws += command
                        .draw
                        .draw(&mut pass, record.scene, command.slots.clone());
                }
            }
        }
        drop(pass);
        context.record_draw_calls(draws);
        self.shadow_commands.clear();
        Ok(())
    }

    fn shadow_view_groups(
        &self,
        device: &wgpu::Device,
        record: ViewRecord<'_>,
    ) -> Result<PbrViewGroups, WgpuRenderError> {
        let mut views = PbrViewGroups::default();
        views.prepare(
            self.shadow_commands.iter().map(|command| command.draw.view),
            |key| {
                record
                    .data
                    .camera_view(device, &self.pipelines, record.view.id, key)
            },
        )?;
        Ok(views)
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
                let slot = u32::try_from(index)
                    .ok()
                    .and_then(|slot| slot.checked_add(1).map(|end| slot..end))
                    .ok_or(WgpuRenderError::Capacity("3D shadow draw commands"))?;
                if draw.multi.is_some()
                    && let Some(previous) = self.shadow_commands.last_mut()
                    && previous.visible_in == visible_in
                    && previous.slots.end == slot.start
                {
                    let first = &record.scene.instances.draws[previous.slots.start as usize];
                    if first.multi.is_some()
                        && first.entity == draw.entity
                        && first.reflected == draw.reflected
                        && first.double_sided == draw.double_sided
                    {
                        previous.slots.end = slot.end;
                        continue;
                    }
                }
                self.shadow_commands
                    .try_reserve(1)
                    .map_err(|_| WgpuRenderError::Capacity("3D shadow draw commands"))?;
                let draw = self.command(
                    context,
                    record.mesh_draw_context(),
                    index,
                    DrawPass::Shadow,
                    (None, None),
                    false,
                )?;
                self.shadow_commands.push(ShadowCommand {
                    draw,
                    visible_in,
                    slots: slot,
                });
            }
        }
        Ok(())
    }
}

pub(super) struct ShadowCommand {
    draw: DrawCommand,
    visible_in: u64,
    slots: Range<u32>,
}

fn shadow_mask(cameras: &[ShadowCamera], bounds: Option<Aabb3d>) -> u64 {
    const _: () = assert!(local_shadows::MAX_TILES <= u64::BITS);
    cameras.iter().enumerate().fold(0, |mask, (index, camera)| {
        if bounds.is_none_or(|bounds| camera.intersects(bounds)) {
            mask | (1 << index)
        } else {
            mask
        }
    })
}
