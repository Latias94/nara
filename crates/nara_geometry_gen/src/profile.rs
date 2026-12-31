//! Simple contours shared by planar fills and solid end caps.
use crate::{Invalid, Result, positive};
use nara_core::{Vec2, geom2d};
use std::f32::consts::{FRAC_PI_2, PI, TAU};

// Bound quadratic intersection checks and ear clipping independently of the mesh budget.
const MAX_POINTS: usize = 4096;

#[derive(Debug, Clone, PartialEq)]
pub struct Profile2d {
    points: Vec<Vec2>,
    closed: bool,
}

impl Profile2d {
    /// Up to 4096 finite points, without crossings or doubled-back edges.
    /// Accepts either winding and an optional duplicate closing point.
    pub fn from_points(points: impl AsRef<[Vec2]>, closed: bool) -> Result<Self> {
        let mut points = points.as_ref();
        if closed && points.len() > 1 && points.first() == points.last() {
            points = &points[..points.len() - 1];
        }
        if points.len() > MAX_POINTS {
            return Err(Invalid("invalid profile size"));
        }
        if closed {
            geom2d::validate_simple_polygon(points)?;
        } else {
            geom2d::validate_simple_polyline(points)?;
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
        geom2d::signed_area(&self.points) as f32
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
        self.perimeter_f64() as f32
    }

    pub(crate) fn perimeter_f64(&self) -> f64 {
        (0..self.edges()).map(|i| self.edge_length(i)).sum()
    }

    pub(crate) fn edge_length(&self, i: usize) -> f64 {
        self.point(i)
            .as_dvec2()
            .distance(self.point(i + 1).as_dvec2())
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

    /// Returns counterclockwise triangle indices into the original closed profile.
    pub fn triangles(&self) -> Result<Vec<[u32; 3]>> {
        if !self.closed {
            return Err(Invalid("caps and fills require a closed profile"));
        }
        Ok(geom2d::triangulate_polygon(&self.points)?)
    }
}
