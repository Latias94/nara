use super::polygon::turn;
use super::*;
use glam::DVec2;

impl GeomMesh2d {
    pub(super) fn empty() -> Self {
        Self {
            vertices: Vec::new(),
            indices: Vec::new(),
            bounds_min: Vec2::INFINITY,
            bounds_max: Vec2::NEG_INFINITY,
        }
    }
    pub(super) fn vertex(&mut self, position: Vec2, uv: Vec2, coverage: f32) -> Result<u32> {
        if !position.is_finite() || !uv.is_finite() {
            return Err(NonFinite);
        }
        if self.vertices.len() >= MAX_GEOM2D_VERTICES {
            return Err(Capacity);
        }
        if coverage > 0. {
            self.bounds_min = self.bounds_min.min(position);
            self.bounds_max = self.bounds_max.max(position);
        }
        let id = self.vertices.len() as u32;
        self.vertices.push(GeomVertex2d {
            position,
            uv,
            coverage,
        });
        Ok(id)
    }
    pub(super) fn triangle(&mut self, a: u32, b: u32, c: u32) -> Result<()> {
        let [p, q, r] = [a, b, c].map(|i| self.vertices[i as usize].position);
        let area = turn(p, q, r);
        if area != 0. {
            if self.indices.len() > MAX_GEOM2D_INDICES - 3 {
                return Err(Capacity);
            }
            self.indices
                .extend(if area > 0. { [a, b, c] } else { [a, c, b] });
        }
        Ok(())
    }
    pub(super) fn quad(&mut self, a: u32, b: u32, c: u32, d: u32) -> Result<()> {
        self.triangle(a, b, c)?;
        self.triangle(a, c, d)
    }
    /// The solid lies on the left. Duplicate positions at UV seams produce
    /// identical offsets with distinct UVs, and no connecting triangles.
    pub(super) fn fringe(&mut self, ring: &[u32], width: f32) -> Result<()> {
        if width == 0. || ring.len() < 2 {
            return Ok(());
        }
        let n = ring.len();
        let base = self.vertices.len() as u32;
        let mut prev = DVec2::ZERO;
        let mut normals = Vec::with_capacity(n);
        for i in 0..n {
            let [a, b] = [ring[i], ring[(i + 1) % n]]
                .map(|id| self.vertices[id as usize].position.as_dvec2());
            let normal = -(b - a).normalize_or_zero().perp();
            if normal != DVec2::ZERO {
                prev = normal;
            }
            normals.push(normal);
        }
        let mut next = normals
            .iter()
            .copied()
            .find(|&v| v != DVec2::ZERO)
            .unwrap_or_default();
        for v in normals.iter_mut().rev() {
            if *v == DVec2::ZERO {
                *v = next;
            } else {
                next = *v;
            }
        }
        for (i, &id) in ring.iter().enumerate() {
            let next = normals[i];
            let bisector = (prev + next).try_normalize().unwrap_or(next);
            let offset = bisector * (f64::from(width) / bisector.dot(next).max(0.25));
            let v = self.vertices[id as usize];
            self.vertex((v.position.as_dvec2() + offset).as_vec2(), v.uv, 0.)?;
            if v.position != self.vertices[ring[(i + 1) % n] as usize].position {
                prev = next;
            }
        }
        for i in 0..n {
            let j = (i + 1) % n;
            self.quad(ring[i], base + i as u32, base + j as u32, ring[j])?;
        }
        Ok(())
    }
}

/// Build a strip from successive [right, left] cross sections and their U
/// coordinates. A closed strip repeats its first section with the final U.
/// Coincident points on one side form a fan on the other side.
pub fn tessellate_strip(
    sections: &[([Vec2; 2], f32)],
    closed: bool,
    feather_width: f32,
) -> Result<GeomMesh2d> {
    nonnegative(feather_width)?;
    if sections.len() > MAX_GEOM2D_VERTICES / if feather_width > 0. { 4 } else { 2 } {
        return Err(Capacity);
    }
    if sections.len() < 2 || (closed && sections[0].0 != sections[sections.len() - 1].0) {
        return Err(InvalidPath);
    }
    let mut mesh = GeomMesh2d::empty();
    let mut right = Vec::new();
    let mut left = Vec::new();
    for &([a, b], u) in sections {
        let id = mesh.vertex(a, Vec2::new(u, 0.), 1.)?;
        mesh.vertex(b, Vec2::new(u, 1.), 1.)?;
        if id > 0 {
            mesh.quad(id - 2, id, id + 1, id - 1)?;
        }
        right.push(id);
        left.push(id + 1);
    }
    if mesh.indices.is_empty() {
        return Err(Degenerate);
    }
    left.reverse();
    if closed {
        mesh.fringe(&left, feather_width)?;
    } else {
        right.extend(left);
    }
    mesh.fringe(&right, feather_width)?;
    Ok(mesh)
}
