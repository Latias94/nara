use nara_asset::model::{
    Indices, MeshAsset, MeshAttributes, MeshAuxVertex, MeshTopology, SubMeshRange,
};
use nara_core::{Affine3A, Mat4, Vec2, Vec3, Vec4};

use super::MeshBuilderError;

mod atlas;
mod normals;
mod primitives;
mod spatial;

pub use normals::{EllipsoidNormalProxy3d, NormalWeighting3d};
pub use primitives::{beveled_box, double_sided_card, ellipsoid};

/// Composes static triangle geometry independently of the GPU. Parts can use any of the
/// [`crate::geometry`] primitives or an imported, unskinned mesh. Build output is in ascending
/// material group order, with insertion order preserved within each group.
#[derive(Default)]
pub struct MeshBuilder3d {
    vertices: Vec<Vertex3d>,
    faces: Vec<Face>,
}

#[derive(Clone, Copy, PartialEq)]
struct Vertex3d {
    position: Vec3,
    normal: Vec3,
    tangent: Vec4,
    uv: Vec2,
    uv1: Option<Vec2>,
    color: Vec4,
    aux: Option<MeshAuxVertex>,
}

#[derive(Clone, Copy)]
struct Face {
    vertices: [usize; 3],
    group: u32,
}

/// A validated mesh and the material ID for each of its submeshes.
#[derive(Debug, Clone, PartialEq)]
pub struct BuiltMesh3d {
    pub mesh: MeshAsset,
    pub material_groups: Vec<u32>,
}

impl MeshBuilder3d {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Imports the drawn triangles, using their submesh ordinals as material IDs.
    pub fn from_mesh(mesh: &MeshAsset) -> Result<Self, MeshBuilderError> {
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
    ) -> Result<&mut Self, MeshBuilderError> {
        self.add_mesh_groups(mesh, transform, |_| material_group)
    }

    /// Appends a part with an explicit mapping from submesh ordinal to material group.
    /// Does not import skin or morph streams; those require a different deformation pipeline.
    pub fn add_mesh_groups(
        &mut self,
        mesh: &MeshAsset,
        transform: Affine3A,
        mut material_group: impl FnMut(usize) -> u32,
    ) -> Result<&mut Self, MeshBuilderError> {
        let attributes = mesh.attributes();
        if mesh.topology() != MeshTopology::TriangleList
            || attributes.skin.is_some()
            || !mesh.morph_targets().is_empty()
        {
            return Err(MeshBuilderError::UnsupportedMesh);
        }
        let mut part = Self::new();
        part.vertices.try_reserve_exact(mesh.positions().len())?;
        part.faces.try_reserve_exact(mesh.indices().len() / 3)?;
        part.vertices.extend(
            mesh.positions()
                .iter()
                .enumerate()
                .map(|(index, &position)| {
                    let normal = at(&attributes.normals, index).unwrap_or(Vec3::Y);
                    Vertex3d {
                        position,
                        normal,
                        tangent: at(&attributes.tangents, index)
                            .unwrap_or_else(|| normal.any_orthonormal_vector().extend(1.0)),
                        uv: at(&attributes.tex_coords_0, index).unwrap_or(Vec2::ZERO),
                        uv1: at(&attributes.tex_coords_1, index),
                        color: at(&attributes.colors, index).unwrap_or(Vec4::ONE),
                        aux: mesh.aux().map(|aux| aux[index]),
                    }
                }),
        );
        let mut triangles = mesh.draw_triangles();
        for (slot, range) in mesh.draw_index_ranges().enumerate() {
            let group = material_group(slot);
            part.faces.extend(
                triangles
                    .by_ref()
                    .take(range.len() / 3)
                    .map(|vertices| Face {
                        vertices: vertices.map(|index| index as usize),
                        group,
                    }),
            );
        }
        part.validate_faces()?;
        if attributes.normals.is_none() {
            part.fill_missing_normals();
        }
        if attributes.tangents.is_none() || attributes.normals.is_none() {
            part.generate_tangents();
        }
        self.merge_part(part, transform)
    }

    /// Merges a built-up part, retaining its group IDs and all per-vertex streams.
    pub fn merge(
        &mut self,
        part: Self,
        transform: Affine3A,
    ) -> Result<&mut Self, MeshBuilderError> {
        self.merge_part(part, transform)
    }

    fn merge_part(
        &mut self,
        mut part: Self,
        transform: Affine3A,
    ) -> Result<&mut Self, MeshBuilderError> {
        let wide = Mat4::from(transform).as_dmat4();
        let determinant = wide.determinant();
        if !wide.is_finite() || determinant == 0.0 {
            return Err(MeshBuilderError::InvalidInput(
                "singular or nonfinite part transform",
            ));
        }
        let normal_matrix = wide.inverse().transpose();
        let sign = determinant.signum() as f32;
        if transform != Affine3A::IDENTITY {
            for vertex in &mut part.vertices {
                vertex.position = wide.transform_point3(vertex.position.as_dvec3()).as_vec3();
                let normal = |value: Vec3| {
                    normal_matrix
                        .transform_vector3(value.as_dvec3())
                        .normalize()
                        .as_vec3()
                };
                vertex.normal = normal(vertex.normal);
                let tangent = wide
                    .transform_vector3(vertex.tangent.truncate().as_dvec3())
                    .normalize()
                    .as_vec3();
                vertex.tangent =
                    orthogonalize(vertex.normal, tangent).extend(vertex.tangent.w * sign);
                if let Some(aux) = &mut vertex.aux {
                    aux.geo_normal = normal(Vec3::from_array(aux.geo_normal)).to_array();
                }
                if !vertex.position.is_finite() || !vertex.normal.is_finite() {
                    return Err(MeshBuilderError::InvalidInput(
                        "part transform exceeds vertex precision",
                    ));
                }
            }
        }
        if sign < 0.0 {
            for face in &mut part.faces {
                face.vertices.swap(1, 2);
            }
        }
        part.validate_faces()?;
        let base = self.vertices.len();
        base.checked_add(part.vertices.len())
            .filter(|&count| u32::try_from(count).is_ok())
            .ok_or(MeshBuilderError::IndexLimit)?;
        self.faces
            .len()
            .checked_add(part.faces.len())
            .filter(|&count| count <= u32::MAX as usize / 3)
            .ok_or(MeshBuilderError::IndexLimit)?;
        self.vertices.try_reserve(part.vertices.len())?;
        self.faces.try_reserve(part.faces.len())?;
        self.vertices.append(&mut part.vertices);
        self.faces.extend(part.faces.into_iter().map(|face| Face {
            vertices: face.vertices.map(|index| base + index),
            ..face
        }));
        Ok(self)
    }

    /// Sets linear RGBA colors from the current vertex index and builder-space position.
    pub fn set_vertex_colors(&mut self, mut color: impl FnMut(usize, Vec3) -> Vec4) -> &mut Self {
        for (index, vertex) in self.vertices.iter_mut().enumerate() {
            vertex.color = color(index, vertex.position);
        }
        self
    }

    /// Sets primary UVs from the vertex index and position. Regenerates tangents and splits
    /// vertices shared by mirrored UV islands as needed.
    pub fn set_uv0(&mut self, mut uv: impl FnMut(usize, Vec3) -> Vec2) -> &mut Self {
        for (index, vertex) in self.vertices.iter_mut().enumerate() {
            vertex.uv = uv(index, vertex.position);
        }
        self.generate_tangents()
    }

    /// Sets secondary UVs from the current vertex index and builder-space position.
    pub fn set_uv1(&mut self, mut uv: impl FnMut(usize, Vec3) -> Vec2) -> &mut Self {
        for (index, vertex) in self.vertices.iter_mut().enumerate() {
            vertex.uv1 = Some(uv(index, vertex.position));
        }
        self
    }

    /// Sets auxiliary lanes from the vertex index, position, shading normal, UV0, and existing row.
    /// Missing rows start with the vertex normal as their geometric normal. Build validates rows.
    pub fn set_auxiliary(
        &mut self,
        mut value: impl FnMut(usize, Vec3, Vec3, Vec2, MeshAuxVertex) -> MeshAuxVertex,
    ) -> &mut Self {
        for (index, vertex) in self.vertices.iter_mut().enumerate() {
            vertex.aux = Some(value(
                index,
                vertex.position,
                vertex.normal,
                vertex.uv,
                vertex.aux.unwrap_or_else(|| default_aux(vertex.normal)),
            ));
        }
        self
    }

    pub fn build(self) -> Result<MeshAsset, MeshBuilderError> {
        self.build_with_material_groups().map(|built| built.mesh)
    }

    pub fn build_with_material_groups(mut self) -> Result<BuiltMesh3d, MeshBuilderError> {
        self.validate_faces()?;
        self.faces.sort_by_key(|face| face.group);
        let mut indices = Vec::new();
        indices.try_reserve_exact(self.faces.len() * 3)?;
        let mut groups = Vec::new();
        let mut ranges = Vec::new();
        for faces in self.faces.chunk_by(|left, right| left.group == right.group) {
            groups.push(faces[0].group);
            ranges.push(SubMeshRange {
                first_index: indices.len() as u32,
                index_count: (faces.len() * 3) as u32,
            });
            indices.extend(
                faces
                    .iter()
                    .flat_map(|face| face.vertices.map(|index| index as u32)),
            );
        }
        let mut attributes = MeshAttributes::default();
        let mut aux = None;
        if self.vertices.iter().any(|vertex| vertex.uv1.is_some()) {
            attributes.tex_coords_1 = Some(
                self.vertices
                    .iter()
                    .map(|vertex| vertex.uv1.unwrap_or(Vec2::ZERO))
                    .collect(),
            );
        }
        if self.vertices.iter().any(|vertex| vertex.color != Vec4::ONE) {
            attributes.colors = Some(self.vertices.iter().map(|vertex| vertex.color).collect());
        }
        if self.vertices.iter().any(|vertex| vertex.aux.is_some()) {
            aux = Some(
                self.vertices
                    .iter()
                    .map(|vertex| vertex.aux.unwrap_or_else(|| default_aux(vertex.normal)))
                    .collect(),
            );
        }
        attributes.normals = Some(self.vertices.iter().map(|vertex| vertex.normal).collect());
        attributes.tangents = Some(self.vertices.iter().map(|vertex| vertex.tangent).collect());
        attributes.tex_coords_0 = Some(self.vertices.iter().map(|vertex| vertex.uv).collect());
        let mesh = MeshAsset::from_streams(
            self.vertices
                .into_iter()
                .map(|vertex| vertex.position)
                .collect(),
            Indices::U32(indices),
            attributes,
            MeshTopology::TriangleList,
            ranges,
        )?
        .with_aux(aux)?;
        Ok(BuiltMesh3d {
            mesh,
            material_groups: groups,
        })
    }

    fn positions(&self, face: &Face) -> [Vec3; 3] {
        face.vertices.map(|index| self.vertices[index].position)
    }

    fn validate_faces(&self) -> Result<(), MeshBuilderError> {
        if self.faces.is_empty() {
            return Err(MeshBuilderError::UnsupportedMesh);
        }
        if u32::try_from(self.vertices.len()).is_err() || self.faces.len() > u32::MAX as usize / 3 {
            return Err(MeshBuilderError::IndexLimit);
        }
        for (index, face) in self.faces.iter().enumerate() {
            let [first, second, third] = self.positions(face).map(Vec3::as_dvec3);
            if (second - first).cross(third - first).length_squared() == 0.0 {
                return Err(MeshBuilderError::DegenerateTriangle(index));
            }
        }
        Ok(())
    }
}

fn at<T: Copy>(stream: &Option<Vec<T>>, index: usize) -> Option<T> {
    stream.as_ref().map(|values| values[index])
}

fn orthogonalize(normal: Vec3, tangent: Vec3) -> Vec3 {
    (tangent - normal * normal.dot(tangent))
        .try_normalize()
        .unwrap_or_else(|| normal.any_orthonormal_vector())
}

fn default_aux(normal: Vec3) -> MeshAuxVertex {
    MeshAuxVertex {
        geo_normal: normal.to_array(),
        ..MeshAuxVertex::default()
    }
}

struct Components(Vec<usize>);

impl Components {
    fn new(count: usize) -> Self {
        Self((0..count).collect())
    }

    fn root(&mut self, mut index: usize) -> usize {
        while self.0[index] != index {
            self.0[index] = self.0[self.0[index]];
            index = self.0[index];
        }
        index
    }

    fn join(&mut self, first: usize, second: usize) {
        let (first, second) = (self.root(first), self.root(second));
        self.0[first.max(second)] = first.min(second);
    }
}

fn edges(vertices: [usize; 3]) -> impl Iterator<Item = (usize, usize)> {
    [(0, 1), (1, 2), (2, 0)]
        .into_iter()
        .map(move |(start, end)| {
            if vertices[start] < vertices[end] {
                (start, end)
            } else {
                (end, start)
            }
        })
}
