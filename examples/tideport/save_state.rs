use nara::prelude::*;

#[cfg(not(target_arch = "wasm32"))]
use crate::{DemoResult, sim_lod};
use crate::{sim_lod::ResidentRecord, simulation::TideportSimulation};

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
    pub residents: SnapshotRecords<ResidentRecord>,
}

impl SnapshotRecord for ResidentRecord {
    type Id = u32;

    fn snapshot_id(&self) -> Self::Id {
        self.id
    }
}

pub fn snapshot(simulation: &TideportSimulation) -> Result<TideportSnapshot, SaveError> {
    Ok(TideportSnapshot {
        sim_seconds: simulation.sim_seconds,
        tide_height: simulation.tide_height,
        bridge_target: f32::from(u8::from(simulation.bridge.target_closed)),
        lift_progress: simulation.bridge.progress(),
        quality_tier: simulation.quality_tier,
        train_spline_distance: simulation.train.distance,
        train_status: simulation.train_status,
        ferry_spline_distance: simulation.ferry.distance,
        ferry_status: simulation.ferry_status,
        evacuated: simulation.evacuated,
        stranded: simulation.stranded,
        lod_focus_bank: simulation.lod_focus_bank,
        promotions: simulation.promotions,
        demotions: simulation.demotions,
        residents: SnapshotRecords::new(simulation.residents.clone())?,
    })
}

#[cfg(not(target_arch = "wasm32"))]
pub fn restore_world(world: &mut World, snapshot: TideportSnapshot) -> DemoResult {
    if snapshot.residents.len() != sim_lod::RESIDENT_COUNT
        || snapshot
            .residents
            .iter()
            .enumerate()
            .any(|(index, record)| {
                record.id != index as u32
                    || !record.position.is_finite()
                    || !record.destination.is_finite()
            })
    {
        return Err("invalid Tideport resident roster".into());
    }
    let link = world.resource::<TideportSimulation>().bridge.link;
    let mut simulation = TideportSimulation::new(link);
    simulation.sim_seconds = snapshot.sim_seconds;
    simulation.tide_height = snapshot.tide_height;
    simulation.bridge.target_closed = snapshot.bridge_target > 0.5;
    simulation.bridge.set_progress(snapshot.lift_progress);
    simulation.quality_tier = snapshot.quality_tier;
    simulation.train.distance = snapshot.train_spline_distance;
    simulation.train_status = snapshot.train_status;
    simulation.ferry.distance = snapshot.ferry_spline_distance;
    simulation.ferry_status = snapshot.ferry_status;
    simulation.evacuated = snapshot.evacuated;
    simulation.stranded = snapshot.stranded;
    simulation.lod_focus_bank = snapshot.lod_focus_bank;
    simulation.promotions = snapshot.promotions;
    simulation.demotions = snapshot.demotions;
    simulation.residents = snapshot.residents.into_vec();
    world.insert_resource(simulation.quality_tier);
    *world.resource_mut::<TideportSimulation>() = simulation;
    let old = std::mem::take(&mut world.resource_mut::<sim_lod::ResidentEntities>().entities);
    for entity in old.into_iter().flatten() {
        let _ = world.despawn(entity);
    }
    sim_lod::spawn_initial_live_residents(world)?;
    crate::simulation::step_bridge(world, 0.0);
    crate::scene_visuals::sync(world);
    Ok(())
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
    let value = snapshot(world.resource::<TideportSimulation>())?;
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
    restore_world(world, value)?;
    Ok(true)
}
