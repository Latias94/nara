use crate::{MAX_SPRITE3D_LAYERS, Sprite3d, Sprite3dLayers};
use nara_app::{App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_asset::{AssetSnapshots, image::ImageAsset};
use nara_core::{Aabb3d, Vec3};
use nara_ecs::{CachedQuery, Entity, EntityRef, Res, ResMut, World};
use nara_render_3d::{
    CameraGeometry3d, FeatureDescriptor, FeatureFlags, FeatureHook, FeatureSurfaceOutputs,
    FeatureTextureRead, Gpu3dPass, ProjectedLightMask, RenderFeature3d, RenderFeature3dAppExt,
    RenderFeature3dPrepare, RenderFeature3dShadowCasterView, RenderFeature3dStage,
    RenderFeature3dView, ViewBlackboard, ViewVisibility,
};
use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderFrameTarget, RenderImageTargets,
    RenderPresentationStamp, RenderTarget, RenderViewId, ViewPipelineId,
    gpu::{GraphResourceKey, WgpuRenderError},
};
use nara_render_data::{CameraPresentationPoses, RenderLayers};
use nara_render_data_3d::{PresentedSpriteQuads, Sprite3dPickBatch, Sprite3dPickSnapshot};
use nara_scene::spatial::{GlobalTransform, InheritedVisibility, is_origin_exempt};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
};
mod data;
mod draw;
mod layers;
mod pipeline;
use data::{History, Item, SpriteInstanceGpu, Uniform};
use draw::{Resources, Slot};
use layers::{ResolvedLayer, sanitize_layer_tint};
use pipeline::{Pass, PipelineSpec, Pipelines};
const LABEL: &str = "nara_sprite_3d";
const CLOUD: GraphResourceKey = GraphResourceKey::new("nara.world_3d", "cloud_sun_mask");
pub const SPRITE_3D_RENDER_PLUGIN_ID: PluginId = PluginId::new("nara.sprite.3d.render");
/// Installs sprite draws on a custom pass, including offscreen and editor passes.
pub fn install_sprite_3d_features(pass: &mut Gpu3dPass) {
    let sprites = Sprite3dFeature::default();
    let companion = sprites.silhouettes.clone();
    pass.register_feature(sprites);
    pass.register_feature(companion);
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
        let sprites = Sprite3dFeature::default();
        let companion = sprites.silhouettes.clone();
        app.add_render_feature_3d(ViewPipelineId::RENDER_3D, sprites)?
            .add_render_feature_3d(ViewPipelineId::RENDER_3D, companion)?;
        Ok(())
    }
}

pub(crate) type CommittedPicks = PresentedSpriteQuads<RenderPresentationStamp>;
// Refresh the borrowed-slice API for editor clients. Ray queries pin the submission directly.
pub(crate) fn publish_views(
    pointer: nara_render_core::WorldPointer,
    queue: Res<CommittedPicks>,
    mut snapshot: ResMut<Sprite3dPickSnapshot>,
) {
    for (target, stamp) in queue.stamps() {
        if let RenderTarget::Window(window) = target
            && pointer.presentation_stamp(window) == Some(stamp)
        {
            queue.confirm(target, stamp);
        }
    }
    queue.sync_views(&mut snapshot);
}

// Only demand crosses feature boundaries. Prepared handles live on the view blackboard.
#[derive(Clone, Default)]
struct Silhouettes(Arc<Mutex<HashSet<RenderViewId>>>);
impl Silhouettes {
    fn active(&self) -> std::sync::MutexGuard<'_, HashSet<RenderViewId>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}
impl RenderFeature3d for Silhouettes {
    fn name(&self) -> &'static str {
        "3d.sprites.silhouettes"
    }

    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor::new(RenderFeature3dStage::AfterTransparent)
    }
    fn is_active_for_view(&self, view: &ExtractedView) -> bool {
        self.active().contains(&view.id)
    }
    fn draw(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        if let Some(draws) = board.get::<draw::SilhouetteDraw>() {
            draws.draw(pass);
        }
        Ok(())
    }
}

// An adapted window may have an image attachment but a window presentation lifetime.
#[derive(Clone, Copy)]
struct SubmittedView {
    presentation: RenderTarget,
    attachment: RenderFrameTarget,
    target: RenderTarget,
    stamp: RenderPresentationStamp,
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
    versions: nara_render_3d::ProducerHistory3d<History>,
    picks: Option<CommittedPicks>,
    resources: Resources,
    reactive_outline: Option<draw::SilhouetteDraw>,
    silhouettes: Silhouettes,
    // One ownership record covers camera/shadow slots, history and submitted picks.
    targets: HashMap<RenderViewId, SubmittedView>,
    retained_targets: HashSet<RenderTarget>,
    retirements: HashSet<RenderViewId>,
    staged_views: HashSet<RenderViewId>,
    owners_by_target: HashMap<RenderTarget, Vec<RenderViewId>>,
    inspected_ids: Option<HashSet<RenderViewId>>,
}
impl Sprite3dFeature {
    fn retire(&mut self, ids: &HashSet<RenderViewId>) {
        if ids.is_empty() {
            return;
        }
        for &id in ids {
            if let Some(owner) = self.targets.remove(&id)
                && let Some(queue) = &self.picks
                && matches!(owner.presentation, RenderTarget::Image(_))
            {
                queue.retire(owner.presentation, owner.stamp, id);
            }
            self.views.remove(&id);
            self.histories.remove(&id);
        }
        self.silhouettes.active().retain(|id| !ids.contains(id));
        self.resources.retire(ids);
    }
    fn cancel(&mut self, ids: impl Iterator<Item = RenderViewId>) {
        let mut unowned = HashSet::new();
        let mut cancelled = Vec::new();
        for id in ids {
            cancelled.push(id);
            if let Some(history) = self.histories.get_mut(&id) {
                history.finish(false);
                if !self.targets.contains_key(&id) {
                    unowned.insert(id);
                }
            }
        }
        self.resources.discard_views(&cancelled);
        self.retire(&unowned);
    }
    fn active_ids(frames: &[&RenderFramePacket]) -> HashSet<RenderViewId> {
        frames
            .iter()
            .flat_map(|f| f.views())
            .map(|v| v.id)
            .collect()
    }
    fn prepare_view(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        view: &RenderFeature3dView<'_>,
        kind: Pass,
        slot: Slot,
        board: Option<&ViewBlackboard<'_, '_>>,
    ) -> Result<(), WgpuRenderError> {
        let id = view.view.id;
        let (Some(items), Some(history)) = (self.views.get(&id), self.histories.get_mut(&id))
        else {
            return Err(WgpuRenderError::StaleExtraction);
        };
        self.resources
            .prepare(gpu, view, items, history, kind, slot, None, board)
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
        let (Some(items), Some(history)) = (self.views.get(&id), self.histories.get(&id)) else {
            return Err(WgpuRenderError::StaleExtraction);
        };
        self.resources.prepare(
            gpu,
            view,
            items,
            history,
            Pass::Shadow,
            slot,
            Some(shadow.clip_from_origin(view.raster_origin())),
            None,
        )
    }
}
impl RenderFeature3d for Sprite3dFeature {
    fn name(&self) -> &'static str {
        "3d.sprites"
    }

    fn stage_view_history(
        &mut self,
        handle: nara_render_core::gpu::HistoryTransactionHandle,
    ) -> Result<(), WgpuRenderError> {
        if let Some(history) = self.histories.get_mut(&handle.view().view_id) {
            history.prepare_version(&mut self.versions, handle)?;
        }
        Ok(())
    }
    fn history_hook(&mut self) -> Option<&mut dyn nara_render_core::gpu::HistoryHook> {
        Some(&mut self.versions)
    }
    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor {
            flags: FeatureFlags::SCENE_LIGHTING
                | FeatureFlags::DEPTH_PREPASS
                | FeatureFlags::CAST_SHADOWS
                | FeatureFlags::CAST_LOCAL_SHADOWS
                | FeatureFlags::SHADOW_CASCADES
                | FeatureFlags::WRITE_SURFACE_NORMALS
                | FeatureFlags::WRITE_SURFACE_VELOCITY
                | FeatureFlags::WRITE_REACTIVE_MASK
                | FeatureFlags::WRITE_BLOOM_MASK,
            shared_reads: &[FeatureTextureRead {
                key: CLOUD,
                hook: FeatureHook::Prepare,
                optional: true,
            }],
            ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
        }
    }
    fn begin_frame_extraction(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        complete: bool,
    ) {
        self.retirements.clear();
        self.retained_targets.clear();
        let active = Self::active_ids(frames);
        let images = world.get_resource::<RenderImageTargets>();
        if let Some(images) = images {
            self.retained_targets
                .extend(self.targets.values().filter_map(|owner| {
                    images
                        .is_retained_target(owner.target)
                        .then_some(owner.target)
                }));
        }
        if complete {
            self.retirements
                .extend(self.targets.iter().filter_map(|(&id, owner)| {
                    let retained = self.retained_targets.contains(&owner.target);
                    (!retained && !active.contains(&id)).then_some(id)
                }));
        }
        self.inspected_ids = Some(active);
    }
    fn inspect_demand(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        let poses = world.get_resource::<CameraPresentationPoses>();
        let active = self
            .inspected_ids
            .take()
            .unwrap_or_else(|| Self::active_ids(frames));
        self.views.retain(|id, _| active.contains(id));
        for view in frames.iter().flat_map(|f| f.views()) {
            let items = self.views.entry(view.id).or_default();
            items.clear();
            let Some(camera) = view.mapping_3d().and_then(CameraGeometry3d::new) else {
                continue;
            };
            // Derive a right-handed basis even for reflected camera mappings.
            let camera_up = camera.world_to_view_normal().row(1);
            let camera_right = camera_up.cross(-camera.forward).try_normalize();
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
                    (camera.eye.truncate().as_dvec3() - transform.translation().as_dvec3())
                        .as_vec3()
                };
                if !toward.is_finite() {
                    continue;
                }
                let sprite = sprite.sanitized();
                let scale = crate::geometry::card_scale(&transform, entity.get());
                let card = sprite.resolve_with_basis(
                    &transform,
                    scale,
                    toward,
                    camera_right,
                    entity.get(),
                    entity.get(),
                );
                let mut resolved_layers = Vec::new();
                let mut pick_layer_images = Vec::new();
                if let Some(stack) = entity.get::<Sprite3dLayers>() {
                    for layer in stack
                        .layers
                        .iter()
                        .filter(|l| l.visible)
                        .take(MAX_SPRITE3D_LAYERS)
                    {
                        let tint = sanitize_layer_tint(layer.tint);
                        if tint.a <= 0. {
                            continue;
                        }
                        if let Some(img) = self.images.resolve(world, &layer.image) {
                            let normal = layer
                                .normal_map
                                .as_ref()
                                .and_then(|n| self.images.resolve(world, n));
                            pick_layer_images.push((img.clone(), tint.a));
                            resolved_layers.push(ResolvedLayer {
                                image: img,
                                normal,
                                tint,
                            });
                        }
                    }
                }
                let image = if let Some(base) = resolved_layers.first() {
                    Some(base.image.clone())
                } else {
                    self.images.resolve(world, &sprite.image)
                };
                let depth_map = sprite
                    .depth_map
                    .as_ref()
                    .and_then(|dm| self.images.resolve(world, &dm.image));
                let Some(mut quad) = card.pick_quad_with_layers(
                    entity.id(),
                    &sprite,
                    layers,
                    image,
                    pick_layer_images,
                ) else {
                    continue;
                };
                quad.depth_map = crate::simulation::pick_depth_map(&sprite, depth_map.clone());
                items.push(Item {
                    origin_exempt: is_origin_exempt(world, entity.id()),
                    pose: card.pose,
                    quad,
                    normal: sprite
                        .normal_map
                        .as_ref()
                        .and_then(|i| self.images.resolve(world, i)),
                    depth_map,
                    layers: resolved_layers,
                    sprite,
                    transform,
                    scale,
                    offset: card.offset,
                    extent: card.extent,
                });
            }
            // GreaterEqual draws the winner last. Match the picker's smaller-entity tie break.
            items.sort_unstable_by(|a, b| {
                a.quad
                    .sort_key
                    .total_cmp(&b.quad.sort_key)
                    .then_with(|| b.quad.entity.cmp(&a.quad.entity))
            });
        }
        let active = self
            .views
            .iter()
            .filter_map(|(&id, items)| items.iter().any(Item::silhouette_enabled).then_some(id))
            .collect();
        let old = std::mem::replace(&mut *self.silhouettes.active(), active);
        drop(old);
        self.images.prune();
    }
    fn extract(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.inspect_demand(world, frames);
        self.extract_inspected(world, frames);
    }
    fn extract_inspected(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.picks = world.get_resource::<CommittedPicks>().cloned();
        self.resources.begin();
        self.staged_views.clear();
        self.owners_by_target.clear();
        self.retained_targets.clear();
        if let Some(images) = world.get_resource::<RenderImageTargets>() {
            self.retained_targets
                .extend(self.targets.values().filter_map(|owner| {
                    images
                        .is_retained_target(owner.target)
                        .then_some(owner.target)
                }));
        }
        for (&id, owner) in &self.targets {
            self.owners_by_target
                .entry(owner.target)
                .or_default()
                .push(id);
        }
        for frame in frames {
            for view in frame.views() {
                if let Some(items) = self.views.get(&view.id) {
                    self.staged_views.insert(view.id);
                    self.histories.entry(view.id).or_default().stage(
                        frame.world_origin_offset(),
                        items
                            .iter()
                            .map(|i| (i.quad.entity, (i.pose(), i.origin_exempt))),
                    );
                }
            }
        }
    }
    fn finish_target_publication(&mut self, frame: &RenderFramePacket, published: bool) {
        let target = frame.temporal_target();
        let view_ids: Vec<RenderViewId> = frame.views().iter().map(|v| v.id).collect();
        if !published {
            self.resources.discard_views(&view_ids);
            self.cancel(view_ids.into_iter());
            return;
        }
        let expired = frame.image_registration().is_some_and(|r| !r.is_live());
        let mut missing: HashSet<_> = self
            .owners_by_target
            .remove(&target)
            .into_iter()
            .flatten()
            .filter(|id| {
                self.targets
                    .get(id)
                    .is_some_and(|owner| owner.target == target)
                    && (expired || !self.views.contains_key(id))
            })
            .collect();
        if expired {
            self.resources.discard_views(&view_ids);
            missing.extend(view_ids);
            self.retire(&missing);
            return;
        }
        self.resources.commit_views(&view_ids);
        self.retire(&missing);
        for v in frame.views() {
            if let Some(history) = self.histories.get_mut(&v.id) {
                history.finish(true);
            }
            if self.views.contains_key(&v.id)
                && let Some(previous) = self.targets.insert(
                    v.id,
                    SubmittedView {
                        presentation: frame.presentation_target(),
                        attachment: frame.target(),
                        target,
                        stamp: frame.presentation_stamp(),
                    },
                )
                && matches!(previous.presentation, RenderTarget::Image(_))
                && previous.presentation != frame.presentation_target()
                && !self.retained_targets.contains(&previous.target)
                && let Some(queue) = &self.picks
            {
                queue.retire(previous.presentation, previous.stamp, v.id);
            }
        }
        if let Some(queue) = &self.picks {
            let views = frame
                .views()
                .iter()
                .filter_map(|v| {
                    let mut batch = Sprite3dPickBatch::default();
                    for item in self.views.get(&v.id)? {
                        let pose = item.pose();
                        batch.push(item.quad.clone(), pose.anchor, pose.local_center_offset);
                    }
                    Some((v.id, Arc::new(batch)))
                })
                .collect();
            queue.stage_with(
                frame.presentation_target(),
                frame.presentation_stamp(),
                || {
                    frame
                        .composited_views()
                        .iter()
                        .map(|v| v.id)
                        .collect::<Vec<_>>()
                },
                views,
            );
            if frame.presentation_window().is_none() {
                queue.confirm(frame.presentation_target(), frame.presentation_stamp());
            }
        }
    }
    fn finish_frame_extraction(&mut self, submitted: bool) {
        if submitted {
            let ids = std::mem::take(&mut self.retirements);
            self.retire(&ids);
            self.retirements = ids;
        } else {
            self.resources.discard_pending();
            let staged = std::mem::take(&mut self.staged_views);
            self.cancel(staged.into_iter());
            self.owners_by_target.clear();
        }
        self.staged_views.clear();
        self.retirements.clear();
    }
    fn discard_presentation(&mut self, target: RenderTarget, stamp: RenderPresentationStamp) {
        if let Some(queue) = &self.picks {
            queue.discard(target, stamp);
        }
    }
    fn retire_targets(&mut self, retired: &dyn Fn(RenderTarget, RenderPresentationStamp) -> bool) {
        if let Some(queue) = &self.picks {
            for (target, stamp) in queue.stamps() {
                if retired(target, stamp) {
                    queue.discard(target, stamp);
                }
            }
        }
        let ids: HashSet<_> = self
            .targets
            .iter()
            .filter_map(|(&id, owner)| {
                let attachment = owner.attachment.logical_id();
                (retired(owner.target, owner.stamp)
                    || (attachment != owner.target && retired(attachment, owner.stamp)))
                .then_some(id)
            })
            .collect();
        self.retire(&ids);
    }
    fn is_active_for_view(&self, view: &ExtractedView) -> bool {
        self.views.get(&view.id).is_some_and(|v| !v.is_empty())
    }
    fn writes_bloom_mask_for_view(&self, view: &ExtractedView) -> bool {
        self.views
            .get(&view.id)
            .is_some_and(|v| v.iter().any(|item| item.sprite.bloom_contribution < 1.0))
    }
    fn shadow_caster_bounds(&self, view: &ExtractedView, visit: &mut dyn FnMut(Aabb3d)) {
        for item in self.views.get(&view.id).into_iter().flatten() {
            if let Some(bounds) = item.shadow_bounds() {
                visit(bounds);
            }
        }
    }
    fn prepare_depth_prepass(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.prepare_view(gpu, board.attachments(), Pass::Depth, Slot::Camera, None)
    }
    fn depth_prepass(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.resources
            .draw(pass, board.attachments().view.id, Slot::Camera, None);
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
            .draw(pass, c.camera.view.id, Slot::Cascade(c.cascade_index), None);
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
            .draw(pass, c.camera.view.id, Slot::Local(c.tile_index()), None);
        Ok(())
    }
    fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        self.prepare_view(gpu, view, Pass::Color, Slot::Camera, Some(board))?;
        if self.silhouettes.is_active_for_view(view.view)
            && let Some(draws) = self.resources.silhouette(gpu, view)
        {
            board.insert(draws);
        }
        Ok(())
    }
    fn draw(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        self.resources
            .draw(pass, view.view.id, Slot::Camera, view.scene_lighting_group);
        Ok(())
    }
    fn prepare_surface_output(
        &mut self,
        output: FeatureSurfaceOutputs,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        view: &RenderFeature3dView<'_>,
    ) -> Result<(), WgpuRenderError> {
        self.prepare_view(gpu, view, output.into(), Slot::Camera, None)?;
        self.reactive_outline = if output == FeatureSurfaceOutputs::ReactiveMask {
            self.resources.silhouette(gpu, view)
        } else {
            None
        };
        Ok(())
    }
    fn draw_surface_output(
        &mut self,
        _output: FeatureSurfaceOutputs,
        pass: &mut wgpu::RenderPass<'_>,
        view: &RenderFeature3dView<'_>,
    ) -> Result<(), WgpuRenderError> {
        self.resources.draw(pass, view.view.id, Slot::Camera, None);
        if let Some(outline) = self.reactive_outline.take() {
            outline.draw(pass);
        }
        Ok(())
    }
    fn clear_caches(&mut self) {
        self.resources = Resources::default();
        // Device loss invalidates displayed image attachments. Preserve extracted poses,
        // temporal ownership and outstanding window receipts across the rebuild.
        if let Some(queue) = &self.picks {
            for (&id, owner) in &self.targets {
                if matches!(owner.presentation, RenderTarget::Image(_)) {
                    queue.retire(owner.presentation, owner.stamp, id);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
