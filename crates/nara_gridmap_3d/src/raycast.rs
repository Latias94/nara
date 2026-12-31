use crate::{GridCellCoord as P, GridMap3dError as E, *};
use nara_core::{Affine3A, Ray3d, Vec3};
/// Closed interval in map-local world units for continuous ray-Y clipping in
/// [`raycast_grid`] and [`raycast_hex_grid`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ActiveFloorSlice {
    pub min_y: f64,
    pub max_y: f64,
}

/// Inclusive discrete Y-layer cutaway range in grid cell coordinates.
///
/// Serves as the single source of truth across visual baking ([`BakeOptions::floor_slice`]),
/// render hydration, and world-ray picking ([`GridMap3d::raycast_world_ray`]).
/// Simulation streams (collision, navigation) always use the complete uncut map.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FloorLayerSlice {
    pub min_y: i32,
    pub max_y: i32,
}

impl FloorLayerSlice {
    pub const fn new(min_y: i32, max_y: i32) -> Self {
        Self { min_y, max_y }
    }

    pub const fn single(y: i32) -> Self {
        Self { min_y: y, max_y: y }
    }

    pub const fn up_to(max_y: i32) -> Self {
        Self {
            min_y: i32::MIN,
            max_y,
        }
    }

    pub const fn contains(self, y: i32) -> bool {
        self.min_y <= self.max_y && y >= self.min_y && y <= self.max_y
    }

    /// Shared visibility rule across visual baking (mesh, culling, AO, kits) and picking:
    /// `KitMesh` pieces render as indivisible instances anchored at `anchor.coord`, so every
    /// occupied cell of a multi-story kit shares its anchor's visibility. Procedural blocks
    /// generate per-cell geometry and filter by `cell_y`.
    pub(crate) fn admits_cell(
        self,
        cell_y: i32,
        anchor: ResolvedAnchor,
        entry: &GridPaletteEntry,
    ) -> bool {
        if entry.visual.block().is_none() {
            self.contains(anchor.coord.y)
        } else {
            self.contains(cell_y)
        }
    }

    pub(crate) fn intersects_chunk(self, chunk_base_y: i32, max_kit_height: u8) -> bool {
        if self.min_y > self.max_y {
            return false;
        }
        let chunk_max_y = chunk_base_y.saturating_add((CHUNK_SIZE - 1) as i32);
        let overhang = i32::from(max_kit_height.saturating_sub(1));
        let min_possible_anchor = chunk_base_y.saturating_sub(overhang);
        self.min_y <= chunk_max_y && self.max_y >= min_possible_anchor
    }
}

pub(crate) fn max_kit_height(map: &GridMap3d) -> u8 {
    map.palette()
        .iter()
        .filter(|e| e.visual.block().is_none())
        .map(|e| e.footprint[1])
        .max()
        .unwrap_or(1)
        .max(1)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GridRayHit {
    pub coord: P,
    pub anchor: ResolvedAnchor,
    pub distance: f64,
    pub normal: Vec3,
}

/// The shared hit fields for cube and hex maps.
pub type GridRaycastHit = GridRayHit;

impl GridMap3d {
    /// Pick whole cells by discrete Y layer, matching the visual floor cutaway.
    /// Distance and normal are world-space. Invalid transforms and invalid rays return no hit.
    pub fn raycast_world_ray(
        &self,
        world_from_map: Affine3A,
        ray: Ray3d,
        max_distance: f32,
        slice: Option<FloorLayerSlice>,
    ) -> Option<GridRaycastHit> {
        self.cast_world(world_from_map, ray, max_distance, slice, false)
    }

    /// Like [`Self::raycast_world_ray`], skipping entries that allow line of sight.
    pub fn raycast_world_ray_los(
        &self,
        world_from_map: Affine3A,
        ray: Ray3d,
        max_distance: f32,
        slice: Option<FloorLayerSlice>,
    ) -> Option<GridRaycastHit> {
        self.cast_world(world_from_map, ray, max_distance, slice, true)
    }

    fn cast_world(
        &self,
        transform: Affine3A,
        ray: Ray3d,
        limit: f32,
        floors: Option<FloorLayerSlice>,
        los_only: bool,
    ) -> Option<GridRayHit> {
        let det = transform.matrix3.determinant();
        if !transform.is_finite() || !det.is_finite() || det == 0. {
            return None;
        }
        let inverse = transform.inverse();
        if !inverse.is_finite() {
            return None;
        }
        let direction = inverse.transform_vector3(ray.direction());
        let scale = direction.as_dvec3().length();
        let local = Ray3d::new(inverse.transform_point3(ray.origin()), direction)?;
        let distance = f64::from(limit) * scale;
        let mut hit = if self.topology.is_hex() {
            let h = crate::hex::raycast_hex_grid_filtered(
                self, local, distance, None, los_only, floors,
            )
            .ok()??;
            GridRayHit {
                coord: h.coord,
                anchor: h.anchor,
                distance: h.distance,
                normal: h.normal,
            }
        } else {
            raycast_grid_filtered(self, local, distance, None, los_only, floors).ok()??
        };
        hit.distance /= scale;
        // Transform the normal in f64 to avoid f32 length-squared underflow under
        // extreme anisotropic scales (e.g. (1e-23, 1e23, 1.0)).
        let local_normal = hit.normal.as_dvec3();
        let mut world_normal = local_normal;
        world_normal.x = inverse.matrix3.x_axis.as_dvec3().dot(local_normal);
        world_normal.y = inverse.matrix3.y_axis.as_dvec3().dot(local_normal);
        world_normal.z = inverse.matrix3.z_axis.as_dvec3().dot(local_normal);
        hit.normal = world_normal.try_normalize()?.as_vec3();
        Some(hit)
    }
}

struct GridRay {
    origin: [f64; 3],
    direction: [f64; 3],
    los_only: bool,
    floors: Option<FloorLayerSlice>,
}
impl GridRay {
    fn clip(&self, axis: usize, lo: f64, hi: f64, interval: &mut [f64; 2]) -> bool {
        let o = self.origin[axis];
        let d = self.direction[axis];
        if d == 0. {
            return (lo..=hi).contains(&o);
        }
        let a = (lo - o) / d;
        let b = (hi - o) / d;
        interval[0] = interval[0].max(a.min(b));
        interval[1] = interval[1].min(a.max(b));
        interval[0] <= interval[1]
    }
    // Recompute crossing times from integer planes to avoid accumulating drift.
    fn traverse(
        &self,
        [mut start, end]: [f64; 2],
        base: P,
        mut visit: impl FnMut([i32; 3], [f64; 2]) -> Result<Option<GridRayHit>, E>,
    ) -> Result<Option<GridRayHit>, E> {
        let mut cell = [0; 3];
        let mut step = [0; 3];
        let mut times = [f64::INFINITY; 3];
        let crossing = |i: usize, k: i32| {
            let d = self.direction[i];
            if d == 0. {
                f64::INFINITY
            } else {
                ((f64::from(k) + if d > 0. { 1. } else { 0. }) - self.origin[i]) / d
            }
        };
        for i in 0..3 {
            let d = self.direction[i];
            let pos = d.mul_add(start, self.origin[i]);
            step[i] = if d < 0. { -1 } else { 1 };
            let k = if d < 0. { pos.ceil() - 1. } else { pos.floor() };
            let min = f64::from(base.array()[i]);
            let max = min + f64::from(CHUNK_SIZE);
            // At a zero-length contact only the chunk entered by the ray owns
            // the event. Clamping an exiting ray would synthesize a hit behind it.
            if (d > 0. && (max - self.origin[i]) / d <= start)
                || (d < 0. && (min - self.origin[i]) / d <= start)
            {
                return Ok(None);
            }
            cell[i] = k.clamp(min, max - 1.) as i32;
            times[i] = crossing(i, cell[i]);
        }
        // Each crossing advances at least one axis in this clipped 16³ chunk.
        for _ in 0..=3 * CHUNK_SIZE {
            let plane = times.into_iter().fold(f64::INFINITY, f64::min);
            let next = plane.min(end);
            if next >= start
                && let Some(hit) = visit(cell, [start, next])?
            {
                return Ok(Some(hit));
            }
            // The interval is closed. Visit the next cell even if only its
            // entering plane lies at max distance or on the floor slice.
            if plane > end {
                break;
            }
            for i in 0..3 {
                if times[i] == next {
                    let Some(k) = cell[i].checked_add(step[i]) else {
                        return Ok(None);
                    };
                    cell[i] = k;
                    times[i] = crossing(i, k);
                }
            }
            start = start.max(next);
        }
        Ok(None)
    }
    /// Intersect exact envelope planes and clip against their convex edges. An
    /// interior start returns the first exiting surface, never a synthetic cap.
    fn refine(&self, map: &GridMap3d, p: P, [lo, hi]: [f64; 2]) -> Result<Option<GridRayHit>, E> {
        let ResolvedCell::Occupied { anchor, local } = map.resolve_cell(p) else {
            return Ok(None);
        };
        let e = map.entry(anchor.value)?;
        if e.occlusion.is_open(local)
            || (self.los_only && !e.blocks_los)
            || self.floors.is_some_and(|s| !s.admits_cell(p.y, anchor, e))
        {
            return Ok(None);
        }
        let shape = e.visual.block().map_or(GridBlockShape::Solid, |v| v.0);
        let r = anchor.value.orientation;
        let mut o = Vec3::ZERO.as_dvec3();
        let mut d = o;
        for i in 0..3 {
            o[i] = self.direction[i].mul_add(lo, self.origin[i]) - f64::from(p.array()[i]);
            d[i] = self.direction[i];
        }
        let mut result = None;
        let mut limit = hi - lo;
        for poly in unit_geometry(shape)? {
            let point = |i: usize| r.transform_unit_point(poly.vertices[i]).as_dvec3();
            let a = point(0);
            let n = (point(1) - a).cross(point(2) - a);
            let denom = n.dot(d);
            if denom == 0. {
                continue;
            }
            let t = n.dot(a - o) / denom;
            if t < -1e-10 || t > limit + 1e-10 {
                continue;
            }
            let q = o + t * d;
            if (0..poly.vertices.len()).any(|i| {
                let v = point(i);
                let edge = point((i + 1) % poly.vertices.len()) - v;
                edge.cross(q - v).dot(n) < -1e-10 * n.length_squared()
            }) {
                continue;
            }
            let normal = (n * f64::from(r.determinant_sign()) / map.cell_size.as_dvec3())
                .normalize()
                .as_vec3();
            limit = t.clamp(0., limit);
            result = Some(GridRayHit {
                coord: p,
                anchor,
                distance: lo + limit,
                normal,
            });
        }
        Ok(result)
    }
}
/// Cast a normalized map-local ray. Distances remain in world units under nonuniform scale.
pub fn raycast_grid(
    map: &GridMap3d,
    ray: Ray3d,
    max_distance: f64,
    slice: Option<ActiveFloorSlice>,
) -> Result<Option<GridRayHit>, E> {
    raycast_grid_filtered(map, ray, max_distance, slice, false, None)
}

/// Cast a normalized map-local line-of-sight ray, ignoring cells with `blocks_los == false`.
pub fn raycast_grid_los(
    map: &GridMap3d,
    ray: Ray3d,
    max_distance: f64,
    slice: Option<ActiveFloorSlice>,
) -> Result<Option<GridRayHit>, E> {
    raycast_grid_filtered(map, ray, max_distance, slice, true, None)
}

/// Topology-agnostic 3D line-of-sight visibility test between two map-local points.
///
/// Works on both Cube and Hex-Prism maps, skips cells where `blocks_los == false`,
/// and returns `Ok(false)` when either endpoint lies strictly inside an opaque cell.
pub fn has_line_of_sight(map: &GridMap3d, from: Vec3, to: Vec3) -> Result<bool, E> {
    if !from.is_finite() || !to.is_finite() {
        return Err(E::InvalidRay);
    }
    let delta = to.as_dvec3() - from.as_dvec3();
    let dist = delta.length();
    if !dist.is_finite() {
        return Err(E::InvalidRay);
    }
    let dir = if dist <= 1e-9 {
        Vec3::Y
    } else {
        let unit = (delta / dist).as_vec3();
        if !unit.is_finite() || unit.length_squared() <= 1e-12 {
            Vec3::Y
        } else {
            unit
        }
    };
    let ray = Ray3d::new(from, dir).ok_or(E::InvalidRay)?;
    let hit = if map.topology.is_hex() {
        crate::hex::raycast_hex_grid_los(map, ray, dist, None)?.map(|h| (h.distance, h.normal))
    } else {
        raycast_grid_los(map, ray, dist, None)?.map(|h| (h.distance, h.normal))
    };
    if hit.is_some() {
        return Ok(false);
    }
    // If both points lie strictly inside a closed opaque cell volume, no surface is crossed
    // within `dist`, yet extending the ray hits an outward-facing exit surface first.
    let probe = if map.topology.is_hex() {
        crate::hex::raycast_hex_grid_los(map, ray, f64::MAX / 4., None)?
            .map(|h| (h.distance, h.normal))
    } else {
        raycast_grid_los(map, ray, f64::MAX / 4., None)?.map(|h| (h.distance, h.normal))
    };
    if let Some((distance, normal)) = probe
        && distance > 1e-6
        && normal.dot(ray.direction()) > 1e-5
    {
        return Ok(false);
    }
    Ok(true)
}

fn raycast_grid_filtered(
    map: &GridMap3d,
    ray: Ray3d,
    max_distance: f64,
    slice: Option<ActiveFloorSlice>,
    los_only: bool,
    floors: Option<FloorLayerSlice>,
) -> Result<Option<GridRayHit>, E> {
    if map.topology != GridTopology::Cube {
        return Err(E::UnsupportedTopology);
    }
    if !max_distance.is_finite() || max_distance < 0. {
        return Err(E::InvalidRay);
    }
    if floors.is_some_and(|s| s.min_y > s.max_y) {
        return Ok(None);
    }
    let kit_height = floors.map_or(1, |_| max_kit_height(map));
    let size = map.cell_size.as_dvec3();
    let ray = GridRay {
        origin: (ray.origin().as_dvec3() / size).to_array(),
        direction: (ray.direction().as_dvec3() / size).to_array(),
        los_only,
        floors,
    };
    let mut interval = [0., max_distance];
    if let Some(s) = slice {
        if !s.min_y.is_finite() || !s.max_y.is_finite() || s.min_y > s.max_y {
            return Err(E::InvalidRay);
        }
        if !ray.clip(1, s.min_y / size.y, s.max_y / size.y, &mut interval) {
            return Ok(None);
        }
    }
    // Clip in cell space, where integer planes stay exact under anisotropic scale.
    // Separate occupied bounds also skip arbitrarily large gaps between chunks.
    let mut best = None;
    for (&c, ch) in &map.chunks {
        let base = c.origin().ok_or(E::CoordinateOverflow)?;
        if floors.is_some_and(|s| !s.intersects_chunk(base.y, kit_height)) {
            continue;
        }
        let mut range = interval;
        if !base.array().into_iter().enumerate().all(|(i, v)| {
            let lo = f64::from(v);
            let hi = lo + f64::from(CHUNK_SIZE);
            // Stationary rays on a boundary belong to the positive-side cell.
            !(ray.direction[i] == 0. && ray.origin[i] == hi) && ray.clip(i, lo, hi, &mut range)
        }) {
            continue;
        }
        if let Some(hit) = ray.traverse(range, base, |[x, y, z], span| {
            let p = P::new(x, y, z);
            if p.chunk_coord() == c && ch.occupied(p.index()) {
                ray.refine(map, p, span)
            } else {
                Ok(None)
            }
        })? {
            interval[1] = hit.distance;
            best = Some(hit);
        }
    }
    Ok(best)
}
