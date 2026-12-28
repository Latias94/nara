use glam::DVec2;
use nara_core::Vec2;
use rstar::{AABB, PointDistance, RTree, RTreeObject};

use crate::NavMesh2dAsset;
use crate::orient_2d as orient;
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Projection {
    pub(crate) position: DVec2,
    pub(crate) triangle: u32,
}

#[derive(Debug)]
pub(crate) struct SurfaceIndex(RTree<Triangle>);

impl SurfaceIndex {
    pub(crate) fn new(asset: &NavMesh2dAsset) -> Self {
        Self(RTree::bulk_load(
            (0..asset.triangles().len() as u32)
                .map(|id| Triangle::new(asset, id))
                .collect(),
        ))
    }

    pub(crate) fn project_anchor(
        &self,
        point: DVec2,
        max_distance: f32,
    ) -> Option<(Projection, AnchorFeature)> {
        let triangle = self.nearest(point, max_distance, |_| Some(true))?;
        let (position, feature) = triangle.closest_feature(point);
        Some((
            Projection {
                position,
                triangle: triangle.id,
            },
            feature,
        ))
    }

    fn nearest(
        &self,
        point: DVec2,
        max_distance: f32,
        preference: impl Fn(u32) -> Option<bool>,
    ) -> Option<&Triangle> {
        if !point.is_finite() || max_distance.is_nan() || max_distance < 0.0 {
            return None;
        }
        let mut limit = f64::from(max_distance).powi(2);
        let mut best = None;
        for (triangle, distance) in self
            .0
            .nearest_neighbor_iter_with_distance_2(point.to_array())
        {
            if distance > limit {
                break;
            }
            if let Some(preferred) = preference(triangle.id) {
                let rank = (distance, !preferred, triangle.id);
                if best.as_ref().is_none_or(|(current, _)| rank < *current) {
                    best = Some((rank, triangle));
                    limit = distance;
                }
            }
        }
        best.map(|(_, triangle)| triangle)
    }

    pub(crate) fn containing(&self, point: Vec2, walkable: impl Fn(u32) -> bool) -> Option<u32> {
        if !point.is_finite() {
            return None;
        }
        let point = point.as_dvec2();
        self.0
            .locate_in_envelope_intersecting(AABB::from_point(point.to_array()))
            .filter(|triangle| walkable(triangle.id) && triangle.contains(point))
            .map(|triangle| triangle.id)
            .min()
    }
}

pub(crate) enum AnchorFeature {
    Face,
    Edge(usize),
    Vertex(usize),
}

#[derive(Debug)]
pub(super) struct Triangle {
    id: u32,
    points: [DVec2; 3],
}

impl Triangle {
    pub(super) fn new(asset: &NavMesh2dAsset, id: u32) -> Self {
        Self {
            id,
            points: asset.triangles()[id as usize].map(|index| asset.vertex(index)),
        }
    }

    fn sides(&self) -> [[DVec2; 2]; 3] {
        let [a, b, c] = self.points;
        [[a, b], [b, c], [c, a]]
    }

    fn contains(&self, point: DVec2) -> bool {
        self.sides()
            .into_iter()
            .all(|[a, b]| orient(a, b, point) >= 0.0)
    }

    pub(super) fn closest(&self, point: DVec2) -> DVec2 {
        self.closest_feature(point).0
    }

    fn closest_feature(&self, point: DVec2) -> (DVec2, AnchorFeature) {
        use AnchorFeature::{Edge, Face, Vertex};
        if let Some(vertex) = self.points.iter().position(|&v| v == point) {
            return (point, Vertex(vertex));
        }
        let sides = self.sides();
        let distances = sides.map(|[a, b]| orient(a, b, point));
        if distances.iter().all(|&distance| distance >= 0.0) {
            return (
                point,
                distances
                    .iter()
                    .position(|&distance| distance == 0.0)
                    .map_or(Face, Edge),
            );
        }
        let [ab, bc, ca] = std::array::from_fn(|side| {
            let [a, b] = sides[side];
            let direction = b - a;
            let t = (point - a).dot(direction) / direction.length_squared();
            if t <= 0.0 {
                (a, Vertex(side))
            } else if t >= 1.0 {
                (b, Vertex((side + 1) % 3))
            } else {
                (a + direction * t, Edge(side))
            }
        });
        let closest = |first: (DVec2, AnchorFeature), second: (DVec2, AnchorFeature)| {
            if first.0.distance_squared(point) <= second.0.distance_squared(point) {
                first
            } else {
                second
            }
        };
        closest(closest(ab, bc), ca)
    }
}

impl RTreeObject for Triangle {
    type Envelope = AABB<[f64; 2]>;

    fn envelope(&self) -> Self::Envelope {
        let [a, b, c] = self.points;
        AABB::from_corners(a.min(b).min(c).to_array(), a.max(b).max(c).to_array())
    }
}

impl PointDistance for Triangle {
    fn distance_2(&self, point: &[f64; 2]) -> f64 {
        let point = DVec2::from_array(*point);
        self.closest(point).distance_squared(point)
    }
}
