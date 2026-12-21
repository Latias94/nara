//! 3D camera extraction, resident draw preparation, and material resources.

#[cfg(feature = "runtime")]
pub mod camera;
#[cfg(feature = "wgpu")]
pub mod gpu;
#[cfg(feature = "wgpu")]
pub mod lod;
#[cfg(feature = "wgpu")]
pub mod material;
#[cfg(feature = "runtime")]
pub mod visibility;

#[cfg(feature = "runtime")]
pub const RENDER_3D_CORE_PLUGIN_ID: nara_app::PluginId =
    nara_app::PluginId::new("nara.render.3d.core");
