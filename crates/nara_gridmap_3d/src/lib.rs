#![forbid(unsafe_code)]
//! Pure-data 3D block/tile grid map, 3D auto-tile rules, reversible patches, and
//! chunked render/collider/navigation geometry builders for Nara.
//!
//! This crate stays strictly GPU- and window-free (`wgpu`, `winit`, physics backends,
//! and authoring-only I/O never enter its dependency graph).

#[cfg(feature = "runtime")]
mod runtime_impl {
    use nara_app::{
        App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId,
        RollbackCompatibility,
    };

    pub const GRIDMAP_3D_PLUGIN_ID: PluginId = PluginId::new("nara.gridmap3d");

    #[derive(Clone, Copy, Debug, Default)]
    pub struct GridMap3dPlugin;

    impl Plugin for GridMap3dPlugin {
        fn declaration() -> &'static PluginDeclaration {
            const DECLARATION: PluginDeclaration =
                PluginDeclaration::new(GRIDMAP_3D_PLUGIN_ID, PluginCategory::Runtime)
                    .with_rollback_compatibility(RollbackCompatibility::Deterministic);
            &DECLARATION
        }

        fn build(&self, _app: &mut App) -> Result<(), PluginError> {
            Ok(())
        }
    }

    pub mod prelude {
        pub use super::{GRIDMAP_3D_PLUGIN_ID, GridMap3dPlugin};
    }
}

#[cfg(feature = "runtime")]
pub use runtime_impl::{GRIDMAP_3D_PLUGIN_ID, GridMap3dPlugin, prelude};
