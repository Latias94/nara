use std::sync::Arc;

use super::*;
use crate::{RigDiagnostics, RigIssue};
use nara_core::Affine2;
use nara_ecs::{Entity, Res, ResMut, SystemParam};
use nara_scene::{SpatialRoots, WorldOriginOffset3d};

#[derive(SystemParam)]
pub(crate) struct Constraints<'w, 's> {
    cache: nara_ecs::Local<'s, nara_ecs::bevy_ecs::entity::EntityHashMap<ConfinerCache>>,
    pub(crate) roots: SpatialRoots<'w, 's>,
    origin: Res<'w, WorldOriginOffset3d>,
    pub diagnostics: ResMut<'w, RigDiagnostics>,
}
impl Constraints<'_, '_> {
    pub fn prune(&mut self, live: impl Fn(Entity) -> bool) {
        self.cache.retain(|&e, _| live(e));
    }
    #[cfg(test)]
    pub(crate) fn cache_len(&self) -> usize {
        self.cache.len()
    }
    fn resolve(
        &mut self,
        e: Entity,
        c: Option<&CameraConfiner>,
        is_3d: bool,
    ) -> Option<&mut Arc<PreparedBounds>> {
        let Some(c) = c else {
            self.cache.remove(&e);
            return None;
        };
        let offset = if self.roots.is_exempt(e) {
            WorldOriginOffset3d::default()
        } else {
            *self.origin
        };
        let cache = self.cache.entry(e).or_default();
        // Content equality also catches in-place edits and same-tick replacements.
        if cache.bounds.as_ref() != Some(&c.bounds)
            || cache.origin != offset.accumulated_offset
            || cache.is_3d != is_3d
        {
            cache.bounds = Some(c.bounds.clone());
            cache.origin = offset.accumulated_offset;
            cache.is_3d = is_3d;
            cache.prepared = if c.is_valid() {
                if is_3d {
                    let local = |v: Vec3| offset.world_f64_to_local(v.to_array().map(f64::from));
                    let local2 = |p: Vec2| {
                        let v = local(Vec3::new(p.x, 0., p.y));
                        Vec2::new(v.x, v.z)
                    };
                    Some(Arc::new(PreparedBounds::new(match &c.bounds {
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
                    })))
                } else {
                    let point = |p: Vec2| {
                        offset
                            .world_f64_to_local(p.extend(0.).to_array().map(f64::from))
                            .truncate()
                    };
                    match &c.bounds {
                        CameraBounds::Rect { min, max } => {
                            Some(Arc::new(PreparedBounds::new(CameraBounds::Rect {
                                min: point(*min),
                                max: point(*max),
                            })))
                        }
                        CameraBounds::Convex { vertices } => {
                            Some(Arc::new(PreparedBounds::new(CameraBounds::Convex {
                                vertices: vertices.iter().copied().map(point).collect(),
                            })))
                        }
                        CameraBounds::Obb { .. } => None,
                    }
                }
            } else {
                None
            };
        }
        if cache.prepared.is_none() {
            self.diagnostics.report(e, RigIssue::InvalidBounds);
        }
        cache.prepared.as_mut()
    }
    pub fn flat(
        &mut self,
        e: Entity,
        c: Option<nara_ecs::Ref<'_, CameraConfiner>>,
    ) -> Option<&mut PreparedBounds> {
        self.resolve(e, c.as_deref(), false).map(Arc::make_mut)
    }
    pub fn local(&mut self, e: Entity, c: Option<&CameraConfiner>) -> Option<Arc<PreparedBounds>> {
        self.resolve(e, c, true).map(|bounds| Arc::clone(bounds))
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

#[derive(Default)]
struct ConfinerCache {
    bounds: Option<CameraBounds>,
    origin: [f64; 3],
    is_3d: bool,
    prepared: Option<Arc<PreparedBounds>>,
}
#[derive(Clone, Copy, Default)]
struct Plane {
    normal: [f64; 2],
    limit: f64,
}
impl Plane {
    fn support(self, axes: [Vec2; 2]) -> [f64; 2] {
        axes.map(|axis| {
            (self.normal[0] * f64::from(axis.x) + self.normal[1] * f64::from(axis.y)).abs()
        })
    }
}
#[cfg(test)]
thread_local! {
    static HULL_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
#[cfg(test)]
pub(crate) fn take_hull_builds() -> usize {
    HULL_BUILDS.with(|count| count.replace(0))
}
#[derive(Clone)]
struct Hull {
    planes: [Plane; 64],
    len: usize,
    basis: Option<[Vec2; 2]>,
    support: [[f64; 2]; 64],
    zoom: Option<(Vec2, f32, f32, f32)>,
    #[cfg(test)]
    searches: usize,
    valid: bool,
}
impl Hull {
    fn new(v: &[Vec2]) -> Self {
        #[cfg(test)]
        HULL_BUILDS.with(|count| count.set(count.get() + 1));
        let mut hull = Self {
            planes: [Plane::default(); 64],
            len: v.len(),
            basis: None,
            support: [[0.; 2]; 64],
            zoom: None,
            #[cfg(test)]
            searches: 0,
            valid: (3..=64).contains(&v.len()),
        };
        for (plane, (&a, &b)) in hull
            .planes
            .iter_mut()
            .zip(v.iter().zip(v.iter().cycle().skip(1)))
        {
            let Some(n) = (-(b.as_dvec2() - a.as_dvec2()).perp()).try_normalize() else {
                hull.valid = false;
                break;
            };
            plane.normal = n.to_array();
            plane.limit = n.dot(a.as_dvec2());
        }
        hull
    }
    fn prepare(&mut self, basis: Affine2) {
        let axes = [basis.matrix2.x_axis, basis.matrix2.y_axis];
        if self.basis == Some(axes) {
            return;
        }
        self.basis = Some(axes);
        self.zoom = None;
        for (support, plane) in self.support.iter_mut().zip(&self.planes[..self.len]) {
            *support = plane.support(axes);
        }
    }
    fn solve(
        &self,
        center: Vec2,
        half: Vec2,
        snap: Option<f32>,
        feasibility: bool,
    ) -> Option<Vec2> {
        self.solve_with_basis(center, half, snap, feasibility, None)
    }

    fn solve_with_basis(
        &self,
        center: Vec2,
        half: Vec2,
        snap: Option<f32>,
        feasibility: bool,
        basis: Option<Affine2>,
    ) -> Option<Vec2> {
        if !self.valid {
            return None;
        }
        let mut scratch = [(Vec2::ZERO.as_dvec2(), 0.); 64];
        let planes = &mut scratch[..self.len];
        for ((pair, p), &cached) in planes.iter_mut().zip(&self.planes).zip(&self.support) {
            let [x, y] = p.normal;
            let mut n = Vec2::ZERO.as_dvec2();
            n.x = x;
            n.y = y;
            let [x, y] = basis.map_or(cached, |basis| {
                p.support([basis.matrix2.x_axis, basis.matrix2.y_axis])
            });
            let support = x * f64::from(half.x) + y * f64::from(half.y);
            *pair = (n, p.limit - support);
        }
        if feasibility {
            // Incremental half-space feasibility. Only violated constraints need a line clip.
            let mut q = Vec2::ZERO.as_dvec2();
            for (i, &(n, c)) in planes.iter().enumerate() {
                if n.dot(q) <= c {
                    continue;
                }
                let start = n * c;
                let dir = n.perp();
                let mut range = (f64::NEG_INFINITY, f64::INFINITY);
                for &(other, d) in &planes[..i] {
                    if !clip(&mut range, other.dot(dir), d - other.dot(start)) {
                        return None;
                    }
                }
                q = start + dir * 0f64.clamp(range.0, range.1);
            }
            return Some(q.as_vec2());
        }
        let inside = |p| planes.iter().all(|&(n, c)| n.dot(p) <= c);
        let p = center.as_dvec2();
        let mut nearest = inside(p).then_some(p);
        let mut distance = if nearest.is_some() { 0. } else { f64::INFINITY };
        // Source order resolves ties when the feasible set collapses to a segment.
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
}

#[derive(Clone)]
pub(crate) struct PreparedBounds {
    pub bounds: CameraBounds,
    hull: Option<Box<Hull>>,
}
impl PreparedBounds {
    pub fn new(bounds: CameraBounds) -> Self {
        let hull = match &bounds {
            CameraBounds::Convex { vertices } => Some(Box::new(Hull::new(vertices))),
            _ => None,
        };
        Self { bounds, hull }
    }
    pub fn project_eye(&self, eye: Vec3) -> Vec3 {
        match &self.bounds {
            CameraBounds::Convex { vertices } => {
                let xz = Vec2::new(eye.x, eye.z);
                let point = self
                    .hull
                    .as_deref()
                    .and_then(|hull| hull.solve(xz, Vec2::ZERO, None, false))
                    .unwrap_or_else(|| centroid(vertices));
                Vec3::new(point.x, eye.y, point.y)
            }
            other => other.project_eye(eye),
        }
    }
    pub fn arm(&self, pivot: Vec3, offset: Vec3, safe: f32, desired: f32) -> (f32, bool) {
        arm_with(&self.bounds, pivot, offset, safe, desired, |p| {
            self.project_eye(p)
        })
    }
    pub fn minimum_zoom(&mut self, basis: Affine2, half: Vec2, min: f32, max: f32) -> f32 {
        let Some(hull) = self.hull.as_mut() else {
            return min;
        };
        hull.prepare(basis);
        if let Some((v, a, b, z)) = hull.zoom
            && (v, a, b) == (half, min, max)
        {
            return z;
        }
        #[cfg(test)]
        {
            hull.searches += 1;
        }
        let (mut lo, mut hi) = (min.to_bits(), max.to_bits());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if hull
                .solve(Vec2::ZERO, half / f32::from_bits(mid), None, true)
                .is_some()
            {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        let zoom = f32::from_bits(lo);
        hull.zoom = Some((half, min, max, zoom));
        zoom
    }
}
fn polygon(
    v: &[Vec2],
    center: Vec2,
    basis: Affine2,
    half: Vec2,
    snap: Option<f32>,
) -> Option<Vec2> {
    let mut hull = Hull::new(v);
    hull.prepare(basis);
    hull.solve(center, half, snap, false)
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
#[cfg(test)]
pub(crate) fn flat_pose(
    bounds: Option<&CameraBounds>,
    base: Affine2,
    half: Vec2,
    shake: Affine2,
    snap: Option<f32>,
) -> (Affine2, bool) {
    project_flat(
        bounds.cloned().map(PreparedBounds::new).as_mut(),
        base,
        half,
        shake,
        snap,
    )
}
pub(crate) fn project_flat(
    bounds: Option<&mut PreparedBounds>,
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
    let (bounds, hull) = bounds.map_or((None, None), |b| (Some(&b.bounds), b.hull.as_deref_mut()));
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
        Some(CameraBounds::Convex { vertices }) => {
            let hull = hull.unwrap();
            hull.prepare(base);
            let projected = if display.matrix2 != base.matrix2 {
                hull.solve_with_basis(center, half, snap, false, Some(display))
            } else {
                None
            };
            projected
                .or_else(|| {
                    display.matrix2 = base.matrix2;
                    hull.solve(center, half, snap, false)
                })
                .unwrap_or_else(|| {
                    small = true;
                    centroid(vertices)
                })
        }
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
                // The relative coordinate can exceed f32 even when both endpoints
                // and the constrained eye are representable.
                let center = center.as_dvec3();
                let rotation = rotation.as_dquat().normalize();
                let half = half_extents.as_dvec3();
                let q = rotation.conjugate() * (eye.as_dvec3() - center);
                return (center + rotation * q.clamp(-half, half)).as_vec3();
            }
        };
        Vec3::new(point.x, eye.y, point.y)
    }
    /// Intersect the sweep-safe prefix of the ray with the permitted eye interval.
    #[cfg(test)]
    pub(crate) fn arm(&self, pivot: Vec3, offset: Vec3, safe: f32, desired: f32) -> (f32, bool) {
        arm_with(self, pivot, offset, safe, desired, |p| self.project_eye(p))
    }
}

fn arm_with(
    bounds: &CameraBounds,
    pivot: Vec3,
    offset: Vec3,
    safe: f32,
    desired: f32,
    project_eye: impl Fn(Vec3) -> Vec3,
) -> (f32, bool) {
    let (len, dir) = crate::controls::arm_length_and_direction(offset);
    let safe = safe.clamp(0., len);
    let mut range = (0., f64::from(safe));
    let mut plane = |n: Vec3, point: Vec3, extent: f64| {
        clip(
            &mut range,
            n.as_dvec3().dot(dir.as_dvec3()),
            n.as_dvec3().dot(point.as_dvec3() - pivot.as_dvec3()) + extent,
        )
    };
    let xz = |v: Vec2| Vec3::new(v.x, 0., v.y);
    let valid = match bounds {
        CameraBounds::Rect { min, max } => [Vec3::X, Vec3::Z]
            .into_iter()
            .all(|n| plane(n, xz(*max), 0.) && plane(-n, xz(*min), 0.)),
        CameraBounds::Convex { vertices: v } => {
            let pivot = pivot.as_dvec3();
            let dir = dir.as_dvec3();
            v.iter().zip(v.iter().cycle().skip(1)).all(|(&a, &b)| {
                // Widen before subtraction, just as in hull preparation.
                let a = xz(a).as_dvec3();
                let edge = xz(b).as_dvec3() - a;
                let normal = Vec3::Y.as_dvec3().cross(edge);
                clip(&mut range, normal.dot(dir), normal.dot(a - pivot))
            })
        }
        CameraBounds::Obb {
            center,
            half_extents,
            rotation,
        } => [Vec3::X, Vec3::Y, Vec3::Z]
            .into_iter()
            .zip(half_extents.to_array())
            .all(|(axis, h)| {
                let n = *rotation * axis;
                plane(n, *center, f64::from(h)) && plane(-n, *center, f64::from(h))
            }),
    };
    if valid {
        return (f64::from(desired).clamp(range.0, range.1) as f32, false);
    }
    let distance = |p: Vec3| project_eye(p).as_dvec3().distance_squared(p.as_dvec3());
    (
        if distance(pivot + dir * safe) < distance(pivot) {
            safe
        } else {
            0.
        },
        true,
    )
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

#[test]
fn cached_full_hull_matches_projection_search() {
    let vertices: Vec<_> = (0..64)
        .map(|i| Vec2::from_angle(i as f32 * std::f32::consts::TAU / 64.) * 5.)
        .collect();
    let mut b = PreparedBounds::new(CameraBounds::Convex { vertices });
    let half = Vec2::new(5., 4.);
    let basis = Affine2::from_angle(0.31);
    let z = b.minimum_zoom(basis, half, 0.1, 10.);
    let cached = b.hull.as_ref().unwrap().zoom;
    assert_eq!(z, b.minimum_zoom(basis, half, 0.1, 10.));
    assert_eq!(cached, b.hull.as_ref().unwrap().zoom);
    assert_eq!(b.hull.as_ref().unwrap().searches, 1);
    for (zoom, small) in [(z, false), (z.next_down(), true)] {
        assert_eq!(
            flat_pose(Some(&b.bounds), basis, half / zoom, Affine2::IDENTITY, None).1,
            small
        );
    }
}

#[test]
fn wide_finite_bounds_do_not_overflow_before_clipping() {
    let bounds = CameraBounds::Convex {
        vertices: vec![
            Vec2::new(-f32::MAX, -1.),
            Vec2::new(f32::MAX, -1.),
            Vec2::new(f32::MAX, 1.),
            Vec2::new(-f32::MAX, 1.),
        ],
    };
    assert_eq!(bounds.arm(Vec3::ZERO, Vec3::Z * 4., 4., 4.), (1., false));
    let center = Vec3::X * f32::MAX;
    let bounds = CameraBounds::Obb {
        center,
        half_extents: Vec3::ONE,
        rotation: nara_core::Quat::IDENTITY,
    };
    assert_eq!(bounds.project_eye(-center), center);
    // Adding the half extent to the center in f32 would collapse both planes.
    assert_eq!(bounds.arm(center, Vec3::X * 4., 4., 4.), (1., false));
    let point = CameraBounds::Rect {
        min: Vec2::ZERO,
        max: Vec2::ZERO,
    };
    assert_eq!(point.arm(Vec3::ZERO, Vec3::ZERO, 0., 0.), (0., false));
}

#[test]
fn cached_3d_convex_confiner_builds_hull_once_invalidates_and_prunes() {
    use nara_ecs::{Query, World, bevy_ecs::system::SystemState};

    let make_ring = |radius: f32| -> Vec<Vec2> {
        (0..64)
            .map(|i| Vec2::from_angle(i as f32 * std::f32::consts::TAU / 64.0) * radius)
            .collect()
    };

    let mut world = World::new();
    world.init_resource::<WorldOriginOffset3d>();
    world.init_resource::<RigDiagnostics>();
    let entity = world
        .spawn(CameraConfiner {
            bounds: CameraBounds::Convex {
                vertices: make_ring(10.0),
            },
        })
        .id();

    let mut state = SystemState::<(Constraints, Query<&CameraConfiner>)>::new(&mut world);
    HULL_BUILDS.with(|c| c.set(0));

    let test_eyes = [
        Vec3::new(0.0, 2.0, 0.0),
        Vec3::new(25.0, 3.5, -17.0),
        Vec3::new(-12.0, -1.0, 14.0),
    ];
    let mut cached_results = Vec::new();
    {
        let (mut constraints, confiners) = state.get_mut(&mut world).unwrap();
        let confiner = confiners.get(entity).ok();
        for _ in 0..100 {
            let bounds = constraints.local(entity, confiner).unwrap();
            for &eye in &test_eyes {
                let projected = bounds.project_eye(eye);
                let arm_ok = bounds.arm(Vec3::ZERO, Vec3::new(20.0, 0.0, 5.0), 20.0, 18.0);
                let arm_conflict = bounds.arm(
                    Vec3::new(30.0, 0.0, 0.0),
                    Vec3::new(10.0, 0.0, 0.0),
                    10.0,
                    8.0,
                );
                if cached_results.len() < test_eyes.len() {
                    cached_results.push((projected, arm_ok, arm_conflict));
                }
            }
        }
        assert_eq!(HULL_BUILDS.with(|c| c.get()), 1);
    }

    // Compare bit-exact parity against uncached CameraBounds.
    let uncached = world.get::<CameraConfiner>(entity).unwrap().bounds.clone();
    for (&eye, &(projected, arm_ok, arm_conflict)) in test_eyes.iter().zip(&cached_results) {
        let want_eye = uncached.project_eye(eye);
        assert_eq!(
            projected.to_array().map(f32::to_bits),
            want_eye.to_array().map(f32::to_bits)
        );
        let want_ok = uncached.arm(Vec3::ZERO, Vec3::new(20.0, 0.0, 5.0), 20.0, 18.0);
        assert_eq!(
            (arm_ok.0.to_bits(), arm_ok.1),
            (want_ok.0.to_bits(), want_ok.1)
        );
        let want_conflict = uncached.arm(
            Vec3::new(30.0, 0.0, 0.0),
            Vec3::new(10.0, 0.0, 0.0),
            10.0,
            8.0,
        );
        assert_eq!(
            (arm_conflict.0.to_bits(), arm_conflict.1),
            (want_conflict.0.to_bits(), want_conflict.1)
        );
    }

    // Reset counter after uncached reference calls, then mutate a vertex -> rebuilds once.
    HULL_BUILDS.with(|c| c.set(0));
    world.get_mut::<CameraConfiner>(entity).unwrap().bounds = CameraBounds::Convex {
        vertices: make_ring(6.0),
    };
    {
        let (mut constraints, confiners) = state.get_mut(&mut world).unwrap();
        let confiner = confiners.get(entity).ok();
        let bounds = constraints.local(entity, confiner).unwrap();
        let projected = bounds.project_eye(Vec3::new(20.0, 1.0, 0.0));
        assert!((projected.x - 6.0).abs() < 1e-4, "{projected:?}");
        assert_eq!(HULL_BUILDS.with(|c| c.get()), 1);
        // Repeat stays cached.
        let _ = constraints.local(entity, confiner).unwrap();
        assert_eq!(HULL_BUILDS.with(|c| c.get()), 1);
    }

    // Change WorldOriginOffset3d -> rebuilds once and shifts local coordinates.
    world
        .resource_mut::<WorldOriginOffset3d>()
        .accumulated_offset = [100.0, 0.0, -50.0];
    {
        let (mut constraints, confiners) = state.get_mut(&mut world).unwrap();
        let confiner = confiners.get(entity).ok();
        let bounds = constraints.local(entity, confiner).unwrap();
        assert_eq!(HULL_BUILDS.with(|c| c.get()), 2);
        let projected = bounds.project_eye(Vec3::new(0.0, 0.0, 0.0));
        let expected_center = Vec3::new(-100.0, 0.0, 50.0);
        assert!(
            (projected - expected_center).length() <= 6.001,
            "shifted confiner must pull eye toward shifted ring: {projected:?}"
        );
    }

    // Despawn entity and prune -> cache clears cleanly.
    world.despawn(entity);
    {
        let (mut constraints, confiners) = state.get_mut(&mut world).unwrap();
        assert_eq!(constraints.cache.len(), 1);
        constraints.prune(|e| confiners.contains(e));
        assert!(constraints.cache.is_empty());
    }
}
