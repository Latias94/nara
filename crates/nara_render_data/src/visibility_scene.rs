//! Shared ECS extraction for per-view CPU visibility. No dependency on a renderer or window.
use crate::{
    MeshletCullingSeam, MeshletData3d, MeshletView, PortalLink3d, PortalRoom3d, PortalRoomId,
    PortalVisibilityConfig, PortalVisibilityGraph, PortalVisibilityResult, RenderLayers,
    SoftwareDepthBuffer, SoftwareOccluder3d, SoftwareOccluderConfig,
};
use nara_asset::model::MeshAsset;
use nara_core::{Aabb3d, Affine3A, Mat4};
use nara_ecs::{CachedQuery, Entity, World};
use nara_scene::spatial::{GlobalTransform3d, InheritedVisibility};
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Default)]
pub struct VisibilityScene3d {
    rooms: CachedQuery<(Entity, &'static PortalRoom3d)>,
    links: CachedQuery<(Entity, &'static PortalLink3d)>,
    walls: CachedQuery<(Entity, &'static SoftwareOccluder3d)>,
    members: CachedQuery<(Entity, &'static PortalRoomId)>,
    clusters: CachedQuery<(Entity, &'static MeshletData3d)>,
    graph: Option<PortalVisibilityGraph>,
    membership: HashMap<Entity, PortalRoomId>,
    occluders: Vec<(Entity, RenderLayers, Mat4, SoftwareOccluder3d)>,
    config: SoftwareOccluderConfig,
    tables: HashMap<Entity, MeshletData3d>,
}
impl VisibilityScene3d {
    pub fn is_empty(&self) -> bool {
        self.graph.is_none() && self.occluders.is_empty() && self.tables.is_empty()
    }

    pub fn capture(&mut self, world: &World) {
        self.graph = None;
        self.membership.clear();
        self.occluders.clear();
        self.tables.clear();
        let active = |id| world.get::<InheritedVisibility>(id).is_none_or(|v| v.get());
        if world.contains_resource::<PortalVisibilityConfig>() {
            let rooms: Vec<_> = self
                .rooms
                .iter(world)
                .filter(|(id, _)| active(*id))
                .map(|(_, room)| *room)
                .collect();
            if !rooms.is_empty() {
                let links: Vec<_> = self
                    .links
                    .iter(world)
                    .filter(|(id, link)| link.open && active(*id))
                    .map(|(_, link)| *link)
                    .collect();
                self.graph = Some(PortalVisibilityGraph::new(&rooms, &links));
                self.membership
                    .extend(self.members.iter(world).map(|(id, room)| (id, *room)));
            }
        }
        if let Some(config) = world.get_resource::<SoftwareOccluderConfig>() {
            self.config = *config;
            for (id, wall) in self.walls.iter(world) {
                if wall.enabled && active(id) {
                    let model = world
                        .get::<GlobalTransform3d>(id)
                        .map_or(Mat4::IDENTITY, |t| Mat4::from(t.affine()));
                    let layers = world.get::<RenderLayers>(id).copied().unwrap_or_default();
                    self.occluders.push((id, layers, model, wall.clone()));
                }
            }
        }
        if world.contains_resource::<MeshletCullingSeam>() {
            self.tables.extend(
                self.clusters
                    .iter(world)
                    .map(|(id, data)| (id, data.clone())),
            );
        }
    }
    pub fn prepare<'a>(
        &'a self,
        view: MeshletView,
        scratch: &'a mut VisibilityScratch3d,
        sees: impl Fn(Entity, RenderLayers) -> bool,
    ) -> Option<VisibilityView3d<'a>> {
        if self.is_empty() {
            return None;
        }
        let rooms = self.graph.as_ref().map(|g| g.traverse(view.eye, view.clip));
        let mut walls = self
            .occluders
            .iter()
            .filter(|(id, layers, _, _)| sees(*id, *layers))
            .peekable();
        let depth = walls.peek().is_some().then(|| {
            let buffer = scratch.clear(self.config);
            for (_, _, model, wall) in walls {
                buffer.rasterize(wall, view.clip * *model);
            }
            &*buffer
        });
        Some(VisibilityView3d {
            scene: self,
            view,
            rooms,
            depth,
        })
    }
}
#[derive(Default)]
pub struct VisibilityScratch3d {
    depth: Option<(u32, u32, SoftwareDepthBuffer)>,
}
impl VisibilityScratch3d {
    fn clear(&mut self, config: SoftwareOccluderConfig) -> &mut SoftwareDepthBuffer {
        let SoftwareOccluderConfig { width, height } = config;
        if self
            .depth
            .as_ref()
            .is_none_or(|(w, h, _)| (*w, *h) != (width, height))
        {
            self.depth = Some((width, height, SoftwareDepthBuffer::new(width, height)));
        }
        let buffer = &mut self.depth.as_mut().unwrap().2;
        buffer.clear();
        buffer
    }
}
pub struct VisibilityView3d<'a> {
    scene: &'a VisibilityScene3d,
    view: MeshletView,
    rooms: Option<PortalVisibilityResult>,
    depth: Option<&'a SoftwareDepthBuffer>,
}
impl VisibilityView3d<'_> {
    pub fn is_visible(&self, id: Entity, bounds: &Aabb3d) -> bool {
        if let Some(rooms) = &self.rooms
            && let Some(&room) = self.scene.membership.get(&id)
            && self
                .scene
                .graph
                .as_ref()
                .is_some_and(|graph| graph.contains(room))
            && !rooms.is_aabb_visible(room, bounds, self.view.clip)
        {
            return false;
        }
        self.depth
            .is_none_or(|depth| !depth.is_aabb_occluded(bounds, self.view.clip))
    }
    pub fn mesh_visible(
        &self,
        id: Entity,
        source: &Arc<MeshAsset>,
        transform: Affine3A,
        cones: bool,
    ) -> bool {
        self.scene.tables.get(&id).is_none_or(|data| {
            !data.matches(source) || self.view.any_visible(data.table(), transform, cones)
        })
    }
}
