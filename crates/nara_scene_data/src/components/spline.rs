//! Scene-owned spline definitions. Numerical sampling uses the validated core spline kernels.
use crate::spatial::{Transform2d, Transform3d};
use bevy_ecs::component::Component;
use nara_core::{Vec2, Vec3, spline as core};
use nara_reflect::{ComponentCodecError, Schema, SchemaValue};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, SchemaValue)]
pub enum SplineKind {
    #[default]
    #[schema(discriminant = 0)]
    Centripetal,
    #[schema(discriminant = 1)]
    Uniform,
    #[schema(discriminant = 2)]
    Chordal,
}
impl From<SplineKind> for core::CatmullRomKind {
    fn from(kind: SplineKind) -> Self {
        match kind {
            SplineKind::Centripetal => Self::Centripetal,
            SplineKind::Uniform => Self::Uniform,
            SplineKind::Chordal => Self::Chordal,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub struct SplineKnot2d {
    pub position: Vec2,
    pub handle_in: Vec2,
    pub handle_out: Vec2,
}

#[derive(Clone, Debug, PartialEq, SchemaValue)]
pub enum SplineCurve2d {
    #[schema(discriminant = 0)]
    CatmullRom { points: Vec<Vec2>, kind: SplineKind },
    #[schema(discriminant = 1)]
    Bezier { knots: Vec<SplineKnot2d> },
}

/// Authored local-space path. Build a validated core spline before sampling.
#[derive(Clone, Debug, PartialEq, Component, Schema)]
#[schema(id = "nara.Spline2d", version = 1, group = "Spatial", default, authoring_initial, validate = Self::validate_schema)]
#[require(Transform2d)]
pub struct Spline2d {
    pub curve: SplineCurve2d,
    pub closed: bool,
}

impl Default for Spline2d {
    fn default() -> Self {
        Self {
            curve: SplineCurve2d::CatmullRom {
                points: vec![Vec2::ZERO, Vec2::X],
                kind: SplineKind::default(),
            },
            closed: false,
        }
    }
}

impl Spline2d {
    pub fn build(&self) -> Result<core::Spline2d, core::SplineError> {
        match &self.curve {
            SplineCurve2d::CatmullRom { points, kind } => {
                core::Spline2d::catmull_rom(points, (*kind).into(), self.closed)
            }
            SplineCurve2d::Bezier { knots } => {
                let knots: Vec<_> = knots
                    .iter()
                    .map(|knot| core::BezierKnot2d {
                        position: knot.position,
                        handle_in: knot.handle_in,
                        handle_out: knot.handle_out,
                    })
                    .collect();
                core::Spline2d::bezier(knots, self.closed)
            }
        }
    }

    fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        self.build()
            .map(|_| ())
            .map_err(|error| ComponentCodecError::Message(error.to_string()))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub struct SplineKnot3d {
    pub position: Vec3,
    pub handle_in: Vec3,
    pub handle_out: Vec3,
}

#[derive(Clone, Debug, PartialEq, SchemaValue)]
pub enum SplineCurve3d {
    #[schema(discriminant = 0)]
    CatmullRom { points: Vec<Vec3>, kind: SplineKind },
    #[schema(discriminant = 1)]
    Bezier { knots: Vec<SplineKnot3d> },
}

/// Authored local-space path. Build a validated core spline before sampling.
#[derive(Clone, Debug, PartialEq, Component, Schema)]
#[schema(id = "nara.Spline3d", version = 1, group = "Spatial", default, authoring_initial, validate = Self::validate_schema)]
#[require(Transform3d)]
pub struct Spline3d {
    pub curve: SplineCurve3d,
    pub closed: bool,
    pub up_hint: Option<Vec3>,
}

impl Default for Spline3d {
    fn default() -> Self {
        Self {
            curve: SplineCurve3d::CatmullRom {
                points: vec![Vec3::ZERO, Vec3::X],
                kind: SplineKind::default(),
            },
            closed: false,
            up_hint: None,
        }
    }
}

impl Spline3d {
    pub fn build(&self) -> Result<core::Spline3d, core::SplineError> {
        let spline = match &self.curve {
            SplineCurve3d::CatmullRom { points, kind } => {
                core::Spline3d::catmull_rom(points, (*kind).into(), self.closed)
            }
            SplineCurve3d::Bezier { knots } => {
                let knots: Vec<_> = knots
                    .iter()
                    .map(|knot| core::BezierKnot3d {
                        position: knot.position,
                        handle_in: knot.handle_in,
                        handle_out: knot.handle_out,
                    })
                    .collect();
                core::Spline3d::bezier(knots, self.closed)
            }
        }?;
        match self.up_hint {
            Some(hint) => spline.with_up_hint(hint),
            None => Ok(spline),
        }
    }

    fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        self.build()
            .map(|_| ())
            .map_err(|error| ComponentCodecError::Message(error.to_string()))
    }
}
