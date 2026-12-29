use super::*;
use glam::DVec2;

impl Path2d {
    /// Reuse the spline's cubic hull subdivision. A second pass one level deeper
    /// detects truncated branches without exposing spline internals.
    pub fn from_spline(spline: &Spline2d, tolerance: f32) -> Result<Self> {
        positive(tolerance)?;
        let count = spline.segment_count();
        if count >= MAX_GEOM2D_COMMANDS {
            return Err(Capacity);
        }
        let depth = ((MAX_GEOM2D_VERTICES - 1) / count).ilog2().min(16);
        let mut points = spline.sample_adaptive_polyline(tolerance, depth - 1);
        if points.len() > MAX_GEOM2D_COMMANDS
            || spline.sample_adaptive_polyline(tolerance, depth).len() != points.len()
        {
            return Err(Capacity);
        }
        if spline.is_closed() {
            points.pop();
        }
        Self::from_polygon(&points, spline.is_closed())
    }
}

pub(super) fn distance_squared(p: DVec2, a: DVec2, b: DVec2) -> f64 {
    let d = b - a;
    if d == DVec2::ZERO {
        return p.distance_squared(a);
    }
    p.distance_squared(a + d * ((p - a).dot(d) / d.length_squared()).clamp(0., 1.))
}

struct Flattener {
    remaining: usize,
    tolerance_squared: f64,
    work: Work,
}
impl Flattener {
    fn emit(&mut self, out: &mut Vec<Vec2>, point: Vec2) -> Result<()> {
        self.remaining = self.remaining.checked_sub(1).ok_or(Capacity)?;
        out.push(point);
        Ok(())
    }
    // The convex hull lies inside the chord capsule when both controls do.
    // Check distance to the finite segment to catch collinear reversals too.
    fn cubic(&mut self, out: &mut Vec<Vec2>, [a, b, c, d]: [DVec2; 4], depth: u32) -> Result<()> {
        self.work.charge(1)?;
        // Certify the chord actually returned to the caller. At extreme scales
        // distinct f64 subdivision points can quantize to the same f32 sample.
        let start = a.as_vec2().as_dvec2();
        let end = d.as_vec2().as_dvec2();
        if a.distance_squared(start).max(d.distance_squared(end)) > self.tolerance_squared {
            return Err(Capacity);
        }
        if distance_squared(b, start, end).max(distance_squared(c, start, end))
            <= self.tolerance_squared
        {
            return self.emit(out, d.as_vec2());
        }
        if depth == 32 {
            return Err(Capacity);
        }
        let ab = (a + b) * 0.5;
        let bc = (b + c) * 0.5;
        let cd = (c + d) * 0.5;
        let left = (ab + bc) * 0.5;
        let right = (bc + cd) * 0.5;
        let mid = (left + right) * 0.5;
        self.cubic(out, [a, ab, left, mid], depth + 1)?;
        self.cubic(out, [mid, right, cd, d], depth + 1)
    }
}

/// Flatten each subpath independently. An explicit Close repeats the start once.
pub fn flatten_path(path: &Path2d, tolerance: f32) -> Result<Vec<Vec<Vec2>>> {
    positive(tolerance)?;
    let mut f = Flattener {
        remaining: MAX_GEOM2D_VERTICES,
        tolerance_squared: f64::from(tolerance).powi(2),
        work: Work::new(),
    };
    let mut contours = Vec::new();
    for &command in path.commands() {
        if matches!(command, PathCommand2d::MoveTo(_)) {
            contours.push(Vec::new());
        }
        let out = contours.last_mut().ok_or(InvalidPath)?;
        match command {
            PathCommand2d::MoveTo(p) | PathCommand2d::LineTo(p) => f.emit(out, p)?,
            PathCommand2d::Close => {
                if out.len() == 1 || out.last() != out.first() {
                    f.emit(out, out[0])?;
                }
            }
            PathCommand2d::QuadTo { ctrl, to } => {
                // Degree elevation keeps both curve types on the same error test.
                let a = out.last().ok_or(InvalidPath)?.as_dvec2();
                let b = ctrl.as_dvec2();
                let d = to.as_dvec2();
                f.cubic(out, [a, (a + 2. * b) / 3., (d + 2. * b) / 3., d], 0)?;
            }
            PathCommand2d::CubicTo { ctrl1, ctrl2, to } => {
                let a = *out.last().ok_or(InvalidPath)?;
                f.cubic(out, [a, ctrl1, ctrl2, to].map(|p| p.as_dvec2()), 0)?;
            }
        }
    }
    Ok(contours)
}
