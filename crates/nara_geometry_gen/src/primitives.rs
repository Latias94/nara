//! Parametric surfaces and oriented structural connectors.
use crate::tessellation::section_axis;
use crate::{
    Invalid, MeshBuilder3d, Result,
    builder::{budget, grid_budget, unit},
    positive,
};
use nara_core::{Vec2, Vec3};

/// U and V are normalized. The positive face points along dP/du cross dP/dv.
/// A wrapped dimension shares its first sample across the UV seam. A collapsed
/// boundary ring forms a pole with one vertex per sector at the sector's mid-U.
pub fn parametric_grid(
    u_steps: u32,
    v_steps: u32,
    wrap_u: bool,
    wrap_v: bool,
    surface_fn: impl Fn(f32, f32) -> Vec3,
) -> Result<MeshBuilder3d> {
    grid_budget(u_steps, v_steps)?;
    if (wrap_u && u_steps < 3) || (wrap_v && v_steps < 3) {
        return Err(Invalid("wrapped axes need three steps"));
    }

    // Put the periodic direction in columns so either axis can surround a pole.
    let swap = wrap_v && !wrap_u;
    let (w, h) = if swap {
        (v_steps, u_steps)
    } else {
        (u_steps, v_steps)
    };
    let (periodic, looped) = (wrap_u || wrap_v, wrap_u && wrap_v);
    let uv = |u, v| {
        if swap {
            Vec2::new(v, u)
        } else {
            Vec2::new(u, v)
        }
    };
    let mut points = Vec::new();
    points.try_reserve_exact(((w + 1) * (h + 1)) as usize)?;
    for y in 0..=h {
        for x in 0..=w {
            let t = uv(
                if periodic && x == w {
                    0.
                } else {
                    x as f32 / w as f32
                },
                if looped && y == h {
                    0.
                } else {
                    y as f32 / h as f32
                },
            );
            let p = surface_fn(t.x, t.y);
            if !p.is_finite() {
                return Err(Invalid("non-finite surface sample"));
            }
            points.push(p);
        }
    }
    let index = |x: u32, y: u32| (y * (w + 1) + x) as usize;
    let mut poles = [false; 2];
    if periodic && !looped {
        // Compare local geometry in f64. A single ULP at a translated
        // coordinate can cover an entire resolvable ring.
        let span = |samples: &[Vec3]| {
            let first = samples[0];
            let (lo, hi) = samples
                .iter()
                .fold((first, first), |(lo, hi), &p| (lo.min(p), hi.max(p)));
            hi.as_dvec3().distance(lo.as_dvec3())
        };
        let ring_span = |y| span(&points[index(0, y)..index(w, y)]);
        poles = [0, h].map(|y| {
            let diameter = ring_span(y);
            if diameter == 0. {
                return true;
            }
            if diameter >= 1. {
                return false;
            }
            let next = if y == 0 { 1 } else { h - 1 };
            let point = |x, y| points[index(x, y)].as_dvec3();
            let step = point(0, y).distance(point(0, next));
            // sin(f32::PI) overshoots zero, reversing the tiny end ring.
            // A narrow open frustum still runs in the same direction. Allow
            // only double-precision residue there (e.g. sin(f64::PI)).
            let chord = |row| point(w / 2, row) - point(0, row);
            let eps = if chord(y).dot(chord(next)) < 0. {
                f64::from(f32::EPSILON)
            } else {
                f64::EPSILON
            };
            // A finer meridian divides the local step, not the angle error.
            diameter <= 4. * eps * f64::from(h) * step.min(ring_span(next))
                && diameter <= 4. * eps * span(&points)
        });
        for (pole, y) in [(poles[0], 0), (poles[1], h)] {
            if pole {
                let p = points[index(0, y)];
                for x in 0..=w {
                    points[index(x, y)] = p;
                }
            }
        }
    }
    let at = |x, y| points[index(x, y)];
    let side = |i: u32, n: u32, wrap: bool| {
        if wrap && (i == 0 || i == n) {
            (n - 1, 1)
        } else {
            (i.saturating_sub(1), (i + 1).min(n))
        }
    };
    let mut mesh = MeshBuilder3d::new();
    if periodic {
        mesh.seams.try_reserve_exact(h as usize + 1)?;
    }
    let mut previous = 0;
    for y in 0..=h {
        let pole = (y == 0 && poles[0]) || (y == h && poles[1]);
        let base = mesh.vertices.len() as u32;
        let v = y as f32 / h as f32;
        if pole {
            let p = at(0, y);
            let k = if y == 0 { 1 } else { h - 1 };
            let sum = (0..w)
                .map(|x| crate::triangle::area_normal([p, at(x + 1, k), at(x, k)]))
                .sum::<glam::DVec3>();
            let normal = (if y == 0 { sum } else { -sum })
                .normalize_or_zero()
                .as_vec3();
            for x in 0..w {
                mesh.push_vertex(p, normal, uv((x as f32 + 0.5) / w as f32, v), None)?;
            }
        } else {
            if periodic {
                mesh.seams.push((base, base + w));
            }
            let (bottom, top) = side(y, h, looped);
            for x in 0..=w {
                let (left, right) = side(x, w, periodic);
                let du = at(right, y).as_dvec3() - at(left, y).as_dvec3();
                let dv = at(x, top).as_dvec3() - at(x, bottom).as_dvec3();
                mesh.push_vertex(
                    at(x, y),
                    du.cross(dv).normalize_or_zero().as_vec3(),
                    uv(x as f32 / w as f32, v),
                    None,
                )?;
            }
        }
        if y > 0 {
            for x in 0..w {
                let (a, b) = (previous + x, base + x);
                if y == 1 && poles[0] {
                    mesh.push_triangle(a, b + 1, b)?;
                } else if pole {
                    mesh.push_triangle(a, a + 1, b)?;
                } else {
                    mesh.push_quad(a, a + 1, b + 1, b)?;
                }
            }
        }
        previous = base;
    }
    if looped {
        mesh.seams.try_reserve_exact(w as usize + 1)?;
        mesh.seams.extend((0..=w).map(|x| (x, previous + x)));
    }
    if swap {
        mesh.flip_winding();
    }
    Ok(mesh)
}

/// Width follows the local right axis, height the projected up hint.
pub fn beam_between(
    start: Vec3,
    end: Vec3,
    width: f32,
    height: f32,
    up_hint: Vec3,
) -> Result<MeshBuilder3d> {
    positive(width)?;
    positive(height)?;
    if !up_hint.is_finite() {
        return Err(Invalid("invalid up hint"));
    }
    let z = (end.as_dvec3() - start.as_dvec3())
        .try_normalize()
        .ok_or(Invalid("invalid beam axis"))?;
    let right = up_hint.as_dvec3().normalize_or_zero().cross(z);
    let x = if right.length_squared() < 1e-10 {
        z.any_orthonormal_vector()
    } else {
        right.normalize()
    };
    let y = z.cross(x);
    let (x, y, z) = (x.as_vec3(), y.as_vec3(), z.as_vec3());
    let (dx, dy) = (x * (width * 0.5), y * (height * 0.5));
    let offsets = [-dx - dy, dx - dy, dx + dy, -dx + dy];
    let (a, b) = (offsets.map(|d| start + d), offsets.map(|d| end + d));
    let mut mesh = MeshBuilder3d::new();
    let mut quad = |positions: [Vec3; 4], normal| -> Result<()> {
        let i = mesh.vertices.len() as u32;
        for (p, t) in positions
            .into_iter()
            .zip([Vec2::ZERO, Vec2::X, Vec2::ONE, Vec2::Y])
        {
            mesh.push_vertex(p, normal, t, None)?;
        }
        mesh.push_quad(i, i + 1, i + 2, i + 3)
    };
    quad([a[3], a[2], a[1], a[0]], -z)?;
    quad(b, z)?;
    for (i, n) in [-y, x, y, -x].into_iter().enumerate() {
        let j = (i + 1) % 4;
        quad([a[i], a[j], b[j], b[i]], n)?;
    }
    Ok(mesh)
}

pub fn cylinder_between(
    start: Vec3,
    end: Vec3,
    radius_start: f32,
    radius_end: f32,
    segments: u32,
    capped: bool,
) -> Result<MeshBuilder3d> {
    positive(radius_start)?;
    positive(radius_end)?;
    grid_budget(segments, 1)?;
    if segments < 3 {
        return Err(Invalid("cylinder needs three segments"));
    }
    let n = segments as usize;
    budget(
        (n + 1) * if capped { 4 } else { 2 },
        n * if capped { 12 } else { 6 },
    )?;
    let delta = end.as_dvec3() - start.as_dvec3();
    let z = unit(delta.normalize_or_zero().as_vec3())?;
    let x = z.any_orthonormal_vector();
    let y = z.cross(x);
    let slope = (f64::from(radius_start) - f64::from(radius_end)) / delta.length();
    let mut mesh = MeshBuilder3d::new();
    for (row, (origin, radius)) in [(start, radius_start), (end, radius_end)]
        .into_iter()
        .enumerate()
    {
        let base = mesh.vertices.len() as u32;
        for i in 0..=segments {
            let (axis, u) = section_axis(i, segments);
            let r = x * axis.x + y * axis.y;
            mesh.push_vertex(
                origin + radius * r,
                (r.as_dvec3() + z.as_dvec3() * slope).normalize().as_vec3(),
                Vec2::new(u, row as f32),
                None,
            )?;
            if row == 1 && i > 0 {
                mesh.push_quad(i - 1, i, base + i, base + i - 1)?;
            }
        }
        mesh.seams.push((base, base + segments));
        if capped {
            let normal = if row == 0 { -z } else { z };
            let center = mesh.push_vertex(origin, normal, Vec2::splat(0.5), None)?;
            for i in 0..segments {
                let p = mesh.vertices[(base + i) as usize].position;
                let dir = section_axis(i, segments).0;
                mesh.push_vertex(p, normal, (dir + Vec2::ONE) * 0.5, None)?;
            }
            for i in 0..segments {
                let (a, b) = (center + 1 + i, center + 1 + (i + 1) % segments);
                if row == 0 {
                    mesh.push_triangle(center, b, a)?;
                } else {
                    mesh.push_triangle(center, a, b)?;
                }
            }
        }
    }
    Ok(mesh)
}
