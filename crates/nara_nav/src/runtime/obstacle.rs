use super::*;
use hodox::{DynamicObstacle, identity::IslandId};

/// Attach a carving obstacle to a moving island. The entity still supplies a
/// world transform. Carving stores its footprint relative to the deck.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, nara_ecs::Component)]
pub struct NavObstacleIsland(pub IslandId);
#[cfg(feature = "3d")]
impl NavObstacleIsland {
    pub(crate) fn is_moving(&self) -> bool {
        self.0 != IslandId(0)
    }
}

// The map lives in steering history. Entity generations distinguish equal inputs,
// and portable checkpoints remap every key through the caller's stable ordinals.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Attachment {
    island: IslandId,
    incarnation: hodox::identity::IslandIncarnation,
    input: glam::DVec3,
    translation: glam::DVec3,
    yaw: f64,
}
#[cfg(feature = "rollback")]
crate::portable::record!(Attachment, island, incarnation, input, translation, yaw);
impl Attachment {
    #[cfg(feature = "rollback")]
    pub(crate) fn digest(
        &self,
        d: &mut nara_input::replay::CanonicalDigest,
    ) -> crate::rollback::DigestResult {
        d.push_u64(self.island.0);
        d.push_u64(self.incarnation.0);
        crate::rollback::dvec3(d, self.input)?;
        crate::rollback::dvec3(d, self.translation)?;
        d.push_f64(self.yaw)
    }

    #[cfg(feature = "2d")]
    pub(crate) fn rebase(
        &mut self,
        entity: nara_ecs::Entity,
        poses: &nara_scene::WorldOriginRebasePoses3d,
        delta: glam::Vec3,
        old: glam::DVec2,
        new: glam::DVec2,
    ) {
        let before = glam::DVec2::new(self.input.x, self.input.z) + old;
        let after = poses
            .translate_position(entity, before.as_vec2().extend(0.), delta)
            .truncate();
        let correction = after.as_dvec2() - new - (before - old);
        // Shift the reference frame with any rounding in the published ECS pose.
        // A separate edit in this tick still differs from this predicted input.
        let shift = glam::DVec3::new(correction.x, 0., correction.y);
        self.input += shift;
        self.translation += shift;
    }

    #[cfg(feature = "3d")]
    pub(crate) fn live_affine(
        &self,
        view: &hodox::NavView3d,
        mut affine: glam::Affine3A,
        position: glam::Vec3,
    ) -> Option<glam::Affine3A> {
        let yaw = view.island(self.island)?.pose.yaw_rad - self.yaw;
        affine.matrix3 = glam::Mat3A::from_rotation_y(yaw as f32) * affine.matrix3;
        affine.translation = position.into();
        Some(affine)
    }

    // Input and output are in source space. The cut remains in the original
    // attachment frame even when the ECS transform is stationary on a moving deck.
    pub(crate) fn resolve<V: SurfacePoint>(
        view: &hodox::NavView<V>,
        island: IslandId,
        input: glam::DVec3,
        previous: Option<&Self>,
        cut: Option<&mut Carve>,
    ) -> Option<(Self, glam::DVec3)> {
        let record = view.island(island)?;
        let binding = previous
            .copied()
            .filter(|p| {
                p.island == island && p.incarnation == record.incarnation && p.input == input
            })
            .unwrap_or(Self {
                island,
                incarnation: record.incarnation,
                input,
                translation: glam::DVec3::from_array(record.pose.translation.xyz().to_array()),
                yaw: record.pose.yaw_rad,
            });
        let point = |p: glam::DVec3| V::from_xyz(DVec3::from_array(p.to_array()));
        let frame = hodox::IslandPose::new(point(binding.translation), binding.yaw)?;
        if let Some(cut) = cut {
            cut.center =
                glam::DVec3::from_array(frame.world_to_local(point(cut.center)).xyz().to_array());
            cut.yaw = cut
                .yaw
                .map(|yaw| yaw - frame.yaw_rad)
                .or_else(|| (frame.yaw_rad != 0.).then_some(-frame.yaw_rad));
            cut.local = true;
        }
        let live = record
            .pose
            .local_to_world(frame.world_to_local(point(input)));
        Some((binding, glam::DVec3::from_array(live.xyz().to_array())))
    }
}

/// Planar coordinates occupy XZ, as in SurfacePoint::xyz.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Carve {
    pub local: bool,
    pub center: glam::DVec3,
    pub half: glam::DVec3,
    pub yaw: Option<f64>,
    pub island: IslandId,
}
impl Carve {
    // Match PartialEq for finite coordinates, including signed zero. Duplicate
    // shapes consume bindings in their original order within each island.
    fn key(&self) -> (u64, [u64; 3], [u64; 3], Option<u64>) {
        let bits = |x: f64| if x == 0. { 0 } else { x.to_bits() };
        (
            self.island.0,
            self.center.to_array().map(bits),
            self.half.to_array().map(bits),
            self.yaw.map(bits),
        )
    }

    pub fn obstacle<V: SurfacePoint>(self, view: &hodox::NavView<V>) -> Option<DynamicObstacle<V>> {
        let pose = if self.local {
            hodox::IslandPose::new(V::from_xyz(DVec3::ZERO), 0.)?
        } else {
            view.island(self.island)?.pose
        };
        let center = pose.world_to_local(V::from_xyz(DVec3::from_array(self.center.to_array())));
        let half = DVec3::from_array(self.half.to_array());
        let obstacle = if self.yaw.unwrap_or_default() != 0.
            || pose.yaw_rad != 0.
            || (V::HAS_ELEVATION && self.yaw.is_some())
        {
            // Snap in deck space so steady transport does not churn the tile.
            // Cover both center quantization and rotation of the farthest corner.
            let yaw = self.yaw.unwrap_or_default() - pose.yaw_rad;
            let step = std::f64::consts::TAU / 65536.;
            let angle = (yaw / step).round() * step;
            let c = snap(center.xyz(), f64::round);
            let delta = (center.xyz() - c).abs();
            let margin = delta.x + delta.z + (half.x + half.z) * (angle - yaw).abs();
            let h = snap(half + DVec3::new(margin, delta.y, margin), f64::ceil);
            DynamicObstacle::obb(V::from_xyz(c), V::from_xyz(h), angle)
        } else {
            DynamicObstacle::aabb(
                V::from_xyz(snap(center.xyz() - half, f64::floor)),
                V::from_xyz(snap(center.xyz() + half, f64::ceil)),
            )
        };
        Some(obstacle.on_island(self.island))
    }
    #[cfg(feature = "rollback")]
    pub fn write_digest(
        &self,
        d: &mut nara_input::replay::CanonicalDigest,
    ) -> crate::rollback::DigestResult {
        d.push_bool(self.local);
        crate::rollback::dvec3(d, self.center)?;
        crate::rollback::dvec3(d, self.half)?;
        d.push_bool(self.yaw.is_some());
        d.push_f64(self.yaw.unwrap_or_default())?;
        d.push_u64(self.island.0);
        Ok(())
    }
}
#[cfg(feature = "rollback")]
crate::portable::record!(Carve, local, center, half, yaw, island);

impl<V: SurfacePoint> Runtime<V> {
    // A new snapshot may change the ordering of the other obstacles. Keep a
    // stationary attachment in its original island frame until its input moves.
    pub(crate) fn resolve_carves(
        &self,
        previous: &[Carve],
        next: &[Carve],
        offset: glam::DVec3,
    ) -> Vec<DynamicObstacle<V>> {
        let view = self.world.view();
        let mut bindings = std::collections::BTreeMap::new();
        if next.iter().any(|input| !input.local && input.island.0 != 0) {
            for (index, input) in previous.iter().enumerate().rev() {
                if !input.local && input.island.0 != 0 {
                    bindings
                        .entry(input.key())
                        .or_insert_with(Vec::new)
                        .push(index);
                }
            }
        }
        next.iter()
            .filter_map(|input| {
                if input.local {
                    return input.obstacle(&view);
                }
                if input.island.0 != 0
                    && let Some(index) = bindings.get_mut(&input.key()).and_then(Vec::pop)
                    && let Some(bound) = self.obstacles.get(index)
                {
                    return Some(bound.clone());
                }
                Carve {
                    center: input.center - offset,
                    ..*input
                }
                .obstacle(&view)
            })
            .collect()
    }

    // Hodox removes attached obstacles on unmount. Compact the remaining host
    // ordinals in the same transaction so checkpoints keep dense obstacle IDs.
    pub(crate) fn unmount_island(&mut self, id: IslandId) -> Result<(), TransactionError> {
        let mut tx = self.tx();
        tx.unmount_island(id);
        let mut kept = 0;
        for (i, obstacle) in self.obstacles.iter().enumerate() {
            if obstacle.island != id {
                if kept != i {
                    tx.upsert_obstacle(ObstacleId(kept as u64), obstacle.clone());
                }
                kept += 1;
            }
        }
        for i in kept..self.obstacles.len() {
            tx.remove_obstacle(ObstacleId(i as u64));
        }
        self.commit(tx)?;
        self.obstacles.retain(|o| o.island != id);
        Ok(())
    }
}
