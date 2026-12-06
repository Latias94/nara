use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, RwLock},
};

use nara_asset::model::{MaterialAlphaMode, MeshAsset};
use nara_core::{Affine3A, Vec2};
use nara_ecs::{Entity, Resource, With, World};
use nara_render_core::{
    PresentedRay3d, RenderFramePacket, RenderImageTargets, RenderPresentationStamp, RenderTarget,
    RenderViewId, ViewLoadOp, gpu::TextureCache,
};

use crate::LodGroup3d;

use super::instances::InstanceTable;

pub(crate) struct PresentedLodDraw {
    pub(crate) entity: Entity,
    pub(crate) mesh: Arc<MeshAsset>,
    pub(crate) transform: Affine3A,
    pub(crate) alpha: MaterialAlphaMode,
    pub(crate) double_sided: bool,
    fade: f32,
}

impl PresentedLodDraw {
    pub(crate) fn covers_pixel(&self, position: Vec2) -> bool {
        if self.fade == 0.0 {
            return true;
        }
        // Match clip_lod in the mesh shader, including its whole-pixel coordinates.
        let position = position.floor();
        let fract = |value: f32| value - value.floor();
        let noise = fract(52.982_918 * fract(position.dot(Vec2::new(0.067_110_56, 0.005_837_15))));
        (noise < self.fade.abs()) != (self.fade > 0.0)
    }
}

type ViewDraws = HashMap<RenderViewId, Vec<PresentedLodDraw>>;
type TargetStamp = (RenderTarget, RenderPresentationStamp);

struct TargetLods {
    stamp: RenderPresentationStamp,
    // A group absent from a view's draws was culled or had no renderable mesh.
    groups: HashSet<Entity>,
    views: ViewDraws,
    registered_image: Option<nara_render_core::RenderImagePacket>,
}

pub(crate) struct PresentedLodView<'a> {
    pub(crate) groups: &'a HashSet<Entity>,
    pub(crate) draws: &'a [PresentedLodDraw],
}

#[derive(Default, Resource)]
pub(crate) struct PresentedLodMeshes3d(RwLock<HashMap<RenderTarget, TargetLods>>);

impl PresentedLodMeshes3d {
    pub(crate) fn with_view<T>(
        &self,
        ray: PresentedRay3d,
        query: impl FnOnce(PresentedLodView<'_>) -> T,
    ) -> Option<T> {
        let targets = self.0.read().ok()?;
        let target = targets.get(&ray.target)?;
        if target.stamp != ray.presentation {
            return None;
        }
        Some(query(PresentedLodView {
            groups: &target.groups,
            draws: target.views.get(&ray.view)?,
        }))
    }

    fn publish(&self, world: &World, target: RenderTarget, capture: TargetLods) {
        let images = world.get_resource::<RenderImageTargets>();
        let Ok(mut targets) = self.0.write() else {
            return;
        };
        targets.retain(|target, lods| match (target, lods.registered_image) {
            (RenderTarget::Image(image), Some(registration)) => {
                images.and_then(|images| images.get(*image)) == Some(registration)
            }
            _ => true,
        });
        if matches!(target, RenderTarget::Image(_)) && !targets.contains_key(&target) {
            let images = targets
                .iter()
                .filter(|(target, _)| matches!(target, RenderTarget::Image(_)));
            if images.clone().count() >= TextureCache::MAX_ACTIVE
                && let Some((&oldest, _)) =
                    images.min_by_key(|(_, entry)| entry.stamp.submission_id)
            {
                targets.remove(&oldest);
            }
        }
        targets.insert(target, capture);
    }
}

#[derive(Default)]
pub(super) struct LodPresentation {
    enabled: bool,
    recorded: HashMap<TargetStamp, ViewDraws>,
    pending: HashMap<TargetStamp, TargetLods>,
}

impl LodPresentation {
    pub(super) fn set_enabled(&mut self, world: &World) {
        self.enabled = world.contains_resource::<PresentedLodMeshes3d>();
    }

    pub(super) fn abort_recording(&mut self) {
        self.recorded.clear();
    }

    pub(super) fn record(
        &mut self,
        frame: &RenderFramePacket,
        view: RenderViewId,
        instances: &InstanceTable,
        slots: impl Iterator<Item = usize>,
    ) {
        if !self.enabled {
            return;
        }
        let draws = slots.filter_map(|slot| {
            let draw = &instances.draws[slot];
            draw.lod_group.then(|| PresentedLodDraw {
                entity: draw.entity,
                mesh: Arc::clone(&draw.mesh.0),
                transform: draw.transform,
                alpha: instances.materials.get(draw.material).alpha_mode(),
                double_sided: draw.double_sided,
                fade: instances.data[slot].lod_fade(),
            })
        });
        self.recorded
            .entry(key(frame))
            .or_default()
            .insert(view, draws.collect());
    }

    fn capture(&mut self, world: &World, frame: &RenderFramePacket) -> TargetLods {
        let mut recorded = self.recorded.remove(&key(frame)).unwrap_or_default();
        let views = frame.views();
        let start = views
            .iter()
            .rposition(|view| matches!(view.load, ViewLoadOp::Clear(_)))
            .unwrap_or(0);
        let views: ViewDraws = views[start..]
            .iter()
            .filter(|view| view.mapping_3d().is_some())
            .map(|view| (view.id, recorded.remove(&view.id).unwrap_or_default()))
            .collect();
        let groups = if views.is_empty() {
            HashSet::new()
        } else {
            world
                .try_query_filtered::<Entity, With<LodGroup3d>>()
                .map_or_else(HashSet::new, |mut groups| groups.iter(world).collect())
        };
        let registered_image = match frame.target().logical_id() {
            RenderTarget::Image(image) => world
                .get_resource::<RenderImageTargets>()
                .and_then(|targets| targets.get(image)),
            _ => None,
        };
        TargetLods {
            stamp: frame.presentation_stamp(),
            groups,
            views,
            registered_image,
        }
    }

    pub(super) fn window_submitted(&mut self, world: &World, frame: &RenderFramePacket) {
        let key = key(frame);
        self.pending.retain(|(target, _), _| *target != key.0);
        if self.enabled {
            let capture = self.capture(world, frame);
            self.pending.insert(key, capture);
        }
    }

    pub(super) fn present_window(&mut self, world: &World, frame: &RenderFramePacket) {
        let key = key(frame);
        if let Some(capture) = self.pending.remove(&key)
            && let Some(presented) = world.get_resource::<PresentedLodMeshes3d>()
        {
            presented.publish(world, key.0, capture);
        }
    }

    pub(super) fn submit_image(&mut self, world: &World, frame: &RenderFramePacket) {
        if let Some(presented) = world.get_resource::<PresentedLodMeshes3d>() {
            let capture = self.capture(world, frame);
            presented.publish(world, frame.target().logical_id(), capture);
        }
    }

    pub(super) fn invalidate(&mut self, world: &World, target: RenderTarget) {
        self.pending.retain(|(window, _), _| *window != target);
        if let Some(presented) = world.get_resource::<PresentedLodMeshes3d>()
            && let Ok(mut targets) = presented.0.write()
        {
            targets.remove(&target);
        }
    }

    pub(super) fn detach(&mut self, world: &World) {
        self.pending.clear();
        self.recorded.clear();
        if let Some(presented) = world.get_resource::<PresentedLodMeshes3d>()
            && let Ok(mut targets) = presented.0.write()
        {
            targets.clear();
        }
    }
}

fn key(frame: &RenderFramePacket) -> TargetStamp {
    (frame.target().logical_id(), frame.presentation_stamp())
}
