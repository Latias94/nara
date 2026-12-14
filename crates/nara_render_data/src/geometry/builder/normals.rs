use std::collections::BTreeMap;

use nara_asset::model::{MeshAsset, MeshTopology};
use nara_core::Vec3;

use super::spatial::TriangleIndex;
use super::{Components, MeshBuilder3d, MeshBuilderError, default_aux, orthogonalize};

/// Weighting used when averaging the normals in a connected smooth fan.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum NormalWeighting3d {
    #[default]
    Area,
    Angle,
}

/// An axis-aligned proxy volume in builder coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EllipsoidNormalProxy3d {
    pub center: Vec3,
    pub radii: Vec3,
}

impl MeshBuilder3d {
    /// Recomputes geometric and shading normals and splits hard edges. Adjacent corners share a
    /// smooth fan only when their edge is manifold and the face angle is within `crease_angle`
    /// radians. Existing UV and auxiliary splits remain intact.
    pub fn recompute_normals(
        &mut self,
        weighting: NormalWeighting3d,
        crease_angle: f32,
    ) -> Result<&mut Self, MeshBuilderError> {
        if !(0.0..=std::f32::consts::PI).contains(&crease_angle) {
            return Err(MeshBuilderError::InvalidInput(
                "crease angle must be in [0, pi]",
            ));
        }
        self.validate_faces()?;
        let position_key = |vertex: usize| {
            self.vertices[vertex]
                .position
                .to_array()
                .map(|value| if value == 0.0 { 0 } else { value.to_bits() })
        };
        let mut edge_corners = BTreeMap::new();
        let mut components = Components::new(self.faces.len() * 3);
        let mut normals = Vec::with_capacity(self.faces.len());
        for (face_id, face) in self.faces.iter().enumerate() {
            let [first, second, third] = self.positions(face).map(Vec3::as_dvec3);
            normals.push((second - first).cross(third - first));
            for (start, end) in [(0, 1), (1, 2), (2, 0)] {
                let keys = [
                    position_key(face.vertices[start]),
                    position_key(face.vertices[end]),
                ];
                let corners = [face_id * 3 + start, face_id * 3 + end];
                if keys[0] < keys[1] {
                    edge_corners
                        .entry(keys)
                        .or_insert_with(Vec::new)
                        .push((corners, true));
                } else {
                    edge_corners
                        .entry([keys[1], keys[0]])
                        .or_insert_with(Vec::new)
                        .push(([corners[1], corners[0]], false));
                }
            }
        }
        let minimum_dot = f64::from(crease_angle).cos() - 1e-12;
        for adjacent in edge_corners.values() {
            if let [(first, forward), (second, reverse)] = adjacent.as_slice()
                && forward != reverse
                && normals[first[0] / 3]
                    .normalize()
                    .dot(normals[second[0] / 3].normalize())
                    >= minimum_dot
            {
                components.join(first[0], second[0]);
                components.join(first[1], second[1]);
            }
        }
        let mut sums = vec![Vec3::ZERO.as_dvec3(); self.faces.len() * 3];
        for (face_id, face) in self.faces.iter().enumerate() {
            let positions = self.positions(face).map(Vec3::as_dvec3);
            let area_normal = normals[face_id];
            for corner in 0..3 {
                let contribution = match weighting {
                    NormalWeighting3d::Area => area_normal,
                    NormalWeighting3d::Angle => {
                        let left = positions[(corner + 1) % 3] - positions[corner];
                        let right = positions[(corner + 2) % 3] - positions[corner];
                        let angle = left.cross(right).length().atan2(left.dot(right));
                        area_normal.normalize() * angle
                    }
                };
                sums[components.root(face_id * 3 + corner)] += contribution;
            }
        }
        let mut vertices = Vec::new();
        let mut copies = BTreeMap::new();
        for (face_id, face) in self.faces.iter_mut().enumerate() {
            for (corner, source) in face.vertices.iter_mut().enumerate() {
                let root = components.root(face_id * 3 + corner);
                *source = *copies.entry((*source, root)).or_insert_with(|| {
                    let mut vertex = self.vertices[*source];
                    vertex.normal = sums[root]
                        .try_normalize()
                        .unwrap_or_else(|| normals[root / 3].normalize())
                        .as_vec3();
                    if let Some(aux) = &mut vertex.aux {
                        aux.geo_normal = vertex.normal.to_array();
                    }
                    let index = vertices.len();
                    vertices.push(vertex);
                    index
                });
            }
        }
        self.vertices = vertices;
        Ok(self.generate_tangents())
    }

    /// Generates an orthogonal UV0 tangent frame, splitting vertices on mirrored UV islands.
    /// Vertices without a usable UV gradient get a deterministic geometric fallback.
    pub fn generate_tangents(&mut self) -> &mut Self {
        let mut orientation = vec![0i8; self.vertices.len()];
        let mut mirrored = BTreeMap::new();
        let mut tangents = vec![[Vec3::ZERO.as_dvec3(); 2]; self.vertices.len()];
        for face in &mut self.faces {
            let [first, second, third] = face.vertices.map(|index| self.vertices[index]);
            let uv_ab = second.uv.as_dvec2() - first.uv.as_dvec2();
            let uv_ac = third.uv.as_dvec2() - first.uv.as_dvec2();
            let determinant = uv_ab.perp_dot(uv_ac);
            if determinant == 0.0 {
                continue;
            }
            let sign = if determinant > 0.0 { 1 } else { -1 };
            let ab = second.position.as_dvec3() - first.position.as_dvec3();
            let ac = third.position.as_dvec3() - first.position.as_dvec3();
            let tangent = ((ab * uv_ac.y - ac * uv_ab.y) / determinant).normalize_or_zero();
            let bitangent = ((ac * uv_ab.x - ab * uv_ac.x) / determinant).normalize_or_zero();
            for index in &mut face.vertices {
                if orientation[*index] == 0 {
                    orientation[*index] = sign;
                } else if orientation[*index] != sign {
                    *index = *mirrored.entry(*index).or_insert_with(|| {
                        let copy = self.vertices.len();
                        self.vertices.push(self.vertices[*index]);
                        tangents.push([Vec3::ZERO.as_dvec3(); 2]);
                        copy
                    });
                }
                tangents[*index][0] += tangent;
                tangents[*index][1] += bitangent;
            }
        }
        for (vertex, [tangent, bitangent]) in self.vertices.iter_mut().zip(tangents) {
            let tangent = orthogonalize(vertex.normal, tangent.normalize_or_zero().as_vec3());
            let negative = vertex.normal.cross(tangent).as_dvec3().dot(bitangent) < 0.0;
            vertex.tangent = tangent.extend(if negative { -1.0 } else { 1.0 });
        }
        self
    }

    /// Transfers smooth normals from overlapping proxy volumes in builder coordinates.
    /// Contributors are weighted by distance to their surface in normalized ellipsoid space.
    pub fn transfer_normals_from_ellipsoids(
        &mut self,
        proxies: &[EllipsoidNormalProxy3d],
        blend: f32,
    ) -> Result<&mut Self, MeshBuilderError> {
        let blend = checked_blend(blend)?;
        if proxies.is_empty()
            || proxies.iter().any(|proxy| {
                !proxy.center.is_finite()
                    || !proxy.radii.is_finite()
                    || proxy.radii.min_element() <= 0.0
            })
        {
            return Err(MeshBuilderError::InvalidInput(
                "invalid ellipsoid normal proxies",
            ));
        }
        if blend == 0.0 {
            self.restore_geometric_normals();
            return Ok(self);
        }
        self.transfer(blend, |point| {
            proxies
                .iter()
                .fold(Vec3::ZERO.as_dvec3(), |sum, proxy| {
                    let radii = proxy.radii.as_dvec3();
                    let local = (point.as_dvec3() - proxy.center.as_dvec3()) / radii;
                    let weight = (1.0 + (local.length() - 1.0).abs()).powi(-2);
                    sum + (local / radii).normalize_or_zero() * weight
                })
                .normalize_or_zero()
                .as_vec3()
        });
        Ok(self)
    }

    /// Transfers barycentrically interpolated normals at the closest point of the proxy mesh.
    /// A proxy with no normals uses its geometric face normals instead.
    pub fn transfer_normals_from_proxy_mesh(
        &mut self,
        proxy: &MeshAsset,
        blend: f32,
    ) -> Result<&mut Self, MeshBuilderError> {
        let blend = checked_blend(blend)?;
        if proxy.topology() != MeshTopology::TriangleList {
            return Err(MeshBuilderError::UnsupportedMesh);
        }
        if blend == 0.0 {
            self.restore_geometric_normals();
            return Ok(self);
        }
        let triangles = proxy
            .draw_triangles()
            .map(|indices| {
                let indices = indices.map(|index| index as usize);
                (indices.map(|index| proxy.positions()[index]), indices)
            })
            .filter(|(triangle, _)| {
                let [first, second, third] = triangle.map(Vec3::as_dvec3);
                (second - first).cross(third - first).length_squared() > 0.0
            })
            .collect::<Vec<_>>();
        if triangles.is_empty() {
            return Err(MeshBuilderError::UnsupportedMesh);
        }
        let spatial =
            TriangleIndex::new(triangles.iter().map(|(positions, _)| *positions).collect());
        let normals = proxy.attributes().normals.as_deref();
        self.transfer(blend, |position| {
            let (face, weights) = spatial.closest(position);
            let (triangle, indices) = triangles[face];
            let [first, second, third] = triangle.map(Vec3::as_dvec3);
            let geometric = (second - first).cross(third - first).normalize().as_vec3();
            normals.map_or(geometric, |normals| {
                indices
                    .into_iter()
                    .zip(weights)
                    .map(|(index, weight)| normals[index] * weight as f32)
                    .sum::<Vec3>()
                    .normalize_or(geometric)
            })
        });
        Ok(self)
    }

    fn restore_geometric_normals(&mut self) {
        let mut changed = false;
        for vertex in &mut self.vertices {
            if let Some(aux) = vertex.aux {
                let normal = Vec3::from_array(aux.geo_normal);
                changed |= vertex.normal != normal;
                vertex.normal = normal;
            }
        }
        if changed {
            self.generate_tangents();
        }
    }

    fn transfer(&mut self, blend: f32, mut proxy_normal: impl FnMut(Vec3) -> Vec3) {
        for vertex in &mut self.vertices {
            let aux = vertex.aux.get_or_insert_with(|| default_aux(vertex.normal));
            let geometric = Vec3::from_array(aux.geo_normal).normalize_or(vertex.normal);
            let target = proxy_normal(vertex.position).normalize_or(geometric);
            let dot = geometric.dot(target).clamp(-1.0, 1.0);
            vertex.normal = if blend == 1.0 {
                target
            } else if dot > 0.9999 {
                geometric.lerp(target, blend).normalize_or(geometric)
            } else {
                let along = orthogonalize(geometric, target);
                let (sin, cos) = (dot.acos() * blend).sin_cos();
                (geometric * cos + along * sin).normalize_or(geometric)
            };
        }
        self.generate_tangents();
    }

    pub(super) fn fill_missing_normals(&mut self) {
        let mut sums = vec![Vec3::ZERO.as_dvec3(); self.vertices.len()];
        for face in &self.faces {
            let [first, second, third] = self.positions(face).map(Vec3::as_dvec3);
            let normal = (second - first).cross(third - first);
            for &index in &face.vertices {
                sums[index] += normal;
            }
        }
        for (vertex, sum) in self.vertices.iter_mut().zip(sums) {
            vertex.normal = sum.try_normalize().map_or(Vec3::Y, |value| value.as_vec3());
            vertex.tangent = vertex.normal.any_orthonormal_vector().extend(1.0);
        }
    }
}

fn checked_blend(blend: f32) -> Result<f32, MeshBuilderError> {
    if blend.is_finite() {
        Ok(blend.clamp(0.0, 1.0))
    } else {
        Err(MeshBuilderError::InvalidInput(
            "nonfinite normal transfer blend",
        ))
    }
}
