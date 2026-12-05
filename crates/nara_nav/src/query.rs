use std::sync::Arc;

use glam::{DVec2, DVec3, Vec3Swizzles};
use nara_core::Vec3;
use nara_ecs::Resource;
use rstar::{AABB, PointDistance, RTree, RTreeObject};

use crate::{NavMeshAsset, NavMeshError};

mod corridor;
mod filter;
mod funnel;
mod surface;

use corridor::{ArrivalId, Corridor, TriangleGraph};
pub use filter::{
    NavAreaId, NavAreaMask, NavQueryError, NavQueryFilter, OffMeshLink3d, OffMeshLinkId,
};
pub(crate) use surface::Carve;
pub use surface::NavRaycastHit;

/// Terrain-height waypoints and any off-mesh crossings between them.
#[derive(Clone, Debug, PartialEq)]
pub struct NavPath3d {
    points: Vec<Vec3>,
    links: Vec<NavPathLink>,
    triangles: Vec<u32>,
}

impl NavPath3d {
    #[must_use]
    pub fn points(&self) -> &[Vec3] {
        &self.points
    }

    /// The off-mesh segments, in travel order. Each uses two consecutive waypoints.
    #[must_use]
    pub fn links(&self) -> &[NavPathLink] {
        &self.links
    }
}

/// A directed off-mesh crossing in a returned path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NavPathLink {
    pub id: OffMeshLinkId,
    pub tag: u32,
    /// Index of the entry waypoint in [`NavPath3d::points`]. The exit is the next waypoint.
    pub start_index: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct NavPathResult {
    pub path: NavPath3d,
    /// The last waypoint is the closest reachable position to the requested goal.
    pub is_partial: bool,
}

/// Any-angle navigation over a cooked 3D mesh. Endpoint heights distinguish overlapping floors.
/// Indexed portals and explicit links connect the surfaces. Runtime area assignments and obstacle
/// carves belong to this query and leave the cooked asset unchanged.
#[derive(Debug, Default, Resource)]
pub struct NavMeshQuery {
    surface: Option<SurfaceQuery>,
    filter: NavQueryFilter,
    revision: Arc<()>,
    carve_revision: Arc<()>,
}

#[derive(Debug)]
struct SurfaceQuery {
    asset: Arc<NavMeshAsset>,
    graph: TriangleGraph,
    surfaces: RTree<SurfaceTriangle>,
    areas: Vec<NavAreaId>,
    carved: Vec<bool>,
    carves: Vec<Carve>,
}

impl NavMeshQuery {
    pub fn new(asset: Arc<NavMeshAsset>) -> Result<Self, NavMeshError> {
        let graph = TriangleGraph::new(&asset);
        let row_count = asset.triangles().len();
        let surfaces = RTree::bulk_load(
            (0..row_count as u32)
                .map(|index| SurfaceTriangle::new(&asset, index))
                .collect(),
        );
        Ok(Self {
            surface: Some(SurfaceQuery {
                asset,
                graph,
                surfaces,
                areas: vec![NavAreaId::default(); row_count],
                carved: vec![false; row_count],
                carves: Vec::new(),
            }),
            ..Self::default()
        })
    }

    #[must_use]
    pub fn mesh(&self) -> Option<&NavMeshAsset> {
        self.asset().map(Arc::as_ref)
    }

    #[must_use]
    pub fn filter(&self) -> &NavQueryFilter {
        &self.filter
    }

    /// Sets the default for queries and autonomous steering. Explicit filters can override it.
    pub fn set_filter(&mut self, filter: NavQueryFilter) {
        if self.filter != filter {
            self.filter = filter;
            self.revision = Arc::new(());
        }
    }

    /// Labels a triangle using its index in [`NavMeshAsset::triangles`].
    pub fn set_triangle_area(
        &mut self,
        triangle: u32,
        area: NavAreaId,
    ) -> Result<(), NavQueryError> {
        if !NavAreaMask::ALL.contains(area) {
            return Err(NavQueryError::InvalidArea(area));
        }
        let surface = self.surface.as_mut().ok_or(NavQueryError::NoMesh)?;
        let current = surface
            .areas
            .get_mut(triangle as usize)
            .ok_or(NavQueryError::InvalidTriangle(triangle))?;
        if *current != area {
            *current = area;
            self.revision = Arc::new(());
        }
        Ok(())
    }

    /// Projects both anchors onto the base mesh in 3D. Each direction can be used while its
    /// anchors and area pass the route's filter and current carves.
    pub fn add_off_mesh_link(
        &mut self,
        link: OffMeshLink3d,
        max_snap_distance: f32,
    ) -> Result<OffMeshLinkId, NavQueryError> {
        if !NavAreaMask::ALL.contains(link.area) {
            return Err(NavQueryError::InvalidArea(link.area));
        }
        if !link.cost_multiplier.is_finite() || link.cost_multiplier <= 0.0 {
            return Err(NavQueryError::InvalidCost);
        }
        let surface = self.surface.as_mut().ok_or(NavQueryError::NoMesh)?;
        let start = surface.project(link.start, max_snap_distance, |_| Some(true));
        let end = surface.project(link.end, max_snap_distance, |_| Some(true));
        let (Some(start), Some(end)) = (start, end) else {
            return Err(NavQueryError::InvalidLinkEndpoints);
        };
        let id = surface.graph.add_link(link, start, end)?;
        self.revision = Arc::new(());
        Ok(id)
    }

    /// Removes both directions of a registered link and reports whether it existed.
    pub fn remove_off_mesh_link(&mut self, id: OffMeshLinkId) -> bool {
        let removed = self
            .surface
            .as_mut()
            .is_some_and(|surface| surface.graph.remove_link(id));
        if removed {
            self.revision = Arc::new(());
        }
        removed
    }

    /// Projects in 3D onto the closest walkable triangle within `max_distance` scene units.
    #[must_use]
    pub fn project(&self, point: Vec3, max_distance: f32) -> Option<Vec3> {
        self.project_with_filter(point, max_distance, &self.filter)
    }

    #[must_use]
    pub fn project_with_filter(
        &self,
        point: Vec3,
        max_distance: f32,
        filter: &NavQueryFilter,
    ) -> Option<Vec3> {
        let surface = self.surface.as_ref()?;
        surface
            .project(point, max_distance, |id| {
                surface.walkable(id, filter).then_some(true)
            })
            .map(|projection| projection.position.as_vec3())
    }

    /// Finds a complete path under the default filter. Its last point is the projected goal.
    #[must_use]
    pub fn find_path(&self, start: Vec3, goal: Vec3, max_snap_distance: f32) -> Option<NavPath3d> {
        self.find_path_with_options(start, goal, max_snap_distance, &self.filter, false)
            .map(|result| result.path)
    }

    /// Searches portal midpoints and link anchors by weighted 3D distance, then pulls a
    /// height-aware path through that corridor. Walking legs use the area of the current
    /// triangle. Each link uses its area cost times its own multiplier.
    ///
    /// Endpoints select the closest triangle in 3D within `max_snap_distance`, preferring a
    /// walkable triangle at equal distance. The start must be walkable. With `allow_partial`, an
    /// unreachable goal (including one outside snap range) selects the closest point to the
    /// requested goal, measured in 3D over all reachable triangles. Ties favor lower route cost.
    #[must_use]
    pub fn find_path_with_options(
        &self,
        start: Vec3,
        goal: Vec3,
        max_snap_distance: f32,
        filter: &NavQueryFilter,
        allow_partial: bool,
    ) -> Option<NavPathResult> {
        let surface = self.surface.as_ref()?;
        if !goal.is_finite() {
            return None;
        }
        let preference = |id| Some(surface.walkable(id, filter));
        let start = surface
            .project(start, max_snap_distance, preference)
            .filter(|start| surface.walkable(start.triangle, filter))?;
        let snapped_goal = surface
            .project(goal, max_snap_distance, preference)
            .filter(|goal| surface.walkable(goal.triangle, filter));
        let corridor =
            surface.corridor(start, snapped_goal, goal.as_dvec3(), filter, allow_partial)?;
        Some(surface.make_path(start, corridor))
    }

    pub(crate) fn revision(&self) -> &Arc<()> {
        &self.revision
    }

    pub(crate) fn carve_revision(&self) -> &Arc<()> {
        &self.carve_revision
    }

    pub(crate) fn asset(&self) -> Option<&Arc<NavMeshAsset>> {
        Some(&self.surface.as_ref()?.asset)
    }

    pub(crate) fn route_is_open(
        &self,
        path: &NavPath3d,
        next: usize,
        position: Vec3,
        filter: &NavQueryFilter,
    ) -> bool {
        let Some(surface) = self.surface.as_ref() else {
            return false;
        };
        let current = surface.vertical_projection(position.as_dvec3(), filter);
        if current.is_some_and(|point| !surface.walkable(point.triangle, filter)) {
            return false;
        }
        let first = current
            .and_then(|point| path.triangles.iter().position(|&id| id == point.triangle))
            .unwrap_or(0);
        path.triangles[first..]
            .iter()
            .all(|&id| surface.walkable(id, filter))
            && path
                .links
                .iter()
                .filter(|link| link.start_index + 1 >= next)
                .all(|marker| {
                    surface
                        .graph
                        .link(marker.id)
                        .is_some_and(|link| filter.area_mask.contains(link.area))
                })
    }
}

#[derive(Clone, Copy, Debug)]
struct Projection {
    position: DVec3,
    triangle: u32,
}

impl SurfaceQuery {
    fn walkable(&self, index: u32, filter: &NavQueryFilter) -> bool {
        !self.carved[index as usize] && filter.area_mask.contains(self.areas[index as usize])
    }

    fn triangle(&self, index: u32) -> SurfaceTriangle {
        SurfaceTriangle::new(&self.asset, index)
    }

    // A preference returns None to skip a face, or a rank for equal-distance projections.
    fn project(
        &self,
        point: Vec3,
        max_distance: f32,
        preference: impl Fn(u32) -> Option<bool>,
    ) -> Option<Projection> {
        if !point.is_finite() || !max_distance.is_finite() || max_distance < 0.0 {
            return None;
        }
        let point = point.as_dvec3();
        let mut limit = f64::from(max_distance).powi(2);
        let mut best = None;
        for (surface, distance) in self
            .surfaces
            .nearest_neighbor_iter_with_distance_2(point.to_array())
        {
            if distance > limit {
                break;
            }
            if let Some(preferred) = preference(surface.index) {
                let rank = (distance, !preferred, surface.index);
                if best.as_ref().is_none_or(|(current, _)| rank < *current) {
                    best = Some((rank, surface));
                    limit = distance;
                }
            }
        }
        best.map(|(_, surface)| Projection {
            position: surface.closest(point),
            triangle: surface.index,
        })
    }

    fn make_path(&self, start: Projection, corridor: Corridor) -> NavPathResult {
        let mut points = vec![start.position.as_vec3()];
        let mut triangles = vec![start.triangle];
        let mut links = Vec::new();
        let mut portals = Vec::new();
        let mut section_start = start.position;
        for arrival in corridor.arrivals {
            match arrival {
                ArrivalId::Portal(edge) => {
                    portals.push(corridor::edge(&self.asset, edge));
                    triangles.push((edge / 3) as u32);
                }
                ArrivalId::Link(key) => {
                    let (link, from, to) = self.graph.traverse(key);
                    points.extend(
                        funnel::pull(&self.asset, &portals, section_start, from.position)
                            .into_iter()
                            .skip(1),
                    );
                    links.push(NavPathLink {
                        id: key.id,
                        tag: link.tag,
                        start_index: points.len() - 1,
                    });
                    points.push(to.position.as_vec3());
                    triangles.push(to.triangle);
                    section_start = to.position;
                    portals.clear();
                }
                ArrivalId::Start | ArrivalId::Goal => {}
            }
        }
        points.extend(
            funnel::pull(&self.asset, &portals, section_start, corridor.end)
                .into_iter()
                .skip(1),
        );
        NavPathResult {
            path: NavPath3d {
                points,
                links,
                triangles,
            },
            is_partial: corridor.is_partial,
        }
    }
}

#[derive(Debug)]
struct SurfaceTriangle {
    index: u32,
    points: [DVec3; 3],
}

impl SurfaceTriangle {
    fn new(asset: &NavMeshAsset, index: u32) -> Self {
        Self {
            index,
            points: asset.triangles()[index as usize]
                .map(|vertex| asset.vertices()[vertex as usize].as_dvec3()),
        }
    }

    fn closest(&self, point: DVec3) -> DVec3 {
        let [a, b, c] = self.points;
        let ab = b - a;
        let ac = c - a;
        let normal = ab.cross(ac);
        let denominator = normal.length_squared();
        let offset = point - a;
        let u = offset.cross(ac).dot(normal) / denominator;
        let v = ab.cross(offset).dot(normal) / denominator;
        if u >= 0.0 && v >= 0.0 && u + v <= 1.0 {
            return point - normal * (offset.dot(normal) / denominator);
        }
        let on_edge = |first: DVec3, second: DVec3| {
            let direction = second - first;
            first
                + direction
                    * ((point - first).dot(direction) / direction.length_squared()).clamp(0.0, 1.0)
        };
        let [ab, bc, ca] = [on_edge(a, b), on_edge(b, c), on_edge(c, a)];
        let closest = |left: DVec3, right: DVec3| {
            if left.distance_squared(point) <= right.distance_squared(point) {
                left
            } else {
                right
            }
        };
        closest(closest(ab, bc), ca)
    }

    fn xz(&self) -> [DVec2; 3] {
        self.points.map(|point| point.xz())
    }
}

impl RTreeObject for SurfaceTriangle {
    type Envelope = AABB<[f64; 3]>;

    fn envelope(&self) -> Self::Envelope {
        let [a, b, c] = self.points;
        AABB::from_corners(a.min(b).min(c).to_array(), a.max(b).max(c).to_array())
    }
}

impl PointDistance for SurfaceTriangle {
    fn distance_2(&self, point: &[f64; 3]) -> f64 {
        let point = DVec3::from_array(*point);
        self.closest(point).distance_squared(point)
    }
}

#[cfg(test)]
mod tests;
