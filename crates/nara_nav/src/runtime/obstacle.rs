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

/// Planar coordinates occupy XZ, as in SurfacePoint::xyz.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Carve {
    pub center: glam::DVec3,
    pub half: glam::DVec3,
    pub yaw: Option<f64>,
    pub island: IslandId,
}
impl Carve {
    pub fn obstacle<V: SurfacePoint>(self, view: &hodox::NavView<V>) -> Option<DynamicObstacle<V>> {
        let pose = view.island(self.island)?.pose;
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
        crate::rollback::dvec3(d, self.center)?;
        crate::rollback::dvec3(d, self.half)?;
        d.push_bool(self.yaw.is_some());
        d.push_f64(self.yaw.unwrap_or_default())?;
        d.push_u64(self.island.0);
        Ok(())
    }
}
#[cfg(feature = "rollback")]
crate::portable::record!(Carve, center, half, yaw, island);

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
        next.iter()
            .enumerate()
            .filter_map(|(index, input)| {
                if input.island.0 != 0 {
                    let old = if previous.get(index) == Some(input) {
                        Some(index)
                    } else {
                        previous.iter().position(|p| p == input)
                    };
                    if let Some(bound) = old.and_then(|i| self.obstacles.get(i)) {
                        return Some(bound.clone());
                    }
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
