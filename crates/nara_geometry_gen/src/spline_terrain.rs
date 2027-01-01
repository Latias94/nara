//! Spline terrain in Cartesian coordinates. Visual layers and physics outlines
//! share the same flattened source, before any offset or antialiasing.
use crate::{GeometryGenError::TessellationLimit, Invalid, Result, positive};
use glam::DVec2;
use nara_core::{
    Vec2,
    geom2d::{self, FillStyle2d, GeomMesh2d, Path2d},
    spline::Spline2d,
};

/// Inclusive counterclockwise range from +X in degrees, wrapping through zero.
/// A span of 360° covers every normal. Equal priorities favor the first spec.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TerrainEdgeSpec2d {
    pub min_angle_deg: f32,
    pub max_angle_deg: f32,
    pub thickness: f32,
    /// Signed centerline displacement along the outward normal.
    pub offset: f32,
    /// Texture repetitions per world unit along the contour and across corner fans.
    pub uv_scale: f32,
    pub priority: i32,
}
impl TerrainEdgeSpec2d {
    fn matches(&self, angle: f64) -> bool {
        let start = f64::from(self.min_angle_deg);
        let span = f64::from(self.max_angle_deg) - start;
        span.abs() >= 360. || (angle - start).rem_euclid(360.) <= span.rem_euclid(360.)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TerrainCornerStyle2d {
    #[default]
    Sharp,
    Bevel,
    Smooth,
}
#[derive(Clone, Debug, PartialEq)]
pub struct SplineTerrainBuildConfig {
    pub curve_tolerance: f32,
    /// Texture repetitions per world unit relative to the geometric minimum.
    pub fill_uv_scale: Vec2,
    pub feather_width: f32,
    pub corner_style: TerrainCornerStyle2d,
    pub edges: Vec<TerrainEdgeSpec2d>,
    /// Zero disables the occluder. Closed contours are capped at 64 vertices.
    pub occluder_max_vertices: usize,
    pub collider_tolerance: f32,
}
impl Default for SplineTerrainBuildConfig {
    fn default() -> Self {
        Self {
            curve_tolerance: 0.25,
            fill_uv_scale: Vec2::ONE,
            feather_width: 1.,
            corner_style: Default::default(),
            edges: Vec::new(),
            occluder_max_vertices: 64,
            collider_tolerance: 0.25,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct BuiltSplineTerrain2d {
    pub fill: Option<GeomMesh2d>,
    /// One mesh per contiguous run, paired with its source spec index.
    pub edge_strips: Vec<(usize, GeomMesh2d)>,
    /// Implicit closing edge for closed splines.
    pub collider_outline: Vec<Vec2>,
    pub occluder_outline: Option<Vec<Vec2>>,
}

#[derive(Clone, Copy)]
struct Edge {
    normal: DVec2,
    outward_right: bool,
    length: f64,
    spec: Option<usize>,
}

fn classify(points: &[Vec2], closed: bool, config: &SplineTerrainBuildConfig) -> Result<Vec<Edge>> {
    let n = points.len() - usize::from(!closed);
    if config.edges.len() > geom2d::MAX_GEOM2D_COMMANDS
        || config.edges.len() > 16 * geom2d::MAX_GEOM2D_VERTICES / n
    {
        return Err(TessellationLimit);
    }
    for spec in &config.edges {
        positive(spec.thickness)?;
        positive(spec.uv_scale)?;
        if !spec.offset.is_finite()
            || !spec.min_angle_deg.is_finite()
            || !spec.max_angle_deg.is_finite()
        {
            return Err(Invalid("non-finite terrain edge"));
        }
    }
    let sign = if closed && geom2d::signed_area(points) > 0. {
        -1.
    } else {
        1.
    };
    (0..n)
        .map(|i| {
            let delta = points[(i + 1) % points.len()].as_dvec2() - points[i].as_dvec2();
            let normal = delta
                .try_normalize()
                .ok_or(Invalid("degenerate terrain edge"))?
                .perp()
                * sign;
            let angle = normal.y.atan2(normal.x).to_degrees();
            let spec = config
                .edges
                .iter()
                .enumerate()
                .rev()
                .filter(|(_, s)| s.matches(angle))
                .max_by_key(|(_, s)| s.priority)
                .map(|(i, _)| i);
            Ok(Edge {
                normal,
                outward_right: sign < 0.,
                length: delta.length(),
                spec,
            })
        })
        .collect()
}

// A join is split at its bisector so two materials can share the same section
// even when their thickness or offset differs. The inner rail meets at a miter.
fn corner(
    p: DVec2,
    incoming: Edge,
    outgoing: Edge,
    config: &SplineTerrainBuildConfig,
) -> Result<Vec<[Vec2; 2]>> {
    let (a, b) = (incoming.normal, outgoing.normal);
    let before = config.edges[incoming.spec.ok_or(Invalid("missing incoming edge"))?];
    let after = config.edges[outgoing.spec.ok_or(Invalid("missing outgoing edge"))?];
    let side = if incoming.outward_right { 1. } else { -1. };
    let radii = |spec: TerrainEdgeSpec2d| {
        let half = side * f64::from(spec.thickness) * 0.5;
        let offset = f64::from(spec.offset);
        [offset + half, offset - half]
    };
    let (r0, r1) = (radii(before), radii(after));
    // Solve dot(m, a) = r0 and dot(m, b) = r1 in the orthogonal sum and
    // difference basis. Clamp both terms near reversals and parallel edges.
    let sum = (a + b).normalize_or_zero();
    let diff = (a - b).normalize_or_zero();
    let miter = [0, 1].map(|i| {
        let mean = (r0[i] + r1[i]) * 0.5;
        let delta = (r0[i] - r1[i]) * 0.5;
        sum * (mean / sum.dot(a).max(0.25)) + diff * (delta / diff.dot(a).max(0.25))
    });
    let angle = a.perp_dot(b).atan2(a.dot(b));
    if angle == 0. || config.corner_style == TerrainCornerStyle2d::Sharp {
        return Ok(vec![miter.map(|m| (p + m).as_vec2())]);
    }
    let steps = if config.corner_style == TerrainCornerStyle2d::Smooth {
        let radius = r0.into_iter().chain(r1).map(f64::abs).fold(0., f64::max);
        let step = 4.
            * (f64::from(config.curve_tolerance) / (2. * radius))
                .min(1.)
                .sqrt()
                .asin();
        let count = (angle.abs() / step).ceil() as usize;
        if count > geom2d::MAX_GEOM2D_COMMANDS {
            return Err(TessellationLimit);
        }
        count.max(4).next_multiple_of(2)
    } else {
        2
    };
    let mut sections = Vec::with_capacity(steps + 1);
    for k in 0..=steps {
        let t = k as f64 / steps as f64;
        let normal = DVec2::from_angle(angle * t).rotate(a);
        sections.push([0, 1].map(|i| {
            let pos = if (r0[i] + r1[i]) * angle * side < 0. {
                miter[i]
            } else if k == 0 {
                a * r0[i]
            } else if k == steps {
                b * r1[i]
            } else if config.corner_style == TerrainCornerStyle2d::Bevel {
                (a * r0[i]).lerp(b * r1[i], t)
            } else {
                normal * (r0[i] + (r1[i] - r0[i]) * t)
            };
            (p + pos).as_vec2()
        }));
    }
    Ok(sections)
}

fn strips(
    points: &[Vec2],
    closed: bool,
    edges: &[Edge],
    config: &SplineTerrainBuildConfig,
) -> Result<Vec<(usize, GeomMesh2d)>> {
    let n = edges.len();
    let mut joins = Vec::with_capacity(points.len());
    let mut budget = geom2d::MAX_GEOM2D_VERTICES / 4;
    for (i, &p) in points.iter().enumerate() {
        let prev = edges[(i + n - 1) % n];
        let next = edges[i % n];
        let before = prev.spec.is_some() && (closed || i > 0);
        let after = next.spec.is_some() && (closed || i < n);
        let join = match (before, after) {
            (true, true) => corner(p.as_dvec2(), prev, next, config)?,
            (true, false) => corner(p.as_dvec2(), prev, prev, config)?,
            (false, true) => corner(p.as_dvec2(), next, next, config)?,
            (false, false) => Vec::new(),
        };
        budget = budget.checked_sub(join.len()).ok_or(TessellationLimit)?;
        joins.push(join);
    }
    // Start at a material boundary to avoid splitting a wraparound run.
    let first = if closed {
        (0..n)
            .find(|&i| edges[(i + n - 1) % n].spec != edges[i].spec)
            .unwrap_or(0)
    } else {
        0
    };
    let mut result = Vec::new();
    let mut start = first;
    let mut vertices = 0;
    let mut indices = 0;
    while start < first + n {
        let Some(id) = edges[start % n].spec else {
            start += 1;
            continue;
        };
        let mut end = start + 1;
        while end < first + n && edges[end % n].spec == Some(id) {
            end += 1;
        }
        let mut sections = Vec::new();
        let mut arc = 0.;
        for i in start..=end {
            let join = &joins[i % points.len()];
            let lo = if i == start { join.len() / 2 } else { 0 };
            let hi = if i == end {
                join.len() / 2 + 1
            } else {
                join.len()
            };
            // A fan can pin one rail at the miter. Average both rail chords
            // so the moving rail still contributes to texture distance.
            for k in lo..hi {
                let pair = join[k];
                if k > lo {
                    let prev = join[k - 1];
                    if pair == prev {
                        continue;
                    }
                    arc += 0.5
                        * (pair[0].as_dvec2().distance(prev[0].as_dvec2())
                            + pair[1].as_dvec2().distance(prev[1].as_dvec2()));
                }
                let mut u = (arc * f64::from(config.edges[id].uv_scale)) as f32;
                if let Some(&(_, previous)) = sections.last() {
                    u = u.max(f32::next_up(previous));
                }
                if !u.is_finite() {
                    return Err(Invalid("terrain edge UV overflow"));
                }
                sections.push((pair, u));
            }
            arc += edges[i % n].length;
        }
        let mesh =
            geom2d::tessellate_strip(&sections, closed && end - start == n, config.feather_width)?;
        vertices += mesh.vertices.len();
        indices += mesh.indices.len();
        if vertices > geom2d::MAX_GEOM2D_VERTICES || indices > geom2d::MAX_GEOM2D_INDICES {
            return Err(TessellationLimit);
        }
        result.push((id, mesh));
        start = end;
    }
    Ok(result)
}

/// Build a filled closed terrain or a standalone open frieze. Open paths use
/// their left normal, so a left-to-right path has its grass surface above it.
pub fn build_spline_terrain(
    spline: &Spline2d,
    config: &SplineTerrainBuildConfig,
) -> Result<BuiltSplineTerrain2d> {
    positive(config.fill_uv_scale.x)?;
    positive(config.fill_uv_scale.y)?;
    if config.feather_width < 0. || !config.feather_width.is_finite() {
        return Err(Invalid("invalid terrain feather width"));
    }
    let path = Path2d::from_spline(spline, config.curve_tolerance)?;
    let closed = spline.is_closed();
    let mut points = geom2d::flatten_path(&path, config.curve_tolerance)?
        .pop()
        .ok_or(Invalid("missing terrain contour"))?;
    if closed {
        points.pop();
    }
    points.dedup();
    if points.len() < 2 {
        return Err(Invalid("terrain needs two distinct points"));
    }
    let collider_outline = geom2d::simplify_contour(&points, closed, config.collider_tolerance)?;
    let occluder_outline = if closed && config.occluder_max_vertices != 0 {
        Some(geom2d::simplify_to_max_vertices(
            &points,
            true,
            config.occluder_max_vertices.min(64),
        )?)
    } else {
        None
    };
    let fill = if closed {
        let mut mesh = geom2d::triangulate_fill(
            &path,
            &FillStyle2d {
                tolerance: config.curve_tolerance,
                feather_width: config.feather_width,
            },
        )?;
        for v in &mut mesh.vertices {
            v.uv = ((v.position.as_dvec2() - mesh.bounds_min.as_dvec2())
                * config.fill_uv_scale.as_dvec2())
            .as_vec2();
            if !v.uv.is_finite() {
                return Err(Invalid("terrain fill UV overflow"));
            }
        }
        Some(mesh)
    } else {
        None
    };
    let edges = classify(&points, closed, config)?;
    let edge_strips = strips(&points, closed, &edges, config)?;
    Ok(BuiltSplineTerrain2d {
        fill,
        edge_strips,
        collider_outline,
        occluder_outline,
    })
}
