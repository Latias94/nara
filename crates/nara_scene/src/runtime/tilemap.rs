use std::collections::{HashMap, HashSet};

use nara_app::{App, CoreStage, FixedUpdateSet, PluginError};
use nara_asset::{
    AssetError, AssetLoadSet, AssetProductRef, AssetServer, AssetSlotRevision, AssetStates,
    AssetVersion, Assets, Handle, LoadState, NpakEntryKind, RuntimeAssetSource,
    tilemap::TileSetAsset,
};
use nara_core::{AssetId, EntityUuid};
use nara_ecs::{
    Commands, Component, DetectChanges, Entity, IntoScheduleConfigs, Or, Query, Ref, Res, ResMut,
    Resource, SystemSet, With, World,
    bevy_ecs::{
        change_detection::Tick,
        error::{BevyError, warn},
    },
    resource_exists,
};
use nara_scene_data::components::{SceneAssetLinks, TilemapSource, TilemapSourceError};

use super::{SceneUpdateSet, register_scene_dependency_kinds, register_scene_dependency_validator};

/// Resolves authored tilesets before fixed simulation and after frame asset publication.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub struct ResolveTilemapAssets;

/// Validation of a particular authored grid and resident tileset revision.
#[derive(Component)]
pub struct TilemapAsset {
    id: AssetId,
    source_revision: Tick,
    handle: Handle<TileSetAsset>,
    revision: AssetSlotRevision,
    valid: bool,
}

impl TilemapAsset {
    /// Returns the tileset when this exact grid and resident slot have passed validation.
    #[must_use]
    pub fn ready(
        &self,
        source: &Ref<'_, TilemapSource>,
        tilesets: &Assets<TileSetAsset>,
    ) -> Option<(Handle<TileSetAsset>, &AssetSlotRevision)> {
        (self.valid
            && self.matches(source, self.handle, &tilesets.slot_revision(self.handle))
            && tilesets.get(self.handle).is_some())
        .then_some((self.handle, &self.revision))
    }

    fn matches(
        &self,
        source: &Ref<'_, TilemapSource>,
        handle: Handle<TileSetAsset>,
        revision: &AssetSlotRevision,
    ) -> bool {
        self.id == source.tileset
            && self.source_revision == source.last_changed()
            && self.handle == handle
            && self.revision == *revision
    }
}

#[derive(Default, Resource)]
struct TilesetRequests {
    used: HashSet<AssetId>,
    sent: HashMap<AssetId, Request>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Request {
    mount: u64,
    version: AssetVersion,
    resuming: bool,
}

/// Installs shared tilemap resolution and scene validation once per app. Scene consumers can
/// install this before or after `ScenePlugin`. Resolution runs when tileset storage is available.
pub fn install_tilemap_resolution(app: &mut App) -> Result<(), PluginError> {
    if app.world().contains_resource::<TilesetRequests>() {
        return Ok(());
    }
    register_scene_dependency_kinds(app, TilemapSource::visit_asset_links)?;
    register_scene_dependency_validator(app, validate_resident_tileset)?;
    app.init_resource::<TilesetRequests>()?
        .configure_sets(
            CoreStage::FixedUpdate,
            ResolveTilemapAssets.in_set(FixedUpdateSet::Prepare),
        )?
        .add_systems(
            CoreStage::FixedUpdate,
            resolve
                .in_set(ResolveTilemapAssets)
                .run_if(resource_exists::<Assets<TileSetAsset>>),
        )?
        .add_systems(
            CoreStage::TaskUpdate,
            resolve
                .in_set(ResolveTilemapAssets)
                .after(AssetLoadSet::Publish)
                .after(SceneUpdateSet)
                .run_if(resource_exists::<Assets<TileSetAsset>>),
        )?;
    Ok(())
}

fn validate_resident_tileset(
    world: &World,
    entity: EntityUuid,
    source: &TilemapSource,
) -> Result<(), String> {
    let reference = AssetProductRef::primary(source.tileset);
    let server = world.resource::<AssetServer>();
    server
        .validate_linked_product::<TileSetAsset>(reference, NpakEntryKind::TileSet)
        .map_err(|error| format!("tilemap on {entity}: {error}"))?;
    let tileset = server
        .get_product_handle(reference)
        .and_then(|handle| world.resource::<Assets<TileSetAsset>>().get(handle))
        .ok_or_else(|| format!("tilemap on {entity} needs resident tileset '{reference}'"))?;
    validate(source, tileset).map_err(|error| format!("invalid tilemap on {entity}: {error}"))
}

fn validate(source: &TilemapSource, tileset: &TileSetAsset) -> Result<(), TilemapSourceError> {
    source.validate()?;
    source.validate_tile_indices(tileset.tiles.len())
}

type Sources<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        Option<Ref<'static, TilemapSource>>,
        Option<&'static TilemapAsset>,
    ),
    Or<(With<TilemapSource>, With<TilemapAsset>)>,
>;

fn resolve(
    mut commands: Commands,
    mut server: ResMut<AssetServer>,
    tilesets: Res<Assets<TileSetAsset>>,
    states: Res<AssetStates>,
    mount: Option<Res<RuntimeAssetSource>>,
    mut requests: ResMut<TilesetRequests>,
    sources: Sources,
) {
    let TilesetRequests { used, sent } = &mut *requests;
    used.clear();
    for (entity, source, validated) in &sources {
        let Some(source) = source else {
            commands.entity(entity).try_remove::<TilemapAsset>();
            continue;
        };
        let id = source.tileset;
        let handle = server.get_product_handle::<TileSetAsset>(AssetProductRef::primary(id));
        let Some((handle, tileset)) =
            handle.and_then(|handle| tilesets.get(handle).map(|tileset| (handle, tileset)))
        else {
            used.insert(id);
            if let Err(error) =
                request_tileset(&mut server, &states, mount.as_deref(), sent, id, handle)
                && !matches!(error, AssetError::MissingRuntimeSource)
            {
                report(&mut commands, entity, error.to_string());
            }
            continue;
        };
        let revision = tilesets.slot_revision(handle);
        if validated.is_some_and(|cached| cached.matches(&source, handle, &revision)) {
            continue;
        }
        let valid = validate(&source, tileset);
        if let Err(error) = &valid {
            report(&mut commands, entity, error.to_string());
        }
        commands.entity(entity).try_insert(TilemapAsset {
            id,
            source_revision: source.last_changed(),
            handle,
            revision,
            valid: valid.is_ok(),
        });
    }
    sent.retain(|id, _| used.contains(id));
}

fn request_tileset(
    server: &mut AssetServer,
    states: &AssetStates,
    mount: Option<&RuntimeAssetSource>,
    sent: &mut HashMap<AssetId, Request>,
    id: AssetId,
    handle: Option<Handle<TileSetAsset>>,
) -> Result<(), AssetError> {
    let version = if let Some(handle) = handle {
        let Some(version) = states.missing_asset_load_version(handle.id()) else {
            return Ok(());
        };
        version
    } else {
        AssetVersion::ZERO
    };
    let cold = handle
        .and_then(|handle| states.state(handle.id()))
        .and_then(|state| match state.load_state() {
            LoadState::NotResident { reference } => Some(*reference),
            _ => None,
        });
    if let Some(reference) = cold
        && mount.is_none_or(|source| !source.is_resident(reference, None))
    {
        sent.remove(&id);
        return Ok(());
    }
    let request = Request {
        mount: server.runtime_source_generation(),
        version,
        resuming: cold.is_some(),
    };
    if sent.insert(id, request) != Some(request) {
        server.load_id::<TileSetAsset>(id)?;
    }
    Ok(())
}

fn report(commands: &mut Commands, entity: Entity, error: String) {
    commands.queue_handled(
        move |_: &mut World| -> Result<(), BevyError> {
            Err(BevyError::warning(format!(
                "tilemap source on {entity}: {error}"
            )))
        },
        warn,
    );
}
