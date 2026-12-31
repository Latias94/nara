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

// A collapsed UV chart contributes neither a split nor a signed-zero handedness.
pub(crate) fn face_tangent([a, b, c]: [Vertex3d; 3]) -> Option<(DVec3, f64)> {
    let det = crate::triangle::orient2d(a.uv, b.uv, c.uv);
    if det == 0. {
        return None;
    }
    let derivative = [0, 1, 2].map(|axis| {
        let point = |v: Vertex3d| Vec2::new(v.position[axis], v.uv.y);
        crate::triangle::orient2d(point(a), point(b), point(c))
    });
    let sign = det.signum();
    Some((
        DVec3::from_array(derivative).normalize_or_zero() * sign,
        sign,
    ))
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
    fn extend(&mut self, mut other: Self) -> Result<()> {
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

    pub fn recompute_flat_normals(&mut self) -> Result<()> {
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
    pub fn recompute_smooth_normals(&mut self) -> Result<()> {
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

    // Split each source vertex once per connected fan or chart. Keep seam links
    // only between copies in the same component, in their original reduction order.
    fn split_by_component(
        &mut self,
        components: impl Iterator<Item = usize>,
    ) -> Result<Vec<usize>> {
        let mut copies = std::collections::HashMap::new();
        let mut sources = Vec::new();
        let mut keys = Vec::new();
        let mut indices = Vec::new();
        indices.try_reserve_exact(self.indices.len())?;
        for (&id, key) in self.indices.iter().zip(components) {
            copies.try_reserve(1)?;
            let index = match copies.entry((id, key)) {
                std::collections::hash_map::Entry::Occupied(e) => *e.get(),
                std::collections::hash_map::Entry::Vacant(e) => {
                    budget(sources.len() + 1, self.indices.len())?;
                    sources.try_reserve(1)?;
                    keys.try_reserve(1)?;
                    sources.push(id);
                    keys.push(key);
                    *e.insert((sources.len() - 1) as u32)
                }
            };
            indices.push(index);
        }
        budget(sources.len(), indices.len())?;
        let mut seams = Vec::new();
        let mut ordered = Vec::new();
        if !self.seams.is_empty() {
            ordered.try_reserve_exact(copies.len())?;
            ordered.extend(copies.iter().map(|(&key, &index)| (key, index)));
            ordered.sort_unstable();
        }
        for &(a, b) in &self.seams {
            let start = ordered.partition_point(|&((id, _), _)| id < a);
            for &((_, key), first) in ordered[start..].iter().take_while(|row| row.0.0 == a) {
                if let Some(&second) = copies.get(&(b, key)) {
                    seams.try_reserve(1)?;
                    seams.push((first, second));
                }
            }
        }
        let mut vertices = Vec::new();
        vertices.try_reserve_exact(sources.len())?;
        vertices.extend(sources.iter().map(|&i| self.vertices[i as usize]));
        let tangents = gather(&self.tangents, &sources)?;
        let aux = gather(&self.aux, &sources)?;
        self.uv1 = gather(&self.uv1, &sources)?;
        self.aux = aux;
        self.tangents = tangents;
        self.vertices = vertices;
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
            Some(rows) => {
                let mut preserved = Vec::new();
                preserved.try_reserve_exact(self.vertices.len())?;
                preserved.extend_from_slice(rows);
                self.recompute_tangents_inner(Some(preserved))
            }
        }
    }

    fn recompute_tangents_inner(&mut self, mut preserved: Option<Vec<Option<Vec4>>>) -> Result<()> {
        if self.indices.is_empty() {
            return Err(Invalid("no triangles"));
        }
        let mut indices = Vec::new();
        indices.try_reserve_exact(self.indices.len())?;
        indices.extend_from_slice(&self.indices);
        let mut charts = Vec::new();
        charts.try_reserve_exact(self.vertices.len())?;
        charts.resize(self.vertices.len(), [None; 2]);
        let mut splits = Vec::new();
        let mut sums = Vec::new();
        sums.try_reserve_exact(self.vertices.len())?;
        sums.resize(self.vertices.len(), (DVec3::ZERO, 1.0));
        for tri in indices.as_chunks_mut::<3>().0 {
            let Some((tangent, sign)) = face_tangent(self.triangle(tri)) else {
                continue;
            };
            let side = usize::from(sign < 0.);
            for index in tri {
                let chart = &mut charts[*index as usize];
                *index = if let Some(existing) = chart[side] {
                    existing
                } else {
                    let next = if chart[1 - side].is_some() {
                        budget(sums.len() + 1, self.indices.len())?;
                        splits.try_reserve(1)?;
                        sums.try_reserve(1)?;
                        splits.push(*index as usize);
                        sums.push((DVec3::ZERO, 1.0));
                        (sums.len() - 1) as u32
                    } else {
                        *index
                    };
                    chart[side] = Some(next);
                    next
                };
                let sum = &mut sums[*index as usize];
                sum.0 += tangent;
                sum.1 = sign as f32;
            }
        }
        // Unify periodic charts only within a matching UV handedness.
        let pairs = || {
            self.seams.iter().flat_map(|&(i, j)| {
                charts[i as usize]
                    .into_iter()
                    .zip(charts[j as usize])
                    .filter_map(|(a, b)| a.zip(b))
                    .map(|(a, b)| (a as usize, b as usize))
            })
        };
        merge_seams(&mut sums, pairs(), |a, b| {
            a.0 += b.0;
        })?;
        // Keep the chart pairs for subsequent recomputations after a split.
        let mut split_seams = Vec::new();
        if !splits.is_empty() {
            for (a, b) in pairs() {
                if a >= self.vertices.len() || b >= self.vertices.len() {
                    split_seams.try_reserve(1)?;
                    split_seams.push((a as u32, b as u32));
                }
            }
            self.seams.try_reserve(split_seams.len())?;
        }
        self.reserve_vertices(splits.len())?;
        if let Some(rows) = &mut preserved {
            rows.try_reserve(splits.len())?;
        }
        let mut tangents = Vec::new();
        tangents.try_reserve_exact(sums.len())?;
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
        self.seams.extend(split_seams);
        self.indices = indices;
        let preserved_rows = preserved.as_deref();
        tangents.extend(self.vertices.iter().zip(sums).enumerate().map(
            |(index, (v, (t, sign)))| {
                if let Some(custom) = preserved_rows.and_then(|rows| rows[index]) {
                    return Some(custom);
                }
                let tangent = orthogonal(v.normal, t.normalize_or_zero().as_vec3());
                Some(tangent.extend(sign))
            },
        ));
        self.tangents = Some(tangents);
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

struct Components(Vec<usize>);

impl Components {
    fn new(count: usize) -> Result<Self> {
        let mut parents = Vec::new();
        parents.try_reserve_exact(count)?;
        parents.extend(0..count);
        Ok(Self(parents))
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

fn merge_seams<T: Copy>(
    values: &mut [T],
    pairs: impl Iterator<Item = (usize, usize)>,
    merge: impl Fn(&mut T, T),
) -> Result<()> {
    let mut pairs = pairs.peekable();
    if pairs.peek().is_none() {
        return Ok(());
    }
    let mut components = Components::new(values.len())?;
    for (a, b) in pairs {
        components.join(a, b);
    }
    for i in 0..values.len() {
        let root = components.root(i);
        if i != root {
            let v = values[i];
            merge(&mut values[root], v);
        }
    }
    for i in 0..values.len() {
        values[i] = values[components.root(i)];
    }
    Ok(())
}
pub(crate) fn gather<T: Copy>(rows: &Option<Vec<T>>, sources: &[u32]) -> Result<Option<Vec<T>>> {
    let Some(rows) = rows else { return Ok(None) };
    let mut result = Vec::new();
    result.try_reserve_exact(sources.len())?;
    result.extend(sources.iter().map(|&i| rows[i as usize]));
    Ok(Some(result))
}

#[cfg(test)]
mod budget_tests {
    use super::*;
    fn grid(n: u32) -> MeshBuilder3d {
        let mut b = MeshBuilder3d::new();
        b.push_grid(n, n, |x, y| {
            (
                Vec3::new(x as f32 / n as f32, y as f32 / n as f32, 0.),
                Vec3::Z,
                Vec2::ZERO,
            )
        })
        .unwrap();
        b
    }
    #[test]
    fn large_planar_ao_needs_no_candidates() {
        let mut b = grid(256);
        let count = b.vertices.len();
        assert!(b.bake_vertex_ao_with_budget(2., count - 1).is_err());
        b.bake_vertex_ao_with_budget(2., count).unwrap();
        assert!(b.vertices.iter().all(|v| v.color == Some(Vec4::ONE)));
    }
    #[test]
    fn rejected_ao_keeps_all_vertex_colors() {
        let mut b = grid(2);
        b.vertices[4].position.z = 0.5;
        b.vertices[0].color = Some(Vec4::splat(0.25));
        let before = b.vertices.clone();
        assert!(matches!(
            b.bake_vertex_ao_with_budget(2., 1),
            Err(GeometryGenError::Capacity("AO candidates"))
        ));
        assert_eq!(b.vertices, before);
    }
    #[test]
    fn flat_expansion_rejected_before_mutation() {
        let mut b = grid(1023);
        assert!(matches!(
            b.recompute_flat_normals(),
            Err(GeometryGenError::Capacity(_))
        ));
        assert_eq!(b.vertices.len(), MAX_VERTICES);
        assert_eq!(b.indices.len(), 1023 * 1023 * 6);
    }
    #[test]
    fn coincident_distinct_uvs_skip_comparisons() {
        let mut b = MeshBuilder3d::new();
        for i in 0..4096 {
            b.push_vertex(Vec3::ZERO, Vec3::Z, Vec2::X * i as f32, None)
                .unwrap();
        }
        assert_eq!(b.weld_with_budget(0.1, 0).unwrap(), 0);
        b.push_vertex(Vec3::ZERO, Vec3::Z, Vec2::ZERO, None)
            .unwrap();
        assert!(matches!(
            b.weld_with_budget(0.1, 0),
            Err(GeometryGenError::Capacity(_))
        ));
        assert_eq!(b.vertices.len(), 4097);
    }
    #[test]
    fn identity_deform_preserves_periodic_seams() {
        let mut b = crate::cylinder_between(Vec3::ZERO, Vec3::Y, 1., 1., 6, false).unwrap();
        crate::deform_positions(&mut b, |p, _, _| p, true).unwrap();
        assert_eq!(b.seams.len(), 2);
        for &(i, j) in &b.seams {
            assert_eq!(b.vertices[i as usize].normal, b.vertices[j as usize].normal);
        }
    }

    #[test]
    fn splitting_a_torus_along_u_preserves_both_v_seams() {
        let steps = 8;
        let mut mesh = crate::parametric_grid(steps, steps, true, true, |u, v| {
            let (su, cu) = (u * std::f32::consts::TAU).sin_cos();
            let (sv, cv) = (v * std::f32::consts::TAU).sin_cos();
            Vec3::new((3. + cv) * cu, (3. + cv) * su, sv)
        })
        .unwrap();
        crate::deform_positions(
            &mut mesh,
            |position, _, uv| position + if uv.x == 1. { Vec3::Z } else { Vec3::ZERO },
            true,
        )
        .unwrap();
        mesh.recompute_tangents().unwrap();
        let row = (steps + 1) as usize;
        let last = steps as usize * row;
        for column in [0, steps as usize] {
            let first = mesh.vertices[column];
            let second = mesh.vertices[last + column];
            assert_eq!(first.position, second.position);
            assert_eq!(first.normal, second.normal);
            let tangents = mesh.tangents.as_ref().unwrap();
            assert_eq!(tangents[column], tangents[last + column]);
        }
        assert_ne!(mesh.vertices[0].position, mesh.vertices[row - 1].position);
    }

    #[test]
    fn mirrored_uv_splits_preserve_full_mesh_on_capacity_error() {
        let mut mesh = grid(1);
        mesh.set_uv1(|_, _| Vec2::ONE);
        mesh.set_vertex_colors(|_, _| Vec4::splat(0.25));
        mesh.vertices.resize(MAX_VERTICES, mesh.vertices[0]);
        mesh.uv1
            .as_mut()
            .unwrap()
            .resize(MAX_VERTICES, Some(Vec2::ONE));
        mesh.seams.push((0, 4));
        let uv = |index, position: Vec3| {
            if index == 2 {
                Vec2::X
            } else {
                position.truncate()
            }
        };
        let before = mesh.clone();
        assert!(matches!(
            mesh.try_set_uv0(uv),
            Err(GeometryGenError::Capacity(_))
        ));
        assert_eq!(mesh.vertices, before.vertices);
        assert_eq!(mesh.indices, before.indices);
        assert_eq!(mesh.face_groups, before.face_groups);
        assert_eq!(mesh.uv1, before.uv1);
        assert_eq!(mesh.aux, before.aux);
        assert_eq!(mesh.tangents, before.tangents);
        assert_eq!(mesh.seams, before.seams);
    }
}
