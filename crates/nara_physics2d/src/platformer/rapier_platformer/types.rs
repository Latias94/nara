use super::*;

pub(super) struct PlatformerSweep<'a> {
    pub(super) world: &'a RapierWorld2d,
    pub(super) shape: &'a SharedShape,
    pub(super) config: PlatformerConfig,
    pub(super) length_unit: f32,
    pub(super) surfaces: &'a OneWayState,
    pub(super) entity: Option<Entity>,
    pub(super) solids: QueryPipeline<'a>,
    pub(super) one_way: Option<QueryPipeline<'a>>,
}

#[derive(Clone, Copy)]
pub(super) struct GroundHit {
    pub(super) rank: nara_physics::HitRank<crate::simulation::BodyOrder>,
    pub(super) collider: ColliderHandle,
    pub(super) time_of_impact: f32,
    pub(super) normal: Vector,
    pub(super) point: Vector,
    pub(super) rise_to_top: f32,
    pub(super) outward: Vector,
}

impl GroundHit {
    pub(super) fn nearer(first: Option<Self>, second: Option<Self>) -> Option<Self> {
        match (first, second) {
            (Some(first), Some(second)) if first.rank.compare(&second.rank).is_le() => Some(first),
            (first, second) => second.or(first),
        }
    }

    pub(super) fn carry(self, queries: &QueryPipeline, seconds: f32) -> Option<Vector> {
        if seconds == 0.0 {
            return None;
        }
        let parent = queries.colliders.get(self.collider)?.parent()?;
        let body = queries.bodies.get(parent)?;
        if body.is_fixed() {
            return None;
        }
        let carry = body.velocity_at_point(self.point) * seconds;
        (carry != Vector::ZERO).then_some(carry)
    }
}

#[derive(Clone, Copy)]
pub(super) enum SupportCast {
    SolidGround,
    OneWayGround,
    OneWayMovement,
}

pub(super) enum SweepMovement {
    Complete {
        translation: Vector,
        solid_grounded: bool,
    },
    Landed {
        translation: Vector,
        remaining: Vector,
        seconds_left: f32,
        hit: GroundHit,
    },
}

impl SweepMovement {
    pub(super) fn translation(&self) -> Vector {
        match *self {
            Self::Complete { translation, .. } | Self::Landed { translation, .. } => translation,
        }
    }
}
