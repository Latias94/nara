use std::sync::Arc;

use nara_app::{App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_asset::{AssetServer, AssetSlotRevision, AssetStates, Assets, Handle};
use nara_core::AssetId;
use nara_ecs::{
    Commands, Component, DetectChanges, Entity, EntityWorldMut, Or, Query, Ref, Res, ResMut, With,
    World,
    bevy_ecs::{
        change_detection::Tick,
        error::{BevyError, warn},
    },
    schedule::{IntoScheduleConfigs, SystemSet},
};
use nara_scene::{
    ResolveTilemapAssets, SCENE_PLUGIN_ID, TilemapAsset,
    components::{TileOrientations, TilemapSource, TilemapTerrainIntent},
    install_tilemap_resolution,
};

use nara_render_core::image::{IMAGE_PLUGIN_ID, ImageAsset};

use super::{TileCell, TileCoord, TileIndex, TileLayer, TileSet, TileSetAsset, Tilemap};

const ID: PluginId = PluginId::new("nara.tilemap-source-hydration");
const DECLARATION: PluginDeclaration = PluginDeclaration::new(ID, PluginCategory::Runtime)
    .with_rollback_compatibility(nara_app::RollbackCompatibility::PresentationOnly)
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
        install_tilemap_resolution(app)?;
        app.add_systems(
            CoreStage::TaskUpdate,
            hydrate_tilemaps
                .in_set(TilemapSourceHydrationSet)
                .in_set(nara_scene::spatial::SpatialTaskSet::Tilemaps)
                .after(ResolveTilemapAssets),
        )?;
        #[cfg(feature = "sprite-render")]
        app.add_systems(
            CoreStage::TaskUpdate,
            crate::lighting::hydrate_tilemap_occluders
                .in_set(TilemapSourceHydrationSet)
                .in_set(nara_scene::spatial::SpatialTaskSet::Tilemaps)
                .after(hydrate_tilemaps),
        )?;
        Ok(())
    }
}

#[derive(Component, Default)]
struct HydratedTilemap {
    image: Option<ImageRequest>,
    applied: Option<(Handle<TileSetAsset>, AssetSlotRevision)>,
    rejected: Option<(Handle<TileSetAsset>, AssetSlotRevision)>,
    grid_changed: bool,
    orientation_revision: Option<Tick>,
    intent_revision: Option<Tick>,
    source_revision: Option<Tick>,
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
        Option<Ref<'static, TileOrientations>>,
        Option<Ref<'static, TilemapTerrainIntent>>,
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
    for (entity, source, orientations, intent, asset, map, mut tracked) in &mut maps {
        let Some(source) = source else {
            commands.entity(entity).queue_silenced(remove_generated_map);
            continue;
        };

        let mut new = None;
        let tracked = tracked
            .as_deref_mut()
            .unwrap_or_else(|| new.insert(HydratedTilemap::default()));
        let orientation_revision = orientations.as_ref().map(|plane| plane.last_changed());
        tracked.grid_changed |= source.is_changed()
            || map.is_none()
            || tracked.orientation_revision != orientation_revision
            || tracked.intent_revision != intent.as_ref().map(|plane| plane.last_changed());
        if let Some((handle, revision)) = asset.and_then(|asset| asset.ready(&source, &tilesets))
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
                let visual = TileSet::from_asset(image, tileset);
                let new = new.take();
                let revision = *revision;
                let source_revision = source.last_changed();
                commands.entity(entity).queue_handled(
                    move |mut entity: EntityWorldMut| {
                        if let Some(new) = new {
                            entity.insert_if_new(new);
                        }
                        let visual = visual.map_err(BevyError::error)?;
                        apply_hydration(entity, visual, handle, revision, source_revision)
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
    source_revision: Tick,
) -> Result<(), BevyError> {
    let Some(source) = entity
        .get_ref::<TilemapSource>()
        .filter(|source| source.last_changed() == source_revision)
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
    if entity
        .get::<TilemapAsset>()
        .and_then(|asset| asset.ready(&source, tilesets))
        != Some((handle, &revision))
    {
        return Ok(());
    }
    let Some(tileset) = tilesets.get(handle) else {
        return Ok(());
    };
    let intent = entity.get_ref::<TilemapTerrainIntent>();
    let intent_revision = intent.as_ref().map(|plane| plane.last_changed());
    let restore = tracked.and_then(|state| state.intent_revision) != intent_revision
        || (intent.is_some()
            && (map.is_none()
                || tracked.and_then(|state| state.source_revision) != Some(source_revision)));
    let grid_changed = grid_changed || restore;
    // Validate and solve painted cells before changing the grid or its visual tileset.
    let refresh = map
        .filter(|map| !restore && tileset_changed && !map.terrains.is_empty())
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
    let definitions = (tileset_changed || map.is_none_or(|map| map.tile_size != source.tile_size))
        .then(|| tileset.tiles.clone());
    let plane = entity.get_ref::<TileOrientations>();
    let orientation_revision = plane.as_ref().map(|plane| plane.last_changed());
    let orientations = grid_changed.then(|| plane.as_deref().cloned()).flatten();
    let mut source = grid_changed.then(|| (*source).clone());
    let restored = if restore
        && let Some(intent) = intent.as_deref()
        && let Some(source) = &mut source
    {
        intent.validate_for(source).map_err(BevyError::error)?;
        source.cells.0 = intent
            .resolve_tilemap(source, tileset)
            .map_err(BevyError::error)?;
        let owners = (0..source.cells.0.len())
            .filter_map(|index| {
                let terrain = intent.terrain_at(index)?;
                let (x, y) = source.cell_coordinates(index)?;
                Some((TileCoord::new(x, y), terrain))
            })
            .collect();
        let rules = Arc::new(
            tileset
                .rule_lookup()
                .map_err(BevyError::error)?
                .into_owned(),
        );
        Some((owners, intent.seed, rules))
    } else {
        None
    };
    let sync = |map: &mut Tilemap, source: &TilemapSource| {
        // Release old ownership before writing authored IDs and orientations. A tileset-only
        // reload instead refreshes the current runtime owners, including gameplay edits.
        if restore {
            map.terrains.clear();
            map.terrain_seed = 0;
            map.terrain_rules = None;
        }
        sync_grid(map, source, orientations.as_ref());
        if let Some((owners, seed, rules)) = restored {
            map.terrains = owners;
            map.terrain_seed = seed;
            map.terrain_rules = Some(rules);
        }
    };
    let generated = if let Some(mut map) = entity.get_mut::<Tilemap>() {
        if let Some(refresh) = refresh {
            map.apply_terrain_refresh(refresh);
        }
        if let Some(source) = &source {
            sync(&mut map, source);
        }
        if let Some(definitions) = &definitions {
            map.set_tile_definitions(definitions);
        }
        map.set_authored_tileset(visual);
        None
    } else if let Some(source) = &source {
        let mut map = Tilemap::new(source.tile_size);
        if let Some(definitions) = &definitions {
            map.set_tile_definitions(definitions);
        }
        sync(&mut map, source);
        map.set_authored_tileset(visual);
        let instance = Arc::clone(map.instance());
        entity.insert(map);
        Some(instance)
    } else {
        return Ok(());
    };
    let map = entity.get::<Tilemap>().expect("hydrated map");
    let instance = Arc::clone(map.instance());
    let mutations = map
        .mutation_log()
        .clone()
        .with_source(nara_asset::tilemap::HydratedSource(
            source_revision,
            handle,
            revision,
        ));
    entity.insert(mutations);
    if let Some(mut tracked) = entity.get_mut::<HydratedTilemap>() {
        tracked.generated = generated.or_else(|| {
            tracked
                .generated
                .take()
                .filter(|old| Arc::ptr_eq(old, &instance))
        });
        tracked.orientation_revision = orientation_revision;
        tracked.intent_revision = intent_revision;
        tracked.source_revision = Some(source_revision);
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
    if entity
        .get::<super::TilemapMutationLog>()
        .is_some_and(|log| log.source().is_some())
    {
        entity.remove::<super::TilemapMutationLog>();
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

fn sync_grid(map: &mut Tilemap, source: &TilemapSource, orientations: Option<&TileOrientations>) {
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
    let grid = source.grid(orientations);
    for (index, &value) in grid.ids().iter().enumerate() {
        if let Some(tile) = value.checked_sub(1)
            && let Some((x, y)) = source.cell_coordinates(index)
        {
            let coord = TileCoord::new(x, y);
            if map.terrain_at(coord).is_some() {
                continue;
            }
            let cell =
                TileCell::from_authored(TileIndex::new(u32::from(tile)), grid.orientation(index));
            if map.get_cell(coord) != Some(&cell) {
                map.set_cell(coord, cell);
            }
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/tilemap/hydration/tests.rs"]
mod tests;
