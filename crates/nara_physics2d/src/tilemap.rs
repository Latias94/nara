use std::collections::BTreeMap;

#[cfg(feature = "scene-runtime")]
use nara_asset::{AssetServer, AssetSlotRevision, Assets, Handle, tilemap::TileSetAsset};
use nara_core::Vec2;
#[cfg(feature = "scene-runtime")]
use nara_ecs::ResMut;
use nara_ecs::{
    Commands, Component, DetectChanges, Disabled, Entity, EntityRef, Local, Or, Query, QueryState,
    Ref, Res, With, Without, World,
    bevy_ecs::{
        entity_disabling::DefaultQueryFilters, lifecycle::HookContext, world::DeferredWorld,
    },
    query_including_disabled,
};
use nara_scene::spatial::{ChildOf, GlobalTransform2d, Transform2d};
#[cfg(feature = "scene-runtime")]
use nara_scene::{TilemapAsset, components::TilemapSource};

use crate::{
    CollisionGroups2d, CompoundBox2d, CompoundCollider2d, OneWayCollider2d, PhysicsError,
    merge_solid_grid_rects, simulation::warn_rejection,
};

const CHUNK_SIDE: i32 = 32;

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
#[derive(Component, Clone, Debug)]
#[require(Transform2d)]
pub struct TilemapColliderGrid2d {
    tile_size: Vec2,
    cells: Vec<(i32, i32, TileCollision2d)>,
}

impl TilemapColliderGrid2d {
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
    entities: Vec<Entity>,
    source: GridSource,
    scale: Vec2,
    grid_changed: bool,
}

#[derive(PartialEq, Eq)]
enum GridSource {
    Live,
    #[cfg(feature = "scene-runtime")]
    Cooked(Handle<TileSetAsset>, AssetSlotRevision),
}

impl TilemapColliders2d {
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
    let mut commands = world.commands();
    for entity in entities {
        commands.entity(entity).try_despawn();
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
        Option<Ref<'static, TilemapColliderGrid2d>>,
        Option<&'static GlobalTransform2d>,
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
) {
    let ppm = config.pixels_per_meter();
    for (entity, grid, global, built) in &maps {
        let Some(grid) = grid else {
            if built.is_some_and(|built| built.source == GridSource::Live) {
                commands.entity(entity).try_remove::<TilemapColliders2d>();
            }
            continue;
        };
        let scale = global.and_then(tile_scale).unwrap_or(Vec2::ZERO);
        if built.is_some_and(|built| {
            built.source == GridSource::Live
                && built.scale == scale
                && !built.grid_changed
                && !grid.is_changed()
        }) {
            continue;
        }
        let result = build_colliders(grid.tile_size, grid.cells.iter().copied(), scale);
        spawn_colliders(&mut commands, entity, GridSource::Live, scale, ppm, result);
    }
}

#[cfg(feature = "scene-runtime")]
type SceneGrids<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        Option<Ref<'static, TilemapSource>>,
        Option<&'static TilemapAsset>,
        Option<&'static GlobalTransform2d>,
        Option<&'static mut TilemapColliders2d>,
    ),
    (
        Or<(With<TilemapSource>, With<TilemapColliders2d>)>,
        Without<TilemapColliderGrid2d>,
        Without<Disabled>,
    ),
>;

#[cfg(feature = "scene-runtime")]
pub(super) fn hydrate_scene_tilemap_colliders(
    mut commands: Commands,
    config: Res<crate::Physics2dConfig>,
    mut server: Option<ResMut<AssetServer>>,
    assets: Res<Assets<TileSetAsset>>,
    mut maps: SceneGrids,
) {
    let ppm = config.pixels_per_meter();
    for (entity, source, asset, global, mut built) in &mut maps {
        let Some(source) = source else {
            if built.is_some() {
                commands.entity(entity).try_remove::<TilemapColliders2d>();
            }
            continue;
        };
        if let Some(built) = &mut built {
            built.grid_changed |= source.is_changed();
        }
        let resolved = match asset {
            Some(asset) => asset
                .ready()
                .map(|(handle, revision)| (handle, revision.clone())),
            None => server.as_deref_mut().and_then(|server| {
                let handle = server
                    .get_product_handle::<TileSetAsset>(nara_asset::AssetProductRef::primary(
                        source.tileset,
                    ))
                    .or_else(|| server.load_id::<TileSetAsset>(source.tileset).ok())?;
                let tileset = assets.get(handle)?;
                source
                    .validate()
                    .and_then(|()| source.validate_tile_indices(tileset.tiles.len()))
                    .ok()?;
                Some((handle, assets.slot_revision(handle)))
            }),
        };
        let Some((handle, revision)) = resolved else {
            continue;
        };
        let Some(tileset) = assets.get(handle) else {
            continue;
        };
        let scale = global.and_then(tile_scale).unwrap_or(Vec2::ZERO);
        let grid_source = GridSource::Cooked(handle, revision);
        if built.as_ref().is_some_and(|built| {
            !built.grid_changed && built.source == grid_source && built.scale == scale
        }) {
            continue;
        }
        let cells = source
            .cells
            .0
            .iter()
            .enumerate()
            .filter_map(|(index, &cell)| {
                let tile = tileset.tiles.get(usize::from(cell.checked_sub(1)?))?;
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
        spawn_colliders(&mut commands, entity, grid_source, scale, ppm, result);
    }
}

fn spawn_colliders(
    commands: &mut Commands,
    entity: Entity,
    source: GridSource,
    scale: Vec2,
    pixels_per_meter: f32,
    result: Result<Vec<TileCollider>, PhysicsError>,
) {
    let entities = match result {
        Ok(colliders) => colliders
            .into_iter()
            .map(|built| {
                let mut child = commands.spawn((
                    ChildOf(entity),
                    Transform2d::from_translation(built.position),
                    CollisionGroups2d::new(built.memberships, u32::MAX),
                    built.collider,
                ));
                if built.one_way {
                    child.insert(OneWayCollider2d {
                        normal: Vec2::Y * scale.y.signum(),
                        surface_tolerance: OneWayCollider2d::default().surface_tolerance
                            * pixels_per_meter,
                    });
                }
                child.id()
            })
            .collect(),
        Err(error) => {
            warn_rejection(entity, "tilemap collider", error);
            Vec::new()
        }
    };
    commands.entity(entity).try_insert(TilemapColliders2d {
        entities,
        source,
        scale,
        grid_changed: false,
    });
}

fn tile_scale(global: &GlobalTransform2d) -> Option<Vec2> {
    let axes = global.affine().matrix2;
    let right = axes.x_axis.try_normalize()?;
    let up = axes.y_axis.try_normalize()?;
    // Compound boxes require orthogonal map axes. The sign on Y preserves reflection.
    let scale = Vec2::new(
        axes.x_axis.length(),
        right.perp_dot(up).signum() * axes.y_axis.length(),
    );
    (right.dot(up).abs() <= 1e-5 && scale.is_finite()).then_some(scale)
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct ChunkLayer {
    x: i32,
    y: i32,
    memberships: u32,
    one_way_row: Option<i32>,
}

struct TileCollider {
    position: Vec2,
    memberships: u32,
    collider: CompoundCollider2d,
    one_way: bool,
}

fn build_colliders(
    tile_size: Vec2,
    cells: impl IntoIterator<Item = (i32, i32, TileCollision2d)>,
    scale: Vec2,
) -> Result<Vec<TileCollider>, PhysicsError> {
    if !tile_size.is_finite() || !tile_size.cmpgt(Vec2::ZERO).all() || scale == Vec2::ZERO {
        return Err(PhysicsError::InvalidCollider);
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
                return Err(PhysicsError::InvalidPose);
            }
            Ok(TileCollider {
                position,
                memberships: chunk.memberships,
                collider: CompoundCollider2d::new(parts)?,
                one_way: chunk.one_way_row.is_some(),
            })
        })
        .collect()
}
