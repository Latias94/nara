use super::*;

impl PlatformerSweep<'_> {
    pub(super) fn one_way_landing(
        &self,
        origin: Pose,
        from: Vector,
        to: Vector,
        remaining_after_segment: Vector,
        seconds_left: f32,
        result: &mut PlatformerMovement,
    ) -> Option<SweepMovement> {
        let queries = self.one_way.as_ref()?;
        let displacement = to - from;
        let up = native_vector(self.config.up);
        if displacement == Vector::ZERO {
            return None;
        }
        let pose = Pose::from_translation(from) * origin;
        let hit = self.cast_support(
            queries,
            &pose,
            displacement,
            cast_options(self.config.margin, 1.0),
            SupportCast::OneWayMovement,
            None,
        )?;
        result.record_solid(hit.normal, up, self.config.max_slope_climb_angle);
        let travelled = displacement * hit.time_of_impact;
        Some(SweepMovement::Landed {
            translation: from + travelled,
            seconds_left: seconds_left
                * (1.0
                    - travelled.length()
                        / (displacement.length() + remaining_after_segment.length()))
                .max(0.0),
            // The rest of this segment and Rapier's remaining motion already account for solids.
            remaining: displacement - travelled + remaining_after_segment,
            hit,
        })
    }

    pub(super) fn ground_hit(
        &self,
        pose: &Pose,
        options: ShapeCastOptions,
        only: Option<ColliderHandle>,
    ) -> Result<Option<GroundHit>, PhysicsError2d> {
        let up = native_vector(self.config.up);
        self.validate_probe(pose, -up * options.max_time_of_impact)?;
        let solid = self.cast_support(
            &self.solids,
            pose,
            -up,
            options,
            SupportCast::SolidGround,
            only,
        );
        let one_way = self.one_way.as_ref().and_then(|queries| {
            self.cast_support(queries, pose, -up, options, SupportCast::OneWayGround, only)
        });
        Ok(GroundHit::nearer(solid, one_way))
    }

    pub(super) fn cast_support(
        &self,
        queries: &QueryPipeline,
        pose: &Pose,
        direction: Vector,
        options: ShapeCastOptions,
        cast: SupportCast,
        only: Option<ColliderHandle>,
    ) -> Option<GroundHit> {
        let shape = self.shape.as_ref();
        let up = native_vector(self.config.up);
        let motion_epsilon = direction.length() * ONE_WAY_EPSILON;
        let margin = self.config.margin;
        let epsilon = self.config.one_way_epsilon(self.length_unit);
        let end = Pose::from_translation(direction * options.max_time_of_impact) * *pose;
        let bounds = shape
            .compute_aabb(pose)
            .merged(&shape.compute_aabb(&end))
            .loosened(options.target_distance + epsilon);
        let mut nearest: Option<GroundHit> = None;
        for (handle, collider) in queries.intersect_aabb_conservative(bounds) {
            if only.is_some_and(|only| only != handle) {
                continue;
            }
            let Some(entity) = self.world.collider_entity(handle) else {
                continue;
            };
            let order = self.world.body_order_key(entity);
            let collider_pose = collider.position();
            let surface = self.surfaces.surface(handle);
            let outward = surface.map_or(up, |surface| surface.normal(collider_pose));
            if surface.is_some() && direction.dot(outward) > motion_epsilon {
                continue;
            }
            let feet = surface.and_then(|_| character_support_point(shape, pose, -outward));
            for_each_part_in_bounds(collider, &bounds, |index, part_pose, part| {
                if surface.is_some()
                    && self.surfaces.ignores_sweep_part(self.entity, handle, index)
                    && shapes_intersect(pose, shape, part_pose, part)
                {
                    return;
                }
                let height = feet.zip(part.as_support_map()).map(|(feet, part)| {
                    (feet - part.support_point(part_pose, outward)).dot(outward)
                });
                // Tangential travel above the entire part cannot enter its front.
                // Avoid recasting against a rounded corner after climbing onto the top.
                if height.is_some_and(|h| h >= -epsilon)
                    && direction.dot(outward) >= -motion_epsilon
                {
                    return;
                }
                // A negative height only puts the feet below the part's highest point.
                // On a slope or curved face the character may still be separated.
                let hit = if let (Some(surface), Some(height)) = (surface, height)
                    && height < -epsilon
                    && let Ok(Some(hit)) = contact(part_pose, part, pose, shape, 0.0)
                    && hit.dist <= 0.0
                {
                    if hit.dist < -surface.tolerance {
                        return;
                    }
                    Some(GroundHit {
                        rank: nara_physics::HitRank {
                            distance: 0.,
                            quality: hit.normal1.dot(up),
                            order,
                            part: index,
                        },
                        collider: handle,
                        time_of_impact: 0.0,
                        point: hit.point1,
                        normal: hit.normal1,
                        rise_to_top: margin - height,
                        outward,
                    })
                } else {
                    cast_shapes(
                        part_pose,
                        Vector::ZERO,
                        part,
                        pose,
                        direction,
                        shape,
                        options,
                    )
                    .ok()
                    .flatten()
                    .map(|hit| GroundHit {
                        rank: nara_physics::HitRank {
                            distance: hit.time_of_impact,
                            quality: (part_pose.rotation * hit.normal1).dot(up),
                            order,
                            part: index,
                        },
                        collider: handle,
                        time_of_impact: hit.time_of_impact,
                        normal: part_pose.rotation * hit.normal1,
                        point: *part_pose * hit.witness1,
                        rise_to_top: height.map_or(0.0, |height| {
                            (margin - height - direction.dot(outward) * hit.time_of_impact).max(0.0)
                        }),
                        outward,
                    })
                };
                if let Some(hit) = hit
                    && (surface.is_none()
                        || (NormalizedOneWaySurface::faces(hit.normal, outward)
                            && hit.normal.dot(direction) < -motion_epsilon))
                    && (matches!(cast, SupportCast::OneWayMovement)
                        || hit.normal.dot(up) >= GROUND_DOT)
                    && nearest.is_none_or(|old| hit.rank.compare(&old.rank).is_lt())
                {
                    nearest = Some(hit);
                }
            });
        }
        nearest
    }
}
fn character_support_point(shape: &dyn Shape, pose: &Pose, direction: Vector) -> Option<Vector> {
    if let Some(map) = shape.as_support_map() {
        return Some(map.support_point(pose, direction));
    }
    // A polyline has no convex support map, but its extreme vertex still defines foot height.
    let local = pose.rotation.inverse() * direction;
    let vertex = shape
        .as_polyline()?
        .vertices()
        .iter()
        .max_by(|a, b| (a.dot(local) + 0.0).total_cmp(&(b.dot(local) + 0.0)))?;
    Some(*pose * *vertex)
}
