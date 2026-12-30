//! GameplayState is the only mutable simulation authority.
use crate::{
    CatalogDigest, ContentBinding, GameplayCatalogAsset, GameplayError, GameplayState,
    GameplayStatus, GameplayTickInput, GameplayTickOutput, decode_cooked, project_status,
    step_tick,
};
use nara_app::{
    App, CoreStage, FixedSimSet, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId,
    RollbackCompatibility,
};
use nara_asset::{
    AssetAppExt, AssetLoadContext, AssetLoader, AssetServer, NpakEntryKind, RuntimeAssetMode,
};
use nara_ecs::{IntoScheduleConfigs, Query, Res, Resource, SystemSet};
use nara_reflect::{
    ComponentRegistryPlugin, RegisterRuntimeAccess, RegisterSchema, RuntimeComponentPermissions,
    component_registry,
};
use std::sync::Arc;

pub const GAMEPLAY_PLUGIN_ID: PluginId = PluginId::new("nara.gameplay");

#[derive(Resource, Clone, Debug, Default)]
pub struct GameplayRuntime {
    catalog: Option<Arc<GameplayCatalogAsset>>,
}

impl GameplayRuntime {
    /// Insert before the plugin to initialize an empty state bound to this catalog.
    pub fn new(catalog: impl Into<Arc<GameplayCatalogAsset>>) -> Self {
        Self {
            catalog: Some(catalog.into()),
        }
    }
    pub fn catalog(&self) -> Option<&GameplayCatalogAsset> {
        self.catalog.as_deref()
    }

    /// Call from a host system in GameplaySet::Simulate with this tick's projections.
    /// The host consumes output directly. No input or delivery queue survives a rewind here.
    pub fn step(
        &self,
        state: &mut GameplayState,
        input: &GameplayTickInput,
    ) -> Result<GameplayTickOutput, GameplayError> {
        step_tick(
            self.catalog().ok_or(GameplayError::InvalidState)?,
            state,
            input,
        )
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct GameplayCatalogLoader;
impl AssetLoader for GameplayCatalogLoader {
    type Asset = GameplayCatalogAsset;
    type Error = GameplayError;
    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::Gameplay)
    }
    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        match context.mode() {
            RuntimeAssetMode::Cooked => decode_cooked(bytes),
            RuntimeAssetMode::Source => {
                Err(GameplayError::Codec("gameplay requires cooked NGLY".into()))
            }
        }
    }
    fn equivalent_on_reload(&self, previous: &Self::Asset, candidate: &Self::Asset) -> bool {
        previous.digest() == candidate.digest()
    }
}
fn register_loader(app: &mut App) -> Result<(), PluginError> {
    if app
        .world()
        .get_resource::<AssetServer>()
        .is_some_and(|server| !server.loader_registry().contains::<GameplayCatalogAsset>())
    {
        app.register_asset_loader(GameplayCatalogLoader)?;
    }
    Ok(())
}

#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GameplaySet {
    Simulate,
    Observe,
}
fn observe(state: Res<GameplayState>, mut views: Query<&mut GameplayStatus>) {
    if !views.is_empty() {
        let status = project_status(&state);
        for mut view in &mut views {
            if *view != status {
                view.clone_from(&status);
            }
        }
    }
}

#[derive(Debug, Default)]
pub struct GameplayPlugin;
fn setup(error: impl std::fmt::Display) -> PluginError {
    PluginError::SetupFailed {
        plugin: GAMEPLAY_PLUGIN_ID,
        message: error.to_string(),
    }
}
impl Plugin for GameplayPlugin {
    fn declaration() -> &'static PluginDeclaration {
        #[cfg(feature = "rollback")]
        const ROLLBACK: RollbackCompatibility = RollbackCompatibility::Checkpointable;
        #[cfg(not(feature = "rollback"))]
        const ROLLBACK: RollbackCompatibility = RollbackCompatibility::Incompatible {
            reason: "gameplay state checkpoints require the nara_gameplay rollback feature",
        };
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(GAMEPLAY_PLUGIN_ID, PluginCategory::Runtime)
                .with_rollback_compatibility(ROLLBACK);
        &DECLARATION
    }
    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<GameplayRuntime>()?;
        if !app.world().contains_resource::<GameplayState>() {
            // Empty ID marks a dormant world until the host supplies a catalog and state.
            let binding = app
                .world()
                .resource::<GameplayRuntime>()
                .catalog()
                .map(GameplayCatalogAsset::binding)
                .unwrap_or_else(|| ContentBinding {
                    catalog_id: "".into(),
                    rules_version: 0,
                    catalog_digest: CatalogDigest([0; 32]),
                });
            app.insert_resource(GameplayState::new(binding))?;
        }
        if component_registry(app.world()).is_none() {
            ComponentRegistryPlugin.build(app)?;
        }
        app.register_schema::<GameplayStatus>()
            .map_err(setup)?
            .register_runtime_access::<GameplayStatus>(RuntimeComponentPermissions::read_only())
            .map_err(setup)?;
        #[cfg(feature = "rollback")]
        app.register_plugin_resource_checkpoint::<crate::GameplayState>(GAMEPLAY_PLUGIN_ID)
            .map_err(setup)?;
        app.configure_sets(
            CoreStage::FixedUpdate,
            (GameplaySet::Simulate, GameplaySet::Observe)
                .chain()
                .in_set(FixedSimSet::GameplayIntent),
        )?
        .add_systems(CoreStage::FixedUpdate, observe.in_set(GameplaySet::Observe))?;
        register_loader(app)
    }
    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        register_loader(app)
    }
}

#[test]
fn rollback_declaration_matches_checkpoint_registration() {
    let compatibility = GameplayPlugin::declaration().rollback_compatibility;
    #[cfg(feature = "rollback")]
    assert_eq!(compatibility, RollbackCompatibility::Checkpointable);
    #[cfg(not(feature = "rollback"))]
    assert!(matches!(
        compatibility,
        RollbackCompatibility::Incompatible { .. }
    ));
}
