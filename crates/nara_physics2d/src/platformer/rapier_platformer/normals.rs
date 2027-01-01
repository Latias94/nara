use super::*;

impl PlatformerSweep<'_> {
    pub(super) fn refine_hit_normal(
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
        let margin = self.config.margin;
        let contact_tolerance = 1.0e-3 * self.length_unit;
        let Ok(Some(found)) = contact(
            &part_pose,
            part_shape,
            hit_pose,
            self.shape.as_ref(),
            margin + 2.0 * contact_tolerance,
        ) else {
            return base;
        };
        if found.dist > margin + contact_tolerance {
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
}
