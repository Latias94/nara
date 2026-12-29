use nara_core::{
    Vec2,
    geom2d::{self, FillStyle2d, GeomMesh2d, Path2d, StrokeStyle2d},
};

use super::{Mesh2dAsset, Mesh2dColor, Mesh2dError, Mesh2dVertex, validate_counts};

impl Mesh2dAsset {
    /// Creates a centered rectangle of the given full size, with top-left texture origin.
    pub fn try_rect(size: Vec2, color: impl Into<Mesh2dColor>) -> Result<Self, Mesh2dError> {
        let Mesh2dColor(color) = color.into();
        let half = size * 0.5;
        if !half.is_finite() || half.min_element() <= 0.0 {
            return Err(Mesh2dError::InvalidGeometry(
                "rectangle size must be finite and positive",
            ));
        }
        let vertices = [
            (-half, Vec2::Y),
            (Vec2::new(half.x, -half.y), Vec2::ONE),
            (half, Vec2::X),
            (Vec2::new(-half.x, half.y), Vec2::ZERO),
        ];
        Self::new(
            vertices
                .map(|(position, uv)| Mesh2dVertex {
                    position,
                    uv,
                    color,
                })
                .to_vec(),
            vec![0, 1, 2, 0, 2, 3],
        )
    }

    /// Preserves straight RGB and applies geometric coverage only to alpha.
    pub fn from_geom_mesh2d(mesh: &GeomMesh2d, color: [f32; 4]) -> Result<Self, Mesh2dError> {
        Self::from_geom_layers(&[(mesh, color)])
    }

    /// Concatenate in painter order, retaining the solid portions of every layer.
    pub fn from_geom_layers(layers: &[(&GeomMesh2d, [f32; 4])]) -> Result<Self, Mesh2dError> {
        let mut vertices = Vec::new();
        let mut indices = Vec::new();
        let mut fringe = Vec::new();
        for &(mesh, [r, g, b, a]) in layers {
            validate_counts(mesh.vertices.len(), mesh.indices.len())?;
            validate_counts(
                vertices.len() + mesh.vertices.len(),
                indices.len() + mesh.indices.len(),
            )?;
            let base = vertices.len() as u32;
            vertices.try_reserve(mesh.vertices.len())?;
            indices.try_reserve(mesh.indices.len())?;
            fringe.try_reserve(mesh.vertices.len())?;
            for v in &mesh.vertices {
                if !(0.0..=1.0).contains(&v.coverage) {
                    return Err(Mesh2dError::InvalidGeometry("invalid vertex coverage"));
                }
                vertices.push(Mesh2dVertex {
                    position: v.position,
                    uv: v.uv,
                    color: [r, g, b, a * v.coverage],
                });
                fringe.push(u8::from(v.coverage == 0.0));
            }
            for &index in &mesh.indices {
                if index as usize >= mesh.vertices.len() {
                    return Err(Mesh2dError::InvalidIndex { index });
                }
                indices.push(base + index);
            }
        }
        Self::new(vertices, indices)?.with_fringe(fringe)
    }

    /// Triangulates a simple perimeter in either winding, including concavities.
    pub fn polygon(points: &[Vec2], color: impl Into<Mesh2dColor>) -> Result<Self, Mesh2dError> {
        Self::path_fill(
            &Path2d::from_polygon(points, true)?,
            &FillStyle2d::default(),
            color,
        )
    }

    pub fn path_fill(
        path: &Path2d,
        style: &FillStyle2d,
        color: impl Into<Mesh2dColor>,
    ) -> Result<Self, Mesh2dError> {
        Self::from_geom_mesh2d(&geom2d::triangulate_fill(path, style)?, color.into().0)
    }

    pub fn path_stroke(
        path: &Path2d,
        style: &StrokeStyle2d,
        color: impl Into<Mesh2dColor>,
    ) -> Result<Self, Mesh2dError> {
        Self::from_geom_mesh2d(
            &geom2d::tessellate_stroke(path, style, FillStyle2d::default().tolerance)?,
            color.into().0,
        )
    }

    /// Generates a centered annulus with planar UVs spanning the outer diameter.
    pub fn ring(
        inner_radius: f32,
        outer_radius: f32,
        segments: usize,
        color: impl Into<Mesh2dColor>,
    ) -> Result<Self, Mesh2dError> {
        let Mesh2dColor(color) = color.into();
        if !inner_radius.is_finite()
            || !outer_radius.is_finite()
            || inner_radius <= 0.0
            || outer_radius <= inner_radius
            || segments < 3
        {
            return Err(Mesh2dError::InvalidGeometry(
                "ring needs ordered positive radii and at least three segments",
            ));
        }
        let vertex_count = segments.saturating_mul(2);
        let index_count = segments.saturating_mul(6);
        validate_counts(vertex_count, index_count)?;
        let mut vertices = Vec::new();
        let mut indices = Vec::new();
        vertices.try_reserve_exact(vertex_count)?;
        indices.try_reserve_exact(index_count)?;
        for segment in 0..segments {
            let angle = std::f64::consts::TAU * segment as f64 / segments as f64;
            let (sin, cos) = angle.sin_cos();
            let unit = Vec2::new(cos as f32, sin as f32);
            for radius in [inner_radius, outer_radius] {
                let uv = unit * (0.5 * (radius / outer_radius));
                vertices.push(Mesh2dVertex {
                    position: unit * radius,
                    uv: Vec2::new(0.5 + uv.x, 0.5 - uv.y),
                    color,
                });
            }
            let current = (segment * 2) as u32;
            let next = (((segment + 1) % segments) * 2) as u32;
            indices.extend([current, current + 1, next, next, current + 1, next + 1]);
        }
        procedural(vertices, indices)
    }

    /// Extrudes a polyline with butt ends and miter joins capped at four half-widths.
    /// U follows arc length. A closed ribbon repeats the first vertex pair for the UV seam.
    /// Returns an error if a join folds a segment over itself.
    pub fn polyline_ribbon(
        points: &[Vec2],
        width: f32,
        closed: bool,
        color: impl Into<Mesh2dColor>,
    ) -> Result<Self, Mesh2dError> {
        let Mesh2dColor(color) = color.into();
        if !width.is_finite()
            || width <= 0.0
            || points.len() < 2 + usize::from(closed)
            || !points.iter().all(|point| point.is_finite())
        {
            return Err(Mesh2dError::InvalidGeometry(
                "ribbon needs finite points and a positive finite width",
            ));
        }
        let segment_count = points.len() - usize::from(!closed);
        let vertex_count = segment_count.saturating_add(1).saturating_mul(2);
        let index_count = segment_count.saturating_mul(6);
        validate_counts(vertex_count, index_count)?;

        let mut segments = Vec::new();
        segments.try_reserve_exact(segment_count)?;
        let mut total = 0.0;
        for index in 0..segment_count {
            let delta = points[(index + 1) % points.len()].as_dvec2() - points[index].as_dvec2();
            let length = delta.length();
            if length == 0.0 {
                return Err(Mesh2dError::InvalidGeometry(
                    "ribbon contains a zero-length segment",
                ));
            }
            segments.push(((delta / length).perp(), total));
            total += length;
        }

        let half = f64::from(width) * 0.5;
        let mut vertices = Vec::new();
        let mut indices = Vec::new();
        vertices.try_reserve_exact(vertex_count)?;
        indices.try_reserve_exact(index_count)?;
        for (index, point) in points.iter().enumerate() {
            let (outgoing, distance) = segments
                .get(index)
                .copied()
                .unwrap_or_else(|| (segments[index - 1].0, total));
            let incoming = if index == 0 && !closed {
                outgoing
            } else {
                segments[(index + segment_count - 1) % segment_count].0
            };
            let normal = (incoming + outgoing).normalize_or_zero();
            let projection = normal.dot(outgoing);
            if projection <= 0.0 {
                return Err(Mesh2dError::InvalidGeometry(
                    "ribbon reverses direction at a join",
                ));
            }
            let offset = normal * (half / projection).min(4.0 * half);
            let u = (distance / total) as f32;
            vertices.extend([
                Mesh2dVertex {
                    position: (point.as_dvec2() + offset).as_vec2(),
                    uv: Vec2::new(u, 0.0),
                    color,
                },
                Mesh2dVertex {
                    position: (point.as_dvec2() - offset).as_vec2(),
                    uv: Vec2::new(u, 1.0),
                    color,
                },
            ]);
        }
        if closed {
            for index in 0..2 {
                let mut vertex = vertices[index];
                vertex.uv.x = 1.0;
                vertices.push(vertex);
            }
        }
        for (segment, quad) in vertices.windows(4).step_by(2).enumerate() {
            let [a, b, c, d] = [0, 1, 3, 2].map(|index| quad[index].position.as_dvec2());
            let edges = [b - a, c - b, d - c, a - d];
            // A strictly convex quad has positive area on both sides of either diagonal.
            // Both ends stay on opposite sides of their shared join with the next segment.
            if (0..4).any(|index| {
                let area = edges[index].perp_dot(edges[(index + 1) % 4]);
                !area.is_finite() || area <= 0.0
            }) {
                return Err(Mesh2dError::InvalidGeometry(
                    "ribbon contains a folded segment",
                ));
            }
            let a = segment as u32 * 2;
            indices.extend([a, a + 1, a + 2, a + 2, a + 1, a + 3]);
        }
        Self::new(vertices, indices)
    }
}

fn procedural(vertices: Vec<Mesh2dVertex>, indices: Vec<u32>) -> Result<Mesh2dAsset, Mesh2dError> {
    let mesh = Mesh2dAsset::new(vertices, indices)?;
    for &triangle in mesh.indices().as_chunks::<3>().0 {
        let [a, b, c] = triangle.map(|index| mesh.vertices()[index as usize].position.as_dvec2());
        if (b - a).perp_dot(c - a) == 0.0 {
            return Err(Mesh2dError::InvalidGeometry(
                "generated triangle has zero area",
            ));
        }
    }
    Ok(mesh)
}
