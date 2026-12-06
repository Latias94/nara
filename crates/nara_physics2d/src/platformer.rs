use std::{
    f32::consts::{FRAC_1_SQRT_2, FRAC_PI_2, FRAC_PI_4},
    time::Duration,
};

use bevy_ecs::component::Component;
use nara_core::Vec2;
use rapier2d::{
    math::{Pose, Vector},
    parry::{
        bounding_volume::BoundingVolume,
        query::{ShapeCastHit, ShapeCastOptions, cast_shapes, contact},
    },
    prelude::{Collider, ColliderHandle, QueryFilterFlags, QueryPipeline, Shape, SharedShape},
};

use crate::{
    ColliderShape2d, CollisionGroups2d, PhysicsError, PhysicsPose2d, PhysicsQueryFilter2d,
    PhysicsWorld2d, native_vector, nonnegative_finite, positive_finite, query::validate_sweep,
    scene_vector, validate_shape_pose,
};

// Match the controller's minimum upward component for supporting normals.
const GROUND_DOT: f32 = 1.0e-3;
// Rapier predicts solid support up to this far beyond the controller's offset.
const GROUND_PREDICTION: f32 = 0.05;
// One-way support is limited to normals within 45 degrees of up.
const ONE_WAY_GROUND_DOT: f32 = FRAC_1_SQRT_2;
const ONE_WAY_EPSILON: f32 = 1.0e-5;
const NORMAL_NUDGE: f32 = 1.0e-4;
const SWEEP_MIN_STEP: f32 = 1.0e-5;
const SLOPE_EPSILON: f32 = 1.0e-5;
const MAX_SWEEP_ITERS: usize = 20;

/// Optional automatic traversal of small steps.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlatformerAutostep {
    /// Maximum step height in scene units, greater than zero.
    pub max_height: f32,
    /// Minimum clear width on top of the step, in scene units.
    pub min_width: f32,
    /// Allow stepping onto dynamic bodies.
    pub include_dynamic_bodies: bool,
}

/// Movement configuration for a [`PlatformerCharacter`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlatformerConfig {
    /// World-space up direction. The constructor normalizes this vector.
    pub up: Vec2,
    /// Separation from obstacles in scene units, greater than zero.
    pub margin: f32,
    /// Maximum climb angle measured from up to the surface normal, in radians.
    pub max_slope_climb_angle: f32,
    /// Slope angle at which descending starts to slide along the surface, in radians.
    pub min_slope_slide_angle: f32,
    /// Maximum downward snap distance in scene units when moving from support.
    pub snap_to_ground: Option<f32>,
    /// Automatic step traversal, disabled by default.
    pub autostep: Option<PlatformerAutostep>,
    /// Membership bits marking one-way platforms. Wildcard `ALL` memberships count as solid.
    pub one_way_layer: Option<u32>,
}

impl Default for PlatformerConfig {
    fn default() -> Self {
        Self {
            up: Vec2::Y,
            margin: 0.01,
            max_slope_climb_angle: FRAC_PI_4,
            min_slope_slide_angle: FRAC_PI_4,
            snap_to_ground: None,
            autostep: None,
            one_way_layer: None,
        }
    }
}

/// A reusable shape and configuration for sweeps with slope, step, and ground handling.
///
/// The caller owns the character's pose, gravity, and velocity. Use a shape overlap query to
/// check placement when starting inside geometry is possible.
#[derive(Component, Clone, Debug)]
pub struct PlatformerCharacter {
    shape: SharedShape,
    config: PlatformerConfig,
}

impl PlatformerCharacter {
    /// Validates the character shape and settings. Slope angles are in `[0, π/2]`.
    pub fn new(
        shape: impl Into<ColliderShape2d>,
        mut config: PlatformerConfig,
    ) -> Result<Self, PhysicsError> {
        if !positive_finite(config.margin) {
            return Err(PhysicsError::InvalidMargin);
        }
        config.up = (config.up / config.up.abs().max_element())
            .try_normalize()
            .ok_or(PhysicsError::InvalidCharacterUp)?;
        if !(0.0..=FRAC_PI_2).contains(&config.max_slope_climb_angle)
            || !(0.0..=FRAC_PI_2).contains(&config.min_slope_slide_angle)
        {
            return Err(PhysicsError::InvalidSlopeAngle);
        }
        if config
            .snap_to_ground
            .is_some_and(|distance| !nonnegative_finite(distance))
            || config.autostep.is_some_and(|step| {
                !positive_finite(step.max_height) || !nonnegative_finite(step.min_width)
            })
        {
            return Err(PhysicsError::InvalidCharacterDistance);
        }
        let shape = shape.into().native_shape()?;
        if !shape.is_convex() {
            return Err(PhysicsError::ConcaveQueryShape);
        }
        Ok(Self { shape, config })
    }
}

/// The outcome of a platformer movement query.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PlatformerMovement {
    /// World displacement in scene units. Apply once to the authored pose.
    pub translation: Vec2,
    /// The character is supported at the returned position.
    pub grounded: bool,
    /// A contact during movement had a downward-facing normal.
    pub hit_ceiling: bool,
    /// Normal of the first wall or unclimbable slope hit during movement.
    pub wall_normal: Option<Vec2>,
    /// Angle of the supporting surface, in radians from the configured up direction.
    pub slope_angle: Option<f32>,
    /// Counts solid movement contacts and one-way landings. Repeated hits may occur.
    pub collision_count: u32,
}

impl PlatformerMovement {
    fn record_solid(&mut self, normal: Vector, up: Vector, max_slope_climb_angle: f32) {
        self.collision_count += 1;
        let facing = normal.dot(up);
        if facing < -GROUND_DOT {
            self.hit_ceiling = true;
        } else {
            let angle = facing.clamp(-1.0, 1.0).acos();
            if self.wall_normal.is_none() && angle > 0.0 && angle >= max_slope_climb_angle {
                self.wall_normal = Some(scene_vector(normal));
            }
        }
    }
}

impl PhysicsWorld2d {
    /// Sweeps a platformer against the latest committed colliders.
    ///
    /// `displacement` is a world displacement already integrated over `delta`. Apply the result
    /// once. The filter can exclude the character's entity and select compatible groups. One-way
    /// shapes support descent and ground probes from above each part's top along `up`. Lateral
    /// motion can follow an existing rounded corner contact.
    ///
    /// The starting support contributes its committed point velocity over `delta`, including the
    /// takeoff step. Landing on a different support ends the starting platform's carry. Physics
    /// sweeps that carry against other obstacles and tests ground against the support's predicted
    /// translation. This query leaves the supplied pose and world intact.
    pub fn move_platformer(
        &self,
        character: &PlatformerCharacter,
        pose: PhysicsPose2d,
        displacement: Vec2,
        delta: Duration,
        filter: PhysicsQueryFilter2d,
    ) -> Result<PlatformerMovement, PhysicsError> {
        let pose = validate_sweep(&character.shape, pose, displacement)?;
        let queries = self.queries(filter);
        let layers = character.config.one_way_layer.unwrap_or(0);
        let is_one_way = |_, collider: &Collider| {
            let memberships = collider.collision_groups().memberships.bits();
            memberships != CollisionGroups2d::ALL.memberships.0 && memberships & layers != 0
        };
        let is_solid = |handle, collider: &Collider| !is_one_way(handle, collider);
        let solids = if layers == 0 {
            queries
        } else {
            queries.with_filter(queries.filter.predicate(&is_solid))
        };
        let one_way =
            (layers != 0).then(|| queries.with_filter(queries.filter.predicate(&is_one_way)));
        let sweep = PlatformerSweep {
            character,
            solids,
            one_way,
        };
        sweep.move_shape(pose, native_vector(displacement), delta.as_secs_f32())
    }
}

struct PlatformerSweep<'a> {
    character: &'a PlatformerCharacter,
    solids: QueryPipeline<'a>,
    one_way: Option<QueryPipeline<'a>>,
}

#[derive(Clone, Copy)]
struct GroundHit {
    collider: ColliderHandle,
    time_of_impact: f32,
    normal: Vector,
    point: Vector,
    rise_to_top: f32,
}

impl GroundHit {
    fn nearer(first: Option<Self>, second: Option<Self>) -> Option<Self> {
        match (first, second) {
            (Some(first), Some(second)) if first.time_of_impact <= second.time_of_impact => {
                Some(first)
            }
            (first, second) => second.or(first),
        }
    }

    fn carry(self, queries: &QueryPipeline, seconds: f32) -> Option<Vector> {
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

enum SweepMovement {
    Complete {
        translation: Vector,
        solid_grounded: bool,
    },
    Landed {
        translation: Vector,
        remaining: Vector,
        normal: Vector,
        rise_to_top: f32,
    },
}

impl SweepMovement {
    fn translation(self) -> Vector {
        match self {
            Self::Complete { translation, .. } | Self::Landed { translation, .. } => translation,
        }
    }
}

impl<'a> PlatformerSweep<'a> {
    fn move_shape(
        &self,
        pose: Pose,
        desired: Vector,
        seconds: f32,
    ) -> Result<PlatformerMovement, PhysicsError> {
        let up = native_vector(self.character.config.up);
        let margin = self.character.config.margin;
        let probe = cast_options(margin + NORMAL_NUDGE, GROUND_PREDICTION);
        let starting_ground = self.ground_hit(&pose, probe, None);
        let mut result = PlatformerMovement::default();
        let (mut translation, landed) = self.sweep_movement(pose, desired, &mut result);
        let desired_up = desired.dot(up);
        let moved_up = translation.dot(up);
        let taking_off = !landed && desired_up > 0.0 && moved_up > 0.0;
        let mut ground = None;
        if desired_up <= 0.0
            && moved_up <= NORMAL_NUDGE + SWEEP_MIN_STEP
            && let Some(snap) = self.character.config.snap_to_ground
            && starting_ground.is_some()
            && let Some(hit) = self.ground_hit(
                &(Pose::from_translation(translation) * pose),
                cast_options(margin, snap),
                None,
            )
        {
            translation -= up * hit.time_of_impact;
            ground = Some(hit);
        }

        let end = Pose::from_translation(translation) * pose;
        if !taking_off && ground.is_none() {
            ground = if translation == Vector::ZERO {
                starting_ground
            } else {
                self.ground_hit(&end, probe, None)
            };
        }
        if let Some(support) = starting_ground
            && ground.is_none_or(|hit| hit.collider == support.collider)
            && let Some(carry) = support.carry(&self.solids, seconds)
        {
            validate_sweep(
                &self.character.shape,
                PhysicsPose2d::from_native(&end),
                scene_vector(carry),
            )?;
            let obstacles = self.without_collider(support.collider);
            // The support moves with the character during this sweep. Its old pose would block
            // descending lifts, so sweep against other obstacles and probe it in its own frame.
            let (carried, carried_landed) = obstacles.sweep_movement(end, carry, &mut result);
            translation += carried;
            if !taking_off || carried_landed {
                let carried_end = Pose::from_translation(carried) * end;
                let obstacle_ground = obstacles.ground_hit(&carried_end, probe, None);
                ground = if taking_off {
                    obstacle_ground
                } else {
                    let relative_end = Pose::from_translation(carried - carry) * end;
                    validate_shape_pose(&self.character.shape, &relative_end)?;
                    GroundHit::nearer(
                        obstacle_ground,
                        self.ground_hit(&relative_end, probe, Some(support.collider)),
                    )
                };
            }
        }
        result.translation = scene_vector(translation);
        result.grounded = ground.is_some();
        result.slope_angle = ground.map(|hit| hit.normal.dot(up).clamp(0.0, 1.0).acos());
        Ok(result)
    }

    fn without_collider(&self, handle: ColliderHandle) -> Self {
        let exclude = |queries: QueryPipeline<'a>| {
            queries.with_filter(queries.filter.exclude_collider(handle))
        };
        Self {
            character: self.character,
            solids: exclude(self.solids),
            one_way: self.one_way.map(exclude),
        }
    }

    fn sweep_movement(
        &self,
        pose: Pose,
        desired: Vector,
        result: &mut PlatformerMovement,
    ) -> (Vector, bool) {
        let up = native_vector(self.character.config.up);
        match self.sweep_solids(pose, desired, result) {
            SweepMovement::Complete {
                translation,
                solid_grounded,
            } => (translation, solid_grounded),
            SweepMovement::Landed {
                translation,
                remaining,
                normal,
                rise_to_top,
            } => {
                let lateral = remaining.reject_from_normalized(up);
                // Follow the corner tangent until the feet clear the platform's top.
                let tangent = lateral - normal * lateral.dot(normal).min(0.0);
                let rise = tangent.dot(up);
                let fraction = if rise > rise_to_top {
                    rise_to_top / rise
                } else {
                    1.0
                };
                let climb = tangent * fraction;
                let landing_pose = Pose::from_translation(translation) * pose;
                // Solid deflection can send the slide back into one-way support.
                let climbed = self.sweep_solids(landing_pose, climb, result).translation();
                let mut translation = translation + climbed;
                if fraction < 1.0 && climbed.dot(up) + ONE_WAY_EPSILON >= rise_to_top {
                    let top_pose = Pose::from_translation(translation) * pose;
                    let across = lateral - climb.reject_from_normalized(up);
                    translation += self.sweep_solids(top_pose, across, result).translation();
                }
                (translation, true)
            }
        }
    }

    fn sweep_solids(
        &self,
        pose: Pose,
        desired: Vector,
        result: &mut PlatformerMovement,
    ) -> SweepMovement {
        let config = self.character.config;
        let up = native_vector(config.up);
        let shape = self.character.shape.as_ref();
        let mut translation = Vector::ZERO;
        let mut remaining = desired;
        let mut previous = Vector::ZERO;
        let mut solid_grounded = false;

        for _ in 0..MAX_SWEEP_ITERS {
            let dist = remaining.length();
            if dist <= SWEEP_MIN_STEP {
                break;
            }
            let dir = remaining / dist;
            let current_pose = Pose::from_translation(translation) * pose;
            let Some((handle, hit)) = self.solids.cast_shape(
                &current_pose,
                dir,
                shape,
                cast_options(config.margin, dist),
            ) else {
                translation += remaining;
                break;
            };

            let allowed = dir * hit.time_of_impact;
            translation += allowed;
            remaining -= allowed;
            if let Some(landing) = self.one_way_landing(pose, previous, translation, remaining) {
                result.collision_count += 1;
                return landing;
            }
            previous = translation;

            let hit_pose = Pose::from_translation(translation) * pose;
            let normal = self.refine_hit_normal(handle, &hit, &hit_pose, dir);
            solid_grounded |= normal.dot(up) >= GROUND_DOT;
            result.record_solid(normal, up, config.max_slope_climb_angle);

            let facing = normal.dot(up);
            let angle = facing.clamp(-1.0, 1.0).acos();
            let is_ceiling = facing < -GROUND_DOT;
            let is_wall = angle >= config.max_slope_climb_angle && !is_ceiling;
            let is_nonslip_slope = angle <= config.min_slope_slide_angle;

            if is_wall && self.try_autostep(handle, &hit_pose, up, &mut translation, &mut remaining)
            {
                previous = translation;
                continue;
            }

            remaining =
                slide_along_surface(desired, remaining, normal, up, is_wall, is_nonslip_slope);
        }

        if let Some(landing) = self.one_way_landing(pose, previous, translation, Vector::ZERO) {
            result.collision_count += 1;
            landing
        } else {
            SweepMovement::Complete {
                translation,
                solid_grounded,
            }
        }
    }

    fn refine_hit_normal(
        &self,
        handle: ColliderHandle,
        hit: &ShapeCastHit,
        hit_pose: &Pose,
        dir: Vector,
    ) -> Vector {
        let base = hit.normal1.try_normalize().unwrap_or(hit.normal1);
        let Some(collider) = self.solids.colliders.get(handle) else {
            return base;
        };
        let collider_pose = *collider.position();
        let (part_pose, part_shape): (Pose, &dyn Shape) =
            if let Some(compound) = collider.shape().as_compound() {
                let Some((local_pose, sub)) = compound.shapes().get(hit.subshape1 as usize) else {
                    return base;
                };
                (collider_pose * *local_pose, sub.as_ref())
            } else {
                (collider_pose, collider.shape())
            };
        let margin = self.character.config.margin;
        let Ok(Some(found)) = contact(
            &part_pose,
            part_shape,
            hit_pose,
            self.character.shape.as_ref(),
            margin + 2.0e-3,
        ) else {
            return base;
        };
        if found.dist > margin + 1.0e-3 {
            return base;
        }
        // `parry2d::query::contact` already returns `normal1` in world space.
        let Some(refined) = found.normal1.try_normalize() else {
            return base;
        };
        if refined.dot(dir) < 0.0 && refined.dot(base) >= 0.9 {
            refined
        } else {
            base
        }
    }

    fn try_autostep(
        &self,
        stair_handle: ColliderHandle,
        character_pos: &Pose,
        up: Vector,
        translation: &mut Vector,
        remaining: &mut Vector,
    ) -> bool {
        let Some(autostep) = self.character.config.autostep else {
            return false;
        };
        let margin = self.character.config.margin;
        let max_height = autostep.max_height + margin;
        let min_width = autostep.min_width + margin;
        let mut queries = self.solids;
        if !autostep.include_dynamic_bodies {
            if queries
                .colliders
                .get(stair_handle)
                .and_then(|co| co.parent())
                .and_then(|body| queries.bodies.get(body))
                .is_some_and(|body| body.is_dynamic())
            {
                return false;
            }
            queries.filter.flags |= QueryFilterFlags::EXCLUDE_DYNAMIC;
        }
        let Some(horizontal_dir) = (*remaining - up * remaining.dot(up)).try_normalize() else {
            return false;
        };
        let shape = self.character.shape.as_ref();
        if queries
            .cast_shape(character_pos, up, shape, cast_options(margin, max_height))
            .is_some()
        {
            return false;
        }
        let shifted = Pose::from_parts(
            character_pos.translation + up * max_height,
            character_pos.rotation,
        );
        if queries
            .cast_shape(
                &shifted,
                horizontal_dir,
                shape,
                cast_options(margin, min_width),
            )
            .is_some()
        {
            return false;
        }
        let landing_probe = Pose::from_parts(
            shifted.translation + horizontal_dir * min_width,
            shifted.rotation,
        );
        let Some((drop_handle, hit)) =
            queries.cast_shape(&landing_probe, -up, shape, cast_options(margin, max_height))
        else {
            return false;
        };
        let step_height = max_height - hit.time_of_impact;
        if step_height <= SWEEP_MIN_STEP {
            return false;
        }
        let drop_pose = Pose::from_translation(-up * hit.time_of_impact) * landing_probe;
        let hit_normal = self.refine_hit_normal(drop_handle, &hit, &drop_pose, -up);
        let vertical_rem = up * remaining.dot(up);
        let horizontal_rem = *remaining - vertical_rem;
        let slope_motion =
            project_tangent(horizontal_rem, hit_normal) + project_tangent(vertical_rem, hit_normal);
        let angle = hit_normal.dot(up).clamp(-1.0, 1.0).acos();
        if slope_motion.dot(up) >= 0.0 && angle > self.character.config.max_slope_climb_angle {
            return false;
        }
        let step = up * step_height;
        *remaining -= step;
        let horizontal_nudge = horizontal_dir * horizontal_dir.dot(*remaining).min(min_width);
        *remaining -= horizontal_nudge;
        *translation += step + horizontal_nudge;
        true
    }

    fn one_way_landing(
        &self,
        origin: Pose,
        from: Vector,
        to: Vector,
        remaining_after_segment: Vector,
    ) -> Option<SweepMovement> {
        let queries = self.one_way.as_ref()?;
        let displacement = to - from;
        let up = native_vector(self.character.config.up);
        if displacement == Vector::ZERO || displacement.dot(up) > 0.0 {
            return None;
        }
        let pose = Pose::from_translation(from) * origin;
        let hit = self.cast_support(
            queries,
            &pose,
            displacement,
            cast_options(self.character.config.margin, 1.0),
            true,
            None,
        )?;
        let travelled = displacement * hit.time_of_impact;
        Some(SweepMovement::Landed {
            translation: from + travelled,
            // The rest of this segment and Rapier's remaining motion already account for solids.
            remaining: displacement - travelled + remaining_after_segment,
            normal: hit.normal,
            rise_to_top: hit.rise_to_top,
        })
    }

    fn ground_hit(
        &self,
        pose: &Pose,
        options: ShapeCastOptions,
        only: Option<ColliderHandle>,
    ) -> Option<GroundHit> {
        let up = native_vector(self.character.config.up);
        let solid = self.cast_support(&self.solids, pose, -up, options, false, only);
        let one_way = self
            .one_way
            .as_ref()
            .and_then(|queries| self.cast_support(queries, pose, -up, options, true, only));
        GroundHit::nearer(solid, one_way)
    }

    fn cast_support(
        &self,
        queries: &QueryPipeline,
        pose: &Pose,
        direction: Vector,
        options: ShapeCastOptions,
        one_way: bool,
        only: Option<ColliderHandle>,
    ) -> Option<GroundHit> {
        let shape = self.character.shape.as_ref();
        let up = native_vector(self.character.config.up);
        let descending = direction.dot(up) < 0.0;
        let motion_epsilon = direction.length() * ONE_WAY_EPSILON;
        let min_ground_dot = if one_way {
            ONE_WAY_GROUND_DOT
        } else {
            GROUND_DOT
        };
        let margin = self.character.config.margin;
        let epsilon = margin.min(ONE_WAY_EPSILON);
        let feet = if one_way {
            Some(shape.as_support_map()?.support_point(pose, -up))
        } else {
            None
        };
        let end = Pose::from_translation(direction * options.max_time_of_impact) * *pose;
        let bounds = shape
            .compute_aabb(pose)
            .merged(&shape.compute_aabb(&end))
            .loosened(options.target_distance + epsilon);
        let cast_part = |handle, part_pose: &Pose, part: &dyn Shape| {
            let feet_above_top = if let Some(feet) = feet {
                let top = part.as_support_map()?.support_point(part_pose, up);
                let height = (feet - top).dot(up);
                if height < -epsilon {
                    // A rounded foot can rest against the edge with its lowest point below the
                    // top. Keep that contact while its surfaces are still within the margin.
                    let contact =
                        contact(part_pose, part, pose, shape, margin + epsilon).ok()??;
                    return (contact.dist >= -epsilon
                        && contact.normal1.dot(direction) < -motion_epsilon)
                        .then_some(GroundHit {
                            collider: handle,
                            time_of_impact: 0.0,
                            normal: contact.normal1,
                            point: contact.point1,
                            rise_to_top: margin - height,
                        });
                }
                // Lateral movement can keep an existing edge contact and pass other sides.
                if !descending {
                    return None;
                }
                Some(height)
            } else {
                None
            };
            let hit = cast_shapes(
                part_pose,
                Vector::ZERO,
                part,
                pose,
                direction,
                shape,
                options,
            )
            .ok()??;
            Some(GroundHit {
                collider: handle,
                time_of_impact: hit.time_of_impact,
                normal: part_pose.rotation * hit.normal1,
                point: *part_pose * hit.witness1,
                rise_to_top: feet_above_top.map_or(0.0, |height| {
                    (margin - height - direction.dot(up) * hit.time_of_impact).max(0.0)
                }),
            })
        };
        let mut nearest: Option<GroundHit> = None;
        let mut consider_part = |handle, part_pose: &Pose, part: &dyn Shape| {
            if let Some(hit) = cast_part(handle, part_pose, part)
                && hit.normal.dot(up) >= min_ground_dot
                && nearest.is_none_or(|previous| hit.time_of_impact < previous.time_of_impact)
            {
                nearest = Some(hit);
            }
        };
        for (handle, collider) in queries.intersect_aabb_conservative(bounds) {
            if only.is_some_and(|only| only != handle) {
                continue;
            }
            let collider_pose = collider.position();
            if let Some(compound) = collider.shape().as_compound() {
                let local_bounds = bounds.transform_by(&collider_pose.inverse());
                for part in compound
                    .bvh()
                    .leaves(|node| node.aabb().intersects(&local_bounds))
                {
                    let (part_pose, part_shape) = &compound.shapes()[part as usize];
                    consider_part(handle, &(*collider_pose * *part_pose), part_shape.as_ref());
                }
            } else {
                consider_part(handle, collider_pose, collider.shape());
            }
        }
        nearest
    }
}

fn project_tangent(vector: Vector, normal: Vector) -> Vector {
    let (vx, vy) = (f64::from(vector.x), f64::from(vector.y));
    let (nx, ny) = (f64::from(normal.x), f64::from(normal.y));
    let n2 = nx * nx + ny * ny;
    if n2 <= f64::EPSILON {
        return vector;
    }
    let dot = (vx * nx + vy * ny) / n2;
    if dot < 0.0 {
        Vector::new((vx - dot * nx) as f32, (vy - dot * ny) as f32)
    } else {
        vector
    }
}

fn slide_along_surface(
    desired: Vector,
    remaining: Vector,
    normal: Vector,
    up: Vector,
    is_wall: bool,
    is_nonslip_slope: bool,
) -> Vector {
    let slide = project_tangent(remaining, normal);
    let horiz_input = desired - up * desired.dot(up);
    let horiz_slide = project_tangent(horiz_input, normal);
    let eps = SLOPE_EPSILON * remaining.length().max(1.0);
    let horiz_eps = SLOPE_EPSILON * horiz_input.length().max(1.0);
    let climbing = slide.dot(up) > eps;
    let climbing_intent = desired.dot(up) > SLOPE_EPSILON;
    let slipping = slide.dot(up) < -eps;
    let slipping_intent = horiz_slide.dot(up) < -horiz_eps;

    let allowed = if (is_wall && climbing && !climbing_intent)
        || (is_nonslip_slope && slipping && !slipping_intent)
    {
        normal * remaining.dot(normal).max(0.0)
    } else {
        slide
    };
    allowed + normal * NORMAL_NUDGE
}

fn cast_options(margin: f32, distance: f32) -> ShapeCastOptions {
    ShapeCastOptions {
        target_distance: margin,
        stop_at_penetration: false,
        max_time_of_impact: distance,
        compute_impact_geometry_on_penetration: true,
    }
}

/// Fixed-step grace periods for walking off an edge and pressing jump before landing.
///
/// Use [`Self::tick`] once per fixed step with the latest grounded state and the jump press edge.
/// The timers depend only on the supplied inputs and elapsed durations.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PlatformerJumpTimers {
    coyote_time: Duration,
    jump_buffer: Duration,
    coyote_remaining: Duration,
    buffer_remaining: Duration,
}

impl PlatformerJumpTimers {
    /// Sets the grace period after support and the lifetime of a pending jump input.
    #[must_use]
    pub const fn new(coyote_time: Duration, jump_buffer: Duration) -> Self {
        Self {
            coyote_time,
            jump_buffer,
            coyote_remaining: Duration::ZERO,
            buffer_remaining: Duration::ZERO,
        }
    }

    /// Ages existing windows by `delta`, applies the current inputs, and returns a jump decision.
    /// A window expires when its remaining duration reaches zero. A jump consumes both windows.
    #[must_use]
    pub fn tick(&mut self, delta: Duration, grounded: bool, jump_pressed: bool) -> bool {
        self.coyote_remaining = if grounded {
            self.coyote_time
        } else {
            self.coyote_remaining.saturating_sub(delta)
        };
        self.buffer_remaining = if jump_pressed {
            self.jump_buffer
        } else {
            self.buffer_remaining.saturating_sub(delta)
        };
        if (grounded || !self.coyote_remaining.is_zero())
            && (jump_pressed || !self.buffer_remaining.is_zero())
        {
            self.coyote_remaining = Duration::ZERO;
            self.buffer_remaining = Duration::ZERO;
            true
        } else {
            false
        }
    }
}
