use nara_input::replay::CanonicalDigest;

use crate::rollback::{DigestResult, dvec2, optional, write_mode};

use super::*;

impl NavAgent2d {
    /// Compares native state, including the generation tokens used for replanning.
    #[must_use]
    pub fn checkpoint_eq(&self, other: &Self) -> bool {
        self == other
            && self
                .plan
                .as_ref()
                .zip(other.plan.as_ref())
                .is_none_or(|(a, b)| {
                    Arc::ptr_eq(&a.publication, &b.publication)
                        && Arc::ptr_eq(&a.generation, &b.generation)
                        && Arc::ptr_eq(&a.filter_revision, &b.filter_revision)
                })
            && self
                .path
                .as_ref()
                .zip(other.path.as_ref())
                .is_none_or(|(a, b)| a.checkpoint_eq(b))
    }

    /// Writes the agent's fixed-step state with plan validity relative to the installed query.
    pub fn write_checkpoint_digest(
        &self,
        query: Option<&NavMesh2dQuery>,
        digest: &mut CanonicalDigest,
    ) -> DigestResult {
        for value in [
            self.speed,
            self.acceleration,
            self.arrival_distance,
            self.radius,
            self.max_snap_distance,
            self.neighbor_distance,
            self.time_horizon,
        ] {
            digest.push_f32(value)?;
        }
        digest.push_u64(self.area_mask.0);
        digest.push_u8(self.avoidance_priority);
        digest.push_u32(self.avoidance_layers);
        digest.push_u32(self.avoidance_mask);
        write_mode(digest, self.motion_mode);
        for value in [self.auto_repath, self.enabled] {
            digest.push_bool(value);
        }
        digest.push_u8(self.outcome.digest_tag());
        digest.push_u64(self.next as u64);
        optional(digest, self.current_face, crate::rollback::surface_key)?;
        optional(digest, self.committed_progress, CanonicalDigest::push_f32)?;
        optional(digest, self.resumed.as_deref(), |digest, resume| {
            let link = resume.link;
            digest.push_bool(resume.reverse);
            digest.push_bool(resume.ready);
            digest.push_u8(resume.kind as u8);
            optional(digest, resume.external_pose, dvec2)?;
            digest.push_bool(resume.bound);
            digest.push_bool(resume.pending_pose);
            dvec2(digest, resume.launch)?;
            dvec2(digest, resume.start)?;
            dvec2(digest, resume.end)?;
            digest.push_f64(resume.after_exit)?;
            digest.push_u64(
                query
                    .and_then(|q| q.link_ordinal(link.id))
                    .map_or(u64::MAX, |n| n as u64),
            );
            digest.push_vec2(link.start)?;
            digest.push_vec2(link.end)?;
            digest.push_f32(link.progress)?;
            digest.push_u32(link.tag);
            digest.push_u8(link.area.0);
            Ok(())
        })?;
        digest.push_vec2(self.velocity)?;
        digest.push_vec2(self.desired_velocity)?;
        optional(digest, self.target, CanonicalDigest::push_vec2)?;
        optional(digest, self.retreat, |digest, retreat| {
            digest.push_vec2(retreat.anchor)?;
            digest.push_vec2(retreat.last_position)
        })?;
        optional(
            digest,
            self.motion_remainder,
            |digest, (applied, remainder)| {
                digest.push_vec2(applied)?;
                dvec2(digest, remainder)
            },
        )?;
        optional(digest, self.path.as_ref(), |digest, path| {
            path.write_digest(query, digest)
        })?;
        optional(digest, self.plan.as_ref(), |digest, plan| {
            digest.push_bool(
                query.is_some_and(|query| Arc::ptr_eq(&plan.generation, query.generation())),
            );
            digest.push_bool(
                query.is_some_and(|query| {
                    Arc::ptr_eq(&plan.filter_revision, query.filter_revision())
                }),
            );
            digest
                .push_bool(query.is_some_and(|q| Arc::ptr_eq(q.publication(), &plan.publication)));
            digest.push_bool(
                query.is_some_and(|q| Arc::ptr_eq(q.carve_revision(), &plan.carve_revision)),
            );
            digest.push_u64(plan.effective_mask.0);
            plan.policy.write_digest(digest)?;
            digest.push_bool(plan.waiting_for_surface);
            optional(digest, plan.blocked_direct, CanonicalDigest::push_vec2)?;
            Ok(())
        })
    }
}
use crate::portable::{
    PortableNavError::Invalid, Reader, Result as WireResult, Wire, Writer, check, record,
};
record!(
    Plan,
    generation,
    publication,
    carve_revision,
    filter_revision,
    effective_mask,
    policy,
    waiting_for_surface,
    blocked_direct
);
record!(
    NavAgent2d,
    speed,
    acceleration,
    arrival_distance,
    radius,
    area_mask,
    max_snap_distance,
    auto_repath,
    motion_mode,
    enabled,
    neighbor_distance,
    time_horizon,
    avoidance_priority,
    avoidance_layers,
    avoidance_mask,
    current_face,
    path,
    committed_progress,
    resumed,
    next,
    target,
    plan,
    outcome,
    retreat,
    velocity,
    desired_velocity,
    motion_remainder
);
impl NavAgent2d {
    pub(crate) fn validate_portable(&self) -> WireResult<()> {
        check(
            [
                self.speed,
                self.acceleration,
                self.arrival_distance,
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
record!(NavObstacle2d, radius, shape, avoid, carve, enabled, padding);
impl NavObstacle2d {
    pub(crate) fn validate_portable(&self) -> WireResult<()> {
        check(
            self.radius >= 0.
                && self.padding >= 0.
                && !matches!(self.shape,NavObstacleShape2d::Box{half_extents} if half_extents.min_element()<=0.),
        )
    }
}
impl Wire for NavObstacleShape2d {
    fn write(&self, w: &mut Writer) -> WireResult<()> {
        match self {
            Self::Circle => w.put(&0u8),
            Self::Box { half_extents } => {
                w.put(&1u8)?;
                w.put(half_extents)
            }
            Self::Polygon(p) => {
                w.put(&2u8)?;
                w.put(&p.vertices().to_vec())
            }
        }
    }
    fn read(r: &mut Reader<'_>) -> WireResult<Self> {
        match r.get::<u8>()? {
            0 => Ok(Self::Circle),
            1 => Ok(Self::Box {
                half_extents: r.get()?,
            }),
            2 => Ok(Self::Polygon(
                NavPolygon2d::new(&r.get::<Vec<_>>()?).ok_or(Invalid)?,
            )),
            _ => Err(Invalid),
        }
    }
}
