use nara::prelude::*;

use crate::{
    DemoResult,
    scene_visuals::TransitRoutes,
    sim_lod::{self, ResidentRecord, ResidentState, RESIDENT_COUNT, TIER_LIVE},
    world::{self, BridgeNavLink},
};

pub const BRIDGE_LOWERED: u8 = 0;
pub const BRIDGE_RAISING: u8 = 1;
pub const BRIDGE_RAISED: u8 = 2;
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
    pub bridge_target: f32,
    pub lift_progress: f32,
    pub time_scale: f32,
    pub camera_preset: u8,
    pub quality_tier: RenderQualityTier,
    pub hud_visible: bool,
    pub train_distance: f32,
    pub train_status: u8,
    pub ferry_distance: f32,
    pub ferry_status: u8,
    pub evacuated: u32,
    pub stranded: u32,
    pub promotions: u32,
    pub demotions: u32,
    pub local_bank_stalls: u32,
    pub lod_focus_bank: u8,
    pub lod_accumulator: f32,
    pub bridge_policy: u8,
    pub residents: Vec<ResidentRecord>,
}

impl Default for TideportSimulation {
    fn default() -> Self {
        Self {
            sim_seconds: 0.0,
            tide_height: 0.0,
            bridge_target: 0.0,
            lift_progress: 0.0,
            time_scale: 1.0,
            camera_preset: 1,
            quality_tier: RenderQualityTier::High,
            hud_visible: true,
            train_distance: 0.0,
            train_status: TRAIN_APPROACHING,
            ferry_distance: 0.0,
            ferry_status: FERRY_WAITING,
            evacuated: 0,
            stranded: 0,
            promotions: 0,
            demotions: 0,
            local_bank_stalls: 0,
            lod_focus_bank: 0,
            lod_accumulator: 0.0,
            bridge_policy: BRIDGE_LOWERED,
            residents: sim_lod::initial_residents(),
        }
    }
}

impl TideportSimulation {
    pub fn bridge_label(&self) -> &'static str {
        match self.lift_progress {
            progress if progress < 0.02 => "LOWERED",
            progress if progress > 0.98 => "RAISED",
            _ => "RAISING",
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
    app.add_systems(
        FixedUpdate,
        tick.in_set(FixedSimSet::GameplayIntent),
    )?
    .add_systems(Update, crate::scene_visuals::update_camera)?;
    Ok(())
}

pub fn tick(world: &mut World) {
    let delta = world
        .get_resource::<FixedTime>()
        .map_or(1.0 / 60.0, FixedTime::delta_seconds)
        * world.resource::<TideportSimulation>().time_scale;
    if delta <= 0.0 {
        return;
    }
    let (bridge_target, previous_policy) = {
        let mut simulation = world.resource_mut::<TideportSimulation>();
        simulation.sim_seconds = (simulation.sim_seconds + delta).min(720.0);
        simulation.tide_height = (simulation.sim_seconds / 720.0).clamp(0.0, 1.0);
        let difference = simulation.bridge_target - simulation.lift_progress;
        let step = delta * 0.24;
        simulation.lift_progress = if difference.abs() <= step {
            simulation.bridge_target
        } else {
            simulation.lift_progress + difference.signum() * step
        };
        let policy = if simulation.lift_progress > 0.16 {
            BRIDGE_RAISED
        } else {
            BRIDGE_LOWERED
        };
        let old_policy = simulation.bridge_policy;
        simulation.bridge_policy = policy;
        simulation.lod_accumulator += delta;
        (simulation.bridge_target, old_policy)
    };
    let new_policy = world.resource::<TideportSimulation>().bridge_policy;
    apply_bridge_policy(world, new_policy);
    if new_policy != previous_policy {
        request_live_repaths(world);
    }
    update_transit(world, delta, bridge_target);
    update_residents(world, delta);
    update_abstracted_schedule(world);
    world::update_weather(world, world.resource::<TideportSimulation>().sim_seconds);
    crate::scene_visuals::sync(world);
}

pub fn apply_bridge_policy(world: &mut World, policy: u8) {
    let link = world.resource::<BridgeNavLink>().0;
    let nav_policy = if policy == BRIDGE_RAISED {
        OffMeshLinkPolicy::Closed
    } else {
        OffMeshLinkPolicy::Open
    };
    world
        .resource_mut::<NavMesh3dQuery>()
        .set_off_mesh_link_policy(link, nav_policy);
}

fn request_live_repaths(world: &mut World) {
    let entities = world.resource::<sim_lod::ResidentEntities>().entities.clone();
    for entity in entities.into_iter().flatten() {
        if let Ok(mut agent) = world.get_mut::<NavAgent3d>(entity) {
            agent.request_repath();
        }
    }
}

pub(crate) fn update_transit(world: &mut World, delta: f32, _bridge_target: f32) {
    let route_lengths = {
        let routes = world.resource::<TransitRoutes>();
        (routes.train.total_length(), routes.ferry.total_length())
    };
    let mut simulation = world.resource_mut::<TideportSimulation>();
    if (540.0..660.0).contains(&simulation.sim_seconds) {
        if simulation.lift_progress > 0.16 {
            simulation.train_status = TRAIN_WAITING;
        } else {
            simulation.train_status = TRAIN_CROSSING;
            simulation.train_distance = (simulation.train_distance + delta * 8.0)
                .min(route_lengths.0);
        }
    } else if simulation.train_distance >= route_lengths.0 {
        simulation.train_status = TRAIN_ARRIVED;
    }
    if (500.0..690.0).contains(&simulation.sim_seconds) {
        if simulation.lift_progress < 0.84 {
            simulation.ferry_status = FERRY_WAITING;
        } else {
            simulation.ferry_status = FERRY_SAILING;
            simulation.ferry_distance = (simulation.ferry_distance + delta * 4.5)
                .min(route_lengths.1);
        }
    } else if simulation.ferry_distance >= route_lengths.1 {
        simulation.ferry_status = FERRY_ARRIVED;
    }
}

pub(crate) fn update_residents(world: &mut World, delta: f32) {
    let (bridge_open, sim_seconds) = {
        let simulation = world.resource::<TideportSimulation>();
        (simulation.lift_progress < 0.16, simulation.sim_seconds)
    };
    let mut evacuated = 0_u32;
    let mut stranded = 0_u32;
    let records = {
        let mut simulation = world.resource_mut::<TideportSimulation>();
        for record in &mut simulation.residents {
            let state = ResidentState::from_u8(record.state);
            let crosses_bank = record.destination[0].signum() != record.position[0].signum();
            let allowed_to_move = !crosses_bank || bridge_open;
            if record.tier == TIER_LIVE && allowed_to_move && state != ResidentState::Evacuated {
                record.route_progress = (record.route_progress + delta / 180.0).min(1.0);
                let start = Vec3::from_array(record.position);
                let goal = Vec3::from_array(record.destination);
                record.position = start.lerp(goal, delta / 180.0).to_array();
                if record.route_progress >= 1.0 {
                    record.state = ResidentState::Evacuated.as_u8();
                }
            } else if record.tier == TIER_LIVE && crosses_bank && !bridge_open && sim_seconds > 570.0 {
                record.state = ResidentState::Stranded.as_u8();
            }
            if ResidentState::from_u8(record.state) == ResidentState::Evacuated {
                evacuated = evacuated.saturating_add(1);
            }
            if ResidentState::from_u8(record.state) == ResidentState::Stranded {
                stranded = stranded.saturating_add(1);
            }
        }
        simulation.evacuated = evacuated;
        simulation.stranded = stranded;
        simulation.residents.clone()
    };
    sync_live_resident_poses(world, &records);
}

fn update_abstracted_schedule(world: &mut World) {
    let due = {
        let mut simulation = world.resource_mut::<TideportSimulation>();
        if simulation.lod_accumulator < 2.0 {
            false
        } else {
            simulation.lod_accumulator -= 2.0;
            true
        }
    };
    if !due {
        return;
    }
    let mut scheduled = {
        let simulation = world.resource::<TideportSimulation>();
        sim_lod::abstracted_residents(simulation)
    };
    for resident in &mut scheduled {
        advance_abstracted(resident, 2.0);
    }
    let mut simulation = world.resource_mut::<TideportSimulation>();
    for resident in scheduled {
        if let Some(record) = simulation
            .residents
            .iter_mut()
            .find(|record| record.id == resident.record.id)
        {
            *record = resident.record;
        }
    }
}

fn advance_abstracted(resident: &mut sim_lod::SimLodResident, delta: f32) {
    resident.next_tick_seconds = 2.0;
    resident.record.route_progress = (resident.record.route_progress + delta / 180.0).min(1.0);
    let start = Vec3::from_array(resident.record.position);
    let goal = Vec3::from_array(resident.record.destination);
    resident.record.position = start.lerp(goal, delta / 180.0).to_array();
    if resident.record.route_progress >= 1.0 {
        resident.record.state = ResidentState::Evacuated.as_u8();
    }
}

fn sync_live_resident_poses(world: &mut World, records: &[ResidentRecord]) {
    let entities = world.resource::<sim_lod::ResidentEntities>().entities.clone();
    let mut active_agents = 0;
    for (index, entity) in entities.into_iter().enumerate() {
        let Some(entity) = entity else {
            continue;
        };
        let Some(record) = records.get(index) else {
            continue;
        };
        if record.tier != TIER_LIVE {
            continue;
        }
        if let Some(mut pose) = world.get_mut::<Transform3d>(entity) {
            pose.translation = Vec3::from_array(record.position);
        }
        if let Some(mut agent) = world.get_mut::<NavAgent3d>(entity) {
            agent.set_destination(Vec3::from_array(record.destination));
            active_agents += 1;
        }
    }
    world.resource_mut::<NavStepMetrics3d>().active_agents = active_agents;
}

pub fn create_mid_bridge_state() -> TideportSimulation {
    let mut simulation = TideportSimulation::default();
    simulation.sim_seconds = 560.0;
    simulation.bridge_target = 1.0;
    simulation.lift_progress = 0.5;
    simulation.train_distance = 17.25;
    simulation.ferry_distance = 8.75;
    simulation.bridge_policy = BRIDGE_RAISED;
    simulation
}

pub fn resident_count(simulation: &TideportSimulation) -> usize {
    simulation.residents.len()
}

pub fn has_all_residents(simulation: &TideportSimulation) -> bool {
    resident_count(simulation) == RESIDENT_COUNT
        && simulation
            .residents
            .iter()
            .enumerate()
            .all(|(index, resident)| resident.id == index as u32)
}
