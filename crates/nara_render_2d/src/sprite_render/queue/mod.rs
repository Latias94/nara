use crate::camera::parallax::{ParallaxPlacement, ParallaxScene};
#[cfg(feature = "wgpu")]
use crate::sprite_render::SpriteBatches;
use crate::sprite_render::capacity::Usage;
use crate::sprite_render::{ExtractedSprites, QueuedSpriteItems, SpriteRenderStats};
use nara_core::Vec2;
use nara_ecs::{Entity, Local, Res, ResMut, SystemParam};
use nara_render_core::{ExtractedView, ExtractedViews, RenderViewId, ViewMapping2d};
use nara_render_data::RenderLayers;
use std::collections::HashMap;
#[cfg(feature = "wgpu")]
use std::sync::Arc;

mod batching;
mod items;
#[cfg(any(feature = "wgpu", test))]
pub(super) use batching::{BatchUsage, finish_batches};
#[cfg(test)]
pub(super) use batching::{build_sprite_batches, fill_batches};
pub(super) use batching::{
    compare_painter_keys, compare_queued_sprite_items, sort_and_batch_sprites,
};
use items::queue_for_views;
#[cfg(test)]
pub(super) use items::{project_sprite, world_to_clip_instance};

#[derive(SystemParam)]
pub(super) struct SpriteViews<'w, 's> {
    views: Res<'w, ExtractedViews>,
    scratch_usage: Local<'s, [Usage; 2]>,
    visible: Local<'s, Vec<SpriteView>>,
    parallax: ParallaxScene<'w, 's>,
    placements: Local<'s, HashMap<(RenderViewId, Entity), Option<ParallaxPlacement>>>,
    #[cfg(feature = "wgpu")]
    subtrees: Option<Res<'w, super::subtrees::ExtractedSubtrees>>,
    #[cfg(feature = "wgpu")]
    scene: Option<Res<'w, super::scene::ExtractedScene2d>>,
}

#[derive(Clone, Copy)]
struct CrispOrigin {
    entity: Entity,
    first_corner: Vec2,
    snapped_px: Vec2,
}
struct SpriteView {
    crisp: std::cell::Cell<Option<CrispOrigin>>,
    index: usize,
    view: ExtractedView,
    mapping: ViewMapping2d,
    layers: RenderLayers,
    parallax: bool,
}

impl SpriteView {
    fn new(index: usize, view: &ExtractedView, parallax: bool) -> Option<Self> {
        let mapping = view.mapping_2d()?;
        if !mapping.world_to_clip_matrix().is_finite()
            || !mapping.clip_to_world_matrix().is_finite()
        {
            return None;
        }
        Some(Self {
            crisp: Default::default(),
            index,
            view: *view,
            mapping,
            layers: view.view_layers.into(),
            parallax,
        })
    }
}

pub(super) fn queue_sprites(
    mut queued: ResMut<QueuedSpriteItems>,
    mut stats: ResMut<SpriteRenderStats>,
    mut cameras: SpriteViews,
    extracted: Res<ExtractedSprites>,
) {
    #[cfg(feature = "wgpu")]
    {
        queued.canvas_order.enabled = super::scene::has_canvas(cameras.subtrees.as_deref());
        queued.source_orders = cameras
            .scene
            .as_ref()
            .and_then(|scene| scene.source_orders.clone());
    }
    let SpriteViews {
        views,
        visible,
        scratch_usage,
        parallax,
        placements,
        #[cfg(feature = "wgpu")]
        scene,
        ..
    } = &mut cameras;
    visible.clear();
    placements.clear();
    visible.extend(
        views
            .as_slice()
            .iter()
            .enumerate()
            .filter_map(|(index, view)| SpriteView::new(index, view, parallax.enabled(view))),
    );
    let has_parallax = !parallax.is_empty();
    #[cfg(feature = "wgpu")]
    let has_parallax = scene
        .as_ref()
        .map_or(has_parallax, |scene| scene.has_parallax());
    queue_for_views(
        &mut queued,
        &mut stats,
        &extracted.snapshot,
        visible,
        placements,
        has_parallax,
        |entity, mapping| {
            #[cfg(feature = "wgpu")]
            if let Some(scene) = scene {
                return scene.placement(entity, mapping);
            }
            parallax.placement(entity, mapping)
        },
    );
    #[cfg(feature = "wgpu")]
    {
        queued.views = Some(Arc::from(views.as_slice()));
        queued.snapshot = Some(Arc::clone(&extracted.snapshot));
    }
    scratch_usage[0].trim_vec(visible);
    scratch_usage[1].trim_map(placements);
}

#[cfg(feature = "wgpu")]
impl SpriteBatches {
    pub(crate) fn has_frame_images(&self, frame: &nara_render_core::RenderFramePacket) -> bool {
        if self.matches_packet(frame) {
            return self
                .as_slice()
                .iter()
                .any(|batch| batch.frame_images(true).next().is_some());
        }
        // A retained camera can reveal previously culled sprites. Check the frozen
        // sources before paying to project the packet again.
        self.snapshot.as_deref().is_some_and(|snapshot| {
            snapshot
                .sprites_for_queue(true)
                .iter()
                .map(|item| (&item.material, &item.material_extension))
                .chain(
                    snapshot
                        .tilemaps()
                        .iter()
                        .map(|map| (&map.material, &map.material_extension)),
                )
                .any(|(material, extra)| {
                    matches!(
                        material.texture,
                        Some(nara_asset::TextureRef::RenderTarget(_))
                    ) || extra.as_ref().is_some_and(|extra| {
                        extra
                            .textures
                            .iter()
                            .any(|(_, texture)| texture.target().is_some())
                    })
                })
        })
    }

    fn matches_packet(&self, frame: &nara_render_core::RenderFramePacket) -> bool {
        self.views.as_deref().is_none_or(|queued| {
            frame.views().iter().enumerate().all(|(local, view)| {
                view.mapping_2d().is_none()
                    || frame
                        .extraction_view_index(local)
                        .and_then(|index| queued.get(index))
                        .is_some_and(|candidate| {
                            *view
                                == ExtractedView {
                                    load: view.load,
                                    ..*candidate
                                }
                        })
            })
        })
    }

    pub(crate) fn for_packet(
        &self,
        scene: &super::scene::ExtractedScene2d,
        effects: Option<&super::subtrees::ExtractedSubtrees>,
        frame: &nara_render_core::RenderFramePacket,
    ) -> Self {
        if self.matches_packet(frame) {
            return self.clone();
        }
        // Retained packets can outlive the queue's camera projection and visibility decisions.
        let Some(snapshot) = self.snapshot.as_deref() else {
            return Self::default();
        };
        let views: Vec<_> = frame
            .views()
            .iter()
            .enumerate()
            .filter_map(|(local, view)| {
                SpriteView::new(
                    frame.extraction_view_index(local)?,
                    view,
                    !scene.view(view).disable_parallax,
                )
            })
            .collect();
        let mut queued = QueuedSpriteItems::default();
        queued.canvas_order.enabled = super::scene::has_canvas(effects);
        queued.source_orders = scene.source_orders.clone();
        let mut placements = HashMap::new();
        queue_for_views(
            &mut queued,
            &mut SpriteRenderStats::default(),
            snapshot,
            &views,
            &mut placements,
            scene.has_parallax(),
            |entity, mapping| scene.placement(entity, mapping),
        );
        queued.snapshot = self.snapshot.clone();
        let mut batches = Self::default();
        finish_batches(&mut queued, &mut batches, &mut BatchUsage::default());
        batches
    }
}

fn saturating_u32(value: usize) -> u32 {
    value.min(u32::MAX as usize) as u32
}
