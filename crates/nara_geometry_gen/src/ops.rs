//! Transactional mesh edits. Failed projections or deformations preserve the input.
use crate::{
    Invalid, MeshBuilder3d, Result,
    builder::{budget, face, gather, try_copy},
    positive,
};
use nara_core::{Vec2, Vec3};
use std::f64::consts::TAU;

#[derive(Debug, Clone, Copy)]
pub enum UvProjection {
    /// UV units per world unit along the two normalized directions.
    Planar {
        origin: Vec3,
        axis_u: Vec3,
        axis_v: Vec3,
        scale: f32,
    },
    /// Split corners per triangle to keep charts independent at hard edges.
    BoxTriplanar { scale: f32 },
    /// U repeats per turn, V repeats per world unit. Seam triangles can exceed U=1.
    Cylindrical {
        center: Vec3,
        axis: Vec3,
        radius_scale: f32,
        height_scale: f32,
    },
}

pub fn uv_project(mesh: &mut MeshBuilder3d, mode: UvProjection) -> Result<()> {
    if mesh.indices.is_empty() {
        return Err(Invalid("no triangles to project"));
    }
    match mode {
        UvProjection::Planar {
            origin,
            axis_u,
            axis_v,
            scale,
        } => {
            positive(scale)?;
            let axis = |v: Vec3| {
                v.as_dvec3()
                    .try_normalize()
                    .ok_or(Invalid("invalid planar axis"))
            };
            let (u, v) = (axis(axis_u)?, axis(axis_v)?);
            if u.cross(v).try_normalize().is_none() {
                return Err(Invalid("parallel planar axes"));
            }
            let mut vertices = try_copy(&mesh.vertices)?;
            for vert in &mut vertices {
                let p = vert.position.as_dvec3() - origin.as_dvec3();
                vert.uv = (glam::DVec2::new(p.dot(u), p.dot(v)) * f64::from(scale)).as_vec2();
            }
            mesh.replace_vertices(vertices)?;
            Ok(())
        }
        UvProjection::BoxTriplanar { scale } => {
            positive(scale)?;
            budget(mesh.indices.len(), mesh.indices.len())?;
            let mut output = MeshBuilder3d::new();
            for tri in mesh.indices.as_chunks::<3>().0 {
                let corners = mesh.triangle(tri);
                let n = face(corners)?.abs();
                let base = output.vertices.len() as u32;
                for v in corners {
                    let p = v.position;
                    let uv = if n.x >= n.y && n.x >= n.z {
                        Vec2::new(p.z, p.y)
                    } else if n.y >= n.z {
                        Vec2::new(p.x, p.z)
                    } else {
                        Vec2::new(p.x, p.y)
                    };
                    output.push_vertex(p, v.normal, uv * scale, v.color)?;
                }
                output.push_triangle(base, base + 1, base + 2)?;
            }
            output.face_groups.copy_from_slice(&mesh.face_groups);
            output.uv1 = gather(&mesh.uv1, &mesh.indices)?;
            output.aux = gather(&mesh.aux, &mesh.indices)?;
            *mesh = output;
            Ok(())
        }
        UvProjection::Cylindrical {
            center,
            axis,
            radius_scale,
            height_scale,
        } => {
            positive(radius_scale)?;
            positive(height_scale)?;
            let axis = axis
                .as_dvec3()
                .try_normalize()
                .ok_or(Invalid("invalid cylinder axis"))?;
            let x = axis.any_orthonormal_vector();
            let y = axis.cross(x);
            let mut output = MeshBuilder3d {
                indices: try_copy(&mesh.indices)?,
                face_groups: try_copy(&mesh.face_groups)?,
                ..Default::default()
            };
            let mut projected = try_copy(&mesh.vertices)?;
            let mut poles = Vec::new();
            poles.try_reserve_exact(projected.len())?;
            for v in &mut projected {
                let d = v.position.as_dvec3() - center.as_dvec3();
                let (dx, dy) = (d.dot(x), d.dot(y));
                // Bound dot-product cancellation in the radial plane. A long
                // axial component alone must not hide a thin cylinder.
                let scale = d.abs().dot(x.abs() + y.abs());
                poles.push(dx.hypot(dy) <= 8.0 * f64::EPSILON * scale);
                v.uv = Vec2::new(
                    ((dy.atan2(dx) / TAU + 0.5) * f64::from(radius_scale)) as f32,
                    (d.dot(axis) * f64::from(height_scale)) as f32,
                );
                if !v.uv.is_finite() {
                    return Err(Invalid("non-finite cylindrical UV"));
                }
            }
            // Index each chart independently to avoid unused vertices. Only
            // vertices used on both sides of the seam need a second copy.
            let mut charts = Vec::new();
            charts.try_reserve_exact(projected.len())?;
            charts.resize(projected.len(), [None; 2]);
            let mut sources = Vec::new();
            for tri in output.indices.as_chunks_mut::<3>().0 {
                let mut angles =
                    tri.map(|i| (!poles[i as usize]).then_some(projected[i as usize].uv.x));
                let mut radial = angles.iter().flatten().copied();
                let Some((a, b)) = radial.next().zip(radial.next()) else {
                    return Err(Invalid("cylindrical face needs two off-axis vertices"));
                };
                let (lo, hi) =
                    radial.fold((a.min(b), a.max(b)), |(lo, hi), u| (lo.min(u), hi.max(u)));
                let seam = hi - lo > radius_scale * 0.5;
                for u in angles.iter_mut().flatten() {
                    if seam && *u < radius_scale * 0.5 {
                        *u += radius_scale;
                    }
                }
                // The pole has no azimuth and needs a separate midpoint per sector.
                let midpoint = angles.iter().flatten().map(|u| u * 0.5).sum();
                for (index, angle) in tri.iter_mut().zip(angles) {
                    let i = *index as usize;
                    let mut v = projected[i];
                    let shifted = angle.is_some_and(|u| u != v.uv.x);
                    let slot = &mut charts[i][usize::from(shifted)];
                    if let Some(copy) = *slot {
                        *index = copy;
                        continue;
                    }
                    v.uv.x = angle.unwrap_or(midpoint);
                    budget(output.vertices.len() + 1, mesh.indices.len())?;
                    if !v.uv.is_finite() {
                        return Err(Invalid("UV seam overflow"));
                    }
                    *index = output.vertices.len() as u32;
                    if angle.is_some() {
                        *slot = Some(*index);
                    }
                    sources.try_reserve(1)?;
                    output.vertices.try_reserve(1)?;
                    sources.push(i as u32);
                    output.vertices.push(v);
                }
            }
            for chart in &charts {
                if let [Some(a), Some(b)] = *chart {
                    output.seams.try_reserve(1)?;
                    output.seams.push((a, b));
                }
            }
            for &(old_a, old_b) in &mesh.seams {
                let first_copy = |idx: u32| {
                    charts
                        .get(idx as usize)
                        .and_then(|pair| pair[0].or(pair[1]))
                };
                if let (Some(a), Some(b)) = (first_copy(old_a), first_copy(old_b))
                    && a != b
                {
                    output.seams.try_reserve(1)?;
                    output.seams.push((a, b));
                }
            }
            output.uv1 = gather(&mesh.uv1, &sources)?;
            output.aux = gather(&mesh.aux, &sources)?;
            *mesh = output;
            Ok(())
        }
    }
}

pub fn deform_positions(
    mesh: &mut MeshBuilder3d,
    deform: impl Fn(Vec3, Vec3, Vec2) -> Vec3,
    recompute_normals: bool,
) -> Result<()> {
    if mesh.indices.is_empty() {
        return Err(Invalid("no triangles to deform"));
    }
    let mut vertices = try_copy(&mesh.vertices)?;
    for v in &mut vertices {
        v.position = deform(v.position, v.normal, v.uv);
    }
    let mut output = MeshBuilder3d {
        indices: try_copy(&mesh.indices)?,
        face_groups: try_copy(&mesh.face_groups)?,
        uv1: mesh.uv1.as_deref().map(try_copy).transpose()?,
        aux: mesh.aux.as_deref().map(try_copy).transpose()?,
        seams: try_copy(&mesh.seams)?,
        ..Default::default()
    };
    output.replace_vertices(vertices)?;
    output.seams.retain(|&(a, b)| {
        output.vertices[a as usize].position == output.vertices[b as usize].position
    });
    if recompute_normals {
        output.recompute_smooth_normals()?;
    }
    *mesh = output;
    Ok(())
}
