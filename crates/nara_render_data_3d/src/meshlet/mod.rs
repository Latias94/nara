//! Spatial triangle clusters. Index intervals address `MeshletTable::indices`,
//! which retains original vertex IDs and triangle winding after spatial sorting.
use nara_asset::model::{MeshAsset, MeshTopology};
use nara_core::{Aabb3d, Affine3A, Mat4, Vec3};
use nara_ecs::{Component, Resource};
use nara_scene::spatial::Frustum;
use std::sync::Arc;
mod launch;
mod telemetry;
pub use launch::*;
pub use telemetry::*;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MeshletBounds {
    pub center: Vec3,
    pub radius: f32,
    pub cone_axis: Vec3,
    /// Sine of the cone half-angle. One disables rejection.
    pub cone_cutoff: f32,
    pub first_index: u32,
    pub index_count: u32,
    pub vertex_offset: u32,
}
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MeshletTable {
    pub meshlets: Arc<[MeshletBounds]>,
    pub indices: Arc<[u32]>,
}
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum MeshletError {
    #[error("expected finite indexed triangles and a positive triangle limit")]
    InvalidMesh,
    #[error("meshlet buffer exceeds address space or allocation failed")]
    Capacity,
    #[error("invalid meshlet bounds or index interval at cluster {0}")]
    InvalidCluster(usize),
}
impl MeshletTable {
    /// Checks interval coverage, global vertex references and numeric invariants.
    pub fn validate(&self, vertex_count: usize) -> Result<(), MeshletError> {
        let mut cursor = 0usize;
        for (i, m) in self.meshlets.iter().enumerate() {
            if m.first_index as usize != cursor
                || m.vertex_offset != 0
                || !(3..=372).contains(&m.index_count)
                || !m.index_count.is_multiple_of(3)
                || !m.center.is_finite()
                || !m.radius.is_finite()
                || m.radius < 0.
                || !m.cone_axis.is_finite()
                || !(0.0..=1.0).contains(&m.cone_cutoff)
                || (m.cone_cutoff < 1.0 && !m.cone_axis.is_normalized())
            {
                return Err(MeshletError::InvalidCluster(i));
            }
            cursor = cursor
                .checked_add(m.index_count as usize)
                .ok_or(MeshletError::InvalidCluster(i))?;
        }
        if cursor != self.indices.len()
            || cursor > u32::MAX as usize
            || self.indices.iter().any(|&i| i as usize >= vertex_count)
        {
            return Err(MeshletError::InvalidMesh);
        }
        Ok(())
    }
}

/// Invalid inputs produce an empty table (no culling). Use `try_build_meshlets`
/// for typed diagnostics. The hardware-independent cap is 124 triangles.
pub fn build_meshlets(positions: &[Vec3], indices: &[u32], max_triangles: usize) -> MeshletTable {
    try_build_meshlets(positions, indices, max_triangles).unwrap_or_default()
}
pub fn try_build_meshlets(
    positions: &[Vec3],
    indices: &[u32],
    max_triangles: usize,
) -> Result<MeshletTable, MeshletError> {
    build_indexed(
        positions,
        indices.len(),
        indices.iter().copied(),
        max_triangles,
    )
}

fn buffer<T>(count: usize) -> Result<Vec<T>, MeshletError> {
    // Include header space for the final shared slices on narrow targets.
    count
        .checked_mul(size_of::<T>())
        .and_then(|bytes| bytes.checked_add(2 * size_of::<usize>()))
        .filter(|&bytes| bytes <= isize::MAX as usize)
        .ok_or(MeshletError::Capacity)?;
    let mut data = Vec::new();
    data.try_reserve_exact(count)
        .map_err(|_| MeshletError::Capacity)?;
    Ok(data)
}
fn build_indexed(
    positions: &[Vec3],
    count: usize,
    mut input: impl Iterator<Item = u32>,
    max_triangles: usize,
) -> Result<MeshletTable, MeshletError> {
    if max_triangles == 0 || !count.is_multiple_of(3) || count > u32::MAX as usize {
        return Err(MeshletError::InvalidMesh);
    }
    let mut faces = buffer(count / 3)?;
    for _ in 0..count / 3 {
        let mut ids = [0; 3];
        for id in &mut ids {
            *id = input.next().ok_or(MeshletError::InvalidMesh)?;
            if positions.get(*id as usize).is_none_or(|p| !p.is_finite()) {
                return Err(MeshletError::InvalidMesh);
            }
        }
        let [a, b, c] = ids.map(|i| positions[i as usize].as_dvec3());
        faces.push((ids, ((a + b + c) / 3.).as_vec3()));
    }
    let limit = max_triangles.min(124);
    spatial_sort(&mut faces, limit)?;
    let mut indices = buffer(count)?;
    for (ids, _) in faces {
        indices.extend_from_slice(&ids);
    }
    let mut meshlets = buffer((count / 3).div_ceil(limit))?;
    let mut points = buffer(3 * limit)?;
    for (i, chunk) in indices.chunks(3 * limit).enumerate() {
        points.clear();
        points.extend(chunk.iter().map(|&id| positions[id as usize]));
        let (cone_axis, cone_cutoff) = normal_cone(&points);
        let (center, radius) = minimum_sphere(&mut points);
        meshlets.push(MeshletBounds {
            center,
            radius,
            cone_axis,
            cone_cutoff,
            first_index: (i * 3 * limit) as u32,
            index_count: chunk.len() as u32,
            vertex_offset: 0,
        });
    }
    let table = MeshletTable {
        meshlets: meshlets.into(),
        indices: indices.into(),
    };
    table.validate(positions.len())?;
    Ok(table)
}
fn spatial_sort(faces: &mut [([u32; 3], Vec3)], limit: usize) -> Result<(), MeshletError> {
    if faces.len() <= limit {
        return Ok(());
    }
    let span = Aabb3d::from_points(faces.iter().map(|f| f.1))
        .ok_or(MeshletError::InvalidMesh)?
        .half_extents();
    let axis = span.max_position();
    let pivot = faces.len().div_ceil(limit) / 2 * limit;
    faces.select_nth_unstable_by(pivot, |a, b| {
        a.1[axis].total_cmp(&b.1[axis]).then(a.0.cmp(&b.0))
    });
    let (a, b) = faces.split_at_mut(pivot);
    spatial_sort(a, limit)?;
    spatial_sort(b, limit)
}
fn normal_cone(points: &[Vec3]) -> (Vec3, f32) {
    let normals = points.as_chunks::<3>().0.iter().filter_map(|p| {
        let a = p[0].as_dvec3();
        (p[1].as_dvec3() - a)
            .cross(p[2].as_dvec3() - a)
            .try_normalize()
    });
    let sum = normals.clone().fold(Vec3::ZERO.as_dvec3(), |a, n| a + n);
    let Some(axis) = sum.try_normalize().map(|n| n.as_vec3()) else {
        return (Vec3::ZERO, 1.);
    };
    let cosine = normals
        .map(|n| n.dot(axis.as_dvec3().normalize()))
        .fold(1.0, f64::min);
    if cosine <= 0. {
        return (axis, 1.);
    }
    (
        axis,
        (((1. - cosine * cosine).sqrt() as f32).next_up()).min(1.),
    )
}

// Randomized incremental minimum enclosing ball with a fixed shuffle. Each nested
// loop fixes one more boundary point. At four, the sphere is uniquely determined.
fn minimum_sphere(points: &mut [Vec3]) -> (Vec3, f32) {
    let mut seed = 0x853c49e6u32;
    for i in (1..points.len()).rev() {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        points.swap(i, seed as usize % (i + 1));
    }
    let p = |i: usize| points[i].as_dvec3();
    let mut center = p(0);
    let mut r2 = 0.;
    for i in 1..points.len() {
        let a = p(i);
        if center.distance_squared(a) <= r2 {
            continue;
        }
        center = a;
        r2 = 0.;
        for j in 0..i {
            if center.distance_squared(p(j)) <= r2 {
                continue;
            }
            let u = p(j) - a;
            center = a + u * 0.5;
            r2 = center.distance_squared(a);
            for k in 0..j {
                if center.distance_squared(p(k)) <= r2 {
                    continue;
                }
                let v = p(k) - a;
                let n = u.cross(v);
                if n.length_squared() <= f64::EPSILON * u.length_squared() * v.length_squared() {
                    continue;
                }
                center = a
                    + (v.cross(n) * u.length_squared() + n.cross(u) * v.length_squared())
                        / (2. * n.length_squared());
                r2 = center.distance_squared(a);
                for l in 0..k {
                    if center.distance_squared(p(l)) <= r2 {
                        continue;
                    }
                    let w = p(l) - a;
                    let det = n.dot(w);
                    if det * det <= f64::EPSILON * n.length_squared() * w.length_squared() {
                        continue;
                    }
                    center = a
                        + (v.cross(w) * u.length_squared()
                            + w.cross(u) * v.length_squared()
                            + n * w.length_squared())
                            / (2. * det);
                    r2 = center.distance_squared(a);
                }
            }
        }
    }
    // Refit after rounding the center, and round the stored radius outward.
    let center = center.as_vec3();
    let r2 = points
        .iter()
        .map(|p| center.as_dvec3().distance_squared(p.as_dvec3()))
        .fold(0., f64::max);
    let radius = r2.sqrt() as f32;
    (
        center,
        if f64::from(radius).powi(2) < r2 {
            radius.next_up()
        } else {
            radius
        },
    )
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct MeshletCullResult {
    pub visible_meshlets: Vec<usize>,
    pub frustum_culled: usize,
    pub cone_culled: usize,
    pub small_culled: usize,
}

/// Uses the scene's inward-facing WebGPU planes and a square-pixel viewport.
pub fn cull_meshlets(
    table: &MeshletTable,
    world_transform: Affine3A,
    camera_eye: Vec3,
    frustum_planes: &Frustum,
    min_screen_pixels: f32,
    view_proj: Mat4,
    viewport_height: f32,
) -> MeshletCullResult {
    let width_scale = view_proj.row(0).truncate().length();
    let aspect = if width_scale > 0.0 {
        view_proj.row(1).truncate().length() / width_scale
    } else {
        0.0
    };
    let view = MeshletView {
        clip: view_proj,
        eye: camera_eye,
        frustum: *frustum_planes,
        viewport: [viewport_height * aspect, viewport_height],
        min_pixels: min_screen_pixels,
    };
    let mut result = MeshletCullResult::default();
    for (i, status) in view.classify(table, world_transform, true).enumerate() {
        match status {
            Status::Visible => result.visible_meshlets.push(i),
            Status::Outside => result.frustum_culled += 1,
            Status::Back => result.cone_culled += 1,
            Status::Small => result.small_culled += 1,
        }
    }
    result
}
enum Status {
    Visible,
    Outside,
    Back,
    Small,
}
#[derive(Clone, Copy)]
pub struct MeshletView {
    pub clip: Mat4,
    pub eye: Vec3,
    pub frustum: Frustum,
    pub viewport: [f32; 2],
    pub min_pixels: f32,
}
impl MeshletView {
    fn classify(
        self,
        table: &MeshletTable,
        world: Affine3A,
        cones: bool,
    ) -> impl Iterator<Item = Status> {
        let basis = world.matrix3;
        let [x, y, z] = [basis.x_axis, basis.y_axis, basis.z_axis];
        let s = x.length_squared();
        let eps = s * 1e-6;
        let uniform = basis.determinant() > 0.
            && s.is_finite()
            && (y.length_squared() - s).abs() <= eps
            && (z.length_squared() - s).abs() <= eps
            && x.dot(y).abs() <= eps
            && y.dot(z).abs() <= eps
            && z.dot(x).abs() <= eps;
        let w = self.clip.row(3).truncate();
        let ortho = w == Vec3::ZERO;
        // Oblique near clipping changes the depth row, never the screen axes.
        // Use depth only to verify handedness in a reverse-Z orthographic view.
        let toward_eye = self
            .clip
            .row(0)
            .truncate()
            .cross(self.clip.row(1).truncate());
        let reference = if ortho {
            self.clip.row(2).truncate()
        } else {
            -w
        };
        let orientation = toward_eye
            .normalize_or_zero()
            .dot(reference.normalize_or_zero());
        let reliable = self.clip.is_finite()
            && self.clip.as_dmat4().determinant() > 0.
            && orientation > 1e-5
            && (!ortho || self.clip.w_axis.w > 0.);
        let local_eye = (cones && uniform && reliable).then(|| {
            if ortho {
                world.inverse().transform_vector3(toward_eye)
            } else {
                world.inverse().transform_point3(self.eye)
            }
        });
        table.meshlets.iter().map(move |m| {
            let Some(bounds) = Aabb3d::from_center_half_extents(m.center, Vec3::splat(m.radius))
                .and_then(|b| b.transformed(world))
            else {
                return Status::Visible;
            };
            // The transformed AABB rounds outward. A second f32 sphere test
            // would lose the center's rounding error at large translations.
            if !self.frustum.intersects_aabb(bounds) {
                return Status::Outside;
            }
            if too_small_projected(bounds, self.clip, self.viewport, self.min_pixels) {
                return Status::Small;
            }
            if let Some(eye) = local_eye
                && m.cone_cutoff < 1.
            {
                let (v, r) = if ortho {
                    (eye, 0.)
                } else {
                    (eye - m.center, m.radius)
                };
                // Bound the most front-facing point over the whole sphere, not just its center.
                if m.cone_axis.dot(v) + r < -(m.cone_cutoff + 2e-6) * v.length() {
                    return Status::Back;
                }
            }
            Status::Visible
        })
    }
    pub fn any_visible(self, table: &MeshletTable, world: Affine3A, cones: bool) -> bool {
        table.meshlets.is_empty()
            || self
                .classify(table, world, cones)
                .any(|s| matches!(s, Status::Visible))
    }
}

/// Opt-in CPU admission of whole draws. Partial clusters retain the stock index buffer.
#[derive(Default, Resource)]
pub struct MeshletCullingSeam;
/// Tied to a specific immutable mesh so replacing a live asset bypasses stale clusters.
#[derive(Clone, Component)]
pub struct MeshletData3d {
    source: Arc<MeshAsset>,
    table: MeshletTable,
}
impl MeshletData3d {
    pub fn new(source: Arc<MeshAsset>, max_triangles: usize) -> Result<Self, MeshletError> {
        if source.topology() != MeshTopology::TriangleList
            || source.attributes().skin.is_some()
            || !source.morph_targets().is_empty()
        {
            return Err(MeshletError::InvalidMesh);
        }
        let table = build_indexed(
            source.positions(),
            source.indices().len(),
            source.indices().iter(),
            max_triangles,
        )?;
        Ok(Self { source, table })
    }
    pub fn table(&self) -> &MeshletTable {
        &self.table
    }
    pub fn matches(&self, source: &Arc<MeshAsset>) -> bool {
        Arc::ptr_eq(&self.source, source)
    }
}

/// Shared Wave 29 orthographic and eight-corner perspective size test.
pub fn too_small_projected(
    bounds: Aabb3d,
    clip: nara_core::Mat4,
    viewport: [f32; 2],
    min_pixels: f32,
) -> bool {
    if !min_pixels.is_finite()
        || min_pixels <= 0.0
        || !clip.is_finite()
        || viewport.iter().any(|v| !v.is_finite() || *v <= 0.0)
    {
        return false;
    }
    let row3 = clip.row(3);
    if row3.truncate().length_squared() <= 1e-12 {
        let w = row3.w.abs();
        if !w.is_finite() || w <= 1e-5 {
            return false;
        }
        let half = bounds.half_extents();
        let px_x = clip.row(0).truncate().abs().dot(half) * viewport[0] / w;
        let px_y = clip.row(1).truncate().abs().dot(half) * viewport[1] / w;
        return px_x.max(px_y) < min_pixels;
    }
    let mut ndc_min = nara_core::Vec2::splat(f32::INFINITY);
    let mut ndc_max = nara_core::Vec2::splat(f32::NEG_INFINITY);
    for corner in crate::visibility::corners(bounds) {
        let clip_pos = clip * corner.extend(1.0);
        if !clip_pos.w.is_finite() || clip_pos.w <= 1e-5 {
            return false;
        }
        let ndc = nara_core::Vec2::new(clip_pos.x, clip_pos.y) / clip_pos.w;
        if !ndc.is_finite() {
            return false;
        }
        ndc_min = ndc_min.min(ndc);
        ndc_max = ndc_max.max(ndc);
    }
    let span_x = (ndc_max.x - ndc_min.x) * 0.5 * viewport[0];
    let span_y = (ndc_max.y - ndc_min.y) * 0.5 * viewport[1];
    span_x.max(span_y) < min_pixels
}
