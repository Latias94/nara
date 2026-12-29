//! Bounded CPU geometry contracts. The baseline accepts linear contours, triangle
//! fills and single butt-capped segments. Unsupported styles fail explicitly.
#![forbid(unsafe_code)]

use crate::{Vec2, spline::Spline2d};

pub const MAX_GEOM2D_VERTICES: usize = 1 << 20;
pub const MAX_GEOM2D_INDICES: usize = 3 * MAX_GEOM2D_VERTICES;
pub const MAX_GEOM2D_COMMANDS: usize = 1 << 16;
pub const MAX_GEOM2D_SUBPATHS: usize = 1024;
pub const MAX_GEOM2D_HOLES: usize = MAX_GEOM2D_SUBPATHS - 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Geom2dError {
    #[error("non-finite geometry")]
    NonFinite,
    #[error("geometry capacity exceeded")]
    Capacity,
    #[error("degenerate geometry")]
    Degenerate,
    #[error("self-intersecting polygon")]
    SelfIntersecting,
    #[error("invalid or unsupported path")]
    InvalidPath,
    #[error("invalid or unsupported geometry parameter")]
    InvalidParameter,
}
use Geom2dError::*;
type Result<T> = std::result::Result<T, Geom2dError>;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PathCommand2d {
    MoveTo(Vec2),
    LineTo(Vec2),
    QuadTo { ctrl: Vec2, to: Vec2 },
    CubicTo { ctrl1: Vec2, ctrl2: Vec2, to: Vec2 },
    Close,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Path2d {
    commands: Vec<PathCommand2d>,
    subpaths: usize,
}
impl Path2d {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
    pub fn commands(&self) -> &[PathCommand2d] {
        &self.commands
    }
    fn push(&mut self, command: PathCommand2d, points: &[Vec2]) -> Result<()> {
        if self.commands.len() >= MAX_GEOM2D_COMMANDS {
            return Err(Capacity);
        }
        check_points(points)?;
        if matches!(command, PathCommand2d::MoveTo(_)) {
            if self.subpaths >= MAX_GEOM2D_SUBPATHS {
                return Err(Capacity);
            }
            self.subpaths += 1;
        } else if matches!(self.commands.last(), None | Some(PathCommand2d::Close)) {
            return Err(InvalidPath);
        }
        self.commands.push(command);
        Ok(())
    }
    pub fn move_to(&mut self, to: Vec2) -> Result<()> {
        self.push(PathCommand2d::MoveTo(to), &[to])
    }
    pub fn line_to(&mut self, to: Vec2) -> Result<()> {
        self.push(PathCommand2d::LineTo(to), &[to])
    }
    pub fn quad_to(&mut self, ctrl: Vec2, to: Vec2) -> Result<()> {
        self.push(PathCommand2d::QuadTo { ctrl, to }, &[ctrl, to])
    }
    pub fn cubic_to(&mut self, ctrl1: Vec2, ctrl2: Vec2, to: Vec2) -> Result<()> {
        self.push(
            PathCommand2d::CubicTo { ctrl1, ctrl2, to },
            &[ctrl1, ctrl2, to],
        )
    }
    pub fn close(&mut self) -> Result<()> {
        self.push(PathCommand2d::Close, &[])
    }
    pub fn from_polygon(points: &[Vec2], closed: bool) -> Result<Self> {
        if points.len() < 2 + usize::from(closed) {
            return Err(Degenerate);
        }
        if points.len() > MAX_GEOM2D_COMMANDS - usize::from(closed) {
            return Err(Capacity);
        }
        let mut path = Self::new();
        path.move_to(points[0])?;
        for &p in &points[1..] {
            path.line_to(p)?;
        }
        if closed {
            path.close()?;
        }
        Ok(path)
    }
    pub fn from_spline(spline: &Spline2d, tolerance: f32) -> Result<Self> {
        positive(tolerance)?;
        let budget = (MAX_GEOM2D_COMMANDS - 1) / spline.segment_count();
        let depth = budget.checked_ilog2().ok_or(Capacity)?;
        let mut points = spline.sample_adaptive_polyline(tolerance, depth);
        if spline.is_closed() {
            points.pop();
        }
        Self::from_polygon(&points, spline.is_closed())
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LineJoin2d {
    Miter { limit: f32 },
    Bevel,
    Round,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineCap2d {
    Butt,
    Square,
    Round,
}
#[derive(Debug, Clone, PartialEq)]
pub struct StrokeStyle2d {
    pub width: f32,
    pub join: LineJoin2d,
    pub cap: LineCap2d,
    pub dash_pattern: Vec<f32>,
    pub dash_offset: f32,
    pub feather_width: f32,
}
impl Default for StrokeStyle2d {
    fn default() -> Self {
        Self {
            width: 1.,
            join: LineJoin2d::Miter { limit: 4. },
            cap: LineCap2d::Butt,
            dash_pattern: Vec::new(),
            dash_offset: 0.,
            feather_width: 0.,
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FillStyle2d {
    pub tolerance: f32,
    pub feather_width: f32,
}
impl Default for FillStyle2d {
    fn default() -> Self {
        Self {
            tolerance: 0.25,
            feather_width: 0.,
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GeomVertex2d {
    pub position: Vec2,
    pub uv: Vec2,
    pub coverage: f32,
}
#[derive(Debug, Clone, PartialEq)]
pub struct GeomMesh2d {
    pub vertices: Vec<GeomVertex2d>,
    pub indices: Vec<u32>,
    pub bounds_min: Vec2,
    pub bounds_max: Vec2,
}

fn positive(value: f32) -> Result<()> {
    if !value.is_finite() {
        Err(NonFinite)
    } else if value <= 0. {
        Err(InvalidParameter)
    } else {
        Ok(())
    }
}
fn check_points(points: &[Vec2]) -> Result<()> {
    if points.len() > MAX_GEOM2D_VERTICES {
        return Err(Capacity);
    }
    if points.iter().any(|p| !p.is_finite()) {
        return Err(NonFinite);
    }
    Ok(())
}
/// The initial validator only certifies triangles.
pub fn validate_simple_polygon(points: &[Vec2]) -> Result<()> {
    check_points(points)?;
    if points.len() < 3 {
        return Err(Degenerate);
    }
    let &[a, b, c] = points else {
        return Err(InvalidPath);
    };
    let area = (b - a).perp_dot(c - a);
    if !area.is_finite() {
        return Err(NonFinite);
    }
    if area == 0.0 {
        return Err(Degenerate);
    }
    Ok(())
}

/// Closed subpaths repeat the start point at the end.
pub fn flatten_path(path: &Path2d, tolerance: f32) -> Result<Vec<Vec<Vec2>>> {
    positive(tolerance)?;
    let mut contours = Vec::new();
    for &command in path.commands() {
        match command {
            PathCommand2d::MoveTo(p) => contours.push(vec![p]),
            PathCommand2d::LineTo(p) => contours.last_mut().ok_or(InvalidPath)?.push(p),
            PathCommand2d::Close => {
                let contour = contours.last_mut().ok_or(InvalidPath)?;
                contour.push(contour[0]);
            }
            _ => return Err(InvalidPath),
        }
    }
    Ok(contours)
}
/// Conservative baseline preserves every sample within the requested budget.
pub fn simplify_rdp(points: &[Vec2], tolerance: f32, max_vertices: usize) -> Result<Vec<Vec2>> {
    positive(tolerance)?;
    check_points(points)?;
    if points.len() > max_vertices {
        return Err(Capacity);
    }
    Ok(points.to_vec())
}
fn mesh(points: &[Vec2], indices: Vec<u32>) -> Result<GeomMesh2d> {
    check_points(points)?;
    let bounds_min = points.iter().copied().fold(points[0], Vec2::min);
    let bounds_max = points.iter().copied().fold(points[0], Vec2::max);
    let extent = bounds_max - bounds_min;
    if !extent.is_finite() {
        return Err(NonFinite);
    }
    if extent.min_element() <= 0. {
        return Err(Degenerate);
    }
    let vertices = points
        .iter()
        .map(|&position| GeomVertex2d {
            position,
            uv: (position - bounds_min) / extent,
            coverage: 1.,
        })
        .collect();
    Ok(GeomMesh2d {
        vertices,
        indices,
        bounds_min,
        bounds_max,
    })
}
pub fn triangulate_fill(path: &Path2d, style: &FillStyle2d) -> Result<GeomMesh2d> {
    if style.feather_width != 0. {
        return Err(InvalidParameter);
    }
    let contours = flatten_path(path, style.tolerance)?;
    let [contour] = contours.as_slice() else {
        return Err(InvalidPath);
    };
    if contour.first() != contour.last() {
        return Err(InvalidPath);
    }
    let points = &contour[..contour.len() - 1];
    validate_simple_polygon(points)?;
    let mut indices = vec![0, 1, 2];
    if (points[1] - points[0]).perp_dot(points[2] - points[0]) < 0. {
        indices.swap(1, 2);
    }
    mesh(points, indices)
}
pub fn tessellate_stroke(
    path: &Path2d,
    style: &StrokeStyle2d,
    tolerance: f32,
) -> Result<GeomMesh2d> {
    positive(style.width)?;
    positive(tolerance)?;
    if let LineJoin2d::Miter { limit } = style.join {
        positive(limit)?;
    }
    if style.feather_width != 0.
        || style.cap != LineCap2d::Butt
        || !style.dash_pattern.is_empty()
        || !style.dash_offset.is_finite()
    {
        return Err(InvalidParameter);
    }
    let &[PathCommand2d::MoveTo(a), PathCommand2d::LineTo(b)] = path.commands() else {
        return Err(InvalidPath);
    };
    let n = (b - a).try_normalize().ok_or(Degenerate)?.perp() * (style.width * 0.5);
    mesh(&[a - n, b - n, b + n, a + n], vec![0, 1, 2, 0, 2, 3])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn closed_spline_has_one_closing_edge() {
        let spline =
            Spline2d::try_catmull_rom([Vec2::ZERO, Vec2::X, Vec2::Y], Default::default(), true)
                .unwrap();
        let path = Path2d::from_spline(&spline, 0.1).unwrap();
        assert_eq!(path.commands().last(), Some(&PathCommand2d::Close));
        let contours = flatten_path(&path, 0.1).unwrap();
        let contour = &contours[0];
        assert_eq!(contour.first(), contour.last());
        assert_ne!(contour[contour.len() - 2], contour[0]);
        assert_eq!(Path2d::from_spline(&spline, 0.0), Err(InvalidParameter));
    }

    #[test]
    fn baseline_paths_are_checked_and_deterministic() {
        let mut path = Path2d::new();
        assert_eq!(path.close(), Err(InvalidPath));
        assert_eq!(path.move_to(Vec2::NAN), Err(NonFinite));
        path.move_to(Vec2::ZERO).unwrap();
        path.line_to(Vec2::Y).unwrap();
        assert_eq!(
            tessellate_stroke(&path, &StrokeStyle2d::default(), 0.1)
                .unwrap()
                .indices
                .len(),
            6
        );
        path.line_to(Vec2::X).unwrap();
        path.close().unwrap();
        let mesh = triangulate_fill(&path, &FillStyle2d::default()).unwrap();
        assert_eq!(mesh.indices, [0, 2, 1]);
        assert_eq!((mesh.bounds_min, mesh.bounds_max), (Vec2::ZERO, Vec2::ONE));
        assert_eq!(simplify_rdp(&[Vec2::ZERO, Vec2::X], 0.1, 1), Err(Capacity));
    }
}
