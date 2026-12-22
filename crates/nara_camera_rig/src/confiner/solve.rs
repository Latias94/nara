use super::*;
use crate::{RigDiagnostics, RigIssue};
use nara_core::Affine2;
use nara_ecs::{Entity, Res, ResMut, SystemParam};
use nara_scene::{SpatialRoots, WorldOriginOffset3d};

#[derive(SystemParam)]
pub(crate) struct Constraints<'w, 's> {
    pub(crate) roots: SpatialRoots<'w, 's>,
    origin: Res<'w, WorldOriginOffset3d>,
    pub diagnostics: ResMut<'w, RigDiagnostics>,
}
impl Constraints<'_, '_> {
    pub fn local(
        &mut self,
        e: Entity,
        c: Option<&CameraConfiner>,
        flat: bool,
    ) -> Option<CameraBounds> {
        let c = c?;
        if !c.is_valid() || flat && matches!(c.bounds, CameraBounds::Obb { .. }) {
            self.diagnostics.report(e, RigIssue::InvalidBounds);
            return None;
        }
        let offset = if self.roots.is_exempt(e) {
            WorldOriginOffset3d::default()
        } else {
            *self.origin
        };
        let local = |v: Vec3| offset.world_f64_to_local(v.to_array().map(f64::from));
        let local2 = |p: Vec2| {
            if flat {
                local(p.extend(0.)).truncate()
            } else {
                let v = local(Vec3::new(p.x, 0., p.y));
                Vec2::new(v.x, v.z)
            }
        };
        Some(match &c.bounds {
            CameraBounds::Rect { min, max } => CameraBounds::Rect {
                min: local2(*min),
                max: local2(*max),
            },
            CameraBounds::Convex { vertices } => CameraBounds::Convex {
                vertices: vertices.iter().copied().map(local2).collect(),
            },
            CameraBounds::Obb {
                center,
                half_extents,
                rotation,
            } => CameraBounds::Obb {
                center: local(*center),
                half_extents: *half_extents,
                rotation: rotation.as_dquat().normalize().as_quat(),
            },
        })
    }
}

#[derive(Copy, Clone)]
pub(crate) struct Rect {
    pub min: Vec2,
    pub max: Vec2,
}
impl Rect {
    pub fn center_limits(self, half: Vec2) -> (Vec2, Vec2) {
        let mid = self.min * 0.5 + self.max * 0.5;
        ((self.min + half).min(mid), (self.max - half).max(mid))
    }
}

// Clip each displaced edge against all other half spaces. Keeping the source order also
// resolves ties at vertices and supports a feasible set that has collapsed to a segment.
fn polygon(
    v: &[Vec2],
    center: Vec2,
    basis: Affine2,
    half: Vec2,
    snap: Option<f32>,
) -> Option<Vec2> {
    let mut planes = Vec::with_capacity(v.len());
    for (&a, &b) in v.iter().zip(v.iter().cycle().skip(1)) {
        let edge = b.as_dvec2() - a.as_dvec2();
        let n = -edge.perp().try_normalize()?;
        let support = n.dot(basis.matrix2.x_axis.as_dvec2()).abs() * f64::from(half.x)
            + n.dot(basis.matrix2.y_axis.as_dvec2()).abs() * f64::from(half.y);
        planes.push((n, n.dot(a.as_dvec2()) - support));
    }
    let inside = |p| planes.iter().all(|&(n, c)| n.dot(p) <= c);
    let p = center.as_dvec2();
    let mut nearest = inside(p).then_some(p);
    let mut distance = if nearest.is_some() { 0. } else { f64::INFINITY };
    if nearest.is_none() {
        for (i, &(normal, c)) in planes.iter().enumerate() {
            let origin = normal * c;
            let dir = normal.perp();
            let mut range = (f64::NEG_INFINITY, f64::INFINITY);
            if planes
                .iter()
                .enumerate()
                .all(|(j, &(n, d))| i == j || clip(&mut range, n.dot(dir), d - n.dot(origin)))
            {
                let q = origin + dir * dir.dot(p - origin).clamp(range.0, range.1);
                let d = p.distance_squared(q);
                if d < distance {
                    distance = d;
                    nearest = Some(q)
                }
            }
        }
    }
    let q = nearest?;
    if let Some(ppu) = snap.filter(|v| v.is_finite() && *v > 0.).map(f64::from) {
        let grid = ((q * ppu).round() / ppu).as_vec2();
        if inside(grid.as_dvec2()) {
            return Some(grid);
        }
    }
    Some(q.as_vec2())
}
fn clip(range: &mut (f64, f64), slope: f64, limit: f64) -> bool {
    if slope > 0. {
        range.1 = range.1.min(limit / slope)
    } else if slope < 0. {
        range.0 = range.0.max(limit / slope)
    } else {
        return limit >= 0.;
    }
    range.0 <= range.1
}
fn centroid(v: &[Vec2]) -> Vec2 {
    let origin = v[0].as_dvec2();
    let mut sum = Vec2::ZERO.as_dvec2();
    let mut area = 0.;
    for pair in v[1..].windows(2) {
        let a = pair[0].as_dvec2() - origin;
        let b = pair[1].as_dvec2() - origin;
        let cross = a.perp_dot(b);
        area += cross;
        sum += (a + b) * cross;
    }
    // A very large accumulated offset may collapse the local f32 vertices.
    if area == 0. {
        return v[0];
    }
    (origin + sum / (3. * area)).as_vec2()
}
pub(crate) fn flat_pose(
    bounds: Option<&CameraBounds>,
    base: Affine2,
    half: Vec2,
    shake: Affine2,
    snap: Option<f32>,
) -> (Affine2, bool) {
    let mut display = Affine2 {
        matrix2: shake.matrix2 * base.matrix2,
        translation: base.translation + shake.translation,
    };
    if !display.translation.is_finite() {
        display.translation = base.translation
    }
    let center = display.translation;
    let mut small = false;
    display.translation = match bounds {
        Some(CameraBounds::Rect { min, max }) => {
            let world = *max * 0.5 - *min * 0.5;
            let footprint =
                |p: Affine2| p.matrix2.x_axis.abs() * half.x + p.matrix2.y_axis.abs() * half.y;
            if (footprint(display).cmpgt(world) & footprint(base).cmple(world)).any() {
                display.matrix2 = base.matrix2;
            }
            small = footprint(display).cmpgt(world).any();
            constrain(
                center,
                Some(
                    Rect {
                        min: *min,
                        max: *max,
                    }
                    .center_limits(footprint(display)),
                ),
                snap,
            )
        }
        Some(CameraBounds::Convex { vertices }) => polygon(vertices, center, display, half, snap)
            .or_else(|| {
                if display.matrix2 == base.matrix2 {
                    return None;
                }
                display.matrix2 = base.matrix2;
                polygon(vertices, center, base, half, snap)
            })
            .unwrap_or_else(|| {
                small = true;
                centroid(vertices)
            }),
        _ => constrain(center, None, snap),
    };
    (display, small)
}

impl CameraBounds {
    pub(crate) fn project_eye(&self, eye: Vec3) -> Vec3 {
        let xz = Vec2::new(eye.x, eye.z);
        let point = match self {
            Self::Rect { min, max } => xz.clamp(*min, *max),
            Self::Convex { vertices } => polygon(vertices, xz, Affine2::IDENTITY, Vec2::ZERO, None)
                .unwrap_or_else(|| centroid(vertices)),
            Self::Obb {
                center,
                rotation,
                half_extents,
            } => {
                let q = rotation.conjugate() * (eye - *center);
                return *center + *rotation * q.clamp(-*half_extents, *half_extents);
            }
        };
        Vec3::new(point.x, eye.y, point.y)
    }
    /// Intersect the sweep-safe prefix of the ray with the permitted eye interval.
    pub(crate) fn arm(&self, pivot: Vec3, offset: Vec3, safe: f32, desired: f32) -> (f32, bool) {
        let len = offset.length();
        let dir = offset.normalize_or_zero();
        let safe = safe.clamp(0., len);
        let mut range = (0., f64::from(safe));
        let mut plane = |n: Vec3, point: Vec3| {
            clip(
                &mut range,
                n.as_dvec3().dot(dir.as_dvec3()),
                n.as_dvec3().dot(point.as_dvec3() - pivot.as_dvec3()),
            )
        };
        let xz = |v: Vec2| Vec3::new(v.x, 0., v.y);
        let valid = match self {
            Self::Rect { min, max } => [Vec3::X, Vec3::Z]
                .into_iter()
                .all(|n| plane(n, xz(*max)) && plane(-n, xz(*min))),
            Self::Convex { vertices: v } => v
                .iter()
                .zip(v.iter().cycle().skip(1))
                .all(|(&a, &b)| plane(xz(-(b - a).perp()), xz(a))),
            Self::Obb {
                center,
                half_extents,
                rotation,
            } => [Vec3::X, Vec3::Y, Vec3::Z]
                .into_iter()
                .zip(half_extents.to_array())
                .all(|(axis, h)| {
                    let n = *rotation * axis;
                    plane(n, *center + n * h) && plane(-n, *center - n * h)
                }),
        };
        if valid {
            return (f64::from(desired).clamp(range.0, range.1) as f32, false);
        }
        let distance = |p: Vec3| self.project_eye(p).distance_squared(p);
        (
            if distance(pivot + dir * safe) < distance(pivot) {
                safe
            } else {
                0.
            },
            true,
        )
    }
}

pub(crate) fn constrain(
    center: Vec2,
    limits: Option<(Vec2, Vec2)>,
    pixel_snap: Option<f32>,
) -> Vec2 {
    let (min, max) = limits.unwrap_or((Vec2::splat(f32::MIN), Vec2::splat(f32::MAX)));
    let Some(ppu) = pixel_snap.filter(|&ppu| ppu.is_finite() && ppu > 0.0) else {
        return center.clamp(min, max);
    };
    let ppu = f64::from(ppu);
    let snap = |value: f32, min: f32, max: f32| {
        let first_pixel = (f64::from(min) * ppu).ceil();
        let last_pixel = (f64::from(max) * ppu).floor();
        if first_pixel > last_pixel {
            return value.clamp(min, max);
        }
        let pixel = (f64::from(value) * ppu)
            .round()
            .clamp(first_pixel, last_pixel);
        (pixel / ppu) as f32
    };
    Vec2::new(snap(center.x, min.x, max.x), snap(center.y, min.y, max.y)).clamp(min, max)
}
