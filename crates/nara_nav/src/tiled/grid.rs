use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use glam::{DVec2, DVec3, Vec3Swizzles};
use nara_core::{Vec2, Vec3};

use crate::{NavAreaId, NavMesh3dAsset, NavMeshError, asset::MAX_ROWS};

use super::{NavMeshTile3d, product::SeamSource};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NavTileCoord {
    pub x: i32,
    pub z: i32,
}

impl NavTileCoord {
    #[must_use]
    pub const fn new(x: i32, z: i32) -> Self {
        Self { x, z }
    }

    #[cfg(feature = "rollback")]
    pub(crate) fn write_digest(self, digest: &mut nara_input::replay::CanonicalDigest) {
        digest.push_i32(self.x);
        digest.push_i32(self.z);
    }

    pub(super) fn index_point(self) -> [f64; 2] {
        [f64::from(self.x), f64::from(self.z)]
    }
}

/// World-space XZ rectangle. `Vec2::y` denotes world Z.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NavTileBounds {
    pub min: Vec2,
    pub max: Vec2,
}

impl NavTileBounds {
    #[must_use]
    pub fn expanded(self, margin: f32) -> Self {
        let border = DVec2::splat(f64::from(margin));
        outward_bounds(self.min.as_dvec2() - border, self.max.as_dvec2() + border)
    }

    /// Clips a world-space triangle to this rectangle and keeps its winding and provenance.
    #[must_use]
    pub fn clip_triangle(self, points: [DVec3; 3]) -> Vec<NavTileClipVertex> {
        clip(points, self)
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct SourceBounds {
    pub(super) min: DVec2,
    pub(super) max: DVec2,
}

pub(super) fn lower(value: f64) -> f32 {
    let rounded = value as f32;
    if f64::from(rounded) > value {
        rounded.next_down()
    } else {
        rounded
    }
}
pub(super) fn upper(value: f64) -> f32 {
    -lower(-value)
}

pub(super) fn outward_bounds(min: DVec2, max: DVec2) -> NavTileBounds {
    NavTileBounds {
        min: Vec2::from_array(min.to_array().map(lower)),
        max: Vec2::from_array(max.to_array().map(upper)),
    }
}

impl SourceBounds {
    pub(super) fn union(self, other: Self) -> Self {
        Self {
            min: self.min.min(other.min),
            max: self.max.max(other.max),
        }
    }

    pub(super) fn local(self, translation: DVec2) -> NavTileBounds {
        NavTileBounds {
            min: (self.min + translation).as_vec2(),
            max: (self.max + translation).as_vec2(),
        }
    }
}

impl From<NavTileBounds> for SourceBounds {
    fn from(bounds: NavTileBounds) -> Self {
        Self {
            min: bounds.min.as_dvec2(),
            max: bounds.max.as_dvec2(),
        }
    }
}

/// Grid spacing, bake context and cross-tile seam tolerances, in world units.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NavTileConfig {
    pub tile_size: f32,
    /// Additional source geometry and obstacle context on each side of a tile.
    pub tile_border: f32,
    pub origin: Vec2,
    /// Maximum horizontal distance from a tile plane for its boundary edges.
    pub portal_edge_tolerance: f32,
    /// Maximum elevation difference along the traversable part of a seam.
    pub portal_height_tolerance: f32,
}

impl Default for NavTileConfig {
    fn default() -> Self {
        Self {
            tile_size: 16.0,
            tile_border: 1.0,
            origin: Vec2::ZERO,
            portal_edge_tolerance: 0.001,
            portal_height_tolerance: 0.15,
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum NavTileError {
    #[error("duplicate tile coordinate {0:?} in publication batch")]
    DuplicateCoord(NavTileCoord),
    #[error("tile radius or height differs from the mounted agent envelope")]
    IncompatibleEnvelope,
    #[error("tile transaction rejected: {0:?}")]
    Publication(hodox::TransactionError),
    #[error("invalid navigation tile size, origin, border, or seam tolerance")]
    InvalidConfig,
    #[error("navigation tile {0:?} has unrepresentable world bounds")]
    InvalidBounds(NavTileCoord),
    #[error("navigation geometry extends outside tile {0:?}")]
    OutsideTile(NavTileCoord),
    #[error("navigation geometry exceeds its tile or polygon limits")]
    TooLarge,
    #[error("navigation tile {0:?} has exhausted its generations")]
    GenerationExhausted(NavTileCoord),
    #[error(transparent)]
    Mesh(#[from] NavMeshError),
    #[error(transparent)]
    Link(#[from] crate::NavQueryError),
}

impl NavTileConfig {
    /// Closed source rectangle in the raster grid before world-space f32 rounding.
    #[must_use]
    pub fn bake_bounds(self, coord: NavTileCoord) -> (DVec2, DVec2) {
        let base = DVec2::new(f64::from(coord.x), f64::from(coord.z));
        let size = f64::from(self.tile_size);
        let origin = self.origin.as_dvec2();
        let border = DVec2::splat(f64::from(self.tile_border));
        (
            origin + base * size - border,
            origin + (base + DVec2::ONE) * size + border,
        )
    }
    pub(super) fn bake_overlap(self, bounds: SourceBounds) -> Option<TileRange> {
        // Search the same closed planes as dispatch. Inverting rounded bounds
        // can lose a touching tile at a seam.
        let axis = |i: usize| {
            let origin = f64::from(self.origin[i]);
            let size = f64::from(self.tile_size);
            let border = f64::from(self.tile_border);
            let first_true = |predicate: &dyn Fn(f64) -> bool| {
                let (mut lo, mut hi) = (i64::from(i32::MIN), i64::from(i32::MAX) + 1);
                while lo < hi {
                    let mid = lo + (hi - lo) / 2;
                    if predicate(mid as f64) {
                        hi = mid;
                    } else {
                        lo = mid + 1;
                    }
                }
                lo
            };
            let first = first_true(&|c| origin + (c + 1.) * size + border >= bounds.min[i]);
            let last = first_true(&|c| origin + c * size - border > bounds.max[i]) - 1;
            (first <= last).then_some((first as i32, last as i32))
        };
        let (x0, x1) = axis(0)?;
        let (z0, z1) = axis(1)?;
        Some(TileRange {
            min: NavTileCoord::new(x0, z0),
            max: NavTileCoord::new(x1, z1),
        })
    }
    pub(super) fn context(self, coord: NavTileCoord) -> SourceBounds {
        let (min, max) = self.bake_bounds(coord);
        SourceBounds { min, max }
    }
    pub(super) fn translated(self, translation: DVec2) -> Self {
        Self {
            origin: (self.origin.as_dvec2() + translation).as_vec2(),
            ..self
        }
    }

    pub(super) fn validate(self) -> Result<(), NavTileError> {
        if self.tile_size.is_finite()
            && self.tile_size > 0.0
            && self.origin.is_finite()
            && self.tile_border.is_finite()
            && self.tile_border >= 0.0
            && (0.0..self.tile_size * 0.5).contains(&self.portal_edge_tolerance)
            && self.portal_height_tolerance.is_finite()
            && self.portal_height_tolerance >= 0.0
        {
            Ok(())
        } else {
            Err(NavTileError::InvalidConfig)
        }
    }

    #[must_use]
    pub fn tile_bounds(self, coord: NavTileCoord) -> Option<NavTileBounds> {
        let base = DVec2::new(f64::from(coord.x), f64::from(coord.z));
        let size = f64::from(self.tile_size);
        let origin = self.origin.as_dvec2();
        let min = (origin + base * size).as_vec2();
        let max = (origin + (base + DVec2::ONE) * size).as_vec2();
        (min.is_finite() && max.is_finite() && min.cmplt(max).all())
            .then_some(NavTileBounds { min, max })
    }

    /// Finds the tile containing the point, with an exact seam assigned to its positive side.
    #[must_use]
    pub fn coord_at(self, point: Vec2) -> Option<NavTileCoord> {
        let scaled = self.grid_position(point.as_dvec2());
        let index = |value: f64, axis| {
            let guess = value.floor();
            let upper = guess + 1.0;
            let plane = (f64::from(self.origin[axis]) + upper * f64::from(self.tile_size)) as f32;
            if point[axis] >= plane { upper } else { guess }
        };
        let x = index(scaled.x, 0);
        let z = index(scaled.y, 1);
        if fits_grid(x) && fits_grid(z) {
            let coord = NavTileCoord::new(x as i32, z as i32);
            self.tile_bounds(coord).map(|_| coord)
        } else {
            None
        }
    }

    fn grid_position(self, point: DVec2) -> DVec2 {
        (point - self.origin.as_dvec2()) / f64::from(self.tile_size)
    }

    pub(crate) fn overlapping(self, min: DVec2, max: DVec2) -> Option<TileRange> {
        let (min_x, max_x) = self.axis_range(min.x, max.x, 0)?;
        let (min_z, max_z) = self.axis_range(min.y, max.y, 1)?;
        Some(TileRange {
            min: NavTileCoord::new(min_x, min_z),
            max: NavTileCoord::new(max_x, max_z),
        })
    }

    fn axis_range(self, min: f64, max: f64, axis: usize) -> Option<(i32, i32)> {
        if !min.is_finite() || !max.is_finite() || min > max {
            return None;
        }
        let size = f64::from(self.tile_size);
        let origin = f64::from(self.origin[axis]);
        let plane = |coord: f64| f64::from((origin + coord * size) as f32);
        let min_floor = ((min - origin) / size).floor();
        let max_floor = ((max - origin) / size).floor();
        let first = if min <= plane(min_floor) {
            min_floor - 1.0
        } else if min > plane(min_floor + 1.0) {
            min_floor + 1.0
        } else {
            min_floor
        }
        .max(f64::from(i32::MIN));
        let last = (max_floor + f64::from(u8::from(max >= plane(max_floor + 1.0))))
            .min(f64::from(i32::MAX));
        (first <= last).then_some((first as i32, last as i32))
    }

    /// Visits the tiles touched by a world-space triangle. Each column visits only the Z
    /// interval cut by that strip.
    pub fn visit_triangle_tiles(
        self,
        points: [DVec3; 3],
        mut visit: impl FnMut(NavTileCoord) -> Result<(), NavTileError>,
    ) -> Result<(), NavTileError> {
        self.validate()?;
        if let Some(index) = points.iter().position(|point| !point.is_finite()) {
            return Err(NavMeshError::InvalidVertex(index).into());
        }
        let [a, b, c] = points;
        let min = a.min(b).min(c);
        let max = a.max(b).max(c);
        let range = self
            .overlapping(min.xz(), max.xz())
            .ok_or(NavTileError::TooLarge)?;
        if range.min.x.abs_diff(range.max.x) as usize >= MAX_ROWS {
            return Err(NavTileError::TooLarge);
        }
        let origin = f64::from(self.origin.x);
        let size = f64::from(self.tile_size);
        let mut visited = 0usize;
        for x in range.min.x..=range.max.x {
            let x = f64::from(x);
            let left = f64::from((origin + x * size) as f32);
            let right = f64::from((origin + (x + 1.0) * size) as f32);
            let strip = clip_planes(points, [(0, left, true), (0, right, false)]);
            let min = strip
                .iter()
                .map(|v| v.point.z)
                .fold(f64::INFINITY, f64::min);
            let max = strip
                .iter()
                .map(|v| v.point.z)
                .fold(f64::NEG_INFINITY, f64::max);
            if let Some((first_z, last_z)) = self.axis_range(min, max, 1) {
                for z in first_z..=last_z {
                    if visited == MAX_ROWS {
                        return Err(NavTileError::TooLarge);
                    }
                    visited += 1;
                    visit(NavTileCoord::new(x as i32, z))?;
                }
            }
        }
        Ok(())
    }
}

fn fits_grid(value: f64) -> bool {
    (f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&value)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TileRange {
    min: NavTileCoord,
    max: NavTileCoord,
}

impl TileRange {
    #[cfg(feature = "rollback")]
    pub(super) fn write_digest(self, digest: &mut nara_input::replay::CanonicalDigest) {
        self.min.write_digest(digest);
        self.max.write_digest(digest);
    }

    pub(super) fn around(coord: NavTileCoord) -> Self {
        Self {
            min: NavTileCoord::new(coord.x.saturating_sub(1), coord.z.saturating_sub(1)),
            max: NavTileCoord::new(coord.x.saturating_add(1), coord.z.saturating_add(1)),
        }
    }

    pub(super) fn union(self, other: Self) -> Self {
        Self {
            min: NavTileCoord::new(self.min.x.min(other.min.x), self.min.z.min(other.min.z)),
            max: NavTileCoord::new(self.max.x.max(other.max.x), self.max.z.max(other.max.z)),
        }
    }

    pub(super) fn envelope(self) -> rstar::AABB<[f64; 2]> {
        rstar::AABB::from_corners(self.min.index_point(), self.max.index_point())
    }

    pub(super) fn contains(self, coord: NavTileCoord) -> bool {
        (self.min.x..=self.max.x).contains(&coord.x) && (self.min.z..=self.max.z).contains(&coord.z)
    }
}

pub(super) fn split_mesh(
    config: NavTileConfig,
    mesh: &NavMesh3dAsset,
) -> Result<Vec<(NavTileCoord, NavMeshTile3d)>, NavTileError> {
    let mut tiles: BTreeMap<_, MeshBuilder> = BTreeMap::new();
    for (index, &area) in mesh.triangle_areas().iter().enumerate() {
        let source = SourceFace::new(mesh, index);
        config.visit_triangle_tiles(source.points, |coord| {
            let bounds = config
                .tile_bounds(coord)
                .ok_or(NavTileError::InvalidBounds(coord))?;
            let polygon = clip(source.points, bounds);
            if polygon.len() >= 3 {
                tiles
                    .entry(coord)
                    .or_default()
                    .push_polygon(&polygon, source, area)?;
                if tiles.len() > MAX_ROWS {
                    return Err(NavTileError::TooLarge);
                }
            }
            Ok(())
        })?;
    }
    let identity = Arc::new(());
    let mut output = Vec::new();
    for (coord, builder) in tiles {
        if let Some((mesh, seams)) = builder.finish(mesh)? {
            output.push((
                coord,
                NavMeshTile3d::from_source(mesh, Arc::clone(&identity), seams),
            ));
        }
    }
    Ok(output)
}

pub(super) fn clip_mesh(
    mesh: &NavMesh3dAsset,
    bounds: NavTileBounds,
) -> Result<Option<NavMeshTile3d>, NavTileError> {
    let mut builder = MeshBuilder::default();
    for (index, &area) in mesh.triangle_areas().iter().enumerate() {
        let source = SourceFace::new(mesh, index);
        builder.push_polygon(&clip(source.points, bounds), source, area)?;
    }
    Ok(builder
        .finish(mesh)?
        .map(|(mesh, _)| NavMeshTile3d::clipped(mesh)))
}

/// A clipped vertex carrying the identity of the input corner, edge, or face it lies on.
#[derive(Clone, Copy, Debug)]
pub struct NavTileClipVertex {
    point: DVec3,
    source: u8,
}

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
enum ClippedVertexId {
    Vertex(u32),
    Edge([u32; 2], [u32; 3]),
    Face(usize, [u32; 3]),
}

impl NavTileClipVertex {
    /// Position in the same world basis as the input triangle.
    #[must_use]
    pub fn position(self) -> DVec3 {
        self.point
    }

    /// A mesh-local key for sharing clipped corners while preserving disconnected faces.
    /// Supply the input triangle's indexed corners and unique face index.
    pub fn vertex_key(self, indices: [u32; 3], face: usize) -> impl Eq + std::hash::Hash {
        self.id(indices, face)
    }

    fn id(self, indices: [u32; 3], face: usize) -> ClippedVertexId {
        let first = self.source.trailing_zeros() as usize;
        let last = (u8::BITS - 1 - self.source.leading_zeros()) as usize;
        let point = || {
            self.point
                .as_vec3()
                .to_array()
                .map(|v| if v == 0.0 { 0 } else { v.to_bits() })
        };
        match self.source.count_ones() {
            1 => ClippedVertexId::Vertex(indices[first]),
            2 => ClippedVertexId::Edge(ordered_edge(indices[first], indices[last]), point()),
            _ => ClippedVertexId::Face(face, point()),
        }
    }
}

fn ordered_edge(a: u32, b: u32) -> [u32; 2] {
    [a.min(b), a.max(b)]
}

fn clip(points: [DVec3; 3], bounds: NavTileBounds) -> Vec<NavTileClipVertex> {
    clip_planes(
        points,
        [
            (0, f64::from(bounds.min.x), true),
            (0, f64::from(bounds.max.x), false),
            (2, f64::from(bounds.min.y), true),
            (2, f64::from(bounds.max.y), false),
        ],
    )
}

fn clip_planes(
    points: [DVec3; 3],
    planes: impl IntoIterator<Item = (usize, f64, bool)>,
) -> Vec<NavTileClipVertex> {
    let mut polygon: Vec<_> = points
        .into_iter()
        .enumerate()
        .map(|(i, point)| NavTileClipVertex {
            point,
            source: 1 << i,
        })
        .collect();
    let mut next = Vec::with_capacity(7);
    for (axis, plane, lower) in planes {
        let inside = |point: DVec3| {
            if lower {
                point[axis] >= plane
            } else {
                point[axis] <= plane
            }
        };
        for (&from, &to) in polygon.iter().zip(polygon.iter().cycle().skip(1)) {
            if inside(from.point) {
                next.push(from);
            }
            if inside(from.point) != inside(to.point)
                && from.point[axis] != plane
                && to.point[axis] != plane
            {
                let source = from.source | to.source;
                // Compute intersections on a shared edge from its original vertices, even if
                // an earlier clipping plane shortened this edge in one of the polygons.
                let [a, b] = if source.count_ones() == 2 {
                    [
                        points[source.trailing_zeros() as usize],
                        points[(u8::BITS - 1 - source.leading_zeros()) as usize],
                    ]
                } else {
                    [from.point, to.point]
                };
                let (start, end) = if a[axis] < b[axis] { (a, b) } else { (b, a) };
                let mut point = (start * (end[axis] - plane) + end * (plane - start[axis]))
                    / (end[axis] - start[axis]);
                for dimension in 0..3 {
                    if start[dimension] == end[dimension] {
                        point[dimension] = start[dimension];
                    }
                }
                point[axis] = plane;
                next.push(NavTileClipVertex { point, source });
            }
        }
        std::mem::swap(&mut polygon, &mut next);
        next.clear();
    }
    polygon
}

#[derive(Clone, Copy)]
struct SourceFace {
    index: usize,
    indices: [u32; 3],
    points: [DVec3; 3],
    neighbors: [Option<usize>; 3],
}

impl SourceFace {
    fn new(mesh: &NavMesh3dAsset, index: usize) -> Self {
        let indices = mesh.triangles()[index];
        Self {
            index,
            indices,
            points: indices.map(|vertex| mesh.source_vertices()[vertex as usize]),
            neighbors: *mesh.portals(index as u32),
        }
    }

    fn seam(self, a: NavTileClipVertex, b: NavTileClipVertex) -> Option<SeamSource> {
        let mask = a.source | b.source;
        if mask.count_ones() == 3 {
            return Some(SeamSource::Face(self.index));
        }
        (0..3).find_map(|i| {
            let j = (i + 1) % 3;
            (mask == (1 << i | 1 << j) && self.neighbors[i].is_some())
                .then(|| SeamSource::Edge(ordered_edge(self.indices[i], self.indices[j])))
        })
    }
}

type SourceSeams = Vec<[Option<SeamSource>; 3]>;

#[derive(Default)]
struct MeshBuilder {
    ids: HashMap<ClippedVertexId, u32>,
    vertices: Vec<Vec3>,
    faces: Vec<[u32; 3]>,
    areas: Vec<NavAreaId>,
    seams: SourceSeams,
}

impl MeshBuilder {
    fn push_polygon(
        &mut self,
        polygon: &[NavTileClipVertex],
        source: SourceFace,
        area: NavAreaId,
    ) -> Result<(), NavTileError> {
        for edge in 2..polygon.len() {
            let mut corners = [polygon[0], polygon[edge - 1], polygon[edge]];
            let [a, b, c] = corners.map(|vertex| vertex.point.as_vec3().as_dvec3().xz());
            let area_xz = (b - a).perp_dot(c - a);
            if area_xz.abs() <= f64::from(f32::MIN_POSITIVE) {
                continue;
            }
            if area_xz < 0.0 {
                corners.swap(1, 2);
            }
            let face = corners.map(|vertex| {
                *self
                    .ids
                    .entry(vertex.id(source.indices, source.index))
                    .or_insert_with(|| {
                        let id = self.vertices.len() as u32;
                        self.vertices.push(vertex.point.as_vec3());
                        id
                    })
            });
            if self.vertices.len() > MAX_ROWS || self.faces.len() == MAX_ROWS {
                return Err(NavTileError::TooLarge);
            }
            self.faces.push(face);
            self.areas.push(area);
            self.seams.push(std::array::from_fn(|i| {
                source.seam(corners[i], corners[(i + 1) % 3])
            }));
        }
        Ok(())
    }

    fn finish(
        self,
        source: &NavMesh3dAsset,
    ) -> Result<Option<(NavMesh3dAsset, SourceSeams)>, NavTileError> {
        if self.faces.is_empty() {
            return Ok(None);
        }
        let mesh =
            NavMesh3dAsset::new_with_profile(self.vertices, self.faces, source.profile_product())?
                .with_areas(self.areas, *source.area_costs())?;
        Ok(Some((mesh, self.seams)))
    }
}

impl From<NavTileCoord> for hodox::identity::TileCoord {
    fn from(c: NavTileCoord) -> Self {
        Self(c.x, c.z)
    }
}
impl From<hodox::identity::TileCoord> for NavTileCoord {
    fn from(c: hodox::identity::TileCoord) -> Self {
        Self::new(c.0, c.1)
    }
}
#[cfg(feature = "rollback")]
crate::portable::record!(TileRange, min, max);
#[cfg(feature = "rollback")]
crate::portable::record!(SourceBounds, min, max);
