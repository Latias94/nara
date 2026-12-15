use nara_core::{Vec2, Vec3};

use super::NetEntitySnapshot;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ReplicationPosition {
    TwoDimensional(Vec2),
    ThreeDimensional(Vec3),
}

/// Authority-owned data. Position selects interest and is independent of encoded components.
#[derive(Clone, Debug, PartialEq)]
pub struct ReplicationEntity {
    pub state: NetEntitySnapshot,
    pub position: Option<ReplicationPosition>,
}

#[derive(Clone, Copy, Default)]
pub enum InterestFilter<'a> {
    #[default]
    Always,
    Radius2d {
        origin: Vec2,
        radius: f32,
    },
    Radius3d {
        origin: Vec3,
        radius: f32,
    },
    Custom(&'a dyn Fn(&ReplicationEntity) -> bool),
}

impl InterestFilter<'_> {
    pub fn includes(&self, entity: &ReplicationEntity) -> bool {
        if let Self::Custom(predicate) = self {
            return predicate(entity);
        }
        self.includes_position(entity.position)
    }

    pub(super) fn includes_position(&self, position: Option<ReplicationPosition>) -> bool {
        match (*self, position) {
            (Self::Always, _) => true,
            (
                Self::Radius2d { origin, radius },
                Some(ReplicationPosition::TwoDimensional(position)),
            ) => {
                radius.is_finite()
                    && radius >= 0.0
                    && origin.as_dvec2().distance(position.as_dvec2()) <= f64::from(radius)
            }
            (
                Self::Radius3d { origin, radius },
                Some(ReplicationPosition::ThreeDimensional(position)),
            ) => {
                radius.is_finite()
                    && radius >= 0.0
                    && origin.as_dvec3().distance(position.as_dvec3()) <= f64::from(radius)
            }
            _ => false,
        }
    }
}
