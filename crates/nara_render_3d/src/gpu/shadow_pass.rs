use std::ops::Range;

use super::schedule::texture;
use crate::render_feature::RenderFeature3dLocalShadowView;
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
        let attachment = graph.write(texture::CSM)?;
        let texture = attachment.texture.ok_or(WgpuRenderError::DeviceLost)?;
        let id = attachment
            .allocation_id
            .ok_or(WgpuRenderError::DeviceLost)?;
        self.shadow_layers.retain(|(id, _), _| id.is_live());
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
            let depth = self
                .shadow_layers
                .entry((id, layer as u32))
                .or_insert_with(|| {
                    texture.create_view(&wgpu::TextureViewDescriptor {
                        label: Some("nara_3d_shadow_layer"),
                        dimension: Some(wgpu::TextureViewDimension::D2),
                        aspect: wgpu::TextureAspect::DepthOnly,
                        base_array_layer: layer as u32,
                        array_layer_count: Some(1),
                        ..Default::default()
                    })
                });
            let mut feature_view = feature_base.build(context.target.format, None, None, None);
            feature_view.sample_count = 1;
            let cascade = RenderFeature3dShadowCasterView {
                camera: feature_view,
                cascade_index: layer,
                projection: camera.projection,
                resolution: texture.width(),
                tile: None,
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
            let mut pass = begin_depth_pass(context.encoder, "nara_3d_shadow_cascade", depth);
            pass.set_bind_group(1, &record.data.geometry, &[]);
            let mut bound_view = None;
            for command in &self.shadow_commands {
                if command.visible_in & (1 << layer) != 0 {
                    let key = command.draw.view;
                    if bound_view != Some(key) {
                        pass.set_bind_group(0, views.get(key)?, &[camera.offset]);
                        bound_view = Some(key);
                    }
                    draws += command.draw.draw_lod(
                        &mut pass,
                        record.scene,
                        command.slots.clone(),
                        cascade_lod(
                            command.base_lod,
                            layer,
                            record.scene.shadow_config.cascade_lod_bias,
                        ),
                    );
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
        feature_base: FeatureViewBase<'_>,
        features: &mut [FeatureSlice<'_>],
        metadata: &mut crate::ViewMetadata,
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
        let make_tile = |index: usize, camera: &ShadowCamera, format| {
            let viewport = layout.tile(index as u32);
            let mut view = feature_base.build(format, None, None, None);
            view.sample_count = 1;
            RenderFeature3dLocalShadowView {
                camera: view,
                cascade_index: index,
                projection: camera.projection,
                resolution: viewport.physical_width,
                tile: Some(viewport),
            }
        };
        let has_csm = !record.data.cascades(record.view.id).is_empty();
        let active = |feature: &dyn crate::RenderFeature3d| {
            feature
                .descriptor()
                .flags
                .contains(crate::FeatureFlags::CAST_LOCAL_SHADOWS)
                && super::schedule::feature_active(feature, record.view, has_csm)
        };
        let format = context.target.format;
        for (index, camera) in cameras.iter().enumerate() {
            for stage in features.iter_mut() {
                for (feature_index, feature) in stage
                    .iter_mut()
                    .enumerate()
                    .filter(|(_, f)| active(f.as_ref()))
                {
                    let tile = make_tile(index, camera, format);
                    let mut board = crate::ViewBlackboard::new(
                        metadata,
                        graph,
                        &tile.camera,
                        feature.as_ref(),
                        feature_index,
                        FeatureHook::LocalShadow,
                    );
                    let mut gpu = RenderFeature3dPrepare {
                        context,
                        scratch: None,
                        scene_lighting_layout: None,
                    };
                    feature.prepare_local_shadow(&tile, &mut gpu, &mut board)?;
                }
            }
        }
        #[cfg(feature = "debug-draw")]
        for camera in cameras {
            context.record_shadow_frustum(
                camera.projection.relative_to(nara_core::Vec3::ZERO),
                nara_core::Color::rgb(0.28, 0.75, 1.0),
            );
        }
        let mut pass = begin_depth_pass(context.encoder, "nara_3d_local_shadow_atlas", depth.view);
        let mut draws = 0;
        for (index, camera) in cameras.iter().enumerate() {
            let viewport = layout.tile(index as u32);
            set_viewport(&mut pass, viewport);
            pass.set_bind_group(1, &record.data.geometry, &[]);
            let mut bound_view = None;
            for command in &self.shadow_commands {
                if command.visible_in & (1 << index) != 0 {
                    let key = command.draw.view;
                    if bound_view != Some(key) {
                        pass.set_bind_group(0, views.get(key)?, &[camera.offset]);
                        bound_view = Some(key);
                    }
                    draws += command.draw.draw_lod(
                        &mut pass,
                        record.scene,
                        command.slots.clone(),
                        usize::from(command.base_lod),
                    );
                }
            }
            for stage in features.iter_mut() {
                for (feature_index, feature) in stage
                    .iter_mut()
                    .enumerate()
                    .filter(|(_, f)| active(f.as_ref()))
                {
                    set_viewport(&mut pass, viewport);
                    let tile = make_tile(index, camera, format);
                    let mut board = crate::ViewBlackboard::new(
                        metadata,
                        graph,
                        &tile.camera,
                        feature.as_ref(),
                        feature_index,
                        FeatureHook::LocalShadow,
                    );
                    feature.local_shadow(&tile, &mut pass, &mut board)?;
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
        // Use the same camera metric for the atlas so a caster can share one command across tiles.
        let eye = record.batches.camera.relative_origin(
            record
                .scene
                .views
                .get(&record.view.id)
                .and_then(|view| view.camera_position),
        );
        for &index in &record.scene.instances.order {
            let draw = &record.scene.instances.draws[index];
            if !record.batches.visibility.includes(draw)
                || !shadows::casts_shadow(record.scene, draw)
            {
                continue;
            }
            let visible_in = shadow_mask(cameras, draw.bounds);
            if visible_in != 0 {
                let base_lod = if draw.multi.is_some() {
                    distance_lod(
                        draw.bounds,
                        eye,
                        record.scene.shadow_config.lod_distance_scale,
                        record
                            .scene
                            .instances
                            .multi_lods(draw.entity)
                            .map(|lod| lod.transition[0]),
                    )
                } else {
                    0
                };
                let slot = u32::try_from(index)
                    .ok()
                    .and_then(|slot| slot.checked_add(1).map(|end| slot..end))
                    .ok_or(WgpuRenderError::Capacity("3D shadow draw commands"))?;
                if draw.multi.is_some()
                    && let Some(previous) = self.shadow_commands.last_mut()
                    && previous.visible_in == visible_in
                    && previous.base_lod == base_lod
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
                    base_lod,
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
    base_lod: u8,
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

fn distance_lod(
    bounds: Option<Aabb3d>,
    eye: nara_core::Vec3,
    scale: f32,
    thresholds: impl Iterator<Item = f32>,
) -> u8 {
    let Some(bounds) = bounds.filter(|_| scale > 0.0) else {
        return 0;
    };
    let distance =
        (eye.distance(bounds.center()) - bounds.half_extents().length()).max(0.0) * scale;
    thresholds
        .take(2)
        .take_while(|min| distance >= *min)
        .count() as u8
}
fn cascade_lod(base: u8, layer: usize, bias: bool) -> usize {
    usize::from(base).max(if bias { layer.min(2) } else { 0 })
}
#[cfg(test)]
mod tests {
    use super::*;
    use nara_core::Vec3;
    #[test]
    fn shadow_distance_and_cascade_bias() {
        let level = |x: f32, scale| {
            distance_lod(
                Aabb3d::new(Vec3::X * (x - 1.0), Vec3::X * (x + 1.0)),
                Vec3::ZERO,
                scale,
                [10., 20.].into_iter(),
            )
        };
        for (x, base) in [(1., 0), (10., 0), (11., 1), (21., 2)] {
            assert_eq!(level(x, 1.), base);
            assert_eq!(cascade_lod(base, 0, true), usize::from(base));
            assert_eq!(cascade_lod(base, 1, true), usize::from(base.max(1)));
            assert_eq!(cascade_lod(base, 2, true), 2);
            assert_eq!(cascade_lod(level(x, 0.), 2, false), 0);
        }
        assert_eq!(level(11., 2.), 2);
        assert_eq!(
            crate::ShadowConfig3d {
                lod_distance_scale: f32::NAN,
                ..Default::default()
            }
            .resolved()
            .lod_distance_scale,
            1.
        );
    }
}
