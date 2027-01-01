use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
};

use glam::{DVec3, Vec3Swizzles};
use nara_core::Vec3;
use rstar::{
    RTree,
    primitives::{GeomWithData, Rectangle},
};

use crate::NavMesh3dAsset;
use hodox::{TileOwner, identity::AgentProfile};

use super::{NavTileBounds, NavTileCoord, NavTileError, TiledNavMesh3d};

// Keep border internals private to product construction.
#[path = "seam_stitching.rs"]
mod seam_stitching;

/// An indexed surface and its outward half-edges. Install the tile into a grid to classify its
/// edges against the tile bounds and obtain its published generation.
#[derive(Debug, Clone)]
pub struct NavMeshTile3d {
    pub(super) mesh: NavMesh3dAsset,
    pub(super) generation: u64,
    pub(super) publication: u64,
    pub(super) obstacle_revision: u64,
    variants: BTreeMap<hodox::identity::TileVariantId, Arc<NavMeshTile3d>>,
    edges: Vec<BoundaryEdge>,
    local_edges: OnceLock<Vec<NavTilePortalEdge>>,
    clipped: bool,
    source: Option<SourceSeams>,
    borders: [BorderIndex; 4],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SeamSource {
    Face(usize),
    Edge([u32; 2]),
}

#[derive(Debug, Clone)]
struct SourceSeams {
    identity: Arc<()>,
    edges: Vec<[Option<SeamSource>; 3]>,
}

#[derive(Clone, Copy, Debug)]
struct BoundaryEdge {
    endpoints: [DVec3; 2],
    edge: usize,
}

/// World-space endpoints of a tile boundary edge, in the incident triangle's winding order.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NavTilePortalEdge {
    pub endpoints: [Vec3; 2],
    edge: usize,
}

impl NavTilePortalEdge {
    #[must_use]
    pub fn triangle(self) -> u32 {
        (self.edge / 3) as u32
    }
}

type BorderIndex = RTree<GeomWithData<Rectangle<[f64; 2]>, usize>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct FaceId {
    pub(crate) tile: NavTileCoord,
    pub(crate) triangle: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Side {
    West,
    East,
    North,
    South,
}

impl Side {
    const ALL: [Self; 4] = [Self::West, Self::East, Self::North, Self::South];

    fn neighbor(self, coord: NavTileCoord) -> Option<NavTileCoord> {
        Some(match self {
            Self::West => NavTileCoord::new(coord.x.checked_sub(1)?, coord.z),
            Self::East => NavTileCoord::new(coord.x.checked_add(1)?, coord.z),
            Self::North => NavTileCoord::new(coord.x, coord.z.checked_sub(1)?),
            Self::South => NavTileCoord::new(coord.x, coord.z.checked_add(1)?),
        })
    }

    fn opposite(self) -> Self {
        match self {
            Self::West => Self::East,
            Self::East => Self::West,
            Self::North => Self::South,
            Self::South => Self::North,
        }
    }

    fn axes(self, bounds: NavTileBounds) -> (usize, usize, f64) {
        let (axis, tangent, plane) = match self {
            Self::West => (0, 2, bounds.min.x),
            Self::East => (0, 2, bounds.max.x),
            Self::North => (2, 0, bounds.min.y),
            Self::South => (2, 0, bounds.max.y),
        };
        (axis, tangent, f64::from(plane))
    }
}

impl NavMeshTile3d {
    #[cfg(feature = "rollback")]
    pub(super) fn write_digest(
        &self,
        digest: &mut nara_input::replay::CanonicalDigest,
        mut source_index: impl FnMut(&Arc<()>) -> u64,
    ) -> crate::rollback::DigestResult {
        use crate::rollback::optional;

        digest.push_bytes(&self.mesh.digest());
        digest.push_u64(self.generation);
        digest.push_u64(self.obstacle_revision);
        digest.push_bool(self.clipped);
        optional(digest, self.source.as_ref(), |digest, source| {
            digest.push_u64(source_index(&source.identity));
            digest.push_u64(source.edges.len() as u64);
            for edge in source.edges.iter().flatten() {
                match edge {
                    None => digest.push_u8(0),
                    Some(SeamSource::Face(face)) => {
                        digest.push_u8(1);
                        digest.push_u64(*face as u64);
                    }
                    Some(SeamSource::Edge([a, b])) => {
                        digest.push_u8(2);
                        digest.push_u32(*a);
                        digest.push_u32(*b);
                    }
                }
            }
            Ok(())
        })?;
        Ok(())
    }

    pub(super) fn set_source_to_local(&mut self, translation: DVec3) {
        for variant in self.variants.values_mut() {
            Arc::make_mut(variant).set_source_to_local(translation);
        }
        if self.mesh.source_to_local() != translation {
            self.mesh.set_source_to_local(translation);
            self.local_edges = OnceLock::new();
        }
    }

    #[must_use]
    pub fn new(mesh: NavMesh3dAsset) -> Self {
        mesh.surface_index();
        Self {
            mesh,
            generation: 0,
            publication: 0,
            obstacle_revision: 0,
            variants: BTreeMap::new(),
            edges: Vec::new(),
            local_edges: OnceLock::new(),
            clipped: false,
            source: None,
            borders: std::array::from_fn(|_| RTree::new()),
        }
    }

    /// Install an authored Tier 0 alternative in the same coordinate frame.
    /// Hodox validates the package and its seam evidence on publication.
    pub fn with_variant(
        mut self,
        id: hodox::identity::TileVariantId,
        mesh: NavMesh3dAsset,
    ) -> Result<Self, NavTileError> {
        if id.0 == 0 || self.variants.contains_key(&id) {
            return Err(NavTileError::InvalidConfig);
        }
        if !same_envelope(self.mesh.agent_profile(), mesh.agent_profile()) {
            return Err(NavTileError::IncompatibleEnvelope);
        }
        self.variants.insert(id, Arc::new(Self::new(mesh)));
        Ok(self)
    }
    pub(super) fn from_source(
        mesh: NavMesh3dAsset,
        identity: Arc<()>,
        edges: Vec<[Option<SeamSource>; 3]>,
    ) -> Self {
        Self {
            clipped: true,
            source: Some(SourceSeams { identity, edges }),
            ..Self::new(mesh)
        }
    }

    /// Clips a surface to exact tile bounds in the mesh's source coordinate system and
    /// preserves its areas and costs. Register off-mesh links on the grid separately.
    /// Returns no tile when the rectangle contains no walkable triangles.
    pub fn from_clipped_mesh(
        mesh: &NavMesh3dAsset,
        bounds: NavTileBounds,
    ) -> Result<Option<Self>, NavTileError> {
        super::grid::clip_mesh(mesh, bounds)
    }

    pub(super) fn clipped(mesh: NavMesh3dAsset) -> Self {
        Self {
            clipped: true,
            ..Self::new(mesh)
        }
    }

    #[must_use]
    pub fn mesh(&self) -> &NavMesh3dAsset {
        &self.mesh
    }

    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    #[must_use]
    pub fn outward_edges(&self) -> &[NavTilePortalEdge] {
        self.local_edges.get_or_init(|| {
            self.edges
                .iter()
                .map(|entry| NavTilePortalEdge {
                    endpoints: entry.endpoints.map(|point| self.mesh.local_point(point)),
                    edge: entry.edge,
                })
                .collect()
        })
    }

    /// Restore the input grid's rounded seam planes before validating in source space.
    pub(super) fn prepare(
        &mut self,
        coord: NavTileCoord,
        bounds: NavTileBounds,
        input_bounds: Option<NavTileBounds>,
        tolerance: f32,
        input_to_source: DVec3,
    ) -> Result<(), NavTileError> {
        for variant in self.variants.values_mut() {
            Arc::make_mut(variant).prepare(
                coord,
                bounds,
                input_bounds,
                tolerance,
                input_to_source,
            )?;
        }
        let mesh_to_input = self.mesh.source_to_local();
        let translation = mesh_to_input + input_to_source;
        let mut vertices = self
            .mesh
            .source_vertices()
            .iter()
            .map(|point| *point + translation)
            .collect::<Vec<_>>();
        let tolerance = f64::from(tolerance);
        for (&source, vertex) in self.mesh.source_vertices().iter().zip(&mut vertices) {
            for (dimension, axis) in [0, 2].into_iter().enumerate() {
                let min = f64::from(bounds.min[dimension]);
                let max = f64::from(bounds.max[dimension]);
                if input_to_source[axis] != 0.0
                    && let Some(input) = input_bounds
                {
                    let value = source[axis] + mesh_to_input[axis];
                    if value == f64::from(input.min[dimension]) {
                        vertex[axis] = min;
                    } else if value == f64::from(input.max[dimension]) {
                        vertex[axis] = max;
                    }
                }
                let clamped = vertex[axis].clamp(min, max);
                if (clamped - vertex[axis]).abs() > tolerance {
                    return Err(NavTileError::OutsideTile(coord));
                }
                vertex[axis] = clamped;
            }
        }

        if self
            .mesh
            .triangles()
            .iter()
            .any(|&face| !valid_winding(&vertices, face))
        {
            return Err(NavTileError::OutsideTile(coord));
        }
        // Clipped tiles already carry exact seam planes. Only a streamed tile can have authored
        // edges slightly inside its bounds that need snapping.
        if !self.clipped && tolerance > 0.0 {
            vertices = self.snap_edges(bounds, tolerance, vertices);
        }
        if vertices != self.mesh.source_vertices() {
            self.mesh = NavMesh3dAsset::from_source_vertices(
                vertices,
                self.mesh.triangles().to_vec(),
                self.mesh.profile_product(),
            )?
            .with_areas(self.mesh.triangle_areas().to_vec(), *self.mesh.area_costs())?;
            self.mesh.surface_index();
        }

        let mut edges = Vec::new();
        let mut indexes: [Vec<_>; 4] = Default::default();
        for edge in self.boundary_edges() {
            if self
                .source
                .as_ref()
                .is_some_and(|source| source.edges[edge / 3][edge % 3].is_none())
            {
                continue;
            }
            let endpoints = self
                .mesh
                .edge(edge)
                .map(|id| self.mesh.source_vertices()[id as usize]);
            for side in Side::ALL {
                let (axis, tangent, plane) = side.axes(bounds);
                if endpoints[0][tangent] != endpoints[1][tangent]
                    && endpoints.iter().all(|point| point[axis] == plane)
                {
                    let projected = endpoints.map(|point| [point[tangent], point.y]);
                    indexes[side as usize].push(GeomWithData::new(
                        Rectangle::from_corners(projected[0], projected[1]),
                        edges.len(),
                    ));
                    edges.push(BoundaryEdge { endpoints, edge });
                }
            }
        }
        self.edges = edges;
        self.local_edges = OnceLock::new();
        self.borders = indexes.map(RTree::bulk_load);

        Ok(())
    }

    fn snap_edges(&self, bounds: NavTileBounds, tolerance: f64, clamped: Vec<DVec3>) -> Vec<DVec3> {
        let mut snapped = clamped.clone();
        for edge in self.boundary_edges() {
            let ids = self.mesh.edge(edge).map(|id| id as usize);
            let [from, to] = ids.map(|id| clamped[id]);
            for side in Side::ALL {
                let (axis, tangent, plane) = side.axes(bounds);
                if from[tangent] != to[tangent]
                    && (from[axis] - plane).abs() <= tolerance
                    && (to[axis] - plane).abs() <= tolerance
                {
                    for id in ids {
                        snapped[id][axis] = plane;
                    }
                }
            }
        }
        let faces = self.mesh.triangles();
        let mut invalid: Vec<_> = faces
            .iter()
            .enumerate()
            .filter_map(|(i, &face)| (!valid_winding(&snapped, face)).then_some(i))
            .collect();
        if !invalid.is_empty() {
            let mut incident = vec![Vec::new(); snapped.len()];
            for (i, face) in faces.iter().enumerate() {
                for &vertex in face {
                    incident[vertex as usize].push(i);
                }
            }
            while let Some(i) = invalid.pop() {
                if valid_winding(&snapped, faces[i]) {
                    continue;
                }
                for vertex in faces[i].map(|v| v as usize) {
                    if snapped[vertex] != clamped[vertex] {
                        snapped[vertex] = clamped[vertex];
                        invalid.extend(&incident[vertex]);
                    }
                }
            }
        }
        snapped
    }

    fn boundary_edges(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.mesh.triangles().len() as u32).flat_map(|face| {
            self.mesh
                .portals(face)
                .iter()
                .enumerate()
                .filter_map(move |(side, portal)| {
                    portal.is_none().then_some(face as usize * 3 + side)
                })
        })
    }
}
fn valid_winding(vertices: &[DVec3], face: [u32; 3]) -> bool {
    let [a, b, c] = face.map(|index| vertices[index as usize].xz());
    (b - a).perp_dot(c - a) > f64::from(f32::MIN_POSITIVE)
}

fn same_envelope(a: AgentProfile, b: AgentProfile) -> bool {
    a.radius() == b.radius() && a.height() == b.height()
}
impl TiledNavMesh3d {
    pub(super) fn active_mesh(&self, coord: NavTileCoord) -> Option<&NavMesh3dAsset> {
        let tile = self.tile(coord)?;
        let variant = self.view().tile_variant(coord.into())?;
        if variant.0 == 0 {
            Some(&tile.mesh)
        } else {
            Some(&tile.variants.get(&variant)?.mesh)
        }
    }

    pub fn set_tile_variant(
        &mut self,
        coord: NavTileCoord,
        id: hodox::identity::TileVariantId,
    ) -> Result<(), NavTileError> {
        if self.view().tile_variant(coord.into()) == Some(id) {
            return Ok(());
        }
        let mut tx = self.runtime.tx();
        tx.set_tile_variant(coord.into(), id);
        self.runtime.commit(tx).map_err(NavTileError::Publication)?;
        self.refresh_link_endpoints(coord);
        self.record_surface_change(coord);
        Ok(())
    }
    /// Admission and area overrides for projecting the committed view in source coordinates.
    pub fn view_filter(&self) -> hodox::filter::NavQueryFilter {
        self.runtime.filter(self.filter())
    }
    pub fn view(&self) -> hodox::NavView3d {
        self.runtime.world.view()
    }
    pub fn publications(&self) -> &std::collections::VecDeque<crate::NavPublication> {
        &self.runtime.history.log
    }
    // The first mounted product supplies clearance. Only seam elevation uses grid policy.
    pub(super) fn product_profile(&self, p: AgentProfile) -> AgentProfile {
        AgentProfile::new(
            p.radius(),
            p.height(),
            f64::from(self.source_config.portal_height_tolerance),
            std::f64::consts::FRAC_PI_2,
        )
        .unwrap()
    }
    pub(super) fn publish_product(
        &mut self,
        coord: NavTileCoord,
        tile: Option<&NavMeshTile3d>,
        owner: TileOwner,
    ) -> Result<(), NavTileError> {
        let pending = BTreeMap::from([(coord, tile.map(|t| Arc::new(t.clone())))]);
        let (tx, next, profile) = self.products(&pending, owner)?;
        self.runtime.commit(tx).map_err(NavTileError::Publication)?;
        self.runtime.profile = profile;
        self.next_border = next;
        Ok(())
    }
}
#[cfg(feature = "rollback")]
mod portable {
    use super::*;
    use crate::portable::{PortableNavError::Invalid, Reader, Result, Wire, Writer, check};
    impl Wire for SeamSource {
        fn write(&self, w: &mut Writer) -> Result<()> {
            match self {
                Self::Face(f) => {
                    w.put(&false)?;
                    w.put(f)
                }
                Self::Edge(e) => {
                    w.put(&true)?;
                    w.put(e)
                }
            }
        }
        fn read(r: &mut Reader<'_>) -> Result<Self> {
            Ok(if r.get()? {
                Self::Edge(r.get()?)
            } else {
                Self::Face(r.get()?)
            })
        }
    }
    crate::portable::record!(SourceSeams, identity, edges);
    fn mesh(r: &mut Reader<'_>) -> Result<NavMesh3dAsset> {
        let bundle = hodox_cook::CookedBundle3d::decode_with_budget(r.blob()?, &mut r.budget)?;
        NavMesh3dAsset::from_bundle(bundle).map_err(|_| Invalid)
    }
    impl Wire for Arc<NavMeshTile3d> {
        fn write(&self, w: &mut Writer) -> Result<()> {
            w.bundle::<3>(&self.mesh.encode_cooked())?;
            w.put(&self.generation)?;
            w.publication(self.publication)?;
            w.put(&self.obstacle_revision)?;
            w.put(&self.clipped)?;
            w.put(&self.source)?;
            w.count::<NavMeshTile3d>(self.variants.len())?;
            for (k, v) in &self.variants {
                w.put(&k.0)?;
                w.bundle::<3>(&v.mesh.encode_cooked())?;
            }
            Ok(())
        }
        fn read(r: &mut Reader<'_>) -> Result<Self> {
            let mut t = NavMeshTile3d::new(mesh(r)?);
            t.generation = r.get()?;
            t.publication = r.publication()?;
            t.obstacle_revision = r.get()?;
            t.clipped = r.get()?;
            t.source = r.get()?;
            check(
                t.source
                    .as_ref()
                    .is_none_or(|s| s.edges.len() == t.mesh.triangles().len()),
            )?;
            for _ in 0..r.count::<NavMeshTile3d>()? {
                t = t
                    .with_variant(hodox::identity::TileVariantId(r.get()?), mesh(r)?)
                    .map_err(|_| Invalid)?;
            }
            Ok(Arc::new(t))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NavTileConfig;

    #[test]
    fn zero_portal_height_tolerance_preserves_exact_positive_zero_max_climb() {
        let base = AgentProfile::humanoid_default();
        for tolerance in [0.0_f32, -0.0_f32] {
            let cfg = NavTileConfig {
                portal_height_tolerance: tolerance,
                ..NavTileConfig::default()
            };
            let grid = TiledNavMesh3d::new_with_profile(cfg, base).unwrap();
            let profile = grid.product_profile(base);
            assert_eq!(profile.max_climb().to_bits(), 0.0_f64.to_bits());
            assert_eq!(
                grid.runtime.profile.max_climb().to_bits(),
                0.0_f64.to_bits()
            );
        }
    }
}
