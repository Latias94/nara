//! Area-weighted sampling with bounded rejection and deterministic ordering.
use crate::{Invalid, MAX_VERTICES, MeshBuilder3d, Result, builder::orthogonal};
use nara_core::{Vec2, Vec3};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy)]
pub struct ScatterFilter {
    pub min_normal_y: f32,
    pub max_normal_y: f32,
}
impl Default for ScatterFilter {
    fn default() -> Self {
        Self {
            min_normal_y: -1.,
            max_normal_y: 1.,
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SurfaceSample {
    pub position: Vec3,
    pub normal: Vec3,
    pub tangent: Vec3,
    pub uv: Vec2,
    pub triangle_index: usize,
}

// SplitMix64. Use the same high 53 bits on wasm32 and native.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut x = self.0;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
        ((x ^ (x >> 31)) >> 11) as f64 / (1u64 << 53) as f64
    }
}

#[derive(Default)]
struct SpatialGrid(BTreeMap<[i64; 3], Vec<Vec3>>);
impl SpatialGrid {
    fn accept(&mut self, p: Vec3, spacing: f64) -> bool {
        if spacing == 0. {
            return true;
        }
        let point = p.as_dvec3();
        let cell = (point / spacing).floor().to_array().map(|x| x as i64);
        for x in -1..=1 {
            for y in -1..=1 {
                for z in -1..=1 {
                    let neighbor = [
                        cell[0].saturating_add(x),
                        cell[1].saturating_add(y),
                        cell[2].saturating_add(z),
                    ];
                    if self.0.get(&neighbor).is_some_and(|list| {
                        list.iter()
                            .any(|q| point.distance_squared(q.as_dvec3()) < spacing * spacing)
                    }) {
                        return false;
                    }
                }
            }
        }
        self.0.entry(cell).or_default().push(p);
        true
    }
}

/// Returns up to count points. Restrictive slopes or spacing can exhaust the
/// budget (64 attempts per requested point, at most 4096 consecutive misses).
/// The filter applies to the interpolated unit shading normal.
pub fn scatter_on_surface(
    mesh: &MeshBuilder3d,
    count: usize,
    min_spacing: f32,
    seed: u64,
    filter: ScatterFilter,
) -> Result<Vec<SurfaceSample>> {
    let range = filter.min_normal_y..=filter.max_normal_y;
    if count > MAX_VERTICES
        || !min_spacing.is_finite()
        || min_spacing < 0.
        || range.is_empty()
        || filter.min_normal_y < -1.
        || filter.max_normal_y > 1.
        || mesh.indices.is_empty()
    {
        return Err(Invalid("invalid scatter request"));
    }
    if count == 0 {
        return Ok(Vec::new());
    }
    let mut total = 0.;
    let cdf: Vec<_> = mesh
        .indices
        .as_chunks::<3>()
        .0
        .iter()
        .map(|tri| {
            let [a, b, c] = mesh.triangle(tri).map(|v| v.position.as_dvec3());
            total += (b - a).cross(c - a).length();
            total
        })
        .collect();
    let mut rng = Rng(seed);
    let mut grid = SpatialGrid::default();
    let mut result = Vec::new();
    let mut misses = 0;
    for _ in 0..count * 64 {
        if result.len() == count || misses >= 4096 {
            break;
        }
        misses += 1;
        let r = total * rng.next();
        let index = cdf.partition_point(|&x| x <= r).min(cdf.len() - 1);
        let [a, b, c] = mesh.triangle(&mesh.indices[3 * index..]);
        // Reflect the upper half of the unit square into barycentric space.
        let (mut v, mut w) = (rng.next(), rng.next());
        if v + w > 1. {
            v = 1. - v;
            w = 1. - w;
        }
        let u = 1. - v - w;
        let blend =
            |a: Vec3, b: Vec3, c: Vec3| a.as_dvec3() * u + b.as_dvec3() * v + c.as_dvec3() * w;
        let Some(n) = blend(a.normal, b.normal, c.normal).try_normalize() else {
            continue;
        };
        let normal = n.as_vec3();
        if !range.contains(&normal.y) {
            continue;
        }
        let position = blend(a.position, b.position, c.position).as_vec3();
        if !grid.accept(position, min_spacing as f64) {
            continue;
        }
        let uv = (a.uv.as_dvec2() * u + b.uv.as_dvec2() * v + c.uv.as_dvec2() * w).as_vec2();
        let (e, f) = (
            b.position.as_dvec3() - a.position.as_dvec3(),
            c.position.as_dvec3() - a.position.as_dvec3(),
        );
        let (s, t) = (
            b.uv.as_dvec2() - a.uv.as_dvec2(),
            c.uv.as_dvec2() - a.uv.as_dvec2(),
        );
        let direction = (e * t.y - f * s.y) * s.perp_dot(t).signum();
        let tangent = orthogonal(normal, direction.normalize_or_zero().as_vec3());
        result.push(SurfaceSample {
            position,
            normal,
            tangent,
            uv,
            triangle_index: index,
        });
        misses = 0;
    }
    Ok(result)
}
