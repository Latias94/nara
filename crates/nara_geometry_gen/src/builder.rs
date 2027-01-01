//! Indexed CCW triangles. Edges are smooth where vertices are shared.
mod atlas;
#[cfg(test)]
mod budget_tests;
mod compose;
mod normals;
mod primitives;
mod seams;
mod spatial;
mod tangents;

use seams::{Components, edges, merge_seams};
pub(crate) use tangents::{face_tangent, orthogonal};

use crate::{GeometryGenError, Invalid, MeshAuxVertex, Result};
use glam::DVec3;
use nara_asset_formats::model::{MeshAsset, MeshAttributes};
use nara_core::{Mat4, Vec2, Vec3, Vec4};

pub use compose::BuiltMesh3d;
pub use normals::{EllipsoidNormalProxy3d, NormalWeighting3d};
pub use primitives::{beveled_box, double_sided_card, ellipsoid};

pub const MAX_VERTICES: usize = 1 << 20;
pub const MAX_INDICES: usize = 6 * MAX_VERTICES;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Vertex3d {
    pub position: Vec3,
    pub normal: Vec3,
    pub uv: Vec2,
    /// Linear RGBA. Uncolored vertices default to white in mixed meshes.
    pub color: Option<Vec4>,
}

impl From<(Vec3, Vec3, Vec2)> for Vertex3d {
    fn from((position, normal, uv): (Vec3, Vec3, Vec2)) -> Self {
        Self {
            position,
            normal,
            uv,
            color: None,
        }
    }
}

/// Composes procedural and imported static triangles with optional vertex streams.
#[derive(Debug, Clone, Default)]
pub struct MeshBuilder3d {
    pub(crate) vertices: Vec<Vertex3d>,
    pub(crate) indices: Vec<u32>,
    // One entry per triangle. Procedural faces belong to group zero.
    pub(crate) face_groups: Vec<u32>,
    pub(crate) uv1: Option<Vec<Option<Vec2>>>,
    pub(crate) aux: Option<Vec<Option<MeshAuxVertex>>>,
    pub(crate) tangents: Option<Vec<Option<Vec4>>>,
    // (representative, duplicate), ordered so a corner merges along U before V.
    pub(crate) seams: Vec<(u32, u32)>,
}

pub(crate) fn budget(vertices: usize, indices: usize) -> Result<()> {
    index_budget(vertices, indices)?;
    if vertices > MAX_VERTICES || indices > MAX_INDICES {
        return Err(GeometryGenError::Capacity("runtime mesh"));
    }
    Ok(())
}

fn index_budget(vertices: usize, indices: usize) -> Result<()> {
    if u32::try_from(vertices).is_err() || u32::try_from(indices).is_err() {
        return Err(GeometryGenError::IndexLimit);
    }
    Ok(())
}

pub(crate) fn grid_budget(cols: u32, rows: u32) -> Result<()> {
    if cols == 0 || rows == 0 || cols as usize >= MAX_VERTICES || rows as usize >= MAX_VERTICES {
        return Err(Invalid("invalid grid resolution"));
    }
    let (w, h) = (cols as usize, rows as usize);
    budget(
        (w + 1).saturating_mul(h + 1),
        w.saturating_mul(h).saturating_mul(6),
    )
}

pub(crate) fn unit(v: Vec3) -> Result<Vec3> {
    v.try_normalize()
        .filter(|n| n.is_normalized())
        .ok_or(Invalid("degenerate or non-finite direction"))
}

pub(crate) fn face_cross(corners: [Vertex3d; 3]) -> DVec3 {
    crate::triangle::area_normal(corners.map(|v| v.position))
}

pub(crate) fn face(corners: [Vertex3d; 3]) -> Result<DVec3> {
    crate::triangle::checked_area_normal(corners.map(|v| v.position))
        .ok_or(Invalid("degenerate or non-finite face"))
}

fn valid_color(c: Vec4) -> bool {
    c.is_finite() && c.min_element() >= 0. && c.max_element() <= 1.
}

impl MeshBuilder3d {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn vertices(&self) -> &[Vertex3d] {
        &self.vertices
    }

    pub fn indices(&self) -> &[u32] {
        &self.indices
    }

    pub fn face_groups(&self) -> &[u32] {
        &self.face_groups
    }

    pub fn bounds(&self) -> Option<(Vec3, Vec3)> {
        let p = self.vertices.first()?.position;
        Some(self.vertices.iter().fold((p, p), |(lo, hi), v| {
            (lo.min(v.position), hi.max(v.position))
        }))
    }

    pub fn push_vertex(
        &mut self,
        position: Vec3,
        normal: Vec3,
        uv: Vec2,
        color: Option<Vec4>,
    ) -> Result<u32> {
        let index = self.vertices.len();
        budget(index + 1, self.indices.len())?;
        if !position.is_finite() || !uv.is_finite() || color.is_some_and(|c| !valid_color(c)) {
            return Err(Invalid("invalid position, UV or linear color"));
        }
        self.reserve_vertices(1)?;
        self.vertices.push(Vertex3d {
            position,
            normal: unit(normal)?,
            uv,
            color,
        });
        if let Some(rows) = &mut self.tangents {
            rows.push(None);
        }
        if let Some(rows) = &mut self.uv1 {
            rows.push(None);
        }
        if let Some(rows) = &mut self.aux {
            rows.push(None);
        }
        Ok(index as u32)
    }

    pub(crate) fn triangle(&self, tri: &[u32]) -> [Vertex3d; 3] {
        [0, 1, 2].map(|i| self.vertices[tri[i] as usize])
    }

    fn push_faces(&mut self, indices: &[u32]) -> Result<()> {
        budget(self.vertices.len(), self.indices.len() + indices.len())?;
        if indices.iter().any(|&i| i as usize >= self.vertices.len()) {
            return Err(Invalid("index out of bounds"));
        }
        for tri in indices.as_chunks::<3>().0 {
            face(self.triangle(tri))?;
        }
        self.indices.try_reserve(indices.len())?;
        self.face_groups.try_reserve(indices.len() / 3)?;
        self.indices.extend_from_slice(indices);
        self.face_groups.resize(self.indices.len() / 3, 0);
        if let Some(rows) = &mut self.tangents {
            for &i in indices {
                rows[i as usize] = None;
            }
        }
        Ok(())
    }

    pub fn push_triangle(&mut self, a: u32, b: u32, c: u32) -> Result<()> {
        self.push_faces(&[a, b, c])
    }

    /// Vertices follow the perimeter counterclockwise as seen from outside.
    pub fn push_quad(&mut self, a: u32, b: u32, c: u32, d: u32) -> Result<()> {
        self.push_faces(&[a, b, c, a, c, d])
    }

    /// Cell counts. The callback receives inclusive integer coordinates, X first.
    pub fn push_grid<V: Into<Vertex3d>>(
        &mut self,
        cols: u32,
        rows: u32,
        mut vertex_fn: impl FnMut(u32, u32) -> V,
    ) -> Result<()> {
        grid_budget(cols, rows)?;
        budget(
            self.vertices.len() + ((cols + 1) * (rows + 1)) as usize,
            self.indices.len() + (cols * rows * 6) as usize,
        )?;
        let mut grid = Self::new();
        for y in 0..=rows {
            for x in 0..=cols {
                let v = vertex_fn(x, y).into();
                let i = grid.push_vertex(v.position, v.normal, v.uv, v.color)?;
                if x > 0 && y > 0 {
                    grid.push_quad(i - cols - 2, i - cols - 1, i, i - 1)?;
                }
            }
        }
        self.extend(grid)
    }

    fn reserve_vertices(&mut self, added: usize) -> Result<()> {
        self.vertices.try_reserve(added)?;
        if let Some(rows) = &mut self.uv1 {
            rows.try_reserve(added)?;
        }
        if let Some(rows) = &mut self.aux {
            rows.try_reserve(added)?;
        }
        if let Some(rows) = &mut self.tangents {
            rows.try_reserve(added)?;
        }
        Ok(())
    }
    fn try_clone(&self) -> Result<Self> {
        Ok(Self {
            vertices: try_copy(&self.vertices)?,
            indices: try_copy(&self.indices)?,
            face_groups: try_copy(&self.face_groups)?,
            seams: try_copy(&self.seams)?,
            uv1: self.uv1.as_deref().map(try_copy).transpose()?,
            aux: self.aux.as_deref().map(try_copy).transpose()?,
            tangents: self.tangents.as_deref().map(try_copy).transpose()?,
        })
    }

    pub fn append_mesh(&mut self, other: &Self, transform: Mat4) -> Result<()> {
        budget(
            self.vertices.len() + other.vertices.len(),
            self.indices.len() + other.indices.len(),
        )?;
        let mut part = other.try_clone()?;
        part.transform(transform)?;
        self.extend(part)
    }

    pub fn transform(&mut self, m: Mat4) -> Result<()> {
        let det = crate::triangle::checked_affine_determinant(&m)
            .ok_or(Invalid("expected an invertible affine transform"))?;
        let wide = m.as_dmat4();
        let mut aux = self.normalized_aux()?;
        if m == Mat4::IDENTITY {
            self.aux = aux;
            return Ok(());
        }
        // The cofactor matrix is det * inverse-transpose. Normalization
        // removes its scale, so avoid dividing by a second, rounded determinant.
        let [x, y, z] = [wide.x_axis, wide.y_axis, wide.z_axis].map(|v| v.truncate());
        let normals = glam::DMat3::from_cols(y.cross(z), z.cross(x), x.cross(y));
        let normal = |n: Vec3| ((normals * n.as_dvec3()).normalize() * det.signum()).as_vec3();
        let mut vertices = try_copy(&self.vertices)?;
        for v in &mut vertices {
            v.position = wide.transform_point3(v.position.as_dvec3()).as_vec3();
            v.normal = normal(v.normal);
        }
        self.validate_vertices(&vertices)?;
        for row in aux.iter_mut().flatten().flatten() {
            let transformed = normal(Vec3::from_array(row.geo_normal));
            if !transformed.is_normalized() {
                return Err(Invalid("invalid transformed geometric normal"));
            }
            row.geo_normal = transformed.to_array();
        }
        self.aux = aux;
        self.vertices = vertices;
        if det < 0. {
            self.reverse_triangles();
        }
        if let Some(tangents) = &mut self.tangents {
            for (slot, v) in tangents.iter_mut().zip(&self.vertices) {
                if let Some(t) = slot {
                    let direction = wide
                        .transform_vector3(t.truncate().as_dvec3())
                        .normalize()
                        .as_vec3();
                    *t = orthogonal(v.normal, direction).extend(t.w * det.signum() as f32);
                }
            }
        }
        Ok(())
    }

    fn normalized_aux(&self) -> Result<Option<Vec<Option<MeshAuxVertex>>>> {
        let mut rows = self.aux.as_deref().map(try_copy).transpose()?;
        for row in rows.iter_mut().flatten().flatten() {
            row.geo_normal = Vec3::from_array(row.geo_normal)
                .as_dvec3()
                .try_normalize()
                .ok_or(Invalid("invalid geometric normal"))?
                .as_vec3()
                .to_array();
        }
        Ok(rows)
    }

    pub(crate) fn replace_vertices(&mut self, vertices: Vec<Vertex3d>) -> Result<()> {
        self.validate_vertices(&vertices)?;
        self.vertices = vertices;
        self.tangents = None;
        Ok(())
    }

    fn validate_vertices(&self, vertices: &[Vertex3d]) -> Result<()> {
        if vertices
            .iter()
            .any(|v| !v.position.is_finite() || !v.normal.is_finite() || !v.uv.is_finite())
        {
            return Err(Invalid("non-finite vertex"));
        }
        validate_triangles(vertices, &self.indices)
    }

    fn validate_faces(&self) -> Result<()> {
        if self.indices.is_empty() {
            return Err(GeometryGenError::UnsupportedMesh);
        }
        validate_triangles(&self.vertices, &self.indices)
    }

    fn reverse_triangles(&mut self) {
        for tri in self.indices.as_chunks_mut::<3>().0 {
            tri.swap(1, 2);
        }
    }

    pub fn flip_winding(&mut self) {
        self.reverse_triangles();
        self.tangents = None;
        if let Some(rows) = &mut self.aux {
            for row in rows.iter_mut().flatten() {
                row.geo_normal = row.geo_normal.map(|x| -x);
            }
        }
        for v in &mut self.vertices {
            v.normal = -v.normal;
        }
    }

    fn attributes(&mut self) -> MeshAttributes {
        let colors = self.vertices.iter().any(|v| v.color.is_some()).then(|| {
            self.vertices
                .iter()
                .map(|v| v.color.unwrap_or(Vec4::ONE))
                .collect()
        });
        MeshAttributes {
            normals: Some(self.vertices.iter().map(|v| v.normal).collect()),
            tex_coords_0: Some(self.vertices.iter().map(|v| v.uv).collect()),
            tangents: self.tangents.take().map(|rows| {
                rows.into_iter()
                    .map(|t| t.unwrap_or(Vec4::new(1.0, 0.0, 0.0, 1.0)))
                    .collect()
            }),
            colors,
            tex_coords_1: self
                .uv1
                .take()
                .map(|rows| rows.into_iter().map(Option::unwrap_or_default).collect()),
            ..Default::default()
        }
    }

    pub fn build(mut self) -> Result<MeshAsset> {
        self.validate_faces()?;
        self.ensure_tangents()?;
        if self.uv1.is_some()
            || self.aux.is_some()
            || self.face_groups.windows(2).any(|w| w[0] != w[1])
        {
            return self.finish_material_groups().map(|built| built.mesh);
        }
        let attributes = self.attributes();
        Ok(MeshAsset::new(
            self.vertices.into_iter().map(|v| v.position).collect(),
            self.indices,
            attributes,
        )?)
    }
}

pub(crate) fn validate_triangles(vertices: &[Vertex3d], indices: &[u32]) -> Result<()> {
    for (i, tri) in indices.as_chunks::<3>().0.iter().enumerate() {
        if tri.iter().any(|&id| id as usize >= vertices.len()) {
            return Err(Invalid("index out of bounds"));
        }
        if face(tri.map(|id| vertices[id as usize])).is_err() {
            return Err(GeometryGenError::DegenerateTriangle(i));
        }
    }
    Ok(())
}

fn default_aux(normal: Vec3) -> MeshAuxVertex {
    MeshAuxVertex {
        geo_normal: normal.to_array(),
        ..MeshAuxVertex::default()
    }
}

pub(crate) struct AppendStreams {
    uv1: Option<Vec<Option<Vec2>>>,
    aux: Option<Vec<Option<MeshAuxVertex>>>,
    tangents: Option<Vec<Option<Vec4>>>,
}

pub(crate) fn try_copy<T: Copy>(source: &[T]) -> Result<Vec<T>> {
    let mut copy = Vec::new();
    copy.try_reserve_exact(source.len())?;
    copy.extend_from_slice(source);
    Ok(copy)
}

pub(crate) fn gather<T: Copy>(rows: &Option<Vec<T>>, sources: &[u32]) -> Result<Option<Vec<T>>> {
    let Some(rows) = rows else { return Ok(None) };
    let mut result = Vec::new();
    result.try_reserve_exact(sources.len())?;
    result.extend(sources.iter().map(|&i| rows[i as usize]));
    Ok(Some(result))
}
