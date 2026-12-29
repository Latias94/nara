use super::*;
use glam::DVec2;
use std::f64::consts::PI;

#[derive(Clone, Copy)]
struct Sample {
    p: DVec2,
    arc: f64,
}

// A dash keeps its source arc coordinates across corners and skipped intervals.
// Odd patterns repeat twice before returning to the same on/off phase.
fn dash(points: &[Vec2], style: &StrokeStyle2d, work: &mut Work) -> Result<Vec<Vec<Sample>>> {
    let mut runs = Vec::new();
    let mut run = Vec::new();
    let pattern = &style.dash_pattern;
    let mut index = 0;
    let mut on = true;
    let mut remaining = f64::INFINITY;
    if !pattern.is_empty() {
        work.charge(pattern.len())?;
        let length = pattern.iter().copied().map(f64::from).sum::<f64>();
        let period = if pattern.len().is_multiple_of(2) {
            length
        } else {
            length * 2.
        };
        // Reject impossible patterns before allocating a vector for every dash.
        let total: f64 = points
            .windows(2)
            .map(|w| w[0].as_dvec2().distance(w[1].as_dvec2()))
            .sum();
        if total / length > (work.0 / pattern.len() + 1) as f64 {
            return Err(Capacity);
        }
        let mut phase = f64::from(style.dash_offset).rem_euclid(period);
        for _ in 0..pattern.len() * 2 {
            remaining = f64::from(pattern[index]);
            if phase < remaining {
                remaining -= phase;
                break;
            }
            phase -= remaining;
            index = (index + 1) % pattern.len();
            on = !on;
        }
    }
    let mut arc = 0.;
    for edge in points.windows(2) {
        let a = edge[0].as_dvec2();
        let b = edge[1].as_dvec2();
        let length = a.distance(b);
        if length == 0. {
            return Err(Degenerate);
        }
        let mut start = 0.;
        while start < length {
            work.charge(1)?;
            let end = (start + remaining).min(length);
            if end <= start {
                return Err(Capacity);
            }
            if on {
                let sample = |s| Sample {
                    p: if s == length {
                        b
                    } else {
                        a + (b - a) * (s / length)
                    },
                    arc: arc + s,
                };
                if run.is_empty() {
                    run.push(sample(start));
                }
                run.push(sample(end));
            }
            if remaining <= length - start {
                if on {
                    if runs.len() >= MAX_GEOM2D_COMMANDS {
                        return Err(Capacity);
                    }
                    runs.push(std::mem::take(&mut run));
                }
                on = !on;
                index = (index + 1) % pattern.len();
                remaining = f64::from(pattern[index]);
            } else {
                remaining -= end - start;
            }
            start = end;
        }
        arc += length;
    }
    if !run.is_empty() {
        runs.push(run);
    }
    if points.first() == points.last()
        && runs.len() > 1
        && runs[0][0].arc == 0.
        && runs
            .last()
            .and_then(|r| r.last())
            .is_some_and(|s| s.arc == arc)
    {
        let mut last = runs.pop().ok_or(InvalidPath)?;
        last.extend(runs[0].iter().skip(1).map(|s| Sample {
            arc: s.arc + arc,
            ..*s
        }));
        runs[0] = last;
    }
    Ok(runs)
}

struct Pen<'a> {
    mesh: &'a mut GeomMesh2d,
    style: &'a StrokeStyle2d,
    radius: f64,
    tolerance: f64,
    // Right edge goes forward, left edge goes backward around the solid.
    sides: [Vec<u32>; 2],
}
impl Pen<'_> {
    fn vertex(&mut self, p: DVec2, arc: f64, v: f32) -> Result<u32> {
        self.mesh.vertex(
            p.as_vec2(),
            Vec2::new((arc / (2. * self.radius)) as f32, v),
            1.,
        )
    }
    fn pair(&mut self, s: Sample, normal: DVec2) -> Result<[u32; 2]> {
        let mut ids = [0; 2];
        for (side, id) in ids.iter_mut().enumerate() {
            *id = self.vertex(
                s.p + normal * if side == 0 { -self.radius } else { self.radius },
                s.arc,
                side as f32,
            )?;
            self.sides[side].push(*id);
        }
        Ok(ids)
    }
    fn steps(&self, angle: f64) -> Result<usize> {
        // Sagitta = 2r sin²(step/4). Limit coarse arcs to quarter turns.
        let step = (4. * (self.tolerance / (2. * self.radius)).min(1.).sqrt().asin()).min(PI * 0.5);
        let count = (angle.abs() / step).ceil().max(1.) as usize;
        if count > MAX_GEOM2D_VERTICES {
            return Err(Capacity);
        }
        Ok(count)
    }
    fn join(&mut self, s: Sample, before: DVec2, after: DVec2) -> Result<([u32; 2], [u32; 2])> {
        let a = before.normalize().perp();
        let b = after.normalize().perp();
        let bisector = (a + b).normalize_or_zero();
        let cos = bisector.dot(b);
        let miter = bisector / cos.max(f64::EPSILON);
        let use_miter = match self.style.join {
            LineJoin2d::Miter { limit } => cos > f64::EPSILON && cos * f64::from(limit) >= 1.,
            _ => false,
        };
        if a == b || use_miter {
            let pair = self.pair(s, miter)?;
            return Ok((pair, pair));
        }
        let cross = a.perp_dot(b);
        let side = usize::from(cross < 0.);
        let sign = if side == 0 { -1. } else { 1. };
        // Avoid an unbounded inner spike at a cusp or a very short segment.
        let reach = self.radius * miter.dot(before.normalize()).abs();
        let available = before.length().min(after.length());
        let scale = if reach > available {
            available / reach
        } else {
            1.
        };
        let inner = s.p - sign * self.radius * scale * miter;
        let anchor = self.vertex(inner, s.arc, (1 - side) as f32)?;
        self.sides[1 - side].push(anchor);
        let angle = cross.atan2(a.dot(b));
        let count = if self.style.join == LineJoin2d::Round {
            self.steps(angle)?.max(2)
        } else {
            1
        };
        let mut first = [anchor; 2];
        let mut last = first;
        for k in 0..=count {
            let normal = if k == count {
                b
            } else if k == 0 {
                a
            } else {
                DVec2::from_angle(angle * k as f64 / count as f64).rotate(a)
            };
            let id = self.vertex(s.p + normal * (self.radius * sign), s.arc, side as f32)?;
            self.sides[side].push(id);
            if k == 0 {
                first[side] = id;
            } else {
                self.mesh.triangle(anchor, last[side], id)?;
            }
            last[side] = id;
        }
        Ok((first, last))
    }
    fn cap(&mut self, s: Sample, dir: DVec2, ids: [u32; 2], outline: &mut Vec<u32>) -> Result<()> {
        if self.style.cap != LineCap2d::Round {
            return Ok(());
        }
        let n = self.steps(PI)?.next_multiple_of(2);
        let center = self.vertex(s.p, s.arc, 0.5)?;
        let mut prev = ids[0];
        for i in 1..n {
            let (sin, cos) = (PI * i as f64 / n as f64).sin_cos();
            let p = s.p + (dir * sin - dir.perp() * cos) * self.radius;
            let v = if self.mesh.vertices[ids[0] as usize].uv.y == 0. {
                (1. - cos) * 0.5
            } else {
                (1. + cos) * 0.5
            };
            let id = self.vertex(p, s.arc, v as f32)?;
            self.mesh.triangle(center, prev, id)?;
            outline.push(id);
            prev = id;
        }
        self.mesh.triangle(center, prev, ids[1])
    }
    fn segment(&mut self, a: [u32; 2], b: [u32; 2]) -> Result<()> {
        self.mesh.quad(a[0], b[0], b[1], a[1])
    }
    fn draw(mut self, samples: &[Sample], closed: bool) -> Result<()> {
        let n = samples.len() - 1;
        let start = samples[0];
        let end = samples[n];
        let first_delta = samples[1].p - start.p;
        let last_delta = end.p - samples[n - 1].p;
        if samples.windows(2).any(|p| p[0].p == p[1].p) {
            return Err(Capacity);
        }
        let extension = if self.style.cap == LineCap2d::Square {
            self.radius
        } else {
            0.
        };
        let (seam, first) = if closed {
            self.join(start, last_delta, first_delta)?
        } else {
            let d = first_delta.normalize();
            let pair = self.pair(
                Sample {
                    p: start.p - d * extension,
                    ..start
                },
                d.perp(),
            )?;
            (pair, pair)
        };
        let mut prev = first;
        for w in samples.windows(3) {
            let (incoming, outgoing) = self.join(w[1], w[1].p - w[0].p, w[2].p - w[1].p)?;
            self.segment(prev, incoming)?;
            prev = outgoing;
        }
        let feather = self.style.feather_width;
        if closed {
            let mut final_pair = seam;
            for (side, id) in final_pair.iter_mut().enumerate() {
                let p = self.mesh.vertices[*id as usize].position;
                *id = self.vertex(p.as_dvec2(), end.arc, side as f32)?;
                self.sides[side].push(*id);
            }
            self.segment(prev, final_pair)?;
            self.sides[1].reverse();
            for side in &self.sides {
                self.mesh.fringe(side, feather)?;
            }
        } else {
            let d = last_delta.normalize();
            let last = self.pair(
                Sample {
                    p: end.p + d * extension,
                    ..end
                },
                d.perp(),
            )?;
            self.segment(prev, last)?;
            let mut ring = std::mem::take(&mut self.sides[0]);
            self.cap(end, d, last, &mut ring)?;
            ring.extend(self.sides[1].iter().rev());
            self.cap(
                start,
                -first_delta.normalize(),
                [first[1], first[0]],
                &mut ring,
            )?;
            self.mesh.fringe(&ring, feather)?;
        }
        Ok(())
    }
}

/// Stroke each contour in source arc-length space. V runs from right to left.
pub fn tessellate_stroke(
    path: &Path2d,
    style: &StrokeStyle2d,
    tolerance: f32,
) -> Result<GeomMesh2d> {
    positive(style.width)?;
    nonnegative(style.feather_width)?;
    if !style.dash_offset.is_finite() {
        return Err(NonFinite);
    }
    if let LineJoin2d::Miter { limit } = style.join {
        positive(limit)?;
    }
    if style.dash_pattern.len() > MAX_GEOM2D_COMMANDS {
        return Err(Capacity);
    }
    for &d in &style.dash_pattern {
        positive(d)?;
    }
    let mut mesh = GeomMesh2d::empty();
    let mut work = Work(MAX_GEOM2D_VERTICES);
    for points in flatten_path(path, tolerance)? {
        if points.len() < 2 {
            return Err(Degenerate);
        }
        let runs = dash(&points, style, &mut work)?;
        let closed = points.first() == points.last() && runs.len() == 1;
        for run in runs {
            let pen = Pen {
                mesh: &mut mesh,
                style,
                radius: f64::from(style.width) * 0.5,
                tolerance: f64::from(tolerance),
                sides: Default::default(),
            };
            pen.draw(
                &run,
                closed && run.first().map(|v| v.p) == run.last().map(|v| v.p),
            )?;
        }
    }
    if mesh.indices.is_empty() {
        return Err(Degenerate);
    }
    Ok(mesh)
}
