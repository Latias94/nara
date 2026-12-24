//! Simple contours shared by planar fills and solid end caps.
use crate::{Invalid, Result, positive};
use nara_core::Vec2;
#[cfg(feature = "mesh2d")]
use nara_render_data::mesh2d::{Mesh2dAsset, Mesh2dVertex};
use std::f32::consts::{FRAC_PI_2, PI, TAU};

// Bound quadratic intersection checks and ear clipping independently of the mesh budget.
const MAX_POINTS: usize = 4096;

#[derive(Debug, Clone, PartialEq)]
pub struct Profile2d {
    points: Vec<Vec2>,
    closed: bool,
}

fn turn(a: Vec2, b: Vec2, c: Vec2) -> f64 {
    (b.as_dvec2() - a.as_dvec2()).perp_dot(c.as_dvec2() - a.as_dvec2())
}
fn intersects(a: Vec2, b: Vec2, c: Vec2, d: Vec2) -> bool {
    a.min(b).cmple(c.max(d)).all()
        && c.min(d).cmple(a.max(b)).all()
        && turn(a, b, c) * turn(a, b, d) <= 0.
        && turn(c, d, a) * turn(c, d, b) <= 0.
}

impl Profile2d {
    /// Up to 4096 finite points, without crossings or doubled-back edges.
    /// Accepts either winding and an optional duplicate closing point.
    pub fn from_points(points: impl AsRef<[Vec2]>, closed: bool) -> Result<Self> {
        let mut points = points.as_ref();
        if closed && points.len() > 1 && points.first() == points.last() {
            points = &points[..points.len() - 1];
        }
        let n = points.len();
        if n < 2 + usize::from(closed) || n > MAX_POINTS || points.iter().any(|p| !p.is_finite()) {
            return Err(Invalid("invalid profile size or coordinates"));
        }
        let edges = n - usize::from(!closed);
        for i in 0..edges {
            let (a, b) = (points[i], points[(i + 1) % n]);
            if (b - a).try_normalize().is_none() {
                return Err(Invalid("degenerate profile edge"));
            }
            if closed || i + 1 < edges {
                let c = points[(i + 2) % n];
                if turn(a, b, c) == 0. && (b - a).dot(c - b) < 0. {
                    return Err(Invalid("profile doubles back"));
                }
            }
            for j in i + 2..edges {
                if closed && i == 0 && j == n - 1 {
                    continue;
                }
                if intersects(a, b, points[j], points[(j + 1) % n]) {
                    return Err(Invalid("self-intersecting profile"));
                }
            }
        }
        let profile = Self {
            points: points.to_vec(),
            closed,
        };
        positive(profile.perimeter())?;
        if closed {
            positive(profile.signed_area().abs())?;
        }
        Ok(profile)
    }

    pub fn points(&self) -> &[Vec2] {
        &self.points
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    pub(crate) fn edges(&self) -> usize {
        self.points.len() - usize::from(!self.closed)
    }

    pub(crate) fn point(&self, i: usize) -> Vec2 {
        self.points[i % self.points.len()]
    }

    pub fn signed_area(&self) -> f32 {
        if !self.closed {
            return 0.;
        }
        (0.5 * self.points[1..]
            .windows(2)
            .map(|p| turn(self.points[0], p[0], p[1]))
            .sum::<f64>()) as f32
    }

    pub fn is_ccw(&self) -> bool {
        self.signed_area() > 0.
    }

    pub fn ensure_ccw(&mut self) {
        if self.closed && !self.is_ccw() {
            self.points[1..].reverse();
        }
    }

    pub fn perimeter(&self) -> f32 {
        (0..self.edges())
            .map(|i| self.point(i).distance(self.point(i + 1)))
            .sum()
    }

    pub fn bounds(&self) -> (Vec2, Vec2) {
        self.points
            .iter()
            .fold((self.points[0], self.points[0]), |(lo, hi), &p| {
                (lo.min(p), hi.max(p))
            })
    }

    pub fn rect(size: Vec2) -> Result<Self> {
        positive(size.x)?;
        positive(size.y)?;
        let h = size * 0.5;
        Self::from_points([-h, Vec2::new(h.x, -h.y), h, Vec2::new(-h.x, h.y)], true)
    }

    pub fn rounded_rect(size: Vec2, radius: f32, corner_segments: u32) -> Result<Self> {
        positive(radius)?;
        if !size.is_finite()
            || size.min_element() * 0.5 < radius
            || corner_segments == 0
            || corner_segments as usize >= MAX_POINTS / 4
        {
            return Err(Invalid("invalid rounded rectangle"));
        }
        let inset = size * 0.5 - Vec2::splat(radius);
        let mut points = Vec::new();
        for (i, dir) in [Vec2::X, Vec2::Y, Vec2::NEG_X, Vec2::NEG_Y]
            .into_iter()
            .enumerate()
        {
            let center = inset * (dir + dir.perp());
            for j in 0..=corner_segments {
                let radial = if j == 0 {
                    dir
                } else if j == corner_segments {
                    dir.perp()
                } else {
                    Vec2::from_angle(FRAC_PI_2 * (i as f32 + j as f32 / corner_segments as f32))
                };
                let p = center + radius * radial;
                if points.last() != Some(&p) {
                    points.push(p);
                }
            }
        }
        Self::from_points(points, true)
    }

    pub fn circle(radius: f32, segments: u32) -> Result<Self> {
        Self::regular_polygon(radius, segments)
    }

    pub fn regular_polygon(radius: f32, sides: u32) -> Result<Self> {
        positive(radius)?;
        if !(3..=MAX_POINTS as u32).contains(&sides) {
            return Err(Invalid("invalid polygon side count"));
        }
        let points = (0..sides)
            .map(|i| radius * Vec2::from_angle(TAU * i as f32 / sides as f32))
            .collect::<Vec<_>>();
        Self::from_points(points, true)
    }

    /// Centered on X, with the base on Y=0 and a half-ellipse above the jambs.
    pub fn arch(width: f32, straight_height: f32, arch_height: f32, segments: u32) -> Result<Self> {
        positive(width)?;
        positive(straight_height)?;
        positive(arch_height)?;
        if !(2..=MAX_POINTS as u32 - 3).contains(&segments) {
            return Err(Invalid("invalid arch resolution"));
        }
        let x = width * 0.5;
        let mut p = vec![
            Vec2::new(-x, 0.),
            Vec2::new(x, 0.),
            Vec2::new(x, straight_height),
        ];
        for i in 1..segments {
            let (s, c) = (PI * i as f32 / segments as f32).sin_cos();
            p.push(Vec2::new(x * c, straight_height + arch_height * s));
        }
        p.push(Vec2::new(-x, straight_height));
        Self::from_points(p, true)
    }

    // Keep a circular list of original indices. Only the two neighbors can become
    // new ears after a clip. Points on a diagonal block it to avoid T-junctions.
    pub(crate) fn triangles(&self) -> Result<Vec<[u32; 3]>> {
        if !self.closed {
            return Err(Invalid("caps and fills require a closed profile"));
        }
        let n = self.points.len();
        let mut next: Vec<_> = (0..n).map(|i| (i + 1) % n).collect();
        let mut prev: Vec<_> = (0..n).map(|i| (i + n - 1) % n).collect();
        if !self.is_ccw() {
            std::mem::swap(&mut next, &mut prev);
        }
        let ear = |i: usize, prev: &[usize], next: &[usize]| {
            let [a, b, c] = [prev[i], i, next[i]].map(|j| self.points[j]);
            if turn(a, b, c) <= 0. {
                return false;
            }
            let mut j = next[next[i]];
            while j != prev[i] {
                let p = self.points[j];
                if turn(a, b, p) >= 0. && turn(b, c, p) >= 0. && turn(c, a, p) >= 0. {
                    return false;
                }
                j = next[j];
            }
            true
        };
        let mut ears: Vec<_> = (0..n).filter(|&i| ear(i, &prev, &next)).collect();
        let mut result = Vec::with_capacity(n - 2);
        while result.len() < n - 2 {
            let i = ears.pop().ok_or(Invalid("profile has no valid ear"))?;
            if next[i] == i || !ear(i, &prev, &next) {
                continue;
            }
            let (a, c) = (prev[i], next[i]);
            result.push([a as u32, i as u32, c as u32]);
            next[a] = c;
            prev[c] = a;
            next[i] = i;
            ears.extend([a, c]);
        }
        Ok(result)
    }

    #[cfg(feature = "mesh2d")]
    pub fn to_mesh2d_filled(&self, color: [f32; 4]) -> Result<Mesh2dAsset> {
        let indices = self.triangles()?.into_iter().flatten().collect();
        let (lo, hi) = self.bounds();
        let vertices = self
            .points
            .iter()
            .map(|&position| Mesh2dVertex {
                position,
                uv: (position - lo) / (hi - lo),
                color,
            })
            .collect();
        Ok(Mesh2dAsset::new(vertices, indices)?)
    }

    /// Uses the render-data strip builder's four-half-width miter limit.
    #[cfg(feature = "mesh2d")]
    pub fn to_mesh2d_stroke(&self, width: f32, color: [f32; 4]) -> Result<Mesh2dAsset> {
        positive(width)?;
        Ok(Mesh2dAsset::polyline_ribbon(
            &self.points,
            width,
            self.closed,
            color,
        )?)
    }
}
