use std::sync::{Arc, OnceLock};

use nara_core::Vec2;

use super::{
    MAX_COORDINATE, NavMeshError, Topology, directed_edge, validate_counts, validate_navigation,
};
use crate::{
    NavAreaId, NavAreaMask, NavQueryError,
    query::{AREA_COUNT, DEFAULT_AREA_COSTS, valid_cost},
    query2d::surface::{Projection, SurfaceIndex},
};

/// A directed crossing in world XY. Endpoints are projected within `max_snap_distance`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OffMeshLink2d {
    pub start: Vec2,
    pub end: Vec2,
    pub bidirectional: bool,
    pub cost_multiplier: f32,
    pub max_snap_distance: f32,
    pub area: NavAreaId,
    pub tag: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ResolvedLink2d {
    pub(crate) declaration: OffMeshLink2d,
    pub(crate) start: Projection,
    pub(crate) end: Projection,
}

/// A walkable triangle surface in XY. Shared indexed edges act as portals.
#[derive(Clone, Debug)]
pub struct NavMesh2dAsset {
    pub(super) vertices: Arc<[Vec2]>,
    pub(super) triangles: Arc<[[u32; 3]]>,
    pub(super) triangle_areas: Arc<[NavAreaId]>,
    pub(super) area_costs: [f32; AREA_COUNT],
    pub(super) links: Arc<[ResolvedLink2d]>,
    topology: Arc<Topology>,
    surfaces: Arc<OnceLock<SurfaceIndex>>,
}

impl PartialEq for NavMesh2dAsset {
    fn eq(&self, other: &Self) -> bool {
        self.vertices == other.vertices
            && self.triangles == other.triangles
            && self.triangle_areas == other.triangle_areas
            && self.area_costs == other.area_costs
            && self.links == other.links
    }
}

impl NavMesh2dAsset {
    /// Validates a planar mesh and normalizes triangle winding to counterclockwise.
    pub fn new(
        mut vertices: Vec<Vec2>,
        mut triangles: Vec<[u32; 3]>,
    ) -> Result<Self, NavMeshError> {
        validate_counts(vertices.len(), triangles.len())?;
        for (index, vertex) in vertices.iter_mut().enumerate() {
            if !vertex.is_finite() || vertex.abs().max_element() > MAX_COORDINATE {
                return Err(NavMeshError::InvalidVertex(index));
            }
            *vertex = vertex.map(|coordinate| if coordinate == 0.0 { 0.0 } else { coordinate });
        }
        for (index, triangle) in triangles.iter_mut().enumerate() {
            let [Some(&a), Some(&b), Some(&c)] = triangle.map(|i| vertices.get(i as usize)) else {
                return Err(NavMeshError::InvalidTriangle(index));
            };
            let area = (b.as_dvec2() - a.as_dvec2()).perp_dot(c.as_dvec2() - a.as_dvec2());
            if area == 0.0 {
                return Err(NavMeshError::InvalidTriangle(index));
            }
            if area < 0.0 {
                triangle.swap(1, 2);
            }
        }
        let topology = Arc::new(Topology::new(&triangles)?);
        Ok(Self {
            vertices: vertices.into(),
            triangle_areas: vec![NavAreaId::default(); triangles.len()].into(),
            triangles: triangles.into(),
            area_costs: DEFAULT_AREA_COSTS,
            links: Arc::default(),
            topology,
            surfaces: Arc::default(),
        })
    }

    /// Validates area labels, traversal costs, and off-mesh anchors against the surface.
    pub fn with_navigation(
        mut self,
        triangle_areas: Vec<NavAreaId>,
        area_costs: [f32; AREA_COUNT],
        links: Vec<OffMeshLink2d>,
    ) -> Result<Self, NavMeshError> {
        validate_navigation(
            self.triangles.len(),
            &triangle_areas,
            &area_costs,
            links.len(),
        )?;
        self.links = links
            .into_iter()
            .enumerate()
            .map(|(index, link)| {
                self.resolve_link(link)
                    .map_err(|source| NavMeshError::InvalidLink { index, source })
            })
            .collect::<Result<_, _>>()?;
        self.triangle_areas = triangle_areas.into();
        self.area_costs = area_costs;
        Ok(self)
    }

    fn resolve_link(&self, link: OffMeshLink2d) -> Result<ResolvedLink2d, NavQueryError> {
        if !NavAreaMask::ALL.contains(link.area) {
            return Err(NavQueryError::InvalidArea(link.area));
        }
        if !valid_cost(link.cost_multiplier) {
            return Err(NavQueryError::InvalidCost);
        }
        if !link.max_snap_distance.is_finite() {
            return Err(NavQueryError::InvalidLinkEndpoints);
        }
        let snap = |point| {
            self.surface_index()
                .project(point, link.max_snap_distance, |_| Some(true))
                .ok_or(NavQueryError::InvalidLinkEndpoints)
        };
        Ok(ResolvedLink2d {
            declaration: link,
            start: snap(link.start)?,
            end: snap(link.end)?,
        })
    }

    #[must_use]
    pub fn vertices(&self) -> &[Vec2] {
        &self.vertices
    }

    #[must_use]
    pub fn triangles(&self) -> &[[u32; 3]] {
        &self.triangles
    }

    #[must_use]
    pub fn triangle_areas(&self) -> &[NavAreaId] {
        &self.triangle_areas
    }

    #[must_use]
    pub fn area_cost(&self, area: NavAreaId) -> Option<f32> {
        self.area_costs.get(usize::from(area.0)).copied()
    }

    pub fn off_mesh_links(&self) -> impl ExactSizeIterator<Item = OffMeshLink2d> + '_ {
        self.links.iter().map(|link| link.declaration)
    }

    /// Component ID before off-mesh links, equal to the lowest triangle index on the island.
    #[must_use]
    pub fn component_id(&self, triangle: u32) -> Option<usize> {
        self.topology.components.get(triangle as usize).copied()
    }

    /// Edges in indexed order. The flag identifies shared portals.
    pub fn edges(&self) -> impl ExactSizeIterator<Item = ([Vec2; 2], bool)> + '_ {
        self.topology
            .edges
            .iter()
            .map(|&(edge, portal)| (edge.map(|index| self.vertices[index as usize]), portal))
    }

    pub(crate) fn costs(&self) -> &[f32; AREA_COUNT] {
        &self.area_costs
    }

    pub(crate) fn resolved_links(&self) -> &[ResolvedLink2d] {
        &self.links
    }

    pub(crate) fn surface_index(&self) -> &SurfaceIndex {
        self.surfaces.get_or_init(|| SurfaceIndex::new(self))
    }

    pub(crate) fn portals(&self, triangle: u32) -> &[Option<usize>; 3] {
        &self.topology.opposite[triangle as usize]
    }

    pub(crate) fn edge(&self, id: usize) -> [Vec2; 2] {
        directed_edge(self.triangles[id / 3], id % 3).map(|index| self.vertices[index as usize])
    }
}
