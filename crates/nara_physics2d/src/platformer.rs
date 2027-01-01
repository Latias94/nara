#[cfg(feature = "rapier")]
use std::f32::consts::PI;
use std::{
    f32::consts::{FRAC_PI_2, FRAC_PI_4},
    time::Duration,
};

use nara_core::Vec2;
use nara_ecs::Component;
#[cfg(feature = "rapier")]
use nara_ecs::Entity;
#[cfg(feature = "rapier")]
use rapier2d::{
    math::{Pose, Vector},
    parry::{
        bounding_volume::BoundingVolume,
        query::{ShapeCastHit, ShapeCastOptions, cast_shapes, contact},
    },
    prelude::{Collider, ColliderHandle, QueryFilterFlags, QueryPipeline, Shape, SharedShape},
};

#[cfg(feature = "rapier")]
use crate::{
    CharacterMovement, TopDownCharacter,
    backend::rapier::RapierWorld2d,
    character::sweep_character,
    native_vector,
    one_way::{
        CharacterPath, NormalizedOneWaySurface, OneWayState, for_each_part_in_bounds,
        shapes_intersect,
    },
    query::validate_sweep,
    scene_vector, validate_shape_pose,
};
use crate::{
    Collider2d, OneWayPassThrough2d, PhysicsError2d, PhysicsPose2d, PhysicsQueryFilter2d,
    PhysicsWorld2d,
    backend::{PlatformerCharacterInner, WorldInner2d},
    nonnegative_finite, positive_finite,
};

#[cfg(feature = "rapier")]
use nara_physics::{GROUND_DOT, GROUND_PREDICTION};
pub(crate) const ONE_WAY_EPSILON: f32 = 1.0e-5;
pub(crate) const NORMAL_NUDGE: f32 = 1.0e-4;
pub(crate) const SWEEP_MIN_STEP: f32 = 1.0e-5;
pub(crate) const MAX_SWEEP_ITERS: usize = 20;

mod api;
#[cfg(feature = "rapier")]
mod rapier_platformer;
mod response;
#[cfg(test)]
mod tests;

pub use api::{PlatformerAutostep, PlatformerCharacter, PlatformerConfig, PlatformerMovement};
pub(crate) use response::{project_tangent, slide_along_surface};
