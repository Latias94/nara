use std::collections::{BTreeMap, HashMap, HashSet};

#[cfg(feature = "3d")]
use std::sync::{Arc, OnceLock};

#[cfg(feature = "3d")]
use glam::DVec3;
use nara_asset::AssetProductRef;
#[cfg(feature = "3d")]
use nara_core::{Vec2, Vec3};

use crate::{
    NavAreaId, NavAreaMask, NavQueryError,
    filter::{AREA_COUNT, valid_cost},
};
#[cfg(feature = "3d")]
use crate::{
    OffMeshLink3d,
    filter::DEFAULT_AREA_COSTS,
    query::{LinkDeclaration, ResolvedLink, SurfaceIndex},
};

mod cooked;
pub use cooked::SURFACE_GRID;
#[cfg(feature = "2d")]
mod anchors2d;
#[cfg(feature = "2d")]
mod two_d;

#[cfg(feature = "2d")]
pub(crate) use two_d::ResolvedLink2d;
#[cfg(feature = "2d")]
pub use two_d::{NavMesh2dAsset, OffMeshLink2d};

pub(crate) mod binding;
/// Maximum number of vertices, triangles, or links in a navigation mesh.
pub const MAX_ROWS: usize = 1 << 18;
/// Maximum absolute source coordinate accepted by navigation meshes.
pub const MAX_COORDINATE: f32 = 1e8;
pub(crate) const MAX_LINKS_PER_FACE: usize = 64;

#[cfg(feature = "3d")]
/// A walkable triangle surface in scene units. Full XYZ vertex identity keeps overlapping
/// floors separate. Triangles sharing an indexed edge share a navigation portal.
#[derive(Clone, Debug)]
pub struct NavMesh3dAsset {
    product: cooked::Product<3>,
    source_vertices: Arc<[DVec3]>,
    source_to_local: DVec3,
    local_vertices: OnceLock<Arc<[Vec3]>>,
    triangles: Arc<[[u32; 3]]>,
    topology: Arc<Topology>,
    surfaces: Arc<OnceLock<SurfaceIndex>>,
    triangle_areas: Arc<[NavAreaId]>,
    area_costs: [f32; AREA_COUNT],
    links: Arc<[ResolvedLink]>,
}

#[cfg(feature = "3d")]
impl PartialEq for NavMesh3dAsset {
    fn eq(&self, other: &Self) -> bool {
        self.digest() == other.digest()
            && self.source_vertices == other.source_vertices
            && self.source_to_local == other.source_to_local
            && self.triangles == other.triangles
            && self.triangle_areas == other.triangle_areas
            && self.area_costs == other.area_costs
            && self.links == other.links
    }
}

#[derive(Debug)]
struct Topology {
    edges: Vec<([u32; 2], bool)>,
    opposite: Vec<[Option<usize>; 3]>,
    components: Vec<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum NavMeshError {
    #[error("invalid HODXBN header or payload length")]
    InvalidCooked,
    #[error("invalid HODXBN navigation product: {0:?}")]
    Cook(hodox_cook::CookError),
    #[error("unsupported HODXBN version {0}")]
    UnsupportedVersion(u32),
    #[error("HODXBN dimension {actual} does not match expected dimension {expected}")]
    DimensionMismatch { expected: u32, actual: u32 },
    #[error("navigation needs 3..={MAX_ROWS} vertices and 1..={MAX_ROWS} triangles")]
    InvalidCount,
    #[error("tile grid needs a finite origin and a finite, positive tile size")]
    InvalidTileGrid,
    #[error("navigation vertex {0} is non-finite or exceeds the coordinate limit")]
    InvalidVertex(usize),
    #[error("navigation triangle {0} has an invalid index or zero projected area")]
    InvalidTriangle(usize),
    #[error("navigation edge {0:?} is used by overlapping or non-manifold faces")]
    InvalidEdge([u32; 2]),
    #[error("navigation needs one area ID per triangle")]
    InvalidAreaCount,
    #[cfg(feature = "2d")]
    #[error("grid contains more than 64 distinct walkable area and cost pairs")]
    TooManyGridAreas,
    #[error("navigation triangle {triangle} has invalid area {area:?}")]
    InvalidTriangleArea { triangle: usize, area: NavAreaId },
    #[error("navigation area {0:?} needs a finite, positive cost")]
    InvalidAreaCost(NavAreaId),
    #[error("navigation supports at most {MAX_ROWS} off-mesh links")]
    TooManyLinks,
    #[error("navigation off-mesh link {0} duplicates a resolved crossing")]
    DuplicateLink(usize),
    #[error(
        "navigation triangle {0} supports at most {MAX_LINKS_PER_FACE} incident off-mesh links"
    )]
    LinkDegree(u32),
    #[error("navigation off-mesh link {index}: {source}")]
    InvalidLink {
        index: usize,
        #[source]
        source: NavQueryError,
    },
    #[error(transparent)]
    Query(#[from] NavQueryError),
    #[error("navigation product {0} has no resident mesh")]
    NotResident(AssetProductRef),
}

#[cfg(feature = "3d")]
impl NavMesh3dAsset {
    /// Validates a walkable triangle mesh. Winding is normalized to counterclockwise in XZ.
    /// Use the same vertex indices on both sides of a traversable edge.
    pub fn new(vertices: Vec<Vec3>, triangles: Vec<[u32; 3]>) -> Result<Self, NavMeshError> {
        Self::new_with_profile(vertices, triangles, cooked::default_profile())
    }

    /// Compile a procedural surface with an explicit profile and wall convention.
    pub fn new_with_profile(
        vertices: Vec<Vec3>,
        triangles: Vec<[u32; 3]>,
        profile: hodox_cook::ProfileProduct,
    ) -> Result<Self, NavMeshError> {
        Self::from_source_vertices(
            vertices.into_iter().map(Vec3::as_dvec3).collect(),
            triangles,
            profile,
        )
    }

    pub(crate) fn from_source_vertices(
        vertices: Vec<DVec3>,
        triangles: Vec<[u32; 3]>,
        profile: hodox_cook::ProfileProduct,
    ) -> Result<Self, NavMeshError> {
        Self::from_points(vertices, triangles, |vertices, triangles| {
            cooked::Product::compile(
                vertices.iter().map(|v| v.to_array()).collect(),
                triangles,
                profile,
            )
        })
    }

    /// Slice the validated surface on an XZ grid. The origin is the lower
    /// corner of tile (0, 0). Assign areas using the resulting triangle count.
    pub fn new_tiled(
        vertices: Vec<Vec3>,
        mut triangles: Vec<[u32; 3]>,
        origin: Vec2,
        tile_size: f32,
    ) -> Result<Self, NavMeshError> {
        let mut vertices: Vec<_> = vertices.into_iter().map(Vec3::as_dvec3).collect();
        Self::validate_surface(&mut vertices, &mut triangles)?;
        Self::from_bundle(cooked::compile_tiled(
            vertices.into_iter().map(|v| v.to_array()).collect(),
            triangles,
            origin,
            tile_size,
        )?)
    }

    fn validate_surface(
        vertices: &mut [DVec3],
        triangles: &mut [[u32; 3]],
    ) -> Result<Topology, NavMeshError> {
        validate_counts(vertices.len(), triangles.len())?;
        for (index, vertex) in vertices.iter_mut().enumerate() {
            if !vertex.is_finite() || vertex.abs().max_element() > f64::from(MAX_COORDINATE) {
                return Err(NavMeshError::InvalidVertex(index));
            }
            *vertex = vertex.map(|v| if v == 0.0 { 0.0 } else { v });
        }
        for (index, triangle) in triangles.iter_mut().enumerate() {
            let [Some(&a), Some(&b), Some(&c)] = triangle.map(|i| vertices.get(i as usize)) else {
                return Err(NavMeshError::InvalidTriangle(index));
            };
            let area = (b - a).cross(c - a).y;
            if area.abs() <= f64::from(f32::MIN_POSITIVE) {
                return Err(NavMeshError::InvalidTriangle(index));
            }
            if area > 0.0 {
                triangle.swap(1, 2);
            }
        }
        Topology::new(triangles)
    }

    fn from_points(
        mut vertices: Vec<DVec3>,
        mut triangles: Vec<[u32; 3]>,
        product: impl FnOnce(&[DVec3], &[[u32; 3]]) -> Result<cooked::Product<3>, NavMeshError>,
    ) -> Result<Self, NavMeshError> {
        let topology = Arc::new(Self::validate_surface(&mut vertices, &mut triangles)?);
        let triangle_areas = vec![NavAreaId::default(); triangles.len()].into();
        let product = product(&vertices, &triangles)?;
        Ok(Self {
            product,
            source_vertices: vertices.into(),
            source_to_local: DVec3::ZERO,
            local_vertices: OnceLock::new(),
            triangles: triangles.into(),
            topology,
            surfaces: Arc::default(),
            triangle_areas,
            area_costs: DEFAULT_AREA_COSTS,
            links: Arc::default(),
        })
    }

    /// Assigns cooked areas, traversal costs, and off-mesh links to this surface.
    pub fn with_navigation(
        self,
        triangle_areas: Vec<NavAreaId>,
        area_costs: [f32; AREA_COUNT],
        links: Vec<LinkDeclaration>,
    ) -> Result<Self, NavMeshError> {
        let mut mesh = self.resolve_navigation(triangle_areas, area_costs, links)?;
        mesh.product.annotate(
            &mesh.triangle_areas,
            area_costs,
            mesh.links.iter().map(|l| cooked::link3d(l.declaration)),
        )?;
        Ok(mesh)
    }

    fn resolve_navigation(
        mut self,
        triangle_areas: Vec<NavAreaId>,
        area_costs: [f32; AREA_COUNT],
        links: Vec<LinkDeclaration>,
    ) -> Result<Self, NavMeshError> {
        validate_navigation(
            self.triangles.len(),
            &triangle_areas,
            &area_costs,
            links.len(),
        )?;
        let mut budget = LinkBudget::default();
        let links = links
            .into_iter()
            .enumerate()
            .map(|(index, link)| {
                let link = link
                    .link
                    .validate()
                    .and_then(|()| link.resolve(self.surface_index(), DVec3::ZERO))
                    .map_err(|err| link_error(index, err))?;
                budget
                    .insert(link.key(), link.incident_faces())
                    .map_err(|err| link_error(index, err))?;
                Ok::<_, NavMeshError>(link)
            })
            .collect::<Result<Arc<_>, _>>()?;
        self.triangle_areas = triangle_areas.into();
        self.area_costs = area_costs;
        self.links = links;
        Ok(self)
    }

    /// Assigns per-triangle areas and their cooked traversal costs without off-mesh links.
    pub fn with_areas(
        self,
        triangle_areas: Vec<NavAreaId>,
        area_costs: [f32; AREA_COUNT],
    ) -> Result<Self, NavMeshError> {
        self.with_navigation(triangle_areas, area_costs, Vec::new())
    }

    /// Vertices in the current local basis when viewed through an installed query or tile.
    #[must_use]
    pub fn vertices(&self) -> &[Vec3] {
        self.local_vertices.get_or_init(|| {
            self.source_vertices
                .iter()
                .map(|&point| self.local_point(point))
                .collect()
        })
    }

    #[must_use]
    pub fn triangles(&self) -> &[[u32; 3]] {
        &self.triangles
    }

    /// Cooked area IDs in triangle order. Unlabeled triangles use area zero.
    #[must_use]
    pub fn triangle_areas(&self) -> &[NavAreaId] {
        &self.triangle_areas
    }

    /// The cooked distance multiplier for an area. Undeclared areas cost one.
    #[must_use]
    pub fn area_cost(&self, area: NavAreaId) -> Option<f32> {
        self.area_costs.get(usize::from(area.0)).copied()
    }

    /// Authored off-mesh links in declaration order, with unsnapped endpoints in the same
    /// coordinate basis as [`Self::vertices`].
    pub fn off_mesh_links(&self) -> impl ExactSizeIterator<Item = OffMeshLink3d> + '_ {
        self.links
            .iter()
            .map(|entry| entry.local_declaration(self.source_to_local))
    }

    /// Walkable edges for visualization. The flag identifies an edge shared by two triangles.
    pub fn edges(&self) -> impl ExactSizeIterator<Item = ([Vec3; 2], bool)> + '_ {
        self.topology.edges.iter().map(|&(vertices, portal)| {
            (
                vertices.map(|vertex| self.local_point(self.source_vertices[vertex as usize])),
                portal,
            )
        })
    }

    pub(crate) fn area_costs(&self) -> &[f32; AREA_COUNT] {
        &self.area_costs
    }

    pub(crate) fn resolved_links(&self) -> &[ResolvedLink] {
        &self.links
    }

    pub(crate) fn source_vertices(&self) -> &[DVec3] {
        &self.source_vertices
    }

    pub(crate) fn source_to_local(&self) -> DVec3 {
        self.source_to_local
    }

    pub(crate) fn set_source_to_local(&mut self, translation: DVec3) {
        if self.source_to_local != translation {
            self.source_to_local = translation;
            self.local_vertices = OnceLock::new();
        }
    }

    pub(crate) fn local_point(&self, point: DVec3) -> Vec3 {
        (point + self.source_to_local).as_vec3()
    }

    pub(crate) fn surface_index(&self) -> &SurfaceIndex {
        self.surfaces.get_or_init(|| SurfaceIndex::new(self))
    }

    /// Each half-edge is `3 * triangle + side`. Its opposite is the neighbor's entry edge.
    pub(crate) fn portals(&self, triangle: u32) -> &[Option<usize>; 3] {
        &self.topology.opposite[triangle as usize]
    }

    pub(crate) fn component(&self, triangle: u32) -> usize {
        self.topology.components[triangle as usize]
    }

    pub(crate) fn edge(&self, id: usize) -> [u32; 2] {
        directed_edge(self.triangles[id / 3], id % 3)
    }
}

fn link_error(index: usize, source: NavQueryError) -> NavMeshError {
    match source {
        NavQueryError::DuplicateLink => NavMeshError::DuplicateLink(index),
        NavQueryError::LinkDegree(triangle) => NavMeshError::LinkDegree(triangle),
        _ => NavMeshError::InvalidLink { index, source },
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct LinkKey<const AXES: usize> {
    anchors: [(u32, [u64; AXES]); 2],
    bidirectional: bool,
    cost: u32,
    area: NavAreaId,
    tag: u32,
}

impl<const AXES: usize> LinkKey<AXES> {
    pub(crate) fn new(
        anchors: [(u32, [f64; AXES]); 2],
        bidirectional: bool,
        cost: f32,
        area: NavAreaId,
        tag: u32,
    ) -> Self {
        let mut anchors = anchors.map(|(face, point)| {
            (
                face,
                point.map(|value| if value == 0.0 { 0 } else { value.to_bits() }),
            )
        });
        if bidirectional {
            anchors.sort_unstable();
        }
        Self {
            anchors,
            bidirectional,
            cost: (cost + 0.0).to_bits(),
            area,
            tag,
        }
    }
}

/// Counts each declaration once on every incident face, including inbound-only faces.
#[derive(Clone, Debug, Default)]
pub(crate) struct LinkBudget<const AXES: usize> {
    keys: HashSet<LinkKey<AXES>>,
    degree: HashMap<u32, usize>,
}

impl<const AXES: usize> LinkBudget<AXES> {
    pub(crate) fn insert(
        &mut self,
        key: LinkKey<AXES>,
        faces: impl Iterator<Item = u32> + Clone,
    ) -> Result<(), NavQueryError> {
        if self.keys.contains(&key) {
            return Err(NavQueryError::DuplicateLink);
        }
        if let Some(face) = faces
            .clone()
            .find(|face| self.degree.get(face) == Some(&MAX_LINKS_PER_FACE))
        {
            return Err(NavQueryError::LinkDegree(face));
        }
        self.keys.insert(key);
        for face in faces {
            *self.degree.entry(face).or_default() += 1;
        }
        Ok(())
    }

    pub(crate) fn remove(&mut self, key: LinkKey<AXES>, faces: impl Iterator<Item = u32>) {
        self.keys.remove(&key);
        for face in faces {
            if let std::collections::hash_map::Entry::Occupied(mut entry) = self.degree.entry(face)
            {
                *entry.get_mut() -= 1;
                if *entry.get() == 0 {
                    entry.remove();
                }
            }
        }
    }

    pub(crate) fn contains_key(&self, key: &LinkKey<AXES>) -> bool {
        self.keys.contains(key)
    }

    pub(crate) fn face_degree(&self, face: u32) -> usize {
        self.degree.get(&face).copied().unwrap_or(0)
    }
}

impl Topology {
    fn new(triangles: &[[u32; 3]]) -> Result<Self, NavMeshError> {
        let mut edges = BTreeMap::new();
        let mut opposite = vec![[None; 3]; triangles.len()];
        for (triangle_index, &triangle) in triangles.iter().enumerate() {
            for side in 0..3 {
                let [start, end] = directed_edge(triangle, side);
                let key = [start.min(end), start.max(end)];
                let direction = usize::from(start > end);
                let edge = edges.entry(key).or_insert([None; 2]);
                let id = 3 * triangle_index + side;
                if edge[direction].replace(id).is_some() {
                    return Err(NavMeshError::InvalidEdge(key));
                }
                if let Some(other) = edge[1 - direction] {
                    opposite[triangle_index][side] = Some(other);
                    opposite[other / 3][other % 3] = Some(id);
                }
            }
        }
        let components = connected_components(&opposite);
        Ok(Self {
            edges: edges
                .into_iter()
                .map(|(vertices, uses)| (vertices, uses.iter().all(Option::is_some)))
                .collect(),
            opposite,
            components,
        })
    }
}

fn directed_edge(triangle: [u32; 3], side: usize) -> [u32; 2] {
    [triangle[side], triangle[(side + 1) % 3]]
}

fn connected_components(opposite: &[[Option<usize>; 3]]) -> Vec<usize> {
    let mut components = vec![usize::MAX; opposite.len()];
    let mut stack = Vec::new();
    for root in 0..opposite.len() {
        if components[root] != usize::MAX {
            continue;
        }
        components[root] = root;
        stack.push(root);
        while let Some(triangle) = stack.pop() {
            for other in opposite[triangle].iter().flatten().map(|id| id / 3) {
                if components[other] == usize::MAX {
                    components[other] = root;
                    stack.push(other);
                }
            }
        }
    }
    components
}

fn validate_counts(vertices: usize, triangles: usize) -> Result<(), NavMeshError> {
    if !(3..=MAX_ROWS).contains(&vertices) || !(1..=MAX_ROWS).contains(&triangles) {
        return Err(NavMeshError::InvalidCount);
    }
    Ok(())
}

fn validate_navigation(
    triangles: usize,
    triangle_areas: &[NavAreaId],
    area_costs: &[f32; AREA_COUNT],
    links: usize,
) -> Result<(), NavMeshError> {
    if triangle_areas.len() != triangles {
        return Err(NavMeshError::InvalidAreaCount);
    }
    for (triangle, &area) in triangle_areas.iter().enumerate() {
        if !NavAreaMask::ALL.contains(area) {
            return Err(NavMeshError::InvalidTriangleArea { triangle, area });
        }
    }
    for (area, &cost) in area_costs.iter().enumerate() {
        if !valid_cost(cost) {
            return Err(NavMeshError::InvalidAreaCost(NavAreaId(area as u8)));
        }
    }
    if links > MAX_ROWS {
        return Err(NavMeshError::TooManyLinks);
    }
    Ok(())
}

#[test]
fn link_identity_ignores_the_sign_of_zero_cost() {
    let key = |cost| {
        LinkKey::new(
            [(0, [0.0, 0.0]), (1, [1.0, 0.0])],
            false,
            cost,
            NavAreaId::default(),
            0,
        )
    };
    assert_eq!(key(-0.0), key(0.0));
    assert_ne!(key(1.0), key(0.0));
}
