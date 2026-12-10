use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use glam::{DVec3, Vec3Swizzles};
use nara_core::Vec3;
use rstar::{
    RTree,
    primitives::{GeomWithData, Rectangle},
};

use crate::NavMeshAsset;

use super::{NavTileBounds, NavTileCoord, NavTileError, TiledNavMesh3d};

/// An indexed surface and its outward half-edges. Install the tile into a grid to classify its
/// edges against the tile bounds and obtain its published generation.
#[derive(Debug)]
pub struct NavMeshTile3d {
    pub(super) mesh: NavMeshAsset,
    pub(super) generation: u64,
    pub(super) obstacle_revision: u64,
    pub(super) blocked: HashSet<u32>,
    edges: Vec<NavTilePortalEdge>,
    clipped: bool,
    source: Option<SourceSeams>,
    borders: [BorderIndex; 4],
    seams: [Seam; 4],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SeamSource {
    Face(usize),
    Edge([u32; 2]),
}

#[derive(Debug)]
struct SourceSeams {
    identity: Arc<()>,
    edges: Vec<[Option<SeamSource>; 3]>,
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
type Seam = HashMap<usize, Vec<Portal>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct FaceId {
    pub(crate) tile: NavTileCoord,
    pub(crate) triangle: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) struct PortalId {
    pub(super) tile: NavTileCoord,
    edge: usize,
    seam: Option<(Side, usize)>,
}

/// The edge on each surface in entering-triangle winding. Their XZ positions agree, but the
/// height can change at a tile seam.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Portal {
    pub(super) to: FaceId,
    pub(super) outgoing: [DVec3; 2],
    pub(super) incoming: [DVec3; 2],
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

    fn axes(self, bounds: NavTileBounds) -> (usize, usize, f32) {
        match self {
            Self::West => (0, 2, bounds.min.x),
            Self::East => (0, 2, bounds.max.x),
            Self::North => (2, 0, bounds.min.y),
            Self::South => (2, 0, bounds.max.y),
        }
    }
}

impl PortalId {
    pub(super) fn source(self) -> FaceId {
        FaceId {
            tile: self.tile,
            triangle: (self.edge / 3) as u32,
        }
    }
}

impl NavMeshTile3d {
    pub(super) fn translate_origin(&mut self, delta: DVec3) {
        self.mesh.translate_origin(delta);
        for edge in &mut self.edges {
            edge.endpoints = edge
                .endpoints
                .map(|point| (point.as_dvec3() + delta).as_vec3());
        }
        for (side, border) in Side::ALL.into_iter().zip(&mut self.borders) {
            let offset = match side {
                Side::West | Side::East => delta.zy(),
                Side::North | Side::South => delta.xy(),
            };
            *border = RTree::bulk_load(
                border
                    .iter()
                    .map(|entry| {
                        let translate =
                            |point| (glam::DVec2::from_array(point) + offset).to_array();
                        GeomWithData::new(
                            Rectangle::from_corners(
                                translate(entry.geom().lower()),
                                translate(entry.geom().upper()),
                            ),
                            entry.data,
                        )
                    })
                    .collect(),
            );
        }
        for portal in self
            .seams
            .iter_mut()
            .flat_map(|side| side.values_mut().flatten())
        {
            for point in portal.outgoing.iter_mut().chain(&mut portal.incoming) {
                *point += delta;
            }
        }
    }

    #[must_use]
    pub fn new(mesh: NavMeshAsset) -> Self {
        mesh.surface_index();
        Self {
            mesh,
            generation: 0,
            obstacle_revision: 0,
            blocked: HashSet::new(),
            edges: Vec::new(),
            clipped: false,
            source: None,
            borders: std::array::from_fn(|_| RTree::new()),
            seams: Default::default(),
        }
    }

    pub(super) fn from_source(
        mesh: NavMeshAsset,
        identity: Arc<()>,
        edges: Vec<[Option<SeamSource>; 3]>,
    ) -> Self {
        Self {
            clipped: true,
            source: Some(SourceSeams { identity, edges }),
            ..Self::new(mesh)
        }
    }

    #[cfg(feature = "nav-bake")]
    pub(super) fn clipped(mesh: NavMeshAsset) -> Self {
        Self {
            clipped: true,
            ..Self::new(mesh)
        }
    }

    #[must_use]
    pub fn mesh(&self) -> &NavMeshAsset {
        &self.mesh
    }

    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    #[must_use]
    pub fn outward_edges(&self) -> &[NavTilePortalEdge] {
        &self.edges
    }

    pub(super) fn prepare(
        &mut self,
        coord: NavTileCoord,
        bounds: NavTileBounds,
        tolerance: f32,
    ) -> Result<(), NavTileError> {
        let mut vertices = self.mesh.vertices().to_vec();
        for vertex in &mut vertices {
            for (axis, min, max) in [
                (0, bounds.min.x, bounds.max.x),
                (2, bounds.min.y, bounds.max.y),
            ] {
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
        if vertices != self.mesh.vertices() {
            self.mesh = NavMeshAsset::new(vertices, self.mesh.triangles().to_vec())?
                .with_navigation(
                    self.mesh.triangle_areas().to_vec(),
                    *self.mesh.area_costs(),
                    Vec::new(),
                )?;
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
                .map(|id| self.mesh.vertices()[id as usize]);
            for side in Side::ALL {
                let (axis, tangent, plane) = side.axes(bounds);
                if endpoints[0][tangent] != endpoints[1][tangent]
                    && endpoints.iter().all(|point| point[axis] == plane)
                {
                    let projected =
                        endpoints.map(|point| [f64::from(point[tangent]), f64::from(point.y)]);
                    indexes[side as usize].push(GeomWithData::new(
                        Rectangle::from_corners(projected[0], projected[1]),
                        edges.len(),
                    ));
                    edges.push(NavTilePortalEdge { endpoints, edge });
                }
            }
        }
        self.edges = edges;
        self.borders = indexes.map(RTree::bulk_load);
        self.seams = Default::default();
        Ok(())
    }

    fn snap_edges(&self, bounds: NavTileBounds, tolerance: f32, clamped: Vec<Vec3>) -> Vec<Vec3> {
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

    pub(super) fn neighbors(&self, face: FaceId) -> impl Iterator<Item = (PortalId, Portal)> + '_ {
        let start = face.triangle as usize * 3;
        (start..start + 3).flat_map(move |edge| {
            let internal = self.mesh.portals(face.triangle)[edge % 3].map(|neighbor| {
                let id = PortalId {
                    tile: face.tile,
                    edge,
                    seam: None,
                };
                (id, self.internal_portal(face.tile, neighbor))
            });
            let stitched = Side::ALL.into_iter().flat_map(move |side| {
                self.seams[side as usize]
                    .get(&edge)
                    .into_iter()
                    .flatten()
                    .enumerate()
                    .map(move |(index, &portal)| {
                        (
                            PortalId {
                                tile: face.tile,
                                edge,
                                seam: Some((side, index)),
                            },
                            portal,
                        )
                    })
            });
            internal.into_iter().chain(stitched)
        })
    }

    fn internal_portal(&self, tile: NavTileCoord, edge: usize) -> Portal {
        let points = self
            .mesh
            .edge(edge)
            .map(|id| self.mesh.vertices()[id as usize].as_dvec3());
        Portal {
            to: FaceId {
                tile,
                triangle: (edge / 3) as u32,
            },
            outgoing: points,
            incoming: points,
        }
    }

    pub(super) fn portal(&self, id: PortalId) -> Portal {
        if let Some((side, index)) = id.seam {
            self.seams[side as usize][&id.edge][index]
        } else {
            let edge = self.mesh.portals((id.edge / 3) as u32)[id.edge % 3]
                .expect("an arrival references a connected half-edge");
            self.internal_portal(id.tile, edge)
        }
    }
}

fn valid_winding(vertices: &[Vec3], face: [u32; 3]) -> bool {
    let [a, b, c] = face.map(|index| vertices[index as usize].as_dvec3().xz());
    (b - a).perp_dot(c - a) > f64::from(f32::MIN_POSITIVE)
}

impl TiledNavMesh3d {
    pub(super) fn restitch(&mut self, coord: NavTileCoord) {
        let tolerance = f64::from(self.config.portal_height_tolerance);
        for side in Side::ALL {
            let Some(neighbor) = side.neighbor(coord) else {
                continue;
            };
            let opposite = side.opposite();
            let Some(other) = self.tiles.get(&neighbor) else {
                continue;
            };
            let Some(tile) = self.tiles.get(&coord) else {
                if let Some(other) = self.tiles.get_mut(&neighbor) {
                    other.seams[opposite as usize].clear();
                }
                continue;
            };
            let (forward, reverse) = stitch((coord, tile), (neighbor, other), side, tolerance);
            if let Some(tile) = self.tiles.get_mut(&coord) {
                tile.seams[side as usize] = forward;
            }
            if let Some(other) = self.tiles.get_mut(&neighbor) {
                other.seams[opposite as usize] = reverse;
            }
        }
    }
}

fn stitch(
    (coord, tile): (NavTileCoord, &NavMeshTile3d),
    (neighbor, other): (NavTileCoord, &NavMeshTile3d),
    side: Side,
    tolerance: f64,
) -> (Seam, Seam) {
    let tangent = match side {
        Side::West | Side::East => 2,
        Side::North | Side::South => 0,
    };
    let mut forward = Seam::new();
    let mut reverse = Seam::new();
    let mut matches = Vec::new();
    for edge in &tile.borders[side as usize] {
        let mut min = edge.geom().lower();
        let mut max = edge.geom().upper();
        min[1] -= tolerance;
        max[1] += tolerance;
        let envelope = rstar::AABB::from_corners(min, max);
        matches.extend(
            other.borders[side.opposite() as usize]
                .locate_in_envelope_intersecting(envelope)
                .filter_map(|candidate| {
                    let from = tile.edges[edge.data];
                    let to = other.edges[candidate.data];
                    if let (Some(a), Some(b)) = (&tile.source, &other.source)
                        && (!Arc::ptr_eq(&a.identity, &b.identity)
                            || a.edges[from.edge / 3][from.edge % 3]
                                != b.edges[to.edge / 3][to.edge % 3])
                    {
                        return None;
                    }
                    let a = from.endpoints.map(Vec3::as_dvec3);
                    let b = to.endpoints.map(Vec3::as_dvec3);
                    let (outgoing, incoming) = overlap(a, b, tangent, tolerance)?;
                    Some((edge.data, candidate.data, outgoing, incoming))
                }),
        );
    }
    matches.sort_unstable_by_key(|&(from, to, _, _)| (from, to));
    for (from, to, outgoing, incoming) in matches {
        let from = tile.edges[from];
        let to = other.edges[to];
        forward.entry(from.edge).or_default().push(Portal {
            to: FaceId {
                tile: neighbor,
                triangle: to.triangle(),
            },
            outgoing,
            incoming,
        });
        reverse.entry(to.edge).or_default().push(Portal {
            to: FaceId {
                tile: coord,
                triangle: from.triangle(),
            },
            outgoing: [incoming[1], incoming[0]],
            incoming: [outgoing[1], outgoing[0]],
        });
    }
    (forward, reverse)
}

fn overlap(
    from: [DVec3; 2],
    to: [DVec3; 2],
    axis: usize,
    tolerance: f64,
) -> Option<([DVec3; 2], [DVec3; 2])> {
    let [first, last] = from.map(|point| point[axis]);
    let [other_first, other_last] = to.map(|point| point[axis]);
    let min = first.min(last).max(other_first.min(other_last));
    let max = first.max(last).min(other_first.max(other_last));
    if min >= max || (last > first) == (other_last > other_first) {
        return None;
    }
    let sample = |[start, end]: [DVec3; 2], value| {
        let mut point = start.lerp(end, (value - start[axis]) / (end[axis] - start[axis]));
        point[axis] = value;
        point
    };
    let difference = |value| sample(from, value).y - sample(to, value).y;
    let start = difference(min);
    let end = difference(max);
    let (lo, hi) = if start == end {
        if start.abs() > tolerance {
            return None;
        }
        (min, max)
    } else {
        let low = (-tolerance - start) / (end - start);
        let high = (tolerance - start) / (end - start);
        let lo = low.min(high).max(0.0);
        let hi = low.max(high).min(1.0);
        if lo >= hi {
            return None;
        }
        (min + lo * (max - min), min + hi * (max - min))
    };
    let interval = if other_first < other_last {
        [lo, hi]
    } else {
        [hi, lo]
    };
    Some((
        interval.map(|value| sample(from, value)),
        interval.map(|value| sample(to, value)),
    ))
}
