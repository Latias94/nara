use rstar::{AABB, PointDistance, RTree, RTreeObject};

use super::{DVec3, NavMesh3dAsset};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Projection {
    pub(crate) position: DVec3,
    pub(crate) triangle: u32,
}

#[derive(Debug)]
pub(crate) struct SurfaceIndex(RTree<SurfaceTriangle>);

impl SurfaceIndex {
    pub(crate) fn new(asset: &NavMesh3dAsset) -> Self {
        Self(RTree::bulk_load(
            (0..asset.triangles().len() as u32)
                .map(|index| SurfaceTriangle::new(asset, index))
                .collect(),
        ))
    }

    // A preference returns None to skip a face, or a rank for equal-distance projections.
    pub(crate) fn project(
        &self,
        point: DVec3,
        max_distance: f32,
        preference: impl Fn(u32) -> Option<bool>,
    ) -> Option<Projection> {
        if !point.is_finite() || !max_distance.is_finite() || max_distance < 0.0 {
            return None;
        }
        let mut limit = f64::from(max_distance).powi(2);
        let mut best = None;
        for (surface, distance) in self
            .0
            .nearest_neighbor_iter_with_distance_2(point.to_array())
        {
            if distance > limit {
                break;
            }
            if let Some(preferred) = preference(surface.index) {
                let rank = (distance, !preferred, surface.index);
                if best.as_ref().is_none_or(|(current, _)| rank < *current) {
                    best = Some((rank, surface));
                    limit = distance;
                }
            }
        }
        best.map(|(_, surface)| Projection {
            position: surface.closest(point),
            triangle: surface.index,
        })
    }
}

#[derive(Debug)]
struct SurfaceTriangle {
    index: u32,
    points: [DVec3; 3],
}

impl SurfaceTriangle {
    fn new(asset: &NavMesh3dAsset, index: u32) -> Self {
        Self {
            index,
            points: asset.triangles()[index as usize]
                .map(|vertex| asset.source_vertices()[vertex as usize]),
        }
    }

    fn closest(&self, point: DVec3) -> DVec3 {
        let [a, b, c] = self.points;
        let ab = b - a;
        let ac = c - a;
        let normal = ab.cross(ac);
        let denominator = normal.length_squared();
        let offset = point - a;
        let u = offset.cross(ac).dot(normal) / denominator;
        let v = ab.cross(offset).dot(normal) / denominator;
        if u >= 0.0 && v >= 0.0 && u + v <= 1.0 {
            return point - normal * (offset.dot(normal) / denominator);
        }
        let on_edge = |first: DVec3, second: DVec3| {
            let direction = second - first;
            first
                + direction
                    * ((point - first).dot(direction) / direction.length_squared()).clamp(0.0, 1.0)
        };
        let [ab, bc, ca] = [on_edge(a, b), on_edge(b, c), on_edge(c, a)];
        let closest = |left: DVec3, right: DVec3| {
            if left.distance_squared(point) <= right.distance_squared(point) {
                left
            } else {
                right
            }
        };
        closest(closest(ab, bc), ca)
    }
}

impl RTreeObject for SurfaceTriangle {
    type Envelope = AABB<[f64; 3]>;

    fn envelope(&self) -> Self::Envelope {
        let [a, b, c] = self.points;
        AABB::from_corners(a.min(b).min(c).to_array(), a.max(b).max(c).to_array())
    }
}

impl PointDistance for SurfaceTriangle {
    fn distance_2(&self, point: &[f64; 3]) -> f64 {
        let point = DVec3::from_array(*point);
        self.closest(point).distance_squared(point)
    }
}
