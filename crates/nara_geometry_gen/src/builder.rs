//! Indexed CCW triangles. Edges are smooth where vertices are shared.
mod atlas;
mod compose;
mod normals;
mod primitives;
mod spatial;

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
    if vertices > MAX_VERTICES || indices > MAX_INDICES {
        return Err(Invalid("mesh exceeds vertex or index budget"));
    }
    Ok(())
}

pub(crate) fn index_budget(vertices: usize, indices: usize) -> Result<()> {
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

    fn extend(&mut self, mut other: Self) -> Result<()> {
        let base = self.vertices.len();
        let added = other.vertices.len();
        index_budget(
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
            self.recompute_tangents()?;
        }
        let base = self.vertices.len();
        let added = other.vertices.len();
        index_budget(
            base.saturating_add(added),
            self.indices.len().saturating_add(other.indices.len()),
        )?;
        self.vertices.try_reserve(added)?;
        self.indices.try_reserve(other.indices.len())?;
        self.face_groups.try_reserve(other.face_groups.len())?;
        self.seams.try_reserve(other.seams.len())?;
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
        Ok(())
    }

    pub fn append_mesh(&mut self, other: &Self, transform: Mat4) -> Result<()> {
        budget(
            self.vertices.len() + other.vertices.len(),
            self.indices.len() + other.indices.len(),
        )?;
        let mut part = other.clone();
        part.transform(transform)?;
        self.extend(part)
    }

    pub fn transform(&mut self, m: Mat4) -> Result<()> {
        let wide = m.as_dmat4();
        let det = wide.determinant();
        if !m.is_finite() || m.row(3) != Vec4::W || det == 0.0 {
            return Err(Invalid("expected an invertible affine transform"));
        }
        if m == Mat4::IDENTITY {
            return Ok(());
        }
        let normals = wide.inverse().transpose();
        let normal = |n: Vec3| {
            normals
                .transform_vector3(n.as_dvec3())
                .normalize()
                .as_vec3()
        };
        let mut vertices = self.vertices.clone();
        for v in &mut vertices {
            v.position = wide.transform_point3(v.position.as_dvec3()).as_vec3();
            v.normal = normal(v.normal);
        }
        self.validate_vertices(&vertices)?;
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
        if let Some(rows) = &mut self.aux {
            for row in rows.iter_mut().flatten() {
                row.geo_normal = normal(Vec3::from_array(row.geo_normal)).to_array();
            }
        }
        Ok(())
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

    pub fn recompute_flat_normals(&mut self) -> Result<()> {
        index_budget(self.indices.len(), self.indices.len())?;
        let mut vertices = Vec::with_capacity(self.indices.len());
        for tri in self.indices.as_chunks::<3>().0 {
            let corners = self.triangle(tri);
            let normal = face(corners)?.normalize().as_vec3();
            vertices.extend(corners.map(|v| Vertex3d { normal, ..v }));
        }
        if vertices.is_empty() {
            return Err(Invalid("no triangles"));
        }
        self.aux = gather(&self.aux, &self.indices);
        self.uv1 = gather(&self.uv1, &self.indices);
        self.vertices = vertices;
        self.sync_geometric_normals();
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
        self.sync_geometric_normals();
        self.tangents = None;
        Ok(())
    }

    // Split each source vertex once per connected fan or chart. Keep seam links
    // only between copies in the same component, in their original reduction order.
    fn split_by_component(
        &mut self,
        components: impl Iterator<Item = usize>,
    ) -> Result<Vec<usize>> {
        let mut copies = std::collections::BTreeMap::new();
        let mut sources = Vec::new();
        let mut keys = Vec::new();
        let mut indices = Vec::with_capacity(self.indices.len());
        for (&id, key) in self.indices.iter().zip(components) {
            let index = *copies.entry((id, key)).or_insert_with(|| {
                sources.push(id);
                keys.push(key);
                (sources.len() - 1) as u32
            });
            indices.push(index);
        }
        index_budget(sources.len(), indices.len())?;
        let mut seams = Vec::new();
        for &(a, b) in &self.seams {
            for (&(_, key), &first) in copies.range((a, 0)..=(a, usize::MAX)) {
                if let Some(&second) = copies.get(&(b, key)) {
                    seams.push((first, second));
                }
            }
        }
        self.vertices = sources.iter().map(|&i| self.vertices[i as usize]).collect();
        self.tangents = gather(&self.tangents, &sources);
        self.aux = gather(&self.aux, &sources);
        self.uv1 = gather(&self.uv1, &sources);
        self.indices = indices;
        self.seams = seams;
        Ok(keys)
    }

    fn sync_geometric_normals(&mut self) {
        if let Some(rows) = &mut self.aux {
            for (row, v) in rows.iter_mut().zip(&self.vertices) {
                if let Some(row) = row {
                    row.geo_normal = v.normal.to_array();
                }
            }
        }
    }

    /// Split mirrored charts before averaging normalized per-face derivatives.
    /// Collapsed UV charts use a deterministic perpendicular basis. Failure preserves the mesh.
    pub fn recompute_tangents(&mut self) -> Result<()> {
        self.recompute_tangents_inner(None)
    }

    pub(crate) fn ensure_tangents(&mut self) -> Result<()> {
        match &self.tangents {
            None => self.recompute_tangents_inner(None),
            Some(rows) if rows.iter().all(Option::is_some) => Ok(()),
            Some(_) => {
                let preserved = self.tangents.take();
                self.recompute_tangents_inner(preserved)
            }
        }
    }

    fn recompute_tangents_inner(&mut self, mut preserved: Option<Vec<Option<Vec4>>>) -> Result<()> {
        if self.indices.is_empty() {
            self.tangents = preserved;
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
            let tangent = ((e * v.y - f * u.y) / det).normalize_or_zero();
            let bitangent = ((f * u.x - e * v.x) / det).normalize_or_zero();
            for index in tri {
                let chart = &mut charts[*index as usize];
                *index = if let Some(existing) = chart[side] {
                    existing
                } else {
                    let next = if chart[1 - side].is_some() {
                        if let Err(err) = index_budget(sums.len() + 1, self.indices.len()) {
                            self.tangents = preserved;
                            return Err(err);
                        }
                        splits.push(*index as usize);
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
        for i in splits {
            self.vertices.push(self.vertices[i]);
            if let Some(rows) = &mut preserved {
                rows.push(rows[i]);
            }
            if let Some(rows) = &mut self.uv1 {
                rows.push(rows[i]);
            }
            if let Some(rows) = &mut self.aux {
                rows.push(rows[i]);
            }
        }
        self.indices = indices;
        let preserved_rows = preserved.as_deref();
        self.tangents = Some(
            self.vertices
                .iter()
                .zip(sums)
                .enumerate()
                .map(|(index, (v, (t, b)))| {
                    if let Some(custom) = preserved_rows.and_then(|rows| rows[index]) {
                        return Some(custom);
                    }
                    let tangent = orthogonal(v.normal, t.normalize_or_zero().as_vec3());
                    Some(
                        tangent.extend(if v.normal.cross(tangent).as_dvec3().dot(b) < 0. {
                            -1.
                        } else {
                            1.
                        }),
                    )
                })
                .collect(),
        );
        Ok(())
    }

    /// Regenerates tangent frames for chained edits. If a split exceeds the vertex
    /// budget, build reports the error. Use recompute_tangents for immediate errors.
    pub fn generate_tangents(&mut self) -> &mut Self {
        if self.recompute_tangents().is_err() {
            self.tangents = None;
        }
        self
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
        if self.uv1.is_some()
            || self.aux.is_some()
            || self.face_groups.windows(2).any(|w| w[0] != w[1])
        {
            return self.build_with_material_groups().map(|built| built.mesh);
        }
        self.ensure_tangents()?;
        let attributes = self.attributes();
        Ok(MeshAsset::new(
            self.vertices.into_iter().map(|v| v.position).collect(),
            self.indices,
            attributes,
        )?)
    }
}

fn validate_triangles(vertices: &[Vertex3d], indices: &[u32]) -> Result<()> {
    for (i, tri) in indices.as_chunks::<3>().0.iter().enumerate() {
        if face_cross(tri.map(|id| vertices[id as usize])) == DVec3::ZERO {
            return Err(GeometryGenError::DegenerateTriangle(i));
        }
    }
    Ok(())
}

fn append_rows<T>(
    dest: &mut Option<Vec<Option<T>>>,
    src: Option<Vec<Option<T>>>,
    base: usize,
    added: usize,
) {
    if let Some(rows) = src {
        dest.get_or_insert_with(|| (0..base).map(|_| None).collect())
            .extend(rows);
    } else if let Some(rows) = dest {
        rows.resize_with(base + added, || None);
    }
}

pub(crate) fn gather<T: Copy>(rows: &Option<Vec<T>>, sources: &[u32]) -> Option<Vec<T>> {
    rows.as_ref()
        .map(|rows| sources.iter().map(|&i| rows[i as usize]).collect())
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

fn edges(vertices: [u32; 3]) -> impl Iterator<Item = (usize, usize)> {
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
