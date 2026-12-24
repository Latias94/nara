use crate::{Sprite3d, Sprite3dShadowPolicy};
use nara_app::{App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_asset::{AssetSnapshots, image::ImageAsset};
use nara_core::{Aabb3d, Vec3};
use nara_ecs::{CachedQuery, Entity, EntityRef, Res, ResMut, Resource, World};
use nara_render_3d::{
    CameraGeometry3d, FeatureDescriptor, FeatureFlags, FeatureHook, FeatureSurfaceOutputs,
    FeatureTextureRead, Gpu3dPass, ProjectedLightMask, RenderFeature3d, RenderFeature3dAppExt,
    RenderFeature3dPrepare, RenderFeature3dShadowCasterView, RenderFeature3dStage,
    RenderFeature3dView, ScreenLightingFallbacks, ViewBlackboard, ViewVisibility,
};
use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderViewId, ViewPipelineId,
    gpu::{GraphResourceKey, WgpuRenderError},
};
use nara_render_data::{
    CameraPresentationPoses, RenderLayers, Sprite3dPickQuad, Sprite3dPickSnapshot,
};
use nara_scene::spatial::{GlobalTransform, InheritedVisibility};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
mod data;
mod draw;
mod pipeline;
use data::{History, Item, SpriteInstanceGpu, Uniform};
use draw::{Resources, Slot};
use pipeline::{Pass, Pipelines};
const LABEL: &str = "nara_sprite_3d";
const CLOUD: GraphResourceKey = GraphResourceKey::new("nara.world_3d", "cloud_sun_mask");
pub const SPRITE_3D_RENDER_PLUGIN_ID: PluginId = PluginId::new("nara.sprite.3d.render");
/// Installs sprite draws on a custom pass, including offscreen and editor passes.
pub fn install_sprite_3d_features(pass: &mut Gpu3dPass) {
    pass.register_feature(Sprite3dFeature::default());
}
/// Register after the simulation and stock 3D renderer plugins.
#[derive(Default, Debug)]
pub struct Sprite3dRenderPlugin;
impl Plugin for Sprite3dRenderPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const D: PluginDeclaration =
            PluginDeclaration::new(SPRITE_3D_RENDER_PLUGIN_ID, PluginCategory::Render)
                .with_rollback_compatibility(nara_app::RollbackCompatibility::PresentationOnly)
                .requires_plugins(&[
                    crate::SPRITE_3D_SIMULATION_PLUGIN_ID,
                    nara_render_3d::RENDER_3D_CORE_PLUGIN_ID,
                ]);
        &D
    }
    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.add_render_feature_3d(ViewPipelineId::RENDER_3D, Sprite3dFeature::default())?;
        Ok(())
    }
}

// Rendering borrows the world immutably. Deliver only submitted views before input ingress.
#[derive(Clone, Default, Resource)]
pub(crate) struct CommittedPicks(Arc<Mutex<HashMap<RenderViewId, Vec<Sprite3dPickQuad>>>>);
pub(crate) fn publish_views(
    queue: Res<CommittedPicks>,
    mut snapshot: ResMut<Sprite3dPickSnapshot>,
) {
    for (id, quads) in queue
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .drain()
    {
        snapshot.set_view_quads(id, quads);
    }
}

/// View-local extraction and submission history for instanced, lit cutouts.
#[derive(Default)]
pub struct Sprite3dFeature {
    query: CachedQuery<(
        EntityRef<'static>,
        &'static Sprite3d,
        &'static GlobalTransform,
    )>,
    images: AssetSnapshots<ImageAsset>,
    views: HashMap<RenderViewId, Vec<Item>>,
    histories: HashMap<RenderViewId, History>,
    picks: Option<CommittedPicks>,
    resources: Resources,
    complete: bool,
}
impl Sprite3dFeature {
    fn prepare_view(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        view: &RenderFeature3dView<'_>,
        kind: Pass,
        board: Option<&ViewBlackboard<'_, '_>>,
    ) -> Result<(), WgpuRenderError> {
        let id = view.view.id;
        self.resources.prepare(
            gpu,
            view,
            &self.views[&id],
            &self.histories[&id],
            kind,
            Slot::Camera,
            None,
            board,
        )
    }
    fn prepare_shadow<const LOCAL: bool>(
        &mut self,
        shadow: &RenderFeature3dShadowCasterView<'_, LOCAL>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = &shadow.camera;
        let id = view.view.id;
        let slot = if LOCAL {
            Slot::Local(shadow.cascade_index)
        } else {
            Slot::Cascade(shadow.cascade_index)
        };
        self.resources.prepare(
            gpu,
            view,
            &self.views[&id],
            &self.histories[&id],
            Pass::Shadow,
            slot,
            Some(shadow.clip_from_origin(view.raster_origin())),
            None,
        )
    }
}
impl RenderFeature3d for Sprite3dFeature {
    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor {
            flags: FeatureFlags::DEPTH_PREPASS
                | FeatureFlags::CAST_SHADOWS
                | FeatureFlags::CAST_LOCAL_SHADOWS
                | FeatureFlags::SCENE_LIGHTING
                | FeatureFlags::SHADOW_CASCADES
                | FeatureFlags::WRITE_SURFACE_OUTPUTS,
            shared_reads: &[FeatureTextureRead {
                key: CLOUD,
                hook: FeatureHook::Prepare,
                optional: true,
            }],
            ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
        }
    }
    fn begin_frame_extraction(&mut self, _: &World, _: &[&RenderFramePacket], complete: bool) {
        self.complete = complete;
    }
    fn inspect_demand(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        let poses = world.get_resource::<CameraPresentationPoses>();
        self.views
            .retain(|id, _| frames.iter().any(|f| f.views().iter().any(|v| v.id == *id)));
        for view in frames.iter().flat_map(|f| f.views()) {
            let items = self.views.entry(view.id).or_default();
            items.clear();
            let Some(camera) = view.mapping_3d().and_then(CameraGeometry3d::new) else {
                continue;
            };
            let visibility = ViewVisibility::capture(world, view);
            for (entity, sprite, global) in self.query.iter(world) {
                let layers = entity
                    .get::<RenderLayers>()
                    .copied()
                    .unwrap_or(sprite.render_layers);
                if !visibility.sees(entity.id(), layers)
                    || entity
                        .get::<InheritedVisibility>()
                        .is_some_and(|v| !v.get())
                {
                    continue;
                }
                let transform = poses.map_or(*global, |p| {
                    GlobalTransform::from_affine(p.resolve(entity.id(), global))
                });
                let toward = if camera.eye.w == 0. {
                    -camera.forward
                } else {
                    camera.relative_origin(None) - transform.translation()
                };
                let card = sprite.resolve(&transform, toward, entity.get(), entity.get());
                let image = self.images.resolve(world, &sprite.image);
                let Some(quad) = card.quad(entity.id(), sprite, layers, image) else {
                    continue;
                };
                items.push(Item {
                    sprite: sprite.clone(),
                    quad,
                    normal: sprite
                        .normal_map
                        .as_ref()
                        .and_then(|i| self.images.resolve(world, i)),
                    transform,
                    offset: card.offset,
                    extent: card.extent,
                });
            }
            items.sort_unstable_by_key(|item| (item.key(), item.quad.entity));
        }
        self.images.prune();
    }
    fn extract(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.inspect_demand(world, frames);
        self.extract_inspected(world, frames);
    }
    fn extract_inspected(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.picks = world.get_resource::<CommittedPicks>().cloned();
        self.resources.begin(&self.views, self.complete);
        for frame in frames {
            for view in frame.views() {
                if let Some(items) = self.views.get(&view.id) {
                    self.histories.entry(view.id).or_default().stage(
                        frame.world_origin_offset(),
                        items.iter().map(|i| (i.quad.entity, i.pose())),
                    );
                }
            }
        }
    }
    fn finish_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        for v in frame.views() {
            if let Some(history) = self.histories.get_mut(&v.id) {
                history.finish(submitted);
            }
            if submitted
                && let Some(queue) = &self.picks
                && let Some(items) = self.views.get(&v.id)
            {
                queue
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(v.id, items.iter().map(|i| i.quad.clone()).collect());
            }
        }
    }
    fn finish_frame_extraction(&mut self, submitted: bool) {
        if submitted && self.complete {
            self.histories.retain(|id, _| {
                if self.views.contains_key(id) {
                    return true;
                }
                if let Some(queue) = &self.picks {
                    queue
                        .0
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(*id, Vec::new());
                }
                false
            });
        }
    }
    fn is_active_for_view(&self, view: &ExtractedView) -> bool {
        self.views.get(&view.id).is_some_and(|v| !v.is_empty())
    }
    fn shadow_caster_bounds(&self, view: &ExtractedView, visit: &mut dyn FnMut(Aabb3d)) {
        for item in self.views.get(&view.id).into_iter().flatten() {
            if item.sprite.shadow_policy == Sprite3dShadowPolicy::None {
                continue;
            }
            let center = item.transform.translation();
            let radius = Vec3::splat(item.radius());
            if let Some(bounds) = Aabb3d::new(center - radius, center + radius) {
                visit(bounds);
            }
        }
    }
    fn prepare_depth_prepass(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.prepare_view(gpu, board.attachments(), Pass::Depth, None)
    }
    fn depth_prepass(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.resources
            .draw(pass, board.attachments().view.id, Slot::Camera);
        Ok(())
    }
    fn prepare_shadow_cascade(
        &mut self,
        c: &RenderFeature3dShadowCasterView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        _: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.prepare_shadow(c, gpu)
    }
    fn shadow_cascade(
        &mut self,
        c: &RenderFeature3dShadowCasterView<'_>,
        pass: &mut wgpu::RenderPass<'_>,
        _: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.resources
            .draw(pass, c.camera.view.id, Slot::Cascade(c.cascade_index));
        Ok(())
    }
    fn prepare_local_shadow(
        &mut self,
        c: &RenderFeature3dShadowCasterView<'_, true>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        _: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.prepare_shadow(c, gpu)
    }
    fn local_shadow(
        &mut self,
        c: &RenderFeature3dShadowCasterView<'_, true>,
        pass: &mut wgpu::RenderPass<'_>,
        _: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.resources
            .draw(pass, c.camera.view.id, Slot::Local(c.tile_index()));
        Ok(())
    }
    fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.prepare_view(gpu, board.attachments(), Pass::Color, Some(board))
    }
    fn draw(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.resources
            .draw(pass, board.attachments().view.id, Slot::Camera);
        Ok(())
    }
    fn prepare_surface_output(
        &mut self,
        output: FeatureSurfaceOutputs,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        view: &RenderFeature3dView<'_>,
    ) -> Result<(), WgpuRenderError> {
        self.prepare_view(gpu, view, output.into(), None)
    }
    fn draw_surface_output(
        &mut self,
        _: FeatureSurfaceOutputs,
        pass: &mut wgpu::RenderPass<'_>,
        view: &RenderFeature3dView<'_>,
    ) -> Result<(), WgpuRenderError> {
        self.resources.draw(pass, view.view.id, Slot::Camera);
        Ok(())
    }
    fn clear_caches(&mut self) {
        self.resources = Resources::default();
        self.histories.clear();
    }
}

#[cfg(test)]
mod tests;
