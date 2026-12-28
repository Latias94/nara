use crate::GameplayCatalogAsset;
use nara_app::{
    App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId, RollbackCompatibility,
};

// nara_asset provides the blanket implementation for Send + Sync + 'static.
const _: () = {
    const fn assert_asset<T: nara_asset::Asset>() {}
    assert_asset::<GameplayCatalogAsset>();
};

pub const GAMEPLAY_PLUGIN_ID: PluginId = PluginId::new("nara.gameplay");

#[derive(Debug, Default)]
pub struct GameplayPlugin;

impl Plugin for GameplayPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(GAMEPLAY_PLUGIN_ID, PluginCategory::Runtime)
                .with_rollback_compatibility(RollbackCompatibility::Checkpointable);
        &DECLARATION
    }

    fn build(&self, _app: &mut App) -> Result<(), PluginError> {
        Err(PluginError::SetupFailed {
            plugin: GAMEPLAY_PLUGIN_ID,
            message: "gameplay runtime is not installed".into(),
        })
    }
}
