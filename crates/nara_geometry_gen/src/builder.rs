//! Indexed CCW triangles. Edges are smooth where vertices are shared.
use crate::{Invalid, Result};
use glam::DVec3;
use nara_asset_formats::model::{MeshAsset, MeshAttributes};
use nara_core::{Mat3, Mat4, Vec2, Vec3, Vec4};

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

#[derive(Debug, Clone, Default)]
pub struct MeshBuilder3d {
    pub(crate) vertices: Vec<Vertex3d>,
    pub(crate) indices: Vec<u32>,
    pub(crate) tangents: Option<Vec<Vec4>>,
    // (representative, duplicate), ordered so a corner merges along U before V.
    pub(crate) seams: Vec<(u32, u32)>,
}

pub(crate) fn budget(vertices: usize, indices: usize) -> Result<()> {
    if vertices > MAX_VERTICES || indices > MAX_INDICES {
        return Err(Invalid("mesh exceeds vertex or index budget"));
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
    let [a, b, c] = corners.map(|v| v.position.as_dvec3());
    (b - a).cross(c - a)
}

pub(crate) fn face(corners: [Vertex3d; 3]) -> Result<DVec3> {
    let cross = face_cross(corners);
    if !cross.is_finite() || cross == DVec3::ZERO {
        return Err(Invalid("degenerate or non-finite face"));
    }
    Ok(cross)
}

pub(crate) fn orthogonal(n: Vec3, tangent: Vec3) -> Vec3 {
    let t = n.cross(tangent).cross(n);
    t.try_normalize()
        .filter(|v| v.is_normalized())
        .unwrap_or_else(|| n.any_orthonormal_vector())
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
        if !position.is_finite()
            || !uv.is_finite()
            || color.is_some_and(|c| !c.is_finite() || c.min_element() < 0. || c.max_element() > 1.)
        {
            return Err(Invalid("invalid position, UV or linear color"));
        }
        self.vertices.push(Vertex3d {
            position,
            normal: unit(normal)?,
            uv,
            color,
        });
        self.tangents = None;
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
        self.indices.extend_from_slice(indices);
        self.tangents = None;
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
        self.extend(grid);
        Ok(())
    }

    fn extend(&mut self, other: Self) {
        let base = self.vertices.len() as u32;
        self.seams
            .extend(other.seams.into_iter().map(|(i, j)| (i + base, j + base)));
        self.vertices.extend(other.vertices);
        self.indices
            .extend(other.indices.into_iter().map(|i| i + base));
        self.tangents = None;
    }

    pub fn append_mesh(&mut self, other: &Self, transform: Mat4) -> Result<()> {
        budget(
            self.vertices.len() + other.vertices.len(),
            self.indices.len() + other.indices.len(),
        )?;
        let mut part = other.clone();
        part.transform(transform)?;
        self.extend(part);
        Ok(())
    }

    pub fn transform(&mut self, m: Mat4) -> Result<()> {
        let linear = Mat3::from_mat4(m);
        let det = linear.determinant();
        if !m.is_finite() || m.row(3) != Vec4::W || !det.is_finite() || det == 0.0 {
            return Err(Invalid("expected an invertible affine transform"));
        }
        let normals = linear.inverse().transpose();
        let mut vertices = self.vertices.clone();
        for v in &mut vertices {
            v.position = m.transform_point3(v.position);
            v.normal = unit(normals * v.normal)?;
        }
        self.replace_vertices(vertices)?;
        if det < 0. {
            self.reverse_triangles();
        }
        Ok(())
    }

    pub(crate) fn replace_vertices(&mut self, vertices: Vec<Vertex3d>) -> Result<()> {
        if vertices
            .iter()
            .any(|v| !v.position.is_finite() || !v.uv.is_finite())
        {
            return Err(Invalid("non-finite vertex"));
        }
        for tri in self.indices.as_chunks::<3>().0 {
            face([0, 1, 2].map(|i| vertices[tri[i] as usize]))?;
        }
        self.vertices = vertices;
        self.tangents = None;
        Ok(())
    }

    fn reverse_triangles(&mut self) {
        for tri in self.indices.as_chunks_mut::<3>().0 {
            tri.swap(1, 2);
        }
        self.tangents = None;
    }

    pub fn flip_winding(&mut self) {
        self.reverse_triangles();
        for v in &mut self.vertices {
            v.normal = -v.normal;
        }
    }

    pub fn recompute_flat_normals(&mut self) -> Result<()> {
        budget(self.indices.len(), self.indices.len())?;
        let mut vertices = Vec::with_capacity(self.indices.len());
        for tri in self.indices.as_chunks::<3>().0 {
            let corners = self.triangle(tri);
            let normal = face(corners)?.normalize().as_vec3();
            vertices.extend(corners.map(|v| Vertex3d { normal, ..v }));
        }
        if vertices.is_empty() {
            return Err(Invalid("no triangles"));
        }
        self.vertices = vertices;
        self.seams.clear();
        self.indices = (0..self.vertices.len() as u32).collect();
        self.tangents = None;
        Ok(())
    }

    /// Area-weighted, preserving explicit UV and shading splits.
    pub fn recompute_smooth_normals(&mut self) -> Result<()> {
        if self.indices.is_empty() {
            return Err(Invalid("no triangles"));
        }
        let mut sums = vec![DVec3::ZERO; self.vertices.len()];
        for tri in self.indices.as_chunks::<3>().0 {
            let cross = face(self.triangle(tri))?;
            for &i in tri {
                sums[i as usize] += cross;
            }
        }
        for n in &mut sums {
            *n = n.try_normalize().ok_or(Invalid("degenerate normal"))?;
        }
        for (v, n) in self.vertices.iter_mut().zip(sums) {
            v.normal = n.as_vec3();
        }
        self.tangents = None;
        Ok(())
    }

    /// Split mirrored charts before averaging derivatives. Collapsed UV charts
    /// use a deterministic perpendicular basis. Failure preserves the mesh.
    pub fn recompute_tangents(&mut self) -> Result<()> {
        if self.indices.is_empty() {
            return Err(Invalid("no triangles"));
        }
        let mut indices = self.indices.clone();
        let mut charts = vec![[None; 2]; self.vertices.len()];
        let mut splits = Vec::new();
        let mut sums = vec![(DVec3::ZERO, DVec3::ZERO); self.vertices.len()];
        for tri in indices.as_chunks_mut::<3>().0 {
            let [a, b, c] = self.triangle(tri);
            let e = b.position.as_dvec3() - a.position.as_dvec3();
            let f = c.position.as_dvec3() - a.position.as_dvec3();
            let u = b.uv.as_dvec2() - a.uv.as_dvec2();
            let v = c.uv.as_dvec2() - a.uv.as_dvec2();
            let det = u.perp_dot(v);
            if det == 0. {
                continue;
            }
            let side = usize::from(det < 0.);
            let tangent = (e * v.y - f * u.y) / det;
            let bitangent = (f * u.x - e * v.x) / det;
            for index in tri {
                let chart = &mut charts[*index as usize];
                *index = if let Some(existing) = chart[side] {
                    existing
                } else {
                    let next = if chart[1 - side].is_some() {
                        budget(sums.len() + 1, self.indices.len())?;
                        splits.push(self.vertices[*index as usize]);
                        sums.push((DVec3::ZERO, DVec3::ZERO));
                        (sums.len() - 1) as u32
                    } else {
                        *index
                    };
                    chart[side] = Some(next);
                    next
                };
                let sum = &mut sums[*index as usize];
                sum.0 += tangent;
                sum.1 += bitangent;
            }
        }
        // Reduce each periodic chart to its representative, then broadcast in
        // reverse order so all four corners of a doubly wrapped grid agree.
        let pairs = || {
            self.seams.iter().flat_map(|&(i, j)| {
                charts[i as usize]
                    .into_iter()
                    .zip(charts[j as usize])
                    .filter_map(|(a, b)| a.zip(b))
                    .map(|(a, b)| (a as usize, b as usize))
            })
        };
        for (i, j) in pairs() {
            let (t, b) = sums[j];
            sums[i].0 += t;
            sums[i].1 += b;
        }
        for (i, j) in pairs().rev() {
            sums[j] = sums[i];
        }
        self.vertices.extend(splits);
        self.indices = indices;
        self.tangents = Some(
            self.vertices
                .iter()
                .zip(sums)
                .map(|(v, (t, b))| {
                    let tangent = orthogonal(v.normal, t.normalize_or_zero().as_vec3());
                    tangent.extend(if v.normal.cross(tangent).as_dvec3().dot(b) < 0. {
                        -1.
                    } else {
                        1.
                    })
                })
                .collect(),
        );
        Ok(())
    }

    pub fn build(mut self) -> Result<MeshAsset> {
        if self.tangents.is_none() {
            self.recompute_tangents()?;
        }
        let colors = self.vertices.iter().any(|v| v.color.is_some()).then(|| {
            self.vertices
                .iter()
                .map(|v| v.color.unwrap_or(Vec4::ONE))
                .collect()
        });
        let attributes = MeshAttributes {
            normals: Some(self.vertices.iter().map(|v| v.normal).collect()),
            tex_coords_0: Some(self.vertices.iter().map(|v| v.uv).collect()),
            tangents: self.tangents,
            colors,
            ..Default::default()
        };
        Ok(MeshAsset::new(
            self.vertices.into_iter().map(|v| v.position).collect(),
            self.indices,
            attributes,
        )?)
    }
}
