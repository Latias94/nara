use std::{
    collections::{HashMap, HashSet},
    ops::Range,
};

use nara_core::{Vec3, Vec4};

use super::{GeometryGenError, MeshBuilder3d, gather, validate_triangles};

// Compressed rows of distinct incident materials. Use the prefix sums as
// insertion cursors, then compact each sorted row into the same allocation.
struct IncidentGroups {
    offsets: Vec<usize>,
    groups: Vec<u32>,
}

impl IncidentGroups {
    fn new(mesh: &MeshBuilder3d) -> crate::Result<Self> {
        let mut offsets = Vec::new();
        offsets.try_reserve_exact(mesh.vertices.len() + 1)?;
        offsets.resize(mesh.vertices.len() + 1, 0usize);
        for &id in &mesh.indices {
            offsets[id as usize] += 1;
        }
        let mut total = 0;
        for count in &mut offsets {
            total += *count;
            *count = total;
        }
        let mut groups = Vec::new();
        groups.try_reserve_exact(total)?;
        groups.resize(total, 0);
        for (corner, &id) in mesh.indices.iter().enumerate() {
            let cursor = &mut offsets[id as usize];
            *cursor -= 1;
            groups[*cursor] = mesh.face_groups[corner / 3];
        }
        let mut written = 0;
        for i in 0..mesh.vertices.len() {
            let range = offsets[i]..offsets[i + 1];
            groups[range.clone()].sort_unstable();
            offsets[i] = written;
            for k in range {
                if written == offsets[i] || groups[written - 1] != groups[k] {
                    groups[written] = groups[k];
                    written += 1;
                }
            }
        }
        offsets[mesh.vertices.len()] = written;
        groups.truncate(written);
        Ok(Self { offsets, groups })
    }

    fn row(&self, i: usize) -> &[u32] {
        &self.groups[self.offsets[i]..self.offsets[i + 1]]
    }
}

// Conservative scratch charges include the remap, incident rows, bucket
// links, all output streams, and slack for hash table load and rounding.
const MAX_WELD_BYTES: usize = 256 * 1024 * 1024;

impl MeshBuilder3d {
    /// Welds nearby vertices only when all other streams and incident material groups agree.
    /// The lowest eligible source index wins. A weld that collapses a triangle is rejected
    /// without changing the builder.
    pub fn weld_vertices(&mut self, tolerance: f32) -> Result<usize, GeometryGenError> {
        self.weld_with_budget(tolerance, 32 * 1024 * 1024)
    }
    /// Limits exact candidate comparisons independently of the temporary storage cap.
    pub fn weld_with_budget(
        &mut self,
        tolerance: f32,
        mut comparisons: usize,
    ) -> Result<usize, GeometryGenError> {
        if !tolerance.is_finite() || tolerance <= 0.0 {
            return Err(GeometryGenError::InvalidParameter(
                "weld tolerance must be positive and finite",
            ));
        }
        let count = self.vertices.len();
        let bytes = count
            .saturating_mul(320)
            .saturating_add(self.indices.len().saturating_mul(12))
            .saturating_add(self.seams.len().saturating_mul(48))
            .saturating_add(256);
        if bytes > MAX_WELD_BYTES {
            return Err(GeometryGenError::Capacity("weld temporary bytes"));
        }
        let tolerance = f64::from(tolerance);
        let groups = IncidentGroups::new(self)?;
        let mut seen_signatures = HashSet::new();
        // Store one head per bin and one link per representative. Even a
        // highly concentrated bin never allocates during insertion.
        let mut bins = HashMap::new();
        let mut next = Vec::<Option<usize>>::new();
        let mut remap = Vec::new();
        let mut vertices = Vec::new();
        let mut representatives = Vec::<u32>::new();
        seen_signatures.try_reserve(count)?;
        bins.try_reserve(count)?;
        next.try_reserve_exact(count)?;
        remap.try_reserve_exact(count)?;
        vertices.try_reserve_exact(count)?;
        representatives.try_reserve_exact(count)?;
        for (index, &vertex) in self.vertices.iter().enumerate() {
            let grid = (vertex.position.as_dvec3() / tolerance).floor();
            if grid.abs().max_element() >= (1i64 << 52) as f64 {
                return Err(GeometryGenError::InvalidParameter(
                    "weld tolerance is too small for mesh coordinates",
                ));
            }
            let [cell_x, cell_y, cell_z] = grid.to_array().map(|value| value as i64);
            let signature = self.attribute_signature(index, groups.row(index));
            let mut best = None;
            // A new signature cannot have a candidate in any of the 27 bins.
            if !seen_signatures.insert(signature) {
                for neighbor_x in cell_x - 1..=cell_x + 1 {
                    for neighbor_y in cell_y - 1..=cell_y + 1 {
                        for neighbor_z in cell_z - 1..=cell_z + 1 {
                            let head = bins
                                .get(&(signature, [neighbor_x, neighbor_y, neighbor_z]))
                                .copied();
                            for candidate in std::iter::successors(head, |&i| next[i]) {
                                comparisons = comparisons
                                    .checked_sub(1)
                                    .ok_or(GeometryGenError::Capacity("weld comparisons"))?;
                                let source = representatives[candidate] as usize;
                                let other = self.vertices[source];
                                if best.is_none_or(|best| candidate < best)
                                    && groups.row(index) == groups.row(source)
                                    && self
                                        .aux
                                        .as_ref()
                                        .is_none_or(|rows| rows[index] == rows[source])
                                    && self
                                        .uv1
                                        .as_ref()
                                        .is_none_or(|rows| rows[index] == rows[source])
                                    && self
                                        .tangents
                                        .as_ref()
                                        .is_none_or(|rows| rows[index] == rows[source])
                                    && vertex
                                        == (super::Vertex3d {
                                            position: vertex.position,
                                            ..other
                                        })
                                    && vertex
                                        .position
                                        .as_dvec3()
                                        .distance_squared(other.position.as_dvec3())
                                        <= tolerance * tolerance
                                {
                                    best = Some(candidate);
                                }
                            }
                        }
                    }
                }
            }
            remap.push(best.unwrap_or_else(|| {
                let slot = vertices.len();
                vertices.push(vertex);
                representatives.push(index as u32);
                next.push(bins.insert((signature, [cell_x, cell_y, cell_z]), slot));
                slot
            }));
        }
        let removed = self.vertices.len() - vertices.len();
        if removed > 0 {
            let mapped = |i: u32| remap[i as usize] as u32;
            let mut indices = Vec::new();
            indices.try_reserve_exact(self.indices.len())?;
            indices.extend(self.indices.iter().copied().map(mapped));
            validate_triangles(&vertices, &indices)?;
            let mut seen_seams = HashSet::new();
            let mut seams = Vec::new();
            seen_seams.try_reserve(self.seams.len())?;
            seams.try_reserve_exact(self.seams.len())?;
            for &(a, b) in &self.seams {
                let pair = (mapped(a), mapped(b));
                if pair.0 != pair.1 && seen_seams.insert(pair) {
                    seams.push(pair);
                }
            }
            let staged = Self {
                vertices,
                indices,
                seams,
                aux: gather(&self.aux, &representatives)?,
                uv1: gather(&self.uv1, &representatives)?,
                tangents: gather(&self.tangents, &representatives)?,
                face_groups: super::try_copy(&self.face_groups)?,
            };
            *self = staged;
        }
        Ok(removed)
    }

    /// Bakes local ambient visibility into linear vertex color alpha, leaving RGB untouched.
    /// Uses the strongest nearby occluder in the geometric normal's hemisphere, weighted
    /// by angle and distance. This is a deterministic proximity approximation, not a lightmap.
    pub fn bake_vertex_ao(&mut self, radius: f32) -> Result<&mut Self, GeometryGenError> {
        self.bake_vertex_ao_with_budget(radius, 32 * 1024 * 1024)
    }
    fn attribute_signature(&self, i: usize, groups: &[u32]) -> u64 {
        use std::hash::{DefaultHasher, Hash, Hasher};
        fn bits(x: f32) -> u32 {
            if x == 0. { 0 } else { x.to_bits() }
        }
        let mut h = DefaultHasher::new();
        let v = self.vertices[i];
        groups.hash(&mut h);
        v.normal.to_array().map(bits).hash(&mut h);
        v.uv.to_array().map(bits).hash(&mut h);
        for value in [v.color, self.tangents.as_ref().and_then(|r| r[i])] {
            value.map(|v| v.to_array().map(bits)).hash(&mut h);
        }
        self.uv1
            .as_ref()
            .and_then(|r| r[i])
            .map(|v| v.to_array().map(bits))
            .hash(&mut h);
        if let Some(a) = self.aux.as_ref().and_then(|r| r[i]) {
            a.geo_normal.map(bits).hash(&mut h);
            [
                a.thickness,
                a.wind_bend_weight,
                a.wind_tip_weight,
                a.wind_phase,
                a.accumulation_weight,
            ]
            .map(bits)
            .hash(&mut h);
            (a.cluster_id, a.part_flags).hash(&mut h);
        }
        h.finish()
    }
    pub fn bake_vertex_ao_with_budget(
        &mut self,
        radius: f32,
        mut visits: usize,
    ) -> Result<&mut Self, GeometryGenError> {
        if !radius.is_finite() || radius <= 0.0 {
            return Err(GeometryGenError::InvalidParameter(
                "AO radius must be positive and finite",
            ));
        }
        self.validate_faces()?;
        let aux = self.normalized_aux()?;
        let spatial = TriangleIndex::new(
            self.indices
                .as_chunks::<3>()
                .0
                .iter()
                .map(|face| face.map(|i| self.vertices[i as usize].position))
                .collect(),
        )?;
        let radius = f64::from(radius);
        let mut values = Vec::new();
        values.try_reserve_exact(self.vertices.len())?;
        for (i, vertex) in self.vertices.iter().enumerate() {
            let point = vertex.position;
            let normal = aux
                .as_ref()
                .and_then(|rows| rows[i])
                .map_or(vertex.normal, |aux| Vec3::from_array(aux.geo_normal))
                .as_dvec3();
            let mut occlusion = 0.0f64;
            spatial.visit(
                point,
                Some(normal),
                &mut (radius * radius),
                &mut |face, limit| {
                    visits = visits
                        .checked_sub(1)
                        .ok_or(GeometryGenError::Capacity("AO candidates"))?;
                    let Some(face) = face else { return Ok(()) };
                    let triangle = spatial.triangles[face];
                    let (weights, distance_sq) = closest_triangle(point, triangle);
                    if distance_sq > (radius * 1e-7).powi(2) && distance_sq < radius * radius {
                        let relative = triangle.into_iter().zip(weights).fold(
                            Vec3::ZERO.as_dvec3(),
                            |offset, (position, weight)| {
                                offset + weight * (position.as_dvec3() - point.as_dvec3())
                            },
                        );
                        let distance = distance_sq.sqrt();
                        let hemisphere = (normal.dot(relative) / distance).clamp(0.0, 1.0);
                        occlusion = occlusion.max(hemisphere * (1.0 - distance / radius).powi(2));
                        // Even a unit hemisphere weight cannot improve the maximum beyond this radius.
                        *limit = (radius * (1. - occlusion.sqrt() + 8. * f64::EPSILON)).powi(2);
                    }
                    Ok::<_, GeometryGenError>(())
                },
            )?;
            values.push((1. - occlusion) as f32);
        }
        self.aux = aux;
        for (v, ao) in self.vertices.iter_mut().zip(values) {
            v.color.get_or_insert(Vec4::ONE).w = ao;
        }
        Ok(self)
    }
}

pub(super) struct TriangleIndex {
    triangles: Vec<[Vec3; 3]>,
    order: Vec<usize>,
    nodes: Vec<Node>,
}

#[test]
fn ao_charges_nodes_even_when_every_leaf_is_culled() {
    let normal = Vec3::new(1., 1., 0.).normalize();
    let mut mesh = MeshBuilder3d::new();
    mesh.push_vertex(Vec3::ZERO, normal, nara_core::Vec2::ZERO, None)
        .unwrap();
    let triangles: Vec<_> = (0..32)
        .map(|index| {
            let x = if index < 16 { -16. } else { 16. };
            let point = Vec3::new(x, -x - 2., index as f32 * 0.01);
            [point, point + Vec3::X, point + Vec3::Z]
        })
        .collect();
    for triangle in &triangles {
        let mut indices = [0; 3];
        for (out, &position) in indices.iter_mut().zip(triangle) {
            *out = mesh
                .push_vertex(position, normal, nara_core::Vec2::ZERO, None)
                .unwrap();
        }
        mesh.push_triangle(indices[0], indices[1], indices[2])
            .unwrap();
    }
    let spatial = TriangleIndex::new(triangles).unwrap();
    let mut nodes = 0;
    spatial
        .visit(
            Vec3::ZERO,
            Some(normal.as_dvec3()),
            &mut 10_000.,
            &mut |face, _| {
                assert!(face.is_none());
                nodes += 1;
                Ok::<_, std::convert::Infallible>(())
            },
        )
        .unwrap();
    assert!(nodes > 1);
    let original = mesh.vertices.clone();
    assert!(matches!(
        mesh.bake_vertex_ao_with_budget(100., nodes - 1),
        Err(GeometryGenError::Capacity(_))
    ));
    assert_eq!(mesh.vertices, original);
}

struct Node {
    lower: Vec3,
    upper: Vec3,
    range: Range<usize>,
    children: Option<[usize; 2]>,
}

impl TriangleIndex {
    // Median splits give at least four faces per non-root leaf.
    pub(super) fn storage_bytes(count: usize) -> usize {
        count * (size_of::<[Vec3; 3]>() + size_of::<[Vec3; 2]>() + size_of::<usize>())
            + count.div_ceil(2) * size_of::<Node>()
    }

    pub(super) fn new(triangles: Vec<[Vec3; 3]>) -> crate::Result<Self> {
        let mut bounds = Vec::new();
        let mut order = Vec::new();
        let mut nodes = Vec::new();
        bounds.try_reserve_exact(triangles.len())?;
        order.try_reserve_exact(triangles.len())?;
        nodes.try_reserve_exact(triangles.len().div_ceil(2))?;
        bounds.extend(
            triangles
                .iter()
                .map(|&[a, b, c]| [a.min(b).min(c), a.max(b).max(c)]),
        );
        order.extend(0..triangles.len());
        Node::build(&bounds, &mut order, 0, &mut nodes);
        Ok(Self {
            triangles,
            order,
            nodes,
        })
    }

    pub(super) fn closest(
        &self,
        point: Vec3,
        visits: &mut usize,
    ) -> crate::Result<(usize, [f64; 3])> {
        let mut best = (usize::MAX, [1.0, 0.0, 0.0]);
        let mut limit = f64::INFINITY;
        self.visit(point, None, &mut limit, &mut |face, limit| {
            *visits = visits
                .checked_sub(1)
                .ok_or(GeometryGenError::Capacity("normal proxy visits"))?;
            let Some(face) = face else { return Ok(()) };
            let (weights, distance_sq) = closest_triangle(point, self.triangles[face]);
            if distance_sq < *limit || (distance_sq == *limit && face < best.0) {
                *limit = distance_sq;
                best = (face, weights);
            }
            Ok::<_, GeometryGenError>(())
        })?;
        Ok(best)
    }

    fn visit<E>(
        &self,
        point: Vec3,
        normal: Option<glam::DVec3>,
        limit: &mut f64,
        visit: &mut impl FnMut(Option<usize>, &mut f64) -> Result<(), E>,
    ) -> Result<(), E> {
        let root = self.nodes.last().unwrap();
        root.visit(
            point,
            normal,
            self,
            limit,
            root.distance_squared(point),
            visit,
        )
    }
}

impl Node {
    fn build(
        bounds: &[[Vec3; 2]],
        order: &mut [usize],
        start: usize,
        nodes: &mut Vec<Node>,
    ) -> usize {
        let (lower, upper) = order.iter().fold(
            (Vec3::splat(f32::INFINITY), Vec3::splat(f32::NEG_INFINITY)),
            |(lower, upper), index| (lower.min(bounds[*index][0]), upper.max(bounds[*index][1])),
        );
        let range = start..start + order.len();
        let children = (order.len() > 8).then(|| {
            let extent = upper.as_dvec3() - lower.as_dvec3();
            let axis = if extent.x >= extent.y.max(extent.z) {
                0
            } else if extent.y >= extent.z {
                1
            } else {
                2
            };
            let center = |index: usize| {
                f64::from(bounds[index][0][axis]) + f64::from(bounds[index][1][axis])
            };
            let middle = order.len() / 2;
            order.select_nth_unstable_by(middle, |left, right| {
                center(*left)
                    .total_cmp(&center(*right))
                    .then(left.cmp(right))
            });
            let (left, right) = order.split_at_mut(middle);
            [
                Self::build(bounds, left, start, nodes),
                Self::build(bounds, right, start + middle, nodes),
            ]
        });
        nodes.push(Self {
            lower,
            upper,
            range,
            children,
        });
        nodes.len() - 1
    }

    fn distance_squared(&self, point: Vec3) -> f64 {
        point
            .as_dvec3()
            .distance_squared(point.clamp(self.lower, self.upper).as_dvec3())
    }

    fn visit<E>(
        &self,
        point: Vec3,
        normal: Option<glam::DVec3>,
        spatial: &TriangleIndex,
        limit: &mut f64,
        distance: f64,
        visit: &mut impl FnMut(Option<usize>, &mut f64) -> Result<(), E>,
    ) -> Result<(), E> {
        visit(None, limit)?;
        if distance > *limit {
            return Ok(());
        }
        if let Some(n) = normal {
            let far = glam::DVec3::select(
                n.cmpge(glam::DVec3::ZERO),
                self.upper.as_dvec3(),
                self.lower.as_dvec3(),
            );
            if n.dot(far - point.as_dvec3()) <= 0. {
                return Ok(());
            }
        }
        if let Some(ids) = self.children {
            let children = ids.map(|i| &spatial.nodes[i]);
            let distances = children
                .each_ref()
                .map(|child| child.distance_squared(point));
            let near = usize::from(distances[1] < distances[0]);
            for index in [near, 1 - near] {
                children[index].visit(point, normal, spatial, limit, distances[index], visit)?;
            }
        } else {
            for &index in &spatial.order[self.range.clone()] {
                visit(Some(index), limit)?;
            }
        }
        Ok(())
    }
}

fn closest_triangle(point: Vec3, triangle: [Vec3; 3]) -> ([f64; 3], f64) {
    let normal = crate::triangle::area_normal(triangle);
    let area_sq = normal.length_squared();
    let [a, b, c] = triangle;
    let [weight_a, weight_b, weight_c] = [[point, b, c], [a, point, c], [a, b, point]]
        .map(|t| crate::triangle::area_normal(t).dot(normal) / area_sq);
    let vertices = triangle.map(|position| position.as_dvec3() - point.as_dvec3());
    if weight_a >= 0.0 && weight_b >= 0.0 && weight_c >= 0.0 {
        return (
            [weight_a, weight_b, weight_c],
            normal.dot(vertices[0]).powi(2) / area_sq,
        );
    }
    let mut best = ([1.0, 0.0, 0.0], f64::INFINITY);
    for (start, end) in [(0, 1), (1, 2), (2, 0)] {
        let edge = triangle[end].as_dvec3() - triangle[start].as_dvec3();
        let length = edge.length_squared();
        let fraction = if length == 0.0 {
            0.0
        } else {
            (-vertices[start].dot(edge) / length).clamp(0.0, 1.0)
        };
        let closest = if fraction <= 0. {
            vertices[start]
        } else if fraction >= 1. {
            vertices[end]
        } else if fraction <= 0.5 {
            vertices[start] + fraction * edge
        } else {
            vertices[end] - (1. - fraction) * edge
        };
        let distance_sq = closest.length_squared();
        if distance_sq < best.1 {
            let mut weights = [0.0; 3];
            weights[start] = 1.0 - fraction;
            weights[end] = fraction;
            best = (weights, distance_sq);
        }
    }
    best
}

#[test]
fn closest_proxy_keeps_small_endpoint_of_long_edge() {
    let far = Vec3::X * (1_u64 << 60) as f32;
    let near = [Vec3::ZERO, Vec3::X, Vec3::Y].map(|p| p + Vec3::Z * 0.5);
    let mut long = [far, Vec3::X, Vec3::X + Vec3::Y];
    for _ in 0..2 {
        assert_eq!(closest_triangle(Vec3::ZERO, long).1, 1.);
        let index = TriangleIndex::new(vec![long, near]).unwrap();
        assert_eq!(index.closest(Vec3::ZERO, &mut 3).unwrap().0, 1);
        long.reverse();
    }
}

#[test]
fn distinct_signatures_still_pay_for_weld_storage() {
    let mut mesh = MeshBuilder3d::new();
    mesh.vertices = (0..crate::MAX_VERTICES)
        .map(|i| super::Vertex3d {
            position: Vec3::ZERO,
            normal: Vec3::Z,
            uv: nara_core::Vec2::X * i as f32,
            color: None,
        })
        .collect();
    assert!(matches!(
        mesh.weld_with_budget(0.1, 0),
        Err(GeometryGenError::Capacity("weld temporary bytes"))
    ));
    assert_eq!(mesh.vertices.len(), crate::MAX_VERTICES);
    assert!(
        mesh.vertices
            .iter()
            .enumerate()
            .all(|(i, v)| v.uv.x == i as f32)
    );
}

#[test]
fn rejected_weld_preserves_all_streams_and_seams() {
    use nara_core::Vec2;
    let mut mesh = MeshBuilder3d::new();
    for p in [Vec3::ZERO, Vec3::X, Vec3::Y] {
        mesh.push_vertex(p, Vec3::Z, Vec2::ZERO, Some(Vec4::ONE))
            .unwrap();
    }
    mesh.push_triangle(0, 1, 2).unwrap();
    mesh.face_groups[0] = 7;
    mesh.seams.push((0, 1));
    mesh.set_uv1(|_, _| Vec2::ONE);
    mesh.set_auxiliary(|_, _, _, _, row| row);
    mesh.recompute_tangents().unwrap();
    let before = mesh.clone();
    assert!(matches!(
        mesh.weld_vertices(1.),
        Err(GeometryGenError::DegenerateTriangle(0))
    ));
    assert_eq!(mesh.vertices, before.vertices);
    assert_eq!(mesh.indices, before.indices);
    assert_eq!(mesh.aux, before.aux);
    assert_eq!(mesh.uv1, before.uv1);
    assert_eq!(mesh.tangents, before.tangents);
    assert_eq!(mesh.face_groups, before.face_groups);
    assert_eq!(mesh.seams, before.seams);
}
