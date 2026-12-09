use std::collections::BTreeMap;

use nara_core::{Aabb3d, Vec3};

use super::GeometryOptimizationError;

const EPSILON: f32 = 1e-5;

/// A closed, outward-wound convex triangle mesh in local mesh space.
#[derive(Debug, Clone, PartialEq)]
pub struct ConvexHull3d {
    pub vertices: Vec<Vec3>,
    pub indices: Vec<u32>,
    pub bounds: Aabb3d,
    pub volume: f32,
}

impl ConvexHull3d {
    pub(super) fn new(
        vertices: Vec<Vec3>,
        indices: Vec<u32>,
    ) -> Result<Self, GeometryOptimizationError> {
        let bounds = point_bounds(&vertices).ok_or(GeometryOptimizationError::InvalidHull)?;
        let volume =
            convex_volume(&vertices, &indices).ok_or(GeometryOptimizationError::InvalidHull)?;
        Ok(Self {
            vertices,
            indices,
            bounds,
            volume,
        })
    }

    /// Checks that the triangles form a closed convex hull with outward winding.
    #[must_use]
    pub fn is_convex(&self) -> bool {
        convex_volume(&self.vertices, &self.indices).is_some()
    }
}

pub(super) struct Hull {
    pub(super) vertices: Vec<Vec3>,
    pub(super) indices: Vec<u32>,
    pub(super) volume: f32,
    center: Vec3,
}

impl Hull {
    pub(super) fn build(points: &[Vec3], limit: usize) -> Option<Self> {
        let seed = tetrahedron(points)?;
        let [a, b, c, d] = seed;
        let center = seed.map(|i| points[i]).into_iter().sum::<Vec3>() * 0.25;
        let mut faces: Vec<_> = [[a, b, c], [a, d, b], [a, c, d], [b, d, c]]
            .into_iter()
            .map(|face| Face::new(face, points, center))
            .collect();
        for index in 0..points.len() {
            if !seed.contains(&index) {
                assign_point(index, points, &mut faces);
            }
        }
        for _ in 4..limit {
            let Some(point) = faces
                .iter()
                .filter_map(|face| face.farthest)
                .max_by(|a, b| a.0.total_cmp(&b.0).then_with(|| b.1.cmp(&a.1)))
                .map(|(_, point)| point)
            else {
                break;
            };
            let mut horizon = BTreeMap::new();
            let mut orphans = Vec::new();
            faces.retain_mut(|face| {
                if face.distance(points[point]) <= EPSILON {
                    return true;
                }
                let [a, b, c] = face.indices;
                for (start, end) in [(a, b), (b, c), (c, a)] {
                    let key = (start.min(end), start.max(end));
                    match horizon.entry(key) {
                        std::collections::btree_map::Entry::Occupied(entry) => {
                            entry.remove();
                        }
                        std::collections::btree_map::Entry::Vacant(entry) => {
                            entry.insert((start, end));
                        }
                    }
                }
                orphans.append(&mut face.outside);
                false
            });
            let start = faces.len();
            faces.extend(
                horizon
                    .into_values()
                    .map(|(a, b)| Face::new([a, b, point], points, center)),
            );
            for index in orphans.into_iter().filter(|&i| i != point) {
                assign_point(index, points, &mut faces[start..]);
            }
        }
        let mut remap = vec![u32::MAX; points.len()];
        let mut vertices = Vec::new();
        let mut indices = Vec::with_capacity(faces.len() * 3);
        let mut volume = 0.0;
        for face in faces {
            let [a, b, c] = face.indices.map(|i| points[i] - center);
            volume += a.dot(b.cross(c)) / 6.0;
            for index in face.indices {
                if remap[index] == u32::MAX {
                    remap[index] = vertices.len() as u32;
                    vertices.push(points[index]);
                }
                indices.push(remap[index]);
            }
        }
        Some(Self {
            vertices,
            indices,
            volume,
            center,
        })
    }

    pub(super) fn limit_vertices(self, limit: usize) -> Self {
        if self.vertices.len() <= limit {
            return self;
        }
        let corners = box_corners(&self.vertices);
        let box_volume = (corners[7] - corners[0]).element_product();
        if let Some(mut reduced) = Self::build(&self.vertices, limit) {
            // Uniformly expand the reduced hull about its interior point. Each original
            // point must pass every supporting plane so the collider remains conservative.
            let scale = reduced
                .indices
                .as_chunks::<3>()
                .0
                .iter()
                .map(|face| {
                    let [a, b, c] = face.map(|i| reduced.vertices[i as usize]);
                    let normal = (b - a).cross(c - a);
                    let radius = normal.dot(a - reduced.center);
                    self.vertices
                        .iter()
                        .map(|&vertex| normal.dot(vertex - reduced.center) / radius)
                        .fold(1.0, f32::max)
                })
                .fold(1.0, f32::max)
                * 1.000_001;
            reduced.volume *= scale.powi(3);
            if reduced.volume < box_volume {
                for vertex in &mut reduced.vertices {
                    *vertex = reduced.center + (*vertex - reduced.center) * scale;
                }
                return reduced;
            }
        }
        // Eight corners bound the part even at the smallest supported vertex budget.
        Self {
            vertices: corners.to_vec(),
            indices: vec![
                0, 3, 1, 0, 2, 3, 4, 5, 7, 4, 7, 6, 0, 1, 5, 0, 5, 4, 2, 6, 7, 2, 7, 3, 0, 4, 6, 0,
                6, 2, 1, 3, 7, 1, 7, 5,
            ],
            volume: box_volume,
            center: corners[0].midpoint(corners[7]),
        }
    }
}

struct Face {
    indices: [usize; 3],
    normal: Vec3,
    origin: Vec3,
    outside: Vec<usize>,
    farthest: Option<(f32, usize)>,
}

impl Face {
    fn new(mut indices: [usize; 3], points: &[Vec3], center: Vec3) -> Self {
        let [a, b, c] = indices.map(|i| points[i]);
        let mut normal = (b - a).cross(c - a).normalize();
        if normal.dot(center - a) > 0.0 {
            indices.swap(1, 2);
            normal = -normal;
        }
        Self {
            indices,
            normal,
            origin: a,
            outside: Vec::new(),
            farthest: None,
        }
    }

    fn distance(&self, point: Vec3) -> f32 {
        self.normal.dot(point - self.origin)
    }
}

fn assign_point(index: usize, points: &[Vec3], faces: &mut [Face]) {
    let mut best = None;
    for (i, face) in faces.iter().enumerate() {
        let distance = face.distance(points[index]);
        if distance > EPSILON && best.is_none_or(|(old, _)| distance > old) {
            best = Some((distance, i));
        }
    }
    if let Some((distance, face)) = best {
        let face = &mut faces[face];
        face.outside.push(index);
        if face
            .farthest
            .is_none_or(|(old, i)| distance > old || distance == old && index < i)
        {
            face.farthest = Some((distance, index));
        }
    }
}

fn tetrahedron(points: &[Vec3]) -> Option<[usize; 4]> {
    let a = *points.first()?;
    let farthest = |measure: &dyn Fn(Vec3) -> f32| {
        points
            .iter()
            .enumerate()
            .map(|(i, &p)| (i, measure(p)))
            .max_by(|a, b| a.1.total_cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
            .filter(|&(_, distance)| distance > 0.0)
            .map(|(i, _)| i)
    };
    let b = farthest(&|point| point.distance_squared(a))?;
    let axis = points[b] - a;
    let c = farthest(&|point| axis.cross(point - a).length_squared())?;
    let normal = axis.cross(points[c] - a);
    let d = farthest(&|point| normal.dot(point - a).abs())?;
    Some([0, b, c, d])
}

fn box_corners(points: &[Vec3]) -> [Vec3; 8] {
    let (min, max) = points.iter().fold(
        (Vec3::splat(f32::INFINITY), Vec3::splat(f32::NEG_INFINITY)),
        |(min, max), &point| (min.min(point), max.max(point)),
    );
    std::array::from_fn(|i| {
        Vec3::new(
            if i & 1 == 0 { min.x } else { max.x },
            if i & 2 == 0 { min.y } else { max.y },
            if i & 4 == 0 { min.z } else { max.z },
        )
    })
}

fn point_bounds(vertices: &[Vec3]) -> Option<Aabb3d> {
    if vertices.is_empty() || vertices.iter().any(|point| !point.is_finite()) {
        return None;
    }
    let corners = box_corners(vertices);
    Aabb3d::new(corners[0], corners[7])
}

fn convex_volume(vertices: &[Vec3], indices: &[u32]) -> Option<f32> {
    let bounds = point_bounds(vertices)?;
    if vertices.len() < 4 || indices.len() != (vertices.len() - 2) * 6 {
        return None;
    }
    let origin = bounds.min().as_dvec3();
    let extent = (bounds.max().as_dvec3() - origin).max_element();
    let points: Vec<_> = vertices
        .iter()
        .map(|p| (p.as_dvec3() - origin) / extent)
        .collect();
    let mut edges = BTreeMap::new();
    let mut volume = 0.0;
    for &[a, b, c] in indices.as_chunks::<3>().0 {
        let (&pa, &pb, &pc) = (
            points.get(a as usize)?,
            points.get(b as usize)?,
            points.get(c as usize)?,
        );
        let normal = (pb - pa).cross(pc - pa).try_normalize()?;
        if points
            .iter()
            .any(|&p| normal.dot(p - pa) > f64::from(EPSILON))
        {
            return None;
        }
        for (start, end) in [(a, b), (b, c), (c, a)] {
            let (count, winding) = edges
                .entry((start.min(end), start.max(end)))
                .or_insert((0, 0));
            *count += 1;
            *winding += if start < end { 1 } else { -1 };
        }
        volume += pa.dot(pb.cross(pc));
    }
    let volume = (volume * extent.powi(3) / 6.0) as f32;
    (volume.is_finite() && volume > 0.0 && edges.values().all(|&edge| edge == (2, 0)))
        .then_some(volume)
}
