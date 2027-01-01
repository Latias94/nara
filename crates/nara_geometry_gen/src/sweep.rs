//! Parallel transport, XY cross sections and Y-axis surfaces of revolution.
use crate::{
    Invalid, MeshBuilder3d, Profile2d, Result,
    builder::{budget, grid_budget, unit},
    positive,
    tessellation::{arc_length_uv, pole_axis, section_axis},
};
use nara_core::{Quat, Vec2, Vec3, spline::Spline3d};

#[derive(Clone, Copy)]
struct Frame {
    p: Vec3,
    x: Vec3,
    y: Vec3,
    z: Vec3,
    v: f32,
}
impl Frame {
    fn direction(self, d: Vec2) -> Vec3 {
        self.x * d.x + self.y * d.y
    }

    fn position(self, d: Vec2) -> Vec3 {
        self.p + self.direction(d)
    }
}

fn frames(spline: &Spline3d, samples: u32) -> Result<Vec<Frame>> {
    if samples < if spline.is_closed() { 3 } else { 2 } {
        return Err(Invalid("insufficient spline samples"));
    }
    let last = if spline.is_closed() {
        samples
    } else {
        samples - 1
    };
    grid_budget(1, last)?;
    Ok((0..=last)
        .map(|i| {
            let v = i as f32 / last as f32;
            let t = if i == last {
                if spline.is_closed() { 0. } else { 1. }
            } else {
                spline.distance_to_t(spline.total_length() * v)
            };
            let f = spline.sample_frame(t);
            Frame {
                p: f.position,
                x: f.normal,
                y: f.binormal,
                z: f.tangent,
                v,
            }
        })
        .collect())
}

/// Samples count distinct stations. Closed splines also duplicate the seam at V=1.
/// Twist is in radians as a function of normalized arc length. On closed
/// splines the endpoint angles must match modulo a turn within 1e-4 radians.
pub fn ribbon_along_spline(
    spline: &Spline3d,
    samples: u32,
    half_width: f32,
    twist_fn: Option<&dyn Fn(f32) -> f32>,
) -> Result<MeshBuilder3d> {
    positive(half_width)?;
    ribbon(
        &frames(spline, samples)?,
        half_width,
        twist_fn,
        spline.is_closed(),
    )
}

/// One station per polyline vertex, transporting the width by the minimal rotation
/// between consecutive chord bisectors.
pub fn ribbon_along_points(
    points: &[Vec3],
    half_width: f32,
    twist_fn: Option<&dyn Fn(f32) -> f32>,
) -> Result<MeshBuilder3d> {
    positive(half_width)?;
    if points.len() < 2 {
        return Err(Invalid("ribbon needs at least two points"));
    }
    budget(
        points.len().saturating_mul(2),
        points.len().saturating_mul(6),
    )?;
    let total = points
        .windows(2)
        .map(|p| p[0].as_dvec3().distance(p[1].as_dvec3()))
        .sum::<f64>();
    let direction = |a: Vec3, b: Vec3| {
        (b.as_dvec3() - a.as_dvec3())
            .try_normalize()
            .ok_or(Invalid("invalid ribbon segment"))
    };
    let mut v = 0.;
    let mut z = direction(points[0], points[1])?.as_vec3();
    let mut x = z.any_orthonormal_vector();
    let mut length = 0.;
    let mut path = Vec::with_capacity(points.len());
    for (i, &p) in points.iter().enumerate() {
        if i > 0 {
            let incoming = direction(points[i - 1], p)?;
            let next = if i + 1 < points.len() {
                (incoming + direction(p, points[i + 1])?)
                    .try_normalize()
                    .ok_or(Invalid("ambiguous ribbon reversal"))?
            } else {
                incoming
            }
            .as_vec3();
            if next.dot(z) < -0.999999 {
                return Err(Invalid("ambiguous ribbon reversal"));
            }
            x = Quat::from_rotation_arc(z, next) * x;
            x = unit(next.cross(x).cross(next))?;
            z = next;
            length += p.as_dvec3().distance(points[i - 1].as_dvec3());
            v = arc_length_uv(length, total, v, points.len() - 1 - i);
        }
        path.push(Frame {
            p,
            x,
            y: z.cross(x),
            z,
            v,
        });
    }
    ribbon(&path, half_width, twist_fn, false)
}
fn ribbon(
    path: &[Frame],
    width: f32,
    twist: Option<&dyn Fn(f32) -> f32>,
    closed: bool,
) -> Result<MeshBuilder3d> {
    let mut mesh = MeshBuilder3d::new();
    let count = path.len() - usize::from(closed);
    let mut edges = Vec::with_capacity(count);
    let mut initial = 0.;
    for (i, &f) in path.iter().enumerate() {
        let angle = twist.map_or(0., |fun| fun(f.v));
        if !angle.is_finite() {
            return Err(Invalid("non-finite twist"));
        }
        if i == 0 {
            initial = angle;
        }
        if i == count {
            let turn = std::f64::consts::TAU;
            let delta = (f64::from(angle) - f64::from(initial)).rem_euclid(turn);
            if delta.min(turn - delta) > 1e-4 {
                return Err(Invalid("closed ribbon twist must match modulo TAU"));
            }
            break;
        }
        let offset = width * f.direction(Vec2::from_angle(angle));
        edges.push([f.p - offset, f.p + offset]);
    }
    for i in 0..count {
        let prev = if closed && i == 0 {
            count - 1
        } else {
            i.saturating_sub(1)
        };
        let next = if closed {
            (i + 1) % count
        } else {
            (i + 1).min(count - 1)
        };
        let across = edges[i][1].as_dvec3() - edges[i][0].as_dvec3();
        for j in 0..2 {
            let along = edges[next][j].as_dvec3() - edges[prev][j].as_dvec3();
            mesh.push_vertex(
                edges[i][j],
                across.cross(along).normalize_or_zero().as_vec3(),
                Vec2::new(j as f32, path[i].v),
                None,
            )?;
        }
    }
    if closed {
        let base = mesh.vertices.len() as u32;
        for j in 0..2 {
            let mut copy = mesh.vertices[j as usize];
            copy.uv.y = 1.;
            mesh.vertices.push(copy);
            mesh.seams.push((j, base + j));
        }
    }
    for i in (2..mesh.vertices.len() as u32).step_by(2) {
        mesh.push_quad(i - 2, i - 1, i + 1, i)?;
    }
    Ok(mesh)
}

/// Front faces +Z at depth/2. The back lies at -depth/2.
pub fn extrude_profile(
    profile: &Profile2d,
    depth: f32,
    cap_front: bool,
    cap_back: bool,
) -> Result<MeshBuilder3d> {
    positive(depth)?;
    let station = |v: f32| Frame {
        p: Vec3::Z * ((v - 0.5) * depth),
        x: Vec3::X,
        y: Vec3::Y,
        z: Vec3::Z,
        v,
    };
    sections(
        profile,
        &[station(0.), station(1.)],
        cap_back,
        cap_front,
        true,
    )
}

/// U follows the contour, V follows the path. A closed path needs no end caps.
pub fn sweep_profile(
    profile: &Profile2d,
    spline: &Spline3d,
    samples: u32,
    cap_ends: bool,
) -> Result<MeshBuilder3d> {
    let cap = cap_ends && !spline.is_closed();
    grid_budget(profile.edges() as u32, samples.saturating_sub(1))?;
    let mut mesh = sections(profile, &frames(spline, samples)?, cap, cap, false)?;
    let stride = profile.edges() as u32 + 1;
    if profile.is_closed() {
        let rows = samples + u32::from(spline.is_closed());
        for row in 0..rows {
            let base = row * stride;
            mesh.seams.push((base, base + stride - 1));
        }
    }
    if spline.is_closed() {
        mesh.seams
            .extend((0..stride).map(|i| (i, samples * stride + i)));
    }
    Ok(mesh)
}

fn edge_normal(a: Vec2, b: Vec2) -> glam::DVec2 {
    -(b.as_dvec2() - a.as_dvec2()).normalize().perp()
}

fn sections(
    profile: &Profile2d,
    path: &[Frame],
    back: bool,
    front: bool,
    flat: bool,
) -> Result<MeshBuilder3d> {
    let mut contour = profile.clone();
    contour.ensure_ccw();
    let edges = contour.edges();
    let caps = usize::from(front) + usize::from(back);
    let stride = if flat { 2 * edges } else { edges + 1 };
    let count = contour.points().len();
    budget(
        stride
            .saturating_mul(path.len())
            .saturating_add(caps * count),
        (6 * edges)
            .saturating_mul(path.len() - 1)
            .saturating_add(3 * caps * (count - 2)),
    )?;
    let triangles = if caps > 0 {
        contour.triangles()?
    } else {
        Vec::new()
    };
    let perimeter = contour.perimeter_f64();
    let mut u = 0.;
    let mut section = Vec::with_capacity(stride);
    let normal = |i| edge_normal(contour.point(i), contour.point(i + 1));
    let mut distance = 0.;
    for i in 0..=edges {
        let p = contour.point(i);
        let incoming = normal((i + edges - 1) % edges);
        let outgoing = normal(i % edges);
        if flat {
            if i > 0 {
                section.push((p, incoming, u));
            }
            if i < edges {
                section.push((p, outgoing, u));
            }
        } else {
            let n = if contour.is_closed() || (i > 0 && i < edges) {
                let sum = incoming + outgoing;
                // Unit edge normals can cancel to roundoff at a hairpin.
                if sum.length_squared() <= f64::EPSILON {
                    incoming
                } else {
                    sum.normalize()
                }
            } else if i == 0 {
                outgoing
            } else {
                incoming
            };
            section.push((p, n, u));
        }
        if i < edges {
            distance += contour.edge_length(i);
            u = arc_length_uv(distance, perimeter, u, edges - 1 - i);
        }
    }
    let mut mesh = MeshBuilder3d::new();
    for &f in path {
        let base = mesh.vertices.len() as u32;
        for &(p, n, u) in &section {
            mesh.push_vertex(
                f.position(p),
                f.direction(n.as_vec2()),
                Vec2::new(u, f.v),
                None,
            )?;
        }
        if base > 0 {
            for i in 0..edges {
                let b = base + if flat { 2 * i as u32 } else { i as u32 };
                let a = b - stride as u32;
                mesh.push_quad(a, a + 1, b + 1, b)?;
            }
        }
    }
    let (lo, hi) = contour.bounds();
    for (enabled, f, sign) in [(back, path[0], -1.), (front, path[path.len() - 1], 1.)] {
        if !enabled {
            continue;
        }
        let base = mesh.vertices.len() as u32;
        for &p in contour.points() {
            mesh.push_vertex(
                f.position(p),
                f.z * sign,
                ((p.as_dvec2() - lo.as_dvec2()) / (hi.as_dvec2() - lo.as_dvec2())).as_vec2(),
                None,
            )?;
        }
        for &[a, b, c] in &triangles {
            if sign > 0. {
                mesh.push_triangle(base + a, base + b, base + c)?;
            } else {
                mesh.push_triangle(base + a, base + c, base + b)?;
            }
        }
    }
    Ok(mesh)
}

/// Revolve (nonnegative radius, height) around +Y. Each profile edge keeps
/// sharp corners. Axis endpoints generate a triangle fan, with no collapsed quads.
pub fn lathe_profile(profile: &Profile2d, segments: u32) -> Result<MeshBuilder3d> {
    if segments < 3 || profile.points().iter().any(|p| p.x < 0.) {
        return Err(Invalid("invalid lathe resolution or radius"));
    }
    grid_budget(segments, profile.edges() as u32)?;
    budget(
        (segments as usize + 1) * 2 * profile.edges(),
        6 * segments as usize * profile.edges(),
    )?;
    let area = (0..profile.edges())
        .map(|i| {
            let (a, b) = (profile.point(i), profile.point(i + 1));
            (a.x as f64 + b.x as f64) * (b.y as f64 - a.y as f64)
        })
        .sum::<f64>();
    let mut mesh = MeshBuilder3d::new();
    let mut distance = 0.;
    let total = profile.perimeter_f64();
    let mut v1 = 0.;
    for i in 0..profile.edges() {
        let (a, b) = (profile.point(i), profile.point(i + 1));
        let v0 = v1;
        distance += profile.edge_length(i);
        v1 = arc_length_uv(distance, total, v0, profile.edges() - 1 - i);
        if a.x == 0. && b.x == 0. {
            continue;
        }
        let n = edge_normal(a, b).as_vec2();
        let base = mesh.vertices.len() as u32;
        for j in 0..=segments {
            for (p, v) in [(a, v0), (b, v1)] {
                if j == segments && p.x == 0. {
                    continue;
                }
                let (axis, u) = if p.x == 0. {
                    pole_axis(j, segments)
                } else {
                    section_axis(j, segments)
                };
                let r = Vec3::new(axis.x, 0., -axis.y);
                mesh.push_vertex(
                    r * p.x + Vec3::Y * p.y,
                    r * n.x + Vec3::Y * n.y,
                    Vec2::new(u, v),
                    None,
                )?;
            }
        }
        let seam = base + 2 * segments;
        if a.x != 0. {
            mesh.seams.push((base, seam));
        }
        if b.x != 0. {
            mesh.seams.push((base + 1, seam + u32::from(a.x != 0.)));
        }
        for j in 0..segments {
            let k = base + 2 * j;
            if a.x == 0. {
                mesh.push_triangle(k, if j + 1 == segments { k + 2 } else { k + 3 }, k + 1)?;
            } else if b.x == 0. {
                mesh.push_triangle(k, k + 2, k + 1)?;
            } else {
                mesh.push_quad(k, k + 2, k + 3, k + 1)?;
            }
        }
    }
    if mesh.indices.is_empty() {
        return Err(Invalid("lathe lies on axis"));
    }
    if area < 0. {
        mesh.flip_winding();
    }
    Ok(mesh)
}
