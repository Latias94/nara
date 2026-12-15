//! The stock 3D renderer and its camera effects.
//!
//! `3d` includes baked lightmaps, local irradiance probes, ambient cube grids, and fused
//! GTAO/SSIL. Add `gi-3d` for screen-space contact shadows and DDGI. `full-3d` includes
//! both features plus the complete 3D game stack. Use `install_gi_3d` with custom passes
//! when `gi-3d` is enabled.
//!
//! Toggle camera GI components at runtime. Insert or advance [`CameraLightingCut3d`]
//! after abrupt lighting changes to reset lighting history while preserving camera motion.
//! Inspect a submitted view's active effects and fallbacks with [`Gpu3dPass::gi_status`].

#[cfg(feature = "gi-3d")]
pub use nara_gi_3d::{
    DdgiCascade3d, DdgiVolume3d, Gi3dPlugin, GiDirtyRegion3d, GiDirtyRegionShape3d,
    GiEmissiveProxy3d, GiEmissiveProxyShape3d, SscsSettings, install_gi_3d,
};
#[cfg(feature = "render-3d")]
pub use nara_post_process_3d::{
    InkCreasePass3d, InkCreaseSettings3d, MultiPassEffect, PainterlyPass3d, PainterlySettings3d,
    PostProcess3dPlugin,
};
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
        DdgiCascade3d, DdgiVolume3d, Gi3dPlugin, GiDirtyRegion3d, GiDirtyRegionShape3d,
        GiEmissiveProxy3d, GiEmissiveProxyShape3d, SscsSettings, install_gi_3d,
    };
    #[cfg(feature = "render-3d")]
    pub use super::{
        InkCreasePass3d, InkCreaseSettings3d, MultiPassEffect, PainterlyPass3d,
        PainterlySettings3d, PostProcess3dPlugin, Render3dPlugin,
    };
    pub use nara_render_3d::prelude::*;
}
