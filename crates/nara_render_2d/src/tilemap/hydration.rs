use std::sync::Arc;

use nara_app::{App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_asset::{
    AssetLease, AssetProductRef, AssetServer, AssetSlotRevision, AssetStates, Assets, Handle,
};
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

use super::{
    TileCell, TileCoord, TileIndex, TileLayer, TileSet, TileSetAsset, TileSetMapHandles,
    TileSetMaps, Tilemap,
};

const ID: PluginId = PluginId::new("nara.tilemap-source-hydration");
const DECLARATION: PluginDeclaration = PluginDeclaration::new(ID, PluginCategory::Runtime)
    .with_rollback_compatibility(nara_app::RollbackCompatibility::PresentationOnly)
    .requires_plugins(&[SCENE_PLUGIN_ID, IMAGE_PLUGIN_ID]);

/// Builds a renderable [`Tilemap`] from each authored [`TilemapSource`].
/// A failed or pending replacement keeps the previous map and its leased images until
/// every image required by the candidate tileset is resident. Removing the source removes
/// its generated map and releases all held leases.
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PublishedImage {
    id: AssetId,
    handle: Handle<ImageAsset>,
    revision: AssetSlotRevision,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ResolvedVisualImages {
    albedo: PublishedImage,
    normal_map: Option<PublishedImage>,
    specular_roughness_map: Option<PublishedImage>,
    mask_map: Option<PublishedImage>,
}

impl ResolvedVisualImages {
    fn map_handles(&self) -> TileSetMapHandles {
        TileSetMapHandles {
            normal_map: self.normal_map.map(|image| image.handle),
            specular_roughness_map: self.specular_roughness_map.map(|image| image.handle),
            mask_map: self.mask_map.map(|image| image.handle),
        }
    }

    fn maps(&self) -> TileSetMaps {
        TileSetMaps {
            normal_map: self.normal_map.map(|image| image.id),
            specular_roughness_map: self.specular_roughness_map.map(|image| image.id),
            mask_map: self.mask_map.map(|image| image.id),
        }
    }

    fn iter(&self) -> impl Iterator<Item = PublishedImage> {
        [
            Some(self.albedo),
            self.normal_map,
            self.specular_roughness_map,
            self.mask_map,
        ]
        .into_iter()
        .flatten()
    }
}

struct PublishedTileset {
    tileset: Handle<TileSetAsset>,
    tileset_revision: AssetSlotRevision,
    images: ResolvedVisualImages,
    /// Leases keeping the published tileset and every published image resident until
    /// replaced atomically or removed with `HydratedTilemap`.
    _leases: Vec<AssetLease>,
}

struct CandidateTileset {
    tileset: Handle<TileSetAsset>,
    tileset_revision: AssetSlotRevision,
    albedo: ImageRequest,
    normal_map: Option<ImageRequest>,
    specular_roughness_map: Option<ImageRequest>,
    mask_map: Option<ImageRequest>,
}

impl CandidateTileset {
    fn new(
        handle: Handle<TileSetAsset>,
        revision: AssetSlotRevision,
        asset: &TileSetAsset,
    ) -> Self {
        Self {
            tileset: handle,
            tileset_revision: revision,
            albedo: ImageRequest::new(asset.image),
            normal_map: asset.maps.normal_map.map(ImageRequest::new),
            specular_roughness_map: asset.maps.specular_roughness_map.map(ImageRequest::new),
            mask_map: asset.maps.mask_map.map(ImageRequest::new),
        }
    }

    /// Updates target IDs while preserving existing requests for unchanged `AssetId`s.
    fn sync_target(
        &mut self,
        handle: Handle<TileSetAsset>,
        revision: AssetSlotRevision,
        asset: &TileSetAsset,
    ) {
        self.tileset = handle;
        self.tileset_revision = revision;
        let existing: Vec<ImageRequest> = [
            Some(&self.albedo),
            self.normal_map.as_ref(),
            self.specular_roughness_map.as_ref(),
            self.mask_map.as_ref(),
        ]
        .into_iter()
        .flatten()
        .cloned()
        .collect();
        self.albedo = reuse_request(&existing, asset.image);
        self.normal_map = asset.maps.normal_map.map(|id| reuse_request(&existing, id));
        self.specular_roughness_map = asset
            .maps
            .specular_roughness_map
            .map(|id| reuse_request(&existing, id));
        self.mask_map = asset.maps.mask_map.map(|id| reuse_request(&existing, id));
    }
}

fn reuse_request(existing: &[ImageRequest], id: AssetId) -> ImageRequest {
    existing
        .iter()
        .find(|req| req.id == id)
        .cloned()
        .unwrap_or_else(|| ImageRequest::new(id))
}

#[derive(Clone)]
struct ImageRequest {
    id: AssetId,
    /// Reserved handle (distinct from resident readiness in `Assets<ImageAsset>`).
    handle: Option<Handle<ImageAsset>>,
    source_generation: u64,
    attempted: bool,
}

impl ImageRequest {
    const fn new(id: AssetId) -> Self {
        Self {
            id,
            handle: None,
            source_generation: 0,
            attempted: false,
        }
    }
}

#[derive(Component, Default)]
struct HydratedTilemap {
    published: Option<PublishedTileset>,
    candidate: Option<CandidateTileset>,
    applied: Option<(Handle<TileSetAsset>, AssetSlotRevision)>,
    rejected: Option<(Handle<TileSetAsset>, AssetSlotRevision)>,
    grid_changed: bool,
    orientation_revision: Option<Tick>,
    intent_revision: Option<Tick>,
    intent_cells: Option<Arc<[u16]>>,
    source_revision: Option<Tick>,
    generated: Option<Arc<()>>,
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
        tracked.grid_changed |= tracked.source_revision != Some(source.last_changed())
            || map.is_none()
            || tracked.orientation_revision != orientation_revision
            || tracked.intent_revision != intent.as_ref().map(|plane| plane.last_changed());

        if let Some((handle, revision)) = asset.and_then(|asset| asset.ready(&source, &tilesets))
            && let Some(tileset) = tilesets.get(handle)
        {
            let revision = *revision;
            let candidate = match &mut tracked.candidate {
                Some(candidate) => {
                    if candidate.tileset != handle
                        || candidate.tileset_revision != revision
                        || candidate.albedo.id != tileset.image
                        || candidate.normal_map.as_ref().map(|req| req.id)
                            != tileset.maps.normal_map
                        || candidate.specular_roughness_map.as_ref().map(|req| req.id)
                            != tileset.maps.specular_roughness_map
                        || candidate.mask_map.as_ref().map(|req| req.id) != tileset.maps.mask_map
                    {
                        candidate.sync_target(handle, revision, tileset);
                    }
                    candidate
                }
                None => tracked
                    .candidate
                    .insert(CandidateTileset::new(handle, revision, tileset)),
            };

            // Initiate independent requests for albedo and every companion map immediately
            // without short-circuiting so all maps load in parallel.
            let albedo = request_image(
                &mut candidate.albedo,
                &mut server,
                &states,
                &images,
                &mut commands,
                entity,
            );
            let normal_map = candidate.normal_map.as_mut().map(|req| {
                request_image(req, &mut server, &states, &images, &mut commands, entity)
            });
            let specular_roughness_map = candidate.specular_roughness_map.as_mut().map(|req| {
                request_image(req, &mut server, &states, &images, &mut commands, entity)
            });
            let mask_map = candidate.mask_map.as_mut().map(|req| {
                request_image(req, &mut server, &states, &images, &mut commands, entity)
            });

            let resolved = match (albedo, normal_map, specular_roughness_map, mask_map) {
                (Some(albedo), Some(Some(n)), Some(Some(s)), Some(Some(m))) => {
                    Some(ResolvedVisualImages {
                        albedo,
                        normal_map: Some(n),
                        specular_roughness_map: Some(s),
                        mask_map: Some(m),
                    })
                }
                (Some(albedo), n, s, m)
                    if !matches!(n, Some(None))
                        && !matches!(s, Some(None))
                        && !matches!(m, Some(None)) =>
                {
                    Some(ResolvedVisualImages {
                        albedo,
                        normal_map: n.flatten(),
                        specular_roughness_map: s.flatten(),
                        mask_map: m.flatten(),
                    })
                }
                _ => None,
            };

            if let Some(resolved) = resolved {
                let unchanged = tracked.published.as_ref().is_some_and(|published| {
                    published.tileset == handle
                        && published.tileset_revision == revision
                        && published.images == resolved
                });
                let rejected = tracked.rejected == Some((handle, revision))
                    && !tracked.grid_changed
                    && map.is_some();
                if !rejected && (!unchanged || tracked.grid_changed || map.is_none()) {
                    let visual = TileSet::from_asset_with_maps(
                        resolved.albedo.handle,
                        tileset,
                        resolved.map_handles(),
                    );
                    let new = new.take();
                    let source_revision = source.last_changed();
                    commands.entity(entity).queue_handled(
                        move |mut entity: EntityWorldMut| {
                            if let Some(new) = new {
                                entity.insert_if_new(new);
                            }
                            let visual = visual.map_err(BevyError::error)?;
                            apply_hydration(
                                entity,
                                visual,
                                handle,
                                revision,
                                resolved,
                                source_revision,
                            )
                        },
                        warn,
                    );
                }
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
    resolved: ResolvedVisualImages,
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
        .and_then(|tracked| tracked.published.as_ref())
        .is_none_or(|published| {
            published.tileset != handle || published.tileset_revision != revision
        });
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
    // Prevent a late-arriving stale hydration command from publishing outdated or evicted images.
    if tileset.image != resolved.albedo.id || tileset.maps != resolved.maps() {
        return Ok(());
    }
    {
        let images = entity.world().resource::<Assets<ImageAsset>>();
        let states = entity.world().resource::<AssetStates>();
        if resolved.iter().any(|img| {
            !is_image_resident(img.handle, states, images)
                || images.slot_revision(img.handle) != img.revision
        }) {
            return Ok(());
        }
    }

    let intent = entity.get_ref::<TilemapTerrainIntent>();
    let intent_revision = intent.as_ref().map(|plane| plane.last_changed());
    let intent_changed = tracked.and_then(|state| state.intent_revision) != intent_revision;
    let previous = tracked.and_then(|state| state.intent_cells.as_ref());
    let same_cells = !intent_changed
        || previous.map(AsRef::as_ref) == intent.as_ref().map(|i| i.cells.0.as_slice());
    let intent_cells = if same_cells {
        previous.cloned()
    } else {
        intent.as_ref().map(|i| Arc::from(i.cells.0.as_slice()))
    };
    let source_changed = tracked.and_then(|state| state.source_revision) != Some(source_revision);
    let restore = !same_cells || (intent.is_some() && (map.is_none() || source_changed));
    let seed_only = intent_changed && !restore;
    let orientation_changed = tracked.and_then(|state| state.orientation_revision)
        != entity
            .get_ref::<TileOrientations>()
            .map(|plane| plane.last_changed());
    let grid_changed = restore || orientation_changed || (grid_changed && !seed_only);
    // A presentation seed must never restore walls removed by gameplay.
    let refresh = map
        .filter(|map| !restore && (tileset_changed || seed_only) && !map.planes.is_empty())
        .map(|map| {
            let seed = intent
                .as_ref()
                .filter(|_| seed_only)
                .map_or_else(|| map.terrain_seed(), |i| i.seed);
            map.prepare_terrain_refresh(tileset, seed)
        })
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
    let tileset_product = source.tileset;
    let lease_image_ids = tileset.image_dependencies();
    let plane = entity.get_ref::<TileOrientations>();
    let orientation_revision = plane.as_ref().map(|plane| plane.last_changed());
    let orientations = grid_changed.then(|| plane.as_deref().cloned()).flatten();
    let restored = if restore && let Some(intent) = intent.as_deref() {
        intent.validate_for(&source).map_err(BevyError::error)?;
        let bounds = source
            .cells
            .0
            .len()
            .checked_sub(1)
            .and_then(|last| source.cell_coordinates(last))
            .map(|max| super::TileRect {
                min: (source.origin_x, source.origin_y),
                max,
            });
        let owners = (0..source.cells.0.len()).filter_map(|index| {
            Some((
                source.cell_coordinates(index)?,
                intent.terrain_at(index)?,
                nara_core::Color::WHITE,
            ))
        });
        Some(
            super::terrain::TerrainRefresh::prepare(tileset, intent.seed, bounds, owners)
                .map_err(BevyError::error)?,
        )
    } else {
        None
    };
    let source = grid_changed.then(|| (*source).clone());

    // Acquire leases for the newly published tileset + all its images BEFORE releasing old leases
    // so shared assets never dip to a zero lease count mid-swap.
    let leases = {
        let server = entity.world().resource::<AssetServer>();
        let mut leases = Vec::with_capacity(1 + lease_image_ids.len());
        leases.push(server.acquire_lease(tileset_product));
        for image_id in lease_image_ids {
            leases.push(server.acquire_lease(AssetProductRef::primary(image_id)));
        }
        leases
    };

    let sync = |map: &mut Tilemap, source: &TilemapSource| {
        // Install owners first so cached source IDs never become manual colliders.
        if restore {
            map.apply_terrain_refresh(restored);
        }
        sync_grid(map, source, orientations.as_ref());
    };
    let generated = if let Some(mut map) = entity.get_mut::<Tilemap>() {
        if let Some(refresh) = refresh {
            map.apply_terrain_refresh(Some(refresh));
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
        ))
        .with_intent(intent_revision.zip(intent_cells.clone()));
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
        tracked.intent_cells = intent_cells;
        tracked.source_revision = Some(source_revision);
        tracked.applied = Some((handle, revision));
        tracked.published = Some(PublishedTileset {
            tileset: handle,
            tileset_revision: revision,
            images: resolved,
            _leases: leases,
        });
        tracked.rejected = None;
        tracked.grid_changed = false;
    }
    Ok(())
}

/// A restored source gets a new ECS tick. Bind the already rebuilt visuals to
/// that tick so the next task update cannot overwrite gameplay edits with source IDs.
pub(super) fn restore_tracking(world: &mut World, entity: Entity, log: &super::TilemapMutationLog) {
    let Some(stamp) = log.source() else {
        return;
    };
    let owner = world.entity(entity);
    let intent = owner.get_ref::<TilemapTerrainIntent>();
    let intent_revision = intent.as_ref().map(|i| i.last_changed());
    if owner.get::<HydratedTilemap>().is_some_and(|tracked| {
        tracked.source_revision == Some(stamp.0) && tracked.intent_revision == intent_revision
    }) {
        return;
    }
    let intent_cells = intent.as_ref().map(|i| Arc::from(i.cells.0.as_slice()));
    if let Some(mut tracked) = world.get_mut::<HydratedTilemap>(entity) {
        tracked.intent_revision = intent_revision;
        tracked.intent_cells = intent_cells;
        tracked.source_revision = Some(stamp.0);
        tracked.grid_changed = false;
    }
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

fn is_image_resident(
    handle: Handle<ImageAsset>,
    states: &AssetStates,
    images: &Assets<ImageAsset>,
) -> bool {
    if images.get(handle).is_none() {
        return false;
    }
    states
        .state(handle.id())
        .is_none_or(|state| state.usable_version().is_some())
}

fn request_image(
    request: &mut ImageRequest,
    server: &mut AssetServer,
    states: &AssetStates,
    images: &Assets<ImageAsset>,
    commands: &mut Commands,
    entity: Entity,
) -> Option<PublishedImage> {
    let source_generation = server.runtime_source_generation();
    if let Some(handle) = request.handle {
        if is_image_resident(handle, states, images) {
            request.source_generation = source_generation;
            return Some(PublishedImage {
                id: request.id,
                handle,
                revision: images.slot_revision(handle),
            });
        }
        let evicted = states.missing_asset_load_version(handle.id()).is_some();
        if request.source_generation == source_generation && !evicted {
            return None;
        }
    } else if request.attempted && request.source_generation == source_generation {
        return None;
    }
    request.source_generation = source_generation;
    request.attempted = true;
    match server.load_id(request.id) {
        Ok(handle) => {
            request.handle = Some(handle);
            is_image_resident(handle, states, images).then(|| PublishedImage {
                id: request.id,
                handle,
                revision: images.slot_revision(handle),
            })
        }
        Err(error) => {
            let id = request.id;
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
    }
}

fn sync_grid(map: &mut Tilemap, source: &TilemapSource, orientations: Option<&TileOrientations>) {
    map.set_projection(source.projection);
    map.tile_size = source.tile_size;
    map.mutations.snapshot().set_tile_size(source.tile_size);
    map.layer = TileLayer::new(source.layer);
    let obsolete: Vec<_> = map
        .cells
        .keys()
        .filter_map(|&coord| {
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
            if map.cells.get(&coord) != Some(&cell) {
                map.set_cell(coord, cell);
            }
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/tilemap/hydration/tests.rs"]
mod tests;
