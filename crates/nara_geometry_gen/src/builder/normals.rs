use std::collections::HashMap;

use glam::DVec3;
use nara_asset_formats::model::{MeshAsset, MeshTopology};
use nara_core::Vec3;

use super::spatial::TriangleIndex;
use super::{
    Components, GeometryGenError, Invalid, MeshBuilder3d, Vertex3d, budget, default_aux, face,
    gather, merge_seams, orthogonal,
};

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

// Bound both dense V × P evaluation and overlapping BVH queries, even
// when the proxy has many draw ranges or overlapping faces.
const MAX_PROXIES: usize = 65_536;
const MAX_VISITS: usize = 32 * 1024 * 1024;
const MAX_TEMP_BYTES: usize = 512 * 1024 * 1024;

impl MeshBuilder3d {
    pub fn recompute_flat_normals(&mut self) -> crate::Result<()> {
        budget(self.indices.len(), self.indices.len())?;
        let mut vertices = Vec::new();
        vertices.try_reserve_exact(self.indices.len())?;
        for tri in self.indices.as_chunks::<3>().0 {
            let corners = self.triangle(tri);
            let normal = face(corners)?.normalize().as_vec3();
            vertices.extend(corners.map(|v| Vertex3d { normal, ..v }));
        }
        if vertices.is_empty() {
            return Err(Invalid("no triangles"));
        }
        let aux = gather(&self.aux, &self.indices)?;
        self.uv1 = gather(&self.uv1, &self.indices)?;
        self.aux = aux;
        self.vertices = vertices;
        self.sync_geometric_normals();
        self.seams.clear();
        for (i, index) in self.indices.iter_mut().enumerate() {
            *index = i as u32;
        }
        self.tangents = None;
        Ok(())
    }

    /// Area-weighted, preserving explicit UV and shading splits.
    pub fn recompute_smooth_normals(&mut self) -> crate::Result<()> {
        if self.indices.is_empty() {
            return Err(Invalid("no triangles"));
        }
        let mut sums = Vec::new();
        sums.try_reserve_exact(self.vertices.len())?;
        sums.resize(self.vertices.len(), DVec3::ZERO);
        let mut incident = Vec::new();
        incident.try_reserve_exact(self.vertices.len())?;
        incident.resize(self.vertices.len(), false);
        for tri in self.indices.as_chunks::<3>().0 {
            let cross = face(self.triangle(tri))?;
            for &i in tri {
                incident[i as usize] = true;
                sums[i as usize] += cross;
            }
        }
        merge_seams(
            &mut sums,
            self.seams.iter().map(|&(i, j)| (i as usize, j as usize)),
            |a, b| *a += b,
        )?;
        for ((n, used), vertex) in sums.iter_mut().zip(incident).zip(&self.vertices) {
            *n = if used {
                n.try_normalize().ok_or(Invalid("degenerate normal"))?
            } else {
                vertex.normal.as_dvec3()
            };
        }
        for (v, n) in self.vertices.iter_mut().zip(sums) {
            v.normal = n.as_vec3();
        }
        self.sync_geometric_normals();
        self.tangents = None;
        Ok(())
    }

    pub(super) fn sync_geometric_normals(&mut self) {
        if let Some(rows) = &mut self.aux {
            for (row, v) in rows.iter_mut().zip(&self.vertices) {
                if let Some(row) = row {
                    row.geo_normal = v.normal.to_array();
                }
            }
        }
    }

    fn check_transfer_storage(&self, faces: usize, limit: usize) -> crate::Result<()> {
        // Conservative peak per original vertex: staged streams, one mirrored
        // copy, tangent sums/charts, union-find and transient vector growth.
        let bytes = self
            .vertices
            .len()
            .saturating_mul(512)
            .saturating_add(self.indices.len().saturating_mul(3 * size_of::<u32>()))
            .saturating_add(self.seams.len().saturating_mul(64))
            .saturating_add(TriangleIndex::storage_bytes(faces))
            .saturating_add(faces * size_of::<([u32; 3], Vec3)>());
        if bytes > limit {
            return Err(GeometryGenError::Capacity("normal proxy temporary bytes"));
        }
        Ok(())
    }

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
            normals.push(super::face_cross(self.triangle(face)));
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
                        let angle = area_normal.length().atan2(left.dot(right));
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
        if proxies.len() > MAX_PROXIES {
            return Err(GeometryGenError::Capacity("normal proxy count"));
        }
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
            return self.restore_geometric_normals(MAX_TEMP_BYTES);
        }
        if self.vertices.len().saturating_mul(proxies.len()) > MAX_VISITS {
            return Err(GeometryGenError::Capacity("normal proxy visits"));
        }
        self.check_transfer_storage(0, MAX_TEMP_BYTES)?;
        self.transfer(blend, |point| {
            Ok(proxies
                .iter()
                .fold(Vec3::ZERO.as_dvec3(), |sum, proxy| {
                    let radii = proxy.radii.as_dvec3();
                    let local = (point.as_dvec3() - proxy.center.as_dvec3()) / radii;
                    let weight = (1.0 + (local.length() - 1.0).abs()).powi(-2);
                    sum + (local / radii).normalize_or_zero() * weight
                })
                .normalize_or_zero()
                .as_vec3())
        })
    }

    /// Transfers barycentrically interpolated normals at the closest point of the proxy mesh.
    /// A proxy with no normals uses its geometric face normals instead.
    pub fn transfer_normals_from_proxy_mesh(
        &mut self,
        proxy: &MeshAsset,
        blend: f32,
    ) -> Result<&mut Self, GeometryGenError> {
        self.transfer_proxy(proxy, blend, MAX_VISITS, MAX_TEMP_BYTES)
    }

    fn transfer_proxy(
        &mut self,
        proxy: &MeshAsset,
        blend: f32,
        mut visits: usize,
        bytes: usize,
    ) -> crate::Result<&mut Self> {
        let blend = checked_blend(blend)?;
        if proxy.topology() != MeshTopology::TriangleList {
            return Err(GeometryGenError::UnsupportedMesh);
        }
        if blend == 0.0 {
            return self.restore_geometric_normals(bytes);
        }
        let count = proxy.draw_index_ranges().try_fold(0usize, |count, range| {
            count
                .checked_add(range.len() / 3)
                .filter(|&n| n <= super::MAX_INDICES / 3)
                .ok_or(GeometryGenError::Capacity("normal proxy triangles"))
        })?;
        self.check_transfer_storage(count, bytes)?;
        let mut triangles = Vec::new();
        let mut faces = Vec::new();
        triangles.try_reserve_exact(count)?;
        faces.try_reserve_exact(count)?;
        for indices in proxy.draw_triangles() {
            let points = indices.map(|i| proxy.positions()[i as usize]);
            if let Some(normal) = crate::triangle::checked_area_normal(points) {
                triangles.push(points);
                faces.push((indices, normal.normalize().as_vec3()));
            }
        }
        if triangles.is_empty() {
            return Err(GeometryGenError::UnsupportedMesh);
        }
        let spatial = TriangleIndex::new(triangles)?;
        let normals = proxy.attributes().normals.as_deref();
        self.transfer(blend, |position| {
            let (face, weights) = spatial.closest(position, &mut visits)?;
            let (indices, geometric) = faces[face];
            Ok(normals.map_or(geometric, |normals| {
                indices
                    .into_iter()
                    .zip(weights)
                    .map(|(index, weight)| normals[index as usize] * weight as f32)
                    .sum::<Vec3>()
                    .normalize_or(geometric)
            }))
        })
    }

    fn restore_geometric_normals(&mut self, bytes: usize) -> crate::Result<&mut Self> {
        let Some(raw) = &self.aux else {
            return Ok(self);
        };
        if std::mem::size_of_val(raw.as_slice()) > bytes {
            return Err(GeometryGenError::Capacity("normal proxy temporary bytes"));
        }
        let Some(rows) = self.normalized_aux()? else {
            return Ok(self);
        };
        // Normalizing a matching pair can change its bits without changing
        // the tangent frame. Compare both representations before rebuilding.
        let changed = |i: usize| {
            let normal = self.vertices[i].normal.to_array();
            raw[i].is_some_and(|row| row.geo_normal != normal)
                && rows[i].is_some_and(|row| {
                    row.geo_normal != normal
                        && Vec3::from_array(row.geo_normal)
                            != self.vertices[i]
                                .normal
                                .as_dvec3()
                                .normalize_or_zero()
                                .as_vec3()
                })
        };
        let restore = |vertices: &mut [super::Vertex3d]| {
            for (v, row) in vertices.iter_mut().zip(&rows) {
                if let Some(row) = row {
                    v.normal = Vec3::from_array(row.geo_normal);
                }
            }
        };
        if (0..rows.len()).any(changed) {
            self.check_transfer_storage(0, bytes)?;
            let mut staged = self.try_clone()?;
            let mut preserved = staged.tangents.take();
            if let Some(tangents) = &mut preserved {
                for (i, tangent) in tangents.iter_mut().enumerate() {
                    if changed(i) {
                        *tangent = None;
                    }
                }
            }
            restore(&mut staged.vertices);
            staged.aux = Some(rows);
            staged.recompute_tangents_inner(preserved)?;
            *self = staged;
        } else {
            restore(&mut self.vertices);
            self.aux = Some(rows);
        }
        Ok(self)
    }

    fn transfer(
        &mut self,
        blend: f32,
        mut proxy_normal: impl FnMut(Vec3) -> crate::Result<Vec3>,
    ) -> crate::Result<&mut Self> {
        // Tangent regeneration may split mirrored charts and fail its own
        // vertex budget. Keep all streams private until that has succeeded.
        let mut staged = self.try_clone()?;
        let mut rows = self.normalized_aux()?.unwrap_or_default();
        if rows.is_empty() {
            rows.try_reserve_exact(self.vertices.len())?;
            rows.resize(self.vertices.len(), None);
        }
        for (vertex, row) in staged.vertices.iter_mut().zip(&mut rows) {
            let aux = row.get_or_insert_with(|| default_aux(vertex.normal));
            let geometric = Vec3::from_array(aux.geo_normal);
            let target = proxy_normal(vertex.position)?.normalize_or(geometric);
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
        staged.aux = Some(rows);
        staged.recompute_tangents()?;
        *self = staged;
        Ok(self)
    }

    pub(super) fn fill_missing_normals(&mut self) -> Result<(), GeometryGenError> {
        let mut sums = Vec::new();
        sums.try_reserve_exact(self.vertices.len())?;
        sums.resize(self.vertices.len(), Vec3::ZERO.as_dvec3());
        for face in self.indices.as_chunks::<3>().0 {
            let normal = super::face_cross(self.triangle(face));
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

#[cfg(test)]
mod tests {
    use super::*;
    use nara_core::{Mat4, Vec2};

    fn assert_unchanged(m: &MeshBuilder3d, before: &MeshBuilder3d) {
        assert_eq!(m.vertices, before.vertices);
        assert_eq!(m.indices, before.indices);
        assert_eq!(m.face_groups, before.face_groups);
        assert_eq!(m.aux, before.aux);
        assert_eq!(m.uv1, before.uv1);
        assert_eq!(m.tangents, before.tangents);
        assert_eq!(m.seams, before.seams);
    }

    #[test]
    fn zero_blend_without_aux_needs_no_storage() {
        let proxy = crate::plane(Vec2::ONE).unwrap();
        let mut m = MeshBuilder3d::from_mesh(&proxy).unwrap();
        let before = m.clone();
        m.transfer_proxy(&proxy, 0., 0, 0).unwrap();
        assert_unchanged(&m, &before);
        assert!(m.transfer_normals_from_ellipsoids(&[], 0.).is_err());
        let ellipsoid = EllipsoidNormalProxy3d {
            center: Vec3::ZERO,
            radii: Vec3::ONE,
        };
        m.vertices.resize(crate::MAX_VERTICES, m.vertices[0]);
        m.tangents = None;
        assert!(m.check_transfer_storage(0, MAX_TEMP_BYTES).is_err());
        m.transfer_normals_from_ellipsoids(&[ellipsoid], 0.)
            .unwrap();
        m.transfer_normals_from_proxy_mesh(&proxy, 0.).unwrap();
        assert!(m.aux.is_none());
        assert!(m.tangents.is_none());
    }

    #[test]
    fn zero_blend_only_charges_for_rows_until_tangents_change() {
        let proxy = crate::quad(Vec2::ONE).unwrap();
        let mut m = MeshBuilder3d::from_mesh(&proxy).unwrap();
        m.set_auxiliary(|_, _, _, _, row| row);
        let bytes = std::mem::size_of_val(m.aux.as_deref().unwrap());
        let before = m.clone();
        assert!(matches!(
            m.transfer_proxy(&proxy, 0., 0, bytes - 1),
            Err(GeometryGenError::Capacity(_))
        ));
        assert_unchanged(&m, &before);
        m.transfer_proxy(&proxy, 0., 0, bytes).unwrap();
        assert_unchanged(&m, &before);
        m.vertices[0].normal = Vec3::X;
        let before = m.clone();
        assert!(matches!(
            m.transfer_proxy(&proxy, 0., 0, bytes),
            Err(GeometryGenError::Capacity(_))
        ));
        assert_unchanged(&m, &before);
    }

    #[test]
    fn zero_blend_preserves_custom_tangent_for_matching_raw_normals() {
        let proxy = crate::quad(Vec2::ONE).unwrap();
        let mut m = MeshBuilder3d::from_mesh(&proxy).unwrap();
        for v in &mut m.vertices {
            v.normal = Vec3::new(0., 0., 0.99999);
        }
        m.set_auxiliary(|_, _, n, _, mut row| {
            row.geo_normal = n.to_array();
            row
        });
        let custom = nara_core::Vec4::new(-0., 1., 0., -1.);
        m.tangents.as_mut().unwrap().fill(Some(custom));
        m.transfer_normals_from_proxy_mesh(&proxy, 0.).unwrap();
        for t in m.tangents.unwrap() {
            assert_eq!(
                t.unwrap().to_array().map(f32::to_bits),
                custom.to_array().map(f32::to_bits)
            );
        }
    }

    #[test]
    fn proxy_limits_leave_every_stream_untouched() {
        let mut m = MeshBuilder3d::from_mesh(&crate::quad(Vec2::ONE).unwrap()).unwrap();
        m.set_uv1(|_, _| Vec2::Y);
        let before = m.clone();
        let proxy = crate::plane(Vec2::ONE).unwrap();
        // A two-face leaf consumes three visits per vertex. Fail after
        // transferring three vertices, then succeed with the exact budget.
        for (visits, bytes, expected) in [
            (11, MAX_TEMP_BYTES, "normal proxy visits"),
            (12, 1, "normal proxy temporary bytes"),
        ] {
            assert!(
                matches!(m.transfer_proxy(&proxy, 1., visits, bytes), Err(GeometryGenError::Capacity(reason)) if reason == expected)
            );
            assert_unchanged(&m, &before);
        }
        m.transfer_proxy(&proxy, 1., 12, MAX_TEMP_BYTES).unwrap();
        assert!(m.vertices.iter().all(|v| v.normal == Vec3::Y));
        let proxies = vec![
            EllipsoidNormalProxy3d {
                center: Vec3::ZERO,
                radii: Vec3::ONE
            };
            MAX_PROXIES + 1
        ];
        let before = m.clone();
        assert!(matches!(
            m.transfer_normals_from_ellipsoids(&proxies, 1.),
            Err(GeometryGenError::Capacity("normal proxy count"))
        ));
        assert_unchanged(&m, &before);
        while m.vertices.len() <= MAX_VISITS / MAX_PROXIES {
            m.push_vertex(Vec3::ZERO, Vec3::Z, Vec2::ZERO, None)
                .unwrap();
        }
        let before = m.clone();
        assert!(matches!(
            m.transfer_normals_from_ellipsoids(&proxies[..MAX_PROXIES], 1.),
            Err(GeometryGenError::Capacity("normal proxy visits"))
        ));
        assert_unchanged(&m, &before);
    }

    #[test]
    fn excessive_proxy_triangle_count_is_rejected_before_expansion() {
        use nara_asset_formats::model::{Indices, MeshAttributes};
        let proxy = MeshAsset::from_streams(
            vec![Vec3::ZERO],
            Indices::U16(vec![0; crate::MAX_INDICES + 3]),
            MeshAttributes::default(),
            MeshTopology::TriangleList,
            Vec::new(),
        )
        .unwrap();
        let mut m = MeshBuilder3d::from_mesh(&crate::quad(Vec2::ONE).unwrap()).unwrap();
        let before = m.clone();
        assert!(matches!(
            m.transfer_normals_from_proxy_mesh(&proxy, 1.),
            Err(GeometryGenError::Capacity("normal proxy triangles"))
        ));
        assert_unchanged(&m, &before);
    }

    #[test]
    fn geometric_normals_are_checked_before_restore_ao_or_transform() {
        let proxy = crate::plane(Vec2::ONE).unwrap();
        let mut m = MeshBuilder3d::from_mesh(&crate::quad(Vec2::ONE).unwrap()).unwrap();
        m.set_auxiliary(|i, _, _, _, mut row| {
            row.geo_normal = if i == 3 { [0.; 3] } else { [2., 2., 0.] };
            row
        });
        let before = m.clone();
        let mirror = Mat4::from_scale(Vec3::new(-2., 1., 1.));
        assert!(m.transfer_normals_from_proxy_mesh(&proxy, 0.).is_err());
        assert!(m.bake_vertex_ao(1.).is_err());
        assert!(m.transform(mirror).is_err());
        assert!(m.transform(Mat4::IDENTITY).is_err());
        assert_unchanged(&m, &before);
        m.set_auxiliary(|_, _, _, _, mut row| {
            row.geo_normal = [2., 2., 0.];
            row
        });
        let mut restored = m.clone();
        restored
            .transfer_normals_from_proxy_mesh(&proxy, 0.)
            .unwrap();
        assert!(restored.vertices.iter().all(|v| v.normal.is_normalized()));
        restored.build().unwrap();
        let mut ao = m.clone();
        ao.bake_vertex_ao(1.).unwrap();
        ao.build().unwrap();
        m.transform(mirror).unwrap();
        let expected = Vec3::new(-1., 2., 0.).normalize();
        assert!(
            m.build()
                .unwrap()
                .aux()
                .unwrap()
                .iter()
                .all(|row| Vec3::from_array(row.geo_normal).abs_diff_eq(expected, 1e-6))
        );
    }
}
