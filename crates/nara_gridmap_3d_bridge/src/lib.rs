#![forbid(unsafe_code)]
//! Feature-selected GridMap3d adapters. The host selects the physics backend.

#[cfg(feature = "nav")]
pub mod nav;
#[cfg(feature = "physics")]
pub mod physics;
#[cfg(feature = "render")]
pub mod render;
pub mod streaming;
pub mod tactical_overlay;
#[cfg(any(feature = "nav", feature = "physics", feature = "render"))]
mod transform;

/// Adapters available in the host's feature graph.
pub mod prelude {
    #[cfg(feature = "nav")]
    pub use crate::nav::{GridMapNavBridgeConfig, GridMapTacticalState};
    #[cfg(feature = "physics")]
    pub use crate::physics::{GridCollider3d, GridColliderDiagnostics3d, GridMapColliders3d};
    #[cfg(feature = "render")]
    pub use crate::render::{
        GridKitPickMap, GridMapRenderConfig, GridMapRenderHydrator, GridMapRenderProxy,
        GridMaterialPalette,
    };
    pub use crate::tactical_overlay::*;
    pub use crate::{GridMap3dPlugins, streaming::GridMapPartitionResidencyBridge};
}

#[cfg(any(feature = "render", feature = "physics", feature = "nav"))]
use nara_app::{
    App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId, RollbackCompatibility,
};

#[cfg(any(feature = "render", feature = "physics", feature = "nav"))]
macro_rules! bridge {
    ($plugin:ident, $id:literal, $dependency:expr $(, $register:path)?) => {
        #[derive(Clone, Copy, Debug, Default)]
        pub struct $plugin;

        impl Plugin for $plugin {
            fn declaration() -> &'static PluginDeclaration {
                const DECLARATION: PluginDeclaration =
                    PluginDeclaration::new(PluginId::new($id), PluginCategory::Runtime)
                        .optional_requires_all(&[
                            nara_gridmap_3d::GRIDMAP_3D_PLUGIN_ID,
                            $dependency,
                        ])
                        .with_rollback_compatibility(RollbackCompatibility::Deterministic);
                &DECLARATION
            }

            fn build(&self, _app: &mut App) -> Result<(), PluginError> {
                $($register(_app)?;)?
                Ok(())
            }
        }
    };
}

#[cfg(feature = "render")]
bridge!(
    GridMap3dRenderBridgePlugin,
    "nara.gridmap3d.render",
    nara_render_data_3d::RENDER_DATA_3D_PLUGIN_ID,
    render::register
);
#[cfg(feature = "physics")]
bridge!(
    GridMap3dPhysicsBridgePlugin,
    "nara.gridmap3d.physics",
    PluginId::new(nara_physics3d::PHYSICS_3D_PLUGIN_KEY),
    physics::install
);
#[cfg(feature = "nav")]
bridge!(
    GridMap3dNavBridgePlugin,
    "nara.gridmap3d.nav",
    nara_nav::TiledNavMesh3dPlugin::ID,
    nav::install
);

/// Registers GridMap3d and the adapters selected by the host's feature graph.
#[derive(Clone, Copy, Debug, Default)]
pub struct GridMap3dPlugins;

impl nara_app::PluginGroup for GridMap3dPlugins {
    fn build(self) -> nara_app::PluginGroupBuilder {
        let group =
            nara_app::PluginGroupBuilder::new().add_default::<nara_gridmap_3d::GridMap3dPlugin>();
        #[cfg(feature = "render")]
        let group = group.add_default::<GridMap3dRenderBridgePlugin>();
        #[cfg(feature = "physics")]
        let group = group.add_default::<GridMap3dPhysicsBridgePlugin>();
        #[cfg(feature = "nav")]
        let group = group.add_default::<GridMap3dNavBridgePlugin>();
        group
    }
}

/// Owners rejected by either adapter at the current simulation boundary.
#[cfg(any(feature = "nav", feature = "physics"))]
#[derive(nara_ecs::Resource, Default)]
pub struct GridMapSimCommitGate3d {
    rejected: std::collections::BTreeSet<nara_ecs::Entity>,
}
#[cfg(any(feature = "nav", feature = "physics"))]
impl GridMapSimCommitGate3d {
    pub fn rejected(&self, owner: nara_ecs::Entity) -> bool {
        self.rejected.contains(&owner)
    }
}
