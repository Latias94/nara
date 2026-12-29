use std::{
    collections::BTreeMap,
    sync::{Arc, Weak},
};

#[cfg(feature = "scene-runtime")]
use nara_asset::{
    AssetSlotRevision, Assets, Handle,
    tilemap::{TileSetAsset, TilemapConsumer, TilemapMutationLog},
};
use nara_core::Vec2;
use nara_ecs::{
    Allow, Commands, Component, Disabled, Entity, EntityRef, Local, Or, Query, QueryState, Res,
    With, Without, World,
    bevy_ecs::{
        entity_disabling::DefaultQueryFilters, lifecycle::HookContext, world::DeferredWorld,
    },
    query_including_disabled,
};
#[cfg(feature = "scene-runtime")]
use nara_ecs::{DetectChanges, Ref};
use nara_scene::{
    EntityIdentity, EntityOrderKey,
    spatial::{ChildOf, GlobalTransform, Transform},
};
#[cfg(feature = "scene-runtime")]
use nara_scene::{
    TilemapAsset,
    components::{TilemapSource, TilemapTerrainIntent},
};

use crate::{
    CollisionGroups2d, CompoundBox2d, CompoundCollider2d, OneWayCollider2d, PhysicsError2d,
    merge_solid_grid_rects, simulation::warn_rejection,
};

#[cfg(feature = "scene-runtime")]
const CHUNK_SIDE: i32 = nara_asset::tilemap::SYNC_CHUNK_SIDE;
#[cfg(not(feature = "scene-runtime"))]
const CHUNK_SIDE: i32 = 32;

mod checkpoint;
pub use checkpoint::TilemapColliderCheckpoint2d;

/// Default membership for solid tiles whose definition omits a collision group.
pub const TILEMAP_SOLID_GROUP: u32 = 1;
/// Default collision layer for one-way tiles whose definition omits a collision group.
pub const TILEMAP_ONE_WAY_GROUP: u32 = 1 << 31;

/// Collision behavior shared by cells that can merge into the same compound collider.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TileCollision2d {
    pub memberships: u32,
    pub one_way: bool,
}

impl TileCollision2d {
    pub const SOLID: Self = Self {
        memberships: TILEMAP_SOLID_GROUP,
        one_way: false,
    };
    pub const ONE_WAY: Self = Self {
        memberships: TILEMAP_ONE_WAY_GROUP,
        one_way: true,
    };

    #[must_use]
    pub const fn with_memberships(mut self, memberships: u32) -> Self {
        self.memberships = memberships;
        self
    }
}

/// Static collision from an in-memory tile grid. Attach this to the entity that owns the map's
/// transform. [`crate::Physics2dPlugin`] merges the cells and commits the collider children on
/// the next fixed step. Replace the component after editing the grid.
#[derive(Component, Clone, Debug, PartialEq)]
#[require(Transform)]
pub struct TilemapColliderGrid2d {
    tile_size: Vec2,
    cells: Arc<[(i32, i32, TileCollision2d)]>,
}

impl TilemapColliderGrid2d {
    pub fn tile_size(&self) -> Vec2 {
        self.tile_size
    }
    pub fn cells(&self) -> &[(i32, i32, TileCollision2d)] {
        &self.cells
    }
    /// Collects occupied `(column, row, collision)` cells. Cell `(0, 0)` starts at the map's
    /// local origin. Use positive dimensions in scene units and omit empty cells.
    #[must_use]
    pub fn new(
        tile_size: Vec2,
        cells: impl IntoIterator<Item = (i32, i32, TileCollision2d)>,
    ) -> Self {
        Self {
            tile_size,
            cells: cells.into_iter().collect(),
        }
    }
}

/// Generated static collider children for a tilemap. One-way tiles share a compound only with
/// tiles at the same local height.
#[derive(Component)]
#[component(on_discard = discard_tilemap_colliders)]
pub struct TilemapColliders2d {
    entities: Arc<[Entity]>,
    source: GridSource,
    scale: Vec2,
    grid_changed: bool,
}

#[derive(Clone, PartialEq)]
enum GridSource {
    Live(TilemapColliderGrid2d),
    #[cfg(feature = "scene-runtime")]
    Cooked(
        Handle<TileSetAsset>,
        AssetSlotRevision,
        Option<(
            nara_ecs::bevy_ecs::change_detection::Tick,
            Arc<TilemapTerrainIntent>,
        )>,
    ),
    #[cfg(feature = "scene-runtime")]
    Dynamic {
        log: TilemapMutationLog,
        revision: u64,
        epoch: u64,
        tile_size: Vec2,
        layers: Arc<[TileCollider]>,
    },
}

#[derive(Component, Clone, Copy)]
#[component(summary_tick)]
pub(super) struct TilemapColliderOrder(pub EntityOrderKey, pub usize);

#[derive(Component)]
pub(super) struct RetiredTilemapCollider(Weak<[Entity]>);

impl TilemapColliders2d {
    pub fn checkpoint_source(&self) -> (Vec2, bool, Option<&TilemapColliderGrid2d>) {
        (
            self.scale,
            self.grid_changed,
            match &self.source {
                GridSource::Live(grid) => Some(grid),
                #[cfg(feature = "scene-runtime")]
                GridSource::Cooked(..) | GridSource::Dynamic { .. } => None,
            },
        )
    }
    #[must_use]
    pub fn entities(&self) -> &[Entity] {
        &self.entities
    }
}

fn discard_tilemap_colliders(mut world: DeferredWorld, context: HookContext) {
    let Some(mut built) = world.get_mut::<TilemapColliders2d>(context.entity) else {
        return;
    };
    let entities = std::mem::take(&mut built.entities);
    built.grid_changed = true;
    if Arc::strong_count(&entities) == 1 {
        for &entity in &*entities {
            world.commands().entity(entity).try_despawn();
        }
    } else {
        // A retained checkpoint still refers to these exact entity IDs and native handles.
        // Detach the colliders and reclaim their slots when the last checkpoint drops them.
        let lease = Arc::downgrade(&entities);
        world.commands().queue(move |world: &mut World| {
            for &entity in &*entities {
                if let Ok(mut child) = world.get_entity_mut(entity) {
                    child.retain::<TilemapColliderOrder>();
                    child.insert((Disabled, RetiredTilemapCollider(lease.clone())));
                }
            }
        });
    }
}

pub(super) fn reclaim_retired_tilemap_colliders(
    retired: Query<(Entity, &RetiredTilemapCollider), Allow<Disabled>>,
    mut commands: Commands,
) {
    for (entity, retired) in &retired {
        if retired.0.strong_count() == 0 {
            commands.entity(entity).try_despawn();
        }
    }
}

type BuiltGrids = QueryState<EntityRef<'static>, With<TilemapColliders2d>>;

pub(super) fn retire_disabled_tilemap_colliders(
    world: &mut World,
    mut grids: Local<Option<BuiltGrids>>,
    mut retired: Local<Vec<Entity>>,
) {
    // Collider ownership survives when the map drops out of normal simulation queries.
    let grids = grids.get_or_insert_with(|| query_including_disabled(world));
    let filters = world.get_resource::<DefaultQueryFilters>();
    retired.extend(grids.iter(world).filter_map(|map| {
        let disabled = map.contains::<Disabled>()
            || filters.is_some_and(|filters| filters.disabling_ids().any(|id| map.contains_id(id)));
        disabled.then_some(map.id())
    }));
    let mut commands = world.commands();
    for entity in retired.drain(..) {
        commands.entity(entity).try_remove::<TilemapColliders2d>();
    }
}

type LiveGrids<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        Option<&'static EntityIdentity>,
        Option<&'static TilemapColliderGrid2d>,
        Option<&'static GlobalTransform>,
        Option<&'static TilemapColliders2d>,
    ),
    (
        Or<(With<TilemapColliderGrid2d>, With<TilemapColliders2d>)>,
        Without<Disabled>,
    ),
>;

pub(super) fn hydrate_live_tilemap_colliders(
    mut commands: Commands,
    config: Res<crate::Physics2dConfig>,
    maps: LiveGrids,
    colliders: Query<(), With<CompoundCollider2d>>,
) {
    let ppm = config.pixels_per_meter();
    for (entity, identity, grid, global, built) in &maps {
        let Some(grid) = grid else {
            if built.is_some_and(|built| matches!(built.source, GridSource::Live(_))) {
                commands.entity(entity).try_remove::<TilemapColliders2d>();
            }
            continue;
        };
        let scale = global.and_then(tile_scale).unwrap_or(Vec2::ZERO);
        if built.is_some_and(|built| {
            matches!(&built.source, GridSource::Live(previous) if previous == grid)
                && built.scale == scale
                && !built.grid_changed
                && built
                    .entities()
                    .iter()
                    .all(|&child| colliders.contains(child))
        }) {
            continue;
        }
        let result = build_colliders(grid.tile_size, grid.cells.iter().copied(), scale);
        spawn_colliders(
            &mut commands,
            entity,
            EntityOrderKey::new(entity, identity),
            GridSource::Live(grid.clone()),
            scale,
            ppm,
            result,
        );
    }
}

#[cfg(feature = "scene-runtime")]
type SceneGrids<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        Option<&'static EntityIdentity>,
        Option<Ref<'static, TilemapSource>>,
        Option<Ref<'static, TilemapTerrainIntent>>,
        Option<&'static TilemapAsset>,
        Option<&'static TilemapMutationLog>,
        Option<&'static GlobalTransform>,
        Option<&'static mut TilemapColliders2d>,
    ),
    (
        Or<(
            With<TilemapSource>,
            With<TilemapColliders2d>,
            With<TilemapMutationLog>,
        )>,
        Without<TilemapColliderGrid2d>,
        Without<Disabled>,
    ),
>;

#[cfg(feature = "scene-runtime")]
pub(super) fn hydrate_scene_tilemap_colliders(
    mut commands: Commands,
    config: Res<crate::Physics2dConfig>,
    assets: Option<Res<Assets<TileSetAsset>>>,
    mut maps: SceneGrids,
    colliders: Query<(), With<CompoundCollider2d>>,
) {
    let ppm = config.pixels_per_meter();
    for (entity, identity, source, intent, asset, log, global, mut built) in &mut maps {
        // A fixed tick can see a new source or asset before visual hydration.
        // In that case keep the authored fixed-step path until the log catches up.
        if let Some(log) = log.filter(|log| {
            log.source().is_none_or(|stamp| {
                source.as_ref().is_some_and(|source| {
                    source.last_changed() == stamp.0
                        && log.matches_intent(
                            intent
                                .as_ref()
                                .map(|i| (i.last_changed(), i.cells.0.as_slice())),
                        )
                        && asset
                            .zip(assets.as_deref())
                            .and_then(|(asset, assets)| asset.ready(source, assets))
                            == Some((stamp.1, &stamp.2))
                })
            })
        }) {
            sync_dynamic_colliders(
                &mut commands,
                entity,
                EntityOrderKey::new(entity, identity),
                log,
                global.and_then(tile_scale).unwrap_or(Vec2::ZERO),
                ppm,
                built.as_deref_mut(),
                &colliders,
            );
            continue;
        }
        let Some(source) = source else {
            if built.is_some() {
                commands.entity(entity).try_remove::<TilemapColliders2d>();
            }
            continue;
        };
        if let Some(built) = &mut built {
            built.grid_changed |= source.is_changed();
        }
        let Some(assets) = assets.as_deref() else {
            continue;
        };
        let Some((handle, revision)) = asset.and_then(|asset| asset.ready(&source, assets)) else {
            continue;
        };
        let Some(tileset) = assets.get(handle) else {
            continue;
        };
        let scale = global.and_then(tile_scale).unwrap_or(Vec2::ZERO);
        if let Some(cache) = &mut built
            && let GridSource::Cooked(old, slot, previous) = &cache.source
            && *old == handle
            && *slot == *revision
            && !cache.grid_changed
            && cache.scale == scale
            && cache
                .entities()
                .iter()
                .all(|&child| colliders.contains(child))
        {
            match (previous, intent.as_ref()) {
                (None, None) => continue,
                (Some((tick, _)), Some(now)) if *tick == now.last_changed() => continue,
                // Only the presentation seed changed, retain child IDs and solver handles.
                (Some((_, saved)), Some(now)) if saved.cells == now.cells => {
                    cache.source = GridSource::Cooked(
                        handle,
                        *revision,
                        Some((now.last_changed(), Arc::new((**now).clone()))),
                    );
                    continue;
                }
                _ => {}
            }
        }
        let grid_source = GridSource::Cooked(
            handle,
            *revision,
            intent
                .as_ref()
                .map(|i| (i.last_changed(), Arc::new((**i).clone()))),
        );
        // Visual orientation never changes a solid cell's footprint or platform normal.
        let cells = source
            .grid(None)
            .ids()
            .iter()
            .enumerate()
            .filter_map(|(index, &cell)| {
                let terrain = intent.as_deref().and_then(|i| i.terrain_at(index));
                let tile = tileset.logical_collision(terrain, cell)?;
                let collision = if tile.one_way {
                    TileCollision2d::ONE_WAY
                } else if tile.solid {
                    TileCollision2d::SOLID
                } else {
                    return None;
                };
                let collision = if tile.collision_group != 0 {
                    collision.with_memberships(tile.collision_group)
                } else {
                    collision
                };
                let (x, y) = source.cell_coordinates(index)?;
                Some((x, y, collision))
            });
        let result = build_colliders(source.tile_size, cells, scale);
        spawn_colliders(
            &mut commands,
            entity,
            EntityOrderKey::new(entity, identity),
            grid_source,
            scale,
            ppm,
            result,
        );
    }
}

fn spawn_chunk(
    commands: &mut Commands,
    entity: Entity,
    order: EntityOrderKey,
    index: usize,
    built: TileCollider,
    scale: Vec2,
    pixels_per_meter: f32,
) -> Entity {
    let mut child = commands.spawn((
        ChildOf(entity),
        TilemapColliderOrder(order, index),
        Transform::from_translation(built.position.extend(0.0)),
        CollisionGroups2d::new(built.memberships, u32::MAX),
        built.collider,
    ));
    if built.one_way {
        child.insert(OneWayCollider2d {
            normal: Vec2::Y * scale.y.signum(),
            surface_tolerance: OneWayCollider2d::default().surface_tolerance * pixels_per_meter,
        });
    }
    child.id()
}

fn spawn_colliders(
    commands: &mut Commands,
    entity: Entity,
    order: EntityOrderKey,
    source: GridSource,
    scale: Vec2,
    pixels_per_meter: f32,
    result: Result<Vec<TileCollider>, PhysicsError2d>,
) {
    let entities: Arc<[Entity]> = match result {
        Ok(colliders) => colliders
            .into_iter()
            .enumerate()
            .map(|(index, built)| {
                spawn_chunk(
                    commands,
                    entity,
                    order,
                    index,
                    built,
                    scale,
                    pixels_per_meter,
                )
            })
            .collect(),
        Err(error) => {
            warn_rejection(entity, "tilemap collider", error);
            Arc::default()
        }
    };
    commands.entity(entity).try_insert(TilemapColliders2d {
        entities,
        source,
        scale,
        grid_changed: false,
    });
}

fn tile_scale(global: &GlobalTransform) -> Option<Vec2> {
    let (_, x, y, _) = global.affine_2d_axes();
    let right = x.try_normalize()?;
    let up = y.try_normalize()?;
    // Compound boxes require orthogonal map axes. The sign on Y preserves reflection.
    let scale = Vec2::new(x.length(), right.perp_dot(up).signum() * y.length());
    (right.dot(up).abs() <= 1e-5 && scale.is_finite()).then_some(scale)
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct ChunkLayer {
    x: i32,
    y: i32,
    memberships: u32,
    one_way_row: Option<i32>,
}

#[derive(Clone, PartialEq)]
struct TileCollider {
    #[cfg(feature = "scene-runtime")]
    layer: ChunkLayer,
    position: Vec2,
    memberships: u32,
    collider: CompoundCollider2d,
    one_way: bool,
}

fn build_colliders(
    tile_size: Vec2,
    cells: impl IntoIterator<Item = (i32, i32, TileCollision2d)>,
    scale: Vec2,
) -> Result<Vec<TileCollider>, PhysicsError2d> {
    if !tile_size.is_finite() || !tile_size.cmpgt(Vec2::ZERO).all() || scale == Vec2::ZERO {
        return Err(PhysicsError2d::InvalidCollider);
    }
    let mut chunks = BTreeMap::<ChunkLayer, Vec<(u32, u32)>>::new();
    for (x, y, tile) in cells {
        let local_y = y.rem_euclid(CHUNK_SIDE);
        chunks
            .entry(ChunkLayer {
                x: x.div_euclid(CHUNK_SIDE),
                y: y.div_euclid(CHUNK_SIDE),
                memberships: tile.memberships,
                one_way_row: tile.one_way.then_some(local_y),
            })
            .or_default()
            .push((x.rem_euclid(CHUNK_SIDE) as u32, local_y as u32));
    }

    chunks
        .into_iter()
        .map(|(chunk, cells)| {
            let mut occupied = [[false; CHUNK_SIDE as usize]; CHUNK_SIDE as usize];
            for (x, y) in cells {
                occupied[y as usize][x as usize] = true;
            }
            let parts: Vec<_> =
                merge_solid_grid_rects(CHUNK_SIDE as u32, CHUNK_SIDE as u32, |x, y| {
                    occupied[y as usize][x as usize]
                })
                .into_iter()
                .map(|rect| {
                    let half = Vec2::new(rect.width as f32, rect.height as f32) * 0.5;
                    CompoundBox2d {
                        center: (Vec2::new(rect.x as f32, rect.y as f32) + half)
                            * tile_size
                            * scale,
                        half_extents: half * tile_size * scale.abs(),
                    }
                })
                .collect();
            let position =
                Vec2::new((chunk.x * CHUNK_SIDE) as f32, (chunk.y * CHUNK_SIDE) as f32) * tile_size;
            if !position.is_finite() {
                return Err(PhysicsError2d::InvalidPose);
            }
            Ok(TileCollider {
                #[cfg(feature = "scene-runtime")]
                layer: chunk,
                position,
                memberships: chunk.memberships,
                collider: CompoundCollider2d::new(parts)?,
                one_way: chunk.one_way_row.is_some(),
            })
        })
        .collect()
}

/// Preserve untouched children and their native handles. Retained checkpoints own
/// whole entity arrays, so rebuilding while a checkpoint is live uses fresh IDs.
#[cfg(feature = "scene-runtime")]
#[allow(clippy::too_many_arguments)]
fn sync_dynamic_colliders(
    commands: &mut Commands,
    entity: Entity,
    order: EntityOrderKey,
    log: &TilemapMutationLog,
    scale: Vec2,
    ppm: f32,
    built: Option<&mut TilemapColliders2d>,
    colliders: &Query<(), With<CompoundCollider2d>>,
) {
    let snapshot = log.snapshot();
    let epoch = snapshot.epoch();
    let revision = snapshot.revisions().logical_revision;
    let size = snapshot.tile_size();
    let mut dirty = None;
    if let Some(cache) = built.as_deref()
        && let GridSource::Dynamic {
            log: old,
            revision: previous,
            epoch: old_epoch,
            tile_size,
            ..
        } = &cache.source
        && old == log
        && *old_epoch == epoch
        && *tile_size == size
        && scale == cache.scale
        && !cache.grid_changed
        && cache
            .entities()
            .iter()
            .all(|&child| colliders.contains(child))
    {
        if *previous == revision {
            return;
        }
        if *previous == snapshot.revisions().physics_rev {
            dirty = Some(snapshot.pending_physics_chunks());
        }
    }
    let mut scanned = 0;
    let changed = dirty
        .into_iter()
        .flatten()
        .filter_map(|&key| snapshot.collision_chunk(key));
    let all = dirty
        .is_none()
        .then(|| snapshot.collision_chunks())
        .into_iter()
        .flatten()
        .map(|(_, cells)| cells);
    let cells = changed
        .chain(all)
        .flat_map(|cells| cells.iter())
        .map(|(&(x, y), tile)| {
            scanned += 1;
            let mut collision = if tile.one_way {
                TileCollision2d::ONE_WAY
            } else {
                TileCollision2d::SOLID
            };
            if tile.collision_group != 0 {
                collision.memberships = tile.collision_group;
            }
            (x, y, collision)
        });
    let rebuilt = match build_colliders(size, cells, scale) {
        Ok(chunks) => chunks,
        Err(error) => {
            warn_rejection(entity, "dynamic tilemap collider", error);
            return;
        }
    };
    let mut layers = BTreeMap::new();
    if let (Some(bounds), Some(cache)) = (dirty, built)
        && let GridSource::Dynamic { layers: old, .. } = &cache.source
    {
        // A checkpoint leases all old IDs. In that case leave ownership with the
        // discard hook, but reuse the untouched native shapes on new children.
        let transfer = Arc::strong_count(&cache.entities) == 1;
        for (index, (chunk, &child)) in old.iter().zip(cache.entities.iter()).enumerate() {
            let key = chunk.layer;
            if !bounds.contains(&(key.x, key.y)) {
                layers.insert(key, (chunk.clone(), transfer.then_some((index, child))));
            } else if transfer {
                commands.entity(child).try_despawn();
            }
        }
        if transfer {
            cache.entities = Arc::default();
        }
    }
    drop(snapshot);
    for chunk in rebuilt {
        layers.insert(chunk.layer, (chunk, None));
    }
    let mut entities = Vec::with_capacity(layers.len());
    let mut shapes = Vec::with_capacity(layers.len());
    for (index, (chunk, previous)) in layers.into_values().enumerate() {
        let child = if let Some((old_index, child)) = previous {
            if index != old_index {
                commands
                    .entity(child)
                    .try_insert(TilemapColliderOrder(order, index));
            }
            child
        } else {
            spawn_chunk(commands, entity, order, index, chunk.clone(), scale, ppm)
        };
        entities.push(child);
        shapes.push(chunk);
    }
    let source = GridSource::Dynamic {
        log: log.clone(),
        revision,
        epoch,
        tile_size: size,
        layers: shapes.into(),
    };
    commands.entity(entity).try_insert(TilemapColliders2d {
        entities: entities.into(),
        source,
        scale,
        grid_changed: false,
    });
    let log = log.clone();
    commands.queue(move |world: &mut World| {
        if world.get::<TilemapMutationLog>(entity) == Some(&log) {
            let mut state = log.snapshot();
            if state.epoch() == epoch && state.revisions().logical_revision == revision {
                state.commit(TilemapConsumer::Physics, scanned);
            }
        }
    });
}
