use std::collections::HashMap;

use nara_asset_formats::model::{MeshAsset, MeshTopology};
use nara_core::Vec3;

use super::spatial::TriangleIndex;
use super::{Components, GeometryGenError, MeshBuilder3d, default_aux, orthogonal};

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
    ) -> Result<&mut Self, GeometryGenError> {
        if !(0.0..=std::f32::consts::PI).contains(&crease_angle) {
            return Err(GeometryGenError::InvalidParameter(
                "crease angle must be in [0, pi]",
            ));
        }
        self.validate_faces()?;
        let position_key = |vertex: u32| {
            self.vertices[vertex as usize]
                .position
                .to_array()
                .map(|value| if value == 0.0 { 0 } else { value.to_bits() })
        };
        let mut edge_corners = HashMap::new();
        let mut components = Components::new(self.indices.len())?;
        let mut normals = Vec::new();
        normals.try_reserve_exact(self.face_groups.len())?;
        for (face_id, face) in self.indices.as_chunks::<3>().0.iter().enumerate() {
            let [first, second, third] =
                face.map(|i| self.vertices[i as usize].position.as_dvec3());
            normals.push((second - first).cross(third - first));
            for (start, end) in [(0, 1), (1, 2), (2, 0)] {
                let keys = [position_key(face[start]), position_key(face[end])];
                let corners = [face_id * 3 + start, face_id * 3 + end];
                let (edge, corners, forward) = if keys[0] < keys[1] {
                    (keys, corners, true)
                } else {
                    ([keys[1], keys[0]], [corners[1], corners[0]], false)
                };
                edge_corners.try_reserve(1)?;
                let adjacent = edge_corners.entry(edge).or_insert_with(Vec::new);
                adjacent.try_reserve(1)?;
                adjacent.push((corners, forward));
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
        let mut sums = Vec::new();
        sums.try_reserve_exact(self.indices.len())?;
        sums.resize(self.indices.len(), Vec3::ZERO.as_dvec3());
        for (face_id, face) in self.indices.as_chunks::<3>().0.iter().enumerate() {
            let positions = face.map(|i| self.vertices[i as usize].position.as_dvec3());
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
        let mut staged = self.try_clone()?;
        let roots =
            staged.split_by_component((0..self.indices.len()).map(|i| components.root(i)))?;
        for (vertex, root) in staged.vertices.iter_mut().zip(roots) {
            vertex.normal = sums[root]
                .try_normalize()
                .unwrap_or_else(|| normals[root / 3].normalize())
                .as_vec3();
        }
        staged.sync_geometric_normals();
        staged.recompute_tangents()?;
        *self = staged;
        Ok(self)
    }

    /// Transfers smooth normals from overlapping proxy volumes in builder coordinates.
    /// Contributors are weighted by distance to their surface in normalized ellipsoid space.
    pub fn transfer_normals_from_ellipsoids(
        &mut self,
        proxies: &[EllipsoidNormalProxy3d],
        blend: f32,
    ) -> Result<&mut Self, GeometryGenError> {
        let blend = checked_blend(blend)?;
        if proxies.is_empty()
            || proxies.iter().any(|proxy| {
                !proxy.center.is_finite()
                    || !proxy.radii.is_finite()
                    || proxy.radii.min_element() <= 0.0
            })
        {
            return Err(GeometryGenError::InvalidParameter(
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
    ) -> Result<&mut Self, GeometryGenError> {
        let blend = checked_blend(blend)?;
        if proxy.topology() != MeshTopology::TriangleList {
            return Err(GeometryGenError::UnsupportedMesh);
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
            return Err(GeometryGenError::UnsupportedMesh);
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
        let Some(rows) = &self.aux else {
            return;
        };
        let mut changed = false;
        for (vertex, row) in self.vertices.iter_mut().zip(rows) {
            if let Some(aux) = row {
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
        let rows = self
            .aux
            .get_or_insert_with(|| vec![None; self.vertices.len()]);
        for (vertex, row) in self.vertices.iter_mut().zip(rows) {
            let aux = row.get_or_insert_with(|| default_aux(vertex.normal));
            let geometric = Vec3::from_array(aux.geo_normal).normalize_or(vertex.normal);
            let target = proxy_normal(vertex.position).normalize_or(geometric);
            let dot = geometric.dot(target).clamp(-1.0, 1.0);
            vertex.normal = if blend == 1.0 {
                target
            } else if dot > 0.9999 {
                geometric.lerp(target, blend).normalize_or(geometric)
            } else {
                let along = orthogonal(geometric, target);
                let (sin, cos) = (dot.acos() * blend).sin_cos();
                (geometric * cos + along * sin).normalize_or(geometric)
            };
        }
        self.generate_tangents();
    }

    pub(super) fn fill_missing_normals(&mut self) -> Result<(), GeometryGenError> {
        let mut sums = Vec::new();
        sums.try_reserve_exact(self.vertices.len())?;
        sums.resize(self.vertices.len(), Vec3::ZERO.as_dvec3());
        for face in self.indices.as_chunks::<3>().0 {
            let [first, second, third] =
                face.map(|i| self.vertices[i as usize].position.as_dvec3());
            let normal = (second - first).cross(third - first);
            for &index in face {
                sums[index as usize] += normal;
            }
        }
        for (vertex, sum) in self.vertices.iter_mut().zip(sums) {
            vertex.normal = sum.try_normalize().map_or(Vec3::Y, |value| value.as_vec3());
        }
        Ok(())
    }
}

fn checked_blend(blend: f32) -> Result<f32, GeometryGenError> {
    if blend.is_finite() {
        Ok(blend.clamp(0.0, 1.0))
    } else {
        Err(GeometryGenError::InvalidParameter(
            "nonfinite normal transfer blend",
        ))
    }
}
