use nara::prelude::*;

#[cfg(not(target_arch = "wasm32"))]
use crate::DemoResult;
#[cfg(not(target_arch = "wasm32"))]
use crate::sim_lod;
use crate::{sim_lod::ResidentRecord, simulation::TideportSimulation};

const SLOT: &str = "level1";

#[derive(Clone, Debug, PartialEq, Schema)]
#[schema(crate = "nara_reflect", id = "tideport.Level1Snapshot", version = 1)]
pub struct TideportSnapshot {
    pub sim_seconds: f32,
    pub time_scale: f32,
    pub camera_preset: u8,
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
    pub lod_accumulator: f32,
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

pub fn load_level<B: SaveBackend>(
    store: &SaveStore<B>,
) -> Result<Option<TideportSnapshot>, SaveError> {
    #[cfg(any(unix, windows))]
    match store.load::<TideportSnapshot>(SLOT) {
        Ok(snapshot) => Ok(Some(snapshot)),
        Err(SaveError::NotFound(_)) => Ok(None),
        Err(error) => Err(error),
    }
    #[cfg(not(any(unix, windows)))]
    {
        let key = SaveSlotKey::new(SLOT)?;
        let loaded = nara::tasks::block_on(store.load_async::<TideportSnapshot>(&key))?;
        Ok(loaded.value)
    }
}

/// Capture a synchronized simulation, e.g. immediately after stepping the bridge.
pub fn snapshot(simulation: &TideportSimulation) -> Result<TideportSnapshot, SaveError> {
    Ok(TideportSnapshot {
        sim_seconds: simulation.sim_seconds,
        time_scale: simulation.time_scale,
        camera_preset: simulation.camera_preset,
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
        lod_accumulator: simulation.lod_accumulator,
        promotions: simulation.promotions,
        demotions: simulation.demotions,
        residents: SnapshotRecords::new(simulation.residents.clone())?,
    })
}

#[cfg(not(target_arch = "wasm32"))]
pub fn snapshot_world(world: &mut World) -> Result<TideportSnapshot, SaveError> {
    // Navigation may have committed a crossing since the last gameplay tick.
    sim_lod::sync_bridge_crossings(world);
    snapshot(world.resource::<TideportSimulation>())
}

#[cfg(not(target_arch = "wasm32"))]
pub fn restore_world(world: &mut World, snapshot: TideportSnapshot) -> DemoResult {
    if !snapshot.lod_accumulator.is_finite()
        || snapshot.lod_accumulator < 0.0
        || !snapshot.time_scale.is_finite()
        || snapshot.time_scale <= 0.0
    {
        return Err("invalid Tideport simulation clock".into());
    }
    let mut residents = snapshot.residents.into_vec();
    if residents.len() != sim_lod::RESIDENT_COUNT {
        return Err("invalid Tideport resident roster".into());
    }
    let link = world.resource::<TideportSimulation>().bridge.link;
    for (index, record) in residents.iter_mut().enumerate() {
        if record.id != index as u32
            || !record.origin.is_finite()
            || !record.position.is_finite()
            || !record.destination.is_finite()
            || !(0.0..=1.0).contains(&record.route_progress)
        {
            return Err("invalid Tideport resident record".into());
        }
        // Preflight the saved span before mutating the world. The old bridge
        // policy may be closed, so defer query checks to navigation.
        if let Some(crossing) = record.crossing {
            let mut agent = NavAgent3d::autonomous(record.destination);
            agent.resume_off_mesh_link(crossing.on_bridge(link))?;
            if agent.active_off_mesh_link().is_none() {
                return Err("invalid Tideport bridge crossing".into());
            }
            record.tier = sim_lod::TIER_LIVE;
        }
    }
    let mut simulation = TideportSimulation::new(link);
    simulation.sim_seconds = snapshot.sim_seconds;
    simulation.time_scale = snapshot.time_scale;
    simulation.camera_preset = snapshot.camera_preset;
    simulation.tide_height = snapshot.tide_height;
    simulation.bridge.target_closed = snapshot.bridge_target > 0.5;
    simulation.bridge.set_progress(snapshot.lift_progress);
    simulation.train.distance = snapshot.train_spline_distance;
    simulation.train_status = snapshot.train_status;
    simulation.ferry.distance = snapshot.ferry_spline_distance;
    simulation.ferry_status = snapshot.ferry_status;
    simulation.evacuated = snapshot.evacuated;
    simulation.stranded = snapshot.stranded;
    simulation.lod_focus_bank = snapshot.lod_focus_bank;
    simulation.lod_accumulator = snapshot.lod_accumulator;
    simulation.promotions = snapshot.promotions;
    simulation.demotions = snapshot.demotions;
    simulation.residents = residents;
    *world.resource_mut::<TideportSimulation>() = simulation;
    crate::world::apply_quality(world, snapshot.quality_tier);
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
pub fn save_file(world: &mut World) -> DemoResult {
    let value = snapshot_world(world)?;
    world
        .resource::<FileSaveRuntime>()
        .store
        .overwrite(SLOT, &value)?;
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
pub fn load_file(world: &mut World) -> DemoResult<bool> {
    let Some(value) = load_level(&world.resource::<FileSaveRuntime>().store)? else {
        return Ok(false);
    };
    restore_world(world, value)?;
    Ok(true)
}
