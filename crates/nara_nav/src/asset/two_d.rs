use std::sync::{Arc, OnceLock};

use glam::DVec2;
use nara_core::Vec2;

use super::{
    LinkBudget, LinkKey, MAX_COORDINATE, NavMeshError, Topology, cooked, directed_edge, link_error,
    validate_counts, validate_navigation,
};
use crate::{
    NavAreaId, NavAreaMask, NavQueryError,
    filter::{AREA_COUNT, DEFAULT_AREA_COSTS, valid_cost},
    query2d::surface::{AnchorFeature, SurfaceIndex, orient},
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

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct LinkAnchor2d {
    pub(crate) position: DVec2,
    pub(crate) faces: Arc<[u32]>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ResolvedLink2d {
    pub(crate) declaration: OffMeshLink2d,
    pub(crate) endpoints: [DVec2; 2],
    pub(crate) start: LinkAnchor2d,
    pub(crate) end: LinkAnchor2d,
}

impl ResolvedLink2d {
    pub(crate) fn key(&self) -> LinkKey<2> {
        LinkKey::new(
            [&self.start, &self.end].map(|anchor| (anchor.faces[0], anchor.position.to_array())),
            self.declaration.bidirectional,
            self.declaration.cost_multiplier,
            self.declaration.area,
            self.declaration.tag,
        )
    }

    pub(crate) fn incident_faces(&self) -> impl Iterator<Item = u32> + Clone {
        self.start.faces.iter().copied().chain(
            self.end
                .faces
                .iter()
                .copied()
                .filter(|face| self.start.faces.binary_search(face).is_err()),
        )
    }
}

/// A walkable triangle surface in XY. Shared indexed edges act as portals.
#[derive(Clone, Debug)]
pub struct NavMesh2dAsset {
    pub(super) product: cooked::Product<2>,
    pub(super) vertices: Arc<[Vec2]>,
    // Runtime cuts may share a rounded Vec2 while defining distinct portals.
    precise: Option<Arc<[DVec2]>>,
    pub(super) triangles: Arc<[[u32; 3]]>,
    pub(super) triangle_areas: Arc<[NavAreaId]>,
    pub(super) area_costs: [f32; AREA_COUNT],
    pub(super) links: Arc<[ResolvedLink2d]>,
    topology: Arc<Topology>,
    surfaces: Arc<OnceLock<SurfaceIndex>>,
    faces: Arc<OnceLock<Vec<Arc<[u32]>>>>,
}

impl PartialEq for NavMesh2dAsset {
    fn eq(&self, other: &Self) -> bool {
        self.digest() == other.digest()
            && self.vertices == other.vertices
            && self.precise == other.precise
            && self.triangles == other.triangles
            && self.triangle_areas == other.triangle_areas
            && self.area_costs == other.area_costs
            && self.links == other.links
    }
}

impl NavMesh2dAsset {
    pub(crate) fn translate_origin(&mut self, delta: DVec2) {
        let precise: Vec<_> = (0..self.vertices.len())
            .map(|index| {
                self.precise
                    .as_ref()
                    .map_or(self.vertices[index].as_dvec2(), |points| points[index])
                    + delta
            })
            .collect();
        self.vertices = precise.iter().map(|point| point.as_vec2()).collect();
        self.precise = Some(precise.into());
        for link in Arc::make_mut(&mut self.links) {
            link.start.position += delta;
            link.end.position += delta;
            link.endpoints = link.endpoints.map(|point| point + delta);
            let [start, end] = link.endpoints.map(DVec2::as_vec2);
            link.declaration.start = start;
            link.declaration.end = end;
        }
        self.surfaces = Arc::default();
    }

    /// Validates a planar mesh and normalizes triangle winding to counterclockwise.
    pub fn new(vertices: Vec<Vec2>, triangles: Vec<[u32; 3]>) -> Result<Self, NavMeshError> {
        Self::from_points(
            vertices.into_iter().map(Vec2::as_dvec2).collect(),
            triangles,
            |vertices, triangles| {
                cooked::Product::compile(
                    vertices.iter().map(|v| v.to_array()).collect(),
                    triangles,
                    hodox_cook::ProfileProduct {
                        profile: hodox::identity::AgentProfile::humanoid_default(),
                        wall_clearance: hodox::identity::WallClearanceConvention::SolidBoundary,
                    },
                )
            },
        )
    }

    pub(super) fn from_points(
        mut vertices: Vec<DVec2>,
        mut triangles: Vec<[u32; 3]>,
        product: impl FnOnce(&[DVec2], &[[u32; 3]]) -> Result<cooked::Product<2>, NavMeshError>,
    ) -> Result<Self, NavMeshError> {
        validate_counts(vertices.len(), triangles.len())?;
        for (index, vertex) in vertices.iter_mut().enumerate() {
            if !vertex.is_finite() || vertex.abs().max_element() > f64::from(MAX_COORDINATE) {
                return Err(NavMeshError::InvalidVertex(index));
            }
            *vertex = vertex.map(|coordinate| if coordinate == 0.0 { 0.0 } else { coordinate });
        }
        for (index, triangle) in triangles.iter_mut().enumerate() {
            let [Some(&a), Some(&b), Some(&c)] = triangle.map(|i| vertices.get(i as usize)) else {
                return Err(NavMeshError::InvalidTriangle(index));
            };
            let area = orient(a, b, c);
            if area == 0.0 {
                return Err(NavMeshError::InvalidTriangle(index));
            }
            if area < 0.0 {
                triangle.swap(1, 2);
            }
        }
        let topology = Arc::new(Topology::new(&triangles)?);
        let product = product(&vertices, &triangles)?;
        Ok(Self {
            product,
            vertices: vertices.iter().map(|p| p.as_vec2()).collect(),
            precise: vertices
                .iter()
                .any(|p| p.as_vec2().as_dvec2() != *p)
                .then(|| vertices.into()),
            triangle_areas: vec![NavAreaId::default(); triangles.len()].into(),
            triangles: triangles.into(),
            area_costs: DEFAULT_AREA_COSTS,
            links: Arc::default(),
            topology,
            surfaces: Arc::default(),
            faces: Arc::default(),
        })
    }

    pub(crate) fn carved(
        &self,
        points: Vec<DVec2>,
        triangles: Vec<[u32; 3]>,
        areas: Vec<NavAreaId>,
    ) -> Option<Self> {
        validate_counts(points.len(), triangles.len()).ok()?;
        // Never normalize an inverted child independently of its neighbors.
        for face in &triangles {
            let [a, b, c] = face.map(|i| points[i as usize]);
            if !a.is_finite() || !b.is_finite() || !c.is_finite() || orient(a, b, c) <= 0. {
                return None;
            }
        }
        // Topology checks directed edge incidence and pairs opposite half-edges.
        let topology = Arc::new(Topology::new(&triangles).ok()?);
        let mut product = cooked::Product::compile(
            points.iter().map(|p| p.to_array()).collect(),
            &triangles,
            self.product.profile,
        )
        .ok()?;
        product
            .annotate(&areas, self.area_costs, std::iter::empty())
            .ok()?;
        Some(Self {
            product,
            vertices: points.iter().map(|p| p.as_vec2()).collect(),
            precise: Some(points.into()),
            triangles: triangles.into(),
            triangle_areas: areas.into(),
            area_costs: self.area_costs,
            links: Arc::default(),
            topology,
            surfaces: Arc::default(),
            faces: Arc::default(),
        })
    }

    pub(crate) fn vertex(&self, index: u32) -> DVec2 {
        let i = index as usize;
        self.precise
            .as_ref()
            .map_or_else(|| self.vertices[i].as_dvec2(), |points| points[i])
    }

    /// Validates area labels, traversal costs, and off-mesh anchors against the surface.
    pub fn with_navigation(
        self,
        triangle_areas: Vec<NavAreaId>,
        area_costs: [f32; AREA_COUNT],
        links: Vec<OffMeshLink2d>,
    ) -> Result<Self, NavMeshError> {
        let mut mesh = self.resolve_navigation(triangle_areas, area_costs, links)?;
        mesh.product.annotate(
            &mesh.triangle_areas,
            area_costs,
            mesh.links.iter().map(|l| cooked::link2d(l.declaration)),
        )?;
        Ok(mesh)
    }

    pub(super) fn resolve_navigation(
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

        let mut budget = LinkBudget::default();
        self.links = links
            .into_iter()
            .enumerate()
            .map(|(index, link)| {
                let link = self
                    .resolve_link(link, [link.start.as_dvec2(), link.end.as_dvec2()])
                    .map_err(|err| link_error(index, err))?;
                budget
                    .insert(link.key(), link.incident_faces())
                    .map_err(|err| link_error(index, err))?;
                Ok::<_, NavMeshError>(link)
            })
            .collect::<Result<_, _>>()?;
        self.triangle_areas = triangle_areas.into();
        self.area_costs = area_costs;
        Ok(self)
    }

    fn vertex_faces(&self) -> &[Arc<[u32]>] {
        self.faces.get_or_init(|| {
            let mut faces = vec![Vec::new(); self.vertices.len()];
            for (id, triangle) in self.triangles.iter().enumerate() {
                for &vertex in triangle {
                    faces[vertex as usize].push(id as u32);
                }
            }
            faces.into_iter().map(Arc::from).collect()
        })
    }

    pub(crate) fn resolve_link(
        &self,
        mut link: OffMeshLink2d,
        endpoints: [DVec2; 2],
    ) -> Result<ResolvedLink2d, NavQueryError> {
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
            let (projection, feature) = self
                .surface_index()
                .project_anchor(point, link.max_snap_distance)
                .ok_or(NavQueryError::InvalidLinkEndpoints)?;
            let face = projection.triangle;
            let faces: Arc<[u32]> = match feature {
                AnchorFeature::Face => Arc::from([face]),
                AnchorFeature::Vertex(vertex) => {
                    Arc::clone(&self.vertex_faces()[self.triangles[face as usize][vertex] as usize])
                }
                AnchorFeature::Edge(side) => self.portals(face)[side].map_or_else(
                    || Arc::from([face]),
                    |other| {
                        let other = (other / 3) as u32;
                        Arc::from([face.min(other), face.max(other)])
                    },
                ),
            };
            Ok(LinkAnchor2d {
                position: projection.position,
                faces,
            })
        };
        let [start, end] = endpoints;
        link.start = start.as_vec2();
        link.end = end.as_vec2();
        Ok(ResolvedLink2d {
            declaration: link,
            endpoints,
            start: snap(start)?,
            end: snap(end)?,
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

    pub(crate) fn edge(&self, id: usize) -> [DVec2; 2] {
        directed_edge(self.triangles[id / 3], id % 3).map(|index| self.vertex(index))
    }
}
