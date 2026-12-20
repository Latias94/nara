//! Revisioned local geometry. Entity transforms never enter the cache key.

use nara_core::{Affine2, Vec2};
use nara_render_data::Aabb2d;

use super::{Mesh2dAsset, Mesh2dError, mesh_contains_point};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheStats {
    pub builds: u64,
    pub hits: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PolylineJoin2d {
    /// Stock miter with a four half-width limit.
    #[default]
    Miter,
    /// Clip the outside corner between the two segment normals.
    Bevel,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PolylineStyle2d {
    pub width: f32,
    pub join: PolylineJoin2d,
    pub color: [f32; 4],
}

impl Default for PolylineStyle2d {
    fn default() -> Self {
        Self {
            width: 1.0,
            join: PolylineJoin2d::Miter,
            color: [1.0; 4],
        }
    }
}

/// An open, butt-ended ribbon.
pub type CachedPolyline2d = CachedShape2d<PolylineStyle2d>;
/// A strictly convex perimeter in either winding with linear RGBA fill.
pub type CachedPolygon2d = CachedShape2d<[f32; 4]>;

#[derive(Clone, Debug)]
pub struct CachedShape2d<S> {
    points: Vec<Vec2>,
    style: S,
    revision: u64,
    cached: Option<(u64, Mesh2dAsset)>,
    stats: CacheStats,
    build: fn(&[Vec2], S) -> Result<Mesh2dAsset, Mesh2dError>,
}

impl CachedPolyline2d {
    pub fn new(points: Vec<Vec2>, style: PolylineStyle2d) -> Self {
        Self::from_parts(points, style, ribbon)
    }
}

impl CachedPolygon2d {
    pub fn new(points: Vec<Vec2>, color: [f32; 4]) -> Self {
        Self::from_parts(points, color, Mesh2dAsset::convex_polygon)
    }
}

impl<S: Copy + PartialEq> CachedShape2d<S> {
    fn from_parts(
        points: Vec<Vec2>,
        style: S,
        build: fn(&[Vec2], S) -> Result<Mesh2dAsset, Mesh2dError>,
    ) -> Self {
        Self {
            points,
            style,
            revision: 0,
            cached: None,
            stats: CacheStats::default(),
            build,
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn stats(&self) -> CacheStats {
        self.stats
    }

    pub fn points(&self) -> &[Vec2] {
        &self.points
    }

    pub fn set_points(&mut self, points: &[Vec2]) {
        if self.points != points {
            self.points.clear();
            self.points.extend_from_slice(points);
            self.revision = self.revision.wrapping_add(1);
        }
    }

    pub fn style(&self) -> S {
        self.style
    }

    pub fn set_style(&mut self, style: S) {
        if self.style != style {
            self.style = style;
            self.revision = self.revision.wrapping_add(1);
        }
    }

    /// Multiple edits coalesce into one build. Failed revisions never serve stale geometry.
    pub fn mesh(&mut self) -> Result<&Mesh2dAsset, Mesh2dError> {
        if self
            .cached
            .as_ref()
            .is_none_or(|(revision, _)| *revision != self.revision)
        {
            let mesh = (self.build)(&self.points, self.style)?;
            self.cached = Some((self.revision, mesh));
            self.stats.builds += 1;
        } else {
            self.stats.hits += 1;
        }
        Ok(&self.cached.as_ref().expect("initialized above").1)
    }

    pub fn bounds(&mut self) -> Result<Aabb2d, Mesh2dError> {
        let mesh = self.mesh()?;
        Ok(Aabb2d {
            min: mesh.bounds_min(),
            max: mesh.bounds_max(),
        })
    }

    pub fn contains_point(&mut self, point: Vec2) -> Result<bool, Mesh2dError> {
        Ok(mesh_contains_point(
            self.mesh()?,
            Affine2::IDENTITY,
            point,
            None,
        ))
    }

    /// Local Euclidean distance to the filled triangles, zero inside the shape.
    pub fn hit_test_distance(&mut self, point: Vec2) -> Result<f32, Mesh2dError> {
        if !point.is_finite() {
            return Err(Mesh2dError::InvalidGeometry(
                "expected a finite query point",
            ));
        }
        let mesh = self.mesh()?;
        if mesh_contains_point(mesh, Affine2::IDENTITY, point, None) {
            return Ok(0.0);
        }
        let p = point.as_dvec2();
        let mut best = f64::INFINITY;
        for &triangle in mesh.indices().as_chunks::<3>().0 {
            let [a, b, c] = triangle.map(|i| mesh.vertices()[i as usize].position.as_dvec2());
            for (start, end) in [(a, b), (b, c), (c, a)] {
                let edge = end - start;
                let t = (p - start).dot(edge) / edge.length_squared();
                best = best.min(p.distance_squared(start + edge * t.clamp(0.0, 1.0)));
            }
        }
        Ok(best.sqrt() as f32)
    }
}

fn ribbon(points: &[Vec2], style: PolylineStyle2d) -> Result<Mesh2dAsset, Mesh2dError> {
    let mesh = Mesh2dAsset::polyline_ribbon(points, style.width, false, style.color)?;
    if style.join == PolylineJoin2d::Miter || points.len() == 2 {
        return Ok(mesh);
    }
    // Keep the stock inner miter and arc-length UVs. Split the outer vertex into incoming
    // and outgoing endpoints and close the resulting wedge with one triangle.
    let mut vertices = mesh.vertices().to_vec();
    let mut indices = mesh.indices().to_vec();
    for (i, triple) in points.windows(3).enumerate() {
        let [a, b, c] = [0, 1, 2].map(|n| triple[n].as_dvec2());
        let incoming = b - a;
        let outgoing = c - b;
        let turn = incoming.perp_dot(outgoing);
        if turn == 0.0 {
            continue;
        }
        let side = usize::from(turn > 0.0);
        let outer = (i + 1) * 2 + side;
        let inner = outer ^ 1;
        let offset = -turn.signum() * f64::from(style.width) * 0.5;
        let mut next = vertices[outer];
        vertices[outer].position = (b + incoming.normalize().perp() * offset).as_vec2();
        next.position = (b + outgoing.normalize().perp() * offset).as_vec2();
        let split = vertices.len() as u32;
        vertices.push(next);
        let start = (i + 1) * 6;
        for index in &mut indices[start..start + 6] {
            if *index == outer as u32 {
                *index = split;
            }
        }
        if side == 1 {
            indices.extend([inner as u32, outer as u32, split]);
        } else {
            indices.extend([inner as u32, split, outer as u32]);
        }
    }
    Mesh2dAsset::new(vertices, indices)
}
