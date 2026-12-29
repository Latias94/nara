use nara_input::replay::CanonicalDigest;

use crate::{
    NavMesh3dQuery, TiledNavMesh3d,
    rollback::{DigestResult, dvec3, optional, write_mode},
};

use super::*;

impl NavAgent3d {
    /// Compares native state, including the generation tokens used for replanning.
    #[must_use]
    pub fn checkpoint_eq(&self, other: &Self) -> bool {
        self == other
            && self
                .path
                .as_ref()
                .zip(other.path.as_ref())
                .is_none_or(|(a, b)| a.same_generation(b))
            && match (&self.plan, &other.plan) {
                (Some(PlanStamp::Standalone(a)), Some(PlanStamp::Standalone(b))) => {
                    Arc::ptr_eq(&a.revision, &b.revision)
                        && Arc::ptr_eq(&a.removal_revision.token, &b.removal_revision.token)
                        && Arc::ptr_eq(&a.surface_revision, &b.surface_revision)
                }
                (Some(PlanStamp::Tiled(a)), Some(PlanStamp::Tiled(b))) => {
                    Arc::ptr_eq(&a.identity, &b.identity)
                        && Arc::ptr_eq(&a.filter_revision, &b.filter_revision)
                        && Arc::ptr_eq(&a.surface_publication, &b.surface_publication)
                }
                _ => true,
            }
    }

    /// Writes the agent's fixed-step state, comparing cached plans with the installed surfaces.
    pub fn write_checkpoint_digest(
        &self,
        query: Option<&NavMesh3dQuery>,
        tiled: Option<&TiledNavMesh3d>,
        digest: &mut CanonicalDigest,
    ) -> DigestResult {
        for value in [
            self.speed,
            self.acceleration,
            self.turn_speed,
            self.stopping_distance,
            self.radius,
            self.height,
            self.neighbor_distance,
            self.time_horizon,
            self.max_snap_distance,
        ] {
            digest.push_f32(value)?;
        }
        digest.push_u64(self.area_mask.0);
        digest.push_u8(self.avoidance_priority);
        digest.push_u32(self.avoidance_layers);
        digest.push_u32(self.avoidance_mask);
        write_mode(digest, self.motion_mode);
        for value in [self.enabled, self.auto_repath] {
            digest.push_bool(value);
        }
        digest.push_u8(self.outcome.digest_tag());
        digest.push_u64(self.next as u64);
        optional(digest, self.current_face, crate::rollback::surface_key)?;
        optional(digest, self.passenger, |d, p| {
            crate::rollback::surface_key(d, p.key)?;
            dvec3(d, crate::query::from_h(p.pose.translation))?;
            d.push_f64(p.pose.yaw_rad)?;
            d.push_vec3(Vec3::new(
                p.local_velocity.x,
                p.local_velocity.y,
                p.local_velocity.z,
            ))
        })?;
        optional(digest, self.committed_progress, CanonicalDigest::push_f32)?;
        optional(digest, self.resumed.as_deref(), |digest, resume| {
            let link = resume.link;
            digest.push_bool(resume.reverse);
            digest.push_bool(resume.ready);
            digest.push_u8(resume.kind as u8);
            optional(digest, resume.external_pose, dvec3)?;
            digest.push_bool(resume.bound);
            digest.push_bool(resume.pending_pose);
            dvec3(digest, resume.launch)?;
            dvec3(digest, resume.start)?;
            dvec3(digest, resume.end)?;
            digest.push_f64(resume.after_exit)?;
            digest.push_u64(
                query
                    .and_then(|q| q.link_ordinal(link.id))
                    .or_else(|| tiled.and_then(|grid| grid.link_ordinal(link.id)))
                    .map_or(u64::MAX, |n| n as u64),
            );
            digest.push_vec3(link.start)?;
            digest.push_vec3(link.end)?;
            digest.push_f32(link.progress)?;
            digest.push_u32(link.tag);
            digest.push_u8(link.area.0);
            Ok(())
        })?;
        digest.push_vec3(self.velocity)?;
        digest.push_vec3(self.desired_velocity)?;
        optional(digest, self.target, dvec3)?;
        optional(digest, self.retreat, |digest, retreat| {
            dvec3(digest, retreat.anchor)?;
            dvec3(digest, retreat.last_position)
        })?;
        optional(
            digest,
            self.motion_remainder,
            |digest, (applied, remainder)| {
                digest.push_vec3(applied)?;
                dvec3(digest, remainder)
            },
        )?;
        self.corridor.write_digest(digest)?;
        optional(digest, self.external_step, |digest, (expected, cursor)| {
            digest.push_vec3(expected)?;
            cursor.write_digest(digest)
        })?;
        optional(digest, self.path.as_ref(), |digest, path| {
            path.write_digest(query, tiled, digest)
        })?;
        match &self.plan {
            None => digest.push_u8(0),
            Some(PlanStamp::Standalone(plan)) => {
                digest.push_u8(1);
                digest.push_bool(
                    query.is_some_and(|query| Arc::ptr_eq(&plan.revision, query.revision())),
                );
                digest.push_bool(query.is_some_and(|query| {
                    Arc::ptr_eq(
                        &plan.removal_revision.token,
                        &query.removal_revision().token,
                    )
                }));
                digest.push_bool(
                    query.is_some_and(|query| query.only_removed_since(&plan.removal_revision)),
                );
                digest.push_bool(query.is_some_and(|query| {
                    Arc::ptr_eq(&plan.surface_revision, query.carve_revision())
                }));
                plan.policy.write_digest(digest)?;
                digest.push_bool(plan.waiting_for_surface);
            }
            Some(PlanStamp::Tiled(plan)) => {
                digest.push_u8(2);
                digest.push_bool(
                    tiled.is_some_and(|tiled| Arc::ptr_eq(&plan.identity, tiled.identity())),
                );
                digest.push_bool(tiled.is_some_and(|tiled| {
                    Arc::ptr_eq(&plan.filter_revision, tiled.filter_revision())
                }));
                digest.push_u64(plan.surface_revision);
                digest.push_bool(tiled.is_some_and(|tiled| {
                    Arc::ptr_eq(&plan.surface_publication, tiled.surface_publication())
                }));
                plan.policy.write_digest(digest)?;
                digest.push_bool(plan.needs_search);
                digest.push_bool(plan.waiting_for_surface);
                plan.watch.write_digest(digest);
            }
        }
        Ok(())
    }
}

impl NavObstacle3d {
    pub fn write_checkpoint_digest(&self, digest: &mut CanonicalDigest) -> DigestResult {
        digest.push_bool(self.enabled);
        digest.push_bool(self.carve);
        digest.push_f32(self.padding)?;
        self.shape.write_digest(digest)
    }
}
use crate::portable::{
    PortableNavError::Invalid, Reader, Result as WireResult, Wire, Writer, check, record,
};
record!(platform::Passenger, key, pose, local_velocity);

record!(
    StandalonePlan,
    revision,
    removal_revision,
    surface_revision,
    policy,
    waiting_for_surface
);
record!(
    TiledPlan,
    identity,
    filter_revision,
    surface_revision,
    surface_publication,
    policy,
    watch,
    needs_search,
    waiting_for_surface
);
impl Wire for PlanStamp {
    fn write(&self, w: &mut Writer) -> WireResult<()> {
        match self {
            Self::Standalone(p) => {
                w.put(&false)?;
                w.put(p)
            }
            Self::Tiled(p) => {
                w.put(&true)?;
                w.put(p)
            }
        }
    }
    fn read(r: &mut Reader<'_>) -> WireResult<Self> {
        Ok(if r.get()? {
            Self::Tiled(r.get()?)
        } else {
            Self::Standalone(r.get()?)
        })
    }
}
record!(
    NavAgent3d,
    speed,
    acceleration,
    turn_speed,
    stopping_distance,
    radius,
    height,
    auto_repath,
    area_mask,
    enabled,
    motion_mode,
    avoidance_priority,
    avoidance_layers,
    avoidance_mask,
    neighbor_distance,
    time_horizon,
    max_snap_distance,
    path,
    current_face,
    passenger,
    committed_progress,
    resumed,
    next,
    target,
    plan,
    corridor,
    external_step,
    outcome,
    retreat,
    velocity,
    desired_velocity,
    motion_remainder
);
impl NavAgent3d {
    pub(crate) fn validate_portable(&self) -> WireResult<()> {
        check(
            [
                self.speed,
                self.acceleration,
                self.stopping_distance,
                self.turn_speed,
                self.height,
                self.radius,
                self.max_snap_distance,
                self.neighbor_distance,
                self.time_horizon,
            ]
            .iter()
            .all(|v| *v >= 0.)
                && self
                    .committed_progress
                    .is_none_or(|p| (0. ..=1.).contains(&p))
                && self
                    .resumed
                    .as_ref()
                    .is_none_or(|s| (0. ..=1.).contains(&s.link.progress))
                && self.next <= self.path.as_ref().map_or(0, |p| p.points().len()),
        )
    }
}
record!(NavObstacle3d, carve, enabled, shape, padding);
impl NavObstacle3d {
    pub(crate) fn validate_portable(&self) -> WireResult<()> {
        check(
            self.padding >= 0.
                && match self.shape {
                    NavObstacleShape3d::Box { half_extents } => half_extents.min_element() > 0.,
                    NavObstacleShape3d::Sphere { radius } => radius > 0.,
                    NavObstacleShape3d::Cylinder {
                        radius,
                        half_height,
                    } => radius > 0. && half_height > 0.,
                },
        )
    }
}
impl Wire for NavObstacleShape3d {
    fn write(&self, w: &mut Writer) -> WireResult<()> {
        match self {
            Self::Sphere { radius } => {
                w.put(&0u8)?;
                w.put(radius)
            }
            Self::Box { half_extents } => {
                w.put(&1u8)?;
                w.put(half_extents)
            }
            Self::Cylinder {
                radius,
                half_height,
            } => {
                w.put(&2u8)?;
                w.put(&(*radius, *half_height))
            }
        }
    }
    fn read(r: &mut Reader<'_>) -> WireResult<Self> {
        match r.get::<u8>()? {
            0 => Ok(Self::Sphere { radius: r.get()? }),
            1 => Ok(Self::Box {
                half_extents: r.get()?,
            }),
            2 => Ok(Self::Cylinder {
                radius: r.get()?,
                half_height: r.get()?,
            }),
            _ => Err(Invalid),
        }
    }
}
