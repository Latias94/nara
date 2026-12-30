use super::{MeshBuilder3d, Vertex3d, budget, default_aux};
use crate::{GeometryGenError, Invalid, Result};
use nara_asset_formats::model::{Indices, MeshAsset, MeshAuxVertex, MeshTopology, SubMeshRange};
use nara_core::{Affine3A, Vec2, Vec3, Vec4};

/// A validated mesh and the material ID for each of its submeshes.
#[derive(Debug, Clone, PartialEq)]
pub struct BuiltMesh3d {
    pub mesh: MeshAsset,
    pub material_groups: Vec<u32>,
}

impl MeshBuilder3d {
    /// Imports the drawn triangles, using their submesh ordinals as material IDs.
    pub fn from_mesh(mesh: &MeshAsset) -> Result<Self> {
        let mut builder = Self::new();
        builder.add_mesh_groups(mesh, Affine3A::IDENTITY, |slot| slot as u32)?;
        Ok(builder)
    }

    /// Appends a transformed mesh, assigning all of its drawn triangles to one material group.
    pub fn add_mesh(
        &mut self,
        mesh: &MeshAsset,
        transform: Affine3A,
        material_group: u32,
    ) -> Result<&mut Self> {
        self.add_mesh_groups(mesh, transform, |_| material_group)
    }

    /// Appends a part with an explicit mapping from submesh ordinal to material group.
    /// Does not import skin or morph streams; those require a different deformation pipeline.
    pub fn add_mesh_groups(
        &mut self,
        mesh: &MeshAsset,
        transform: Affine3A,
        mut material_group: impl FnMut(usize) -> u32,
    ) -> Result<&mut Self> {
        let attributes = mesh.attributes();
        if mesh.topology() != MeshTopology::TriangleList
            || attributes.skin.is_some()
            || !mesh.morph_targets().is_empty()
        {
            return Err(GeometryGenError::UnsupportedMesh);
        }
        let count = mesh.positions().len();
        let drawn = mesh
            .draw_index_ranges()
            .try_fold(0usize, |sum, range| sum.checked_add(range.len()))
            .ok_or(GeometryGenError::IndexLimit)?;
        budget(
            self.vertices.len().saturating_add(count),
            self.indices.len().saturating_add(drawn),
        )?;
        let mut part = Self::new();
        part.vertices.try_reserve_exact(count)?;
        part.indices.try_reserve_exact(drawn)?;
        part.face_groups.try_reserve_exact(drawn / 3)?;
        for (i, &position) in mesh.positions().iter().enumerate() {
            part.vertices.push(Vertex3d {
                position,
                normal: attributes.normals.as_ref().map_or(Vec3::Y, |v| v[i]),
                uv: attributes
                    .tex_coords_0
                    .as_ref()
                    .map_or(Vec2::ZERO, |v| v[i]),
                color: attributes.colors.as_ref().map(|v| v[i]),
            });
        }
        part.uv1 = copy_rows(attributes.tex_coords_1.as_deref())?;
        part.aux = copy_rows(mesh.aux())?;
        for (slot, range) in mesh.draw_index_ranges().enumerate() {
            part.face_groups
                .extend(std::iter::repeat_n(material_group(slot), range.len() / 3));
        }
        part.indices.extend(mesh.draw_triangles().flatten());
        part.validate_faces()?;
        if attributes.normals.is_none() {
            part.fill_missing_normals()?;
        } else {
            part.tangents = copy_rows(attributes.tangents.as_deref())?;
        }
        part.ensure_tangents()?;
        self.merge(part, transform)
    }

    /// Merges a built-up part, retaining its group IDs and per-vertex streams.
    pub fn merge(&mut self, mut part: Self, transform: Affine3A) -> Result<&mut Self> {
        part.transform(transform.into())?;
        self.extend(part)?;
        Ok(self)
    }

    /// Sets linear RGBA colors from the current vertex index and builder-space position.
    pub fn set_vertex_colors(&mut self, mut color: impl FnMut(usize, Vec3) -> Vec4) -> &mut Self {
        for (index, vertex) in self.vertices.iter_mut().enumerate() {
            vertex.color = Some(color(index, vertex.position));
        }
        self
    }

    /// Sets primary UVs from the vertex index and position. Regenerates tangents and splits
    /// vertices shared by mirrored UV islands as needed.
    /// On error the mesh stays unchanged. Use [Self::try_set_uv0] to receive the error.
    pub fn set_uv0(&mut self, uv: impl FnMut(usize, Vec3) -> Vec2) -> &mut Self {
        let _ = self.try_set_uv0(uv);
        self
    }

    /// Atomically replaces UVs and regenerates tangent charts within the mesh budget.
    pub fn try_set_uv0(&mut self, mut uv: impl FnMut(usize, Vec3) -> Vec2) -> Result<&mut Self> {
        let mut staged = self.try_clone()?;
        for (index, vertex) in staged.vertices.iter_mut().enumerate() {
            let value = uv(index, vertex.position);
            if !value.is_finite() {
                return Err(Invalid("non-finite UV"));
            }
            vertex.uv = value;
        }
        staged.seams.clear();
        if !staged.indices.is_empty() {
            staged.recompute_tangents()?;
        }
        *self = staged;
        Ok(self)
    }

    /// Sets secondary UVs from the current vertex index and builder-space position.
    pub fn set_uv1(&mut self, mut uv: impl FnMut(usize, Vec3) -> Vec2) -> &mut Self {
        self.uv1 = Some(
            self.vertices
                .iter()
                .enumerate()
                .map(|(i, v)| Some(uv(i, v.position)))
                .collect(),
        );
        self
    }

    /// Sets auxiliary lanes from the vertex index, position, shading normal, UV0, and existing row.
    /// Missing rows start with the vertex normal as their geometric normal. Build validates rows.
    pub fn set_auxiliary(
        &mut self,
        mut value: impl FnMut(usize, Vec3, Vec3, Vec2, MeshAuxVertex) -> MeshAuxVertex,
    ) -> &mut Self {
        let rows = self
            .aux
            .get_or_insert_with(|| vec![None; self.vertices.len()]);
        for (index, (vertex, row)) in self.vertices.iter().zip(rows).enumerate() {
            *row = Some(value(
                index,
                vertex.position,
                vertex.normal,
                vertex.uv,
                row.unwrap_or_else(|| default_aux(vertex.normal)),
            ));
        }
        self
    }

    /// Emits ascending material groups, preserving insertion order within each group.
    pub fn build_with_material_groups(mut self) -> Result<BuiltMesh3d> {
        self.validate_faces()?;
        self.ensure_tangents()?;
        let mut material_groups = Vec::new();
        let mut ranges = Vec::new();
        // Most imports are already grouped. Only interleaved parts need a permutation.
        if !self.face_groups.is_sorted() {
            let mut order: Vec<_> = (0..self.face_groups.len()).collect();
            order.sort_by_key(|&i| self.face_groups[i]);
            let mut indices = Vec::new();
            indices.try_reserve_exact(self.indices.len())?;
            for &face in &order {
                indices.extend_from_slice(&self.indices[face * 3..face * 3 + 3]);
            }
            self.indices = indices;
            self.face_groups = order.into_iter().map(|i| self.face_groups[i]).collect();
        }
        let mut first_index = 0;
        for group in self.face_groups.chunk_by(|a, b| a == b) {
            material_groups.push(group[0]);
            let index_count = (group.len() * 3) as u32;
            ranges.push(SubMeshRange {
                first_index,
                index_count,
            });
            first_index += index_count;
        }
        let attributes = self.attributes();
        let aux = self.aux.map(|rows| {
            rows.into_iter()
                .zip(&self.vertices)
                .map(|(row, vertex)| row.unwrap_or_else(|| default_aux(vertex.normal)))
                .collect()
        });
        let mesh = MeshAsset::from_streams(
            self.vertices.into_iter().map(|v| v.position).collect(),
            Indices::U32(self.indices),
            attributes,
            MeshTopology::TriangleList,
            ranges,
        )?
        .with_aux(aux)?;
        Ok(BuiltMesh3d {
            mesh,
            material_groups,
        })
    }
}

fn copy_rows<T: Copy>(rows: Option<&[T]>) -> Result<Option<Vec<Option<T>>>> {
    let Some(rows) = rows else { return Ok(None) };
    let mut values = Vec::new();
    values.try_reserve_exact(rows.len())?;
    values.extend(rows.iter().copied().map(Some));
    Ok(Some(values))
}
