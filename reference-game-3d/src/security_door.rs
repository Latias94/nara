use std::{f32::consts::FRAC_PI_2, fmt, sync::Arc};

use nara::{
    app::{App, CoreStage, FixedTime, FixedUpdateSet},
    core::{Quat, Vec3},
    ecs::{
        Commands, Component, Entity, Query, Res, ResMut, Resource, Without, World,
        bevy_ecs::message::MessageReader, schedule::IntoScheduleConfigs,
    },
    input::replay::CanonicalDigest,
    nav::{
        ActiveOffMeshLink3d, MotionMode, NavAgent3d, NavMesh3dQuery, NavPathStatus, NavQueryError,
        OffMeshLinkController3d, OffMeshLinkId, OffMeshLinkPolicy,
    },
    physics3d::{
        ExternalForce3d, Joint3d, JointKind3d, PhysicsPose3d, RigidBody3d, Teleport3d, Velocity3d,
    },
    prelude::Name,
    scene::spatial::Transform,
};

use crate::{
    GameResult,
    level_geometry::{GATE_HALF, GATE_HINGE_PIVOT, SECURITY_DOOR_LINK_TAG, VAULT_GEOMETRY},
    simulation::{AdvanceRun, Phase, Run, RunRestarted, simulation_active},
};

/// Near-side staging location for the vault courier drone inside the mid chamber.
pub(crate) const COURIER_STAGING: Vec3 = Vec3::new(-0.95, 0.0, -0.85);
/// Far-side fetch objective inside the north vault chamber behind the security door.
pub(crate) const FAR_OBJECTIVE: Vec3 = Vec3::new(0.0, 0.0, -4.35);

pub(crate) const DOOR_DRAIN_THRESHOLD: f32 = 0.08;
pub(crate) const DOOR_CLOSE_THRESHOLD: f32 = 0.20;
pub(crate) const DOOR_TRANSITION_SPEED: f32 = 1.0;

pub(crate) const COURIER_SPEED: f32 = 1.6;
pub(crate) const COURIER_ACCELERATION: f32 = 12.0;
pub(crate) const COURIER_STOPPING_DISTANCE: f32 = 0.35;
pub(crate) const COURIER_TURN_SPEED: f32 = 8.0;
pub(crate) const COURIER_RADIUS: f32 = 0.24;
pub(crate) const COURIER_HEIGHT: f32 = 0.72;
pub(crate) const COURIER_SNAP_DISTANCE: f32 = 0.5;

#[cfg_attr(any(not(test), target_arch = "wasm32"), allow(dead_code))]
const DIGEST_DOMAIN: &str = "relay-vault.security-door.v1";

/// Controls whether the physical door leaf follows the pilot's hinged joint or deterministic
/// kinematic interlocking driven directly by [`OffMeshLinkController3d`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DoorDriveMode {
    PilotJoint,
    Interlocked,
}

// Keep entity IDs out of snapshots. The hinge binds to the receiving world's post.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct PilotDrive {
    kind: JointKind3d,
    velocity: Velocity3d,
    force: ExternalForce3d,
}

fn apply_gate_drive_mode(world: &mut World, mode: DoorDriveMode, pilot: PilotDrive) {
    let actors = world.resource::<Run>().actors;
    let mut gate = world.entity_mut(actors.gate);
    match mode {
        DoorDriveMode::PilotJoint => {
            // Revolute joints turn about local X. Align it with world Y.
            let axis = Quat::from_rotation_z(FRAC_PI_2);
            let hinge = Joint3d::new(actors.gate_post, actors.gate, pilot.kind).with_frames(
                PhysicsPose3d::new(Vec3::ZERO, axis),
                PhysicsPose3d::new(Vec3::NEG_X * GATE_HALF.x, axis),
            );
            gate.insert((RigidBody3d::Dynamic, hinge, pilot.velocity, pilot.force));
        }
        DoorDriveMode::Interlocked => {
            gate.remove::<(Joint3d, ExternalForce3d, Velocity3d)>()
                .insert(RigidBody3d::KinematicPosition);
        }
    }
}

pub(crate) fn reset_gate_drive(world: &mut World) {
    // The pilot can also play on meshes without a doorway link.
    let mode = world
        .get_resource::<SecurityDoorInterlock>()
        .map_or(DoorDriveMode::PilotJoint, |door| door.drive_mode);
    apply_gate_drive_mode(world, mode, PilotDrive::default());
}

/// High-level mission state for the cross-door vault courier drone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CourierMission {
    FetchFarObjective,
    Delivered,
}

impl CourierMission {
    #[cfg_attr(any(not(test), target_arch = "wasm32"), allow(dead_code))]
    const fn code(self) -> u8 {
        match self {
            Self::FetchFarObjective => 0,
            Self::Delivered => 1,
        }
    }
}

/// Autonomous courier drone operating across the security doorway off-mesh link.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct VaultCourierDrone {
    pub(crate) mission: CourierMission,
}

/// Deterministic fixed-step coordinator linking the security door leaf pose, doorway
/// occupancy count, and [`OffMeshLinkController3d`] admission policy.
#[derive(Resource, Clone, Debug)]
pub(crate) struct SecurityDoorInterlock {
    controller: OffMeshLinkController3d,
    drive_mode: DoorDriveMode,
    gate_entity: Entity,
    courier_entity: Entity,
    occupancy: usize,
}

impl SecurityDoorInterlock {
    #[must_use]
    #[cfg_attr(any(not(test), target_arch = "wasm32"), allow(dead_code))]
    pub(crate) fn link_id(&self) -> OffMeshLinkId {
        self.controller.link
    }

    /// Normalized closure progress from `0.0` (fully open) to `1.0` (fully closed).
    #[must_use]
    #[cfg_attr(any(not(test), target_arch = "wasm32"), allow(dead_code))]
    pub(crate) fn progress(&self) -> f32 {
        self.controller.progress()
    }

    /// Normalized door leaf openness from `0.0` (sealed) to `1.0` (fully open).
    #[must_use]
    #[cfg_attr(any(not(test), target_arch = "wasm32"), allow(dead_code))]
    pub(crate) fn openness(&self) -> f32 {
        (1.0 - self.controller.progress()).clamp(0.0, 1.0)
    }

    /// Deterministic hinge angle in radians (`0.0` closed, `FRAC_PI_2` open).
    #[must_use]
    #[cfg_attr(any(not(test), target_arch = "wasm32"), allow(dead_code))]
    pub(crate) fn hinge_angle(&self) -> f32 {
        self.openness() * FRAC_PI_2
    }

    #[must_use]
    #[cfg_attr(any(not(test), target_arch = "wasm32"), allow(dead_code))]
    pub(crate) fn policy(&self) -> OffMeshLinkPolicy {
        self.controller.policy()
    }

    #[must_use]
    #[cfg_attr(any(not(test), target_arch = "wasm32"), allow(dead_code))]
    pub(crate) fn occupancy(&self) -> usize {
        self.occupancy
    }

    #[must_use]
    #[cfg_attr(any(not(test), target_arch = "wasm32"), allow(dead_code))]
    pub(crate) fn target_closed(&self) -> bool {
        self.controller.target_closed
    }

    #[must_use]
    pub(crate) fn courier_entity(&self) -> Entity {
        self.courier_entity
    }

    #[must_use]
    #[cfg_attr(any(not(test), target_arch = "wasm32"), allow(dead_code))]
    pub(crate) fn gate_entity(&self) -> Entity {
        self.gate_entity
    }

    /// Engages deterministic interlocked control and requests the security door to open.
    #[cfg_attr(any(not(test), target_arch = "wasm32"), allow(dead_code))]
    pub(crate) fn request_open(&mut self) {
        self.drive_mode = DoorDriveMode::Interlocked;
        self.controller.target_closed = false;
    }

    /// Engages deterministic interlocked control and requests the security door to close.
    /// While an agent is committed inside the doorway, `OffMeshLinkController3d` holds
    /// `DrainOnly` clearance until occupancy reaches zero.
    #[cfg_attr(any(not(test), target_arch = "wasm32"), allow(dead_code))]
    pub(crate) fn request_close(&mut self) {
        self.drive_mode = DoorDriveMode::Interlocked;
        self.controller.target_closed = true;
    }
}

/// Computes the deterministic door leaf world transform around [`GATE_HINGE_PIVOT`]
/// for a controller closure progress in `0.0..=1.0`.
#[must_use]
pub(crate) fn door_leaf_pose(progress: f32) -> Transform {
    let openness = (1.0 - progress).clamp(0.0, 1.0);
    let angle = openness * FRAC_PI_2;
    let rotation = Quat::from_rotation_y(angle);
    let translation = GATE_HINGE_PIVOT + rotation * Vec3::new(GATE_HALF.x, 0.0, 0.0);
    Transform {
        translation,
        rotation,
        scale: Vec3::ONE,
    }
}

/// Resolves the query-local [`OffMeshLinkId`] tagged with [`SECURITY_DOOR_LINK_TAG`].
#[must_use]
pub(crate) fn find_door_link_id(nav: &NavMesh3dQuery) -> Option<OffMeshLinkId> {
    let mesh = nav.mesh()?;
    let ids = nav.off_mesh_link_ids();
    if let Some(id) = mesh
        .off_mesh_links()
        .zip(ids.iter().copied())
        .find_map(|(link, id)| (link.tag == SECURITY_DOOR_LINK_TAG).then_some(id))
    {
        return Some(id);
    }
    let spec = VAULT_GEOMETRY.security_door_link;
    if let Some(path) = nav.find_path(spec.start, spec.end, spec.max_snap_distance)
        && let Some(link) = path
            .links()
            .iter()
            .find(|link| link.tag == SECURITY_DOOR_LINK_TAG)
    {
        return Some(link.id);
    }
    (ids.len() == 1 && mesh.off_mesh_links().next().is_none()).then(|| ids[0])
}

/// Builds the canonical autonomous [`NavAgent3d`] configuration for the vault courier drone.
#[must_use]
pub(crate) fn courier_agent(destination: Vec3) -> NavAgent3d {
    NavAgent3d::autonomous(destination)
        .with_speed(COURIER_SPEED)
        .with_acceleration(COURIER_ACCELERATION)
        .with_turn_speed(COURIER_TURN_SPEED)
        .with_stopping_distance(COURIER_STOPPING_DISTANCE)
        .with_radius(COURIER_RADIUS)
        .with_height(COURIER_HEIGHT)
        .with_max_snap_distance(COURIER_SNAP_DISTANCE)
        .with_motion_mode(MotionMode::Transform)
}

/// Installs the interlocked security door controller and cross-door courier drone when
/// the installed [`NavMesh3dQuery`] declares the security doorway off-mesh link.
/// Returns `Ok(false)` on synthetic single-island test meshes without a doorway link.
pub(crate) fn install(app: &mut App) -> GameResult<bool> {
    let installed = {
        let world = app.world_mut()?;
        let Some(link_id) = find_door_link_id(world.resource::<NavMesh3dQuery>()) else {
            return Ok(false);
        };
        let mut controller = OffMeshLinkController3d::new(link_id)
            .with_thresholds(DOOR_DRAIN_THRESHOLD, DOOR_CLOSE_THRESHOLD)
            .ok_or("invalid security door drain/close thresholds")?;
        controller.target_closed = true;
        controller.transition_speed = DOOR_TRANSITION_SPEED;
        controller.hold_while_draining = true;
        controller.set_progress(1.0);
        let staging = {
            let mut nav = world.resource_mut::<NavMesh3dQuery>();
            controller.sync_query(&mut nav);
            nav.project(COURIER_STAGING, COURIER_SNAP_DISTANCE)
                .unwrap_or(COURIER_STAGING)
        };
        let gate_entity = world.resource::<Run>().actors.gate;
        let courier_entity = world
            .spawn((
                Name::new("Vault courier drone"),
                VaultCourierDrone {
                    mission: CourierMission::FetchFarObjective,
                },
                courier_agent(FAR_OBJECTIVE),
                Transform::from_translation(staging),
            ))
            .id();
        world.insert_resource(SecurityDoorInterlock {
            controller,
            drive_mode: DoorDriveMode::PilotJoint,
            gate_entity,
            courier_entity,
            occupancy: 0,
        });
        true
    };
    if installed {
        install_systems(app)?;
    }
    Ok(installed)
}

pub(crate) fn install_systems(app: &mut App) -> GameResult<()> {
    app.add_systems(
        CoreStage::FixedUpdate,
        step_security_door
            .in_set(FixedUpdateSet::Prepare)
            .after(AdvanceRun)
            // Sample this tick's manual patrol crossings before changing the link policy.
            .after(crate::drone::PatrolStep),
    )?
    .add_systems(
        CoreStage::FixedUpdate,
        sync_courier_and_occupancy
            .in_set(FixedUpdateSet::Finalize)
            .before(crate::simulation::ResolveSensors)
            .run_if(simulation_active),
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn step_security_door(
    mut commands: Commands,
    time: Res<FixedTime>,
    run: Res<Run>,
    mut nav: ResMut<NavMesh3dQuery>,
    mut interlock: ResMut<SecurityDoorInterlock>,
    mut restarts: MessageReader<RunRestarted>,
    mut couriers: Query<(&mut VaultCourierDrone, &mut NavAgent3d, &mut Transform)>,
    other_agents: Query<&NavAgent3d, Without<VaultCourierDrone>>,
    mut gates: Query<(&mut Transform, &RigidBody3d), Without<VaultCourierDrone>>,
) {
    if !restarts.is_empty() {
        restarts.clear();
        interlock.controller.target_closed = true;
        interlock.controller.set_progress(1.0);
        interlock.controller.sync_query(&mut nav);
        interlock.occupancy = 0;
        let staging = nav
            .project(COURIER_STAGING, COURIER_SNAP_DISTANCE)
            .unwrap_or(COURIER_STAGING);
        if let Ok((mut courier, mut agent, mut pose)) = couriers.get_mut(interlock.courier_entity) {
            courier.mission = CourierMission::FetchFarObjective;
            *agent = courier_agent(FAR_OBJECTIVE);
            *pose = Transform::from_translation(staging);
        }
        return;
    }
    if !run.simulation_active() {
        return;
    }

    if interlock.drive_mode == DoorDriveMode::PilotJoint {
        interlock.controller.target_closed = !matches!(run.phase, Phase::Escape | Phase::Won);
    }

    let link = interlock.controller.link;
    let active_crossers = couriers
        .iter()
        .map(|(_, agent, _)| agent)
        .chain(other_agents.iter())
        .filter(|agent| {
            agent
                .active_off_mesh_link()
                .is_some_and(|crossing| crossing.id == link)
        })
        .count();

    let dt = time.delta().as_secs_f32();
    interlock
        .controller
        .step_and_sync(&mut nav, dt, active_crossers);
    interlock.occupancy = active_crossers;

    if interlock.drive_mode == DoorDriveMode::Interlocked
        && let Ok((mut gate_pose, body)) = gates.get_mut(interlock.gate_entity)
    {
        if *body != RigidBody3d::KinematicPosition {
            commands.queue(reset_gate_drive);
        }
        *gate_pose = door_leaf_pose(interlock.controller.progress());
    }
}

fn sync_courier_and_occupancy(
    mut interlock: ResMut<SecurityDoorInterlock>,
    mut couriers: Query<(&mut VaultCourierDrone, &NavAgent3d, &Transform)>,
    other_agents: Query<&NavAgent3d, Without<VaultCourierDrone>>,
) {
    let link = interlock.controller.link;
    interlock.occupancy = couriers
        .iter()
        .map(|(_, agent, _)| agent)
        .chain(other_agents.iter())
        .filter(|agent| {
            agent
                .active_off_mesh_link()
                .is_some_and(|crossing| crossing.id == link)
        })
        .count();

    if let Ok((mut courier, agent, pose)) = couriers.get_mut(interlock.courier_entity)
        && courier.mission == CourierMission::FetchFarObjective
        && agent.active_off_mesh_link().is_none()
        && agent.path_status() == NavPathStatus::Arrived
        && pose
            .translation
            .distance(FAR_OBJECTIVE.with_y(pose.translation.y))
            <= 0.25
    {
        courier.mission = CourierMission::Delivered;
    }
}

#[cfg_attr(any(not(test), target_arch = "wasm32"), allow(dead_code))]
type OffMeshCrossingRestore =
    Arc<dyn Fn(&mut NavAgent3d, &NavMesh3dQuery) -> Result<Vec3, NavQueryError> + Send + Sync>;

/// Type-erased wrapper preserving the exact `OffMeshLinkSnapshot<Vec3, DVec3>` returned by
/// `NavAgent3d::off_mesh_link_snapshot()` without requiring a direct `glam` dependency.
#[cfg_attr(any(not(test), target_arch = "wasm32"), allow(dead_code))]
#[derive(Clone)]
struct CapturedCrossing {
    active: ActiveOffMeshLink3d,
    position_xyz: [f64; 3],
    velocity: Vec3,
    after_exit: f64,
    restore: OffMeshCrossingRestore,
}

#[cfg_attr(any(not(test), target_arch = "wasm32"), allow(dead_code))]
impl CapturedCrossing {
    fn capture(agent: &NavAgent3d) -> Option<Self> {
        let snapshot = agent.off_mesh_link_snapshot()?;
        let active = snapshot.link;
        let position_xyz = [
            snapshot.position.x,
            snapshot.position.y,
            snapshot.position.z,
        ];
        let velocity = snapshot.velocity;
        let after_exit = snapshot.after_exit;
        let restore = Arc::new(move |target: &mut NavAgent3d, nav: &NavMesh3dQuery| {
            target.resume_off_mesh_link_snapshot_on_query(nav, snapshot)
        });
        Some(Self {
            active,
            position_xyz,
            velocity,
            after_exit,
            restore,
        })
    }

    fn resume_on(
        &self,
        agent: &mut NavAgent3d,
        nav: &NavMesh3dQuery,
    ) -> Result<Vec3, NavQueryError> {
        (self.restore)(agent, nav)
    }
}

impl fmt::Debug for CapturedCrossing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CapturedCrossing")
            .field("active", &self.active)
            .field("position_xyz", &self.position_xyz)
            .field("velocity", &self.velocity)
            .field("after_exit", &self.after_exit)
            .finish()
    }
}

impl PartialEq for CapturedCrossing {
    fn eq(&self, other: &Self) -> bool {
        self.active == other.active
            && self.position_xyz == other.position_xyz
            && self.velocity == other.velocity
            && self.after_exit == other.after_exit
    }
}

/// Deterministic save/load snapshot of the interlocked security door and crossing courier drone.
#[cfg_attr(any(not(test), target_arch = "wasm32"), allow(dead_code))]
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SecurityDoorSnapshot {
    pub(crate) drive_mode: DoorDriveMode,
    pub(crate) target_closed: bool,
    pub(crate) transition_speed: f32,
    pub(crate) hold_while_draining: bool,
    pub(crate) progress: f32,
    pub(crate) policy: OffMeshLinkPolicy,
    pub(crate) occupancy: usize,
    pub(crate) gate_pose: Transform,
    pilot_drive: PilotDrive,
    pub(crate) courier_mission: CourierMission,
    pub(crate) courier_position: Vec3,
    pub(crate) courier_rotation: Quat,
    pub(crate) courier_destination: Option<Vec3>,
    crossing: Option<CapturedCrossing>,
}

/// Captures the exact interlocked door pose, policy, occupancy, and courier crossing state.
#[cfg_attr(any(not(test), target_arch = "wasm32"), allow(dead_code))]
pub(crate) fn capture_snapshot(world: &World) -> GameResult<SecurityDoorSnapshot> {
    let interlock = world
        .get_resource::<SecurityDoorInterlock>()
        .ok_or("SecurityDoorInterlock is not installed")?;
    let gate_pose = *world
        .get::<Transform>(interlock.gate_entity)
        .ok_or("security gate transform is missing")?;
    let courier = *world
        .get::<VaultCourierDrone>(interlock.courier_entity)
        .ok_or("vault courier drone component is missing")?;
    let courier_pose = *world
        .get::<Transform>(interlock.courier_entity)
        .ok_or("vault courier transform is missing")?;
    let agent = world
        .get::<NavAgent3d>(interlock.courier_entity)
        .ok_or("vault courier NavAgent3d is missing")?;
    Ok(SecurityDoorSnapshot {
        drive_mode: interlock.drive_mode,
        target_closed: interlock.controller.target_closed,
        transition_speed: interlock.controller.transition_speed,
        hold_while_draining: interlock.controller.hold_while_draining,
        progress: interlock.controller.progress(),
        policy: interlock.controller.policy(),
        occupancy: interlock.occupancy,
        gate_pose,
        pilot_drive: PilotDrive {
            kind: world
                .get::<Joint3d>(interlock.gate_entity)
                .map(|joint| joint.kind)
                .unwrap_or_default(),
            velocity: world
                .get::<Velocity3d>(interlock.gate_entity)
                .copied()
                .unwrap_or_default(),
            force: world
                .get::<ExternalForce3d>(interlock.gate_entity)
                .copied()
                .unwrap_or_default(),
        },
        courier_mission: courier.mission,
        courier_position: courier_pose.translation,
        courier_rotation: courier_pose.rotation,
        courier_destination: agent.destination(),
        crossing: CapturedCrossing::capture(agent),
    })
}

/// Restores a previously captured [`SecurityDoorSnapshot`] into a fresh world, rebinding the
/// doorway off-mesh link and any committed mid-crossing traversal to the new query's link IDs.
#[cfg_attr(any(not(test), target_arch = "wasm32"), allow(dead_code))]
pub(crate) fn restore_snapshot(
    world: &mut World,
    snapshot: &SecurityDoorSnapshot,
) -> GameResult<()> {
    let (link_id, gate_entity, courier_entity) = {
        let interlock = world
            .get_resource::<SecurityDoorInterlock>()
            .ok_or("SecurityDoorInterlock is not installed")?;
        let link_id = find_door_link_id(world.resource::<NavMesh3dQuery>())
            .ok_or("restored navmesh is missing the security doorway off-mesh link")?;
        (link_id, interlock.gate_entity, interlock.courier_entity)
    };

    let mut controller = OffMeshLinkController3d::new(link_id)
        .with_thresholds(DOOR_DRAIN_THRESHOLD, DOOR_CLOSE_THRESHOLD)
        .ok_or("invalid security door drain/close thresholds")?;
    controller.target_closed = snapshot.target_closed;
    controller.transition_speed = snapshot.transition_speed;
    controller.hold_while_draining = snapshot.hold_while_draining;
    controller.set_progress(snapshot.progress);
    // Preserve DrainOnly policy when saved right after close was requested before drain_threshold.
    if snapshot.policy == OffMeshLinkPolicy::DrainOnly
        && controller.policy() == OffMeshLinkPolicy::Open
        && snapshot.target_closed
    {
        let _ = controller.step(0.0, 1);
    }

    {
        let mut nav = world.resource_mut::<NavMesh3dQuery>();
        controller.sync_query(&mut nav);
    }

    let mut agent = match snapshot.courier_destination {
        Some(destination) => courier_agent(destination),
        None => {
            let mut idle = courier_agent(FAR_OBJECTIVE);
            idle.stop();
            idle
        }
    };
    let restored_position = if let Some(crossing) = &snapshot.crossing {
        let nav = world.resource::<NavMesh3dQuery>();
        crossing.resume_on(&mut agent, nav)?
    } else {
        snapshot.courier_position
    };

    apply_gate_drive_mode(world, snapshot.drive_mode, snapshot.pilot_drive);
    world
        .entity_mut(gate_entity)
        .insert((snapshot.gate_pose, Teleport3d));
    world.entity_mut(courier_entity).insert((
        VaultCourierDrone {
            mission: snapshot.courier_mission,
        },
        agent,
        Transform {
            translation: restored_position,
            rotation: snapshot.courier_rotation,
            scale: Vec3::ONE,
        },
    ));

    let mut interlock = world.resource_mut::<SecurityDoorInterlock>();
    interlock.controller = controller;
    interlock.drive_mode = snapshot.drive_mode;
    interlock.occupancy = snapshot.occupancy;
    Ok(())
}

/// Computes a canonical BLAKE3 digest over the security door state, physical gate pose,
/// occupancy count, and courier position/velocity/crossing state (excluding query-local IDs).
#[cfg_attr(any(not(test), target_arch = "wasm32"), allow(dead_code))]
pub(crate) fn step_digest(world: &World) -> GameResult<[u8; 32]> {
    let interlock = world
        .get_resource::<SecurityDoorInterlock>()
        .ok_or("SecurityDoorInterlock is not installed")?;
    let gate_pose = *world
        .get::<Transform>(interlock.gate_entity)
        .ok_or("security gate transform is missing")?;
    let courier = *world
        .get::<VaultCourierDrone>(interlock.courier_entity)
        .ok_or("vault courier drone component is missing")?;
    let courier_pose = *world
        .get::<Transform>(interlock.courier_entity)
        .ok_or("vault courier transform is missing")?;
    let agent = world
        .get::<NavAgent3d>(interlock.courier_entity)
        .ok_or("vault courier NavAgent3d is missing")?;

    let mut digest = CanonicalDigest::new(DIGEST_DOMAIN);
    digest.push_bool(interlock.drive_mode == DoorDriveMode::Interlocked);
    digest.push_bool(interlock.controller.target_closed);
    digest.push_f32(interlock.progress())?;
    digest.push_f32(interlock.openness())?;
    digest.push_f32(interlock.hinge_angle())?;
    digest.push_u8(policy_code(interlock.policy()));
    digest.push_u64(interlock.occupancy() as u64);
    digest.push_vec3(gate_pose.translation)?;
    digest.push_quat(gate_pose.rotation)?;
    digest.push_u8(courier.mission.code());
    digest.push_vec3(courier_pose.translation)?;
    digest.push_quat(courier_pose.rotation)?;
    digest.push_vec3(agent.velocity())?;
    match agent.destination() {
        Some(destination) => {
            digest.push_bool(true);
            digest.push_vec3(destination)?;
        }
        None => digest.push_bool(false),
    }
    match agent.active_off_mesh_link() {
        Some(active) => {
            digest.push_bool(true);
            digest.push_vec3(active.start)?;
            digest.push_vec3(active.end)?;
            digest.push_f32(active.progress)?;
            digest.push_u32(active.tag);
            digest.push_u8(active.area.0);
        }
        None => digest.push_bool(false),
    }
    Ok(digest.finish())
}

#[cfg_attr(any(not(test), target_arch = "wasm32"), allow(dead_code))]
const fn policy_code(policy: OffMeshLinkPolicy) -> u8 {
    match policy {
        OffMeshLinkPolicy::Open => 0,
        OffMeshLinkPolicy::DrainOnly => 1,
        OffMeshLinkPolicy::Closed => 2,
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use nara::{
        nav::NavMesh3dAsset,
        physics3d::{Collider3d, PhysicsQueryFilter3d, PhysicsWorld3d},
    };

    use super::*;
    use crate::{level_geometry::GATE_CENTER, simulation};

    fn split_chamber_nav_query() -> GameResult<NavMesh3dQuery> {
        // Two strictly disconnected walkable islands separated across `z = -2.20`,
        // joined only by the canonical security doorway off-mesh link.
        let vertices = vec![
            // Mid chamber: x in [-3.1, 3.1], z in [-1.8, 1.7]
            Vec3::new(-3.1, 0.04, -1.8),
            Vec3::new(3.1, 0.04, -1.8),
            Vec3::new(3.1, 0.04, 1.7),
            Vec3::new(-3.1, 0.04, 1.7),
            // Far chamber: x in [-3.1, 3.1], z in [-6.0, -2.6]
            Vec3::new(-3.1, 0.04, -6.0),
            Vec3::new(3.1, 0.04, -6.0),
            Vec3::new(3.1, 0.04, -2.6),
            Vec3::new(-3.1, 0.04, -2.6),
        ];
        let triangles = vec![[0, 3, 2], [0, 2, 1], [4, 7, 6], [4, 6, 5]];
        let asset = NavMesh3dAsset::new(vertices, triangles)?;
        let mut query = NavMesh3dQuery::new(Arc::new(asset))?;
        let link = VAULT_GEOMETRY.security_door_link;
        query.add_off_mesh_link(link.to_off_mesh_link(), link.max_snap_distance)?;
        Ok(query)
    }

    fn doorway_app() -> GameResult<App> {
        let mut app = simulation::headless_app(&crate::test_support::cooked_room()?)?;
        let query = split_chamber_nav_query()?;
        app.insert_resource(query)?;
        assert!(install(&mut app)?);
        Ok(app)
    }

    fn step(app: &mut App, ticks: usize) -> GameResult<()> {
        for _ in 0..ticks {
            app.step_fixed(FixedTime::DEFAULT_TIMESTEP)?;
        }
        Ok(())
    }

    fn cast_doorway_centerline_ray(app: &App) -> GameResult<Option<Entity>> {
        let world = app.world();
        let hit = world.resource::<PhysicsWorld3d>().cast_ray(
            Vec3::new(0.0, 0.85, -1.20),
            Vec3::NEG_Z,
            2.0,
            PhysicsQueryFilter3d {
                exclude: Some(world.resource::<Run>().actors.player),
                ..Default::default()
            },
        )?;
        Ok(hit.map(|hit| hit.entity))
    }

    fn advance_until_mid_crossing(app: &mut App) -> GameResult<()> {
        app.world_mut()?
            .resource_mut::<SecurityDoorInterlock>()
            .request_open();
        for _ in 0..240 {
            step(app, 1)?;
            let world = app.world();
            let interlock = world.resource::<SecurityDoorInterlock>();
            let agent = world.get::<NavAgent3d>(interlock.courier_entity()).unwrap();
            if let Some(active) = agent.active_off_mesh_link()
                && active.progress >= 0.25
                && active.progress <= 0.70
            {
                return Ok(());
            }
        }
        Err("vault courier never entered the mid-crossing window".into())
    }

    #[test]
    fn pause_and_win_freeze_crossing_and_pending_delivery() -> GameResult<()> {
        let mut app = doorway_app()?;
        advance_until_mid_crossing(&mut app)?;
        let entity = app
            .world()
            .resource::<SecurityDoorInterlock>()
            .courier_entity();
        let frozen = capture_snapshot(app.world())?;
        assert_eq!(frozen.courier_mission, CourierMission::FetchFarObjective);
        assert!(frozen.crossing.is_some());
        for (paused, phase) in [(true, Phase::FindCell), (false, Phase::Won)] {
            let mut run = app.world_mut()?.resource_mut::<Run>();
            run.paused = paused;
            run.phase = phase;
            step(&mut app, 180)?;
            assert_eq!(capture_snapshot(app.world())?, frozen);
        }
        app.world_mut()?.resource_mut::<Run>().phase = Phase::FindCell;
        step(&mut app, 180)?;
        let mission = |app: &App| {
            app.world()
                .get::<VaultCourierDrone>(entity)
                .unwrap()
                .mission
        };
        assert_eq!(mission(&app), CourierMission::Delivered);

        // An arrived agent isolates the finalizer from the navigation run condition.
        let world = app.world_mut()?;
        world.get_mut::<VaultCourierDrone>(entity).unwrap().mission =
            CourierMission::FetchFarObjective;
        world.resource_mut::<Run>().paused = true;
        step(&mut app, 2)?;
        assert_eq!(mission(&app), CourierMission::FetchFarObjective);
        app.world_mut()?.resource_mut::<Run>().paused = false;
        step(&mut app, 1)?;
        assert_eq!(mission(&app), CourierMission::Delivered);
        Ok(())
    }

    #[test]
    fn interlocked_restart_and_pilot_restore_reconcile_gate_components() -> GameResult<()> {
        use nara::input::{ButtonTransitionPhase::Pressed, KeyCode};
        let mut app = doorway_app()?;
        step(&mut app, 2)?;
        let gate = app.world().resource::<Run>().actors.gate;
        let hinge = *app.world().get::<Joint3d>(gate).unwrap();
        let pilot = capture_snapshot(app.world())?;
        app.world_mut()?
            .resource_mut::<SecurityDoorInterlock>()
            .request_open();
        step(&mut app, 8)?;
        let assert_interlocked = |world: &World| {
            assert_eq!(
                world.get::<RigidBody3d>(gate),
                Some(&RigidBody3d::KinematicPosition)
            );
            assert!(world.get::<Joint3d>(gate).is_none());
            assert!(world.get::<Velocity3d>(gate).is_none());
            assert!(world.get::<ExternalForce3d>(gate).is_none());
            assert!(!world.resource::<PhysicsWorld3d>().contains_joint(gate));
        };
        assert_interlocked(app.world());
        app.world_mut()?
            .write_message(simulation::key_edge(KeyCode::KeyR, Pressed))
            .unwrap();
        step(&mut app, 1)?;
        assert_interlocked(app.world());
        assert_eq!(
            app.world().resource::<SecurityDoorInterlock>().progress(),
            1.0
        );
        restore_snapshot(app.world_mut()?, &pilot)?;
        let world = app.world();
        assert_eq!(world.get::<RigidBody3d>(gate), Some(&RigidBody3d::Dynamic));
        assert_eq!(world.get::<Joint3d>(gate), Some(&hinge));
        assert_eq!(
            world.get::<Velocity3d>(gate),
            Some(&pilot.pilot_drive.velocity)
        );
        assert_eq!(
            world.get::<ExternalForce3d>(gate),
            Some(&pilot.pilot_drive.force)
        );
        step(&mut app, 1)?;
        assert!(
            app.world()
                .resource::<PhysicsWorld3d>()
                .contains_joint(gate)
        );
        Ok(())
    }

    #[test]
    fn canonical_level_geometry_matches_vault_nav_recipe_and_runtime_physics_with_zero_drift()
    -> GameResult<()> {
        let generated = VAULT_GEOMETRY.to_nav_recipe_ron(&["vault-lighting.scene.ron"]);
        let committed = include_str!("../assets/vault.nav3d.ron").replace("\r\n", "\n");
        assert_eq!(
            generated, committed,
            "vault.nav3d.ron drifted from level_geometry::VAULT_GEOMETRY"
        );
        let moved = VAULT_GEOMETRY.with_moved_wall(
            4,
            Vec3::new(
                -1.80,
                VAULT_GEOMETRY.walls[4].center.y,
                VAULT_GEOMETRY.walls[4].center.z,
            ),
        );
        assert_ne!(
            moved.to_nav_recipe_ron(&["vault-lighting.scene.ron"]),
            generated
        );

        let mut app = doorway_app()?;
        step(&mut app, 2)?;
        let physics = app.world().resource::<PhysicsWorld3d>();
        let solids: Vec<_> = physics.static_geometry().collect();

        // Floor TriMesh at canonical floor center.
        assert!(solids.iter().any(|item| {
            matches!(item.shape, Collider3d::TriMesh { .. })
                && item.pose.translation == VAULT_GEOMETRY.floor.center
        }));
        // Ridge ConvexHull at canonical ridge center.
        assert!(solids.iter().any(|item| {
            matches!(item.shape, Collider3d::ConvexHull { .. })
                && item.pose.translation == VAULT_GEOMETRY.ridge.center
        }));
        // All 6 static walls present with exact center and half_extents.
        for wall in VAULT_GEOMETRY.walls {
            assert!(
                solids.iter().any(|item| {
                    item.pose.translation == wall.center
                        && item.shape
                            == &Collider3d::Cuboid {
                                half_extents: wall.half_extents,
                            }
                }),
                "missing static physics wall '{}' at {:?}",
                wall.name,
                wall.center
            );
        }
        Ok(())
    }

    #[test]
    fn closed_door_blocks_route_and_raycast_then_opening_replans_to_far_objective() -> GameResult<()>
    {
        let mut app = doorway_app()?;
        step(&mut app, 10)?;

        let gate = app
            .world()
            .resource::<SecurityDoorInterlock>()
            .gate_entity();
        {
            let world = app.world();
            let interlock = world.resource::<SecurityDoorInterlock>();
            assert!(interlock.target_closed());
            assert_eq!(interlock.policy(), OffMeshLinkPolicy::Closed);
            assert_eq!(interlock.openness(), 0.0);
            assert_eq!(interlock.occupancy(), 0);
            let nav = world.resource::<NavMesh3dQuery>();
            assert!(
                nav.find_path(COURIER_STAGING, FAR_OBJECTIVE, COURIER_SNAP_DISTANCE)
                    .is_none(),
                "closed security door must refuse cross-door routes"
            );
            let courier_pose = world.get::<Transform>(interlock.courier_entity()).unwrap();
            assert!(
                courier_pose.translation.z > GATE_CENTER.z,
                "courier must remain on the near side while closed: {:?}",
                courier_pose.translation
            );
        }
        assert_eq!(cast_doorway_centerline_ray(&app)?, Some(gate));

        app.world_mut()?
            .resource_mut::<SecurityDoorInterlock>()
            .request_open();
        let mut delivered = false;
        for _ in 0..360 {
            step(&mut app, 1)?;
            let world = app.world();
            let interlock = world.resource::<SecurityDoorInterlock>();
            let courier = world
                .get::<VaultCourierDrone>(interlock.courier_entity())
                .unwrap();
            if courier.mission == CourierMission::Delivered {
                delivered = true;
                break;
            }
        }
        assert!(
            delivered,
            "courier did not cross open door to far objective"
        );
        assert!(
            !app.world()
                .resource::<SecurityDoorInterlock>()
                .target_closed()
        );
        assert_eq!(
            app.world().resource::<SecurityDoorInterlock>().policy(),
            OffMeshLinkPolicy::Open
        );
        assert_eq!(cast_doorway_centerline_ray(&app)?, None);
        let courier_pose = app
            .world()
            .get::<Transform>(
                app.world()
                    .resource::<SecurityDoorInterlock>()
                    .courier_entity(),
            )
            .unwrap();
        assert!(
            courier_pose
                .translation
                .distance(FAR_OBJECTIVE.with_y(courier_pose.translation.y))
                < 0.25,
            "unexpected courier landing pose: {:?}",
            courier_pose.translation
        );
        Ok(())
    }

    #[test]
    fn closing_on_patrol_entry_drains_in_the_same_tick() -> GameResult<()> {
        let mut app = doorway_app()?;
        let world = app.world_mut()?;
        let controller = {
            let mut door = world.resource_mut::<SecurityDoorInterlock>();
            door.controller.set_progress(0.0);
            door.request_close();
            door.controller
        };
        let spec = VAULT_GEOMETRY.security_door_link;
        let mut nav = world.resource_mut::<NavMesh3dQuery>();
        controller.sync_query(&mut nav);
        let route = nav
            .find_path(spec.start, spec.end, spec.max_snap_distance)
            .ok_or("missing doorway patrol route")?;
        let patrol = crate::drone::install_test_patrol(&mut app, route)?;
        step(&mut app, 1)?;

        let world = app.world();
        let door = world.resource::<SecurityDoorInterlock>();
        let crossing = world
            .get::<NavAgent3d>(patrol)
            .unwrap()
            .active_off_mesh_link()
            .ok_or("patrol did not enter the link")?;
        assert_eq!(crossing.id, door.link_id());
        assert_eq!(door.occupancy(), 1);
        // Closure alone cannot reach the drain threshold in one tick.
        assert!(door.progress() < DOOR_DRAIN_THRESHOLD);
        assert_eq!(door.policy(), OffMeshLinkPolicy::DrainOnly);
        Ok(())
    }

    #[test]
    fn closing_mid_crossing_drains_without_trapping_and_re_seals_after_exit() -> GameResult<()> {
        let mut app = doorway_app()?;
        advance_until_mid_crossing(&mut app)?;

        let gate = app
            .world()
            .resource::<SecurityDoorInterlock>()
            .gate_entity();
        app.world_mut()?
            .resource_mut::<SecurityDoorInterlock>()
            .request_close();

        // Step while occupied: must immediately enter DrainOnly, refuse new cross-door queries,
        // hold door leaf clearance (progress <= DOOR_DRAIN_THRESHOLD), and keep centerline clear.
        let mut observed_drain_hold = false;
        let mut observed_closed = false;
        for _ in 0..240 {
            step(&mut app, 1)?;
            let world = app.world();
            let interlock = world.resource::<SecurityDoorInterlock>();
            if interlock.occupancy() > 0 {
                assert_eq!(interlock.policy(), OffMeshLinkPolicy::DrainOnly);
                assert!(
                    interlock.progress() <= DOOR_DRAIN_THRESHOLD + 1e-6,
                    "door closed past drain clearance while occupied: {}",
                    interlock.progress()
                );
                assert!(
                    world
                        .resource::<NavMesh3dQuery>()
                        .find_path(COURIER_STAGING, FAR_OBJECTIVE, COURIER_SNAP_DISTANCE)
                        .is_none(),
                    "DrainOnly door must refuse new cross-door routes"
                );
                assert_eq!(
                    cast_doorway_centerline_ray(&app)?,
                    None,
                    "door leaf must stay clear of doorway centerline while draining"
                );
                observed_drain_hold = true;
            } else if interlock.policy() == OffMeshLinkPolicy::Closed
                && interlock.progress() >= 1.0 - 1e-6
            {
                observed_closed = true;
                break;
            }
        }
        assert!(
            observed_drain_hold,
            "never observed DrainOnly hold while occupied"
        );
        assert!(
            observed_closed,
            "door never closed after occupancy reached zero"
        );
        assert_eq!(cast_doorway_centerline_ray(&app)?, Some(gate));

        // Finish walking to the far objective even after the door sealed behind the courier.
        for _ in 0..180 {
            step(&mut app, 1)?;
            let world = app.world();
            let courier = world
                .get::<VaultCourierDrone>(
                    world.resource::<SecurityDoorInterlock>().courier_entity(),
                )
                .unwrap();
            if courier.mission == CourierMission::Delivered {
                break;
            }
        }
        let courier = app
            .world()
            .get::<VaultCourierDrone>(
                app.world()
                    .resource::<SecurityDoorInterlock>()
                    .courier_entity(),
            )
            .unwrap();
        assert_eq!(courier.mission, CourierMission::Delivered);
        Ok(())
    }

    #[test]
    fn mid_crossing_snapshot_restore_replays_bit_identical_door_occupancy_route_and_digest()
    -> GameResult<()> {
        let mut live = doorway_app()?;
        advance_until_mid_crossing(&mut live)?;

        // Request close mid-crossing and advance 3 ticks so the door is actively mid-transition
        // (DrainOnly, 0 < progress <= DOOR_DRAIN_THRESHOLD) while the courier is mid-doorway.
        live.world_mut()?
            .resource_mut::<SecurityDoorInterlock>()
            .request_close();
        step(&mut live, 3)?;

        let snapshot = capture_snapshot(live.world())?;
        assert_eq!(snapshot.policy, OffMeshLinkPolicy::DrainOnly);
        assert_eq!(snapshot.occupancy, 1);
        assert!(
            snapshot.progress > 0.0 && snapshot.progress <= DOOR_DRAIN_THRESHOLD + 1e-6,
            "expected mid-transition door progress, got {}",
            snapshot.progress
        );
        assert!(snapshot.crossing.is_some());

        let mut restored = doorway_app()?;
        assert_ne!(
            live.world().resource::<SecurityDoorInterlock>().link_id(),
            restored
                .world()
                .resource::<SecurityDoorInterlock>()
                .link_id(),
            "fresh world must allocate a distinct query-local OffMeshLinkId"
        );
        restore_snapshot(restored.world_mut()?, &snapshot)?;
        assert_eq!(step_digest(live.world())?, step_digest(restored.world())?);

        let mut landed_tick = None;
        for tick in 1..=200 {
            step(&mut live, 1)?;
            step(&mut restored, 1)?;

            assert_eq!(
                step_digest(live.world())?,
                step_digest(restored.world())?,
                "digest diverged at post-restore tick {tick}"
            );

            let live_world = live.world();
            let restored_world = restored.world();
            let live_door = live_world.resource::<SecurityDoorInterlock>();
            let restored_door = restored_world.resource::<SecurityDoorInterlock>();
            assert_eq!(live_door.progress(), restored_door.progress());
            assert_eq!(live_door.hinge_angle(), restored_door.hinge_angle());
            assert_eq!(live_door.policy(), restored_door.policy());
            assert_eq!(live_door.occupancy(), restored_door.occupancy());

            let live_gate = live_world
                .resource::<PhysicsWorld3d>()
                .body_pose(live_door.gate_entity());
            let restored_gate = restored_world
                .resource::<PhysicsWorld3d>()
                .body_pose(restored_door.gate_entity());
            assert_eq!(live_gate, restored_gate);

            let live_agent = live_world
                .get::<NavAgent3d>(live_door.courier_entity())
                .unwrap();
            let restored_agent = restored_world
                .get::<NavAgent3d>(restored_door.courier_entity())
                .unwrap();
            let live_pos = live_world
                .get::<Transform>(live_door.courier_entity())
                .unwrap();
            let restored_pos = restored_world
                .get::<Transform>(restored_door.courier_entity())
                .unwrap();
            assert_eq!(live_pos, restored_pos);

            if landed_tick.is_none() && live_agent.active_off_mesh_link().is_none() {
                landed_tick = Some(tick);
            }
            if landed_tick.is_some_and(|landing| tick > landing) {
                assert_eq!(live_agent.remaining(), restored_agent.remaining());
                assert_eq!(
                    live_agent.remaining_distance(live_pos.translation),
                    restored_agent.remaining_distance(restored_pos.translation)
                );
            }
        }

        assert!(landed_tick.is_some(), "courier never completed crossing");
        assert_eq!(
            restored
                .world()
                .resource::<SecurityDoorInterlock>()
                .policy(),
            OffMeshLinkPolicy::Closed
        );
        assert_eq!(
            restored
                .world()
                .get::<VaultCourierDrone>(
                    restored
                        .world()
                        .resource::<SecurityDoorInterlock>()
                        .courier_entity()
                )
                .unwrap()
                .mission,
            CourierMission::Delivered
        );
        Ok(())
    }
}
