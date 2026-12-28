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
                .is_none_or(|(a, b)| a.same_generation(b))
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
