use nara_core::{Affine2, Vec2};
use nara_ecs::Component;
use nara_scene::spatial::Transform2d;

/// A local-space simple ring with 3 to 16 corners. Inline storage keeps obstacles Copy.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NavPolygon2d {
    points: [Vec2; 16],
    len: u8,
}

impl NavPolygon2d {
    #[must_use]
    pub fn new(vertices: &[Vec2]) -> Option<Self> {
        if !(3..=16).contains(&vertices.len()) || !vertices.iter().all(|v| v.is_finite()) {
            return None;
        }
        use crate::query2d::surface::orient;
        let count = vertices.len();
        let point = |i: usize| vertices[i % count].as_dvec2();
        for i in 0..count {
            let (a, b, c) = (point(i), point(i + 1), point(i + 2));
            if a == b || (orient(a, b, c) == 0. && (b - a).dot(c - b) < 0.) {
                return None;
            }
            for j in i + 2..count {
                if i == 0 && j + 1 == count {
                    continue;
                }
                let (c, d) = (point(j), point(j + 1));
                if a.min(b).cmple(c.max(d)).all()
                    && c.min(d).cmple(a.max(b)).all()
                    && orient(a, b, c) * orient(a, b, d) <= 0.
                    && orient(c, d, a) * orient(c, d, b) <= 0.
                {
                    return None;
                }
            }
        }
        let mut points = [Vec2::ZERO; 16];
        points[..vertices.len()].copy_from_slice(vertices);
        Some(Self {
            points,
            len: vertices.len() as u8,
        })
    }
    #[must_use]
    pub fn vertices(&self) -> &[Vec2] {
        &self.points[..self.len as usize]
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum NavObstacleShape2d {
    /// Uses the component's radius.
    #[default]
    Circle,
    Box {
        half_extents: Vec2,
    },
    Polygon(NavPolygon2d),
}

/// Local shape transformed by the full entity hierarchy. Avoidance uses a bounding disc.
#[derive(Clone, Copy, Debug, PartialEq, Component)]
#[require(Transform2d)]
pub struct NavObstacle2d {
    pub radius: f32,
    pub shape: NavObstacleShape2d,
    pub avoid: bool,
    pub carve: bool,
    pub enabled: bool,
    /// Extra world-space clearance. Polygon padding uses square-ended edge strips.
    pub padding: f32,
}

impl Default for NavObstacle2d {
    fn default() -> Self {
        Self::circle(12.)
    }
}

impl NavObstacle2d {
    #[must_use]
    pub const fn circle(radius: f32) -> Self {
        Self {
            radius,
            shape: NavObstacleShape2d::Circle,
            avoid: true,
            carve: false,
            enabled: true,
            padding: 0.,
        }
    }
    #[must_use]
    pub const fn rectangle(half_extents: Vec2) -> Self {
        Self {
            shape: NavObstacleShape2d::Box { half_extents },
            ..Self::circle(0.)
        }
    }
    #[must_use]
    pub fn polygon(vertices: &[Vec2]) -> Option<Self> {
        Some(Self {
            shape: NavObstacleShape2d::Polygon(NavPolygon2d::new(vertices)?),
            ..Self::circle(0.)
        })
    }
    #[must_use]
    pub const fn with_radius(mut self, radius: f32) -> Self {
        self.radius = radius;
        self
    }
    #[must_use]
    pub const fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
    #[must_use]
    pub const fn with_carve(mut self, carve: bool) -> Self {
        self.carve = carve;
        self
    }
    #[must_use]
    pub const fn with_avoid(mut self, avoid: bool) -> Self {
        self.avoid = avoid;
        self
    }
    #[must_use]
    pub const fn with_padding(mut self, padding: f32) -> Self {
        self.padding = padding;
        self
    }

    pub(crate) fn world_shape(
        &self,
        pose: Affine2,
        rings: &mut Vec<Vec<glam::DVec2>>,
    ) -> Option<f32> {
        if !self.enabled || !self.padding.is_finite() || self.padding < 0. || !pose.is_finite() {
            return None;
        }
        let padding = self.padding;
        let mut corners = Vec::new();
        let radius = match &self.shape {
            NavObstacleShape2d::Circle => {
                if !self.radius.is_finite() || self.radius <= 0. {
                    return None;
                }
                // Largest singular value includes shear from nonuniformly scaled parents.
                let [x, y] = [pose.matrix2.x_axis, pose.matrix2.y_axis];
                let scale = ((x + y.perp()).length() + (x - y.perp()).length()) * 0.5;
                let r = self.radius * scale + padding;
                if self.carve {
                    let step = std::f32::consts::TAU / 16.;
                    let extent = r / (step * 0.5).cos();
                    corners.extend((0..16).map(|i| {
                        pose.translation.as_dvec2()
                            + (Vec2::from_angle((i as f32 + 0.5) * step) * extent).as_dvec2()
                    }));
                }
                r
            }
            shape => {
                let rect;
                let vertices = match shape {
                    NavObstacleShape2d::Box { half_extents: h }
                        if h.min_element() > 0. && h.is_finite() =>
                    {
                        rect = [-*h, Vec2::new(h.x, -h.y), *h, Vec2::new(-h.x, h.y)];
                        &rect[..]
                    }
                    NavObstacleShape2d::Polygon(p) => p.vertices(),
                    _ => return None,
                };
                let mut radius = 0_f32;
                for &v in vertices {
                    let offset = pose.transform_vector2(v);
                    radius = radius.max(offset.length());
                    if self.carve {
                        corners.push(pose.translation.as_dvec2() + offset.as_dvec2());
                    }
                }
                if !radius.is_finite() || corners.iter().any(|p| !p.is_finite()) {
                    return None;
                }
                if self.carve {
                    // Canonical winding and first vertex also stabilize the order of padding cuts.
                    let first = (0..corners.len()).min_by(|&a, &b| {
                        corners[a]
                            .x
                            .total_cmp(&corners[b].x)
                            .then_with(|| corners[a].y.total_cmp(&corners[b].y))
                    })?;
                    corners.rotate_left(first);
                    if crate::query2d::surface::orient(
                        corners[corners.len() - 1],
                        corners[0],
                        corners[1],
                    ) < 0.
                    {
                        corners[1..].reverse();
                    }
                }
                if self.carve && padding > 0. {
                    for (&a, &b) in corners.iter().zip(corners.iter().cycle().skip(1)) {
                        let along = (b - a).normalize_or_zero() * f64::from(padding);
                        let side = along.perp();
                        rings.push(vec![
                            a - along - side,
                            b + along - side,
                            b + along + side,
                            a - along + side,
                        ]);
                    }
                }
                radius + padding
            }
        };
        if !radius.is_finite() || radius <= 0. {
            return None;
        }
        if self.carve {
            rings.push(corners);
        }
        Some(radius)
    }
}
