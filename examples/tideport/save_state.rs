use nara::prelude::*;

use crate::{
    DemoResult,
    sim_lod::{self, ResidentRecord},
    simulation::TideportSimulation,
};

#[derive(Clone, Debug, PartialEq, Schema)]
#[schema(crate = "nara_reflect", id = "tideport.Level1Snapshot", version = 1)]
pub struct TideportSnapshot {
    pub sim_seconds: f32,
    pub tide_height: f32,
    pub bridge_target: f32,
    pub lift_progress: f32,
    pub quality_tier: RenderQualityTier,
    pub train_spline_distance: f32,
    pub train_status: u8,
    pub ferry_spline_distance: f32,
    pub ferry_status: u8,
    pub evacuated: u32,
    pub stranded: u32,
    pub lod_focus_bank: u8,
    pub promotions: u32,
    pub demotions: u32,
    pub residents: Vec<ResidentRecord>,
}

pub fn snapshot(simulation: &TideportSimulation) -> TideportSnapshot {
    TideportSnapshot {
        sim_seconds: simulation.sim_seconds,
        tide_height: simulation.tide_height,
        bridge_target: simulation.bridge_target,
        lift_progress: simulation.lift_progress,
        quality_tier: simulation.quality_tier,
        train_spline_distance: simulation.train_distance,
        train_status: simulation.train_status,
        ferry_spline_distance: simulation.ferry_distance,
        ferry_status: simulation.ferry_status,
        evacuated: simulation.evacuated,
        stranded: simulation.stranded,
        lod_focus_bank: simulation.lod_focus_bank,
        promotions: simulation.promotions,
        demotions: simulation.demotions,
        residents: simulation.residents.clone(),
    }
}

pub fn restore(snapshot: TideportSnapshot) -> TideportSimulation {
    let mut simulation = TideportSimulation::default();
    simulation.sim_seconds = snapshot.sim_seconds;
    simulation.tide_height = snapshot.tide_height;
    simulation.bridge_target = snapshot.bridge_target;
    simulation.lift_progress = snapshot.lift_progress;
    simulation.quality_tier = snapshot.quality_tier;
    simulation.train_distance = snapshot.train_spline_distance;
    simulation.train_status = snapshot.train_status;
    simulation.ferry_distance = snapshot.ferry_spline_distance;
    simulation.ferry_status = snapshot.ferry_status;
    simulation.evacuated = snapshot.evacuated;
    simulation.stranded = snapshot.stranded;
    simulation.lod_focus_bank = snapshot.lod_focus_bank;
    simulation.promotions = snapshot.promotions;
    simulation.demotions = snapshot.demotions;
    simulation.bridge_policy = if snapshot.lift_progress > 0.16 {
        crate::simulation::BRIDGE_RAISED
    } else {
        crate::simulation::BRIDGE_LOWERED
    };
    simulation.residents = snapshot.residents;
    simulation
}

pub fn memory_round_trip(snapshot: &TideportSnapshot) -> DemoResult<TideportSnapshot> {
    let store = nara::save::SaveStore::with_backend(nara::save::MemorySaveBackend::default());
    let key = nara::save::SaveSlotKey::new("mid_bridge")?;
    let bytes = nara::save::SaveStore::<nara::save::MemorySaveBackend>::encode_snapshot(snapshot)?;
    nara::tasks::block_on(store.import_typed_async::<TideportSnapshot>(
        &key,
        None,
        nara::save::SaveOperationId(1),
        bytes,
    ))?;
    Ok(store.load("mid_bridge")?)
}

pub fn restore_world(world: &mut World, snapshot: TideportSnapshot) {
    let simulation = restore(snapshot);
    world.insert_resource(simulation.quality_tier);
    *world.resource_mut::<TideportSimulation>() = simulation;
    let focus = world.resource::<TideportSimulation>().lod_focus_bank;
    sim_lod::reconcile_for_focus(world, focus);
    let policy = world.resource::<TideportSimulation>().bridge_policy;
    crate::simulation::apply_bridge_policy(world, policy);
    crate::scene_visuals::sync(world);
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Resource)]
pub struct FileSaveRuntime {
    pub store: nara::save::SaveStore<nara::save::FileSaveBackend>,
}

#[cfg(not(target_arch = "wasm32"))]
pub fn install_file_store(app: &mut App) -> DemoResult {
    app.insert_resource(FileSaveRuntime {
        store: nara::save::SaveStore::for_app("nara-tideport")?,
    })?;
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
pub fn save_file(world: &World) -> DemoResult {
    let value = snapshot(world.resource::<TideportSimulation>());
    world
        .resource::<FileSaveRuntime>()
        .store
        .overwrite("level1", &value)?;
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
pub fn load_file(world: &mut World) -> DemoResult<bool> {
    let value = match world
        .resource::<FileSaveRuntime>()
        .store
        .load::<TideportSnapshot>("level1")
    {
        Ok(value) => value,
        Err(nara::save::SaveError::NotFound(_)) => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    restore_world(world, value);
    Ok(true)
}
