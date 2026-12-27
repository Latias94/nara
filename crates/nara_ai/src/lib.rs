//! Deterministic gameplay AI. Observation data is separate from simulation state.
#![forbid(unsafe_code)]

// Keep the opt-in runtime dependencies linked during the API freeze.
#[cfg(feature = "crowd")]
use krisix_crowd as _;
#[cfg(feature = "htn")]
use krisix_htn as _;
#[cfg(feature = "spatial")]
use krisix_spatial as _;
#[cfg(feature = "cooked")]
use nara_asset as _;
#[cfg(feature = "runtime")]
use {krisix as _, nara_core as _, nara_reflect as _, verim as _};

#[cfg(feature = "cooked")]
pub const AI_BUNDLE_KIND: nara_asset_core::NpakEntryKind = nara_asset_core::NpakEntryKind::AiBundle;

#[cfg(feature = "runtime")]
mod observation;
#[cfg(feature = "runtime")]
pub use observation::*;

#[cfg(feature = "runtime")]
use nara_app::{
    App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId, RollbackCompatibility,
};

#[cfg(feature = "runtime")]
pub const AI_PLUGIN_ID: PluginId = PluginId::new("nara.ai");

/// Installs the observation resource. Rollback requires a real simulation checkpoint.
#[cfg(feature = "runtime")]
#[derive(Clone, Copy, Debug, Default)]
pub struct AiPlugin;

#[cfg(feature = "runtime")]
impl Plugin for AiPlugin {
    fn declaration() -> &'static PluginDeclaration {
        static DECLARATION: PluginDeclaration =
            PluginDeclaration::new(AI_PLUGIN_ID, PluginCategory::Runtime)
                .with_rollback_compatibility(RollbackCompatibility::Checkpointable);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<AiObserveSnapshotSource>()?;
        #[cfg(feature = "debug-draw")]
        app.init_resource::<nara_render_frame::AiOverlaySnapshot>()?;
        Ok(())
    }
}

#[cfg(all(test, feature = "runtime"))]
#[test]
fn observation_alone_does_not_claim_checkpoint_coverage() {
    let mut app = App::new();
    app.add_plugin(AiPlugin).unwrap();
    assert!(app.world().contains_resource::<AiObserveSnapshotSource>());
    assert_eq!(
        app.rollback_admission().uncovered_checkpointable_plugins,
        [AI_PLUGIN_ID]
    );
}
