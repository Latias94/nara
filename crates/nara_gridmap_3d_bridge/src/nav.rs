//! Fixed-step publication of procedural walk surfaces and their matching tactical columns.
mod surface;

use nara_app::{App, CoreStage, FixedSimSet, FixedUpdateSet, PluginError};
use nara_core::{Quat, Vec2, Vec3};
use nara_ecs::{Component, DetectChanges, Entity, IntoScheduleConfigs, Local, Query, Res, ResMut};
use nara_gridmap_3d::prelude::*;
use nara_nav::{
    NavTileBounds, NavTileConfig, NavTileCoord, NavTileError, TiledNavMesh3d, hodox::TileOwner,
};
use nara_scene::{WorldOriginOffset3d, WorldOriginRebaseSet, spatial::Transform};
use std::collections::{BTreeMap, BTreeSet};
use surface::Frame;

pub use nara_nav::hodox::identity::AgentProfile as NavMeshProfile;

/// Attach to a translated, axis-aligned grid root. Each occupied tile has one map owner.
/// The tile spacing must agree with the shared TiledNavMesh3d resource.
#[derive(Component, Clone, Copy, Debug, PartialEq)]
#[require(GridMapTacticalState)]
pub struct GridMapNavBridgeConfig {
    pub tile_size: f32,
    pub agent_profile: NavMeshProfile,
    pub cell_clearance_substeps: u32,
    pub tactical_rules: TacticalRules,
}
impl Default for GridMapNavBridgeConfig {
    fn default() -> Self {
        Self {
            tile_size: NavTileConfig::default().tile_size,
            agent_profile: NavMeshProfile::humanoid_default(),
            cell_clearance_substeps: 0,
            tactical_rules: TacticalRules::default(),
        }
    }
}
impl GridMapNavBridgeConfig {
    pub fn create_grid(&self) -> Result<TiledNavMesh3d, NavTileError> {
        TiledNavMesh3d::new_with_profile(
            NavTileConfig {
                tile_size: self.tile_size,
                ..Default::default()
            },
            self.agent_profile,
        )
    }
}

#[derive(Debug)]
pub enum GridMapNavError {
    Map(GridMap3dError),
    Tile(NavTileError),
    Stale,
    UnsupportedTransform,
    TileConflict(NavTileCoord),
}
impl From<GridMap3dError> for GridMapNavError {
    fn from(e: GridMap3dError) -> Self {
        Self::Map(e)
    }
}
impl From<NavTileError> for GridMapNavError {
    fn from(e: NavTileError) -> Self {
        Self::Tile(e)
    }
}
impl std::fmt::Display for GridMapNavError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Map(e) => e.fmt(f),
            Self::Tile(e) => e.fmt(f),
            Self::Stale => f.write_str("grid inputs changed during navigation publication"),
            Self::UnsupportedTransform => {
                f.write_str("grid navigation needs an axis-aligned translation")
            }
            Self::TileConflict(c) => write!(f, "navigation tile {c:?} belongs to another producer"),
        }
    }
}
impl std::error::Error for GridMapNavError {}

const DOMAINS: [ChunkDirtyDomains; 2] = [
    ChunkDirtyDomains::NAV_TACTICAL,
    ChunkDirtyDomains::NAV_MESH_TILE,
];
type Owners = BTreeMap<NavTileCoord, TileOwner>;
#[derive(Component, Debug, Default)]
pub struct GridMapTacticalState {
    pub graph: TacticalGridGraph,
    pub generation: u64,
    pub last_error: Option<GridMapNavError>,
    config: GridMapNavBridgeConfig,
    frame: Option<Frame>,
    tokens: BTreeMap<GridChunkCoord, PublicationToken>,
    owners: Owners,
}
impl GridMapTacticalState {
    pub fn token(&self, coord: GridChunkCoord) -> Option<&PublicationToken> {
        self.tokens.get(&coord)
    }
    /// Stage the complete change. The map translation is local to the current floating origin.
    /// The guard cancels on drop, including when a caller abandons a provisional transaction.
    pub fn prepare<'a>(
        &'a mut self,
        map: &GridMap3d,
        config: GridMapNavBridgeConfig,
        translation: Vec3,
        origin: WorldOriginOffset3d,
        grid: &'a mut TiledNavMesh3d,
    ) -> Result<Option<GridMapNavBatch<'a>>, GridMapNavError> {
        // Preserve a previous exact source translation if only its f32 local projection changed.
        let translation = self
            .frame
            .filter(|old| origin.world_f64_to_local(old.translation) == translation)
            .map_or_else(
                || origin.local_to_world_f64(translation),
                |old| old.translation,
            );
        let frame = Frame {
            translation,
            size: map.cell_size(),
        };
        if !frame.translation.iter().all(|v| v.is_finite())
            || config.tile_size != grid.config().tile_size
        {
            return Err(NavTileError::InvalidConfig.into());
        }
        grid.sync_world_origin(&origin);
        let mut source = grid.config();
        source.origin = grid
            .source_tile_bounds(NavTileCoord::default())
            .ok_or(NavTileError::InvalidConfig)?
            .min;
        let reset = self.frame != Some(frame)
            || self.config != config
            || self.owners.keys().any(|&coord| grid.tile(coord).is_none());
        let mut dirty = BTreeSet::new();
        let mut tokens = BTreeMap::new();
        for c in map.occupied_chunks() {
            let token = map.publication_token(c)?;
            if reset
                || self.token(c) != Some(&token)
                || DOMAINS
                    .iter()
                    .any(|&d| map.chunk(c).unwrap().dirty.contains(d))
            {
                dirty.insert(c);
            }
            tokens.insert(c, token);
        }
        let removed: BTreeMap<_, _> = self
            .tokens
            .keys()
            .filter(|c| !tokens.contains_key(c))
            .map(|&c| (c, map.ledger().stamp(c)))
            .collect();
        dirty.extend(removed.keys().copied());
        if dirty.is_empty() && !reset {
            return Ok(None);
        }
        let mut affected = BTreeSet::new();
        let mut columns = BTreeSet::new();
        for &c in &dirty {
            if self.tokens.contains_key(&c)
                && let Some(old) = self.frame
            {
                surface::affected_tiles(source, old.bounds(c), &mut affected)?;
            }
            if tokens.contains_key(&c) {
                surface::affected_tiles(source, frame.bounds(c), &mut affected)?;
            }
            if reset {
                continue;
            }
            let base = c.origin().ok_or(GridMap3dError::CoordinateOverflow)?;
            for x in 0..CHUNK_SIZE as i32 {
                for z in 0..CHUNK_SIZE as i32 {
                    columns.insert(ColumnCoord {
                        a: base.x + x,
                        b: base.z + z,
                    });
                }
            }
        }
        let height = (config.agent_profile.height() * TACTICAL_SUBSTEPS_PER_CELL as f64
            / f64::from(frame.size.y))
        .ceil();
        if height > f64::from(u32::MAX) {
            return Err(NavTileError::InvalidConfig.into());
        }
        let mut rules = config.tactical_rules;
        rules.clearance_substeps = rules
            .clearance_substeps
            .max(config.cell_clearance_substeps)
            .max(height as u32);
        let graph = if reset {
            TacticalGridGraph::build_from_map(map, &rules)
        } else {
            let mut graph = self.graph.clone();
            graph.update_dirty_columns(map, &columns.into_iter().collect::<Vec<_>>(), &rules);
            graph
        };
        let generation = self
            .generation
            .checked_add(1)
            .ok_or(GridMap3dError::RevisionOverflow)?;
        let mut next = Self {
            graph,
            generation,
            config,
            frame: Some(frame),
            tokens,
            owners: self.owners.clone(),
            last_error: None,
        };
        let incoming = surface::build_tiles(&next, map, source, &affected, origin)?;
        let mut outgoing = Vec::new();
        for coord in affected {
            if let Some(owner) = next.owners.remove(&coord) {
                outgoing.push((coord, owner));
            }
        }
        let epoch = map.publication_epoch();
        let owner = TileOwner {
            region: epoch.0,
            instance: epoch.1,
            generation,
        };
        let view = grid.view();
        for (coord, _) in &incoming {
            if grid.tile(*coord).is_some()
                && self
                    .owners
                    .get(coord)
                    .is_none_or(|expected| view.tile_owner((*coord).into()) != Some(*expected))
            {
                return Err(GridMapNavError::TileConflict(*coord));
            }
            next.owners.insert(*coord, owner);
        }
        let staged = !incoming.is_empty() || !outgoing.is_empty();
        if staged {
            grid.prepare_tile_replacement(incoming, owner, outgoing)?;
        }
        Ok(Some(GridMapNavBatch {
            state: self,
            grid,
            next: Some(next),
            epoch,
            removed,
            staged,
        }))
    }
}

pub struct GridMapNavBatch<'a> {
    state: &'a mut GridMapTacticalState,
    grid: &'a mut TiledNavMesh3d,
    next: Option<GridMapTacticalState>,
    removed: BTreeMap<GridChunkCoord, ChunkStamp>,
    epoch: (u64, u64),
    staged: bool,
}
impl GridMapNavBatch<'_> {
    pub fn grid(&self) -> &TiledNavMesh3d {
        self.grid
    }
    pub fn sync_world_origin(&mut self, origin: &WorldOriginOffset3d) {
        self.grid.sync_world_origin(origin);
    }
    pub fn decide(mut self, map: &mut GridMap3d, accept: bool) -> Result<(), GridMapNavError> {
        let next = self.next.take().unwrap();
        if accept
            && (map.publication_epoch() != self.epoch
                || !map.occupied_chunks().eq(next.tokens.keys().copied())
                || !next.tokens.values().all(|t| map.is_token_current(t))
                || self
                    .removed
                    .iter()
                    .any(|(&c, &stamp)| map.ledger().stamp(c) != stamp))
        {
            return Err(GridMapNavError::Stale);
        }
        if self.staged {
            self.grid
                .decide_batch(accept)
                .map_err(NavTileError::Publication)?;
            self.staged = false;
        }
        if accept {
            for token in next.tokens.values() {
                map.acknowledge(token, DOMAINS[0] | DOMAINS[1]);
            }
            *self.state = next;
        }
        Ok(())
    }
}
impl Drop for GridMapNavBatch<'_> {
    fn drop(&mut self) {
        if self.staged {
            let _ = self.grid.decide_batch(false);
        }
    }
}

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    app.add_systems(
        CoreStage::FixedUpdate,
        publish
            .in_set(FixedUpdateSet::Finalize)
            .after(FixedSimSet::TransformCommit)
            .after(WorldOriginRebaseSet),
    )?;
    Ok(())
}
fn publish(
    mut maps: Query<(
        Entity,
        &mut GridMap3d,
        &GridMapNavBridgeConfig,
        &Transform,
        &mut GridMapTacticalState,
    )>,
    mut grid: ResMut<TiledNavMesh3d>,
    origin: Option<Res<WorldOriginOffset3d>>,
    mut installed: Local<BTreeMap<Entity, Owners>>,
) {
    let origin = origin.as_deref().copied().unwrap_or_default();
    installed.retain(|entity, owners| {
        if maps.contains(*entity) {
            return true;
        }
        let Some(&owner) = owners.values().next() else {
            return false;
        };
        // Retry after an overlapping producer releases its provisional transaction.
        grid.prepare_tile_replacement([], owner, owners.iter().map(|(&c, &o)| (c, o)))
            .and_then(|()| grid.decide_batch(true).map_err(NavTileError::Publication))
            .is_err()
    });
    for (entity, mut map, config, transform, mut state) in &mut maps {
        if installed.contains_key(&entity)
            && state.last_error.is_none()
            && !map.is_changed()
            && state.config == *config
            && state
                .frame
                .is_some_and(|f| origin.world_f64_to_local(f.translation) == transform.translation)
            && transform.rotation == Quat::IDENTITY
            && transform.scale == Vec3::ONE
        {
            continue;
        }
        if transform.rotation != Quat::IDENTITY || transform.scale != Vec3::ONE {
            state.last_error = Some(GridMapNavError::UnsupportedTransform);
            continue;
        }
        let result = state
            .prepare(&map, *config, transform.translation, origin, &mut grid)
            .and_then(|batch| match batch {
                Some(batch) => batch.decide(&mut map, true),
                None => Ok(()),
            });
        state.last_error = result.err();
        installed.insert(entity, state.owners.clone());
    }
}
