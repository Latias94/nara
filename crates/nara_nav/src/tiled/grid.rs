use std::collections::{BTreeMap, HashMap};

use glam::{DVec2, DVec3, Vec3Swizzles};
use nara_core::{Vec2, Vec3};

use crate::{NavAreaId, NavMeshAsset, NavMeshError, asset::MAX_ROWS, query::AREA_COUNT};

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
        Self {
            min: self.min - Vec2::splat(margin),
            max: self.max + Vec2::splat(margin),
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
}

impl NavTileConfig {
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
        let min_grid = self.grid_position(min);
        let max_grid = self.grid_position(max);
        if !min_grid.is_finite() || !max_grid.is_finite() || !min.cmple(max).all() {
            return None;
        }
        let axis = |index: usize| {
            let floor = min_grid[index].floor();
            let size = f64::from(self.tile_size);
            let origin = f64::from(self.origin[index]);
            let plane = |coord: f64| f64::from((origin + coord * size) as f32);
            let left = if min[index] <= plane(floor) {
                floor - 1.0
            } else if min[index] > plane(floor + 1.0) {
                floor + 1.0
            } else {
                floor
            };
            let floor = max_grid[index].floor();
            let right = if max[index] >= plane(floor + 1.0) {
                floor + 1.0
            } else {
                floor
            };
            (
                left.max(f64::from(i32::MIN)),
                right.min(f64::from(i32::MAX)),
            )
        };
        let ((min_x, max_x), (min_z, max_z)) = (axis(0), axis(1));
        (min_x <= max_x && min_z <= max_z).then_some(TileRange {
            min: NavTileCoord::new(min_x as i32, min_z as i32),
            max: NavTileCoord::new(max_x as i32, max_z as i32),
        })
    }
}

fn fits_grid(value: f64) -> bool {
    (f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&value)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct TileRange {
    min: NavTileCoord,
    max: NavTileCoord,
}

impl TileRange {
    pub(crate) fn iter(self) -> impl Iterator<Item = NavTileCoord> {
        (self.min.x..=self.max.x)
            .flat_map(move |x| (self.min.z..=self.max.z).map(move |z| NavTileCoord::new(x, z)))
    }

    pub(crate) fn len(self) -> u64 {
        let width = self.min.x.abs_diff(self.max.x);
        let depth = self.min.z.abs_diff(self.max.z);
        (u64::from(width) + 1).saturating_mul(u64::from(depth) + 1)
    }

    pub(super) fn contains(self, coord: NavTileCoord) -> bool {
        (self.min.x..=self.max.x).contains(&coord.x) && (self.min.z..=self.max.z).contains(&coord.z)
    }
}

pub(super) fn split_mesh(
    config: NavTileConfig,
    mesh: &NavMeshAsset,
) -> Result<Vec<(NavTileCoord, NavMeshAsset)>, NavTileError> {
    let mut tiles: BTreeMap<_, MeshBuilder> = BTreeMap::new();
    for (&face, &area) in mesh.triangles().iter().zip(mesh.triangle_areas()) {
        let points = face.map(|index| mesh.vertices()[index as usize].as_dvec3());
        let [first, second, third] = points.map(|point| point.xz());
        let range = config
            .overlapping(first.min(second).min(third), first.max(second).max(third))
            .ok_or(NavTileError::TooLarge)?;
        if range.len() > (MAX_ROWS as u64) {
            return Err(NavTileError::TooLarge);
        }
        for coord in range.iter() {
            let bounds = config
                .tile_bounds(coord)
                .ok_or(NavTileError::InvalidBounds(coord))?;
            let polygon = clip(points, bounds);
            if polygon.len() >= 3 {
                tiles
                    .entry(coord)
                    .or_default()
                    .push_polygon(&polygon, area)?;
            }
        }
        if tiles.len() > MAX_ROWS {
            return Err(NavTileError::TooLarge);
        }
    }
    tiles
        .into_iter()
        .filter_map(|(coord, builder)| {
            builder
                .finish(*mesh.area_costs())
                .transpose()
                .map(|result| result.map(|mesh| (coord, mesh)))
        })
        .collect()
}

#[cfg(feature = "nav-bake")]
pub(crate) fn clip_mesh(
    mesh: &NavMeshAsset,
    bounds: NavTileBounds,
) -> Result<Option<NavMeshAsset>, NavTileError> {
    let mut builder = MeshBuilder::default();
    for (&face, &area) in mesh.triangles().iter().zip(mesh.triangle_areas()) {
        let points = face.map(|index| mesh.vertices()[index as usize].as_dvec3());
        builder.push_polygon(&clip(points, bounds), area)?;
    }
    builder.finish(*mesh.area_costs())
}

pub(crate) fn clip(points: [DVec3; 3], bounds: NavTileBounds) -> Vec<DVec3> {
    let mut polygon = points.to_vec();
    let mut next = Vec::with_capacity(7);
    for (axis, plane, lower) in [
        (0, bounds.min.x, true),
        (0, bounds.max.x, false),
        (2, bounds.min.y, true),
        (2, bounds.max.y, false),
    ] {
        let plane = f64::from(plane);
        let inside = |point: DVec3| {
            if lower {
                point[axis] >= plane
            } else {
                point[axis] <= plane
            }
        };
        for (&from, &to) in polygon.iter().zip(polygon.iter().cycle().skip(1)) {
            if inside(from) {
                next.push(from);
            }
            if inside(from) != inside(to) && from[axis] != plane && to[axis] != plane {
                let (start, end) = if from[axis] < to[axis] {
                    (from, to)
                } else {
                    (to, from)
                };
                let mut point = start.lerp(end, (plane - start[axis]) / (end[axis] - start[axis]));
                point[axis] = plane;
                next.push(point);
            }
        }
        std::mem::swap(&mut polygon, &mut next);
        next.clear();
    }
    polygon
}

#[derive(Default)]
pub(super) struct MeshBuilder {
    ids: HashMap<[u32; 3], u32>,
    vertices: Vec<Vec3>,
    faces: Vec<[u32; 3]>,
    areas: Vec<NavAreaId>,
}

impl MeshBuilder {
    fn push_polygon(&mut self, polygon: &[DVec3], area: NavAreaId) -> Result<(), NavTileError> {
        if let Some((first, rest)) = polygon.split_first() {
            for edge in rest.windows(2) {
                self.push_face([*first, edge[0], edge[1]].map(DVec3::as_vec3), area)?;
            }
        }
        Ok(())
    }

    pub(super) fn push_face(
        &mut self,
        vertices: [Vec3; 3],
        area: NavAreaId,
    ) -> Result<(), NavTileError> {
        let [first, second, third] = vertices.map(|point| point.as_dvec3().xz());
        if (second - first).perp_dot(third - first).abs() <= f64::from(f32::MIN_POSITIVE) {
            return Ok(());
        }
        let face = vertices.map(|vertex| {
            let key = vertex
                .to_array()
                .map(|value| if value == 0.0 { 0 } else { value.to_bits() });
            *self.ids.entry(key).or_insert_with(|| {
                let id = self.vertices.len() as u32;
                self.vertices.push(vertex);
                id
            })
        });
        if self.vertices.len() > MAX_ROWS || self.faces.len() == MAX_ROWS {
            return Err(NavTileError::TooLarge);
        }
        self.faces.push(face);
        self.areas.push(area);
        Ok(())
    }

    pub(super) fn finish(
        self,
        costs: [f32; AREA_COUNT],
    ) -> Result<Option<NavMeshAsset>, NavTileError> {
        if self.faces.is_empty() {
            return Ok(None);
        }
        Ok(Some(
            NavMeshAsset::new(self.vertices, self.faces)?.with_navigation(
                self.areas,
                costs,
                Vec::new(),
            )?,
        ))
    }
}
