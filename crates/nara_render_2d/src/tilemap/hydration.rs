use std::sync::Arc;

use nara_app::{
    App, CoreStage, FixedUpdateSet, Plugin, PluginCategory, PluginDeclaration, PluginError,
    PluginId,
};
use nara_asset::{
    AssetLoadSet, AssetProductRef, AssetServer, AssetSlotRevision, AssetStates, Assets, Handle,
};
use nara_core::{AssetId, EntityUuid};
use nara_ecs::{
    Commands, Component, DetectChanges, Entity, EntityWorldMut, Or, Query, Ref, Res, ResMut, With,
    World,
    bevy_ecs::error::{BevyError, warn},
    schedule::{IntoScheduleConfigs, SystemSet},
};
use nara_scene::{
    SCENE_PLUGIN_ID, SceneUpdateSet, TilemapAsset,
    components::{SceneAssetLinks, TilemapSource},
    register_scene_dependency_kinds, register_scene_dependency_validator,
};

use nara_render_core::image::{IMAGE_PLUGIN_ID, ImageAsset};

use super::resolve::{ResolveTilemapAssets, resolve_tilemap_assets};
use super::{TileCell, TileCoord, TileIndex, TileLayer, TileSet, TileSetAsset, Tilemap};

const ID: PluginId = PluginId::new("nara.tilemap-source-hydration");
const DECLARATION: PluginDeclaration = PluginDeclaration::new(ID, PluginCategory::Runtime)
    .requires_plugins(&[SCENE_PLUGIN_ID, IMAGE_PLUGIN_ID]);

/// Builds a renderable [`Tilemap`] from each authored [`TilemapSource`].
/// A failed or pending replacement keeps the previous map until its assets are ready.
/// Removing the source removes its generated map.
#[derive(Debug, Default, Clone, Copy)]
pub struct TilemapSourceHydrationPlugin;

/// Builds authored tilemaps in `TaskUpdate` after [`ResolveTilemapAssets`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub struct TilemapSourceHydrationSet;

impl Plugin for TilemapSourceHydrationPlugin {
    fn declaration() -> &'static PluginDeclaration {
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        register_scene_dependency_kinds(app, TilemapSource::visit_asset_links)?;
        register_scene_dependency_validator(app, validate_resident_tileset)?;
        app.add_systems(
            CoreStage::TaskUpdate,
            resolve_tilemap_assets
                .in_set(ResolveTilemapAssets)
                .after(AssetLoadSet::Publish)
                .after(SceneUpdateSet),
        )?
        .add_systems(
            CoreStage::FixedUpdate,
            resolve_tilemap_assets.in_set(FixedUpdateSet::Prepare),
        )?
        .add_systems(
            CoreStage::TaskUpdate,
            hydrate_tilemaps
                .in_set(TilemapSourceHydrationSet)
                .after(ResolveTilemapAssets),
        )?;
        Ok(())
    }
}

fn validate_resident_tileset(
    world: &World,
    entity: EntityUuid,
    source: &TilemapSource,
) -> Result<(), String> {
    let reference = AssetProductRef::primary(source.tileset);
    let tileset = world
        .resource::<AssetServer>()
        .get_product_handle(reference)
        .and_then(|handle| world.resource::<Assets<TileSetAsset>>().get(handle))
        .ok_or_else(|| format!("tilemap on {entity} needs resident tileset '{reference}'"))?;
    source
        .validate()
        .and_then(|()| source.validate_tile_indices(tileset.tiles.len()))
        .map_err(|error| format!("invalid tilemap on {entity}: {error}"))
}

#[derive(Component, Default)]
struct HydratedTilemap {
    image: Option<ImageRequest>,
    applied: Option<(Handle<TileSetAsset>, AssetSlotRevision)>,
    rejected: Option<(Handle<TileSetAsset>, AssetSlotRevision)>,
    grid_changed: bool,
    generated: Option<Arc<()>>,
}

struct ImageRequest {
    id: AssetId,
    handle: Option<Handle<ImageAsset>>,
    source_generation: u64,
}

type Tilemaps<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        Option<Ref<'static, TilemapSource>>,
        Option<&'static TilemapAsset>,
        Option<&'static Tilemap>,
        Option<&'static mut HydratedTilemap>,
    ),
    Or<(With<TilemapSource>, With<HydratedTilemap>)>,
>;

fn hydrate_tilemaps(
    mut commands: Commands,
    mut server: ResMut<AssetServer>,
    states: Res<AssetStates>,
    images: Res<Assets<ImageAsset>>,
    tilesets: Res<Assets<TileSetAsset>>,
    mut maps: Tilemaps,
) {
    for (entity, source, asset, map, mut tracked) in &mut maps {
        let Some(source) = source else {
            commands.entity(entity).queue_silenced(remove_generated_map);
            continue;
        };

        let mut new = None;
        let tracked = tracked
            .as_deref_mut()
            .unwrap_or_else(|| new.insert(HydratedTilemap::default()));
        tracked.grid_changed |= source.is_changed() || map.is_none();
        if let Some((handle, revision)) = asset.and_then(TilemapAsset::ready)
            && let Some(tileset) = tilesets.get(handle)
            && let Some(image) = request_image(
                &mut tracked.image,
                tileset.image,
                &mut server,
                &states,
                &images,
                &mut commands,
                entity,
            )
        {
            let unchanged = tracked
                .applied
                .as_ref()
                .is_some_and(|(id, old)| *id == handle && old == revision);
            if !unchanged || tracked.grid_changed || map.is_none() {
                let visual =
                    TileSet::from_image(image, tileset.layout).with_sampler(tileset.sampler);
                let new = new.take();
                let revision = revision.clone();
                let tileset_id = source.tileset;
                commands.entity(entity).queue_handled(
                    move |mut entity: EntityWorldMut| {
                        if let Some(new) = new {
                            entity.insert_if_new(new);
                        }
                        apply_hydration(entity, visual, handle, revision, tileset_id)
                    },
                    warn,
                );
            }
        }
        if let Some(new) = new {
            commands.entity(entity).try_insert(new);
        }
    }
}

fn apply_hydration(
    mut entity: EntityWorldMut<'_>,
    visual: TileSet,
    handle: Handle<TileSetAsset>,
    revision: AssetSlotRevision,
    tileset_id: AssetId,
) -> Result<(), BevyError> {
    let Some(source) = entity
        .get::<TilemapSource>()
        .filter(|source| source.tileset == tileset_id)
    else {
        return Ok(());
    };
    let tracked = entity.get::<HydratedTilemap>();
    let map = entity.get::<Tilemap>();
    let grid_changed = map.is_none() || tracked.is_none_or(|tracked| tracked.grid_changed);
    let tileset_changed = tracked
        .and_then(|tracked| tracked.applied.as_ref())
        .is_none_or(|(old, applied)| *old != handle || *applied != revision);
    let tilesets = entity.world().resource::<Assets<TileSetAsset>>();
    let Some(tileset) = tilesets
        .get(handle)
        .filter(|_| tilesets.slot_revision(handle) == revision)
    else {
        return Ok(());
    };
    // Validate and solve painted cells before changing the grid or its visual tileset.
    let refresh = map
        .filter(|map| tileset_changed && !map.terrains.is_empty())
        .map(|map| map.prepare_terrain_refresh(tileset, map.terrain_seed))
        .transpose();
    let refresh = match refresh {
        Ok(refresh) => refresh,
        Err(error) => {
            if let Some(mut tracked) = entity.get_mut::<HydratedTilemap>() {
                if tracked
                    .rejected
                    .as_ref()
                    .is_some_and(|(old, rejected)| *old == handle && *rejected == revision)
                {
                    return Ok(());
                }
                tracked.rejected = Some((handle, revision));
            }
            return Err(BevyError::warning(format!(
                "tilemap source on {}: {error}",
                entity.id()
            )));
        }
    };
    let source = grid_changed.then(|| source.clone());
    let generated = if let Some(mut map) = entity.get_mut::<Tilemap>() {
        if let Some(refresh) = refresh {
            map.apply_terrain_refresh(refresh);
        }
        if let Some(source) = &source {
            sync_grid(&mut map, source);
        }
        map.set_authored_tileset(visual);
        None
    } else if let Some(source) = &source {
        let mut map = Tilemap::new(source.tile_size);
        sync_grid(&mut map, source);
        map.set_authored_tileset(visual);
        let instance = Arc::clone(map.instance());
        entity.insert(map);
        Some(instance)
    } else {
        return Ok(());
    };
    let instance = Arc::clone(entity.get::<Tilemap>().expect("hydrated map").instance());
    if let Some(mut tracked) = entity.get_mut::<HydratedTilemap>() {
        tracked.generated = generated.or_else(|| {
            tracked
                .generated
                .take()
                .filter(|old| Arc::ptr_eq(old, &instance))
        });
        tracked.applied = Some((handle, revision));
        tracked.rejected = None;
        tracked.grid_changed = false;
    }
    Ok(())
}

fn remove_generated_map(mut entity: EntityWorldMut<'_>) {
    if entity.contains::<TilemapSource>() {
        return;
    }
    if let Some(generated) = entity
        .get::<HydratedTilemap>()
        .and_then(|tracked| tracked.generated.as_ref())
        && entity
            .get::<Tilemap>()
            .is_some_and(|map| Arc::ptr_eq(map.instance(), generated))
    {
        entity.remove::<Tilemap>();
    }
    entity.remove::<HydratedTilemap>();
}

fn request_image(
    request: &mut Option<ImageRequest>,
    id: AssetId,
    server: &mut AssetServer,
    states: &AssetStates,
    images: &Assets<ImageAsset>,
    commands: &mut Commands,
    entity: Entity,
) -> Option<Handle<ImageAsset>> {
    let source_generation = server.runtime_source_generation();
    if let Some(cached) = request.as_mut().filter(|request| request.id == id) {
        if let Some(handle) = cached.handle.filter(|&handle| images.get(handle).is_some()) {
            cached.source_generation = source_generation;
            return Some(handle);
        }
        let evicted = cached
            .handle
            .is_some_and(|handle| states.missing_asset_load_version(handle.id()).is_some());
        if cached.source_generation == source_generation && !evicted {
            return None;
        }
    }
    let handle = match server.load_id(id) {
        Ok(handle) => Some(handle),
        Err(error) => {
            commands.queue_handled(
                move |_: &mut World| -> Result<(), BevyError> {
                    Err(BevyError::warning(format!(
                        "tilemap source on {entity} could not request image '{id}': {error}"
                    )))
                },
                warn,
            );
            None
        }
    };
    *request = Some(ImageRequest {
        id,
        handle,
        source_generation,
    });
    handle.filter(|&handle| images.get(handle).is_some())
}

fn sync_grid(map: &mut Tilemap, source: &TilemapSource) {
    map.tile_size = source.tile_size;
    map.layer = TileLayer::new(source.layer);
    let obsolete: Vec<_> = map
        .cells()
        .filter_map(|(coord, _)| {
            if map.terrain_at(coord).is_some() {
                return None;
            }
            let x = i64::from(coord.x) - i64::from(source.origin_x);
            let y = i64::from(coord.y) - i64::from(source.origin_y);
            let occupied = (0..i64::from(source.width)).contains(&x)
                && (0..i64::from(source.height)).contains(&y)
                && source
                    .cells
                    .0
                    .get(y as usize * source.width as usize + x as usize)
                    .is_some_and(|&cell| cell != 0);
            (!occupied).then_some(coord)
        })
        .collect();
    for coord in obsolete {
        map.remove_cell(coord);
    }
    for (index, &value) in source.cells.0.iter().enumerate() {
        if let Some(tile) = value.checked_sub(1)
            && let Some((x, y)) = source.cell_coordinates(index)
        {
            let coord = TileCoord::new(x, y);
            if map.terrain_at(coord).is_some() {
                continue;
            }
            let cell = TileCell::new(TileIndex::new(u32::from(tile)));
            if map.get_cell(coord) != Some(&cell) {
                map.set_cell(coord, cell);
            }
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/tilemap/hydration/tests.rs"]
mod tests;
