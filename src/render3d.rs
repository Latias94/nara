//! The stock 3D renderer and its camera effects.

#[cfg(feature = "gi-3d")]
pub use nara_gi_3d::{
    AmbientCubeGrid3d, DdgiCascade3d, DdgiVolume3d, Gi3dPlugin, SscsSettings, SsilSettings,
};
#[cfg(feature = "render-3d")]
pub use nara_post_process_3d::PostProcess3dPlugin;
pub use nara_render_3d::*;

/// Installs the stock 3D renderer and its per-camera post-process effects.
#[cfg(feature = "render-3d")]
pub struct Render3dPlugin;

#[cfg(feature = "render-3d")]
impl nara_app::PluginGroup for Render3dPlugin {
    fn build(self) -> nara_app::PluginGroupBuilder {
        let plugins = nara_app::PluginGroupBuilder::new()
            .add_default::<Render3dCorePlugin>()
            .add_default::<nara_vfx_3d::Vfx3dSimulationPlugin>()
            .add_default::<nara_vfx_3d::Vfx3dRenderPlugin>()
            .add_default::<PostProcess3dPlugin>();
        #[cfg(feature = "gi-3d")]
        let plugins = plugins.add_default::<Gi3dPlugin>();
        plugins
    }
}

pub mod prelude {
    #[cfg(feature = "gi-3d")]
    pub use super::{
        AmbientCubeGrid3d, DdgiCascade3d, DdgiVolume3d, Gi3dPlugin, SscsSettings, SsilSettings,
    };
    #[cfg(feature = "render-3d")]
    pub use super::{PostProcess3dPlugin, Render3dPlugin};
    pub use nara_render_3d::prelude::*;
}
