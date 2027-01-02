//! Shared ECS extraction for per-view CPU visibility. No dependency on a renderer or window.
use crate::{
    MeshletCullingSeam, MeshletData3d, MeshletView, PortalLink3d, PortalRoom3d, PortalRoomId,
    PortalVisibilityConfig, PortalVisibilityGraph, SoftwareDepthBuffer, SoftwareOccluder3d,
    SoftwareOccluderConfig,
    software_occluder::DepthProjection,
    visibility::{PortalScratch, RoomVisibility},
};
use nara_asset::model::MeshAsset;
use nara_core::{Aabb3d, Affine3A, Mat4, Vec3};
use nara_ecs::{CachedQuery, Entity, World};
use nara_render_data::{CameraPresentationPoses, RenderLayers};
use nara_scene::spatial::{GlobalTransform, InheritedVisibility, WorldOriginOffset3d};
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Default)]
pub struct VisibilityScene3d {
    rooms: CachedQuery<(Entity, &'static PortalRoom3d)>,
    links: CachedQuery<(Entity, &'static PortalLink3d)>,
    walls: CachedQuery<(Entity, &'static SoftwareOccluder3d)>,
    members: CachedQuery<(Entity, &'static PortalRoomId)>,
    clusters: CachedQuery<(Entity, &'static MeshletData3d)>,
    room_inputs: Vec<(Entity, PortalRoom3d)>,
    link_inputs: Vec<(Entity, PortalLink3d)>,
    baked_rooms: Vec<PortalRoom3d>,
    baked_links: Vec<PortalLink3d>,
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
        self.membership.clear();
        self.occluders.clear();
        self.tables.clear();
        let active = |id| world.get::<InheritedVisibility>(id).is_none_or(|v| v.get());
        if world.contains_resource::<PortalVisibilityConfig>() {
            // Baked geometry is absolute. Global transforms, draw bounds and eyes
            // already use the current local frame and must not be rebased again.
            let origin = world
                .get_resource::<WorldOriginOffset3d>()
                .copied()
                .unwrap_or_default();
            let local = |p: Vec3| origin.world_f64_to_local(p.as_dvec3().to_array());
            self.room_inputs.clear();
            self.room_inputs.extend(
                self.rooms
                    .iter(world)
                    .filter(|(id, _)| active(*id))
                    .filter_map(|(entity, r)| {
                        Some((
                            entity,
                            PortalRoom3d {
                                id: r.id,
                                bounds: Aabb3d::from_points([
                                    local(r.bounds.min()),
                                    local(r.bounds.max()),
                                ])?,
                            },
                        ))
                    }),
            );
            self.room_inputs
                .sort_unstable_by_key(|(id, _)| id.to_bits());
            let rooms = self.room_inputs.drain(..).map(|(_, r)| r);
            let changed = refresh(&mut self.baked_rooms, rooms, PartialEq::eq);
            if self.baked_rooms.is_empty() {
                self.graph = None;
            } else {
                self.link_inputs.clear();
                self.link_inputs.extend(
                    self.links
                        .iter(world)
                        .filter(|(id, l)| l.open && active(*id))
                        .map(|(entity, l)| {
                            (
                                entity,
                                PortalLink3d {
                                    corners: l.corners.map(local),
                                    ..*l
                                },
                            )
                        }),
                );
                self.link_inputs
                    .sort_unstable_by_key(|(id, _)| id.to_bits());
                let links = self.link_inputs.drain(..).map(|(_, l)| l);
                let links_changed = refresh(&mut self.baked_links, links, |a, b| {
                    a.from == b.from
                        && a.to == b.to
                        && a.two_way == b.two_way
                        && a.corners.iter().zip(b.corners).all(|(p, q)| {
                            p.to_array().map(f32::to_bits) == q.to_array().map(f32::to_bits)
                        })
                });
                if changed || links_changed || self.graph.is_none() {
                    self.graph = Some(PortalVisibilityGraph::new(
                        &self.baked_rooms,
                        &self.baked_links,
                    ));
                }
                self.membership
                    .extend(self.members.iter(world).map(|(id, room)| (id, *room)));
            }
        } else {
            self.graph = None;
        }
        if let Some(config) = world.get_resource::<SoftwareOccluderConfig>() {
            self.config = *config;
            for (id, wall) in self.walls.iter(world) {
                if wall.enabled && active(id) {
                    let model = world
                        .get::<GlobalTransform>(id)
                        .map_or(Mat4::IDENTITY, |global| {
                            world
                                .get_resource::<CameraPresentationPoses>()
                                .map_or_else(|| global.affine(), |poses| poses.resolve(id, global))
                                .into()
                        });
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
        self.prepare_for_view(view, view.clip, true, scratch, sees)
    }
    /// `view.clip` measures unjittered pixel size. `clip` includes the temporal
    /// guard band for conservative visibility. Only opted-in views use the PVS.
    pub fn prepare_for_view<'a>(
        &'a self,
        view: MeshletView,
        clip: Mat4,
        use_portals: bool,
        scratch: &'a mut VisibilityScratch3d,
        sees: impl Fn(Entity, RenderLayers) -> bool,
    ) -> Option<VisibilityView3d<'a>> {
        if self.is_empty() {
            return None;
        }
        let rooms = self.graph.as_ref().filter(|_| use_portals).map(|graph| {
            graph.traverse_into(view.eye, clip, &mut scratch.portals);
            RoomFilter {
                graph,
                scratch: &scratch.portals,
                membership: &self.membership,
                clip,
            }
        });
        let projection = DepthProjection {
            clip,
            eye: view.eye,
        };
        let mut walls = self
            .occluders
            .iter()
            .filter(|(id, layers, _, _)| sees(*id, *layers))
            .peekable();
        let depth = walls.peek().is_some().then(|| {
            let buffer = VisibilityScratch3d::clear(&mut scratch.depth, self.config);
            for (id, _, model, wall) in walls {
                let affine = Affine3A::from_mat4(*model);
                let det = affine.matrix3.determinant();
                if !det.is_finite() || det == 0. {
                    continue;
                }
                if let Some(filter) = &rooms
                    && self.membership.contains_key(id)
                {
                    let Some(bounds) = Aabb3d::from_points(wall.vertices.iter().copied())
                        .and_then(|b| b.transformed(affine))
                    else {
                        continue;
                    };
                    if filter.classify(*id, &bounds) != RoomVisibility::Visible {
                        continue;
                    }
                }
                buffer.rasterize_model(wall, projection, *model, det < 0.);
            }
            &*buffer
        });
        Some(VisibilityView3d {
            scene: self,
            view,
            rooms,
            projection,
            depth,
        })
    }
}
fn refresh<T>(
    snapshot: &mut Vec<T>,
    values: impl Iterator<Item = T>,
    same: impl Fn(&T, &T) -> bool,
) -> bool {
    let mut count = 0;
    let mut changed = false;
    for item in values {
        if let Some(old) = snapshot.get_mut(count) {
            if !same(old, &item) {
                *old = item;
                changed = true;
            }
        } else {
            snapshot.push(item);
            changed = true;
        }
        count += 1;
    }
    changed |= snapshot.len() != count;
    snapshot.truncate(count);
    changed
}
struct RoomFilter<'a> {
    graph: &'a PortalVisibilityGraph,
    scratch: &'a PortalScratch,
    membership: &'a HashMap<Entity, PortalRoomId>,
    clip: Mat4,
}
impl RoomFilter<'_> {
    fn classify(&self, id: Entity, bounds: &Aabb3d) -> RoomVisibility {
        self.membership
            .get(&id)
            .map_or(RoomVisibility::Visible, |&room| {
                self.graph.classify(self.scratch, room, bounds, self.clip)
            })
    }
}
#[derive(Default)]
pub struct VisibilityScratch3d {
    portals: PortalScratch,
    depth: Option<(u32, u32, SoftwareDepthBuffer)>,
}
impl VisibilityScratch3d {
    fn clear(
        depth: &mut Option<(u32, u32, SoftwareDepthBuffer)>,
        config: SoftwareOccluderConfig,
    ) -> &mut SoftwareDepthBuffer {
        let SoftwareOccluderConfig { width, height } = config;
        let [width, height] = SoftwareDepthBuffer::dimensions(width, height);
        if depth
            .as_ref()
            .is_some_and(|(w, h, _)| (*w, *h) != (width, height))
        {
            *depth = None;
        }
        let buffer = &mut depth
            .get_or_insert_with(|| (width, height, SoftwareDepthBuffer::new(width, height)))
            .2;
        buffer.clear();
        buffer
    }
}
pub struct VisibilityView3d<'a> {
    scene: &'a VisibilityScene3d,
    view: MeshletView,
    rooms: Option<RoomFilter<'a>>,
    projection: DepthProjection,
    depth: Option<&'a SoftwareDepthBuffer>,
}
impl VisibilityView3d<'_> {
    pub fn is_room_visible(&self, id: Entity, bounds: &Aabb3d) -> bool {
        self.rooms
            .as_ref()
            .is_none_or(|filter| filter.classify(id, bounds) != RoomVisibility::Hidden)
    }
    pub fn is_visible(&self, id: Entity, bounds: &Aabb3d) -> bool {
        self.is_room_visible(id, bounds)
            && self
                .depth
                .is_none_or(|depth| !depth.occluded(bounds, self.projection))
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
