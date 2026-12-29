use nara::prelude::*;

use crate::{
    DemoResult,
    scene_visuals::TransitRoutes,
    sim_lod::{self, ResidentRecord, ResidentState, TIER_ABSTRACTED, TIER_LIVE},
    world,
};

// The locomotive stops 10 m short of the west trunnion until it has clearance.
pub const TRAIN_HOLD_DISTANCE: f32 = 48.0;
pub const TRAIN_APPROACHING: u8 = 0;
pub const TRAIN_WAITING: u8 = 1;
pub const TRAIN_CROSSING: u8 = 2;
pub const TRAIN_ARRIVED: u8 = 3;
pub const FERRY_WAITING: u8 = 0;
pub const FERRY_SAILING: u8 = 1;
pub const FERRY_ARRIVED: u8 = 2;

pub const BRIDGE_ENTRY_X: f32 = 23.0;
pub const BRIDGE_WALKWAY_Z: f32 = 1.92;
#[cfg(test)]
pub const BRIDGE_WALKWAY_MIN_Z: f32 = 1.55;
#[cfg(test)]
pub const BRIDGE_WALKWAY_MAX_Z: f32 = 2.28;

#[derive(Resource, Clone, Debug)]
pub struct TideportSimulation {
    pub sim_seconds: f32,
    pub tide_height: f32,
    pub bridge: OffMeshLinkController3d,
    pub time_scale: f32,
    pub camera_preset: u8,
    pub quality_tier: RenderQualityTier,
    pub hud_visible: bool,
    pub train: SplineFollower3d,
    pub train_status: u8,
    pub ferry: SplineFollower3d,
    pub ferry_status: u8,
    pub evacuated: u32,
    pub stranded: u32,
    pub promotions: u32,
    pub demotions: u32,
    pub local_bank_stalls: u32,
    pub lod_focus_bank: u8,
    pub lod_accumulator: f32,
    pub residents: Vec<ResidentRecord>,
}

impl TideportSimulation {
    pub fn new(link: OffMeshLinkId) -> Self {
        let mut bridge = OffMeshLinkController3d::new(link);
        bridge.transition_speed = 0.24;
        Self {
            sim_seconds: 0.0,
            tide_height: 0.0,
            bridge,
            time_scale: 1.0,
            camera_preset: 1,
            quality_tier: RenderQualityTier::High,
            hud_visible: true,
            train: SplineFollower3d::new(8.0),
            train_status: TRAIN_APPROACHING,
            ferry: SplineFollower3d::new(4.5),
            ferry_status: FERRY_WAITING,
            evacuated: 0,
            stranded: 0,
            promotions: 0,
            demotions: 0,
            local_bank_stalls: 0,
            lod_focus_bank: 0,
            lod_accumulator: 0.0,
            residents: sim_lod::initial_residents(),
        }
    }

    pub fn grant(&self) -> CorridorGrant {
        // Derive the indication even on the first frame or immediately after restore.
        CorridorInterlock::new(0.16, 0.84)
            .expect("separate transit lanes")
            .update(self.bridge.progress())
    }

    pub fn bridge_label(&self) -> &'static str {
        match self.bridge.progress() {
            progress if progress < 0.02 => "LOWERED",
            progress if progress > 0.98 => "RAISED",
            _ if self.bridge.target_closed => "RAISING",
            _ => "LOWERING",
        }
    }

    pub fn countdown_label(&self) -> String {
        let remaining = (720.0 - self.sim_seconds).max(0.0) as u32;
        format!("{:02}:{:02}", remaining / 60, remaining % 60)
    }

    pub fn active_count(&self) -> usize {
        self.residents.len() - self.evacuated as usize
    }
}

pub fn install(app: &mut App) -> DemoResult {
    app.add_systems(FixedUpdate, tick.in_set(FixedSimSet::Input))?
        .add_systems(
            FixedUpdate,
            crate::ferry::finish
                .in_set(FixedSimSet::TransformCommit)
                .after(tick),
        )?
        .add_systems(Update, crate::scene_visuals::update_camera)?;
    Ok(())
}

pub fn tick(world: &mut World) {
    if let Some(time) = world.get_resource::<FixedTime>() {
        let tick = time.tick();
        world.resource_mut::<NavMesh3dQuery>().begin_tick(tick);
    }
    let delta = world
        .get_resource::<FixedTime>()
        .map_or(1.0 / 60.0, FixedTime::delta_seconds)
        * world.resource::<TideportSimulation>().time_scale;
    crate::ferry::prepare(world);
    step(world, delta);
}

pub(crate) fn step(world: &mut World, delta: f32) {
    if delta <= 0.0 {
        return;
    }
    let seconds = world.resource::<TideportSimulation>().sim_seconds + delta;
    step_gameplay(world, delta, seconds);
    world::update_weather(world, world.resource::<TideportSimulation>().sim_seconds);
    crate::scene_visuals::sync(world);
}

/// A fixed replay can supply its exact tick timestamp and skip presentation.
pub(crate) fn step_gameplay(world: &mut World, delta: f32, seconds: f32) {
    {
        let mut simulation = world.resource_mut::<TideportSimulation>();
        simulation.sim_seconds = seconds.min(720.0);
        simulation.tide_height = (simulation.sim_seconds / 720.0).clamp(0.0, 1.0);
        simulation.lod_accumulator += delta;
    }
    step_bridge(world, delta);
    update_transit(world, delta);
    update_residents(world, delta);
}

pub fn step_bridge(world: &mut World, delta: f32) {
    sim_lod::sync_bridge_crossings(world);
    world.resource_scope(|world, mut simulation: Mut<TideportSimulation>| {
        // Only a closing bridge can be held by committed crossings.
        let active = if simulation.bridge.target_closed {
            simulation
                .residents
                .iter()
                .filter(|record| record.crossing.is_some() || is_on_bridge_span(record))
                .count()
        } else {
            0
        };
        simulation
            .bridge
            .step_and_sync(&mut world.resource_mut::<NavMesh3dQuery>(), delta, active);
    });
}

pub(crate) fn update_transit(world: &mut World, delta: f32) {
    world.resource_scope(|world, mut simulation: Mut<TideportSimulation>| {
        let routes = world.resource::<TransitRoutes>();
        let grant = simulation.grant();
        if (536.0..540.0).contains(&simulation.sim_seconds) {
            let stop = TRAIN_HOLD_DISTANCE.min(routes.train.total_length());
            simulation.train.advance_with_clearance(
                &routes.train,
                delta,
                false,
                stop..=routes.train.total_length(),
            );
        }
        if (540.0..660.0).contains(&simulation.sim_seconds) {
            let clear = grant == CorridorGrant::LaneA;
            let step = simulation.train.advance_with_clearance(
                &routes.train,
                delta,
                clear,
                0.0..=routes.train.total_length(),
            );
            simulation.train_status = if step.arrived {
                TRAIN_ARRIVED
            } else if clear {
                TRAIN_CROSSING
            } else {
                TRAIN_WAITING
            };
        }
        if (500.0..690.0).contains(&simulation.sim_seconds) {
            let clear = grant == CorridorGrant::LaneB && !simulation.ferry.paused;
            let step = simulation.ferry.advance_with_clearance(
                &routes.ferry,
                delta,
                clear,
                0.0..=routes.ferry.total_length(),
            );
            simulation.ferry_status = if step.arrived {
                FERRY_ARRIVED
            } else if clear {
                FERRY_SAILING
            } else {
                FERRY_WAITING
            };
        }
    });
}

pub(crate) fn update_residents(world: &mut World, delta: f32) {
    world.resource_scope(|world, mut simulation: Mut<TideportSimulation>| {
        let mut evacuated = 0_u32;
        let mut stranded = 0_u32;
        let mut local_stalls = 0_u32;
        let sim_seconds = simulation.sim_seconds;
        let policy = simulation.bridge.policy();
        // Settle both tiers before tallying this tick's evacuation totals.
        let abstract_delta = (simulation.lod_accumulator / 2.0).floor() * 2.0;
        simulation.lod_accumulator -= abstract_delta;
        // Evacuated is terminal. Keep the LOD clock and live poses synchronized.
        if simulation.evacuated as usize == simulation.residents.len() {
            sync_live_resident_poses(world, &simulation.residents);
            return;
        }
        for record in &mut simulation.residents {
            let elapsed = if record.tier == TIER_ABSTRACTED {
                abstract_delta
            } else {
                delta
            };
            if elapsed > 0.0 && ResidentState::from_u8(record.state) != ResidentState::Evacuated {
                let before = record.route_progress;
                if !crosses_channel(record.origin, record.destination) {
                    advance_resident(record, elapsed, 1.0);
                    if record.route_progress <= before {
                        local_stalls += 1;
                    }
                } else {
                    let route = CrossBankRoute::for_record(record);
                    let past_bridge = record.route_progress >= route.exit_progress;
                    if past_bridge {
                        advance_resident(record, elapsed, 1.0);
                        if record.route_progress <= before {
                            local_stalls += 1;
                        }
                    } else {
                        let on_span = record.crossing.is_some()
                            || record.route_progress > route.entry_progress;
                        let bridge_open = policy == OffMeshLinkPolicy::Open;
                        if bridge_open {
                            advance_resident(record, elapsed, 1.0);
                            if record.state != ResidentState::Evacuated.as_u8()
                                && (record.state == ResidentState::Stranded.as_u8()
                                    || (record.route_progress > route.queue_progress
                                        && record.route_progress < route.exit_progress))
                            {
                                record.state = ResidentState::CrossingBridge.as_u8();
                            }
                        } else if on_span {
                            // Committed crossers hustle off the span during DrainOnly so nobody
                            // is ever stranded on a lifting bascule leaf.
                            advance_resident(record, elapsed * 2.0, 1.0);
                            if record.route_progress < route.exit_progress
                                && record.state != ResidentState::Evacuated.as_u8()
                            {
                                record.state = ResidentState::CrossingBridge.as_u8();
                            }
                        } else if record.route_progress < route.queue_progress {
                            // Segment 1: walk freely to this bank's dry bridge staging
                            // plaza (|x| = 24.0..28.6, |z| = 1.85..4.87) even while raised.
                            advance_resident(record, elapsed, route.queue_progress);
                        } else if sim_seconds > 570.0 {
                            record.state = ResidentState::Stranded.as_u8();
                        }
                    }
                }
            }
            evacuated += u32::from(record.state == ResidentState::Evacuated.as_u8());
            stranded += u32::from(record.state == ResidentState::Stranded.as_u8());
        }
        simulation.local_bank_stalls = simulation.local_bank_stalls.saturating_add(local_stalls);
        simulation.evacuated = evacuated;
        simulation.stranded = stranded;
        sync_live_resident_poses(world, &simulation.residents);
    });
}

pub fn crosses_channel(origin: Vec3, destination: Vec3) -> bool {
    origin.x != 0.0 && destination.x != 0.0 && origin.x.signum() != destination.x.signum()
}

struct CrossBankRoute {
    waypoints: [Vec3; 5],
    lengths: [f32; 4],
    total: f32,
    queue_progress: f32,
    entry_progress: f32,
    exit_progress: f32,
}

impl CrossBankRoute {
    fn for_record(record: &ResidentRecord) -> Self {
        let start_sign = record.origin.x.signum();
        let slot = (record.id / 7) as usize;
        let col = (slot % 5) as f32;
        let row = ((slot / 5) % 3) as f32;
        let queue_x = start_sign * (24.0 + col * 1.15);
        let queue_z = -start_sign * (1.85 + row * 1.40 + ((slot % 2) as f32) * 0.22);
        let lateral = ((slot % 3) as f32 - 1.0) * 0.14;
        let z_lane = -start_sign * BRIDGE_WALKWAY_Z + lateral;

        let waypoints = [
            record.origin,
            Vec3::new(queue_x, 0.0, queue_z),
            Vec3::new(start_sign * BRIDGE_ENTRY_X, 0.0, z_lane),
            Vec3::new(-start_sign * BRIDGE_ENTRY_X, 0.0, z_lane),
            record.destination,
        ];
        let lengths = [
            waypoints[0].distance(waypoints[1]),
            waypoints[1].distance(waypoints[2]),
            waypoints[2].distance(waypoints[3]),
            waypoints[3].distance(waypoints[4]),
        ];
        let total = (lengths[0] + lengths[1] + lengths[2] + lengths[3]).max(1e-4);
        let queue_progress = lengths[0] / total;
        let entry_progress = (lengths[0] + lengths[1]) / total;
        let exit_progress = (lengths[0] + lengths[1] + lengths[2]) / total;
        Self {
            waypoints,
            lengths,
            total,
            queue_progress,
            entry_progress,
            exit_progress,
        }
    }

    fn sample(&self, progress: f32) -> (Vec3, Vec3) {
        let progress = progress.clamp(0.0, 1.0);
        if progress >= 1.0 {
            let dir = (self.waypoints[4] - self.waypoints[3]).normalize_or_zero();
            return (self.waypoints[4], dir);
        }
        let mut dist = progress * self.total;
        for i in 0..4 {
            let len = self.lengths[i];
            if dist <= len || i == 3 {
                let t = if len > 1e-6 {
                    (dist / len).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                let pos = self.waypoints[i].lerp(self.waypoints[i + 1], t);
                let dir = (self.waypoints[i + 1] - self.waypoints[i]).normalize_or_zero();
                return (pos, dir);
            }
            dist -= len;
        }
        (
            self.waypoints[4],
            (self.waypoints[4] - self.waypoints[3]).normalize_or_zero(),
        )
    }

    fn next_waypoint(&self, progress: f32) -> Vec3 {
        if progress < self.queue_progress {
            self.waypoints[1]
        } else if progress < self.entry_progress {
            self.waypoints[2]
        } else if progress < self.exit_progress {
            self.waypoints[3]
        } else {
            self.waypoints[4]
        }
    }
}

fn is_on_bridge_span(record: &ResidentRecord) -> bool {
    if ResidentState::from_u8(record.state) == ResidentState::Evacuated
        || !crosses_channel(record.origin, record.destination)
    {
        return false;
    }
    let route = CrossBankRoute::for_record(record);
    record.route_progress > route.entry_progress && record.route_progress < route.exit_progress
}

pub fn sample_resident_route(record: &ResidentRecord, progress: f32) -> (Vec3, Vec3) {
    let progress = progress.clamp(0.0, 1.0);
    if !crosses_channel(record.origin, record.destination) {
        let dir = (record.destination - record.origin).normalize_or_zero();
        let pos = if progress >= 1.0 {
            record.destination
        } else {
            record.origin.lerp(record.destination, progress)
        };
        return (pos, dir);
    }
    CrossBankRoute::for_record(record).sample(progress)
}

pub fn resident_heading(record: &ResidentRecord) -> Vec3 {
    if crosses_channel(record.origin, record.destination) {
        let route = CrossBankRoute::for_record(record);
        if (record.route_progress - route.queue_progress).abs() < 1e-4 {
            return Vec3::new(-record.origin.x.signum(), 0.0, 0.0);
        }
        let (_, dir) = route.sample(record.route_progress);
        return if dir.length_squared() > 1e-6 {
            dir
        } else {
            Vec3::new(-record.origin.x.signum(), 0.0, 0.0)
        };
    }
    let dir = (record.destination - record.origin).normalize_or_zero();
    if dir.length_squared() > 1e-6 {
        dir
    } else {
        Vec3::X
    }
}

fn advance_resident(record: &mut ResidentRecord, delta: f32, max_progress: f32) {
    record.route_progress = (record.route_progress + delta / 180.0).min(max_progress.min(1.0));
    let (position, _) = sample_resident_route(record, record.route_progress);
    record.position = position;
    if record.route_progress >= 1.0 {
        record.position = record.destination;
        record.state = ResidentState::Evacuated.as_u8();
    }
}

fn sync_live_resident_poses(world: &mut World, records: &[ResidentRecord]) {
    let slots = world.resource::<sim_lod::ResidentEntities>().entities.len();
    for (index, record) in records.iter().take(slots).enumerate() {
        let entities = world.resource::<sim_lod::ResidentEntities>();
        let Some(&Some(entity)) = entities.entities.get(index) else {
            continue;
        };
        if record.tier != TIER_LIVE || record.crossing.is_some() {
            continue;
        }
        if let Some(mut pose) = world.get_mut::<Transform>(entity) {
            pose.translation = record.position;
        }
        let target = if crosses_channel(record.origin, record.destination) {
            CrossBankRoute::for_record(record).next_waypoint(record.route_progress)
        } else {
            record.destination
        };
        if let Some(mut agent) = world.get_mut::<NavAgent3d>(entity) {
            agent.set_destination(target);
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub fn has_all_residents(simulation: &TideportSimulation) -> bool {
    simulation.residents.len() == sim_lod::RESIDENT_COUNT
        && simulation
            .residents
            .iter()
            .enumerate()
            .all(|(index, resident)| resident.id == index as u32)
}
