use nara::prelude::*;

use crate::{
    DemoResult,
    scene_visuals::TransitRoutes,
    sim_lod::{self, ResidentRecord, ResidentState, TIER_LIVE},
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
    app.add_systems(FixedUpdate, tick.in_set(FixedSimSet::GameplayIntent))?
        .add_systems(Update, crate::scene_visuals::update_camera)?;
    Ok(())
}

pub fn tick(world: &mut World) {
    let delta = world
        .get_resource::<FixedTime>()
        .map_or(1.0 / 60.0, FixedTime::delta_seconds)
        * world.resource::<TideportSimulation>().time_scale;
    step(world, delta);
}

pub(crate) fn step(world: &mut World, delta: f32) {
    if delta <= 0.0 {
        return;
    }
    {
        let mut simulation = world.resource_mut::<TideportSimulation>();
        simulation.sim_seconds = (simulation.sim_seconds + delta).min(720.0);
        simulation.tide_height = (simulation.sim_seconds / 720.0).clamp(0.0, 1.0);
        simulation.lod_accumulator += delta;
    }
    step_bridge(world, delta);
    update_transit(world, delta);
    update_residents(world, delta);
    update_abstracted_schedule(world);
    world::update_weather(world, world.resource::<TideportSimulation>().sim_seconds);
    crate::scene_visuals::sync(world);
}

pub fn step_bridge(world: &mut World, delta: f32) {
    let link = world.resource::<TideportSimulation>().bridge.link;
    let active = world
        .resource::<sim_lod::ResidentEntities>()
        .entities
        .iter()
        .flatten()
        .filter_map(|&entity| world.get::<NavAgent3d>(entity)?.active_off_mesh_link())
        .filter(|crossing| crossing.id == link)
        .count();
    world.resource_scope(|world, mut simulation: Mut<TideportSimulation>| {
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
            let clear = grant == CorridorGrant::LaneB;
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
        let bridge = simulation.bridge;
        let entities = world.resource::<sim_lod::ResidentEntities>();
        for (index, record) in simulation.residents.iter_mut().enumerate() {
            let state = ResidentState::from_u8(record.state);
            let crosses_bank = record.destination.x.signum() != record.position.x.signum();
            let allowed = !crosses_bank
                || bridge.policy() == OffMeshLinkPolicy::Open
                || (bridge.policy() == OffMeshLinkPolicy::DrainOnly
                    && entities
                        .entities
                        .get(index)
                        .copied()
                        .flatten()
                        .and_then(|entity| world.get::<NavAgent3d>(entity))
                        .and_then(NavAgent3d::active_off_mesh_link)
                        .is_some_and(|crossing| crossing.id == bridge.link));
            if record.tier == TIER_LIVE && state != ResidentState::Evacuated {
                let before = record.route_progress;
                if allowed {
                    advance_resident(record, delta);
                } else if sim_seconds > 570.0 {
                    record.state = ResidentState::Stranded.as_u8();
                }
                if !crosses_bank && delta > 0. && record.route_progress <= before {
                    local_stalls += 1;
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

fn update_abstracted_schedule(world: &mut World) {
    let mut simulation = world.resource_mut::<TideportSimulation>();
    if simulation.lod_accumulator < 2.0 {
        return;
    }
    simulation.lod_accumulator -= 2.0;
    let open = simulation.bridge.policy() == OffMeshLinkPolicy::Open;
    for record in &mut simulation.residents {
        if record.tier == sim_lod::TIER_ABSTRACTED
            && (open || record.destination.x.signum() == record.position.x.signum())
        {
            advance_resident(record, 2.0);
        }
    }
}

fn advance_resident(record: &mut ResidentRecord, delta: f32) {
    record.route_progress = (record.route_progress + delta / 180.0).min(1.0);
    record.position = record.position.lerp(record.destination, delta / 180.0);
    if record.route_progress >= 1.0 {
        record.state = ResidentState::Evacuated.as_u8();
    }
}

fn sync_live_resident_poses(world: &mut World, records: &[ResidentRecord]) {
    for (index, record) in records.iter().enumerate() {
        let entities = world.resource::<sim_lod::ResidentEntities>();
        let Some(&Some(entity)) = entities.entities.get(index) else {
            continue;
        };
        if record.tier != TIER_LIVE {
            continue;
        }
        if let Some(mut pose) = world.get_mut::<Transform3d>(entity) {
            pose.translation = record.position;
        }
        if let Some(mut agent) = world.get_mut::<NavAgent3d>(entity) {
            agent.set_destination(record.destination);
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
