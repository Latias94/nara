use std::collections::HashSet;
use std::sync::Arc;

use glam::{DVec2, DVec3, Vec3Swizzles};
use nara_core::Vec3;
use rstar::{AABB, RTreeObject};

use super::{
    NavMesh3dQuery, NavQueryFilter, Projection, SurfaceIndex, SurfaceQuery, SurfaceTriangle,
};

/// The first boundary of a connected walkable surface along an XZ segment.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NavRaycastHit3d {
    pub point: Vec3,
    /// Fraction along the segment in XZ, from zero to one.
    pub t: f32,
    /// The walkable triangle at the boundary, indexed as in [`crate::NavMesh3dAsset::triangles`].
    pub triangle: u32,
}

/// Result of tracing between two XZ positions on one connected walkable surface.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NavRaycastOutcome3d {
    /// The start has no usable walkable surface, or the segment is not finite.
    NoSurface,
    /// The trace reached the end's XZ position.
    Clear,
    /// The trace stopped at a walkability boundary before reaching the end.
    Hit(NavRaycastHit3d),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Carve {
    pub(crate) base: DVec3,
    pub(crate) radius: f64,
    pub(crate) height: f64,
}

impl NavMesh3dQuery {
    /// Traces a segment in XZ from the floor nearest `start.y` at the start's XZ position.
    /// A boundary hit carries the surface height there. Use [`Self::raycast_outcome`] to also
    /// distinguish a clear segment from an unavailable start surface.
    #[must_use]
    pub fn raycast(&self, start: Vec3, end: Vec3) -> Option<NavRaycastHit3d> {
        self.raycast_with_filter(start, end, &self.filter)
    }

    #[must_use]
    pub fn raycast_with_filter(
        &self,
        start: Vec3,
        end: Vec3,
        filter: &NavQueryFilter,
    ) -> Option<NavRaycastHit3d> {
        match self.raycast_outcome_with_filter(start, end, filter) {
            NavRaycastOutcome3d::Hit(hit) => Some(hit),
            NavRaycastOutcome3d::Clear | NavRaycastOutcome3d::NoSurface => None,
        }
    }

    /// Traces between XZ positions through shared portals on the floor nearest `start.y`.
    /// The trace uses `end.x` and `end.z`. An off-mesh link does not extend the surface.
    #[must_use]
    pub fn raycast_outcome(&self, start: Vec3, end: Vec3) -> NavRaycastOutcome3d {
        self.raycast_outcome_with_filter(start, end, &self.filter)
    }

    #[must_use]
    pub fn raycast_outcome_with_filter(
        &self,
        start: Vec3,
        end: Vec3,
        filter: &NavQueryFilter,
    ) -> NavRaycastOutcome3d {
        if !start.is_finite() || !end.is_finite() {
            return NavRaycastOutcome3d::NoSurface;
        }
        let Some(surface) = self.surface.as_ref() else {
            return NavRaycastOutcome3d::NoSurface;
        };
        let Some(origin) = surface
            .vertical_projection(start.as_dvec3(), filter)
            .filter(|origin| surface.walkable(origin.triangle, filter))
        else {
            return NavRaycastOutcome3d::NoSurface;
        };
        let (t, hit) = surface.trace(origin, (end.as_dvec3() - self.source_to_local).xz(), filter);
        if t < 1.0 {
            NavRaycastOutcome3d::Hit(NavRaycastHit3d {
                point: surface.asset.local_point(hit.position),
                t: t as f32,
                triangle: hit.triangle,
            })
        } else {
            NavRaycastOutcome3d::Clear
        }
    }

    /// Samples reachable ground within the 3D radius of `center`, using a deterministic seed.
    /// Reachability follows available portals and directed links, including routes that pass
    /// outside the radius. Sampling favors larger intersecting faces and stays on the surface.
    #[must_use]
    pub fn random_reachable_point(&self, center: Vec3, radius: f32, seed: u64) -> Option<Vec3> {
        self.random_reachable_point_with_filter(center, radius, seed, &self.filter)
    }

    #[must_use]
    pub fn random_reachable_point_with_filter(
        &self,
        center: Vec3,
        radius: f32,
        seed: u64,
        filter: &NavQueryFilter,
    ) -> Option<Vec3> {
        let surface = self.surface.as_ref()?;
        let local_center = center.as_dvec3();
        let center = local_center - self.source_to_local;
        let start = surface
            .asset
            .surface_index()
            .project(center, radius, |id| Some(surface.walkable(id, filter)))?;
        if !surface.walkable(start.triangle, filter) {
            return None;
        }
        let radius = f64::from(radius);
        let radius_squared = radius * radius;
        let mut rng = SampleRng(seed);
        let mut sample = start.position;
        let mut anchor = start.position;
        let mut weight_sum = 0.0;
        let mut pending = vec![start.triangle];
        let mut visited = vec![false; surface.areas.len()];
        while let Some(id) = pending.pop() {
            if visited[id as usize] || !surface.walkable(id, filter) {
                continue;
            }
            visited[id as usize] = true;
            let face = surface.triangle(id);
            let closest = face.closest(center);
            if closest.distance_squared(center) < radius_squared {
                let [a, b, c] = face.points;
                let weight = ((b - a).cross(c - a).length() * 0.5)
                    .min(std::f64::consts::PI * radius_squared);
                weight_sum += weight;
                if rng.unit() * weight_sum < weight {
                    anchor = closest;
                    let u = rng.unit().sqrt();
                    let v = rng.unit();
                    sample = a + (b - a) * (u * (1.0 - v)) + (c - a) * (u * v);
                }
            }
            pending.extend(
                surface
                    .asset
                    .portals(id)
                    .iter()
                    .flatten()
                    .map(|edge| (edge / 3) as u32),
            );
            pending.extend(surface.links.links_from(id).filter_map(|key| {
                let (link, _, end) = surface.links.traverse(key);
                filter.area_mask.contains(link.area).then_some(end.triangle)
            }));
        }
        if sample.distance_squared(center) > radius_squared {
            // The triangle and ball are convex. Keep the sample on the segment inside both.
            let budget = (radius - anchor.distance(center)).max(0.0);
            sample = anchor.lerp(sample, rng.unit() * budget / anchor.distance(sample));
        }
        [sample, anchor, start.position]
            .into_iter()
            .map(|point| surface.asset.local_point(point))
            .find(|point| point.as_dvec3().distance_squared(local_center) <= radius_squared)
    }

    pub(crate) fn constrain_step(
        &self,
        start: DVec3,
        end: DVec2,
        filter: &NavQueryFilter,
        current_face: &mut Option<u32>,
    ) -> Option<(DVec3, bool)> {
        let surface = self.surface.as_ref()?;
        // Only an exact, walkable hit can skip projection. On coincident floors an
        // earlier face wins ties, so fall back unless the hinted face has priority.
        let source = start - self.source_to_local;
        let origin = current_face
            .filter(|&id| {
                if id as usize >= surface.areas.len() || !surface.walkable(id, filter) {
                    return false;
                }
                let face = surface.triangle(id);
                // The projection may admit a lower-index neighbor within the
                // published pose's rounding box, even on this side of the seam.
                let margin = horizontal_rounding(start.xz());
                face.sides()
                    .iter()
                    .all(|&(a, e)| e.perp_dot(source.xz() - a) > e.perp().abs().dot(margin))
                    && face.surface_point(source.xz()) == source
                    && surface.asset.surface_index().interior_has_priority(&face)
            })
            .map(|triangle| Projection {
                position: source,
                triangle,
            })
            .or_else(|| surface.vertical_projection(start, filter))?;
        surface.walkable(origin.triangle, filter).then(|| {
            let (fraction, hit) = surface.trace(origin, end - self.source_to_local.xz(), filter);
            *current_face = Some(hit.triangle);
            (hit.position + self.source_to_local, fraction < 1.0)
        })
    }

    pub(crate) fn set_carves(&mut self, carves: Vec<Carve>) -> bool {
        self.update_carves(carves.iter().copied(), &mut Vec::new())
    }

    pub(crate) fn update_carves(
        &mut self,
        carves: impl Iterator<Item = Carve> + Clone,
        carved: &mut Vec<bool>,
    ) -> bool {
        let Some(surface) = self.surface.as_mut() else {
            return false;
        };
        if carves.clone().eq(surface.carves.iter().copied()) {
            return false;
        }
        carved.clear();
        carved.resize(surface.areas.len(), false);
        surface.carves.clear();
        for carve in carves {
            surface.carves.push(carve);
            let center = carve.base;
            let radius = carve.radius;
            let extent = DVec3::new(radius, 0.0, radius);
            let envelope = AABB::from_corners(
                (center - extent).to_array(),
                (center + extent + DVec3::Y * carve.height).to_array(),
            );
            for triangle in surface
                .asset
                .surface_index()
                .0
                .locate_in_envelope_intersecting(envelope)
            {
                let blocked = &mut carved[triangle.index as usize];
                if !*blocked {
                    *blocked = triangle.intersects_carve(carve);
                }
            }
        }
        if surface.carved != *carved {
            std::mem::swap(&mut surface.carved, carved);
            self.carve_revision = Arc::new(());
            true
        } else {
            false
        }
    }
}

impl SurfaceQuery {
    pub(super) fn vertical_projection(
        &self,
        local_point: DVec3,
        filter: &NavQueryFilter,
    ) -> Option<Projection> {
        let source_point = local_point - self.asset.source_to_local();
        self.asset.surface_index().vertical_projection(
            source_point,
            horizontal_rounding(local_point.xz()),
            |id| self.walkable(id, filter),
        )
    }
}

impl SurfaceIndex {
    // Cache a conservative proof once per visited triangle. An earlier face sharing
    // only a boundary cannot tie at a strictly interior point. Ambiguous overlaps
    // (including stacked floors) keep the full nearest-height and face-ID ranking.
    fn interior_has_priority(&self, face: &SurfaceTriangle) -> bool {
        *self.1[face.index as usize].get_or_init(|| {
            self.0
                .locate_in_envelope_intersecting(face.envelope())
                .all(|other| {
                    other.index >= face.index
                        || face
                            .sides()
                            .iter()
                            .any(|&(a, e)| other.xz().iter().all(|&p| e.perp_dot(p - a) <= 0.))
                })
        })
    }

    pub(crate) fn vertical_projection(
        &self,
        point: DVec3,
        tolerance: DVec2,
        walkable: impl Fn(u32) -> bool,
    ) -> Option<Projection> {
        if !point.is_finite() {
            return None;
        }
        let envelope = AABB::from_corners(
            [point.x - tolerance.x, f64::MIN, point.z - tolerance.y],
            [point.x + tolerance.x, f64::MAX, point.z + tolerance.y],
        );
        let mut best = None;
        for face in self.0.locate_in_envelope_intersecting(envelope) {
            let Some(surface) = face.vertical_point(point.xz(), tolerance) else {
                continue;
            };
            let rank = (
                surface.distance_squared(point),
                !walkable(face.index),
                face.index,
            );
            if best.as_ref().is_none_or(|(current, _)| rank < *current) {
                best = Some((
                    rank,
                    Projection {
                        position: surface,
                        triangle: face.index,
                    },
                ));
            }
        }
        best.map(|(_, projection)| projection)
    }
}

impl SurfaceQuery {
    fn trace(&self, start: Projection, end: DVec2, filter: &NavQueryFilter) -> (f64, Projection) {
        let origin = start.position.xz();
        let tolerance = 64.0 * f64::EPSILON * origin.abs().max(end.abs()).max_element().max(1.0);
        let mut furthest = (0.0, start);
        let face = self.triangle(start.triangle);
        if face
            .sides()
            .into_iter()
            .all(|(a, edge)| signed_distance(a, edge, end) >= -tolerance)
        {
            return (
                1.,
                Projection {
                    position: face.surface_point(origin.lerp(end, 1.)),
                    triangle: start.triangle,
                },
            );
        }
        let mut pending = vec![(0.0, start.triangle)];
        let mut visited = HashSet::new();
        while let Some((entry, id)) = pending.pop() {
            if !visited.insert(id) {
                continue;
            }
            let face = self.triangle(id);
            let sides = face.sides();
            let entry_point = origin.lerp(end, entry);
            let mut exit = 1.0_f64;
            for (a, edge) in sides {
                let beyond = signed_distance(a, edge, end);
                if beyond < -tolerance {
                    let inside = signed_distance(a, edge, entry_point).max(0.0);
                    exit = exit.min(entry + (1.0 - entry) * inside / (inside - beyond));
                }
            }
            let xz = origin.lerp(end, exit);
            if exit > furthest.0 || (exit == furthest.0 && id < furthest.1.triangle) {
                furthest = (
                    exit,
                    Projection {
                        position: face.surface_point(xz),
                        triangle: id,
                    },
                );
            }
            if exit == 1.0 {
                break;
            }
            // A vertex can touch several triangles at the same fraction. Follow the open
            // portals around it, including faces of zero span, before deciding it is a wall.
            for ((a, edge), portal) in sides.into_iter().zip(self.asset.portals(id)).rev() {
                let Some(other) = portal.map(|edge| (edge / 3) as u32) else {
                    continue;
                };
                if signed_distance(a, edge, xz).abs() <= tolerance && self.walkable(other, filter) {
                    pending.push((exit, other));
                }
            }
        }
        furthest
    }
}

impl SurfaceTriangle {
    pub(crate) fn height_rounding(&self, rounding: DVec3) -> f64 {
        let [a, b, c] = self.points;
        let normal = (b - a).cross(c - a);
        normal.xz().abs().dot(rounding.xz()) / normal.y.abs() + rounding.y
    }

    pub(crate) fn vertical_point(&self, xz: DVec2, tolerance: DVec2) -> Option<DVec3> {
        if self
            .sides()
            .into_iter()
            .any(|(start, edge)| edge.perp_dot(xz - start) < -edge.perp().abs().dot(tolerance))
        {
            return None;
        }
        let surface = self.surface_point(xz);
        ((surface.xz() - xz).abs().cmple(tolerance).all()).then_some(surface)
    }

    pub(crate) fn sides(&self) -> [(DVec2, DVec2); 3] {
        let [a, b, c] = self.xz();
        [(a, b - a), (b, c - b), (c, a - c)]
    }

    pub(crate) fn surface_point(&self, xz: DVec2) -> DVec3 {
        let [a, b, c] = self.points;
        let [ab, ac] = [(b - a).xz(), (c - a).xz()];
        let offset = xz - a.xz();
        let area = ab.perp_dot(ac);
        let u = offset.perp_dot(ac) / area;
        let v = ab.perp_dot(offset) / area;
        let height = a.y + (b.y - a.y) * u + (c.y - a.y) * v;
        let point = DVec3::new(xz.x, height, xz.y);
        if u >= 0.0 && v >= 0.0 && u + v <= 1.0 {
            point
        } else {
            self.closest(point)
        }
    }

    fn intersects_carve(&self, carve: Carve) -> bool {
        let base = carve.base;
        let top = base.y + carve.height;
        let radius_squared = carve.radius.powi(2);
        if self
            .points
            .iter()
            .all(|point| (base.y..=top).contains(&point.y))
        {
            return intersects_circle(&self.points, base.xz(), radius_squared);
        }
        let bottom = clip_height(&self.points, base.y, true);
        let clipped = clip_height(&bottom, top, false);
        intersects_circle(&clipped, base.xz(), radius_squared)
    }
}

pub(crate) fn horizontal_rounding(point: DVec2) -> DVec2 {
    DVec2::from_array(point.to_array().map(|coordinate| {
        let rounded = coordinate.abs() as f32;
        let next = rounded.next_up();
        let spacing = if next.is_finite() {
            next - rounded
        } else {
            rounded - rounded.next_down()
        };
        f64::from(spacing) * 0.5 + 64.0 * f64::EPSILON * coordinate.abs().max(1.0)
    }))
}

pub(crate) fn signed_distance(start: DVec2, edge: DVec2, point: DVec2) -> f64 {
    edge.perp_dot(point - start) / edge.length()
}

fn clip_height(polygon: &[DVec3], height: f64, above: bool) -> Vec<DVec3> {
    let mut result = Vec::new();
    for (&a, &b) in polygon.iter().zip(polygon.iter().cycle().skip(1)) {
        let inside_a = if above { a.y >= height } else { a.y <= height };
        let inside_b = if above { b.y >= height } else { b.y <= height };
        if inside_a {
            result.push(a);
        }
        if inside_a != inside_b {
            result.push(a.lerp(b, (height - a.y) / (b.y - a.y)));
        }
    }
    result
}

fn intersects_circle(polygon: &[DVec3], center: DVec2, radius_squared: f64) -> bool {
    let Some(first) = polygon.first() else {
        return false;
    };
    let mut inside = true;
    let mut area = 0.0;
    for (&a, &b) in polygon.iter().zip(polygon.iter().cycle().skip(1)) {
        let (a, b) = (a.xz(), b.xz());
        let edge = b - a;
        let offset = center - a;
        let length_squared = edge.length_squared();
        let t = if length_squared == 0.0 {
            0.0
        } else {
            (offset.dot(edge) / length_squared).clamp(0.0, 1.0)
        };
        if offset.distance_squared(edge * t) <= radius_squared {
            return true;
        }
        area += (a - first.xz()).perp_dot(b - first.xz());
        inside &= edge.perp_dot(offset) >= 0.0;
    }
    inside && area > 0.0
}

struct SampleRng(u64);

impl SampleRng {
    fn unit(&mut self) -> f64 {
        // SplitMix64. Use 53 bits so conversion never rounds up to one.
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut bits = self.0;
        bits = (bits ^ (bits >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        bits = (bits ^ (bits >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((bits ^ (bits >> 31)) >> 11) as f64 * (1.0 / (1_u64 << 53) as f64)
    }
}
