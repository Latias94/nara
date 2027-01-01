//! One independent streaming world per session. Only the quick slot outlives it.
use super::*;
use nara::save::{MemorySaveBackend, SaveOperationId, SaveSlotKey, SaveStore};
use nara::scene::{
    ActivePlacement, ChunkEntityPersistedState, ChunkEntityState, ComponentRegistryPlugin,
    MigrationTarget, OwnershipTarget, PartitionChunkLedger as Ledger, PartitionLedgerSnapshot,
    SceneInstanceId, SceneWorkBudget,
};
use nara_app::tasks::block_on;
use nara_ecs::Mut;
use std::time::Duration;

pub struct Session {
    app: App,
    bootstrap: Option<Entity>,
}
impl Session {
    pub fn new(snapshot: PartitionLedgerSnapshot) -> DemoResult<Self> {
        let mut app = App::new();
        app.add_plugins((
            ComponentRegistryPlugin,
            AssetPlugin,
            ScenePlugin,
            SpatialPlugin,
            WorldPartitionPlugin,
        ))?;
        #[cfg(feature = "world-3d")]
        app.add_plugins(WorldStreamingRuntimePlugin)?;
        app.set_asset_source(source()?)?;
        let w = app.world_mut()?;
        w.insert_resource(grid());
        #[cfg(feature = "world-3d")]
        terrain::populate(w)?;
        w.insert_resource(SceneWorkBudget::deterministic(1, 2, 3));
        w.insert_resource(Ledger::try_from_snapshot(snapshot)?);
        // Until the authored rover is published, hold its starting point in range.
        let bootstrap = if w
            .resource::<Ledger>()
            .persistent_world_record(unit(ROVER))
            .is_some()
        {
            for (_, entity) in SceneManager::spawn_persistent_world_from_ledger(w)? {
                w.entity_mut(entity).insert(StreamingSource3d::default());
            }
            None
        } else {
            Some(
                w.spawn((StreamingSource3d::default(), Transform::default()))
                    .id(),
            )
        };
        Ok(Self { app, bootstrap })
    }
    pub fn world(&self) -> &World {
        self.app.world()
    }
    pub fn ledger(&self) -> &Ledger {
        self.world().resource()
    }
    pub fn manager(&self) -> &SceneManager {
        self.world().resource()
    }
    pub fn partition(&self) -> &WorldPartitionState {
        self.world().resource()
    }
    pub fn instance(&self, i: usize) -> Option<SceneInstanceId> {
        let id = self.partition().instance_for_region(region(i))?;
        self.manager().state(id)?.is_ready().then_some(id)
    }
    pub fn actor(&self, slot: usize) -> Option<ActivePlacement> {
        self.ledger().active_placement(unit(slot))
    }
    pub fn position(&self, slot: usize) -> Option<Vec3> {
        self.world()
            .get::<Transform>(self.actor(slot)?.entity)
            .map(|t| t.translation)
    }
    pub fn anchor(&self) -> Vec3 {
        self.position(ROVER).unwrap_or_default()
    }
    pub fn prop(&self, i: usize, slot: usize) -> Option<Entity> {
        self.instance(i)?;
        self.ledger().live_entity(region(i), uuid(i, slot))
    }
    pub fn lit(&self, i: usize) -> bool {
        self.prop(i, SIGNAL)
            .and_then(|e| self.world().get::<ChunkEntityPersistedState>(e))
            .is_some_and(|s| s.state.get("link").is_some_and(|v| v == "up"))
    }
    pub fn mutations(&self) -> (usize, usize) {
        let collected = (0..9)
            .filter(|&i| self.ledger().is_despawned(region(i), uuid(i, CACHE)))
            .count();
        let lit = (0..9)
            .filter(|&i| {
                matches!(
                    self.ledger().entity_state(region(i), uuid(i, SIGNAL)),
                    Some(ChunkEntityState::Mutated { .. })
                )
            })
            .count();
        (collected, lit)
    }
    pub fn collect(&mut self) -> DemoResult {
        let i = sector(self.anchor());
        if self.prop(i, CACHE).is_none() {
            return Ok(());
        }
        self.app
            .world_mut()?
            .resource_scope(|w, mut ledger: Mut<Ledger>| {
                ledger.despawn_and_record_region(w, region(i), uuid(i, CACHE));
                ledger.record_region_mutated_in_world(w, region(i), uuid(i, SIGNAL), "link", "up");
            });
        Ok(())
    }
    pub fn advance(&mut self, delta: Vec3) -> DemoResult {
        // Never cross into an unpublished region. This also keeps the escort's
        // current owner resident if IO falls behind manual travel.
        if delta != Vec3::ZERO
            && let (Some(rover), Some(drone)) = (self.actor(ROVER), self.actor(DRONE))
        {
            let p = (self.anchor() + delta).clamp(Vec3::splat(-28.), Vec3::new(24., 0., 27.));
            if let Some(dest) = self.instance(sector(p)) {
                let w = self.app.world_mut()?;
                w.get_mut::<Transform>(rover.entity).unwrap().translation = p;
                w.get_mut::<Transform>(drone.entity).unwrap().translation = p + WING;
                if drone.instance != Some(dest) {
                    SceneManager::migrate_entity_ownership(
                        w,
                        drone.entity,
                        MigrationTarget::Scene(dest),
                    )?;
                }
            }
        }
        self.app.update_with_delta(Duration::ZERO)?;
        if let Some(source) = self.bootstrap
            && let Some(rover) = self.actor(ROVER)
        {
            let w = self.app.world_mut()?;
            SceneManager::migrate_entity_ownership(
                w,
                rover.entity,
                MigrationTarget::PersistentWorld,
            )?;
            w.entity_mut(rover.entity)
                .insert(StreamingSource3d::default());
            w.despawn(source);
            self.bootstrap = None;
        }
        // A home-owned escort has no inbound record. Re-form the wing when its
        // authored row publishes after a quick load away from the launch point.
        if let Some(drone) = self.actor(DRONE)
            && drone.owner == OwnershipTarget::Region(region(HOME))
        {
            let pose = self.anchor() + WING;
            if self.position(DRONE) != Some(pose) {
                self.app
                    .world_mut()?
                    .get_mut::<Transform>(drone.entity)
                    .unwrap()
                    .translation = pose;
            }
        }
        Ok(())
    }
    pub fn progress(&self) -> (usize, usize, usize, usize) {
        let mut ready = 0;
        let mut loading = self.partition().preload_count();
        let (mut done, mut total) = (0, 0);
        for (region, id) in self.partition().resident_regions() {
            if (0..9).any(|i| proxy(i) == region.scene) {
                continue;
            }
            match self.manager().state(id) {
                Some(SceneLoadState::Ready) => ready += 1,
                Some(SceneLoadState::Preparing {
                    decoded_rows,
                    total_rows,
                    ..
                }) => {
                    loading += 1;
                    done += decoded_rows;
                    total += total_rows;
                }
                _ => loading += 1,
            }
        }
        loading = loading.max(self.partition().pending_chunks(self.manager()));
        (ready, loading, done, total)
    }
    pub fn owner(&self) -> String {
        match self.actor(DRONE).map(|a| a.owner) {
            Some(OwnershipTarget::Region(r)) => format!(
                "{}Region({},{})",
                if r == region(HOME) {
                    ""
                } else {
                    "Migrated  >  "
                },
                r.x,
                r.z
            ),
            _ => "Acquiring".into(),
        }
    }
    pub fn snapshot(&mut self) -> DemoResult<PartitionLedgerSnapshot> {
        let w = self.app.world_mut()?;
        w.resource_scope(|w, mut l: Mut<Ledger>| l.refresh_live_poses(w));
        Ok(w.resource::<Ledger>().snapshot())
    }
}

pub struct Lab {
    pub sim: Session,
    store: SaveStore<MemorySaveBackend>,
    slot: SaveSlotKey,
    sequence: u128,
    pub bytes: usize,
    pub status: String,
    pub tour: bool,
}
impl Lab {
    pub fn new() -> DemoResult<Self> {
        Ok(Self {
            sim: Session::new(Default::default())?,
            store: SaveStore::with_backend(MemorySaveBackend::default()),
            slot: SaveSlotKey::new("frontier")?,
            sequence: 0,
            bytes: 0,
            status: "LIVE".into(),
            tour: false,
        })
    }
    pub fn save(&mut self) -> DemoResult {
        if self.sim.actor(DRONE).is_none() {
            return Ok(());
        }
        let snapshot = self.sim.snapshot()?;
        self.sequence += 1;
        // MemorySaveBackend completes on the first poll, including on WebGPU.
        let prev = block_on(self.store.load_async::<PartitionLedgerSnapshot>(&self.slot))?;
        block_on(self.store.commit_async(
            &self.slot,
            prev.revision,
            SaveOperationId(self.sequence),
            &snapshot,
        ))?;
        let bytes = block_on(self.store.export_async(&self.slot))?.ok_or("missing quick slot")?;
        assert!(bytes.starts_with(b"NSAV\x01\0"));
        self.bytes = bytes.len();
        self.status = format!("SAVED   {} bytes", self.bytes);
        Ok(())
    }
    pub fn restore(&mut self) -> DemoResult {
        if let Some(snapshot) =
            block_on(self.store.load_async::<PartitionLedgerSnapshot>(&self.slot))?.value
        {
            self.sim = Session::new(snapshot)?;
            self.tour = false;
            self.status = format!("RESTORED OK   {} bytes", self.bytes);
        } else {
            self.status = "EMPTY SLOT".into();
        }
        Ok(())
    }
}
