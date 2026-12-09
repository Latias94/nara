use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet, BinaryHeap},
};

use nara_asset::import_settings_serde as serde;
use nara_asset::model::{
    Indices, MeshAsset, MeshAttributes, MeshMorphTarget, MeshTopology, MorphDelta3d, SubMeshRange,
    VertexSkin,
};
use nara_core::{Vec2, Vec3, Vec4};

use super::{GeometryOptimizationError, vertex_cache::compact_mesh};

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
    fn add_plane(&mut self, normal: Vec3, distance: f32) {
        let [x, y, z] = normal.to_array().map(f64::from);
        let d = f64::from(distance);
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
        let midpoint = first.midpoint(second);
        let solved = solve3(a, b).map(Vec3::from_array).filter(|point| {
            point.is_finite()
                && point.distance_squared(midpoint) <= 4.0 * first.distance_squared(second)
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
/// Open edges, non-manifold edges, and vertices shared by material ranges stay fixed.
/// The error limit is measured in squared mesh units. A constrained mesh can stop early.
pub fn simplify_mesh_qem(
    mesh: &MeshAsset,
    spec: AutoLodSpec,
) -> Result<MeshAsset, GeometryOptimizationError> {
    let spec = spec.validate()?;
    if mesh.topology() != MeshTopology::TriangleList {
        return Err(GeometryOptimizationError::UnsupportedTopology);
    }
    let ranges = segments(mesh.indices().len(), mesh.submeshes());
    let source: Vec<u32> = mesh.indices().iter().collect();
    let mut faces: Vec<_> = source
        .as_chunks::<3>()
        .0
        .iter()
        .map(|face| Some(face.map(|index| index as usize)))
        .collect();
    let mut groups = vec![0; faces.len()];
    let mut remaining = Vec::with_capacity(ranges.len());
    for (group, &(start, end, _)) in ranges.iter().enumerate() {
        groups[start / 3..end / 3].fill(group);
        remaining.push((end - start) / 3);
    }
    let desired = (faces.len() as f64 * f64::from(spec.target_triangle_ratio))
        .round()
        .max(1.0) as usize;
    if desired >= faces.len() {
        return Ok(mesh.clone());
    }
    let mut positions = mesh.positions().to_vec();
    let mut attrs = OwnedAttributes::from_attributes(mesh.attributes());
    let mut morphs = OwnedMorphs::from_targets(mesh.morph_targets(), positions.len());
    let mut vertices: Vec<Vertex> = (0..positions.len()).map(|_| Vertex::default()).collect();
    let mut edge_counts = BTreeMap::new();
    for (index, face) in faces.iter().flatten().enumerate() {
        let [a, b, c] = face.map(|i| positions[i]);
        let normal = face_normal([a, b, c]);
        for &i in face {
            vertices[i].faces.insert(index);
            vertices[i].quadric.add_plane(normal, -normal.dot(a));
        }
        for (i, j) in face_edges(*face) {
            *edge_counts.entry((i, j)).or_insert(0) += 1;
        }
    }
    for (&(a, b), &count) in &edge_counts {
        if count != 2 {
            vertices[a].locked = true;
            vertices[b].locked = true;
        }
    }
    for vertex in &mut vertices {
        if let Some(&first) = vertex.faces.first() {
            vertex.locked |= vertex
                .faces
                .iter()
                .any(|&face| groups[face] != groups[first]);
        }
    }
    let mut heap = BinaryHeap::new();
    for &(a, b) in edge_counts.keys() {
        enqueue(&vertices, &positions, &mut heap, a, b);
    }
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
            continue;
        }
        let opposite: BTreeSet<_> = shared
            .iter()
            .flat_map(|&face| faces[face].into_iter().flatten())
            .filter(|&vertex| vertex != a && vertex != b)
            .collect();
        if opposite.len() != 2 || !adjacent_a.intersection(&adjacent_b).copied().eq(opposite) {
            continue;
        }
        let affected: Vec<_> = vertices[a]
            .faces
            .union(&vertices[b].faces)
            .copied()
            .collect();
        if !collapse_preserves_faces(&faces, &positions, &affected, [a, b], candidate.position) {
            continue;
        }
        let t = collapse_factor(positions[a], positions[b], candidate.position);
        positions[a] = candidate.position;
        vertices[a].quadric = vertices[a].quadric.combined(vertices[b].quadric);
        attrs.interpolate(a, b, t);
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
        let touched: BTreeSet<_> = adjacent_a
            .union(&adjacent_b)
            .copied()
            .chain([a, b])
            .collect();
        let mut reconsider = BTreeSet::new();
        for i in touched {
            vertices[i].revision += 1;
            reconsider.extend(
                neighbors(&vertices[i], &faces, i)
                    .into_iter()
                    .map(|j| ordered_edge(i, j)),
            );
        }
        for (a, b) in reconsider {
            enqueue(&vertices, &positions, &mut heap, a, b);
        }
    }
    if count == source.len() / 3 {
        return Ok(mesh.clone());
    }
    let mut output = Vec::with_capacity(count * 3);
    let mut submeshes = Vec::new();
    for (start, end, is_submesh) in ranges {
        let first_index = output.len() as u32;
        output.extend(
            faces[start / 3..end / 3]
                .iter()
                .flatten()
                .flatten()
                .map(|&i| i as u32),
        );
        if is_submesh {
            submeshes.push(SubMeshRange {
                first_index,
                index_count: output.len() as u32 - first_index,
            });
        }
    }
    let simplified = MeshAsset::from_streams(
        positions,
        Indices::U32(output.clone()),
        attrs.into_attributes(),
        MeshTopology::TriangleList,
        submeshes,
    )?
    .with_morph_targets(morphs.into_targets(), mesh.default_morph_weights().to_vec())?;
    compact_mesh(&simplified, output)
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

fn face_edges([a, b, c]: [usize; 3]) -> [(usize, usize); 3] {
    [ordered_edge(a, b), ordered_edge(b, c), ordered_edge(c, a)]
}

fn face_normal([a, b, c]: [Vec3; 3]) -> Vec3 {
    let normal = (b.as_dvec3() - a.as_dvec3()).cross(c.as_dvec3() - a.as_dvec3());
    normal.normalize_or_zero().as_vec3()
}

fn collapse_preserves_faces(
    faces: &[Option<[usize; 3]>],
    positions: &[Vec3],
    affected: &[usize],
    [keep, remove]: [usize; 2],
    point: Vec3,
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
    }
    true
}

fn segments(index_count: usize, ranges: &[SubMeshRange]) -> Vec<(usize, usize, bool)> {
    if ranges.is_empty() {
        return vec![(0, index_count, false)];
    }
    let mut result = Vec::new();
    let mut cursor = 0;
    for range in ranges {
        let start = range.first_index as usize;
        let end = start + range.index_count as usize;
        if cursor < start {
            result.push((cursor, start, false));
        }
        result.push((start, end, true));
        cursor = end;
    }
    if cursor < index_count {
        result.push((cursor, index_count, false));
    }
    result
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

fn collapse_factor(first: Vec3, second: Vec3, point: Vec3) -> f32 {
    let edge = second - first;
    let denominator = edge.length_squared();
    if denominator <= f32::EPSILON {
        0.5
    } else {
        ((point - first).dot(edge) / denominator).clamp(0.0, 1.0)
    }
}

struct OwnedAttributes {
    normals: Option<Vec<Vec3>>,
    tangents: Option<Vec<Vec4>>,
    tex_coords_0: Option<Vec<Vec2>>,
    tex_coords_1: Option<Vec<Vec2>>,
    colors: Option<Vec<Vec4>>,
    skin: Option<Vec<VertexSkin>>,
}

impl OwnedAttributes {
    fn from_attributes(attributes: &MeshAttributes) -> Self {
        Self {
            normals: attributes.normals.clone(),
            tangents: attributes.tangents.clone(),
            tex_coords_0: attributes.tex_coords_0.clone(),
            tex_coords_1: attributes.tex_coords_1.clone(),
            colors: attributes.colors.clone(),
            skin: attributes.skin.clone(),
        }
    }

    fn interpolate(&mut self, first: usize, second: usize, t: f32) {
        if let Some(values) = &mut self.normals {
            values[first] = values[first]
                .lerp(values[second], t)
                .try_normalize()
                .unwrap_or(values[first]);
        }
        if let Some(values) = &mut self.tangents {
            let mut tangent = values[first].truncate().lerp(values[second].truncate(), t);
            if let Some(normals) = &self.normals {
                tangent -= normals[first] * tangent.dot(normals[first]);
            }
            let nearest = if t < 0.5 {
                values[first]
            } else {
                values[second]
            };
            values[first] = tangent
                .try_normalize()
                .unwrap_or(nearest.truncate())
                .extend(nearest.w);
        }
        interpolate_stream(&mut self.tex_coords_0, first, second, t, |a, b, t| {
            a.lerp(b, t)
        });
        interpolate_stream(&mut self.tex_coords_1, first, second, t, |a, b, t| {
            a.lerp(b, t)
        });
        interpolate_stream(&mut self.colors, first, second, t, |a, b, t| a.lerp(b, t));
        if let Some(values) = &mut self.skin {
            values[first] = blend_skin(values[first], values[second], t);
        }
    }

    fn into_attributes(self) -> MeshAttributes {
        MeshAttributes {
            normals: self.normals,
            tangents: self.tangents,
            tex_coords_0: self.tex_coords_0,
            tex_coords_1: self.tex_coords_1,
            colors: self.colors,
            skin: self.skin,
        }
    }
}

fn interpolate_stream<T: Copy>(
    stream: &mut Option<Vec<T>>,
    first: usize,
    second: usize,
    t: f32,
    interpolate: impl FnOnce(T, T, f32) -> T,
) {
    if let Some(values) = stream {
        values[first] = interpolate(values[first], values[second], t);
    }
}

fn blend_skin(first: VertexSkin, second: VertexSkin, t: f32) -> VertexSkin {
    let mut weights = BTreeMap::<u16, f32>::new();
    for (joint, weight) in first.joints.into_iter().zip(first.weights) {
        *weights.entry(joint).or_default() += weight * (1.0 - t);
    }
    for (joint, weight) in second.joints.into_iter().zip(second.weights) {
        *weights.entry(joint).or_default() += weight * t;
    }
    let mut influences: Vec<_> = weights.into_iter().collect();
    influences.sort_by(|first, second| second.1.total_cmp(&first.1).then(first.0.cmp(&second.0)));
    influences.truncate(4);
    let sum = influences.iter().map(|(_, weight)| weight).sum::<f32>();
    let mut result = VertexSkin {
        joints: [0; 4],
        weights: [0.0; 4],
    };
    for (index, (joint, weight)) in influences.into_iter().enumerate() {
        result.joints[index] = joint;
        result.weights[index] = if sum > 0.0 { weight / sum } else { 0.0 };
    }
    result
}

struct OwnedMorphs(Vec<MeshMorphTarget>);

impl OwnedMorphs {
    fn from_targets(targets: &[MeshMorphTarget], vertices: usize) -> Self {
        let expand = |source: &Option<MorphDelta3d>| {
            source.as_ref().map(|delta| match delta {
                MorphDelta3d::Dense(values) => values.clone(),
                MorphDelta3d::Sparse { indices, values } => {
                    let mut dense = vec![Vec3::ZERO; vertices];
                    for (&index, &value) in indices.iter().zip(values) {
                        dense[index as usize] = value;
                    }
                    dense
                }
            })
        };
        Self(
            targets
                .iter()
                .map(|target| MeshMorphTarget {
                    positions: expand(&target.positions).map(MorphDelta3d::Dense),
                    normals: expand(&target.normals).map(MorphDelta3d::Dense),
                    tangents: expand(&target.tangents).map(MorphDelta3d::Dense),
                })
                .collect(),
        )
    }

    fn interpolate(&mut self, first: usize, second: usize, t: f32) {
        for target in &mut self.0 {
            for stream in [
                &mut target.positions,
                &mut target.normals,
                &mut target.tangents,
            ] {
                if let Some(MorphDelta3d::Dense(values)) = stream {
                    values[first] = values[first].lerp(values[second], t);
                }
            }
        }
    }

    fn into_targets(self) -> Vec<MeshMorphTarget> {
        self.0
    }
}
