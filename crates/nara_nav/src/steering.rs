use std::sync::Arc;

use glam::DVec3;
use nara_core::Vec3;
use nara_ecs::{Component, SystemSet};
use nara_scene::spatial::Transform;

use crate::repath::{RepathPolicy, Retreat};
use crate::tiled::query::{CorridorCursor, SearchWatch};
use crate::{MotionMode, NavAreaMask, NavObstacleShape3d, NavPath3d, NavPathStatus};

mod planner;
mod platform;
pub(crate) mod pose;
#[cfg(feature = "rollback")]
mod rollback;
mod simulation;
pub use simulation::NavSteeringState3d;
pub(crate) use simulation::update;

/// Runs carving, planning, avoidance, and motion in [`nara_app::FixedSimSet::NavPlan`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, SystemSet)]
pub struct Nav3dUpdateSet;

/// An obstacle participating in avoidance and, when `carve` is set, mesh updates.
///
/// Set `shape` for both standalone and tiled navigation. For a former base-anchored
/// cylinder, use [`Self::cylinder`] and move its transform up by half the height.
#[derive(Clone, Copy, Debug, PartialEq, Component)]
#[require(Transform)]
pub struct NavObstacle3d {
    /// Enables carving. A tiled baker receives the shape and its world transform.
    pub carve: bool,
    pub enabled: bool,
    /// Centered, local-space shape used by avoidance and carving.
    pub shape: NavObstacleShape3d,
    /// Additional world-space expansion around the obstacle shape.
    pub padding: f32,
}

impl Default for NavObstacle3d {
    fn default() -> Self {
        Self {
            carve: false,
            enabled: true,
            shape: NavObstacleShape3d::default(),
            padding: 0.0,
        }
    }
}

impl NavObstacle3d {
    /// Spawn this obstacle with an island attachment. Supply its world pose as usual.
    #[must_use]
    pub fn on_island(self, island: hodox::identity::IslandId) -> (Self, crate::NavObstacleIsland) {
        (self, crate::NavObstacleIsland(island))
    }

    /// Creates an enabled cylinder centered on the entity with the given full height.
    #[must_use]
    pub fn cylinder(radius: f32, height: f32) -> Self {
        Self {
            shape: NavObstacleShape3d::Cylinder {
                radius,
                half_height: height * 0.5,
            },
            ..Self::default()
        }
    }
}

/// A manual waypoint cursor or an autonomous fixed-step agent.
///
/// [`Self::set_destination`] requests planning. The plugin reads the world-space origin of
/// the entity's `Transform` as the agent's feet. In [`MotionMode::Velocity`], a controller
/// can consume the solved [`Self::velocity`] and apply it to the pose itself.
/// Surface steps follow shared portals and use the mesh height. A committed off-mesh crossing
/// interpolates between the anchors, then resumes surface steering. XZ crowd avoidance uses
/// overlapping height spans and yields to the walkable surface boundary.
#[derive(Clone, Debug, Component)]
#[cfg_attr(feature = "rollback", derive(PartialEq))]
#[require(Transform)]
pub struct NavAgent3d {
    /// Travel speed in scene units per second. Nonpositive or nonfinite values stop steering.
    pub speed: f32,
    /// Speed change in scene units per second squared. Zero allows an immediate speed change.
    pub acceleration: f32,
    /// Maximum yaw change in radians per second. A nonpositive value leaves rotation to the game.
    pub turn_speed: f32,
    /// Slowdown radius measured along the remaining path. The agent still reaches its last point.
    pub stopping_distance: f32,
    /// World-space avoidance cylinder radius.
    pub radius: f32,
    /// World-space avoidance cylinder height, measured up from the feet.
    pub height: f32,
    /// Repairs invalidated routes and retries partial routes when carves change. Complete routes
    /// that remain walkable survive carve edits. With replanning disabled, invalid routes stop.
    /// Explicit destinations, repath requests and changes to area mask or snap distance
    /// always request a search. Disable this to stop on invalidation without automatic repair.
    pub auto_repath: bool,
    /// Combined with the active query's default area mask.
    pub area_mask: NavAreaMask,
    pub enabled: bool,
    pub motion_mode: MotionMode,
    /// Higher values take a smaller share of the correction when both agents can steer.
    pub avoidance_priority: u8,
    /// Group bits visible to other steering agents.
    pub avoidance_layers: u32,
    /// Groups this agent avoids. Passive obstacles always apply.
    pub avoidance_mask: u32,
    /// XZ neighbor range. Overlapping cylinders also qualify.
    pub neighbor_distance: f32,
    /// Forward prediction time in seconds. A nonpositive or nonfinite value uses one fixed step.
    pub time_horizon: f32,
    /// Maximum 3D snap distance when binding a target or finding the current surface.
    pub max_snap_distance: f32,
    path: Option<NavPath3d>,
    current_face: Option<hodox::identity::SurfaceKey>,
    passenger: Option<platform::Passenger>,
    // Set only by a committed step, a confirmed external pose or a saved crossing.
    committed_progress: Option<f32>,
    resumed: Option<Box<crate::traversal::Resumed<Vec3, DVec3>>>,
    next: usize,
    target: Option<DVec3>,
    plan: Option<PlanStamp>,
    corridor: CorridorCursor,
    external_step: Option<(Vec3, CorridorCursor)>,
    outcome: crate::repath::PathOutcome,
    // Last safe anchor when a crossing is interrupted outside the mesh's snap range.
    retreat: Option<Retreat<DVec3>>,
    velocity: Vec3,
    desired_velocity: Vec3,
    motion_remainder: Option<(Vec3, DVec3)>,
}

#[derive(Clone, Debug)]
#[cfg_attr(feature = "rollback", derive(PartialEq))]
enum PlanStamp {
    Standalone(StandalonePlan),
    Tiled(TiledPlan),
}

#[derive(Clone, Debug)]
#[cfg_attr(feature = "rollback", derive(PartialEq))]
struct StandalonePlan {
    revision: Arc<()>,
    removal_revision: crate::query::RemovalRevision,
    surface_revision: Arc<()>,
    policy: RepathPolicy,
    waiting_for_surface: bool,
}

#[derive(Clone, Debug)]
#[cfg_attr(feature = "rollback", derive(PartialEq))]
struct TiledPlan {
    identity: Arc<()>,
    filter_revision: Arc<()>,
    surface_revision: u64,
    surface_publication: Arc<()>,
    policy: RepathPolicy,
    watch: SearchWatch,
    needs_search: bool,
    waiting_for_surface: bool,
}

crate::traversal::traversal!(
    NavAgent3d,
    Vec3,
    DVec3,
    as_dvec3,
    as_vec3,
    ActiveOffMeshLink3d,
    NavMesh3dQuery,
    dyn CrossingSurface
);

// Keep concrete public query parameters for ECS resource type inference.
trait CrossingSurface {
    fn trace(
        &self,
        agent: &mut NavAgent3d,
        from: DVec3,
        end: DVec3,
        target: DVec3,
    ) -> Option<(DVec3, bool)>;
    fn filter(&self) -> &crate::NavQueryFilter;
    fn link_motion(&self, id: crate::OffMeshLinkId) -> Option<crate::traversal::LinkMotion<DVec3>>;
    fn off_mesh_link_policy(&self, id: crate::OffMeshLinkId) -> Option<crate::OffMeshLinkPolicy>;
    fn resolve_crossing(
        &self,
        link: &ActiveOffMeshLink3d,
        bound: bool,
        filter: &crate::NavQueryFilter,
    ) -> Option<crate::traversal::Binding<DVec3>>;
}

macro_rules! crossing_surface {
    ($query:ty,$trace:expr) => {
        impl CrossingSurface for $query {
            fn trace(
                &self,
                agent: &mut NavAgent3d,
                from: DVec3,
                end: DVec3,
                target: DVec3,
            ) -> Option<(DVec3, bool)> {
                let mut filter = self.filter().clone();
                filter.area_mask.0 &= agent.area_mask.0;
                ($trace)(self, agent, from, end, target, &filter)
            }
            fn link_motion(
                &self,
                id: crate::OffMeshLinkId,
            ) -> Option<crate::traversal::LinkMotion<DVec3>> {
                self.link_motion(id)
            }
            fn filter(&self) -> &crate::NavQueryFilter {
                self.filter()
            }
            fn off_mesh_link_policy(
                &self,
                id: crate::OffMeshLinkId,
            ) -> Option<crate::OffMeshLinkPolicy> {
                self.off_mesh_link_policy(id)
            }
            fn resolve_crossing(
                &self,
                link: &ActiveOffMeshLink3d,
                bound: bool,
                filter: &crate::NavQueryFilter,
            ) -> Option<crate::traversal::Binding<DVec3>> {
                self.resolve_crossing(link, bound, filter)
            }
        }
    };
}
crossing_surface!(
    crate::NavMesh3dQuery,
    |nav: &crate::NavMesh3dQuery,
     agent: &mut NavAgent3d,
     from: DVec3,
     end: DVec3,
     _,
     filter: &crate::NavQueryFilter| {
        let step = agent.surface_step(nav, from, end, filter, crate::runtime::ApplyStep::Commit)?;
        Some((step.point, step.replaced))
    }
);
crossing_surface!(
    crate::TiledNavMesh3d,
    |nav: &crate::TiledNavMesh3d,
     agent: &mut NavAgent3d,
     from: DVec3,
     end: DVec3,
     target: DVec3,
     filter: &crate::NavQueryFilter| {
        use glam::Vec3Swizzles;
        let (point, cursor, _) = nav.constrain_step(
            agent.path.as_ref()?,
            agent.corridor,
            from,
            crate::tiled::query::SurfaceStep {
                filter: nav.runtime.filter(filter),
                end: end.xz(),
                target,
                distance: from.distance(end),
                max_snap_distance: agent.max_snap_distance,
            },
        )?;
        agent.corridor = cursor;
        Some((point, false))
    }
);

fn crossing_surface<'a>(
    nav: &'a crate::NavMesh3dQuery,
    tiled: Option<&'a crate::TiledNavMesh3d>,
) -> &'a dyn CrossingSurface {
    match tiled {
        Some(grid) => grid,
        None => nav,
    }
}

impl NavAgent3d {
    /// Submit the controller's pose against the live tiled graph.
    pub fn submit_traversal_progress_on_tiled(
        &mut self,
        grid: &crate::TiledNavMesh3d,
        id: crate::OffMeshLinkId,
        progress: f32,
        position: Vec3,
    ) -> Result<Vec3, crate::NavQueryError> {
        self.submit_progress(grid, id, progress, position)
    }
    /// Bind a compact crossing to this grid before changing the agent's pose.
    pub fn resume_off_mesh_link_on_tiled(
        &mut self,
        grid: &crate::TiledNavMesh3d,
        link: ActiveOffMeshLink3d,
    ) -> Result<Vec3, crate::NavQueryError> {
        self.install_crossing(link, None, Some(grid))
    }

    /// Restore precise position, velocity and braking distance against a tiled surface.
    pub fn resume_off_mesh_link_snapshot_on_tiled(
        &mut self,
        grid: &crate::TiledNavMesh3d,
        snapshot: crate::OffMeshLinkSnapshot<Vec3, DVec3>,
    ) -> Result<Vec3, crate::NavQueryError> {
        self.install_crossing(snapshot.link, Some(snapshot), Some(grid))
    }

    /// Manual traversal with live tiled link policy checks.
    #[must_use]
    pub fn advance_with_tiled(
        &mut self,
        grid: &crate::TiledNavMesh3d,
        position: Vec3,
        distance: f32,
    ) -> Vec3 {
        self.follow(position, distance, None, Some(grid))
    }

    /// Ground-controlled traversal with live tiled link policy checks.
    #[must_use]
    pub fn advance_xz_with_tiled(
        &mut self,
        grid: &crate::TiledNavMesh3d,
        position: Vec3,
        distance: f32,
        vertical_tolerance: f32,
    ) -> Vec3 {
        if !vertical_tolerance.is_finite() || vertical_tolerance < 0. {
            return position;
        }
        self.follow(position, distance, Some(vertical_tolerance), Some(grid))
    }

    fn landing_cursor(&self) -> Option<CorridorCursor> {
        let path = self.path.as_ref()?;
        path.active_link(self.next)?;
        path.tiled_corridor()?.landing(self.next)
    }
}

impl Default for NavAgent3d {
    fn default() -> Self {
        Self {
            speed: 3.5,
            acceleration: 12.0,
            turn_speed: 8.0,
            stopping_distance: 0.5,
            radius: 0.3,
            height: 1.75,
            auto_repath: true,
            area_mask: NavAreaMask::ALL,
            enabled: true,
            motion_mode: MotionMode::default(),
            avoidance_priority: 50,
            avoidance_layers: 1,
            avoidance_mask: u32::MAX,
            neighbor_distance: 5.0,
            time_horizon: 2.0,
            max_snap_distance: 0.5,
            path: None,
            current_face: None,
            passenger: None,
            committed_progress: None,
            resumed: None,
            next: 0,
            target: None,
            plan: None,
            corridor: CorridorCursor::default(),
            external_step: None,
            outcome: crate::repath::PathOutcome::Complete,
            retreat: None,
            velocity: Vec3::ZERO,
            desired_velocity: Vec3::ZERO,
            motion_remainder: None,
        }
    }
}

impl NavAgent3d {
    pub(crate) fn translate_origin(&mut self, delta: Vec3) {
        if let Some((applied, remainder)) = &mut self.motion_remainder {
            let precise = applied.as_dvec3() + *remainder + delta.as_dvec3();
            *applied += delta;
            *remainder = precise - applied.as_dvec3();
        }
        if let Some(active) = &mut self.resumed {
            if let Some(pose) = &mut active.external_pose {
                *pose += delta.as_dvec3();
            }
            active.launch += delta.as_dvec3();
            active.start += delta.as_dvec3();
            active.end += delta.as_dvec3();
            active.link.start = active.start.as_vec3();
            active.link.end = active.end.as_vec3();
        }
        if let Some(target) = &mut self.target {
            *target += delta.as_dvec3();
        }
        if let Some(retreat) = &mut self.retreat {
            retreat.anchor += delta.as_dvec3();
            retreat.last_position += delta.as_dvec3();
        }
        if let Some(path) = &mut self.path {
            path.translate_origin(delta);
        }
        if let Some((position, _)) = &mut self.external_step {
            *position += delta;
        }
    }

    #[must_use]
    pub fn autonomous(target: Vec3) -> Self {
        let mut agent = Self::default().with_motion_mode(MotionMode::Transform);
        agent.set_destination(target);
        agent
    }

    /// Installs a path and clears the destination. Fixed steering uses the active mesh.
    pub fn follow_path(&mut self, path: NavPath3d) {
        self.stop();
        self.current_face = path.first_face();
        self.path = Some(path);
    }

    /// Restore a surface path at its start and bind transport to the current deck pose.
    /// A zero-length path restores an already arrived passenger.
    pub fn resume_surface_path(
        &mut self,
        nav: &crate::NavMesh3dQuery,
        path: NavPath3d,
    ) -> Result<Vec3, crate::NavQueryError> {
        if !nav.is_path_current(&path) || !path.links().is_empty() {
            return Err(crate::NavQueryError::InvalidLinkEndpoints);
        }
        let start = path.waypoint(0).ok_or(crate::NavQueryError::NoMesh)?;
        self.follow_path(path);
        self.motion_remainder = Some((start.as_vec3(), start - start.as_vec3().as_dvec3()));
        self.next = 1;
        if let Some(key) = self.current_face.filter(|key| key.island.0 != 0)
            && let Some(deck) = nav.view().island(key.island)
        {
            self.passenger = Some(platform::Passenger {
                key,
                pose: deck.pose,
                local_velocity: hodox::verim::Vec3::ZERO,
            });
        }
        Ok(start.as_vec3())
    }

    /// Clears the destination, path, and published velocity.
    pub fn stop(&mut self) {
        self.target = None;
        self.retreat = None;
        self.motion_remainder = None;
        self.plan = None;
        self.reset_route();
        self.velocity = Vec3::ZERO;
        self.desired_velocity = Vec3::ZERO;
    }

    /// Requests a world-space destination without changing [`Self::motion_mode`].
    /// A nonfinite destination stops the agent.
    pub fn set_destination(&mut self, target: Vec3) {
        if !target.is_finite() {
            self.stop();
            return;
        }
        if self.destination() != Some(target) {
            self.target = Some(target.as_dvec3());
            self.retarget_route(target.as_dvec3());
        }
    }

    /// Requests a fresh route to the current destination on a subsequent fixed tick.
    pub fn request_repath(&mut self) {
        if self.target.is_some() {
            self.plan = None;
            if !self.has_path() {
                self.reset_route();
            }
        }
    }

    #[must_use]
    pub fn destination(&self) -> Option<Vec3> {
        self.target.map(DVec3::as_vec3)
    }

    /// Whether the current route has waypoints still to traverse.
    #[must_use]
    pub fn has_path(&self) -> bool {
        !self.remaining().is_empty()
    }

    /// True once the current route is exhausted or the agent is idle. An autonomous agent
    /// waiting for a route reports false. Use [`Self::is_partial`] to identify a fallback route.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        !self.has_path() && (self.target.is_none() || self.path.is_some())
    }

    #[must_use]
    pub fn is_partial(&self) -> bool {
        self.outcome.is_partial()
    }

    #[must_use]
    pub fn path_status(&self) -> NavPathStatus {
        use crate::repath::PathOutcome;
        use NavPathStatus::*;
        if self.target.is_some() && self.path.is_none() && self.resumed.is_none() {
            match &self.plan {
                None => return Pending,
                Some(PlanStamp::Standalone(plan)) if plan.waiting_for_surface => {
                    return WaitingForSurface;
                }
                Some(PlanStamp::Tiled(plan)) if plan.needs_search => return Pending,
                Some(PlanStamp::Tiled(plan)) if plan.waiting_for_surface => {
                    return WaitingForSurface;
                }
                _ => {}
            }
        }
        match self.outcome {
            PathOutcome::Invalidated { .. } => Invalidated,
            PathOutcome::Partial => Partial,
            PathOutcome::Complete | PathOutcome::Unreachable => {
                if self.has_path() {
                    Following
                } else if self.path.is_some() {
                    Arrived
                } else if self.target.is_some() {
                    Unreachable
                } else {
                    Idle
                }
            }
        }
    }

    /// Whether the last tiled plan found the target unreachable on the published mesh.
    #[must_use]
    pub fn is_unreachable(&self) -> bool {
        self.outcome.is_unreachable()
    }

    #[must_use]
    pub fn tile_corridor(&self) -> &[crate::NavTileRevision] {
        self.path.as_ref().map_or(&[], NavPath3d::tile_corridor)
    }

    /// Distance along the remaining waypoints from a world-space position.
    #[must_use]
    pub fn remaining_distance(&self, position: Vec3) -> f32 {
        self.route_distance(self.precise_position(position)) as f32
    }

    /// Last fixed step's solved world-space velocity.
    #[must_use]
    pub fn velocity(&self) -> Vec3 {
        self.velocity
    }

    /// Last fixed step's route velocity before acceleration and avoidance.
    #[must_use]
    pub fn desired_velocity(&self) -> Vec3 {
        self.desired_velocity
    }

    fn reset_route(&mut self) {
        self.path = None;
        self.corridor = CorridorCursor::default();
        self.external_step = None;
        self.current_face = None;
        self.passenger = None;
        self.committed_progress = None;
        self.resumed = None;
        self.next = 0;
        self.outcome = crate::repath::PathOutcome::Complete;
    }

    fn precise_position(&self, position: Vec3) -> DVec3 {
        position.as_dvec3()
            + self
                .motion_remainder
                .filter(|(applied, _)| *applied == position)
                .map_or(DVec3::ZERO, |(_, remainder)| remainder)
    }

    fn link_segment(&self) -> Option<(DVec3, DVec3)> {
        Some((self.link_entry()?, self.next_waypoint()?))
    }

    fn within_entry_tolerance(start: DVec3, offset: DVec3) -> bool {
        let tolerance = start.abs().max(DVec3::ONE) * f64::from(f32::EPSILON);
        offset.abs().cmple(tolerance).all()
    }

    fn next_waypoint(&self) -> Option<DVec3> {
        if let Some(r) = &self.resumed {
            return Some(r.end);
        }
        self.path.as_ref()?.waypoint(self.next)
    }

    fn distance_after_exit(&self, end: Vec3) -> f64 {
        if let Some(active) = &self.resumed {
            return active.after_exit;
        }
        self.route_distance(self.next_waypoint().unwrap_or(end.as_dvec3()))
    }

    fn route_distance(&self, position: DVec3) -> f64 {
        if let Some(r) = &self.resumed {
            let end = r.end;
            return position.distance(end) + r.after_exit;
        }
        self.path
            .as_ref()
            .map_or(0.0, |path| path.route_distance(self.next, position))
    }

    /// Waypoints still to be reached, including the current target waypoint.
    #[must_use]
    pub fn remaining(&self) -> &[Vec3] {
        if let Some(resumed) = &self.resumed {
            return std::slice::from_ref(&resumed.link.end);
        }
        self.path
            .as_ref()
            .map_or(&[], |path| &path.points()[self.next..])
    }

    /// Advances by at most `distance` scene units, following turns even when a step spans
    /// several waypoints. This cursor-only variant ignores live link policy. Use
    /// [Self::advance_with_query] for dynamic links. The caller applies the result.
    #[must_use]
    pub fn advance(&mut self, position: Vec3, distance: f32) -> Vec3 {
        self.follow(position, distance, None, None)
    }

    /// Stop at the first unavailable link. Only committed crossings may drain.
    #[must_use]
    pub fn advance_with_query(
        &mut self,
        query: &crate::NavMesh3dQuery,
        position: Vec3,
        distance: f32,
    ) -> Vec3 {
        self.follow(position, distance, None, Some(query))
    }

    /// Ignores live policy. Use [Self::advance_xz_with_query] for dynamic links.
    /// Advances in XZ, leaving the caller's ground height to its physics controller. At a
    /// waypoint, waits for the ground to come within `vertical_tolerance` before moving on.
    #[must_use]
    pub fn advance_xz(&mut self, position: Vec3, distance: f32, vertical_tolerance: f32) -> Vec3 {
        if !vertical_tolerance.is_finite() || vertical_tolerance < 0.0 {
            return position;
        }
        self.follow(position, distance, Some(vertical_tolerance), None)
    }

    /// Ground-controlled advance with live admission checks at each crossing.
    #[must_use]
    pub fn advance_xz_with_query(
        &mut self,
        query: &crate::NavMesh3dQuery,
        position: Vec3,
        distance: f32,
        vertical_tolerance: f32,
    ) -> Vec3 {
        if !vertical_tolerance.is_finite() || vertical_tolerance < 0. {
            return position;
        }
        self.follow(position, distance, Some(vertical_tolerance), Some(query))
    }

    fn follow(
        &mut self,
        position: Vec3,
        distance: f32,
        vertical_tolerance: Option<f32>,
        query: Option<&dyn CrossingSurface>,
    ) -> Vec3 {
        if !position.is_finite() || !distance.is_finite() || distance <= 0.0 {
            return position;
        }
        let mut distance = f64::from(distance);
        let resumed = self.resumed.is_some();
        let mut position = self.precise_position(position);
        loop {
            if self.controller_owns_pose() && query.is_none() {
                break;
            }
            if let Some(query) = query
                && (!self.permits_link_step(query) || self.begin_traversal(query))
            {
                break;
            }
            let Some(target) = self.next_waypoint() else {
                break;
            };
            let waypoint = if vertical_tolerance.is_some() {
                target.with_y(position.y)
            } else {
                target
            };
            let offset = waypoint - position;
            let remaining = offset.length();
            let mut proposed = position + offset.clamp_length_max(distance);
            if self.next > 0
                && self.link_entry().is_none()
                && remaining > 0.
                && let Some(nav) = query
            {
                let Some((mut point, replaced)) = nav.trace(self, position, proposed, target)
                else {
                    break;
                };
                if vertical_tolerance.is_some() {
                    point.y = position.y;
                }
                if point.distance(proposed) > crate::traversal::WAYPOINT_TOLERANCE {
                    position = point;
                    break;
                }
                if replaced {
                    position = point;
                    if remaining >= distance {
                        break;
                    }
                    distance -= remaining;
                    continue;
                }
                proposed = point;
            }
            if distance < remaining {
                if distance > 0. {
                    position = proposed;
                    self.commit_link_motion(position, false);
                }
                break;
            }
            position = waypoint;
            if vertical_tolerance
                .is_some_and(|tolerance| (target.y - position.y).abs() > f64::from(tolerance))
            {
                if remaining > 0. {
                    self.commit_link_motion(position, false);
                }
                break;
            }
            if self.next == 0 {
                self.retreat = None;
            }
            if let Some(span) = &self.resumed
                && !self.finish_crossing(span.end)
            {
                break;
            }
            if let Some(cursor) = self.landing_cursor() {
                self.corridor = cursor;
            }
            if let Some(path) = &mut self.path
                && path.tiled_corridor().is_none()
                && path.active_link(self.next).is_some()
                && let Some((key, _)) = path.corridor.next_link()
                && path.corridor.complete_next_link(key)
            {
                self.current_face = path.corridor.current_surface();
            }
            self.committed_progress = None;
            self.next += 1;
            distance -= remaining;
        }

        let applied = position.as_vec3();
        self.motion_remainder =
            (resumed || self.has_path()).then_some((applied, position - applied.as_dvec3()));
        applied
    }
}

impl NavAgent3d {
    #[must_use]
    pub fn with_speed(mut self, speed: f32) -> Self {
        self.speed = speed;
        self
    }

    #[must_use]
    pub fn with_acceleration(mut self, acceleration: f32) -> Self {
        self.acceleration = acceleration;
        self
    }

    #[must_use]
    pub fn with_turn_speed(mut self, turn_speed: f32) -> Self {
        self.turn_speed = turn_speed;
        self
    }

    #[must_use]
    pub fn with_stopping_distance(mut self, stopping_distance: f32) -> Self {
        self.stopping_distance = stopping_distance;
        self
    }

    #[must_use]
    pub fn with_radius(mut self, radius: f32) -> Self {
        self.radius = radius;
        self
    }

    #[must_use]
    pub fn with_height(mut self, height: f32) -> Self {
        self.height = height;
        self
    }

    #[must_use]
    pub fn with_auto_repath(mut self, auto_repath: bool) -> Self {
        self.auto_repath = auto_repath;
        self
    }

    #[must_use]
    pub fn with_area_mask(mut self, area_mask: NavAreaMask) -> Self {
        self.area_mask = area_mask;
        self
    }

    #[must_use]
    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    #[must_use]
    pub fn with_motion_mode(mut self, mode: MotionMode) -> Self {
        self.motion_mode = mode;
        self
    }

    #[must_use]
    pub fn with_avoidance_priority(mut self, avoidance_priority: u8) -> Self {
        self.avoidance_priority = avoidance_priority;
        self
    }

    #[must_use]
    pub fn with_neighbor_distance(mut self, neighbor_distance: f32) -> Self {
        self.neighbor_distance = neighbor_distance;
        self
    }

    #[must_use]
    pub fn with_time_horizon(mut self, time_horizon: f32) -> Self {
        self.time_horizon = time_horizon;
        self
    }

    #[must_use]
    pub fn with_max_snap_distance(mut self, max_snap_distance: f32) -> Self {
        self.max_snap_distance = max_snap_distance;
        self
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::{NavMesh3dAsset, NavMesh3dQuery};

    #[test]
    fn xz_advance_commits_before_waiting_for_vertical_landing() {
        let mut agent = NavAgent3d::default();
        let link = crate::ActiveOffMeshLink3d {
            id: crate::OffMeshLinkId::allocate().unwrap(),
            start: Vec3::ZERO,
            end: Vec3::new(4., 3., 0.),
            progress: 0.,
            tag: 0,
            area: crate::NavAreaId(0),
        };
        let start = agent.resume_off_mesh_link(link).unwrap();
        let point = agent.advance_xz(start, 5., 0.1);
        assert_eq!(point, Vec3::X * 4.);
        assert_eq!(agent.active_off_mesh_link().unwrap().progress, 16. / 25.);
        assert_eq!(agent.advance_xz(link.end, 1., 0.1), link.end);
        assert!(agent.active_off_mesh_link().is_none());
    }

    #[test]
    fn distant_x_does_not_relax_link_entry_on_other_axes() {
        let start = DVec3::new(16_777_216., 0., 0.);
        assert!(NavAgent3d::within_entry_tolerance(start, DVec3::X * 0.25));
        assert!(!NavAgent3d::within_entry_tolerance(start, DVec3::Z * 0.25));
        assert!(!NavAgent3d::within_entry_tolerance(start, DVec3::Y * 0.25));
    }

    #[test]
    fn obstacle_spawns_with_a_default_transform() {
        let mut world = nara_ecs::World::new();
        let obstacle = world.spawn(NavObstacle3d::default());
        assert_eq!(obstacle.get::<Transform>(), Some(&Transform::default()));
    }

    #[test]
    fn remaining_route_length_survives_a_rebase_that_rounds_local_waypoints() {
        let mesh =
            NavMesh3dAsset::new(vec![Vec3::ZERO, Vec3::X, Vec3::Z], vec![[0, 1, 2]]).unwrap();
        let query = NavMesh3dQuery::new(Arc::new(mesh)).unwrap();
        let goal = Vec3::new(0.75, 0.0, 0.125);
        let route = query.find_path(Vec3::ZERO, goal, 0.0).unwrap();
        let mut agent = NavAgent3d::default();
        agent.follow_path(route);
        let distance = agent.remaining_distance(Vec3::ZERO);
        assert_eq!(distance, goal.length());
        let delta = Vec3::splat(100_000_000.0);
        agent.translate_origin(delta);
        assert_eq!(agent.remaining(), &[delta, delta]);
        assert_eq!(
            agent.remaining_distance(delta).to_bits(),
            distance.to_bits()
        );
    }

    #[test]
    fn extreme_finite_positions_advance_without_overflow_or_skipping_waypoints() {
        let mesh =
            NavMesh3dAsset::new(vec![Vec3::ZERO, Vec3::X, Vec3::Z], vec![[0, 1, 2]]).unwrap();
        let route = NavMesh3dQuery::new(Arc::new(mesh))
            .unwrap()
            .find_path(Vec3::ZERO, Vec3::X, 0.0)
            .unwrap();
        let start = Vec3::X * f32::MAX;
        let step = f32::MAX * 0.5;
        let mut agent = NavAgent3d::default();
        agent.follow_path(route.clone());
        assert_eq!(agent.advance(start, step), Vec3::X * step);
        assert_eq!(agent.advance_xz(start, step, 0.1), Vec3::X * step);
        assert_eq!(agent.remaining(), route.points());
    }
}
