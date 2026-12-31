//! Inner-conservative, reverse-Z software visibility. An occluder is an explicit
//! promise of opaque coverage, in local space. Keep it inside the rendered solid.
use crate::visibility::{Polygon, PortalScissorRect, corners, project};
use nara_core::{Aabb3d, Mat4, Vec2, Vec3};
use nara_ecs::{Component, Resource};
use std::sync::Arc;

#[derive(Clone, Debug, Component)]
pub struct SoftwareOccluder3d {
    pub vertices: Arc<[Vec3]>,
    pub indices: Arc<[[u32; 3]]>,
    pub double_sided: bool,
    pub enabled: bool,
}
impl SoftwareOccluder3d {
    /// XY quad facing +Z. Thin walls occlude on both sides by default.
    pub fn quad_occluder(half_size: Vec2) -> Self {
        let Vec2 { x, y } = half_size;
        Self {
            vertices: Arc::new([
                Vec3::new(-x, -y, 0.),
                Vec3::new(x, -y, 0.),
                Vec3::new(x, y, 0.),
                Vec3::new(-x, y, 0.),
            ]),
            indices: Arc::new([[0, 1, 2], [0, 2, 3]]),
            double_sided: true,
            enabled: half_size.is_finite() && half_size.cmpgt(Vec2::ZERO).all(),
        }
    }
    pub fn box_occluder(half_extents: Vec3) -> Self {
        let bounds = Aabb3d::from_center_half_extents(Vec3::ZERO, half_extents);
        Self {
            vertices: bounds
                .map(corners)
                .map(Arc::<[Vec3]>::from)
                .unwrap_or_default(),
            indices: Arc::new([
                [4, 5, 7],
                [4, 7, 6],
                [0, 2, 3],
                [0, 3, 1],
                [1, 3, 7],
                [1, 7, 5],
                [0, 4, 6],
                [0, 6, 2],
                [2, 6, 7],
                [2, 7, 3],
                [0, 1, 5],
                [0, 5, 4],
            ]),
            double_sided: false,
            enabled: bounds.is_some() && half_extents.cmpgt(Vec3::ZERO).all(),
        }
    }
}

/// Insert to opt in. Each dimension is clamped to 1..=2048.
#[derive(Clone, Copy, Debug, Resource)]
pub struct SoftwareOccluderConfig {
    pub width: u32,
    pub height: u32,
}
impl Default for SoftwareOccluderConfig {
    fn default() -> Self {
        Self {
            width: 128,
            height: 72,
        }
    }
}
const TILE: usize = 4;
const BIAS: f64 = 1e-6;
#[derive(Debug)]
pub struct SoftwareDepthBuffer {
    width: usize,
    height: usize,
    depth: Vec<f32>,
    tiles: Vec<f32>,
}
impl Default for SoftwareDepthBuffer {
    fn default() -> Self {
        Self::new(128, 72)
    }
}
/// Shared projection for occluders and queries. Convert both transforms before
/// composing, retaining sub-ULP local detail at large translations.
#[derive(Clone, Copy)]
pub(crate) struct DepthProjection {
    pub clip: Mat4,
    pub eye: Vec3,
}
impl DepthProjection {
    fn projector(self, model: Mat4) -> impl Fn(Vec3) -> [f64; 4] {
        let eye = self.eye.as_dvec3();
        let mut relative = self.clip.as_dmat4();
        relative.w_axis = relative * eye.extend(1.);
        let mut local = model.as_dmat4();
        local.w_axis -= eye.extend(0.);
        move |p| (relative * (local * p.as_dvec3().extend(1.))).to_array()
    }
}
impl SoftwareDepthBuffer {
    pub(crate) fn dimensions(width: u32, height: u32) -> [u32; 2] {
        [width, height].map(|v| v.clamp(1, 2048))
    }
    pub fn new(width: u32, height: u32) -> Self {
        let [width, height] = Self::dimensions(width, height).map(|v| v as usize);
        Self {
            width,
            height,
            depth: vec![0.; width * height],
            tiles: vec![0.; width.div_ceil(TILE) * height.div_ceil(TILE)],
        }
    }
    pub fn depths(&self) -> &[f32] {
        &self.depth
    }
    pub fn clear(&mut self) {
        self.depth.fill(0.);
        self.tiles.fill(0.);
    }
    /// `clip` maps local vertices directly to homogeneous WebGPU clip coordinates.
    pub fn rasterize(&mut self, mesh: &SoftwareOccluder3d, clip: Mat4) {
        self.rasterize_with(mesh, false, |p| project(clip, p));
    }
    pub(crate) fn rasterize_model(
        &mut self,
        mesh: &SoftwareOccluder3d,
        projection: DepthProjection,
        model: Mat4,
        reflected: bool,
    ) {
        self.rasterize_with(mesh, reflected, projection.projector(model));
    }
    fn rasterize_with(
        &mut self,
        mesh: &SoftwareOccluder3d,
        reflected: bool,
        project_point: impl Fn(Vec3) -> [f64; 4],
    ) {
        if !mesh.enabled {
            return;
        }
        let point = |index: u32| {
            mesh.vertices
                .get(index as usize)
                .copied()
                .map(&project_point)
        };
        let mut triangles = mesh.indices.iter().peekable();
        let mut dirty = [self.width, self.height, 0, 0];
        while let Some(&[a, b, c]) = triangles.next() {
            let (Some(pa), Some(pb), Some(pc)) = (point(a), point(b), point(c)) else {
                continue;
            };
            // Fuse two adjacent triangles only when their projected union is convex.
            // This covers pixels straddling the diagonal without dilating outer edges.
            if let Some(&&[e, f, d]) = triangles.peek()
                && e == a
                && f == c
                && let Some(pd) = point(d)
                && convex_quad([pa, pb, pc, pd])
            {
                triangles.next();
                self.raster_face(&[pa, pb, pc, pd], mesh.double_sided, reflected, &mut dirty);
            } else {
                self.raster_face(&[pa, pb, pc], mesh.double_sided, reflected, &mut dirty);
            }
        }
        let [left, bottom, right, top] = dirty;
        for ty in bottom / TILE..top.div_ceil(TILE) {
            for tx in left / TILE..right.div_ceil(TILE) {
                let mut min = 1.0f32;
                for y in ty * TILE..((ty + 1) * TILE).min(self.height) {
                    for x in tx * TILE..((tx + 1) * TILE).min(self.width) {
                        min = min.min(self.depth[y * self.width + x]);
                    }
                }
                self.tiles[ty * self.width.div_ceil(TILE) + tx] = min;
            }
        }
    }
    fn pixel(&self, [x, y, _, w]: [f64; 4]) -> [f64; 2] {
        [
            (x / w + 1.) * 0.5 * self.width as f64,
            (y / w + 1.) * 0.5 * self.height as f64,
        ]
    }
    fn raster_face(
        &mut self,
        points: &[[f64; 4]],
        two_sided: bool,
        reflected: bool,
        dirty: &mut [usize; 4],
    ) {
        let Some(poly) = Polygon::clip(points, PortalScissorRect::FULL) else {
            return;
        };
        // A merged pair may be folded in depth. Side clipping can remove the
        // far endpoint of the diagonal, so retain the original pair's minimum.
        let mut depth = if points.len() == 4 {
            points.iter().map(|p| p[2] / p[3]).fold(1.0, f64::min)
        } else {
            1.0
        };
        let points = poly.points();
        let mut min = [f64::INFINITY; 2];
        let mut max = [0.0f64; 2];
        let mut area = 0.;
        let mut edges = [[0.; 3]; 12];
        for (i, &p) in points.iter().enumerate() {
            if p[3] <= 1e-8 {
                return;
            }
            let [x, y] = self.pixel(p);
            let [u, v] = self.pixel(points[(i + 1) % points.len()]);
            min = [min[0].min(x), min[1].min(y)];
            max = [max[0].max(x), max[1].max(y)];
            // The minimum over the clipped face is a lower bound for every covered pixel.
            depth = depth.min(p[2] / p[3]);
            area += x * v - y * u;
            edges[i] = [y - v, u - x, x * v - y * u];
        }
        if !area.is_finite()
            || area.abs() <= BIAS
            || (!two_sided && (area < 0.) != reflected)
            || depth <= BIAS
        {
            return;
        }
        let edges = &mut edges[..points.len()];
        for [a, b, c] in edges.iter_mut() {
            *a *= area.signum();
            *b *= area.signum();
            // Minimum signed edge function over the entire unit square.
            *c = *c * area.signum() + a.min(0.) + b.min(0.);
        }
        let [x0, y0] = min.map(|v| v.ceil() as usize);
        let x1 = (max[0] as usize).min(self.width);
        let y1 = (max[1] as usize).min(self.height);
        *dirty = [
            dirty[0].min(x0),
            dirty[1].min(y0),
            dirty[2].max(x1),
            dirty[3].max(y1),
        ];
        for y in y0..y1 {
            for x in x0..x1 {
                if edges
                    .iter()
                    .all(|&[a, b, c]| a * x as f64 + b * y as f64 + c > BIAS)
                {
                    let dst = &mut self.depth[y * self.width + x];
                    *dst = dst.max((depth - BIAS) as f32);
                }
            }
        }
    }
    pub fn is_aabb_occluded(&self, world_aabb: &Aabb3d, view_proj: Mat4) -> bool {
        self.occluded(
            world_aabb,
            DepthProjection {
                clip: view_proj,
                eye: Vec3::ZERO,
            },
        )
    }
    pub(crate) fn occluded(&self, world_aabb: &Aabb3d, projection: DepthProjection) -> bool {
        let project_point = projection.projector(Mat4::IDENTITY);
        let mut lo = [f64::INFINITY; 2];
        let mut hi = [f64::NEG_INFINITY; 2];
        let mut nearest = 0.0f64;
        for p in corners(*world_aabb) {
            let q = project_point(p);
            if !q.iter().all(|v| v.is_finite())
                || q[3] <= 1e-6
                || q[2] < 0.
                || q[2] >= q[3] * (1. - BIAS)
            {
                return false;
            }
            nearest = nearest.max(q[2] / q[3]);
            let [x, y] = self.pixel(q);
            lo = [lo[0].min(x), lo[1].min(y)];
            hi = [hi[0].max(x), hi[1].max(y)];
        }
        if lo[0] < 0. || lo[1] < 0. || hi[0] >= self.width as f64 || hi[1] >= self.height as f64 {
            return false;
        }
        let [left, bottom] = lo.map(|v| (v - BIAS) as usize);
        let [right, top] = hi.map(|v| (v + BIAS) as usize);
        if right >= self.width || top >= self.height {
            return false;
        }
        let limit = (nearest + BIAS) as f32;
        for ty in bottom / TILE..=top / TILE {
            for tx in left / TILE..=right / TILE {
                if self.tiles[ty * self.width.div_ceil(TILE) + tx] > limit {
                    continue;
                }
                // A low sample outside the query in a boundary tile need not veto it.
                for y in bottom.max(ty * TILE)..=top.min((ty + 1) * TILE - 1) {
                    for x in left.max(tx * TILE)..=right.min((tx + 1) * TILE - 1) {
                        if self.depth[y * self.width + x] <= limit {
                            return false;
                        }
                    }
                }
            }
        }
        true
    }
}
fn convex_quad(p: [[f64; 4]; 4]) -> bool {
    if p.iter().any(|v| v[3] <= 1e-8 || v[2] < 0. || v[2] > v[3]) {
        return false;
    }
    let q = p.map(|[x, y, _, w]| [x / w, y / w]);
    let turns = [0, 1, 2, 3].map(|i| {
        let [x, y] = q[i];
        let [u, v] = q[(i + 1) % 4];
        let [s, t] = q[(i + 2) % 4];
        (u - x) * (t - y) - (v - y) * (s - x)
    });
    turns.iter().all(|&v| v > BIAS) || turns.iter().all(|&v| v < -BIAS)
}
