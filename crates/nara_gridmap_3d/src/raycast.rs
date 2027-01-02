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

    pub(crate) fn intersects_chunk(self, chunk_base_y: i32, [lo, hi]: [i32; 2]) -> bool {
        if self.min_y > self.max_y {
            return false;
        }
        let chunk_max_y = chunk_base_y.saturating_add((CHUNK_SIZE - 1) as i32);
        // A follower at y has anchor y - offset, including inverted kits.
        self.min_y <= chunk_max_y.saturating_sub(lo)
            && self.max_y >= chunk_base_y.saturating_sub(hi)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GridRayHit {
    pub coord: P,
    pub anchor: ResolvedAnchor,
    pub distance: f64,
    pub normal: Vec3,
}

impl GridMap3d {
    /// Pick whole cells by discrete Y layer, matching the visual floor cutaway.
    /// Distance and normal are world-space. Invalid transforms and invalid rays return no hit.
    pub fn raycast_world_ray(
        &self,
        world_from_map: Affine3A,
        ray: Ray3d,
        max_distance: f32,
        slice: Option<FloorLayerSlice>,
    ) -> Option<GridRayHit> {
        self.cast_world(world_from_map, ray, max_distance, slice, false)
    }

    /// Like [`Self::raycast_world_ray`], skipping entries that allow line of sight.
    pub fn raycast_world_ray_los(
        &self,
        world_from_map: Affine3A,
        ray: Ray3d,
        max_distance: f32,
        slice: Option<FloorLayerSlice>,
    ) -> Option<GridRayHit> {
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
        hit.distance = (hit.distance / scale).clamp(0., f64::from(limit));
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

/// Keep the original world parameter for clipping, traversal and axial faces.
/// Dividing both origin and direction by scale first can lose a closed endpoint.
#[derive(Clone, Copy)]
pub(crate) struct RayAxis {
    origin: f64,
    pub(crate) direction: f64,
    scale: f64,
}
impl RayAxis {
    pub(crate) fn new(origin: f64, direction: f64, scale: f64) -> Self {
        Self {
            origin,
            direction,
            scale,
        }
    }
    pub(crate) fn at(self, t: f64) -> f64 {
        self.direction.mul_add(t, self.origin) / self.scale
    }
    pub(crate) fn crossing(self, plane: f64) -> f64 {
        if self.direction == 0. {
            f64::INFINITY
        } else {
            (plane * self.scale - self.origin) / self.direction
        }
    }
    pub(crate) fn clip(self, lo: f64, hi: f64, span: &mut [f64; 2]) -> bool {
        if self.direction == 0. {
            return (lo * self.scale..=hi * self.scale).contains(&self.origin);
        }
        let a = self.crossing(lo);
        let b = self.crossing(hi);
        span[0] = span[0].max(a.min(b));
        span[1] = span[1].min(a.max(b));
        span[0] <= span[1]
    }
    pub(crate) fn clip_world(
        self,
        slice: ActiveFloorSlice,
        span: &mut [f64; 2],
    ) -> Result<bool, E> {
        if !slice.min_y.is_finite() || !slice.max_y.is_finite() || slice.min_y > slice.max_y {
            return Err(E::InvalidRay);
        }
        Ok(Self { scale: 1., ..self }.clip(slice.min_y, slice.max_y, span))
    }
}
struct GridRay {
    axes: [RayAxis; 3],
    los_only: bool,
    floors: Option<FloorLayerSlice>,
}
impl GridRay {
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
            let a = self.axes[i];
            a.crossing(f64::from(k) + if a.direction > 0. { 1. } else { 0. })
        };
        for i in 0..3 {
            let a = self.axes[i];
            let d = a.direction;
            let pos = a.at(start);
            step[i] = if d < 0. { -1 } else { 1 };
            let k = if d < 0. { pos.ceil() - 1. } else { pos.floor() };
            let min = f64::from(base.array()[i]);
            let max = min + f64::from(CHUNK_SIZE);
            // At a zero-length contact only the chunk entered by the ray owns
            // the event. Clamping an exiting ray would synthesize a hit behind it.
            if (d > 0. && a.crossing(max) <= start) || (d < 0. && a.crossing(min) <= start) {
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
            o[i] = self.axes[i].at(lo) - f64::from(p.array()[i]);
            d[i] = self.axes[i].direction / self.axes[i].scale;
        }
        let mut result = None;
        let mut limit = hi;
        for poly in unit_geometry_at(shape, p)? {
            let point = |i: usize| r.transform_unit_point(poly.vertices[i]).as_dvec3();
            let a = point(0);
            let n = (point(1) - a).cross(point(2) - a);
            let denom = n.dot(d);
            if denom == 0. {
                continue;
            }
            let axis = n.abs().max_position();
            let distance = if n[(axis + 1) % 3] == 0. && n[(axis + 2) % 3] == 0. {
                self.axes[axis].crossing(f64::from(p.array()[axis]) + a[axis])
            } else {
                lo + n.dot(a - o) / denom
            };
            if !(lo..=limit).contains(&distance) {
                continue;
            }
            let q = o + (distance - lo) * d;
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
            limit = distance;
            result = Some(GridRayHit {
                coord: p,
                anchor,
                distance,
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

// Each authored envelope has a single base and one or more top facets along
// its local Y axis. The base projection is strict to exclude outer walls. Test
// both treads on shared edges so an exposed riser is never an interior point.
fn inside_cap(
    q: [f64; 3],
    axis: usize,
    base: bool,
    len: usize,
    vertex: impl Fn(usize) -> [f64; 3],
) -> Option<bool> {
    let vector = |v: [f64; 3]| {
        let mut d = Vec3::ZERO.as_dvec3();
        [d.x, d.y, d.z] = v;
        d
    };
    let q = vector(q);
    let a = vector(vertex(0));
    let n = (vector(vertex(1)) - a).cross(vector(vertex(2)) - a);
    for i in 0..len {
        let v = vector(vertex(i));
        let edge = vector(vertex((i + 1) % len)) - v;
        let side = edge.cross(q - v)[axis] * n[axis].signum();
        if side < 0. || (base && side == 0.) {
            return None;
        }
    }
    Some(n.dot(q - a) < 0.)
}

fn opaque_interior(map: &GridMap3d, point: Vec3) -> Result<bool, E> {
    let point = point.as_dvec3();
    let t = map.topology;
    let Some(p) = t.cell_at_local(point.to_array(), map.cell_size) else {
        return Ok(false);
    };
    let ResolvedCell::Occupied { anchor, local } = map.resolve_cell(p) else {
        return Ok(false);
    };
    let e = map.entry(anchor.value)?;
    if !e.blocks_los || e.occlusion.is_open(local) {
        return Ok(false);
    }
    let shape = e.visual.block().map_or(GridBlockShape::Solid, |b| b.0);
    let r = anchor.value.orientation;
    let origin = t.local_origin(p, Vec3::ONE).ok_or(E::CoordinateOverflow)?;
    let q = std::array::from_fn(|i| point[i] / f64::from(map.cell_size[i]) - origin[i]);
    let mut inside_top = false;
    if t.is_hex() {
        for f in crate::hex::facets(t, r, shape, p)? {
            let base = f.local == HexFace::NegY;
            if !base && f.local != HexFace::PosY {
                continue;
            }
            match inside_cap(q, 1, base, f.points.len(), |i| f.points[i]) {
                Some(false) => return Ok(false),
                None if base => return Ok(false),
                Some(true) if !base => inside_top = true,
                _ => {}
            }
        }
    } else {
        let axis = r.rotate_cube_face(CubeFace::PosY) as usize / 2;
        for f in unit_geometry_at(shape, p)? {
            let base = f.face == CubeFace::NegY;
            if !base && f.face != CubeFace::PosY {
                continue;
            }
            let len = f.vertices.len();
            let vertex = |i| {
                let j = if r.is_reflected() { len - 1 - i } else { i };
                r.transform_unit_point(f.vertices[j]).as_dvec3().to_array()
            };
            match inside_cap(q, axis, base, len, vertex) {
                Some(false) => return Ok(false),
                None if base => return Ok(false),
                Some(true) if !base => inside_top = true,
                _ => {}
            }
        }
    }
    Ok(inside_top)
}

/// Topology-agnostic 3D line-of-sight visibility test between two map-local points.
///
/// Works on both Cube and Hex-Prism maps, skips cells where `blocks_los == false`,
/// and returns `Ok(false)` when either endpoint lies strictly inside an opaque cell.
pub fn has_line_of_sight(map: &GridMap3d, from: Vec3, to: Vec3) -> Result<bool, E> {
    if !from.is_finite() || !to.is_finite() {
        return Err(E::InvalidRay);
    }
    if opaque_interior(map, from)? {
        return Ok(false);
    }
    if from == to {
        return Ok(true);
    }
    if opaque_interior(map, to)? {
        return Ok(false);
    }
    let delta = to.as_dvec3() - from.as_dvec3();
    let dist = delta.length();
    let ray = Ray3d::new(from, (delta / dist).as_vec3()).ok_or(E::InvalidRay)?;
    if map.topology.is_hex() {
        Ok(crate::hex::raycast_hex_grid_los(map, ray, dist, None)?.is_none())
    } else {
        Ok(raycast_grid_los(map, ray, dist, None)?.is_none())
    }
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

    let size = map.cell_size.as_dvec3();
    let ray = GridRay {
        axes: std::array::from_fn(|i| {
            RayAxis::new(
                f64::from(ray.origin()[i]),
                f64::from(ray.direction()[i]),
                size[i],
            )
        }),
        los_only,
        floors,
    };
    let mut interval = [0., max_distance];
    if let Some(s) = slice
        && !ray.axes[1].clip_world(s, &mut interval)?
    {
        return Ok(None);
    }
    // Separate occupied bounds also skip arbitrarily large gaps between chunks.
    // Clip first, then traverse intersecting chunks front-to-back so the first
    // hit can terminate traversal immediately with deterministic tie-breaking.
    let mut candidates = Vec::new();
    for (&c, ch) in &map.chunks {
        let base = c.origin().ok_or(E::CoordinateOverflow)?;
        if floors.is_some_and(|s| !s.intersects_chunk(base.y, map.palette().kit_y_offsets)) {
            continue;
        }
        let mut range = interval;
        if !base.array().into_iter().enumerate().all(|(i, v)| {
            let lo = f64::from(v);
            let hi = lo + f64::from(CHUNK_SIZE);
            // Stationary rays on a boundary belong to the positive-side cell.
            let axis = ray.axes[i];
            !(axis.direction == 0. && axis.origin == hi * axis.scale)
                && axis.clip(lo, hi, &mut range)
        }) {
            continue;
        }
        candidates.push((range[0], range[1], c, base, ch));
    }
    candidates.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.2.cmp(&b.2)));
    let mut best: Option<GridRayHit> = None;
    for (entry_t, exit_t, c, base, ch) in candidates {
        if entry_t > interval[1] {
            break;
        }
        let range = [entry_t, exit_t.min(interval[1])];
        if let Some(hit) = ray.traverse(range, base, |[x, y, z], span| {
            let p = P::new(x, y, z);
            if p.chunk_coord() == c && ch.occupied(p.index()) {
                ray.refine(map, p, span)
            } else {
                Ok(None)
            }
        })? && best.is_none_or(|prev| {
            hit.distance < prev.distance
                || (hit.distance == prev.distance && hit.coord < prev.coord)
        }) {
            interval[1] = hit.distance;
            best = Some(hit);
        }
    }
    Ok(best)
}
