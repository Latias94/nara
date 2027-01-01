use crate::spatial::Transform;
use nara_core::Vec2;
use nara_ecs::Component;
use nara_reflect::{ComponentCodecError, Schema};

/// A centered 2D box or circle in local coordinates.
#[derive(Component, Schema, Debug, Clone, Copy, PartialEq)]
#[schema(
    crate = "nara_reflect",
    id = "nara.ColliderSource",
    validate = Self::validate,
    version = 1,
    default,
    alias = "Collider 2D",
    component_capabilities(scene, inspect, edit),
    field_capabilities(scene, inspect, edit)
)]
pub struct ColliderSource {
    /// Used for a box when `radius` is absent.
    #[schema(alias = "Box Half Extents")]
    pub half_extents: Vec2,
    /// Selects a circle when present.
    #[schema(alias = "Circle Radius")]
    pub radius: Option<f32>,
}

impl ColliderSource {
    fn validate(&self) -> Result<(), ComponentCodecError> {
        match self.radius {
            Some(radius) if !(radius.is_finite() && radius > 0.0) => Err(
                ComponentCodecError::invalid_field("radius", "a positive finite radius"),
            ),
            None if !(self.half_extents.is_finite() && self.half_extents.min_element() > 0.0) => {
                Err(ComponentCodecError::invalid_field(
                    "half_extents",
                    "positive finite half extents",
                ))
            }
            _ => Ok(()),
        }
    }
}
impl ColliderGeometrySource {
    fn validate(&self) -> Result<(), ComponentCodecError> {
        self.shape.validate()
    }
}
impl Default for ColliderSource {
    fn default() -> Self {
        Self {
            half_extents: Vec2::splat(0.5),
            radius: None,
        }
    }
}

/// Explicit geometry takes precedence over the compact box/circle on the same entity.
#[derive(Component, Schema, Debug, Default, Clone, PartialEq)]
#[require(Transform)]
#[schema(
    crate = "nara_reflect",
    id = "nara.ColliderGeometrySource",
    validate = Self::validate,
    version = 1,
    alias = "Collider Geometry 2D",
    component_capabilities(scene, inspect, edit),
    field_capabilities(scene, inspect, edit)
)]
pub struct ColliderGeometrySource {
    #[schema(default)]
    pub shape: ColliderShapeSource,
}

#[derive(Debug, Clone, PartialEq, nara_reflect::SchemaValue)]
pub enum ColliderShapeSource {
    #[schema(discriminant = 0)]
    Rect {
        #[schema(default = Vec2::splat(0.5))]
        half_extents: Vec2,
    },
    #[schema(discriminant = 1)]
    Circle {
        #[schema(default = 0.5)]
        radius: f32,
    },
    #[schema(discriminant = 2)]
    Capsule {
        #[schema(default = 0.5)]
        half_height: f32,
        #[schema(default = 0.25)]
        radius: f32,
        #[schema(default)]
        horizontal: bool,
    },
    #[schema(discriminant = 3)]
    Segment {
        #[schema(default = Vec2::NEG_X)]
        a: Vec2,
        #[schema(default = Vec2::X)]
        b: Vec2,
    },
    #[schema(discriminant = 4)]
    Polyline {
        #[schema(default = vec![Vec2::NEG_X, Vec2::Y, Vec2::X])]
        vertices: Vec<Vec2>,
    },
    #[schema(discriminant = 5)]
    ConvexPolygon {
        #[schema(default = vec![Vec2::ZERO, Vec2::X, Vec2::Y])]
        vertices: Vec<Vec2>,
    },
}

impl Default for ColliderShapeSource {
    fn default() -> Self {
        Self::Capsule {
            half_height: 0.5,
            radius: 0.25,
            horizontal: false,
        }
    }
}

impl From<ColliderSource> for ColliderShapeSource {
    fn from(source: ColliderSource) -> Self {
        match source.radius {
            Some(radius) => Self::Circle { radius },
            None => Self::Rect {
                half_extents: source.half_extents,
            },
        }
    }
}

impl ColliderShapeSource {
    pub fn validate(&self) -> Result<(), ComponentCodecError> {
        let positive = |v: f32| v.is_finite() && v > 0.0;
        let edge = |a: Vec2, b: Vec2| positive((b - a).length_squared());
        let valid = match self {
            Self::Rect { half_extents } => {
                half_extents.is_finite() && half_extents.min_element() > 0.0
            }
            Self::Circle { radius } => positive(*radius),
            Self::Capsule {
                half_height,
                radius,
                ..
            } => positive(*half_height) && positive(*radius),
            Self::Segment { a, b } => edge(*a, *b),
            Self::Polyline { vertices } => {
                vertices.len() >= 2 && vertices.windows(2).all(|pair| edge(pair[0], pair[1]))
            }
            Self::ConvexPolygon { vertices } => {
                vertices.len() >= 3 && vertices.iter().all(|p| p.is_finite()) && {
                    let origin = vertices[0].as_dvec2();
                    let offsets = || vertices.iter().map(|p| p.as_dvec2() - origin);
                    offsets()
                        .find(|v| v.length_squared() > 0.0)
                        .is_some_and(|axis| {
                            offsets().any(|v| axis.perp_dot(v).abs() > axis.length() * 1e-9)
                        })
                }
            }
        };
        if !valid {
            return Err(ComponentCodecError::invalid_field(
                "shape",
                "positive finite dimensions, distinct edge endpoints or a non-collinear hull",
            ));
        }
        Ok(())
    }

    /// Scaled outline in local XY. Closed rings omit the repeated end point.
    pub fn outline(&self, scale: Vec2) -> Result<(Vec<Vec2>, bool), ComponentCodecError> {
        let ring = match self.scaled(scale)? {
            Self::Rect { half_extents: h } => {
                vec![-h, Vec2::new(h.x, -h.y), h, Vec2::new(-h.x, h.y)]
            }
            Self::Segment { a, b } => return Ok((vec![a, b], false)),
            Self::Polyline { vertices } => return Ok((vertices, false)),
            Self::ConvexPolygon { vertices } => vertices,
            Self::Circle { radius } => (0..32)
                .map(|i| Vec2::from_angle(i as f32 * std::f32::consts::TAU / 32.0) * radius)
                .collect(),
            Self::Capsule {
                half_height,
                radius,
                horizontal,
            } => {
                let axis = if horizontal { Vec2::X } else { Vec2::Y };
                let mut points = Vec::with_capacity(34);
                for end in [axis, -axis] {
                    for i in 0..=16 {
                        let angle = (i as f32 / 16.0 - 0.5) * std::f32::consts::PI;
                        points
                            .push(end * half_height + end.rotate(Vec2::from_angle(angle)) * radius);
                    }
                }
                points
            }
        };
        Ok((ring, true))
    }

    /// Bake local scale once, including reflections of ramps and paths.
    pub fn scaled(&self, scale: Vec2) -> Result<Self, ComponentCodecError> {
        self.validate()?;
        let abs = scale.abs();
        if !abs.is_finite() || abs.min_element() == 0.0 {
            return Err(ComponentCodecError::invalid_field(
                "scale",
                "nonzero finite scale",
            ));
        }
        let shape = match self {
            Self::Rect { half_extents } => Self::Rect {
                half_extents: *half_extents * abs,
            },
            Self::Circle { radius } => Self::Circle {
                radius: radius * abs.max_element(),
            },
            Self::Capsule {
                half_height,
                radius,
                horizontal,
            } => Self::Capsule {
                half_height: half_height * if *horizontal { abs.x } else { abs.y },
                radius: radius * abs.max_element(),
                horizontal: *horizontal,
            },
            Self::Segment { a, b } => Self::Segment {
                a: *a * scale,
                b: *b * scale,
            },
            Self::Polyline { vertices } => Self::Polyline {
                vertices: vertices.iter().map(|p| *p * scale).collect(),
            },
            Self::ConvexPolygon { vertices } => Self::ConvexPolygon {
                vertices: convex_outline(vertices.iter().map(|p| *p * scale).collect()),
            },
        };
        shape.validate()?;
        Ok(shape)
    }
}

fn convex_outline(mut points: Vec<Vec2>) -> Vec<Vec2> {
    points.sort_by(|a, b| a.x.total_cmp(&b.x).then_with(|| a.y.total_cmp(&b.y)));
    points.dedup();
    let mut hull: Vec<Vec2> = Vec::new();
    for _ in 0..2 {
        let start = hull.len();
        for &p in &points {
            while hull.len() >= start + 2 {
                let a = hull[hull.len() - 2].as_dvec2();
                let b = hull[hull.len() - 1].as_dvec2();
                if (b - a).perp_dot(p.as_dvec2() - a) > 0.0 {
                    break;
                }
                hull.pop();
            }
            hull.push(p);
        }
        hull.pop();
        points.reverse();
    }
    hull
}
