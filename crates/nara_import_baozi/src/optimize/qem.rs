use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet, BinaryHeap},
    ops::Range,
};

use nara_asset::import_settings_serde as serde;
use nara_asset::model::{MeshAsset, MeshAttributes, MeshTopology, SubMeshRange, VertexSkin};
use nara_core::{Vec2, Vec3};

use super::{GeometryOptimizationError, vertex_cache::compact_streams};

mod morphs;
mod weld;

use morphs::OwnedMorphs;

#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde", default, deny_unknown_fields)]
pub struct AutoLodSpec {
    pub target_triangle_ratio: f32,
    pub max_quadric_error: f32,
}

impl AutoLodSpec {
    pub fn validate(self) -> Result<Self, GeometryOptimizationError> {
        if !self.target_triangle_ratio.is_finite()
            || !(0.0..=1.0).contains(&self.target_triangle_ratio)
            || self.target_triangle_ratio == 0.0
            || self.max_quadric_error.is_nan()
            || self.max_quadric_error < 0.0
        {
            return Err(GeometryOptimizationError::InvalidSettings(
                "LOD ratio must be in (0, 1] and the maximum error nonnegative",
            ));
        }
        Ok(self)
    }
}

impl Default for AutoLodSpec {
    fn default() -> Self {
        Self {
            target_triangle_ratio: 0.5,
            max_quadric_error: f32::INFINITY,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Quadric([f64; 10]);

impl Quadric {
    fn add_plane(&mut self, normal: Vec3, point: Vec3) {
        let [x, y, z] = normal.to_array().map(f64::from);
        let d = -normal.as_dvec3().dot(point.as_dvec3());
        let plane = [x, y, z, d];
        let slots = [
            (0, 0),
            (0, 1),
            (0, 2),
            (0, 3),
            (1, 1),
            (1, 2),
            (1, 3),
            (2, 2),
            (2, 3),
            (3, 3),
        ];
        for (value, (row, column)) in self.0.iter_mut().zip(slots) {
            *value += plane[row] * plane[column];
        }
    }

    fn combined(self, other: Self) -> Self {
        Self(std::array::from_fn(|index| self.0[index] + other.0[index]))
    }

    fn evaluate(self, point: Vec3) -> f64 {
        let [x, y, z] = point.to_array().map(f64::from);
        let v = [x, y, z, 1.0];
        let slots = [
            (0, 0),
            (0, 1),
            (0, 2),
            (0, 3),
            (1, 1),
            (1, 2),
            (1, 3),
            (2, 2),
            (2, 3),
            (3, 3),
        ];
        self.0
            .iter()
            .zip(slots)
            .map(|(&coefficient, (row, column))| {
                coefficient * v[row] * v[column] * if row == column { 1.0 } else { 2.0 }
            })
            .sum::<f64>()
            .max(0.0)
    }

    fn best_position(self, first: Vec3, second: Vec3) -> (Vec3, f64) {
        let a = [
            [self.0[0], self.0[1], self.0[2]],
            [self.0[1], self.0[4], self.0[5]],
            [self.0[2], self.0[5], self.0[7]],
        ];
        let b = [-self.0[3], -self.0[6], -self.0[8]];
        let midpoint = first.as_dvec3().midpoint(second.as_dvec3()).as_vec3();
        let solved = solve3(a, b).map(Vec3::from_array).filter(|point| {
            point.is_finite()
                && point.as_dvec3().distance_squared(midpoint.as_dvec3())
                    <= 4.0 * first.as_dvec3().distance_squared(second.as_dvec3())
        });
        let candidates = [Some(midpoint), Some(first), Some(second), solved];
        candidates
            .into_iter()
            .flatten()
            .map(|point| (point, self.evaluate(point)))
            .min_by(|left, right| left.1.total_cmp(&right.1))
            .unwrap_or((first, f64::INFINITY))
    }
}

/// Simplifies triangle meshes with accumulated Garland-Heckbert plane quadrics.
/// Exact corner duplicates are welded and degenerate faces removed before simplification.
/// Open or non-manifold vertices and vertices shared by material ranges stay fixed.
/// The error limit is measured in squared mesh units. A constrained mesh can stop early.
pub fn simplify_mesh_qem(
    mesh: &MeshAsset,
    spec: AutoLodSpec,
) -> Result<MeshAsset, GeometryOptimizationError> {
    simplify_with_error(mesh, spec).map(|(mesh, _)| mesh)
}

pub(crate) fn simplify_with_error(
    mesh: &MeshAsset,
    spec: AutoLodSpec,
) -> Result<(MeshAsset, f32), GeometryOptimizationError> {
    let spec = spec.validate()?;
    if mesh.topology() != MeshTopology::TriangleList {
        return Err(GeometryOptimizationError::UnsupportedTopology);
    }
    let mut source: Vec<u32> = mesh.indices().iter().collect();
    weld::weld_indices(mesh, &mut source);
    let mut faces = Vec::new();
    let mut groups = Vec::new();
    let mut ranges = Vec::new();
    for (group, range) in mesh.draw_index_ranges().enumerate() {
        let start = faces.len();
        for face in source[range].as_chunks::<3>().0 {
            let face = face.map(|index| index as usize);
            if face_normal(face.map(|i| mesh.positions()[i])) != Vec3::ZERO {
                faces.push(Some(face));
                groups.push(group);
            }
        }
        ranges.push(start..faces.len());
    }
    if faces.is_empty() {
        return Err(GeometryOptimizationError::NoDrawableTriangles);
    }
    let desired = (faces.len() as f64 * f64::from(spec.target_triangle_ratio))
        .round()
        .max(1.0) as usize;
    if desired >= faces.len() {
        let (indices, submeshes) = collect_indices(&faces, &ranges, !mesh.submeshes().is_empty());
        return compact_streams(
            mesh.positions(),
            mesh.attributes(),
            mesh.morph_targets(),
            mesh.default_morph_weights(),
            mesh.topology(),
            submeshes,
            indices,
        )
        .map(|mesh| (mesh, 0.0));
    }
    let mut max_cost = 0.0_f64;
    let mut positions = mesh.positions().to_vec();
    let mut attrs = mesh.attributes().clone();
    let mut morphs = OwnedMorphs::from_targets(mesh.morph_targets());
    let mut remaining: Vec<_> = ranges.iter().map(Range::len).collect();
    let mut vertices: Vec<Vertex> = (0..positions.len()).map(|_| Vertex::default()).collect();
    let mut edge_counts = BTreeMap::<_, (usize, i32)>::new();
    for (index, face) in faces.iter().enumerate() {
        let Some(face) = face else { continue };
        let [a, b, c] = face.map(|i| positions[i]);
        let normal = face_normal([a, b, c]);
        for &i in face {
            vertices[i].faces.insert(index);
            vertices[i].quadric.add_plane(normal, a);
        }
        let [a, b, c] = *face;
        for (i, j) in [(a, b), (b, c), (c, a)] {
            let (count, winding) = edge_counts.entry(ordered_edge(i, j)).or_default();
            *count += 1;
            *winding += if i < j { 1 } else { -1 };
        }
    }
    for (&(a, b), &edge) in &edge_counts {
        if edge != (2, 0) {
            vertices[a].locked = true;
            vertices[b].locked = true;
        }
    }
    for (id, vertex) in vertices.iter_mut().enumerate() {
        if let Some(&first) = vertex.faces.first() {
            vertex.locked |= vertex
                .faces
                .iter()
                .any(|&face| groups[face] != groups[first]);
            vertex.locked = vertex.locked || !single_vertex_fan(id, vertex, &faces);
        }
    }
    let mut heap = BinaryHeap::new();
    for &(a, b) in edge_counts.keys() {
        enqueue(&vertices, &positions, &mut heap, a, b);
    }
    // Candidates with unchanged quadric scores may become eligible when an adjacent face
    // changes. Retain their scores instead of solving the same systems after each collapse.
    let mut rejected = BTreeMap::new();
    drop(edge_counts);
    let mut count = faces.len();
    while count > desired {
        let Some(candidate) = heap.pop() else {
            break;
        };
        let [a, b] = candidate.edge;
        if candidate.error > f64::from(spec.max_quadric_error) {
            break;
        }
        if candidate.revisions != [vertices[a].revision, vertices[b].revision] {
            continue;
        }
        let adjacent_a = neighbors(&vertices[a], &faces, a);
        let adjacent_b = neighbors(&vertices[b], &faces, b);
        let shared: Vec<_> = vertices[a]
            .faces
            .intersection(&vertices[b].faces)
            .copied()
            .collect();
        if shared.len() != 2 || remaining[groups[shared[0]]] <= 2 {
            rejected.insert((a, b), candidate);
            continue;
        }
        let opposite: BTreeSet<_> = shared
            .iter()
            .flat_map(|&face| faces[face].into_iter().flatten())
            .filter(|&vertex| vertex != a && vertex != b)
            .collect();
        if opposite.len() != 2 || !adjacent_a.intersection(&adjacent_b).copied().eq(opposite) {
            rejected.insert((a, b), candidate);
            continue;
        }
        let affected: Vec<_> = vertices[a]
            .faces
            .union(&vertices[b].faces)
            .copied()
            .collect();
        let t = collapse_factor(positions[a], positions[b], candidate.position);
        if !collapse_preserves_faces(
            &faces,
            &positions,
            &attrs,
            &affected,
            [a, b],
            candidate.position,
            t,
        ) {
            rejected.insert((a, b), candidate);
            continue;
        }
        let skin = attrs
            .skin
            .as_ref()
            .map(|values| blend_skin(values[a], values[b], t));
        if skin.is_some_and(|influences| influences.is_none()) {
            rejected.insert((a, b), candidate);
            continue;
        }
        max_cost = max_cost.max(candidate.error);
        positions[a] = candidate.position;
        vertices[a].quadric = vertices[a].quadric.combined(vertices[b].quadric);
        interpolate_attributes(&mut attrs, a, b, t, skin.flatten());
        morphs.interpolate(a, b, t);
        for index in affected {
            let Some(face) = faces[index] else {
                continue;
            };
            if face.contains(&a) && face.contains(&b) {
                for vertex in face {
                    vertices[vertex].faces.remove(&index);
                }
                faces[index] = None;
                remaining[groups[index]] -= 1;
                count -= 1;
            } else if face.contains(&b) {
                faces[index] = Some(face.map(|vertex| if vertex == b { a } else { vertex }));
                vertices[a].faces.insert(index);
            }
        }
        vertices[b].faces.clear();
        vertices[a].revision += 1;
        vertices[b].revision += 1;
        for i in adjacent_a.union(&adjacent_b).copied() {
            if i == a || i == b {
                continue;
            }
            rejected.remove(&ordered_edge(a, i));
            rejected.remove(&ordered_edge(b, i));
            for j in neighbors(&vertices[i], &faces, i) {
                if j != a
                    && let Some(candidate) = rejected.remove(&ordered_edge(i, j))
                {
                    heap.push(candidate);
                }
            }
        }
        // Only the surviving vertex has a changed quadric and position. Other queued
        // edges retain their original scores, with topology checked when popped.
        for neighbor in neighbors(&vertices[a], &faces, a) {
            let (first, second) = ordered_edge(a, neighbor);
            enqueue(&vertices, &positions, &mut heap, first, second);
        }
    }
    let (indices, submeshes) = collect_indices(&faces, &ranges, !mesh.submeshes().is_empty());
    compact_streams(
        &positions,
        &attrs,
        &morphs.into_targets(),
        mesh.default_morph_weights(),
        MeshTopology::TriangleList,
        submeshes,
        indices,
    )
    .map(|mesh| (mesh, max_cost.sqrt() as f32))
}

#[derive(Default)]
struct Vertex {
    faces: BTreeSet<usize>,
    quadric: Quadric,
    locked: bool,
    revision: usize,
}

struct Candidate {
    edge: [usize; 2],
    revisions: [usize; 2],
    position: Vec3,
    error: f64,
}

impl PartialEq for Candidate {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for Candidate {}
impl PartialOrd for Candidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Candidate {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .error
            .total_cmp(&self.error)
            .then_with(|| other.edge.cmp(&self.edge))
            .then(self.revisions.cmp(&other.revisions))
    }
}

fn enqueue(
    vertices: &[Vertex],
    positions: &[Vec3],
    heap: &mut BinaryHeap<Candidate>,
    a: usize,
    b: usize,
) {
    let (first, second) = (&vertices[a], &vertices[b]);
    if a == b || first.locked || second.locked {
        return;
    }
    let (position, error) = first
        .quadric
        .combined(second.quadric)
        .best_position(positions[a], positions[b]);
    if error.is_finite() {
        heap.push(Candidate {
            edge: [a, b],
            revisions: [first.revision, second.revision],
            position,
            error,
        });
    }
}

fn neighbors(vertex: &Vertex, faces: &[Option<[usize; 3]>], id: usize) -> BTreeSet<usize> {
    vertex
        .faces
        .iter()
        .filter_map(|&face| faces[face])
        .flatten()
        .filter(|&vertex| vertex != id)
        .collect()
}

fn single_vertex_fan(id: usize, vertex: &Vertex, faces: &[Option<[usize; 3]>]) -> bool {
    // Each consistently directed incident face contributes one link in the vertex's ring.
    // Two separate rings meeting only at this vertex are non-manifold even when every edge
    // has exactly two incident faces.
    let mut links = BTreeMap::new();
    for &index in &vertex.faces {
        let Some(face) = faces[index] else {
            return false;
        };
        let Some(corner) = face.iter().position(|&vertex| vertex == id) else {
            return false;
        };
        let from = face[(corner + 1) % 3];
        let to = face[(corner + 2) % 3];
        if links.insert(from, to).is_some() {
            return false;
        }
    }
    let Some((&start, _)) = links.first_key_value() else {
        return false;
    };
    let mut current = start;
    for visited in 1..=links.len() {
        let Some(&next) = links.get(&current) else {
            return false;
        };
        if next == start {
            return visited == links.len();
        }
        current = next;
    }
    false
}

fn face_normal([a, b, c]: [Vec3; 3]) -> Vec3 {
    let normal = (b.as_dvec3() - a.as_dvec3()).cross(c.as_dvec3() - a.as_dvec3());
    normal.normalize_or_zero().as_vec3()
}

fn collapse_preserves_faces(
    faces: &[Option<[usize; 3]>],
    positions: &[Vec3],
    attributes: &MeshAttributes,
    affected: &[usize],
    [keep, remove]: [usize; 2],
    point: Vec3,
    t: f64,
) -> bool {
    let mut distinct = BTreeSet::new();
    for &index in affected {
        let Some(face) = faces[index] else {
            continue;
        };
        if face.contains(&keep) && face.contains(&remove) {
            continue;
        }
        let before = face_normal(face.map(|vertex| positions[vertex]));
        let after = face_normal(face.map(|vertex| {
            if vertex == keep || vertex == remove {
                point
            } else {
                positions[vertex]
            }
        }));
        let mut key = face.map(|vertex| if vertex == remove { keep } else { vertex });
        key.sort_unstable();
        if before.dot(after) <= 0.05 || !distinct.insert(key) {
            return false;
        }
        for values in [&attributes.tex_coords_0, &attributes.tex_coords_1]
            .into_iter()
            .flatten()
        {
            let before = uv_area(face.map(|vertex| values[vertex]));
            let merged = lerp_uv(values[keep], values[remove], t);
            let after = uv_area(face.map(|vertex| {
                if vertex == keep || vertex == remove {
                    merged
                } else {
                    values[vertex]
                }
            }));
            if before != 0.0 && before * after <= 0.0 {
                return false;
            }
        }
    }
    true
}

fn uv_area([a, b, c]: [Vec2; 3]) -> f64 {
    (b.as_dvec2() - a.as_dvec2()).perp_dot(c.as_dvec2() - a.as_dvec2())
}

fn lerp_uv(first: Vec2, second: Vec2, t: f64) -> Vec2 {
    first.as_dvec2().lerp(second.as_dvec2(), t).as_vec2()
}

fn collect_indices(
    faces: &[Option<[usize; 3]>],
    ranges: &[Range<usize>],
    has_submeshes: bool,
) -> (Vec<u32>, Vec<SubMeshRange>) {
    let mut indices = Vec::new();
    let mut submeshes = Vec::new();
    for range in ranges {
        let first_index = indices.len() as u32;
        indices.extend(
            faces[range.clone()]
                .iter()
                .flatten()
                .flatten()
                .map(|&i| i as u32),
        );
        let index_count = indices.len() as u32 - first_index;
        if has_submeshes && index_count != 0 {
            submeshes.push(SubMeshRange {
                first_index,
                index_count,
            });
        }
    }
    (indices, submeshes)
}

fn ordered_edge(first: usize, second: usize) -> (usize, usize) {
    (first.min(second), first.max(second))
}

fn solve3(matrix: [[f64; 3]; 3], vector: [f64; 3]) -> Option<[f32; 3]> {
    let determinant = matrix[0][0] * (matrix[1][1] * matrix[2][2] - matrix[1][2] * matrix[2][1])
        - matrix[0][1] * (matrix[1][0] * matrix[2][2] - matrix[1][2] * matrix[2][0])
        + matrix[0][2] * (matrix[1][0] * matrix[2][1] - matrix[1][1] * matrix[2][0]);
    if determinant.abs() <= 1e-12 {
        return None;
    }
    let inverse = [
        [
            matrix[1][1] * matrix[2][2] - matrix[1][2] * matrix[2][1],
            matrix[0][2] * matrix[2][1] - matrix[0][1] * matrix[2][2],
            matrix[0][1] * matrix[1][2] - matrix[0][2] * matrix[1][1],
        ],
        [
            matrix[1][2] * matrix[2][0] - matrix[1][0] * matrix[2][2],
            matrix[0][0] * matrix[2][2] - matrix[0][2] * matrix[2][0],
            matrix[0][2] * matrix[1][0] - matrix[0][0] * matrix[1][2],
        ],
        [
            matrix[1][0] * matrix[2][1] - matrix[1][1] * matrix[2][0],
            matrix[0][1] * matrix[2][0] - matrix[0][0] * matrix[2][1],
            matrix[0][0] * matrix[1][1] - matrix[0][1] * matrix[1][0],
        ],
    ];
    let result = std::array::from_fn(|row| {
        (inverse[row][0] * vector[0] + inverse[row][1] * vector[1] + inverse[row][2] * vector[2])
            / determinant
    });
    result
        .iter()
        .all(|value| value.is_finite())
        .then_some(result.map(|value| value as f32))
}

fn collapse_factor(first: Vec3, second: Vec3, point: Vec3) -> f64 {
    let first = first.as_dvec3();
    let edge = second.as_dvec3() - first;
    let denominator = edge.length_squared();
    if denominator == 0.0 {
        0.5
    } else {
        ((point.as_dvec3() - first).dot(edge) / denominator).clamp(0.0, 1.0)
    }
}

fn interpolate_attributes(
    attributes: &mut MeshAttributes,
    first: usize,
    second: usize,
    t: f64,
    skin: Option<VertexSkin>,
) {
    if let Some(values) = &mut attributes.normals {
        values[first] = values[first]
            .as_dvec3()
            .lerp(values[second].as_dvec3(), t)
            .try_normalize()
            .map_or(values[first], |normal| normal.as_vec3());
    }
    if let Some(values) = &mut attributes.tangents {
        let tangent = values[first]
            .truncate()
            .as_dvec3()
            .lerp(values[second].truncate().as_dvec3(), t)
            .as_vec3();
        let nearest = if t < 0.5 {
            values[first]
        } else {
            values[second]
        };
        let tangent = if let Some(normals) = &attributes.normals {
            let normal = normals[first];
            orthogonal_tangent(tangent, normal)
                .or_else(|| orthogonal_tangent(nearest.truncate(), normal))
                .unwrap_or_else(|| normal.any_orthonormal_vector())
        } else {
            tangent.try_normalize().unwrap_or(nearest.truncate())
        };
        values[first] = tangent.extend(nearest.w);
    }
    interpolate_stream(&mut attributes.tex_coords_0, first, second, t, lerp_uv);
    interpolate_stream(&mut attributes.tex_coords_1, first, second, t, lerp_uv);
    interpolate_stream(&mut attributes.colors, first, second, t, |a, b, t| {
        a.as_dvec4().lerp(b.as_dvec4(), t).as_vec4()
    });
    if let (Some(values), Some(skin)) = (&mut attributes.skin, skin) {
        values[first] = skin;
    }
}

fn orthogonal_tangent(tangent: Vec3, normal: Vec3) -> Option<Vec3> {
    let tangent = tangent.as_dvec3();
    let normal = normal.as_dvec3().normalize();
    let projected = tangent - normal * tangent.dot(normal);
    (projected.length_squared() > 1e-12).then(|| projected.normalize().as_vec3())
}

fn interpolate_stream<T: Copy>(
    stream: &mut Option<Vec<T>>,
    first: usize,
    second: usize,
    t: f64,
    interpolate: impl FnOnce(T, T, f64) -> T,
) {
    if let Some(values) = stream {
        values[first] = interpolate(values[first], values[second], t);
    }
}

fn blend_skin(first: VertexSkin, second: VertexSkin, t: f64) -> Option<VertexSkin> {
    const MAX_DISCARDED_WEIGHT: f64 = 0.01;
    let mut weights = BTreeMap::<u16, f64>::new();
    for (joint, weight) in first.joints.into_iter().zip(first.weights) {
        if weight > 0.0 {
            *weights.entry(joint).or_default() += f64::from(weight) * (1.0 - t);
        }
    }
    for (joint, weight) in second.joints.into_iter().zip(second.weights) {
        if weight > 0.0 {
            *weights.entry(joint).or_default() += f64::from(weight) * t;
        }
    }
    let mut influences: Vec<_> = weights.into_iter().collect();
    influences.sort_by(|first, second| second.1.total_cmp(&first.1).then(first.0.cmp(&second.0)));
    let total = influences.iter().map(|(_, weight)| weight).sum::<f64>();
    influences.truncate(4);
    let sum = influences.iter().map(|(_, weight)| weight).sum::<f64>();
    if sum <= 0.0 || total - sum > MAX_DISCARDED_WEIGHT * total {
        return None;
    }
    let mut result = VertexSkin {
        joints: [0; 4],
        weights: [0.0; 4],
    };
    for (index, (joint, weight)) in influences.into_iter().enumerate() {
        result.joints[index] = joint;
        result.weights[index] = (weight / sum) as f32;
    }
    Some(result)
}
