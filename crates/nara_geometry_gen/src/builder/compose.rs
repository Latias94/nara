use super::{AppendStreams, MeshBuilder3d, Vertex3d, budget, default_aux};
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
    pub(super) fn extend(&mut self, mut other: Self) -> Result<()> {
        let base = self.vertices.len();
        let added = other.vertices.len();
        budget(
            base.saturating_add(added),
            self.indices.len().saturating_add(other.indices.len()),
        )?;
        if base == 0 {
            *self = other;
            return Ok(());
        }
        if added == 0 {
            return Ok(());
        }
        if self.tangents.is_some() && other.tangents.is_none() && !other.indices.is_empty() {
            other.recompute_tangents()?;
        } else if self.tangents.is_none() && other.tangents.is_some() && !self.indices.is_empty() {
            let mut staged = self.try_clone()?;
            staged.recompute_tangents()?;
            staged.extend(other)?;
            *self = staged;
            return Ok(());
        }
        let streams = self.reserve_append(&other)?;
        self.append_reserved(other, streams);
        Ok(())
    }

    pub(crate) fn reserve_append(&mut self, other: &Self) -> Result<AppendStreams> {
        let base = self.vertices.len();
        let added = other.vertices.len();
        budget(
            base.saturating_add(added),
            self.indices.len().saturating_add(other.indices.len()),
        )?;
        self.indices.try_reserve(other.indices.len())?;
        self.face_groups.try_reserve(other.face_groups.len())?;
        self.seams.try_reserve(other.seams.len())?;
        self.reserve_vertices(added)?;
        Ok(AppendStreams {
            uv1: missing_rows(&self.uv1, &other.uv1, base, added)?,
            aux: missing_rows(&self.aux, &other.aux, base, added)?,
            tangents: missing_rows(&self.tangents, &other.tangents, base, added)?,
        })
    }

    pub(crate) fn append_reserved(&mut self, other: Self, streams: AppendStreams) {
        let base = self.vertices.len();
        let added = other.vertices.len();
        if streams.uv1.is_some() {
            self.uv1 = streams.uv1;
        }
        if streams.aux.is_some() {
            self.aux = streams.aux;
        }
        if streams.tangents.is_some() {
            self.tangents = streams.tangents;
        }
        append_rows(&mut self.uv1, other.uv1, base, added);
        append_rows(&mut self.aux, other.aux, base, added);
        append_rows(&mut self.tangents, other.tangents, base, added);
        let base = base as u32;
        self.seams
            .extend(other.seams.into_iter().map(|(i, j)| (i + base, j + base)));
        self.vertices.extend(other.vertices);
        self.indices
            .extend(other.indices.into_iter().map(|i| i + base));
        self.face_groups.extend(other.face_groups);
    }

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

    /// Sets linear RGBA colors. Invalid input leaves all colors unchanged.
    pub fn set_vertex_colors(&mut self, color: impl FnMut(usize, Vec3) -> Vec4) -> &mut Self {
        let _ = self.try_set_vertex_colors(color);
        self
    }

    /// Atomically sets finite linear RGBA values in the inclusive unit interval.
    pub fn try_set_vertex_colors(
        &mut self,
        mut color: impl FnMut(usize, Vec3) -> Vec4,
    ) -> Result<&mut Self> {
        let mut colors = Vec::new();
        colors.try_reserve_exact(self.vertices.len())?;
        for (i, vertex) in self.vertices.iter().enumerate() {
            let value = color(i, vertex.position);
            if !super::valid_color(value) {
                return Err(Invalid("invalid linear color"));
            }
            colors.push(value);
        }
        for (vertex, value) in self.vertices.iter_mut().zip(colors) {
            vertex.color = Some(value);
        }
        Ok(self)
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

    /// Sets secondary UVs. Invalid input leaves the previous stream unchanged.
    pub fn set_uv1(&mut self, uv: impl FnMut(usize, Vec3) -> Vec2) -> &mut Self {
        let _ = self.try_set_uv1(uv);
        self
    }

    /// Atomically sets finite secondary UVs, including coordinates outside the unit square.
    pub fn try_set_uv1(&mut self, mut uv: impl FnMut(usize, Vec3) -> Vec2) -> Result<&mut Self> {
        let mut rows = Vec::new();
        rows.try_reserve_exact(self.vertices.len())?;
        for (i, vertex) in self.vertices.iter().enumerate() {
            let value = uv(i, vertex.position);
            if !value.is_finite() {
                return Err(Invalid("non-finite UV"));
            }
            rows.push(Some(value));
        }
        self.uv1 = Some(rows);
        Ok(self)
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
        self.finish_material_groups()
    }

    pub(super) fn finish_material_groups(mut self) -> Result<BuiltMesh3d> {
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

fn missing_rows<T>(
    dest: &Option<Vec<Option<T>>>,
    source: &Option<Vec<Option<T>>>,
    base: usize,
    added: usize,
) -> Result<Option<Vec<Option<T>>>> {
    if dest.is_some() || source.is_none() {
        return Ok(None);
    }
    let mut rows = Vec::new();
    rows.try_reserve_exact(base + added)?;
    rows.resize_with(base, || None);
    Ok(Some(rows))
}
fn append_rows<T>(
    dest: &mut Option<Vec<Option<T>>>,
    src: Option<Vec<Option<T>>>,
    base: usize,
    added: usize,
) {
    if let Some(rows) = src {
        dest.as_mut().unwrap().extend(rows);
    } else if let Some(rows) = dest {
        rows.resize_with(base + added, || None);
    }
}
