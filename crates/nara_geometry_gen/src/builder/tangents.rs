//! Per-face derivatives, mirrored chart splitting and periodic tangent frames.
use super::{Invalid, MeshBuilder3d, Result, Vertex3d, budget, merge_seams};
use glam::DVec3;
use nara_core::{Vec2, Vec3, Vec4};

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

    pub(super) fn recompute_tangents_inner(
        &mut self,
        mut preserved: Option<Vec<Option<Vec4>>>,
    ) -> Result<()> {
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
}
