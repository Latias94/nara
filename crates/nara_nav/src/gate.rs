#[cfg(feature = "3d")]
use crate::NavMesh3dQuery;
use crate::{OffMeshLinkId, OffMeshLinkPolicy};

/// Policy change on the controller, independent of whether a query is attached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OffMeshLinkGateTransition {
    pub previous: OffMeshLinkPolicy,
    pub current: OffMeshLinkPolicy,
    pub changed: bool,
}

/// Drives one query-local link from open (0) to closed (1) at a normalized speed.
/// Count only committed crossings of this link when stepping before navigation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OffMeshLinkController3d {
    pub link: OffMeshLinkId,
    pub target_closed: bool,
    pub transition_speed: f32,
    pub hold_while_draining: bool,
    progress: f32,
    drain_threshold: f32,
    close_threshold: f32,
    policy: OffMeshLinkPolicy,
}

impl OffMeshLinkController3d {
    #[must_use]
    pub fn new(link: OffMeshLinkId) -> Self {
        Self {
            link,
            target_closed: false,
            transition_speed: 1.0,
            hold_while_draining: true,
            progress: 0.0,
            drain_threshold: 0.05,
            close_threshold: 0.16,
            policy: OffMeshLinkPolicy::Open,
        }
    }

    /// Requires 0 < drain < close <= 1.
    #[must_use]
    pub fn with_thresholds(mut self, drain: f32, close: f32) -> Option<Self> {
        if !(0.0 < drain && drain < close && close <= 1.0) {
            return None;
        }
        self.drain_threshold = drain;
        self.close_threshold = close;
        self.set_progress(self.progress);
        Some(self)
    }

    #[must_use]
    pub fn progress(&self) -> f32 {
        self.progress
    }

    #[must_use]
    pub fn policy(&self) -> OffMeshLinkPolicy {
        self.policy
    }

    #[cfg(feature = "3d")]
    pub(crate) fn set_deck_policy(&mut self, policy: OffMeshLinkPolicy) {
        self.set_progress(match policy {
            OffMeshLinkPolicy::Open => 0.,
            OffMeshLinkPolicy::DrainOnly => self.drain_threshold,
            OffMeshLinkPolicy::Closed => 1.,
        });
    }

    /// Restores the physical pose before the next occupancy check.
    pub fn set_progress(&mut self, progress: f32) {
        self.progress = if progress.is_finite() {
            progress.clamp(0.0, 1.0)
        } else {
            1.0
        };
        self.policy = if self.progress >= self.close_threshold {
            OffMeshLinkPolicy::Closed
        } else if self.progress >= self.drain_threshold {
            OffMeshLinkPolicy::DrainOnly
        } else {
            OffMeshLinkPolicy::Open
        };
    }

    /// Refuse new entries immediately while draining. A late occupancy report
    /// holds the current pose if already past the drain point.
    pub fn step(
        &mut self,
        delta_seconds: f32,
        active_crossers: usize,
    ) -> OffMeshLinkGateTransition {
        let previous = self.policy;
        let step = (crate::nonnegative(delta_seconds) * crate::nonnegative(self.transition_speed))
            .min(1.0) as f32;
        let draining = self.target_closed
            && self.hold_while_draining
            && active_crossers > 0
            && self.progress < self.close_threshold;
        if draining {
            self.progress = (self.progress + step).min(self.progress.max(self.drain_threshold));
            self.policy = OffMeshLinkPolicy::DrainOnly;
        } else if self.target_closed {
            self.set_progress(self.progress + step);
            if previous == OffMeshLinkPolicy::DrainOnly && self.policy == OffMeshLinkPolicy::Open {
                self.policy = OffMeshLinkPolicy::DrainOnly;
            }
        } else {
            self.set_progress(self.progress - step);
        }
        OffMeshLinkGateTransition {
            previous,
            current: self.policy,
            changed: previous != self.policy,
        }
    }

    /// Returns true only when an existing link changed policy.
    #[cfg(feature = "3d")]
    pub fn sync_query(&self, query: &mut NavMesh3dQuery) -> bool {
        query
            .off_mesh_link_policy(self.link)
            .is_some_and(|current| current != self.policy)
            && query.set_off_mesh_link_policy(self.link, self.policy)
    }

    #[cfg(feature = "2d")]
    pub fn sync_query_2d(&self, query: &mut crate::NavMesh2dQuery) -> bool {
        query
            .off_mesh_link_policy(self.link)
            .is_some_and(|old| old != self.policy)
            && query.set_off_mesh_link_policy(self.link, self.policy)
    }

    /// Apply this gate to the matching tiled handle, reporting actual transitions.
    #[cfg(feature = "3d")]
    pub fn sync_tiled(&self, grid: &mut crate::TiledNavMesh3d) -> bool {
        grid.off_mesh_link_policy(self.link)
            .is_some_and(|current| current != self.policy)
            && grid.set_off_mesh_link_policy(self.link, self.policy)
    }

    #[cfg(feature = "3d")]
    pub fn step_and_sync(
        &mut self,
        query: &mut NavMesh3dQuery,
        delta_seconds: f32,
        active_crossers: usize,
    ) -> OffMeshLinkGateTransition {
        let transition = self.step(delta_seconds, active_crossers);
        self.sync_query(query);
        transition
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use OffMeshLinkPolicy::{Closed, DrainOnly, Open};

    #[test]
    fn transitions_and_reversal_follow_physical_progress() {
        let mut gate = OffMeshLinkController3d::new(OffMeshLinkId::allocate().unwrap());
        gate.target_closed = true;
        assert!(!gate.step(f32::NAN, 0).changed);
        let transition = gate.step(0.1, 0);
        assert_eq!((transition.previous, transition.current), (Open, DrainOnly));
        assert!(transition.changed);
        assert_eq!(gate.step(1.0, 0).current, Closed);
        assert_eq!(gate.progress(), 1.0);
        gate.target_closed = false;
        assert_eq!(gate.step(0.9, 0).current, DrainOnly);
        assert_eq!(gate.step(1.0, 0).current, Open);
        assert_eq!(gate.progress(), 0.0);
    }

    #[test]
    fn occupied_gate_drains_until_empty_unless_overridden() {
        let gate = OffMeshLinkController3d::new(OffMeshLinkId::allocate().unwrap());
        assert!(gate.with_thresholds(0.2, 0.2).is_none());
        let mut gate = gate.with_thresholds(0.2, 0.4).unwrap();
        gate.target_closed = true;
        assert_eq!(gate.step(0.01, 2).current, DrainOnly);
        assert!(!gate.step(0.01, 0).changed);
        assert!(!gate.step(10.0, 1).changed);
        assert_eq!(gate.progress(), 0.2);
        assert_eq!(gate.step(0.2, 0).current, Closed);
        gate.set_progress(0.0);
        gate.hold_while_draining = false;
        assert_eq!(gate.step(1.0, 1).current, Closed);
        #[cfg(feature = "3d")]
        assert!(!gate.sync_query(&mut NavMesh3dQuery::default()));
    }

    #[cfg(feature = "2d")]
    #[test]
    fn gate_syncs_xy_without_a_3d_backend() {
        use crate::prelude::*;
        use nara_core::Vec2;
        let mesh =
            NavMesh2dAsset::new(vec![Vec2::ZERO, Vec2::X, Vec2::Y], vec![[0, 1, 2]]).unwrap();
        let mut nav = NavMesh2dQuery::new(std::sync::Arc::new(mesh)).unwrap();
        let id = nav
            .add_off_mesh_link(OffMeshLink2d {
                start: Vec2::X,
                end: Vec2::Y,
                area: NavAreaId(0),
                bidirectional: false,
                cost_multiplier: 1.,
                max_snap_distance: 0.,
                tag: 42,
            })
            .unwrap();
        let mut gate = OffMeshLinkController3d::new(id);
        gate.target_closed = true;
        gate.step(1., 1);
        assert!(gate.sync_query_2d(&mut nav));
        assert_eq!(nav.off_mesh_link_policy(id), Some(DrainOnly));
        assert!(!gate.sync_query_2d(&mut nav));
        gate.step(1., 0);
        assert!(gate.sync_query_2d(&mut nav));
        assert_eq!(nav.off_mesh_link_policy(id), Some(Closed));
    }
}
